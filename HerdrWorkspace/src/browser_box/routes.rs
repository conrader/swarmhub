//! Watching a bot's browser box and taking it over from the workspace. The socket itself is the
//! desktop relay's (`desktop::upgrade` with a box ticket).

use super::{runtime::Kind, settings};
use crate::{ApiError, Workspace, desktop};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    control: bool,
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/browser-boxes/{bot}", get(status).post(ticket))
        .route("/api/browser-boxes/{bot}/stop", post(stop))
}

/// The registered bot with this id (in lowercase, as the bots' routes take it), or 404.
pub(crate) fn known(w: &Workspace, bot: &str) -> Result<String, ApiError> {
    let id = bot.to_ascii_lowercase();
    match crate::bots::one(&*w.history.db()?, &id) {
        Ok(Some(_)) => Ok(id),
        Ok(None) => Err(ApiError::NotFound),
        Err(error) => Err(crate::history::StoreError::from(error).into()),
    }
}

fn runtime_name(kind: Kind) -> &'static str {
    match kind {
        Kind::AppleContainer => "apple-container",
        Kind::Docker => "docker",
        Kind::Podman => "podman",
    }
}

async fn status(State(w): State<Workspace>, Path(bot): Path<String>) -> Result<impl IntoResponse, ApiError> {
    let bot = known(&w, &bot)?;
    let runtime = settings(super::data(&w)).runtime.map(runtime_name);
    Ok(Json(json!({"state":super::state(&w, &bot),"runtime":runtime})))
}

/// A ticket for the box's screen; opening the desktop is a first use, so the box starts here.
async fn ticket(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
    Json(open): Json<Open>,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    if let Err(why) = super::ensure(&w, &bot).await {
        return Ok((StatusCode::CONFLICT, Json(json!({"error":why}))).into_response());
    }
    let path = desktop::issue(desktop::Target::Box { bot }, open.control)?;
    Ok(Json(json!({"path":path})).into_response())
}

async fn stop(State(w): State<Workspace>, Path(bot): Path<String>) -> Result<impl IntoResponse, ApiError> {
    let bot = known(&w, &bot)?;
    super::stop(&w, &bot, false).await;
    Ok(Json(json!({"state":"stopped"})))
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod tests;
