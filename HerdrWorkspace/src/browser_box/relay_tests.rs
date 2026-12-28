use super::*;
use crate::browser_box::{
    Settings, cleanup,
    chrome::{self, Mode},
    lifecycle_tests::fake_cli,
    save,
};
use serde_json::json;
use std::io::Write as _;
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
    tabs: Arc<StdMutex<Option<String>>>,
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

async fn fake_box(stream: tokio::net::TcpStream, tabs: Arc<StdMutex<Option<String>>>, seen: Arc<StdMutex<Vec<String>>>, asked: Arc<StdMutex<Vec<String>>>, mut kill: watch::Receiver<u64>, release: Arc<Notify>, closed: Arc<std::sync::atomic::AtomicUsize>) {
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
            "tools/call" if message["params"]["name"] == "browser_tabs" => {
                let action = message["params"]["arguments"]["action"].as_str().unwrap_or_default();
                let listing = tabs.lock().unwrap().clone().filter(|_| action == "list");
                json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":listing.unwrap_or_else(|| format!("tabs:{action}"))}]}})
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
        if message["params"]["name"] == "no_lf" {
            let mut write = write.lock().await;
            write.write_all(&serde_json::to_vec(&reply).unwrap()).await.unwrap();
            write.shutdown().await.unwrap();
            return;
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
    crate::browser_box::runtime::initialize_workspace(&dir.path().join("data")).unwrap();
    save(&dir.path().join("data"), &Settings { enabled: true, rootful_ok: true, daemon: crate::browser_box::runtime::fixture_daemon(), ..Settings::default() }).unwrap();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let asked = Arc::new(StdMutex::new(Vec::new()));
    let (kill, killed) = watch::channel(0u64);
    let release = Arc::new(Notify::new());
    let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tabs = Arc::new(StdMutex::new(None));
    {
        let tabs = tabs.clone();
        let (seen, asked, release, closed) = (seen.clone(), asked.clone(), release.clone(), closed.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = door.accept().await {
                tokio::spawn(fake_box(stream, tabs.clone(), seen.clone(), asked.clone(), killed.clone(), release.clone(), closed.clone()));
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
    let socket = socket_path(&dir.path().join("journal.sqlite")).unwrap();
    serve_on(
        bind_private(&socket).unwrap(),
        lookup,
        boxes.clone(),
        dir.path().join("data"),
    );
    Rig {
        dir,
        boxes,
        socket,
        seen,
        tabs,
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

#[test]
fn the_socket_sits_in_a_dedicated_directory() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let dir = root.path().canonicalize().unwrap();
    assert_eq!(socket_path(&dir.join("journal.sqlite")).unwrap(), dir.join("browser-relay/browser.sock"));
}

#[tokio::test]
async fn the_relay_serves_a_journal_that_previously_fit_the_socket_limit() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let dir = root.path().canonicalize().unwrap();
    let long = (1..=100)
        .map(|len| dir.join("x".repeat(len)))
        .find(|path| SocketAddr::from_pathname(path.join("browser.sock")).is_ok()
            && SocketAddr::from_pathname(path.join("browser-relay/browser.sock")).is_err())
        .expect("a path where only the old socket layout fits");
    fs::create_dir(&long).unwrap();
    let alias = dir.join("alias");
    std::os::unix::fs::symlink(&long, &alias).unwrap();
    let journal = long.join("journal.sqlite");
    assert_eq!(socket_path(&journal).unwrap_err().kind(), io::ErrorKind::NotFound);
    let (listener, endpoint) = Endpoint::bind(&journal).unwrap();
    let socket = socket_path(&journal).unwrap();
    assert_eq!(socket_path(&alias.join("journal.sqlite")).unwrap(), socket);
    let short_dir = socket.parent().unwrap();
    assert_eq!(short_dir.parent().unwrap(), trusted_tmp().unwrap());
    assert_eq!(fs::metadata(short_dir).unwrap().mode() & 0o7777, 0o700);
    assert_eq!(fs::metadata(&socket).unwrap().mode() & 0o7777, 0o600);
    assert!(Endpoint::bind(&journal).is_err());
    let path = socket.clone();
    let client = tokio::spawn(async move { open_bridge(&path, "fixture-key", Instant::now() + WAIT).await.is_ok() });
    let (mut connection, _) = tokio::time::timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    assert_eq!(connection.peer_cred().unwrap().uid(), service_uid());
    let mut hello = String::new();
    tokio::time::timeout(WAIT, BufReader::new(&mut connection).read_line(&mut hello)).await.unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&hello).unwrap()["launch"], "fixture-key");
    connection.write_all(b"{\"ok\":true}\n").await.unwrap();
    assert!(client.await.unwrap());
    drop((listener, endpoint));
    assert!(!short_dir.exists());
    assert!(!long.join(DISCOVERY).is_symlink());

    // A restart publishes a fresh endpoint. A file in its private directory
    // survives teardown and lets the next listener recover the stale endpoint.
    // A program that another test is just starting holds a copy of the old lock until it runs.
    let until = Instant::now() + WAIT;
    let (listener, endpoint) = loop {
        match Endpoint::bind(&journal) {
            Err(why) if why.kind() == io::ErrorKind::WouldBlock && Instant::now() < until => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            bound => break bound.unwrap(),
        }
    };
    let next = socket_path(&journal).unwrap();
    assert_ne!(next, socket);
    let unrelated = next.with_file_name("keep");
    fs::write(&unrelated, b"preserve").unwrap();
    drop((listener, endpoint));
    assert_eq!(fs::read(&unrelated).unwrap(), b"preserve");
    assert!(!next.exists());
    drop(bind_private(&next).unwrap()); // Crash left a stale socket.
    let (listener, endpoint) = Endpoint::bind(&journal).unwrap();
    assert_eq!(socket_path(&journal).unwrap(), next);
    fs::remove_file(unrelated).unwrap();
    drop((listener, endpoint));
    assert!(!next.parent().unwrap().exists());

    // Discovery treats a symlink outside the trusted short-path layout as invalid.
    std::os::unix::fs::symlink(&long, long.join(DISCOVERY)).unwrap();
    assert!(socket_path(&journal).is_err());
    assert!(Endpoint::bind(&journal).is_err());
    assert_eq!(fs::read_link(long.join(DISCOVERY)).unwrap(), long);
}

#[tokio::test(start_paused = true)]
async fn overlapping_relay_start_acquires_the_endpoint_after_teardown() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let journal = dir.path().join("journal.sqlite");
    let (active_listener, active_endpoint) = Endpoint::bind(&journal).unwrap();
    let socket = socket_path(&journal).unwrap();
    let mut next = std::pin::pin!(Endpoint::acquire(&journal));
    assert!(next.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    assert_eq!(fs::symlink_metadata(&socket).unwrap().ino(), active_endpoint.socket_id.1);
    drop((active_listener, active_endpoint));
    let (_listener, endpoint) = tokio::time::timeout(WAIT, next).await.unwrap().unwrap();
    assert_eq!(socket, endpoint.socket);
    assert!(socket.exists());
}

#[tokio::test]
async fn the_client_rediscovers_an_endpoint_during_initial_startup() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let dir = root.path().join("x".repeat(100));
    fs::create_dir(&dir).unwrap();
    let journal = dir.join("journal.sqlite");
    let client_journal = journal.clone();
    let (resolved, first_attempt) = tokio::sync::oneshot::channel();
    let (_agent, input) = tokio::io::duplex(64);
    let client = tokio::spawn(async move {
        let resolved = std::sync::Mutex::new(Some(resolved));
        run_client_at(|| {
            let socket = socket_path(&client_journal);
            if let Some(resolved) = resolved.lock().unwrap().take() {
                let _ = resolved.send(socket.as_ref().is_err_and(|why| why.kind() == io::ErrorKind::NotFound));
            }
            socket
        }, "fixture-key", input, io::sink(), RETRY_FOR).await
    });
    assert!(tokio::time::timeout(WAIT, first_attempt).await.unwrap().unwrap());
    let (listener, _endpoint) = Endpoint::bind(&journal).unwrap();
    let (mut stream, _) = tokio::time::timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let mut hello = String::new();
    tokio::time::timeout(WAIT, BufReader::new(&mut stream).read_line(&mut hello)).await.unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&hello).unwrap()["launch"], "fixture-key");
    stream.write_all(b"{\"refused\":\"fixture refusal\"}\n").await.unwrap();
    assert_eq!(client.await.unwrap(), Err("fixture refusal".into()));
}

#[tokio::test]
async fn the_client_sends_no_launch_key_to_a_peer_with_the_wrong_uid() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let uid = service_uid();
    assert_eq!(server_uid(&stream).unwrap(), uid);
    assert!(matches!(bridge_hello(stream, uid ^ 1, "fixture-key", Instant::now() + WAIT).await, Err(Opened::Refused(_))));
    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn the_client_stops_initial_discovery_when_stdin_closes() {
    let attempts = std::cell::Cell::new(0);
    let (agent, input) = tokio::io::duplex(64);
    let client = run_client_at(|| {
        attempts.set(attempts.get() + 1);
        Err(io::ErrorKind::NotFound.into())
    }, "fixture-key", input, io::sink(), Duration::from_secs(2));
    tokio::pin!(client);
    assert!(timeout(Duration::from_millis(100), &mut client).await.is_err());
    assert_eq!(attempts.get(), 1);
    drop(agent);
    assert_eq!(timeout(Duration::from_millis(20), &mut client).await.unwrap(), Ok(()));
    assert_eq!(attempts.get(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_client_does_not_attempt_discovery_at_the_deadline() {
    let attempts = std::cell::Cell::new(0);
    let (_agent, input) = tokio::io::duplex(64);
    let budget = RETRY_FIRST;
    let start = Instant::now();
    let result = run_client_at(|| {
        attempts.set(attempts.get() + 1);
        Err(io::ErrorKind::NotFound.into())
    }, "fixture-key", input, io::sink(), budget).await;
    assert_eq!(result, Err(NO_WORKSPACE.into()));
    assert_eq!(attempts.get(), 1);
    assert!(start.elapsed() >= budget);
}

#[tokio::test]
async fn a_stalled_hello_obeys_the_deadline_and_closes_the_socket() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("relay/browser.sock");
    let listener = bind_private(&socket).unwrap();
    let (_agent, input) = tokio::io::duplex(64);
    let budget = Duration::from_millis(200);
    let start = Instant::now();
    let client = run_client_at(|| Ok(socket.clone()), "fixture-key", input, io::sink(), budget);
    let bridge = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut hello = String::new();
        stream.read_line(&mut hello).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&hello).unwrap()["launch"], "fixture-key");
        // Even a partial reply must not acquire another read budget.
        stream.write_all(b"{").await.unwrap();
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
    };
    let (result, ()) = timeout(Duration::from_secs(2), async { tokio::join!(client, bridge) }).await.unwrap();
    assert_eq!(result, Err(NO_ANSWER.into()));
    assert!(start.elapsed() >= budget);
}

#[tokio::test]
async fn stdin_eof_cancels_a_stalled_reconnect_handshake() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("relay/browser.sock");
    let listener = bind_private(&socket).unwrap();
    let (agent, input) = tokio::io::duplex(64);
    let client = run_client_at(|| Ok(socket.clone()), "fixture-key", input, io::sink(), Duration::from_secs(5));
    let bridge = async {
        let (first, _) = listener.accept().await.unwrap();
        let mut first = BufReader::new(first);
        let mut hello = Vec::new();
        first.read_until(b'\n', &mut hello).await.unwrap();
        first.write_all(b"{\"ok\":true}\n").await.unwrap();
        drop(first);
        let (next, _) = listener.accept().await.unwrap();
        let mut next = BufReader::new(next);
        hello.clear();
        next.read_until(b'\n', &mut hello).await.unwrap();
        assert!(!hello.is_empty());
        drop(agent);
        assert_eq!(next.read(&mut [0]).await.unwrap(), 0);
    };
    let (result, ()) = timeout(Duration::from_secs(2), async { tokio::join!(client, bridge) }).await.unwrap();
    assert_eq!(result, Ok(()));
}

async fn accept_queued_client(listener: &UnixListener) -> BufReader<UnixStream> {
    let (stream, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut hello = String::new();
    stream.read_line(&mut hello).await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&hello).unwrap()["launch"], "fixture-key");
    stream
}

#[tokio::test]
async fn fresh_input_survives_the_old_deadline_after_an_idle_reconnect() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("relay/browser.sock");
    let listener = bind_private(&socket).unwrap();
    let (mut agent, input) = tokio::io::duplex(128);
    let mut output = Vec::new();
    let budget = Duration::from_secs(2);
    let request = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
    let reply = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
    let client = run_client_at(|| Ok(socket.clone()), "fixture-key", input, &mut output, budget);
    let bridge = async {
        let mut first = accept_queued_client(&listener).await;
        first.write_all(b"{\"ok\":true}\n").await.unwrap();
        drop(first);

        let mut next = accept_queued_client(&listener).await;
        next.write_all(b"{\"ok\":true}\n").await.unwrap();
        tokio::time::sleep(budget).await;
        agent.write_all(request).await.unwrap();
        drop(agent);
        let mut line = Vec::new();
        next.read_until(b'\n', &mut line).await.unwrap();
        assert_eq!(line, request);
        assert_eq!(next.read(&mut [0]).await.unwrap(), 0);
        next.write_all(reply).await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async { tokio::join!(client, bridge) }).await.unwrap();
    assert_eq!(result, Ok(()));
    assert_eq!(output, reply);
}

#[tokio::test]
async fn queued_eof_survives_two_disconnects_in_order() {
    struct SignalEof<'a>(&'a [u8], Option<tokio::sync::oneshot::Sender<()>>);

    impl AsyncRead for SignalEof<'_> {
        fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            let at_eof = self.0.is_empty();
            let result = Pin::new(&mut self.0).poll_read(cx, buf);
            if at_eof && let Some(signal) = self.1.take() {
                let _ = signal.send(());
            }
            result
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("relay/browser.sock");
    let listener = bind_private(&socket).unwrap();
    let first = line_of(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
    let second = line_of(&json!({"jsonrpc":"2.0","id":2,"method":"ping"}));
    let queued = [first.clone(), second.clone()].concat();
    let mut output = Vec::new();
    let (signal, eof) = tokio::sync::oneshot::channel();
    let input = SignalEof(&queued, Some(signal));
    let client = run_client_at(|| Ok(socket.clone()), "fixture-key", input, &mut output, WAIT);
    let bridge = async {
        eof.await.unwrap();
        for _ in 0..2 {
            let mut stream = accept_queued_client(&listener).await;
            stream.write_all(b"{\"ok\":true}\n").await.unwrap();
            stream.shutdown().await.unwrap();
            // The read half stays open so any accidental writes are observable.
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        }
        let mut stream = accept_queued_client(&listener).await;
        stream.write_all(b"{\"ok\":true}\n").await.unwrap();
        for expected in [first, second] {
            let mut line = Vec::new();
            stream.read_until(b'\n', &mut line).await.unwrap();
            assert_eq!(line, expected);
        }
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        stream.write_all(b"{\"id\":1,\"result\":{}}\n{\"id\":2,\"result\":{}}\n").await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async { tokio::join!(client, bridge) }).await.unwrap();
    assert_eq!(result, Ok(()));
    assert_eq!(output, b"{\"id\":1,\"result\":{}}\n{\"id\":2,\"result\":{}}\n");
}

