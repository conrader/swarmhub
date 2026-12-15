//! Offline operator update only. No workspace journal, feed, service restart or network API.
use super::*;
use crate::update;
use serde_json::Value;

async fn trial(binary: &Path, copy: &Path, version: &str) -> Result<()> {
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(binary)
            .arg("node")
            .arg("probe")
            .arg(copy)
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if !output.status.success() {
        return Err("node probe failed".into());
    }
    let hello: Value = serde_json::from_slice(&output.stdout)?;
    if hello["release"] != version || hello["ready"] != true || hello["protocol_min"] != 1 {
        return Err("wrong node version or readiness".into());
    }
    Ok(())
}

pub(super) async fn apply(
    dir: &Path,
    exe: &Path,
    manifest: &str,
    sig: &str,
    binary: &str,
) -> Result<()> {
    private(dir)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("update.lock"))?;
    lock.try_lock()?;
    let installed = exe.symlink_metadata()?;
    let running = env::current_exe()?.metadata()?;
    if !installed.is_file()
        || installed.nlink() != 1
        || (installed.dev(), installed.ino()) != (running.dev(), running.ino())
    {
        return Err("run the installed ~/.local/bin/swarmhub-herdr-node binary to update".into());
    }
    let staging = tempfile::tempdir_in(exe.parent().unwrap())?;
    let staged = staging.path().join("candidate");
    let version = update::stage_node(
        Path::new(manifest),
        Path::new(sig),
        Path::new(binary),
        &staged,
    )?;
    let copy = tempfile::tempdir_in(dir)?;
    fs::set_permissions(
        copy.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )?;
    for name in auth::FILES.into_iter().chain(["sequence"]) {
        let path = dir.join(name);
        if name == "sequence" && !path.try_exists()? {
            continue;
        }
        let mut dest = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(copy.path().join(name))?;
        dest.write_all(&read(&path)?)?;
    }
    trial(&staged, copy.path(), &version).await?;
    let backup = staging.path().join("backup");
    fs::copy(exe, &backup)?;
    fs::File::open(&backup)?.sync_all()?;
    let previous = exe.with_extension("previous");
    fs::rename(backup, &previous)?;
    fs::rename(staged, exe)?;
    if let Err(failure) = trial(exe, copy.path(), &version).await {
        fs::rename(previous, exe)?;
        return Err(failure);
    }
    fs::File::open(exe.parent().unwrap())?.sync_all()?;
    println!("Installed node {version}. Restart through the node service manager.");
    Ok(())
}
