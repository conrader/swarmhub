//! SwarmHub's own Docker, for a Mac that has none: a private copy of Colima, Lima and the Docker command line
//! (all open source) that runs the Docker engine in a small Linux VM with Apple's Virtualization framework.
//! No administrator password and no Homebrew. Everything lives in `<data>/vm`, including the home folder these
//! programs see, so the person's `~/.docker`, `~/.colima`, `~/.lima` and `~/.ssh` are never read or changed.
//!
//! The VM gets no folder of the Mac. Only ports the engine binds to 127.0.0.1 reach the Mac, on its 127.0.0.1
//! (`OVERRIDE`); the VM has no address on the local network.

use super::runtime::DockerSelection;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs, io,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

/// One file from its publisher's own release page.
#[derive(Debug)]
pub(super) struct File {
    pub name: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
}

/// What is downloaded for one kind of processor. A change of any pin needs a new `tag`.
#[derive(Debug)]
pub(super) struct Files {
    pub tag: &'static str,
    pub colima: File,
    pub lima: File,
    pub docker: File,
    /// The VM's disk: Ubuntu with the Docker engine, the one this Colima release names and checks by SHA-512.
    pub vm: File,
}

impl Files {
    fn all(&self) -> [&File; 4] {
        [&self.colima, &self.lima, &self.docker, &self.vm]
    }
}

// Colima 0.10.3 (MIT) and Lima 2.3.2 (Apache-2.0) are built from pinned upstream source for macOS 14+ via
// `scripts/build-browser-box-runtime.sh`, Developer ID signed and Apple-notarized, and published on
// `conrader/swarmhub`. Docker CLI 29.10.2 (Apache-2.0) and colima-core 0.10.4 (MIT) come straight from upstream.
pub(super) const ARM64: Files = Files {
    tag: "colima-0.10.3-lima-2.3.2-docker-29.10.2-macos14",
    colima: File {
        name: "colima",
        url: "https://github.com/conrader/swarmhub/releases/download/browser-box-runtime-colima-0.10.3-lima-2.3.2-macos14/colima-Darwin-arm64",
        sha256: "58a3be3d755d38638b531442dfc7c59e9e9cff33804c94fc567856a7329b43b9",
        bytes: 10_541_392,
    },
    lima: File {
        name: "lima.tar.gz",
        url: "https://github.com/conrader/swarmhub/releases/download/browser-box-runtime-colima-0.10.3-lima-2.3.2-macos14/lima-2.3.2-Darwin-arm64.tar.gz",
        sha256: "14918d25f45809970a38692474de5ce8b4557568234aa29c38d9d2e7e82fbc91",
        bytes: 52_012_849,
    },
    docker: File {
        name: "docker.tgz",
        url: "https://download.docker.com/mac/static/stable/aarch64/docker-29.10.2.tgz",
        sha256: "d014808f55a299eb8f61c8c13c47fc673bf8092a92ff87c48b33dc975fe895f6",
        bytes: 10_342_428,
    },
    vm: File {
        name: "vm.raw.gz",
        url: "https://github.com/abiosoft/colima-core/releases/download/v0.10.4/ubuntu-24.04-minimal-cloudimg-arm64-docker.raw.gz",
        sha256: "1fc0354f4f99734ce3886628cc7af8b0437c1a1d391b126bd09cba0df35ee53f",
        bytes: 332_354_401,
    },
};

pub(super) const X86_64: Files = Files {
    tag: "colima-0.10.3-lima-2.3.2-docker-29.10.2-macos14",
    colima: File {
        name: "colima",
        url: "https://github.com/conrader/swarmhub/releases/download/browser-box-runtime-colima-0.10.3-lima-2.3.2-macos14/colima-Darwin-x86_64",
        sha256: "f52c3d63788c2897e311b61e81c796723ccd9ba17a679db7a7f127d7427ce87c",
        bytes: 11_474_768,
    },
    lima: File {
        name: "lima.tar.gz",
        url: "https://github.com/conrader/swarmhub/releases/download/browser-box-runtime-colima-0.10.3-lima-2.3.2-macos14/lima-2.3.2-Darwin-x86_64.tar.gz",
        sha256: "4879736feca70d4f55a91183a267e5cf1fddb759742876b3eaad7b5f307da7df",
        bytes: 39_349_240,
    },
    docker: File {
        name: "docker.tgz",
        url: "https://download.docker.com/mac/static/stable/x86_64/docker-29.10.2.tgz",
        sha256: "9c6e016313cca6e838e902a8506e3da2aed0ebcbe0f1d40ca483e65e5523a14d",
        bytes: 11_242_426,
    },
    vm: File {
        name: "vm.raw.gz",
        url: "https://github.com/abiosoft/colima-core/releases/download/v0.10.4/ubuntu-24.04-minimal-cloudimg-amd64-docker.raw.gz",
        sha256: "4cd967d2c58aa6971621343d372255b14ffbfe28a185cda0e3c34ac8a1eb15e6",
        bytes: 358_298_593,
    },
};

