//! No test here downloads from the internet or starts a VM: a file server on 127.0.0.1 has small archives with fake
//! programs, and the fake Colima opens a socket in place of the VM's Docker.
use super::*;
use crate::browser_box::lifecycle_tests::{fake_cleanup_db, fake_cli};
use std::{collections::HashMap, sync::{Arc, Mutex}};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// `start` leaves a program on the Docker socket that answers `/_ping` and `/info`, as the VM's port forwarding
/// does, until `stop`.
const COLIMA: &str = r#"#!/usr/bin/env python3
import json, os, socket, subprocess, sys, time
root = os.path.dirname(os.environ["COLIMA_HOME"])
at = os.environ["COLIMA_HOME"] + "/default/docker.sock"
if sys.argv[1] == "listen":
    s = socket.socket(socket.AF_UNIX); s.bind(at); s.listen(64); s.settimeout(0.05)
    while os.path.exists(at):
        try: c = s.accept()[0]
        except OSError: continue
        try:
            c.settimeout(2)
            asked = c.recv(4096)
            body = b'{"ID":"fixture","SecurityOptions":[],"NCPU":2}' if asked.startswith(b"GET /info ") else b"OK"
            if asked: c.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n" % len(body) + body)
        except OSError: pass
        c.close()
    sys.exit()
with open(root + "/calls", "a") as f: f.write(json.dumps({"args": sys.argv[1:], "env": dict(os.environ)}) + "\n")
if sys.argv[1] == "start":
    if os.path.exists(root + "/broken"):
        print('time="now" level=info msg="starting colima"')
        print('time="now" level=fatal msg="error starting vm: no virtualization."'); sys.exit(1)
    os.makedirs(os.path.dirname(at), exist_ok=True)
    if os.path.exists(at): os.unlink(at)
    subprocess.Popen([sys.executable, __file__, "listen"], start_new_session=True, stdin=-3, stdout=-3, stderr=-3)
    for _ in range(200):
        try: socket.socket(socket.AF_UNIX).connect(at); break
        except OSError: time.sleep(0.02)
elif os.path.exists(at): os.unlink(at)
"#;

fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        // Written as it is: the crate itself refuses to make an unsafe path.
        header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_size(text.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append(&header, text.as_bytes()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// A Mac without Docker, a data folder, and a server with the files it would download.
pub(in crate::browser_box) struct Mac {
    pub dir: tempfile::TempDir,
    pub host: Host,
    served: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    /// Each request: the file and its `Range`.
    pub asked: Arc<Mutex<Vec<(String, Option<u64>)>>>,
    /// How many answers still end after half of what they promise.
    pub cuts: Arc<Mutex<usize>>,
}

impl Mac {
    /// `docker` goes into the fake Docker command line of the VM (`fake_cli`), after its check that the VM runs.
    pub async fn new(docker: &str) -> Mac {
        // Lima's sockets need a short path; a Mac's own temporary folder is too deep.
        let short = std::env::temp_dir();
        let short = if short.as_os_str().len() < 24 { short } else { "/tmp".into() };
        let dir = tempfile::Builder::new().prefix("mac").tempdir_in(short).unwrap();
        let data = dir.path().join("data");
        fs::create_dir_all(&data).unwrap();
        fake_cleanup_db(&data);
        let root = data.canonicalize().unwrap().join("vm");
        let running = format!(
            "echo \"$DOCKER_CONFIG\" >> '{root}/docker-configs'\npython3 -c \"import socket; socket.socket(socket.AF_UNIX).connect('{root}/colima/default/docker.sock')\" 2>/dev/null || {{ echo 'Cannot connect to the Docker daemon' >&2; exit 1; }}\n{docker}",
            root = root.display()
        );
        let vm_cli = dir.path().join("vm-cli");
        let program = fs::read_to_string(fake_cli(&vm_cli, 1, &running).join("docker")).unwrap();
        let served = HashMap::from([
            ("colima".to_string(), COLIMA.as_bytes().to_vec()),
            ("lima.tar.gz".into(), archive(&[("./bin/lima", "lima"), ("./bin/limactl", "lima"), ("./share/lima/agent", "agent"), ("./share/man/x", "no")])),
            ("docker.tgz".into(), archive(&[("docker/docker", &program), ("docker/other", "no")])),
            ("vm.raw.gz".into(), vec![7; 200_000]),
        ]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let file = |name: &'static str| File {
            name,
            url: Box::leak(format!("http://127.0.0.1:{port}/{name}").into_boxed_str()),
            sha256: Box::leak(format!("{:x}", Sha256::digest(&served[name])).into_boxed_str()),
            bytes: served[name].len() as u64,
        };
        let files = Box::leak(Box::new(Files {
            tag: "t1", colima: file("colima"), lima: file("lima.tar.gz"), docker: file("docker.tgz"), vm: file("vm.raw.gz"),
        }));
        let (served, asked, cuts) = (Arc::new(Mutex::new(served)), Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(0)));
        let (files_of, log, cut) = (served.clone(), asked.clone(), cuts.clone());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let Ok(byte) = stream.read_u8().await else { break };
                    request.push(byte);
                }
                let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                let name = request.split(['/', ' ']).nth(2).unwrap_or_default().to_string();
                let from = request.split_once("range: bytes=").and_then(|(_, rest)| rest.split('-').next()?.parse::<u64>().ok());
                log.lock().unwrap().push((name.clone(), from));
                let body = files_of.lock().unwrap()[&name].clone();
                let rest = &body[from.unwrap_or(0) as usize..];
                let head = match from {
                    Some(from) => format!("206 Partial Content\r\ncontent-range: bytes {from}-{}/{}", body.len() - 1, body.len()),
                    None => "200 OK".into(),
                };
                let short = {
                    let mut cut = cut.lock().unwrap();
                    let short = *cut > 0;
                    *cut -= usize::from(short);
                    short
                };
                let sent = if short { &rest[..rest.len() / 2] } else { rest };
                let _ = stream.write_all(format!("HTTP/1.1 {head}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", rest.len()).as_bytes()).await;
                let _ = stream.write_all(sent).await;
                let _ = stream.shutdown().await;
            }
        });
        let host = Host {
            mac: true,
            refusal: None,
            files,
            apps: Vec::new(),
            open: "/usr/bin/false".into(),
            free: |_| Ok(u64::MAX / 2),
            patience: Duration::from_secs(20),
            https_only: false,
        };
        Mac { dir, host, served, asked, cuts }
    }

    pub fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    pub fn root(&self) -> PathBuf {
        root(&self.data()).unwrap()
    }

    pub fn awake(&self) -> bool {
        awake(&selection(&self.host, &self.data()).unwrap())
    }

    /// The Mac is restarted: the VM is gone and its socket's file stays.
    pub async fn restart(&self) {
        let socket = self.root().join("colima/default/docker.sock");
        fs::remove_file(&socket).unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        assert!(!self.awake());
    }

    pub fn calls(&self) -> Vec<serde_json::Value> {
        let calls = fs::read_to_string(self.root().join("calls")).unwrap_or_default();
        calls.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    pub fn verbs(&self) -> Vec<String> {
        self.calls().iter().map(|call| call["args"][0].as_str().unwrap().to_string()).collect()
    }

    async fn install(&self) -> Result<Vec<u64>, String> {
        let mut seen = Vec::new();
        install(&self.host, &self.data(), &mut |bytes| seen.push(bytes), &mut || {}).await.map(|()| seen)
    }
}

impl Drop for Mac {
    fn drop(&mut self) {
        // Ends the program that stands for the VM.
        let _ = fs::remove_file(self.dir.path().join("data/vm/colima/default/docker.sock"));
    }
}

#[test]
fn every_download_is_pinned_and_official() {
    for files in [&ARM64, &X86_64] {
        for file in files.all() {
            assert!(
                [
                    "https://github.com/conrader/swarmhub/releases/download/browser-box-runtime-",
                    "https://github.com/abiosoft/",
                    "https://download.docker.com/mac/",
                ]
                .iter()
                .any(|from| file.url.starts_with(from)),
                "{}",
                file.url
            );
            assert!(file.sha256.len() == 64 && file.sha256.bytes().all(|b| b.is_ascii_hexdigit()) && file.bytes > 1_000_000);
        }
    }
}

#[test]
fn macos_refusal_requires_macos_14_and_hypervisor() {
    let too_old = macos_refusal("13.7.2", Some(1)).expect("macOS 13 should be refused");
    assert!(too_old.contains("macOS 14"), "{too_old}");
    assert!(too_old.contains("13.7.2"), "{too_old}");

    for version in ["14.0", "14.7.1", "15.5", "26.6.2"] {
        assert_eq!(macos_refusal(version, Some(1)), None, "{version}");
    }

    for hv in [None, Some(0)] {
        let no_hv = macos_refusal("14.7.1", hv).expect("missing hv_support should be refused");
        assert!(no_hv.contains("virtual machines"), "{no_hv}");
    }
}

