//! Codex's review of the hooks `run-codex` gives it, answered at launch.
//!
//! Codex asks a person to review every hook it has not seen before ("Hooks need review"), in its terminal, where
//! no chat shows the question. It remembers the answer per hook as a digest of the hook's definition, and it
//! reads such answers from the flags a session is started with as well as from its own settings file. So
//! `run-codex` asks Codex itself, once, for the digests of exactly the hooks it is about to pass (`hooks/list` on
//! Codex's app server, which only reads), and passes them along at every start as one more `-c` value. Nothing is
//! written into Codex's settings, no other hook is trusted, and a hook whose command changes has another digest.
//!
//! It does this only where a person agreed to it when the computer was set up (`first_time`). Without that, and
//! whenever Codex does not answer as expected, nothing is passed and Codex asks as it always did.

use super::models::AppServer;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    path::Path,
    process::Command,
};

const CACHE: &str = "codex-hook-trust.json";
const REVIEW_CACHE: &str = "codex-hook-review-trust.json";
const TOOL_REVIEW_CACHE: &str = "codex-hook-tool-review-trust.json";

fn cache_file(hooks: &[String]) -> &'static str {
    if hooks.iter().any(|hook| hook.starts_with("hooks.PermissionRequest=")) {
        REVIEW_CACHE
    } else if hooks
        .iter()
        .any(|hook| hook.starts_with("hooks.PreToolUse=") && hook.contains(" review-codex-tool"))
    {
        TOOL_REVIEW_CACHE
    } else {
        CACHE
    }
}

fn expected_hook_count(hooks: &[String]) -> usize {
    hooks
        .iter()
        .map(|hook| hook.matches("type=\"command\"").count().max(1))
        .sum()
}

#[derive(Deserialize)]
struct Listed {
    data: Vec<Folder>,
}

#[derive(Deserialize)]
struct Folder {
    hooks: Vec<Hook>,
}

#[derive(Deserialize)]
struct Hook {
    key: String,
    source: String,
    command: Option<String>,
    #[serde(rename = "currentHash")]
    hash: String,
}

