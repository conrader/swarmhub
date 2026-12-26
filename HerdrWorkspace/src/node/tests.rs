use super::*;
use auth::Node;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;

// get_envs() only reports explicit changes. Inspect the child to catch inheritance too.
async fn tailscale_env(is_macos: bool) -> Vec<u8> {
    let output = auth::tailscale_command_for("/usr/bin/env", &[], is_macos)
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    output.stdout
}

#[tokio::test]
async fn macos_tailscale_env_only_sets_cli_mode() {
    assert_eq!(tailscale_env(true).await, b"TAILSCALE_BE_CLI=1\n");
}

#[tokio::test]
async fn non_macos_tailscale_env_is_empty() {
    assert!(tailscale_env(false).await.is_empty());
}

#[test]
fn address_boundaries() {
    for ip in [
        "0.0.0.0",
        "::",
        "192.168.1.1",
        "10.0.0.1",
        "100.63.255.255",
        "100.128.0.0",
        "8.8.8.8",
        "fd7a:115c:a1e1::1",
        "::ffff:100.64.1.1",
        "127.0.0.1",
        "::1",
    ] {
        assert!(!auth::tailnet(ip.parse().unwrap()), "{ip}");
    }
    for ip in ["100.64.0.0", "100.127.255.255", "fd7a:115c:a1e0::1"] {
        assert!(auth::tailnet(ip.parse().unwrap()), "{ip}");
    }
}

fn fixture() -> tempfile::TempDir {
    // The node refuses a folder behind a link, and the temp folder of macOS is behind one.
    let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let path = dir.path();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    init(path).unwrap();
    // Fresh throwaway CA, same-CA unpinned leaf, and an unrelated client root. The openssl of macOS signs with
    // SHA-1 and spells the curve out unless told otherwise.
    let output=std::process::Command::new("sh").current_dir(path).arg("-ec").arg(r#"
umask 077
for ca in ca rogue; do
    openssl req -x509 -sha256 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -pkeyopt ec_param_enc:named_curve -nodes -days 1 -subj /CN=$ca -keyout $ca.key -out $ca.pem
done
for name in server client other rsi untrusted; do
    ca=ca
    if [ "$name" = untrusted ]; then ca=rogue; fi
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -pkeyopt ec_param_enc:named_curve -nodes -subj /CN=$name -keyout $name.key -out req
    printf "subjectAltName=IP:127.0.0.1\n" > ext
    openssl x509 -req -sha256 -in req -CA $ca.pem -CAkey $ca.key -CAcreateserial -days 1 -extfile ext -out $name.pem
done
openssl req -new -key server.key -subj /CN=reused -out req
openssl x509 -req -sha256 -in req -CA ca.pem -CAkey ca.key -CAcreateserial -days 1 -out reused.pem
"#).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pin = |name: &str| {
        digest(
            CertificateDer::from_pem_file(path.join(name))
                .unwrap()
                .as_ref(),
        )
    };
    let policy = json!({"bind":"127.0.0.1","node_id":"test","expires_at":now()+3600,
        "server_sha256":pin("server.pem"),"coordinator":{"node_id":"test","sha256":pin("client.pem")},
        "rsi":{"node_id":"test","sha256":pin("rsi.pem")}});
    let file = path.join("policy.json");
    fs::write(&file, policy.to_string()).unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    dir
}

#[test]
fn tailscale_requires_root_ownership_without_group_or_world_write() {
    assert!(auth::trusted_owner_and_mode(0, 0o755));
    assert!(!auth::trusted_owner_and_mode(501, 0o755));
    assert!(!auth::trusted_owner_and_mode(0, 0o775));
    assert!(!auth::trusted_owner_and_mode(0, 0o757));
}

#[test]
fn tailscale_path_prefers_first_trusted_executable_file() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    fs::write(&app, "").unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o777)).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&app, &link).unwrap();
    let candidates = [
        "tailscale",
        "/bin",
        "/etc/hosts",
        link.to_str().unwrap(),
        "/bin/sh",
        "/bin/ls",
    ];
    assert_eq!(auth::first_executable(&candidates[..4]), None);
    assert_eq!(
        auth::first_executable(&candidates),
        Some(fs::canonicalize("/bin/sh").unwrap())
    );
}

#[tokio::test]
async fn coordinator_and_rsi_pins_must_be_disjoint_during_rotation() {
    let dir = fixture();
    let path = dir.path();
    let file = path.join("policy.json");
    let mut policy: Value = serde_json::from_slice(&read(&file).unwrap()).unwrap();
    policy["rsi"]["node_id"] = json!("remote");
    for (role, pin) in [("coordinator", "aa"), ("rsi", "bb")] {
        policy[role]["previous"] = json!({"sha256":pin.repeat(32),"until":now()+60});
    }
    fs::write(&file, policy.to_string()).unwrap();
    Node::load(path).await.unwrap();

    for coordinator in ["/sha256", "/previous/sha256"] {
        for rsi in ["/sha256", "/previous/sha256"] {
            let mut changed = policy.clone();
            *changed["rsi"].pointer_mut(rsi).unwrap() =
                policy["coordinator"].pointer(coordinator).unwrap().clone();
            fs::write(&file, changed.to_string()).unwrap();
            assert!(
                Node::load(path).await.is_err(),
                "coordinator{coordinator} overlaps rsi{rsi}"
            );
        }
    }
}

#[tokio::test]
async fn same_node_roles_require_separate_pins_and_keys() {
    let dir = fixture();
    let path = dir.path();
    let file = path.join("policy.json");
    let mut policy: Value = serde_json::from_slice(&read(&file).unwrap()).unwrap();
    let node = Node::load(path).await.unwrap();
    let addr = "127.0.0.1:1234".parse().unwrap();
    let cert = |name: &str| CertificateDer::from_pem_file(path.join(name)).unwrap();
    let reused = cert("reused.pem");
    assert_ne!(digest(reused.as_ref()), node.policy.server_sha256);
    assert!(node.client_pin(&reused).is_err());
    for (role, name) in [("coordinator", "client.pem"), ("rsi", "rsi.pem")] {
        let pin = node.client_pin(&cert(name)).unwrap();
        assert_eq!(node.authorize(addr, &pin).await.unwrap(), role);
        for (field, bad) in [
            ("node_id", json!("")),
            ("sha256", policy["server_sha256"].clone()),
            (
                "previous",
                json!({"sha256":policy["server_sha256"],"until":now()+60}),
            ),
        ] {
            let mut changed = policy.clone();
            changed[role][field] = bad;
            fs::write(&file, changed.to_string()).unwrap();
            assert!(Node::load(path).await.is_err(), "{role} {field}");
        }
        fs::write(&file, policy.to_string()).unwrap();
    }
    policy["coordinator"]["node_id"] = json!("remote");
    fs::write(&file, policy.to_string()).unwrap();
    let remote = Node::load(path).await.unwrap();
    let pin = remote.client_pin(&cert("client.pem")).unwrap();
    assert!(remote.authorize(addr, &pin).await.is_err());
}

