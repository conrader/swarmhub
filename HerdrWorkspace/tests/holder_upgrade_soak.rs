//! 20-Upgrade / 5-Rollback Integration Soak Harness for the Upgrade-Surviving
//! Session Holder (`swarmhub-herdr holder run --socket <tmp>`).
//!
//! Spawns one persistent real `swarmhub-herdr holder run` daemon with mixed live
//! PTY + Pipe child sessions continuously producing numbered output/events, then:
//!   1. Runs 20 consecutive simulated parent upgrades (disconnect old client,
//!      connect new client with incremented `writer_epoch`, verify stale old
//!      client is fenced with `stale_writer_epoch`, verify unchanged
//!      `session_id`/`launch_key`/`pid`/`pgid`/`created_ms`, and verify zero
//!      lost buffered PTY bytes and zero lost event sequence numbers).
//!   2. Runs 5 simulated failed-start rollbacks (connect with N-1 protocol
//!      `ProtocolRange { min: 1, max: 1 }` and roll forward with current N
//!      `ProtocolRange { min: 1, max: 2 }`, asserting full session continuity,
//!      zero lost bytes/events, and zero zombie processes on clean reap).

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
};

fn herdr_bin() -> &'static str {
    env!("CARGO_BIN_EXE_swarmhub-herdr")
}

struct WireClient {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
    hello: Value,
}

impl WireClient {
    async fn connect(
        socket: &Path,
        proto_min: u32,
        proto_max: u32,
        name: &str,
        writer_epoch: Option<u64>,
    ) -> Result<Self, String> {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|e| format!("connect failed: {e}"))?;
        let (r, w) = stream.into_split();
        let mut client = Self {
            reader: BufReader::new(r),
            writer: w,
            next_id: 1,
            hello: Value::Null,
        };
        let hello = client
            .call(
                "hello",
                json!({
                    "protocol_min": proto_min,
                    "protocol_max": proto_max,
                    "client_name": name,
                    "writer_epoch": writer_epoch,
                }),
            )
            .await?;
        client.hello = hello;
        Ok(client)
    }

    async fn call_raw(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| e.to_string())?;
        line.push(b'\n');
        self.writer
            .write_all(&line)
            .await
            .map_err(|e| format!("write {method}: {e}"))?;
        self.writer
            .flush()
            .await
            .map_err(|e| format!("flush {method}: {e}"))?;
        let mut resp_line = String::new();
        let n = self
            .reader
            .read_line(&mut resp_line)
            .await
            .map_err(|e| format!("read {method}: {e}"))?;
        if n == 0 {
            return Err(format!("EOF waiting for {method} response"));
        }
        let resp: Value = serde_json::from_str(resp_line.trim())
            .map_err(|e| format!("invalid json for {method}: {e}"))?;
        assert_eq!(resp["id"].as_u64(), Some(id), "response id mismatch");
        Ok(resp)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let resp = self.call_raw(method, params).await?;
        if resp["ok"].as_bool() == Some(true) {
            Ok(resp["result"].clone())
        } else {
            Err(format!("rpc error: {}", resp["error"]))
        }
    }

    async fn detach(mut self) {
        let _ = self.call_raw("detach", json!({})).await;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionIdentity {
    session_id: String,
    launch_key: String,
    pid: u64,
    pgid: u64,
    created_ms: u64,
}

fn identity_of(session: &Value) -> SessionIdentity {
    SessionIdentity {
        session_id: session["session_id"].as_str().unwrap().to_owned(),
        launch_key: session["launch_key"].as_str().unwrap().to_owned(),
        pid: session["pid"].as_u64().unwrap(),
        pgid: session["pgid"].as_u64().unwrap(),
        created_ms: session["created_ms"].as_u64().unwrap(),
    }
}

fn find_session<'a>(list: &'a Value, session_id: &str) -> &'a Value {
    list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session_id"].as_str() == Some(session_id))
        .expect("session missing from holder list")
}

