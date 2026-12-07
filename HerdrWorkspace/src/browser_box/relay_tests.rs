use super::*;
use crate::browser_box::{
    Settings,
    chrome::{self, Mode},
    lifecycle_tests::fake_cli,
    save,
};
use serde_json::json;
use std::sync::Mutex as StdMutex;
use tokio::{
    io::AsyncWriteExt,
    net::{
        TcpListener,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{Notify, watch},
};

// Includes the cold start of the stateful fake daemon and its inspected resources.
const WAIT: Duration = Duration::from_secs(60);

/// A fake door and box behind the fake container CLI: the gate answers `OK`, then the box speaks
/// MCP. `initialize` and other requests get a result, `tools/call` echoes its arguments' `text`;
/// a call named `slow` waits for `release`, one named `big` answers with a line over 4 MiB.
struct Rig {
    dir: tempfile::TempDir,
    boxes: Arc<Boxes>,
    socket: PathBuf,
    seen: Arc<StdMutex<Vec<String>>>,
    /// The protocolVersion of each `initialize` the box got.
    asked: Arc<StdMutex<Vec<String>>>,
    kill: watch::Sender<u64>,
    release: Arc<Notify>,
    /// How many box connections the relay closed (the box read their end).
    closed: Arc<std::sync::atomic::AtomicUsize>,
    /// The bot's browser mode, as `Boxes::mode` reads it (Err: the store could not be read).
    mode: Arc<StdMutex<Result<Mode, String>>>,
    /// How many times the relay read the mode.
    mode_reads: Arc<std::sync::atomic::AtomicUsize>,
}

impl Rig {
    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }
    /// How many times the bot's box was started.
    fn runs(&self, bot: &str) -> usize {
        let owner = crate::browser_box::runtime::Owner::new(&self.data(), bot).unwrap();
        let start = format!("create --name {} ", owner.box_name());
        fs::read_to_string(self.dir.path().join("log")).unwrap_or_default().lines().filter(|l| l.starts_with(&start)).count()
    }
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
    /// Closed box connections so far (the start's readiness knock is one).
    fn closed(&self) -> usize {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }
    async fn wait_closed(&self, count: usize) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while self.closed.load(std::sync::atomic::Ordering::SeqCst) < count {
            assert!(tokio::time::Instant::now() < deadline, "the relay never closed {count} box connections");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = Ok(mode);
    }
    /// The store cannot be read: the mode read fails.
    fn mode_unreadable(&self) {
        *self.mode.lock().unwrap() = Err(chrome::MODE_UNREADABLE.to_string());
    }
    fn mode_reads(&self) -> usize {
        self.mode_reads.load(std::sync::atomic::Ordering::SeqCst)
    }
    /// The fake Chrome tool's files: one line per start (`<pid> <secret>`), one per message it got.
    fn chrome_file(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.dir.path().join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
    fn chrome_spawns(&self) -> usize {
        self.chrome_file("chrome-spawns").len()
    }
    fn chrome_seen(&self) -> Vec<String> {
        self.chrome_file("chrome-seen")
    }
    /// The pid and secret of the latest Chrome tool.
    fn chrome_last(&self) -> (String, String) {
        let last = self
            .chrome_file("chrome-spawns")
            .pop()
            .expect("a Chrome tool started");
        let (pid, secret) = last.split_once(' ').unwrap();
        (pid.to_owned(), secret.to_owned())
    }
    async fn wait_chrome_seen(&self, what: &str, count: usize) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while self.chrome_seen().iter().filter(|m| *m == what).count() < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Chrome tool never saw {count} × {what}: {:?}",
                self.chrome_seen()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    /// Konrad's Chrome connects (a fake extension); keep the receiver for as long as it stays connected.
    fn chrome_connects(&self) -> (u64, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let (generation, out, _canceled) = self.boxes.chrome.connect(None);
        (generation, out)
    }
    fn chrome_pauses(&self, generation: u64, paused: bool) {
        self.boxes.chrome.receive(
            generation,
            json!({"event":"state","paused":paused,"attached":1}),
        );
    }
    async fn open(&self) -> Client {
        self.open_as("00112233445566778899aabbccddeeff").await
    }
    async fn open_as(&self, key: &str) -> Client {
        let stream = UnixStream::connect(&self.socket).await.unwrap();
        let (read, mut write) = stream.into_split();
        write.write_all(format!("{{\"launch\":\"{key}\"}}\n").as_bytes()).await.unwrap();
        Client { read: BufReader::new(read), write }
    }
    async fn wait_seen(&self, what: &str, count: usize) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while self.seen().iter().filter(|m| *m == what).count() < count {
            assert!(tokio::time::Instant::now() < deadline, "box never saw {count} × {what}: {:?}", self.seen());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

struct Client {
    read: BufReader<OwnedReadHalf>,
    write: OwnedWriteHalf,
}

impl Client {
    async fn line(&mut self) -> Option<String> {
        let mut line = String::new();
        match tokio::time::timeout(WAIT, self.read.read_line(&mut line)).await.expect("an answer in time") {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line.trim_end().to_string()),
        }
    }
    async fn recv(&mut self) -> Value {
        serde_json::from_str(&self.line().await.expect("a line")).unwrap()
    }
    async fn send_raw(&mut self, line: &str) {
        self.write.write_all(format!("{line}\n").as_bytes()).await.unwrap();
    }
    async fn send(&mut self, message: Value) {
        let mut bytes = serde_json::to_vec(&message).unwrap();
        bytes.push(b'\n');
        self.write.write_all(&bytes).await.unwrap();
    }
    /// Opens the session the way an MCP client does.
    async fn start(&mut self) {
        assert_eq!(self.line().await.as_deref(), Some("{\"ok\":true}"));
        self.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})).await;
        let reply = self.recv().await;
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
        assert!(reply["result"]["serverInfo"]["name"].is_string());
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
    }
}

fn call(id: u64, name: &str, text: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":{"text":text}}})
}

async fn fake_box(stream: tokio::net::TcpStream, seen: Arc<StdMutex<Vec<String>>>, asked: Arc<StdMutex<Vec<String>>>, mut kill: watch::Receiver<u64>, release: Arc<Notify>, closed: Arc<std::sync::atomic::AtomicUsize>) {
    let (read, write) = stream.into_split();
    let write = Arc::new(tokio::sync::Mutex::new(write));
    let mut read = BufReader::new(read);
    let mut gate = String::new();
    if read.read_line(&mut gate).await.is_err() || write.lock().await.write_all(b"OK\n").await.is_err() {
        return;
    }
    kill.borrow_and_update();
    loop {
        let mut line = String::new();
        tokio::select! {
            _ = kill.changed() => {
                // A slow answer still waiting holds the write half: close it for the relay to see.
                let _ = write.lock().await.shutdown().await;
                return;
            }
            read = read.read_line(&mut line) => if !matches!(read, Ok(n) if n > 0) {
                closed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return;
            },
        }
        let message: Value = serde_json::from_str(&line).unwrap();
        let method = message["method"].as_str().unwrap_or("reply").to_string();
        seen.lock().unwrap().push(method.clone());
        if method == "initialize" {
            asked.lock().unwrap().push(message["params"]["protocolVersion"].as_str().unwrap_or_default().to_string());
        }
        let Some(id) = message.get("id").cloned() else { continue };
        let reply = match method.as_str() {
            "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}),
            "tools/call" if message["params"]["name"] == "big" => {
                json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"x".repeat(LINE_LIMIT + 10)}]}})
            }
            "tools/list" => json!({"jsonrpc":"2.0","id":id,"result":{"tools":[{"name":"fake_tool"}]}}),
            "tools/call"
                if message["params"]["name"] == "browser_file_upload"
                    && message["params"]["arguments"].get("paths").is_some() =>
            {
                json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":message["params"]["arguments"]["paths"].to_string()}]}})
            }
            "tools/call" => json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":message["params"]["arguments"]["text"]}]}}),
            _ => json!({"jsonrpc":"2.0","id":id,"result":{}}),
        };
        if message["params"]["name"] == "bad_utf8" {
            let text = message["params"]["arguments"]["text"].as_str().unwrap_or_default();
            let mut bytes = format!("{{\"jsonrpc\":\"2.0\",\"result\":{{\"text\":\"{text}").into_bytes();
            bytes.push(0xff);
            bytes.extend_from_slice(format!("\"}},\"id\":{id}}}\n").as_bytes());
            let _ = write.lock().await.write_all(&bytes).await;
            continue;
        }
        if message["params"]["name"] == "big_last" {
            // The MCP SDK's order: result first, id last; a nested "id" sits in the line's start.
            let line = format!(
                "{{\"result\":{{\"content\":[{{\"type\":\"text\",\"id\":5,\"text\":\"{}\"}}]}},\"jsonrpc\":\"2.0\",\"id\":{id}}}\n",
                "x".repeat(LINE_LIMIT + 10)
            );
            let _ = write.lock().await.write_all(line.as_bytes()).await;
            continue;
        }
        let slow = message["params"]["name"] == "slow";
        let (write, release) = (write.clone(), release.clone());
        let answer = async move {
            if slow {
                release.notified().await;
            }
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            let _ = write.lock().await.write_all(&bytes).await;
        };
        if slow {
            tokio::spawn(answer);
        } else {
            answer.await;
        }
    }
}

async fn rig_with(lookup: Lookup, before: &str) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = door.local_addr().unwrap().port();
    let bin = fake_cli(dir.path(), port, before);
    crate::browser_box::lifecycle_tests::fake_cleanup_db(&dir.path().join("data"));
    save(&dir.path().join("data"), &Settings { enabled: true, rootful_ok: true, daemon: crate::browser_box::runtime::fixture_daemon(), ..Settings::default() }).unwrap();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let asked = Arc::new(StdMutex::new(Vec::new()));
    let (kill, killed) = watch::channel(0u64);
    let release = Arc::new(Notify::new());
    let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let (seen, asked, release, closed) = (seen.clone(), asked.clone(), release.clone(), closed.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = door.accept().await {
                tokio::spawn(fake_box(stream, seen.clone(), asked.clone(), killed.clone(), release.clone(), closed.clone()));
            }
        });
    }
    let boxes = Arc::new(Boxes::with_folders(vec![bin]));
    let mode = Arc::new(StdMutex::new(Ok(Mode::Box)));
    let mode_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let (mode, reads) = (mode.clone(), mode_reads.clone());
        assert!(
            boxes
                .mode_of
                .set(Arc::new(move |_: &str| {
                    reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    mode.lock().unwrap().clone()
                }))
                .is_ok()
        );
        let (script, files) = (dir.path().join("chrome_tool.py"), dir.path().to_path_buf());
        fs::write(&script, FAKE_CHROME_TOOL).unwrap();
        assert!(
            boxes
                .chrome_spawn
                .set(Arc::new(move |_: &Path| {
                    tokio::process::Command::new("python3")
                        .arg("-S")
                        .arg(&script)
                        .arg(&files)
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .kill_on_drop(true)
                        .spawn()
                }))
                .is_ok()
        );
    }
    // The first run of a freshly written script can be slow on a busy Mac; find it up front.
    assert!(boxes.runtime().await.is_some());
    let socket = dir.path().join("browser.sock");
    serve_on(
        UnixListener::bind(&socket).unwrap(),
        lookup,
        boxes.clone(),
        dir.path().join("data"),
    );
    Rig {
        dir,
        boxes,
        socket,
        seen,
        asked,
        kill,
        release,
        closed,
        mode,
        mode_reads,
    }
}

