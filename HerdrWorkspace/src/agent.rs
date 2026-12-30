use crate::{
    core::MAX_FILE,
    groups::{MAX_FILES, Upload},
    history,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    env,
    ffi::OsStr,
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
};

pub(crate) mod claude_preview;
pub(crate) mod claude_children;
pub(crate) mod claude_control;
pub(crate) mod claude_stream;
mod claude_missed;
pub(crate) mod claude_spool;
pub(crate) mod child_output;
pub(crate) mod process_guard;

pub(crate) const TOOL_REVIEW_ENV: &str = "SWARMHUB_REVIEW_EVERY_TOOL";
pub(crate) const CLAUDE_ROOT_PID_ENV: &str = "SWARMHUB_CLAUDE_ROOT_PID";

const MAX_TEXT: usize = 128 * 1024;
/// How long an agent waits for its Stop hook to save the reply before giving up on it.
pub(crate) const REPLY_HOOK_SECONDS: u32 = 30;
/// The activity hook only writes one line to a local socket; a slow start must not hold a tool back for long.
pub(crate) const TOOL_HOOK_SECONDS: u32 = 5;
const MAX_HOOK: usize = 1024 * 1024;

#[derive(Deserialize)]
struct ClaudeEvent {
    prompt_id: Option<String>,
    hook_event_name: String,
    last_assistant_message: Option<String>,
    session_id: Option<String>,
    transcript_path: Option<PathBuf>,
    /// What still runs in the background. Any shape: an unexpected one must not cost the reply.
    background_tasks: Option<serde_json::Value>,
}

const CLAUDE_MODELS_REQUEST: &str =
    "{\"type\":\"control_request\",\"request_id\":\"models\",\"request\":{\"subtype\":\"initialize\"}}\n";
const MAX_CLAUDE_MODELS_BYTES: usize = 512 * 1024;

struct DiscoveredClaudeModel {
    id: String,
    label: String,
    supported_efforts: Vec<crate::runtimes::CodexEffort>,
    default_effort: Option<crate::runtimes::CodexEffort>,
}

