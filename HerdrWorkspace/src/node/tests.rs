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
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    init(path).unwrap();
    // Fresh throwaway CA, same-CA unpinned leaf, and an unrelated client root.
    let output=std::process::Command::new("sh").current_dir(path).arg("-ec").arg(r#"
umask 077
for ca in ca rogue; do
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 -subj /CN=$ca -keyout $ca.key -out $ca.pem
done
for name in server client other rsi untrusted; do
    ca=ca
    if [ "$name" = untrusted ]; then ca=rogue; fi
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj /CN=$name -keyout $name.key -out req
    printf "subjectAltName=IP:127.0.0.1\n" > ext
    openssl x509 -req -in req -CA $ca.pem -CAkey $ca.key -CAcreateserial -days 1 -extfile ext -out $name.pem
done
openssl req -new -key server.key -subj /CN=reused -out req
openssl x509 -req -in req -CA ca.pem -CAkey ca.key -CAcreateserial -days 1 -out reused.pem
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
    let client = |name: &str| {
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .add_root_certificate(
                reqwest::Certificate::from_pem(&read(&path.join("ca.pem")).unwrap()).unwrap(),
            );
        if !name.is_empty() {
            let mut pem = read(&path.join(format!("{name}.pem"))).unwrap();
            pem.extend(read(&path.join(format!("{name}.key"))).unwrap());
            builder = builder.identity(reqwest::Identity::from_pem(&pem).unwrap());
        }
        builder.build().unwrap()
    };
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
            json!(["hello", "health", "telemetry"])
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
