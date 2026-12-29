//! Container runtime adapters. The argv builders are pure; `exec` runs one of them.
use super::{Secrets, docker_transport::{Ping, Steps, Transport, daemon_info, ping}};
pub(super) use resources::{CHROME_SESSION, FIRST_ENABLE, first_enable_intent, prepare_first_enable, workspace_marker};
#[cfg(test)]
pub(super) use resources::{ID_FILE, initialize_workspace};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

/// The password import, run by `node -e` in a one-off container (`Runtime::import_logins`).
const IMPORT_LOGINS: &str = include_str!("import_logins.js");
/// Persistent `/files` volume operations, run by `node -e` in a one-off container (`Runtime::files_op`).
const FILES_OP: &str = include_str!("files_op.js");

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
pub(crate) enum Kind {
    AppleContainer,
    Docker,
    Podman,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProbeIssue {
    /// Docker CLI is installed, but the workspace user lacks permission to access the daemon socket.
    PermissionDenied { host: String, user: Option<String> },
    /// Docker CLI is installed, but the daemon is not running or its socket cannot be reached.
    DaemonNotRunning { host: String },
    /// Docker did not answer with daemon identity/security options for another reason.
    Unavailable,
}

#[derive(Clone, Debug)]
pub(crate) struct Runtime {
    pub kind: Kind,
    pub program: PathBuf,
    pub rootless: bool,
    docker_ncpu: Option<u32>,
    box_cpus_override: Option<String>,
    /// Whether discovery established the security mode.
    pub known: bool,
    /// Why a Docker probe failed, when `known` is false.
    pub probe_issue: Option<ProbeIssue>,
    /// Fingerprint of the endpoint, daemon ID and security mode observed together.
    pub daemon: Option<String>,
    pub(crate) selection: Option<DockerSelection>,
    docker_probe_error: Option<DockerProbeError>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct DockerSelection {
    program: PathBuf,
    config: PathBuf,
    context: String,
    host: String,
}

#[derive(Clone, Debug)]
pub(crate) enum DockerTarget {
    Host(String),
    Context(String),
}

impl DockerTarget {
    fn select(&self, command: &mut tokio::process::Command) {
        command.env_remove("DOCKER_CONTEXT").env_remove("DOCKER_HOST");
        match self {
            Self::Host(host) => {
                command.env("DOCKER_HOST", host);
            }
            Self::Context(context) => {
                command.env("DOCKER_CONTEXT", context);
            }
        }
    }
}

/// Gets what a daemon answers, as it arrives.
pub(super) type Seen = std::sync::Arc<dyn Fn(&[u8]) + Send + Sync>;

impl DockerSelection {
    /// SwarmHub's own Docker (`own_docker`), which no Docker context names.
    pub(super) fn own(program: PathBuf, config: PathBuf, socket: &Path) -> Self {
        DockerSelection { program, config, context: "default".into(), host: format!("unix://{}", socket.display()) }
    }

    pub(super) fn program(&self) -> &Path {
        &self.program
    }

    pub(super) fn socket(&self) -> Option<&Path> {
        self.host.strip_prefix("unix://").map(Path::new)
    }

    /// The socket that probes ask directly. The endpoints of test fixtures sit right under `/`, where no test can
    /// listen; there the fake Docker CLI answers.
    fn probe_socket(&self) -> Option<&Path> {
        self.socket().filter(|path| !cfg!(test) || path.parent() != Some(Path::new("/")))
    }

    /// One try, without a word in the log: callers ask while the daemon is expected to be down. It has the patience
    /// of a whole info probe, because a "no" makes `own_docker::start` stop the VM by force.
    pub(super) async fn answers(&self) -> bool {
        match self.probe_socket() {
            Some(socket) => ping(socket, PROBE_LIMITS.info).await == Ping::Answered,
            None => docker_identity_once(self, PROBE_LIMITS.info, &mut Steps::default()).await.is_ok(),
        }
    }

    pub(super) fn description(&self) -> String {
        format!("{} ({})", self.context, self.host)
    }
}

fn docker_config(command: &mut tokio::process::Command, config: &Path) {
    command
        .env("DOCKER_CONFIG", config)
        .env_remove("DOCKER_CERT_PATH")
        .env_remove("DOCKER_TLS")
        .env_remove("DOCKER_TLS_VERIFY");
}

fn unix_socket(host: &str) -> bool {
    host.strip_prefix("unix://").is_some_and(|path| {
        path.starts_with('/') && path.len() > 1
            && !path.chars().any(|c| c.is_control() || matches!(c, '?' | '#' | '@'))
    })
}

pub(super) const DAEMON_HINT: &str = "Docker did not answer with its daemon identity and security options. Start Docker and check access to the selected context's daemon socket, then try again.";

/// The box's time zone and languages, so what pages see matches where its traffic leaves from (the
/// server): a captcha fails a browser in UTC and en-US behind a Polish address.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Locale {
    pub zone: String,
    /// In order of preference; the first is Chrome's own language.
    pub languages: Vec<String>,
}

impl Default for Locale {
    fn default() -> Self {
        Locale::for_zone("UTC")
    }
}

impl Locale {
    /// The languages that go with an IANA zone; a zone that is not one becomes UTC.
    pub(crate) fn for_zone(zone: &str) -> Locale {
        let zone = zone.parse::<chrono_tz::Tz>().map_or_else(|_| "UTC".to_string(), |tz| tz.name().to_string());
        let languages: &[&str] = match zone.as_str() {
            "Europe/Warsaw" => &["pl-PL", "pl", "en-US", "en"],
            _ => &["en-US", "en"],
        };
        Locale { zone, languages: languages.iter().map(|l| l.to_string()).collect() }
    }

    fn env(&self) -> [String; 3] {
        [
            format!("TZ={}", self.zone),
            format!("SWARMHUB_LANG={}", self.languages[0]),
            format!("SWARMHUB_ACCEPT_LANGUAGES={}", self.languages.join(",")),
        ]
    }
}

const NAME: &str = "swarmhub-browser";
const NO_ISOLATION: &str = "Apple's container cannot run the browser box: it cannot join a running container to a second network or publish a port on 127.0.0.1 only. Browser Box needs Docker here: SwarmHub's own, OrbStack or Docker Desktop.";
const PODMAN_UNVERIFIED: &str = "Podman's isolation is not verified yet; use Docker (rootless preferred).";

fn os(parts: &[&str]) -> Vec<OsString> {
    parts.iter().map(OsString::from).collect()
}

/// Bot ids go into container names, so only plain characters are allowed.
pub(crate) fn valid_bot(bot: &str) -> Result<(), String> {
    if !bot.is_empty() && bot.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        Ok(())
    } else {
        Err("The bot id has characters that cannot go into a container name.".into())
    }
}

#[path = "resources.rs"]
mod resources;
pub(crate) use resources::Owner;

fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

const PROBE_SECONDS: u64 = 10;
/// How often the daemon identity is asked for when the answer times out.
const PROBE_ATTEMPTS: u32 = 2;
/// An answer slower than this is logged: it is the early sign of a starved host.
const SLOW_PROBE: Duration = Duration::from_secs(3);
/// A timer that fires this much too late means that this process itself did not run.
const LATE_TIMER: Duration = Duration::from_secs(2);
/// The limit for the commands that only ask or change something small.
const QUICK_COMMAND: Duration = Duration::from_secs(30);
/// How often a timer checks beside a probe that this process still runs on time.
const TICK: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
struct ProbeLimits {
    info: Duration,
    ping: Duration,
}

const PROBE_LIMITS: ProbeLimits =
    ProbeLimits { info: Duration::from_secs(PROBE_SECONDS), ping: Duration::from_secs(2) };

/// The box's CPUs unless `SWARMHUB_BROWSER_CPUS` says otherwise: Chrome draws and encodes in software, and with
/// every CPU of a small Docker VM it starves `dockerd` itself.
const BOX_CPUS: f64 = 1.5;
const BOX_CPUS_ENV: &str = "SWARMHUB_BROWSER_CPUS";
const BOX_CPUS_BOUNDS: std::ops::RangeInclusive<f64> = 0.5..=4.0;

/// The door only passes bytes on: it was seen at about 22 MiB and 1% of a CPU.
const DOOR_CPUS: f64 = 0.5;
const DOOR_MEMORY: &str = "256m";

/// The value for `--cpus`; never more than the daemon has, which Docker refuses.
fn cpus_within(ncpu: Option<u32>, wanted: f64) -> String {
    let most = ncpu.filter(|&count| count > 0).map_or(wanted, f64::from);
    // Docker takes at most nine decimals.
    ((wanted.min(most) * 100.0).round() / 100.0).to_string()
}

fn box_cpus(ncpu: Option<u32>, asked: Option<&str>) -> String {
    let default_cpus = match ncpu.filter(|&count| count > 0) {
        Some(count) if count >= 3 => (f64::from(count) - 0.5).min(*BOX_CPUS_BOUNDS.end()),
        _ => BOX_CPUS,
    };
    let wanted = asked
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|cpus| BOX_CPUS_BOUNDS.contains(cpus))
        .unwrap_or(default_cpus);
    cpus_within(ncpu, wanted)
}

/// Spawns the command, retrying briefly while the program file is busy (ETXTBSY). Linux refuses to
/// run a file that any process still holds open for writing; when a program was just written (an
/// install or update, or a test fixture) and another thread forks at that moment, the fork's child
/// holds the write handle until it execs. The condition clears within milliseconds.
async fn spawn_retrying(command: &mut tokio::process::Command) -> std::io::Result<tokio::process::Child> {
    let mut tries = 0;
    loop {
        match command.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            other => return other,
        }
    }
}

