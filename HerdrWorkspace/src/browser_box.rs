//! The per-bot browser box: a sealed container with a real browser, reached only through a door.
//! This file holds the per-server setting and the shared secrets; `runtime` talks to the container CLI.

mod cleanup;
pub(crate) mod card_fill;
pub(crate) mod card_guard;
mod docker_transport;
pub(crate) mod install;
pub(crate) mod own_docker;
pub(crate) mod chrome;
pub(crate) mod keys;
pub(crate) mod relay;
mod routes;
pub(crate) mod runtime;
mod secrets;
mod setup;
pub(crate) mod vault_capture;
pub(crate) mod vault_fill;
pub(crate) mod watch;

pub(crate) use routes::known;
pub(crate) use setup::{RootfulApproval, disable, rest, set_lan, status as setup_status, stop_all};

use crate::Workspace;
use ring::rand::{SecureRandom, SystemRandom};
use runtime::{Kind, Runtime};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs, io,
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::Instant,
};

/// The image the box and door run, pinned by digest in release builds (see build.rs).
pub(crate) const IMAGE: &str = env!("SWARMHUB_BROWSER_IMAGE");

const SETTINGS_FILE: &str = "browser-box.json";

/// The secrets shared by the door and the box, made fresh for every start.
/// `view_h264` and `control_h264` are optional for backward compatibility when reattaching
/// to an older running door started before H.264 streaming was added.
#[derive(Clone)]
pub(crate) struct Secrets {
    pub view: String,
    pub control: String,
    pub tool: String,
    pub view_h264: Option<String>,
    pub control_h264: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum StreamProtocol {
    #[default]
    Vnc,
    H264,
}

pub(crate) fn h264_enabled_from(value: Option<&str>) -> bool {
    value != Some("0")
}

pub(crate) fn h264_enabled() -> bool {
    h264_enabled_from(std::env::var("SWARMHUB_BROWSER_H264").ok().as_deref())
}

pub(crate) fn advertised_streams_from(value: Option<&str>) -> &'static [&'static str] {
    if h264_enabled_from(value) {
        &["vnc", "h264"]
    } else {
        &["vnc"]
    }
}

pub(crate) fn advertised_streams() -> &'static [&'static str] {
    advertised_streams_from(std::env::var("SWARMHUB_BROWSER_H264").ok().as_deref())
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub(crate) struct Settings {
    pub enabled: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub allow_lan_endpoints: String,
    /// A disable invalidates outstanding Chrome invitations, including across CLI and bridge processes.
    #[serde(skip_serializing_if = "zero_revision")]
    pub(crate) pairing_revision: u64,
    pub runtime: Option<Kind>,
    pub rootful_ok: bool,
    pub daemon: Option<String>,
    pub docker: Option<runtime::DockerSelection>,
    /// The id of the one bot that has this server's browser; none (or a bot since removed) means the main bot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    /// Who last changed `bot`, and when (ms): the app's route or the workspace. A change made any other way (a bot
    /// writing this file, as it runs under the same user) shows by having none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_at_ms: Option<i64>,
}

fn zero_revision(revision: &u64) -> bool {
    *revision == 0
}

pub(crate) fn settings(data: &Path) -> Settings {
    read_settings(data).unwrap_or_default()
}

fn read_settings(data: &Path) -> io::Result<Settings> {
    match fs::read(data.join(SETTINGS_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(why) if why.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(why) => Err(why),
    }
}

pub(crate) fn save(data: &Path, settings: &Settings) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
    // A temporary file is created 0600; renaming it keeps the mode and the swap is atomic.
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    file.persist(data.join(SETTINGS_FILE)).map_err(|e| e.error)?;
    Ok(())
}

fn settings_lock(data: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(data.join("browser-box-settings.lock"))
}

/// Serializes whole-file settings updates, including across CLI and bridge processes.
/// Keep this lock separate from the lifecycle guard: holder changes already hold the history DB,
/// while starts and setup hold the lifecycle lock and may await Docker.
fn try_update_settings(
    data: &Path,
    update: impl FnOnce(&mut Settings) -> io::Result<bool>,
) -> io::Result<Settings> {
    let lock = settings_lock(data)?;
    lock.lock()?;
    let mut set = read_settings(data)?;
    if update(&mut set)? {
        save(data, &set)?;
    }
    Ok(set)
}

fn update_settings(data: &Path, update: impl FnOnce(&mut Settings) -> bool) -> io::Result<Settings> {
    try_update_settings(data, |set| Ok(update(set)))
}

pub(crate) fn enabled(data: &Path) -> bool {
    settings(data).enabled
}

/// The reserved name of SwarmHub's browser MCP server.
pub(crate) const SERVER: &str = "swarmhub_browser";

/// The box's routes and Chrome mode's (`chrome::routes`).
pub(crate) fn routes() -> axum::Router<Workspace> {
    routes::routes().merge(chrome::routes::routes())
}

/// The one bot on this server that has the browser: the bot chosen by the person or the main bot on the person's
/// demand, while it is registered, else the main bot. Every other bot hands browser work to it.
pub(crate) fn holder(db: &rusqlite::Connection, data: &Path) -> rusqlite::Result<Option<crate::bots::Bot>> {
    if let Some(id) = settings(data).bot
        && let Some(bot) = crate::bots::one(db, &id)?
    {
        return Ok(Some(bot));
    }
    crate::bots::main_bot(db)
}

/// Gives the browser to `bot` (`None`: back to the main bot), recording `by` (who changed it) and when. The previous
/// holder's calls are refused and its box stops at the next sweep unless held for the person.
pub(crate) fn set_holder(data: &Path, bot: Option<&str>, by: &str) -> io::Result<()> {
    update_holder(data, bot, by, None)
}

/// Clears the explicit choice only if it still names the bot being removed.
pub(crate) fn clear_removed_holder(data: &Path, removed: &str, by: &str) -> io::Result<()> {
    update_holder(data, None, by, Some(removed))
}

fn update_holder(data: &Path, bot: Option<&str>, by: &str, removed: Option<&str>) -> io::Result<()> {
    update_settings(data, |set| {
        if removed.is_some_and(|id| set.bot.as_deref() != Some(id)) {
            return false;
        }
        set.bot = bot.map(str::to_owned);
        set.bot_by = Some(by.to_owned());
        set.bot_at_ms = Some(crate::history::now().max(set.bot_at_ms.unwrap_or(0).saturating_add(1)));
        eprintln!("Browser Box: browser bot set to {} by {by}", bot.unwrap_or("the main bot"));
        true
    })?;
    Ok(())
}

/// What a bot that does not have the browser is told when it tries to use it.
pub(crate) fn not_holder(holder: Option<&crate::bots::Bot>) -> String {
    match holder {
        Some(bot) => format!("{}.", crate::bots::browser::holds(&bot.name)),
        None => "No bot on this server has the browser.".into(),
    }
}

/// Resolves the bot whose Browser Box `launch_key` may use:
/// - A direct bot launch (`Who::Bot(bot)`) is allowed iff `bot` is the current holder.
/// - A non-review helper (`Who::Helper`) is allowed iff its owning parent bot is the current holder,
///   routing the helper to its parent bot's Browser Box.
/// - `--review` helpers, helpers of non-holder bots, and unknown launches are refused.
pub(crate) fn browser_bot_for_launch(
    db: &rusqlite::Connection,
    data: &Path,
    launch_key: &str,
) -> Result<String, String> {
    let current_holder = holder(db, data).map_err(|_| UNREADABLE.to_string())?;
    match crate::bots::of_launch(db, launch_key) {
        Ok(crate::bots::Who::Bot(bot)) => {
            if current_holder.as_ref().is_some_and(|h| h.id == bot.id) {
                Ok(bot.id)
            } else {
                Err(not_holder(current_holder.as_ref()))
            }
        }
        Ok(crate::bots::Who::Helper) => {
            if crate::helpers::is_review(db, launch_key) {
                return Err(relay::REVIEW_HELPER.to_string());
            }
            let parent = crate::bots::helper_parent_bot(db, launch_key)
                .map_err(|_| UNREADABLE.to_string())?;
            match (parent, &current_holder) {
                (Some(parent), Some(holder)) if parent.id == holder.id => Ok(parent.id),
                (Some(_), _) => Err(not_holder(current_holder.as_ref())),
                (None, _) => Err(relay::HELPERS.to_string()),
            }
        }
        Ok(crate::bots::Who::Nobody) => Err(relay::NOT_A_BOT.to_string()),
        Err(_) => Err(UNREADABLE.to_string()),
    }
}

/// Whether a launch gets the browser tool: the launch has MCP tools and is either the agent of the bot
/// that holds the browser or a non-review helper spawned by that holder bot (`relay` enforces the same
/// check live on every connection and call). The server's switch does not matter here: with the box off,
/// every call is answered with how to turn it on (`relay::TOOL_OFF`).
pub(crate) fn browser_for(journal: &Path, launch_key: &str) -> bool {
    if std::env::var("SWARMHUB_DISABLE_MCP").as_deref() == Ok("1") {
        return false;
    }
    let data = journal.parent().unwrap_or(Path::new("."));
    crate::history::connection(journal)
        .is_ok_and(|db| browser_bot_for_launch(&db, data, launch_key).is_ok())
}

// MARK: Lifecycle

const OFF: &str = "The browser box is off on this server.";
const NO_RUNTIME: &str = "The browser box needs Docker on this server. Turn Browser Box off and on again in Settings → Servers to set it up.";
const BUILD_FIRST: &str =
    "Build the image first: docker build -t local/swarmhub-browser:dev HerdrWorkspace/browser-box";
/// How often a long image pull says it is still going.
pub(crate) const PULL_NOTE: Duration = Duration::from_secs(30);
// Starts after Docker reports the box running. The entry point can spend 60 s on
// Xvfb, 120 s resolving the door and 120 s on Chrome, before MCP answers.
const GATE_WAIT: Duration = Duration::from_secs(360);
const KNOCK_WAIT: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(15 * 60);
/// How long a successful check of the selected Docker daemon stands for opening a running box's screen. The
/// sweep renews it every `SWEEP_EVERY` while a box runs, so one slow probe in between is not felt.
const DAEMON_CHECK_FRESH: Duration = Duration::from_secs(150);
pub(crate) const REMOVED: &str = "This bot was removed.";
/// The bot list could not be read: nothing is decided on it (a running box keeps running).
const UNREADABLE: &str = "SwarmHub could not read its bot list; try again in a moment.";

/// Whether the bot is still registered: `Err` with the refusal when it was removed (or cannot be checked).
pub(crate) type Present = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
/// For a bot and a moment (ms): its name, and whether the person wrote to it since then.
pub(crate) type Asked = Arc<dyn Fn(&str, i64) -> (String, bool) + Send + Sync>;
/// The server's configured time zone (bots Settings), read at each box start.
pub(crate) type Zone = Arc<dyn Fn() -> Option<String> + Send + Sync>;
/// Delivers a `[From SwarmHub]` wake notice to the holder bot (`notify_holder`).
pub(crate) type Notify = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
/// Optional read-only CDP page probe override (tests).
#[cfg(test)]
pub(crate) type PageProbeFn =
    Arc<dyn Fn(&str, keys::PageProbeQuery) -> Result<keys::PageProbeOutcome, String> + Send + Sync>;
/// Optional answers to the server's own page expressions (tests): the tab asked for, the expression.
#[cfg(test)]
pub(crate) type PageEvalFn =
    Arc<dyn Fn(Option<&str>, &str) -> Result<keys::EvalAnswers, String> + Send + Sync>;
/// Optional CDP password preflight/fill override (tests).
#[cfg(test)]
pub(crate) type PasswordFillFn = Arc<
    dyn Fn(&str, vault_fill::PasswordFillRequest) -> Result<vault_fill::PasswordFillOutcome, String>
        + Send
        + Sync,
>;
/// Starts a Chrome-mode tool given the path of `cdp.sock`, with its stdin and stdout piped (tests).
pub(crate) type ChromeSpawn = Arc<dyn Fn(&Path) -> io::Result<tokio::process::Child> + Send + Sync>;
/// Resolves a bot's host workspace folder (tests).
#[cfg(test)]
pub(crate) type WorkspaceOf = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;
/// A Chrome-mode tool session: its stdin (the secret already written), its stdout, and the tool.
pub(crate) type ChromeSession = (
    tokio::process::ChildStdin,
    tokio::process::ChildStdout,
    ChromeTool,
);
/// How long a Chrome-mode tool's container has to end on its own once it is let go.
const CHROME_TOOL_EXIT: Duration = Duration::from_secs(5);
const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// Never prints the values.
impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets(..)")
    }
}

const SCREEN_ENDED: &str = "The browser session has ended.";
const HELD_UNAVAILABLE: &str = "Browser Box is held for the person, but the original session is unavailable. Retry the connection or ask the person to check Desktop and explicitly stop the box if recovery is needed.";

impl Secrets {
    fn digest(&self) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        Sha256::new()
            .chain_update(self.tool.as_bytes())
            .chain_update(self.view.as_bytes())
            .chain_update(self.control.as_bytes())
            .finalize()
            .to_vec()
    }

    /// Fresh secrets, 64 hex characters each.
    pub(crate) fn generate() -> Result<Self, String> {
        let random = SystemRandom::new();
        let one = || -> Result<String, String> {
            let mut bytes = [0u8; 32];
            random
                .fill(&mut bytes)
                .map_err(|_| "The browser box could not make its secrets.".to_string())?;
            Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
        };
        Ok(Secrets {
            view: one()?,
            control: one()?,
            tool: one()?,
            view_h264: Some(one()?),
            control_h264: Some(one()?),
        })
    }

    pub(crate) fn of(&self, service: Service) -> Option<&str> {
        match service {
            Service::View => Some(&self.view),
            Service::Control => Some(&self.control),
            Service::Tool => Some(&self.tool),
            Service::ViewH264 => self.view_h264.as_deref(),
            Service::ControlH264 => self.control_h264.as_deref(),
        }
    }
}

/// Which of the door's listeners a connection is for; each has its own secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Service {
    View,
    Control,
    Tool,
    ViewH264,
    ControlH264,
}

/// Default automatic expiry TTL for soft `WaitingForPerson` handoffs (15 minutes).
/// Never expires while the person actively holds Take Control (`desktop::controlled`).
pub(crate) const WAITING_FOR_PERSON_TTL_MS: i64 = 15 * 60 * 1000;

/// Soft lock held while Browser Box is waiting for the person to act (e.g. 2FA/CAPTCHA/login)
/// before they click Take Control, preventing inter-bot tasks from yanking focus or mutating tabs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WaitingForPerson {
    pub(crate) since_ms: i64,
    pub(crate) handback_seq: u64,
    pub(crate) reason: Option<String>,
    pub(crate) tab_index: Option<u64>,
    door_digest: Vec<u8>,
}

impl WaitingForPerson {
    pub(crate) fn expires_at_ms(&self) -> i64 {
        self.since_ms.saturating_add(WAITING_FOR_PERSON_TTL_MS)
    }

    pub(crate) fn is_expired(&self, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.since_ms) >= WAITING_FOR_PERSON_TTL_MS
    }

    pub(crate) fn matches_hold(&self, other: &Self) -> bool {
        self.since_ms == other.since_ms
            && self.handback_seq == other.handback_seq
            && self.door_digest == other.door_digest
    }
}

struct Running {
    port: u16,
    secrets: Secrets,
    last_use: Instant,
    viewers: usize,
    // A desktop the person opened lives until Stop, removal, disable or holder change.
    viewed: bool,
    tools: usize,
    /// Which start this record is, so a guard from an earlier box cannot count down a newer one.
    generation: u64,
}

/// The last successful check of the selected daemon, and exactly what it was made for.
struct DaemonCheck {
    binding: Binding,
    at: Instant,
}

/// Runtime, Docker CLI and endpoint, daemon identity, and the consent to a rootful daemon. Other settings (the
/// holder, LAN endpoints) say nothing about the daemon and do not end a check.
type Binding = (Option<Kind>, Option<runtime::DockerSelection>, Option<String>, bool);

fn binding(set: &Settings) -> Binding {
    (set.runtime, set.docker.clone(), set.daemon.clone(), set.rootful_ok)
}

// A single startup or sweep may cross several lifecycle locks. Re-read settings
// and the workspace marker under each lock. Runtime still checks daemon identity
// on every command and the transport authenticates every connection.
#[derive(Default)]
struct CleanupPass {
    ready: Option<(Settings, String, Runtime)>,
}

const CLEANUP_DEFERRED: &str = "Browser cleanup is waiting for Docker to return.";

#[derive(Default)]
struct CleanupRetry {
    retry_at: Option<tokio::time::Instant>,
    failures: usize,
    last_error: Option<String>,
}

impl CleanupRetry {
    fn deferred(&self) -> bool {
        self.retry_at.is_some_and(|at| tokio::time::Instant::now() < at)
    }

    fn defer(&mut self, error: &str) {
        if !self.deferred() && self.failed(tokio::time::Instant::now(), error) {
            eprintln!("Browser box and legacy Chrome cleanup are pending: {error}");
        }
    }

    fn failed(&mut self, now: tokio::time::Instant, error: &str) -> bool {
        let seconds = (30_u64 << self.failures).min(1800);
        self.retry_at = Some(now + Duration::from_secs(seconds));
        self.failures = (self.failures + 1).min(6);
        self.last_error.replace(error.to_owned()).as_deref() != Some(error)
    }
}

fn daemon_unavailable(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("daemon is not running")
        || lower.contains("cannot connect to the docker daemon")
        || lower.contains("docker command timed out")
        || lower.contains("docker context inspection")
        || lower.contains("saved docker cli is unavailable")
        || lower.contains("permission to access the docker socket")
        || error.contains("Docker daemon info probe")
        || error.starts_with(runtime::DAEMON_HINT)
        || error == NO_RUNTIME
}

/// The running boxes of this server. The records sit behind a plain mutex that is never held
/// across an await (guards update it from `Drop`); starts and stops of one bot are serialized
/// by that bot's own async lock.
pub(crate) struct Boxes {
    daemon_check: std::sync::Mutex<Option<DaemonCheck>>,
    running: Mutex<HashMap<String, Running>>,
    cleanup_retry: tokio::sync::Mutex<CleanupRetry>,
    starts: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pulled: tokio::sync::Mutex<Option<String>>,
    /// What this server can install for Browser Box, and the job that does it.
    pub(crate) host: own_docker::Host,
    pub(crate) job: Arc<install::Progress>,
    generations: AtomicU64,
    /// Where to look for the container CLI; `None` reads the agents' PATH.
    folders: Option<Vec<PathBuf>>,
    image: String,
    /// The tool's `initialize` result and tool list per (bot, image), so opening a session needs no box.
    openings: Mutex<HashMap<(String, String), relay::Opening>>,
    /// Held for writing while the bridge clears away boxes of an earlier run; starts wait for it,
    /// so that cleanup never removes a box just started.
    startup: Arc<tokio::sync::RwLock<()>>,
    /// Set by the bridge (`start_serving`): a removed bot's box is never started again.
    present: std::sync::OnceLock<Present>,
    asked: std::sync::OnceLock<Asked>,
    zone: std::sync::OnceLock<Zone>,
    notify: std::sync::OnceLock<Notify>,
    /// The extension's connection to Konrad's Chrome (one per server).
    pub(crate) chrome: Arc<chrome::Link>,
    /// Which browser each bot uses; set by the bridge, unset reads as the box.
    pub(crate) mode_of: std::sync::OnceLock<chrome::ModeOf>,
    /// Starts a Chrome-mode tool in place of the container runtime (tests).
    pub(crate) chrome_spawn: std::sync::OnceLock<ChromeSpawn>,
    /// Resolves a bot's host workspace folder in tests; unset uses `core::bot_workspace_root()/<bot>`.
    #[cfg(test)]
    pub(crate) workspace_of: std::sync::OnceLock<WorkspaceOf>,
    /// Which start each bot's current Chrome-mode tool is (`ChromeTool`); changed under the bot's start lock.
    chrome_tools: Mutex<HashMap<String, (u64, Option<String>)>>,
    /// Launch keys whose `mcp-browser` relay session has answered `tools/list`.
    mcp_tools_listed: Mutex<std::collections::HashSet<String>>,
    /// When each launch last had a browser tool call let through (epoch ms), so the turn watchdog
    /// (`bots::turn_guard`) can tell a turn that drives the browser from any other.
    browser_calls: Mutex<HashMap<String, i64>>,
    /// Live CDP WebAuthn authenticator supervisors per running Browser Box (`bot` -> handle).
    webauthn: Mutex<HashMap<String, keys::AuthenticatorHandle>>,
    /// On-demand 2FA / page-change watchers per Browser Box (`bot` -> handle). Empty when idle.
    page_watches: Mutex<HashMap<String, watch::WatchHandle>>,
    watch_ids: AtomicU64,
    /// Optional CDP connector override for tests (`keys::CdpConnect`).
    #[cfg(test)]
    pub(crate) webauthn_connect: std::sync::OnceLock<keys::CdpConnect>,
    /// Optional read-only page probe override for tests.
    #[cfg(test)]
    pub(crate) page_probe: std::sync::OnceLock<PageProbeFn>,
    /// Keeps other browser calls out while a key is captured into Vault.
    pub(crate) capture: vault_capture::Gate,
    #[cfg(test)]
    pub(crate) page_answers: std::sync::OnceLock<PageEvalFn>,
    /// Optional password preflight/fill override for tests.
    #[cfg(test)]
    pub(crate) password_fill: std::sync::OnceLock<PasswordFillFn>,
    /// Optional watcher polling/debounce timings override for tests.
    #[cfg(test)]
    pub(crate) watch_timings: std::sync::OnceLock<watch::WatchTimings>,
}

impl Default for Boxes {
    fn default() -> Self {
        Boxes {
            daemon_check: std::sync::Mutex::new(None),
            host: own_docker::Host::here(),
            job: Arc::default(),
            running: Mutex::default(),
            cleanup_retry: Default::default(),
            starts: Mutex::default(),
            pulled: tokio::sync::Mutex::default(),
            generations: AtomicU64::new(0),
            folders: None,
            image: IMAGE.to_string(),
            openings: Mutex::default(),
            startup: Arc::default(),
            present: std::sync::OnceLock::new(),
            asked: std::sync::OnceLock::new(),
            zone: std::sync::OnceLock::new(),
            notify: std::sync::OnceLock::new(),
            chrome: Arc::default(),
            mode_of: std::sync::OnceLock::new(),
            chrome_spawn: std::sync::OnceLock::new(),
            #[cfg(test)]
            workspace_of: std::sync::OnceLock::new(),
            chrome_tools: Mutex::default(),
            mcp_tools_listed: Mutex::default(),
            browser_calls: Mutex::default(),
            webauthn: Mutex::default(),
            page_watches: Mutex::default(),
            watch_ids: AtomicU64::new(0),
            #[cfg(test)]
            webauthn_connect: std::sync::OnceLock::new(),
            #[cfg(test)]
            page_probe: std::sync::OnceLock::new(),
            capture: vault_capture::Gate::default(),
            #[cfg(test)]
            page_answers: std::sync::OnceLock::new(),
            #[cfg(test)]
            password_fill: std::sync::OnceLock::new(),
            #[cfg(test)]
            watch_timings: std::sync::OnceLock::new(),
        }
    }
}

fn card_fill_label(label: &str) -> Result<(), String> {
    if label.trim() == "1" { Ok(()) } else { Err(card_fill::OLD_IMAGE.to_string()) }
}

/// A local image must exist already (it is built, never pulled); a published one is pulled when `pull`
/// and it is not here yet.
pub(crate) async fn prepare_image(
    runtime: &Runtime,
    image: &str,
    pull: bool,
    every: Duration,
    mut say: Option<&mut (dyn FnMut(&str) + Send)>,
    job: Option<&install::Run>,
) -> Result<(), String> {
    if !pull && !image.starts_with("local/") {
        return Ok(());
    }
    let inspect = vec!["image".into(), "inspect".into(), image.into()];
    match runtime.exec(inspect).await {
        Ok(_) => return Ok(()),
        Err(why)
            if why.to_ascii_lowercase().contains("no such image")
                || why.to_ascii_lowercase().contains("no such object") => {}
        Err(why) => {
            return Err(format!(
                "Could not inspect the browser image: {why}. {}",
                runtime::DAEMON_HINT
            ));
        }
    }
    if image.starts_with("local/") {
        return Err(BUILD_FIRST.into());
    }
    let pulling = runtime.pull(image, job.map(|job| job.pull(image)));
    tokio::pin!(pulling);
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    loop {
        tokio::select! {
            done = &mut pulling => return done.map_err(|why| {
                format!("Could not pull the browser image from the registry: {why}")
            }),
            _ = tick.tick() => if let Some(say) = say.as_deref_mut() {
                say("Still pulling the browser image...");
            },
        }
    }
}

fn could_not_start(why: String) -> String {
    format!("The browser box could not start: {why}")
}

/// The folders the bridge starts agent programs from: the person's PATH found by `service run`, else ours.
fn program_folders() -> Vec<PathBuf> {
    std::env::var_os(crate::service::AGENT_PATH_ENV)
        .filter(|path| !path.is_empty())
        .or_else(|| std::env::var_os("PATH"))
        .map(|path| std::env::split_paths(&path).filter(|f| f.is_absolute()).collect())
        .unwrap_or_default()
}

/// `127.0.0.1:49153` (one line per binding) -> 49153.
fn parse_port(output: &str) -> Option<u16> {
    output.trim().strip_prefix("127.0.0.1:")?.parse().ok()
}

/// This computer's own interface addresses (not loopback), which the door must never connect to.
pub(crate) fn host_addresses() -> Vec<String> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a linked list we only read and then free once.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return found;
    }
    let mut at = list;
    while !at.is_null() {
        // SAFETY: `at` is a node of the list getifaddrs returned, alive until freeifaddrs.
        let entry = unsafe { &*at };
        let address = entry.ifa_addr;
        let ip = if address.is_null() {
            None
        } else {
            // SAFETY: a non-null ifa_addr points at a sockaddr whose family says its real type.
            match i32::from(unsafe { (*address).sa_family }) {
                libc::AF_INET => {
                    let v4 = unsafe { &*(address as *const libc::sockaddr_in) };
                    Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr))))
                }
                libc::AF_INET6 => {
                    let v6 = unsafe { &*(address as *const libc::sockaddr_in6) };
                    Some(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.s6_addr)))
                }
                _ => None,
            }
        };
        if let Some(ip) = ip
            && !ip.is_loopback()
            && !ip.is_unspecified()
        {
            let text = ip.to_string();
            if !found.contains(&text) {
                found.push(text);
            }
        }
        at = entry.ifa_next;
    }
    // SAFETY: `list` came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(list) };
    found
}

