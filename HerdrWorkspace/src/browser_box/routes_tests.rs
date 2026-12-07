use crate::browser_box::{Boxes, Settings, lifecycle_tests::fake_cli, relay, save};
use crate::{Workspace, bots::testing::{id_of, journal}};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream, UnixListener, UnixStream},
    task::JoinHandle,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{self, client::IntoClientRequest},
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
// Includes the cold start of the stateful fake daemon and its inspected resources.
const WAIT: Duration = Duration::from_secs(60);

/// A bridge on a loopback port with one registered bot, the fake container CLI, and a fake door
/// that answers every knock `OK`, then keeps the connection open and answers MCP lines.
struct Rig {
    _journal: tempfile::TempDir,
    _cli: tempfile::TempDir,
    w: Workspace,
    bot: String,
    port: u16,
    http: reqwest::Client,
    server: JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.server.abort();
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn fake_door(stream: TcpStream) {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let mut line = String::new();
    if read.read_line(&mut line).await.is_err() || write.write_all(b"OK\n").await.is_err() {
        return;
    }
    loop {
        line.clear();
        if !matches!(read.read_line(&mut line).await, Ok(n) if n > 0) {
            return;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = message.get("id").cloned() else { continue };
        let result = match message["method"].as_str() {
            Some("initialize") => json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}),
            Some("tools/call") => json!({"content":[{"type":"text","text":message["params"]["arguments"]["text"]}]}),
            _ => json!({}),
        };
        let mut bytes = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"result":result})).unwrap();
        bytes.push(b'\n');
        if write.write_all(&bytes).await.is_err() {
            return;
        }
    }
}

async fn rig(name: &str, enabled: bool) -> Rig {
    let (journal_dir, history) = journal(&[name]);
    let cli = tempfile::tempdir().unwrap();
    let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let door_port = door.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = door.accept().await {
            tokio::spawn(fake_door(stream));
        }
    });
    let bin = fake_cli(cli.path(), door_port, "");
    let data = history.file().parent().unwrap().to_path_buf();
    if enabled {
        save(&data, &Settings { enabled: true, rootful_ok: true, daemon: crate::browser_box::runtime::fixture_daemon(), ..Settings::default() }).unwrap();
    }
    let boxes = Arc::new(Boxes::with_folders(vec![bin]));
    // The first run of a freshly written script can be slow on a busy Mac; find it up front.
    assert!(boxes.runtime().await.is_some());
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
        browser_boxes: boxes,
        port,
        token: TOKEN.into(),
    };
    let app = crate::workspace_router(w.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::builder().no_proxy().timeout(WAIT).build().unwrap();
    Rig { _journal: journal_dir, _cli: cli, w, bot: id_of(name), port, http, server }
}

async fn answer(response: reqwest::Response) -> (u16, Value) {
    let status = response.status().as_u16();
    (status, serde_json::from_slice(&response.bytes().await.unwrap()).unwrap_or(Value::Null))
}

