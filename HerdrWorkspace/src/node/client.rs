//! Coordinator-only enrollment and node v1. A request is submitted exactly once.
use super::*;
use crate::core::{Program, Ran};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Instant,
};
use tokio_rustls::rustls::{
    self,
    client::{
        WebPkiServerVerifier,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    pki_types::{PrivateKeyDer, ServerName, UnixTime},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Enrollment {
    pub host: String,
    pub ip: IpAddr,
    pub node_id: String,
    pub server_sha256: String,
    pub capabilities: Vec<String>,
}

pub(crate) fn enrolled(dir: &Path) -> Result<Vec<Enrollment>> {
    let path = dir.join("enrolled-nodes.json");
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        other => {
            other?;
        }
    }
    private(dir)?;
    let nodes: Vec<Enrollment> = serde_json::from_slice(&read(&path)?)?;
    for (i, n) in nodes.iter().enumerate() {
        if !auth::tailnet(n.ip)
            || !crate::core::valid_name(&n.host)
            || !auth::valid_id(&n.node_id)
            || n.server_sha256.len() != 64
            || !n.server_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || nodes[..i].iter().any(|m| {
                m.host.eq_ignore_ascii_case(&n.host) || m.ip == n.ip || m.node_id == n.node_id
            })
        {
            return Err("invalid or duplicate enrolled node".into());
        }
    }
    Ok(nodes)
}

#[derive(Debug)]
struct Pinned(Arc<WebPkiServerVerifier>, String);
impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        time: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let verified = self.0.verify_server_cert(end, chain, name, ocsp, time)?;
        if !matches!(name, ServerName::IpAddress(_)) || digest(end.as_ref()) != self.1 {
            return Err(rustls::Error::General(
                "node certificate pin mismatch".into(),
            ));
        }
        Ok(verified)
    }
    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(msg, cert, sig)
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(msg, cert, sig)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

#[derive(Clone)]
pub(crate) struct NodeClient {
    http: reqwest::Client,
    base: String,
    node_id: String,
    workspace: String,
    principal: String,
    project: String,
    revision: String,
    class: String,
}
#[derive(Deserialize)]
struct Hello {
    node_id: String,
    ready: bool,
    protocol_min: u32,
    protocol_max: u32,
    policy_sha256: String,
    capabilities: Vec<String>,
}
#[derive(Deserialize, Serialize)]
pub(super) struct Lease {
    lease_id: String,
    fencing_epoch: i64,
}
#[derive(Deserialize)]
struct Handle {
    job_id: String,
}
#[derive(Deserialize)]
pub(super) struct Job {
    pub state: String,
    exit_code: Option<i32>,
    signal: Option<i32>,
    truncated: bool,
    last_seq: Option<u64>,
    stdout_sha256: Option<String>,
    stderr_sha256: Option<String>,
}
#[derive(Deserialize)]
struct Event {
    seq: u64,
    stream: String,
    offset: usize,
    data: String,
    sha256: String,
}
#[derive(Deserialize)]
struct Page {
    #[serde(flatten)]
    job: Job,
    events: Vec<Event>,
}

