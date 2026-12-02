//! Container runtime adapters. The argv builders are pure; `exec` runs one of them.
use super::Secrets;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
pub(crate) enum Kind {
    AppleContainer,
    Docker,
    Podman,
}

#[derive(Clone, Debug)]
pub(crate) struct Runtime {
    pub kind: Kind,
    pub program: PathBuf,
    pub rootless: bool,
    /// False when the probe got no answer (a daemon that is down): `rootless` is then false only to be safe.
    pub known: bool,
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

pub(crate) fn box_name(bot: &str) -> String {
    format!("{NAME}-{bot}")
}

pub(crate) fn door_name(bot: &str) -> String {
    format!("{NAME}-door-{bot}")
}

fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

const PROBE_SECONDS: u64 = 10;

/// Runs a short read-only query; None on any failure or if it takes over 10 s (a half-started
/// Docker Desktop answers nothing). The child is killed when the timeout drops it.
async fn output_of(program: &Path, args: &[&str]) -> Option<String> {
    let child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let out = tokio::time::timeout(Duration::from_secs(PROBE_SECONDS), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    out.status.success().then(|| format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

/// The first runtime found in `folders`: docker (OrbStack, Colima and Docker Desktop all
/// provide it), then podman, then Apple's container.
pub(crate) async fn find(folders: &[PathBuf]) -> Option<Runtime> {
    find_kind(folders, None).await
}

/// Like `find`, but only the runtime of this kind when given.
pub(crate) async fn find_kind(folders: &[PathBuf], only: Option<Kind>) -> Option<Runtime> {
    for (name, kind) in [("docker", Kind::Docker), ("podman", Kind::Podman), ("container", Kind::AppleContainer)] {
        if only.is_some_and(|only| only != kind) {
            continue;
        }
        let Some(program) = folders.iter().map(|f| f.join(name)).find(|p| executable(p)) else {
            continue;
        };
        let probe = match kind {
            Kind::Docker => output_of(&program, &["info", "--format", "{{.SecurityOptions}}"])
                .await
                .map(|s| s.contains("rootless")),
            Kind::Podman => output_of(&program, &["info", "--format", "{{.Host.Security.Rootless}}"])
                .await
                .map(|s| s.trim() == "true"),
            Kind::AppleContainer => Some(true),
        };
        return Some(Runtime { kind, program, rootless: probe.unwrap_or(false), known: probe.is_some() });
    }
    None
}

impl Runtime {
    /// Whether a box can be kept off the local network. Refuses when unsure.
    pub(crate) async fn can_isolate(&self) -> Result<(), String> {
        match self.kind {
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
        let backend = output_of(&self.program, &["info", "--format", "{{.Host.NetworkBackend}}"]).await;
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

    pub(crate) fn network_create(&self, bot: &str) -> Result<Vec<OsString>, String> {
        valid_bot(bot)?;
        let mut args = os(&["network", "create", "--internal"]);
        if self.kind == Kind::Docker {
            // Without this the host keeps a gateway address on the internal bridge and the box could reach host services.
            args.extend(os(&["-o", "com.docker.network.bridge.inhibit_ipv4=true"]));
        }
        args.push(box_name(bot).into());
        Ok(args)
    }

    pub(crate) fn volume_create(&self, bot: &str) -> Result<Vec<OsString>, String> {
        valid_bot(bot)?;
        Ok(vec!["volume".into(), "create".into(), box_name(bot).into()])
    }

    /// Step 1 of a start: the door on the default network, publishing only loopback.
    pub(crate) fn run_door(
        &self,
        bot: &str,
        image: &str,
        deny: &[String],
    ) -> Result<Vec<OsString>, String> {
        valid_bot(bot)?;
        let mut args = os(&["run", "--name"]);
        args.push(door_name(bot).into());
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
        args.extend(os(&["-d", "--rm", image, "node", "/opt/swarmhub/door.mjs"]));
        Ok(args)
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
    pub(crate) fn connect_door(&self, bot: &str) -> Result<Vec<OsString>, String> {
        valid_bot(bot)?;
        let mut args = os(&["network", "connect", "--alias", "door"]);
        args.push(box_name(bot).into());
        args.push(door_name(bot).into());
        Ok(args)
    }

    /// Step 3: the box, on the internal network only.
    pub(crate) fn run_box(&self, bot: &str, image: &str) -> Result<Vec<OsString>, String> {
        valid_bot(bot)?;
        let name = box_name(bot);
        let mut args = os(&["run", "--name"]);
        args.push(name.clone().into());
        args.push("--network".into());
        args.push(name.clone().into());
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
        args.push(format!("{name}:/profile").into());
        args.extend(os(&["--shm-size", "512m", "-d", "--rm", image]));
        Ok(args)
    }

    pub(crate) fn port_of_door(&self, bot: &str) -> Result<Vec<OsString>, String> {
        valid_bot(bot)?;
        Ok(vec!["port".into(), door_name(bot).into(), "7000/tcp".into()])
    }

    /// Stops the door and the box together (both run with --rm, so they disappear).
    pub(crate) fn stop(&self, bot: &str) -> Result<Vec<OsString>, String> {
        valid_bot(bot)?;
        Ok(vec!["stop".into(), door_name(bot).into(), box_name(bot).into()])
    }

    /// The commands that clear a bot's box away, run in order and each allowed to fail:
    /// containers, the internal network and, when asked, the profile volume.
    pub(crate) fn remove(&self, bot: &str, with_volume: bool) -> Result<Vec<Vec<OsString>>, String> {
        valid_bot(bot)?;
        let mut steps = vec![
            vec!["rm".into(), "-f".into(), door_name(bot).into(), box_name(bot).into()],
            vec!["network".into(), "rm".into(), box_name(bot).into()],
        ];
        if with_volume {
            steps.push(vec!["volume".into(), "rm".into(), box_name(bot).into()]);
        }
        Ok(steps)
    }

    /// Lists container names; the caller keeps those starting with `swarmhub-browser-`.
    pub(crate) fn list_ours(&self) -> Vec<OsString> {
        match self.kind {
            Kind::AppleContainer => os(&["ls", "--all", "--format", "json"]),
            _ => os(&["ps", "-a", "--filter", &format!("name={NAME}-"), "--format", "{{.Names}}"]),
        }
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
        let limit = Duration::from_secs(if args.first().is_some_and(|a| a == "pull") { 15 * 60 } else { 30 });
        let child = tokio::process::Command::new(&self.program)
            .args(&args)
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| e.to_string())?;
        let out = tokio::time::timeout(limit, child.wait_with_output())
            .await
            .map_err(|_| format!("The container command took longer than {} seconds.", limit.as_secs()))?
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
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
        Runtime { kind, program: "/nonexistent/docker".into(), rootless: false, known: true }
    }

    fn secrets() -> Secrets {
        Secrets { view: "a".repeat(64), control: "b".repeat(64), tool: "c".repeat(64) }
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

    #[test]
    fn box_runs_sealed() {
        let a = strs(&rt(Kind::Docker).run_box("ana", IMG).unwrap());
        for flag in ["--read-only", "--cap-drop", "ALL", "--memory", "2g", "--cpus", "2", "--network", "swarmhub-browser-ana"] {
            assert!(a.iter().any(|x| x == flag), "missing {flag}");
        }
        assert!(has_pair(&a, "--network-alias", "box"));
        assert!(has_pair(&a, "--tmpfs", "/home/browser:uid=10001,gid=10001,mode=0700,size=64m"));
        assert!(!a.iter().any(|x| x == "-p" || x == "--publish" || x == "--privileged"));
        assert!(!a.iter().any(|x| x.contains("/var/run")));
        assert_eq!(a.last().unwrap(), IMG);
        assert_eq!(a.iter().filter(|x| *x == "--network").count(), 1);
    }

    #[test]
    fn door_publishes_only_loopback() {
        let a = strs(&rt(Kind::Docker).run_door("ana", IMG, &[]).unwrap());
        assert!(has_pair(&a, "-p", "127.0.0.1::7000"));
        assert_eq!(a.iter().filter(|x| *x == "-p").count(), 1);
        assert!(has_pair(&a, "--network", "bridge"));
        assert!(has_pair(&a, "-e", "SWARMHUB_BOX_HOST=box"));
        assert!(!a.iter().any(|x| x.starts_with("SWARMHUB_DENY_ADDRESSES")));
        assert_eq!(a[a.len() - 3..], [IMG.to_string(), "node".to_string(), "/opt/swarmhub/door.mjs".to_string()]);
    }

    #[test]
    fn door_passes_deny_list_and_connects_with_alias() {
        let deny = vec!["192.168.1.5".to_string(), "10.0.0.2".to_string()];
        let a = strs(&rt(Kind::Docker).run_door("ana", IMG, &deny).unwrap());
        assert!(has_pair(&a, "-e", "SWARMHUB_DENY_ADDRESSES=192.168.1.5,10.0.0.2"));
        let c = strs(&rt(Kind::Docker).connect_door("ana").unwrap());
        assert_eq!(c, ["network", "connect", "--alias", "door", "swarmhub-browser-ana", "swarmhub-browser-door-ana"]);
    }

    #[test]
    fn secrets_are_not_in_argv_at_all() {
        let s = secrets();
        let a = strs(&rt(Kind::Docker).run_door("ana", IMG, &[]).unwrap());
        for secret in [&s.view, &s.control, &s.tool] {
            assert!(!a.iter().any(|x| x.contains(secret.as_str())));
        }
        for name in ["SWARMHUB_SECRET_VIEW", "SWARMHUB_SECRET_CONTROL", "SWARMHUB_SECRET_TOOL"] {
            let at = a.iter().position(|x| x == name).expect(name);
            assert_eq!(a[at - 1], "-e");
        }
        let b = strs(&rt(Kind::Docker).run_box("ana", IMG).unwrap());
        assert!(!b.iter().any(|x| x.contains("SECRET")));
    }

    #[tokio::test]
    async fn secrets_reach_the_cli_through_its_environment() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(dir.path(), "docker", "echo \"$SWARMHUB_SECRET_VIEW $SWARMHUB_SECRET_CONTROL $SWARMHUB_SECRET_TOOL\"");
        let r = Runtime { kind: Kind::Docker, program, rootless: false, known: true };
        let s = secrets();
        let out = r.exec_with_env(os(&["run"]), Runtime::door_env(&s)).await.unwrap();
        assert_eq!(out.trim(), format!("{} {} {}", s.view, s.control, s.tool));
    }

    #[test]
    fn docker_internal_network_has_no_host_gateway_address() {
        let d = strs(&rt(Kind::Docker).network_create("ana").unwrap());
        assert!(has_pair(&d, "-o", "com.docker.network.bridge.inhibit_ipv4=true"));
        assert!(d.contains(&"--internal".to_string()));
        let p = strs(&rt(Kind::Podman).network_create("ana").unwrap());
        assert!(!p.iter().any(|x| x == "-o"));
    }

    #[test]
    fn podman_uses_its_default_network_name() {
        assert_eq!(rt(Kind::Podman).default_network(), "podman");
        assert_eq!(rt(Kind::Docker).default_network(), "bridge");
        let a = strs(&rt(Kind::Podman).run_door("ana", IMG, &[]).unwrap());
        assert!(has_pair(&a, "--network", "podman"));
    }

    #[test]
    fn bot_ids_with_other_characters_are_refused() {
        let r = rt(Kind::Docker);
        for bad in ["../x", "a b", "", "a/b", "a_b"] {
            assert!(r.network_create(bad).is_err(), "{bad:?}");
            assert!(r.run_box(bad, IMG).is_err());
            assert!(r.run_door(bad, IMG, &[]).is_err());
            assert!(r.connect_door(bad).is_err());
            assert!(r.stop(bad).is_err());
            assert!(r.remove(bad, true).is_err());
            assert!(r.port_of_door(bad).is_err());
            assert!(r.volume_create(bad).is_err());
        }
        assert!(r.network_create("3f2a-9c").is_ok());
    }

    #[test]
    fn small_builders_have_the_documented_shape() {
        let r = rt(Kind::Docker);
        assert_eq!(strs(&rt(Kind::Podman).network_create("ana").unwrap()), ["network", "create", "--internal", "swarmhub-browser-ana"]);
        assert_eq!(strs(&r.port_of_door("ana").unwrap()), ["port", "swarmhub-browser-door-ana", "7000/tcp"]);
        assert_eq!(strs(&r.stop("ana").unwrap()), ["stop", "swarmhub-browser-door-ana", "swarmhub-browser-ana"]);
        assert_eq!(r.remove("ana", false).unwrap().len(), 2);
        assert_eq!(strs(&r.remove("ana", true).unwrap()[2]), ["volume", "rm", "swarmhub-browser-ana"]);
        assert!(strs(&r.list_ours()).contains(&"name=swarmhub-browser-".to_string()));
    }

    #[tokio::test]
    async fn exec_reports_the_first_stderr_line() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(dir.path(), "docker", "echo 'Cannot connect to the Docker daemon' >&2\necho second >&2\nexit 1");
        let r = Runtime { kind: Kind::Docker, program, rootless: false, known: true };
        assert_eq!(r.exec(os(&["ps"])).await.unwrap_err(), "Cannot connect to the Docker daemon");
    }

    #[tokio::test]
    async fn exec_returns_stdout_and_falls_back_to_status() {
        let dir = tempfile::tempdir().unwrap();
        let ok = script(dir.path(), "ok", "echo hello");
        let r = Runtime { kind: Kind::Docker, program: ok, rootless: false, known: true };
        assert_eq!(r.exec(os(&["ps"])).await.unwrap().trim(), "hello");
        let bad = script(dir.path(), "bad", "exit 3");
        let r = Runtime { kind: Kind::Docker, program: bad, rootless: false, known: true };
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
        script(dir.path(), "docker", "echo '[name=seccomp,profile=builtin name=rootless]'");
        let found = find(&folders).await.unwrap();
        assert_eq!(found.kind, Kind::Docker);
        assert!(found.rootless);
    }

    #[tokio::test]
    async fn docker_without_rootless_option_is_rootful() {
        let dir = tempfile::tempdir().unwrap();
        script(dir.path(), "docker", "echo '[name=seccomp,profile=builtin]'");
        assert!(!find(&[dir.path().to_path_buf()]).await.unwrap().rootless);
    }

    #[tokio::test]
    async fn apple_container_is_refused_with_a_plain_reason() {
        // Even a `container` that lists an internal-network option cannot join a running container
        // to a second network or publish a port on 127.0.0.1 only, so it is never ready.
        let dir = tempfile::tempdir().unwrap();
        for (name, help) in [("container", "OPTIONS: --label --subnet"), ("container2", "OPTIONS: --internal")] {
            let program = script(dir.path(), name, &format!("echo '{help}'"));
            let r = Runtime { kind: Kind::AppleContainer, program, rootless: true, known: true };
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
            let r = Runtime { kind: Kind::Podman, program, rootless: true, known: true };
            assert_eq!(r.can_isolate().await.unwrap_err(), "Podman's isolation is not verified yet; use Docker (rootless preferred).", "{backend}");
        }
    }

    #[tokio::test]
    async fn the_kept_podman_check_still_needs_netavark() {
        let dir = tempfile::tempdir().unwrap();
        for (backend, ok) in [("netavark", true), ("cni", false)] {
            let program = script(dir.path(), "podman", &format!("echo {backend}"));
            let r = Runtime { kind: Kind::Podman, program, rootless: true, known: true };
            assert_eq!(r.podman_network_ready().await.is_ok(), ok, "{backend}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_hanging_info_does_not_hang_find() {
        let dir = tempfile::tempdir().unwrap();
        script(dir.path(), "docker", "sleep 600");
        let found = find(&[dir.path().to_path_buf()]).await.unwrap();
        assert_eq!(found.kind, Kind::Docker);
        assert!(!found.rootless);
    }
}
