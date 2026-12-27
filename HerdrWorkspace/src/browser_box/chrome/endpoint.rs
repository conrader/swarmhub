//! The shim's endpoint on `<data>/browser-chrome/cdp.sock`: what Playwright's `connectOverCDP` sees as a
//! whole browser. In the box container socat forwards `127.0.0.1:9222` here.
//!
//! Everything is served only under `/s/<secret>/`, the 256-bit secret of the holder bot's current session
//! (`mint`): `/s/<secret>/json/version` names the browser WebSocket `/s/<secret>/devtools/browser/swarmhub`.
//! Any other path, or any path before a secret is minted, is 404 and nothing reaches Chrome. The file mode
//! cannot tell bots apart (they share the server's uid), so the secret is the gate.
//!
//! On the WebSocket each CDP message goes through one `Shim` per client (the tab-scope policy), and only the
//! shim's `Action::Extension` calls reach Chrome, over `Link`. One client at a time: a newer one (with the
//! current secret) closes the older, and the older client's tabs are let go (`detachAll`) before the newer
//! one attaches any. A client that ends while Chrome is still connected lets its tabs go too. When Chrome
//! goes away, every waiting request answers `DISCONNECTED` and the client is closed, so Playwright starts
//! again on a fresh browser. A call Chrome leaves unanswered for 30 s while its socket stays up fails alone.

use super::{
    DISCONNECTED, Link, NOT_CONNECTED,
    shim::{Action, Reply, Shim},
};
use axum::extract::{Path as Segment, ws::rejection::WebSocketUpgradeRejection};
use axum::{
    Json, Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket, close_code},
    },
    response::Response,
    routing::get,
};
use axum::{http::StatusCode, response::IntoResponse};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    net::UnixListener,
    sync::{
        Mutex,
        broadcast::error::{RecvError, TryRecvError},
        mpsc, oneshot, watch,
    },
};

const BROWSER_PATH: &str = "/devtools/browser/swarmhub";
/// The address Playwright uses inside the box container, where socat listens.
const ORIGIN: &str = "127.0.0.1:9222";
const REPLACED: &str = "Another client took over the person's Chrome.";
const ENDED: &str = "This browser session ended.";

/// Who may use the endpoint: the current session's secret, and a counter that moves on each `mint` or
/// `revoke` so the clients of the older secret close. Kept on `Link` (one per server).
pub(crate) struct Access {
    secret: std::sync::Mutex<Option<String>>,
    epoch: watch::Sender<u64>,
}

impl Default for Access {
    fn default() -> Self {
        Access {
            secret: std::sync::Mutex::default(),
            epoch: watch::channel(0).0,
        }
    }
}

impl Access {
    /// The secret is the current one: a receiver that sees the next `mint` or `revoke`. Taken under the
    /// same lock as the change, so a rotation is never missed.
    fn admit(&self, given: &str) -> Option<watch::Receiver<u64>> {
        let secret = self.secret.lock().unwrap();
        let current = secret.as_deref()?;
        same(current.as_bytes(), given.as_bytes()).then(|| self.epoch.subscribe())
    }

    fn set(&self, secret: String) {
        let mut current = self.secret.lock().unwrap();
        *current = Some(secret);
        self.epoch.send_modify(|epoch| *epoch += 1);
    }

    /// Ends the current session, whichever it is.
    fn end_all(&self) {
        let mut current = self.secret.lock().unwrap();
        if current.take().is_some() {
            self.epoch.send_modify(|epoch| *epoch += 1);
        }
    }

    /// Ends this secret's session, only while it is still the current one.
    fn end(&self, secret: &str) {
        let mut current = self.secret.lock().unwrap();
        if current
            .as_deref()
            .is_some_and(|current| same(current.as_bytes(), secret.as_bytes()))
        {
            *current = None;
            self.epoch.send_modify(|epoch| *epoch += 1);
        }
    }
}

/// Equal, in time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// A new secret for the holder bot's session (64 hex): the older secret stops working at once and its
/// client is closed. `Boxes::start_chrome_tool` writes it as the first stdin line of the session's container,
/// whose `box-init.sh` hands it to Playwright MCP as `PLAYWRIGHT_MCP_CDP_ENDPOINT=http://127.0.0.1:9222/s/<secret>`
/// (never argv or docker's `-e`, which host `ps` and `docker inspect` show to every bot). playwright-core
/// (1.66.0-alpha-2026-11-18, pinned by `@playwright/mcp` 0.0.86) adds `/` and then `json/version/` to that
/// path, and connects to the `webSocketDebuggerUrl` it answers.
pub(crate) fn mint(link: &Link) -> String {
    let mut raw = [0u8; 32];
    SystemRandom::new()
        .fill(&mut raw)
        .expect("system randomness");
    let secret: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    link.cdp.set(secret.clone());
    secret
}

/// The session of this secret ends: when it is still the current one, no session may use the endpoint any
/// more and its client is closed. A newer session's secret is left alone, so an older tool ending late
/// cannot end it.
pub(crate) fn revoke(link: &Link, secret: &str) {
    link.cdp.end(secret);
}

