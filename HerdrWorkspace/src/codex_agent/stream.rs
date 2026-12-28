//! Codex replies as they are written.
//!
//! Codex has no hook for unfinished text, but its app server sends every client of a conversation the text a
//! message gains (`item/agentMessage/delta`), and its terminal UI can run against an app server
//! (`codex --remote`). So `run-codex` starts a private app server for the session, with the hook settings it would
//! otherwise have given the UI, and starts the UI against it. This process stays beside them: it joins the UI's
//! conversation as a second client and passes the text of the message being written to the workspace's live
//! socket, the one OpenCode's plugin writes to. `/draft` and the event streams read it from there.
//!
//! The terminal still shows Codex's own UI, and everything a person or the workspace does goes through it as
//! before: tasks, steering, the stop key, approvals. This client only listens. It never answers a request the
//! server sends, so the UI stays the one that decides.
//!
//! If the app server does not come up, `run-codex` starts Codex the way it did before and the reply appears whole.

pub(super) mod children;
pub(crate) mod health;

use crate::session_usage as usage;

use crate::agent::session;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::OsString,
    fs::{self, DirBuilder},
    io::{self, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::oneshot,
    time::{Instant, interval, sleep_until, timeout},
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

/// `SWARMHUB_CODEX_STREAM=off` starts Codex without the app server.
const SWITCH: &str = "SWARMHUB_CODEX_STREAM";
const LOG: &str = "SWARMHUB_CODEX_STREAM_LOG";
pub(crate) const COMMAND: &str = "codex-stream";
/// How long `run-codex` waits for the app server to listen before it starts Codex without one, in seconds:
/// `SWARMHUB_CODEX_STREAM_WAIT`, within these bounds.
///
/// The server listens in under a second while Codex's own files are in memory, however busy the processor is.
/// When the machine has dropped them (its saved-session databases are some hundred megabytes) and the disk is
/// busy, listening took 2 to 17 seconds, and the terminal UI reported its status about 40 seconds after the
/// start whenever the server had listened in time. Herdr Core holds the first task for 60 seconds from the
/// start. A server that has not listened by now is given up, which leaves the old start the rest of them.
const WAIT: &str = "SWARMHUB_CODEX_STREAM_WAIT";
const WAIT_SECONDS: u64 = 20;
const WAIT_BOUNDS: std::ops::RangeInclusive<u64> = 1..=45;
/// How often `run-codex` looks whether the server listens.
const LOOK: Duration = Duration::from_millis(20);
/// A note on why a session started without the app server is kept this long.
const NOTE_KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// The workspace keeps at most this much of a reply so far (`live_reply`).
const TEXT_LIMIT: usize = 32 * 1024;
/// Text is passed on at most this often, however fast it arrives.
const PACE: Duration = Duration::from_millis(60);
const FEED_WAIT: Duration = Duration::from_millis(200);
/// A conversation can only be joined once its first turn is on disk, a moment after it turns active.
const JOIN_AGAIN: Duration = Duration::from_millis(150);
const JOIN_TRIES: u8 = 40;
const RECONNECT: Duration = Duration::from_secs(2);
/// Until the server has answered once, ask more often.
const FIRST_CONNECT: Duration = Duration::from_millis(100);
const REMEMBERED: usize = 256;

/// Notifications this client has no use for. Leaving them out keeps a long command's output off the socket.
const UNUSED: &[&str] = &[
    "item/commandExecution/outputDelta",
    "item/commandExecution/terminalInteraction",
    "item/fileChange/outputDelta",
    "item/fileChange/patchUpdated",
    "item/reasoning/summaryPartAdded",
    "item/reasoning/textDelta",
    "item/plan/delta",
    "item/mcpToolCall/progress",
    "turn/diff/updated",
    "turn/moderationMetadata",
    "hook/started",
    "hook/completed",
];

type Failed = Box<dyn std::error::Error>;
type Connection = WebSocketStream<UnixStream>;

fn address(socket: &Path) -> String {
    format!("unix://{}", socket.display())
}

fn wait(asked: Option<&str>) -> Duration {
    let seconds = asked
        .and_then(|seconds| seconds.trim().parse::<u64>().ok())
        .map_or(WAIT_SECONDS, |seconds| {
            seconds.clamp(*WAIT_BOUNDS.start(), *WAIT_BOUNDS.end())
        });
    Duration::from_secs(seconds)
}

fn folder(journal: &Path) -> PathBuf {
    journal.with_file_name("codex-stream")
}

/// The file that says why the session with this launch key shows its replies whole. The name is a digest:
/// the launch key itself stays out of file names.
fn note_path(journal: &Path, key: &str) -> PathBuf {
    let digest = Sha256::new()
        .chain_update(b"swarmhub-codex-stream-v1\0")
        .chain_update(key.as_bytes())
        .finalize();
    let name: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    folder(journal).join(format!("{name}.whole"))
}

/// Why this session's replies arrive whole, when it started without the app server. The workspace shows it
/// with the agent (`reply_arrives_whole`), so the question can be answered after the fact.
pub(crate) fn whole_reason(journal: &Path, key: &str) -> Option<String> {
    let reason = fs::read_to_string(note_path(journal, key)).ok()?;
    let reason: String = reason
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    (!reason.is_empty()).then_some(reason)
}

fn prepare_folder(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    // Recursive creation leaves an existing directory's permissions unchanged.
    crate::dispatch::structured::private_dir(path)
}

/// Leaves the reason where the workspace finds it, and in the log when there is one.
pub(super) fn starts_whole(journal: &Path, key: &str, reason: &str) {
    if prepare_folder(&folder(journal)).is_ok() {
        let _ = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(note_path(journal, key))
            .and_then(|mut file| file.write_all(reason.as_bytes()));
    }
    logged(&format!("replies arrive whole: {reason}"));
}

/// One line in the file `SWARMHUB_CODEX_STREAM_LOG` names, from `run-codex` itself.
fn logged(text: &str) {
    let Some(path) = env::var_os(LOG).filter(|path| Path::new(path).is_absolute()) else {
        return;
    };
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
    {
        let _ = writeln!(file, "run-codex {}: {text}", std::process::id());
    }
}

fn secure_socket(socket: &Path) -> io::Result<PathBuf> {
    use crate::dispatch::structured;
    use std::os::unix::fs::PermissionsExt;
    let resolved = fs::canonicalize(socket)?;
    // bind(2) can leave a 0755 socket under umask 022. Only its private parent
    // and ownership can be relied on until we tighten the socket itself.
    structured::owned_socket(&resolved)?;
    fs::set_permissions(&resolved, fs::Permissions::from_mode(0o600))?;
    structured::private_socket(&resolved)?;
    Ok(resolved)
}

fn listening(socket: &Path) -> io::Result<bool> {
    match secure_socket(socket) {
        Ok(path) => Ok(std::os::unix::net::UnixStream::connect(path).is_ok()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Starts the app server and this follower for a session. Returns the address the terminal UI connects to,
/// or `None` when Codex has to start the old way; why is then left for the workspace (`whole_reason`).
pub(super) fn start(journal: &Path, key: &str, exe: &str, hooks: &[String]) -> Option<String> {
    start_with_wait(journal, key, exe, hooks, wait(env::var(WAIT).ok().as_deref()))
}

fn start_with_wait(
    journal: &Path,
    key: &str,
    exe: &str,
    hooks: &[String],
    wait: Duration,
) -> Option<String> {
    if env::var(SWITCH).as_deref() == Ok("off") {
        starts_whole(
            journal,
            key,
            "the template turns live replies off (SWARMHUB_CODEX_STREAM=off).",
        );
        return None;
    }
    let begun = std::time::Instant::now();
    let fail = |reason: &str| {
        starts_whole(journal, key, reason);
        None
    };
    let folder = folder(journal);
    if prepare_folder(&folder).is_err() {
        return fail("the workspace's data folder could not hold the app server's socket.");
    }
    let launcher = std::process::id();
    forget_ended(&folder);
    let socket = note_path(journal, key).with_extension("sock");
    if socket
        .to_str()
        .is_none_or(|path| path.contains(char::is_whitespace))
    {
        return fail(
            "the workspace's data folder has a name Codex cannot be given as a socket address.",
        );
    }
    let Ok(mut follower) = crate::no_token(&mut Command::new(exe))
        .arg(COMMAND)
        .arg(launcher.to_string())
        .arg(&socket)
        .args(hooks)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log())
        // Its own group: the terminal's foreground group stays Codex's UI alone.
        .process_group(0)
        .spawn()
    else {
        return fail("the follower beside Codex could not be started.");
    };
    // The terminal UI only needs the server to listen. The follower joins on its own, a moment later.
    let reason = loop {
        match listening(&socket) {
            Ok(true) => {
                logged(&format!(
                    "the app server listened after {} ms",
                    begun.elapsed().as_millis()
                ));
                return Some(address(&socket));
            }
            Ok(false) => {}
            Err(_) => break "Codex's app server socket is not private.".to_owned(),
        }
        if !matches!(follower.try_wait(), Ok(None)) {
            break "Codex's app server ended before it listened.".to_owned();
        }
        if begun.elapsed() >= wait {
            break format!(
                "Codex's app server did not listen within {} seconds, so Codex was started without it.",
                wait.as_secs()
            );
        }
        std::thread::sleep(LOOK);
    };
    let _ = follower.kill();
    let _ = follower.wait();
    let _ = fs::remove_file(&socket);
    fail(&reason)
}

/// Where the follower and its app server may write why something failed: the file `SWARMHUB_CODEX_STREAM_LOG`
/// names, or nowhere.
fn log() -> Stdio {
    env::var_os(LOG)
        .filter(|path| Path::new(path).is_absolute())
        .and_then(|path| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(path)
                .ok()
        })
        .map_or_else(Stdio::null, Stdio::from)
}

/// Removes the socket names of sessions whose process is gone (one that was killed could not remove its own)
/// and the notes of sessions long over.
fn forget_ended(folder: &Path) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.strip_suffix(".sock"))
            .and_then(|pid| pid.parse::<libc::pid_t>().ok());
        if let Some(pid) = pid.filter(|pid| *pid > 0)
            && unsafe { libc::kill(pid, 0) } != 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            let _ = fs::remove_file(entry.path());
        }
        let old_note = name.to_str().is_some_and(|name| name.ends_with(".whole"))
            && entry
                .metadata()
                .and_then(|file| file.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > NOTE_KEPT));
        if old_note {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Ends the app server with this process, and removes the socket's name.
struct Server {
    pid: libc::pid_t,
    socket: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        unsafe { libc::kill(self.pid, libc::SIGTERM) };
        let _ = fs::remove_file(&self.socket);
    }
}

/// Linux ends this process, and the app server it starts, when their parent ends. macOS has no such call: there
/// this process looks every second whether `run-codex` is still its parent (`orphaned`), and ends the app server
/// when it is told to end itself (`platform::end_on_signal`).
fn end_with_parent() -> io::Result<()> {
    crate::platform::end_with_parent(libc::SIGTERM)
}

