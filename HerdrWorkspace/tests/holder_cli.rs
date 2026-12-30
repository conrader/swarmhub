//! Integration tests for the `swarmhub-herdr holder` CLI subcommand entrypoint:
//! verifies independent supervision without workspace/Core initialization,
//! strict 0600 socket permissions, status/print-unit commands, and clean SIGTERM shutdown.

use std::{
    fs,
    os::unix::fs::MetadataExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn herdr_bin() -> &'static str {
    env!("CARGO_BIN_EXE_swarmhub-herdr")
}

#[test]
fn holder_cli_run_status_print_unit_and_clean_shutdown() {
    let tmp = tempfile::Builder::new()
        .prefix("shld-cli-")
        .tempdir_in("/tmp")
        .expect("create short tempdir");
    let state_dir = tmp.path().join("st");
    let socket = state_dir.join("holder.sock");

    // 1. `holder print-unit` works without touching workspace or HC_SOCKET.
    let plist_out = Command::new(herdr_bin())
        .args([
            "holder",
            "print-unit",
            "--platform",
            "macos",
            "--socket",
            socket.to_str().unwrap(),
        ])
        .env_remove("HC_SOCKET")
        .output()
        .expect("run holder print-unit macos");
    assert!(plist_out.status.success(), "stderr: {}", String::from_utf8_lossy(&plist_out.stderr));
    let plist = String::from_utf8_lossy(&plist_out.stdout);
    assert!(plist.contains("com.swarmhub.herdr.holder"));
    assert!(plist.contains(socket.to_str().unwrap()));
    assert!(plist.contains(socket.with_file_name("holder-stdout.log").to_str().unwrap()));
    assert!(plist.contains(socket.with_file_name("holder-stderr.log").to_str().unwrap()));

    let unit_out = Command::new(herdr_bin())
        .args([
            "holder",
            "print-unit",
            "--platform",
            "linux",
            "--socket",
            socket.to_str().unwrap(),
        ])
        .env_remove("HC_SOCKET")
        .output()
        .expect("run holder print-unit linux");
    assert!(unit_out.status.success());
    let unit = String::from_utf8_lossy(&unit_out.stdout);
    assert!(unit.contains("UMask=0077"));
    assert!(unit.contains("KillMode=process"));

    // 2. Start real `swarmhub-herdr holder run --socket <path>` with NO HC_SOCKET / workspace DB.
    let mut child = Command::new(herdr_bin())
        .args(["holder", "run", "--socket", socket.to_str().unwrap()])
        .env_remove("HC_SOCKET")
        .env_remove("SWARMHUB_DATA_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn holder run");

    // Wait for socket to appear.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(socket.exists(), "holder socket was not created");

    // Verify strict 0700 state dir and 0600 socket permissions.
    let dir_mode = fs::symlink_metadata(&state_dir).unwrap().mode() & 0o777;
    let sock_mode = fs::symlink_metadata(&socket).unwrap().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "state dir mode was {:04o}", dir_mode);
    assert_eq!(sock_mode, 0o600, "socket mode was {:04o}", sock_mode);

    // 3. Query `swarmhub-herdr holder status --socket <path>`.
    let status_out = Command::new(herdr_bin())
        .args(["holder", "status", "--socket", socket.to_str().unwrap()])
        .env_remove("HC_SOCKET")
        .output()
        .expect("run holder status");
    assert!(
        status_out.status.success(),
        "holder status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("parse holder status json");
    assert_eq!(parsed["hello"]["protocol_version"], 2);
    assert_eq!(parsed["hello"]["protocol_min"], 1);
    assert_eq!(parsed["hello"]["protocol_max"], 2);
    assert_eq!(parsed["status"]["total_sessions"], 0);
    assert_eq!(parsed["status"]["holder_pid"], child.id());

    // 4. Send SIGTERM to holder and verify clean exit & socket removal.
    // SAFETY: `child` is still running and owned by this test.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) }, 0);
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let exited = loop {
        if let Some(st) = child.try_wait().expect("try_wait holder") {
            break Some(st);
        }
        if Instant::now() >= exit_deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let status = exited.expect("holder did not exit cleanly on SIGTERM");
    assert!(status.success(), "holder exited with status {status:?}");
    assert!(!socket.exists(), "holder socket should be cleaned up on shutdown");
}