/// The Chrome-mode tool in place of its container: reads the session's secret first, then speaks MCP like the
/// fake box (`tools/call` echoes `text`; `slow` never answers; `leak` answers with the CDP endpoint's URL in an
/// error, as Playwright's connectOverCDP logs can). Notes each start and each message in files.
const FAKE_CHROME_TOOL: &str = r#"
import json, os, sys
files = sys.argv[1]
def note(name, text):
    with open(os.path.join(files, name), "a") as f:
        f.write(text + "\n")
secret = sys.stdin.readline().strip()
note("chrome-spawns", "%d %s" % (os.getpid(), secret))
while True:
    line = sys.stdin.readline()
    if not line:
        break
    message = json.loads(line)
    method = message.get("method", "reply")
    note("chrome-seen", method)
    if "id" not in message:
        continue
    params = message.get("params") or {}
    if method == "initialize":
        result = {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake-chrome", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "browser_navigate"}, {"name": "browser_run_code_unsafe"}]}
    elif method == "tools/call" and params.get("name") == "slow":
        continue
    elif method == "tools/call" and params.get("name") == "leak":
        text = "browserType.connectOverCDP: WebSocket error: ws://127.0.0.1:9222/s/%s/devtools/browser/swarmhub 403" % secret
        result = {"content": [{"type": "text", "text": text}], "isError": True}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": (params.get("arguments") or {}).get("text", "")}]}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}) + "\n")
    sys.stdout.flush()
"#;

fn text_of(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
}

async fn rig(bot: &'static str) -> Rig {
    rig_with(Arc::new(move |_| Ok(bot.to_string())), "").await
}

/// Stdin that gives its bytes, then stays open a moment before its end, as an agent's would.
struct SlowEnd(std::io::Cursor<Vec<u8>>);
impl std::io::Read for SlowEnd {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = std::io::Read::read(&mut self.0, buf)?;
        if n == 0 {
            std::thread::sleep(Duration::from_secs(3));
        }
        Ok(n)
    }
}

#[test]
fn the_socket_sits_next_to_the_journal() {
    assert_eq!(socket_path(Path::new("/d/journal.sqlite")), PathBuf::from("/d/browser.sock"));
}

#[tokio::test]
async fn calls_reach_the_box_and_answers_come_back() {
    let r = rig("relay-reach").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "hello")).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["result"]["content"][0]["text"], "hello");
    r.wait_seen("notifications/initialized", 1).await;
    assert_eq!(r.seen(), vec!["initialize", "notifications/initialized", "tools/call"]);
    assert_eq!(r.boxes.state(&r.data(), "relay-reach"), "running");
}

#[tokio::test]
async fn a_call_while_a_person_has_control_is_answered_with_the_wait_text() {
    let r = rig("relay-pause").await;
    let mut c = r.open().await;
    c.start().await;
    crate::desktop::set_controlled_for_test("box:relay-pause", true);
    c.send(call(7, "browser_click", "x")).await;
    let reply = c.recv().await;
    crate::desktop::set_controlled_for_test("box:relay-pause", false);
    assert_eq!(
        reply,
        json!({"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"The person has taken over the browser. Wait, or ask them to hand it back."}],"isError":true}})
    );
    assert!(!r.seen().contains(&"tools/call".to_string()));
    // Once the person lets go, calls reach the box again.
    c.send(call(8, "browser_click", "after")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "after");
}

#[tokio::test]
async fn a_call_in_flight_when_a_person_takes_over_gets_the_wait_text() {
    let r = rig("relay-before").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(3, "slow", "finished")).await;
    r.wait_seen("tools/call", 1).await;
    let base = r.closed();
    // The box connection is let go at once (no CDP stays attached), so the call is answered now, not hung.
    let held = crate::desktop::acquire("box:relay-before".into()).unwrap();
    let reply = c.recv().await;
    r.wait_closed(base + 1).await;
    drop(held);
    assert_eq!(
        reply,
        json!({"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"The person has taken over the browser. Wait, or ask them to hand it back."}],"isError":true}})
    );
    // The box's late answer goes nowhere; the session goes on.
    r.release.notify_one();
    c.send(call(4, "browser_click", "after")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "after");
}

#[tokio::test]
async fn a_take_over_closes_the_box_connection_and_the_next_call_after_it_replays_initialize() {
    let r = rig("relay-detach").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "one")).await;
    assert_eq!(c.recv().await["id"], 2);
    let base = r.closed();
    let held = crate::desktop::acquire("box:relay-detach".into()).unwrap();
    // Nothing of the bot stays attached to the pages while the person has the screen.
    r.wait_closed(base + 1).await;
    // Not even a screenshot attaches to the pages: it gets the take-over answer, and the box never sees it.
    c.send(call(3, "browser_take_screenshot", "page")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "The person has taken over the browser. Wait, or ask them to hand it back.");
    drop(held);
    // Handed back: the next call connects again and replays the opening first.
    c.send(call(4, "browser_click", "two")).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 4, "the replayed initialize reply must not reach the client: {reply}");
    assert_eq!(reply["result"]["content"][0]["text"], "two");
    assert_eq!(
        r.seen(),
        vec![
            "initialize", "notifications/initialized", "tools/call",
            "initialize", "notifications/initialized", "tools/call",
        ]
    );
    assert_eq!(r.closed(), base + 1, "the connection after the take-over stays open");
    assert_eq!(r.runs("relay-detach"), 1, "the box itself keeps running");
}

#[tokio::test]
async fn after_the_box_stops_the_next_call_starts_it_and_replays_initialize() {
    let r = rig("relay-again").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "one")).await;
    assert_eq!(c.recv().await["id"], 2);
    // The idle sweep stops the box: its record goes and its connections close.
    r.boxes.stop(&r.data(), "relay-again", false).await.unwrap();
    r.kill.send_modify(|n| *n += 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    c.send(call(3, "browser_navigate", "two")).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 3, "the replayed initialize reply must not reach the client: {reply}");
    assert_eq!(reply["result"]["content"][0]["text"], "two");
    assert_eq!(
        r.seen(),
        vec!["initialize", "notifications/initialized", "tools/call", "initialize", "notifications/initialized", "tools/call"]
    );
    assert_eq!(r.runs("relay-again"), 2);
    assert_eq!(r.boxes.state(&r.data(), "relay-again"), "running");
}

#[tokio::test]
async fn a_helper_is_refused() {
    let r = rig_with(Arc::new(|_| Err(HELPERS.to_string())), "").await;
    let mut c = r.open().await;
    assert_eq!(c.line().await.as_deref(), Some("{\"refused\":\"Helpers have no browser yet.\"}"));
    assert_eq!(c.line().await, None);
}

#[tokio::test]
async fn an_unknown_launch_is_refused() {
    let r = rig_with(Arc::new(|_| Err(NOT_A_BOT.to_string())), "").await;
    let mut c = r.open().await;
    assert_eq!(c.line().await.as_deref(), Some("{\"refused\":\"This session does not belong to a SwarmHub bot.\"}"));
    assert_eq!(c.line().await, None);
}

#[tokio::test]
async fn a_box_that_cannot_start_answers_the_call_with_why() {
    let lookup: Lookup = Arc::new(|_| Ok("relay-broken".to_string()));
    let r = rig_with(lookup, "[ \"$1\" = image ] && exit 0\n[ \"$1\" = info ] && { printf 'fixture\\n[]\\n'; exit 0; }\necho 'Cannot connect to the Docker daemon' >&2\nexit 1").await;
    let mut c = r.open().await;
    assert_eq!(c.line().await.as_deref(), Some("{\"ok\":true}"));
    // Opening the session needs no box.
    c.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}})).await;
    let opened = c.recv().await;
    assert_eq!(opened["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(opened["result"]["capabilities"], json!({"tools":{}}));
    assert_eq!(opened["result"]["serverInfo"]["name"], "browser");
    c.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
    // Cold tools/list returns KNOWN_TOOLS (+ browser_take_back) immediately without starting the box.
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let listed = c.recv().await;
    let names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"browser_navigate"), "{names:?}");
    assert!(names.contains(&"browser_take_back"), "{names:?}");
    assert_eq!(r.runs("relay-broken"), 0);
    // The first tools/call starts the box and surfaces Docker errors when Docker is unavailable.
    c.send(call(3, "browser_navigate", "x")).await;
    let answer = c.recv().await;
    let why = answer["result"]["content"][0]["text"].as_str().unwrap().to_string();
    assert!(why.contains("Cannot connect to the Docker daemon"), "{answer}");
    assert_eq!(
        answer,
        json!({"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":why}],"isError":true}})
    );
}

#[tokio::test]
async fn lines_over_4_mib_close_the_session() {
    let r = rig("relay-big").await;
    // From the box: that call is answered, only the box connection goes.
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "big", "")).await;
    assert_eq!(c.recv().await, tool_error(&json!(2), TOO_LARGE));
    c.send(call(3, "browser_navigate", "still here")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "still here");
    assert_eq!(r.seen().iter().filter(|m| *m == "initialize").count(), 2);
    // From the client.
    let mut c = r.open().await;
    c.start().await;
    let mut huge = vec![b'x'; LINE_LIMIT + 10];
    huge.push(b'\n');
    let _ = c.write.write_all(&huge).await;
    assert_eq!(c.line().await, None);
}

