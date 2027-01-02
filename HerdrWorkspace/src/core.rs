use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io, path::{Path, PathBuf}, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{Instant, sleep, timeout, timeout_at},
};

const LABEL: &str = "swarmhub.workspace";
const LABEL_VALUE: &str = "agent";
const VAULT_KID_LABEL: &str = "swarmhub.vault_kid";
const LAUNCH_LABEL: &str = "swarmhub.launch";
const REVIEW_TEMPLATE: &str = "swarmhub.review-template";
const LEGACY_REVIEW_TEMPLATE: &str = "swarmhub.astra-template";
const TEMPLATE_LABEL: &str = "swarmhub.direct-template";
/// A terminal that signs an AI program in again (`crate::ai_sign_in`): never a bot's agent, never in the roster.
const SIGN_IN_VALUE: &str = "sign-in";
const SIGN_IN_LABEL: &str = "swarmhub.sign-in";
/// The template whose environment a sign-in terminal runs in: two templates of one program may sign in different accounts.
const SIGN_IN_TEMPLATE_LABEL: &str = "swarmhub.sign-in-template";
#[cfg(any(test, feature = "fleet-test-fixture"))]
pub(crate) const COMPLETION_START: &str = "fixture.terminal.run";
#[cfg(any(test, feature = "fleet-test-fixture"))]
pub(crate) const COMPLETION_SEND: &str = "fixture.terminal.send_idle";
// Core must compare the instance and loaded command before running or accepting input.
pub(crate) const REVIEWED_RUN: &str = "terminal.run_reviewed_v1";
pub(crate) const REVIEWED_SEND: &str = "terminal.send_reviewed_v1";
pub(crate) const REVIEWED_LABEL: &str = "swarmhub.reviewed-command-sha256";
const MAX_REPLY: u64 = 16 * 1024 * 1024;
/// How long the first look at a screen may take.
const FIRST_LOOK: Duration = Duration::from_millis(400);
/// How long a look may take once the first one told nothing: a computer under load answers late.
const LONG_LOOK: Duration = Duration::from_secs(4);
/// The looks before a message is typed, each with the pause before it and its time limit. A screen can also be
/// caught while it is being drawn, so an incomplete one is looked at again too.
const LOOKS: [(Duration, Duration); 3] = [
    (Duration::ZERO, FIRST_LOOK),
    (Duration::from_millis(250), Duration::from_millis(1_500)),
    (Duration::from_millis(750), LONG_LOOK),
];
pub const MAX_FILE: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct Core(pub PathBuf);

#[derive(Clone, Debug)]
pub enum Failure {
    Unreachable,
    Protocol,
    Uncertain,
    Rejected(String, String),
    Missing,
    Input(&'static str),
}

/// The session a message, a file or a key press was for has ended. This is found out before anything is written to it.
pub(crate) const NOT_RUNNING: &str = "This agent process is not running.";

impl Failure {
    /// The session had ended before anything was written to it (`Terminal::require_live`).
    pub(crate) fn not_running(&self) -> bool {
        matches!(self, Self::Input(why) if *why == NOT_RUNNING)
    }

