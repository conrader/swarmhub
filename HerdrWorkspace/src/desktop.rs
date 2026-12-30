#[path = "desktop_runner.rs"]
mod runner;

pub use runner::run;

use crate::{
    ApiError, Workspace,
    browser_box::{self, Service},
    core::Failure,
    history::StoreError,
    same_origin, token_matches,
};
use axum::{
    Json, Router,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::PathBuf,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
    sync::{Semaphore, SemaphorePermit},
    time::timeout,
};

const UNAVAILABLE: ApiError =
    ApiError::Conflict("This session has no available graphical desktop.");
const TICKET_AGE: Duration = Duration::from_secs(20);
/// The ticket request prepares the box. Connecting verifies that exact box.
const BOX_WAIT: Duration = Duration::from_secs(10);
const LIMIT: usize = 64 * 1024;
const H264_LIMIT: usize = 512 * 1024;
pub(crate) const BOX_HANDBACK_NOTICE: &str =
    "[From SwarmHub] The person handed back control of the Browser Box. You can continue your browser actions now.";
static TICKETS: Mutex<Vec<Grant>> = Mutex::new(Vec::new());
static VIEWERS: Semaphore = Semaphore::const_new(12);
static CONTROLLERS: LazyLock<Mutex<HashMap<String, Held>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Per screen: monotonic sequence number bumped whenever a person's Take Control session ends.
static HANDBACKS: LazyLock<Mutex<HashMap<String, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static HANDBACK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Per screen: the last sentence about a take-over a bot ended ("Jarvis took the browser back"), until the
/// next take-over. Shown by the app once its control connection closes.
static NOTES: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Changes whenever a person takes control of any screen, so the browser relays let go of the box at once.
static TAKEN: LazyLock<tokio::sync::watch::Sender<u64>> = LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// Wakes on each take-over of any screen; check `controlled` for the one you care about.
pub(crate) fn take_overs() -> tokio::sync::watch::Receiver<u64> {
    TAKEN.subscribe()
}

/// One person's hold on a screen: since when, and how a bot ends it (`take_back`).
struct Held {
    since_ms: i64,
    generation: u64,
    release: std::sync::Arc<tokio::sync::Notify>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    core: String,
    control: bool,
}

/// A screen a person can watch: a per-launch desktop socket or a bot's browser box.
pub(crate) enum Screen {
    Launch(PathBuf),
    Box { bot: String },
}

impl Screen {
    pub(crate) fn key(&self) -> String {
        match self {
            Screen::Launch(path) => format!("launch:{}", path.display()),
            Screen::Box { bot } => format!("box:{bot}"),
        }
    }
}

/// What a ticket was issued for.
pub(crate) enum Target {
    Agent {
        core: String,
        id: String,
        created: u64,
    },
    Box {
        bot: String,
        door: Vec<u8>,
        handback: u64,
        protocol: browser_box::StreamProtocol,
    },
}

struct Grant {
    ticket: String,
    until: Instant,
    screen: Target,
    control: bool,
}

/// True while a person holds control of the screen with this key.
pub(crate) fn controlled(key: &str) -> bool {
    CONTROLLERS.lock().is_ok_and(|held| held.contains_key(key))
}

/// When the person took control of this screen (ms since the epoch), while they hold it.
pub(crate) fn controlled_since(key: &str) -> Option<i64> {
    CONTROLLERS.lock().ok()?.get(key).map(|held| held.since_ms)
}

/// Monotonic sequence number of the last completed Take Control session on this screen (0 if none).
pub(crate) fn handback_seq(key: &str) -> u64 {
    HANDBACKS
        .lock()
        .ok()
        .and_then(|map| map.get(key).copied())
        .unwrap_or(0)
}

fn record_handback(key: &str) {
    let seq = HANDBACK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if let Ok(mut map) = HANDBACKS.lock() {
        map.insert(key.to_string(), seq);
    }
}

/// A bot ends the person's take-over: their control connection closes (the app goes back to watching) and
/// `note` is kept for the app to show. False when nobody had control.
pub(crate) fn take_back(key: &str, note: String) -> bool {
    let Ok(mut controllers) = CONTROLLERS.lock() else { return false };
    let Some(held) = controllers.remove(key) else { return false };
    record_handback(key);
    drop(controllers);
    if let Ok(mut notes) = NOTES.lock() {
        notes.insert(key.to_string(), note);
    }
    held.release.notify_waiters();
    true
}

/// The last take-back of this screen since the person last took control.
pub(crate) fn note(key: &str) -> Option<String> {
    NOTES.lock().ok()?.get(key).cloned()
}

