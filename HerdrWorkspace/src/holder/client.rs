//! Async client for talking to the upgrade-surviving session holder over its
//! 0600 UID-authenticated Unix domain socket.

use super::{
    auth::{current_uid, verify_peer_uid, verify_socket_permissions},
    protocol::{
        AttachRequest, AttachResponse, ClientStreamFrame, GetRequest, HelloRequest, HelloResponse,
        ListResponse, MAX_FRAME_BYTES, ProtocolRange, PushEventRequest, PushEventResponse,
        ReadPtyRequest, ReadPtyResponse, ReapRequest, ReapResponse, ReplayEventsRequest,
        ReplayEventsResponse, ResizeRequest, ResizeResponse, RpcError, RpcRequest, RpcResponse,
        SendInputRequest, SendInputResponse, ServerStreamFrame, SessionInfo, SignalRequest,
        SignalResponse, SpawnRequest, SpawnResponse, StatusResponse, read_frame_line, write_frame,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{fmt, io, path::Path};
use tokio::{
    io::BufReader,
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
};

#[derive(Debug)]
pub(crate) enum ClientError {
    Io(io::Error),
    Rpc(RpcError),
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "holder io error: {e}"),
            Self::Rpc(e) => write!(f, "holder rpc error ({}): {}", e.code, e.message),
            Self::Protocol(msg) => write!(f, "holder protocol error: {msg}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Authenticated control connection to a running `HolderServer`.
pub(crate) struct HolderClient {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
    hello: HelloResponse,
}

impl HolderClient {
    /// Connect using the current default N/N-1 protocol range, verifying socket
    /// 0600 permissions, owner UID, and server peer UID before completing `hello`.
    pub(crate) async fn connect(
        socket_path: &Path,
        client_name: impl Into<String>,
        writer_epoch: Option<u64>,
    ) -> Result<Self, ClientError> {
        Self::connect_with_protocol(
            socket_path,
            ProtocolRange::default(),
            client_name,
            writer_epoch,
        )
        .await
    }

    /// Connect with an explicit client protocol range (used by N/N-1 compatibility tests
    /// and future rolling upgrades).
    pub(crate) async fn connect_with_protocol(
        socket_path: &Path,
        protocol: ProtocolRange,
        client_name: impl Into<String>,
        writer_epoch: Option<u64>,
    ) -> Result<Self, ClientError> {
        let uid = current_uid();
        verify_socket_permissions(socket_path, uid)?;
        let stream = UnixStream::connect(socket_path).await?;
        verify_peer_uid(&stream, uid)?;

        let (read_half, write_half) = stream.into_split();
        let mut client = Self {
            reader: BufReader::new(read_half),
            writer: write_half,
            next_id: 1,
            hello: HelloResponse {
                holder_id: String::new(),
                holder_pid: 0,
                holder_version: String::new(),
                protocol_version: 0,
                protocol_min: 0,
                protocol_max: 0,
                writer_epoch: 0,
                capabilities: Vec::new(),
            },
        };
        let hello: HelloResponse = client
            .call(
                "hello",
                &HelloRequest {
                    protocol_min: protocol.min,
                    protocol_max: protocol.max,
                    client_name: Some(client_name.into()),
                    writer_epoch,
                },
            )
            .await?;
        client.hello = hello;
        Ok(client)
    }

    pub(crate) fn hello_info(&self) -> &HelloResponse {
        &self.hello
    }

    async fn call<P: Serialize, R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: &P,
    ) -> Result<R, ClientError> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let req = RpcRequest {
            id,
            method: method.into(),
            params: serde_json::to_value(params)
                .map_err(|e| ClientError::Protocol(e.to_string()))?,
        };
        write_frame(&mut self.writer, &req).await?;
        let line = read_frame_line(&mut self.reader, MAX_FRAME_BYTES)
            .await?
            .ok_or_else(|| {
                ClientError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "holder closed connection",
                ))
            })?;
        let resp: RpcResponse = serde_json::from_str(&line)
            .map_err(|e| ClientError::Protocol(format!("malformed response: {e}")))?;
        if resp.id != id {
            return Err(ClientError::Protocol(format!(
                "mismatched response id {} != expected {id}",
                resp.id
            )));
        }
        if !resp.ok {
            return Err(ClientError::Rpc(resp.error.unwrap_or_else(|| {
                RpcError::internal("error response missing error payload")
            })));
        }
        serde_json::from_value(resp.result.unwrap_or(Value::Null))
            .map_err(|e| ClientError::Protocol(format!("malformed result payload: {e}")))
    }

    pub(crate) async fn status(&mut self) -> Result<StatusResponse, ClientError> {
        self.call("status", &json!({})).await
    }

    pub(crate) async fn spawn(&mut self, req: &SpawnRequest) -> Result<SpawnResponse, ClientError> {
        self.call("session.spawn", req).await
    }

    pub(crate) async fn list(&mut self) -> Result<ListResponse, ClientError> {
        self.call("session.list", &json!({})).await
    }

    pub(crate) async fn get(&mut self, session_id: &str) -> Result<SessionInfo, ClientError> {
        self.call(
            "session.get",
            &GetRequest {
                session_id: session_id.into(),
            },
        )
        .await
    }

    pub(crate) async fn read_pty(
        &mut self,
        session_id: &str,
        cursor: u64,
        max_bytes: Option<usize>,
    ) -> Result<ReadPtyResponse, ClientError> {
        self.call(
            "session.read_pty",
            &ReadPtyRequest {
                session_id: session_id.into(),
                cursor,
                max_bytes,
            },
        )
        .await
    }

    pub(crate) async fn replay_events(
        &mut self,
        session_id: &str,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Result<ReplayEventsResponse, ClientError> {
        self.call(
            "session.replay_events",
            &ReplayEventsRequest {
                session_id: session_id.into(),
                after_seq,
                limit,
            },
        )
        .await
    }

    pub(crate) async fn send_input(
        &mut self,
        session_id: &str,
        capability: &str,
        data: &[u8],
    ) -> Result<SendInputResponse, ClientError> {
        self.call(
            "session.input",
            &SendInputRequest {
                session_id: session_id.into(),
                capability: capability.into(),
                data_b64: STANDARD.encode(data),
            },
        )
        .await
    }

    pub(crate) async fn resize(
        &mut self,
        session_id: &str,
        capability: &str,
        cols: u16,
        rows: u16,
    ) -> Result<ResizeResponse, ClientError> {
        self.call(
            "session.resize",
            &ResizeRequest {
                session_id: session_id.into(),
                capability: capability.into(),
                cols,
                rows,
            },
        )
        .await
    }

    pub(crate) async fn signal(
        &mut self,
        session_id: &str,
        capability: &str,
        signal: &str,
        process_group: Option<bool>,
    ) -> Result<SignalResponse, ClientError> {
        self.call(
            "session.signal",
            &SignalRequest {
                session_id: session_id.into(),
                capability: capability.into(),
                signal: signal.into(),
                process_group,
            },
        )
        .await
    }

    pub(crate) async fn push_event(
        &mut self,
        session_id: &str,
        capability: &str,
        stream: &str,
        payload: Value,
    ) -> Result<PushEventResponse, ClientError> {
        self.call(
            "session.push_event",
            &PushEventRequest {
                session_id: session_id.into(),
                capability: capability.into(),
                stream: stream.into(),
                payload,
            },
        )
        .await
    }

    pub(crate) async fn reap(
        &mut self,
        session_id: &str,
        capability: &str,
        force: bool,
    ) -> Result<ReapResponse, ClientError> {
        self.call(
            "session.reap",
            &ReapRequest {
                session_id: session_id.into(),
                capability: capability.into(),
                force,
            },
        )
        .await
    }

    /// Gracefully detach from the holder without interrupting any running child sessions.
    pub(crate) async fn detach(mut self) -> Result<(), ClientError> {
        let _: Value = self.call("detach", &json!({})).await?;
        Ok(())
    }

    /// Upgrade this control connection into a live bidirectional attach stream.
    pub(crate) async fn into_attach(
        mut self,
        req: &AttachRequest,
    ) -> Result<(SessionInfo, AttachedStream), ClientError> {
        let resp: AttachResponse = self.call("session.attach", req).await?;
        Ok((
            resp.session,
            AttachedStream {
                reader: self.reader,
                writer: self.writer,
            },
        ))
    }
}