#[tokio::test(start_paused = true)]
async fn queued_eof_keeps_the_same_deadline_after_disconnect() {
    let mut state = ClientState {
        input_done: true,
        waiting: VecDeque::from([b"queued\n".to_vec()]),
        ..ClientState::default()
    };
    let mut input = BufReader::new(tokio::io::empty());
    let deadline = Instant::now() + RETRY_FIRST;
    let attempts = std::cell::Cell::new(0);
    let resolved = || {
        attempts.set(attempts.get() + 1);
        Err(io::ErrorKind::NotFound.into())
    };
    let result = connect_with_retry(
        &resolved, "fixture-key", &mut input, &mut state, &[], RETRY_FIRST, deadline,
    ).await;
    assert!(matches!(result, Ok(Connection::TimedOut(why)) if why == NO_WORKSPACE));
    let expired = Instant::now();
    assert!(expired >= deadline);
    let result = connect_with_retry(
        &resolved, "fixture-key", &mut input, &mut state, &[], RETRY_FIRST, deadline,
    ).await;
    assert!(matches!(result, Ok(Connection::TimedOut(why)) if why == NO_WORKSPACE));
    assert_eq!(Instant::now(), expired);
    assert_eq!(attempts.get(), 0);
    assert_eq!(state.waiting, VecDeque::from([b"queued\n".to_vec()]));
}

#[tokio::test]
async fn a_partial_request_is_not_requeued_with_the_untouched_tail() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let line = line_of(&call(1, "slow", &"x".repeat(16 * 1024 * 1024)));
    let next = line_of(&json!({"jsonrpc":"2.0","id":2,"method":"ping"}));
    let mut state = ClientState {
        input_done: true,
        waiting: VecDeque::from([line, next.clone()]),
        ..ClientState::default()
    };
    let mut input = BufReader::new(tokio::io::empty());
    let mut output = Vec::new();
    let mut recovery = Some(Instant::now() + WAIT);
    let client = relay_client(BufReader::new(stream), &mut input, &mut output, &mut state, None, &mut recovery);
    let bridge = async {
        assert_eq!(peer.read_u8().await.unwrap(), b'{');
        peer.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async { tokio::join!(client, bridge) }).await.unwrap();
    assert_eq!(result, Ok(()));
    assert!(state.incomplete_write);
    assert!(state.pending.contains_key("1"));
    assert_eq!(state.waiting, VecDeque::from([next]));
}

#[tokio::test(start_paused = true)]
async fn reply_drain_forwards_complete_lines_and_expires_with_a_partial_line() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let mut bridge = BufReader::new(stream);
    let complete = b"{\"id\":1,\"result\":{}}\n";
    peer.write_all(&[complete.as_slice(), b"{\"id\":2"].concat()).await.unwrap();
    assert!(!bridge.fill_buf().await.unwrap().is_empty());
    let mut state = ClientState { input_done: true, ..ClientState::default() };
    state.sending(b"{\"id\":1,\"method\":\"ping\"}");
    state.sending(b"{\"id\":2,\"method\":\"ping\"}");
    let mut input = BufReader::new(tokio::io::empty());
    let mut output = Vec::new();
    let start = Instant::now();
    let result = relay_client(bridge, &mut input, &mut output, &mut state, None, &mut None).await;
    assert_eq!(result, Err(DRAIN_EXPIRED.into()));
    assert!((REPLY_DRAIN..REPLY_DRAIN + Duration::from_secs(1)).contains(&start.elapsed()));
    assert_eq!(output, complete);
    assert!(!state.pending.contains_key("1"));
    assert!(state.pending.contains_key("2"));
    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
}

#[tokio::test]
async fn the_bridge_finishes_a_slow_reply_after_the_client_half_closes() {
    let r = rig("relay-half-close").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "slow", "after EOF")).await;
    r.wait_seen("tools/call", 1).await;
    c.write.shutdown().await.unwrap();
    // Poll the read before releasing the fake box so the bridge can consume EOF.
    assert!(timeout(Duration::from_millis(100), c.line()).await.is_err());
    r.release.notify_one();
    assert_eq!(c.recv().await["id"], 2);
    assert_eq!(c.line().await, None);
}

#[tokio::test]
async fn the_bridge_does_not_forward_valid_upstream_json_without_a_newline() {
    let r = rig("relay-no-lf").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "complete")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "complete");
    c.send(call(3, "no_lf", "incomplete frame")).await;
    c.write.shutdown().await.unwrap();
    assert_eq!(c.recv().await, tool_error(&json!(3), STOPPED));
    assert_eq!(c.line().await, None);
}

#[tokio::test]
async fn the_relay_binds_inside_an_owner_only_directory() {
    const CHILD: &str = "SWARMHUB_RELAY_TEST_WITH_UMASK";
    if std::env::var_os(CHILD).is_none() {
        for mask in ["000", "777"] {
            let status = std::process::Command::new("sh")
                .args(["-c", r#"umask "$1"; exec "$2" the_relay_binds_inside_an_owner_only_directory"#, "sh", mask])
                .arg(std::env::current_exe().unwrap())
                .env(CHILD, "1")
                .status().unwrap();
            assert!(status.success(), "relay bind failed under umask {mask}");
        }
        return;
    }
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let socket = socket_path(&root.path().join("journal.sqlite")).unwrap();
    let dir = socket.parent().unwrap();
    let listener = bind_private(&socket).unwrap();
    let metadata = fs::symlink_metadata(dir).unwrap();
    assert_eq!(metadata.mode() & 0o7777, 0o700);
    assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    assert_eq!(fs::symlink_metadata(&socket).unwrap().mode() & 0o7777, 0o600);
    let stream = UnixStream::connect(&socket).await.unwrap();
    let (peer, _) = listener.accept().await.unwrap();
    assert_eq!(peer.peer_cred().unwrap().uid(), metadata.uid());
    drop((stream, peer, listener));
    bind_private(&socket).unwrap();
}

#[tokio::test]
async fn the_relay_refuses_public_and_symlink_directories() {
    let root = tempfile::tempdir().unwrap();
    let socket = socket_path(&root.path().join("journal.sqlite")).unwrap();
    let dir = socket.parent().unwrap();
    fs::create_dir(dir).unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(bind_private(&socket).is_err());
    assert!(!socket.exists());
    fs::remove_dir(dir).unwrap();
    std::os::unix::fs::symlink(root.path(), dir).unwrap();
    assert!(bind_private(&socket).is_err());
    assert!(!root.path().join("browser.sock").exists());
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
async fn only_a_call_let_through_marks_the_launch_as_using_the_browser() {
    const LAUNCH: &str = "00112233445566778899aabbccddeeff";
    let r = rig("relay-marks").await;
    let mut c = r.open().await;
    c.start().await;
    // Opening the session and listing the tools is not browser work: every session does it.
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    assert_eq!(c.recv().await["id"], 2);
    assert!(!r.boxes.browser_used_since(LAUNCH, 0));
    // Refused while the person has control.
    crate::desktop::set_controlled_for_test("box:relay-marks", true);
    c.send(call(3, "browser_click", "x")).await;
    assert_eq!(c.recv().await["id"], 3);
    crate::desktop::set_controlled_for_test("box:relay-marks", false);
    assert!(!r.boxes.browser_used_since(LAUNCH, 0));

    let before = crate::history::now();
    c.send(call(4, "browser_click", "next")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "next");
    assert!(r.boxes.browser_used_since(LAUNCH, before));
    assert!(!r.boxes.browser_used_since("another-launch", 0));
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
    let mut output = Vec::new();
    run_client(&socket, "00112233445566778899aabbccddeeff", input.as_slice(), &mut output).await.unwrap();
    let text = String::from_utf8(output).unwrap();
    let reply: Value = serde_json::from_str(text.trim_end()).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(text.lines().count(), 1, "{text}");

    let r = rig_with(Arc::new(|_| Err(HELPERS.to_string())), "").await;
    let socket = r.socket.clone();
    let (_agent, input) = tokio::io::duplex(64);
    let mut output = Vec::new();
    let refused = run_client(&socket, "00112233445566778899aabbccddeeff", input, &mut output).await;
    assert_eq!(refused, Err("Helpers have no browser yet.".to_string()));
    assert!(output.is_empty());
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

fn run_client_sync(socket: &Path, input: std::os::unix::net::UnixStream, output: impl io::Write) -> Result<(), String> {
    input.set_nonblocking(true).unwrap();
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        run_client(socket, "00112233445566778899aabbccddeeff", UnixStream::from_std(input).unwrap(), output).await
    })
}

#[test]
fn the_client_survives_a_bridge_restart() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let first = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let (mut agent_in, client_in) = std::os::unix::net::UnixStream::pair().unwrap();
    let (client_out, agent_out) = std::os::unix::net::UnixStream::pair().unwrap();
    agent_out.set_read_timeout(Some(WAIT)).unwrap();
    let mut agent_out = std::io::BufReader::new(agent_out);
    let mut to_client = |message: Value| agent_in.write_all(&line_of(&message)).unwrap();
    let mut from_client = || {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut agent_out, &mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap_or_else(|_| panic!("not JSON: {line:?}"))
    };
    let path = socket.clone();
    let client = std::thread::spawn(move || run_client_sync(&path, client_in, client_out));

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
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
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
    agent_in.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(bridge.recv_end());
    drop(bridge);
    assert_eq!(client.join().unwrap(), Ok(()));
}

#[test]
fn the_client_gives_up_when_the_restarted_bridge_refuses_it() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let first = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let (_agent_in, client_in) = std::os::unix::net::UnixStream::pair().unwrap();
    let path = socket.clone();
    let client = std::thread::spawn(move || run_client_sync(&path, client_in, std::io::sink()));
    drop(FakeBridge::accept(&first));
    drop(first);
    fs::remove_file(&socket).unwrap();
    let second = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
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
            if has.load(std::sync::atomic::Ordering::SeqCst) { Ok(()) } else { Err("Shop holds the Browser Box. Hand off interactive Browser Box actions to Shop.".into()) }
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
    assert_eq!(reply["result"]["content"][0]["text"], "Shop holds the Browser Box. Hand off interactive Browser Box actions to Shop.");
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
    assert!(text_of(&reply).contains("250 MB"), "{reply}");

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
    crate::browser_box::runtime::initialize_workspace(&data).unwrap();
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
    let tabs = Arc::new(StdMutex::new(None));
    {
        let tabs = tabs.clone();
        let (seen, asked, release, closed) = (seen.clone(), asked.clone(), release.clone(), closed.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = door.accept().await {
                tokio::spawn(fake_box(stream, tabs.clone(), seen.clone(), asked.clone(), killed.clone(), release.clone(), closed.clone()));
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
        tabs,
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
        Some("{\"refused\":\"Operator holds the Browser Box. Hand off interactive Browser Box actions to Operator.\"}")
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
        "Jarvis holds the Browser Box. Hand off interactive Browser Box actions to Jarvis."
    );
    assert_eq!(r.seen().iter().filter(|m| *m == "tools/call").count(), 1);

    // A new relay connection from Operator's helper is refused at handshake.
    let mut fresh = r.open_as("op-helper-key").await;
    assert_eq!(
        fresh.line().await.as_deref(),
        Some("{\"refused\":\"Jarvis holds the Browser Box. Hand off interactive Browser Box actions to Jarvis.\"}")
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

#[tokio::test]
async fn browser_passkeys_list_mcp_tool_cold_warm_filter_and_never_leaks_private_key() {
    let r = rig("passkeys-mcp").await;
    let mut c = r.open().await;
    c.start().await;

    // Cold tools/list advertises browser_passkeys_list with virtual WebAuthn description.
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let cold_listed = c.recv().await;
    let cold_tools = cold_listed["result"]["tools"].as_array().unwrap();
    let pk_tool = cold_tools
        .iter()
        .find(|t| t["name"] == "browser_passkeys_list")
        .expect("browser_passkeys_list should be advertised in cold tools/list");
    let desc = pk_tool["description"].as_str().unwrap();
    assert!(desc.contains("CTAP2") && desc.contains("WebAuthn"), "{desc}");
    assert_eq!(pk_tool["annotations"]["readOnlyHint"], true);

    // Empty state before any passkeys are stored (does not cold-boot the box).
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "browser_passkeys_list", "arguments": {}}
    }))
    .await;
    let empty_reply = c.recv().await;
    assert_ne!(empty_reply["result"]["isError"], true);
    let empty_text = empty_reply["result"]["content"][0]["text"].as_str().unwrap();
    let empty_json: Value = serde_json::from_str(empty_text).unwrap();
    assert_eq!(empty_json["virtualAuthenticatorActive"], false);
    assert_eq!(empty_json["protocol"], "ctap2");
    assert_eq!(empty_json["passkeys"].as_array().unwrap().len(), 0);
    assert_eq!(r.runs("passkeys-mcp"), 0);

    // Populate passkeys for multiple RPs.
    super::super::keys::upsert_passkey(
        &r.data(),
        "passkeys-mcp",
        super::super::keys::StoredPasskey {
            id: "cred-gh".into(),
            rp_id: "github.com".into(),
            user_handle: Some("Z2gtdXNlcg==".into()),
            user_name: Some("octocat".into()),
            private_key: "GITHUB_PRIVATE_KEY_TOP_SECRET".into(),
            is_resident_key: true,
            sign_count: 4,
            created_at_ms: 1_700_000_000_000,
            last_used_at_ms: Some(1_700_000_050_000),
        },
    )
    .unwrap();
    super::super::keys::upsert_passkey(
        &r.data(),
        "passkeys-mcp",
        super::super::keys::StoredPasskey {
            id: "cred-stripe".into(),
            rp_id: "stripe.com".into(),
            user_handle: Some("c3RyaXBlLXVzZXI=".into()),
            user_name: Some("billing@acme.io".into()),
            private_key: "STRIPE_PRIVATE_KEY_TOP_SECRET".into(),
            is_resident_key: true,
            sign_count: 1,
            created_at_ms: 1_700_000_100_000,
            last_used_at_ms: None,
        },
    )
    .unwrap();

    // Unfiltered list returns all passkeys with ONLY non-secret metadata.
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {"name": "browser_passkeys_list", "arguments": {}}
    }))
    .await;
    let all_reply = c.recv().await;
    let all_text = all_reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!all_text.contains("GITHUB_PRIVATE_KEY_TOP_SECRET"), "{all_text}");
    assert!(!all_text.contains("STRIPE_PRIVATE_KEY_TOP_SECRET"), "{all_text}");
    assert!(!all_text.contains("privateKey"), "{all_text}");
    assert!(!all_text.contains("userHandle"), "{all_text}");
    assert!(!all_text.contains("Z2gtdXNlcg=="), "{all_text}");
    let all_json: Value = serde_json::from_str(all_text).unwrap();
    let list = all_json["passkeys"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["rpId"], "github.com");
    assert_eq!(list[0]["userName"], "octocat");
    assert_eq!(list[0]["signCount"], 4);
    assert_eq!(list[0]["createdAtMs"], 1_700_000_000_000i64);
    assert_eq!(list[0]["lastUsedAtMs"], 1_700_000_050_000i64);

    // Filtered list by rp_id (case-insensitive) returns only matching passkeys.
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {"name": "browser_passkeys_list", "arguments": {"rp_id": "STRIPE"}}
    }))
    .await;
    let filtered_reply = c.recv().await;
    let filtered_text = filtered_reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!filtered_text.contains("STRIPE_PRIVATE_KEY_TOP_SECRET"), "{filtered_text}");
    let filtered_json: Value = serde_json::from_str(filtered_text).unwrap();
    assert_eq!(filtered_json["rpIdFilter"], "STRIPE");
    let filtered = filtered_json["passkeys"].as_array().unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0]["rpId"], "stripe.com");
    assert_eq!(filtered[0]["userName"], "billing@acme.io");
    assert_eq!(filtered[0]["signCount"], 1);
    assert!(filtered[0]["lastUsedAtMs"].is_null());

    // Warm/live tools/list also advertises browser_passkeys_list exactly once.
    c.send(call(6, "browser_snapshot", "warm")).await;
    let _ = c.recv().await;
    c.send(json!({"jsonrpc":"2.0","id":7,"method":"tools/list"})).await;
    let warm_listed = c.recv().await;
    let warm_count = warm_listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["name"] == "browser_passkeys_list")
        .count();
    assert_eq!(warm_count, 1);
}