#[test]
fn local_tailscale_status_requires_running_owner_and_bound_ip() {
    let policy: auth::Policy = serde_json::from_value(json!({
        "bind":"100.64.0.1", "node_id":"local", "expires_at":now()+60,
        "server_sha256":"aa".repeat(32),
        "coordinator":{"node_id":"local","sha256":"bb".repeat(32)}
    }))
    .unwrap();
    let mut status =
        json!({"BackendState":"Running","Self":{"ID":"local","TailscaleIPs":["100.64.0.1"]}});
    policy.verify_local(&status).unwrap();
    status["Self"]["ID"] = json!("other");
    assert!(policy.verify_local(&status).is_err());
    status["Self"]["ID"] = json!("local");
    status["Self"]["TailscaleIPs"] = json!(["100.64.0.2"]);
    assert!(policy.verify_local(&status).is_err());
    status["Self"]["TailscaleIPs"] = json!(["100.64.0.1"]);
    status["BackendState"] = json!("Stopped");
    assert!(policy.verify_local(&status).is_err());
}

#[tokio::test]
async fn enrollment_fails_closed() {
    let dir = fixture();
    let path = dir.path();
    let file = path.join("policy.json");
    let policy: Value = serde_json::from_slice(&read(&file).unwrap()).unwrap();
    for (field, bad) in [
        ("node_id", json!("")),
        ("bind", json!("0.0.0.0")),
        ("bind", json!("192.168.0.1")),
        ("expires_at", json!(now())),
        ("server_sha256", json!("ff".repeat(32))),
        ("unexpected", json!(true)),
        ("rsi", policy["coordinator"].clone()),
    ] {
        let mut changed = policy.clone();
        changed[field] = bad;
        fs::write(&file, changed.to_string()).unwrap();
        assert!(Node::load(path).await.is_err(), "{field}");
    }
    let mut rotated = policy.clone();
    rotated["coordinator"]["previous"] = json!({"sha256":"aa".repeat(32),"until":now()+90000});
    fs::write(&file, rotated.to_string()).unwrap();
    assert!(Node::load(path).await.is_err());
    fs::write(&file, policy.to_string()).unwrap();
    fs::set_permissions(path.join("server.key"), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Node::load(path).await.is_err());
}