/// Live streaming session attachment returned by `HolderClient::into_attach`.
pub(crate) struct AttachedStream {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl AttachedStream {
    pub(crate) async fn next_frame(&mut self) -> Result<Option<ServerStreamFrame>, ClientError> {
        let Some(line) = read_frame_line(&mut self.reader, MAX_FRAME_BYTES).await? else {
            return Ok(None);
        };
        let frame: ServerStreamFrame = serde_json::from_str(&line)
            .map_err(|e| ClientError::Protocol(format!("malformed stream frame: {e}")))?;
        Ok(Some(frame))
    }

    pub(crate) async fn send_input(&mut self, data: &[u8]) -> io::Result<()> {
        write_frame(
            &mut self.writer,
            &ClientStreamFrame::Input {
                data_b64: STANDARD.encode(data),
            },
        )
        .await
    }

    pub(crate) async fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        write_frame(&mut self.writer, &ClientStreamFrame::Resize { cols, rows }).await
    }

    pub(crate) async fn signal(&mut self, signal: &str, process_group: Option<bool>) -> io::Result<()> {
        write_frame(
            &mut self.writer,
            &ClientStreamFrame::Signal {
                signal: signal.into(),
                process_group,
            },
        )
        .await
    }

    pub(crate) async fn detach(mut self) -> Result<(), ClientError> {
        write_frame(&mut self.writer, &ClientStreamFrame::Detach).await?;
        // Drain until `Detached` or EOF.
        while let Some(frame) = self.next_frame().await? {
            if matches!(frame, ServerStreamFrame::Detached { .. }) {
                break;
            }
        }
        Ok(())
    }

