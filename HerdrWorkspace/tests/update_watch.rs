use std::{
    fs,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_swarmhub-herdr")
}

#[test]
fn update_watch_detaches_single_threaded_and_rolls_back_before_killing_trial() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("swarmhub-herdr");
    fs::create_dir_all(&state_dir).unwrap();
    let journal = state_dir.join("workspace.sqlite3");
    let db = rusqlite::Connection::open(&journal).unwrap();
    db.execute_batch("CREATE TABLE t (x); PRAGMA user_version=4;")
        .unwrap();
    drop(db);

    let bin_dir = dir.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let exe = bin_dir.join("swarmhub-herdr");
    let previous = bin_dir.join("swarmhub-herdr.previous");
    fs::write(&exe, "new-binary").unwrap();
    fs::write(&previous, "old-binary").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&previous, fs::Permissions::from_mode(0o755)).unwrap();

    // Hold a local port so `update-watch` sees an active supervisor listener and does not
    // try to exec the fake "old-binary" text file after rolling back.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();

    // Start a dummy "hung trial" process.
    let mut trial = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let trial_pid = trial.id();

    let record_json = serde_json::json!({
        "state": "trial",
        "from": "0.2.76",
        "to": "0.2.79",
        "at_ms": 1,
        "exe": exe,
        "previous": previous,
        "backup": null,
        "journal": journal,
        "journal_layout": 4,
        "pid": trial_pid,
        "error": null
    });
    fs::write(
        state_dir.join("update.json"),
        serde_json::to_vec_pretty(&record_json).unwrap(),
    )
    .unwrap();

    // Spawn `update-watch` with 1-second trial timeout. Parent must exit 0 promptly after fork().
    let status = Command::new(bin())
        .args(["update-watch", &trial_pid.to_string(), "1"])
        .env("XDG_STATE_HOME", dir.path())
        .env("SWARMHUB_JOURNAL", &journal)
        .env("SWARMHUB_PORT", port.to_string())
        .env_remove("SWARMHUB_SERVICE_LABEL")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "update-watch parent failed: {status}");

    // Detached child must NOT deadlock after fork(): it must roll back `exe`, kill `trial`,
    // update `update.json` to `rolled_back`, and exit cleanly within a few seconds.
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut exited = false;
    while Instant::now() < deadline {
        if trial.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !exited {
        let _ = trial.kill();
        let _ = trial.wait();
        panic!("detached update-watch did not terminate hung trial process (likely deadlocked after fork)");
    }

    assert_eq!(fs::read_to_string(&exe).unwrap(), "old-binary");
    assert!(!previous.exists());
    let updated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state_dir.join("update.json")).unwrap()).unwrap();
    assert_eq!(updated["state"], "rolled_back");
    assert_eq!(
        updated["error"],
        "The new version did not start serving in time."
    );
    drop(listener);
}

#[test]
fn update_watch_exits_without_rollback_when_trial_already_done() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("swarmhub-herdr");
    fs::create_dir_all(&state_dir).unwrap();
    let journal = state_dir.join("workspace.sqlite3");
    fs::write(&journal, b"").unwrap();

    let bin_dir = dir.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let exe = bin_dir.join("swarmhub-herdr");
    let previous = bin_dir.join("swarmhub-herdr.previous");
    fs::write(&exe, "new-binary").unwrap();
    fs::write(&previous, "old-binary").unwrap();

    let mut alive_proc = Command::new("/bin/sleep")
        .arg("10")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = alive_proc.id();

    let record_json = serde_json::json!({
        "state": "done",
        "from": "0.2.76",
        "to": "0.2.79",
        "at_ms": 1,
        "exe": exe,
        "previous": previous,
        "backup": null,
        "journal": journal,
        "journal_layout": 4,
        "pid": pid,
        "error": null
    });
    fs::write(
        state_dir.join("update.json"),
        serde_json::to_vec_pretty(&record_json).unwrap(),
    )
    .unwrap();

    let status = Command::new(bin())
        .args(["update-watch", &pid.to_string(), "1"])
        .env("XDG_STATE_HOME", dir.path())
        .env("SWARMHUB_JOURNAL", &journal)
        .env_remove("SWARMHUB_SERVICE_LABEL")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());

    std::thread::sleep(Duration::from_millis(1400));
    assert!(
        alive_proc.try_wait().unwrap().is_none(),
        "completed server must stay alive"
    );
    assert_eq!(fs::read_to_string(&exe).unwrap(), "new-binary");
    assert!(previous.exists());
    let _ = alive_proc.kill();
    let _ = alive_proc.wait();
}