/// What the door must never connect to: this computer's own addresses, plus the /64 of each global
/// IPv6 address (the host answers on others in its prefix, and they change with privacy addresses).
/// Link-local and unique-local addresses are already inside the door's fixed private ranges.
pub(crate) fn deny_list(addresses: &[String]) -> Vec<String> {
    let mut deny = addresses.to_vec();
    for address in addresses {
        if let Ok(IpAddr::V6(v6)) = address.parse::<IpAddr>()
            && v6.segments()[0] & 0xe000 == 0x2000
        {
            let prefix = u128::from(v6) & !((1u128 << 64) - 1);
            let entry = format!("{}/64", Ipv6Addr::from(prefix));
            if !deny.contains(&entry) {
                deny.push(entry);
            }
        }
    }
    deny
}

/// Keep in sync with parseLanEndpoints in door.mjs. The workspace generates
/// exact IPv4 denies and IPv6 prefixes. Only RFC1918 IPv4 literals can opt in.
fn validate_lan(text: &str, deny: &[String]) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    if deny.is_empty() {
        return Err("Cannot verify the host addresses for LAN access.".into());
    }
    for item in text.split(',') {
        let invalid = || "Use comma-separated private IPv4:port endpoints, for example 192.168.0.1:80.".to_string();
        let addr = item.parse::<std::net::SocketAddrV4>().map_err(|_| invalid())?;
        if addr.to_string() != item || addr.port() == 0 || !addr.ip().is_private()
            || matches!(addr.ip().octets()[3], 0 | 255)
        {
            return Err(invalid());
        }
        if deny.iter().any(|entry| entry.parse::<IpAddr>().is_ok_and(|ip| ip.to_canonical() == IpAddr::V4(*addr.ip()))) {
            return Err("Browser Box cannot access this server's addresses.".into());
        }
    }
    Ok(())
}

/// Opens the door's port and passes its gate: `SWARMHUB <secret>\n`, answered `OK\n`.
async fn knock(port: u16, secret: &str) -> Result<TcpStream, String> {
    let attempt = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        // The screen's small input messages (a key, a pointer move) go out at once, not held back by Nagle.
        stream.set_nodelay(true)?;
        stream.write_all(format!("SWARMHUB {secret}\n").as_bytes()).await?;
        let mut reply = [0u8; 3];
        stream.read_exact(&mut reply).await?;
        if &reply == b"OK\n" {
            Ok(stream)
        } else {
            Err(io::Error::other("unexpected reply"))
        }
    };
    match tokio::time::timeout(KNOCK_WAIT, attempt).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(_)) | Err(_) => Err("The browser box did not answer.".into()),
    }
}

/// Verify the current selection on every start and cleanup. Legacy settings which only
/// recorded a rootful boolean cannot establish consent for the daemon selected today.
async fn configured_runtime(folders: &[PathBuf], set: &Settings) -> Result<Runtime, String> {
    let runtime = runtime::find_kind(folders, set.runtime, set.docker.as_ref(), None)
        .await
        .ok_or_else(|| runtime_unavailable(set))?;
    verify_runtime(&runtime, set).await?;
    Ok(runtime)
}

async fn cleanup_runtime(folders: &[PathBuf], set: &Settings) -> Result<Runtime, String> {
    let runtime = runtime::find_bound(folders, set.runtime, set.docker.as_ref(), None, true)
        .await
        .ok_or_else(|| runtime_unavailable(set))?;
    verify_runtime(&runtime, set).await.map_err(|why| setup::legacy_hint(set, why))?;
    if set.daemon.is_none() {
        return Err(setup::LEGACY_MIGRATION.into());
    }
    Ok(runtime)
}

fn runtime_unavailable(set: &Settings) -> String {
    if set.docker.is_some() {
        return "The saved Docker CLI is unavailable. Restore it at its original path to access the workspace’s browser resources.".into();
    }
    if let Some(kind) = set.runtime
        && kind != Kind::Docker
    {
        return format!(
            "The browser box was turned on for {}, which is no longer on this server. Run `swarmhub-herdr service browser enable` again.",
            setup::name(kind)
        );
    }
    if setup::needs_legacy_recovery(set) {
        return setup::LEGACY_MIGRATION.into();
    }
    NO_RUNTIME.to_string()
}

async fn verify_runtime(runtime: &Runtime, set: &Settings) -> Result<(), String> {
    runtime.can_isolate().await?;
    if set.daemon.is_some() && set.daemon != runtime.daemon {
        return Err("The selected Docker daemon, endpoint or security mode has changed. Reconnect the original daemon to access existing browser resources.".into());
    }
    if !runtime.rootless && (!set.rootful_ok || set.daemon.is_none()) {
        return Err("The selected Docker daemon runs as root. Run `swarmhub-herdr service browser enable --allow-rootful` to allow this daemon and endpoint.".into());
    }
    if set.docker.is_some() && set.daemon.is_none() {
        return Err("The saved Docker selection has no verified daemon identity. Run `swarmhub-herdr service browser enable` again.".into());
    }
    Ok(())
}

fn remember_runtime(data: &Path, set: &Settings, runtime: &Runtime) -> Result<(), String> {
    if set.daemon.is_none() {
        return Err(setup::LEGACY_MIGRATION.into());
    }
    if set.runtime.is_none() || set.docker.is_none() {
        try_update_settings(data, |latest| {
            if latest.daemon != runtime.daemon || latest.docker.as_ref().is_some_and(|saved| Some(saved) != runtime.selection.as_ref()) {
                return Err(io::Error::other("The browser Docker binding changed during startup."));
            }
            latest.runtime = Some(runtime.kind);
            latest.docker = runtime.selection.clone();
            Ok(true)
        }).map_err(|why| format!("Could not record the browser box daemon: {why}"))?;
    }
    Ok(())
}

impl Boxes {
    #[cfg(test)]
    fn with_folders(folders: Vec<PathBuf>) -> Self {
        Boxes {
            folders: Some(folders),
            image: "local/swarmhub-browser:dev".into(),
            ..Boxes::default()
        }
    }

    pub(crate) fn set_present(&self, present: Present) {
        let _ = self.present.set(present);
    }

    pub(crate) fn set_asked(&self, asked: Asked) {
        let _ = self.asked.set(asked);
    }

    pub(crate) fn set_zone(&self, zone: Zone) {
        let _ = self.zone.set(zone);
    }

    pub(crate) fn set_notify(&self, notify: Notify) {
        let _ = self.notify.set(notify);
    }

    pub(crate) async fn notify_holder_async(&self, bot: &str, text: String) -> bool {
        let Some(notify) = self.notify.get().cloned() else {
            return false;
        };
        let bot = bot.to_string();
        tokio::task::spawn_blocking(move || notify(&bot, &text))
            .await
            .unwrap_or(false)
    }

    pub(crate) fn mark_mcp_tools_listed(&self, launch_key: &str) {
        let mut listed = self.mcp_tools_listed.lock().unwrap_or_else(|e| e.into_inner());
        if listed.len() >= 256 {
            listed.clear();
        }
        listed.insert(launch_key.to_owned());
    }

    pub(crate) fn mcp_tools_listed(&self, launch_key: &str) -> bool {
        self.mcp_tools_listed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(launch_key)
    }

    /// Notes that `launch_key` had a browser tool call let through at `at_ms` (epoch ms).
    pub(crate) fn mark_browser_call(&self, launch_key: &str, at_ms: i64) {
        let mut calls = self.browser_calls.lock().unwrap_or_else(|e| e.into_inner());
        if calls.len() >= 256 && !calls.contains_key(launch_key) {
            // Only the launches that used the browser lately can still be in such a turn.
            if let Some(oldest) = calls.iter().min_by_key(|(_, at)| **at).map(|(key, _)| key.clone()) {
                calls.remove(&oldest);
            }
        }
        let last = calls.entry(launch_key.to_owned()).or_insert(at_ms);
        *last = (*last).max(at_ms);
    }

    /// Whether `launch_key` itself had a browser tool call let through at or after `since_ms`.
    /// A bot's helper has its own launch key, so its calls never count for the bot.
    pub(crate) fn browser_used_since(&self, launch_key: &str, since_ms: i64) -> bool {
        self.browser_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(launch_key)
            .is_some_and(|at| *at >= since_ms)
    }

    /// The box's zone and languages: the server's (unset or unreadable: UTC).
    fn locale(&self) -> runtime::Locale {
        let zone = self.zone.get().and_then(|zone| zone());
        zone.map_or_else(runtime::Locale::default, |zone| runtime::Locale::for_zone(&zone))
    }

    /// The bot's name and whether the person wrote to it since `since_ms` (unset: no).
    pub(crate) fn asked(&self, bot: &str, since_ms: i64) -> (String, bool) {
        self.asked.get().map_or_else(|| ("The bot".into(), false), |asked| asked(bot, since_ms))
    }

    /// The bot's browser, read at each call (`chrome::mode`); unset reads as the box. Err
    /// (`chrome::MODE_UNREADABLE`) when the store cannot be read: never taken as the box.
    pub(crate) fn mode(&self, bot: &str) -> Result<chrome::Mode, String> {
        self.mode_of
            .get()
            .map_or(Ok(chrome::Mode::Box), |mode_of| mode_of(bot))
    }

