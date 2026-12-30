//! Workspace-owned AI accounts and their Core template projections.
use crate::{Workspace, core::Failure, history, service};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path as FilePath, PathBuf},
};

pub(crate) static MUTATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Supplier {
    program: &'static str,
    name: &'static str,
    stock_template: &'static str,
    agent: crate::runtimes::ModelAgent,
    template_home: &'static str,
    credentials_present: fn(&FilePath) -> bool,
    config: &'static str,
    config_name: &'static str,
    home_variables: &'static [&'static str],
    cleared_variables: &'static [&'static str],
}

const CODEX: Supplier = Supplier {
    program: "codex",
    name: "Codex",
    stock_template: "swarmhub-codex",
    agent: crate::runtimes::ModelAgent::Codex,
    template_home: "SWARMHUB_MANAGED_CODEX_HOME",
    credentials_present: |dir| crate::codex_agent::has_codex_auth(&dir.join("auth.json")),
    config: "cli_auth_credentials_store = \"file\"\n",
    config_name: "config.toml",
    home_variables: &["CODEX_HOME", "CODEX_SQLITE_HOME"],
    cleared_variables: &["OPENAI_API_KEY", "CODEX_API_KEY"],
};

const CLAUDE: Supplier = Supplier {
    program: "claude",
    name: "Claude Code",
    stock_template: "swarmhub-claude",
    agent: crate::runtimes::ModelAgent::Claude,
    template_home: "SWARMHUB_MANAGED_CLAUDE_HOME",
    credentials_present: |dir| present(&dir.join(".credentials.json")),
    config: "",
    config_name: ".swarmhub-claude",
    home_variables: &["CLAUDE_CONFIG_DIR"],
    cleared_variables: &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY"],
};

const GEMINI: Supplier = Supplier {
    program: "gemini",
    name: "Gemini CLI",
    stock_template: "swarmhub-gemini",
    agent: crate::runtimes::ModelAgent::Gemini,
    template_home: "SWARMHUB_MANAGED_GEMINI_HOME",
    credentials_present: gemini_oauth_present,
    config: "",
    config_name: ".swarmhub-gemini",
    home_variables: &["GEMINI_CLI_HOME"],
    cleared_variables: &["GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_APPLICATION_CREDENTIALS", "CLOUD_SHELL", "GEMINI_CLI_USE_COMPUTE_ADC", "GOOGLE_GENAI_USE_VERTEXAI"],
};

const ANTIGRAVITY: Supplier = Supplier {
    program: "antigravity",
    name: "Antigravity CLI",
    stock_template: "swarmhub-antigravity",
    agent: crate::runtimes::ModelAgent::Antigravity,
    template_home: "SWARMHUB_MANAGED_ANTIGRAVITY_HOME",
    credentials_present: agy_signed_in,
    config: "",
    config_name: ".swarmhub-antigravity",
    home_variables: &["SWARMHUB_AGY_ROOT"],
    cleared_variables: &["GEMINI_API_KEY", "GOOGLE_API_KEY", "AGY_LLM_GATEWAY_API_KEY", "GOOGLE_APPLICATION_CREDENTIALS"],
};

const OPENCODE: Supplier = Supplier {
    program: "opencode",
    name: "OpenCode",
    stock_template: "swarmhub-opencode",
    agent: crate::runtimes::ModelAgent::OpenCode,
    template_home: "SWARMHUB_MANAGED_OPENCODE_HOME",
    credentials_present: |dir| present(&dir.join("opencode/auth.json")),
    config: "",
    config_name: ".swarmhub-opencode",
    home_variables: &["XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME"],
    cleared_variables: &["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "GEMINI_API_KEY", "GOOGLE_API_KEY", "OPENCODE_API_KEY",
        "OPENCODE_ZEN_API_KEY", "OPENCODE_GO_API_KEY", "OPENROUTER_API_KEY", "GROQ_API_KEY",
        "DEEPSEEK_API_KEY", "MISTRAL_API_KEY", "XAI_API_KEY", "AZURE_OPENAI_API_KEY",
        "GOOGLE_GENERATIVE_AI_API_KEY", "GITHUB_COPILOT_TOKEN", "CEREBRAS_API_KEY",
        "TOGETHER_API_KEY", "FIREWORKS_API_KEY", "DEEPINFRA_API_KEY", "PERPLEXITY_API_KEY",
        "OPENCODE_CONFIG_CONTENT", "OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR"],
};

/// The variables that would make Claude Code bill per use, or sign in with something else than its own subscription.
pub(crate) fn claude_billing_variables() -> &'static [&'static str] {
    CLAUDE.cleared_variables
}

pub(crate) fn gemini_oauth_present(home: &FilePath) -> bool {
    let dir = home.join(".gemini");
    home.is_absolute()
        && home.symlink_metadata().is_ok_and(|m| m.is_dir())
        && dir.symlink_metadata().is_ok_and(|m| m.is_dir())
        && present(&dir.join("oauth_creds.json"))
}

pub(crate) fn present(path: &FilePath) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

const SUPPLIERS: &[&Supplier] = &[&CODEX, &CLAUDE, &ANTIGRAVITY, &GEMINI, &OPENCODE];

fn supplier(program: &str) -> Option<&'static Supplier> {
    SUPPLIERS
        .iter()
        .copied()
        .find(|item| item.program == program)
}

fn parse_template(template: &str) -> Option<(&'static Supplier, &str)> {
    let (program, id) = template.strip_prefix("swarmhub-")?.rsplit_once('-')?;
    if id.len() != 12
        || !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    // Keep recognizing earlier projections, even though Core rejects the long name.
    Some((supplier(if program == "agy" { "antigravity" } else { program })?, id))
}

pub(crate) fn managed_id(template: &str) -> Option<&str> {
    parse_template(template).map(|(_, id)| id)
}

pub(crate) fn stock_template(template: &str) -> Option<&'static str> {
    parse_template(template).map(|(supplier, _)| supplier.stock_template)
}

pub(crate) fn model_agent(template: &str) -> Option<crate::runtimes::ModelAgent> {
    parse_template(template).map(|(supplier, _)| supplier.agent)
}

pub(crate) fn managed_template_home(agent: crate::runtimes::ModelAgent) -> &'static str {
    match agent {
        crate::runtimes::ModelAgent::Codex => CODEX.template_home,
        crate::runtimes::ModelAgent::Claude => CLAUDE.template_home,
        crate::runtimes::ModelAgent::Antigravity => ANTIGRAVITY.template_home,
        crate::runtimes::ModelAgent::Gemini => GEMINI.template_home,
        crate::runtimes::ModelAgent::OpenCode => OPENCODE.template_home,
    }
}

/// Core versions without a template environment map still execute literal assignment prefixes.
/// Decode the path before the CLI or a Tokio runtime starts, including when Core was invoked directly.
pub(crate) fn apply_template_home(program: &str) -> io::Result<()> {
    use std::os::unix::ffi::OsStringExt;
    let Some(supplier) = supplier(program) else { return Ok(()) };
    let Some(encoded) = std::env::var_os(supplier.template_home) else {
        return Ok(());
    };
    let invalid = || io::Error::other("The managed AI credential directory is unavailable.");
    let dir = URL_SAFE_NO_PAD
        .decode(encoded.as_encoded_bytes())
        .map_err(|_| invalid())?;
    let dir = PathBuf::from(std::ffi::OsString::from_vec(dir));
    if !dir.is_absolute() || !dir.join(supplier.config_name).is_file() {
        return Err(invalid());
    }
    // Called only by the single-threaded CLI entry point before any worker pool starts.
    for (name, value) in supplier.environment(&dir) {
        unsafe { std::env::set_var(name, value) };
    }
    Ok(())
}

const BWRAP: &str = "/usr/bin/bwrap";

fn bind_command(binary: &FilePath, source: &FilePath, target: &FilePath) -> std::process::Command {
    let mut command = std::process::Command::new(binary);
    command.args(["--bind", "/", "/", "--bind"]).arg(source).arg(target).arg("--");
    command
}

// A packaged bwrap may still be unusable under the host's namespace policy.
// Exercise the same bind in a disposable tree and verify the mounted inode.
async fn mount_available(binary: &FilePath) -> io::Result<bool> {
    use std::process::Stdio;
    if !cfg!(target_os = "linux") || !binary.is_file() {
        return Ok(false);
    }
    let source = tempfile::tempdir()?;
    let target = tempfile::tempdir()?;
    let mut child = tokio::process::Command::from(bind_command(binary, source.path(), target.path()))
        .arg("/usr/bin/test").arg(source.path()).arg("-ef").arg(target.path())
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .kill_on_drop(true).spawn()?;
    match tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await {
        Ok(status) => Ok(status?.success()),
        Err(_) => {
            child.kill().await?;
            Ok(false)
        }
    }
}

async fn supports_accounts(program: &str) -> bool {
    match program {
        "antigravity" if cfg!(target_os = "macos") => {
            tokio::task::spawn_blocking(shadow_available).await.is_ok_and(|result| result.is_ok())
        }
        "antigravity" => mount_available(FilePath::new(BWRAP)).await.unwrap_or(false),
        _ => supplier(program).is_some(),
    }
}