#[tokio::test]
async fn client_input_sets_nonblocking_on_os_pipe_and_restores_flags_on_drop() {
    use std::io::Seek as _;
    use std::os::fd::FromRawFd as _;

    let mut fds = [-1; 2];
    // SAFETY: `fds` is a valid 2-element array for pipe(2).
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // Duplicate the read end before wrapping so we can inspect the shared open file
    // description's status flags both while ClientInput is live and after it drops.
    // SAFETY: `fds[0]` is an open file descriptor returned by pipe(2).
    let observer_fd = unsafe { libc::dup(fds[0]) };
    assert!(observer_fd >= 0);
    // SAFETY: each file descriptor is exclusively owned by its File wrapper.
    let read_file = unsafe { fs::File::from_raw_fd(fds[0]) };
    let mut write_file = unsafe { fs::File::from_raw_fd(fds[1]) };
    let observer = unsafe { fs::File::from_raw_fd(observer_fd) };

    let initial_flags = fd_flags(observer.as_raw_fd()).unwrap();
    assert_eq!(initial_flags & libc::O_NONBLOCK, 0, "fresh OS pipe starts blocking");

    let mut input = ClientInput::from_fd(read_file).unwrap();
    assert_ne!(
        fd_flags(observer.as_raw_fd()).unwrap() & libc::O_NONBLOCK,
        0,
        "ClientInput must set O_NONBLOCK while registered with AsyncFd"
    );

    // (a) With the write end open and silent, polling ClientInput must return Pending
    // so tokio::select! timers and run_client_at deadlines complete promptly without
    // blocking the current-thread Tokio runtime.
    let mut scratch = [0u8; 16];
    let timed_out = tokio::select! {
        biased;
        read = input.read(&mut scratch) => panic!("silent open pipe must not produce {read:?}"),
        _ = tokio::time::sleep(Duration::from_millis(30)) => true,
    };
    assert!(timed_out);

    let deadline_result = timeout(
        Duration::from_secs(2),
        run_client_at(
            || Err(io::ErrorKind::NotFound.into()),
            "fixture-key",
            &mut input,
            io::sink(),
            Duration::from_millis(50),
        ),
    )
    .await
    .expect("run_client_at must honor its deadline while pipe stdin is silent");
    assert_eq!(deadline_result, Err(NO_WORKSPACE.into()));

    // (b) Subsequent bytes written to the pipe are read cleanly through EOF.
    write_file.write_all(b"first line\n").unwrap();
    let mut reader = BufReader::new(&mut input);
    let mut line = String::new();
    let n = timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .expect("first line should arrive promptly")
        .unwrap();
    assert_eq!(n, "first line\n".len());
    assert_eq!(line, "first line\n");

    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(25));
        write_file.write_all(b"second chunk").unwrap();
        drop(write_file);
    });
    let mut rest = Vec::new();
    timeout(Duration::from_secs(2), reader.read_to_end(&mut rest))
        .await
        .expect("pipe should read cleanly through EOF")
        .unwrap();
    writer.join().unwrap();
    assert_eq!(rest, b"second chunk");

    // (c) Dropping ClientInput restores the original fd flags before closing the fd.
    drop(reader);
    drop(input);
    assert_eq!(
        fd_flags(observer.as_raw_fd()).unwrap(),
        initial_flags,
        "ClientInput drop must restore original fd status flags"
    );

    // Regular files fall back on EPERM (Linux) with immediate flag restoration and
    // restore flags on drop everywhere while reading cleanly through EOF.
    let mut regular = tempfile::tempfile().unwrap();
    regular.write_all(b"regular payload\n").unwrap();
    regular.seek(io::SeekFrom::Start(0)).unwrap();
    let regular_flags = fd_flags(regular.as_raw_fd()).unwrap();
    assert_eq!(regular_flags & libc::O_NONBLOCK, 0);
    let mut regular_input = ClientInput::from_fd(regular.try_clone().unwrap()).unwrap();
    #[cfg(target_os = "linux")]
    assert_eq!(
        fd_flags(regular.as_raw_fd()).unwrap(),
        regular_flags,
        "EPERM fallback on regular files must restore original flags immediately"
    );
    let mut payload = Vec::new();
    regular_input.read_to_end(&mut payload).await.unwrap();
    assert_eq!(payload, b"regular payload\n");
    drop(regular_input);
    assert_eq!(fd_flags(regular.as_raw_fd()).unwrap(), regular_flags);
}

fn hand_to_person_call(id: u64, reason: Option<&str>, tab_index: Option<u64>) -> Value {
    let mut args = serde_json::Map::new();
    if let Some(reason) = reason {
        args.insert("reason".into(), json!(reason));
    }
    if let Some(tab_index) = tab_index {
        args.insert("tab_index".into(), json!(tab_index));
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": HAND_TO_PERSON,
            "arguments": Value::Object(args)
        }
    })
}

fn tabs_call(id: u64, action: &str, index: Option<u64>) -> Value {
    let mut args = serde_json::Map::new();
    args.insert("action".into(), json!(action));
    if let Some(index) = index {
        args.insert("index".into(), json!(index));
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": "browser_tabs",
            "arguments": Value::Object(args)
        }
    })
}

#[tokio::test]
async fn operator_handoff_survives_idle_sweep_and_new_mission_and_reports_chrome_loss() {
    let bot = "operator-6436";
    let r = rig(bot).await;
    let listing = "### Open tabs\n- 0: [](about:blank)\n- 1: [Docs](https://example.org/)\n- 2: (current) [App Store Connect](https://appstoreconnect.apple.com/)";
    *r.tabs.lock().unwrap() = Some(listing.into());
    let mut first = r.open().await;
    first.start().await;
    first.send(tabs_call(2, "list", None)).await;
    assert_eq!(text_of(&first.recv().await), listing);
    first.send(hand_to_person_call(3, Some("App Store Connect"), Some(2))).await;
    let ack: Value = serde_json::from_str(text_of(&first.recv().await)).unwrap();
    assert_eq!(ack["waiting_for_person"], true);
    assert_eq!(ack["watching"], false, "no CDP probe available");
    let original = cleanup::handoff(&r.data(), bot).unwrap().unwrap();
    assert_eq!(original.tab_index, Some(2));
    drop(first);
    r.wait_closed(2).await; // readiness knock plus first mission's MCP connection
    tokio::time::pause();
    tokio::time::advance(IDLE + Duration::from_secs(60)).await;
    tokio::time::resume();
    r.boxes.sweep(&r.data()).await;
    assert_eq!(cleanup::handoff(&r.data(), bot).unwrap().as_ref(), Some(&original));
    assert!(r.boxes.running(bot).is_some());

    let mut next = r.open_as("ffeeddccbbaa99887766554433221100").await;
    next.start().await;
    next.send(tabs_call(2, "list", None)).await;
    assert_eq!(text_of(&next.recv().await), listing);
    assert_eq!(r.runs(bot), 1);

    // In-container Chrome can restart even though the same Docker pair is alive.
    *r.tabs.lock().unwrap() = Some("### Open tabs\n- 0: (current) [](about:blank)".into());
    next.send(tabs_call(3, "list", None)).await;
    let lost = next.recv().await;
    assert_eq!(lost["result"]["isError"], true, "{lost}");
    assert!(text_of(&lost).contains("Chrome may have restarted"));
    next.send(tabs_call(4, "new", None)).await;
    assert_eq!(next.recv().await["result"]["isError"], true);
    assert_eq!(cleanup::handoff(&r.data(), bot).unwrap(), Some(original));
    assert_eq!(r.runs(bot), 1);
}

#[tokio::test]
async fn handoff_published_during_dispatch_blocks_a_warm_mutation() {
    let bot = "relay-hand-race";
    let r = rig(bot).await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "warm")).await;
    assert_eq!(text_of(&c.recv().await), "warm");
    let before = r.seen();
    let reads = r.mode_reads();
    let guards = r.boxes.lock_lifecycle_and_bot(&r.data(), bot).await.unwrap();
    c.send(call(3, "browser_click", "late")).await;
    // The warm relay can read the original empty hold, but cannot write yet.
    assert!(timeout(Duration::from_millis(150), c.recv()).await.is_err());
    assert!(r.mode_reads() > reads);
    let (_, secrets) = r.boxes.running(bot).unwrap();
    cleanup::hold(&r.data(), bot, &crate::browser_box::WaitingForPerson {
        since_ms: crate::history::now(), handback_seq: 0, reason: None,
        tab_index: None, door_digest: secrets.digest(),
    }).unwrap();
    drop(guards);
    let reply = c.recv().await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(text_of(&reply).contains("waiting-for-person hold"), "{reply}");
    assert!(text_of(&reply).contains("person has not taken control"), "{reply}");
    assert_eq!(r.seen(), before);
}

#[tokio::test]
async fn handoff_releases_both_locks_before_the_watch_probe() {
    let bot = "relay-hand-probe";
    let r = rig(bot).await;
    let lock = r.boxes.start_lock(bot);
    let path = r.data().join("browser-box.lock");
    assert!(r.boxes.page_probe.set(Arc::new(move |_, _| {
        let file = fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        // A program that another test is just starting holds a copy of the guard for a moment.
        let until = std::time::Instant::now() + Duration::from_secs(2);
        while file.try_lock().is_err() {
            assert!(std::time::Instant::now() < until, "lifecycle guard held during CDP probe");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _held = lock.try_lock().expect("bot lock held during CDP probe");
        Ok(fake_page_tab("T1", "https://example.org/", "Example", None, None))
    })).is_ok());
    let mut c = r.open().await;
    c.start().await;
    c.send(hand_to_person_call(2, None, None)).await;
    let ack: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(ack["watching"], true);
    r.boxes.cancel_page_watch(bot);
}

#[tokio::test]
async fn a_reply_allows_the_next_tool_notification_through_a_live_connection() {
    let bot = "relay-hand-notify";
    let r = rig(bot).await;
    r.boxes.set_asked(Arc::new(|_, _| ("Operator".into(), true)));
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "warm")).await;
    assert_eq!(text_of(&c.recv().await), "warm");
    c.send(hand_to_person_call(3, None, None)).await;
    assert!(c.recv().await["result"].get("isError").is_none());
    c.send(json!({
        "jsonrpc": "2.0", "method": "tools/call",
        "params": {"name": "browser_navigate", "arguments": {"text": "resumed"}}
    })).await;
    // The ping response proves the fake box has processed all preceding messages.
    c.send(json!({"jsonrpc":"2.0","id":4,"method":"ping"})).await;
    assert_eq!(c.recv().await["id"], 4);
    assert_eq!(r.seen().iter().filter(|m| m.as_str() == "tools/call").count(), 2);
    assert!(cleanup::handoff(&r.data(), bot).unwrap().is_none());
}

