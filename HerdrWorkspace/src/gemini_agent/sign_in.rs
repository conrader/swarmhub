//! Whether a way to sign in to Gemini CLI has been chosen on this computer.
//!
//! Gemini CLI runs its SessionStart hook while its sign-in question is still on screen. The hook must not call
//! that ready, so it looks, reading only, at where Gemini CLI keeps the choice: `security.auth.selectedType` in
//! its settings. This says a way was chosen, not that signing in works; a sign-in that has run out still needs
//! the person at the terminal.

use std::{
    env,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_SETTINGS: u64 = 1024 * 1024;

/// SessionStart prompt heuristic only. Even a configured CLI has unverified account status.
pub(crate) fn ready() -> bool {
    configured_with(oauth_ready)
}

/// Account reporting only checks for configuration, without opening OAuth credentials.
pub(crate) fn chosen() -> bool {
    configured_with(crate::ai_accounts::gemini_oauth_present)
}

fn configured_with(oauth: fn(&Path) -> bool) -> bool {
    decide(
        &|name| env::var(name).ok().filter(|value| !value.is_empty()),
        &settings_files(),
        oauth,
    )
}

fn decide(env: &dyn Fn(&str) -> Option<String>, files: &[PathBuf], oauth: fn(&Path) -> bool) -> bool {
    let set = |name: &str| env(name).is_some();
    // On these machines Gemini CLI chooses for itself.
    if ["CLOUD_SHELL", "GEMINI_CLI_USE_COMPUTE_ADC"]
        .iter()
        .any(|name| env(name).as_deref() == Some("true"))
    {
        return true;
    }
    match files.iter().find_map(|file| selected(file)).as_deref() {
        None => false,
        // Vertex AI is refused again at every start without these, and the question comes back.
        Some("vertex-ai") => {
            set("GOOGLE_API_KEY") || (set("GOOGLE_CLOUD_PROJECT") && set("GOOGLE_CLOUD_LOCATION"))
        }
        Some("oauth-personal") => gemini_home(env)
            .is_some_and(|home| oauth(&home)),
        Some(_) => true,
    }
}

fn oauth_ready(home: &Path) -> bool {
    const LIMIT: u64 = 64 * 1024;
    if !crate::ai_accounts::gemini_oauth_present(home) {
        return false;
    }
    let Ok(file) = File::open(home.join(".gemini/oauth_creds.json")) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.take(LIMIT + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > LIMIT {
        return false;
    }
    let Ok(creds) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let token = |name: &str| creds[name].as_str().is_some_and(|s| !s.trim().is_empty());
    token("refresh_token") || (token("access_token")
        && creds["expiry_date"].as_i64().is_some_and(|expiry| expiry > crate::history::now()))
}

fn gemini_home(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    env("GEMINI_CLI_HOME")
        .or_else(|| env("HOME"))
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

/// Detects an expired sign-in or authentication prompt visible on a live Gemini CLI screen.
pub(crate) fn screen_auth_expired(screen: &str) -> Option<&'static str> {
    let compact: String = screen.split_whitespace().collect();
    if compact.contains("PleasevisitthefollowingURLtoauthorizetheapplication:")
        && compact.ends_with("Entertheauthorizationcode:")
    {
        return Some("Gemini CLI is waiting for an OAuth authorization code.");
    }
    let lower = screen.to_ascii_lowercase();
    if lower.contains("invalid_grant")
        || lower.contains("token has been expired or revoked")
        || lower.contains("oauth token has expired")
        || lower.contains("please re-authenticate")
    {
        return Some("Gemini CLI sign-in expired and needs re-authentication.");
    }
    if lower.contains("api_key_invalid")
        || lower.contains("api key not valid")
        || (lower.contains("unauthenticated") && lower.contains("gemini"))
    {
        return Some("Gemini CLI credentials were rejected (unauthenticated).");
    }
    if lower.contains("how would you like to authenticate")
        || lower.contains("select auth method")
    {
        return Some("Gemini CLI is waiting at its sign-in prompt.");
    }
    None
}

/// Detects when a Gemini CLI terminal that never fired `AfterAgent` (for instance after a refused
/// permission or cancelled turn) is actually sitting idle at its input box again.
pub(crate) fn screen_idle_after_cancel(screen: &str) -> bool {
    let tail: Vec<&str> = screen
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rev()
        .take(14)
        .collect();
    if tail.is_empty() {
        return false;
    }
    let joined = tail
        .iter()
        .rev()
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    // Never treat an active turn, spinner, or open confirmation prompt as idle.
    for active in [
        "esc to cancel",
        "allow once",
        "allow for this session",
        "confirm shell command",
        "enter the authorization code",
        "waiting for",
        "thinking...",
        "responding...",
    ] {
        if joined.contains(active) {
            return false;
        }
    }
    let has_idle_box = joined.contains("type your message")
        || joined.contains("@path/to/file");
    let has_cancel_cue = joined.contains("cancelled")
        || joined.contains("canceled")
        || joined.contains("tool execution denied")
        || joined.contains("permission denied")
        || joined.contains("action denied")
        || joined.contains("user declined");
    has_idle_box && has_cancel_cue
}

/// Where Gemini CLI reads settings from, apart from the bot's folder: the person's own, then the computer's.
fn settings_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    let home = env::var_os("GEMINI_CLI_HOME")
        .or_else(|| env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|home| home.is_absolute());
    if let Some(home) = home {
        files.push(home.join(".gemini/settings.json"));
    }
    let system = env::var_os("GEMINI_CLI_SYSTEM_SETTINGS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "/Library/Application Support/GeminiCli/settings.json".into()
            } else {
                "/etc/gemini-cli/settings.json".into()
            }
        });
    let defaults = env::var_os("GEMINI_CLI_SYSTEM_DEFAULTS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| system.with_file_name("system-defaults.json"));
    files.extend([system, defaults]);
    files
}

