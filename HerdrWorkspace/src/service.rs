//! `swarmhub-herdr service …`: the workspace server as something a Mac keeps running by itself.
//!
//! A person who has only the Mac app picks **This Mac**. The app fetches this program from the signed release,
//! checks it, puts it in `~/.local/bin` and runs `service install`. Everything after that is here, so that it can
//! be run, read and tested without the app:
//!
//! - `service status` says what is on this computer: Herdr Core, the agent programs, the access key, the job that
//!   keeps the server running. It changes nothing.
//! - `service install` gets Herdr Core when it is missing (from Herdr's own releases, and only a build signed by
//!   Herdr's Apple team), makes the access key, writes one starter template per agent program it finds, and has
//!   launchd start the server now and at every login (a per-user agent in `~/Library/LaunchAgents`).
//! - `service run` is what launchd starts: it finds the person's own `PATH`, starts Herdr Core when it is not
//!   running, and becomes the server. It keeps looking after Core while it runs.
//! - `service remove` stops the server and takes away what `install` put there. Conversations stay.
//!
//! `run` needs nothing of macOS, and replaces the start script on Linux too. `install` and `remove` are macOS
//! only; elsewhere they say so.
//!
//! Every command prints one JSON object with `--json`: `ok`, and on a refusal `error` (a sentence a person can
//! read) and `kind` (a word an app can act on): `not_macos`, `no_session`, `port_busy`, `core_download`,
//! `core_unavailable`, `core_signature`, `core_install`, `not_started`, `failed`.

use crate::{
    history,
    skillshare::{Ran, Trouble, run_program},
    update,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

/// The launchd job, unless `--label` (or the job's own setting) names another.
const LABEL: &str = "com.konrad.agentapp.service";
/// Set in the job, so the server knows who restarts it (`supervised`).
pub(crate) const LABEL_ENV: &str = "SWARMHUB_SERVICE_LABEL";
/// Names the folders to look for programs in, in place of asking the person's shell: for an account whose shell
/// cannot be asked, and for checks.
const PATH_ENV: &str = "SWARMHUB_SERVICE_PATH";
/// The `PATH` every agent is started with, when the server was started by `service run`.
pub(crate) const AGENT_PATH_ENV: &str = "SWARMHUB_AGENT_PATH";
const DEFAULT_PORT: u16 = 8787;
/// Settings the job keeps from the command that installed it, so a server set up with them starts with them.
const CARRIED: [&str; 14] = [
    PATH_ENV,
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "SWARMHUB_DATA_DIR",
    "SWARMHUB_AGENT_CWD",
    "SWARMHUB_UPDATE_FEED",
    "SWARMHUB_REMOTE_HOSTS",
    "HC_SESSION",
    "HC_SOCKET",
    "HERDR_RELEASES_URL",
    "SWARMHUB_CLAUDE_BIN",
    "SWARMHUB_CODEX_BIN",
    "SWARMHUB_OPENCODE_BIN",
    "SWARMHUB_ANTIGRAVITY_BIN",
];
/// Herdr's own releases, and the signature every macOS build of Herdr Core from there carries.
const CORE_RELEASES: &str = "https://releases.herdr.dev";
const CORE_SIGNED_BY: &str = "identifier \"dev.herdr.core\" and anchor apple generic and certificate leaf[subject.OU] = \"2W9652Q7QR\"";
/// Where a check serves releases of its own from.
const LOCAL_RELEASES: &str = "http://127.0.0.1:";
const CORE_BUNDLE: &str = "Herdr Core.app";
const MAX_CORE: usize = 256 * 1024 * 1024;

type Failed = Box<dyn std::error::Error>;

/// Why a command ends without doing what was asked.
#[derive(Debug)]
pub(crate) struct Stop {
    kind: &'static str,
    pub(crate) message: String,
}

impl Stop {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn failed(message: impl Into<String>) -> Self {
        Self::new("failed", message)
    }
}

// MARK: The agent programs

/// An agent program the workspace has a wrapper for, and the starter template it gets.
struct Program {
    id: &'static str,
    /// What people call it, and its full name.
    name: &'static str,
    full: &'static str,
    /// The command it is started by.
    bin: &'static str,
    template: &'static str,
    /// What follows this program's path in the template's command.
    wrapper: &'static str,
    description: &'static str,
    /// What to do when it is not on this computer.
    how: &'static str,
    /// What it asks a person the first time it starts for this server, and what the answer allows. `{folder}` is
    /// the folder the bots work in. Only the person answers; the server never does.
    first_time: &'static str,
}

static PROGRAMS: [Program; 5] = [
    Program {
        id: "claude",
        name: "Claude",
        full: "Claude Code",
        bin: "claude",
        template: "swarmhub-claude",
        wrapper: "run-claude --workspace-approvals --workspace-preview",
        description: "Claude Code with replies saved to SwarmHub",
        how: "Install Claude Code as the workspace user using its official installer at claude.ai/install.sh, then scan again in SwarmHub.",
        first_time: "Claude Code may ask about folder trust or one-time settings in its terminal. Review any prompts it shows.",
    },
    Program {
        id: "codex",
        name: "Codex",
        full: "Codex",
        bin: "codex",
        template: "swarmhub-codex",
        wrapper: "run-codex --workspace-approvals",
        description: "Codex with replies saved to SwarmHub",
        how: "Install Codex as the workspace user from developers.openai.com/codex, then check again in SwarmHub.",
        first_time: "The first time, Codex asks you to review three small commands that SwarmHub adds so the app can show Codex’s steps and save its replies. They only report what Codex does. “Trust all and continue” lets Codex run them.",
    },
    Program {
        id: "opencode",
        name: "OpenCode",
        full: "OpenCode",
        bin: "opencode",
        template: "swarmhub-opencode",
        wrapper: "run-opencode --workspace-approvals --api-first-task mini",
        description: "OpenCode with your configured API provider",
        how: "Install OpenCode 2.3 or later on this computer from opencode.ai, then connect your provider in it. SwarmHub looks for opencode2 and opencode.",
        first_time: "Configure and try your provider in OpenCode on this computer first.",
    },
    // In beta, and last: a program earlier in this list is the one chosen by default.
    Program {
        id: "gemini",
        name: "Gemini",
        full: "Gemini CLI",
        bin: "gemini",
        template: "swarmhub-gemini",
        wrapper: "run-gemini",
        description: "Gemini CLI (beta) with replies saved to SwarmHub",
        how: "Install Gemini CLI on this computer from github.com/google-gemini/gemini-cli, then sign in from SwarmHub.",
        first_time: "Sign in to Gemini from Your AIs in setup, or from the chat when Gemini asks. SwarmHub keeps a small settings file, .gemini/settings.json, in each private workspace it creates, so the app can show Gemini’s steps and save its replies. Gemini CLI mentions these hooks once in its terminal and runs them; they only report what Gemini does.",
    },
    Program {
        id: "antigravity",
        name: "Gemini",
        full: "Antigravity CLI",
        bin: "agy",
        template: "swarmhub-antigravity",
        wrapper: "run-antigravity --workspace-approvals",
        description: "Gemini through Google Antigravity CLI",
        how: "Install Antigravity CLI (agy) as the workspace user (`curl -fsSL https://antigravity.google/cli/install.sh | bash`), then check again in SwarmHub.",
        first_time: "Antigravity CLI shows its permission prompts in the terminal.",
    },
];

/// Gemini CLI is retired (`runtimes::GEMINI`): it is not listed in Your AIs, not installed, and gets no starter
/// template. Its entry stays so `service remove` still takes away a starter template an earlier version wrote.
fn retired(program: &Program) -> bool {
    program.id == "gemini"
}

/// The model list a fresh install starts with (`runtime-catalog.json`, which the person may edit): Codex, Claude Code,
/// Antigravity, and OpenCode are asked for their live models; Claude Code also keeps its standard aliases as fallback
/// presets. Gemini CLI's are its own short names for "the current one of this kind".
pub(crate) const STARTER_CATALOG: &str = r#"{
  "swarmhub-claude": {
    "harness": "Claude Code",
    "provider": "Anthropic",
    "discover_models": true,
    "models": [
      {"id": "opus", "label": "Opus 5.6", "provider": "Anthropic", "supported_efforts": ["low", "medium", "high", "xhigh", "max"], "default_effort": "medium"},
      {"id": "sonnet", "label": "Sonnet 5.6", "provider": "Anthropic", "supported_efforts": ["low", "medium", "high", "xhigh", "max"], "default_effort": "medium"},
      {"id": "fable", "label": "Fable 5.2", "provider": "Anthropic", "supported_efforts": ["low", "medium", "high", "xhigh", "max"], "default_effort": "high"},
      {"id": "haiku", "label": "Haiku 5.5", "provider": "Anthropic", "supported_efforts": ["low", "medium", "high", "xhigh", "max"], "default_effort": "medium"}
    ]
  },
  "swarmhub-antigravity": {"harness":"Antigravity CLI","provider":"Google","discover_models":true},
  "swarmhub-opencode": {
    "harness": "OpenCode",
    "discover_models": true
  },
  "swarmhub-codex": {
    "harness": "Codex",
    "provider": "OpenAI",
    "discover_models": true
  },
  "swarmhub-gemini": {
    "harness": "Gemini CLI",
    "provider": "Google",
    "models": [
      {"id": "auto", "label": "Auto", "provider": "Google"},
      {"id": "pro", "label": "Pro", "provider": "Google"},
      {"id": "flash", "label": "Flash", "provider": "Google"},
      {"id": "flash-lite", "label": "Flash-Lite", "provider": "Google"}
    ]
  }
}
"#;

pub(crate) fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
}

fn find(name: &str, folders: &[PathBuf]) -> Option<PathBuf> {
    let search = |bin: &str| {
        folders.iter().map(|folder| folder.join(bin)).find(|path| executable(path))
    };
    // V1 and V2 can coexist. V2 packages also expose the unambiguous opencode2 name.
    if name == "opencode" && let Some(v2) = search("opencode2") {
        return Some(v2);
    }
    search(name)
}

pub(crate) fn managed_template_text(program: &str, exe: &Path) -> Option<String> {
    PROGRAMS.iter().find(|item| item.id == program).map(|item| template_text(item, exe))
}

/// The template file's text. The command is this program's own path and a wrapper, with nothing a shell would
/// have to interpret, so the workspace recognises the agent program and can pass it a model.
fn template_text(program: &Program, exe: &Path) -> String {
    let exe = exe.to_string_lossy();
    let plain = exe
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+@".contains(&byte));
    let exe = if plain {
        exe.into_owned()
    } else {
        crate::agent::shell_quote(&exe)
    };
    format!(
        "---\ndescription: {}\ncommand: {exe} {}\n---\n",
        program.description, program.wrapper
    )
}

// MARK: Where things are

pub(crate) struct Places {
    home: PathBuf,
    pub(crate) exe: PathBuf,
    token: PathBuf,
    pub(crate) templates: PathBuf,
    data: PathBuf,
    agents: PathBuf,
}

fn setting(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

impl Places {
    pub(crate) fn from_env() -> Result<Self, Stop> {
        let home = setting("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or_else(|| Stop::failed("HOME is not set, so there is no place to set up."))?;
        let config = setting("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|folder| folder.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        let exe = env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(|_| Stop::failed("This program cannot tell where it is installed."))?;
        Ok(Self {
            token: config.join("swarmhub-herdr/token"),
            templates: config.join("herdr-core/templates"),
            data: history::private_directory().map_err(|error| Stop::failed(error.to_string()))?,
            agents: setting("SWARMHUB_AGENT_CWD")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("swarmhub-agents")),
            home,
            exe,
        })
    }

    fn job(&self, label: &str) -> PathBuf {
        self.home
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"))
    }

    fn log(&self) -> PathBuf {
        self.data.join("service.log")
    }
}

/// Changes whenever a file changes in the folder that Core reads its templates from (`Places::templates`).
pub(crate) fn templates_stamp() -> String {
    let config = setting("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|folder| folder.is_absolute())
        .or_else(|| setting("HOME").map(|home| PathBuf::from(home).join(".config")));
    config
        .map(|config| templates_stamp_in(&config.join("herdr-core/templates")))
        .unwrap_or_default()
}

fn templates_stamp_in(dir: &Path) -> String {
    let mut files: Vec<String> = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let meta = fs::metadata(entry.path()).ok()?;
            let changed = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
            Some(format!("{}:{}:{}", entry.file_name().to_string_lossy(), meta.len(), changed.as_nanos()))
        })
        .collect();
    files.sort();
    files.join("\n")
}

/// Herdr Core's socket, by Core's own rule: `HC_SOCKET`; else `<session>.sock` in `$XDG_RUNTIME_DIR/herdr-core`,
/// in `/run/user/<uid>/herdr-core` where that folder exists, or in the session's state folder (macOS).
fn core_socket(
    home: &Path,
    get: impl Fn(&str) -> Option<OsString>,
    run_user: Option<PathBuf>,
) -> PathBuf {
    if let Some(socket) = get("HC_SOCKET") {
        return socket.into();
    }
    let session = core_session(&get);
    let name = format!("{session}.sock");
    if let Some(run) = get("XDG_RUNTIME_DIR").map(PathBuf::from).or(run_user) {
        return run.join("herdr-core").join(name);
    }
    core_state_directory(home, &get, &session).join(name)
}

fn core_session(get: &impl Fn(&str) -> Option<OsString>) -> String {
    get("HC_SESSION")
        .and_then(|session| session.into_string().ok())
        .map(|session| session.trim().to_owned())
        .filter(|session| !session.is_empty())
        .unwrap_or_else(|| "default".into())
}

fn core_state_directory(home: &Path, get: &impl Fn(&str) -> Option<OsString>, session: &str) -> PathBuf {
    get("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state"))
        .join("herdr-core")
        .join(session)
}

/// Core stores attachments in its session's state directory, even with a custom socket path.
pub(crate) fn core_files_directory() -> Option<PathBuf> {
    let home = PathBuf::from(setting("HOME")?);
    let session = core_session(&setting);
    if session == "." || session == ".." || session.contains('/') {
        return None;
    }
    let state = core_state_directory(&home, &setting, &session);
    if !state.is_absolute() || !fs::symlink_metadata(&state).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let files = state.join("files");
    // A warm bot may start before the first upload, when Core hasn't created this directory yet.
    match fs::DirBuilder::new().mode(0o700).create(&files) {
        Ok(()) => Some(files),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            fs::symlink_metadata(&files).ok()?.is_dir().then_some(files)
        }
        Err(_) => None,
    }
}

