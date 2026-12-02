//! The per-bot browser box: a sealed container with a real browser, reached only through a door.
//! This file holds the per-server setting and the shared secrets; `runtime` talks to the container CLI.

pub(crate) mod relay;
mod routes;
mod setup;
pub(crate) mod runtime;

pub(crate) use routes::{known, routes};
pub(crate) use setup::{disable, enable, status as setup_status, stop_all};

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
        atomic::{AtomicBool, AtomicU64, Ordering},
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

/// The three secrets shared by the door and the box, made fresh for every start.
#[derive(Clone)]
pub(crate) struct Secrets {
    pub view: String,
    pub control: String,
    pub tool: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub(crate) struct Settings {
    pub enabled: bool,
    pub runtime: Option<Kind>,
    pub rootful_ok: bool,
}

pub(crate) fn settings(data: &Path) -> Settings {
    fs::read(data.join(SETTINGS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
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

pub(crate) fn enabled(data: &Path) -> bool {
    settings(data).enabled
}

/// The name SwarmHub registers the browser's MCP server under in every agent program. It is reserved:
/// a person's own server named `browser` must never share the browser's exemption from review.
pub(crate) const SERVER: &str = "swarmhub_browser";
/// Set to `1` on the agent's environment when its launch registered `SERVER` (`approvals::browser_exempt`).
pub(crate) const TOOL_ENV: &str = "SWARMHUB_BROWSER_TOOL";

/// Whether a launch gets the browser tool: the box is on for this server, the launch has MCP tools,
/// and it is a bot's own agent (helpers and agents of no bot never get one; `relay` refuses them too).
pub(crate) fn browser_for(journal: &Path, launch_key: &str) -> bool {
    if std::env::var("SWARMHUB_DISABLE_MCP").as_deref() == Ok("1")
        || !enabled(journal.parent().unwrap_or(Path::new(".")))
    {
        return false;
    }
    crate::history::connection(journal)
        .and_then(|db| crate::bots::of_launch(&db, launch_key))
        .is_ok_and(|who| matches!(who, crate::bots::Who::Bot(_)))
}

// MARK: Lifecycle

const OFF: &str = "The browser box is off on this server.";
const NO_RUNTIME: &str = "The browser box needs Docker or OrbStack on this server.";
const BUILD_FIRST: &str = "Build the image first: docker build -t local/swarmhub-browser:dev HerdrWorkspace/browser-box";
/// How often a long image pull says it is still going.
pub(crate) const PULL_NOTE: Duration = Duration::from_secs(30);
const GATE_WAIT: Duration = Duration::from_secs(30);
const KNOCK_WAIT: Duration = Duration::from_secs(5);
/// How long a start waits for an old door and box of the bot to be gone. Both run with `--rm`, so
/// right after one exits Docker may still be removing it, and `run --name` would find the name taken.
const REMOVED_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
const STILL_THERE: &str = "The browser box could not start: its previous containers are still being removed; try again in a moment.";
const IDLE: Duration = Duration::from_secs(15 * 60);
pub(crate) const REMOVED: &str = "This bot was removed.";

/// Whether the bot is still registered: `Err` with the refusal when it was removed (or cannot be checked).
pub(crate) type Present = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// Never prints the values.
impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets(..)")
    }
}

impl Secrets {
    /// Three fresh secrets, 64 hex characters each.
    pub(crate) fn generate() -> Result<Self, String> {
        let random = SystemRandom::new();
        let one = || -> Result<String, String> {
            let mut bytes = [0u8; 32];
            random.fill(&mut bytes).map_err(|_| "The browser box could not make its secrets.".to_string())?;
            Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
        };
        Ok(Secrets { view: one()?, control: one()?, tool: one()? })
    }

    fn of(&self, service: Service) -> &str {
        match service {
            Service::View => &self.view,
            Service::Control => &self.control,
            Service::Tool => &self.tool,
        }
    }
}

/// Which of the door's three listeners a connection is for; each has its own secret.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Service {
    View,
    Control,
    Tool,
}

struct Running {
    port: u16,
    secrets: Secrets,
    last_use: Instant,
    viewers: usize,
    tools: usize,
    /// Which start this record is, so a guard from an earlier box cannot count down a newer one.
    generation: u64,
}

/// The running boxes of this server. The records sit behind a plain mutex that is never held
/// across an await (guards update it from `Drop`); starts and stops of one bot are serialized
/// by that bot's own async lock.
pub(crate) struct Boxes {
    running: Mutex<HashMap<String, Running>>,
    starts: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    runtime: tokio::sync::Mutex<Option<Runtime>>,
    pulled: AtomicBool,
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
}

impl Default for Boxes {
    fn default() -> Self {
        Boxes {
            running: Mutex::default(),
            starts: Mutex::default(),
            runtime: tokio::sync::Mutex::default(),
            pulled: AtomicBool::new(false),
            generations: AtomicU64::new(0),
            folders: None,
            image: IMAGE.to_string(),
            openings: Mutex::default(),
            startup: Arc::default(),
            present: std::sync::OnceLock::new(),
        }
    }
}

/// A local image must exist already (it is built, never pulled); a published one is pulled when `pull`
/// and it is not here yet.
pub(crate) async fn prepare_image(
    runtime: &Runtime,
    image: &str,
    pull: bool,
    every: Duration,
    mut say: Option<&mut (dyn FnMut(&str) + Send)>,
) -> Result<(), String> {
    let inspect = vec!["image".into(), "inspect".into(), image.into()];
    if image.starts_with("local/") {
        return runtime.exec(inspect).await.map(|_| ()).map_err(|_| BUILD_FIRST.to_string());
    }
    // An image already here (pinned by digest, so it is the right one) needs no trip to the registry.
    if pull && runtime.exec(inspect).await.is_err() {
        // The pull may take minutes on a slow link: say so every so often while it runs.
        let pulling = runtime.exec(runtime.pull(image));
        tokio::pin!(pulling);
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        let result = loop {
            tokio::select! {
                done = &mut pulling => break done,
                _ = tick.tick() => if let Some(say) = say.as_deref_mut() {
                    say("Still pulling the browser image...");
                },
            }
        };
        result.map_err(could_not_start)?;
    }
    Ok(())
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
    output.lines().find_map(|line| line.trim().rsplit_once(':')?.1.parse().ok())
}

/// Container names in `list_ours` output that are ours: one per line, or Apple's JSON listing.
fn our_names(output: &str) -> Vec<String> {
    fn walk(value: &serde_json::Value, found: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) if s.starts_with("swarmhub-browser-") && !found.contains(s) => found.push(s.clone()),
            serde_json::Value::Array(items) => items.iter().for_each(|v| walk(v, found)),
            serde_json::Value::Object(map) => map.values().for_each(|v| walk(v, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(output) {
        walk(&json, &mut found);
        return found;
    }
    for line in output.lines().map(str::trim) {
        if line.starts_with("swarmhub-browser-") && !found.iter().any(|f| f == line) {
            found.push(line.to_string());
        }
    }
    found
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

/// Opens the door's port and passes its gate: `SWARMHUB <secret>\n`, answered `OK\n`.
async fn knock(port: u16, secret: &str) -> Result<TcpStream, String> {
    let attempt = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        stream.write_all(format!("SWARMHUB {secret}\n").as_bytes()).await?;
        let mut reply = [0u8; 3];
        stream.read_exact(&mut reply).await?;
        if &reply == b"OK\n" { Ok(stream) } else { Err(io::Error::other("unexpected reply")) }
    };
    match tokio::time::timeout(KNOCK_WAIT, attempt).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(_)) | Err(_) => Err("The browser box did not answer.".into()),
    }
}

impl Boxes {
    #[cfg(test)]
    fn with_folders(folders: Vec<PathBuf>) -> Self {
        Boxes { folders: Some(folders), ..Boxes::default() }
    }

