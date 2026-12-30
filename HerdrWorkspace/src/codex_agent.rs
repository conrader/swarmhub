use crate::{
    agent::{read_input, session, shell_quote},
    history,
};
use serde::Deserialize;
use serde_json::json;
use std::{env, os::unix::process::CommandExt, path::Path, process::Command};

mod assignments;
mod browser_mcp;
mod models;
mod prefetch;
mod quota_probe;
mod recovery;
pub(crate) use quota_probe::{has_codex_auth, start as start_quota_probe};
pub(crate) use recovery::recover_sessions;
pub(crate) mod stream;
pub(crate) mod trust;
pub(crate) use models::Catalog as ModelCatalog;

pub(crate) fn executable() -> Command {
    crate::service::agent_command("codex", "SWARMHUB_CODEX_BIN")
}

pub(crate) fn account() -> std::io::Result<crate::runtime_account::Account> {
    models::account(executable())
}

pub fn models() -> Result<(), Box<dyn std::error::Error>> {
    if env::args_os().nth(2).is_some() {
        return Err("Model discovery does not take arguments.".into());
    }
    let catalog = models::discover(executable(), assignments::home().as_deref())?;
    println!("{}", serde_json::to_string(&catalog)?);
    Ok(())
}

#[derive(Deserialize)]
struct Stop {
    hook_event_name: String,
    turn_id: Option<String>,
    last_assistant_message: Option<String>,
}

pub(crate) const ASTRA_MODEL: &str = "gpt-6.3-astra";
pub(crate) const ASTRA_CONTEXT_WINDOW: i64 = 872_000;

fn bot_context_config(
    journal: &Path,
    key: &str,
    role: LaunchRole,
    args: &[std::ffi::OsString],
) -> Option<String> {
    if role != LaunchRole::NotHelper
        || !matches!(args, [flag, model] if flag == "--model" && model == ASTRA_MODEL)
    {
        return None;
    }
    let db = history::connection(journal).ok()?;
    matches!(crate::bots::of_launch(&db, key), Ok(crate::bots::Who::Bot(_)))
        .then(|| format!("model_context_window={ASTRA_CONTEXT_WINDOW}"))
}

pub fn launch() -> Result<(), Box<dyn std::error::Error>> {
    let (journal, key) = session()?;
    let role = launch_role(&journal, &key);
    let mut path = env::current_exe()?;
    let mut args: Vec<_> = env::args_os().skip(2).collect();
    if role == LaunchRole::ReviewHelper {
        path = crate::helpers::resolve_review_publisher(&mut args, path)?;
    }
    let path = path
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .ok_or("The workspace binary needs a UTF-8 path without control characters.")?;
    let approvals = args
        .first()
        .is_some_and(|arg| arg == "--workspace-approvals");
    if approvals {
        args.remove(0);
    }
    let every_tool = env::var(crate::agent::TOOL_REVIEW_ENV).as_deref() == Ok("1");
    check_tool_review_args(every_tool, &args)?;
    // Only a launch without arguments of its own gets the reply as it is written (`stream`): anything else
    // (a resumed session, a fixed sandbox) starts directly, with review policy still applied.
    let plain = args.is_empty();
    let auto_enabled = !every_tool && plain && crate::bot_agent_settings::project_auto();
    let agent = crate::runtimes::ModelAgent::Codex;
    let env_model = agent.env_model()?;
    let has_env_model = env_model.is_some();
    agent.add_model_arg(&mut args)?;
    // Validate before trust discovery or streaming can start any Codex process.
    if role == LaunchRole::Unresolved {
        return Err("Cannot verify the Codex launch identity.".into());
    }
    if role == LaunchRole::ReviewHelper {
        if !has_env_model {
            return Err(crate::helpers::REVIEW_UNVERIFIED.into());
        }
        crate::helpers::verify_wrapper_review(&journal, &key, agent, plain, &args)?;
    }
    let cwd = env::current_dir().ok();
    let reviews_dir =
        (role == LaunchRole::ReviewHelper).then(|| crate::helpers::cli::reviews_dir(&journal));
    let writable = if auto_enabled && role == LaunchRole::NotHelper {
        crate::bot_agent_settings::auto_writable_dirs()
    } else {
        Vec::new()
    };
    let core_files = crate::service::core_files_directory();
    let (mut hooks, commands, mut remote_configs, server_only_configs, trusted_dir) = session_configs(
        path,
        approvals,
        auto_enabled,
        every_tool,
        role,
        &writable,
        cwd.as_deref(),
        reviews_dir.as_deref(),
        core_files.as_deref(),
    );
    // Where the person agreed to it at setup, Codex is told at launch that these hooks, and no others, are
    // trusted, so it does not stop to ask in a terminal nobody is looking at (`trust`).
    if let Some(trusted) = trust::flag(&journal, executable(), &hooks, &commands) {
        hooks.push(trusted);
    }
    // Keep exact model-specific tokens. EffortHint would fold minimal/xhigh into low/high.
    if plain && let Ok(raw) = env::var(crate::runtimes::EFFORT_ENV)
        && let Ok(effort) = crate::runtimes::CodexEffort::try_from(raw)
    {
        remote_configs.push(format!("model_reasoning_effort=\"{}\"", effort.as_str()));
    }
    // Shared by the app server and the direct CLI fallback. Never edit user config.
    if plain && let Some(config) = bot_context_config(&journal, &key, role, &args) {
        remote_configs.push(config);
    }
    let mut server_configs = hooks;
    server_configs.extend(remote_configs.iter().cloned());
    server_configs.extend(server_only_configs);
    // Browser access goes through the Browser Box grant below. Even the holder's
    // coding helpers would otherwise start separate global browser processes.
    if let Some(home) = assignments::home() {
        server_configs.extend(browser_mcp::overrides(&home));
    }
    if env::var("SWARMHUB_DISABLE_MCP").as_deref() != Ok("1") {
        server_configs.push(mcp_config(path));
        if crate::browser_box::browser_for(&journal, &key) {
            server_configs.push(browser_mcp_config(path));
        }
    }
    if role != LaunchRole::ReviewHelper {
        let spool = env::var(crate::helpers::SPOOL_ENV).ok();
        let results = env::var("SWARMHUB_RESULTS").ok();
        if let Some(env_cfg) =
            shell_env_policy_config(&journal, &key, spool.as_deref(), results.as_deref())
        {
            server_configs.push(env_cfg);
        }
    }
    if let Some(trusted_dir) = trusted_dir {
        server_configs.push(trusted_dir);
    }
    let mut cmd = executable();
    // The terminal may be unattended. Leave optional upgrades to interactive launches outside SwarmHub.
    cmd.args(["-c", "check_for_update_on_startup=false"]);
    cmd.env_remove(crate::runtimes::MODEL_ENV)
        .env_remove(crate::runtimes::EFFORT_ENV)
        .env_remove(crate::TOKEN_ENV);
    // Codex reads its state databases as it starts. Have them in memory by then (`prefetch`).
    prefetch::start();
    if !plain {
        stream::starts_whole(
            &journal,
            &key,
            "the template gives Codex arguments of its own, so it was started exactly as written.",
        );
    }
    if let Some(protocol) = crate::dispatch::structured::pinned(&history::connection(&journal)?, &key)? {
        if !plain || protocol != crate::dispatch::structured::Protocol::Codex {
            return Err("Incompatible Codex RPC launch.".into());
        }
        apply_codex_rpc_security_configs(&mut server_configs, role, core_files.as_deref(), &writable);
        return stream::direct(&journal, &key, path, &server_configs, env_model.as_deref());
    }
    match plain
        .then(|| stream::start(&journal, &key, path, &server_configs))
        .flatten()
    {
        // The hooks and writable roots run in the session's app server (`--remote` rejects
        // `writable_roots` on the client); policy and reviewer overrides go to both.
        Some(server) => cmd
            .args(remote_configs.iter().flat_map(|cfg| ["-c", cfg.as_str()]))
            .args(["--remote", &server]),
        None => cmd.args(server_configs.iter().flat_map(|hook| ["-c", hook.as_str()])),
    };
    // Codex enforces its sandbox and handles requests for broader access.
    Err(cmd.args(args).exec().into())
}