#[tokio::test]
async fn failed_hold_release_keeps_the_person_in_control() {
    let bot = "relay-hand-failed-release";
    let r = rig(bot).await;
    r.boxes.set_asked(Arc::new(|_, _| ("Operator".into(), true)));
    let mut c = r.open().await;
    c.start().await;
    c.send(hand_to_person_call(2, None, None)).await;
    assert!(c.recv().await["result"].get("isError").is_none());
    let key = crate::desktop::Screen::Box { bot: bot.into() }.key();
    let _control = crate::desktop::acquire(key.clone()).unwrap();
    rusqlite::Connection::open(r.data().join("workspace.sqlite3")).unwrap()
        .execute_batch("CREATE TRIGGER reject_release BEFORE DELETE ON browser_box_handoff
                        BEGIN SELECT RAISE(ABORT, 'release rejected'); END;").unwrap();
    c.send(call(3, TAKE_BACK, "")).await;
    let denied = c.recv().await;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert!(text_of(&denied).contains("release rejected"), "{denied}");
    assert!(crate::desktop::controlled(&key));
    assert!(cleanup::handoff(&r.data(), bot).unwrap().is_some());
}

#[tokio::test]
async fn hand_to_person_locks_mutations_and_tab_switches_while_allowing_tabs_list() {
    let r = rig("relay-hand-lock").await;
    r.boxes
        .set_asked(Arc::new(|_, _| ("Operator".into(), false)));
    let mut c1 = r.open().await;
    c1.start().await;

    // Cold tools/list advertises browser_hand_to_person.
    c1.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let cold = c1.recv().await;
    let cold_names: Vec<&str> = cold["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(cold_names.contains(&HAND_TO_PERSON), "{cold_names:?}");

    // Warm up the box so an upstream CDP connection is open.
    c1.send(call(3, "browser_navigate", "login-page")).await;
    assert_eq!(text_of(&c1.recv().await), "login-page");
    // Live tools/list also includes browser_hand_to_person.
    c1.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/list"})).await;
    let live = c1.recv().await;
    assert!(
        live["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == HAND_TO_PERSON),
        "{live}"
    );
    let closed_before = r.closed();
    let calls_before = r.seen().iter().filter(|m| *m == "tools/call").count();

    // Hand Browser Box to the person with reason + tab_index.
    c1.send(hand_to_person_call(5, Some("2FA verification"), Some(2)))
        .await;
    let handed = c1.recv().await;
    assert_eq!(handed["id"], 5);
    assert!(handed["result"].get("isError").is_none(), "{handed}");
    let body: Value = serde_json::from_str(text_of(&handed)).unwrap();
    assert_eq!(body["waiting_for_person"], true);
    assert_eq!(body["reason"], "2FA verification");
    assert_eq!(body["tab_index"], 2);
    assert!(body["since_ms"].as_i64().is_some(), "{body}");
    assert_eq!(
        body["expires_at_ms"].as_i64(),
        Some(body["since_ms"].as_i64().unwrap() + crate::browser_box::WAITING_FOR_PERSON_TTL_MS),
        "{body}"
    );
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("held for the person for 2FA verification on tab 2"),
        "{body}"
    );
    // Soft lock must NOT detach the upstream CDP connection prematurely.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(r.closed(), closed_before, "hand_to_person must not detach CDP");

    // Second relay session (e.g. incoming inter-bot task or helper) sees the same soft lock.
    let mut c2 = r.open().await;
    c2.start().await;

    let expected_err = "Browser Box has a waiting-for-person hold (set <1m ago, expires in 15m; person has not taken control) for 2FA verification on tab 2; defer other browser tasks until they reply, hand it back, or the hold expires.";
    for (id, msg) in [
        (10, tabs_call(10, "select", Some(0))),
        (11, tabs_call(11, "new", None)),
        (12, tabs_call(12, "close", Some(2))),
        (13, call(13, "browser_navigate", "https://other.example")),
        (14, call(14, "browser_navigate_back", "")),
        (15, call(15, "browser_click", "btn")),
        (16, call(16, "browser_type", "hi")),
        (17, call(17, "browser_fill_form", "x")),
        (18, call(18, "browser_press_key", "Enter")),
        (19, call(19, "browser_select_option", "a")),
        (20, call(20, "browser_file_upload", "/files/a.pdf")),
        (21, call(21, "browser_drag", "x")),
        (22, call(22, "browser_handle_dialog", "ok")),
        (23, call(23, "browser_evaluate", "1+1")),
        (24, call(24, "browser_resize", "800")),
    ] {
        c2.send(msg).await;
        let reply = c2.recv().await;
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"]["isError"], true, "id={id}: {reply}");
        assert_eq!(text_of(&reply), expected_err, "id={id}: {reply}");
    }
    assert_eq!(
        r.seen().iter().filter(|m| *m == "tools/call").count(),
        calls_before,
        "refused calls must never reach the box"
    );

    // Read-only inspection tools (tabs list, snapshot, screenshot, find) remain allowed while
    // WaitingForPerson is unowned (NOT in Take Control).
    c2.send(tabs_call(30, "list", None)).await;
    let listed_tabs = c2.recv().await;
    assert_eq!(listed_tabs["id"], 30);
    assert!(listed_tabs["result"].get("isError").is_none(), "{listed_tabs}");
    assert_eq!(text_of(&listed_tabs), "tabs:list");

    for (id, tool, arg) in [
        (31, "browser_snapshot", "snap-ok"),
        (32, "browser_take_screenshot", "shot-ok"),
        (33, "browser_find", "find-ok"),
    ] {
        c2.send(call(id, tool, arg)).await;
        let reply = c2.recv().await;
        assert_eq!(reply["id"], id);
        assert!(reply["result"].get("isError").is_none(), "id={id} {tool}: {reply}");
        assert_eq!(text_of(&reply), arg);
    }

    // While live Take Control IS active, BOTH read-only inspection (browser_snapshot / screenshot / find)
    // and mutating tools (browser_click) MUST be strictly refused with PAUSED!
    let tc_key = crate::desktop::Screen::Box {
        bot: "relay-hand-lock".into(),
    }
    .key();
    let held_tc = crate::desktop::acquire(tc_key).unwrap();
    for (id, tool, arg) in [
        (34, "browser_snapshot", "blocked-tc"),
        (35, "browser_take_screenshot", "blocked-tc"),
        (36, "browser_find", "blocked-tc"),
        (37, "browser_click", "blocked-tc"),
    ] {
        c2.send(call(id, tool, arg)).await;
        let reply = c2.recv().await;
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"]["isError"], true, "tc id={id} {tool}: {reply}");
        assert_eq!(text_of(&reply), PAUSED);
    }
    drop(held_tc);
    // Re-set the waiting hold after releasing Take Control (handback cleared the previous hold).
    c1.send(hand_to_person_call(38, Some("2FA verification"), Some(2)))
        .await;
    assert!(c1.recv().await["result"].get("isError").is_none());

    // Graceful error formatting when reason and/or tab_index are omitted (and re-calling updates the lock).
    for (id, reason, tab, expected) in [
        (
            40,
            Some("CAPTCHA"),
            None,
            "Browser Box has a waiting-for-person hold (set <1m ago, expires in 15m; person has not taken control) for CAPTCHA; defer other browser tasks until they reply, hand it back, or the hold expires.",
        ),
        (
            42,
            None,
            Some(3),
            "Browser Box has a waiting-for-person hold (set <1m ago, expires in 15m; person has not taken control) on tab 3; defer other browser tasks until they reply, hand it back, or the hold expires.",
        ),
        (
            44,
            None,
            None,
            "Browser Box has a waiting-for-person hold (set <1m ago, expires in 15m; person has not taken control); defer other browser tasks until they reply, hand it back, or the hold expires.",
        ),
    ] {
        c1.send(hand_to_person_call(id, reason, tab)).await;
        let ack = c1.recv().await;
        assert!(ack["result"].get("isError").is_none(), "{ack}");
        c2.send(call(id + 1, "browser_navigate", "x")).await;
        let refused = c2.recv().await;
        assert_eq!(refused["result"]["isError"], true, "{refused}");
        assert_eq!(text_of(&refused), expected);
    }

    // Invalid argument types return clear tool errors.
    c1.send(json!({
        "jsonrpc": "2.0",
        "id": 50,
        "method": "tools/call",
        "params": {"name": HAND_TO_PERSON, "arguments": {"tab_index": -1}}
    }))
    .await;
    let bad_tab = c1.recv().await;
    assert_eq!(bad_tab["result"]["isError"], true, "{bad_tab}");
    assert!(text_of(&bad_tab).contains("non-negative integer"), "{bad_tab}");

    c1.send(json!({
        "jsonrpc": "2.0",
        "id": 51,
        "method": "tools/call",
        "params": {"name": HAND_TO_PERSON, "arguments": {"reason": 123}}
    }))
    .await;
    let bad_reason = c1.recv().await;
    assert_eq!(bad_reason["result"]["isError"], true, "{bad_reason}");
    assert!(text_of(&bad_reason).contains("must be a string"), "{bad_reason}");
}

fn queue_older_chat(history: &crate::History, id: &str) -> i64 {
    let task = crate::bot_messages::admit(history, id, serde_json::from_value(json!({
        "text":"continue", "client_message_id":"older", "requested_template":"codex"
    })).unwrap(), &[]).unwrap();
    // Keep the send strictly before the next browser action even on a fast clock.
    let created = crate::history::now() - 1000;
    assert_eq!(history.db().unwrap().execute(
        "UPDATE person_pending SET created_at_ms=?1 WHERE task=?2 AND state='pending'",
        rusqlite::params![created, task],
    ).unwrap(), 1);
    created
}

#[tokio::test]
async fn chat_delivered_after_take_control_cannot_override_it() {
    use crate::{bots, browser_box, desktop};

    let name = "ChatControl";
    let id = "chatcontrol-id";
    let (_scratch, history) = bots::testing::journal(&[name]);
    let bot = bots::testing::bot(&history, name);
    let r = rig(id).await;
    r.boxes.set_asked(browser_box::asked(history.clone()));
    let mut c = r.open().await;
    c.start().await;
    let created = queue_older_chat(&history, id);
    let key = desktop::Screen::Box { bot: id.into() }.key();
    let _held = desktop::acquire(key.clone()).unwrap();
    let since = desktop::controlled_since(&key).unwrap();
    assert!(created < since);

    bots::desk::deliver_test_chat(&history, name).await;
    assert_eq!(browser_box::PERSON_WROTE.lock().unwrap().get(&bot.agent_name), Some(&created));
    c.send(call(2, TAKE_BACK, "blocked")).await;
    assert_eq!(text_of(&c.recv().await), PAUSED);
    assert_eq!(desktop::controlled_since(&key), Some(since));
}

#[tokio::test]
async fn hand_to_person_stays_locked_when_older_queued_chat_is_delivered() {
    use crate::{bots, browser_box};

    let name = "ChatOlder";
    let id = "chatolder-id";
    let (_scratch, history) = bots::testing::journal(&[name]);
    let r = rig(id).await;
    r.boxes.set_asked(browser_box::asked(history.clone()));
    let mut c = r.open().await;
    c.start().await;
    let created = queue_older_chat(&history, id);
    c.send(hand_to_person_call(2, Some("login"), None)).await;
    let ack: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(ack["waiting_for_person"], true);
    let hold = cleanup::handoff(&r.data(), id).unwrap().unwrap();
    assert!(created < hold.since_ms);

    bots::desk::deliver_test_chat(&history, name).await;
    c.send(call(3, "browser_type", "blocked")).await;
    assert_eq!(text_of(&c.recv().await), waiting_for_person_error(&hold, crate::history::now()));
    assert_eq!(cleanup::handoff(&r.data(), id).unwrap(), Some(hold));
}

#[tokio::test]
async fn hand_to_person_resumes_only_after_desk_delivers_chat() {
    use crate::{bot_messages, bots, browser_box};

    for (name, id, tool) in [
        ("ChatClick", "chatclick-id", "browser_click"),
        ("ChatType", "chattype-id", "browser_type"),
    ] {
        let (_scratch, history) = bots::testing::journal(&[name]);
        let bot = bots::testing::bot(&history, name);
        let r = rig(id).await;
        let asked = browser_box::asked(history.clone());
        r.boxes.set_asked(asked.clone());
        let mut c = r.open().await;
        c.start().await;
        c.send(hand_to_person_call(2, Some("login"), None)).await;
        assert!(c.recv().await["result"].get("isError").is_none());
        let hold = cleanup::handoff(&r.data(), id).unwrap().unwrap();

        let submit = |key: &str| bot_messages::admit(&history, id, serde_json::from_value(json!({
            "text":"done", "client_message_id":key, "requested_template":"codex"
        })).unwrap(), &[]).unwrap();
        let cancelled = submit("cancel");
        assert!(bot_messages::cancel_pending(&history, id, cancelled).unwrap());
        history.db().unwrap().execute(
            "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,typed_ms,give_up_ms)
             VALUES(?1,'message','From another bot','typed',?2,?2,?2)",
            rusqlite::params![id, crate::history::now()],
        ).unwrap();
        let task = submit("reply");
        c.send(call(3, tool, "blocked")).await;
        let denied = c.recv().await;
        assert_eq!(text_of(&denied), waiting_for_person_error(&hold, crate::history::now()));
        assert_eq!(cleanup::handoff(&r.data(), id).unwrap().as_ref(), Some(&hold));

        bots::desk::deliver_test_chat(&history, name).await;
        // After restart, SQLite must use the same inclusive send-time cutoff.
        let cached = browser_box::PERSON_WROTE.lock().unwrap().remove(&bot.agent_name).unwrap();
        let created: i64 = history.db().unwrap().query_row(
            "SELECT created_at_ms FROM person_pending WHERE task=?1 AND state='delivered'",
            [task], |row| row.get(0),
        ).unwrap();
        assert_eq!(cached, created);
        assert!(created >= hold.since_ms);
        assert!(asked(id, created).1);
        assert!(!asked(id, created + 1).1);

        c.send(call(4, tool, "resumed")).await;
        let reply = c.recv().await;
        assert!(reply["result"].get("isError").is_none(), "{reply}");
        assert_eq!(text_of(&reply), if tool == TAKE_BACK { WAITING_CLEARED } else { "resumed" });
        assert!(cleanup::handoff(&r.data(), id).unwrap().is_none());
    }
}

#[tokio::test]
async fn hand_to_person_cannot_be_bypassed_prematurely_and_clears_on_person_reply() {
    let r = rig("relay-hand-reply").await;
    let replied_at = Arc::new(std::sync::atomic::AtomicI64::new(0));
    {
        let replied_at = replied_at.clone();
        r.boxes.set_asked(Arc::new(move |_, since_ms| {
            let at = replied_at.load(std::sync::atomic::Ordering::SeqCst);
            ("Operator".into(), at > 0 && at >= since_ms)
        }));
    }
    let mut c = r.open().await;
    c.start().await;

    // Set the soft lock.
    c.send(hand_to_person_call(2, Some("login"), Some(0))).await;
    let ack = c.recv().await;
    assert!(ack["result"].get("isError").is_none(), "{ack}");

    let expected_err = "Browser Box has a waiting-for-person hold (set <1m ago, expires in 15m; person has not taken control) for login on tab 0; defer other browser tasks until they reply, hand it back, or the hold expires.";

    // An id-less mutating tool notification is dropped and never reaches the box.
    c.send(json!({
        "jsonrpc": "2.0",
        "method": "tools/call",
        "params": {"name": "browser_navigate", "arguments": {"text": "sneaky"}}
    }))
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!r.seen().contains(&"tools/call".to_string()));

    // A stale message from BEFORE `since` must not clear the lock.
    replied_at.store(1, std::sync::atomic::Ordering::SeqCst);
    c.send(call(4, "browser_navigate", "still-locked")).await;
    let still = c.recv().await;
    assert_eq!(still["result"]["isError"], true, "{still}");
    assert_eq!(text_of(&still), expected_err);

    // Person replies after `since`: lock auto-clears on the next mutating call.
    replied_at.store(crate::history::now() + 1000, std::sync::atomic::Ordering::SeqCst);
    c.send(call(5, "browser_navigate", "resumed")).await;
    let ok = c.recv().await;
    assert!(ok["result"].get("isError").is_none(), "{ok}");
    assert_eq!(text_of(&ok), "resumed");

    c.send(tabs_call(6, "select", Some(1))).await;
    let tab_ok = c.recv().await;
    assert!(tab_ok["result"].get("isError").is_none(), "{tab_ok}");
    assert_eq!(text_of(&tab_ok), "tabs:select");

    // Re-arm lock, then verify browser_take_back succeeds once the person has replied.
    replied_at.store(0, std::sync::atomic::Ordering::SeqCst);
    c.send(hand_to_person_call(7, Some("2FA"), None)).await;
    assert!(c.recv().await["result"].get("isError").is_none());

    // A local take-back produces no upstream activity to reset the idle clock.
    tokio::time::pause();
    tokio::time::advance(IDLE + Duration::from_secs(60)).await;
    tokio::time::resume();
    replied_at.store(crate::history::now() + 1000, std::sync::atomic::Ordering::SeqCst);
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "tools/call",
        "params": {"name": TAKE_BACK, "arguments": {}}
    }))
    .await;
    let took = c.recv().await;
    assert!(took["result"].get("isError").is_none(), "{took}");
    assert_eq!(text_of(&took), WAITING_CLEARED);
    r.boxes.sweep(&r.data()).await;
    assert_eq!(r.boxes.state(&r.data(), "relay-hand-reply"), "running");

    // Once cleared, another browser_take_back reports NOT_TAKEN.
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "tools/call",
        "params": {"name": TAKE_BACK, "arguments": {}}
    }))
    .await;
    assert_eq!(text_of(&c.recv().await), NOT_TAKEN);
}