/// Normalized absolute paths (original plus canonical target when distinct) for protecting
/// `core_files_directory()` as read-only in agent sandboxes and permission rules.
/// Rejects relative paths, root `/`, non-UTF-8 paths, control characters, and glob metacharacters.
pub(crate) fn safe_core_files_paths(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |candidate: &Path| {
        if !candidate.is_absolute() {
            return;
        }
        let Some(raw) = candidate.to_str() else {
            return;
        };
        let trimmed = raw.trim_end_matches('/');
        if trimmed.is_empty()
            || trimmed
                .chars()
                .any(|c| c.is_control() || r"\*?[]{}()".contains(c))
        {
            return;
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
    };
    push(dir);
    if let Ok(real) = fs::canonicalize(dir) {
        push(&real);
    }
    out
}

fn core_socket_here(home: &Path) -> PathBuf {
    // SAFETY: the call only reads this process's user id.
    let run = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
    core_socket(home, setting, run.is_dir().then_some(run))
}

// MARK: The person's PATH

const PATH_MARK: &str = "__SWARMHUB_PATH__";

/// Where programs a person installs for themselves usually are, for when their shell cannot be asked.
fn usual_folders(home: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = [
        ".local/bin",
        "bin",
        ".bun/bin",
        ".npm-global/bin",
        ".volta/bin",
        ".cargo/bin",
        ".claude/local",
        ".opencode/bin",
        ".orbstack/bin",
    ]
    .iter()
    .map(|folder| home.join(folder))
    .collect();
    folders.extend(
        [
            "/opt/homebrew/bin",
            "/opt/homebrew/sbin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ]
        .iter()
        .map(PathBuf::from),
    );
    if cfg!(target_os = "macos") {
        // Docker Desktop's per-user CLI installation works without privileged symlinks.
        folders.push(home.join(".docker/bin"));
        folders.push(PathBuf::from(
            "/Applications/Docker.app/Contents/Resources/bin",
        ));
    }
    folders
}

/// The account's own shell, from the account: a job started by launchd has no `SHELL`.
fn login_shell() -> Option<PathBuf> {
    account(|entry| entry.pw_shell)
        .or_else(|| setting("SHELL").map(PathBuf::from))
        .filter(|shell| shell.is_absolute() && executable(shell))
}

/// One path of the account's own record (its shell, its home folder).
fn account(field: impl Fn(&libc::passwd) -> *mut libc::c_char) -> Option<PathBuf> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut text = vec![0 as libc::c_char; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: each pointer is to a live buffer of the size given, and the entry is read only when one was found.
    unsafe {
        let status = libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            text.as_mut_ptr(),
            text.len(),
            &mut found,
        );
        if status != 0 || found.is_null() {
            return None;
        }
        let value = field(&*found);
        (!value.is_null()).then(|| {
            PathBuf::from(
                std::ffi::CStr::from_ptr(value)
                    .to_string_lossy()
                    .into_owned(),
            )
        })
    }
}

/// The `PATH` the person's shell has when they open a terminal, read by asking that shell once. `None` when it
/// does not answer in time or says nothing usable.
fn shell_path() -> Option<String> {
    let shell = login_shell()?;
    let print = if shell.file_name().is_some_and(|name| name == "fish") {
        format!("printf '{PATH_MARK}%s{PATH_MARK}' (string join : $PATH)")
    } else {
        format!("printf '{PATH_MARK}%s{PATH_MARK}' \"$PATH\"")
    };
    let arguments = ["-l".to_owned(), "-i".to_owned(), "-c".to_owned(), print];
    let ran = run_program(&shell, &arguments, &[], Duration::from_secs(10)).ok()?;
    marked_path(&ran.out)
}

/// What the shell printed between the marks, when it is a list of absolute folders.
fn marked_path(output: &str) -> Option<String> {
    let path = output.split(PATH_MARK).nth(1)?;
    let sane = !path.is_empty()
        && path.len() <= 16 * 1024
        && !path.chars().any(char::is_control)
        && path.split(':').any(|folder| folder.starts_with('/'));
    sane.then(|| path.to_owned())
}

/// The shell's folders first and in its order, then the usual ones it did not name. Only absolute folders, once.
fn merged_path(shell: Option<&str>, usual: &[PathBuf]) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = Vec::new();
    let named = shell
        .into_iter()
        .flat_map(|path| path.split(':'))
        .map(PathBuf::from);
    for folder in named.chain(usual.iter().cloned()) {
        if folder.is_absolute() && !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

fn search_folders(home: &Path) -> Vec<PathBuf> {
    if let Some(chosen) = setting(PATH_ENV).and_then(|path| path.into_string().ok()) {
        return merged_path(Some(&chosen), &[]);
    }
    let shell = shell_path();
    let inherited = setting("PATH").and_then(|path| path.into_string().ok());
    default_service_folders(home, shell.as_deref(), inherited.as_deref())
}

fn default_service_folders(home: &Path, shell: Option<&str>, inherited: Option<&str>) -> Vec<PathBuf> {
    let fallback = merged_path(inherited, &usual_folders(home));
    merged_path(shell, &fallback)
}

/// Use the PATH Core hands to wrappers, or the server's inherited PATH for a directly run server.
fn launch_folders(home: &Path) -> Vec<PathBuf> {
    let path = setting(AGENT_PATH_ENV).or_else(|| setting("PATH"))
        .and_then(|path| path.into_string().ok());
    if let Some(path) = path {
        let own_bin: Vec<_> = setting(PATH_ENV).is_none().then(|| home.join(".local/bin")).into_iter().collect();
        merged_path(Some(&path), &own_bin)
    } else {
        search_folders(home)
    }
}

/// Where a bot's own commands are looked up, and after those the usual folders: a shell of the bot's may know more
/// than the server does.
pub(crate) fn agent_folders() -> Vec<PathBuf> {
    let Some(home) = setting("HOME").map(PathBuf::from) else {
        return setting("PATH").map(|path| env::split_paths(&path).collect()).unwrap_or_default();
    };
    let mut folders = launch_folders(&home);
    folders.extend(usual_folders(&home));
    folders
}

pub(crate) fn stock_ai_environment(template: &str) -> Option<(String, &'static str, String)> {
    let stock = crate::ai_accounts::stock_template(template).unwrap_or(template);
    let program = PROGRAMS.iter().find(|program| program.template == stock && (!retired(program) || stock != template))?;
    let home = setting("HOME").map(PathBuf::from)?;
    let name = override_name(program);
    let path = joined(&launch_folders(&home));
    let executable = setting(name).and_then(|path| path.into_string().ok());
    Some((path, name, executable.unwrap_or_default()))
}

pub(crate) fn agent_command(name: &str, setting_name: &str) -> std::process::Command {
    let mut command = found_agent_command(name, setting_name);
    if name == "claude" {
        // Prevent Claude Code from silently replacing/unlinking its binary while
        // live sessions hold open inodes. Explicit updates go through `ai_versions`.
        command.env("DISABLE_AUTOUPDATER", "1");
    }
    if name == "opencode" && env::var_os("SWARMHUB_MANAGED_OPENCODE_HOME").is_some() {
        // Provider plugins can introduce additional keys after template creation.
        for (key, _) in env::vars_os() {
            if key.as_encoded_bytes().ends_with(b"_API_KEY") {
                command.env_remove(key);
            }
        }
    }
    crate::no_token(&mut command);
    command
}

fn found_agent_command(name: &str, setting_name: &str) -> std::process::Command {
    let override_path = setting(setting_name).map(PathBuf::from);
    let folders: Vec<_> = env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect();
    if let Some(exe) = resolve_ai(name, override_path.as_deref(), &folders) {
        return std::process::Command::new(exe);
    }
    if setting(AGENT_PATH_ENV).is_none() && setting("SWARMHUB_LAUNCH_KEY").is_some() && let Some(home) = setting("HOME") {
        let folders = search_folders(Path::new(&home));
        if let Some(exe) = resolve_ai(name, override_path.as_deref(), &folders) {
            let mut command = std::process::Command::new(exe);
            command.env("PATH", joined(&folders));
            return command;
        }
    }
    std::process::Command::new(override_path.unwrap_or_else(|| PathBuf::from(name)))
}

fn joined(folders: &[PathBuf]) -> String {
    env::join_paths(folders)
        .ok()
        .and_then(|path| path.into_string().ok())
        .unwrap_or_default()
}

// MARK: Herdr Core

/// Every command in the folders under one of Herdr Core's names, in the order they are tried.
fn core_candidates(folders: &[PathBuf]) -> Vec<PathBuf> {
    ["hc", "herdr-core"]
        .iter()
        .flat_map(|name| folders.iter().map(move |folder| folder.join(name)))
        .filter(|path| executable(path))
        .collect()
}

/// Herdr Core's command, and the commands passed over on the way to it: other programs can be called `hc` too.
#[derive(Debug, Default, PartialEq)]
struct CoreSearch {
    found: Option<PathBuf>,
    skipped: Vec<PathBuf>,
}

fn search_core(folders: &[PathBuf], trusted: impl Fn(&Path) -> bool) -> CoreSearch {
    let mut search = CoreSearch::default();
    for path in core_candidates(folders) {
        if trusted(&path) {
            search.found = Some(path);
            break;
        }
        search.skipped.push(path);
    }
    search
}

fn skipped_core(path: &Path) -> String {
    format!("Skipped {}: it is not signed by Herdr.", path.display())
}

pub(crate) fn hc(folders: &[PathBuf]) -> Option<PathBuf> {
    search_core(folders, trusted_core).found
}

/// Whether a command with Herdr Core's name is Herdr Core. Only macOS builds carry a signature to tell by.
fn trusted_core(path: &Path) -> bool {
    // An explicitly supplied service PATH also supports development tools and smoke-test stand-ins.
    if env::consts::OS != "macos" || setting(PATH_ENV).is_some() {
        return true;
    }
    path.canonicalize()
        .is_ok_and(|real| signed_core(&real, &core_requirement(&core_releases())))
}

/// `matches_core_signature`, remembered while the file stays the same: the running server asks often. A refusal is
/// asked again after a minute, because a Core that is just being updated can fail once.
fn signed_core(path: &Path, requirement: &str) -> bool {
    type Seen = (std::time::SystemTime, u64, u64);
    static CHECKED: Mutex<BTreeMap<PathBuf, (Seen, bool, Instant)>> = Mutex::new(BTreeMap::new());
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let seen: Seen = (meta.modified().unwrap_or(std::time::UNIX_EPOCH), meta.len(), meta.ino());
    let known = CHECKED.lock().unwrap_or_else(|lock| lock.into_inner()).get(path).copied();
    if let Some((then, signed, at)) = known
        && then == seen
        && (signed || at.elapsed() < Duration::from_secs(60))
    {
        return signed;
    }
    let signed = matches_core_signature(path, requirement);
    CHECKED
        .lock()
        .unwrap_or_else(|lock| lock.into_inner())
        .insert(path.to_owned(), (seen, signed, Instant::now()));
    signed
}

fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
}

fn said(ran: &Result<Ran, Trouble>) -> String {
    match ran {
        Ok(ran) => ran
            .err
            .lines()
            .chain(ran.out.lines())
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or("it ended without saying why")
            .chars()
            .take(300)
            .collect(),
        Err(Trouble::Start) => "it could not be started".into(),
        Err(Trouble::Slow(limit)) => format!("it did not finish in {} seconds", limit.as_secs()),
        Err(Trouble::Flood) => "it printed more than is read".into(),
    }
}

fn core_listens(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// How long Herdr Core's own start command may take, and how long Core may then take to listen.
const CORE_COMMAND_SECS: u64 = 60;
const CORE_LISTEN_SECS: u64 = 15;
/// The service opens its port only once Core listens, so `install` waits for as long as Core may take. The app and
/// its SSH setup wait the same (`HerdrLocalService.startLimitSeconds`).
const START_LIMIT: Duration = Duration::from_secs(CORE_COMMAND_SECS + CORE_LISTEN_SECS);

/// Starts Herdr Core unless it listens already, and waits until it does. Core keeps running by itself after that.
fn start_core(hc: &Path, socket: &Path, path: &str) -> Result<(), Stop> {
    if core_listens(socket) {
        return Ok(());
    }
    let ran = run_program(
        hc,
        &words(&["server", "start", "--json"]),
        &[("PATH", path), (crate::vault::KEY_FILE, "")],
        Duration::from_secs(CORE_COMMAND_SECS),
    );
    let until = Instant::now() + Duration::from_secs(CORE_LISTEN_SECS);
    while !core_listens(socket) {
        if Instant::now() >= until {
            return Err(Stop::new(
                "core_start",
                format!(
                    "Herdr Core did not start listening at {} ({}).",
                    socket.display(),
                    said(&ran)
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn core_version(hc: &Path) -> Option<String> {
    let ran = run_program(hc, &words(&["--version"]), &[], Duration::from_secs(15)).ok()?;
    let version = ran.out.trim().strip_prefix("hc ").unwrap_or(ran.out.trim());
    (ran.ok && !version.is_empty() && version.len() <= 40).then(|| version.to_owned())
}

/// The part of Herdr's release description that is read: where this machine's archive is, and its digest.
#[derive(Deserialize)]
struct CoreRelease {
    version: String,
    targets: BTreeMap<String, CoreArchive>,
}

#[derive(Debug, Deserialize)]
struct CoreArchive {
    url: String,
    sha256: String,
}

/// Herdr's name for this kind of machine: `macos-aarch64`, `linux-x86_64`.
fn core_target() -> String {
    format!("{}-{}", env::consts::OS, env::consts::ARCH)
}

fn core_archive(
    manifest: &[u8],
    releases: &str,
    target: &str,
) -> Result<(String, CoreArchive), Stop> {
    let unreadable = || {
        Stop::new(
            "core_download",
            "Herdr's release description could not be read, so Herdr Core was not installed.",
        )
    };
    let mut release: CoreRelease = serde_json::from_slice(manifest).map_err(|_| unreadable())?;
    let archive = release.targets.remove(target).ok_or_else(|| {
        Stop::new(
            "core_unavailable",
            format!("Herdr Core has no build for this kind of machine ({target})."),
        )
    })?;
    let plain = archive.sha256.len() == 64
        && archive.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        && archive
            .url
            .starts_with(&format!("{}/", releases.trim_end_matches('/')))
        && !archive.url.contains("..")
        && !release.version.is_empty()
        && release.version.len() <= 40;
    if plain {
        Ok((release.version, archive))
    } else {
        Err(unreadable())
    }
}

async fn download(address: &str, limit: usize) -> Result<Vec<u8>, Stop> {
    let unreachable = || {
        Stop::new(
            "core_download",
            format!(
                "This Mac could not download Herdr Core from {address}. Check the internet connection and try again."
            ),
        )
    };
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(600));
    if address.starts_with("http://") {
        builder = builder.no_proxy();
    }
    let mut response = builder
        .build()
        .map_err(|_| unreachable())?
        .get(address)
        .send()
        .await
        .ok()
        .filter(|response| response.status().is_success())
        .ok_or_else(unreachable)?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unreachable())? {
        if body.len() + chunk.len() > limit {
            return Err(unreachable());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Installs Herdr Core the way Herdr's own installer does for a person's account, with one check more before
/// anything of it runs: the archive must have the digest Herdr's release names, and the app inside must be signed
/// by Herdr's Apple team. Returns the version and where `hc` now is.
async fn install_core(home: &Path) -> Result<(String, PathBuf), Stop> {
    if env::consts::OS != "macos" {
        return Err(Stop::new(
            "core_install",
            "Herdr Core is not installed. Install it with Herdr's own installer (curl -fsSL https://releases.herdr.dev/core/install.sh | sh), then try again.",
        ));
    }
    let releases = core_releases();
    if releases.trim_end_matches('/') != CORE_RELEASES && !releases.starts_with(LOCAL_RELEASES) {
        return Err(Stop::new(
            "core_download",
            "HERDR_RELEASES_URL must be Herdr's own releases, or http on 127.0.0.1 for a check.",
        ));
    }
    let manifest = download(
        &format!("{}/core/latest.json", releases.trim_end_matches('/')),
        256 * 1024,
    )
    .await?;
    let (version, archive) = core_archive(&manifest, &releases, &core_target())?;
    let bytes = download(&archive.url, MAX_CORE).await?;
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if !digest.eq_ignore_ascii_case(&archive.sha256) {
        return Err(Stop::new(
            "core_signature",
            "The Herdr Core download is not the file Herdr's release describes, so it was not installed.",
        ));
    }
    let broken = |what: &str| {
        Stop::new(
            "core_install",
            format!("Herdr Core could not be installed: {what}."),
        )
    };
    let scratch = tempfile::Builder::new()
        .prefix("swarmhub-core-")
        .tempdir()
        .map_err(|_| broken("no temporary folder"))?;
    let packed = scratch.path().join("core.tar.gz");
    fs::write(&packed, &bytes).map_err(|_| broken("the download could not be saved"))?;
    let folder = scratch.path().join("core");
    fs::create_dir(&folder).map_err(|_| broken("no temporary folder"))?;
    let unpack = run_program(
        Path::new("/usr/bin/tar"),
        &[
            "-xzf".into(),
            packed.to_string_lossy().into_owned(),
            "-C".into(),
            folder.to_string_lossy().into_owned(),
        ],
        &[],
        Duration::from_secs(120),
    );
    if !unpack.as_ref().is_ok_and(|ran| ran.ok) {
        return Err(broken(&format!(
            "the archive could not be unpacked ({})",
            said(&unpack)
        )));
    }
    let bundle = folder.join(CORE_BUNDLE);
    let program = bundle.join("Contents/MacOS/herdr-core");
    if !executable(&program) {
        return Err(broken("this release has no Herdr Core app in it"));
    }
    // Nothing of a release runs before its signature is checked.
    if !matches_core_signature(&bundle, &core_requirement(&releases)) {
        return Err(Stop::new(
            "core_signature",
            "The Herdr Core download is not signed by Herdr, so it was not installed.",
        ));
    }
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).map_err(|_| broken("~/.local/bin could not be made"))?;
    let installed = bin.join("herdr-core");
    // The step Herdr's installer takes for a new install: the app installs itself and leaves its command here.
    let ran = run_program(
        &program,
        &[
            "--hc-install-bundle".into(),
            program.to_string_lossy().into_owned(),
            installed.to_string_lossy().into_owned(),
        ],
        &[],
        Duration::from_secs(180),
    );
    if !ran.as_ref().is_ok_and(|ran| ran.ok) || !executable(&installed) {
        return Err(broken(&said(&ran)));
    }
    let short = bin.join("hc");
    if fs::symlink_metadata(&short).is_err() {
        let _ = std::os::unix::fs::symlink("herdr-core", &short);
    }
    Ok((version, installed))
}

fn core_releases() -> String {
    setting("HERDR_RELEASES_URL")
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| CORE_RELEASES.into())
}

/// Herdr's own releases are signed by Herdr's Apple team. A check's local folder holds an ad-hoc build, which must
/// still be an intact one with Herdr Core's name.
fn core_requirement(releases: &str) -> String {
    if releases.starts_with(LOCAL_RELEASES) {
        "=identifier \"dev.herdr.core\"".to_owned()
    } else {
        format!("={CORE_SIGNED_BY}")
    }
}

/// Finds Herdr Core in the folders, or installs SwarmHub's own copy when no command there is Herdr's. Returns its
/// full path and what was done, one sentence each. The copy's folder is added to `folders`.
async fn settle_core(
    folders: &mut Vec<PathBuf>,
    trusted: impl Fn(&Path) -> bool,
    install: impl AsyncFnOnce() -> Result<(String, PathBuf), Stop>,
) -> Result<(PathBuf, Vec<String>), Stop> {
    let search = search_core(folders, &trusted);
    let mut did: Vec<String> = search.skipped.iter().map(|path| skipped_core(path)).collect();
    if let Some(core) = search.found {
        return Ok((core, did));
    }
    let (version, installed) = install().await?;
    // Without this the service would wait for a Core that it does not accept.
    if !trusted(&installed) {
        return Err(Stop::new(
            "core_signature",
            format!(
                "Herdr Core was downloaded, but the command at {} is not signed by Herdr. Move that file away and try again.",
                installed.display()
            ),
        ));
    }
    did.push(format!("Installed Herdr Core {version}."));
    // Herdr Core's command is in a folder of its own choosing: look there too from now on, and nowhere new.
    if let Some(folder) = installed.parent().map(Path::to_path_buf)
        && !folders.contains(&folder)
    {
        folders.push(folder);
    }
    Ok((installed, did))
}

fn matches_core_signature(path: &Path, requirement: &str) -> bool {
    run_program(
        Path::new("/usr/bin/codesign"),
        &[
            "--verify".into(),
            "--strict".into(),
            "-R".into(),
            requirement.into(),
            path.to_string_lossy().into_owned(),
        ],
        &[],
        Duration::from_secs(30),
    )
    .is_ok_and(|ran| ran.ok)
}

// MARK: The access key, the templates, the model list

pub(crate) fn random_hex(bytes: usize) -> Result<String, Stop> {
    let mut random = vec![0_u8; bytes];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| Stop::failed("This computer gave no random numbers for the access key."))?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn valid_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn private_folder(folder: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)
}

/// Writes a file in one step, for the account alone, replacing what was there.
pub(crate) fn write_private(path: &Path, text: &str, mode: u32) -> std::io::Result<()> {
    let draft = path.with_extension("new");
    let _ = fs::remove_file(&draft);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&draft)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(draft, path)
}

/// The starter model list, and in a list written earlier the entries of the programs that came later
/// (`added`, by template name) when it has none for them. What the person wrote is kept.
pub(crate) fn install_catalog(file: &Path, added: &[&str]) -> std::io::Result<bool> {
    if !file.exists() {
        write_private(file, STARTER_CATALOG, 0o600)?;
        return Ok(true);
    }
    if added.is_empty() || !file.symlink_metadata()?.is_file() {
        return Ok(false);
    }
    let mut catalog: Value = serde_json::from_slice(&fs::read(file)?)?;
    let Some(entries) = catalog.as_object_mut() else {
        return Ok(false);
    };
    let starter: Value = serde_json::from_str(STARTER_CATALOG)?;
    let mut changed = false;
    for template in added {
        if !entries.contains_key(*template)
            && let Some(entry) = starter.get(*template)
        {
            entries.insert((*template).to_owned(), entry.clone());
            changed = true;
        }
    }
    if changed {
        write_private(file, &serde_json::to_string_pretty(&catalog)?, 0o600)?;
    }
    Ok(changed)
}

/// The access key in its file; made when the file is missing or does not hold one. True when it was made now.
fn ensure_token(file: &Path) -> Result<(String, bool), Stop> {
    let kept = fs::read_to_string(file)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|token| valid_token(token));
    if let Some(token) = kept {
        return Ok((token, false));
    }
    let unwritable = |_| {
        Stop::failed(format!(
            "The access key could not be saved in {}.",
            file.display()
        ))
    };
    private_folder(file.parent().unwrap_or(Path::new("/"))).map_err(unwritable)?;
    let token = random_hex(32)?;
    write_private(file, &format!("{token}\n"), 0o600).map_err(unwritable)?;
    Ok((token, true))
}

/// Install missing starters and upgrade the exact previous stock templates. Preserve custom templates.
fn write_templates(places: &Places, found: &[(&Program, PathBuf)]) -> Result<Vec<String>, Stop> {
    let mut written = Vec::new();
    for (program, _) in found {
        let file = places.templates.join(format!("{}.md", program.template));
        let text = template_text(program, &places.exe);
        if let Ok(meta) = file.symlink_metadata() {
            let previous = text.replacen(" --workspace-approvals", "", 1);
            if !meta.is_file() || !fs::read_to_string(&file).is_ok_and(|old| old == previous) {
                continue;
            }
        }
        fs::create_dir_all(&places.templates)
            .and_then(|_| write_private(&file, &text, 0o644))
            .map_err(|_| {
                Stop::failed(format!(
                    "The starter template could not be written to {}.",
                    file.display()
                ))
            })?;
        written.push(program.template.to_owned());
    }
    Ok(written)
}

fn ai_program(id: &str) -> Result<&'static Program, Stop> {
    let program = PROGRAMS.iter().find(|p| p.id == id)
        .ok_or_else(|| Stop::failed("Choose a supported AI program."))?;
    if retired(program) {
        return Err(Stop::new("retired", crate::runtimes::GEMINI_RETIRED));
    }
    Ok(program)
}

struct AiOperation(fs::File);

impl Drop for AiOperation {
    fn drop(&mut self) {
        // A concurrent fork can retain a copy until exec. Release the lock when setup ends.
        let _ = self.0.unlock();
    }
}

fn lock_ai(places: &Places, program: &Program) -> Result<AiOperation, Stop> {
    private_folder(&places.data).map_err(|error| Stop::failed(error.to_string()))?;
    let lock = fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600)
        .open(places.data.join(format!("install-ai-{}.lock", program.id)))
        .map_err(|error| Stop::failed(error.to_string()))?;
    lock.try_lock().map_err(|_| Stop::new("install_busy",
        "Another setup attempt may still be running. Scan again before retrying."))?;
    Ok(AiOperation(lock))
}

fn override_name(program: &Program) -> &'static str {
    match program.id {
        "claude" => "SWARMHUB_CLAUDE_BIN",
        "codex" => "SWARMHUB_CODEX_BIN",
        "opencode" => "SWARMHUB_OPENCODE_BIN",
        "antigravity" => "SWARMHUB_ANTIGRAVITY_BIN",
        _ => "SWARMHUB_GEMINI_BIN",
    }
}

fn resolve_ai(name: &str, override_path: Option<&Path>, folders: &[PathBuf]) -> Option<PathBuf> {
    match override_path {
        None => find(name, folders),
        Some(path) if path.is_absolute() => executable(path).then(|| path.to_owned()),
        Some(path) if path.components().count() == 1 => folders.iter()
            .map(|folder| folder.join(path)).find(|path| executable(path)),
        Some(_) => None,
    }
}

fn native_antigravity(home: &Path) -> PathBuf {
    home.join(".local/bin/agy")
}

/// Subscription credentials may only go to the native installation. Neither
/// PATH nor a symlink out of the installation can establish a trusted target.
pub(crate) fn subscription_antigravity(home: &Path, configured: Option<&Path>) -> Option<PathBuf> {
    if !home.is_absolute() {
        return None;
    }
    let stock = native_antigravity(&home.canonicalize().ok()?);
    if stock.canonicalize().ok()? != stock || !executable(&stock) {
        return None;
    }
    if let Some(path) = configured.filter(|path| !path.as_os_str().is_empty()) {
        if !path.is_absolute() || path.canonicalize().ok()? != stock {
            return None;
        }
    }
    Some(stock)
}

fn ai_path(places: &Places, program: &Program, folders: &[PathBuf]) -> Option<PathBuf> {
    let override_path = setting(override_name(program)).map(PathBuf::from);
    if override_path.is_none() && program.id == "antigravity" {
        let native = native_antigravity(&places.home);
        if executable(&native) {
            return Some(native);
        }
    }
    resolve_ai(program.bin, override_path.as_deref(), folders)
}

fn valid_ai(program: &Program, executable: &Path, folders: &[PathBuf]) -> bool {
    ai_versions::probe_version_direct(program.id, executable, folders).is_some()
}

fn add_ai(places: &Places, id: &str, folders: &[PathBuf]) -> Result<Vec<Value>, Stop> {
    let program = ai_program(id)?;
    let _operation = lock_ai(places, program)?;
    register_ai(places, program, folders)
}

/// Register one usable program without reinstalling the service or touching any running terminal.
fn register_ai(places: &Places, program: &Program, folders: &[PathBuf]) -> Result<Vec<Value>, Stop> {
    let id = program.id;
    let executable = ai_path(places, program, folders).ok_or_else(|| Stop::new("not_installed", program.how))?;
    if !valid_ai(program, &executable, folders) {
        return Err(Stop::new("unusable_ai", format!("{} could not report a supported version. {}", program.full, program.how)));
    }
    let lock = fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600)
        .open(places.data.join("add-ai.lock")).map_err(|e| Stop::failed(e.to_string()))?;
    lock.lock().map_err(|e| Stop::failed(e.to_string()))?;
    install_catalog(&places.data.join("runtime-catalog.json"), &[program.template])
        .map_err(|e| Stop::failed(format!("Could not update the AI catalog: {e}")))?;
    fs::create_dir_all(&places.templates).map_err(|e| Stop::failed(e.to_string()))?;
    let dest = places.templates.join(format!("{}.md", program.template));
    let mut draft = tempfile::NamedTempFile::new_in(&places.templates).map_err(|e| Stop::failed(e.to_string()))?;
    draft.write_all(template_text(program, &places.exe).as_bytes()).map_err(|e| Stop::failed(e.to_string()))?;
    match draft.persist_noclobber(&dest) {
        Ok(_) => {}
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists && dest.is_file() => {}
        Err(e) => return Err(Stop::failed(format!("Could not add {}: {e}", program.full))),
    }
    drop(lock);
    let preparation = match id {
        "codex" if !codex_prepared(places, folders) => {
            match fs::create_dir_all(&places.agents) {
                Ok(()) => crate::first_time::prepare_codex(&places.data, &places.exe, || codex_probe(places, folders)),
                Err(error) => Some(json!({
                    "id": id, "done": false,
                    "why": format!("SwarmHub could not open the bots’ folder for Codex preparation ({error})."),
                })),
            }
        }
        "claude" if crate::first_time::claude_notices_agreed(&places.data) => Some(json!({
            "id": id, "done": true, "what": crate::first_time::claude_notices_sentence(),
        })),
        _ => None,
    };
    Ok(preparation.into_iter().collect())
}

