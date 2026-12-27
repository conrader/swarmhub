//! Query the CLI in the selected template's launch environment. Only the sign-in state and billing label
//! leave the helper process. No chat, model call or credential refresh is needed.
use crate::{
    ApiError, Workspace,
    core::{Template, valid_name},
    runtimes::{Catalog, ModelAgent, ModelTarget, model_discovery::Probe},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::get,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, sync::OnceCell};

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
enum SignIn {
    SignedIn,
    SignedOut,
    #[default]
    Unreported,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Debug)]
enum Billing {
    #[serde(rename = "Free plan")]
    Free,
    #[serde(rename = "API key")]
    ApiKey,
    #[serde(rename = "Subscription · Go")]
    Go,
    #[serde(rename = "Subscription · Plus")]
    Plus,
    #[serde(rename = "Subscription · Pro")]
    Pro,
    #[serde(rename = "Subscription · Team")]
    Team,
    #[serde(rename = "Subscription · Business")]
    Business,
    #[serde(rename = "Subscription · Enterprise")]
    Enterprise,
    #[serde(rename = "Subscription · Education")]
    Education,
    #[serde(rename = "Subscription · Max")]
    Max,
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Debug)]
pub(crate) struct Account {
    state: SignIn,
    #[serde(skip_serializing_if = "Option::is_none")]
    billing: Option<Billing>,
    /// OpenCode is installed, but no model provider is connected to it: a bot on it could not answer with the
    /// person's own models. Left out when a provider is connected or nothing can tell.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    needs_provider: bool,
}

impl Account {
    pub(crate) fn codex(result: &Value) -> Self {
        match result.get("account") {
            Some(Value::Null) if result["requiresOpenaiAuth"] == true => Self::signed_out(),
            Some(account) => match account["type"].as_str() {
                Some("apiKey") => Self::signed_in(Some(Billing::ApiKey)),
                Some("chatgpt" | "chatgptAuthTokens") => {
                    Self::signed_in(match account["planType"].as_str() {
                        Some("free") => Some(Billing::Free),
                        Some("go") => Some(Billing::Go),
                        Some("plus") => Some(Billing::Plus),
                        Some("pro") => Some(Billing::Pro),
                        Some("team") => Some(Billing::Team),
                        Some("business") => Some(Billing::Business),
                        Some("enterprise") => Some(Billing::Enterprise),
                        Some("edu") => Some(Billing::Education),
                        _ => None,
                    })
                }
                _ => Self::default(),
            },
            None => Self::default(),
        }
    }

    fn claude(result: &Value, success: bool) -> Self {
        match result["loggedIn"].as_bool() {
            Some(false) => Self::signed_out(),
            Some(true) if success => Self::signed_in(match result["authMethod"].as_str() {
                Some("api_key" | "apiKey" | "api-key") => Some(Billing::ApiKey),
                Some("claude.ai" | "oauth_token") => match result["subscriptionType"].as_str() {
                    Some("max") => Some(Billing::Max),
                    Some("pro") => Some(Billing::Pro),
                    Some("team") => Some(Billing::Team),
                    Some("enterprise") => Some(Billing::Enterprise),
                    Some("free") => Some(Billing::Free),
                    _ => None,
                },
                _ => None,
            }),
            _ => Self::default(),
        }
    }

    /// Gemini offers no verification here without a model call or reading secrets.
    pub(crate) fn gemini(configured: bool) -> Self {
        if configured { Self::default() } else { Self::signed_out() }
    }

    /// Newer agy releases use the unified token name. Check only file metadata in
    /// the selected home, including when a legacy file was left empty during migration.
    fn antigravity(home: Option<&std::path::Path>) -> Self {
        let present = home.is_some_and(|home| {
            crate::antigravity_agent::LOGIN_FILES
                .iter()
                .any(|name| home.join(name).metadata().is_ok_and(|m| m.is_file() && m.len() > 0))
        });
        if present { Self::default() } else { Self::signed_out() }
    }

    fn signed_out() -> Self {
        Self {
            state: SignIn::SignedOut,
            ..Self::default()
        }
    }

    fn signed_in(billing: Option<Billing>) -> Self {
        Self {
            state: SignIn::SignedIn,
            billing,
            ..Self::default()
        }
    }
}