    /// The bot's workspace folder on the host (`core::bot_workspace_root()/<bot_id>`), if known.
    pub(crate) fn bot_workspace(&self, bot: &str) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(workspace_of) = self.workspace_of.get() {
            return workspace_of(bot);
        }
        let folder = crate::core::bot_folder_name(bot)?;
        let root = crate::core::bot_workspace_root().ok().flatten()?;
        Some(root.join(folder))
    }

    fn check_present(&self, bot: &str) -> Result<(), String> {
        self.present.get().map_or(Ok(()), |present| present(bot))
    }

    fn start_lock(&self, bot: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.starts.lock().unwrap().entry(bot.to_string()).or_default().clone()
    }

    /// Always take the workspace lifecycle guard before the per-bot start lock.
    async fn lock_lifecycle_and_bot(
        &self,
        data: &Path,
        bot: &str,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, std::fs::File), String> {
        let setup = setup::lifecycle_guard(data, false).await?;
        let held = self.start_lock(bot).lock_owned().await;
        Ok((held, setup))
    }

    fn running(&self, bot: &str) -> Option<(u16, Secrets)> {
        let mut running = self.running.lock().unwrap();
        let record = running.get_mut(bot)?;
        record.last_use = Instant::now();
        Some((record.port, record.secrets.clone()))
    }

    /// Where to look for the container CLI.
    pub(crate) fn folders(&self) -> Vec<PathBuf> {
        self.folders.clone().unwrap_or_else(program_folders)
    }

    pub(crate) fn image(&self) -> &str {
        &self.image
    }

    #[cfg(test)]
    async fn runtime(&self) -> Option<Runtime> {
        runtime::find(&self.folders()).await
    }

    async fn runtime_for_cleanup(&self, data: &Path, pass: &mut CleanupPass) -> Result<Option<Runtime>, String> {
        let set = read_settings(data).map_err(|why| why.to_string())?;
        let marker = runtime::workspace_marker(data)?;
        if !setup::has_binding(&set) {
            return if marker.is_none() && cleanup::daemons(data)?.is_empty() {
                Ok(None)
            } else {
                Err(setup::LEGACY_MIGRATION.into())
            };
        }
        let marker = marker.ok_or_else(|| format!("{} Restore the original workspace ID from backup.", setup::LEGACY_MIGRATION))?;
        if let Some((saved, id, runtime)) = &pass.ready && *saved == set && *id == marker {
            return Ok(Some(runtime.clone()));
        }
        let runtime = cleanup_runtime(&self.folders(), &set).await?;
        pass.ready = Some((set, marker, runtime.clone()));
        Ok(Some(runtime))
    }

    async fn cleanup_probe(&self, data: &Path, pass: Option<&mut CleanupPass>) -> Result<Option<Runtime>, String> {
        let mut retry = self.cleanup_retry.lock().await;
        if pass.is_some() && retry.deferred() {
            return Err(CLEANUP_DEFERRED.into());
        }
        let automatic = pass.is_some();
        let result = self.runtime_for_cleanup(data, pass.unwrap_or(&mut CleanupPass::default())).await;
        if let Err(error) = &result && daemon_unavailable(error) {
            retry.defer(error);
            if automatic {
                return Err(CLEANUP_DEFERRED.into());
            }
        }
        result
    }

    // Docker can answer info and then hang on ps, inspect or remove. Keep the
    // outage streak until real work succeeds, even when discovery succeeded.
    async fn cleanup_result<T>(&self, result: Result<T, String>, automatic: bool) -> Result<T, String> {
        if let Err(error) = &result && daemon_unavailable(error) {
            self.cleanup_retry.lock().await.defer(error);
            if automatic {
                return Err(CLEANUP_DEFERRED.into());
            }
        }
        result
    }

    // Only a completed pass proves recovery. A successful inspect can precede
    // the same failing legacy listing on every attempt.
    async fn finish_cleanup(&self) {
        let mut retry = self.cleanup_retry.lock().await;
        if !retry.deferred() {
            *retry = CleanupRetry::default();
        }
    }

    /// The box's door port and secrets, starting the box first when it is not running.
    /// The start runs in its own task holding the bot's lock: a caller that goes away mid-start
    /// leaves a recorded box (or a cleaned-up failure), never untracked containers.
    /// The full check of the selected daemon, remembered for `checked_daemon`.
    async fn check_daemon(&self, set: &Settings) -> Result<Runtime, String> {
        let result = configured_runtime(&self.folders(), set).await;
        let mut last = self.daemon_check.lock().unwrap();
        match &result {
            Ok(runtime) => {
                // The first start writes the runtime it found into the settings (`remember_runtime`).
                let binding = (Some(runtime.kind), runtime.selection.clone(), runtime.daemon.clone(), set.rootful_ok);
                *last = Some(DaemonCheck { binding, at: Instant::now() });
            }
            // A daemon that did not answer in time says nothing; one that answered wrongly ends the old check.
            Err(why) if !daemon_unavailable(why) => *last = None,
            Err(_) => {}
        }
        drop(last);
        result
    }

    /// The selected daemon's identity: from a recent successful check for exactly these settings, else checked now.
    async fn checked_daemon(&self, set: &Settings) -> Result<Option<String>, String> {
        if let Some(last) = &*self.daemon_check.lock().unwrap()
            && last.binding == binding(set)
            && last.at.elapsed() < DAEMON_CHECK_FRESH
        {
            return Ok(last.binding.2.clone());
        }
        self.check_daemon(set).await.map(|runtime| runtime.daemon)
    }

    /// Everything that must hold before and after a screen is connected: the switch, the bot, this door, its
    /// container's record on this daemon, and the hold for the person. Reads only; it takes no lock.
    fn screen_allowed(&self, data: &Path, bot: &str, door: &[u8], daemon: Option<&str>) -> Result<(u16, Secrets), String> {
        self.check_present(bot)?;
        if !read_settings(data).map_err(|why| why.to_string())?.enabled {
            return Err(OFF.into());
        }
        let (port, secrets) = self.running(bot).ok_or(SCREEN_ENDED)?;
        if secrets.digest() != door {
            return Err(SCREEN_ENDED.into());
        }
        let row = cleanup::record(data, bot)?.ok_or(SCREEN_ENDED)?;
        if row.pending || row.deleted || daemon.is_none_or(|daemon| daemon != row.daemon) {
            return Err(SCREEN_ENDED.into());
        }
        // Read-only: connecting a screen never releases a hold or cancels an armed page watch.
        let key = crate::desktop::Screen::Box { bot: bot.to_string() }.key();
        if cleanup::handoff(data, bot)?.is_some_and(|wait| {
            (crate::desktop::controlled(&key) || !wait.is_expired(crate::history::now())) && wait.door_digest != door
        }) {
            return Err(HELD_UNAVAILABLE.into());
        }
        Ok((port, secrets))
    }

    /// Connects a screen to the running box behind `door`. It waits for no lock: a tool call, a sweep or a
    /// cleanup may hold the bot's lock for as long as Docker hangs. Instead everything is checked again once
    /// the viewer is counted: a stop that began before is seen then, and an idle stop that has not begun sees
    /// the viewer under its own lock and leaves the box alone.
    async fn open_screen(
        self: &Arc<Self>, data: &Path, bot: &str, service: Service, door: &[u8],
    ) -> Result<(TcpStream, ViewerHeld), String> {
        let set = read_settings(data).map_err(|why| why.to_string())?;
        if !set.enabled {
            return Err(OFF.into());
        }
        let daemon = self.checked_daemon(&set).await?;
        let (port, secrets) = self.screen_allowed(data, bot, door, daemon.as_deref())?;
        let secret = secrets
            .of(service)
            .ok_or_else(|| "H.264 stream is not available on this Browser Box.".to_string())?;
        // The door answers only to this start's own secret, so this also proves it is the right container.
        let stream = knock(port, secret).await?;
        let viewer = self.viewer(bot);
        self.screen_allowed(data, bot, door, daemon.as_deref())?;
        Ok((stream, viewer))
    }

    pub(crate) async fn ensure(self: &Arc<Self>, data: &Path, bot: &str) -> Result<(u16, Secrets), String> {
        runtime::valid_bot(bot)?;
        // Turned off from the command line or the settings: a recorded box no longer serves calls.
        if !enabled(data) {
            return Err(OFF.into());
        }
        // A session opened before the bot was removed may still call: it gets no box back.
        self.check_present(bot)?;
        drop(self.startup.read().await);
        self.wake(data).await?;
        let starting = self.lock_lifecycle_and_bot(data, bot).await?;
        let (this, data, bot) = (self.clone(), data.to_path_buf(), bot.to_string());
        tokio::spawn(async move {
            let _starting = starting;
            this.start_locked(&data, &bot).await
        })
        .await
        .map_err(|_| could_not_start("the start was interrupted.".into()))?
    }

    /// Starts SwarmHub's own Docker when Browser Box is on, uses it, and it is not running (after a restart of the
    /// Mac, say).
    async fn wake(&self, data: &Path) -> Result<(), String> {
        let own = || -> Result<_, String> {
            let set = read_settings(data).map_err(|why| why.to_string())?;
            Ok((set.enabled && setup::asleep(&set, data)).then_some(set.docker).flatten())
        };
        if own()?.is_none() {
            return Ok(());
        }
        let _setup = setup::lifecycle_guard(data, true).await?;
        match own()? {
            Some(own) => own_docker::start(&own, data, self.host.patience).await,
            None => Ok(()),
        }
    }

    /// Browser Box is off and SwarmHub's own Docker with it, so no box runs: their records go without asking it.
    fn at_rest(&self, data: &Path) -> bool {
        if !read_settings(data).is_ok_and(|set| !set.enabled && setup::asleep(&set, data)) {
            return false;
        }
        let bots: Vec<String> = self.running.lock().unwrap().keys().cloned().collect();
        for bot in bots {
            self.cancel_page_watch(&bot);
            self.stop_webauthn(&bot);
            self.running.lock().unwrap().remove(&bot);
        }
        true
    }

    /// Fetches a newer image as soon as the server has one to use, so that no bot waits for it.
    async fn fetch_image(&self, data: &Path) -> Result<(), String> {
        let set = read_settings(data).map_err(|why| why.to_string())?;
        if set.enabled {
            let runtime = self.check_daemon(&set).await?;
            self.image_ready(&runtime).await?;
        }
        Ok(())
    }

    /// The start itself; the caller holds the bot's lock.
    async fn start_locked(&self, data: &Path, bot: &str) -> Result<(u16, Secrets), String> {
        let set = read_settings(data).map_err(|why| why.to_string())?;
        if !set.enabled {
            return Err(OFF.into());
        }
        // Checked again under the bot's lock: the removal's stop holds it while clearing the box away.
        self.check_present(bot)?;
        let runtime = self.check_daemon(&set).await?;
        remember_runtime(data, &set, &runtime)?;
        let owner = runtime::Owner::existing(data, bot)?;
        let prior = cleanup::record(data, bot)?;
        if prior
            .as_ref()
            .is_some_and(|r| runtime.daemon.as_ref() != Some(&r.daemon))
        {
            return Err("Reconnect the original Docker daemon to clean up this bot's browser resources.".into());
        }
        let (port, secrets) = if let Some(wait) = self.active_handoff_or_release(data, bot)? {
            // A held session may outlive the bridge. Never fall through to start(), which
            // removes prior containers, even when Docker or the authenticated door is down.
            if prior.is_none_or(|r| r.pending || r.deleted) {
                return Err(HELD_UNAVAILABLE.into());
            }
            if let Some(pair) = self.running(bot) {
                return if pair.1.digest() == wait.door_digest { Ok(pair) } else { Err(HELD_UNAVAILABLE.into()) };
            }
            let secrets = runtime.held_secrets(&owner).await?;
            if secrets.digest() != wait.door_digest {
                return Err(HELD_UNAVAILABLE.into());
            }
            let port = parse_port(&runtime.exec(runtime.port_of_door(&owner)).await?).ok_or(HELD_UNAVAILABLE)?;
            knock(port, &secrets.tool).await.map_err(|_| HELD_UNAVAILABLE)?;
            (port, secrets)
        } else {
            if prior.is_some_and(|r| r.pending) {
                self.reconcile(data, bot, &runtime, true).await?;
            } else if let Some(pair) = self.running(bot) {
                return Ok(pair);
            }
            self.image_ready(&runtime).await?;
            let existing_profile = runtime.volume_exists(&owner).await.map_err(could_not_start)?;
            let daemon = runtime.daemon.as_deref().ok_or(runtime::DAEMON_HINT)?;
            cleanup::begin(data, bot, daemon, true, !existing_profile)?;
            let started = async {
                self.check_present(bot)?;
                let result = self.start(&runtime, &owner, &set.allow_lan_endpoints).await?;
                cleanup::started(data, bot)?;
                Ok::<_, String>(result)
            }
            .await;
            match started {
                Ok(pair) => pair,
                Err(why) => {
                    if why.contains("command timed out") {
                        cleanup::delayed(data, bot)?;
                    }
                    if let Err(cleanup) = self.reconcile(data, bot, &runtime, true).await {
                        return Err(format!("{why} Cleanup pending: {cleanup}"));
                    }
                    return Err(why);
                }
            }
        };
        self.start_webauthn(data, bot, &runtime, &owner).await;
        let generation = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        self.running.lock().unwrap().insert(
            bot.to_string(),
            Running {
                port,
                secrets: secrets.clone(),
                last_use: Instant::now(),
                viewers: 0,
                viewed: false,
                tools: 0,
                generation,
            },
        );
        Ok((port, secrets))
    }

    async fn start_webauthn(&self, data: &Path, bot: &str, runtime: &Runtime, owner: &runtime::Owner) {
        #[cfg(test)]
        let handle = self
            .webauthn_connect
            .get()
            .map(|connect| keys::spawn_authenticator(data.to_path_buf(), bot.to_string(), connect.clone()));
        #[cfg(not(test))]
        let handle = Some(keys::spawn_docker_authenticator(
            data.to_path_buf(),
            bot.to_string(),
            runtime.clone(),
            owner,
        ));
        #[cfg(test)]
        let _ = (runtime, owner);
        if let Some(handle) = handle {
            let mut active = handle.subscribe_active();
            self.webauthn.lock().unwrap().insert(bot.to_string(), handle);
            // Sites can probe platform availability as soon as the first page loads.
            // Keep the box usable if Chrome's CDP connection fails or has no page yet.
            let _ = tokio::time::timeout(Duration::from_secs(5), active.wait_for(|ready| *ready)).await;
        }
    }

    pub(crate) fn webauthn_active(&self, bot: &str) -> bool {
        self.webauthn.lock().unwrap().get(bot).is_some_and(keys::AuthenticatorHandle::is_active)
    }

    pub(crate) fn stop_webauthn(&self, bot: &str) {
        self.webauthn.lock().unwrap().remove(bot);
    }

    pub(crate) fn remove_live_passkey(&self, bot: &str, cred_id: &str) {
        if let Some(handle) = self.webauthn.lock().unwrap().get(bot) {
            handle.remove_passkey(cred_id.to_string());
        }
    }

    pub(crate) async fn type_totp(&self, bot: &str, code: String) -> Result<(), String> {
        let rx = {
            let guard = self.webauthn.lock().unwrap();
            let Some(handle) = guard.get(bot) else {
                return Err("Browser Box is not running or its Chrome CDP session is not connected.".into());
            };
            handle.request_type_totp(code)?
        };
        keys::await_type_totp(rx).await
    }

    pub(crate) async fn start_iphone_webauthn(
        &self,
        bot: &str,
        ttl_secs: Option<u64>,
    ) -> Result<keys::IphoneCeremonyStarted, keys::IphoneOpFailure> {
        let clamped = ttl_secs
            .unwrap_or(keys::IPHONE_CEREMONY_DEFAULT_TTL_SECS)
            .clamp(keys::IPHONE_CEREMONY_MIN_TTL_SECS, keys::IPHONE_CEREMONY_MAX_TTL_SECS);
        self.start_iphone_webauthn_ms(bot, clamped.saturating_mul(1000)).await
    }

    pub(crate) async fn start_iphone_webauthn_ms(
        &self,
        bot: &str,
        ttl_ms: u64,
    ) -> Result<keys::IphoneCeremonyStarted, keys::IphoneOpFailure> {
        let rx = {
            let guard = self.webauthn.lock().unwrap_or_else(|e| e.into_inner());
            let Some(handle) = guard.get(bot) else {
                return Err(keys::IphoneOpFailure {
                    state: keys::IphoneCeremonyState::Idle,
                    message: "Browser Box is not running or its Chrome CDP session is not connected."
                        .into(),
                });
            };
            handle.request_start_iphone_ceremony(ttl_ms)?
        };
        keys::await_start_iphone_ceremony(rx).await
    }

    pub(crate) async fn iphone_webauthn_status(&self, bot: &str) -> keys::IphoneCeremonyStatus {
        let pending = {
            let guard = self.webauthn.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(bot).map(|handle| {
                let fallback = handle.cached_iphone_ceremony_status();
                (handle.request_iphone_ceremony_status(), fallback)
            })
        };
        match pending {
            Some((Ok(rx), fallback)) => keys::await_iphone_ceremony_status(rx, fallback).await,
            Some((Err(()), fallback)) => fallback,
            None => keys::IphoneCeremonyStatus::idle(),
        }
    }

    pub(crate) async fn complete_iphone_webauthn(
        &self,
        bot: &str,
        ceremony_id: String,
        request_id: i64,
        payload: keys::IphoneCompletePayload,
    ) -> Result<keys::IphoneCeremonyState, keys::IphoneOpFailure> {
        let rx = {
            let guard = self.webauthn.lock().unwrap_or_else(|e| e.into_inner());
            let Some(handle) = guard.get(bot) else {
                return Err(keys::IphoneOpFailure {
                    state: keys::IphoneCeremonyState::Idle,
                    message: "Browser Box is not running or its Chrome CDP session is not connected."
                        .into(),
                });
            };
            handle.request_complete_iphone_ceremony(ceremony_id, request_id, payload)?
        };
        keys::await_iphone_ceremony_state(rx).await
    }

    pub(crate) async fn cancel_iphone_webauthn(
        &self,
        bot: &str,
        ceremony_id: Option<String>,
    ) -> Result<keys::IphoneCeremonyState, keys::IphoneOpFailure> {
        let rx = {
            let guard = self.webauthn.lock().unwrap_or_else(|e| e.into_inner());
            let Some(handle) = guard.get(bot) else {
                return Ok(keys::IphoneCeremonyState::Idle);
            };
            handle.request_cancel_iphone_ceremony(ceremony_id)?
        };
        keys::await_iphone_ceremony_state(rx).await
    }

    pub(crate) async fn probe_page(
        &self,
        bot: &str,
        query: keys::PageProbeQuery,
    ) -> Result<keys::PageProbeOutcome, String> {
        #[cfg(test)]
        if let Some(probe) = self.page_probe.get() {
            return probe(bot, query);
        }
        let rx = {
            let guard = self.webauthn.lock().unwrap_or_else(|e| e.into_inner());
            let Some(handle) = guard.get(bot) else {
                return Err(
                    "Browser Box is not running or its Chrome CDP session is not connected. Open a page first before watching it."
                        .into(),
                );
            };
            handle.request_probe_page(query)?
        };
        keys::await_probe_page(rx).await
    }

    /// Runs the server's own expression in one tab of the bot's box, or in all of them.
    pub(crate) async fn page_eval(
        &self,
        bot: &str,
        session: Option<String>,
        expression: String,
    ) -> Result<keys::EvalAnswers, String> {
        #[cfg(test)]
        if let Some(answers) = self.page_answers.get() {
            return answers(session.as_deref(), &expression);
        }
        let rx = {
            let guard = self.webauthn.lock().unwrap_or_else(|e| e.into_inner());
            let handle = guard.get(bot).ok_or(
                "Browser Box is not running or its Chrome is not connected. Open the page first.",
            )?;
            handle.request_evaluate(session, expression)?
        };
        keys::await_evaluate(rx).await
    }

    pub(crate) async fn cdp_tabs(&self, bot: &str) -> Result<Vec<keys::TabSessions>, String> {
        let rx = {
            let guard = self.webauthn.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(bot).ok_or("Browser Box is not running or its Chrome is not connected. Open the page first.")?.request_tabs()?
        };
        keys::await_cdp(rx).await
    }

    /// One Chrome call of the server's own. Never log its parameters or its answer.
    pub(crate) async fn cdp_call(
        &self, bot: &str, session: &str, method: &'static str, params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let rx = {
            let guard = self.webauthn.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(bot).ok_or("Browser Box is not running or its Chrome is not connected. Open the page first.")?
                .request_call(session.to_owned(), method, params)?
        };
        keys::await_cdp(rx).await?
    }

    /// The label is read from the running container, so an old box that was not replaced yet is refused too.
    pub(crate) async fn card_fill_ready(&self, data: &Path, bot: &str) -> Result<(), String> {
        runtime::valid_bot(bot)?;
        let runtime = configured_runtime(&program_folders(), &settings(data)).await?;
        let owner = runtime::Owner::existing(data, bot)?;
        let format = format!("{{{{index .Config.Labels \"{}\"}}}}", card_fill::CAPABILITY);
        let label = runtime
            .exec(vec!["inspect".into(), "--format".into(), format.into(), owner.box_name().into()])
            .await
            .map_err(|err| format!("Browser Box is not running or could not be checked ({err}). Open the payment page first. Nothing was filled."))?;
        card_fill_label(&label)
    }

    pub(crate) async fn fill_password(
        &self,
        bot: &str,
        req: vault_fill::PasswordFillRequest,
    ) -> Result<vault_fill::PasswordFillOutcome, String> {
        #[cfg(test)]
        if let Some(fill) = self.password_fill.get() {
            let secret = req.secret.clone();
            return fill(bot, req).map_err(|err| match secret.as_deref() {
                Some(s) => vault_fill::scrub_secret(&err, s),
                None => err,
            });
        }
        let secret = req.secret.clone();
        let rx = {
            let guard = self.webauthn.lock().unwrap_or_else(|e| e.into_inner());
            let Some(handle) = guard.get(bot) else {
                return Err(
                    "Browser Box is not running or its Chrome CDP session is not connected. Navigate to the signup or login page first."
                        .into(),
                );
            };
            handle.request_fill_password(req)?
        };
        keys::await_fill_password(rx).await.map_err(|err| match secret.as_deref() {
            Some(s) => vault_fill::scrub_secret(&err, s),
            None => err,
        })
    }

    pub(crate) fn has_page_watch(&self, bot: &str) -> bool {
        self.page_watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(bot)
    }

    pub(crate) fn has_page_watch_since(&self, bot: &str, since_ms: i64) -> bool {
        self.page_watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(bot)
            .is_some_and(|h| h.armed_since_ms >= since_ms)
    }

    pub(crate) fn cancel_page_watch(&self, bot: &str) -> bool {
        self.page_watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(bot)
            .is_some()
    }

    /// Cancels the active page watch for `bot` only if it was armed at or before `written_at_ms`
    /// (`armed_since_ms <= written_at_ms`), matching `person_wrote_at` / `asked`.
    /// Prevents a delayed pre-handoff queued message from cancelling a newer handoff's watch.
    pub(crate) fn cancel_page_watch_at(&self, bot: &str, written_at_ms: i64) -> bool {
        let mut map = self.page_watches.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(bot)
            .is_some_and(|h| h.armed_since_ms <= written_at_ms)
        {
            map.remove(bot).is_some()
        } else {
            false
        }
    }

    /// Whether a `WaitingForPerson` handoff is still eligible for auto-watch arming/retry:
    /// no active Take Control, no handback since `wait.handback_seq`, no human reply since
    /// `wait.since_ms`, no newer watch already armed (`armed_since_ms >= wait.since_ms`),
    /// and the stored handoff still matches `wait` (exact `since_ms`, `handback_seq`, `door_digest`).
    pub(crate) fn handoff_watch_still_valid(
        &self,
        data: &Path,
        bot: &str,
        wait: &WaitingForPerson,
    ) -> bool {
        let screen_key = crate::desktop::Screen::Box {
            bot: bot.to_string(),
        }
        .key();
        if crate::desktop::controlled(&screen_key)
            || crate::desktop::handback_seq(&screen_key) != wait.handback_seq
            || self.asked(bot, wait.since_ms).1
            || self.has_page_watch_since(bot, wait.since_ms)
        {
            return false;
        }
        cleanup::handoff(data, bot)
            .ok()
            .flatten()
            .is_some_and(|current| current.matches_hold(wait))
    }

    pub(crate) fn take_page_watch_if(&self, bot: &str, watch_id: u64) -> bool {
        let mut map = self.page_watches.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(bot).is_some_and(|h| h.id == watch_id) {
            if let Some(mut handle) = map.remove(bot) {
                handle.disarm();
            }
            true
        } else {
            false
        }
    }

    fn watch_timings(&self) -> watch::WatchTimings {
        #[cfg(test)]
        if let Some(timings) = self.watch_timings.get() {
            return *timings;
        }
        watch::WatchTimings::default()
    }

    async fn probe_watch_baseline(
        &self,
        bot: &str,
        spec: &watch::WatchSpec,
    ) -> Result<watch::Baseline, String> {
        let initial_query = spec.probe_query(None);
        let baseline_tab = match self.probe_page(bot, initial_query).await? {
            keys::PageProbeOutcome::Tab(tab) => tab,
            keys::PageProbeOutcome::TargetClosed => {
                return Err("No active browser tab is available to watch.".into());
            }
        };
        Ok(watch::Baseline {
            target_id: baseline_tab.target_id,
            url: baseline_tab.url,
            title: baseline_tab.title,
            time_origin: baseline_tab.time_origin,
            content_hash: baseline_tab.content_hash,
            iframe_sig: baseline_tab.iframe_sig,
        })
    }

    fn build_watch_armed(
        data: &Path,
        bot: &str,
        spec: &watch::WatchSpec,
        baseline: &watch::Baseline,
    ) -> watch::WatchArmed {
        let on_reload = spec.watch_reload();
        let on_dom_change = spec.watch_dom_change();
        let mode = if spec.has_explicit_predicates() {
            "explicit"
        } else {
            "page_change"
        };
        let timeout_seconds = spec.timeout.as_secs();
        let notify_on_timeout = spec.notify_on_timeout;
        let baseline_url = watch::redact_notice_text(
            data,
            bot,
            watch::sanitize_url_for_notice(&baseline.url),
            "(redacted)",
        );
        let baseline_title = watch::redact_notice_text(
            data,
            bot,
            watch::clean_inline(&baseline.title, 120),
            "(redacted)",
        );
        watch::WatchArmed {
            target_id: baseline.target_id.clone(),
            baseline_url,
            baseline_title,
            timeout_seconds,
            notify_on_timeout,
            on_reload,
            on_dom_change,
            mode,
        }
    }

    /// Arms a one-shot page-change watcher for `bot`, replacing any prior watch.
    /// Takes a baseline snapshot over the existing read-only CDP session before returning.
    pub(crate) async fn arm_page_watch(
        self: &Arc<Self>,
        data: &Path,
        bot: &str,
        spec: watch::WatchSpec,
    ) -> Result<watch::WatchArmed, String> {
        let baseline = self.probe_watch_baseline(bot, &spec).await?;
        let timings = self.watch_timings();
        let armed = Self::build_watch_armed(data, bot, &spec, &baseline);

        let screen_key = crate::desktop::Screen::Box {
            bot: bot.to_string(),
        }
        .key();
        let armed_handback_seq = crate::desktop::handback_seq(&screen_key);
        let armed_since_ms = spec
            .clear_waiting
            .as_ref()
            .map_or_else(crate::history::now, |w| w.since_ms);
        let watch_id = self.watch_ids.fetch_add(1, Ordering::Relaxed) + 1;
        let evaluator = watch::WatchEvaluator::new(spec, baseline, timings);
        let handle = watch::spawn_watch(
            self.clone(),
            data.to_path_buf(),
            bot.to_string(),
            watch_id,
            armed_handback_seq,
            armed_since_ms,
            evaluator,
            timings,
        );
        // Inserting replaces and drops any prior WatchHandle, cancelling the older task immediately.
        self.page_watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(bot.to_string(), handle);

        Ok(armed)
    }

    /// Arms a one-shot page-change watcher for a specific `WaitingForPerson` handoff ONLY if
    /// the handoff is still current (exact `since_ms`, `handback_seq`, `door_digest`), the person
    /// has not taken control / handed back / replied, and no watch with `armed_since_ms >= wait.since_ms`
    /// has already been armed concurrently.
    /// Returns `Ok(None)` when superseded/aborted so callers never clobber a newer handoff's watch.
    pub(crate) async fn arm_page_watch_for_handoff(
        self: &Arc<Self>,
        data: &Path,
        bot: &str,
        wait: &WaitingForPerson,
        spec: watch::WatchSpec,
    ) -> Result<Option<watch::WatchArmed>, String> {
        if !self.handoff_watch_still_valid(data, bot, wait) {
            return Ok(None);
        }
        let baseline = self.probe_watch_baseline(bot, &spec).await?;
        let timings = self.watch_timings();
        let armed = Self::build_watch_armed(data, bot, &spec, &baseline);

        // Serialize final validation and insertion with cleanup::hold / release_handoff.
        let _held = self.start_lock(bot).lock_owned().await;
        let screen_key = crate::desktop::Screen::Box {
            bot: bot.to_string(),
        }
        .key();
        if crate::desktop::controlled(&screen_key)
            || crate::desktop::handback_seq(&screen_key) != wait.handback_seq
            || self.asked(bot, wait.since_ms).1
            || !cleanup::handoff(data, bot)
                .ok()
                .flatten()
                .is_some_and(|current| current.matches_hold(wait))
        {
            return Ok(None);
        }
        let mut map = self.page_watches.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(bot)
            .is_some_and(|h| h.armed_since_ms >= wait.since_ms)
        {
            return Ok(None);
        }
        let watch_id = self.watch_ids.fetch_add(1, Ordering::Relaxed) + 1;
        let evaluator = watch::WatchEvaluator::new(spec, baseline, timings);
        let handle = watch::spawn_watch(
            self.clone(),
            data.to_path_buf(),
            bot.to_string(),
            watch_id,
            wait.handback_seq,
            wait.since_ms,
            evaluator,
            timings,
        );
        map.insert(bot.to_string(), handle);
        Ok(Some(armed))
    }

    async fn image_ready(&self, runtime: &Runtime) -> Result<(), String> {
        let mut pulled = self.pulled.lock().await;
        let check_image = pulled.is_none() || *pulled != runtime.daemon;
        // Shown like the first download, for the first start after an update that brought a newer image.
        let job = check_image.then(|| self.job.begin(false)).flatten();
        let ready = prepare_image(runtime, &self.image, check_image, PULL_NOTE, None, job.as_ref()).await;
        if let Some(job) = job {
            job.finish(ready.as_ref().err().map(String::as_str));
        }
        ready?;
        *pulled = runtime.daemon.clone();
        Ok(())
    }

    async fn start(&self, runtime: &Runtime, owner: &runtime::Owner, lan: &str) -> Result<(u16, Secrets), String> {
        let stage = |label: &'static str| move |why: String| could_not_start(format!("{label}: {why}"));
        runtime
            .cleanup(owner, true, false, false)
            .await
            .map_err(stage("removing prior containers"))?;
        runtime
            .prepare_resources(owner)
            .await
            .map_err(stage("preparing private network and profile"))?;
        let secrets = Secrets::generate()?;
        let deny = deny_list(&host_addresses());
        validate_lan(lan, &deny)?;
        let door = runtime.create_door(owner, &self.image, &deny, lan);
        let door_id = runtime
            .exec_with_env(door, Runtime::door_env(&secrets))
            .await
            .map_err(stage("creating door"))?;
        runtime
            .exec(vec!["start".into(), door_id.trim().into()])
            .await
            .map_err(stage("starting door"))?;
        runtime
            .exec(runtime.connect_door(owner))
            .await
            .map_err(stage("connecting private network"))?;
        let box_id = runtime
            .exec(runtime.create_box(owner, &self.image, &self.locale()))
            .await
            .map_err(stage("creating box"))?;
        runtime
            .exec(vec!["start".into(), box_id.trim().into()])
            .await
            .map_err(stage("starting box"))?;
        let answer = runtime
            .exec(runtime.port_of_door(owner))
            .await
            .map_err(stage("reading gate port"))?;
        let port = parse_port(&answer).ok_or_else(|| could_not_start("the door has no loopback port".into()))?;
        tokio::time::timeout(GATE_WAIT, async {
            loop {
                if knock(port, &secrets.tool).await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .map_err(|_| {
            could_not_start(format!(
                "service readiness: the authenticated tool gate did not answer within {} seconds.",
                GATE_WAIT.as_secs()
            ))
        })?;
        Ok((port, secrets))
    }

    /// A connection through the door's gate to one of its services. A recorded box that no longer
    /// answers (it exited, or was removed outside SwarmHub) is started again once, within this call.
    pub(crate) async fn connect(
        self: &Arc<Self>,
        data: &Path,
        bot: &str,
        service: Service,
    ) -> Result<TcpStream, String> {
        let (port, secrets) = self.ensure(data, bot).await?;
        if let Some(secret) = secrets.of(service)
            && let Ok(stream) = knock(port, secret).await
        {
            return Ok(stream);
        }
        self.stop_if_current(data, bot, &secrets).await?;
        let (port, secrets) = self.ensure(data, bot).await?;
        let secret = secrets
            .of(service)
            .ok_or_else(|| "Requested stream service is not available on this Browser Box.".to_string())?;
        match knock(port, secret).await {
            Ok(stream) => Ok(stream),
            Err(why) => {
                // The box just started does not answer either: it is stopped, not left running untracked.
                self.stop_if_current(data, bot, &secrets).await?;
                Err(why)
            }
        }
    }

    /// Reconcile the failed connection's pair without disturbing a concurrent replacement.
    async fn stop_if_current(&self, data: &Path, bot: &str, secrets: &Secrets) -> Result<(), String> {
        let _stopping = self.lock_lifecycle_and_bot(data, bot).await?;
        let current = self
            .running
            .lock()
            .unwrap()
            .get(bot)
            .is_some_and(|r| r.secrets.tool == secrets.tool);
        if current {
            if self.active_handoff_or_release(data, bot)?.is_some() {
                return Err(HELD_UNAVAILABLE.into());
            }
            self.stop_on_binding(data, bot, false, None).await?;
        }
        Ok(())
    }

    /// Marks a use of the box, which keeps it from being stopped as idle.
    pub(crate) fn touch(&self, bot: &str) {
        if let Some(record) = self.running.lock().unwrap().get_mut(bot) {
            record.last_use = Instant::now();
        }
    }

    /// Counts a guard up on the bot's current box; returns that box's generation.
    fn count_up(&self, bot: &str, viewer: bool) -> Option<u64> {
        let mut running = self.running.lock().unwrap();
        let record = running.get_mut(bot)?;
        record.viewed |= viewer;
        *(if viewer { &mut record.viewers } else { &mut record.tools }) += 1;
        record.last_use = Instant::now();
        Some(record.generation)
    }

    /// Counts a guard down, only on the box it was counted up on.
    fn count_down(&self, bot: &str, viewer: bool, generation: u64) {
        if let Some(record) = self.running.lock().unwrap().get_mut(bot)
            && record.generation == generation
        {
            let counter = if viewer { &mut record.viewers } else { &mut record.tools };
            *counter = counter.saturating_sub(1);
            record.last_use = Instant::now();
        }
    }

    /// Held while someone watches the box: a watched box is never stopped as idle.
    pub(crate) fn viewer(self: &Arc<Self>, bot: &str) -> ViewerHeld {
        let generation = self.count_up(bot, true);
        ViewerHeld(Held {
            boxes: self.clone(),
            bot: bot.to_string(),
            viewer: true,
            generation,
        })
    }

    /// Held while the agent's tool has a connection open (counted only; calls keep a box alive via `touch`).
    pub(crate) fn tool(self: &Arc<Self>, bot: &str) -> ToolHeld {
        let generation = self.count_up(bot, false);
        ToolHeld(Held {
            boxes: self.clone(),
            bot: bot.to_string(),
            viewer: false,
            generation,
        })
    }

    /// A Chrome-mode tool session for the bot: a `run -i` container of the box image in remote-Chrome mode
    /// (`Runtime::run_chrome_tool`), with a new endpoint secret (`chrome::endpoint::mint`, which ends the
    /// older session's). The secret is written as the first line of the returned stdin, so the caller's MCP
    /// traffic follows it; it is in no argv, environment of the CLI, file or message. Same checks as `ensure`;
    /// a leftover tool of the bot is removed first. Drop the stdin with the `ChromeTool`.
    pub(crate) async fn start_chrome_tool(
        self: &Arc<Self>,
        data: &Path,
        bot: &str,
    ) -> Result<ChromeSession, String> {
        runtime::valid_bot(bot)?;
        if !enabled(data) {
            return Err(OFF.into());
        }
        self.check_present(bot)?;
        drop(self.startup.read().await);
        self.wake(data).await?;
        let starting = self.lock_lifecycle_and_bot(data, bot).await?;
        // In its own task, like `ensure`: a caller that goes away mid-start drops a whole `ChromeTool`, whose
        // `Drop` removes the container, never an untracked one.
        let (this, data, bot) = (self.clone(), data.to_path_buf(), bot.to_string());
        tokio::spawn(async move {
            let _starting = starting;
            this.start_chrome_tool_locked(&data, &bot).await
        })
        .await
        .map_err(|_| could_not_start("the start was interrupted.".into()))?
    }

    /// The start itself; the caller holds the bot's lock.
    async fn start_chrome_tool_locked(
        self: &Arc<Self>,
        data: &Path,
        bot: &str,
    ) -> Result<ChromeSession, String> {
        let mut session = None;
        let child = match self.chrome_spawn.get() {
            Some(spawn) => spawn(&chrome::endpoint::socket_path(data))
                .map_err(|e| could_not_start(e.to_string()))?.into(),
            None => {
                let set = read_settings(data).map_err(|why| why.to_string())?;
                if !set.enabled {
                    return Err(OFF.into());
                }
                self.check_present(bot)?;
                let runtime = configured_runtime(&self.folders(), &set).await?;
                remember_runtime(data, &set, &runtime)?;
                let owner = runtime::Owner::existing(data, bot)?;
                let daemon = runtime.daemon.as_deref().ok_or(runtime::DAEMON_HINT)?;
                cleanup::remember_binding(data, bot, daemon)?;
                self.image_ready(&runtime).await?;
                cleanup::remove_chrome_tool(data, bot, &owner, &runtime).await.map_err(|why| {
                    could_not_start(format!("removing the earlier Chrome tool: {why}"))
                })?;
                let launch = Secrets::generate()?.tool;
                cleanup::begin_chrome(data, bot, &launch, daemon)?;
                let mut args = runtime.run_chrome_tool(
                    &owner,
                    &self.image,
                    &chrome::endpoint::socket_dir(data),
                );
                args.splice(args.len() - 1..args.len() - 1, [
                    "--label".into(), format!("{}={launch}", runtime::CHROME_SESSION).into(),
                ]);
                let child = match runtime.spawn(args).await {
                    Ok(child) => child,
                    Err(error) => {
                        // spawn can fail before the CLI starts, so no create was submitted.
                        cleanup::chrome_create_finished(data, bot, &launch)?;
                        return Err(could_not_start(error.to_string()));
                    }
                };
                session = Some(launch);
                child
            }
        };
        let generation = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        self.chrome_tools
            .lock()
            .unwrap()
            .insert(bot.to_string(), (generation, session.clone()));
        // From here on an error drops the tool, which ends its session and removes its container.
        let mut tool = ChromeTool {
            secret: chrome::endpoint::mint(&self.chrome),
            child: Some(child),
            boxes: self.clone(),
            data: data.to_path_buf(),
            bot: bot.to_string(),
            generation,
            session,
        };
        let child = tool.child.as_mut().expect("just set");
        let (Some(mut stdin), Some(stdout)) = (child.child.stdin.take(), child.child.stdout.take()) else {
            return Err(could_not_start("the tool has no stdin or stdout.".into()));
        };
        let first = format!("{}\n", tool.secret);
        stdin
            .write_all(first.as_bytes())
            .await
            .map_err(|_| could_not_start("the tool did not take its session.".into()))?;
        Ok((stdin, stdout, tool))
    }

    /// Writes saved passwords into the bot's Chrome profile while its box is stopped. If the box was
    /// running before the import, it is cleanly started back up once the import succeeds; otherwise it
    /// stays stopped. A profile Chrome has never opened has no password database yet, so the box is
    /// started once and stopped again first. The logins reach the one-off import container on its
    /// stdin only; they are not logged, recorded or kept.
    pub(crate) async fn import_logins(
        self: &Arc<Self>,
        data: &Path,
        bot: &str,
        logins: &[Login],
    ) -> Result<Imported, String> {
        runtime::valid_bot(bot)?;
        if !enabled(data) {
            return Err(OFF.into());
        }
        self.check_present(bot)?;
        let input = serde_json::to_vec(&serde_json::json!({ "logins": logins })).map_err(|e| e.to_string())?;
        let mut was_running = false;
        for first in [true, false] {
            {
                let held = self.lock_lifecycle_and_bot(data, bot).await?;
                if !enabled(data) {
                    return Err(OFF.into());
                }
                self.check_present(bot)?;
                if self.active_handoff_or_release(data, bot)?.is_some() {
                    return Err("Hand Browser Box back before importing passwords. The import stops Chrome.".into());
                }
                if first {
                    was_running = self.running.lock().unwrap().contains_key(bot);
                }
                self.stop_on_binding(data, bot, false, None).await?;
                let runtime = configured_runtime(&self.folders(), &settings(data)).await?;
                let owner = runtime::Owner::existing(data, bot)?;
                if runtime.volume_exists(&owner).await? {
                    self.image_ready(&runtime).await?;
                    match runtime
                        .exec_with_input(runtime.import_logins(&owner, &self.image), input.clone())
                        .await
                    {
                        Ok(out) => {
                            // From now on these passwords are masked in what the bot's browser tool answers.
                            secrets::remember(data, bot, logins.iter().map(|login| login.password.as_str()))
                                .map_err(|why| format!("The passwords were written, but SwarmHub could not record them to keep them from the bot: {why}"))?;
                            let imported: Imported = serde_json::from_str(out.trim())
                                .map_err(|_| "The password import gave no answer.".to_string())?;
                            if was_running {
                                let (this, data, bot) = (self.clone(), data.to_path_buf(), bot.to_string());
                                tokio::spawn(async move {
                                    let _held = held;
                                    this.start_locked(&data, &bot).await
                                })
                                .await
                                .map_err(|_| "The passwords were saved, but Browser Box restart was interrupted.".to_string())?
                                .map_err(|why| format!("The passwords were saved, but Browser Box could not restart: {why}"))?;
                            }
                            return Ok(imported);
                        }
                        Err(why) if why == "NO_PROFILE" => {}
                        Err(why) => return Err(why),
                    }
                }
            }
            if !first {
                break;
            }
            // Chrome makes its password database when it first opens the profile.
            self.ensure(data, bot).await?;
        }
        Err("Chrome has not made its password database yet. Open the bot's Desktop once, then import again.".into())
    }

    async fn files_context(
        &self,
        data: &Path,
        bot: &str,
        record_daemon: bool,
    ) -> Result<(Runtime, runtime::Owner), FilesError> {
        runtime::valid_bot(bot).map_err(FilesError::Unavailable)?;
        if !enabled(data) {
            return Err(FilesError::Unavailable(OFF.into()));
        }
        self.check_present(bot).map_err(FilesError::Unavailable)?;
        let set = read_settings(data).map_err(|why| FilesError::Unavailable(why.to_string()))?;
        let runtime = configured_runtime(&self.folders(), &set)
            .await
            .map_err(FilesError::Unavailable)?;
        if record_daemon {
            remember_runtime(data, &set, &runtime).map_err(FilesError::Unavailable)?;
        }
        let owner = runtime::Owner::existing(data, bot).map_err(FilesError::Unavailable)?;
        Ok((runtime, owner))
    }

    /// Lists regular files stored in the bot's Browser Box `/files` volume.
    pub(crate) async fn list_files(
        self: &Arc<Self>,
        data: &Path,
        bot: &str,
    ) -> Result<BoxFileList, FilesError> {
        let _setup = setup::lifecycle_guard(data, false)
            .await
            .map_err(FilesError::Unavailable)?;
        let (runtime, owner) = self.files_context(data, bot, false).await?;
        if !runtime
            .files_volume_exists(&owner)
            .await
            .map_err(FilesError::Unavailable)?
        {
            return Ok(BoxFileList::empty());
        }
        self.image_ready(&runtime)
            .await
            .map_err(FilesError::Unavailable)?;
        let out = runtime
            .exec(runtime.files_op(&owner, &self.image, "list", None))
            .await
            .map_err(FilesError::from_helper)?;
        serde_json::from_str(out.trim())
            .map_err(|_| FilesError::Unavailable("Could not read the Browser Box file list.".into()))
    }

    /// Reads one file from the bot's Browser Box `/files` volume as raw bytes.
    pub(crate) async fn read_file(
        self: &Arc<Self>,
        data: &Path,
        bot: &str,
        name: &str,
    ) -> Result<Vec<u8>, FilesError> {
        if !valid_box_filename(name) {
            return Err(FilesError::InvalidFile);
        }
        let _setup = setup::lifecycle_guard(data, false)
            .await
            .map_err(FilesError::Unavailable)?;
        let (runtime, owner) = self.files_context(data, bot, false).await?;
        if !runtime
            .files_volume_exists(&owner)
            .await
            .map_err(FilesError::Unavailable)?
        {
            return Err(FilesError::NotFound);
        }
        self.image_ready(&runtime)
            .await
            .map_err(FilesError::Unavailable)?;
        runtime
            .exec_bytes(runtime.files_op(&owner, &self.image, "get", Some(name)), None)
            .await
            .map_err(FilesError::from_helper)
    }

    /// Uploads (creates or replaces) one file inside the bot's Browser Box `/files` volume.
    pub(crate) async fn write_file(
        self: &Arc<Self>,
        data: &Path,
        bot: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<BoxFile, FilesError> {
        if !valid_box_filename(name) {
            return Err(FilesError::InvalidFile);
        }
        if bytes.len() > MAX_FILE_BYTES {
            return Err(FilesError::TooLarge);
        }
        let _setup = setup::lifecycle_guard(data, false)
            .await
            .map_err(FilesError::Unavailable)?;
        let (runtime, owner) = self.files_context(data, bot, true).await?;
        let daemon = runtime
            .daemon
            .as_deref()
            .ok_or_else(|| FilesError::Unavailable(runtime::DAEMON_HINT.into()))?;
        cleanup::record_volume_daemon(data, bot, daemon).map_err(FilesError::Unavailable)?;
        self.image_ready(&runtime)
            .await
            .map_err(FilesError::Unavailable)?;
        runtime
            .ensure_files_volume(&owner)
            .await
            .map_err(FilesError::Unavailable)?;
        let out = runtime
            .exec_with_input(
                runtime.files_op(&owner, &self.image, "put", Some(name)),
                bytes,
            )
            .await
            .map_err(FilesError::from_helper)?;
        serde_json::from_str(out.trim())
            .map_err(|_| FilesError::Unavailable("Could not save the file in the Browser Box.".into()))
    }

    /// Deletes one file from the bot's Browser Box `/files` volume.
    pub(crate) async fn delete_file(
        self: &Arc<Self>,
        data: &Path,
        bot: &str,
        name: &str,
    ) -> Result<(), FilesError> {
        if !valid_box_filename(name) {
            return Err(FilesError::InvalidFile);
        }
        let _setup = setup::lifecycle_guard(data, false)
            .await
            .map_err(FilesError::Unavailable)?;
        let (runtime, owner) = self.files_context(data, bot, false).await?;
        if !runtime
            .files_volume_exists(&owner)
            .await
            .map_err(FilesError::Unavailable)?
        {
            return Err(FilesError::NotFound);
        }
        self.image_ready(&runtime)
            .await
            .map_err(FilesError::Unavailable)?;
        runtime
            .exec(runtime.files_op(&owner, &self.image, "delete", Some(name)))
            .await
            .map_err(FilesError::from_helper)?;
        Ok(())
    }

    pub(crate) async fn stop(&self, data: &Path, bot: &str, remove_volume: bool) -> Result<(), String> {
        runtime::valid_bot(bot)?;
        let _stopping = self.lock_lifecycle_and_bot(data, bot).await?;
        self.stop_on_binding(data, bot, remove_volume, None).await
    }

    /// Returns the bot's active `WaitingForPerson` handoff if one exists and is not expired.
    /// If a stored handoff has exceeded `WAITING_FOR_PERSON_TTL_MS` while the person does not
    /// currently hold Take Control (`desktop::controlled`), releases it cleanly from SQLite
    /// and cancels any associated page watch.
    pub(super) fn active_handoff_or_release(
        &self,
        data: &Path,
        bot: &str,
    ) -> Result<Option<WaitingForPerson>, String> {
        let Some(wait) = cleanup::handoff(data, bot)? else {
            return Ok(None);
        };
        let key = crate::desktop::Screen::Box { bot: bot.to_string() }.key();
        if !crate::desktop::controlled(&key) && wait.is_expired(crate::history::now()) {
            if cleanup::release(data, bot, &wait)? {
                self.cancel_page_watch(bot);
                return Ok(None);
            }
            return cleanup::handoff(data, bot);
        }
        Ok(Some(wait))
    }

    /// Releases any soft `WaitingForPerson` handoffs that have exceeded `WAITING_FOR_PERSON_TTL_MS`
    /// while the person does not hold Take Control, cancelling any associated page watch.
    async fn release_expired_handoffs(&self, data: &Path) {
        let bots = match cleanup::handoff_bots(data) {
            Ok(bots) => bots,
            Err(why) => {
                eprintln!("Browser box handoff expiry check: {why}");
                return;
            }
        };
        for bot in bots {
            let _guard = self.start_lock(&bot).lock_owned().await;
            if let Err(why) = self.active_handoff_or_release(data, &bot) {
                eprintln!("Browser box handoff expiry for {bot}: {why}");
            }
        }
    }

    /// Explicitly releases any stored `WaitingForPerson` handoff for `bot`, cancels any page watch,
    /// and touches the running box. Returns whether a handoff row was removed.
    pub(crate) async fn release_handoff(&self, data: &Path, bot: &str) -> Result<bool, String> {
        let _held = self.start_lock(bot).lock_owned().await;
        let Some(wait) = cleanup::handoff(data, bot)? else {
            return Ok(false);
        };
        let released = cleanup::release(data, bot, &wait)?;
        if released {
            self.cancel_page_watch(bot);
            self.touch(bot);
        }
        Ok(released)
    }

    /// Releases a specific `WaitingForPerson` hold (matching exact `since_ms`, `handback_seq`, `door_digest`)
    /// serialized under the per-bot `start_lock`, ONLY while `!desktop::controlled`, `handback_seq` is unchanged,
    /// and the person has not replied since `wait.since_ms`.
    pub(crate) async fn clear_waiting_for_person_if(
        &self,
        data: &Path,
        bot: &str,
        wait: &WaitingForPerson,
    ) -> Result<bool, String> {
        let _held = self.start_lock(bot).lock_owned().await;
        let key = crate::desktop::Screen::Box { bot: bot.to_string() }.key();
        if crate::desktop::controlled(&key)
            || crate::desktop::handback_seq(&key) != wait.handback_seq
            || self.asked(bot, wait.since_ms).1
        {
            return Ok(false);
        }
        let released = cleanup::release(data, bot, wait)?;
        if released {
            self.touch(bot);
        }
        Ok(released)
    }

    async fn stop_on_binding(&self, data: &Path, bot: &str, remove_volume: bool, pass: Option<&mut CleanupPass>) -> Result<(), String> {
        let automatic = pass.is_some();
        // The per-bot start lock serializes this final check with handoff publication,
        // including idle, holder changes and pending cleanup retries.
        if let Some(wait) = self.active_handoff_or_release(data, bot)? {
            if automatic {
                return Ok(());
            }
            cleanup::release(data, bot, &wait)?;
        }
        self.cancel_page_watch(bot);
        let row = cleanup::record(data, bot)?;
        let set = read_settings(data).map_err(|why| why.to_string())?;
        if row.is_none() && !setup::has_binding(&set) {
            return match self.cleanup_probe(data, pass).await? {
                None => Ok(()),
                Some(_) => Err("The browser Docker binding changed during cleanup.".into()),
            };
        }
        // Persist intent even if the CLI has disappeared or the daemon is offline.
        let prior_daemon = row.as_ref().map(|r| &r.daemon).or(set.daemon.as_ref());
        if let Some(id) = prior_daemon {
            cleanup::begin(data, bot, id, remove_volume, remove_volume)?;
        }
        let runtime = self.cleanup_probe(data, pass).await?.ok_or(runtime::DAEMON_HINT)?;
        if prior_daemon.is_none() {
            cleanup::begin(
                data,
                bot,
                runtime.daemon.as_deref().ok_or(runtime::DAEMON_HINT)?,
                remove_volume,
                remove_volume,
            )?;
        }
        let result = self.reconcile(data, bot, &runtime, remove_volume).await;
        self.cleanup_result(result, automatic).await
    }

    /// The caller holds the bot lock. Verify against the original daemon before releasing state.
    async fn reconcile(&self, data: &Path, bot: &str, runtime: &Runtime, force: bool) -> Result<(), String> {
        self.cancel_page_watch(bot);
        self.stop_webauthn(bot);
        if cleanup::reconcile(data, bot, runtime, force).await?.is_some() {
            self.running.lock().unwrap().remove(bot);
        }
        Ok(())
    }

    /// Asks Docker who it is before a bot's lock is taken, so nothing waits behind a slow probe: under the lock
    /// `runtime_for_cleanup` reuses the pass's answer, and `cleanup_probe` does not ask again during an outage.
    async fn probe_before_lock(&self, data: &Path, pass: &mut CleanupPass) -> bool {
        !matches!(self.cleanup_probe(data, Some(pass)).await, Err(why) if why == CLEANUP_DEFERRED)
    }

    /// Keeps the daemon check fresh while a box runs, outside every lock.
    async fn renew_daemon_check(&self, data: &Path) {
        if self.running.lock().unwrap().is_empty() {
            return;
        }
        if let Ok(set) = read_settings(data) && set.enabled {
            let _ = self.check_daemon(&set).await;
        }
    }

    async fn retry_pending(&self, data: &Path, pass: &mut CleanupPass) {
        if self.cleanup_retry.lock().await.deferred() {
            return;
        }
        let bots = match cleanup::pending(data) {
            Ok(bots) => bots,
            Err(e) => {
                eprintln!("Browser box cleanup: {e}");
                return;
            }
        };
        for bot in bots {
            if !self.probe_before_lock(data, pass).await {
                break;
            }
            let _guard = match self.lock_lifecycle_and_bot(data, &bot).await {
                Ok(guard) => guard,
                Err(why) => {
                    eprintln!("Browser box cleanup for {bot} is pending: {why}");
                    break;
                }
            };
            if !matches!(cleanup::record(data, &bot), Ok(Some(r)) if r.pending) {
                continue;
            }
            match self.stop_on_binding(data, &bot, false, Some(pass)).await {
                Err(error) if error == CLEANUP_DEFERRED => break,
                Err(error) => eprintln!("Browser box cleanup for {bot} is pending: {error}"),
                Ok(()) => {}
            }
        }
    }

    async fn retry_chrome(&self, data: &Path, only_bot: Option<&str>, pass: &mut CleanupPass) {
        if self.cleanup_retry.lock().await.deferred() {
            return;
        }
        let jobs = match cleanup::chrome_jobs(data) {
            Ok(jobs) => jobs,
            Err(why) => {
                eprintln!("Chrome tool cleanup: {why}");
                return;
            }
        };
        for job in jobs.into_iter().filter(|job| only_bot.is_none_or(|bot| bot == job.bot.as_str())) {
            if !self.probe_before_lock(data, pass).await {
                break;
            }
            let result = async {
                let _guard = self.lock_lifecycle_and_bot(data, &job.bot).await?;
                if self.chrome_tools.lock().unwrap().get(&job.bot)
                    .is_some_and(|(_, session)| session.as_ref() == Some(&job.session))
                {
                    return Ok(None);
                }
                let runtime = self.cleanup_probe(data, Some(pass)).await?.ok_or(runtime::DAEMON_HINT)?;
                cleanup::reconcile_chrome(data, &runtime, &job).await
            }.await;
            match self.cleanup_result(result, true).await {
                Err(error) if error == CLEANUP_DEFERRED => break,
                Err(error) => eprintln!("Chrome tool cleanup for {} is pending: {error}", job.bot),
                Ok(_) => {}
            }
        }
    }

    /// Legacy Chrome creates were never journaled. Even a successful empty
    /// listing can precede a delayed create, so keep looking on the saved daemon.
    async fn retry_legacy_chrome(&self, data: &Path, pass: &mut CleanupPass) -> Result<(), String> {
        let (runtime, bots) = {
            let _setup = setup::lifecycle_guard(data, false).await?;
            let Some(runtime) = self.cleanup_probe(data, Some(pass)).await? else {
                return Ok(());
            };
            let bots = runtime.owned_chrome_bots(data).await?;
            (runtime, bots)
        };
        for bot in bots {
            let result = async {
                let _guard = self.lock_lifecycle_and_bot(data, &bot).await?;
                let set = read_settings(data).map_err(|why| why.to_string())?;
                if set.daemon != runtime.daemon
                    || cleanup::record(data, &bot)?.is_some_and(|row| Some(row.daemon.as_str()) != runtime.daemon.as_deref())
                {
                    return Err("The browser Docker binding changed during recovery.".to_string());
                }
                let owner = runtime::Owner::existing(data, &bot)?;
                // Removal re-inspects the exact owner and only accepts a tool
                // without a session label. Current tools have journaled sessions.
                runtime.remove_chrome_tool(&owner).await
            }.await;
            if let Err(why) = result {
                if daemon_unavailable(&why) {
                    return Err(why);
                }
                eprintln!("Legacy Chrome tool cleanup for {bot} is pending: {why}");
            }
        }
        Ok(())
    }

    pub(crate) async fn adopt_or_stop(&self, data: &Path) {
        self.release_expired_handoffs(data).await;
        if let Err(why) = self.wake(data).await {
            eprintln!("{why}");
        }
        if let Err(e) = cleanup::recover_bridge(data) {
            eprintln!("Browser box recovery: {e}");
        }
        if self.at_rest(data) {
            return;
        }
        let mut pass = CleanupPass::default();
        self.retry_pending(data, &mut pass).await;
        self.retry_chrome(data, None, &mut pass).await;
        let result = async {
            let Some(runtime) = self.cleanup_probe(data, Some(&mut pass)).await? else {
                return Ok(());
            };
            for bot in runtime.owned_bots(data).await? {
                let _guard = self.lock_lifecycle_and_bot(data, &bot).await?;
                let set = read_settings(data).map_err(|why| why.to_string())?;
                if set.daemon != runtime.daemon
                    || cleanup::record(data, &bot)?.is_some_and(|row| Some(row.daemon.as_str()) != runtime.daemon.as_deref())
                {
                    return Err("The browser Docker binding changed during recovery.".into());
                }
                // An earlier run's Chrome-mode tool has no session any more. A failure to remove it does not
                // skip the box's cleanup below.
                let chrome = async {
                    let owner = runtime::Owner::existing(data, &bot)?;
                    cleanup::remove_chrome_tool(data, &bot, &owner, &runtime).await
                }
                .await;
                if let Err(why) = chrome {
                    if daemon_unavailable(&why) {
                        return Err(why);
                    }
                    eprintln!("Browser box startup cleanup for {bot}: {why}");
                }
                let result = async {
                    if self.active_handoff_or_release(data, &bot)?.is_some() {
                        return Ok::<_, String>(());
                    }
                    let gone = self.check_present(&bot).is_err_and(|e| e == REMOVED);
                    cleanup::begin(
                        data,
                        &bot,
                        runtime.daemon.as_deref().ok_or(runtime::DAEMON_HINT)?,
                        gone,
                        gone,
                    )?;
                    self.reconcile(data, &bot, &runtime, true).await
                }
                .await;
                if let Err(why) = result {
                    if daemon_unavailable(&why) {
                        return Err(why);
                    }
                    eprintln!("Browser box startup cleanup for {bot}: {why}");
                }
            }
            Ok::<_, String>(())
        }
        .await;
        if let Err(e) = self.cleanup_result(result, true).await && e != CLEANUP_DEFERRED {
            eprintln!("Browser box startup cleanup: {e}");
        }
        self.finish_cleanup().await;
    }

    /// The startup cleanup (`adopt_or_stop`); starts wait from this call on until the returned future is done.
    pub(crate) fn cleanup_at_start(self: &Arc<Self>, data: PathBuf) -> impl Future<Output = ()> + Send + 'static {
        let held = self.startup.clone().try_write_owned();
        let this = self.clone();
        async move {
            let _held = held;
            this.adopt_or_stop(&data).await;
        }
    }

    /// Stops unheld boxes nobody watches after 15 minutes without use.
    pub(crate) async fn sweep(&self, data: &Path) {
        self.release_expired_handoffs(data).await;
        if self.at_rest(data) {
            return;
        }
        // Turned off elsewhere: every record goes, whatever its viewers (the containers were stopped).
        let mut pass = CleanupPass::default();
        self.retry_pending(data, &mut pass).await;
        self.retry_chrome(data, None, &mut pass).await;
        let legacy = self.retry_legacy_chrome(data, &mut pass).await;
        if let Err(why) = self.cleanup_result(legacy, true).await && why != CLEANUP_DEFERRED {
            eprintln!("Legacy Chrome tool cleanup is pending: {why}");
        }
        let off = !enabled(data);
        let quiet = |bot: &str, r: &Running| {
            off || (!r.viewed && r.viewers == 0
                && !self.has_page_watch(bot)
                && Instant::now().duration_since(r.last_use) > IDLE)
        };
        // A bot that lost the browser (given to another bot, or the main role moved) has its box stopped too.
        let lost = |bot: &str| self.check_present(bot).is_err_and(|why| why != UNREADABLE);
        let running: Vec<(String, bool)> =
            self.running.lock().unwrap().iter().map(|(bot, r)| (bot.clone(), quiet(bot, r))).collect();
        let candidates: Vec<String> =
            running.into_iter().filter(|(bot, quiet)| *quiet || lost(bot)).map(|(bot, _)| bot).collect();
        // The current Chrome session (the newest tool's) ends when its bot lost the browser by a path that did
        // not end it (a removed bot, the main role moving).
        let newest = self
            .chrome_tools
            .lock()
            .unwrap()
            .iter()
            .max_by_key(|(_, (generation, _))| *generation)
            .map(|(bot, _)| bot.clone());
        if newest.is_some_and(|bot| lost(&bot)) {
            chrome::endpoint::revoke_all(&self.chrome);
        }
        for bot in candidates {
            // Unreachable: `stop_on_binding` below still records the stop, and does not probe again.
            self.probe_before_lock(data, &mut pass).await;
            let _guard = match self.lock_lifecycle_and_bot(data, &bot).await {
                Ok(guard) => guard,
                Err(why) => {
                    eprintln!("Browser box cleanup for {bot} is pending: {why}");
                    break;
                }
            };
            // Earlier stops took time: a box that got a viewer or a use meanwhile stays.
            let still = self.running.lock().unwrap().get(&bot).map(|r| quiet(&bot, r));
            if (still == Some(true) || (still.is_some() && lost(&bot)))
                && let Err(e) = self.stop_on_binding(data, &bot, false, Some(&mut pass)).await
                && e != CLEANUP_DEFERRED
            {
                eprintln!("Browser box stop for {bot} is pending: {e}");
            }
        }
        self.finish_cleanup().await;
    }

    pub(crate) fn state(&self, data: &Path, bot: &str) -> &'static str {
        if !enabled(data) {
            return "off";
        }
        if cleanup::record(data, bot).is_ok_and(|r| r.is_some_and(|r| r.pending)) {
            let lock = self.start_lock(bot);
            if lock.try_lock().is_err() && !self.running.lock().unwrap().contains_key(bot) {
                return "starting";
            }
            return "stopping";
        }
        if self.running.lock().unwrap().contains_key(bot) {
            return "running";
        }
        let lock = self.start_lock(bot);
        if lock.try_lock().is_err() {
            "starting"
        } else {
            "stopped"
        }
    }

    #[cfg(test)]
    fn viewers_for_test(&self, bot: &str) -> usize {
        self.running.lock().unwrap().get(bot).map_or(0, |r| r.viewers)
    }

    #[cfg(test)]
    fn record_for_test(&self, bot: &str, port: u16) {
        let secrets = Secrets::generate().unwrap();
        self.running.lock().unwrap().insert(
            bot.to_string(),
            Running {
                port,
                secrets,
                last_use: Instant::now(),
                viewers: 0,
                viewed: false,
                tools: 0,
                generation: self.generations.fetch_add(1, Ordering::Relaxed) + 1,
            },
        );
    }
}

struct Held {
    boxes: Arc<Boxes>,
    bot: String,
    viewer: bool,
    /// None when there was no box to count on.
    generation: Option<u64>,
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(generation) = self.generation {
            self.boxes.count_down(&self.bot, self.viewer, generation);
        }
    }
}