/// The chosen way to sign in that a settings file names, if it names one. The file is only read.
fn selected(file: &Path) -> Option<String> {
    if !file.symlink_metadata().ok()?.is_file() || file.parent()?.is_symlink() {
        return None;
    }
    let mut text = String::new();
    File::open(file)
        .ok()?
        .take(MAX_SETTINGS)
        .read_to_string(&mut text)
        .ok()?;
    selected_in(&text)
}

fn selected_in(text: &str) -> Option<String> {
    let named = |value: &serde_json::Value| {
        value["security"]["auth"]["selectedType"]
            .as_str()
            .or_else(|| value["selectedAuthType"].as_str())
            .filter(|kind| !kind.is_empty())
            .map(str::to_owned)
    };
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value) => named(&value),
        // Gemini CLI allows comments in its settings. Find the value by its name then.
        Err(_) => ["\"selectedType\"", "\"selectedAuthType\""]
            .iter()
            .find_map(|name| {
                let rest = text.split_once(name)?.1.trim_start().strip_prefix(':')?;
                let value = rest.trim_start().strip_prefix('"')?.split_once('"')?.0;
                (!value.is_empty()).then(|| value.to_owned())
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_settings_file_names_the_chosen_way_to_sign_in() {
        assert_eq!(
            selected_in(r#"{"security":{"auth":{"selectedType":"oauth-personal"}}}"#).as_deref(),
            Some("oauth-personal")
        );
        assert_eq!(
            selected_in(r#"{"selectedAuthType":"gemini-api-key"}"#).as_deref(),
            Some("gemini-api-key")
        );
        assert_eq!(selected_in(r#"{"security":{"auth":{}}}"#), None);
        assert_eq!(selected_in(r#"{"ui":{"theme":"Default"}}"#), None);
        assert_eq!(selected_in(""), None);
        // With a comment in it, as Gemini CLI allows.
        assert_eq!(
            selected_in("{\n  // my settings\n  \"security\": {\"auth\": {\"selectedType\" : \"vertex-ai\"}}\n}")
                .as_deref(),
            Some("vertex-ai")
        );
        assert_eq!(
            selected_in("{ // nothing chosen\n \"selectedType\": null }"),
            None
        );
    }

    #[test]
    fn nothing_chosen_means_the_sign_in_question_is_on_screen() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("settings.json");
        let files = [folder.path().join("missing.json"), file.clone()];
        let none = |_: &str| None;
        assert!(!decide(&none, &files, oauth_ready));
        std::fs::write(&file, r#"{"ui":{}}"#).unwrap();
        assert!(!decide(&none, &files, oauth_ready));
        std::fs::write(
            &file,
            r#"{"security":{"auth":{"selectedType":"oauth-personal"}}}"#,
        )
        .unwrap();
        assert!(!decide(&none, &files, oauth_ready));

        // Vertex AI needs its project and place, or a key, every time.
        std::fs::write(
            &file,
            r#"{"security":{"auth":{"selectedType":"vertex-ai"}}}"#,
        )
        .unwrap();
        assert!(!decide(&none, &files, oauth_ready));
        let project = |name: &str| (name == "GOOGLE_CLOUD_PROJECT").then(|| "example".to_owned());
        assert!(!decide(&project, &files, oauth_ready));
        let both = |name: &str| {
            matches!(name, "GOOGLE_CLOUD_PROJECT" | "GOOGLE_CLOUD_LOCATION")
                .then(|| "example".to_owned())
        };
        assert!(decide(&both, &files, oauth_ready));

        // A machine where Gemini CLI chooses for itself.
        let shell = |name: &str| (name == "CLOUD_SHELL").then(|| "true".to_owned());
        assert!(decide(&shell, &[], oauth_ready));
        assert!(!decide(&none, &[], oauth_ready));
    }

    #[test]
    fn oauth_readiness_is_separate_from_account_reporting() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".gemini");
        std::fs::create_dir(&dir).unwrap();
        let creds = dir.join("oauth_creds.json");
        let files = [dir.join("settings.json")];
        std::fs::write(&files[0], r#"{"selectedAuthType":"oauth-personal"}"#).unwrap();
        let env = |name: &str| (name == "GEMINI_CLI_HOME").then(|| home.path().display().to_string());
        assert!(!decide(&env, &files, oauth_ready));
        std::fs::write(&creds, b"").unwrap();
        assert!(!decide(&env, &files, oauth_ready));
        for data in [
            br#"{"access_token":"x","expiry_date":1}"#.as_slice(),
            br#"{"expiry_date":1,"refresh_token":" "}"#,
            br#"{"refresh_token":"x""#,
            &[0xff],
        ] {
            std::fs::write(&creds, data).unwrap();
            assert!(!decide(&env, &files, oauth_ready));
            assert!(decide(&env, &files, crate::ai_accounts::gemini_oauth_present));
        }
        for data in [
            r#"{"expiry_date":1,"refresh_token":"renew"}"#,
            r#"{"access_token":"x","expiry_date":4102444800000}"#,
        ] {
            std::fs::write(&creds, data).unwrap();
            assert!(decide(&env, &files, oauth_ready));
        }
        std::fs::remove_file(&creds).unwrap();
        std::os::unix::fs::symlink(&files[0], &creds).unwrap();
        assert!(!decide(&env, &files, oauth_ready));
    }

    #[test]
    fn terminal_screens_are_detected() {
        assert!(screen_auth_expired("Error: invalid_grant: Token has been expired or revoked").is_some());
        assert!(screen_auth_expired("Please visit the following URL to authorize the application:\nhttps://x\nEnter the authorization code:").is_some());
        assert!(screen_auth_expired("API key not valid. Please pass a valid API key.").is_some());
        assert!(screen_auth_expired("Normal output without auth errors").is_none());

        assert!(screen_idle_after_cancel(
            "Tool execution denied by user.\n> Type your message or @path/to/file"
        ));
        assert!(!screen_idle_after_cancel(
            "Tool execution denied by user.\nEsc to cancel · Thinking...\n> Type your message"
        ));
        assert!(!screen_idle_after_cancel(
            "Confirm Shell Command\nAllow once / Allow for this session"
        ));
    }
}