    /// Core checks for quiet PTY output before it starts typing. Other
    /// "unavailable" errors can occur after input has already been written.
    pub(crate) fn output_unsettled(&self) -> bool {
        matches!(self, Self::Rejected(kind, message)
            if kind == "unavailable" && message.ends_with("is still starting: its output has not settled"))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Identity {
    pub id: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Hello {
    generation: u32,
    pub version: String,
    methods: Vec<String>,
    pub core: Identity,
}

/// Whether a session in the holder takes completions. Its structured transport sends them, so no Core is asked, but
/// they stay under the same release gate as `Hello::supports_completion_send`.
pub(crate) const HOLDER_COMPLETIONS: bool = cfg!(any(test, feature = "fleet-test-fixture"));

impl Hello {
    /// Stands in for Core's answer where a session in the holder is shown: the Core id its launch is recorded under,
    /// and none of Core's methods.
    pub(crate) fn recorded(core_id: String) -> Self {
        Self { generation: 1, version: String::new(), methods: Vec::new(), core: Identity { id: core_id } }
    }

    pub fn supports(&self, method: &str) -> bool {
        self.methods.iter().any(|name| name == method)
    }

    pub(crate) fn supports_reviewed_role(&self) -> bool {
        self.supports(REVIEWED_RUN) && self.supports(REVIEWED_SEND)
    }

    pub(crate) fn supports_completion_start(&self) -> bool {
        #[cfg(any(test, feature = "fleet-test-fixture"))]
        return self.supports(COMPLETION_START);
        #[cfg(not(any(test, feature = "fleet-test-fixture")))]
        false
    }

    pub(crate) fn supports_completion_send(&self) -> bool {
        #[cfg(any(test, feature = "fleet-test-fixture"))]
        return self.supports(COMPLETION_SEND);
        #[cfg(not(any(test, feature = "fleet-test-fixture")))]
        false
    }
}

#[derive(Clone, Default, Deserialize)]
pub struct Status {
    pub state: String,
    pub kind: Option<String>,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub msg: String,
}

impl Status {
    fn exposed_error_msg(&self) -> Option<String> {
        if self.state != "error" {
            return None;
        }
        let masked = crate::secret_mask::mask(&self.msg);
        let single_line = masked.split_whitespace().collect::<Vec<_>>().join(" ");
        if single_line.is_empty() {
            return None;
        }
        let mut out = String::new();
        for ch in single_line.chars().take(200) {
            out.push(ch);
        }
        Some(out)
    }
}

impl Serialize for Status {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let msg = self.exposed_error_msg();
        let len = 1 + usize::from(self.kind.is_some()) + usize::from(msg.is_some());
        let mut s = serializer.serialize_struct("Status", len)?;
        s.serialize_field("state", &self.state)?;
        if let Some(kind) = &self.kind {
            s.serialize_field("kind", kind)?;
        }
        if let Some(msg) = &msg {
            s.serialize_field("msg", msg)?;
        }
        s.end()
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct FirstMessage {
    pub sent: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Terminal {
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub address: String,
    pub name: Option<String>,
    pub state: String,
    pub status: Option<Status>,
    #[serde(default, skip_serializing)]
    pub status_ms: Option<i64>,
    #[serde(default, skip_serializing)]
    pub pid: Option<u32>,
    pub template: Option<String>,
    pub created_ms: u64,
    pub exit_code: Option<i32>,
    pub reason: Option<String>,
    pub first_message: Option<FirstMessage>,
    /// How messages reach a session that is not typed into (`dispatch::structured::Protocol`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_transport: Option<String>,
    /// Whether the session has a terminal to attach to. Only the holder has sessions without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interactive: Option<bool>,
    /// Whether the program ever reported its status. Core types a launch's first task only after that.
    #[serde(default, skip_serializing)]
    reported: bool,
    /// How many times the program's status left `working`.
    #[serde(default, skip_serializing)]
    turn: u64,
    #[serde(default, skip_serializing)]
    labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing)]
    keep: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Template {
    pub name: String,
    pub description: String,
    pub error: Option<String>,
    #[serde(default, skip_serializing)]
    pub command: String,
}

pub struct LaunchEnv<'a> {
    pub auto_mode: bool,
    pub review_every_tool: bool,
    pub key: &'a str,
    pub journal: &'a str,
    pub approval_socket: &'a str,
    pub vault_session: Option<(String, &'a str)>,
    pub model: Option<&'a crate::runtimes::LaunchModel>,
    pub effort: Option<&'a str>,
    pub results: Option<&'a str>,
    pub opencode_first_task: Option<&'a str>,
    /// A helper's parent terminal and starting folder (`helpers`); `None` for an agent a person starts.
    pub helper: Option<HelperOf<'a>>,
    pub workspace: Option<&'a str>,
}

pub struct HelperOf<'a> {
    pub parent: &'a str,
    pub cwd: Option<&'a str>,
    pub tmp_dir: Option<&'a str>,
}

pub enum LaunchSource {
    Template(String, String),
    CodexHelper(String, String),
    /// A pinned private review wrapper executable for any verified review provider (Codex, Antigravity, Claude).
    /// Without a task nothing is typed: the session gets it over its structured transport.
    Review(String, crate::helpers::ReviewProgram, Option<String>),
    /// The template's program alone: nothing is typed (`warm`).
    Warm(String),
    FixtureWarm { template: String, core: String },
    DirectOpenCode(String, String),
    Reviewed { role: crate::bot_agent_settings::ReviewedRole, task: Option<String> },
}

#[derive(Deserialize, Serialize)]
pub struct Output {
    pub text: String,
    #[serde(skip_serializing)]
    complete: Option<bool>,
}

impl Output {
    pub(crate) fn new(text: String, complete: Option<bool>) -> Self {
        Self { text, complete }
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.complete != Some(false)
    }
}

#[derive(Default, Deserialize, Serialize)]
pub struct Delivery {
    pub status: Option<String>,
    pub started: Option<bool>,
    #[serde(skip)]
    pub(crate) blocked_window: Option<BlockedWindow>,
    /// Set only when a blocked modal window stopped the send before any
    /// `terminal.send` / `send_reviewed` RPC was issued (nothing was typed).
    #[serde(skip)]
    pub(crate) blocked_before_send: bool,
}

#[derive(Deserialize)]
pub(crate) struct TerminalSend {
    #[serde(flatten)]
    pub(crate) delivery: Delivery,
    pub(crate) turn: Option<u64>,
}

#[derive(Deserialize)]
pub struct StagedFile {
    pub path: String,
    pub bytes: usize,
}

#[derive(Deserialize)]
pub(crate) struct ModelProbeOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub truncated: bool,
    pub timed_out: bool,
}

/// Another machine this Core added (`hc machine add`), with its connection as it is now.
#[derive(Clone, Deserialize)]
pub(crate) struct Machine {
    pub name: String,
    pub target: String,
    #[serde(default)]
    pub via: bool,
    #[serde(default)]
    pub temporary: bool,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub version: String,
    /// connecting, connected, needs_login or unreachable. Empty in the answer to adding one.
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub since_ms: Option<u64>,
    #[serde(default)]
    pub why: Option<String>,
    #[serde(default)]
    pub keeps_running_after_logout: Option<bool>,
    #[serde(default)]
    pub logout_linger_user: Option<String>,
}

/// One program run on a machine without a terminal (`machine.exec`). The output is base64.
#[derive(Deserialize)]
pub(crate) struct Ran {
    pub code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub timed_out: bool,
    pub ms: u64,
}

/// What a machine runs: a program and its arguments as given, or one line for its shell.
pub(crate) enum Program<'a> {
    Argv(&'a [String]),
    Line(&'a str),
}

/// Lines of a text file on a machine (`file.read`).
#[derive(Deserialize)]
pub(crate) struct FileLines {
    pub text: String,
    pub first: usize,
    pub last: usize,
    pub lines: usize,
}

#[derive(Deserialize)]
pub(crate) struct Written {
    pub path: String,
    pub bytes: usize,
}

#[derive(Deserialize)]
struct RpcError {
    message: String,
    data: Option<RpcErrorData>,
}

#[derive(Deserialize)]
struct RpcErrorData {
    kind: String,
}

/// Calls that this process made to a Herdr Core since it started. A call that was refused or not answered counts
/// too: it still shows that something needs Core. `GET /api/dispatch/status` reports them, so that a soak can show
/// that nothing does. They are not kept over a restart, so a soak also has to look at `since_ms`.
pub(crate) struct Calls {
    since_ms: i64,
    seen: std::sync::Mutex<SeenCalls>,
}

#[derive(Default)]
struct SeenCalls {
    total: u64,
    last_ms: Option<i64>,
    by_method: BTreeMap<String, u64>,
}

static CALLS: std::sync::LazyLock<Calls> =
    std::sync::LazyLock::new(|| Calls::since(crate::history::now()));

/// The first use sets `since_ms`, so the server asks for it when it starts.
pub(crate) fn calls() -> &'static Calls {
    &CALLS
}

impl Calls {
    fn since(since_ms: i64) -> Self {
        Self { since_ms, seen: Default::default() }
    }

    pub(crate) fn record(&self, method: &str) {
        self.record_at(method, crate::history::now());
    }

    fn record_at(&self, method: &str, at: i64) {
        let mut seen = self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.total += 1;
        seen.last_ms = Some(at);
        *seen.by_method.entry(method.to_owned()).or_default() += 1;
    }

    pub(crate) fn snapshot(&self) -> Value {
        let seen = self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        json!({
            "since_ms": self.since_ms,
            "total": seen.total,
            "last_ms": seen.last_ms,
            "by_method": seen.by_method,
        })
    }
}

struct SingleFlight<T> {
    next_id: std::sync::atomic::AtomicU64,
    in_flight: std::sync::Mutex<
        std::collections::HashMap<PathBuf, (u64, tokio::sync::watch::Receiver<Option<Result<T, Failure>>>)>,
    >,
}

impl<T> Default for SingleFlight<T> {
    fn default() -> Self {
        Self {
            next_id: std::sync::atomic::AtomicU64::new(1),
            in_flight: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

struct FlightGuard<T: 'static> {
    table: &'static SingleFlight<T>,
    path: PathBuf,
    id: u64,
    removed: bool,
}

impl<T: 'static> FlightGuard<T> {
    fn remove_now(&mut self) {
        if self.removed {
            return;
        }
        self.removed = true;
        let mut map = self
            .table
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.get(&self.path).is_some_and(|(id, _)| *id == self.id) {
            map.remove(&self.path);
        }
    }
}

impl<T: 'static> Drop for FlightGuard<T> {
    fn drop(&mut self) {
        self.remove_now();
    }
}

impl<T: Clone + Send + Sync + 'static> SingleFlight<T> {
    /// Coalesces concurrent calls for the same Core socket into one in-flight RPC.
    /// The map entry is removed before waking waiters so subsequent sequential calls
    /// always observe fresh Core state, and a waiter that drops/times out early never
    /// cancels the shared flight or wedges other callers.
    async fn run<F>(&'static self, path: &Path, make: impl FnOnce() -> F) -> Result<T, Failure>
    where
        F: std::future::Future<Output = Result<T, Failure>> + Send + 'static,
    {
        let mut rx = {
            let mut map = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((_, existing)) = map.get(path) {
                existing.clone()
            } else {
                let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (tx, rx) = tokio::sync::watch::channel(None);
                map.insert(path.to_owned(), (id, rx.clone()));
                let fut = make();
                let key = path.to_owned();
                tokio::spawn(async move {
                    let mut guard = FlightGuard {
                        table: self,
                        path: key,
                        id,
                        removed: false,
                    };
                    let result = fut.await;
                    // Remove before sending so any sequential caller woken by this result starts a fresh RPC.
                    guard.remove_now();
                    let _ = tx.send(Some(result));
                });
                rx
            }
        };
        loop {
            if let Some(result) = rx.borrow().clone() {
                return result;
            }
            if rx.changed().await.is_err() {
                return Err(Failure::Unreachable);
            }
        }
    }
}

static AGENTS_FLIGHT: std::sync::LazyLock<SingleFlight<Vec<Terminal>>> =
    std::sync::LazyLock::new(SingleFlight::default);
static IDENTIFY_FLIGHT: std::sync::LazyLock<SingleFlight<Hello>> =
    std::sync::LazyLock::new(SingleFlight::default);

impl Core {
    async fn connect(&self) -> Result<UnixStream, Failure> {
        #[cfg(test)]
        if let Some(socket) = tests::connection() {
            return socket;
        }
        timeout(Duration::from_secs(2), UnixStream::connect(&self.0))
            .await
            .map_err(|_| Failure::Unreachable)?
            .map_err(|_| Failure::Unreachable)
    }

    async fn rpc<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        seconds: u64,
        mutating: bool,
    ) -> Result<T, Failure> {
        calls().record(method);
        let mut socket = self.connect().await?;
        let exchange = async {
            let mut request = serde_json::to_vec(
                &json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
            )
            .map_err(io::Error::other)?;
            request.push(b'\n');
            socket.write_all(&request).await?;
            let mut line = Vec::new();
            BufReader::new(socket)
                .take(MAX_REPLY)
                .read_until(b'\n', &mut line)
                .await?;
            if line.last() != Some(&b'\n') {
                let got = line.len();
                return Err(if got as u64 >= MAX_REPLY {
                    io::Error::new(io::ErrorKind::InvalidData, format!("the reply is longer than {MAX_REPLY} bytes"))
                } else {
                    io::Error::new(io::ErrorKind::UnexpectedEof, format!("Core closed the connection after {got} bytes"))
                });
            }
            Ok::<_, io::Error>(line)
        };
        // After a mutating request was sent, no lost answer proves that Core did nothing: always uncertain,
        // because callers type a message again after `Unreachable`. A read has no such doubt. There a dropped
        // or late connection is a Core that could not be reached; only a complete wrong answer is `Protocol`.
        let lost = |read: Failure, why: &str| {
            eprintln!("Herdr Core {method}: {why}");
            if mutating { Failure::Uncertain } else { read }
        };
        // Names the place of a JSON fault, never its text: an answer can hold a private screen.
        let unreadable = |error: serde_json::Error| {
            lost(Failure::Protocol, &format!(
                "unexpected answer ({:?} error at line {}, column {})", error.classify(), error.line(), error.column(),
            ))
        };
        let line = timeout(Duration::from_secs(seconds), exchange)
            .await
            .map_err(|_| lost(Failure::Unreachable, &format!("no answer within {seconds} s")))?
            .map_err(|error| {
                let read = if error.kind() == io::ErrorKind::InvalidData { Failure::Protocol } else { Failure::Unreachable };
                lost(read, &format!("{:?}: {error}", error.kind()))
            })?;
        let mut reply: Value = serde_json::from_slice(&line).map_err(unreadable)?;
        if reply["jsonrpc"] != "2.0" || reply["id"] != 1 {
            return Err(lost(Failure::Protocol, "the answer is not JSON-RPC 2.0 for this request"));
        }
        match (reply.get("result").is_some(), reply.get("error").is_some()) {
            (true, false) => serde_json::from_value(reply["result"].take()).map_err(unreadable),
            (false, true) => {
                let error: RpcError =
                    serde_json::from_value(reply["error"].take()).map_err(unreadable)?;
                Err(Failure::Rejected(
                    error.data.map(|data| data.kind).unwrap_or_default(),
                    crate::person_profile::strip_prompt_context(error.message),
                ))
            }
            _ => Err(lost(Failure::Protocol, "the answer needs exactly one of result and error")),
        }
    }

    pub async fn identify(&self) -> Result<Hello, Failure> {
        #[cfg(test)]
        if tests::has_connection() {
            return self.identify_uncached().await;
        }
        let core = self.clone();
        IDENTIFY_FLIGHT
            .run(&self.0, move || async move { core.identify_uncached().await })
            .await
    }

    async fn identify_uncached(&self) -> Result<Hello, Failure> {
        let hello: Hello = self.rpc("hello", json!({"generation":1}), 5, false).await?;
        if hello.generation == 1
            && [
                "templates.list",
                "terminal.get",
                "terminal.list",
                "terminal.run",
                "terminal.read",
                "terminal.send",
                "terminal.interrupt",
                "terminal.kill",
            ]
            .iter()
            .all(|required| hello.supports(required))
        {
            Ok(hello)
        } else {
            Err(Failure::Protocol)
        }
    }

    pub(crate) async fn runtime_models(
        &self,
        agent: crate::runtimes::ModelAgent,
        template: &str,
        helper: &str,
        env: &BTreeMap<&str, &str>,
        journal: &Path,
    ) -> Result<ModelProbeOutput, Failure> {
        let command = match agent {
            crate::runtimes::ModelAgent::Codex => "codex-models",
            crate::runtimes::ModelAgent::OpenCode => "opencode-models",
            crate::runtimes::ModelAgent::Antigravity => "antigravity-models",
            crate::runtimes::ModelAgent::Claude => "claude-models",
            crate::runtimes::ModelAgent::Gemini => {
                return Err(Failure::Input(
                    "This runtime has no supported model listing.",
                ));
            }
        };
        self.runtime_probe(template, helper, command, env, journal).await
    }

    pub(crate) async fn runtime_probe(
        &self,
        template: &str,
        helper: &str,
        command: &str,
        env: &BTreeMap<&str, &str>,
        journal: &Path,
    ) -> Result<ModelProbeOutput, Failure> {
        let mut env: BTreeMap<&str, String> = env
            .iter()
            .map(|(name, value)| (*name, (*value).to_owned()))
            .collect();
        if let Some(dir) = crate::ai_accounts::credential_dir(journal, template) {
            for (name, value) in crate::ai_accounts::environment(&template, &dir) {
                env.insert(name, value);
            }
        }
        // Literal template assignments take precedence, as they do in a terminal launch.
        if let Some((path, override_name, executable)) = crate::service::stock_ai_environment(template) {
            env.entry("PATH").or_insert_with(|| path.clone());
            env.entry(crate::service::AGENT_PATH_ENV).or_insert(path);
            env.entry(override_name).or_insert(executable);
        } else if let Some(path) = agent_path() {
            env.entry("PATH").or_insert(path);
        }
        self.rpc(
            "machine.exec",
            json!({"argv":[helper,command],"env":env,"timeout":35}),
            40,
            false,
        )
        .await
    }

    /// Follows Core's fact changes for the terminals `filter` selects (`events.subscribe`) and tells `changed`
    /// after each one. Returns when the connection ends or Core stops sending its 15-second heartbeat.
    pub(crate) async fn follow(&self, filter: Value, changed: &tokio::sync::Notify) {
        #[derive(Deserialize)]
        struct Line {
            method: Option<String>,
            result: Option<serde::de::IgnoredAny>,
        }
        calls().record("events.subscribe");
        let Ok(Ok(socket)) = timeout(Duration::from_secs(2), UnixStream::connect(&self.0)).await
        else {
            return;
        };
        // Core treats a closed write side as the end of the subscription, so keep it open.
        let (read, mut write) = socket.into_split();
        let Ok(mut request) = serde_json::to_vec(
            &json!({"jsonrpc":"2.0","id":1,"method":"events.subscribe","params":filter}),
        ) else {
            return;
        };
        request.push(b'\n');
        if write.write_all(&request).await.is_err() {
            return;
        }
        let mut input = BufReader::new(read);
        let mut line = Vec::new();
        let mut subscribed = false;
        loop {
            line.clear();
            let read = timeout(
                Duration::from_secs(45),
                (&mut input).take(MAX_REPLY).read_until(b'\n', &mut line),
            )
            .await;
            if !matches!(read, Ok(Ok(count)) if count > 0) || line.last() != Some(&b'\n') {
                return;
            }
            let Ok(message) = serde_json::from_slice::<Line>(&line) else {
                return;
            };
            match message.method.as_deref() {
                // The answer comes first: the matching terminals, or an error. Whatever changed before
                // this moment was not announced, so have the listener read once now.
                None if !subscribed && message.result.is_some() => {
                    subscribed = true;
                    changed.notify_one();
                }
                Some("heartbeat") if subscribed => {}
                Some(_) if subscribed => changed.notify_one(),
                _ => return,
            }
        }
    }

    pub(crate) async fn machines(&self) -> Result<Vec<Machine>, Failure> {
        #[derive(Deserialize)]
        struct List {
            machines: Vec<Machine>,
        }
        Ok(self
            .rpc::<List>("machine.list", json!({}), 5, false)
            .await?
            .machines)
    }

    /// Dials a machine now instead of at Core's next retry, and gives its connection afterwards.
    pub(crate) async fn dial_machine(&self, name: &str) -> Result<Machine, Failure> {
        self.rpc("machine.connect", json!({"machine":name}), 40, false)
            .await
    }

    /// Forgets a machine here. Its programs keep running there.
    pub(crate) async fn forget_machine(&self, name: &str) -> Result<(), Failure> {
        self.rpc::<serde::de::IgnoredAny>("machine.rm", json!({"machine":name}), 15, true)
            .await
            .map(|_| ())
    }

    /// Runs one program in `cwd` on the machine `on`, with no terminal, for at most `seconds`.
    pub(crate) async fn run_on(
        &self,
        on: Option<&str>,
        cwd: &str,
        program: Program<'_>,
        seconds: u64,
    ) -> Result<Ran, Failure> {
        let mut params = json!({"on":on,"cwd":cwd,"timeout":seconds});
        match program {
            Program::Argv(argv) => params["argv"] = json!(argv),
            Program::Line(line) => params["line"] = line.into(),
        }
        // Core ends the program at `seconds`; the rest is for the answer to travel back.
        self.rpc("machine.exec", params, seconds + 20, true).await
    }

    /// The fixture Core accepts encoded stdin as data on its private socket.
    #[cfg(any(test, feature = "fleet-test-fixture"))]
    pub(crate) async fn run_fixture_worker(
        &self, on: &str, argv: &[String], input: &[u8], seconds: u64,
    ) -> Result<Ran, Failure> {
        self.rpc("fixture.machine.exec_stdin", json!({
            "on": on, "cwd": "/", "argv": argv, "stdin": STANDARD.encode(input), "timeout": seconds,
        }), seconds + 20, true).await
    }

    pub(crate) async fn read_on(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<FileLines, Failure> {
        self.rpc(
            "file.read",
            json!({"on":on,"cwd":cwd,"path":path,"offset":offset,"limit":limit}),
            40,
            false,
        )
        .await
    }

    pub(crate) async fn write_on(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        text: &str,
    ) -> Result<Written, Failure> {
        self.rpc(
            "file.write",
            json!({"on":on,"cwd":cwd,"path":path,"data":STANDARD.encode(text)}),
            40,
            true,
        )
        .await
    }

    /// Replaces each `old` text, found exactly once, with its `new`; all of them or none.
    pub(crate) async fn edit_on(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        edits: &[(String, String)],
    ) -> Result<Written, Failure> {
        let edits: Vec<Value> = edits
            .iter()
            .map(|(old, new)| json!({"old":old,"new":new}))
            .collect();
        self.rpc(
            "file.edit",
            json!({"on":on,"cwd":cwd,"path":path,"edits":edits}),
            40,
            true,
        )
        .await
    }

    pub async fn agents(&self) -> Result<Vec<Terminal>, Failure> {
        #[cfg(test)]
        if tests::has_connection() {
            return self.agents_uncached().await;
        }
        let core = self.clone();
        AGENTS_FLIGHT
            .run(&self.0, move || async move { core.agents_uncached().await })
            .await
    }

    async fn agents_uncached(&self) -> Result<Vec<Terminal>, Failure> {
        #[derive(Deserialize)]
        struct List {
            terminals: Vec<Terminal>,
        }
        let mut list: List = self
            .rpc(
                "terminal.list",
                json!({"all":true,"labels":{(LABEL):LABEL_VALUE}}),
                5,
                false,
            )
            .await?;
        for terminal in &mut list.terminals {
            terminal.hydrate_template();
        }
        list.terminals.retain(Terminal::managed);
        list.terminals
            .sort_by_key(|terminal| std::cmp::Reverse(terminal.created_ms));
        Ok(list.terminals)
    }

    pub(crate) async fn account_references(&self, template: &str) -> Result<Vec<String>, Failure> {
        #[derive(Deserialize)]
        struct List { terminals: Vec<Terminal> }
        let mut list: List = self.rpc("terminal.list", json!({}), 5, false).await?;
        let mut references = Vec::new();
        for terminal in &mut list.terminals {
            if terminal.require_live().is_err() { continue; }
            terminal.hydrate_template();
            if terminal.labels.get(SIGN_IN_TEMPLATE_LABEL).is_some_and(|name| name == template) {
                references.push("Active sign-in".to_owned());
            } else if terminal.template.as_deref() == Some(template) {
                references.push(format!("Live terminal {}", terminal.name.as_deref().unwrap_or(&terminal.address)));
            }
        }
        Ok(references)
    }

    /// Starts `line` in a terminal that signs `program` in for `template`, or returns the one that is still doing so.
    pub(crate) async fn start_sign_in(&self, program: &str, template: &str, line: &str, journal: &Path) -> Result<Terminal, Failure> {
        #[derive(Deserialize)]
        struct List {
            terminals: Vec<Terminal>,
        }
        let list: List = self
            .rpc("terminal.list", json!({"labels":{(LABEL):SIGN_IN_VALUE}}), 5, false)
            .await?;
        let same = |t: &Terminal| {
            t.signs_in() == Some(program) && t.labels.get(SIGN_IN_TEMPLATE_LABEL).map(String::as_str) == Some(template)
        };
        if let Some(open) = list.terminals.into_iter().find(|t| same(t) && t.require_live().is_ok()) {
            return Ok(open);
        }
        // Core names are unique among live terminals and limited to 32 ASCII characters.
        let digest = format!("{:x}", Sha256::digest(format!("{program}\0{template}")));
        let name = format!("sign-in-{digest:.24}");
        let mut params = json!({
            "name":name,"argv":[],"line":line,"wait":false,"no_parent":true,
            "labels":{(LABEL):SIGN_IN_VALUE,(SIGN_IN_LABEL):program,(SIGN_IN_TEMPLATE_LABEL):template},"size":{"cols":200,"rows":40},
            "env":{(crate::vault::KEY_FILE):""}
        });
        if let Some((path, override_name, executable)) = crate::service::stock_ai_environment(&template) {
            params["env"]["PATH"] = path.clone().into();
            params["env"][crate::service::AGENT_PATH_ENV] = path.into();
            params["env"][override_name] = executable.into();
        } else if let Some(path) = agent_path() {
            params["env"]["PATH"] = path.into();
        }
        if let Some(dir) = crate::ai_accounts::credential_dir(journal, template) {
            for (key, value) in crate::ai_accounts::environment(&template, &dir) {
                params["env"][key] = value.into();
            }
        }
        if let Some(cwd) = agent_cwd().map_err(|_| Failure::Input(AGENT_CWD_ERROR))? {
            params["cwd"] = cwd.into();
        }
        let terminal: Terminal = match self.rpc("terminal.run", params, 30, true).await {
            Err(Failure::Rejected(kind, _)) if kind == "name_taken" => {
                // Another request may have started this login between the list and the launch.
                let open: Terminal = self.rpc("terminal.get", json!({"terminal":name}), 5, false).await?;
                open.require_live()?;
                open
            }
            result => result?,
        };
        if same(&terminal) { Ok(terminal) } else { Err(Failure::Uncertain) }
    }

    /// What a sign-in terminal shows now.
    pub(crate) async fn sign_in_screen(&self, terminal: &Terminal) -> Result<String, Failure> {
        Ok(self.read_screen(terminal).await?.text)
    }

    pub async fn templates(&self) -> Result<Vec<Template>, Failure> {
        #[derive(Deserialize)]
        struct List {
            templates: Vec<Template>,
        }
        Ok(self
            .rpc::<List>("templates.list", json!({}), 5, false)
            .await?
            .templates)
    }

    pub async fn launch(
        &self,
        name: String,
        source: LaunchSource,
        env: LaunchEnv<'_>,
    ) -> Result<Terminal, Failure> {
        let mut review_program = None;
        let mut codex_task = None;
        let mut review_task = None;
        let mut reviewed = None;
        let (template, task, line, fixture_core) = match source {
            LaunchSource::Review(template, program, task) => {
                if let Some(task) = task {
                    crate::person_profile::validate_prompt(&task)?;
                    if program.is_codex() {
                        codex_task = Some(task);
                    } else {
                        review_task = Some(task);
                    }
                }
                review_program = Some(program);
                (template, None, None, None)
            }
            LaunchSource::CodexHelper(template, task) => {
                crate::person_profile::validate_prompt(&task)?;
                codex_task = Some(task);
                (template, None, None, None)
            }
            LaunchSource::Template(template, task) => (template, Some(task), None, None),
            LaunchSource::Warm(template) => (template, None, None, None),
            LaunchSource::FixtureWarm { template, core } => (template, None, None, Some(core)),
            LaunchSource::DirectOpenCode(template, command) => (template, None, Some(command), None),
            LaunchSource::Reviewed { role, task } => {
                let template = role.template.clone();
                reviewed = Some(role);
                (template, task, None, None)
            }
        };
        if !valid_name(&name) || !valid_name(&template) {
            return Err(Failure::Input(
                "Use 1–32 lowercase letters, digits, dots, dashes or underscores for the agent and template names.",
            ));
        }
        if let Some(task) = task.as_deref() {
            crate::person_profile::validate_prompt(task)?;
        }
        let mut labels = BTreeMap::from([(LABEL, LABEL_VALUE), (LAUNCH_LABEL, env.key)]);
        let argv = match (task, &line, &review_program) {
            (Some(task), _, _) => vec![template.clone(), task],
            (None, _, Some(_)) => {
                labels.insert(REVIEW_TEMPLATE, &template);
                Vec::new() // Set the verified argv after waiting for launch capacity.
            }
            (None, None, None) => vec![template.clone()],
            (None, Some(_), None) => {
                // Calling terminal.run with a template name would paste its Markdown body.
                labels.insert(TEMPLATE_LABEL, &template);
                Vec::new()
            }
        };
        let mut params = json!({
            "name":name,"argv":argv,"line":line,"wait":false,"no_parent":true,
            "labels":labels,"size":{"cols":100,"rows":30},
            "env":{"SWARMHUB_JOURNAL":env.journal,"SWARMHUB_LAUNCH_KEY":env.key,
                   "SWARMHUB_AI_ACCOUNT_TEMPLATE":"",
                   "SWARMHUB_APPROVAL_SOCKET":env.approval_socket,
                   (crate::agent::TOOL_REVIEW_ENV):if env.review_every_tool { "1" } else { "" },
                   (crate::bot_agent_settings::AUTO_ENV):if env.auto_mode { "1" } else { "" },
                   (crate::runtimes::MODEL_ENV):env.model.and_then(crate::runtimes::LaunchModel::builtin).unwrap_or_default(),
                   (crate::runtimes::CUSTOM_MODEL_ENV):env.model.and_then(crate::runtimes::LaunchModel::environment).unwrap_or_default(),
                   (crate::runtimes::EFFORT_ENV):env.effort.unwrap_or_default(),
                   (crate::opencode_agent::first_task::ENV):env.opencode_first_task.unwrap_or_default(),
                   "SWARMHUB_RESULTS":env.results.unwrap_or_default(),
                   (crate::helpers::SPOOL_ENV):crate::helpers::spool_directory()
                       .and_then(|folder| folder.into_os_string().into_string().ok()).unwrap_or_default()}
        });
        if let Ok(exe) = std::env::current_exe()
            && let Some(path) = exe.to_str()
        {
            params["env"]["SWARMHUB_PUBLISHER"] = path.into();
        }
        // Mask a key path even if a manually started Core inherited it.
        params["env"][crate::vault::KEY_FILE] = "".into();
        if let Some((session, kid)) = env.vault_session {
            params["labels"][VAULT_KID_LABEL] = kid.into();
            params["env"][crate::vault::SESSION_ENV] = session.into();
        }
        // Started by `service run`, the server knows the PATH the person's own shell has. Core may have been
        // started with a shorter one (by launchd, at login), and an agent program is found through it.
        if let Some((path, override_name, executable)) = crate::service::stock_ai_environment(&template) {
            params["env"]["PATH"] = path.clone().into();
            params["env"][crate::service::AGENT_PATH_ENV] = path.into();
            params["env"][override_name] = executable.into();
        } else if let Some(path) = agent_path() {
            params["env"]["PATH"] = path.into();
        }
        let managed_dir = crate::ai_accounts::credential_dir(Path::new(env.journal), &template);
        let _account_guard = if let Some(dir) = managed_dir {
            let guard = crate::ai_accounts::MUTATION.lock().await;
            if !dir.is_dir() {
                return Err(Failure::Input("This AI account no longer exists."));
            }
            for (key, value) in crate::ai_accounts::environment(&template, &dir) {
                params["env"][key] = value.into();
            }
            params["env"]["SWARMHUB_AI_ACCOUNT_TEMPLATE"] = template.clone().into();
            Some(guard)
        } else {
            None
        };
        if let Some(helper) = &env.helper {
            // Keep `no_parent: true` (set above) so parent session rollovers (such as
            // human-triggered model/provider switches) do not cascade-kill running
            // helpers in Core. SwarmHub tracks helper ownership in the `helpers` table
            // and reaps finished helpers via `stop_after_seconds`. Core's own notes stay
            // off: they would be typed into the parent as if a person had written them.
            let _ = helper.parent;
            if let Some(tmp_dir) = helper.tmp_dir {
                params["env"][crate::helpers::tmp::ENV] = tmp_dir.into();
            }
            params["no_notify"] = true.into();
        }
        // Check the composer against the same directory we give Core, including
        // the default for helpers launched without --here or a worktree.
        let cwd = match env.helper.as_ref().and_then(|h| h.cwd).or(env.workspace) {
            Some(path) => Some(path.to_owned()),
            None => agent_cwd().map_err(|_| Failure::Input(AGENT_CWD_ERROR))?,
        };
        if let Some(path) = &cwd {
            params["cwd"] = json!(path);
        }
        let method = if let Some(role) = &reviewed {
            if !env.review_every_tool || env.auto_mode {
                return Err(Failure::Input(crate::bot_agent_settings::ROLE_UNAVAILABLE));
            }
            params["expected_core"] = json!(role.core);
            params["expected_command_sha256"] = json!(role.command_sha256);
            REVIEWED_RUN
        } else { match fixture_core {
            #[cfg(any(test, feature = "fleet-test-fixture"))]
            Some(core) => {
                params["core"] = core.into();
                COMPLETION_START
            }
            #[cfg(not(any(test, feature = "fleet-test-fixture")))]
            Some(_) => return Err(Failure::Input("Fixture launches are disabled.")),
            None => "terminal.run",
        }};
        let mut terminal: Terminal = {
            let _capacity = if matches!(method, "terminal.run" | REVIEWED_RUN) {
                crate::launch_capacity::reserve(self).await?
            } else {
                None
            };
            if let Some(program) = &review_program {
                let (argv, publisher) = program.checked_argv()?;
                params["env"]["SWARMHUB_PUBLISHER"] = json!(publisher);
                params["argv"] = json!(argv);
            }
            self.rpc(method, params, 85, true).await?
        };
        terminal.hydrate_template();
        if let Some(role) = &reviewed
            && (terminal.launch_key() != Some(env.key)
                || terminal.template.as_deref() != Some(role.template.as_str())
                || terminal.labels.get(REVIEWED_LABEL) != Some(&role.command_sha256))
        {
            return Err(Failure::Uncertain);
        }
        // A review that gets its task over a structured transport is checked here, as the typed ones are below.
        if review_program.is_some() && codex_task.is_none() && review_task.is_none()
            && (terminal.launch_key() != Some(env.key)
                || terminal.template.as_deref() != Some(template.as_str()))
        {
            return Err(Failure::Uncertain);
        }
        // Launch Codex helpers without a task in terminal.run. Only one owner
        // may type the first message, including on the template route.
        if let Some(task) = codex_task {
            if !terminal.managed() || terminal.launch_key() != Some(env.key)
                || terminal.template.as_deref() != Some(template.as_str())
            {
                return Err(Failure::Uncertain);
            }
            self.deliver_codex_helper(&mut terminal, &task, cwd.as_deref()).await;
            return Ok(terminal);
        }
        // Pinned non-Codex review helpers (Antigravity, Claude) launch with a verified
        // private executable rather than a mutable template name, so deliver the first
        // review prompt once the terminal reports idle while keeping `review_program` alive.
        if let Some(task) = review_task {
            if !terminal.managed() || terminal.launch_key() != Some(env.key)
                || terminal.template.as_deref() != Some(template.as_str())
            {
                return Err(Failure::Uncertain);
            }
            self.deliver_review_helper(&mut terminal, &task).await;
            return Ok(terminal);
        }
        // Core returns the initial terminal snapshot with its first-message receipt. If it
        // withheld the task at a dialog, include the current status that explains why.
        if terminal.first_message.as_ref().is_some_and(|receipt| !receipt.sent)
            && let Ok(current) = self.agent(&terminal.address, terminal.created_ms).await
            && current.launch_key() == terminal.launch_key()
        {
            terminal.status = current.status;
            if terminal.status.as_ref().is_some_and(|s| s.state == "blocked" && s.kind.as_deref() == Some("auth"))
                && let Some(receipt) = &mut terminal.first_message
            {
                receipt.reason = Some("Sign in to the agent, then retry this message.".into());
            }
        }
        if terminal.managed() {
            Ok(terminal)
        } else {
            Err(Failure::Uncertain)
        }
    }

    async fn codex_composer(&self, terminal: &Terminal, cwd: Option<&str>) -> Option<String> {
        let screen = self.read_screen(terminal).await.ok()?;
        (screen.is_complete() && codex_composer_ready(&screen.text, cwd)).then_some(screen.text)
    }

    // Core can omit status.app on either read. The verified launch, template,
    // turn and untouched welcome are still required before a second write.
    async fn helper_at_welcome(&self, original: &Terminal, welcome: &str, cwd: Option<&str>) -> bool {
        sleep(Duration::from_secs(2)).await;
        let Ok(screen) = self.read_screen(original).await else {
            return false;
        };
        // A bare startup composer may have become the full welcome. Never
        // retry on a bare composer alone or after another screen took over.
        if !screen.is_complete() || !codex_welcome(&screen.text, cwd)
            || (welcome.trim() != CODEX_EMPTY_PROMPT && screen.text != welcome)
        {
            return false;
        }
        self.agent(&original.address, original.created_ms).await.is_ok_and(|current| {
            current.require_live().is_ok()
                && current.launch_key() == original.launch_key()
                && current.template == original.template
                && current.first_message.is_none()
                && current.turn() == 0
                && current.codex_idle()
        })
    }

    const AUTH_BLOCKED_GRACE: Duration = Duration::from_secs(6);

    /// Transient `blocked/auth` blips happen during CLI startup (e.g. Antigravity 1.6.0
    /// loading OAuth); only abort once `blocked/auth` persists for `AUTH_BLOCKED_GRACE`.
    fn blocked_helper_reason(
        status: Option<&Status>,
        auth_blocked_since: &mut Option<Instant>,
    ) -> Option<&'static str> {
        let Some(status) = status.filter(|s| s.state == "blocked") else {
            *auth_blocked_since = None;
            return None;
        };
        if status.kind.as_deref() == Some("auth") {
            let now = Instant::now();
            let since = *auth_blocked_since.get_or_insert(now);
            (now.duration_since(since) >= Self::AUTH_BLOCKED_GRACE)
                .then_some("Sign in to the agent, then retry this message.")
        } else {
            Some("The helper terminal is blocked.")
        }
    }

    async fn deliver_codex_helper(&self, terminal: &mut Terminal, task: &str, cwd: Option<&str>) {
        let until = Instant::now() + Duration::from_secs(75);
        let mut settled: Option<String> = None;
        let mut auth_blocked_since: Option<Instant> = None;
        let mut failures = 0;
        let reason = loop {
            if terminal.first_message.is_some() {
                return;
            }
            if terminal.require_live().is_err() {
                break "The helper process exited before delivery.";
            }
            // Core may report idle before the remote client has finished startup.
            // Require two identical frames, then recheck identity before typing.
            if terminal.turn() != 0 {
                return; // A turn has already run. Its provenance is unknown.
            }
            let idle = terminal.codex_idle();
            if Instant::now() >= until {
                break "The helper terminal did not become ready.";
            }
            if idle && let Some(welcome) = settled.take() {
                let mut result = match crate::person_profile::validate_prompt(task)
                    .and_then(|()| terminal.require_live())
                {
                    Ok(()) => self.send_terminal_rpc(&terminal.address, task, Some("idle")).await,
                    Err(error) => Err(error),
                };
                // Identical frames can hide ongoing PTY writes during startup.
                // Core refused before typing, so collect two fresh frames and
                // recheck the launch under the original readiness deadline.
                if result.as_ref().is_err_and(Failure::output_unsettled) {
                    continue;
                }
                // A disconnected RPC may still be in flight. Never replay a
                // lost receipt or type through a blocked/auth dialog.
                let retry = match &result {
                    Ok(sent) => sent.delivery.started == Some(false) && sent.turn.unwrap_or(0) == 0,
                    Err(Failure::Rejected(kind, _)) => matches!(
                        kind.as_str(), "cancelled" | "unavailable" | "status_mismatch"
                    ),
                    _ => false,
                };
                if retry && terminal.launch_key().is_some()
                    && self.helper_at_welcome(terminal, &welcome, cwd).await
                {
                    // A refused retry only settles delivery if Core also
                    // conclusively rejected the first send before typing.
                    let first_refused = result.as_ref().is_err_and(|error| {
                        matches!(crate::delivery_failure(error).0, crate::history::State::NotSent)
                    });
                    result = match crate::person_profile::validate_prompt(task)
                        .and_then(|()| terminal.require_live())
                    {
                        Ok(()) => self.send_terminal_rpc(&terminal.address, task, Some("idle")).await,
                        Err(error) => Err(error),
                    };
                    if result.is_err() && !first_refused {
                        return;
                    }
                }
                if !matches!(&result, Ok(sent) if sent.delivery.started != Some(false)) {
                    // Record the outcome without logging the task, screen or RPC payload.
                    let outcome = match &result {
                        Ok(_) => "no-start",
                        Err(Failure::Rejected(kind, _)) => kind.as_str(),
                        Err(_) => "no-receipt",
                    };
                    eprintln!("Codex helper {} initial delivery: {outcome}", terminal.address);
                }
                terminal.first_message = match result {
                    Ok(sent) if sent.delivery.started == Some(false) => None,
                    Ok(_) => Some(FirstMessage { sent: true, reason: None }),
                    Err(error) => match crate::delivery_failure(&error) {
                        (crate::history::State::NotSent, detail) => Some(FirstMessage {
                            sent: false,
                            reason: Some(detail.unwrap_or("Core could not accept the helper task.").into()),
                        }),
                        _ => None,
                    },
                };
                return;
            }
            if let Some(reason) = Self::blocked_helper_reason(terminal.status.as_ref(), &mut auth_blocked_since) {
                break reason;
            }
            settled = if idle && let Some(first) = self.codex_composer(terminal, cwd).await {
                sleep(Duration::from_secs(1)).await;
                self.codex_composer(terminal, cwd).await.filter(|second| second == &first)
            } else {
                sleep(Duration::from_millis(250)).await;
                None
            };
            match self.agent(&terminal.address, terminal.created_ms).await {
                Ok(current) if current.launch_key() == terminal.launch_key()
                    && current.template == terminal.template => {
                    *terminal = current;
                    failures = 0;
                }
                Ok(_) | Err(Failure::Missing) => break "The helper terminal changed.",
                Err(_) => {
                    settled = None;
                    failures += 1;
                    if failures >= 3 {
                        break "Core could not confirm the helper terminal was ready.";
                    }
                }
            }
        };
        terminal.first_message = Some(FirstMessage { sent: false, reason: Some(reason.into()) });
    }

    /// How many startup announcements are closed before the first message is typed anyway.
    const MAX_STARTUP_NOTICES: u32 = 3;
    /// How long a counted turn may stay unexplained by the screen before the first message is given up.
    const STARTUP_TURN_GRACE: Duration = Duration::from_secs(10);

    async fn deliver_review_helper(&self, terminal: &mut Terminal, task: &str) {
        let until = Instant::now() + Duration::from_secs(75);
        let mut auth_blocked_since: Option<Instant> = None;
        let mut failures = 0;
        let mut notices = 0;
        let mut unexplained_turn_since: Option<Instant> = None;
        let reason = loop {
            if terminal.first_message.is_some() {
                return;
            }
            if terminal.require_live().is_err() {
                break "The helper process exited before delivery.";
            }
            // Antigravity CLI can report `working` while it loads, which Core counts as a turn. Its untouched
            // welcome screen shows that nothing ran. That screen can also still be on its way.
            let untouched = terminal.turn() == 0 || self.antigravity_untouched(terminal).await;
            if untouched {
                unexplained_turn_since = None;
            } else {
                let now = Instant::now();
                let since = *unexplained_turn_since.get_or_insert(now);
                if !terminal.status.as_ref().is_some_and(|s| s.app == "antigravity")
                    || now.duration_since(since) >= Self::STARTUP_TURN_GRACE
                {
                    return; // A turn has already run. Its provenance is unknown.
                }
            }
            if Instant::now() >= until {
                break "The helper terminal did not become ready.";
            }
            if let Some(reason) = Self::blocked_helper_reason(terminal.status.as_ref(), &mut auth_blocked_since) {
                break reason;
            }
            if untouched && terminal.status.as_ref().is_some_and(|s| s.state == "idle") {
                // A new CLI version can open with announcements above its message box, one after another.
                let dismissed =
                    notices < Self::MAX_STARTUP_NOTICES && self.dismiss_antigravity_notice(terminal).await;
                let result = if dismissed {
                    notices += 1;
                    None
                } else {
                    Some(self.send_terminal(terminal, task, Some("idle")).await)
                };
                let settling = match &result {
                    None => true,
                    Some(Err(Failure::Rejected(kind, message))) => {
                        matches!(kind.as_str(), "not_ready" | "starting" | "status_mismatch")
                            || message.contains("is still starting")
                    }
                    // Core can report idle before the CLI has drawn its message box. Nothing was typed.
                    Some(Ok(sent)) => {
                        sent.delivery.blocked_before_send
                            && !sent.delivery.blocked_window.as_ref().is_some_and(BlockedWindow::is_window)
                    }
                    Some(Err(_)) => false,
                };
                if settling && Instant::now() < until {
                    sleep(Duration::from_millis(250)).await;
                    match self.agent(&terminal.address, terminal.created_ms).await {
                        Ok(current)
                            if current.launch_key() == terminal.launch_key()
                                && current.template == terminal.template =>
                        {
                            *terminal = current;
                            failures = 0;
                            continue;
                        }
                        Ok(_) | Err(Failure::Missing) => break "The helper terminal changed.",
                        Err(_) => {
                            failures += 1;
                            if failures >= 3 {
                                break "Core could not confirm the helper terminal was ready.";
                            }
                            continue;
                        }
                    }
                }
                let result = match result {
                    Some(Ok(sent)) if sent.delivery.blocked_before_send => {
                        if sent.delivery.blocked_window.as_ref().is_some_and(BlockedWindow::is_window) {
                            // A window is open, so nothing was typed: a definite refusal, not a lost receipt.
                            break WINDOW_OPEN;
                        }
                        break "The helper terminal did not become ready.";
                    }
                    // A startup screen can swallow the paste. Look once more, as every other send does.
                    Some(Ok(sent)) => self.recover_send(terminal, task, task, sent, || false, |_| true).await,
                    Some(Err(error)) => Err(error),
                    None => break "The helper terminal did not become ready.",
                };
                terminal.first_message = match result {
                    Ok(delivery) if delivery.started == Some(false) => None,
                    Ok(_) => Some(FirstMessage { sent: true, reason: None }),
                    Err(error) => match crate::delivery_failure(&error) {
                        (crate::history::State::NotSent, detail) => Some(FirstMessage {
                            sent: false,
                            reason: Some(detail.unwrap_or("Core could not accept the helper task.").into()),
                        }),
                        _ => None,
                    },
                };
                return;
            }
            sleep(Duration::from_millis(250)).await;
            match self.agent(&terminal.address, terminal.created_ms).await {
                Ok(current)
                    if current.launch_key() == terminal.launch_key()
                        && current.template == terminal.template =>
                {
                    *terminal = current;
                    failures = 0;
                }
                Ok(_) | Err(Failure::Missing) => break "The helper terminal changed.",
                Err(_) => {
                    failures += 1;
                    if failures >= 3 {
                        break "Core could not confirm the helper terminal was ready.";
                    }
                }
            }
        };
        terminal.first_message = Some(FirstMessage { sent: false, reason: Some(reason.into()) });
    }

    pub async fn agent(&self, id: &str, created: u64) -> Result<Terminal, Failure> {
        if !local_address(id) {
            return Err(Failure::Missing);
        }
        let mut terminal: Terminal = self
            .rpc("terminal.get", json!({"terminal":id}), 5, false)
            .await?;
        terminal.hydrate_template();
        if terminal.address == id && terminal.created_ms == created && terminal.managed() {
            Ok(terminal)
        } else {
            Err(Failure::Missing)
        }
    }

    /// A sign-in terminal this server started, by its address and start time.
    pub(crate) async fn sign_in_terminal(&self, id: &str, created: u64) -> Result<Terminal, Failure> {
        if !local_address(id) {
            return Err(Failure::Missing);
        }
        let terminal: Terminal = self.rpc("terminal.get", json!({"terminal":id}), 5, false).await?;
        if terminal.address == id && terminal.created_ms == created && terminal.signs_in().is_some() {
            Ok(terminal)
        } else {
            Err(Failure::Missing)
        }
    }

    pub async fn output(&self, agent: &Terminal) -> Result<Output, Failure> {
        let mut output = self.read_screen(agent).await?;
        output.text = crate::person_profile::strip_prompt_context(output.text);
        Ok(output)
    }

    async fn read_screen(&self, agent: &Terminal) -> Result<Output, Failure> {
        // Zero lines avoids asking Core to drive a full-screen program to recover scrollback.
        self.rpc(
            "terminal.read",
            json!({"terminal":agent.address,"lines":0}),
            5,
            false,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn send(&self, agent: &Terminal, task: &str) -> Result<TerminalSend, Failure> {
        self.send_terminal(agent, task, None).await
    }

    pub(crate) async fn send_reviewed(
        &self, role: &crate::bot_agent_settings::ReviewedRole, agent: &Terminal, task: &str,
        state: Option<&str>,
    ) -> Result<Delivery, Failure> {
        crate::person_profile::validate_prompt(task)?;
        agent.require_live()?;
        let key = agent.launch_key().ok_or(Failure::Missing)?;
        let (address, effective_state) = match self.precheck_send(agent, state).await? {
            PreSendCheck::Blocked(window) => {
                return Ok(Delivery {
                    status: agent.status.as_ref().map(|s| s.state.clone()),
                    started: Some(false),
                    blocked_window: Some(window),
                    blocked_before_send: true,
                });
            }
            PreSendCheck::Proceed { address, if_state } => (address, if_state),
        };
        let params = json!({
            "expected_core": role.core, "terminal": address, "created_ms": agent.created_ms,
            "launch_key": key, "expected_command_sha256": role.command_sha256, "text": task,
            "if": effective_state.as_deref(),
        });
        #[derive(Deserialize)]
        struct Accepted {
            accepted: bool,
            #[serde(default)]
            turn: Option<u64>,
            #[serde(flatten)]
            delivery: Delivery,
        }
        let reply: Accepted = self.rpc(REVIEWED_SEND, params, 135, true).await?;
        if !reply.accepted {
            return Err(Failure::Input(crate::bot_agent_settings::ROLE_UNAVAILABLE));
        }
        if state == Some("working")
            && reply.delivery.started != Some(false)
            && crate::antigravity_agent::working(agent)
        {
            self.flush_antigravity_queued_steer(agent, reply.turn).await;
        }
        Ok(reply.delivery)
    }

    /// Type into a live terminal only while it is actively working (mid-turn steer).
    pub(crate) async fn send_if_working(
        &self,
        agent: &Terminal,
        task: &str,
    ) -> Result<TerminalSend, Failure> {
        crate::person_profile::validate_prompt(task)?;
        agent.require_live()?;
        if let PreSendCheck::Blocked(window) = self.precheck_send(agent, Some("working")).await? {
            return Err(window.refusal());
        }
        let params = json!({"terminal":agent.address,"text":task,"if":"working"});
        let sent: TerminalSend = self.rpc("terminal.send", params, 15, true).await?;
        if sent.delivery.started != Some(false) && crate::antigravity_agent::working(agent) {
            self.flush_antigravity_queued_steer(agent, sent.turn).await;
        }
        Ok(sent)
    }

    /// Antigravity queues mid-turn text+Enter behind the active turn until `alt+m` flushes it.
    /// Best-effort: never fail an already-succeeded `send_if_working` if screen/keys probing fails.
    async fn flush_antigravity_queued_steer(&self, agent: &Terminal, sent_turn: Option<u64>) {
        if !matches!(
            timeout(Duration::from_millis(400), self.identify()).await,
            Ok(Ok(hello)) if hello.supports("terminal.keys")
        ) {
            return;
        }
        let expected_turn = sent_turn.unwrap_or_else(|| agent.turn());
        // Retry once after a short delay in case Antigravity's TUI is still rendering the
        // queued-steer banner on the first probe.
        let mut queued_current = None;
        for delay_ms in [150_u64, 250] {
            sleep(Duration::from_millis(delay_ms)).await;
            let Some(current) = self.live_same_launch(agent).await else {
                return;
            };
            if !crate::antigravity_agent::working(&current) || current.turn() != expected_turn {
                return;
            }
            let Ok(Ok(screen)) = timeout(Duration::from_millis(800), self.read_screen(&current)).await
            else {
                return;
            };
            if crate::antigravity_agent::has_queued_steer(&screen.text) {
                queued_current = Some(current);
                break;
            }
        }
        let Some(current) = queued_current else {
            return;
        };
        // Recheck after reading the screen so a turn that finished meanwhile never gets alt+m.
        let Some(latest) = self.live_same_launch(&current).await else {
            return;
        };
        if !crate::antigravity_agent::working(&latest) || latest.turn() != expected_turn {
            return;
        }
        let _ = timeout(
            Duration::from_secs(2),
            self.rpc::<serde::de::IgnoredAny>(
                "terminal.keys",
                json!({"terminal":latest.address,"keys":["alt+m"]}),
                5,
                true,
            ),
        )
        .await;
    }

    async fn send_terminal_rpc(
        &self,
        address: &str,
        task: &str,
        if_state: Option<&str>,
    ) -> Result<TerminalSend, Failure> {
        let mut params = json!({"terminal": address, "text": task});
        if let Some(state) = if_state {
            params["if"] = json!(state);
        }
        self.rpc("terminal.send", params, 135, true).await
    }

    /// The one gate before text goes into a terminal. Text and Enter are written together by Core, so
    /// they go out only when the session's own message box is on the screen. A menu, dialog, panel,
    /// permission prompt, a screen nobody recognises and a screen that cannot be read all hold the
    /// message. Applies to working sessions too: Core's status word can lag behind a dialog.
    async fn precheck_send(
        &self,
        agent: &Terminal,
        if_state: Option<&str>,
    ) -> Result<PreSendCheck, Failure> {
        let proceed = |address: &str, state: Option<&str>| PreSendCheck::Proceed {
            address: address.to_owned(),
            if_state: state.map(str::to_owned),
        };
        // The OpenCode API takes messages without a terminal.
        if agent.uses_opencode_api() {
            return Ok(proceed(&agent.address, if_state));
        }
        match self.look_patiently(agent).await {
            Ok(None) => Ok(proceed(&agent.address, if_state)),
            Ok(Some(BlockedWindow::ClaudeAutoModeSetup)) if agent.at_rest() => {
                match self.dismiss_auto_mode_setup(agent).await {
                    Ok(Some(current)) => {
                        Ok(proceed(&current.address, if_state.or_else(|| current.retry_state())))
                    }
                    Ok(None) => Err(Failure::Rejected(
                        "status_mismatch".into(),
                        "The terminal state changed while closing a modal window.".into(),
                    )),
                    Err(still) => Ok(PreSendCheck::Blocked(still)),
                }
            }
            Ok(Some(window)) => Ok(PreSendCheck::Blocked(window)),
            // Core or the session is gone: that is an error, not a screen to wait for.
            Err(gone @ (Failure::Unreachable | Failure::Missing)) => Err(gone),
            Err(_) => Ok(PreSendCheck::Blocked(BlockedWindow::Unreadable)),
        }
    }

    /// Reads the screen once. `Ok(None)`: the message box is there. `Err`: the screen could not be read.
    async fn look(&self, agent: &Terminal, limit: Duration) -> Result<Option<BlockedWindow>, Failure> {
        match timeout(limit, self.read_screen(agent)).await {
            Ok(Ok(screen)) if screen.is_complete() => Ok(blocking_window(&screen.text)),
            Ok(Err(failure)) => Err(failure),
            _ => Err(Failure::Uncertain),
        }
    }

    /// Looks again, with more time, while the screen cannot be read. A screen that was read is the answer,
    /// whatever it shows.
    async fn look_patiently(&self, agent: &Terminal) -> Result<Option<BlockedWindow>, Failure> {
        for (pause, limit) in LOOKS {
            if !pause.is_zero() {
                sleep(pause).await;
            }
            match self.look(agent, limit).await {
                Ok(seen) => return Ok(seen),
                Err(gone @ (Failure::Unreachable | Failure::Missing)) => return Err(gone),
                Err(_) => {}
            }
        }
        Err(Failure::Uncertain)
    }

    /// Whether a dialog is positively seen. For Escape and stop keys, which would answer it.
    pub(crate) async fn dialog_open(&self, agent: &Terminal) -> bool {
        matches!(timeout(Duration::from_millis(400), self.read_screen(agent)).await,
            Ok(Ok(screen)) if dialog_visible(&screen.text))
    }

    /// The screen of a session that shows something other than its message box. `Ok(None)`: the box is there.
    pub(crate) async fn dialog_screen(&self, agent: &Terminal) -> Result<Option<String>, Failure> {
        if agent.uses_opencode_api() {
            return Ok(None);
        }
        match timeout(Duration::from_millis(400), self.read_screen(agent)).await {
            Ok(Ok(screen)) if screen.is_complete() => Ok((!message_box_visible(&screen.text))
                .then(|| crate::person_profile::strip_prompt_context(screen.text))),
            Ok(Err(failure)) => Err(failure),
            _ => Err(Failure::Uncertain),
        }
    }

    /// Presses the key of one recognised option. Only `bots::dialogs::choose` calls this, directly after it
    /// read the screen again.
    pub(crate) async fn press_choice(&self, agent: &Terminal, key: &str) -> Result<(), Failure> {
        self.rpc::<serde::de::IgnoredAny>("terminal.keys", json!({"terminal":agent.address,"keys":[key]}), 5, true)
            .await
            .map(|_| ())
    }

    /// What a session waiting at a dialog shows, for a note: one line, secrets masked, cut.
    pub(crate) async fn dialog_text(&self, agent: &Terminal) -> Option<String> {
        let screen = timeout(Duration::from_millis(400), self.output(agent)).await.ok()?.ok()?;
        dialog_excerpt(&screen.text)
    }

    /// Submits text this server typed. Looks again directly before the key and presses nothing when
    /// the box no longer holds that text.
    async fn enter_own_text(&self, current: &Terminal, typed: &str, probe: &str, until: Instant) -> bool {
        let Ok(Ok(screen)) = timeout(Duration::from_millis(400), self.read_screen(current)).await else {
            return false;
        };
        if !screen.is_complete() || !box_holds(&screen.text, typed, probe) {
            return false;
        }
        let enter = self.rpc::<serde::de::IgnoredAny>(
            "terminal.keys",
            json!({"terminal":current.address,"keys":["enter"]}),
            5,
            true,
        );
        matches!(timeout_at(until, enter).await, Ok(Ok(_)))
    }

    /// Escape for the one window this server closes itself (auto mode setup, as its settings or as the offer at
    /// the end of a turn), after reading it again. Never another key: Yes and the lasting option are the person's.
    async fn escape_auto_mode_setup(&self, current: &Terminal, until: Instant) -> bool {
        if !matches!(self.look(current, FIRST_LOOK).await, Ok(Some(BlockedWindow::ClaudeAutoModeSetup))) {
            return false;
        }
        let esc = self.rpc::<serde::de::IgnoredAny>(
            "terminal.keys",
            json!({"terminal":current.address,"keys":["esc"]}),
            5,
            true,
        );
        matches!(timeout_at(until, esc).await, Ok(Ok(_)))
    }

    pub(crate) async fn send_terminal(
        &self,
        agent: &Terminal,
        task: &str,
        if_state: Option<&str>,
    ) -> Result<TerminalSend, Failure> {
        crate::person_profile::validate_prompt(task)?;
        agent.require_live()?;
        match self.precheck_send(agent, if_state).await? {
            PreSendCheck::Blocked(window) => Ok(TerminalSend {
                delivery: Delivery {
                    status: agent.status.as_ref().map(|s| s.state.clone()),
                    started: Some(false),
                    blocked_window: Some(window),
                    blocked_before_send: true,
                },
                turn: Some(agent.turn()),
            }),
            PreSendCheck::Proceed { address, if_state } => {
                self.send_terminal_rpc(&address, task, if_state.as_deref())
                    .await
            }
        }
    }

    /// A send that didn't observe a start gets one recovery write, after checking the live screen.
    pub(crate) async fn recover_send(
        &self,
        agent: &Terminal,
        prompt: &str,
        probe: &str,
        sent: TerminalSend,
        observed: impl Fn() -> bool,
        allow_write: impl Fn(bool) -> bool,
    ) -> Result<Delivery, Failure> {
        let TerminalSend { mut delivery, turn } = sent;
        if delivery.blocked_window.is_some() || agent.uses_opencode_api() {
            return Ok(delivery);
        }
        let was_working = agent
            .status
            .as_ref()
            .is_some_and(|s| matches!(s.state.as_str(), "working" | "running"));
        if was_working {
            return self
                .recover_working_send(agent, prompt, probe, delivery, turn, observed, allow_write)
                .await;
        }
        if delivery.started != Some(false) {
            return Ok(delivery);
        }
        if observed() {
            delivery.started = Some(true);
            return Ok(delivery);
        }
        let until = Instant::now() + Duration::from_secs(3);
        let turn = turn.unwrap_or(agent.turn());
        sleep(Duration::from_millis(350)).await;
        let Some(current) = self.still_waiting(agent, turn, &mut delivery).await else {
            return Ok(delivery);
        };
        let Ok(Ok(screen)) = timeout(Duration::from_millis(400), self.read_screen(&current)).await
        else {
            return Ok(delivery);
        };
        if screen.complete == Some(false) {
            return Ok(delivery);
        }
        let has_input = match after_typing(&screen.text, prompt, probe) {
            Some(ComposerInput::SentPrompt) => true,
            Some(ComposerInput::Empty) => false,
            Some(ComposerInput::OtherInput) => return Ok(delivery),
            None => {
                let Some(window) = is_session_blocked_window(&current, &screen.text) else {
                    return Ok(delivery);
                };
                if window != BlockedWindow::ClaudeAutoModeSetup {
                    delivery.blocked_window = Some(window);
                    return Ok(delivery);
                }
                if !matches!(
                    timeout(Duration::from_millis(400), self.identify()).await,
                    Ok(Ok(hello)) if hello.supports("terminal.keys")
                ) {
                    delivery.blocked_window = Some(window);
                    return Ok(delivery);
                }
                let Some(current) = self.still_waiting(agent, turn, &mut delivery).await else {
                    return Ok(delivery);
                };
                if observed() {
                    delivery.started = Some(true);
                    return Ok(delivery);
                }
                if !allow_write(false) {
                    delivery.blocked_window = Some(window);
                    return Ok(delivery);
                }
                if !self.escape_auto_mode_setup(&current, until).await {
                    delivery.blocked_window = Some(window);
                    return Ok(delivery);
                }
                sleep(Duration::from_millis(250)).await;
                let Some(current) = self.still_waiting(agent, turn, &mut delivery).await else {
                    return Ok(delivery);
                };
                if observed() {
                    delivery.started = Some(true);
                    return Ok(delivery);
                }
                let Ok(Ok(after)) =
                    timeout(Duration::from_millis(400), self.read_screen(&current)).await
                else {
                    delivery.blocked_window = Some(window);
                    return Ok(delivery);
                };
                if !after.is_complete() || !message_box_visible(&after.text) {
                    delivery.blocked_window =
                        detect_blocked_window(&after.text).or(Some(window));
                    return Ok(delivery);
                }
                // The window is closed. Words in the box are Claude's grey suggestion or somebody's draft, which
                // a screen without colours does not tell apart: no second paste, as in every other recovery.
                if composer_input(&after.text, probe) != Some(ComposerInput::Empty) {
                    return Ok(delivery);
                }
                let Some(state) = current.retry_state() else {
                    delivery.blocked_window = Some(window);
                    return Ok(delivery);
                };
                if !allow_write(false) {
                    return Ok(delivery);
                }
                return match self.send_terminal_rpc(&current.address, prompt, Some(state)).await {
                    Ok(retry) if retry.delivery.started == Some(true) => Ok(retry.delivery),
                    Err(Failure::Rejected(kind, _))
                        if matches!(kind.as_str(), "blocked" | "status_mismatch") =>
                    {
                        self.still_waiting(agent, turn, &mut delivery).await;
                        Ok(delivery)
                    }
                    _ => Ok(delivery),
                };
            }
        };
        let initial_state = current.retry_state().map(str::to_owned);
        if !has_input && initial_state.is_none() {
            return Ok(delivery);
        }
        if has_input
            && !matches!(
                timeout(Duration::from_millis(400), self.identify()).await,
                Ok(Ok(hello)) if hello.supports("terminal.keys")
            )
        {
            return Ok(delivery);
        }
        // Recheck after the screen read so a turn that began meanwhile never triggers a write.
        let Some(current) = self.still_waiting(agent, turn, &mut delivery).await else {
            return Ok(delivery);
        };
        if observed() {
            delivery.started = Some(true);
            return Ok(delivery);
        }
        if !allow_write(has_input) {
            return Ok(delivery);
        }
        if has_input {
            if self.enter_own_text(&current, prompt, probe, until).await {
                let _ = timeout_at(until, async {
                    sleep(Duration::from_millis(1200)).await;
                    self.still_waiting(agent, turn, &mut delivery).await;
                })
                .await;
            }
            return Ok(delivery);
        }

        let Some(state) = current.retry_state() else {
            return Ok(delivery);
        };
        if initial_state.as_deref() != Some(state) {
            return Ok(delivery);
        }
        // An announcement that came up around the first paste can swallow the second one as well.
        if crate::antigravity_agent::has_startup_notice(&screen.text)
            && self.dismiss_antigravity_notice(&current).await
        {
            sleep(Duration::from_millis(250)).await;
        }
        // Core guards the retry at the write boundary. The send keeps its own RPC deadline.
        match self.send_terminal_rpc(&current.address, prompt, Some(state)).await {
            Ok(retry) if retry.delivery.started == Some(true) => Ok(retry.delivery),
            // A status change can refuse the retry after the first send went through.
            Err(Failure::Rejected(kind, _)) if matches!(kind.as_str(), "blocked" | "status_mismatch") => {
                self.still_waiting(agent, turn, &mut delivery).await;
                Ok(delivery)
            }
            // The first paste was accepted. A failed retry or a receipt without a start
            // cannot establish that the original task was never delivered.
            _ => Ok(delivery),
        }
    }

    /// Verifies and recovers a send made while Core already reported the terminal `"working"`
    /// (for example a mid-turn steer, or an outbox delivery unblocked on an idle composer with a
    /// hanging background command). Never passes `if: "idle"` when Core still reports `"working"`.
    async fn recover_working_send(
        &self,
        agent: &Terminal,
        prompt: &str,
        probe: &str,
        mut delivery: Delivery,
        turn: Option<u64>,
        observed: impl Fn() -> bool,
        allow_write: impl Fn(bool) -> bool,
    ) -> Result<Delivery, Failure> {
        if observed() {
            delivery.started = Some(true);
            return Ok(delivery);
        }
        let turn = turn.unwrap_or(agent.turn());
        // When Core already saw status == "working", it can return started=true even if pasted text
        // stayed unsubmitted in `>` or was swallowed on an idle-with-bg-task screen. Do a quick
        // screen read first so genuinely active turns incur no settle sleep.
        if delivery.started != Some(false) {
            let Ok(Ok(screen)) =
                timeout(Duration::from_millis(400), self.read_screen(agent)).await
            else {
                return Ok(delivery);
            };
            if !screen.is_complete() {
                return Ok(delivery);
            }
            let stuck_input = after_typing(&screen.text, prompt, probe) == Some(ComposerInput::SentPrompt);
            let bg_idle = crate::antigravity_agent::idle_with_background_tasks(&screen.text);
            if !stuck_input && !bg_idle {
                return Ok(delivery);
            }
        }
        let until = Instant::now() + Duration::from_secs(3);
        sleep(Duration::from_millis(350)).await;
        if observed() {
            delivery.started = Some(true);
            return Ok(delivery);
        }
        let Some(current) = self.live_same_launch(agent).await else {
            return Ok(delivery);
        };
        if current.turn() > turn {
            delivery.started = Some(true);
            return Ok(delivery);
        }
        let Ok(Ok(screen)) = timeout(Duration::from_millis(400), self.read_screen(&current)).await
        else {
            return Ok(delivery);
        };
        if !screen.is_complete() {
            return Ok(delivery);
        }
        let has_input = match after_typing(&screen.text, prompt, probe) {
            Some(ComposerInput::SentPrompt) => true,
            Some(ComposerInput::Empty) => false,
            Some(ComposerInput::OtherInput) => {
                delivery.started = Some(false);
                return Ok(delivery);
            }
            None => return Ok(delivery),
        };
        if has_input {
            if !matches!(
                timeout(Duration::from_millis(400), self.identify()).await,
                Ok(Ok(hello)) if hello.supports("terminal.keys")
            ) {
                delivery.started = Some(false);
                return Ok(delivery);
            }
            let Some(current) = self.live_same_launch(agent).await else {
                return Ok(delivery);
            };
            if current.turn() > turn || observed() {
                delivery.started = Some(true);
                return Ok(delivery);
            }
            if !allow_write(true) {
                delivery.started = Some(false);
                return Ok(delivery);
            }
            if self.enter_own_text(&current, prompt, probe, until).await {
                let _ = timeout_at(until, async {
                    sleep(Duration::from_millis(1200)).await;
                    if observed() {
                        delivery.started = Some(true);
                        return;
                    }
                    if let Some(after) = self.live_same_launch(agent).await {
                        if after.turn() > turn {
                            delivery.started = Some(true);
                            return;
                        }
                        if let Ok(Ok(after_screen)) =
                            timeout(Duration::from_millis(400), self.read_screen(&after)).await
                            && after_screen.is_complete()
                        {
                            let still_stuck = after_typing(&after_screen.text, prompt, probe)
                                == Some(ComposerInput::SentPrompt);
                            let still_bg_idle =
                                crate::antigravity_agent::idle_with_background_tasks(
                                    &after_screen.text,
                                );
                            delivery.started = Some(!still_stuck && !still_bg_idle);
                        }
                    }
                })
                .await;
            } else {
                delivery.started = Some(false);
            }
            return Ok(delivery);
        }

        // Bare composer prompt (`has_input == false`).
        let still_bg_idle = crate::antigravity_agent::idle_with_background_tasks(&screen.text);
        let initial_state = current.status.as_ref().map(|s| s.state.as_str()).unwrap_or("");
        let is_idle_now = initial_state == "idle";
        if !still_bg_idle && !is_idle_now {
            if matches!(initial_state, "working" | "running") {
                delivery.started = Some(true);
            }
            return Ok(delivery);
        }
        let Some(current) = self.live_same_launch(agent).await else {
            return Ok(delivery);
        };
        if current.turn() > turn || observed() {
            delivery.started = Some(true);
            return Ok(delivery);
        }
        let cur_state = current.status.as_ref().map(|s| s.state.as_str());
        if matches!(cur_state, Some("blocked" | "error")) {
            delivery.started = Some(false);
            return Ok(delivery);
        }
        if !still_bg_idle && cur_state != Some("idle") {
            return Ok(delivery);
        }
        if !allow_write(false) {
            delivery.started = Some(false);
            return Ok(delivery);
        }
        // Only guard with `if: "idle"` when Core actually reports "idle"; when Core still reports
        // "working"/"running" due to a hanging background task, omit `if` so Core accepts the retry.
        let if_guard = current.retry_state();
        match self.send_terminal_rpc(&current.address, prompt, if_guard).await {
            Ok(mut retry) => {
                if retry.delivery.started == Some(false) && observed() {
                    retry.delivery.started = Some(true);
                }
                Ok(retry.delivery)
            }
            Err(Failure::Rejected(kind, _))
                if matches!(kind.as_str(), "blocked" | "status_mismatch") =>
            {
                if observed()
                    || self
                        .live_same_launch(agent)
                        .await
                        .is_some_and(|after| after.turn() > turn)
                {
                    delivery.started = Some(true);
                }
                Ok(delivery)
            }
            _ => {
                delivery.started = Some(false);
                Ok(delivery)
            }
        }
    }

    async fn live_same_launch(&self, agent: &Terminal) -> Option<Terminal> {
        let current = timeout(
            Duration::from_millis(400),
            self.agent(&agent.address, agent.created_ms),
        )
        .await
        .ok()?
        .ok()?;
        current.require_live().ok()?;
        (current.launch_key() == agent.launch_key()).then_some(current)
    }

    async fn still_waiting(
        &self,
        agent: &Terminal,
        turn: u64,
        delivery: &mut Delivery,
    ) -> Option<Terminal> {
        let current = timeout(
            Duration::from_millis(400),
            self.agent(&agent.address, agent.created_ms),
        )
        .await
        .ok()?
        .ok()?;
        current.require_live().ok()?;
        if current.launch_key() != agent.launch_key() {
            return None;
        }
        let status = current.status.as_ref().map(|status| status.state.as_str());
        // Match Core's start check. A terminal can get stuck without ever entering a turn.
        if current.turn() > turn || status == Some("working") {
            delivery.started = Some(true);
            return None;
        }
        matches!(status, Some("idle" | "done")).then_some(current)
    }

    /// Fixture protocol: Core compares identity, launch and idle turn at the write boundary.
    #[cfg(any(test, feature = "fleet-test-fixture"))]
    pub(crate) async fn send_completion(
        &self, core: &str, agent: &Terminal, task: String,
    ) -> Result<Delivery, Failure> {
        crate::person_profile::validate_prompt(&task)?;
        self.rpc(
            COMPLETION_SEND,
            json!({"core":core,"terminal":agent.address,"created_ms":agent.created_ms,
                   "launch":agent.launch_key(),"turn":agent.turn(),"text":task}),
            135,
            true,
        ).await
    }

    #[cfg(not(any(test, feature = "fleet-test-fixture")))]
    pub(crate) async fn send_completion(
        &self, _core: &str, _agent: &Terminal, _task: String,
    ) -> Result<Delivery, Failure> {
        Err(Failure::Input("Fixture completion delivery is disabled."))
    }

    pub async fn stage_file(
        &self,
        agent: &Terminal,
        name: &str,
        bytes: &[u8],
    ) -> Result<StagedFile, Failure> {
        agent.require_live()?;
        self.rpc(
            "terminal.put",
            json!({"terminal":agent.address,"name":name,"data":STANDARD.encode(bytes)}),
            15,
            true,
        )
        .await
    }

    /// Whether something other than the message box is on the session's screen. `Ok(None)` only when the
    /// box is positively seen, `Err(())` when the screen could not be read or was incomplete: that says
    /// nothing about a window. One look with a long limit, for callers that look again later.
    pub(crate) async fn probe_blocked_window(
        &self,
        agent: &Terminal,
    ) -> Result<Option<BlockedWindow>, ()> {
        if agent.uses_opencode_api() {
            return Ok(None);
        }
        self.look(agent, LONG_LOOK).await.map_err(|_| ())
    }

    /// Sends Escape once to dismiss Claude Code's auto mode setup (its settings window, or the offer at the
    /// end of a turn) before typing, then re-reads the screen and returns `Ok(Some(current))` only if the
    /// message box is back on the same live idle/done launch at the same turn. Returns `Ok(None)` if the
    /// session exited, changed launch, or moved on while dismissing, and `Err(window)` if still blocked.
    ///
    /// The box does not have to be empty: Claude Code writes a grey suggestion into it, and the screen has no
    /// colours to tell that from a draft. What counts is what counts before every message (`precheck_send`).
    pub(crate) async fn dismiss_auto_mode_setup(
        &self,
        agent: &Terminal,
    ) -> Result<Option<Terminal>, BlockedWindow> {
        if !matches!(
            timeout(Duration::from_millis(400), self.identify()).await,
            Ok(Ok(hello)) if hello.supports("terminal.keys")
        ) {
            return Err(BlockedWindow::ClaudeAutoModeSetup);
        }
        let Some(current) = self.live_same_launch(agent).await else {
            return Ok(None);
        };
        if !current
            .status
            .as_ref()
            .is_some_and(|s| matches!(s.state.as_str(), "idle" | "done"))
            || current.turn() != agent.turn()
        {
            return Ok(None);
        }
        if !self.escape_auto_mode_setup(&current, Instant::now() + Duration::from_secs(2)).await {
            return Err(BlockedWindow::ClaudeAutoModeSetup);
        }
        sleep(Duration::from_millis(250)).await;
        let Some(current) = self.live_same_launch(agent).await else {
            return Ok(None);
        };
        if !current
            .status
            .as_ref()
            .is_some_and(|s| matches!(s.state.as_str(), "idle" | "done"))
            || current.turn() != agent.turn()
        {
            return Ok(None);
        }
        let Ok(Ok(after)) = timeout(Duration::from_millis(400), self.read_screen(&current)).await
        else {
            return Err(BlockedWindow::ClaudeAutoModeSetup);
        };
        if after.is_complete() && message_box_visible(&after.text) {
            Ok(Some(current))
        } else {
            Err(detect_blocked_window(&after.text).unwrap_or(BlockedWindow::ClaudeAutoModeSetup))
        }
    }

    /// Whether an idle Antigravity session still shows the screen it opened with, so no turn has run in it.
    async fn antigravity_untouched(&self, agent: &Terminal) -> bool {
        agent.antigravity_idle()
            && matches!(timeout(FIRST_LOOK, self.read_screen(agent)).await,
                Ok(Ok(screen)) if screen.is_complete()
                    && crate::antigravity_agent::untouched_welcome(&screen.text))
    }

    /// Presses Escape once to close an announcement that Antigravity CLI shows above its empty message box
    /// at startup. Returns whether it was pressed. Escape also cancels a turn, so this acts only before the
    /// first turn (none counted, or the welcome screen is untouched), on an idle session whose screen shows no
    /// sign of one, and checks the session again directly before the key.
    async fn dismiss_antigravity_notice(&self, agent: &Terminal) -> bool {
        if !agent.antigravity_idle() {
            return false;
        }
        let Ok(Ok(screen)) = timeout(FIRST_LOOK, self.read_screen(agent)).await else {
            return false;
        };
        if !screen.is_complete()
            || !crate::antigravity_agent::has_startup_notice(&screen.text)
            || (agent.turn() != 0 && !crate::antigravity_agent::untouched_welcome(&screen.text))
        {
            return false;
        }
        if !matches!(
            timeout(FIRST_LOOK, self.identify()).await,
            Ok(Ok(hello)) if hello.supports("terminal.keys")
        ) {
            return false;
        }
        let Some(current) = self.live_same_launch(agent).await else {
            return false;
        };
        if !current.antigravity_idle() || current.turn() != agent.turn() {
            return false;
        }
        self.rpc::<serde::de::IgnoredAny>(
            "terminal.keys",
            json!({"terminal":current.address,"keys":["esc"]}),
            5,
            true,
        )
        .await
        .is_ok()
    }

    /// Deliver only Escape. The generic interrupt may select a different stop key.
    pub(crate) async fn escape_antigravity(&self, agent: &Terminal) -> Result<(), Failure> {
        if !crate::antigravity_agent::working(agent) {
            return Err(Failure::Input("Expected a working Antigravity terminal."));
        }
        if self.dialog_open(agent).await {
            return Err(Failure::Rejected("blocked".into(), WINDOW_OPEN.into()));
        }
        self.rpc::<serde::de::IgnoredAny>(
            "terminal.keys",
            json!({"terminal":agent.address,"keys":["esc"]}),
            5,
            true,
        )
        .await?;
        Ok(())
    }

    /// Deliver key `0` (Skip) to dismiss Antigravity CLI's inline feedback survey banner.
    pub(crate) async fn dismiss_antigravity_survey(&self, agent: &Terminal) -> Result<(), Failure> {
        if !crate::antigravity_agent::working(agent) {
            return Err(Failure::Input("Expected a working Antigravity terminal."));
        }
        let screen = self.read_screen(agent).await?;
        if !screen.is_complete() || !crate::antigravity_agent::has_feedback_survey_banner(&screen.text) {
            return Err(Failure::Rejected("status_mismatch".into(), "The survey is gone.".into()));
        }
        self.rpc::<serde::de::IgnoredAny>(
            "terminal.keys",
            json!({"terminal":agent.address,"keys":["0"]}),
            5,
            true,
        )
        .await?;
        Ok(())
    }

    /// agy can return the interrupted turn's queued steer to its idle composer.
    pub(crate) async fn clear_interrupted_antigravity_steer(&self, agent: &Terminal, steer: &str) {
        let _ = self
            .rpc::<serde::de::IgnoredAny>(
                "terminal.wait",
                json!({"terminal":agent.address,"timeout":2}),
                3,
                false,
            )
            .await;
        let Some(current) = self.live_same_launch(agent).await else {
            return;
        };
        if !current.is_ready_after_antigravity_interrupt(agent) {
            return;
        }
        let Ok(screen) = self.read_screen(&current).await else {
            return;
        };
        if !screen.is_complete()
            || !crate::antigravity_agent::composer_contains_only(&screen.text, steer)
        {
            return;
        }
        // The task gate covers both key writes. Recheck after reading the screen.
        let Some(latest) = self.live_same_launch(&current).await else {
            return;
        };
        if latest.is_ready_after_antigravity_interrupt(agent) {
            let _ = self
                .rpc::<serde::de::IgnoredAny>(
                    "terminal.keys",
                    json!({"terminal":latest.address,"keys":["ctrl+u"]}),
                    5,
                    true,
                )
                .await;
        }
    }

    pub async fn interrupt(&self, agent: &Terminal) -> Result<String, Failure> {
        #[derive(Deserialize)]
        struct Outcome {
            outcome: String,
        }
        agent.require_live()?;
        Ok(self
            .rpc::<Outcome>(
                "terminal.interrupt",
                json!({"terminal":agent.address,"timeout":5}),
                30,
                true,
            )
            .await?
            .outcome)
    }

    pub async fn end(&self, agent: &Terminal) -> Result<Terminal, Failure> {
        agent.require_live()?;
        let mut terminal: Terminal = self
            .rpc("terminal.kill", json!({"terminal":agent.address}), 30, true)
            .await?;
        terminal.hydrate_template();
        Ok(terminal)
    }
}

fn prompt_probe(line: &str) -> String {
    let normalized = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let probe: String = normalized.chars().take(48).collect();
    probe.trim_end().to_owned()
}

pub(crate) fn is_horizontal_rule(line: &str) -> bool {
    let mut count = 0usize;
    for ch in line.chars().filter(|c| !c.is_whitespace()) {
        if !matches!(
            ch,
            '─' | '━' | '═' | '┄' | '┅' | '┈' | '┉' | '╌' | '╍'
                | '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘'
                | '-' | '—' | '–' | '_' | '⎯'
        ) {
            return false;
        }
        count += 1;
    }
    count >= 3
}

/// Matches Antigravity CLI's running background-task status row, e.g.
/// `● [18:29:09] cargo test ... running` or `● [09:14:02] npm run dev (running)`.
pub(crate) fn is_background_task_banner(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix(['●', '•', '⏺', '▸', '⏵', '◦']) else {
        return false;
    };
    let rest = rest.trim_start();
    let bytes = rest.as_bytes();
    if bytes.len() < 10
        || bytes[0] != b'['
        || !bytes[1].is_ascii_digit()
        || !bytes[2].is_ascii_digit()
        || bytes[3] != b':'
        || !bytes[4].is_ascii_digit()
        || !bytes[5].is_ascii_digit()
        || bytes[6] != b':'
        || !bytes[7].is_ascii_digit()
        || !bytes[8].is_ascii_digit()
        || bytes[9] != b']'
    {
        return false;
    }
    let after_ts = rest[10..].trim();
    if after_ts.is_empty() {
        return false;
    }
    let lower = after_ts.to_ascii_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| matches!(word, "running" | "background"))
}

const CODEX_EMPTY_PROMPT: &str = "› Ask Codex to do anything";

fn codex_composer_ready(screen: &str, cwd: Option<&str>) -> bool {
    // A bare startup composer cannot confirm the expected working directory.
    (cwd.is_none() && screen.trim() == CODEX_EMPTY_PROMPT)
        || codex_compact_composer(screen, cwd)
        || codex_welcome(screen, cwd)
}

fn codex_footer_path(model: &str, wrap: &[&str], cwd: Option<&str>) -> Option<String> {
    if wrap.iter().any(|line| line.contains(['›', '?', '⚠'])) {
        return None;
    }
    let (model_name, path_prefix) = model.split_once(" · ")?;
    if !model_name.starts_with("GPT-") || model_name.contains('›') {
        return None;
    }
    if cwd.is_none() && !wrap.is_empty() {
        let [continuation] = wrap else {
            return None;
        };
        if !(path_prefix.starts_with('/') || path_prefix.starts_with("~/"))
            || continuation.is_empty()
            || continuation.chars().any(char::is_whitespace)
        {
            return None;
        }
    }
    let path = format!("{path_prefix}{}", wrap.concat());
    if !path.starts_with('/') || path.contains('›')
        || cwd.is_some_and(|cwd| Path::new(cwd) != Path::new(&path))
    {
        return None;
    }
    Some(path)
}

// Codex 0.177.3 can omit the entire onboarding block. Accept this layout
// for initial delivery only. A retry still requires the untouched welcome.
fn codex_compact_composer(screen: &str, cwd: Option<&str>) -> bool {
    let lines: Vec<_> = screen.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let [CODEX_EMPTY_PROMPT, model, wrap @ .., footer] = lines.as_slice() else {
        return false;
    };
    let Some(suffix) = footer.strip_prefix("← for agents · ? for shortcuts") else {
        return false;
    };
    codex_footer_path(model, wrap, cwd).is_some()
        && matches!(suffix.trim(), "" | "⚠ 1 warning · f2 to view")
}

fn is_codex_permissions_status(line: &str) -> bool {
    let Some(mode) = line.strip_prefix("permissions:") else {
        return false;
    };
    matches!(
        mode.trim().to_ascii_lowercase().as_str(),
        "yolo mode"
            | "full access"
            | "workspace-write"
            | "read-only"
            | "default"
            | "auto"
            | "on-request"
            | "never"
            | "untrusted"
            | "danger-full-access"
    )
}

fn codex_welcome(screen: &str, cwd: Option<&str>) -> bool {
    let lines: Vec<_> = screen.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let [title, directory, after_dir @ ..] = lines.as_slice() else {
        return false;
    };
    if !title.starts_with(">_ OpenAI Codex (v") || !title.ends_with(')') {
        return false;
    }
    let after_perm = if after_dir.first().is_some_and(|line| is_codex_permissions_status(line)) {
        &after_dir[1..]
    } else {
        after_dir
    };
    let ["To get started, describe a task or try one of these commands:", rest @ ..] = after_perm
    else {
        return false;
    };
    // Only onboarding commands may precede /review. Never skip a dialog.
    let commands = rest.iter().take_while(|line| matches!(line.split_once(" - "),
        Some(("/init" | "/status" | "/permissions" | "/approvals" | "/model", _))
    )).count();
    let ["/review - review any changes and find issues", CODEX_EMPTY_PROMPT,
        model, wrap @ .., shortcuts] = &rest[commands..] else {
        return false;
    };
    if !shortcuts.contains("? for shortcuts") || shortcuts.contains('›') {
        return false;
    }
    let Some(path) = codex_footer_path(model, wrap, cwd) else {
        return false;
    };
    let directory = directory.strip_prefix('~').unwrap_or(directory);
    if let Some((prefix, suffix)) = directory.split_once("/…/") {
        !suffix.is_empty() && path.strip_suffix(suffix).is_some_and(|head| {
            head.ends_with('/') && head.contains(&format!("{prefix}/"))
        })
    } else {
        directory.is_empty() || (directory.starts_with('/') && path.ends_with(directory))
    }
}

fn has_footer_mode_prefix(lower: &str) -> bool {
    for sep in [" · ", " • ", " | "] {
        let mut rest = lower;
        while let Some((before, after)) = rest.split_once(sep) {
            let before = before.trim_end();
            if ["auto", "ask", "plan", "yolo", "review", "fast"].iter().any(|mode| {
                before == *mode
                    || before
                        .strip_suffix(mode)
                        .is_some_and(|head| head.ends_with(|c: char| !c.is_ascii_alphanumeric()))
            }) {
                return true;
            }
            rest = after;
        }
    }
    false
}

pub(crate) fn is_menu_footer(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with(['>', '❯', '›', '|', '`', '-', '*', '•'])
        || trimmed.ends_with('|')
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("task(s)")
        || lower.contains("/tasks")
        || lower.contains("background task")
        || lower.contains("? for shortcuts")
        || lower.contains("press up to edit queued messages")
        || lower.contains("shift+tab to cycle")
    {
        return false;
    }
    let has_cancel = lower.contains("esc to cancel")
        || lower.contains("esc to go back")
        || lower.contains("esc to close")
        || lower.contains("esc to exit")
        || lower.contains("esc to dismiss");
    let has_navigate = lower.contains("to navigate") || lower.contains("↑/↓");
    let has_toggle = lower.contains("to toggle") || lower.contains("space to");
    let has_confirm = lower.contains("enter to confirm")
        || lower.contains("enter to select")
        || lower.contains("enter to continue")
        || lower.contains("enter to submit")
        || lower.contains("enter to accept");
    (has_cancel && (has_navigate || has_toggle || has_confirm))
        || (has_navigate && (has_toggle || has_confirm))
}

fn is_menu_selection_line(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix(['❯', '›', '▸', '▶', '→', '>']) else {
        return false;
    };
    rest.starts_with(char::is_whitespace) && !rest.trim().is_empty()
}

pub(crate) fn is_composer_footer(line: &str) -> bool {
    if line.starts_with(['>', '❯', '$']) || is_menu_footer(line) {
        return false;
    }
    if is_horizontal_rule(line) || is_background_task_banner(line) {
        return true;
    }
    let lower = line.to_ascii_lowercase();
    if lower.contains("? for shortcuts")
        || lower.contains("shift+tab")
        || lower.contains("ctrl+")
        || lower.contains("esc to cancel")
        || lower.contains("esc to interrupt")
        || lower.contains("esc again to rewind")
        || lower.contains("esc again to clear")
        || lower.contains("press up to edit queued messages")
        || lower.contains("/tasks")
        || lower.contains("/artifact")
    {
        return true;
    }
    // Reject ordinary Markdown bullets and table rows so assistant prose mentioning
    // model names or task counts is never misclassified as a CLI status footer.
    if line.starts_with(['•', '|', '-', '*']) || line.ends_with('|') {
        return false;
    }
    let has_dot_sep = line.contains(" · ") || line.contains(" • ");
    let has_sep = has_dot_sep || line.contains(" | ");
    if !has_sep {
        return false;
    }
    if has_footer_mode_prefix(&lower)
        || lower.contains("task(s)")
        || lower.contains("background task")
    {
        return true;
    }
    has_dot_sep
        && !line.ends_with(['.', '!', '?'])
        && lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| matches!(word, "gemini" | "claude" | "codex" | "opus" | "sonnet" | "haiku" | "gpt"))
}

pub(crate) fn is_composer_placeholder(rest: &str) -> bool {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("shift+tab to cycle")
        || lower.starts_with("auto mode:")
        || lower.starts_with("ask mode:")
        || lower.starts_with("plan mode:")
        || lower.starts_with("review mode:")
        || lower.starts_with("yolo mode:")
        || lower.starts_with("safe mode:")
        || lower.starts_with("fast mode:")
    {
        return true;
    }
    let normalized = lower
        .split_once(" (")
        .map_or(lower.as_str(), |(head, _)| head)
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '…' | '?'));
    matches!(
        normalized,
        "type a message"
            | "type your message"
            | "ask anything"
            | "ask antigravity"
            | "message antigravity"
            | "send a message"
            | "enter a message"
            | "enter a prompt"
            | "what would you like to do"
    )
}

