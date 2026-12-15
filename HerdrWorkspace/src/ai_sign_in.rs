//! Signing an AI program in again from the app, when its sign-in has gone, without anyone opening a shell on the
//! server.
//!
//! The server starts the program's own login in a terminal of its own (`swarmhub-herdr sign-in PROGRAM`), in the
//! environment of the template the bots launch from, so the login lands where the bots read it. The app shows that
//! terminal; the person opens the link it prints on any device and, where the program asks for it, pastes the code
//! back. These terminals are never a bot's agent and never in the roster.
//!
//! - Codex: `codex login --device-auth`. Open the link and type the code shown; nothing comes back to paste.
//! - Claude Code: `claude auth login`. Open the link, approve, paste the code it shows into the terminal.
//! - Antigravity: `agy login --no-browser` exits after sign-in. Older versions use the interactive UI.
//! - Gemini CLI: `gemini` itself, with no browser on the server, which asks how to sign in when it has no way
//!   chosen (a Google account, an API key or Vertex AI) and prints its sign-in link. Once it reaches its own input
//!   box the sign-in is done, and the server ends that terminal.
use crate::{
    ApiError, Workspace,
    core::valid_name,
    runtimes::{Catalog, ModelAgent, ModelTarget, model_discovery::Probe},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::os::unix::process::CommandExt;

/// The `sign-in` word for a program this server can sign in.
fn program(agent: ModelAgent, template: &str) -> Option<&'static str> {
    match agent {
        ModelAgent::Codex => Some("codex"),
        ModelAgent::Claude => Some("claude"),
        ModelAgent::Antigravity => Some("antigravity"),
        ModelAgent::Gemini if crate::ai_accounts::model_agent(template) == Some(agent) => Some("gemini"),
        ModelAgent::OpenCode if crate::ai_accounts::model_agent(template) == Some(agent) => Some("opencode"),
        ModelAgent::Gemini | ModelAgent::OpenCode => None,
    }
}

/// Whether the server can sign in the program `template` starts: a built-in program with a sign-in of its own,
/// started from a template without a shell. What `POST …/sign-in` needs, for the account status to say so.
pub(crate) fn can_sign_in(catalog: &Catalog, template: &crate::core::Template) -> bool {
    match catalog.model_target(template) {
        Some(ModelTarget::Builtin(agent)) => program(agent, &template.name).is_some() && Probe::literal(template, agent).is_some(),
        _ => false,
    }
}

const PROGRAMS: &str = "sign-in takes one program: codex, claude or antigravity.";

/// `swarmhub-herdr sign-in PROGRAM`: becomes the program's own login, in this terminal.
#[tokio::main(flavor = "current_thread")]
pub(crate) async fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let program = std::env::args().nth(2).unwrap_or_default();
    if std::env::args_os().nth(3).is_some() {
        return Err(PROGRAMS.into());
    }
    let mut command = match program.as_str() {
        "codex" => {
            let mut command = crate::codex_agent::executable();
            command.args(["login", "--device-auth"]);
            command
        }
        "claude" => {
            let mut command = crate::service::agent_command("claude", "SWARMHUB_CLAUDE_BIN");
            command.args(["auth", "login"]);
            command
        }
        "antigravity" => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let mut command = crate::antigravity_agent::agy_command(home.as_deref());
            if crate::antigravity_agent::supports_login_flag(home.as_deref(), "--no-browser").await == Some(true) {
                command.args(["login", "--no-browser"]);
            }
            command
        }
        "gemini" if std::env::var_os("GEMINI_CLI_HOME").is_some() =>
            crate::service::agent_command("gemini", "SWARMHUB_GEMINI_BIN"),
        "opencode" => {
            let mut command = crate::service::agent_command("opencode", "SWARMHUB_OPENCODE_BIN");
            command.args(["auth", "login"]);
            command
        }
        "gemini" => return Err(crate::runtimes::GEMINI_RETIRED.into()),
        _ => return Err(PROGRAMS.into()),
    };
    Err(command.exec().into())
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/runtime-account/sign-in", post(start_default))
        .route("/api/runtime-account/{template}/sign-in", post(start_selected))
        .route("/api/runtime-account/sign-in/{id}/{created}", get(status))
}

#[derive(Serialize)]
struct Started {
    agent: Value,
    program: &'static str,
}

#[derive(Serialize, Default, Debug, PartialEq)]
struct Status {
    live: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
}

