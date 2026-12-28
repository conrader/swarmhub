//! A Docker CLI can open several connections, including during API negotiation and
//! attach. Authenticate each upstream stream before forwarding any CLI bytes.
use std::{io, path::PathBuf, pin::Pin, task::{Context, Poll}, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf},
    net::{UnixListener, UnixStream},
    task::{JoinHandle, JoinSet},
};

const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 16;
const MAX_INFO_BYTES: usize = 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;

pub(super) struct Transport {
    task: JoinHandle<()>,
    directory: tempfile::TempDir,
}

impl Transport {
    pub(super) fn start(
        path: PathBuf,
        verify: impl Fn(&str, &[String]) -> bool + Clone + Send + Sync + 'static,
        seen: Option<super::runtime::Seen>,
    ) -> io::Result<Self> {
        // Keep the address short enough for sockaddr_un, even with a long TMPDIR.
        let directory = tempfile::Builder::new().prefix("sh-docker-").tempdir_in("/tmp")?;
        let listener = UnixListener::bind(directory.path().join("api.sock"))?;
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((mut client, _)) = accepted else { break };
                        if connections.len() >= MAX_CONNECTIONS {
                            continue;
                        }
                        let path = path.clone();
                        let verify = verify.clone();
                        let seen = seen.clone();
                        connections.spawn(async move {
                            let upstream = tokio::time::timeout(
                                VERIFY_TIMEOUT,
                                verified_stream(path, verify),
                            ).await;
                            if let Ok(Ok(stream)) = upstream {
                                let mut upstream = Watched { stream, seen };
                                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                            }
                        });
                    }
                    Some(_) = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Ok(Self { task, directory })
    }

    pub(super) fn host(&self) -> String {
        format!("unix://{}/api.sock", self.directory.path().display())
    }
}

/// The daemon's connection; `seen` gets every byte it answers.
struct Watched {
    stream: UnixStream,
    seen: Option<super::runtime::Seen>,
}

impl AsyncRead for Watched {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buffer: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buffer.filled().len();
        let read = Pin::new(&mut self.stream).poll_read(cx, buffer);
        if let Some(seen) = &self.seen && buffer.filled().len() > before {
            seen(&buffer.filled()[before..]);
        }
        read
    }
}

impl AsyncWrite for Watched {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What a bare `GET /_ping` on the daemon's own socket found, without the Docker CLI in between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ping {
    /// The daemon said that it is up.
    Answered,
    /// The socket took the connection or let it wait, but no healthy answer came in time.
    Silent,
    /// Nothing accepts connections on the socket.
    Unreachable(io::ErrorKind),
}

/// Only for telling stalls apart: it does not say which daemon answered, so it never stands in for `/info`.
pub(super) async fn ping(path: &std::path::Path, limit: Duration) -> Ping {
    const HEALTHY: &[u8] = b"HTTP/1.1 200";
    let ask = async {
        let mut socket = match UnixStream::connect(path).await {
            Ok(socket) => socket,
            Err(why) => return Ping::Unreachable(why.kind()),
        };
        let mut status = [0u8; HEALTHY.len()];
        let asked = async {
            socket.write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n").await?;
            socket.read_exact(&mut status).await
        }
        .await;
        if asked.is_ok() && status == HEALTHY { Ping::Answered } else { Ping::Silent }
    };
    tokio::time::timeout(limit, ask).await.unwrap_or(Ping::Silent)
}

#[derive(serde::Deserialize)]
struct Info {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "SecurityOptions")]
    security_options: Vec<String>,
}

fn invalid_response() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Docker identity response could not be verified")
}

async fn line(
    reader: &mut BufReader<UnixStream>,
    remaining: &mut usize,
) -> io::Result<String> {
    let mut bytes = Vec::new();
    let count = (&mut *reader).take(*remaining as u64).read_until(b'\n', &mut bytes).await?;
    *remaining -= count;
    let value = bytes.strip_suffix(b"\r\n").ok_or_else(invalid_response)?;
    String::from_utf8(value.to_vec()).map_err(|_| invalid_response())
}

async fn verified_stream(
    path: PathBuf,
    verify: impl Fn(&str, &[String]) -> bool,
) -> io::Result<UnixStream> {
    let mut socket = UnixStream::connect(path).await?;
    socket.write_all(b"GET /info HTTP/1.1\r\nHost: docker\r\nConnection: keep-alive\r\n\r\n").await?;
    let mut reader = BufReader::new(socket);
    let mut headers_left = MAX_HEADER_BYTES;
    let status = line(&mut reader, &mut headers_left).await?;
    if status.split_whitespace().take(2).ne(["HTTP/1.1", "200"]) {
        return Err(invalid_response());
    }
    let mut length = None;
    let mut chunked = false;
    loop {
        let header = line(&mut reader, &mut headers_left).await?;
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':').ok_or_else(invalid_response)?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err(invalid_response());
            }
            length = Some(value.parse::<usize>().map_err(|_| invalid_response())?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !value.eq_ignore_ascii_case("chunked") {
                return Err(invalid_response());
            }
            chunked = true;
        } else if name.eq_ignore_ascii_case("connection")
            && value.split(',').any(|token| token.trim().eq_ignore_ascii_case("close"))
        {
            return Err(invalid_response());
        }
    }

    let mut body = Vec::new();
    match (length, chunked) {
        (Some(length), false) if length <= MAX_INFO_BYTES => {
            body.resize(length, 0);
            reader.read_exact(&mut body).await?;
        }
        (None, true) => loop {
            let size = line(&mut reader, &mut headers_left).await?;
            let (size, _) = size.split_once(';').unwrap_or((&size, ""));
            let size = usize::from_str_radix(size, 16).map_err(|_| invalid_response())?;
            if size == 0 {
                while !line(&mut reader, &mut headers_left).await?.is_empty() {}
                break;
            }
            let start = body.len();
            if size > MAX_INFO_BYTES - start {
                return Err(invalid_response());
            }
            body.resize(start + size, 0);
            reader.read_exact(&mut body[start..]).await?;
            let mut end = [0; 2];
            reader.read_exact(&mut end).await?;
            if &end != b"\r\n" {
                return Err(invalid_response());
            }
        },
        _ => return Err(invalid_response()),
    }
    let info: Info = serde_json::from_slice(&body).map_err(|_| invalid_response())?;
    if !reader.buffer().is_empty() || !verify(&info.id, &info.security_options) {
        return Err(invalid_response());
    }
    Ok(reader.into_inner())
}