fn composer_slice_matches_prompt(lines: &[&str], prompt: &str) -> bool {
    if lines.is_empty() {
        return false;
    }
    let mut prompt_lines = prompt.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = prompt_lines.next() else {
        return false;
    };
    let last = prompt_lines.next_back().unwrap_or(first);
    let words: Vec<_> = lines
        .iter()
        .flat_map(|line| line.split_whitespace())
        .collect();
    let spaced = words.join(" ");
    let compact = words.concat();
    // A full-width terminal line can wrap in the middle of a word.
    [first, last].into_iter().map(prompt_probe).any(|probe| {
        spaced.contains(&probe) || compact.contains(&probe.replace(' ', ""))
    }) || spaced.to_ascii_lowercase().contains("[pasted")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComposerInput {
    /// Bare prompt or placeholder text; no user input in the composer.
    Empty,
    /// Composer contains the message we just sent (or a collapsed `[Pasted` marker right after our paste).
    SentPrompt,
    /// Composer contains non-placeholder text that does not match the message we just sent (foreign draft or suggestion).
    OtherInput,
}

/// Inspects the composer area at the bottom of the screen.
/// `None` means the screen does not show a recognizable composer field.
pub(crate) fn composer_input(screen: &str, prompt: &str) -> Option<ComposerInput> {
    let mut tail: Vec<_> = screen.trim_end().lines().rev().take(30).collect();
    tail.reverse();

    let mut bottom = tail.len();
    while bottom > 0 {
        let line = tail[bottom - 1].trim();
        if line.is_empty() || is_composer_footer(line) {
            bottom -= 1;
        } else {
            break;
        }
    }
    let slice = &tail[..bottom];

    // Locate the bottom-most composer prompt line, stopping at a horizontal rule so chat
    // scrollback or queued-steer banners above the composer box never register as unsubmitted input.
    let mut box_start = 0usize;
    let mut prompt_index = None;
    for (idx, raw) in slice.iter().enumerate().rev() {
        let line = raw.trim();
        if is_horizontal_rule(line) {
            box_start = idx + 1;
            break;
        }
        if line.strip_prefix(['>', '❯', '$']).is_some() {
            prompt_index = Some(idx);
            break;
        }
    }

    if let Some(idx) = prompt_index {
        let line = slice[idx].trim();
        if let Some(rest) = line.strip_prefix(['>', '❯', '$']) {
            if composer_slice_matches_prompt(&slice[idx..], prompt) {
                return Some(ComposerInput::SentPrompt);
            }
            if is_composer_placeholder(rest) {
                if idx + 1 == slice.len() {
                    return Some(ComposerInput::Empty);
                }
                return None;
            }
            if idx + 1 == slice.len() && rest.starts_with(char::is_whitespace) {
                return Some(ComposerInput::OtherInput);
            }
            return None;
        }
    }

    if composer_slice_matches_prompt(&slice[box_start..], prompt) {
        return Some(ComposerInput::SentPrompt);
    }
    None
}

enum PreSendCheck {
    Proceed {
        address: String,
        if_state: Option<String>,
    },
    Blocked(BlockedWindow),
}

pub(crate) const WINDOW_OPEN: &str =
    "A window or prompt is open in this session instead of its message box, so nothing was typed.";
/// Nothing was typed either, but nobody has seen a window.
pub(crate) const BOX_NOT_SEEN: &str =
    "The message box of this session could not be seen just now, so nothing was typed. Try again in a moment.";

const CLAUDE_AUTO_MODE_SETUP_TITLE: &str = "Teach auto mode about your environment?";
/// Everything Claude Code offers under that title at the end of a turn.
const CLAUDE_AUTO_MODE_OFFER: [&str; 3] = ["1. Yes", "2. Not now", "3. Don't show again"];
/// How much of a window's question is quoted.
const QUESTION_CHARS: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClaudeQuotaPrompt {
    /// Optional human-readable reset time extracted from option 2 (e.g. "Jan 3 at 10pm").
    pub(crate) resets_at_hint: Option<String>,
    /// Cleaned panel text for reset parsing / logging.
    pub(crate) text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BlockedWindow {
    /// Claude Code's auto mode setup: the `/auto-mode-setup` settings window (exact title and footer), or the
    /// offer at the end of a turn (exact title, options and footer).
    ClaudeAutoModeSetup,
    /// Claude Code's flat-rate quota-limit TUI prompt ("Stop and wait for limit to reset" /
    /// "Switch to usage credits"). Never an interactive prompt; triggers quota exhaustion latching.
    ClaudeQuotaLimit,
    /// Any other interactive menu or modal window blocking the composer. `question`: what it asks in its own
    /// words, where that was recognised. Text from a screen, for a person to read.
    Other { signature: String, question: Option<String> },
    /// No message box, and nothing this server knows either.
    Unrecognised,
    /// The screen could not be read, so nothing is known about it.
    Unreadable,
}

impl BlockedWindow {
    pub(crate) fn signature(&self) -> &str {
        match self {
            Self::ClaudeAutoModeSetup => "claude_auto_mode_setup",
            Self::ClaudeQuotaLimit => "claude_quota_limit",
            Self::Other { signature, .. } => signature,
            Self::Unrecognised => "unrecognised_screen",
            Self::Unreadable => "unreadable_screen",
        }
    }

    /// What the window asks, in its own words: one line, secrets masked, cut.
    pub(crate) fn question(&self) -> Option<&str> {
        match self {
            Self::ClaudeAutoModeSetup => Some(CLAUDE_AUTO_MODE_SETUP_TITLE),
            Self::ClaudeQuotaLimit => Some("What do you want to do?"),
            Self::Other { question, .. } => question.as_deref(),
            Self::Unrecognised | Self::Unreadable => None,
        }
    }

    /// Whether a window is positively seen. The others say only that no message box was seen, which is a reason
    /// to type nothing and to look again, never to tell anybody that a window is open.
    pub(crate) fn is_window(&self) -> bool {
        matches!(self, Self::ClaudeAutoModeSetup | Self::ClaudeQuotaLimit | Self::Other { .. })
    }

    /// The refusal of a caller that keeps no message.
    pub(crate) fn refusal(&self) -> Failure {
        Failure::Rejected("blocked".into(), if self.is_window() { WINDOW_OPEN } else { BOX_NOT_SEEN }.into())
    }

    /// What a refusal of the kind `blocked` says. Which window it was is not in it, so the signature is empty.
    pub(crate) fn of_refusal(why: &str) -> Self {
        if why == BOX_NOT_SEEN { Self::Unreadable } else { Self::Other { signature: String::new(), question: None } }
    }
}

/// Strips ANSI CSI/OSC escape sequences so TUI prompt detection is resilient to colored captures.
fn strip_ansi_escapes(input: &str) -> String {
    if !input.contains('\u{1b}') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' || (next == '\u{1b}' && chars.peek() == Some(&'\\')) {
                            if next == '\u{1b}' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn match_claude_quota_prompt_lines(lines: &[&str]) -> Option<ClaudeQuotaPrompt> {
    let mut has_stop_and_wait = false;
    let mut has_wait_continue = false;
    let mut has_usage_credits = false;
    let mut resets_at_hint: Option<String> = None;

    for raw in lines {
        let trimmed = unframe(raw);
        if !is_option(trimmed) {
            continue;
        }
        let label = bare_option(trimmed);
        let digits = label.chars().take_while(char::is_ascii_digit).count();
        let body = label[digits..]
            .strip_prefix(['.', ')'])
            .map(str::trim)
            .unwrap_or("");
        let normalized = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let lower = normalized.to_ascii_lowercase();
        if lower.contains("stop and wait for limit to reset")
            || lower.contains("wait for limit to reset")
            || lower.contains("wait for your limit to reset")
        {
            has_stop_and_wait = true;
        }
        if lower.contains("wait here") && (lower.contains("continue automatically") || lower.contains("limit")) {
            has_wait_continue = true;
            if resets_at_hint.is_none()
                && let Some(idx) = lower.find("automatically at ")
            {
                let hint = normalized[idx + "automatically at ".len()..]
                    .trim()
                    .trim_end_matches(['.', '·', ';'])
                    .trim();
                if !hint.is_empty() {
                    resets_at_hint = Some(hint.to_owned());
                }
            }
        }
        if lower.contains("switch to usage credits")
            || lower.contains("switch to extra usage")
            || lower.contains("continue with extra usage")
        {
            has_usage_credits = true;
        }
    }

    let matched = u8::from(has_stop_and_wait) + u8::from(has_wait_continue) + u8::from(has_usage_credits);
    if matched < 2 {
        return None;
    }
    let text = lines
        .iter()
        .map(|l| unframe(l))
        .filter(|l| !l.is_empty() && !is_box_border(l))
        .collect::<Vec<_>>()
        .join("\n");
    Some(ClaudeQuotaPrompt { resets_at_hint, text })
}

/// Detects Claude Code's flat-rate quota-limit TUI menu (e.g., "Stop and wait for limit to reset" /
/// "Wait here, then continue automatically at ..." / "Switch to usage credits") as a quota-exhaustion
/// signal rather than an interactive prompt. Returns `None` if a live composer box is visible.
pub(crate) fn detect_claude_quota_prompt(screen: &str) -> Option<ClaudeQuotaPrompt> {
    let cleaned = strip_ansi_escapes(screen);
    if composer_input(&cleaned, "").is_some() {
        return None;
    }
    let lines = unframed_lines(&cleaned, 40);
    match_claude_quota_prompt_lines(&lines)
}

/// Detects Claude Code's quota-limit menu from a single-line `" / "`-joined `dialog_excerpt`.
pub(crate) fn detect_claude_quota_prompt_excerpt(excerpt: &str) -> Option<ClaudeQuotaPrompt> {
    let cleaned = strip_ansi_escapes(excerpt);
    let parts: Vec<&str> = cleaned.split(" / ").collect();
    match_claude_quota_prompt_lines(&parts)
}

/// Recognizes a full-screen or bottom modal menu blocking the session with no message field.
/// Ordinary prose, quoted menus above a real message field, and Antigravity's
/// `esc to cancel · 1 task(s)` footer return `None`.
pub(crate) fn detect_blocked_window(screen: &str) -> Option<BlockedWindow> {
    if composer_input(screen, "").is_some() {
        return None;
    }
    if detect_claude_quota_prompt(screen).is_some() {
        return Some(BlockedWindow::ClaudeQuotaLimit);
    }
    let mut tail: Vec<&str> = screen.trim_end().lines().rev().take(30).collect();
    tail.reverse();

    let mut end = tail.len();
    while end > 0 && tail[end - 1].trim().is_empty() {
        end -= 1;
    }
    if end > 0 && is_horizontal_rule(tail[end - 1].trim()) {
        end -= 1;
        while end > 0 && tail[end - 1].trim().is_empty() {
            end -= 1;
        }
    }
    if end == 0 {
        return None;
    }

    let footer_idx = end - 1;
    let footer_line = tail[footer_idx].trim();
    if !is_menu_footer(footer_line) {
        return None;
    }

    let mut panel_start = 0usize;
    for idx in (0..footer_idx).rev() {
        if is_horizontal_rule(tail[idx].trim()) {
            panel_start = idx + 1;
            break;
        }
    }
    let panel = &tail[panel_start..footer_idx];
    if !panel.iter().any(|line| is_menu_selection_line(line)) {
        return None;
    }

    let footer_lower = footer_line.to_ascii_lowercase();
    let is_auto_mode_title = panel
        .iter()
        .any(|line| line.trim() == CLAUDE_AUTO_MODE_SETUP_TITLE);
    let is_auto_mode_footer = footer_lower.contains("to navigate")
        && footer_lower.contains("to toggle")
        && footer_lower.contains("esc to cancel");
    if (is_auto_mode_title && is_auto_mode_footer) || is_auto_mode_offer(panel, &footer_lower) {
        return Some(BlockedWindow::ClaudeAutoModeSetup);
    }

    let title = panel
        .iter()
        .map(|line| line.trim())
        .find(|line| !line.is_empty() && !is_menu_selection_line(line))
        .unwrap_or(footer_line);
    let signature = format!("{}|{}", prompt_probe(title), prompt_probe(footer_line));
    Some(BlockedWindow::Other { signature, question: window_question(&screen_tail(screen)) })
}

/// Claude Code's offer at the end of a turn: the exact title above exactly its three options, and a footer that
/// says that Escape cancels. A permission, trust or sign-in prompt has other options, also when it quotes the title.
fn is_auto_mode_offer(panel: &[&str], footer_lower: &str) -> bool {
    let Some(title) = panel.iter().position(|line| line.trim() == CLAUDE_AUTO_MODE_SETUP_TITLE) else {
        return false;
    };
    let options: Vec<String> = panel
        .iter()
        .filter(|line| is_option(line))
        .map(|line| bare_option(line).trim_end().replace('’', "'"))
        .collect();
    footer_lower.contains("enter to confirm")
        && footer_lower.contains("esc to cancel")
        && options == CLAUDE_AUTO_MODE_OFFER
        && !panel[..title].iter().any(|line| is_option(line))
}

/// What the window on these lines (from `screen_tail`) asks: the question right above its options, otherwise its
/// first line. Without a border above it only a question counts, because the lines there can be the chat's.
fn window_question(lines: &[&str]) -> Option<String> {
    let selected = lines.iter().rposition(|line| is_menu_selection_line(line))?;
    let border = lines[..selected].iter().rposition(|line| is_box_border(line));
    let panel = &lines[border.map_or(0, |at| at + 1)..selected];
    let options = panel.iter().position(|line| is_option(line)).unwrap_or(panel.len());
    let above: Vec<&str> =
        panel[..options].iter().copied().filter(|line| line.chars().any(char::is_alphanumeric)).collect();
    let asked = above.iter().rev().find(|line| line.ends_with('?')).or(border.and(above.first()))?;
    let words: String = asked.chars().filter(|c| !c.is_control()).collect();
    let masked = crate::secret_mask::mask(&words);
    let mut cut: String = masked.chars().take(QUESTION_CHARS).collect();
    if cut.len() < masked.len() {
        cut.push('…');
    }
    Some(cut)
}

const BOX_GLYPHS: [char; 4] = ['>', '❯', '›', '$'];

fn unframe(line: &str) -> &str {
    let line = line.trim();
    line.strip_prefix('│').and_then(|rest| rest.strip_suffix('│')).map_or(line, str::trim)
}

pub(crate) fn unframed_lines(screen: &str, limit: usize) -> Vec<&str> {
    let mut lines: Vec<&str> = screen.trim_end().lines().rev().take(limit).map(unframe).collect();
    lines.reverse();
    lines
}

fn screen_tail(screen: &str) -> Vec<&str> {
    // Gemini and some dialogs draw a frame, with `│` at both ends of every line.
    unframed_lines(screen, 40)
}

/// A border of the message box. Claude Code can write the session's name into the upper one.
pub(crate) fn is_box_border(line: &str) -> bool {
    is_horizontal_rule(line)
        || (line.starts_with("───") && line.ends_with('─'))
        || (line.starts_with(['▀', '▄']) && line.chars().all(|c| matches!(c, '▀' | '▄')))
}

/// A line of a menu without the mark that moves with the selection.
fn bare_option(line: &str) -> &str {
    line.trim_start_matches(['❯', '›', '▸', '▶', '→', '>', '│', ' '])
}

/// `1. Yes` or `2) No`, with or without a selection mark in front.
fn is_option(line: &str) -> bool {
    let line = bare_option(line);
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    (1..=2).contains(&digits)
        && line[digits..].strip_prefix(['.', ')']).is_some_and(|rest| rest.starts_with(' '))
}

/// Two numbered lines are a menu. One alone can be somebody's text.
fn has_options(lines: &[&str]) -> bool {
    lines.iter().filter(|line| is_option(line)).count() >= 2
}

/// The lowest line that starts like a message box.
fn box_line(lines: &[&str]) -> Option<usize> {
    lines.iter().rposition(|line| {
        line.strip_prefix(BOX_GLYPHS).is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    })
}

fn near(lines: &[&str], idx: usize) -> std::ops::Range<usize> {
    idx.saturating_sub(4)..(idx + 5).min(lines.len())
}

/// Whether the session shows its own message box, the only place a message may be typed.
/// Anything not positively recognised is no message box.
pub(crate) fn message_box_visible(screen: &str) -> bool {
    let lines = screen_tail(screen);
    let Some(idx) = box_line(&lines) else {
        return false;
    };
    if lines[idx..].iter().any(|line| is_menu_footer(line)) {
        return false;
    }
    // Between two borders, directly below the upper one. A menu has its question there.
    if idx > 0
        && is_box_border(lines[idx - 1])
        && let Some(end) = lines[idx..].iter().position(|line| is_box_border(line))
    {
        return !has_options(&lines[idx..idx + end]) && !has_options(&lines[idx + end..]);
    }
    if has_options(&lines[near(&lines, idx)]) && is_option(lines[idx]) {
        return false;
    }
    if lines[idx].starts_with('›') {
        let below: Vec<&str> = lines[idx + 1..].iter().copied().filter(|line| !line.is_empty()).collect();
        return codex_composer_ready(screen, None)
            || (!has_options(&below)
                && below.iter().any(|line| {
                    line.contains(" · ") || line.contains("? for shortcuts") || line.contains("context left")
                }));
    }
    match composer_input(screen, "") {
        Some(ComposerInput::Empty) => true,
        // Antigravity draws suggestions and drafts into a box without borders.
        Some(ComposerInput::OtherInput) => lines[idx].starts_with('>'),
        _ => false,
    }
}

/// What is on the screen instead of the message box. `None` only when the box is positively seen.
pub(crate) fn blocking_window(screen: &str) -> Option<BlockedWindow> {
    (!message_box_visible(screen)).then(|| {
        detect_blocked_window(screen).or_else(|| menu_window(screen)).unwrap_or(BlockedWindow::Unrecognised)
    })
}

/// A menu that `detect_blocked_window` does not describe: numbered options without a footer, for example.
/// A message box that holds somebody's numbered draft takes no message, but it is no window.
fn menu_window(screen: &str) -> Option<BlockedWindow> {
    let lines = screen_tail(screen);
    if !dialog_visible(screen) || boxed(&lines).is_some() {
        return None;
    }
    // The options name it, without the mark that moves with the selection.
    let options: Vec<String> = lines
        .iter()
        .filter(|line| is_option(line))
        .map(|line| prompt_probe(bare_option(line)))
        .collect();
    let last = &options[options.len().saturating_sub(4)..];
    Some(BlockedWindow::Other { signature: format!("menu|{}", last.join("|")), question: window_question(&lines) })
}

fn dialog_visible(screen: &str) -> bool {
    let lines = screen_tail(screen);
    !message_box_visible(screen)
        && (detect_blocked_window(screen).is_some()
            || lines.iter().rev().take(12).any(|line| is_menu_footer(line))
            || lines.iter().enumerate().any(|(idx, line)| {
                is_menu_selection_line(line) && is_option(line) && has_options(&lines[near(&lines, idx)])
            }))
}

/// What the message box holds after `typed` went into it. `composer_input` has to know every line below the
/// box, and after a long paste Claude Code shows a hint there, so a bordered box is looked at on its own first.
fn after_typing(screen: &str, typed: &str, probe: &str) -> Option<ComposerInput> {
    if holds_only(screen, typed, probe) {
        return Some(ComposerInput::SentPrompt);
    }
    composer_input(screen, probe)
}

/// Whether the message box holds the text this server typed, so that Enter submits that and nothing else.
fn box_holds(screen: &str, typed: &str, probe: &str) -> bool {
    let lines = screen_tail(screen);
    let Some(idx) = box_line(&lines) else {
        return false;
    };
    // A box between two borders is read exactly.
    if boxed(&lines).is_some() {
        return holds_only(screen, typed, probe);
    }
    let end = lines[idx..].iter().position(|line| is_box_border(line)).map_or(lines.len(), |end| idx + end);
    // Text beside the marker of a collapsed paste is somebody else's.
    let marker_alone = lines[idx..end].iter().all(|line| {
        let line = line.trim_start_matches(BOX_GLYPHS).trim().to_ascii_lowercase();
        !line.contains("[pasted") || (line.starts_with("[pasted") && line.find(']') == Some(line.len() - 1))
    });
    !lines[idx..].iter().any(|line| is_menu_footer(line))
        && !(is_option(lines[idx]) && has_options(&lines[near(&lines, idx)]))
        && marker_alone
        && composer_slice_matches_prompt(&lines[idx..end], probe)
}

/// The lines of the lowest message box that is drawn between two borders.
fn boxed(lines: &[&str]) -> Option<std::ops::Range<usize>> {
    let idx = box_line(lines)?;
    let top = lines[..idx].iter().rposition(|line| is_box_border(line))? + 1;
    let end = idx + lines[idx..].iter().position(|line| is_box_border(line))?;
    lines[top].starts_with(BOX_GLYPHS).then_some(top..end)
}

/// Whether the box between its borders holds `typed` and nothing else: the marker of one collapsed paste
/// of that many lines, the whole text, the message alone (`probe`, without what this server added to it), or
/// the part of a long text that fits into the box.
fn holds_only(screen: &str, typed: &str, probe: &str) -> bool {
    let lines = screen_tail(screen);
    let Some(span) = boxed(&lines) else {
        return false;
    };
    if lines[span.end..].iter().any(|line| is_menu_footer(line)) {
        return false;
    }
    let held = lines[span].join(" ");
    let held = held.strip_prefix(BOX_GLYPHS).unwrap_or(&held).trim();
    if let Some(marker) = held.strip_prefix("[Pasted text #").and_then(|rest| rest.strip_suffix(']')) {
        let (number, more) = marker.split_once(" +").unwrap_or((marker, "0 lines"));
        let count = more.strip_suffix(" lines").or_else(|| more.strip_suffix(" line"));
        return !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
            && count
                .and_then(|count| count.parse::<usize>().ok())
                .is_some_and(|count| count.abs_diff(typed.matches('\n').count()) <= 1);
    }
    // A line of the terminal can end in the middle of a word.
    let compact = |text: &str| text.split_whitespace().collect::<String>();
    let (held, typed) = (compact(held), compact(typed));
    !held.is_empty()
        && (held == typed || held == compact(probe) || (held.chars().count() >= 40 && typed.contains(&held)))
}

const EXCERPT_LINES: usize = 14;
const EXCERPT_CHARS: usize = 700;

/// The question, its options and the command of a dialog as one line: masked first, then cut.
pub(crate) fn dialog_excerpt(screen: &str) -> Option<String> {
    let lines = screen_tail(screen);
    let mut start = lines.len().saturating_sub(EXCERPT_LINES);
    for (idx, _) in lines.iter().enumerate().skip(start).filter(|(_, line)| is_box_border(line)) {
        if lines[idx + 1..].iter().filter(|line| !line.is_empty() && !is_box_border(line)).count() >= 2 {
            start = idx + 1;
        }
    }
    let shown: Vec<String> = lines[start..]
        .iter()
        .filter(|line| !is_box_border(line))
        .map(|line| line.trim_matches(|c: char| c == '│' || c.is_whitespace()))
        .filter(|line| !line.is_empty())
        .map(|line| line.chars().filter(|c| !c.is_control()).collect())
        .collect();
    let masked = crate::secret_mask::mask(&shown.join("\n")).lines().collect::<Vec<_>>().join(" / ");
    let mut cut: String = masked.chars().take(EXCERPT_CHARS).collect();
    if cut.len() < masked.len() {
        cut.push('…');
    }
    (!cut.is_empty()).then_some(cut)
}

pub(crate) fn is_session_blocked_window(agent: &Terminal, screen: &str) -> Option<BlockedWindow> {
    let idle_or_done = agent
        .status
        .as_ref()
        .is_some_and(|s| matches!(s.state.as_str(), "idle" | "done"));
    idle_or_done.then(|| detect_blocked_window(screen)).flatten()
}

impl Template {
    /// All fields, for `core_rest`. Serialising a template leaves its command out, as clients must not see it.
    pub(crate) fn saved(&self) -> Value {
        json!({"name": self.name, "description": self.description, "error": self.error, "command": self.command})
    }
}

impl Terminal {
    /// All fields, for `core_rest`. Serialising a terminal leaves out what clients must not see.
    pub(crate) fn saved(&self) -> Value {
        let mut saved = json!(self);
        saved["status"] = self.status.as_ref().map_or(Value::Null, |status| json!({
            "state": status.state, "kind": status.kind, "app": status.app,
            "msg": status.exposed_error_msg().unwrap_or_default(),
        }));
        saved["status_ms"] = json!(self.status_ms);
        saved["pid"] = json!(self.pid);
        saved["reported"] = json!(self.reported);
        saved["turn"] = json!(self.turn);
        saved["labels"] = json!(self.labels);
        saved["keep"] = json!(self.keep);
        saved
    }

    fn codex_idle(&self) -> bool {
        self.status.as_ref().is_some_and(|s| {
            s.state == "idle" && matches!(s.app.as_str(), "" | "codex")
        })
    }

    fn antigravity_idle(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.app == "antigravity" && s.state == "idle")
    }

    pub(crate) fn at_rest(&self) -> bool {
        self.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "idle" | "done"))
    }

    fn retry_state(&self) -> Option<&str> {
        let state = self.status.as_ref()?.state.as_str();
        (state == "idle").then_some(state)
    }

    pub(crate) fn uses_opencode_api(&self) -> bool {
        self.launch_key().is_some()
            && self
                .labels
                .get(LABEL)
                .is_some_and(|label| label == LABEL_VALUE)
            && self
                .labels
                .get(TEMPLATE_LABEL)
                .is_some_and(|name| valid_name(name))
    }

    fn hydrate_template(&mut self) {
        if self.template.is_none()
            && self.launch_key().is_some()
            && self.labels.get(LABEL).is_some_and(|label| label == LABEL_VALUE)
        {
            if let Some(name) = self.labels.get(REVIEW_TEMPLATE) {
                if valid_name(name) {
                    self.template = Some(name.clone());
                }
            } else if let Some(name) = self.labels.get(LEGACY_REVIEW_TEMPLATE)
                && matches!(name.as_str(), "codex" | "swarmhub-codex")
            {
                self.template = Some(name.clone());
            }
        }
        if self.template.is_none() && self.uses_opencode_api() {
            self.template = self.labels.get(TEMPLATE_LABEL).cloned();
        }
    }

    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.address)
    }

    pub(crate) fn reviewed_command(&self) -> Option<&str> {
        self.labels.get(REVIEWED_LABEL).map(String::as_str)
    }

    pub fn vault_kid(&self) -> Option<&str> {
        self.labels.get(VAULT_KID_LABEL).map(String::as_str)
    }

    pub fn launch_key(&self) -> Option<&str> {
        self.labels.get(LAUNCH_LABEL).map(String::as_str)
    }

    /// The program has reported its status at least once, so text typed now reaches its composer.
    pub(crate) fn reported(&self) -> bool {
        self.reported || self.status.is_some()
    }

    fn is_ready_after_antigravity_interrupt(&self, before: &Self) -> bool {
        self.turn() == before.turn().saturating_add(1)
            && self.status.as_ref().is_some_and(|s| {
                s.app == "antigravity" && matches!(s.state.as_str(), "idle" | "done")
            })
    }

    pub(crate) fn turn(&self) -> u64 {
        self.turn
    }

    /// The AI program this terminal signs in, when it is one of the server's sign-in terminals.
    pub(crate) fn signs_in(&self) -> Option<&str> {
        (local_address(&self.address) && self.labels.get(LABEL).is_some_and(|label| label == SIGN_IN_VALUE))
            .then(|| self.labels.get(SIGN_IN_LABEL).map(String::as_str))
            .flatten()
    }

    fn managed(&self) -> bool {
        local_address(&self.address)
            && !self.keep
            && self.template.is_some()
            && self
                .labels
                .get(LABEL)
                .is_some_and(|label| label == LABEL_VALUE)
    }

    pub fn require_live(&self) -> Result<(), Failure> {
        if self.state == "live" && self.reason.is_none() {
            Ok(())
        } else {
            Err(Failure::Input(NOT_RUNNING))
        }
    }

    pub(crate) fn is_holder(&self) -> bool {
        self.labels
            .get("swarmhub.backend")
            .is_some_and(|backend| backend == "holder")
    }

    pub(crate) fn from_holder(
        address: String,
        created_ms: u64,
        pid: u32,
        live: bool,
        exit_code: Option<i32>,
        reason: Option<String>,
        cols: Option<u16>,
        rows: Option<u16>,
        name: Option<String>,
        template: Option<String>,
        launch_key: String,
        mut extra_labels: BTreeMap<String, String>,
    ) -> Self {
        extra_labels.insert(LABEL.into(), LABEL_VALUE.into());
        extra_labels.insert(LAUNCH_LABEL.into(), launch_key);
        extra_labels.insert("swarmhub.backend".into(), "holder".into());
        Self {
            cols,
            rows,
            address,
            name,
            state: if live { "live".into() } else { "exited".into() },
            status: None,
            status_ms: None,
            pid: Some(pid),
            template,
            created_ms,
            exit_code,
            reason,
            first_message: None,
            turn_transport: None,
            interactive: None,
            reported: false,
            turn: 0,
            labels: extra_labels,
            keep: false,
        }
    }
}

