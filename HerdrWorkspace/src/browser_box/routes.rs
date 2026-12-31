//! Watching a bot's browser box and taking it over from the workspace. The socket itself is the
//! desktop relay's (`desktop::upgrade` with a box ticket).

use super::{FilesError, keys, runtime::Kind, settings};
use crate::{ApiError, Workspace, desktop};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    control: bool,
    #[serde(default)]
    existing_only: bool,
    #[serde(default)]
    protocol: super::StreamProtocol,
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
        .route(
            "/api/browser-boxes/{bot}/webauthn/iphone/start",
            post(start_iphone_webauthn),
        )
        .route(
            "/api/browser-boxes/{bot}/webauthn/iphone/status",
            get(iphone_webauthn_status),
        )
        .route(
            "/api/browser-boxes/{bot}/webauthn/iphone/complete",
            post(complete_iphone_webauthn),
        )
        .route(
            "/api/browser-boxes/{bot}/webauthn/iphone/cancel",
            post(cancel_iphone_webauthn),
        )
        .route("/api/bots/{bot}/browser-box/keys", get(list_keys))
        .route(
            "/api/bots/{bot}/browser-box/passkeys/{cred_id}",
            delete(delete_passkey),
        )
        .route("/api/bots/{bot}/browser-box/totp", post(add_totp))
        .route(
            "/api/bots/{bot}/browser-box/totp/{totp_id}",
            delete(delete_totp),
        )
        .route(
            "/api/bots/{bot}/browser-box/totp/{totp_id}/code",
            get(totp_code),
        )
        .route(
            "/api/bots/{bot}/browser-box/totp/{totp_id}/type",
            post(type_totp),
        )
        .route("/api/browser-box", get(server_status).post(server_set))
        .route("/api/browser-box/install", post(install))
        .route("/api/browser-box/bot", get(holder).post(give))
        .route("/api/browser-box/release-handoff", post(release_handoff))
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

/// Adds `waiting_for_person`: active non-expired hold summary (or `null`) for the current holder bot.
fn with_waiting_for_person(w: &Workspace, mut value: serde_json::Value) -> serde_json::Value {
    let bot_id = value.get("bot").and_then(serde_json::Value::as_str).map(str::to_owned);
    let summary = bot_id.and_then(|bot| {
        let wait = super::cleanup::handoff(super::data(w), &bot).ok().flatten()?;
        let key = desktop::Screen::Box { bot: bot.clone() }.key();
        if !desktop::controlled(&key)
            && (wait.is_expired(crate::history::now())
                || desktop::handback_seq(&key) > wait.handback_seq
                || w.browser_boxes.asked(&bot, wait.since_ms).1)
        {
            return None;
        }
        Some(json!({
            "since_ms": wait.since_ms,
            "expires_at_ms": wait.expires_at_ms(),
            "reason": wait.reason,
            "tab_index": wait.tab_index,
        }))
    });
    if let Some(fields) = value.as_object_mut() {
        fields.insert("waiting_for_person".into(), summary.unwrap_or(serde_json::Value::Null));
    }
    value
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ReleaseHandoff {
    bot: Option<String>,
}

/// Releases any stored `WaitingForPerson` handoff (and cancels any page watch) for `bot`
/// (or the current Browser Box holder bot when omitted), returning `{"released": true/false}`.
async fn release_handoff(
    State(w): State<Workspace>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let input = if body.iter().all(u8::is_ascii_whitespace) {
        ReleaseHandoff::default()
    } else {
        match serde_json::from_slice::<ReleaseHandoff>(&body) {
            Ok(parsed) => parsed,
            Err(_) => {
                return Ok((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"error": "Invalid release-handoff request body."})),
                )
                    .into_response());
            }
        }
    };
    let bot = match input.bot {
        Some(bot) => Some(known(&w, &bot)?),
        None => super::holder(&*w.history.db()?, super::data(&w))
            .map_err(crate::history::StoreError::from)?
            .map(|bot| bot.id),
    };
    let Some(bot) = bot else {
        return Ok(Json(json!({"released": false})).into_response());
    };
    match w.browser_boxes.release_handoff(super::data(&w), &bot).await {
        Ok(released) => Ok(Json(json!({"released": released})).into_response()),
        Err(why) => Ok((StatusCode::CONFLICT, Json(json!({"error": why}))).into_response()),
    }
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
    daemon: Option<String>,
}

/// Whether the browser box is on for this server, and what it would run on (`service browser status`).
async fn server_status(State(w): State<Workspace>) -> Json<serde_json::Value> {
    let status = super::setup::status(super::data(&w), &w.browser_boxes.folders(), w.browser_boxes.image()).await;
    Json(whole(&w, status).await)
}