/// Marks the screen with this key as held (or released) by a person, for tests elsewhere.
#[cfg(test)]
pub(crate) fn set_controlled_for_test(key: &str, held: bool) {
    if held {
        std::mem::forget(acquire(key.to_string()).ok());
    } else {
        let removed = CONTROLLERS
            .lock()
            .ok()
            .and_then(|mut set| set.remove(key))
            .is_some();
        if removed {
            record_handback(key);
        }
    }
}

/// Held by the one person in control of a screen; dropping it lets go.
pub(crate) struct Control {
    key: String,
    handback_on_drop: bool,
    generation: u64,
    release: std::sync::Arc<tokio::sync::Notify>,
}

impl Control {
    /// Resolves when a bot took the screen back (`take_back`).
    pub(crate) async fn released(&self) {
        let notified = self.release.notified();
        if !CONTROLLERS.lock().is_ok_and(|held| held.get(&self.key).is_some_and(|h| h.generation == self.generation)) {
            return;
        }
        notified.await
    }
}

/// Takes control of the screen with this key, or answers 409 when someone already has it.
pub(crate) fn acquire(key: String) -> Result<Control, StatusCode> {
    acquire_current(key, None)
}

fn acquire_current(key: String, expected: Option<u64>) -> Result<Control, StatusCode> {
    let mut held = CONTROLLERS.lock().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if held.contains_key(&key) || expected.is_some_and(|seq| seq != handback_seq(&key)) {
        return Err(StatusCode::CONFLICT);
    }
    let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let since_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    held.insert(key.clone(), Held { since_ms, generation, release: release.clone() });
    drop(held);
    TAKEN.send_modify(|n| *n += 1);
    if let Ok(mut notes) = NOTES.lock() {
        notes.remove(&key);
    }
    Ok(Control { key, generation, release, handback_on_drop: true })
}

impl Drop for Control {
    fn drop(&mut self) {
        if let Ok(mut held) = CONTROLLERS.lock()
            && held.get(&self.key).is_some_and(|h| h.generation == self.generation)
        {
            held.remove(&self.key);
            // Publish release before a delayed ticket can acquire the vacant slot.
            if self.handback_on_drop {
                record_handback(&self.key);
            }
        }
    }
}

pub fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/desktops/{id}/{created}", get(status).post(ticket))
        .route("/desktop/session/{ticket}", get(upgrade))
        .route(
            "/desktop.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/desktop.js"),
                )
            }),
        )
        .route(
            "/desktop.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/desktop.css"),
                )
            }),
        )
        .route(
            "/desktop-teaching.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/desktop-teaching.js"),
                )
            }),
        )
        .route(
            "/vendor/novnc.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/vendor/novnc.js"),
                )
            }),
        )
}

async fn status(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
) -> Result<impl IntoResponse, ApiError> {
    let agent = w.agent(&id, created).await?;
    let available = agent.require_live().is_ok()
        && agent
            .launch_key()
            .and_then(|key| endpoint(&w, key, false))
            .is_some();
    Ok(Json(json!({"available":available})))
}

fn endpoint(w: &Workspace, key: &str, control: bool) -> Option<PathBuf> {
    let folder = runner::folder(w.history.file(), key)?;
    let owner = fs::symlink_metadata(w.history.file()).ok()?.uid();
    let info = fs::symlink_metadata(&folder).ok()?;
    if !info.is_dir() || info.uid() != owner || info.mode() & 0o077 != 0 {
        return None;
    }
    let socket = runner::socket(&folder, control);
    let info = fs::symlink_metadata(&socket).ok()?;
    (info.file_type().is_socket() && info.uid() == owner).then_some(socket)
}

async fn resolve(
    w: &Workspace,
    core: &str,
    id: &str,
    created: u64,
    control: bool,
) -> Result<PathBuf, ApiError> {
    let agent = w
        .session_under(core, id, created)
        .await?
        .ok_or(ApiError::Conflict("The active Herdr Core changed."))?;
    agent.require_live()?;
    agent
        .launch_key()
        .and_then(|key| endpoint(w, key, control))
        .ok_or(UNAVAILABLE)
}

async fn ticket(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
    Json(request): Json<Request>,
) -> Result<impl IntoResponse, ApiError> {
    resolve(&w, &request.core, &id, created, request.control).await?;
    let path = issue(
        Target::Agent {
            core: request.core,
            id,
            created,
        },
        request.control,
    )?;
    Ok(Json(json!({"path":path})))
}