/// The `PATH` agents are started with, when `service run` found the person's own (`service`); otherwise Core's.
fn agent_path() -> Option<String> {
    std::env::var(crate::service::AGENT_PATH_ENV)
        .ok()
        .filter(|path| !path.is_empty())
}

pub const AGENT_CWD_ERROR: &str =
    "SWARMHUB_AGENT_CWD must be an absolute path to an existing directory.";

/// The folder new agents start in, from `SWARMHUB_AGENT_CWD`. Unset or empty leaves the choice to Core.
pub fn agent_cwd() -> Result<Option<String>, ()> {
    match std::env::var("SWARMHUB_AGENT_CWD") {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value)
            if std::path::Path::new(&value).is_absolute()
                && std::path::Path::new(&value).is_dir() =>
        {
            Ok(Some(value))
        }
        _ => Err(()),
    }
}

/// A host-local folder keyed by the app's full bot ID. Browser agents use their persistent runtime name.
pub(crate) fn bot_workspace(id: Option<&str>, runtime_name: &str) -> io::Result<Option<PathBuf>> {
    bot_workspace_root()?
        .map(|root| bot_workspace_at(&root, id, runtime_name))
        .transpose()
}

/// The name of the folder for the app's bot `id` (a UUID, any case) under the bot workspace root.
pub(crate) fn bot_folder_name(id: &str) -> Option<String> {
    (id.len() == 36
        && id.bytes().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        }))
    .then(|| id.to_ascii_lowercase())
}

fn bot_workspace_at(
    root: &std::path::Path,
    id: Option<&str>,
    runtime_name: &str,
) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid bot workspace");
    let name = match id {
        Some(id) => bot_folder_name(id).ok_or_else(invalid)?,
        None if valid_name(runtime_name) => format!("agent-{runtime_name}"),
        None => return Err(invalid()),
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)?;
    let folder = root.canonicalize()?.join(name);
    let mark = match std::fs::DirBuilder::new().mode(0o700).create(&folder) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(&folder)?;
            if !meta.is_dir() {
                return Err(error);
            }
            // Creation may have stopped before writing the marker. Only adopt an empty, private directory
            // owned by this account, as it would be immediately after mkdir.
            meta.mode() & 0o7777 == 0o700
                && meta.uid() == unsafe { libc::geteuid() }
                && std::fs::read_dir(&folder)?.next().is_none()
        }
        Err(error) => return Err(error),
    };
    if mark {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(folder.join(".swarmhub-workspace"))
        {
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
    }
    Ok(folder)
}

