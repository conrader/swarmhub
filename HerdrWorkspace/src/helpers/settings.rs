//! `/api/helper-policy`: the helper policy for a settings screen. It reads and replaces `helper-policy.json`, the
//! same file a person can edit by hand, and holds nothing in memory.

use super::{
    Unfit, fit,
    policy::{
        FILE, MAX_RUNNING, Policy, STOP_AFTER_RANGE, STOP_AFTER_SECONDS,
        STOP_UNANSWERED_AFTER_RANGE, STOP_UNANSWERED_AFTER_SECONDS, STOP_UNANSWERED_HARD_AFTER_SECONDS, DEFAULT_ON_DEMAND_MAX_RUNNING,
    },
};
use crate::{Workspace, core::Failure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use serde_json::{Value, json};

const SHAPE: &str = "Send max_running (0 to 16), stop_after_seconds (5 to 86400), stop_unanswered_after_seconds (60 to 604800), optionally stop_unanswered_hard_after_seconds (60 to 604800), optionally review (a template, model and optional reasoning_effort) and difficulties: easy, medium or hard, each with a template, model and optional reasoning_effort.";

#[derive(Serialize)]
struct Shown {
    /// The saved policy; `null` when there is none that can be applied.
    policy: Option<Policy>,
    /// Why helpers cannot start as things are, in words for the workspace's owner.
    problem: Option<String>,
    bounds: Value,
    supports_review: bool,
    supports_reasoning_effort: bool,
}

pub(super) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/helper-policy", get(show).post(save))
        .route("/api/helper-capabilities", get(show_matrix).post(save_matrix))
        .route("/api/metrics/helper-routes", get(route_report))
}

fn unavailable() -> Response {
    refused(StatusCode::INTERNAL_SERVER_ERROR, super::STORAGE)
}

async fn load_matrix_response(
    history: crate::history::History,
    templates: Vec<crate::core::Template>,
    now_ms: i64,
) -> Option<Value> {
    tokio::task::spawn_blocking(move || {
        let catalog = crate::runtimes::Catalog::load(history.file());
        let installed = super::matrix::Installed {
            templates: &templates,
            catalog: &catalog,
            discovered: None,
            tool_review: false,
        };
        history.read_snapshot(|db| {
            let (matrix, problem) = super::Matrix::load(db);
            let now = matrix.overview(db, installed, now_ms);
            let past = super::Matrix::past(db);
            Ok(json!({"matrix": matrix, "problem": problem, "now": now, "past": past}))
        })
    })
    .await
    .ok()?
    .ok()
}

/// The matrix, what is wrong with the saved one, what each kind starts on now, and earlier versions for undo.
async fn show_matrix(State(w): State<Workspace>) -> Response {
    let templates = w.templates().await.unwrap_or_default();
    match load_matrix_response(w.history.clone(), templates, crate::history::now()).await {
        Some(body) => Json(body).into_response(),
        None => unavailable(),
    }
}

/// Saves a whole matrix over the revision it names. To undo, send an earlier version with the current `rev`.
pub(super) async fn save_matrix(State(w): State<Workspace>, body: axum::body::Bytes) -> Response {
    let next: super::Matrix = match serde_json::from_slice(&body) {
        Ok(next) => next,
        Err(why) => return refused(StatusCode::BAD_REQUEST, &format!("Nothing was saved: {why}")),
    };
    let Ok(templates) = w.templates().await else {
        return refused(StatusCode::SERVICE_UNAVAILABLE, "Herdr Core is not reachable, so the models could not be checked. Nothing was saved.");
    };
    let catalog = crate::runtimes::Catalog::load(w.history.file());
    let saved = match w.history.db() {
        Ok(mut db) => super::Matrix::save(next, &mut db, &templates, &catalog, false),
        Err(_) => return unavailable(),
    };
    match saved {
        Ok(_) => show_matrix(State(w)).await,
        Err(super::matrix::SaveError::Stale) => refused(StatusCode::CONFLICT, "Someone saved it after you opened it. Load it again."),
        Err(super::matrix::SaveError::Refused(why)) => refused(StatusCode::BAD_REQUEST, &why),
        Err(super::matrix::SaveError::Storage) => unavailable(),
    }
}

#[derive(serde::Deserialize)]
struct Days {
    days: Option<i64>,
}

async fn route_report(State(w): State<Workspace>, axum::extract::Query(asked): axum::extract::Query<Days>) -> Response {
    let history = w.history.clone();
    let days = asked.days.unwrap_or(14).clamp(1, 366);
    let now_ms = crate::history::now();
    let loaded = tokio::task::spawn_blocking(move || {
        history.read_snapshot(|db| super::routes::report(db, days, now_ms))
    })
    .await;
    match loaded {
        Ok(Ok(report)) => Json(report).into_response(),
        _ => unavailable(),
    }
}

