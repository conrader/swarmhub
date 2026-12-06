//! Turning the browser box on and off for this server: `service browser enable|disable|status` and
//! `/api/browser-box`. Both run these; the command line runs without the bridge, so it works on the
//! container runtime directly.

use super::{
    PULL_NOTE, cleanup, configured_runtime, prepare_image, runtime,
    runtime::{Kind, ProbeIssue},
    settings, update_settings,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Said when Docker (or Podman) runs as root: `--allow-rootful` is the person's answer to it.
pub(crate) const ROOTFUL: &str = "This server's Docker runs as root, so turning on the browser box gives SwarmHub's account root-equivalent access to this server.";
const ALREADY_ROOT: &str =
    "SwarmHub's account here is already root, so this adds nothing beyond what it can already do.";
pub(crate) const STOPPED: &str =
    "Browser boxes stopped. Bots keep their browser profiles; `enable` brings them back.";

pub(super) fn name(kind: Kind) -> &'static str {
    match kind {
        Kind::AppleContainer => "apple-container",
        Kind::Docker => "docker",
        Kind::Podman => "podman",
    }
}

fn install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Install OrbStack (orbstack.dev) or Docker Desktop, then run this again."
    } else {
        "Install Docker in rootless mode (Podman is not supported yet), then run this again."
    }
}

fn rootful_refusal() -> String {
    if unsafe { libc::geteuid() } == 0 {
        format!("{ROOTFUL}\n{ALREADY_ROOT}\nRun this again with --allow-rootful to turn it on.")
    } else {
        format!("{ROOTFUL}\nRun this again with --allow-rootful to turn it on.")
    }
}

/// Only the standard system Docker daemon sockets are eligible for guided socket prep.
fn standard_docker_socket(host: &str) -> Option<&'static str> {
    match host.strip_prefix("unix://")? {
        "/var/run/docker.sock" => Some("/var/run/docker.sock"),
        "/run/docker.sock" => Some("/run/docker.sock"),
        _ => None,
    }
}

fn prep_command_for(diagnosis: &str, host: Option<&str>, user: Option<&str>) -> Option<String> {
    if cfg!(target_os = "macos") {
        return None;
    }
    match diagnosis {
        "permission_denied" => {
            let u = user?;
            let sock = host.and_then(standard_docker_socket)?;
            Some(format!(
                "[ ! -L {sock} ] && [ -S {sock} ] && sudo usermod -aG docker {u} && sudo setfacl -m u:{u}:rw {sock}"
            ))
        }
        "daemon_not_running" => {
            host.and_then(standard_docker_socket)?;
            Some("sudo systemctl enable --now docker".into())
        }
        "not_installed" => {
            if let Some(u) = user {
                Some(format!(
                    "sudo apt-get update && sudo apt-get install -y docker.io && sudo systemctl enable --now docker && sudo usermod -aG docker {u}"
                ))
            } else {
                Some("sudo apt-get update && sudo apt-get install -y docker.io && sudo systemctl enable --now docker".into())
            }
        }
        _ => None,
    }
}

/// `{"enabled","runtime","rootless","isolates","image","install","diagnosis","user","socket","prep_command"}`.
pub(crate) async fn status(data: &Path, folders: &[PathBuf], image: &str) -> Value {
    let set = settings(data);
    let user = runtime::current_user();
    let Some(found) = runtime::find(folders).await else {
        let diagnosis = "not_installed";
        let prep_command = prep_command_for(diagnosis, None, user.as_deref());
        return json!({
            "enabled": set.enabled, "runtime": null, "rootless": null,
            "isolates": "No container runtime is installed.", "image": image, "install": install_hint(),
            "diagnosis": diagnosis, "user": user, "socket": null, "prep_command": prep_command,
        });
    };
    let isolates = match found.can_isolate().await {
        Ok(()) => json!(true),
        Err(why) => json!(why),
    };
    let (diagnosis, host) = match found.kind {
        Kind::Docker if !found.known => match &found.probe_issue {
            Some(ProbeIssue::PermissionDenied { host, .. }) => ("permission_denied", Some(host.as_str())),
            Some(ProbeIssue::DaemonNotRunning { host }) => ("daemon_not_running", Some(host.as_str())),
            Some(ProbeIssue::Unavailable) | None => ("unavailable", None),
        },
        Kind::Docker => {
            let consent_recorded = set.enabled
                && set.rootful_ok
                && set.daemon.as_deref().is_some()
                && set.daemon.as_deref() == found.daemon.as_deref();
            if found.rootless || consent_recorded {
                ("ready", None)
            } else {
                ("rootful_consent_required", None)
            }
        }
        Kind::Podman | Kind::AppleContainer => ("unsupported_runtime", None),
    };
    let socket = host.and_then(standard_docker_socket);
    let prep_command = prep_command_for(diagnosis, host, user.as_deref());
    json!({
        "enabled": set.enabled, "runtime": name(found.kind), "rootless": found.known.then_some(found.rootless),
        "isolates": isolates, "image": image, "install": null,
        "diagnosis": diagnosis, "user": user, "socket": socket, "prep_command": prep_command,
    })
}