/// SwarmHub's signed Colima/Lima runtime binaries are built with `MACOSX_DEPLOYMENT_TARGET=14.0` (macOS Sonoma+).
const OLDEST_MACOS: u32 = 14;
/// What the VM's system disk (3.8 GB, twice while it is made), the browser image and its layers take, and some air.
const ROOM: u64 = 12_000_000_000;
/// The most the program archives may hold unpacked.
const MOST_UNPACKED: u64 = 600_000_000;
/// Lima keeps sockets in its folder, and macOS allows 103 characters for the path of one. This is the longest.
const LONGEST_SOCKET: &str = "lima/_networks/user-v2/user-v2_qemu.sock";
const SOCKET_PATH_MAX: usize = 103;

/// Read by Lima before Colima's own rules, and the first rule that matches wins: a port the VM opens on all its
/// addresses is never opened on the Mac. Without this, Colima opens such a port on every address of the Mac.
/// Nor is a system port of the VM: its name server on 127.0.0.1:53 made Lima listen on port 53 of every address
/// (it turned other computers away, but Browser Box needs no such port). A box's own ports are above 1023.
const OVERRIDE: &str = "portForwards:\n- guestIP: 0.0.0.0\n  guestIPMustBeZero: true\n  proto: any\n  ignore: true\n\
- guestIP: 127.0.0.1\n  guestPortRange: [1, 1023]\n  proto: any\n  ignore: true\n";

const START_LIMIT: Duration = Duration::from_secs(10 * 60);
const STOP_LIMIT: Duration = Duration::from_secs(120);

/// What this server can install by itself, and where it looks for what is there. Tests make their own.
#[derive(Clone)]
pub(crate) struct Host {
    pub(super) mac: bool,
    /// Why SwarmHub's own Docker cannot run here.
    pub(super) refusal: Option<String>,
    pub(super) files: &'static Files,
    /// Docker apps that SwarmHub opens when they are installed but not running.
    pub(super) apps: Vec<PathBuf>,
    pub(super) open: PathBuf,
    pub(super) free: fn(&Path) -> io::Result<u64>,
    /// How long Docker may take to answer once its app or the VM has started.
    pub(super) patience: Duration,
    pub(super) https_only: bool,
}

impl Host {
    /// A server that installs nothing: Linux, and every test that does not make its own `Host`.
    fn none() -> Self {
        Host {
            mac: false,
            refusal: Some("SwarmHub cannot install Docker on this kind of server.".into()),
            files: &ARM64,
            apps: Vec::new(),
            open: "/usr/bin/open".into(),
            free,
            patience: Duration::from_secs(180),
            https_only: true,
        }
    }

