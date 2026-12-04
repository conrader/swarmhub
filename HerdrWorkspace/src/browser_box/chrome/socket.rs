//! The extension's WebSocket. `main::local_browser` lets it through without the workspace token only from the
//! pinned extension Origin on an allowed Host; here it authenticates by its first message: a paired token
//! (`hello`), or a one-time code that the person then allows in the app (`pair`). Tokens and codes are never
//! logged.

use super::{CODE_INVALID, EXTENSION_ID, Link, group_title, pairing};
use crate::Workspace;
use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

/// The most one frame or message may carry.
const MESSAGE_LIMIT: usize = 4 * 1024 * 1024;
const FIRST_MESSAGE: Duration = Duration::from_secs(10);
/// The extension pings every 20 s; a socket silent this long is closed (a sleeping Mac).
const SILENCE: Duration = Duration::from_secs(60);
const MAC_CHARS: usize = 64;

pub(crate) const NOT_PAIRED: &str =
    "This Chrome is not paired with this server any more. Pair it again in the SwarmHub app.";
pub(crate) const DENIED: &str = "The pairing was not allowed in the SwarmHub app.";
const BAD_FIRST: &str = "The extension must say hello or pair first.";
const BAD_MAC: &str = "The Mac's name must be 1 to 64 characters.";
const NOT_SAVED: &str = "The pairing could not be saved on this server.";

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum First {
    Hello {
        token: String,
        #[allow(dead_code)]
        #[serde(default)]
        version: String,
    },
    Pair {
        code: String,
        mac: String,
    },
}

pub(super) async fn upgrade(
    State(w): State<Workspace>,
    headers: HeaderMap,
    websocket: WebSocketUpgrade,
) -> Response {
    // `local_browser` already checked this; the route never relies on that alone.
    let pinned = format!("chrome-extension://{EXTENSION_ID}");
    if headers
        .get(header::ORIGIN)
        .is_none_or(|origin| origin.as_bytes() != pinned.as_bytes())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    websocket
        .max_message_size(MESSAGE_LIMIT)
        .max_frame_size(MESSAGE_LIMIT)
        .on_upgrade(move |socket| session(w, socket))
}

/// The holder's id and name, if any bot has the browser.
fn holder(w: &Workspace) -> Option<(String, String)> {
    let db = w.history.db().ok()?;
    crate::browser_box::holder(&db, crate::browser_box::data(w))
        .ok()
        .flatten()
        .map(|bot| (bot.id, bot.name))
}

async fn send(socket: &mut WebSocket, message: Value) -> bool {
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .is_ok()
}

async fn refuse(mut socket: WebSocket, reason: &str) {
    let _ = send(&mut socket, json!({"type":"refused","reason":reason})).await;
    let _ = socket.send(Message::Close(None)).await;
}

/// The next text message; None when the socket closes.
async fn next_text(socket: &mut WebSocket) -> Option<String> {
    loop {
        match socket.recv().await? {
            Ok(Message::Text(text)) => return Some(text.to_string()),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

async fn session(w: Workspace, mut socket: WebSocket) {
    let link = w.browser_boxes.chrome.clone();
    let Ok(Some(first)) = tokio::time::timeout(FIRST_MESSAGE, next_text(&mut socket)).await else {
        let _ = socket.send(Message::Close(None)).await;
        return;
    };
    let Ok(first) = serde_json::from_str::<First>(&first) else {
        return refuse(socket, BAD_FIRST).await;
    };
    match first {
        First::Hello { token, .. } => {
            let paired = w
                .history
                .db()
                .ok()
                .and_then(|db| pairing::check(&db, &token).ok().flatten());
            drop(token);
            if paired.is_none() {
                return refuse(socket, NOT_PAIRED).await;
            }
            let Some((_, name)) = holder(&w) else {
                return refuse(socket, &crate::browser_box::not_holder(None)).await;
            };
            run(
                link,
                socket,
                json!({"type":"welcome","bot":name,"group":group_title(&name)}),
            )
            .await;
        }
        First::Pair { code, mac } => {
            let mac = mac.trim().to_owned();
            if mac.is_empty()
                || mac.chars().count() > MAC_CHARS
                || mac.chars().any(char::is_control)
            {
                return refuse(socket, BAD_MAC).await;
            }
            let Some((id, name)) = holder(&w) else {
                return refuse(socket, &crate::browser_box::not_holder(None)).await;
            };
            let now = crate::history::now();
            let Some(expiry) = link.codes.take_expiry(&code, now) else {
                return refuse(socket, CODE_INVALID).await;
            };
            drop(code);
            let (request, answer) = link.request_pairing(&mac, &name);
            if !send(&mut socket, json!({"type":"waiting"})).await {
                return link.cancel_pairing(&request);
            }
            let wait = Duration::from_millis(u64::try_from(expiry - now).unwrap_or(0));
            let allowed = tokio::select! {
                answer = tokio::time::timeout(wait, answer) => match answer {
                    Ok(Ok(allowed)) => allowed,
                    // A newer request replaced this one.
                    Ok(Err(_)) => false,
                    Err(_) => {
                        link.cancel_pairing(&request);
                        return refuse(socket, CODE_INVALID).await;
                    }
                },
                // Anything the extension says while it waits is ignored; it may only go away.
                () = async { while next_text(&mut socket).await.is_some() {} } => {
                    return link.cancel_pairing(&request);
                }
            };
            if !allowed {
                return refuse(socket, DENIED).await;
            }
            // Pairing again revokes the older token; `run` closes the older socket.
            let token = match w
                .history
                .db()
                .map_err(|_| ())
                .and_then(|db| pairing::pair(&db, &mac, &id).map_err(|_| ()))
            {
                Ok(token) => token,
                Err(()) => return refuse(socket, NOT_SAVED).await,
            };
            eprintln!("Browser Box: Chrome on {mac} paired with {name}");
            run(
                link,
                socket,
                json!({"type":"paired","token":token,"bot":name,"group":group_title(&name)}),
            )
            .await;
        }
    }
}

/// The authenticated session: calls out, answers and events in, closed when the extension goes silent, when
/// a newer socket takes over, or on unpair.
async fn run(link: Arc<Link>, mut socket: WebSocket, hello: Value) {
    let (generation, mut out) = link.connect();
    if !send(&mut socket, hello).await {
        return link.ended(generation);
    }
    let mut deadline = Instant::now() + SILENCE;
    loop {
        tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => {
                    deadline = Instant::now() + SILENCE;
                    if let Ok(message) = serde_json::from_str::<Value>(&text) {
                        link.receive(generation, message);
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => deadline = Instant::now() + SILENCE,
            },
            line = out.recv() => match line {
                Some(line) => {
                    if socket.send(Message::Text(line.into())).await.is_err() {
                        break;
                    }
                }
                None => {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            },
            () = tokio::time::sleep_until(deadline) => {
                let _ = socket.send(Message::Close(None)).await;
                break;
            }
        }
    }
    link.ended(generation);
}