const AGY_TOKENS: [&str; 2] = ["antigravity-oauth-token-unified", "antigravity-oauth-token"];

/// Missing entries are normal before login. Reject redirects or unexpected types
/// even if the other token filename is valid. Never open either file.
fn check_agy_storage(home: &FilePath) -> io::Result<bool> {
    let invalid = || io::Error::other("Unsafe managed Antigravity storage");
    let gemini = home.join(".gemini");
    if !home.is_absolute() || !home.symlink_metadata()?.is_dir() || !gemini.symlink_metadata()?.is_dir() {
        return Err(invalid());
    }
    let cli = gemini.join("antigravity-cli");
    match cli.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(invalid()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    let mut found = false;
    for name in AGY_TOKENS {
        match cli.join(name).symlink_metadata() {
            Ok(meta) if meta.is_file() => found |= meta.len() > 0,
            Ok(_) => return Err(invalid()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(found)
}

pub(crate) fn agy_signed_in(home: &FilePath) -> bool {
    check_agy_storage(home).unwrap_or(false)
}

pub(crate) fn agy_real_home() -> io::Result<PathBuf> {
    // Usage helpers can inherit an already switched HOME from the agent.
    std::env::var_os("SWARMHUB_AGY_REAL_HOME")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
        .ok_or_else(|| io::Error::other("Missing HOME"))
}

fn shadow_available() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path().join("account");
    create_credentials(&root, &ANTIGRAVITY)
}

const SHARED_HOME_ENTRIES: &[&str] = &[
    ".ssh", ".gitconfig", ".config", ".local", ".cargo", ".rustup", ".cache", "Library",
];

const AGY_ONBOARDING_SEED: &str = "{\n  \"consumerOnboardingComplete\": true,\n  \"enterpriseOnboardingComplete\": true,\n  \"onboardingComplete\": true\n}\n";

fn ensure_private_agy_dir(dir: &FilePath, strict: bool) -> io::Result<bool> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if strict {
                if !dir.symlink_metadata()?.is_dir() {
                    return Err(io::Error::other("Unsafe managed Antigravity directory"));
                }
                Ok(true)
            } else {
                Ok(fs::metadata(dir).is_ok_and(|meta| meta.is_dir()))
            }
        }
        Err(_) if !strict => Ok(false),
        Err(e) => Err(e),
    }
}

/// Atomically create a private (`0600`) file only when absent; never clobbers an existing file.
fn write_private_if_absent(
    path: &FilePath,
    content: &str,
    reject_non_file: bool,
) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => return Ok(()),
        Ok(_) if reject_non_file => {
            return Err(io::Error::other("Unsafe managed Antigravity file"));
        }
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing parent directory"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    tmp.write_all(content.as_bytes())?;
    tmp.as_file().sync_all()?;
    match fs::hard_link(tmp.path(), path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if reject_non_file && !fs::symlink_metadata(path)?.is_file() {
                return Err(io::Error::other("Unsafe managed Antigravity file"));
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn default_agy_trusted_workspaces(home: &FilePath) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if home.is_absolute() {
        paths.push(home.to_path_buf());
    }
    let agents = std::env::var_os("SWARMHUB_AGENT_CWD")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join("swarmhub-agents"));
    if agents.is_absolute() && !paths.iter().any(|p| p == &agents) {
        paths.push(agents);
    }
    paths
}

/// Seed Antigravity CLI onboarding and settings files when absent so shadow-HOME accounts
/// do not stall on first-run theme/ToS prompts. Never clobbers existing files and omits
/// `useG1Credits` so personal credit settings do not leak across accounts.
pub(crate) fn seed_agy_cli_defaults(
    root: &FilePath,
    trusted: &[&FilePath],
    strict: bool,
) -> io::Result<()> {
    if strict {
        if !root.is_absolute() || !root.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("Unsafe managed Antigravity home"));
        }
    } else if !root.is_absolute() || !fs::metadata(root).is_ok_and(|meta| meta.is_dir()) {
        return Ok(());
    }
    let gemini = root.join(".gemini");
    if !ensure_private_agy_dir(&gemini, strict)? {
        return Ok(());
    }
    let cli = gemini.join("antigravity-cli");
    if !ensure_private_agy_dir(&cli, strict)? {
        return Ok(());
    }
    let cache = cli.join("cache");
    if !ensure_private_agy_dir(&cache, strict)? {
        return Ok(());
    }

    write_private_if_absent(&cache.join("onboarding.json"), AGY_ONBOARDING_SEED, strict)?;

    let mut trusted_workspaces = Vec::new();
    for path in trusted {
        if path.is_absolute()
            && let Some(text) = path.to_str()
            && !text.is_empty()
            && !trusted_workspaces.iter().any(|existing| existing == text)
        {
            trusted_workspaces.push(text.to_owned());
        }
    }
    let mut settings = serde_json::to_string_pretty(&json!({
        "trustedWorkspaces": trusted_workspaces,
    }))
    .map_err(io::Error::other)?;
    settings.push('\n');
    write_private_if_absent(&cli.join("settings.json"), &settings, strict)?;
    Ok(())
}

/// Pin `XDG_STATE_HOME` to the real home's `.local/state` when `isolate_agy` switches `HOME`
/// to a long shadow directory, keeping `herdr-core` (`hc`) and `swarmhub-herdr` Unix domain
/// socket paths within macOS's 103-byte `sockaddr_un.sun_path` limit.
pub(crate) fn agy_shadow_xdg_state_home(
    real_home: &FilePath,
    existing_xdg_state_home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if existing_xdg_state_home.is_some_and(|v| !v.is_empty() && FilePath::new(v).is_absolute()) {
        return None;
    }
    Some(real_home.join(".local/state"))
}

/// Link only known tools and settings. Never replace a file or redirect an existing link.
pub(crate) fn prepare_agy_home(root: &FilePath, home: &FilePath) -> io::Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let invalid = || io::Error::other("Unsafe managed Antigravity home");
    if !root.is_absolute() || !home.is_absolute() || !home.is_dir()
        || !root.symlink_metadata()?.is_dir()
        || !root.join(ANTIGRAVITY.config_name).symlink_metadata()?.is_file()
    {
        return Err(invalid());
    }
    let canonical_root = root.canonicalize()?;
    if canonical_root == home.canonicalize()? {
        return Err(invalid());
    }
    let gemini = root.join(".gemini");
    for dir in [root, &gemini] {
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() || meta.permissions().mode() & 0o777 != 0o700 {
            return Err(invalid());
        }
    }
    check_agy_storage(root)?;
    let host_gemini = home.join(".gemini").canonicalize().ok();
    for name in SHARED_HOME_ENTRIES {
        let source = home.join(name);
        let link = root.join(name);
        match source.canonicalize() {
            Ok(path) => {
                if host_gemini.as_ref().is_some_and(|g| path.starts_with(g))
                    || path.starts_with(&canonical_root)
                {
                    return Err(invalid());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if link.is_symlink() && link.read_link()? != source {
                    return Err(invalid());
                }
                continue;
            }
            Err(e) => return Err(e),
        }
        match symlink(&source, &link) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && link.read_link()? == source => (),
            Err(e) => return Err(e),
        }
    }
    let trusted_owned = default_agy_trusted_workspaces(home);
    let trusted: Vec<&FilePath> = trusted_owned.iter().map(PathBuf::as_path).collect();
    seed_agy_cli_defaults(root, &trusted, true)?;
    Ok(())
}

/// agy ignores ANTIGRAVITY_APP_DATA_DIR for OAuth. Isolate before installing hooks.
pub(crate) fn isolate_agy() -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    let Some(root) = std::env::var_os("SWARMHUB_AGY_ROOT").map(PathBuf::from) else {
        return Ok(());
    };
    if cfg!(target_os = "macos") {
        let home = agy_real_home()?;
        prepare_agy_home(&root, &home)?;
        let xdg_state_home =
            agy_shadow_xdg_state_home(&home, std::env::var_os("XDG_STATE_HOME").as_deref());
        // Single-threaded CLI entry point, before Tokio or any other workers start.
        unsafe {
            std::env::set_var("SWARMHUB_AGY_REAL_HOME", &home);
            std::env::set_var("HOME", &root);
            std::env::set_var("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
            if let Some(state_home) = xdg_state_home {
                std::env::set_var("XDG_STATE_HOME", state_home);
            }
        }
        return Ok(());
    }
    let Some(mut command) = agy_mount(&root)? else { return Ok(()) };
    Err(command.arg(std::env::current_exe()?).args(std::env::args_os().skip(1))
        .env("SWARMHUB_AGY_MOUNTED", "1").exec())
}

pub(crate) fn agy_mount(root: &FilePath) -> io::Result<Option<std::process::Command>> {
    let home = std::env::var_os("HOME").map(PathBuf::from)
        .filter(|p| p.is_absolute()).ok_or_else(|| io::Error::other("Missing HOME"))?;
    agy_mount_in(root, &home)
}