#[tokio::test]
async fn hand_to_person_auto_clears_after_take_control_hand_back_preserving_cdp_detach() {
    let r = rig("relay-hand-takecontrol").await;
    r.boxes
        .set_asked(Arc::new(|_, _| ("Operator".into(), false)));
    let key = crate::desktop::Screen::Box {
        bot: "relay-hand-takecontrol".into(),
    }
    .key();
    let mut c = r.open().await;
    c.start().await;

    // An earlier Take Control -> hand-back BEFORE hand_to_person must NOT falsely clear a later lock.
    let earlier = crate::desktop::acquire(key.clone()).unwrap();
    drop(earlier);

    // Open upstream connection.
    c.send(call(2, "browser_navigate", "before-hand")).await;
    assert_eq!(text_of(&c.recv().await), "before-hand");
    let closed_base = r.closed();

    // Hand to person: lock is active, CDP stays attached, browser_tabs(list) works, navigate refused.
    c.send(hand_to_person_call(3, Some("CAPTCHA"), Some(1))).await;
    assert!(c.recv().await["result"].get("isError").is_none());
    assert_eq!(r.closed(), closed_base, "soft lock must not detach CDP");

    c.send(call(4, "browser_navigate", "blocked")).await;
    let blocked = c.recv().await;
    assert_eq!(blocked["result"]["isError"], true, "{blocked}");
    assert_eq!(
        text_of(&blocked),
        "Browser Box has a waiting-for-person hold (set <1m ago, expires in 15m; person has not taken control) for CAPTCHA on tab 1; defer other browser tasks until they reply, hand it back, or the hold expires."
    );

    c.send(tabs_call(5, "list", None)).await;
    assert_eq!(text_of(&c.recv().await), "tabs:list");

    // Person clicks Take Control: existing let_go_while_taken() detaches CDP and take_over() takes precedence.
    let held = crate::desktop::acquire(key.clone()).unwrap();
    r.wait_closed(closed_base + 1).await;

    // While Take Control is active, even browser_tabs(list) gets PAUSED (no DevTools attach during Take Control).
    c.send(tabs_call(6, "list", None)).await;
    let during_tc = c.recv().await;
    assert_eq!(during_tc["result"]["isError"], true, "{during_tc}");
    assert_eq!(text_of(&during_tc), PAUSED);

    c.send(call(7, "browser_navigate", "during-tc")).await;
    assert_eq!(text_of(&c.recv().await), PAUSED);

    // Person finishes and hands control back (no chat message sent).
    drop(held);

    // The first list releases the hold, so a blank page is a legitimate result.
    let blank = "### Open tabs\n- 0: (current) [](about:blank)";
    *r.tabs.lock().unwrap() = Some(blank.into());
    c.send(tabs_call(10, "list", None)).await;
    assert_eq!(text_of(&c.recv().await), blank);

    // Subsequent navigate and tab select proceed cleanly.
    c.send(call(8, "browser_navigate", "after-handback")).await;
    let after = c.recv().await;
    assert_eq!(after["id"], 8);
    assert!(after["result"].get("isError").is_none(), "{after}");
    assert_eq!(text_of(&after), "after-handback");

    c.send(tabs_call(9, "select", Some(1))).await;
    let selected = c.recv().await;
    assert_eq!(selected["id"], 9);
    assert!(selected["result"].get("isError").is_none(), "{selected}");
    assert_eq!(text_of(&selected), "tabs:select");
    assert_eq!(r.runs("relay-hand-takecontrol"), 1);
}

#[tokio::test]
async fn hand_to_person_clears_on_box_stop_and_is_refused_in_chrome_mode() {
    let r = rig("relay-hand-stop").await;
    r.boxes
        .set_asked(Arc::new(|_, _| ("Operator".into(), false)));
    let mut c = r.open().await;
    c.start().await;

    // Start box and set waiting-for-person lock.
    c.send(call(2, "browser_navigate", "start")).await;
    assert_eq!(text_of(&c.recv().await), "start");
    c.send(hand_to_person_call(3, Some("login"), None)).await;
    assert!(c.recv().await["result"].get("isError").is_none());

    c.send(call(4, "browser_navigate", "locked")).await;
    assert_eq!(c.recv().await["result"]["isError"], true);

    // Stopping the Browser Box clears the soft lock cleanly.
    r.boxes.stop(&r.data(), "relay-hand-stop", false).await.unwrap();
    r.kill.send_modify(|n| *n += 1);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(cleanup::handoff(&r.data(), "relay-hand-stop").unwrap().is_none());

    c.send(call(5, "browser_navigate", "fresh-box")).await;
    let fresh = c.recv().await;
    assert_eq!(fresh["id"], 5);
    assert!(fresh["result"].get("isError").is_none(), "{fresh}");
    assert_eq!(text_of(&fresh), "fresh-box");

    // In Chrome mode, browser_hand_to_person is refused cleanly without starting Chrome tool.
    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    c.send(hand_to_person_call(6, Some("2FA"), None)).await;
    assert_eq!(
        c.recv().await,
        tool_error(&json!(6), NO_HAND_TO_PERSON_CHROME)
    );
    assert_eq!(r.chrome_spawns(), 0);
}

#[test]
fn waiting_for_person_error_reports_age_remaining_and_soft_hold_state() {
    let base = 1_700_000_000_000_i64;
    let wait = crate::browser_box::WaitingForPerson {
        since_ms: base,
        handback_seq: 0,
        reason: Some("Cloudflare check".into()),
        tab_index: Some(1),
        door_digest: vec![0; 32],
    };
    let fresh = waiting_for_person_error(&wait, base + 10_000);
    assert_eq!(
        fresh,
        "Browser Box has a waiting-for-person hold (set <1m ago, expires in 15m; person has not taken control) for Cloudflare check on tab 1; defer other browser tasks until they reply, hand it back, or the hold expires."
    );
    let mid = waiting_for_person_error(&wait, base + 5 * 60_000);
    assert_eq!(
        mid,
        "Browser Box has a waiting-for-person hold (set 5m ago, expires in 10m; person has not taken control) for Cloudflare check on tab 1; defer other browser tasks until they reply, hand it back, or the hold expires."
    );
    let almost = waiting_for_person_error(&wait, base + 14 * 60_000 + 30_000);
    assert_eq!(
        almost,
        "Browser Box has a waiting-for-person hold (set 14m ago, expires in <1m; person has not taken control) for Cloudflare check on tab 1; defer other browser tasks until they reply, hand it back, or the hold expires."
    );
}

#[tokio::test]
async fn expired_handoff_auto_releases_on_next_tool_call_when_not_in_take_control() {
    let bot = "relay-hand-ttl-expire";
    let r = rig(bot).await;
    r.boxes
        .set_asked(Arc::new(|_, _| ("Operator".into(), false)));
    assert!(r.boxes.page_probe.set(Arc::new(|_, _| {
        Ok(fake_page_tab("T1", "https://example.org/2fa", "2FA", None, None))
    })).is_ok());

    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "start")).await;
    assert_eq!(text_of(&c.recv().await), "start");

    // Fresh handoff (< 15m) still blocks mutating tools.
    c.send(hand_to_person_call(3, Some("Shopify 2FA"), Some(1))).await;
    let ack: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(ack["waiting_for_person"], true);
    assert_eq!(ack["watching"], true);
    assert!(r.boxes.has_page_watch(bot));

    c.send(call(4, "browser_navigate", "blocked-fresh")).await;
    let blocked = c.recv().await;
    assert_eq!(blocked["result"]["isError"], true, "{blocked}");
    assert!(text_of(&blocked).contains("person has not taken control"), "{blocked}");

    // Backdate the stored handoff to >= 15 minutes ago (simulating stale hold without Take Control).
    let expired_since = crate::history::now() - crate::browser_box::WAITING_FOR_PERSON_TTL_MS - 1_000;
    rusqlite::Connection::open(r.data().join("workspace.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE browser_box_handoff SET since_ms=?1 WHERE bot=?2",
            rusqlite::params![expired_since, bot],
        )
        .unwrap();

    // Next mutating tool call automatically releases the expired hold, cancels page watch, and succeeds.
    c.send(call(6, "browser_navigate", "after-ttl")).await;
    let ok = c.recv().await;
    assert!(ok["result"].get("isError").is_none(), "{ok}");
    assert_eq!(text_of(&ok), "after-ttl");
    assert!(cleanup::handoff(&r.data(), bot).unwrap().is_none());
    assert!(!r.boxes.has_page_watch(bot));

    // Re-arm and backdate again; browser_take_back also releases the expired hold cleanly.
    c.send(hand_to_person_call(7, Some("Stale hold"), None)).await;
    assert!(c.recv().await["result"].get("isError").is_none());
    assert!(r.boxes.has_page_watch(bot));
    rusqlite::Connection::open(r.data().join("workspace.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE browser_box_handoff SET since_ms=?1 WHERE bot=?2",
            rusqlite::params![expired_since, bot],
        )
        .unwrap();
    c.send(call(8, TAKE_BACK, "")).await;
    let cleared = c.recv().await;
    assert!(cleared["result"].get("isError").is_none(), "{cleared}");
    assert_eq!(text_of(&cleared), WAITING_CLEARED);
    assert!(cleanup::handoff(&r.data(), bot).unwrap().is_none());
    assert!(!r.boxes.has_page_watch(bot));
}

#[tokio::test]
async fn expired_handoff_does_not_release_while_person_holds_take_control() {
    let bot = "relay-hand-ttl-tc";
    let r = rig(bot).await;
    r.boxes
        .set_asked(Arc::new(|_, _| ("Operator".into(), false)));
    let key = crate::desktop::Screen::Box { bot: bot.into() }.key();

    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "start")).await;
    assert_eq!(text_of(&c.recv().await), "start");

    c.send(hand_to_person_call(3, Some("Long login"), Some(0))).await;
    assert!(c.recv().await["result"].get("isError").is_none());

    // Person clicks Take Control and stays in control past the 15-minute soft-hold TTL.
    let held = crate::desktop::acquire(key.clone()).unwrap();
    let expired_since = crate::history::now() - crate::browser_box::WAITING_FOR_PERSON_TTL_MS - 60_000;
    rusqlite::Connection::open(r.data().join("workspace.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE browser_box_handoff SET since_ms=?1 WHERE bot=?2",
            rusqlite::params![expired_since, bot],
        )
        .unwrap();

    // Mutating calls and browser_take_back MUST remain blocked with PAUSED and keep the hold row intact.
    c.send(call(4, "browser_navigate", "blocked-tc")).await;
    let nav_reply = c.recv().await;
    assert_eq!(nav_reply["result"]["isError"], true, "{nav_reply}");
    assert_eq!(text_of(&nav_reply), PAUSED);
    assert!(crate::desktop::controlled(&key));
    assert!(cleanup::handoff(&r.data(), bot).unwrap().is_some());

    c.send(call(5, TAKE_BACK, "")).await;
    let tb_reply = c.recv().await;
    assert_eq!(tb_reply["result"]["isError"], true, "{tb_reply}");
    assert_eq!(text_of(&tb_reply), PAUSED);
    assert!(crate::desktop::controlled(&key));
    assert!(cleanup::handoff(&r.data(), bot).unwrap().is_some());

    // Once the person hands back control, the next call releases the hold and proceeds.
    drop(held);
    c.send(call(6, "browser_navigate", "after-handback")).await;
    let resumed = c.recv().await;
    assert!(resumed["result"].get("isError").is_none(), "{resumed}");
    assert_eq!(text_of(&resumed), "after-handback");
    assert!(cleanup::handoff(&r.data(), bot).unwrap().is_none());
}

#[tokio::test]
async fn take_back_releases_unowned_waiting_hold_but_blocks_live_take_control() {
    let bot = "relay-hand-take-back-unowned";
    let r = rig(bot).await;
    r.boxes
        .set_asked(Arc::new(|_, _| ("Operator".into(), false)));
    assert!(r.boxes.page_probe.set(Arc::new(|_, _| {
        Ok(fake_page_tab("T1", "https://example.org/2fa", "2FA", None, None))
    })).is_ok());
    let key = crate::desktop::Screen::Box { bot: bot.into() }.key();

    let mut c1 = r.open().await;
    c1.start().await;
    c1.send(call(2, "browser_navigate", "start")).await;
    assert_eq!(text_of(&c1.recv().await), "start");

    // 1. Fresh soft hold with NO live Take Control (controller is None):
    // mutating calls remain blocked, but browser_take_back releases the hold and cancels the watcher.
    c1.send(hand_to_person_call(3, Some("Unattended 2FA"), Some(0))).await;
    let ack: Value = serde_json::from_str(text_of(&c1.recv().await)).unwrap();
    assert_eq!(ack["waiting_for_person"], true);
    assert_eq!(ack["watching"], true);
    assert!(r.boxes.has_page_watch(bot));

    let mut c2 = r.open().await;
    c2.start().await;
    c2.send(call(4, "browser_navigate", "blocked-before-take-back")).await;
    let blocked = c2.recv().await;
    assert_eq!(blocked["result"]["isError"], true, "{blocked}");
    assert!(text_of(&blocked).contains("person has not taken control"), "{blocked}");

    c2.send(call(5, TAKE_BACK, "")).await;
    let cleared = c2.recv().await;
    assert!(cleared["result"].get("isError").is_none(), "{cleared}");
    assert_eq!(text_of(&cleared), WAITING_CLEARED);
    assert!(cleanup::handoff(&r.data(), bot).unwrap().is_none());
    assert!(!r.boxes.has_page_watch(bot));

    c2.send(call(6, "browser_navigate", "resumed-after-take-back")).await;
    let resumed = c2.recv().await;
    assert!(resumed["result"].get("isError").is_none(), "{resumed}");
    assert_eq!(text_of(&resumed), "resumed-after-take-back");

    // 2. Fresh soft hold WITH live Take Control (person actively controls the screen):
    // browser_take_back MUST remain blocked with PAUSED and preserve both control and hold row.
    c1.send(hand_to_person_call(7, Some("Active login"), Some(0))).await;
    assert!(c1.recv().await["result"].get("isError").is_none());
    let held = crate::desktop::acquire(key.clone()).unwrap();

    c2.send(call(8, TAKE_BACK, "")).await;
    let refused = c2.recv().await;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert_eq!(text_of(&refused), PAUSED);
    assert!(crate::desktop::controlled(&key));
    assert!(cleanup::handoff(&r.data(), bot).unwrap().is_some());

    drop(held);
}

