//! Turning the browser box on and off for this server: `service browser enable|disable|status` and
//! `/api/browser-box`. Both run these; the command line runs without the bridge, so it works on the
//! container runtime directly.

use super::{
    PULL_NOTE, cleanup, install::Run, own_docker, cleanup_runtime, prepare_image, read_settings, runtime,
    runtime::{DockerSelection, DockerTarget, Kind, ProbeIssue},
    runtime_unavailable, update_settings, verify_runtime,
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

pub(super) const LEGACY_MIGRATION: &str = "The original browser Docker binding cannot be verified. Stop the workspace service and keep the settings and cleanup journal. For TCP, SSH, or Docker TLS recovery, use the exact last server binary that worked with this daemon, its original Docker environment, and a compatible workspace backup. See the workspace README for recovery steps.";

pub(super) fn needs_legacy_recovery(set: &super::Settings) -> bool {
    set.docker.is_none()
        && matches!(set.runtime, None | Some(Kind::Docker))
        && (set.runtime.is_some() || set.enabled || set.daemon.is_some())
}

pub(super) fn has_binding(set: &super::Settings) -> bool {
    set.enabled || set.runtime.is_some() || set.daemon.is_some() || set.docker.is_some()
}

const SELECTION_IN_USE: &str = "The existing Docker selection is needed by this workspace's browser resources or cleanup journal. Keep the original daemon connected to stop boxes and access their profiles.";

#[derive(Clone, Copy)]
pub(crate) enum RootfulApproval<'a> {
    None,
    LocalCli,
    Status(&'a str),
}

/// What to do about a server without Docker.
pub(super) fn install_hint(host: &own_docker::Host, data: &Path) -> String {
    if !host.mac {
        return "Install Docker in rootless mode (Podman is not supported yet), then run this again.".into();
    }
    host.can_own(data).err().unwrap_or_else(|| {
        "SwarmHub can install what Browser Box needs on this Mac by itself: choose Install in the Browser Box settings, or run `swarmhub-herdr service browser enable --install`.".into()
    })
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
    let user = runtime::current_user();
    let set = match read_settings(data) {
        Ok(set) => set,
        Err(why) => {
            return json!({
                "runtime": null,
                "isolates": format!("Could not read the browser settings: {why}"),
                "diagnosis": "unavailable",
                "user": user,
                "socket": null,
                "prep_command": null,
            });
        }
    };
    let Some(found) = runtime::find_kind(folders, set.runtime, set.docker.as_ref(), None).await else {
        let has_saved = set.runtime.is_some() || set.docker.is_some();
        let diagnosis = if has_saved { "unavailable" } else { "not_installed" };
        let prep_command = prep_command_for(diagnosis, None, user.as_deref());
        return json!({
            "enabled": set.enabled, "allow_lan_endpoints": set.allow_lan_endpoints, "runtime": null, "rootless": null,
            "isolates": if has_saved {
                runtime_unavailable(&set)
            } else {
                "No container runtime is installed.".into()
            },
            "image": image, "install": (!needs_legacy_recovery(&set) && set.docker.is_none()).then(|| install_hint(&own_docker::Host::here(), data)),
            "workspace_data": data, "legacy_recovery": needs_legacy_recovery(&set),
            "diagnosis": diagnosis, "user": user, "socket": null, "prep_command": prep_command,
        });
    };
    let readiness = if set.runtime.is_some() && set.daemon.is_none() {
        Err(LEGACY_MIGRATION.into())
    } else if set.enabled || set.daemon.is_some() || set.docker.is_some() {
        verify_runtime(&found, &set).await.map_err(|why| legacy_hint(&set, why))
    } else {
        found.can_isolate().await
    };
    let legacy_recovery = readiness.is_err() && needs_legacy_recovery(&set);
    let isolates = match readiness {
        Ok(()) => json!(true),
        Err(_) if !found.known && own_docker::is_own(set.docker.as_ref(), data) => {
            json!("SwarmHub's own Docker is not running. It starts by itself when Browser Box is used or turned on.")
        }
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
        "enabled": set.enabled, "allow_lan_endpoints": set.allow_lan_endpoints, "runtime": name(found.kind), "rootless": found.known.then_some(found.rootless),
        "isolates": isolates, "image": image, "install": null, "workspace_data": data, "legacy_recovery": legacy_recovery,
        "daemon": found.daemon, "docker_target": found.selection.as_ref().map(|selection| selection.description()),
        "diagnosis": diagnosis, "user": user, "socket": socket, "prep_command": prep_command,
    })
}