impl Rig {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
    async fn get(&self, path: &str) -> (u16, Value) {
        answer(self.http.get(self.url(path)).bearer_auth(TOKEN).send().await.unwrap()).await
    }
    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let response = self
            .http
            .post(self.url(path))
            .bearer_auth(TOKEN)
            .header("origin", self.origin())
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        answer(response).await
    }
    async fn ticket(&self, control: bool) -> String {
        let (status, body) = self.post(&format!("/api/browser-boxes/{}", self.bot), json!({"control":control})).await;
        assert_eq!(status, 200, "{body}");
        let path = body["path"].as_str().unwrap().to_string();
        assert!(path.starts_with("/desktop/session/"), "{path}");
        path
    }
    async fn upgrade_from(&self, path: &str, origin: &str) -> Result<Socket, u16> {
        let tcp = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let mut request = format!("ws://127.0.0.1:{}{path}", self.port).into_client_request().unwrap();
        request.headers_mut().insert("origin", origin.parse().unwrap());
        match tokio_tungstenite::client_async(request, MaybeTlsStream::Plain(tcp)).await {
            Ok((socket, _)) => Ok(socket),
            Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
            Err(error) => panic!("upgrade failed: {error}"),
        }
    }
    async fn upgrade(&self, path: &str) -> Result<Socket, u16> {
        self.upgrade_from(path, &self.origin()).await
    }
    fn key(&self) -> String {
        crate::desktop::Screen::Box { bot: self.bot.clone() }.key()
    }
    async fn until_released(&self) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while crate::desktop::controlled(&self.key()) {
            assert!(tokio::time::Instant::now() < deadline, "control was never released");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn status_says_off_until_enabled() {
    let r = rig("box-status", false).await;
    let path = format!("/api/browser-boxes/{}", r.bot);
    assert_eq!(r.get(&path).await, (200, json!({"state":"off","runtime":null})));
    // Opening the desktop of an off box says why, as a sentence the page can show.
    assert_eq!(
        r.post(&path, json!({"control":false})).await,
        (409, json!({"error":"The browser box is off on this server."}))
    );
    save(r.w.history.file().parent().unwrap(), &Settings { enabled: true, rootful_ok: true, daemon: crate::browser_box::runtime::fixture_daemon(), ..Settings::default() }).unwrap();
    assert_eq!(r.get(&path).await, (200, json!({"state":"stopped","runtime":null})));
    // Opening the desktop is a first use: it starts the box.
    r.ticket(false).await;
    assert_eq!(r.get(&path).await, (200, json!({"state":"running","runtime":"docker"})));
    assert_eq!(r.post(&format!("{path}/stop"), json!({})).await, (200, json!({"state":"stopped"})));
    assert_eq!(r.get(&path).await.1["state"], "stopped");
}

#[tokio::test]
async fn a_second_controller_is_refused() {
    let r = rig("box-second", true).await;
    let (first, second) = (r.ticket(true).await, r.ticket(true).await);
    let mut held = r.upgrade(&first).await.expect("the first controller connects");
    assert!(crate::desktop::controlled(&r.key()));
    assert_eq!(r.w.browser_boxes.viewers_for_test(&r.bot), 1);
    assert_eq!(r.upgrade(&second).await.err(), Some(409));
    // A watcher is not a controller: it still connects.
    let watching = r.upgrade(&r.ticket(false).await).await.expect("a viewer connects");
    assert_eq!(r.w.browser_boxes.viewers_for_test(&r.bot), 2);
    held.close(None).await.unwrap();
    drop(held);
    r.until_released().await;
    assert!(r.upgrade(&r.ticket(true).await).await.is_ok());
    drop(watching);
}

#[tokio::test]
async fn a_launch_desktop_keeps_one_controller_too() {
    let key = crate::desktop::Screen::Launch("/launch/one-controller".into()).key();
    let held = crate::desktop::acquire(key.clone()).expect("the first controller");
    assert_eq!(crate::desktop::acquire(key.clone()).err(), Some(axum::http::StatusCode::CONFLICT));
    drop(held);
    assert!(crate::desktop::acquire(key).is_ok());
}

#[tokio::test]
async fn holding_control_pauses_the_tool() {
    let r = rig("box-pause", true).await;
    let socket = r._journal.path().join("browser.sock");
    let bot = r.bot.clone();
    relay::serve_on(
        UnixListener::bind(&socket).unwrap(),
        Arc::new(move |_| Ok(bot.clone())),
        r.w.browser_boxes.clone(),
        r.w.history.file().parent().unwrap().to_path_buf(),
    );
    let tool = UnixStream::connect(&socket).await.unwrap();
    let (read, mut write) = tool.into_split();
    let mut read = BufReader::new(read);
    let mut recv = async || -> Value {
        let mut line = String::new();
        tokio::time::timeout(WAIT, read.read_line(&mut line)).await.unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    };
    write.write_all(b"{\"launch\":\"00112233445566778899aabbccddeeff\"}\n").await.unwrap();
    assert_eq!(recv().await, json!({"ok":true}));
    let mut send = async |message: Value| {
        let mut bytes = serde_json::to_vec(&message).unwrap();
        bytes.push(b'\n');
        write.write_all(&bytes).await.unwrap();
    };
    send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})).await;
    assert_eq!(recv().await["id"], 1);
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
    let call = |id: u64, text: &str| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"browser_click","arguments":{"text":text}}});

    let mut held = r.upgrade(&r.ticket(true).await).await.expect("control connects");
    send(call(7, "while held")).await;
    assert_eq!(
        recv().await["result"]["content"][0]["text"],
        "The person has taken over the browser. Wait, or ask them to hand it back."
    );
    held.close(None).await.unwrap();
    drop(held);
    r.until_released().await;
    send(call(8, "after")).await;
    let reply = recv().await;
    assert_eq!(reply["id"], 8);
    assert_eq!(reply["result"]["content"][0]["text"], "after");
}