fn watch_page_call(id: u64, args: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": WATCH_PAGE,
            "arguments": args
        }
    })
}

fn watch_cancel_call(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": WATCH_CANCEL,
            "arguments": {}
        }
    })
}

fn fake_page_tab(
    target_id: &str,
    url: &str,
    title: &str,
    text_appears_match: Option<bool>,
    text_gone_present: Option<bool>,
) -> crate::browser_box::keys::PageProbeOutcome {
    crate::browser_box::keys::PageProbeOutcome::Tab(crate::browser_box::keys::PageTabSnapshot {
        target_id: target_id.into(),
        url: url.into(),
        title: title.into(),
        ready_state: "complete".into(),
        time_origin: Some("1000".into()),
        text_appears_match,
        text_gone_present,
        content_hash: None,
        iframe_sig: None,
    })
}

fn fast_watch_timings() -> crate::browser_box::watch::WatchTimings {
    crate::browser_box::watch::WatchTimings {
        poll_interval: Duration::from_millis(20),
        settle_debounce: Duration::from_millis(30),
        max_settle_wait: Duration::from_millis(120),
    }
}

#[tokio::test]
async fn watch_page_tools_advertised_cold_and_warm_and_refused_in_chrome_mode() {
    let r = rig("relay-watch-tools").await;
    let mut c = r.open().await;
    c.start().await;

    // Cold tools/list advertises browser_watch_page, browser_watch_cancel, and watch_for_change on hand_to_person.
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let cold = c.recv().await;
    let cold_tools = cold["result"]["tools"].as_array().unwrap();
    assert_eq!(
        cold_tools.iter().filter(|t| t["name"] == WATCH_PAGE).count(),
        1,
        "{cold}"
    );
    let watch_tool = cold_tools.iter().find(|t| t["name"] == WATCH_PAGE).unwrap();
    assert_eq!(
        watch_tool["inputSchema"]["properties"]["on_reload"]["type"],
        "boolean"
    );
    assert_eq!(
        watch_tool["inputSchema"]["properties"]["on_dom_change"]["type"],
        "boolean"
    );
    assert_eq!(
        cold_tools.iter().filter(|t| t["name"] == WATCH_CANCEL).count(),
        1,
        "{cold}"
    );
    let hand_tool = cold_tools
        .iter()
        .find(|t| t["name"] == HAND_TO_PERSON)
        .unwrap();
    assert_eq!(
        hand_tool["inputSchema"]["properties"]["watch_for_change"]["type"],
        "boolean"
    );

    // Warm up the box and check live tools/list too.
    c.send(call(3, "browser_navigate", "https://example.com")).await;
    assert_eq!(text_of(&c.recv().await), "https://example.com");
    c.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/list"})).await;
    let warm = c.recv().await;
    let warm_tools = warm["result"]["tools"].as_array().unwrap();
    assert_eq!(
        warm_tools.iter().filter(|t| t["name"] == WATCH_PAGE).count(),
        1,
        "{warm}"
    );
    assert_eq!(
        warm_tools.iter().filter(|t| t["name"] == WATCH_CANCEL).count(),
        1,
        "{warm}"
    );

    // In Chrome mode, both watch tools are refused cleanly without spawning Chrome tool.
    r.set_mode(Mode::Chrome);
    let _chrome = r.chrome_connects();
    c.send(watch_page_call(5, json!({"reason": "2FA"}))).await;
    assert_eq!(c.recv().await, tool_error(&json!(5), NO_WATCH_CHROME));
    c.send(watch_cancel_call(6)).await;
    assert_eq!(c.recv().await, tool_error(&json!(6), NO_WATCH_CHROME));
    assert_eq!(r.chrome_spawns(), 0);
}

#[tokio::test]
async fn watch_page_wakes_once_with_redacted_url_and_cancels_on_subsequent_browser_call() {
    let r = rig("relay-watch-e2e").await;
    let _ = r.boxes.watch_timings.set(fast_watch_timings());
    crate::browser_box::secrets::remember(&r.data(), "relay-watch-e2e", ["TopSecretPwd42"]).unwrap();

    let page = Arc::new(StdMutex::new(fake_page_tab(
        "T1",
        "https://accounts.example.com/challenge?code=secret_code_1",
        "Approve on phone",
        None,
        Some(true),
    )));
    {
        let page = page.clone();
        let _ = r
            .boxes
            .page_probe
            .set(Arc::new(move |_, _| Ok(page.lock().unwrap().clone())));
    }
    let notices = Arc::new(StdMutex::new(Vec::<String>::new()));
    {
        let notices = notices.clone();
        r.boxes.set_notify(Arc::new(move |_, text| {
            notices.lock().unwrap().push(text.to_string());
            true
        }));
    }

    let mut c = r.open().await;
    c.start().await;

    // Timeout clamping + explicit predicates + sanitized baseline URL in arm response.
    c.send(watch_page_call(
        2,
        json!({
            "reason": "Konrad approving 2FA on phone — continue Stripe checkout TopSecretPwd42",
            "url_not_contains": "/challenge",
            "text_gone": "Approve on phone",
            "timeout_seconds": 5
        }),
    ))
    .await;
    let armed = c.recv().await;
    assert!(armed["result"].get("isError").is_none(), "{armed}");
    let body: Value = serde_json::from_str(text_of(&armed)).unwrap();
    assert_eq!(body["watching"], true);
    assert_eq!(body["mode"], "explicit");
    assert_eq!(body["on_reload"], false);
    assert_eq!(body["on_dom_change"], false);
    assert_eq!(body["timeout_seconds"], 15, "timeout clamped to minimum 15s");
    assert_eq!(body["baseline_url"], "https://accounts.example.com/challenge");
    assert!(!text_of(&armed).contains("secret_code_1"));
    assert!(r.boxes.has_page_watch("relay-watch-e2e"));

    // Read-only browser_tabs(list) preserves the active watch.
    c.send(tabs_call(3, "list", None)).await;
    assert_eq!(text_of(&c.recv().await), "tabs:list");
    assert!(r.boxes.has_page_watch("relay-watch-e2e"));

    // Simulate Konrad approving on phone -> page leaves /challenge and prompt disappears.
    *page.lock().unwrap() = fake_page_tab(
        "T1",
        "https://dashboard.stripe.com/payments?session_id=tok_super_secret",
        "Payments",
        None,
        Some(false),
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while notices.lock().unwrap().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "watch never woke bot");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let got = notices.lock().unwrap().clone();
    assert_eq!(got.len(), 1);
    assert!(got[0].starts_with("[From SwarmHub]"), "{got:?}");
    assert!(got[0].contains("https://dashboard.stripe.com/payments"), "{got:?}");
    assert!(!got[0].contains("tok_super_secret"), "{got:?}");
    assert!(!got[0].contains("TopSecretPwd42"), "{got:?}");
    assert!(got[0].contains("was NOT released"), "{got:?}");
    assert!(got[0].contains("browser_snapshot"), "{got:?}");
    assert!(got[0].contains("wait for the person's reply or handback"), "{got:?}");
    assert!(!r.boxes.has_page_watch("relay-watch-e2e"));

    // Arm another watch (timeout clamped to max 1800s), then cancel via normal browser_navigate call!
    c.send(watch_page_call(4, json!({"timeout_seconds": 99999}))).await;
    let armed2: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(armed2["timeout_seconds"], 1800);
    assert_eq!(armed2["on_reload"], true);
    assert_eq!(armed2["on_dom_change"], true);
    assert!(r.boxes.has_page_watch("relay-watch-e2e"));

    c.send(call(5, "browser_navigate", "https://next.example")).await;
    assert_eq!(text_of(&c.recv().await), "https://next.example");
    assert!(
        !r.boxes.has_page_watch("relay-watch-e2e"),
        "normal browser tool call must auto-cancel active watch"
    );

    // Explicit browser_watch_cancel reports cancelled=true when active, false when idle.
    c.send(watch_page_call(6, json!({}))).await;
    assert!(c.recv().await["result"].get("isError").is_none());
    c.send(watch_cancel_call(7)).await;
    let cancel1: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(cancel1["cancelled"], true);
    c.send(watch_cancel_call(8)).await;
    let cancel2: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(cancel2["cancelled"], false);

    // Invalid parameter types return clear tool errors.
    c.send(watch_page_call(9, json!({"timeout_seconds": -10}))).await;
    assert_eq!(c.recv().await["result"]["isError"], true);
    c.send(watch_page_call(10, json!({"notify_on_timeout": "yes"}))).await;
    assert_eq!(c.recv().await["result"]["isError"], true);
    c.send(watch_page_call(11, json!({"on_reload": "yes"}))).await;
    assert_eq!(c.recv().await["result"]["isError"], true);
    c.send(watch_page_call(12, json!({"on_dom_change": "yes"}))).await;
    assert_eq!(c.recv().await["result"]["isError"], true);
}

#[tokio::test]
async fn hand_to_person_auto_watch_wakes_without_releasing_hold_and_pauses_during_take_control() {
    let bot = "relay-hand-autowatch";
    let r = rig(bot).await;
    r.boxes
        .set_asked(Arc::new(|_, _| ("Operator".into(), false)));
    let _ = r.boxes.watch_timings.set(fast_watch_timings());
    let key = crate::desktop::Screen::Box { bot: bot.into() }.key();

    let page = Arc::new(StdMutex::new(fake_page_tab(
        "T1",
        "https://accounts.google.com/signin/v2/challenge/dp",
        "2-Step Verification",
        None,
        None,
    )));
    {
        let page = page.clone();
        let _ = r
            .boxes
            .page_probe
            .set(Arc::new(move |_, _| Ok(page.lock().unwrap().clone())));
    }
    let notices = Arc::new(StdMutex::new(Vec::<String>::new()));
    {
        let notices = notices.clone();
        r.boxes.set_notify(Arc::new(move |_, text| {
            notices.lock().unwrap().push(text.to_string());
            true
        }));
    }

    let mut c = r.open().await;
    c.start().await;

    // 1. Hand to person with default watch_for_change=true: phone approval transitions page ->
    //    automatically releases the matching WaitingForPerson hold and wakes bot to continue immediately.
    c.send(hand_to_person_call(2, Some("Approve Google prompt on phone"), Some(0)))
        .await;
    let handed: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(handed["waiting_for_person"], true);
    assert_eq!(handed["watching"], true);
    assert!(handed["watch_error"].is_null(), "{handed}");
    assert_eq!(
        handed["baseline_url"],
        "https://accounts.google.com/signin/v2/challenge/dp"
    );

    // Refused browser_navigate from another task while waiting MUST NOT cancel the active watch!
    c.send(call(3, "browser_navigate", "hijack")).await;
    assert_eq!(c.recv().await["result"]["isError"], true);
    assert!(r.boxes.has_page_watch(bot));

    // Read-only browser_snapshot works while waiting (without Take Control) and keeps the watch armed!
    c.send(call(31, "browser_snapshot", "peek-while-waiting")).await;
    let peek = c.recv().await;
    assert!(peek["result"].get("isError").is_none(), "{peek}");
    assert_eq!(text_of(&peek), "peek-while-waiting");
    assert!(r.boxes.has_page_watch(bot));

    // Konrad taps "Yes, it's me" on his phone (no Take Control clicked!) -> page redirects.
    *page.lock().unwrap() = fake_page_tab(
        "T1",
        "https://myaccount.google.com/?pli=1&authuser=0",
        "Google Account",
        None,
        None,
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while notices.lock().unwrap().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "auto-watch never woke bot");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        cleanup::handoff(&r.data(), bot).unwrap().is_none(),
        "positive transition must release scoped WaitingForPerson hold"
    );
    assert!(!r.boxes.has_page_watch(bot));
    let wake = notices.lock().unwrap().remove(0);
    assert!(wake.contains("https://myaccount.google.com/"), "{wake}");
    assert!(!wake.contains("pli=1"), "{wake}");
    assert!(wake.contains("Approve Google prompt on phone"), "{wake}");
    assert!(wake.contains("waiting-for-person hold has been released"), "{wake}");
    assert!(wake.contains("browser_snapshot"), "{wake}");

    // Hold was released, so both browser_snapshot and mutating calls succeed immediately!
    c.send(call(4, "browser_snapshot", "after-2fa")).await;
    let snap = c.recv().await;
    assert!(snap["result"].get("isError").is_none(), "{snap}");
    assert_eq!(text_of(&snap), "after-2fa");
    c.send(call(41, "browser_click", "continue-btn")).await;
    let clicked = c.recv().await;
    assert!(clicked["result"].get("isError").is_none(), "{clicked}");
    assert_eq!(text_of(&clicked), "continue-btn");

    // 2. Opt-out via watch_for_change: false arms no watcher.
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": HAND_TO_PERSON,
            "arguments": {"reason": "Manual form", "watch_for_change": false}
        }
    }))
    .await;
    let opt_out: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(opt_out["watching"], false);
    assert!(!r.boxes.has_page_watch(bot));

    // 3. Re-arm with watch_for_change=true, then person clicks Take Control:
    //    auto-watch MUST stay suppressed while person holds control and cancel on manual handback!
    *page.lock().unwrap() = fake_page_tab(
        "T1",
        "https://bank.example/login",
        "Bank Login",
        None,
        None,
    );
    c.send(hand_to_person_call(6, Some("Bank login"), None)).await;
    let rearmed: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(rearmed["watching"], true);

    let held = crate::desktop::acquire(key.clone()).unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    *page.lock().unwrap() = fake_page_tab(
        "T1",
        "https://bank.example/accounts",
        "Accounts",
        None,
        None,
    );
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(
        notices.lock().unwrap().is_empty(),
        "auto-watch MUST NOT wake bot while person holds Take Control"
    );
    assert!(
        cleanup::handoff(&r.data(), bot).unwrap().is_some(),
        "Take Control must preserve WaitingForPerson hold"
    );

    // Person finishes and hands back -> watch cancels cleanly without duplicate notice.
    drop(held);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while r.boxes.has_page_watch(bot) {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(notices.lock().unwrap().is_empty());

    // 4. Stopping Browser Box cancels any active watch cleanly.
    c.send(watch_page_call(7, json!({"reason": "waiting"}))).await;
    assert!(c.recv().await["result"].get("isError").is_none());
    assert!(r.boxes.has_page_watch(bot));
    r.boxes.stop(&r.data(), bot, false).await.unwrap();
    assert!(
        !r.boxes.has_page_watch(bot),
        "box stop must cancel active page watch"
    );
}