/// The `-c` value that tells Codex the hooks with these commands are trusted, from what Codex lists for a start
/// with them. `None` unless all `count` of them are listed, as hooks given on the command line.
fn flag_from(listed: &Listed, commands: &[String], count: usize) -> Option<String> {
    let plain = |text: &str| {
        !text.is_empty()
            && !text
                .chars()
                .any(|c| c.is_control() || c == '"' || c == '\\')
    };
    let digest = |text: &str| {
        text.strip_prefix("sha256:")
            .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
    };
    let own: Vec<&Hook> = listed
        .data
        .iter()
        .flat_map(|folder| &folder.hooks)
        .filter(|hook| {
            hook.source == "sessionFlags"
                && hook
                    .command
                    .as_ref()
                    .is_some_and(|command| commands.contains(command))
        })
        .collect();
    let mut entries: Vec<String> = Vec::new();
    for hook in &own {
        if !plain(&hook.key) || !digest(&hook.hash) {
            return None;
        }
        let entry = format!("\"{}\"={{trusted_hash=\"{}\"}}", hook.key, hook.hash);
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    (count > 0 && entries.len() == count).then(|| format!("hooks.state={{{}}}", entries.join(",")))
}

/// Asks Codex what it makes of `hooks` (the `-c` values `run-codex` passes) and returns the flag for them.
/// Read-only for Codex: one `initialize` and one `hooks/list`.
pub(crate) fn ask(mut codex: Command, hooks: &[String], commands: &[String]) -> Option<String> {
    for hook in hooks {
        codex.arg("-c").arg(hook);
    }
    let here = match codex.get_current_dir() {
        Some(dir) => dir.canonicalize().ok()?,
        None => env::current_dir().ok()?,
    };
    let mut server = AppServer::start(codex).ok()?;
    server
        .send(json!({"id":1,"method":"initialize","params":{"clientInfo":{
            "name":"swarmhub-herdr","version":env!("CARGO_PKG_VERSION")
        }}}))
        .ok()?;
    let _: serde::de::IgnoredAny = server.result(1).ok()?;
    server.send(json!({"method":"initialized"})).ok()?;
    server
        .send(json!({"id":2,"method":"hooks/list","params":{"cwds":[here]}}))
        .ok()?;
    let listed: Listed = server.result(2).ok()?;
    flag_from(&listed, commands, expected_hook_count(hooks))
}

/// What the cached flag was made for: these hooks, and this Codex (its program file as it is now).
fn made_for(codex: &Command, hooks: &[String]) -> Option<String> {
    let program = Path::new(codex.get_program());
    let file = program.canonicalize().ok()?;
    let meta = fs::metadata(&file).ok()?;
    let changed = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    let stamp = format!("{}:{changed}", meta.len());
    let mut digest = Sha256::new();
    digest.update(b"swarmhub-codex-hook-trust-v1\0");
    digest.update(file.as_os_str().as_encoded_bytes());
    digest.update(b"\0");
    digest.update(stamp);
    for hook in hooks {
        digest.update(b"\0");
        digest.update(hook);
    }
    Some(format!("{:x}", digest.finalize()))
}

#[derive(Deserialize)]
struct Cached {
    made_for: String,
    flag: String,
}

/// The flag for these hooks when the person agreed to it for this server (`journal`'s folder holds the record),
/// from the last answer Codex gave for the same hooks and the same Codex, or from asking it now.
pub(super) fn flag(
    journal: &Path,
    codex: Command,
    hooks: &[String],
    commands: &[String],
) -> Option<String> {
    let data = journal.parent()?;
    if !crate::first_time::codex_hooks_agreed(data) && !crate::bot_agent_settings::project_auto() {
        return None;
    }
    let managed_home = std::env::var("SWARMHUB_AI_ACCOUNT_TEMPLATE").ok()
        .and_then(|template| crate::ai_accounts::credential_dir(journal, &template));
    let data = managed_home.as_deref().unwrap_or(data);
    if let Some(flag) = cached_flag(data, &codex, hooks) {
        return Some(flag);
    }
    probe_and_cache(data, codex, hooks, commands).map(|(flag, _)| flag)
}

pub(crate) fn cached_flag(data: &Path, codex: &Command, hooks: &[String]) -> Option<String> {
    let made_for = made_for(codex, hooks)?;
    let cached: Cached = serde_json::from_slice(&fs::read(data.join(cache_file(hooks))).ok()?).ok()?;
    (cached.made_for == made_for && cached.flag.starts_with("hooks.state={")).then_some(cached.flag)
}

pub(crate) fn probe_and_cache(
    data: &Path,
    codex: Command,
    hooks: &[String],
    commands: &[String],
) -> Option<(String, bool)> {
    let key = made_for(&codex, hooks);
    let flag = ask(codex, hooks, commands)?;
    let saved = key.is_some_and(|made_for| {
        let path = data.join(cache_file(hooks));
        let result = (|| -> std::io::Result<()> {
            let mut draft = tempfile::NamedTempFile::new_in(data)?;
            serde_json::to_writer(&mut draft, &json!({"made_for": made_for, "flag": flag}))
                .map_err(std::io::Error::other)?;
            draft.as_file().sync_all()?;
            draft.persist(&path).map_err(|error| error.error)?;
            Ok(())
        })();
        result.is_ok()
    });
    Some((flag, saved))
}

/// Forgets the cached answer, so the next start asks Codex again (or passes nothing, once the agreement is gone).
pub(crate) fn forget(data: &Path) {
    let _ = fs::remove_file(data.join(CACHE));
    let _ = fs::remove_file(data.join(REVIEW_CACHE));
    let _ = fs::remove_file(data.join(TOOL_REVIEW_CACHE));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(text: &str) -> Listed {
        serde_json::from_str(text).unwrap()
    }

    const HASH_A: &str = "sha256:48db35e12c3034e0e1a0c43fd36db15307cf4839fcd32a6a78e73218c402fcca";
    const HASH_B: &str = "sha256:b8ae17fb60c89ffd2af2a68d0e47317389bc99a62757f41a74d57e7f7e90adaf";

    #[test]
    fn probe_lists_hooks_in_the_codex_working_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().canonicalize().unwrap();
        let mut codex = Command::new("/bin/sh");
        let reply = json!({"id":2,"result":{"data":[{"hooks":[{
            "key":"k:stop:0:0", "source":"sessionFlags", "command":"c", "currentHash":HASH_A
        }]}]}});
        codex.current_dir(&directory).env("TEST_HOOKS_REPLY", reply.to_string()).arg("-c").arg(
            r#"read -r initialize
printf '%s\n' '{"id":1,"result":{}}'
read -r initialized
read -r request
case "$request" in
    *"\"cwds\":[\"$(pwd -P)\"]"*) ;;
    *) exit 1 ;;
esac
printf '%s\n' "$TEST_HOOKS_REPLY"
"#
        );
        assert!(ask(codex, &["hooks.Stop=[]".into()], &["c".into()]).is_some());
    }

    #[test]
    fn trusts_exactly_the_hooks_it_passes_and_no_other() {
        let answer = format!(
            r#"{{"data":[{{"cwd":"/bots","hooks":[
              {{"key":"/<session-flags>/config.toml:pre_tool_use:0:0","source":"sessionFlags","command":"'/x/swarmhub-herdr' tool-activity","currentHash":"{HASH_A}","trustStatus":"untrusted"}},
              {{"key":"/<session-flags>/config.toml:stop:0:0","source":"sessionFlags","command":"'/x/swarmhub-herdr' capture-codex-reply","currentHash":"{HASH_B}","trustStatus":"modified"}},
              {{"key":"plugin@you:hooks.json:stop:0:0","source":"plugin","command":"python3 other.py","currentHash":"{HASH_A}","trustStatus":"untrusted"}},
              {{"key":"/bots/.codex/hooks.json:stop:0:0","source":"project","command":"'/x/swarmhub-herdr' capture-codex-reply","currentHash":"{HASH_A}","trustStatus":"untrusted"}}
            ],"warnings":[],"errors":[]}}]}}"#
        );
        let commands = [
            "'/x/swarmhub-herdr' capture-codex-reply".to_owned(),
            "'/x/swarmhub-herdr' tool-activity".to_owned(),
        ];
        let flag = flag_from(&listed(&answer), &commands, 2).unwrap();
        assert_eq!(
            flag,
            format!(
                "hooks.state={{\"/<session-flags>/config.toml:pre_tool_use:0:0\"={{trusted_hash=\"{HASH_A}\"}},\"/<session-flags>/config.toml:stop:0:0\"={{trusted_hash=\"{HASH_B}\"}}}}"
            )
        );
        // The value is one TOML table, as Codex reads a `-c` value.
        assert!(!flag.contains("plugin") && !flag.contains("/bots/.codex"));
        // One of the hooks is not listed: nothing is passed, and Codex asks as it always did.
        assert_eq!(flag_from(&listed(&answer), &commands, 3), None);
        assert_eq!(flag_from(&listed(&answer), &[], 0), None);
    }

    #[test]
    fn an_answer_that_is_not_as_expected_gives_no_flag() {
        let odd = |key: &str, hash: &str| {
            listed(&format!(
                r#"{{"data":[{{"hooks":[{{"key":"{key}","source":"sessionFlags","command":"c","currentHash":"{hash}"}}]}}]}}"#
            ))
        };
        let commands = ["c".to_owned()];
        assert!(flag_from(&odd("k:stop:0:0", HASH_A), &commands, 1).is_some());
        assert_eq!(flag_from(&odd("k:stop:0:0", "md5:abc"), &commands, 1), None);
        assert_eq!(
            flag_from(&odd("k\\\"},x={y=\\\"", HASH_A), &commands, 1),
            None
        );
        assert_eq!(flag_from(&odd("", HASH_A), &commands, 1), None);
        assert!(serde_json::from_str::<Listed>(r#"{"hooks":[]}"#).is_err());
    }

    #[test]
    fn nothing_is_passed_without_the_persons_agreement_and_an_answer_is_kept() {
        let scratch = tempfile::tempdir().unwrap();
        let journal = scratch.path().join("workspace.sqlite3");
        let hooks = ["hooks.Stop=[]".to_owned()];
        let commands = ["c".to_owned()];
        // No agreement: Codex is not even asked (the command would fail to start).
        assert_eq!(
            flag(
                &journal,
                Command::new("/nonexistent/codex"),
                &hooks,
                &commands
            ),
            None
        );
        assert!(!scratch.path().join(CACHE).exists());
        crate::first_time::agree_codex_hooks(scratch.path(), true).unwrap();
        // Agreed, but Codex does not answer: nothing is passed and nothing is kept.
        assert_eq!(
            flag(
                &journal,
                Command::new("/nonexistent/codex"),
                &hooks,
                &commands
            ),
            None
        );
        // An answer kept for these hooks and this Codex is used without asking again.
        let binary = scratch.path().join("codex");
        fs::write(&binary, "fixture").unwrap();
        let kept = json!({"made_for": made_for(&Command::new(&binary), &hooks), "flag": "hooks.state={\"k\"={trusted_hash=\"x\"}}"});
        fs::write(scratch.path().join(CACHE), kept.to_string()).unwrap();
        assert_eq!(
            flag(
                &journal,
                Command::new(&binary),
                &hooks,
                &commands
            )
            .as_deref(),
            Some("hooks.state={\"k\"={trusted_hash=\"x\"}}")
        );
        // Other hooks: the kept answer is not theirs.
        assert_eq!(
            flag(
                &journal,
                Command::new(&binary),
                &["other".to_owned()],
                &commands
            ),
            None
        );
        fs::write(&binary, "upgraded fixture").unwrap();
        assert!(cached_flag(scratch.path(), &Command::new(&binary), &hooks).is_none());
        forget(scratch.path());
        assert!(!scratch.path().join(CACHE).exists());
    }

    #[test]
    fn tool_review_hooks_count_dual_pre_tool_use_handlers_and_use_own_cache() {
        let (hooks, commands) = crate::codex_agent::hook_values_for("/x/swarmhub-herdr", true, true);
        assert_eq!(cache_file(&hooks), TOOL_REVIEW_CACHE);
        // Substring outside hooks.PreToolUse= (e.g. a binary path in hooks.Stop=) must not trigger TOOL_REVIEW_CACHE.
        assert_eq!(
            cache_file(&[
                "hooks.Stop=[{hooks=[{type=\"command\",command=\"'/tmp/review-codex-tool/swarmhub-herdr' capture-codex-reply\"}]}]".to_owned(),
                "hooks.PreToolUse=[{hooks=[{type=\"command\",command=\"'/tmp/review-codex-tool/swarmhub-herdr' tool-activity\"}]}]".to_owned(),
            ]),
            CACHE
        );
        assert_eq!(expected_hook_count(&hooks), 4);
        let answer = format!(
            r#"{{"data":[{{"cwd":"/bots","hooks":[
              {{"key":"/<session-flags>/config.toml:pre_tool_use:0:0","source":"sessionFlags","command":"'/x/swarmhub-herdr' tool-activity","currentHash":"{HASH_A}"}},
              {{"key":"/<session-flags>/config.toml:pre_tool_use:0:1","source":"sessionFlags","command":"'/x/swarmhub-herdr' review-codex-tool || exit 2","currentHash":"{HASH_B}"}},
              {{"key":"/<session-flags>/config.toml:post_tool_use:0:0","source":"sessionFlags","command":"'/x/swarmhub-herdr' tool-activity","currentHash":"{HASH_A}"}},
              {{"key":"/<session-flags>/config.toml:stop:0:0","source":"sessionFlags","command":"'/x/swarmhub-herdr' capture-codex-reply","currentHash":"{HASH_B}"}}
            ]}}]}}"#
        );
        let flag = flag_from(&listed(&answer), &commands, expected_hook_count(&hooks)).unwrap();
        assert!(flag.contains("pre_tool_use:0:1"), "{flag}");
        assert!(flag.contains("stop:0:0"), "{flag}");
    }
}