/// `swarmhub-herdr codex-account|claude-account|gemini-account|antigravity-account|opencode-account|opencode-readiness`, in the template's environment.
pub(crate) async fn cli(command: &str) -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os().nth(2).is_some() {
        return Err("Account status takes no arguments.".into());
    }
    let account = match command {
        "codex-account" => crate::codex_agent::account().unwrap_or_default(),
        "opencode-account" => tokio::time::timeout(Duration::from_secs(6), opencode_status())
            .await.ok().flatten().unwrap_or_default(),
        "opencode-readiness" => opencode_readiness().await,
        "gemini-account" => Account::gemini(if std::env::var_os("SWARMHUB_MANAGED_GEMINI_HOME").is_some() {
            std::env::var_os("GEMINI_CLI_HOME").map(std::path::PathBuf::from)
                .is_some_and(|home| home.is_absolute() && crate::ai_accounts::gemini_oauth_present(&home))
        } else {
            crate::gemini_agent::sign_in::chosen()
        }),
        "antigravity-account" => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            antigravity_status(home.as_deref()).await
        }
        _ => tokio::time::timeout(Duration::from_secs(6), claude_status())
            .await
            .ok()
            .flatten()
            .unwrap_or_default(),
    };
    println!("{}", serde_json::to_string(&account)?);
    Ok(())
}

// OpenCode v2 owns its credential database. Only the CLI's count leaves this process.
fn opencode_count(line: &str) -> Option<Account> {
    let mut fields = line.split_whitespace().rev();
    if !matches!(fields.next()?, "credential" | "credentials") { return None; }
    match fields.next()?.parse::<usize>().ok()? {
        0 => Some(Account::signed_out()),
        _ => Some(Account::signed_in(None)),
    }
}

async fn opencode_status() -> Option<Account> {
    let output = tokio::process::Command::from(crate::service::agent_command("opencode", "SWARMHUB_OPENCODE_BIN"))
        .args(["auth", "list"]).env("NO_COLOR", "1")
        .stdin(Stdio::null()).kill_on_drop(true).output().await.ok()?;
    if !output.status.success() { return None; }
    let result = [&output.stdout, &output.stderr].into_iter().find_map(|bytes| {
        std::str::from_utf8(bytes).ok()?.lines().find_map(opencode_count)
    });
    result
}

/// Whether `opencode auth list` names anything a model can be reached with: a stored credential, or a provider's
/// key in the environment the bots start in. `None`: it said neither, so nothing can be told.
fn opencode_connected(text: &str) -> Option<bool> {
    let mut connected = None;
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let count = match words.as_slice() {
            [.., count, "credential" | "credentials"] => count,
            [.., count, "environment", "variable" | "variables"] => count,
            _ => continue,
        };
        if let Ok(count) = count.parse::<usize>() {
            connected = Some(connected.unwrap_or(false) || count > 0);
        }
    }
    connected
}

/// Whether `opencode models` lists a model of a provider set up in OpenCode's own configuration (a local model
/// server, say). The models OpenCode brings itself (`opencode/…`) are there without anyone connecting anything.
fn opencode_lists_a_provider(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.contains(char::is_whitespace))
        .filter_map(|line| line.split_once('/'))
        .any(|(provider, model)| !provider.is_empty() && !model.is_empty() && provider != "opencode")
}

/// What an OpenCode command that only reads prints; `None` when it fails or takes longer than `limit`.
async fn opencode_says(arguments: &[&str], limit: Duration) -> Option<String> {
    let run = tokio::process::Command::from(crate::service::agent_command("opencode", "SWARMHUB_OPENCODE_BIN"))
        .args(arguments).env("NO_COLOR", "1")
        .stdin(Stdio::null()).kill_on_drop(true).output();
    let output = tokio::time::timeout(limit, run).await.ok()?.ok()?;
    output.status.success().then(|| {
        format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
    })
}

/// OpenCode as it is on this computer, without an account SwarmHub manages. Its providers are its own, so "signed
/// out" would not be true of it: it is ready, it has no provider, or nothing can tell.
async fn opencode_readiness() -> Account {
    let connected = match opencode_says(&["auth", "list"], Duration::from_secs(6)).await {
        Some(text) => opencode_connected(&text),
        None => None,
    };
    match connected {
        Some(true) => Account::signed_in(None),
        Some(false) => match opencode_says(&["models"], Duration::from_secs(12)).await {
            Some(models) => Account { needs_provider: !opencode_lists_a_provider(&models), ..Account::default() },
            None => Account::default(),
        },
        None => Account::default(),
    }
}

