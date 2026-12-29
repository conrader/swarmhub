//! Proactive zero-token Codex quota probe.
//!
//! Reads Codex's rate limits via `codex app-server` JSON-RPC metadata (`account/read` +
//! `account/rateLimits/read`) without starting a bot or spending LLM tokens, and stores the
//! snapshot directly under the current `core_id` in `codex_quota`.

use serde_json::{Value, json};
use std::{
    env, io,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const STARTUP_DELAY: Duration = Duration::from_secs(5);
const PROBE_EVERY: Duration = Duration::from_secs(10 * 60);
const PROBE_EVERY_MS: i64 = 10 * 60 * 1_000;
const CLAIM_FILE: &str = "codex-quota-probe.claim";

pub(crate) fn start(workspace: crate::Workspace) {
    tokio::spawn(async move {
        tokio::time::sleep(STARTUP_DELAY).await;
        let mut interval = tokio::time::interval(PROBE_EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            run_once(&workspace).await;
        }
    });
}

async fn run_once(workspace: &crate::Workspace) {
    probe(workspace, codex_auth_file()).await;
}

/// `false` when the Core id to save the readings under is not known.
async fn probe(workspace: &crate::Workspace, auth_file: Option<PathBuf>) -> bool {
    let Ok(core) = workspace.core_id().await else {
        return false;
    };
    let journal = workspace.history.file().to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(auth_file) = auth_file {
            let _ = probe_and_save_for_core(
                &journal, &core, super::executable(), &auth_file, &journal.with_file_name(CLAIM_FILE),
                crate::history::now(), PROBE_EVERY_MS, PROBE_TIMEOUT,
            );
        }
        for account in crate::ai_accounts::codex_accounts(&journal).unwrap_or_default() {
            let auth = account.cred_dir.join("auth.json");
            if !has_codex_auth(&auth) { continue; }
            let claim = account.cred_dir.join(CLAIM_FILE);
            let Some(_claim) = crate::ai_quota::claim_codex_probe(&claim, crate::history::now(), PROBE_EVERY_MS) else {
                continue;
            };
            let mut command = super::executable();
            command.envs(crate::ai_accounts::environment(&account.template_name, &account.cred_dir));
            if let Ok(Some(snapshot)) = probe_with(command, &auth, PROBE_TIMEOUT)
                && let Err(error) = crate::ai_quota::save_codex_for_template(&journal, &core, &snapshot, Some(&account.template_name))
            {
                eprintln!("Managed Codex quota probe failed to save snapshot: {error}");
            }
        }
    }).await;
    true
}

fn codex_auth_file() -> Option<PathBuf> {
    let home = env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|dir| PathBuf::from(dir).join(".codex"))
        })?;
    Some(home.join("auth.json"))
}