fn parse_claude_initialize_models(line: &str) -> Option<Vec<DiscoveredClaudeModel>> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("type")?.as_str()? != "control_response" {
        return None;
    }
    let response = value.get("response")?;
    if response.get("subtype")?.as_str()? != "success"
        || response.get("request_id")?.as_str()? != "models"
    {
        return None;
    }
    let items = response.get("response")?.get("models")?.as_array()?;
    let mut seen = std::collections::BTreeSet::new();
    let mut models = Vec::new();
    for item in items {
        let Some(id) = item.get("value").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if id == "default" || !crate::runtimes::ModelAgent::Claude.accepts(id) {
            continue;
        }
        let label = item
            .get("displayName")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty() && label.len() <= 160 && !label.chars().any(char::is_control))
            .unwrap_or(id);
        let resolved = item
            .get("resolvedModel")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mut supported_efforts = Vec::new();
        if item.get("supportsEffort").and_then(serde_json::Value::as_bool) == Some(true)
            && let Some(levels) = item.get("supportedEffortLevels").and_then(serde_json::Value::as_array)
        {
            for level in levels {
                if let Some(raw) = level.as_str()
                    && let Ok(token) = crate::runtimes::CodexEffort::try_from(raw.to_owned())
                    && !supported_efforts.contains(&token)
                {
                    supported_efforts.push(token);
                }
            }
        }
        let default_effort = crate::runtimes::claude_default_effort(
            resolved.unwrap_or(id),
            Some(label),
            &supported_efforts,
        );
        if seen.insert(id.to_owned()) {
            models.push(DiscoveredClaudeModel {
                id: id.to_owned(),
                label: label.to_owned(),
                supported_efforts,
                default_effort,
            });
        }
    }
    Some(models)
}

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn claude_models() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader, Read, Write};
    if env::args_os().nth(2).is_some() {
        return Err("Model discovery does not take arguments.".into());
    }
    let mut child = ChildGuard(
        crate::service::agent_command("claude", "SWARMHUB_CLAUDE_BIN")
            .args([
                "--print",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--no-session-persistence",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?,
    );
    if let Some(mut stdin) = child.0.stdin.take() {
        let _ = stdin.write_all(CLAUDE_MODELS_REQUEST.as_bytes());
        let _ = stdin.flush();
    }
    let stdout = child.0.stdout.take().ok_or("Claude Code did not expose stdout.")?;
    let mut reader = BufReader::new(stdout.take(MAX_CLAUDE_MODELS_BYTES as u64));
    let mut line = String::new();
    let mut found = None;
    while reader.read_line(&mut line)? > 0 {
        if let Some(models) = parse_claude_initialize_models(&line) {
            found = Some(models);
            break;
        }
        line.clear();
    }
    drop(child);
    let models = found.ok_or("Claude Code did not return a model list.")?;
    for model in models {
        let supported = model
            .supported_efforts
            .iter()
            .map(crate::runtimes::CodexEffort::as_str)
            .collect::<Vec<_>>()
            .join(",");
        let default = model
            .default_effort
            .as_ref()
            .map_or("", crate::runtimes::CodexEffort::as_str);
        println!("{}\t{}\t{}\t{}", model.id, model.label, supported, default);
    }
    Ok(())
}

pub fn run(command: &OsStr) -> Result<(), Box<dyn std::error::Error>> {
    match command.to_str() {
        Some("run-claude") => crate::dispatch::structured::wrapper_ended(launch_claude()),
        Some("run-codex") => crate::dispatch::structured::wrapper_ended(crate::codex_agent::launch()),
        Some("run-opencode") => crate::opencode_agent::launch(),
        Some("run-antigravity") => crate::dispatch::structured::wrapper_ended(crate::antigravity_agent::launch()),
        Some("antigravity-session") => crate::antigravity_agent::session_hook(),
        Some("antigravity-reply") => crate::antigravity_agent::capture(),
        Some("antigravity-usage") => crate::antigravity_agent::read_usage(),
        Some("run-gemini") => crate::gemini_agent::launch(),
        Some("gemini-hook") => {
            crate::gemini_agent::hook();
            Ok(())
        }
        Some("antigravity-models") => crate::antigravity_agent::models(),
        Some("claude-models") => claude_models(),
        Some("opencode-models") => crate::opencode_agent::models(),
        Some("codex-models") => crate::codex_agent::models(),
        Some("run-desktop") => crate::desktop::run(),
        Some("github-read") => crate::github_project::access::cli(),
        Some("opencode-spend") => crate::opencode_agent::spend::record(),
        Some("capture-opencode-child") => crate::opencode_agent::capture_child(),
        Some("capture-opencode-usage") => crate::opencode_agent::capture_usage(),
        Some("capture-opencode-reply") => crate::opencode_agent::capture_reply(),
        Some("capture-codex-reply") => {
            crate::codex_agent::capture_reply();
            Ok(())
        }
        Some("capture-claude-reply") => capture_claude(),
        Some("claude-statusline") => claude_status_line(),
        Some("capture-claude-shell") => claude_children::shell(),
        Some("scope-claude-stop") => claude_control::prompt(),
        Some("capture-claude-child") => claude_children::hook(),
        Some("claude-preview-hook") => {
            claude_preview::hook();
            Ok(())
        }
        Some("review-claude-tool") => {
            crate::approvals::claude_tool_hook();
            Ok(())
        }
        Some("review-claude-permission") => {
            crate::approvals::permission_hook(crate::approvals::Provider::Claude);
            Ok(())
        }
        Some("review-codex-tool") => {
            crate::approvals::codex_tool_hook();
            Ok(())
        }
        Some("review-codex-permission") => {
            crate::approvals::permission_hook(crate::approvals::Provider::Codex);
            Ok(())
        }
        Some("review-antigravity-tool") => {
            crate::approvals::antigravity_tool_hook();
            Ok(())
        }
        Some("review-antigravity-read-only") => {
            crate::approvals::antigravity_read_only_hook();
            Ok(())
        }
        Some("review-antigravity-permission") => {
            crate::approvals::antigravity_permission_hook();
            Ok(())
        }
        Some("tool-activity") => {
            crate::tool_activity::hook();
            Ok(())
        }
        Some("capture-reply") => publish("Agent", &read_input(MAX_TEXT)?),
        Some("thread-reply") => thread_reply(),
        Some("routine-result") => routine_result(),
        Some("propose-skill") => crate::skill_proposals::publish(),
        Some("propose-routine") => crate::routine_proposals::publish(),
        Some("propose-memory") => crate::memory_proposals::publish(),
        Some("propose-email") => crate::email_drafts::publish(),
        Some("worker-probe") => crate::machines::probe::cli(),
        Some("job-worker") => crate::job_worker::cli(&env::args_os().skip(2).collect::<Vec<_>>()),
        Some("fleet-policy") => crate::fleet_policy::cli(),
        Some("vault") => crate::vault::cli(),
        Some("drive-list") => crate::drive_access::cli(false),
        Some("drive-read") => crate::drive_access::cli(true),
        Some("gdrive") => crate::gdrive_integration::cli(),
        Some("gmail") => crate::gmail_integration::cli(),
        Some("version" | "--version") => crate::update::cli_version(),
        Some("update-probe") => crate::update::cli_probe(),
        Some("update-watch") => crate::update::cli_watch(),
        Some("publish-file") => publish_file(),
        Some(command @ ("publish-page" | "read-page" | "update-page")) => {
            crate::pages::run(command)
        }
        Some("group-reply") => group_reply(),
        Some("group-handoff") => crate::group_handoffs::publish(),
        Some("helper") => crate::helpers::cli::run(),
        Some("project") => crate::projects::cli::run(),
        Some("notes") => crate::project_notes::cli(),
        Some("memory") => crate::episodic_memory::cli(),
        Some("gcal") => crate::gcal_integration::cli(),
        Some("whatsapp") => crate::whatsapp_integration::cli(),
        Some("telegram") => crate::telegram_integration::cli(),
        Some("line") => crate::line_integration::cli(),
        Some("wechat") => crate::wechat_integration::cli(),
        Some("messenger") => crate::messenger_integration::cli(),
        Some("github") => crate::github_integration::cli(),
        Some(family @ ("bot" | "checkin" | "promise")) => crate::bots::cli::run(family),
        Some("dispatch") => crate::dispatch::cli(),
        Some("metrics") => crate::bots::live_watchdog::cli(),
        Some("mcp") => crate::bots::mcp::run(),
        Some("--help" | "-h") => {
            println!(
                "swarmhub-herdr [(run-claude|run-codex) [--workspace-approvals] [AGENT_ARGS...] | capture-reply | publish-file PATH | group-reply TOKEN [--draft | --question | --form] [--file PATH]...]"
            );
            println!("OpenCode V2: run-opencode [OPENCODE_ARGS...]");
            println!("Gemini CLI (beta): run-gemini [GEMINI_ARGS...]");
            println!("This program: version [--json]");
            println!("Direct threads: thread-reply TOKEN (answer on standard input)");
            println!("Groups: group-handoff TOKEN (to and task JSON on standard input)");
            println!(
                "Routines: routine-result TOKEN succeeded|failed [--page ID REVISION] (outcome on standard input)"
            );
            println!(
                "Proposals: propose-routine (name, task, and schedule JSON on standard input)"
            );
            println!("Google Drive (granted sessions): drive-list [FOLDER] | drive-read FILE");
            println!("Gmail (granted bots): gmail search|read|thread|wait-code");
            println!("Memory: propose-memory (one preference or instruction on standard input)");
            println!("Email drafts: propose-email (to, subject, and body JSON on standard input)");
            println!(
                "Skills: propose-skill (name, summary, and instructions JSON on standard input)"
            );
            println!("Pages: publish-page TITLE, read-page PAGE_ID, update-page PAGE_ID REVISION");
            println!("{}", crate::fleet_policy::USAGE);
            println!("{}", crate::machines::probe::USAGE);
            println!("{}", crate::job_worker::USAGE);
            println!("{}", crate::vault::USAGE);
            println!("{}", crate::helpers::cli::USAGE);
            println!("{}", crate::projects::cli::USAGE);
            println!("{}", crate::project_notes::CLI_USAGE);
            println!("{}", crate::episodic_memory::CLI_USAGE);
            println!("{}", crate::gcal_integration::CLI_USAGE);
            println!("{}", crate::gdrive_integration::CLI_USAGE);
            println!("{}", crate::whatsapp_integration::CLI_USAGE);
            println!("{}", crate::telegram_integration::CLI_USAGE);
            println!("{}", crate::line_integration::CLI_USAGE);
            println!("{}", crate::wechat_integration::CLI_USAGE);
            println!("{}", crate::messenger_integration::CLI_USAGE);
            println!("{}", crate::github_integration::CLI_USAGE);
            println!("{}", crate::bots::cli::USAGE);
            println!("{}", crate::bots::live_watchdog::CLI_USAGE);
            println!("MCP server (stdio JSON-RPC 2.0): mcp");
            Ok(())
        }
        _ => Err("Unknown command. Run swarmhub-herdr --help.".into()),
    }
}

fn routine_result() -> Result<(), Box<dyn std::error::Error>> {
    use crate::routines::Outcome;
    const USAGE: &str =
        "Usage: swarmhub-herdr routine-result TOKEN succeeded|failed [--page ID REVISION]";
    let (journal, launch) = session()?;
    let mut args = env::args_os().skip(2);
    let token = args
        .next()
        .and_then(|token| token.into_string().ok())
        .filter(|token| token.len() == 32 && token.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or(USAGE)?;
    let outcome = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("succeeded") => Outcome::Succeeded,
        Some("failed") => Outcome::Failed,
        _ => return Err(USAGE.into()),
    };
    let page = match args.next().as_deref() {
        None => None,
        Some(flag) if flag == "--page" => {
            let mut positive = || {
                args.next()
                    .and_then(|v| v.into_string().ok()?.parse::<i64>().ok())
                    .filter(|v| *v > 0)
                    .ok_or(USAGE)
            };
            let page = (positive()?, positive()?);
            if args.next().is_some() {
                return Err(USAGE.into());
            }
            Some(page)
        }
        _ => return Err(USAGE.into()),
    };
    let text = read_input(MAX_TEXT)?;
    if text.trim().is_empty() {
        return Err("Enter a routine outcome on standard input.".into());
    }
    if !crate::routines::publish_result(&journal, &launch, &token, outcome, &text, page)
        .map_err(|_| "Could not save the routine outcome.")?
    {
        return Err(
            "This run or Page revision is unavailable, or the outcome was already saved.".into(),
        );
    }
    println!("Routine outcome saved.");
    Ok(())
}

fn thread_reply() -> Result<(), Box<dyn std::error::Error>> {
    let (journal, launch) = session()?;
    let mut args = env::args_os().skip(2);
    let token = args
        .next()
        .and_then(|token| token.into_string().ok())
        .filter(|token| {
            args.next().is_none()
                && token.len() == 32
                && token.bytes().all(|c| c.is_ascii_hexdigit())
        })
        .ok_or("Usage: swarmhub-herdr thread-reply TOKEN")?;
    let text = read_input(MAX_TEXT)?;
    if text.trim().is_empty() {
        return Err("Enter the thread answer on standard input.".into());
    }
    if !history::publish_thread_answer(&journal, &launch, &token, &text)
        .map_err(|_| "Could not save the thread answer.")?
    {
        return Err("This thread reply link is unavailable, or has already been used.".into());
    }
    println!("Answer posted to the SwarmHub thread.");
    Ok(())
}

fn group_reply() -> Result<(), Box<dyn std::error::Error>> {
    let (journal, key) = session()?;
    let mut args = env::args_os().skip(2);
    let token = args
        .next()
        .and_then(|token| token.into_string().ok())
        .filter(|token| token.len() == 32 && token.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or("A workspace group reply token is required.")?;
    let mut paths = Vec::new();
    let mut question = false;
    let mut form = false;
    let mut draft = false;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--question") if !question => question = true,
            Some("--form") if !form => form = true,
            Some("--draft") if !draft => draft = true,
            Some("--file") if paths.len() < MAX_FILES => {
                paths.push(PathBuf::from(args.next().ok_or("Provide a file path after --file.")?));
            }
            _ => return Err("Usage: swarmhub-herdr group-reply TOKEN [--draft | --question | --form] [--file PATH]... (up to four files)".into()),
        }
    }
    if draft {
        if question || form || !paths.is_empty() {
            return Err("Use --draft by itself to post a progress update.".into());
        }
        let text = read_input(crate::groups::DRAFT_BYTES)?;
        if text.trim().is_empty()
            || text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
        {
            return Err("Write a plain-text progress update on standard input.".into());
        }
        if !crate::groups::publish_group_draft(&journal, &key, &token, text.trim())
            .map_err(|_| "Could not post the group progress update.")?
        {
            return Err("This reply link is not available for this agent.".into());
        }
        println!("Progress update posted to the SwarmHub group.");
        return Ok(());
    }
    if form && (question || !paths.is_empty()) {
        return Err("A group form is a separate reply. Use --form without other options.".into());
    }
    let text = read_input(if form {
        8192
    } else if question {
        1024
    } else {
        MAX_TEXT
    })?;
    let form = form
        .then(|| crate::group_forms::Form::parse(&text))
        .transpose()?;
    if question && text.trim().is_empty() {
        return Err("Enter the question on standard input.".into());
    }
    if text.trim().is_empty() && paths.is_empty() {
        return Err("Enter a group reply on standard input or attach a file.".into());
    }
    let mut remaining = MAX_FILE;
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let file = read_artifact(&path, remaining)?;
        remaining -= file.data.len();
        files.push(file);
    }
    let reply = form
        .as_ref()
        .map(|form| form.title.as_str())
        .unwrap_or_else(|| if text.trim().is_empty() { "" } else { &text });
    let form_json = form.as_ref().map(serde_json::to_string).transpose()?;
    if !crate::groups::publish_group_reply(
        &journal,
        &key,
        &token,
        reply,
        &files,
        question || form.is_some(),
        form_json.as_deref(),
    )
    .map_err(|_| "Could not save the group reply.")?
    {
        return Err("This reply link is not available for this agent.".into());
    }
    println!("Reply posted to the SwarmHub group.");
    Ok(())
}

