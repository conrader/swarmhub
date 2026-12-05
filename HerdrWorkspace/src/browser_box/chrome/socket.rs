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
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};

/// The most one frame or message may carry.
const MESSAGE_LIMIT: usize = 4 * 1024 * 1024;
/// The most a first message (`hello` or `pair`) may carry.
const FIRST_LIMIT: usize = 4 * 1024;
const FIRST_MESSAGE: Duration = Duration::from_secs(10);
/// The extension pings every 20 s; a socket silent this long is closed (a sleeping Mac).
const SILENCE: Duration = Duration::from_secs(60);
const MAC_CHARS: usize = 64;
const USER_AGENT_CHARS: usize = 512;

pub(crate) const NOT_PAIRED: &str =
    "This Chrome is not paired with this server any more. Pair it again in the SwarmHub app.";
pub(crate) const DENIED: &str = "The pairing was not allowed in the SwarmHub app.";
const BAD_FIRST: &str = "The extension must say hello or pair first.";
const BAD_MAC: &str = "The Mac's name must be 1 to 64 characters.";
const DISABLED: &str = "The browser is disabled on this server.";
const NOT_SAVED: &str = "The pairing could not be saved on this server.";
const HOLDER_CHANGED: &str =
    "The browser moved to another bot while the pairing waited. Pair again in the SwarmHub app.";
const UNAVAILABLE: &str = "The server could not check this Chrome right now. It will try again.";

/// The machine code of a refusal (`code` in the refused frame). The extension forgets its token only on
/// `not_paired` and `holder_changed` (`FORGET_TOKEN` in link.js); on any other code it keeps the token and tries
/// again later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Code {
    /// The token is unknown or revoked.
    NotPaired,
    /// No bot has the browser.
    NoHolder,
    /// The first message was not a well-formed hello or pair.
    BadFirst,
    /// The server could not read or write its store; try again later.
    Unavailable,
    /// The pairing code is used, expired or unknown.
    CodeInvalid,
    /// The person denied the pairing, or a newer one replaced it.
    Denied,
    /// The holder changed while the pairing waited, or the token was paired for a bot that no longer holds the
    /// browser (Konrad's Allow was for that bot).
    HolderChanged,
}