fn antigravity_status_command(home: Option<&std::path::Path>) -> tokio::process::Command {
    let mut command = tokio::process::Command::from(crate::antigravity_agent::agy_command(home));
    command
        .args(["login", "--status"])
        .env("BROWSER", "/usr/bin/true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn antigravity_status(home: Option<&std::path::Path>) -> Account {
    let managed_root = std::env::var_os("SWARMHUB_AGY_ROOT").map(std::path::PathBuf::from);
    antigravity_status_with_root(home, managed_root.as_deref()).await
}

async fn antigravity_status_with_root(
    home: Option<&std::path::Path>,
    managed_root: Option<&std::path::Path>,
) -> Account {
    if let Some(root) = managed_root
        && !crate::ai_accounts::agy_signed_in(root)
    {
        return Account::signed_out();
    }
    match crate::antigravity_agent::supports_login_flag(home, "--status").await {
        None => return Account::default(),
        Some(false) => {
            if let Some(root) = managed_root {
                return if crate::ai_accounts::agy_signed_in(root) {
                    Account::default()
                } else {
                    Account::signed_out()
                };
            }
            return Account::antigravity(home);
        }
        Some(true) => {}
    }
    // The CLI knows which session is active. Discard all account details.
    let mut command = antigravity_status_command(home);
    match tokio::time::timeout(Duration::from_secs(6), command.status()).await {
        Ok(Ok(status)) if status.success() => Account::signed_in(None),
        Ok(Ok(status)) if status.code() == Some(1) => Account::signed_out(),
        _ => Account::default(),
    }
}

async fn claude_status() -> Option<Account> {
    let mut child = tokio::process::Command::from(crate::service::agent_command(
        "claude",
        "SWARMHUB_CLAUDE_BIN",
    ))
    .args(["auth", "status", "--json"])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true)
    .spawn()
    .ok()?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()?
        .take(16385)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() > 16384 {
        return None;
    }
    Some(Account::claude(
        &serde_json::from_slice(&bytes).ok()?,
        child.wait().await.ok()?.success(),
    ))
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/runtime-account", get(default_runtime))
        .route("/api/runtime-account/{template}", get(selected_runtime))
}

/// The account, and whether `POST /api/runtime-account[/{template}]/sign-in` can sign this program in from the app
/// (`sign_in`, left out when it cannot; an app that predates it ignores it).
#[derive(Serialize, PartialEq, Debug)]
pub(crate) struct Reply {
    #[serde(flatten)]
    account: Account,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    sign_in: bool,
}

impl From<Account> for Reply {
    fn from(account: Account) -> Self {
        Self { account, sign_in: false }
    }
}

async fn default_runtime(State(w): State<Workspace>) -> Result<Json<Reply>, ApiError> {
    lookup(w, None).await
}
async fn selected_runtime(
    State(w): State<Workspace>,
    Path(name): Path<String>,
) -> Result<Json<Reply>, ApiError> {
    if !valid_name(&name) {
        return Ok(Json(Account::default().into()));
    }
    lookup(w, Some(name)).await
}

type Cache = HashMap<(String, String, [u8; 32]), (Instant, Arc<OnceCell<Account>>)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

async fn lookup(w: Workspace, name: Option<String>) -> Result<Json<Reply>, ApiError> {
    let catalog = Catalog::load(w.history.file());
    let templates = w.core.templates().await?;
    let template = crate::bots::desk::configured_template(
        name.as_deref().unwrap_or_default(),
        &templates,
        &catalog,
    );
    let Some(template) = template else {
        return Ok(Json(Account::default().into()));
    };
    let sign_in = crate::ai_sign_in::can_sign_in(&catalog, template);
    let reply = |account: Account| Ok(Json(Reply { account, sign_in }));
    let Some(ModelTarget::Builtin(agent)) = catalog.model_target(template) else {
        return reply(Account::default());
    };
    let command = if agent == ModelAgent::OpenCode && sign_in {
        Some("opencode-account")
    } else { account_command(agent) };
    let Some(command) = command else {
        return reply(Account::default());
    };
    let Some(probe) = Probe::literal(template, agent) else {
        return reply(Account::default());
    };
    let hello = w.core.identify().await?;
    if !hello.supports("machine.exec") {
        return reply(Account::default());
    }
    let cell = cell(&hello.core.id, template, agent);
    let account = cell
        .get_or_init(|| async {
            let Some(out) = w
                .core
                .runtime_probe(&template.name, probe.helper, command, &probe.env, w.history.file())
                .await
                .ok()
            else {
                return Account::default();
            };
            if out.code != Some(0) || out.timed_out || out.truncated || out.stdout.len() > 1024 {
                return Account::default();
            }
            STANDARD
                .decode(out.stdout)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default()
        })
        .await;
    reply(account.clone())
}