pub(super) fn legacy_hint(set: &super::Settings, why: String) -> String {
    if needs_legacy_recovery(set) {
        format!("{why} {LEGACY_MIGRATION}")
    } else {
        why
    }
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
#[cfg(test)]
pub(crate) async fn enable(
    data: &Path,
    folders: &[PathBuf],
    image: &str,
    allow_rootful: bool,
    say: &mut (dyn FnMut(&str) + Send),
) -> Result<Value, String> {
    enable_selected(data, folders, image, if allow_rootful { RootfulApproval::LocalCli } else { RootfulApproval::None }, None, None, None, say).await
}

/// `own` is SwarmHub's own Docker, when that is the one to use; `run` shows the progress.
#[allow(clippy::too_many_arguments)]
pub(super) async fn enable_selected(
    data: &Path,
    folders: &[PathBuf],
    image: &str,
    approval: RootfulApproval<'_>,
    requested: Option<&DockerTarget>,
    own: Option<&DockerSelection>,
    run: Option<&Run>,
    say: &mut (dyn FnMut(&str) + Send),
) -> Result<Value, String> {
    let _setup = lifecycle_guard(data, true).await?;
    let set = read_settings(data).map_err(|why| format!("Could not read the browser settings: {why}"))?;
    let saved = own.or(set.docker.as_ref()).filter(|_| requested.is_none());
    let Some(found) = runtime::find_kind(folders, None, saved, requested).await else {
        let why = if saved.is_some() { runtime_unavailable(&set) } else { install_hint(&own_docker::Host::here(), data) };
        return Err(legacy_hint(&set, why));
    };
    found.can_isolate().await.map_err(|why| legacy_hint(&set, why))?;
    if let RootfulApproval::Status(expected) = approval
        && (found.rootless || found.daemon.as_deref() != Some(expected))
    {
        return Err("The Docker daemon changed since you opened the confirmation. Refresh Browser Box settings and review the current daemon.".into());
    }
    if !found.rootless && matches!(approval, RootfulApproval::None) {
        return Err(rootful_refusal());
    }
    let daemons = cleanup::daemons(data)?;
    let inherited_daemon = set.daemon.as_deref().or_else(|| {
        (daemons.len() == 1).then(|| daemons[0].as_str())
    });
    let changes_binding = inherited_daemon != found.daemon.as_deref()
        || set.docker.as_ref().is_some_and(|saved| Some(saved) != found.selection.as_ref());
    if daemons.iter().any(|id| Some(id.as_str()) != found.daemon.as_deref())
        || changes_binding && !daemons.is_empty()
    {
        return Err(SELECTION_IN_USE.into());
    }
    let marker = runtime::workspace_marker(data)?;
    let intent = runtime::first_enable_intent(data)?;
    let first_enable = inherited_daemon.is_none();
    if first_enable && (has_binding(&set) || marker.is_some() && marker != intent) {
        return Err(LEGACY_MIGRATION.into());
    }
    if inherited_daemon.is_some() && marker.is_none() {
        return Err(format!("{SELECTION_IN_USE} {LEGACY_MIGRATION} Restore the original workspace ID from backup."));
    }
    if changes_binding && inherited_daemon.is_some() {
        if set.enabled {
            return Err(SELECTION_IN_USE.into());
        }
        if inherited_daemon != found.daemon.as_deref() {
            // An empty listing cannot rule out a pre-journal Chrome create
            // that the original daemon has yet to materialize.
            return Err("Keep the original Docker daemon selected. This workspace may have delayed Chrome tools from before cleanup was journaled.".into());
        }
        let original = cleanup_runtime(folders, &set).await
            .map_err(|why| format!("{SELECTION_IN_USE} {why}"))?;
        if original.has_workspace_resources(data).await? {
            return Err(SELECTION_IN_USE.into());
        }
    }
    say(&format!("Using {}.", name(found.kind)));
    if image.starts_with("local/") {
        say(&format!("Checking for the image {image}."));
    } else {
        say(&format!(
            "Pulling the image {image} (this can take a few minutes)."
        ));
    }
    prepare_image(&found, image, true, PULL_NOTE, Some(say), run).await?;
    say("The image is ready.");
    if let Some(run) = run {
        run.enabling();
    }
    found.verify_binding().await?;
    if first_enable {
        runtime::prepare_first_enable(data)?;
    }
    update_settings(data, |latest| {
        latest.enabled = true;
        latest.runtime = Some(found.kind);
        latest.rootful_ok = !found.rootless;
        latest.daemon = found.daemon.clone();
        latest.docker = found.selection.clone();
        true
    })
    .map_err(|e| format!("SwarmHub could not save the setting: {e}"))?;
    if first_enable || intent.is_some() && intent == marker {
        // Keep the intent until the settings rename is durable, then retire it.
        (|| -> std::io::Result<()> {
            let dir = fs::File::open(data)?;
            dir.sync_all()?;
            fs::remove_file(data.join(runtime::FIRST_ENABLE))?;
            dir.sync_all()
        })()
        .map_err(|e| format!("SwarmHub could not finish saving the setting: {e}"))?;
    }
    say("The browser box is on.");
    Ok(status(data, folders, image).await)
}

/// Local workspace administrator only. Ensure a failed disable did not leave
/// a door running with the previous permissions before recording a replacement.
pub(crate) async fn set_lan(
    data: &Path,
    folders: &[PathBuf],
    list: &str,
    host_addresses: fn() -> Vec<String>,
) -> Result<Value, String> {
    let _setup = lifecycle_guard(data, true).await?;
    if read_settings(data).map_err(|why| why.to_string())?.enabled {
        return Err("Disable Browser Box before changing LAN access.".into());
    }
    super::validate_lan(list, &super::deny_list(&host_addresses()))?;
    stop_all_locked(data, folders).await?;
    update_settings(data, |set| {
        set.allow_lan_endpoints = list.to_owned();
        true
    }).map_err(|why| why.to_string())?;
    Ok(json!({"allow_lan_endpoints": list}))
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

/// SwarmHub's own Docker is this workspace's, and its VM is off.
pub(super) fn asleep(set: &super::Settings, data: &Path) -> bool {
    set.docker.as_ref().is_some_and(|own| own_docker::is_own(Some(own), data) && !own_docker::awake(own))
}

/// Shuts SwarmHub's own Docker down when Browser Box is off, or when the service is `removed`.
pub(crate) async fn rest(data: &Path, removed: bool) -> Result<(), String> {
    let own = || -> Result<Option<DockerSelection>, String> {
        let set = read_settings(data).map_err(|why| format!("Could not read the browser settings: {why}"))?;
        Ok(set.docker.filter(|own| (removed || !set.enabled) && own_docker::is_own(Some(own), data)))
    };
    if own()?.is_none() {
        return Ok(());
    }
    let _setup = lifecycle_guard(data, true).await?;
    match own()? {
        Some(own) => own_docker::stop(&own, data).await,
        None => Ok(()),
    }
}

async fn stop_all_locked(data: &Path, folders: &[PathBuf]) -> Result<usize, String> {
    let set = read_settings(data).map_err(|why| format!("Could not read the browser settings: {why}"))?;
    let journal = cleanup::initialized(data)?;
    let daemons = cleanup::daemons(data)?;
    let mut bots = std::collections::BTreeSet::new();
    if journal {
        cleanup::recover_active(data)?;
        bots.extend(cleanup::pending(data)?);
    }
    let marker = runtime::workspace_marker(data)?;
    if !has_binding(&set) {
        return if daemons.is_empty() && marker.is_none() {
            Ok(0)
        } else {
            Err(LEGACY_MIGRATION.into())
        };
    }
    if marker.is_none() {
        return Err(format!("{LEGACY_MIGRATION} Restore the original workspace ID from backup."));
    }
    if asleep(&set, data) {
        return Ok(0); // Nothing runs in a VM that is off. What it left there goes when it is used again.
    }
    let runtime = cleanup_runtime(folders, &set).await?;
    let daemon = runtime.daemon.as_deref().ok_or(runtime::DAEMON_HINT)?;
    if daemons.iter().any(|id| id != daemon) {
        return Err(SELECTION_IN_USE.into());
    }
    bots.extend(runtime.owned_bots(data).await?);
    let mut count = 0;
    let mut errors = Vec::new();
    for bot in bots {
        let owner = match runtime::Owner::existing(data, &bot) {
            Ok(owner) => owner,
            Err(why) => {
                errors.push(format!("{bot}: {why}"));
                continue;
            }
        };
        // A Chrome-mode tool session goes too (`Runtime::remove_chrome_tool`); its failure does not keep the
        // box running: both are tried and both errors reported.
        match cleanup::remove_chrome_tool(data, &bot, &owner, &runtime).await {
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
    for job in cleanup::chrome_jobs(data)? {
        match cleanup::reconcile_chrome(data, &runtime, &job).await {
            Ok(Some(removed)) => count += usize::from(removed),
            Ok(None) => errors.push(format!("{}: Chrome tool creation is still unconfirmed", job.bot)),
            Err(why) => errors.push(format!("{}: {why}", job.bot)),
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