/// A setup status with what only the bridge knows: the install job, who has the browser, and what waits for the person.
async fn whole(w: &Workspace, status: serde_json::Value) -> serde_json::Value {
    let boxes = &w.browser_boxes;
    let status = super::install::with_install(
        &boxes.host, &boxes.job, super::data(w), &boxes.folders(), boxes.image(), status,
    ).await;
    with_waiting_for_person(w, with_holder(w, status))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nothing {}

/// Installs what Browser Box needs on a Mac, starts it and turns the box on, as a job of the server that goes on
/// without this request. A second request gets the job that runs. Like the switch, it is the person's: a bot has no
/// access token.
async fn install(State(w): State<Workspace>, Json(Nothing {}): Json<Nothing>) -> Response {
    let conflict = |why: String| (StatusCode::CONFLICT, Json(json!({"error": why}))).into_response();
    let boxes = &w.browser_boxes;
    if !boxes.job.setting_up() {
        if let Some(why) = super::install::refusal(&boxes.host, super::data(&w), &boxes.folders()).await {
            return conflict(why);
        }
        match boxes.job.begin(true) {
            Some(run) => {
                run.step("download");
                drop(set_up(&w, run, None, true));
            }
            None if boxes.job.setting_up() => {} // Another request was first.
            None => return conflict(super::install::BUSY.into()),
        }
    }
    (StatusCode::ACCEPTED, server_status(State(w)).await).into_response()
}

/// Runs the job on its own, so that it survives the app closing.
fn set_up(
    w: &Workspace, run: super::install::Run, daemon: Option<String>, install: bool,
) -> tokio::task::JoinHandle<Result<serde_json::Value, String>> {
    let w = w.clone();
    tokio::spawn(async move {
        let boxes = &w.browser_boxes;
        let approval = daemon.as_deref().map_or(super::setup::RootfulApproval::None, super::setup::RootfulApproval::Status);
        let order = super::install::Order { approval, requested: None, install };
        let on = super::install::turn_on(
            &boxes.host, &run, (super::data(&w), &boxes.folders(), boxes.image()), order, &mut |_| {},
        ).await;
        run.finish(on.as_ref().err().map(String::as_str));
        on
    })
}

/// Turns the box on (the same refusals as `service browser enable`, as a 409) or off.
async fn server_set(State(w): State<Workspace>, Json(turn): Json<Turn>) -> Response {
    let (data, folders, image) = (super::data(&w), w.browser_boxes.folders(), w.browser_boxes.image());
    let done = if turn.enabled {
        let daemon = match (turn.allow_rootful, turn.daemon) {
            (true, Some(daemon)) => Some(daemon),
            (false, None) => None,
            _ => return (StatusCode::CONFLICT, Json(json!({
                "error": "Refresh Browser Box settings and confirm the current Docker daemon."
            }))).into_response(),
        };
        match w.browser_boxes.job.begin(true) {
            Some(run) => set_up(&w, run, daemon, false).await
                .unwrap_or_else(|_| Err("Setting up Browser Box was interrupted. Try again.".into())),
            None => Err(super::install::BUSY.into()),
        }
    } else if w.browser_boxes.job.setting_up() {
        Err(super::install::BUSY.into())
    } else {
        let done = super::setup::disable_with(data, &folders, image, || {
            w.browser_boxes.chrome.invalidate_pairing();
            w.browser_boxes.chrome.kick();
            super::chrome::endpoint::revoke_all(&w.browser_boxes.chrome);
        }).await;
        // Drops the records of boxes the runtime just stopped.
        w.browser_boxes.sweep(data).await;
        w.browser_boxes.job.forget();
        match super::setup::rest(data, false).await {
            Ok(()) => done,
            Err(why) => done.and(Err(why)),
        }
    };
    match done {
        Ok(mut value) => {
            if let Some(fields) = value.as_object_mut() {
                fields.remove("did");
            }
            Json(whole(&w, value).await).into_response()
        }
        Err(why) => (StatusCode::CONFLICT, Json(json!({"error":why}))).into_response(),
    }
}

/// The registered bot with this id (in lowercase, as the bots' routes take it), or 404.
pub(crate) fn known(w: &Workspace, bot: &str) -> Result<String, ApiError> {
    let id = bot.to_ascii_lowercase();
    // A read of its own: a status, a ticket and the screen's socket each ask, and none may wait for the journal's writer.
    let db = w.history.reader().map_err(crate::history::StoreError::from)?;
    match crate::bots::one(&db, &id) {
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
    let mut answer = json!({
        "state": super::state(&w, &bot),
        "runtime": runtime,
        "streams": super::advertised_streams(),
    });
    if answer["state"] == "running" { answer["can_resume"] = json!(true); }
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
    if open.protocol == super::StreamProtocol::H264 && !super::h264_enabled() {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({"error": "H.264 stream is disabled on this server."})),
        )
            .into_response());
    }
    let was_running = super::state(&w, &bot) == "running";
    let started = std::time::Instant::now();
    let handback = desktop::handback_seq(&desktop::Screen::Box { bot: bot.clone() }.key());
    let door = match super::prepare_screen(&w, &bot, open.existing_only).await {
        Ok(door) => door,
        Err(why) => {
            if was_running {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let watchdog = w.history.bots_cache().live_watchdog();
                if elapsed_ms > watchdog.browser_box_hang_warn_ms() {
                    watchdog.record_browser_box_hang(&bot, "ticket", elapsed_ms);
                }
            }
            return Ok((StatusCode::CONFLICT, Json(json!({"error":why}))).into_response());
        }
    };
    if was_running {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let watchdog = w.history.bots_cache().live_watchdog();
        if elapsed_ms > watchdog.browser_box_hang_warn_ms() {
            watchdog.record_browser_box_hang(&bot, "ticket", elapsed_ms);
        }
    }
    let path = desktop::issue(
        desktop::Target::Box {
            bot,
            door,
            handback,
            protocol: open.protocol,
        },
        open.control,
    )?;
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
            "state": super::state(&w, &bot),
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