/// `swarmhub-herdr codex-stream LAUNCHER SOCKET HOOK...`: the process beside Codex's terminal UI.
pub async fn run() -> Result<(), Failed> {
    const USAGE: &str = "run-codex starts this command. It is not meant to be run by hand.";
    let (journal, key) = session()?;
    let mut args = env::args_os().skip(2);
    let launcher: libc::pid_t = args
        .next()
        .and_then(|pid| pid.to_str()?.parse().ok())
        .ok_or(USAGE)?;
    let socket = args.next().map(PathBuf::from).ok_or(USAGE)?;
    let hooks: Vec<OsString> = args.collect();
    // `run-codex` becomes the terminal UI. When that ends, so does this process and the app server.
    end_with_parent()?;
    let orphaned = || unsafe { libc::getppid() } != launcher;
    if orphaned() || !socket.is_absolute() {
        return Err(USAGE.into());
    }
    crate::dispatch::structured::private_dir(socket.parent().ok_or(USAGE)?)?;
    let _ = fs::remove_file(&socket);
    let mut command = super::executable();
    command
        .env_remove(crate::runtimes::MODEL_ENV)
        .env_remove(crate::runtimes::EFFORT_ENV)
        .env_remove(crate::TOKEN_ENV);
    for hook in &hooks {
        command.arg("-c").arg(hook);
    }
    command
        .args(["app-server", "--listen"])
        .arg(address(&socket))
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    unsafe { command.pre_exec(end_with_parent) };
    let mut process = command.spawn()?;
    let _server = Server {
        pid: process.id() as libc::pid_t,
        socket: socket.clone(),
    };
    crate::platform::end_on_signal(process.id() as libc::pid_t);
    let (exited, mut ended) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = process.wait();
        let _ = exited.send(());
    });

    let mut follower = Follower { launch_key: key.clone(), ..Default::default() };
    let child_writer = children::Writer::new(journal.clone(), key.clone());
    let mut feed = Feed {
        path: journal.with_file_name("replies.sock"),
        key,
        socket: None,
    };
    let mut alive = interval(Duration::from_secs(1));
    let mut flush_at: Option<Instant> = None;
    // `run-codex` starts the terminal UI as soon as the server listens. This client joins when the server
    // answers it, however long that takes: a conversation that began meanwhile is joined from the list.
    let mut connection: Option<Connection> = None;
    let mut connect_again = FIRST_CONNECT;
    let mut reconnect_at = Instant::now();
    let mut direct_root_state = DirectRootState::Pending;
    let mut direct_root_lookup: Option<tokio::task::JoinHandle<DirectRootState>> = None;
    loop {
        let join_at = follower.retries.first().map(|(at, _, _)| *at);
        tokio::select! {
            _ = &mut ended => return Ok(()),
            _ = alive.tick() => {
                if orphaned() { return Ok(()); }
                feed.flush_health(&mut follower).await;
                if connection.is_some() {
                    let mut requests = follower.read_children();
                    match &direct_root_state {
                        DirectRootState::Bound(root) => {
                            requests.extend(follower.attach_direct(root));
                        }
                        DirectRootState::Pending if direct_root_lookup.is_none() => {
                            let j = journal.clone();
                            let k = feed.key.clone();
                            direct_root_lookup = Some(tokio::task::spawn_blocking(move || {
                                direct_root_state_query(&j, &k)
                            }));
                        }
                        _ => {}
                    }
                    send_all(&mut connection, requests).await;
                }
            },
            looked = async {
                match direct_root_lookup.as_mut() {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            }, if direct_root_lookup.is_some() => {
                direct_root_lookup = None;
                if let Ok(state) = looked {
                    direct_root_state = state;
                    if connection.is_some()
                        && let DirectRootState::Bound(ref root) = direct_root_state
                    {
                        let requests = follower.attach_direct(root);
                        send_all(&mut connection, requests).await;
                    }
                }
            },
            message = next(&mut connection) => {
                let requests = match message {
                    Some(text) => {
                        let requests = follower.heard(&text);
                        feed.flush_health(&mut follower).await;
                        if let Some(child) = follower.children.snapshot.take() {
                            child_writer.put(child);
                        }
                        for change in [follower.usage.take(), follower.model_change.take()].into_iter().flatten() {
                            if let Err(error) = change.save(&journal, &feed.key) {
                                note(&format!("Could not save Codex session telemetry: {error}"));
                            }
                        }
                        if let Some(snapshot) = follower.quota.take()
                            && let Err(error) = crate::ai_quota::save_codex(&journal, &feed.key, &snapshot)
                        {
                            note(&format!("Could not save Codex usage limits: {error}"));
                        }
                        if let Some(command) = follower.command.take() {
                            feed.show_command(&command).await;
                        }
                        if let Some(steps) = follower.steps.take() {
                            feed.show_steps(&steps).await;
                        }
                        if follower.reviewer.is_some() || follower.review_event.is_some() || follower.sandbox.is_some() || follower.policy.is_some() {
                            save_review(&journal, &feed.key, follower.reviewer.take(), follower.review_event.take(), follower.sandbox.take(), follower.policy.take());
                        }
                        if let Some((turn, answer)) = follower.completed.take()
                            && let Err(error) = super::save_reply(&journal, &feed.key, Some(&turn), &answer)
                        {
                            note(&format!("Could not save completed Codex turn: {error}"));
                        }
                        requests
                    }
                    None => {
                        // The UI may still be using the server: leave it running and try to listen again.
                        connection = None;
                        reconnect_at = Instant::now() + RECONNECT;
                        flush_at = None;
                        feed.show(None).await;
                        Vec::new()
                    }
                };
                send_all(&mut connection, requests).await;
            }
            () = wait_until(join_at) => {
                let requests = follower.join_again();
                send_all(&mut connection, requests).await;
            }
            () = wait_until(flush_at) => {
                flush_at = None;
                follower.changed = false;
                feed.show(follower.reply.as_ref()).await;
            }
            () = sleep_until(reconnect_at), if connection.is_none() => {
                connection = connect(&socket).await;
                reconnect_at = Instant::now() + connect_again;
                if connection.is_some() {
                    connect_again = RECONNECT;
                    follower.reset_connection();
                    flush_at = None;
                    feed.show(None).await;
                    let mut requests = follower.list_threads();
                    match &direct_root_state {
                        DirectRootState::Bound(root) => {
                            requests.extend(follower.attach_direct(root));
                        }
                        DirectRootState::Pending if direct_root_lookup.is_none() => {
                            let j = journal.clone();
                            let k = feed.key.clone();
                            direct_root_lookup = Some(tokio::task::spawn_blocking(move || {
                                direct_root_state_query(&j, &k)
                            }));
                        }
                        _ => {}
                    }
                    requests.extend(follower.read_quota());
                    send_all(&mut connection, requests).await;
                }
            }
        }
        if follower.changed && flush_at.is_none() {
            flush_at = Some(Instant::now() + PACE);
        }
    }
}

async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The next text message, or `None` when the connection is over (or there is none: then this never returns).
async fn next(connection: &mut Option<Connection>) -> Option<String> {
    let Some(open) = connection else {
        return std::future::pending().await;
    };
    loop {
        match open.next().await? {
            Ok(Message::Text(text)) => return Some(text.as_str().to_owned()),
            Ok(Message::Close(_)) | Err(_) => return None,
            // Pings are answered by the library; nothing else carries a message.
            Ok(_) => {}
        }
    }
}

async fn send_all(connection: &mut Option<Connection>, requests: Vec<Value>) {
    for request in requests {
        let Some(open) = connection else {
            return;
        };
        if open.send(Message::text(request.to_string())).await.is_err() {
            *connection = None;
        }
    }
}

/// Connects and introduces this client. `None` while the server is not ready.
async fn connect(socket: &Path) -> Option<Connection> {
    connect_with_settings(socket, false).await
}

async fn connect_with_settings(socket: &Path, experimental: bool) -> Option<Connection> {
    let hello = async {
        // Codex puts the socket itself under a short name and leaves a link at the path it was given.
        let resolved = fs::canonicalize(socket)?;
        crate::dispatch::structured::private_socket(&resolved)?;
        let stream = UnixStream::connect(resolved).await?;
        let (mut connection, _) =
            tokio_tungstenite::client_async("ws://localhost/", stream).await?;
        // A server that does not know one of the names to leave out still gets a client: ask again without them.
        for leave_out in [Some(UNUSED), None] {
            let request = json!({"id":0,"method":"initialize","params":{
                "clientInfo":{"name":"swarmhub-herdr","title":"SwarmHub","version":env!("CARGO_PKG_VERSION")},
                "capabilities":{"experimentalApi":experimental,"requestAttestation":false,
                                "optOutNotificationMethods":leave_out},
            }});
            connection.send(Message::text(request.to_string())).await?;
            let accepted = loop {
                let message = connection.next().await.ok_or("closed")??;
                let Message::Text(text) = message else {
                    continue;
                };
                let answer: Value = serde_json::from_str(text.as_str())?;
                if answer["id"] == 0 && answer.get("method").is_none() {
                    break answer.get("result").is_some();
                }
            };
            if accepted {
                let ready = json!({"method":"initialized"});
                connection.send(Message::text(ready.to_string())).await?;
                return Ok::<_, Failed>(connection);
            }
        }
        Err("Codex's app server refused this client.".into())
    };
    match timeout(Duration::from_secs(5), hello).await {
        Ok(Ok(connection)) => Some(connection),
        Ok(Err(error)) => {
            // Until the server has made its socket there is nothing to say.
            let starting = error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound);
            if !starting {
                note(&error.to_string());
            }
            None
        }
        Err(_) => {
            note("Codex's app server did not answer the greeting.");
            None
        }
    }
}

/// The client puts a unique reference in the first user input of its turn. A follow-up
/// may only address that same input on this launch's private app server.
fn matching_turn<'a>(thread: &'a Value, reference: &str) -> Option<&'a str> {
    if other_conversation(thread) { return None; }
    let turn = thread["turns"].as_array()?.last()?;
    if reference == crate::CURRENT_TURN {
        return (turn["status"] == "inProgress").then(|| turn["id"].as_str()).flatten();
    }
    let marker = format!("[SwarmHub turn {reference}]");
    let first = turn["items"].as_array()?.iter().find(|item| item["type"] == "userMessage")?;
    (turn["status"] == "inProgress" && first["content"].as_array()?.iter().any(|part|
        part["text"].as_str().is_some_and(|text| text.lines().any(|line| line == marker))))
        .then(|| turn["id"].as_str()).flatten()
}

async fn rpc(connection: &mut Connection, id: u64, method: &str, params: Value) -> Result<Value, crate::ApiError> {
    use crate::{ApiError, core::Failure};
    connection.send(Message::text(json!({"id":id,"method":method,"params":params}).to_string()))
        .await.map_err(|_| Failure::Uncertain)?;
    while let Some(Ok(message)) = connection.next().await {
        if let Message::Text(text) = message
            && let Ok(reply) = serde_json::from_str::<Value>(&text)
            && reply.get("method").is_none() && reply["id"] == id {
            return reply.get("result").cloned().ok_or(ApiError::Conflict("The current turn refused the follow-up."));
        }
    }
    Err(Failure::Uncertain.into())
}

/// Change only the reviewer of the direct bot's root thread. Codex owns the sandbox,
/// existing approval requests and the decision made by its automatic reviewer.
pub(crate) async fn apply_saved_reviewer(history: &crate::history::History, bot: &str) {
    use crate::ApiError;
    let _ = timeout(Duration::from_secs(4), async {
        // A bot with no Codex session has no reviewer to change. That is no storage error, so none is logged.
        let key: Option<String> = {
            use rusqlite::OptionalExtension;
            let db = history.db()?;
            db.query_row(
                "SELECT j.launch_key FROM journal j JOIN bots b ON b.id=j.parent_bot_id
                 WHERE b.id=?1 AND j.agent=b.agent_name AND j.launch_key IS NOT NULL
                 AND j.document_read_only=0 AND j.launch_tool_review=0
                 AND json_extract(j.launch_runtime,'$.harness')='Codex' ORDER BY j.id DESC LIMIT 1",
                [bot], |row| row.get(0),
            ).optional().map_err(crate::history::StoreError::from)?
        };
        let Some(key) = key else {
            return Ok(());
        };
        let socket = note_path(history.file(), &key).with_extension("sock");
        let mut connection = connect_with_settings(&socket, true).await.ok_or(ApiError::Conflict("Codex is offline."))?;
        let threads = rpc(&mut connection, 1, "thread/loaded/list", json!({})).await?;
        let mut parent = None;
        for id in threads["data"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let read = rpc(&mut connection, 2, "thread/read", json!({"threadId":id,"includeTurns":false})).await?;
            if read["thread"]["id"] == id && !other_conversation(&read["thread"]) && parent.replace(id).is_some() {
                return Err(ApiError::Conflict("Several direct threads are active."));
            }
        }
        let thread = parent.ok_or(ApiError::Conflict("The direct thread has not started."))?;
        rpc(&mut connection, 3, "thread/resume", json!({"threadId":thread,"excludeTurns":true})).await?;
        loop {
            let settings = crate::bot_agent_settings::for_bot(&*history.db()?, bot).map_err(crate::history::StoreError::from)?;
            if settings.review_every_tool || settings.document_read_only { break; }
            let reviewer = if settings.auto_mode { "auto_review" } else { "user" };
            rpc(&mut connection, 4, "thread/settings/update", json!({"threadId":thread,"approvalsReviewer":reviewer})).await?;
            let effective = rpc(&mut connection, 5, "thread/resume", json!({"threadId":thread,"excludeTurns":true})).await?;
            if effective["approvalsReviewer"] != reviewer { break; }
            save_review(history.file(), &key, Some(reviewer), None, None, None);
            if crate::bot_agent_settings::for_bot(&*history.db()?, bot).map_err(crate::history::StoreError::from)?.auto_mode == settings.auto_mode { break; }
        }
        Ok::<(), ApiError>(())
    }).await;
}

pub(crate) fn has_socket(journal: &Path, key: &str) -> bool {
    note_path(journal, key).with_extension("sock").exists()
}

