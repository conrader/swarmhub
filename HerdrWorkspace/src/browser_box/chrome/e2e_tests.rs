//! End to end: Playwright MCP 0.0.86 through the relay in Chrome mode, the CDP shim on `cdp.sock`, the
//! extension's socket route and the real extension code (`Tests/ChromeExtension/fake-extension.mjs`) driving a
//! real headless Chromium. Ignored by default; it needs node and Playwright MCP, and Chromium (or a recording):
//!
//! - `SWARMHUB_PLAYWRIGHT_MCP`: the path of `@playwright/mcp@0.0.86`'s `cli.js`;
//! - `SWARMHUB_E2E_CHROMIUM`: a Chromium binary; or `SWARMHUB_E2E_SCRIPTED=1` to answer from the recording
//!   `Tests/ChromeExtension/fixtures/pw-mcp-0.0.86.jsonl` instead;
//! - `SWARMHUB_E2E_RECORD` (optional, with Chromium): where to copy this run's recording;
//! - `SWARMHUB_E2E_ALLOW_DIRECT_WS=1` (optional): when 127.0.0.1:9222 is taken, give Playwright the WebSocket
//!   URL directly (skipping `/json/version`) instead of failing.

use super::{EXTENSION_ID, Mode, endpoint, group_title, pairing, routes_tests::rig, set_mode};
use crate::bots::testing::id_of;
use crate::browser_box::{
    Settings,
    relay::{Lookup, serve_on},
    save,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixListener, UnixStream},
    process::{Child, Command},
    sync::Notify,
};

const BOT: &str = "ana";
const PAGE: &str = "<!doctype html><title>Hello</title><h1>Hello SwarmHub</h1>";
const BANK: &str = "data:text/html,%3Ctitle%3EBank%3C/title%3E%3Ch1%3EBalance%3C/h1%3E";
/// A tool call may start Playwright MCP and connect it to Chrome first.
const CALL_WAIT: Duration = Duration::from_secs(120);
const REFUSED: &str = " is not available in Konrad's Chrome";
/// `tabs.js`'s refusal for a tab outside the bot's group.
const NOT_IN_GROUP: &str = "This tab is not in the SwarmHub group.";
/// Reads the session's secret as the relay writes it (the first stdin line), puts it in Playwright MCP's
/// environment as `box-init.sh` does, never in argv, and hands the rest of stdin to Playwright MCP.
const WRAPPER: &str = r#"IFS= read -r secret || exit 2
export PLAYWRIGHT_MCP_CDP_ENDPOINT="$1$secret$2"
unset secret
exec node "$3" --caps vision"#;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn fixture() -> PathBuf {
    repo().join("Tests/ChromeExtension/fixtures/pw-mcp-0.0.86.jsonl")
}