pub(crate) fn issue(target: Target, control: bool) -> Result<String, ApiError> {
    let mut random = [0u8; 32];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| StoreError)?;
    let ticket = URL_SAFE_NO_PAD.encode(random);
    let mut active = TICKETS.lock().map_err(|_| StoreError)?;
    let now = Instant::now();
    active.retain(|grant| grant.until > now);
    if active.len() >= 64 {
        return Err(Failure::Input("Too many desktops are opening. Try again shortly.").into());
    }
    active.push(Grant {
        ticket: ticket.clone(),
        until: now + TICKET_AGE,
        screen: target,
        control,
    });
    Ok(format!("/desktop/session/{ticket}"))
}

fn consume_ticket(value: &str) -> Option<Grant> {
    let mut tickets = TICKETS.lock().ok()?;
    let now = Instant::now();
    tickets.retain(|grant| grant.until > now);
    let index = tickets
        .iter()
        .position(|grant| token_matches(value, &grant.ticket))?;
    Some(tickets.swap_remove(index))
}

/// The workspace's own page, the Mac app's viewer through an SSH forward on another loopback
/// port, or a configured remote host over HTTPS (the terminal's rule: Origin must match Host).
/// The ticket still has to match.
fn origin_allowed(headers: &HeaderMap, port: u16, ticket: &str, remote_hosts: &[String]) -> bool {
    same_origin(headers, port)
        || crate::terminal::forwarded_resource(
            &format!("/desktop/session/{ticket}"),
            headers,
            remote_hosts,
        )
}

async fn upgrade(
    State(w): State<Workspace>,
    Path(ticket): Path<String>,
    headers: HeaderMap,
    websocket: WebSocketUpgrade,
) -> Response {
    let remote_hosts = crate::effective_remote_hosts(&w.history);
    if !origin_allowed(&headers, w.port, &ticket, &remote_hosts) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(grant) = consume_ticket(&ticket) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(viewer) = VIEWERS.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let (core, id, created) = match grant.screen {
        Target::Box {
            bot,
            door,
            handback,
            protocol,
        } => {
            return open_box(
                w,
                door,
                handback,
                bot,
                grant.control,
                protocol,
                viewer,
                websocket,
            )
            .await;
        }
        Target::Agent { core, id, created } => (core, id, created),
    };
    let Ok(Ok(path)) = timeout(
        Duration::from_secs(5),
        resolve(&w, &core, &id, created, grant.control),
    )
    .await
    else {
        return StatusCode::CONFLICT.into_response();
    };
    let control = if grant.control {
        match acquire(Screen::Launch(path.clone()).key()) {
            Ok(control) => Some(control),
            Err(status) => return status.into_response(),
        }
    } else {
        None
    };
    let Ok(Ok(stream)) = timeout(Duration::from_secs(3), UnixStream::connect(&path)).await else {
        return StatusCode::CONFLICT.into_response();
    };
    websocket
        .max_message_size(LIMIT)
        .max_frame_size(LIMIT)
        .on_upgrade(move |socket| async move {
            let (_viewer, _control) = (viewer, control);
            transport(socket, stream).await;
        })
}

fn box_service(protocol: browser_box::StreamProtocol, control: bool) -> Service {
    match (protocol, control) {
        (browser_box::StreamProtocol::Vnc, false) => Service::View,
        (browser_box::StreamProtocol::Vnc, true) => Service::Control,
        (browser_box::StreamProtocol::H264, false) => Service::ViewH264,
        (browser_box::StreamProtocol::H264, true) => Service::ControlH264,
    }
}

fn box_read_limit(protocol: browser_box::StreamProtocol) -> usize {
    match protocol {
        browser_box::StreamProtocol::Vnc => LIMIT,
        browser_box::StreamProtocol::H264 => H264_LIMIT,
    }
}

fn box_ws_limit(protocol: browser_box::StreamProtocol) -> usize {
    match protocol {
        browser_box::StreamProtocol::Vnc => LIMIT,
        // Allow a 512 KiB clipboard payload plus the 5-byte binary frame header in one WS message.
        browser_box::StreamProtocol::H264 => H264_LIMIT + 16,
    }
}