fn agy_mount_in(root: &FilePath, home: &FilePath) -> io::Result<Option<std::process::Command>> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let source = root.join(".gemini");
    let target = home.join(".gemini");
    check_agy_storage(root)?;
    if !root.join(ANTIGRAVITY.config_name).symlink_metadata()?.is_file() {
        return Err(io::Error::other("Invalid managed Antigravity account"));
    }
    let trusted_owned = default_agy_trusted_workspaces(home);
    let trusted: Vec<&FilePath> = trusted_owned.iter().map(PathBuf::as_path).collect();
    seed_agy_cli_defaults(root, &trusted, true)?;
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&target)
        && e.kind() != io::ErrorKind::AlreadyExists { return Err(e); }
    let from = source.metadata()?;
    let to = target.symlink_metadata()?;
    if !to.is_dir() {
        return Err(io::Error::other("Managed Antigravity requires a real ~/.gemini directory"));
    }
    if (from.dev(), from.ino()) == (to.dev(), to.ino()) { return Ok(None); }
    if std::env::var_os("SWARMHUB_AGY_MOUNTED").is_some() {
        return Err(io::Error::other("Antigravity account mount failed"));
    }
    Ok(Some(bind_command(FilePath::new(BWRAP), &source, &target)))
}

pub(crate) fn credential_dir(journal: &FilePath, template: &str) -> Option<PathBuf> {
    Some(
        journal
            .with_file_name("ai-accounts")
            .join(managed_id(template)?),
    )
}

pub(crate) fn environment(
    template: &str,
    dir: &FilePath,
) -> impl Iterator<Item = (&'static str, String)> + use<> {
    parse_template(template)
        .map(|(supplier, _)| supplier.environment(dir))
        .into_iter()
        .flatten()
}

impl Supplier {
    fn template_name(&self, id: &str) -> String {
        // Core accepts at most 32 bytes. Keep all 12 hex digits of the account ID.
        let prefix = if self.program == "antigravity" { "swarmhub-agy" } else { self.stock_template };
        format!("{prefix}-{id}")
    }

    fn environment(&self, dir: &FilePath) -> impl Iterator<Item = (&'static str, String)> + use<> {
        let path = dir.to_string_lossy().into_owned();
        let extra = match self.program {
            "opencode" => Some(("OPENCODE_DB", dir.join("opencode.db").to_string_lossy().into_owned())),
            "antigravity" => Some(("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1".into())),
            "gemini" => Some(("GEMINI_FORCE_FILE_STORAGE", "true".into())),
            _ => None,
        };
        let homes = self.home_variables;
        let cleared = self.cleared_variables;
        homes
            .iter()
            .map(move |&key| (key, path.clone()))
            .chain(extra)
            .chain(cleared.iter().map(|&key| (key, if key == "OPENCODE_CONFIG_CONTENT" {
                "{}".to_owned()
            } else { String::new() })))
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Account {
    pub id: String,
    pub program: String,
    pub label: String,
    pub template_name: String,
    #[serde(skip)]
    pub cred_dir: PathBuf,
    created_ms: i64,
    pub sign_in_status: &'static str,
}

fn inventory_status(program: &str, dir: &FilePath) -> &'static str {
    if !supplier(program).is_some_and(|supplier| (supplier.credentials_present)(dir)) {
        return "signed_out";
    }
    // A nonempty file cannot establish validity without a provider check.
    "unreported"
}

fn accounts(db: &Connection, program: &str) -> rusqlite::Result<Vec<Account>> {
    let mut query = db.prepare("SELECT id,program,label,template_name,cred_dir,created_ms FROM ai_accounts WHERE program=?1 ORDER BY created_ms,id")?;
    query
        .query_map([program], |row| {
            let cred_dir = PathBuf::from(row.get::<_, String>(4)?);
            Ok(Account {
                id: row.get(0)?,
                program: row.get(1)?,
                label: row.get(2)?,
                template_name: row.get(3)?,
                sign_in_status: if program == "opencode" { "unreported" } else { inventory_status(program, &cred_dir) },
                cred_dir,
                created_ms: row.get(5)?,
            })
        })?
        .collect()
}

/// Stable inventory order. Credential presence is the local sign-in signal available
/// without starting a provider session (including OpenCode's isolated data home).
pub(crate) fn fallback_accounts(db: &Connection, agent: crate::runtimes::ModelAgent) -> rusqlite::Result<Vec<String>> {
    let Some(supplier) = supplier(agent.tag()) else { return Ok(Vec::new()) };
    Ok(accounts(db, supplier.program)?.into_iter()
        .filter(|a| a.template_name == supplier.template_name(&a.id)
            && managed_id(&a.template_name).is_some()
            && if supplier.program == "opencode" {
                (supplier.credentials_present)(&a.cred_dir)
            } else {
                a.sign_in_status != "signed_out"
            })
        .map(|a| a.template_name)
        .collect())
}

pub(crate) fn template_registered(db: &Connection, template: &str) -> rusqlite::Result<bool> {
    if managed_id(template).is_none() {
        return Ok(true);
    }
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM ai_accounts WHERE template_name=?1)",
        [template],
        |row| row.get(0),
    )
}

pub(crate) fn codex_accounts(journal: &FilePath) -> rusqlite::Result<Vec<Account>> {
    accounts(&history::connection(journal)?, CODEX.program)
}

pub(crate) fn antigravity_accounts(journal: &FilePath) -> rusqlite::Result<Vec<Account>> {
    accounts(&history::connection(journal)?, ANTIGRAVITY.program)
}

/// All configured managed accounts across providers, in creation order.
/// Returns empty when the `ai_accounts` table is absent (minimal unit test DBs).
pub(crate) fn all_accounts(db: &Connection) -> rusqlite::Result<Vec<Account>> {
    let mut query = match db.prepare(
        "SELECT id,program,label,template_name,cred_dir,created_ms FROM ai_accounts ORDER BY created_ms,id",
    ) {
        Ok(q) => q,
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg))) if msg.contains("no such table") => {
            return Ok(Vec::new());
        }
        Err(err) => return Err(err),
    };
    query
        .query_map([], |row| {
            let program: String = row.get(1)?;
            let cred_dir = PathBuf::from(row.get::<_, String>(4)?);
            let sign_in_status = if program == "opencode" {
                "unreported"
            } else {
                inventory_status(&program, &cred_dir)
            };
            Ok(Account {
                id: row.get(0)?,
                program,
                label: row.get(2)?,
                template_name: row.get(3)?,
                sign_in_status,
                cred_dir,
                created_ms: row.get(5)?,
            })
        })?
        .collect()
}

pub(crate) async fn add_account_support(inventory: &mut Value) {
    if let Some(programs) = inventory["programs"].as_array_mut() {
        for program in programs {
            let id = program["id"].as_str().unwrap_or_default();
            program["supports_multiple_accounts"] = json!(supports_accounts(id).await);
        }
    }
}

pub(crate) fn add_inventory(journal: &FilePath, inventory: &mut Value) -> rusqlite::Result<()> {
    let db = history::connection(journal)?;
    if let Some(programs) = inventory["programs"].as_array_mut() {
        for program in programs {
            let id = program["id"].as_str().unwrap_or_default();
            let rows = accounts(&db, id)?;
            program["accounts"] = json!(rows);
        }
    }
    Ok(())
}

#[derive(Debug)]
struct Error(StatusCode, String, Vec<String>);

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1, "references": self.2}))).into_response()
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        failed(error)
    }
}
impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        failed(error)
    }
}
impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        failed(error)
    }
}
impl From<Failure> for Error {
    fn from(error: Failure) -> Self {
        let (status, body) = error.http_body();
        Self(
            status,
            body["error"]
                .as_str()
                .unwrap_or("Core could not check this account.")
                .to_owned(),
            vec![],
        )
    }
}

fn failed(error: impl std::fmt::Display) -> Error {
    eprintln!("Managed AI account: {error}");
    Error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The workspace could not save or read AI accounts.".into(),
        vec![],
    )
}

fn input(message: &str) -> Error {
    Error(StatusCode::BAD_REQUEST, message.into(), vec![])
}

#[derive(Deserialize)]
struct Label {
    label: String,
}

impl Label {
    fn checked(self) -> Result<String, Error> {
        let label = self.label.trim();
        if label.is_empty() || label.chars().count() > 64 || label.chars().any(char::is_control) {
            return Err(input("Enter an account label of 1–64 characters."));
        }
        Ok(label.into())
    }
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/ais/{program}/accounts", get(list).post(create))
        .route(
            "/api/ais/{program}/accounts/{id}",
            patch(rename).delete(remove),
        )
}

async fn list(
    State(w): State<Workspace>,
    Path(program): Path<String>,
) -> Result<Json<Value>, Error> {
    let supports = supports_accounts(&program).await;
    let _guard = MUTATION.lock().await;
    let journal = w.history.file();
    let db = history::connection(journal)?;
    sweep_credentials(&db, journal);
    let rows = accounts(&db, &program)?;
    Ok(Json(
        json!({"supports_multiple_accounts": supports, "accounts": rows}),
    ))
}

struct Projection {
    template: PathBuf,
    catalog: PathBuf,
    old_template: Option<String>,
    old_catalog: Option<String>,
    restore: bool,
}

