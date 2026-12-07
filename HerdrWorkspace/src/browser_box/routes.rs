//! Watching a bot's browser box and taking it over from the workspace. The socket itself is the
//! desktop relay's (`desktop::upgrade` with a box ticket).

use super::{FilesError, runtime::Kind, settings};
use crate::{ApiError, Workspace, desktop};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderValue, StatusCode, header},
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
        .route(
            "/api/browser-boxes/{bot}/passwords",
            post(import_passwords).layer(DefaultBodyLimit::max(PASSWORDS_BODY)),
        )
        .route(
            "/api/browser-boxes/{bot}/files",
            get(list_files)
                .post(upload_file)
                .layer(DefaultBodyLimit::max(super::MAX_FILE_BYTES)),
        )
        .route(
            "/api/browser-boxes/{bot}/files/{name}",
            get(download_file).delete(delete_file),
        )
        .route("/api/browser-box", get(server_status).post(server_set))
        .route("/api/browser-box/bot", get(holder).post(give))
}

/// `{"bot": ID}` gives the server's one browser to that bot; `{"bot": null}` gives it back to the main bot.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Give {
    bot: Option<String>,
}

/// Adds `bot`: the id of the one bot that has the browser (null while there is no main bot).
fn with_holder(w: &Workspace, mut value: serde_json::Value) -> serde_json::Value {
    let holder = w.history.db().ok().and_then(|db| super::holder(&db, super::data(w)).ok().flatten());
    if let Some(fields) = value.as_object_mut() {
        fields.insert("bot".into(), json!(holder.map(|bot| bot.id)));
    }
    value
}

/// Only who has the browser (`{"bot": ID or null}`): cheap, no runtime probe, for the app's Desktop tab.
async fn holder(State(w): State<Workspace>) -> Json<serde_json::Value> {
    Json(with_holder(&w, json!({})))
}

/// The person gives the browser to another bot, or back to the main bot (`bots::browser::give_to`, recording
/// `BY_PERSON`). Like every `/api/` route it needs the workspace access token (`main::local_browser`); the main bot
/// can also move it on the person's demand via `swarmhub-herdr bot browser give/take` (`desk::answer`).
async fn give(State(w): State<Workspace>, Json(give): Json<Give>) -> Result<Response, ApiError> {
    let target = match give.bot {
        Some(bot) => {
            let id = known(&w, &bot)?;
            Some(crate::bots::one(&*w.history.db()?, &id).map_err(crate::history::StoreError::from)?.ok_or(ApiError::NotFound)?)
        }
        None => None,
    };
    let done = crate::bots::write(&w.history, |ctx| crate::bots::browser::give_to(ctx, target.as_ref()))?;
    crate::bots::desk::kick();
    if done.is_ok() {
        // The bot that had the browser loses its Chrome session at once (Chrome mode is the holder's only).
        w.browser_boxes.chrome.invalidate_pairing();
        super::chrome::endpoint::revoke_all(&w.browser_boxes.chrome);
    }
    Ok(match done {
        Ok(_) => Json(with_holder(&w, server_status(State(w.clone())).await.0)).into_response(),
        Err(why) => (StatusCode::CONFLICT, Json(json!({"error":why}))).into_response(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    enabled: bool,
    #[serde(default)]
    allow_rootful: bool,
}

/// Whether the browser box is on for this server, and what it would run on (`service browser status`).
async fn server_status(State(w): State<Workspace>) -> Json<serde_json::Value> {
    let status = super::setup::status(super::data(&w), &w.browser_boxes.folders(), w.browser_boxes.image()).await;
    Json(with_holder(&w, status))
}

/// Turns the box on (the same refusals as `service browser enable`, as a 409) or off.
async fn server_set(State(w): State<Workspace>, Json(turn): Json<Turn>) -> Response {
    let (data, folders, image) = (super::data(&w), w.browser_boxes.folders(), w.browser_boxes.image());
    let done = if turn.enabled {
        super::setup::enable(data, &folders, image, turn.allow_rootful, &mut |_| {}).await
    } else {
        let done = super::setup::disable_with(data, &folders, image, || {
            w.browser_boxes.chrome.invalidate_pairing();
            w.browser_boxes.chrome.kick();
            super::chrome::endpoint::revoke_all(&w.browser_boxes.chrome);
        }).await;
        // Drops the records of boxes the runtime just stopped.
        w.browser_boxes.sweep(data).await;
        done
    };
    match done {
        Ok(mut value) => {
            if let Some(fields) = value.as_object_mut() {
                fields.remove("did");
            }
            Json(with_holder(&w, value)).into_response()
        }
        Err(why) => (StatusCode::CONFLICT, Json(json!({"error":why}))).into_response(),
    }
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
    let mut answer = json!({"state":super::state(&w, &bot),"runtime":runtime});
    // "Jarvis took the browser back.": the bot ended the person's take-over (`desktop::take_back`).
    if let Some(note) = desktop::note(&desktop::Screen::Box { bot }.key()) {
        answer["note"] = json!(note);
    }
    Ok(Json(answer))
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

async fn stop(State(w): State<Workspace>, Path(bot): Path<String>) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    Ok(match super::stop(&w, &bot, false).await {
        Ok(()) => Json(json!({"state":"stopped"})).into_response(),
        Err(why) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"state":"stopping","error":why})),
        )
            .into_response(),
    })
}

