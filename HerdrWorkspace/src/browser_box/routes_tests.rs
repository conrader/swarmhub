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
    rig_with(name, enabled, "", |_| {}).await
}

/// `docker` goes into the fake container CLI; `change` sees the server's boxes before it starts.
async fn rig_with(name: &str, enabled: bool, docker: &str, change: impl FnOnce(&mut Boxes)) -> Rig {
    let (journal_dir, history) = journal(&[name]);
    let cli = tempfile::tempdir().unwrap();
    let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let door_port = door.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = door.accept().await {
            tokio::spawn(fake_door(stream));
        }
    });
    let bin = fake_cli(cli.path(), door_port, docker);
    let data = history.file().parent().unwrap().to_path_buf();
    if enabled {
        crate::browser_box::runtime::initialize_workspace(&data).unwrap();
        save(&data, &Settings { enabled: true, rootful_ok: true, daemon: crate::browser_box::runtime::fixture_daemon(), ..Settings::default() }).unwrap();
    }
    let mut boxes = Boxes::with_folders(vec![bin]);
    change(&mut boxes);
    let boxes = Arc::new(boxes);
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
    assert_eq!(r.get(&path).await, (200, json!({"state":"off","runtime":null,"streams":["vnc","h264"]})));
    // Opening the desktop of an off box says why, as a sentence the page can show.
    assert_eq!(
        r.post(&path, json!({"control":false})).await,
        (409, json!({"error":"The browser box is off on this server."}))
    );
    crate::browser_box::runtime::initialize_workspace(r.w.history.file().parent().unwrap()).unwrap();
    save(r.w.history.file().parent().unwrap(), &Settings { enabled: true, rootful_ok: true, daemon: crate::browser_box::runtime::fixture_daemon(), ..Settings::default() }).unwrap();
    assert_eq!(r.get(&path).await, (200, json!({"state":"stopped","runtime":null,"streams":["vnc","h264"]})));
    // Opening the desktop is a first use: it starts the box.
    r.ticket(false).await;
    assert_eq!(r.get(&path).await, (200, json!({"state":"running","runtime":"docker","streams":["vnc","h264"],"can_resume":true})));
    assert_eq!(r.post(&format!("{path}/stop"), json!({})).await, (200, json!({"state":"stopped"})));
    assert_eq!(r.get(&path).await.1["state"], "stopped");
}