/// Effective POSIX username of this workspace process, resolved thread-safely via `geteuid()`/`getpwuid_r`
/// (never from `USER`/`LOGNAME`).
pub(crate) fn current_user() -> Option<String> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut text = vec![0 as libc::c_char; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: each pointer is to a live buffer of the size given, and `pw_name` is read only when `getpwuid_r` succeeds.
    let name = unsafe {
        let status = libc::getpwuid_r(
            libc::geteuid(),
            entry.as_mut_ptr(),
            text.as_mut_ptr(),
            text.len(),
            &mut found,
        );
        if status != 0 || found.is_null() || (*found).pw_name.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr((*found).pw_name).to_str().ok()?.trim().to_owned()
    };
    (!name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
    .then_some(name)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeError {
    Spawn,
    Wait,
    TimedOut,
    UnsuccessfulExit,
    /// The daemon's socket could not be reached, or was closed without an answer.
    Unreachable,
    /// The daemon answered with an HTTP error.
    Refused,
    MalformedOutput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DockerProbeError {
    Context(ProbeError),
    Info(ProbeError),
    UnsupportedSelection,
    ChangedSelection,
}

impl DockerProbeError {
    fn message(self) -> String {
        let (operation, error, guidance) = match self {
            Self::UnsupportedSelection => return "The Docker selection cannot be bound safely. Choose a local Unix socket without TLS or use a local Docker context without TLS.".into(),
            Self::ChangedSelection => return "The saved Docker context endpoint has changed. Restore the original context to use existing profiles. Cleanup still uses the saved socket.".into(),
            Self::Context(error) => (
                "Docker context inspection",
                error,
                "Check the selected Docker context and environment overrides, then try again.",
            ),
            Self::Info(error) => (
                "Docker daemon info probe",
                error,
                "Check that Docker is running and that the selected context's daemon socket is accessible.",
            ),
        };
        let reason = match error {
            ProbeError::Spawn => {
                return format!("{operation} could not start. Check that the Docker CLI is executable.");
            }
            ProbeError::Wait => {
                return format!("{operation} could not collect the command result. Check the Docker CLI installation.");
            }
            ProbeError::TimedOut => "timed out",
            ProbeError::UnsuccessfulExit => "exited unsuccessfully",
            ProbeError::Unreachable => "could not reach the daemon's socket",
            ProbeError::Refused => "got an error from the daemon",
            ProbeError::MalformedOutput => {
                return match self {
                    Self::Context(_) => format!("{operation} returned invalid context or endpoint data. {guidance}"),
                    Self::Info(_) => "Docker daemon info probe returned invalid daemon identity or security options. Check that the Docker CLI and daemon report both fields.".into(),
                    Self::UnsupportedSelection | Self::ChangedSelection => unreachable!(),
                };
            }
        };
        format!("{operation} {reason}. {guidance}")
    }
}

/// How long a probe or command took, how late this process's own timers were meanwhile, and its steps.
struct Wait {
    took: Duration,
    late: Duration,
    steps: String,
}

impl Wait {
    /// Whether this process itself did not run for a good part of the time.
    fn held_up(&self) -> bool {
        self.late >= LATE_TIMER || self.late * 2 >= self.took
    }

    fn line(&self, what: &str, outcome: &str) -> String {
        format!(
            "{what} {outcome} after {} ms ({}; timers up to {} ms late). Likely {}.",
            self.took.as_millis(),
            self.steps,
            self.late.as_millis(),
            if self.held_up() { HOST_STALL } else { "runtime stall: this process ran on time and waited for the container runtime" },
        )
    }
}

const HOST_STALL: &str = "host stall: this process was held up too, as under swap paging or CPU starvation";

/// Runs `work` with a timer beside it. Also gives how late that timer fired at worst: a runtime that stands still
/// leaves it on time, a host that does not let this process run does not.
async fn with_lateness<T>(work: impl Future<Output = T>) -> (T, Duration) {
    let mut work = std::pin::pin!(work);
    let mut worst = Duration::ZERO;
    loop {
        let due = Instant::now() + TICK;
        tokio::select! {
            biased;
            out = &mut work => return (out, worst.max(due.elapsed())),
            () = tokio::time::sleep(TICK) => worst = worst.max(due.elapsed()),
        }
    }
}

/// Runs a short read-only query and logs a slow one. The child is killed when the timeout drops it.
async fn output_of(
    program: &Path,
    args: &[&str],
    target: Option<&DockerTarget>,
    config: Option<&Path>,
) -> Result<Vec<u8>, (ProbeError, String)> {
    let mut steps = Steps::default();
    let started = Instant::now();
    let (out, late) = with_lateness(output_within(program, args, target, config, PROBE_LIMITS.info, &mut steps)).await;
    let wait = Wait { took: started.elapsed(), late, steps: steps.text() };
    let timed_out = matches!(out, Err((ProbeError::TimedOut, _)));
    if timed_out || wait.took >= SLOW_PROBE {
        let what = format!("Container runtime `{}` query", args.first().unwrap_or(&""));
        eprintln!("{}", wait.line(&what, if timed_out { "timed out" } else { "ended" }));
    }
    out
}

async fn output_within(
    program: &Path,
    args: &[&str],
    target: Option<&DockerTarget>,
    config: Option<&Path>,
    limit: Duration,
    steps: &mut Steps,
) -> Result<Vec<u8>, (ProbeError, String)> {
    let mut command = tokio::process::Command::new(program);
    command.env_remove(crate::TOKEN_ENV);
    if let Some(config) = config {
        docker_config(&mut command, config);
    }
    if let Some(target) = target {
        target.select(&mut command);
    }
    let command = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    steps.begin("spawn");
    let child = spawn_retrying(command)
        .await
        .map_err(|_| (ProbeError::Spawn, String::new()))?;
    steps.begin("command");
    let out = tokio::time::timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| (ProbeError::TimedOut, String::new()))?
        .map_err(|_| (ProbeError::Wait, String::new()))?;
    steps.end();
    if !out.status.success() {
        return Err((
            ProbeError::UnsuccessfulExit,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    Ok(out.stdout)
}

pub(crate) fn classify_docker_error(host: &str, stderr: &str, user: Option<String>) -> ProbeIssue {
    let lower = stderr.to_ascii_lowercase();
    let local_socket = host.strip_prefix("unix://");
    let socket_permission_denied = local_socket.is_some_and(|sock| {
        let sock_lower = sock.to_ascii_lowercase();
        stderr.lines().any(|line| {
            let l = line.to_ascii_lowercase();
            let mentions_socket = l.contains(&sock_lower)
                || l.contains("docker.sock")
                || l.contains("docker daemon socket")
                || l.contains("connect to the docker daemon");
            mentions_socket && (l.contains("permission denied") || l.contains("eacces"))
        })
    });
    if socket_permission_denied {
        ProbeIssue::PermissionDenied {
            host: host.to_owned(),
            user,
        }
    } else if local_socket.is_some()
        && (lower.contains("cannot connect to the docker daemon")
            || lower.contains("is the docker daemon running")
            || lower.contains("daemon is not running")
            || lower.contains("no such file or directory")
            || lower.contains("connection refused")
            || lower.contains("error during connect"))
    {
        ProbeIssue::DaemonNotRunning {
            host: host.to_owned(),
        }
    } else {
        ProbeIssue::Unavailable
    }
}

/// Resolve the context once and probe only its bound local socket.
async fn docker_probe(
    program: &Path,
    requested: Option<&DockerTarget>,
    config: &Path,
    saved: Option<&DockerSelection>,
    pinned: bool,
) -> Result<(DockerSelection, bool, String, Option<u32>), (DockerProbeError, ProbeIssue)> {
    let bad_context = (DockerProbeError::Context(ProbeError::MalformedOutput), ProbeIssue::Unavailable);
    let unsupported = (DockerProbeError::UnsupportedSelection, ProbeIssue::Unavailable);
    if !config.is_absolute() || !program.is_absolute() {
        return Err(unsupported);
    }
    let saved_context = saved.map(|selection| DockerTarget::Context(selection.context.clone()));
    let requested = saved_context.as_ref().or(requested);
    let (context, host) = match (saved, requested) {
        // An explicitly selected socket and a saved default socket are independent of
        // the CLI's current context and environment.
        (Some(selection), _) if pinned || selection.context == "default" => {
            (selection.context.clone(), selection.host.clone())
        }
        (_, Some(DockerTarget::Host(host))) => ("default".to_string(), host.clone()),
        _ => {
            // The context format includes binding metadata for named contexts. Inspect
            // the endpoint and TLS fields in one read so they refer to the same entry.
            let output = output_of(
                program,
                &[
                    "context", "inspect", "--format",
                    "{{.Name}}{{println}}{{.Endpoints.docker.Host}}{{if ne .Name \"default\"}}{{println}}{{json .Endpoints.docker.SkipTLSVerify}}{{println}}{{json .TLSMaterial}}{{end}}",
                ],
                requested,
                Some(config),
            )
            .await
            .map_err(|(err, _)| (DockerProbeError::Context(err), ProbeIssue::Unavailable))?;
            let output = std::str::from_utf8(&output).map_err(|_| bad_context.clone())?;
            let mut lines = output.trim_end_matches('\n').split('\n');
            let context = lines.next().filter(|name| !name.is_empty()).ok_or_else(|| bad_context.clone())?;
            let host = lines.next().ok_or_else(|| bad_context.clone())?;
            if let Some(DockerTarget::Context(expected)) = requested
                && context != expected
            {
                return Err(bad_context.clone());
            }
            if context != "default" {
                let verify = lines.next().ok_or_else(|| unsupported.clone())?;
                let material: serde_json::Value =
                    serde_json::from_str(lines.next().ok_or_else(|| unsupported.clone())?)
                        .map_err(|_| unsupported.clone())?;
                if verify != "false"
                    || !material.as_object().is_some_and(|m| m.is_empty()) && !material.is_null()
                {
                    return Err(unsupported.clone());
                }
            }
            if lines.next().is_some() {
                return Err(bad_context.clone());
            }
            (context.into(), host.into())
        }
    };
    if saved.is_some_and(|selection| selection.host != host) {
        return Err((DockerProbeError::ChangedSelection, ProbeIssue::Unavailable));
    }
    if !unix_socket(&host) {
        return Err(unsupported);
    }
    let selection = DockerSelection { program: program.into(), config: config.into(), context, host };
    let (rootless, fingerprint, ncpu) = docker_identity(&selection).await?;
    Ok((selection, rootless, fingerprint, ncpu))
}

type Identity = Result<(bool, String, Option<u32>), (DockerProbeError, ProbeIssue)>;

/// Asks the daemon who it is, once more if the answer times out. Every timeout is logged with its length and what
/// the daemon's socket said right after it.
async fn docker_identity(selection: &DockerSelection) -> Identity {
    docker_identity_within(selection, PROBE_LIMITS).await
}

async fn docker_identity_within(selection: &DockerSelection, limits: ProbeLimits) -> Identity {
    let mut attempt = 1;
    loop {
        let started = Instant::now();
        let mut steps = Steps::default();
        let (answer, late) = with_lateness(docker_identity_once(selection, limits.info, &mut steps)).await;
        let wait = Wait { took: started.elapsed(), late, steps: steps.text() };
        if !matches!(answer, Err((DockerProbeError::Info(ProbeError::TimedOut), _))) {
            let outcome = if answer.is_ok() { "answered" } else { "failed" };
            if wait.took >= SLOW_PROBE {
                let what = format!("Docker daemon info probe (attempt {attempt}/{PROBE_ATTEMPTS})");
                eprintln!("{}", wait.line(&what, outcome));
            } else if attempt > 1 {
                eprintln!(
                    "Docker daemon info probe {outcome} after {} ms (attempt {attempt}/{PROBE_ATTEMPTS}).",
                    wait.took.as_millis(),
                );
            }
            return answer;
        }
        let asked = Instant::now();
        let pinged = match selection.socket() {
            Some(socket) => Some(ping(socket, limits.ping).await),
            None => None,
        };
        // Without a local socket file there is no local daemon to wait for.
        let again = attempt < PROBE_ATTEMPTS && pinged != Some(Ping::Unreachable(std::io::ErrorKind::NotFound));
        eprintln!("{}", timeout_line(attempt, &wait, limits, pinged, asked.elapsed(), again));
        if !again {
            return answer;
        }
        attempt += 1;
    }
}

/// The log line for a timed-out info probe: how long it took, and which part stood still.
fn timeout_line(
    attempt: u32,
    wait: &Wait,
    limits: ProbeLimits,
    pinged: Option<Ping>,
    ping_took: Duration,
    again: bool,
) -> String {
    let ping_ms = ping_took.as_millis();
    let socket = match pinged {
        Some(Ping::Answered) => format!("/_ping on its socket answered in {ping_ms} ms"),
        Some(Ping::Silent) => format!("/_ping on its socket had no healthy answer after {ping_ms} ms"),
        Some(Ping::Unreachable(why)) => format!("its socket could not be reached ({why}, {ping_ms} ms)"),
        None => "no local Unix socket probe available (remote/non-socket Docker host)".to_string(),
    };
    let stalled = if wait.took >= limits.info + LATE_TIMER
        || wait.held_up()
        || (pinged.is_some() && ping_took >= limits.ping + LATE_TIMER)
    {
        HOST_STALL
    } else {
        match pinged {
            Some(Ping::Answered) => "runtime stall: the daemon is up, but its info call stood still",
            Some(Ping::Silent) => "daemon stall: dockerd or its VM does not answer",
            Some(Ping::Unreachable(_)) => "daemon down: nothing accepts connections on the socket",
            None => "remote or runtime stall: Docker CLI timed out against a non-socket host",
        }
    };
    format!(
        "Docker daemon info probe timed out after {} ms (attempt {attempt}/{PROBE_ATTEMPTS}, limit {} ms; {}; timers up to {} ms late); {socket}. Likely {stalled}. {}",
        wait.took.as_millis(),
        limits.info.as_millis(),
        wait.steps,
        wait.late.as_millis(),
        if again { "Trying once more." } else { "Giving up." },
    )
}

/// Asks the daemon's own socket. The Docker CLI takes a process and several connections for the same answer, and
/// stood still on hosts where the daemon did not.
async fn docker_identity_once(selection: &DockerSelection, limit: Duration, steps: &mut Steps) -> Identity {
    let (id, options, ncpu) = match selection.probe_socket() {
        Some(socket) => {
            let (info, _) = tokio::time::timeout(limit, daemon_info(socket, steps))
                .await
                .map_err(|_| (DockerProbeError::Info(ProbeError::TimedOut), ProbeIssue::Unavailable))?
                .map_err(|why| info_error(&selection.host, why.kind()))?;
            let ncpu = info.ncpu();
            (info.id, info.security_options, ncpu)
        }
        None => cli_info(selection, limit, steps).await?,
    };
    if !valid_id(&id) {
        return Err((DockerProbeError::Info(ProbeError::MalformedOutput), ProbeIssue::Unavailable));
    }
    let (rootless, fingerprint) = identity(selection, &id, &options);
    Ok((rootless, fingerprint, ncpu))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// What a failed `daemon_info` means for the person.
fn info_error(host: &str, why: std::io::ErrorKind) -> (DockerProbeError, ProbeIssue) {
    use std::io::ErrorKind;
    let host = host.to_owned();
    let (error, issue) = match why {
        ErrorKind::InvalidData => (ProbeError::MalformedOutput, ProbeIssue::Unavailable),
        ErrorKind::Other => (ProbeError::Refused, ProbeIssue::Unavailable),
        ErrorKind::PermissionDenied => {
            (ProbeError::Unreachable, ProbeIssue::PermissionDenied { host, user: current_user() })
        }
        _ => (ProbeError::Unreachable, ProbeIssue::DaemonNotRunning { host }),
    };
    (DockerProbeError::Info(error), issue)
}

/// `docker info` through the CLI, for a host that is not a Unix socket.
async fn cli_info(
    selection: &DockerSelection,
    limit: Duration,
    steps: &mut Steps,
) -> Result<(String, Vec<String>, Option<u32>), (DockerProbeError, ProbeIssue)> {
    let info = output_within(
        &selection.program,
        &["info", "--format", "{{.ID}}{{println}}{{json .SecurityOptions}}{{println}}{{.NCPU}}"],
        Some(&DockerTarget::Host(selection.host.clone())),
        Some(&selection.config),
        limit,
        steps,
    )
    .await
    .map_err(|(err, stderr)| {
        let issue = match err {
            ProbeError::UnsuccessfulExit => classify_docker_error(&selection.host, &stderr, current_user()),
            _ => ProbeIssue::Unavailable,
        };
        (DockerProbeError::Info(err), issue)
    })?;
    let bad_info = || (DockerProbeError::Info(ProbeError::MalformedOutput), ProbeIssue::Unavailable);
    let info = std::str::from_utf8(&info).map_err(|_| bad_info())?;
    let (id, details) = info.trim().split_once('\n').ok_or_else(bad_info)?;
    let (options, ncpu) = details.split_once('\n').unwrap_or((details, ""));
    let options = serde_json::from_str(options).map_err(|_| bad_info())?;
    Ok((id.into(), options, ncpu.trim().parse().ok()))
}

fn identity(selection: &DockerSelection, id: &str, options: &[String]) -> (bool, String) {
    let rootless = options
        .iter()
        .any(|option| option.split(',').any(|entry| entry == "name=rootless"));
    (rootless, daemon_fingerprint(&selection.context, &selection.host, id, rootless))
}

fn daemon_fingerprint(context: &str, host: &str, id: &str, rootless: bool) -> String {
    let material = format!("{context}\0{host}\0{id}\0{rootless}");
    ring::digest::digest(&ring::digest::SHA256, material.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
pub(super) fn fixture_daemon() -> Option<String> {
    Some(daemon_fingerprint("default", "unix:///fixture.sock", "fixture", false))
}

/// The first runtime found in `folders`: docker (OrbStack, Colima and Docker Desktop all
/// provide it), then podman, then Apple's container.
#[cfg(test)]
pub(crate) async fn find(folders: &[PathBuf]) -> Option<Runtime> {
    find_kind(folders, None, None, None).await
}

/// Like `find`, but only the runtime of this kind when given.
pub(crate) async fn find_kind(
    folders: &[PathBuf],
    only: Option<Kind>,
    saved: Option<&DockerSelection>,
    requested: Option<&DockerTarget>,
) -> Option<Runtime> {
    find_bound(folders, only, saved, requested, false).await
}

/// Cleanup can still reach the original socket after a named context is edited or deleted.
pub(super) async fn find_bound(
    folders: &[PathBuf],
    only: Option<Kind>,
    saved: Option<&DockerSelection>,
    requested: Option<&DockerTarget>,
    pinned: bool,
) -> Option<Runtime> {
    for (name, kind) in [
        ("docker", Kind::Docker),
        ("podman", Kind::Podman),
        ("container", Kind::AppleContainer),
    ] {
        if only.is_some_and(|only| only != kind) || ((saved.is_some() || requested.is_some()) && kind != Kind::Docker) {
            continue;
        }
        let program = match saved {
            Some(selection) => executable(&selection.program).then(|| selection.program.clone()),
            None => folders.iter().map(|f| f.join(name)).find(|p| executable(p)),
        };
        let Some(program) = program else {
            continue;
        };
        let mut runtime = Runtime {
            kind,
            program,
            known: false,
            rootless: false,
            docker_ncpu: None,
            box_cpus_override: std::env::var(BOX_CPUS_ENV).ok(),
            probe_issue: None,
            daemon: None,
            selection: None,
            docker_probe_error: None,
        };
        match kind {
            Kind::Docker => {
                let config = saved.map(|selection| selection.config.clone()).or_else(|| {
                    std::env::var_os("DOCKER_CONFIG").filter(|p| !p.is_empty()).map(PathBuf::from)
                        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".docker")))
                });
                let implicit_context = std::env::var_os("DOCKER_CONTEXT").filter(|value| !value.is_empty());
                let probe = match (config, implicit_context.as_deref()) {
                    (Some(config), _) if saved.is_some() || requested.is_some() => {
                        docker_probe(&runtime.program, requested, &config, saved, pinned).await
                    }
                    (Some(config), context) => {
                        if context.is_some_and(|name| name.to_str().is_none())
                            || ["DOCKER_TLS", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH"]
                                .iter().any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
                        {
                            Err((DockerProbeError::UnsupportedSelection, ProbeIssue::Unavailable))
                        } else {
                            let context = context.and_then(OsStr::to_str)
                                .map(|name| DockerTarget::Context(name.into()));
                            docker_probe(&runtime.program, context.as_ref(), &config, None, false).await
                        }
                    }
                    _ => Err((DockerProbeError::UnsupportedSelection, ProbeIssue::Unavailable)),
                };
                match probe {
                    Ok((selection, rootless, daemon, ncpu)) => {
                        runtime.docker_ncpu = ncpu;
                        runtime.known = true;
                        runtime.rootless = rootless;
                        runtime.daemon = Some(daemon);
                        runtime.selection = Some(selection);
                    }
                    Err((error, issue)) => {
                        runtime.docker_probe_error = Some(error);
                        runtime.probe_issue = Some(issue);
                    }
                }
            }
            Kind::Podman => {
                if let Ok(rootless) = output_of(
                    &runtime.program,
                    &["info", "--format", "{{.Host.Security.Rootless}}"],
                    None,
                    None,
                )
                .await
                {
                    runtime.known = true;
                    runtime.rootless = String::from_utf8_lossy(&rootless).trim() == "true";
                }
            }
            Kind::AppleContainer => {
                runtime.known = true;
                runtime.rootless = true;
            }
        }
        return Some(runtime);
    }
    None
}

impl Runtime {
    /// Whether a box can be kept off the local network. Refuses when unsure.
    pub(crate) async fn can_isolate(&self) -> Result<(), String> {
        match self.kind {
            Kind::Docker if !self.known => Err(match &self.probe_issue {
                Some(ProbeIssue::PermissionDenied { host, user }) => {
                    let who = user
                        .as_deref()
                        .map(|u| format!("the workspace user ({u})"))
                        .unwrap_or_else(|| "the workspace user".into());
                    let grant = user
                        .as_deref()
                        .map(|u| format!("sudo usermod -aG docker {u}"))
                        .unwrap_or_else(|| "sudo usermod -aG docker <user>".into());
                    format!(
                        "Docker is installed, but {who} does not have permission to access the Docker socket ({host}). Grant Docker access (for example: `{grant}` and restart the workspace service), then run this again."
                    )
                }
                Some(ProbeIssue::DaemonNotRunning { host }) => {
                    if cfg!(target_os = "macos") {
                        format!(
                            "Docker is installed, but its daemon is not running at {host}. Turning on Browser Box opens OrbStack or Docker Desktop; start any other Docker yourself, then try again."
                        )
                    } else {
                        format!(
                            "Docker is installed, but the Docker daemon is not running or unreachable at {host}. Start Docker (for example: `sudo systemctl enable --now docker`), then run this again."
                        )
                    }
                }
                Some(ProbeIssue::Unavailable) | None => self
                    .docker_probe_error
                    .map_or_else(|| DAEMON_HINT.into(), DockerProbeError::message),
            }),
            Kind::Docker => Ok(()),
            // Ruling R16: under netavark the host keeps an address on the internal network, which the
            // box could likely reach; refused until that is checked like Docker's was.
            Kind::Podman => Err(PODMAN_UNVERIFIED.into()),
            // `network connect` and `-p 127.0.0.1::PORT` are not available, so the door cannot work.
            Kind::AppleContainer => Err(NO_ISOLATION.into()),
        }
    }

    /// What Podman needs once its isolation is verified: CNI turns DNS off on internal networks,
    /// so the box and door aliases would not resolve without netavark.
    #[allow(dead_code)]
    pub(crate) async fn podman_network_ready(&self) -> Result<(), String> {
        let backend = output_of(&self.program, &["info", "--format", "{{.Host.NetworkBackend}}"], None, None).await;
        if backend.is_ok_and(|b| String::from_utf8_lossy(&b).trim() == "netavark") {
            Ok(())
        } else {
            Err("Podman needs its netavark network backend to keep a box off the local network. Update Podman or use Docker.".into())
        }
    }

    /// The runtime's own default network, where the door gets its way out.
    pub(crate) fn default_network(&self) -> &'static str {
        match self.kind {
            Kind::Docker => "bridge",
            Kind::Podman => "podman",
            Kind::AppleContainer => "default",
        }
    }

    pub(super) async fn pull(&self, image: &str, seen: Option<Seen>) -> Result<(), String> {
        self.exec_bytes_full(os(&["pull", image]), Vec::new(), None, seen).await.map(|_| ())
    }

    pub(super) fn network_create(&self, owner: &Owner) -> Vec<OsString> {
        let mut args = os(&[
            "network",
            "create",
            "--internal",
            "--driver",
            "bridge",
            "-o",
            "com.docker.network.bridge.inhibit_ipv4=true",
        ]);
        args.extend(owner.labels("net"));
        args.push(owner.network_name().into());
        args
    }

    pub(super) fn volume_create(&self, owner: &Owner) -> Vec<OsString> {
        let mut args = os(&["volume", "create", "--driver", "local"]);
        args.extend(owner.labels("profile"));
        args.push(owner.volume_name().into());
        args
    }

    pub(super) fn files_volume_create(&self, owner: &Owner) -> Vec<OsString> {
        let mut args = os(&["volume", "create", "--driver", "local"]);
        args.extend(owner.labels("files"));
        args.push(owner.files_volume_name().into());
        args
    }

    /// Step 1 of a start: the door on the default network, publishing only loopback.
    pub(crate) fn create_door(&self, owner: &Owner, image: &str, deny: &[String], lan: &str) -> Vec<OsString> {
        let mut args = os(&["create", "--name"]);
        args.push(owner.door_name().into());
        args.extend(owner.labels("door"));
        args.extend(os(&[
            "--network",
            self.default_network(),
            "--memory",
            DOOR_MEMORY,
            "--cpus",
            &cpus_within(self.docker_ncpu, DOOR_CPUS),
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--read-only",
            "--user",
            "10001:10001",
            "-p",
            "127.0.0.1::7000",
        ]));
        // Secret values travel in the child's environment (see `door_env`), never in argv.
        let mut env = vec![
            "SWARMHUB_SECRET_VIEW".to_string(),
            "SWARMHUB_SECRET_CONTROL".to_string(),
            "SWARMHUB_SECRET_TOOL".to_string(),
            "SWARMHUB_SECRET_VIEW_H264".to_string(),
            "SWARMHUB_SECRET_CONTROL_H264".to_string(),
            "SWARMHUB_BOX_HOST=box".to_string(),
        ];
        if !deny.is_empty() {
            env.push(format!("SWARMHUB_DENY_ADDRESSES={}", deny.join(",")));
        }
        if !lan.is_empty() {
            env.push(format!("SWARMHUB_ALLOW_LAN_ENDPOINTS={lan}"));
        }
        for item in env {
            args.push("-e".into());
            args.push(item.into());
        }
        args.extend(os(&["--rm", image, "node", "/opt/swarmhub/door.mjs"]));
        args
    }

    /// The environment `run_door` must be executed with (see `exec_with_env`).
    pub(crate) fn door_env(secrets: &Secrets) -> Vec<(OsString, OsString)> {
        let mut env = vec![
            ("SWARMHUB_SECRET_VIEW".into(), secrets.view.clone().into()),
            ("SWARMHUB_SECRET_CONTROL".into(), secrets.control.clone().into()),
            ("SWARMHUB_SECRET_TOOL".into(), secrets.tool.clone().into()),
        ];
        if let Some(view_h264) = &secrets.view_h264 {
            env.push(("SWARMHUB_SECRET_VIEW_H264".into(), view_h264.clone().into()));
        }
        if let Some(control_h264) = &secrets.control_h264 {
            env.push(("SWARMHUB_SECRET_CONTROL_H264".into(), control_h264.clone().into()));
        }
        env
    }

    /// Step 2: the running door joins the bot's internal network as `door`.
    pub(crate) fn connect_door(&self, owner: &Owner) -> Vec<OsString> {
        let mut args = os(&["network", "connect", "--alias", "door"]);
        args.push(owner.network_name().into());
        args.push(owner.door_name().into());
        args
    }

    /// Step 3: the box, on the internal network only.
    pub(crate) fn create_box(&self, owner: &Owner, image: &str, locale: &Locale) -> Vec<OsString> {
        let mut args = os(&["create", "--name"]);
        args.push(owner.box_name().into());
        args.extend(owner.labels("box"));
        args.push("--network".into());
        args.push(owner.network_name().into());
        let cpus = box_cpus(self.docker_ncpu, self.box_cpus_override.as_deref());
        args.extend(os(&[
            "--network-alias",
            "box",
            "--memory",
            "2g",
            "--cpus",
            &cpus,
            "--shm-size",
            "256m",
            "--read-only",
            "--tmpfs",
            "/tmp:size=256m",
            "--tmpfs",
            "/home/browser:uid=10001,gid=10001,mode=0700,size=64m",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--user",
            "10001:10001",
            "-v",
        ]));
        args.push(format!("{}:/profile", owner.volume_name()).into());
        args.push("-v".into());
        args.push(format!("{}:/files", owner.files_volume_name()).into());
        for item in locale.env() {
            args.push("-e".into());
            args.push(item.into());
        }
        args.extend(os(&["--shm-size", "512m", "--rm", image]));
        args
    }

    /// A one-off container from the box image that writes saved passwords into the bot's profile
    /// (`import_logins.js`): only the profile volume, no network, the box's user, nothing added.
    /// The logins go in on stdin, never in argv or the environment.
    pub(crate) fn import_logins(&self, owner: &Owner, image: &str) -> Vec<OsString> {
        let mut args = os(&[
            "run",
            "--rm",
            "-i",
            "--network",
            "none",
            "--read-only",
            "--tmpfs",
            "/tmp:size=16m",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--user",
            "10001:10001",
            "-v",
        ]);
        args.push(format!("{}:/profile", owner.volume_name()).into());
        args.extend(os(&["--entrypoint", "node", image, "--no-warnings", "-e", IMPORT_LOGINS]));
        args
    }

    /// A one-off container from the box image that manages files in the bot's `/files` volume
    /// (`files_op.js`): ONLY the files volume (never `/profile`), no network, the box's user.
    pub(crate) fn files_op(
        &self,
        owner: &Owner,
        image: &str,
        op: &str,
        name: Option<&str>,
    ) -> Vec<OsString> {
        let mut args = os(&[
            "run",
            "--rm",
            "-i",
            "--network",
            "none",
            "--read-only",
            "--tmpfs",
            "/tmp:size=16m",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--user",
            "10001:10001",
            "-v",
        ]);
        args.push(format!("{}:/files", owner.files_volume_name()).into());
        args.extend(os(&["--entrypoint", "node", image, "--no-warnings", "-e", FILES_OP, "--", op]));
        if let Some(name) = name {
            args.push(name.into());
        }
        args
    }

    /// Konrad's Chrome mode: one `run -i` container per tool session from the box image, with no network.
    /// Its Playwright MCP speaks stdio with the relay and reaches the bridge's `cdp.sock` in `socket_dir`
    /// (mounted read-only) through socat on 127.0.0.1:9222. The session's secret goes in on stdin, never here.
    pub(crate) fn run_chrome_tool(
        &self,
        owner: &Owner,
        image: &str,
        socket_dir: &Path,
    ) -> Vec<OsString> {
        let mut args = os(&["run", "-i", "--rm", "--name"]);
        args.push(owner.chrome_name().into());
        args.extend(owner.labels("chrome"));
        args.extend(os(&[
            "--network",
            "none",
            "--memory",
            "1g",
            "--cpus",
            "1",
            "--read-only",
            "--tmpfs",
            "/tmp:size=64m",
            "--tmpfs",
            "/home/browser:uid=10001,gid=10001,mode=0700,size=16m",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--user",
            "10001:10001",
            "-e",
            "SWARMHUB_MODE=remote-chrome",
            "-v",
        ]));
        let mut mount = socket_dir.as_os_str().to_owned();
        mount.push(":/run/swarmhub:ro");
        args.push(mount);
        args.push(image.into());
        args
    }

    pub(crate) fn port_of_door(&self, owner: &Owner) -> Vec<OsString> {
        vec!["port".into(), owner.door_name().into(), "7000/tcp".into()]
    }

    /// Runs one command; stdout on success, the first stderr line (else the status) on failure.
    pub(crate) async fn exec(&self, args: Vec<OsString>) -> Result<String, String> {
        self.exec_with_env(args, Vec::new()).await
    }

    /// Like `exec`, with extra environment variables for the CLI (used for secrets).
    pub(crate) async fn exec_with_env(
        &self,
        args: Vec<OsString>,
        env: Vec<(OsString, OsString)>,
    ) -> Result<String, String> {
        self.exec_full(args, env, None).await
    }

    /// Like `exec`, writing `input` to the command's stdin (used for the password import).
    pub(crate) async fn exec_with_input(&self, args: Vec<OsString>, input: Vec<u8>) -> Result<String, String> {
        self.exec_full(args, Vec::new(), Some(input)).await
    }

    /// Like `exec_with_input`, preserving raw binary stdout bytes (used for Browser Box file downloads).
    pub(crate) async fn exec_bytes(
        &self,
        args: Vec<OsString>,
        input: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, String> {
        self.exec_bytes_full(args, Vec::new(), input, None).await
    }

    /// Starts a long-running command (`run_chrome_tool`) with its stdin and stdout piped and stderr dropped,
    /// on the same Docker endpoint as `exec`. Dropping the child kills the CLI; a `run -i` container outlives
    /// that, so the caller removes it too.
    pub(crate) async fn spawn(&self, args: Vec<OsString>) -> std::io::Result<RuntimeChild> {
        self.verify_binding().await.map_err(std::io::Error::other)?;
        let (mut command, transport) = self.command(Vec::new(), None).map_err(std::io::Error::other)?;
        let child = command
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        Ok(RuntimeChild { child, _transport: transport })
    }

    /// Report binding changes before running the CLI or committing settings. Daemon
    /// commands also verify every connection through the transport before forwarding.
    pub(super) async fn verify_binding(&self) -> Result<(), String> {
        if let Some(selection) = &self.selection {
            let (_, observed, _) = docker_identity(selection).await.map_err(|(error, _)| error.message())?;
            if self.daemon.as_deref() != Some(observed.as_str()) {
                return Err("The Docker daemon or security mode has changed. Reconnect the original daemon before continuing.".into());
            }
        } else if self.kind == Kind::Docker && !cfg!(test) {
            return Err(DAEMON_HINT.into());
        }
        Ok(())
    }

    fn command(
        &self,
        env: Vec<(OsString, OsString)>,
        seen: Option<Seen>,
    ) -> Result<(tokio::process::Command, Option<Transport>), String> {
        if let Some(error) = self.docker_probe_error {
            return Err(error.message());
        }
        let mut command = tokio::process::Command::new(&self.program);
        command.envs(env).env_remove(crate::TOKEN_ENV);
        let transport = if let Some(selection) = &self.selection {
            let path = selection.host.strip_prefix("unix://").filter(|_| unix_socket(&selection.host))
                .ok_or(DAEMON_HINT)?;
            let expected = self.daemon.clone().ok_or(DAEMON_HINT)?;
            let binding = selection.clone();
            let rootless = self.rootless;
            let transport = Transport::start(path.into(), move |id, options| {
                if !valid_id(id) {
                    return false;
                }
                let (observed_mode, observed) = identity(&binding, id, options);
                observed_mode == rootless && observed == expected
            }, seen).map_err(|why| format!("Could not open the verified Docker transport: {why}"))?;
            docker_config(&mut command, &selection.config);
            DockerTarget::Host(transport.host()).select(&mut command);
            Some(transport)
        } else {
            if self.kind == Kind::Docker && !cfg!(test) {
                return Err(DAEMON_HINT.into());
            }
            None
        };
        Ok((command, transport))
    }

    async fn exec_full(
        &self,
        args: Vec<OsString>,
        env: Vec<(OsString, OsString)>,
        input: Option<Vec<u8>>,
    ) -> Result<String, String> {
        let bytes = self.exec_bytes_full(args, env, input, None).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn exec_bytes_full(
        &self,
        args: Vec<OsString>,
        env: Vec<(OsString, OsString)>,
        input: Option<Vec<u8>>,
        seen: Option<Seen>,
    ) -> Result<Vec<u8>, String> {
        let action = args.first().and_then(|a| a.to_str()).unwrap_or("");
        let limit = Duration::from_secs(match action {
            // Half a gigabyte, also over a slow connection.
            "pull" => 60 * 60,
            "create" | "start" => 300,
            "run" => 120,
            "stop" | "rm" => 180,
            "network" | "volume" if args.get(1).is_some_and(|a| a != "inspect") => 120,
            _ => QUICK_COMMAND.as_secs(),
        });
        self.verify_binding().await?;
        let (mut command, _transport) = self.command(env, seen)?;
        let command = command
            .args(&args)
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let started = Instant::now();
        let mut steps = Steps::default();
        steps.begin("spawn");
        let mut child = spawn_retrying(command).await.map_err(|e| e.to_string())?;
        steps.begin("command");
        let stdin = child.stdin.take();
        let (out, late) = with_lateness(tokio::time::timeout(limit, async {
            let write_fut = async {
                if let (Some(input), Some(mut stdin)) = (input, stdin) {
                    use tokio::io::AsyncWriteExt;
                    // Ignore BrokenPipe so an early-exiting helper's stderr error is still collected.
                    if let Err(e) = stdin.write_all(&input).await
                        && e.kind() != std::io::ErrorKind::BrokenPipe
                    {
                        return Err(e);
                    }
                    let _ = stdin.shutdown().await;
                }
                Ok::<(), std::io::Error>(())
            };
            let (write_res, out_res) = tokio::join!(write_fut, child.wait_with_output());
            let out = out_res?;
            if out.status.success() {
                write_res?;
            }
            Ok::<_, std::io::Error>(out)
        }))
        .await;
        if out.is_ok() {
            steps.end();
        }
        let wait = Wait { took: started.elapsed(), late, steps: steps.text() };
        // Only the quick queries are expected to end within `SLOW_PROBE`.
        if out.is_err() || limit <= QUICK_COMMAND && wait.took >= SLOW_PROBE {
            let what = format!("Container runtime `{action}` command");
            eprintln!("{}", wait.line(&what, if out.is_err() { "timed out" } else { "ended" }));
        }
        let out = out
            .map_err(|_| format!("Docker command timed out after {} seconds.", limit.as_secs()))?
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(match stderr.lines().map(str::trim).find(|l| !l.is_empty()) {
            Some(line) => line.to_string(),
            None => format!("The container command failed ({}).", out.status),
        })
    }
}

pub(crate) struct RuntimeChild {
    pub(super) child: tokio::process::Child,
    _transport: Option<Transport>,
}

impl From<tokio::process::Child> for RuntimeChild {
    fn from(child: tokio::process::Child) -> Self {
        Self { child, _transport: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const IMG: &str = "local/swarmhub-browser:dev";

    fn rt(kind: Kind) -> Runtime {
        Runtime {
            kind,
            program: "/nonexistent/docker".into(),
            rootless: false,
            known: true,
            docker_ncpu: None,
            box_cpus_override: None,
            probe_issue: None,
            daemon: None,
            selection: None,
            docker_probe_error: None,
        }
    }

    fn secrets() -> Secrets {
        Secrets {
            view: "a".repeat(64),
            control: "b".repeat(64),
            tool: "c".repeat(64),
            view_h264: Some("d".repeat(64)),
            control_h264: Some("e".repeat(64)),
        }
    }

    fn strs(args: &[OsString]) -> Vec<String> {
        args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    fn has_pair(args: &[String], a: &str, b: &str) -> bool {
        args.windows(2).any(|w| w[0] == a && w[1] == b)
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn owner() -> Owner {
        Owner::new(tempfile::tempdir().unwrap().path(), "ana").unwrap()
    }

    #[test]
    fn the_box_gets_the_servers_zone_and_matching_languages() {
        let owner = owner();
        let a = strs(&rt(Kind::Docker).create_box(&owner, IMG, &Locale::for_zone("Europe/Warsaw")));
        assert!(has_pair(&a, "-e", "TZ=Europe/Warsaw"));
        assert!(has_pair(&a, "-e", "SWARMHUB_LANG=pl-PL"));
        assert!(has_pair(&a, "-e", "SWARMHUB_ACCEPT_LANGUAGES=pl-PL,pl,en-US,en"));
        assert_eq!(a.last().unwrap(), IMG, "the image stays last");
        let b = strs(&rt(Kind::Docker).create_box(&owner, IMG, &Locale::for_zone("America/New_York")));
        assert!(has_pair(&b, "-e", "TZ=America/New_York"));
        assert!(has_pair(&b, "-e", "SWARMHUB_LANG=en-US"));
        assert!(has_pair(&b, "-e", "SWARMHUB_ACCEPT_LANGUAGES=en-US,en"));
        // A zone that is not a real one never reaches the box's environment.
        let c = strs(&rt(Kind::Docker).create_box(&owner, IMG, &Locale::for_zone("x;rm -rf /")));
        assert!(has_pair(&c, "-e", "TZ=UTC"));
    }

    #[test]
    fn box_cpu_limit_leaves_the_docker_daemon_headroom() {
        let owner = owner();
        for (ncpu, cpus) in [
            (None, "1.5"), (Some(0), "1.5"), (Some(1), "1"), (Some(2), "1.5"),
            (Some(3), "2.5"), (Some(4), "3.5"), (Some(16), "4"),
        ] {
            let runtime = Runtime { docker_ncpu: ncpu, ..rt(Kind::Docker) };
            let args = strs(&runtime.create_box(&owner, IMG, &Locale::default()));
            assert!(has_pair(&args, "--cpus", cpus), "{ncpu:?}: {args:?}");
            assert!(has_pair(&args, "--shm-size", "256m"));
        }
    }

    #[test]
    fn box_cpu_limit_can_be_set_within_bounds() {
        for (ncpu, asked, cpus) in [
            (Some(8), "3", "3"), (Some(8), " 2.5 ", "2.5"), (Some(2), "3", "2"), (Some(8), "4", "4"),
            (Some(8), "0.123456789012", "4"), (Some(8), "1.23456789012", "1.23"),
            // Out of bounds or not a number: falls back to host-scaled default (1.5 on 2-CPU, 4 on 8-CPU).
            (Some(2), "64", "1.5"), (Some(2), "0", "1.5"), (Some(2), "-1", "1.5"),
            (Some(2), "NaN", "1.5"), (Some(2), "inf", "1.5"), (Some(2), "", "1.5"), (Some(2), "all", "1.5"),
            (Some(8), "all", "4"),
        ] {
            assert_eq!(box_cpus(ncpu, Some(asked)), cpus, "{ncpu:?} {asked:?}");
        }
    }

    #[test]
    fn box_runs_sealed() {
        let owner = owner();
        let a = strs(&rt(Kind::Docker).create_box(&owner, IMG, &Locale::default()));
        for flag in [
            "--read-only",
            "--cap-drop",
            "ALL",
            "--memory",
            "2g",
            "--cpus",
            "1.5",
            "--network",
            &owner.network_name(),
        ] {
            assert!(a.iter().any(|x| x == flag), "missing {flag}");
        }
        assert!(has_pair(&a, "--network-alias", "box"));
        assert!(has_pair(
            &a,
            "--tmpfs",
            "/home/browser:uid=10001,gid=10001,mode=0700,size=64m"
        ));
        assert!(has_pair(&a, "-v", &format!("{}:/profile", owner.volume_name())));
        assert!(has_pair(&a, "-v", &format!("{}:/files", owner.files_volume_name())));
        assert!(!a.iter().any(|x| x == "-p" || x == "--publish" || x == "--privileged"));
        assert!(!a.iter().any(|x| x.contains("/var/run")));
        assert_eq!(a.last().unwrap(), IMG);
        assert_eq!(a.iter().filter(|x| *x == "--network").count(), 1);
    }

    #[test]
    fn files_op_mounts_only_files_volume_and_never_profile() {
        let owner = owner();
        let a = strs(&rt(Kind::Docker).files_op(&owner, IMG, "put", Some("-report.pdf")));
        assert!(has_pair(&a, "--network", "none"));
        assert!(has_pair(&a, "--user", "10001:10001"));
        assert!(has_pair(&a, "-v", &format!("{}:/files", owner.files_volume_name())));
        assert!(!a.windows(2).any(|w| {
            (w[0] == "-v" || w[0] == "--volume" || w[0] == "--mount")
                && (w[1].contains("/profile") || w[1].contains(&owner.volume_name()))
        }));
        let tail: Vec<&str> = a[a.len() - 3..].iter().map(String::as_str).collect();
        assert_eq!(tail, ["--", "put", "-report.pdf"]);
    }

    #[test]
    fn chrome_tool_argv() {
        let owner = owner();
        let dir = Path::new("/srv/data/browser-chrome");
        let a = strs(&rt(Kind::Docker).run_chrome_tool(&owner, IMG, dir));
        let mut expected = vec!["run", "-i", "--rm", "--name"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        expected.push(owner.chrome_name());
        expected.extend(strs(&owner.labels("chrome")));
        expected.extend(
            [
                "--network",
                "none",
                "--memory",
                "1g",
                "--cpus",
                "1",
                "--read-only",
                "--tmpfs",
                "/tmp:size=64m",
                "--tmpfs",
                "/home/browser:uid=10001,gid=10001,mode=0700,size=16m",
                "--cap-drop",
                "ALL",
                "--security-opt",
                "no-new-privileges",
                "--user",
                "10001:10001",
                "-e",
                "SWARMHUB_MODE=remote-chrome",
                "-v",
                "/srv/data/browser-chrome:/run/swarmhub:ro",
                IMG,
            ]
            .map(str::to_string),
        );
        assert_eq!(a, expected);
        assert!(owner.chrome_name().contains("-chrome-"));
        assert!(has_pair(&a, "--label", "io.swarmhub.browser.role=chrome"));
        assert!(
            !a.iter()
                .any(|x| x == "-p" || x == "--publish" || x == "--privileged")
        );
        assert_eq!(a.iter().filter(|x| *x == "--network").count(), 1);
        // Nothing names a CDP endpoint or a secret: the secret reaches the container on stdin only.
        assert!(
            !a.iter()
                .any(|x| x.contains("cdp-endpoint") || x.contains("/s/"))
        );
    }

    #[tokio::test]
    async fn stop_all_removes_chrome_tools() {
        let dir = tempfile::tempdir().unwrap();
        let bin = crate::browser_box::lifecycle_tests::fake_cli(dir.path(), 1234, "");
        let data = dir.path().join("data");
        crate::browser_box::lifecycle_tests::fake_cleanup_db(&data);
        crate::browser_box::save(
            &data,
            &crate::browser_box::Settings {
                enabled: true,
                rootful_ok: true,
                daemon: fixture_daemon(),
                ..Default::default()
            },
        )
        .unwrap();
        let r = find(std::slice::from_ref(&bin)).await.unwrap();
        let owner = Owner::new(&data, "ana").unwrap();
        // The fixture records the container, then echoes stdin until it ends.
        r.exec(r.run_chrome_tool(&owner, IMG, &data.join("browser-chrome")))
            .await
            .unwrap();
        let record = dir
            .path()
            .join("fake-docker")
            .join(format!("container-{}.json", owner.chrome_name()));
        assert!(record.is_file());
        crate::browser_box::stop_all(&data, &[bin]).await.unwrap();
        assert!(!record.exists());
    }

    #[test]
    fn door_publishes_only_loopback() {
        let a = strs(&rt(Kind::Docker).create_door(&owner(), IMG, &[], ""));
        assert!(has_pair(&a, "-p", "127.0.0.1::7000"));
        assert_eq!(a.iter().filter(|x| *x == "-p").count(), 1);
        assert!(has_pair(&a, "--network", "bridge"));
        assert!(has_pair(&a, "--memory", "256m"));
        assert!(has_pair(&a, "-e", "SWARMHUB_BOX_HOST=box"));
        assert!(!a.iter().any(|x| x.starts_with("SWARMHUB_DENY_ADDRESSES")));
        assert!(!a.iter().any(|x| x.starts_with("SWARMHUB_ALLOW_LAN_ENDPOINTS")));
        assert_eq!(
            a[a.len() - 3..],
            [
                IMG.to_string(),
                "node".to_string(),
                "/opt/swarmhub/door.mjs".to_string()
            ]
        );
    }

    #[test]
    fn the_door_has_a_small_cpu_limit_on_every_daemon() {
        for ncpu in [None, Some(0), Some(1), Some(2), Some(16)] {
            // The override is for the box alone.
            let runtime = Runtime { docker_ncpu: ncpu, box_cpus_override: Some("4".into()), ..rt(Kind::Docker) };
            let args = strs(&runtime.create_door(&owner(), IMG, &[], ""));
            assert!(has_pair(&args, "--cpus", "0.5"), "{ncpu:?}: {args:?}");
            let image = args.iter().position(|arg| arg == IMG).unwrap();
            for flag in ["--cpus", "--memory"] {
                assert_eq!(args.iter().filter(|arg| *arg == flag).count(), 1, "{flag}");
                assert!(args.iter().position(|arg| arg == flag).unwrap() < image, "{flag}");
            }
        }
        assert_eq!(cpus_within(Some(1), 1.5), "1");
    }

    #[test]
    fn door_passes_deny_list_and_connects_with_alias() {
        let owner = owner();
        let deny = vec!["192.168.1.5".to_string(), "10.0.0.2".to_string()];
        let a = strs(&rt(Kind::Docker).create_door(&owner, IMG, &deny, "192.168.0.1:80,192.168.0.1:8443"));
        assert!(has_pair(&a, "-e", "SWARMHUB_ALLOW_LAN_ENDPOINTS=192.168.0.1:80,192.168.0.1:8443"));
        assert!(has_pair(&a, "-e", "SWARMHUB_DENY_ADDRESSES=192.168.1.5,10.0.0.2"));
        let c = strs(&rt(Kind::Docker).connect_door(&owner));
        assert_eq!(
            c,
            [
                "network",
                "connect",
                "--alias",
                "door",
                &owner.network_name(),
                &owner.door_name()
            ]
        );
    }

    #[test]
    fn secrets_are_not_in_argv_at_all() {
        let owner = owner();
        let s = secrets();
        let a = strs(&rt(Kind::Docker).create_door(&owner, IMG, &[], ""));
        for secret in [
            s.view.as_str(),
            s.control.as_str(),
            s.tool.as_str(),
            s.view_h264.as_deref().unwrap(),
            s.control_h264.as_deref().unwrap(),
        ] {
            assert!(!a.iter().any(|x| x.contains(secret)));
        }
        for name in [
            "SWARMHUB_SECRET_VIEW",
            "SWARMHUB_SECRET_CONTROL",
            "SWARMHUB_SECRET_TOOL",
            "SWARMHUB_SECRET_VIEW_H264",
            "SWARMHUB_SECRET_CONTROL_H264",
        ] {
            let at = a.iter().position(|x| x == name).expect(name);
            assert_eq!(a[at - 1], "-e");
        }
        let b = strs(&rt(Kind::Docker).create_box(&owner, IMG, &Locale::default()));
        assert!(!b.iter().any(|x| x.contains("SECRET")));
    }

    #[tokio::test]
    async fn secrets_reach_the_cli_through_its_environment() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(
            dir.path(),
            "docker",
            "echo \"$SWARMHUB_SECRET_VIEW $SWARMHUB_SECRET_CONTROL $SWARMHUB_SECRET_TOOL $SWARMHUB_SECRET_VIEW_H264 $SWARMHUB_SECRET_CONTROL_H264\"",
        );
        let r = Runtime {
            kind: Kind::Docker,
            program,
            rootless: false,
            known: true,
            docker_ncpu: None,
            box_cpus_override: None,
            probe_issue: None,
            daemon: None,
            selection: None,
            docker_probe_error: None,
        };
        let s = secrets();
        let out = r.exec_with_env(os(&["run"]), Runtime::door_env(&s)).await.unwrap();
        assert_eq!(
            out.trim(),
            format!(
                "{} {} {} {} {}",
                s.view,
                s.control,
                s.tool,
                s.view_h264.as_deref().unwrap(),
                s.control_h264.as_deref().unwrap()
            )
        );
    }

    #[test]
    fn docker_internal_network_has_no_host_gateway_address() {
        let d = strs(&rt(Kind::Docker).network_create(&owner()));
        assert!(has_pair(&d, "-o", "com.docker.network.bridge.inhibit_ipv4=true"));
        assert!(d.contains(&"--internal".to_string()));
    }

    #[test]
    fn podman_uses_its_default_network_name() {
        assert_eq!(rt(Kind::Podman).default_network(), "podman");
        assert_eq!(rt(Kind::Docker).default_network(), "bridge");
        let a = strs(&rt(Kind::Podman).create_door(&owner(), IMG, &[], ""));
        assert!(has_pair(&a, "--network", "podman"));
    }

    #[test]
    fn bot_ids_with_other_characters_are_refused() {
        let data = tempfile::tempdir().unwrap();
        for bad in ["../x", "a b", "", "a/b", "a_b"] {
            assert!(Owner::new(data.path(), bad).is_err());
        }
        assert!(Owner::new(data.path(), "3f2a-9c").is_ok());
    }

    #[tokio::test]
    async fn exec_reports_the_first_stderr_line() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(
            dir.path(),
            "docker",
            "echo 'Cannot connect to the Docker daemon' >&2\necho second >&2\nexit 1",
        );
        let r = Runtime {
            kind: Kind::Docker,
            program,
            rootless: false,
            known: true,
            docker_ncpu: None,
            box_cpus_override: None,
            probe_issue: None,
            daemon: None,
            selection: None,
            docker_probe_error: None,
        };
        assert_eq!(
            r.exec(os(&["ps"])).await.unwrap_err(),
            "Cannot connect to the Docker daemon"
        );
    }

    #[tokio::test]
    async fn exec_returns_stdout_and_falls_back_to_status() {
        let dir = tempfile::tempdir().unwrap();
        let ok = script(dir.path(), "ok", "echo hello");
        let r = Runtime {
            kind: Kind::Docker,
            program: ok,
            rootless: false,
            known: true,
            docker_ncpu: None,
            box_cpus_override: None,
            probe_issue: None,
            daemon: None,
            selection: None,
            docker_probe_error: None,
        };
        assert_eq!(r.exec(os(&["ps"])).await.unwrap().trim(), "hello");
        let bad = script(dir.path(), "bad", "exit 3");
        let r = Runtime {
            kind: Kind::Docker,
            program: bad,
            rootless: false,
            known: true,
            docker_ncpu: None,
            box_cpus_override: None,
            probe_issue: None,
            daemon: None,
            selection: None,
            docker_probe_error: None,
        };
        assert!(r.exec(os(&["ps"])).await.unwrap_err().contains("failed"));
    }

    #[tokio::test]
    async fn find_prefers_docker_then_podman() {
        let dir = tempfile::tempdir().unwrap();
        let folders = vec![dir.path().to_path_buf()];
        assert!(find(&folders).await.is_none());
        script(dir.path(), "container", "exit 0");
        assert_eq!(find(&folders).await.unwrap().kind, Kind::AppleContainer);
        script(dir.path(), "podman", "echo true");
        let found = find(&folders).await.unwrap();
        assert_eq!(found.kind, Kind::Podman);
        assert!(found.rootless);
        script(
            dir.path(),
            "docker",
            "if [ \"$1\" = context ]; then printf 'default\\nunix:///fixture.sock\\n'; else printf 'fixture\\n[\"name=rootless\"]\\n'; fi",
        );
        let found = find(&folders).await.unwrap();
        assert_eq!(found.kind, Kind::Docker);
        assert!(found.rootless);
    }

    #[tokio::test]
    async fn docker_probe_refusals_identify_the_stage_without_echoing_output() {
        let cases = [
            ("printf 'stdout-marker'; echo stderr-marker >&2; exit 1", "",
                DockerProbeError::Context(ProbeError::UnsuccessfulExit),
                "Docker context inspection exited unsuccessfully."),
            ("echo stdout-marker", "",
                DockerProbeError::Context(ProbeError::MalformedOutput),
                "Docker context inspection returned invalid context or endpoint data."),
            ("printf 'default\\nunix:///fixture.sock\\n'", "echo stderr-marker >&2; exit 1",
                DockerProbeError::Info(ProbeError::UnsuccessfulExit),
                "Docker daemon info probe exited unsuccessfully."),
            ("printf 'default\\nssh://user:credential-marker@fixture\\n'", "",
                DockerProbeError::UnsupportedSelection,
                "The Docker selection cannot be bound safely."),
            ("printf 'named\\nunix:///fixture.sock\\nfalse\\n{\"docker\":[\"credential-marker\"]}\\n'", "",
                DockerProbeError::UnsupportedSelection,
                "The Docker selection cannot be bound safely."),
            ("printf 'default\\nunix:///fixture.sock\\n'", "printf 'daemon-marker\\nnull\\n'",
                DockerProbeError::Info(ProbeError::MalformedOutput),
                "Docker daemon info probe returned invalid daemon identity or security options."),
        ];
        for (context, info, error, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let body = format!("case \"$1\" in context) {context} ;; info) {info} ;; *) exit 99 ;; esac");
            script(dir.path(), "docker", &body);
            let found = find(&[dir.path().to_path_buf()]).await.unwrap();
            assert_eq!(found.docker_probe_error, Some(error));
            assert!(!found.known && !found.rootless);
            assert!(found.daemon.is_none() && found.selection.is_none());
            let why = found.can_isolate().await.unwrap_err();
            assert!(why.starts_with(expected), "{why}");
            assert!(!why.contains("-marker"), "{why}");
        }
    }

    #[tokio::test]
    async fn docker_probe_distinguishes_cli_spawn_failure() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(dir.path(), "docker", "exit 0");
        std::fs::write(&program, "#!/nonexistent-interpreter-marker\n").unwrap();
        let found = find(&[dir.path().to_path_buf()]).await.unwrap();
        assert_eq!(found.docker_probe_error, Some(DockerProbeError::Context(ProbeError::Spawn)));
        let why = found.can_isolate().await.unwrap_err();
        assert!(why.starts_with("Docker context inspection could not start."));
        assert!(!why.contains("-marker"));
    }

    #[tokio::test]
    async fn explicit_context_is_used_for_inspection_and_bound_to_info() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(
            dir.path(),
            "docker",
            r#"case "$1" in
    context)
        test "$DOCKER_CONTEXT" = named && test -z "${DOCKER_HOST+x}" || exit 1
        printf 'named\nunix:///named.sock\nfalse\n{}\n'
        # Simulate a context retarget immediately after inspection and before info.
        touch "$(dirname "$0")/retargeted"
        ;;
    info)
        test -f "$(dirname "$0")/retargeted" || exit 2
        test "$DOCKER_HOST" = unix:///named.sock && test -z "${DOCKER_CONTEXT+x}" || exit 3
        test "$DOCKER_CONFIG" = "$(dirname "$0")/auth" || exit 4
        if [ "$1" = info ]; then printf 'fixture\n["name=rootless"]\n8\n'; fi
        ;;
    *) exit 99 ;;
esac"#,
        );
        let config = dir.path().join("auth");
        let requested = DockerTarget::Context("named".into());
        let (_, rootless, daemon, ncpu) = docker_probe(&program, Some(&requested), &config, None, false).await.unwrap();
        assert!(rootless);
        assert_eq!(ncpu, Some(8));
        assert_eq!(daemon, daemon_fingerprint("named", "unix:///named.sock", "fixture", true));
    }

    #[tokio::test]
    async fn docker_without_rootless_option_is_rootful() {
        let dir = tempfile::tempdir().unwrap();
        script(
            dir.path(),
            "docker",
            "if [ \"$1\" = context ]; then printf 'default\\nunix:///fixture.sock\\n'; else printf 'fixture\\n[\"name=seccomp,profile=builtin\"]\\n'; fi",
        );
        let found = find(&[dir.path().to_path_buf()]).await.unwrap();
        assert!(found.known && !found.rootless);
    }

    #[tokio::test]
    async fn apple_container_is_refused_with_a_plain_reason() {
        // Even a `container` that lists an internal-network option cannot join a running container
        // to a second network or publish a port on 127.0.0.1 only, so it is never ready.
        let dir = tempfile::tempdir().unwrap();
        for (name, help) in [
            ("container", "OPTIONS: --label --subnet"),
            ("container2", "OPTIONS: --internal"),
        ] {
            let program = script(dir.path(), name, &format!("echo '{help}'"));
            let r = Runtime {
                kind: Kind::AppleContainer,
                program,
                rootless: true,
                known: true,
                docker_ncpu: None,
                probe_issue: None,
                daemon: None,
                selection: None,
                docker_probe_error: None,
                box_cpus_override: None,
            };
            assert_eq!(r.can_isolate().await.unwrap_err(), NO_ISOLATION, "{help}");
        }
        assert!(NO_ISOLATION.contains("OrbStack"));
        assert!(rt(Kind::Docker).can_isolate().await.is_ok());
    }

    #[tokio::test]
    async fn podman_is_refused_until_its_isolation_is_verified() {
        let dir = tempfile::tempdir().unwrap();
        for backend in ["netavark", "cni"] {
            let program = script(dir.path(), "podman", &format!("echo {backend}"));
            let r = Runtime {
                kind: Kind::Podman,
                program,
                rootless: true,
                known: true,
                docker_ncpu: None,
                probe_issue: None,
                daemon: None,
                selection: None,
                docker_probe_error: None,
                box_cpus_override: None,
            };
            assert_eq!(
                r.can_isolate().await.unwrap_err(),
                "Podman's isolation is not verified yet; use Docker (rootless preferred).",
                "{backend}"
            );
        }
    }

    #[tokio::test]
    async fn the_kept_podman_check_still_needs_netavark() {
        let dir = tempfile::tempdir().unwrap();
        for (backend, ok) in [("netavark", true), ("cni", false)] {
            let program = script(dir.path(), "podman", &format!("echo {backend}"));
            let r = Runtime {
                kind: Kind::Podman,
                program,
                rootless: true,
                known: true,
                docker_ncpu: None,
                probe_issue: None,
                daemon: None,
                selection: None,
                docker_probe_error: None,
                box_cpus_override: None,
            };
            assert_eq!(r.podman_network_ready().await.is_ok(), ok, "{backend}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_hanging_info_does_not_hang_find() {
        let dir = tempfile::tempdir().unwrap();
        script(
            dir.path(),
            "docker",
            "if [ \"$1\" = context ]; then printf 'default\\nunix:///fixture.sock\\n'; exit 0; fi\necho $$ > \"$(dirname \"$0\")/pid\"\nexec sleep 600",
        );
        let found = find(&[dir.path().to_path_buf()]).await.unwrap();
        assert_eq!(found.kind, Kind::Docker);
        assert!(!found.known);
        assert_eq!(found.docker_probe_error, Some(DockerProbeError::Info(ProbeError::TimedOut)));
        assert!(found.can_isolate().await.unwrap_err().starts_with("Docker daemon info probe timed out."));
        let pid: libc::pid_t = std::fs::read_to_string(dir.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(pid > 0);
        // Tokio reaps a kill_on_drop child asynchronously. Signal zero is a read-only PID probe.
        tokio::time::timeout(Duration::from_secs(3), async {
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        })
        .await
        .expect("timed-out Docker probe child was still present");
    }

    const HEALTHY: &str = "HTTP/1.1 200 OK\r\n\r\nOK";

    fn info_answer(body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())
    }

    /// A daemon on `<dir>/d.sock`. `answer` gets the path that is asked for and how often it was asked for before;
    /// an empty answer never comes.
    struct Daemon {
        task: tokio::task::JoinHandle<()>,
        asked: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Daemon {
        fn start(dir: &Path, answer: impl Fn(&str, usize) -> String + Send + 'static) -> Daemon {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::UnixListener::bind(dir.join("d.sock")).unwrap();
            let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let log = asked.clone();
            let task = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut request = [0; 256];
                    let count = stream.read(&mut request).await.unwrap();
                    let request = String::from_utf8_lossy(&request[..count]).into_owned();
                    let path = request.strip_prefix("GET ").unwrap().split(' ').next().unwrap().to_string();
                    let before = {
                        let mut log = log.lock().unwrap();
                        let before = log.iter().filter(|asked| **asked == path).count();
                        log.push(path.clone());
                        before
                    };
                    let reply = answer(&path, before);
                    let _ = stream.write_all(reply.as_bytes()).await;
                    held.push(stream);
                }
            });
            Daemon { task, asked }
        }

        fn asked(&self, path: &str) -> usize {
            self.asked.lock().unwrap().iter().filter(|asked| *asked == path).count()
        }
    }

    impl Drop for Daemon {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// Its Docker CLI does not exist: a probe that needs one fails.
    fn socket_selection(dir: &Path) -> DockerSelection {
        DockerSelection::own("/nonexistent/docker".into(), dir.join("config"), &dir.join("d.sock"))
    }

    const SHORT: ProbeLimits = ProbeLimits { info: Duration::from_secs(1), ping: Duration::from_millis(300) };

    #[tokio::test]
    async fn the_identity_comes_from_the_daemons_socket_without_the_cli() {
        for (options, rootless) in [(r#"["name=seccomp","name=rootless"]"#, true), (r#"["name=seccomp"]"#, false)] {
            let dir = tempfile::tempdir().unwrap();
            let selection = socket_selection(dir.path());
            let body = format!(r#"{{"ID":"fixture","SecurityOptions":{options},"NCPU":8}}"#);
            let daemon = Daemon::start(dir.path(), move |_, _| info_answer(&body));
            let expected = daemon_fingerprint("default", &selection.host, "fixture", rootless);
            assert_eq!(docker_identity(&selection).await.unwrap(), (rootless, expected, Some(8)));
            assert_eq!((daemon.asked("/info"), daemon.asked("/_ping")), (1, 0));
        }
    }

    #[tokio::test]
    async fn an_unusable_info_answer_gives_no_identity_and_is_not_retried() {
        for (answer, error) in [
            (info_answer(r#"{"ID":"","SecurityOptions":[]}"#), ProbeError::MalformedOutput),
            (info_answer(r#"{"ID":"a b","SecurityOptions":[]}"#), ProbeError::MalformedOutput),
            (info_answer(r#"{"ID":"fixture","SecurityOptions":null}"#), ProbeError::MalformedOutput),
            ("HTTP/1.1 500 Internal Server Error\r\n\r\n".into(), ProbeError::Refused),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let daemon = Daemon::start(dir.path(), move |_, _| answer.clone());
            let why = docker_identity_within(&socket_selection(dir.path()), SHORT).await.unwrap_err();
            assert_eq!(why, (DockerProbeError::Info(error), ProbeIssue::Unavailable));
            assert_eq!(daemon.asked("/info"), 1);
        }
    }

    #[test]
    fn a_failed_socket_probe_says_what_the_person_can_do() {
        use std::io::ErrorKind;
        let host = "unix:///var/run/docker.sock";
        for kind in [ErrorKind::NotFound, ErrorKind::ConnectionRefused, ErrorKind::ConnectionReset, ErrorKind::UnexpectedEof] {
            let (error, issue) = info_error(host, kind);
            assert_eq!(error, DockerProbeError::Info(ProbeError::Unreachable));
            assert_eq!(issue, ProbeIssue::DaemonNotRunning { host: host.into() }, "{kind}");
            // `daemon_unavailable` recognises an outage by these words.
            assert!(error.message().starts_with("Docker daemon info probe could not reach the daemon's socket."));
        }
        assert!(matches!(info_error(host, ErrorKind::PermissionDenied).1, ProbeIssue::PermissionDenied { .. }));
    }

    #[tokio::test]
    async fn liveness_is_a_ping_on_the_socket() {
        for (answer, up) in [(HEALTHY, true), ("HTTP/1.1 500 Internal Server Error\r\n\r\n", false)] {
            let dir = tempfile::tempdir().unwrap();
            let daemon = Daemon::start(dir.path(), move |_, _| answer.into());
            assert_eq!(socket_selection(dir.path()).answers().await, up, "{answer:?}");
            assert_eq!((daemon.asked("/_ping"), daemon.asked("/info")), (1, 0));
        }
        let dir = tempfile::tempdir().unwrap();
        assert!(!socket_selection(dir.path()).answers().await);
    }

    #[tokio::test]
    async fn a_host_that_is_no_unix_socket_is_asked_through_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(
            dir.path(),
            "docker",
            "[ \"$1 $DOCKER_HOST\" = 'info tcp://fixture:2375' ] || exit 1\nprintf 'fixture\\n[\"name=rootless\"]\\n2\\n'",
        );
        let host = "tcp://fixture:2375".to_string();
        let selection = DockerSelection { program, config: dir.path().join("config"), context: "default".into(), host };
        let expected = daemon_fingerprint("default", &selection.host, "fixture", true);
        assert_eq!(docker_identity(&selection).await.unwrap(), (true, expected, Some(2)));
        assert!(selection.answers().await);
    }

    #[tokio::test]
    async fn a_timed_out_info_probe_is_tried_once_more() {
        for pinged in [HEALTHY, ""] {
            let dir = tempfile::tempdir().unwrap();
            let daemon = Daemon::start(dir.path(), move |path, before| match (path, before) {
                ("/_ping", _) => pinged.into(),
                (_, 0) => String::new(),
                _ => info_answer(r#"{"ID":"fixture","SecurityOptions":["name=rootless"],"NCPU":2}"#),
            });
            let (rootless, _, ncpu) = docker_identity_within(&socket_selection(dir.path()), SHORT).await.unwrap();
            assert!(rootless);
            assert_eq!(ncpu, Some(2));
            assert_eq!((daemon.asked("/info"), daemon.asked("/_ping")), (2, 1));
        }
    }

    #[tokio::test]
    async fn a_ping_never_stands_in_for_the_daemon_identity() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::start(dir.path(), |path, _| if path == "/_ping" { HEALTHY.into() } else { String::new() });
        let (error, _) = docker_identity_within(&socket_selection(dir.path()), SHORT).await.unwrap_err();
        assert_eq!(error, DockerProbeError::Info(ProbeError::TimedOut));
        assert_eq!(daemon.asked("/info"), PROBE_ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn a_missing_socket_is_a_daemon_that_is_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let selection = socket_selection(dir.path());
        let (error, issue) = docker_identity_within(&selection, SHORT).await.unwrap_err();
        assert_eq!(error, DockerProbeError::Info(ProbeError::Unreachable));
        assert_eq!(issue, ProbeIssue::DaemonNotRunning { host: selection.host });
    }

    #[tokio::test]
    async fn ping_tells_an_answer_from_silence_and_from_no_daemon() {
        let limit = Duration::from_millis(300);
        for (answer, expected) in [
            (HEALTHY, Ping::Answered),
            ("HTTP/1.1 500 Internal Server Error\r\n\r\n", Ping::Silent),
            ("", Ping::Silent),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let _daemon = Daemon::start(dir.path(), move |_, _| answer.into());
            assert_eq!(ping(&dir.path().join("d.sock"), limit).await, expected, "{answer:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            ping(&dir.path().join("d.sock"), limit).await,
            Ping::Unreachable(std::io::ErrorKind::NotFound)
        );
    }

    fn wait(took: u64, late: u64) -> Wait {
        Wait {
            took: Duration::from_millis(took),
            late: Duration::from_millis(late),
            steps: "connect 1 ms, answer 9 ms (unfinished)".into(),
        }
    }

    #[test]
    fn a_timeout_line_has_the_milliseconds_and_the_part_that_stalled() {
        let ms = Duration::from_millis;
        let refused = Ping::Unreachable(std::io::ErrorKind::ConnectionRefused);
        for (took, late, pinged, ping_took, stalled) in [
            (10_004, 3, Some(Ping::Answered), 6, "Likely runtime stall:"),
            (10_004, 3, Some(Ping::Silent), 2_001, "Likely daemon stall:"),
            (10_004, 3, Some(refused), 1, "Likely daemon down:"),
            // A late timer is the host's doing, whatever the socket says afterwards.
            (17_250, 3, Some(Ping::Answered), 6, "Likely host stall:"),
            (10_004, 4_000, Some(Ping::Answered), 6, "Likely host stall:"),
            (10_004, 3, Some(Ping::Silent), 9_000, "Likely host stall:"),
        ] {
            let line = timeout_line(1, &wait(took, late), PROBE_LIMITS, pinged, ms(ping_took), true);
            assert!(line.starts_with(&format!(
                "Docker daemon info probe timed out after {took} ms (attempt 1/2, limit 10000 ms; connect 1 ms, answer 9 ms (unfinished); timers up to {late} ms late); "
            )), "{line}");
            assert!(line.contains(&format!("{ping_took} ms")), "{line}");
            assert!(line.contains(stalled), "{line}");
            assert!(line.ends_with("Trying once more."), "{line}");
        }
        let remote = timeout_line(1, &wait(10_004, 0), PROBE_LIMITS, None, ms(0), true);
        assert!(remote.contains("no local Unix socket probe available"), "{remote}");
        assert!(remote.contains("Likely remote or runtime stall:"), "{remote}");
        assert!(!remote.contains("daemon down"), "{remote}");
        assert!(timeout_line(2, &wait(10_000, 0), PROBE_LIMITS, Some(Ping::Silent), ms(2_000), false).ends_with("Giving up."));
    }

    #[test]
    fn a_slow_line_tells_a_host_stall_from_a_runtime_stall() {
        assert_eq!(
            wait(4_000, 12).line("Probe", "answered"),
            "Probe answered after 4000 ms (connect 1 ms, answer 9 ms (unfinished); timers up to 12 ms late). Likely runtime stall: this process ran on time and waited for the container runtime."
        );
        // Most of a slow probe, or two seconds of a long one.
        for (took, late) in [(3_000, 1_600), (20_000, 2_000)] {
            assert!(wait(took, late).line("Probe", "answered").contains("Likely host stall:"));
        }
    }

    #[tokio::test]
    async fn a_process_that_does_not_run_shows_as_late_timers() {
        let ((), late) = with_lateness(async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            // Stands for a host that gives this process no time.
            std::thread::sleep(TICK * 3);
        })
        .await;
        assert!(late >= TICK, "{late:?}");
    }

    #[test]
    fn ssh_permission_denied_is_not_classified_as_local_socket_permission_issue() {
        assert_eq!(
            classify_docker_error("ssh://user@host", "Permission denied (publickey).", Some("swarmhub".into())),
            ProbeIssue::Unavailable
        );
        assert_eq!(
            classify_docker_error(
                "unix:///var/run/docker.sock",
                "WARNING: Error loading config file: /home/u/.docker/config.json: open: permission denied\nCannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
                Some("swarmhub".into()),
            ),
            ProbeIssue::DaemonNotRunning { host: "unix:///var/run/docker.sock".into() }
        );
        assert!(matches!(
            classify_docker_error("unix:///var/run/docker.sock", "permission denied while trying to connect to the Docker daemon socket at unix:///var/run/docker.sock", Some("swarmhub".into())),
            ProbeIssue::PermissionDenied { .. }
        ));
    }
}
