//! Upgrade-surviving session holder server loop, RPC router, epoch fencing,
//! and lossless attach streaming.

use super::{
    auth::{constant_time_eq, current_uid, generate_token, verify_peer_uid},
    process::ManagedSession,
    protocol::{
        AttachRequest, AttachResponse, ClientStreamFrame, DEFAULT_PTY_READ_MAX_BYTES,
        DEFAULT_REPLAY_LIMIT, GetRequest, HelloRequest, HelloResponse, ListResponse,
        MAX_FRAME_BYTES, MAX_INPUT_BYTES, MAX_PTY_READ_BYTES, MAX_REPLAY_LIMIT,
        MAX_REPLAY_RESPONSE_BYTES, ProtocolRange,
        PushEventRequest, PushEventResponse, ReadPtyRequest, ReadPtyResponse, ReapRequest,
        ReapResponse, ReplayEventsRequest, ReplayEventsResponse, ResizeRequest, ResizeResponse,
        RpcError, RpcRequest, RpcResponse, SendInputRequest, SendInputResponse, ServerStreamFrame,
        SessionMode, SessionState, SignalRequest, SignalResponse, SpawnRequest, SpawnResponse,
        StatusResponse, negotiate_protocol, read_frame_line, valid_launch_key, write_frame,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::BufReader,
    net::{UnixListener, UnixStream},
    sync::{RwLock, watch},
};

const FORCE_REAP_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub(crate) struct HolderConfig {
    pub protocol: ProtocolRange,
    pub expected_uid: u32,
}

impl Default for HolderConfig {
    fn default() -> Self {
        Self {
            protocol: ProtocolRange::default(),
            expected_uid: current_uid(),
        }
    }
}

struct HolderState {
    writer_epoch: u64,
    sessions: HashMap<String, Arc<ManagedSession>>,
    by_launch_key: HashMap<String, String>,
}

/// Core session holder server state. Safe to share across client connection tasks.
pub(crate) struct HolderServer {
    holder_id: String,
    started_at: Instant,
    config: HolderConfig,
    state: RwLock<HolderState>,
}

impl HolderServer {
    pub(crate) fn new(config: HolderConfig) -> io::Result<Arc<Self>> {
        let token = generate_token()?;
        Ok(Arc::new(Self {
            holder_id: format!("hld_{}", &token[..16]),
            started_at: Instant::now(),
            config,
            state: RwLock::new(HolderState {
                writer_epoch: 0,
                sessions: HashMap::new(),
                by_launch_key: HashMap::new(),
            }),
        }))
    }

    pub(crate) fn holder_id(&self) -> &str {
        &self.holder_id
    }

    /// Run the Unix domain socket accept loop until `shutdown` signals `true`.
    /// Rejects any connection whose peer UID does not match `config.expected_uid`.
    pub(crate) async fn serve(
        self: Arc<Self>,
        listener: UnixListener,
        mut shutdown: watch::Receiver<bool>,
    ) -> io::Result<()> {
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    let (stream, _) = match accept_res {
                        Ok(pair) => pair,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(err) => return Err(err),
                    };
                    if verify_peer_uid(&stream, self.config.expected_uid).is_err() {
                        // Drop immediately without reading or writing any bytes.
                        drop(stream);
                        continue;
                    }
                    let server = Arc::clone(&self);
                    tokio::spawn(async move {
                        let _ = server.handle_connection(stream).await;
                    });
                }
            }
        }
        Ok(())
    }

    async fn is_active_writer(&self, conn_epoch: Option<u64>) -> Result<u64, RpcError> {
        let current = self.state.read().await.writer_epoch;
        match conn_epoch {
            Some(epoch) if epoch > 0 && epoch == current => Ok(epoch),
            other => Err(RpcError::stale_writer_epoch(other, current)),
        }
    }

    async fn lookup_session(&self, session_id: &str) -> Result<Arc<ManagedSession>, RpcError> {
        self.state
            .read()
            .await
            .sessions
            .get(session_id)
            .cloned()
            .ok_or_else(|| RpcError::session_not_found(session_id))
    }

    async fn handle_connection(self: Arc<Self>, stream: UnixStream) -> io::Result<()> {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut negotiated_version: Option<u32> = None;
        let mut conn_writer_epoch: Option<u64> = None;

        while let Some(line) = read_frame_line(&mut reader, MAX_FRAME_BYTES).await? {
            if line.trim().is_empty() {
                continue;
            }
            let req: RpcRequest = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    write_frame(
                        &mut write_half,
                        &RpcResponse::err(0, RpcError::invalid_params(format!("invalid JSON request: {e}"))),
                    )
                    .await?;
                    continue;
                }
            };

            if req.method == "hello" {
                let parsed: Result<HelloRequest, _> = serde_json::from_value(req.params);
                match parsed {
                    Err(e) => {
                        write_frame(
                            &mut write_half,
                            &RpcResponse::err(req.id, RpcError::invalid_params(e.to_string())),
                        )
                        .await?;
                        return Ok(());
                    }
                    Ok(hello) => {
                        let client_range = ProtocolRange {
                            min: hello.protocol_min,
                            max: hello.protocol_max,
                        };
                        let version = match negotiate_protocol(client_range, self.config.protocol) {
                            Ok(v) => v,
                            Err(err) => {
                                write_frame(&mut write_half, &RpcResponse::err(req.id, err)).await?;
                                return Ok(());
                            }
                        };
                        let epoch_result: Result<u64, RpcError> = {
                            let mut st = self.state.write().await;
                            if let Some(requested_epoch) = hello.writer_epoch {
                                if requested_epoch == 0 {
                                    Err(RpcError::invalid_params("writer_epoch must be >= 1"))
                                } else if requested_epoch < st.writer_epoch {
                                    Err(RpcError::stale_writer_epoch(
                                        Some(requested_epoch),
                                        st.writer_epoch,
                                    ))
                                } else {
                                    st.writer_epoch = requested_epoch;
                                    conn_writer_epoch = Some(requested_epoch);
                                    Ok(st.writer_epoch)
                                }
                            } else {
                                conn_writer_epoch = None;
                                Ok(st.writer_epoch)
                            }
                        };
                        let active_epoch = match epoch_result {
                            Ok(epoch) => epoch,
                            Err(err) => {
                                write_frame(&mut write_half, &RpcResponse::err(req.id, err))
                                    .await?;
                                return Ok(());
                            }
                        };
                        negotiated_version = Some(version);
                        let resp = HelloResponse {
                            holder_id: self.holder_id.clone(),
                            holder_pid: std::process::id(),
                            holder_version: env!("CARGO_PKG_VERSION").into(),
                            protocol_version: version,
                            protocol_min: self.config.protocol.min,
                            protocol_max: self.config.protocol.max,
                            writer_epoch: active_epoch,
                            capabilities: vec![
                                "pty".into(),
                                "pipe".into(),
                                "pty_ring_cursor".into(),
                                "event_spool_cursor".into(),
                                "writer_epoch_fence".into(),
                                "launch_capability".into(),
                                "graceful_detach".into(),
                            ],
                        };
                        write_frame(
                            &mut write_half,
                            &RpcResponse::ok(req.id, serde_json::to_value(resp).unwrap_or(Value::Null)),
                        )
                        .await?;
                    }
                }
                continue;
            }

            if negotiated_version.is_none() {
                write_frame(
                    &mut write_half,
                    &RpcResponse::err(req.id, RpcError::handshake_required()),
                )
                .await?;
                continue;
            }

            if req.method == "detach" {
                write_frame(&mut write_half, &RpcResponse::ok(req.id, json!({ "detached": true }))).await?;
                return Ok(());
            }

            if req.method == "session.attach" {
                let attach_req: AttachRequest = match parse_params(req.params) {
                    Ok(r) => r,
                    Err(err) => {
                        write_frame(&mut write_half, &RpcResponse::err(req.id, err)).await?;
                        continue;
                    }
                };
                match self
                    .prepare_attach(&attach_req, conn_writer_epoch)
                    .await
                {
                    Err(err) => {
                        write_frame(&mut write_half, &RpcResponse::err(req.id, err)).await?;
                        continue;
                    }
                    Ok((session, include_cap)) => {
                        let initial = AttachResponse {
                            session: session.info(include_cap),
                        };
                        write_frame(
                            &mut write_half,
                            &RpcResponse::ok(req.id, serde_json::to_value(initial).unwrap_or(Value::Null)),
                        )
                        .await?;
                        return self
                            .run_attach_stream(
                                session,
                                attach_req,
                                conn_writer_epoch,
                                reader,
                                &mut write_half,
                            )
                            .await;
                    }
                }
            }

            let response = match self
                .dispatch_rpc(&req.method, req.params, conn_writer_epoch)
                .await
            {
                Ok(val) => RpcResponse::ok(req.id, val),
                Err(err) => RpcResponse::err(req.id, err),
            };
            write_frame(&mut write_half, &response).await?;
        }
        // Clean EOF / parent disconnect: leave all child sessions completely untouched.
        Ok(())
    }

    async fn dispatch_rpc(
        &self,
        method: &str,
        params: Value,
        conn_writer_epoch: Option<u64>,
    ) -> Result<Value, RpcError> {
        match method {
            "status" => {
                let st = self.state.read().await;
                let total = st.sessions.len();
                let running = st
                    .sessions
                    .values()
                    .filter(|s| s.state() == SessionState::Running)
                    .count();
                let resp = StatusResponse {
                    holder_id: self.holder_id.clone(),
                    holder_pid: std::process::id(),
                    protocol_min: self.config.protocol.min,
                    protocol_max: self.config.protocol.max,
                    writer_epoch: st.writer_epoch,
                    uptime_ms: self.started_at.elapsed().as_millis() as u64,
                    total_sessions: total,
                    running_sessions: running,
                    exited_sessions: total.saturating_sub(running),
                };
                Ok(serde_json::to_value(resp).unwrap_or(Value::Null))
            }
            "session.spawn" => {
                self.is_active_writer(conn_writer_epoch).await?;
                let req: SpawnRequest = parse_params(params)?;
                if !valid_launch_key(&req.launch_key) {
                    return Err(RpcError::invalid_params(
                        "launch_key must be 1..=128 ASCII chars in [A-Za-z0-9._:-]",
                    ));
                }
                // Check spawn-once idempotency under read lock first.
                {
                    let st = self.state.read().await;
                    if let Some(existing_id) = st.by_launch_key.get(&req.launch_key)
                        && let Some(existing) = st.sessions.get(existing_id)
                    {
                        let resp = SpawnResponse {
                            session: existing.info(true),
                            already_existed: true,
                        };
                        return Ok(serde_json::to_value(resp).unwrap_or(Value::Null));
                    }
                }
                // Hold write lock across lookup+spawn-register to guarantee strict spawn-once
                // even under concurrent callers with the same launch_key.
                let mut st = self.state.write().await;
                if let Some(existing_id) = st.by_launch_key.get(&req.launch_key)
                    && let Some(existing) = st.sessions.get(existing_id)
                {
                    let resp = SpawnResponse {
                        session: existing.info(true),
                        already_existed: true,
                    };
                    return Ok(serde_json::to_value(resp).unwrap_or(Value::Null));
                }
                let session = ManagedSession::spawn(&req)?;
                let info = session.info(true);
                st.by_launch_key
                    .insert(session.launch_key.clone(), session.session_id.clone());
                st.sessions.insert(session.session_id.clone(), session);
                let resp = SpawnResponse {
                    session: info,
                    already_existed: false,
                };
                Ok(serde_json::to_value(resp).unwrap_or(Value::Null))
            }
            "session.list" => {
                let st = self.state.read().await;
                let include_cap = conn_writer_epoch.is_some_and(|e| e > 0 && e == st.writer_epoch);
                let mut sessions: Vec<_> = st
                    .sessions
                    .values()
                    .map(|s| s.info(include_cap))
                    .collect();
                sessions.sort_by(|a, b| {
                    a.created_ms
                        .cmp(&b.created_ms)
                        .then_with(|| a.session_id.cmp(&b.session_id))
                });
                let resp = ListResponse {
                    holder_id: self.holder_id.clone(),
                    writer_epoch: st.writer_epoch,
                    sessions,
                };
                Ok(serde_json::to_value(resp).unwrap_or(Value::Null))
            }
            "session.get" => {
                let req: GetRequest = parse_params(params)?;
                let st = self.state.read().await;
                let include_cap = conn_writer_epoch.is_some_and(|e| e > 0 && e == st.writer_epoch);
                let session = st
                    .sessions
                    .get(&req.session_id)
                    .ok_or_else(|| RpcError::session_not_found(&req.session_id))?;
                Ok(serde_json::to_value(session.info(include_cap)).unwrap_or(Value::Null))
            }
            "session.read_pty" => {
                let req: ReadPtyRequest = parse_params(params)?;
                let session = self.lookup_session(&req.session_id).await?;
                let max_bytes = req
                    .max_bytes
                    .unwrap_or(DEFAULT_PTY_READ_MAX_BYTES)
                    .clamp(1, MAX_PTY_READ_BYTES);
                let slice = session.read_pty(req.cursor, max_bytes)?;
                let resp = ReadPtyResponse {
                    session_id: req.session_id,
                    data_b64: STANDARD.encode(&slice.data),
                    start_offset: slice.start_offset,
                    next_cursor: slice.next_cursor,
                    end_offset: slice.end_offset,
                    gap_bytes: slice.gap_bytes,
                    truncated: slice.truncated,
                };
                Ok(serde_json::to_value(resp).unwrap_or(Value::Null))
            }
            "session.replay_events" => {
                let req: ReplayEventsRequest = parse_params(params)?;
                let session = self.lookup_session(&req.session_id).await?;
                let limit = req
                    .limit
                    .unwrap_or(DEFAULT_REPLAY_LIMIT)
                    .clamp(1, MAX_REPLAY_LIMIT);
                let replay = session.replay_events_budgeted(
                    req.after_seq,
                    limit,
                    MAX_REPLAY_RESPONSE_BYTES,
                );
                let resp = ReplayEventsResponse {
                    session_id: req.session_id,
                    events: replay.events,
                    next_seq: replay.next_seq,
                    earliest_seq: replay.earliest_seq,
                    latest_seq: replay.latest_seq,
                    gap_events: replay.gap_events,
                    truncated: replay.truncated,
                };
                let value = serde_json::to_value(&resp).unwrap_or(Value::Null);
                let encoded_len = serde_json::to_vec(&value).map_or(usize::MAX, |v| v.len());
                // Leave headroom for the JSON-RPC response envelope so `write_frame` never drops the socket.
                if encoded_len > MAX_FRAME_BYTES.saturating_sub(512) {
                    return Err(RpcError::internal(format!(
                        "single replayed event exceeds maximum frame size ({MAX_FRAME_BYTES} bytes)"
                    )));
                }
                Ok(value)
            }
            "session.input" => {
                self.is_active_writer(conn_writer_epoch).await?;
                let req: SendInputRequest = parse_params(params)?;
                let session = self.lookup_session(&req.session_id).await?;
                verify_capability(&session, &req.capability)?;
                let bytes = STANDARD
                    .decode(&req.data_b64)
                    .map_err(|e| RpcError::invalid_params(format!("invalid base64 input: {e}")))?;
                if bytes.len() > MAX_INPUT_BYTES {
                    return Err(RpcError::invalid_params(format!(
                        "input payload exceeds {MAX_INPUT_BYTES} bytes"
                    )));
                }
                let written = session.send_input(&bytes).await?;
                Ok(serde_json::to_value(SendInputResponse {
                    bytes_written: written,
                })
                .unwrap_or(Value::Null))
            }
            "session.resize" => {
                self.is_active_writer(conn_writer_epoch).await?;
                let req: ResizeRequest = parse_params(params)?;
                let session = self.lookup_session(&req.session_id).await?;
                verify_capability(&session, &req.capability)?;
                session.resize(req.cols, req.rows)?;
                Ok(serde_json::to_value(ResizeResponse {
                    cols: req.cols,
                    rows: req.rows,
                })
                .unwrap_or(Value::Null))
            }
            "session.signal" => {
                self.is_active_writer(conn_writer_epoch).await?;
                let req: SignalRequest = parse_params(params)?;
                let session = self.lookup_session(&req.session_id).await?;
                verify_capability(&session, &req.capability)?;
                let (delivered_signal, target_pid) = session
                    .signal(&req.signal, req.process_group.unwrap_or(true))
                    .await?;
                Ok(serde_json::to_value(SignalResponse {
                    delivered_signal: delivered_signal.into(),
                    target_pid,
                })
                .unwrap_or(Value::Null))
            }
            "session.push_event" => {
                self.is_active_writer(conn_writer_epoch).await?;
                let req: PushEventRequest = parse_params(params)?;
                if req.stream.trim().is_empty() {
                    return Err(RpcError::invalid_params("stream must be non-empty"));
                }
                let session = self.lookup_session(&req.session_id).await?;
                verify_capability(&session, &req.capability)?;
                let seq = session.push_structured_event(req.stream, req.payload);
                Ok(serde_json::to_value(PushEventResponse { seq }).unwrap_or(Value::Null))
            }
            "session.reap" => {
                self.is_active_writer(conn_writer_epoch).await?;
                let req: ReapRequest = parse_params(params)?;
                let session = self.lookup_session(&req.session_id).await?;
                verify_capability(&session, &req.capability)?;
                if session.state() == SessionState::Running {
                    if !req.force {
                        return Err(RpcError::session_running(&req.session_id));
                    }
                    let _ = session.signal("SIGKILL", true).await;
                    let exited = session.wait_exited(FORCE_REAP_WAIT).await;
                    if !exited {
                        return Err(RpcError::io_error(
                            "timed out waiting for forced-killed child to exit",
                        ));
                    }
                }
                let (exit_code, exit_signal) = session.exit_status();
                let mut st = self.state.write().await;
                st.sessions.remove(&req.session_id);
                if st
                    .by_launch_key
                    .get(&session.launch_key)
                    .is_some_and(|id| id == &req.session_id)
                {
                    st.by_launch_key.remove(&session.launch_key);
                }
                Ok(serde_json::to_value(ReapResponse {
                    session_id: req.session_id,
                    exit_code,
                    exit_signal,
                })
                .unwrap_or(Value::Null))
            }
            other => Err(RpcError::unknown_method(other)),
        }
    }

    async fn prepare_attach(
        &self,
        req: &AttachRequest,
        conn_writer_epoch: Option<u64>,
    ) -> Result<(Arc<ManagedSession>, bool), RpcError> {
        let session = self.lookup_session(&req.session_id).await?;
        let is_writer = self.is_active_writer(conn_writer_epoch).await.is_ok();
        if !req.observe {
            // Never expose raw RPC stdin pipes as an interactive terminal.
            if matches!(session.mode, SessionMode::Pipe) {
                return Err(RpcError::unsupported_mode(
                    "pipe sessions cannot be attached interactively; use observe=true or session.input",
                ));
            }
            self.is_active_writer(conn_writer_epoch).await?;
            let cap = req
                .capability
                .as_deref()
                .ok_or_else(RpcError::invalid_capability)?;
            verify_capability(&session, cap)?;
        }
        Ok((session, is_writer))
    }

    async fn run_attach_stream(
        self: Arc<Self>,
        session: Arc<ManagedSession>,
        req: AttachRequest,
        conn_writer_epoch: Option<u64>,
        mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
        writer: &mut tokio::net::unix::OwnedWriteHalf,
    ) -> io::Result<()> {
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        // Subscribe BEFORE snapshotting so zero bytes/events are lost between replay and live mode.
        let mut pty_rx = session.subscribe_pty();
        let mut event_rx = session.subscribe_events();

        // Spawn a dedicated reader task so `read_frame_line` is never cancelled mid-frame
        // by `tokio::select!` wakeups from PTY/event notifications.
        let (client_tx, mut client_rx) = tokio::sync::mpsc::channel::<io::Result<String>>(64);
        let _reader_guard = AbortOnDrop(tokio::spawn(async move {
            loop {
                match read_frame_line(&mut reader, MAX_FRAME_BYTES).await {
                    Ok(Some(line)) => {
                        if client_tx.send(Ok(line)).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        let _ = client_tx.send(Err(err)).await;
                        break;
                    }
                }
            }
        }));

        let is_pty = matches!(session.mode, SessionMode::Pty { .. });
        let mut pty_cursor: Option<u64> = if is_pty {
            Some(match req.from_pty_cursor {
                Some(c) => c,
                None => session
                    .info(false)
                    .pty_cursor
                    .map_or(0, |c| c.end_offset),
            })
        } else {
            None
        };
        let mut event_cursor: u64 = match req.after_event_seq {
            Some(seq) => seq,
            None => session.info(false).event_cursor.latest_seq,
        };

        // 1. Replay buffered PTY bytes from requested cursor.
        if let Some(mut cursor) = pty_cursor {
            loop {
                let Ok(slice) = session.read_pty(cursor, DEFAULT_PTY_READ_MAX_BYTES) else {
                    break;
                };
                if slice.gap_bytes > 0 {
                    write_frame(
                        writer,
                        &ServerStreamFrame::PtyGap {
                            requested_cursor: cursor,
                            resumed_offset: slice.start_offset,
                            gap_bytes: slice.gap_bytes,
                        },
                    )
                    .await?;
                }
                if slice.data.is_empty() {
                    cursor = slice.next_cursor;
                    break;
                }
                write_frame(
                    writer,
                    &ServerStreamFrame::PtyData {
                        offset: slice.start_offset,
                        next_cursor: slice.next_cursor,
                        data_b64: STANDARD.encode(&slice.data),
                    },
                )
                .await?;
                cursor = slice.next_cursor;
                if cursor >= slice.end_offset {
                    break;
                }
            }
            pty_cursor = Some(cursor);
        }

        // 2. Replay spooled structured events after requested sequence.
        loop {
            let replay = session.replay_events(event_cursor, DEFAULT_REPLAY_LIMIT);
            if replay.gap_events > 0 {
                write_frame(
                    writer,
                    &ServerStreamFrame::EventGap {
                        requested_after_seq: event_cursor,
                        resumed_seq: replay.earliest_seq,
                        gap_events: replay.gap_events,
                    },
                )
                .await?;
            }
            if replay.events.is_empty() {
                event_cursor = replay.next_seq;
                break;
            }
            for event in replay.events {
                event_cursor = event.seq;
                write_frame(writer, &ServerStreamFrame::Event { event }).await?;
            }
            if event_cursor >= replay.latest_seq {
                break;
            }
        }

        write_frame(
            writer,
            &ServerStreamFrame::ReplayComplete {
                pty_cursor,
                event_seq: event_cursor,
            },
        )
        .await?;

        // 3. Live streaming loop: mark watch channels seen BEFORE reading from ring/spool
        // so any update published during read/write triggers the next `changed()` wakeup.
        loop {
            if let Some(cursor) = pty_cursor {
                let latest_pty = *pty_rx.borrow_and_update();
                if latest_pty > cursor {
                    let mut cur = cursor;
                    while let Ok(slice) = session.read_pty(cur, DEFAULT_PTY_READ_MAX_BYTES) {
                        if slice.gap_bytes > 0 {
                            write_frame(
                                writer,
                                &ServerStreamFrame::PtyGap {
                                    requested_cursor: cur,
                                    resumed_offset: slice.start_offset,
                                    gap_bytes: slice.gap_bytes,
                                },
                            )
                            .await?;
                        }
                        if slice.data.is_empty() {
                            cur = slice.next_cursor;
                            break;
                        }
                        write_frame(
                            writer,
                            &ServerStreamFrame::PtyData {
                                offset: slice.start_offset,
                                next_cursor: slice.next_cursor,
                                data_b64: STANDARD.encode(&slice.data),
                            },
                        )
                        .await?;
                        cur = slice.next_cursor;
                        if cur >= slice.end_offset {
                            break;
                        }
                    }
                    pty_cursor = Some(cur);
                }
            }

            let latest_event = *event_rx.borrow_and_update();
            if latest_event > event_cursor {
                loop {
                    let replay = session.replay_events(event_cursor, DEFAULT_REPLAY_LIMIT);
                    if replay.gap_events > 0 {
                        write_frame(
                            writer,
                            &ServerStreamFrame::EventGap {
                                requested_after_seq: event_cursor,
                                resumed_seq: replay.earliest_seq,
                                gap_events: replay.gap_events,
                            },
                        )
                        .await?;
                    }
                    if replay.events.is_empty() {
                        event_cursor = replay.next_seq;
                        break;
                    }
                    for event in replay.events {
                        event_cursor = event.seq;
                        write_frame(writer, &ServerStreamFrame::Event { event }).await?;
                    }
                    if event_cursor >= replay.latest_seq {
                        break;
                    }
                }
            }

            tokio::select! {
                res = pty_rx.changed(), if is_pty => {
                    if res.is_err() {
                        break;
                    }
                }
                res = event_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
                maybe_line = client_rx.recv() => {
                    match maybe_line {
                        None => {
                            // Client dropped connection: child stays alive and untouched.
                            return Ok(());
                        }
                        Some(Err(err)) => return Err(err),
                        Some(Ok(line)) if line.trim().is_empty() => continue,
                        Some(Ok(line)) => {
                            let frame: ClientStreamFrame = match serde_json::from_str(&line) {
                                Ok(f) => f,
                                Err(e) => {
                                    write_frame(writer, &ServerStreamFrame::Error {
                                        error: RpcError::invalid_params(format!("invalid stream frame: {e}")),
                                    }).await?;
                                    continue;
                                }
                            };
                            match frame {
                                ClientStreamFrame::Detach => {
                                    write_frame(writer, &ServerStreamFrame::Detached {
                                        reason: "client_requested".into(),
                                    }).await?;
                                    return Ok(());
                                }
                                ClientStreamFrame::Input { data_b64 } => {
                                    if req.observe {
                                        write_frame(writer, &ServerStreamFrame::Error {
                                            error: RpcError::invalid_capability(),
                                        }).await?;
                                        continue;
                                    }
                                    if let Err(error) = self.is_active_writer(conn_writer_epoch).await {
                                        write_frame(writer, &ServerStreamFrame::Error { error }).await?;
                                        continue;
                                    }
                                    match STANDARD.decode(&data_b64) {
                                        Ok(bytes) if bytes.len() <= MAX_INPUT_BYTES => {
                                            if let Err(error) = session.send_input(&bytes).await {
                                                write_frame(writer, &ServerStreamFrame::Error { error }).await?;
                                            }
                                        }
                                        _ => {
                                            write_frame(writer, &ServerStreamFrame::Error {
                                                error: RpcError::invalid_params("invalid or oversized input payload"),
                                            }).await?;
                                        }
                                    }
                                }
                                ClientStreamFrame::Resize { cols, rows } => {
                                    if req.observe {
                                        write_frame(writer, &ServerStreamFrame::Error {
                                            error: RpcError::invalid_capability(),
                                        }).await?;
                                        continue;
                                    }
                                    if let Err(error) = self.is_active_writer(conn_writer_epoch).await {
                                        write_frame(writer, &ServerStreamFrame::Error { error }).await?;
                                        continue;
                                    }
                                    if let Err(error) = session.resize(cols, rows) {
                                        write_frame(writer, &ServerStreamFrame::Error { error }).await?;
                                    }
                                }
                                ClientStreamFrame::Signal { signal, process_group } => {
                                    if req.observe {
                                        write_frame(writer, &ServerStreamFrame::Error {
                                            error: RpcError::invalid_capability(),
                                        }).await?;
                                        continue;
                                    }
                                    if let Err(error) = self.is_active_writer(conn_writer_epoch).await {
                                        write_frame(writer, &ServerStreamFrame::Error { error }).await?;
                                        continue;
                                    }
                                    if let Err(error) = session.signal(&signal, process_group.unwrap_or(true)).await {
                                        write_frame(writer, &ServerStreamFrame::Error { error }).await?;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn parse_params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))
}

fn verify_capability(session: &ManagedSession, provided: &str) -> Result<(), RpcError> {
    if constant_time_eq(&session.capability, provided) {
        Ok(())
    } else {
        Err(RpcError::invalid_capability())
    }
}
