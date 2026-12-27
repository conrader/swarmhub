//! First-connect setup. Availability polling must never run npm.
use super::{WORKER_PACKAGE_JSON, ensure_private_dir, materialize_bridge_files, node::{self, Node}};
use std::{
    collections::HashMap,
    env,
    fs::{self, File},
    io::{Read, Seek},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};
use tokio::{process::Command, sync::OnceCell, time::timeout};

const CHECK_IMPORTS: &str = "import '@whiskeysockets/baileys'; import 'pino'; process.exit(0);";
const INSTALL_TIMEOUT: Duration = Duration::from_secs(120);

type Flight = OnceCell<Result<Node, String>>;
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

/// Sets `dir` up and says which Node.js its worker runs on. `runtime` finds that Node.js, or downloads it: it runs
/// under the setup lock, and only for the connect that does the work.
pub(super) async fn prepare(
    dir: PathBuf,
    runtime: impl Future<Output = Result<Node, String>> + Send,
) -> Result<Node, String> {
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
        .get_or_init(|| install(&dir, runtime, INSTALL_TIMEOUT))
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

async fn install(
    dir: &Path,
    runtime: impl Future<Output = Result<Node, String>> + Send,
    limit: Duration,
) -> Result<Node, String> {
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
    let found = runtime.await?;
    let (node, npm) = (found.node.as_path(), found.npm.as_path());
    if !matches!(
        run(dir, node, &["-e", node::CHECK], Duration::from_secs(5)).await,
        Ok(Outcome::Success)
    ) {
        return Err(node::HINT.into());
    }
    if usable(dir, node).await {
        return Ok(found);
    }

    // Node searches ancestors for missing dependencies. Keep the live tree out
    // of that search path, including when a custom bridge path is a symlink.
    let live = dir.canonicalize().map_err(disk_error)?;
    let parent = live
        .parent()
        .ok_or("Cannot stage dependencies beside the filesystem root.")?;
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
            .tempdir_in(parent)
            .map_err(disk_error)?;
        let work = stage.path();
        fs::write(work.join("package.json"), WORKER_PACKAGE_JSON).map_err(disk_error)?;
        let staged_lock = work.join("package-lock.json");
        if action == "ci" {
            fs::copy(&lockfile, &staged_lock).map_err(disk_error)?;
        }
        let result = run(
            work,
            npm,
            &[action, "--omit=dev", "--no-audit", "--no-fund"],
            limit.saturating_sub(started.elapsed()),
        )
        .await?;
        match result {
            Outcome::StaleLock if action == "ci" => continue,
            Outcome::Success if usable(work, node).await => {
                if staged_lock.is_file() {
                    fs::rename(&staged_lock, &lockfile).map_err(disk_error)?;
                }
                promote(stage, &dir.join("node_modules"), |from, to| {
                    fs::rename(from, to)
                })?;
                return Ok(found);
            }
            _ => break,
        }
    }
    Err("npm could not prepare WhatsApp dependencies. Check the server’s internet access, npm registry and Node.js version, then reconnect.".into())
}

fn promote(
    stage: tempfile::TempDir,
    modules: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let previous = stage.path().join("previous");
    let backed_up = match rename(modules, &previous) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(disk_error(e)),
    };
    if let Err(error) = rename(&stage.path().join("node_modules"), modules) {
        if backed_up && let Err(rollback) = rename(&previous, modules) {
            let backup = stage.keep().join("previous");
            return Err(format!(
                "{} Restore failed ({rollback}). Previous installation preserved at {}.",
                disk_error(error),
                backup.display()
            ));
        }
        return Err(disk_error(error));
    }
    Ok(())
}

enum Outcome {
    Success,
    StaleLock,
    Failed,
}

fn stale_lock(stderr: &str) -> bool {
    let message = stderr.to_ascii_lowercase();
    let mut codes = message.lines().filter_map(|line| {
        line.trim()
            .strip_prefix("npm error code ")
            .or_else(|| line.trim().strip_prefix("npm err! code "))
    });
    codes.next() == Some("eusage")
        && codes.next().is_none()
        && message.lines().any(|line| {
            line.contains("package.json")
                && line.contains("package-lock.json")
                && line.contains("in sync")
        })
        && ![
            "integrity",
            "checksum",
            "security",
            "signature",
            "certificate",
        ]
        .iter()
        .any(|word| message.contains(word))
}

async fn usable(dir: &Path, node: &Path) -> bool {
    // Check local files first so Node cannot silently resolve both packages from a parent.
    ["@whiskeysockets/baileys", "pino"].iter().all(|name| {
        dir.join("node_modules")
            .join(name)
            .join("package.json")
            .is_file()
    }) && matches!(
        run(
            dir,
            node,
            &["--input-type=module", "-e", CHECK_IMPORTS],
            Duration::from_secs(10),
        )
        .await,
        Ok(Outcome::Success)
    )
}