impl Projection {
    fn new(templates: &FilePath, journal: &FilePath, name: &str) -> io::Result<Self> {
        let template = templates.join(format!("{name}.md"));
        let catalog = journal.with_file_name("runtime-catalog.json");
        let read = |file: &FilePath| match fs::read_to_string(file) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
        Ok(Self {
            old_template: read(&template)?,
            old_catalog: read(&catalog)?,
            template,
            catalog,
            restore: false,
        })
    }

    fn write(
        &mut self,
        exe: &FilePath,
        supplier: &Supplier,
        account: &Account,
    ) -> Result<(), Error> {
        service::private_folder(self.template.parent().unwrap())?;
        let display = format!("{} ({})", supplier.name, account.label);
        let mut text = service::managed_template_text(supplier.program, exe)
            .ok_or_else(|| input("This supplier has no Core template."))?;
        let marker = URL_SAFE_NO_PAD.encode(account.cred_dir.as_os_str().as_encoded_bytes());
        text = text.replacen(
            "command: ",
            &format!(
                "command: {}={marker} SWARMHUB_AI_ACCOUNT_TEMPLATE={} ",
                supplier.template_home, account.template_name,
            ),
            1,
        );
        text.truncate(text.len() - 4);
        text.push_str(&format!(
            "label: {}\nenv:\n",
            serde_json::to_string(&display)?
        ));
        for (key, value) in supplier.environment(&account.cred_dir) {
            text.push_str(&format!("  {key}: {}\n", serde_json::to_string(&value)?));
        }
        text.push_str("---\n");
        self.update_catalog(account, Some((supplier, display)))?;
        service::write_private(&self.template, &text, 0o600)?;
        Ok(())
    }

    fn update_catalog(
        &mut self,
        account: &Account,
        display: Option<(&Supplier, String)>,
    ) -> Result<(), Error> {
        self.restore = true;
        if self.old_catalog.is_none() {
            service::install_catalog(&self.catalog, &[])?;
        }
        let mut catalog: Value = serde_json::from_str(&fs::read_to_string(&self.catalog)?)?;
        let entries = catalog
            .as_object_mut()
            .ok_or_else(|| input("The runtime catalog must contain an object."))?;
        if let Some((supplier, display)) = display {
            let starter: Value = serde_json::from_str(service::STARTER_CATALOG)?;
            let entry = entries.entry(account.template_name.clone())
                .or_insert_with(|| starter[supplier.stock_template].clone());
            let entry = entry.as_object_mut().ok_or_else(|| {
                input("The account's runtime catalog entry must contain an object.")
            })?;
            entry.insert("display_name".into(), json!(display));
            entry.insert("managed_account_id".into(), json!(account.id));
        } else {
            entries.remove(&account.template_name);
        }
        service::write_private(
            &self.catalog,
            &serde_json::to_string_pretty(&catalog)?,
            0o600,
        )?;
        Ok(())
    }
}

fn remove_file(path: &FilePath) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl Drop for Projection {
    fn drop(&mut self) {
        if !self.restore {
            return;
        }
        for (file, old) in [
            (&self.template, &self.old_template),
            (&self.catalog, &self.old_catalog),
        ] {
            let result = match old {
                Some(text) => service::write_private(file, text, 0o600),
                None => remove_file(file),
            };
            if let Err(error) = result {
                eprintln!("Restoring {}: {error}", file.display());
            }
        }
    }
}

fn places() -> Result<service::Places, Error> {
    service::Places::from_env().map_err(|error| failed(error.message))
}

async fn visible(w: &Workspace, template: &str) -> Result<(), Error> {
    if w.core
        .templates()
        .await?
        .iter()
        .any(|entry| entry.name == template && entry.error.is_none())
    {
        return Ok(());
    }
    Err(Error(
        StatusCode::BAD_GATEWAY,
        "Herdr Core did not load the account template.".into(),
        vec![],
    ))
}

struct NewCredentials<'a>(Option<&'a FilePath>);

impl Drop for NewCredentials<'_> {
    fn drop(&mut self) {
        if let Some(dir) = self.0
            && let Err(error) = fs::remove_dir_all(dir)
        {
            eprintln!("Removing uncommitted AI credentials: {error}");
        }
    }
}

fn create_credentials(dir: &FilePath, supplier: &Supplier) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    service::private_folder(dir.parent().unwrap())?;
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    if let Err(error) =
        service::write_private(&dir.join(supplier.config_name), supplier.config, 0o600)
    {
        let _ = fs::remove_dir_all(dir);
        return Err(error);
    }
    if supplier.program == "antigravity" {
        let setup = service::private_folder(&dir.join(".gemini")).and_then(|_| {
            if cfg!(target_os = "macos") {
                prepare_agy_home(dir, &agy_real_home()?)?;
            } else {
                let trusted_owned = agy_real_home()
                    .map(|home| default_agy_trusted_workspaces(&home))
                    .unwrap_or_default();
                let trusted: Vec<&FilePath> = trusted_owned.iter().map(PathBuf::as_path).collect();
                seed_agy_cli_defaults(dir, &trusted, true)?;
            }
            Ok(())
        });
        if let Err(error) = setup {
            let _ = fs::remove_dir_all(dir);
            return Err(error);
        }
    }
    Ok(())
}

async fn create(
    State(w): State<Workspace>,
    Path(program): Path<String>,
    Json(label): Json<Label>,
) -> Result<(StatusCode, Json<Account>), Error> {
    let supplier =
        supplier(&program).ok_or_else(|| input("This AI does not support additional accounts."))?;
    if !supports_accounts(&program).await {
        return Err(input(if cfg!(target_os = "macos") {
            "Cannot prepare a private Antigravity home."
        } else {
            "Managed Antigravity accounts require working bubblewrap mounts on Linux."
        }));
    }
    let label = label.checked()?;
    let _guard = MUTATION.lock().await;
    let places = places()?;
    let journal = w.history.file();
    sweep_credentials(&history::connection(journal)?, journal);
    let id = service::random_hex(6).map_err(|error| failed(error.message))?;
    let account = Account {
        template_name: supplier.template_name(&id),
        cred_dir: journal.with_file_name("ai-accounts").join(&id),
        program,
        id,
        label,
        created_ms: history::now(),
        sign_in_status: "signed_out",
    };
    let mut projection = Projection::new(&places.templates, journal, &account.template_name)?;
    if projection.old_template.is_some() {
        return Err(Error(
            StatusCode::CONFLICT,
            "That template already exists. Retry adding the account.".into(),
            vec![],
        ));
    }
    create_credentials(&account.cred_dir, supplier)?;
    let mut credentials = NewCredentials(Some(&account.cred_dir));
    projection.write(&places.exe, supplier, &account)?;
    visible(&w, &account.template_name).await?;
    insert(&history::connection(journal)?, &account)?;
    credentials.0 = None;
    drop(credentials);
    projection.restore = false;
    Ok((StatusCode::CREATED, Json(account)))
}

fn insert(db: &Connection, account: &Account) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO ai_accounts (id,program,label,template_name,cred_dir,created_ms) VALUES (?1,?2,?3,?4,?5,?6)",
        params![account.id, account.program, account.label, account.template_name, account.cred_dir.to_string_lossy(), account.created_ms],
    )?;
    Ok(())
}

fn find(db: &Connection, program: &str, id: &str) -> Result<Account, Error> {
    accounts(db, program)?
        .into_iter()
        .find(|account| account.id == id)
        .ok_or_else(|| {
            Error(
                StatusCode::NOT_FOUND,
                "This AI account no longer exists.".into(),
                vec![],
            )
        })
}

async fn rename(
    State(w): State<Workspace>,
    Path((program, id)): Path<(String, String)>,
    Json(label): Json<Label>,
) -> Result<Json<Account>, Error> {
    let supplier =
        supplier(&program).ok_or_else(|| input("This AI does not support additional accounts."))?;
    let label = label.checked()?;
    let _guard = MUTATION.lock().await;
    let journal = w.history.file();
    let mut account = find(&history::connection(journal)?, &program, &id)?;
    let places = places()?;
    let mut projection = Projection::new(&places.templates, journal, &account.template_name)?;
    account.label = label;
    projection.write(&places.exe, supplier, &account)?;
    visible(&w, &account.template_name).await?;
    history::connection(journal)?.execute(
        "UPDATE ai_accounts SET label=?1 WHERE id=?2",
        params![account.label, id],
    )?;
    projection.restore = false;
    Ok(Json(account))
}