/// Ends whatever session holds the endpoint: a switch to the box, an unpair or a new holder bot, from places
/// that do not hold the session's `ChromeTool`. Its relay sees the session gone at its next call and starts a
/// new one if Chrome mode still applies.
pub(crate) fn revoke_all(link: &Link) {
    link.cdp.end_all();
}

/// Whether this secret opens the endpoint now.
pub(crate) fn admits(link: &Link, secret: &str) -> bool {
    link.cdp.admit(secret).is_some()
}

/// The folder the box container mounts; it lists nothing to anyone but its owner.
pub(crate) fn socket_dir(data: &Path) -> PathBuf {
    data.join("browser-chrome")
}

pub(crate) fn socket_path(data: &Path) -> PathBuf {
    socket_dir(data).join("cdp.sock")
}

/// Opens `cdp.sock` (replacing a stale socket file) and serves it in the background.
pub(crate) fn listen(data: &Path, link: Arc<Link>) -> io::Result<()> {
    let dir = socket_dir(data);
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o711))?;
    let path = socket_path(data);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
        Ok(_) => return Err(io::Error::other("Chrome's CDP socket path is not a socket")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&path)?;
    // The box container's socat runs as uid 10001, so anyone may connect; what they reach without the
    // current secret is a 404 (`Access`). On the host the data folder above stays private.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
    let app = router(Arc::new(Endpoint {
        link,
        current: Mutex::default(),
    }));
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            eprintln!("The person's Chrome has no CDP endpoint any more: {error}");
        }
    });
    Ok(())
}

struct Endpoint {
    link: Arc<Link>,
    /// The client that has the browser. Held across the `detachAll` that hands the browser over, so a newer
    /// client never attaches while an older one's tabs are still being let go. That can hold it up to 30 s
    /// (`Link::call`'s limit, a silent Mac); a newer client waits that long rather than race the detach.
    current: Mutex<Current>,
}

#[derive(Default)]
struct Current {
    generation: u64,
    /// Closes the current client.
    kick: Option<oneshot::Sender<()>>,
}

/// Only paths under `/s/<secret>/`; anything else is axum's 404.
fn router(endpoint: Arc<Endpoint>) -> Router {
    Router::new()
        .route("/s/{secret}/json/version", get(version))
        .route("/s/{secret}/json/version/", get(version))
        .route("/s/{secret}/json", get(list))
        .route("/s/{secret}/json/list", get(list))
        .route("/s/{secret}/json/list/", get(list))
        .route(&format!("/s/{{secret}}{BROWSER_PATH}"), get(upgrade))
        .with_state(endpoint)
}

/// `Chrome/<version>` from the extension's user agent; `Chrome/0` until it is known.
fn product(user_agent: Option<&str>) -> String {
    let version = user_agent
        .and_then(|agent| agent.split_once("Chrome/"))
        .map(|(_, rest)| {
            let end = rest
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .unwrap_or(rest.len());
            &rest[..end]
        })
        .filter(|version| !version.is_empty())
        .unwrap_or("0");
    format!("Chrome/{version}")
}

async fn version(
    State(endpoint): State<Arc<Endpoint>>,
    Segment(secret): Segment<String>,
) -> Response {
    if endpoint.link.cdp.admit(&secret).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(json!({
        "Browser": product(endpoint.link.user_agent().as_deref()),
        "Protocol-Version": "1.3",
        "webSocketDebuggerUrl": format!("ws://{ORIGIN}/s/{secret}{BROWSER_PATH}"),
    }))
    .into_response()
}

/// Targets are never listed over HTTP; the client learns the group's tabs through `Target.setAutoAttach`.
async fn list(State(endpoint): State<Arc<Endpoint>>, Segment(secret): Segment<String>) -> Response {
    if endpoint.link.cdp.admit(&secret).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(json!([])).into_response()
}

async fn upgrade(
    State(endpoint): State<Arc<Endpoint>>,
    Segment(secret): Segment<String>,
    websocket: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    // The secret first: a wrong one learns nothing, not even that this is a WebSocket.
    let Some(revoked) = endpoint.link.cdp.admit(&secret) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match websocket {
        Ok(websocket) => websocket.on_upgrade(move |socket| session(endpoint, socket, revoked)),
        Err(rejection) => rejection.into_response(),
    }
}

