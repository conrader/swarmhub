use crate::{Workspace, sessions::SessionBackend, token_matches};
use axum::{
    Router,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};

const DATA: u8 = 0;
const CREDIT: u8 = 1;
const CLOSE: u8 = 2;
const RESIZE: u8 = 3;
const FOCUS: u8 = 4;
const MAX_FRAME: usize = 16 * 1024 * 1024;
const WINDOW: u32 = 256 * 1024;
const WS_INPUT_LIMIT: usize = 1024 * 1024;

pub fn routes() -> Router<Workspace> {
    Router::new()
        .route("/attach/{id}/{created}", get(upgrade))
        .route("/terminal-preview", get(|| async { axum::response::Html(include_str!("../web/terminal-preview.html")) }))
        .route("/terminal-preview.js", get(|| async { js(include_str!("../web/terminal-preview.js")) }))
        .route(
            "/chat-model.js",
            get(|| async { js(include_str!("../web/chat-model.js")) }),
        )
        .route(
            "/chat-terminal",
            get(|| async { axum::response::Html(include_str!("../web/chat-terminal.html")) }),
        )
        .route(
            "/terminal.js",
            get(|| async { js(include_str!("../web/terminal.js")) }),
        )
        .route(
            "/vendor/xterm.js",
            get(|| async { js(include_str!("../web/vendor/xterm.js")) }),
        )
        .route(
            "/vendor/addon-fit.js",
            get(|| async { js(include_str!("../web/vendor/addon-fit.js")) }),
        )
        .route(
            "/vendor/xterm.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/vendor/xterm.css"),
                )
            }),
        )
}

fn js(content: &'static str) -> ([(header::HeaderName, &'static str); 1], &'static str) {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        content,
    )
}

// The native web view loads these public assets on its loopback SSH listener or a configured direct HTTPS remote host.
pub(super) fn forwarded_resource(path: &str, headers: &HeaderMap, remote_hosts: &[String]) -> bool {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let Some(host) = host else { return false };
    let is_loopback = host.rsplit_once(':').is_some_and(|(name, port)| {
        matches!(name, "127.0.0.1" | "localhost")
            && port.parse::<u16>().is_ok_and(|p| p > 0 && p.to_string() == port)
    });
    let is_remote = !is_loopback
        && remote_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(host));
    if !is_loopback && !is_remote {
        return false;
    }
    let expected_origin = if is_loopback {
        format!("http://{host}")
    } else {
        format!("https://{host}")
    };
    let origin_matches = |value: &axum::http::HeaderValue| {
        value
            .to_str()
            .ok()
            .is_some_and(|origin| origin.eq_ignore_ascii_case(&expected_origin))
    };
    // WebKit GETs through a forwarded port or configured remote host carry that authority as Host.
    // Only the observer's geometry read is eligible. The API still requires its bearer token.
    if let Some(agent) = path.strip_prefix("/api/agents/").and_then(|s| s.strip_suffix("/geometry"))
        && let Some((address, created)) = agent.rsplit_once('/')
        && !address.is_empty() && !address.contains('/') && created.parse::<u64>().is_ok()
    {
        return headers.get("x-swarmhub-terminal-preview").is_some_and(|v| v == "1")
            && headers.get(header::ORIGIN).is_none_or(origin_matches);
    }
    // The Mac app's Browser Box viewer, on a fallback port or direct HTTPS remote host: the same rule as the terminal's attach.
    if path.starts_with("/attach/") || path.starts_with("/desktop/session/") {
        return headers.get(header::ORIGIN).is_some_and(origin_matches);
    }
    matches!(path, "/terminal-preview" | "/terminal-preview.js" | "/chat-terminal" | "/terminal.js" | "/chat-model.js"
        | "/vendor/xterm.js" | "/vendor/xterm.css" | "/vendor/addon-fit.js")
}

#[cfg(test)]
#[test]
fn forwarded_terminal_accepts_its_assets_and_same_origin_attach() {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, "127.0.0.1:49152".parse().unwrap());
    assert!(forwarded_resource("/chat-terminal", &headers, &[]));
    assert!(forwarded_resource("/vendor/xterm.js", &headers, &[]));
    assert!(forwarded_resource("/terminal-preview", &headers, &[]) && forwarded_resource("/terminal-preview.js", &headers, &[]));
    assert!(!forwarded_resource("/api/agents/t1/5/geometry", &headers, &[]));
    headers.insert("x-swarmhub-terminal-preview", "1".parse().unwrap());
    assert!(forwarded_resource("/api/agents/t1/5/geometry", &headers, &[]));
    assert!(!forwarded_resource("/api/approvals", &headers, &[]));
    assert!(!forwarded_resource("/attach/t1/5", &headers, &[]));
    headers.insert(header::ORIGIN, "http://127.0.0.1:8787".parse().unwrap());
    assert!(!forwarded_resource("/attach/t1/5", &headers, &[]));
    headers.insert(header::ORIGIN, "http://127.0.0.1:49152".parse().unwrap());
    assert!(forwarded_resource("/attach/t1/5", &headers, &[]));
    assert!(forwarded_resource("/desktop/session/abc", &headers, &[]));
    headers.insert(header::ORIGIN, "http://127.0.0.1:8787".parse().unwrap());
    assert!(!forwarded_resource("/desktop/session/abc", &headers, &[]));
    headers.insert(header::ORIGIN, "http://127.0.0.1:49152".parse().unwrap());
    headers.insert(header::HOST, "external.test:49152".parse().unwrap());
    assert!(!forwarded_resource("/chat-terminal", &headers, &[]));
}