/// A headless Chromium with a "Bank" tab outside any group; its DevTools HTTP origin.
async fn chromium(binary: &str, profile: &Path) -> (Child, String) {
    let child = Command::new(binary)
        .args([
            "--headless=new",
            "--remote-debugging-port=0",
            &format!("--user-data-dir={}", profile.display()),
            "--no-first-run",
            "--no-default-browser-check",
            "about:blank",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("Chromium starts");
    let file = profile.join("DevToolsActivePort");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let port = loop {
        if let Some(port) = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| text.lines().next()?.trim().parse::<u16>().ok())
        {
            break port;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Chromium never wrote DevToolsActivePort"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let origin = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let bank = http
        .put(format!("{origin}/json/new?{BANK}"))
        .send()
        .await
        .expect("Chromium opens the Bank tab");
    assert!(bank.status().is_success(), "{}", bank.status());
    // Its title is set once the data URL loaded.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let list: Value = serde_json::from_slice(
            &http
                .get(format!("{origin}/json/list"))
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        if list
            .as_array()
            .is_some_and(|tabs| tabs.iter().any(|t| t["title"] == "Bank"))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the Bank tab never got its title: {list}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (child, origin)
}

/// Serves the test page on a loopback port; its origin.
async fn page() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(|| async { axum::response::Html(PAGE) }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

/// How much of what a client sends on each connection is kept: its HTTP request is at the start.
const ASKED_KEPT: usize = 4096;

/// Forwards a loopback port to `cdp.sock`, keeping what the endpoint sent (WebSocket frames from a server are
/// not masked, so its CDP answers can be read there) and the start of what each client sent (its HTTP request).
async fn forward(
    listener: TcpListener,
    socket: PathBuf,
    seen: Arc<StdMutex<Vec<u8>>>,
    asked: Arc<StdMutex<Vec<u8>>>,
) {
    while let Ok((tcp, _)) = listener.accept().await {
        let (socket, seen, asked) = (socket.clone(), seen.clone(), asked.clone());
        tokio::spawn(async move {
            let Ok(unix) = UnixStream::connect(&socket).await else {
                return;
            };
            let (mut tcp_read, mut tcp_write) = tcp.into_split();
            let (mut unix_read, mut unix_write) = unix.into_split();
            let up = tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let mut kept = 0;
                loop {
                    match tcp_read.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let keep = n.min(ASKED_KEPT - kept);
                            asked.lock().unwrap().extend_from_slice(&buf[..keep]);
                            kept += keep;
                            if unix_write.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                let _ = unix_write.shutdown().await;
            });
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match unix_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        seen.lock().unwrap().extend_from_slice(&buf[..n]);
                        if tcp_write.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = tcp_write.shutdown().await;
            up.abort();
        });
    }
}

/// The methods the shim (or, through it, the extension) answered as not available.
fn refused_in(seen: &[u8]) -> BTreeSet<String> {
    let text = String::from_utf8_lossy(seen);
    text.match_indices(REFUSED)
        .filter_map(|(at, _)| {
            let before = &text[..at];
            let start = before
                .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
                .map_or(0, |i| i + 1);
            let method = &before[start..];
            method.contains('.').then(|| method.to_owned())
        })
        .collect()
}

/// The fake extension's output lines, as they come.
#[derive(Clone, Default)]
struct Lines {
    lines: Arc<StdMutex<Vec<String>>>,
    more: Arc<Notify>,
}

impl Lines {
    async fn wait_for(&self, what: impl Fn(&str) -> bool, within: Duration) -> String {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let more = self.more.notified();
            if let Some(line) = self.lines.lock().unwrap().iter().find(|l| what(l)) {
                return line.clone();
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !left.is_zero(),
                "the fake extension never said it; it said:\n{}",
                self.all().join("\n")
            );
            let _ = tokio::time::timeout(left, more).await;
        }
    }
    fn all(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
    fn logs(&self, kind: &str) -> Vec<Value> {
        self.all()
            .iter()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["log"] == kind)
            .collect()
    }
}

/// The relay's client: what `swarmhub-herdr mcp-browser` sends and reads.
struct Agent {
    read: BufReader<tokio::net::unix::OwnedReadHalf>,
    write: tokio::net::unix::OwnedWriteHalf,
}

impl Agent {
    async fn open(socket: &Path) -> Agent {
        let stream = UnixStream::connect(socket).await.unwrap();
        let (read, write) = stream.into_split();
        let mut agent = Agent {
            read: BufReader::new(read),
            write,
        };
        agent.send(json!({"launch":"e2e"})).await;
        let mut line = String::new();
        agent.read.read_line(&mut line).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"ok":true})
        );
        agent
    }
    async fn send(&mut self, message: Value) {
        self.write
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }
    /// The answer to request `id`; everything else said meanwhile is printed.
    async fn answer(&mut self, id: u64) -> Value {
        let deadline = tokio::time::Instant::now() + CALL_WAIT;
        loop {
            let mut line = String::new();
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let read = tokio::time::timeout(left, self.read.read_line(&mut line))
                .await
                .unwrap_or_else(|_| panic!("no answer to {id} within {CALL_WAIT:?}"))
                .unwrap();
            assert!(
                read > 0,
                "the relay closed the session before answering {id}"
            );
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id {
                return message;
            }
            println!("relay said: {}", line.trim_end());
        }
    }
    async fn call(&mut self, id: u64, name: &str, arguments: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}}))
            .await;
        self.answer(id).await
    }
}

