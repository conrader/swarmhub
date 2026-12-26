use super::*;
use crate::browser_box::{Boxes, IMAGE, lifecycle_tests::fake_cli, own_docker::tests::Mac, settings};
use std::fs;

const LOCAL: &str = "local/swarmhub-browser:dev";

struct Did {
    result: Result<Value, String>,
    job: Value,
}

async fn turn(mac: &Mac, folders: &[PathBuf], image: &str, install: bool) -> Did {
    let job = Arc::new(Progress::default());
    let run = job.begin(true).unwrap();
    let order = Order { approval: RootfulApproval::None, requested: None, install };
    let result = turn_on(&mac.host, &run, (&mac.data(), folders, image), order, &mut |_| {}).await;
    run.finish(result.as_ref().err().map(String::as_str));
    Did { result, job: job.value() }
}

async fn seen(mac: &Mac, folders: &[PathBuf], image: &str) -> Value {
    with_install(&mac.host, &Progress::default(), &mac.data(), folders, image, json!({})).await
}

#[test]
fn the_layer_sizes_belong_to_the_pinned_image() {
    assert_eq!(LAYERS.lines().next(), Some(include_str!("../../browser-box/IMAGE").trim()));
    for arch in ["amd64", "arm64"] {
        let bytes: u64 = LAYERS.lines().skip(1).filter_map(|line| line.strip_prefix(arch)?.rsplit(' ').next()?.parse::<u64>().ok()).sum();
        assert!(bytes > 500_000_000, "{arch}: {bytes}");
    }
}

#[test]
fn a_pull_is_followed_byte_by_byte() {
    let mut layers = Layers { sizes: HashMap::from([("aaaaaaaaaaaa", 100), ("bbbbbbbbbbbb", 50)]), ..Layers::default() };
    let line = |id: &str, status: &str, current: u64| {
        let text = format!("{{\"status\":\"{status}\",\"progressDetail\":{{\"current\":{current},\"total\":100}},\"id\":\"{id}\"}}\r\n");
        format!("{:x}\r\n{text}\r\n", text.len())
    };
    let answer = [
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_string(),
        line("aaaaaaaaaaaa", "Downloading", 40),
        line("cccccccccccc", "Downloading", 900),
        line("bbbbbbbbbbbb", "Already exists", 0),
        line("aaaaaaaaaaaa", "Waiting", 0),
        line("aaaaaaaaaaaa", "Pull complete", 0),
    ].concat();
    // However the bytes are cut.
    for size in [1, 7, 4096] {
        layers.have.clear();
        let seen: Vec<u64> = answer.as_bytes().chunks(size).filter_map(|bytes| layers.read(bytes)).collect();
        assert_eq!(seen.last(), Some(&150));
        assert!(size == 4096 || seen == [40, 90, 150], "{seen:?}");
    }
}

#[tokio::test]
async fn a_mac_without_docker_gets_its_own_and_the_persons_settings_stay() {
    let mac = Mac::new("").await;
    let before = seen(&mac, &[], IMAGE).await;
    assert_eq!(before["can_install"], true);
    assert_eq!(before["install_bytes"], mac.host.missing(&mac.data()) + image_bytes(IMAGE));
    let did = turn(&mac, &[], LOCAL, true).await;
    assert_eq!(did.result.unwrap()["enabled"], true);
    let bytes = did.job["total_bytes"].clone();
    assert!(bytes.as_u64().unwrap() > 200_000);
    assert_eq!(did.job, json!({"state":"done","step":"enable","done_bytes":bytes,"total_bytes":bytes,"error":null}));
    let set = settings(&mac.data());
    assert!(set.enabled && own_docker::is_own(set.docker.as_ref(), &mac.data()) && mac.awake());
    // Every program saw only SwarmHub's own folders, and none of the server's environment.
    let root = mac.root();
    let start = &mac.calls()[0];
    for name in ["HOME", "TMPDIR", "COLIMA_HOME", "COLIMA_CACHE_HOME", "LIMA_HOME", "DOCKER_CONFIG"] {
        assert!(Path::new(start["env"][name].as_str().unwrap()).starts_with(&root), "{name}");
    }
    assert!(start["env"].get("CARGO_MANIFEST_DIR").is_none() && start["env"].get("SSH_AUTH_SOCK").is_none());
    let configs = fs::read_to_string(root.join("docker-configs")).unwrap();
    assert!(configs.lines().all(|config| Path::new(config) == root.join("docker")), "{configs}");
    let arguments = start["args"].to_string();
    for wanted in ["--mount=none", "--activate=false", "--ssh-config=false", "--ssh-agent=false", "--network-address=false"] {
        assert!(arguments.contains(wanted), "{wanted}");
    }
    assert!(fs::read_to_string(root.join("lima/_config/override.yaml")).unwrap().contains("guestIP: 0.0.0.0"));
    let after = seen(&mac, &[], IMAGE).await;
    assert_eq!((&after["can_install"], &after["install_bytes"]), (&json!(false), &Value::Null));
}