#[cfg(test)]
#[test]
fn forwarded_resource_accepts_configured_remote_host_over_https() {
    let remote_hosts = vec!["box.tail1234.ts.net:8444".to_string()];
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, "box.tail1234.ts.net:8444".parse().unwrap());
    assert!(forwarded_resource("/chat-terminal", &headers, &remote_hosts));
    assert!(forwarded_resource("/terminal-preview", &headers, &remote_hosts));
    assert!(forwarded_resource("/vendor/xterm.js", &headers, &remote_hosts));
    assert!(!forwarded_resource("/api/approvals", &headers, &remote_hosts));
    // Missing Origin is rejected for WebSocket attach & Browser Box desktop sessions.
    assert!(!forwarded_resource("/attach/t1/5", &headers, &remote_hosts));
    assert!(!forwarded_resource("/desktop/session/abc", &headers, &remote_hosts));
    // http:// scheme or mismatched Origin is rejected for remote hosts.
    headers.insert(header::ORIGIN, "http://box.tail1234.ts.net:8444".parse().unwrap());
    assert!(!forwarded_resource("/attach/t1/5", &headers, &remote_hosts));
    assert!(!forwarded_resource("/desktop/session/abc", &headers, &remote_hosts));
    headers.insert(header::ORIGIN, "https://evil.ts.net:8444".parse().unwrap());
    assert!(!forwarded_resource("/attach/t1/5", &headers, &remote_hosts));
    headers.insert("x-swarmhub-terminal-preview", "1".parse().unwrap());
    assert!(!forwarded_resource("/api/agents/t1/5/geometry", &headers, &remote_hosts));
    // Matching https://{host} Origin is accepted for attach, desktop session, and preview geometry.
    headers.insert(header::ORIGIN, "https://box.tail1234.ts.net:8444".parse().unwrap());
    assert!(forwarded_resource("/attach/t1/5", &headers, &remote_hosts));
    assert!(forwarded_resource("/desktop/session/abc", &headers, &remote_hosts));
    assert!(forwarded_resource("/api/agents/t1/5/geometry", &headers, &remote_hosts));
    // Unconfigured remote host is rejected even with matching Origin.
    headers.insert(header::HOST, "other.tail1234.ts.net:8444".parse().unwrap());
    headers.insert(header::ORIGIN, "https://other.tail1234.ts.net:8444".parse().unwrap());
    assert!(!forwarded_resource("/attach/t1/5", &headers, &remote_hosts));
    assert!(!forwarded_resource("/desktop/session/abc", &headers, &remote_hosts));
    assert!(!forwarded_resource("/chat-terminal", &headers, &remote_hosts));
}

#[cfg(test)]
#[test]
fn default_csp_includes_wss_for_configured_remote_host() {
    let remote_hosts = vec!["box.tail1234.ts.net:8444".to_string()];
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, "box.tail1234.ts.net:8444".parse().unwrap());
    let csp = crate::default_csp(8787, &headers, &remote_hosts);
    assert!(csp.contains("connect-src 'self' ws://127.0.0.1:8787 ws://localhost:8787 wss://box.tail1234.ts.net:8444;"));

    headers.insert(header::HOST, "unconfigured.ts.net:8444".parse().unwrap());
    let unconfigured = crate::default_csp(8787, &headers, &remote_hosts);
    assert!(!unconfigured.contains("wss://"));
    assert!(unconfigured.contains("connect-src 'self' ws://127.0.0.1:8787 ws://localhost:8787;"));
}

