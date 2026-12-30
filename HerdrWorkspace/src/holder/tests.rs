use super::{
    auth::{
        bind_private_socket, current_uid, ensure_private_dir, peer_uid, verify_peer_uid,
        verify_socket_permissions,
    },
    client::{ClientError, HolderClient},
    protocol::{
        AttachRequest, EventKind, PROTOCOL_CURRENT, PROTOCOL_MIN, ProtocolRange,
        ServerStreamFrame, SessionMode, SessionState, SpawnRequest, negotiate_protocol,
    },
    render_launchd_plist, render_systemd_unit,
    ring::{EventSpool, PtyRing},
    server::{HolderConfig, HolderServer},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::{net::UnixStream, sync::watch};

struct TestHolder {
    _tmp: TempDir,
    socket: PathBuf,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TestHolder {
    async fn start(config: HolderConfig) -> Self {
        // Keep socket path short (< 104 bytes on macOS sun_path).
        let tmp = tempfile::Builder::new()
            .prefix("shld-")
            .tempdir_in("/tmp")
            .expect("create short tempdir");
        let state_dir = tmp.path().join("s");
        ensure_private_dir(&state_dir, current_uid()).expect("create 0700 state dir");
        let socket = state_dir.join("h.sock");
        let listener = bind_private_socket(&socket).expect("bind 0600 holder socket");
        let server = HolderServer::new(config).expect("init holder server");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(async move { server.serve(listener, shutdown_rx).await });
        Self {
            _tmp: tmp,
            socket,
            shutdown_tx,
            task,
        }
    }

    async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), self.task).await;
    }
}

fn spawn_req(launch_key: &str, mode: SessionMode, script: &str) -> SpawnRequest {
    SpawnRequest {
        launch_key: launch_key.into(),
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        env: BTreeMap::new(),
        clear_env: false,
        mode,
        labels: BTreeMap::new(),
        pty_ring_bytes: None,
        spool_max_events: None,
        spool_max_bytes: None,
    }
}

fn is_zombie_pid(pid: u32) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let stat = String::from_utf8_lossy(&o.stdout);
            stat.trim().starts_with('Z')
        }
        _ => false,
    }
}