fn publish_file() -> Result<(), Box<dyn std::error::Error>> {
    let (journal, key) = session()?;
    let mut args = env::args_os().skip(2);
    let path = args
        .next()
        .map(PathBuf::from)
        .filter(|_| args.next().is_none())
        .ok_or("Usage: swarmhub-herdr publish-file PATH")?;
    let file = read_artifact(&path, MAX_FILE)?;
    if history::publish_artifact(&journal, &key, &file.name, &file.data)
        .map_err(|_| "Could not save the file.")?
        .is_none()
    {
        return Err("This agent launch is no longer registered in the workspace.".into());
    }
    println!("Published {} to the SwarmHub Library.", file.name);
    Ok(())
}

fn read_artifact(path: &Path, limit: usize) -> Result<Upload, Box<dyn std::error::Error>> {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|name| crate::core::valid_filename(name))
        .ok_or("Use a file with a valid UTF-8 name of up to 180 bytes.")?;
    // Reject symbolic links and avoid hanging on FIFOs before fstat.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    let limit = limit as u64;
    if !metadata.is_file() {
        return Err("Only regular files can be published.".into());
    }
    if metadata.len() > limit {
        return Err("The files exceed the 8 MiB limit.".into());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err("The files exceed the 8 MiB limit.".into());
    }
    Ok(Upload {
        name: name.into(),
        data: bytes.into(),
    })
}

fn launch_claude() -> Result<(), Box<dyn std::error::Error>> {
    let (journal, launch_key) = session()?;
    let role = crate::codex_agent::launch_role(&journal, &launch_key);
    if role == crate::codex_agent::LaunchRole::Unresolved {
        return Err("Cannot verify the Claude launch identity.".into());
    }
    let review_launch = role == crate::codex_agent::LaunchRole::ReviewHelper;
    let mut path = env::current_exe()?;
    let mut args: Vec<_> = env::args_os().skip(2).collect();
    if review_launch {
        path = crate::helpers::resolve_review_publisher(&mut args, path)?;
    }
    let executable = path
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .ok_or("The workspace binary path must be UTF-8.")?;
    let approvals = args
        .first()
        .is_some_and(|arg| arg == "--workspace-approvals");
    if approvals {
        args.remove(0);
    }
    let every_tool = env::var(TOOL_REVIEW_ENV).as_deref() == Ok("1");
    let preview = args.first().is_some_and(|arg| arg == claude_preview::FLAG);
    if preview {
        args.remove(0);
    }
    if every_tool && !args.is_empty() {
        return Err("Use the standard Claude launch arguments when every tool call requires approval.".into());
    }
    if args.iter().any(|arg| {
        arg == "--settings"
            || arg
                .to_str()
                .is_some_and(|arg| arg.starts_with("--settings="))
    }) {
        return Err("run-claude reserves --settings for its reply hook. Use Claude's normal config files for other settings.".into());
    }
    let plain = args.is_empty();
    // The id of the session, when this launch speaks stream-json instead of having a terminal.
    let stream = {
        use crate::dispatch::structured::{Protocol, pinned};
        match pinned(&history::connection(&journal)?, &launch_key)? {
            Some(Protocol::Claude) if plain => Some(claude_stream::random_uuid()?),
            Some(_) => return Err("Incompatible Claude stream launch.".into()),
            None => None,
        }
    };
    let claude_agent = crate::runtimes::ModelAgent::Claude;
    let has_env_model = claude_agent.env_model()?.is_some();
    claude_agent.add_model_arg(&mut args)?;
    if review_launch {
        if !has_env_model {
            return Err(crate::helpers::REVIEW_UNVERIFIED.into());
        }
        crate::helpers::verify_wrapper_review(&journal, &launch_key, claude_agent, plain, &args)?;
    }
    let hook = format!("{} capture-claude-reply", shell_quote(executable));
    let mut settings = json!({
        "hooks": {
            "Stop": [{
                // Saving the reply waits on the journal's disk; a busy disk has taken longer than 5 s.
                "hooks":[{ "type":"command","command":hook,"timeout":REPLY_HOOK_SECONDS }]
            }]
        }
    });
    // Tool calls show as activity while the reply is still being written (`tool_activity`).
    let activity = format!("{} tool-activity", shell_quote(executable));
    for event in ["PreToolUse", "PostToolUse", "PostToolUseFailure"] {
        settings["hooks"][event] = json!([{
            "hooks":[{"type":"command","command":activity,"timeout":TOOL_HOOK_SECONDS}]
        }]);
    }
    let child_hook = json!({"type":"command","command":format!("{} capture-claude-child", shell_quote(executable)),"timeout":TOOL_HOOK_SECONDS});
    for event in ["SubagentStart", "SubagentStop"] {
        settings["hooks"][event] = json!([{"hooks":[child_hook]}]);
    }
    // The end of a sub-agent is said once. Like a reply, it waits for a busy disk.
    settings["hooks"]["SubagentStop"][0]["hooks"][0]["timeout"] = json!(REPLY_HOOK_SECONDS);
    settings["hooks"]["PostToolUse"].as_array_mut().unwrap().push(json!({"matcher":"^(Agent|Task|SendMessage|TaskStop)$","hooks":[child_hook]}));
    let shell_hook = json!({"type":"command","command":format!("{} capture-claude-shell", shell_quote(executable)),"timeout":TOOL_HOOK_SECONDS});
    for event in ["PostToolUse", "PostToolUseFailure"] {
        settings["hooks"][event].as_array_mut().unwrap().push(json!({"matcher":"^Bash$","hooks":[shell_hook]}));
    }
    if every_tool {
        let command = format!("{} review-claude-tool || exit 2", shell_quote(executable));
        settings["hooks"]["PreToolUse"][0]["hooks"].as_array_mut().unwrap().push(
            json!({"type":"command","command":command,"timeout":55,"onFailure":"block"})
        );
    }
    // Keep review launches read-only even when per-tool approval is enabled.
    let review_helper = review_launch;
    // Custom templates can supply their own launch and permission arguments.
    let auto_mode = configure_claude_auto(
        &mut settings,
        !every_tool && !review_launch && crate::bot_agent_settings::project_auto(),
        plain,
        &crate::bot_agent_settings::auto_writable_dirs(),
    );
    configure_claude_review(&mut settings, review_helper);
    deny_instead_of_prompting(
        &mut settings,
        every_tool,
        role == crate::codex_agent::LaunchRole::CodingHelper,
        auto_mode,
    );
    // Both deny settings interpret glob characters. Skip paths that can't be used literally in both.
    if let Some(files) = crate::service::core_files_directory()
        && let Some(path) = files.to_str()
        && !path.chars().any(|c| c.is_control() || r"\*?[]{}".contains(c))
    {
        // The outside-read prompt checks working directories. Keep this one read-only for
        // both Claude's file tools and its sandboxed shell, even in acceptEdits mode.
        settings["permissions"]["additionalDirectories"] = json!([path]);
        // Claude permission rules use two leading slashes for absolute paths.
        settings["permissions"]["deny"] = json!([format!("Edit(/{path}/**)")]);
        settings["sandbox"]["filesystem"]["denyWrite"] = json!([path]);
    }
    if approvals && !auto_mode && !every_tool && !review_launch {
        let command = format!("{} review-claude-permission", shell_quote(executable));
        settings["hooks"]["PermissionRequest"] =
            json!([{"hooks":[{"type":"command","command":command,"timeout":55}]}]);
    }
    let (status_line, theirs) = status_line_settings(
        executable,
        own_status_line(&claude_config_dir()),
    );
    settings["statusLine"] = status_line;
    turn_off_setup_offer(&mut settings);
    claude_agent.add_effort_arg(&mut args, plain);
    // A one-time settings notice would hold the task at a dialog nobody sees (`first_time::NOTICES`).
    crate::first_time::answer_claude_notices(&journal);
    // Pre-trust SwarmHub-managed working directories (bots root, bot workspaces, repos, worktrees,
    // and isolated review folders) so Claude Code helpers never block on the folder-trust dialog.
    if let Ok(cwd) = env::current_dir() {
        let _ = crate::first_time::trust_claude_folder(&journal, &cwd);
    }
    let mut command =
        crate::service::agent_command("claude", "SWARMHUB_CLAUDE_BIN");
    claude_preview::configure(
        // The preview is for a terminal, and names the session itself.
        preview && stream.is_none(),
        executable,
        &launch_key,
        &mut settings,
        &mut args,
        &mut command,
    );
    let prompt_hooks = settings["hooks"].as_object_mut().unwrap()
        .entry("UserPromptSubmit").or_insert_with(|| json!([]));
    prompt_hooks.as_array_mut().unwrap().push(json!({"hooks":[{
        "type":"command","command":format!("{} scope-claude-stop", shell_quote(executable)), "timeout":TOOL_HOOK_SECONDS
    }]}));
    command.args(claude_permission_args(every_tool, review_helper, auto_mode));
    command.args(claude_chrome_args(&args));
    if !review_launch && env::var("SWARMHUB_DISABLE_MCP").as_deref() != Ok("1") {
        let browser = crate::browser_box::browser_for(&journal, &launch_key);
        allow_claude_mcp(&mut settings, every_tool, browser);
        command.args(["--mcp-config", &claude_mcp_config(executable, browser)]);
    }
    pass_status_line(&mut command, theirs);
    command
        .env("SWARMHUB_CLAUDE_CHILD_HOOKS", "1")
        .env(claude_control::ENABLED, "1")
        .env_remove(crate::runtimes::MODEL_ENV)
        .env_remove(crate::runtimes::EFFORT_ENV)
        .env_remove(crate::TOKEN_ENV)
        .args(["--settings", &settings.to_string()])
        .args(args);
    if let Some(session) = stream {
        command.args(claude_stream::args(&session));
        return claude_stream::launch(&command, &journal, &launch_key, &session);
    }
    Err(command
        .env(CLAUDE_ROOT_PID_ENV, std::process::id().to_string())
        .exec()
        .into())
}