pub(crate) async fn steer(journal: &Path, key: &str, reference: &str, text: &str) -> Result<(), crate::ApiError> {
    use crate::{ApiError, core::Failure};
    timeout(Duration::from_secs(15), async {
        let socket = note_path(journal, key).with_extension("sock");
        let mut connection = connect(&socket).await.ok_or(ApiError::Conflict("This launch cannot receive live guidance."))?;
        let threads = rpc(&mut connection, 1, "thread/loaded/list", json!({})).await?;
        for thread in threads["data"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let read = rpc(&mut connection, 2, "thread/read", json!({"threadId":thread,"includeTurns":true})).await?;
            if let Some(turn) = matching_turn(&read["thread"], reference) {
                let result = rpc(&mut connection, 3, "turn/steer", json!({
                    "threadId":thread,"expectedTurnId":turn,"input":[{"type":"text","text":text}]
                })).await?;
                return if result["turnId"] == turn { Ok(()) } else { Err(Failure::Uncertain.into()) };
            }
        }
        Err(ApiError::Conflict("The intended turn is no longer available."))
    }).await.map_err(|_| Failure::Uncertain)?
}

/// Interrupt only the observed turn of a child in this launch's private Codex process.
pub(crate) async fn interrupt_child(
    journal: &Path, key: &str, child: &str, parent: &str, turn: &str,
) -> Result<(), crate::ApiError> {
    use crate::{ApiError, core::Failure};
    timeout(Duration::from_secs(15), async {
        let socket = note_path(journal, key).with_extension("sock");
        let mut connection = connect(&socket).await.ok_or(ApiError::Conflict("The Codex session has ended."))?;
        let result = rpc(&mut connection, 1, "thread/read", json!({"threadId":child,"includeTurns":true})).await?;
        let thread = &result["thread"];
        let current = thread["turns"].as_array().and_then(|turns| turns.last());
        if thread["id"] != child
            || thread["source"]["subAgent"]["thread_spawn"]["parent_thread_id"] != parent
            || !current.is_some_and(|t| t["id"] == turn && t["status"] == "inProgress")
        {
            return Err(ApiError::Conflict("This helper turn is no longer running."));
        }
        rpc(&mut connection, 2, "turn/interrupt", json!({"threadId":child,"turnId":turn})).await?;
        Ok(())
    }).await.map_err(|_| Failure::Uncertain)?
}

/// A line for whoever set `SWARMHUB_CODEX_STREAM_LOG`; otherwise standard error goes nowhere.
fn note(text: &str) {
    eprintln!("codex-stream {}: {text}", std::process::id());
}

/// The message Codex is writing.
#[derive(Debug, PartialEq)]
struct Reply {
    thread: String,
    item: String,
    text: String,
    /// Heard from its first word. A message joined halfway is shown once it is complete.
    whole: bool,
}

#[derive(Default)]
struct Follower {
    children: children::Children,
    launch_key: String,
    direct_root: Option<String>,
    command: Option<crate::tool_activity::Frame>,
    steps: Option<crate::live_reply::StepsUpdate>,
    usage: Option<usage::Change>,
    model_change: Option<usage::Change>,
    models: HashMap<String, String>,
    last_id: u64,
    sandbox: Option<&'static str>,
    policy: Option<&'static str>,
    reviewer: Option<&'static str>,
    review_event: Option<&'static str>,
    /// Requests to join a conversation that have no answer yet, by request id, with the tries so far.
    joining: HashMap<u64, (String, u8)>,
    joined: HashSet<String>,
    /// Conversations that are not the person's: Codex's own short-lived ones, and those of its sub-agents.
    skipped: HashSet<String>,
    retries: Vec<(Instant, String, u8)>,
    listing: Option<u64>,
    /// The request for the account's usage limits, sent on each connection.
    quota_read: Option<u64>,
    /// A usage-limit snapshot to save (`crate::ai_quota`).
    quota: Option<Value>,
    // A completed final message can precede turn/completed, whose items are often empty.
    // Keep it separate from the preview, which can also contain partial text or commentary.
    // Providers may omit `phase` (`null`), so track whether `final_answer` was explicit.
    final_by_thread: HashMap<String, (String, String, bool)>,
    health_turns: HashMap<String, health::Turn>,
    health_detached: HashSet<String>,
    health_reads: HashMap<u64, (String, String)>,
    completed: Option<(String, String)>,
    reply: Option<Reply>,
    /// The reply changed since it was last shown.
    changed: bool,
}

#[derive(Deserialize)]
struct Heard {
    id: Option<Value>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
    result: Option<Value>,
    error: Option<Value>,
}

#[derive(Default, serde::Serialize)]
pub(crate) struct LaunchStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    session_usage: Option<usage::SessionUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_cap_cents: Option<i64>,
    document_read_only: bool,
    launch_tool_review: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    spend_refusals: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spend_refusal_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    codex_session_model: Option<String>,
    auto_restart_pending: bool,
    codex_sandbox: Option<String>,
    codex_policy: Option<String>,
    codex_reviewer: Option<String>,
    codex_review_event: Option<String>,
}

pub(crate) fn launch_status(history: &crate::history::History, key: Option<&str>) -> LaunchStatus {
    let Some(key) = key else { return LaunchStatus::default(); };
    let Ok(db) = history.reader() else { return LaunchStatus::default(); };
    let Ok(settings) = crate::bot_agent_settings::for_launch(&db, key) else { return LaunchStatus::default(); };
    let role = super::launch_role_from_db(&db, key);
    // Helper records lack launch_auto. Their observed full-access policy identifies an Auto
    // coding launch without changing the restart rules for legacy persistent bot sessions.
    db.query_row(
        "SELECT (?6 AND coalesce(codex_sandbox='danger-full-access', 0))
                OR coalesce(launch_auto != ?2,
                    CASE WHEN codex_sandbox='danger-full-access' AND codex_policy='never'
                              AND ?5
                         THEN NOT ?2
                         ELSE ?2 OR coalesce(at_ms < ?3, 0) END) OR launch_tool_review != ?4,
                codex_sandbox,codex_policy,codex_reviewer,codex_review_event,session_usage,codex_session_model,session_cap_cents,spend_refusals,spend_refusal_reason,document_read_only,launch_tool_review
         FROM journal WHERE launch_key=?1",
        rusqlite::params![key, settings.auto_mode, settings.auto_changed_ms, settings.review_every_tool,
            role == super::LaunchRole::CodingHelper, role == super::LaunchRole::ReviewHelper], |row| Ok(LaunchStatus {
            session_usage: row.get::<_, Option<String>>(5)?.and_then(|value| serde_json::from_str(&value).ok()),
            auto_restart_pending: row.get(0)?,
            codex_session_model: row.get(6)?,
            session_cap_cents: row.get(7)?,
            document_read_only: row.get(10)?,
            launch_tool_review: row.get(11)?,
            spend_refusals: row.get(8)?,
            spend_refusal_reason: row.get(9)?,
            codex_sandbox: row.get(1)?,
            codex_policy: row.get(2)?,
            codex_reviewer: row.get(3)?,
            codex_review_event: row.get(4)?,
        }),
    ).unwrap_or_default()
}

// Store only classifications derived from Codex's authenticated session, never command arguments or reasons.
fn save_review(journal: &Path, key: &str, reviewer: Option<&str>, event: Option<&str>, sandbox: Option<&str>, policy: Option<&str>) {
    if let Ok(db) = rusqlite::Connection::open_with_flags(journal,rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE) {
        let _ = crate::history::leave_checkpoints_to_the_server(&db);
        let _ = db.execute("UPDATE journal SET codex_reviewer=coalesce(?2,codex_reviewer),
            codex_review_event=coalesce(?3,codex_review_event),codex_sandbox=coalesce(?4,codex_sandbox),
            codex_policy=coalesce(?5,codex_policy) WHERE launch_key=?1",
            rusqlite::params![key,reviewer,event,sandbox,policy]);
    }
}

fn model_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| crate::runtimes::ModelAgent::Codex.accepts(id))
}

pub(crate) fn other_conversation(thread: &Value) -> bool {
    thread["ephemeral"] == true || !thread["parentThreadId"].is_null() || thread["source"].get("subAgent").is_some()
}

fn final_text(item: &Value) -> Option<(&str, bool)> {
    if item["type"] != "agentMessage" {
        return None;
    }
    let text = item["text"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= super::MAX_REPLY_BYTES)?;
    match item.get("phase") {
        Some(Value::String(phase)) if phase == "final_answer" => Some((text, true)),
        None | Some(Value::Null) => Some((text, false)),
        _ => None,
    }
}

fn final_from_items(items: &[Value]) -> Option<&str> {
    if let Some(explicit) = items
        .iter()
        .rev()
        .find_map(|item| final_text(item).and_then(|(text, explicit)| explicit.then_some(text)))
    {
        return Some(explicit);
    }
    // Legacy models/providers leave `phase` null; accept an agentMessage only when no tool item followed it.
    let terminal = items
        .iter()
        .rev()
        .find(|item| !matches!(item["type"].as_str(), Some("reasoning" | "plan")))?;
    final_text(terminal).map(|(text, _)| text)
}

impl Follower {
    fn request(&mut self, method: &str, params: Value) -> (u64, Value) {
        self.last_id += 1;
        (
            self.last_id,
            json!({"id":self.last_id,"method":method,"params":params}),
        )
    }

    fn configured(&mut self, thread: &str, value: Option<&str>) {
        if let Some(model) = value {
            if self.models.len() >= REMEMBERED && !self.models.contains_key(thread) { self.models.clear(); }
            self.models.insert(thread.to_owned(), model.to_owned());
            self.model_change = Some(usage::Change::Configured(thread.to_owned(), model.to_owned()));
        }
    }

    fn activate(&mut self, thread: &str) {
        self.usage = Some(usage::Change::Start(thread.to_owned(), self.models.get(thread).cloned()));
    }

    fn attach_direct(&mut self, thread: &str) -> Vec<Value> {
        if thread.is_empty() {
            return Vec::new();
        }
        let changed = self.direct_root.as_deref() != Some(thread);
        self.direct_root = Some(thread.to_owned());
        if changed {
            self.skipped.remove(thread);
        }
        self.join(thread, 0)
    }

    fn join(&mut self, thread: &str, tries: u8) -> Vec<Value> {
        if self.joined.contains(thread)
            || self.skipped.contains(thread)
            || self.joining.values().any(|(joining, _)| joining == thread)
            || self.retries.iter().any(|(_, waiting, _)| waiting == thread)
        {
            return Vec::new();
        }
        // Joining a running conversation changes nothing in it: no settings are sent, and no history is asked for.
        let (id, request) = self.request(
            "thread/resume",
            json!({"threadId":thread,"excludeTurns":true}),
        );
        self.joining.insert(id, (thread.to_owned(), tries));
        vec![request]
    }

    fn join_again(&mut self) -> Vec<Value> {
        let now = Instant::now();
        let due: Vec<_> = self
            .retries
            .extract_if(.., |(at, _, _)| *at <= now)
            .collect();
        due.into_iter()
            .flat_map(|(_, thread, tries)| self.join(&thread, tries))
            .collect()
    }

    /// After a lost connection: the conversations the server has open, to join the running ones again.
    fn list_threads(&mut self) -> Vec<Value> {
        let (id, request) = self.request("thread/loaded/list", json!({}));
        self.listing = Some(id);
        vec![request]
    }

    /// The account's usage limits, read once per connection; rolling updates follow as notifications.
    fn read_quota(&mut self) -> Vec<Value> {
        if self.quota_read.is_some() { return Vec::new(); }
        let (id, request) = self.request("account/rateLimits/read", json!({"excludeResetCreditDetails":true}));
        self.quota_read = Some(id);
        vec![request]
    }

    fn skip(&mut self, thread: &str) {
        if self.skipped.len() >= REMEMBERED {
            self.skipped.clear();
        }
        self.skipped.insert(thread.to_owned());
    }

    fn clear(&mut self, thread: &str) {
        if self
            .reply
            .as_ref()
            .is_some_and(|reply| reply.thread == thread)
        {
            self.reply = None;
            self.changed = true;
        }
    }

    fn reset_connection(&mut self) {
        let health_turns = std::mem::take(&mut self.health_turns);
        *self = Self {
            launch_key: std::mem::take(&mut self.launch_key),
            direct_root: std::mem::take(&mut self.direct_root),
            health_detached: health_turns.keys().cloned().collect(),
            health_turns,
            ..Self::default()
        };
    }