/// The most a password import may carry: 5000 logins at their longest fit well within it.
const PASSWORDS_BODY: usize = 4 * 1024 * 1024;
const MOST_LOGINS: usize = 5000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    logins: Vec<super::Login>,
}

/// Why an import is refused before anything runs; never quotes a value from the request.
fn check_logins(logins: &[super::Login]) -> Result<(), &'static str> {
    if logins.is_empty() {
        return Err("Tick at least one site to import.");
    }
    if logins.len() > MOST_LOGINS {
        return Err("Import at most 5000 passwords at a time.");
    }
    for login in logins {
        let url = reqwest::Url::parse(&login.url).map_err(|_| "A site's address could not be read.")?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
            return Err("Only http and https sites can be imported.");
        }
        if login.url.len() > 2048 || login.username.len() > 1024 || login.password.len() > 4096 {
            return Err("A site's address, user name or password is too long.");
        }
        if login.password.is_empty() {
            return Err("A login without a password cannot be imported.");
        }
    }
    Ok(())
}

/// Saved passwords from a Chrome export, for the ticked sites only, written into the box's Chrome
/// while it is stopped. The request body is read here, not by a JSON extractor, so that no parse
/// error can echo a value back; nothing in it is logged or kept.
async fn import_passwords(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    let refuse = |why: &str| (StatusCode::BAD_REQUEST, Json(json!({"error":why}))).into_response();
    let Ok(import) = serde_json::from_slice::<Import>(&body) else {
        return Ok(refuse("The passwords could not be read."));
    };
    drop(body);
    if let Err(why) = check_logins(&import.logins) {
        return Ok(refuse(why));
    }
    Ok(match super::import_logins(&w, &bot, &import.logins).await {
        Ok(done) => Json(json!({
            "imported": done.added + done.updated,
            "added": done.added,
            "updated": done.updated,
            "state": "stopped",
        }))
        .into_response(),
        Err(why) => (StatusCode::CONFLICT, Json(json!({"error":why}))).into_response(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileUploadQuery {
    name: String,
}

fn files_error_response(err: FilesError) -> Response {
    let (status, message) = match err {
        FilesError::NotFound => (StatusCode::NOT_FOUND, "That file is not in the Browser Box.".into()),
        FilesError::TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "Files in the Browser Box can be at most {} MB.",
                super::MAX_FILE_BYTES / (1024 * 1024)
            ),
        ),
        FilesError::QuotaExceeded => (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "The Browser Box files folder is full (limit {} MB). Delete old files and try again.",
                super::MAX_TOTAL_FILES_BYTES / (1024 * 1024)
            ),
        ),
        FilesError::InvalidFile => (
            StatusCode::BAD_REQUEST,
            "That file name cannot be stored in the Browser Box.".into(),
        ),
        FilesError::Unavailable(why) => (StatusCode::CONFLICT, why),
    };
    (status, Json(json!({"error": message}))).into_response()
}

async fn list_files(State(w): State<Workspace>, Path(bot): Path<String>) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    Ok(match super::list_files(&w, &bot).await {
        Ok(list) => Json(list).into_response(),
        Err(err) => files_error_response(err),
    })
}

async fn upload_file(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
    Query(query): Query<FileUploadQuery>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    if !super::valid_box_filename(&query.name) {
        return Ok(files_error_response(FilesError::InvalidFile));
    }
    Ok(match super::write_file(&w, &bot, &query.name, body.to_vec()).await {
        Ok(file) => Json(file).into_response(),
        Err(err) => files_error_response(err),
    })
}

async fn download_file(
    State(w): State<Workspace>,
    Path((bot, name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    if !super::valid_box_filename(&name) {
        return Ok(files_error_response(FilesError::InvalidFile));
    }
    Ok(match super::read_file(&w, &bot, &name).await {
        Ok(data) => {
            let mut resp = crate::file_download_response(&name, data);
            resp.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            resp
        }
        Err(err) => files_error_response(err),
    })
}

async fn delete_file(
    State(w): State<Workspace>,
    Path((bot, name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    if !super::valid_box_filename(&name) {
        return Ok(files_error_response(FilesError::InvalidFile));
    }
    Ok(match super::delete_file(&w, &bot, &name).await {
        Ok(()) => Json(json!({"deleted": true})).into_response(),
        Err(err) => files_error_response(err),
    })
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod tests;