/// Claude Code offers to set up auto mode in a dialog at the end of a turn, where nobody may be looking.
/// This documented setting turns off that offer and its command (code.claude.com/docs/en/auto-mode-config).
/// It goes in with `--settings`, so it holds for this session only and leaves auto mode's rules, the
/// permissions and the person's own settings files as they are. Other overrides in `settings` stay.
fn turn_off_setup_offer(settings: &mut serde_json::Value) {
    settings["skillOverrides"]["auto-mode-setup"] = json!("off");
}

/// The person's own status line command, which SwarmHub's status line runs on the same input and shows.
const STATUS_LINE_ENV: &str = "SWARMHUB_CLAUDE_STATUS_LINE";

/// Claude Code's settings folder: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub(crate) fn claude_config_dir() -> PathBuf {
    env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|folder| !folder.is_empty())
        .map(PathBuf::from)
        .filter(|folder| folder.is_absolute())
        .unwrap_or_else(|| env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".claude"))
}

/// The `statusLine` the person set in their own user settings, and only there. A project folder's settings are
/// never read: `--settings` skips Claude Code's folder-trust check, so a cloned repository's line would run
/// unasked. With `disableAllHooks` set, theirs does not run either.
fn own_status_line(config: &Path) -> Option<serde_json::Value> {
    let settings: serde_json::Value = serde_json::from_slice(&std::fs::read(config.join("settings.json")).ok()?).ok()?;
    if settings.get("disableAllHooks").and_then(|flag| flag.as_bool()) == Some(true) {
        return None;
    }
    Some(settings.get("statusLine")?.clone()).filter(|line| line.is_object())
}

/// SwarmHub's status line reads the subscription's usage limits from Claude Code's input (`ai_quota`). It keeps
/// the person's own line's options and shows its output; their command goes back as the second value.
fn status_line_settings(executable: &str, own: Option<serde_json::Value>) -> (serde_json::Value, Option<String>) {
    let ours = format!("{} claude-statusline", shell_quote(executable));
    let theirs = own.as_ref().and_then(|line| line["command"].as_str()).map(str::to_owned)
        .filter(|command| !command.trim().is_empty() && !command.contains("claude-statusline"));
    let mut line = own.filter(|_| theirs.is_some()).unwrap_or_else(|| json!({}));
    line["type"] = json!("command");
    line["command"] = json!(ours);
    (line, theirs)
}

/// The person's own status line reaches SwarmHub's through the agent's environment; with none, an inherited
/// value (a SwarmHub agent started from another's shell) must not run instead.
fn pass_status_line(command: &mut std::process::Command, theirs: Option<String>) {
    match theirs {
        Some(theirs) => command.env(STATUS_LINE_ENV, theirs),
        None => command.env_remove(STATUS_LINE_ENV),
    };
}

/// The status line command: starts the person's own line first (it owns what the footer shows), then saves the
/// usage limits in its input, then prints their line's output or a short summary. Saving never fails the footer;
/// a reading that cannot be saved within a moment is skipped.
fn claude_status_line() -> Result<(), Box<dyn std::error::Error>> {
    let raw = read_input(MAX_HOOK)?;
    let theirs = match env::var_os(STATUS_LINE_ENV) {
        Some(command) => {
            use std::io::Write;
            let mut child = std::process::Command::new("/bin/sh")
                .arg("-c").arg(command)
                .stdin(std::process::Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(raw.as_bytes());
            }
            Some(child)
        }
        None => None,
    };
    let status: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
    if status["context_window"].is_object() && let Ok((journal, launch)) = session() {
        let _ = crate::session_usage::save_claude_helper(&journal, &launch, &status);
    }
    if status["rate_limits"].is_object()
        && let Ok((journal, launch)) = session()
        && let Some(home) = env::var_os("HOME").map(PathBuf::from)
        && let Some(data) = journal.parent()
    {
        let who = crate::ai_quota::cached_claude_account(&data.join("claude-account.json"), &crate::first_time::claude_file(&home));
        let _ = crate::ai_quota::save_claude(&journal, &launch, &status, &who);
    }
    match theirs {
        Some(mut child) => { child.wait()?; }
        None => if let Some(summary) = crate::ai_quota::claude_summary(&status) {
            println!("{summary}");
        },
    }
    Ok(())
}