    fn observe_health(&mut self, method: &str, thread: &str, params: &Value) -> Option<Value> {
        let turn = match method {
            "turn/started" | "turn/completed" => params["turn"]["id"].as_str(),
            "error" | "item/completed" | "item/agentMessage/delta" | "item/reasoning/summaryTextDelta" => params["turnId"].as_str(),
            _ => None,
        }.filter(|id| super::valid_turn(id))?;
        // The first event after subscribing again can belong to a turn that began while
        // detached. Its identity still needs proof from the first user item or a turn read.
        let rejoined = self.health_detached.remove(thread);
        let replace = self.health_turns.get(thread).is_none_or(|old| {
            old.id != turn && (method == "turn/started" || rejoined)
        });
        if replace {
            if !self.health_turns.contains_key(thread) && self.health_turns.len() >= REMEMBERED {
                self.health_turns.clear();
                self.health_detached.clear();
                self.health_reads.clear();
            }
            self.health_reads.retain(|_, (old_thread, _)| old_thread != thread);
            self.health_turns.insert(thread.to_owned(), health::Turn::new(turn));
        }
        let current = self.health_turns.get_mut(thread)?;
        if current.id != turn { return None; }
        current.observe(method, params);
        let may_have_input = matches!(method, "error" | "turn/completed")
            || (method == "item/completed" && params["item"]["type"] == "userMessage");
        if may_have_input && current.needs_input()
            && !self.health_reads.values().any(|(old_thread, old_turn)| old_thread == thread && old_turn == turn)
        {
            let (id, request) = self.request("thread/turns/list", json!({
                "threadId": thread, "limit": 1, "sortDirection": "desc", "itemsView": "full"
            }));
            self.health_reads.insert(id, (thread.to_owned(), turn.to_owned()));
            return Some(request);
        }
        None
    }

    /// Takes one message from the server and returns the requests to send in answer.
    fn heard(&mut self, text: &str) -> Vec<Value> {
        let Ok(message) = serde_json::from_str::<Heard>(text) else {
            return Vec::new();
        };
        let Some(method) = message.method else {
            return self.answered(message.id, message.result, message.error);
        };
        if message.id.is_some() {
            if self.joined.contains(message.params["threadId"].as_str().unwrap_or(""))
                && matches!(method.as_str(), "item/commandExecution/requestApproval" | "item/permissions/requestApproval") {
                self.review_event = Some("human_requested");
            }
            // A question for the person (an approval, a form). The terminal UI answers it.
            return Vec::new();
        }
        let params = message.params;
        self.children.observe(&method, &params);
        let thread = params["threadId"].as_str().unwrap_or_default();
        // Never infer a turn's execution model from the launch arguments. The protocol supplies
        // a thread setting, and occasionally an explicit reroute that applies to just this turn.
        if self.joined.contains(thread) {
            let turn = match method.as_str() {
                "turn/started" => params["turn"]["id"].as_str(),
                "item/started" | "item/completed" if params["item"]["type"] == "agentMessage" => params["turnId"].as_str(),
                "model/rerouted" if model_id(&params["toModel"]).is_some() => params["turnId"].as_str(),
                _ => None,
            };
            if let Some(turn) = turn.filter(|id| super::valid_turn(id)) {
                self.model_change = Some(usage::Change::Turn {
                    thread: thread.to_owned(), turn: turn.to_owned(),
                    rerouted: model_id(&params["toModel"]).filter(|_| method == "model/rerouted").map(str::to_owned),
                });
            }
        }
        let health_request = self.joined.contains(thread)
            .then(|| self.observe_health(&method, thread, &params)).flatten();
        match method.as_str() {
            // Rolling updates omit accountId. Read the owner and limits in one response, including
            // after sign-in changes. Never attribute a notification to the last account we saw.
            "account/rateLimits/updated" | "account/updated" => return self.read_quota(),
            "thread/settings/updated" if self.joined.contains(thread) => {
                self.configured(thread, model_id(&params["threadSettings"]["model"]));
            }
            "item/autoApprovalReview/completed" if self.joined.contains(thread) && params["decisionSource"] == "agent" => {
                self.review_event = match params["review"]["status"].as_str() {
                    Some("approved") => Some("auto_approved"),
                    Some("denied") => Some("auto_denied"),
                    Some("timedOut" | "aborted") => Some("auto_incomplete"),
                    _ => None,
                };
            }
            "thread/started" => {
                if let Some(id) = params["thread"]["id"].as_str() {
                    if other_conversation(&params["thread"]) {
                        self.skip(id);
                    } else {
                        self.configured(id, model_id(&params["thread"]["model"]));
                        self.activate(id);
                        if self.direct_root.as_deref() == Some(id) {
                            return self.join(id, 0);
                        }
                    }
                }
            }
            "thread/status/changed" if params["status"]["type"] == "active" => {
                if self.joined.contains(thread) {
                    self.activate(thread);
                }
                return self.join(thread, 0);
            }
            "thread/closed" => {
                self.models.remove(thread);
                if self.joined.remove(thread) {
                    self.usage = Some(usage::Change::Close(thread.to_owned()));
                }
                self.final_by_thread.remove(thread);
                self.health_turns.remove(thread);
                self.health_detached.remove(thread);
                self.health_reads.retain(|_, (old_thread, _)| old_thread != thread);
                self.clear(thread);
            }
            "thread/tokenUsage/updated" if self.joined.contains(thread) => {
                if let Some(report) = usage::SessionUsage::codex(&params["tokenUsage"]) {
                    self.usage = Some(usage::Change::Report(thread.to_owned(), report));
                }
            }
            "turn/plan/updated" if self.joined.contains(thread) => {
                if let Some(steps) = crate::todo_steps::parse_tool_steps("update_plan", &params) {
                    let update = crate::live_reply::StepsUpdate {
                        key: self.launch_key.clone(),
                        steps,
                    };
                    if update.valid() {
                        self.steps = Some(update);
                    }
                }
            }
            "turn/started" if self.joined.contains(thread) => {
                self.activate(thread);
                self.final_by_thread.remove(thread);
                self.clear(thread);
            }
            "turn/completed" if self.joined.contains(thread) => {
                let candidate = self.final_by_thread.remove(thread);
                let turn = &params["turn"];
                if turn["status"] == "completed"
                    && let Some(id) = turn["id"].as_str().filter(|id| super::valid_turn(id))
                {
                    self.completed = turn["items"]
                        .as_array()
                        .and_then(|items| final_from_items(items.as_slice()))
                        .map(|text| (id.to_owned(), text.to_owned()))
                        .or_else(|| {
                            candidate
                                .filter(|(seen, _, _)| seen == id)
                                .map(|(seen, text, _)| (seen, text))
                        });
                }
                self.clear(thread);
            }
            "item/started" if self.joined.contains(thread) => {
                let item = &params["item"];
                self.command = crate::tool_activity::Frame::codex_command(&self.launch_key, item, false);
                if !matches!(
                    item["type"].as_str(),
                    Some("agentMessage" | "reasoning" | "plan")
                ) && self
                    .final_by_thread
                    .get(thread)
                    .is_some_and(|(_, _, explicit)| !*explicit)
                {
                    self.final_by_thread.remove(thread);
                }
                if item["type"] == "agentMessage"
                    && let Some(id) = item["id"].as_str()
                {
                    self.reply = Some(Reply {
                        thread: thread.to_owned(),
                        item: id.to_owned(),
                        text: item["text"].as_str().unwrap_or_default().to_owned(),
                        whole: true,
                    });
                    self.changed = true;
                }
            }
            "item/agentMessage/delta" if self.joined.contains(thread) => {
                let (Some(id), Some(delta)) = (params["itemId"].as_str(), params["delta"].as_str())
                else {
                    return Vec::new();
                };
                match &mut self.reply {
                    Some(reply) if reply.item == id => {
                        if reply.whole && reply.text.len() <= TEXT_LIMIT {
                            reply.text.push_str(delta);
                            self.changed = true;
                        }
                    }
                    // Joined in the middle of this message: its beginning was not heard.
                    _ => {
                        self.reply = Some(Reply {
                            thread: thread.to_owned(),
                            item: id.to_owned(),
                            text: String::new(),
                            whole: false,
                        });
                        self.changed = true;
                    }
                }
            }
            "item/completed" if self.joined.contains(thread) => {
                let item = &params["item"];
                self.command = crate::tool_activity::Frame::codex_command(&self.launch_key, item, true);
                if let Some((text, explicit)) = final_text(item)
                    && let Some(id) = params["turnId"].as_str().filter(|id| super::valid_turn(id))
                {
                    let keep_existing = !explicit
                        && self
                            .final_by_thread
                            .get(thread)
                            .is_some_and(|(seen, _, was_explicit)| seen == id && *was_explicit);
                    if !keep_existing {
                        self.final_by_thread.insert(
                            thread.to_owned(),
                            (id.to_owned(), text.to_owned(), explicit),
                        );
                    }
                }
                if item["type"] == "agentMessage"
                    && let (Some(id), Some(text)) = (item["id"].as_str(), item["text"].as_str())
                    && self.reply.as_ref().is_none_or(|reply| reply.item == id)
                {
                    self.reply = Some(Reply {
                        thread: thread.to_owned(),
                        item: id.to_owned(),
                        text: text.to_owned(),
                        whole: true,
                    });
                    self.changed = true;
                }
            }
            _ => {}
        }
        health_request.into_iter().collect()
    }

    fn answered(
        &mut self,
        id: Option<Value>,
        result: Option<Value>,
        error: Option<Value>,
    ) -> Vec<Value> {
        let Some(id) = id.as_ref().and_then(Value::as_u64) else {
            return Vec::new();
        };
        if let Some((thread, turn)) = self.health_reads.remove(&id) {
            if let Some(current) = self.health_turns.get_mut(&thread).filter(|current| current.id == turn)
                && let Some(data) = result.as_ref().and_then(|r| r["data"].as_array()).and_then(|rows| rows.first())
                && data["id"] == turn
            {
                current.read(data);
            }
            return Vec::new();
        }
        if self.children.answer(id, result.as_ref()) { return Vec::new(); }
        if self.quota_read == Some(id) {
            self.quota_read = None;
            self.quota = result;
            return Vec::new();
        }
        if self.listing == Some(id) {
            self.listing = None;
            let threads: Vec<String> = result
                .as_ref()
                .and_then(|result| result["data"].as_array())
                .into_iter()
                .flatten()
                .filter_map(|thread| thread.as_str().map(str::to_owned))
                .take(REMEMBERED)
                .collect();
            return threads
                .iter()
                .flat_map(|thread| {
                    let tries = if self.direct_root.as_deref() == Some(thread.as_str()) {
                        0
                    } else {
                        JOIN_TRIES - 1
                    };
                    self.join(thread, tries)
                })
                .collect();
        }
        let Some((thread, tries)) = self.joining.remove(&id) else {
            return Vec::new();
        };
        match result {
            Some(result) if other_conversation(&result["thread"]) => {
                self.children.see_thread(&result["thread"]);
                self.skip(&thread);
                let (_, leave) = self.request("thread/unsubscribe", json!({"threadId":thread}));
                vec![leave]
            }
            Some(result) => {
                self.sandbox = match result["sandbox"]["type"].as_str() {
                    Some("readOnly") => Some("read-only"),
                    Some("workspaceWrite") => Some("workspace-write"),
                    Some("dangerFullAccess") => Some("danger-full-access"),
                    _ => None,
                };
                self.policy = match result["approvalPolicy"].as_str() {
                    Some("on-request") => Some("on-request"),
                    Some("never") => Some("never"),
                    Some("untrusted") => Some("untrusted"),
                    _ if result["approvalPolicy"].get("granular").is_some() => Some("granular"),
                    _ => None,
                };
                self.reviewer = match result["approvalsReviewer"].as_str() {
                    Some("user") => Some("user"),
                    Some("auto_review" | "guardian_subagent") => Some("auto_review"),
                    _ => None,
                };
                if self.joined.len() >= REMEMBERED {
                    self.joined.clear();
                    self.final_by_thread.clear();
                }
                if result["thread"]["status"]["type"] == "active" {
                    self.activate(&thread);
                }
                if result["thread"]["id"].as_str() == Some(thread.as_str()) {
                    self.children.see_thread(&result["thread"]);
                    self.configured(&thread, model_id(&result["thread"]["model"]).or_else(|| model_id(&result["model"])));
                }
                self.joined.insert(thread);
                Vec::new()
            }
            // Not on disk yet, or not a conversation that can be joined.
            None if error.is_some() && tries + 1 < JOIN_TRIES => {
                self.retries
                    .push((Instant::now() + JOIN_AGAIN, thread, tries + 1));
                Vec::new()
            }
            None => Vec::new(),
        }
    }
}

/// The workspace's live socket: one connection while a reply is being written. Closing it takes the reply
/// so far away again, which is what the end of a turn means.
struct Feed {
    path: PathBuf,
    key: String,
    socket: Option<UnixStream>,
}

/// A message id as the workspace accepts it (`opencode_agent::valid_reply_id`).
fn reply_id(item: &str) -> String {
    let id: String = item
        .chars()
        .take(128)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if id.is_empty() { "reply".into() } else { id }
}