#[tokio::test]
async fn cross_origin_upgrade_is_forbidden() {
    let r = rig("box-origin", true).await;
    let path = r.ticket(true).await;
    assert_eq!(r.upgrade_from(&path, "http://evil.example").await.err(), Some(403));
    assert!(!crate::desktop::controlled(&r.key()));
    assert_eq!(r.w.browser_boxes.viewers_for_test(&r.bot), 0);
}

#[tokio::test]
async fn a_removed_bot_has_no_box() {
    let r = rig("box-removed", true).await;
    let path = format!("/api/browser-boxes/{}", r.bot);
    assert_eq!(r.get("/api/browser-boxes/nobody-id").await.0, 404);
    // A ticket issued before the removal does not open the box afterwards.
    let ticket = r.ticket(false).await;
    assert_eq!(r.post(&format!("/api/bots/{}/remove", r.bot), json!({})).await.0, 200);
    assert_eq!(r.get(&path).await.0, 404);
    assert_eq!(r.post(&path, json!({"control":false})).await.0, 404);
    assert_eq!(r.post(&format!("{path}/stop"), json!({})).await.0, 404);
    assert_eq!(r.upgrade(&ticket).await.err(), Some(404));
}

#[tokio::test]
async fn stop_reports_pending_until_container_absence_can_be_verified() {
    let r = rig("box-stop-retry", true).await;
    r.ticket(false).await;
    let cli = r._cli.path().join("bin/docker");
    let unavailable = cli.with_extension("unavailable");
    std::fs::rename(&cli, &unavailable).unwrap();
    let path = format!("/api/browser-boxes/{}", r.bot);
    let (status, body) = r.post(&format!("{path}/stop"), json!({})).await;
    assert_eq!((status, body["state"].as_str()), (503, Some("stopping")));
    assert!(!body["error"].as_str().unwrap().is_empty());
    assert_eq!(r.get(&path).await.1["state"], "stopping");
    std::fs::rename(unavailable, cli).unwrap();
    assert_eq!(r.post(&format!("{path}/stop"), json!({})).await, (200, json!({"state":"stopped"})));
}

