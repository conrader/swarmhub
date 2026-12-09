//! The extension's WebSocket. `main::local_browser` lets it through without the workspace token only from the
//! pinned extension Origin on an allowed Host; here it authenticates by its first message: a paired token
//! (`hello`), or a one-time code that the person then allows in the app (`pair`). Tokens and codes are never
//! logged.

use super::{CODE_INVALID, EXTENSION_ID, Link, group_title, pairing};
use crate::{
    Workspace,
    browser_box::{settings, settings_lock},
};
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
use std::{
    fs,
    future::{Future, poll_fn},
    path::Path,
    sync::Arc,
    task::Poll,
    time::Duration,
};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};

/// The most one frame or message may carry.
const MESSAGE_LIMIT: usize = 4 * 1024 * 1024;
/// The most a first message (`hello` or `pair`) may carry.
const FIRST_LIMIT: usize = 4 * 1024;
const FIRST_MESSAGE: Duration = Duration::from_secs(10);
/// The extension pings every 20 s; a socket silent this long is closed (a sleeping Mac).
const SILENCE: Duration = Duration::from_secs(60);
/// The CLI writes settings from another process, including when the socket is idle.
const SETTINGS_CHECK: Duration = Duration::from_millis(100);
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

/// Why a token paired for another bot is refused; the bot is named when it is still known.
fn paired_elsewhere(db: &rusqlite::Connection, paired: &str, holder: &str) -> String {
    let old = crate::bots::one(db, paired)
        .ok()
        .flatten()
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
            let active = match restore(&w, &token, user_agent(agent)).await {
                Ok(active) => active,
                Err((code, reason)) => return refuse(socket, code, &reason).await,
            };
            drop(token);
            drop(permit);
            let (sink, stream) = socket.split();
            run(link, stream, sink, active, crate::browser_box::data(&w), Some(&w.history)).await;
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
            let active = match finish_pairing(&w, &receipt, &mac, user_agent(agent)).await {
                Ok(active) => active,
                Err((code, reason)) => return refuse(socket, code, &reason).await,
            };
            eprintln!("Browser Box: Chrome on {mac} paired with {name}");
            let (sink, stream) = socket.split();
            run(link, stream, sink, active, crate::browser_box::data(&w), Some(&w.history)).await;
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

fn unavailable() -> Refusal {
    (Code::Unavailable, UNAVAILABLE.to_owned())
}

/// Order activation against both bridge and CLI disable. Take this before the history DB
/// and Link mutexes, and release it before the socket performs any network I/O.
async fn activation_guard(w: &Workspace) -> Result<(fs::File, u64), Refusal> {
    let data = crate::browser_box::data(w);
    let setup = crate::browser_box::setup::lifecycle_guard(data, false)
        .await
        .map_err(|_| unavailable())?;
    let set = settings(data);
    if !set.enabled {
        return Err((Code::Unavailable, DISABLED.to_owned()));
    }
    Ok((setup, set.pairing_revision))
}

pub(super) struct Active {
    hello: Value,
    generation: u64,
    out: tokio::sync::mpsc::UnboundedReceiver<String>,
    canceled: tokio::sync::oneshot::Receiver<()>,
    revision: u64,
}

impl Active {
    pub(super) fn new(link: &Link, hello: Value, user_agent: Option<String>, revision: u64) -> Self {
        let (generation, out, canceled) = link.connect(user_agent);
        Self { hello, generation, out, canceled, revision }
    }
}

async fn restore(w: &Workspace, token: &str, user_agent: Option<String>) -> Result<Active, Refusal> {
    let (_setup, revision) = activation_guard(w).await?;
    let db = w.history.db().map_err(|_| unavailable())?;
    // Only a token the store does not know is "not paired"; a store error is not.
    let paired = pairing::check(&db, token)
        .map_err(|_| unavailable())?
        .ok_or_else(|| (Code::NotPaired, NOT_PAIRED.to_owned()))?;
    let bot = crate::browser_box::holder(&db, crate::browser_box::data(w))
        .map_err(|_| unavailable())?
        .ok_or_else(|| (Code::NoHolder, crate::browser_box::not_holder(None)))?;
    // Konrad allowed Chrome for one bot: another holder needs his Allow again.
    if paired.bot != bot.id {
        return Err((Code::HolderChanged, paired_elsewhere(&db, &paired.bot, &bot.name)));
    }
    Ok(Active::new(
        &w.browser_boxes.chrome,
        json!({"type":"welcome","bot":bot.name,"group":group_title(&bot.name)}),
        user_agent,
        revision,
    ))
}

async fn finish_pairing(
    w: &Workspace,
    receipt: &str,
    mac: &str,
    user_agent: Option<String>,
) -> Result<Active, Refusal> {
    let (_setup, revision) = activation_guard(w).await?;
    let db = w.history.db().map_err(|_| unavailable())?;
    let changed = || (Code::HolderChanged, HOLDER_CHANGED.to_owned());
    let (scope, name) = pairing::scope(&db, crate::browser_box::data(w))
        .map_err(|_| unavailable())?
        .ok_or_else(changed)?;
    let link = &w.browser_boxes.chrome;
    link.codes
        .finish(receipt, crate::history::now(), &scope, || {
            let token = pairing::pair(&db, mac, &scope.bot)
                .map_err(|_| (Code::Unavailable, NOT_SAVED.to_owned()))?;
            Ok(Active::new(
                link,
                json!({"type":"paired","token":token,"bot":name,"group":group_title(&name)}),
                user_agent,
                revision,
            ))
        })
        .ok_or_else(changed)?
}

/// Polls a send only while its activation revision is current.
async fn send_active<O: Sink<Message> + Unpin>(
    outgoing: &mut O,
    frame: Message,
    data: &Path,
    revision: u64,
) -> bool {
    while_current(data, revision, outgoing.send(frame))
        .await
        .is_some_and(|sent| sent.is_ok())
}

/// Orders each poll with settings writes. Releases the shared lock before yielding,
/// including when a send is backpressured or a writer is holding the lock.
async fn while_current<F: Future>(data: &Path, revision: u64, operation: F) -> Option<F::Output> {
    tokio::pin!(operation);
    poll_fn(|cx| {
        let Ok(lock) = settings_lock(data) else {
            return Poll::Ready(None);
        };
        match lock.try_lock_shared() {
            Ok(()) if is_current(data, revision) => operation.as_mut().poll(cx).map(Some),
            // The session's settings timer also wakes this poll after writer contention.
            Err(fs::TryLockError::WouldBlock) => Poll::Pending,
            _ => Poll::Ready(None),
        }
    })
    .await
}

fn is_current(data: &Path, revision: u64) -> bool {
    let set = settings(data);
    set.enabled && set.pairing_revision == revision
}

/// The authenticated session: calls out, answers and events in. Revocation drops the transport
/// so a close frame cannot flush a partially buffered data frame.
pub(super) async fn run<I, O>(
    link: Arc<Link>,
    mut incoming: I,
    mut outgoing: O,
    active: Active,
    data: &Path,
    history: Option<&crate::history::History>,
) where
    I: Stream<Item = Result<Message, axum::Error>> + Unpin,
    O: Sink<Message> + Unpin,
{
    let Active {
        hello,
        generation,
        mut out,
        canceled,
        revision,
    } = active;
    let changed = async {
        let mut checks = tokio::time::interval(SETTINGS_CHECK);
        loop {
            checks.tick().await;
            if !is_current(data, revision) {
                break;
            }
        }
    };
    let session = async {
        if !send_active(&mut outgoing, Message::Text(hello.to_string().into()), data, revision).await {
            return;
        }
        let mut deadline = Instant::now() + SILENCE;
        loop {
            tokio::select! {
                message = incoming.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        deadline = Instant::now() + SILENCE;
                        if let Ok(message) = serde_json::from_str::<Value>(&text) {
                            let dispatched = while_current(data, revision, async {
                                link.receive(generation, message)
                            })
                            .await;
                            let Some(resumed) = dispatched else {
                                break;
                            };
                            if resumed
                                && let Some(history) = history
                            {
                                let history = history.clone();
                                let data_dir = data.to_path_buf();
                                let _ = tokio::task::spawn_blocking(move || {
                                    crate::browser_box::notify_holder(
                                        &history,
                                        &data_dir,
                                        None,
                                        super::CHROME_RESUME_NOTICE,
                                    );
                                })
                                .await;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => deadline = Instant::now() + SILENCE,
                },
                Some(line) = out.recv() => {
                    if !send_active(&mut outgoing, Message::Text(line.into()), data, revision).await {
                        break;
                    }
                },
                () = tokio::time::sleep_until(deadline) => {
                    let _ = outgoing.send(Message::Close(None)).await;
                    break;
                }
            }
        }
    };
    tokio::select! {
        biased;
        _ = canceled => {}
        _ = changed => {}
        () = session => {}
    }
    link.ended(generation);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_box::{chrome::routes_tests::rig, data, save, setup, update_settings};

    #[tokio::test]
    async fn approval_waits_for_disable_and_rechecks_enabled_before_saving() {
        let r = rig(&["ana"]).await;
        let data = data(&r.w);
        let receipt = grant_receipt(&r.w);
        let disable = setup::lifecycle_guard(data, true).await.unwrap();
        let finish = finish_pairing(&r.w, &receipt, "Mac", None);
        tokio::pin!(finish);
        assert!(futures_util::poll!(&mut finish).is_pending());

        // Reproduce the gap after the disabled setting is written but before grants are invalidated.
        let mut settings = settings(data);
        settings.enabled = false;
        save(data, &settings).unwrap();
        drop(disable);
        assert!(matches!(finish.await, Err((Code::Unavailable, reason)) if reason == DISABLED));
        assert!(!r.w.browser_boxes.chrome.status().connected);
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

        assert!(finish_pairing(&r.w, &receipt, "Mac", None).await.is_err());
        assert!(pairing::paired(&r.w.history.db().unwrap()).unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn stale_inbound_state_is_rejected_before_the_settings_watcher_runs() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path();
        let mut set = settings(data);
        set.enabled = true;
        save(data, &set).unwrap();

        let link = Arc::new(Link::default());
        let mut events = link.events();
        let active = Active::new(&link, json!({"type":"welcome"}), None, set.pairing_revision);
        let current = json!({"event":"state","paused":false,"attached":1});
        let stale = json!({"event":"state","paused":true,"attached":2});
        let incoming = futures_util::stream::iter([&current, &stale]).map(|event| {
            if event == &stale {
                // Commit disable and re-enable within the stream poll, immediately before
                // delivering the stale frame. The session's watcher cannot run in between.
                update_settings(data, |set| {
                    set.enabled = false;
                    set.pairing_revision += 1;
                    true
                })
                .unwrap();
                update_settings(data, |set| {
                    set.enabled = true;
                    true
                })
                .unwrap();
            }
            Ok(Message::Text(event.to_string().into()))
        });

        run(link.clone(), incoming, futures_util::sink::drain(), active, data, None).await;

        assert_eq!(events.try_recv().unwrap(), current);
        assert_eq!(events.try_recv().unwrap(), json!({"event":"gone"}));
        assert!(!link.status().connected);
    }

    #[tokio::test(start_paused = true)]
    async fn cli_disable_drops_a_backpressured_send_and_queued_frames() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path();
        let mut set = settings(data);
        set.enabled = true;
        save(data, &set).unwrap();

        let link = Arc::new(Link::default());
        let active = Active::new(&link, json!({"type":"welcome"}), None, set.pairing_revision);
        let (frames, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (blocked, backpressured) = tokio::sync::oneshot::channel();
        let outgoing = Box::pin(futures_util::sink::unfold(
            (frames, false, Some((blocked, released))),
            |(frames, welcomed, mut gate), frame| async move {
                if welcomed && let Some((blocked, released)) = gate.take() {
                    let _ = blocked.send(());
                    let _ = released.await;
                }
                frames.send(frame).map_err(|_| ())?;
                Ok::<_, ()>((frames, true, gate))
            },
        ));
        let session_link = link.clone();
        let session_data = data.to_owned();
        let session = tokio::spawn(async move {
            run(session_link, futures_util::stream::pending(), outgoing, active, &session_data, None).await;
        });

        assert!(matches!(received.recv().await, Some(Message::Text(_))));
        link.ask_unpause("Ana");
        backpressured.await.unwrap();
        link.ask_unpause("Ana");
        setup::disable(data, &[], "local/test").await.unwrap();
        let mut set = settings(data);
        set.enabled = true;
        save(data, &set).unwrap();
        let _ = release.send(());

        assert!(tokio::time::timeout(Duration::from_secs(1), received.recv())
            .await
            .expect("the disabled transport closes")
            .is_none());
        session.await.unwrap();
        assert!(!link.status().connected);
    }

    #[tokio::test]
    async fn restore_waits_for_disable_and_retains_the_token_for_retry() {
        let r = rig(&["ana"]).await;
        let data = data(&r.w);
        let token = pairing::pair(
            &r.w.history.db().unwrap(),
            "Mac",
            &crate::bots::testing::id_of("ana"),
        )
        .unwrap();
        let disable = setup::lifecycle_guard(data, true).await.unwrap();
        let hello = restore(&r.w, &token, None);
        tokio::pin!(hello);
        assert!(futures_util::poll!(&mut hello).is_pending());

        let mut settings = settings(data);
        settings.enabled = false;
        save(data, &settings).unwrap();
        drop(disable);
        assert!(matches!(hello.await, Err((Code::Unavailable, reason)) if reason == DISABLED));
        assert!(!r.w.browser_boxes.chrome.status().connected);

        settings.enabled = true;
        save(data, &settings).unwrap();
        let active = restore(&r.w, &token, None).await.unwrap();
        assert_eq!(active.hello["type"], "welcome");
        assert!(r.w.browser_boxes.chrome.status().connected);
        r.w.browser_boxes.chrome.ended(active.generation);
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
