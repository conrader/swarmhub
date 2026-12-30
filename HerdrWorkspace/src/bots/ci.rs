//! Check pull requests without starting an agent: with the bot's own GitHub access, or as anyone can. Only a confirmed failure enters the outbox.
use super::{
    Ctx,
    plans::Schedule,
    rules::{About, entry},
};
use crate::{
    github_api::{GitHubApi, GitHubError},
    github_integration::{WatchAccess, watch_access},
    history::History,
    vault::Vault,
};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};

pub(super) fn pull_request(raw: &str) -> Option<String> {
    let parts: Vec<_> = raw
        .trim_end_matches('/')
        .strip_prefix("https://github.com/")?
        .split('/')
        .collect();
    let [owner, repo, "pull", number] = parts.as_slice() else {
        return None;
    };
    if [owner, repo].iter().any(|s| {
        s.is_empty()
            || s.len() > 100
            || **s == "."
            || **s == ".."
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }) {
        return None;
    }
    let number = number.parse::<u64>().ok().filter(|n| *n > 0)?;
    Some(format!("https://github.com/{owner}/{repo}/pull/{number}"))
}

#[derive(Clone)]
enum Outcome {
    Waiting,
    Failed(String),
    Finished(&'static str),
    /// GitHub may not be read for this watch: it stops until someone resumes it.
    Paused(String),
}

const NO_PUBLIC: &str =
    "This pull request cannot be read without GitHub access. If it is private, give this bot access in Integrations.";

/// What a failed request means for the watch. Only a refusal pauses it; anything else is tried again.
fn unread(error: GitHubError, signed_in: bool) -> Outcome {
    match error {
        GitHubError::NotFound if !signed_in => Outcome::Paused(NO_PUBLIC.into()),
        GitHubError::Unauthorized | GitHubError::Forbidden | GitHubError::NotFound if signed_in => Outcome::Paused(
            "The bot's GitHub account may no longer read this pull request. Check it in Integrations.".into(),
        ),
        _ => Outcome::Waiting,
    }
}

/// Checks one pull request with `token`, or as anyone can without one. It looks for failures only and never
/// reports a pass, so results a fine-grained token cannot read are merely not seen.
async fn inspect(api: &GitHubApi, token: Option<&str>, url: &str) -> Outcome {
    let Some(valid) = pull_request(url) else {
        return Outcome::Finished("The pull request URL is invalid.");
    };
    let path = valid.trim_start_matches("https://github.com/");
    let (repo, number) = path.rsplit_once("/pull/").unwrap();
    let (owner, name) = repo.split_once('/').unwrap();
    let pull = ["repos", owner, name, "pulls", number];
    let pr: Value = match api.get_as(token, &pull, &[]).await {
        Ok(pr) => pr,
        Err(error) => return unread(error, token.is_some()),
    };
    if pr["state"] == "closed" {
        return Outcome::Finished("The pull request closed.");
    }
    let Some(sha) = pr
        .pointer("/head/sha")
        .and_then(Value::as_str)
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        return Outcome::Waiting;
    };
    let mut failed = None;
    // All statuses participate in the latest per-name filter, including reruns in progress.
    for page in 1..=10 {
        let page = page.to_string();
        let query = [("filter", "latest"), ("per_page", "100"), ("page", page.as_str())];
        let checks: Value = match api.get_as(token, &["repos", owner, name, "commits", sha, "check-runs"], &query).await {
            Ok(checks) => checks,
            // A fine-grained token cannot read check runs; the workflow runs stand in for them.
            Err(GitHubError::Forbidden | GitHubError::NotFound) if token.is_some() => {
                let query = [("head_sha", sha), ("per_page", "100")];
                let runs: Result<Value, _> = api.get_as(token, &["repos", owner, name, "actions", "runs"], &query).await;
                failed = runs
                    .ok()
                    .and_then(|runs| failed_check(&latest_runs(runs["workflow_runs"].as_array()?, sha), sha))
                    .map(|id| format!("https://github.com/{repo}/actions/runs/{id}"));
                break;
            }
            Err(_) => break,
        };
        let Some(runs) = checks["check_runs"].as_array() else {
            break;
        };
        failed = failed_check(runs, sha).map(|id| format!("https://github.com/{repo}/runs/{id}"));
        if failed.is_some() || runs.len() < 100 {
            break;
        }
    }
    if failed.is_none()
        && let Ok(status) = api.get_as::<Value>(token, &["repos", owner, name, "commits", sha, "status"], &[]).await
        && crate::triggers::github::detect_ci_failure(repo, sha, None, Some(&status)).is_some()
    {
        failed = Some(format!("https://github.com/{repo}/commit/{sha}"));
    }
    if let Some(link) = failed
        // Ignore a failure from a head that changed while its checks were being read.
        && let Ok(current) = api.get_as::<Value>(token, &pull, &[]).await
        && current["state"] == "open"
        && current.pointer("/head/sha").and_then(Value::as_str) == Some(sha)
    {
        return Outcome::Failed(link);
    }
    Outcome::Waiting
}