async fn start_default(State(w): State<Workspace>) -> Result<Json<Started>, ApiError> {
    start(w, String::new()).await
}

async fn start_selected(State(w): State<Workspace>, Path(name): Path<String>) -> Result<Json<Started>, ApiError> {
    if !valid_name(&name) {
        return Err(ApiError::Core(crate::core::Failure::Input("Choose an AI this server has.")));
    }
    start(w, name).await
}

async fn start(w: Workspace, name: String) -> Result<Json<Started>, ApiError> {
    let _account_guard = crate::ai_accounts::MUTATION.lock().await;
    let catalog = Catalog::load(w.history.file());
    let templates = w.core.templates().await?;
    let Some(template) = crate::bots::desk::configured_template(&name, &templates, &catalog) else {
        return Err(ApiError::Core(crate::core::Failure::Input("Choose an AI this server has.")));
    };
    let Some((program, agent)) = (match catalog.model_target(template) {
        Some(ModelTarget::Builtin(agent)) => program(agent, &template.name).map(|program| (program, agent)),
        _ => None,
    }) else {
        return Err(ApiError::Core(crate::core::Failure::Input("This AI signs in through its own settings.")));
    };
    let Some(probe) = Probe::literal(template, agent) else {
        return Err(ApiError::Core(crate::core::Failure::Input("This AI's template runs through a shell. Sign it in on the server.")));
    };
    let terminal = w.core.start_sign_in(program, &template.name, &line(probe.helper, &probe.env, program), w.history.file()).await?;
    crate::runtime_account::forget();
    Ok(Json(Started {
        agent: json!({"address":terminal.address,"created_ms":terminal.created_ms}),
        program: agent.name(),
    }))
}

async fn status(State(w): State<Workspace>, Path((id, created)): Path<(String, u64)>) -> Result<Json<Status>, ApiError> {
    let terminal = w.core.sign_in_terminal(&id, created).await?;
    if terminal.require_live().is_err() {
        // The login has ended: the next account check asks the program again.
        crate::runtime_account::forget();
        return Ok(Json(Status::default()));
    }
    let screen = w.core.sign_in_screen(&terminal).await?;
    if terminal.signs_in() == Some("gemini") && gemini_done(&screen) {
        // Gemini CLI stays open at its input box once it has a sign-in: that is the end of this sign-in.
        let _ = w.core.end(&terminal).await;
        crate::runtime_account::forget();
        return Ok(Json(Status::default()));
    }
    Ok(Json(read(&screen, terminal.signs_in() == Some("codex"))))
}

/// Gemini CLI waits at its input box, with no sign-in question or sign-in error on its screen.
fn gemini_done(screen: &str) -> bool {
    let lower = screen.to_ascii_lowercase();
    lower.contains("type your message") && crate::gemini_agent::sign_in::screen_auth_expired(screen).is_none()
}

fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// The shell line that runs the template's own helper with the template's own settings, as `sign-in PROGRAM`.
fn line<'a>(helper: &str, env: &std::collections::BTreeMap<&'a str, &'a str>, program: &str) -> String {
    let mut words: Vec<String> = env.iter().map(|(key, value)| format!("{key}={}", quoted(value))).collect();
    if !words.is_empty() {
        words.insert(0, "env".into());
    }
    words.extend([quoted(helper), "sign-in".into(), program.into()]);
    words.join(" ")
}