#[derive(Deserialize)]
#[serde(untagged)]
enum AddTotpInput {
    Uri {
        uri: String,
    },
    Manual {
        #[serde(default)]
        issuer: String,
        #[serde(default)]
        account: String,
        secret: String,
        digits: Option<u32>,
        period: Option<u64>,
        algorithm: Option<String>,
    },
}

async fn list_keys(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    Ok(match keys::list_views(super::data(&w), &bot) {
        Ok(views) => Json(views).into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, Json(json!({"error": why}))).into_response(),
    })
}

async fn delete_passkey(
    State(w): State<Workspace>,
    Path((bot, cred_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    Ok(match keys::delete_passkey(super::data(&w), &bot, &cred_id) {
        Ok(Some(stored_id)) => {
            w.browser_boxes.remove_live_passkey(&bot, &stored_id);
            Json(json!({"deleted": true})).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "That passkey was not found."})),
        )
            .into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, Json(json!({"error": why}))).into_response(),
    })
}

/// Adds a 2FA (TOTP) key from `otpauth://totp/...` or manual fields. Body is read as `Bytes` so
/// parse errors never echo the secret back.
async fn add_totp(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    let refuse = |why: &str| (StatusCode::BAD_REQUEST, Json(json!({"error": why}))).into_response();
    let Ok(input) = serde_json::from_slice::<AddTotpInput>(&body) else {
        return Ok(refuse("The 2FA key request could not be read."));
    };
    drop(body);
    let draft = match input {
        AddTotpInput::Uri { uri } => match keys::parse_otpauth_totp(&uri) {
            Ok(d) => d,
            Err(why) => return Ok(refuse(&why)),
        },
        AddTotpInput::Manual {
            issuer,
            account,
            secret,
            digits,
            period,
            algorithm,
        } => {
            let alg = match algorithm.as_deref() {
                Some(raw) => match keys::TotpAlgorithm::parse(raw) {
                    Ok(a) => a,
                    Err(why) => return Ok(refuse(&why)),
                },
                None => keys::TotpAlgorithm::Sha1,
            };
            keys::TotpDraft {
                issuer,
                account,
                secret,
                digits: digits.unwrap_or(6),
                period: period.unwrap_or(30),
                algorithm: alg,
            }
        }
    };
    Ok(match keys::add_totp(super::data(&w), &bot, draft) {
        Ok(view) => Json(view).into_response(),
        Err(why) => refuse(&why),
    })
}

async fn delete_totp(
    State(w): State<Workspace>,
    Path((bot, totp_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    Ok(match keys::delete_totp(super::data(&w), &bot, &totp_id) {
        Ok(true) => Json(json!({"deleted": true})).into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "That 2FA key was not found."})),
        )
            .into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, Json(json!({"error": why}))).into_response(),
    })
}

async fn totp_code(
    State(w): State<Workspace>,
    Path((bot, totp_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    Ok(match keys::get_totp_code(super::data(&w), &bot, &totp_id) {
        Ok(Some(code)) => Json(code).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "That 2FA key was not found."})),
        )
            .into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, Json(json!({"error": why}))).into_response(),
    })
}