#[tokio::test]
async fn hand_to_person_retry_abort_clears_watch_error_and_never_clobbers_newer_handoff() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let bot = "relay-hand-retry-guard";
    let r = rig(bot).await;
    let _ = r.boxes.watch_timings.set(fast_watch_timings());
    let key = crate::desktop::Screen::Box { bot: bot.into() }.key();

    let human_replied = Arc::new(AtomicBool::new(false));
    {
        let human_replied = human_replied.clone();
        r.boxes.set_asked(Arc::new(move |_, _| {
            ("Operator".into(), human_replied.load(Ordering::SeqCst))
        }));
    }

    #[derive(Clone, Copy)]
    enum ProbeMode {
        FailOnceThenOk,
        AbortOnReplyDuringRetry,
        AbortOnTakeControlDuringRetry,
        SupersedeHandoffDuringRetry,
    }

    let mode = Arc::new(StdMutex::new(ProbeMode::FailOnceThenOk));
    let calls = Arc::new(AtomicUsize::new(0));
    let held_control: Arc<StdMutex<Option<crate::desktop::Control>>> =
        Arc::new(StdMutex::new(None));
    let newer_handoff_slot: Arc<StdMutex<Option<crate::browser_box::WaitingForPerson>>> =
        Arc::new(StdMutex::new(None));
    {
        let mode = mode.clone();
        let calls = calls.clone();
        let human_replied = human_replied.clone();
        let held_control = held_control.clone();
        let key = key.clone();
        let data = r.data();
        let newer_handoff_slot = newer_handoff_slot.clone();
        let _ = r.boxes.page_probe.set(Arc::new(move |_, _| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            let cur_mode = *mode.lock().unwrap();
            match cur_mode {
                ProbeMode::FailOnceThenOk => {
                    if n == 1 {
                        Err("transient CDP hiccup".into())
                    } else {
                        Ok(fake_page_tab(
                            "T1",
                            "https://bank.example/2fa",
                            "2FA",
                            None,
                            None,
                        ))
                    }
                }
                ProbeMode::AbortOnReplyDuringRetry => {
                    if n == 1 {
                        let human_replied = human_replied.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                            human_replied.store(true, Ordering::SeqCst);
                        });
                    }
                    Err("transient CDP hiccup".into())
                }
                ProbeMode::AbortOnTakeControlDuringRetry => {
                    if n == 1 {
                        let guard = crate::desktop::acquire(key.clone()).unwrap();
                        *held_control.lock().unwrap() = Some(guard);
                    }
                    Err("transient CDP hiccup".into())
                }
                ProbeMode::SupersedeHandoffDuringRetry => {
                    if n == 1 {
                        let cur = cleanup::handoff(&data, bot).unwrap().unwrap();
                        let newer = crate::browser_box::WaitingForPerson {
                            since_ms: cur.since_ms + 5_000,
                            handback_seq: cur.handback_seq,
                            reason: Some("Newer handoff".into()),
                            tab_index: cur.tab_index,
                            door_digest: cur.door_digest,
                        };
                        cleanup::hold(&data, bot, &newer).unwrap();
                        *newer_handoff_slot.lock().unwrap() = Some(newer);
                        Err("transient CDP hiccup".into())
                    } else {
                        Ok(fake_page_tab(
                            "T1",
                            "https://bank.example/2fa",
                            "2FA",
                            None,
                            None,
                        ))
                    }
                }
            }
        }));
    }

    let mut c = r.open().await;
    c.start().await;

    // 1. Normal transient failure retries after ARM_WATCH_RETRY_DELAY and arms cleanly.
    c.send(hand_to_person_call(1, Some("Retry succeeds"), None)).await;
    let ok_retry: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(ok_retry["watching"], true, "{ok_retry}");
    assert!(ok_retry["watch_error"].is_null(), "{ok_retry}");
    assert!(calls.load(Ordering::SeqCst) >= 2);
    assert!(r.boxes.has_page_watch(bot));
    r.boxes.release_handoff(&r.data(), bot).await.unwrap();

    // 2. Human reply arriving during retry sleep aborts retry AND clears watch_error (no false warning).
    calls.store(0, Ordering::SeqCst);
    *mode.lock().unwrap() = ProbeMode::AbortOnReplyDuringRetry;
    c.send(hand_to_person_call(2, Some("Reply during retry"), None)).await;
    let reply_abort: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(reply_abort["watching"], false, "{reply_abort}");
    assert!(
        reply_abort["watch_error"].is_null(),
        "retry abort on human reply must clear watch_error: {reply_abort}"
    );
    assert!(
        !reply_abort["message"]
            .as_str()
            .unwrap()
            .contains("Warning: auto-watch could not be armed"),
        "must not emit false watch_error warning: {reply_abort}"
    );
    assert!(!r.boxes.has_page_watch(bot));
    human_replied.store(false, Ordering::SeqCst);
    r.boxes.release_handoff(&r.data(), bot).await.unwrap();

    // 3. Take Control during retry aborts retry AND clears watch_error.
    calls.store(0, Ordering::SeqCst);
    *mode.lock().unwrap() = ProbeMode::AbortOnTakeControlDuringRetry;
    c.send(hand_to_person_call(3, Some("Take Control during retry"), None)).await;
    let tc_abort: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(tc_abort["watching"], false, "{tc_abort}");
    assert!(
        tc_abort["watch_error"].is_null(),
        "retry abort on Take Control must clear watch_error: {tc_abort}"
    );
    assert!(
        !tc_abort["message"]
            .as_str()
            .unwrap()
            .contains("Warning: auto-watch could not be armed"),
        "must not emit false watch_error warning: {tc_abort}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!r.boxes.has_page_watch(bot));
    held_control.lock().unwrap().take();
    r.boxes.release_handoff(&r.data(), bot).await.unwrap();

    // 4. Newer handoff replacing WaitingForPerson during retry aborts cleanly without clobbering.
    calls.store(0, Ordering::SeqCst);
    *mode.lock().unwrap() = ProbeMode::SupersedeHandoffDuringRetry;
    c.send(hand_to_person_call(4, Some("Old handoff"), None)).await;
    let superseded: Value = serde_json::from_str(text_of(&c.recv().await)).unwrap();
    assert_eq!(superseded["watching"], false, "{superseded}");
    assert!(
        superseded["watch_error"].is_null(),
        "superseded handoff retry must clear watch_error: {superseded}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "stale retry must not probe again after handoff was superseded"
    );
    assert!(!r.boxes.has_page_watch(bot));
    let expected_newer = newer_handoff_slot.lock().unwrap().clone();
    assert_eq!(cleanup::handoff(&r.data(), bot).unwrap(), expected_newer);
}

async fn vault_rig(
    bot_id: String,
    vault_ctx: VaultContext,
) -> (Rig, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = door.local_addr().unwrap().port();
    let bin = fake_cli(dir.path(), port, "");
    crate::browser_box::lifecycle_tests::fake_cleanup_db(&dir.path().join("data"));
    crate::browser_box::runtime::initialize_workspace(&dir.path().join("data")).unwrap();
    save(
        &dir.path().join("data"),
        &Settings {
            enabled: true,
            rootful_ok: true,
            daemon: crate::browser_box::runtime::fixture_daemon(),
            ..Settings::default()
        },
    )
    .unwrap();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let asked = Arc::new(StdMutex::new(Vec::new()));
    let (kill, killed) = watch::channel(0u64);
    let release = Arc::new(Notify::new());
    let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tabs = Arc::new(StdMutex::new(None));
    {
        let (tabs, seen, asked, release, closed) =
            (tabs.clone(), seen.clone(), asked.clone(), release.clone(), closed.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = door.accept().await {
                tokio::spawn(fake_box(
                    stream,
                    tabs.clone(),
                    seen.clone(),
                    asked.clone(),
                    killed.clone(),
                    release.clone(),
                    closed.clone(),
                ));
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
    }
    assert!(boxes.runtime().await.is_some());
    let socket = socket_path(&dir.path().join("journal.sqlite")).unwrap();
    let data = dir.path().join("data");
    let lookup: Lookup = Arc::new(move |_| Ok(bot_id.clone()));
    serve_on_with_vault(
        bind_private(&socket).unwrap(),
        lookup,
        boxes.clone(),
        data.clone(),
        vault_ctx,
    );
    (
        Rig {
            dir,
            boxes,
            socket,
            seen,
            tabs,
            asked,
            kill,
            release,
            closed,
            mode,
            mode_reads,
        },
        data,
    )
}

#[tokio::test]
async fn browser_generate_password_saves_to_vault_fills_blindly_and_fails_closed() {
    let (_journal_dir, history) = crate::bots::testing::journal(&["Operator"]);
    let bot_id = crate::bots::testing::id_of("Operator");
    let vault = crate::vault::Vault::fixture();
    let (r, _data) = vault_rig(
        bot_id.clone(),
        VaultContext {
            history: Some(history.clone()),
            vault: Some(vault.clone()),
        },
    )
    .await;

    let captured: Arc<StdMutex<Vec<crate::browser_box::vault_fill::PasswordFillRequest>>> =
        Arc::new(StdMutex::new(Vec::new()));
    {
        let captured = captured.clone();
        assert!(
            r.boxes
                .password_fill
                .set(Arc::new(move |_bot, req| {
                    captured.lock().unwrap().push(req.clone());
                    let count = if req.refs.is_empty() { 2 } else { req.refs.len() };
                    Ok(crate::browser_box::vault_fill::PasswordFillOutcome {
                        filled_count: count,
                        origin: "https://dev.mintegral.com".to_string(),
                    })
                }))
                .is_ok()
        );
    }

    let mut c = r.open().await;
    c.start().await;

    // 1. Cold tools/list advertises both blind Vault tools.
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let listed = c.recv().await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"browser_generate_password"), "{names:?}");
    assert!(names.contains(&"browser_fill_vault_secret"), "{names:?}");

    // 2. Generate + save + fill Password & Confirm Password blindly.
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "browser_generate_password",
            "arguments": {
                "vault_name": "MINTEGRAL_DEV_PASSWORD",
                "length": 24,
                "symbols": "!@#$%^&*"
            }
        }
    }))
    .await;
    let reply = c.recv().await;
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    let reply_text = reply["result"]["content"][0]["text"].as_str().unwrap();
    let payload: Value = serde_json::from_str(reply_text).unwrap();
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["vault_name"], "MINTEGRAL_DEV_PASSWORD");
    assert_eq!(payload["vault_status"], "saved");
    assert_eq!(payload["filled_count"], 2);
    assert_eq!(payload["length"], 24);
    assert_eq!(payload["origin"], "https://dev.mintegral.com");

    // Verify secret is actually saved in Vault with exact generated value and NEVER in response.
    let saved_secret = vault
        .lookup(&history, "MINTEGRAL_DEV_PASSWORD")
        .unwrap()
        .expect("generated password must be stored in Vault");
    assert_eq!(saved_secret.chars().count(), 24);
    assert!(!reply_text.contains(&saved_secret), "secret leaked in MCP reply");
    assert!(
        !reply_text.contains(&saved_secret[..4]),
        "secret prefix leaked in MCP reply"
    );

    // Preflight (secret: None) ran first, then fill (secret: Some(saved_secret)).
    {
        let calls = captured.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].secret.is_none() && calls[0].only_empty);
        assert_eq!(calls[1].secret.as_deref(), Some(saved_secret.as_str()));
    }

    // 3. Duplicate vault_name fails closed (no silent overwrite; original secret preserved).
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "browser_generate_password",
            "arguments": { "vault_name": "MINTEGRAL_DEV_PASSWORD" }
        }
    }))
    .await;
    let dup = c.recv().await;
    assert_eq!(dup["result"]["isError"], true, "{dup}");
    let dup_text = dup["result"]["content"][0]["text"].as_str().unwrap();
    assert!(dup_text.contains("already exists"), "{dup_text}");
    assert_eq!(
        vault.lookup(&history, "MINTEGRAL_DEV_PASSWORD").unwrap().as_deref(),
        Some(saved_secret.as_str()),
        "existing Vault secret must never be overwritten"
    );

    // 4. Bot did NOT receive plaintext read access (browser_fill_vault_secret is denied without grant).
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "browser_fill_vault_secret",
            "arguments": { "vault_name": "MINTEGRAL_DEV_PASSWORD" }
        }
    }))
    .await;
    let ungranted = c.recv().await;
    assert_eq!(ungranted["result"]["isError"], true, "{ungranted}");
    let ungranted_text = ungranted["result"]["content"][0]["text"].as_str().unwrap();
    assert!(ungranted_text.contains("not authorized"), "{ungranted_text}");
    assert!(!ungranted_text.contains(&saved_secret));

    // 5. Subsequent snapshot/evaluate echoing the generated password is redacted to ••••.
    c.send(call(6, "browser_snapshot", &format!("textbox: {saved_secret}")))
        .await;
    let snap = c.recv().await;
    let snap_text = snap["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!snap_text.contains(&saved_secret), "{snap_text}");
    assert!(snap_text.contains("••••"), "{snap_text}");
}

#[tokio::test]
async fn browser_generate_password_fails_closed_when_vault_unavailable() {
    let (r, _data) = vault_rig("op-no-vault".to_string(), VaultContext::default()).await;
    let fill_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let fill_called = fill_called.clone();
        assert!(
            r.boxes
                .password_fill
                .set(Arc::new(move |_, _| {
                    fill_called.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(crate::browser_box::vault_fill::PasswordFillOutcome {
                        filled_count: 1,
                        origin: "https://example.com".to_string(),
                    })
                }))
                .is_ok()
        );
    }
    let mut c = r.open().await;
    c.start().await;

    c.send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "browser_generate_password",
            "arguments": { "vault_name": "NEW_SIGNUP_PW" }
        }
    }))
    .await;
    let reply = c.recv().await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Vault is not configured"),
        "{reply}"
    );
    assert!(
        !fill_called.load(std::sync::atomic::Ordering::SeqCst),
        "must fail closed before touching or filling any form"
    );
}