impl Code {
    fn as_str(self) -> &'static str {
        match self {
            Code::NotPaired => "not_paired",
            Code::NoHolder => "no_holder",
            Code::BadFirst => "bad_first",
            Code::Unavailable => "unavailable",
            Code::CodeInvalid => "code_invalid",
            Code::Denied => "denied",
            Code::HolderChanged => "holder_changed",
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum First {
    Hello {
        token: String,
        #[allow(dead_code)]
        #[serde(default)]
        version: String,
        /// Chrome's `navigator.userAgent`, for the CDP endpoint's `Browser.getVersion`.
        #[serde(default, rename = "userAgent")]
        user_agent: Option<String>,
    },
    Pair {
        code: String,
        mac: String,
        holder: Option<ExpectedHolder>,
        #[serde(default, rename = "userAgent")]
        user_agent: Option<String>,
    },
}

#[derive(Deserialize)]
struct ExpectedHolder {
    bot: String,
    name: String,
}

/// The user agent as the extension said it, when it is plausible: 1 to 512 characters, no control characters.
fn user_agent(said: Option<String>) -> Option<String> {
    said.map(|agent| agent.trim().to_owned()).filter(|agent| {
        !agent.is_empty()
            && agent.chars().count() <= USER_AGENT_CHARS
            && !agent.chars().any(char::is_control)
    })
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
    // Sockets that have not authenticated yet are few at a time: the route is reachable from the public
    // address, and a spoofed Origin is easy outside a browser.
    let Ok(permit) = w
        .browser_boxes
        .chrome
        .handshakes
        .clone()
        .try_acquire_owned()
    else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    websocket
        .max_message_size(MESSAGE_LIMIT)
        .max_frame_size(MESSAGE_LIMIT)
        .on_upgrade(move |socket| session(w, socket, permit))
}

/// The holder's id and name, if any bot has the browser; Err when the store cannot be read.
fn holder(w: &Workspace) -> Result<Option<(String, String)>, ()> {
    let db = w.history.db().map_err(|_| ())?;
    crate::browser_box::holder(&db, crate::browser_box::data(w))
        .map(|bot| bot.map(|bot| (bot.id, bot.name)))
        .map_err(|_| ())
}

/// The holder, or the refusal to send: `no_holder` when no bot has the browser, `unavailable` on a store error.
fn holder_or_refusal(w: &Workspace) -> Result<(String, String), (Code, String)> {
    match holder(w) {
        Ok(Some(holder)) => Ok(holder),
        Ok(None) => Err((Code::NoHolder, crate::browser_box::not_holder(None))),
        Err(()) => Err((Code::Unavailable, UNAVAILABLE.to_owned())),
    }
}

/// Why a token paired for another bot is refused; the bot is named when it is still known.
fn paired_elsewhere(w: &Workspace, paired: &str, holder: &str) -> String {
    let old = w
        .history
        .db()
        .ok()
        .and_then(|db| crate::bots::one(&db, paired).ok().flatten())
        .map_or_else(|| "another bot".to_owned(), |bot| bot.name);
    format!("Chrome was paired for {old}; pair it again for {holder}.")
}

async fn send(socket: &mut WebSocket, message: Value) -> bool {
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .is_ok()
}

async fn refuse(mut socket: WebSocket, code: Code, reason: &str) {
    let _ = send(
        &mut socket,
        json!({"type":"refused","code":code.as_str(),"reason":reason}),
    )
    .await;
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

/// `permit` counts this socket among those not authenticated yet; it is let go at `welcome` or `waiting`.
async fn session(w: Workspace, mut socket: WebSocket, permit: OwnedSemaphorePermit) {
    let link = w.browser_boxes.chrome.clone();
    let Ok(Some(first)) = tokio::time::timeout(FIRST_MESSAGE, next_text(&mut socket)).await else {
        let _ = socket.send(Message::Close(None)).await;
        return;
    };
    if first.len() > FIRST_LIMIT {
        return refuse(socket, Code::BadFirst, BAD_FIRST).await;
    }
    let Ok(first) = serde_json::from_str::<First>(&first) else {
        return refuse(socket, Code::BadFirst, BAD_FIRST).await;
    };
    match first {
        First::Hello {
            token,
            user_agent: agent,
            ..
        } => {
            // Only a token the store does not know is "not paired"; a store error is not.
            let paired = w
                .history
                .db()
                .map_err(|_| ())
                .and_then(|db| pairing::check(&db, &token).map_err(|_| ()));
            drop(token);
            let paired = match paired {
                Ok(Some(paired)) => paired,
                Ok(None) => return refuse(socket, Code::NotPaired, NOT_PAIRED).await,
                Err(()) => return refuse(socket, Code::Unavailable, UNAVAILABLE).await,
            };
            let (id, name) = match holder_or_refusal(&w) {
                Ok(holder) => holder,
                Err((code, reason)) => return refuse(socket, code, &reason).await,
            };
            // Konrad allowed Chrome for one bot: another holder needs his Allow again.
            if paired.bot != id {
                let reason = paired_elsewhere(&w, &paired.bot, &name);
                return refuse(socket, Code::HolderChanged, &reason).await;
            }
            drop(permit);
            let (sink, stream) = socket.split();
            run(
                link,
                stream,
                sink,
                json!({"type":"welcome","bot":name,"group":group_title(&name)}),
                user_agent(agent),
            )
            .await;
        }
        First::Pair {
            code,
            mac,
            holder,
            user_agent: agent,
        } => {
            let mac = mac.trim().to_owned();
            if mac.is_empty()
                || mac.chars().count() > MAC_CHARS
                || mac.chars().any(char::is_control)
            {
                return refuse(socket, Code::BadFirst, BAD_MAC).await;
            }
            let WaitingPairing { name, receipt, expiry, request, answer } =
                match begin_pairing(&w, &code, &mac, holder.as_ref()).await {
                    Ok(pairing) => pairing,
                    Err((code, reason)) => return refuse(socket, code, &reason).await,
                };
            drop(code);
            if !send(&mut socket, json!({"type":"waiting","bot":name})).await {
                return link.cancel_pairing(&request);
            }
            drop(permit);
            let wait = Duration::from_millis(u64::try_from(expiry - crate::history::now()).unwrap_or(0));
            let allowed = tokio::select! {
                answer = tokio::time::timeout(wait, answer) => match answer {
                    Ok(Ok(allowed)) => allowed,
                    // A newer request replaced this one.
                    Ok(Err(_)) => false,
                    Err(_) => {
                        link.cancel_pairing(&request);
                        return refuse(socket, Code::CodeInvalid, CODE_INVALID).await;
                    }
                },
                // Anything the extension says while it waits is ignored; it may only go away.
                () = async { while next_text(&mut socket).await.is_some() {} } => {
                    return link.cancel_pairing(&request);
                }
            };
            if !allowed {
                return refuse(socket, Code::Denied, DENIED).await;
            }
            let token = match finish_pairing(&w, &receipt, &mac).await {
                Ok(token) => token,
                Err((code, reason)) => return refuse(socket, code, &reason).await,
            };
            eprintln!("Browser Box: Chrome on {mac} paired with {name}");
            let (sink, stream) = socket.split();
            run(
                link,
                stream,
                sink,
                json!({"type":"paired","token":token,"bot":name,"group":group_title(&name)}),
                user_agent(agent),
            )
            .await;
        }
    }
}

type Refusal = (Code, String);

struct WaitingPairing {
    name: String,
    receipt: String,
    expiry: i64,
    request: String,
    answer: tokio::sync::oneshot::Receiver<bool>,
}

async fn begin_pairing(
    w: &Workspace,
    code: &str,
    mac: &str,
    expected: Option<&ExpectedHolder>,
) -> Result<WaitingPairing, Refusal> {
    let unavailable = || (Code::Unavailable, UNAVAILABLE.to_owned());
    let data = crate::browser_box::data(w);
    let _setup = crate::browser_box::setup::lifecycle_guard(data, false)
        .await
        .map_err(|_| unavailable())?;
    if !crate::browser_box::enabled(data) {
        return Err((Code::Unavailable, DISABLED.to_owned()));
    }
    let db = w.history.db().map_err(|_| unavailable())?;
    let (scope, name) = pairing::scope(&db, data)
        .map_err(|_| unavailable())?
        .ok_or_else(|| (Code::NoHolder, crate::browser_box::not_holder(None)))?;
    if expected.is_some_and(|expected| expected.bot != scope.bot || expected.name != name) {
        return Err((Code::HolderChanged, HOLDER_CHANGED.to_owned()));
    }
    let link = &w.browser_boxes.chrome;
    let (receipt, expiry) = link.codes.take(code, crate::history::now(), &scope)
        .ok_or_else(|| (Code::CodeInvalid, CODE_INVALID.to_owned()))?;
    let (request, answer) = link.request_pairing(mac, &name);
    Ok(WaitingPairing { name, receipt, expiry, request, answer })
}

async fn finish_pairing(w: &Workspace, receipt: &str, mac: &str) -> Result<String, Refusal> {
    let unavailable = || (Code::Unavailable, UNAVAILABLE.to_owned());
    let data = crate::browser_box::data(w);
    let _setup = crate::browser_box::setup::lifecycle_guard(data, false)
        .await
        .map_err(|_| unavailable())?;
    let db = w.history.db().map_err(|_| unavailable())?;
    let changed = || (Code::HolderChanged, HOLDER_CHANGED.to_owned());
    let (scope, _) = pairing::scope(&db, data)
        .map_err(|_| unavailable())?
        .ok_or_else(changed)?;
    w.browser_boxes
        .chrome
        .codes
        .finish(receipt, crate::history::now(), &scope, || {
            if !crate::browser_box::enabled(data) {
                return Err((Code::Unavailable, DISABLED.to_owned()));
            }
            pairing::pair(&db, mac, &scope.bot)
                .map_err(|_| (Code::Unavailable, NOT_SAVED.to_owned()))
        })
        .ok_or_else(changed)?
}

/// The authenticated session: calls out, answers and events in, closed when the extension goes silent, when
/// a newer socket takes over, or on unpair. Generic over the socket's halves so a test can drive it in memory.
pub(super) async fn run<I, O>(
    link: Arc<Link>,
    mut incoming: I,
    mut outgoing: O,
    hello: Value,
    user_agent: Option<String>,
) where
    I: Stream<Item = Result<Message, axum::Error>> + Unpin,
    O: Sink<Message> + Unpin,
{
    let (generation, mut out) = link.connect(user_agent);
    if outgoing
        .send(Message::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return link.ended(generation);
    }
    let mut deadline = Instant::now() + SILENCE;
    loop {
        tokio::select! {
            message = incoming.next() => match message {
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
                    if outgoing.send(Message::Text(line.into())).await.is_err() {
                        break;
                    }
                }
                None => {
                    let _ = outgoing.send(Message::Close(None)).await;
                    break;
                }
            },
            () = tokio::time::sleep_until(deadline) => {
                let _ = outgoing.send(Message::Close(None)).await;
                break;
            }
        }
    }
    link.ended(generation);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_box::{chrome::routes_tests::rig, data, save, settings, setup};

    #[tokio::test]
    async fn approval_waits_for_disable_and_rechecks_enabled_before_saving() {
        let r = rig(&["ana"]).await;
        let data = data(&r.w);
        let receipt = grant_receipt(&r.w);
        let disable = setup::lifecycle_guard(data, true).await.unwrap();
        let finish = finish_pairing(&r.w, &receipt, "Mac");
        tokio::pin!(finish);
        assert!(futures_util::poll!(&mut finish).is_pending());

        // Reproduce the gap after the disabled setting is written but before grants are invalidated.
        let mut settings = settings(data);
        settings.enabled = false;
        save(data, &settings).unwrap();
        drop(disable);
        assert_eq!(finish.await, Err((Code::Unavailable, DISABLED.to_owned())));
        assert!(pairing::paired(&r.w.history.db().unwrap()).unwrap().is_none());
    }

    #[tokio::test]
    async fn cli_disable_invalidates_a_grant_even_after_the_browser_is_reenabled() {
        let r = rig(&["ana"]).await;
        let data = data(&r.w);
        let receipt = grant_receipt(&r.w);
        setup::disable(data, &[], r.w.browser_boxes.image()).await.unwrap();
        let mut settings = settings(data);
        settings.enabled = true;
        save(data, &settings).unwrap();

        assert!(finish_pairing(&r.w, &receipt, "Mac").await.is_err());
        assert!(pairing::paired(&r.w.history.db().unwrap()).unwrap().is_none());
    }

    fn grant_receipt(w: &Workspace) -> String {
        let db = w.history.db().unwrap();
        let (scope, _) = pairing::scope(&db, data(w)).unwrap().unwrap();
        let codes = &w.browser_boxes.chrome.codes;
        let now = crate::history::now();
        let (code, _) = codes.issue(now, scope.clone());
        codes.take(&code, now, &scope).unwrap().0
    }
}