    /// Split into independent reader and writer halves for bidirectional bridging (e.g. WebSocket `/attach`).
    pub(crate) fn into_split(self) -> (AttachedReader, AttachedWriter) {
        (
            AttachedReader {
                reader: self.reader,
            },
            AttachedWriter {
                writer: self.writer,
            },
        )
    }
}

/// Read half of an `AttachedStream`.
pub(crate) struct AttachedReader {
    reader: BufReader<OwnedReadHalf>,
}

impl AttachedReader {
    pub(crate) async fn next_frame(&mut self) -> Result<Option<ServerStreamFrame>, ClientError> {
        let Some(line) = read_frame_line(&mut self.reader, MAX_FRAME_BYTES).await? else {
            return Ok(None);
        };
        let frame: ServerStreamFrame = serde_json::from_str(&line)
            .map_err(|e| ClientError::Protocol(format!("malformed stream frame: {e}")))?;
        Ok(Some(frame))
    }
}

/// Write half of an `AttachedStream`.
pub(crate) struct AttachedWriter {
    writer: OwnedWriteHalf,
}

impl AttachedWriter {
    pub(crate) async fn send_input(&mut self, data: &[u8]) -> io::Result<()> {
        write_frame(
            &mut self.writer,
            &ClientStreamFrame::Input {
                data_b64: STANDARD.encode(data),
            },
        )
        .await
    }

    pub(crate) async fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        write_frame(&mut self.writer, &ClientStreamFrame::Resize { cols, rows }).await
    }

    pub(crate) async fn detach(&mut self) -> io::Result<()> {
        write_frame(&mut self.writer, &ClientStreamFrame::Detach).await
    }
}