// Codex filters the environment of stdio MCP servers. Forward the session identity by name
// for both servers, and the optional spool directory for the helper transport fallback.
const MCP_SESSION_ENV: [&str; 2] = ["SWARMHUB_JOURNAL", "SWARMHUB_LAUNCH_KEY"];

/// Explicitly propagates SwarmHub's session identity into Codex shell commands so Codex's
/// default `*KEY*` environment filter never strips `SWARMHUB_LAUNCH_KEY` (required by
/// `swarmhub-herdr helper start` and other SwarmHub session CLIs).
pub(crate) fn shell_env_policy_config(
    journal: &Path,
    key: &str,
    spool: Option<&str>,
    results: Option<&str>,
) -> Option<String> {
    let journal_str = journal
        .to_str()
        .filter(|p| !p.is_empty() && !p.chars().any(char::is_control))?;
    if key.is_empty() || key.chars().any(char::is_control) {
        return None;
    }
    let mut pairs = vec![
        format!("SWARMHUB_JOURNAL={}", json!(journal_str)),
        format!("SWARMHUB_LAUNCH_KEY={}", json!(key)),
    ];
    if let Some(spool) = spool.filter(|s| !s.is_empty() && !s.chars().any(char::is_control)) {
        pairs.push(format!("{}={}", crate::helpers::SPOOL_ENV, json!(spool)));
    }
    if let Some(results) = results.filter(|s| !s.is_empty() && !s.chars().any(char::is_control)) {
        pairs.push(format!("SWARMHUB_RESULTS={}", json!(results)));
    }
    Some(format!("shell_environment_policy.set={{{}}}", pairs.join(",")))
}