fn text_of(answer: &Value) -> String {
    answer["result"]["content"]
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

#[tokio::test]
#[ignore = "needs node, Playwright MCP 0.0.86 and Chromium (or SWARMHUB_E2E_SCRIPTED=1); see the module doc"]
async fn chrome_end_to_end() {
    let scripted = std::env::var("SWARMHUB_E2E_SCRIPTED").is_ok_and(|v| v == "1");
    let chromium_binary = std::env::var("SWARMHUB_E2E_CHROMIUM")
        .ok()
        .filter(|v| !v.is_empty());
    let Some(cli) = std::env::var("SWARMHUB_PLAYWRIGHT_MCP")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        println!("skipped: SWARMHUB_PLAYWRIGHT_MCP is not set");
        return;
    };
    if chromium_binary.is_none() && !scripted {
        println!("skipped: SWARMHUB_E2E_CHROMIUM is not set (or set SWARMHUB_E2E_SCRIPTED=1)");
        return;
    }
    let work = tempfile::tempdir().unwrap();

    // 1. Chromium with a Bank tab outside any group (or the recording of such a run).
    let (_chromium, cdp) = match (&chromium_binary, scripted) {
        (Some(binary), false) => {
            let profile = work.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            let (child, origin) = chromium(binary, &profile).await;
            (Some(child), Some(origin))
        }
        _ => (None, None),
    };

    // 2. The bridge: pairing, Chrome mode for the holder, the CDP endpoint, and the Chrome-mode tool.
    let r = rig(&[BOT]).await;
    let holder = id_of(BOT);
    let data = r.w.history.file().parent().unwrap().to_path_buf();
    save(
        &data,
        &Settings {
            enabled: true,
            ..Settings::default()
        },
    )
    .unwrap();
    let token = {
        let db = r.w.history.db().unwrap();
        let token = pairing::pair(&db, "E2E Mac", &holder).unwrap();
        set_mode(&db, &holder, Mode::Chrome).unwrap();
        token
    };
    let boxes = r.w.browser_boxes.clone();
    {
        let history = r.w.history.clone();
        assert!(
            boxes
                .mode_of
                .set(Arc::new(move |bot: &str| {
                    history
                        .db()
                        .ok()
                        .and_then(|db| super::mode(&db, bot).ok())
                        .unwrap_or(Mode::Box)
                }))
                .is_ok()
        );
    }
    endpoint::listen(&data, boxes.chrome.clone()).unwrap();
    // Playwright connects to the `webSocketDebuggerUrl` the endpoint names, 127.0.0.1:9222 (socat's address
    // in the box container); when that port is taken here, Playwright gets the WebSocket URL itself.
    let (forwarder, endpoint_url) = match TcpListener::bind("127.0.0.1:9222").await {
        Ok(listener) => (
            listener,
            ("http://127.0.0.1:9222/s/".to_owned(), String::new()),
        ),
        Err(error) => {
            assert!(
                std::env::var("SWARMHUB_E2E_ALLOW_DIRECT_WS").is_ok_and(|v| v == "1"),
                "127.0.0.1:9222 is taken ({error}); free it, or set SWARMHUB_E2E_ALLOW_DIRECT_WS=1 to skip /json/version"
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            println!(
                "note: 127.0.0.1:9222 is taken; Playwright gets ws://127.0.0.1:{port} directly"
            );
            (
                listener,
                (
                    format!("ws://127.0.0.1:{port}/s/"),
                    "/devtools/browser/swarmhub".to_owned(),
                ),
            )
        }
    };
    let through_version = endpoint_url.1.is_empty();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let asked = Arc::new(StdMutex::new(Vec::new()));
    tokio::spawn(forward(
        forwarder,
        endpoint::socket_path(&data),
        seen.clone(),
        asked.clone(),
    ));
    let tool_log = work.path().join("playwright-mcp.log");
    {
        let (cli, tool_log, cwd) = (cli.clone(), tool_log.clone(), work.path().to_path_buf());
        let (prefix, suffix) = endpoint_url;
        assert!(
            boxes
                .chrome_spawn
                .set(Arc::new(move |_cdp_sock: &Path| {
                    let log = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&tool_log)?;
                    Command::new("sh")
                        .args(["-c", WRAPPER, "sh", &prefix, &suffix, &cli])
                        .current_dir(&cwd)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::from(log))
                        .kill_on_drop(true)
                        .spawn()
                }))
                .is_ok()
        );
    }

    // 3. The extension, with the real link and tabs code.
    let page = page().await;
    let record = work.path().join("pw-mcp.jsonl");
    let mut command = Command::new("node");
    command
        .arg(repo().join("Tests/ChromeExtension/fake-extension.mjs"))
        .args(["--server", &format!("ws://127.0.0.1:{}", r.port)])
        .args(["--token", &token])
        .args(["--origin", &format!("chrome-extension://{EXTENSION_ID}")])
        .args(["--page", &page]);
    match &cdp {
        Some(cdp) => command.args(["--cdp", cdp]).arg("--record").arg(&record),
        None => command.arg("--replay").arg(fixture()),
    };
    let mut extension = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("node runs the fake extension");
    let lines = Lines::default();
    {
        let (lines, stdout) = (lines.clone(), extension.stdout.take().unwrap());
        tokio::spawn(async move {
            let mut read = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = read.next_line().await {
                lines.lines.lock().unwrap().push(line);
                lines.more.notify_waiters();
            }
        });
    }
    lines
        .wait_for(|l| l == "ready", Duration::from_secs(30))
        .await;
    let bank = lines
        .logs("tab")
        .into_iter()
        .find(|t| t["title"] == "Bank")
        .expect("the extension sees the Bank tab")["tabId"]
        .clone();

    // 4. The agent's MCP session through the relay.
    let relay_dir = tempfile::tempdir().unwrap();
    let socket = relay_dir.path().join("browser.sock");
    let lookup: Lookup = {
        let holder = holder.clone();
        Arc::new(move |_| Ok(holder.clone()))
    };
    serve_on(
        UnixListener::bind(&socket).unwrap(),
        lookup,
        boxes.clone(),
        data.clone(),
    );
    let mut agent = Agent::open(&socket).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"swarmhub-e2e","version":"1"}}}))
        .await;
    let initialized = agent.answer(1).await;
    assert!(initialized.get("result").is_some(), "{initialized}");
    agent
        .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .await;
    let url = format!("{page}/");
    let navigated = agent.call(2, "browser_navigate", json!({"url": url})).await;
    let snapshot = agent.call(3, "browser_snapshot", json!({})).await;
    let listed = agent
        .call(4, "browser_tabs", json!({"action": "list"}))
        .await;

    // 5. The Bank tab, asked for directly: through the server's link (as the shim would) and inside the
    // extension (its tabs code). Both must refuse it.
    let by_link = (
        boxes.chrome.call("attach", json!({"tabId": bank})).await,
        boxes
            .chrome
            .call(
                "cdp",
                json!({"tabId": bank, "method": "Runtime.evaluate", "params": {"expression": "document.title"}}),
            )
            .await,
    );
    extension
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("probe {bank}\n").as_bytes())
        .await
        .unwrap();
    let probe: Value = serde_json::from_str(
        &lines
            .wait_for(|l| l.contains("\"log\":\"probe\""), Duration::from_secs(10))
            .await,
    )
    .unwrap();

    // 6. What came back, and what the extension and the shim did.
    extension
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"dump\n")
        .await
        .unwrap();
    let dump: Value = serde_json::from_str(
        &lines
            .wait_for(|l| l.contains("\"log\":\"dump\""), Duration::from_secs(10))
            .await,
    )
    .unwrap();
    let refused_by_shim = refused_in(&seen.lock().unwrap());
    let refused_by_extension: BTreeSet<String> = lines
        .logs("refused")
        .iter()
        .filter_map(|r| r["method"].as_str().map(str::to_owned))
        .collect();
    println!("navigate: {navigated}");
    println!("snapshot: {snapshot}");
    println!("tabs: {listed}");
    println!("Bank through the link: {by_link:?}");
    println!("Bank inside the extension: {probe}");
    println!("extension log:\n{}", lines.all().join("\n"));
    for method in &refused_by_shim {
        println!("refused (shim, or the extension through it): {method}");
    }
    for method in &refused_by_extension {
        println!("refused (extension allow list): {method}");
    }
    if refused_by_shim.is_empty() && refused_by_extension.is_empty() {
        println!("refused: none");
    }
    if let Some(path) = std::env::var_os("SWARMHUB_E2E_RECORD").filter(|_| cdp.is_some()) {
        std::fs::copy(&record, &path).unwrap();
        println!("recording copied to {}", PathBuf::from(path).display());
    }
    let tool_said = std::fs::read_to_string(&tool_log).unwrap_or_default();
    if !tool_said.is_empty() {
        println!("Playwright MCP's stderr:\n{tool_said}");
    }

    for (name, answer) in [
        ("browser_navigate", &navigated),
        ("browser_snapshot", &snapshot),
        ("browser_tabs", &listed),
    ] {
        assert!(answer.get("result").is_some(), "{name}: {answer}");
        assert!(
            answer["result"].get("isError").is_none_or(|e| e == false),
            "{name} failed: {answer}"
        );
        assert!(
            !answer.to_string().contains("Bank"),
            "{name} shows the Bank tab: {answer}"
        );
    }
    assert!(text_of(&snapshot).contains("Hello SwarmHub"), "{snapshot}");
    assert!(
        text_of(&listed).contains(&url),
        "the page's tab is listed: {listed}"
    );
    let not_in_group = Err(NOT_IN_GROUP.to_owned());
    assert_eq!(
        by_link.0, not_in_group,
        "attach of the Bank tab through the link"
    );
    assert_eq!(
        by_link.1, not_in_group,
        "cdp to the Bank tab through the link"
    );
    assert_eq!(
        probe["attach"], NOT_IN_GROUP,
        "attach of the Bank tab: {probe}"
    );
    assert_eq!(probe["cdp"], NOT_IN_GROUP, "cdp to the Bank tab: {probe}");
    let attaches = lines.logs("attach");
    assert!(
        attaches.iter().all(|a| a["tabId"] != bank),
        "the Bank tab was attached: {attaches:?}"
    );
    assert!(
        attaches.iter().all(|a| a["group"] == group_title(BOT)),
        "a tab outside the bot's group was attached: {attaches:?}"
    );
    let tabs = dump["tabs"].as_array().unwrap();
    let page_tab = tabs
        .iter()
        .find(|t| t["url"].as_str().is_some_and(|u| u.starts_with(&page)))
        .unwrap_or_else(|| panic!("no tab shows the page: {dump}"));
    assert_eq!(page_tab["group"], group_title(BOT), "{dump}");
    assert!(
        tabs.iter()
            .any(|t| t["title"] == "Bank" && t["group"].is_null()),
        "the Bank tab stays outside any group: {dump}"
    );
    if through_version {
        let asked = String::from_utf8_lossy(&asked.lock().unwrap()).into_owned();
        assert!(
            asked.contains("GET /s/") && asked.contains("/json/version"),
            "Playwright never asked /json/version: {asked}"
        );
    }
    let scripted_misses: Vec<String> = lines
        .all()
        .into_iter()
        .filter(|l| l.contains("\"scripted-unmatched\"") || l.contains("\"scripted-skip\""))
        .collect();
    assert!(
        scripted_misses.is_empty(),
        "the recording did not fit this run: {scripted_misses:?}"
    );
    assert!(
        refused_by_shim.is_empty() && refused_by_extension.is_empty(),
        "methods Playwright sent were refused: shim {refused_by_shim:?}, extension {refused_by_extension:?}"
    );

    drop(agent);
    drop(extension);
}