/// The box's screen through its door, while the bot still exists; held as a watcher for the socket's life.
#[allow(clippy::too_many_arguments)]
async fn open_box(
    w: Workspace,
    door: Vec<u8>,
    handback: u64,
    bot: String,
    control: bool,
    protocol: browser_box::StreamProtocol,
    viewer: SemaphorePermit<'static>,
    websocket: WebSocketUpgrade,
) -> Response {
    if let Err(error) = browser_box::known(&w, &bot) {
        return error.into_response();
    }
    let key = Screen::Box { bot: bot.clone() }.key();
    let control = if control {
        match acquire_current(key.clone(), Some(handback)) {
            Ok(mut control) => {
                // A failed door connection or websocket upgrade is not a handback.
                control.handback_on_drop = false;
                Some(control)
            }
            Err(status) => return status.into_response(),
        }
    } else {
        None
    };
    let service = box_service(protocol, control.is_some());
    let (stream, watching) = match timeout(BOX_WAIT, browser_box::connect_screen(&w, &bot, service, &door)).await {
        Ok(Ok(opened)) => opened,
        failed => {
            let why = match failed {
                Ok(Err(why)) => why,
                _ => format!("no answer within {} s", BOX_WAIT.as_secs()),
            };
            eprintln!("Browser Box screen for {bot} did not open ({protocol:?}): {why}");
            // Not 409: the apps take that for another person in control, and then do not try the other stream.
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let read_limit = box_read_limit(protocol);
    let ws_limit = box_ws_limit(protocol);
    websocket
        .max_message_size(ws_limit)
        .max_frame_size(ws_limit)
        .on_upgrade(move |socket| async move {
            let _held = (viewer, watching);
            run_box_session_with_limit(w, bot, key, control, socket, stream, read_limit).await;
        })
}

#[cfg(test)]
async fn run_box_session<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    w: Workspace,
    bot: String,
    key: String,
    control: Option<Control>,
    socket: WebSocket,
    stream: S,
) {
    run_box_session_with_limit(w, bot, key, control, socket, stream, LIMIT).await;
}

async fn run_box_session_with_limit<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    w: Workspace,
    bot: String,
    key: String,
    control: Option<Control>,
    socket: WebSocket,
    stream: S,
    read_limit: usize,
) {
    match control {
        // A bot taking the browser back closes the person's control connection.
        Some(mut control) => {
            control.handback_on_drop = true;
            let person_handed_back = tokio::select! {
                biased;
                _ = control.released() => false,
                _ = transport_with_limit(socket, stream, read_limit) => true,
            };
            // Release control before notifying so the bot's very next browser call never hits PAUSED.
            drop(control);
            if person_handed_back {
                w.browser_boxes.touch(&bot);
                w.browser_boxes.cancel_page_watch(&bot);
                if let Err(why) = browser_box::handed_back(browser_box::data(&w), &bot, handback_seq(&key)) {
                    eprintln!("Could not record Browser Box handback for {bot}: {why}");
                }
                let w_notify = w.clone();
                let bot_notify = bot.clone();
                let key_notify = key.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    notify_box_handback(&w_notify, &bot_notify, &key_notify);
                })
                .await;
            }
        }
        None => transport_with_limit(socket, stream, read_limit).await,
    }
}

fn notify_box_handback(w: &Workspace, bot: &str, key: &str) -> bool {
    if controlled(key) {
        return false;
    }
    browser_box::notify_holder(&w.history, browser_box::data(w), Some(bot), BOX_HANDBACK_NOTICE)
}

async fn transport<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    socket: WebSocket,
    stream: S,
) {
    transport_with_limit(socket, stream, LIMIT).await;
}

