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

const SHAPE: &str = "Send max_running (0 to 16), stop_after_seconds (5 to 86400), stop_unanswered_after_seconds (60 to 604800), optionally stop_unanswered_hard_after_seconds (60 to 604800) and difficulties: easy, medium or hard, each with a template and a model.";

#[derive(Serialize)]
struct Shown {
    /// The saved policy; `null` when there is none that can be applied.
    policy: Option<Policy>,
    /// Why helpers cannot start as things are, in words for the workspace's owner.
    problem: Option<String>,
    bounds: Value,
}

pub(super) fn routes() -> Router<Workspace> {
    Router::new().route("/api/helper-policy", get(show).post(save))
}

/// The first choice in `policy` that could not be started now, in words for the workspace's owner.
async fn unfit(w: &Workspace, policy: &Policy) -> Result<Option<String>, Failure> {
    let templates = w.core.templates().await?;
    let catalog = crate::runtimes::Catalog::load(w.history.file());
    Ok(policy
        .tiers()
        .find_map(|(level, tier)| match fit(&templates, &catalog, tier) {
            Ok(_) => None,
            Err(Unfit::Template) => Some(format!(
                "Herdr has no usable template named {} (chosen for {} helpers).",
                tier.template,
                level.name()
            )),
            Err(Unfit::Model) => Some(format!(
                "The template {} cannot take the model {} (chosen for {} helpers).",
                tier.template,
                tier.model,
                level.name()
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
/// screen sends no `stop_unanswered_hard_after_seconds`, and saving there must not drop one set by hand. Sending
/// the field, `null` included, replaces it.
fn keep_unsent(body: &[u8], policy: &mut Policy, journal: &std::path::Path) {
    let sent = serde_json::from_slice::<Value>(body)
        .is_ok_and(|body| body.get("stop_unanswered_hard_after_seconds").is_some());
    if !sent && let Ok(saved) = Policy::load(journal) {
        policy.stop_unanswered_hard_after_seconds = saved.stop_unanswered_hard_after_seconds;
    }
}

/// Saves the policy in the body when every choice in it can be started now, and answers like `GET`.
async fn save(State(w): State<Workspace>, body: Bytes) -> Response {
    let Some(mut policy) = Policy::parse(&body) else {
        return refused(StatusCode::UNPROCESSABLE_ENTITY, SHAPE);
    };
    keep_unsent(&body, &mut policy, w.history.file());
    match unfit(&w, &policy).await {
        Ok(None) => {}
        Ok(Some(problem)) => return refused(StatusCode::UNPROCESSABLE_ENTITY, &problem),
        Err(failure) => return failure.into_response(),
    }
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
}