/// The first choice in `policy` that could not be started now, in words for the workspace's owner.
async fn unfit(w: &Workspace, policy: &Policy) -> Result<Option<String>, Failure> {
    let templates = w.templates().await?;
    let catalog = crate::runtimes::Catalog::load(w.history.file());
    Ok(policy
        .tiers()
        .map(|(level, tier)| (level.name(), tier, policy.effort(level, tier)))
        .chain(policy.review_tier().map(|tier| ("review", tier, policy.review_effort(tier))))
        .find_map(|(role, tier, effort)| match fit(&templates, &catalog, tier) {
            Ok((_, target)) if effort.is_some_and(|level| {
                let kind = match target {
                    crate::runtimes::ModelTarget::Builtin(crate::runtimes::ModelAgent::Codex) => Some("codex"),
                    crate::runtimes::ModelTarget::Builtin(crate::runtimes::ModelAgent::Claude) => Some("claude"),
                    _ => None,
                };
                kind.is_none() || !catalog.supports_effort_for_kind(kind, &tier.template, &tier.model, level.as_str())
            }) => Some(format!(
                "Choose a supported reasoning effort for {role} helpers on {}.", tier.model
            )),
            Ok(_) => None,
            Err(Unfit::Template) => Some(format!(
                "Herdr has no usable template named {} (chosen for {role} helpers).",
                tier.template,
            )),
            Err(Unfit::Model) => Some(format!(
                "The template {} cannot take the model {} (chosen for {role} helpers).",
                tier.template,
                tier.model,
            )),
        }))
}

async fn shown(w: &Workspace) -> Shown {
    let (policy, problem) = match Policy::load(w.history.file()) {
        Ok(policy) => {
            let problem = unfit(w, &policy).await.unwrap_or_else(|_| {
                Some("Herdr Core is not reachable, so the templates could not be checked.".into())
            });
            (Some(policy), problem)
        }
        Err(unusable) => (None, Some(unusable.for_owner().to_owned())),
    };
    Shown {
        policy,
        problem,
        supports_review: true,
        supports_reasoning_effort: true,
        bounds: json!({
            "max_running": {"min": 0, "max": MAX_RUNNING, "default": DEFAULT_ON_DEMAND_MAX_RUNNING},
            "stop_after_seconds": {
                "min": STOP_AFTER_RANGE.start(), "max": STOP_AFTER_RANGE.end(), "default": STOP_AFTER_SECONDS
            },
            "stop_unanswered_after_seconds": {
                "min": STOP_UNANSWERED_AFTER_RANGE.start(), "max": STOP_UNANSWERED_AFTER_RANGE.end(),
                "default": STOP_UNANSWERED_AFTER_SECONDS
            },
            "stop_unanswered_hard_after_seconds": {
                "min": STOP_UNANSWERED_AFTER_RANGE.start(), "max": STOP_UNANSWERED_AFTER_RANGE.end(),
                "default": STOP_UNANSWERED_HARD_AFTER_SECONDS
            },
        }),
    }
}

async fn show(State(w): State<Workspace>) -> Json<Shown> {
    Json(shown(&w).await)
}