impl Feed {
    async fn flush_health(&self, follower: &mut Follower) {
        for turn in follower.health_turns.values_mut() {
            if let Some(health) = turn.update() {
                if !self.show_health(&health).await { break; }
                turn.sent(health);
            }
        }
    }

    async fn show_health(&self, health: &health::Health) -> bool {
        let Ok(mut line) = serde_json::to_vec(&json!({"key": self.key, "codex_health": health})) else { return false; };
        line.push(b'\n');
        matches!(timeout(FEED_WAIT, async {
            let mut socket = UnixStream::connect(&self.path).await?;
            socket.write_all(&line).await?;
            socket.read(&mut [0]).await
        }).await, Ok(Ok(1)))
    }

    // The live socket accepts each activity frame on a separate connection.
    async fn show_command(&self, frame: &crate::tool_activity::Frame) {
        let Ok(mut line) = serde_json::to_vec(frame) else { return };
        line.push(b'\n');
        let _ = timeout(FEED_WAIT, async {
            let mut socket = UnixStream::connect(&self.path).await?;
            socket.write_all(&line).await?;
            // The workspace closes this socket after applying the frame. Keep a following
            // final reply from overtaking the last activity event.
            socket.read(&mut [0]).await
        }).await;
    }

    async fn show_steps(&self, update: &crate::live_reply::StepsUpdate) {
        let Ok(mut line) = serde_json::to_vec(update) else { return };
        line.push(b'\n');
        let _ = timeout(FEED_WAIT, async {
            let mut socket = UnixStream::connect(&self.path).await?;
            socket.write_all(&line).await?;
            socket.read(&mut [0]).await
        }).await;
    }

    async fn show(&mut self, reply: Option<&Reply>) {
        let Some(reply) = reply.filter(|reply| reply.whole && !reply.text.trim().is_empty()) else {
            // Nothing to show: an empty message keeps what was there until text arrives or the turn ends.
            if reply.is_none() {
                self.socket = None;
            }
            return;
        };
        if reply.text.len() > TEXT_LIMIT {
            return;
        }
        let Ok(mut line) = serde_json::to_vec(
            &json!({"key":self.key,"id":reply_id(&reply.item),"text":reply.text}),
        ) else {
            return;
        };
        line.push(b'\n');
        let write = async {
            if self.socket.is_none() {
                self.socket = Some(UnixStream::connect(&self.path).await?);
            }
            match &mut self.socket {
                Some(socket) => socket.write_all(&line).await,
                None => Ok(()),
            }
        };
        // The workspace may be restarting. The next change tries again.
        if !matches!(timeout(FEED_WAIT, write).await, Ok(Ok(()))) {
            self.socket = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_provider_health_follows_only_the_marked_active_turn() {
        use health::State;
        let reference = "0b0c3f1e-1111-4222-8333-944455556666";
        let next = "42f4cd5f-2222-4222-8333-944455556666";
        let mut follower = Follower::default();
        follower.joined.insert(THREAD.into());
        let user = |reference| json!({"type":"userMessage","id":"user-1","content":[
            {"type":"text","text":format!("[SwarmHub turn {reference}]\nprivate prompt"),"text_elements":[]}
        ]});
        let start = |id| json!({"threadId":THREAD,"turn":{"id":id,"status":"inProgress","items":[]}});
        let retry = |thread, turn, message| json!({
            "threadId":thread,"turnId":turn,"willRetry":true,"error":{
                "message":message,"additionalDetails":"PRIVATE URL and token",
                "codexErrorInfo":{"responseStreamDisconnected":{"httpStatusCode":null}}
            }
        });
        let take = |follower: &mut Follower| {
            let turn = follower.health_turns.get_mut(THREAD).unwrap();
            let update = turn.update()?;
            turn.sent(update.clone());
            Some(update)
        };
        follower.heard(&note("turn/started", start("t1")));
        assert!(take(&mut follower).is_none());
        follower.heard(&note("item/completed", json!({"threadId":THREAD,"turnId":"t1","item":user(reference)})));
        assert_eq!(take(&mut follower).unwrap().state, State::Running);
        follower.heard(&note("error", retry("helper", "t1", "Reconnecting... 1/5")));
        follower.heard(&note("error", retry(THREAD, "other-turn", "Reconnecting... 1/5")));
        assert!(take(&mut follower).is_none());
        follower.heard(&note("error", retry(THREAD, "t1", "Reconnecting... 1/5")));
        let update = take(&mut follower).unwrap();
        assert_eq!(json!(update), json!({"reference":reference,"state":"reconnecting","attempt":[1,5]}));
        follower.heard(&note("error", retry(THREAD, "t1", "Reconnecting... 1/5")));
        follower.heard(&note("thread/status/changed", json!({"threadId":THREAD,"status":{"type":"active"}})));
        follower.heard(&note("item/completed", json!({"threadId":THREAD,"turnId":"t1","item":{"type":"commandExecution","id":"old-tool"}})));
        assert!(take(&mut follower).is_none());
        follower.heard(&note("item/reasoning/summaryTextDelta", json!({
            "threadId":THREAD,"turnId":"t1","itemId":"reasoning","summaryIndex":0,"delta":"PRIVATE reasoning"
        })));
        assert_eq!(take(&mut follower).unwrap().state, State::Recovered);

        follower.heard(&note("error", retry(THREAD, "t1", "Reconnecting... waiting for network")));
        assert_eq!(take(&mut follower).unwrap().attempt, None);
        let failure = json!({"message":"PRIVATE response body","additionalDetails":null,
            "codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":503}}});
        follower.heard(&note("error", json!({"threadId":THREAD,"turnId":"t1","willRetry":false,"error":failure})));
        assert!(take(&mut follower).is_none());
        follower.heard(&note("turn/completed", json!({"threadId":THREAD,"turn":{"id":"t1","status":"failed","error":failure,"items":[]}})));
        assert_eq!(json!(take(&mut follower).unwrap()), json!({"reference":reference,"state":"connection_failed"}));

        follower.heard(&note("turn/started", start("t2")));
        follower.heard(&note("item/completed", json!({"threadId":THREAD,"turnId":"t2","item":user(next)})));
        assert_eq!(json!(take(&mut follower).unwrap()), json!({"reference":next,"state":"running"}));
        follower.heard(&note("error", retry(THREAD, "t1", "Reconnecting... 2/5")));
        assert!(take(&mut follower).is_none());
    }

    #[test]
    fn codex_provider_health_ends_reconnecting_on_interruption() {
        let reference = "0b0c3f1e-1111-4222-8333-944455556666";
        let mut follower = Follower::default();
        follower.joined.insert(THREAD.into());
        follower.heard(&note("turn/started", json!({
            "threadId":THREAD,"turn":{"id":"t1","status":"inProgress","items":[
                {"type":"userMessage","content":[{"type":"text","text":format!("[SwarmHub turn {reference}]")}]}
            ]}
        })));
        let retry = note("error", json!({
            "threadId":THREAD,"turnId":"t1","willRetry":true,
            "error":{"message":"Reconnecting... 2/5"}
        }));
        follower.heard(&retry);
        let turn = follower.health_turns.get_mut(THREAD).unwrap();
        let warning = turn.update().unwrap();
        assert_eq!(json!(warning), json!({"reference":reference,"state":"reconnecting","attempt":[2,5]}));
        turn.sent(warning);
        follower.heard(&note("turn/completed", json!({
            "threadId":THREAD,"turn":{"id":"t1","status":"interrupted","items":[]}
        })));
        let turn = follower.health_turns.get_mut(THREAD).unwrap();
        let terminal = turn.update().unwrap();
        assert_eq!(json!(terminal), json!({"reference":reference,"state":"failed"}));
        turn.sent(terminal);
        follower.heard(&retry);
        assert!(follower.health_turns[THREAD].update().is_none());
    }

    #[test]
    fn codex_provider_health_binds_a_late_join_only_to_the_requested_turn() {
        let reference = "0b0c3f1e-1111-4222-8333-944455556666";
        let mut follower = Follower::default();
        follower.joined.insert(THREAD.into());
        let retry = note("error", json!({
            "threadId":THREAD,"turnId":"t1","willRetry":true,
            "error":{"message":"Reconnecting... 2/5","codexErrorInfo":"other"}
        }));
        let list = follower.heard(&retry);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["method"], "thread/turns/list");
        let answer = |id: &Value, turn| json!({"id":id,"result":{"data":[{"id":turn,"status":"inProgress",
            "items":[{"type":"userMessage","content":[{"type":"text","text":format!("[SwarmHub turn {reference}]")}]}]
        }]}}).to_string();
        follower.heard(&answer(&list[0]["id"], "newer"));
        assert!(follower.health_turns[THREAD].update().is_none());
        let list = follower.heard(&retry);
        follower.heard(&answer(&list[0]["id"], "t1"));
        assert_eq!(json!(follower.health_turns[THREAD].update().unwrap()),
            json!({"reference":reference,"state":"reconnecting","attempt":[2,5]}));