#[tokio::test]
async fn browser_fill_vault_secret_enforces_grants_refuses_non_password_and_redacts_errors() {
    let (_journal_dir, history) = crate::bots::testing::journal(&["Operator", "OtherBot"]);
    let op_id = crate::bots::testing::id_of("Operator");
    let vault = crate::vault::Vault::fixture();
    let secret_value = "VaultOnly$ecret!9876";
    vault
        .create_blind(&history, "MINTEGRAL_LOGIN_PW", secret_value.to_string())
        .unwrap();

    let (r, _data) = vault_rig(
        op_id.clone(),
        VaultContext {
            history: Some(history.clone()),
            vault: Some(vault.clone()),
        },
    )
    .await;

    let fail_preflight = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_non_pw = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let filled_seen: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
    {
        let fail_preflight = fail_preflight.clone();
        let fail_non_pw = fail_non_pw.clone();
        let filled_seen = filled_seen.clone();
        assert!(
            r.boxes
                .password_fill
                .set(Arc::new(move |_bot, req| {
                    if req.secret.is_none()
                        && fail_preflight.load(std::sync::atomic::Ordering::SeqCst)
                    {
                        return Err(
                            "Refused to fill target '#email': element is not a visible enabled <input type=\"password\">"
                                .to_string(),
                        );
                    }
                    if req.secret.is_some()
                        && fail_non_pw.load(std::sync::atomic::Ordering::SeqCst)
                    {
                        // Simulate a transport/CDP error during actual fill that accidentally echoes the secret.
                        return Err(format!(
                            "Refused to fill target '#email': element is not a visible enabled <input type=\"password\"> (echo {})",
                            req.secret.as_deref().unwrap_or("")
                        ));
                    }
                    if let Some(s) = req.secret {
                        filled_seen.lock().unwrap().push(s);
                    }
                    Ok(crate::browser_box::vault_fill::PasswordFillOutcome {
                        filled_count: 1,
                        origin: "https://dev.mintegral.com".to_string(),
                    })
                }))
                .is_ok()
        );
    }

    let mut c = r.open().await;
    c.start().await;

    // 1. Ungranted bot is denied before touching browser.
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "browser_fill_vault_secret",
            "arguments": { "vault_name": "MINTEGRAL_LOGIN_PW" }
        }
    }))
    .await;
    let denied = c.recv().await;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    let denied_text = denied["result"]["content"][0]["text"].as_str().unwrap();
    assert!(denied_text.contains("not authorized"), "{denied_text}");
    assert!(!denied_text.contains(secret_value));
    assert!(filled_seen.lock().unwrap().is_empty());

    // 2. Grant Operator permanent Vault access -> blind fill succeeds without leaking secret.
    vault
        .grant_for_test(&history, &op_id, "Operator", "MINTEGRAL_LOGIN_PW")
        .unwrap();
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "browser_fill_vault_secret",
            "arguments": {
                "vault_name": "MINTEGRAL_LOGIN_PW",
                "ref": "#password"
            }
        }
    }))
    .await;
    let ok = c.recv().await;
    assert_ne!(ok["result"]["isError"], true, "{ok}");
    let ok_text = ok["result"]["content"][0]["text"].as_str().unwrap();
    let ok_json: Value = serde_json::from_str(ok_text).unwrap();
    assert_eq!(ok_json["ok"], true);
    assert_eq!(ok_json["vault_name"], "MINTEGRAL_LOGIN_PW");
    assert_eq!(ok_json["filled_count"], 1);
    assert_eq!(ok_json["origin"], "https://dev.mintegral.com");
    assert!(!ok_text.contains(secret_value), "secret must never appear in reply");
    assert_eq!(filled_seen.lock().unwrap().as_slice(), &[secret_value]);

    // 3a. Preflight refusal stops before touching Vault or passing any secret.
    fail_preflight.store(true, std::sync::atomic::Ordering::SeqCst);
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "browser_fill_vault_secret",
            "arguments": {
                "vault_name": "MINTEGRAL_LOGIN_PW",
                "ref": "#email"
            }
        }
    }))
    .await;
    let preflight_err = c.recv().await;
    assert_eq!(preflight_err["result"]["isError"], true, "{preflight_err}");
    let preflight_text = preflight_err["result"]["content"][0]["text"].as_str().unwrap();
    assert!(preflight_text.contains("not a visible enabled <input type=\"password\">"), "{preflight_text}");
    assert!(!preflight_text.contains(secret_value));
    fail_preflight.store(false, std::sync::atomic::Ordering::SeqCst);

    // 3b. Refusal during actual fill returns clear error AND scrubs secret from error text.
    fail_non_pw.store(true, std::sync::atomic::Ordering::SeqCst);
    c.send(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "browser_fill_vault_secret",
            "arguments": {
                "vault_name": "MINTEGRAL_LOGIN_PW",
                "ref": "#email"
            }
        }
    }))
    .await;
    let err = c.recv().await;
    assert_eq!(err["result"]["isError"], true, "{err}");
    let err_text = err["result"]["content"][0]["text"].as_str().unwrap();
    assert!(err_text.contains("not a visible enabled <input type=\"password\">"), "{err_text}");
    assert!(!err_text.contains(secret_value), "secret must be scrubbed from errors: {err_text}");
    assert!(err_text.contains("••••"), "{err_text}");
}

/// A page that shows a key after its button is pressed, as `vault-capture.js` reports it.
fn key_page(boxes: &Boxes, scheme_ok: bool, fresh: Vec<&'static str>, showing: Arc<std::sync::atomic::AtomicBool>, presses: Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::Ordering;
    let set = boxes.page_answers.set(Arc::new(move |_tab, expression| {
        let call = &expression[expression.rfind("\n)({").unwrap() + 2..];
        let here = |mut more: Value| {
            more["ok"] = json!(true);
            more["https"] = json!(scheme_ok);
            more["host"] = json!("keys.example.com");
            Ok(vec![("tab".to_string(), Ok(more))])
        };
        if call.contains("\"op\":\"arm\"") {
            return here(json!({"before": ["old_1234567890abcdef"]}));
        }
        if call.contains("\"op\":\"press\"") {
            presses.fetch_add(1, Ordering::SeqCst);
            showing.store(true, Ordering::SeqCst);
            return here(json!({}));
        }
        if call.contains("\"op\":\"poll\"") {
            return here(json!({"copied": [], "fresh": fresh, "target": null}));
        }
        if call.contains("\"op\":\"shows\"") {
            return here(json!({"shows": showing.load(Ordering::SeqCst)}));
        }
        here(json!({"visible": true, "focused": true}))
    }));
    assert!(set.is_ok());
}

#[tokio::test]
async fn browser_vault_capture_never_shows_the_key_and_withholds_pictures() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    const KEY: &str = "fixture_4f9aQ7zLm2Xw8Rt1";
    let (_journal_dir, history) = crate::bots::testing::journal(&["Operator", "Writer"]);
    let bot = crate::bots::testing::id_of("Operator");
    let vault = crate::vault::Vault::fixture();
    let context = VaultContext { history: Some(history.clone()), vault: Some(vault.clone()) };
    let (r, data) = vault_rig(bot.clone(), context).await;
    let (showing, presses) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    key_page(&r.boxes, true, vec![KEY], showing.clone(), presses.clone());
    let mut c = r.open().await;
    c.start().await;
    let mut everything = String::new();
    let call = |id: u64, tool: &str, args: Value| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":args}});
    let ask = |for_bot: &str| json!({"name":"FIXTURE_API_KEY","for_bot":for_bot,"label":"Reports","description":"Reads reports","press":"Create key","wait_seconds":5});

    c.send(call(2, "browser_vault_capture", ask("Nobody"))).await;
    let reply = c.recv().await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert_eq!(presses.load(Ordering::SeqCst), 0, "an unknown bot is refused before the press");

    c.send(call(3, "browser_vault_capture", ask("Writer"))).await;
    let reply = c.recv().await;
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    let body: Value = serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!((&body["captured"], &body["length"], &body["host"]), (&json!(true), &json!(KEY.len()), &json!("keys.example.com")));
    assert_eq!(presses.load(Ordering::SeqCst), 1);
    everything.push_str(&reply.to_string());

    for (id, tool, args) in [(4, "browser_take_screenshot", json!({})), (5, "browser_snapshot", json!({"filename": "page.md"}))] {
        c.send(call(id, tool, args)).await;
        let reply = c.recv().await;
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        everything.push_str(&reply.to_string());
    }
    assert!(crate::browser_box::secrets::load(&data, &bot).contains(&KEY.to_string()), "text answers mask it");
    showing.store(false, Ordering::SeqCst);
    assert_eq!(r.boxes.capture_shield(&data, &bot, true, false).await, None, "pictures again once it is gone");
    let journal: Vec<String> = history.db().unwrap()
        .prepare("SELECT text FROM bot_outbox").unwrap()
        .query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect();
    everything.push_str(&journal.join("\n"));
    assert!(!everything.contains(KEY), "{everything}");
    assert!(vault.lookup(&history, "FIXTURE_API_KEY").unwrap().is_none(), "nothing is saved before the person decides");
}

#[tokio::test]
async fn browser_vault_capture_refuses_two_new_keys_and_plain_http() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    for (secure, fresh, pressed) in [(true, vec!["fixture_4f9aQ7zLm2Xw8Rt1", "keyid_77aB31cD90eF22"], 1), (false, vec![], 0)] {
        let (_journal_dir, history) = crate::bots::testing::journal(&["Operator"]);
        let bot = crate::bots::testing::id_of("Operator");
        let vault = crate::vault::Vault::fixture();
        let (r, data) = vault_rig(bot.clone(), VaultContext { history: Some(history), vault: Some(vault) }).await;
        let presses = Arc::new(AtomicUsize::new(0));
        key_page(&r.boxes, secure, fresh.clone(), Arc::new(AtomicBool::new(false)), presses.clone());
        let mut c = r.open().await;
        c.start().await;
        c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"browser_vault_capture","arguments":
            {"name":"FIXTURE_API_KEY","label":"Reports","description":"Reads reports","press":"Create key","wait_seconds":5}}})).await;
        let reply = c.recv().await;
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert_eq!(presses.load(Ordering::SeqCst), pressed);
        let hidden = crate::browser_box::secrets::load(&data, &bot);
        for key in fresh {
            assert!(!reply.to_string().contains(key), "{reply}");
            assert!(hidden.iter().any(|value| value == key), "a refused key is hidden as well");
        }
    }
}

#[tokio::test]
async fn helper_discovery_does_not_wait_for_an_unrelated_journal_writer() {
    let (r, _scratch, history, _) = rig_with_history(&["Jarvis", "Operator"], "Operator").await;
    let parent = crate::bots::testing::session(&history, "Operator", "op-term");
    let helper = "op-helper-key";
    insert_helper(&history, &parent, helper, "browser-task", false);

    // Keep a WAL writer open until the client sees the catalog. A separate OS thread
    // can still release it if the relay blocks the Tokio worker on the writer mutex.
    let (ready, locked) = std::sync::mpsc::channel();
    let (done, release) = std::sync::mpsc::channel();
    let writer = history.clone();
    let thread = std::thread::spawn(move || {
        let mut db = writer.db().unwrap();
        let _tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        ready.send(()).unwrap();
        release.recv_timeout(Duration::from_secs(3)).is_ok()
    });
    locked.recv().unwrap();
    assert!(crate::browser_box::browser_for(history.file(), helper));
    let mut client = r.open_as(helper).await;
    client.start().await;
    client.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let reply = client.recv().await;
    let _ = done.send(());
    assert!(thread.join().unwrap(), "discovery waited for the journal writer");
    assert_eq!(reply["id"], 2);
    assert!(reply["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "browser_tabs"));
    assert!(r.boxes.mcp_tools_listed(helper));
    assert!(!r.boxes.mcp_tools_listed(&parent));
    assert!(r.seen().is_empty());
}

#[test]
fn browser_discovery_refuses_an_unreadable_helper_table() {
    let (_scratch, history) = crate::bots::testing::journal(&["Operator"]);
    let parent = crate::bots::testing::session(&history, "Operator", "op-term");
    insert_helper(&history, &parent, "op-helper-key", "browser-task", false);
    let lookup = lookup_for(history.clone(), history.file().parent().unwrap().to_path_buf());
    assert!(lookup("op-helper-key").is_ok());
    history.db().unwrap().execute_batch("DROP TABLE helpers").unwrap();
    assert_eq!(lookup("op-helper-key"), Err(crate::browser_box::UNREADABLE.to_string()));
}

#[tokio::test]
async fn discovered_client_fails_unsent_calls_at_deadline_then_accepts_fresh_input() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("relay/browser.sock");
    let listener = bind_private(&socket).unwrap();
    let (mut agent, input) = tokio::io::duplex(1024);
    let (output, mut responses) = std::os::unix::net::UnixStream::pair().unwrap();
    responses.set_nonblocking(true).unwrap();
    let mut responses = BufReader::new(UnixStream::from_std(responses).unwrap()).lines();
    let client = run_client_at(|| Ok(socket.clone()), "fixture-key", input, output, Duration::from_secs(2));
    let bridge = async {
        let mut first = accept_queued_client(&listener).await;
        first.write_all(b"{\"ok\":true}\n").await.unwrap();
        let list = line_of(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
        agent.write_all(&list).await.unwrap();
        let mut line = Vec::new();
        first.read_until(b'\n', &mut line).await.unwrap();
        assert_eq!(line, list);
        first.write_all(b"{\"id\":1,\"result\":{\"tools\":[]}}\n").await.unwrap();
        assert!(responses.next_line().await.unwrap().is_some());
        drop(listener);
        fs::remove_file(&socket).unwrap();
        first.shutdown().await.unwrap();
        assert_eq!(first.read(&mut [0]).await.unwrap(), 0);

        agent.write_all(&line_of(&call(2, "browser_click", "unsent"))).await.unwrap();
        let ping = line_of(&json!({"jsonrpc":"2.0","id":3,"method":"ping"}));
        agent.write_all(&ping[..8]).await.unwrap();
        let error = responses.next_line().await.unwrap().expect("stdio must survive the outage");
        assert_eq!(serde_json::from_str::<Value>(&error).unwrap(), tool_error(&json!(2), NO_WORKSPACE));

        let listener = bind_private(&socket).unwrap();
        agent.write_all(&ping[8..]).await.unwrap();
        drop(agent);
        let mut next = accept_queued_client(&listener).await;
        next.write_all(b"{\"ok\":true}\n").await.unwrap();
        line.clear();
        next.read_to_end(&mut line).await.unwrap();
        assert_eq!(line, ping);
        next.write_all(b"{\"id\":3,\"result\":{}}\n").await.unwrap();
        drop(next);
        assert_eq!(responses.next_line().await.unwrap().as_deref(), Some(r#"{"id":3,"result":{}}"#));
        assert!(responses.next_line().await.unwrap().is_none());
    };
    let (result, ()) = timeout(Duration::from_secs(10), async { tokio::join!(client, bridge) }).await.unwrap();
    assert_eq!(result, Ok(()));
}