type Watch = (i64, String, String, i64);

/// Checks one pull request for every bot that watches it. Each bot's rights decide how it is read, and only
/// bots reading with the same account (or none) share an answer.
async fn check(api: &GitHubApi, history: &History, vault: Option<&Vault>, batch: Vec<Watch>) -> Vec<(Watch, Outcome)> {
    let mut answers: Vec<(Option<String>, Outcome)> = Vec::new();
    let mut checked = Vec::with_capacity(batch.len());
    for watch in batch {
        let url = watch.2.clone();
        let repo = url.trim_start_matches("https://github.com/").split("/pull/").next().unwrap_or_default();
        let (account, token) = match watch_access(api, history, vault, &watch.1, repo).await {
            WatchAccess::Public => (None, None),
            WatchAccess::Account(found) => (Some(found.account_id), Some(found.token)),
            WatchAccess::Refused(why) => {
                checked.push((watch, Outcome::Paused(why)));
                continue;
            }
            WatchAccess::Later => {
                checked.push((watch, Outcome::Waiting));
                continue;
            }
        };
        let known = answers.iter().find(|(asked, _)| *asked == account).map(|(_, outcome)| outcome.clone());
        let outcome = match known {
            Some(outcome) => outcome,
            None => {
                let outcome = inspect(api, token.as_deref(), &url).await;
                answers.push((account, outcome.clone()));
                outcome
            }
        };
        checked.push((watch, outcome));
    }
    checked
}

/// The newest run of each workflow at `sha`. GitHub keeps the earlier ones in the list, and an old failure
/// says nothing once the workflow has started again.
fn latest_runs(runs: &[Value], sha: &str) -> Vec<Value> {
    // The attempt comes last: a new run counts its attempts from 1 again.
    fn started(run: &Value) -> (Option<&str>, Option<u64>, Option<u64>) {
        let at = run["run_started_at"].as_str().or_else(|| run["created_at"].as_str());
        (at, run["id"].as_u64(), run["run_attempt"].as_u64())
    }
    let mut latest: BTreeMap<String, &Value> = BTreeMap::new();
    for run in runs.iter().filter(|run| run["head_sha"] == sha) {
        // Without a workflow to go by, a run stands for itself.
        let workflow = ["workflow_id", "name", "id"].into_iter().find(|key| !run[*key].is_null()).unwrap_or("id");
        let newest = latest.entry(format!("{workflow} {}", run[workflow])).or_insert(run);
        if started(run) > started(newest) {
            *newest = run;
        }
    }
    latest.into_values().cloned().collect()
}

fn failed_check(runs: &[Value], sha: &str) -> Option<u64> {
    runs.iter()
        .find(|r| {
            r["head_sha"] == sha
                && r["status"] == "completed"
                && matches!(
                    r["conclusion"].as_str(),
                    Some("failure" | "timed_out" | "action_required" | "startup_failure")
                )
        })
        .and_then(|r| r["id"].as_u64())
}

fn settle(ctx: &Ctx<'_>, id: i64, bot: &str, url: &str, outcome: &Outcome) -> rusqlite::Result<()> {
    // Recheck inside the transaction: a person may have cancelled or paused it while GitHub was answering.
    let owned = "id=?1 AND bot=?2 AND enabled AND state='planned' AND json_extract(schedule,'$.failure') IS NULL AND EXISTS(SELECT 1 FROM bots WHERE id=?2 AND removed_ms IS NULL AND takes_initiative AND NOT sleeping)";
    match outcome {
        Outcome::Waiting => {}
        Outcome::Failed(link) => {
            let schedule = serde_json::to_string(&Schedule::Ci {
                url: url.into(),
                failure: Some(link.clone()),
            })
            .unwrap();
            if ctx.db.execute(
                &format!("UPDATE bot_checkins SET schedule=?3,next_ms=?4 WHERE {owned}"),
                params![id, bot, schedule, ctx.now],
            )? == 1 {
                crate::ci_push::enqueue(ctx.db, id, bot, ctx.now)?;
            }
        }
        Outcome::Paused(reason) => {
            // Off until someone resumes it, so the owner is told once.
            if ctx.db.execute(
                &format!("UPDATE bot_checkins SET enabled=0,control_revision=control_revision+1 WHERE {owned}"),
                params![id, bot],
            )? == 1
            {
                let text = format!("CI watch paused for {url}. {reason}");
                let about = About { code: Some("ci_watch"), checkin: Some(id), ..Default::default() };
                entry(ctx, bot, "notice", &text, about, true, false)?;
            }
        }
        Outcome::Finished(reason) => {
            if ctx.db.execute(
                &format!("UPDATE bot_checkins SET state='done',next_ms=NULL WHERE {owned}"),
                params![id, bot],
            )? == 1
            {
                entry(
                    ctx,
                    bot,
                    "notice",
                    &format!("CI watch ended for {url}. {reason}"),
                    About {
                        code: Some("ci_watch"),
                        checkin: Some(id),
                        ..Default::default()
                    },
                    true,
                    false,
                )?;
            }
        }
    }
    Ok(())
}

