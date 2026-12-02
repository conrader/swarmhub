//! The agent's browser tool: `swarmhub-herdr mcp-browser` pipes the agent's MCP stdio to the
//! bridge's `browser.sock`, and the bridge relays it to the bot's box (Playwright MCP).

use super::{Boxes, Service};
use crate::{Workspace, bots::Who};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    error::Error,
    fs,
    io::{self, BufRead as _, Read as _, Write as _},
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream, tcp, unix},
    sync::{Semaphore, mpsc},
    task::JoinHandle,
    time::timeout,
};

/// The longest JSON-RPC line either way (screenshots travel inline).
const LINE_LIMIT: usize = 4 * 1024 * 1024;
/// The first line, `{"launch":"<key>"}`, is short and comes at once.
const HELLO_LIMIT: usize = 256;
const HELLO_WAIT: Duration = Duration::from_secs(3);
/// Browser sessions live as long as their agent, so this is far above the helpers' 8.
const SESSIONS: usize = 32;
/// How long a restarted box may take to answer the replayed `initialize`.
const REPLAY_WAIT: Duration = Duration::from_secs(30);

const HELPERS: &str = "Helpers have no browser yet.";
const NOT_A_BOT: &str = "This session does not belong to a SwarmHub bot.";
const PAUSED: &str = "A person has control of the browser; wait and try again.";
const NO_WORKSPACE: &str = "The SwarmHub workspace is not running, so the browser is unavailable.";
const NO_ANSWER: &str = "The SwarmHub workspace did not answer the browser tool.";

/// Who a launch key belongs to: the bot's id, or the refusal to send.
type Lookup = Arc<dyn Fn(&str) -> Result<String, &'static str> + Send + Sync>;

pub(crate) fn socket_path(journal: &Path) -> PathBuf {
    journal.with_file_name("browser.sock")
}

// MARK: The agent's side (`swarmhub-herdr mcp-browser`)

/// The MCP server agents start for the browser: pipes stdin and stdout through `browser.sock`.
/// Prints nothing of its own on stdout; a refusal goes to stderr and the exit code is 1.
pub(crate) fn client() -> Result<(), Box<dyn Error>> {
    let (journal, key) = crate::agent::session()?;
    if let Err(why) = run_client(&socket_path(&journal), &key, io::stdin(), io::stdout()) {
        eprintln!("{why}");
        std::process::exit(1);
    }
    Ok(())
}

fn run_client(socket: &Path, key: &str, mut input: impl io::Read + Send + 'static, mut output: impl io::Write) -> Result<(), String> {
    let stream = std::os::unix::net::UnixStream::connect(socket).map_err(|_| NO_WORKSPACE.to_string())?;
    let mut hello = serde_json::to_vec(&json!({ "launch": key })).map_err(|_| NO_ANSWER.to_string())?;
    hello.push(b'\n');
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    (&stream).write_all(&hello).map_err(|_| NO_WORKSPACE.to_string())?;
    let mut reader = io::BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut first = Vec::new();
    (&mut reader).take(4096).read_until(b'\n', &mut first).map_err(|_| NO_ANSWER.to_string())?;
    let first: Value = serde_json::from_slice(&first).map_err(|_| NO_ANSWER.to_string())?;
    if let Some(refused) = first["refused"].as_str() {
        return Err(refused.to_string());
    }
    if first["ok"] != true {
        return Err(NO_ANSWER.into());
    }
    let _ = stream.set_read_timeout(None);
    let mut upstream = stream;
    std::thread::spawn(move || {
        let _ = io::copy(&mut input, &mut upstream);
        let _ = upstream.shutdown(std::net::Shutdown::Write);
    });
    loop {
        let chunk = match reader.fill_buf() {
            Ok([]) | Err(_) => return Ok(()),
            Ok(chunk) => chunk,
        };
        let n = chunk.len();
        if output.write_all(chunk).and_then(|()| output.flush()).is_err() {
            return Ok(());
        }
        reader.consume(n);
    }
}

// MARK: The bridge's side

fn bot_of(who: Option<Who>) -> Result<String, &'static str> {
    match who {
        Some(Who::Bot(bot)) => Ok(bot.id),
        Some(Who::Helper) => Err(HELPERS),
        _ => Err(NOT_A_BOT),
    }
}

