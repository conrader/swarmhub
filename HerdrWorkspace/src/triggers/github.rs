//! Authenticated private & public GitHub zero-token watcher.
//!
//! Uses server-side credentials (env `SWARMHUB_GITHUB_TOKEN` / `GITHUB_TOKEN`, or `gh auth token`)
//! and HTTP ETag caching (`If-None-Match` -> 304 Not Modified) so green repos burn zero model
//! tokens and minimal GitHub API quota. Supports:
//! - `ci_failure` (Check Runs + legacy Commit Statuses on PRs or branches)
//! - `pr_review_comments` (new changes-requested reviews or review comments on a PR)
//! - `merge_conflict` (PR `mergeable == false` / `mergeable_state == "dirty"`)
//! - `labeled_issues` (open issues matching a required label)

use crate::github_integration::AccessError;
use reqwest::header::{AUTHORIZATION, ETAG, IF_NONE_MATCH, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GitHubConfig {
    /// `owner/repo` (e.g. `"acme/backend"`).
    pub repo: String,
    /// `ci_failure` | `ci_success` | `pr_review_comments` | `merge_conflict` | `labeled_issues`.
    #[serde(default = "default_watch")]
    pub watch: String,
    /// Optional pull request number (for PR-scoped watches).
    #[serde(default)]
    pub pr_number: Option<u64>,
    /// Optional branch/ref (for branch CI checks when `pr_number` is omitted).
    #[serde(default)]
    pub git_ref: Option<String>,
    /// Optional label filter (for `labeled_issues`, e.g. `"bug"` or `"urgent"`).
    #[serde(default)]
    pub label: Option<String>,
    /// The connected GitHub account to read with, by id. Its rights for the owner bot are checked on every
    /// poll. Left out: the server's own GitHub sign-in, as triggers made before accounts existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

fn default_watch() -> String {
    "ci_failure".into()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CheckOutcome {
    /// Nothing actionable (or HTTP 304 Not Modified): zero model tokens spent.
    Clean { etag: Option<String> },
    /// Actionable anomaly detected: wakes owning specialist under standing policy.
    Triggered {
        dedupe_key: String,
        severity: &'static str,
        summary: String,
        payload: Value,
        etag: Option<String>,
    },
    /// GitHub could not be read, so nothing is known about the watched item. `reason` is fixed text
    /// that never quotes GitHub's reply or the credential. `sign_in` means the credential itself was
    /// refused: asking again cannot help until someone replaces it.
    Unavailable { reason: String, sign_in: bool },
}

/// Why one GitHub request returned nothing usable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PollError {
    /// None when GitHub was not reached or its reply could not be read.
    status: Option<u16>,
    rate_limited: bool,
}

impl PollError {
    const UNREADABLE: Self = Self { status: None, rate_limited: false };

    fn outcome(self) -> CheckOutcome {
        let reason = match self {
            Self { rate_limited: true, .. } | Self { status: Some(429), .. } => {
                "GitHub's rate limit was reached; the next check tries again.".to_owned()
            }
            Self { status: Some(401), .. } => "GitHub refused the sign-in (HTTP 401).".to_owned(),
            Self { status: Some(403), .. } => {
                "GitHub denied access to this repository (HTTP 403).".to_owned()
            }
            Self { status: Some(404), .. } => {
                "GitHub found nothing there, or this sign-in cannot see it (HTTP 404).".to_owned()
            }
            Self { status: Some(status), .. } => format!("GitHub returned HTTP {status}."),
            Self { status: None, .. } => "GitHub could not be reached or sent an unreadable reply.".to_owned(),
        };
        CheckOutcome::Unavailable {
            reason,
            sign_in: self.status == Some(401),
        }
    }
}

pub(crate) fn validate_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.trim().split_once('/') else {
        return false;
    };
    !name.contains('/')
        && [owner, name].iter().all(|part| {
            !part.is_empty()
                && part.len() <= 100
                && *part != "."
                && *part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

pub(crate) fn validate_config(cfg: &GitHubConfig) -> Result<(), String> {
    if !validate_repo(&cfg.repo) {
        return Err("GitHub `repo` must be in `owner/repo` form.".into());
    }
    if !matches!(
        cfg.watch.as_str(),
        "ci_failure" | "ci_success" | "pr_review_comments" | "merge_conflict" | "labeled_issues"
    ) {
        return Err(
            "GitHub `watch` must be 'ci_failure', 'ci_success', 'pr_review_comments', 'merge_conflict', or 'labeled_issues'."
                .into(),
        );
    }
    if matches!(cfg.watch.as_str(), "pr_review_comments" | "merge_conflict")
        && cfg.pr_number.is_none()
    {
        return Err(format!("GitHub watch '{}' requires `pr_number`.", cfg.watch));
    }
    if cfg.account_id.as_deref().is_some_and(|id| {
        !(1..=64).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    }) {
        return Err("GitHub `account_id` must be the id of a connected GitHub account.".into());
    }
    Ok(())
}

/// Resolves a GitHub token for private/public API calls from env or local `gh auth token`.
pub(crate) fn resolve_token() -> Option<String> {
    for var in ["SWARMHUB_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(token) = std::env::var(var) {
            let trimmed = token.trim();
            if !trimmed.is_empty() && trimmed.len() <= 3072 && !trimmed.chars().any(char::is_control) {
                return Some(trimmed.to_owned());
            }
        }
    }
    let output = crate::no_token(&mut Command::new("gh")).args(["auth", "token"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!token.is_empty() && token.len() <= 3072 && !token.chars().any(char::is_control))
        .then_some(token)
}

async fn get_json(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    etag: Option<&str>,
) -> Result<(Option<Value>, Option<String>), PollError> {
    let mut req = client
        .get(url)
        .header(USER_AGENT, "SwarmHub-Triggers/1.0")
        .header("Accept", "application/vnd.github+json");
    if let Some(token) = token {
        req = req.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(etag) = etag {
        req = req.header(IF_NONE_MATCH, etag);
    }
    let response = req.send().await.map_err(|_| PollError::UNREADABLE)?;
    let new_etag = response
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if response.status().as_u16() == 304 {
        return Ok((None, new_etag.or_else(|| etag.map(str::to_owned))));
    }
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let headers = response.headers();
        let rate_limited = status == 429
            || status == 403
                && (headers.contains_key("retry-after")
                    || headers.get("x-ratelimit-remaining").is_some_and(|left| left.as_bytes() == b"0"));
        return Err(PollError { status: Some(status), rate_limited });
    }
    let bytes = response.bytes().await.map_err(|_| PollError::UNREADABLE)?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(PollError::UNREADABLE);
    }
    let parsed = serde_json::from_slice(&bytes).map_err(|_| PollError::UNREADABLE)?;
    Ok((Some(parsed), new_etag))
}

/// Reports a commit whose checks have all finished without a failure (at least one check, none
/// still running, and no failing or pending legacy status). One event per commit.
pub(crate) fn detect_ci_success(
    repo: &str,
    sha: &str,
    check_runs: Option<&Value>,
    legacy_status: Option<&Value>,
) -> Option<(String, String, Value)> {
    let runs = check_runs
        .and_then(|v| v["check_runs"].as_array())
        .cloned()
        .unwrap_or_default();
    let statuses = legacy_status
        .and_then(|v| v["statuses"].as_array())
        .cloned()
        .unwrap_or_default();
    if runs.is_empty() && statuses.is_empty() {
        return None;
    }
    // Only one page of checks is read; a pass is claimed only when every check was seen.
    let total = check_runs
        .and_then(|v| v["total_count"].as_u64())
        .unwrap_or(runs.len() as u64);
    if total > runs.len() as u64 {
        return None;
    }
    let runs_green = runs.iter().all(|r| {
        r["status"] == "completed"
            && matches!(r["conclusion"].as_str(), Some("success" | "neutral" | "skipped"))
    });
    let statuses_green = statuses
        .iter()
        .all(|s| s["state"].as_str() == Some("success"));
    if !runs_green || !statuses_green {
        return None;
    }
    let count = runs.len() + statuses.len();
    Some((
        format!("ci_pass:{repo}:{sha}"),
        format!(
            "GitHub CI passed on {repo}@{:.8} ({count} check{}).",
            sha,
            if count == 1 { "" } else { "s" }
        ),
        json!({"repo": repo, "sha": sha, "checks": count, "conclusion": "success"}),
    ))
}

/// Evaluates a GitHub Check Runs JSON response + optional legacy commit status JSON for failures.
pub(crate) fn detect_ci_failure(
    repo: &str,
    sha: &str,
    check_runs: Option<&Value>,
    legacy_status: Option<&Value>,
) -> Option<(String, String, Value)> {
    if let Some(runs) = check_runs.and_then(|v| v["check_runs"].as_array())
        && let Some(failed) = runs.iter().find(|r| {
            r["status"] == "completed"
                && matches!(
                    r["conclusion"].as_str(),
                    Some("failure" | "timed_out" | "action_required" | "startup_failure")
                )
        })
    {
        let name = failed["name"].as_str().unwrap_or("check");
        let id = failed["id"].as_u64().unwrap_or(0);
        let conclusion = failed["conclusion"].as_str().unwrap_or("failure");
        let url = failed["html_url"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://github.com/{repo}/runs/{id}"));
        let dedupe = format!("ci:{repo}:{sha}:{name}:{id}");
        let summary = format!("GitHub CI check `{name}` failed ({conclusion}) on {repo}@{:.8}: {url}", sha);
        return Some((
            dedupe,
            summary,
            json!({"repo": repo, "sha": sha, "check": name, "conclusion": conclusion, "url": url}),
        ));
    }
    if let Some(statuses) = legacy_status.and_then(|v| v["statuses"].as_array())
        && let Some(failed) = statuses
            .iter()
            .find(|s| matches!(s["state"].as_str(), Some("failure" | "error")))
    {
        let context = failed["context"].as_str().unwrap_or("status");
        let state = failed["state"].as_str().unwrap_or("failure");
        let target_url = failed["target_url"].as_str().unwrap_or("");
        let dedupe = format!("status:{repo}:{sha}:{context}");
        let summary = format!(
            "GitHub commit status `{context}` reported {state} on {repo}@{:.8}{}",
            sha,
            if target_url.is_empty() {
                String::new()
            } else {
                format!(": {target_url}")
            }
        );
        return Some((
            dedupe,
            summary,
            json!({"repo": repo, "sha": sha, "context": context, "state": state, "url": target_url}),
        ));
    }
    None
}

pub(crate) fn detect_merge_conflict(repo: &str, pr_number: u64, pr: &Value) -> Option<(String, String, Value)> {
    if pr["state"].as_str() != Some("open") {
        return None;
    }
    let mergeable = pr["mergeable"].as_bool();
    let mergeable_state = pr["mergeable_state"].as_str().unwrap_or("");
    if mergeable == Some(false) || mergeable_state == "dirty" {
        let sha = pr.pointer("/head/sha").and_then(Value::as_str).unwrap_or("head");
        let title = pr["title"].as_str().unwrap_or("");
        return Some((
            format!("conflict:{repo}#{pr_number}:{sha}"),
            format!("PR #{pr_number} on {repo} ({title}) has merge conflicts (state={mergeable_state})."),
            json!({"repo": repo, "pr_number": pr_number, "sha": sha, "mergeable_state": mergeable_state}),
        ));
    }
    None
}

pub(crate) fn detect_review_changes(
    repo: &str,
    pr_number: u64,
    reviews: &Value,
) -> Option<(String, String, Value)> {
    let list = reviews.as_array()?;
    let latest = list
        .iter()
        .rev()
        .find(|r| r["state"].as_str() == Some("CHANGES_REQUESTED"))?;
    let id = latest["id"].as_u64().unwrap_or(0);
    let author = latest.pointer("/user/login").and_then(Value::as_str).unwrap_or("reviewer");
    let body = latest["body"].as_str().unwrap_or("").trim();
    Some((
        format!("review:{repo}#{pr_number}:{id}"),
        format!(
            "PR #{pr_number} on {repo} received CHANGES_REQUESTED from @{author}: {}",
            body.chars().take(240).collect::<String>()
        ),
        json!({"repo": repo, "pr_number": pr_number, "review_id": id, "author": author, "body": body}),
    ))
}

pub(crate) fn detect_labeled_issue(repo: &str, label: &str, issues: &Value) -> Option<(String, String, Value)> {
    let list = issues.as_array()?;
    let issue = list.iter().find(|item| item.get("pull_request").is_none())?;
    let number = issue["number"].as_u64()?;
    let title = issue["title"].as_str().unwrap_or("");
    let url = issue["html_url"].as_str().unwrap_or("");
    Some((
        format!("issue:{repo}#{number}:{label}"),
        format!("Open GitHub issue #{number} labeled `{label}` on {repo}: {title} ({url})"),
        json!({"repo": repo, "issue_number": number, "label": label, "title": title, "url": url}),
    ))
}

/// The credential for one poll. A trigger bound to an account uses `granted` or nothing: a refused account
/// never falls back to `server`, the server's own sign-in.
fn credential(
    cfg: &GitHubConfig,
    granted: Option<Result<String, AccessError>>,
    server: impl FnOnce() -> Option<String>,
) -> Result<Option<String>, CheckOutcome> {
    if cfg.account_id.is_none() {
        return Ok(server());
    }
    match granted {
        Some(Ok(token)) => Ok(Some(token)),
        Some(Err(error)) => {
            Err(CheckOutcome::Unavailable { reason: error.message(), sign_in: !error.is_temporary() })
        }
        None => Err(CheckOutcome::Unavailable {
            reason: "The GitHub account of this trigger was not checked.".into(),
            sign_in: false,
        }),
    }
}

/// Polls GitHub once with ETag caching and zero LLM calls. `granted` is what the owner bot's rights gave for
/// `cfg.account_id`, checked just before.
pub(crate) async fn poll(
    client: &reqwest::Client,
    cfg: &GitHubConfig,
    etag: Option<&str>,
    granted: Option<Result<String, AccessError>>,
) -> CheckOutcome {
    match credential(cfg, granted, resolve_token) {
        Ok(token) => poll_at(client, "https://api.github.com", token, cfg, etag).await,
        Err(refused) => refused,
    }
}

async fn poll_at(
    client: &reqwest::Client,
    origin: &str,
    token: Option<String>,
    cfg: &GitHubConfig,
    etag: Option<&str>,
) -> CheckOutcome {
    let api = format!("{origin}/repos/{}", cfg.repo);
    match cfg.watch.as_str() {
        "labeled_issues" => {
            let label = cfg.label.as_deref().unwrap_or("bug");
            let url = format!("{api}/issues?state=open&labels={label}&per_page=10&sort=updated&direction=desc");
            match get_json(client, &url, token.as_deref(), etag).await {
                Ok((None, new_etag)) => CheckOutcome::Clean { etag: new_etag },
                Ok((Some(issues), new_etag)) => match detect_labeled_issue(&cfg.repo, label, &issues) {
                    Some((dedupe_key, summary, payload)) => CheckOutcome::Triggered {
                        dedupe_key,
                        severity: "normal",
                        summary,
                        payload,
                        etag: new_etag,
                    },
                    None => CheckOutcome::Clean { etag: new_etag },
                },
                Err(error) => error.outcome(),
            }
        }
        "merge_conflict" => {
            let Some(pr_num) = cfg.pr_number else {
                return CheckOutcome::Clean { etag: None };
            };
            let url = format!("{api}/pulls/{pr_num}");
            match get_json(client, &url, token.as_deref(), etag).await {
                Ok((None, new_etag)) => CheckOutcome::Clean { etag: new_etag },
                Ok((Some(pr), new_etag)) => match detect_merge_conflict(&cfg.repo, pr_num, &pr) {
                    Some((dedupe_key, summary, payload)) => CheckOutcome::Triggered {
                        dedupe_key,
                        severity: "normal",
                        summary,
                        payload,
                        etag: new_etag,
                    },
                    None => CheckOutcome::Clean { etag: new_etag },
                },
                Err(error) => error.outcome(),
            }
        }
        "pr_review_comments" => {
            let Some(pr_num) = cfg.pr_number else {
                return CheckOutcome::Clean { etag: None };
            };
            let url = format!("{api}/pulls/{pr_num}/reviews?per_page=20");
            match get_json(client, &url, token.as_deref(), etag).await {
                Ok((None, new_etag)) => CheckOutcome::Clean { etag: new_etag },
                Ok((Some(reviews), new_etag)) => match detect_review_changes(&cfg.repo, pr_num, &reviews) {
                    Some((dedupe_key, summary, payload)) => CheckOutcome::Triggered {
                        dedupe_key,
                        severity: "normal",
                        summary,
                        payload,
                        etag: new_etag,
                    },
                    None => CheckOutcome::Clean { etag: new_etag },
                },
                Err(error) => error.outcome(),
            }
        }
        _ => {
            // `ci_failure` / `ci_success` for either a PR head SHA or configured branch/ref.
            let (sha, new_etag) = if let Some(pr_num) = cfg.pr_number {
                let url = format!("{api}/pulls/{pr_num}");
                match get_json(client, &url, token.as_deref(), None).await {
                    Ok((Some(pr), etag_out)) if pr["state"].as_str() == Some("open") => {
                        let Some(sha) = pr.pointer("/head/sha").and_then(Value::as_str) else {
                            return CheckOutcome::Clean { etag: etag_out };
                        };
                        (sha.to_owned(), etag_out)
                    }
                    Ok(_) => return CheckOutcome::Clean { etag: etag.map(str::to_owned) },
                    Err(error) => return error.outcome(),
                }
            } else {
                (
                    cfg.git_ref.clone().unwrap_or_else(|| "main".into()),
                    etag.map(str::to_owned),
                )
            };
            let runs_url = format!("{api}/commits/{sha}/check-runs?filter=latest&per_page=100");
            let status_url = format!("{api}/commits/{sha}/status");
            let runs = get_json(client, &runs_url, token.as_deref(), etag).await;
            let (runs_val, runs_etag, runs_error) = match runs {
                Ok((None, e)) => return CheckOutcome::Clean { etag: e },
                Ok((val, e)) => (val, e.or(new_etag), None),
                Err(error) => (None, new_etag, Some(error)),
            };
            let (legacy, legacy_error) = match get_json(client, &status_url, token.as_deref(), None).await {
                Ok((value, _)) => (value, None),
                Err(error) => (None, Some(error)),
            };
            let unread = runs_error.or(legacy_error);
            let detected = if cfg.watch == "ci_success" {
                // A pass is never claimed from half of the results.
                if let Some(error) = unread {
                    return error.outcome();
                }
                detect_ci_success(&cfg.repo, &sha, runs_val.as_ref(), legacy.as_ref())
            } else {
                detect_ci_failure(&cfg.repo, &sha, runs_val.as_ref(), legacy.as_ref())
            };
            match detected {
                Some((dedupe_key, summary, payload)) => CheckOutcome::Triggered {
                    dedupe_key,
                    severity: if cfg.watch == "ci_success" { "clean" } else { "normal" },
                    summary,
                    payload,
                    etag: runs_etag,
                },
                // A failure seen in one half counts; seeing none there says nothing about the other half.
                None => match unread {
                    Some(error) => error.outcome(),
                    None => CheckOutcome::Clean { etag: runs_etag },
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::{StatusCode, Uri}, response::IntoResponse};

    /// Answers every path with `reply(path)`.
    async fn github(reply: fn(&str) -> (StatusCode, &'static str)) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(move |uri: Uri| async move { reply(uri.path()).into_response() });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        origin
    }

    fn watching(watch: &str) -> GitHubConfig {
        GitHubConfig {
            repo: "acme/api".into(),
            watch: watch.into(),
            pr_number: Some(17),
            git_ref: None,
            label: None,
            account_id: None,
        }
    }

    #[tokio::test]
    async fn a_refused_or_unreadable_check_is_unavailable_and_never_clean() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let revoked = github(|_| (StatusCode::UNAUTHORIZED, r#"{"message":"Bad credentials for canary-token"}"#)).await;
        for watch in ["ci_failure", "ci_success", "pr_review_comments", "merge_conflict", "labeled_issues"] {
            let outcome = poll_at(&client, &revoked, Some("canary-token".into()), &watching(watch), Some("\"e\"")).await;
            let CheckOutcome::Unavailable { reason, sign_in } = outcome else {
                panic!("{watch}: {outcome:?}");
            };
            assert!(sign_in && reason.contains("401"), "{watch}: {reason}");
            assert!(!reason.contains("canary"), "{watch}: {reason}");
        }
        type Reply = fn(&str) -> (StatusCode, &'static str);
        let cases: [(Reply, &str); 4] = [
            (|_| (StatusCode::NOT_FOUND, "{}"), "404"),
            (|_| (StatusCode::TOO_MANY_REQUESTS, "{}"), "rate limit"),
            (|_| (StatusCode::BAD_GATEWAY, ""), "502"),
            (|_| (StatusCode::OK, "<html>"), "unreadable"),
        ];
        for (reply, expected) in cases {
            let origin = github(reply).await;
            let outcome = poll_at(&client, &origin, None, &watching("merge_conflict"), None).await;
            assert!(
                matches!(&outcome, CheckOutcome::Unavailable { reason, sign_in: false } if reason.contains(expected)),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn a_bound_account_never_falls_back_to_the_server_sign_in() {
        let server = || -> Option<String> { panic!("the server's own sign-in was used") };
        let mut cfg = watching("ci_failure");
        cfg.account_id = Some("abc123".into());
        assert!(validate_config(&cfg).is_ok());
        for refused in [AccessError::NoAccount, AccessError::Disabled, AccessError::NotAllowed, AccessError::NotABot] {
            let outcome = credential(&cfg, Some(Err(refused.clone())), server).unwrap_err();
            assert_eq!(outcome, CheckOutcome::Unavailable { reason: refused.message(), sign_in: true });
        }
        assert!(credential(&cfg, None, server).is_err());
        assert_eq!(credential(&cfg, Some(Ok("granted".into())), server).unwrap().as_deref(), Some("granted"));
        // Triggers made before accounts existed keep the server's sign-in.
        cfg.account_id = None;
        assert_eq!(credential(&cfg, None, || Some("server".into())).unwrap().as_deref(), Some("server"));
        assert!(!serde_json::to_string(&cfg).unwrap().contains("account_id"));
    }

    #[tokio::test]
    async fn half_read_ci_reports_a_seen_failure_but_never_a_pass() {
        fn reply(path: &str) -> (StatusCode, &'static str) {
            if path.ends_with("/pulls/17") {
                (StatusCode::OK, r#"{"state":"open","head":{"sha":"0123456789abcdef"}}"#)
            } else if path.ends_with("/check-runs") {
                (StatusCode::FORBIDDEN, "{}")
            } else {
                (StatusCode::OK, r#"{"statuses":[{"context":"ci","state":"success"}]}"#)
            }
        }
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let origin = github(reply).await;
        for watch in ["ci_success", "ci_failure"] {
            let outcome = poll_at(&client, &origin, None, &watching(watch), None).await;
            assert!(matches!(outcome, CheckOutcome::Unavailable { sign_in: false, .. }), "{watch}: {outcome:?}");
        }
        let failing = github(|path| {
            if path.ends_with("/status") {
                (StatusCode::OK, r#"{"statuses":[{"context":"ci","state":"failure"}]}"#)
            } else {
                reply(path)
            }
        })
        .await;
        let outcome = poll_at(&client, &failing, None, &watching("ci_failure"), None).await;
        assert!(matches!(outcome, CheckOutcome::Triggered { .. }), "{outcome:?}");
    }

    #[test]
    fn ci_success_needs_every_check_finished_and_green() {
        let green = json!({"check_runs": [
            {"status": "completed", "conclusion": "success"},
            {"status": "completed", "conclusion": "skipped"}
        ]});
        let (key, summary, _) = detect_ci_success("acme/api", "0123456789abcdef", Some(&green), None).unwrap();
        assert_eq!(key, "ci_pass:acme/api:0123456789abcdef");
        assert_eq!(summary, "GitHub CI passed on acme/api@01234567 (2 checks).");
        let running = json!({"check_runs": [{"status": "in_progress", "conclusion": null}]});
        assert!(detect_ci_success("acme/api", "s", Some(&running), None).is_none());
        let failed = json!({"check_runs": [{"status": "completed", "conclusion": "failure"}]});
        assert!(detect_ci_success("acme/api", "s", Some(&failed), None).is_none());
        let pending = json!({"statuses": [{"state": "pending"}]});
        assert!(detect_ci_success("acme/api", "s", Some(&green), Some(&pending)).is_none());
        assert!(detect_ci_success("acme/api", "s", Some(&json!({"check_runs": []})), None).is_none());
        // More checks than one page shows: not claimed as passed.
        let partial = json!({"total_count": 140, "check_runs": [{"status": "completed", "conclusion": "success"}]});
        assert!(detect_ci_success("acme/api", "s", Some(&partial), None).is_none());
        assert!(validate_config(&GitHubConfig {
            repo: "acme/api".into(),
            watch: "ci_success".into(),
            pr_number: None,
            git_ref: Some("main".into()),
            label: None,
            account_id: None,
        })
        .is_ok());
    }

    #[test]
    fn detects_check_run_and_legacy_commit_status_failures_and_pr_events() {
        let checks = json!({
            "check_runs": [
                {"id": 1, "name": "lint", "status": "completed", "conclusion": "success"},
                {"id": 99, "name": "unit-tests", "status": "completed", "conclusion": "failure", "html_url": "https://github.com/acme/api/runs/99"}
            ]
        });
        let (key, summary, _) =
            detect_ci_failure("acme/api", "0123456789abcdef0123456789abcdef01234567", Some(&checks), None)
                .unwrap();
        assert!(key.contains("unit-tests"));
        assert!(summary.contains("unit-tests") && summary.contains("runs/99"));

        let legacy = json!({
            "statuses": [
                {"context": "ci/jenkins", "state": "failure", "target_url": "https://ci.local/42"}
            ]
        });
        let (lkey, lsum, _) =
            detect_ci_failure("acme/api", "0123456789abcdef0123456789abcdef01234567", None, Some(&legacy))
                .unwrap();
        assert!(lkey.contains("ci/jenkins"));
        assert!(lsum.contains("ci/jenkins"));

        let pr = json!({"state": "open", "title": "Fix cache", "mergeable": false, "mergeable_state": "dirty", "head": {"sha": "abc123"}});
        let (ckey, csum, _) = detect_merge_conflict("acme/api", 17, &pr).unwrap();
        assert!(ckey.contains("17") && csum.contains("merge conflicts"));

        let reviews = json!([
            {"id": 501, "state": "CHANGES_REQUESTED", "user": {"login": "alice"}, "body": "Add timeout test"}
        ]);
        let (rkey, rsum, _) = detect_review_changes("acme/api", 17, &reviews).unwrap();
        assert!(rkey.contains("501") && rsum.contains("@alice"));

        let issues = json!([
            {"number": 88, "title": "Disk spike", "html_url": "https://github.com/acme/api/issues/88"}
        ]);
        let (ikey, isum, _) = detect_labeled_issue("acme/api", "urgent", &issues).unwrap();
        assert!(ikey.contains("88") && isum.contains("Disk spike"));
    }
}