#[tokio::test]
async fn the_client_swallows_ok_and_prints_only_relayed_lines() {
    let r = rig("relay-client").await;
    let socket = r.socket.clone();
    let input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n".to_vec();
    let output = tokio::task::spawn_blocking(move || {
        let mut output = Vec::new();
        run_client(&socket, "00112233445566778899aabbccddeeff", SlowEnd(std::io::Cursor::new(input)), &mut output).map(|()| output)
    })
    .await
    .unwrap()
    .unwrap();
    let text = String::from_utf8(output).unwrap();
    let reply: Value = serde_json::from_str(text.trim_end()).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(text.lines().count(), 1, "{text}");

    let r = rig_with(Arc::new(|_| Err(HELPERS.to_string())), "").await;
    let socket = r.socket.clone();
    let refused = tokio::task::spawn_blocking(move || {
        let mut output = Vec::new();
        let result = run_client(&socket, "00112233445566778899aabbccddeeff", std::io::empty(), &mut output);
        (result, output)
    })
    .await
    .unwrap();
    assert_eq!(refused.0, Err("Helpers have no browser yet.".to_string()));
    assert!(refused.1.is_empty());
}

#[tokio::test]
async fn a_call_in_flight_when_the_box_stops_is_answered() {
    let r = rig("relay-inflight").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(3, "slow", "never")).await;
    r.wait_seen("tools/call", 1).await;
    r.kill.send_modify(|n| *n += 1);
    assert_eq!(
        c.recv().await,
        json!({"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"The browser box stopped during this call; try again."}],"isError":true}})
    );
}

#[tokio::test]
async fn opening_a_session_starts_no_box_until_the_first_call() {
    let r = rig("relay-lazy").await;
    let tools = json!({"tools":[{"name":"browser_navigate"}]});
    r.boxes.openings.lock().unwrap().insert(("relay-lazy".to_string(), r.boxes.image.clone()), Opening { initialize: None, tools: Some(tools.clone()) });
    let mut c = r.open().await;
    c.start().await;
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let listed = c.recv().await;
    assert_eq!(listed["result"]["tools"][0], tools["tools"][0]);
    assert_eq!(listed["result"]["tools"][1]["name"], "browser_take_back");
    c.send(json!({"jsonrpc":"2.0","id":3,"method":"ping"})).await;
    assert_eq!(c.recv().await["id"], 3);
    assert_eq!(r.boxes.state(&r.data(), "relay-lazy"), "stopped");
    assert_eq!(r.runs("relay-lazy"), 0);
    c.send(call(4, "browser_navigate", "go")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "go");
    assert_eq!(r.boxes.state(&r.data(), "relay-lazy"), "running");
    assert_eq!(r.seen(), vec!["initialize", "notifications/initialized", "tools/call"]);
}

#[tokio::test]
async fn cold_tool_list_skips_box_and_live_tool_list_is_kept_for_later_sessions() {
    let r = rig("relay-keep").await;
    let mut c = r.open().await;
    c.start().await;
    // Cold tools/list returns KNOWN_TOOLS immediately without starting the box.
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let listed = c.recv().await;
    let names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"browser_navigate"), "{names:?}");
    assert!(names.contains(&"browser_take_back"), "{names:?}");
    assert_eq!(r.runs("relay-keep"), 0);
    // The first tools/call starts the box; a tools/list on the live box caches its result.
    c.send(call(3, "browser_navigate", "go")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "go");
    assert_eq!(r.runs("relay-keep"), 1);
    c.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/list"})).await;
    assert_eq!(c.recv().await["result"]["tools"][0]["name"], "fake_tool");
    let mut later = r.open().await;
    later.start().await;
    later.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    assert_eq!(later.recv().await["result"]["tools"][0]["name"], "fake_tool");
    // The later session got the box's own opening and sent nothing to the box.
    later.send(json!({"jsonrpc":"2.0","id":5,"method":"initialize","params":{"protocolVersion":"2024-11-05"}})).await;
    let opened = later.recv().await;
    assert_eq!(opened["result"]["serverInfo"]["name"], "fake");
    assert_eq!(opened["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(r.seen().iter().filter(|m| *m == "tools/list").count(), 1);
}

#[tokio::test]
async fn cold_mcp_discovery_requests_return_empty_without_starting_box_or_chrome() {
    let r = rig("relay-cold-discovery").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let tools = c.recv().await;
    assert_eq!(tools["id"], 2);
    assert!(tools["result"]["tools"].as_array().is_some_and(|a| !a.is_empty()));

    c.send(json!({"jsonrpc":"2.0","id":3,"method":"resources/list"})).await;
    assert_eq!(c.recv().await, json!({"jsonrpc":"2.0","id":3,"result":{"resources":[]}}));

    c.send(json!({"jsonrpc":"2.0","id":4,"method":"resources/templates/list"})).await;
    assert_eq!(c.recv().await, json!({"jsonrpc":"2.0","id":4,"result":{"resourceTemplates":[]}}));

    c.send(json!({"jsonrpc":"2.0","id":5,"method":"prompts/list"})).await;
    assert_eq!(c.recv().await, json!({"jsonrpc":"2.0","id":5,"result":{"prompts":[]}}));

    c.send(json!({"jsonrpc":"2.0","id":6,"method":"logging/setLevel","params":{"level":"info"}})).await;
    assert_eq!(c.recv().await, json!({"jsonrpc":"2.0","id":6,"error":{"code":-32601,"message":"Method not found"}}));

    c.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":6}})).await;
    c.send(json!({"jsonrpc":"2.0","id":7,"method":"ping"})).await;
    assert_eq!(c.recv().await, json!({"jsonrpc":"2.0","id":7,"result":{}}));

    assert_eq!(r.runs("relay-cold-discovery"), 0);
    assert_eq!(r.chrome_spawns(), 0);
    assert_eq!(r.boxes.state(&r.data(), "relay-cold-discovery"), "stopped");

    // Subsequent tools/call still boots the box and connects normally.
    c.send(call(8, "browser_navigate", "go")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "go");
    assert_eq!(r.runs("relay-cold-discovery"), 1);
    assert_eq!(r.chrome_spawns(), 0);
    assert_eq!(r.boxes.state(&r.data(), "relay-cold-discovery"), "running");
    assert_eq!(r.seen(), vec!["initialize", "notifications/initialized", "tools/call"]);
}

#[tokio::test]
async fn garbage_and_batches_are_refused_and_never_forwarded() {
    let r = rig("relay-garbage").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "first")).await;
    assert_eq!(c.recv().await["id"], 2);
    c.send_raw("not json").await;
    assert_eq!(c.recv().await, json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}));
    c.send_raw(&format!("[{}]", call(3, "browser_navigate", "batched"))).await;
    assert_eq!(c.recv().await, json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Batches are not supported"}}));
    c.send_raw("5").await;
    assert_eq!(c.recv().await["error"]["code"], -32600);
    // A duplicate key is checked and forwarded as the one value the relay saw.
    c.send_raw(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"x","arguments":{"text":"a","text":"b"}}}"#).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "b");
    assert_eq!(r.seen().iter().filter(|m| *m == "tools/call").count(), 2);
}

#[tokio::test]
async fn an_id_less_call_while_a_person_has_control_is_dropped() {
    let r = rig("relay-noid").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "first")).await;
    assert_eq!(c.recv().await["id"], 2);
    crate::desktop::set_controlled_for_test("box:relay-noid", true);
    c.send(json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"browser_click","arguments":{}}})).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    crate::desktop::set_controlled_for_test("box:relay-noid", false);
    c.send(call(4, "browser_navigate", "after")).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 4);
    assert_eq!(r.seen().iter().filter(|m| *m == "tools/call").count(), 2);
}

#[test]
fn the_version_comes_from_the_image_tag() {
    assert_eq!(image_version("local/swarmhub-browser:dev"), "dev");
    assert_eq!(image_version("ghcr.io/x/swarmhub-browser@sha256:abc"), "1");
    assert_eq!(image_version("localhost:5000/browser"), "1");
}

