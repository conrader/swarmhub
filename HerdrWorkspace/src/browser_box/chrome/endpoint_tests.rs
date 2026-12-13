use super::endpoint::{listen, mint, revoke, socket_dir, socket_path};
use super::{DISCONNECTED, Link, NOT_CONNECTED};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::mpsc,
};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::{self, Message, protocol::frame::coding::CloseCode},
};

const WAIT: Duration = Duration::from_secs(5);
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.86 Safari/537.36";
const BROWSER_PATH: &str = "/devtools/browser/swarmhub";

type Client = WebSocketStream<UnixStream>;

/// The endpoint listening in a data folder, and the secret the session's `--cdp-endpoint` carries.
struct Rig {
    dir: tempfile::TempDir,
    secret: String,
}

impl Rig {
    fn new(link: &Arc<Link>) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        listen(dir.path(), link.clone()).unwrap();
        Rig {
            dir,
            secret: mint(link),
        }
    }
    fn data(&self) -> &Path {
        self.dir.path()
    }
    /// A path under the current secret, as Playwright builds it from `http://127.0.0.1:9222/s/<secret>`.
    fn under(&self, path: &str) -> String {
        format!("/s/{}{path}", self.secret)
    }
    fn browser_url(&self) -> String {
        format!("ws://127.0.0.1:9222{}", self.under(BROWSER_PATH))
    }
    async fn get(&self, path: &str) -> (String, String) {
        get(self.data(), &self.under(path)).await
    }
    async fn open(&self) -> Client {
        open_at(self.data(), &self.under(BROWSER_PATH))
            .await
            .expect("the browser socket opens")
    }
}

/// A fake extension on the `Link`: it reports each call and answers it with `answer(method, params)`, the
/// reply's `result` or `error`; `None` leaves the call unanswered.
fn fake_extension(
    link: &Arc<Link>,
    answer: fn(&str, &Value) -> Option<Value>,
) -> mpsc::UnboundedReceiver<(String, Value)> {
    let (generation, mut out, _canceled) = link.connect(Some(UA.into()));
    let (seen, calls) = mpsc::unbounded_channel();
    let link = link.clone();
    tokio::spawn(async move {
        while let Some(line) = out.recv().await {
            let call: Value = serde_json::from_str(&line).unwrap();
            let method = call["method"].as_str().unwrap_or("").to_owned();
            let reply = answer(&method, &call["params"]);
            let _ = seen.send((method, call["params"].clone()));
            if let Some(mut reply) = reply
                && !call["id"].is_null()
            {
                reply["id"] = call["id"].clone();
                link.receive(generation, reply);
            }
        }
    });
    calls
}

/// A group with tab 1: attaches it, and evaluates `1+1`.
fn one_tab(method: &str, params: &Value) -> Option<Value> {
    let result = match method {
        "listTabs" => json!([{"tabId":1}]),
        "attach" => json!({"targetId":"T1","url":"https://example.com/","title":"Example"}),
        "cdp" if params["method"] == "Runtime.evaluate" => {
            json!({"result":{"type":"number","value":2}})
        }
        _ => json!({}),
    };
    Some(json!({"result":result}))
}

async fn get(data: &Path, path: &str) -> (String, String) {
    let mut stream = UnixStream::connect(socket_path(data)).await.unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:9222\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = String::new();
    tokio::time::timeout(WAIT, stream.read_to_string(&mut response))
        .await
        .expect("the response ends")
        .unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (head.lines().next().unwrap().to_owned(), body.to_owned())
}

/// The browser socket at this path, or the HTTP status that refused it.
async fn open_at(data: &Path, path: &str) -> Result<Client, u16> {
    let stream = UnixStream::connect(socket_path(data)).await.unwrap();
    match client_async(format!("ws://127.0.0.1:9222{path}"), stream).await {
        Ok((client, _)) => Ok(client),
        Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
        Err(error) => panic!("unexpected handshake error: {error}"),
    }
}

/// Nothing reached the fake extension.
async fn no_calls(calls: &mut mpsc::UnboundedReceiver<(String, Value)>) {
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(calls.try_recv().is_err(), "a call reached Chrome");
}

async fn send(client: &mut Client, message: Value) {
    client
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
}