    pub(crate) fn here() -> Self {
        if cfg!(test) || !cfg!(target_os = "macos") {
            return Self::none();
        }
        let version = sysctl_text("kern.osproductversion").unwrap_or_default();
        let refusal = macos_refusal(&version, sysctl_number("kern.hv_support").map(i64::from));
        let mut apps: Vec<PathBuf> = ["/Applications/OrbStack.app", "/Applications/Docker.app"].map(PathBuf::from).into();
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            apps.extend(["Applications/OrbStack.app", "Applications/Docker.app"].map(|app| home.join(app)));
        }
        Host { mac: true, refusal, files: if arm64() { &ARM64 } else { &X86_64 }, apps, ..Self::none() }
    }

    /// Whether SwarmHub's own Docker can be put in this data folder.
    pub(super) fn can_own(&self, data: &Path) -> Result<(), String> {
        match &self.refusal {
            Some(why) => Err(why.clone()),
            None => root(data).map(|_| ()),
        }
    }

    /// The Docker app behind an endpoint that does not answer, when it is installed here.
    pub(super) fn app_for(&self, host: &str) -> Option<&Path> {
        let named = |name: &str| self.apps.iter().find(|app| app.ends_with(name) && app.is_dir());
        match host {
            _ if host.contains("/.orbstack/") => named("OrbStack.app"),
            _ if host.contains("/.docker/") => named("Docker.app"),
            _ if standard(host) => named("OrbStack.app").or_else(|| named("Docker.app")),
            _ => None,
        }
        .map(PathBuf::as_path)
    }

    /// The bytes still to download before SwarmHub's own Docker can start.
    pub(super) fn missing(&self, data: &Path) -> u64 {
        let Ok(root) = root(data) else { return 0 };
        if root.join(self.files.tag).is_dir() {
            return 0;
        }
        let here = |file: &&File| fs::metadata(root.join("downloads").join(file.name)).is_ok_and(|m| m.len() == file.bytes);
        self.files.all().iter().filter(|file| !here(file)).map(|file| file.bytes).sum()
    }
}

fn macos_refusal(version: &str, hv_support: Option<i64>) -> Option<String> {
    let major = version.split('.').next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
    if major < OLDEST_MACOS {
        Some(format!(
            "SwarmHub can install Docker by itself on macOS {OLDEST_MACOS} or newer, and this Mac has {version}. Update macOS, or install OrbStack (orbstack.dev) or Docker Desktop, then try again."
        ))
    } else if hv_support != Some(1) {
        Some("This Mac cannot run virtual machines (it is probably one itself), so it cannot run Browser Box.".into())
    } else {
        None
    }
}

/// The endpoint Docker's command line uses when nothing else was chosen.
pub(super) fn standard(host: &str) -> bool {
    matches!(host, "unix:///var/run/docker.sock" | "unix:///run/docker.sock")
}

#[cfg(target_os = "macos")]
fn sysctl(name: &str) -> Option<Vec<u8>> {
    let name = std::ffi::CString::new(name).ok()?;
    let mut value = vec![0u8; 256];
    let mut size = value.len();
    // SAFETY: `name` ends with NUL, and `value` is writable for the `size` bytes given.
    let status = unsafe {
        libc::sysctlbyname(name.as_ptr(), value.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0)
    };
    value.truncate(size);
    (status == 0).then_some(value)
}

#[cfg(not(target_os = "macos"))]
fn sysctl(_name: &str) -> Option<Vec<u8>> {
    None
}

fn sysctl_text(name: &str) -> Option<String> {
    String::from_utf8(sysctl(name)?).ok().map(|text| text.trim_end_matches('\0').to_owned())
}

fn sysctl_number(name: &str) -> Option<i32> {
    Some(i32::from_ne_bytes(sysctl(name)?.get(..4)?.try_into().ok()?))
}

/// The processor itself: a server built for Intel also runs on Apple silicon, under Rosetta.
fn arm64() -> bool {
    cfg!(target_arch = "aarch64") || sysctl_number("hw.optional.arm64") == Some(1)
}

/// The processor as container images name it.
pub(super) fn image_arch() -> &'static str {
    if arm64() { "arm64" } else { "amd64" }
}

fn free(folder: &Path) -> io::Result<u64> {
    let at = folder.ancestors().find(|folder| folder.exists()).unwrap_or(Path::new("/"));
    let disk = rustix::fs::statvfs(at)?;
    Ok(disk.f_bavail.saturating_mul(disk.f_frsize))
}

