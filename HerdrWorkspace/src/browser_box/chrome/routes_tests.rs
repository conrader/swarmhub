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
struct Rig {
    _journal: tempfile::TempDir,
    w: Workspace,
    port: u16,
    http: reqwest::Client,
    server: JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn rig(names: &[&str]) -> Rig {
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
        browser_boxes: Arc::new(Boxes::default()),
        port,
        token: TOKEN.into(),
    };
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
    assert!(refused["reason"].as_str().is_some_and(|r| !r.is_empty()));
    assert_eq!(recv(&mut socket).await, None);
    assert_eq!(r.status().await["connected"], false);
    // Anything but hello or pair is refused too.
    let mut socket = r.open().await;
    send(&mut socket, json!({"type":"hi"})).await;
    assert_eq!(recv(&mut socket).await.unwrap()["type"], "refused");
    assert_eq!(recv(&mut socket).await, None);
}

#[tokio::test]
async fn hello_with_a_token_connects() {
    let r = rig(&["ana"]).await;
    let token = r.paired_token();
    let mut socket = r.open().await;
    send(
        &mut socket,
        json!({"type":"hello","token":token,"version":"1.0.0"}),
    )
    .await;
    assert_eq!(
        recv(&mut socket).await,
        Some(json!({"type":"welcome","bot":"ana","group":"SwarmHub · ana"}))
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
    assert_eq!(recv(&mut socket).await, Some(json!({"type":"waiting"})));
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
    assert_eq!(recv(&mut socket).await, Some(json!({"type":"waiting"})));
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
    assert_eq!(recv(&mut first).await, Some(json!({"type":"waiting"})));
    let mut second = r.open().await;
    send(
        &mut second,
        json!({"type":"pair","code":code,"mac":"Konrad's Mac"}),
    )
    .await;
    assert_eq!(
        recv(&mut second).await,
        Some(json!({"type":"refused","reason":CODE_INVALID}))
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
    assert_eq!(recv(&mut ok).await, Some(json!({"type":"waiting"})));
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
    assert_eq!(recv(&mut b).await, Some(json!({"type":"waiting"})));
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
async fn call_times_out_and_drop_fails_pending() {
    let r = rig(&["ana"]).await;
    let token = r.paired_token();
    let mut socket = r.connected(&token).await;
    let link = r.w.browser_boxes.chrome.clone();

    // Answered calls come back as their result or error.
    let call = tokio::spawn({
        let link = link.clone();
        async move { link.call("listTabs", json!({})).await }
    });
    let asked = recv(&mut socket).await.unwrap();
    assert_eq!(
        (asked["method"].clone(), asked["params"].clone()),
        (json!("listTabs"), json!({}))
    );
    send(&mut socket, json!({"id":asked["id"],"result":[]})).await;
    assert_eq!(call.await.unwrap(), Ok(json!([])));
    let call = tokio::spawn({
        let link = link.clone();
        async move { link.call("attach", json!({"tabId":4})).await }
    });
    let asked = recv(&mut socket).await.unwrap();
    send(
        &mut socket,
        json!({"id":asked["id"],"error":"This tab is not in the SwarmHub group."}),
    )
    .await;
    assert_eq!(
        call.await.unwrap(),
        Err("This tab is not in the SwarmHub group.".into())
    );

    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let call = tokio::spawn({
        let link = link.clone();
        async move { link.call("listTabs", json!({})).await }
    });
    assert!(
        recv_within(&mut socket, Duration::from_secs(300))
            .await
            .is_some()
    );
    assert!(call.await.unwrap().is_err());
    assert!(
        started.elapsed() >= Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );

    let started = tokio::time::Instant::now();
    let call = tokio::spawn({
        let link = link.clone();
        async move { link.call("listTabs", json!({})).await }
    });
    assert!(
        recv_within(&mut socket, Duration::from_secs(300))
            .await
            .is_some()
    );
    drop(socket);
    assert_eq!(call.await.unwrap(), Err(DISCONNECTED.to_string()));
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    assert!(!link.status().connected);
    assert_eq!(
        link.call("listTabs", json!({})).await,
        Err(super::NOT_CONNECTED.to_string())
    );
}

#[tokio::test]
async fn silence_closes_after_sixty_seconds() {
    let r = rig(&["ana"]).await;
    let token = r.paired_token();
    let mut socket = r.connected(&token).await;
    let link = r.w.browser_boxes.chrome.clone();
    tokio::time::pause();
    tokio::time::sleep(Duration::from_secs(50)).await;
    send(&mut socket, json!({"event":"ping"})).await;
    tokio::time::sleep(Duration::from_secs(50)).await;
    assert!(link.status().connected, "a ping keeps the socket");
    let started = tokio::time::Instant::now();
    assert_eq!(
        recv_within(&mut socket, Duration::from_secs(600)).await,
        None
    );
    assert!(
        started.elapsed() <= Duration::from_secs(11),
        "{:?}",
        started.elapsed()
    );
    assert!(!link.status().connected);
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