#[test]
fn the_id_of_a_long_line_is_found_at_its_end_first() {
    let head = br#"{"jsonrpc":"2.0","id":17,"result":{"content":[{"te"#;
    assert_eq!(id_of_long_line(head, b"xxxx\"}]}}"), Some(json!(17)));
    let head = br#"{"result":{"content":[{"type":"text","id":5,"text":"xx"#;
    assert_eq!(id_of_long_line(head, br#"xx","id":3}]},"jsonrpc":"2.0","id":6}"#), Some(json!(6)));
    assert_eq!(id_of_long_line(br#"{"result":{"conte"#, b"xxx"), None);
}

#[tokio::test]
async fn one_bots_kept_opening_never_reaches_another_bot() {
    let lookup: Lookup = Arc::new(|key| Ok(if key.starts_with('a') { "relay-bot-a" } else { "relay-bot-b" }.to_string()));
    let r = rig_with(lookup, "").await;
    let mut a = r.open_as(&"a".repeat(32)).await;
    a.start().await;
    a.send(call(1, "browser_navigate", "a")).await;
    assert_eq!(a.recv().await["result"]["content"][0]["text"], "a");
    a.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    assert_eq!(a.recv().await["result"]["tools"][0]["name"], "fake_tool");
    assert_eq!(r.runs("relay-bot-a"), 1);
    // Bot B opens with the plain local answer, cold tools/list does not start its box, and its first call starts its own box.
    let mut b = r.open_as(&"b".repeat(32)).await;
    b.start().await;
    b.send(json!({"jsonrpc":"2.0","id":5,"method":"initialize","params":{}})).await;
    assert_eq!(b.recv().await["result"]["serverInfo"]["name"], "browser");
    assert_eq!(r.runs("relay-bot-b"), 0);
    b.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let b_listed = b.recv().await;
    assert!(b_listed["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "browser_navigate"));
    assert_eq!(r.runs("relay-bot-b"), 0);
    b.send(call(3, "browser_navigate", "b")).await;
    assert_eq!(b.recv().await["result"]["content"][0]["text"], "b");
    b.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/list"})).await;
    assert_eq!(b.recv().await["result"]["tools"][0]["name"], "fake_tool");
    assert_eq!(r.runs("relay-bot-b"), 1);
    assert_eq!(r.seen().iter().filter(|m| *m == "tools/list").count(), 2);
}

#[tokio::test]
async fn a_too_large_answer_with_its_id_last_is_matched_to_its_call() {
    let r = rig("relay-idlast").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(5, "slow", "never")).await;
    r.wait_seen("tools/call", 1).await;
    c.send(call(6, "big_last", "")).await;
    let (first, second) = (c.recv().await, c.recv().await);
    let mut answers = [first, second];
    answers.sort_by_key(|a| a["id"].as_u64());
    assert_eq!(answers[0], tool_error(&json!(5), STOPPED));
    assert_eq!(answers[1], tool_error(&json!(6), TOO_LARGE));
}

#[tokio::test]
async fn the_replayed_initialize_asks_for_the_version_the_client_was_told() {
    let r = rig("relay-version").await;
    let mut c = r.open().await;
    assert_eq!(c.line().await.as_deref(), Some("{\"ok\":true}"));
    c.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}})).await;
    assert_eq!(c.recv().await["result"]["protocolVersion"], "2025-03-26");
    c.send(call(2, "browser_navigate", "x")).await;
    assert_eq!(c.recv().await["id"], 2);
    let asked = r.asked.lock().unwrap().clone();
    assert_eq!(asked, vec!["2025-03-26".to_string()]);
}

#[tokio::test]
async fn an_initialize_whose_params_are_not_an_object_is_replayed_without_a_panic() {
    let r = rig("relay-params").await;
    for (n, params) in [json!([1, 2]), json!(5), Value::Null].into_iter().enumerate() {
        let mut c = r.open().await;
        assert_eq!(c.line().await.as_deref(), Some("{\"ok\":true}"));
        let mut initialize = json!({"jsonrpc":"2.0","id":1,"method":"initialize"});
        if !params.is_null() {
            initialize["params"] = params.clone();
        }
        c.send(initialize).await;
        assert_eq!(c.recv().await["result"]["protocolVersion"], "2025-03-26", "{params}");
        // Each session opens its own box connection, which replays the initialize.
        c.send(call(2, "browser_navigate", "x")).await;
        assert_eq!(c.recv().await["result"]["content"][0]["text"], "x", "{params}");
        assert_eq!(r.asked.lock().unwrap().len(), n + 1);
        assert_eq!(r.asked.lock().unwrap()[n], "2025-03-26");
    }
}

#[tokio::test]
async fn a_call_after_the_bot_was_removed_starts_nothing() {
    let r = rig("relay-removed").await;
    let gone = Arc::new(StdMutex::new(false));
    let seen = gone.clone();
    r.boxes.set_present(Arc::new(move |_: &str| if *seen.lock().unwrap() { Err(crate::browser_box::REMOVED.to_string()) } else { Ok(()) }));
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "one")).await;
    assert_eq!(c.recv().await["id"], 2);
    // `/api/bots/{id}/remove`: the removal commits, then the box and its volume go.
    *gone.lock().unwrap() = true;
    r.boxes.stop(&r.data(), "relay-removed", true).await.unwrap();
    r.kill.send_modify(|n| *n += 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    c.send(call(3, "browser_navigate", "two")).await;
    assert_eq!(c.recv().await, tool_error(&json!(3), "This bot was removed."));
    assert_eq!(r.runs("relay-removed"), 1);
    let log = fs::read_to_string(r.dir.path().join("log")).unwrap();
    assert_eq!(log.lines().filter(|l| l.starts_with("volume create")).count(), 2, "{log}");
}

/// One side of a hand-made bridge connection for the client tests.
struct FakeBridge {
    read: std::io::BufReader<std::os::unix::net::UnixStream>,
    write: std::os::unix::net::UnixStream,
}

impl FakeBridge {
    fn accept(listener: &std::os::unix::net::UnixListener) -> FakeBridge {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut bridge = FakeBridge { read: std::io::BufReader::new(stream.try_clone().unwrap()), write: stream };
        assert_eq!(bridge.recv()["launch"], "00112233445566778899aabbccddeeff");
        bridge.send(json!({"ok":true}));
        bridge
    }
    fn recv(&mut self) -> Value {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut self.read, &mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON: {line:?}"))
    }
    /// Whether the client closed its side.
    fn recv_end(&mut self) -> bool {
        let mut line = String::new();
        matches!(std::io::BufRead::read_line(&mut self.read, &mut line), Ok(0))
    }
    fn send(&mut self, message: Value) {
        std::io::Write::write_all(&mut self.write, &[serde_json::to_vec(&message).unwrap(), b"\n".to_vec()].concat()).unwrap();
    }
}

/// The agent's stdin as a channel: it ends when the sender is dropped. A socket pair would end only
/// when every copy of its write end is closed, and a program another test starts at that moment can
/// briefly inherit one (macOS sets close-on-exec after creating the pair), which kept the client's
/// input open for a long time and made `the_client_survives_a_bridge_restart` flaky.
struct ChannelInput(std::sync::mpsc::Receiver<Vec<u8>>, std::io::Cursor<Vec<u8>>);

impl std::io::Read for ChannelInput {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = std::io::Read::read(&mut self.1, out)?;
            if n > 0 {
                return Ok(n);
            }
            match self.0.recv() {
                Ok(bytes) => self.1 = std::io::Cursor::new(bytes),
                Err(_) => return Ok(0),
            }
        }
    }
}

#[test]
fn the_client_survives_a_bridge_restart() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let first = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (agent_in, input) = std::sync::mpsc::channel::<Vec<u8>>();
    let client_in = ChannelInput(input, std::io::Cursor::new(Vec::new()));
    let (client_out, agent_out) = std::os::unix::net::UnixStream::pair().unwrap();
    agent_out.set_read_timeout(Some(WAIT)).unwrap();
    let mut agent_out = std::io::BufReader::new(agent_out);
    let to_client = move |message: Value| {
        agent_in.send([serde_json::to_vec(&message).unwrap(), b"\n".to_vec()].concat()).unwrap();
    };
    let mut from_client = || {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut agent_out, &mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap_or_else(|_| panic!("not JSON: {line:?}"))
    };
    let path = socket.clone();
    let client = std::thread::spawn(move || run_client(&path, "00112233445566778899aabbccddeeff", client_in, client_out));

    let mut bridge = FakeBridge::accept(&first);
    to_client(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}));
    assert_eq!(bridge.recv()["method"], "initialize");
    bridge.send(json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}));
    assert_eq!(from_client()["id"], 1);
    to_client(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    assert_eq!(bridge.recv()["method"], "notifications/initialized");
    to_client(call(2, "browser_navigate", "lost"));
    assert_eq!(bridge.recv()["id"], 2);

    // The bridge restarts mid-call: its socket closes and goes away for a moment.
    drop(bridge);
    drop(first);
    fs::remove_file(&socket).unwrap();
    assert_eq!(from_client(), tool_error(&json!(2), "The bridge restarted during this call; try again."));
    // Sent while no bridge is there: it waits for the next one.
    to_client(call(3, "browser_navigate", "again"));
    std::thread::sleep(Duration::from_millis(300));
    let second = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let mut bridge = FakeBridge::accept(&second);
    let replayed = bridge.recv();
    assert_eq!(replayed["method"], "initialize");
    assert_eq!(replayed["params"]["protocolVersion"], "2025-06-18");
    assert_ne!(replayed["id"], 1);
    bridge.send(json!({"jsonrpc":"2.0","id":replayed["id"],"result":{"protocolVersion":"2025-06-18"}}));
    assert_eq!(bridge.recv()["method"], "notifications/initialized");
    let next = bridge.recv();
    assert_eq!((next["id"].clone(), next["params"]["arguments"]["text"].clone()), (json!(3), json!("again")));
    bridge.send(json!({"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"again"}]}}));
    // The replayed initialize's answer never reaches the agent: the next line is the call's.
    assert_eq!(from_client()["id"], 3);
    to_client(call(4, "browser_navigate", "more"));
    assert_eq!(bridge.recv()["id"], 4);
    bridge.send(json!({"jsonrpc":"2.0","id":4,"result":{}}));
    assert_eq!(from_client()["id"], 4);

    // The agent closes: the session ends normally.
    drop(to_client);
    assert!(bridge.recv_end());
    drop(bridge);
    assert_eq!(client.join().unwrap(), Ok(()));
}

#[test]
fn the_client_gives_up_when_the_restarted_bridge_refuses_it() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let first = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (_agent_in, client_in) = std::os::unix::net::UnixStream::pair().unwrap();
    let path = socket.clone();
    let client = std::thread::spawn(move || run_client(&path, "00112233445566778899aabbccddeeff", client_in, std::io::sink()));
    drop(FakeBridge::accept(&first));
    drop(first);
    fs::remove_file(&socket).unwrap();
    let second = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (stream, _) = second.accept().unwrap();
    let mut hello = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(stream.try_clone().unwrap()), &mut hello).unwrap();
    std::io::Write::write_all(&mut &stream, b"{\"refused\":\"This session does not belong to a SwarmHub bot.\"}\n").unwrap();
    assert_eq!(client.join().unwrap(), Err("This session does not belong to a SwarmHub bot.".to_string()));
}

#[tokio::test]
async fn with_the_switch_off_the_tools_show_and_every_call_says_how_to_turn_it_on() {
    let r = rig("relay-off").await;
    let mut set = crate::browser_box::settings(&r.data());
    set.enabled = false;
    save(&r.data(), &set).unwrap();
    let mut c = r.open().await;
    c.start().await;
    // The agent sees its browser before any box ever answered: the image's own tool list.
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let listed = c.recv().await;
    let names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    for tool in ["browser_navigate", "browser_click", "browser_type", "browser_take_screenshot", "browser_snapshot", "browser_resize", "browser_mouse_wheel", "browser_mouse_move_xy", "browser_press_key", "browser_take_back"] {
        assert!(names.contains(&tool), "{tool}: {names:?}");
    }
    c.send(call(3, "browser_navigate", "x")).await;
    assert_eq!(
        c.recv().await,
        json!({"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":
            "Browser Box is off on this server. Turn it on in the SwarmHub app: Settings → Servers → Browser Box."}],"isError":true}})
    );
    assert_eq!(r.runs("relay-off"), 0, "no box starts while it is off");
    // Turned on meanwhile: the same session's next call reaches the box, which starts by itself.
    set.enabled = true;
    save(&r.data(), &set).unwrap();
    c.send(call(4, "browser_navigate", "now")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "now");
}