/// Whether a template file is one `install` wrote and nobody changed since: only those are removed.
fn own_template(file: &Path, program: &Program, exe: &Path) -> bool {
    let current = template_text(program, exe);
    fs::read_to_string(file).is_ok_and(|text| {
        text == current || text == current.replacen(" --workspace-approvals", "", 1)
    })
}

// MARK: launchd

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The job: this program with `service run`, started at login and again whenever it ends.
fn job_text(label: &str, exe: &Path, log: &Path, settings: &BTreeMap<String, String>) -> String {
    let mut env = String::new();
    for (name, value) in settings {
        env.push_str(&format!(
            "\t\t<key>{}</key>\n\t\t<string>{}</string>\n",
            xml(name),
            xml(value)
        ));
    }
    let (exe, log) = (xml(&exe.to_string_lossy()), xml(&log.to_string_lossy()));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>service</string>
		<string>run</string>
	</array>
	<key>EnvironmentVariables</key>
	<dict>
{env}	</dict>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
	<key>ThrottleInterval</key>
	<integer>10</integer>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#,
        label = xml(label)
    )
}

fn valid_label(label: &str) -> bool {
    (1..=100).contains(&label.len())
        && !label.starts_with('.')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
}

fn launchctl(arguments: &[&str]) -> Result<Ran, Trouble> {
    run_program(
        Path::new("/bin/launchctl"),
        &words(arguments),
        &[],
        Duration::from_secs(30),
    )
}

/// The job as launchd names it for this account's desktop session.
fn job_target(label: &str) -> String {
    // SAFETY: the call only reads this process's user id.
    format!("gui/{}/{label}", unsafe { libc::getuid() })
}

fn job_domain() -> String {
    // SAFETY: the call only reads this process's user id.
    format!("gui/{}", unsafe { libc::getuid() })
}

/// What launchd says about the job: `None` when it does not know it, else the process it runs now, if any.
fn job_state(label: &str) -> Option<Option<u32>> {
    let ran = launchctl(&["print", &job_target(label)]).ok()?;
    ran.ok.then(|| printed_pid(&ran.out))
}

/// The `pid = 123` line of `launchctl print`.
fn printed_pid(text: &str) -> Option<u32> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("pid = "))
        .find_map(|pid| pid.trim().parse().ok())
}

fn unload(label: &str) {
    if job_state(label).is_none() {
        return;
    }
    let _ = launchctl(&["bootout", &job_target(label)]);
    let until = Instant::now() + Duration::from_secs(20);
    while job_state(label).is_some() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn load(job: &Path) -> Result<(), Stop> {
    let job = job.to_string_lossy();
    let mut ran = launchctl(&["bootstrap", &job_domain(), &job]);
    // Just after a job of this name was unloaded, launchd can refuse once.
    for _ in 0..5 {
        if ran.as_ref().is_ok_and(|ran| ran.ok) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
        ran = launchctl(&["bootstrap", &job_domain(), &job]);
    }
    if ran.as_ref().is_ok_and(|ran| ran.ok) {
        return Ok(());
    }
    let why = said(&ran);
    if why.contains("Could not find domain") || why.contains("not supported") {
        return Err(Stop::new(
            "no_session",
            "The service is kept running by your login on this Mac. Log in at the Mac itself (not only over SSH), then try again.",
        ));
    }
    Err(Stop::failed(format!(
        "macOS did not accept the background service ({why})."
    )))
}

/// Whether anything answers HTTP on this machine's port.
fn answers(port: u16) -> bool {
    use std::io::Read;
    let address = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let request = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let mut start = [0_u8; 5];
    stream.write_all(request.as_bytes()).is_ok()
        && stream.read_exact(&mut start).is_ok()
        && &start == b"HTTP/"
}

fn port_free(port: u16) -> bool {
    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).is_ok()
}

// MARK: The commands

struct Asked {
    json: bool,
    /// The person agreed that the agent programs' first-time questions are answered for them (`first_time`).
    answer: bool,
    /// `prepare --undo`: take those answers back.
    undo: bool,
    port: Option<u16>,
    label: String,
}