#[tokio::test]
async fn removing_a_bot_removes_its_box_network_and_volume() {
    let r = rig("box-gone", true).await;
    r.ticket(false).await; // starts the box
    let data = r.w.history.file().parent().unwrap();
    let owner = crate::browser_box::runtime::Owner::new(data, &r.bot).unwrap();
    let objects = r._cli.path().join("fake-docker");
    let paths = [
        objects.join(format!("container-{}.json", owner.box_name())),
        objects.join(format!("container-{}.json", owner.door_name())),
        objects.join(format!("network-{}.json", owner.network_name())),
        objects.join(format!("volume-{}.json", owner.volume_name())),
    ];
    assert!(paths.iter().all(|p| p.exists()));
    let (status, body) = r.post(&format!("/api/bots/{}/remove", r.bot), json!({})).await;
    assert_eq!((status, body["removed"].as_str()), (200, Some(r.bot.as_str())));
    let deadline = tokio::time::Instant::now() + WAIT;
    while crate::browser_box::cleanup::record(data, &r.bot).unwrap().is_some() {
        assert!(tokio::time::Instant::now() < deadline, "cleanup remains pending");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(paths.iter().all(|p| !p.exists()));
    assert_eq!(r.w.browser_boxes.state(data, &r.bot), "stopped");
}

#[tokio::test]
async fn the_server_setting_turns_on_and_off() {
    let rig = rig("ab", false).await;
    let (code, status) = rig.get("/api/browser-box").await;
    assert_eq!((code, status["enabled"].clone(), status["runtime"].clone()), (200, json!(false), json!("docker")));
    // The fake Docker is not rootless: the flag is needed, and the refusal is a 409 with the sentence.
    let (code, refused) = rig.post("/api/browser-box", json!({"enabled":true,"allow_rootful":false})).await;
    assert_eq!(code, 409);
    assert!(refused["error"].as_str().unwrap().contains("root-equivalent access to this server."));
    assert_eq!(rig.get(&format!("/api/browser-boxes/{}", rig.bot)).await.1["state"], "off");
    let (code, on) = rig.post("/api/browser-box", json!({"enabled":true,"allow_rootful":true})).await;
    assert_eq!((code, on["enabled"].clone()), (200, json!(true)));
    assert_eq!(rig.get(&format!("/api/browser-boxes/{}", rig.bot)).await.1["state"], "stopped");
    let (code, off) = rig.post("/api/browser-box", json!({"enabled":false})).await;
    assert_eq!((code, off["enabled"].clone()), (200, json!(false)));
    assert_eq!(rig.get(&format!("/api/browser-boxes/{}", rig.bot)).await.1["state"], "off");
}

#[tokio::test]
async fn password_import_refuses_bad_requests_without_quoting_them() {
    let r = rig("pw-check", true).await;
    let path = format!("/api/browser-boxes/{}/passwords", r.bot);
    let one = |url: &str, password: &str| json!({"logins":[{"url":url,"username":"alice","password":password}]});
    for (body, why) in [
        (json!({"logins":[]}), "Tick at least one site to import."),
        (one("ftp://example.com/", "S3cret-known-pw!"), "Only http and https sites can be imported."),
        (one("not a url S3cret-known-pw!", "x"), "A site's address could not be read."),
        (one("https://example.com/", ""), "A login without a password cannot be imported."),
        (one("https://example.com/", &"p".repeat(4097)), "A site's address, user name or password is too long."),
        (json!({"logins":[{"url":"https://example.com/","username":"alice","password":7}]}), "The passwords could not be read."),
        (json!({"logins":"S3cret-known-pw!"}), "The passwords could not be read."),
    ] {
        let (status, answer) = r.post(&path, body).await;
        assert_eq!((status, answer["error"].as_str()), (400, Some(why)));
        assert!(!answer.to_string().contains("S3cret-known-pw!"));
    }
    let many: Vec<Value> = (0..5001)
        .map(|i| json!({"url":format!("https://s{i}.example.com/"),"username":"a","password":"b"}))
        .collect();
    let (status, answer) = r.post(&path, json!({ "logins": many })).await;
    assert_eq!((status, answer["error"].as_str()), (400, Some("Import at most 5000 passwords at a time.")));
    // Nothing ran: no box, no import container.
    assert_eq!(r.get(&format!("/api/browser-boxes/{}", r.bot)).await.1["state"], "stopped");
    let (status, _) = r.post("/api/browser-boxes/00000000-0000-0000-0000-000000000000/passwords", one("https://example.com/", "x")).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn password_import_is_refused_while_the_box_is_off() {
    let r = rig("pw-off", false).await;
    let body = json!({"logins":[{"url":"https://example.com/","username":"alice","password":"x"}]});
    let (status, answer) = r.post(&format!("/api/browser-boxes/{}/passwords", r.bot), body).await;
    assert_eq!((status, answer["error"].as_str()), (409, Some("The browser box is off on this server.")));
}

#[tokio::test]
async fn the_person_gives_the_browser_to_another_bot_and_back() {
    let rig = rig("Jarvis", true).await;
    let data = rig.w.history.file().parent().unwrap().to_path_buf();
    rig.w.browser_boxes.set_present(crate::browser_box::present(rig.w.history.clone(), data.clone()));
    // A second bot on the same server.
    let shop = crate::bots::Registration { id: id_of("Shop"), name: Some("Shop".into()), main: Some(false), template: Some("fixture".into()), model: Some(String::new()), ..Default::default() };
    crate::bots::register(&rig.w.history.db().unwrap(), &shop, 5).unwrap().unwrap();
    assert_eq!(rig.get("/api/browser-box").await.1["bot"], json!(rig.bot));
    let (code, given) = rig.post("/api/browser-box/bot", json!({"bot": id_of("Shop")})).await;
    assert_eq!((code, given["bot"].clone()), (200, json!(id_of("Shop"))));
    // The holder alone, without probing the runtime.
    assert_eq!(rig.get("/api/browser-box/bot").await, (200, json!({"bot": id_of("Shop")})));
    assert_eq!(crate::browser_box::settings(&data).bot, Some(id_of("Shop")));
    // The old holder cannot open its desktop any more.
    let (code, refused) = rig.post(&format!("/api/browser-boxes/{}", rig.bot), json!({"control":false})).await;
    assert_eq!(code, 409);
    assert_eq!(refused["error"], "Shop holds the Browser Box; hand browser work to Shop.");
    assert_eq!(rig.post("/api/browser-box/bot", json!({"bot": "no-such-bot"})).await.0, 404);
    let (code, back) = rig.post("/api/browser-box/bot", json!({"bot": null})).await;
    assert_eq!((code, back["bot"].clone()), (200, json!(rig.bot)));
    assert_eq!(crate::browser_box::settings(&data).bot, None);
    assert_eq!(crate::browser_box::settings(&data).bot_by.as_deref(), Some(crate::bots::browser::BY_PERSON));
}

#[tokio::test]
async fn main_bot_browser_command_invalidates_chrome_pairing_and_revokes_tokens() {
    let rig = rig("Jarvis", true).await;
    let data = rig.w.history.file().parent().unwrap().to_path_buf();
    let shop = crate::bots::Registration {
        id: id_of("Shop"),
        name: Some("Shop".into()),
        main: Some(false),
        template: Some("fixture".into()),
        model: Some(String::new()),
        ..Default::default()
    };
    crate::bots::register(&rig.w.history.db().unwrap(), &shop, 5).unwrap().unwrap();
    let jarvis_key = crate::bots::testing::session(&rig.w.history, "Jarvis", "t7");
    let shop_key = crate::bots::testing::session(&rig.w.history, "Shop", "t8");

    // Active Chrome pairing request and extension session token before the switch.
    let (_req_id, mut answered) = rig.w.browser_boxes.chrome.request_pairing("My Mac", "Jarvis");
    let token = crate::browser_box::chrome::endpoint::mint(&rig.w.browser_boxes.chrome);
    assert!(rig.w.browser_boxes.chrome.pairing_request().is_some());
    assert!(crate::browser_box::chrome::endpoint::admits(&rig.w.browser_boxes.chrome, &token));

    // A refused non-main call does not invalidate Chrome pairing or tokens.
    let err = crate::bots::desk::answer(
        &rig.w,
        Ok("core".into()),
        &shop_key,
        crate::bots::Ask::Browser { to: Some("Shop".into()) },
    )
    .await
    .unwrap_err();
    assert_eq!(err, crate::bots::browser::MAIN_ONLY);
    assert!(rig.w.browser_boxes.chrome.pairing_request().is_some());
    assert!(crate::browser_box::chrome::endpoint::admits(&rig.w.browser_boxes.chrome, &token));

    // Main bot switches holder to Shop: pairing is denied/cleared and token is revoked.
    let ok = crate::bots::desk::answer(
        &rig.w,
        Ok("core".into()),
        &jarvis_key,
        crate::bots::Ask::Browser { to: Some("Shop".into()) },
    )
    .await
    .unwrap();
    assert!(ok.starts_with("\"Shop\" has the browser now."), "{ok}");
    assert!(rig.w.browser_boxes.chrome.pairing_request().is_none());
    assert_eq!(answered.try_recv().ok(), Some(false));
    assert!(!crate::browser_box::chrome::endpoint::admits(&rig.w.browser_boxes.chrome, &token));
    let set = crate::browser_box::settings(&data);
    assert_eq!(set.bot.as_deref(), Some(id_of("Shop").as_str()));
    assert_eq!(set.bot_by.as_deref(), Some("the main bot (Jarvis) on the person's demand"));

    // Main bot takes it back: another Chrome session is also revoked and settings.bot returns to None.
    let token2 = crate::browser_box::chrome::endpoint::mint(&rig.w.browser_boxes.chrome);
    assert!(crate::browser_box::chrome::endpoint::admits(&rig.w.browser_boxes.chrome, &token2));
    crate::bots::desk::answer(
        &rig.w,
        Ok("core".into()),
        &jarvis_key,
        crate::bots::Ask::Browser { to: None },
    )
    .await
    .unwrap();
    assert!(!crate::browser_box::chrome::endpoint::admits(&rig.w.browser_boxes.chrome, &token2));
    assert_eq!(crate::browser_box::settings(&data).bot, None);
}

#[tokio::test]
async fn browser_box_files_round_trip_and_validation() {
    let r = rig("files-bot", true).await;
    let base = format!("http://127.0.0.1:{}/api/browser-boxes/{}/files", r.port, r.bot);

    // Empty initially (no files volume yet).
    let (status, empty) = r.get(&format!("/api/browser-boxes/{}/files", r.bot)).await;
    assert_eq!(status, 200);
    assert_eq!(empty["files"], json!([]));

    // Upload binary content (non-UTF-8 bytes must survive intact).
    let origin = format!("http://127.0.0.1:{}", r.port);
    let payload: Vec<u8> = vec![0x25, 0x50, 0x44, 0x46, 0x00, 0xff, 0xfe, 0x10, 0x89];
    let upload = r
        .http
        .post(format!("{base}?name=invoice%202026.pdf"))
        .bearer_auth(TOKEN)
        .header("Origin", &origin)
        .body(payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(upload.status(), 200);
    let created: Value = serde_json::from_slice(&upload.bytes().await.unwrap()).unwrap();
    assert_eq!(created["name"], "invoice 2026.pdf");
    assert_eq!(created["size"], payload.len());

    // List now shows the uploaded file.
    let (status, listed) = r.get(&format!("/api/browser-boxes/{}/files", r.bot)).await;
    assert_eq!(status, 200);
    assert_eq!(listed["files"].as_array().unwrap().len(), 1);
    assert_eq!(listed["files"][0]["name"], "invoice 2026.pdf");
    assert_eq!(listed["total_bytes"], payload.len());

    // Download returns exact binary bytes with safe headers.
    let download = r
        .http
        .get(format!("{base}/invoice%202026.pdf"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(download.status(), 200);
    assert_eq!(
        download.headers().get("x-content-type-options").and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert!(
        download
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("attachment;"))
    );
    assert_eq!(download.bytes().await.unwrap().as_ref(), payload.as_slice());

    // Invalid file names are rejected with 400.
    for bad in ["..", ".swarmhub-tmp-abc", "a/b.txt"] {
        let resp = r
            .http
            .post(format!("{base}?name={bad}"))
            .bearer_auth(TOKEN)
            .header("Origin", &origin)
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "expected 400 for {bad}");
    }

    // Delete removes the file, and downloading it afterwards returns 404.
    let del = r
        .http
        .delete(format!("{base}/invoice%202026.pdf"))
        .bearer_auth(TOKEN)
        .header("Origin", &origin)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200);
    let missing = r
        .http
        .get(format!("{base}/invoice%202026.pdf"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    // Unknown bot returns 404; disabled server returns 409.
    assert_eq!(
        r.get("/api/browser-boxes/00000000-0000-0000-0000-000000000000/files").await.0,
        404
    );
    let off = rig("files-off", false).await;
    let (status, answer) = off.get(&format!("/api/browser-boxes/{}/files", off.bot)).await;
    assert_eq!((status, answer["error"].as_str()), (409, Some("The browser box is off on this server.")));
}