async fn wait_for_pty_substring(
    client: &mut HolderClient,
    session_id: &str,
    mut cursor: u64,
    needle: &str,
    timeout: Duration,
) -> (String, u64) {
    let deadline = Instant::now() + timeout;
    let mut acc = String::new();
    while Instant::now() < deadline {
        let resp = client
            .read_pty(session_id, cursor, Some(64 * 1024))
            .await
            .expect("read_pty");
        if !resp.data_b64.is_empty() {
            let bytes = STANDARD.decode(&resp.data_b64).expect("decode pty b64");
            acc.push_str(&String::from_utf8_lossy(&bytes));
            cursor = resp.next_cursor;
            if acc.contains(needle) {
                return (acc, cursor);
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for '{needle}' in PTY output; got: {acc:?}");
}

async fn wait_for_session_state(
    client: &mut HolderClient,
    session_id: &str,
    want: SessionState,
    timeout: Duration,
) -> super::protocol::SessionInfo {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let info = client.get(session_id).await.expect("session.get");
        if info.state == want {
            return info;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for session {session_id} to reach state {want:?}");
}

// --- 1. Socket 0600 permissions & peer UID auth tests ---

#[tokio::test]
async fn socket_permissions_0600_and_private_dir_0700_enforced() {
    let tmp = tempfile::Builder::new()
        .prefix("shld-perm-")
        .tempdir_in("/tmp")
        .unwrap();

    // Binding inside a 0755 directory must be rejected.
    let unsafe_dir = tmp.path().join("open");
    fs::create_dir(&unsafe_dir).unwrap();
    fs::set_permissions(&unsafe_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let err = bind_private_socket(&unsafe_dir.join("h.sock")).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    // Binding inside a 0700 directory succeeds and creates a 0600 socket owned by current_uid.
    let safe_dir = tmp.path().join("priv");
    let sock = safe_dir.join("h.sock");
    let listener = bind_private_socket(&sock).expect("bind private socket");
    let dir_meta = fs::symlink_metadata(&safe_dir).unwrap();
    let sock_meta = fs::symlink_metadata(&sock).unwrap();
    assert_eq!(dir_meta.mode() & 0o777, 0o700);
    assert_eq!(sock_meta.mode() & 0o777, 0o600);
    assert_eq!(sock_meta.uid(), current_uid());
    verify_socket_permissions(&sock, current_uid()).unwrap();

    // Refuses to clobber a live listener.
    let err = bind_private_socket(&sock).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);

    // Client refuses to connect if socket permissions were loosened past 0600.
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o660)).unwrap();
    let err = verify_socket_permissions(&sock, current_uid()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    let connect_err = HolderClient::connect(&sock, "test", None).await.err().unwrap();
    assert!(matches!(connect_err, ClientError::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied));

    // Restore 0600, drop listener (leaving stale socket), verify stale socket is cleanly replaced.
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();
    drop(listener);
    let _rebound = bind_private_socket(&sock).expect("rebind after stale socket cleanup");
    assert_eq!(fs::symlink_metadata(&sock).unwrap().mode() & 0o777, 0o600);
}

#[tokio::test]
async fn peer_uid_auth_accepts_owner_and_rejects_mismatched_uid() {
    let (a, b) = UnixStream::pair().unwrap();
    let me = current_uid();
    assert_eq!(peer_uid(&a).unwrap(), me);
    assert_eq!(verify_peer_uid(&a, me).unwrap(), me);
    let wrong_uid = me.wrapping_add(1);
    let err = verify_peer_uid(&b, wrong_uid).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    // Spin up a server that expects a different UID than ours: it must drop our connection
    // immediately without completing any handshake.
    let holder = TestHolder::start(HolderConfig {
        protocol: ProtocolRange::default(),
        expected_uid: wrong_uid,
    })
    .await;

    let res = HolderClient::connect(&holder.socket, "impostor", Some(1)).await;
    match res {
        Err(ClientError::Io(_)) => {}
        other => panic!("expected server to drop non-owner peer immediately, got: {:?}", other.err()),
    }

    holder.stop().await;
}

// --- 2. N / N-1 protocol version negotiation tests ---

#[test]
fn protocol_negotiation_matrix() {
    let server = ProtocolRange {
        min: PROTOCOL_MIN,
        max: PROTOCOL_CURRENT,
    };
    // Exact N
    assert_eq!(
        negotiate_protocol(ProtocolRange { min: 2, max: 2 }, server).unwrap(),
        2
    );
    // Exact N-1
    assert_eq!(
        negotiate_protocol(ProtocolRange { min: 1, max: 1 }, server).unwrap(),
        1
    );
    // Full range N-1..=N selects highest (N)
    assert_eq!(
        negotiate_protocol(ProtocolRange { min: 1, max: 2 }, server).unwrap(),
        2
    );
    // Upgraded client (N..=N+1) talking to N holder negotiates N
    assert_eq!(
        negotiate_protocol(ProtocolRange { min: 2, max: 3 }, server).unwrap(),
        2
    );
    // Too new (N+1..=N+2) -> incompatible_protocol
    let err = negotiate_protocol(ProtocolRange { min: 3, max: 4 }, server).unwrap_err();
    assert_eq!(err.code, "incompatible_protocol");
    let details = err.details.unwrap();
    assert_eq!(details["server_min"], 1);
    assert_eq!(details["server_max"], 2);
    assert_eq!(details["client_min"], 3);
    assert_eq!(details["client_max"], 4);

    // Too old against a future 2..=3 server -> incompatible_protocol
    let err = negotiate_protocol(
        ProtocolRange { min: 1, max: 1 },
        ProtocolRange { min: 2, max: 3 },
    )
    .unwrap_err();
    assert_eq!(err.code, "incompatible_protocol");

    // Zero or inverted range -> invalid_params
    let err = negotiate_protocol(ProtocolRange { min: 0, max: 1 }, server).unwrap_err();
    assert_eq!(err.code, "invalid_params");
    let err = negotiate_protocol(ProtocolRange { min: 3, max: 2 }, server).unwrap_err();
    assert_eq!(err.code, "invalid_params");
}

#[tokio::test]
async fn handshake_n_and_n_minus_1_and_incompatible_rejection() {
    let holder = TestHolder::start(HolderConfig::default()).await;

    // N (v2) succeeds
    let c_n = HolderClient::connect_with_protocol(
        &holder.socket,
        ProtocolRange { min: 2, max: 2 },
        "client-n",
        Some(1),
    )
    .await
    .expect("N handshake");
    assert_eq!(c_n.hello_info().protocol_version, 2);
    c_n.detach().await.unwrap();

    // N-1 (v1) succeeds
    let c_n1 = HolderClient::connect_with_protocol(
        &holder.socket,
        ProtocolRange { min: 1, max: 1 },
        "client-n-1",
        None,
    )
    .await
    .expect("N-1 handshake");
    assert_eq!(c_n1.hello_info().protocol_version, 1);
    c_n1.detach().await.unwrap();

    // Upgraded N..=N+1 client negotiates N (v2)
    let c_up = HolderClient::connect_with_protocol(
        &holder.socket,
        ProtocolRange { min: 2, max: 3 },
        "client-upgraded",
        None,
    )
    .await
    .expect("upgraded client handshake");
    assert_eq!(c_up.hello_info().protocol_version, 2);
    c_up.detach().await.unwrap();

    // Incompatible future N+1..=N+2 client receives structured error
    let err = HolderClient::connect_with_protocol(
        &holder.socket,
        ProtocolRange { min: 3, max: 4 },
        "client-future",
        None,
    )
    .await
    .err()
    .expect("expected incompatible rejection");
    match err {
        ClientError::Rpc(rpc) => {
            assert_eq!(rpc.code, "incompatible_protocol");
            let d = rpc.details.expect("structured details");
            assert_eq!(d["server_min"], PROTOCOL_MIN);
            assert_eq!(d["server_max"], PROTOCOL_CURRENT);
            assert_eq!(d["client_min"], 3);
            assert_eq!(d["client_max"], 4);
        }
        other => panic!("expected Rpc(incompatible_protocol), got {other:?}"),
    }

    holder.stop().await;
}

// --- 3. Bounded PTY ring wrap-around & structured spool cursor replay tests ---

#[test]
fn pty_ring_wrap_around_and_gap_reporting() {
    let mut ring = PtyRing::new(16);
    assert_eq!(ring.push(b"0123456789"), 10);
    let s1 = ring.read_from(0, 64);
    assert_eq!(s1.data, b"0123456789");
    assert_eq!(s1.next_cursor, 10);
    assert_eq!(s1.gap_bytes, 0);
    assert!(!s1.truncated);

    // Push 12 more bytes (total 22 > capacity 16 -> first 6 bytes evicted).
    assert_eq!(ring.push(b"abcdefghijkl"), 22);
    assert_eq!(ring.start_offset(), 6);
    assert_eq!(ring.end_offset(), 22);

    // Stale cursor 2 detects exact 4-byte gap and resumes cleanly at offset 6.
    let s2 = ring.read_from(2, 64);
    assert!(s2.truncated);
    assert_eq!(s2.gap_bytes, 4);
    assert_eq!(s2.start_offset, 6);
    assert_eq!(s2.data, b"6789abcdefghijkl");
    assert_eq!(s2.next_cursor, 22);

    // Paginated read within retained window has zero gap.
    let p1 = ring.read_from(10, 5);
    assert!(!p1.truncated);
    assert_eq!(p1.gap_bytes, 0);
    assert_eq!(p1.data, b"abcde");
    assert_eq!(p1.next_cursor, 15);
    let p2 = ring.read_from(p1.next_cursor, 64);
    assert_eq!(p2.data, b"fghijkl");
    assert_eq!(p2.next_cursor, 22);

    // Single write larger than capacity keeps exact trailing capacity bytes.
    assert_eq!(ring.push(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ"), 48);
    assert_eq!(ring.start_offset(), 32);
    let s3 = ring.read_from(22, 64);
    assert!(s3.truncated);
    assert_eq!(s3.gap_bytes, 10);
    assert_eq!(s3.data, b"KLMNOPQRSTUVWXYZ");
    assert_eq!(s3.next_cursor, 48);

    // Reading at or past end returns empty cleanly.
    let empty = ring.read_from(48, 64);
    assert!(empty.data.is_empty());
    assert_eq!(empty.gap_bytes, 0);
    assert!(!empty.truncated);
}

#[test]
fn event_spool_count_and_byte_bounds_with_gap_reporting() {
    // Count-bounded eviction (max_events = 3).
    let mut spool = EventSpool::new(3, 64 * 1024);
    for i in 1..=6u64 {
        let ev = spool.push(
            EventKind::StructuredFrame {
                stream: "rpc".into(),
                payload: json!({ "n": i }),
            },
            1000 + i,
        );
        assert_eq!(ev.seq, i);
    }
    let r1 = spool.replay_from(0, 10);
    assert!(r1.truncated);
    assert_eq!(r1.gap_events, 3);
    assert_eq!(r1.earliest_seq, 4);
    assert_eq!(r1.latest_seq, 6);
    assert_eq!(r1.events.len(), 3);
    assert_eq!(r1.events[0].seq, 4);
    assert_eq!(r1.events[2].seq, 6);
    assert_eq!(r1.next_seq, 6);

    // Caught-up cursor returns empty with zero gap.
    let r2 = spool.replay_from(6, 10);
    assert!(!r2.truncated);
    assert_eq!(r2.gap_events, 0);
    assert!(r2.events.is_empty());

    // Byte-bounded eviction.
    let mut byte_spool = EventSpool::new(100, 260);
    let big = "x".repeat(80);
    for i in 1..=6u64 {
        byte_spool.push(
            EventKind::StructuredFrame {
                stream: "big".into(),
                payload: json!({ "i": i, "pad": big }),
            },
            i,
        );
    }
    let br = byte_spool.replay_from(0, 100);
    assert!(br.truncated);
    assert!(br.gap_events >= 3);
    assert!(br.events.len() <= 3);
    assert_eq!(br.events.last().unwrap().seq, 6);
}

#[tokio::test]
async fn live_pty_ring_wrap_and_event_spool_cursor_replay() {
    let holder = TestHolder::start(HolderConfig::default()).await;
    let mut client = HolderClient::connect(&holder.socket, "ring-test", Some(1))
        .await
        .unwrap();

    let mut req = spawn_req(
        "wrap-pty-1",
        SessionMode::Pty { cols: 80, rows: 24 },
        "i=0; while [ $i -lt 30 ]; do printf 'LINE_%02d_PAYLOAD\\n' $i; i=$((i+1)); done",
    );
    req.pty_ring_bytes = Some(64);
    req.spool_max_events = Some(4);

    let spawned = client.spawn(&req).await.unwrap();
    let sid = spawned.session.session_id.clone();
    let cap = spawned.session.capability.clone().unwrap();

    let exited = wait_for_session_state(&mut client, &sid, SessionState::Exited, Duration::from_secs(5)).await;
    assert_eq!(exited.exit_code, Some(0));

    // PTY ring must have wrapped and report exact gap from cursor 0.
    let pty = client.read_pty(&sid, 0, Some(1024)).await.unwrap();
    assert!(pty.truncated);
    assert!(pty.gap_bytes > 100);
    assert_eq!(pty.next_cursor, pty.end_offset);
    let bytes = STANDARD.decode(&pty.data_b64).unwrap();
    assert_eq!(bytes.len(), 64);
    let tail_str = String::from_utf8_lossy(&bytes);
    assert!(tail_str.contains("LINE_29_PAYLOAD"), "tail was: {tail_str:?}");

    // Follow-up read from next_cursor has zero gap and zero new bytes.
    let pty2 = client.read_pty(&sid, pty.next_cursor, Some(1024)).await.unwrap();
    assert!(!pty2.truncated);
    assert_eq!(pty2.gap_bytes, 0);
    assert!(pty2.data_b64.is_empty());

    // Push 8 structured events into the 4-event spool and verify gap + replay cursor.
    for n in 1..=8u64 {
        client
            .push_event(&sid, &cap, "acp", json!({ "step": n }))
            .await
            .unwrap();
    }
    let replay = client.replay_events(&sid, 0, Some(32)).await.unwrap();
    assert!(replay.truncated);
    assert!(replay.gap_events >= 4);
    assert_eq!(replay.events.len(), 4);
    let last_step = match &replay.events.last().unwrap().kind {
        EventKind::StructuredFrame { payload, .. } => payload["step"].as_u64(),
        _ => None,
    };
    assert_eq!(last_step, Some(8));

    let caught_up = client.replay_events(&sid, replay.next_seq, Some(32)).await.unwrap();
    assert!(!caught_up.truncated);
    assert_eq!(caught_up.gap_events, 0);
    assert!(caught_up.events.is_empty());

    client.reap(&sid, &cap, false).await.unwrap();
    client.detach().await.unwrap();
    holder.stop().await;
}

// --- 4. Parent disconnect + reconnect across simulated upgrade ---

#[tokio::test]
async fn parent_upgrade_disconnect_and_reconnect_preserves_live_pty_and_pipe_sessions() {
    let holder = TestHolder::start(HolderConfig::default()).await;

    // Parent v1 connects with writer_epoch = 10.
    let mut parent_v1 = HolderClient::connect(&holder.socket, "swarmhub-herdr-v1", Some(10))
        .await
        .unwrap();
    assert_eq!(parent_v1.hello_info().writer_epoch, 10);

    // Spawn an interactive PTY child and a Pipe child.
    let pty_script = "echo PTY_READY; while IFS= read -r line; do echo \"PTY_GOT:$line\"; [ \"$line\" = \"QUIT\" ] && break; done";
    let pipe_script = "echo PIPE_READY; while IFS= read -r line; do echo \"PIPE_GOT:$line\"; [ \"$line\" = \"QUIT\" ] && break; done";
    let timed_script = "echo TIMER_READY; sleep 0.20; echo EMITTED_DURING_UPGRADE; sleep 10";

    let pty_spawn = parent_v1
        .spawn(&spawn_req(
            "upgrade-pty",
            SessionMode::Pty { cols: 80, rows: 24 },
            pty_script,
        ))
        .await
        .unwrap();
    let pipe_spawn = parent_v1
        .spawn(&spawn_req("upgrade-pipe", SessionMode::Pipe, pipe_script))
        .await
        .unwrap();
    let timed_spawn = parent_v1
        .spawn(&spawn_req(
            "upgrade-timed",
            SessionMode::Pty { cols: 80, rows: 24 },
            timed_script,
        ))
        .await
        .unwrap();

    let pty_id = pty_spawn.session.session_id.clone();
    let pty_pid = pty_spawn.session.pid;
    let pty_created = pty_spawn.session.created_ms;
    let pipe_id = pipe_spawn.session.session_id.clone();
    let pipe_pid = pipe_spawn.session.pid;
    let timed_id = timed_spawn.session.session_id.clone();
    let timed_pid = timed_spawn.session.pid;

    let (_, pty_cursor_before) =
        wait_for_pty_substring(&mut parent_v1, &pty_id, 0, "PTY_READY", Duration::from_secs(3))
            .await;
    let (_, timed_cursor_before) = wait_for_pty_substring(
        &mut parent_v1,
        &timed_id,
        0,
        "TIMER_READY",
        Duration::from_secs(3),
    )
    .await;

    // Wait for PIPE_READY in structured spool.
    let mut pipe_seq_before = 0u64;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let rep = parent_v1.replay_events(&pipe_id, pipe_seq_before, Some(32)).await.unwrap();
        pipe_seq_before = rep.next_seq;
        if rep.events.iter().any(|e| match &e.kind {
            EventKind::PipeOutput { data_b64, .. } => {
                String::from_utf8_lossy(&STANDARD.decode(data_b64).unwrap_or_default())
                    .contains("PIPE_READY")
            }
            _ => false,
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Keep one lingering v1 connection to prove writer-epoch fencing after v2 takes over.
    let mut stale_v1 = HolderClient::connect(&holder.socket, "swarmhub-herdr-v1-stale", Some(10))
        .await
        .unwrap();

    // Also test live attach + graceful detach from parent_v1.
    let attach_v1 = HolderClient::connect(&holder.socket, "v1-attach", None)
        .await
        .unwrap();
    let (_info, mut stream) = attach_v1
        .into_attach(&AttachRequest {
            session_id: pty_id.clone(),
            capability: None,
            observe: true,
            from_pty_cursor: Some(0),
            after_event_seq: Some(0),
        })
        .await
        .unwrap();
    let mut saw_replay_complete = false;
    while let Some(frame) = stream.next_frame().await.unwrap() {
        if matches!(frame, ServerStreamFrame::ReplayComplete { .. }) {
            saw_replay_complete = true;
            break;
        }
    }
    assert!(saw_replay_complete);
    stream.detach().await.unwrap();

    // Parent v1 gracefully detaches (simulating workspace `execv` / restart).
    parent_v1.detach().await.unwrap();

    // Wait while NO active parent is attached so `upgrade-timed` writes `EMITTED_DURING_UPGRADE`.
    tokio::time::sleep(Duration::from_millis(350)).await;

    // Parent v2 ("upgraded swarmhub-herdr") connects with writer_epoch = 11.
    let mut parent_v2 = HolderClient::connect(&holder.socket, "swarmhub-herdr-v2", Some(11))
        .await
        .unwrap();
    assert_eq!(parent_v2.hello_info().writer_epoch, 11);

    // Stale v1 connection is immediately fenced on any mutating RPC.
    let fenced_err = stale_v1
        .spawn(&spawn_req("should-fail", SessionMode::Pipe, "true"))
        .await
        .err()
        .expect("stale v1 writer must be fenced");
    assert!(matches!(fenced_err, ClientError::Rpc(ref e) if e.code == "stale_writer_epoch"));
    drop(stale_v1);

    // Parent v2 enumerates surviving sessions and verifies unchanged identity + live state.
    let list = parent_v2.list().await.unwrap();
    assert_eq!(list.sessions.len(), 3);
    let pty_info = list.sessions.iter().find(|s| s.session_id == pty_id).unwrap();
    let pipe_info = list.sessions.iter().find(|s| s.session_id == pipe_id).unwrap();
    let timed_info = list.sessions.iter().find(|s| s.session_id == timed_id).unwrap();

    assert_eq!(pty_info.pid, pty_pid);
    assert_eq!(pty_info.created_ms, pty_created);
    assert_eq!(pty_info.state, SessionState::Running);
    assert_eq!(pipe_info.pid, pipe_pid);
    assert_eq!(pipe_info.state, SessionState::Running);
    assert_eq!(timed_info.pid, timed_pid);
    assert_eq!(timed_info.state, SessionState::Running);

    let pty_cap = pty_info.capability.clone().expect("active writer recovers cap");
    let pipe_cap = pipe_info.capability.clone().expect("active writer recovers cap");
    let timed_cap = timed_info.capability.clone().expect("active writer recovers cap");

    // Replaying from pre-upgrade cursor catches the output emitted during disconnect!
    let (during_out, _) = wait_for_pty_substring(
        &mut parent_v2,
        &timed_id,
        timed_cursor_before,
        "EMITTED_DURING_UPGRADE",
        Duration::from_secs(3),
    )
    .await;
    assert!(during_out.contains("EMITTED_DURING_UPGRADE"));

    // Parent v2 resizes PTY, sends input, and gets live response from surviving PTY child.
    let resized = parent_v2.resize(&pty_id, &pty_cap, 120, 40).await.unwrap();
    assert_eq!((resized.cols, resized.rows), (120, 40));
    parent_v2
        .send_input(&pty_id, &pty_cap, b"AFTER_UPGRADE\nQUIT\n")
        .await
        .unwrap();
    let (after_out, _) = wait_for_pty_substring(
        &mut parent_v2,
        &pty_id,
        pty_cursor_before,
        "PTY_GOT:QUIT",
        Duration::from_secs(3),
    )
    .await;
    assert!(after_out.contains("PTY_GOT:AFTER_UPGRADE"));
    let pty_done =
        wait_for_session_state(&mut parent_v2, &pty_id, SessionState::Exited, Duration::from_secs(3))
            .await;
    assert_eq!(pty_done.exit_code, Some(0));

    // Parent v2 sends input to surviving Pipe child and verifies spool replay.
    parent_v2
        .send_input(&pipe_id, &pipe_cap, b"HELLO_PIPE\nQUIT\n")
        .await
        .unwrap();
    let pipe_done = wait_for_session_state(
        &mut parent_v2,
        &pipe_id,
        SessionState::Exited,
        Duration::from_secs(3),
    )
    .await;
    assert_eq!(pipe_done.exit_code, Some(0));
    let pipe_events = parent_v2
        .replay_events(&pipe_id, pipe_seq_before, Some(64))
        .await
        .unwrap();
    let combined_pipe: String = pipe_events
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::PipeOutput { data_b64, .. } => STANDARD
                .decode(data_b64)
                .ok()
                .map(|b| String::from_utf8_lossy(&b).into_owned()),
            _ => None,
        })
        .collect();
    assert!(combined_pipe.contains("PIPE_GOT:HELLO_PIPE"), "got: {combined_pipe:?}");
    assert!(combined_pipe.contains("PIPE_GOT:QUIT"), "got: {combined_pipe:?}");

    // Cleanly reap all three sessions (force-reap the still-sleeping timed child).
    parent_v2.reap(&pty_id, &pty_cap, false).await.unwrap();
    parent_v2.reap(&pipe_id, &pipe_cap, false).await.unwrap();
    parent_v2.reap(&timed_id, &timed_cap, true).await.unwrap();
    assert!(parent_v2.list().await.unwrap().sessions.is_empty());

    parent_v2.detach().await.unwrap();
    holder.stop().await;
}

// --- 5. Clean child reaping (zero zombie processes) ---

#[tokio::test]
async fn clean_child_reaping_leaves_zero_zombies_and_enforces_reap_semantics() {
    let holder = TestHolder::start(HolderConfig::default()).await;
    let mut client = HolderClient::connect(&holder.socket, "reap-test", Some(1))
        .await
        .unwrap();

    // Spawn 2 quick-exit children (PTY + Pipe), 1 signaled child, and 1 long-running child.
    let s1 = client
        .spawn(&spawn_req(
            "reap-pty-42",
            SessionMode::Pty { cols: 80, rows: 24 },
            "echo bye; exit 42",
        ))
        .await
        .unwrap()
        .session;
    let s2 = client
        .spawn(&spawn_req("reap-pipe-7", SessionMode::Pipe, "echo bye; exit 7"))
        .await
        .unwrap()
        .session;
    let s3 = client
        .spawn(&spawn_req(
            "reap-sigterm",
            SessionMode::Pty { cols: 80, rows: 24 },
            "sleep 30",
        ))
        .await
        .unwrap()
        .session;
    let s4 = client
        .spawn(&spawn_req("reap-force", SessionMode::Pipe, "sleep 30"))
        .await
        .unwrap()
        .session;

    let cap1 = s1.capability.clone().unwrap();
    let cap2 = s2.capability.clone().unwrap();
    let cap3 = s3.capability.clone().unwrap();
    let cap4 = s4.capability.clone().unwrap();

    // Signal s3 with SIGTERM.
    let sig_resp = client
        .signal(&s3.session_id, &cap3, "SIGTERM", Some(true))
        .await
        .unwrap();
    assert_eq!(sig_resp.delivered_signal, "SIGTERM");

    let e1 = wait_for_session_state(&mut client, &s1.session_id, SessionState::Exited, Duration::from_secs(5)).await;
    let e2 = wait_for_session_state(&mut client, &s2.session_id, SessionState::Exited, Duration::from_secs(5)).await;
    let e3 = wait_for_session_state(&mut client, &s3.session_id, SessionState::Exited, Duration::from_secs(5)).await;

    assert_eq!(e1.exit_code, Some(42));
    assert_eq!(e2.exit_code, Some(7));
    assert!(e3.exit_signal == Some(libc::SIGTERM) || e3.exit_code == Some(143));

    // Even BEFORE calling `session.reap`, NONE of the exited children may be a zombie!
    for pid in [s1.pid, s2.pid, s3.pid] {
        assert!(!is_zombie_pid(pid), "PID {pid} remained a zombie before reap!");
        // SAFETY: signal 0 checks process existence without sending a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            // If PID were somehow still around, double-check it's not a zombie.
            assert!(!is_zombie_pid(pid), "PID {pid} is still a zombie");
        }
    }

    // Reaping a still-running session without force=true is rejected.
    let err = client.reap(&s4.session_id, &cap4, false).await.unwrap_err();
    assert!(matches!(err, ClientError::Rpc(ref e) if e.code == "session_running"));

    // Force-reaping kills and reaps cleanly with zero zombies.
    client.reap(&s4.session_id, &cap4, true).await.unwrap();
    assert!(!is_zombie_pid(s4.pid), "force-reaped PID {} is a zombie!", s4.pid);

    // Reaping exited sessions returns preserved exit status and removes them from list().
    let r1 = client.reap(&s1.session_id, &cap1, false).await.unwrap();
    assert_eq!(r1.exit_code, Some(42));
    let r2 = client.reap(&s2.session_id, &cap2, false).await.unwrap();
    assert_eq!(r2.exit_code, Some(7));
    client.reap(&s3.session_id, &cap3, false).await.unwrap();

    assert!(client.list().await.unwrap().sessions.is_empty());
    let status = client.status().await.unwrap();
    assert_eq!(status.total_sessions, 0);

    client.detach().await.unwrap();
    holder.stop().await;
}

// --- 6. Idempotent spawn-once, capability enforcement, and pipe attach guard ---

#[tokio::test]
async fn idempotent_spawn_capability_enforcement_and_pipe_attach_guard() {
    let holder = TestHolder::start(HolderConfig::default()).await;
    let mut writer = HolderClient::connect(&holder.socket, "writer", Some(1))
        .await
        .unwrap();

    // Spawn once -> already_existed == false
    let req = spawn_req("idem-pipe-1", SessionMode::Pipe, "cat");
    let first = writer.spawn(&req).await.unwrap();
    assert!(!first.already_existed);
    let sid = first.session.session_id.clone();
    let cap = first.session.capability.clone().unwrap();

    // Repeat spawn with same launch_key -> already_existed == true, identical session & pid
    let second = writer.spawn(&req).await.unwrap();
    assert!(second.already_existed);
    assert_eq!(second.session.session_id, sid);
    assert_eq!(second.session.pid, first.session.pid);

    // Wrong capability rejected on input/signal/reap.
    let err = writer.send_input(&sid, "wrong-cap", b"hi\n").await.unwrap_err();
    assert!(matches!(err, ClientError::Rpc(ref e) if e.code == "invalid_capability"));
    let err = writer.signal(&sid, "wrong-cap", "SIGTERM", None).await.unwrap_err();
    assert!(matches!(err, ClientError::Rpc(ref e) if e.code == "invalid_capability"));
    let err = writer.reap(&sid, "wrong-cap", true).await.unwrap_err();
    assert!(matches!(err, ClientError::Rpc(ref e) if e.code == "invalid_capability"));

    // Resize rejected on Pipe mode.
    let err = writer.resize(&sid, &cap, 80, 24).await.unwrap_err();
    assert!(matches!(err, ClientError::Rpc(ref e) if e.code == "unsupported_mode"));

    // Interactive attach (observe=false) rejected on Pipe mode.
    let attach_try = HolderClient::connect(&holder.socket, "writer-attach", Some(1))
        .await
        .unwrap();
    let err = attach_try
        .into_attach(&AttachRequest {
            session_id: sid.clone(),
            capability: Some(cap.clone()),
            observe: false,
            from_pty_cursor: None,
            after_event_seq: Some(0),
        })
        .await
        .err()
        .expect("interactive attach on Pipe must be rejected");
    assert!(matches!(err, ClientError::Rpc(ref e) if e.code == "unsupported_mode"));

    // Read-only observer does not receive capabilities and cannot spawn.
    let mut observer = HolderClient::connect(&holder.socket, "observer", None)
        .await
        .unwrap();
    let obs_list = observer.list().await.unwrap();
    assert_eq!(obs_list.sessions.len(), 1);
    assert!(obs_list.sessions[0].capability.is_none());
    let err = observer.spawn(&spawn_req("obs-fail", SessionMode::Pipe, "true")).await.unwrap_err();
    assert!(matches!(err, ClientError::Rpc(ref e) if e.code == "stale_writer_epoch"));

    // Observe-only live stream on Pipe receives live PipeOutput events.
    let (_, mut stream) = observer
        .into_attach(&AttachRequest {
            session_id: sid.clone(),
            capability: None,
            observe: true,
            from_pty_cursor: None,
            after_event_seq: Some(0),
        })
        .await
        .unwrap();

    // Drain initial replay.
    while let Some(frame) = stream.next_frame().await.unwrap() {
        if matches!(frame, ServerStreamFrame::ReplayComplete { .. }) {
            break;
        }
    }

    writer.send_input(&sid, &cap, b"LIVE_PIPE_LINE\n").await.unwrap();
    let mut saw_live = false;
    for _ in 0..10 {
        let frame = tokio::time::timeout(Duration::from_secs(2), stream.next_frame())
            .await
            .expect("live frame timeout")
            .unwrap()
            .expect("stream open");
        if let ServerStreamFrame::Event { event } = frame
            && let EventKind::PipeOutput { data_b64, .. } = event.kind
            && String::from_utf8_lossy(&STANDARD.decode(&data_b64).unwrap_or_default())
                .contains("LIVE_PIPE_LINE")
        {
            saw_live = true;
            break;
        }
    }
    assert!(saw_live);
    stream.detach().await.unwrap();

    writer.reap(&sid, &cap, true).await.unwrap();
    writer.detach().await.unwrap();
    holder.stop().await;
}

#[tokio::test]
async fn pty_resize_propagates_to_child_and_pre_hello_and_stale_epoch_rejected() {
    let holder = TestHolder::start(HolderConfig::default()).await;

    // Raw connection calling `status` before `hello` must receive `handshake_required`.
    {
        use super::protocol::{MAX_FRAME_BYTES, RpcRequest, RpcResponse, read_frame_line, write_frame};
        let stream = UnixStream::connect(&holder.socket).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(r);
        write_frame(
            &mut w,
            &RpcRequest {
                id: 7,
                method: "status".into(),
                params: json!({}),
            },
        )
        .await
        .unwrap();
        let line = read_frame_line(&mut reader, MAX_FRAME_BYTES)
            .await
            .unwrap()
            .unwrap();
        let resp: RpcResponse = serde_json::from_str(&line).unwrap();
        assert_eq!(resp.id, 7);
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, "handshake_required");
    }

    // Writer connects with epoch 5; a subsequent hello with stale epoch 4 must be rejected.
    let mut client = HolderClient::connect(&holder.socket, "resize-writer", Some(5))
        .await
        .unwrap();
    let stale_hello = HolderClient::connect(&holder.socket, "stale-hello", Some(4))
        .await
        .err()
        .expect("stale writer_epoch in hello must be rejected");
    assert!(matches!(stale_hello, ClientError::Rpc(ref e) if e.code == "stale_writer_epoch"));

    // Spawn a PTY child that prints `stty size` upon receiving a line.
    let script = "echo INIT:$(stty size); read _go; echo AFTER:$(stty size)";
    let spawned = client
        .spawn(&spawn_req(
            "resize-pty-check",
            SessionMode::Pty { cols: 80, rows: 24 },
            script,
        ))
        .await
        .unwrap();
    let sid = spawned.session.session_id.clone();
    let cap = spawned.session.capability.clone().unwrap();

    let (init_out, cursor) =
        wait_for_pty_substring(&mut client, &sid, 0, "INIT:24 80", Duration::from_secs(3)).await;
    assert!(init_out.contains("INIT:24 80"));

    client.resize(&sid, &cap, 120, 40).await.unwrap();
    client.send_input(&sid, &cap, b"go\n").await.unwrap();

    let (after_out, _) = wait_for_pty_substring(
        &mut client,
        &sid,
        cursor,
        "AFTER:40 120",
        Duration::from_secs(3),
    )
    .await;
    assert!(after_out.contains("AFTER:40 120"));

    let exited =
        wait_for_session_state(&mut client, &sid, SessionState::Exited, Duration::from_secs(3))
            .await;
    assert_eq!(exited.exit_code, Some(0));

    // Verify `Resized` event is in the structured event spool.
    let events = client.replay_events(&sid, 0, Some(32)).await.unwrap();
    assert!(events.events.iter().any(|e| matches!(
        e.kind,
        EventKind::Resized {
            cols: 120,
            rows: 40
        }
    )));

    client.reap(&sid, &cap, false).await.unwrap();
    client.detach().await.unwrap();
    holder.stop().await;
}

#[test]
fn supervision_unit_templates_render_cleanly() {
    let bin = Path::new("/usr/local/bin/swarmhub-herdr");
    let sock = Path::new("/Users/test/.local/state/swarmhub-herdr-holder/holder.sock");
    let plist = render_launchd_plist("com.swarmhub.herdr.holder", bin, sock);
    assert!(plist.contains("<string>com.swarmhub.herdr.holder</string>"));
    assert!(plist.contains("<string>holder</string>"));
    assert!(plist.contains("<string>run</string>"));
    assert!(plist.contains("<key>KeepAlive</key>"));
    let state = "/Users/test/.local/state/swarmhub-herdr-holder";
    for (key, file) in [("StandardOutPath", "holder-stdout.log"), ("StandardErrorPath", "holder-stderr.log")] {
        assert!(
            plist.contains(&format!("<key>{key}</key>\n  <string>{state}/{file}</string>")),
            "{key} is missing: {plist}"
        );
    }
    // The paths are escaped like the others.
    let escaped = render_launchd_plist("l", bin, Path::new("/tmp/a&b/holder.sock"));
    assert!(escaped.contains("<string>/tmp/a&amp;b/holder-stderr.log</string>"));

    let unit = render_systemd_unit(bin, sock);
    assert!(unit.contains("ExecStart=/usr/local/bin/swarmhub-herdr holder run --socket"));
    assert!(unit.contains("UMask=0077"));
    assert!(unit.contains("KillMode=process"));
}

#[tokio::test]
async fn attach_stream_frame_reading_survives_concurrent_pty_burst_and_split_writes() {
    use super::protocol::{
        ClientStreamFrame, MAX_FRAME_BYTES, RpcRequest, RpcResponse, read_frame_line, write_frame,
    };
    use tokio::io::{AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let holder = TestHolder::start(HolderConfig::default()).await;
    let mut ctl = HolderClient::connect(&holder.socket, "burst-ctl", Some(1))
        .await
        .unwrap();

    // Child produces a continuous high-frequency PTY burst in the background while
    // reading input lines from stdin and echoing them with a distinctive prefix.
    let script = r#"
        (i=0; while [ $i -lt 400 ]; do printf 'BURST_%04d\n' "$i"; i=$((i+1)); done) &
        while IFS= read -r line; do
            printf 'GOT:%s\n' "$line"
            if [ "$line" = "DONE" ]; then break; fi
        done
        wait
    "#;
    let spawned = ctl
        .spawn(&spawn_req(
            "burst-cancel-safe",
            SessionMode::Pty { cols: 80, rows: 24 },
            script,
        ))
        .await
        .unwrap();
    let sid = spawned.session.session_id.clone();
    let cap = spawned.session.capability.clone().unwrap();

    // Connect raw socket so we can drip client frames in split chunks while the PTY bursts.
    let raw = UnixStream::connect(&holder.socket).await.unwrap();
    let (read_half, mut write_half) = raw.into_split();
    let mut reader = BufReader::new(read_half);

    // 1. Complete hello + session.attach over raw socket.
    write_frame(
        &mut write_half,
        &RpcRequest {
            id: 1,
            method: "hello".into(),
            params: json!({
                "protocol_min": PROTOCOL_MIN,
                "protocol_max": PROTOCOL_CURRENT,
                "client_name": "burst-raw-attach",
                "writer_epoch": 1,
            }),
        },
    )
    .await
    .unwrap();
    let hello_line = read_frame_line(&mut reader, MAX_FRAME_BYTES)
        .await
        .unwrap()
        .unwrap();
    let hello_resp: RpcResponse = serde_json::from_str(&hello_line).unwrap();
    assert!(hello_resp.ok);

    write_frame(
        &mut write_half,
        &RpcRequest {
            id: 2,
            method: "session.attach".into(),
            params: json!({
                "session_id": sid,
                "capability": cap,
                "observe": false,
                "from_pty_cursor": 0,
                "after_event_seq": 0,
            }),
        },
    )
    .await
    .unwrap();
    let attach_line = read_frame_line(&mut reader, MAX_FRAME_BYTES)
        .await
        .unwrap()
        .unwrap();
    let attach_resp: RpcResponse = serde_json::from_str(&attach_line).unwrap();
    assert!(attach_resp.ok);

    // 2. Concurrently drip fragmented Input & Resize frames across small writes while
    // reading server frames so PTY wakeups constantly fire mid-frame.
    let writer_task = tokio::spawn(async move {
        let mut frames: Vec<Vec<u8>> = Vec::new();
        for n in 1..=8 {
            let resize = ClientStreamFrame::Resize {
                cols: 80 + n as u16,
                rows: 24 + n as u16,
            };
            let mut r_bytes = serde_json::to_vec(&resize).unwrap();
            r_bytes.push(b'\n');
            frames.push(r_bytes);

            let msg = format!("MSG_{n}\n");
            let input = ClientStreamFrame::Input {
                data_b64: STANDARD.encode(msg.as_bytes()),
            };
            let mut i_bytes = serde_json::to_vec(&input).unwrap();
            i_bytes.push(b'\n');
            frames.push(i_bytes);
        }
        let done = ClientStreamFrame::Input {
            data_b64: STANDARD.encode(b"DONE\n"),
        };
        let mut d_bytes = serde_json::to_vec(&done).unwrap();
        d_bytes.push(b'\n');
        frames.push(d_bytes);

        for frame_bytes in frames {
            // Split each frame into 3 pieces with tiny pauses to force partial reads during PTY bursts.
            let c1 = frame_bytes.len() / 3;
            let c2 = (frame_bytes.len() * 2) / 3;
            write_half.write_all(&frame_bytes[..c1]).await.unwrap();
            write_half.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
            write_half.write_all(&frame_bytes[c1..c2]).await.unwrap();
            write_half.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
            write_half.write_all(&frame_bytes[c2..]).await.unwrap();
            write_half.flush().await.unwrap();
        }
        write_half
    });

    let mut pty_text = String::new();
    let mut resize_events = 0usize;
    let mut saw_exited = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok(Some(line))) = tokio::time::timeout(
            Duration::from_millis(300),
            read_frame_line(&mut reader, MAX_FRAME_BYTES),
        )
        .await
        else {
            if saw_exited {
                break;
            }
            continue;
        };
        let frame: ServerStreamFrame = serde_json::from_str(&line).unwrap();
        match frame {
            ServerStreamFrame::Error { error } => {
                panic!("unexpected attach stream error (frame corruption?): {error:?}");
            }
            ServerStreamFrame::PtyData { data_b64, .. } => {
                let bytes = STANDARD.decode(&data_b64).unwrap();
                pty_text.push_str(&String::from_utf8_lossy(&bytes));
            }
            ServerStreamFrame::Event { event } => match event.kind {
                EventKind::Resized { .. } => resize_events += 1,
                EventKind::Exited { .. } => {
                    saw_exited = true;
                    break;
                }
                _ => {}
            },
            _ => {}
        }
    }

    let _write_half = writer_task.await.unwrap();
    assert!(saw_exited, "expected child to receive DONE and exit");
    assert_eq!(resize_events, 8, "expected all 8 split Resize frames processed");
    for n in 1..=8 {
        let needle = format!("GOT:MSG_{n}");
        assert!(
            pty_text.contains(&needle),
            "missing echoed input {needle} in PTY stream"
        );
    }

    ctl.reap(&sid, &cap, true).await.unwrap();
    ctl.detach().await.unwrap();
    holder.stop().await;
}

#[tokio::test]
async fn frame_roundtrip_accepts_exact_max_frame_bytes_and_rejects_one_byte_over() {
    use super::protocol::{MAX_FRAME_BYTES, read_frame_line, write_frame};
    use tokio::io::{AsyncWriteExt, BufReader};

    // Build a JSON string payload whose exact serialized length is MAX_FRAME_BYTES.
    // serde_json serializes a plain ASCII string as `"` + chars + `"` (overhead = 2 bytes).
    let exact_str = "x".repeat(MAX_FRAME_BYTES - 2);
    let exact_bytes = serde_json::to_vec(&exact_str).unwrap();
    assert_eq!(exact_bytes.len(), MAX_FRAME_BYTES);

    let (mut client_w, server_r) = tokio::io::duplex(MAX_FRAME_BYTES + 1024);
    let exact_clone = exact_str.clone();
    let writer = tokio::spawn(async move {
        write_frame(&mut client_w, &exact_clone).await.unwrap();
        // Follow immediately with a small second frame to confirm framing stays aligned.
        write_frame(&mut client_w, &"ok").await.unwrap();
        client_w.shutdown().await.unwrap();
    });

    let mut reader = BufReader::new(server_r);
    let line1 = read_frame_line(&mut reader, MAX_FRAME_BYTES)
        .await
        .expect("exact MAX_FRAME_BYTES payload written by write_frame must be accepted")
        .expect("expected first frame");
    assert_eq!(line1.len(), MAX_FRAME_BYTES);
    let decoded1: String = serde_json::from_str(&line1).unwrap();
    assert_eq!(decoded1, exact_str);

    let line2 = read_frame_line(&mut reader, MAX_FRAME_BYTES)
        .await
        .expect("second frame after exact boundary frame must parse cleanly")
        .expect("expected second frame");
    assert_eq!(line2, "\"ok\"");
    assert_eq!(
        read_frame_line(&mut reader, MAX_FRAME_BYTES).await.unwrap(),
        None
    );
    writer.await.unwrap();

    // MAX_FRAME_BYTES + 1 must be rejected by both write_frame and read_frame_line.
    let over_str = "y".repeat(MAX_FRAME_BYTES - 1);
    assert_eq!(
        serde_json::to_vec(&over_str).unwrap().len(),
        MAX_FRAME_BYTES + 1
    );
    let mut sink = Vec::new();
    let write_err = write_frame(&mut sink, &over_str).await.unwrap_err();
    assert_eq!(write_err.kind(), std::io::ErrorKind::InvalidData);

    let mut raw_over = vec![b'z'; MAX_FRAME_BYTES + 1];
    raw_over.push(b'\n');
    let mut over_reader = BufReader::new(&raw_over[..]);
    let read_err = read_frame_line(&mut over_reader, MAX_FRAME_BYTES)
        .await
        .unwrap_err();
    assert_eq!(read_err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn event_spool_budgeted_replay_caps_batch_and_returns_at_least_one_event() {
    let mut spool = EventSpool::new(32, 1024 * 1024);
    let e1 = spool.push(
        EventKind::StructuredFrame {
            stream: "s".into(),
            payload: json!("a".repeat(500)),
        },
        1,
    );
    let e2 = spool.push(
        EventKind::StructuredFrame {
            stream: "s".into(),
            payload: json!("b".repeat(500)),
        },
        2,
    );
    // Budget smaller than a single event: must still return at least 1 event and set truncated=true
    // because e2 could not fit.
    let r1 = spool.replay_from_budgeted(0, 32, 100);
    assert_eq!(r1.events.len(), 1);
    assert_eq!(r1.events[0].seq, e1.seq);
    assert_eq!(r1.next_seq, e1.seq);
    assert!(r1.truncated);

    // Next batch returns the final event cleanly with truncated=false.
    let r2 = spool.replay_from_budgeted(r1.next_seq, 32, 100);
    assert_eq!(r2.events.len(), 1);
    assert_eq!(r2.events[0].seq, e2.seq);
    assert_eq!(r2.next_seq, e2.seq);
    assert!(!r2.truncated);
}