fn refused(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

/// Fields an older client does not know, and so leaves out of the body, keep their saved value: the app's settings
/// screen may omit `stop_unanswered_hard_after_seconds` or `review`, and saving there must not drop ones set by hand.
/// Sending the field, `null` included, replaces it.
fn keep_unsent(body: &[u8], policy: &mut Policy, journal: &std::path::Path) {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let sent_hard = parsed
        .as_ref()
        .is_some_and(|body| body.get("stop_unanswered_hard_after_seconds").is_some());
    let sent_review = parsed
        .as_ref()
        .is_some_and(|body| body.get("review").is_some());
    if let Some(parsed) = parsed && let Ok(saved) = Policy::load(journal) {
        policy.preserve_efforts(&saved, &parsed);
        if !sent_hard {
            policy.stop_unanswered_hard_after_seconds = saved.stop_unanswered_hard_after_seconds;
        }
        if !sent_review {
            policy.review = saved.review;
        }
    }
}

/// Saves the policy in the body when every choice in it can be started now, and answers like `GET`.
async fn save(State(w): State<Workspace>, body: Bytes) -> Response {
    let Some(mut policy) = Policy::parse(&body) else {
        return refused(StatusCode::UNPROCESSABLE_ENTITY, SHAPE);
    };
    let _account_guard = crate::ai_accounts::MUTATION.lock().await;
    match unfit(&w, &policy).await {
        Ok(None) => {}
        Ok(Some(problem)) => return refused(StatusCode::UNPROCESSABLE_ENTITY, &problem),
        Err(failure) => return failure.into_response(),
    }
    keep_unsent(&body, &mut policy, w.history.file());
    if policy.save(w.history.file()).is_err() {
        return refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("The workspace could not write {FILE}. Nothing was changed."),
        );
    }
    Json(shown(&w).await).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_without_the_hard_limit_keeps_the_saved_one() {
        let scratch = tempfile::tempdir().unwrap();
        let journal = scratch.path().join("workspace.sqlite3");
        let set = br#"{"max_running":6,"stop_unanswered_hard_after_seconds":900,"difficulties":{}}"#;
        Policy::parse(set).unwrap().save(&journal).unwrap();
        // The app's settings screen sends the other fields only.
        let app = br#"{"max_running":4,"stop_after_seconds":60,"stop_unanswered_after_seconds":1800,"difficulties":{}}"#;
        let mut policy = Policy::parse(app).unwrap();
        keep_unsent(app, &mut policy, &journal);
        assert_eq!((policy.max_running, policy.stop_unanswered_hard_after_seconds), (4, Some(900)));
        // Sending it, null included, replaces it.
        let cleared = br#"{"max_running":4,"stop_unanswered_hard_after_seconds":null,"difficulties":{}}"#;
        let mut policy = Policy::parse(cleared).unwrap();
        keep_unsent(cleared, &mut policy, &journal);
        assert_eq!(policy.stop_unanswered_hard_after_seconds, None);
        let changed = br#"{"max_running":4,"stop_unanswered_hard_after_seconds":3600,"difficulties":{}}"#;
        let mut policy = Policy::parse(changed).unwrap();
        keep_unsent(changed, &mut policy, &journal);
        assert_eq!(policy.stop_unanswered_hard_after_seconds, Some(3600));
        // Nothing saved yet: nothing to keep.
        let fresh = tempfile::tempdir().unwrap();
        let mut policy = Policy::parse(app).unwrap();
        keep_unsent(app, &mut policy, &fresh.path().join("workspace.sqlite3"));
        assert_eq!(policy.stop_unanswered_hard_after_seconds, None);
    }

    #[test]
    fn saving_without_review_keeps_saved_review_and_explicit_updates_replace_it() {
        let scratch = tempfile::tempdir().unwrap();
        let journal = scratch.path().join("workspace.sqlite3");
        let set = br#"{"max_running":6,"review":{"template":"swarmhub-antigravity","model":"gemini-4-neon-medium"},"difficulties":{}}"#;
        let saved = Policy::parse(set).unwrap();
        saved.save(&journal).unwrap();

        // A client omitting `review` preserves the saved `review` tier.
        let app = br#"{"max_running":4,"stop_after_seconds":60,"stop_unanswered_after_seconds":1800,"difficulties":{}}"#;
        let mut policy = Policy::parse(app).unwrap();
        keep_unsent(app, &mut policy, &journal);
        assert_eq!(policy.max_running, 4);
        assert_eq!(
            policy.review_tier().cloned(),
            Some(crate::helpers::policy::Tier {
                template: "swarmhub-antigravity".into(),
                model: "gemini-4-neon-medium".into(),
            })
        );

        // Sending `review` explicitly updates it; sending `null` clears it.
        let updated = br#"{"max_running":4,"review":{"template":"swarmhub-codex","model":"gpt-5.4"},"difficulties":{}}"#;
        let mut policy = Policy::parse(updated).unwrap();
        keep_unsent(updated, &mut policy, &journal);
        assert_eq!(
            policy.review_tier().cloned(),
            Some(crate::helpers::policy::Tier {
                template: "swarmhub-codex".into(),
                model: "gpt-5.4".into(),
            })
        );

        let cleared = br#"{"max_running":4,"review":null,"difficulties":{}}"#;
        let mut policy = Policy::parse(cleared).unwrap();
        keep_unsent(cleared, &mut policy, &journal);
        assert_eq!(policy.review, None);

        // `Shown` serializes `policy.review` in the GET/POST response shape.
        let shown_json = serde_json::to_value(Shown {
            policy: Some(saved),
            problem: None,
            supports_review: true,
            supports_reasoning_effort: true,
            bounds: json!({}),
        })
        .unwrap();
        assert_eq!(shown_json["supports_review"], true);
        assert_eq!(
            shown_json["policy"]["review"],
            json!({"template": "swarmhub-antigravity", "model": "gemini-4-neon-medium"})
        );
    }

    #[tokio::test]
    async fn show_matrix_does_not_block_on_writer_lock() {
        let scratch = tempfile::tempdir().unwrap();
        let history = crate::history::History::open_at(&scratch.path().join("workspace.sqlite3")).unwrap();
        let writer_guard = history.db().unwrap();
        writer_guard.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let body = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            load_matrix_response(history.clone(), Vec::new(), 1_700_000_000_000),
        )
        .await
        .expect("/api/helper-capabilities must not block on writer lock")
        .expect("matrix snapshot should succeed");
        assert!(body.get("matrix").is_some());
        assert!(body.get("now").is_some());

        writer_guard.execute_batch("ROLLBACK;").unwrap();
    }
}