/// The sign-in link on the screen, joined again where the terminal wrapped it at its right edge, and for a
/// device sign-in the one-time code.
fn read(screen: &str, device_code: bool) -> Status {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let width = lines.iter().map(|line| line.chars().count()).max().unwrap_or(0);
    let token = |text: &str| -> String { text.chars().take_while(|c| !c.is_whitespace()).collect() };
    let mut url = None;
    if let Some((at, start)) = lines.iter().enumerate().find_map(|(at, line)| line.find("https://").map(|start| (at, start))) {
        let first = &lines[at][start..];
        let mut link = token(first);
        // A link that reaches the right edge goes on at the start of the next line.
        let mut at_edge = link.len() == first.len() && lines[at].chars().count() >= width;
        for next in &lines[at + 1..] {
            let part = token(next);
            if !at_edge || part.is_empty() {
                break;
            }
            at_edge = part.len() == next.len() && next.chars().count() >= width;
            link.push_str(&part);
        }
        url = Some(link.trim_end_matches(['.', ',', ')', '"', '\'']).to_owned());
    }
    let code = device_code
        .then(|| {
            screen.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ':' | '`')).find(|word| {
                let parts: Vec<&str> = word.split('-').collect();
                parts.len() == 2
                    && parts.iter().all(|part| (4..=6).contains(&part.len()) && part.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
                    && word.chars().any(|c| c.is_ascii_alphabetic())
            })
        })
        .flatten()
        .map(str::to_owned);
    Status { live: true, url, code }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_in_runs_the_templates_own_helper_with_its_settings() {
        let env = std::collections::BTreeMap::from([("CODEX_HOME", "/srv/it's")]);
        assert_eq!(
            line("/root/.local/bin/swarmhub-herdr", &env, "codex"),
            r"env CODEX_HOME='/srv/it'\''s' '/root/.local/bin/swarmhub-herdr' sign-in codex"
        );
        assert_eq!(line("/bin/h", &Default::default(), "claude"), "'/bin/h' sign-in claude");
    }

    #[test]
    fn the_link_and_code_are_read_from_the_screen_and_a_wrapped_link_is_joined() {
        let codex = "Welcome to Codex\n\nFollow these steps to sign in with ChatGPT using device code authorization:\n\n1. Open this link in your browser and sign in to your account\n   https://auth.openai.com/codex/device\n\n2. Enter this one-time code (expires in 15 minutes)\n   K7QX-4NP2R\n";
        assert_eq!(read(codex, true), Status {
            live: true, url: Some("https://auth.openai.com/codex/device".into()), code: Some("K7QX-4NP2R".into())
        });
        let link = "https://claude.ai/oauth/authorize?response_type=code&x=1";
        let screen = format!("Use the url below to sign in\n{}\n{}\nPaste code here if prompted >", &link[..40], &link[40..]);
        assert_eq!(read(&screen, false).url.as_deref(), Some(link));
        assert_eq!(read(&screen, true).code, None, "a code is two short upper-case groups");
        let short = format!("Open https://example.com/a.\n{}", "y".repeat(60));
        assert_eq!(read(&short, false).url.as_deref(), Some("https://example.com/a"), "a link inside a sentence is not joined");
        assert_eq!(read("Signing in…", true), Status { live: true, ..Status::default() });
    }

    #[test]
    fn gemini_is_signed_in_once_it_waits_at_its_input_box() {
        assert!(gemini_done("Tips for getting started\n> Type your message or @path/to/file\n"));
        assert!(!gemini_done("How would you like to authenticate for this project?\n1. Login with Google\n"));
        assert!(!gemini_done("Please visit the following URL to authorize the application:\n\nhttps://accounts.google.com/o/oauth2/v2/auth?x=1\n\nEnter the authorization code:"));
        assert!(!gemini_done("> Type your message\nAPI key not valid. Please pass a valid API key."));
    }

    #[test]
    fn the_account_status_says_which_templates_the_app_can_sign_in() {
        let catalog = Catalog::default();
        let template = |name: &str, command: &str| -> crate::core::Template {
            serde_json::from_value(json!({"name":name,"description":"","error":null,"command":command})).unwrap()
        };
        for (name, wrapper) in [("swarmhub-claude", "run-claude"), ("swarmhub-codex", "run-codex"), ("swarmhub-antigravity", "run-antigravity")] {
            assert!(can_sign_in(&catalog, &template(name, &format!("/usr/bin/swarmhub-herdr {wrapper}"))), "{name}");
        }
        assert!(!can_sign_in(&catalog, &template("swarmhub-gemini", "/usr/bin/swarmhub-herdr run-gemini")), "Gemini CLI is retired");
        assert!(!can_sign_in(&catalog, &template("swarmhub-opencode", "/usr/bin/swarmhub-herdr run-opencode")), "OpenCode signs in through its own provider settings");
        assert!(!can_sign_in(&catalog, &template("mine", "~/bin/swarmhub-herdr run-claude")), "a template that needs a shell is not run without one");
        assert!(!can_sign_in(&catalog, &template("fixture", "/usr/bin/python3 fixture.py")));
    }

    #[test]
    fn every_program_but_opencode_and_the_retired_gemini_cli_has_a_sign_in() {
        assert_eq!(program(ModelAgent::Gemini, ""), None);
        assert_eq!(program(ModelAgent::OpenCode, ""), None);
        assert!(!PROGRAMS.contains("gemini"));
        for agent in [ModelAgent::Codex, ModelAgent::Claude, ModelAgent::Antigravity] {
            assert!(PROGRAMS.contains(program(agent, "").unwrap()));
        }
    }
}