/// The next CDP message, or the close frame's code and reason as `{"closed":…, "reason":…}`.
async fn recv(client: &mut Client) -> Value {
    loop {
        match tokio::time::timeout(WAIT, client.next())
            .await
            .expect("a message within the wait")
        {
            Some(Ok(Message::Text(text))) => return serde_json::from_str(&text).unwrap(),
            Some(Ok(Message::Close(frame))) => {
                return match frame {
                    Some(frame) => {
                        json!({"closed":u16::from(frame.code),"reason":frame.reason.as_str()})
                    }
                    None => json!({"closed":null}),
                };
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return json!({"closed":"dropped"}),
        }
    }
}

/// The client's messages until one has this id.
async fn answer_to(client: &mut Client, id: u64) -> (Vec<Value>, Value) {
    let mut before = Vec::new();
    loop {
        let message = recv(client).await;
        assert!(message.get("closed").is_none(), "closed: {message}");
        if message["id"] == id {
            return (before, message);
        }
        before.push(message);
    }
}

async fn call_named(calls: &mut mpsc::UnboundedReceiver<(String, Value)>, method: &str) -> Value {
    loop {
        let (name, params) = tokio::time::timeout(WAIT, calls.recv())
            .await
            .expect("the call reaches the extension")
            .unwrap();
        if name == method {
            return params;
        }
    }
}

/// Attaches tab 1 through `Target.setAutoAttach`.
async fn attach_tab(client: &mut Client) {
    send(
        client,
        json!({"id":1,"method":"Target.setAutoAttach","params":{"autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true}}),
    )
    .await;
    let (before, answer) = answer_to(client, 1).await;
    assert_eq!(answer, json!({"id":1,"result":{}}));
    assert_eq!(before.len(), 1, "{before:?}");
    assert_eq!(before[0]["method"], "Target.attachedToTarget");
    assert_eq!(before[0]["params"]["sessionId"], "tab-1");
}

#[tokio::test]
async fn json_version_names_the_browser_socket() {
    let link = Arc::new(Link::default());
    let r = Rig::new(&link);
    let version = |browser: &str| json!({"Browser":browser,"Protocol-Version":"1.3","webSocketDebuggerUrl":r.browser_url()});

    // Before the extension has said who it is, the version is unknown but the endpoint answers.
    let (status, body) = r.get("/json/version/").await;
    assert!(status.contains(" 200 "), "{status}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        version("Chrome/0")
    );

    let _calls = fake_extension(&link, one_tab);
    for path in ["/json/version", "/json/version/"] {
        let (status, body) = r.get(path).await;
        assert!(status.contains(" 200 "), "{status}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            version("Chrome/131.0.6778.86")
        );
    }
    for path in ["/json/list", "/json"] {
        let (status, body) = r.get(path).await;
        assert!(status.contains(" 200 "), "{status}");
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!([]));
    }
}

#[tokio::test]
async fn a_wrong_or_missing_secret_is_not_found() {
    let link = Arc::new(Link::default());
    let data = tempfile::tempdir().unwrap();
    listen(data.path(), link.clone()).unwrap();
    let mut calls = fake_extension(&link, one_tab);
    let wrong = "0".repeat(64);

    // No session has a secret yet: nothing is served.
    let (status, _) = get(data.path(), &format!("/s/{wrong}/json/version/")).await;
    assert!(status.contains(" 404 "), "{status}");
    assert_eq!(
        open_at(data.path(), &format!("/s/{wrong}{BROWSER_PATH}"))
            .await
            .err(),
        Some(404)
    );

    let secret = mint(&link);
    assert_eq!(secret.len(), 64);
    assert!(secret.chars().all(|c| c.is_ascii_hexdigit()));
    // Always change the last digit, including when mint returned a trailing zero.
    let other = if secret.ends_with('0') { '1' } else { '0' };
    let near = format!("{}{other}", &secret[..63]);
    let wrong = if wrong == secret { "1".repeat(64) } else { wrong };
    for path in [
        "/json/version".to_owned(),
        "/json/list".to_owned(),
        format!("/s/{wrong}/json/version/"),
        format!("/s/{near}/json/version/"),
        format!("/s/{secret}x/json/version/"),
        "/s//json/version/".to_owned(),
    ] {
        let (status, _) = get(data.path(), &path).await;
        assert!(status.contains(" 404 "), "{path}: {status}");
    }
    for path in [
        BROWSER_PATH.to_owned(),
        format!("/s/{wrong}{BROWSER_PATH}"),
        format!("/s/{near}{BROWSER_PATH}"),
    ] {
        assert_eq!(open_at(data.path(), &path).await.err(), Some(404), "{path}");
    }
    no_calls(&mut calls).await;
}

#[tokio::test]
async fn minting_again_rotates_the_secret() {
    let link = Arc::new(Link::default());
    let mut r = Rig::new(&link);
    let mut calls = fake_extension(&link, one_tab);
    let mut old_client = r.open().await;
    attach_tab(&mut old_client).await;
    let old = r.under("/json/version/");

    r.secret = mint(&link);
    // The client of the old secret is closed and its tabs are let go.
    assert!(recv(&mut old_client).await.get("closed").is_some());
    call_named(&mut calls, "detachAll").await;
    let (status, _) = get(r.data(), &old).await;
    assert!(status.contains(" 404 "), "{status}");

    let mut client = r.open().await;
    attach_tab(&mut client).await;
    send(
        &mut client,
        json!({"id":2,"sessionId":"tab-1","method":"Runtime.evaluate","params":{"expression":"1+1"}}),
    )
    .await;
    let (_, answer) = answer_to(&mut client, 2).await;
    assert_eq!(answer["result"]["result"]["value"], 2);
}

#[tokio::test]
async fn revoke_refuses_everyone() {
    let link = Arc::new(Link::default());
    let r = Rig::new(&link);
    let mut calls = fake_extension(&link, one_tab);
    let mut client = r.open().await;
    attach_tab(&mut client).await;

    revoke(&link, &r.secret);
    assert!(recv(&mut client).await.get("closed").is_some());
    // Chrome is still connected: the closed client's tabs are let go.
    call_named(&mut calls, "detachAll").await;
    let (status, _) = r.get("/json/version/").await;
    assert!(status.contains(" 404 "), "{status}");
    assert_eq!(
        open_at(r.data(), &r.under(BROWSER_PATH)).await.err(),
        Some(404)
    );
    no_calls(&mut calls).await;
}

#[tokio::test]
async fn revoking_an_older_secret_leaves_the_current_one() {
    let link = Arc::new(Link::default());
    let mut r = Rig::new(&link);
    let old = r.secret.clone();
    r.secret = mint(&link);
    // An older session's tool ending late does not end the newer session.
    revoke(&link, &old);
    let (status, _) = r.get("/json/version/").await;
    assert!(status.contains(" 200 "), "{status}");
    revoke(&link, &r.secret);
    let (status, _) = r.get("/json/version/").await;
    assert!(status.contains(" 404 "), "{status}");
}

#[tokio::test]
async fn browser_socket_round_trips_a_page_command() {
    let link = Arc::new(Link::default());
    let r = Rig::new(&link);
    let mut calls = fake_extension(&link, one_tab);
    let mut client = r.open().await;

    // The browser version comes from the extension's user agent.
    send(&mut client, json!({"id":7,"method":"Browser.getVersion"})).await;
    let (_, version) = answer_to(&mut client, 7).await;
    assert_eq!(version["result"]["product"], "Chrome/131.0.6778.86");
    assert_eq!(version["result"]["userAgent"], UA);

    attach_tab(&mut client).await;
    assert_eq!(call_named(&mut calls, "attach").await, json!({"tabId":1}));

    send(
        &mut client,
        json!({"id":2,"sessionId":"tab-1","method":"Runtime.evaluate","params":{"expression":"1+1"}}),
    )
    .await;
    assert_eq!(
        call_named(&mut calls, "cdp").await,
        json!({"tabId":1,"method":"Runtime.evaluate","params":{"expression":"1+1"}})
    );
    let (_, answer) = answer_to(&mut client, 2).await;
    assert_eq!(
        answer,
        json!({"id":2,"sessionId":"tab-1","result":{"result":{"type":"number","value":2}}})
    );

    // The extension's events reach the client on the tab's session.
    link.receive(
        1,
        json!({"event":"cdp","tabId":1,"method":"Page.loadEventFired","params":{"timestamp":1}}),
    );
    assert_eq!(
        recv(&mut client).await,
        json!({"method":"Page.loadEventFired","params":{"timestamp":1},"sessionId":"tab-1"})
    );

    // The shim's policy holds: a refused method never reaches the extension.
    send(
        &mut client,
        json!({"id":3,"sessionId":"tab-1","method":"Storage.getCookies","params":{}}),
    )
    .await;
    let (_, refused) = answer_to(&mut client, 3).await;
    assert_eq!(refused["error"]["code"], -32601);
}

#[tokio::test]
async fn a_second_client_replaces_the_first() {
    let link = Arc::new(Link::default());
    let r = Rig::new(&link);
    let mut calls = fake_extension(&link, one_tab);
    let mut first = r.open().await;
    attach_tab(&mut first).await;

    let mut second = r.open().await;
    assert_eq!(
        recv(&mut first).await["closed"],
        u16::from(CloseCode::Normal)
    );
    // The first client's tabs are let go before the second one starts.
    call_named(&mut calls, "detachAll").await;
    attach_tab(&mut second).await;
    send(
        &mut second,
        json!({"id":2,"sessionId":"tab-1","method":"Runtime.evaluate","params":{"expression":"1+1"}}),
    )
    .await;
    let (_, answer) = answer_to(&mut second, 2).await;
    assert_eq!(answer["result"]["result"]["value"], 2);
}

#[tokio::test]
async fn client_close_detaches_everything() {
    let link = Arc::new(Link::default());
    let r = Rig::new(&link);
    let mut calls = fake_extension(&link, one_tab);
    let mut client = r.open().await;
    attach_tab(&mut client).await;
    client.close(None).await.unwrap();
    assert_eq!(call_named(&mut calls, "detachAll").await, json!({}));
}

#[tokio::test]
async fn offline_extension_closes_the_socket_with_the_reason() {
    let link = Arc::new(Link::default());
    let r = Rig::new(&link);
    let mut client = r.open().await;
    assert_eq!(
        recv(&mut client).await,
        json!({"closed":u16::from(CloseCode::Error),"reason":NOT_CONNECTED})
    );
    // `/json/version` still answers.
    let (status, _) = r.get("/json/version/").await;
    assert!(status.contains(" 200 "), "{status}");
}

/// Review Focus 1: Chrome drops while a call waits. The call answers the fixed text and the client is closed.
#[tokio::test]
async fn extension_drop_mid_call_answers_and_closes_the_client() {
    let link = Arc::new(Link::default());
    let r = Rig::new(&link);
    // The page command is never answered.
    let mut calls = fake_extension(&link, |method, params| match method {
        "cdp" if params["method"] == "Runtime.evaluate" => None,
        _ => one_tab(method, params),
    });
    let mut client = r.open().await;
    attach_tab(&mut client).await;
    send(
        &mut client,
        json!({"id":2,"sessionId":"tab-1","method":"Runtime.evaluate","params":{"expression":"1+1"}}),
    )
    .await;
    call_named(&mut calls, "cdp").await;
    link.kick();
    let (_, failed) = answer_to(&mut client, 2).await;
    assert_eq!(failed["error"]["message"], DISCONNECTED, "{failed}");
    assert_eq!(
        recv(&mut client).await,
        json!({"closed":u16::from(CloseCode::Error),"reason":DISCONNECTED})
    );
}

/// A call Chrome does not answer within 30 s fails with the fixed text (`Link::call`). While the extension's
/// socket stays up only that call fails; the client keeps its session.
#[tokio::test]
async fn a_call_that_times_out_fails_alone() {
    let link = Arc::new(Link::default());
    let r = Rig::new(&link);
    // `Link::call` maps the 30 s timeout to `DISCONNECTED`; the fake answers it at once.
    let _calls = fake_extension(&link, |method, params| match method {
        "cdp" if params["method"] == "Runtime.evaluate" => Some(json!({"error":DISCONNECTED})),
        _ => one_tab(method, params),
    });
    let mut client = r.open().await;
    attach_tab(&mut client).await;
    send(
        &mut client,
        json!({"id":2,"sessionId":"tab-1","method":"Runtime.evaluate","params":{"expression":"1+1"}}),
    )
    .await;
    let (_, failed) = answer_to(&mut client, 2).await;
    assert_eq!(failed["error"]["message"], DISCONNECTED, "{failed}");
    send(
        &mut client,
        json!({"id":3,"sessionId":"tab-1","method":"Page.reload","params":{}}),
    )
    .await;
    let (_, reloaded) = answer_to(&mut client, 3).await;
    assert_eq!(reloaded, json!({"id":3,"sessionId":"tab-1","result":{}}));
}

#[test]
fn socket_modes() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _inside = runtime.enter();
    let link = Arc::new(Link::default());
    let data = tempfile::tempdir().unwrap();
    // A stale socket file from an earlier run is replaced.
    std::fs::create_dir_all(socket_dir(data.path())).unwrap();
    drop(std::os::unix::net::UnixListener::bind(socket_path(data.path())).unwrap());
    listen(data.path(), link).unwrap();
    assert_eq!(socket_dir(data.path()), data.path().join("browser-chrome"));
    assert_eq!(
        socket_path(data.path()),
        data.path().join("browser-chrome").join("cdp.sock")
    );
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&socket_dir(data.path())), 0o711);
    assert_eq!(mode(&socket_path(data.path())), 0o666);
}

#[test]
fn revoke_all_ends_whatever_session_is_current() {
    let link = Link::default();
    super::endpoint::revoke_all(&link);
    let secret = mint(&link);
    assert!(super::endpoint::admits(&link, &secret));
    super::endpoint::revoke_all(&link);
    assert!(!super::endpoint::admits(&link, &secret));
    // A later session is unaffected by an earlier revoke_all.
    let next = mint(&link);
    assert!(super::endpoint::admits(&link, &next));
}
