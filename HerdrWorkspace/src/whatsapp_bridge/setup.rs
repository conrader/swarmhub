//! First-connect setup. Availability polling must never run npm.
use super::{WORKER_PACKAGE_JSON, ensure_private_dir, materialize_bridge_files};
use std::{
    collections::HashMap,
    fs::{self, File},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};
use tokio::{process::Command, sync::OnceCell, time::timeout};

pub(super) const NODE_HINT: &str =
    "Install Node.js 18 or newer with npm on the server, then reconnect.";
pub(super) const CHECK_NODE: &str =
    "process.exit(Number(process.versions.node.split('.')[0]) >= 18 ? 0 : 1)";
const CHECK_IMPORTS: &str = "import '@whiskeysockets/baileys'; import 'pino'; process.exit(0);";
const INSTALL_TIMEOUT: Duration = Duration::from_secs(120);

type Flight = OnceCell<Result<(), String>>;
static FLIGHTS: OnceLock<Mutex<HashMap<PathBuf, Weak<Flight>>>> = OnceLock::new();

pub(super) fn in_progress(dir: &Path) -> bool {
    FLIGHTS.get().is_some_and(|map| {
        map.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(dir)
            .and_then(Weak::upgrade)
            .is_some()
    })
}

pub(super) async fn prepare(dir: PathBuf, node: &Path, npm: &Path) -> Result<(), String> {
    // Share failures too, but let a later manual Connect retry immediately.
    let flight = {
        let mut map = FLIGHTS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.retain(|_, flight| flight.strong_count() > 0);
        let entry = map.entry(dir.clone()).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let flight = Arc::new(OnceCell::new());
            *entry = Arc::downgrade(&flight);
            flight
        })
    };
    flight
        .get_or_init(|| install(&dir, node, npm, INSTALL_TIMEOUT))
        .await
        .clone()
}

fn disk_error(error: std::io::Error) -> String {
    format!("Check server disk space and WhatsApp bridge directory permissions ({error}).")
}

struct SetupLock(File);

impl Drop for SetupLock {
    fn drop(&mut self) {
        // A concurrent fork can briefly inherit the descriptor until exec. Explicitly
        // unlock so an immediate retry doesn't have to wait for that copy to close.
        let _ = self.0.unlock();
    }
}

async fn install(dir: &Path, node: &Path, npm: &Path, limit: Duration) -> Result<(), String> {
    ensure_private_dir(dir).map_err(disk_error)?;
    // Also protect a custom bridge directory shared by multiple server processes.
    let lock = File::options()
        .create(true)
        .append(true)
        .open(dir.join(".setup.lock"))
        .map_err(disk_error)?;
    lock.try_lock().map_err(|e| {
        format!("Cannot lock the WhatsApp bridge ({e}). Retry after setup finishes.")
    })?;
    let _guard = SetupLock(lock);
    materialize_bridge_files(dir).map_err(disk_error)?;
    if !run(dir, node, &["-e", CHECK_NODE], Duration::from_secs(5))
        .await
        .unwrap_or(false)
    {
        return Err(NODE_HINT.into());
    }
    if usable(dir, node).await {
        return Ok(());
    }

    let lockfile = dir.join("package-lock.json");
    let started = tokio::time::Instant::now();
    for action in ["ci", "install"] {
        // No lockfile ships with the worker. Reuse npm's generated lock on repairs.
        if action == "ci" && !lockfile.is_file() {
            continue;
        }
        // Give the fallback a clean directory even if ci left partial modules or a bad lock.
        let stage = tempfile::Builder::new()
            .prefix(".setup-")
            .tempdir_in(dir)
            .map_err(disk_error)?;
        let work = stage.path();
        fs::write(work.join("package.json"), WORKER_PACKAGE_JSON).map_err(disk_error)?;
        let staged_lock = work.join("package-lock.json");
        if action == "ci" {
            fs::copy(&lockfile, &staged_lock).map_err(disk_error)?;
        }
        if run(
            work,
            npm,
            &[action, "--omit=dev", "--no-audit", "--no-fund"],
            limit.saturating_sub(started.elapsed()),
        )
        .await?
            && usable(work, node).await
        {
            if staged_lock.is_file() {
                fs::rename(&staged_lock, &lockfile).map_err(disk_error)?;
            }
            let modules = dir.join("node_modules");
            let previous = work.join("previous");
            if modules.symlink_metadata().is_ok() {
                fs::rename(&modules, &previous).map_err(disk_error)?;
            }
            if let Err(error) = fs::rename(work.join("node_modules"), &modules) {
                let _ = fs::rename(previous, modules);
                return Err(disk_error(error));
            }
            return Ok(());
        }
    }
    Err("npm could not prepare WhatsApp dependencies. Check the server’s internet access, npm registry and Node.js version, then reconnect.".into())
}

async fn usable(dir: &Path, node: &Path) -> bool {
    // Check local files first so Node cannot silently resolve both packages from a parent.
    ["@whiskeysockets/baileys", "pino"].iter().all(|name| {
        dir.join("node_modules")
            .join(name)
            .join("package.json")
            .is_file()
    }) && run(
        dir,
        node,
        &["--input-type=module", "-e", CHECK_IMPORTS],
        Duration::from_secs(10),
    )
    .await
    .unwrap_or(false)
}

