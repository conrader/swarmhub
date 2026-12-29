//! A Docker CLI can open several connections, including during API negotiation and
//! attach. Authenticate each upstream stream before forwarding any CLI bytes.
use std::{io, path::{Path, PathBuf}, pin::Pin, task::{Context, Poll}, time::{Duration, Instant}};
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

/// For liveness and for telling stalls apart: it does not say which daemon answered, so it never stands in for
/// `/info`.
pub(super) async fn ping(path: &Path, limit: Duration) -> Ping {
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

/// What a probe spent its time on, step by step, so a slow one says where it stood still.
#[derive(Default)]
pub(super) struct Steps {
    done: Vec<(&'static str, Duration)>,
    now: Option<(&'static str, Instant)>,
}

impl Steps {
    pub(super) fn begin(&mut self, step: &'static str) {
        self.end();
        self.now = Some((step, Instant::now()));
    }

    pub(super) fn end(&mut self) {
        if let Some((step, since)) = self.now.take() {
            self.done.push((step, since.elapsed()));
        }
    }

    /// `connect 1 ms, answer 10003 ms (unfinished)`; call it as soon as the probe is over.
    pub(super) fn text(&self) -> String {
        let mut parts: Vec<String> =
            self.done.iter().map(|(step, took)| format!("{step} {} ms", took.as_millis())).collect();
        if let Some((step, since)) = &self.now {
            parts.push(format!("{step} {} ms (unfinished)", since.elapsed().as_millis()));
        }
        parts.join(", ")
    }
}

#[derive(serde::Deserialize)]
pub(super) struct Info {
    #[serde(rename = "ID")]
    pub(super) id: String,
    #[serde(rename = "SecurityOptions")]
    pub(super) security_options: Vec<String>,
    /// As sent: a strange count must not cost the daemon its identity.
    #[serde(rename = "NCPU", default)]
    ncpu: serde_json::Value,
}

impl Info {
    pub(super) fn ncpu(&self) -> Option<u32> {
        self.ncpu.as_u64().and_then(|count| count.try_into().ok())
    }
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
    if count == 0 && *remaining > 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    *remaining -= count;
    let value = bytes.strip_suffix(b"\r\n").ok_or_else(invalid_response)?;
    String::from_utf8(value.to_vec()).map_err(|_| invalid_response())
}

async fn verified_stream(
    path: PathBuf,
    verify: impl Fn(&str, &[String]) -> bool,
) -> io::Result<UnixStream> {
    let (info, stream) = daemon_info(&path, &mut Steps::default()).await?;
    if !verify(&info.id, &info.security_options) {
        return Err(invalid_response());
    }
    Ok(stream)
}

/// `GET /info` on the daemon's own socket, and the connection it came over, which can take the next request.
/// The error is `InvalidData` for an answer that makes no sense and `Other` for an HTTP error; any other kind means
/// that the socket could not be reached or was closed.
pub(super) async fn daemon_info(path: &Path, steps: &mut Steps) -> io::Result<(Info, UnixStream)> {
    steps.begin("connect");
    let mut socket = UnixStream::connect(path).await?;
    steps.begin("answer");
    socket.write_all(b"GET /info HTTP/1.1\r\nHost: docker\r\nConnection: keep-alive\r\n\r\n").await?;
    let mut reader = BufReader::new(socket);
    let mut headers_left = MAX_HEADER_BYTES;
    let status = line(&mut reader, &mut headers_left).await?;
    let mut status = status.split_whitespace();
    if status.next() != Some("HTTP/1.1") {
        return Err(invalid_response());
    }
    if status.next() != Some("200") {
        return Err(io::Error::other("Docker answered its info request with an error"));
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

    steps.begin("body");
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
    if !reader.buffer().is_empty() {
        return Err(invalid_response());
    }
    steps.end();
    Ok((info, reader.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `daemon_info` makes of this answer, after which the daemon closes the connection.
    async fn info_of(answer: String) -> (io::Result<Info>, Steps) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let daemon = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 256];
            let count = stream.read(&mut request).await.unwrap();
            assert!(request[..count].starts_with(b"GET /info HTTP/1.1\r\n"));
            // The other side may have seen enough before all of it is written.
            let _ = stream.write_all(answer.as_bytes()).await;
        };
        let mut steps = Steps::default();
        let (info, ()) = tokio::join!(daemon_info(&path, &mut steps), daemon);
        (info.map(|(info, _)| info), steps)
    }

    fn sized(body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())
    }

    #[tokio::test]
    async fn info_is_read_from_a_sized_and_a_chunked_answer() {
        let body = r#"{"ID":"one","SecurityOptions":["name=rootless"],"NCPU":6,"Name":"vm"}"#;
        let (first, rest) = body.split_at(20);
        let chunked = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{first}\r\n{:x}\r\n{rest}\r\n0\r\n\r\n",
            first.len(), rest.len(),
        );
        for answer in [sized(body), chunked] {
            let (info, steps) = info_of(answer).await;
            let info = info.unwrap();
            assert_eq!((info.id.as_str(), info.ncpu()), ("one", Some(6)));
            assert_eq!(info.security_options, ["name=rootless"]);
            let text = steps.text();
            assert!(["connect ", "answer ", "body "].iter().all(|step| text.contains(step)), "{text}");
            assert!(!text.contains("unfinished"), "{text}");
        }
    }

    #[tokio::test]
    async fn a_strange_cpu_count_does_not_cost_the_identity() {
        for ncpu in ["", r#","NCPU":null"#, r#","NCPU":-1"#, r#","NCPU":"8""#, r#","NCPU":99999999999"#] {
            let (info, _) = info_of(sized(&format!(r#"{{"ID":"one","SecurityOptions":[]{ncpu}}}"#))).await;
            assert_eq!(info.unwrap().ncpu(), None, "{ncpu}");
        }
    }

    #[tokio::test]
    async fn bad_info_answers_are_told_apart() {
        let good = r#"{"ID":"one","SecurityOptions":[]}"#;
        for (answer, kind) in [
            (String::new(), io::ErrorKind::UnexpectedEof),
            (sized(good).replace('}', ""), io::ErrorKind::UnexpectedEof),
            ("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".into(), io::ErrorKind::Other),
            ("SSH-2.0-OpenSSH\r\n".into(), io::ErrorKind::InvalidData),
            (sized(r#"{"ID":"one","SecurityOptions":null}"#), io::ErrorKind::InvalidData),
            (sized(r#"{"SecurityOptions":[]}"#), io::ErrorKind::InvalidData),
            (sized(good).replace("Content-Length", "Connection: close\r\nContent-Length"), io::ErrorKind::InvalidData),
            (format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", MAX_INFO_BYTES + 1), io::ErrorKind::InvalidData),
        ] {
            let (info, _) = info_of(answer.clone()).await;
            assert_eq!(info.err().map(|why| why.kind()), Some(kind), "{answer:?}");
        }
    }
}