/// A CLI setup change and a bridge start may execute in different processes. Hold the
/// same inode while launching a box or committing a Chrome pairing so disable can order both.
pub(super) async fn lifecycle_guard(data: &Path, exclusive: bool) -> Result<fs::File, String> {
    use std::{fs::TryLockError, os::unix::fs::OpenOptionsExt, time::Duration};

    let error = |why| format!("Could not lock the browser workspace: {why}");
    fs::create_dir_all(data).map_err(error)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(data.join("browser-box.lock"))
        .map_err(error)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let locked = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match locked {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(why)) => return Err(error(why)),
            Err(TryLockError::WouldBlock) if tokio::time::Instant::now() >= deadline => {
                return Err("Another browser box setup or launch is still in progress. Try again when it finishes.".into());
            }
            Err(TryLockError::WouldBlock) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// Checks the runtime, makes the image ready (progress goes to `say`), then saves `enabled`.
pub(crate) async fn enable(
    data: &Path,
    folders: &[PathBuf],
    image: &str,
    allow_rootful: bool,
    say: &mut (dyn FnMut(&str) + Send),
) -> Result<Value, String> {
    let _setup = lifecycle_guard(data, true).await?;
    let Some(found) = runtime::find(folders).await else {
        return Err(install_hint().into());
    };
    found.can_isolate().await?;
    if !found.rootless && !allow_rootful {
        return Err(rootful_refusal());
    }
    say(&format!("Using {}.", name(found.kind)));
    if image.starts_with("local/") {
        say(&format!("Checking for the image {image}."));
    } else {
        say(&format!(
            "Pulling the image {image} (this can take a few minutes)."
        ));
    }
    prepare_image(&found, image, true, PULL_NOTE, Some(say)).await?;
    say("The image is ready.");
    update_settings(data, |set| {
        set.enabled = true;
        set.runtime = Some(found.kind);
        set.rootful_ok = !found.rootless;
        set.daemon = found.daemon.clone();
        true
    })
    .map_err(|e| format!("SwarmHub could not save the setting: {e}"))?;
    say("The browser box is on.");
    Ok(status(data, folders, image).await)
}

/// Saves `enabled: false` and advances the revision watched by the bridge's Chrome socket,
/// then stops every box through the runtime (volumes stay).
pub(crate) async fn disable(
    data: &Path,
    folders: &[PathBuf],
    image: &str,
) -> Result<Value, String> {
    disable_with(data, folders, image, || {}).await
}

/// Runs the bridge's Chrome cleanup after saving the setting and before releasing the lifecycle lock.
pub(super) async fn disable_with(
    data: &Path,
    folders: &[PathBuf],
    image: &str,
    on_disabled: impl FnOnce(),
) -> Result<Value, String> {
    let _setup = lifecycle_guard(data, true).await?;
    update_settings(data, |set| {
        if !set.enabled {
            return false;
        }
        set.enabled = false;
        set.pairing_revision += 1;
        true
    })
    .map_err(|e| format!("SwarmHub could not save the setting: {e}"))?;
    on_disabled();
    stop_all_locked(data, folders).await?;
    let mut value = status(data, folders, image).await;
    value["did"] = json!([STOPPED]);
    Ok(value)
}

/// `service remove`: the bridge that tracked the boxes is gone, so none may keep running. The
/// setting and the volumes stay. A server that never had a box calls no container command.
pub(crate) async fn stop_all(data: &Path, folders: &[PathBuf]) -> Result<usize, String> {
    if !data.try_exists().map_err(|why| why.to_string())? {
        return Ok(0);
    }
    let _setup = lifecycle_guard(data, true).await?;
    stop_all_locked(data, folders).await
}

async fn stop_all_locked(data: &Path, folders: &[PathBuf]) -> Result<usize, String> {
    let set = settings(data);
    let journal = cleanup::initialized(data)?;
    let mut bots = std::collections::BTreeSet::new();
    if journal {
        cleanup::recover_active(data)?;
        bots.extend(cleanup::pending(data)?);
    }
    if !set.enabled && set.runtime.is_none() && bots.is_empty() {
        return Ok(0);
    }
    let runtime = configured_runtime(folders, &set).await?;
    let daemon = runtime.daemon.as_deref().ok_or(runtime::DAEMON_HINT)?;
    bots.extend(runtime.owned_bots(data).await?);
    let mut count = 0;
    let mut errors = Vec::new();
    for bot in bots {
        let owner = match runtime::Owner::new(data, &bot) {
            Ok(owner) => owner,
            Err(why) => {
                errors.push(format!("{bot}: {why}"));
                continue;
            }
        };
        // A Chrome-mode tool session goes too (`Runtime::remove_chrome_tool`); its failure does not keep the
        // box running: both are tried and both errors reported.
        match runtime.remove_chrome_tool(&owner).await {
            Ok(removed) => count += usize::from(removed),
            Err(why) => errors.push(format!("{bot}: {why}")),
        }
        let boxes = async {
            if journal {
                cleanup::begin(data, &bot, daemon, false, false)?;
                Ok::<usize, String>(
                    cleanup::reconcile(data, &bot, &runtime, false)
                        .await?
                        .unwrap_or(0),
                )
            } else {
                runtime.cleanup(&owner, false, false, false).await
            }
        }
        .await;
        match boxes {
            Ok(removed) => count += removed,
            Err(why) => errors.push(format!("{bot}: {why}")),
        }
    }
    if errors.is_empty() {
        Ok(count)
    } else {
        Err(format!(
            "Browser box cleanup is pending: {}",
            errors.join("; ")
        ))
    }
}