fn private_folder(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// `<data>/vm`, with links resolved as Lima does it. Refused when Lima's sockets would not fit.
pub(super) fn root(data: &Path) -> Result<PathBuf, String> {
    let root = data.canonicalize().unwrap_or_else(|_| data.to_path_buf()).join("vm");
    let text = root.to_str().filter(|text| !text.chars().any(|c| c.is_control() || matches!(c, '?' | '#' | '@')));
    if text.is_none_or(|text| text.len() + 1 + LONGEST_SOCKET.len() > SOCKET_PATH_MAX) {
        return Err("SwarmHub cannot install Docker by itself here, because the path of its data folder is too long or has unusual characters. Install OrbStack (orbstack.dev) or Docker Desktop, then try again.".into());
    }
    Ok(root)
}

fn selection_in(root: &Path, tag: &str) -> DockerSelection {
    DockerSelection::own(root.join(tag).join("bin/docker"), root.join("docker"), &root.join("colima/default/docker.sock"))
}

/// How Browser Box reaches SwarmHub's own Docker.
pub(super) fn selection(host: &Host, data: &Path) -> Result<DockerSelection, String> {
    Ok(selection_in(&root(data)?, host.files.tag))
}

/// The unpacked programs a saved selection belongs to, when it is SwarmHub's own. An update of the pins does not
/// change what an existing VM runs with.
fn programs(selection: &DockerSelection, data: &Path) -> Option<(PathBuf, PathBuf)> {
    let root = root(data).ok()?;
    let programs = selection.program().parent()?.parent()?;
    (programs.parent() == Some(root.as_path())).then(|| (root, programs.to_path_buf()))
}

pub(super) fn is_own(selection: Option<&DockerSelection>, data: &Path) -> bool {
    selection.is_some_and(|selection| programs(selection, data).is_some())
}

/// Whether anything listens on the VM's Docker socket: cheap enough for every use of a box.
pub(super) fn awake(selection: &DockerSelection) -> bool {
    selection.socket().is_some_and(|path| std::os::unix::net::UnixStream::connect(path).is_ok())
}

// MARK: Install

/// Downloads what is missing, checks it, and puts it in place in one step. `seen` gets the bytes downloaded so far
/// (of `Host::missing` when this began); `unpacking` is called when the download is complete.
pub(super) async fn install(
    host: &Host,
    data: &Path,
    seen: &mut (dyn FnMut(u64) + Send),
    unpacking: &mut (dyn FnMut() + Send),
) -> Result<(), String> {
    host.can_own(data)?;
    let root = root(data)?;
    let programs = root.join(host.files.tag);
    let made = root.join(READY).exists();
    let need = host.missing(data) + if made { 0 } else { ROOM };
    let free = (host.free)(&root).map_err(|why| format!("SwarmHub could not read the free space on this Mac: {why}"))?;
    if free < need {
        return Err(format!(
            "Browser Box needs about {} GB free on this Mac, and {} GB are free. Free some space, then try again.",
            need.div_ceil(1_000_000_000),
            free / 1_000_000_000
        ));
    }
    if programs.is_dir() {
        return Ok(());
    }
    let downloads = root.join("downloads");
    private_folder(&downloads).map_err(|why| not_saved(&why))?;
    // The command line and the server are two programs that could download at once.
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(root.join("install.lock"))
        .map_err(|why| not_saved(&why))?;
    // A program this server is just starting holds a copy of the last try's lock for a moment.
    let patient = tokio::time::Instant::now() + Duration::from_secs(2);
    while lock.try_lock().is_err() {
        if tokio::time::Instant::now() >= patient {
            return Err("SwarmHub is already downloading what Browser Box needs. Wait until that finishes, then try again.".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let http = reqwest::Client::builder()
        .https_only(host.https_only)
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|why| format!("SwarmHub could not prepare the download: {why}"))?;
    let mut before = 0;
    for file in host.files.all() {
        if !downloads.join(file.name).exists() {
            fetch(&http, file, &downloads, &mut |bytes| seen(before + bytes)).await?;
            before += file.bytes;
        }
    }
    unpacking();
    let files = host.files;
    let place = programs.clone();
    tokio::task::spawn_blocking(move || unpack(files, &downloads, &root, &place))
        .await
        .map_err(|_| "Unpacking was interrupted. Try again.".to_string())?
}

fn not_saved(why: &io::Error) -> String {
    if why.kind() == io::ErrorKind::StorageFull {
        "This Mac's disk is full. Free some space, then try again.".into()
    } else {
        format!("SwarmHub could not write to its data folder: {why}")
    }
}

fn mismatch(file: &File) -> String {
    format!(
        "The downloaded file {} is not the one its publisher released, so SwarmHub did not use it and removed it. Try again; if this repeats, something between this Mac and the internet changes downloads.",
        file.name
    )
}

enum Halt {
    /// The connection ended early; what arrived stays and the next try goes on from there.
    Again,
    Stop(String),
}

async fn fetch(
    http: &reqwest::Client,
    file: &File,
    downloads: &Path,
    seen: &mut (dyn FnMut(u64) + Send),
) -> Result<(), String> {
    let part = downloads.join(format!("{}.part", file.name));
    for pause in [0, 1, 3, 8] {
        tokio::time::sleep(Duration::from_secs(pause)).await;
        match receive(http, file, &part, seen).await {
            Ok(()) => {
                // Unpacking checks the hash once more; this one keeps a bad file from being kept as complete.
                let (path, sha256) = (part.clone(), file.sha256);
                let good = tokio::task::spawn_blocking(move || is(&path, sha256)).await.unwrap_or(false);
                if !good {
                    let _ = fs::remove_file(&part);
                    return Err(mismatch(file));
                }
                return fs::rename(&part, downloads.join(file.name)).map_err(|why| not_saved(&why));
            }
            Err(Halt::Again) => {}
            Err(Halt::Stop(why)) => return Err(why),
        }
    }
    Err("The download stopped. Check this Mac's internet connection, then try again: it goes on from where it stopped.".into())
}

async fn receive(
    http: &reqwest::Client,
    file: &File,
    part: &Path,
    seen: &mut (dyn FnMut(u64) + Send),
) -> Result<(), Halt> {
    let saved = |why: io::Error| Halt::Stop(not_saved(&why));
    let mut out = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(part)
        .map_err(saved)?;
    let mut have = out.metadata().map_err(saved)?.len();
    if have > file.bytes {
        have = 0;
    }
    if have == file.bytes {
        seen(have);
        return Ok(());
    }
    let mut request = http.get(file.url);
    if have > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={have}-"));
    }
    let mut response = request.send().await.map_err(|_| Halt::Again)?;
    let status = response.status();
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let range = response.headers().get(reqwest::header::CONTENT_RANGE).and_then(|v| v.to_str().ok());
        if !range.is_some_and(|range| range.starts_with(&format!("bytes {have}-"))) {
            out.set_len(0).map_err(saved)?;
            return Err(Halt::Again);
        }
    } else if status == reqwest::StatusCode::OK {
        have = 0;
    } else if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        out.set_len(0).map_err(saved)?;
        return Err(Halt::Again);
    } else if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(Halt::Again);
    } else {
        return Err(Halt::Stop(format!(
            "The publisher's site answered {status} for {}. Try again later; if this repeats, update SwarmHub.",
            file.name
        )));
    }
    out.set_len(have).map_err(saved)?;
    out.seek(SeekFrom::Start(have)).map_err(saved)?;
    seen(have);
    while let Some(chunk) = response.chunk().await.map_err(|_| Halt::Again)? {
        if have + chunk.len() as u64 > file.bytes {
            out.set_len(0).map_err(saved)?;
            return Err(Halt::Stop(mismatch(file)));
        }
        out.write_all(&chunk).map_err(saved)?;
        have += chunk.len() as u64;
        seen(have);
    }
    if have < file.bytes {
        return Err(Halt::Again);
    }
    out.sync_all().map_err(saved)
}