#[tokio::test]
async fn a_warm_ticket_defers_docker_verification_to_the_upgrade() {
    let r = rig("box-warm", true).await;
    r.ticket(false).await;
    let cli = r._cli.path().join("bin/docker");
    let unavailable = cli.with_extension("unavailable");
    std::fs::rename(&cli, &unavailable).unwrap();

    // The daemon was checked a moment ago, and the box's own door proves the rest: Docker is not needed to watch.
    assert!(r.upgrade(&r.ticket(false).await).await.is_ok());
    // Without a recent check the upgrade asks Docker, and refuses when it does not answer.
    *r.w.browser_boxes.daemon_check.lock().unwrap() = None;
    let deadline = tokio::time::Instant::now() + WAIT;
    while r.w.browser_boxes.viewers_for_test(&r.bot) > 0 {
        assert!(tokio::time::Instant::now() < deadline, "the viewer was never released");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ticket = r.ticket(true).await;
    // Not 409, which the apps read as another person in control.
    assert_eq!(r.upgrade(&ticket).await.err(), Some(503));
    assert_eq!(r.upgrade(&ticket).await.err(), Some(401));
    assert!(!crate::desktop::controlled(&r.key()));
    assert_eq!(r.w.browser_boxes.viewers_for_test(&r.bot), 0);

    std::fs::rename(unavailable, cli).unwrap();
    assert!(r.upgrade(&r.ticket(true).await).await.is_ok());
}

#[tokio::test]
async fn opening_a_screen_does_not_wait_for_the_journal_writer() {
    let r = rig("box-writer", true).await;
    let data = r.w.history.file().parent().unwrap().to_path_buf();
    let present = crate::browser_box::present(r.w.history.clone(), data);
    // Another thread holds the writer until both checks are through, or for three seconds when one waits for it.
    let (ready, locked) = std::sync::mpsc::channel();
    let (done, release) = std::sync::mpsc::channel();
    let writer = r.w.history.clone();
    let thread = std::thread::spawn(move || {
        let _db = writer.db().unwrap();
        ready.send(()).unwrap();
        release.recv_timeout(Duration::from_secs(3)).is_ok()
    });
    locked.recv().unwrap();
    assert!(crate::browser_box::known(&r.w, &r.bot).is_ok());
    assert_eq!(present(r.bot.as_str()), Ok(()));
    let _ = done.send(());
    assert!(thread.join().unwrap(), "opening a screen waited for the journal writer");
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
    let delayed = r.ticket(true).await;
    let watching = r.upgrade(&r.ticket(false).await).await.expect("a viewer connects");
    assert_eq!(r.w.browser_boxes.viewers_for_test(&r.bot), 2);
    held.close(None).await.unwrap();
    drop(held);
    r.until_released().await;
    assert_eq!(r.upgrade(&delayed).await.err(), Some(409));
    assert!(!crate::desktop::controlled(&r.key()));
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
    assert_eq!(status["allow_lan_endpoints"], "");
    let list = "192.168.0.1:8443";
    let data = crate::browser_box::data(&rig.w);
    let mut set = crate::browser_box::settings(data);
    set.allow_lan_endpoints = list.into();
    crate::browser_box::save(data, &set).unwrap();
    assert_eq!(rig.get("/api/browser-box").await.1["allow_lan_endpoints"], list);
    assert_eq!(rig.post("/api/browser-box", json!({"enabled":false,"allow_lan_endpoints":""})).await.0, 422);
    // The fake Docker is not rootless: the flag is needed, and the refusal is a 409 with the sentence.
    let (code, refused) = rig.post("/api/browser-box", json!({"enabled":true,"allow_rootful":false})).await;
    assert_eq!(code, 409);
    assert!(refused["error"].as_str().unwrap().contains("root-equivalent access to this server."));
    assert_eq!(rig.get(&format!("/api/browser-boxes/{}", rig.bot)).await.1["state"], "off");
    for stale in [json!({"enabled":true,"allow_rootful":true}),
                  json!({"enabled":true,"allow_rootful":true,"daemon":"replacement"})] {
        assert_eq!(rig.post("/api/browser-box", stale).await.0, 409);
        assert_eq!(rig.get("/api/browser-box").await.1["enabled"], false);
    }
    let (code, on) = rig.post("/api/browser-box", json!({
        "enabled":true, "allow_rootful":true, "daemon":status["daemon"]
    })).await;
    assert_eq!((code, on["enabled"].clone()), (200, json!(true)));
    assert_eq!(rig.get(&format!("/api/browser-boxes/{}", rig.bot)).await.1["state"], "stopped");
    let (code, off) = rig.post("/api/browser-box", json!({"enabled":false})).await;
    assert_eq!((code, off["enabled"].clone()), (200, json!(false)));
    assert_eq!(off["allow_lan_endpoints"], list);
    assert_eq!(rig.get(&format!("/api/browser-boxes/{}", rig.bot)).await.1["state"], "off");
}

/// Asks for the status until `done` holds.
async fn until(rig: &Rig, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = rig.get("/api/browser-box").await.1;
        if done(&status) {
            return status;
        }
        assert!(tokio::time::Instant::now() < deadline, "{status}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A Docker without the pinned image, whose pull ends once `<its folder>/go` exists.
const NO_IMAGE: &str = r#"here="$(dirname "$0")"
if [ "$1 $2" = "image inspect" ] && [ ! -e "$here/pulled" ]; then echo 'No such image' >&2; exit 1; fi
if [ "$1" = pull ]; then while [ ! -e "$here/go" ]; do sleep 0.05; done; touch "$here/pulled"; exit 0; fi"#;

#[tokio::test]
async fn two_requests_make_one_job_and_a_bot_makes_none() {
    let rig = rig_with("ab", false, NO_IMAGE, |boxes| {
        boxes.host.mac = true;
        boxes.image = crate::browser_box::IMAGE.into();
    }).await;
    let url = rig.url("/api/browser-box/install");
    // A bot's programs never get the access token (`TOKEN_ENV` is taken from their environment).
    let nobody = rig.http.post(&url).header("origin", rig.origin())
        .header("content-type", "application/json").body("{}").send().await.unwrap();
    assert_eq!(nobody.status().as_u16(), 401);
    let before = rig.get("/api/browser-box").await.1;
    assert_eq!((&before["install_job"], &before["enabled"]), (&Value::Null, &json!(false)));
    assert_eq!(rig.post("/api/browser-box/install", json!({"force":true})).await.0, 422);

    let (one, two) = tokio::join!(rig.post("/api/browser-box/install", json!({})), rig.post("/api/browser-box/install", json!({})));
    for (code, status) in [one, two] {
        assert_eq!((code, &status["install_job"]["state"]), (202, &json!("running")), "{status}");
    }
    let pulling = until(&rig, |status| status["install_job"]["total_bytes"].as_u64().is_some_and(|bytes| bytes > 500_000_000)).await;
    assert_eq!((&pulling["install_job"]["step"], &pulling["enabled"]), (&json!("download"), &json!(false)));
    // The switch waits its turn, both ways.
    for enabled in [true, false] {
        let (code, busy) = rig.post("/api/browser-box", json!({"enabled":enabled})).await;
        assert_eq!((code, &busy["error"]), (409, &json!(crate::browser_box::install::BUSY)));
    }
    std::fs::write(rig._cli.path().join("bin/go"), "").unwrap();
    let done = until(&rig, |status| status["install_job"]["state"] != "running").await;
    assert_eq!((&done["install_job"]["state"], &done["enabled"]), (&json!("done"), &json!(true)), "{done}");
    assert_eq!(done["install_job"]["done_bytes"], done["install_job"]["total_bytes"]);
    let log = std::fs::read_to_string(rig._cli.path().join("log")).unwrap();
    assert_eq!(log.lines().filter(|line| line.starts_with("pull ")).count(), 1);
    // Turned off, the finished job says nothing any more.
    assert_eq!(rig.post("/api/browser-box", json!({"enabled":false})).await.1["install_job"], Value::Null);
}

#[tokio::test]
async fn the_plain_switch_shows_the_images_download_too() {
    let rig = rig_with("ab", false, NO_IMAGE, |boxes| boxes.image = crate::browser_box::IMAGE.into()).await;
    let daemon = rig.get("/api/browser-box").await.1["daemon"].clone();
    let turned = rig.post("/api/browser-box", json!({"enabled":true,"allow_rootful":true,"daemon":daemon}));
    let watched = async {
        let status = until(&rig, |status| status["install_job"]["step"] == "download").await;
        assert_eq!((&status["install_job"]["state"], &status["install_job"]["done_bytes"]), (&json!("running"), &json!(0)));
        std::fs::write(rig._cli.path().join("bin/go"), "").unwrap();
    };
    let ((code, on), ()) = tokio::join!(turned, watched);
    assert_eq!((code, &on["enabled"], &on["install_job"]["state"]), (200, &json!(true), &json!("done")));
    // A server that is no Mac installs no Docker.
    let (code, refused) = rig.post("/api/browser-box/install", json!({})).await;
    assert_eq!(code, 409);
    assert!(refused["error"].as_str().unwrap().contains("does not install Docker on this kind of server"));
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
    assert_eq!(refused["error"], "Shop holds the Browser Box. Hand off interactive Browser Box actions to Shop.");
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

#[tokio::test]
async fn browser_box_keys_totp_and_passkey_routes() {
    let r = rig("keys-bot", true).await;
    let data = crate::browser_box::data(&r.w).to_path_buf();
    let origin = format!("http://127.0.0.1:{}", r.port);

    // Seed a persisted passkey with '/', '+', '=' in credentialId.
    let pk = crate::browser_box::keys::StoredPasskey {
        id: "AbCd+Ef/Gh==".into(),
        rp_id: "github.com".into(),
        user_handle: Some("dXNlcg==".into()),
        user_name: Some("konrad".into()),
        private_key: "SUPER_PRIVATE_PKCS8_VALUE".into(),
        is_resident_key: true,
        sign_count: 2,
        created_at_ms: 1_700_000_000_000,
        last_used_at_ms: Some(1_700_000_100_000),
    };
    crate::browser_box::keys::upsert_passkey(&data, &r.bot, pk).unwrap();

    // Add TOTP via otpauth URI and via manual Base32.
    let (st1, t1) = r
        .post(
            &format!("/api/bots/{}/browser-box/totp", r.bot),
            json!({"uri": "otpauth://totp/GitHub:konrad%40acme.io?secret=JBSWY3DPEHPK3PXP&issuer=GitHub"}),
        )
        .await;
    assert_eq!(st1, 200, "{t1}");
    assert_eq!(t1["issuer"], "GitHub");
    assert_eq!(t1["account"], "konrad@acme.io");
    assert!(t1.get("secret").is_none());

    let (st2, t2) = r
        .post(
            &format!("/api/bots/{}/browser-box/totp", r.bot),
            json!({"issuer": "Stripe", "account": "ops@acme.io", "secret": "GEZDGNBVGY3TQOJQ", "digits": 8, "period": 30, "algorithm": "SHA256"}),
        )
        .await;
    assert_eq!(st2, 200, "{t2}");
    assert_eq!(t2["digits"], 8);

    // Invalid secret is rejected without echoing secret back.
    let (bad_st, bad_body) = r
        .post(
            &format!("/api/bots/{}/browser-box/totp", r.bot),
            json!({"issuer": "Bad", "secret": "NOTVALIDBASE32SECRET111"}),
        )
        .await;
    assert_eq!(bad_st, 400);
    assert!(!bad_body.to_string().contains("NOTVALIDBASE32SECRET111"));

    // GET /keys lists passkeys and totp WITHOUT privateKey or TOTP secret.
    let (kst, keys_json) = r
        .get(&format!("/api/bots/{}/browser-box/keys", r.bot))
        .await;
    assert_eq!(kst, 200);
    let raw_keys = keys_json.to_string();
    assert!(!raw_keys.contains("SUPER_PRIVATE_PKCS8_VALUE"));
    assert!(!raw_keys.contains("JBSWY3DPEHPK3PXP"));
    assert!(!raw_keys.contains("GEZDGNBVGY3TQOJQ"));
    assert!(!raw_keys.contains("privateKey"));
    assert_eq!(keys_json["passkeys"][0]["rpId"], "github.com");
    assert_eq!(keys_json["totp"].as_array().unwrap().len(), 2);

    // GET /totp/:id/code returns current code and secondsRemaining, never raw secret.
    let totp_id = t1["id"].as_str().unwrap();
    let (cst, code_json) = r
        .get(&format!("/api/bots/{}/browser-box/totp/{totp_id}/code", r.bot))
        .await;
    assert_eq!(cst, 200, "{code_json}");
    assert_eq!(code_json["code"].as_str().unwrap().len(), 6);
    assert!((1..=30).contains(&code_json["secondsRemaining"].as_u64().unwrap()));
    assert!(!code_json.to_string().contains("JBSWY3DPEHPK3PXP"));

    // POST /totp/:id/type when stopped returns 409.
    let (tst, _) = r
        .post(
            &format!("/api/bots/{}/browser-box/totp/{totp_id}/type", r.bot),
            json!({}),
        )
        .await;
    assert_eq!(tst, 409);

    // DELETE passkey with percent-encoded '/', '+', '=' removes it.
    let del_pk = r
        .http
        .delete(r.url(&format!(
            "/api/bots/{}/browser-box/passkeys/AbCd%2BEf%2FGh%3D%3D",
            r.bot
        )))
        .bearer_auth(TOKEN)
        .header("Origin", &origin)
        .send()
        .await
        .unwrap();
    assert_eq!(del_pk.status(), 200);
    let (_, after_pk) = r
        .get(&format!("/api/bots/{}/browser-box/keys", r.bot))
        .await;
    assert!(after_pk["passkeys"].as_array().unwrap().is_empty());

    // DELETE totp removes it and /code returns 404 afterwards.
    let del_totp = r
        .http
        .delete(r.url(&format!("/api/bots/{}/browser-box/totp/{totp_id}", r.bot)))
        .bearer_auth(TOKEN)
        .header("Origin", &origin)
        .send()
        .await
        .unwrap();
    assert_eq!(del_totp.status(), 200);
    let (missing_code, _) = r
        .get(&format!("/api/bots/{}/browser-box/totp/{totp_id}/code", r.bot))
        .await;
    assert_eq!(missing_code, 404);

    // Now test live CDP WebSocket attachment: POST /totp/:id/type sends Input.insertText
    // and DELETE /passkeys/:id sends WebAuthn.removeCredential.
    let (totp2_id, typed_rx, removed_rx) = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdp_port = listener.local_addr().unwrap().port();
        let (typed_tx, typed_rx) = tokio::sync::oneshot::channel::<String>();
        let (removed_tx, removed_rx) = tokio::sync::oneshot::channel::<String>();
        let typed_tx = std::sync::Mutex::new(Some(typed_tx));
        let removed_tx = std::sync::Mutex::new(Some(removed_tx));

        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
            let body = json!({"webSocketDebuggerUrl": format!("ws://127.0.0.1:{cdp_port}/devtools/browser/test")}).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            let _ = tokio::io::AsyncWriteExt::write_all(&mut s, resp.as_bytes()).await;
            drop(s);

            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message as WsMessage;
            while let Some(Ok(WsMessage::Text(text))) = ws.next().await {
                let msg: Value = serde_json::from_str(text.as_ref()).unwrap();
                let id = msg["id"].clone();
                match msg["method"].as_str() {
                    Some("Target.setAutoAttach") if msg.get("sessionId").is_none() => {
                        let _ = ws.send(WsMessage::Text(json!({"id": id, "result": {}}).to_string().into())).await;
                        if msg.get("sessionId").is_some() {
                            continue;
                        }
                        let _ = ws.send(WsMessage::Text(json!({
                            "method": "Target.attachedToTarget",
                            "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://stripe.com"}}
                        }).to_string().into())).await;
                    }
                    Some("WebAuthn.enable") => {
                        let _ = ws.send(WsMessage::Text(json!({"id": id, "sessionId": "S1", "result": {}}).to_string().into())).await;
                    }
                    Some("WebAuthn.addVirtualAuthenticator") => {
                        let _ = ws.send(WsMessage::Text(json!({"id": id, "sessionId": "S1", "result": {"authenticatorId": "VA-LIVE"}}).to_string().into())).await;
                    }
                    Some("Input.insertText") => {
                        if let Some(txt) = msg["params"]["text"].as_str()
                            && let Some(tx) = typed_tx.lock().unwrap().take()
                        {
                            let _ = tx.send(txt.to_string());
                        }
                        let _ = ws.send(WsMessage::Text(json!({"id": id, "sessionId": "S1", "result": {}}).to_string().into())).await;
                    }
                    Some("WebAuthn.removeCredential") => {
                        if let Some(cid) = msg["params"]["credentialId"].as_str()
                            && let Some(tx) = removed_tx.lock().unwrap().take()
                        {
                            let _ = tx.send(cid.to_string());
                        }
                        let _ = ws.send(WsMessage::Text(json!({"id": id, "sessionId": "S1", "result": {}}).to_string().into())).await;
                    }
                    _ => {}
                }
            }
        });

        let cdp_base = format!("http://127.0.0.1:{cdp_port}");
        let connector: crate::browser_box::keys::CdpConnect = Arc::new(move || {
            let base = cdp_base.clone();
            Box::pin(async move { crate::browser_box::keys::connect_via_websocket(&base).await })
        });
        assert!(r.w.browser_boxes.webauthn_connect.set(connector).is_ok());

        crate::browser_box::keys::upsert_passkey(
            &data,
            &r.bot,
            crate::browser_box::keys::StoredPasskey {
                id: "live-cred-1".into(),
                rp_id: "stripe.com".into(),
                user_handle: None,
                user_name: Some("ops".into()),
                private_key: "LIVE_PK".into(),
                is_resident_key: true,
                sign_count: 1,
                created_at_ms: 1_000,
                last_used_at_ms: None,
            },
        )
        .unwrap();

        // The first browser ticket waits for Chrome to register its platform authenticator.
        assert!(!r.w.browser_boxes.webauthn_active(&r.bot));
        let _ = r.ticket(false).await;
        assert!(r.w.browser_boxes.webauthn_active(&r.bot));
        (t2["id"].as_str().unwrap().to_string(), typed_rx, removed_rx)
    };

    // Wait briefly for Target.attachedToTarget -> S1 registration, then POST /type.
    let mut typed_ok = false;
    for _ in 0..20 {
        let (st, _) = r
            .post(
                &format!("/api/bots/{}/browser-box/totp/{totp2_id}/type", r.bot),
                json!({}),
            )
            .await;
        if st == 200 {
            typed_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(typed_ok, "expected live TOTP type to succeed");
    let typed_code = tokio::time::timeout(Duration::from_secs(2), typed_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(typed_code.len(), 8);

    // DELETE passkey removes from live CDP authenticator as well.
    let del_live = r
        .http
        .delete(r.url(&format!(
            "/api/bots/{}/browser-box/passkeys/live-cred-1",
            r.bot
        )))
        .bearer_auth(TOKEN)
        .header("Origin", &origin)
        .send()
        .await
        .unwrap();
    assert_eq!(del_live.status(), 200);
    let removed_cid = tokio::time::timeout(Duration::from_secs(2), removed_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(removed_cid, "live-cred-1");
}

#[tokio::test]
async fn resuming_a_screen_cannot_reverse_stop_or_redeem_an_old_grant() {
    let r = rig("box-resume", true).await;
    let path = format!("/api/browser-boxes/{}", r.bot);
    let ticket = r.ticket(true).await;
    assert_eq!(r.post(&format!("{path}/stop"), json!({})).await.0, 200);
    assert_eq!(r.post(&path, json!({"control":false,"existing_only":true})).await.0, 409);
    assert_eq!(r.get(&path).await.1["state"], "stopped");
    let new = r.ticket(false).await;
    assert_eq!(r.upgrade(&ticket).await.err(), Some(503));
    assert!(!crate::desktop::controlled(&r.key()));
    assert!(r.upgrade(&new).await.is_ok());
}

#[tokio::test]
async fn failed_takeover_does_not_replace_the_viewed_box() {
    let r = rig("box-door-retry", true).await;
    let watcher = r.upgrade(&r.ticket(false).await).await.unwrap();
    let boxes = &r.w.browser_boxes;
    let (port, original) = boxes.running(&r.bot).unwrap();
    // Reject the door handshake once without touching a real browser or daemon.
    let reject = TcpListener::bind("127.0.0.1:0").await.unwrap();
    boxes.running.lock().unwrap().get_mut(&r.bot).unwrap().port = reject.local_addr().unwrap().port();
    let failure = tokio::spawn(async move { drop(reject.accept().await.unwrap()) });
    assert_eq!(r.upgrade(&r.ticket(true).await).await.err(), Some(503));
    failure.await.unwrap();
    assert!(!crate::desktop::controlled(&r.key()));
    assert_eq!(boxes.viewers_for_test(&r.bot), 1);
    assert_eq!(boxes.running(&r.bot).unwrap().1.digest(), original.digest());
    boxes.running.lock().unwrap().get_mut(&r.bot).unwrap().port = port;
    drop(watcher);
    let path = format!("/api/browser-boxes/{}", r.bot);
    let (status, body) = r.post(&path, json!({"control":false,"existing_only":true})).await;
    assert_eq!(status, 200);
    let _resumed = r.upgrade(body["path"].as_str().unwrap()).await.unwrap();
    assert_eq!(boxes.running(&r.bot).unwrap().1.digest(), original.digest());
    assert!(!crate::desktop::controlled(&r.key()));
}

#[tokio::test]
async fn release_handoff_endpoint_requires_auth_and_status_exposes_active_handoff() {
    let r = rig("box-handoff-api", true).await;
    let data = crate::browser_box::data(&r.w);

    // Unauthenticated POST is rejected with 401.
    let unauth = r
        .http
        .post(r.url("/api/browser-box/release-handoff"))
        .header("origin", r.origin())
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    // Initially no active waiting_for_person hold.
    let (code, status) = r.get("/api/browser-box").await;
    assert_eq!(code, 200);
    assert_eq!(status["bot"], json!(r.bot));
    assert!(status["waiting_for_person"].is_null(), "{status}");

    // Releasing when none exists returns {"released": false}.
    let (code, empty_rel) = r.post("/api/browser-box/release-handoff", json!({})).await;
    assert_eq!((code, empty_rel), (200, json!({"released": false})));

    // Start box and insert an active waiting_for_person hold + page watch.
    let (_, secrets) = r.w.browser_boxes.ensure(data, &r.bot).await.unwrap();
    let since_ms = crate::history::now();
    crate::browser_box::cleanup::hold(
        data,
        &r.bot,
        &crate::browser_box::WaitingForPerson {
            since_ms,
            handback_seq: 0,
            reason: Some("Shopify 2FA".into()),
            tab_index: Some(2),
            door_digest: secrets.digest(),
        },
    )
    .unwrap();
    assert!(r.w.browser_boxes.page_probe.set(Arc::new(|_, _| {
        Ok(crate::browser_box::keys::PageProbeOutcome::Tab(
            crate::browser_box::keys::PageTabSnapshot {
                target_id: "T1".into(),
                url: "https://example.org/2fa".into(),
                title: "2FA".into(),
                ready_state: "complete".into(),
                time_origin: Some("1000".into()),
                text_appears_match: None,
                text_gone_present: None,
                content_hash: None,
                iframe_sig: None,
            },
        ))
    })).is_ok());
    r.w.browser_boxes
        .arm_page_watch(
            data,
            &r.bot,
            crate::browser_box::watch::WatchSpec {
                reason: Some("Shopify 2FA".into()),
                url_contains: None,
                url_not_contains: None,
                text_appears: None,
                text_gone: None,
                on_reload: None,
                on_dom_change: None,
                clear_waiting: None,
                timeout: Duration::from_secs(600),
                notify_on_timeout: false,
                tab_index: Some(2),
            },
        )
        .await
        .unwrap();
    assert!(r.w.browser_boxes.has_page_watch(&r.bot));

    // GET /api/browser-box exposes active non-expired waiting_for_person summary.
    let (code, status) = r.get("/api/browser-box").await;
    assert_eq!(code, 200);
    assert_eq!(
        status["waiting_for_person"],
        json!({
            "since_ms": since_ms,
            "expires_at_ms": since_ms + crate::browser_box::WAITING_FOR_PERSON_TTL_MS,
            "reason": "Shopify 2FA",
            "tab_index": 2,
        })
    );

    // POST /api/browser-box/release-handoff (defaulting to current holder bot) clears hold and page watch.
    let (code, released) = r.post("/api/browser-box/release-handoff", json!({})).await;
    assert_eq!((code, released), (200, json!({"released": true})));
    assert!(crate::browser_box::cleanup::handoff(data, &r.bot).unwrap().is_none());
    assert!(!r.w.browser_boxes.has_page_watch(&r.bot));
    assert!(r.get("/api/browser-box").await.1["waiting_for_person"].is_null());

    // Calling again returns {"released": false}.
    let (code, again) = r.post("/api/browser-box/release-handoff", json!({})).await;
    assert_eq!((code, again), (200, json!({"released": false})));

    // Explicit bot parameter and empty body work; unknown bot returns 404; invalid field returns 422.
    let expired_since = crate::history::now() - crate::browser_box::WAITING_FOR_PERSON_TTL_MS - 60_000;
    crate::browser_box::cleanup::hold(
        data,
        &r.bot,
        &crate::browser_box::WaitingForPerson {
            since_ms: expired_since,
            handback_seq: 0,
            reason: Some("Expired hold".into()),
            tab_index: None,
            door_digest: secrets.digest(),
        },
    )
    .unwrap();
    // Expired hold without Take Control is hidden in GET /api/browser-box.
    assert!(r.get("/api/browser-box").await.1["waiting_for_person"].is_null());
    // While Take Control is active, even an expired hold is still reported in GET /api/browser-box.
    let _tc = crate::desktop::acquire(r.key()).unwrap();
    assert_eq!(
        r.get("/api/browser-box").await.1["waiting_for_person"]["reason"],
        json!("Expired hold")
    );
    drop(_tc);
    assert_eq!(
        r.post("/api/browser-box/release-handoff", json!({"bot": r.bot})).await,
        (200, json!({"released": true}))
    );

    // A non-expired hold whose handback_seq is behind desktop::handback_seq is hidden when not controlled.
    let current_seq = crate::desktop::handback_seq(&r.key());
    assert!(current_seq >= 1, "dropping Take Control should advance handback_seq");
    crate::browser_box::cleanup::hold(
        data,
        &r.bot,
        &crate::browser_box::WaitingForPerson {
            since_ms: crate::history::now(),
            handback_seq: current_seq - 1,
            reason: Some("Already handed back".into()),
            tab_index: None,
            door_digest: secrets.digest(),
        },
    )
    .unwrap();
    assert!(r.get("/api/browser-box").await.1["waiting_for_person"].is_null());

    // A fresh hold at current handback_seq is hidden once the person writes to the bot (`asked == true`).
    let asked_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let asked_clone = asked_flag.clone();
    r.w.browser_boxes.set_asked(Arc::new(move |_, _| {
        ("Bot".into(), asked_clone.load(std::sync::atomic::Ordering::SeqCst))
    }));
    crate::browser_box::cleanup::hold(
        data,
        &r.bot,
        &crate::browser_box::WaitingForPerson {
            since_ms: crate::history::now(),
            handback_seq: current_seq,
            reason: Some("Waiting on user".into()),
            tab_index: None,
            door_digest: secrets.digest(),
        },
    )
    .unwrap();
    assert_eq!(
        r.get("/api/browser-box").await.1["waiting_for_person"]["reason"],
        json!("Waiting on user")
    );
    asked_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(r.get("/api/browser-box").await.1["waiting_for_person"].is_null());
    // While live Take Control is active, `waiting_for_person` remains visible.
    let _tc2 = crate::desktop::acquire(r.key()).unwrap();
    assert_eq!(
        r.get("/api/browser-box").await.1["waiting_for_person"]["reason"],
        json!("Waiting on user")
    );
    drop(_tc2);
    assert_eq!(
        r.post("/api/browser-box/release-handoff", json!({"bot": r.bot})).await,
        (200, json!({"released": true}))
    );

    // connect_screen performs a read-only expiry check without mutating SQLite or cancelling page watches.
    crate::browser_box::cleanup::hold(
        data,
        &r.bot,
        &crate::browser_box::WaitingForPerson {
            since_ms: expired_since,
            handback_seq: crate::desktop::handback_seq(&r.key()),
            reason: Some("Expired during screen connect".into()),
            tab_index: Some(1),
            door_digest: vec![9; 32],
        },
    )
    .unwrap();
    r.w.browser_boxes
        .arm_page_watch(
            data,
            &r.bot,
            crate::browser_box::watch::WatchSpec {
                reason: Some("Expired during screen connect".into()),
                url_contains: None,
                url_not_contains: None,
                text_appears: None,
                text_gone: None,
                on_reload: None,
                on_dom_change: None,
                clear_waiting: None,
                timeout: Duration::from_secs(600),
                notify_on_timeout: false,
                tab_index: Some(1),
            },
        )
        .await
        .unwrap();
    assert!(r.w.browser_boxes.has_page_watch(&r.bot));
    let (_stream, _viewer) = crate::browser_box::connect_screen(
        &r.w,
        &r.bot,
        crate::browser_box::Service::View,
        &secrets.digest(),
    )
    .await
    .expect("expired hold with mismatched door_digest must not block connect_screen");
    assert!(
        crate::browser_box::cleanup::handoff(data, &r.bot).unwrap().is_some(),
        "connect_screen must not mutate SQLite handoff row"
    );
    assert!(
        r.w.browser_boxes.has_page_watch(&r.bot),
        "connect_screen must not cancel armed page watch"
    );
    assert_eq!(
        r.post("/api/browser-box/release-handoff", json!({"bot": r.bot})).await,
        (200, json!({"released": true}))
    );
    assert_eq!(
        r.post("/api/browser-box/release-handoff", json!({"bot": "unknown-bot-id"})).await.0,
        404
    );
    assert_eq!(
        r.post("/api/browser-box/release-handoff", json!({"unexpected": true})).await.0,
        422
    );
    let empty_body_resp = r
        .http
        .post(r.url("/api/browser-box/release-handoff"))
        .bearer_auth(TOKEN)
        .header("origin", r.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(empty_body_resp.status().as_u16(), 200);
}

#[tokio::test]
async fn h264_streams_protocol_routing_legacy_fallback_and_control_parity() {
    assert_eq!(crate::browser_box::advertised_streams_from(None), &["vnc", "h264"]);
    assert_eq!(crate::browser_box::advertised_streams_from(Some("1")), &["vnc", "h264"]);
    assert_eq!(crate::browser_box::advertised_streams_from(Some("0")), &["vnc"]);
    assert!(crate::browser_box::h264_enabled_from(None));
    assert!(!crate::browser_box::h264_enabled_from(Some("0")));

    let r = rig("box-h264", true).await;
    let path = format!("/api/browser-boxes/{}", r.bot);

    // Status advertises both vnc and h264 by default.
    let (code, status) = r.get(&path).await;
    assert_eq!(code, 200);
    assert_eq!(status["streams"], json!(["vnc", "h264"]));

    // Unknown protocol is rejected with 422.
    assert_eq!(
        r.post(&path, json!({"control": false, "protocol": "webrtc"})).await.0,
        422
    );

    // Start the box via default (omitted) protocol -> starts box with 5 secrets.
    let vnc_view = r.ticket(false).await;
    assert!(r.upgrade(&vnc_view).await.is_ok());
    let (_, secrets) = r.w.browser_boxes.running(&r.bot).unwrap();
    assert!(secrets.view_h264.is_some());
    assert!(secrets.control_h264.is_some());

    // Replace the door listener with a recording spy so we verify the exact secret knocked per protocol/control.
    let knocks = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let spy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let spy_port = spy.local_addr().unwrap().port();
    let knocks_srv = knocks.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = spy.accept().await {
            let knocks = knocks_srv.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut read = BufReader::new(read);
                let mut line = String::new();
                if read.read_line(&mut line).await.is_ok() {
                    knocks.lock().unwrap().push(line.trim_end().to_string());
                    let _ = write.write_all(b"OK\n").await;
                    let mut sink = [0u8; 64];
                    while matches!(tokio::io::AsyncReadExt::read(&mut read, &mut sink).await, Ok(n) if n > 0) {}
                }
            });
        }
    });
    r.w.browser_boxes.running.lock().unwrap().get_mut(&r.bot).unwrap().port = spy_port;

    // 1) protocol: "h264", control: false -> knocks with view_h264 secret.
    let (code, body) = r.post(&path, json!({"control": false, "protocol": "h264"})).await;
    assert_eq!(code, 200, "{body}");
    let h264_view = r.upgrade(body["path"].as_str().unwrap()).await.expect("h264 view connects");
    assert_eq!(
        knocks.lock().unwrap().last().map(String::as_str),
        Some(format!("SWARMHUB {}", secrets.view_h264.as_deref().unwrap()).as_str())
    );
    assert!(!crate::desktop::controlled(&r.key()));
    drop(h264_view);

    // 2) protocol: "h264", control: true -> knocks with control_h264 secret and acquires CONTROLLERS lock.
    let (code, body) = r.post(&path, json!({"control": true, "protocol": "h264"})).await;
    assert_eq!(code, 200, "{body}");
    let mut h264_ctrl = r.upgrade(body["path"].as_str().unwrap()).await.expect("h264 control connects");
    assert_eq!(
        knocks.lock().unwrap().last().map(String::as_str),
        Some(format!("SWARMHUB {}", secrets.control_h264.as_deref().unwrap()).as_str())
    );
    assert!(crate::desktop::controlled(&r.key()));

    // Holding H.264 control blocks both a second H.264 controller AND a VNC controller with 409.
    let (_, h264_second) = r.post(&path, json!({"control": true, "protocol": "h264"})).await;
    assert_eq!(r.upgrade(h264_second["path"].as_str().unwrap()).await.err(), Some(409));
    let vnc_second = r.ticket(true).await;
    assert_eq!(r.upgrade(&vnc_second).await.err(), Some(409));

    // Closing H.264 control releases lock, bumps handback_seq, and queues BOX_HANDBACK_NOTICE.
    let seq_before = crate::desktop::handback_seq(&r.key());
    h264_ctrl.close(None).await.unwrap();
    drop(h264_ctrl);
    r.until_released().await;
    assert!(crate::desktop::handback_seq(&r.key()) > seq_before);

    // Bot take_back terminates an active H.264 control session and exposes note on GET status.
    let (_, body2) = r.post(&path, json!({"control": true, "protocol": "h264"})).await;
    let _h264_ctrl2 = r.upgrade(body2["path"].as_str().unwrap()).await.expect("h264 control reconnects");
    assert!(crate::desktop::take_back(&r.key(), "Bot took the browser back.".into()));
    r.until_released().await;
    assert_eq!(r.get(&path).await.1["note"], json!("Bot took the browser back."));

    // 3) Older running door without H.264 secrets: H.264 upgrade returns 503 cleanly without leaking control,
    //    while VNC upgrade still works.
    {
        let mut map = r.w.browser_boxes.running.lock().unwrap();
        let running = map.get_mut(&r.bot).unwrap();
        running.secrets.view_h264 = None;
        running.secrets.control_h264 = None;
    }
    let seq_legacy = crate::desktop::handback_seq(&r.key());
    let (_, legacy_h264) = r.post(&path, json!({"control": true, "protocol": "h264"})).await;
    assert_eq!(r.upgrade(legacy_h264["path"].as_str().unwrap()).await.err(), Some(503));
    assert!(!crate::desktop::controlled(&r.key()));
    assert_eq!(crate::desktop::handback_seq(&r.key()), seq_legacy);

    let vnc_fallback = r.ticket(true).await;
    let mut vnc_ctrl = r.upgrade(&vnc_fallback).await.expect("VNC fallback still works");
    assert_eq!(
        knocks.lock().unwrap().last().map(String::as_str),
        Some(format!("SWARMHUB {}", secrets.control).as_str())
    );
    vnc_ctrl.close(None).await.unwrap();
    drop(vnc_ctrl);
    r.until_released().await;
}

