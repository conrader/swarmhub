//! Container runtime adapters. The argv builders are pure; `exec` runs one of them.
use super::Secrets;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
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
    /// False when the probe got no answer (a daemon that is down): `rootless` is then false only to be safe.
    pub known: bool,
    /// Why a Docker probe failed, when `known` is false.
    pub probe_issue: Option<ProbeIssue>,
    /// Fingerprint of the endpoint, daemon ID and security mode observed together.
    pub daemon: Option<String>,
    target: Option<DockerTarget>,
}

#[derive(Clone, Debug)]
enum DockerTarget {
    Host(String),
    Context(String),
}

impl DockerTarget {
    fn select(&self, command: &mut tokio::process::Command) {
        match self {
            Self::Host(host) => {
                command.env_remove("DOCKER_CONTEXT").env("DOCKER_HOST", host);
            }
            Self::Context(context) => {
                command.env("DOCKER_CONTEXT", context);
            }
        }
    }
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
const NO_ISOLATION: &str = "Apple's container cannot run the browser box: it cannot join a running container to a second network or publish a port on 127.0.0.1 only. Install OrbStack or Docker Desktop to use the browser box on this Mac.";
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

enum ProbeOutputErr {
    Failed(String),
    Other,
}

async fn run_probe(program: &Path, args: &[&str], target: Option<&DockerTarget>) -> Result<String, ProbeOutputErr> {
    let mut command = tokio::process::Command::new(program);
    command.env_remove(crate::TOKEN_ENV);
    if let Some(target) = target {
        target.select(&mut command);
    }
    let command = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = spawn_retrying(command).await.map_err(|_| ProbeOutputErr::Other)?;
    let out = tokio::time::timeout(Duration::from_secs(PROBE_SECONDS), child.wait_with_output())
        .await
        .map_err(|_| ProbeOutputErr::Other)?
        .map_err(|_| ProbeOutputErr::Other)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(ProbeOutputErr::Failed(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    }
}

/// Runs a short read-only query; None on any failure or if it takes over 10 s (a half-started
/// Docker Desktop answers nothing). The child is killed when the timeout drops it.
async fn output_of(program: &Path, args: &[&str], target: Option<&DockerTarget>) -> Option<String> {
    run_probe(program, args, target).await.ok()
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

/// Capture Docker's effective endpoint (including context and DOCKER_HOST overrides), then
/// probe and run with that selection even if the user's current context changes during startup.
async fn docker_probe(program: &Path) -> Result<(DockerTarget, bool, String), ProbeIssue> {
    let selection = run_probe(
        program,
        &[
            "context",
            "inspect",
            "--format",
            "{{.Name}}{{println}}{{.Endpoints.docker.Host}}",
        ],
        None,
    )
    .await
    .map_err(|_| ProbeIssue::Unavailable)?;
    let (context, host) = selection.trim().split_once('\n').ok_or(ProbeIssue::Unavailable)?;
    if context.is_empty() || host.is_empty() || host.contains('\n') {
        return Err(ProbeIssue::Unavailable);
    }
    // Named contexts can carry their own TLS credentials. Keep that context for its commands.
    let target = if context == "default" {
        DockerTarget::Host(host.into())
    } else {
        DockerTarget::Context(context.into())
    };
    let info = run_probe(
        program,
        &["info", "--format", "{{.ID}}{{println}}{{json .SecurityOptions}}"],
        Some(&target),
    )
    .await
    .map_err(|err| match err {
        ProbeOutputErr::Failed(stderr) => classify_docker_error(host, &stderr, current_user()),
        ProbeOutputErr::Other => ProbeIssue::Unavailable,
    })?;
    let (id, options) = info.trim().split_once('\n').ok_or(ProbeIssue::Unavailable)?;
    if id.is_empty() {
        return Err(ProbeIssue::Unavailable);
    }
    let options: Vec<String> = serde_json::from_str(options).map_err(|_| ProbeIssue::Unavailable)?;
    let rootless = options
        .iter()
        .any(|option| option.split(',').any(|entry| entry == "name=rootless"));
    let fingerprint = daemon_fingerprint(context, host, id, rootless);
    Ok((target, rootless, fingerprint))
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
pub(crate) async fn find(folders: &[PathBuf]) -> Option<Runtime> {
    find_kind(folders, None).await
}

/// Like `find`, but only the runtime of this kind when given.
pub(crate) async fn find_kind(folders: &[PathBuf], only: Option<Kind>) -> Option<Runtime> {
    for (name, kind) in [
        ("docker", Kind::Docker),
        ("podman", Kind::Podman),
        ("container", Kind::AppleContainer),
    ] {
        if only.is_some_and(|only| only != kind) {
            continue;
        }
        let Some(program) = folders.iter().map(|f| f.join(name)).find(|p| executable(p)) else {
            continue;
        };
        let mut runtime = Runtime {
            kind,
            program,
            known: false,
            rootless: false,
            probe_issue: None,
            daemon: None,
            target: None,
        };
        match kind {
            Kind::Docker => match docker_probe(&runtime.program).await {
                Ok((target, rootless, daemon)) => {
                    runtime.known = true;
                    runtime.rootless = rootless;
                    runtime.daemon = Some(daemon);
                    runtime.target = Some(target);
                }
                Err(issue) => {
                    runtime.probe_issue = Some(issue);
                }
            },
            Kind::Podman => {
                if let Some(rootless) = output_of(
                    &runtime.program,
                    &["info", "--format", "{{.Host.Security.Rootless}}"],
                    None,
                )
                .await
                {
                    runtime.known = true;
                    runtime.rootless = rootless.trim() == "true";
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
                            "Docker is installed, but its daemon is not running at {host}. Open OrbStack or Docker Desktop, then run this again."
                        )
                    } else {
                        format!(
                            "Docker is installed, but the Docker daemon is not running or unreachable at {host}. Start Docker (for example: `sudo systemctl enable --now docker`), then run this again."
                        )
                    }
                }
                Some(ProbeIssue::Unavailable) | None => DAEMON_HINT.into(),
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
        let backend = output_of(&self.program, &["info", "--format", "{{.Host.NetworkBackend}}"], None).await;
        if backend.is_some_and(|b| b.trim() == "netavark") {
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

    pub(crate) fn pull(&self, image: &str) -> Vec<OsString> {
        os(&["pull", image])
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
    pub(crate) fn create_door(&self, owner: &Owner, image: &str, deny: &[String]) -> Vec<OsString> {
        let mut args = os(&["create", "--name"]);
        args.push(owner.door_name().into());
        args.extend(owner.labels("door"));
        args.extend(os(&[
            "--network",
            self.default_network(),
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
            "SWARMHUB_BOX_HOST=box".to_string(),
        ];
        if !deny.is_empty() {
            env.push(format!("SWARMHUB_DENY_ADDRESSES={}", deny.join(",")));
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
        vec![
            ("SWARMHUB_SECRET_VIEW".into(), secrets.view.clone().into()),
            ("SWARMHUB_SECRET_CONTROL".into(), secrets.control.clone().into()),
            ("SWARMHUB_SECRET_TOOL".into(), secrets.tool.clone().into()),
        ]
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
        args.extend(os(&[
            "--network-alias",
            "box",
            "--memory",
            "2g",
            "--cpus",
            "2",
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
        self.exec_bytes_full(args, Vec::new(), input).await
    }

    /// Starts a long-running command (`run_chrome_tool`) with its stdin and stdout piped and stderr dropped,
    /// on the same Docker endpoint as `exec`. Dropping the child kills the CLI; a `run -i` container outlives
    /// that, so the caller removes it too.
    pub(crate) fn spawn(&self, args: Vec<OsString>) -> std::io::Result<tokio::process::Child> {
        self.exec_interactive_command(&args).spawn()
    }

    /// Builds an interactive stdio command targeting this runtime's Docker endpoint.
    pub(crate) fn exec_interactive_command(&self, args: &[OsString]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.program);
        command.env_remove(crate::TOKEN_ENV);
        if let Some(target) = &self.target {
            target.select(&mut command);
        }
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn exec_full(
        &self,
        args: Vec<OsString>,
        env: Vec<(OsString, OsString)>,
        input: Option<Vec<u8>>,
    ) -> Result<String, String> {
        let bytes = self.exec_bytes_full(args, env, input).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn exec_bytes_full(
        &self,
        args: Vec<OsString>,
        env: Vec<(OsString, OsString)>,
        input: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, String> {
        let action = args.first().and_then(|a| a.to_str()).unwrap_or("");
        let limit = Duration::from_secs(match action {
            "pull" => 15 * 60,
            "create" | "start" => 300,
            "run" => 120,
            "stop" | "rm" => 180,
            "network" | "volume" if args.get(1).is_some_and(|a| a != "inspect") => 120,
            _ => 30,
        });
        let mut command = tokio::process::Command::new(&self.program);
        command.env_remove(crate::TOKEN_ENV);
        if let Some(target) = &self.target {
            target.select(&mut command);
        }
        let command = command
            .args(&args)
            .envs(env)
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = spawn_retrying(command).await.map_err(|e| e.to_string())?;
        let stdin = child.stdin.take();
        let out = tokio::time::timeout(limit, async {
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
        })
        .await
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
            probe_issue: None,
            daemon: None,
            target: None,
        }
    }

    fn secrets() -> Secrets {
        Secrets {
            view: "a".repeat(64),
            control: "b".repeat(64),
            tool: "c".repeat(64),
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
            "2",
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
        let a = strs(&rt(Kind::Docker).create_door(&owner(), IMG, &[]));
        assert!(has_pair(&a, "-p", "127.0.0.1::7000"));
        assert_eq!(a.iter().filter(|x| *x == "-p").count(), 1);
        assert!(has_pair(&a, "--network", "bridge"));
        assert!(has_pair(&a, "-e", "SWARMHUB_BOX_HOST=box"));
        assert!(!a.iter().any(|x| x.starts_with("SWARMHUB_DENY_ADDRESSES")));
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
    fn door_passes_deny_list_and_connects_with_alias() {
        let owner = owner();
        let deny = vec!["192.168.1.5".to_string(), "10.0.0.2".to_string()];
        let a = strs(&rt(Kind::Docker).create_door(&owner, IMG, &deny));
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
        let a = strs(&rt(Kind::Docker).create_door(&owner, IMG, &[]));
        for secret in [&s.view, &s.control, &s.tool] {
            assert!(!a.iter().any(|x| x.contains(secret.as_str())));
        }
        for name in [
            "SWARMHUB_SECRET_VIEW",
            "SWARMHUB_SECRET_CONTROL",
            "SWARMHUB_SECRET_TOOL",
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
            "echo \"$SWARMHUB_SECRET_VIEW $SWARMHUB_SECRET_CONTROL $SWARMHUB_SECRET_TOOL\"",
        );
        let r = Runtime {
            kind: Kind::Docker,
            program,
            rootless: false,
            known: true,
            probe_issue: None,
            daemon: None,
            target: None,
        };
        let s = secrets();
        let out = r.exec_with_env(os(&["run"]), Runtime::door_env(&s)).await.unwrap();
        assert_eq!(out.trim(), format!("{} {} {}", s.view, s.control, s.tool));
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
        let a = strs(&rt(Kind::Podman).create_door(&owner(), IMG, &[]));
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
            probe_issue: None,
            daemon: None,
            target: None,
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
            probe_issue: None,
            daemon: None,
            target: None,
        };
        assert_eq!(r.exec(os(&["ps"])).await.unwrap().trim(), "hello");
        let bad = script(dir.path(), "bad", "exit 3");
        let r = Runtime {
            kind: Kind::Docker,
            program: bad,
            rootless: false,
            known: true,
            probe_issue: None,
            daemon: None,
            target: None,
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
                probe_issue: None,
                daemon: None,
                target: None,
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
                probe_issue: None,
                daemon: None,
                target: None,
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
                probe_issue: None,
                daemon: None,
                target: None,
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