async fn upgrade(
    State(workspace): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
    headers: HeaderMap,
    websocket: WebSocketUpgrade,
) -> Response {
    let remote_hosts = crate::effective_remote_hosts(&workspace.history);
    if !forwarded_resource("/attach/", &headers, &remote_hosts) {
        return StatusCode::FORBIDDEN.into_response();
    }
    websocket
        .max_message_size(WS_INPUT_LIMIT)
        .max_frame_size(WS_INPUT_LIMIT)
        .on_upgrade(move |socket| session(workspace, id, created, socket))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Connect {
    #[serde(default)]
    observe: bool,
    expected_core: Option<String>,
    token: String,
    cols: u16,
    rows: u16,
}

async fn session(w: Workspace, id: String, created: u64, mut ws: WebSocket) {
    let connect = match timeout(Duration::from_secs(5), ws.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str::<Connect>(&text).ok(),
        _ => None,
    };
    let Some(connect) = connect.filter(|request| token_matches(&request.token, &w.token)) else {
        let _ = ws
            .send(notice(
                "error",
                "The terminal access token was not accepted.",
            ))
            .await;
        return;
    };
    if !valid_size(connect.cols, connect.rows) {
        let _ = ws
            .send(notice(
                "error",
                "The requested terminal size is not supported.",
            ))
            .await;
        return;
    }
    let _interactive = if connect.observe { None } else {
        Some(crate::terminal_gate(&w, &id, created, crate::TerminalAccess::Interactive).read_owned().await)
    };
    if crate::sessions::is_holder_session(&w.history, &id, created).await {
        session_holder(w, id, created, connect, ws).await;
        return;
    }
    let result = timeout(Duration::from_secs(8), async {
        if let Some(expected) = &connect.expected_core {
            if w.core.identify().await.ok()?.core.id != *expected { return None; }
        }
        // A bot's agent, or a terminal that signs an AI program in again.
        let agent = match w.core.get(&id, created).await {
            Ok(agent) => agent,
            Err(_) => w.core.sign_in_terminal(&id, created).await.ok()?,
        };
        agent.require_live().ok()?;
        w.core.attach(
            &agent.address,
            created,
            connect.cols,
            connect.rows,
            connect.observe,
        )
        .await
        .ok().map(|pair| (pair, agent.cols, agent.rows))
    })
    .await;
    let Ok(Some(((core, channel), cols, rows))) = result else {
        let _ = ws
            .send(notice(
                "error",
                "Could not attach to this Herdr session. It may have ended.",
            ))
            .await;
        return;
    };
    if ws.send(Message::Text(json!({"type":"ready","message":"Attached","cols":cols,"rows":rows,"observe":connect.observe}).to_string().into())).await.is_err() {
        return;
    }

    let (mut out, mut input) = ws.split();
    let (mut reader, mut writer) = tokio::io::split(core);
    let uncredited = AtomicU32::new(0);
    let inbound = async {
        while let Some(Ok(message)) = input.next().await {
            match message {
                Message::Binary(bytes) if !bytes.is_empty() => {
                    if connect.observe { break; }
                    if write_frame(&mut writer, channel, DATA, &bytes)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Message::Text(text) => {
                    let Ok(control) = serde_json::from_str(&text) else {
                        break;
                    };
                    if connect.observe && !matches!(control, Control::Credit { .. }) { break; }
                    if send_control(&mut writer, channel, &uncredited, control)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = timeout(
            Duration::from_secs(1),
            write_frame(&mut writer, channel, CLOSE, &[]),
        )
        .await;
    };
    let outbound = async {
        loop {
            let Ok((stream, kind, payload)) = read_frame(&mut reader).await else {
                let _ = out
                    .send(notice(
                        "end",
                        "Connection to Herdr closed. The workspace did not end the session.",
                    ))
                    .await;
                break;
            };
            if stream != channel {
                continue;
            }
            match kind {
                DATA if !payload.is_empty() => {
                    let size = payload.len() as u32;
                    if size > WINDOW || uncredited.fetch_add(size, Ordering::AcqRel) > WINDOW - size
                    {
                        let _ = out
                            .send(notice(
                                "error",
                                "Herdr exceeded the terminal's output window.",
                            ))
                            .await;
                        break;
                    }
                    if out.send(Message::Binary(payload.into())).await.is_err() {
                        break;
                    }
                }
                CLOSE => {
                    let text = match serde_json::from_slice::<Value>(&payload)
                        .ok()
                        .and_then(|value| value.get("exit_code")?.as_i64())
                    {
                        Some(code) => format!("The terminal ended with exit code {code}."),
                        None => "Herdr closed the terminal stream.".into(),
                    };
                    let _ = out.send(notice("end", &text)).await;
                    break;
                }
                _ => {}
            }
        }
    };
    // Cancel the other half only on disconnect; never cancel and resume a partial frame read.
    tokio::select! { () = inbound => {}, () = outbound => {} }
}

/// The program of such a session talks to the workspace over pipes, so there is no screen to show or type into.
const NO_TERMINAL: &str = "This session has no terminal. Read it and write to it in the chat; approvals appear in SwarmHub.";

async fn session_holder(
    w: Workspace,
    id: String,
    created: u64,
    connect: Connect,
    mut ws: WebSocket,
) {
    let holder = crate::sessions::holder_for(&w.history);
    if let Ok(Ok(agent)) = timeout(Duration::from_secs(8), holder.get(&id, created)).await
        && agent.interactive == Some(false)
    {
        let _ = ws.send(notice("error", NO_TERMINAL)).await;
        return;
    }
    let attached = timeout(
        Duration::from_secs(8),
        holder.attach(&id, created, connect.cols, connect.rows, connect.observe),
    )
    .await;
    let Ok(Ok(attachment)) = attached else {
        let _ = ws
            .send(notice(
                "error",
                "Could not attach to this holder session. It may have ended.",
            ))
            .await;
        return;
    };
    let cols = attachment.session.cols;
    let rows = attachment.session.rows;
    if ws
        .send(Message::Text(
            json!({
                "type": "ready",
                "message": "Attached",
                "cols": cols,
                "rows": rows,
                "observe": connect.observe,
                "backend": "holder",
            })
            .to_string()
            .into(),
        ))
        .await
        .is_err()
    {
        let _ = attachment.stream.detach().await;
        return;
    }

    let initial_state = attachment.session.state;
    let initial_exit_code = attachment.session.exit_code;
    let (mut out, mut input) = ws.split();
    let (mut h_reader, mut h_writer) = attachment.stream.into_split();
    let uncredited = AtomicU32::new(0);
    let credit_notify = tokio::sync::Notify::new();

    let inbound = async {
        use crate::holder::protocol::MAX_INPUT_BYTES;
        while let Some(Ok(message)) = input.next().await {
            match message {
                Message::Binary(bytes) if !bytes.is_empty() => {
                    if connect.observe {
                        break;
                    }
                    let mut failed = false;
                    for chunk in bytes.chunks(MAX_INPUT_BYTES) {
                        if h_writer.send_input(chunk).await.is_err() {
                            failed = true;
                            break;
                        }
                    }
                    if failed {
                        break;
                    }
                }
                Message::Text(text) => {
                    let Ok(control) = serde_json::from_str::<Control>(&text) else {
                        break;
                    };
                    if connect.observe && !matches!(control, Control::Credit { .. }) {
                        break;
                    }
                    match control {
                        Control::Credit { bytes } if bytes != 0 => {
                            let mut count = uncredited.load(Ordering::Acquire);
                            let mut invalid = false;
                            loop {
                                let Some(remaining) = count.checked_sub(bytes) else {
                                    invalid = true;
                                    break;
                                };
                                match uncredited.compare_exchange_weak(
                                    count,
                                    remaining,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                ) {
                                    Ok(_) => {
                                        credit_notify.notify_waiters();
                                        break;
                                    }
                                    Err(actual) => count = actual,
                                }
                            }
                            if invalid {
                                break;
                            }
                        }
                        Control::Resize { cols, rows } if valid_size(cols, rows) => {
                            if h_writer.resize(cols, rows).await.is_err() {
                                break;
                            }
                        }
                        Control::Focus { .. } => {}
                        _ => break,
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = timeout(Duration::from_secs(1), h_writer.detach()).await;
    };

    let outbound = async {
        use crate::holder::protocol::{EventKind, ServerStreamFrame, SessionState};
        loop {
            match h_reader.next_frame().await {
                Ok(Some(ServerStreamFrame::PtyData { data_b64, .. })) => {
                    let Ok(payload) = STANDARD.decode(&data_b64) else {
                        continue;
                    };
                    if payload.is_empty() {
                        continue;
                    }
                    if !send_credited_binary(&mut out, &uncredited, &credit_notify, &payload).await
                    {
                        break;
                    }
                }
                Ok(Some(ServerStreamFrame::Event { event })) => match event.kind {
                    EventKind::PipeOutput { data_b64, .. } => {
                        if let Ok(payload) = STANDARD.decode(&data_b64)
                            && !payload.is_empty()
                            && !send_credited_binary(
                                &mut out,
                                &uncredited,
                                &credit_notify,
                                &payload,
                            )
                            .await
                        {
                            break;
                        }
                    }
                    EventKind::Exited { exit_code, .. } => {
                        let text = match exit_code {
                            Some(code) => format!("The terminal ended with exit code {code}."),
                            None => "Session holder closed the terminal stream.".into(),
                        };
                        let _ = out.send(notice("end", &text)).await;
                        break;
                    }
                    _ => {}
                },
                Ok(Some(ServerStreamFrame::Detached { .. })) => {
                    let _ = out
                        .send(notice("end", "Session holder closed the terminal stream."))
                        .await;
                    break;
                }
                Ok(Some(ServerStreamFrame::Error { error })) => {
                    let _ = out.send(notice("error", &error.message)).await;
                    break;
                }
                Ok(Some(ServerStreamFrame::ReplayComplete { .. })) => {
                    if initial_state == SessionState::Exited {
                        let text = match initial_exit_code {
                            Some(code) => format!("The terminal ended with exit code {code}."),
                            None => "Session holder closed the terminal stream.".into(),
                        };
                        let _ = out.send(notice("end", &text)).await;
                        break;
                    }
                }
                Ok(Some(
                    ServerStreamFrame::PtyGap { .. } | ServerStreamFrame::EventGap { .. },
                )) => {}
                Ok(None) | Err(_) => {
                    let _ = out
                        .send(notice(
                            "end",
                            "Connection to session holder closed. The workspace did not end the session.",
                        ))
                        .await;
                    break;
                }
            }
        }
    };

    tokio::select! { () = inbound => {}, () = outbound => {} }
}

async fn send_credited_binary(
    out: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    uncredited: &AtomicU32,
    credit_notify: &tokio::sync::Notify,
    payload: &[u8],
) -> bool {
    let mut offset = 0usize;
    while offset < payload.len() {
        let chunk_len = loop {
            // Pin and enable the waiter BEFORE inspecting `uncredited` so a concurrent
            // `credit_notify.notify_waiters()` can never be lost.
            let notified = credit_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let current = uncredited.load(Ordering::Acquire);
            let avail = WINDOW.saturating_sub(current) as usize;
            if avail > 0 {
                let take = avail.min(payload.len() - offset);
                match uncredited.compare_exchange_weak(
                    current,
                    current + take as u32,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break take,
                    Err(_) => continue,
                }
            }
            notified.await;
        };
        let chunk = payload[offset..offset + chunk_len].to_vec();
        if out.send(Message::Binary(chunk.into())).await.is_err() {
            return false;
        }
        offset += chunk_len;
    }
    true
}

fn notice(kind: &str, message: &str) -> Message {
    Message::Text(json!({"type":kind,"message":message}).to_string().into())
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    Credit { bytes: u32 },
    Resize { cols: u16, rows: u16 },
    Focus { focused: bool },
}

async fn send_control(
    writer: &mut (impl AsyncWrite + Unpin),
    channel: u32,
    uncredited: &AtomicU32,
    control: Control,
) -> io::Result<()> {
    match control {
        Control::Credit { bytes } if bytes != 0 => {
            let mut count = uncredited.load(Ordering::Acquire);
            loop {
                let remaining = count
                    .checked_sub(bytes)
                    .ok_or_else(|| io::Error::other("invalid output credit"))?;
                match uncredited.compare_exchange_weak(
                    count,
                    remaining,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => count = actual,
                }
            }
            write_frame(writer, channel, CREDIT, &bytes.to_le_bytes()).await
        }
        Control::Resize { cols, rows } if valid_size(cols, rows) => {
            let [x, y] = cols.to_le_bytes();
            let [z, w] = rows.to_le_bytes();
            write_frame(writer, channel, RESIZE, &[x, y, z, w]).await
        }
        Control::Focus { focused } => {
            write_frame(writer, channel, FOCUS, &[u8::from(focused)]).await
        }
        _ => Err(io::Error::other("invalid terminal control")),
    }
}

fn valid_size(cols: u16, rows: u16) -> bool {
    (2..=300).contains(&cols) && (1..=120).contains(&rows)
}

pub(crate) async fn attach(
    path: &std::path::Path,
    id: &str,
    created: u64,
    cols: u16,
    rows: u16,
    observe: bool,
) -> io::Result<(BufReader<UnixStream>, u32)> {
    crate::core::calls().record("terminal.attach");
    let mut socket = BufReader::new(UnixStream::connect(path).await?);
    let hello = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"generation\":1,\"framed\":true}}\n";
    socket.write_all(hello).await?;
    let mut line = Vec::new();
    (&mut socket)
        .take(MAX_FRAME as u64)
        .read_until(b'\n', &mut line)
        .await?;
    let result = rpc_result(&line, 1)?;
    if result["generation"] != 1 || result["framed"] != true {
        return Err(io::Error::other("framed attach unsupported"));
    }
    let request = json!({"jsonrpc":"2.0","id":2,"method":"terminal.attach","params":{
        "terminal":id,"cols":cols,"rows":rows,"history":if observe { 0 } else { 250 },"observe":observe
    }});
    write_frame(&mut socket, 0, DATA, request.to_string().as_bytes()).await?;
    let (stream, kind, reply) = read_frame(&mut socket).await?;
    if stream != 0 || kind != DATA {
        return Err(io::Error::other("invalid attach reply"));
    }
    let result = rpc_result(&reply, 2)?;
    if result["terminal"]["address"] != id || result["terminal"]["created_ms"] != created {
        return Err(io::Error::other("attach target changed"));
    }
    let channel = result["channel"]
        .as_u64()
        .and_then(|x| u32::try_from(x).ok())
        .filter(|channel| *channel != 0)
        .ok_or_else(|| io::Error::other("invalid attach channel"))?;
    Ok((socket, channel))
}

fn rpc_result(bytes: &[u8], id: u32) -> io::Result<Value> {
    let mut json: Value = serde_json::from_slice(bytes).map_err(io::Error::other)?;
    if json["jsonrpc"] != "2.0" || json["id"] != id || json.get("error").is_some() {
        return Err(io::Error::other("Herdr refused terminal attach"));
    }
    let result = json["result"].take();
    if !result.is_object() {
        return Err(io::Error::other("invalid attach result"));
    }
    Ok(result)
}

async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    channel: u32,
    kind: u8,
    payload: &[u8],
) -> io::Result<()> {
    let mut header = [0; 9];
    header[..4].copy_from_slice(&channel.to_le_bytes());
    header[4] = kind;
    header[5..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    writer.write_all(&header).await?;
    writer.write_all(payload).await
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<(u32, u8, Vec<u8>)> {
    let mut header: [u8; 9] = [0; 9];
    reader.read_exact(&mut header).await?;
    let channel = u32::from_le_bytes(header[..4].try_into().unwrap());
    let length = u32::from_le_bytes(header[5..].try_into().unwrap()) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::other("oversized Herdr frame"));
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload).await?;
    Ok((channel, header[4], payload))
}

#[cfg(test)]
mod holder_attach_tests {
    use super::*;
    use crate::{
        holder::{
            auth::bind_private_socket,
            protocol::SessionMode,
            server::{HolderConfig, HolderServer},
        },
        sessions::holder::{HolderBackend, set_holder_for_test},
    };
    use std::collections::BTreeMap;
    use tokio::sync::watch;
    use tokio_tungstenite::tungstenite::{Message as WsMsg, client::IntoClientRequest};

    #[tokio::test]
    async fn websocket_attach_routes_holder_sessions_without_core() {
        let hdir = tempfile::Builder::new()
            .prefix("shld-ws-")
            .tempdir_in("/tmp")
            .unwrap();
        let hsock = hdir.path().join("st").join("h.sock");
        let hlistener = bind_private_socket(&hsock).unwrap();
        let hserver = HolderServer::new(HolderConfig::default()).unwrap();
        let (htx, hrx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = hserver.serve(hlistener, hrx).await;
        });

        let (_jdir, history) = crate::bots::testing::journal(&["Main"]);
        let backend = HolderBackend::new(hsock.clone(), 1, "ws-attach", Some(history.clone()));
        let term = backend
            .spawn_direct(
                "ws-pty".into(),
                "lk-ws-pty-1".into(),
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "printf 'HOLDER-WS-READY\\n'; read line; printf 'ECHO:%s\\n' \"$line\"; sleep 2".into(),
                ],
                None,
                BTreeMap::new(),
                SessionMode::Pty { cols: 80, rows: 24 },
                BTreeMap::new(),
            )
            .await
            .unwrap();
        set_holder_for_test(&history, backend.clone());

        // Start axum server with a non-existent Core socket to prove Core is never touched.
        let core_sock = hdir.path().join("unused-core.sock");
        let core_listener = tokio::net::UnixListener::bind(&core_sock).unwrap();
        let mut w = crate::steer_turn_tests::test_workspace(core_sock, history);
        w.token = "a".repeat(64);
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        w.port = port;
        let app = routes().with_state(w.clone());
        let srv = tokio::spawn(async move { axum::serve(tcp, app).await.unwrap() });

        let url = format!("ws://127.0.0.1:{port}/attach/{}/{}", term.address, term.created_ms);
        let mut req = url.into_client_request().unwrap();
        req.headers_mut()
            .insert("Origin", format!("http://127.0.0.1:{port}").parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        ws.send(WsMsg::Text(
            json!({
                "observe": false,
                "token": w.token,
                "cols": 90,
                "rows": 28,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        // First frame must be ready with backend="holder".
        let ready = timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let ready_json: Value = serde_json::from_str(ready.to_text().unwrap()).unwrap();
        assert_eq!(ready_json["type"], "ready");
        assert_eq!(ready_json["backend"], "holder");

        // Send interactive input and confirm we receive both initial output and echoed input.
        ws.send(WsMsg::Binary(b"ping-holder\n".to_vec().into()))
            .await
            .unwrap();
        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(msg))) = timeout(Duration::from_millis(200), ws.next()).await
                && let WsMsg::Binary(bytes) = msg
            {
                collected.push_str(&String::from_utf8_lossy(&bytes));
                if collected.contains("HOLDER-WS-READY") && collected.contains("ECHO:ping-holder") {
                    break;
                }
            }
        }
        assert!(
            collected.contains("HOLDER-WS-READY") && collected.contains("ECHO:ping-holder"),
            "unexpected ws output: {collected:?}"
        );
        let _ = ws.close(None).await;

        // Verify Core socket was never contacted.
        assert!(
            timeout(Duration::from_millis(50), core_listener.accept())
                .await
                .is_err()
        );
        let _ = backend.end_session(&term).await;
        srv.abort();
        let _ = htx.send(true);
    }

    #[tokio::test]
    async fn websocket_attach_backpressure_handles_buffered_output_exceeding_window() {
        use crate::holder::{client::HolderClient, protocol::SpawnRequest};

        let hdir = tempfile::Builder::new()
            .prefix("shld-ws-bp-")
            .tempdir_in("/tmp")
            .unwrap();
        let hsock = hdir.path().join("st").join("h.sock");
        let hlistener = bind_private_socket(&hsock).unwrap();
        let hserver = HolderServer::new(HolderConfig::default()).unwrap();
        let (htx, hrx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = hserver.serve(hlistener, hrx).await;
        });

        // Spawn PTY with 512 KiB ring and emit > 320 KiB (> WINDOW = 256 KiB) BEFORE attaching.
        let mut hclient = HolderClient::connect(&hsock, "bp-test", Some(1))
            .await
            .unwrap();
        let spawned = hclient
            .spawn(&SpawnRequest {
                launch_key: "lk-ws-bp-1".into(),
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "dd if=/dev/zero bs=1024 count=320 2>/dev/null | tr '\\0' 'X'; printf '\\nBP-DONE\\n'; sleep 10".into(),
                ],
                cwd: None,
                env: BTreeMap::new(),
                clear_env: false,
                mode: SessionMode::Pty { cols: 80, rows: 24 },
                labels: BTreeMap::from([("swarmhub.name".into(), "ws-bp".into())]),
                pty_ring_bytes: Some(512 * 1024),
                spool_max_events: None,
                spool_max_bytes: None,
            })
            .await
            .unwrap();
        let sid = spawned.session.session_id.clone();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let info = hclient.get(&sid).await.unwrap();
            if info
                .pty_cursor
                .is_some_and(|c| c.end_offset > WINDOW as u64 + 1024)
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for >WINDOW PTY output"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        hclient.detach().await.unwrap();

        let (_jdir, history) = crate::bots::testing::journal(&["Main"]);
        let backend = HolderBackend::new(hsock.clone(), 2, "ws-bp", Some(history.clone()));
        backend.recover_startup().await.unwrap();
        set_holder_for_test(&history, backend.clone());

        let core_sock = hdir.path().join("unused-core.sock");
        let mut w = crate::steer_turn_tests::test_workspace(core_sock, history);
        w.token = "b".repeat(64);
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        w.port = port;
        let app = routes().with_state(w.clone());
        let srv = tokio::spawn(async move { axum::serve(tcp, app).await.unwrap() });

        let url = format!(
            "ws://127.0.0.1:{port}/attach/{}/{}",
            spawned.session.session_id, spawned.session.created_ms
        );
        let mut req = url.into_client_request().unwrap();
        req.headers_mut()
            .insert("Origin", format!("http://127.0.0.1:{port}").parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        ws.send(WsMsg::Text(
            json!({
                "observe": true,
                "token": w.token,
                "cols": 80,
                "rows": 24,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        let ready = timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let ready_json: Value = serde_json::from_str(ready.to_text().unwrap()).unwrap();
        assert_eq!(ready_json["type"], "ready");

        let mut total_bytes = 0usize;
        let mut tail = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            let msg = timeout(Duration::from_secs(2), ws.next())
                .await
                .expect("timed out waiting for backpressured chunk")
                .expect("ws closed early")
                .unwrap();
            match msg {
                WsMsg::Binary(bytes) => {
                    total_bytes += bytes.len();
                    let s = String::from_utf8_lossy(&bytes);
                    tail.push_str(&s);
                    if tail.len() > 256 {
                        tail = tail.split_off(tail.len() - 256);
                    }
                    ws.send(WsMsg::Text(
                        json!({"type": "credit", "bytes": bytes.len() as u32})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                    if tail.contains("BP-DONE") {
                        break;
                    }
                }
                WsMsg::Text(t) => {
                    panic!("unexpected text frame during >WINDOW replay: {t}");
                }
                _ => {}
            }
        }
        assert!(
            total_bytes > WINDOW as usize,
            "expected >WINDOW ({WINDOW}) bytes, got {total_bytes}"
        );
        assert!(
            tail.contains("BP-DONE"),
            "missing BP-DONE sentinel in tail: {tail:?}"
        );

        let _ = ws.close(None).await;
        let term = backend
            .get(&spawned.session.session_id, spawned.session.created_ms)
            .await
            .unwrap();
        let _ = backend.end_session(&term).await;
        srv.abort();
        let _ = htx.send(true);
    }

    #[tokio::test]
    async fn websocket_attach_to_exited_pty_replays_history_and_emits_end() {
        let hdir = tempfile::Builder::new()
            .prefix("shld-ws-ex-")
            .tempdir_in("/tmp")
            .unwrap();
        let hsock = hdir.path().join("st").join("h.sock");
        let hlistener = bind_private_socket(&hsock).unwrap();
        let hserver = HolderServer::new(HolderConfig::default()).unwrap();
        let (htx, hrx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = hserver.serve(hlistener, hrx).await;
        });

        let (_jdir, history) = crate::bots::testing::journal(&["Main"]);
        let backend = HolderBackend::new(hsock.clone(), 1, "ws-exited", Some(history.clone()));
        let term = backend
            .spawn_direct(
                "ws-exited-pty".into(),
                "lk-ws-exited-1".into(),
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "printf 'EXITED-PTY-HISTORY\\n'; exit 42".into(),
                ],
                None,
                BTreeMap::new(),
                SessionMode::Pty { cols: 80, rows: 24 },
                BTreeMap::new(),
            )
            .await
            .unwrap();
        set_holder_for_test(&history, backend.clone());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let current = backend.get(&term.address, term.created_ms).await.unwrap();
            if current.state == "exited" {
                assert_eq!(current.exit_code, Some(42));
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "PTY child did not exit in time"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let core_sock = hdir.path().join("unused-core.sock");
        let mut w = crate::steer_turn_tests::test_workspace(core_sock, history);
        w.token = "c".repeat(64);
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        w.port = port;
        let app = routes().with_state(w.clone());
        let srv = tokio::spawn(async move { axum::serve(tcp, app).await.unwrap() });

        let url = format!(
            "ws://127.0.0.1:{port}/attach/{}/{}",
            term.address, term.created_ms
        );
        let mut req = url.into_client_request().unwrap();
        req.headers_mut()
            .insert("Origin", format!("http://127.0.0.1:{port}").parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        ws.send(WsMsg::Text(
            json!({
                "observe": true,
                "token": w.token,
                "cols": 80,
                "rows": 24,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        let ready = timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let ready_json: Value = serde_json::from_str(ready.to_text().unwrap()).unwrap();
        assert_eq!(ready_json["type"], "ready");

        let mut collected = String::new();
        let mut saw_end = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let msg = timeout(Duration::from_secs(2), ws.next())
                .await
                .expect("attaching to already-exited PTY hung instead of emitting end")
                .expect("ws closed before end")
                .unwrap();
            match msg {
                WsMsg::Binary(bytes) => {
                    collected.push_str(&String::from_utf8_lossy(&bytes));
                    ws.send(WsMsg::Text(
                        json!({"type": "credit", "bytes": bytes.len() as u32})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                }
                WsMsg::Text(text) => {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    if v["type"] == "end" {
                        saw_end = Some(v["message"].as_str().unwrap_or_default().to_owned());
                        break;
                    }
                    panic!("unexpected text frame: {text}");
                }
                _ => {}
            }
        }
        assert!(
            collected.contains("EXITED-PTY-HISTORY"),
            "expected replayed PTY output under observe=true, got {collected:?}"
        );
        let end_msg = saw_end.expect("expected end frame for already-exited PTY session");
        assert!(
            end_msg.contains("exit code 42"),
            "expected exit code 42 in end notice, got {end_msg:?}"
        );

        let _ = ws.close(None).await;
        let _ = backend.end_session(&term).await;
        srv.abort();
        let _ = htx.send(true);
    }

    #[tokio::test]
    async fn websocket_attach_chunks_large_binary_input_exceeding_max_input_bytes() {
        use crate::holder::protocol::MAX_INPUT_BYTES;

        let hdir = tempfile::Builder::new()
            .prefix("shld-ws-in-")
            .tempdir_in("/tmp")
            .unwrap();
        let hsock = hdir.path().join("st").join("h.sock");
        let hlistener = bind_private_socket(&hsock).unwrap();
        let hserver = HolderServer::new(HolderConfig::default()).unwrap();
        let (htx, hrx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = hserver.serve(hlistener, hrx).await;
        });

        let payload_len = MAX_INPUT_BYTES + 45_056; // 300 KiB > 256 KiB
        let (_jdir, history) = crate::bots::testing::journal(&["Main"]);
        let backend = HolderBackend::new(hsock.clone(), 1, "ws-large-in", Some(history.clone()));
        let term = backend
            .spawn_direct(
                "ws-large-in".into(),
                "lk-ws-large-in-1".into(),
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    format!(
                        "stty raw -echo; printf 'RAW_READY\\n'; bytes=$(head -c {payload_len} | wc -c | tr -d ' '); printf 'GOT_BYTES:%s\\n' \"$bytes\"; sleep 2"
                    ),
                ],
                None,
                BTreeMap::new(),
                SessionMode::Pty { cols: 80, rows: 24 },
                BTreeMap::new(),
            )
            .await
            .unwrap();
        set_holder_for_test(&history, backend.clone());

        let core_sock = hdir.path().join("unused-core.sock");
        let mut w = crate::steer_turn_tests::test_workspace(core_sock, history);
        w.token = "d".repeat(64);
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        w.port = port;
        let app = routes().with_state(w.clone());
        let srv = tokio::spawn(async move { axum::serve(tcp, app).await.unwrap() });

        let url = format!(
            "ws://127.0.0.1:{port}/attach/{}/{}",
            term.address, term.created_ms
        );
        let mut req = url.into_client_request().unwrap();
        req.headers_mut()
            .insert("Origin", format!("http://127.0.0.1:{port}").parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        ws.send(WsMsg::Text(
            json!({
                "observe": false,
                "token": w.token,
                "cols": 80,
                "rows": 24,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        let ready = timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let ready_json: Value = serde_json::from_str(ready.to_text().unwrap()).unwrap();
        assert_eq!(ready_json["type"], "ready");

        // Wait until the PTY switches to raw -echo before sending the >256 KiB paste.
        let mut collected = String::new();
        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !collected.contains("RAW_READY") && tokio::time::Instant::now() < ready_deadline {
            let msg = timeout(Duration::from_secs(2), ws.next())
                .await
                .expect("timed out waiting for RAW_READY")
                .expect("ws closed before RAW_READY")
                .unwrap();
            if let WsMsg::Binary(bytes) = msg {
                collected.push_str(&String::from_utf8_lossy(&bytes));
                ws.send(WsMsg::Text(
                    json!({"type": "credit", "bytes": bytes.len() as u32})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }
        }
        assert!(collected.contains("RAW_READY"), "missing RAW_READY: {collected:?}");

        // Send a single >256 KiB binary WebSocket message; session_holder must chunk it cleanly.
        let large_paste = vec![b'P'; payload_len];
        ws.send(WsMsg::Binary(large_paste.into())).await.unwrap();

        let expected = format!("GOT_BYTES:{payload_len}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            let msg = timeout(Duration::from_secs(8), ws.next())
                .await
                .expect("timed out waiting for chunked input echo")
                .expect("ws closed early")
                .unwrap();
            match msg {
                WsMsg::Binary(bytes) => {
                    collected.push_str(&String::from_utf8_lossy(&bytes));
                    ws.send(WsMsg::Text(
                        json!({"type": "credit", "bytes": bytes.len() as u32})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                    if collected.contains(&expected) {
                        break;
                    }
                }
                WsMsg::Text(text) => {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    if v["type"] == "end" {
                        break;
                    }
                    panic!("unexpected text frame during >256 KiB input: {text}");
                }
                _ => {}
            }
        }
        assert!(
            collected.contains(&expected),
            "expected {expected:?} in output, got {collected:?}"
        );

        let _ = ws.close(None).await;
        let _ = backend.end_session(&term).await;
        srv.abort();
        let _ = htx.send(true);
    }
}