#[tokio::test]
async fn a_bot_that_lost_the_browser_is_refused_at_its_next_call() {
    let r = rig("relay-moved").await;
    let has = Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let has = has.clone();
        r.boxes.set_present(Arc::new(move |_| {
            if has.load(std::sync::atomic::Ordering::SeqCst) { Ok(()) } else { Err("Shop holds the Browser Box; hand browser work to Shop.".into()) }
        }));
    }
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "mine")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "mine");
    has.store(false, std::sync::atomic::Ordering::SeqCst);
    c.send(call(3, "browser_navigate", "still mine?")).await;
    let reply = c.recv().await;
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(reply["result"]["content"][0]["text"], "Shop holds the Browser Box; hand browser work to Shop.");
    assert_eq!(r.seen().iter().filter(|m| *m == "tools/call").count(), 1, "the refused call never reached the box");
    // Its box goes at the next sweep, the profile stays.
    r.boxes.sweep(&r.data()).await;
    assert_eq!(r.boxes.state(&r.data(), "relay-moved"), "stopped");
}

#[tokio::test]
async fn during_a_take_over_nothing_works_until_the_person_writes() {
    let r = rig("relay-takeover").await;
    let wrote = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let wrote = wrote.clone();
        r.boxes.set_asked(Arc::new(move |_, _| ("Jarvis".into(), wrote.load(std::sync::atomic::Ordering::SeqCst))));
    }
    let key = crate::desktop::Screen::Box { bot: "relay-takeover".into() }.key();
    let mut c = r.open().await;
    c.start().await;
    // The tool list carries the take-back tool.
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let tools = c.recv().await;
    assert!(tools["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "browser_take_back"), "{tools}");
    let held = crate::desktop::acquire(key.clone()).unwrap();
    // Acting, any looking (a snapshot would show what the person types; even a screenshot attaches DevTools
    // to the pages, which a captcha checks for) and taking the browser back, with no word from the person
    // since: refused, and the box never sees it.
    for (id, tool) in [(3, "browser_take_screenshot"), (4, "browser_click"), (40, "browser_snapshot"), (41, "browser_network_requests"),
        (42, "browser_console_messages"), (43, "browser_take_back")]
    {
        c.send(call(id, tool, "x")).await;
        let refused = c.recv().await;
        assert_eq!(refused["result"]["isError"], true, "{tool}");
        assert_eq!(refused["result"]["content"][0]["text"], "The person has taken over the browser. Wait, or ask them to hand it back.");
    }
    assert!(crate::desktop::controlled(&key));
    // The person asked the bot to do something: its next action ends the take-over and goes on.
    wrote.store(true, std::sync::atomic::Ordering::SeqCst);
    c.send(call(5, "browser_click", "clicked")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "clicked");
    assert!(!crate::desktop::controlled(&key));
    assert_eq!(crate::desktop::note(&key).as_deref(), Some("Jarvis took the browser back."));
    tokio::time::timeout(WAIT, held.released()).await.unwrap();
    drop(held);
    // The person takes over again at once; the bot can also hand it back to itself deliberately.
    let again = crate::desktop::acquire(key.clone()).unwrap();
    c.send(json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"browser_take_back","arguments":{}}})).await;
    let took = c.recv().await;
    assert_eq!(took["result"]["content"][0]["text"], "You have the browser again; the person's take-over ended and they were told.");
    assert!(!crate::desktop::controlled(&key));
    drop(again);
    c.send(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"browser_take_back","arguments":{}}})).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "Nobody has taken over the browser; it is yours.");
    assert_eq!(r.seen().iter().filter(|m| *m == "tools/call").count(), 1, "take-back never reaches the box");
}

#[tokio::test]
async fn an_imported_password_is_masked_in_what_the_box_answers() {
    let r = rig("relay-secret").await;
    crate::browser_box::secrets::remember(&r.data(), "relay-secret", ["Hunter2Secret"]).unwrap();
    let mut c = r.open().await;
    c.start().await;
    // The fake box echoes the text, as a snapshot shows a filled-in password field.
    c.send(call(2, "browser_snapshot", "- textbox [ref=e4]: Hunter2Secret")).await;
    let line = c.line().await.unwrap();
    assert!(!line.contains("Hunter2Secret"), "{line}");
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["result"]["content"][0]["text"], "- textbox [ref=e4]: ••••");
    // Another bot's passwords are not its business: nothing to mask.
    c.send(call(3, "browser_snapshot", "plain")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "plain");
}

#[tokio::test]
async fn the_raw_code_tool_is_never_offered_nor_run() {
    let r = rig("relay-rawcode").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let mut list = c.recv().await;
    // The fake box lists one tool; the cached real list has the raw-code one.
    assert!(!list.to_string().contains("browser_run_code_unsafe"));
    list = with_take_back(serde_json::from_str(KNOWN_TOOLS).unwrap());
    assert!(KNOWN_TOOLS.contains("browser_run_code_unsafe") && !list.to_string().contains("browser_run_code_unsafe"));
    c.send(call(3, "browser_run_code_unsafe", "x")).await;
    assert_eq!(
        c.recv().await,
        json!({"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"This browser tool is not offered here."}],"isError":true}})
    );
    assert!(!r.seen().contains(&"tools/call".to_string()));
}

#[tokio::test]
async fn an_answer_that_cannot_be_checked_for_passwords_is_hidden() {
    let r = rig("relay-unreadable").await;
    crate::browser_box::secrets::remember(&r.data(), "relay-unreadable", ["Hunter2Secret"]).unwrap();
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_snapshot", "warm up")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "warm up");
    // An answer that is not UTF-8 JSON, as a broken box could send.
    c.send(call(3, "bad_utf8", "Hunter2Secret")).await;
    let reply = c.line().await.unwrap();
    assert!(!reply.contains("Hunter2Secret"), "{reply}");
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["id"], 3);
    assert_eq!(reply["result"]["content"][0]["text"], "[answer hidden: could not check it for passwords]");
}

// MARK: Chrome mode

#[tokio::test]
async fn chrome_offline_never_falls_back() {
    let r = rig("chrome-offline").await;
    r.set_mode(Mode::Chrome);
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "x")).await;
    let reply = c.recv().await;
    assert_eq!(reply, tool_error(&json!(2), chrome::NOT_CONNECTED));
    assert_eq!(
        r.runs("chrome-offline"),
        0,
        "the box never starts in Chrome mode"
    );
    assert_eq!(r.chrome_spawns(), 0);
}

/// A mode that cannot be read is no reason to use the box: the call is refused, nothing starts, and a Chrome
/// session is not swapped for the box.
#[tokio::test]
async fn an_unreadable_mode_refuses_the_call() {
    let r = rig("mode-unreadable").await;
    r.mode_unreadable();
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "x")).await;
    assert_eq!(
        c.recv().await,
        tool_error(&json!(2), chrome::MODE_UNREADABLE)
    );
    assert_eq!(
        r.runs("mode-unreadable"),
        0,
        "the box never starts on a read error"
    );
    assert_eq!(r.chrome_spawns(), 0);

    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    c.send(call(3, "browser_navigate", "chrome")).await;
    assert_eq!(text_of(&c.recv().await), "chrome");
    r.mode_unreadable();
    c.send(call(4, "browser_navigate", "x")).await;
    assert_eq!(
        c.recv().await,
        tool_error(&json!(4), chrome::MODE_UNREADABLE)
    );
    assert_eq!(
        r.runs("mode-unreadable"),
        0,
        "the Chrome session is not dropped for the box"
    );
    r.set_mode(Mode::Chrome);
    c.send(call(5, "browser_navigate", "still chrome")).await;
    assert_eq!(text_of(&c.recv().await), "still chrome");
    assert_eq!(r.chrome_spawns(), 1, "the same Chrome session goes on");
}

/// The mode is read once per tool call (the gate and the connection use that one reading), and never for the
/// session's other lines.
#[tokio::test]
async fn the_mode_is_read_once_per_call() {
    let r = rig("mode-reads").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(json!({"jsonrpc":"2.0","id":7,"method":"ping"}))
        .await;
    assert_eq!(c.recv().await["id"], 7);
    assert_eq!(
        r.mode_reads(),
        0,
        "initialize, notifications and ping do not read the mode"
    );
    c.send(call(2, "browser_navigate", "one")).await;
    assert_eq!(text_of(&c.recv().await), "one");
    assert_eq!(
        r.mode_reads(),
        1,
        "a call that connects reads the mode once"
    );
    c.send(call(3, "browser_navigate", "two")).await;
    assert_eq!(text_of(&c.recv().await), "two");
    assert_eq!(r.mode_reads(), 2);
}

#[tokio::test]
async fn chrome_mode_uses_the_chrome_tool() {
    let r = rig("chrome-uses").await;
    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "in chrome")).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 2);
    assert_eq!(text_of(&reply), "in chrome");
    assert_eq!(r.chrome_spawns(), 1);
    assert_eq!(
        r.chrome_seen(),
        vec!["initialize", "notifications/initialized", "tools/call"]
    );
    assert_eq!(r.runs("chrome-uses"), 0);
    assert!(r.seen().is_empty(), "{:?}", r.seen());
    // The tool's session holds the endpoint.
    assert!(chrome::endpoint::admits(
        &r.boxes.chrome,
        &r.chrome_last().1
    ));
}

#[tokio::test]
async fn mode_switch_restarts_the_session() {
    let r = rig("chrome-switch").await;
    let _chrome = r.chrome_connects();
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "slow", "never")).await;
    r.wait_seen("tools/call", 1).await;
    r.set_mode(Mode::Chrome);
    c.send(call(3, "browser_navigate", "now chrome")).await;
    assert_eq!(c.recv().await, tool_error(&json!(2), STOPPED));
    let reply = c.recv().await;
    assert_eq!(
        reply["id"], 3,
        "the replayed initialize's answer must not reach the client: {reply}"
    );
    assert_eq!(text_of(&reply), "now chrome");
    assert_eq!(r.seen().iter().filter(|m| *m == "initialize").count(), 1);
    assert_eq!(
        r.chrome_seen()
            .iter()
            .filter(|m| *m == "initialize")
            .count(),
        1
    );
    assert_eq!(r.chrome_spawns(), 1);
}

#[tokio::test]
async fn switching_back_to_the_box_ends_the_chrome_session() {
    let r = rig("chrome-back").await;
    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "chrome")).await;
    assert_eq!(text_of(&c.recv().await), "chrome");
    let (_, secret) = r.chrome_last();
    assert!(chrome::endpoint::admits(&r.boxes.chrome, &secret));
    r.set_mode(Mode::Box);
    c.send(call(3, "browser_navigate", "box")).await;
    assert_eq!(text_of(&c.recv().await), "box");
    assert!(
        !chrome::endpoint::admits(&r.boxes.chrome, &secret),
        "the old Chrome session is refused after the switch"
    );
    assert_eq!(r.runs("chrome-back"), 1);
}