#[tokio::test]
async fn nothing_is_downloaded_without_the_persons_word() {
    let mac = Mac::new("").await;
    let why = turn(&mac, &[], LOCAL, false).await.result.unwrap_err();
    assert!(why.contains("SwarmHub can install what Browser Box needs on this Mac by itself"), "{why}");
    assert!(mac.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_installed_docker_wins() {
    let mac = Mac::new("").await;
    let theirs = fake_cli(&mac.dir.path().join("theirs"), 1, "");
    let folders = [theirs.clone()];
    assert_eq!(seen(&mac, &folders, IMAGE).await["can_install"], false);
    let did = turn(&mac, &folders, LOCAL, true).await;
    assert_eq!(did.result.unwrap()["enabled"], true);
    assert_eq!(settings(&mac.data()).docker.unwrap().program(), theirs.join("docker"));
    assert!(mac.asked.lock().unwrap().is_empty() && !mac.root().exists());
}

#[tokio::test]
async fn an_installed_docker_app_is_opened_instead() {
    let mut mac = Mac::new("").await;
    let opened = mac.dir.path().join("opened");
    let down = format!("[ -e '{}' ] || {{ echo 'Cannot connect to the Docker daemon' >&2; exit 1; }}", opened.display());
    let folders = [fake_cli(&mac.dir.path().join("theirs"), 1, &down)];
    // The fixture's socket is no app's: the person has to start what provides it.
    mac.host.apps = vec![mac.dir.path().join("OrbStack.app")];
    fs::create_dir(&mac.host.apps[0]).unwrap();
    let why = turn(&mac, &folders, LOCAL, true).await.result.unwrap_err();
    assert!(why.contains("it is not running at unix:///fixture.sock. Start the program that provides it"), "{why}");
    // No command line yet, as before an app's first start: it comes with the app.
    let open = mac.dir.path().join("open");
    fs::write(&open, format!("#!/bin/sh\necho \"$*\" > '{}'\n", opened.display())).unwrap();
    fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    mac.host.open = open;
    let links = mac.dir.path().join("links");
    fs::create_dir(&links).unwrap();
    assert_eq!(seen(&mac, std::slice::from_ref(&links), IMAGE).await["can_install"], true);
    let late = async {
        while !opened.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::os::unix::fs::symlink(folders[0].join("docker"), links.join("docker")).unwrap();
    };
    let (did, ()) = tokio::join!(turn(&mac, std::slice::from_ref(&links), LOCAL, true), late);
    assert_eq!(did.result.unwrap()["enabled"], true);
    assert_eq!(fs::read_to_string(&opened).unwrap().trim(), format!("-g -a {}", mac.host.apps[0].display()));
    assert!(mac.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_vm_that_does_not_start_is_said_and_tried_again_without_a_download() {
    let mac = Mac::new("").await;
    fs::create_dir_all(mac.root()).unwrap();
    fs::write(mac.root().join("broken"), "").unwrap();
    let did = turn(&mac, &[], LOCAL, true).await;
    let why = did.result.unwrap_err();
    assert_eq!(why, "SwarmHub's own Docker did not start: error starting vm: no virtualization. Try again; if this repeats, restart this Mac.");
    assert_eq!((&did.job["state"], &did.job["step"], &did.job["error"]), (&json!("failed"), &json!("start"), &json!(why)));
    assert!(!settings(&mac.data()).enabled && !mac.awake());
    fs::remove_file(mac.root().join("broken")).unwrap();
    let asked = mac.asked.lock().unwrap().len();
    turn(&mac, &[], LOCAL, true).await.result.unwrap();
    assert_eq!(mac.asked.lock().unwrap().len(), asked);
    // What the failed start left is thrown away first.
    assert_eq!(mac.verbs(), ["start", "delete", "start"]);
}

#[tokio::test]
async fn a_vm_does_not_stay_on_for_a_browser_box_that_is_off() {
    let mac = Mac::new("[ \"$1\" = image ] && { echo 'No such image' >&2; exit 1; }").await;
    let why = turn(&mac, &[], LOCAL, true).await.result.unwrap_err();
    assert!(why.starts_with("Build the image first"), "{why}");
    assert!(!mac.awake() && !settings(&mac.data()).enabled);
}

#[tokio::test]
async fn the_vm_follows_the_switch_and_comes_back_after_a_restart() {
    let mac = Mac::new("").await;
    let data = mac.data();
    turn(&mac, &[], LOCAL, true).await.result.unwrap();
    let server = || Boxes { host: mac.host.clone(), ..Boxes::with_folders(Vec::new()) };
    // A restart of the server alone leaves the VM as it is.
    server().adopt_or_stop(&data).await;
    assert_eq!(mac.verbs(), ["start"]);
    mac.restart().await;
    server().adopt_or_stop(&data).await;
    assert!(mac.awake());
    assert_eq!(mac.verbs(), ["start", "stop", "start"]);
    // It is also started by the first use, when that comes before anything else.
    mac.restart().await;
    let boxes = server();
    boxes.wake(&data).await.unwrap();
    assert!(mac.awake());

    setup::disable(&data, &[], LOCAL).await.unwrap();
    setup::rest(&data, false).await.unwrap();
    assert!(!mac.awake());
    // Off stays off through a restart, and turning off again needs no Docker.
    let calls = mac.calls().len();
    boxes.adopt_or_stop(&data).await;
    boxes.sweep(&data).await;
    let status = setup::disable(&data, &[], LOCAL).await.unwrap();
    assert!(status["isolates"].as_str().unwrap().starts_with("SwarmHub's own Docker is not running."));
    assert_eq!(mac.calls().len(), calls);
    // The plain switch is enough from now on: nothing is left to agree to.
    turn(&mac, &[], LOCAL, false).await.result.unwrap();
    assert!(mac.awake() && settings(&data).enabled);
}

#[test]
fn there_is_one_job_and_a_lost_one_is_said() {
    let job = Arc::new(Progress::default());
    let run = job.begin(true).unwrap();
    assert!(job.begin(true).is_none() && job.value().is_null());
    run.step("download");
    assert_eq!(job.value()["state"], "running");
    drop(run);
    assert_eq!((&job.value()["state"], &job.value()["error"]),
        (&json!("failed"), &json!("Setting up Browser Box was interrupted. Try again.")));
    // Turning on a box whose image is here shows nothing.
    job.begin(true).unwrap().finish(None);
    assert!(job.value().is_null());
}

/// The whole way on a real Mac: the VM is off, a bot asks for the browser, and a page opens.
/// `SWARMHUB_REAL_BOX` names a data folder where `service browser enable --install` was run.
#[tokio::test]
#[ignore = "needs a data folder with an installed Browser Box and the internet"]
async fn a_real_box_opens_a_page() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let data = PathBuf::from(std::env::var("SWARMHUB_REAL_BOX").unwrap());
    // A running server has its journal.
    let _journal = crate::history::History::open_at(&data).unwrap();
    let boxes = Arc::new(Boxes::default());
    let asked = std::time::Instant::now();
    let stream = tokio::time::timeout(Duration::from_secs(300), boxes.connect(&data, "probe", crate::browser_box::Service::Tool))
        .await
        .unwrap()
        .unwrap();
    println!("box ready after {} s", asked.elapsed().as_secs());
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    let open = |url: &str| json!({"name": "browser_navigate", "arguments": {"url": url}});
    let calls = [
        ("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "probe", "version": "1"}})),
        ("tools/call", open("https://example.com/")),
        ("tools/call", json!({"name": "browser_snapshot", "arguments": {}})),
        ("tools/call", open("http://192.168.5.2/")),
    ];
    let mut answers = Vec::new();
    for (id, (method, params)) in calls.into_iter().enumerate() {
        let call = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        write.write_all(format!("{call}\n").as_bytes()).await.unwrap();
        loop {
            let line = tokio::time::timeout(Duration::from_secs(90), lines.next_line()).await.unwrap().unwrap().unwrap();
            let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
            if answer["id"] == json!(id) {
                answers.push(line);
                break;
            }
        }
        if method == "initialize" {
            write.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
        }
    }
    println!("page after {} s", asked.elapsed().as_secs());
    boxes.stop(&data, "probe", true).await.unwrap();
    assert!(format!("{}{}", answers[1], answers[2]).contains("Example Domain"), "{answers:?}");
    println!("private address: {}", answers[3].chars().take(300).collect::<String>());
    assert!(answers[3].contains("\"isError\":true") || answers[3].contains("ERR_"), "{}", answers[3]);
}