/// A running Chrome-mode tool session (`Boxes::start_chrome_tool`). Dropping it ends the session's endpoint
/// secret (unless a newer session's replaced it), gives the container 5 s to end on its own after its stdin
/// closed, then reconciles its durable cleanup obligation.
pub(crate) struct ChromeTool {
    child: Option<runtime::RuntimeChild>,
    secret: String,
    boxes: Arc<Boxes>,
    data: PathBuf,
    bot: String,
    generation: u64,
    /// None for a test's `ChromeSpawn`.
    session: Option<String>,
}

/// Never prints the secret.
impl std::fmt::Debug for ChromeTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChromeTool(..)")
    }
}

impl ChromeTool {
    /// Whether its session still holds the endpoint: a newer session, a switch to the box, an unpair or a new
    /// holder (`chrome::endpoint::revoke_all`) ends it.
    pub(crate) fn current(&self) -> bool {
        chrome::endpoint::admits(&self.boxes.chrome, &self.secret)
    }
}

impl Drop for ChromeTool {
    fn drop(&mut self) {
        chrome::endpoint::revoke(&self.boxes.chrome, &self.secret);
        let Some(mut child) = self.child.take() else {
            return;
        };
        // Outside a runtime the child is killed by its own drop, and nothing more can be done.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (boxes, data, bot, generation, session) = (
            self.boxes.clone(),
            self.data.clone(),
            self.bot.clone(),
            self.generation,
            self.session.take(),
        );
        handle.spawn(async move {
            let finished = matches!(
                tokio::time::timeout(CHROME_TOOL_EXIT, child.child.wait()).await,
                Ok(Ok(status)) if status.success()
            );
            drop(child);
            {
                let lock = boxes.start_lock(&bot);
                let _held = lock.lock().await;
                let mut tools = boxes.chrome_tools.lock().unwrap();
                if tools.get(&bot).is_some_and(|(current, _)| *current == generation) {
                    tools.remove(&bot);
                }
            }
            if let Some(session) = session {
                if finished && let Err(why) = cleanup::chrome_create_finished(&data, &bot, &session) {
                    eprintln!("Could not record Chrome tool completion for {bot}: {why}");
                }
                boxes.retry_chrome(&data, Some(&bot), &mut CleanupPass::default()).await;
            }
        });
    }
}

/// One saved password to write into a box's Chrome (`Boxes::import_logins`).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Login {
    pub url: String,
    pub username: String,
    pub password: String,
}

/// Never prints the values.
impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Login(..)")
    }
}

/// What an import did: logins new to the profile, and known ones whose password changed.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub(crate) struct Imported {
    pub added: usize,
    pub updated: usize,
}