#[tokio::test]
async fn what_was_downloaded_is_checked_and_put_in_place_privately() {
    let mac = Mac::new("").await;
    let missing = mac.host.missing(&mac.data());
    let seen = mac.install().await.unwrap();
    assert!(seen.is_sorted() && seen.last() == Some(&missing));
    let programs = mac.root().join("t1");
    for (file, mode) in [("bin/colima", 0o700), ("bin/lima", 0o700), ("bin/limactl", 0o700), ("bin/docker", 0o700), ("share/lima/agent", 0o700), ("vm.raw.gz", 0o600)] {
        assert_eq!(fs::metadata(programs.join(file)).unwrap().permissions().mode() & 0o777, mode, "{file}");
    }
    assert_eq!(fs::metadata(&programs).unwrap().permissions().mode() & 0o777, 0o700);
    assert!(!programs.join("share/man").exists() && !programs.join("bin/other").exists());
    assert_eq!(fs::read_dir(mac.root().join("downloads")).unwrap().count(), 0);
    // Nothing is fetched twice.
    let asked = mac.asked.lock().unwrap().len();
    assert_eq!(mac.host.missing(&mac.data()), 0);
    mac.install().await.unwrap();
    assert_eq!(mac.asked.lock().unwrap().len(), asked);
}

#[tokio::test]
async fn a_file_with_another_hash_is_refused_and_removed() {
    let mac = Mac::new("").await;
    let good = mac.served.lock().unwrap().insert("vm.raw.gz".into(), vec![8; 200_000]).unwrap();
    let why = mac.install().await.unwrap_err();
    assert!(why.contains("vm.raw.gz is not the one its publisher released"), "{why}");
    assert!(!mac.root().join("t1").exists());
    for left in ["vm.raw.gz", "vm.raw.gz.part"] {
        assert!(!mac.root().join("downloads").join(left).exists());
    }
    // The next try fetches only that file again.
    mac.served.lock().unwrap().insert("vm.raw.gz".into(), good);
    mac.asked.lock().unwrap().clear();
    mac.install().await.unwrap();
    assert_eq!(*mac.asked.lock().unwrap(), [("vm.raw.gz".to_string(), None)]);
}

#[tokio::test]
async fn an_interrupted_download_goes_on_from_where_it_stopped() {
    let mac = Mac::new("").await;
    *mac.cuts.lock().unwrap() = 1;
    mac.install().await.unwrap();
    let asked = mac.asked.lock().unwrap().clone();
    assert_eq!(asked[0], ("colima".into(), None));
    assert_eq!(asked[1], ("colima".into(), Some(COLIMA.len() as u64 / 2)));
    assert!(mac.root().join("t1/bin/colima").exists());
}

#[tokio::test]
async fn too_little_space_is_said_before_anything_is_downloaded() {
    let mut mac = Mac::new("").await;
    mac.host.free = |_| Ok(5_000_000_000);
    let why = mac.install().await.unwrap_err();
    assert_eq!(why, "Browser Box needs about 13 GB free on this Mac, and 5 GB are free. Free some space, then try again.");
    assert!(mac.asked.lock().unwrap().is_empty() && !mac.root().exists());
}

#[test]
fn an_archive_cannot_write_outside_its_folder() {
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("to");
    fs::create_dir(&to).unwrap();
    for bad in ["../evil", "/evil", "bin/../../evil"] {
        let file = dir.path().join("bad.tgz");
        fs::write(&file, archive(&[(bad, "x")])).unwrap();
        assert!(untar(&file, &to, |path| Some(path.into())).unwrap_err().to_string().contains("unsafe path"), "{bad}");
    }
    assert_eq!(fs::read_dir(&to).unwrap().count(), 0);
}

#[test]
fn a_data_folder_too_deep_for_limas_sockets_is_refused() {
    let fits = PathBuf::from(format!("/{}", "d".repeat(SOCKET_PATH_MAX - LONGEST_SOCKET.len() - "//vm/".len())));
    assert_eq!(root(&fits).unwrap().join(LONGEST_SOCKET).as_os_str().len(), SOCKET_PATH_MAX);
    assert!(root(&fits.join("x")).unwrap_err().contains("too long"));
}