fn asked(arguments: impl Iterator<Item = OsString>) -> Result<Asked, Stop> {
    const USAGE: &str = "Usage: swarmhub-herdr service status|install|run|remove|prepare|add-ai PROGRAM|browser enable|disable|status|set-lan [--port N] [--label NAME] [--answer-first-time] [--undo] [--install] [--allow-rootful] [--json]";
    let mut asked = Asked {
        json: false,
        answer: false,
        undo: false,
        port: None,
        label: setting(LABEL_ENV)
            .and_then(|label| label.into_string().ok())
            .unwrap_or_else(|| LABEL.into()),
    };
    let mut arguments = arguments.map(|argument| argument.to_string_lossy().into_owned());
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--json" => asked.json = true,
            "--answer-first-time" => asked.answer = true,
            "--undo" => asked.undo = true,
            "--port" => {
                asked.port = Some(
                    arguments
                        .next()
                        .and_then(|port| port.parse().ok())
                        .filter(|port| *port != 0)
                        .ok_or_else(|| Stop::failed(USAGE))?,
                )
            }
            "--label" => {
                asked.label = arguments
                    .next()
                    .filter(|label| valid_label(label))
                    .ok_or_else(|| Stop::failed(USAGE))?
            }
            _ => return Err(Stop::failed(USAGE)),
        }
    }
    Ok(asked)
}

/// One environment value read back from the installed launchd job's plist.
fn job_env(job: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(job).ok()?;
    let after = text.split(&format!("<key>{key}</key>")).nth(1)?;
    let value = after
        .split("<string>")
        .nth(1)?
        .split("</string>")
        .next()?
        .trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// The port the installed job starts the server on, read back from its file.
fn job_port(job: &Path) -> Option<u16> {
    job_env(job, "SWARMHUB_PORT")?.parse().ok()
}

/// Recover workspace roots from the installed job when removing it.
fn removal_places(places: &Places, job_text: &str) -> Result<Places, Stop> {
    let bad_job = || Stop::failed("Could not read the installed launch agent's workspace roots. Restore its plist before running service remove.");
    let document = roxmltree::Document::parse_with_options(
        job_text,
        roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() },
    ).map_err(|_| bad_job())?;
    let dict = document.root_element().first_element_child()
        .filter(|node| node.has_tag_name("dict")).ok_or_else(bad_job)?;
    let vars = dict.children().find(|node| node.has_tag_name("key") && node.text() == Some("EnvironmentVariables"))
        .and_then(|node| node.next_sibling_element())
        .filter(|node| node.has_tag_name("dict")).ok_or_else(bad_job)?;
    let get = |key| vars.children()
        .find(|node| node.has_tag_name("key") && node.text() == Some(key))
        .and_then(|node| node.next_sibling_element())
        .filter(|node| node.has_tag_name("string"))
        .and_then(|node| node.text())
        .map(PathBuf::from);
    let home = get("HOME").unwrap_or_else(|| places.home.clone());
    let config = get("XDG_CONFIG_HOME").filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let data = get("SWARMHUB_DATA_DIR").unwrap_or_else(|| {
        get("XDG_STATE_HOME").unwrap_or_else(|| home.join(".local/state")).join("swarmhub-herdr")
    });
    if !home.is_absolute() || !data.is_absolute() {
        return Err(bad_job());
    }
    Ok(Places {
        token: config.join("swarmhub-herdr/token"),
        templates: config.join("herdr-core/templates"),
        agents: get("SWARMHUB_AGENT_CWD").unwrap_or_else(|| home.join("swarmhub-agents")),
        exe: places.exe.clone(), home, data,
    })
}

/// What is on this computer. Reads only.
fn look(places: &Places, asked: &Asked, folders: &[PathBuf]) -> Value {
    let job = places.job(&asked.label);
    let installed = job.is_file();
    let state = if env::consts::OS == "macos" {
        job_state(&asked.label)
    } else {
        None
    };
    let port = asked
        .port
        .or_else(|| job_port(&job))
        .unwrap_or(DEFAULT_PORT);
    let CoreSearch { found: hc, skipped } = search_core(folders, trusted_core);
    let socket = core_socket_here(&places.home);
    json!({
        "version": update::VERSION,
        "target": update::target(),
        "can_add_ai": true,
        "can_install": env::consts::OS == "macos",
        "program": places.exe,
        "port": port,
        "service": {"installed": installed, "loaded": state.is_some(), "pid": state.flatten(),
                    "answers": answers(port), "label": asked.label, "job": job, "log": places.log()},
        "core": {"installed": hc.is_some(), "path": hc, "version": hc.as_deref().and_then(core_version),
                 "running": core_listens(&socket), "socket": socket, "skipped": skipped},
        "programs": ai_programs(places, folders),
        "access_key": fs::read_to_string(&places.token).is_ok_and(|token| valid_token(token.trim())),
        "access_key_file": places.token,
        "agents_folder": places.agents,
        "data_folder": places.data,
    })
}