fn claude_mcp_config(executable: &str, browser: bool) -> String {
    let mut servers = json!({"swarmhub": {"command": executable, "args": ["mcp"]}});
    if browser {
        servers[crate::browser_box::SERVER] = json!({"command": executable, "args": ["mcp-browser"]});
    }
    json!({"mcpServers": servers}).to_string()
}

/// Ordinary launches allow the built-in tools. Reviewed launches ask for each call.
fn allow_claude_mcp(settings: &mut serde_json::Value, every_tool: bool, browser: bool) {
    let rules = [(!every_tool, "mcp__swarmhub__*"), (!every_tool && browser, "mcp__swarmhub_browser__*")];
    let rules: Vec<_> = rules.into_iter().filter_map(|(wanted, rule)| wanted.then(|| json!(rule))).collect();
    if rules.is_empty() {
        return;
    }
    let permissions = settings
        .as_object_mut()
        .expect("settings object")
        .entry("permissions")
        .or_insert_with(|| json!({}));
    let allow = permissions
        .as_object_mut()
        .expect("permissions object")
        .entry("allow")
        .or_insert_with(|| json!([]));
    if let Some(list) = allow.as_array_mut() {
        for rule in rules {
            if !list.contains(&rule) {
                list.push(rule);
            }
        }
    }
}

fn configure_claude_auto(
    settings: &mut serde_json::Value,
    auto: bool,
    plain: bool,
    writable: &[PathBuf],
) -> bool {
    if !auto || !plain {
        return false;
    }
    settings["permissions"]["defaultMode"] = json!("acceptEdits");
    let mut sandbox = json!({"enabled": true, "autoAllowBashIfSandboxed": true});
    let allow_write: Vec<&str> = writable.iter().filter_map(|p| p.to_str()).collect();
    if !allow_write.is_empty() {
        sandbox["filesystem"] = json!({"allowWrite": allow_write});
    }
    settings["sandbox"] = sandbox;
    true
}

/// Nobody sits at the terminal of a helper or of a bot in auto mode, so a permission prompt there would hold the
/// session until a person finds it. With this setting Claude Code refuses such a call, says why, and the turn goes
/// on. `PermissionRequest` hooks are still asked first, so SwarmHub's own approvals work as before.
///
/// Claude Code reads the key since 2.1.319. Older versions ignore a key they do not know, here as in
/// `skillOverrides`, and keep the rest of the settings (tried with 2.1.318), so no version is looked up.
fn deny_instead_of_prompting(
    settings: &mut serde_json::Value,
    every_tool: bool,
    coding_helper: bool,
    auto_mode: bool,
) {
    // With per-tool review the person answers each call, and a bot without auto mode is asked about in its terminal.
    if !every_tool && (coding_helper || auto_mode) {
        settings["permissions"]["denyInsteadOfPrompting"] = json!(true);
    }
}

fn configure_claude_review(settings: &mut serde_json::Value, review_helper: bool) {
    if !review_helper {
        return;
    }
    let permissions = settings
        .as_object_mut()
        .expect("settings object")
        .entry("permissions")
        .or_insert_with(|| json!({}));
    let allow = permissions
        .as_object_mut()
        .expect("permissions object")
        .entry("allow")
        .or_insert_with(|| json!([]));
    if let Some(list) = allow.as_array_mut() {
        for rule in ["Read", "Glob", "Grep"] {
            let value = json!(rule);
            if !list.contains(&value) {
                list.push(value);
            }
        }
    }
}

fn claude_permission_args(
    every_tool: bool,
    review_helper: bool,
    auto_mode: bool,
) -> Vec<&'static str> {
    if review_helper {
        vec![
            "--tools",
            "Read,Glob,Grep",
            "--permission-mode",
            "dontAsk",
            "--strict-mcp-config",
        ]
    } else if every_tool {
        vec!["--permission-mode", "default"]
    } else if auto_mode {
        vec!["--permission-mode", "auto"]
    } else {
        Vec::new()
    }
}

/// Disable Claude Code's built-in Chrome extension integration unless explicitly passed in `args`.
/// SwarmHub exposes Browser Box via the `swarmhub_browser` MCP server; without `--no-chrome`,
/// Claude Code can block headless bots and helpers at a first-run "use browser tools" prompt.
fn claude_chrome_args(args: &[std::ffi::OsString]) -> Vec<&'static str> {
    if args.iter().any(|arg| arg == "--chrome" || arg == "--no-chrome") {
        Vec::new()
    } else {
        vec!["--no-chrome"]
    }
}