fn is(path: &Path, sha256: &str) -> bool {
    let hash = || -> io::Result<String> {
        let mut hasher = Sha256::new();
        let mut file = fs::File::open(path)?;
        let mut buffer = vec![0; 1 << 20];
        loop {
            match file.read(&mut buffer)? {
                0 => return Ok(format!("{:x}", hasher.finalize())),
                read => hasher.update(&buffer[..read]),
            }
        }
    };
    hash().is_ok_and(|hash| hash == sha256)
}

/// Everything is made in a temporary folder beside the final one and renamed, so `place` is complete or absent.
fn unpack(files: &Files, downloads: &Path, root: &Path, place: &Path) -> Result<(), String> {
    for file in files.all() {
        let path = downloads.join(file.name);
        if !is(&path, file.sha256) {
            let _ = fs::remove_file(&path);
            return Err(mismatch(file));
        }
    }
    let made = || -> io::Result<()> {
        // The temporary folder is removed if anything below fails, and private whatever this server's umask is.
        let new = tempfile::Builder::new().prefix(".unpack-").permissions(fs::Permissions::from_mode(0o700)).tempdir_in(root)?;
        let bin = new.path().join("bin");
        private_folder(&bin)?;
        fs::copy(downloads.join(files.colima.name), bin.join("colima"))?;
        fs::set_permissions(bin.join("colima"), fs::Permissions::from_mode(0o700))?;
        untar(&downloads.join(files.lima.name), new.path(), |path| {
            (path == Path::new("bin/limactl")
                // Colima refuses to start without Lima's small wrapper script, too.
                || path == Path::new("bin/lima")
                || path.starts_with("share/lima")
                || path == Path::new("share/doc/lima/LICENSE"))
            .then(|| path.to_path_buf())
        })?;
        untar(&downloads.join(files.docker.name), new.path(), |path| {
            (path == Path::new("docker/docker")).then(|| "bin/docker".into())
        })?;
        for program in ["bin/lima", "bin/limactl", "bin/docker"] {
            if !new.path().join(program).is_file() {
                return Err(io::Error::other(format!("{program} is missing")));
            }
        }
        fs::rename(downloads.join(files.vm.name), new.path().join(files.vm.name))?;
        if let Err(why) = fs::rename(new.path(), place) {
            // The VM's disk is most of the download: it goes back, so the next try need not fetch it again.
            let _ = fs::rename(new.path().join(files.vm.name), downloads.join(files.vm.name));
            return Err(why);
        }
        fs::File::open(root)?.sync_all()
    };
    made().map_err(|why| match why.kind() {
        io::ErrorKind::StorageFull => not_saved(&why),
        _ => format!("SwarmHub could not unpack what it downloaded: {why}. Try again."),
    })?;
    for file in [&files.colima, &files.lima, &files.docker] {
        let _ = fs::remove_file(downloads.join(file.name));
    }
    Ok(())
}