#[tokio::test]
async fn a_revoked_chrome_session_is_started_again() {
    let r = rig("chrome-revoked").await;
    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "one")).await;
    assert_eq!(text_of(&c.recv().await), "one");
    // A switch away and back with no call between, or an unpair: the endpoint ended the session.
    chrome::endpoint::revoke_all(&r.boxes.chrome);
    c.send(call(3, "browser_navigate", "two")).await;
    assert_eq!(text_of(&c.recv().await), "two");
    assert_eq!(r.chrome_spawns(), 2);
    assert!(chrome::endpoint::admits(
        &r.boxes.chrome,
        &r.chrome_last().1
    ));
}

#[tokio::test]
async fn upload_is_refused_in_chrome_mode() {
    let r = rig("chrome-upload").await;
    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_file_upload", "/tmp/x")).await;
    assert_eq!(c.recv().await, tool_error(&json!(2), chrome::NO_UPLOAD));
    assert_eq!(r.chrome_spawns(), 0);
    r.set_mode(Mode::Box);
    c.send(call(3, "browser_file_upload", "uploaded")).await;
    assert_eq!(text_of(&c.recv().await), "uploaded");
}

#[tokio::test]
async fn paused_chrome_refuses_even_screenshots() {
    let r = rig("chrome-paused").await;
    r.set_mode(Mode::Chrome);
    let (generation, _chrome) = r.chrome_connects();
    r.chrome_pauses(generation, true);
    let mut c = r.open().await;
    c.start().await;
    for (id, tool) in [
        (2, "browser_take_screenshot"),
        (3, "browser_click"),
        (4, "browser_snapshot"),
    ] {
        c.send(call(id, tool, "x")).await;
        assert_eq!(
            c.recv().await,
            tool_error(&json!(id), chrome::CHROME_PAUSED),
            "{tool}"
        );
    }
    assert_eq!(r.chrome_spawns(), 0);
    r.chrome_pauses(generation, false);
    c.send(call(5, "browser_take_screenshot", "page")).await;
    assert_eq!(text_of(&c.recv().await), "page");
}

#[tokio::test]
async fn take_back_asks_konrad_to_unpause() {
    let r = rig("chrome-takeback").await;
    r.boxes.set_asked(Arc::new(|_, _| ("Ana".into(), false)));
    r.set_mode(Mode::Chrome);
    let (generation, _chrome) = r.chrome_connects();
    let mut c = r.open().await;
    c.start().await;
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"browser_take_back","arguments":{}}})).await;
    assert_eq!(text_of(&c.recv().await), NOT_TAKEN);
    assert_eq!(r.boxes.chrome.unpause_asked(), None);
    r.chrome_pauses(generation, true);
    c.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser_take_back","arguments":{}}})).await;
    let reply = c.recv().await;
    assert_eq!(text_of(&reply), chrome::UNPAUSE_ASKED);
    assert!(reply["result"].get("isError").is_none(), "{reply}");
    assert_eq!(
        r.boxes.chrome.unpause_asked().as_deref(),
        Some("Ana asks you to switch Pause off in Chrome.")
    );
    assert_eq!(r.chrome_spawns(), 0);
}

#[tokio::test]
async fn chrome_drop_mid_call_then_next_call_works() {
    let r = rig("chrome-drop").await;
    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "slow", "never")).await;
    r.wait_chrome_seen("tools/call", 1).await;
    let (pid, _) = r.chrome_last();
    assert!(
        std::process::Command::new("kill")
            .args(["-9", &pid])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(c.recv().await, tool_error(&json!(2), chrome::DISCONNECTED));
    c.send(call(3, "browser_navigate", "again")).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 3);
    assert_eq!(text_of(&reply), "again");
    assert_eq!(r.chrome_spawns(), 2);
    assert_eq!(r.runs("chrome-drop"), 0);
}

/// Real time runs while the Chrome tool (a process) starts and answers; only the idle wait is skipped.
#[tokio::test]
async fn chrome_upstream_is_dropped_after_idle() {
    let r = rig("chrome-idle").await;
    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "one")).await;
    assert_eq!(text_of(&c.recv().await), "one");
    let (_, secret) = r.chrome_last();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(15 * 60 + 1)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    tokio::time::resume();
    // Dropped while the agent idles, not only at its next call: Chrome's debugging bar goes away.
    let deadline = tokio::time::Instant::now() + WAIT;
    while chrome::endpoint::admits(&r.boxes.chrome, &secret) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the idle Chrome tool was never let go"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    c.send(call(3, "browser_navigate", "two")).await;
    assert_eq!(text_of(&c.recv().await), "two");
    assert_eq!(r.chrome_spawns(), 2);
}

#[tokio::test]
async fn tools_list_is_the_same_in_both_modes() {
    for mode in [Mode::Chrome, Mode::Box] {
        let r = rig("chrome-tools").await;
        r.set_mode(mode);
        let _chrome = r.chrome_connects();
        let mut c = r.open().await;
        c.start().await;
        c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .await;
        let listed = c.recv().await;
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(
            !names.contains(&"browser_run_code_unsafe"),
            "{mode:?}: {names:?}"
        );
        assert!(names.contains(&"browser_take_back"), "{mode:?}: {names:?}");
        assert_eq!(r.chrome_spawns(), 0, "{mode:?}");
        assert_eq!(r.runs("chrome-tools"), 0, "{mode:?}");
    }
}

#[tokio::test]
async fn the_session_secret_is_masked_in_what_the_chrome_tool_says() {
    let r = rig("chrome-mask").await;
    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "leak", "")).await;
    let line = c.line().await.unwrap();
    let (_, secret) = r.chrome_last();
    assert_eq!(secret.len(), 64);
    assert!(!line.contains(&secret), "{line}");
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        text_of(&reply),
        "browserType.connectOverCDP: WebSocket error: ws://127.0.0.1:9222/s/…/devtools/browser/swarmhub 403"
    );
}

#[test]
fn only_a_session_path_is_masked() {
    let secret = "0123456789abcdef".repeat(4);
    assert_eq!(
        mask_session(format!("a /s/{secret}/x /s/{secret}").as_bytes()),
        "a /s/…/x /s/…".as_bytes()
    );
    // Not 64 lowercase hex: left alone.
    let upper = secret.to_uppercase();
    for line in [
        format!("/s/{upper}"),
        format!("/s/{}", &secret[..63]),
        "/s/".to_string(),
    ] {
        assert_eq!(mask_session(line.as_bytes()), line.as_bytes());
    }
}

fn upload_call(id: u64, paths: &[&str]) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": "browser_file_upload",
            "arguments": { "paths": paths }
        }
    })
}

fn set_test_workspace(r: &Rig, bot: &str) -> PathBuf {
    let ws_root = r.dir.path().join("workspaces");
    let bot_ws = ws_root.join(bot);
    fs::create_dir_all(&bot_ws).unwrap();
    assert!(
        r.boxes
            .workspace_of
            .set(Arc::new(move |id: &str| Some(ws_root.join(id))))
            .is_ok()
    );
    bot_ws
}

#[tokio::test]
async fn upload_files_volume_path_passes_through_without_staging() {
    let r = rig("relay-upload-vol").await;
    let _bot_ws = set_test_workspace(&r, "relay-upload-vol");
    let mut c = r.open().await;
    c.start().await;
    c.send(upload_call(2, &["/files/report.pdf"])).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 2);
    assert!(reply["result"].get("isError").is_none(), "{reply}");
    assert_eq!(text_of(&reply), r#"["/files/report.pdf"]"#);
    let log = fs::read_to_string(r.dir.path().join("log")).unwrap_or_default();
    assert!(
        !log.lines().any(|l| l.contains(" -- put ")),
        "expected no files_op put when path is already in /files/: {log}"
    );
}

#[tokio::test]
async fn upload_stages_workspace_files_for_absolute_and_relative_paths() {
    let r = rig("relay-upload-ws").await;
    let bot_ws = set_test_workspace(&r, "relay-upload-ws");
    let abs_file = bot_ws.join("ceidg.pdf");
    fs::write(&abs_file, b"%PDF-1.7-abs").unwrap();
    let sub_dir = bot_ws.join("docs");
    fs::create_dir_all(&sub_dir).unwrap();
    fs::write(sub_dir.join("invoice.txt"), b"invoice-body").unwrap();

    let mut c = r.open().await;
    c.start().await;
    let abs_str = abs_file.to_str().unwrap();
    c.send(upload_call(2, &[abs_str, "docs/invoice.txt", "/files/already.png"]))
        .await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 2);
    assert!(reply["result"].get("isError").is_none(), "{reply}");
    assert_eq!(
        text_of(&reply),
        r#"["/files/ceidg.pdf","/files/invoice.txt","/files/already.png"]"#
    );

    assert_eq!(
        r.boxes
            .read_file(&r.data(), "relay-upload-ws", "ceidg.pdf")
            .await
            .unwrap(),
        b"%PDF-1.7-abs"
    );
    assert_eq!(
        r.boxes
            .read_file(&r.data(), "relay-upload-ws", "invoice.txt")
            .await
            .unwrap(),
        b"invoice-body"
    );
}

#[tokio::test]
async fn upload_rejects_paths_outside_bot_workspace() {
    let r = rig("relay-upload-outside").await;
    let bot_ws = set_test_workspace(&r, "relay-upload-outside");
    let other_ws = r.dir.path().join("workspaces").join("other-bot");
    fs::create_dir_all(&other_ws).unwrap();
    let other_file = other_ws.join("secret.txt");
    fs::write(&other_file, b"other-bot-secret").unwrap();
    // Valid file in own workspace to confirm mixed call stages nothing on failure.
    fs::write(bot_ws.join("good.txt"), b"ok").unwrap();

    let mut c = r.open().await;
    c.start().await;

    let cases = vec![
        other_file.to_str().unwrap().to_string(),
        "../other-bot/secret.txt".to_string(),
        "/etc/passwd".to_string(),
    ];
    for (idx, bad_path) in cases.iter().enumerate() {
        let id = 10 + idx as u64;
        c.send(upload_call(id, &["good.txt", bad_path])).await;
        let reply = c.recv().await;
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"]["isError"], true, "{bad_path}: {reply}");
    }
    assert!(
        !r.seen().contains(&"tools/call".to_string()),
        "rejected upload must never reach the box: {:?}",
        r.seen()
    );
    let log = fs::read_to_string(r.dir.path().join("log")).unwrap_or_default();
    assert!(
        !log.lines().any(|l| l.contains(" -- put ")),
        "rejected upload must never stage any file: {log}"
    );
}