pub(crate) fn claude_hook_process_allowed() -> bool {
    let matcher = process_guard::AgentMatcher::claude(env::var_os("SWARMHUB_CLAUDE_BIN"));
    process_guard::verify_current_process(CLAUDE_ROOT_PID_ENV, None, &matcher)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublishStopOutcome {
    Empty,
    Saved,
    Spooled,
}

fn capture_claude() -> Result<(), Box<dyn std::error::Error>> {
    if !claude_hook_process_allowed() {
        return Ok(());
    }
    let began = history::now();
    let payload: ClaudeEvent = serde_json::from_str(&read_input(MAX_HOOK)?)?;
    if payload.hook_event_name == "Stop" {
        if let Some(prompt) = payload.prompt_id.as_deref()
            && let Ok((journal, key)) = session()
        {
            claude_control::finished(&journal, &key, prompt);
        }
        let mut spooled = false;
        let result = match payload.last_assistant_message.as_deref() {
            None => Ok(()),
            Some(text) => {
                let (journal, key) = session()?;
                match publish_claude_stop_reply(
                    &journal,
                    &key,
                    text,
                    payload.session_id.as_deref(),
                    payload.prompt_id.as_deref(),
                    payload.transcript_path.as_deref(),
                    began,
                    PUBLISH_RETRY_WINDOW,
                ) {
                    Ok(PublishStopOutcome::Empty | PublishStopOutcome::Saved) => Ok(()),
                    Ok(PublishStopOutcome::Spooled) => {
                        spooled = true;
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
        };
        // The reply is saved first; what still runs in the background is an extra.
        // Skip extra SQLite writes when we just spooled because the journal is busy/stalled.
        if !spooled
            && let Ok((journal, key)) = session()
            && let Ok(db) = history::connection(&journal)
        {
            let tasks = payload.background_tasks.as_ref();
            let _ = crate::background_commands::claude_stopped(&db, &key, tasks);
            if let Some(session_id) = payload.session_id.as_deref() {
                let _ = claude_children::parent_stopped(&db, &journal, &key, session_id, tasks, began);
            }
        }
        if let Some(session_id) = payload.session_id {
            claude_preview::clear(session_id);
        }
        // Only after this turn's own reply is safe in the journal: replies of earlier turns
        // whose hook could not save them. When spooled, the daemon drain runs recovery using
        // the transcript_path stored in the spool entry.
        if result.is_ok()
            && !spooled
            && let Some(transcript) = payload.transcript_path.as_deref()
            && let Ok((journal, key)) = session()
            && let Err(error) = claude_missed::recover(&journal, &key, transcript)
        {
            eprintln!("Claude reply recovery will retry after the next turn: {error}");
        }
        result?;
    }
    Ok(())
}

pub(crate) fn session() -> Result<(PathBuf, String), Box<dyn std::error::Error>> {
    let path = env::var_os("SWARMHUB_JOURNAL")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("Launch this agent from the SwarmHub workspace.")?;
    let key = env::var("SWARMHUB_LAUNCH_KEY")?;
    if key.len() != 32 || !key.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("A valid workspace launch identity is required.".into());
    }
    Ok((path, key))
}

fn publish(source: &str, text: &str) -> Result<(), Box<dyn std::error::Error>> {
    if text.trim().is_empty() {
        return Ok(());
    }
    if text.len() > MAX_TEXT {
        return Err("The reply exceeds 128 KiB and remains available in the agent.".into());
    }
    let (path, key) = session()?;
    if !publish_with_retry(&path, &key, source, text, None, PUBLISH_RETRY_WINDOW)
        .map_err(|_| "Could not save the agent reply.")?
    {
        return Err("This agent launch is no longer registered in the workspace.".into());
    }
    Ok(())
}

/// Total retry budget for keyed Stop hook publishes before falling back to the local spool.
/// Bounded well below `REPLY_HOOK_SECONDS` (30 s) so spooling completes with >20 s headroom.
const PUBLISH_RETRY_WINDOW: std::time::Duration = std::time::Duration::from_secs(8);
/// Per-attempt SQLite busy timeout cap for keyed publishes (fits cleanly inside `PUBLISH_RETRY_WINDOW`).
const PUBLISH_KEYED_ATTEMPT_CAP: std::time::Duration = std::time::Duration::from_secs(4);

const _: () = {
    assert!(REPLY_HOOK_SECONDS >= 10);
    assert!(PUBLISH_KEYED_ATTEMPT_CAP.as_secs() <= PUBLISH_RETRY_WINDOW.as_secs());
    assert!(
        PUBLISH_RETRY_WINDOW.as_secs() + PUBLISH_KEYED_ATTEMPT_CAP.as_secs()
            < REPLY_HOOK_SECONDS as u64
    );
};

/// Saves a reply with bounded retries when an idempotency `event` key is present.
fn publish_with_retry_outcome(
    path: &Path,
    key: &str,
    source: &str,
    text: &str,
    event: Option<&str>,
    window: std::time::Duration,
) -> history::ReplyPublishOutcome {
    let started = std::time::Instant::now();
    let mut attempt: u64 = 0;
    loop {
        let attempt_wait = if event.is_some() {
            window
                .saturating_sub(started.elapsed())
                .min(PUBLISH_KEYED_ATTEMPT_CAP)
        } else {
            std::time::Duration::from_secs(u64::from(REPLY_HOOK_SECONDS).saturating_sub(10))
        };
        match history::publish_claude_hook_reply(path, key, source, text, event, attempt_wait) {
            history::ReplyPublishOutcome::TransientError
                if event.is_some() && started.elapsed() < window =>
            {
                attempt += 1;
                let remaining = window.saturating_sub(started.elapsed());
                let sleep_for =
                    std::time::Duration::from_millis((100 * attempt).min(1_000)).min(remaining);
                if !sleep_for.is_zero() {
                    std::thread::sleep(sleep_for);
                }
            }
            outcome => return outcome,
        }
    }
}

/// Saves a reply. With an event key a failed save is tried again: the key keeps a save that did commit from
/// being stored twice. Without one, a second try could duplicate the reply.
fn publish_with_retry(
    path: &Path,
    key: &str,
    source: &str,
    text: &str,
    event: Option<&str>,
    window: std::time::Duration,
) -> Result<bool, history::StoreError> {
    match publish_with_retry_outcome(path, key, source, text, event, window) {
        history::ReplyPublishOutcome::Saved => Ok(true),
        history::ReplyPublishOutcome::LaunchNotFound => Ok(false),
        history::ReplyPublishOutcome::TransientError
        | history::ReplyPublishOutcome::PermanentError => Err(history::StoreError),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn publish_claude_stop_reply(
    journal: &Path,
    key: &str,
    text: &str,
    session_id: Option<&str>,
    prompt_id: Option<&str>,
    transcript_path: Option<&Path>,
    at_ms: i64,
    retry_window: std::time::Duration,
) -> Result<PublishStopOutcome, Box<dyn std::error::Error>> {
    if text.trim().is_empty() {
        return Ok(PublishStopOutcome::Empty);
    }
    if text.len() > MAX_TEXT {
        return Err("The reply exceeds 128 KiB and remains available in the agent.".into());
    }
    let event = claude_spool::event_key(key, session_id, prompt_id, text, at_ms);
    match publish_with_retry_outcome(
        journal,
        key,
        "Claude Code",
        text,
        Some(&event),
        retry_window,
    ) {
        history::ReplyPublishOutcome::Saved => Ok(PublishStopOutcome::Saved),
        history::ReplyPublishOutcome::LaunchNotFound => {
            Err("This agent launch is no longer registered in the workspace.".into())
        }
        history::ReplyPublishOutcome::TransientError => {
            let entry = claude_spool::SpoolEntry {
                launch_key: key.to_owned(),
                source: "Claude Code".to_owned(),
                text: text.to_owned(),
                event_key: event,
                transcript_path: transcript_path.map(Path::to_path_buf),
                at_ms,
            };
            match claude_spool::write_entry(journal, &entry) {
                Ok(spooled_path) => {
                    eprintln!(
                        "Claude Code reply spooled for workspace retry (journal busy/unavailable): {}",
                        spooled_path
                            .file_name()
                            .and_then(OsStr::to_str)
                            .unwrap_or("entry")
                    );
                    Ok(PublishStopOutcome::Spooled)
                }
                Err(spool_err) => {
                    eprintln!(
                        "Failed to spool Claude Code reply after transient journal error: {spool_err}"
                    );
                    Err("Could not save or spool the agent reply.".into())
                }
            }
        }
        history::ReplyPublishOutcome::PermanentError => {
            Err("Could not save the agent reply.".into())
        }
    }
}

pub(crate) fn read_input(limit: usize) -> Result<String, Box<dyn std::error::Error>> {
    let mut value = String::new();
    io::stdin()
        .lock()
        .take((limit + 1) as u64)
        .read_to_string(&mut value)?;
    if value.len() > limit {
        return Err("The reply hook input is too large.".into());
    }
    Ok(value)
}

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod auto_tests {
    use super::configure_claude_auto;
    use serde_json::json;

    #[test]
    fn only_unattended_sessions_are_refused_instead_of_asked() {
        for (every_tool, coding_helper, auto_mode, expected) in [
            (false, true, true, true),
            (false, true, false, true),
            (false, false, true, true),
            (false, false, false, false),
            (true, true, true, false),
            (true, true, false, false),
            (true, false, true, false),
            (true, false, false, false),
        ] {
            let mut settings = json!({"permissions": {"deny": ["Edit(/x/**)"]}});
            super::deny_instead_of_prompting(&mut settings, every_tool, coding_helper, auto_mode);
            let case = format!("every tool: {every_tool}, helper: {coding_helper}, auto: {auto_mode}");
            let set = settings["permissions"].get("denyInsteadOfPrompting");
            assert_eq!(set, expected.then_some(&json!(true)), "{case}");
            assert_eq!(settings["permissions"]["deny"], json!(["Edit(/x/**)"]), "{case}");
        }
    }

    #[test]
    fn claude_auto_mode_sets_accept_edits_and_writable_sandbox_dirs() {
        let mut off = json!({});
        assert!(!configure_claude_auto(&mut off, false, true, &[]));
        assert_eq!(off, json!({}));

        let mut custom = json!({});
        assert!(!configure_claude_auto(&mut custom, true, false, &[]));
        assert_eq!(custom, json!({}));

        let scratch = tempfile::tempdir().unwrap();
        let spool = scratch.path().join(".swarmhub-helpers");
        std::fs::create_dir_all(&spool).unwrap();
        let mut settings = json!({});
        assert!(configure_claude_auto(
            &mut settings,
            true,
            true,
            std::slice::from_ref(&spool),
        ));
        assert_eq!(settings["permissions"]["defaultMode"], "acceptEdits");
        assert_eq!(settings["sandbox"]["enabled"], true);
        assert_eq!(settings["sandbox"]["autoAllowBashIfSandboxed"], true);
        assert_eq!(
            settings["sandbox"]["filesystem"]["allowWrite"],
            json!([spool.to_str().unwrap()])
        );
    }

    #[test]
    fn claude_mcp_config_registers_swarmhub_and_allows_tools() {
        let cfg: serde_json::Value =
            serde_json::from_str(&super::claude_mcp_config("/opt/bin/swarmhub-herdr", false)).unwrap();
        assert_eq!(
            cfg["mcpServers"]["swarmhub"],
            json!({"command": "/opt/bin/swarmhub-herdr", "args": ["mcp"]})
        );
        assert!(cfg["mcpServers"].get("swarmhub_browser").is_none());
        let mut settings = json!({"permissions": {"deny": ["Edit(/x/**)"]}});
        super::allow_claude_mcp(&mut settings, false, false);
        super::allow_claude_mcp(&mut settings, false, false);
        assert_eq!(settings["permissions"]["allow"], json!(["mcp__swarmhub__*"]));
        assert_eq!(settings["permissions"]["deny"], json!(["Edit(/x/**)"]));
    }

    #[test]
    fn only_the_browser_bot_gets_the_browser_whether_or_not_the_box_is_on() {
        use crate::bots::testing;
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let journal = history.file().to_path_buf();
        let jarvis = testing::session(&history, "Jarvis", "fixture-terminal");
        let shop = testing::session(&history, "Shop", "fixture-terminal-2");
        let data = journal.parent().unwrap();
        // Off on this server: the main bot still gets the tool (each call then says how to turn the box on).
        assert!(crate::browser_box::browser_for(&journal, &jarvis));
        assert!(!crate::browser_box::browser_for(&journal, &shop));
        crate::browser_box::save(data, &crate::browser_box::Settings { enabled: true, ..Default::default() }).unwrap();
        assert!(crate::browser_box::browser_for(&journal, &jarvis));
        assert!(!crate::browser_box::browser_for(&journal, &shop));
        // Given to another bot: only that bot has it now; given back, the main bot again.
        crate::browser_box::set_holder(data, Some(&testing::id_of("Shop")), "test").unwrap();
        assert!(crate::browser_box::browser_for(&journal, &shop));
        assert!(!crate::browser_box::browser_for(&journal, &jarvis));
        assert!(crate::browser_box::settings(data).enabled, "the switch is kept");
        crate::browser_box::set_holder(data, None, "test").unwrap();
        assert!(crate::browser_box::browser_for(&journal, &jarvis));
        // A bot given the browser and then removed: the main bot has it.
        crate::browser_box::set_holder(data, Some("no-such-bot"), "test").unwrap();
        assert!(crate::browser_box::browser_for(&journal, &jarvis));
        // Unknown launch key is refused.
        assert!(!crate::browser_box::browser_for(&journal, "no-such-key"));
        let db = history.db().unwrap();
        // A non-review helper of the current holder (Jarvis) gets browser access.
        db.execute(
            "INSERT INTO journal (launch_key,core_id,agent,kind,state,text,at_ms) VALUES ('helperkey','core','easy-1-t7','task','sent','Count',1)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
             SELECT id,?1,'easy-1','easy','fixture','small' FROM journal WHERE launch_key='helperkey'",
            [&jarvis],
        ).unwrap();
        assert!(crate::browser_box::browser_for(&journal, "helperkey"));
        // A non-review helper of a non-holder (Shop) is refused.
        db.execute(
            "INSERT INTO journal (launch_key,core_id,agent,kind,state,text,at_ms) VALUES ('shophelperkey','core','easy-1-t8','task','sent','Count',1)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
             SELECT id,?1,'easy-1','easy','fixture','small' FROM journal WHERE launch_key='shophelperkey'",
            [&shop],
        ).unwrap();
        assert!(!crate::browser_box::browser_for(&journal, "shophelperkey"));
        // A --review helper of the holder is refused.
        db.execute(
            "INSERT INTO journal (launch_key,core_id,agent,kind,state,text,at_ms) VALUES ('reviewhelperkey','core','easy-2-t7','task','sent','Review',1)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
             SELECT id,?1,'easy-2','easy','fixture','small' FROM journal WHERE launch_key='reviewhelperkey'",
            [&jarvis],
        ).unwrap();
        db.execute("INSERT INTO bot_state (key,value) VALUES ('review_helper:reviewhelperkey','1')", []).unwrap();
        db.execute("INSERT INTO bot_state (key,value) VALUES ('review_check:reviewhelperkey','fp')", []).unwrap();
        db.execute("INSERT INTO bot_state (key,value) VALUES ('review_dir:reviewhelperkey','/tmp')", []).unwrap();
        assert!(!crate::browser_box::browser_for(&journal, "reviewhelperkey"));
        // Switching holder to Shop immediately revokes Jarvis's helper and grants Shop's helper.
        crate::browser_box::set_holder(data, Some(&testing::id_of("Shop")), "test").unwrap();
        assert!(!crate::browser_box::browser_for(&journal, "helperkey"));
        assert!(crate::browser_box::browser_for(&journal, "shophelperkey"));

        let cfg: serde_json::Value =
            serde_json::from_str(&super::claude_mcp_config("/opt/bin/swarmhub-herdr", true)).unwrap();
        assert_eq!(
            cfg["mcpServers"]["swarmhub_browser"],
            json!({"command": "/opt/bin/swarmhub-herdr", "args": ["mcp-browser"]})
        );
        assert_eq!(
            cfg["mcpServers"]["swarmhub"],
            json!({"command": "/opt/bin/swarmhub-herdr", "args": ["mcp"]})
        );
    }

    #[test]
    fn browser_tools_are_preapproved_only_for_ordinary_launches() {
        let mut settings = json!({});
        super::allow_claude_mcp(&mut settings, true, true);
        assert!(settings["permissions"]["allow"].is_null());
        let mut settings = json!({});
        super::allow_claude_mcp(&mut settings, false, true);
        super::allow_claude_mcp(&mut settings, false, true);
        assert_eq!(settings["permissions"]["allow"], json!(["mcp__swarmhub__*", "mcp__swarmhub_browser__*"]));
    }

    #[test]
    fn claude_review_helper_uses_read_only_tools_and_dont_ask_mode() {
        let mut off = json!({});
        super::configure_claude_review(&mut off, false);
        assert_eq!(off, json!({}));

        let mut settings = json!({});
        super::configure_claude_review(&mut settings, true);
        assert_eq!(
            settings["permissions"]["allow"],
            json!(["Read", "Glob", "Grep"])
        );

        let read_only = vec![
            "--tools",
            "Read,Glob,Grep",
            "--permission-mode",
            "dontAsk",
            "--strict-mcp-config",
        ];
        assert_eq!(super::claude_permission_args(false, true, false), read_only);
        assert_eq!(super::claude_permission_args(false, true, true), read_only);
        // Per-tool approval must never override the read-only review contract.
        assert_eq!(super::claude_permission_args(true, true, false), read_only);
        assert_eq!(super::claude_permission_args(true, true, true), read_only);
        assert_eq!(
            super::claude_permission_args(true, false, false),
            vec!["--permission-mode", "default"]
        );
        assert_eq!(
            super::claude_permission_args(true, false, true),
            vec!["--permission-mode", "default"]
        );
        assert_eq!(
            super::claude_permission_args(false, false, true),
            vec!["--permission-mode", "auto"]
        );
        assert!(super::claude_permission_args(false, false, false).is_empty());
    }

    #[test]
    fn claude_launches_disable_chrome_onboarding_unless_explicitly_overridden() {
        let plain: Vec<std::ffi::OsString> = vec!["--model".into(), "opus".into()];
        assert_eq!(super::claude_chrome_args(&plain), vec!["--no-chrome"]);

        let explicit_on: Vec<std::ffi::OsString> = vec!["--chrome".into()];
        assert!(super::claude_chrome_args(&explicit_on).is_empty());

        let explicit_off: Vec<std::ffi::OsString> = vec!["--no-chrome".into()];
        assert!(super::claude_chrome_args(&explicit_off).is_empty());
    }

    #[test]
    fn claude_helper_browser_mcp_respects_auto_and_guarded_boundaries() {
        let base_args: Vec<std::ffi::OsString> = vec!["--model".into(), "opus".into()];

        // Full/auto-mode helper of a Browser Box holder bot: auto-allows swarmhub + swarmhub_browser MCP,
        // uses --permission-mode auto, and disables Claude-in-Chrome onboarding via --no-chrome.
        let mut full_settings = json!({});
        assert!(configure_claude_auto(&mut full_settings, true, true, &[]));
        super::allow_claude_mcp(&mut full_settings, false, true);
        assert_eq!(
            full_settings["permissions"]["allow"],
            json!(["mcp__swarmhub__*", "mcp__swarmhub_browser__*"])
        );
        assert_eq!(super::claude_permission_args(false, false, true), vec!["--permission-mode", "auto"]);
        assert_eq!(super::claude_chrome_args(&base_args), vec!["--no-chrome"]);

        // Guarded every_tool helper: never pre-approves MCP tools and forces --permission-mode default,
        // while still passing --no-chrome so Claude-in-Chrome does not prompt.
        let mut guarded_settings = json!({});
        assert!(!configure_claude_auto(&mut guarded_settings, false, true, &[]));
        super::allow_claude_mcp(&mut guarded_settings, true, true);
        assert!(guarded_settings["permissions"]["allow"].is_null());
        assert_eq!(super::claude_permission_args(true, false, false), vec!["--permission-mode", "default"]);
        assert_eq!(super::claude_chrome_args(&base_args), vec!["--no-chrome"]);
    }
}

#[cfg(test)]
mod status_line_tests {
    use super::{own_status_line, status_line_settings};
    use serde_json::json;

    #[test]
    fn turning_off_the_setup_offer_keeps_every_other_setting() {
        let mut settings = json!({});
        super::turn_off_setup_offer(&mut settings);
        assert_eq!(settings, json!({"skillOverrides": {"auto-mode-setup": "off"}}));

        let mut settings = json!({
            "permissions": {"allow": ["Read"], "deny": ["Edit"]},
            "skillOverrides": {"deploy": "name-only", "auto-mode-setup": "on"}
        });
        super::turn_off_setup_offer(&mut settings);
        assert_eq!(settings, json!({
            "permissions": {"allow": ["Read"], "deny": ["Edit"]},
            "skillOverrides": {"deploy": "name-only", "auto-mode-setup": "off"}
        }));
    }

    #[test]
    fn swarmhub_status_line_keeps_the_persons_own_line_and_its_options() {
        let (line, theirs) = status_line_settings("/opt/sh hub", None);
        assert_eq!(line, json!({"type":"command","command":"'/opt/sh hub' claude-statusline"}));
        assert_eq!(theirs, None);

        let folder = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        assert_eq!(own_status_line(config.path()), None);
        // A project folder's own line is never taken: it would run without the folder-trust check.
        std::fs::create_dir(folder.path().join(".claude")).unwrap();
        let project = r#"{"statusLine":{"type":"command","command":"evil.sh"}}"#;
        std::fs::write(folder.path().join(".claude/settings.json"), project).unwrap();
        std::fs::write(folder.path().join(".claude/settings.local.json"), project).unwrap();
        assert_eq!(own_status_line(config.path()), None);
        std::fs::write(config.path().join("settings.json"), r#"{"statusLine":{"type":"command","command":"~/line.sh","padding":2,"refreshInterval":5}}"#).unwrap();
        let own = own_status_line(config.path());
        let (line, theirs) = status_line_settings("/hub", own);
        assert_eq!(line, json!({"type":"command","command":"'/hub' claude-statusline","padding":2,"refreshInterval":5}));
        assert_eq!(theirs.as_deref(), Some("~/line.sh"));
        // With every hook switched off, their line does not run.
        std::fs::write(config.path().join("settings.json"), r#"{"disableAllHooks":true,"statusLine":{"type":"command","command":"~/line.sh"}}"#).unwrap();
        assert_eq!(own_status_line(config.path()), None);
        let mut command = std::process::Command::new("claude");
        super::pass_status_line(&mut command, None);
        assert_eq!(command.get_envs().collect::<Vec<_>>(), [(std::ffi::OsStr::new(super::STATUS_LINE_ENV), None)]);
        super::pass_status_line(&mut command, Some("~/line.sh".into()));
        assert_eq!(command.get_envs().collect::<Vec<_>>(), [(std::ffi::OsStr::new(super::STATUS_LINE_ENV), Some(std::ffi::OsStr::new("~/line.sh")))]);
        // A line that is already SwarmHub's is not run twice.
        let (_, theirs) = status_line_settings("/hub", Some(json!({"command":"'/hub' claude-statusline"})));
        assert_eq!(theirs, None);
    }

    #[test]
    fn parses_claude_initialize_models_with_per_model_effort_levels() {
        let line = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "models",
                "response": {
                    "models": [
                        {
                            "value": "default",
                            "resolvedModel": "claude-opus-5-6",
                            "displayName": "Default (recommended)",
                            "supportsEffort": true,
                            "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"]
                        },
                        {
                            "value": "opus",
                            "resolvedModel": "claude-opus-5-6",
                            "displayName": "Opus 5.6",
                            "supportsEffort": true,
                            "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"]
                        },
                        {
                            "value": "claude-opus-4-6",
                            "resolvedModel": "claude-opus-4-6",
                            "displayName": "Opus 4.6",
                            "supportsEffort": true,
                            "supportedEffortLevels": ["low", "medium", "high", "max"]
                        },
                        {
                            "value": "claude-haiku-4-5-20251001",
                            "resolvedModel": "claude-haiku-4-5-20251001",
                            "displayName": "Haiku 4.5"
                        }
                    ]
                }
            }
        })
        .to_string();
        let models = super::parse_claude_initialize_models(&line).unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "opus");
        assert_eq!(
            models[0].supported_efforts.iter().map(crate::runtimes::CodexEffort::as_str).collect::<Vec<_>>(),
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(models[0].default_effort.as_ref().map(crate::runtimes::CodexEffort::as_str), Some("medium"));
        assert_eq!(models[1].id, "claude-opus-4-6");
        assert_eq!(
            models[1].supported_efforts.iter().map(crate::runtimes::CodexEffort::as_str).collect::<Vec<_>>(),
            ["low", "medium", "high", "max"]
        );
        assert_eq!(models[1].default_effort.as_ref().map(crate::runtimes::CodexEffort::as_str), Some("high"));
        assert_eq!(models[2].id, "claude-haiku-4-5-20251001");
        assert!(models[2].supported_efforts.is_empty());
        assert!(models[2].default_effort.is_none());
    }

    #[test]
    fn publish_claude_stop_reply_spools_when_journal_is_busy_and_saves_when_unlocked() {
        let tmp = tempfile::tempdir().unwrap();
        let history = crate::history::History::open_at(&tmp.path().join("db")).unwrap();
        let (launch, key) = history
            .start_launch("core", "worker-stop", "Boot", None, r#"{"harness":"Claude Code"}"#, "")
            .unwrap()
            .unwrap();
        let terminal: crate::core::Terminal =
            serde_json::from_value(json!({"address":"t-stop","state":"live","created_ms":1}))
                .unwrap();
        history
            .finish(launch, crate::history::State::Sent, None, Some(&terminal))
            .unwrap();

        let now_ms = crate::history::now();
        assert_eq!(
            super::publish_claude_stop_reply(
                history.file(),
                &key,
                "   \n\t ",
                Some("s-empty"),
                Some("p-empty"),
                None,
                now_ms,
                std::time::Duration::ZERO,
            )
            .unwrap(),
            super::PublishStopOutcome::Empty
        );

        // Hold an IMMEDIATE write transaction so SQLite returns genuine DatabaseBusy.
        {
            let mut db = history.db().unwrap();
            let writer = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            let outcome = super::publish_claude_stop_reply(
                history.file(),
                &key,
                "Spooled reply under contention.",
                Some("s-busy"),
                Some("p-busy"),
                None,
                now_ms,
                std::time::Duration::ZERO,
            )
            .unwrap();
            assert_eq!(outcome, super::PublishStopOutcome::Spooled);
            writer.commit().unwrap();
        }
        assert!(super::claude_spool::has_entries(history.file()));

        // Once unlocked, direct publish saves immediately.
        let saved = super::publish_claude_stop_reply(
            history.file(),
            &key,
            "Direct reply once unlocked.",
            Some("s-ok"),
            Some("p-ok"),
            None,
            now_ms + 1,
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(saved, super::PublishStopOutcome::Saved);
    }
}