/// The path without `.` parts, or nothing when it could lead outside the folder it is unpacked into.
fn inside(path: &Path) -> Option<PathBuf> {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => plain.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(plain)
}

/// Unpacks the regular files that `wanted` gives a place. A path that leads outside refuses the whole archive, and
/// so does a link or a device among the wanted files.
fn untar(archive: &Path, to: &Path, wanted: impl Fn(&Path) -> Option<PathBuf>) -> io::Result<()> {
    let mut left = MOST_UNPACKED;
    let mut tar = tar::Archive::new(flate2::read::MultiGzDecoder::new(fs::File::open(archive)?));
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = inside(&entry.path()?).ok_or_else(|| io::Error::other("the archive has an unsafe path"))?;
        let Some(place) = wanted(&path) else { continue };
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() {
            return Err(io::Error::other("the archive has a link where a file belongs"));
        }
        left = left.checked_sub(entry.size()).ok_or_else(|| io::Error::other("the archive is too large"))?;
        let place = to.join(place);
        private_folder(place.parent().unwrap_or(to))?;
        let mode = if entry.header().mode()? & 0o111 == 0 { 0o600 } else { 0o700 };
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(place)?;
        io::copy(&mut entry, &mut file)?;
        file.sync_all()?;
    }
    Ok(())
}

// MARK: The VM

/// Written once Docker in the VM has answered. A VM without it is a leftover of a start that failed.
const READY: &str = "ready";

/// What the private programs see: only their own folders and the system's tools. Nothing of the server's
/// environment (its access token, an SSH agent, the person's Docker settings) is passed on.
fn environment(root: &Path, programs: &Path) -> Vec<(&'static str, OsString)> {
    let mut path = OsString::from(programs.join("bin"));
    path.push(":/usr/bin:/bin:/usr/sbin:/sbin");
    let user = super::runtime::current_user().unwrap_or_default();
    vec![
        ("HOME", root.join("home").into()),
        ("TMPDIR", root.join("tmp").into()),
        ("COLIMA_HOME", root.join("colima").into()),
        ("COLIMA_CACHE_HOME", root.join("cache").into()),
        ("LIMA_HOME", root.join("lima").into()),
        ("DOCKER_CONFIG", root.join("docker").into()),
        ("PATH", path),
        ("USER", user.clone().into()),
        ("LOGNAME", user.into()),
        ("LANG", "en_US.UTF-8".into()),
    ]
}

/// The disks grow as they fill. No folder of the Mac, no SSH agent, no address on the local network, and no change
/// to anyone's Docker context or SSH settings.
fn start_arguments(programs: &Path) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = [
        "start",
        "--runtime=docker",
        "--vm-type=vz",
        "--cpus=2",
        "--memory=4",
        "--disk=60",
        "--mount=none",
        "--activate=false",
        "--ssh-config=false",
        "--ssh-agent=false",
        "--network-address=false",
        "--network-host-addresses=false",
        "--binfmt=false",
        "--template=false",
    ]
    .map(OsString::from)
    .into();
    let mut image = OsString::from("--disk-image=");
    image.push(programs.join("vm.raw.gz"));
    arguments.push(image);
    arguments
}

