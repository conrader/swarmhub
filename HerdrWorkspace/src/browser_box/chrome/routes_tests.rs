use super::{CODE_INVALID, DISCONNECTED, EXTENSION_ID, Mode, mode, pairing};
use crate::browser_box::Boxes;
use crate::{
    Workspace,
    bots::testing::{id_of, journal},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{self, Message, client::IntoClientRequest},
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WAIT: Duration = Duration::from_secs(10);
const SOCKET: &str = "/api/browser-chrome/socket";

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A bridge on a loopback port with the given bots (the first is the main bot, so it holds the browser).
/// Also the end-to-end test's bridge (`e2e_tests`).
pub(super) struct Rig {
    _journal: tempfile::TempDir,
    pub(super) w: Workspace,
    pub(super) port: u16,
    http: reqwest::Client,
    server: JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub(super) async fn rig(names: &[&str]) -> Rig {
    let (journal_dir, history) = journal(names);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let w = Workspace {
        core: crate::Core(journal_dir.path().join("core.sock")),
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
        // Holder changes and disable return box status. Keep those probes off the host Docker daemon.
        browser_boxes: Arc::new(Boxes::with_folders(Vec::new())),
        port,
        token: TOKEN.into(),
    };
    let data = crate::browser_box::data(&w);
    std::fs::create_dir_all(data).unwrap();
    let mut settings = crate::browser_box::settings(data);
    settings.enabled = true;
    crate::browser_box::save(data, &settings).unwrap();
    let app = crate::workspace_router(w.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    Rig {
        _journal: journal_dir,
        w,
        port,
        http,
        server,
    }
}

fn extension() -> String {
    format!("chrome-extension://{EXTENSION_ID}")
}

async fn answer(response: reqwest::Response) -> (u16, Value) {
    let status = response.status().as_u16();
    (
        status,
        serde_json::from_slice(&response.bytes().await.unwrap()).unwrap_or(Value::Null),
    )
}

impl Rig {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
    async fn get(&self, path: &str) -> (u16, Value) {
        answer(
            self.http
                .get(self.url(path))
                .bearer_auth(TOKEN)
                .send()
                .await
                .unwrap(),
        )
        .await
    }
    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let response = self
            .http
            .post(self.url(path))
            .bearer_auth(TOKEN)
            .header("origin", format!("http://127.0.0.1:{}", self.port))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        answer(response).await
    }
    async fn status(&self) -> Value {
        let (code, body) = self.get("/api/browser-chrome").await;
        assert_eq!(code, 200, "{body}");
        body
    }
    async fn code(&self) -> String {
        let (status, body) = self.post("/api/browser-chrome/code", json!({})).await;
        assert_eq!(status, 200, "{body}");
        assert!(body["expires_ms"].as_i64().unwrap() > crate::history::now());
        body["code"].as_str().unwrap().to_string()
    }
    /// A WebSocket upgrade with this Origin and, when given, this Host instead of the loopback one.
    async fn open_as(&self, origin: &str, host: Option<&str>) -> Result<Socket, u16> {
        let tcp = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let mut request = format!("ws://127.0.0.1:{}{SOCKET}", self.port)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
        if let Some(host) = host {
            request.headers_mut().insert("host", host.parse().unwrap());
        }
        match tokio_tungstenite::client_async(request, MaybeTlsStream::Plain(tcp)).await {
            Ok((socket, _)) => Ok(socket),
            Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
            Err(error) => panic!("upgrade failed: {error}"),
        }
    }
    async fn open(&self) -> Socket {
        self.open_as(&extension(), None)
            .await
            .expect("the extension's upgrade is accepted")
    }
    fn paired_token(&self) -> String {
        pairing::pair(&self.w.history.db().unwrap(), "Konrad's Mac", &id_of("ana")).unwrap()
    }
    /// A socket that said hello with this token and was welcomed.
    async fn connected(&self, token: &str) -> Socket {
        let mut socket = self.open().await;
        send(
            &mut socket,
            json!({"type":"hello","token":token,"version":"1.0.0"}),
        )
        .await;
        assert_eq!(recv(&mut socket).await.unwrap()["type"], "welcome");
        socket
    }
}

async fn send(socket: &mut Socket, message: Value) {
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
}

/// The next JSON message, or None once the server closed the socket.
async fn recv_within(socket: &mut Socket, wait: Duration) -> Option<Value> {
    loop {
        match tokio::time::timeout(wait, socket.next())
            .await
            .expect("the server answers in time")
        {
            Some(Ok(Message::Text(text))) => return Some(serde_json::from_str(&text).unwrap()),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
            Some(Ok(_)) => {}
        }
    }
}

async fn recv(socket: &mut Socket) -> Option<Value> {
    recv_within(socket, WAIT).await
}

fn is_hex64(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

#[tokio::test]
async fn socket_refuses_a_page_origin() {
    let r = rig(&["ana"]).await;
    assert_eq!(r.open_as("http://evil.test", None).await.err(), Some(403));
    assert_eq!(
        r.open_as(&format!("http://127.0.0.1:{}", r.port), None)
            .await
            .err(),
        Some(403)
    );
}

#[tokio::test]
async fn socket_refuses_another_extension() {
    let r = rig(&["ana"]).await;
    let other = format!("chrome-extension://{}", "b".repeat(32));
    assert_eq!(r.open_as(&other, None).await.err(), Some(403));
}

#[tokio::test]
async fn socket_refuses_an_unconfigured_host() {
    let r = rig(&["ana"]).await;
    assert_eq!(
        r.open_as(&extension(), Some("other.ts.net")).await.err(),
        Some(403)
    );
}

#[tokio::test]
async fn socket_refuses_a_bad_token() {
    let r = rig(&["ana"]).await;
    r.paired_token();
    let mut socket = r.open().await;
    send(
        &mut socket,
        json!({"type":"hello","token":"0".repeat(64),"version":"1.0.0"}),
    )
    .await;
    let refused = recv(&mut socket).await.unwrap();
    assert_eq!(refused["type"], "refused", "{refused}");
    assert_eq!(refused["code"], "not_paired", "{refused}");
    assert!(refused["reason"].as_str().is_some_and(|r| !r.is_empty()));
    assert_eq!(recv(&mut socket).await, None);
    assert_eq!(r.status().await["connected"], false);
    // Anything but hello or pair is refused too.
    let mut socket = r.open().await;
    send(&mut socket, json!({"type":"hi"})).await;
    let refused = recv(&mut socket).await.unwrap();
    assert_eq!(
        (refused["type"].clone(), refused["code"].clone()),
        (json!("refused"), json!("bad_first"))
    );
    assert_eq!(recv(&mut socket).await, None);
}

/// Only an unknown or revoked token is `not_paired` (the extension forgets its token only then): no holder and
/// a store that cannot be read have their own codes.
#[tokio::test]
async fn refusals_say_why_in_a_code() {
    let r = rig(&["ana"]).await;
    let token = r.paired_token();
    let code = r.code().await;
    let hello = || json!({"type":"hello","token":token,"version":"1"});

    r.w.history
        .db()
        .unwrap()
        .execute("UPDATE bots SET main=0", [])
        .unwrap();
    let mut socket = r.open().await;
    send(&mut socket, hello()).await;
    let refused = recv(&mut socket).await.unwrap();
    assert_eq!(refused["code"], "no_holder", "{refused}");
    assert_eq!(refused["reason"], "No bot on this server has the browser.");

    r.w.history
        .db()
        .unwrap()
        .execute("ALTER TABLE bot_state RENAME TO bot_state_away", [])
        .unwrap();
    let mut socket = r.open().await;
    send(&mut socket, hello()).await;
    let refused = recv(&mut socket).await.unwrap();
    assert_eq!(
        refused["code"], "unavailable",
        "a store error is not 'not paired': {refused}"
    );
    let mut socket = r.open().await;
    send(&mut socket, json!({"type":"pair","code":code,"mac":"Mac"})).await;
    let refused = recv(&mut socket).await.unwrap();
    assert_eq!(refused["code"], "no_holder", "{refused}");
}

#[tokio::test]
async fn hello_with_a_token_connects() {
    let r = rig(&["ana"]).await;
    let token = r.paired_token();
    let mut socket = r.open().await;
    let agent = "Mozilla/5.0 (Macintosh) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.86 Safari/537.36";
    send(
        &mut socket,
        json!({"type":"hello","token":token,"version":"1.0.0","userAgent":agent}),
    )
    .await;
    assert_eq!(
        recv(&mut socket).await,
        Some(json!({"type":"welcome","bot":"ana","group":"SwarmHub · ana"}))
    );
    // Chrome's user agent is kept for the CDP endpoint (`Browser.getVersion`, `/json/version`).
    assert_eq!(
        r.w.browser_boxes.chrome.user_agent().as_deref(),
        Some(agent)
    );
    let status = r.status().await;
    assert_eq!(status["connected"], true, "{status}");
    assert_eq!(status["paired"]["mac"], "Konrad's Mac");
    assert_eq!(status["bot"], id_of("ana"));
    assert_eq!(status["extension_id"], EXTENSION_ID);
    // The extension's own state shows in the status.
    send(
        &mut socket,
        json!({"event":"state","paused":true,"attached":2}),
    )
    .await;
    send(&mut socket, json!({"event":"ping"})).await;
    let deadline = tokio::time::Instant::now() + WAIT;
    while r.status().await["paused"] != true {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the state never arrived"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let status = r.status().await;
    assert_eq!(
        (status["paused"].clone(), status["attached"].clone()),
        (json!(true), json!(2))
    );
    assert!(r.w.browser_boxes.chrome.status().paused_since_ms.is_some());
    // Asking to unpause shows a note and reaches the extension; switching Pause off clears it.
    r.w.browser_boxes.chrome.ask_unpause("ana");
    assert_eq!(
        recv(&mut socket).await,
        Some(json!({"method":"askUnpause","params":{"bot":"ana"}}))
    );
    assert_eq!(
        r.status().await["unpause_asked"],
        "ana asks you to switch Pause off in Chrome."
    );
    send(
        &mut socket,
        json!({"event":"state","paused":false,"attached":0}),
    )
    .await;
    while r.status().await["paused"] != false {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the state never arrived"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(r.status().await["unpause_asked"], Value::Null);
}

#[tokio::test]
async fn pairing_waits_for_allow() {
    let r = rig(&["ana"]).await;
    let code = r.code().await;
    let mut socket = r.open().await;
    send(
        &mut socket,
        json!({"type":"pair","code":code,"mac":"Konrad's Mac"}),
    )
    .await;
    assert_eq!(
        recv(&mut socket).await,
        Some(json!({"type":"waiting","bot":"ana"}))
    );
    let request = r.status().await["pairing_request"].clone();
    assert_eq!(request["mac"], "Konrad's Mac", "{request}");
    assert_eq!(request["bot"], "ana");
    let id = request["id"].as_str().unwrap().to_string();
    assert_eq!(id.len(), 16);
    assert_eq!(
        r.post(
            "/api/browser-chrome/pairing/0000000000000000",
            json!({"allow":true})
        )
        .await
        .0,
        409
    );
    assert_eq!(
        r.post(
            &format!("/api/browser-chrome/pairing/{id}"),
            json!({"allow":true})
        )
        .await
        .0,
        202
    );
    let paired = recv(&mut socket).await.unwrap();
    assert_eq!(paired["type"], "paired", "{paired}");
    assert_eq!(
        (paired["bot"].clone(), paired["group"].clone()),
        (json!("ana"), json!("SwarmHub · ana"))
    );
    let token = paired["token"].as_str().unwrap();
    assert!(is_hex64(token));
    let found = pairing::check(&r.w.history.db().unwrap(), token)
        .unwrap()
        .unwrap();
    assert_eq!(found.mac, "Konrad's Mac");
    let status = r.status().await;
    assert_eq!(
        (
            status["connected"].clone(),
            status["pairing_request"].clone()
        ),
        (json!(true), Value::Null)
    );
    // The session goes on as after a welcome.
    send(&mut socket, json!({"event":"ping"})).await;
    assert_eq!(r.status().await["connected"], true);
}

#[tokio::test]
async fn deny_closes_the_pairing_socket() {
    let r = rig(&["ana"]).await;
    let code = r.code().await;
    let mut socket = r.open().await;
    send(
        &mut socket,
        json!({"type":"pair","code":code,"mac":"Konrad's Mac"}),
    )
    .await;
    assert_eq!(
        recv(&mut socket).await,
        Some(json!({"type":"waiting","bot":"ana"}))
    );
    let id = r.status().await["pairing_request"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        r.post(
            &format!("/api/browser-chrome/pairing/{id}"),
            json!({"allow":false})
        )
        .await
        .0,
        202
    );
    assert_eq!(recv(&mut socket).await.unwrap()["type"], "refused");
    assert_eq!(recv(&mut socket).await, None);
    assert_eq!(pairing::paired(&r.w.history.db().unwrap()).unwrap(), None);
    assert_eq!(r.status().await["pairing_request"], Value::Null);
}

#[tokio::test]
async fn a_used_code_is_refused() {
    let r = rig(&["ana"]).await;
    let code = r.code().await;
    let mut first = r.open().await;
    send(
        &mut first,
        json!({"type":"pair","code":code,"mac":"Konrad's Mac"}),
    )
    .await;
    assert_eq!(
        recv(&mut first).await,
        Some(json!({"type":"waiting","bot":"ana"}))
    );
    let mut second = r.open().await;
    send(
        &mut second,
        json!({"type":"pair","code":code,"mac":"Konrad's Mac"}),
    )
    .await;
    assert_eq!(
        recv(&mut second).await,
        Some(json!({"type":"refused","code":"code_invalid","reason":CODE_INVALID}))
    );
    assert_eq!(recv(&mut second).await, None);
    // A Mac name that is too long is refused before the code is used.
    let fresh = r.code().await;
    let mut long = r.open().await;
    send(
        &mut long,
        json!({"type":"pair","code":fresh,"mac":"M".repeat(65)}),
    )
    .await;
    assert_eq!(recv(&mut long).await.unwrap()["type"], "refused");
    let mut ok = r.open().await;
    send(&mut ok, json!({"type":"pair","code":fresh,"mac":"Mac"})).await;
    assert_eq!(
        recv(&mut ok).await,
        Some(json!({"type":"waiting","bot":"ana"}))
    );
    // A newer request denies the older one.
    assert_eq!(recv(&mut first).await.unwrap()["type"], "refused");
}

#[tokio::test]
async fn pairing_again_kicks_the_old_socket() {
    let r = rig(&["ana"]).await;
    let old = r.paired_token();
    let mut a = r.connected(&old).await;
    let mut events = r.w.browser_boxes.chrome.events();
    let code = r.code().await;
    let mut b = r.open().await;
    send(
        &mut b,
        json!({"type":"pair","code":code,"mac":"Konrad's Mac"}),
    )
    .await;
    assert_eq!(
        recv(&mut b).await,
        Some(json!({"type":"waiting","bot":"ana"}))
    );
    let id = r.status().await["pairing_request"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        r.post(
            &format!("/api/browser-chrome/pairing/{id}"),
            json!({"allow":true})
        )
        .await
        .0,
        202
    );
    assert_eq!(recv(&mut b).await.unwrap()["type"], "paired");
    assert_eq!(recv(&mut a).await, None, "the older socket is closed");
    assert_eq!(
        tokio::time::timeout(WAIT, events.recv())
            .await
            .unwrap()
            .unwrap(),
        json!({"event":"gone"})
    );
    let mut again = r.open().await;
    send(
        &mut again,
        json!({"type":"hello","token":old,"version":"1.0.0"}),
    )
    .await;
    assert_eq!(recv(&mut again).await.unwrap()["type"], "refused");
    assert_eq!(
        r.status().await["connected"],
        true,
        "the new pairing stays connected"
    );
}

#[tokio::test]
async fn unpair_closes_the_socket() {
    let r = rig(&["ana"]).await;
    let token = r.paired_token();
    let mut socket = r.connected(&token).await;
    let (status, body) = r.post("/api/browser-chrome/unpair", json!({})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["paired"], Value::Null);
    assert_eq!(recv(&mut socket).await, None);
    assert_eq!(r.status().await["connected"], false);
    assert_eq!(
        pairing::check(&r.w.history.db().unwrap(), &token).unwrap(),
        None
    );
}

#[tokio::test]
async fn bridge_disable_disconnects_chrome_and_allows_hello_after_reenable() {
    let r = rig(&["ana"]).await;
    let token = r.paired_token();
    let mut socket = r.connected(&token).await;
    let (status, body) = r.post("/api/browser-box", json!({"enabled":false})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(recv(&mut socket).await, None);
    assert_eq!(r.status().await["connected"], false);

    let mut retry = r.open().await;
    send(&mut retry, json!({"type":"hello","token":token})).await;
    let refusal = recv(&mut retry).await.unwrap();
    assert_eq!(refusal["type"], "refused");
    assert_eq!(refusal["code"], "unavailable");

    let data = crate::browser_box::data(&r.w);
    let mut set = crate::browser_box::settings(data);
    set.enabled = true;
    crate::browser_box::save(data, &set).unwrap();
    let _socket = r.connected(&token).await;
}

#[tokio::test]
async fn routes_need_the_token() {
    let r = rig(&["ana"]).await;
    let response = r
        .http
        .get(r.url("/api/browser-chrome"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let response = r
        .http
        .post(r.url("/api/browser-chrome/code"))
        .header("origin", format!("http://127.0.0.1:{}", r.port))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    // The app's own bearer does not open the extension's socket.
    let tcp = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    let mut request = format!("ws://127.0.0.1:{}{SOCKET}", r.port)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    match tokio_tungstenite::client_async(request, MaybeTlsStream::Plain(tcp)).await {
        Err(tungstenite::Error::Http(response)) => assert_eq!(response.status().as_u16(), 403),
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
}

#[tokio::test]
async fn mode_route_sets_the_key() {
    let r = rig(&["ana"]).await;
    assert_eq!(r.status().await["mode"], "box");
    let (status, body) = r
        .post("/api/browser-chrome/mode", json!({"mode":"chrome"}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["mode"], "chrome");
    assert_eq!(
        mode(&r.w.history.db().unwrap(), &id_of("ana")).unwrap(),
        Mode::Chrome
    );
    assert_eq!(
        r.post("/api/browser-chrome/mode", json!({"mode":"tv"}))
            .await
            .0,
        422
    );
    assert_eq!(
        r.post("/api/browser-chrome/mode", json!({"mode":"box"}))
            .await
            .1["mode"],
        "box"
    );

    let none = rig(&[]).await;
    let (status, body) = none
        .post("/api/browser-chrome/mode", json!({"mode":"chrome"}))
        .await;
    assert_eq!(status, 409);
    assert!(body["error"].is_string(), "{body}");
}

#[tokio::test]
async fn calls_go_over_the_socket() {
    let r = rig(&["ana"]).await;
    let token = r.paired_token();
    let mut socket = r.connected(&token).await;
    let link = r.w.browser_boxes.chrome.clone();
    let call = |method: &'static str, params: Value| {
        let link = link.clone();
        tokio::spawn(async move { link.call(method, params).await })
    };

    // Answered calls come back as their result or error.
    let listed = call("listTabs", json!({}));
    let asked = recv(&mut socket).await.unwrap();
    assert_eq!(
        (asked["method"].clone(), asked["params"].clone()),
        (json!("listTabs"), json!({}))
    );
    send(&mut socket, json!({"id":asked["id"],"result":[]})).await;
    assert_eq!(listed.await.unwrap(), Ok(json!([])));
    let attached = call("attach", json!({"tabId":4}));
    let asked = recv(&mut socket).await.unwrap();
    send(
        &mut socket,
        json!({"id":asked["id"],"error":"This tab is not in the SwarmHub group."}),
    )
    .await;
    assert_eq!(
        attached.await.unwrap(),
        Err("This tab is not in the SwarmHub group.".into())
    );

    // The socket drops while a call waits: it fails at once, not after the timeout.
    let pending = call("listTabs", json!({}));
    assert!(recv(&mut socket).await.is_some());
    drop(socket);
    let failed = tokio::time::timeout(WAIT, pending)
        .await
        .expect("fails before the timeout");
    assert_eq!(failed.unwrap(), Err(DISCONNECTED.to_string()));
    assert!(!link.status().connected);
    assert_eq!(
        link.call("listTabs", json!({})).await,
        Err(super::NOT_CONNECTED.to_string())
    );
}

/// A fake extension on the `Link` itself (no sockets), so paused time is deterministic.
#[tokio::test(start_paused = true)]
async fn call_times_out_and_drop_fails_pending() {
    let link = Arc::new(super::Link::default());
    let (generation, mut out, _canceled) = link.connect(None);
    let call = |method: &'static str| {
        let link = link.clone();
        tokio::spawn(async move { link.call(method, json!({})).await })
    };

    let started = tokio::time::Instant::now();
    let silent = call("listTabs");
    assert!(out.recv().await.is_some());
    assert_eq!(silent.await.unwrap(), Err(DISCONNECTED.to_string()));
    assert_eq!(started.elapsed(), Duration::from_secs(30));

    let started = tokio::time::Instant::now();
    let pending = call("listTabs");
    assert!(out.recv().await.is_some());
    link.ended(generation);
    assert_eq!(pending.await.unwrap(), Err(DISCONNECTED.to_string()));
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(
        link.call("listTabs", json!({})).await,
        Err(super::NOT_CONNECTED.to_string())
    );
}

/// Bots on every installation read these messages, so the Chrome is "the person's", never a named one's (comments
/// do not ship).
#[test]
fn shipped_browser_messages_name_no_one() {
    let owner = regex::Regex::new(r"(\w+)'s (?:own )?Chrome").unwrap();
    let mut messages = 0;
    for (file, source) in [
        ("browser_box.rs", include_str!("../../browser_box.rs")),
        ("relay.rs", include_str!("../relay.rs")),
        ("chrome.rs", include_str!("../chrome.rs")),
        ("endpoint.rs", include_str!("endpoint.rs")),
        ("pairing.rs", include_str!("pairing.rs")),
        ("routes.rs", include_str!("routes.rs")),
        ("shim.rs", include_str!("shim.rs")),
        ("socket.rs", include_str!("socket.rs")),
    ] {
        for (index, line) in source.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            for found in owner.captures_iter(line) {
                assert_eq!(&found[1], "person", "{file}:{}: {line}", index + 1);
                messages += 1;
            }
        }
    }
    assert!(messages >= 7, "only {messages} messages found");
    assert_eq!(
        super::CHROME_PAUSED,
        "The person paused you in their Chrome. Wait, or ask them to switch Pause off."
    );
    assert_eq!(
        super::UNPAUSE_ASKED,
        "The person was asked in the SwarmHub app to switch Pause off in Chrome. Wait for them."
    );
}

/// The session loop (`socket::run`) over in-memory halves, with paused time.
#[tokio::test(start_paused = true)]
async fn silence_closes_after_sixty_seconds() {
    use axum::extract::ws::Message as Frame;
    let link = Arc::new(super::Link::default());
    let (to_server, from_extension) =
        tokio::sync::mpsc::unbounded_channel::<Result<Frame, axum::Error>>();
    let (to_extension, mut from_server) = tokio::sync::mpsc::unbounded_channel::<Frame>();
    let incoming = Box::pin(futures_util::stream::unfold(
        from_extension,
        |mut rx| async move { rx.recv().await.map(|frame| (frame, rx)) },
    ));
    let outgoing = Box::pin(futures_util::sink::unfold(
        to_extension,
        |tx, frame: Frame| async move {
            tx.send(frame).map_err(|_| ())?;
            Ok::<_, ()>(tx)
        },
    ));
    let root = tempfile::tempdir().unwrap();
    let mut set = crate::browser_box::settings(root.path());
    set.enabled = true;
    crate::browser_box::save(root.path(), &set).unwrap();
    let active = super::socket::Active::new(&link, json!({"type":"welcome"}), None, set.pairing_revision);
    let session_link = link.clone();
    let session = tokio::spawn(async move {
        super::socket::run(session_link, incoming, outgoing, active, root.path(), None).await;
    });
    assert!(matches!(from_server.recv().await, Some(Frame::Text(_))));
    assert!(link.status().connected);

    tokio::time::sleep(Duration::from_secs(50)).await;
    to_server
        .send(Ok(Frame::Text(json!({"event":"ping"}).to_string().into())))
        .unwrap();
    tokio::time::sleep(Duration::from_secs(50)).await;
    assert!(link.status().connected, "a ping keeps the socket");
    let started = tokio::time::Instant::now();
    assert!(matches!(from_server.recv().await, Some(Frame::Close(_))));
    assert_eq!(started.elapsed(), Duration::from_secs(10));
    session.await.unwrap();
    assert!(!link.status().connected);
}

#[tokio::test]
async fn unauthenticated_sockets_are_limited() {
    let r = rig(&["ana"]).await;
    let token = r.paired_token();
    let mut waiting = Vec::new();
    for _ in 0..8 {
        waiting.push(r.open().await);
    }
    assert_eq!(r.open_as(&extension(), None).await.err(), Some(503));
    // A socket that authenticates lets go of its place.
    send(
        &mut waiting[0],
        json!({"type":"hello","token":token,"version":"1.0.0"}),
    )
    .await;
    assert_eq!(recv(&mut waiting[0]).await.unwrap()["type"], "welcome");
    let mut next = r.open().await;
    assert_eq!(r.open_as(&extension(), None).await.err(), Some(503));
    // So does one that goes away.
    drop(waiting.pop());
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut last = loop {
        match r.open_as(&extension(), None).await {
            Ok(socket) => break socket,
            Err(503) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the place was never freed"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(other) => panic!("unexpected {other}"),
        }
    };
    send(&mut next, json!({"type":"hi"})).await;
    assert_eq!(recv(&mut next).await.unwrap()["type"], "refused");
    send(&mut last, json!({"type":"hi"})).await;
    assert_eq!(recv(&mut last).await.unwrap()["type"], "refused");
}

#[tokio::test]
async fn a_large_first_message_is_refused() {
    let r = rig(&["ana"]).await;
    let token = r.paired_token();
    let mut socket = r.open().await;
    send(
        &mut socket,
        json!({"type":"hello","token":token,"version":"v".repeat(5000)}),
    )
    .await;
    assert_eq!(recv(&mut socket).await.unwrap()["type"], "refused");
    assert_eq!(recv(&mut socket).await, None);
    assert_eq!(r.status().await["connected"], false);
}

#[tokio::test]
async fn unpair_denies_a_waiting_pairing() {
    let r = rig(&["ana"]).await;
    let code = r.code().await;
    let mut socket = r.open().await;
    send(
        &mut socket,
        json!({"type":"pair","code":code,"mac":"Konrad's Mac"}),
    )
    .await;
    assert_eq!(
        recv(&mut socket).await,
        Some(json!({"type":"waiting","bot":"ana"}))
    );
    let id = r.status().await["pairing_request"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(r.post("/api/browser-chrome/unpair", json!({})).await.0, 200);
    assert_eq!(
        r.post(
            &format!("/api/browser-chrome/pairing/{id}"),
            json!({"allow":true})
        )
        .await
        .0,
        409
    );
    assert_eq!(recv(&mut socket).await.unwrap()["type"], "refused");
    assert_eq!(pairing::paired(&r.w.history.db().unwrap()).unwrap(), None);
}

#[tokio::test]
async fn scoped_invitation_requires_the_selected_chrome_holder() {
    let r = rig(&["ana", "ben"]).await;
    let path = "/api/browser-chrome/code";
    assert_eq!(r.post(path, json!({"bot":id_of("ana")})).await.0, 409);
    assert_eq!(
        r.post("/api/browser-chrome/mode", json!({"mode":"chrome"})).await.0,
        200
    );
    assert_eq!(r.post(path, json!({"bot":id_of("ben")})).await.0, 409);
    let (status, body) = r.post(path, json!({"bot":id_of("ana")})).await;
    assert_eq!(status, 200);
    let code = body["code"].as_str().unwrap();
    let data = r.w.history.file().parent().unwrap().to_path_buf();
    crate::browser_box::set_holder(&data, Some(&id_of("ben")), "test").unwrap();
    crate::browser_box::set_holder(&data, Some(&id_of("ana")), "test").unwrap();
    let mut socket = r.open().await;
    send(&mut socket, json!({"type":"pair","code":code,"mac":"Mac"})).await;
    assert_eq!(recv(&mut socket).await.unwrap()["code"], "code_invalid");
    assert_eq!(r.status().await["pairing_request"], Value::Null);
}

#[tokio::test]
async fn a_holder_change_refuses_the_allowed_pairing() {
    let r = rig(&["ana", "ben"]).await;
    let code = r.code().await;
    let mut socket = r.open().await;
    send(
        &mut socket,
        json!({"type":"pair","code":code,"mac":"Konrad's Mac"}),
    )
    .await;
    assert_eq!(
        recv(&mut socket).await,
        Some(json!({"type":"waiting","bot":"ana"}))
    );
    let id = r.status().await["pairing_request"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let data = r.w.history.file().parent().unwrap().to_path_buf();
    crate::browser_box::set_holder(&data, Some(&id_of("ben")), "test").unwrap();
    assert_eq!(
        r.post(
            &format!("/api/browser-chrome/pairing/{id}"),
            json!({"allow":true})
        )
        .await
        .0,
        202
    );
    assert_eq!(recv(&mut socket).await.unwrap()["type"], "refused");
    assert_eq!(pairing::paired(&r.w.history.db().unwrap()).unwrap(), None);
}

/// Konrad allowed the pairing for one bot: once another bot holds the browser, the old token is refused with
/// `holder_changed` (the extension forgets it, like `not_paired`) and Chrome must be paired again.
#[tokio::test]
async fn hello_for_a_bot_that_lost_the_browser_is_refused() {
    let r = rig(&["ana", "ben"]).await;
    let token = r.paired_token();
    let data = r.w.history.file().parent().unwrap().to_path_buf();
    crate::browser_box::set_holder(&data, Some(&id_of("ben")), "test").unwrap();
    let mut socket = r.open().await;
    send(
        &mut socket,
        json!({"type":"hello","token":token,"version":"1"}),
    )
    .await;
    assert_eq!(
        recv(&mut socket).await,
        Some(json!({
            "type":"refused",
            "code":"holder_changed",
            "reason":"Chrome was paired for ana; pair it again for ben."
        }))
    );
    assert_eq!(recv(&mut socket).await, None);
    assert_eq!(r.status().await["connected"], false);
    // Given back to ana, the same token is welcomed again.
    crate::browser_box::set_holder(&data, Some(&id_of("ana")), "test").unwrap();
    r.connected(&token).await;
}

#[test]
fn pairing_requests_keep_one_waiting() {
    let link = super::Link::default();
    let (first, mut first_answer) = link.request_pairing("Mac", "ana");
    let (second, mut second_answer) = link.request_pairing("Mac", "ana");
    assert_ne!(first, second);
    assert_eq!(
        first_answer.try_recv(),
        Ok(false),
        "a newer request denies the older"
    );
    assert!(!link.answer_pairing(&first, true));
    assert!(link.answer_pairing(&second, true));
    assert!(
        !link.answer_pairing(&second, true),
        "an answer is taken once"
    );
    assert_eq!(second_answer.try_recv(), Ok(true));
}

#[tokio::test]
async fn switching_to_the_box_unpairing_or_a_new_holder_ends_the_chrome_session() {
    use crate::browser_box::chrome::endpoint::{admits, mint};
    let r = rig(&["ana", "ben"]).await;
    let link = r.w.browser_boxes.chrome.clone();
    // Choosing Chrome again leaves a running session alone.
    let secret = mint(&link);
    assert_eq!(
        r.post("/api/browser-chrome/mode", json!({"mode":"chrome"}))
            .await
            .0,
        200
    );
    assert!(admits(&link, &secret));
    assert_eq!(
        r.post("/api/browser-chrome/mode", json!({"mode":"box"}))
            .await
            .0,
        200
    );
    assert!(
        !admits(&link, &secret),
        "a switch to the box ends the session"
    );

    let secret = mint(&link);
    assert_eq!(r.post("/api/browser-chrome/unpair", json!({})).await.0, 200);
    assert!(!admits(&link, &secret), "unpair ends the session");

    let secret = mint(&link);
    let (status, body) = r
        .post("/api/browser-box/bot", json!({"bot": id_of("ben")}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(!admits(&link, &secret), "a new holder ends the session");

    let secret = mint(&link);
    let (status, body) = r.post("/api/browser-box", json!({"enabled": false})).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        !admits(&link, &secret),
        "turning the browser box off ends the session"
    );
}

fn pending_chrome_notes(w: &Workspace, bot: &str) -> Vec<String> {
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

#[tokio::test]
async fn chrome_unpause_notifies_holder_bot_on_true_to_false_only() {
    let r = rig(&["ana"]).await;
    let bot = id_of("ana");
    let token = r.paired_token();
    let mut socket = r.open().await;
    send(&mut socket, json!({"type":"hello","token":token,"version":"1.0.0"})).await;
    assert_eq!(recv(&mut socket).await.unwrap()["type"], "welcome");
    let deadline = tokio::time::Instant::now() + WAIT;

    // false -> false queues nothing.
    send(&mut socket, json!({"event":"state","paused":false,"attached":1})).await;
    while r.status().await["attached"] != 1 {
        assert!(tokio::time::Instant::now() < deadline, "state never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(pending_chrome_notes(&r.w, &bot).is_empty());

    // false -> true queues nothing; true -> true queues nothing.
    send(&mut socket, json!({"event":"state","paused":true,"attached":1})).await;
    while r.status().await["paused"] != true {
        assert!(tokio::time::Instant::now() < deadline, "paused state never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    send(&mut socket, json!({"event":"state","paused":true,"attached":2})).await;
    while r.status().await["attached"] != 2 {
        assert!(tokio::time::Instant::now() < deadline, "attached=2 never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(pending_chrome_notes(&r.w, &bot).is_empty());

    // true -> false queues one resume notice for the holder bot.
    send(&mut socket, json!({"event":"state","paused":false,"attached":0})).await;
    while r.status().await["paused"] != false {
        assert!(tokio::time::Instant::now() < deadline, "resumed state never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The status changes before the notice is saved. The socket handles one message at a time,
    // so once a later message shows, the notice of the resume has been dealt with.
    send(&mut socket, json!({"event":"state","paused":false,"attached":11})).await;
    while r.status().await["attached"] != 11 {
        assert!(tokio::time::Instant::now() < deadline, "message after resume 1 never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(pending_chrome_notes(&r.w, &bot), vec![super::CHROME_RESUME_NOTICE]);

    // A second true -> false while the first notice is still pending is deduplicated.
    send(&mut socket, json!({"event":"state","paused":true,"attached":1})).await;
    while r.status().await["paused"] != true {
        assert!(tokio::time::Instant::now() < deadline, "second pause never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    send(&mut socket, json!({"event":"state","paused":false,"attached":0})).await;
    while r.status().await["paused"] != false {
        assert!(tokio::time::Instant::now() < deadline, "second resume never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    send(&mut socket, json!({"event":"state","paused":false,"attached":12})).await;
    while r.status().await["attached"] != 12 {
        assert!(tokio::time::Instant::now() < deadline, "message after resume 2 never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(pending_chrome_notes(&r.w, &bot), vec![super::CHROME_RESUME_NOTICE]);

    // Clear pending notice and mark holder sleeping: true -> false queues nothing.
    {
        let db = r.w.history.db().unwrap();
        db.execute("DELETE FROM bot_outbox WHERE bot=?1", [&bot]).unwrap();
        db.execute("UPDATE bots SET sleeping=1 WHERE id=?1", [&bot]).unwrap();
    }
    send(&mut socket, json!({"event":"state","paused":true,"attached":1})).await;
    while r.status().await["paused"] != true {
        assert!(tokio::time::Instant::now() < deadline, "third pause never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    send(&mut socket, json!({"event":"state","paused":false,"attached":0})).await;
    while r.status().await["paused"] != false {
        assert!(tokio::time::Instant::now() < deadline, "third resume never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    send(&mut socket, json!({"event":"state","paused":false,"attached":13})).await;
    while r.status().await["attached"] != 13 {
        assert!(tokio::time::Instant::now() < deadline, "message after resume 3 never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(pending_chrome_notes(&r.w, &bot).is_empty());
}