async fn close(socket: &mut WebSocket, code: u16, reason: &str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

/// How a client's session ended.
enum End {
    /// The client closed or its socket broke: its tabs are let go.
    Left,
    /// A newer client took over; that one lets this one's tabs go.
    Replaced,
    /// Chrome went away (the shim's `close`), or it was down when the client came.
    Closed,
    /// The session's secret was rotated or revoked.
    Revoked,
}

fn gone() -> Reply {
    Reply::Event(json!({"event":"gone"}))
}

async fn session(
    endpoint: Arc<Endpoint>,
    mut socket: WebSocket,
    mut revoked: watch::Receiver<u64>,
) {
    let link = endpoint.link.clone();
    // Subscribed before anything is asked of Chrome, so its going away is never missed.
    let mut events = link.events();
    if !link.status().connected {
        return close(&mut socket, close_code::ERROR, NOT_CONNECTED).await;
    }
    let (kick, mut kicked) = oneshot::channel();
    let generation = {
        let mut current = endpoint.current.lock().await;
        // The secret rotated or was revoked while this client waited for an older one's tabs to be let go:
        // it never takes over (nor lets the newer session's tabs go).
        if revoked.has_changed().unwrap_or(true) {
            drop(current);
            return close(&mut socket, close_code::NORMAL, ENDED).await;
        }
        current.generation += 1;
        if let Some(older) = current.kick.replace(kick) {
            let _ = older.send(());
            // The older client's tabs are let go before this one attaches any.
            let _ = link.call("detachAll", json!({})).await;
        }
        current.generation
    };
    // What Chrome sent so far belongs to an older client: a stale `detached` would end a tab this client
    // attaches under the same `tab-N`. A `gone` among it shows as the link being down.
    loop {
        match events.try_recv() {
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(_) => break,
        }
    }
    let end = if link.status().connected {
        let user_agent = link.user_agent();
        let shim = Shim::new(&product(user_agent.as_deref()))
            .with_user_agent(user_agent.as_deref().unwrap_or(""));
        let ends = Ends {
            kicked: &mut kicked,
            revoked: &mut revoked,
        };
        serve(&link, shim, &mut socket, &mut events, ends).await
    } else {
        close(&mut socket, close_code::ERROR, NOT_CONNECTED).await;
        End::Closed
    };
    match end {
        End::Replaced => return close(&mut socket, close_code::NORMAL, REPLACED).await,
        End::Revoked => close(&mut socket, close_code::NORMAL, ENDED).await,
        End::Left | End::Closed => {}
    }
    let mut current = endpoint.current.lock().await;
    if current.generation == generation {
        current.kick = None;
        // Whatever ended the client, Chrome lets its tabs go while it is still there. Held while Chrome
        // lets go, so a newer client waits for it.
        if link.status().connected {
            let _ = link.call("detachAll", json!({})).await;
        }
    }
}

/// What ends a client from outside: a newer client, or a rotated or revoked secret.
struct Ends<'a> {
    kicked: &'a mut oneshot::Receiver<()>,
    revoked: &'a mut watch::Receiver<u64>,
}

/// The client's CDP session through the shim, until the client leaves, a newer one takes over, or Chrome
/// goes away.
async fn serve(
    link: &Arc<Link>,
    mut shim: Shim,
    socket: &mut WebSocket,
    events: &mut tokio::sync::broadcast::Receiver<Value>,
    ends: Ends<'_>,
) -> End {
    let (answered, mut answers) = mpsc::unbounded_channel::<(u64, Result<Value, String>)>();
    loop {
        let actions = tokio::select! {
            biased;
            _ = &mut *ends.kicked => return End::Replaced,
            _ = ends.revoked.changed() => return End::Revoked,
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<Value>(&text) {
                    Ok(message) => shim.from_client(message),
                    Err(_) => continue,
                },
                Some(Ok(Message::Close(_)) | Err(_)) | None => return End::Left,
                Some(Ok(_)) => continue,
            },
            // Events before answers: an event Chrome sent before an answer is never put after it.
            event = events.recv() => match event {
                Ok(event) => shim.from_extension(Reply::Event(event)),
                // Missed events leave the shim's view wrong: start again as if Chrome went away.
                Err(RecvError::Lagged(_) | RecvError::Closed) => shim.from_extension(gone()),
            },
            Some((token, value)) = answers.recv() => {
                // Chrome went away: the client is closed too. A call that only timed out (Chrome silent for
                // 30 s while its socket is up) fails alone; a sleeping Mac's socket drops after 60 s.
                let dropped = matches!(&value, Err(e) if e == NOT_CONNECTED
                    || (e == DISCONNECTED && !link.status().connected));
                let mut actions = shim.from_extension(Reply::Result { token, value });
                if dropped {
                    actions.extend(shim.from_extension(gone()));
                }
                actions
            }
        };
        for action in actions {
            match action {
                Action::Client(message) => {
                    if socket
                        .send(Message::Text(message.to_string().into()))
                        .await
                        .is_err()
                    {
                        return End::Left;
                    }
                }
                Action::Extension {
                    token,
                    method,
                    params,
                } => {
                    let (link, answered) = (link.clone(), answered.clone());
                    tokio::spawn(async move {
                        let value = link.call(&method, params).await;
                        let _ = answered.send((token, value));
                    });
                }
                Action::Notify(kind, detail) if kind == "close" => {
                    let reason = detail["reason"].as_str().unwrap_or(DISCONNECTED);
                    close(socket, close_code::ERROR, reason).await;
                    return End::Closed;
                }
                Action::Notify(..) => {}
            }
        }
    }
}