        follower.reset_connection();
        follower.joined.insert(THREAD.into());
        let next = note("error", json!({
            "threadId":THREAD,"turnId":"t2","willRetry":true,"error":{"message":"Reconnecting... 1/5"}
        }));
        let list = follower.heard(&next);
        assert_eq!(list.len(), 1);
        assert!(follower.health_turns[THREAD].update().is_none());
        let next_reference = "42f4cd5f-2222-4222-8333-944455556666";
        follower.heard(&answer(&list[0]["id"], "t2").replace(reference, next_reference));
        assert_eq!(json!(follower.health_turns[THREAD].update().unwrap()),
            json!({"reference":next_reference,"state":"reconnecting","attempt":[1,5]}));
    }

    #[test]
    fn rolling_quota_refetches_the_owner_instead_of_using_the_previous_account() {
        let mut follower = Follower::default();
        for account in ["A", "B"] {
            let requests = follower.heard(r#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"primary":{"usedPercent":90}}}}"#);
            assert!(follower.quota.is_none());
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0]["method"], "account/rateLimits/read");
            let result = json!({"accountId":account,"rateLimits":{"planType":"pro"}});
            follower.heard(&json!({"id":requests[0]["id"],"result":result}).to_string());
            assert_eq!(follower.quota.take(), Some(result));
        }
    }

    #[test]
    fn the_current_turn_is_any_turn_in_progress_of_the_main_thread() {
        let thread = |status: &str| json!({"turns":[{"id":"t1","status":"completed","items":[]},
            {"id":"t2","status":status,"items":[{"type":"userMessage","content":[{"type":"text","text":"Check-in: release"}]}]}]});
        assert_eq!(matching_turn(&thread("inProgress"), crate::CURRENT_TURN), Some("t2"));
        assert_eq!(matching_turn(&thread("completed"), crate::CURRENT_TURN), None);
        // A marked reference still needs its own marker.
        assert_eq!(matching_turn(&thread("inProgress"), "0b0c3f1e-1111-4222-8333-944455556666"), None);
        let mut helper = thread("inProgress");
        helper["parentThreadId"] = json!("root");
        assert_eq!(matching_turn(&helper, crate::CURRENT_TURN), None);
    }

    const THREAD: &str = "01a1e5a6-7873-7061-a779-4d9011c1989e";

    fn note(method: &str, params: Value) -> String {
        json!({"method":method,"params":params}).to_string()
    }

    fn joined() -> Follower {
        let mut follower = Follower::default();
        let asked = follower.heard(&note(
            "thread/status/changed",
            json!({"threadId":THREAD,"status":{"type":"active","activeFlags":[]}}),
        ));
        assert_eq!(asked[0]["method"], "thread/resume");
        assert_eq!(
            asked[0]["params"],
            json!({"threadId":THREAD,"excludeTurns":true})
        );
        let id = asked[0]["id"].clone();
        let none = follower.heard(&json!({"id":id,"result":{"thread":{"id":THREAD,"ephemeral":false,"parentThreadId":null}}}).to_string());
        assert!(none.is_empty() && follower.joined.contains(THREAD));
        follower
    }

    #[test]
    fn codex_model_snapshots_survive_settings_changes_and_only_reroute_the_named_reply() {
        let (_dir, history) = crate::bots::testing::journal(&["Doc"]);
        let key = crate::bots::testing::session(&history, "Doc", "t1");
        let mut follower = joined();
        let mut observe = |method: &str, params: Value| {
            follower.heard(&note(method, params));
            for change in [follower.usage.take(), follower.model_change.take()].into_iter().flatten() {
                change.save(history.file(), &key).unwrap();
            }
        };
        let start = |id: &str| json!({"threadId":THREAD,"turn":{"id":id}});
        observe("thread/started", json!({"thread":{"id":THREAD,"model":"model-a"}}));
        observe("turn/started", start("one"));
        observe("thread/settings/updated", json!({"threadId":THREAD,"threadSettings":{"model":"model-b"}}));
        observe("item/completed", json!({"threadId":THREAD,"turnId":"one","item":{"type":"agentMessage"}}));
        observe("model/rerouted", json!({"threadId":"child","turnId":"one","toModel":"foreign"}));
        observe("turn/started", start("two"));
        observe("model/rerouted", json!({"threadId":THREAD,"turnId":"two","toModel":"model-c"}));
        observe("thread/started", json!({"thread":{"id":"child","parentThreadId":THREAD,"model":"model-d"}}));
        assert_eq!(launch_status(&history, Some(&key)).codex_session_model.as_deref(), Some("model-b"));
        for turn in ["one", "two", "older"] {
            super::super::save_reply(history.file(), &key, Some(turn), "Answer").unwrap();
        }
        let page = json!(history.page("core", "t1", 42, None).unwrap());
        let replies: Vec<_> = page["items"].as_array().unwrap().iter().filter(|row| row["kind"]=="reply").collect();
        assert_eq!((replies[0]["codex_model"].as_str(), replies[0]["codex_rerouted"].as_bool()), (Some("model-a"), Some(false)));
        assert_eq!((replies[1]["codex_model"].as_str(), replies[1]["codex_rerouted"].as_bool()), (Some("model-c"), Some(true)));
        assert!(replies[2].get("codex_model").is_none());
        observe("thread/closed", json!({"threadId":THREAD}));
        assert!(launch_status(&history, Some(&key)).codex_session_model.is_none());
    }

    #[test]
    fn usage_tracks_the_current_root_thread_and_survives_lower_context_after_compaction() {
        let (_dir, history) = crate::bots::testing::journal(&["Doc"]);
        let key = crate::bots::testing::session(&history, "Doc", "fixture");
        let mut follower = joined();
        let usage = |thread: &str, last: i64, window: Option<i64>, total: i64| note(
            "thread/tokenUsage/updated", json!({"threadId":thread,"turnId":"t1",
                "tokenUsage":{"last":{"totalTokens":last},"modelContextWindow":window,"total":{"totalTokens":total}}}));
        let mut record = |message: String| {
            follower.heard(&message);
            if let Some(change) = follower.usage.take() { change.save(history.file(), &key).unwrap() }
            launch_status(&history, Some(&key)).session_usage
        };
        assert!(record(usage("child", 99, Some(100), 100)).is_none());
        let first = record(usage(THREAD, 80, Some(100), 440)).unwrap();
        assert_eq!(first.context_tokens, Some(80));
        assert_eq!(first.window_tokens, Some(100));
        assert_eq!(record(usage(THREAD, -1, Some(100), 100)), Some(first));
        let compacted = record(usage(THREAD, 15, None, 455)).unwrap();
        assert_eq!(compacted.context_tokens, Some(15));
        assert_eq!(compacted.total_tokens, 455);
        assert!(compacted.window_tokens.is_none());
        assert_eq!(record(note("thread/started", json!({"thread":{"id":"internal","source":{"subAgent":"review"}}}))), Some(compacted.clone()));
        assert_eq!(record(note("thread/closed", json!({"threadId":"child"}))), Some(compacted));
        assert!(record(note("thread/started", json!({"thread":{"id":"new"}}))).is_none());
        assert!(record(usage(THREAD, 77, Some(100), 532)).is_none());
    }

    #[tokio::test]
    async fn archive_listing_prompt_and_followup_use_separate_rpc_messages() {
        let (_dir, history) = crate::bots::testing::journal(&["Doc"]);
        let key = crate::bots::testing::session(&history, "Doc", "fixture");
        let owner = crate::bots::testing::id_of("Doc");
        {
            let db = history.db().unwrap();
            db.execute("INSERT INTO bot_agent_settings(bot,auto_mode) VALUES(?,1)", [&owner]).unwrap();
            db.execute("UPDATE journal SET parent_bot_id=?1,launch_auto=0 WHERE launch_key=?2",
                rusqlite::params![owner, key]).unwrap();
        }
        let mut observed = Follower::default();
        let join = observed.join("doc", 0);
        observed.heard(&json!({"id":join[0]["id"],"result":{"thread":{"id":"doc"},
            "sandbox":{"type":"readOnly"},"approvalPolicy":"on-request","approvalsReviewer":"user"}}).to_string());
        let approval = json!({"id":99,"method":"item/commandExecution/requestApproval",
            "params":{"threadId":"doc","turnId":"running","itemId":"item","startedAtMs":1,
                      "command":"fixture SSH listing of one archived project directory","cwd":"/fixture","time":"10:49:13"}});
        assert!(observed.heard(&approval.to_string()).is_empty());
        save_review(history.file(), &key, observed.reviewer, observed.review_event, observed.sandbox, observed.policy);
        let current = launch_status(&history, Some(&key));
        assert!(current.auto_restart_pending);
        assert_eq!(current.codex_review_event.as_deref(), Some("human_requested"));
        let (next, _) = crate::codex_agent::auto_configs(true, &[]);
        assert!(next.iter().any(|setting| setting == r#"approvals_reviewer="auto_review""#));
        let short = tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let path = short.path().join("test.sock");
        let socket = tokio::net::UnixListener::bind(&path).unwrap();
        secure_socket(&path).unwrap();
        prepare_folder(&folder(history.file())).unwrap();
        std::os::unix::fs::symlink(&path, note_path(history.file(), &key).with_extension("sock")).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = socket.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut calls = Vec::new();
            while let Some(Ok(Message::Text(msg))) = peer.next().await {
                let req: Value = serde_json::from_str(&msg).unwrap();
                let method = req["method"].as_str().unwrap();
                calls.push(method.to_owned());
                let result = match method {
                    "initialize" => json!({}),
                    "initialized" => continue,
                    "thread/loaded/list" => json!({"data":["doc"]}),
                    "thread/read" => {
                        peer.send(Message::text(approval.to_string())).await.unwrap();
                        json!({"thread":{"turns":[{"id":"running","status":"inProgress","items":[
                            {"type":"userMessage","content":[{"text":"[SwarmHub turn fixture]\nCheck the archive"}]}]}]}})
                    }
                    "turn/steer" => {
                        assert_eq!(req["params"], json!({"threadId":"doc","expectedTurnId":"running",
                            "input":[{"type":"text","text":"Include the manifest"}]}));
                        json!({"turnId":"running"})
                    }
                    _ => panic!("Unexpected RPC: {method}"),
                };
                peer.send(Message::text(json!({"id":req["id"],"result":result}).to_string())).await.unwrap();
                if method == "turn/steer" { break; }
            }
            calls
        });
        steer(history.file(), &key, "fixture", "Include the manifest").await.unwrap();
        let after = launch_status(&history, Some(&key));
        assert!(after.auto_restart_pending);
        assert_eq!(after.codex_reviewer.as_deref(), Some("user"));
        assert_eq!(after.codex_review_event.as_deref(), Some("human_requested"));
        assert_eq!(server.await.unwrap().last().unwrap(), "turn/steer");
    }

    #[test]
    fn saved_auto_is_pending_on_a_legacy_launch_and_respects_the_effective_reviewer_after_restart() {
        let (_dir, history) = crate::bots::testing::journal(&["Vised"]);
        let key = crate::bots::testing::session(&history, "Vised", "fixture");
        let bot = crate::bots::testing::id_of("Vised");
        history.db().unwrap().execute("INSERT INTO bot_agent_settings(bot,auto_mode) VALUES(?,1)", [&bot]).unwrap();
        assert!(launch_status(&history, Some(&key)).auto_restart_pending);
        history.db().unwrap().execute("UPDATE journal SET parent_bot_id=?1,launch_auto=1,codex_reviewer='user',codex_sandbox='read-only',codex_policy='on-request'
            WHERE launch_key=?2", rusqlite::params![bot,key]).unwrap();
        let current = launch_status(&history, Some(&key));
        assert!(!current.auto_restart_pending);
        assert_eq!(current.codex_reviewer.as_deref(), Some("user"));
        assert_eq!(current.codex_policy.as_deref(), Some("on-request"));
        assert_eq!(current.codex_sandbox.as_deref(), Some("read-only"));
        history.db().unwrap().execute("UPDATE journal SET codex_reviewer='auto_review',
            codex_sandbox='workspace-write',codex_policy='granular' WHERE launch_key=?", [&key]).unwrap();
        assert!(!launch_status(&history, Some(&key)).auto_restart_pending);
        history.db().unwrap().execute("UPDATE bot_agent_settings SET auto_mode=0 WHERE bot=?", [&bot]).unwrap();
        assert!(launch_status(&history, Some(&key)).auto_restart_pending);
        history.db().unwrap().execute("UPDATE journal SET launch_auto=0 WHERE launch_key=?", [&key]).unwrap();
        let off = launch_status(&history, Some(&key));
        assert!(!off.auto_restart_pending);
        assert_eq!(off.codex_reviewer.as_deref(), Some("auto_review"));
    }

    #[test]
    fn auto_coding_helper_reports_full_access_without_a_pending_restart() {
        let (_dir, history) = crate::bots::testing::journal(&["Parent"]);
        let parent = crate::bots::testing::session(&history, "Parent", "fixture");
        let (launch, key) = history
            .start_launch("core", "coding-helper", "Helper", None, "{}", "")
            .unwrap()
            .unwrap();

        let mut follower = Follower::default();
        let join = follower.join(THREAD, 0);
        follower.heard(&json!({"id":join[0]["id"],"result":{"thread":{"id":THREAD},
            "sandbox":{"type":"dangerFullAccess"},"approvalPolicy":"never","approvalsReviewer":"user"}}).to_string());
        save_review(history.file(), &key, follower.reviewer, follower.review_event, follower.sandbox, follower.policy);
        assert!(launch_status(&history, Some(&key)).auto_restart_pending);

        history.db().unwrap().execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
             VALUES(?1,?2,'coding-helper','easy','codex','fixture')",
            rusqlite::params![launch, parent],
        ).unwrap();
        let status = launch_status(&history, Some(&key));
        assert_eq!(status.codex_sandbox.as_deref(), Some("danger-full-access"));
        assert_eq!(status.codex_policy.as_deref(), Some("never"));
        assert!(!status.auto_restart_pending);
    }

    #[test]
    fn review_helper_observed_with_full_access_requires_restart() {
        let (_dir, history) = crate::bots::testing::journal(&["Parent"]);
        let parent = crate::bots::testing::session(&history, "Parent", "fixture");
        let (launch, key) = history
            .start_launch("core", "review-helper", "Helper", None, "{}", "")
            .unwrap()
            .unwrap();
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model,is_review)
             VALUES(?1,?2,'review-helper','easy','codex','fixture',1)",
            rusqlite::params![launch, parent],
        ).unwrap();
        drop(db);
        save_review(history.file(), &key, None, None, Some("danger-full-access"), Some("never"));

        assert!(launch_status(&history, Some(&key)).auto_restart_pending);

        let db = history.db().unwrap();
        db.execute("UPDATE helpers SET is_review=0 WHERE launch=?1", [launch]).unwrap();
        db.execute(
            "INSERT INTO bot_state (key,value) VALUES ('review_helper:' || ?1,'1')",
            [&key],
        ).unwrap();
        drop(db);
        assert!(launch_status(&history, Some(&key)).auto_restart_pending);

        history.db().unwrap().execute("UPDATE journal SET launch_auto=1 WHERE id=?1", [launch]).unwrap();
        assert!(launch_status(&history, Some(&key)).auto_restart_pending);
    }

    #[test]
    fn mock_ovh_job_reports_actual_reviewer_and_never_answers_the_request() {
        for reviewer in ["user", "auto_review"] {
            let mut follower = Follower::default();
            let join = follower.join(THREAD, 0);
            follower.heard(&json!({"id":join[0]["id"],"result":{"thread":{"id":THREAD},"approvalsReviewer":reviewer}}).to_string());
            assert_eq!(follower.reviewer, Some(reviewer));
            let command = "fixture: SSH worker";
            let request = json!({"threadId":THREAD,"turnId":"turn","itemId":"item","startedAtMs":1,
                "command":command,"cwd":"/fixture","reason":"Retry a scoped remote job"});
            if reviewer == "user" {
                assert!(follower.heard(&json!({"method":"item/commandExecution/requestApproval","id":9,"params":request}).to_string()).is_empty());
                assert_eq!(follower.review_event, Some("human_requested"));
            } else {
                let event = json!({"threadId":THREAD,"turnId":"turn","reviewId":"review",
                    "startedAtMs":1,"completedAtMs":2,"decisionSource":"agent","review":{"status":"denied"},
                    "action":{"type":"command","source":"shell","command":command,"cwd":"/fixture"}});

                assert!(follower.heard(&note("item/autoApprovalReview/completed",event)).is_empty());
                assert_eq!(follower.review_event, Some("auto_denied"));
            }
        }
    }

    fn text(follower: &Follower) -> Option<&str> {
        follower
            .reply
            .as_ref()
            .filter(|reply| reply.whole)
            .map(|reply| reply.text.as_str())
    }

    #[test]
    fn follows_a_message_from_its_first_word_to_the_end_of_the_turn() {
        let mut follower = joined();
        follower.heard(&note(
            "turn/started",
            json!({"threadId":THREAD,"turn":{"id":"t1"}}),
        ));
        follower.heard(&note(
            "item/started",
            json!({"threadId":THREAD,"turnId":"t1","item":{"type":"agentMessage","id":"msg_1","text":"","phase":"commentary"}}),
        ));
        for delta in ["Sun", "light", " looks"] {
            follower.heard(&note(
                "item/agentMessage/delta",
                json!({"threadId":THREAD,"turnId":"t1","itemId":"msg_1","delta":delta}),
            ));
        }
        assert_eq!(text(&follower), Some("Sunlight looks"));
        // The finished message is the server's own text, whatever was heard before.
        follower.heard(&note(
            "item/completed",
            json!({"threadId":THREAD,"turnId":"t1","item":{"type":"agentMessage","id":"msg_1","text":"Sunlight looks white."}}),
        ));
        assert_eq!(text(&follower), Some("Sunlight looks white."));
        // A tool call in between leaves it; the next message replaces it.
        follower.heard(&note(
            "item/started",
            json!({"threadId":THREAD,"turnId":"t1","item":{"type":"commandExecution","id":"exec-1","command":"date"}}),
        ));
        assert_eq!(text(&follower), Some("Sunlight looks white."));
        follower.heard(&note(
            "item/started",
            json!({"threadId":THREAD,"turnId":"t1","item":{"type":"agentMessage","id":"msg_2","text":""}}),
        ));
        assert_eq!(text(&follower), Some(""));
        follower.changed = false;
        follower.heard(&note(
            "turn/completed",
            json!({"threadId":THREAD,"turn":{"id":"t1"}}),
        ));
        assert!(follower.reply.is_none() && follower.changed);
    }

    #[test]
    fn only_a_successful_matching_turn_commits_its_final_message() {
        let item = |phase: Option<&str>| match phase {
            Some(phase) => json!({"type":"agentMessage","id":"msg","text":"Answer","phase":phase}),
            None => json!({"type":"agentMessage","id":"msg","text":"Answer","phase":null}),
        };
        for (thread, phase, turn, status, expected) in [
            (THREAD, Some("final_answer"), "t1", "completed", true),
            (THREAD, None, "t1", "completed", true),
            (THREAD, Some("commentary"), "t1", "completed", false),
            (THREAD, Some("partial_answer"), "t1", "completed", false),
            (THREAD, Some("final_answer"), "t1", "failed", false),
            (THREAD, Some("final_answer"), "t1", "interrupted", false),
            (THREAD, Some("final_answer"), "old", "completed", false),
            ("child", Some("final_answer"), "t1", "completed", false),
        ] {
            let mut follower = joined();
            follower.heard(&note(
                "item/completed",
                json!({"threadId":thread,"turnId":turn,"item":item(phase)}),
            ));
            assert!(follower.completed.is_none());
            follower.heard(&note(
                "turn/completed",
                json!({"threadId":THREAD,"turn":{"id":"t1","status":status,"items":[]}}),
            ));
            assert_eq!(
                follower.completed.take(),
                expected.then(|| ("t1".into(), "Answer".into()))
            );
        }
        // A phaseless message followed by a tool call and no final answer is pre-tool commentary, not the final reply.
        let mut tool_after = joined();
        tool_after.heard(&note(
            "item/completed",
            json!({"threadId":THREAD,"turnId":"t1","item":item(None)}),
        ));
        tool_after.heard(&note(
            "item/started",
            json!({"threadId":THREAD,"turnId":"t1","item":{"type":"commandExecution","id":"exec-1","command":"ls"}}),
        ));
        tool_after.heard(&note(
            "turn/completed",
            json!({"threadId":THREAD,"turn":{"id":"t1","status":"completed","items":[]}}),
        ));
        assert!(tool_after.completed.is_none());

        let mut follower = joined();
        follower.heard(&note("turn/completed", json!({"threadId":THREAD,"turn":{"id":"t2","status":"completed","items":[item(Some("commentary")),item(Some("final_answer"))]}})));
        assert_eq!(
            follower.completed.take(),
            Some(("t2".into(), "Answer".into()))
        );
        let mut legacy = joined();
        legacy.heard(&note("turn/completed", json!({"threadId":THREAD,"turn":{"id":"t3","status":"completed","items":[item(None),{"type":"commandExecution","id":"e1"}]}})));
        assert!(legacy.completed.is_none());
        legacy.heard(&note("turn/completed", json!({"threadId":THREAD,"turn":{"id":"t4","status":"completed","items":[item(None),{"type":"reasoning","id":"r1"}]}})));
        assert_eq!(
            legacy.completed.take(),
            Some(("t4".into(), "Answer".into()))
        );
    }

    #[test]
    fn only_reports_command_activity_from_the_joined_conversation() {
        let mut follower = joined();
        follower.launch_key = "00112233445566778899aabbccddeeff".into();
        for (thread, method, phase) in [
            ("child", "item/started", None),
            (THREAD, "item/started", Some("started")),
            (THREAD, "item/completed", Some("finished")),
        ] {
            follower.heard(&note(method, json!({"threadId":thread,"turnId":"t1",
                "item":{"type":"commandExecution","id":"exec-a","command":"sleep 4",
                        "status":"completed","exitCode":0,"source":"unifiedExecStartup"}})));
            let frame = follower.command.take().map(|f| serde_json::to_value(f).unwrap());
            assert_eq!(frame.as_ref().and_then(|f| f["activity"]["phase"].as_str()), phase);
        }
    }

    #[test]
    fn a_message_joined_halfway_waits_for_its_full_text() {
        let mut follower = joined();
        follower.heard(&note(
            "item/agentMessage/delta",
            json!({"threadId":THREAD,"turnId":"t1","itemId":"msg_1","delta":" the end"}),
        ));
        follower.heard(&note(
            "item/agentMessage/delta",
            json!({"threadId":THREAD,"turnId":"t1","itemId":"msg_1","delta":"."}),
        ));
        assert_eq!(text(&follower), None);
        follower.heard(&note(
            "item/completed",
            json!({"threadId":THREAD,"turnId":"t1","item":{"type":"agentMessage","id":"msg_1","text":"From the start to the end."}}),
        ));
        assert_eq!(text(&follower), Some("From the start to the end."));
    }

    #[test]
    fn joins_only_the_persons_conversation_and_never_answers_the_server() {
        let mut follower = Follower::default();
        // Codex's own short conversation (it names the session) and a sub-agent's are not followed.
        follower.heard(&note(
            "thread/started",
            json!({"thread":{"id":"own","ephemeral":true,"parentThreadId":null}}),
        ));
        let active = |id: &str| {
            note(
                "thread/status/changed",
                json!({"threadId":id,"status":{"type":"active"}}),
            )
        };
        assert!(follower.heard(&active("own")).is_empty());
        let asked = follower.heard(&active("child"));
        let left = follower.heard(
            &json!({"id":asked[0]["id"],"result":{"thread":{"id":"child","ephemeral":false,"parentThreadId":THREAD}}}).to_string(),
        );
        assert_eq!(left[0]["method"], "thread/unsubscribe");
        assert!(follower.heard(&active("child")).is_empty() && follower.joined.is_empty());

        // Before its first turn is on disk a conversation cannot be joined: ask again shortly after.
        let asked = follower.heard(&active(THREAD));
        assert!(
            follower.heard(&active(THREAD)).is_empty(),
            "one request at a time"
        );
        let none = follower.heard(
            &json!({"id":asked[0]["id"],"error":{"code":-32600,"message":"no rollout found"}})
                .to_string(),
        );
        assert!(none.is_empty() && follower.retries.len() == 1 && follower.joined.is_empty());

        // An approval request is the terminal UI's to answer.
        let request = json!({"id":0,"method":"item/commandExecution/requestApproval","params":{"threadId":THREAD}});
        assert!(follower.heard(&request.to_string()).is_empty());
        // Text of a conversation that was not joined is not shown.
        follower.heard(&note(
            "item/started",
            json!({"threadId":"child","item":{"type":"agentMessage","id":"m","text":"hidden"}}),
        ));
        assert!(follower.reply.is_none());
    }

    #[test]
    fn the_wait_is_adjustable_within_bounds_and_a_fallback_leaves_its_reason() {
        assert_eq!(wait(None), Duration::from_secs(WAIT_SECONDS));
        assert_eq!(wait(Some(" 12 ")), Duration::from_secs(12));
        assert_eq!(wait(Some("0")), Duration::from_secs(1));
        assert_eq!(wait(Some("600")), Duration::from_secs(45));
        assert_eq!(wait(Some("soon")), Duration::from_secs(WAIT_SECONDS));

        let scratch = tempfile::tempdir().unwrap();
        let journal = scratch.path().join("workspace.sqlite3");
        let (key, other) = (
            "00112233445566778899aabbccddeeff",
            "ffeeddccbbaa99887766554433221100",
        );
        assert_eq!(whole_reason(&journal, key), None);
        starts_whole(
            &journal,
            key,
            "Codex's app server did not listen within 30 seconds.\n",
        );
        assert_eq!(
            whole_reason(&journal, key).as_deref(),
            Some("Codex's app server did not listen within 30 seconds.")
        );
        assert_eq!(whole_reason(&journal, other), None);
        // The launch key is not in the file's name.
        let name = note_path(&journal, key);
        assert!(!name.to_str().unwrap().contains(key) && name.ends_with(name.file_name().unwrap()));
        assert!(!listening(&folder(&journal).join("1.sock")).unwrap());
    }

    #[test]
    fn message_ids_fit_the_live_socket() {
        assert_eq!(reply_id("msg_006ea1e3612b"), "msg_006ea1e3612b");
        assert_eq!(reply_id("a b/c"), "a-b-c");
        assert_eq!(reply_id(""), "reply");
        assert!(crate::opencode_agent::valid_reply_id(&reply_id(
            &"é".repeat(300)
        )));
    }

    #[tokio::test]
    async fn feed_closes_the_live_socket_when_cleared() {
        use tokio::io::AsyncReadExt;

        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("replies.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let mut feed = Feed {
            path,
            key: "00112233445566778899aabbccddeeff".into(),
            socket: None,
        };
        let draft = Reply {
            thread: THREAD.into(),
            item: "msg_1".into(),
            text: "Partial answer".into(),
            whole: true,
        };
        feed.show(Some(&draft)).await;
        assert!(feed.socket.is_some());
        let (mut accepted, _) = listener.accept().await.unwrap();
        feed.show(None).await;
        assert!(feed.socket.is_none());
        let mut received = String::new();
        accepted.read_to_string(&mut received).await.unwrap();
        assert!(received.contains("\"Partial answer\""));
    }

    #[test]
    fn turn_plan_updated_captures_live_steps() {
        let mut follower = Follower {
            launch_key: "00112233445566778899aabbccddeeff".into(),
            ..Default::default()
        };
        follower.joined.insert(THREAD.into());
        let notification = json!({
            "method": "turn/plan/updated",
            "params": {
                "threadId": THREAD,
                "turnId": "turn_1",
                "plan": [
                    {"step": "Read files", "status": "completed"},
                    {"step": "Edit backend", "status": "inProgress"}
                ]
            }
        });
        let _ = follower.heard(&notification.to_string());
        let update = follower.steps.expect("steps captured");
        assert_eq!(update.key, "00112233445566778899aabbccddeeff");
        assert_eq!(
            update.steps,
            vec![
                crate::todo_steps::TodoStep {
                    title: "Read files".into(),
                    status: "done".into(),
                },
                crate::todo_steps::TodoStep {
                    title: "Edit backend".into(),
                    status: "in_progress".into(),
                },
            ]
        );
    }
}

