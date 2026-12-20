use serde::Deserialize;
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    mcp_servers: BTreeMap<String, Server>,
}

#[derive(Deserialize)]
struct Server {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    enabled: Option<bool>,
}

impl Server {
    fn is_browser(&self) -> bool {
        let executable = self
            .command
            .as_deref()
            .and_then(|cmd| Path::new(cmd).file_name());
        matches!(executable.and_then(|s| s.to_str()), Some("npx" | "npm"))
            && self.args.iter().any(|arg| {
                ["@agentdeskai/browser-tools-mcp", "@playwright/mcp"]
                    .iter()
                    .any(|pkg| {
                        arg.strip_prefix(pkg)
                            .is_some_and(|s| s.is_empty() || s.starts_with('@'))
                    })
            })
    }
}

/// Codex 0.179 rejects an enabled=false override for an absent server (no transport).
/// Only pass names from the active account's config. Never log config or parse errors,
/// which can include credentials.
pub(super) fn overrides(home: &Path) -> Vec<String> {
    let Some(config) = fs::read_to_string(home.join("config.toml"))
        .ok()
        .and_then(|text| toml::from_str::<Config>(&text).ok())
    else {
        return Vec::new();
    };
    let mut overrides = Vec::new();
    for (name, server) in config.mcp_servers {
        // Codex splits -c keys on dots even inside quotes. Only use simple server names.
        if name.is_empty()
            || matches!(name.as_str(), "swarmhub" | crate::browser_box::SERVER)
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || server.enabled == Some(false)
            || !server.is_browser()
        {
            continue;
        }
        overrides.push(format!("mcp_servers.{name}.enabled=false"));
    }
    overrides
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_disables_installed_browser_packages_for_this_account() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("config.toml");
        let text = r#"
            [mcp_servers.browser-tools]
            command = "npx"
            args = ["-y", "@agentdeskai/browser-tools-mcp@latest"]
            [mcp_servers.browser-tools.env]
            EXAMPLE = "private value"

            [mcp_servers.playwright]
            command = "/opt/homebrew/bin/npx"
            args = ["@playwright/mcp@latest"]

            [mcp_servers.docs]
            url = "https://example.test/mcp"
            [mcp_servers.similar]
            command = "npx"
            args = ["@playwright/mcp-other"]
        "#;
        fs::write(&file, text).unwrap();
        assert_eq!(
            overrides(home.path()),
            [
                "mcp_servers.browser-tools.enabled=false",
                "mcp_servers.playwright.enabled=false",
            ]
        );
        assert_eq!(fs::read_to_string(file).unwrap(), text);
    }

    #[test]
    fn handles_aliases_without_overriding_reserved_or_ambiguous_names() {
        let home = tempfile::tempdir().unwrap();
        let text = r#"
            [mcp_servers]
            pw_local = { command = "npm", args = ["exec", "@playwright/mcp@1.2.3"] }
            off = { command = "npx", args = ["@playwright/mcp"], enabled = false }
            swarmhub = { command = "npx", args = ["@playwright/mcp"] }
            swarmhub_browser = { command = "npx", args = ["@playwright/mcp"] }
            "unsafe.key" = { command = "npx", args = ["@playwright/mcp"] }
            "bad=value" = { command = "npx", args = ["@playwright/mcp"] }
            playwright = { command = "unrelated" }
        "#;
        fs::write(home.path().join("config.toml"), text).unwrap();
        assert_eq!(
            overrides(home.path()),
            ["mcp_servers.pw_local.enabled=false"]
        );
    }

    #[test]
    fn no_overrides_for_missing_unreadable_or_unrelated_config() {
        let home = tempfile::tempdir().unwrap();
        assert!(overrides(home.path()).is_empty());
        for text in [
            "[mcp_servers.playwright",
            "model = 'example'",
            "# [mcp_servers.playwright]",
        ] {
            fs::write(home.path().join("config.toml"), text).unwrap();
            assert!(overrides(home.path()).is_empty());
        }
    }
}