async fn run(dir: &Path, program: &Path, args: &[&str], limit: Duration) -> Result<bool, String> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Cannot start npm ({e}). {NODE_HINT}"))?;
    match timeout(limit, child.wait()).await {
        Ok(status) => status
            .map(|s| s.success())
            .map_err(|e| format!("Cannot wait for npm ({e}). Retry Connect.")),
        Err(_) => {
            if let Some(pid) = child.id() {
                // SAFETY: the live child leads its own group, including npm lifecycle scripts.
                unsafe {
                    libc::killpg(pid as i32, libc::SIGKILL);
                }
            }
            let _ = child.kill().await;
            Err("npm timed out. Check the server’s internet access and retry Connect.".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn fixture() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        script(
            &root.path().join("node"),
            r#"
            [ "$1" = "-e" ] || [ -f node_modules/pino/index.js ]
        "#,
        );
        script(
            &root.path().join("npm"),
            r#"
            echo "$*" >> ../calls
            test -f package.json
            mkdir -p node_modules/@whiskeysockets/baileys node_modules/pino
            touch node_modules/@whiskeysockets/baileys/package.json node_modules/pino/package.json
            touch node_modules/pino/index.js package-lock.json
        "#,
        );
        root
    }

    async fn connect(dir: &Path) -> Result<(), String> {
        prepare(dir.into(), &dir.join("node"), &dir.join("npm")).await
    }

    fn calls(dir: &Path) -> String {
        fs::read_to_string(dir.join("calls")).unwrap()
    }

    fn assert_clean(dir: &Path) {
        assert!(!dir.join("node_modules").exists());
        assert!(!fs::read_dir(dir).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".setup-")
        }));
    }

    #[tokio::test]
    async fn concurrent_connects_install_once_and_reuse_modules() {
        let root = fixture();
        let dir = root.path();
        let (a, b) = tokio::join!(connect(dir), connect(dir));
        a.unwrap();
        b.unwrap();
        assert!(!in_progress(dir));
        assert!(dir.join("worker.mjs").is_file());
        fs::remove_file(dir.join("npm")).unwrap();
        connect(dir).await.unwrap();
        assert_eq!(calls(dir), "install --omit=dev --no-audit --no-fund\n");
    }

    #[tokio::test]
    async fn broken_import_repaired_with_generated_lock() {
        let root = fixture();
        let dir = root.path();
        connect(dir).await.unwrap();
        fs::remove_file(dir.join("node_modules/pino/index.js")).unwrap();
        connect(dir).await.unwrap();
        assert!(calls(dir).ends_with("ci --omit=dev --no-audit --no-fund\n"));
        assert!(dir.join("node_modules/pino/index.js").exists());
    }

    #[tokio::test]
    async fn stale_lock_falls_back_to_install() {
        let root = fixture();
        let dir = root.path();
        fs::write(dir.join("package-lock.json"), "stale").unwrap();
        let npm = dir.join("npm");
        let body = fs::read_to_string(&npm).unwrap().replace(
            "test -f package.json",
            r#"
                if [ "$1" = ci ]; then
                    test -f package-lock.json
                    mkdir node_modules
                    exit 1
                fi
                test ! -e package-lock.json
                test ! -e node_modules
                "#,
        );
        script(&npm, &body);
        connect(dir).await.unwrap();
        assert_eq!(
            calls(dir),
            "ci --omit=dev --no-audit --no-fund\ninstall --omit=dev --no-audit --no-fund\n"
        );
    }

    #[tokio::test]
    async fn offline_failure_shared_and_retryable_without_partial_modules() {
        let root = fixture();
        let dir = root.path();
        script(
            &dir.join("npm"),
            "echo failed >> ../calls; mkdir node_modules; exit 1",
        );
        let (a, b) = tokio::join!(connect(dir), connect(dir));
        assert_eq!(a, b);
        assert!(a.unwrap_err().contains("internet"));
        assert_eq!(calls(dir), "failed\n");
        assert_clean(dir);
        fs::remove_file(dir.join("npm")).unwrap();
        assert!(connect(dir).await.unwrap_err().contains("Cannot start npm"));
        assert_clean(dir);
        fs::remove_file(dir.join("node")).unwrap();
        assert_eq!(connect(dir).await.unwrap_err(), NODE_HINT);
    }

    #[tokio::test]
    async fn incomplete_install_never_replaces_existing_directory() {
        let root = fixture();
        let dir = root.path();
        fs::create_dir(dir.join("node_modules")).unwrap();
        fs::write(dir.join("node_modules/old"), "").unwrap();
        script(&dir.join("npm"), "mkdir node_modules");
        assert!(connect(dir).await.is_err());
        assert!(dir.join("node_modules/old").exists());
    }

    #[tokio::test]
    async fn timeout_removes_staging_directory() {
        let root = fixture();
        let dir = root.path();
        script(&dir.join("npm"), "mkdir node_modules; sleep 60");
        let result = install(
            dir,
            &dir.join("node"),
            &dir.join("npm"),
            Duration::from_millis(150),
        )
        .await;
        assert!(result.unwrap_err().contains("timed out"));
        assert_clean(dir);
    }
}