/// Runs the private Colima. Its messages go to a file: what it leaves running would hold a pipe open.
async fn colima(root: &Path, programs: &Path, arguments: &[OsString], limit: Duration) -> Result<(), String> {
    let log = root.join("colima.log");
    let run = async {
        let out = fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&log)?;
        tokio::process::Command::new(programs.join("bin/colima"))
            .args(arguments)
            .env_clear()
            .envs(environment(root, programs))
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out)
            .kill_on_drop(true)
            .status()
            .await
    };
    match tokio::time::timeout(limit, run).await {
        Err(_) => Err(format!("it took longer than {} minutes", limit.as_secs().div_ceil(60))),
        Ok(Err(why)) => Err(why.to_string()),
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(last_message(&fs::read(&log).unwrap_or_default()).unwrap_or_else(|| status.to_string())),
    }
}

/// The last line of Colima's log, without its time and level: `… level=fatal msg="error starting vm: …"`.
fn last_message(log: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(log);
    let line = text.lines().map(str::trim).rfind(|line| !line.is_empty())?;
    let message = line.split_once("msg=").map_or(line, |(_, message)| message).trim_matches('"');
    Some(message.chars().filter(|c| !c.is_control()).take(300).collect())
}

/// Starts the VM and waits until its Docker answers. The caller holds the lifecycle lock.
pub(super) async fn start(selection: &DockerSelection, data: &Path, patience: Duration) -> Result<(), String> {
    let (root, programs) = programs(selection, data).ok_or("This Docker is not SwarmHub's own.")?;
    if selection.answers().await {
        return Ok(());
    }
    let failed = |why: String| {
        format!("SwarmHub's own Docker did not start: {}. Try again; if this repeats, restart this Mac.", why.trim_end_matches('.'))
    };
    if root.join(READY).exists() {
        // A VM that was cut off (a crash, a power loss) can still count as running.
        let _ = colima(&root, &programs, &["stop".into(), "--force".into()], STOP_LIMIT).await;
    } else if root.join("lima").exists() {
        // An unfinished VM holds nothing yet, and starting it again would repeat its failure.
        let _ = colima(&root, &programs, &["delete".into(), "--force".into(), "--data".into()], STOP_LIMIT).await;
        for folder in ["lima", "colima"] {
            match fs::remove_dir_all(root.join(folder)) {
                Err(why) if why.kind() != io::ErrorKind::NotFound => return Err(failed(why.to_string())),
                _ => {}
            }
        }
    }
    (|| -> io::Result<()> {
        for folder in ["home", "tmp", "cache", "colima", "docker", "lima/_config"] {
            private_folder(&root.join(folder))?;
        }
        fs::write(root.join("lima/_config/override.yaml"), OVERRIDE)
    })()
    .map_err(|why| not_saved(&why))?;
    colima(&root, &programs, &start_arguments(&programs), START_LIMIT).await.map_err(failed)?;
    let deadline = tokio::time::Instant::now() + patience;
    while !selection.answers().await {
        if tokio::time::Instant::now() >= deadline {
            return Err(failed("Docker in it did not answer".into()));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    fs::write(root.join(READY), "").map_err(|why| not_saved(&why))
}

/// Shuts the VM down; its disks stay. The caller holds the lifecycle lock.
pub(super) async fn stop(selection: &DockerSelection, data: &Path) -> Result<(), String> {
    let Some((root, programs)) = programs(selection, data) else { return Ok(()) };
    if !awake(selection) {
        return Ok(());
    }
    if colima(&root, &programs, &["stop".into()], STOP_LIMIT).await.is_ok() && !awake(selection) {
        return Ok(());
    }
    colima(&root, &programs, &["stop".into(), "--force".into()], STOP_LIMIT)
        .await
        .map_err(|why| format!("Browser Box is off, but SwarmHub's own Docker did not stop: {why}"))
}

#[cfg(test)]
#[path = "own_docker_tests.rs"]
pub(super) mod tests;