    pub(crate) fn set_present(&self, present: Present) {
        let _ = self.present.set(present);
    }

    fn check_present(&self, bot: &str) -> Result<(), String> {
        self.present.get().map_or(Ok(()), |present| present(bot))
    }

    fn start_lock(&self, bot: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.starts.lock().unwrap().entry(bot.to_string()).or_default().clone()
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

    async fn runtime(&self) -> Option<Runtime> {
        let mut cached = self.runtime.lock().await;
        if cached.is_none() {
            let found = runtime::find(&self.folders()).await;
            // A runtime whose probe got no answer is looked at again next time.
            if found.as_ref().is_some_and(|r| r.known) {
                *cached = found;
            } else {
                return found;
            }
        }
        cached.clone()
    }

    /// The runtime to clear boxes away with, or None on a server that never had one.
    async fn runtime_for_cleanup(&self, data: &Path) -> Option<Runtime> {
        let set = settings(data);
        if !set.enabled && set.runtime.is_none() {
            return None;
        }
        self.runtime().await
    }

    /// The box's door port and secrets, starting the box first when it is not running.
    /// The start runs in its own task holding the bot's lock: a caller that goes away mid-start
    /// leaves a recorded box (or a cleaned-up failure), never untracked containers.
    pub(crate) async fn ensure(self: &Arc<Self>, data: &Path, bot: &str) -> Result<(u16, Secrets), String> {
        runtime::valid_bot(bot)?;
        // Turned off from the command line or the settings: a recorded box no longer serves calls.
        if !enabled(data) {
            return Err(OFF.into());
        }
        // A session opened before the bot was removed may still call: it gets no box back.
        self.check_present(bot)?;
        if let Some(found) = self.running(bot) {
            return Ok(found);
        }
        // Waits for the startup cleanup of leftover boxes, which would otherwise remove this one.
        drop(self.startup.read().await);
        let starting = self.start_lock(bot).lock_owned().await;
        if let Some(found) = self.running(bot) {
            return Ok(found);
        }
        let (this, data, bot) = (self.clone(), data.to_path_buf(), bot.to_string());
        tokio::spawn(async move {
            let _starting = starting;
            this.start_locked(&data, &bot).await
        })
        .await
        .map_err(|_| could_not_start("the start was interrupted.".into()))?
    }

    /// The start itself; the caller holds the bot's lock.
    async fn start_locked(&self, data: &Path, bot: &str) -> Result<(u16, Secrets), String> {
        let mut set = settings(data);
        if !set.enabled {
            return Err(OFF.into());
        }
        // Checked again under the bot's lock: the removal's stop holds it while clearing the box away.
        self.check_present(bot)?;
        let mut runtime = self.runtime().await.ok_or(NO_RUNTIME)?;
        match set.runtime {
            // Boxes start only on the runtime the person turned the box on for.
            Some(kind) if kind != runtime.kind => {
                runtime = runtime::find_kind(&self.folders(), Some(kind)).await.ok_or_else(|| {
                    format!(
                        "The browser box was turned on for {}, which is no longer on this server. Run `swarmhub-herdr service browser enable` again.",
                        setup::name(kind)
                    )
                })?;
            }
            Some(_) => {}
            None => {
                set.runtime = Some(runtime.kind);
                if let Err(error) = save(data, &set) {
                    eprintln!("SwarmHub could not record the browser box runtime: {error}");
                }
            }
        }
        if !runtime.known {
            return Err(format!(
                "Could not check whether {} runs as root (it did not answer); try again in a moment.",
                setup::name(runtime.kind)
            ));
        }
        if !runtime.rootless && !set.rootful_ok {
            return Err(format!(
                "The browser box's {} runs as root now; run `swarmhub-herdr service browser enable --allow-rootful` to allow it.",
                setup::name(runtime.kind)
            ));
        }
        runtime.can_isolate().await?;
        self.image_ready(&runtime).await?;
        let started = self.start(&runtime, bot).await;
        match started {
            Ok((port, secrets)) => {
                let generation = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
                self.running.lock().unwrap().insert(
                    bot.to_string(),
                    Running { port, secrets: secrets.clone(), last_use: Instant::now(), viewers: 0, tools: 0, generation },
                );
                Ok((port, secrets))
            }
            Err(why) => {
                // Door and box go together: a half start leaves neither.
                if let Ok(steps) = runtime.remove(bot, false) {
                    let _ = runtime.exec(steps[0].clone()).await;
                }
                Err(why)
            }
        }
    }

    async fn image_ready(&self, runtime: &Runtime) -> Result<(), String> {
        prepare_image(runtime, &self.image, !self.pulled.load(Ordering::Acquire), PULL_NOTE, None).await?;
        self.pulled.store(true, Ordering::Release);
        Ok(())
    }

    /// network -> volume -> door (secrets in its environment) -> door joins the network -> box -> port -> gate.
    async fn start(&self, runtime: &Runtime, bot: &str) -> Result<(u16, Secrets), String> {
        let tolerate_existing = |result: Result<String, String>| match result {
            Err(why) if !why.to_ascii_lowercase().contains("already exists") => Err(could_not_start(why)),
            _ => Ok(()),
        };
        tolerate_existing(runtime.exec(runtime.network_create(bot)?).await)?;
        tolerate_existing(runtime.exec(runtime.volume_create(bot)?).await)?;
        // A leftover door or box of the same name would make `run` fail.
        let _ = runtime.exec(runtime.remove(bot, false)?[0].clone()).await;
        self.until_removed(runtime, bot).await?;
        let secrets = Secrets::generate()?;
        let door = runtime.run_door(bot, &self.image, &deny_list(&host_addresses()))?;
        runtime.exec_with_env(door, Runtime::door_env(&secrets)).await.map_err(could_not_start)?;
        runtime.exec(runtime.connect_door(bot)?).await.map_err(could_not_start)?;
        runtime.exec(runtime.run_box(bot, &self.image)?).await.map_err(could_not_start)?;
        let answer = runtime.exec(runtime.port_of_door(bot)?).await.map_err(could_not_start)?;
        let port = parse_port(&answer).ok_or_else(|| could_not_start(format!("the door has no port ({})", answer.trim())))?;
        let deadline = Instant::now() + GATE_WAIT;
        loop {
            if knock(port, &secrets.tool).await.is_ok() {
                return Ok((port, secrets));
            }
            if Instant::now() >= deadline {
                return Err(could_not_start("the door did not answer within 30 seconds.".into()));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Waits until neither the bot's door nor its box is listed any more (a removal Docker had
    /// already begun finishes on its own); a clear error when they are still there.
    async fn until_removed(&self, runtime: &Runtime, bot: &str) -> Result<(), String> {
        let names = [runtime::door_name(bot), runtime::box_name(bot)];
        let deadline = Instant::now() + REMOVED_WAIT;
        loop {
            let listed = runtime.exec(runtime.list_ours()).await.map_err(could_not_start)?;
            let left = our_names(&listed);
            if !names.iter().any(|name| left.contains(name)) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(STILL_THERE.into());
            }
            // Asked again: a container that was mid-removal may have been left stopped instead.
            let _ = runtime.exec(runtime.remove(bot, false)?[0].clone()).await;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// A connection through the door's gate to one of its services. A recorded box that no longer
    /// answers (it exited, or was removed outside SwarmHub) is started again once, within this call.
    pub(crate) async fn connect(self: &Arc<Self>, data: &Path, bot: &str, service: Service) -> Result<TcpStream, String> {
        let (port, secrets) = self.ensure(data, bot).await?;
        if let Ok(stream) = knock(port, secrets.of(service)).await {
            return Ok(stream);
        }
        self.forget_box(bot, &secrets);
        let (port, secrets) = self.ensure(data, bot).await?;
        match knock(port, secrets.of(service)).await {
            Ok(stream) => Ok(stream),
            Err(why) => {
                // The box just started does not answer either: it is stopped, not left running untracked.
                let lock = self.start_lock(bot);
                let _stopping = lock.lock().await;
                let ours = {
                    let mut running = self.running.lock().unwrap();
                    let ours = running.get(bot).is_some_and(|record| record.secrets.tool == secrets.tool);
                    if ours {
                        running.remove(bot);
                    }
                    ours
                };
                if ours {
                    self.clear_away(data, bot, false).await;
                }
                Err(why)
            }
        }
    }

    /// Drops the bot's record when it is still the box with these secrets (a concurrent caller
    /// may already have started a newer one, which stays).
    fn forget_box(&self, bot: &str, secrets: &Secrets) {
        let mut running = self.running.lock().unwrap();
        if running.get(bot).is_some_and(|record| record.secrets.tool == secrets.tool) {
            running.remove(bot);
        }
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
        ViewerHeld(Held { boxes: self.clone(), bot: bot.to_string(), viewer: true, generation })
    }

    /// Held while the agent's tool has a connection open (counted only; calls keep a box alive via `touch`).
    pub(crate) fn tool(self: &Arc<Self>, bot: &str) -> ToolHeld {
        let generation = self.count_up(bot, false);
        ToolHeld(Held { boxes: self.clone(), bot: bot.to_string(), viewer: false, generation })
    }

    /// Stops the bot's door and box; with `remove_volume` also removes its network and profile volume.
    pub(crate) async fn stop(&self, data: &Path, bot: &str, remove_volume: bool) {
        if runtime::valid_bot(bot).is_err() {
            return;
        }
        let lock = self.start_lock(bot);
        let _stopping = lock.lock().await;
        self.running.lock().unwrap().remove(bot);
        self.clear_away(data, bot, remove_volume).await;
    }

    /// The container commands of a stop; the caller holds the bot's lock and has dropped its record.
    async fn clear_away(&self, data: &Path, bot: &str, remove_volume: bool) {
        let Some(runtime) = self.runtime_for_cleanup(data).await else { return };
        let steps = if remove_volume {
            runtime.remove(bot, true)
        } else {
            runtime.stop(bot).map(|step| vec![step])
        };
        for step in steps.unwrap_or_default() {
            if let Err(why) = runtime.exec(step).await
                && remove_volume
                && !why.to_ascii_lowercase().contains("no such")
            {
                eprintln!("SwarmHub browser box cleanup for {bot}: {why}");
            }
        }
    }

    /// At start: any box still running belongs to an earlier process whose secrets are gone.
    pub(crate) async fn adopt_or_stop(&self, data: &Path) {
        let Some(runtime) = self.runtime_for_cleanup(data).await else { return };
        let Ok(listed) = runtime.exec(runtime.list_ours()).await else { return };
        let names = our_names(&listed);
        if names.is_empty() {
            return;
        }
        let mut args: Vec<std::ffi::OsString> = vec!["rm".into(), "-f".into()];
        args.extend(names.into_iter().map(Into::into));
        if let Err(why) = runtime.exec(args).await {
            eprintln!("SwarmHub could not stop leftover browser boxes: {why}");
        }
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

    /// Stops every box nobody watches that has not been used for 15 minutes.
    pub(crate) async fn sweep(&self, data: &Path) {
        // Turned off elsewhere: every record goes, whatever its viewers (the containers were stopped).
        let off = !enabled(data);
        let quiet = |r: &Running| off || (r.viewers == 0 && Instant::now().duration_since(r.last_use) > IDLE);
        let candidates: Vec<String> =
            self.running.lock().unwrap().iter().filter(|(_, r)| quiet(r)).map(|(bot, _)| bot.clone()).collect();
        for bot in candidates {
            let lock = self.start_lock(&bot);
            let _stopping = lock.lock().await;
            // Earlier stops took time: a box that got a viewer or a use meanwhile stays.
            {
                let mut running = self.running.lock().unwrap();
                if !running.get(&bot).is_some_and(quiet) {
                    continue;
                }
                running.remove(&bot);
            }
            self.clear_away(data, &bot, false).await;
        }
    }

    pub(crate) fn state(&self, data: &Path, bot: &str) -> &'static str {
        if !enabled(data) {
            return "off";
        }
        if self.running.lock().unwrap().contains_key(bot) {
            return "running";
        }
        let lock = self.start_lock(bot);
        if lock.try_lock().is_err() { "starting" } else { "stopped" }
    }

    #[cfg(test)]
    fn viewers_for_test(&self, bot: &str) -> usize {
        self.running.lock().unwrap().get(bot).map_or(0, |r| r.viewers)
    }

    #[cfg(test)]
    fn record_for_test(&self, bot: &str, port: u16) {
        let secrets = Secrets::generate().unwrap();
        self.running
            .lock()
            .unwrap()
            .insert(bot.to_string(), Running { port, secrets, last_use: Instant::now(), viewers: 0, tools: 0, generation: self.generations.fetch_add(1, Ordering::Relaxed) + 1 });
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

/// Kept only for its `Drop`, which counts the watcher down.
pub(crate) struct ViewerHeld(#[allow(dead_code)] Held);
/// Kept only for its `Drop`, which counts the connection down.
pub(crate) struct ToolHeld(#[allow(dead_code)] Held);

// MARK: For the bridge

fn data(w: &Workspace) -> &Path {
    w.history.file().parent().unwrap_or(Path::new("."))
}

pub(crate) async fn ensure(w: &Workspace, bot: &str) -> Result<(u16, Secrets), String> {
    w.browser_boxes.ensure(data(w), bot).await
}

pub(crate) async fn connect(w: &Workspace, bot: &str, service: Service) -> Result<TcpStream, String> {
    w.browser_boxes.connect(data(w), bot, service).await
}

pub(crate) async fn stop(w: &Workspace, bot: &str, remove_volume: bool) {
    w.browser_boxes.stop(data(w), bot, remove_volume).await
}

pub(crate) fn state(w: &Workspace, bot: &str) -> &'static str {
    w.browser_boxes.state(data(w), bot)
}

/// Opens the agents' browser socket, stops boxes left by an earlier run (starts wait for that), then
/// stops idle boxes every minute.
pub(crate) fn start_serving(w: Workspace) {
    let history = w.history.clone();
    w.browser_boxes.set_present(Arc::new(move |bot| match history.db().map(|db| crate::bots::one(&db, bot)) {
        Ok(Ok(Some(_))) => Ok(()),
        Ok(Ok(None)) => Err(REMOVED.into()),
        _ => Err("SwarmHub could not read its bot list; try again in a moment.".into()),
    }));
    // Taken before the socket opens: no start can run until the leftovers are gone.
    let cleanup = w.browser_boxes.cleanup_at_start(data(&w).to_path_buf());
    if let Err(error) = relay::listen(w.clone()) {
        eprintln!("SwarmHub agents have no browser tool: {error}");
    }
    tokio::spawn(async move {
        cleanup.await;
        loop {
            tokio::time::sleep(SWEEP_EVERY).await;
            w.browser_boxes.sweep(data(&w)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn settings_default_off_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!enabled(dir.path()));
        assert_eq!(settings(dir.path()), Settings::default());
        let saved = Settings { enabled: true, runtime: Some(Kind::Podman), rootful_ok: true };
        save(dir.path(), &saved).unwrap();
        assert!(enabled(dir.path()));
        assert_eq!(settings(dir.path()), saved);
        let mode = fs::metadata(dir.path().join(SETTINGS_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn unreadable_settings_fall_back_to_off() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(SETTINGS_FILE), "not json").unwrap();
        assert!(!enabled(dir.path()));
    }

    #[test]
    fn image_constant_is_set() {
        assert!(!IMAGE.is_empty());
    }
}

#[cfg(test)]
mod lifecycle_tests {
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
                .filter(|l| !l.starts_with("info "))
                .map(str::to_string)
                .collect()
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
        if enabled {
            save(&dir.path().join("data"), &Settings { enabled: true, rootful_ok: true, ..Settings::default() }).unwrap();
        }
        let boxes = Arc::new(Boxes::with_folders(vec![bin]));
        Fake { dir, boxes, knocks }
    }

    /// Writes a fake `docker` into `<dir>/bin` that logs its argv to `<dir>/log` and answers `port`
    /// with `127.0.0.1:<port>`; also creates `<dir>/data`. Returns the bin folder.
    pub(super) fn fake_cli(dir: &Path, port: u16, before: &str) -> PathBuf {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(dir.join("data")).unwrap();
        let log = dir.join("log");
        let envlog = dir.join("envlog");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{log}'\n{before}\ncase \"$1\" in\n  port) echo '127.0.0.1:{port}' ;;\n  run) case \"$*\" in *door*) echo \"$SWARMHUB_SECRET_VIEW $SWARMHUB_SECRET_CONTROL $SWARMHUB_SECRET_TOOL\" >> '{envlog}' ;; esac; echo id ;;\nesac\nexit 0\n",
            log = log.display(),
            envlog = envlog.display(),
        );
        let program = bin.join("docker");
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn position(log: &[String], start: &str) -> usize {
        log.iter().position(|l| l.starts_with(start)).unwrap_or_else(|| panic!("no {start:?} in {log:#?}"))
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
        assert_eq!(err, "The browser box needs Docker or OrbStack on this server.");
    }

    #[tokio::test]
    async fn first_use_creates_network_volume_box_door_in_order() {
        let f = fake(true, "").await;
        let (port, secrets) = f.boxes.ensure(&f.data(), "ana").await.unwrap();
        assert!(port > 0);
        let log = f.log();
        let order = [
            position(&log, "image inspect local/"),
            position(&log, "network create --internal"),
            position(&log, "volume create swarmhub-browser-ana"),
            position(&log, "rm -f swarmhub-browser-door-ana swarmhub-browser-ana"),
            position(&log, "run --name swarmhub-browser-door-ana "),
            position(&log, "network connect --alias door swarmhub-browser-ana swarmhub-browser-door-ana"),
            position(&log, "run --name swarmhub-browser-ana "),
            position(&log, "port swarmhub-browser-door-ana 7000/tcp"),
        ];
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
        let f = fake(
            true,
            "case \"$1 $2\" in 'network create'|'volume create') echo \"Error: network with name x already exists\" >&2; exit 1 ;; esac",
        )
        .await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
    }

    #[tokio::test]
    async fn a_missing_local_image_asks_for_a_build() {
        let f = fake(true, "[ \"$1\" = image ] && exit 1").await;
        let err = f.boxes.ensure(&f.data(), "ana").await.unwrap_err();
        assert_eq!(err, "Build the image first: docker build -t local/swarmhub-browser:dev HerdrWorkspace/browser-box");
        assert!(!f.log().iter().any(|l| l.starts_with("run ")));
    }

    #[tokio::test]
    async fn a_published_image_already_here_is_not_pulled() {
        let f = fake(true, "").await;
        let boxes = Arc::new(Boxes { image: "ghcr.io/x/swarmhub-browser@sha256:abc".into(), ..Boxes::with_folders(vec![f.dir.path().join("bin")]) });
        boxes.ensure(&f.data(), "ana").await.unwrap();
        boxes.ensure(&f.data(), "bea").await.unwrap();
        let log = f.log();
        assert_eq!(log.iter().filter(|l| *l == "image inspect ghcr.io/x/swarmhub-browser@sha256:abc").count(), 1, "{log:#?}");
        assert!(!log.iter().any(|l| l.starts_with("pull ")), "{log:#?}");
    }

    #[tokio::test]
    async fn a_missing_published_image_is_pulled_once_per_process() {
        let f = fake(true, "[ \"$1\" = image ] && exit 1").await;
        let boxes = Arc::new(Boxes { image: "ghcr.io/x/swarmhub-browser@sha256:abc".into(), ..Boxes::with_folders(vec![f.dir.path().join("bin")]) });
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
        let runs = f.log().iter().filter(|l| l.starts_with("run --name swarmhub-browser-ana ")).count();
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
        assert_eq!(f.log().iter().filter(|l| l.starts_with("run --name swarmhub-browser-ana ")).count(), 1);
        let (port, secrets) = f.boxes.running("ana").unwrap();
        assert_ne!(port, dead);
        assert_eq!(*f.knocks.lock().unwrap().last().unwrap(), format!("SWARMHUB {}", secrets.tool));
    }

    #[tokio::test]
    async fn a_box_still_being_removed_is_waited_for_before_run() {
        // `ps` lists the old door and box for the first 3 polls, then nothing.
        let f = fake(
            true,
            "if [ \"$1\" = ps ]; then c=\"$(dirname \"$0\")/polls\"; n=$(cat \"$c\" 2>/dev/null || echo 0); echo $((n + 1)) > \"$c\"; \
             [ \"$n\" -lt 3 ] && printf 'swarmhub-browser-door-ana\\nswarmhub-browser-ana\\n'; exit 0; fi",
        )
        .await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        let log = f.log();
        assert_eq!(log.iter().filter(|l| l.starts_with("ps -a ")).count(), 4, "{log:#?}");
        assert!(position(&log, "ps -a ") < position(&log, "run --name swarmhub-browser-door-ana "));
    }

    #[tokio::test]
    async fn a_box_that_is_never_removed_is_a_clear_error_and_nothing_runs() {
        let f = fake(true, "[ \"$1\" = ps ] && printf 'swarmhub-browser-ana\\n' && exit 0").await;
        let err = f.boxes.ensure(&f.data(), "ana").await.unwrap_err();
        assert_eq!(err, STILL_THERE);
        assert!(!f.log().iter().any(|l| l.starts_with("run ")), "{:#?}", f.log());
        assert!(f.boxes.running("ana").is_none());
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
        save(&data, &Settings { enabled: true, rootful_ok: true, ..Settings::default() }).unwrap();
        let boxes = Arc::new(Boxes::with_folders(vec![bin]));
        boxes.record_for_test("ana", 1);
        assert!(boxes.connect(&data, "ana", Service::View).await.is_err());
        assert!(boxes.running("ana").is_none());
        let log: Vec<String> = fs::read_to_string(dir.path().join("log")).unwrap().lines().map(str::to_string).collect();
        assert!(position(&log, "run --name swarmhub-browser-ana ") < position(&log, "stop swarmhub-browser-door-ana swarmhub-browser-ana"));
    }

    #[tokio::test]
    async fn forgetting_a_dead_box_leaves_a_newer_one() {
        let f = fake(true, "").await;
        f.boxes.record_for_test("ana", 1);
        let other = f.boxes.running("ana").unwrap().1;
        f.boxes.forget_box("ana", &Secrets::generate().unwrap());
        assert!(f.boxes.running("ana").is_some(), "a different box's record stays");
        f.boxes.forget_box("ana", &other);
        assert!(f.boxes.running("ana").is_none());
    }

    #[tokio::test]
    async fn a_failing_cli_is_reported_not_hung() {
        let f = fake(true, "[ \"$1\" = image ] && exit 0\n[ \"$1\" = info ] && { echo rootless; exit 0; }\necho 'Cannot connect to the Docker daemon' >&2\nexit 1").await;
        // The first run of a freshly written script can take seconds on a busy Mac (the system
        // checks new executables); find the runtime first so the 2 s below time only the start.
        assert!(f.boxes.runtime().await.is_some());
        let err = tokio::time::timeout(Duration::from_secs(2), f.boxes.ensure(&f.data(), "ana"))
            .await
            .expect("not hung")
            .unwrap_err();
        assert_eq!(err, "The browser box could not start: Cannot connect to the Docker daemon");
        assert_eq!(f.boxes.state(&f.data(), "ana"), "stopped");
    }

    #[tokio::test]
    async fn quiet_boxes_stop_and_watched_ones_do_not() {
        let f = fake(true, "").await;
        tokio::time::pause();
        f.boxes.record_for_test("ana", 1);
        f.boxes.record_for_test("bea", 2);
        let watching = f.boxes.viewer("bea");
        let _tool = f.boxes.tool("ana"); // An open tool connection does not keep a box alive.
        tokio::time::advance(Duration::from_secs(16 * 60)).await;
        tokio::time::resume();
        f.boxes.sweep(&f.data()).await;
        let log = f.log();
        assert!(log.contains(&"stop swarmhub-browser-door-ana swarmhub-browser-ana".to_string()), "{log:#?}");
        assert!(!log.iter().any(|l| l.contains("bea")), "{log:#?}");
        assert_eq!(f.boxes.state(&f.data(), "ana"), "stopped");
        assert_eq!(f.boxes.state(&f.data(), "bea"), "running");
        drop(watching);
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
        let f = fake(true, "case \"$*\" in 'run --name swarmhub-browser-ana '*) sleep 1 ;; esac").await;
        let (boxes, data) = (f.boxes.clone(), f.data());
        let caller = tokio::spawn(async move { boxes.ensure(&data, "ana").await });
        let mut waited = 0;
        while !f.log().iter().any(|l| l.starts_with("run --name swarmhub-browser-ana ")) {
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
        f.boxes.stop(&f.data(), "ana", false).await;
        f.boxes.record_for_test("ana", 2);
        let _new = f.boxes.viewer("ana");
        drop(old);
        assert_eq!(f.boxes.viewers_for_test("ana"), 1);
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
        assert!(f.log().is_empty());
    }

    #[tokio::test]
    async fn start_stops_leftover_boxes() {
        let f = fake(true, "[ \"$1\" = ps ] && printf 'swarmhub-browser-ana\\nswarmhub-browser-door-ana\\nsomething-else\\n' && exit 0").await;
        f.boxes.adopt_or_stop(&f.data()).await;
        let log = f.log();
        assert!(log.contains(&"rm -f swarmhub-browser-ana swarmhub-browser-door-ana".to_string()), "{log:#?}");
    }

    #[tokio::test]
    async fn a_start_waits_for_the_startup_cleanup() {
        // `ps` lists a leftover box once (the cleanup's look), then nothing; `rm` of leftovers is slow.
        let f = fake(
            true,
            "if [ \"$1\" = ps ]; then c=\"$(dirname \"$0\")/listed\"; [ -f \"$c\" ] && exit 0; touch \"$c\"; printf 'swarmhub-browser-ana\\n'; exit 0; fi\n\
             [ \"$*\" = 'rm -f swarmhub-browser-ana' ] && sleep 1",
        )
        .await;
        let cleanup = f.boxes.cleanup_at_start(f.data());
        let (boxes, data) = (f.boxes.clone(), f.data());
        let start = tokio::spawn(async move { boxes.ensure(&data, "ana").await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        cleanup.await;
        start.await.unwrap().unwrap();
        let log = f.log();
        assert!(position(&log, "rm -f swarmhub-browser-ana") < position(&log, "network create"), "{log:#?}");
        assert_eq!(f.boxes.state(&f.data(), "ana"), "running");
    }

    #[tokio::test]
    async fn a_removed_bot_never_gets_its_box_back() {
        let f = fake(true, "").await;
        let gone = Arc::new(Mutex::new(false));
        let seen = gone.clone();
        f.boxes.set_present(Arc::new(move |bot: &str| if bot == "ana" && *seen.lock().unwrap() { Err(REMOVED.to_string()) } else { Ok(()) }));
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        // The removal commits, then its stop runs; a call after that must not start the box again.
        *gone.lock().unwrap() = true;
        f.boxes.stop(&f.data(), "ana", true).await;
        let before = f.log().len();
        assert_eq!(f.boxes.ensure(&f.data(), "ana").await.unwrap_err(), "This bot was removed.");
        assert!(f.boxes.connect(&f.data(), "ana", Service::Tool).await.is_err());
        let after = f.log()[before..].to_vec();
        assert!(!after.iter().any(|l| l.starts_with("run ") || l.starts_with("volume create") || l.starts_with("network create")), "{after:#?}");
        // Another bot is not affected.
        f.boxes.ensure(&f.data(), "bea").await.unwrap();
    }

    #[tokio::test]
    async fn a_running_box_stops_serving_once_the_server_turns_it_off() {
        let fake = fake(true, "").await;
        let data = fake.data();
        fake.boxes.record_for_test("ab", 1);
        assert!(fake.boxes.ensure(&data, "ab").await.is_ok());
        // Disabling keeps the remembered runtime (`setup::disable` does too).
        save(&data, &Settings { runtime: Some(Kind::Docker), ..Settings::default() }).unwrap();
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
        save(&data, &Settings { enabled: true, runtime: Some(Kind::Podman), rootful_ok: false }).unwrap();
        let why = fake.boxes.ensure(&data, "ab").await.err().unwrap();
        assert_eq!(
            why,
            "The browser box was turned on for podman, which is no longer on this server. Run `swarmhub-herdr service browser enable` again."
        );
        assert_eq!(settings(&data).runtime, Some(Kind::Podman), "the saved runtime is not rewritten");
        assert!(fake.log().is_empty());
    }

    #[tokio::test]
    async fn a_rootful_runtime_needs_the_persons_consent() {
        let fake = fake(false, "").await;
        let data = fake.data();
        // The fake docker is rootful (its `info` names no rootless option).
        save(&data, &Settings { enabled: true, runtime: Some(Kind::Docker), rootful_ok: false }).unwrap();
        let why = fake.boxes.ensure(&data, "ab").await.err().unwrap();
        assert!(why.contains("runs as root now; run `swarmhub-herdr service browser enable --allow-rootful` to allow it."), "{why}");
        assert!(fake.log().iter().all(|l| !l.starts_with("run ")));
    }

    #[tokio::test]
    async fn an_unanswered_probe_is_not_remembered_and_not_called_root() {
        let fake = fake(false, "case \"$*\" in *SecurityOptions*) if [ -f \"$(dirname \"$0\")/FLAG\" ]; then echo rootless; else exit 1; fi ;; esac").await;
        let data = fake.data();
        save(&data, &Settings { enabled: true, runtime: Some(Kind::Docker), rootful_ok: false }).unwrap();
        let why = fake.boxes.ensure(&data, "ab").await.err().unwrap();
        assert_eq!(why, "Could not check whether docker runs as root (it did not answer); try again in a moment.");
        // The daemon answers now: the same Boxes starts a box without a restart.
        fs::write(fake.dir.path().join("bin/FLAG"), "").unwrap();
        assert!(fake.boxes.ensure(&data, "ab").await.is_ok());
    }

    #[tokio::test]
    async fn a_rootless_runtime_starts_without_rootful_consent() {
        let fake = fake(false, "case \"$*\" in *SecurityOptions*) echo rootless ;; esac").await;
        let data = fake.data();
        save(&data, &Settings { enabled: true, runtime: Some(Kind::Docker), rootful_ok: false }).unwrap();
        assert!(fake.boxes.ensure(&data, "ab").await.is_ok());
        assert!(fake.log().iter().any(|l| l.starts_with("run ")));
    }

    #[tokio::test]
    async fn a_long_pull_says_it_is_still_going() {
        let fake = fake(true, "case \"$1\" in pull) sleep 1 ;; image) exit 1 ;; esac").await;
        let runtime = fake.boxes.runtime().await.unwrap();
        let mut lines = Vec::new();
        let mut say = |l: &str| lines.push(l.to_string());
        prepare_image(&runtime, "registry.example/x@sha256:abc", true, Duration::from_millis(200), Some(&mut say)).await.unwrap();
        assert!(lines.len() >= 2 && lines[0].starts_with("Still pulling"), "{lines:?}");
    }

    #[tokio::test]
    async fn a_server_that_never_had_a_box_calls_no_cli() {
        let f = fake(false, "").await;
        f.boxes.adopt_or_stop(&f.data()).await;
        f.boxes.stop(&f.data(), "ana", true).await;
        assert!(f.log().is_empty());
    }

    #[tokio::test]
    async fn forgetting_a_bot_removes_its_volume() {
        let f = fake(true, "").await;
        f.boxes.ensure(&f.data(), "ana").await.unwrap();
        f.boxes.stop(&f.data(), "ana", true).await;
        let log = f.log();
        position(&log, "rm -f swarmhub-browser-door-ana swarmhub-browser-ana");
        position(&log, "network rm swarmhub-browser-ana");
        position(&log, "volume rm swarmhub-browser-ana");
        assert_eq!(f.boxes.state(&f.data(), "ana"), "stopped");
        // The setting was turned off later, but a runtime was recorded: the volume still goes.
        save(&f.data(), &Settings { enabled: false, runtime: Some(Kind::Docker), rootful_ok: false }).unwrap();
        f.boxes.stop(&f.data(), "bea", true).await;
        position(&f.log(), "volume rm swarmhub-browser-bea");
    }

    #[test]
    fn the_deny_list_adds_the_64_of_each_global_ipv6_address() {
        let found = ["192.168.1.5", "2001:db8:1:2:abcd:ef01:2345:6789", "fe80::1", "fd00::5", "2a01:4f8::9", "2001:db8:1:2::77"]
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
}