async fn install(places: &Places, asked: &Asked) -> Result<Value, Stop> {
    if env::consts::OS != "macos" {
        return Err(Stop::new(
            "not_macos",
            "service install sets up a Mac. On Linux, start the server with `swarmhub-herdr service run` from whatever keeps your programs running.",
        ));
    }
    let job = places.job(&asked.label);
    match fs::read_to_string(&job) {
        Ok(text) => {
            let previous = removal_places(places, &text)?;
            if previous.data != places.data || previous.token != places.token {
                return Err(Stop::failed(format!(
                    "This launch agent uses workspace data at {} and an access key at {}. Match its SWARMHUB_DATA_DIR and XDG_CONFIG_HOME before reinstalling.",
                    previous.data.display(), previous.token.display()
                )));
            }
        }
        Err(why) if why.kind() == std::io::ErrorKind::NotFound => {}
        Err(why) => return Err(Stop::failed(format!("Could not verify workspace roots in {}: {why}", job.display()))),
    }
    let port = asked.port.unwrap_or(DEFAULT_PORT);
    let mut folders = search_folders(&places.home);
    let (_, mut did) =
        settle_core(&mut folders, trusted_core, async || install_core(&places.home).await).await?;
    // Leave any existing service alone until the Core download and verification have completed.
    unload(&asked.label);
    if !port_free(port) {
        return Err(Stop::new(
            "port_busy",
            format!("Another program on this Mac already uses port {port}. Choose another port."),
        ));
    }
    if ensure_token(&places.token)?.1 {
        did.push("Made the access key.".into());
    }
    fs::create_dir_all(&places.agents).map_err(|_| {
        Stop::failed(format!(
            "The folder for your bots' work could not be made at {}.",
            places.agents.display()
        ))
    })?;
    private_folder(&places.data).map_err(|_| {
        Stop::failed(format!(
            "The folder for conversations could not be made at {}.",
            places.data.display()
        ))
    })?;
    let found: Vec<(&Program, PathBuf)> = PROGRAMS
        .iter()
        .filter(|program| !retired(program))
        .filter_map(|program| ai_path(places, program, &folders).filter(|path| valid_ai(program, path, &folders)).map(|path| (program, path)))
        .collect();
    for template in write_templates(places, &found)? {
        did.push(format!("Wrote the starter template {template}."));
    }
    let catalog = places.data.join("runtime-catalog.json");
    // The programs that came after the first starter list.
    let later: Vec<&str> = found
        .iter()
        .filter(|(program, _)| matches!(program.id, "opencode" | "gemini" | "antigravity"))
        .map(|(program, _)| program.template)
        .collect();
    match install_catalog(&catalog, &later) {
        Ok(true) => did.push("Wrote the starter model list.".into()),
        Ok(false) => {}
        Err(_) => did.push("Could not update runtime-catalog.json. Check its JSON and permissions to enable model discovery.".into()),
    }
    let mut settings = BTreeMap::from([
        ("SWARMHUB_PORT".to_owned(), port.to_string()),
        (LABEL_ENV.to_owned(), asked.label.clone()),
    ]);
    for name in CARRIED {
        if let Some(value) = setting(name).and_then(|value| value.into_string().ok()) {
            settings.insert(name.to_owned(), value);
        }
    }
    for (name, path) in [
        ("SWARMHUB_DATA_DIR", places.data.as_path()),
        ("XDG_CONFIG_HOME", places.token.parent().and_then(Path::parent)
            .ok_or_else(|| Stop::failed("The workspace config directory is missing."))?),
    ] {
        let path = path.to_str().ok_or_else(|| Stop::failed("The workspace paths must be representable in the launch agent."))?;
        settings.insert(name.to_owned(), path.to_owned());
    }
    // A home folder that is not the account's own (a check's scratch home) has to be the job's too.
    if account(|entry| entry.pw_dir).is_some_and(|home| home != places.home) {
        settings.insert(
            "HOME".to_owned(),
            places.home.to_string_lossy().into_owned(),
        );
    }
    if !settings.contains_key("SWARMHUB_REMOTE_HOSTS")
        && let Some(existing) = job_env(&job, "SWARMHUB_REMOTE_HOSTS")
    {
        settings.insert("SWARMHUB_REMOTE_HOSTS".to_owned(), existing);
    }
    fs::create_dir_all(job.parent().unwrap_or(Path::new("/")))
        .and_then(|_| {
            write_private(
                &job,
                &job_text(&asked.label, &places.exe, &places.log(), &settings),
                0o644,
            )
        })
        .map_err(|_| {
            Stop::failed(format!(
                "The background service could not be saved in {}.",
                job.display()
            ))
        })?;
    // With the person's agreement, the questions the agent programs would ask the first time are answered now,
    // before the first agent starts. Only the programs that are here, and never more than the one bots' folder.
    let answered = asked.answer.then(|| {
        let said = first_time(places, &folders);
        did.extend(did_lines(&said));
        said
    });
    load(&job)?;
    did.push("Started the SwarmHub service. It starts again when you log in.".into());
    let until = Instant::now() + START_LIMIT;
    while !answers(port) {
        if Instant::now() >= until {
            let log = fs::read_to_string(places.log()).unwrap_or_default();
            let last = log
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("it has written nothing yet");
            return Err(Stop::new(
                "not_started",
                format!(
                    "The service was installed but does not answer on port {port} yet. Its last line: {}",
                    last.chars().take(300).collect::<String>()
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let mut status = look(places, asked, &folders);
    status["did"] = json!(did);
    if let Some(answered) = answered {
        status["first_time"] = answered;
    }
    Ok(status)
}

/// End only live Core instances whose launch key and identity belong to this service's journal.
async fn end_agents(places: &Places) -> usize {
    let file = places.data.join("workspace.sqlite3");
    if !file.is_file() {
        return 0;
    }
    let Ok(db) = history::connection(&file) else {
        return 0;
    };
    let core = crate::core::Core(core_socket_here(&places.home));
    let Ok(hello) = core.identify().await else {
        return 0;
    };
    let Ok(agents) = core.agents().await else {
        return 0;
    };
    let mut ended = 0;
    for agent in agents.iter().filter(|agent| agent.state == "live") {
        let Some(key) = agent.launch_key() else {
            continue;
        };
        if !owned_launch(&db, key, &hello.core.id, &agent.address, agent.created_ms) {
            continue;
        }
        if !core
            .identify()
            .await
            .is_ok_and(|current| current.core.id == hello.core.id)
        {
            break;
        }
        if let Ok(current) = core.agent(&agent.address, agent.created_ms).await
            && current.launch_key() == Some(key)
            && core.end(&current).await.is_ok()
        {
            ended += 1;
        }
    }
    ended
}

fn owned_launch(
    db: &rusqlite::Connection,
    key: &str,
    core: &str,
    address: &str,
    created: u64,
) -> bool {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM journal WHERE launch_key=?1 AND core_id=?2 AND address=?3 AND created_ms=?4)",
        rusqlite::params![key, core, address, created],
        |row| row.get(0),
    ).unwrap_or(false)
}

async fn remove(places: &Places, asked: &Asked) -> Result<Value, Stop> {
    if env::consts::OS != "macos" {
        return Err(Stop::new(
            "not_macos",
            "service remove undoes service install, which sets up a Mac.",
        ));
    }
    let mut did: Vec<String> = Vec::new();
    let job = places.job(&asked.label);
    let was_loaded = job_state(&asked.label).is_some();
    let installed = match fs::read_to_string(&job) {
        Ok(text) => Some(removal_places(places, &text)?),
        Err(why) if why.kind() == std::io::ErrorKind::NotFound && !was_loaded => None,
        Err(why) => return Err(Stop::failed(format!("Could not read {} to identify its workspace: {why}", job.display()))),
    };
    let places = installed.as_ref().unwrap_or(places);
    if was_loaded || installed.is_some() {
        let ended = end_agents(places).await;
        if ended > 0 {
            did.push(format!("Ended {ended} running bot agents."));
        }
    }
    unload(&asked.label);
    if was_loaded {
        did.push("Stopped the SwarmHub service.".into());
    }
    // With the bridge gone nothing would stop its browser boxes: they stop now.
    did.extend(browser_boxes_on_remove(&places.data, &search_folders(&places.home)).await
        .map_err(|why| Stop::failed(format!("Service removal stopped before deleting the installed files. {why}")))?);
    // What the agent programs were told to trust on SwarmHub's word is taken back.
    did.extend(crate::first_time::undo(&places.data));
    if fs::remove_file(&job).is_ok() {
        did.push("Removed the background service, so it no longer starts at login.".into());
    }
    for program in &PROGRAMS {
        let file = places.templates.join(format!("{}.md", program.template));
        if own_template(&file, program, &places.exe) && fs::remove_file(&file).is_ok() {
            did.push(format!(
                "Removed the starter template {}.",
                program.template
            ));
        }
    }
    if fs::remove_file(&places.token).is_ok() {
        did.push("Removed the access key.".into());
        let _ = fs::remove_dir(places.token.parent().unwrap_or(Path::new("/")));
    }
    // The program itself goes last; this process keeps running from the file it was started from.
    let mut name = places.exe.file_name().unwrap_or_default().to_os_string();
    name.push(".previous");
    let _ = fs::remove_file(places.exe.with_file_name(name));
    if fs::remove_file(&places.exe).is_ok() {
        did.push("Removed the SwarmHub service program.".into());
    }
    Ok(json!({
        "did": did,
        "kept": [
            format!("Your conversations, in {}.", places.data.display()),
            format!("Your bots' files, in {}.", places.agents.display()),
            "Herdr Core, which other apps may use.",
        ],
    }))
}

/// The line `service remove` says about browser boxes, if there were any to stop.
async fn browser_boxes_on_remove(data: &Path, folders: &[PathBuf]) -> Result<Option<String>, String> {
    let count = crate::browser_box::stop_all(data, folders).await?;
    crate::browser_box::rest(data, true).await?;
    Ok((count != 0).then(|| format!("Stopped {count} browser box containers; bots keep their browser profiles.")))
}

fn print(json: bool, result: Result<Value, Stop>) -> Result<(), Failed> {
    match result {
        Ok(mut value) => {
            if json {
                value["ok"] = true.into();
                println!("{value}");
            } else {
                for line in value["did"].as_array().into_iter().flatten() {
                    println!("{}", line.as_str().unwrap_or_default());
                }
                if value["did"].is_null() {
                    println!("{}", serde_json::to_string_pretty(&value)?);
                }
                for line in value["kept"].as_array().into_iter().flatten() {
                    println!("Kept: {}", line.as_str().unwrap_or_default());
                }
            }
            Ok(())
        }
        Err(stop) => {
            if json {
                println!(
                    "{}",
                    json!({"ok": false, "error": stop.message, "kind": stop.kind})
                );
                std::process::exit(1);
            }
            Err(stop.message.into())
        }
    }
}

fn codex_probe(places: &Places, folders: &[PathBuf]) -> Option<std::process::Command> {
    let mut command = std::process::Command::new(ai_path(places, ai_program("codex").ok()?, folders)?);
    crate::no_token(&mut command)
        .env("PATH", joined(folders))
        .current_dir(&places.agents);
    Some(command)
}

fn codex_prepared(places: &Places, folders: &[PathBuf]) -> bool {
    if !crate::first_time::codex_hooks_agreed(&places.data) {
        return false;
    }
    let Some(command) = codex_probe(places, folders) else { return false };
    let Some(exe) = places.exe.to_str() else { return false };
    crate::first_time::codex_hook_caches_ready(&places.data, exe, &command)
}

/// Answers the agent programs' first-time questions ahead (`first_time`), for the programs found in `folders`.
fn first_time(places: &Places, folders: &[PathBuf]) -> Value {
    let _ = fs::create_dir_all(&places.agents);
    let _ = private_folder(&places.data);
    let mut answers = crate::first_time::prepare(
        &places.home,
        &places.data,
        &places.agents,
        &places.exe,
        false,
        || codex_probe(places, folders),
    );
    if find("claude", folders).is_some()
        && let Some(items) = answers.as_array_mut()
    {
        items.push(json!({"id":"claude","done":true,"changed":false,
            "what":"Claude Code trusts each bot’s private folder when SwarmHub creates it."}));
        items.push(match crate::first_time::agree_claude_notices(&places.data, true) {
            Ok(()) => json!({"id":"claude-notices","done":true,"changed":false,
                "what":crate::first_time::claude_notices_sentence()}),
            Err(error) => json!({"id":"claude-notices","done":false,"changed":false,
                "why":format!("Claude Code's one-time notices will still be shown: the agreement could not be saved ({error}).")}),
        });
    }
    answers
}

/// What was done about each program's first-time question, one sentence each.
fn did_lines(said: &Value) -> Vec<String> {
    said.as_array()
        .into_iter()
        .flatten()
        .flat_map(|answer| [answer["what"].as_str(), answer["why"].as_str()].into_iter().flatten())
        .map(str::to_owned)
        .collect()
}

#[path = "service/ai_installer.rs"]
pub(crate) mod ai_installer;
#[path = "service/ai_versions.rs"]
mod ai_versions;

// MARK: The AI programs, for an app on another machine

/// The same inventory for CLI and HTTP, without checking the service job or access key.
fn ai_programs(places: &Places, folders: &[PathBuf]) -> Vec<Value> {
    ai_programs_with_cache(places, folders, false)
}

fn ai_programs_with_cache(places: &Places, folders: &[PathBuf], use_cache: bool) -> Vec<Value> {
    PROGRAMS
        .iter()
        // An installed Gemini CLI can opt in through managed accounts only.
        .filter(|program| !retired(program) || ai_path(places, program, folders).is_some())
        .map(|program| {
            let candidate = ai_path(places, program, folders);
            let installed_version = candidate.as_deref().and_then(|path| {
                ai_versions::probe_installed_version(program, path, folders, use_cache)
            });
            let path = candidate.as_deref().filter(|_| installed_version.is_some());
            // The local inventory lists both executables, even before either has a template.
            let name = if retired(program) || PROGRAMS.iter().any(|p| p.id != program.id && !retired(p) && p.name == program.name) {
                program.full
            } else {
                program.name
            };
            json!({
                "id": program.id, "name": name, "full_name": program.full,
                "installed": path.is_some(), "path": path,
                "installed_version": installed_version,
                "latest_version": Value::Null,
                "update_available": false,
                "can_update": path.is_some() && ai_versions::is_updatable_ai(program.id),
                "template": program.template,
                "template_written": places.templates.join(format!("{}.md", program.template)).is_file(),
                "preparation_needed": (program.id == "codex" && path.is_some())
                    .then(|| !codex_prepared(places, folders)),
                "can_install": path.is_none() && ai_installer::plan(places, program, folders, candidate.as_deref()).is_some(),
                "how": if candidate.is_some() && path.is_none() {
                    format!("The workspace found an executable that could not report a supported version. {}", program.how)
                } else { program.how.to_owned() },
                "first_time": program.first_time.replace("{folder}", &places.agents.to_string_lossy()),
            })
        })
        .collect()
}

/// The server's AI programs as `service status` lists them, with whether this server can install each.
fn ai_inventory(use_cache: bool) -> Result<Value, Stop> {
    let places = Places::from_env()?;
    let folders = launch_folders(&places.home);
    Ok(ai_inventory_at_with_cache(&places, &folders, use_cache))
}

fn ai_inventory_at(places: &Places, folders: &[PathBuf]) -> Value {
    ai_inventory_at_with_cache(places, folders, false)
}

fn ai_inventory_at_with_cache(places: &Places, folders: &[PathBuf], use_cache: bool) -> Value {
    let programs = ai_programs_with_cache(places, folders, use_cache);
    json!({
        "programs": programs,
        "can_add_ai": true,
        "verified_install": true,
        "can_update_ai": true,
    })
}

fn add_ai_with_receipt(places: &Places, id: &str) -> Result<Value, Stop> {
    let folders = launch_folders(&places.home);
    let preparation = add_ai(places, id, &folders)?;
    let mut inventory = ai_inventory_at(places, &folders);
    inventory["preparation"] = json!(preparation);
    Ok(inventory)
}

fn install_ai(places: &Places, id: &str) -> Result<Value, Stop> {
    let program = ai_program(id)?;
    let _operation = lock_ai(places, program)?;
    let folders = launch_folders(&places.home);
    install_ai_at(places, program, &folders)
}

fn install_ai_at(places: &Places, program: &Program, folders: &[PathBuf]) -> Result<Value, Stop> {
    let candidate = ai_path(places, program, folders);
    if !candidate.as_deref().is_some_and(|path| valid_ai(program, path, folders)) {
        let plan = ai_installer::plan(places, program, folders, candidate.as_deref())
            .ok_or_else(|| Stop::new("manual_install", program.how))?;
        ai_installer::install(plan, program, folders)?;
        ai_versions::invalidate_installed_cache(program.id);
    }
    let preparation = register_ai(places, program, folders)?;
    let mut inventory = ai_inventory_at(places, folders);
    inventory["preparation"] = json!(preparation);
    Ok(inventory)
}

/// Enforce the same installed/added conditions exposed by GET /api/ais.
pub(crate) async fn review_program_enabled(id: String) -> bool {
    tokio::task::spawn_blocking(move || {
        let Some(program) = PROGRAMS.iter().find(|p| p.id == id && !retired(p)) else { return false };
        let Ok(places) = Places::from_env() else { return false };
        places.templates.join(format!("{}.md", program.template)).is_file()
            && find(program.bin, &search_folders(&places.home)).is_some()
    }).await.unwrap_or(false)
}

fn ai_answer(result: Result<Value, Stop>) -> axum::response::Response {
    use axum::response::IntoResponse;
    match result {
        Ok(view) => axum::Json(view).into_response(),
        Err(stop) => {
            let status = if stop.kind == "unsupported_update" {
                axum::http::StatusCode::BAD_REQUEST
            } else {
                axum::http::StatusCode::CONFLICT
            };
            (
                status,
                axum::Json(json!({"error": stop.message, "kind": stop.kind})),
            )
                .into_response()
        }
    }
}

#[derive(Deserialize, Default)]
struct AiInventoryQuery {
    #[serde(default)]
    refresh: Option<String>,
}

impl AiInventoryQuery {
    fn wants_refresh(&self) -> bool {
        self.refresh
            .as_deref()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
    }
}

async fn ai_inventory_route(
    axum::extract::State(w): axum::extract::State<crate::Workspace>,
    axum::extract::Query(query): axum::extract::Query<AiInventoryQuery>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let refresh = query.wants_refresh();
    let mut result = tokio::task::spawn_blocking(move || {
        let mut inventory = ai_inventory(!refresh)?;
        crate::ai_accounts::add_inventory(w.history.file(), &mut inventory)
            .map_err(|error| Stop::failed(error.to_string()))?;
        Ok(inventory)
    }).await.unwrap_or_else(|_| Err(Stop::failed("The server could not look.")));
    if let Ok(inventory) = &mut result {
        ai_versions::enrich_inventory(inventory, refresh).await;
        crate::ai_accounts::add_account_support(inventory).await;
    }
    ai_answer(result).into_response()
}

async fn ai_update_route(
    axum::extract::State(w): axum::extract::State<crate::Workspace>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if let Err(stop) = ai_versions::reject_non_updatable(&id) {
        return ai_answer(Err(stop)).into_response();
    }
    let mut result = {
        let _guard = crate::ai_accounts::MUTATION.lock().await;
        let id_for_block = id.clone();
        tokio::task::spawn_blocking(move || {
            let places = Places::from_env()?;
            let folders = launch_folders(&places.home);
            let receipt = ai_versions::update_cli_at(&places, &id_for_block, &folders)?;
            let mut inventory = ai_inventory_at(&places, &folders);
            crate::ai_accounts::add_inventory(w.history.file(), &mut inventory)
                .map_err(|error| Stop::failed(error.to_string()))?;
            inventory["update"] = receipt.to_json();
            Ok(inventory)
        })
        .await
        .unwrap_or_else(|_| Err(Stop::failed("The server could not update it.")))
    };
    if let Ok(inventory) = &mut result {
        ai_versions::invalidate_latest_cache(&id).await;
        ai_versions::enrich_inventory(inventory, false).await;
        crate::ai_accounts::add_account_support(inventory).await;
    }
    ai_answer(result).into_response()
}

/// `GET /api/ais/{id}/progress`: how far the installation that runs for this AI is, `{}` when none does. It never
/// waits for the installation, so an app can ask while its own install request is open.
async fn ai_progress_route(axum::extract::Path(id): axum::extract::Path<String>) -> axum::Json<Value> {
    axum::Json(ai_installer::progress(&id).map_or_else(|| json!({}), |progress| json!(progress)))
}

/// `GET /api/ais`: what `service status` says about the AI programs here. `POST /api/ais/{id}` registers one
/// that is installed (`service add-ai`). `POST /api/ais/{id}/install` installs a verified artifact when supported and registers the program. `POST /api/ais/{id}/update` safely updates an allowlisted CLI (`antigravity`, `codex`, `claude`) without interrupting active bot sessions. Signing in is `ai_sign_in.rs`: the server runs the program's own login, and the app shows it.
pub(crate) fn routes() -> axum::Router<crate::Workspace> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/ais", get(ai_inventory_route))
        .route("/api/ais/{id}", post(|axum::extract::Path(id): axum::extract::Path<String>| async move {
            let _guard = crate::ai_accounts::MUTATION.lock().await;
            ai_answer(tokio::task::spawn_blocking(move || {
                let places = Places::from_env()?;
                add_ai_with_receipt(&places, &id)
            }).await.unwrap_or_else(|_| Err(Stop::failed("The server could not add it."))))
        }))
        .route("/api/ais/{id}/install", post(|axum::extract::Path(id): axum::extract::Path<String>| async move {
            let _guard = crate::ai_accounts::MUTATION.lock().await;
            ai_answer(tokio::task::spawn_blocking(move || {
                let places = Places::from_env()?;
                install_ai(&places, &id)
            }).await.unwrap_or_else(|_| Err(Stop::failed("The server could not install it."))))
        }))
        .route("/api/ais/{id}/progress", get(ai_progress_route))
        .route("/api/ais/{id}/update", post(ai_update_route))
}

/// `swarmhub-herdr service status|install|remove`. (`run` is taken before this: it becomes the server.)
pub(crate) async fn cli() -> Result<(), Failed> {
    let mut arguments = env::args_os().skip(2);
    let verb = arguments.next().unwrap_or_default();
    let json = env::args_os().any(|argument| argument == "--json");
    if verb == "browser" {
        return browser_cli(arguments.map(|a| a.to_string_lossy().into_owned()).collect(), json).await;
    }
    let program = (verb == "add-ai").then(|| arguments.next()).flatten();
    let asked = match asked(arguments) {
        Ok(asked) => asked,
        Err(stop) => return print(json, Err(stop)),
    };
    let places = match Places::from_env() {
        Ok(places) => places,
        Err(stop) => return print(json, Err(stop)),
    };
    let result = match verb.to_str() {
        Some("status") => Ok(look(&places, &asked, &search_folders(&places.home))),
        Some("add-ai") => {
            let folders = search_folders(&places.home);
            let id = program.as_deref().and_then(|id| id.to_str()).unwrap_or("");
            add_ai(&places, id, &folders).map(|preparation| {
                let mut report = look(&places, &asked, &folders);
                report["first_time"] = json!(preparation);
                report
            })
        }
        Some("install") => install(&places, &asked).await,
        Some("remove") => remove(&places, &asked).await,
        Some("prepare") if asked.undo => Ok(json!({"did": crate::first_time::undo(&places.data)})),
        Some("prepare") => {
            let folders = search_folders(&places.home);
            let said = first_time(&places, &folders);
            Ok(json!({"first_time": said, "did": did_lines(&said)}))
        }
        _ => Err(Stop::failed(
            "Usage: swarmhub-herdr service status|install|run|remove|prepare|add-ai PROGRAM|browser enable|disable|status|set-lan [--port N] [--label NAME] [--answer-first-time] [--undo] [--install] [--allow-rootful] [--json]",
        )),
    };
    print(json, result)
}

const BROWSER_USAGE: &str = "Usage: swarmhub-herdr service browser enable [--install | --docker-context NAME | --docker-host unix:///PATH] [--allow-rootful] | disable | status | set-lan IP:PORT,... [--json]";

/// `service browser ...` from the command line: progress lines of `enable` go to stdout, or to stderr under `--json`.
async fn browser_cli(args: Vec<String>, json: bool) -> Result<(), Failed> {
    let places = match Places::from_env() {
        Ok(places) => places,
        Err(stop) => return print(json, Err(stop)),
    };
    let folders = search_folders(&places.home);
    let mut say = |line: &str| if json { eprintln!("{line}") } else { println!("{line}") };
    let result = browser(
        &places, &folders, crate::browser_box::IMAGE, &args, crate::browser_box::host_addresses,
        &crate::browser_box::own_docker::Host::here(), &mut say,
    ).await;
    print(json, result)
}

/// The `browser` verbs, against the runtime found in `folders`. `args` are the words after `browser`.
async fn browser(
    places: &Places,
    folders: &[PathBuf],
    image: &str,
    args: &[String],
    host_addresses: fn() -> Vec<String>,
    host: &crate::browser_box::own_docker::Host,
    say: &mut (dyn FnMut(&str) + Send),
) -> Result<Value, Stop> {
    let mut words = args.iter().filter(|a| a.as_str() != "--json");
    let verb = words.next().map(String::as_str).unwrap_or_default();
    if verb == "set-lan" {
        let list = words.next().ok_or_else(|| Stop::failed(BROWSER_USAGE))?;
        if words.next().is_some() {
            return Err(Stop::failed(BROWSER_USAGE));
        }
        return crate::browser_box::set_lan(&places.data, folders, list, host_addresses).await.map_err(Stop::failed);
    }
    use crate::browser_box::{RootfulApproval, install, runtime::DockerTarget};
    let mut allow_rootful = false;
    let mut own = false;
    let mut requested = None;
    while let Some(flag) = words.next() {
        if verb != "enable" {
            return Err(Stop::failed(BROWSER_USAGE));
        }
        match flag.as_str() {
            "--allow-rootful" if !allow_rootful => allow_rootful = true,
            "--install" if !own && requested.is_none() => own = true,
            "--docker-context" | "--docker-host" if requested.is_none() && !own => {
                let value = words.next().filter(|arg| !arg.is_empty() && !arg.starts_with('-'))
                    .ok_or_else(|| Stop::failed(BROWSER_USAGE))?;
                requested = Some(if flag == "--docker-context" {
                    DockerTarget::Context(value.clone())
                } else {
                    DockerTarget::Host(value.clone())
                });
            }
            _ => return Err(Stop::failed(BROWSER_USAGE)),
        }
    }
    let data = &places.data;
    // The bridge shows its own job; this one is only this command's.
    let job = std::sync::Arc::new(install::Progress::default());
    let said = match verb {
        "status" => {
            let status = crate::browser_box::setup_status(data, folders, image).await;
            Ok(install::with_install(host, &job, data, folders, image, status).await)
        }
        "enable" => {
            let run = job.begin(true).ok_or_else(|| Stop::failed(BROWSER_USAGE))?;
            let approval = if allow_rootful { RootfulApproval::LocalCli } else { RootfulApproval::None };
            let order = install::Order { approval, requested: requested.as_ref(), install: own };
            install::turn_on(host, &run, (data, folders, image), order, say).await
        }
        "disable" => match crate::browser_box::disable(data, folders, image).await {
            Ok(status) => crate::browser_box::rest(data, false).await.map(|()| status),
            failed => failed,
        },
        _ => return Err(Stop::failed(BROWSER_USAGE)),
    };
    said.map_err(Stop::failed)
}

/// The Vault key file of a server that has no Keychain and was given no key (`SWARMHUB_VAULT_KEY_FILE`): beside the
/// access key, made at the first start and never replaced. `None` leaves Vault as it was configured, or off.
fn own_vault_key(places: &Places, os: &str, configured: Option<OsString>) -> Option<PathBuf> {
    if os == "macos" || configured.is_some() {
        return None;
    }
    let file = places.token.with_file_name("vault-key");
    match crate::vault::ensure_key(&file, &places.data.join("workspace.sqlite3")) {
        Ok(made) => {
            if made {
                eprintln!("Made the Vault key at {}. Keep a copy of it.", file.display());
            }
            Some(file)
        }
        // The rest of the workspace works without Vault.
        Err(why) => {
            eprintln!("Vault is off: {why} (key file {})", file.display());
            None
        }
    }
}

/// `swarmhub-herdr service run`: gives this process everything the server reads from its environment, with Herdr
/// Core running, and returns for the server to start. It waits while Herdr Core is not installed, so that
/// installing it is all it takes.
pub(crate) fn prepare_run() -> Result<(), Failed> {
    let places = Places::from_env().map_err(|stop| stop.message)?;
    let folders = search_folders(&places.home);
    let path = joined(&folders);
    let (token, _) = ensure_token(&places.token).map_err(|stop| stop.message)?;
    fs::create_dir_all(&places.agents)?;
    let socket = core_socket_here(&places.home);
    let mut told = false;
    let hc = loop {
        let search = search_core(&folders, trusted_core);
        if !told {
            for path in &search.skipped {
                eprintln!("{}", skipped_core(path));
            }
        }
        if let Some(hc) = search.found {
            break hc;
        }
        if core_listens(&socket) {
            break PathBuf::new();
        }
        if !told {
            eprintln!(
                "Herdr Core is not installed. Waiting for it: curl -fsSL https://releases.herdr.dev/core/install.sh | sh"
            );
            told = true;
        }
        std::thread::sleep(Duration::from_secs(15));
    };
    if !hc.as_os_str().is_empty() {
        start_core(&hc, &socket, &path).map_err(|stop| stop.message)?;
    }
    let vault_key = own_vault_key(&places, env::consts::OS, setting(crate::vault::KEY_FILE));
    // SAFETY: the server has not started yet, and nothing else in this process reads the environment meanwhile.
    unsafe {
        env::set_var("PATH", &path);
        env::set_var(AGENT_PATH_ENV, &path);
        env::set_var("SWARMHUB_ACCESS_TOKEN", token);
        env::set_var("HC_SOCKET", &socket);
        if let Some(file) = vault_key {
            env::set_var(crate::vault::KEY_FILE, file);
        }
        if setting("SWARMHUB_AGENT_CWD").is_none() {
            env::set_var("SWARMHUB_AGENT_CWD", &places.agents);
        }
    }
    eprintln!(
        "SwarmHub {}: http://127.0.0.1:{}, Herdr Core at {}",
        update::VERSION,
        setting("SWARMHUB_PORT")
            .and_then(|port| port.into_string().ok())
            .unwrap_or_else(|| DEFAULT_PORT.to_string()),
        socket.display()
    );
    Ok(())
}

/// While the server runs for `service run`: Herdr Core is started again when it has stopped listening. Core
/// keeps its terminals through that; nothing else on this computer would start it.
pub(crate) fn keep_core_running() {
    if setting(AGENT_PATH_ENV).is_none() {
        return;
    }
    let Some(socket) = setting("HC_SOCKET").map(PathBuf::from) else {
        return;
    };
    let Some(home) = setting("HOME").map(PathBuf::from) else {
        return;
    };
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(20));
            if core_listens(&socket) {
                continue;
            }
            let path = setting("PATH")
                .and_then(|path| path.into_string().ok())
                .unwrap_or_default();
            let folders = merged_path(Some(&path), &usual_folders(&home));
            if let Some(hc) = hc(&folders)
                && let Err(stop) = start_core(&hc, &socket, &path)
            {
                eprintln!("{}", stop.message);
            }
        }
    });
}