pub(crate) const MAX_FILE_BYTES: usize = 250 * 1024 * 1024;
pub(crate) const MAX_TOTAL_FILES_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) fn valid_box_filename(name: &str) -> bool {
    !name.trim().is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with(".swarmhub-tmp-")
        && name.len() <= 255
        && !name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\'))
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct BoxFile {
    pub name: String,
    pub size: u64,
    pub modified_ms: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct BoxFileList {
    pub files: Vec<BoxFile>,
    pub total_bytes: u64,
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
}

impl BoxFileList {
    pub(crate) fn empty() -> Self {
        Self {
            files: Vec::new(),
            total_bytes: 0,
            max_file_bytes: MAX_FILE_BYTES as u64,
            max_total_bytes: MAX_TOTAL_FILES_BYTES,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FilesError {
    NotFound,
    TooLarge,
    QuotaExceeded,
    InvalidFile,
    Unavailable(String),
}

impl FilesError {
    fn from_helper(why: String) -> Self {
        match why.trim() {
            "NOT_FOUND" => Self::NotFound,
            "TOO_LARGE" => Self::TooLarge,
            "QUOTA_EXCEEDED" => Self::QuotaExceeded,
            "INVALID_FILE" => Self::InvalidFile,
            _ => Self::Unavailable(why),
        }
    }
}

/// Kept only for its `Drop`, which counts the watcher down.
pub(crate) struct ViewerHeld(#[allow(dead_code)] Held);
/// Kept only for its `Drop`, which counts the connection down.
pub(crate) struct ToolHeld(#[allow(dead_code)] Held);

// MARK: For the bridge

pub(crate) fn data(w: &Workspace) -> &Path {
    w.history.file().parent().unwrap_or(Path::new("."))
}

/// Queues a wake notice in `bot_outbox` for the current Browser Box holder bot (if it exists, matches
/// `expected_bot` when given, is not sleeping, and has no identical pending notice yet), then wakes `desk`.
pub(crate) fn notify_holder(
    history: &crate::history::History,
    data: &Path,
    expected_bot: Option<&str>,
    text: &str,
) -> bool {
    let queued = crate::bots::write(history, |ctx| {
        let Some(holder) = holder(ctx.db, data)? else {
            return Ok(false);
        };
        if expected_bot.is_some_and(|expected| holder.id != expected) || holder.sleeping {
            return Ok(false);
        }
        let duplicate: bool = ctx.db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM bot_outbox
                WHERE bot=?1 AND cause='note' AND state='pending' AND text=?2
            )",
            rusqlite::params![holder.id, text],
            |row| row.get(0),
        )?;
        if duplicate {
            return Ok(false);
        }
        crate::bots::rules::post(
            ctx,
            crate::bots::rules::Post {
                bot: &holder.id,
                text,
                cause: "note",
                ..crate::bots::rules::Post::default()
            },
        )?;
        Ok(true)
    });
    match queued {
        Ok(true) => {
            crate::bots::desk::kick();
            true
        }
        _ => false,
    }
}

async fn prepare_screen(w: &Workspace, bot: &str, existing_only: bool) -> Result<Vec<u8>, String> {
    let data = data(w);
    if !enabled(data) {
        return Err(OFF.into());
    }
    let boxes = &w.browser_boxes;
    boxes.check_present(bot)?;
    if let Some((_, secrets)) = boxes.running(bot) {
        return Ok(secrets.digest());
    }
    if existing_only {
        return Err("The browser session has ended.".into());
    }
    boxes.ensure(data, bot).await.map(|(_, secrets)| secrets.digest())
}

/// Never run the tool connection's stop-and-recreate recovery for a screen.
/// Bind the single-use grant to the exact workspace door prepared at issue time.
pub(crate) async fn connect_screen(
    w: &Workspace, bot: &str, service: Service, door: &[u8],
) -> Result<(TcpStream, ViewerHeld), String> {
    let boxes = &w.browser_boxes;
    let data = data(w);
    let op = match service {
        Service::View => "screen_view",
        Service::Control => "screen_control",
        Service::ViewH264 => "screen_view_h264",
        Service::ControlH264 => "screen_control_h264",
        Service::Tool => "screen_tool",
    };
    let started = std::time::Instant::now();
    let result = boxes.open_screen(data, bot, service, door).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let watchdog = w.history.bots_cache().live_watchdog();
    if elapsed_ms > watchdog.browser_box_hang_warn_ms() {
        watchdog.record_browser_box_hang(bot, op, elapsed_ms);
    }
    result
}

pub(crate) async fn import_logins(w: &Workspace, bot: &str, logins: &[Login]) -> Result<Imported, String> {
    w.browser_boxes.import_logins(data(w), bot, logins).await
}

pub(crate) async fn list_files(w: &Workspace, bot: &str) -> Result<BoxFileList, FilesError> {
    w.browser_boxes.list_files(data(w), bot).await
}

pub(crate) async fn read_file(w: &Workspace, bot: &str, name: &str) -> Result<Vec<u8>, FilesError> {
    w.browser_boxes.read_file(data(w), bot, name).await
}

pub(crate) async fn write_file(
    w: &Workspace,
    bot: &str,
    name: &str,
    bytes: Vec<u8>,
) -> Result<BoxFile, FilesError> {
    w.browser_boxes.write_file(data(w), bot, name, bytes).await
}

pub(crate) async fn delete_file(w: &Workspace, bot: &str, name: &str) -> Result<(), FilesError> {
    w.browser_boxes.delete_file(data(w), bot, name).await
}

/// Persist manual handback even if the bridge exits before another tool call.
pub(crate) fn handed_back(data: &Path, bot: &str, seq: u64) -> Result<(), String> {
    if let Some(wait) = cleanup::handoff(data, bot)?
        && seq > wait.handback_seq
    {
        cleanup::release(data, bot, &wait)?;
    }
    Ok(())
}

pub(crate) async fn stop(w: &Workspace, bot: &str, remove_volume: bool) -> Result<(), String> {
    w.browser_boxes.stop(data(w), bot, remove_volume).await
}

/// The deletion transaction marked the bot's row. A restart or the next sweep can retry it.
pub(crate) fn finish_bot_removal(w: Workspace, bot: String) {
    tokio::spawn(async move {
        let boxes = &w.browser_boxes;
        let data = data(&w);
        let setup = setup::lifecycle_guard(data, false).await;
        let lock = boxes.start_lock(&bot);
        let _guard = lock.lock().await;
        secrets::forget(data, &bot);
        card_guard::forget(data, &bot);
        keys::forget(data, &bot);
        boxes.cancel_page_watch(&bot);
        boxes.stop_webauthn(&bot);
        let _setup = match setup {
            Ok(guard) => guard,
            Err(why) => {
                eprintln!("Browser profile cleanup for {bot} is pending: {why}");
                return;
            }
        };
        // A re-registered bot may already have drained this exact obligation and started afresh.
        if matches!(cleanup::record(data, &bot), Ok(Some(r)) if r.pending && r.deleted)
            && let Err(why) = boxes.stop_on_binding(data, &bot, true, Some(&mut CleanupPass::default())).await
            && why != CLEANUP_DEFERRED
        {
            eprintln!("Browser profile cleanup for {bot} is pending: {why}");
        }
    });
}

pub(crate) fn state(w: &Workspace, bot: &str) -> &'static str {
    w.browser_boxes.state(data(w), bot)
}

/// Connects to Chrome's DevTools Protocol inside the given bot's running Browser Box container.
/// Used by browser-bridged integrations (such as Personal Facebook Messenger) to inspect and
/// drive tabs inside the user's Browser Box without storing plaintext credentials.
pub(crate) async fn connect_cdp_for_bot(
    data: &Path,
    bot_id: &str,
) -> Result<keys::CdpStream, String> {
    if !enabled(data) {
        return Err(OFF.into());
    }
    runtime::valid_bot(bot_id)?;
    let set = settings(data);
    let runtime = configured_runtime(&program_folders(), &set).await?;
    let owner = runtime::Owner::existing(data, bot_id)?;
    keys::connect_via_docker(&runtime, &owner.box_name()).await
}

/// Whether `bot` may have a box: it is registered and it is the bot that has the browser (`holder`).
pub(crate) fn present(history: crate::history::History, folder: PathBuf) -> Present {
    Arc::new(move |bot| {
        // Off the writer's lock, like `routes::known`: opening a screen asks this twice.
        let found = history.reader().map_err(|_| ()).and_then(|db| {
            Ok((crate::bots::one(&db, bot).map_err(|_| ())?, holder(&db, &folder).map_err(|_| ())?))
        });
        match found {
            Ok((Some(_), Some(holder))) if holder.id == bot => Ok(()),
            Ok((Some(_), holder)) => Err(not_holder(holder.as_ref())),
            Ok((None, _)) => Err(REMOVED.into()),
            Err(()) => Err(UNREADABLE.into()),
        }
    })
}

/// Last direct send or delivered bot chat per agent. Durable handoffs can outlive this cache.
static PERSON_WROTE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, i64>>> =
    std::sync::LazyLock::new(Default::default);

/// The person sent `agent` a message. Nothing else marks this: a routine's run, a launch,
/// a bot's own message, a goal or plan step all write tasks too, and none of them is the person asking.
pub(crate) fn person_wrote(agent: &str) -> i64 {
    let at = crate::history::now();
    person_wrote_at(agent, at);
    at
}

/// A delayed delivery must not overwrite a newer send.
pub(crate) fn person_wrote_at(agent: &str, created_at_ms: i64) {
    if let Ok(mut wrote) = PERSON_WROTE.lock() {
        let latest = wrote.entry(agent.to_owned()).or_insert(created_at_ms);
        *latest = (*latest).max(created_at_ms);
    }
}

/// Cancels any active Browser Box page watch armed at or before `written_at_ms` for the bot matching
/// `bot_id` (if known) or `agent_name`. Called when a human message is delivered to avoid duplicate
/// page-change wakes without cancelling a newer watch armed after the message was created.
pub(crate) fn cancel_page_watch_for_agent(
    w: &Workspace,
    bot_id: Option<&str>,
    agent_name: &str,
    written_at_ms: i64,
) {
    if let Some(id) = bot_id {
        w.browser_boxes.cancel_page_watch_at(id, written_at_ms);
        return;
    }
    let Ok(db) = w.history.reader() else {
        return;
    };
    if let Ok(bots) = crate::bots::all(&db)
        && let Some(bot) = bots
            .iter()
            .find(|b| b.agent_name == agent_name || b.name == agent_name)
    {
        w.browser_boxes.cancel_page_watch_at(&bot.id, written_at_ms);
    }
}

/// Whether the person wrote to the bot since a moment (`person_wrote`).
pub(crate) fn asked(history: crate::history::History) -> Asked {
    Arc::new(move |bot, since_ms| {
        let Ok(db) = history.db() else { return ("The bot".into(), false) };
        let Ok(Some(found)) = crate::bots::one(&db, bot) else { return ("The bot".into(), false) };
        let wrote = PERSON_WROTE
            .lock()
            .is_ok_and(|wrote| wrote.get(&found.agent_name).is_some_and(|at| *at >= since_ms));
        // A restart loses the cache but keeps both the handoff and the delivery.
        // Compare with the caller's own cutoff (handoff or Take Control).
        let asked = wrote || db.query_row(
            "SELECT EXISTS(SELECT 1 FROM person_pending
             WHERE bot=?1 AND bot_message=1 AND state='delivered' AND created_at_ms>=?2)",
            rusqlite::params![found.id, since_ms],
            |row| row.get::<_, bool>(0),
        ).unwrap_or(false);
        (found.name, asked)
    })
}

/// Each bot's browser mode from the store (`chrome::mode`). A missing key reads as the box; a store that cannot
/// be read (a poisoned lock, an SQL error) is `chrome::MODE_UNREADABLE`, so the relay refuses the call rather
/// than start the box for a bot that may be in Chrome mode.
pub(crate) fn mode_of(history: crate::history::History) -> chrome::ModeOf {
    Arc::new(move |bot| {
        history
            .db()
            .ok()
            .and_then(|db| chrome::mode(&db, bot).ok())
            .ok_or_else(|| chrome::MODE_UNREADABLE.to_string())
    })
}

/// Opens the agents' browser socket and Chrome's CDP endpoint (`cdp.sock`), stops unheld boxes left by an earlier
/// run (starts wait for that), then stops idle boxes every minute.
pub(crate) fn start_serving(w: Workspace) {
    w.browser_boxes.set_present(present(w.history.clone(), data(&w).to_path_buf()));
    w.browser_boxes.set_asked(asked(w.history.clone()));
    let history = w.history.clone();
    w.browser_boxes.set_zone(Arc::new(move || {
        let db = history.db().ok()?;
        crate::bots::Settings::load(&db).ok().map(|set| set.timezone)
    }));
    let notify_history = w.history.clone();
    let notify_data = data(&w).to_path_buf();
    w.browser_boxes.set_notify(Arc::new(move |bot, text| {
        notify_holder(&notify_history, &notify_data, Some(bot), text)
    }));
    let _ = w.browser_boxes.mode_of.set(mode_of(w.history.clone()));
    // Taken before the socket opens: no start can run until the leftovers are gone.
    let cleanup = w.browser_boxes.cleanup_at_start(data(&w).to_path_buf());
    let relay_workspace = w.clone();
    tokio::spawn(async move {
        if let Err(error) = relay::listen(relay_workspace).await {
            eprintln!("SwarmHub agents have no browser tool: {error}");
        }
    });
    if let Err(error) = chrome::endpoint::listen(data(&w), w.browser_boxes.chrome.clone()) {
        eprintln!("The person's Chrome cannot be a bot's browser: {error}");
    }
    tokio::spawn(async move {
        cleanup.await;
        if let Err(why) = w.browser_boxes.fetch_image(data(&w)).await {
            eprintln!("Browser box image: {why}");
        }
        loop {
            tokio::time::sleep(SWEEP_EVERY).await;
            w.browser_boxes.sweep(data(&w)).await;
            w.browser_boxes.renew_daemon_check(data(&w)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn lan_requires_canonical_private_endpoints_and_excludes_the_host() {
        let deny = deny_list(&["192.168.0.2".into(), "::ffff:10.0.0.1".into()]);
        validate_lan("", &[]).unwrap();
        validate_lan("192.168.0.1:80,172.16.0.1:65535,10.1.1.1:1", &deny).unwrap();
        assert!(validate_lan("192.168.0.1:80", &[]).is_err());
        for bad in [
            "192.168.0.2:80", "10.0.0.1:80", "127.0.0.1:80", "0.0.0.0:80", "169.254.169.254:80",
            "100.64.0.1:80", "224.1.1.1:80", "192.168.0.255:80", "8.8.8.8:443", "[::1]:80",
            "[fd00:ec2::254]:80", "router:80", "10.0.0.*:80", "10.0.0.1/24:80", "10.0.0.2",
            "10.0.0.2:0", "10.0.0.2:080", "10.0.0.2:65536", "10.0.0.2:80-81", "10.0.0.2:80,",
        ] {
            assert!(validate_lan(bad, &deny).is_err(), "{bad}");
        }
    }

    #[test]
    fn settings_default_off_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!enabled(dir.path()));
        assert_eq!(settings(dir.path()), Settings::default());
        let saved = Settings {
            enabled: true,
            runtime: Some(Kind::Podman),
            rootful_ok: true,
            daemon: None,
            docker: None,
            bot: Some("ana".into()),
            bot_by: Some("the person".into()),
            bot_at_ms: Some(5),
            allow_lan_endpoints: String::new(),
            pairing_revision: 0,
        };
        save(dir.path(), &saved).unwrap();
        assert!(enabled(dir.path()));
        assert_eq!(settings(dir.path()), saved);
        let mode = fs::metadata(dir.path().join(SETTINGS_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn the_door_connection_sends_without_delay() {
        let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = door.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = door.accept().await.unwrap();
            let mut line = [0u8; 16];
            let _ = s.read(&mut line).await;
            s.write_all(b"OK\n").await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let stream = knock(port, "secret").await.unwrap();
        assert!(stream.nodelay().unwrap());
    }

    #[test]
    fn the_box_hides_the_no_sandbox_bar_and_smooth_scrolling() {
        let init = include_str!("../browser-box/box-init.sh");
        // The container is the sandbox (see box-init.sh); the bar only tells the person to worry.
        assert!(init.contains("  --no-sandbox\n") && init.contains("  --test-type\n"));
        assert!(init.contains("  --disable-smooth-scrolling\n"));
        // The mouse tools (browser_mouse_wheel scrolls an inner panel) need `--caps vision`.
        assert!(init.contains("playwright-mcp --caps vision --cdp-endpoint"));
    }

    #[test]
    fn the_box_has_webgl_and_speaks_the_servers_language() {
        let init = include_str!("../browser-box/box-init.sh");
        // Chrome no longer falls back to SwiftShader for WebGL on its own; without WebGL a captcha fails.
        assert!(init.contains("  --use-angle=swiftshader\n") && init.contains("  --enable-unsafe-swiftshader\n"));
        // Languages come from the bridge (`runtime::Locale`), not from the image.
        assert!(init.contains("--lang=\"$SWARMHUB_LANG\""));
        assert!(init.contains("SWARMHUB_ACCEPT_LANGUAGES"));
        let dockerfile = include_str!("../browser-box/Dockerfile");
        assert!(dockerfile.contains(" tzdata "), "TZ needs the zone files");
    }

    #[test]
    fn unreadable_settings_fall_back_to_off() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(SETTINGS_FILE), "not json").unwrap();
        assert!(!enabled(dir.path()));
    }

    #[test]
    fn only_a_message_from_the_person_counts_as_asking() {
        use crate::bots::testing;
        let (_scratch, history) = testing::journal(&["Visor"]);
        let launch = testing::session(&history, "Visor", "fixture-terminal");
        let id = testing::id_of("Visor");
        let asked = asked(history.clone());
        let since = crate::history::now() - 1;
        let db = history.db().unwrap();
        let agent: String = db.query_row("SELECT agent FROM journal WHERE launch_key=?1", [&launch], |r| r.get(0)).unwrap();
        // A launch row, a routine's run, a bot's own message (before and after its outbox row links it).
        db.execute("UPDATE journal SET at_ms=?1 WHERE launch_key=?2", rusqlite::params![crate::history::now(), launch]).unwrap();
        for text in ["Routine: check the inbox", "From Shop: done"] {
            db.execute(
                "INSERT INTO journal (core_id,agent,kind,state,text,at_ms) VALUES ('core',?1,'task','sent',?2,?3)",
                rusqlite::params![agent, text, crate::history::now()],
            ).unwrap();
        }
        let task: i64 = db.query_row("SELECT max(id) FROM journal", [], |r| r.get(0)).unwrap();
        db.execute(
            "INSERT INTO routine_runs (routine,kind,at_ms,state,task_id) SELECT id,'webhook',0,'sent',?1 FROM routines LIMIT 1",
            [task],
        ).unwrap();
        drop(db);
        assert_eq!(asked(&id, since), ("Visor".into(), false));
        person_wrote(&agent);
        person_wrote_at(&agent, since - 1);
        assert_eq!(asked(&id, since), ("Visor".into(), true));
        // Only since the take-over began.
        assert!(!asked(&id, crate::history::now() + 1).1);
    }

    #[test]
    fn the_box_locale_follows_the_servers_zone() {
        let boxes = Boxes::default();
        assert_eq!(boxes.locale(), runtime::Locale::for_zone("UTC"));
        boxes.set_zone(Arc::new(|| Some("Europe/Warsaw".into())));
        assert_eq!(boxes.locale().zone, "Europe/Warsaw");
        assert_eq!(boxes.locale().languages, ["pl-PL", "pl", "en-US", "en"]);
    }

    #[test]
    fn image_constant_is_set() {
        assert!(!IMAGE.is_empty());
    }

    #[test]
    fn holder_write_waits_for_the_settings_read_modify_write() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        save(data, &Settings { enabled: true, ..Settings::default() }).unwrap();

        std::thread::scope(|scope| {
            let (entered, starting) = std::sync::mpsc::channel();
            let (done, finished) = std::sync::mpsc::channel();
            update_settings(data, |set| {
                scope.spawn(move || {
                    entered.send(()).unwrap();
                    done.send(set_holder(data, Some("ana"), "test")).unwrap();
                });
                starting.recv().unwrap();
                assert_eq!(
                    finished.recv_timeout(Duration::from_millis(100)).unwrap_err(),
                    std::sync::mpsc::RecvTimeoutError::Timeout,
                );
                set.enabled = false;
                set.pairing_revision += 1;
                true
            })
            .unwrap();
            finished.recv().unwrap().unwrap();
        });

        let set = settings(data);
        assert!(!set.enabled);
        assert_eq!(set.pairing_revision, 1);
        assert_eq!(set.bot.as_deref(), Some("ana"));
    }

}

#[cfg(test)]
pub(crate) mod lifecycle_tests {
    use super::*;
    use std::{
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    struct Fake {
        dir: tempfile::TempDir,
        boxes: Arc<Boxes>,
        knocks: Arc<Mutex<Vec<String>>>,
    }

    impl Fake {
        fn data(&self) -> PathBuf {
            self.dir.path().join("data")
        }
        fn log(&self) -> Vec<String> {
            fs::read_to_string(self.dir.path().join("log"))
                .unwrap_or_default()
                .lines()
                .filter(|l| !l.starts_with("info ") && !l.starts_with("context "))
                .map(str::to_string)
                .collect()
        }
        fn owner(&self, bot: &str) -> runtime::Owner {
            runtime::Owner::new(&self.data(), bot).unwrap()
        }
        fn present(&self, kind: &str, name: &str) -> bool {
            self.dir
                .path()
                .join("fake-docker")
                .join(format!("{kind}-{name}.json"))
                .is_file()
        }
        fn env_log(&self) -> String {
            fs::read_to_string(self.dir.path().join("envlog")).unwrap_or_default()
        }
    }

    /// A fake container CLI that logs its argv, plus a fake door that answers `OK` to any knock.
    /// `before` runs first in the script, after logging, and may answer or fail a command.
    async fn fake(enabled: bool, before: &str) -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = door.local_addr().unwrap().port();
        let knocks = Arc::new(Mutex::new(Vec::new()));
        let seen = knocks.clone();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = door.accept().await else { return };
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(socket);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.is_ok() {
                        seen.lock().unwrap().push(line.trim_end().to_string());
                        let _ = reader.get_mut().write_all(b"OK\n").await;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                });
            }
        });
        let bin = fake_cli(dir.path(), port, before);
        fake_cleanup_db(&dir.path().join("data"));
        if enabled {
            runtime::initialize_workspace(&dir.path().join("data")).unwrap();
            save(
                &dir.path().join("data"),
                &Settings {
                    enabled: true,
                    rootful_ok: true,
                    daemon: runtime::fixture_daemon(),
                    ..Settings::default()
                },
            )
            .unwrap();
        }
        let boxes = Arc::new(Boxes::with_folders(vec![bin]));
        Fake { dir, boxes, knocks }
    }

    /// Writes a fake `docker` into `<dir>/bin` that logs its argv to `<dir>/log` and answers `port`
    /// with `127.0.0.1:<port>`; also creates `<dir>/data`. Returns the bin folder.
    pub(crate) fn fake_cli(dir: &Path, port: u16, before: &str) -> PathBuf {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(dir.join("data")).unwrap();
        let log = dir.join("log");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/browser_box_docker.py");
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> '{log}'
if [ "$1" = context ]; then
    printf 'default\nunix:///fixture.sock\n'
    exit 0
fi
{before}
if [ "$1" = info ]; then
    printf 'fixture\n[]\n'
    exit 0
fi
export SWARMHUB_FAKE_DIR='{root}' SWARMHUB_FAKE_PORT='{port}'
case "$1 $2" in
    "container inspect"|"volume inspect"|"network inspect")
        file="$SWARMHUB_FAKE_DIR/fake-docker/$1-$3.json"
        if [ -f "$file" ]; then
            printf '['; cat "$file"; printf ']\n'; exit 0
        fi
        printf 'Error response from daemon: No such %s: %s\n' "$1" "$3" >&2
        exit 1 ;;
    "image inspect"|"network connect"|pull\ *) exit 0 ;;
    port\ *) printf '127.0.0.1:%s\n' "$SWARMHUB_FAKE_PORT"; exit 0 ;;