#[tokio::test]
async fn upload_rejects_symlink_escaping_bot_workspace() {
    let r = rig("relay-upload-symlink").await;
    let bot_ws = set_test_workspace(&r, "relay-upload-symlink");
    let outside = r.dir.path().join("outside-secret.txt");
    fs::write(&outside, b"top-secret").unwrap();
    let link = bot_ws.join("escape.txt");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    let mut c = r.open().await;
    c.start().await;
    c.send(upload_call(2, &["escape.txt"])).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(text_of(&reply).contains("inside your own workspace"), "{reply}");

    c.send(upload_call(3, &[link.to_str().unwrap()])).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 3);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(!r.seen().contains(&"tools/call".to_string()));
}

#[tokio::test]
async fn upload_rejects_oversized_file_directory_and_invalid_name() {
    let r = rig("relay-upload-limits").await;
    let bot_ws = set_test_workspace(&r, "relay-upload-limits");

    let big = bot_ws.join("huge.bin");
    let big_file = fs::File::create(&big).unwrap();
    big_file
        .set_len(crate::browser_box::MAX_FILE_BYTES as u64 + 1)
        .unwrap();

    let subdir = bot_ws.join("folder");
    fs::create_dir_all(&subdir).unwrap();

    let bad_name = bot_ws.join(".swarmhub-tmp-123");
    fs::write(&bad_name, b"tmp").unwrap();

    let mut c = r.open().await;
    c.start().await;

    c.send(upload_call(2, &["huge.bin"])).await;
    let reply = c.recv().await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(text_of(&reply).contains("50 MB"), "{reply}");

    c.send(upload_call(3, &["folder"])).await;
    let reply = c.recv().await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(text_of(&reply).contains("regular file"), "{reply}");

    c.send(upload_call(4, &["."])).await;
    let reply = c.recv().await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(text_of(&reply).contains("regular file"), "{reply}");

    c.send(upload_call(5, &[".swarmhub-tmp-123"])).await;
    let reply = c.recv().await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(text_of(&reply).contains("not valid"), "{reply}");

    assert!(!r.seen().contains(&"tools/call".to_string()));
}

#[tokio::test]
async fn upload_rejects_traversal_in_files_path_non_strings_and_duplicate_basenames() {
    let r = rig("relay-upload-strict").await;
    let bot_ws = set_test_workspace(&r, "relay-upload-strict");
    let dir_a = bot_ws.join("a");
    let dir_b = bot_ws.join("b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::write(dir_a.join("dup.pdf"), b"first").unwrap();
    fs::write(dir_b.join("dup.pdf"), b"second").unwrap();

    let mut c = r.open().await;
    c.start().await;

    // Traversal under /files/ is rejected on the host before reaching the box.
    for (idx, bad) in [
        "/files/../etc/passwd",
        "/files/sub/file.pdf",
        "/files/",
        "/files/.swarmhub-tmp-1",
    ]
    .iter()
    .enumerate()
    {
        let id = 10 + idx as u64;
        c.send(upload_call(id, &[bad])).await;
        let reply = c.recv().await;
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"]["isError"], true, "{bad}: {reply}");
        assert!(text_of(&reply).contains("invalid /files/ path"), "{reply}");
    }

    // Non-string entries in paths are rejected rather than forwarded verbatim.
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 20,
        "method": "tools/call",
        "params": {
            "name": "browser_file_upload",
            "arguments": { "paths": [123] }
        }
    }))
    .await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 20);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(text_of(&reply).contains("must be a string"), "{reply}");

    // Two host files with the same basename in one call are rejected rather than overwriting each other.
    c.send(upload_call(21, &["a/dup.pdf", "b/dup.pdf"])).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 21);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(text_of(&reply).contains("same file name"), "{reply}");

    // Collision between a /files/ path and a staged host file with the same basename is also rejected.
    c.send(upload_call(22, &["/files/dup.pdf", "a/dup.pdf"])).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 22);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(text_of(&reply).contains("same file name"), "{reply}");

    assert!(!r.seen().contains(&"tools/call".to_string()));
    let log = fs::read_to_string(r.dir.path().join("log")).unwrap_or_default();
    assert!(
        !log.lines().any(|l| l.contains(" -- put ")),
        "rejected uploads must not stage anything: {log}"
    );
}

fn stage_call(id: u64, path: &str, name: Option<&str>) -> Value {
    let mut args = json!({ "path": path });
    if let Some(name) = name {
        args["name"] = json!(name);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": "browser_stage_file",
            "arguments": args
        }
    })
}

#[tokio::test]
async fn stage_file_copies_workspace_file_with_default_and_custom_name() {
    let r = rig("relay-stage-ok").await;
    let bot_ws = set_test_workspace(&r, "relay-stage-ok");
    let sub_dir = bot_ws.join("exports");
    fs::create_dir_all(&sub_dir).unwrap();
    let default_src = sub_dir.join("report.pdf");
    fs::write(&default_src, b"%PDF-1.7-stage-default").unwrap();
    let custom_src = bot_ws.join("raw-data.txt");
    fs::write(&custom_src, b"custom-payload-bytes").unwrap();

    let mut c = r.open().await;
    c.start().await;

    // Default destination filename (relative path).
    c.send(stage_call(2, "exports/report.pdf", None)).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 2);
    assert!(reply["result"].get("isError").is_none(), "{reply}");
    let body: Value = serde_json::from_str(text_of(&reply)).unwrap();
    assert_eq!(body["name"], "report.pdf");
    assert_eq!(body["path"], "/files/report.pdf");
    assert_eq!(body["size"].as_u64(), Some(b"%PDF-1.7-stage-default".len() as u64));
    assert!(body["modified_ms"].as_i64().is_some(), "{body}");
    assert_eq!(
        r.boxes
            .read_file(&r.data(), "relay-stage-ok", "report.pdf")
            .await
            .unwrap(),
        b"%PDF-1.7-stage-default"
    );

    // Custom destination filename (absolute path inside bot workspace).
    c.send(stage_call(
        3,
        custom_src.to_str().unwrap(),
        Some("invoice-2026.txt"),
    ))
    .await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 3);
    assert!(reply["result"].get("isError").is_none(), "{reply}");
    let body: Value = serde_json::from_str(text_of(&reply)).unwrap();
    assert_eq!(body["name"], "invoice-2026.txt");
    assert_eq!(body["path"], "/files/invoice-2026.txt");
    assert_eq!(body["size"].as_u64(), Some(b"custom-payload-bytes".len() as u64));
    assert!(body["modified_ms"].as_i64().is_some(), "{body}");
    assert_eq!(
        r.boxes
            .read_file(&r.data(), "relay-stage-ok", "invoice-2026.txt")
            .await
            .unwrap(),
        b"custom-payload-bytes"
    );

    // Handled locally in the relay: never forwards tools/call or starts the browser container.
    assert!(!r.seen().contains(&"tools/call".to_string()));
    assert_eq!(r.runs("relay-stage-ok"), 0);
}

#[tokio::test]
async fn stage_file_rejects_paths_outside_workspace_and_escaping_symlinks() {
    let r = rig("relay-stage-outside").await;
    let bot_ws = set_test_workspace(&r, "relay-stage-outside");
    let other_ws = r.dir.path().join("workspaces").join("other-bot");
    fs::create_dir_all(&other_ws).unwrap();
    let other_file = other_ws.join("escape.txt");
    fs::write(&other_file, b"other-secret").unwrap();

    let outside = r.dir.path().join("outside-secret.txt");
    fs::write(&outside, b"top-secret").unwrap();
    let symlink_escape = bot_ws.join("escape-link.txt");
    std::os::unix::fs::symlink(&outside, &symlink_escape).unwrap();

    let mut c = r.open().await;
    c.start().await;

    let cases = vec![
        "../other-bot/escape.txt".to_string(),
        other_file.to_str().unwrap().to_string(),
        "/etc/passwd".to_string(),
        "escape-link.txt".to_string(),
        symlink_escape.to_str().unwrap().to_string(),
    ];
    for (idx, bad_path) in cases.iter().enumerate() {
        let id = 10 + idx as u64;
        c.send(stage_call(id, bad_path, None)).await;
        let reply = c.recv().await;
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"]["isError"], true, "{bad_path}: {reply}");
        assert!(
            text_of(&reply).contains("inside your own workspace"),
            "{bad_path}: {reply}"
        );
    }

    assert!(!r.seen().contains(&"tools/call".to_string()));
    let log = fs::read_to_string(r.dir.path().join("log")).unwrap_or_default();
    assert!(
        !log.lines().any(|l| l.contains(" -- put ")),
        "rejected stage calls must never write to /files: {log}"
    );
}

#[tokio::test]
async fn stage_file_rejects_invalid_destination_filenames() {
    let r = rig("relay-stage-badname").await;
    let bot_ws = set_test_workspace(&r, "relay-stage-badname");
    fs::write(bot_ws.join("good.txt"), b"ok").unwrap();

    let mut c = r.open().await;
    c.start().await;

    for (idx, bad_name) in [
        "../bad",
        "",
        "   ",
        "sub/file.txt",
        r"sub\file.txt",
        ".",
        "..",
        ".swarmhub-tmp-123",
    ]
    .iter()
    .enumerate()
    {
        let id = 20 + idx as u64;
        c.send(stage_call(id, "good.txt", Some(bad_name))).await;
        let reply = c.recv().await;
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"]["isError"], true, "{bad_name:?}: {reply}");
        assert!(text_of(&reply).contains("not valid"), "{bad_name:?}: {reply}");
    }

    assert!(!r.seen().contains(&"tools/call".to_string()));
    let log = fs::read_to_string(r.dir.path().join("log")).unwrap_or_default();
    assert!(
        !log.lines().any(|l| l.contains(" -- put ")),
        "rejected destination names must never write to /files: {log}"
    );
}