async fn transport_with_limit<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    socket: WebSocket,
    stream: S,
    limit: usize,
) {
    let (mut from_vnc, mut to_vnc) = tokio::io::split(stream);
    let (mut to_browser, mut from_browser) = socket.split();
    let export = async {
        let mut data = vec![0; limit];
        loop {
            let count = from_vnc.read(&mut data).await?;
            if count == 0 {
                return Ok::<(), io::Error>(());
            }
            to_browser
                .send(Message::Binary(data[..count].to_vec().into()))
                .await
                .map_err(io::Error::other)?;
        }
    };
    let import = async {
        while let Some(Ok(message)) = from_browser.next().await {
            match message {
                Message::Binary(data) => to_vnc.write_all(&data).await?,
                Message::Ping(_) | Message::Pong(_) => {}
                _ => break,
            }
        }
        Ok::<(), io::Error>(())
    };
    tokio::select! { _ = export => {}, _ = import => {} }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;
    use tokio_tungstenite::tungstenite::Message as Wire;

    #[tokio::test]
    async fn transport_relays_a_tcp_stream() {
        let (mine, theirs) = duplex(4096);
        let theirs = std::sync::Arc::new(Mutex::new(Some(theirs)));
        let app: Router = Router::new().route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let stream = theirs.lock().unwrap().take().unwrap();
                async move { ws.on_upgrade(move |socket| transport(socket, stream)) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut client, _) = tokio_tungstenite::client_async("ws://localhost/", tcp)
            .await
            .unwrap();
        let (mut vnc_read, mut vnc_write) = tokio::io::split(mine);

        vnc_write.write_all(b"RFB 003.008\n").await.unwrap();
        let Some(Ok(Wire::Binary(data))) = client.next().await else {
            panic!("expected a binary message");
        };
        assert_eq!(&data[..], b"RFB 003.008\n");

        client
            .send(Wire::Binary(b"hello".to_vec().into()))
            .await
            .unwrap();
        let mut got = [0u8; 5];
        vnc_read.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
    }

    #[test]
    fn failed_control_connection_does_not_count_as_handback() {
        let key = Screen::Box { bot: "failed-control".into() }.key();
        let before = handback_seq(&key);
        let mut pending = acquire(key.clone()).unwrap();
        pending.handback_on_drop = false;
        drop(pending);
        assert!(!controlled(&key));
        assert_eq!(handback_seq(&key), before);
    }

    #[test]
    fn controller_keys_are_per_screen() {
        let ana = Screen::Box { bot: "ana".into() }.key();
        assert_eq!(ana, "box:ana");
        assert_eq!(Screen::Launch(PathBuf::from("/a/b")).key(), "launch:/a/b");
        let held = acquire(ana.clone()).unwrap();
        assert!(controlled("box:ana"));
        assert!(!controlled("box:bo"));
        drop(held);
        assert!(!controlled("box:ana"));
    }

    #[tokio::test]
    async fn a_bot_takes_the_screen_back_and_the_person_can_take_it_again() {
        let key = Screen::Box { bot: "take-back".into() }.key();
        assert!(!take_back(&key, "nobody had it".into()));
        let held = acquire(key.clone()).unwrap();
        assert!(controlled_since(&key).is_some());
        let released = tokio::spawn(async move {
            held.released().await;
            held
        });
        tokio::task::yield_now().await;
        assert!(take_back(&key, "Jarvis took the browser back.".into()));
        let held = tokio::time::timeout(Duration::from_secs(5), released).await.unwrap().unwrap();
        assert!(!controlled(&key));
        assert_eq!(note(&key).as_deref(), Some("Jarvis took the browser back."));
        // The person takes over again at once; the old guard going away does not release the new hold.
        let again = acquire(key.clone()).unwrap();
        drop(held);
        assert!(controlled(&key));
        assert_eq!(note(&key), None);
        // A guard whose hold was already taken back resolves at once.
        assert!(take_back(&key, "again".into()));
        tokio::time::timeout(Duration::from_secs(1), again.released()).await.unwrap();
    }

    #[test]
    fn a_forwarded_viewer_on_another_loopback_port_is_allowed() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:8787".parse().unwrap());
        headers.insert(header::ORIGIN, "http://127.0.0.1:8787".parse().unwrap());
        assert!(origin_allowed(&headers, 8787, "t", &[]));
        headers.insert(header::HOST, "127.0.0.1:49153".parse().unwrap());
        headers.insert(header::ORIGIN, "http://127.0.0.1:49153".parse().unwrap());
        assert!(origin_allowed(&headers, 8787, "t", &[]));
        headers.insert(header::ORIGIN, "http://127.0.0.1:8787".parse().unwrap());
        assert!(!origin_allowed(&headers, 8787, "t", &[]));
        headers.remove(header::ORIGIN);
        assert!(!origin_allowed(&headers, 8787, "t", &[]));
        headers.insert(header::HOST, "evil.test:49153".parse().unwrap());
        headers.insert(header::ORIGIN, "http://evil.test:49153".parse().unwrap());
        assert!(!origin_allowed(&headers, 8787, "t", &[]));
    }

    #[tokio::test]
    async fn remote_host_viewer_over_https_is_allowed_and_unconfigured_or_mismatched_returns_403() {
        let remote_hosts = vec!["box.tail1234.ts.net:8444".to_string()];
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "box.tail1234.ts.net:8444".parse().unwrap());
        headers.insert(header::ORIGIN, "https://box.tail1234.ts.net:8444".parse().unwrap());
        assert!(origin_allowed(&headers, 8787, "t", &remote_hosts));

        headers.insert(header::ORIGIN, "http://box.tail1234.ts.net:8444".parse().unwrap());
        assert!(!origin_allowed(&headers, 8787, "t", &remote_hosts));

        headers.insert(header::ORIGIN, "https://other.ts.net:8444".parse().unwrap());
        assert!(!origin_allowed(&headers, 8787, "t", &remote_hosts));

        headers.remove(header::ORIGIN);
        assert!(!origin_allowed(&headers, 8787, "t", &remote_hosts));

        headers.insert(header::HOST, "unconfigured.ts.net:8444".parse().unwrap());
        headers.insert(header::ORIGIN, "https://unconfigured.ts.net:8444".parse().unwrap());
        assert!(!origin_allowed(&headers, 8787, "t", &remote_hosts));

        // Exercise the real upgrade handler to verify 403 vs non-403 (401 invalid ticket) with saved remote_hosts.
        let (_dir, w) = test_workspace(&["desktop-remote"]);
        {
            let db = w.history.db().unwrap();
            db.execute(
                "INSERT INTO bot_state (key,value) VALUES ('remote_hosts', ?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                ["box.tail1234.ts.net:8444"],
            )
            .unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = routes().with_state(w);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        async fn send_upgrade(addr: std::net::SocketAddr, host: &str, origin: Option<&str>) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut req = format!(
                "GET /desktop/session/invalidticket HTTP/1.1\r\nHost: {host}\r\nConnection: upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
            );
            if let Some(o) = origin {
                req.push_str(&format!("Origin: {o}\r\n"));
            }
            req.push_str("\r\n");
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut buf = [0u8; 512];
            let n = stream.read(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").to_string()
        }

        // Configured remote host with matching https Origin passes origin_allowed -> reaches ticket check (401).
        let ok_origin = send_upgrade(addr, "box.tail1234.ts.net:8444", Some("https://box.tail1234.ts.net:8444")).await;
        assert!(ok_origin.contains("401"), "expected 401 after passing origin check, got: {ok_origin}");

        // Mismatched Origin, missing Origin, and unconfigured host all return 403 Forbidden.
        let bad_origin = send_upgrade(addr, "box.tail1234.ts.net:8444", Some("https://evil.ts.net:8444")).await;
        assert!(bad_origin.contains("403"), "expected 403 for mismatched origin, got: {bad_origin}");
        let missing_origin = send_upgrade(addr, "box.tail1234.ts.net:8444", None).await;
        assert!(missing_origin.contains("403"), "expected 403 for missing origin, got: {missing_origin}");
        let unconfigured_host = send_upgrade(addr, "unconfigured.ts.net:8444", Some("https://unconfigured.ts.net:8444")).await;
        assert!(unconfigured_host.contains("403"), "expected 403 for unconfigured host, got: {unconfigured_host}");
    }

    #[test]
    fn a_box_ticket_is_consumed_once() {
        let path = issue(
            Target::Box {
                bot: "ana".into(),
                door: vec![1],
                handback: 0,
                protocol: browser_box::StreamProtocol::Vnc,
            },
            true,
        )
        .unwrap();
        let ticket = path.strip_prefix("/desktop/session/").unwrap();
        let grant = consume_ticket(ticket).unwrap();
        assert!(grant.control);
        assert!(matches!(
            grant.screen,
            Target::Box {
                ref bot,
                protocol: browser_box::StreamProtocol::Vnc,
                ..
            } if bot == "ana"
        ));
        assert!(consume_ticket(ticket).is_none());
    }

    #[test]
    fn h264_protocol_maps_to_h264_services_and_512k_limits() {
        assert_eq!(box_service(browser_box::StreamProtocol::Vnc, false), Service::View);
        assert_eq!(box_service(browser_box::StreamProtocol::Vnc, true), Service::Control);
        assert_eq!(box_service(browser_box::StreamProtocol::H264, false), Service::ViewH264);
        assert_eq!(box_service(browser_box::StreamProtocol::H264, true), Service::ControlH264);
        assert_eq!(box_read_limit(browser_box::StreamProtocol::Vnc), LIMIT);
        assert_eq!(box_read_limit(browser_box::StreamProtocol::H264), H264_LIMIT);
        assert!(box_ws_limit(browser_box::StreamProtocol::H264) >= H264_LIMIT);

        let path = issue(
            Target::Box {
                bot: "h264-bot".into(),
                door: vec![2],
                handback: 7,
                protocol: browser_box::StreamProtocol::H264,
            },
            false,
        )
        .unwrap();
        let ticket = path.strip_prefix("/desktop/session/").unwrap();
        let grant = consume_ticket(ticket).unwrap();
        assert!(!grant.control);
        assert!(matches!(
            grant.screen,
            Target::Box {
                ref bot,
                handback: 7,
                protocol: browser_box::StreamProtocol::H264,
                ..
            } if bot == "h264-bot"
        ));
    }

    #[tokio::test]
    async fn h264_transport_relays_large_frames_and_preserves_handback_lifecycle() {
        let (_dir, w) = test_workspace(&["operator-h264"]);
        let bot = crate::bots::testing::id_of("operator-h264");
        let key = Screen::Box { bot: bot.clone() }.key();

        let control = acquire(key.clone()).unwrap();
        let (mine, theirs) = duplex(512 * 1024);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let slot = std::sync::Arc::new(Mutex::new(Some((theirs, Some(control), done_tx))));
        let w_srv = w.clone();
        let bot_srv = bot.clone();
        let key_srv = key.clone();
        let app: Router = Router::new().route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let (stream, control, done_tx) = slot.lock().unwrap().take().unwrap();
                let w = w_srv.clone();
                let bot = bot_srv.clone();
                let key = key_srv.clone();
                async move {
                    let ws_limit = box_ws_limit(browser_box::StreamProtocol::H264);
                    let read_limit = box_read_limit(browser_box::StreamProtocol::H264);
                    ws.max_message_size(ws_limit)
                        .max_frame_size(ws_limit)
                        .on_upgrade(move |socket| async move {
                            run_box_session_with_limit(w, bot, key, control, socket, stream, read_limit).await;
                            let _ = done_tx.send(());
                        })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut client, _) = tokio_tungstenite::client_async("ws://localhost/", tcp)
            .await
            .unwrap();
        let (mut box_read, mut box_write) = tokio::io::split(mine);

        // Send a >64 KiB payload (e.g. 200 KiB keyframe AU) server -> client.
        let big_au = vec![0x5au8; 200 * 1024];
        let writer = tokio::spawn({
            let payload = big_au.clone();
            async move { box_write.write_all(&payload).await.unwrap() }
        });
        let mut received = Vec::with_capacity(big_au.len());
        while received.len() < big_au.len() {
            let Some(Ok(Wire::Binary(chunk))) = client.next().await else {
                panic!("expected binary video chunk");
            };
            received.extend_from_slice(&chunk);
        }
        writer.await.unwrap();
        assert_eq!(received.len(), big_au.len());

        // Send a >64 KiB clipboard frame (e.g. 128 KiB) client -> server.
        let big_clip = vec![0x61u8; 128 * 1024];
        client.send(Wire::Binary(big_clip.clone().into())).await.unwrap();
        let mut got_clip = vec![0u8; big_clip.len()];
        box_read.read_exact(&mut got_clip).await.unwrap();
        assert_eq!(got_clip, big_clip);

        // Closing the control H.264 session releases CONTROLLERS and queues BOX_HANDBACK_NOTICE.
        let _ = client.close(None).await;
        drop(client);
        timeout(Duration::from_secs(5), done_rx).await.unwrap().unwrap();
        assert!(!controlled(&key));
        assert_eq!(pending_notes(&w, &bot), vec![BOX_HANDBACK_NOTICE]);

        // Also verify take_back works identically for H.264 sessions.
        let control2 = acquire(key.clone()).unwrap();
        let (_client2, _box2, done2) =
            spawn_box_session(w.clone(), bot.clone(), key.clone(), Some(control2)).await;
        assert!(take_back(&key, "Bot reclaimed H264 control.".into()));
        timeout(Duration::from_secs(5), done2).await.unwrap().unwrap();
        assert!(!controlled(&key));
        assert_eq!(note(&key).as_deref(), Some("Bot reclaimed H264 control."));
    }

    fn test_workspace(names: &[&str]) -> (tempfile::TempDir, Workspace) {
        let (dir, history) = crate::bots::testing::journal(names);
        let w = Workspace {
            core: crate::Core(dir.path().join("core.sock")),
            history,
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: std::sync::Arc::new(browser_box::Boxes::default()),
            port: 0,
            token: "test-token".into(),
        };
        (dir, w)
    }

    fn pending_notes(w: &Workspace, bot: &str) -> Vec<String> {
        let db = w.history.db().unwrap();
        db.prepare(
            "SELECT text FROM bot_outbox WHERE bot=?1 AND cause='note' AND state='pending' ORDER BY id",
        )
        .unwrap()
        .query_map([bot], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    async fn spawn_box_session(
        w: Workspace,
        bot: String,
        key: String,
        control: Option<Control>,
    ) -> (
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        tokio::io::DuplexStream,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (vnc_end, box_end) = duplex(4096);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let slot = std::sync::Arc::new(Mutex::new(Some((box_end, control, done_tx))));
        let app: Router = Router::new().route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let (stream, control, done_tx) = slot.lock().unwrap().take().unwrap();
                let w = w.clone();
                let bot = bot.clone();
                let key = key.clone();
                async move {
                    ws.on_upgrade(move |socket| async move {
                        run_box_session(w, bot, key, control, socket, stream).await;
                        let _ = done_tx.send(());
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (client, _) = tokio_tungstenite::client_async("ws://localhost/", tcp)
            .await
            .unwrap();
        (client, vnc_end, done_rx)
    }

    #[tokio::test]
    async fn box_handback_releases_control_and_notifies_holder_bot_once() {
        let (_dir, w) = test_workspace(&["operator-handback"]);
        let bot = crate::bots::testing::id_of("operator-handback");
        let key = Screen::Box { bot: bot.clone() }.key();

        let control = acquire(key.clone()).unwrap();
        assert!(controlled(&key));
        let (mut client, _vnc, done) =
            spawn_box_session(w.clone(), bot.clone(), key.clone(), Some(control)).await;
        let _ = client.close(None).await;
        drop(client);
        timeout(Duration::from_secs(5), done).await.unwrap().unwrap();

        assert!(!controlled(&key), "control must be released before notifying");
        assert_eq!(pending_notes(&w, &bot), vec![BOX_HANDBACK_NOTICE]);

        // A second hand-back while the first notice is still pending does not enqueue a duplicate.
        let control2 = acquire(key.clone()).unwrap();
        let (mut client2, _vnc2, done2) =
            spawn_box_session(w.clone(), bot.clone(), key.clone(), Some(control2)).await;
        let _ = client2.close(None).await;
        drop(client2);
        timeout(Duration::from_secs(5), done2).await.unwrap().unwrap();
        assert_eq!(pending_notes(&w, &bot), vec![BOX_HANDBACK_NOTICE]);

        // Immediate reconnect skips notifying while controlled is true.
        let _reconnected = acquire(key.clone()).unwrap();
        assert!(!notify_box_handback(&w, &bot, &key));
    }

    #[tokio::test]
    async fn bot_take_back_does_not_queue_handback_notice() {
        let (_dir, w) = test_workspace(&["operator-takeback"]);
        let bot = crate::bots::testing::id_of("operator-takeback");
        let key = Screen::Box { bot: bot.clone() }.key();

        let control = acquire(key.clone()).unwrap();
        let (_client, _vnc, done) =
            spawn_box_session(w.clone(), bot.clone(), key.clone(), Some(control)).await;
        assert!(take_back(&key, "Operator took the browser back.".into()));
        timeout(Duration::from_secs(5), done).await.unwrap().unwrap();

        assert!(!controlled(&key));
        assert!(pending_notes(&w, &bot).is_empty());
    }

    #[tokio::test]
    async fn watch_only_disconnect_does_not_queue_handback_notice() {
        let (_dir, w) = test_workspace(&["operator-watch"]);
        let bot = crate::bots::testing::id_of("operator-watch");
        let key = Screen::Box { bot: bot.clone() }.key();

        let (mut client, _vnc, done) =
            spawn_box_session(w.clone(), bot.clone(), key.clone(), None).await;
        let _ = client.close(None).await;
        drop(client);
        timeout(Duration::from_secs(5), done).await.unwrap().unwrap();

        assert!(!controlled(&key));
        assert!(pending_notes(&w, &bot).is_empty());
    }

    #[tokio::test]
    async fn sleeping_or_unknown_bot_gets_no_handback_notice() {
        let (_dir, w) = test_workspace(&["operator-sleep"]);
        let bot = crate::bots::testing::id_of("operator-sleep");
        {
            let db = w.history.db().unwrap();
            db.execute("UPDATE bots SET sleeping=1 WHERE id=?1", [&bot]).unwrap();
        }
        let key = Screen::Box { bot: bot.clone() }.key();
        let control = acquire(key.clone()).unwrap();
        let (mut client, _vnc, done) =
            spawn_box_session(w.clone(), bot.clone(), key.clone(), Some(control)).await;
        let _ = client.close(None).await;
        drop(client);
        timeout(Duration::from_secs(5), done).await.unwrap().unwrap();
        assert!(pending_notes(&w, &bot).is_empty());

        let unknown_key = Screen::Box { bot: "unknown-bot".into() }.key();
        assert!(!notify_box_handback(&w, "unknown-bot", &unknown_key));
    }
}