impl NodeClient {
    pub(crate) async fn open(
        dir: &Path,
        host: &str,
        project: &str,
        class: &str,
        workspace: &str,
        key: &str,
    ) -> Result<Self> {
        let node = enrolled(dir)?
            .into_iter()
            .find(|n| n.host == host)
            .ok_or("node not enrolled")?;
        Self::connect(dir, &node, 9443, project, class, workspace, key).await
    }
    pub(super) async fn connect(
        dir: &Path,
        node: &Enrollment,
        port: u16,
        project: &str,
        class: &str,
        workspace: &str,
        key: &str,
    ) -> Result<Self> {
        if !auth::valid_id(project)
            || project.len() > 256
            || matches!(project, "." | "..")
            || !project
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("invalid node project id".into());
        }
        let mut roots = rustls::RootCertStore::empty();
        for ca in CertificateDer::pem_slice_iter(&read(&dir.join("ca.pem"))?) {
            roots.add(ca?)?;
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()?;
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned(
                verifier,
                node.server_sha256.clone(),
            )))
            .with_client_auth_cert(
                CertificateDer::pem_slice_iter(&read(&dir.join("client.pem"))?)
                    .collect::<std::result::Result<_, _>>()?,
                PrivateKeyDer::from_pem_slice(&read(&dir.join("client.key"))?)?,
            )?;
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .https_only(true)
            .http1_only()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(10))
            .build()?;
        let mut c = Self {
            http,
            base: format!("https://{}/v1", SocketAddr::new(node.ip, port)),
            node_id: node.node_id.clone(),
            workspace: digest(workspace.as_bytes()),
            principal: digest(key.as_bytes()),
            project: project.into(),
            revision: String::new(),
            class: class.into(),
        };
        c.revision = c.hello().await?.policy_sha256;
        Ok(c)
    }

    async fn request<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<Value>,
        cursor: Option<u64>,
    ) -> Result<T> {
        let url = format!("{}/{path}", self.base);
        let mut req = if let Some(body) = body {
            let bytes = serde_json::to_vec(&body)?;
            if bytes.len() > 1024 * 1024 {
                return Err("node request too large".into());
            }
            self.http
                .post(url)
                .header("content-type", "application/json")
                .body(bytes)
        } else {
            self.http.get(url)
        };
        if let Some(seq) = cursor {
            req = req.header("Last-Event-ID", seq);
        }
        let mut response = req
            .header("X-Workspace", &self.workspace)
            .header("X-Principal", &self.principal)
            .header("X-Project-Id", &self.project)
            .send()
            .await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() + chunk.len() > 1024 * 1024 {
                return Err("oversized node response".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        if !response.status().is_success() {
            let error: Value = serde_json::from_slice(&bytes)?;
            return Err(format!(
                "node {}: {}",
                response.status(),
                error["error"].as_str().unwrap_or("rejected")
            )
            .into());
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        payload: Value,
        seconds: u64,
    ) -> Result<T> {
        let id = jobs::token()?;
        let body = json!({
            "request_id": id, "workspace": self.workspace, "principal": self.principal,
            "project_id": self.project, "policy_sha256": self.revision,
            "deadline": now() + seconds, "body_sha256": digest(&serde_json::to_vec(&payload)?),
            "payload": payload
        });
        self.request(path, Some(body), None)
            .await
            .map_err(|e| format!("request {id}: {e}").into())
    }
    async fn identity(&self, path: &str) -> Result<Hello> {
        let h: Hello = self.request(path, None, None).await?;
        if h.node_id != self.node_id
            || !h.ready
            || h.protocol_min > 1
            || h.protocol_max < 1
            || !["projects_v1", "jobs_v1", "leases_v1"]
                .iter()
                .all(|c| h.capabilities.iter().any(|s| s == c))
        {
            return Err("node identity, readiness or protocol mismatch".into());
        }
        Ok(h)
    }
    async fn hello(&self) -> Result<Hello> {
        self.identity("hello").await
    }
    pub(crate) async fn health(&self) -> Result<()> {
        self.identity("health").await?;
        Ok(())
    }
    async fn project<T: DeserializeOwned>(&self, op: &str, payload: Value) -> Result<T> {
        self.post(&format!("projects/{}/{op}", self.project), payload, 30)
            .await
    }
    pub(crate) async fn check(&self) -> Result<()> {
        let v: Value = self.project("check", json!({})).await?;
        if v["ok"] != true {
            return Err("node check failed".into());
        }
        Ok(())
    }
    pub(crate) async fn read(
        &self,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<crate::core::FileLines> {
        self.project("read", json!({"path":path,"offset":offset,"limit":limit}))
            .await
    }
    pub(crate) async fn write(
        &self,
        path: &str,
        text: &str,
        expected: Option<&str>,
    ) -> Result<Mutation> {
        self.project(
            "write",
            json!({"path":path,"text":text,"expected_sha256":expected}),
        )
        .await
    }
    pub(crate) async fn edit(
        &self,
        path: &str,
        edits: &[(String, String)],
        expected: Option<&str>,
    ) -> Result<Mutation> {
        self.project(
            "edit",
            json!({"path":path,"edits":edits,"expected_sha256":expected}),
        )
        .await
    }
    pub(super) async fn acquire(&self) -> Result<Lease> {
        self.post("leases/acquire", json!({"class":self.class,"slots":1}), 30)
            .await
    }
    pub(super) async fn renew(&self, l: &Lease) -> Result<Lease> {
        self.post("leases/renew", json!(l), 30).await
    }
    pub(super) async fn release(&self, l: &Lease) -> Result<()> {
        self.post::<Value>("leases/release", json!(l), 30).await?;
        Ok(())
    }
    pub(super) async fn submit(
        &self,
        l: &Lease,
        program: Program<'_>,
        seconds: u64,
    ) -> Result<String> {
        let mut payload = json!({"lease":l,"seconds":seconds});
        match program {
            Program::Argv(argv) => payload["argv"] = json!(argv),
            Program::Line(line) => payload["shell"] = json!(line),
        }
        let h: Handle = self
            .post(
                &format!("projects/{}/run", self.project),
                payload,
                seconds + 10,
            )
            .await?;
        if h.job_id.is_empty() || !h.job_id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid job handle".into());
        }
        Ok(h.job_id)
    }
    pub(super) async fn status(&self, id: &str) -> Result<Job> {
        self.request(&format!("jobs/{id}"), None, None).await
    }
    async fn events(&self, id: &str, seq: u64) -> Result<Page> {
        self.request(&format!("jobs/{id}/events"), None, Some(seq))
            .await
    }
    async fn result(&self, id: &str) -> Result<Job> {
        self.request(&format!("jobs/{id}/result"), None, None).await
    }
    pub(super) async fn cancel(&self, id: &str) -> Result<()> {
        self.post::<Value>(&format!("jobs/{id}/cancel"), json!({}), 30)
            .await?;
        Ok(())
    }
    pub(super) async fn after_deadline(&self, id: &str, l: &Lease, start: Instant) -> Result<Ran> {
        self.cancel(id).await?;
        // Replay the bounded spool after verified stop. The job may have beaten cancellation.
        self.follow(id, l, start, true).await
    }

    async fn follow(&self, id: &str, l: &Lease, start: Instant, deadline_elapsed: bool) -> Result<Ran> {
        let mut renewed = if deadline_elapsed { Instant::now() } else { start };
        let mut seq = 0;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        loop {
            if renewed.elapsed() >= Duration::from_secs(20) {
                self.renew(l).await?;
                renewed = Instant::now();
            }
            let page = self.events(id, seq).await?;
            for event in page.events {
                let stream = match event.stream.as_str() {
                    "stdout" => &mut out,
                    "stderr" => &mut err,
                    _ => return Err("invalid stream".into()),
                };
                let data = STANDARD.decode(event.data)?;
                if event.seq <= seq
                    || event.offset != stream.len()
                    || digest(&data) != event.sha256
                    || stream.len() + data.len() > 256 * 1024
                {
                    return Err("invalid job output".into());
                }
                stream.extend(data);
                seq = event.seq;
            }
            if page.job.last_seq.unwrap_or(0) > seq {
                continue;
            }
            match page.job.state.as_str() {
                "accepted" | "starting" | "running" => {
                    tokio::time::sleep(Duration::from_millis(200)).await
                }
                "exited" | "timed_out" | "cancelled" => {
                    let job = self.result(id).await?;
                    if job.state != page.job.state
                        || job.last_seq.unwrap_or(0) != seq
                        || (!job.truncated
                            && (job.stdout_sha256 != Some(digest(&out))
                                || job.stderr_sha256 != Some(digest(&err))))
                    {
                        return Err("invalid job result".into());
                    }
                    return Ok(Ran {
                        code: job.exit_code,
                        signal: job.signal,
                        stdout: STANDARD.encode(out),
                        stderr: STANDARD.encode(err),
                        timed_out: job.state == "timed_out"
                            || (deadline_elapsed && job.state == "cancelled"),
                        truncated: job.truncated,
                        ms: start.elapsed().as_millis() as u64,
                    });
                }
                _ => return Err(format!("job {id}: {}", page.job.state).into()),
            }
        }
    }

    // Own cleanup independently of the caller. Even if dropped during submission,
    // await the one receipt so a known job can be cancelled before release.
    pub(crate) async fn run(&self, program: Program<'_>, seconds: u64) -> Result<Ran> {
        let client = self.clone();
        let (argv, shell) = match program {
            Program::Argv(a) => (a.to_vec(), None),
            Program::Line(s) => (vec![], Some(s.to_owned())),
        };
        let (mut tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let run = async {
                let start = Instant::now();
                let l = client.acquire().await?;
                let outcome = async {
                    if tx.is_closed() {
                        return Err("caller cancelled".into());
                    }
                    let program = shell.as_deref().map_or(Program::Argv(&argv), Program::Line);
                    let id = client.submit(&l, program, seconds).await?;
                    let result = tokio::select! {
                        _ = tx.closed() => Err("caller cancelled".into()),
                        _ = tokio::time::sleep(Duration::from_secs(seconds)) => {
                            return client.after_deadline(&id, &l, start).await;
                        }
                        result = client.follow(&id, &l, start, false) => result,
                    };
                    if result.is_err() || result.as_ref().is_ok_and(|r| r.timed_out) {
                        client.cancel(&id).await?;
                    }
                    result
                }.await;
                let released = client.release(&l).await;
                let ran = outcome?;
                released?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(ran)
            }
            .await;
            let _ = tx.send(run);
        });
        rx.await?
    }
}

#[derive(Deserialize)]
pub(crate) struct Mutation {
    pub bytes: usize,
    pub sha256: String,
}

pub(crate) struct Local(projects::Project);
impl Local {
    pub(crate) fn pin(root: &str, state: &Path) -> Result<Self> {
        let mut project: projects::Project = serde_json::from_value(json!({"root":root}))?;
        project.pin(state)?;
        Ok(Self(project))
    }
    fn locked(&self) -> Result<fs::File> {
        // Open a separate file description so the lock ends with this operation,
        // even while the pinned root descriptor lives on.
        let dir: fs::File = rustix::fs::openat(
            self.0.root()?, ".", rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC, rustix::fs::Mode::empty(),
        )?.into();
        dir.try_lock().map_err(|_| "local project busy")?;
        Ok(dir)
    }
    pub(crate) fn file<T: DeserializeOwned>(&self, op: &str, body: Value) -> Result<T> {
        let root = self.locked()?;
        Ok(serde_json::from_value(projects::file(
            root.try_clone()?,
            op,
            body,
            |_, _, _| Ok(()),
        )?)?)
    }
    pub(crate) async fn run(&self, program: Program<'_>, seconds: u64) -> Result<Ran> {
        use std::{
            os::{fd::AsRawFd, unix::process::ExitStatusExt},
            process::Stdio,
        };
        use tokio::io::AsyncReadExt;
        if !cfg!(target_os = "linux") || (!cfg!(test) && unsafe { libc::geteuid() } == 0) {
            return Err("local isolation unavailable".into());
        }
        let Program::Argv(argv) = program else {
            return Err("local runs require argv".into());
        };
        let argv = self.0.command(Some(argv.to_vec()), None)?;
        let root = self.locked()?;
        let fd = root.as_raw_fd();
        let mut cmd = tokio::process::Command::new("/usr/bin/bwrap");
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(jobs::sandbox_args("/project").into_iter().skip(1))
            .args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // SAFETY: root remains live through spawn. Only async-signal-safe fd operations in child.
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let start = Instant::now();
        let mut child = cmd.spawn()?;
        async fn capture(
            mut pipe: impl tokio::io::AsyncRead + Unpin,
        ) -> std::io::Result<(String, bool)> {
            let mut data = Vec::new();
            (&mut pipe).take(256 * 1024).read_to_end(&mut data).await?;
            let extra = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
            Ok((STANDARD.encode(data), extra != 0))
        }
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let wait = async {
            let (status, (stdout, a), (stderr, b)) =
                tokio::try_join!(child.wait(), capture(out), capture(err))?;
            Ok::<_, std::io::Error>(Ran {
                code: status.code(),
                signal: status.signal(),
                stdout,
                stderr,
                truncated: a || b,
                timed_out: false,
                ms: start.elapsed().as_millis() as u64,
            })
        };
        match tokio::time::timeout(Duration::from_secs(seconds), wait).await {
            Ok(r) => Ok(r?),
            Err(_) => {
                // Only signal if the child has not already been reaped (`child.id()` is `None` once reaped).
                if child.id().is_some() {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                }
                Ok(Ran {
                    code: None,
                    signal: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    truncated: true,
                    timed_out: true,
                    ms: start.elapsed().as_millis() as u64,
                })
            }
        }
    }

    /// Spawn a detached background job directly inside the pinned project root
    /// using Linux bwrap isolation, returning a handle supporting status, wait,
    /// and cancellation with bounded output capture. Fails closed when local
    /// isolation is unavailable (e.g. non-Linux hosts).
    #[allow(dead_code)]
    pub(crate) fn spawn_detached(
        &self,
        program: Program<'_>,
        seconds: u64,
    ) -> Result<LocalDetachedJob> {
        use std::{os::fd::AsRawFd, process::Stdio};

        if !cfg!(target_os = "linux") || (!cfg!(test) && unsafe { libc::geteuid() } == 0) {
            return Err("local isolation unavailable".into());
        }
        let Program::Argv(argv) = program else {
            return Err("local runs require argv".into());
        };
        let argv = self.0.command(Some(argv.to_vec()), None)?;
        let root = self.locked()?;
        let fd = root.as_raw_fd();
        let mut cmd = tokio::process::Command::new("/usr/bin/bwrap");
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(jobs::sandbox_args("/project").into_iter().skip(1))
            .args(&argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: root remains live through spawn. Only async-signal-safe fd operations in child.
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        supervise_detached_child(child, Some(root), seconds)
    }
}

fn supervise_detached_child(
    mut child: tokio::process::Child,
    keep_root: Option<fs::File>,
    seconds: u64,
) -> Result<LocalDetachedJob> {
    use std::os::unix::process::ExitStatusExt;
    use tokio::io::AsyncReadExt;

    let pid = child.id().ok_or("detached local job missing pid")?;
    let out = child.stdout.take().ok_or("detached local job missing stdout")?;
    let err = child.stderr.take().ok_or("detached local job missing stderr")?;
    let job_id = jobs::token()?;
    let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
    let state = Arc::new(std::sync::Mutex::new(LocalDetachedState {
        status: "running".into(),
        result: None,
    }));
    let state_bg = Arc::clone(&state);
    let start = Instant::now();
    let task = tokio::spawn(async move {
        let _keep_root = keep_root;
        async fn capture(
            mut pipe: impl tokio::io::AsyncRead + Unpin,
        ) -> std::io::Result<(String, bool)> {
            let mut data = Vec::new();
            (&mut pipe).take(256 * 1024).read_to_end(&mut data).await?;
            let extra = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
            Ok((STANDARD.encode(data), extra != 0))
        }
        // Only resolve when `cancel()` explicitly sets the watch value to `true`.
        // Dropping `LocalDetachedJob` / `cancel_tx` closes the channel (`Err(RecvError)`),
        // which must NEVER cancel or kill a detached job.
        async fn wait_cancelled(rx: &mut tokio::sync::watch::Receiver<bool>) {
            loop {
                if *rx.borrow_and_update() {
                    return;
                }
                match rx.changed().await {
                    Ok(()) => continue,
                    Err(_) => std::future::pending::<()>().await,
                }
            }
        }
        let out_task = tokio::spawn(capture(out));
        let err_task = tokio::spawn(capture(err));
        let (final_status, timed_out, exit_code, signal) = tokio::select! {
            res = child.wait() => {
                match res {
                    Ok(st) => ("exited", false, st.code(), st.signal()),
                    Err(_) => ("exited", false, None, None),
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(seconds.max(1))) => {
                let st = if child.id().is_some() {
                    let _ = child.kill().await;
                    child.wait().await.ok()
                } else {
                    None
                };
                ("timed_out", true, st.and_then(|s| s.code()), st.and_then(|s| s.signal()))
            }
            () = wait_cancelled(&mut cancel_rx) => {
                let st = if child.id().is_some() {
                    let _ = child.kill().await;
                    child.wait().await.ok()
                } else {
                    None
                };
                ("cancelled", false, st.and_then(|s| s.code()), st.and_then(|s| s.signal()))
            }
        };
        let (stdout, a) = out_task.await.ok().and_then(std::result::Result::ok).unwrap_or_default();
        let (stderr, b) = err_task.await.ok().and_then(std::result::Result::ok).unwrap_or_default();
        let ran = Ran {
            code: exit_code,
            signal,
            stdout,
            stderr,
            truncated: a || b,
            timed_out,
            ms: start.elapsed().as_millis() as u64,
        };
        let mut guard = state_bg.lock().unwrap_or_else(|e| e.into_inner());
        guard.status = final_status.into();
        guard.result = Some(ran);
    });
    Ok(LocalDetachedJob {
        job_id,
        pid,
        cancel_tx,
        state,
        task,
    })
}

struct LocalDetachedState {
    status: String,
    result: Option<Ran>,
}

#[allow(dead_code)]
pub(crate) struct LocalDetachedJob {
    pub job_id: String,
    pub pid: u32,
    cancel_tx: tokio::sync::watch::Sender<bool>,
    state: Arc<std::sync::Mutex<LocalDetachedState>>,
    task: tokio::task::JoinHandle<()>,
}

#[allow(dead_code)]
impl LocalDetachedJob {
    pub(crate) fn status(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }

    pub(crate) fn cancel(&self) {
        let _ = self.cancel_tx.send(true);
    }

    pub(crate) async fn wait(self) -> Result<(String, Ran)> {
        let _ = self.task.await;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let status = guard.status.clone();
        let ran = guard.result.take().ok_or("detached job produced no result")?;
        Ok((status, ran))
    }
}

#[cfg(test)]
mod local_tests {
    use super::*;
    use std::process::Stdio;

    #[tokio::test]
    async fn dropping_detached_job_handle_lets_child_finish_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("detached-done.txt");
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(format!(
                "sleep 0.25; printf 'finished-ok' > '{}'",
                marker.display()
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = cmd.spawn().unwrap();
        let job = supervise_detached_child(child, None, 10).unwrap();
        let state = Arc::clone(&job.state);
        assert_eq!(job.status(), "running");

        // Dropping the handle drops `cancel_tx`; the detached child must keep running and finish.
        drop(job);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let status = state.lock().unwrap().status.clone();
            if status != "running" {
                assert_eq!(status, "exited");
                let res = state.lock().unwrap().result.as_ref().unwrap().code;
                assert_eq!(res, Some(0));
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "detached job did not finish after handle drop"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(fs::read_to_string(&marker).unwrap(), "finished-ok");
    }

    #[tokio::test]
    async fn explicit_cancel_stops_detached_job_and_reaps_child() {
        let mut cmd = tokio::process::Command::new("/bin/sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = cmd.spawn().unwrap();
        let job = supervise_detached_child(child, None, 30).unwrap();
        let pid = job.pid;
        assert_eq!(job.status(), "running");
        job.cancel();
        let (status, _ran) = job.wait().await.unwrap();
        assert_eq!(status, "cancelled");
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, -1);
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn local_run_and_detached_fail_closed_without_linux_isolation() {
        let proj = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = proj.path().canonicalize().unwrap();
        let local = Local::pin(root.to_str().unwrap(), state.path()).unwrap();

        let argv = ["/bin/echo".to_owned(), "hello".to_owned()];
        let run_err = local.run(Program::Argv(&argv), 5).await.err().unwrap();
        assert!(
            run_err.to_string().contains("local isolation unavailable"),
            "unexpected run error: {run_err}"
        );

        let det_err = local
            .spawn_detached(Program::Argv(&argv), 5)
            .err()
            .unwrap();
        assert!(
            det_err.to_string().contains("local isolation unavailable"),
            "unexpected spawn_detached error: {det_err}"
        );
    }
}
