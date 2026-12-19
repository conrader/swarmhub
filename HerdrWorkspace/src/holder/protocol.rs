//! Wire protocol, N/N-1 version negotiation, structured errors, and bounded NDJSON framing
//! for the upgrade-surviving session holder.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt, io,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

/// Oldest protocol version accepted by this holder (N-1).
pub(crate) const PROTOCOL_MIN: u32 = 1;
/// Current protocol version spoken by this holder (N).
pub(crate) const PROTOCOL_CURRENT: u32 = 2;

/// Hard upper bound on a single NDJSON wire frame (1 MiB).
pub(crate) const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Hard upper bound on a single `session.input` write payload (256 KiB).
pub(crate) const MAX_INPUT_BYTES: usize = 256 * 1024;

pub(crate) const DEFAULT_PTY_RING_BYTES: usize = 256 * 1024;
pub(crate) const MIN_PTY_RING_BYTES: usize = 16;
pub(crate) const MAX_PTY_RING_BYTES: usize = 4 * 1024 * 1024;

pub(crate) const DEFAULT_SPOOL_EVENTS: usize = 4096;
pub(crate) const MIN_SPOOL_EVENTS: usize = 1;
pub(crate) const MAX_SPOOL_EVENTS: usize = 32_768;

pub(crate) const DEFAULT_SPOOL_BYTES: usize = 512 * 1024;
pub(crate) const MIN_SPOOL_BYTES: usize = 256;
pub(crate) const MAX_SPOOL_BYTES: usize = 4 * 1024 * 1024;

pub(crate) const DEFAULT_PTY_READ_MAX_BYTES: usize = 64 * 1024;
pub(crate) const MAX_PTY_READ_BYTES: usize = 512 * 1024;
pub(crate) const DEFAULT_REPLAY_LIMIT: usize = 256;
pub(crate) const MAX_REPLAY_LIMIT: usize = 4096;
/// Conservative serialized byte budget for a single `session.replay_events` response batch,
/// leaving generous headroom below `MAX_FRAME_BYTES` (1 MiB) for the JSON-RPC envelope.
pub(crate) const MAX_REPLAY_RESPONSE_BYTES: usize = 768 * 1024;

/// Supported protocol range advertised by a holder server or client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProtocolRange {
    pub min: u32,
    pub max: u32,
}

impl Default for ProtocolRange {
    fn default() -> Self {
        Self {
            min: PROTOCOL_MIN,
            max: PROTOCOL_CURRENT,
        }
    }
}

/// Negotiate the highest mutually supported protocol version between client and server
/// (`N` / `N-1` bidirectional compatibility).
pub(crate) fn negotiate_protocol(
    client: ProtocolRange,
    server: ProtocolRange,
) -> Result<u32, RpcError> {
    if client.min == 0 || client.min > client.max {
        return Err(RpcError::invalid_params(format!(
            "invalid client protocol range {}..={}",
            client.min, client.max
        )));
    }
    if server.min == 0 || server.min > server.max {
        return Err(RpcError::internal(format!(
            "invalid server protocol range {}..={}",
            server.min, server.max
        )));
    }
    let low = client.min.max(server.min);
    let high = client.max.min(server.max);
    if low <= high {
        Ok(high)
    } else {
        Err(RpcError::incompatible_protocol(client, server))
    }
}

/// Validate a launch key: non-empty, <= 128 bytes, safe ASCII identifier characters.
pub(crate) fn valid_launch_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RpcError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