#[tokio::test]
async fn stage_file_is_refused_in_chrome_mode_and_listed_in_tools() {
    let r = rig("relay-stage-chrome").await;
    let bot_ws = set_test_workspace(&r, "relay-stage-chrome");
    fs::write(bot_ws.join("doc.txt"), b"hello").unwrap();

    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    let mut c = r.open().await;
    c.start().await;

    c.send(stage_call(2, "doc.txt", None)).await;
    assert_eq!(c.recv().await, tool_error(&json!(2), NO_STAGE_CHROME));
    assert_eq!(r.chrome_spawns(), 0);
    assert_eq!(r.runs("relay-stage-chrome"), 0);

    // Confirm browser_stage_file appears in tools/list from both KNOWN_TOOLS and live responses.
    let known = with_take_back(serde_json::from_str(KNOWN_TOOLS).unwrap());
    let known_names: Vec<&str> = known["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        known_names.iter().filter(|&&n| n == STAGE_FILE).count(),
        1,
        "{known_names:?}"
    );
    let live = with_take_back(json!({"tools":[{"name":"fake_tool"}]}));
    assert!(
        live["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == STAGE_FILE),
        "{live}"
    );
}

/// Inserts a helper launch row linked to `parent_key`, optionally marking it as a `--review` helper.
fn insert_helper(
    history: &crate::history::History,
    parent_key: &str,
    helper_key: &str,
    name: &str,
    review: bool,
) {
    let db = history.db().unwrap();
    db.execute(
        "INSERT INTO journal (launch_key,core_id,agent,kind,state,text,at_ms)
         VALUES (?1,'core',?2,'task','sent','Do browser work',1)",
        rusqlite::params![helper_key, format!("{name}-helper")],
    )
    .unwrap();
    db.execute(
        "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
         SELECT id,?1,?2,'easy','fixture','small' FROM journal WHERE launch_key=?3",
        rusqlite::params![parent_key, name, helper_key],
    )
    .unwrap();
    if review {
        db.execute(
            "INSERT INTO bot_state (key,value) VALUES (?1,'1')",
            [format!("review_helper:{helper_key}")],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_state (key,value) VALUES (?1,'fp')",
            [format!("review_check:{helper_key}")],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_state (key,value) VALUES (?1,'/tmp/review')",
            [format!("review_dir:{helper_key}")],
        )
        .unwrap();
    }
}

/// A relay rig wired to a real `testing::journal` with live `lookup_for` and `present` checks.
async fn rig_with_history(
    names: &[&str],
    holder_name: &str,
) -> (Rig, tempfile::TempDir, crate::history::History, PathBuf) {
    let (scratch, history) = crate::bots::testing::journal(names);
    let data = history.file().parent().unwrap().to_path_buf();
    let dir = tempfile::tempdir().unwrap();
    let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = door.local_addr().unwrap().port();
    let bin = fake_cli(dir.path(), port, "");
    crate::browser_box::lifecycle_tests::fake_cleanup_db(&data);
    save(
        &data,
        &Settings {
            enabled: true,
            rootful_ok: true,
            daemon: crate::browser_box::runtime::fixture_daemon(),
            bot: Some(crate::bots::testing::id_of(holder_name)),
            ..Settings::default()
        },
    )
    .unwrap();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let asked = Arc::new(StdMutex::new(Vec::new()));
    let (kill, killed) = watch::channel(0u64);
    let release = Arc::new(Notify::new());
    let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let (seen, asked, release, closed) = (seen.clone(), asked.clone(), release.clone(), closed.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = door.accept().await {
                tokio::spawn(fake_box(stream, seen.clone(), asked.clone(), killed.clone(), release.clone(), closed.clone()));
            }
        });
    }
    let boxes = Arc::new(Boxes::with_folders(vec![bin]));
    let mode = Arc::new(StdMutex::new(Ok(Mode::Box)));
    let mode_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    boxes.set_present(crate::browser_box::present(history.clone(), data.clone()));
    assert!(boxes.runtime().await.is_some());
    let socket = dir.path().join("browser.sock");
    serve_on(
        UnixListener::bind(&socket).unwrap(),
        lookup_for(history.clone(), data.clone()),
        boxes.clone(),
        data.clone(),
    );
    let rig = Rig {
        dir,
        boxes,
        socket,
        seen,
        asked,
        kill,
        release,
        closed,
        mode,
        mode_reads,
    };
    (rig, scratch, history, data)
}

#[tokio::test]
async fn holder_helper_gets_browser_access_routed_to_parent_box() {
    let (r, _scratch, history, data) = rig_with_history(&["Jarvis", "Operator"], "Operator").await;
    let op_key = crate::bots::testing::session(&history, "Operator", "op-term");
    let op_id = crate::bots::testing::id_of("Operator");
    insert_helper(&history, &op_key, "op-helper-key", "browser-task", false);

    assert!(crate::browser_box::browser_for(history.file(), "op-helper-key"));

    let mut c = r.open_as("op-helper-key").await;
    c.start().await;
    c.send(call(2, "browser_navigate", "via-operator-helper")).await;
    let reply = c.recv().await;
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["result"]["content"][0]["text"], "via-operator-helper");
    assert_eq!(r.boxes.state(&data, &op_id), "running");
}

#[tokio::test]
async fn non_holder_helper_is_refused() {
    let (r, _scratch, history, _data) = rig_with_history(&["Jarvis", "Operator"], "Operator").await;
    let jarvis_key = crate::bots::testing::session(&history, "Jarvis", "jarvis-term");
    insert_helper(&history, &jarvis_key, "jarvis-helper-key", "other-task", false);

    assert!(!crate::browser_box::browser_for(history.file(), "jarvis-helper-key"));

    let mut c = r.open_as("jarvis-helper-key").await;
    assert_eq!(
        c.line().await.as_deref(),
        Some("{\"refused\":\"Operator holds the Browser Box; hand browser work to Operator.\"}")
    );
    assert_eq!(c.line().await, None);
}

#[tokio::test]
async fn review_helper_of_holder_is_refused() {
    let (r, _scratch, history, _data) = rig_with_history(&["Jarvis", "Operator"], "Operator").await;
    let op_key = crate::bots::testing::session(&history, "Operator", "op-term");
    insert_helper(&history, &op_key, "op-review-key", "review-1", true);

    assert!(!crate::browser_box::browser_for(history.file(), "op-review-key"));

    let mut c = r.open_as("op-review-key").await;
    assert_eq!(
        c.line().await.as_deref(),
        Some("{\"refused\":\"Review helpers do not have browser access.\"}")
    );
    assert_eq!(c.line().await, None);
}

#[tokio::test]
async fn switching_holder_immediately_revokes_previous_holders_helper() {
    let (r, _scratch, history, data) = rig_with_history(&["Jarvis", "Operator"], "Operator").await;
    let op_key = crate::bots::testing::session(&history, "Operator", "op-term");
    insert_helper(&history, &op_key, "op-helper-key", "browser-task", false);

    let mut c = r.open_as("op-helper-key").await;
    c.start().await;
    c.send(call(2, "browser_navigate", "before-switch")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "before-switch");

    // Switch Browser Box holder away from Operator to Jarvis.
    crate::browser_box::set_holder(&data, Some(&crate::bots::testing::id_of("Jarvis")), "test").unwrap();
    assert!(!crate::browser_box::browser_for(history.file(), "op-helper-key"));

    // In-flight helper session is immediately refused on its next tool call.
    c.send(call(3, "browser_navigate", "after-switch")).await;
    let reply = c.recv().await;
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(
        reply["result"]["content"][0]["text"],
        "Jarvis holds the Browser Box; hand browser work to Jarvis."
    );
    assert_eq!(r.seen().iter().filter(|m| *m == "tools/call").count(), 1);

    // A new relay connection from Operator's helper is refused at handshake.
    let mut fresh = r.open_as("op-helper-key").await;
    assert_eq!(
        fresh.line().await.as_deref(),
        Some("{\"refused\":\"Jarvis holds the Browser Box; hand browser work to Jarvis.\"}")
    );
    assert_eq!(fresh.line().await, None);
}

#[tokio::test]
async fn browser_totp_code_mcp_tool_and_secret_redaction() {
    let r = rig("totp-mcp").await;
    let mut c = r.open().await;
    c.start().await;

    // Cold tools/list advertises browser_totp_code alongside browser_take_back.
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let listed = c.recv().await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"browser_totp_code"), "{names:?}");

    // None configured yet.
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "browser_totp_code", "arguments": {}}
    }))
    .await;
    let empty = c.recv().await;
    assert!(empty["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("No 2FA (TOTP) keys are configured"));

    // Add a TOTP key and passkey directly to the workspace store.
    let totp = super::super::keys::add_totp(
        &r.data(),
        "totp-mcp",
        super::super::keys::TotpDraft {
            issuer: "GitHub".into(),
            account: "alice@example.com".into(),
            secret: "JBSWY3DPEHPK3PXP".into(),
            digits: 6,
            period: 30,
            algorithm: super::super::keys::TotpAlgorithm::Sha1,
        },
    )
    .unwrap();
    super::super::keys::upsert_passkey(
        &r.data(),
        "totp-mcp",
        super::super::keys::StoredPasskey {
            id: "cred-1".into(),
            rp_id: "github.com".into(),
            user_handle: None,
            user_name: Some("alice".into()),
            private_key: "PRIVATE_KEY_NEVER_LEAKS".into(),
            is_resident_key: true,
            sign_count: 1,
            created_at_ms: 1_000,
            last_used_at_ms: None,
        },
    )
    .unwrap();

    // Bot gets current 6-digit code without seeing raw Base32 secret.
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {"name": "browser_totp_code", "arguments": {"issuer_or_id": "github"}}
    }))
    .await;
    let code_reply = c.recv().await;
    let code_text = code_reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(code_text.contains("2FA code for GitHub (alice@example.com): "), "{code_text}");
    assert!(!code_text.contains("JBSWY3DPEHPK3PXP"), "{code_text}");
    assert!(!code_text.contains(&totp.id) || code_text.contains("valid for"));

    // Relay also redacts passkey privateKey and TOTP Base32 secret if echoed by a box tool!
    c.send(call(5, "browser_evaluate", "leak: PRIVATE_KEY_NEVER_LEAKS and JBSWY3DPEHPK3PXP")).await;
    let redacted = c.recv().await;
    let text = redacted["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("PRIVATE_KEY_NEVER_LEAKS"), "{text}");
    assert!(!text.contains("JBSWY3DPEHPK3PXP"), "{text}");
    assert!(text.contains("••••"), "{text}");
}
