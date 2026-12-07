//! The app's routes for Chrome mode: mode, pairing code, the person's Allow, unpair, status. All need the
//! workspace token; the extension's socket (`socket::upgrade`) is the one exception (`main::local_browser`).

use super::{EXTENSION_ID, Mode, SOCKET_PATH, mode, pairing, set_mode, socket};
use crate::{ApiError, Workspace, history::StoreError};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/browser-chrome", get(status))
        .route("/api/browser-chrome/mode", post(set))
        .route("/api/browser-chrome/code", post(code))
        .route("/api/browser-chrome/pairing/{id}", post(answer))
        .route("/api/browser-chrome/unpair", post(unpair))
        .route(SOCKET_PATH, get(socket::upgrade))
}

fn status_of(w: &Workspace) -> Result<Value, ApiError> {
    let db = w.history.db()?;
    let holder =
        crate::browser_box::holder(&db, crate::browser_box::data(w)).map_err(StoreError::from)?;
    let mode = match &holder {
        Some(bot) => mode(&db, &bot.id).map_err(StoreError::from)?,
        None => Mode::Box,
    };
    let paired = pairing::paired(&db)
        .map_err(StoreError::from)?
        .map(|p| json!({"mac":p.mac,"paired_ms":p.paired_ms}));
    let link = &w.browser_boxes.chrome;
    let now = link.status();
    let addresses: Vec<String> = crate::effective_remote_hosts_with_db(&db)
        .iter()
        .map(|host| format!("https://{host}"))
        .collect();
    Ok(json!({
        "mode": mode,
        "bot": holder.as_ref().map(|bot| &bot.id),
        "bot_name": holder.as_ref().map(|bot| &bot.name),
        "scoped_pairing": true,
        "paired": paired,
        "connected": now.connected,
        "paused": now.paused,
        "attached": now.attached,
        "pairing_request": link.pairing_request(),
        "unpause_asked": link.unpause_asked(),
        "addresses": addresses,
        "extension_id": EXTENSION_ID,
    }))
}

async fn status(State(w): State<Workspace>) -> Result<Json<Value>, ApiError> {
    Ok(Json(status_of(&w)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetMode {
    mode: Mode,
}

/// The holder bot's browser: the box or Konrad's Chrome.
async fn set(State(w): State<Workspace>, Json(set): Json<SetMode>) -> Result<Response, ApiError> {
    let holder = {
        let db = w.history.db()?;
        let holder = crate::browser_box::holder(&db, crate::browser_box::data(&w))
            .map_err(StoreError::from)?;
        if let Some(bot) = &holder {
            if mode(&db, &bot.id).map_err(StoreError::from)? != set.mode {
                set_mode(&db, &bot.id, set.mode).map_err(StoreError::from)?;
                w.browser_boxes.chrome.invalidate_pairing();
            }
        }
        holder
    };
    if holder.is_none() {
        let why = crate::browser_box::not_holder(None);
        return Ok((StatusCode::CONFLICT, Json(json!({"error":why}))).into_response());
    }
    if set.mode == Mode::Box {
        // The Chrome session ends now, not at the bot's next call.
        super::endpoint::revoke_all(&w.browser_boxes.chrome);
    }
    Ok(Json(status_of(&w)?).into_response())
}

#[derive(Deserialize)]
struct IssueCode {
    bot: Option<String>,
}

/// The native app supplies the selected holder; existing manual clients may omit it.
async fn code(
    State(w): State<Workspace>, body: Option<Json<IssueCode>>,
) -> Result<Response, ApiError> {
    let data = crate::browser_box::data(&w);
    let _setup = match crate::browser_box::setup::lifecycle_guard(data, false).await {
        Ok(guard) => guard,
        Err(why) => return Ok((StatusCode::CONFLICT, Json(json!({"error":why}))).into_response()),
    };
    if !crate::browser_box::enabled(data) {
        return Ok((StatusCode::CONFLICT, Json(json!({"error":"The browser is disabled on this server."}))).into_response());
    }
    let db = w.history.db()?;
    let scope = pairing::scope(&db, data).map_err(StoreError::from)?;
    let expected = body.and_then(|Json(body)| body.bot);
    let Some((scope, _)) = scope.filter(|(scope, _)| {
        expected.as_ref().is_none_or(|bot| *bot == scope.bot && scope.mode == Mode::Chrome)
    }) else {
        return Ok((StatusCode::CONFLICT, Json(json!({"error":"The selected bot no longer holds the browser in Chrome mode."}))).into_response());
    };
    let link = &w.browser_boxes.chrome;
    let (code, expires_ms) = link.codes.issue(crate::history::now(), scope);
    link.deny_pairing();
    Ok(Json(json!({"code":code,"expires_ms":expires_ms})).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    allow: bool,
}

/// The person's Allow or Deny on the card `Pair Chrome on <Mac> with <bot>?`.
async fn answer(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(answer): Json<Answer>,
) -> Response {
    if w.browser_boxes.chrome.answer_pairing(&id, answer.allow) {
        StatusCode::ACCEPTED.into_response()
    } else {
        (
            StatusCode::CONFLICT,
            Json(json!({"error":"No pairing waits for an answer under this id."})),
        )
            .into_response()
    }
}

/// Revokes the token and closes the extension's socket.
async fn unpair(State(w): State<Workspace>) -> Result<Json<Value>, ApiError> {
    {
        let db = w.history.db()?;
        pairing::unpair(&db).map_err(StoreError::from)?;
        w.browser_boxes.chrome.invalidate_pairing();
        w.browser_boxes.chrome.kick();
    }
    super::endpoint::revoke_all(&w.browser_boxes.chrome);
    eprintln!("Browser Box: Chrome unpaired");
    Ok(Json(status_of(&w)?))
}