#[tokio::test]
async fn loopback_mtls() {
    let dir = fixture();
    let path = dir.path();
    let node = Node::load(path).await.unwrap();
    let public = node.signing.public_key().as_ref().to_vec();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(api::serve(listener, node));
    let client = |name: &str| client_for(path, name);
    let health = format!("{base}/health");
    for name in ["", "untrusted"] {
        assert!(client(name).get(&health).send().await.is_err(), "{name}");
    }
    assert_eq!(
        client("other").get(&health).send().await.unwrap().status(),
        403
    );
    let coordinator = client("client");
    for endpoint in ["hello", "health"] {
        let res = coordinator
            .get(format!("{base}/{endpoint}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let value: Value = serde_json::from_slice(&res.bytes().await.unwrap()).unwrap();
        assert_eq!(value["node_id"], "test");
        assert_eq!(value["ready"], true);
        assert_eq!(
            value["capabilities"],
            json!([
                "hello",
                "health",
                "telemetry",
                "projects_v1",
                "jobs_v1",
                "leases_v1"
            ])
        );
        assert_eq!(value["protocol_max"], 1);
    }
    for name in ["projects", "jobs", "leases"] {
        assert_eq!(
            coordinator
                .get(format!("{base}/{name}"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }
    assert_eq!(
        coordinator.post(&health).send().await.unwrap().status(),
        405
    );
    assert_eq!(
        coordinator
            .get(&health)
            .body("bad")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let rsi = client("rsi");
    for endpoint in [
        "projects/p/check",
        "projects/p/run",
        "projects/p/read",
        "projects/p/write",
        "projects/p/edit",
        "jobs",
        "jobs/x/cancel",
        "leases/acquire",
        "leases/renew",
        "leases/release",
    ] {
        assert_eq!(
            rsi.post(format!("{base}/{endpoint}"))
                .body("bad")
                .send()
                .await
                .unwrap()
                .status(),
            403,
            "{endpoint}"
        );
    }
    for endpoint in ["jobs/x", "jobs/x/events", "jobs/x/result"] {
        assert_eq!(
            rsi.get(format!("{base}/{endpoint}"))
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
    }
    for sequence in 1..=2 {
        let res = rsi.get(format!("{base}/telemetry")).send().await.unwrap();
        assert_eq!(res.status(), 200);
        let value: Value = serde_json::from_slice(&res.bytes().await.unwrap()).unwrap();
        let sample = &value["sample"];
        assert_eq!(sample["sequence"], sequence);
        assert_eq!(sample["stale_after_seconds"], 90);
        assert_eq!(sample["capacity"]["heavy_slots"], 0);
        let sig = STANDARD
            .decode(value["signature"].as_str().unwrap())
            .unwrap();
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &public)
            .verify(&serde_json::to_vec(sample).unwrap(), &sig)
            .unwrap();
    }
    assert_eq!(
        std::sync::Arc::new(Node::load(path).await.unwrap())
            .sample()
            .await
            .unwrap()["sample"]["sequence"],
        3
    );
    fs::remove_file(path.join("policy.json")).unwrap();
    assert_eq!(rsi.get(&health).send().await.unwrap().status(), 403);
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn existing_key_never_resets_missing_sequence() {
    let dir = fixture();
    let path = dir.path();
    let node = std::sync::Arc::new(Node::load(path).await.unwrap());
    let seq = path.join("sequence");
    assert_eq!(read(&seq).unwrap(), b"0");
    assert_eq!(node.sample().await.unwrap()["sample"]["sequence"], 1);
    fs::remove_file(&seq).unwrap();
    assert!(node.sample().await.is_err());
    assert!(init(path).is_err());
    assert!(Node::load(path).await.is_err());
    assert!(!seq.exists());
    assert_eq!(
        signing_key(path).unwrap().public_key().as_ref(),
        node.signing.public_key().as_ref()
    );
}

#[test]
fn sampling_leaves_sequence_io_to_the_blocking_pool() {
    let dir = fixture();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let node = std::sync::Arc::new(Node::load(dir.path()).await.unwrap());
            // Occupy the only blocking worker before polling the sample.
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let worker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            ready.await.unwrap();
            let mut sample = std::pin::pin!(node.sample());
            assert!(futures_util::poll!(&mut sample).is_pending());
            assert_eq!(telemetry::last_sequence(dir.path()).unwrap(), 0);
            release.send(()).unwrap();
            worker.await.unwrap();
            assert_eq!(sample.await.unwrap()["sample"]["sequence"], 1);
        });
}

fn client_for(path: &Path, name: &str) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(12))
        .add_root_certificate(
            reqwest::Certificate::from_pem(&read(&path.join("ca.pem")).unwrap()).unwrap(),
        );
    if !name.is_empty() {
        let mut pem = read(&path.join(format!("{name}.pem"))).unwrap();
        pem.extend(read(&path.join(format!("{name}.key"))).unwrap());
        builder = builder.identity(reqwest::Identity::from_pem(&pem).unwrap());
    }
    builder.build().unwrap()
}

struct Server {
    _state: tempfile::TempDir,
    project: tempfile::TempDir,
    base: String,
    client: reqwest::Client,
    revision: String,
    task: tokio::task::JoinHandle<Result<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn new(shell: &str) -> Self {
        let state = fixture();
        let project = tempfile::tempdir().unwrap();
        let file = state.path().join("policy.json");
        let mut policy: Value = serde_json::from_slice(&read(&file).unwrap()).unwrap();
        policy["projects"] = json!({"p":{"root":project.path().canonicalize().unwrap(),"reviewed_shell_sha256":digest(shell.as_bytes())}});
        policy["lease_limits"] = json!({"heavy_build":1});
        fs::write(file, policy.to_string()).unwrap();
        let node = Node::load(state.path()).await.unwrap();
        let revision = node.revision.clone();
        let client = client_for(state.path(), "client");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("https://{}/v1", listener.local_addr().unwrap());
        let task = tokio::spawn(api::serve(listener, node));
        Self {
            _state: state,
            project,
            base,
            client,
            revision,
            task,
        }
    }

    async fn restart(&mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
        let node = Node::load(self._state.path()).await.unwrap();
        self.revision = node.revision.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        self.base = format!("https://{}/v1", listener.local_addr().unwrap());
        self.task = tokio::spawn(api::serve(listener, node));
    }
    async fn set_limit(&mut self, limit: u32) {
        let file = self._state.path().join("policy.json");
        let mut policy: Value = serde_json::from_slice(&read(&file).unwrap()).unwrap();
        policy["lease_limits"]["heavy_build"] = json!(limit);
        fs::write(file, policy.to_string()).unwrap();
        self.restart().await;
    }

    fn envelope(&self, id: &str, payload: Value) -> Value {
        json!({"request_id":id,"workspace":"workspace","principal":"owner","project_id":"p",
            "deadline":now()+60,"policy_sha256":self.revision,"body_sha256":digest(&serde_json::to_vec(&payload).unwrap()),"payload":payload})
    }
    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}/{path}", self.base))
            .header("connection", "close")
            .body(body.to_string())
            .send()
            .await
            .unwrap()
    }
    async fn call(&self, path: &str, id: &str, payload: Value, status: u16) -> Value {
        let response = self.post(path, self.envelope(id, payload)).await;
        assert_eq!(response.status(), status, "{path} {id}");
        serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
    }
    async fn acquire(&self) -> Value {
        let lease = self
            .call(
                "leases/acquire",
                "acquire",
                json!({"class":"heavy_build"}),
                200,
            )
            .await;
        json!({"lease_id":lease["lease_id"],"fencing_epoch":lease["fencing_epoch"]})
    }
    fn get_as(&self, path: &str, principal: &str) -> reqwest::RequestBuilder {
        self.client
            .get(format!("{}/{path}", self.base))
            .header("X-Workspace", "workspace")
            .header("X-Principal", principal)
            .header("X-Project-Id", "p")
    }
    async fn get(&self, path: &str, after: Option<u64>) -> Value {
        let mut req = self.get_as(path, "owner");
        if let Some(n) = after {
            req = req.header("Last-Event-ID", n)
        }
        let response = req.send().await.unwrap();
        assert_eq!(response.status(), 200);
        serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
    }
    async fn wait(&self, path: &str, state: &str) -> Value {
        let until = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let v = self.get(path, None).await;
            if v["state"] == state {
                return v;
            }
            assert!(
                std::time::Instant::now() < until && v["state"] != "unknown",
                "{v}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[tokio::test]
async fn confined_project_operations_and_envelope() {
    let s = Server::new("").await;
    let root = s.project.path();
    fs::create_dir(root.join("sub")).unwrap();
    std::os::unix::fs::symlink("/", root.join("link")).unwrap();
    std::os::unix::net::UnixListener::bind(root.join("socket")).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(root.join("fifo"))
            .status()
            .unwrap()
            .success()
    );
    s.call("projects/p/check", "check", json!({}), 200).await;
    for path in [
        "/etc/passwd",
        "sub/../file",
        "link/etc/passwd",
        "link",
        "fifo",
        "socket",
    ] {
        s.call("projects/p/read", "read", json!({"path":path}), 400)
            .await;
        s.call(
            "projects/p/write",
            "bad",
            json!({"path":path,"text":"test"}),
            400,
        )
        .await;
    }
    let body = json!({"path":"sub/file","text":"aaa\nb\nc\n"});
    let mut bad = s.envelope("bad", body.clone());
    bad["deadline"] = json!(now() - 1);
    assert_eq!(s.post("projects/p/write", bad).await.status(), 400);
    let mut bad = s.envelope("bad", body.clone());
    bad["body_sha256"] = json!("0".repeat(64));
    assert_eq!(s.post("projects/p/write", bad).await.status(), 400);
    assert_eq!(
        s.post("projects/p/write", json!("x".repeat(1024 * 1024)))
            .await
            .status(),
        413
    );
    assert!(!root.join("sub/file").exists());
    let write = s.call("projects/p/write", "write", body.clone(), 200).await;
    let read = s
        .call(
            "projects/p/read",
            "read",
            json!({"path":"sub/file","offset":2,"limit":1}),
            200,
        )
        .await;
    assert_eq!(read["text"], "b\n");
    assert_eq!(read["sha256"], write["sha256"]);
    s.call(
        "projects/p/write",
        "large",
        json!({"path":"sub/file","text":"x".repeat(131073)}),
        400,
    )
    .await;
    s.call(
        "projects/p/write",
        "stale",
        json!({"path":"sub/file","text":"bad","expected_sha256":"stale"}),
        409,
    )
    .await;
    s.call(
        "projects/p/edit",
        "multiple",
        json!({"path":"sub/file","edits":[["aa","x"]]}),
        409,
    )
    .await;
    let edited = s
        .call(
            "projects/p/edit",
            "edit",
            json!({"path":"sub/file","edits":[["b","next"]],"expected_sha256":read["sha256"]}),
            200,
        )
        .await;
    assert_eq!(edited["sha256"], digest(b"aaa\nnext\nc\n"));
    assert_eq!(
        s.call("projects/p/write", "write", body.clone(), 200).await,
        write
    );
    fs::hard_link(root.join("sub/file"), root.join("other")).unwrap();
    s.call("projects/p/write", "hard", body, 400).await;
    assert_eq!(
        fs::read_to_string(root.join("other")).unwrap(),
        "aaa\nnext\nc\n"
    );
}

#[tokio::test]
async fn lease_contention_and_reconciliation() {
    let s = Server::new("").await;
    let responses = futures_util::future::join_all((0..100).map(|i| {
        let body = s.envelope(&format!("take-{i}"), json!({"class":"heavy_build"}));
        s.post("leases/acquire", body)
    }))
    .await;
    let mut winners = vec![];
    for res in responses {
        match res.status().as_u16() {
            409 => (),
            200 => {
                winners.push(serde_json::from_slice::<Value>(&res.bytes().await.unwrap()).unwrap())
            }
            other => panic!("unexpected {other}"),
        }
    }
    assert_eq!(winners.len(), 1);
    let first = &winners[0];
    let epoch = first["fencing_epoch"].as_i64().unwrap();
    let token = json!({"lease_id":first["lease_id"],"fencing_epoch":epoch});
    s.call(
        "leases/renew",
        "wrong",
        json!({"lease_id":first["lease_id"],"fencing_epoch":epoch+1}),
        409,
    )
    .await;
    s.call("leases/renew", "renew", token.clone(), 200).await;
    s.call("leases/release", "release", token.clone(), 200)
        .await;
    let db = jobs::db(s._state.path()).unwrap();
    db.execute(
        "INSERT INTO jobs(id,boot,state,owner) VALUES('prior','prior-boot','running',?)",
        [json!(["workspace", "owner", "p"]).to_string()],
    )
    .unwrap();
    let node = Node::load(s._state.path()).await.unwrap();
    jobs::initialize(&node).unwrap();
    assert_eq!(s.get("jobs/prior", None).await["state"], "unknown");
    let next = s.acquire().await;
    assert!(next["fencing_epoch"].as_i64().unwrap() > epoch);
    s.call("leases/renew", "stale", token, 409).await;
    db.execute("UPDATE leases SET expires=0", []).unwrap();
    s.call("leases/renew", "expired", next, 409).await;
}

#[tokio::test]
async fn command_policy_and_unsupported_host_rejection() {
    let s = Server::new("true").await;
    let lease = s.acquire().await;
    s.call(
        "projects/p/run",
        "bad",
        json!({"lease":lease,"shell":"echo changed"}),
        400,
    )
    .await;
    if !cfg!(target_os = "linux") || !Path::new("/usr/bin/bwrap").is_file() {
        s.call(
            "jobs",
            "unsupported",
            json!({"argv":["true"],"lease":lease}),
            400,
        )
        .await;
    }
}

fn bwrap_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let available = *AVAILABLE.get_or_init(|| {
        cfg!(target_os = "linux")
            && std::process::Command::new("/usr/bin/bwrap")
                .args(["--unshare-all", "--ro-bind", "/", "/", "/usr/bin/true"])
                .status()
                .is_ok_and(|s| s.success())
    });
    if !available {
        assert!(
            env::var_os("NODE_REQUIRE_BWRAP").is_none(),
            "required bwrap probe failed"
        );
        eprintln!("skipping execution test: bwrap namespaces unavailable");
    }
    available
}

#[tokio::test]
async fn durable_job_replay_output_and_resume() {
    if !bwrap_available() {
        return;
    }
    let s = Server::new("").await;
    let lease = s.acquire().await;
    let body = json!({"argv":["/usr/bin/head","-c","400000","/dev/zero"],"lease":lease});
    let handle = s.call("jobs", "launch", body.clone(), 200).await;
    assert_eq!(handle, s.call("jobs", "launch", body, 200).await);
    s.call("jobs", "launch", json!({"argv":["id"],"lease":lease}), 409)
        .await;
    let path = format!("jobs/{}", handle["job_id"].as_str().unwrap());
    s.wait(&path, "exited").await;
    let result = s.get(&format!("{path}/result"), None).await;
    let events = s.get(&format!("{path}/events"), None).await;
    assert_eq!(result["exit_code"], 0, "{events}");
    assert_eq!(result["truncated"], true);
    assert_eq!(result["stdout_sha256"], digest(&vec![0; 400000]));
    let list = events["events"].as_array().unwrap();
    let mut offset = 0;
    for event in list {
        assert_eq!(event["offset"], offset);
        let data = STANDARD.decode(event["data"].as_str().unwrap()).unwrap();
        assert_eq!(event["sha256"], digest(&data));
        offset += data.len();
    }
    assert_eq!(offset, 256 * 1024);
    let seq = list[0]["seq"].as_u64().unwrap();
    let resume = s.get(&format!("{path}/events"), Some(seq)).await;
    assert_eq!(resume["events"], json!(&list[1..]));
    assert_eq!(
        resume,
        s.get(&format!("{path}/events?after_seq={seq}"), None).await
    );
}

#[tokio::test]
async fn cancel_group_and_hold_expired_capacity() {
    if !bwrap_available() {
        return;
    }
    let line = "trap '' TERM; (trap '' TERM; exec sleep 60) & echo ready >&2; wait";
    let s = Server::new(line).await;
    let lease = s.acquire().await;
    let job = s
        .call(
            "projects/p/run",
            "start",
            json!({"lease":lease,"shell":line}),
            200,
        )
        .await;
    let path = format!("jobs/{}", job["job_id"].as_str().unwrap());
    let running = s.wait(&path, "running").await;
    let pid = running["pid"].as_i64().unwrap() as i32;
    assert_eq!(running["pgid"], pid);
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let e = s.get(&format!("{path}/events"), None).await;
        if let Some(data) = e["events"][0]["data"].as_str() {
            assert_eq!(STANDARD.decode(data).unwrap(), b"ready\n");
            break;
        }
        assert!(std::time::Instant::now() < until, "{e}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    s.call("leases/release", "occupied", lease, 409).await;
    jobs::db(s._state.path())
        .unwrap()
        .execute("UPDATE leases SET expires=0", [])
        .unwrap();
    s.call(
        "leases/acquire",
        "busy",
        json!({"class":"heavy_build"}),
        409,
    )
    .await;
    let cancel = format!("{path}/cancel");
    let mut wrong = s.envelope("wrong", json!({}));
    wrong["principal"] = json!("different");
    assert!(!s.post(&cancel, wrong).await.status().is_success());
    let began = std::time::Instant::now();
    s.call(&cancel, "cancel", json!({}), 200).await;
    assert_eq!(s.get(&path, None).await["state"], "cancelled");
    assert!(began.elapsed() < Duration::from_secs(10));
    assert_eq!(unsafe { libc::kill(-pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    s.call(
        "leases/acquire",
        "free",
        json!({"class":"heavy_build"}),
        200,
    )
    .await;
}

#[tokio::test]
async fn detached_supervisor_survives_daemon_restart_and_times_out() {
    if !bwrap_available() {
        return;
    }
    let line = "test -z \"$HOME$SSH_AUTH_SOCK$NODE_TEST_CHILD\" && test ! -e /root && touch started && exec sleep 30";
    let mut s = Server::new(line).await;
    let lease = s.acquire().await;
    let body = json!({"lease":lease,"shell":line,"seconds":2});
    let handle = s.call("jobs", "submit", body.clone(), 200).await;
    let path = format!("jobs/{}", handle["job_id"].as_str().unwrap());
    s.wait(&path, "running").await;
    s.restart().await;
    assert_eq!(s.call("jobs", "submit", body, 200).await, handle);
    s.wait(&path, "timed_out").await;
    assert!(s.project.path().join("started").exists());
    s.call("leases/release", "release", lease, 200).await;
}

async fn inject_receipt_failure(s: &Server) -> (PathBuf, rusqlite::Connection) {
    // Wait for the server to initialize the ledger before installing the trigger.
    s.get("hello", None).await;
    let file = s.project.path().join("file");
    fs::write(&file, "a").unwrap();
    let db = jobs::db(s._state.path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_receipt BEFORE UPDATE OF response ON requests
        BEGIN SELECT RAISE(ABORT,'injected receipt failure'); END;",
    )
    .unwrap();
    (file, db)
}

#[tokio::test]
async fn pending_edit_recovers_without_reapplying() {
    let s = Server::new("").await;
    let (file, db) = inject_receipt_failure(&s).await;
    let edit = json!({"path":"file","edits":[["a","ab"]]});
    let state = || {
        db.query_row(
            "SELECT state FROM mutations WHERE request_id='edit'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    s.call("projects/p/edit", "edit", edit.clone(), 503).await;
    assert_eq!(fs::read(&file).unwrap(), b"ab");
    assert_eq!(state(), "pending");
    db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    let inode = fs::metadata(&file).unwrap().ino();
    let result = s.call("projects/p/edit", "edit", edit.clone(), 200).await;
    assert_eq!(state(), "committed");
    assert_eq!(result, json!({"bytes":2,"sha256":digest(b"ab")}));
    assert_eq!(s.call("projects/p/edit", "edit", edit, 200).await, result);
    assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
    assert_eq!(fs::read(&file).unwrap(), b"ab");
}

#[tokio::test]
async fn pending_edit_with_changed_target_fails_closed() {
    let s = Server::new("").await;
    let (file, db) = inject_receipt_failure(&s).await;
    let edit = json!({"path":"file","edits":[["a","ab"]]});
    s.call("projects/p/edit", "edit", edit.clone(), 503).await;
    db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    fs::write(&file, "a").unwrap();
    s.call("projects/p/edit", "edit", edit, 409).await;
    assert_eq!(fs::read(&file).unwrap(), b"a");
}

#[tokio::test]
async fn active_job_blocks_write_and_edit_until_cleanup() {
    if !bwrap_available() {
        return;
    }
    let s = Server::new("").await;
    let lease = s.acquire().await;
    let job = s
        .call(
            "jobs",
            "start",
            json!({"argv":["/bin/sleep","30"],"lease":lease}),
            200,
        )
        .await;
    let path = format!("jobs/{}", job["job_id"].as_str().unwrap());
    s.wait(&path, "running").await;
    let file = s.project.path().join("file");
    fs::write(&file, "a").unwrap();
    let write = json!({"path":"file","text":"a"});
    let edit = json!({"path":"file","edits":[["a","ab"]]});
    s.call("projects/p/write", "write", write.clone(), 409)
        .await;
    s.call("projects/p/edit", "edit", edit.clone(), 409).await;
    s.call(&format!("{path}/cancel"), "cancel", json!({}), 200)
        .await;
    s.wait(&path, "cancelled").await;
    s.call("projects/p/write", "write", write, 200).await;
    s.call("projects/p/edit", "edit", edit, 200).await;
    assert_eq!(fs::read(&file).unwrap(), b"ab");
}

#[tokio::test]
async fn cached_writer_rechecks_ledger_permissions() {
    let s = Server::new("").await;
    let lease = s.acquire().await;
    let ledger = s._state.path().join("jobs/ledger.sqlite3");
    let link = s._state.path().join("alias");
    fs::hard_link(&ledger, &link).unwrap();
    s.call("leases/release", "release", lease.clone(), 400).await;
    fs::remove_file(link).unwrap();
    s.call("leases/release", "release", lease, 200).await;
}

#[tokio::test]
async fn supervisor_registration_and_receipt_roll_back_together() {
    if !bwrap_available() {
        return;
    }
    let s = Server::new("").await;
    let lease = s.acquire().await;
    let db = jobs::db(s._state.path()).unwrap();
    // Fail COMMIT after the supervisor is spawned and its identity recorded.
    db.execute_batch(
        "CREATE TABLE reject_start(id TEXT REFERENCES requests(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER reject_start AFTER UPDATE OF state ON jobs WHEN NEW.state='starting'
         BEGIN INSERT INTO reject_start VALUES('missing'); END;",
    )
    .unwrap();
    let body = json!({"lease":lease,"argv":["touch","started"]});
    s.call("jobs", "submit", body, 503).await;
    let counts: (i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM requests WHERE id='submit'),
                    (SELECT count(*) FROM jobs), (SELECT count(*) FROM leases WHERE job IS NULL)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(counts, (0, 0, 1));
    s.call("leases/release", "release", lease, 200).await;
    let reaped = s._state.path().join("supervisor-reaped");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !reaped.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("supervisor did not exit successfully on empty gate EOF");
    assert!(!s.project.path().join("started").exists());
}

#[tokio::test]
async fn reaper_failure_rolls_back_and_keeps_writer_usable() {
    if !bwrap_available() {
        return;
    }
    let s = Server::new("").await;
    let lease = s.acquire().await;
    let failure = s._state.path().join("fail-reaper");
    fs::write(&failure, []).unwrap();
    let body = json!({"lease":lease,"argv":["true"]});
    s.call("jobs", "submit", body.clone(), 400).await;
    fs::remove_file(failure).unwrap();
    let job = s.call("jobs", "submit", body, 200).await;
    let path = format!("jobs/{}", job["job_id"].as_str().unwrap());
    s.wait(&path, "exited").await;
}

#[tokio::test]
async fn spawn_failure_releases_capacity_immediately() {
    let s = Server::new("").await;
    let lease = s.acquire().await;
    let node = Node::load(s._state.path()).await.unwrap();
    let db = jobs::db(s._state.path()).unwrap();
    db.execute(
        "INSERT INTO jobs(id,state,owner) VALUES('job','accepted',?)",
        [json!(["workspace", "owner", "p"]).to_string()],
    )
    .unwrap();
    db.execute(
        "UPDATE leases SET job='job' WHERE id=?",
        [lease["lease_id"].as_str().unwrap()],
    )
    .unwrap();
    let err = jobs::simulate_spawn_failure(&db, &node, "job".into()).unwrap_err();
    assert_eq!(
        err.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(s.get("jobs/job", None).await["state"], "failed");
    s.call(
        "leases/acquire",
        "again",
        json!({"class":"heavy_build"}),
        200,
    )
    .await;
}

#[tokio::test]
async fn revised_limits_reject_renewal_and_admission() {
    let mut s = Server::new("").await;
    s.set_limit(2).await;
    let lease = s.acquire().await;
    let other = s
        .call(
            "leases/acquire",
            "other",
            json!({"class":"heavy_build"}),
            200,
        )
        .await;
    let run = json!({"argv":["true"],"lease":lease});
    s.set_limit(1).await;
    s.call("leases/renew", "renew", lease.clone(), 409).await;
    s.call("jobs", "run", run.clone(), 409).await;
    s.call(
        "leases/release",
        "release",
        json!({"lease_id":other["lease_id"],"fencing_epoch":other["fencing_epoch"]}),
        200,
    )
    .await;
    s.call("leases/renew", "within", lease.clone(), 200).await;
    s.set_limit(0).await;
    s.call("leases/renew", "disabled", lease, 409).await;
    s.call("projects/p/run", "disabled-run", run, 409).await;
}

#[test]
fn same_inode_content_change_before_rename_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, "a").unwrap();
    let result = projects::file(
        fs::File::open(dir.path()).unwrap(),
        "edit",
        json!({"path":"file","edits":[["a","ab"]]}),
        |_, before, _| {
            assert_eq!(before, Some(digest(b"a").as_str()));
            fs::write(&path, "b")?;
            Ok(())
        },
    );
    assert_eq!(result.unwrap_err().to_string(), "target_changed");
    assert_eq!(fs::read(path).unwrap(), b"b");
}

#[tokio::test]
async fn policy_rejects_duplicate_and_nested_roots() {
    let state = fixture();
    let file = state.path().join("policy.json");
    let mut policy: Value = serde_json::from_slice(&read(&file).unwrap()).unwrap();
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let child = root.join("child");
    fs::create_dir(&child).unwrap();
    for (a, b) in [(&root, &root), (&root, &child), (&child, &root)] {
        policy["projects"] = json!({"a":{"root":a},"b":{"root":b}});
        fs::write(&file, policy.to_string()).unwrap();
        assert_eq!(
            Node::load(state.path()).await.err().unwrap().to_string(),
            "overlapping project roots"
        );
    }
}

#[tokio::test]
async fn missing_job_routes_return_not_found() {
    let s = Server::new("").await;
    for suffix in ["", "/events", "/result"] {
        let response = s
            .get_as(&format!("jobs/nonexistent{suffix}"), "owner")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        let body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(body["error"], "not_found");
    }
    assert_eq!(
        s.call("jobs/nonexistent/cancel", "cancel", json!({}), 404)
            .await["error"],
        "not_found"
    );
}

#[tokio::test]
async fn separate_leases_cannot_share_an_occupied_project() {
    if !bwrap_available() {
        return;
    }
    let mut s = Server::new("").await;
    s.set_limit(2).await;
    let first = s.acquire().await;
    let second = s
        .call(
            "leases/acquire",
            "second",
            json!({"class":"heavy_build"}),
            200,
        )
        .await;
    let job = s
        .call(
            "jobs",
            "start",
            json!({"argv":["sleep","30"],"lease":first}),
            200,
        )
        .await;
    let id = job["job_id"].as_str().unwrap();
    let path = format!("jobs/{id}");
    s.wait(&path, "running").await;
    let next = json!({"argv":["false"],"lease":{"lease_id":second["lease_id"],"fencing_epoch":second["fencing_epoch"]}});
    assert_eq!(
        s.call("jobs", "next", next.clone(), 409).await["error"],
        "project_busy"
    );
    let db = jobs::db(s._state.path()).unwrap();
    db.execute("UPDATE jobs SET state='unknown' WHERE id=?", [id])
        .unwrap();
    db.execute("UPDATE leases SET expires=0 WHERE job=?", [id])
        .unwrap();
    assert_eq!(
        s.call("projects/p/run", "retry", next.clone(), 409).await["error"],
        "project_busy"
    );
    db.execute("UPDATE jobs SET state='running' WHERE id=?", [id])
        .unwrap();
    s.call(&format!("{path}/cancel"), "cancel", json!({}), 200)
        .await;
    let second_job = s.call("jobs", "next", next, 200).await;
    let result = s
        .wait(
            &format!("jobs/{}", second_job["job_id"].as_str().unwrap()),
            "exited",
        )
        .await;
    assert_eq!(result["exit_code"], 1);
    s.call(
        "leases/release",
        "release",
        json!({"lease_id":second["lease_id"],"fencing_epoch":second["fencing_epoch"]}),
        200,
    )
    .await;
}

#[tokio::test]
async fn removed_project_allows_only_owned_job_reads_and_cleanup() {
    if !bwrap_available() {
        return;
    }
    let mut s = Server::new("").await;
    let lease = s.acquire().await;
    let run = json!({"argv":["sleep","30"],"lease":lease});
    let job = s.call("jobs", "start", run.clone(), 200).await;
    let path = format!("jobs/{}", job["job_id"].as_str().unwrap());
    s.wait(&path, "running").await;
    let file = s._state.path().join("policy.json");
    let mut policy: Value = serde_json::from_slice(&read(&file).unwrap()).unwrap();
    policy["projects"] = json!({});
    fs::write(file, policy.to_string()).unwrap();
    s.restart().await;
    s.call("jobs", "new", run, 404).await;
    s.call(
        "projects/p/write",
        "write",
        json!({"path":"x","text":"x"}),
        404,
    )
    .await;
    assert_eq!(s.get(&path, None).await["state"], "running");
    s.get(&format!("{path}/events"), None).await;
    let cancel = format!("{path}/cancel");
    let mut wrong = s.envelope("wrong", json!({}));
    wrong["principal"] = json!("other");
    assert_eq!(s.post(&cancel, wrong).await.status(), 404);
    s.call(&cancel, "cancel", json!({}), 200).await;
    assert_eq!(
        s.get(&format!("{path}/result"), None).await["state"],
        "cancelled"
    );
    for suffix in ["", "/events", "/result"] {
        let response = s
            .get_as(&format!("{path}{suffix}"), "other")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
    }
    let mut wrong = s.envelope("wrong-release", lease.clone());
    wrong["workspace"] = json!("other");
    assert_eq!(s.post("leases/release", wrong).await.status(), 409);
    s.call("leases/release", "release", lease, 200).await;
}

#[tokio::test]
async fn sandbox_setup_failure_invalidates_lease() {
    if !bwrap_available() {
        return;
    }
    let s = Server::new("").await;
    let lease = s.acquire().await;
    let node = Node::load(s._state.path()).await.unwrap();
    let env = serde_json::from_value(
        s.envelope("start", json!({"lease":lease,"argv":["touch","started"]})),
    )
    .unwrap();
    let mut db = jobs::db(s._state.path()).unwrap();
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let mut launch = jobs::reserve(&tx, &node, &env, &node.policy.projects["p"]).unwrap();
    launch.fail_setup = true;
    let path = format!("jobs/{}", launch.id);
    jobs::start(tx, launch).unwrap().release(&db).unwrap();
    let result = s.wait(&path, "failed").await;
    assert_eq!(result["error"], "launch_failed_before_execution");
    assert!(!s.project.path().join("started").exists());
    s.call("leases/renew", "renew", lease, 409).await;
    s.call(
        "leases/acquire",
        "again",
        json!({"class":"heavy_build"}),
        200,
    )
    .await;
}

mod coordinator {
    use super::*;
    use crate::{
        core::Program,
        machines::transport::{Change, ProjectTransport, Route},
    };
    use client::{Enrollment, Local, NodeClient};

    impl Server {
        fn enrollment(&self) -> Enrollment {
            Enrollment {
                host: "fixture".into(),
                ip: "127.0.0.1".parse().unwrap(),
                node_id: "test".into(),
                server_sha256: digest(
                    CertificateDer::from_pem_file(self._state.path().join("server.pem"))
                        .unwrap()
                        .as_ref(),
                ),
                capabilities: vec![],
            }
        }
        fn port(&self) -> u16 {
            reqwest::Url::parse(&self.base).unwrap().port().unwrap()
        }
        async fn coordinator(&self, node: &Enrollment, port: u16) -> Result<NodeClient> {
            NodeClient::connect(
                self._state.path(),
                node,
                port,
                "p",
                "heavy_build",
                "workspace",
                "launch",
            )
            .await
        }
        async fn route(&self) -> Route<'static> {
            Route::Node(
                self.coordinator(&self.enrollment(), self.port())
                    .await
                    .unwrap(),
            )
        }
    }

    #[tokio::test]
    async fn node_matches_local_and_guards_changes() {
        let s = Server::new("").await;
        let root = s.project.path().canonicalize().unwrap();
        let fixture = root.join("fixed");
        fs::write(&fixture, "alpha\nbeta\ngamma\n").unwrap();
        fs::set_permissions(&fixture, fs::Permissions::from_mode(0o444)).unwrap();
        let local = Route::Local(Local::pin(root.to_str().unwrap(), s._state.path()).unwrap());
        let node = s.route().await;
        for r in [&node, &local] {
            r.check().await.unwrap();
        }
        for offset in [None, Some(2), Some(8)] {
            let a = local
                .project_read(None, "", "fixed", offset, Some(2))
                .await
                .unwrap();
            let b = node
                .project_read(None, "", "fixed", offset, Some(2))
                .await
                .unwrap();
            assert_eq!(
                (a.first, a.last, a.lines, a.text),
                (b.first, b.last, b.lines, b.text)
            );
        }
        for (r, file) in [(&node, "remote"), (&local, "local")] {
            let m = r.change(file, Change::Write("abc"), None).await.unwrap();
            assert_eq!(m.sha256, digest(b"abc"));
            let edit = [("b".into(), "B".into())];
            r.change(file, Change::Edit(&edit), Some(&m.sha256))
                .await
                .unwrap();
            assert!(
                r.change(
                    file,
                    Change::Edit(&[("a".into(), "A".into())]),
                    Some(&m.sha256)
                )
                .await
                .is_err()
            );
            assert_eq!(fs::read(root.join(file)).unwrap(), b"aBc");
        }
    }

    #[tokio::test]
    async fn identity_and_lease_denials_stop_execution() {
        let s = Server::new("").await;
        let mut n = s.enrollment();
        n.server_sha256 = "0".repeat(64);
        assert!(s.coordinator(&n, s.port()).await.is_err());
        let mut n = s.enrollment();
        n.node_id = "other".into();
        assert!(s.coordinator(&n, s.port()).await.is_err());
        let r = s.route().await;
        let Route::Node(c) = &r else { unreachable!() };
        c.health().await.unwrap();
        let lease = c.acquire().await.unwrap();
        c.renew(&lease).await.unwrap();
        let argv = ["touch".into(), "denied".into()];
        assert!(
            r.project_run(Some("legacy"), "/", Program::Argv(&argv), 10)
                .await
                .is_err()
        );
        jobs::db(s._state.path())
            .unwrap()
            .execute("UPDATE leases SET expires=0", [])
            .unwrap();
        assert!(c.renew(&lease).await.is_err());
        assert!(c.submit(&lease, Program::Argv(&argv), 10).await.is_err());
        assert!(!s.project.path().join("denied").exists());
    }

    #[tokio::test]
    async fn node_deadline_preserves_exit_that_beat_cancellation() {
        if !bwrap_available() {
            return;
        }
        let line = "printf done; printf warning >&2";
        let s = Server::new(line).await;
        let c = s.coordinator(&s.enrollment(), s.port()).await.unwrap();
        let lease = c.acquire().await.unwrap();
        let start = std::time::Instant::now();
        let id = c.submit(&lease, Program::Line(line), 10).await.unwrap();
        // Force the ordering where exit commits before the deadline handler cancels.
        tokio::time::timeout(Duration::from_secs(15), async {
            while c.status(&id).await.unwrap().state != "exited" {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.unwrap();
        let ran = c.after_deadline(&id, &lease, start).await.unwrap();
        c.release(&lease).await.unwrap();
        assert!(!ran.timed_out);
        assert_eq!(ran.code, Some(0));
        assert_eq!(STANDARD.decode(ran.stdout).unwrap(), b"done");
        assert_eq!(STANDARD.decode(ran.stderr).unwrap(), b"warning");
    }

    #[tokio::test]
    async fn isolated_run_and_caller_cancellation() {
        if !bwrap_available() {
            return;
        }
        let line = "printf out; printf err >&2; exit 7";
        let s = Server::new(line).await;
        let r = s.route().await;
        assert!(
            r.project_run(None, "", Program::Line("echo unreviewed"), 5)
                .await
                .is_err()
        );
        let result = r
            .project_run(None, "", Program::Line(line), 10)
            .await
            .unwrap();
        assert_eq!(result.code, Some(7));
        assert_eq!(STANDARD.decode(result.stdout).unwrap(), b"out");
        assert_eq!(STANDARD.decode(result.stderr).unwrap(), b"err");
        let local = Route::Local(
            Local::pin(
                s.project.path().canonicalize().unwrap().to_str().unwrap(),
                s._state.path(),
            )
            .unwrap(),
        );
        let argv = ["/usr/bin/printf".into(), "isolated".into()];
        for route in [&local, &r] {
            let result = route
                .project_run(None, "", Program::Argv(&argv), 10)
                .await
                .unwrap();
            assert_eq!(
                result.code,
                Some(0),
                "{}",
                String::from_utf8_lossy(&STANDARD.decode(result.stderr).unwrap())
            );
            assert_eq!(STANDARD.decode(result.stdout).unwrap(), b"isolated");
        }
        let Route::Node(c) = &r else { unreachable!() };
        let timeout = r.project_run(None, "", Program::Argv(&["sleep".into(), "30".into()]), 1).await.unwrap();
        assert!(timeout.timed_out);
        let watcher = c.clone();
        let call = tokio::spawn(async move {
            r.project_run(None, "", Program::Argv(&["sleep".into(), "30".into()]), 40)
                .await
        });
        let db = jobs::db(s._state.path()).unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            let id = loop {
                if let Ok(id) = db.query_row("SELECT id FROM jobs WHERE state='running'", [], |r| {
                    r.get::<_, String>(0)
                }) {
                    break id;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            call.abort();
            loop {
                if watcher.status(&id).await.unwrap().state == "cancelled"
                    && db
                        .query_row("SELECT count(*) FROM leases", [], |r| r.get::<_, i64>(0))
                        .unwrap()
                        == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn lost_mutation_response_is_never_replayed() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering::SeqCst},
        };
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::{TcpListener, TcpStream},
        };
        let s = Server::new("").await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let upstream = s.port();
        let lose = Arc::new(AtomicBool::new(false));
        let drop_response = lose.clone();
        let proxy = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut server = TcpStream::connect(("127.0.0.1", upstream)).await.unwrap();
            let (mut cr, mut cw) = client.split();
            let (mut sr, mut sw) = server.split();
            let forward = async {
                let mut buf = [0; 8192];
                loop {
                    let n = sr.read(&mut buf).await.unwrap();
                    if n == 0 || drop_response.load(SeqCst) {
                        break;
                    }
                    cw.write_all(&buf[..n]).await.unwrap();
                }
            };
            tokio::select! {_=tokio::io::copy(&mut cr,&mut sw)=>panic!("premature close"),_=forward=>{}}
            drop(client);
            assert!(
                tokio::time::timeout(Duration::from_millis(500), listener.accept())
                    .await
                    .is_err()
            );
        });
        let route = Route::Node(s.coordinator(&s.enrollment(), port).await.unwrap());
        fs::write(s.project.path().join("once"), "x").unwrap();
        lose.store(true, SeqCst);
        assert!(
            route
                .project_edit(Some("legacy"), "/", "once", &[("x".into(), "xx".into())])
                .await
                .is_err()
        );
        proxy.await.unwrap();
        assert_eq!(fs::read(s.project.path().join("once")).unwrap(), b"xx");
    }
}