/// The launchd job that restarts this server when it ends, if one does (`LABEL_ENV`).
pub(crate) fn supervised() -> Option<String> {
    setting(LABEL_ENV)
        .and_then(|label| label.into_string().ok())
        .filter(|label| valid_label(label))
}

/// Has launchd end whatever it runs for the job now and start the program that is under its name.
pub(crate) fn restart_job(label: &str) -> bool {
    launchctl(&["kickstart", "-k", &job_target(label)]).is_ok_and(|ran| ran.ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn finds_herdr_cores_socket_by_cores_own_rule() {
        let home = Path::new("/Users/ada");
        // macOS: no runtime folder, so the socket is in the session's state folder.
        assert_eq!(
            core_socket(home, none, None),
            Path::new("/Users/ada/.local/state/herdr-core/default/default.sock")
        );
        let session = |name: &str| (name == "HC_SESSION").then(|| OsString::from(" check "));
        assert_eq!(
            core_socket(home, session, None),
            Path::new("/Users/ada/.local/state/herdr-core/check/check.sock")
        );
        // Linux with a login session: the runtime folder.
        assert_eq!(
            core_socket(home, none, Some("/run/user/1000".into())),
            Path::new("/run/user/1000/herdr-core/default.sock")
        );
        let runtime = |name: &str| match name {
            "XDG_RUNTIME_DIR" => Some(OsString::from("/tmp/run")),
            "XDG_STATE_HOME" => Some(OsString::from("/tmp/state")),
            _ => None,
        };
        assert_eq!(
            core_socket(home, runtime, Some("/run/user/1000".into())),
            Path::new("/tmp/run/herdr-core/default.sock")
        );
        let state = |name: &str| (name == "XDG_STATE_HOME").then(|| OsString::from("/tmp/state"));
        assert_eq!(
            core_socket(home, state, None),
            Path::new("/tmp/state/herdr-core/default/default.sock")
        );
        let chosen = |name: &str| (name == "HC_SOCKET").then(|| OsString::from("/tmp/own.sock"));
        assert_eq!(core_socket(home, chosen, None), Path::new("/tmp/own.sock"));
    }

    #[test]
    fn reads_the_shells_path_between_the_marks_and_adds_the_usual_folders_once() {
        let noisy =
            format!("Welcome back!\n{PATH_MARK}/opt/tools/bin:/usr/bin:relative{PATH_MARK}\n");
        assert_eq!(
            marked_path(&noisy).as_deref(),
            Some("/opt/tools/bin:/usr/bin:relative")
        );
        assert_eq!(marked_path("no marks"), None);
        assert_eq!(marked_path(&format!("{PATH_MARK}{PATH_MARK}")), None);
        assert_eq!(
            marked_path(&format!("{PATH_MARK}bin:sbin{PATH_MARK}")),
            None
        );
        let usual = [
            PathBuf::from("/usr/bin"),
            PathBuf::from("/opt/homebrew/bin"),
        ];
        assert_eq!(
            merged_path(
                Some("/opt/tools/bin:/usr/bin:relative:/opt/tools/bin"),
                &usual
            ),
            [
                PathBuf::from("/opt/tools/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/opt/homebrew/bin")
            ]
        );
        assert_eq!(merged_path(None, &usual), usual);
        assert!(
            usual_folders(Path::new("/Users/ada"))
                .contains(&PathBuf::from("/Users/ada/.local/bin"))
        );
    }

    #[test]
    fn usual_folders_includes_container_runtime_bins() {
        let home = Path::new("/Users/ada");
        let folders = usual_folders(home);
        assert!(folders.contains(&home.join(".orbstack/bin")));
        #[cfg(target_os = "macos")]
        assert!(folders.contains(&PathBuf::from(
            "/Applications/Docker.app/Contents/Resources/bin"
        )));
    }

    #[test]
    fn a_starter_template_is_one_the_workspace_recognises() {
        let exe = Path::new("/Users/ada/.local/bin/swarmhub-herdr");
        for program in &PROGRAMS {
            let text = template_text(program, exe);
            let command = text
                .lines()
                .find_map(|line| line.strip_prefix("command: "))
                .unwrap();
            assert!(text.starts_with("---\n") && text.ends_with("---\n"));
            let template = crate::core::Template {
                name: program.template.into(),
                description: String::new(),
                error: None,
                command: command.into(),
            };
            let catalog = crate::runtimes::Catalog::default();
            // The agent program is recognised from the command, and can be given a model.
            let shown = serde_json::to_value(catalog.choice(template)).unwrap();
            assert_eq!(shown["runtime"]["harness"], program.full);
            assert_eq!(shown["runtime"]["display_name"], program.name);
            assert_eq!(shown["model_agent"], program.full);
            assert!(crate::core::valid_name(program.template));
        }
        // A path a shell would split is quoted, so the agent still starts.
        let spaced = template_text(&PROGRAMS[0], Path::new("/Users/Ada L/bin/swarmhub-herdr"));
        assert!(spaced.contains("command: '/Users/Ada L/bin/swarmhub-herdr' run-claude"));
    }

    #[test]
    fn the_starter_model_list_is_one_the_workspace_reads() {
        let scratch = tempfile::tempdir().unwrap();
        fs::write(scratch.path().join("runtime-catalog.json"), STARTER_CATALOG).unwrap();
        let catalog = crate::runtimes::Catalog::load(&scratch.path().join("workspace.sqlite3"));
        assert!(catalog.warning.is_none());
        let named: Value = serde_json::from_str(STARTER_CATALOG).unwrap();
        for program in &PROGRAMS {
            assert_eq!(named[program.template]["harness"], program.full);
        }
    }

    #[test]
    fn adding_opencode_to_an_existing_catalog_preserves_custom_providers() {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("runtime-catalog.json");
        let old = r#"{"custom":{"harness":"My CLI","provider":"Local"}}"#;
        fs::write(&file, old).unwrap();
        assert!(!install_catalog(&file, &[]).unwrap());
        assert!(install_catalog(&file, &["swarmhub-opencode"]).unwrap());
        let upgraded: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(upgraded["custom"]["provider"], "Local");
        assert_eq!(upgraded["swarmhub-opencode"]["discover_models"], true);
        assert!(upgraded.get("swarmhub-gemini").is_none());
        assert!(!install_catalog(&file, &["swarmhub-opencode"]).unwrap());
        // Gemini CLI installed later gets its short model names, and the rest stays.
        assert!(install_catalog(&file, &["swarmhub-opencode", "swarmhub-gemini"]).unwrap());
        let upgraded: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(upgraded["custom"]["provider"], "Local");
        assert_eq!(upgraded["swarmhub-gemini"]["harness"], "Gemini CLI");
        assert_eq!(upgraded["swarmhub-gemini"]["models"][0]["id"], "auto");
        assert!(crate::runtimes::Catalog::load(&scratch.path().join("workspace.sqlite3"))
            .warning
            .is_none());
        let override_json =
            r#"{"swarmhub-opencode":{"harness":"OpenCode","discover_models":false}}"#;
        fs::write(&file, override_json).unwrap();
        assert!(!install_catalog(&file, &["swarmhub-opencode"]).unwrap());
        assert_eq!(fs::read_to_string(file).unwrap(), override_json);
    }

    /// A program at `<root>/<path>`, whatever it is.
    fn program(root: &Path, path: &str) -> PathBuf {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        file
    }

    #[test]
    fn another_program_called_hc_is_passed_over_for_herdr_core() {
        let root = tempfile::tempdir().unwrap();
        let folders = [root.path().join("brew"), root.path().join("home/.local/bin")];
        let decoy = program(root.path(), "brew/hc");
        let trusted = |path: &Path| path.starts_with(root.path().join("home"));
        assert_eq!(search_core(&folders, trusted), CoreSearch { found: None, skipped: vec![decoy.clone()] });
        // Core's longer name is found behind the other program, and its short one before that.
        let core = program(root.path(), "home/.local/bin/herdr-core");
        assert_eq!(search_core(&folders, trusted), CoreSearch { found: Some(core), skipped: vec![decoy.clone()] });
        let short = program(root.path(), "home/.local/bin/hc");
        assert_eq!(search_core(&folders, trusted), CoreSearch { found: Some(short), skipped: vec![decoy.clone()] });
        // Without anything to tell by, the first one is used, as on Linux.
        assert_eq!(search_core(&folders, |_| true), CoreSearch { found: Some(decoy.clone()), skipped: vec![] });
        // A file that cannot run is no candidate.
        fs::set_permissions(&decoy, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(search_core(&folders, trusted).skipped.is_empty());
    }

    #[tokio::test]
    async fn setup_installs_its_own_core_when_only_an_unverified_hc_is_there() {
        let root = tempfile::tempdir().unwrap();
        let decoy = program(root.path(), "brew/hc");
        let own = root.path().join("home/.local/bin/herdr-core");
        let trusted = |path: &Path| path == own;
        let mut folders = vec![root.path().join("brew")];
        let (core, did) = settle_core(&mut folders, trusted, async || {
            Ok(("1.2.3".into(), program(root.path(), "home/.local/bin/herdr-core")))
        }).await.unwrap();
        assert_eq!(core, own);
        assert_eq!(did, [skipped_core(&decoy), "Installed Herdr Core 1.2.3.".to_owned()]);
        assert!(did[0].contains(&decoy.display().to_string()));
        // The other program stays first on the PATH and untouched; Core is found by its full path from now on.
        assert_eq!(folders, [root.path().join("brew"), root.path().join("home/.local/bin")]);
        assert!(executable(&decoy));
        assert_eq!(search_core(&folders, trusted).found, Some(own.clone()));
        // Setting up again installs nothing.
        let (core, did) = settle_core(&mut folders, trusted, async || panic!("installed again")).await.unwrap();
        assert_eq!((core, did), (own.clone(), vec![skipped_core(&decoy)]));
    }

    #[tokio::test]
    async fn setup_stops_when_core_cannot_be_installed_or_verified() {
        let root = tempfile::tempdir().unwrap();
        program(root.path(), "brew/hc");
        let mut folders = vec![root.path().join("brew")];
        let stop = settle_core(&mut folders, |_| false, async || Err(Stop::new("core_download", "offline"))).await.unwrap_err();
        assert_eq!(stop.kind, "core_download");
        let installed = program(root.path(), "bin/herdr-core");
        let stop = settle_core(&mut folders, |_| false, async || Ok(("1.2.3".into(), installed.clone()))).await.unwrap_err();
        assert_eq!(stop.kind, "core_signature");
        assert!(stop.message.contains(&installed.display().to_string()));
        assert_eq!(folders, [root.path().join("brew")]);
    }

    #[test]
    fn only_a_checks_own_releases_may_hold_an_unsigned_core() {
        for releases in [CORE_RELEASES, "https://releases.herdr.dev/", "https://example.com", "http://127.0.0.1.example.com:80"] {
            assert_eq!(core_requirement(releases), format!("={CORE_SIGNED_BY}"), "{releases}");
        }
        assert!(!core_requirement("http://127.0.0.1:4000").contains("2W9652Q7QR"));
    }

    #[test]
    fn a_script_called_hc_does_not_have_herdrs_signature() {
        let root = tempfile::tempdir().unwrap();
        let decoy = program(root.path(), "hc");
        let requirement = core_requirement(CORE_RELEASES);
        assert!(!signed_core(&decoy, &requirement) && !signed_core(&decoy, &requirement));
        assert!(!signed_core(&root.path().join("missing"), &requirement));
    }

    #[test]
    fn a_server_without_a_keychain_gets_a_vault_key_of_its_own_once() {
        let root = tempfile::tempdir().unwrap();
        let places = places(root.path());
        let file = root.path().join("config/swarmhub-herdr/vault-key");
        // A Mac has its Keychain, and a configured key is the person's own choice.
        assert_eq!(own_vault_key(&places, "macos", None), None);
        assert_eq!(own_vault_key(&places, "linux", Some("/keys/mine".into())), None);
        assert!(!file.exists());

        assert_eq!(own_vault_key(&places, "linux", None), Some(file.clone()));
        let key = fs::read_to_string(&file).unwrap();
        assert!(valid_token(key.trim()));
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(own_vault_key(&places, "linux", None), Some(file.clone()));
        assert_eq!(fs::read_to_string(&file).unwrap(), key);
        // A key file that cannot be used turns Vault off, not the server, and stays as it is.
        fs::write(&file, "something else\n").unwrap();
        assert_eq!(own_vault_key(&places, "linux", None), None);
        assert_eq!(fs::read_to_string(&file).unwrap(), "something else\n");
    }

    #[test]
    fn makes_an_access_key_once_and_keeps_it_private() {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("swarmhub-herdr/token");
        let (token, made) = ensure_token(&file).unwrap();
        assert!(made && valid_token(&token));
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(file.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(ensure_token(&file).unwrap(), (token.clone(), false));
        // A file that holds no key gets one.
        fs::write(&file, "not a key\n").unwrap();
        let (again, made) = ensure_token(&file).unwrap();
        assert!(made && again != token && valid_token(&again));
    }

    fn places(root: &Path) -> Places {
        Places {
            home: root.into(),
            exe: root.join("bin/swarmhub-herdr"),
            token: root.join("config/swarmhub-herdr/token"),
            templates: root.join("config/herdr-core/templates"),
            data: root.join("state"),
            agents: root.join("agents"),
        }
    }

    /// A fake container CLI in `<root>/bin` that logs its argv to `<root>/log`; `body` is a shell `case` body.
    fn fake_runtime(root: &Path, program: &str, body: &str) -> Vec<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        if program == "docker" {
            return vec![crate::browser_box::lifecycle_tests::fake_cli(root, 1234, &format!("case \"$*\" in\n{body}\nesac"))];
        }
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in\n{body}\nesac\nexit 0\n", root.join("log").display());
        fs::write(bin.join(program), script).unwrap();
        fs::set_permissions(bin.join(program), fs::Permissions::from_mode(0o755)).unwrap();
        vec![bin]
    }

    fn log_of(root: &Path) -> String {
        fs::read_to_string(root.join("log")).unwrap_or_default()
    }

    async fn browser_run(root: &Path, folders: &[PathBuf], image: &str, args: &[&str]) -> Result<Value, Stop> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        browser(&places(root), folders, image, &args, || vec!["192.168.0.42".into()],
            &crate::browser_box::own_docker::Host::here(), &mut |_| {}).await
    }

    const PUBLISHED: &str = "registry.example/swarmhub-browser@sha256:abc";

    #[tokio::test]
    async fn browser_lan_cli_rejects_a_locally_assigned_ip() {
        let root = tempfile::tempdir().unwrap();
        let err = browser_run(root.path(), &[], PUBLISHED, &["set-lan", "192.168.0.42:80"]).await.unwrap_err();
        assert_eq!(err.message, "Browser Box cannot access this server's addresses.");
        assert!(crate::browser_box::settings(&places(root.path()).data).allow_lan_endpoints.is_empty());
    }

    #[tokio::test]
    async fn browser_lan_cli_replaces_only_while_disabled_and_reports_saved_list() {
        let root = tempfile::tempdir().unwrap();
        let data = places(root.path()).data;
        let list = "192.168.0.1:80,192.168.0.1:8443,192.168.0.140:8006";
        browser_run(root.path(), &[], PUBLISHED, &["set-lan", list]).await.unwrap();
        for args in [vec!["set-lan"], vec!["set-lan", "10.0.0.2:80,*"], vec!["set-lan", list, "extra"]] {
            assert!(browser_run(root.path(), &[], PUBLISHED, &args).await.is_err());
        }
        let status = browser_run(root.path(), &[], PUBLISHED, &["status"]).await.unwrap();
        assert_eq!(status["allow_lan_endpoints"], list);
        let mut set = crate::browser_box::settings(&data);
        set.enabled = true;
        crate::browser_box::save(&data, &set).unwrap();
        assert!(browser_run(root.path(), &[], PUBLISHED, &["set-lan", ""]).await.is_err());
        assert_eq!(crate::browser_box::settings(&data), set);
        set.enabled = false;
        crate::browser_box::save(&data, &set).unwrap();
        browser_run(root.path(), &[], PUBLISHED, &["set-lan", ""]).await.unwrap();
        assert!(crate::browser_box::settings(&data).allow_lan_endpoints.is_empty());
    }

    #[tokio::test]
    async fn browser_setup_finds_docker_from_the_service_path_without_a_login_shell() {
        let root = tempfile::tempdir().unwrap();
        let folders = fake_runtime(root.path(), "docker", "");
        let inherited_path = joined(&folders);
        let service_folders = default_service_folders(root.path(), None, Some(&inherited_path));
        assert_eq!(service_folders.first(), folders.first());
        let enabled = browser_run(root.path(), &service_folders, PUBLISHED, &["enable", "--allow-rootful"])
            .await
            .unwrap();
        assert_eq!(enabled["runtime"], "docker");
        assert_eq!(enabled["enabled"], true);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn browser_setup_finds_docker_desktops_per_user_cli_from_a_minimal_service_path() {
        let root = tempfile::tempdir().unwrap();
        let cli = fake_runtime(root.path(), "docker", "")[0].join("docker");
        let desktop = root.path().join(".docker/bin");
        fs::create_dir_all(&desktop).unwrap();
        // Keep this vendor fixture first among the candidates without relying on what the test host installed.
        fs::rename(cli, desktop.join("docker")).unwrap();
        let mut folders = default_service_folders(root.path(), None, Some("/usr/bin:/bin"));
        assert!(folders.contains(&desktop));
        folders.retain(|folder| folder.starts_with(root.path()));
        let status = browser_run(root.path(), &folders, PUBLISHED, &["status"]).await.unwrap();
        assert_eq!(status["runtime"], "docker");
        assert_eq!(status["isolates"], true);
    }

    #[tokio::test]
    async fn browser_status_names_what_to_install_when_no_runtime() {
        let root = tempfile::tempdir().unwrap();
        let nothing = [root.path().join("empty")];
        let status = browser_run(root.path(), &nothing, PUBLISHED, &["status"]).await.unwrap();
        assert_eq!(status["enabled"], false);
        assert!(status["runtime"].is_null() && status["rootless"].is_null());
        assert_eq!(status["image"], PUBLISHED);
        assert!(status["install"].as_str().unwrap().contains("then run this again."));
        assert_eq!((&status["can_install"], &status["install_job"]), (&json!(false), &Value::Null));
        let enable = browser_run(root.path(), &nothing, PUBLISHED, &["enable"]).await.err().unwrap();
        assert_eq!(enable.message, status["install"].as_str().unwrap());
    }

    #[tokio::test]
    async fn enable_refuses_rootful_docker_without_the_flag() {
        let root = tempfile::tempdir().unwrap();
        let folders = fake_runtime(root.path(), "docker", "*SecurityOptions*) printf 'fixture\\n[\"name=seccomp\"]\\n'; exit 0 ;;");
        let refused = browser_run(root.path(), &folders, PUBLISHED, &["enable"]).await.err().unwrap();
        assert!(refused.message.contains("This server's Docker runs as root, so turning on the browser box gives SwarmHub's account root-equivalent access to this server."));
        assert!(!crate::browser_box::enabled(&root.path().join("state")));
        assert!(!log_of(root.path()).contains("pull"));
        // With the flag it goes through and remembers the answer.
        let status = browser_run(root.path(), &folders, PUBLISHED, &["status"]).await.unwrap();
        assert_eq!(status["rootless"], false);
        let on = browser_run(root.path(), &folders, PUBLISHED, &["enable", "--allow-rootful"]).await.unwrap();
        assert_eq!(on["enabled"], true);
        assert_eq!(on["rootless"], false);
        assert!(crate::browser_box::settings(&root.path().join("state")).rootful_ok);
    }

    #[tokio::test]
    async fn status_does_not_claim_rootful_when_the_daemon_is_down() {
        let root = tempfile::tempdir().unwrap();
        let folders = fake_runtime(root.path(), "docker", "*SecurityOptions*) echo 'Cannot connect' >&2; exit 1 ;;");
        let status = browser_run(root.path(), &folders, PUBLISHED, &["status"]).await.unwrap();
        assert!(status["runtime"] == "docker" && status["rootless"].is_null());
        let hint = status["isolates"].as_str().unwrap();
        assert!(hint.starts_with("Docker daemon info probe exited unsuccessfully."));
        assert!(hint.contains("socket") && !hint.contains("Cannot connect"));
        for args in [vec!["enable"], vec!["enable", "--allow-rootful"]] {
            let refusal = browser_run(root.path(), &folders, PUBLISHED, &args).await.err().unwrap();
            assert_eq!(refusal.message, hint);
        }
        let log = log_of(root.path());
        assert!(!log.contains("image inspect") && !log.contains("pull "));
    }

    #[tokio::test]
    async fn enable_refuses_podman_until_its_isolation_is_verified() {
        let root = tempfile::tempdir().unwrap();
        let folders = fake_runtime(root.path(), "podman", "*Rootless*) echo true ;;\n*NetworkBackend*) echo netavark ;;");
        let refused = browser_run(root.path(), &folders, PUBLISHED, &["enable"]).await.err().unwrap();
        assert_eq!(refused.message, "Podman's isolation is not verified yet; use Docker (rootless preferred).");
        assert!(!crate::browser_box::enabled(&root.path().join("state")));
        assert!(!log_of(root.path()).contains("pull"));
        let status = browser_run(root.path(), &folders, PUBLISHED, &["status"]).await.unwrap();
        assert_eq!(status["isolates"], "Podman's isolation is not verified yet; use Docker (rootless preferred).");
    }

    #[tokio::test]
    async fn enable_with_a_local_image_asks_for_a_build_instead_of_pulling() {
        let root = tempfile::tempdir().unwrap();
        let folders = fake_runtime(root.path(), "docker", "*SecurityOptions*) printf 'fixture\\n[\"name=rootless\"]\\n'; exit 0 ;;\n*inspect*) echo 'No such image' >&2; exit 1 ;;");
        let refused = browser_run(root.path(), &folders, "local/swarmhub-browser:dev", &["enable"]).await.err().unwrap();
        assert!(refused.message.starts_with("Build the image first: docker build -t local/swarmhub-browser:dev"));
        assert!(!log_of(root.path()).contains("pull"));
        assert!(!crate::browser_box::enabled(&root.path().join("state")));
    }

    #[tokio::test]
    async fn registry_refusal_distinguishes_a_missing_image_from_a_failed_pull() {
        let root = tempfile::tempdir().unwrap();
        let folders = fake_runtime(root.path(), "docker",
            "\"image inspect\"*) echo 'No such image' >&2; exit 1 ;;\npull*) echo 'registry access denied' >&2; exit 1 ;;");
        let refused = browser_run(root.path(), &folders, PUBLISHED, &["enable", "--allow-rootful"]).await.err().unwrap();
        assert_eq!(refused.message, "Could not pull the browser image from the registry: registry access denied");
        assert!(!crate::browser_box::enabled(&root.path().join("state")));
    }

    async fn seed_browser_pair(root: &Path, folders: &[PathBuf]) {
        use crate::browser_box::runtime::{self, Owner};
        let runtime = runtime::find(folders).await.unwrap();
        let owner = Owner::new(&places(root).data, "ab").unwrap();
        runtime.prepare_resources(&owner).await.unwrap();
        runtime.exec(runtime.create_box(&owner, PUBLISHED, &crate::browser_box::runtime::Locale::default())).await.unwrap();
        runtime.exec(runtime.create_door(&owner, PUBLISHED, &[], "")).await.unwrap();
    }

    #[tokio::test]
    async fn disable_keeps_volumes() {
        let root = tempfile::tempdir().unwrap();
        let folders = fake_runtime(root.path(), "docker", "");
        browser_run(root.path(), &folders, PUBLISHED, &["enable", "--allow-rootful"]).await.unwrap();
        seed_browser_pair(root.path(), &folders).await;
        let off = browser_run(root.path(), &folders, PUBLISHED, &["disable"]).await.unwrap();
        assert_eq!(off["enabled"], false);
        assert!(off["did"][0].as_str().unwrap().starts_with("Browser boxes stopped."));
        let log = log_of(root.path());
        assert_eq!(log.lines().filter(|l| l.starts_with("stop ")).count(), 2, "{log}");
        assert!(!log.contains("volume rm"), "{log}");
        assert!(!crate::browser_box::enabled(&root.path().join("state")));
    }

    #[tokio::test]
    async fn service_remove_stops_browser_boxes_and_keeps_their_volumes() {
        let root = tempfile::tempdir().unwrap();
        let folders = fake_runtime(root.path(), "docker", "");
        assert_eq!(browser_boxes_on_remove(&places(root.path()).data, &folders).await.unwrap(), None);
        assert_eq!(log_of(root.path()), "");
        browser_run(root.path(), &folders, PUBLISHED, &["enable", "--allow-rootful"]).await.unwrap();
        seed_browser_pair(root.path(), &folders).await;
        let said = browser_boxes_on_remove(&places(root.path()).data, &folders).await.unwrap();
        assert_eq!(said.as_deref(), Some("Stopped 2 browser box containers; bots keep their browser profiles."));
        let log = log_of(root.path());
        assert_eq!(log.lines().filter(|l| l.starts_with("stop ")).count(), 2, "{log}");
        assert!(!log.contains("volume rm"), "{log}");
    }

    #[test]
    fn install_route_guides_manually_and_serializes_with_add() {
        let scratch = tempfile::tempdir().unwrap();
        let places = places(scratch.path());
        let program = ai_program("codex").unwrap();
        let operation = lock_ai(&places, program).unwrap();
        assert_eq!(add_ai(&places, "codex", &[]).unwrap_err().kind, "install_busy");
        assert_eq!(install_ai(&places, "codex").unwrap_err().kind, "install_busy");
        let _inherited = operation.0.try_clone().unwrap();
        drop(operation);
        drop(lock_ai(&places, program).unwrap());
        assert_eq!(install_ai_at(&places, program, &[]).unwrap_err().kind, "manual_install");
        assert!(!places.templates.exists());
    }

    #[test]
    fn registration_requires_a_working_supported_executable() {
        let scratch = tempfile::tempdir().unwrap();
        let places = places(scratch.path());
        let folders = [scratch.path().to_owned()];
        let executable = scratch.path().join("opencode2");
        fs::write(&executable, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(add_ai(&places, "opencode", &folders).unwrap_err().kind, "unusable_ai");
        fs::write(&executable, "#!/bin/sh\necho 1.4.0\n").unwrap();
        assert_eq!(add_ai(&places, "opencode", &folders).unwrap_err().kind, "unusable_ai");
        assert!(!places.templates.exists());
        assert!(!places.data.join("runtime-catalog.json").exists());
        fs::write(&executable, "#!/bin/sh\necho opencode 2.3.0\n").unwrap();
        add_ai(&places, "opencode", &folders).unwrap();
        assert!(places.templates.join("swarmhub-opencode.md").is_file());
    }

    #[test]
    fn codex_preparation_state_survives_inventory_refresh() {
        let scratch = tempfile::tempdir().unwrap();
        let places = places(scratch.path());
        let folders = [scratch.path().to_owned()];
        let executable = scratch.path().join("codex");
        fs::write(&executable, "#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho codex-cli 1.2.3\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let pending = || ai_programs(&places, &folders).into_iter()
            .find(|program| program["id"] == "codex").unwrap()["preparation_needed"].clone();
        assert_eq!(pending(), true);
        private_folder(&places.data).unwrap();
        crate::first_time::agree_codex_hooks(&places.data, true).unwrap();
        // An older agreement by itself does not prove that the current executable can prepare its hooks.
        assert_eq!(pending(), true);
        let receipt = add_ai(&places, "codex", &folders).unwrap();
        assert_eq!(receipt[0]["done"], false);
        assert_eq!(pending(), true);
        fs::remove_file(executable).unwrap();
        assert_eq!(pending(), Value::Null);
    }

    #[test]
    fn old_install_route_registers_an_existing_guided_provider() {
        let scratch = tempfile::tempdir().unwrap();
        let places = places(scratch.path());
        let folders = [scratch.path().to_owned()];
        let program = ai_program("antigravity").unwrap();
        let _operation = lock_ai(&places, program).unwrap();
        assert_eq!(install_ai_at(&places, program, &folders).unwrap_err().kind, "manual_install");
        let binary = scratch.path().join("agy");
        fs::write(&binary, "#!/bin/sh\necho 1.2.3\n").unwrap();
        fs::set_permissions(binary, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(install_ai_at(&places, program, &folders).unwrap()["verified_install"], true);
        assert!(places.templates.join("swarmhub-antigravity.md").is_file());
    }

    #[test]
    fn adds_only_the_selected_installed_ai_and_keeps_custom_templates() {
        let scratch = tempfile::tempdir().unwrap();
        let places = places(scratch.path());
        let bin = scratch.path().join("tools");
        fs::create_dir_all(&bin).unwrap();
        for tool in ["agy", "codex"] {
            let file = bin.join(tool);
            fs::write(&file, "#!/bin/sh\necho 1.2.3\n").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let folders = [bin];
        assert!(add_ai(&places, "gemini", &folders).is_err());
        add_ai(&places, "antigravity", &folders).unwrap();
        let added = places.templates.join("swarmhub-antigravity.md");
        assert!(fs::read_to_string(&added).unwrap().contains("run-antigravity"));
        fs::write(&added, "my custom template").unwrap();
        add_ai(&places, "antigravity", &folders).unwrap();
        assert_eq!(fs::read_to_string(&added).unwrap(), "my custom template");
        assert!(!places.templates.join("swarmhub-codex.md").exists());
        assert!(!places.job(LABEL).exists());
    }

    #[test]
    fn writes_templates_for_the_programs_found_and_leaves_a_persons_own_alone() {
        let scratch = tempfile::tempdir().unwrap();
        let places = places(scratch.path());
        let bin = scratch.path().join("tools");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("codex"), "#!/bin/sh\n").unwrap();
        fs::write(bin.join("claude"), "not executable").unwrap();
        fs::set_permissions(bin.join("codex"), fs::Permissions::from_mode(0o755)).unwrap();
        let found: Vec<(&Program, PathBuf)> = PROGRAMS
            .iter()
            .filter_map(|program| Some((program, find(program.bin, &[bin.clone()])?)))
            .collect();
        assert_eq!(found.len(), 1);
        assert_eq!(
            write_templates(&places, &found).unwrap(),
            ["swarmhub-codex"]
        );
        let codex = places.templates.join("swarmhub-codex.md");
        assert!(own_template(&codex, &PROGRAMS[1], &places.exe));
        assert!(!places.templates.join("swarmhub-claude.md").exists());
        let previous =
            template_text(&PROGRAMS[1], &places.exe).replacen(" --workspace-approvals", "", 1);
        fs::write(&codex, previous).unwrap();
        assert_eq!(
            write_templates(&places, &found).unwrap(),
            ["swarmhub-codex"]
        );
        assert!(
            fs::read_to_string(&codex)
                .unwrap()
                .contains("run-codex --workspace-approvals")
        );
        // Written once: a second install changes nothing, and a template someone edited is theirs.
        assert!(write_templates(&places, &found).unwrap().is_empty());
        fs::write(&codex, "---\ncommand: codex --my-own-way\n---\n").unwrap();
        assert!(write_templates(&places, &found).unwrap().is_empty());
        assert!(!own_template(&codex, &PROGRAMS[1], &places.exe));
        assert_eq!(
            fs::read_to_string(&codex).unwrap(),
            "---\ncommand: codex --my-own-way\n---\n"
        );
    }

    #[test]
    fn removal_recovers_workspace_roots_from_the_installed_job() {
        let caller = places(Path::new("/caller"));
        let settings = BTreeMap::from([
            ("HOME".to_owned(), "/job-home".to_owned()),
            ("XDG_CONFIG_HOME".to_owned(), "/job config & data".to_owned()),
            ("XDG_STATE_HOME".to_owned(), "/old-state".to_owned()),
            ("SWARMHUB_DATA_DIR".to_owned(), "/browser-workspace".to_owned()),
        ]);
        let job = job_text(LABEL, &caller.exe, &caller.log(), &settings);
        let installed = removal_places(&caller, &job).unwrap();
        assert_eq!(installed.data, Path::new("/browser-workspace"));
        assert_eq!(installed.token, Path::new("/job config & data/swarmhub-herdr/token"));
        assert_eq!(installed.agents, Path::new("/job-home/swarmhub-agents"));
        assert!(removal_places(&caller, "invalid plist").is_err());
    }

    #[test]
    fn the_job_starts_this_program_at_login_and_keeps_it_running() {
        let settings = BTreeMap::from([
            ("SWARMHUB_PORT".to_owned(), "8790".to_owned()),
            (LABEL_ENV.to_owned(), "com.example.check".to_owned()),
            ("XDG_STATE_HOME".to_owned(), "/tmp/a&b".to_owned()),
        ]);
        let text = job_text(
            "com.example.check",
            Path::new("/Users/ada/.local/bin/swarmhub-herdr"),
            Path::new("/Users/ada/.local/state/swarmhub-herdr/service.log"),
            &settings,
        );
        for part in [
            "<key>Label</key>\n\t<string>com.example.check</string>",
            "<string>/Users/ada/.local/bin/swarmhub-herdr</string>\n\t\t<string>service</string>\n\t\t<string>run</string>",
            "<key>RunAtLoad</key>\n\t<true/>",
            "<key>KeepAlive</key>\n\t<true/>",
            "<key>SWARMHUB_PORT</key>\n\t\t<string>8790</string>",
            "<string>/tmp/a&amp;b</string>",
        ] {
            assert!(text.contains(part), "{part}\n{text}");
        }
        for name in ["DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_CONFIG", "DOCKER_CERT_PATH", "DOCKER_TLS_VERIFY"] {
            assert!(!CARRIED.contains(&name));
            assert!(!text.contains(name));
        }
        let scratch = tempfile::tempdir().unwrap();
        let job = scratch.path().join("job.plist");
        fs::write(&job, &text).unwrap();
        assert_eq!(job_port(&job), Some(8790));
        assert_eq!(job_port(&scratch.path().join("none.plist")), None);
        assert!(
            valid_label("com.example.check")
                && !valid_label("a b")
                && !valid_label("")
                && !valid_label("../x")
        );
    }

    #[test]
    fn reads_what_launchd_prints_and_what_was_asked() {
        let printed =
            "gui/501/com.example.check = {\n\tstate = running\n\n\tprogram = /x\n\tpid = 4242\n}\n";
        assert_eq!(printed_pid(printed), Some(4242));
        assert_eq!(printed_pid("state = waiting\n"), None);
        let args = |list: &[&str]| {
            asked(
                list.iter()
                    .map(OsString::from)
                    .collect::<Vec<_>>()
                    .into_iter(),
            )
        };
        let plain = args(&["--json", "--port", "8790", "--label", "com.example.check"]).unwrap();
        assert!(plain.json && plain.port == Some(8790) && plain.label == "com.example.check");
        assert!(
            args(&["--port", "0"]).is_err()
                && args(&["--label", "a b"]).is_err()
                && args(&["--nope"]).is_err()
        );
    }

    #[test]
    fn takes_only_an_archive_herdrs_own_releases_name() {
        let releases = "https://releases.herdr.dev";
        let manifest = br#"{"version":"0.1.21","generation":1,"targets":{
            "macos-aarch64":{"url":"https://releases.herdr.dev/core/0.1.21/herdr-core-macos-aarch64.tar.gz",
                             "sha256":"1ab38dd9270f63a8f794d6d60e8702eb0d1c85a72bda85d735e5eea43f05ffed"},
            "macos-x86_64":{"url":"https://elsewhere.example/core.tar.gz",
                            "sha256":"1ab38dd9270f63a8f794d6d60e8702eb0d1c85a72bda85d735e5eea43f05ffed"}}}"#;
        let (version, archive) = core_archive(manifest, releases, "macos-aarch64").unwrap();
        assert_eq!(version, "0.1.21");
        assert!(archive.url.ends_with("herdr-core-macos-aarch64.tar.gz"));
        // An archive somewhere else, a machine with no build, and a description that is not one.
        assert_eq!(
            core_archive(manifest, releases, "macos-x86_64")
                .unwrap_err()
                .kind,
            "core_download"
        );
        assert!(
            core_archive(manifest, releases, "plan9-mips")
                .unwrap_err()
                .message
                .contains("plan9-mips")
        );
        assert!(core_archive(b"<html>", releases, "macos-aarch64").is_err());
        assert_eq!(
            core_target(),
            format!("{}-{}", env::consts::OS, env::consts::ARCH)
        );
    }

    #[test]
    fn removal_requires_the_exact_service_launch_identity() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE journal (launch_key TEXT, core_id TEXT, address TEXT, created_ms INTEGER);
             INSERT INTO journal VALUES ('managed', 'core-a', 't7', 11);"
        ).unwrap();
        assert!(owned_launch(&db, "managed", "core-a", "t7", 11));
        assert!(!owned_launch(&db, "external", "core-a", "t7", 11));
        assert!(!owned_launch(&db, "managed", "core-b", "t7", 11));
        assert!(!owned_launch(&db, "managed", "core-a", "t7", 12));
        assert!(!owned_launch(&db, "managed", "core-a", "t8", 11));
    }

    #[test]
    fn carried_settings_and_job_env_preserve_remote_hosts() {
        assert!(CARRIED.contains(&"SWARMHUB_REMOTE_HOSTS"));
        let scratch = tempfile::tempdir().unwrap();
        let job = scratch.path().join("com.konrad.agentapp.service.plist");
        let settings = BTreeMap::from([
            ("SWARMHUB_PORT".to_owned(), "8787".to_owned()),
            (
                "SWARMHUB_REMOTE_HOSTS".to_owned(),
                "myserver.tail123.ts.net:8444".to_owned(),
            ),
        ]);
        fs::write(
            &job,
            job_text(LABEL, Path::new("/tmp/swarmhub-herdr"), Path::new("/tmp/s.log"), &settings),
        )
        .unwrap();
        assert_eq!(job_port(&job), Some(8787));
        assert_eq!(
            job_env(&job, "SWARMHUB_REMOTE_HOSTS").as_deref(),
            Some("myserver.tail123.ts.net:8444")
        );
        assert_eq!(job_env(&job, "MISSING_KEY"), None);
    }

    #[tokio::test]
    async fn install_and_remove_are_for_macs_and_say_so_elsewhere() {
        if env::consts::OS == "macos" {
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let places = places(scratch.path());
        let asked = Asked {
            json: true,
            answer: false,
            undo: false,
            port: None,
            label: LABEL.into(),
        };
        assert_eq!(remove(&places, &asked).await.unwrap_err().kind, "not_macos");
    }

    #[test]
    fn safe_core_files_paths_filters_unsafe_inputs_and_includes_canonical_target() {
        assert!(safe_core_files_paths(Path::new("relative/files")).is_empty());
        assert!(safe_core_files_paths(Path::new("/")).is_empty());
        assert!(safe_core_files_paths(Path::new("/tmp/has*glob")).is_empty());
        assert!(safe_core_files_paths(Path::new("/tmp/has?glob")).is_empty());
        assert!(safe_core_files_paths(Path::new("/tmp/has[0]")).is_empty());
        assert!(safe_core_files_paths(Path::new("/tmp/has{a}")).is_empty());
        assert!(safe_core_files_paths(Path::new("/tmp/has(a)")).is_empty());
        assert!(safe_core_files_paths(Path::new("/tmp/has)b")).is_empty());
        assert!(safe_core_files_paths(Path::new("/tmp/has\\slash")).is_empty());
        assert!(safe_core_files_paths(Path::new("/tmp/has\nctrl")).is_empty());

        let scratch = tempfile::tempdir().unwrap();
        let real = scratch.path().join("real-files");
        fs::create_dir_all(&real).unwrap();
        let link = scratch.path().join("link-files");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let paths = safe_core_files_paths(&link);
        let canon = fs::canonicalize(&real).unwrap();
        assert!(paths.iter().any(|p| p == link.to_str().unwrap()), "{paths:?}");
        assert!(paths.iter().any(|p| p == canon.to_str().unwrap()), "{paths:?}");
        assert_eq!(
            safe_core_files_paths(Path::new(&format!("{}/", canon.display()))),
            vec![canon.to_str().unwrap().to_owned()]
        );
    }

    #[test]
    fn ai_inventory_reports_installed_versions_and_rejects_disallowed_update_with_400() {
        let scratch = tempfile::tempdir().unwrap();
        let places = places(scratch.path());
        let bin = scratch.path().join("tools");
        fs::create_dir_all(&bin).unwrap();
        for (file, out) in [
            ("agy", "1.6.1"),
            ("codex", "codex-cli 0.177.3"),
            ("claude", "2.1.239 (Claude Code)"),
            ("opencode2", "opencode 2.3.2"),
        ] {
            let path = bin.join(file);
            fs::write(&path, format!("#!/bin/sh\necho '{out}'\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let inv = ai_inventory_at(&places, &[bin]);
        assert_eq!(inv["can_update_ai"], true);
        let find_prog = |id: &str| {
            inv["programs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(find_prog("antigravity")["installed_version"], "1.6.1");
        assert_eq!(find_prog("antigravity")["can_update"], true);
        assert_eq!(find_prog("codex")["installed_version"], "0.177.3");
        assert_eq!(find_prog("codex")["can_update"], true);
        assert_eq!(find_prog("claude")["installed_version"], "2.1.239");
        assert_eq!(find_prog("claude")["can_update"], true);
        assert_eq!(find_prog("opencode")["installed_version"], "2.3.2");
        assert_eq!(find_prog("opencode")["can_update"], false);

        let resp = ai_answer(Err(ai_versions::reject_non_updatable("opencode").unwrap_err()));
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn refresh_inventory_updates_installed_cache_for_shim_executables() {
        let scratch = tempfile::tempdir().unwrap();
        let places = places(scratch.path());
        let bin = scratch.path().join("shim-tools");
        fs::create_dir_all(&bin).unwrap();
        let state = scratch.path().join("codex-ver");
        fs::write(&state, "codex-cli 0.177.3\n").unwrap();
        let codex = bin.join("codex");
        fs::write(
            &codex,
            format!("#!/bin/sh\n/bin/cat \"{}\"\n", state.display()),
        )
        .unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();

        let version_of = |use_cache: bool| {
            let inv = ai_inventory_at_with_cache(&places, std::slice::from_ref(&bin), use_cache);
            inv["programs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == "codex")
                .unwrap()["installed_version"]
                .as_str()
                .map(str::to_owned)
        };

        assert_eq!(version_of(true).as_deref(), Some("0.177.3"));
        fs::write(&state, "codex-cli 0.179.0\n").unwrap();
        // Refresh (`use_cache = false`) re-probes and updates the cache entry.
        assert_eq!(version_of(false).as_deref(), Some("0.179.0"));
        // Next cached read must NOT revert to stale 0.177.3.
        assert_eq!(version_of(true).as_deref(), Some("0.179.0"));
    }

    #[test]
    fn templates_stamp_changes_on_create_modify_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let empty = templates_stamp_in(dir.path());
        assert_eq!(empty, "");

        let file = dir.path().join("claude.toml");
        fs::write(&file, "name = \"claude\"\n").unwrap();
        let created = templates_stamp_in(dir.path());
        assert_ne!(created, empty);

        fs::write(&file, "name = \"claude\"\ncommand = \"claude --auto\"\n").unwrap();
        let modified = templates_stamp_in(dir.path());
        assert_ne!(modified, created);

        fs::remove_file(&file).unwrap();
        assert_eq!(templates_stamp_in(dir.path()), empty);
    }

    #[test]
    fn agent_command_disables_claude_autoupdater_only_for_claude() {
        let claude = agent_command("claude", "SWARMHUB_CLAUDE_BIN");
        let claude_env: Vec<_> = claude.get_envs().collect();
        assert!(
            claude_env
                .iter()
                .any(|(k, v)| *k == std::ffi::OsStr::new("DISABLE_AUTOUPDATER")
                    && *v == Some(std::ffi::OsStr::new("1"))),
            "expected DISABLE_AUTOUPDATER=1 on claude agent_command"
        );

        let codex = agent_command("codex", "SWARMHUB_CODEX_BIN");
        assert!(
            !codex
                .get_envs()
                .any(|(k, _)| k == std::ffi::OsStr::new("DISABLE_AUTOUPDATER")),
            "did not expect DISABLE_AUTOUPDATER on codex agent_command"
        );
    }
}