esac
exec python3 -S '{fixture}' "$@"
"#,
            log = log.display(),
            root = dir.display(),
            fixture = fixture.display(),
        );
        let program = bin.join("docker");
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    pub(super) fn fake_cleanup_db(data: &Path) {
        let conn = rusqlite::Connection::open(data.join("workspace.sqlite3")).unwrap();
        conn.execute_batch(include_str!("migrate-browser-box-cleanup.sql"))
            .unwrap();
        conn.execute_batch(include_str!("migrate-browser-chrome-cleanup.sql"))
            .unwrap();
        conn.execute_batch(include_str!("migrate-browser-box-handoff.sql"))
            .unwrap();
    }

    fn position(log: &[String], start: &str) -> usize {
        log.iter()
            .position(|l| l.starts_with(start))
            .unwrap_or_else(|| panic!("no {start:?} in {log:#?}"))
    }

    /// The next line the Chrome tool's container wrote (the fixture echoes its stdin), without its newline.
    async fn next_line(out: &mut BufReader<tokio::process::ChildStdout>) -> String {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(10), out.read_line(&mut line))
            .await
            .expect("a line within the wait")
            .unwrap();
        line.strip_suffix('\n').expect("a whole line").to_string()
    }

    async fn gone_within(f: &Fake, name: &str) {
        for _ in 0..200 {
            if !f.present("container", name) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{name} was not removed: {:#?}", f.log());
    }

    #[tokio::test]
    async fn a_chrome_tool_reads_the_minted_secret_first_on_stdin() {
        let f = fake(true, "").await;
        let (mut stdin, stdout, tool) = f.boxes.start_chrome_tool(&f.data(), "ana").await.unwrap();
        let mut out = BufReader::new(stdout);
        let secret = next_line(&mut out).await;
        assert_eq!(secret.len(), 64);
        assert!(chrome::endpoint::admits(&f.boxes.chrome, &secret));
        assert_eq!(cleanup::chrome_jobs(&f.data()).unwrap().len(), 1);
        // The MCP traffic follows on the same stdin.
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1}\n")
            .await
            .unwrap();
        assert_eq!(next_line(&mut out).await, "{\"jsonrpc\":\"2.0\",\"id\":1}");
        let log = f.log();
        let name = f.owner("ana").chrome_name();
        let run = &log[position(&log, &format!("run -i --rm --name {name} "))];
        assert!(run.contains(" -e SWARMHUB_MODE=remote-chrome "), "{run}");
        assert!(
            run.contains(&format!(
                " {}:/run/swarmhub:ro --label io.swarmhub.browser.chrome-session=",
                chrome::endpoint::socket_dir(&f.data()).display()
            )) && run.ends_with(" local/swarmhub-browser:dev"),
            "{run}"
        );
        // A leftover tool of the bot is looked for (and removed) before the run.
        assert!(position(&log, &format!("container inspect {name}")) < position(&log, "run -i"));
        // The secret is in no command line.
        assert!(!log.iter().any(|l| l.contains(&secret)), "{log:#?}");
        drop((stdin, out, tool));
    }

    #[tokio::test]
    async fn uncertain_chrome_create_survives_restart_and_daemon_outage() {
        let f = fake(true, r#"if [ -f "$(dirname "$0")/offline" ]; then
            echo 'Cannot connect to the Docker daemon' >&2; exit 1
        fi"#).await;
        let data = f.data();
        let owner = f.owner("ana");
        let runtime = f.boxes.runtime().await.unwrap();
        let daemon = runtime.daemon.as_deref().unwrap();
        let old = "old-session";
        let newer = "newer-session";
        let name = owner.chrome_name();
        // The journal write precedes submission. A lost CLI leaves no evidence
        // about whether Docker will materialize the create.
        cleanup::remember_binding(&data, "ana", daemon).unwrap();
        cleanup::begin_chrome(&data, "ana", old, daemon).unwrap();
        f.boxes.retry_chrome(&data, None, &mut CleanupPass::default()).await;
        assert_eq!(cleanup::chrome_jobs(&data).unwrap().len(), 1);
        assert!(setup::stop_all(&data, &f.boxes.folders()).await.is_err());

        let offline = f.dir.path().join("bin/offline");
        fs::write(&offline, "").unwrap();
        let restarted = Boxes::with_folders(f.boxes.folders());
        restarted.adopt_or_stop(&data).await;
        assert_eq!(cleanup::chrome_jobs(&data).unwrap().len(), 1);
        fs::remove_file(&offline).unwrap();
        restarted.cleanup_retry.lock().await.retry_at = Some(tokio::time::Instant::now());
        restarted.sweep(&data).await;
        assert_eq!(cleanup::chrome_jobs(&data).unwrap().len(), 1);

        let create = |session: &str| {
            let mut args = runtime.run_chrome_tool(&owner, "fixture", &data.join("browser-chrome"));
            args.splice(args.len() - 1..args.len() - 1, [
                "--label".into(), format!("{}={session}", runtime::CHROME_SESSION).into(),
            ]);
            args
        };
        runtime.exec(create(newer)).await.unwrap();
        restarted.sweep(&data).await;
        assert_eq!(runtime.chrome_session(&owner).await.unwrap().flatten().as_deref(), Some(newer));
        assert_eq!(cleanup::chrome_jobs(&data).unwrap().len(), 1);
        assert!(runtime.remove_chrome_session(&owner, newer).await.unwrap());

        runtime.exec(create(old)).await.unwrap();
        restarted.sweep(&data).await;
        assert!(!f.present("container", &name));
        assert!(cleanup::chrome_jobs(&data).unwrap().is_empty());
    }

    #[test]
    fn cleanup_retry_caps_delays_and_deduplicates_an_outage() {
        let mut retry = CleanupRetry::default();
        let start = tokio::time::Instant::now();
        for (index, seconds) in [30, 60, 120, 240, 480, 960, 1800, 1800].into_iter().enumerate() {
            let now = retry.retry_at.unwrap_or(start);
            assert_eq!(retry.failed(now, "daemon down"), index == 0);
            assert_eq!(retry.retry_at, Some(now + Duration::from_secs(seconds)));
        }
        assert!(retry.failed(start, "daemon unreachable at a different socket"));
        assert!(!retry.failed(start, "daemon unreachable at a different socket"));
    }

    #[tokio::test]
    async fn cleanup_pass_shares_discovery_across_boxes_chrome_and_legacy() {
        let f = fake(true, "").await;
        let data = f.data();
        let daemon = runtime::fixture_daemon().unwrap();
        for bot in ["ana", "bea"] {
            cleanup::begin(&data, bot, &daemon, false, false).unwrap();
        }
        cleanup::begin_chrome(&data, "ana", "old", &daemon).unwrap();
        f.boxes.sweep(&data).await;
        let log = fs::read_to_string(f.dir.path().join("log")).unwrap();
        assert_eq!(log.lines().filter(|l| l.starts_with("context inspect")).count(), 1, "{log}");
        assert!(log.lines().any(|l| l.starts_with("ps ")), "{log}");
        assert!(cleanup::pending(&data).unwrap().is_empty());
    }

    #[tokio::test]
    async fn cleanup_command_timeout_after_info_backs_off_until_real_recovery() {
        let f = fake(true, r#"if [ "$1" = ps ] && [ -f "$(dirname "$0")/hang" ]; then
            echo 'Docker command timed out after 30 seconds.' >&2; exit 1
        fi"#).await;
        let data = f.data();
        let hang = f.dir.path().join("bin/hang");
        let log = f.dir.path().join("log");
        cleanup::begin_chrome(&data, "ana", "old", &runtime::fixture_daemon().unwrap()).unwrap();
        fs::write(&hang, "").unwrap();
        for failures in 1..=2 {
            f.boxes.sweep(&data).await;
            let calls = fs::read_to_string(&log).unwrap();
            f.boxes.sweep(&data).await;
            assert_eq!(fs::read_to_string(&log).unwrap(), calls);
            let mut retry = f.boxes.cleanup_retry.lock().await;
            assert_eq!(retry.failures, failures);
            retry.retry_at = Some(tokio::time::Instant::now());
        }
        fs::remove_file(hang).unwrap();
        f.boxes.sweep(&data).await;
        assert!(f.boxes.cleanup_retry.lock().await.retry_at.is_none());
    }

    #[tokio::test]
    async fn automatic_cleanup_shares_an_outage_probe_and_resets_after_recovery() {
        let f = fake(true, r#"if [ -f "$(dirname "$0")/offline" ]; then
            echo 'Cannot connect to the Docker daemon' >&2; exit 1
        fi"#).await;
        let data = f.data();
        let offline = f.dir.path().join("bin/offline");
        let log = f.dir.path().join("log");
        f.boxes.ensure(&data, "ana").await.unwrap();
        fs::write(&offline, "").unwrap();
        assert!(f.boxes.stop(&data, "ana", false).await.is_err());
        f.boxes.sweep(&data).await;
        let probes = fs::read_to_string(&log).unwrap();
        f.boxes.sweep(&data).await;
        assert_eq!(fs::read_to_string(&log).unwrap(), probes);
        {
            let mut retry = f.boxes.cleanup_retry.lock().await;
            assert_eq!(retry.failures, 1);
            assert!(retry.last_error.as_deref().is_some_and(daemon_unavailable));
            retry.retry_at = Some(tokio::time::Instant::now());
        }
        fs::remove_file(&offline).unwrap();
        f.boxes.sweep(&data).await;
        assert!(f.boxes.cleanup_retry.lock().await.retry_at.is_none());
        assert!(!cleanup::record(&data, "ana").unwrap().unwrap().pending);
    }

    #[tokio::test]
    async fn legacy_chrome_cleanup_recovers_after_outage_and_empty_discovery() {
        let f = fake(true, r#"if [ -f "$(dirname "$0")/offline" ]; then
            echo 'Cannot connect to the Docker daemon' >&2; exit 1
        fi"#).await;
        let data = f.data();
        let owner = f.owner("ana");
        let runtime = f.boxes.runtime().await.unwrap();
        let foreign_data = f.dir.path().join("foreign");
        fs::create_dir(&foreign_data).unwrap();
        let foreign = runtime::Owner::new(&foreign_data, "ana").unwrap();
        runtime.exec(runtime.run_chrome_tool(&foreign, "fixture", &foreign_data)).await.unwrap();

        let offline = f.dir.path().join("bin/offline");
        fs::write(&offline, "").unwrap();
        let restarted = Boxes::with_folders(f.boxes.folders());
        restarted.adopt_or_stop(&data).await;
        restarted.sweep(&data).await;
        fs::remove_file(&offline).unwrap();
        restarted.cleanup_retry.lock().await.retry_at = Some(tokio::time::Instant::now());
        restarted.sweep(&data).await;
        assert!(!f.present("container", &owner.chrome_name()));
        assert!(cleanup::chrome_jobs(&data).unwrap().is_empty());

        // The pre-upgrade create only becomes visible after the first healthy sweep.
        runtime.exec(runtime.run_chrome_tool(&owner, "fixture", &data.join("browser-chrome"))).await.unwrap();
        fs::write(&offline, "").unwrap();
        restarted.sweep(&data).await;
        assert!(f.present("container", &owner.chrome_name()));
        fs::remove_file(&offline).unwrap();
        restarted.cleanup_retry.lock().await.retry_at = Some(tokio::time::Instant::now());
        restarted.sweep(&data).await;
        assert!(!f.present("container", &owner.chrome_name()));
        assert!(f.present("container", &foreign.chrome_name()));
    }

    #[tokio::test]
    async fn daemon_replacement_preserves_discovery_for_an_empty_legacy_workspace() {
        let f = fake(true, r#"if [ "$1" = info ] && [ "$DOCKER_HOST" = unix:///replacement.sock ]; then
            printf 'replacement\n[]\n'; exit 0
        fi"#).await;
        let data = f.data();
        let _owner = f.owner("ana");
        let folders = f.boxes.folders();
        setup::disable(&data, &folders, f.boxes.image()).await.unwrap();
        let original = settings(&data);
        assert!(cleanup::daemons(&data).unwrap().is_empty());
        let target = runtime::DockerTarget::Host("unix:///replacement.sock".into());
        let why = setup::enable_selected(
            &data, &folders, f.boxes.image(), setup::RootfulApproval::LocalCli,
            Some(&target), None, None, &mut |_| {},
        ).await.unwrap_err();
        assert!(why.contains("delayed Chrome tools"), "{why}");
        assert_eq!(settings(&data), original);
    }

    #[tokio::test]
    async fn a_chrome_tool_needs_the_browser_box_on() {
        let f = fake(false, "").await;
        let err = f
            .boxes
            .start_chrome_tool(&f.data(), "ana")
            .await
            .err()
            .unwrap();
        assert_eq!(err, "The browser box is off on this server.");
        assert!(f.log().is_empty());
    }

    #[tokio::test]
    async fn dropping_a_chrome_tool_revokes_its_secret_and_removes_its_container() {
        let f = fake(true, "").await;
        let (stdin, stdout, tool) = f.boxes.start_chrome_tool(&f.data(), "ana").await.unwrap();
        let mut out = BufReader::new(stdout);
        let secret = next_line(&mut out).await;
        let name = f.owner("ana").chrome_name();
        assert!(f.present("container", &name));
        drop(stdin);
        drop(tool);
        assert!(!chrome::endpoint::admits(&f.boxes.chrome, &secret));
        gone_within(&f, &name).await;
    }

    #[tokio::test]
    async fn an_old_chrome_tool_dropped_late_leaves_the_newer_one() {
        let f = fake(true, "").await;
        let (old_in, old_out, old) = f.boxes.start_chrome_tool(&f.data(), "ana").await.unwrap();
        let mut old_out = BufReader::new(old_out);
        let old_secret = next_line(&mut old_out).await;
        let (new_in, new_out, new) = f.boxes.start_chrome_tool(&f.data(), "ana").await.unwrap();
        let mut new_out = BufReader::new(new_out);
        let new_secret = next_line(&mut new_out).await;
        assert_ne!(old_secret, new_secret);
        assert!(!chrome::endpoint::admits(&f.boxes.chrome, &old_secret));
        drop((old_in, old_out, old));
        // Long enough for the old tool's clean-up to have run.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(chrome::endpoint::admits(&f.boxes.chrome, &new_secret));
        let name = f.owner("ana").chrome_name();
        assert!(f.present("container", &name), "{:#?}", f.log());
        drop((new_in, new_out, new));
        assert!(!chrome::endpoint::admits(&f.boxes.chrome, &new_secret));
        gone_within(&f, &name).await;
    }

    #[tokio::test]
    async fn a_test_spawn_gets_the_socket_and_the_secret() {
        let f = fake(true, "").await;
        let seen = Arc::new(Mutex::new(None));
        let saw = seen.clone();
        let spawn: ChromeSpawn = Arc::new(move |socket: &Path| {
            *saw.lock().unwrap() = Some(socket.to_path_buf());
            tokio::process::Command::new("cat")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
        });
        assert!(f.boxes.chrome_spawn.set(spawn).is_ok());
        let (stdin, stdout, tool) = f.boxes.start_chrome_tool(&f.data(), "ana").await.unwrap();
        let mut out = BufReader::new(stdout);
        let secret = next_line(&mut out).await;
        assert!(chrome::endpoint::admits(&f.boxes.chrome, &secret));
        assert_eq!(
            seen.lock().unwrap().as_deref(),
            Some(chrome::endpoint::socket_path(&f.data()).as_path())
        );
        assert!(f.log().is_empty(), "{:#?}", f.log());
        drop((stdin, tool));
        assert!(!chrome::endpoint::admits(&f.boxes.chrome, &secret));
    }

    #[tokio::test]
    async fn the_sweep_ends_the_chrome_session_of_a_bot_that_lost_the_browser() {
        let f = fake(true, "").await;
        let lost = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let is_lost = lost.clone();
        f.boxes.set_present(Arc::new(move |_: &str| {
            if is_lost.load(Ordering::SeqCst) {
                Err("Shop holds the Browser Box. Hand off interactive Browser Box actions to Shop.".into())
            } else {
                Ok(())
            }
        }));
        let spawn: ChromeSpawn = Arc::new(|_: &Path| {
            tokio::process::Command::new("cat")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
        });
        assert!(f.boxes.chrome_spawn.set(spawn).is_ok());
        let (stdin, stdout, tool) = f.boxes.start_chrome_tool(&f.data(), "ana").await.unwrap();
        let secret = next_line(&mut BufReader::new(stdout)).await;
        f.boxes.sweep(&f.data()).await;
        assert!(tool.current(), "the holder's session stays");
        lost.store(true, Ordering::SeqCst);
        f.boxes.sweep(&f.data()).await;
        assert!(!tool.current());
        assert!(!chrome::endpoint::admits(&f.boxes.chrome, &secret));
        drop((stdin, tool));
    }

    #[tokio::test]
    async fn off_server_starts_nothing() {
        let f = fake(false, "").await;
        let err = f.boxes.ensure(&f.data(), "ana").await.unwrap_err();
        assert_eq!(err, "The browser box is off on this server.");
        assert!(f.log().is_empty());
        assert_eq!(f.boxes.state(&f.data(), "ana"), "off");
    }

    #[tokio::test]
    async fn no_runtime_is_a_plain_sentence() {
        let f = fake(true, "").await;
        let boxes = Arc::new(Boxes::with_folders(vec![f.dir.path().join("nothing-here")]));
        let err = boxes.ensure(&f.data(), "ana").await.unwrap_err();
        assert_eq!(err, setup::LEGACY_MIGRATION);
        assert_eq!(
            runtime_unavailable(&Settings::default()),
            NO_RUNTIME
        );
    }

    #[tokio::test]
    async fn first_use_creates_network_volume_box_door_in_order() {
        let f = fake(true, "").await;
        let (port, secrets) = f.boxes.ensure(&f.data(), "ana").await.unwrap();
        assert!(port > 0);
        let log = f.log();
        let owner = f.owner("ana");
        let order = [
            position(&log, "image inspect "),
            position(&log, "network create --internal"),
            position(&log, "volume create "),
            position(&log, &format!("create --name {} ", owner.door_name())),
            position(&log, &format!("network connect --alias door {} ", owner.network_name())),
            position(&log, &format!("create --name {} ", owner.box_name())),
            position(&log, &format!("port {} 7000/tcp", owner.door_name())),
        ];
        assert_eq!(log.iter().filter(|l| l.starts_with("start ")).count(), 2);
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{log:#?}");
        assert!(f.knocks.lock().unwrap().contains(&format!("SWARMHUB {}", secrets.tool)));
        assert_eq!(f.boxes.state(&f.data(), "ana"), "running");
        // The runtime it found is recorded, so removal later knows a box may exist.
        assert_eq!(settings(&f.data()).runtime, Some(Kind::Docker));
        // A second use starts nothing.
        let again = f.boxes.ensure(&f.data(), "ana").await.unwrap();
        assert_eq!(again.0, port);
        assert_eq!(f.log().len(), log.len());
    }

    /// Answers the import container like `import_logins.js`, keeping what it read on stdin.
    fn import_answer(dir: &Path, answer: &str) -> String {
        format!(
            "if [ \"$1\" = run ]; then cat > '{}'; {answer}; fi",
            dir.join("import-stdin").display()
        )
    }

    fn sample() -> Vec<Login> {
        vec![Login {
            url: "https://example.com/login".into(),
            username: "alice@example.com".into(),
            password: "S3cret-known-pw!".into(),
        }]
    }

    #[tokio::test]
    async fn import_starts_a_new_profile_once_then_writes_while_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let f = fake(true, &import_answer(dir.path(), "printf '{\"added\":1,\"updated\":0}\\n'; exit 0")).await;
        let done = f.boxes.import_logins(&f.data(), "ana", &sample()).await.unwrap();
        assert_eq!(done, Imported { added: 1, updated: 0 });
        let log = f.log();
        let owner = f.owner("ana");
        // A profile with no volume yet: the box starts once (Chrome makes the database), stops, then the import runs.
        let created = position(&log, &format!("create --name {} ", owner.box_name()));
        let run = position(&log, "run --rm -i --network none ");
        assert!(created < run, "{log:#?}");
        assert!(log[created..run].iter().any(|l| l.starts_with("rm ") || l.starts_with("stop ")), "{log:#?}");
        assert!(log[run].contains(&format!("-v {}:/profile ", owner.volume_name())));
        assert_eq!(f.boxes.state(&f.data(), "ana"), "stopped");
        // The logins went in on stdin, and nowhere else.
        let stdin = fs::read_to_string(dir.path().join("import-stdin")).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&stdin).unwrap(),
            serde_json::json!({"logins":[{"url":"https://example.com/login","username":"alice@example.com","password":"S3cret-known-pw!"}]})
        );
        assert!(!log.join("\n").contains("S3cret-known-pw!"));
        assert!(!f.env_log().contains("S3cret-known-pw!"));
        assert_eq!(format!("{:?}", sample()[0]), "Login(..)");
    }

    #[tokio::test]
    async fn import_stops_a_running_box_and_restarts_it_after_success() {
        let dir = tempfile::tempdir().unwrap();
        let f = fake(true, &import_answer(dir.path(), "printf '{\"added\":0,\"updated\":1}\\n'; exit 0")).await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        let before = f.log().len();
        let done = f.boxes.import_logins(&f.data(), "ana", &sample()).await.unwrap();
        assert_eq!(done, Imported { added: 0, updated: 1 });
        let log = f.log()[before..].to_vec();
        let owner = f.owner("ana");
        let run = position(&log, "run --rm -i ");
        assert!(log[..run].iter().any(|l| l.starts_with("rm ") || l.starts_with("stop ")), "{log:#?}");
        // Because the box was running beforehand, it starts back up after the import succeeds.
        assert!(
            log[run + 1..].iter().any(|l| l.starts_with(&format!("create --name {} ", owner.box_name()))),
            "{log:#?}"
        );
        assert_eq!(f.boxes.state(&f.data(), "ana"), "running");
    }

    #[tokio::test]
    async fn import_keeps_a_stopped_box_stopped_when_profile_exists() {
        let dir = tempfile::tempdir().unwrap();
        let f = fake(true, &import_answer(dir.path(), "printf '{\"added\":1,\"updated\":0}\\n'; exit 0")).await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        f.boxes.stop(&f.data(), "ana", false).await.unwrap();
        assert_eq!(f.boxes.state(&f.data(), "ana"), "stopped");
        let before = f.log().len();
        let done = f.boxes.import_logins(&f.data(), "ana", &sample()).await.unwrap();
        assert_eq!(done, Imported { added: 1, updated: 0 });
        let log = f.log()[before..].to_vec();
        assert!(log.iter().any(|l| l.starts_with("run --rm -i ")), "{log:#?}");
        // Stopped beforehand: stays stopped (no restart).
        assert!(!log.iter().any(|l| l.starts_with("create --name")), "{log:#?}");
        assert_eq!(f.boxes.state(&f.data(), "ana"), "stopped");
    }

    #[tokio::test]
    async fn import_reports_the_containers_plain_reason_and_never_runs_when_off() {
        let dir = tempfile::tempdir().unwrap();
        let f = fake(true, &import_answer(dir.path(), "echo 'Could not write the passwords: disk full' >&2; exit 5")).await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        let err = f.boxes.import_logins(&f.data(), "ana", &sample()).await.unwrap_err();
        assert_eq!(err, "Could not write the passwords: disk full");
        assert_eq!(f.boxes.state(&f.data(), "ana"), "stopped");
        let off = fake(false, "").await;
        assert_eq!(off.boxes.import_logins(&off.data(), "ana", &sample()).await.unwrap_err(), OFF);
        assert!(off.log().is_empty());
    }

    #[tokio::test]
    async fn the_door_gets_its_secrets_through_the_environment_only() {
        let f = fake(true, "").await;
        let (_, s) = f.boxes.ensure(&f.data(), "ana").await.unwrap();
        for secret in [&s.view, &s.control, &s.tool] {
            assert_eq!(secret.len(), 64);
            assert!(secret.chars().all(|c| c.is_ascii_hexdigit()));
        }
        assert_ne!(s.view, s.tool);
        assert_eq!(f.env_log().trim(), format!("{} {} {}", s.view, s.control, s.tool));
        let argv = f.log().join("\n");
        for secret in [&s.view, &s.control, &s.tool] {
            assert!(!argv.contains(secret.as_str()));
        }
    }

    #[tokio::test]
    async fn existing_network_and_volume_are_fine() {
        let f = fake(true, "").await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        f.boxes.stop(&f.data(), "ana", false).await.unwrap();
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        assert_eq!(f.log().iter().filter(|l| l.starts_with("volume create ")).count(), 2);
        // The door made anew has its limits again.
        let door = format!("create --name {} ", f.owner("ana").door_name());
        let doors: Vec<String> = f.log().into_iter().filter(|l| l.starts_with(&door)).collect();
        assert_eq!(doors.len(), 2);
        assert!(doors.iter().all(|l| l.contains(" --memory 256m --cpus 0.5 ")), "{doors:#?}");
        assert!(f.present("volume", &f.owner("ana").volume_name()));
        assert!(f.present("volume", &f.owner("ana").files_volume_name()));
    }

    #[tokio::test]
    async fn a_missing_local_image_asks_for_a_build() {
        let f = fake(true, "[ \"$1\" = image ] && { echo 'No such image' >&2; exit 1; }").await;
        let err = f.boxes.ensure(&f.data(), "ana").await.unwrap_err();
        assert_eq!(
            err,
            "Build the image first: docker build -t local/swarmhub-browser:dev HerdrWorkspace/browser-box"
        );
        assert!(!f.log().iter().any(|l| l.starts_with("create ")));
    }

    #[tokio::test]
    async fn a_published_image_already_here_is_not_pulled() {
        let f = fake(true, "").await;
        let boxes = Arc::new(Boxes {
            image: "ghcr.io/x/swarmhub-browser@sha256:abc".into(),
            ..Boxes::with_folders(vec![f.dir.path().join("bin")])
        });
        boxes.ensure(&f.data(), "ana").await.unwrap();
        boxes.ensure(&f.data(), "bea").await.unwrap();
        let log = f.log();
        assert_eq!(
            log.iter()
                .filter(|l| *l == "image inspect ghcr.io/x/swarmhub-browser@sha256:abc")
                .count(),
            1,
            "{log:#?}"
        );
        assert!(!log.iter().any(|l| l.starts_with("pull ")), "{log:#?}");
    }

    #[tokio::test]
    async fn a_missing_published_image_is_pulled_once_per_process() {
        let f = fake(true, "[ \"$1\" = image ] && { echo 'No such image' >&2; exit 1; }").await;
        let boxes = Arc::new(Boxes {
            image: "ghcr.io/x/swarmhub-browser@sha256:abc".into(),
            ..Boxes::with_folders(vec![f.dir.path().join("bin")])
        });
        boxes.ensure(&f.data(), "ana").await.unwrap();
        boxes.ensure(&f.data(), "bea").await.unwrap();
        let log = f.log();
        assert_eq!(log.iter().filter(|l| l.starts_with("pull ")).count(), 1);
        assert!(position(&log, "image inspect ghcr.io/") < position(&log, "pull ghcr.io/"));
    }

    #[tokio::test]
    async fn concurrent_starts_share_one_run() {
        let f = fake(true, "").await;
        let data = f.data();
        let (a, b) = tokio::join!(f.boxes.ensure(&data, "ana"), f.boxes.ensure(&data, "ana"));
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.0, b.0);
        assert_eq!(a.1.tool, b.1.tool);
        let runs = f
            .log()
            .iter()
            .filter(|l| l.starts_with(&format!("create --name {} ", f.owner("ana").box_name())))
            .count();
        assert_eq!(runs, 1);
    }

    #[tokio::test]
    async fn connect_sends_the_service_secret() {
        let f = fake(true, "").await;
        let (_, s) = f.boxes.ensure(&f.data(), "ana").await.unwrap();
        f.knocks.lock().unwrap().clear();
        let _stream = f.boxes.connect(&f.data(), "ana", Service::Control).await.unwrap();
        assert_eq!(*f.knocks.lock().unwrap(), vec![format!("SWARMHUB {}", s.control)]);
    }

    #[tokio::test]
    async fn a_box_that_went_away_is_started_again_within_the_same_connect() {
        let f = fake(true, "").await;
        // A recorded box whose door no longer answers: nothing listens on its port.
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = gone.local_addr().unwrap().port();
        drop(gone);
        f.boxes.record_for_test("ana", dead);
        let _stream = f.boxes.connect(&f.data(), "ana", Service::Tool).await.unwrap();
        assert_eq!(
            f.log()
                .iter()
                .filter(|l| l.starts_with(&format!("create --name {} ", f.owner("ana").box_name())))
                .count(),
            1
        );
        let (port, secrets) = f.boxes.running("ana").unwrap();
        assert_ne!(port, dead);
        assert_eq!(
            *f.knocks.lock().unwrap().last().unwrap(),
            format!("SWARMHUB {}", secrets.tool)
        );
    }

    #[tokio::test]
    async fn a_box_still_being_removed_is_waited_for_before_run() {
        // The daemon accepted forced removal; the first post-removal inspect still sees
        // the stopped container. Cleanup must recheck absence before the next creation.
        let f = fake(
            true,
            r#"if [ "$1 $2" = "rm -f" ] && [ -f "$(dirname "$0")/delay" ]; then
              rm "$(dirname "$0")/delay"; exit 0
            fi"#,
        )
        .await;
        let runtime = f.boxes.runtime().await.unwrap();
        let owner = f.owner("ana");
        runtime.exec(runtime.create_box(&owner, "image", &runtime::Locale::default())).await.unwrap();
        fs::write(f.dir.path().join("bin/delay"), "").unwrap();
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        let log = f.log();
        assert!(position(&log, "rm -f ") < position(&log, &format!("create --name {}", owner.door_name())));
        assert!(
            log.iter()
                .filter(|l| l.starts_with(&format!("container inspect {}", owner.box_name())))
                .count()
                >= 3
        );
    }

    #[tokio::test]
    async fn a_box_that_is_never_removed_is_a_clear_error_and_nothing_runs() {
        let f = fake(
            true,
            r#"[ "$1" = rm ] && { echo 'fixture removal refused' >&2; exit 1; }"#,
        )
        .await;
        let runtime = f.boxes.runtime().await.unwrap();
        let owner = f.owner("ana");
        runtime.exec(runtime.create_box(&owner, "image", &runtime::Locale::default())).await.unwrap();
        let why = f.boxes.ensure(&f.data(), "ana").await.unwrap_err();
        assert!(why.contains("fixture removal refused"), "{why}");
        assert!(!f.log().iter().any(|l| l.starts_with("start ")));
        assert!(f.present("container", &owner.box_name()));
    }

    #[tokio::test]
    async fn a_restarted_box_that_does_not_answer_is_stopped() {
        // A door that answers only its first knock: the start's check passes, the call's knock does not.
        let dir = tempfile::tempdir().unwrap();
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = door.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut first = true;
            while let Ok((socket, _)) = door.accept().await {
                if std::mem::take(&mut first) {
                    let mut reader = BufReader::new(socket);
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line).await;
                    let _ = reader.get_mut().write_all(b"OK\n").await;
                }
            }
        });
        let bin = fake_cli(dir.path(), port, "");
        let data = dir.path().join("data");
        fake_cleanup_db(&data);
        runtime::initialize_workspace(&data).unwrap();
        save(
            &data,
            &Settings {
                enabled: true,
                rootful_ok: true,
                daemon: runtime::fixture_daemon(),
                ..Settings::default()
            },
        )
        .unwrap();
        let boxes = Arc::new(Boxes::with_folders(vec![bin]));
        boxes.record_for_test("ana", 1);
        assert!(boxes.connect(&data, "ana", Service::View).await.is_err());
        assert!(boxes.running("ana").is_none());
        let log: Vec<String> = fs::read_to_string(dir.path().join("log"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert!(position(&log, "create --name swarmhub-browser-box-") < position(&log, "stop "));
    }

    #[tokio::test]
    async fn forgetting_a_dead_box_leaves_a_newer_one() {
        let f = fake(true, "").await;
        f.boxes.record_for_test("ana", 1);
        let other = f.boxes.running("ana").unwrap().1;
        f.boxes
            .stop_if_current(&f.data(), "ana", &Secrets::generate().unwrap())
            .await
            .unwrap();
        assert!(f.boxes.running("ana").is_some(), "a different box's record stays");
        f.boxes.stop_if_current(&f.data(), "ana", &other).await.unwrap();
        assert!(f.boxes.running("ana").is_none());
    }

    #[tokio::test]
    async fn a_failing_cli_is_reported_not_hung() {
        let f = fake(true, "[ \"$1\" = image ] && exit 0\n[ \"$1\" = info ] && { printf 'fixture\\n[]\\n'; exit 0; }\necho 'Cannot connect to the Docker daemon' >&2\nexit 1").await;
        // The first run of a freshly written script can take seconds on a busy Mac (the system
        // checks new executables); find the runtime first so the 2 s below time only the start.
        assert!(f.boxes.runtime().await.is_some());
        let err = tokio::time::timeout(Duration::from_secs(2), f.boxes.ensure(&f.data(), "ana"))
            .await
            .expect("not hung")
            .unwrap_err();
        assert!(err.contains("Cannot connect to the Docker daemon"), "{err}");
        assert_eq!(f.boxes.state(&f.data(), "ana"), "stopped");
    }

    /// Docker's `info` hangs while the file `slow` exists.
    const SLOW_INFO: &str = r#"if [ "$1" = info ] && [ -f "$(dirname "$0")/../slow" ]; then sleep 3; fi"#;

    /// How often Docker was asked who it is (`Fake::log` leaves these lines out).
    fn infos(f: &Fake) -> usize {
        let log = fs::read_to_string(f.dir.path().join("log")).unwrap_or_default();
        log.lines().filter(|line| line.starts_with("info")).count()
    }

    #[tokio::test]
    async fn a_running_box_opens_its_screen_behind_a_tool_call_and_a_hanging_docker() {
        let f = fake(true, SLOW_INFO).await;
        let (_, secrets) = f.boxes.ensure(&f.data(), "ana").await.unwrap();
        fs::write(f.dir.path().join("slow"), "").unwrap();
        // A tool call, a sweep or a cleanup holds both.
        let _call = f.boxes.lock_lifecycle_and_bot(&f.data(), "ana").await.unwrap();
        let before = (f.log().len(), infos(&f));
        let started = std::time::Instant::now();
        let (_stream, viewer) =
            f.boxes.open_screen(&f.data(), "ana", Service::View, &secrets.digest()).await.unwrap();
        eprintln!("screen connected in {:?}", started.elapsed());
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        assert_eq!((f.log().len(), infos(&f)), before, "Docker is not asked again");
        assert_eq!(f.boxes.viewers_for_test("ana"), 1);
        drop(viewer);
        assert_eq!(f.boxes.viewers_for_test("ana"), 0);
    }

    #[tokio::test]
    async fn a_screen_still_needs_the_right_door_daemon_record_and_switch() {
        let f = fake(true, "").await;
        let data = f.data();
        let (_, secrets) = f.boxes.ensure(&data, "ana").await.unwrap();
        let door = secrets.digest();
        let open = |door: Vec<u8>| {
            let (boxes, data) = (f.boxes.clone(), data.clone());
            async move { boxes.open_screen(&data, "ana", Service::View, &door).await.map(|_| ()) }
        };
        open(door.clone()).await.unwrap();
        assert_eq!(open(vec![0; 32]).await.unwrap_err(), SCREEN_ENDED, "another start's door");
        // An old check is made again, and one for other settings never counts.
        let before = infos(&f);
        open(door.clone()).await.unwrap();
        assert_eq!(infos(&f), before, "a recent check of this daemon stands");
        f.boxes.daemon_check.lock().unwrap().as_mut().unwrap().binding.3 ^= true;
        open(door.clone()).await.unwrap();
        assert!(infos(&f) > before, "checked again");
        // The box's record belongs to another daemon.
        assert_eq!(f.boxes.screen_allowed(&data, "ana", &door, Some("other")).unwrap_err(), SCREEN_ENDED);
        assert_eq!(f.boxes.screen_allowed(&data, "ana", &door, None).unwrap_err(), SCREEN_ENDED);
        // A stop that began is seen although no lock is taken.
        let daemon = cleanup::record(&data, "ana").unwrap().unwrap().daemon;
        cleanup::begin(&data, "ana", &daemon, false, false).unwrap();
        assert_eq!(open(door.clone()).await.unwrap_err(), SCREEN_ENDED);
        assert_eq!(f.boxes.viewers_for_test("ana"), 0, "a refused screen is not counted");
        cleanup::started(&data, "ana").unwrap();
        open(door.clone()).await.unwrap();
        update_settings(&data, |set| { set.enabled = false; true }).unwrap();
        assert_eq!(open(door).await.unwrap_err(), OFF);
    }

    #[tokio::test]
    async fn a_sweep_asks_docker_before_it_takes_the_bots_lock() {
        let f = fake(true, SLOW_INFO).await;
        let data = f.data();
        f.boxes.ensure(&data, "ana").await.unwrap();
        tokio::time::pause();
        tokio::time::advance(IDLE * 2).await;
        tokio::time::resume();
        fs::write(f.dir.path().join("slow"), "").unwrap();
        let asked = infos(&f);
        let sweep = tokio::spawn({
            let (boxes, data) = (f.boxes.clone(), data.clone());
            async move { boxes.sweep(&data).await }
        });
        for _ in 0..500 {
            if infos(&f) > asked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(infos(&f) > asked, "the sweep asks Docker");
        let started = std::time::Instant::now();
        drop(f.boxes.lock_lifecycle_and_bot(&data, "ana").await.unwrap());
        assert!(started.elapsed() < Duration::from_secs(1), "waited {:?} behind the probe", started.elapsed());
        sweep.await.unwrap();
        assert_eq!(f.boxes.state(&data, "ana"), "stopped", "the idle box still stops");
    }

    #[tokio::test]
    async fn quiet_boxes_stop_and_watched_ones_do_not() {
        let f = fake(true, "").await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        f.boxes.ensure(&f.data(), "bea").await.unwrap();
        let before = f.log().len();
        tokio::time::pause();
        let watching = f.boxes.viewer("bea");
        let _tool = f.boxes.tool("ana"); // An open tool connection does not keep a box alive.
        tokio::time::advance(Duration::from_secs(16 * 60)).await;
        tokio::time::resume();
        f.boxes.sweep(&f.data()).await;
        let log = &f.log()[before..];
        assert_eq!(log.iter().filter(|l| l.starts_with("stop ")).count(), 2, "{log:#?}");
        // Container names end in the bot; a bare "bea" also turns up inside the random hex hash.
        assert!(!log.iter().any(|l| l.ends_with("-bea")), "{log:#?}");
        assert_eq!(f.boxes.state(&f.data(), "ana"), "stopped");
        assert_eq!(f.boxes.state(&f.data(), "bea"), "running");
        drop(watching);
        let original = f.boxes.running("bea").unwrap().1.digest();
        tokio::time::pause();
        tokio::time::advance(IDLE * 8).await;
        tokio::time::resume();
        f.boxes.sweep(&f.data()).await;
        assert_eq!(f.boxes.running("bea").unwrap().1.digest(), original);
        f.boxes.stop(&f.data(), "bea", false).await.unwrap();
        assert_eq!(f.boxes.state(&f.data(), "bea"), "stopped");
    }

    #[tokio::test]
    async fn a_viewer_arriving_during_the_sweep_keeps_the_box() {
        let f = fake(true, "").await;
        tokio::time::pause();
        f.boxes.record_for_test("bea", 2);
        tokio::time::advance(Duration::from_secs(16 * 60)).await;
        tokio::time::resume();
        // The sweep finds "bea" quiet, then waits for its lock; a viewer arrives meanwhile.
        let held = f.boxes.start_lock("bea").lock_owned().await;
        let (boxes, data) = (f.boxes.clone(), f.data());
        let sweep = tokio::spawn(async move { boxes.sweep(&data).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let watching = f.boxes.viewer("bea");
        drop(held);
        sweep.await.unwrap();
        assert!(!f.log().iter().any(|l| l.contains("bea")), "{:#?}", f.log());
        assert_eq!(f.boxes.state(&f.data(), "bea"), "running");
        drop(watching);
    }

    #[tokio::test]
    async fn a_dropped_caller_does_not_orphan_a_start() {
        let f = fake(
            true,
            "case \"$*\" in 'create --name swarmhub-browser-box-'*) sleep 1 ;; esac",
        )
        .await;
        let (boxes, data) = (f.boxes.clone(), f.data());
        let caller = tokio::spawn(async move { boxes.ensure(&data, "ana").await });
        let mut waited = 0;
        while !f
            .log()
            .iter()
            .any(|l| l.starts_with("create --name swarmhub-browser-box-"))
        {
            assert!(waited < 100, "the box never ran");
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited += 1;
        }
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        let mut waited = 0;
        while f.boxes.state(&f.data(), "ana") != "running" {
            assert!(waited < 100, "the start was lost: {:#?}", f.log());
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited += 1;
        }
    }

    #[tokio::test]
    async fn an_old_guard_does_not_count_down_a_newer_box() {
        let f = fake(true, "").await;
        f.boxes.record_for_test("ana", 1);
        let old = f.boxes.viewer("ana");
        f.boxes.stop(&f.data(), "ana", false).await.unwrap();
        f.boxes.record_for_test("ana", 2);
        let _new = f.boxes.viewer("ana");
        drop(old);
        assert_eq!(f.boxes.viewers_for_test("ana"), 1);
    }

    #[test]
    fn browser_calls_are_kept_per_launch_and_bounded() {
        let boxes = Boxes::default();
        assert!(!boxes.browser_used_since("bot", 0));
        boxes.mark_browser_call("bot", 1_000);
        assert!(boxes.browser_used_since("bot", 1_000));
        assert!(!boxes.browser_used_since("bot", 1_001), "a call of an earlier turn does not count");
        assert!(!boxes.browser_used_since("helper", 0), "each launch counts for itself");
        // A late older mark never moves the time back.
        boxes.mark_browser_call("bot", 500);
        assert!(boxes.browser_used_since("bot", 1_000));
        // The oldest launch makes room; the ones that used the browser lately stay.
        for i in 0..300 {
            boxes.mark_browser_call(&format!("launch-{i}"), 2_000 + i);
        }
        assert_eq!(boxes.browser_calls.lock().unwrap().len(), 256);
        assert!(!boxes.browser_used_since("bot", 0));
        assert!(boxes.browser_used_since("launch-299", 0));
    }

    #[tokio::test]
    async fn a_touched_box_stays() {
        let f = fake(true, "").await;
        tokio::time::pause();
        f.boxes.record_for_test("ana", 1);
        tokio::time::advance(Duration::from_secs(10 * 60)).await;
        f.boxes.touch("ana");
        tokio::time::advance(Duration::from_secs(10 * 60)).await;
        tokio::time::resume();
        f.boxes.sweep(&f.data()).await;
        assert!(f.boxes.running("ana").is_some());
        assert!(
            !f.log()
                .iter()
                .any(|l| l.starts_with("stop ") || l.starts_with("rm ")),
            "{:#?}",
            f.log()
        );
    }

    #[test]
    fn deleting_cleanup_without_foreign_keys_removes_only_the_matching_handoff() {
        let dir = tempfile::tempdir().unwrap();
        fake_cleanup_db(dir.path());
        let db = rusqlite::Connection::open(dir.path().join("workspace.sqlite3")).unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO browser_box_cleanup(bot, daemon, active) VALUES ('ana','fixture',1),('bea','fixture',1);
             INSERT INTO browser_box_handoff(bot, since_ms, handback_seq, door_digest)
                 SELECT bot, 123, 0, zeroblob(32) FROM browser_box_cleanup;
             DELETE FROM browser_box_cleanup WHERE bot='ana';",
        ).unwrap();
        assert!(cleanup::handoff(dir.path(), "ana").unwrap().is_none());
        assert!(cleanup::handoff(dir.path(), "bea").unwrap().is_some());
    }

    #[test]
    fn only_a_new_handback_or_explicit_shutdown_releases_the_durable_hold() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        fake_cleanup_db(data);
        cleanup::begin(data, "operator", "fixture", false, false).unwrap();
        cleanup::started(data, "operator").unwrap();
        let wait = WaitingForPerson {
            since_ms: 123,
            handback_seq: 42,
            reason: None,
            tab_index: Some(2),
            door_digest: Secrets::generate().unwrap().digest(),
        };
        cleanup::hold(data, "operator", &wait).unwrap();
        handed_back(data, "operator", 42).unwrap();
        assert_eq!(cleanup::handoff(data, "operator").unwrap().as_ref(), Some(&wait));
        handed_back(data, "operator", 43).unwrap();
        assert!(cleanup::handoff(data, "operator").unwrap().is_none());

        cleanup::hold(data, "operator", &wait).unwrap();
        cleanup::recover_active(data).unwrap();
        assert!(cleanup::handoff(data, "operator").unwrap().is_none());
        assert!(cleanup::record(data, "operator").unwrap().unwrap().pending);
        assert!(cleanup::hold(data, "operator", &wait).is_err());
    }

    #[tokio::test]
    async fn a_held_pair_survives_bridge_recovery_failed_knocks_and_pending_cleanup() {
        let f = fake(true, "").await;
        let data = f.data();
        let bot = "operator";
        let owner = f.owner(bot);
        let (port, secrets) = f.boxes.ensure(&data, bot).await.unwrap();
        cleanup::hold(&data, bot, &WaitingForPerson {
            since_ms: crate::history::now(),
            handback_seq: 42,
            reason: Some("App Store Connect".into()),
            tab_index: Some(2),
            door_digest: secrets.digest(),
        }).unwrap();
        let restarted = Arc::new(Boxes::with_folders(f.boxes.folders()));
        restarted.adopt_or_stop(&data).await;
        let held = cleanup::handoff(&data, bot).unwrap().unwrap();
        assert_eq!(held.handback_seq, 0);
        assert_eq!(held.tab_index, Some(2));
        assert!(!cleanup::record(&data, bot).unwrap().unwrap().pending);
        let (same_port, same) = restarted.ensure(&data, bot).await.unwrap();
        assert_eq!(same_port, port);
        assert_eq!(same.digest(), secrets.digest());
        assert_eq!(f.env_log().lines().count(), 1);
        assert_eq!(restarted.stop_if_current(&data, bot, &same).await.unwrap_err(), HELD_UNAVAILABLE);
        assert!(restarted.import_logins(&data, bot, &[]).await.is_err());

        let daemon = cleanup::record(&data, bot).unwrap().unwrap().daemon;
        cleanup::begin(&data, bot, &daemon, false, false).unwrap();
        restarted.sweep(&data).await;
        assert!(f.present("container", &owner.box_name()));
        assert!(f.present("container", &owner.door_name()));
        assert_eq!(cleanup::handoff(&data, bot).unwrap(), Some(held));
        assert_eq!(restarted.ensure(&data, bot).await.unwrap_err(), HELD_UNAVAILABLE);
        restarted.stop(&data, bot, false).await.unwrap();
        assert!(cleanup::handoff(&data, bot).unwrap().is_none());
        assert!(!f.present("container", &owner.box_name()));
    }

    #[tokio::test]
    async fn a_missing_held_container_is_not_silently_replaced() {
        let f = fake(true, "").await;
        let data = f.data();
        let bot = "operator";
        let (_, secrets) = f.boxes.ensure(&data, bot).await.unwrap();
        cleanup::hold(&data, bot, &WaitingForPerson {
            since_ms: crate::history::now(),
            handback_seq: 0,
            reason: None,
            tab_index: Some(2),
            door_digest: secrets.digest(),
        }).unwrap();
        let owner = f.owner(bot);
        fs::remove_file(f.dir.path().join(format!("fake-docker/container-{}.json", owner.box_name()))).unwrap();
        let restarted = Arc::new(Boxes::with_folders(f.boxes.folders()));
        restarted.adopt_or_stop(&data).await;
        assert_eq!(restarted.ensure(&data, bot).await.unwrap_err(), HELD_UNAVAILABLE);
        assert!(cleanup::handoff(&data, bot).unwrap().is_some());
        assert!(f.present("container", &owner.door_name()));
        assert_eq!(f.env_log().lines().count(), 1);
    }

    #[tokio::test]
    async fn expired_handoff_is_released_by_idle_sweep_and_startup_recovery() {
        let f = fake(true, "").await;
        let data = f.data();
        let bot = "operator-expired";
        let owner = f.owner(bot);
        let (_, secrets) = f.boxes.ensure(&data, bot).await.unwrap();
        let expired_since = crate::history::now() - WAITING_FOR_PERSON_TTL_MS - 60_000;
        cleanup::hold(&data, bot, &WaitingForPerson {
            since_ms: expired_since,
            handback_seq: 0,
            reason: Some("Stale 2FA".into()),
            tab_index: Some(1),
            door_digest: secrets.digest(),
        }).unwrap();

        // Idle sweep releases expired handoff and stops the idle container.
        tokio::time::pause();
        tokio::time::advance(IDLE + Duration::from_secs(60)).await;
        tokio::time::resume();
        f.boxes.sweep(&data).await;
        assert!(cleanup::handoff(&data, bot).unwrap().is_none());
        assert!(f.boxes.running(bot).is_none());
        assert!(!f.present("container", &owner.box_name()));
        assert!(!f.present("container", &owner.door_name()));

        // Startup recovery also releases expired handoff and cleans up leftover containers.
        let (_, secrets2) = f.boxes.ensure(&data, bot).await.unwrap();
        cleanup::hold(&data, bot, &WaitingForPerson {
            since_ms: crate::history::now() - WAITING_FOR_PERSON_TTL_MS - 1_000,
            handback_seq: 0,
            reason: Some("Leftover".into()),
            tab_index: None,
            door_digest: secrets2.digest(),
        }).unwrap();
        let restarted = Arc::new(Boxes::with_folders(f.boxes.folders()));
        restarted.adopt_or_stop(&data).await;
        assert!(cleanup::handoff(&data, bot).unwrap().is_none());
        assert!(!f.present("container", &owner.box_name()));
        assert!(!f.present("container", &owner.door_name()));
    }

    #[tokio::test]
    async fn expired_handoff_is_preserved_while_person_holds_take_control() {
        let f = fake(true, "").await;
        let data = f.data();
        let bot = "operator-expired-tc";
        let owner = f.owner(bot);
        let (_, secrets) = f.boxes.ensure(&data, bot).await.unwrap();
        let expired_since = crate::history::now() - WAITING_FOR_PERSON_TTL_MS - 60_000;
        let wait = WaitingForPerson {
            since_ms: expired_since,
            handback_seq: 0,
            reason: Some("Active Take Control".into()),
            tab_index: Some(0),
            door_digest: secrets.digest(),
        };
        cleanup::hold(&data, bot, &wait).unwrap();

        let key = crate::desktop::Screen::Box { bot: bot.into() }.key();
        let _control = crate::desktop::acquire(key).unwrap();

        tokio::time::pause();
        tokio::time::advance(IDLE + Duration::from_secs(60)).await;
        tokio::time::resume();
        f.boxes.sweep(&data).await;
        assert_eq!(cleanup::handoff(&data, bot).unwrap(), Some(wait.clone()));
        assert!(f.boxes.running(bot).is_some());
        assert!(f.present("container", &owner.box_name()));
        assert_eq!(f.boxes.stop_if_current(&data, bot, &secrets).await.unwrap_err(), HELD_UNAVAILABLE);
        assert!(f.boxes.import_logins(&data, bot, &[]).await.is_err());

        drop(_control);
        tokio::time::pause();
        tokio::time::advance(IDLE + Duration::from_secs(60)).await;
        tokio::time::resume();
        f.boxes.sweep(&data).await;
        assert!(cleanup::handoff(&data, bot).unwrap().is_none());
        assert!(f.boxes.running(bot).is_none());
    }

    #[tokio::test]
    async fn start_stops_leftover_boxes() {
        let f = fake(true, "").await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        let restarted = Arc::new(Boxes::with_folders(f.boxes.folders()));
        restarted.adopt_or_stop(&f.data()).await;
        let owner = f.owner("ana");
        assert!(!f.present("container", &owner.box_name()));
        assert!(!f.present("container", &owner.door_name()));
        assert!(f.present("volume", &owner.volume_name()));
    }

    /// A Chrome-mode tool container for `bot` that the fake CLI cannot remove (`fail-chrome-rm`).
    async fn stuck_chrome_tool(f: &Fake, bot: &str) -> runtime::Owner {
        let owner = f.owner(bot);
        let runtime = f.boxes.runtime().await.unwrap();
        runtime
            .exec(runtime.run_chrome_tool(
                &owner,
                f.boxes.image(),
                &f.data().join("browser-chrome"),
            ))
            .await
            .unwrap();
        assert!(f.present("container", &owner.chrome_name()));
        fs::write(f.dir.path().join("fail-chrome-rm"), "").unwrap();
        owner
    }

    #[tokio::test]
    async fn a_failed_chrome_removal_still_stops_leftover_boxes() {
        let f = fake(true, "").await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        let owner = stuck_chrome_tool(&f, "ana").await;
        // No journal entry: only the runtime's own list finds the box (not `retry_pending`).
        rusqlite::Connection::open(f.data().join("workspace.sqlite3"))
            .unwrap()
            .execute("DELETE FROM browser_box_cleanup", [])
            .unwrap();
        let restarted = Arc::new(Boxes::with_folders(f.boxes.folders()));
        restarted.adopt_or_stop(&f.data()).await;
        assert!(!f.present("container", &owner.box_name()), "{:#?}", f.log());
        assert!(!f.present("container", &owner.door_name()));
        assert!(f.present("container", &owner.chrome_name()));
    }

    #[tokio::test]
    async fn a_failed_chrome_removal_still_stops_the_box_on_stop_all() {
        let f = fake(true, "").await;
        let (data, folders) = (f.data(), f.boxes.folders());
        f.boxes.ensure(&data, "ana").await.unwrap();
        let owner = stuck_chrome_tool(&f, "ana").await;
        let why = setup::stop_all(&data, &folders).await.unwrap_err();
        assert!(why.contains("ana") && why.contains("Chrome tool"), "{why}");
        assert!(!f.present("container", &owner.box_name()), "{why}");
        assert!(!f.present("container", &owner.door_name()));
        assert!(!cleanup::record(&data, "ana").unwrap().unwrap().pending);
    }

    #[tokio::test]
    async fn a_start_waits_for_the_startup_cleanup() {
        let f = fake(true, "").await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        let restarted = Arc::new(Boxes::with_folders(f.boxes.folders()));
        let before = f.log().len();
        let cleanup = restarted.cleanup_at_start(f.data());
        let (boxes, data) = (restarted.clone(), f.data());
        let start = tokio::spawn(async move { boxes.ensure(&data, "ana").await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(f.log().len(), before);
        cleanup.await;
        start.await.unwrap().unwrap();
        let log = &f.log()[before..];
        assert_eq!(
            log[..position(log, "create --name ")]
                .iter()
                .filter(|l| l.starts_with("stop "))
                .count(),
            2
        );
        assert_eq!(restarted.state(&f.data(), "ana"), "running");
    }

    #[tokio::test]
    async fn a_removed_bot_never_gets_its_box_back() {
        let f = fake(true, "").await;
        let gone = Arc::new(Mutex::new(false));
        let seen = gone.clone();
        f.boxes.set_present(Arc::new(move |bot: &str| {
            if bot == "ana" && *seen.lock().unwrap() {
                Err(REMOVED.to_string())
            } else {
                Ok(())
            }
        }));
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        // The removal commits, then its stop runs; a call after that must not start the box again.
        *gone.lock().unwrap() = true;
        f.boxes.stop(&f.data(), "ana", true).await.unwrap();
        let before = f.log().len();
        assert_eq!(
            f.boxes.ensure(&f.data(), "ana").await.unwrap_err(),
            "This bot was removed."
        );
        assert!(f.boxes.connect(&f.data(), "ana", Service::Tool).await.is_err());
        let after = f.log()[before..].to_vec();
        assert!(
            !after
                .iter()
                .any(|l| l.starts_with("create ") || l.starts_with("volume create") || l.starts_with("network create")),
            "{after:#?}"
        );
        // Another bot is not affected.
        f.boxes.ensure(&f.data(), "bea").await.unwrap();
    }

    #[tokio::test]
    async fn a_running_box_stops_serving_once_the_server_turns_it_off() {
        let fake = fake(true, "").await;
        let data = fake.data();
        fake.boxes.ensure(&data, "ab").await.unwrap();
        // Disabling keeps the remembered runtime (`setup::disable` does too).
        save(
            &data,
            &Settings {
                enabled: false,
                ..settings(&data)
            },
        )
        .unwrap();
        assert_eq!(fake.boxes.ensure(&data, "ab").await.err().unwrap(), OFF);
        assert_eq!(fake.boxes.state(&data, "ab"), "off");
        // The sweep forgets the record, whoever was watching, and tolerates containers that are gone.
        fake.boxes.running.lock().unwrap().get_mut("ab").unwrap().viewers = 1;
        fake.boxes.sweep(&data).await;
        assert!(fake.boxes.running("ab").is_none());
        assert!(fake.log().iter().any(|l| l.starts_with("stop ")));
    }

    #[tokio::test]
    async fn boxes_start_only_on_the_runtime_that_was_turned_on() {
        // Turned on for Podman, but only docker is on this server now.
        let fake = fake(false, "").await;
        let data = fake.data();
        save(
            &data,
            &Settings {
                enabled: true,
                runtime: Some(Kind::Podman),
                rootful_ok: false,
                daemon: None,
                docker: None,
                bot: None,
                bot_by: None,
                bot_at_ms: None,
                allow_lan_endpoints: String::new(),
                pairing_revision: 0,
            },
        )
        .unwrap();
        let why = fake.boxes.ensure(&data, "ab").await.err().unwrap();
        assert_eq!(
            why,
            "The browser box was turned on for podman, which is no longer on this server. Run `swarmhub-herdr service browser enable` again."
        );
        assert_eq!(
            settings(&data).runtime,
            Some(Kind::Podman),
            "the saved runtime is not rewritten"
        );
        assert!(fake.log().is_empty());
    }

    #[tokio::test]
    async fn a_rootful_runtime_needs_the_persons_consent() {
        let fake = fake(false, "").await;
        let data = fake.data();
        // The fake docker is rootful (its `info` names no rootless option).
        save(
            &data,
            &Settings {
                enabled: true,
                runtime: Some(Kind::Docker),
                rootful_ok: false,
                daemon: None,
                docker: None,
                bot: None,
                bot_by: None,
                bot_at_ms: None,
                allow_lan_endpoints: String::new(),
                pairing_revision: 0,
            },
        )
        .unwrap();
        let why = fake.boxes.ensure(&data, "ab").await.err().unwrap();
        assert!(why.contains("enable --allow-rootful"), "{why}");
        assert!(fake.log().iter().all(|l| !l.starts_with("create ")));
    }

    #[tokio::test]
    async fn stopped_profiles_and_journal_keep_the_original_selection() {
        let f = fake(true, "").await;
        let (data, folders) = (f.data(), f.boxes.folders());
        f.boxes.ensure(&data, "ana").await.unwrap();
        setup::disable(&data, &folders, f.boxes.image()).await.unwrap();
        let original = settings(&data);
        assert!(f.present("volume", &f.owner("ana").volume_name()));
        let target = runtime::DockerTarget::Host("unix:///replacement.sock".into());
        for recorded in [true, false] {
            if !recorded {
                crate::history::connection(&data.join("workspace.sqlite3")).unwrap()
                    .execute("DELETE FROM browser_box_cleanup", []).unwrap();
            }
            setup::enable_selected(&data, &folders, f.boxes.image(), setup::RootfulApproval::LocalCli,
                Some(&target), None, None, &mut |_| {}).await.unwrap_err();
            assert_eq!(settings(&data), original);
        }
    }

    #[tokio::test]
    async fn first_enable_recovers_its_interrupted_workspace_id() {
        for marker_published in [false, true] {
            let f = fake(false, "").await;
            let data = f.data();
            runtime::prepare_first_enable(&data).unwrap();
            let id = runtime::workspace_marker(&data).unwrap().unwrap();
            assert!(!setup::has_binding(&settings(&data)));
            if !marker_published {
                fs::remove_file(data.join(runtime::ID_FILE)).unwrap();
            }
            setup::enable(&data, &f.boxes.folders(), f.boxes.image(), true, &mut |_| {})
                .await.unwrap();
            assert!(settings(&data).enabled);
            assert_eq!(runtime::workspace_marker(&data).unwrap(), Some(id));
            assert_eq!(runtime::first_enable_intent(&data).unwrap(), None);
        }
    }

    #[tokio::test]
    async fn first_enable_refuses_legacy_ownership_even_with_an_intent() {
        let f = fake(false, "").await;
        let data = f.data();
        let marker = data.join(runtime::ID_FILE);
        let id = runtime::initialize_workspace(&data).unwrap();
        let intent = data.join(runtime::FIRST_ENABLE);
        let enable = || async {
            setup::enable(&data, &f.boxes.folders(), f.boxes.image(), true, &mut |_| {}).await
        };
        assert_eq!(enable().await.unwrap_err(), setup::LEGACY_MIGRATION);

        let other = if id.starts_with('f') { "0" } else { "f" };
        fs::write(&intent, other.repeat(64)).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&intent, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(enable().await.unwrap_err(), setup::LEGACY_MIGRATION);

        fs::write(&intent, &id).unwrap();
        save(&data, &Settings { runtime: Some(Kind::Docker), ..Settings::default() }).unwrap();
        assert_eq!(enable().await.unwrap_err(), setup::LEGACY_MIGRATION);
        assert_eq!(fs::read_to_string(marker).unwrap(), id);
        assert!(!settings(&data).enabled);
    }

    #[tokio::test]
    async fn missing_or_invalid_marker_blocks_daemon_replacement_and_recovery() {
        let f = fake(false, "").await;
        let (data, folders) = (f.data(), f.boxes.folders());
        let image = f.boxes.image();
        setup::enable(&data, &folders, image, true, &mut |_| {}).await.unwrap();
        setup::disable(&data, &folders, image).await.unwrap();
        let original = settings(&data);
        assert!(cleanup::daemons(&data).unwrap().is_empty());
        let marker = data.join(runtime::ID_FILE);
        let id = fs::read(&marker).unwrap();
        fs::remove_file(&marker).unwrap();
        let missing = data.join("missing");
        let replacement = runtime::DockerTarget::Host("unix:///replacement.sock".into());
        for invalid in [false, true] {
            if invalid {
                std::os::unix::fs::symlink(&missing, &marker).unwrap();
            }
            let before = f.log().len();
            let replace = setup::enable_selected(
                &data, &folders, image, setup::RootfulApproval::LocalCli,
                Some(&replacement), None, None, &mut |_| {},
            ).await.unwrap_err();
            let recover = setup::stop_all(&data, &folders).await.unwrap_err();
            let legacy = f.boxes.retry_legacy_chrome(&data, &mut CleanupPass::default()).await.unwrap_err();
            for why in [replace, recover, legacy] {
                assert!(why.contains("workspace ID"), "{why}");
            }
            assert_eq!(settings(&data), original);
            assert!(f.log()[before..].iter().all(|line| {
                !line.starts_with("ps ") && !line.starts_with("network ls") && !line.starts_with("volume ls")
            }));
            if invalid {
                assert_eq!(fs::read_link(&marker).unwrap(), missing);
            } else {
                assert_eq!(fs::symlink_metadata(&marker).unwrap_err().kind(), std::io::ErrorKind::NotFound);
            }
        }
        fs::remove_file(&marker).unwrap();
        fs::write(&marker, &id).unwrap();
        assert_eq!(setup::stop_all(&data, &folders).await.unwrap(), 0);
        assert_eq!(fs::read(&marker).unwrap(), id);
    }

    #[tokio::test]
    async fn setup_merges_holder_updates_made_while_preparing_the_image() {
        let f = fake(false, "").await;
        let (data, folders) = (f.data(), f.boxes.folders());
        setup::enable(&data, &folders, f.boxes.image(), true, &mut |line| {
            if line == "The image is ready." {
                set_holder(&data, Some("bea"), "fixture").unwrap();
            }
        }).await.unwrap();
        let saved = settings(&data);
        assert!(saved.enabled && saved.docker.is_some());
        assert_eq!(saved.bot.as_deref(), Some("bea"));
    }

    #[tokio::test]
    async fn a_captured_runtime_refuses_cleanup_on_a_replacement_daemon() {
        let f = fake(true, "").await;
        let data = f.data();
        f.boxes.ensure(&data, "ana").await.unwrap();
        let runtime = f.boxes.runtime_for_cleanup(&data, &mut CleanupPass::default()).await.unwrap().unwrap();
        let cli = f.boxes.folders()[0].join("docker");
        let script = fs::read_to_string(&cli).unwrap();
        fs::write(&cli, script.replace(r"fixture\n[]", r"replacement\n[]")).unwrap();
        let before = f.log();
        let why = runtime.cleanup(&f.owner("ana"), true, true, true).await.unwrap_err();
        assert!(why.contains("daemon or security mode has changed"), "{why}");
        assert_eq!(f.log(), before);
        assert!(f.present("container", &f.owner("ana").box_name()));
    }

    #[tokio::test]
    async fn disable_retains_cleanup_when_the_daemon_is_temporarily_unavailable() {
        let f = fake(true, "").await;
        let folders = f.boxes.folders();
        let data = f.data();
        f.boxes.ensure(&data, "ana").await.unwrap();
        let cli = folders[0].join("docker");
        let original = fs::read(&cli).unwrap();
        fs::write(&cli, "#!/bin/sh\nexit 1\n").unwrap();
        let why = setup::disable(&data, &folders, f.boxes.image()).await.unwrap_err();
        assert!(why.starts_with("Docker daemon info probe exited unsuccessfully."), "{why}");
        assert!(cleanup::record(&data, "ana").unwrap().unwrap().pending);
        fs::write(&cli, original).unwrap();
        assert_eq!(setup::stop_all(&data, &folders).await.unwrap(), 2);
        assert!(!cleanup::record(&data, "ana").unwrap().unwrap().pending);
        assert!(f.present("volume", &f.owner("ana").volume_name()));
    }

    #[tokio::test]
    async fn rootful_consent_is_bound_to_the_daemon_and_endpoint() {
        let f = fake(false, "").await;
        let data = f.data();
        let folders = f.boxes.folders();
        let cli = folders[0].join("docker");
        let original = fs::read_to_string(&cli).unwrap();
        setup::enable(&data, &folders, f.boxes.image(), true, &mut |_| {})
            .await
            .unwrap();
        f.boxes.ensure(&data, "ana").await.unwrap();
        let changed = original.replace(r"fixture\n[]", r"other-daemon\n[]");
        fs::write(&cli, changed).unwrap();
        let before = f.log().len();
        for bot in ["ana", "bea"] {
            let refusal = f.boxes.ensure(&data, bot).await.unwrap_err();
            assert!(refusal.contains("Reconnect the original daemon"), "{refusal}");
        }
        assert!(f.boxes.runtime_for_cleanup(&data, &mut CleanupPass::default()).await.is_err());
        assert_eq!(f.log().len(), before);
        let refused = setup::enable(&data, &folders, f.boxes.image(), true, &mut |_| {})
            .await.unwrap_err();
        assert!(refused.contains("cleanup journal"), "{refused}");
        // Consent from an older release had no daemon identity attached to it.
        fs::write(&cli, original).unwrap();
        let mut legacy = settings(&data);
        legacy.daemon = None;
        save(&data, &legacy).unwrap();
        assert!(
            f.boxes
                .ensure(&data, "bea")
                .await
                .unwrap_err()
                .contains("enable --allow-rootful")
        );
        setup::enable(&data, &folders, f.boxes.image(), true, &mut |_| {})
            .await
            .unwrap();
        f.boxes.ensure(&data, "bea").await.unwrap();
    }

    #[tokio::test]
    async fn switching_from_rootless_to_rootful_requires_explicit_consent() {
        let f = fake(false, "").await;
        let data = f.data();
        let folders = f.boxes.folders();
        let cli = folders[0].join("docker");
        let rootful = fs::read_to_string(&cli).unwrap();
        fs::write(&cli, rootful.replace("fixture\\n[]", "fixture\\n[\"name=rootless\"]")).unwrap();
        setup::enable(&data, &folders, f.boxes.image(), false, &mut |_| {})
            .await
            .unwrap();
        f.boxes.ensure(&data, "ana").await.unwrap();
        fs::write(&cli, rootful).unwrap();
        assert!(
            f.boxes
                .ensure(&data, "bea")
                .await
                .unwrap_err()
                .contains("Reconnect the original daemon")
        );
    }

    #[tokio::test]
    async fn status_and_restarted_box_refuse_the_same_saved_daemon_mismatch() {
        let home = tempfile::tempdir().unwrap();
        let data = home.path().join("data");
        let bin = fake_cli(home.path(), 1234, r#"
            if [ "$1" = info ] && [ -f "$(dirname "$0")/replacement" ]; then
                printf 'other-daemon\n[]\n'
                exit 0
            fi
        "#);
        let folders = [bin.clone()];
        let socket = runtime::DockerTarget::Host("unix:///fixture.sock".into());
        setup::enable_selected(&data, &folders, "local/swarmhub-browser:dev", setup::RootfulApproval::LocalCli, Some(&socket), None, None, &mut |_| {})
            .await
            .unwrap();
        let restarted = Boxes::with_folders(Vec::new());
        assert_eq!(setup::status(&data, &[], restarted.image()).await["isolates"], true);

        fs::write(bin.join("replacement"), "").unwrap();
        let status = setup::status(&data, &[], restarted.image()).await;
        let why = Arc::new(restarted).ensure(&data, "ana").await.err().unwrap();
        assert!(why.contains(status["isolates"].as_str().unwrap()), "{why}");
        assert!(!why.contains("other-daemon"));
        let log = fs::read_to_string(home.path().join("log")).unwrap();
        assert!(!log.lines().any(|line| line.starts_with("create ")));
    }

    #[tokio::test]
    async fn an_unanswered_probe_is_not_remembered_and_not_called_root() {
        let fake = fake(false, "case \"$*\" in *SecurityOptions*) if [ -f \"$(dirname \"$0\")/FLAG\" ]; then printf 'fixture\\n[\"name=rootless\"]\\n'; else exit 1; fi; exit 0 ;; esac").await;
        let data = fake.data();
        save(
            &data,
            &Settings {
                enabled: true,
                runtime: Some(Kind::Docker),
                rootful_ok: false,
                daemon: None,
                docker: None,
                bot: None,
                bot_by: None,
                bot_at_ms: None,
                allow_lan_endpoints: String::new(),
                pairing_revision: 0,
            },
        )
        .unwrap();
        let why = fake.boxes.ensure(&data, "ab").await.err().unwrap();
        assert!(why.starts_with("Docker daemon info probe exited unsuccessfully."), "{why}");
        // A newly available daemon cannot establish affinity for unverified legacy state.
        fs::write(fake.dir.path().join("bin/FLAG"), "").unwrap();
        let why = fake.boxes.ensure(&data, "ab").await.unwrap_err();
        assert_eq!(why, setup::LEGACY_MIGRATION);
        assert!(settings(&data).daemon.is_none());
    }

    #[tokio::test]
    async fn a_rootless_runtime_starts_without_rootful_consent() {
        let fake = fake(
            false,
            "case \"$*\" in *SecurityOptions*) printf 'fixture\\n[\"name=rootless\"]\\n'; exit 0 ;; esac",
        )
        .await;
        let data = fake.data();
        setup::enable(&data, &fake.boxes.folders(), fake.boxes.image(), false, &mut |_| {})
            .await.unwrap();
        assert!(fake.boxes.ensure(&data, "ab").await.is_ok());
        assert!(fake.log().iter().any(|l| l.starts_with("create ")));
    }

    #[tokio::test]
    async fn a_long_pull_says_it_is_still_going() {
        let fake = fake(
            true,
            "case \"$1\" in pull) sleep 1 ;; image) echo 'No such image' >&2; exit 1 ;; esac",
        )
        .await;
        let runtime = fake.boxes.runtime().await.unwrap();
        let mut lines = Vec::new();
        let mut say = |l: &str| lines.push(l.to_string());
        prepare_image(
            &runtime,
            "registry.example/x@sha256:abc",
            true,
            Duration::from_millis(200),
            Some(&mut say),
            None,
        )
        .await
        .unwrap();
        assert!(lines.len() >= 2 && lines[0].starts_with("Still pulling"), "{lines:?}");
    }

    #[tokio::test]
    async fn a_server_that_never_had_a_box_calls_no_cli() {
        let f = fake(false, "").await;
        f.boxes.adopt_or_stop(&f.data()).await;
        f.boxes.stop(&f.data(), "ana", true).await.unwrap();
        assert!(f.log().is_empty());
    }

    #[tokio::test]
    async fn forgetting_a_bot_removes_its_volume() {
        let f = fake(true, "").await;
        for bot in ["ana", "bea"] {
            f.boxes.ensure(&f.data(), bot).await.unwrap();
        }
        for bot in ["ana", "bea"] {
            // Deletion also cleans owned profiles after the workspace setting is off.
            if bot == "bea" {
                save(
                    &f.data(),
                    &Settings {
                        enabled: false,
                        ..settings(&f.data())
                    },
                )
                .unwrap();
            }
            f.boxes.stop(&f.data(), bot, true).await.unwrap();
            let owner = f.owner(bot);
            assert!(!f.present("container", &owner.box_name()));
            assert!(!f.present("container", &owner.door_name()));
            assert!(!f.present("network", &owner.network_name()));
            assert!(!f.present("volume", &owner.volume_name()));
        }
    }

    #[tokio::test]
    async fn a_timed_out_create_is_reconciled_again_after_the_first_absence_check() {
        let f = fake(
            true,
            r#"case "$*" in
            'create --name swarmhub-browser-box-'*)
                if [ -f "$(dirname "$0")/timeout" ]; then
                    echo 'Docker command timed out after 120 seconds.' >&2; exit 1
                fi ;;
        esac"#,
        )
        .await;
        let timeout = f.dir.path().join("bin/timeout");
        fs::write(&timeout, "").unwrap();
        let data = f.data();
        let why = f.boxes.ensure(&data, "ana").await.unwrap_err();
        assert!(why.contains("creating box") && why.contains("timed out"), "{why}");
        let owner = f.owner("ana");
        assert!(!f.present("container", &owner.door_name()));
        assert!(!f.present("network", &owner.network_name()));
        assert!(!f.present("volume", &owner.volume_name()));
        let record = cleanup::record(&data, "ana").unwrap().unwrap();
        assert!(record.pending && record.recheck_ms > crate::history::now());

        // Model the daemon committing a create after its caller timed out.
        fs::remove_file(timeout).unwrap();
        let runtime = f.boxes.runtime().await.unwrap();
        runtime.prepare_resources(&owner).await.unwrap();
        runtime.exec(runtime.create_box(&owner, "image", &runtime::Locale::default())).await.unwrap();
        rusqlite::Connection::open(data.join("workspace.sqlite3"))
            .unwrap()
            .execute("UPDATE browser_box_cleanup SET recheck_ms=0 WHERE bot='ana'", [])
            .unwrap();
        Boxes::with_folders(f.boxes.folders()).sweep(&data).await;
        assert!(cleanup::record(&data, "ana").unwrap().is_none());
        assert!(!f.present("container", &owner.box_name()));
        assert!(!f.present("network", &owner.network_name()));
        assert!(!f.present("volume", &owner.volume_name()));
    }

    #[tokio::test]
    async fn stop_retains_a_durable_obligation_while_the_daemon_is_unavailable() {
        let f = fake(
            true,
            r#"if [ -f "$(dirname "$0")/offline" ]; then
            echo 'Cannot connect to the Docker daemon' >&2; exit 1
        fi"#,
        )
        .await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        let owner = f.owner("ana");
        let offline = f.dir.path().join("bin/offline");
        fs::write(&offline, "").unwrap();
        assert!(f.boxes.stop(&f.data(), "ana", false).await.is_err());
        assert_eq!(f.boxes.state(&f.data(), "ana"), "stopping");
        assert!(f.boxes.running.lock().unwrap().contains_key("ana"));
        assert!(cleanup::record(&f.data(), "ana").unwrap().unwrap().pending);
        assert!(f.present("container", &owner.box_name()));
        let restarted = Boxes::with_folders(f.boxes.folders());
        fs::remove_file(&offline).unwrap();
        restarted.sweep(&f.data()).await;
        assert_eq!(restarted.state(&f.data(), "ana"), "stopped");
        assert!(!f.present("container", &owner.box_name()));
        assert!(!f.present("container", &owner.door_name()));
        assert!(f.present("volume", &owner.volume_name()));
        assert!(!cleanup::record(&f.data(), "ana").unwrap().unwrap().pending);
    }

    #[test]
    fn the_deny_list_adds_the_64_of_each_global_ipv6_address() {
        let found = [
            "192.168.1.5",
            "2001:db8:1:2:abcd:ef01:2345:6789",
            "fe80::1",
            "fd00::5",
            "2a01:4f8::9",
            "2001:db8:1:2::77",
        ]
        .map(String::from);
        assert_eq!(
            deny_list(&found),
            [
                "192.168.1.5",
                "2001:db8:1:2:abcd:ef01:2345:6789",
                "fe80::1",
                "fd00::5",
                "2a01:4f8::9",
                "2001:db8:1:2::77",
                "2001:db8:1:2::/64",
                "2a01:4f8::/64",
            ]
            .map(String::from)
        );
    }

    #[test]
    fn host_addresses_are_plain_non_loopback_ips() {
        let found = host_addresses();
        let mut seen = std::collections::HashSet::new();
        for address in &found {
            let ip: std::net::IpAddr = address.parse().unwrap_or_else(|_| panic!("{address:?}"));
            assert!(!ip.is_loopback() && !ip.is_unspecified(), "{address}");
            assert!(seen.insert(address.clone()), "duplicate {address}");
        }
    }

    #[tokio::test]
    async fn status_distinguishes_docker_permission_denied_stopped_missing_and_rootful() {
        let empty = tempfile::tempdir().unwrap();
        let data = empty.path().join("data");
        let missing = setup::status(&data, &[empty.path().to_path_buf()], "local/test").await;
        assert_eq!(missing["diagnosis"], "not_installed");
        assert_eq!(missing["runtime"], serde_json::Value::Null);

        let perm = fake(
            false,
            "case \"$*\" in *SecurityOptions*) echo 'permission denied while trying to connect to the Docker daemon socket at unix:///var/run/docker.sock' >&2; exit 1 ;; esac",
        )
        .await;
        let perm_status = setup::status(&perm.data(), &perm.boxes.folders(), perm.boxes.image()).await;
        assert_eq!(perm_status["runtime"], "docker");
        assert_eq!(perm_status["diagnosis"], "permission_denied");
        assert!(
            perm_status["isolates"]
                .as_str()
                .is_some_and(|s| s.contains("permission") && s.contains("usermod -aG docker")),
            "{perm_status}"
        );

        let stopped = fake(
            false,
            "case \"$*\" in *SecurityOptions*) echo 'Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?' >&2; exit 1 ;; esac",
        )
        .await;
        let stopped_status =
            setup::status(&stopped.data(), &stopped.boxes.folders(), stopped.boxes.image()).await;
        assert_eq!(stopped_status["runtime"], "docker");
        assert_eq!(stopped_status["diagnosis"], "daemon_not_running");
        assert!(
            stopped_status["isolates"]
                .as_str()
                .is_some_and(|s| s.contains("not running")),
            "{stopped_status}"
        );

        let rootful = fake(false, "").await;
        let rootful_status =
            setup::status(&rootful.data(), &rootful.boxes.folders(), rootful.boxes.image()).await;
        assert_eq!(rootful_status["diagnosis"], "rootful_consent_required");
        assert_eq!(rootful_status["isolates"], true);
        assert_eq!(rootful_status["rootless"], false);

        let rootless = fake(
            false,
            "case \"$*\" in *SecurityOptions*) printf 'fixture\\n[\"name=rootless\"]\\n'; exit 0 ;; esac",
        )
        .await;
        let rootless_status =
            setup::status(&rootless.data(), &rootless.boxes.folders(), rootless.boxes.image()).await;
        assert_eq!(rootless_status["diagnosis"], "ready");
        assert_eq!(rootless_status["isolates"], true);
        assert_eq!(rootless_status["rootless"], true);
    }
}