/// Opens `browser.sock` next to the journal for the agents' `mcp-browser`.
pub(crate) fn listen(w: Workspace) -> io::Result<()> {
    let path = socket_path(w.history.file());
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
        Ok(_) => return Err(io::Error::other("Browser socket path is not a socket")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // The journal directory is private and held by the workspace's exclusive lock.
    let listener = UnixListener::bind(path)?;
    let data = super::data(&w).to_path_buf();
    let boxes = w.browser_boxes.clone();
    let lookup: Lookup = Arc::new(move |key| {
        let who = w.history.db().ok().and_then(|db| crate::bots::of_launch(&db, key).ok());
        bot_of(who)
    });
    serve_on(listener, lookup, boxes, data);
    Ok(())
}

fn serve_on(listener: UnixListener, lookup: Lookup, boxes: Arc<Boxes>, data: PathBuf) {
    let slots = Arc::new(Semaphore::new(SESSIONS));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let (lookup, boxes, data) = (lookup.clone(), boxes.clone(), data.clone());
            tokio::spawn(async move {
                let _slot = slot;
                serve(stream, lookup, boxes, data).await;
            });
        }
    });
}

#[derive(Deserialize)]
struct Hello {
    launch: String,
}

async fn serve(stream: UnixStream, lookup: Lookup, boxes: Arc<Boxes>, data: PathBuf) {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let mut first = Vec::new();
    let hello = timeout(HELLO_WAIT, (&mut read).take(HELLO_LIMIT as u64).read_until(b'\n', &mut first)).await;
    if !matches!(hello, Ok(Ok(_))) {
        return;
    }
    let bot = match serde_json::from_slice::<Hello>(&first) {
        Ok(hello) => lookup(&hello.launch),
        Err(_) => Err(NOT_A_BOT),
    };
    let bot = match bot {
        Ok(bot) => bot,
        Err(refused) => {
            let _ = send(&mut write, &json!({ "refused": refused })).await;
            return;
        }
    };
    if send(&mut write, &json!({ "ok": true })).await.is_err() {
        return;
    }
    let (from_client, mut client_lines) = mpsc::channel(4);
    let _reader = Reader(tokio::spawn(read_lines(read, 0, from_client)));
    let (box_tx, mut box_lines) = mpsc::channel(4);
    let key = crate::desktop::Screen::Box { bot: bot.clone() }.key();
    let mut relay = Relay { bot, key, boxes, data, write, box_tx, upstream: None, connections: 0, initialize: None, initialized: None };
    loop {
        tokio::select! {
            biased;
            line = box_lines.recv() => {
                let Some(line) = line else { return };
                if !relay.from_box(line).await {
                    return;
                }
            }
            line = client_lines.recv() => {
                let Some((_, Line::Data(line))) = line else { return };
                // A box that closed meanwhile is noticed before the message goes out.
                while let Ok(line) = box_lines.try_recv() {
                    if !relay.from_box(line).await {
                        return;
                    }
                }
                if !relay.from_client(line, &mut box_lines).await {
                    return;
                }
            }
        }
    }
}

enum Line {
    Data(Vec<u8>),
    Closed,
    TooLong,
}

/// Reads one line of at most `LINE_LIMIT` bytes, without its newline.
async fn read_line(read: &mut (impl AsyncBufRead + Unpin), buf: &mut Vec<u8>) -> Line {
    buf.clear();
    match (&mut *read).take(LINE_LIMIT as u64 + 1).read_until(b'\n', buf).await {
        Ok(0) | Err(_) => Line::Closed,
        Ok(_) if buf.last() == Some(&b'\n') => {
            buf.pop();
            Line::Data(std::mem::take(buf))
        }
        Ok(_) if buf.len() > LINE_LIMIT => Line::TooLong,
        // The last line, cut off by the end of the stream.
        Ok(_) => Line::Data(std::mem::take(buf)),
    }
}

/// Sends each line of `read` tagged with `connection`, ending with `Closed` or `TooLong`.
async fn read_lines(mut read: impl AsyncBufRead + Unpin, connection: u64, lines: mpsc::Sender<(u64, Line)>) {
    let mut buf = Vec::new();
    loop {
        let line = read_line(&mut read, &mut buf).await;
        let last = !matches!(line, Line::Data(_));
        if lines.send((connection, line)).await.is_err() || last {
            return;
        }
    }
}

/// A reading task that stops with its owner.
struct Reader(JoinHandle<()>);
impl Drop for Reader {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Upstream {
    write: tcp::OwnedWriteHalf,
    connection: u64,
    _reader: Reader,
    _held: super::ToolHeld,
}

struct Relay {
    bot: String,
    /// The box's screen key, held while a person has control.
    key: String,
    boxes: Arc<Boxes>,
    data: PathBuf,
    write: unix::OwnedWriteHalf,
    box_tx: mpsc::Sender<(u64, Line)>,
    upstream: Option<Upstream>,
    connections: u64,
    /// The client's own `initialize` and `notifications/initialized`, replayed to a restarted box.
    initialize: Option<Value>,
    initialized: Option<Vec<u8>>,
}

async fn send<W: AsyncWriteExt + Unpin>(write: &mut W, message: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(message)?;
    bytes.push(b'\n');
    write.write_all(&bytes).await
}

async fn send_line<W: AsyncWriteExt + Unpin>(write: &mut W, line: &[u8]) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line);
    bytes.push(b'\n');
    write.write_all(&bytes).await
}