#[tokio::test]
async fn holder_survives_20_upgrades_and_5_rollbacks_without_loss_or_zombies() {
    let tmp = tempfile::Builder::new()
        .prefix("shld-soak-")
        .tempdir_in("/tmp")
        .expect("create short tempdir");
    let socket = tmp.path().join("st").join("holder.sock");

    // 1. Spawn one persistent real `swarmhub-herdr holder run --socket <tmp>` daemon.
    let mut holder_proc = Command::new(herdr_bin())
        .args(["holder", "run", "--socket", socket.to_str().unwrap()])
        .env_remove("HC_SOCKET")
        .env_remove("SWARMHUB_DATA_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn holder daemon");

    let boot_deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() && Instant::now() < boot_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(socket.exists(), "holder socket never appeared");

    // 2. Initial parent (writer_epoch = 1) spawns mixed live PTY + Pipe sessions
    //    that continuously emit numbered lines throughout the soak.
    let mut epoch: u64 = 1;
    let mut active = WireClient::connect(&socket, 1, 2, "parent-v1", Some(epoch))
        .await
        .expect("initial hello");
    assert_eq!(active.hello["protocol_version"], 2);
    assert_eq!(active.hello["writer_epoch"], 1);

    let pty_spawn = active
        .call(
            "session.spawn",
            json!({
                "launch_key": "soak-pty-01",
                "program": "/bin/sh",
                "args": [
                    "-c",
                    "i=1; while [ $i -le 5000 ]; do printf 'PTY_TICK_%05d\\n' $i; i=$((i+1)); sleep 0.02; done"
                ],
                "mode": { "kind": "pty", "cols": 100, "rows": 30 },
                "pty_ring_bytes": 1048576,
                "spool_max_events": 8192,
                "spool_max_bytes": 2097152
            }),
        )
        .await
        .expect("spawn pty session");
    let pty_id = identity_of(&pty_spawn["session"]);
    let mut pty_cap = pty_spawn["session"]["capability"]
        .as_str()
        .unwrap()
        .to_owned();

    let pipe_spawn = active
        .call(
            "session.spawn",
            json!({
                "launch_key": "soak-pipe-01",
                "program": "/bin/sh",
                "args": [
                    "-c",
                    "i=1; while [ $i -le 5000 ]; do printf 'PIPE_TICK_%05d\\n' $i; i=$((i+1)); sleep 0.02; done"
                ],
                "mode": { "kind": "pipe" },
                "spool_max_events": 8192,
                "spool_max_bytes": 2097152
            }),
        )
        .await
        .expect("spawn pipe session");
    let pipe_id = identity_of(&pipe_spawn["session"]);
    let mut pipe_cap = pipe_spawn["session"]["capability"]
        .as_str()
        .unwrap()
        .to_owned();

    // Track lossless cursors across all 20 upgrades + 5 rollback/rollforward cycles.
    let mut pty_cursor: u64 = 0;
    let mut pty_stream_bytes = Vec::<u8>::new();
    let mut pipe_event_seq: u64 = 0;
    let mut pipe_stdout_bytes = Vec::<u8>::new();
    let mut observed_heartbeats: Vec<String> = Vec::new();
    let mut expected_heartbeats: Vec<String> = Vec::new();

    // Helper closure to drain both rings/spools losslessly and verify strict continuity.
    async fn drain_and_verify(
        client: &mut WireClient,
        pty_id: &SessionIdentity,
        pipe_id: &SessionIdentity,
        pty_cursor: &mut u64,
        pty_stream_bytes: &mut Vec<u8>,
        pipe_event_seq: &mut u64,
        pipe_stdout_bytes: &mut Vec<u8>,
        observed_heartbeats: &mut Vec<String>,
    ) {
        // Drain PTY ring from last cursor.
        loop {
            let read = client
                .call(
                    "session.read_pty",
                    json!({
                        "session_id": pty_id.session_id,
                        "cursor": *pty_cursor,
                        "max_bytes": 65536,
                    }),
                )
                .await
                .expect("read_pty");
            assert_eq!(read["gap_bytes"].as_u64(), Some(0), "lost PTY bytes!");
            assert_eq!(read["start_offset"].as_u64(), Some(*pty_cursor));
            let chunk = STANDARD
                .decode(read["data_b64"].as_str().unwrap())
                .expect("decode pty b64");
            pty_stream_bytes.extend_from_slice(&chunk);
            *pty_cursor = read["next_cursor"].as_u64().unwrap();
            if *pty_cursor >= read["end_offset"].as_u64().unwrap() || chunk.is_empty() {
                break;
            }
        }

        // Drain Pipe event spool from last sequence number.
        loop {
            let replay = client
                .call(
                    "session.replay_events",
                    json!({
                        "session_id": pipe_id.session_id,
                        "after_seq": *pipe_event_seq,
                        "limit": 512,
                    }),
                )
                .await
                .expect("replay_events");
            assert_eq!(replay["gap_events"].as_u64(), Some(0), "lost spooled events!");
            let events = replay["events"].as_array().unwrap();
            for ev in events {
                let seq = ev["seq"].as_u64().unwrap();
                assert_eq!(
                    seq,
                    *pipe_event_seq + 1,
                    "event sequence number discontinuity: expected {}, got {seq}",
                    *pipe_event_seq + 1
                );
                *pipe_event_seq = seq;
                match ev["kind"]["type"].as_str() {
                    Some("pipe_output") if ev["kind"]["stream"].as_str() == Some("stdout") => {
                        let raw = STANDARD
                            .decode(ev["kind"]["data_b64"].as_str().unwrap())
                            .unwrap();
                        pipe_stdout_bytes.extend_from_slice(&raw);
                    }
                    Some("structured_frame") if ev["kind"]["stream"].as_str() == Some("soak_hb") => {
                        let tag = ev["kind"]["payload"]["tag"].as_str().unwrap().to_owned();
                        observed_heartbeats.push(tag);
                    }
                    _ => {}
                }
            }
            if *pipe_event_seq >= replay["latest_seq"].as_u64().unwrap() || events.is_empty() {
                break;
            }
        }
    }

    // Let children produce initial output before upgrades start.
    tokio::time::sleep(Duration::from_millis(120)).await;
    drain_and_verify(
        &mut active,
        &pty_id,
        &pipe_id,
        &mut pty_cursor,
        &mut pty_stream_bytes,
        &mut pipe_event_seq,
        &mut pipe_stdout_bytes,
        &mut observed_heartbeats,
    )
    .await;

    // 3. Run 20 consecutive simulated parent upgrades.
    for upgrade in 1..=20u64 {
        epoch += 1;
        let mut next = WireClient::connect(
            &socket,
            1,
            2,
            &format!("parent-upgrade-{upgrade}"),
            Some(epoch),
        )
        .await
        .expect("upgrade parent connect");
        assert_eq!(next.hello["protocol_version"], 2);
        assert_eq!(next.hello["writer_epoch"], epoch);

        // Verify stale old client is fenced with `stale_writer_epoch` on mutating RPC.
        let fenced_resp = active
            .call_raw(
                "session.push_event",
                json!({
                    "session_id": pipe_id.session_id,
                    "capability": pipe_cap,
                    "stream": "stale_write",
                    "payload": { "should_fail": true },
                }),
            )
            .await
            .expect("stale client rpc response");
        assert_eq!(fenced_resp["ok"], false);
        assert_eq!(
            fenced_resp["error"]["code"].as_str(),
            Some("stale_writer_epoch"),
            "old parent was not fenced on upgrade {upgrade}: {fenced_resp}"
        );

        // Disconnect old client cleanly without touching children.
        active.detach().await;
        active = next;

        // Rehydrate sessions & verify unchanged identity + running state.
        let listed = active.call("session.list", json!({})).await.expect("list");
        assert_eq!(listed["sessions"].as_array().unwrap().len(), 2);
        let pty_now = find_session(&listed, &pty_id.session_id);
        let pipe_now = find_session(&listed, &pipe_id.session_id);
        assert_eq!(identity_of(pty_now), pty_id);
        assert_eq!(identity_of(pipe_now), pipe_id);
        assert_eq!(pty_now["state"], "running");
        assert_eq!(pipe_now["state"], "running");
        pty_cap = pty_now["capability"].as_str().unwrap().to_owned();
        pipe_cap = pipe_now["capability"].as_str().unwrap().to_owned();

        // Push a structured heartbeat event on the new parent epoch.
        let tag = format!("upgrade-{upgrade}-epoch-{epoch}");
        active
            .call(
                "session.push_event",
                json!({
                    "session_id": pipe_id.session_id,
                    "capability": pipe_cap,
                    "stream": "soak_hb",
                    "payload": { "tag": tag },
                }),
            )
            .await
            .expect("push upgrade heartbeat");
        expected_heartbeats.push(tag);

        tokio::time::sleep(Duration::from_millis(25)).await;
        drain_and_verify(
            &mut active,
            &pty_id,
            &pipe_id,
            &mut pty_cursor,
            &mut pty_stream_bytes,
            &mut pipe_event_seq,
            &mut pipe_stdout_bytes,
            &mut observed_heartbeats,
        )
        .await;
    }

    // 4. Run 5 simulated failed-start rollbacks (N-1 protocol 1..=1, then roll forward N 1..=2).
    for rb in 1..=5u64 {
        // Rollback to N-1 (`ProtocolRange { min: 1, max: 1 }`).
        epoch += 1;
        let mut n_minus_1 = WireClient::connect(
            &socket,
            1,
            1,
            &format!("parent-rollback-n-1-{rb}"),
            Some(epoch),
        )
        .await
        .expect("N-1 rollback connect");
        assert_eq!(n_minus_1.hello["protocol_version"], 1);
        assert_eq!(n_minus_1.hello["writer_epoch"], epoch);

        // Prior N client is fenced.
        let fenced = active
            .call_raw(
                "session.push_event",
                json!({
                    "session_id": pipe_id.session_id,
                    "capability": pipe_cap,
                    "stream": "stale_write",
                    "payload": { "rb": rb },
                }),
            )
            .await
            .unwrap();
        assert_eq!(fenced["error"]["code"].as_str(), Some("stale_writer_epoch"));
        active.detach().await;
        active = n_minus_1;

        let listed = active.call("session.list", json!({})).await.unwrap();
        assert_eq!(identity_of(find_session(&listed, &pty_id.session_id)), pty_id);
        assert_eq!(identity_of(find_session(&listed, &pipe_id.session_id)), pipe_id);

        let rb_tag = format!("rollback-{rb}-proto1-epoch-{epoch}");
        active
            .call(
                "session.push_event",
                json!({
                    "session_id": pipe_id.session_id,
                    "capability": pipe_cap,
                    "stream": "soak_hb",
                    "payload": { "tag": rb_tag },
                }),
            )
            .await
            .unwrap();
        expected_heartbeats.push(rb_tag);

        tokio::time::sleep(Duration::from_millis(25)).await;
        drain_and_verify(
            &mut active,
            &pty_id,
            &pipe_id,
            &mut pty_cursor,
            &mut pty_stream_bytes,
            &mut pipe_event_seq,
            &mut pipe_stdout_bytes,
            &mut observed_heartbeats,
        )
        .await;

        // Roll forward again to current N (`ProtocolRange { min: 1, max: 2 }`).
        epoch += 1;
        let mut forward = WireClient::connect(
            &socket,
            1,
            2,
            &format!("parent-rollforward-n-{rb}"),
            Some(epoch),
        )
        .await
        .expect("rollforward N connect");
        assert_eq!(forward.hello["protocol_version"], 2);
        assert_eq!(forward.hello["writer_epoch"], epoch);

        let fenced_n1 = active
            .call_raw(
                "session.push_event",
                json!({
                    "session_id": pipe_id.session_id,
                    "capability": pipe_cap,
                    "stream": "stale_write",
                    "payload": { "rf": rb },
                }),
            )
            .await
            .unwrap();
        assert_eq!(fenced_n1["error"]["code"].as_str(), Some("stale_writer_epoch"));
        active.detach().await;
        active = forward;

        let listed = active.call("session.list", json!({})).await.unwrap();
        assert_eq!(identity_of(find_session(&listed, &pty_id.session_id)), pty_id);
        assert_eq!(identity_of(find_session(&listed, &pipe_id.session_id)), pipe_id);

        let rf_tag = format!("rollforward-{rb}-proto2-epoch-{epoch}");
        active
            .call(
                "session.push_event",
                json!({
                    "session_id": pipe_id.session_id,
                    "capability": pipe_cap,
                    "stream": "soak_hb",
                    "payload": { "tag": rf_tag },
                }),
            )
            .await
            .unwrap();
        expected_heartbeats.push(rf_tag);

        tokio::time::sleep(Duration::from_millis(25)).await;
        drain_and_verify(
            &mut active,
            &pty_id,
            &pipe_id,
            &mut pty_cursor,
            &mut pty_stream_bytes,
            &mut pipe_event_seq,
            &mut pipe_stdout_bytes,
            &mut observed_heartbeats,
        )
        .await;
    }

    // 5. Verify zero lost heartbeats and strict sequential child markers across the entire soak.
    assert_eq!(observed_heartbeats, expected_heartbeats);
    assert_eq!(expected_heartbeats.len(), 20 + 5 * 2);

    let pty_text = String::from_utf8_lossy(&pty_stream_bytes);
    let pty_complete = pty_text.rfind('\n').map_or("", |pos| &pty_text[..pos]);
    let pty_ticks: Vec<u64> = pty_complete
        .lines()
        .filter_map(|line| line.trim().strip_prefix("PTY_TICK_"))
        .filter_map(|num| num.parse::<u64>().ok())
        .collect();
    assert!(
        pty_ticks.len() >= 10,
        "expected continuous PTY ticks, got {}",
        pty_ticks.len()
    );
    for (idx, tick) in pty_ticks.iter().enumerate() {
        assert_eq!(
            *tick,
            (idx as u64) + 1,
            "missing/reordered PTY tick at index {idx}: got {tick}"
        );
    }

    let pipe_text = String::from_utf8_lossy(&pipe_stdout_bytes);
    let pipe_complete = pipe_text.rfind('\n').map_or("", |pos| &pipe_text[..pos]);
    let pipe_ticks: Vec<u64> = pipe_complete
        .lines()
        .filter_map(|line| line.trim().strip_prefix("PIPE_TICK_"))
        .filter_map(|num| num.parse::<u64>().ok())
        .collect();
    assert!(
        pipe_ticks.len() >= 10,
        "expected continuous Pipe ticks, got {}",
        pipe_ticks.len()
    );
    for (idx, tick) in pipe_ticks.iter().enumerate() {
        assert_eq!(
            *tick,
            (idx as u64) + 1,
            "missing/reordered Pipe tick at index {idx}: got {tick}"
        );
    }

    // 6. Cleanly reap both sessions and assert zero zombie processes.
    for (sid, cap) in [
        (&pty_id.session_id, &pty_cap),
        (&pipe_id.session_id, &pipe_cap),
    ] {
        active
            .call(
                "session.reap",
                json!({
                    "session_id": sid,
                    "capability": cap,
                    "force": true,
                }),
            )
            .await
            .expect("clean force reap");
    }
    let after_reap = active.call("session.list", json!({})).await.unwrap();
    assert!(after_reap["sessions"].as_array().unwrap().is_empty());
    active.detach().await;

    // Wait briefly and verify both child PIDs are completely gone (ESRCH -> zero zombies).
    tokio::time::sleep(Duration::from_millis(50)).await;
    for pid in [pty_id.pid, pipe_id.pid] {
        // SAFETY: signal 0 only checks process existence.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        assert_eq!(
            rc, -1,
            "child pid {pid} still exists (possible zombie) after reap"
        );
    }

    // 7. Stop holder daemon cleanly with SIGTERM and assert socket cleanup.
    assert_eq!(
        unsafe { libc::kill(holder_proc.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let stop_deadline = Instant::now() + Duration::from_secs(5);
    let exit_status = loop {
        if let Some(st) = holder_proc.try_wait().expect("try_wait holder") {
            break Some(st);
        }
        if Instant::now() >= stop_deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let status = exit_status.expect("holder daemon did not exit on SIGTERM");
    assert!(status.success(), "holder exited abnormally: {status:?}");
    assert!(!socket.exists(), "holder socket was not removed on shutdown");
}
