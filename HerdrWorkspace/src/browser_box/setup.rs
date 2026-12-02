//! Turning the browser box on and off for this server: `service browser enable|disable|status` and
//! `/api/browser-box`. Both run these; the command line runs without the bridge, so it works on the
//! container runtime directly.

use super::{PULL_NOTE, our_names, prepare_image, runtime, runtime::Kind, save, settings};
use serde_json::{Value, json};
use std::{fs, path::{Path, PathBuf}};

/// Said when Docker (or Podman) runs as root: `--allow-rootful` is the person's answer to it.
pub(crate) const ROOTFUL: &str =
    "This server's Docker runs as root, so turning on the browser box gives SwarmHub's account root-equivalent access to this server.";
const ALREADY_ROOT: &str = "SwarmHub's account here is already root, so this adds nothing beyond what it can already do.";
pub(crate) const STOPPED: &str = "Browser boxes stopped. Bots keep their browser profiles; `enable` brings them back.";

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

/// `{"enabled","runtime","rootless","isolates","image","install"}`.
pub(crate) async fn status(data: &Path, folders: &[PathBuf], image: &str) -> Value {
    let set = settings(data);
    let Some(found) = runtime::find(folders).await else {
        return json!({
            "enabled": set.enabled, "runtime": null, "rootless": null,
            "isolates": "No container runtime is installed.", "image": image, "install": install_hint(),
        });
    };
    let isolates = match found.can_isolate().await {
        Ok(()) => json!(true),
        Err(why) => json!(why),
    };
    json!({
        "enabled": set.enabled, "runtime": name(found.kind), "rootless": found.known.then_some(found.rootless),
        "isolates": isolates, "image": image, "install": null,
    })
}

/// Checks the runtime, makes the image ready (progress goes to `say`), then saves `enabled`.
pub(crate) async fn enable(
    data: &Path,
    folders: &[PathBuf],
    image: &str,
    allow_rootful: bool,
    say: &mut (dyn FnMut(&str) + Send),
) -> Result<Value, String> {
    let Some(found) = runtime::find(folders).await else { return Err(install_hint().into()) };
    found.can_isolate().await?;
    if !(found.known && found.rootless) && !allow_rootful {
        return Err(rootful_refusal());
    }
    say(&format!("Using {}.", name(found.kind)));
    if image.starts_with("local/") {
        say(&format!("Checking for the image {image}."));
    } else {
        say(&format!("Pulling the image {image} (this can take a few minutes)."));
    }
    prepare_image(&found, image, true, PULL_NOTE, Some(say)).await?;
    say("The image is ready.");
    fs::create_dir_all(data).map_err(|e| format!("SwarmHub could not save the setting: {e}"))?;
    let mut set = settings(data);
    set.enabled = true;
    set.runtime = Some(found.kind);
    set.rootful_ok = !(found.known && found.rootless);
    save(data, &set).map_err(|e| format!("SwarmHub could not save the setting: {e}"))?;
    say("The browser box is on.");
    Ok(status(data, folders, image).await)
}

/// Saves `enabled: false`, then stops every box through the runtime (volumes stay).
pub(crate) async fn disable(data: &Path, folders: &[PathBuf], image: &str) -> Result<Value, String> {
    let mut set = settings(data);
    if set.enabled {
        set.enabled = false;
        fs::create_dir_all(data).map_err(|e| format!("SwarmHub could not save the setting: {e}"))?;
        save(data, &set).map_err(|e| format!("SwarmHub could not save the setting: {e}"))?;
    }
    if let Some(found) = runtime::find(folders).await {
        stop_every(&found).await?;
    }
    let mut value = status(data, folders, image).await;
    value["did"] = json!([STOPPED]);
    Ok(value)
}


/// Stops every browser box container the runtime lists (volumes stay); how many there were.
async fn stop_every(found: &runtime::Runtime) -> Result<usize, String> {
    let listed = found.exec(found.list_ours()).await.map_err(|why| format!("Browser boxes may still be running: {why}"))?;
    let names = our_names(&listed);
    let count = names.len();
    if count > 0 {
        let mut args: Vec<std::ffi::OsString> = vec!["stop".into()];
        args.extend(names.into_iter().map(Into::into));
        found.exec(args).await.map_err(|why| format!("Browser boxes may still be running: {why}"))?;
    }
    Ok(count)
}

/// `service remove`: the bridge that tracked the boxes is gone, so none may keep running. The
/// setting and the volumes stay. A server that never had a box calls no container command.
pub(crate) async fn stop_all(data: &Path, folders: &[PathBuf]) -> Result<usize, String> {
    let set = settings(data);
    if !set.enabled && set.runtime.is_none() {
        return Ok(0);
    }
    match runtime::find_kind(folders, set.runtime).await {
        Some(found) => stop_every(&found).await,
        None => Ok(0),
    }
}