fn saved_references(
    db: &Connection,
    journal: &FilePath,
    template: &str,
) -> Result<Vec<String>, Error> {
    let bots = crate::bots::all(db)?;
    let mut references: Vec<_> = bots
        .iter()
        .filter(|bot| bot.template == template)
        .map(|bot| format!("Saved bot {}", bot.name))
        .collect();
    let mut defaults = db.prepare("SELECT bots.name FROM bot_agent_settings JOIN bots ON bots.id=bot_agent_settings.bot WHERE helper_template=?1 AND bots.removed_ms IS NULL ORDER BY bots.name")?;
    for name in defaults.query_map([template], |row| row.get::<_, String>(0))? {
        references.push(format!("Helper default for {}", name?));
    }
    for bot in &bots {
        if crate::bots::quota_fallback::active(db, &bot.id)
            .and_then(|fallback| fallback.to)
            .is_some_and(|target| target.template == template)
        {
            references.push(format!("Active fallback for {}", bot.name));
        }
    }
    if crate::bots::Settings::load(db)?
        .fallback_models
        .iter()
        .any(|item| item.template == template)
    {
        references.push("Fleet fallback models".into());
    }
    use crate::helpers::policy::{Policy, Unusable};
    let policy = match Policy::load(journal) {
        Ok(policy) => Some(policy),
        Err(Unusable::Missing) => None,
        Err(Unusable::Invalid) => {
            return Err(Error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The workspace could not read helper-policy.json. Repair it before removing this AI account.".into(),
                vec![],
            ));
        }
    };
    if let Some(policy) = policy {
        for (difficulty, tier) in policy.tiers() {
            if tier.template == template {
                references.push(format!("Helper policy {difficulty:?}"));
            }
        }
        if policy.review_tier().is_some_and(|tier| tier.template == template) {
            references.push("Helper review policy".into());
        }
    }
    references.extend(crate::helpers::accounts_in_use(db, template));
    Ok(references)
}