async fn run(
    dir: &Path,
    program: &Path,
    args: &[&str],
    limit: Duration,
) -> Result<Outcome, String> {
    // Capture only ci diagnostics. Never forward registry output or credentials.
    let mut diagnostics = if args.first() == Some(&"ci") {
        Some(tempfile::tempfile_in(dir).map_err(disk_error)?)
    } else {
        None
    };
    let stderr = match &diagnostics {
        Some(file) => Stdio::from(file.try_clone().map_err(disk_error)?),
        None => Stdio::null(),
    };
    let mut command = Command::new(program);
    // npm and the install scripts it runs start `node` by its name, and a downloaded one is on no PATH.
    if let Some(folder) = program.parent().filter(|folder| folder.is_absolute()) {
        let inherited = env::var_os("PATH").unwrap_or_default();
        let folders = env::split_paths(&inherited).filter(|folder| !folder.as_os_str().is_empty());
        if let Ok(path) = env::join_paths(std::iter::once(folder.to_path_buf()).chain(folders)) {
            command.env("PATH", path);
        }
    }
    let mut child = command
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Cannot start npm ({e}). {}", node::HINT))?;
    match timeout(limit, child.wait()).await {
        Ok(status) => {
            if status
                .map_err(|e| format!("Cannot wait for npm ({e}). Retry Connect."))?
                .success()
            {
                return Ok(Outcome::Success);
            }
            if let Some(file) = &mut diagnostics {
                const MAX: u64 = 64 * 1024;
                let mut message = String::new();
                file.rewind().map_err(disk_error)?;
                if let Ok(len) = file.take(MAX + 1).read_to_string(&mut message)
                    && len <= MAX as usize
                    && stale_lock(&message)
                {
                    return Ok(Outcome::StaleLock);
                }
            }
            Ok(Outcome::Failed)
        }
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
        let dir = root.path().join("bridge");
        fs::create_dir(&dir).unwrap();
        script(
            &dir.join("node"),
            r#"
            [ "$1" = "-e" ] || [ -f node_modules/pino/index.js ]
        "#,
        );
        script(
            &dir.join("npm"),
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

    fn stand_in(dir: &Path) -> Node {
        Node { node: dir.join("node"), npm: dir.join("npm") }
    }

    async fn connect(dir: &Path) -> Result<(), String> {
        let node = prepare(dir.into(), async { Ok(stand_in(dir)) }).await?;
        assert_eq!(node, stand_in(dir));
        Ok(())
    }

    fn calls(dir: &Path) -> String {
        fs::read_to_string(dir.parent().unwrap().join("calls")).unwrap()
    }

    fn assert_clean(dir: &Path) {
        assert!(!dir.join("node_modules").exists());
        assert!(!fs::read_dir(dir.parent().unwrap()).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".setup-")
        }));
    }

    #[tokio::test]
    async fn concurrent_connects_install_once_and_reuse_modules() {
        let root = fixture();
        let dir = &root.path().join("bridge");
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
    async fn node_is_obtained_once_for_all_who_wait_and_its_failure_stops_the_setup() {
        let root = fixture();
        let dir = &root.path().join("bridge");
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let runtime = || async {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::task::yield_now().await;
            Err::<Node, _>("no Node.js here".to_owned())
        };
        let (a, b) = tokio::join!(prepare(dir.clone(), runtime()), prepare(dir.clone(), runtime()));
        assert_eq!((a.unwrap_err(), b.unwrap_err()), ("no Node.js here".into(), "no Node.js here".into()));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!root.path().join("calls").exists() && !in_progress(dir));
        connect(dir).await.unwrap();
    }

    #[tokio::test]
    async fn npm_finds_the_node_beside_it() {
        let root = fixture();
        let dir = &root.path().join("bridge");
        script(&dir.join("npm"), r#"command -v node > ../calls; exit 1"#);
        assert!(connect(dir).await.is_err());
        assert_eq!(calls(dir).trim(), dir.join("node").to_str().unwrap());
    }

    /// npm starts git for a dependency named by a repository. On a Mac without Apple's developer tools that opens a
    /// system dialog, so every such dependency is replaced by the archive of one commit.
    #[test]
    fn the_worker_installs_without_git() {
        let package: serde_json::Value = serde_json::from_str(WORKER_PACKAGE_JSON).unwrap();
        let source = package["overrides"]["libsignal"].as_str().unwrap();
        let commit = source.strip_prefix("https://codeload.github.com/whiskeysockets/libsignal-node/tar.gz/").unwrap();
        assert!(commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!WORKER_PACKAGE_JSON.contains("git+") && !WORKER_PACKAGE_JSON.contains("github:"));
        assert_eq!(package["engines"]["node"], ">=20.0.0");
    }

    #[tokio::test]
    async fn broken_import_repaired_with_generated_lock() {
        let root = fixture();
        let dir = &root.path().join("bridge");
        connect(dir).await.unwrap();
        fs::remove_file(dir.join("node_modules/pino/index.js")).unwrap();
        connect(dir).await.unwrap();
        assert!(calls(dir).ends_with("ci --omit=dev --no-audit --no-fund\n"));
        assert!(dir.join("node_modules/pino/index.js").exists());
    }

    #[tokio::test]
    async fn stale_lock_falls_back_to_install() {
        let root = fixture();
        let dir = &root.path().join("bridge");
        fs::write(dir.join("package-lock.json"), "stale").unwrap();
        let npm = dir.join("npm");
        let body = fs::read_to_string(&npm).unwrap().replace(
            "test -f package.json",
            r#"
                if [ "$1" = ci ]; then
                    test -f package-lock.json
                    echo 'npm error code EUSAGE' >&2
                    echo 'npm error npm ci can only install packages when your package.json and package-lock.json are in sync.' >&2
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
    async fn integrity_error_never_retries_without_lock() {
        let root = fixture();
        let dir = &root.path().join("bridge");
        fs::write(dir.join("package-lock.json"), "original").unwrap();
        script(
            &dir.join("npm"),
            r#"
            echo "$1" >> ../calls
            echo 'npm error code EINTEGRITY' >&2
            echo 'integrity checksum failed' >&2
            exit 1
        "#,
        );
        assert!(connect(dir).await.is_err());
        assert_eq!(calls(dir), "ci\n");
        assert_eq!(
            fs::read_to_string(dir.join("package-lock.json")).unwrap(),
            "original"
        );
        assert_clean(dir);
        assert!(!stale_lock(
            "npm error code EUSAGE\npackage.json and package-lock.json are in sync\nchecksum mismatch"
        ));
    }

    #[test]
    fn failed_rollback_preserves_previous_installation() {
        let root = tempfile::tempdir().unwrap();
        let modules = root.path().join("node_modules");
        fs::create_dir(&modules).unwrap();
        fs::write(modules.join("old"), "original").unwrap();
        let stage = tempfile::tempdir_in(root.path()).unwrap();
        let backup = stage.path().join("previous");
        fs::create_dir(stage.path().join("node_modules")).unwrap();
        let error = promote(stage, &modules, |from, to| {
            if to == modules {
                return Err(std::io::Error::other("blocked"));
            }
            fs::rename(from, to)
        })
        .unwrap_err();
        assert!(error.contains(&backup.display().to_string()));
        assert_eq!(fs::read_to_string(backup.join("old")).unwrap(), "original");
    }

    #[tokio::test]
    async fn staged_import_cannot_borrow_live_transitive_dependency() {
        let root = fixture();
        let dir = &root.path().join("bridge");
        let dependency = dir.join("node_modules/live-only");
        fs::create_dir_all(&dependency).unwrap();
        fs::write(dependency.join("index.js"), "module.exports = 1").unwrap();
        script(
            &dir.join("npm"),
            r#"
            echo "$1" >> ../calls
            for pkg in node_modules/@whiskeysockets/baileys node_modules/pino; do
                mkdir -p "$pkg"
                echo '{"main":"index.js"}' > "$pkg/package.json"
                echo "require('live-only')" > "$pkg/index.js"
            done
        "#,
        );
        // Use Node's resolver where available, with a deterministic stand-in on Node-less hosts.
        let node = if std::process::Command::new("node")
            .args(["-e", node::CHECK])
            .output()
            .is_ok_and(|output| output.status.success())
        {
            PathBuf::from("node")
        } else {
            script(
                &dir.join("node"),
                r#"[ "$1" = "-e" ] || [ -f ../node_modules/live-only/index.js ]"#,
            );
            dir.join("node")
        };
        let runtime = Node { node, npm: dir.join("npm") };
        assert!(prepare(dir.clone(), async { Ok(runtime) }).await.is_err());
        assert_eq!(calls(dir), "install\n");
        assert!(dependency.join("index.js").exists());
    }

    #[tokio::test]
    async fn offline_failure_shared_and_retryable_without_partial_modules() {
        let root = fixture();
        let dir = &root.path().join("bridge");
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
        assert_eq!(connect(dir).await.unwrap_err(), node::HINT);
    }

    #[tokio::test]
    async fn incomplete_install_never_replaces_existing_directory() {
        let root = fixture();
        let dir = &root.path().join("bridge");
        fs::create_dir(dir.join("node_modules")).unwrap();
        fs::write(dir.join("node_modules/old"), "").unwrap();
        script(&dir.join("npm"), "mkdir node_modules");
        assert!(connect(dir).await.is_err());
        assert!(dir.join("node_modules/old").exists());
    }

    #[tokio::test]
    async fn timeout_removes_staging_directory() {
        let root = fixture();
        let dir = &root.path().join("bridge");
        script(&dir.join("npm"), "mkdir node_modules; sleep 60");
        let result = install(
            dir,
            async { Ok(stand_in(dir)) },
            Duration::from_millis(150),
        )
        .await;
        assert!(result.unwrap_err().contains("timed out"));
        assert_clean(dir);
    }
}