async fn type_totp(
    State(w): State<Workspace>,
    Path((bot, totp_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    let code = match keys::get_totp_code(super::data(&w), &bot, &totp_id) {
        Ok(Some(code)) => code,
        Ok(None) => {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(json!({"error": "That 2FA key was not found."})),
            )
                .into_response());
        }
        Err(why) => {
            return Ok((StatusCode::BAD_REQUEST, Json(json!({"error": why}))).into_response());
        }
    };
    Ok(match w.browser_boxes.type_totp(&bot, code.code).await {
        Ok(()) => Json(json!({"typed": true, "secondsRemaining": code.seconds_remaining})).into_response(),
        Err(why) => (StatusCode::CONFLICT, Json(json!({"error": why}))).into_response(),
    })
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct StartIphoneWebAuthnBody {
    ttl_secs: Option<u64>,
}

fn deserialize_request_id<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawId {
        Int(i64),
        Str(String),
    }
    match RawId::deserialize(deserializer)? {
        RawId::Int(v) => Ok(v),
        RawId::Str(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| serde::de::Error::custom("invalid request_id")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompleteIphoneWebAuthnBody {
    ceremony_id: String,
    #[serde(deserialize_with = "deserialize_request_id")]
    request_id: i64,
    response_json: Option<String>,
    error: Option<keys::IphoneWebAuthnError>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct CancelIphoneWebAuthnBody {
    ceremony_id: Option<String>,
}

async fn start_iphone_webauthn(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    let input = if body.iter().all(u8::is_ascii_whitespace) {
        StartIphoneWebAuthnBody::default()
    } else {
        match serde_json::from_slice::<StartIphoneWebAuthnBody>(&body) {
            Ok(parsed) => parsed,
            Err(_) => {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "Invalid WebAuthn iPhone start request."})),
                )
                    .into_response());
            }
        }
    };
    Ok(match w.browser_boxes.start_iphone_webauthn(&bot, input.ttl_secs).await {
        Ok(started) => Json(started).into_response(),
        Err(fail) => (
            StatusCode::CONFLICT,
            Json(json!({"error": fail.message, "state": fail.state})),
        )
            .into_response(),
    })
}

async fn iphone_webauthn_status(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    let status = w.browser_boxes.iphone_webauthn_status(&bot).await;
    Ok(Json(status).into_response())
}

/// Completes a pending iPhone WebAuthn request. Reads body as `Bytes` so parse errors never
/// echo assertion signatures or authenticator data.
async fn complete_iphone_webauthn(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    let bad = |why: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": why})),
        )
            .into_response()
    };
    let Ok(input) = serde_json::from_slice::<CompleteIphoneWebAuthnBody>(&body) else {
        return Ok(bad("The WebAuthn completion request could not be read."));
    };
    drop(body);
    if input.ceremony_id.trim().is_empty() {
        return Ok(bad("ceremony_id is required."));
    }
    let payload = match (input.response_json, input.error) {
        (Some(rj), None) => {
            if rj.trim().is_empty() {
                return Ok(bad("response_json cannot be empty."));
            }
            match serde_json::from_str::<serde_json::Value>(&rj) {
                Ok(serde_json::Value::Object(_)) => keys::IphoneCompletePayload::ResponseJson(rj),
                _ => return Ok(bad("response_json must be a JSON object.")),
            }
        }
        (None, Some(err)) => {
            if err.name.trim().is_empty() {
                return Ok(bad("error.name is required."));
            }
            keys::IphoneCompletePayload::Error(err)
        }
        (Some(_), Some(_)) => {
            return Ok(bad("Provide either response_json or error, not both."));
        }
        (None, None) => {
            return Ok(bad("Provide either response_json or error."));
        }
    };
    Ok(match w
        .browser_boxes
        .complete_iphone_webauthn(&bot, input.ceremony_id, input.request_id, payload)
        .await
    {
        Ok(state) => Json(json!({"ok": true, "state": state})).into_response(),
        Err(fail) => (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "state": fail.state, "error": fail.message})),
        )
            .into_response(),
    })
}

async fn cancel_iphone_webauthn(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let bot = known(&w, &bot)?;
    let input = if body.iter().all(u8::is_ascii_whitespace) {
        CancelIphoneWebAuthnBody::default()
    } else {
        match serde_json::from_slice::<CancelIphoneWebAuthnBody>(&body) {
            Ok(parsed) => parsed,
            Err(_) => {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    Json(json!({"ok": false, "error": "Invalid WebAuthn cancel request."})),
                )
                    .into_response());
            }
        }
    };
    Ok(match w
        .browser_boxes
        .cancel_iphone_webauthn(&bot, input.ceremony_id)
        .await
    {
        Ok(state) => Json(json!({"ok": true, "state": state})).into_response(),
        Err(fail) => (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "state": fail.state, "error": fail.message})),
        )
            .into_response(),
    })
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod tests;