/// Reserve all active watches for the first due PR in one transaction.
fn reserve(ctx: &Ctx<'_>) -> rusqlite::Result<Vec<(i64, String, String, i64)>> {
    let active = "FROM bot_checkins c JOIN bots b ON b.id=c.bot
        WHERE b.removed_ms IS NULL AND b.takes_initiative AND NOT b.sleeping AND c.enabled AND c.state='planned'
        AND json_extract(c.schedule,'$.kind')='ci' AND json_extract(c.schedule,'$.failure') IS NULL";
    let first: Option<String> = ctx.db.query_row(&format!(
        "SELECT json_extract(c.schedule,'$.url') {active} AND c.next_ms<=?1 ORDER BY c.next_ms,c.id LIMIT 1"),
        [ctx.now], |r|r.get(0)).optional()?;
    let Some(url) = first else {
        return Ok(Vec::new());
    };
    let mut statement = ctx.db.prepare_cached(&format!(
        "SELECT c.id,c.bot,c.created_ms,c.control_revision {active} AND json_extract(c.schedule,'$.url')=?1"
    ))?;
    let records = statement
        .query_map([&url], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut batch = Vec::new();
    for (id, bot, created, revision) in records {
        if ctx.now - created > 7 * 86_400_000 {
            settle(
                ctx,
                id,
                &bot,
                &url,
                &Outcome::Finished("The seven-day watch expired."),
            )?;
        } else {
            ctx.db.execute(
                "UPDATE bot_checkins SET next_ms=?2 WHERE id=?1",
                params![id, ctx.now + 300_000],
            )?;
            batch.push((id, bot, url.clone(), revision));
        }
    }
    Ok(batch)
}

pub(super) async fn serve(history: History, vault: Option<Vault>) {
    let api = GitHubApi::production();
    loop {
        // Reserve a single PR, grouping all interested bots. The lease also bounds retries after a restart.
        if let Ok(batch) = super::write(&history, reserve)
            && !batch.is_empty()
        {
            let checked = check(&api, &history, vault.as_ref(), batch).await;
            let _ = super::write(&history, |ctx| {
                for ((id, bot, url, revision), outcome) in &checked {
                    let current: bool = ctx.db.query_row("SELECT EXISTS(SELECT 1 FROM bot_checkins
                        WHERE bot=?1 AND id=?2 AND control_revision=?3 AND enabled)", params![bot,id,revision], |r| r.get(0))?;
                    if current { settle(ctx, *id, bot, url, outcome)?; }
                }
                Ok(())
            });
            super::desk::kick();
        }
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{Settings, plans, testing};

    #[test]
    fn accepts_only_github_pull_requests() {
        assert_eq!(
            pull_request("https://github.com/a/repo/pull/8/").as_deref(),
            Some("https://github.com/a/repo/pull/8")
        );
        for value in [
            "http://github.com/a/b/pull/1",
            "https://github.com/../b/pull/1",
            "https://github.com/a/b/pull/0",
            "https://github.com/a/b/pull/1?url=private",
            "https://example.org/a/b/pull/1",
        ] {
            assert!(pull_request(value).is_none());
        }
    }

    #[test]
    fn selects_only_completed_failures_on_the_requested_head() {
        let runs = serde_json::json!([
            {"id":1,"head_sha":"other","status":"completed","conclusion":"failure"},
            {"id":2,"head_sha":"head","status":"in_progress","conclusion":null},
            {"id":3,"head_sha":"head","status":"completed","conclusion":"success"},
            {"id":4,"head_sha":"head","status":"completed","conclusion":"timed_out"}
        ]);
        let list = runs.as_array().unwrap();
        assert_eq!(failed_check(&list[..3], "head"), None);
        assert_eq!(failed_check(list, "head"), Some(4));
    }

    #[test]
    fn only_the_latest_run_of_each_workflow_can_fail() {
        let run = |id: u64, workflow: Value, attempt: u64, at: &str, conclusion: Value| {
            let status = if conclusion.is_null() { "in_progress" } else { "completed" };
            serde_json::json!({
                "id": id, "workflow_id": workflow, "name": "test", "head_sha": "head", "run_attempt": attempt,
                "created_at": at, "status": status, "conclusion": conclusion,
            })
        };
        let failed = |runs: &[Value]| failed_check(&latest_runs(runs, "head"), "head");
        let (early, late) = ("2026-12-30T10:00:00Z", "2026-12-30T11:00:00Z");
        // The old run failed three times; the new one starts again at attempt 1.
        let old = run(1, 7.into(), 3, early, "failure".into());
        for newer in ["success".into(), Value::Null] {
            let newer = run(2, 7.into(), 1, late, newer);
            assert_eq!(failed(&[old.clone(), newer.clone()]), None);
            assert_eq!(failed(&[newer, old.clone()]), None);
        }
        assert_eq!(failed(&[run(2, 7.into(), 1, late, "failure".into()), run(1, 7.into(), 1, early, "success".into())]), Some(2));
        // The same time is settled by the id, and the same run by its attempt.
        assert_eq!(failed(&[old.clone(), run(2, 7.into(), 1, early, "success".into())]), None);
        assert_eq!(failed(&[run(1, 7.into(), 4, early, "success".into()), old.clone()]), None);
        // An earlier run that was started again later is the latest one.
        let mut again = old.clone();
        again["run_started_at"] = "2026-12-30T12:00:00Z".into();
        assert_eq!(failed(&[again, run(2, 7.into(), 1, late, "success".into())]), Some(1));
        // Another workflow with the same name does not hide a failure; without ids the name decides.
        assert_eq!(failed(&[old, run(2, 8.into(), 1, late, "success".into())]), Some(1));
        let named = [run(1, Value::Null, 1, early, "failure".into()), run(2, Value::Null, 1, late, "success".into())];
        assert_eq!(failed(&named), None);
        // A run of another commit neither fails nor hides anything.
        let mut elsewhere = run(3, 7.into(), 1, late, "success".into());
        elsewhere["head_sha"] = "other".into();
        assert_eq!(failed(&[named[0].clone(), elsewhere]), Some(1));
    }

    #[test]
    fn coalesces_watches_and_expires_without_waking_an_agent() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Reviewer"]);
        let settings = Settings::default();
        let main = testing::bot(&history, "Jarvis");
        let reviewer = testing::bot(&history, "Reviewer");
        let when = plans::When::Ci {
            url: "https://github.com/a/b/pull/1".into(),
        };
        testing::at(&history, 1_000, &settings, |ctx| {
            plans::plan(ctx, &main, &when, "watch", "person")?.unwrap();
            assert_eq!(reserve(ctx)?.len(), 1);
            Ok(())
        });
        testing::at(&history, 2_000, &settings, |ctx| {
            plans::plan(ctx, &reviewer, &when, "review", "person")?.unwrap();
            assert_eq!(reserve(ctx)?.len(), 2);
            assert!(reserve(ctx)?.is_empty());
            Ok(())
        });
        testing::at(&history, 8 * 86_400_000, &settings, |ctx| {
            assert!(reserve(ctx)?.is_empty());
            assert!(plans::checkins(ctx.db, None, false)?.is_empty());
            assert_eq!(plans::fire_due(ctx)?, 0);
            Ok(())
        });
    }

    #[tokio::test]
    async fn each_bot_is_checked_with_its_own_access() {
        let w = crate::github_integration::flow_tests::world().await;
        w.grant("Shop", "read").await;
        let url = "https://github.com/acme/api/pull/8";
        let batch = |names: &[&str]| -> Vec<Watch> {
            names.iter().map(|name| (1, testing::bot(&w.history, name).id, url.to_owned(), 0)).collect()
        };
        let checked = check(&w.api, &w.history, Some(&w.vault), batch(&["Shop", "Jarvis"])).await;
        // The token cannot read check runs, so the failure comes from the workflow runs.
        assert!(matches!(&checked[0].1, Outcome::Failed(link) if link.ends_with("/actions/runs/31")));
        // Jarvis has no access: it learns nothing from Shop's answer.
        assert!(matches!(&checked[1].1, Outcome::Paused(why) if !why.contains("not found")));
        w.history.db().unwrap().execute("UPDATE github_accounts SET status='needs_reconnect'", []).unwrap();
        let lost = check(&w.api, &w.history, Some(&w.vault), batch(&["Shop"])).await;
        assert!(matches!(&lost[0].1, Outcome::Paused(_)));
        for (error, signed_in, paused) in [
            (GitHubError::Unauthorized, true, true), (GitHubError::Forbidden, true, true),
            (GitHubError::RateLimited, true, false), (GitHubError::Forbidden, false, false),
        ] {
            assert_eq!(matches!(unread(error, signed_in), Outcome::Paused(_)), paused, "{error:?}");
        }
    }

    #[test]
    fn a_paused_watch_tells_its_owner_once() {
        let (_scratch, history) = testing::journal(&["Owner"]);
        let bot = testing::bot(&history, "Owner");
        testing::at(&history, 1_000, &Settings::default(), |ctx| {
            let watch = plans::plan(ctx, &bot, &plans::When::Ci { url: TEST_PR.into() }, "Watch", "person")?.unwrap();
            for _ in 0..2 {
                settle(ctx, watch.id, &bot.id, TEST_PR, &Outcome::Paused("No access.".into()))?;
            }
            let state: (bool, i64) = ctx.db.query_row(
                "SELECT enabled,control_revision FROM bot_checkins WHERE id=?1", [watch.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            assert!(!state.0);
            assert!(reserve(ctx)?.is_empty());
            Ok(())
        });
    }

    const TEST_PR: &str = "https://github.com/example/project/pull/123";

    #[test]
    fn sleeping_holds_checkins_and_ci_watches() {
        let (_scratch, history) = testing::journal(&["Owner"]);
        let bot = testing::bot(&history, "Owner");
        let url = TEST_PR;
        testing::at(&history, 1_000, &Settings::default(), |ctx| {
            plans::plan(ctx, &bot, &plans::When::In { seconds: 1800 }, "Check", "person")?.unwrap();
            let watch = plans::plan(ctx, &bot, &plans::When::Ci { url: url.into() }, "Watch", "person")?.unwrap();
            testing::set_sleeping(ctx.db, &bot, true, ctx.now)?;
            settle(ctx, watch.id, &bot.id, url, &Outcome::Failed("fixture".into()))?;
            assert!(reserve(ctx)?.is_empty());
            Ok(())
        });
        testing::at(&history, 2_000_000, &Settings::default(), |ctx| {
            assert_eq!(plans::fire_due(ctx)?, 0);
            testing::set_sleeping(ctx.db, &bot, false, ctx.now)?;
            assert_eq!(reserve(ctx)?.len(), 1);
            assert_eq!(plans::fire_due(ctx)?, 1);
            Ok(())
        });
    }

    #[test]
    fn wakes_once_only_after_a_failure_and_respects_cancellation() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let settings = Settings::default();
        let bot = testing::bot(&history, "Jarvis");
        let url = TEST_PR;
        let when = plans::When::Ci { url: url.into() };
        testing::at(&history, 1_000_000, &settings, |ctx| {
            let watch = plans::plan(
                ctx,
                &bot,
                &when,
                "Ask Reviewer if release is blocked.",
                "person",
            )?
            .unwrap();
            settle(ctx, watch.id, &bot.id, url, &Outcome::Waiting)?;
            assert_eq!(plans::fire_due(ctx)?, 0);
            ctx.db.execute("INSERT INTO ci_push_devices(endpoint) VALUES('https://web.push.apple.com/example')", [])?;
            let failure = Outcome::Failed("https://github.com/example/project/runs/2".into());
            settle(ctx, watch.id, &bot.id, url, &failure)?;
            assert_eq!(plans::fire_due(ctx)?, 1);
            settle(ctx, watch.id, &bot.id, url, &failure)?;
            assert_eq!(plans::fire_due(ctx)?, 0);
            let queued: i64 = ctx.db.query_row("SELECT count(*) FROM ci_push_queue WHERE watch=?1", [watch.id], |r| r.get(0))?;
            assert_eq!(queued,1);
            let task: String = ctx.db.query_row(
                "SELECT text FROM bot_outbox WHERE cause='checkin'",
                [],
                |r| r.get(0),
            )?;
            assert!(task.contains("runs/2") && task.contains("Ask Reviewer"));
            let cancelled = plans::plan(ctx, &bot, &when, "Cancelled test", "person")?.unwrap();
            assert!(plans::cancel(ctx, &bot.id, cancelled.id)?);
            settle(ctx, cancelled.id, &bot.id, url, &failure)?;
            assert_eq!(plans::fire_due(ctx)?, 0);
            Ok(())
        });
    }
}