pub(crate) fn bot_workspace_root() -> io::Result<Option<PathBuf>> {
    let root = agent_cwd()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, AGENT_CWD_ERROR))?
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join("swarmhub-agents"))
        });
    Ok(root.map(|root| root.canonicalize().unwrap_or(root)))
}

/// A terminal address on this Core: `t`, a digit 1-9, then Core's 30 id symbols
/// (digits and consonants without `l`), such as `t7`, `t1b` or `t9z`.
pub(crate) fn local_address(value: &str) -> bool {
    const SYMBOLS: &[u8] = b"0123456789bcdfghjkmnpqrstvwxyz";
    value.len() <= 16
        && value.strip_prefix('t').is_some_and(|id| {
            id.starts_with(|c: char| matches!(c, '1'..='9'))
                && id.bytes().all(|b| SYMBOLS.contains(&b))
        })
}

pub(crate) fn valid_name(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

pub(crate) const MAX_TASK_BYTES: usize = 16_384;

pub fn validate_task(value: &str) -> Result<(), Failure> {
    if value.trim().is_empty()
        || value.len() > MAX_TASK_BYTES
        || value
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        Err(Failure::Input(
            "Enter a task with up to 16 KB of plain text.",
        ))
    } else {
        Ok(())
    }
}

pub fn valid_filename(value: &str) -> bool {
    !value.trim().is_empty()
        && value != "."
        && value != ".."
        && value.len() <= 180
        && !value
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    tokio::task_local! {
        static CONNECTIONS: mpsc::UnboundedSender<UnixStream>;
    }

    pub(super) fn has_connection() -> bool {
        CONNECTIONS.try_with(|_| ()).is_ok()
    }

    pub(super) fn connection() -> Option<Result<UnixStream, Failure>> {
        CONNECTIONS
            .try_with(|connections| {
                let (client, server) = UnixStream::pair().unwrap();
                connections.send(server).map_err(|_| Failure::Unreachable)?;
                Ok(client)
            })
            .ok()
    }

    #[test]
    fn calls_are_counted_by_method_from_a_known_start() {
        let seen = Calls::since(1_000);
        assert_eq!(
            seen.snapshot(),
            json!({"since_ms":1_000,"total":0,"last_ms":null,"by_method":{}})
        );
        seen.record_at("terminal.get", 1_500);
        seen.record_at("terminal.get", 2_000);
        seen.record_at("hello", 2_500);
        assert_eq!(
            seen.snapshot(),
            json!({"since_ms":1_000,"total":3,"last_ms":2_500,"by_method":{"hello":1,"terminal.get":2}})
        );
    }

    /// The counter is shared by all tests of this process, so only a method of this test has an exact count.
    #[tokio::test]
    async fn every_way_to_core_is_counted_also_when_core_does_not_answer() {
        let scratch = tempfile::tempdir().unwrap();
        let core = Core(scratch.path().join("absent.sock"));
        let count = |method: &str| calls().snapshot()["by_method"][method].as_u64().unwrap_or(0);

        let answer = core.rpc::<Value>("test.counted", json!({}), 1, false).await;
        assert!(matches!(answer, Err(Failure::Unreachable)));
        assert_eq!(count("test.counted"), 1);

        let (follows, attaches) = (count("events.subscribe"), count("terminal.attach"));
        core.follow(json!({}), &tokio::sync::Notify::new()).await;
        assert!(count("events.subscribe") > follows);
        assert!(crate::terminal::attach(&core.0, "t1", 42, 80, 24, true).await.is_err());
        assert!(count("terminal.attach") > attaches);
    }

    const PROMPT: &str = "\n  Compare   the two receipts and summarize the differences.\nThanks.\n \n";

    fn terminal(state: &str, turn: u64) -> Value {
        json!({"address":"t7","state":"live","status":{"state":state},"created_ms":42,
            "template":"agy","turn":turn,"labels":{"swarmhub.workspace":"agent"}})
    }

    fn hello(keys: bool) -> Value {
        let mut methods = vec!["templates.list", "terminal.get", "terminal.list", "terminal.run",
            "terminal.read", "terminal.send", "terminal.interrupt", "terminal.kill"];
        if keys {
            methods.push("terminal.keys");
        }
        json!({"generation":1,"version":"fixture","core":{"id":"core"},"methods":methods})
    }

    #[tokio::test]
    async fn antigravity_escape_keeps_cleanup_bound_to_the_same_launch_and_next_turn() {
        let agy = |state, turn| {
            let mut agent = terminal(state, turn);
            agent["status"]["app"] = json!("antigravity");
            agent["labels"][LAUNCH_LABEL] = json!("same-launch");
            agent
        };
        let steer = "[From SwarmHub] Human waiting. Wrap up this turn now.";
        for (next_turn, other_draft, expected_keys) in [
            (8, "", vec!["esc", "ctrl+u"]),
            (8, " my own draft", vec!["esc"]),
            (9, "", vec!["esc"]),
        ] {
            let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
            let idle = agy("idle", next_turn);
            let server = tokio::spawn(async move {
                let mut keys = Vec::new();
                while let Some(stream) = connections.recv().await {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let call: Value = serde_json::from_str(&line).unwrap();
                    let result = match call["method"].as_str().unwrap() {
                        "terminal.keys" => {
                            keys.push(call["params"]["keys"][0].as_str().unwrap().to_owned());
                            Value::Null
                        }
                        "terminal.wait" => Value::Null,
                        "terminal.get" => idle.clone(),
                        "terminal.read" => json!({
                            "text": format!("────────\n> {steer}{other_draft}\n────────"),
                            "complete": true,
                        }),
                        other => panic!("unexpected Core method: {other}"),
                    };
                    let reply = json!({"jsonrpc":"2.0","id":1,"result":result});
                    stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                }
                keys
            });
            let core = Core(PathBuf::new());
            CONNECTIONS.scope(connect, async {
                let agent = serde_json::from_value(agy("working", 7)).unwrap();
                core.escape_antigravity(&agent).await.unwrap();
                core.clear_interrupted_antigravity_steer(&agent, steer).await;
                let other = serde_json::from_value(terminal("working", 7)).unwrap();
                assert!(core.escape_antigravity(&other).await.is_err());
            }).await;
            assert_eq!(server.await.unwrap(), expected_keys);
        }
    }

    /// Claude Code's offer to set up auto mode, as a follow-up met it: Yes is preselected, no footer.
    const SETUP_OFFER: &str = "● Done.\n\n────────────────────────────────────────\n  Teach auto mode about your environment?\n\n  Auto mode works better when it knows your environment. Takes about a minute.\n\n  ❯ 1. Yes\n    2. Not now\n    3. Don't show again\n";

    /// One terminal with a fixed screen. Returns every call that reached it.
    async fn calls_for_screen(state: &'static str, screens: Vec<String>, steer: bool) -> (Result<TerminalSend, Failure>, Vec<Value>) {
        use std::sync::{Arc, Mutex};
        use tokio::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("core.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let server = tokio::spawn(async move {
            let mut reads = 0;
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                seen.lock().unwrap().push(request.clone());
                let result = match request["method"].as_str().unwrap() {
                    "hello" => hello(true),
                    "terminal.get" => terminal(state, 3),
                    "terminal.read" => {
                        let screen = &screens[reads.min(screens.len() - 1)];
                        reads += 1;
                        json!({"text": screen, "complete": true})
                    }
                    "terminal.send" => json!({"status":"working","started":true,"turn":3}),
                    _ => json!({"status":state,"turn":3}),
                };
                let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
        });
        let agent: Terminal = serde_json::from_value(terminal(state, 3)).unwrap();
        let core = Core(socket);
        let sent = if steer { core.send_if_working(&agent, "Continue.").await } else { core.send(&agent, "Continue.").await };
        server.abort();
        let calls = calls.lock().unwrap().clone();
        (sent, calls)
    }

    fn typed(calls: &[Value]) -> usize {
        calls.iter().filter(|c| matches!(c["method"].as_str(), Some("terminal.send" | "terminal.keys"))).count()
    }

    const RULE: &str = "────────────────────────────────────────";

    #[test]
    fn only_a_positively_seen_message_box_lets_a_message_through() {
        let dialogs = [
            SETUP_OFFER.to_owned(),
            // The last option selected, no footer.
            format!("{RULE}\n  Teach auto mode about your environment?\n    1. Yes\n    2. Not now\n  ❯ 3. Don't show again\n"),
            format!("{RULE}\n  Bash command\n\n  rm -rf build\n\n  Do you want to proceed?\n  ❯ 1. Yes\n    2. No\n\n  Esc to cancel · Tab to amend\n"),
            // A numbered question between two borders.
            format!("{RULE}\n Which database?\n ❯ 1. Postgres\n   2. SQLite\n   3. Type something.\n{RULE}\n Enter to select · ↑/↓ to navigate · Esc to cancel\n"),
            // Drawn in a frame.
            "╭──────────────╮\n│ Trust folder?│\n│ ❯ 1. Yes     │\n│   2. No      │\n╰──────────────╯\n".to_owned(),
            // Panels nobody has described, without numbers or footer.
            format!("{RULE}\n  Scanning your projects\n\n  Reading 12 files\n"),
            format!("{RULE}\n  Pick one\n    Staging\n  ❯ Production\n"),
            // An old prompt above a panel is no box.
            format!("❯ build it\n\n● Done.\n{RULE}\n  Panel\n  ▸ Continue\n    Quit\n"),
            "› 1. Yes, continue\n  2. No, quit\n\n  Press enter to continue\n".to_owned(),
            String::new(),
        ];
        for screen in &dialogs {
            assert!(blocking_window(screen).is_some(), "taken for a message box:\n{screen}");
        }
        let boxes = [
            format!("● Done.\n\n{RULE}\n❯ \n{RULE}\n  my status line | 42%\n  ⏵⏵ auto mode on (shift+tab to cycle)\n"),
            format!("● 1. First\n  2. Second\n\n──────────────── helper-one ──\n❯ Try \"fix lint errors\"\n{RULE}\n  ? for shortcuts\n"),
            format!("{RULE}\n❯ first line\n  second line\n{RULE}\n"),
            "✻ Thinking… (12s · esc to interrupt)\n\n────────\n❯ \n────────\n  esc to interrupt\n".to_owned(),
            ">\n".to_owned(),
            "> \n? for shortcuts · 1 task(s)\n".to_owned(),
            "› Ask Codex to do anything\n\n  GPT-6.3 default · /srv/example\n".to_owned(),
            "╭──────────────────────╮\n│ >   Type your message │\n╰──────────────────────╯\n  ~/work   gemini-4-pro\n".to_owned(),
            "▀▀▀▀▀▀▀▀\n >   Type your message or @path/to/file\n▄▄▄▄▄▄▄▄\n  ~/work   gemini-4-pro\n".to_owned(),
            // A working session: numbered output, its plan, a queued message, and the footer below the box.
            format!("● Found:\n  1. one\n  2. two\n\n✻ Working… (2m 3s · ↓ 4.1k tokens · esc to interrupt)\n  ⎿  ◻ 1. Read the code\n     ◻ 2. Write the tests\n\n❯ also check the footer\n\n{RULE}\n❯ Press up to edit queued messages\n{RULE}\n  ⏵⏵ auto mode on (shift+tab to cycle) · esc to interrupt\n"),
            // The plan below the box.
            format!("{RULE}\n❯ \n{RULE}\n  3 tasks (1 done, 2 open)\n  ◼ Read the code\n  ◻ Write the tests\n"),
            // A narrow terminal: a name in the upper border, the footer on three lines.
            "✻ Working…\n  (esc to\n  interrupt)\n─── sub ─\n❯ \n─────────\n  ⏵⏵ auto mode on\n  (shift+tab to\n  cycle)\n".to_owned(),
        ];
        for screen in &boxes {
            assert_eq!(blocking_window(screen), None, "message box not seen:\n{screen}");
        }
    }

    #[test]
    fn only_a_menu_that_is_seen_is_called_a_window() {
        for screen in [
            SETUP_OFFER.to_owned(),
            format!("{RULE}\n Which database?\n ❯ 1. Postgres\n   2. SQLite\n{RULE}\n Enter to select · ↑/↓ to navigate · Esc to cancel\n"),
            "╭──────────────╮\n│ Trust folder?│\n│ ❯ 1. Yes     │\n│   2. No      │\n╰──────────────╯\n".to_owned(),
        ] {
            assert!(blocking_window(&screen).is_some_and(|window| window.is_window()), "{screen}");
        }
        // Its signature stays the same while the selection moves.
        let at = |first: &str, second: &str| {
            let screen = format!("{RULE}\n Which one?\n {first} 1. Postgres\n {second} 2. SQLite\n");
            blocking_window(&screen).unwrap()
        };
        assert_eq!(at("❯", " "), at(" ", "❯"));
        // Nothing may be typed here either, but no window was seen: a numbered draft, a loading panel, no screen.
        for screen in [
            format!("{RULE}\n❯ 1. first point\n  2. second point\n{RULE}\n  ? for shortcuts\n"),
            format!("{RULE}\n  Scanning your projects\n\n  Reading 12 files\n"),
            String::new(),
        ] {
            assert_eq!(blocking_window(&screen), Some(BlockedWindow::Unrecognised), "{screen}");
        }
        for window in [BlockedWindow::Unrecognised, BlockedWindow::Unreadable] {
            assert!(!window.is_window());
            assert!(matches!(window.refusal(), Failure::Rejected(kind, why)
                if kind == "blocked" && why == BOX_NOT_SEEN && BlockedWindow::of_refusal(&why) == BlockedWindow::Unreadable));
        }
        assert!(BlockedWindow::of_refusal(WINDOW_OPEN).is_window());
    }

    #[tokio::test]
    async fn a_screen_that_cannot_be_read_at_first_is_looked_at_again_before_anything_is_typed() {
        let torn = || ("terminal.read", json!({"text": "", "complete": false}));
        let (result, calls) = scripted_send(
            vec![
                torn(),
                torn(),
                ("terminal.read", json!({"text": ">\n", "complete": true})),
                ("terminal.send", json!({"status": "working", "started": true, "turn": 3})),
            ],
            Duration::ZERO,
            |_| true,
        )
        .await;
        let delivery = result.unwrap();
        assert_eq!((delivery.started, delivery.blocked_before_send), (Some(true), false));
        assert_eq!(typed(&calls), 1);

        // The next look shows a dialog: that is the answer, and nothing is typed.
        let menu = format!("{RULE}\n  Do you want to proceed?\n  ❯ 1. Yes\n    2. No\n  Enter to confirm · Esc to cancel\n");
        let (result, calls) = scripted_send(
            vec![torn(), ("terminal.read", json!({"text": menu, "complete": true}))],
            Duration::ZERO,
            |_| true,
        )
        .await;
        assert!(result.unwrap().blocked_window.is_some_and(|window| window.is_window()));
        assert_eq!(typed(&calls), 0);
    }

    #[tokio::test]
    async fn dialogs_hold_and_a_normal_box_costs_one_look() {
        let question = format!("{RULE}\n Which database?\n ❯ 1. Postgres\n   2. SQLite\n");
        for screen in [question.as_str(), "  Some new panel\n\n  Loading\n"] {
            let (sent, calls) = calls_for_screen("idle", vec![screen.into()], false).await;
            assert!(sent.unwrap().delivery.blocked_before_send);
            assert_eq!(typed(&calls), 0);
            let (sent, calls) = calls_for_screen("working", vec![screen.into()], true).await;
            assert!(matches!(sent, Err(Failure::Rejected(kind, _)) if kind == "blocked"));
            assert_eq!(typed(&calls), 0);
        }
        let normal = format!("{RULE}\n❯ \n{RULE}\n");
        for (state, steer) in [("idle", false), ("working", true)] {
            let (sent, calls) = calls_for_screen(state, vec![normal.clone()], steer).await;
            assert!(sent.is_ok());
            let methods: Vec<_> = calls.iter().map(|c| c["method"].as_str().unwrap()).collect();
            assert_eq!(methods, ["terminal.read", "terminal.send"], "one look, one send");
        }
    }

    /// Our text is in the box, then a dialog opens before the Enter this server would press.
    #[tokio::test]
    async fn a_dialog_that_opens_before_enter_gets_no_key() {
        let typed_text = format!("{RULE}\n❯ {PROMPT}\n{RULE}\n");
        let idle = ("terminal.get", terminal("idle", 3));
        let read = |text: &str| ("terminal.read", json!({"text": text, "complete": true}));
        for (next, keys) in [(SETUP_OFFER, 0), (typed_text.as_str(), 1)] {
            let mut script = vec![
                read(">\n"),
                ("terminal.send", json!({"status":"idle","started":false,"turn":3})),
                idle.clone(),
                read(&typed_text),
                ("hello", hello(true)),
                idle.clone(),
                read(next),
            ];
            if keys == 1 {
                script.extend([("terminal.keys", json!({"status":"idle","turn":3})), ("terminal.get", terminal("working", 3))]);
            }
            let (_, calls) = scripted_send(script, Duration::ZERO, |_| true).await;
            assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.keys").count(), keys, "{calls:?}");
        }
    }

    #[test]
    fn a_dialog_excerpt_is_one_masked_and_bounded_line() {
        let secret = format!("ghp_{}", "a1B2".repeat(9));
        let screen = format!("old output\n{RULE}\n  Bash command\n  curl -H 'Authorization: Bearer {secret}'\n  Do you want to proceed?\n  ❯ 1. Yes\n    2. No\n");
        let text = dialog_excerpt(&screen).unwrap();
        assert!(text.contains("Do you want to proceed? / ❯ 1. Yes / 2. No"), "{text}");
        assert!(text.contains("curl") && !text.contains(&secret) && !text.contains("old output"), "{text}");
        assert!(!text.contains('\n'));
        assert!(dialog_excerpt(&"x".repeat(5_000)).unwrap().chars().count() <= EXCERPT_CHARS + 1);
    }

    #[tokio::test]
    async fn a_follow_up_never_answers_the_auto_mode_setup_offer() {
        for (state, steer) in [("idle", false), ("done", false), ("working", true)] {
            let (_, calls) = calls_for_screen(state, vec![SETUP_OFFER.into()], steer).await;
            assert_eq!(typed(&calls), 0, "{state}: text and Enter reached the menu: {calls:?}");
        }
    }

    #[tokio::test]
    async fn send_if_working_flushes_antigravity_queued_steer_with_alt_m() {
        let make_agent = |app: Option<&str>, turn: u64| {
            let mut agent = terminal("working", turn);
            if let Some(app) = app {
                agent["status"]["app"] = json!(app);
            }
            agent["labels"][LAUNCH_LABEL] = json!("same-launch");
            agent
        };
        let cases = [
            // Queued indicator variants on a working Antigravity terminal -> flush with alt+m.
            (Some("antigravity"), 7, "▸ Queued: wrap up (alt+m to send immediately)", vec!["alt+m"]),
            (Some("antigravity"), 7, "Press Up to edit queued messages", vec!["alt+m"]),
            // Working Antigravity terminal without queued indicator (or without ▸ prefix) -> no alt+m.
            (Some("antigravity"), 7, "Running tool...", vec![]),
            (Some("antigravity"), 7, "Queued: wrap up (alt+m to send immediately)", vec![]),
            // Turn moved on before recheck -> no alt+m.
            (Some("antigravity"), 8, "▸ Queued (alt+m to send immediately)", vec![]),
            // Non-Antigravity terminal -> never probes or sends alt+m.
            (None, 7, "▸ Queued (alt+m to send immediately)", vec![]),
        ];
        for (app, get_turn, screen_text, expected_keys) in cases {
            let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
            let fetched = make_agent(app, get_turn);
            let screen_text = format!("{screen_text}\n{RULE}\n>\n{RULE}\n");
            let server = tokio::spawn(async move {
                let mut keys = Vec::new();
                while let Some(stream) = connections.recv().await {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let call: Value = serde_json::from_str(&line).unwrap();
                    let result = match call["method"].as_str().unwrap() {
                        "terminal.send" => json!({"status":"working","started":true,"turn":7}),
                        "hello" => hello(true),
                        "terminal.get" => fetched.clone(),
                        "terminal.read" => json!({"text": screen_text, "complete": true}),
                        "terminal.keys" => {
                            keys.push(call["params"]["keys"][0].as_str().unwrap().to_owned());
                            Value::Null
                        }
                        other => panic!("unexpected Core method: {other}"),
                    };
                    let reply = json!({"jsonrpc":"2.0","id":1,"result":result});
                    stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                }
                keys
            });
            let core = Core(PathBuf::new());
            CONNECTIONS.scope(connect, async {
                let agent: Terminal = serde_json::from_value(make_agent(app, 7)).unwrap();
                let sent = core.send_if_working(&agent, "Wrap up now.").await.unwrap();
                assert_eq!(sent.delivery.started, Some(true));
            }).await;
            assert_eq!(server.await.unwrap(), expected_keys);
        }

        // Delayed queued-steer banner (absent on first probe, visible on second) still flushes alt+m.
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let fetched = make_agent(Some("antigravity"), 7);
        let server = tokio::spawn(async move {
            let mut keys = Vec::new();
            let mut reads = 0usize;
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let call: Value = serde_json::from_str(&line).unwrap();
                let result = match call["method"].as_str().unwrap() {
                    "terminal.send" => json!({"status":"working","started":true,"turn":7}),
                    "hello" => hello(true),
                    "terminal.get" => fetched.clone(),
                    "terminal.read" => {
                        reads += 1;
                        // The look before the steer, then the first look after it.
                        let text = if reads <= 2 {
                            "Running tool..."
                        } else {
                            "▸ [From SwarmHub] URGENT (alt+m to send immediately)"
                        };
                        json!({"text": format!("{text}\n{RULE}\n>\n{RULE}\n"), "complete": true})
                    }
                    "terminal.keys" => {
                        keys.push(call["params"]["keys"][0].as_str().unwrap().to_owned());
                        Value::Null
                    }
                    other => panic!("unexpected Core method: {other}"),
                };
                let reply = json!({"jsonrpc":"2.0","id":1,"result":result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            (reads, keys)
        });
        let core = Core(PathBuf::new());
        CONNECTIONS.scope(connect, async {
            let agent: Terminal = serde_json::from_value(make_agent(Some("antigravity"), 7)).unwrap();
            let sent = core.send_if_working(&agent, "Wrap up now.").await.unwrap();
            assert_eq!(sent.delivery.started, Some(true));
        }).await;
        assert_eq!(server.await.unwrap(), (3, vec!["alt+m".to_owned()]));
    }

    const CODEX_WELCOME: &str = "
  >_ OpenAI Codex (v0.177.3)
     ~/.local/state/swarmhub-herdr/reviews/review-1234
  To get started, describe a task or try one of these commands:
  /init - create an AGENTS.md file with instructions for Codex
  /status - show current session configuration
  /permissions - choose what Codex is allowed to do
  /model - choose what model and reasoning effort to use
  /review - review any changes and find issues

› Ask Codex to do anything

  GPT-6.3-Astra default · /Users/example/.local/state/swarmhub-herdr/reviews/review-
  1234
  ← for agents · ? for shortcuts                 ⚠ 1 warning · f2 to view";

    const CODEX_COMPACT: &str = "› Ask Codex to do anything

  GPT-6.3-Astra default · /path/to/repo
  ← for agents · ? for shortcuts";

    #[test]
    fn codex_compact_composer_accepts_v0_177_3_with_or_without_warning() {
        for suffix in ["", "                                           ⚠ 1 warning · f2 to view"] {
            let screen = format!("{CODEX_COMPACT}{suffix}");
            assert!(codex_composer_ready(&screen, None));
            assert!(codex_composer_ready(&screen, Some("/path/to/repo")));
            assert!(!codex_composer_ready(&screen, Some("/other")));
            assert!(!codex_welcome(&screen, None));
        }
    }

    #[test]
    fn codex_compact_composer_rejects_loading_dialogs_and_drafts() {
        for screen in [
            format!("Loading…\n{CODEX_COMPACT}"),
            format!("Do you trust this folder?\n{CODEX_COMPACT}"),
            format!("{CODEX_COMPACT}\nConfirm access?"),
            format!("{CODEX_COMPACT}   Approve this action?"),
            CODEX_COMPACT.replace("Ask Codex to do anything", "pending task"),
            CODEX_COMPACT.replace("GPT-6.3-Astra default", "Loading…"),
        ] {
            assert!(!codex_composer_ready(&screen, None), "{screen}");
        }
    }

    #[test]
    fn initial_review_accepts_a_bare_composer_or_untouched_welcome() {
        assert!(codex_composer_ready(CODEX_EMPTY_PROMPT, None));
        assert!(!codex_composer_ready(CODEX_EMPTY_PROMPT, Some("/project")));
        assert!(codex_composer_ready(CODEX_WELCOME, None));
    }

    #[test]
    fn initial_review_rejects_trust_dialogs_with_an_empty_composer() {
        assert!(!codex_composer_ready(&format!("{CODEX_WELCOME}\nDo you trust this folder?"), None));
        assert!(!codex_composer_ready(&CODEX_WELCOME.replace(
            "/review -", "Do you trust this folder?\n/review -",
        ), None));
    }

    #[test]
    fn initial_review_rejects_auth_dialog_with_an_empty_composer() {
        assert!(!codex_composer_ready(&CODEX_WELCOME.replace("  1234", "  ⚠ Sign in to continue"), None));
    }

    #[test]
    fn initial_review_rejects_confirmation_with_an_empty_composer() {
        assert!(!codex_composer_ready(&CODEX_WELCOME.replace(
            "← for agents", "Confirm access?\n← for agents",
        ), None));
    }

    #[test]
    fn review_welcome_allows_onboarding_commands_and_unwrapped_path() {
        let screen = CODEX_WELCOME
            .replace("/review -", "/status - show current session configuration\n/review -")
            .replace("review-\n  1234", "review-1234");
        assert!(codex_welcome(&screen, None));
        assert!(!codex_welcome(&screen.replace("← for agents", "Confirm access?\n← for agents"), None));
    }

    #[test]
    fn chained_review_accepts_the_wrapped_worktree_only_for_its_launch() {
        let cwd = "/Users/example/swarmhub-agents/542eaae3-b6a0-41f3-af1d-e4b223479436/studio/.swarmhub-worktrees/budget-tools-v1-78f7f2";
        let screen = CODEX_WELCOME
            .replace("~/.local/state/swarmhub-herdr/reviews/review-1234",
                "~/swarmhub-agents/…/studio/.swarmhub-worktrees/budget-tools-v1-78f7f2")
            .replace("/Users/example/.local/state/swarmhub-herdr/reviews/review-\n  1234",
                &cwd.replace("af1d-", "af1d-\n  "))
            .replace("                 ⚠ 1 warning · f2 to view", "");
        assert!(codex_welcome(&screen, Some(cwd)));
        assert!(!codex_welcome(&screen, Some("/other")));
        assert!(!codex_welcome(&screen.replacen("studio", "other", 1), Some(cwd)));
        assert!(!codex_welcome(&screen.replace("  e4b2", "  Confirm access?"), Some(cwd)));
    }

    #[test]
    fn codex_v0_177_3_welcome_with_permissions_and_wrapped_footer_checks_cwd() {
        let cwd = "/Users/example-test-user01/swarmhub-agents/a655821c-871e-49ea-b5d4-436118da864f/swarmhub";
        let screen = "
  >_ OpenAI Codex (v0.177.3)
     ~/swarmhub-agents/a655821c-871e-49ea-b5d4-436118da864f/swarmhub
  permissions: YOLO mode

  To get started, describe a task or try one of these commands:

  /init - create an AGENTS.md file with instructions for Codex
  /status - show current session configuration
  /permissions - choose what Codex is allowed to do
  /model - choose what model and reasoning effort to use
  /review - review any changes and find issues

› Ask Codex to do anything

  GPT-6.3-Astra default · /Users/example-test-user01/swarmhub-agents/a655821c-871e-49ea-b5d4-
  436118da864f/swarmhub
  ← for agents · ? for shortcuts";
        assert!(codex_welcome(screen, Some(cwd)));
        assert!(codex_composer_ready(screen, Some(cwd)));
        assert!(codex_welcome(screen, None));
        assert!(!codex_welcome(screen, Some("/Users/example-test-user01/other")));
        assert!(!codex_welcome(&screen.replace("permissions: YOLO mode", "Do you trust this folder?"), Some(cwd)));
        assert!(!codex_welcome(&screen.replace("permissions: YOLO mode", "permissions: ⚠ Approval required"), Some(cwd)));
        assert!(!codex_welcome(&screen.replace("permissions: YOLO mode", "permissions: › Allow access"), Some(cwd)));
        assert!(!codex_welcome(&screen.replace("permissions: YOLO mode", "permissions: ⚠ Approval required"), None));
        assert!(!codex_welcome(&screen.replace("permissions: YOLO mode", "permissions: › Allow access"), None));
        assert!(!codex_welcome(&format!("{screen}\nDo you trust this folder?"), Some(cwd)));
    }

    #[test]
    fn codex_compact_composer_accepts_wrapped_review_path_and_validates_cwd() {
        let cwd = "/Users/example-test-user01/.local/state/swarmhub-herdr/reviews/review-4a95c612cda977e54c8912c";
        let screen = "› Ask Codex to do anything

  GPT-6.3-Astra default · /Users/example-test-user01/.local/state/swarmhub-herdr/reviews/review-
  4a95c612cda977e54c8912c
  ← for agents · ? for shortcuts                                           ⚠ 1 warning · f2 to view";
        assert!(codex_composer_ready(screen, Some(cwd)));
        assert!(codex_composer_ready(&screen.replace("                                           ⚠ 1 warning · f2 to view", ""), Some(cwd)));
        assert!(codex_composer_ready(screen, None));
        assert!(!codex_composer_ready(screen, Some("/Users/example-test-user01/.local/state/swarmhub-herdr/reviews/review-other")));
        assert!(!codex_composer_ready(&screen.replace("4a95c612cda977e54c8912c", "Confirm access?"), Some(cwd)));
        assert!(!codex_composer_ready(&screen.replace("4a95c612cda977e54c8912c", "Confirm access?"), None));
        assert!(!codex_composer_ready(&screen.replace("4a95c612cda977e54c8912c", "⚠ Sign in to continue"), None));
        assert!(!codex_composer_ready(&screen.replace("4a95c612cda977e54c8912c", "Sign in to continue"), None));
        assert!(!codex_composer_ready(&CODEX_COMPACT.replace("← for agents", "Sign in to continue\n  ← for agents"), None));
    }

    #[tokio::test(start_paused = true)]
    async fn codex_helper_rechecks_startup_after_core_refuses_before_typing() {
        let cwd = "/Users/example/swarmhub-agents";
        let compact = CODEX_COMPACT.replace("/path/to/repo", cwd);
        let welcome = CODEX_WELCOME
            .replace(".local/state/swarmhub-herdr/reviews/review-1234", "swarmhub-agents\n  permissions: YOLO mode")
            .replace(".local/state/swarmhub-herdr/reviews/review-\n  1234", "swarmhub-agents");
        for mode in ["ready", "blocked", "replaced", "advanced", "timeout"] {
            let mut initial = terminal("idle", 0);
            initial["template"] = json!("swarmhub-codex");
            initial["labels"][LAUNCH_LABEL] = json!("helper-key");
            initial["status"]["app"] = json!("codex");
            let mut agent: Terminal = serde_json::from_value(initial.clone()).unwrap();
            let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
            let (compact, welcome) = (compact.clone(), welcome.clone());
            let server = tokio::spawn(async move {
                let mut sends = 0;
                let mut reads = 0;
                while let Some(stream) = connections.recv().await {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let call: Value = serde_json::from_str(&line).unwrap();
                    let mut reply = json!({"jsonrpc":"2.0","id":1});
                    match call["method"].as_str().unwrap() {
                        "terminal.read" => {
                            reads += 1;
                            let text = if sends == 0 { &compact } else { &welcome };
                            reply["result"] = json!({"text":text,"complete":true});
                        }
                        "terminal.get" => {
                            if sends > 0 {
                                match mode {
                                    "blocked" => initial["status"]["state"] = json!("blocked"),
                                    "replaced" => initial["labels"][LAUNCH_LABEL] = json!("other"),
                                    "advanced" => initial["turn"] = json!(1),
                                    _ => {}
                                }
                            }
                            reply["result"] = initial.clone();
                        }
                        "terminal.send" => {
                            assert_eq!(reads, 2, "each attempt needs two fresh frames");
                            reads = 0;
                            assert_eq!(call["params"], json!({"terminal":"t7","if":"idle","text":PROMPT}));
                            sends += 1;
                            assert!(sends <= 15, "startup deadline must not reset");
                            if sends <= 2 || mode == "timeout" {
                                sleep(Duration::from_secs(5)).await;
                                reply["error"] = json!({
                                    "message":"t7 is still starting: its output has not settled",
                                    "data":{"kind":"unavailable"}
                                });
                            } else {
                                reply["result"] = json!({"turn":0,"started":true});
                            }
                        }
                        other => panic!("unexpected RPC {other}"),
                    }
                    stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                }
                sends
            });
            CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_codex_helper(&mut agent, PROMPT, Some(cwd))).await;
            let sends = server.await.unwrap();
            match mode {
                "ready" => assert_eq!(sends, 3),
                "timeout" => assert!(sends > 2),
                _ => assert_eq!(sends, 1),
            }
            assert_eq!(agent.first_message.map(|m| m.sent), match mode {
                "ready" => Some(true),
                "advanced" => None,
                _ => Some(false),
            }, "{mode}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_initial_send_retries_untouched_yolo_welcome_and_leaves_changed_unconfirmed() {
        let cwd = "/Users/example-test-user01/swarmhub-agents/a655821c-871e-49ea-b5d4-436118da864f/swarmhub";
        let yolo_welcome = "
  >_ OpenAI Codex (v0.177.3)
     ~/swarmhub-agents/a655821c-871e-49ea-b5d4-436118da864f/swarmhub
  permissions: YOLO mode

  To get started, describe a task or try one of these commands:

  /review - review any changes and find issues

› Ask Codex to do anything

  GPT-6.3-Astra default · /Users/example-test-user01/swarmhub-agents/a655821c-871e-49ea-b5d4-
  436118da864f/swarmhub
  ← for agents · ? for shortcuts";
        for (unchanged, expected_sends, expected_sent) in [(true, 2, Some(true)), (false, 1, None)] {
            let mut initial = terminal("idle", 0);
            initial["template"] = json!("swarmhub-codex");
            initial["labels"][LAUNCH_LABEL] = json!("helper-key");
            initial["status"]["app"] = json!("codex");
            let mut agent: Terminal = serde_json::from_value(initial.clone()).unwrap();
            let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
            let server = tokio::spawn(async move {
                let mut sends = 0;
                while let Some(stream) = connections.recv().await {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let call: Value = serde_json::from_str(&line).unwrap();
                    let mut reply = json!({"jsonrpc":"2.0","id":1});
                    match call["method"].as_str().unwrap() {
                        "terminal.send" => {
                            sends += 1;
                            if sends == 1 {
                                reply["error"] = json!({"message":"terminal unavailable","data":{"kind":"unavailable"}});
                            } else {
                                reply["result"] = json!({"turn":0,"started":true});
                            }
                        }
                        "terminal.read" if sends == 0 => {
                            reply["result"] = json!({"text":yolo_welcome,"complete":true});
                        }
                        "terminal.read" => {
                            let text = if unchanged {
                                yolo_welcome.to_owned()
                            } else {
                                format!("{yolo_welcome}  ⚠ 1 warning · f2 to view")
                            };
                            reply["result"] = json!({"text":text,"complete":true});
                        }
                        "terminal.get" => reply["result"] = initial.clone(),
                        other => panic!("unexpected RPC {other}"),
                    }
                    stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                }
                sends
            });
            CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_codex_helper(&mut agent, PROMPT, Some(cwd))).await;
            assert_eq!(server.await.unwrap(), expected_sends);
            assert_eq!(agent.first_message.map(|m| m.sent), expected_sent);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn regular_codex_helper_launch_has_only_one_first_message_writer() {
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let server = tokio::spawn(async move {
            let mut agent = terminal("idle", 0);
            agent["template"] = json!("swarmhub-codex");
            let mut reads = 0;
            let mut sends = 0;
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let call: Value = serde_json::from_str(&line).unwrap();
                let result = match call["method"].as_str().unwrap() {
                    "terminal.run" => {
                        assert_eq!(call["params"]["argv"], json!(["swarmhub-codex"]));
                        assert_eq!(call["params"]["cwd"], "/Users/example/project");
                        assert_eq!(
                            call["params"]["env"][crate::helpers::tmp::ENV],
                            "/fixture/helper-tmp/fixture"
                        );
                        agent["labels"] = call["params"]["labels"].clone();
                        agent.clone()
                    }
                    "terminal.get" => agent.clone(),
                    "terminal.read" => {
                        reads += 1;
                        let screen = match reads {
                            1 | 2 => CODEX_EMPTY_PROMPT.to_owned(),
                            3 | 4 => CODEX_COMPACT.to_owned(), // wrong directory
                            _ => CODEX_WELCOME
                                .replace(".local/state/swarmhub-herdr/reviews/review-1234", "project")
                                .replace(".local/state/swarmhub-herdr/reviews/review-\n  1234", "project")
                                .replace("GPT-6.3-Astra", "GPT-6.2-Sol"),
                        };
                        json!({"text":screen,"complete":true})
                    }
                    "terminal.send" => {
                        assert_eq!(reads, 6, "wait for the actual launch folder");
                        sends += 1;
                        assert_eq!(call["params"], json!({"terminal":"t7","if":"idle","text":PROMPT}));
                        json!({"started":true})
                    }
                    other => panic!("unexpected RPC {other}"),
                };
                let reply = json!({"jsonrpc":"2.0","id":1,"result":result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            sends
        });
        let core = Core(PathBuf::new());
        let agent = CONNECTIONS.scope(connect, core.launch("helper".into(),
            LaunchSource::CodexHelper("swarmhub-codex".into(), PROMPT.into()), LaunchEnv {
                auto_mode: false, review_every_tool: false, key: "fixture", journal: "/fixture/journal",
                approval_socket: "/fixture/socket", vault_session: None,
                model: None, effort: None, results: None, opencode_first_task: None,
                helper: Some(HelperOf {
                    parent: "t1",
                    cwd: None,
                    tmp_dir: Some("/fixture/helper-tmp/fixture"),
                }),
                workspace: Some("/Users/example/project"),
            })).await.unwrap();
        assert_eq!(server.await.unwrap(), 1);
        assert!(agent.first_message.unwrap().sent);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_reviews_wait_for_their_own_stable_composer_before_typing() {
        async fn launch(key: &'static str, delay: usize, advanced: bool, expected: Option<bool>) {
            let mut initial = terminal("idle", 0);
            initial["template"] = json!("codex");
            initial["labels"][LAUNCH_LABEL] = json!(key);
            if !advanced {
                initial["status"]["app"] = json!("codex");
            }
            let mut agent: Terminal = serde_json::from_value(initial.clone()).unwrap();
            let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
            let server = tokio::spawn(async move {
                let mut reads: usize = 0;
                let mut sends = 0;
                while let Some(stream) = connections.recv().await {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let call: Value = serde_json::from_str(&line).unwrap();
                    let result = match call["method"].as_str().unwrap() {
                        "terminal.read" => {
                            reads += 1;
                            match reads.saturating_sub(delay) {
                                0 => json!({"text":"Starting Codex…","complete":true}),
                                1 => json!({"text":CODEX_WELCOME,"complete":false}),
                                3 => json!({"text":"› draft","complete":true}),
                                _ => json!({"text":CODEX_WELCOME,"complete":true}),
                            }
                        }
                        "terminal.get" => {
                            if advanced && reads >= delay + 5 {
                                initial["turn"] = json!(1);
                            }
                            initial.clone()
                        }
                        "terminal.send" => {
                            assert!(reads >= delay + 5, "sent before composer settled");
                            assert_eq!(call["params"]["if"], "idle");
                            assert_eq!(call["params"]["text"], key);
                            sends += 1;
                            json!({"started":true})
                        }
                        other => panic!("unexpected RPC {other}"),
                    };
                    let reply = json!({"jsonrpc":"2.0","id":1,"result":result});
                    stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                }
                sends
            });
            CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_codex_helper(&mut agent, key, None)).await;
            assert_eq!(server.await.unwrap(), usize::from(expected == Some(true)));
            assert_eq!(agent.first_message.map(|m| m.sent), expected);
        }
        tokio::join!(
            launch("fast", 1, false, Some(true)),
            launch("cold", 16, false, Some(true)),
        );
        launch("advanced", 1, true, None).await;
        launch("timeout", 1000, false, Some(false)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn known_cwd_prevents_delivery_on_bare_prompts_followed_by_a_mismatched_welcome() {
        let mut initial = terminal("idle", 0);
        initial["template"] = json!("codex");
        initial["labels"][LAUNCH_LABEL] = json!("review-key");
        initial["status"]["app"] = json!("codex");
        let mut agent: Terminal = serde_json::from_value(initial.clone()).unwrap();
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let server = tokio::spawn(async move {
            let mut reads = 0;
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let call: Value = serde_json::from_str(&line).unwrap();
                let result = match call["method"].as_str().unwrap() {
                    "terminal.read" => {
                        reads += 1;
                        let text = if reads <= 2 { CODEX_EMPTY_PROMPT } else { CODEX_WELCOME };
                        json!({"text":text,"complete":true})
                    }
                    "terminal.get" => initial.clone(),
                    other => panic!("unexpected RPC {other} before cwd verification"),
                };
                let reply = json!({"jsonrpc":"2.0","id":1,"result":result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            reads
        });
        CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_codex_helper(
            &mut agent, PROMPT, Some("/Users/example/project"),
        )).await;
        assert!(server.await.unwrap() >= 4);
        assert!(!agent.first_message.unwrap().sent);
    }

    #[tokio::test(start_paused = true)]
    async fn review_retries_only_an_untouched_codex_welcome_once() {
        for (mode, expected) in [
            ("cancelled", 2), ("missing-app", 2), ("startup", 2), ("wrong-app", 1), ("no-start", 2), ("twice", 2), ("lost", 1),
            ("changed", 1), ("working", 1), ("advanced", 1), ("draft", 1),
            ("dialog", 1), ("partial", 1), ("before-review", 1), ("footer", 1),
            ("both-refused", 2), ("uncertain-first", 2), ("lost-retry", 2),
        ] {
            let mut initial = terminal("idle", 0);
            initial["template"] = json!("codex");
            initial["labels"][LAUNCH_LABEL] = json!("review-key");
            if mode != "missing-app" {
                initial["status"]["app"] = json!("codex");
            }
            let mut agent: Terminal = serde_json::from_value(initial.clone()).unwrap();
            let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
            let server = tokio::spawn(async move {
                let mut sends = 0;
                while let Some(stream) = connections.recv().await {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let call: Value = serde_json::from_str(&line).unwrap();
                    let mut reply = json!({"jsonrpc":"2.0","id":1});
                    match call["method"].as_str().unwrap() {
                        "terminal.send" => {
                            sends += 1;
                            assert!(sends <= expected);
                            assert_eq!(call["params"], json!({"terminal":"t7","if":"idle","text":PROMPT}));
                            if mode == "lost" || (mode == "lost-retry" && sends == 2) {
                                continue;
                            }
                            if sends == 1 && matches!(mode, "both-refused" | "lost-retry") {
                                reply["error"] = json!({"message":"not idle","data":{"kind":"status_mismatch"}});
                            } else if sends == 2 && matches!(mode, "both-refused" | "uncertain-first") {
                                reply["error"] = json!({"message":"approval required","data":{"kind":"blocked"}});
                            } else if sends == 1 && !matches!(mode, "no-start" | "missing-app") {
                                reply["error"] = json!({"message":"send cancelled before typing","data":{"kind":"cancelled"}});
                            } else {
                                reply["result"] = json!({"turn":0,"started":sends == 2 && mode != "twice"});
                            }
                        }
                        "terminal.read" if sends == 0 => {
                            let text = if mode == "startup" { CODEX_EMPTY_PROMPT } else { CODEX_WELCOME };
                            reply["result"] = json!({"text":text,"complete":true});
                        }
                        "terminal.read" => {
                            let text = match mode {
                                "before-review" => CODEX_WELCOME.replace("/review -", "Do you trust this folder?\n/review -"),
                                "footer" => CODEX_WELCOME.replace("  1234", "  ⚠ Sign in to continue"),
                                "draft" => CODEX_WELCOME.replace("Ask Codex to do anything", "[Pasted Content]"),
                                "dialog" => format!("{CODEX_WELCOME}\nDo you trust this folder?"),
                                _ => CODEX_WELCOME.to_owned(),
                            };
                            reply["result"] = json!({"text":text,"complete":mode != "partial"});
                        }
                        "terminal.get" if sends == 0 => reply["result"] = initial.clone(),
                        "terminal.get" => {
                            match mode {
                                "changed" => initial["labels"][LAUNCH_LABEL] = json!("replacement"),
                                "advanced" => initial["turn"] = json!(1),
                                "working" => initial["status"]["state"] = json!("working"),
                                "wrong-app" => initial["status"]["app"] = json!("other"),
                                _ => {}
                            }
                            reply["result"] = initial.clone();
                        }
                        _ => panic!("unexpected RPC"),
                    }
                    stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                }
                sends
            });
            CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_codex_helper(&mut agent, PROMPT, None)).await;
            assert_eq!(server.await.unwrap(), expected, "{mode}");
            if mode == "both-refused" {
                let receipt = agent.first_message.unwrap();
                assert!(!receipt.sent);
                assert_eq!(receipt.reason.as_deref(), Some("approval required"));
            } else {
                assert_eq!(agent.first_message.map(|m| m.sent),
                    matches!(mode, "cancelled" | "no-start" | "missing-app" | "startup").then_some(true), "{mode}");
            }
        }
    }

    #[tokio::test]
    async fn review_keeps_terminal_on_status_outage_identity_change_and_send_rejection() {
        for (mode, expected_calls) in [("outage", 3), ("changed", 1), ("rejected", 4), ("receipt", 0)] {
            let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
            let server = tokio::spawn(async move {
                let mut count = 0;
                while let Some(stream) = connections.recv().await {
                    count += 1;
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let call: Value = serde_json::from_str(&line).unwrap();
                    let reply = if mode == "rejected" && count <= 2 {
                        assert_eq!(call["method"], "terminal.read");
                        json!({"jsonrpc":"2.0","id":1,"result":{"text":CODEX_WELCOME,"complete":true}})
                    } else if mode == "rejected" && count == 3 {
                        assert_eq!(call["method"], "terminal.get");
                        let mut same = terminal("idle", 0);
                        same["labels"][LAUNCH_LABEL] = json!("original");
                        json!({"jsonrpc":"2.0","id":1,"result":same})
                    } else if mode == "rejected" {
                        assert_eq!(call["method"], "terminal.send");
                        json!({"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"blocked","data":{"kind":"blocked"}}})
                    } else {
                        assert_eq!(call["method"], "terminal.get");
                        if mode == "outage" {
                            continue;
                        }
                        let mut other = terminal("idle", 1);
                        other["labels"][LAUNCH_LABEL] = json!("other");
                        json!({"jsonrpc":"2.0","id":1,"result":other})
                    };
                    stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                }
                count
            });
            let mut initial = terminal(if mode == "rejected" { "idle" } else { "starting" }, 0);
            initial["labels"][LAUNCH_LABEL] = json!("original");
            if mode == "receipt" {
                initial["first_message"] = json!({"sent":true});
            }
            let mut agent: Terminal = serde_json::from_value(initial).unwrap();
            CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_codex_helper(&mut agent, PROMPT, None)).await;
            assert_eq!(agent.launch_key(), Some("original"));
            assert_eq!(agent.first_message.unwrap().sent, mode == "receipt");
            assert_eq!(server.await.unwrap(), expected_calls);
        }
    }

    #[tokio::test]
    async fn reviewed_launch_pins_core_and_command_and_requires_receipt_proof() {
        let role = crate::bot_agent_settings::ReviewedRole {
            bot: "approved".into(), core: "approved-core".into(), template: "reviewed".into(),
            program: "claude".into(), command_sha256: "a".repeat(64),
        };
        let base: Hello = serde_json::from_value(hello(false)).unwrap();
        assert!(!base.supports_reviewed_role());
        for (proof, accepted) in [("a".repeat(64), true), ("b".repeat(64), false)] {
            let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
            let server = tokio::spawn(async move {
                let mut stream = BufReader::new(connections.recv().await.unwrap());
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let call: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(call["method"], REVIEWED_RUN);
                assert_eq!(call["params"]["env"][crate::vault::SESSION_ENV], "token");
                assert_eq!(call["params"]["labels"]["swarmhub.vault_kid"], "0123456789abcdef");
                assert_eq!(call["params"]["expected_core"], "approved-core");
                assert_eq!(call["params"]["expected_command_sha256"], "a".repeat(64));
                assert_eq!(call["params"]["env"][crate::agent::TOOL_REVIEW_ENV], "1");
                assert_eq!(call["params"]["env"][crate::bot_agent_settings::AUTO_ENV], "");
                let mut agent = terminal("idle", 1);
                agent["template"] = json!("reviewed");
                agent["labels"] = call["params"]["labels"].clone();
                agent["labels"][REVIEWED_LABEL] = json!(proof);
                let reply = json!({"jsonrpc":"2.0","id":1,"result":agent});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            });
            let core = Core(PathBuf::new());
            let result = CONNECTIONS.scope(connect, core.launch("approved".into(),
                LaunchSource::Reviewed { role: role.clone(), task: None }, LaunchEnv {
                    auto_mode: false, review_every_tool: true, key: "fixture", journal: "/fixture/journal",
                    approval_socket: "/fixture/socket", vault_session: Some(("token".into(), "0123456789abcdef")),
                    model: None, effort: None, results: None,
                    opencode_first_task: None, helper: None, workspace: Some("/fixture"),
                })).await;
            assert_eq!(result.is_ok(), accepted);
            if let Ok(agent) = result {
                assert_eq!(agent.vault_kid(), Some("0123456789abcdef"));
            }
            server.await.unwrap();
        }
    }

    async fn terminal_send(
        started: Option<bool>,
        steps: Vec<(&'static str, Value)>,
    ) -> (Delivery, Vec<Value>) {
        terminal_send_with_policy(started, steps, Duration::ZERO, |_| true).await
    }

    async fn terminal_send_with_policy(
        started: Option<bool>,
        steps: Vec<(&'static str, Value)>,
        retry_delay: Duration,
        allow_write: impl Fn(bool) -> bool,
    ) -> (Delivery, Vec<Value>) {
        let mut script = vec![
            ("terminal.read", json!({"text":">\n"})),
            ("terminal.send", json!({"status":"idle","started":started,"turn":3})),
        ];
        script.extend(steps);
        let (delivery, calls) = scripted_send(script, retry_delay, allow_write).await;
        (delivery.unwrap(), calls)
    }

    async fn scripted_send(
        script: Vec<(&'static str, Value)>,
        retry_delay: Duration,
        allow_write: impl Fn(bool) -> bool,
    ) -> (Result<Delivery, Failure>, Vec<Value>) {
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let methods: Vec<_> = script.iter().map(|(method, _)| *method)
            .filter(|method| *method != "disconnect").collect();
        if script.first().is_some_and(|(method, _)| *method == "disconnect") {
            connections.close();
        }
        let server = tokio::spawn(async move {
            let mut script = script.into_iter().peekable();
            let mut calls = Vec::new();
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                if request["method"] == "terminal.send" && request["params"]["if"].is_string() {
                    sleep(retry_delay).await;
                }
                let result = script.next().map_or(Value::Null, |(_, reply)| reply);
                let reply = if let Some(error) = result.get("error") {
                    json!({"jsonrpc":"2.0","id":request["id"],"error":error})
                } else {
                    json!({"jsonrpc":"2.0","id":request["id"],"result":result})
                };
                // Model a listener going away between two RPCs.
                if script.peek().is_some_and(|(method, _)| *method == "disconnect") {
                    connections.close();
                }
                stream
                    .get_mut()
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
                calls.push(request);
            }
            calls
        });
        let core = Core(PathBuf::new());
        let agent = serde_json::from_value(terminal("idle", 3)).unwrap();
        let typed = format!("{PROMPT}\n\n[SwarmHub person profile] The user's time zone is Asia/Bangkok.");
        let delivery = CONNECTIONS
            .scope(connect, async {
                let sent = core.send(&agent, &typed).await?;
                core.recover_send(&agent, &typed, PROMPT, sent, || false, allow_write).await
            })
            .await;
        let calls = server.await.unwrap();
        assert_eq!(
            calls.iter().map(|call| call["method"].as_str().unwrap()).collect::<Vec<_>>(),
            methods
        );
        for call in calls.iter().filter(|call| call["method"] == "terminal.send") {
            assert_eq!(call["params"]["text"], typed);
        }
        (delivery, calls)
    }

    #[tokio::test]
    async fn retry_failure_preserves_the_first_send_in_the_journal_and_phone_receipt() {
        let refused = json!({"error":{"message":"Invalid parameters","data":{"kind":"invalid_params"}}});
        let first = ("terminal.send", json!({"status":"idle","started":false,"turn":3}));
        let idle = ("terminal.get", terminal("idle", 3));
        let bare = ("terminal.read", json!({"text":">"}));
        let typed = ("terminal.read", json!({"text":format!("❯ {PROMPT}")}));
        let retry = ("terminal.send", refused.clone());
        let mismatch = ("terminal.send", json!({"error":{"message":"Busy","data":{"kind":"status_mismatch"}}}));
        let agent = serde_json::from_value(terminal("idle", 3)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = crate::History::open_at(&dir.path().join("history")).unwrap();
        use axum::http::StatusCode;
        for (steps, expected_state, expected_status) in [
            (vec![("disconnect", Value::Null)], "not_sent", StatusCode::SERVICE_UNAVAILABLE),
            (vec![bare.clone(), retry.clone()], "not_sent", StatusCode::UNPROCESSABLE_ENTITY),
            // Same refusal, this time after an accepted paste.
            (vec![bare.clone(), first.clone(), idle.clone(), bare.clone(), idle.clone(), retry], "start_not_observed", StatusCode::OK),
            // The RPC listener disappears just before the recovery write.
            (vec![bare.clone(), first.clone(), idle.clone(), bare.clone(), idle.clone(), ("disconnect", Value::Null)], "start_not_observed", StatusCode::OK),
            (vec![bare.clone(), first.clone(), idle.clone(), typed.clone(), ("hello", hello(true)),
                  idle.clone(), typed, ("terminal.keys", refused)], "start_not_observed", StatusCode::OK),
            (vec![bare.clone(), first.clone(), idle.clone(), bare.clone(), idle.clone(), mismatch.clone(),
                  ("terminal.get", terminal("error", 3))], "start_not_observed", StatusCode::OK),
            (vec![bare.clone(), first.clone(), idle.clone(), bare.clone(), idle.clone(),
                  ("terminal.send", json!({"error":{"message":"Needs input","data":{"kind":"blocked"}}})),
                  ("terminal.get", terminal("blocked", 3))], "start_not_observed", StatusCode::OK),
            (vec![bare.clone(), first, idle.clone(), bare, idle, mismatch, ("terminal.get", terminal("working", 3))], "sent", StatusCode::OK),
        ] {
            let (id, _) = db.start_task("core", &agent, PROMPT, None, false, &[]).unwrap();
            let (result, _) = scripted_send(steps, Duration::ZERO, |_| true).await;
            let outcome = crate::finish_task(&db, id, result);
            let state: String = db.db().unwrap().query_row(
                "SELECT state FROM journal WHERE id=?", [id], |r| r.get(0),
            ).unwrap();
            assert_eq!(state, expected_state);
            let response = crate::message_receipt(id, outcome).unwrap_or_else(crate::ApiError::task_response);
            assert_eq!(response.status(), expected_status);
            let bytes = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["task_id"], id);
            if state == "not_sent" {
                assert_eq!(body["outcome"], "not_sent");
            } else {
                assert_eq!(body["started"], state == "sent");
                assert!(body.get("outcome").is_none());
            }
        }
    }

    #[tokio::test]
    async fn a_send_with_a_start_or_no_start_signal_is_left_alone() {
        for started in [Some(true), None] {
            let (delivery, _) = terminal_send(started, vec![]).await;
            assert_eq!(delivery.started, started);
        }
    }

    #[tokio::test]
    async fn a_swallowed_paste_is_retried_once_and_returns_the_second_delivery() {
        let (delivery, calls) = terminal_send_with_policy(Some(false), vec![
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text":"Antigravity\n> \n\n"})),
            ("terminal.get", terminal("idle", 3)),
            ("terminal.send", json!({"status":"working","started":true,"turn":3})),
        ], Duration::from_secs(3), |_| true).await;
        assert_eq!(calls[3]["params"]["lines"], 0);
        assert_eq!(calls[5]["params"]["if"], "idle");
        assert_eq!(delivery.started, Some(true));
        assert_eq!(delivery.status.as_deref(), Some("working"));
    }

    #[tokio::test]
    async fn an_empty_composer_is_retried_only_when_the_agent_stays_idle() {
        // A state change from idle to done mid-recovery aborts the retry.
        let (delivery, calls) = terminal_send(Some(false), vec![
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text":"❯"})),
            ("terminal.get", terminal("done", 3)),
        ]).await;
        assert_eq!(delivery.started, Some(false));
        assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.send").count(), 1);

        // Staying in done is NOT blindly re-pasted; only idle is retried.
        let (delivery, calls) = terminal_send(Some(false), vec![
            ("terminal.get", terminal("done", 3)),
            ("terminal.read", json!({"text":"❯"})),
        ]).await;
        assert_eq!(delivery.started, Some(false));
        assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.send").count(), 1);
    }

    #[test]
    fn composer_input_handles_live_agy_tui_chrome_and_placeholders() {
        let agy_bare = "\
Completed the previous turn.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(agy_bare, PROMPT), Some(ComposerInput::Empty));

        let agy_placeholder = "\
────────────────────────────────────────────────────────────────────────────────\n\
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(agy_placeholder, PROMPT), Some(ComposerInput::Empty));

        let agy_fresh_launch_1_5_25 = "\
┃ Auto is now the default agent mode\n\
┃ esc to dismiss\n\
────────────────────────────────────────────────────────────────────────────────\n\
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(agy_fresh_launch_1_5_25, PROMPT), Some(ComposerInput::Empty));

        let agy_typed = "\
────────────────────────────────────────────────────────────────────────────────\n\
> hello\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(agy_typed, PROMPT), Some(ComposerInput::OtherInput));

        // User-typed generic phrases must NOT be treated as empty placeholders.
        assert_eq!(composer_input("> ask anything about the build\n", PROMPT), Some(ComposerInput::OtherInput));
        assert_eq!(composer_input("> type a message to the user\n", PROMPT), Some(ComposerInput::OtherInput));

        // Prose containing words like "below" or "follow" with middle dots must NOT be treated as footer.
        assert_eq!(composer_input(">\nSee details below · follow the steps\n", PROMPT), None);

        // Unrecognized text below a bare prompt still yields None.
        assert_eq!(composer_input(">\nUnrecognized content below the prompt\n", PROMPT), None);

        // Live `agy` mid-turn queued-steer banner above an empty composer must return Empty,
        // never matching the queued banner or echoed scrollback as stuck unsubmitted input.
        let agy_queued_steer = "\
⢿  Running command... 5s\n\
▸ Compare the two receipts and summarize the differ... (alt+m to send immediately)\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  Press up to edit queued messages                  auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(agy_queued_steer, PROMPT), Some(ComposerInput::Empty));

        // Echoed prompt in scrollback above the composer box must not trigger when `>` is bare.
        let agy_echoed_in_scrollback = "\
> Compare the two receipts and summarize the differences.\n\
⠋ Thinking...\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  esc to cancel                                     auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(agy_echoed_in_scrollback, PROMPT), Some(ComposerInput::Empty));

        // Multi-line prompt genuinely stuck inside the composer box still returns SentPrompt.
        let agy_multiline_stuck = "\
Earlier reply\n\
────────────────────────────────────────────────────────────────────────────────\n\
> Compare the two receipts and summarize the differences.\n\
  Thanks.\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(agy_multiline_stuck, PROMPT), Some(ComposerInput::SentPrompt));

        // Stranded prompt beginning with Plan mode: or Ask mode: still matches the sent probe before placeholder check.
        let plan_prompt = "Plan mode: refactor auth middleware";
        let plan_stuck = "\
────────────────────────────────────────────────────────────────────────────────\n\
> Plan mode: refactor auth middleware\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(plan_stuck, plan_prompt), Some(ComposerInput::SentPrompt));

        let ask_prompt = "Ask mode: explain the retry queue";
        let ask_stuck = "\
────────────────────────────────────────────────────────────────────────────────\n\
> Ask mode: explain the retry queue\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(ask_stuck, ask_prompt), Some(ComposerInput::SentPrompt));

        // Transient Esc hints (`press esc again to rewind` / `Press Esc again to clear`)
        // below the composer box must be treated as footer chrome, never blinding input checks.
        let agy_rewind_bare = "\
Finished the turn.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [06:01:12] npm run dev ... running\n\
  press esc again to rewind\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n";
        assert_eq!(composer_input(agy_rewind_bare, PROMPT), Some(ComposerInput::Empty));

        let agy_clear_typed = "\
────────────────────────────────────────────────────────────────────────────────\n\
> hello\n\
────────────────────────────────────────────────────────────────────────────────\n\
  Press Esc again to clear\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(agy_clear_typed, PROMPT), Some(ComposerInput::OtherInput));
    }

    #[tokio::test]
    async fn recover_send_on_working_terminal_accepts_agy_queued_steer_without_enter_or_false_unconfirmed() {
        let queued_screen = "\
⢿  Running command... 5s\n\
▸ Compare the two receipts and summarize the differ... (alt+m to send immediately)\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  Press up to edit queued messages                  auto · Gemini 4 Neon · high\n";
        let (delivery, calls) = {
            let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
            let script = vec![
                ("terminal.read", json!({"text":">\n","complete":true})),
                ("terminal.send", json!({"status":"working","started":true,"turn":3})),
                ("terminal.read", json!({"text":queued_screen,"complete":true})),
            ];
            let expected_methods: Vec<_> = script.iter().map(|(m, _)| *m).collect();
            let server = tokio::spawn(async move {
                let mut script = script.into_iter();
                let mut calls = Vec::new();
                while let Some(stream) = connections.recv().await {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let result = script.next().map_or(Value::Null, |(_, r)| r);
                    let reply = json!({"jsonrpc":"2.0","id":req["id"],"result":result});
                    stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                    calls.push(req);
                }
                calls
            });
            let core = Core(PathBuf::new());
            let agent: Terminal = serde_json::from_value(terminal("working", 3)).unwrap();
            let delivery = CONNECTIONS
                .scope(connect, async {
                    let sent = core.send(&agent, PROMPT).await?;
                    core.recover_send(&agent, PROMPT, PROMPT, sent, || false, |_| true).await
                })
                .await
                .unwrap();
            let calls = server.await.unwrap();
            assert_eq!(
                calls.iter().map(|c| c["method"].as_str().unwrap()).collect::<Vec<_>>(),
                expected_methods
            );
            (delivery, calls)
        };
        assert_eq!(calls.len(), 3);
        assert_eq!(delivery.started, Some(true));
    }

    #[test]
    fn composer_input_handles_hanging_background_task_banner_below_composer() {
        let bare_with_bg = "\
Started background server.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(bare_with_bg, PROMPT), Some(ComposerInput::Empty));

        let placeholder_with_bg = "\
Started background server.\n\
────────────────────────────────────────────────────────────────────────────────\n\
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] cargo test ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert_eq!(composer_input(placeholder_with_bg, PROMPT), Some(ComposerInput::Empty));

        let unsubmitted_with_bg = "\
Started background server.\n\
────────────────────────────────────────────────────────────────────────────────\n\
> check the server logs\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert_eq!(
            composer_input(unsubmitted_with_bg, "check the server logs"),
            Some(ComposerInput::SentPrompt)
        );
        // Foreign non-placeholder text in `>` above the bg banner is detected as OtherInput (never empty, never Enter).
        assert_eq!(
            composer_input(unsubmitted_with_bg, PROMPT),
            Some(ComposerInput::OtherInput)
        );

        // A bulleted timestamp line without a running/background status word is not treated as footer.
        assert!(!is_background_task_banner("● [18:29:09] finished step"));
        assert!(is_background_task_banner("● [18:29:09] sleep 300 ... running"));
        assert_eq!(
            composer_input(">\n● [18:29:09] random log line\n", PROMPT),
            None
        );

        // Ordinary assistant prose (`Tip:`, `💡`, bullets, Markdown tables mentioning models)
        // must NOT be misclassified as CLI composer footers; real footers across `·`/`•`/`|` match.
        for prose in [
            "Tip: run cargo test --locked before pushing.",
            "💡 Remember to restart nginx after config edits.",
            "• Switched to Gemini 4 Neon.",
            "• Completed 2 tasks.",
            "| Model | Claude Opus |",
            "| Element | Carbon |",
            "- Compare Claude | Gemini",
        ] {
            assert!(!is_composer_footer(prose), "prose must not match is_composer_footer: {prose:?}");
        }
        for footer in [
            "auto · Gemini 4 Neon · high",
            "auto • Gemini 4 Neon • 1 running task",
            "auto | Claude Sonnet | high",
            "Gemini 4 Neon · medium",
            "Tip: Use /tasks to view running background tasks",
        ] {
            assert!(is_composer_footer(footer), "CLI footer must match is_composer_footer: {footer:?}");
        }
    }

    #[tokio::test]
    async fn recover_send_on_working_terminal_recovers_stranded_input_and_swallowed_bg_idle_paste() {
        let stuck_screen = "\
Started background server.\n\
────────────────────────────────────────────────────────────────────────────────\n\
> Compare the two receipts and summarize the differences.\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        let active_screen = "\
⠋ Thinking...\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        let bg_idle_screen = "\
Started background server.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";

        // Case 1: Text sits unsubmitted in `>` while Core reported status="working" / started=true -> presses Enter once.
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let script = vec![
            ("terminal.read", json!({"text":">\n","complete":true})),
            ("terminal.send", json!({"status":"working","started":true,"turn":3})),
            ("terminal.read", json!({"text":stuck_screen,"complete":true})),
            ("terminal.get", terminal("working", 3)),
            ("terminal.read", json!({"text":stuck_screen,"complete":true})),
            ("hello", hello(true)),
            ("terminal.get", terminal("working", 3)),
            ("terminal.read", json!({"text":stuck_screen,"complete":true})),
            ("terminal.keys", json!({"status":"working","turn":3})),
            ("terminal.get", terminal("working", 3)),
            ("terminal.read", json!({"text":active_screen,"complete":true})),
        ];
        let expected_methods: Vec<_> = script.iter().map(|(m, _)| *m).collect();
        let server = tokio::spawn(async move {
            let mut script = script.into_iter();
            let mut calls = Vec::new();
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let result = script.next().map_or(Value::Null, |(_, r)| r);
                let reply = json!({"jsonrpc":"2.0","id":req["id"],"result":result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                calls.push(req);
            }
            calls
        });
        let core = Core(PathBuf::new());
        let agent: Terminal = serde_json::from_value(terminal("working", 3)).unwrap();
        let delivery = CONNECTIONS
            .scope(connect, async {
                let sent = core.send(&agent, PROMPT).await?;
                core.recover_send(&agent, PROMPT, PROMPT, sent, || false, |_| true).await
            })
            .await
            .unwrap();
        let calls = server.await.unwrap();
        assert_eq!(
            calls.iter().map(|c| c["method"].as_str().unwrap()).collect::<Vec<_>>(),
            expected_methods
        );
        assert_eq!(calls[8]["params"]["keys"], json!(["enter"]));
        assert_eq!(delivery.started, Some(true));

        // Case 2: Swallowed paste on an idle-with-background-tasks screen retries ONCE without `if: "idle"`.
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let script = vec![
            ("terminal.read", json!({"text":">\n","complete":true})),
            ("terminal.send", json!({"status":"working","started":true,"turn":3})),
            ("terminal.read", json!({"text":bg_idle_screen,"complete":true})),
            ("terminal.get", terminal("working", 3)),
            ("terminal.read", json!({"text":bg_idle_screen,"complete":true})),
            ("terminal.get", terminal("working", 3)),
            ("terminal.send", json!({"status":"working","started":true,"turn":3})),
        ];
        let expected_methods: Vec<_> = script.iter().map(|(m, _)| *m).collect();
        let server = tokio::spawn(async move {
            let mut script = script.into_iter();
            let mut calls = Vec::new();
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let result = script.next().map_or(Value::Null, |(_, r)| r);
                let reply = json!({"jsonrpc":"2.0","id":req["id"],"result":result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                calls.push(req);
            }
            calls
        });
        let delivery = CONNECTIONS
            .scope(connect, async {
                let sent = core.send(&agent, PROMPT).await?;
                core.recover_send(&agent, PROMPT, PROMPT, sent, || false, |_| true).await
            })
            .await
            .unwrap();
        let calls = server.await.unwrap();
        assert_eq!(
            calls.iter().map(|c| c["method"].as_str().unwrap()).collect::<Vec<_>>(),
            expected_methods
        );
        assert!(
            calls[5]["params"].get("if").is_none(),
            "retry on working-with-bg-tasks terminal must NOT pass `if: \"idle\"`: {:?}",
            calls[5]["params"]
        );
        assert_eq!(delivery.started, Some(true));
    }

    #[tokio::test]
    async fn swallowed_agy_paste_in_idle_placeholder_state_retries_once() {
        let agy_placeholder = "\
────────────────────────────────────────────────────────────────────────────────\n\
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        let (delivery, calls) = terminal_send(Some(false), vec![
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text":agy_placeholder})),
            ("terminal.get", terminal("idle", 3)),
            ("terminal.send", json!({"status":"working","started":true,"turn":3})),
        ]).await;
        assert_eq!(calls[5]["params"]["if"], "idle");
        assert_eq!(delivery.started, Some(true));
    }

    #[tokio::test]
    async fn recovery_confirms_only_working_or_an_advanced_turn_on_the_same_launch() {
        for (state, turn, started) in [
            ("working", 3, true), ("blocked", 3, false), ("error", 3, false),
            ("blocked", 4, true), ("done", 4, true),
        ] {
            let (delivery, _) = terminal_send(Some(false), vec![("terminal.get", terminal(state, turn))]).await;
            assert_eq!(delivery.started, Some(started), "{state} at turn {turn}");
        }
        let mut replacement = terminal("working", 4);
        replacement["labels"][LAUNCH_LABEL] = json!("replacement-launch");
        let (delivery, _) = terminal_send(Some(false), vec![("terminal.get", replacement)]).await;
        assert_eq!(delivery.started, Some(false));

        let (delivery, _) = terminal_send(Some(false), vec![
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text":">"})),
            ("terminal.get", terminal("working", 3)),
        ]).await;
        assert_eq!(delivery.started, Some(true));
    }

    #[tokio::test]
    async fn an_uncertain_outbox_attempt_can_veto_recovery_at_the_write_boundary() {
        for (screen, has_input) in [(">", false), (PROMPT, true)] {
            let mut steps = vec![("terminal.get", terminal("idle", 3)),
                                 ("terminal.read", json!({"text":screen}))];
            if has_input { steps.push(("hello", hello(true))); }
            steps.push(("terminal.get", terminal("idle", 3)));
            let (delivery, calls) = terminal_send_with_policy(Some(false), steps, Duration::ZERO, |input| {
                assert_eq!(input, has_input);
                false
            }).await;
            assert_eq!(delivery.started, Some(false));
            assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.send").count(), 1);
            assert!(calls.iter().all(|c| c["method"] != "terminal.keys"));
        }
    }

    async fn assert_one_enter(screen: &str) {
        let (delivery, calls) = terminal_send(Some(false), vec![
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text":screen})),
            ("hello", hello(true)),
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text":screen})),
            ("terminal.keys", json!({"status":"idle","turn":3})),
            ("terminal.get", terminal("working", 3)),
        ]).await;
        assert_eq!(calls[7]["params"]["keys"], json!(["enter"]));
        assert_eq!(delivery.started, Some(true));
    }

    #[tokio::test]
    async fn a_visible_first_or_last_prompt_line_gets_one_enter_and_no_second_paste() {
        assert_one_enter("❯ Compare the two re\nceipts and summarize the differences.\n\n").await;
        let screen = format!("❯ earlier line\n  Thanks.\n{}", "Terminal footer\n".repeat(16));
        assert_one_enter(&screen).await;
    }

    #[tokio::test]
    async fn a_collapsed_paste_gets_one_enter_and_foreign_draft_gets_no_enter() {
        for screen in ["❯ [Pasted text +10 lines]\n", "❯ [pasted text]\n"] {
            assert_one_enter(screen).await;
        }
        // Foreign draft or CLI suggestion in the composer must NEVER receive Enter or a second paste.
        for foreign in [
            "> Visible text\n\n",
            "❯ Try \"refactor auth.rs\"\n",
            "────────────────────────────────────────\n❯ Zażółć gęślą jaźń 🚀\n────────────────────────────────────────\n  ? for shortcuts\n",
        ] {
            let (delivery, calls) = terminal_send(Some(false), vec![
                ("terminal.get", terminal("idle", 3)),
                ("terminal.read", json!({"text": foreign})),
            ]).await;
            assert_eq!(delivery.started, Some(false), "foreign draft must stay start_not_observed: {foreign:?}");
            assert!(calls.iter().all(|c| c["method"] != "terminal.keys"), "foreign draft must not receive Enter");
            assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.send").count(), 1);
        }
        // Polish text and emoji that match our own sent prompt still get one Enter.
        let polish_prompt = "Sprawdź logi wdrożenia i daj znać 🚀";
        let polish_screen = format!(
            "────────────────────────────────────────\n❯ {polish_prompt}\n────────────────────────────────────────\n  ? for shortcuts\n"
        );
        assert_eq!(
            composer_input(&polish_screen, polish_prompt),
            Some(ComposerInput::SentPrompt)
        );
        assert_eq!(
            composer_input(&polish_screen, "Inny tekst użytkownika ✨"),
            Some(ComposerInput::OtherInput)
        );
    }

    /// The text `scripted_send` types has six line breaks.
    fn pasted(held: &str, below: &str) -> String {
        format!("● Done.\n\n──────────── helper-one ──\n❯ {held}\n{RULE}\n  {below}\n")
    }

    #[tokio::test]
    async fn a_long_paste_with_a_hint_below_the_box_gets_one_enter() {
        let marker = "[Pasted text #3 +6 lines]";
        for below in ["paste again to expand", "a line this server does not know"] {
            assert_one_enter(&pasted(marker, below)).await;
        }
        // The box changed between the two looks: no key.
        for next in [
            pasted("[Pasted text #3 +6 lines] and one more thing", "paste again to expand"),
            pasted("", "paste again to expand"),
            SETUP_OFFER.to_owned(),
        ] {
            let (delivery, calls) = terminal_send(Some(false), vec![
                ("terminal.get", terminal("idle", 3)),
                ("terminal.read", json!({"text": pasted(marker, "paste again to expand")})),
                ("hello", hello(true)),
                ("terminal.get", terminal("idle", 3)),
                ("terminal.read", json!({"text": next})),
            ]).await;
            assert_eq!(delivery.started, Some(false));
            assert_eq!(typed(&calls), 1, "the first send alone");
        }
    }

    #[test]
    fn only_a_box_with_nothing_but_the_typed_text_is_submitted() {
        let lines = |count: usize| "word\n".repeat(count) + "end";
        let own = |held: &str, text: &str| {
            let screen = pasted(held, "paste again to expand");
            assert_eq!(holds_only(&screen, text, text), box_holds(&screen, text, text), "{screen}");
            holds_only(&screen, text, text)
        };
        assert!(own("[Pasted text #1 +66 lines]", &lines(66)));
        assert!(own("[Pasted text #12]", "one long line"));
        for other in [
            "[Pasted text #1 +12 lines]",
            "[Pasted text #1 +66 lines] wait",
            "wait [Pasted text #1 +66 lines]",
            "[Pasted text #1 +66 lines][Pasted text #2 +66 lines]",
            "[Pasted text #1 +66 lines]\n  and a second line",
            "[Pasted text #1 +many lines]",
            "",
            "word",
        ] {
            assert!(!own(other, &lines(66)), "{other}");
        }
        assert!(own("Restart the build and tell\n  me how it went.", "Restart the build and tell me how it went."));
        assert!(!own("Restart the build and tell\n  me how it went. Not now.", "Restart the build and tell me how it went."));
        // The message alone, without the notes this server typed behind it.
        let message = pasted("Stop the server.", "paste again to expand");
        assert!(holds_only(&message, "Stop the server.\n\n[Note] More.", "Stop the server."));
        assert!(!holds_only(&message, "Stop the server.\n\n[Note] More.", "Stop the build."));
        // A menu below the box, and a box without its lower border.
        let menu = pasted("[Pasted text #1 +66 lines]", "Enter to confirm · Esc to cancel");
        let open = format!("{RULE}\n❯ [Pasted text #1 +66 lines]\n");
        for screen in [menu, open] {
            assert!(!holds_only(&screen, &lines(66), &lines(66)), "{screen}");
        }
        // Without borders, text beside the marker is not ours either.
        assert!(box_holds("❯ [Pasted text +66 lines]\n", &lines(66), &lines(66)));
        assert!(!box_holds("❯ [Pasted text +66 lines] wait\n", &lines(66), &lines(66)));
    }

    const AUTO_MODE_SETUP_SCREEN: &str = "\
❯ /auto-mode-setup\n\
\n\
────────────────────────────────────────\n\
  Teach auto mode about your environment?\n\
\n\
  Claude Code reads this project, your recent Claude sessions, and optionally your shell history\n\
  and other repositories. Claude analyzes this data and customizes auto mode to make better\n\
  decisions.\n\
\n\
    How you use Claude here     Mixed\n\
  ❯ Also scan shell history     on\n\
    Also scan your other repos  off\n\
\n\
    Continue\n\
\n\
  ↑/↓ to navigate · space to toggle · esc to cancel\n";

    #[test]
    fn detect_blocked_window_recognizes_menus_and_ignores_real_composers_and_quoted_menus() {
        // Exact real-world /auto-mode-setup screen: no composer, recognized as ClaudeAutoModeSetup.
        assert_eq!(composer_input(AUTO_MODE_SETUP_SCREEN, PROMPT), None);
        assert_eq!(
            detect_blocked_window(AUTO_MODE_SETUP_SCREEN),
            Some(BlockedWindow::ClaudeAutoModeSetup)
        );
        let idle_agent: Terminal = serde_json::from_value(terminal("idle", 3)).unwrap();
        let done_agent: Terminal = serde_json::from_value(terminal("done", 3)).unwrap();
        let working_agent: Terminal = serde_json::from_value(terminal("working", 3)).unwrap();
        assert_eq!(
            is_session_blocked_window(&idle_agent, AUTO_MODE_SETUP_SCREEN),
            Some(BlockedWindow::ClaudeAutoModeSetup)
        );
        assert_eq!(
            is_session_blocked_window(&done_agent, AUTO_MODE_SETUP_SCREEN),
            Some(BlockedWindow::ClaudeAutoModeSetup)
        );
        assert_eq!(
            is_session_blocked_window(&working_agent, AUTO_MODE_SETUP_SCREEN),
            None
        );

        // Quoted menu in an answer ABOVE a real message field must NOT count.
        let quoted_above_composer = format!(
            "Here is what the menu looked like:\n{AUTO_MODE_SETUP_SCREEN}\n\
             ────────────────────────────────────────────────────────────────────────────────\n\
             ❯\n\
             ────────────────────────────────────────────────────────────────────────────────\n\
               ? for shortcuts\n"
        );
        assert_eq!(
            composer_input(&quoted_above_composer, PROMPT),
            Some(ComposerInput::Empty)
        );
        assert_eq!(detect_blocked_window(&quoted_above_composer), None);

        // Antigravity's `esc to cancel · 1 task(s)` footer must NOT count.
        let agy_bg_footer = "\
Started background server.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert_eq!(detect_blocked_window(agy_bg_footer), None);

        // Even with a bulleted option above Antigravity's footer, it must NOT count.
        let agy_list_and_bg_footer = "\
  ❯ Option one\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert_eq!(detect_blocked_window(agy_list_and_bg_footer), None);

        // Permission question, trust window, login window, and Polish/emoji dialog count as Other (never ClaudeAutoModeSetup).
        let permission_screen = "\
────────────────────────────────────────\n\
  Do you want to run `rm -rf build`?\n\
\n\
  ❯ 1. Yes\n\
    2. No\n\
\n\
  Enter to confirm · Esc to cancel\n";
        assert!(matches!(
            detect_blocked_window(permission_screen),
            Some(BlockedWindow::Other { .. })
        ));

        let trust_screen = "\
────────────────────────────────────────\n\
  Do you trust the files in this folder?\n\
  ❯ 1. Yes, proceed\n\
    2. No, exit\n\
  Enter to confirm · Esc to cancel\n";
        assert!(matches!(
            detect_blocked_window(trust_screen),
            Some(BlockedWindow::Other { .. })
        ));

        let polish_menu = "\
────────────────────────────────────────\n\
  Wybierz środowisko wdrożenia 🚀\n\
  ❯ Produkcja (żółć)\n\
    Staging\n\
  ↑/↓ to navigate · Enter to confirm · Esc to cancel\n";
        assert!(matches!(
            detect_blocked_window(polish_menu),
            Some(BlockedWindow::Other { .. })
        ));

        // Ordinary prose mentioning menu shortcuts without a selection mark must NOT count.
        let ordinary_prose = "\
You can press ↑/↓ to navigate · space to toggle · esc to cancel when the dialog appears.\n";
        assert_eq!(detect_blocked_window(ordinary_prose), None);
    }

    /// The offer at the end of a turn, with its footer and the selection on option `selected`.
    fn offer(selected: usize) -> String {
        let options: String = CLAUDE_AUTO_MODE_OFFER
            .iter()
            .enumerate()
            .map(|(at, option)| format!("  {} {option}\n", if at + 1 == selected { "❯" } else { " " }))
            .collect();
        format!(
            "● Done.\n\n{RULE}\n  {CLAUDE_AUTO_MODE_SETUP_TITLE}\n\n  Auto mode works better when it knows your environment. Takes about a minute.\n\n{options}\n  Enter to confirm · Esc to cancel\n"
        )
    }

    #[test]
    fn the_offer_at_the_end_of_a_turn_is_known_by_its_title_its_options_and_its_footer() {
        for selected in 1..=3 {
            let screen = offer(selected);
            assert_eq!(detect_blocked_window(&screen), Some(BlockedWindow::ClaudeAutoModeSetup), "{screen}");
            assert_eq!(blocking_window(&screen), Some(BlockedWindow::ClaudeAutoModeSetup), "{screen}");
        }
        let known = offer(1);
        assert_eq!(
            detect_blocked_window(&known.replace("Don't", "Don’t")),
            Some(BlockedWindow::ClaudeAutoModeSetup)
        );
        // Anything else about it, and it is a window like every other, which is never closed from here.
        let others = [
            known.replace("your environment?", "your projects?"),
            known.replace("2. Not now", "2. No"),
            known.replace("    3. Don't show again\n", ""),
            known.replace("3. Don't show again\n", "3. Don't show again\n    4. Sign in\n"),
            known.replace("Enter to confirm · Esc to cancel", "Enter to confirm · Esc to go back"),
            known.replace("\n  Enter to confirm · Esc to cancel\n", ""),
            // A permission prompt whose command quotes the title, alone or with all of its options.
            format!("{RULE}\n  Bash command\n\n  {CLAUDE_AUTO_MODE_SETUP_TITLE}\n\n  Do you want to proceed?\n  ❯ 1. Yes\n    2. No\n\n  Enter to confirm · Esc to cancel\n"),
            format!("{RULE}\n  Bash command\n\n  {CLAUDE_AUTO_MODE_SETUP_TITLE}\n  1. Yes\n  2. Not now\n  3. Don't show again\n\n  Do you want to proceed?\n  ❯ 1. Yes\n    2. No\n\n  Enter to confirm · Esc to cancel\n"),
        ];
        for screen in &others {
            assert!(matches!(blocking_window(screen), Some(BlockedWindow::Other { .. })), "{screen}");
        }
        // Quoted in an answer above the message box it is no window at all.
        assert_eq!(blocking_window(&format!("{known}\n{RULE}\n❯ \n{RULE}\n  ? for shortcuts\n")), None);
    }

    #[test]
    fn a_window_is_named_by_its_own_question() {
        let named = |screen: &str| blocking_window(screen).and_then(|window| window.question().map(str::to_owned));
        assert_eq!(named(&offer(1)).as_deref(), Some(CLAUDE_AUTO_MODE_SETUP_TITLE));
        // Without its footer it is another window, with the same question.
        assert_eq!(named(SETUP_OFFER).as_deref(), Some(CLAUDE_AUTO_MODE_SETUP_TITLE));
        for (screen, question) in [
            (format!("{RULE}\n  Bash command\n\n  rm -rf build\n\n  Do you want to proceed?\n  ❯ 1. Yes\n    2. No\n\n  Esc to cancel · Tab to amend\n"), "Do you want to proceed?"),
            (format!("{RULE}\n Which database?\n   1. Postgres\n ❯ 2. SQLite\n{RULE}\n Enter to select · ↑/↓ to navigate · Esc to cancel\n"), "Which database?"),
            (format!("{RULE}\n  Select login method\n  ❯ Claude account\n  ↑/↓ to navigate · Enter to select · Esc to cancel\n"), "Select login method"),
            ("╭──────────────╮\n│ Trust folder?│\n│ ❯ 1. Yes     │\n│   2. No      │\n╰──────────────╯\n".to_owned(), "Trust folder?"),
        ] {
            assert_eq!(named(&screen).as_deref(), Some(question), "{screen}");
        }
        // No border above it: the line there can be the chat's.
        assert_eq!(named("● All tests pass.\n› 1. Yes, continue\n  2. No, quit\n\n  Press enter to continue\n"), None);
        // One bounded line without a secret.
        let secret = format!("ghp_{}", "a1B2".repeat(9));
        let ask = |words: &str| named(&format!("{RULE}\n  {words}\n  ❯ 1. Yes\n    2. No\n  Enter to confirm · Esc to cancel\n")).unwrap();
        assert!(!ask(&format!("Send {secret} there?")).contains(&secret));
        assert!(ask(&format!("{}?", "long ".repeat(100))).chars().count() <= QUESTION_CHARS + 1);
        for window in [BlockedWindow::Unrecognised, BlockedWindow::Unreadable] {
            assert_eq!(window.question(), None);
        }
    }

    /// After Escape Claude Code's box can hold a grey suggestion. The screen has no colours, so it reads like a
    /// draft (`OtherInput`), and the box is back all the same.
    #[tokio::test]
    async fn a_grey_suggestion_in_the_box_after_escape_is_no_failure() {
        let window = offer(1);
        for held in ["", "Try \"fix lint errors\"", "run the tests and commit"] {
            let after = format!("● Done.\n\n{RULE}\n❯ {held}\n{RULE}\n  ? for shortcuts\n");
            let expected = if held.is_empty() { ComposerInput::Empty } else { ComposerInput::OtherInput };
            assert_eq!(composer_input(&after, ""), Some(expected), "{held}");
            let (result, calls) = scripted_send(
                vec![
                    ("terminal.read", json!({"text": window, "complete": true})),
                    ("hello", hello(true)),
                    ("terminal.get", terminal("idle", 3)),
                    ("terminal.read", json!({"text": window, "complete": true})),
                    ("terminal.keys", json!({"status": "idle", "turn": 3})),
                    ("terminal.get", terminal("idle", 3)),
                    ("terminal.read", json!({"text": after, "complete": true})),
                    ("terminal.send", json!({"status": "working", "started": true, "turn": 3})),
                ],
                Duration::ZERO,
                |_| true,
            )
            .await;
            let delivery = result.unwrap();
            assert_eq!((delivery.started, delivery.blocked_before_send), (Some(true), false), "{held}");
            let keys: Vec<_> = calls.iter().filter(|c| c["method"] == "terminal.keys").collect();
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0]["params"]["keys"], json!(["esc"]), "never Yes, never the lasting option");
        }
    }

    /// The offer opened under a message that was already typed. Escape closes it. Over words that can be a draft
    /// nothing is pasted a second time, and nobody is told of a window that is closed.
    #[tokio::test]
    async fn a_box_with_other_words_after_escape_gets_no_second_paste_and_is_no_window() {
        let window = offer(1);
        let after = format!("{RULE}\n❯ run the tests and commit\n{RULE}\n  ? for shortcuts\n");
        let (delivery, calls) = terminal_send(Some(false), vec![
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text": window})),
            ("hello", hello(true)),
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text": window, "complete": true})),
            ("terminal.keys", json!({"status": "idle", "turn": 3})),
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text": after})),
        ]).await;
        assert_eq!(delivery.started, Some(false));
        assert_eq!(delivery.blocked_window, None);
        let keys: Vec<_> = calls.iter().filter(|c| c["method"] == "terminal.keys").collect();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["params"]["keys"], json!(["esc"]));
        assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.send").count(), 1);
    }

    #[tokio::test]
    async fn auto_mode_setup_gets_one_escape_and_one_resend_when_empty_composer_returns() {
        let empty_claude = "\
────────────────────────────────────────\n\
❯ \n\
────────────────────────────────────────\n\
  ? for shortcuts\n";
        let (delivery, calls) = terminal_send(Some(false), vec![
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN})),
            ("hello", hello(true)),
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN, "complete": true})),
            ("terminal.keys", json!({"status": "idle", "turn": 3})),
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text": empty_claude})),
            ("terminal.send", json!({"status": "working", "started": true, "turn": 3})),
        ]).await;
        assert_eq!(delivery.started, Some(true));
        assert!(delivery.blocked_window.is_none());
        let key_calls: Vec<_> = calls.iter().filter(|c| c["method"] == "terminal.keys").collect();
        assert_eq!(key_calls.len(), 1);
        assert_eq!(key_calls[0]["params"]["keys"], json!(["esc"]));
        assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.send").count(), 2);
        assert_eq!(calls[10]["params"]["if"], "idle");
    }

    #[tokio::test]
    async fn auto_mode_setup_respects_allow_write_and_never_resends_if_window_stays() {
        // Vetoed by allow_write -> no Escape, no second paste, blocked_window reported.
        let (delivery, calls) = terminal_send_with_policy(
            Some(false),
            vec![
                ("terminal.get", terminal("idle", 3)),
                ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN})),
                ("hello", hello(true)),
                ("terminal.get", terminal("idle", 3)),
            ],
            Duration::ZERO,
            |_| false,
        )
        .await;
        assert_eq!(delivery.started, Some(false));
        assert_eq!(delivery.blocked_window, Some(BlockedWindow::ClaudeAutoModeSetup));
        assert!(calls.iter().all(|c| c["method"] != "terminal.keys"));
        assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.send").count(), 1);

        // Escape sent once, but screen still shows the settings window -> NO second Escape, NO resend.
        let (delivery, calls) = terminal_send(Some(false), vec![
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN})),
            ("hello", hello(true)),
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN, "complete": true})),
            ("terminal.keys", json!({"status": "idle", "turn": 3})),
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN})),
        ]).await;
        assert_eq!(delivery.started, Some(false));
        assert_eq!(delivery.blocked_window, Some(BlockedWindow::ClaudeAutoModeSetup));
        assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.keys").count(), 1);
        assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.send").count(), 1);
    }

    #[tokio::test]
    async fn permission_trust_login_and_unknown_windows_are_never_closed_or_answered() {
        for screen in [
            "────────────────────────────────────────\n  Do you want to proceed?\n  ❯ 1. Yes\n    2. No\n  Enter to confirm · Esc to cancel\n",
            "────────────────────────────────────────\n  Do you trust the files in this folder?\n  ❯ 1. Yes, proceed\n  Enter to confirm · Esc to cancel\n",
            "────────────────────────────────────────\n  Select login method\n  ❯ Claude account\n  ↑/↓ to navigate · Enter to select · Esc to cancel\n",
            "────────────────────────────────────────\n  Unknown settings dialog\n  ❯ Option A  on\n  ↑/↓ to navigate · space to toggle · esc to cancel\n",
        ] {
            let (delivery, calls) = terminal_send(Some(false), vec![
                ("terminal.get", terminal("idle", 3)),
                ("terminal.read", json!({"text": screen})),
            ]).await;
            assert_eq!(delivery.started, Some(false));
            assert!(matches!(delivery.blocked_window, Some(BlockedWindow::Other { .. })), "{screen}");
            assert!(calls.iter().all(|c| c["method"] != "terminal.keys"), "must never send keys to {screen}");
            assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.send").count(), 1);
        }
    }

    #[tokio::test]
    async fn precheck_blocks_permission_and_unknown_windows_with_zero_send_and_zero_keys() {
        for screen in [
            "────────────────────────────────────────\n  Do you want to proceed?\n  ❯ 1. Yes\n    2. No\n  Enter to confirm · Esc to cancel\n",
            "────────────────────────────────────────\n  Wybierz opcję wdrożenia 🚀\n  ❯ Produkcja (żółć)\n    Staging\n  ↑/↓ to navigate · space to toggle · esc to cancel\n",
        ] {
            let (result, calls) = scripted_send(
                vec![("terminal.read", json!({"text": screen, "complete": true}))],
                Duration::ZERO,
                |_| true,
            )
            .await;
            let delivery = result.unwrap();
            assert_eq!(delivery.started, Some(false));
            assert!(delivery.blocked_before_send);
            assert!(matches!(delivery.blocked_window, Some(BlockedWindow::Other { .. })), "{screen}");
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0]["method"], "terminal.read");
            assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.send").count(), 0);
            assert_eq!(calls.iter().filter(|c| c["method"] == "terminal.keys").count(), 0);
        }
    }

    #[tokio::test]
    async fn precheck_auto_mode_window_gets_one_escape_then_one_send_or_zero_if_stuck() {
        let empty_claude = "────────────────────────────────────────\n❯ \n────────────────────────────────────────\n  ? for shortcuts\n";
        let (result, calls) = scripted_send(
            vec![
                ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN, "complete": true})),
                ("hello", hello(true)),
                ("terminal.get", terminal("idle", 3)),
                ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN, "complete": true})),
                ("terminal.keys", json!({"status": "idle", "turn": 3})),
                ("terminal.get", terminal("idle", 3)),
                ("terminal.read", json!({"text": empty_claude, "complete": true})),
                ("terminal.send", json!({"status": "working", "started": true, "turn": 3})),
            ],
            Duration::ZERO,
            |_| true,
        )
        .await;
        let delivery = result.unwrap();
        assert_eq!(delivery.started, Some(true));
        assert!(delivery.blocked_window.is_none());
        assert!(!delivery.blocked_before_send);
        let key_calls: Vec<_> = calls.iter().filter(|c| c["method"] == "terminal.keys").collect();
        assert_eq!(key_calls.len(), 1);
        assert_eq!(key_calls[0]["params"]["keys"], json!(["esc"]));
        let send_calls: Vec<_> = calls.iter().filter(|c| c["method"] == "terminal.send").collect();
        assert_eq!(send_calls.len(), 1);
        assert_eq!(send_calls[0]["params"]["if"], "idle");

        // Escape does not close the window -> 1 Escape, 0 terminal.send.
        let (stuck, stuck_calls) = scripted_send(
            vec![
                ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN, "complete": true})),
                ("hello", hello(true)),
                ("terminal.get", terminal("idle", 3)),
                ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN, "complete": true})),
                ("terminal.keys", json!({"status": "idle", "turn": 3})),
                ("terminal.get", terminal("idle", 3)),
                ("terminal.read", json!({"text": AUTO_MODE_SETUP_SCREEN, "complete": true})),
            ],
            Duration::ZERO,
            |_| true,
        )
        .await;
        let stuck = stuck.unwrap();
        assert_eq!(stuck.started, Some(false));
        assert_eq!(stuck.blocked_window, Some(BlockedWindow::ClaudeAutoModeSetup));
        assert!(stuck.blocked_before_send);
        assert_eq!(stuck_calls.iter().filter(|c| c["method"] == "terminal.keys").count(), 1);
        assert_eq!(stuck_calls.iter().filter(|c| c["method"] == "terminal.send").count(), 0);
    }

    #[tokio::test]
    async fn an_unreadable_screen_holds_and_opencode_needs_no_look() {
        // Nothing is known about a screen that cannot be read, so nothing is typed.
        for read_reply in [
            json!({"error": {"message": "read failed", "data": {"kind": "unavailable"}}}),
            json!({"text": AUTO_MODE_SETUP_SCREEN, "complete": false}),
        ] {
            let looks = vec![("terminal.read", read_reply); LOOKS.len()];
            let (result, calls) = scripted_send(looks, Duration::ZERO, |_| true).await;
            let delivery = result.unwrap();
            assert!(delivery.blocked_before_send);
            assert_eq!(delivery.blocked_window, Some(BlockedWindow::Unreadable));
            assert_eq!(typed(&calls), 0);
        }

        // OpenCode API terminal skips pre-send terminal.read completely.
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(connections.recv().await.unwrap());
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["method"], "terminal.send");
            let reply = json!({"jsonrpc":"2.0","id":req["id"],"result":{"status":"working","started":true,"turn":3}});
            stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
        });
        let mut opencode_val = terminal("idle", 3);
        opencode_val["labels"]["swarmhub.workspace"] = json!("agent");
        opencode_val["labels"]["swarmhub.launch"] = json!("launch-opencode");
        opencode_val["labels"]["swarmhub.direct-template"] = json!("opencode");
        let opencode_agent: Terminal = serde_json::from_value(opencode_val).unwrap();
        assert!(opencode_agent.uses_opencode_api());
        let sent = CONNECTIONS
            .scope(connect, Core(PathBuf::new()).send_terminal(&opencode_agent, PROMPT, None))
            .await
            .unwrap();
        assert_eq!(sent.delivery.started, Some(true));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn send_reviewed_looks_first_in_every_state() {
        let role = crate::bot_agent_settings::ReviewedRole {
            bot: "bot-1".into(),
            core: "core-1".into(),
            template: "reviewed".into(),
            program: "claude".into(),
            command_sha256: "a".repeat(64),
        };
        let permission = "────────────────────────────────────────\n  Do you want to proceed?\n  ❯ 1. Yes\n    2. No\n  Enter to confirm · Esc to cancel\n";
        // Idle reviewed terminal with permission window: 1 terminal.read, 0 REVIEWED_SEND, 0 terminal.keys.
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let server = tokio::spawn(async move {
            let mut methods = Vec::new();
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                methods.push(req["method"].as_str().unwrap().to_owned());
                let result = match req["method"].as_str().unwrap() {
                    "terminal.read" => json!({"text": permission, "complete": true}),
                    other => panic!("unexpected RPC on blocked reviewed idle session: {other}"),
                };
                let reply = json!({"jsonrpc":"2.0","id":req["id"],"result":result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            methods
        });
        let mut idle_val = terminal("idle", 3);
        idle_val["labels"]["swarmhub.launch"] = json!("launch-reviewed");
        let idle_agent: Terminal = serde_json::from_value(idle_val).unwrap();
        let delivery = CONNECTIONS
            .scope(connect, Core(PathBuf::new()).send_reviewed(&role, &idle_agent, PROMPT, Some("idle")))
            .await
            .unwrap();
        assert_eq!(delivery.started, Some(false));
        assert!(delivery.blocked_before_send);
        assert!(matches!(delivery.blocked_window, Some(BlockedWindow::Other { .. })));
        assert_eq!(server.await.unwrap(), vec!["terminal.read".to_owned()]);

        // Working reviewed steer (`state = Some("working")`): one look, then the steer.
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(connections.recv().await.unwrap());
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["method"], "terminal.read");
            let reply = json!({"jsonrpc":"2.0","id":req["id"],"result":{"text":">\n","complete":true}});
            stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            let mut stream = BufReader::new(connections.recv().await.unwrap());
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["method"], REVIEWED_SEND);
            let reply = json!({"jsonrpc":"2.0","id":req["id"],"result":{"accepted":true,"status":"working","started":true,"turn":3}});
            stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
        });
        let mut working_val = terminal("working", 3);
        working_val["labels"]["swarmhub.launch"] = json!("launch-reviewed");
        let working_agent: Terminal = serde_json::from_value(working_val).unwrap();
        let delivery = CONNECTIONS
            .scope(connect, Core(PathBuf::new()).send_reviewed(&role, &working_agent, PROMPT, Some("working")))
            .await
            .unwrap();
        assert_eq!(delivery.started, Some(true));
        assert!(delivery.blocked_window.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_visible_prompt_is_left_in_place_if_core_has_no_keys_method() {
        let (delivery, _) = terminal_send(Some(false), vec![
            ("terminal.get", terminal("idle", 3)),
            ("terminal.read", json!({"text":PROMPT})),
            ("hello", hello(false)),
        ]).await;
        assert_eq!(delivery.started, Some(false));
    }

    #[tokio::test]
    async fn an_unreadable_screen_does_not_justify_a_second_write() {
        for screen in [
            Value::Null,
            json!({"text":">","complete":false}),
            json!({"text":"\n  \n"}),
            json!({"text":"No composer visible\n"}),
            json!({"text":">\nUnrecognized content below the prompt\n"}),
        ] {
            let (delivery, _) = terminal_send(Some(false), vec![
                ("terminal.get", terminal("idle", 3)),
                ("terminal.read", screen),
            ]).await;
            assert_eq!(delivery.started, Some(false));
        }
    }

    #[test]
    fn accepts_the_addresses_core_assigns_after_the_first_nineteen() {
        for address in [
            "t1", "t9", "t10", "t19", "t1b", "t1z", "t9z", "t100", "t3fk",
        ] {
            assert!(local_address(address), "{address}");
        }
        // Vowels and `l` are never id symbols; a leading zero or a remote prefix is not local.
        for address in [
            "", "t", "t0", "t01", "t1a", "t1l", "t1B", "x1", "box/t1", "t1 ",
        ] {
            assert!(!local_address(address), "{address}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pinned_non_codex_review_launch_hydrates_template_and_delivers_on_idle() {
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        let command = format!("{} run-antigravity", exe.display());
        let program = crate::helpers::ReviewProgram::bind(
            &command,
            crate::runtimes::ModelAgent::Antigravity,
        )
        .unwrap();
        let launched_params = std::sync::Arc::new(std::sync::Mutex::new(None::<Value>));
        let launched_params_srv = launched_params.clone();
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let sent_srv = sent.clone();
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let server = tokio::spawn(async move {
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let result = match req["method"].as_str().unwrap() {
                    "terminal.list" => json!({"terminals": []}),
                    "terminal.run" => {
                        *launched_params_srv.lock().unwrap() = Some(req["params"].clone());
                        let argv = req["params"]["argv"].as_array().unwrap();
                        let pinned = Path::new(argv[0].as_str().unwrap());
                        assert!(pinned.is_file());
                        assert_eq!(argv[1], "run-antigravity");
                        assert_eq!(argv[2], crate::helpers::REVIEW_PUBLISHER);
                        assert_eq!(argv[3], req["params"]["env"]["SWARMHUB_PUBLISHER"]);
                        assert_eq!(req["params"]["labels"][REVIEW_TEMPLATE], "swarmhub-antigravity");
                        json!({
                            "address": "t9",
                            "created_ms": 55,
                            "name": "review-1-t1",
                            "state": "live",
                            "template": null,
                            "status": {"state": "starting", "app": "antigravity"},
                            "labels": req["params"]["labels"].clone(),
                            "first_message": null
                        })
                    }
                    "terminal.get" => {
                        let labels =
                            launched_params_srv.lock().unwrap().as_ref().unwrap()["labels"].clone();
                        json!({
                            "address": "t9",
                            "created_ms": 55,
                            "name": "review-1-t1",
                            "state": "live",
                            "template": null,
                            "status": {"state": "idle", "app": "antigravity"},
                            "labels": labels
                        })
                    }
                    "terminal.read" => json!({"text": ">\n", "complete": true}),
                    "terminal.send" => {
                        sent_srv.lock().unwrap().push(req["params"].clone());
                        json!({"status": "working", "started": true, "turn": 1})
                    }
                    other => panic!("unexpected mock core method: {other}"),
                };
                let reply = json!({"jsonrpc": "2.0", "id": req["id"], "result": result});
                stream
                    .get_mut()
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let terminal = CONNECTIONS
            .scope(
                connect,
                Core(PathBuf::new()).launch(
                    "review-1-t1".into(),
                    LaunchSource::Review(
                        "swarmhub-antigravity".into(),
                        program,
                        Some("Review the sanitized diff.".into()),
                    ),
                    LaunchEnv {
                        key: "review-key-1",
                        auto_mode: false,
                        review_every_tool: false,
                        journal: "/tmp/journal.db",
                        approval_socket: "",
                        vault_session: None,
                        model: None,
                        effort: None,
                        results: None,
                        opencode_first_task: None,
                        workspace: None,
                        helper: None,
                    },
                ),
            )
            .await
            .unwrap();
        server.abort();
        assert_eq!(terminal.template.as_deref(), Some("swarmhub-antigravity"));
        assert!(terminal.first_message.as_ref().is_some_and(|m| m.sent));
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["if"], "idle");
        assert_eq!(sent[0]["text"], "Review the sanitized diff.");
        let pinned_path = launched_params.lock().unwrap().as_ref().unwrap()["argv"][0]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(!Path::new(&pinned_path).exists());
    }

    #[test]
    fn hydrate_template_supports_legacy_astra_label_for_pinned_codex_reviews() {
        let make = |labels: Value| {
            let mut t: Terminal = serde_json::from_value(json!({
                "address": "t9",
                "created_ms": 55,
                "name": "review-1-t1",
                "state": "live",
                "template": null,
                "labels": labels
            }))
            .unwrap();
            t.hydrate_template();
            t
        };

        for legacy in ["codex", "swarmhub-codex"] {
            let t = make(json!({
                LABEL: LABEL_VALUE,
                LAUNCH_LABEL: "legacy-key",
                LEGACY_REVIEW_TEMPLATE: legacy
            }));
            assert_eq!(t.template.as_deref(), Some(legacy));
            assert!(t.managed());
        }

        // New review label takes precedence over the legacy fallback.
        let both = make(json!({
            LABEL: LABEL_VALUE,
            LAUNCH_LABEL: "both-key",
            REVIEW_TEMPLATE: "swarmhub-claude",
            LEGACY_REVIEW_TEMPLATE: "swarmhub-codex"
        }));
        assert_eq!(both.template.as_deref(), Some("swarmhub-claude"));

        // Non-Codex legacy values or missing workspace/launch labels must not hydrate.
        let non_codex = make(json!({
            LABEL: LABEL_VALUE,
            LAUNCH_LABEL: "bad-key",
            LEGACY_REVIEW_TEMPLATE: "swarmhub-claude"
        }));
        assert_eq!(non_codex.template, None);

        let unowned = make(json!({
            LAUNCH_LABEL: "unowned-key",
            LEGACY_REVIEW_TEMPLATE: "swarmhub-codex"
        }));
        assert_eq!(unowned.template, None);

        let no_launch = make(json!({
            LABEL: LABEL_VALUE,
            LEGACY_REVIEW_TEMPLATE: "swarmhub-codex"
        }));
        assert_eq!(no_launch.template, None);
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_review_helper_recovers_from_transient_auth_block_and_delivers() {
        let mut initial = terminal("blocked", 0);
        initial["status"]["kind"] = json!("auth");
        initial["status"]["app"] = json!("antigravity");
        let mut agent: Terminal = serde_json::from_value(initial.clone()).unwrap();
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let server = tokio::spawn(async move {
            let mut gets = 0usize;
            let mut sends = 0usize;
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let result = match req["method"].as_str().unwrap() {
                    "terminal.get" => {
                        gets += 1;
                        let mut snapshot = initial.clone();
                        // Stay blocked/auth for 2 polls (~500ms), transition to starting,
                        // blip blocked/auth once more (verifying the grace timer resets),
                        // then settle to idle.
                        snapshot["status"] = match gets {
                            1..=2 | 4 => json!({"state": "blocked", "kind": "auth", "app": "antigravity"}),
                            3 => json!({"state": "starting", "app": "antigravity"}),
                            _ => json!({"state": "idle", "app": "antigravity"}),
                        };
                        snapshot
                    }
                    "terminal.read" => json!({"text": ">\n", "complete": true}),
                    "terminal.send" => {
                        sends += 1;
                        assert_eq!(req["params"]["if"], "idle");
                        assert_eq!(req["params"]["text"], PROMPT);
                        json!({"status": "working", "started": true, "turn": 1})
                    }
                    other => panic!("unexpected RPC {other}"),
                };
                let reply = json!({"jsonrpc": "2.0", "id": req["id"], "result": result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            (gets, sends)
        });
        CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_review_helper(&mut agent, PROMPT)).await;
        let (gets, sends) = server.await.unwrap();
        assert_eq!(gets, 5);
        assert_eq!(sends, 1);
        let msg = agent.first_message.as_ref().unwrap();
        assert!(msg.sent);
        assert_eq!(msg.reason, None);
    }

    const AGY_1_6_5_NOTICE: &str = "\
┃ Introducing Gemini Helium\n\
┃ The next evolution of Gemini models for efficient, fast tasks.\n\
┃ esc to dismiss\n\
────────────────────────────────────────────────────────────────────────────────\n\
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini Neon · high\n";
    const AGY_READY: &str = "\
────────────────────────────────────────────────────────────────────────────────\n\
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini Neon · high\n";

    /// The whole screen of a review helper that Core already counted one turn for, before anything was typed.
    const AGY_1_6_5_WELCOME: &str = "      ▄▀▀▄        Antigravity CLI 1.6.5\n     ▀▀▀▀▀▀       person@example.com (Google AI Ultra)\n    ▀▀▀▀▀▀▀▀      Gemini Neon (High)\n   ▄▀▀    ▀▀▄     ~/.local/state/swarmhub-herdr/reviews/review-f611643d2be02891d7c9593ecca1a2cb\n  ▄▀▀      ▀▀▄\n\n\n";

    /// Runs the first delivery against a scripted CLI. `screen` gets the number of reads, key presses and sends
    /// so far, `start` says whether the n-th send starts a turn, `state_on_get` is what Core reports after the
    /// launch. Returns the receipt, the keys pressed and the number of sends.
    async fn review_delivery(
        screen: impl Fn(usize, usize, usize) -> String + Send + 'static,
        start: impl Fn(usize) -> bool + Send + 'static,
        state_on_get: &'static str,
    ) -> (Option<FirstMessage>, Vec<Value>, usize) {
        review_delivery_after(0, screen, start, state_on_get).await
    }

    /// The same, when Core counted `turn` turns before the delivery.
    async fn review_delivery_after(
        turn: u64,
        screen: impl Fn(usize, usize, usize) -> String + Send + 'static,
        start: impl Fn(usize) -> bool + Send + 'static,
        state_on_get: &'static str,
    ) -> (Option<FirstMessage>, Vec<Value>, usize) {
        let mut initial = terminal("idle", turn);
        initial["status"]["app"] = json!("antigravity");
        let mut agent: Terminal = serde_json::from_value(initial.clone()).unwrap();
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let server = tokio::spawn(async move {
            let (mut reads, mut sends) = (0usize, 0usize);
            let mut keys = Vec::new();
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let result = match req["method"].as_str().unwrap() {
                    "terminal.get" => {
                        let mut snapshot = initial.clone();
                        snapshot["status"]["state"] = json!(state_on_get);
                        snapshot
                    }
                    "terminal.read" => {
                        reads += 1;
                        json!({"text": screen(reads, keys.len(), sends), "complete": true})
                    }
                    "terminal.keys" => {
                        keys.push(req["params"]["keys"].clone());
                        json!({})
                    }
                    "terminal.send" => {
                        sends += 1;
                        assert_eq!(req["params"]["if"], "idle");
                        assert_eq!(req["params"]["text"], PROMPT);
                        if start(sends) {
                            json!({"status": "working", "started": true, "turn": turn + 1})
                        } else {
                            json!({"status": "idle", "started": false, "turn": turn})
                        }
                    }
                    _ => hello(true),
                };
                let reply = json!({"jsonrpc": "2.0", "id": req["id"], "result": result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            (keys, sends)
        });
        CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_review_helper(&mut agent, PROMPT)).await;
        let (keys, sends) = server.await.unwrap();
        (agent.first_message, keys, sends)
    }

    #[tokio::test]
    async fn deliver_review_helper_closes_startup_notices_before_typing() {
        for notices in [1, 2] {
            let (receipt, keys, sends) = review_delivery(
                move |_, escapes, _| (if escapes < notices { AGY_1_6_5_NOTICE } else { AGY_READY }).to_owned(),
                |_| true,
                "idle",
            )
            .await;
            assert!(receipt.unwrap().sent);
            assert_eq!(keys, vec![json!(["esc"]); notices]);
            assert_eq!(sends, 1);
        }
    }

    #[tokio::test]
    async fn deliver_review_helper_delivers_when_the_startup_was_counted_as_a_turn() {
        // The CLI reported working while it loaded: idle, turn 1, nothing typed, the notice open.
        let (receipt, keys, sends) = review_delivery_after(
            1,
            |_, escapes, _| format!("{AGY_1_6_5_WELCOME}{}", if escapes == 0 { AGY_1_6_5_NOTICE } else { AGY_READY }),
            |_| true,
            "idle",
        )
        .await;
        assert!(receipt.unwrap().sent);
        assert_eq!(keys, vec![json!(["esc"])]);
        assert_eq!(sends, 1);

        // The same start, with the welcome screen not drawn at the first looks.
        let (receipt, keys, sends) = review_delivery_after(
            1,
            |reads, _, _| if reads <= 2 { String::new() } else { format!("{AGY_1_6_5_WELCOME}{AGY_READY}") },
            |_| true,
            "idle",
        )
        .await;
        assert!(receipt.unwrap().sent);
        assert!(keys.is_empty());
        assert_eq!(sends, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_review_helper_types_nothing_after_a_turn_that_ran() {
        for above in ["", "> hello\n\n  Hi there.\n\n"] {
            let (receipt, keys, sends) = review_delivery_after(
                1,
                move |_, _, _| {
                    let header = if above.is_empty() { "" } else { AGY_1_6_5_WELCOME };
                    format!("{header}{above}{AGY_1_6_5_NOTICE}")
                },
                |_| true,
                "idle",
            )
            .await;
            assert!(receipt.is_none());
            assert!(keys.is_empty());
            assert_eq!(sends, 0);
        }
    }

    #[tokio::test]
    async fn deliver_review_helper_recovers_a_paste_swallowed_by_a_late_notice() {
        let (receipt, keys, sends) = review_delivery(
            |_, escapes, sends| (if sends == 1 && escapes == 0 { AGY_1_6_5_NOTICE } else { AGY_READY }).to_owned(),
            |send| send == 2,
            "idle",
        )
        .await;
        assert!(receipt.unwrap().sent);
        assert_eq!(keys, vec![json!(["esc"])]);
        assert_eq!(sends, 2);
    }

    #[tokio::test]
    async fn deliver_review_helper_waits_for_the_message_box_to_be_drawn() {
        // Core says idle, but the first frames hold only the announcement.
        let (receipt, keys, sends) = review_delivery(
            |reads, _, _| (if reads <= 4 { "┃ Introducing Gemini Helium\n┃ esc to dismiss\n" } else { AGY_READY }).to_owned(),
            |_| true,
            "idle",
        )
        .await;
        assert!(receipt.unwrap().sent);
        assert!(keys.is_empty());
        assert_eq!(sends, 1);
    }

    #[tokio::test]
    async fn deliver_review_helper_reports_an_open_window_as_not_sent() {
        let menu = "────────────────\n  Do you want to proceed?\n  ❯ 1. Yes\n    2. No\n  Enter to confirm · Esc to cancel\n";
        let (receipt, keys, sends) = review_delivery(move |_, _, _| menu.to_owned(), |_| true, "idle").await;
        let receipt = receipt.unwrap();
        assert!(!receipt.sent);
        assert_eq!(receipt.reason.as_deref(), Some(WINDOW_OPEN));
        assert!(keys.is_empty());
        assert_eq!(sends, 0);
    }

    #[tokio::test]
    async fn startup_notice_never_gets_escape_once_a_turn_runs() {
        // The session began to work between the screen read and the key.
        let (_, keys, _) = review_delivery(|_, _, _| AGY_1_6_5_NOTICE.to_owned(), |_| true, "working").await;
        assert!(keys.is_empty());
        // The status lags, but the footer already shows a running turn.
        let running = AGY_1_6_5_NOTICE.replace("? for shortcuts", "esc to cancel  ");
        let (_, keys, _) = review_delivery(move |_, _, _| running.clone(), |_| true, "idle").await;
        assert!(keys.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_review_helper_aborts_on_persistent_auth_block_after_grace() {
        let mut initial = terminal("blocked", 0);
        initial["status"]["kind"] = json!("auth");
        initial["status"]["app"] = json!("antigravity");
        let mut agent: Terminal = serde_json::from_value(initial.clone()).unwrap();
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let server = tokio::spawn(async move {
            let mut gets = 0usize;
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let result = match req["method"].as_str().unwrap() {
                    "terminal.get" => {
                        gets += 1;
                        initial.clone()
                    }
                    "terminal.send" => panic!("must not type into an auth screen"),
                    other => panic!("unexpected RPC {other}"),
                };
                let reply = json!({"jsonrpc": "2.0", "id": req["id"], "result": result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            gets
        });
        CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_review_helper(&mut agent, PROMPT)).await;
        let gets = server.await.unwrap();
        assert!(gets >= 24, "expected ~6s of 250ms polls before aborting, got {gets}");
        let msg = agent.first_message.as_ref().unwrap();
        assert!(!msg.sent);
        assert_eq!(msg.reason.as_deref(), Some("Sign in to the agent, then retry this message."));
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_review_helper_aborts_immediately_on_non_auth_block() {
        let mut initial = terminal("blocked", 0);
        initial["status"]["kind"] = json!("prompt");
        let mut agent: Terminal = serde_json::from_value(initial).unwrap();
        let (connect, connections) = mpsc::unbounded_channel::<UnixStream>();
        drop(connections);
        CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_review_helper(&mut agent, PROMPT)).await;
        let msg = agent.first_message.as_ref().unwrap();
        assert!(!msg.sent);
        assert_eq!(msg.reason.as_deref(), Some("The helper terminal is blocked."));
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_codex_helper_tolerates_transient_auth_block_then_delivers() {
        let mut initial = terminal("blocked", 0);
        initial["template"] = json!("codex");
        initial["status"]["kind"] = json!("auth");
        initial["status"]["app"] = json!("codex");
        let mut agent: Terminal = serde_json::from_value(initial.clone()).unwrap();
        let (connect, mut connections) = mpsc::unbounded_channel::<UnixStream>();
        let server = tokio::spawn(async move {
            let mut gets = 0usize;
            let mut sends = 0usize;
            while let Some(stream) = connections.recv().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let result = match req["method"].as_str().unwrap() {
                    "terminal.get" => {
                        gets += 1;
                        let mut snapshot = initial.clone();
                        snapshot["status"] = if gets <= 2 {
                            json!({"state": "blocked", "kind": "auth", "app": "codex"})
                        } else {
                            json!({"state": "idle", "app": "codex"})
                        };
                        snapshot
                    }
                    "terminal.read" => json!({"text": CODEX_WELCOME, "complete": true}),
                    "terminal.send" => {
                        sends += 1;
                        json!({"status": "working", "started": true, "turn": 1})
                    }
                    other => panic!("unexpected RPC {other}"),
                };
                let reply = json!({"jsonrpc": "2.0", "id": req["id"], "result": result});
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            (gets, sends)
        });
        CONNECTIONS.scope(connect, Core(PathBuf::new()).deliver_codex_helper(&mut agent, PROMPT, None)).await;
        let (gets, sends) = server.await.unwrap();
        assert!(gets >= 3);
        assert_eq!(sends, 1);
        let msg = agent.first_message.as_ref().unwrap();
        assert!(msg.sent);
        assert_eq!(msg.reason, None);
    }
}

#[cfg(test)]
mod workspace_tests {
    use super::*;

    #[test]
    fn each_bot_has_a_stable_private_directory_and_existing_links_are_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let ada = "12345678-aaaa-4aaa-aaaa-123456789abc";
        let bea = "12345678-bbbb-4bbb-bbbb-123456789def";
        let first = bot_workspace_at(root.path(), Some(ada), "ada-123456").unwrap();
        let second = bot_workspace_at(root.path(), Some(bea), "bea-123456").unwrap();
        assert_ne!(first, second);
        assert_eq!(
            first,
            bot_workspace_at(root.path(), Some(ada), "renamed-123456").unwrap()
        );
        assert_eq!(
            first.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(first.join(".swarmhub-workspace").is_file());
        assert!(bot_workspace_at(root.path(), Some("../unsafe"), "ignored").is_err());

        symlink(&first, root.path().join("agent-existing")).unwrap();
        assert!(bot_workspace_at(root.path(), None, "existing").is_err());
    }

    #[test]
    fn a_crash_before_the_marker_recovers_an_empty_private_folder() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let recovered = root.path().join("agent-recover");
        let existing = root.path().join("agent-existing");
        let shared = root.path().join("agent-shared");
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700).create(&recovered).unwrap();
        builder.create(&existing).unwrap();
        std::fs::write(existing.join("user-file"), "keep").unwrap();
        builder.create(&shared).unwrap();
        // mkdir applies the runner's umask. Establish the shared-directory precondition explicitly.
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();

        let folder = bot_workspace_at(root.path(), None, "recover").unwrap();
        assert_eq!(
            std::fs::read(folder.join(".swarmhub-workspace")).unwrap(),
            b""
        );
        for name in ["existing", "shared"] {
            let folder = bot_workspace_at(root.path(), None, name).unwrap();
            assert!(!folder.join(".swarmhub-workspace").exists());
        }
    }

    #[test]
    fn status_serializes_sanitized_msg_only_for_errors() {
        let err = Status {
            state: "error".into(),
            kind: None,
            app: "antigravity".into(),
            msg: "  Network\tissue\nconnecting to server  ".into(),
        };
        let encoded = serde_json::to_value(&err).unwrap();
        assert_eq!(encoded, json!({"state": "error", "msg": "Network issue connecting to server"}));

        let working = Status {
            state: "working".into(),
            kind: None,
            app: "antigravity".into(),
            msg: "Approve plan".into(),
        };
        assert_eq!(serde_json::to_value(&working).unwrap(), json!({"state": "working"}));
    }
}

impl TerminalSend {
    pub(crate) fn confirmed() -> Self {
        Self {
            delivery: Delivery {
                status: Some("working".into()),
                started: Some(true),
                ..Delivery::default()
            },
            turn: None,
        }
    }
}

#[cfg(test)]
mod lost_answer_tests {
    use super::*;

    async fn answered(answer: &'static [u8], mutating: bool) -> Failure {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            BufReader::new(&mut socket).read_line(&mut request).await.unwrap();
            socket.write_all(answer).await.unwrap();
        });
        let result = Core(path).rpc::<Value>("terminal.get", json!({}), 5, mutating).await;
        server.await.unwrap();
        result.unwrap_err()
    }

    #[tokio::test]
    async fn a_dropped_read_is_unreachable_and_only_a_wrong_answer_is_protocol() {
        for dropped in [&b""[..], br#"{"jsonrpc":"2.0","id":1,"#] {
            assert!(matches!(answered(dropped, false).await, Failure::Unreachable));
        }
        for wrong in [&b"not json\n"[..], b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n", b"{\"jsonrpc\":\"2.0\",\"id\":1}\n"] {
            assert!(matches!(answered(wrong, false).await, Failure::Protocol));
        }
        // The message may have been typed: never "unreachable", which would send it a second time.
        for lost in [&b""[..], b"not json\n"] {
            assert!(matches!(answered(lost, true).await, Failure::Uncertain));
        }
    }

    #[tokio::test]
    async fn concurrent_agents_calls_coalesce_into_single_flight_and_sequential_calls_stay_fresh() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let first_arrived = Arc::new(tokio::sync::Notify::new());

        let accepts_srv = Arc::clone(&accepts);
        let release_srv = Arc::clone(&release);
        let arrived_srv = Arc::clone(&first_arrived);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let n = accepts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let release_srv = Arc::clone(&release_srv);
                let arrived_srv = Arc::clone(&arrived_srv);
                tokio::spawn(async move {
                    let mut req = String::new();
                    let _ = BufReader::new(&mut socket).read_line(&mut req).await;
                    if n == 1 {
                        arrived_srv.notify_one();
                        release_srv.notified().await;
                    }
                    let reply = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"terminals\":[]}}}}\n");
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });

        let core = Core(path);
        let c1 = core.clone();
        let c2 = core.clone();
        let c3 = core.clone();

        let t1 = tokio::spawn(async move { c1.agents().await });
        first_arrived.notified().await;
        // A short-timeout waiter (like active_counts_fast) dropping early must not cancel the flight.
        let timed_out = timeout(Duration::from_millis(30), core.agents()).await;
        assert!(timed_out.is_err());

        let t2 = tokio::spawn(async move { c2.agents().await });
        let t3 = tokio::spawn(async move { c3.agents().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        release.notify_one();

        assert!(t1.await.unwrap().is_ok());
        assert!(t2.await.unwrap().is_ok());
        assert!(t3.await.unwrap().is_ok());
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "all concurrent agents() callers must share one terminal.list RPC"
        );

        // Sequential call after the flight completes must issue a fresh RPC.
        assert!(core.agents().await.is_ok());
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "sequential agents() call must not return a stale cached result"
        );

        server.abort();
    }

    #[tokio::test]
    async fn single_flight_cleans_up_on_core_error_and_recovers() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core-err.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let server = tokio::spawn(async move {
            for round in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let mut req = String::new();
                let _ = BufReader::new(&mut socket).read_line(&mut req).await;
                if round == 0 {
                    // Close without replying -> Failure::Unreachable.
                    drop(socket);
                } else {
                    let _ = socket
                        .write_all(br#"{"jsonrpc":"2.0","id":1,"result":{"terminals":[]}}"#)
                        .await;
                    let _ = socket.write_all(b"\n").await;
                }
            }
        });

        let core = Core(path);
        assert!(matches!(core.agents().await, Err(Failure::Unreachable)));
        assert!(core.agents().await.is_ok());
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        server.await.unwrap();
    }
}