async fn remove(
    State(w): State<Workspace>,
    Path((program, id)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    let _guard = MUTATION.lock().await;
    let journal = w.history.file();
    let db = history::connection(journal)?;
    sweep_credentials(&db, journal);
    let account = find(&db, &program, &id)?;
    drop(db);
    let references = w.core.account_references(&account.template_name).await?;
    let db = history::connection(journal)?;
    delete_account(&db, journal, &places()?.templates, &account, references)?;
    Ok(Json(json!({"removed": true})))
}

fn delete_account(
    db: &Connection,
    journal: &FilePath,
    templates: &FilePath,
    account: &Account,
    mut references: Vec<String>,
) -> Result<(), Error> {
    references.extend(saved_references(db, journal, &account.template_name)?);
    if !references.is_empty() {
        return Err(Error(
            StatusCode::CONFLICT,
            format!("This account is in use by {}.", references.join(", ")),
            references,
        ));
    }
    let mut projection = Projection::new(templates, journal, &account.template_name)?;
    // Record cleanup intent before changing the projection or committing the row deletion.
    // The sweep checks the row before acting on the intent.
    let pending = account.cred_dir.with_extension("delete-pending");
    service::private_folder(pending.parent().unwrap())?;
    service::write_private(&pending, "", 0o600)?;
    projection.update_catalog(account, None)?;
    remove_file(&projection.template)?;
    db.execute("DELETE FROM ai_accounts WHERE id=?1", [&account.id])?;
    projection.restore = false;
    if let Err(error) = cleanup_credentials(&account.cred_dir) {
        eprintln!("Cleaning up deleted AI credentials: {error}");
    }
    Ok(())
}

fn cleanup_credentials(dir: &FilePath) -> io::Result<()> {
    let tombstone = dir.with_extension("removing");
    match fs::rename(dir, &tombstone) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match fs::remove_dir_all(&tombstone) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    remove_file(&dir.with_extension("delete-pending"))
}

/// Called under MUTATION. A pending marker covers a crash before the rename, while a
/// tombstone covers interrupted cleanup and removals started by older versions.
fn sweep_credentials(db: &Connection, journal: &FilePath) {
    if let Err(error) = recover_credentials(db, journal) {
        eprintln!("Scanning AI credential cleanup markers: {}", error.1);
    }
}

fn recover_credentials(db: &Connection, journal: &FilePath) -> Result<(), Error> {
    let root = journal.with_file_name("ai-accounts");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let path = entry?.path();
        let Some((id, kind)) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.split_once('.'))
        else {
            continue;
        };
        if !matches!(kind, "removing" | "delete-pending")
            || managed_id(&format!("swarmhub-codex-{id}")).is_none()
        {
            continue;
        }
        let registered: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM ai_accounts WHERE id=?1)",
            [id],
            |row| row.get(0),
        )?;
        let dir = root.join(id);
        let result = if !registered {
            cleanup_credentials(&dir)
        } else if kind == "delete-pending" {
            remove_file(&path)
        } else if !dir.exists() {
            fs::rename(&path, &dir)
        } else {
            Ok(())
        };
        if let Err(error) = result {
            eprintln!("Recovering AI credential cleanup: {error}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture(journal: &FilePath) -> Account {
        let template_name = "swarmhub-codex-123456abcdef";
        Account {
            id: managed_id(template_name).unwrap().into(),
            program: "codex".into(),
            label: "Work: team #2".into(),
            template_name: template_name.into(),
            cred_dir: credential_dir(journal, template_name).unwrap(),
            created_ms: 123,
            sign_in_status: "signed_out",
        }
    }

    #[test]
    fn managed_logins_clear_alternate_authentication() {
        for (supplier, keys) in [
            (&GEMINI, &["CLOUD_SHELL", "GEMINI_CLI_USE_COMPUTE_ADC"][..]),
            (&OPENCODE, &["OPENROUTER_API_KEY", "GROQ_API_KEY", "OPENCODE_GO_API_KEY"][..]),
        ] {
            let env: std::collections::HashMap<_, _> = supplier.environment(FilePath::new("/account")).collect();
            for key in keys { assert_eq!(env[key], ""); }
        }
    }

    #[test]
    fn inventory_cannot_confirm_login_from_local_files() {
        let root = tempfile::tempdir().unwrap();
        for (program, file) in [("codex", "auth.json"), ("claude", ".credentials.json")] {
            fs::write(root.path().join(file), "stale").unwrap();
            assert_eq!(inventory_status(program, root.path()), "unreported");
        }
    }

    #[test]
    fn managed_gemini_metadata_cannot_confirm_login() {
        use std::os::unix::fs::symlink;
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("account");
        let dir = root.join(".gemini");
        service::private_folder(&dir).unwrap();
        let creds = dir.join("oauth_creds.json");
        for data in [br#"{"expiry_date":1}"#.as_slice(), &[0xff]] {
            fs::write(&creds, data).unwrap();
            assert_eq!(inventory_status("gemini", &root), "unreported");
        }
        let other = scratch.path().join("other");
        fs::rename(&dir, &other).unwrap();
        symlink(&other, &dir).unwrap();
        assert_eq!(inventory_status("gemini", &root), "signed_out");
    }

    #[test]
    fn both_agy_token_names_are_private_and_redirects_block_both_launch_paths() {
        use std::os::unix::fs::symlink;
        for (name, sibling) in [
            ("antigravity-oauth-token-unified", "antigravity-oauth-token"),
            ("antigravity-oauth-token", "antigravity-oauth-token-unified"),
        ] {
            let scratch = tempfile::tempdir().unwrap();
            let home = scratch.path().join("host");
            let root = scratch.path().join("account");
            let outside = home.join(".gemini/antigravity-cli");
            service::private_folder(&outside).unwrap();
            fs::write(outside.join(name), "stock").unwrap();
            service::private_folder(&root.join(".gemini")).unwrap();
            fs::write(root.join(ANTIGRAVITY.config_name), "").unwrap();
            let cli = root.join(".gemini/antigravity-cli");
            let rejected = || {
                assert!(!agy_signed_in(&root));
                assert!(prepare_agy_home(&root, &home).is_err());
                assert!(agy_mount_in(&root, &home).is_err());
            };
            symlink(&outside, &cli).unwrap();
            rejected();
            fs::remove_file(&cli).unwrap();
            fs::create_dir(&cli).unwrap();
            let token = cli.join(name);
            fs::write(&token, "").unwrap();
            assert!(!agy_signed_in(&root));
            fs::write(&token, "synthetic").unwrap();
            assert_eq!(inventory_status("antigravity", &root), "unreported");
            prepare_agy_home(&root, &home).unwrap();
            assert!(agy_mount_in(&root, &home).unwrap().is_some());
            fs::remove_file(&token).unwrap();
            fs::write(cli.join(sibling), "synthetic").unwrap();
            symlink(outside.join(name), &token).unwrap();
            rejected();
            fs::remove_file(&token).unwrap();
            symlink(outside.join("missing"), &token).unwrap();
            rejected();
        }
    }

    #[test]
    fn shadow_home_shares_only_essentials_and_keeps_tokens_private() {
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().join("real home");
        fs::create_dir(&home).unwrap();
        for name in SHARED_HOME_ENTRIES {
            fs::create_dir(home.join(name)).unwrap();
        }
        fs::write(home.join(".secret"), "private").unwrap();
        let token = ".gemini/antigravity-cli/antigravity-oauth-token";
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        fs::write(home.join(token), "stock").unwrap();
        for name in ["one", "two"] {
            let root = scratch.path().join(name);
            service::private_folder(&root.join(".gemini")).unwrap();
            fs::write(root.join(ANTIGRAVITY.config_name), "").unwrap();
            prepare_agy_home(&root, &home).unwrap();
            prepare_agy_home(&root, &home).unwrap();
            for entry in SHARED_HOME_ENTRIES {
                assert_eq!(root.join(entry).read_link().unwrap(), home.join(entry));
            }
            assert!(!root.join(".secret").exists());
            assert!(!root.join(".gemini").is_symlink());
            assert!(!agy_signed_in(&root));
            assert!(root.join(".gemini/antigravity-cli").is_dir());
            fs::write(root.join(token), name).unwrap();
            assert!(agy_signed_in(&root));
        }
        assert_eq!(fs::read_to_string(home.join(token)).unwrap(), "stock");
        assert_eq!(fs::read_to_string(scratch.path().join("one").join(token)).unwrap(), "one");
    }

    #[test]
    fn shadow_home_rejects_redirects_and_never_overwrites_files() {
        use std::os::unix::fs::symlink;
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().join("host");
        let root = scratch.path().join("account");
        service::private_folder(&home.join(".gemini")).unwrap();
        service::private_folder(&root).unwrap();
        fs::write(root.join(ANTIGRAVITY.config_name), "").unwrap();
        symlink(home.join(".gemini"), root.join(".gemini")).unwrap();
        assert!(prepare_agy_home(&root, &home).is_err());
        fs::remove_file(root.join(".gemini")).unwrap();
        service::private_folder(&root.join(".gemini")).unwrap();
        symlink(home.join(".gemini"), home.join(".ssh")).unwrap();
        assert!(prepare_agy_home(&root, &home).is_err());
        fs::remove_file(home.join(".ssh")).unwrap();
        fs::write(home.join(".gitconfig"), "host").unwrap();
        fs::write(root.join(".gitconfig"), "local").unwrap();
        assert!(prepare_agy_home(&root, &home).is_err());
        assert_eq!(fs::read_to_string(root.join(".gitconfig")).unwrap(), "local");
        fs::remove_file(root.join(".gitconfig")).unwrap();
        symlink(&home, root.join(".gitconfig")).unwrap();
        assert!(prepare_agy_home(&root, &home).is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn mount_probe_times_out_and_reaps_a_stalled_child() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("bwrap");
        fs::write(&binary, "#!/bin/sh\necho $$ > \"$0.pid\"\nexec /bin/sleep 30\n").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let started = std::time::Instant::now();
        assert!(!mount_available(&binary).await.unwrap());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let pid = fs::read_to_string(binary.with_extension("pid")).unwrap();
        assert!(!FilePath::new("/proc").join(pid.trim()).exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn mount_probe_requires_execution_and_successful_bind() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("bwrap");
        fs::write(&binary, "#!/bin/sh\nexit 1\n").unwrap();
        assert!(!mount_available(&binary).await.unwrap_or(false));
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!mount_available(&binary).await.unwrap());
        fs::write(&binary, "#!/bin/sh\nshift 7\nexec \"$@\"\n").unwrap();
        assert!(!mount_available(&binary).await.unwrap(), "executing test without mounting fails");
    }

    #[test]
    fn every_supplier_projects_an_isolated_literal_launch_and_login() {
        use crate::runtimes::{Catalog, ModelTarget, model_discovery::Probe};
        for supplier in SUPPLIERS {
            let (scratch, history) = crate::bots::testing::journal(&[]);
            let journal = history.file();
            let mut account = fixture(journal);
            account.program = supplier.program.into();
            account.template_name = supplier.template_name(&account.id);
            assert!(crate::core::valid_name(&account.template_name));
            assert_eq!(managed_id(&account.template_name), Some(account.id.as_str()));
            create_credentials(&account.cred_dir, supplier).unwrap();
            let mut projection = Projection::new(&scratch.path().join("templates"), journal, &account.template_name).unwrap();
            projection.write(FilePath::new("/usr/bin/swarmhub-herdr"), supplier, &account).unwrap();
            let text = fs::read_to_string(&projection.template).unwrap();
            let template = crate::core::Template {
                name: account.template_name.clone(), description: String::new(), error: None,
                command: text.lines().find_map(|line| line.strip_prefix("command: ")).unwrap().into(),
            };
            let catalog = Catalog::load(journal);
            assert!(!catalog.retired(&template));
            assert!(matches!(catalog.model_target(&template), Some(ModelTarget::Builtin(a)) if a == supplier.agent));
            assert!(crate::ai_sign_in::can_sign_in(&catalog, &template), "{}", supplier.program);
            let probe = Probe::literal(&template, supplier.agent).unwrap();
            assert!(probe.env.contains_key(supplier.template_home));
            let env: std::collections::HashMap<_, _> = environment(&template.name, &account.cred_dir).collect();
            assert!(!env.contains_key("HOME"));
            for key in supplier.home_variables { assert_eq!(env[key], account.cred_dir.to_string_lossy()); }
            for key in supplier.cleared_variables { assert!(env[key].is_empty() || env[key] == "{}"); }
            assert_eq!(stock_template(&template.name), Some(supplier.stock_template));
            assert_eq!(inventory_status(supplier.program, &account.cred_dir), "signed_out");
        }
    }

    #[tokio::test]
    async fn managed_account_storage_and_projection() {
        let (scratch, history) = crate::bots::testing::journal(&[]);
        let journal = history.file();
        let db = history::connection(journal).unwrap();
        let mut account = fixture(journal);
        create_credentials(&account.cred_dir, &CODEX).unwrap();
        let mode = |path: &FilePath| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&account.cred_dir), 0o700);
        let config = account.cred_dir.join("config.toml");
        assert_eq!(mode(&config), 0o600);
        assert_eq!(fs::read_to_string(config).unwrap(), CODEX.config);
        insert(&db, &account).unwrap();
        let templates = scratch.path().join("templates");
        let project = |account: &Account| {
            let mut projection =
                Projection::new(&templates, journal, &account.template_name).unwrap();
            projection
                .write(FilePath::new("/usr/bin/swarmhub-herdr"), &CODEX, account)
                .unwrap();
            projection
        };
        let mut projection = project(&account);
        let template_path = projection.template.clone();
        let text = fs::read_to_string(&template_path).unwrap();
        assert!(text.contains("command: SWARMHUB_MANAGED_CODEX_HOME="));
        assert!(text.contains(" /usr/bin/swarmhub-herdr run-codex --workspace-approvals\n"));
        assert!(text.contains("label: \"Codex (Work: team #2)\""));
        assert!(text.contains("CODEX_SQLITE_HOME:"));
        assert!(!template_path.with_extension("new").exists());
        projection.restore = false;
        drop(projection);

        account.label = "Work 2".into();
        {
            let _rollback = project(&account);
            assert_ne!(fs::read_to_string(&template_path).unwrap(), text);
        }
        assert_eq!(fs::read_to_string(&template_path).unwrap(), text);

        let mut projection = project(&account);
        db.execute(
            "UPDATE ai_accounts SET label=?1 WHERE id=?2",
            params![account.label, account.id],
        )
        .unwrap();
        projection.restore = false;
        let found = find(&db, "codex", &account.id).unwrap();
        assert_eq!(found.label, "Work 2");
        assert_eq!(found.template_name, account.template_name);
        assert_eq!(found.cred_dir, account.cred_dir);
        let mut inventory = json!({"programs":[{"id":"codex"},{"id":"claude"}]});
        add_inventory(journal, &mut inventory).unwrap();
        add_account_support(&mut inventory).await;
        assert_eq!(inventory["programs"][0]["accounts"][0]["label"], "Work 2");
        assert_eq!(
            inventory["programs"][1]["supports_multiple_accounts"],
            true
        );
        assert!(
            inventory["programs"][0]["accounts"][0]
                .get("cred_dir")
                .is_none()
        );
        let catalog = crate::runtimes::Catalog::load(journal);
        let template = crate::core::Template {
            name: account.template_name.clone(),
            description: String::new(),
            error: None,
            command: fs::read_to_string(&template_path)
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("command: "))
                .unwrap()
                .into(),
        };
        assert_eq!(
            serde_json::to_value(catalog.runtime(&template)).unwrap()["display_name"],
            "Codex (Work 2)"
        );
        assert!(crate::ai_sign_in::can_sign_in(&catalog, &template));

        delete_account(&db, journal, &templates, &account, vec![]).unwrap();
        assert!(accounts(&db, "codex").unwrap().is_empty());
        assert!(!template_path.exists());
        assert!(!account.cred_dir.exists());
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(journal.with_file_name("runtime-catalog.json")).unwrap(),
        )
        .unwrap();
        assert!(catalog.get(&account.template_name).is_none());
        assert!(catalog.get("swarmhub-codex").is_some());
    }

    #[test]
    fn invalid_or_unreadable_helper_policy_blocks_account_removal() {
        let (scratch, history) = crate::bots::testing::journal(&[]);
        let journal = history.file();
        let db = history::connection(journal).unwrap();
        let account = fixture(journal);
        create_credentials(&account.cred_dir, &CODEX).unwrap();
        insert(&db, &account).unwrap();
        let templates = scratch.path().join("templates");
        let policy = journal.with_file_name("helper-policy.json");
        fs::write(&policy, "{").unwrap();
        for bad_policy in ["invalid JSON", "directory instead of file"] {
            let error = delete_account(&db, journal, &templates, &account, vec![]).unwrap_err();
            assert_eq!(error.0, StatusCode::INTERNAL_SERVER_ERROR, "{bad_policy}");
            assert!(error.1.contains("helper-policy.json"));
            assert!(template_registered(&db, &account.template_name).unwrap());
            assert!(account.cred_dir.join(CODEX.config_name).is_file());
            if policy.is_file() {
                fs::remove_file(&policy).unwrap();
                fs::create_dir(&policy).unwrap();
            }
        }
        fs::remove_dir(&policy).unwrap();
        delete_account(&db, journal, &templates, &account, vec![]).unwrap();
    }

    #[test]
    fn failed_row_delete_preserves_credentials_and_restores_projection() {
        let (scratch, history) = crate::bots::testing::journal(&[]);
        let journal = history.file();
        let db = history::connection(journal).unwrap();
        let account = fixture(journal);
        insert(&db, &account).unwrap();
        create_credentials(&account.cred_dir, &CODEX).unwrap();
        let templates = scratch.path().join("templates");
        let mut projection = Projection::new(&templates, journal, &account.template_name).unwrap();
        projection
            .write(FilePath::new("/usr/bin/swarmhub-herdr"), &CODEX, &account)
            .unwrap();
        projection.restore = false;
        let old_template = fs::read_to_string(&projection.template).unwrap();
        let old_catalog = fs::read_to_string(&projection.catalog).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_delete BEFORE DELETE ON ai_accounts
            BEGIN SELECT RAISE(ABORT, 'delete failed'); END;",
        )
        .unwrap();

        assert!(delete_account(&db, journal, &templates, &account, vec![]).is_err());
        assert!(template_registered(&db, &account.template_name).unwrap());
        assert_eq!(
            fs::read_to_string(&projection.template).unwrap(),
            old_template
        );
        assert_eq!(
            fs::read_to_string(&projection.catalog).unwrap(),
            old_catalog
        );
        assert!(account.cred_dir.join(CODEX.config_name).is_file());
        assert!(!account.cred_dir.with_extension("removing").exists());

        sweep_credentials(&db, journal);
        assert!(!account.cred_dir.with_extension("delete-pending").exists());
        assert!(account.cred_dir.join(CODEX.config_name).is_file());
        db.execute_batch("DROP TRIGGER reject_delete").unwrap();
        delete_account(&db, journal, &templates, &account, vec![]).unwrap();
    }

    #[test]
    fn sweep_recovers_legacy_rename_and_post_commit_crash() {
        let (_scratch, history) = crate::bots::testing::journal(&[]);
        let journal = history.file();
        let db = history::connection(journal).unwrap();
        let account = fixture(journal);
        let tombstone = account.cred_dir.with_extension("removing");
        let pending = account.cred_dir.with_extension("delete-pending");
        insert(&db, &account).unwrap();
        create_credentials(&account.cred_dir, &CODEX).unwrap();

        fs::rename(&account.cred_dir, &tombstone).unwrap();
        sweep_credentials(&db, journal);
        assert!(account.cred_dir.join(CODEX.config_name).is_file());
        assert!(!tombstone.exists());

        service::write_private(&pending, "", 0o600).unwrap();
        db.execute("DELETE FROM ai_accounts WHERE id=?1", [&account.id])
            .unwrap();
        sweep_credentials(&db, journal);
        assert!(!account.cred_dir.exists());
        assert!(!pending.exists());

        fs::create_dir(&tombstone).unwrap();
        sweep_credentials(&db, journal);
        assert!(!tombstone.exists());
    }

    #[test]
    fn interrupted_credential_cleanup_is_retried_after_successful_delete() {
        let (scratch, history) = crate::bots::testing::journal(&[]);
        let journal = history.file();
        let db = history::connection(journal).unwrap();
        let account = fixture(journal);
        insert(&db, &account).unwrap();
        create_credentials(&account.cred_dir, &CODEX).unwrap();
        let locked = account.cred_dir.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("secret"), "credential").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();

        let result = delete_account(
            &db,
            journal,
            &scratch.path().join("templates"),
            &account,
            vec![],
        );
        let tombstone = account.cred_dir.with_extension("removing");
        let retained = tombstone.exists();
        if retained {
            fs::set_permissions(tombstone.join("locked"), fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        result.unwrap();
        assert!(!template_registered(&db, &account.template_name).unwrap());
        assert!(!account.cred_dir.exists());
        // Root can unlink from the read-only directory, so only check the retained paths
        // when the process lacks permission to remove the credential.
        if unsafe { libc::geteuid() } != 0 {
            assert!(retained);
            assert!(account.cred_dir.with_extension("delete-pending").exists());
        }
        sweep_credentials(&db, journal);
        assert!(!tombstone.exists());
        assert!(!account.cred_dir.with_extension("delete-pending").exists());
    }

    #[test]
    fn direct_template_command_attributes_codex_quota_to_managed_account() {
        use crate::runtimes::{Catalog, ModelAgent, ModelTarget, model_discovery::Probe};

        let (scratch, history) = crate::bots::testing::journal(&[]);
        let journal = history.file();
        let account = fixture(journal);
        let templates = scratch.path().join("templates");
        let mut projection = Projection::new(&templates, journal, &account.template_name).unwrap();
        projection
            .write(FilePath::new("/usr/bin/swarmhub-herdr"), &CODEX, &account)
            .unwrap();
        let text = fs::read_to_string(&projection.template).unwrap();
        let template = crate::core::Template {
            name: account.template_name.clone(),
            description: String::new(),
            error: None,
            command: text
                .lines()
                .find_map(|line| line.strip_prefix("command: "))
                .unwrap()
                .into(),
        };
        assert!(matches!(
            Catalog::load(journal).model_target(&template),
            Some(ModelTarget::Builtin(ModelAgent::Codex))
        ));
        let probe = Probe::literal(&template, ModelAgent::Codex).unwrap();
        assert_eq!(probe.helper, "/usr/bin/swarmhub-herdr");
        let scope = probe.env.get("SWARMHUB_AI_ACCOUNT_TEMPLATE").copied();
        assert_eq!(scope, Some(account.template_name.as_str()));

        let now = history::now();
        let reading = |used| {
            json!({"accountId":"same-provider-id","rateLimits":{"primary":{
                "usedPercent":used,"resetsAt":now / 1000 + 300
            }}})
        };
        crate::ai_quota::save_codex_for_template(journal, "core", &reading(100), scope).unwrap();
        crate::ai_quota::save_codex_for_core(journal, "core", &reading(5)).unwrap();
        let db = history::connection(journal).unwrap();
        assert_eq!(crate::ai_quota::readings(&db, "core").unwrap().len(), 2);
        let exhausted = crate::ai_quota::exhausted(&db, now).unwrap();
        assert_eq!(
            exhausted
                .into_iter()
                .map(|(scope, _)| scope)
                .collect::<Vec<_>>(),
            [account.template_name]
        );
    }

    #[test]
    fn saved_bot_blocks_account_removal() {
        let (_scratch, history) = crate::bots::testing::journal(&[]);
        let journal = history.file();
        let db = history::connection(journal).unwrap();
        let account = fixture(journal);
        insert(&db, &account).unwrap();
        let registration = crate::bots::Registration {
            id: "work".into(),
            name: Some("Work bot".into()),
            template: Some(account.template_name.clone()),
            ..Default::default()
        };
        crate::bots::register(&db, &registration, 123)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved_references(&db, journal, &account.template_name).unwrap(),
            ["Saved bot Work bot"]
        );
    }

    #[test]
    fn credentials_and_binary_resolution_are_scoped() {
        let managed = "swarmhub-codex-123456abcdef";
        assert_eq!(
            service::stock_ai_environment(managed),
            service::stock_ai_environment("swarmhub-codex")
        );
        let env: std::collections::BTreeMap<_, _> =
            environment(managed, FilePath::new("/tmp/work account")).collect();
        assert_eq!(env["CODEX_HOME"], "/tmp/work account");
        assert_eq!(env["CODEX_SQLITE_HOME"], env["CODEX_HOME"]);
        assert!(env["OPENAI_API_KEY"].is_empty());
        assert!(credential_dir(FilePath::new("/tmp/journal"), "swarmhub-codex").is_none());
    }

    #[test]
    fn agy_prepare_and_create_seed_onboarding_and_settings_0600_without_g1_credits() {
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().join("host-home");
        fs::create_dir(&home).unwrap();
        let root = scratch.path().join("shadow-prepare");
        service::private_folder(&root.join(".gemini")).unwrap();
        fs::write(root.join(ANTIGRAVITY.config_name), "").unwrap();

        prepare_agy_home(&root, &home).unwrap();

        let mode = |path: &FilePath| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let cli_dir = root.join(".gemini/antigravity-cli");
        let cache_dir = cli_dir.join("cache");
        let onboarding_path = cache_dir.join("onboarding.json");
        let settings_path = cli_dir.join("settings.json");

        assert_eq!(mode(&cli_dir), 0o700);
        assert_eq!(mode(&cache_dir), 0o700);
        assert_eq!(mode(&onboarding_path), 0o600);
        assert_eq!(mode(&settings_path), 0o600);

        let onboarding: Value =
            serde_json::from_str(&fs::read_to_string(&onboarding_path).unwrap()).unwrap();
        assert_eq!(
            onboarding,
            json!({
                "consumerOnboardingComplete": true,
                "enterpriseOnboardingComplete": true,
                "onboardingComplete": true,
            })
        );

        let settings: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(settings.get("useG1Credits").is_none());
        let trusted = settings["trustedWorkspaces"].as_array().unwrap();
        assert!(trusted.iter().any(|v| v.as_str() == home.to_str()));

        // Also verify create_credentials(&dir, &ANTIGRAVITY) seeds both files with 0600.
        let created = scratch.path().join("shadow-created");
        create_credentials(&created, &ANTIGRAVITY).unwrap();
        let created_onboarding = created.join(".gemini/antigravity-cli/cache/onboarding.json");
        let created_settings = created.join(".gemini/antigravity-cli/settings.json");
        assert_eq!(mode(&created_onboarding), 0o600);
        assert_eq!(mode(&created_settings), 0o600);
        let parsed_created_onboarding: Value =
            serde_json::from_str(&fs::read_to_string(&created_onboarding).unwrap()).unwrap();
        assert_eq!(parsed_created_onboarding["onboardingComplete"], json!(true));
        assert_eq!(
            parsed_created_onboarding["consumerOnboardingComplete"],
            json!(true)
        );
        assert_eq!(
            parsed_created_onboarding["enterpriseOnboardingComplete"],
            json!(true)
        );
        let parsed_created_settings: Value =
            serde_json::from_str(&fs::read_to_string(&created_settings).unwrap()).unwrap();
        assert!(parsed_created_settings.get("useG1Credits").is_none());
        assert!(parsed_created_settings["trustedWorkspaces"].is_array());
    }

    #[test]
    fn agy_seed_defensively_creates_when_absent_and_never_clobbers_existing() {
        use std::os::unix::fs::symlink;

        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().join("host");
        let root = scratch.path().join("account");
        fs::create_dir(&home).unwrap();
        service::private_folder(&root.join(".gemini")).unwrap();
        fs::write(root.join(ANTIGRAVITY.config_name), "").unwrap();

        let onboarding_path = root.join(".gemini/antigravity-cli/cache/onboarding.json");
        let settings_path = root.join(".gemini/antigravity-cli/settings.json");

        // 1. Creates both when absent.
        seed_agy_cli_defaults(&root, &[home.as_path()], false).unwrap();
        assert!(onboarding_path.is_file());
        assert!(settings_path.is_file());

        // 2. Never clobbers existing files (even with custom values or false flags).
        let custom_onboarding = "{\n  \"onboardingComplete\": false,\n  \"custom\": \"keep\"\n}\n";
        let custom_settings = "{\n  \"trustedWorkspaces\": [\"/custom/ws\"],\n  \"useG1Credits\": true\n}\n";
        fs::write(&onboarding_path, custom_onboarding).unwrap();
        fs::write(&settings_path, custom_settings).unwrap();

        seed_agy_cli_defaults(&root, &[home.as_path()], false).unwrap();
        prepare_agy_home(&root, &home).unwrap();

        assert_eq!(fs::read_to_string(&onboarding_path).unwrap(), custom_onboarding);
        assert_eq!(fs::read_to_string(&settings_path).unwrap(), custom_settings);

        // 3. Symlinked target is rejected in strict (managed shadow) mode, left untouched in non-strict mode.
        let outside = scratch.path().join("outside.json");
        fs::write(&outside, "{\"keep\":true}\n").unwrap();
        fs::remove_file(&settings_path).unwrap();
        symlink(&outside, &settings_path).unwrap();
        assert!(seed_agy_cli_defaults(&root, &[home.as_path()], true).is_err());
        assert!(prepare_agy_home(&root, &home).is_err());
        seed_agy_cli_defaults(&root, &[home.as_path()], false).unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "{\"keep\":true}\n");
    }

    #[test]
    fn agy_seed_follows_valid_symlinks_when_non_strict_and_rejects_in_strict_mode() {
        use std::os::unix::fs::symlink;

        let scratch = tempfile::tempdir().unwrap();
        let real_home = scratch.path().join("real-home");
        let symlink_home = scratch.path().join("symlink-home");
        fs::create_dir(&real_home).unwrap();
        symlink(&real_home, &symlink_home).unwrap();

        // Symlinked $HOME: rejected in strict mode, followed in non-strict mode.
        assert!(seed_agy_cli_defaults(&symlink_home, &[real_home.as_path()], true).is_err());
        seed_agy_cli_defaults(&symlink_home, &[real_home.as_path()], false).unwrap();
        assert!(real_home.join(".gemini/antigravity-cli/cache/onboarding.json").is_file());
        assert!(real_home.join(".gemini/antigravity-cli/settings.json").is_file());

        // Symlinked .gemini dir: rejected in strict mode, followed in non-strict mode.
        let root_with_symlink_gemini = scratch.path().join("root-symlink-gemini");
        let real_gemini = scratch.path().join("real-gemini");
        fs::create_dir(&root_with_symlink_gemini).unwrap();
        fs::create_dir(&real_gemini).unwrap();
        symlink(&real_gemini, root_with_symlink_gemini.join(".gemini")).unwrap();

        assert!(
            seed_agy_cli_defaults(&root_with_symlink_gemini, &[real_home.as_path()], true).is_err()
        );
        seed_agy_cli_defaults(&root_with_symlink_gemini, &[real_home.as_path()], false).unwrap();
        assert!(real_gemini.join("antigravity-cli/cache/onboarding.json").is_file());
        assert!(real_gemini.join("antigravity-cli/settings.json").is_file());

        // Dangling symlinks: rejected in strict mode, skipped cleanly in non-strict mode.
        let dangling_root = scratch.path().join("dangling-root");
        symlink(scratch.path().join("missing-target"), &dangling_root).unwrap();
        assert!(seed_agy_cli_defaults(&dangling_root, &[real_home.as_path()], true).is_err());
        seed_agy_cli_defaults(&dangling_root, &[real_home.as_path()], false).unwrap();

        let root_with_dangling_gemini = scratch.path().join("root-dangling-gemini");
        fs::create_dir(&root_with_dangling_gemini).unwrap();
        symlink(
            scratch.path().join("missing-gemini"),
            root_with_dangling_gemini.join(".gemini"),
        )
        .unwrap();
        assert!(
            seed_agy_cli_defaults(&root_with_dangling_gemini, &[real_home.as_path()], true)
                .is_err()
        );
        seed_agy_cli_defaults(&root_with_dangling_gemini, &[real_home.as_path()], false).unwrap();
    }

    #[test]
    fn agy_shadow_home_pins_xdg_state_home_within_unix_socket_limit() {
        const MACOS_SUN_PATH_LIMIT: usize = 103;

        let real_home = FilePath::new("/Users/example-test-user01");
        let shadow_home = real_home
            .join(".local/state/swarmhub-herdr/ai-accounts/123456abcdef");

        // Without XDG_STATE_HOME pinned, herdr-core's socket and holder socket under shadow HOME
        // exceed macOS's 103-byte sockaddr_un.sun_path limit.
        let unpinned_sock = shadow_home.join(".local/state/herdr-core/default/default.sock");
        let unpinned_holder =
            shadow_home.join(".local/state/herdr-core/default/default.holder.12345678.sock");
        assert!(
            unpinned_sock.as_os_str().len() > MACOS_SUN_PATH_LIMIT,
            "expected unpinned shadow core socket ({}) to exceed {} bytes",
            unpinned_sock.as_os_str().len(),
            MACOS_SUN_PATH_LIMIT
        );
        assert!(
            unpinned_holder.as_os_str().len() > MACOS_SUN_PATH_LIMIT,
            "expected unpinned shadow holder socket ({}) to exceed {} bytes",
            unpinned_holder.as_os_str().len(),
            MACOS_SUN_PATH_LIMIT
        );

        // With XDG_STATE_HOME pinned to real_home/.local/state, both stay well within 103 bytes.
        let pinned_state = agy_shadow_xdg_state_home(real_home, None).unwrap();
        assert_eq!(pinned_state, real_home.join(".local/state"));
        let pinned_sock = pinned_state.join("herdr-core/default/default.sock");
        let pinned_holder = pinned_state.join("herdr-core/default/default.holder.12345678.sock");
        assert!(
            pinned_sock.as_os_str().len() <= MACOS_SUN_PATH_LIMIT,
            "pinned core socket {} exceeds {} bytes",
            pinned_sock.display(),
            MACOS_SUN_PATH_LIMIT
        );
        assert!(
            pinned_holder.as_os_str().len() <= MACOS_SUN_PATH_LIMIT,
            "pinned holder socket {} exceeds {} bytes",
            pinned_holder.display(),
            MACOS_SUN_PATH_LIMIT
        );

        // Empty or relative XDG_STATE_HOME is replaced; valid absolute XDG_STATE_HOME is preserved.
        assert_eq!(
            agy_shadow_xdg_state_home(real_home, Some(std::ffi::OsStr::new(""))),
            Some(real_home.join(".local/state"))
        );
        assert_eq!(
            agy_shadow_xdg_state_home(real_home, Some(std::ffi::OsStr::new("relative/state"))),
            Some(real_home.join(".local/state"))
        );
        assert_eq!(
            agy_shadow_xdg_state_home(real_home, Some(std::ffi::OsStr::new("/tmp/custom-state"))),
            None
        );
    }
}