/// The helper command that reads a program's account, for the programs that can say.
fn account_command(agent: ModelAgent) -> Option<&'static str> {
    match agent {
        ModelAgent::Claude => Some("claude-account"),
        ModelAgent::Codex => Some("codex-account"),
        ModelAgent::Gemini => Some("gemini-account"),
        ModelAgent::Antigravity => Some("antigravity-account"),
        ModelAgent::OpenCode => Some("opencode-readiness"),
    }
}

/// Forgets every account reading, so the next check asks the programs again (after a sign-in).
pub(crate) fn forget() {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

fn cell(core: &str, template: &Template, agent: ModelAgent) -> Arc<OnceCell<Account>> {
    let now = Instant::now();
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|_, (expires, _)| *expires > now);
    let entry = cache
        .entry((core.into(), template.name.clone(), Sha256::digest(&template.command).into()))
        .or_insert_with(|| (now + Duration::from_secs(30), Arc::default()));
    // A login outside the sheet has no completion event. Share in-flight
    // probes, but let the next check see a newly completed agy login, or a provider just connected in OpenCode.
    let outdated = entry.1.get().is_some_and(|account| match agent {
        ModelAgent::Antigravity => account.state != SignIn::SignedIn,
        ModelAgent::OpenCode => account.needs_provider,
        _ => false,
    });
    if outdated {
        *entry = (now + Duration::from_secs(30), Arc::default());
    }
    entry.1.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_reply_says_whether_the_app_can_sign_the_program_in() {
        let reply = Reply { account: Account::signed_out(), sign_in: true };
        assert_eq!(serde_json::to_value(&reply).unwrap(), json!({"state":"signed_out","sign_in":true}));
        // An app that predates `sign_in` reads the same account; a program the server cannot sign in leaves it out.
        let reply = Reply::from(Account::signed_in(Some(Billing::Max)));
        assert_eq!(serde_json::to_value(&reply).unwrap(), json!({"state":"signed_in","billing":"Subscription · Max"}));
    }

    #[test]
    fn gemini_configuration_is_unverified_and_opencode_reports_its_readiness() {
        assert_eq!(Account::gemini(true).state, SignIn::Unreported);
        assert_eq!(Account::gemini(false), Account::signed_out());
        assert_eq!(account_command(ModelAgent::Gemini), Some("gemini-account"));
        assert_eq!(account_command(ModelAgent::OpenCode), Some("opencode-readiness"));
        assert_eq!(account_command(ModelAgent::Antigravity), Some("antigravity-account"));
        assert_eq!(account_command(ModelAgent::Claude), Some("claude-account"));
    }

    #[test]
    fn managed_opencode_recognizes_only_the_cli_count() {
        assert_eq!(opencode_count("└  0 credentials"), Some(Account::signed_out()));
        assert_eq!(opencode_count("└  1 credential"), Some(Account::signed_in(None)));
        assert_eq!(opencode_count("└  2 credentials"), Some(Account::signed_in(None)));
        assert_eq!(opencode_count("unknown credentials"), None);
    }

    #[test]
    fn opencode_is_ready_with_a_credential_an_environment_key_or_a_provider_of_its_own() {
        assert_eq!(opencode_connected("┌  Credentials\n└  1 credentials\n"), Some(true));
        assert_eq!(opencode_connected("└  0 credentials\n┌  Environment\n└  1 environment variable\n"), Some(true));
        assert_eq!(opencode_connected("└  0 credentials\n"), Some(false));
        assert_eq!(opencode_connected("something else\nunknown credentials\n"), None, "unread output is no verdict");

        assert!(opencode_lists_a_provider("opencode/free-model\nollama/qwen3:8b\n"));
        assert!(!opencode_lists_a_provider("opencode/free-model\n"), "OpenCode's own models need nobody to connect anything");
        assert!(!opencode_lists_a_provider("\n"));
        assert!(!opencode_lists_a_provider("see https://opencode.ai/docs for help\n"));
    }

    #[test]
    fn an_opencode_without_a_provider_says_so_and_is_asked_again() {
        let missing = Account { needs_provider: true, ..Account::default() };
        assert_eq!(serde_json::to_value(&missing).unwrap(), json!({"state":"unreported","needs_provider":true}));
        assert_eq!(serde_json::to_value(Account::default()).unwrap(), json!({"state":"unreported"}));
        assert_eq!(serde_json::from_value::<Account>(json!({"state":"signed_in"})).unwrap(), Account::signed_in(None));

        let template = Template {
            name: "swarmhub-opencode".into(),
            command: "helper run-opencode".into(),
            description: String::new(),
            error: None,
        };
        let check = || cell("opencode-readiness-test", &template, ModelAgent::OpenCode);
        check().set(missing).unwrap();
        let again = check();
        assert!(again.get().is_none(), "a provider connected a moment ago is seen at once");
        again.set(Account::signed_in(None)).unwrap();
        assert!(Arc::ptr_eq(&again, &check()));
    }

    #[test]
    fn antigravity_rechecks_negative_results_but_shares_pending_and_positive_probes() {
        let template = Template {
            name: "swarmhub-antigravity".into(),
            command: "helper run-antigravity".into(),
            description: String::new(),
            error: None,
        };
        let check = || cell("agy-login-test", &template, ModelAgent::Antigravity);
        let pending = check();
        assert!(Arc::ptr_eq(&pending, &check()));
        pending.set(Account::default()).unwrap();
        let after_failure = check();
        assert!(after_failure.get().is_none());
        after_failure.set(Account::signed_out()).unwrap();
        let retry = check();
        assert!(retry.get().is_none());
        retry.set(Account::signed_in(None)).unwrap();
        assert!(Arc::ptr_eq(&retry, &check()));
    }

    #[test]
    fn antigravity_legacy_probe_requires_a_non_empty_token_file() {
        assert_eq!(Account::antigravity(None), Account::signed_out());
        for name in ["antigravity-oauth-token-unified", "antigravity-oauth-token"] {
            let home = tempfile::tempdir().unwrap();
            let probe = || Account::antigravity(Some(home.path()));
            assert_eq!(probe(), Account::signed_out());
            let cli = home.path().join(".gemini/antigravity-cli");
            std::fs::create_dir_all(&cli).unwrap();
            let path = cli.join(name);
            std::fs::write(&path, b"").unwrap();
            assert_eq!(probe(), Account::signed_out());
            std::fs::write(&path, b"x").unwrap();
            assert_eq!(probe(), Account::default());
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
            assert_eq!(probe(), Account::signed_out());
        }
    }

    #[test]
    fn antigravity_detects_a_unified_token_alongside_an_empty_legacy_file() {
        let home = tempfile::tempdir().unwrap();
        let cli = home.path().join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&cli).unwrap();
        std::fs::write(cli.join("antigravity-oauth-token"), b"").unwrap();
        let unified = cli.join("antigravity-oauth-token-unified");
        std::fs::write(unified, b"x").unwrap();
        assert_eq!(Account::antigravity(Some(home.path())), Account::default());
    }

    #[test]
    fn antigravity_status_command_disables_browser() {
        let cmd = antigravity_status_command(None);
        let env_of = |key: &str| {
            cmd.as_std()
                .get_envs()
                .find(|(k, _)| *k == std::ffi::OsStr::new(key))
                .and_then(|(_, v)| v)
                .map(|v| v.to_string_lossy().into_owned())
        };
        assert_eq!(env_of("AGY_RAW").as_deref(), Some("1"));
        assert_eq!(env_of("BROWSER").as_deref(), Some("/usr/bin/true"));
    }

    #[tokio::test]
    async fn antigravity_status_fails_closed_for_unsigned_managed_root_without_spawning() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("account");
        let marker = dir.path().join("spawned");
        std::fs::create_dir_all(root.join(".gemini/antigravity-cli")).unwrap();
        let local_bin = root.join(".local/bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        let fake_agy = local_bin.join("agy");
        std::fs::write(
            &fake_agy,
            format!("#!/bin/sh\ntouch \"{}\"\nexit 0\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o700)).unwrap();

        let account = antigravity_status_with_root(Some(&root), Some(&root)).await;
        assert_eq!(account, Account::signed_out());
        assert!(!marker.exists(), "agy must not be spawned when managed root lacks a non-empty token");
    }
}