#[test]
fn codex_disposable_contract() {
    use crate::dispatch::structured::{Event, Protocol};
    let p = Protocol::Codex;
    assert_eq!(p.open(2, "/tmp", Some("model"))["method"], "thread/start");
    for id in 3..1003 {
        let frame = p.prompt(id, "root", "file\n/tmp/a");
        assert_eq!(frame["params"]["threadId"], "root");
        assert_eq!(frame["params"]["input"][0]["text"], "file\n/tmp/a");
        assert_eq!(frame["method"], "turn/start");
        let turn = json!({"id":format!("turn{id}"),"status":"inProgress"});
        let reply = json!({"id":id,"result":{"turn":turn}});
        assert_eq!(
            p.event(&reply, "root", id),
            Event::Accepted(format!("turn{id}"))
        );
        let mut note = json!({"method":"turn/started","params":{"threadId":"root","turn":turn}});
        assert_eq!(p.event(&note, "child", id), Event::Ignore);
        assert_eq!(
            p.event(&note, "root", id),
            Event::Started(format!("turn{id}"))
        );
        note["method"] = json!("turn/completed");
        assert_eq!(
            p.event(&note, "root", id),
            Event::Completed(format!("turn{id}"))
        );
    }
    assert_eq!(
        p.cancel(4, "root", "t")["params"],
        json!({"threadId":"root","turnId":"t"})
    );
    assert_eq!(
        p.deny(&json!({"id":3,"method":"item/commandExecution/requestApproval"}))["result"]["decision"],
        "decline"
    );
    assert_eq!(
        p.event(&json!({"id":3,"error":{"code":-1}}), "root", 3),
        Event::Failed
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DirectRootState {
    NotStructured,
    Pending,
    Bound(String),
}

fn direct_root_state_query(journal: &Path, key: &str) -> DirectRootState {
    let Ok(db) = crate::history::connection(journal) else {
        return DirectRootState::Pending;
    };
    use rusqlite::OptionalExtension;
    match db
        .query_row(
            "SELECT provider_session FROM structured_launches
             WHERE launch_key=?1 AND turn_transport='codex_rpc'",
            [key],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
    {
        Ok(None) => DirectRootState::NotStructured,
        Ok(Some(Some(session))) if !session.is_empty() => DirectRootState::Bound(session),
        Ok(Some(_)) => DirectRootState::Pending,
        Err(_) => DirectRootState::Pending,
    }
}

#[cfg(test)]
fn direct_root_thread(journal: &Path, key: &str) -> Option<String> {
    match direct_root_state_query(journal, key) {
        DirectRootState::Bound(session) => Some(session),
        _ => None,
    }
}

struct DirectWire(Connection, PathBuf);
impl crate::dispatch::structured::Wire for DirectWire {
    async fn send(&mut self, frame: Value) -> io::Result<()> {
        self.0
            .send(Message::text(frame.to_string()))
            .await
            .map_err(io::Error::other)
    }
    async fn read_after_disconnect(&mut self, thread: &str, turn: &str) -> io::Result<Value> {
        use crate::dispatch::structured::{self, Protocol};
        structured::private_socket(&self.1)?;
        self.0 = connect(&self.1).await.ok_or(io::ErrorKind::NotConnected)?;
        let result = structured::request(
            self,
            Protocol::Codex,
            json!({"method":"thread/read","id":1,"params":{"threadId":thread,"includeTurns":true}}),
        )
        .await?;
        let root = &result["thread"];
        if other_conversation(root) || root["id"] != thread {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let current = root["turns"]
            .as_array()
            .and_then(|turns| turns.last())
            .filter(|t| {
                t["id"] == turn
                    && t["items"]
                        .as_array()
                        .is_some_and(|items| items.iter().any(|item| item["type"] == "userMessage"))
            })
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok(current.clone())
    }
    async fn recv(&mut self) -> io::Result<Value> {
        loop {
            let frame = self
                .0
                .next()
                .await
                .ok_or(io::ErrorKind::UnexpectedEof)?
                .map_err(io::Error::other)?;
            if let Message::Text(text) = frame {
                return Ok(serde_json::from_str(text.as_str())?);
            }
        }
    }
}

pub(super) fn direct(
    journal: &Path,
    key: &str,
    exe: &str,
    configs: &[String],
    model: Option<&str>,
) -> Result<(), Failed> {
    use crate::dispatch::structured::{self, Protocol};
    let deadline = tokio::time::Instant::now() + structured::START_TIMEOUT;
    let wait = wait(env::var(WAIT).ok().as_deref()).min(structured::START_TIMEOUT);
    start_with_wait(journal, key, exe, configs, wait).ok_or("Codex RPC unavailable")?;
    let socket = note_path(journal, key).with_extension("sock");
    let resolved = fs::canonicalize(&socket)?;
    structured::private_socket(&resolved)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut wire = DirectWire(
                tokio::time::timeout_at(deadline, connect(&resolved))
                    .await?
                    .ok_or("Codex handshake failed")?,
                resolved,
            );
            let p = Protocol::Codex;
            let cwd = env::current_dir()?;
            let result = structured::open_session(
                &mut wire,
                p,
                cwd.to_str().ok_or("Invalid folder")?,
                model,
                deadline,
            )
            .await?;
            let thread = &result["thread"];
            if other_conversation(thread) {
                return Err("Codex did not bind a root thread".into());
            }
            let id = thread["id"].as_str().ok_or("Missing Codex thread")?;
            structured::serve(wire, p, journal, key, id).await
        })
}

#[test]
fn secure_socket_tightens_default_umask_in_private_launch_directory() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("codex-stream");
    prepare_folder(&dir).unwrap();
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    let socket = dir.join("test.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o755)).unwrap();
    secure_socket(&socket).unwrap();
    assert_eq!(socket.metadata().unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn secure_socket_rejects_public_targets_and_regular_files_before_chmod() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let public = temp.path().join("public");
    fs::create_dir(&public).unwrap();
    fs::set_permissions(&public, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        prepare_folder(&public).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let socket = public.join("test.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let link = temp.path().join("codex.sock");
    symlink(&socket, &link).unwrap();
    let file = temp.path().join("file");
    fs::write(&file, b"").unwrap();
    for path in [&socket, &link, &file] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            secure_socket(path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    }
    assert_eq!(public.metadata().unwrap().permissions().mode() & 0o777, 0o755);
}

#[tokio::test]
async fn disposable_websocket_initializes_and_opens_one_root() {
    use crate::dispatch::structured::{self, Protocol};
    let temp = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir()
        .unwrap();
    let socket = temp.path().join("test.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    use std::os::unix::fs::PermissionsExt;
    for mode in [0o660, 0o601, 0o755] {
        fs::set_permissions(&socket, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            structured::private_socket(&socket).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    let link = temp.path().join("codex.sock");
    std::os::unix::fs::symlink(&socket, &link).unwrap();
    secure_socket(&link).unwrap();
    assert_eq!(socket.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    structured::private_socket(&socket).unwrap();
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        for method in ["initialize", "initialized", "thread/start"] {
            let frame = ws.next().await.unwrap().unwrap();
            let req: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(req["method"], method);
            if method != "initialized" {
                let res = if method == "thread/start" {
                    json!({"thread":{"id":"root"}})
                } else {
                    json!({})
                };
                ws.send(Message::text(
                    json!({"id":req["id"],"result":res}).to_string(),
                ))
                .await
                .unwrap();
            }
        }
    };
    let client = async {
        let mut wire = DirectWire(connect(&socket).await.unwrap(), socket.clone());
        let p = Protocol::Codex;
        let reply = structured::request(&mut wire, p, p.open(2, "/tmp", None))
            .await
            .unwrap();
        assert_eq!(reply["thread"]["id"], "root");
    };
    tokio::join!(server, client);
}

#[test]
fn direct_wire_root_thread_attaches_with_retries_and_streams_drafts_usage_and_reply() {
    let dir = tempfile::tempdir().unwrap();
    let history = crate::history::History::open_at(&dir.path().join("workspace")).unwrap();
    let (_, key) = history
        .start_launch("core", "bot", "hello", None, "{}", "")
        .unwrap()
        .unwrap();
    {
        let db = history.db().unwrap();
        crate::dispatch::structured::Protocol::Codex
            .pin(&db, &key)
            .unwrap();
        db.execute(
            "UPDATE structured_launches SET endpoint='/tmp/turn', provider_session='root-thread' WHERE launch_key=?1",
            [&key],
        )
        .unwrap();
    }
    let root = direct_root_thread(history.file(), &key).unwrap();
    assert_eq!(root, "root-thread");

    let mut follower = Follower {
        launch_key: key.clone(),
        ..Default::default()
    };
    // Initial attach before first turn is on disk fails once, then queues a retry instead of giving up.
    let first = follower.attach_direct(&root);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["method"], "thread/resume");
    let first_id = first[0]["id"].as_u64().unwrap();
    follower.heard(&json!({"id": first_id, "error": {"code": -32000, "message": "not ready"}}).to_string());
    assert_eq!(follower.retries.len(), 1);

    // Retry succeeds and joins the root thread.
    follower.retries[0].0 = Instant::now();
    let retry = follower.join_again();
    assert_eq!(retry.len(), 1);
    let retry_id = retry[0]["id"].as_u64().unwrap();
    follower.heard(&json!({
        "id": retry_id,
        "result": {"thread": {"id": root, "model": "gpt-5.4", "status": {"type": "active"}}}
    }).to_string());
    assert!(follower.joined.contains(&root));

    // Draft deltas, token usage, and completed reply all stream cleanly on the attached root thread.
    follower.heard(&json!({
        "method": "turn/started",
        "params": {"threadId": root, "turn": {"id": "turn-1"}}
    }).to_string());
    follower.heard(&json!({
        "method": "item/started",
        "params": {"threadId": root, "turnId": "turn-1", "item": {"type": "agentMessage", "id": "msg-1", "text": "Hello "}}
    }).to_string());
    follower.heard(&json!({
        "method": "item/agentMessage/delta",
        "params": {"threadId": root, "turnId": "turn-1", "itemId": "msg-1", "delta": "world"}
    }).to_string());
    assert_eq!(follower.reply.as_ref().map(|r| r.text.as_str()), Some("Hello world"));

    follower.heard(&json!({
        "method": "thread/tokenUsage/updated",
        "params": {"threadId": root, "tokenUsage": {"last": {"totalTokens": 120}, "total": {"totalTokens": 340}, "modelContextWindow": 200000}}
    }).to_string());
    assert!(matches!(follower.usage.take(), Some(usage::Change::Report(ref t, ref u)) if t == &root && u.total_tokens == 340));

    follower.heard(&json!({
        "method": "item/completed",
        "params": {"threadId": root, "turnId": "turn-1", "item": {"type": "agentMessage", "id": "msg-1", "text": "Hello world", "phase": "final_answer"}}
    }).to_string());
    follower.heard(&json!({
        "method": "turn/completed",
        "params": {"threadId": root, "turn": {"id": "turn-1", "status": "completed", "items": []}}
    }).to_string());
    assert_eq!(
        follower.completed.take(),
        Some(("turn-1".to_owned(), "Hello world".to_owned()))
    );
}

#[test]
fn attach_direct_does_not_unskip_permanently_invalid_thread_and_state_query_caches_non_structured() {
    let dir = tempfile::tempdir().unwrap();
    let history = crate::history::History::open_at(&dir.path().join("workspace")).unwrap();
    let (_, key) = history
        .start_launch("core", "bot", "hello", None, "{}", "")
        .unwrap()
        .unwrap();
    assert_eq!(
        direct_root_state_query(history.file(), &key),
        DirectRootState::NotStructured
    );
    {
        let db = history.db().unwrap();
        crate::dispatch::structured::Protocol::Codex
            .pin(&db, &key)
            .unwrap();
    }
    assert_eq!(
        direct_root_state_query(history.file(), &key),
        DirectRootState::Pending
    );
    {
        let db = history.db().unwrap();
        db.execute(
            "UPDATE structured_launches SET endpoint='/tmp/turn', provider_session='bad-root' WHERE launch_key=?1",
            [&key],
        )
        .unwrap();
    }
    assert_eq!(
        direct_root_state_query(history.file(), &key),
        DirectRootState::Bound("bad-root".to_owned())
    );

    let mut follower = Follower {
        launch_key: key,
        ..Default::default()
    };
    let reqs = follower.attach_direct("bad-root");
    assert_eq!(reqs.len(), 1);
    let id = reqs[0]["id"].as_u64().unwrap();
    // Server reports thread is an ephemeral/other conversation -> permanently skipped.
    let leave = follower.heard(
        &json!({"id": id, "result": {"thread": {"id": "bad-root", "ephemeral": true}}}).to_string(),
    );
    assert_eq!(leave.len(), 1);
    assert_eq!(leave[0]["method"], "thread/unsubscribe");
    assert!(follower.skipped.contains("bad-root"));

    // Subsequent ticks calling attach_direct with the same thread must NOT clear skipped or re-join.
    assert!(follower.attach_direct("bad-root").is_empty());
    assert!(follower.skipped.contains("bad-root"));
}
