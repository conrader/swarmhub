use super::*;
use crate::browser_box::{Settings, lifecycle_tests::fake_cli, save};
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

const WAIT: Duration = Duration::from_secs(10);

/// A fake door and box behind the fake container CLI: the gate answers `OK`, then the box speaks
/// MCP. `initialize` and other requests get a result, `tools/call` echoes its arguments' `text`;
/// a call named `slow` waits for `release`, one named `big` answers with a line over 4 MiB.
struct Rig {
    dir: tempfile::TempDir,
    boxes: Arc<Boxes>,
    socket: PathBuf,
    seen: Arc<StdMutex<Vec<String>>>,
    kill: watch::Sender<u64>,
    release: Arc<Notify>,
}

impl Rig {
    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
    async fn open(&self) -> Client {
        let stream = UnixStream::connect(&self.socket).await.unwrap();
        let (read, mut write) = stream.into_split();
        write.write_all(b"{\"launch\":\"00112233445566778899aabbccddeeff\"}\n").await.unwrap();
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
        assert_eq!(reply["result"]["serverInfo"]["name"], "fake");
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
    }
}

fn call(id: u64, name: &str, text: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":{"text":text}}})
}

async fn fake_box(stream: tokio::net::TcpStream, seen: Arc<StdMutex<Vec<String>>>, mut kill: watch::Receiver<u64>, release: Arc<Notify>) {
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
            _ = kill.changed() => return,
            read = read.read_line(&mut line) => if !matches!(read, Ok(n) if n > 0) { return },
        }
        let message: Value = serde_json::from_str(&line).unwrap();
        let method = message["method"].as_str().unwrap_or("reply").to_string();
        seen.lock().unwrap().push(method.clone());
        let Some(id) = message.get("id").cloned() else { continue };
        let reply = match method.as_str() {
            "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}),
            "tools/call" if message["params"]["name"] == "big" => {
                json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"x".repeat(LINE_LIMIT + 10)}]}})
            }
            "tools/call" => json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":message["params"]["arguments"]["text"]}]}}),
            _ => json!({"jsonrpc":"2.0","id":id,"result":{}}),
        };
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
    save(&dir.path().join("data"), &Settings { enabled: true, ..Settings::default() }).unwrap();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let (kill, killed) = watch::channel(0u64);
    let release = Arc::new(Notify::new());
    {
        let (seen, release) = (seen.clone(), release.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = door.accept().await {
                tokio::spawn(fake_box(stream, seen.clone(), killed.clone(), release.clone()));
            }
        });
    }
    let boxes = Arc::new(Boxes::with_folders(vec![bin]));
    // The first run of a freshly written script can be slow on a busy Mac; find it up front.
    assert!(boxes.runtime().await.is_some());
    let socket = dir.path().join("browser.sock");
    serve_on(UnixListener::bind(&socket).unwrap(), lookup, boxes.clone(), dir.path().join("data"));
    Rig { dir, boxes, socket, seen, kill, release }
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
        json!({"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"A person has control of the browser; wait and try again."}],"isError":true}})
    );
    assert!(!r.seen().contains(&"tools/call".to_string()));
    // Once the person lets go, calls reach the box again.
    c.send(call(8, "browser_click", "after")).await;
    assert_eq!(c.recv().await["result"]["content"][0]["text"], "after");
}

#[tokio::test]
async fn a_call_sent_before_take_over_still_completes() {
    let r = rig("relay-before").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(3, "slow", "finished")).await;
    r.wait_seen("tools/call", 1).await;
    crate::desktop::set_controlled_for_test("box:relay-before", true);
    r.release.notify_one();
    let reply = c.recv().await;
    crate::desktop::set_controlled_for_test("box:relay-before", false);
    assert_eq!(reply["id"], 3);
    assert_eq!(reply["result"]["content"][0]["text"], "finished");
    assert!(reply["result"].get("isError").is_none());
}

#[tokio::test]
async fn after_the_box_stops_the_next_call_starts_it_and_replays_initialize() {
    let r = rig("relay-again").await;
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "browser_navigate", "one")).await;
    assert_eq!(c.recv().await["id"], 2);
    // The idle sweep stops the box: its record goes and its connections close.
    r.boxes.stop(&r.data(), "relay-again", false).await;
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
    let runs = fs::read_to_string(r.dir.path().join("log")).unwrap();
    assert_eq!(runs.lines().filter(|l| l.starts_with("run --name swarmhub-browser-relay-again ")).count(), 2);
    assert_eq!(r.boxes.state(&r.data(), "relay-again"), "running");
}

#[tokio::test]
async fn a_helper_is_refused() {
    let r = rig_with(Arc::new(|_| bot_of(Some(crate::bots::Who::Helper))), "").await;
    let mut c = r.open().await;
    assert_eq!(c.line().await.as_deref(), Some("{\"refused\":\"Helpers have no browser yet.\"}"));
    assert_eq!(c.line().await, None);
}

#[tokio::test]
async fn an_unknown_launch_is_refused() {
    let r = rig_with(Arc::new(|_| bot_of(Some(crate::bots::Who::Nobody))), "").await;
    let mut c = r.open().await;
    assert_eq!(c.line().await.as_deref(), Some("{\"refused\":\"This session does not belong to a SwarmHub bot.\"}"));
    assert_eq!(c.line().await, None);
    let r = rig_with(Arc::new(|_| bot_of(None)), "").await;
    let mut c = r.open().await;
    assert_eq!(c.line().await.as_deref(), Some("{\"refused\":\"This session does not belong to a SwarmHub bot.\"}"));
}

#[tokio::test]
async fn a_box_that_cannot_start_answers_the_call_with_why() {
    let lookup: Lookup = Arc::new(|_| Ok("relay-broken".to_string()));
    let r = rig_with(lookup, "[ \"$1\" = image ] && exit 0\necho 'Cannot connect to the Docker daemon' >&2\nexit 1").await;
    let mut c = r.open().await;
    assert_eq!(c.line().await.as_deref(), Some("{\"ok\":true}"));
    let why = "The browser box could not start: Cannot connect to the Docker daemon";
    c.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
    assert_eq!(c.recv().await, json!({"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":why}}));
    c.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
    c.send(call(2, "browser_navigate", "x")).await;
    assert_eq!(
        c.recv().await,
        json!({"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":why}],"isError":true}})
    );
}

#[tokio::test]
async fn lines_over_4_mib_close_the_session() {
    let r = rig("relay-big").await;
    // From the box.
    let mut c = r.open().await;
    c.start().await;
    c.send(call(2, "big", "")).await;
    assert_eq!(c.line().await, None);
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

    let r = rig_with(Arc::new(|_| bot_of(Some(crate::bots::Who::Helper))), "").await;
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