impl RpcError {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    pub(crate) fn with_details(
        code: impl Into<String>,
        message: impl Into<String>,
        details: Value,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: Some(details),
        }
    }

    pub(crate) fn incompatible_protocol(client: ProtocolRange, server: ProtocolRange) -> Self {
        Self::with_details(
            "incompatible_protocol",
            format!(
                "holder protocol mismatch: client supports {}..={}, server supports {}..={}",
                client.min, client.max, server.min, server.max
            ),
            json!({
                "client_min": client.min,
                "client_max": client.max,
                "server_min": server.min,
                "server_max": server.max,
            }),
        )
    }

    pub(crate) fn handshake_required() -> Self {
        Self::new("handshake_required", "must complete hello handshake first")
    }

    pub(crate) fn stale_writer_epoch(provided: Option<u64>, current: u64) -> Self {
        Self::with_details(
            "stale_writer_epoch",
            format!(
                "writer epoch {:?} is fenced by active epoch {}",
                provided, current
            ),
            json!({
                "provided_epoch": provided,
                "current_epoch": current,
            }),
        )
    }

    pub(crate) fn invalid_capability() -> Self {
        Self::new("invalid_capability", "missing or invalid session capability token")
    }

    pub(crate) fn invalid_params(msg: impl Into<String>) -> Self {
        Self::new("invalid_params", msg)
    }

    pub(crate) fn session_not_found(session_id: &str) -> Self {
        Self::with_details(
            "session_not_found",
            format!("session '{session_id}' not found"),
            json!({ "session_id": session_id }),
        )
    }

    pub(crate) fn session_exited(session_id: &str) -> Self {
        Self::with_details(
            "session_exited",
            format!("session '{session_id}' has already exited"),
            json!({ "session_id": session_id }),
        )
    }

    pub(crate) fn session_running(session_id: &str) -> Self {
        Self::with_details(
            "session_running",
            format!("session '{session_id}' is still running; pass force=true to kill and reap"),
            json!({ "session_id": session_id }),
        )
    }

    pub(crate) fn unsupported_mode(msg: impl Into<String>) -> Self {
        Self::new("unsupported_mode", msg)
    }

    pub(crate) fn unknown_method(method: &str) -> Self {
        Self::new("unknown_method", format!("unknown method '{method}'"))
    }

    pub(crate) fn spawn_failed(msg: impl Into<String>) -> Self {
        Self::new("spawn_failed", msg)
    }

    pub(crate) fn io_error(msg: impl Into<String>) -> Self {
        Self::new("io_error", msg)
    }

    pub(crate) fn internal(msg: impl Into<String>) -> Self {
        Self::new("internal_error", msg)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RpcRequest {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RpcResponse {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    pub(crate) fn ok(id: u64, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub(crate) fn err(id: u64, error: RpcError) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(error),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct HelloRequest {
    pub protocol_min: u32,
    pub protocol_max: u32,
    #[serde(default)]
    pub client_name: Option<String>,
    /// Monotonic writer epoch owned by the workspace daemon.
    /// `None` opens a read-only observer connection.
    #[serde(default)]
    pub writer_epoch: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HelloResponse {
    pub holder_id: String,
    pub holder_pid: u32,
    pub holder_version: String,
    pub protocol_version: u32,
    pub protocol_min: u32,
    pub protocol_max: u32,
    pub writer_epoch: u64,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum SessionMode {
    Pty { cols: u16, rows: u16 },
    Pipe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SessionState {
    Running,
    Exited,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PtyCursorInfo {
    pub start_offset: u64,
    pub end_offset: u64,
    pub dropped_bytes: u64,
    pub capacity_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EventCursorInfo {
    pub earliest_seq: u64,
    pub latest_seq: u64,
    pub dropped_events: u64,
    pub capacity_events: usize,
    pub capacity_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionInfo {
    pub session_id: String,
    pub launch_key: String,
    pub mode: SessionMode,
    pub state: SessionState,
    pub pid: u32,
    pub pgid: u32,
    pub created_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exited_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_signal: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pty_cursor: Option<PtyCursorInfo>,
    pub event_cursor: EventCursorInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SpawnRequest {
    pub launch_key: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub clear_env: bool,
    pub mode: SessionMode,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub pty_ring_bytes: Option<usize>,
    #[serde(default)]
    pub spool_max_events: Option<usize>,
    #[serde(default)]
    pub spool_max_bytes: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SpawnResponse {
    pub session: SessionInfo,
    pub already_existed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ListResponse {
    pub holder_id: String,
    pub writer_epoch: u64,
    pub sessions: Vec<SessionInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct GetRequest {
    pub session_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StatusResponse {
    pub holder_id: String,
    pub holder_pid: u32,
    pub protocol_min: u32,
    pub protocol_max: u32,
    pub writer_epoch: u64,
    pub uptime_ms: u64,
    pub total_sessions: usize,
    pub running_sessions: usize,
    pub exited_sessions: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ReadPtyRequest {
    pub session_id: String,
    #[serde(default)]
    pub cursor: u64,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReadPtyResponse {
    pub session_id: String,
    pub data_b64: String,
    pub start_offset: u64,
    pub next_cursor: u64,
    pub end_offset: u64,
    pub gap_bytes: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum EventKind {
    Spawned {
        launch_key: String,
        pid: u32,
        pgid: u32,
        mode: SessionMode,
    },
    PipeOutput {
        stream: String,
        data_b64: String,
    },
    StructuredFrame {
        stream: String,
        payload: Value,
    },
    Resized {
        cols: u16,
        rows: u16,
    },
    Signaled {
        signal: String,
        target_pid: i32,
    },
    Exited {
        exit_code: Option<i32>,
        exit_signal: Option<i32>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SpooledEvent {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub kind: EventKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ReplayEventsRequest {
    pub session_id: String,
    #[serde(default)]
    pub after_seq: u64,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReplayEventsResponse {
    pub session_id: String,
    pub events: Vec<SpooledEvent>,
    pub next_seq: u64,
    pub earliest_seq: u64,
    pub latest_seq: u64,
    pub gap_events: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SendInputRequest {
    pub session_id: String,
    pub capability: String,
    pub data_b64: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SendInputResponse {
    pub bytes_written: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ResizeRequest {
    pub session_id: String,
    pub capability: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ResizeResponse {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SignalRequest {
    pub session_id: String,
    pub capability: String,
    pub signal: String,
    #[serde(default)]
    pub process_group: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SignalResponse {
    pub delivered_signal: String,
    pub target_pid: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ReapRequest {
    pub session_id: String,
    pub capability: String,
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReapResponse {
    pub session_id: String,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PushEventRequest {
    pub session_id: String,
    pub capability: String,
    pub stream: String,
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PushEventResponse {
    pub seq: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AttachRequest {
    pub session_id: String,
    #[serde(default)]
    pub capability: Option<String>,
    #[serde(default)]
    pub observe: bool,
    #[serde(default)]
    pub from_pty_cursor: Option<u64>,
    #[serde(default)]
    pub after_event_seq: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AttachResponse {
    pub session: SessionInfo,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub(crate) enum ServerStreamFrame {
    PtyGap {
        requested_cursor: u64,
        resumed_offset: u64,
        gap_bytes: u64,
    },
    PtyData {
        offset: u64,
        next_cursor: u64,
        data_b64: String,
    },
    EventGap {
        requested_after_seq: u64,
        resumed_seq: u64,
        gap_events: u64,
    },
    Event {
        event: SpooledEvent,
    },
    ReplayComplete {
        pty_cursor: Option<u64>,
        event_seq: u64,
    },
    Detached {
        reason: String,
    },
    Error {
        error: RpcError,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub(crate) enum ClientStreamFrame {
    Input {
        data_b64: String,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Signal {
        signal: String,
        #[serde(default)]
        process_group: Option<bool>,
    },
    Detach,
}

/// Read one newline-delimited frame without allocating past `max_bytes` of payload.
/// Returns `Ok(None)` on clean EOF before any bytes are read.
pub(crate) async fn read_frame_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    // Allow up to 2 extra bytes for the trailing `\n` (or `\r\n`) delimiter so a payload
    // of exact length `max_bytes` written by `write_frame` is always accepted.
    let limit = max_bytes.saturating_add(2) as u64;
    let mut limited = reader.take(limit);
    let n = limited.read_until(b'\n', &mut buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    }
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame exceeds {max_bytes} bytes"),
        ));
    }
    let text = String::from_utf8(buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame is not valid UTF-8"))?;
    Ok(Some(text))
}

/// Serialize `value` as one NDJSON frame and flush immediately.
pub(crate) async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("outgoing frame exceeds {MAX_FRAME_BYTES} bytes"),
        ));
    }
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}