fn tool_error(id: &Value, text: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}],"isError":true}})
}

fn could_not_start(why: String) -> String {
    if why.starts_with("The browser box could not start") { why } else { format!("The browser box could not start: {why}") }
}

impl Relay {
    /// Handles one line from the box; false ends the session.
    async fn from_box(&mut self, (connection, line): (u64, Line)) -> bool {
        if self.upstream.as_ref().is_none_or(|up| up.connection != connection) {
            return true; // From a connection already let go.
        }
        match line {
            Line::Data(line) => send_line(&mut self.write, &line).await.is_ok(),
            Line::Closed => {
                self.upstream = None;
                true
            }
            Line::TooLong => false,
        }
    }

    /// Handles one line from the agent; false ends the session.
    async fn from_client(&mut self, line: Vec<u8>, box_lines: &mut mpsc::Receiver<(u64, Line)>) -> bool {
        let message: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
        let method = message.get("method").and_then(Value::as_str).map(str::to_owned);
        let id = message.get("id").filter(|id| !id.is_null()).cloned();
        match method.as_deref() {
            Some("initialize") => self.initialize = Some(message.clone()),
            Some("notifications/initialized") => self.initialized = Some(line.clone()),
            _ => {}
        }
        let call = method.as_deref() == Some("tools/call");
        if call && let Some(id) = &id && crate::desktop::controlled(&self.key) {
            return send(&mut self.write, &tool_error(id, PAUSED)).await.is_ok();
        }
        let mut why = String::new();
        // A write that fails finds a box that went away: one fresh connection is tried.
        for _ in 0..2 {
            if self.upstream.is_none()
                && let Err(failed) = self.reconnect(method.as_deref(), box_lines).await
            {
                why = failed;
                break;
            }
            let Some(up) = self.upstream.as_mut() else { break };
            if send_line(&mut up.write, &line).await.is_ok() {
                if call {
                    self.boxes.touch(&self.bot);
                }
                return true;
            }
            self.upstream = None;
            why = "the connection to the box was lost.".into();
        }
        let why = could_not_start(why);
        // Notifications and the agent's own replies have no one to answer; they are dropped.
        let answer = match (&id, method) {
            (Some(id), Some(_)) if call => tool_error(id, &why),
            (Some(id), Some(_)) => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":why}}),
            _ => return true,
        };
        send(&mut self.write, &answer).await.is_ok()
    }

    /// Connects to the box (starting it if needed) and replays the session's opening to it,
    /// unless the message about to go out is that opening itself.
    async fn reconnect(&mut self, method: Option<&str>, box_lines: &mut mpsc::Receiver<(u64, Line)>) -> Result<(), String> {
        let stream = self.boxes.connect(&self.data, &self.bot, Service::Tool).await?;
        // Taken only now that a box runs, so it counts on that box.
        let held = self.boxes.tool(&self.bot);
        self.connections += 1;
        let connection = self.connections;
        let (read, write) = stream.into_split();
        let reader = Reader(tokio::spawn(read_lines(BufReader::new(read), connection, self.box_tx.clone())));
        self.upstream = Some(Upstream { write, connection, _reader: reader, _held: held });
        let replayed = self.replay(method, connection, box_lines).await;
        if replayed.is_err() {
            self.upstream = None;
        }
        replayed
    }

    async fn replay(&mut self, method: Option<&str>, connection: u64, box_lines: &mut mpsc::Receiver<(u64, Line)>) -> Result<(), String> {
        if method == Some("initialize") {
            return Ok(());
        }
        let Some(mut initialize) = self.initialize.clone() else { return Ok(()) };
        let lost = || "the browser box did not answer.".to_string();
        let id = Value::String(format!("swarmhub-replay-{connection}"));
        initialize["id"] = id.clone();
        let up = self.upstream.as_mut().ok_or_else(lost)?;
        send(&mut up.write, &initialize).await.map_err(|_| lost())?;
        let answered = timeout(REPLAY_WAIT, async {
            loop {
                match box_lines.recv().await {
                    Some((from, _)) if from != connection => continue,
                    Some((_, Line::Data(line))) => {
                        let reply: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
                        if reply.get("id") == Some(&id) {
                            return Ok(());
                        }
                        // Anything else the box says meanwhile (logs) still reaches the agent.
                        send_line(&mut self.write, &line).await.map_err(|_| lost())?;
                    }
                    _ => return Err(lost()),
                }
            }
        })
        .await;
        answered.map_err(|_| lost())??;
        if method != Some("notifications/initialized")
            && let Some(initialized) = &self.initialized
        {
            let up = self.upstream.as_mut().ok_or_else(lost)?;
            send_line(&mut up.write, initialized).await.map_err(|_| lost())?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