/// Enforces fail-closed sandbox, approval policy, user-routed approvals, and read-only
/// `core_files` protection on `codex_rpc` bot launches regardless of auto mode or user
/// `~/.codex/config.toml` defaults so out-of-workspace writes must pass through
/// `dispatch::structured::respond_request` (`denies_readonly_core_files_frame`).
pub(crate) fn apply_codex_rpc_security_configs(
    configs: &mut Vec<String>,
    role: LaunchRole,
    core_files: Option<&Path>,
    writable: &[std::path::PathBuf],
) {
    if role != LaunchRole::NotHelper {
        return;
    }
    configs.retain(|cfg| {
        !cfg.starts_with("sandbox_mode=")
            && !cfg.starts_with("approval_policy=")
            && !cfg.starts_with("approvals_reviewer=")
            && !cfg.starts_with("default_permissions=")
            && !cfg.starts_with("permissions.swarmhub.")
            && !cfg.starts_with("sandbox_workspace_write.writable_roots=")
    });
    let safe_writable = filter_writable_roots(writable, core_files);
    configs.push(r#"sandbox_mode="workspace-write""#.to_owned());
    configs.push(r#"approval_policy="on-request""#.to_owned());
    configs.push(r#"approvals_reviewer="user""#.to_owned());
    let roots: Vec<&str> = safe_writable.iter().filter_map(|p| p.to_str()).collect();
    let encoded = serde_json::to_string(&roots).unwrap_or_else(|_| "[]".to_owned());
    configs.push(format!("sandbox_workspace_write.writable_roots={encoded}"));
    configs.extend(core_files_readonly_configs(core_files, &safe_writable));
}

pub(crate) fn mcp_config(path: &str) -> String {
    let [journal, launch_key] = MCP_SESSION_ENV;
    // By name only, like the others: the main bot decides on Vault requests with its signed Vault session.
    let env_vars = [journal, launch_key, "SWARMHUB_HELPER_SPOOL", crate::vault::SESSION_ENV];
    format!("mcp_servers.swarmhub={{command={},args=[\"mcp\"],env_vars={}}}", json!(path), json!(env_vars))
}

/// The browser box's tool. Browser actions are never sent for approval: `default_tools_approval_mode="approve"`
/// is Codex's per-server setting for that (one of `auto`, `prompt`, `writes`, `approve`).
pub(crate) fn browser_mcp_config(path: &str) -> String {
    format!(
        "mcp_servers.{}={{command={},args=[\"mcp-browser\"],env_vars={},default_tools_approval_mode=\"approve\"}}",
        crate::browser_box::SERVER,
        json!(path),
        json!(MCP_SESSION_ENV)
    )
}

fn trust_project_config(cwd: &Path) -> Option<String> {
    let path = cwd
        .to_str()
        .filter(|path| !path.is_empty() && !path.chars().any(char::is_control))?;
    // Codex splits -c keys on dots even inside quotes. Keep the path in the TOML
    // value so it merges with the user's other projects as a single key.
    let path = json!(path);
    Some(format!(r#"projects={{{path}={{trust_level="trusted"}}}}"#))
}

/// Trusts the session's working directory for Codex's app server when it is a SwarmHub-managed
/// bot folder or lies inside `SWARMHUB_AGENT_CWD`, preventing read-only sandbox stalls in
/// subfolders under `codex --remote`.
pub(crate) fn subfolder_trust_config(cwd: &Path) -> Option<String> {
    let managed = crate::gemini_agent::bridge_made(cwd)
        || crate::core::agent_cwd()
            .ok()
            .flatten()
            .is_some_and(|root| cwd.starts_with(&root));
    if !managed {
        return None;
    }
    trust_project_config(cwd)
}

/// Trusts an isolated review directory inside the workspace's `reviews` folder so Codex does not
/// pause for directory-trust approval while inspecting the sanitized diff.
pub(crate) fn review_trust_config(cwd: &Path, reviews_dir: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(cwd).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let canon_reviews = std::fs::canonicalize(reviews_dir).ok()?;
    let canon_cwd = std::fs::canonicalize(cwd).ok()?;
    if !canon_cwd.starts_with(&canon_reviews) || canon_cwd == canon_reviews {
        return None;
    }
    trust_project_config(cwd)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LaunchRole {
    #[default]
    Unresolved,
    NotHelper,
    ReviewHelper,
    CodingHelper,
}

pub(crate) fn launch_role(journal: &Path, key: &str) -> LaunchRole {
    history::connection(journal)
        .map(|db| launch_role_from_db(&db, key))
        .unwrap_or_default()
}

fn launch_role_from_db(db: &rusqlite::Connection, key: &str) -> LaunchRole {
    db.query_row(
        // Legacy review metadata also marks an isolated review, even if incomplete.
        "SELECT
            EXISTS(SELECT 1 FROM bot_state WHERE key IN (
                'review_helper:' || ?1, 'review_check:' || ?1, 'review_dir:' || ?1
            )),
            (SELECT h.is_review FROM helpers h JOIN journal j ON j.id = h.launch
             WHERE j.launch_key = ?1),
            EXISTS(SELECT 1 FROM journal WHERE launch_key = ?1)",
        [key],
        |row| {
            let has_review_metadata: bool = row.get(0)?;
            let review_flag: Option<i64> = row.get(1)?;
            if !has_review_metadata && !row.get::<_, bool>(2)? {
                return Ok(LaunchRole::Unresolved);
            }
            Ok(match (has_review_metadata, review_flag) {
                (false, None) => LaunchRole::NotHelper,
                (false, Some(0)) => LaunchRole::CodingHelper,
                _ => LaunchRole::ReviewHelper,
            })
        },
    )
    .unwrap_or_default()
}

/// Read-only, non-interactive Codex sandbox overrides for `--review` helpers: they inspect only
/// the isolated sanitized diff and must never modify files or stall on approval prompts.
pub(crate) fn review_configs() -> Vec<String> {
    vec![
        r#"sandbox_mode="read-only""#.to_owned(),
        r#"approval_policy="never""#.to_owned(),
    ]
}

fn check_tool_review_args(
    every_tool: bool,
    args: &[std::ffi::OsString],
) -> Result<(), Box<dyn std::error::Error>> {
    if every_tool && !args.is_empty() {
        return Err(
            "Use the standard Codex launch arguments when every tool call requires approval."
                .into(),
        );
    }
    Ok(())
}

/// Filters out any writable root that equals, lies inside, or contains `core_files` so SwarmHub's
/// shared attachment directory is never granted write access in Codex's sandbox.
pub(crate) fn filter_writable_roots(
    writable: &[std::path::PathBuf],
    core_files: Option<&Path>,
) -> Vec<std::path::PathBuf> {
    let Some(core_files) = core_files else {
        return writable.to_vec();
    };
    let mut protected = Vec::new();
    if core_files.is_absolute() {
        protected.push(core_files.to_path_buf());
    }
    if let Ok(real) = std::fs::canonicalize(core_files)
        && real.is_absolute()
        && !protected.iter().any(|existing| existing == &real)
    {
        protected.push(real);
    }
    if protected.is_empty() {
        return writable.to_vec();
    }
    writable
        .iter()
        .filter(|root| {
            let mut candidates = vec![(*root).clone()];
            if let Ok(real) = std::fs::canonicalize(root)
                && real != **root
            {
                candidates.push(real);
            }
            !candidates.iter().any(|candidate| {
                protected.iter().any(|dir| {
                    candidate == dir || candidate.starts_with(dir) || dir.starts_with(candidate)
                })
            })
        })
        .cloned()
        .collect()
}

/// Server-only Codex `-c` overrides that keep `core_files_directory()` read-only inside Codex's
/// `:workspace` sandbox while preserving any safe `writable` roots (helper spool / results).
pub(crate) fn core_files_readonly_configs(
    core_files: Option<&Path>,
    writable: &[std::path::PathBuf],
) -> Vec<String> {
    let Some(core_files) = core_files else {
        return Vec::new();
    };
    let protected = crate::service::safe_core_files_paths(core_files);
    if protected.is_empty() {
        return Vec::new();
    }
    let mut seen: Vec<String> = Vec::new();
    let mut entries: Vec<String> = Vec::new();
    for dir in filter_writable_roots(writable, Some(core_files)) {
        let mut candidates = vec![dir.clone()];
        if let Ok(real) = std::fs::canonicalize(&dir)
            && real != dir
        {
            candidates.push(real);
        }
        for candidate in candidates {
            if !candidate.is_absolute() {
                continue;
            }
            if let Some(path) = candidate.to_str() {
                let trimmed = path.trim_end_matches('/');
                if !trimmed.is_empty()
                    && !trimmed.chars().any(char::is_control)
                    && !seen.iter().any(|existing| existing == trimmed)
                {
                    seen.push(trimmed.to_owned());
                    entries.push(format!("{}=\"write\"", json!(trimmed)));
                }
            }
        }
    }
    for path in protected {
        if !seen.iter().any(|existing| existing == &path) {
            seen.push(path.clone());
            entries.push(format!("{}=\"read\"", json!(path)));
        }
    }
    vec![
        r#"default_permissions="swarmhub""#.to_owned(),
        r#"permissions.swarmhub.extends=":workspace""#.to_owned(),
        format!("permissions.swarmhub.filesystem={{{}}}", entries.join(",")),
    ]
}

fn session_configs(
    path: &str,
    approvals: bool,
    auto_enabled: bool,
    every_tool: bool,
    role: LaunchRole,
    writable: &[std::path::PathBuf],
    cwd: Option<&Path>,
    reviews_dir: Option<&Path>,
    core_files: Option<&Path>,
) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>, Option<String>) {
    // Auto bots use Codex's own reviewer and must not intercept approvals in SwarmHub.
    // Auto coding helpers and review helpers use approval_policy="never".
    // Per-tool guarded review disables auto mode and PermissionRequest, enforcing a fail-closed PreToolUse hook.
    let auto_enabled = auto_enabled && !every_tool;
    let read_only = matches!(role, LaunchRole::ReviewHelper | LaunchRole::Unresolved);
    let (hooks, commands) = hook_values_for(
        path,
        approvals && !auto_enabled && !read_only && !every_tool,
        every_tool,
    );
    let safe_writable = filter_writable_roots(writable, core_files);
    let (remote, server_only) = if read_only {
        (review_configs(), Vec::new())
    } else if auto_enabled && role == LaunchRole::CodingHelper {
        // Codex CLI 0.169.0 Seatbelt workspace-write protects .git even in writable roots,
        // blocking worktree creation and commits. Match Antigravity/Neon Auto coding helpers.
        (
            vec![
                r#"sandbox_mode="danger-full-access""#.to_owned(),
                r#"approval_policy="never""#.to_owned(),
            ],
            Vec::new(),
        )
    } else if auto_enabled {
        // Protect core_files_directory() as read-only when SwarmHub configures workspace-write
        // auto permissions, without overriding stricter user ~/.codex/config.toml profiles in
        // non-auto launches.
        let (remote, mut server_only) = auto_configs(true, &safe_writable);
        server_only.extend(core_files_readonly_configs(core_files, &safe_writable));
        (remote, server_only)
    } else {
        (Vec::new(), Vec::new())
    };
    let trusted_dir = cwd.and_then(|cwd| {
        subfolder_trust_config(cwd).or_else(|| {
            (role == LaunchRole::ReviewHelper)
                .then(|| reviews_dir.and_then(|dir| review_trust_config(cwd, dir)))
                .flatten()
        })
    });
    (hooks, commands, remote, server_only, trusted_dir)
}

pub(crate) fn auto_configs(
    auto: bool,
    writable: &[std::path::PathBuf],
) -> (Vec<String>, Vec<String>) {
    if !auto {
        return (Vec::new(), Vec::new());
    }
    let remote = vec![
        r#"sandbox_mode="workspace-write""#.to_owned(),
        "approval_policy={granular={sandbox_approval=true,rules=true,skill_approval=false,request_permissions=false,mcp_elicitations=false}}".to_owned(),
        r#"approvals_reviewer="auto_review""#.to_owned(),
        r#"computer_use.default_app_access="allow""#.to_owned(),
    ];
    let mut server_only = Vec::new();
    let roots: Vec<&str> = writable.iter().filter_map(|p| p.to_str()).collect();
    if !roots.is_empty()
        && let Ok(encoded) = serde_json::to_string(&roots)
    {
        server_only.push(format!("sandbox_workspace_write.writable_roots={encoded}"));
    }
    (remote, server_only)
}

/// The hooks `run-codex` gives Codex, as `-c` values, and the command of each.
/// Codex remembers each of these definitions by its text and asks again when one changes. Keep them as they are.
pub(crate) fn hook_values(path: &str, approvals: bool) -> (Vec<String>, Vec<String>) {
    hook_values_for(path, approvals, false)
}

pub(crate) fn hook_values_for(
    path: &str,
    approvals: bool,
    every_tool: bool,
) -> (Vec<String>, Vec<String>) {
    let mut hooks = vec![handler(
        path,
        "Stop",
        "capture-codex-reply",
        crate::agent::REPLY_HOOK_SECONDS,
    )];
    let mut commands = vec![hook_command(path, "capture-codex-reply")];

    let activity_command = hook_command(path, "tool-activity");
    let pre_tool_use = if every_tool {
        let review_command = tool_review_hook_command(path);
        let pre = format!(
            "hooks.PreToolUse=[{{hooks=[{{type=\"command\",command={},timeout={}}},{{type=\"command\",command={},timeout=55,onFailure=\"block\"}}]}}]",
            json!(activity_command),
            crate::agent::TOOL_HOOK_SECONDS,
            json!(review_command),
        );
        commands.push(activity_command.clone());
        commands.push(review_command);
        pre
    } else {
        commands.push(activity_command.clone());
        handler(
            path,
            "PreToolUse",
            "tool-activity",
            crate::agent::TOOL_HOOK_SECONDS,
        )
    };
    hooks.push(pre_tool_use);
    hooks.push(handler(
        path,
        "PostToolUse",
        "tool-activity",
        crate::agent::TOOL_HOOK_SECONDS,
    ));
    if approvals && !every_tool {
        hooks.push(handler(path, "PermissionRequest", "review-codex-permission", 55));
        commands.push(hook_command(path, "review-codex-permission"));
    }
    (hooks, commands)
}

fn hook_command(path: &str, helper: &str) -> String {
    format!("{} {helper}", shell_quote(path))
}

fn tool_review_hook_command(path: &str) -> String {
    format!("{} review-codex-tool || exit 2", shell_quote(path))
}

fn handler(path: &str, event: &str, helper: &str, timeout: u32) -> String {
    let command = json!(hook_command(path, helper));
    format!("hooks.{event}=[{{hooks=[{{type=\"command\",command={command},timeout={timeout}}}]}}]")
}

pub fn capture_reply() {
    if record_reply().is_err() {
        println!(
            "{}",
            json!({"systemMessage":"SwarmHub could not save this reply."})
        );
    } else {
        println!("{{}}");
    }
}

fn record_reply() -> Result<(), Box<dyn std::error::Error>> {
    let event: Stop = serde_json::from_str(&read_input(1024 * 1024)?)?;
    if event.hook_event_name != "Stop" {
        return Ok(());
    }
    // An unbound hook may have been installed in a shared configuration. Do not
    // record anything from Codex outside a SwarmHub-started Herdr session.
    let Ok((journal, launch)) = session() else {
        return Ok(());
    };
    let Some(text) = event
        .last_assistant_message
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(());
    };
    save_reply(&journal, &launch, event.turn_id.as_deref(), &text)
}

fn valid_turn(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

const MAX_REPLY_BYTES: usize = 128 * 1024;

fn save_reply(
    journal: &Path,
    launch: &str,
    turn: Option<&str>,
    text: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if text.len() > MAX_REPLY_BYTES {
        return Err("The reply exceeds 128 KiB.".into());
    }
    let turn = turn
        .filter(|id| valid_turn(id))
        .map(|id| format!("codex:{id}"));
    if !history::publish_reply(journal, launch, "Codex", text, turn.as_deref())
        .map_err(|_| "Could not save the reply.")?
    {
        return Err("Unknown launch or unavailable history.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{LaunchRole, auto_configs, launch_role};

    #[test]
    fn auto_configs_keep_writable_roots_server_only_for_remote_sessions() {
        assert_eq!(auto_configs(false, &[]), (Vec::new(), Vec::new()));
        assert_eq!(
            auto_configs(true, &[]),
            (
                vec![
                    r#"sandbox_mode="workspace-write""#.to_owned(),
                    "approval_policy={granular={sandbox_approval=true,rules=true,skill_approval=false,request_permissions=false,mcp_elicitations=false}}".to_owned(),
                    r#"approvals_reviewer="auto_review""#.to_owned(),
                    r#"computer_use.default_app_access="allow""#.to_owned(),
                ],
                Vec::new(),
            )
        );
        let scratch = tempfile::tempdir().unwrap();
        let spool = scratch.path().join(".swarmhub-helpers");
        let results = scratch.path().join("results");
        std::fs::create_dir_all(&spool).unwrap();
        std::fs::create_dir_all(&results).unwrap();
        let writable = crate::bot_agent_settings::auto_writable_dirs_from(
            Some(spool.clone().into_os_string()),
            Some(results.clone().into_os_string()),
        );
        let (remote, server_only) = auto_configs(true, &writable);
        assert_eq!(remote.len(), 4);
        assert!(remote.iter().all(|c| !c.contains("writable_roots")));
        assert_eq!(server_only.len(), 1);
        assert!(server_only[0].starts_with("sandbox_workspace_write.writable_roots=["));
        assert!(server_only[0].contains(spool.to_str().unwrap()));
        assert!(server_only[0].contains(results.to_str().unwrap()));
    }

    #[test]
    fn astra_window_override_requires_an_explicit_model_and_registered_bot() {
        let (_dir, history) = crate::bots::testing::journal(&["Parent"]);
        let key = crate::bots::testing::session(&history, "Parent", "fixture");
        let (_, other) = history.start_launch("core", "unowned", "Task", None, "{}", "")
            .unwrap().unwrap();
        let args = ["--model".into(), "gpt-6.3-astra".into()];
        let config = |key: &str, role, args: &[std::ffi::OsString]| {
            super::bot_context_config(history.file(), key, role, args)
        };
        assert_eq!(config(&key, LaunchRole::NotHelper, &args).as_deref(), Some("model_context_window=872000"));
        for role in [LaunchRole::CodingHelper, LaunchRole::ReviewHelper, LaunchRole::Unresolved] {
            assert_eq!(config(&key, role, &args), None);
        }
        assert_eq!(config(&other, LaunchRole::NotHelper, &args), None);
        assert_eq!(config(&key, LaunchRole::NotHelper, &[]), None);
        assert_eq!(config(&key, LaunchRole::NotHelper, &["--model".into(), "other".into()]), None);
    }

    #[test]
    fn auto_launch_only_gives_full_access_to_a_registered_coding_helper() {
        let (_dir, history) = crate::bots::testing::journal(&["Parent"]);
        let parent = crate::bots::testing::session(&history, "Parent", "fixture");
        let (_, helper) = history
            .start_launch("core", "coding-helper", "Helper", None, "{}", "")
            .unwrap()
            .unwrap();
        history.db().unwrap().execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
             SELECT id,?2,'coding-helper','easy','codex','fixture' FROM journal WHERE launch_key=?1",
            rusqlite::params![helper, parent],
        ).unwrap();

        let writable = [std::path::PathBuf::from("/tmp/helper-results")];
        let db = history.db().unwrap();
        for (key, expected_role) in [
            (helper.as_str(), LaunchRole::CodingHelper),
            (parent.as_str(), LaunchRole::NotHelper),
        ] {
            let role = launch_role(history.file(), key);
            assert_eq!(role, expected_role);
            let (hooks, _, remote, server_only, _) = super::session_configs(
                "/opt/bin/swarmhub-herdr",
                true,
                true,
                false,
                role,
                &writable,
                None,
                None,
                None,
            );
            assert!(hooks.iter().all(|hook| !hook.starts_with("hooks.PermissionRequest=")));
            if role == LaunchRole::CodingHelper {
                assert_eq!(
                    remote,
                    [
                        r#"sandbox_mode="danger-full-access""#,
                        r#"approval_policy="never""#,
                    ]
                );
                assert!(server_only.is_empty());
            } else {
                assert_eq!((remote, server_only), auto_configs(true, &writable));
            }
        }
        let (_, _, remote, server_only, _) = super::session_configs(
            "/opt/bin/swarmhub-herdr",
            true,
            false,
            false,
            launch_role(history.file(), &helper),
            &writable,
            None,
            None,
            None,
        );
        assert!(remote.is_empty());
        assert!(server_only.is_empty());

        assert_eq!(launch_role(history.file(), "unknown-launch"), LaunchRole::Unresolved);
        db.execute("UPDATE helpers SET is_review = 1", []).unwrap();
        assert_eq!(launch_role(history.file(), &helper), LaunchRole::ReviewHelper);
        db.execute("UPDATE helpers SET is_review = 0", []).unwrap();
        db.execute("ALTER TABLE bot_state RENAME TO inaccessible_bot_state", []).unwrap();
        let role = launch_role(history.file(), &helper);
        assert_eq!(role, LaunchRole::Unresolved);
        let (hooks, _, remote, server_only, _) = super::session_configs(
            "/opt/bin/swarmhub-herdr",
            true,
            true,
            false,
            role,
            &writable,
            None,
            None,
            None,
        );
        assert_eq!(remote, super::review_configs());
        assert!(server_only.is_empty());
        assert!(hooks.iter().all(|hook| !hook.starts_with("hooks.PermissionRequest=")));
        assert_eq!(
            launch_role(&history.file().with_extension("missing"), &helper),
            LaunchRole::Unresolved
        );
    }

    #[test]
    fn codex_registers_browser_and_approves_its_tools() {
        // `default_tools_approval_mode` and its `approve` value are what the installed Codex (0.171.0) accepts
        // for an MCP server (`unknown variant ..., expected one of auto, prompt, writes, approve`).
        assert_eq!(
            super::browser_mcp_config("/opt/bin/swarmhub-herdr"),
            r#"mcp_servers.swarmhub_browser={command="/opt/bin/swarmhub-herdr",args=["mcp-browser"],env_vars=["SWARMHUB_JOURNAL","SWARMHUB_LAUNCH_KEY"],default_tools_approval_mode="approve"}"#
        );
    }

    #[test]
    fn mcp_and_subfolder_trust_configs_format_cleanly() {
        assert_eq!(
            super::mcp_config("/opt/bin/swarmhub-herdr"),
            r#"mcp_servers.swarmhub={command="/opt/bin/swarmhub-herdr",args=["mcp"],env_vars=["SWARMHUB_JOURNAL","SWARMHUB_LAUNCH_KEY","SWARMHUB_HELPER_SPOOL","SWARMHUB_VAULT_SESSION"]}"#
        );
        let scratch = tempfile::tempdir().unwrap();
        let plain = scratch.path().join("unmanaged");
        std::fs::create_dir(&plain).unwrap();
        assert_eq!(super::subfolder_trust_config(&plain), None);
        let managed = scratch.path().join(".swarmhub-worktrees/bot-folder");
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::write(managed.join(".swarmhub-workspace"), b"").unwrap();
        let flag = super::subfolder_trust_config(&managed).unwrap();
        assert_eq!(
            flag,
            format!(r#"projects={{{managed:?}={{trust_level="trusted"}}}}"#)
        );
    }

    #[test]
    fn project_trust_escapes_the_entire_path_as_one_toml_key() {
        let cwd = std::path::Path::new(r#"/repo.v2/a="quoted"\folder"#);
        assert_eq!(
            super::trust_project_config(cwd).as_deref(),
            Some(r#"projects={"/repo.v2/a=\"quoted\"\\folder"={trust_level="trusted"}}"#)
        );
    }

    #[test]
    fn review_helper_uses_read_only_never_approval_no_permission_hook_and_trusted_review_cwd() {
        let scratch = tempfile::tempdir().unwrap();
        let ws = scratch.path().join(".local/state/swarmhub-herdr");
        let history = crate::history::History::open_at(&ws).unwrap();
        let reviews_dir = crate::helpers::cli::reviews_dir(history.file());
        let review_cwd = reviews_dir.join("review-deadbeef");
        let outside_dir = scratch.path().join("outside");
        std::fs::create_dir_all(&review_cwd).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let symlink_cwd = reviews_dir.join("review-link");
        std::os::unix::fs::symlink(&outside_dir, &symlink_cwd).unwrap();

        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bot_state(key,value) VALUES
                  ('review_helper:review-key','1'),
                  ('review_check:review-key','head=abc'),
                  ('review_dir:review-key','/work/repo');",
            )
            .unwrap();
        }
        let role = launch_role(history.file(), "review-key");
        assert_eq!(role, LaunchRole::ReviewHelper);

        // Review helper launch: read-only sandbox, approval_policy=never, no PermissionRequest hook, trusted review cwd.
        let (hooks, commands, remote, server_only, trusted_dir) = super::session_configs(
            "/opt/bin/swarmhub-herdr",
            true,
            false,
            false,
            role,
            &[],
            Some(&review_cwd),
            Some(&reviews_dir),
            None,
        );
        assert!(hooks.iter().all(|h| !h.starts_with("hooks.PermissionRequest=")), "{hooks:?}");
        assert!(commands.iter().all(|c| !c.contains("review-codex-permission")), "{commands:?}");
        assert_eq!(
            remote,
            vec![
                r#"sandbox_mode="read-only""#.to_owned(),
                r#"approval_policy="never""#.to_owned(),
            ]
        );
        assert!(server_only.is_empty());
        assert_eq!(
            trusted_dir.unwrap(),
            format!(r#"projects={{{review_cwd:?}={{trust_level="trusted"}}}}"#)
        );

        // Review trust refuses the reviews root itself, outside directories, and symlinks escaping reviews_dir.
        assert_eq!(super::review_trust_config(&reviews_dir, &reviews_dir), None);
        assert_eq!(super::review_trust_config(&outside_dir, &reviews_dir), None);
        assert_eq!(super::review_trust_config(&symlink_cwd, &reviews_dir), None);

        // Normal non-auto launch remains unchanged: PermissionRequest hook kept, no overrides, review cwd untrusted.
        let (hooks, commands, remote, server_only, trusted_dir) = super::session_configs(
            "/opt/bin/swarmhub-herdr",
            true,
            false,
            false,
            LaunchRole::NotHelper,
            &[],
            Some(&review_cwd),
            Some(&reviews_dir),
            None,
        );
        assert!(hooks.iter().any(|h| h.starts_with("hooks.PermissionRequest=")), "{hooks:?}");
        assert!(commands.iter().any(|c| c.contains("review-codex-permission")), "{commands:?}");
        assert!(remote.is_empty());
        assert!(server_only.is_empty());
        assert_eq!(trusted_dir, None);

        // Review helper overrides auto_enabled: still read-only, approval_policy=never, no writable_roots.
        let writable = [scratch.path().join("auto-writable")];
        let (hooks, _commands, remote, server_only, trusted_dir) = super::session_configs(
            "/opt/bin/swarmhub-herdr",
            true,
            true,
            false,
            role,
            &writable,
            Some(&review_cwd),
            Some(&reviews_dir),
            None,
        );
        assert!(hooks.iter().all(|h| !h.starts_with("hooks.PermissionRequest=")), "{hooks:?}");
        assert_eq!(
            remote,
            vec![
                r#"sandbox_mode="read-only""#.to_owned(),
                r#"approval_policy="never""#.to_owned(),
            ]
        );
        assert!(server_only.is_empty());
        assert!(trusted_dir.is_some());
    }

    #[test]
    fn every_tool_review_rejects_extra_args_disables_auto_and_attaches_fail_closed_pre_tool_use() {
        assert!(super::check_tool_review_args(true, &[]).is_ok());
        assert!(super::check_tool_review_args(false, &[std::ffi::OsString::from("-c")]).is_ok());
        assert!(super::check_tool_review_args(true, &[std::ffi::OsString::from("-c")]).is_err());

        let writable = [std::path::PathBuf::from("/tmp/writable")];
        let expected_review_cmd = "'/opt/bin/swarmhub-herdr' review-codex-tool || exit 2";

        for role in [LaunchRole::NotHelper, LaunchRole::CodingHelper] {
            let (hooks, commands, remote, server_only, _) = super::session_configs(
                "/opt/bin/swarmhub-herdr",
                true,
                true,
                true,
                role,
                &writable,
                None,
                None,
                None,
            );
            // Auto mode and PermissionRequest must both be disabled.
            assert!(remote.is_empty(), "{role:?}: {remote:?}");
            assert!(server_only.is_empty(), "{role:?}: {server_only:?}");
            assert!(
                hooks.iter().all(|h| !h.starts_with("hooks.PermissionRequest=")),
                "{hooks:?}"
            );
            assert!(
                commands.iter().all(|c| !c.contains("review-codex-permission")),
                "{commands:?}"
            );
            // Fail-closed PreToolUse hook must be attached alongside tool-activity and registered for trust::flag.
            let pre = hooks
                .iter()
                .find(|h| h.starts_with("hooks.PreToolUse="))
                .expect("PreToolUse hook missing");
            assert!(pre.contains("tool-activity"), "{pre}");
            assert!(pre.contains("review-codex-tool || exit 2"), "{pre}");
            assert!(pre.contains(r#"onFailure="block""#), "{pre}");
            assert!(
                commands.iter().any(|c| c == expected_review_cmd),
                "trust commands missing review hook: {commands:?}"
            );
        }

        // Review helper under every_tool stays read-only AND still attaches fail-closed PreToolUse.
        let (hooks, commands, remote, server_only, _) = super::session_configs(
            "/opt/bin/swarmhub-herdr",
            true,
            true,
            true,
            LaunchRole::ReviewHelper,
            &writable,
            None,
            None,
            None,
        );
        assert_eq!(remote, super::review_configs());
        assert!(server_only.is_empty());
        assert!(hooks.iter().all(|h| !h.starts_with("hooks.PermissionRequest=")));
        assert!(commands.iter().any(|c| c == expected_review_cmd));
    }

    #[test]
    fn core_files_directory_is_read_only_and_excluded_from_codex_writable_roots() {
        let scratch = tempfile::tempdir().unwrap();
        let state = scratch.path().join("herdr-state");
        let core_files = state.join("files");
        let nested = core_files.join("sub");
        let safe_results = scratch.path().join("results");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&safe_results).unwrap();

        let writable = [
            safe_results.clone(),
            core_files.clone(),
            nested.clone(),
            state.clone(), // ancestor of core_files must also be excluded
        ];

        // Auto NotHelper launch: protects core_files as read-only, keeps safe_results writable,
        // and strips core_files, nested, and ancestor paths from both writable_roots and permissions.
        let (_, _, remote, server_only, _) = super::session_configs(
            "/opt/bin/swarmhub-herdr",
            true,
            true,
            false,
            LaunchRole::NotHelper,
            &writable,
            None,
            None,
            Some(&core_files),
        );
        assert!(remote.iter().all(|c| !c.contains("default_permissions") && !c.contains("permissions.swarmhub")));
        assert!(server_only.iter().any(|c| c == r#"default_permissions="swarmhub""#), "{server_only:?}");
        assert!(server_only.iter().any(|c| c == r#"permissions.swarmhub.extends=":workspace""#), "{server_only:?}");
        let fs_cfg = server_only
            .iter()
            .find(|c| c.starts_with("permissions.swarmhub.filesystem={"))
            .expect("filesystem permissions config");
        let canon_files = std::fs::canonicalize(&core_files).unwrap();
        assert!(fs_cfg.contains(&format!("\"{}\"=\"read\"", core_files.to_str().unwrap())), "{fs_cfg}");
        assert!(fs_cfg.contains(&format!("\"{}\"=\"read\"", canon_files.to_str().unwrap())), "{fs_cfg}");
        assert!(fs_cfg.contains(&format!("\"{}\"=\"write\"", safe_results.to_str().unwrap())), "{fs_cfg}");
        assert!(!fs_cfg.contains(&format!("\"{}\"=\"write\"", core_files.to_str().unwrap())), "{fs_cfg}");
        assert!(!fs_cfg.contains(&format!("\"{}\"=\"write\"", nested.to_str().unwrap())), "{fs_cfg}");
        assert!(!fs_cfg.contains(&format!("\"{}\"=\"write\"", state.to_str().unwrap())), "{fs_cfg}");
        let roots_cfg = server_only
            .iter()
            .find(|c| c.starts_with("sandbox_workspace_write.writable_roots="))
            .expect("writable_roots config");
        assert!(roots_cfg.contains(safe_results.to_str().unwrap()), "{roots_cfg}");
        assert!(!roots_cfg.contains(core_files.to_str().unwrap()), "{roots_cfg}");
        assert!(!roots_cfg.contains(state.to_str().unwrap()), "{roots_cfg}");

        // Normal non-auto NotHelper launch preserves stricter user ~/.codex/config.toml profiles
        // instead of forcing default_permissions="swarmhub" (extends=":workspace").
        let (_, _, remote, server_only, _) = super::session_configs(
            "/opt/bin/swarmhub-herdr",
            true,
            false,
            false,
            LaunchRole::NotHelper,
            &[],
            None,
            None,
            Some(&core_files),
        );
        assert!(remote.is_empty());
        assert!(server_only.is_empty(), "{server_only:?}");

        // ReviewHelper stays purely read-only without a :workspace permissions override.
        let (_, _, remote, server_only, _) = super::session_configs(
            "/opt/bin/swarmhub-herdr",
            true,
            true,
            false,
            LaunchRole::ReviewHelper,
            &writable,
            None,
            None,
            Some(&core_files),
        );
        assert_eq!(remote, super::review_configs());
        assert!(server_only.is_empty());

        // filter_writable_roots does not fail open when core_files contains glob metacharacters.
        let glob_core = scratch.path().join("files*glob");
        let glob_nested = glob_core.join("nested");
        std::fs::create_dir_all(&glob_nested).unwrap();
        let filtered = super::filter_writable_roots(
            &[
                safe_results.clone(),
                glob_core.clone(),
                glob_nested.clone(),
                scratch.path().to_path_buf(),
            ],
            Some(&glob_core),
        );
        assert_eq!(filtered, vec![safe_results.clone()]);

        // core_files_readonly_configs skips relative writable roots and includes canonical paths for symlinked writable roots.
        let link_results = scratch.path().join("results-link");
        std::os::unix::fs::symlink(&safe_results, &link_results).unwrap();
        let canon_results = std::fs::canonicalize(&safe_results).unwrap();
        let configs = super::core_files_readonly_configs(
            Some(&core_files),
            &[std::path::PathBuf::from("relative/dir"), link_results.clone()],
        );
        let fs_cfg = configs
            .iter()
            .find(|c| c.starts_with("permissions.swarmhub.filesystem={"))
            .unwrap();
        assert!(!fs_cfg.contains("relative/dir"), "{fs_cfg}");
        assert!(fs_cfg.contains(&format!("\"{}\"=\"write\"", link_results.to_str().unwrap())), "{fs_cfg}");
        assert!(fs_cfg.contains(&format!("\"{}\"=\"write\"", canon_results.to_str().unwrap())), "{fs_cfg}");

        // Unsafe glob / relative paths are ignored.
        assert!(super::core_files_readonly_configs(Some(std::path::Path::new("/tmp/bad*dir")), &[]).is_empty());
        assert!(super::core_files_readonly_configs(Some(std::path::Path::new("relative/files")), &[]).is_empty());
    }

    #[test]
    fn shell_env_policy_config_exports_swarmhub_session_identity() {
        let journal = std::path::Path::new("/tmp/workspace/journal.sqlite");
        let cfg = super::shell_env_policy_config(
            journal,
            "launch-key-42",
            Some("/tmp/spool"),
            Some("/tmp/results"),
        )
        .unwrap();
        assert_eq!(
            cfg,
            r#"shell_environment_policy.set={SWARMHUB_JOURNAL="/tmp/workspace/journal.sqlite",SWARMHUB_LAUNCH_KEY="launch-key-42",SWARMHUB_HELPER_SPOOL="/tmp/spool",SWARMHUB_RESULTS="/tmp/results"}"#
        );

        let minimal = super::shell_env_policy_config(journal, "launch-key-42", Some(""), Some("bad\nval"))
            .unwrap();
        assert_eq!(
            minimal,
            r#"shell_environment_policy.set={SWARMHUB_JOURNAL="/tmp/workspace/journal.sqlite",SWARMHUB_LAUNCH_KEY="launch-key-42"}"#
        );

        assert!(super::shell_env_policy_config(journal, "", None, None).is_none());
        assert!(super::shell_env_policy_config(journal, "bad\nkey", None, None).is_none());
        assert!(super::shell_env_policy_config(std::path::Path::new(""), "k", None, None).is_none());
    }

    #[test]
    fn apply_codex_rpc_security_configs_enforces_fail_closed_sandbox_and_readonly_core_files() {
        let scratch = tempfile::tempdir().unwrap();
        let core_files = scratch.path().join("herdr-core/files");
        let safe_spool = scratch.path().join("spool");
        std::fs::create_dir_all(&core_files).unwrap();
        std::fs::create_dir_all(&safe_spool).unwrap();

        let mut configs = vec![
            r#"mcp_servers.swarmhub={command="/bin/x"}"#.to_owned(),
            r#"sandbox_mode="danger-full-access""#.to_owned(),
            r#"approval_policy="never""#.to_owned(),
            r#"approvals_reviewer="auto_review""#.to_owned(),
            r#"default_permissions="user_custom""#.to_owned(),
            r#"permissions.swarmhub.extends=":full""#.to_owned(),
            r#"sandbox_workspace_write.writable_roots=["/should-be-stripped"]"#.to_owned(),
        ];

        super::apply_codex_rpc_security_configs(
            &mut configs,
            LaunchRole::NotHelper,
            Some(&core_files),
            &[safe_spool.clone(), core_files.clone()],
        );

        assert!(configs.iter().any(|c| c == r#"mcp_servers.swarmhub={command="/bin/x"}"#));
        assert!(configs.iter().any(|c| c == r#"sandbox_mode="workspace-write""#));
        assert!(configs.iter().any(|c| c == r#"approval_policy="on-request""#));
        assert!(configs.iter().any(|c| c == r#"approvals_reviewer="user""#));
        assert!(!configs.iter().any(|c| c.contains("danger-full-access")));
        assert!(!configs.iter().any(|c| c.contains("auto_review")));
        assert!(!configs.iter().any(|c| c.contains("/should-be-stripped")));

        let roots_cfg = configs
            .iter()
            .find(|c| c.starts_with("sandbox_workspace_write.writable_roots="))
            .unwrap();
        assert!(roots_cfg.contains(safe_spool.to_str().unwrap()), "{roots_cfg}");
        assert!(!roots_cfg.contains(core_files.to_str().unwrap()), "{roots_cfg}");

        let fs_cfg = configs
            .iter()
            .find(|c| c.starts_with("permissions.swarmhub.filesystem={"))
            .unwrap();
        assert!(
            fs_cfg.contains(&format!("\"{}\"=\"read\"", core_files.to_str().unwrap())),
            "{fs_cfg}"
        );
        assert!(configs.iter().any(|c| c == r#"default_permissions="swarmhub""#));
        assert!(configs.iter().any(|c| c == r#"permissions.swarmhub.extends=":workspace""#));

        // When safe_writable is empty (no configured roots, or all configured roots overlap core_files),
        // explicitly push `sandbox_workspace_write.writable_roots=[]` so `~/.codex/config.toml` cannot
        // inject `core_files` or broader writable roots.
        for empty_case in [&[][..], &[core_files.clone()][..]] {
            let mut empty_configs = vec![
                r#"sandbox_workspace_write.writable_roots=["/stale-root"]"#.to_owned(),
            ];
            super::apply_codex_rpc_security_configs(
                &mut empty_configs,
                LaunchRole::NotHelper,
                Some(&core_files),
                empty_case,
            );
            assert!(
                empty_configs
                    .iter()
                    .any(|c| c == "sandbox_workspace_write.writable_roots=[]"),
                "expected explicit empty writable_roots override, got {empty_configs:?}"
            );
            assert!(!empty_configs.iter().any(|c| c.contains("/stale-root")));
        }

        // Helpers are not rewritten by bot RPC security overrides.
        let mut review = super::review_configs();
        super::apply_codex_rpc_security_configs(
            &mut review,
            LaunchRole::ReviewHelper,
            Some(&core_files),
            &[safe_spool],
        );
        assert_eq!(review, super::review_configs());
    }
}
