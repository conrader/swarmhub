//! The shim's endpoint on `<data>/browser-chrome/cdp.sock`: what Playwright's `connectOverCDP` sees as a
//! whole browser. In the box container socat forwards `127.0.0.1:9222` here. `GET /json/version` names the
//! browser WebSocket; on it each CDP message goes through one `Shim` per client (the tab-scope policy), and
//! only the shim's `Action::Extension` calls reach Chrome, over `Link`.
//!
//! One client at a time: a newer one closes the older, and the older client's tabs are let go (`detachAll`)
//! before the newer one attaches any. A client that leaves lets its tabs go too. When Chrome goes away, or a
//! call fails as `DISCONNECTED` (Chrome silent for 30 s), every waiting request answers that text and the
//! client is closed, so Playwright starts again on a fresh browser.

use super::{
    DISCONNECTED, Link, NOT_CONNECTED,
    shim::{Action, Reply, Shim},
};
use axum::{
    Json, Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket, close_code},
    },
    response::Response,
    routing::get,
};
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
        mpsc, oneshot,
    },
};

const BROWSER_PATH: &str = "/devtools/browser/swarmhub";
/// The address Playwright uses inside the box container, where socat listens.
const BROWSER_URL: &str = "ws://127.0.0.1:9222/devtools/browser/swarmhub";
const REPLACED: &str = "Another client took over Konrad's Chrome.";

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
    // The box container's socat runs as another user. On the host the data folder above stays private.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
    let app = router(Arc::new(Endpoint {
        link,
        current: Mutex::default(),
    }));
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            eprintln!("Konrad's Chrome has no CDP endpoint any more: {error}");
        }
    });
    Ok(())
}

struct Endpoint {
    link: Arc<Link>,
    /// The client that has the browser. Held across the `detachAll` that hands the browser over, so a newer
    /// client never attaches while an older one's tabs are still being let go.
    current: Mutex<Current>,
}

#[derive(Default)]
struct Current {
    generation: u64,
    /// Closes the current client.
    kick: Option<oneshot::Sender<()>>,
}

fn router(endpoint: Arc<Endpoint>) -> Router {
    Router::new()
        .route("/json/version", get(version))
        .route("/json/version/", get(version))
        .route("/json", get(list))
        .route("/json/list", get(list))
        .route("/json/list/", get(list))
        .route(BROWSER_PATH, get(upgrade))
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

async fn version(State(endpoint): State<Arc<Endpoint>>) -> Json<Value> {
    Json(json!({
        "Browser": product(endpoint.link.user_agent().as_deref()),
        "Protocol-Version": "1.3",
        "webSocketDebuggerUrl": BROWSER_URL,
    }))
}

/// Targets are never listed over HTTP; the client learns the group's tabs through `Target.setAutoAttach`.
async fn list() -> Json<Value> {
    Json(json!([]))
}

async fn upgrade(State(endpoint): State<Arc<Endpoint>>, websocket: WebSocketUpgrade) -> Response {
    websocket.on_upgrade(move |socket| session(endpoint, socket))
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
    /// Chrome went away or stopped answering (the shim's `close`): nothing to let go.
    Closed,
}

fn gone() -> Reply {
    Reply::Event(json!({"event":"gone"}))
}

async fn session(endpoint: Arc<Endpoint>, mut socket: WebSocket) {
    let link = endpoint.link.clone();
    // Subscribed before anything is asked of Chrome, so its going away is never missed.
    let mut events = link.events();
    if !link.status().connected {
        return close(&mut socket, close_code::ERROR, NOT_CONNECTED).await;
    }
    let (kick, mut kicked) = oneshot::channel();
    let generation = {
        let mut current = endpoint.current.lock().await;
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
        serve(&link, shim, &mut socket, &mut events, &mut kicked).await
    } else {
        close(&mut socket, close_code::ERROR, NOT_CONNECTED).await;
        End::Closed
    };
    match end {
        End::Replaced => close(&mut socket, close_code::NORMAL, REPLACED).await,
        End::Left | End::Closed => {
            let mut current = endpoint.current.lock().await;
            if current.generation == generation {
                current.kick = None;
                if matches!(end, End::Left) {
                    // Held while Chrome lets go, so a newer client waits for it.
                    let _ = link.call("detachAll", json!({})).await;
                }
            }
        }
    }
}

/// The client's CDP session through the shim, until the client leaves, a newer one takes over, or Chrome
/// goes away.
async fn serve(
    link: &Arc<Link>,
    mut shim: Shim,
    socket: &mut WebSocket,
    events: &mut tokio::sync::broadcast::Receiver<Value>,
    kicked: &mut oneshot::Receiver<()>,
) -> End {
    let (answered, mut answers) = mpsc::unbounded_channel::<(u64, Result<Value, String>)>();
    loop {
        let actions = tokio::select! {
            biased;
            _ = &mut *kicked => return End::Replaced,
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
                // Chrome went away, or stayed silent for 30 s (a sleeping Mac): the client is closed too.
                let dropped = matches!(&value, Err(e) if e == DISCONNECTED || e == NOT_CONNECTED);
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