#[tokio::test]
async fn iphone_webauthn_http_routes_full_ceremony_and_error_handling() {
    let r = rig("box-iphone-wa", true).await;
    let base = format!("/api/browser-boxes/{}/webauthn/iphone", r.bot);

    // Unknown bot returns 404 on all 4 endpoints.
    assert_eq!(
        r.get("/api/browser-boxes/00000000-0000-0000-0000-000000000000/webauthn/iphone/status")
            .await
            .0,
        404
    );
    assert_eq!(
        r.post(
            "/api/browser-boxes/00000000-0000-0000-0000-000000000000/webauthn/iphone/start",
            json!({}),
        )
        .await
        .0,
        404
    );

    // Before box starts: status is idle, start returns 409, cancel is idempotent idle.
    assert_eq!(r.get(&format!("{base}/status")).await, (200, json!({"state": "idle"})));
    assert_eq!(r.post(&format!("{base}/start"), json!({})).await.0, 409);
    assert_eq!(
        r.post(&format!("{base}/cancel"), json!({})).await,
        (200, json!({"ok": true, "state": "idle"}))
    );

    // Wire a mock CDP stream representing Chrome + our detached MV3 extension + 1 page tab.
    let (client_tx, mut server_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let (server_tx, client_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let trigger_get_tx = server_tx.clone();
    let once = std::sync::Mutex::new(Some(crate::browser_box::keys::CdpStream {
        tx: client_tx,
        rx: client_rx,
        _guard: Box::new(()),
    }));
    let connector: crate::browser_box::keys::CdpConnect = Arc::new(move || {
        let taken = once.lock().unwrap().take();
        Box::pin(async move { taken.ok_or_else(|| "mock CDP ended".to_string()) })
    });
    let _ = r.w.browser_boxes.webauthn_connect.set(connector);

    let completed_payloads: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let completed_ref = completed_payloads.clone();
    tokio::spawn(async move {
        while let Some(msg) = server_rx.recv().await {
            let id = msg.get("id").and_then(Value::as_u64);
            match msg.get("method").and_then(Value::as_str) {
                Some("Target.setAutoAttach") if msg.get("sessionId").is_none() => {
                    let _ = server_tx.send(json!({ "id": id, "result": {} }));
                    let _ = server_tx.send(json!({
                        "method": "Target.attachedToTarget",
                        "params": {
                            "sessionId": "EXT1",
                            "targetInfo": {
                                "targetId": "EXT-T1",
                                "type": "service_worker",
                                "url": "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/background.js"
                            }
                        }
                    }));
                    let _ = server_tx.send(json!({
                        "method": "Target.attachedToTarget",
                        "params": {
                            "sessionId": "S1",
                            "targetInfo": {
                                "targetId": "T1",
                                "type": "page",
                                "url": "https://idmsa.apple.com/signin"
                            }
                        }
                    }));
                }
                Some("WebAuthn.addVirtualAuthenticator") => {
                    let _ = server_tx.send(json!({ "id": id, "result": { "authenticatorId": "auth-1" } }));
                }
                Some("Runtime.evaluate") => {
                    let expr = msg.pointer("/params/expression").and_then(Value::as_str).unwrap_or("");
                    if expr.contains(".complete(") {
                        completed_ref.lock().unwrap().push(expr.to_string());
                    }
                    let _ = server_tx.send(json!({
                        "id": id,
                        "result": { "result": { "value": { "ok": true, "attached": expr.contains(".attach()") } } }
                    }));
                }
                _ => {
                    if let Some(id) = id {
                        let _ = server_tx.send(json!({ "id": id, "result": {} }));
                    }
                }
            }
        }
    });

    // Start the Browser Box so its authenticator supervisor attaches.
    r.ticket(false).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !r.w.browser_boxes.webauthn_active(&r.bot) {
        assert!(tokio::time::Instant::now() < deadline, "webauthn never became active");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 1) POST /start -> waiting_for_request
    let (st, started) = r.post(&format!("{base}/start"), json!({})).await;
    assert_eq!(st, 200, "{started}");
    let ceremony_id = started["ceremony_id"].as_str().unwrap().to_string();
    assert_eq!(started["state"], "waiting_for_request");
    assert!(started["expires_at_ms"].as_i64().unwrap() > 0);

    // Duplicate start while active -> 409
    assert_eq!(r.post(&format!("{base}/start"), json!({})).await.0, 409);

    // 2) Extension emits onGetRequest -> GET /status returns request_ready with exact schema
    let req_details = "{\"challenge\":\"c1\",\"rpId\":\"apple.com\"}";
    let _ = trigger_get_tx.send(json!({
        "method": "Runtime.bindingCalled",
        "sessionId": "EXT1",
        "params": {
            "name": "__swarmhubWebAuthnEvent",
            "payload": json!({
                "event": "get_request",
                "request_id": 99,
                "kind": "get",
                "request_details_json": req_details,
                "origin": "https://idmsa.apple.com",
                "rp_id": "apple.com"
            }).to_string()
        }
    }));
    let mut ready_body = Value::Null;
    for _ in 0..50 {
        let (code, body) = r.get(&format!("{base}/status")).await;
        assert_eq!(code, 200);
        if body["state"] == "request_ready" {
            ready_body = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(ready_body["ceremony_id"], ceremony_id);
    assert_eq!(ready_body["request"]["request_id"], 99);
    assert_eq!(ready_body["request"]["kind"], "get");
    assert_eq!(ready_body["request"]["request_details_json"], req_details);
    assert_eq!(ready_body["request"]["origin"], "https://idmsa.apple.com");
    assert_eq!(ready_body["request"]["rp_id"], "apple.com");

    // Malformed /complete body must return 400 and never echo assertion secret.
    let bad_resp = r
        .http
        .post(r.url(&format!("{base}/complete")))
        .bearer_auth(TOKEN)
        .header("origin", r.origin())
        .header("content-type", "application/json")
        .body("{\"broken\":\"SUPER_SECRET_ASSERTION_BYTES")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status().as_u16(), 400);
    let bad_text = bad_resp.text().await.unwrap();
    assert!(!bad_text.contains("SUPER_SECRET_ASSERTION_BYTES"), "{bad_text}");

    // 3) POST /complete with valid response_json -> 200 completed
    let assertion = "{\"id\":\"cred-abc\",\"type\":\"public-key\"}";
    let (comp_code, comp_body) = r
        .post(
            &format!("{base}/complete"),
            json!({
                "ceremony_id": ceremony_id,
                "request_id": 99,
                "response_json": assertion,
            }),
        )
        .await;
    assert_eq!(comp_code, 200, "{comp_body}");
    assert_eq!(comp_body, json!({"ok": true, "state": "completed"}));
    assert_eq!(completed_payloads.lock().unwrap().len(), 1);

    let (st_after, body_after) = r.get(&format!("{base}/status")).await;
    assert_eq!(st_after, 200);
    assert_eq!(body_after["state"], "completed");

    // 4) Start a second ceremony and cancel it cleanly.
    let (st2, started2) = r.post(&format!("{base}/start"), json!({})).await;
    assert_eq!(st2, 200, "{started2}");
    let cid2 = started2["ceremony_id"].as_str().unwrap().to_string();
    assert_eq!(
        r.post(&format!("{base}/cancel"), json!({"ceremony_id": "wrong-ceremony"})).await.0,
        409
    );
    let (cancel_code, cancel_body) = r
        .post(&format!("{base}/cancel"), json!({"ceremony_id": cid2}))
        .await;
    assert_eq!(cancel_code, 200, "{cancel_body}");
    assert_eq!(cancel_body, json!({"ok": true, "state": "cancelled"}));
}