pub(crate) fn has_codex_auth(auth_file: &Path) -> bool {
    std::fs::metadata(auth_file).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

fn account_id_from_account_read(account: &Value) -> Option<&str> {
    [
        account["accountId"].as_str(),
        account["account"]["accountId"].as_str(),
        account["account"]["id"].as_str(),
        account["account"]["email"].as_str(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|id| !id.is_empty())
}

fn account_email_from_account_read(account: &Value) -> Option<&str> {
    [
        account["account"]["email"].as_str(),
        account["email"].as_str(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|email| crate::ai_quota::is_safe_email(email))
}

pub(crate) fn probe_with(
    command: Command,
    auth_file: &Path,
    timeout: Duration,
) -> io::Result<Option<Value>> {
    if !has_codex_auth(auth_file) {
        return Ok(None);
    }
    let mut server = super::models::initialized_with_timeout(command, timeout)?;
    server.send(json!({"id": 2, "method": "account/read", "params": {"refreshToken": false}}))?;
    let account: Value = server.result(2)?;
    if account.get("account") == Some(&Value::Null) && account["requiresOpenaiAuth"] == true {
        return Ok(None);
    }
    server.send(json!({
        "id": 3,
        "method": "account/rateLimits/read",
        "params": {"excludeResetCreditDetails": true}
    }))?;
    let mut limits: Value = server.result(3)?;
    if let Some(obj) = limits.as_object_mut() {
        let missing_id = obj
            .get("accountId")
            .and_then(Value::as_str)
            .is_none_or(|id| id.trim().is_empty());
        if missing_id && let Some(id) = account_id_from_account_read(&account) {
            obj.insert("accountId".into(), Value::String(id.to_owned()));
        }
        let missing_email = obj
            .get("accountEmail")
            .and_then(Value::as_str)
            .is_none_or(|e| e.trim().is_empty());
        if missing_email && let Some(email) = account_email_from_account_read(&account) {
            obj.insert("accountEmail".into(), Value::String(email.to_owned()));
        }
    }
    Ok(Some(limits))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn probe_and_save_for_core(
    journal: &Path,
    core: &str,
    command: Command,
    auth_file: &Path,
    claim_file: &Path,
    now_ms: i64,
    every_ms: i64,
    timeout: Duration,
) -> bool {
    if !has_codex_auth(auth_file) {
        return false;
    }
    let Some(_claim) = crate::ai_quota::claim_codex_probe(claim_file, now_ms, every_ms) else {
        return false;
    };
    match probe_with(command, auth_file, timeout) {
        Ok(Some(snapshot)) => match crate::ai_quota::save_codex_for_core(journal, core, &snapshot) {
            Ok(()) => true,
            Err(err) => {
                eprintln!("codex quota probe failed to save snapshot: {err}");
                false
            }
        },
        Ok(None) => false,
        Err(err) => {
            eprintln!("codex quota probe failed: {err}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_probe_does_not_ask_core_while_every_session_runs_in_the_holder() {
        use crate::sessions::bound::testing::core_calls;
        let desk = crate::staging_tests::desk().await;
        crate::sessions::bound::testing::rest(&desk).await;
        core_calls(&desk);
        for _ in 0..3 {
            assert!(probe(&desk.w, None).await);
        }
        assert!(core_calls(&desk).is_empty());
        desk.close().await;
    }

    use std::os::unix::fs::PermissionsExt;

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn probe_reads_account_and_rate_limits_and_saves_for_core() {
        let (dir, history) = crate::bots::testing::journal(&["Agent"]);
        let auth = dir.path().join("auth.json");
        std::fs::write(&auth, r#"{"tokens":{}}"#).unwrap();
        let claim = dir.path().join("codex-quota-probe.claim");

        let fake = write_script(
            dir.path(),
            "fake-codex",
            r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"serverInfo":{"name":"fake"}}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt","id":"acct-from-read","email":"pro@example.com","planType":"pro"},"requiresOpenaiAuth":false}}'
      ;;
    *'"method":"account/rateLimits/read"'*)
      printf '%s\n' '{"id":3,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","planType":"pro","primary":{"usedPercent":27,"windowDurationMins":300,"resetsAt":1896060000},"secondary":{"usedPercent":61,"windowDurationMins":10080,"resetsAt":1896400000}}}}}'
      ;;
  esac
done
"#,
        );

        let saved = probe_and_save_for_core(
            history.file(),
            "core-probed",
            Command::new(&fake),
            &auth,
            &claim,
            10_000,
            600_000,
            Duration::from_secs(5),
        );
        assert!(saved);

        // Claim backoff skips a second immediate probe.
        let skipped = probe_and_save_for_core(
            history.file(),
            "core-probed",
            Command::new(&fake),
            &auth,
            &claim,
            20_000,
            600_000,
            Duration::from_secs(5),
        );
        assert!(!skipped);

        let db = history.db().unwrap();
        let readings = crate::ai_quota::readings(&db, "core-probed").unwrap();
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].provider, "Codex");
        assert_eq!(readings[0].account_id.as_deref(), Some("acct-from-read"));
        assert_eq!(readings[0].account_email.as_deref(), Some("pro@example.com"));
        assert_eq!(readings[0].plan.as_deref(), Some("pro"));
        assert_eq!(readings[0].primary.as_ref().unwrap().used_percent, 27);
        assert_eq!(readings[0].secondary.as_ref().unwrap().used_percent, 61);
    }

    #[test]
    fn probe_skips_when_auth_missing_or_signed_out() {
        let dir = tempfile::tempdir().unwrap();
        let missing_auth = dir.path().join("missing-auth.json");
        let marker = dir.path().join("should-not-run");
        let fake_never = write_script(
            dir.path(),
            "fake-never",
            &format!("touch '{}'\nexit 1", marker.display()),
        );
        let result = probe_with(Command::new(&fake_never), &missing_auth, Duration::from_secs(2)).unwrap();
        assert!(result.is_none());
        assert!(!marker.exists(), "must not spawn codex when auth.json is absent");

        let auth = dir.path().join("auth.json");
        std::fs::write(&auth, r#"{"tokens":{}}"#).unwrap();
        let fake_signed_out = write_script(
            dir.path(),
            "fake-signed-out",
            r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}'
      ;;
  esac
done
"#,
        );
        let result = probe_with(Command::new(&fake_signed_out), &auth, Duration::from_secs(2)).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn probe_handles_timeout_and_nonzero_exit_without_leaking_process() {
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth.json");
        std::fs::write(&auth, r#"{"tokens":{}}"#).unwrap();

        // Non-zero exit immediately returns Err.
        let fake_fail = write_script(dir.path(), "fake-fail", "exit 1");
        assert!(probe_with(Command::new(&fake_fail), &auth, Duration::from_secs(2)).is_err());

        // Hanging process times out quickly and is terminated/reaped by AppServer::drop.
        let pid_file = dir.path().join("hang.pid");
        let fake_hang = write_script(
            dir.path(),
            "fake-hang",
            &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
        );
        let started = std::time::Instant::now();
        let outcome = probe_with(Command::new(&fake_hang), &auth, Duration::from_millis(800));
        assert!(outcome.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));

        let text = std::fs::read_to_string(&pid_file).expect("pid file should be written");
        let pid: libc::pid_t = text.trim().parse().expect("pid file should contain numeric pid");
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "hanging codex probe child pid {pid} should be terminated"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn account_id_falls_back_to_email_when_ids_absent() {
        let account = json!({
            "account": {"type": "chatgpt", "email": "dev@example.com"},
            "requiresOpenaiAuth": false
        });
        assert_eq!(account_id_from_account_read(&account), Some("dev@example.com"));

        let blank_id_with_email = json!({
            "accountId": "  ",
            "account": {"id": "", "email": "fallback@example.com"}
        });
        assert_eq!(account_id_from_account_read(&blank_id_with_email), Some("fallback@example.com"));
    }
}
