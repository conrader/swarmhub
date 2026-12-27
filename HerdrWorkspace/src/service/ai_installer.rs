//! Pinned provider artifacts. Update the version and corresponding published digests together.
use super::{Places, Program, Stop, executable, setting, valid_ai};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256, Sha512};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard, mpsc},
    time::{Duration, Instant},
};

const MAX_ARTIFACT: u64 = 512 * 1024 * 1024;
const CLAUDE_VERSION: &str = "2.1.337";
const CODEX_VERSION: &str = "0.174.0";
const OPENCODE_VERSION: &str = "2.3.2";
const ANTIGRAVITY_BUILD: &str = "1.5.25-4542227695927296";

/// How long a download may go on, and when it counts as stalled. Claude Code is over 400 MB, so a slow line needs
/// far longer than a quick one, but a line that carries nothing must not keep anyone waiting.
struct Patience {
    /// The whole download, with every attempt.
    total: Duration,
    /// An attempt ends when it carries less than 1 KB a second for this many seconds.
    stall_seconds: u32,
    /// Attempts in a row that brought nothing new before the download is given up.
    idle_attempts: u32,
    /// The pause before the next attempt.
    pause: Duration,
}

const PATIENCE: Patience = Patience {
    total: Duration::from_secs(60 * 60),
    stall_seconds: 30,
    idle_attempts: 3,
    pause: Duration::from_secs(2),
};

/// What an installation is doing now, for `GET /api/ais/{id}/progress`.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub(super) struct Progress {
    stage: Stage,
    downloaded_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Downloading,
    /// The download is complete: its checksum and version are checked and it is put in place.
    Installing,
}

static PROGRESS: LazyLock<Mutex<HashMap<&'static str, Progress>>> = LazyLock::new(Mutex::default);

fn all_progress() -> MutexGuard<'static, HashMap<&'static str, Progress>> {
    PROGRESS.lock().unwrap_or_else(|error| error.into_inner())
}

/// The installation of `id` that runs in this server, if one does.
pub(super) fn progress(id: &str) -> Option<Progress> {
    all_progress().get(id).copied()
}

/// Reports one installation for as long as it runs, however it ends.
struct Report(&'static str);

impl Report {
    fn start(id: &'static str) -> Self {
        let report = Self(id);
        report.downloading(0, None);
        report
    }

    fn downloading(&self, downloaded_bytes: u64, total_bytes: Option<u64>) {
        all_progress().insert(self.0, Progress { stage: Stage::Downloading, downloaded_bytes, total_bytes });
    }

    fn installing(&self) {
        if let Some(progress) = all_progress().get_mut(self.0) {
            progress.stage = Stage::Installing;
        }
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        all_progress().remove(self.0);
    }
}

enum Integrity {
    Sha256(&'static str),
    Sha512(&'static str),
    Sha512Hex(&'static str),
}

impl Integrity {
    /// A few characters of the pinned checksum that may stand in a file name.
    fn key(&self) -> String {
        let (Self::Sha256(sum) | Self::Sha512(sum) | Self::Sha512Hex(sum)) = self;
        sum.chars().filter(char::is_ascii_alphanumeric).take(16).collect()
    }
}

struct Artifact {
    url: String,
    integrity: Integrity,
    member: Option<String>,
}

pub(super) struct Plan {
    artifact: Artifact,
    destination: PathBuf,
}

fn artifact(id: &str, os: &str, arch: &str, musl: bool) -> Option<Artifact> {
    let (platform, checksum) = match (id, os, arch, musl) {
        // downloads.claude.ai/claude-code-releases/2.1.337/manifest.json
        ("claude", "macos", "aarch64", _) => ("darwin-arm64", "75b51a9f6ec341865954479a8ea2096e4831222816712b51bb32ace1ee45657f"),
        ("claude", "macos", "x86_64", _) => ("darwin-x64", "c42fbaf51be2563b983cc7ec7926688fa1dc994857c1c550220b0099fcdf4d8f"),
        ("claude", "linux", "aarch64", false) => ("linux-arm64", "1159d8c5981163c3c988f8f543f0314ae2decee19d9c97926bad203ce93fb5ca"),
        ("claude", "linux", "x86_64", false) => ("linux-x64", "e102f5752019657477a0f39f9c8eed2bab7bf99e6adbbe4be10f939a8990e282"),
        ("claude", "linux", "aarch64", true) => ("linux-arm64-musl", "7ba572ed08c0ff12023ac1e21a5f774b2a6b07b092594514b7e6ba03c53b017d"),
        ("claude", "linux", "x86_64", true) => ("linux-x64-musl", "cd423eaa2cbb6d52e20439213bb2c8828676bd4caad652f824b8b931f157470e"),
        // github.com/openai/codex/releases/tag/rust-v0.174.0
        ("codex", "macos", "aarch64", _) => ("aarch64-apple-darwin", "129aec211a2fcaffc7292fca4b7d9a413daa87b1cb562b83b31ed3058bb222d0"),
        ("codex", "macos", "x86_64", _) => ("x86_64-apple-darwin", "aa52912c59d71e6bfd61ec8af2b5da193a36a333fb54bb81cc2a51da45d5957c"),
        ("codex", "linux", "aarch64", _) => ("aarch64-unknown-linux-musl", "0e9d1672dababe7ff0acdb78126d44faefaba7481805e7f1adad6f96e371275f"),
        ("codex", "linux", "x86_64", _) => ("x86_64-unknown-linux-musl", "f724403204e9c42ce4d4f7d4a3de15b1d7aadb267cd0dd86e1f8d6e6da54aca1"),
        // github.com/anomalyco/opencode/blob/v2.3.2/install selects these platform npm packages.
        ("opencode", "macos", "aarch64", _) => ("darwin-arm64", "cYrIzW8CvYc52INFA/cXmw7U2mk+JNWaV+olH7AflYqa/5srSrA/hbLwF7G1N4QTRMtOFrmeTM0LVN81q396sg=="),
        ("opencode", "macos", "x86_64", _) => ("darwin-x64-baseline", "3jFsRoamhPAzMEzhIDDWteqElOlfW45jnP/5JKKQcQXsCEZ9WDMz8XzDzOaO7xInsCY0XDaUhEF2HrvP5iTIWw=="),
        ("opencode", "linux", "aarch64", false) => ("linux-arm64", "t44ZuW5CKaWiRSp4gWUDurMf4edyXw/SmUty1pRi827zda0T2RatKWj4LnMUewNCL05COLB1Ppg8RWicswhFaQ=="),
        ("opencode", "linux", "x86_64", false) => ("linux-x64-baseline", "c8f1PimJ0dtKcF1sF7I+BSsySOH6HzmELqEfDTduzqBG2OzBH6g1sPwC/R5LhTf6kfG7FeLH5UFr9ZTTlcRdEw=="),
        ("opencode", "linux", "aarch64", true) => ("linux-arm64-musl", "g25SO2YjCaPxwjVu72K4MAzvQPgZtzOLtmEZM+YuJZfcMSiZ7gQvOaWqFaH9+4DqC8X1Qb+4Vd2AQMI1ruxg5A=="),
        ("opencode", "linux", "x86_64", true) => ("linux-x64-baseline-musl", "7i2d0bUI87QHZYYvcc8VE1kKWXESPgKziQHotKs9lnFZC8jsuTNgCY1x2YpgOy38zqPVxeFagF5pzoSCwn+mfw=="),
        // antigravity.google/cli/install.sh manifests for Antigravity CLI 1.5.25
        ("antigravity", "macos", "aarch64", _) => ("darwin-arm/cli_mac_arm64.tar.gz", "e007426b67a3fbff14bd954c1061cb839b3229562731a5a4968448bddcf4a68c0d6d55e5ed6de0bbf049673e31a4fd3b50522848b6e0c142996ed79352c2e40a"),
        ("antigravity", "macos", "x86_64", _) => ("darwin-x64/cli_mac_x64.tar.gz", "243220c0275aa4349300cbbe9e59da3ed0eb60c753d0acaada777aa5bfe5862a03cc883df19e2cd126ed3e537d10faf1d38681ec61cb0e4edf278fb6300ccac5"),
        ("antigravity", "linux", "aarch64", false) => ("linux-arm/cli_linux_arm64.tar.gz", "dc0b974affde9623b159eec34d72fd48f0d220538a7fa60c68ff78615e65b732a3e02069f0c46c3c7d25493a19f9a6da6fe60dd71d35dc3eb1dc5718b747d446"),
        ("antigravity", "linux", "x86_64", false) => ("linux-x64/cli_linux_x64.tar.gz", "b14aeb6be86ba4111ed327e18c6b7b624bb17d34dbf9d72b9e3abb77af7caf1108a45fe6f480764f1e95adeb684bc4112642bc0ce4d5a7637a6eef74edf85e0a"),
        ("antigravity", "linux", "aarch64", true) => ("linux-arm-musl/cli_linux_arm64_musl.tar.gz", "cb8e95157889f8b38b32eaa75b530473e602cdc800b7026ca30aae31fe3acd0ccfe7ad4f77f682350455f9507756811fe83d6835e7198eb89109cef1bf250195"),
        ("antigravity", "linux", "x86_64", true) => ("linux-x64-musl/cli_linux_x64_musl.tar.gz", "2b61481376d21aae1bd1f940b23b10a84aa7c123e7fd6c07983b9de1899969eabdc1a19a480d4aa94a30eed02ab7f4a6eefae5922c67f486aea93fb8b5f8820a"),
        _ => return None,
    };
    Some(match id {
        "claude" => Artifact {
            url: format!("https://downloads.claude.ai/claude-code-releases/{CLAUDE_VERSION}/{platform}/claude"),
            integrity: Integrity::Sha256(checksum),
            member: None,
        },
        "codex" => Artifact {
            url: format!("https://github.com/openai/codex/releases/download/rust-v{CODEX_VERSION}/codex-{platform}.tar.gz"),
            integrity: Integrity::Sha256(checksum),
            member: Some(format!("codex-{platform}")),
        },
        "antigravity" => Artifact {
            url: format!("https://storage.googleapis.com/antigravity-public/antigravity-cli/{ANTIGRAVITY_BUILD}/{platform}"),
            integrity: Integrity::Sha512Hex(checksum),
            member: Some("antigravity".into()),
        },
        _ => Artifact {
            url: format!("https://registry.npmjs.org/@opencode/cli-{platform}/-/cli-{platform}-{OPENCODE_VERSION}.tgz"),
            integrity: Integrity::Sha512(checksum),
            member: Some("package/bin/opencode".into()),
        },
    })
}

pub(super) fn plan(places: &Places, program: &Program, folders: &[PathBuf], candidate: Option<&Path>) -> Option<Plan> {
    let artifact = artifact(program.id, std::env::consts::OS, std::env::consts::ARCH, cfg!(target_env = "musl"))?;
    if setting(super::override_name(program)).is_some()
        || !executable(Path::new("/usr/bin/curl"))
        || (artifact.member.is_some() && !executable(Path::new("/usr/bin/tar")))
    {
        return None;
    }
    let folder = places.home.join(".local/bin");
    if !folders.contains(&folder) {
        return None;
    }
    // A V1 opencode can coexist with the new executable, which the wrapper resolves as opencode2.
    let name = if program.id == "opencode" { "opencode2" } else { program.bin };
    if candidate.is_some_and(|path| program.id != "opencode" || path.file_name().and_then(|name| name.to_str()) != Some("opencode")) {
        return None;
    }
    let destination = folder.join(name);
    if !matches!(destination.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound) {
        return None;
    }
    Some(Plan { artifact, destination })
}

fn verified(path: &Path, expected: &Integrity) -> io::Result<bool> {
    fn hash<D: Digest>(path: &Path) -> io::Result<D> {
        let mut file = fs::File::open(path)?;
        if file.metadata()?.len() > MAX_ARTIFACT {
            return Err(io::Error::other("AI artifact exceeded the download limit"));
        }
        let mut hash = D::new();
        let mut buffer = [0; 64 * 1024];
        let mut remaining = MAX_ARTIFACT;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                return Ok(hash);
            }
            remaining = remaining.checked_sub(count as u64)
                .ok_or_else(|| io::Error::other("AI artifact exceeded the download limit"))?;
            hash.update(&buffer[..count]);
        }
    }
    Ok(match expected {
        Integrity::Sha256(expected) => format!("{:x}", hash::<Sha256>(path)?.finalize()) == *expected,
        Integrity::Sha512(expected) => STANDARD.encode(hash::<Sha512>(path)?.finalize()) == *expected,
        Integrity::Sha512Hex(expected) => format!("{:x}", hash::<Sha512>(path)?.finalize()) == *expected,
    })
}

/// Where a download that is not complete yet waits for the next attempt: beside the destination, so that it can be
/// moved into place, under a name that belongs to exactly this artifact.
fn partial_file(folder: &Path, id: &str, integrity: &Integrity) -> PathBuf {
    folder.join(format!("{}{}", partial_prefix(id), integrity.key()))
}

fn partial_prefix(id: &str) -> String {
    format!(".swarmhub-download-{id}-")
}

/// Removes what earlier versions of this artifact left half downloaded, and anything at `keep` that is not a file.
fn drop_stale_partials(folder: &Path, id: &str, keep: &Path) {
    let prefix = partial_prefix(id);
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        let ours = entry.file_name().to_str().is_some_and(|name| name.starts_with(&prefix));
        if ours && (path != keep || !path.symlink_metadata().is_ok_and(|metadata| metadata.is_file())) {
            let _ = fs::remove_file(path);
        }
    }
}

fn length(path: &Path) -> u64 {
    path.metadata().map_or(0, |metadata| metadata.len())
}

/// The full size of the artifact, from the headers curl has written so far. Redirects come first, so the last
/// answer counts: `Content-Range` names the whole size for a resumed download, `Content-Length` for a new one.
fn total_size(headers: &str) -> Option<u64> {
    let mut status = "";
    let mut total = None;
    for line in headers.lines() {
        if line.starts_with("HTTP/") {
            status = line.split_whitespace().nth(1).unwrap_or_default();
            total = None;
        } else if let Some((name, value)) = line.split_once(':') {
            let size = match (status, name.trim().to_ascii_lowercase().as_str()) {
                ("206", "content-range") => value.rsplit('/').next(),
                ("200", "content-length") => Some(value),
                _ => None,
            };
            total = size.and_then(|size| size.trim().parse().ok()).or(total);
        }
    }
    total.filter(|total| (1..=MAX_ARTIFACT).contains(total))
}

fn megabytes(bytes: u64) -> u64 {
    bytes.div_ceil(1_000_000)
}

/// Downloads `url` into `partial` with `curl`, from where an earlier attempt stopped. An attempt that stalls or
/// breaks off is followed by another one, for as long as they bring something. On an error `partial` is kept, so
/// the next installation goes on from there. The error is the reason in words.
fn download(
    curl: &Path,
    url: &str,
    partial: &Path,
    staging: &Path,
    patience: &Patience,
    moved: &(dyn Fn(u64, Option<u64>) + Sync),
) -> Result<(), String> {
    let headers = staging.join("headers");
    let (Some(output), Some(header_file)) = (partial.to_str(), headers.to_str()) else {
        return Err("the download path is unreadable".into());
    };
    let size = MAX_ARTIFACT.to_string();
    let stall = patience.stall_seconds.to_string();
    let arguments = super::words(&[
        "--disable", "--fail", "--silent", "--show-error", "--location", "--proto", "=https",
        "--proto-redir", "=https", "--max-filesize", &size, "--connect-timeout", &stall,
        "--speed-limit", "1024", "--speed-time", &stall, "--continue-at", "-",
        "--dump-header", header_file, "--write-out", "%{http_code}", "--output", output, url,
    ]);
    let deadline = Instant::now() + patience.total;
    let mut total = None;
    let mut idle = 0;
    let mut restarted = false;
    let mut opening = true;
    loop {
        let first = std::mem::replace(&mut opening, false);
        let before = length(partial);
        let _ = fs::remove_file(&headers);
        moved(before, total);
        let left = deadline.saturating_duration_since(Instant::now());
        let (ended, watch) = mpsc::channel::<()>();
        let (run, seen) = std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                let watch = watch;
                let mut seen = total;
                // Ends when `ended` is dropped, after curl has.
                while watch.recv_timeout(Duration::from_millis(500)) == Err(mpsc::RecvTimeoutError::Timeout) {
                    seen = fs::read_to_string(&headers).ok().and_then(|text| total_size(&text)).or(seen);
                    moved(length(partial), seen);
                }
                fs::read_to_string(&headers).ok().and_then(|text| total_size(&text)).or(seen)
            });
            let run = crate::skillshare::run_in(curl, &arguments, &[], left, staging, Some(MAX_ARTIFACT));
            drop(ended);
            (run, watcher.join().ok().flatten())
        });
        total = seen;
        let after = length(partial);
        moved(after, total);
        if let Ok(run) = &run {
            // Newer versions of curl call it a success when the server has nothing beyond the bytes that are here.
            // That is so once an attempt has brought the last one, but bytes from an earlier installation were
            // checked before this began, and they are not the artifact.
            let nothing_beyond = run.out.trim() == "416";
            if run.ok && !(nothing_beyond && first) {
                return Ok(());
            }
            if run.err.contains("curl: (23)") {
                return Err("the download could not be written. Check the free space on the disk".into());
            }
            // The server cannot go on from here (no ranges, or nothing beyond this point): start again, once.
            let unusable = nothing_beyond || run.err.contains("curl: (33)");
            if before > 0 && unusable && !restarted {
                restarted = true;
                total = None;
                fs::remove_file(partial).map_err(|_| "the unfinished download could not be removed")?;
                continue;
            }
        }
        idle = if after > before { 0 } else { idle + 1 };
        let late = Instant::now() + patience.pause >= deadline;
        if late || idle >= patience.idle_attempts || matches!(run, Err(crate::skillshare::Trouble::Start)) {
            return Err(match (after, total) {
                (0, _) => "the official download did not start. Check the internet connection and try again".into(),
                (_, Some(total)) => format!(
                    "the official download stopped at {} of {} MB. Check the internet connection and install it again: it goes on from there",
                    megabytes(after), megabytes(total)
                ),
                (_, None) => format!(
                    "the official download stopped after {} MB. Check the internet connection and install it again: it goes on from there",
                    megabytes(after)
                ),
            });
        }
        std::thread::sleep(patience.pause);
    }
}

/// Downloads `url` to `staging/download` and checks it against its pinned checksum. What an interrupted download
/// brought waits in `folder` for the next try. `complete` is called once every byte is here. The error is the reason
/// in words.
fn fetch(
    id: &str,
    url: &str,
    integrity: &Integrity,
    folder: &Path,
    staging: &Path,
    moved: &(dyn Fn(u64, Option<u64>) + Sync),
    complete: impl FnOnce(),
) -> Result<PathBuf, String> {
    let partial = partial_file(folder, id, integrity);
    drop_stale_partials(folder, id, &partial);
    // An installation that was interrupted after its last byte has nothing left to download.
    let here = length(&partial) > 0 && verified(&partial, integrity).unwrap_or(false);
    if !here {
        download(Path::new("/usr/bin/curl"), url, &partial, staging, &PATIENCE, moved)?;
    }
    complete();
    if !here && !verified(&partial, integrity).unwrap_or(false) {
        // Nothing can be built on wrong bytes: the next installation starts from the beginning.
        let _ = fs::remove_file(&partial);
        return Err("the download did not match the pinned checksum".into());
    }
    let download = staging.join("download");
    fs::rename(&partial, &download).map_err(|_| "the download could not be staged")?;
    Ok(download)
}

/// Whether this server has what `fetch_archive` and `unpack` run.
pub(crate) fn can_fetch_archives() -> bool {
    executable(Path::new("/usr/bin/curl")) && executable(Path::new("/usr/bin/tar"))
}

/// A pinned archive of a tool that is no AI program, for another part of the server: downloaded and checked as the
/// AI programs are. Blocking, for as long as the download takes.
pub(crate) fn fetch_archive(id: &str, url: &str, sha256: &'static str, folder: &Path, staging: &Path) -> Result<PathBuf, String> {
    fetch(id, url, &Integrity::Sha256(sha256), folder, staging, &|_, _| {}, || {})
}

/// Unpacks only `members` of a checked `.tar.gz` into `to`.
pub(crate) fn unpack(archive: &Path, members: &[&str], to: &Path) -> bool {
    let Some(archive) = archive.to_str() else { return false };
    let arguments = [&["-xzf", archive, "--"][..], members].concat();
    crate::skillshare::run_in(Path::new("/usr/bin/tar"), &super::words(&arguments), &[("TAR_OPTIONS", "")],
        Duration::from_secs(60), to, Some(MAX_ARTIFACT)).is_ok_and(|run| run.ok)
}

pub(super) fn install(plan: Plan, program: &Program, folders: &[PathBuf]) -> Result<(), Stop> {
    let fail = |what: &str| Stop::new("ai_install", format!("Could not install {}: {what}. {}", program.full, program.how));
    let report = Report::start(program.id);
    let folder = plan.destination.parent().ok_or_else(|| fail("the destination is unavailable"))?;
    fs::create_dir_all(folder).map_err(|_| fail("the user’s bin folder could not be created"))?;
    let staging = tempfile::tempdir_in(folder).map_err(|_| fail("a private staging folder could not be created"))?;
    fetch(program.id, &plan.artifact.url, &plan.artifact.integrity, folder, staging.path(),
        &|bytes, total| report.downloading(bytes, total), || report.installing()).map_err(|why| fail(&why))?;
    stage_and_publish(&plan, program, folders, staging.path())
}

fn stage_and_publish(plan: &Plan, program: &Program, folders: &[PathBuf], staging: &Path) -> Result<(), Stop> {
    let fail = |what: &str| Stop::new("ai_install", format!("Could not install {}: {what}. {}", program.full, program.how));
    let download = staging.join("download");
    let binary = staging.join(plan.destination.file_name().unwrap_or_default());
    if let Some(member) = &plan.artifact.member {
        let target = staging.join(member);
        if !unpack(&download, &[member.as_str()], staging)
            || !target.symlink_metadata().is_ok_and(|metadata| metadata.is_file())
        {
            return Err(fail("the official archive did not contain its executable"));
        }
        fs::rename(target, &binary).map_err(|_| fail("the executable could not be staged"))?;
    } else {
        fs::rename(download, &binary).map_err(|_| fail("the executable could not be staged"))?;
    }
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).map_err(|_| fail("the executable could not be enabled"))?;
    if !valid_ai(program, &binary, folders) {
        return Err(fail("the verified executable could not report a supported version"));
    }
    fs::hard_link(&binary, &plan.destination).map_err(|_| fail("the executable could not be placed without overwriting an existing file"))?;
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_platforms_use_pinned_native_executables() {
        for (os, musl) in [("macos", false), ("linux", false), ("linux", true)] {
            for arch in ["aarch64", "x86_64"] {
                let claude = artifact("claude", os, arch, musl).unwrap();
                assert!(claude.url.ends_with("/claude") && claude.member.is_none());
                assert!(matches!(claude.integrity, Integrity::Sha256(hash) if hash.len() == 64));
                let codex = artifact("codex", os, arch, musl).unwrap();
                assert!(codex.url.ends_with(&format!("{}.tar.gz", codex.member.unwrap())));
                assert!(matches!(codex.integrity, Integrity::Sha256(hash) if hash.len() == 64));
                let opencode = artifact("opencode", os, arch, musl).unwrap();
                assert!(opencode.url.ends_with("-2.3.2.tgz"));
                assert_eq!(opencode.member.as_deref(), Some("package/bin/opencode"));
                assert!(matches!(opencode.integrity, Integrity::Sha512(hash) if STANDARD.decode(hash).unwrap().len() == 64));
                let antigravity = artifact("antigravity", os, arch, musl).unwrap();
                assert!(antigravity.url.ends_with(".tar.gz"));
                assert_eq!(antigravity.member.as_deref(), Some("antigravity"));
                assert!(matches!(antigravity.integrity, Integrity::Sha512Hex(hash) if hash.len() == 128));
            }
        }
        assert!(artifact("claude", "linux", "powerpc", false).is_none());
        assert!(artifact("antigravity", "linux", "powerpc", false).is_none());
    }

    #[test]
    fn codex_fixture_archive_publishes_only_the_versioned_executable_without_clobbering() {
        let root = tempfile::tempdir().unwrap();
        let program = super::super::ai_program("codex").unwrap();
        let artifact = artifact("codex", "linux", "x86_64", false).unwrap();
        let member = artifact.member.as_deref().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let fixture = b"#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho codex-cli 0.174.0\n";
        fs::write(source.join(member), fixture).unwrap();
        fs::write(source.join("unrelated"), b"keep in archive").unwrap();
        let staging = root.path().join("staging");
        fs::create_dir(&staging).unwrap();
        let archive = staging.join("download");
        let archive_fixture = || {
            assert!(std::process::Command::new("/usr/bin/tar")
                .env_remove("TAR_OPTIONS")
                .current_dir(&source)
                .arg("-czf").arg(&archive).arg(member).arg("unrelated")
                .status().unwrap().success());
        };
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let destination = bin.join("codex");
        let folders = [bin.clone()];

        archive_fixture();
        let plan = Plan {
            artifact: super::artifact("codex", "linux", "x86_64", false).unwrap(),
            destination: destination.clone(),
        };
        stage_and_publish(&plan, program, &folders, &staging).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), fixture);
        assert!(executable(&destination));
        assert_eq!(fs::read_dir(&bin).unwrap().count(), 1);
        assert!(!staging.join("unrelated").exists());

        fs::remove_file(staging.join("codex")).unwrap();
        fs::write(source.join(member), b"#!/bin/sh\necho codex-cli 9.9.9\n").unwrap();
        archive_fixture();
        let error = stage_and_publish(&plan, program, &folders, &staging).unwrap_err();
        assert!(error.message.contains("without overwriting"));
        assert_eq!(fs::read(&destination).unwrap(), fixture);
    }

    #[test]
    fn antigravity_fixture_archive_publishes_agy_executable() {
        let root = tempfile::tempdir().unwrap();
        let program = super::super::ai_program("antigravity").unwrap();
        let artifact = artifact("antigravity", "linux", "x86_64", false).unwrap();
        let member = artifact.member.as_deref().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let fixture = b"#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho 1.5.25\n";
        fs::write(source.join(member), fixture).unwrap();
        let staging = root.path().join("staging");
        fs::create_dir(&staging).unwrap();
        let archive = staging.join("download");
        assert!(std::process::Command::new("/usr/bin/tar")
            .env_remove("TAR_OPTIONS")
            .current_dir(&source)
            .arg("-czf").arg(&archive).arg(member)
            .status().unwrap().success());
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let destination = bin.join("agy");
        let folders = [bin.clone()];

        let plan = Plan { artifact, destination: destination.clone() };
        stage_and_publish(&plan, program, &folders, &staging).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), fixture);
        assert!(executable(&destination));
    }

    const QUICK: Patience = Patience {
        total: Duration::from_secs(20),
        stall_seconds: 1,
        idle_attempts: 2,
        pause: Duration::from_millis(5),
    };

    /// A stand-in for curl that runs `body` with `$out` and `$headers` set to the files it is told to write.
    fn fake_curl(root: &Path, body: &str) -> PathBuf {
        let file = root.join("curl");
        fs::write(&file, format!(
            "#!/bin/sh\necho run >> '{}/runs'\nwhile [ $# -gt 0 ]; do\n case \"$1\" in\n --output) out=$2 ;;\n --dump-header) headers=$2 ;;\n esac\n shift\ndone\n{body}\n",
            root.display()
        )).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        file
    }

    fn runs(root: &Path) -> usize {
        fs::read_to_string(root.join("runs")).unwrap_or_default().lines().count()
    }

    #[test]
    fn a_broken_download_goes_on_from_where_it_stopped_and_reports_its_size() {
        let root = tempfile::tempdir().unwrap();
        let partial = root.path().join("partial");
        let curl = fake_curl(root.path(), r#"
if [ -s "$out" ]; then
  printf 'HTTP/2 206\r\ncontent-range: bytes 3-5/6\r\ncontent-length: 3\r\n\r\n' > "$headers"
  printf def >> "$out"; printf 206; exit 0
fi
printf 'HTTP/2 302\r\ncontent-length: 99\r\n\r\nHTTP/2 200\r\ncontent-length: 6\r\n\r\n' > "$headers"
printf abc > "$out"; echo 'curl: (28) Operation too slow' >&2; printf 200; exit 28"#);
        let seen = Mutex::new(Vec::new());
        download(&curl, "https://example.com/a", &partial, root.path(), &QUICK,
            &|bytes, total| seen.lock().unwrap().push((bytes, total))).unwrap();
        assert_eq!(fs::read(&partial).unwrap(), b"abcdef");
        assert_eq!(runs(root.path()), 2);
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.first(), Some(&(0, None)));
        assert!(seen.contains(&(3, Some(6))), "{seen:?}");
        assert_eq!(seen.last(), Some(&(6, Some(6))));
    }

    #[test]
    fn a_download_that_brings_nothing_is_given_up_and_kept_for_the_next_time() {
        let root = tempfile::tempdir().unwrap();
        let partial = root.path().join("partial");
        let curl = fake_curl(root.path(), "echo 'curl: (28) Operation too slow' >&2; printf 000; exit 28");
        let why = download(&curl, "https://example.com/a", &partial, root.path(), &QUICK, &|_, _| {}).unwrap_err();
        assert!(why.contains("did not start"), "{why}");
        assert_eq!(runs(root.path()), 2, "attempts that bring nothing are bounded");

        fs::write(&partial, vec![0; 2_000_000]).unwrap();
        let why = download(&curl, "https://example.com/a", &partial, root.path(), &QUICK, &|_, _| {}).unwrap_err();
        assert!(why.contains("stopped after 2 MB") && why.contains("goes on from there"), "{why}");
        assert_eq!(length(&partial), 2_000_000);
    }

    #[test]
    fn a_server_that_cannot_resume_gets_one_fresh_start() {
        for refusal in ["printf 416; exit 0", "printf 416; echo 'curl: (22) error: 416' >&2; exit 22", "printf 200; echo 'curl: (33) no ranges' >&2; exit 33"] {
            let root = tempfile::tempdir().unwrap();
            let partial = root.path().join("partial");
            fs::write(&partial, b"wrong bytes").unwrap();
            let curl = fake_curl(root.path(), &format!("[ -s \"$out\" ] && {{ {refusal}; }}\nprintf new > \"$out\"; printf 200"));
            download(&curl, "https://example.com/a", &partial, root.path(), &QUICK, &|_, _| {}).unwrap();
            assert_eq!(fs::read(&partial).unwrap(), b"new");
            assert_eq!(runs(root.path()), 2);
        }
    }

    #[test]
    fn only_the_last_answer_names_the_full_size() {
        assert_eq!(total_size("HTTP/1.1 302 Found\r\nContent-Length: 5\r\n\r\n"), None);
        assert_eq!(total_size("HTTP/2 302\r\ncontent-length: 5\r\n\r\nHTTP/2 200\r\nContent-Length: 412000000\r\n"), Some(412_000_000));
        assert_eq!(total_size("HTTP/2 206\r\ncontent-length: 10\r\ncontent-range: bytes 90-99/100\r\n"), Some(100));
        assert_eq!(total_size("HTTP/2 206\r\ncontent-range: bytes 90-99/*\r\n"), None);
        assert_eq!(total_size(&format!("HTTP/2 200\r\ncontent-length: {}\r\n", MAX_ARTIFACT + 1)), None);
    }

    #[test]
    fn a_partial_belongs_to_one_artifact_and_older_ones_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let claude = artifact("claude", "macos", "aarch64", false).unwrap();
        let opencode = artifact("opencode", "macos", "aarch64", false).unwrap();
        let keep = partial_file(root.path(), "claude", &claude.integrity);
        let other = partial_file(root.path(), "opencode", &opencode.integrity);
        let old = root.path().join(".swarmhub-download-claude-0000");
        let binary = root.path().join("claude");
        for file in [&keep, &other, &old, &binary] {
            assert_eq!(file.parent(), Some(root.path()));
            fs::write(file, b"x").unwrap();
        }
        drop_stale_partials(root.path(), "claude", &keep);
        assert!(keep.exists() && other.exists() && binary.exists() && !old.exists());
        // Something else in its place is never written through.
        fs::remove_file(&keep).unwrap();
        std::os::unix::fs::symlink(&binary, &keep).unwrap();
        drop_stale_partials(root.path(), "claude", &keep);
        assert!(keep.symlink_metadata().is_err() && binary.exists());
    }

    #[test]
    fn a_download_that_is_already_complete_is_used_without_the_network() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        fs::create_dir(&staging).unwrap();
        let sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let partial = partial_file(root.path(), "node", &Integrity::Sha256(sha256));
        fs::write(&partial, b"abc").unwrap();
        // Not an address curl would take, so asking the network would fail.
        let archive = fetch_archive("node", "file:///dev/null", sha256, root.path(), &staging).unwrap();
        assert_eq!(fs::read(archive).unwrap(), b"abc");
        assert!(!partial.exists());
    }

    #[test]
    fn progress_is_reported_only_while_an_installation_runs() {
        assert_eq!(progress("fixture"), None);
        let report = Report::start("fixture");
        report.downloading(103, Some(412));
        assert_eq!(serde_json::to_value(progress("fixture")).unwrap(),
            serde_json::json!({"stage":"downloading","downloaded_bytes":103,"total_bytes":412}));
        report.installing();
        assert_eq!(serde_json::to_value(progress("fixture")).unwrap()["stage"], "installing");
        drop(report);
        assert_eq!(progress("fixture"), None);
    }

    #[test]
    fn changed_bytes_fail_both_integrity_checks() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), b"abc").unwrap();
        let sha256 = Integrity::Sha256("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let sha512 = Integrity::Sha512("3a81oZNherrMQXNJriBBMRLm+k6JqX6iCp7u5ktV05ohkpkqJ0/BqDa6PCOj/uu9RU1EI2Q86A4qmslPpUyknw==");
        let sha512_hex = Integrity::Sha512Hex("ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f");
        for checksum in [&sha256, &sha512, &sha512_hex] {
            assert!(verified(file.path(), checksum).unwrap());
        }
        fs::write(file.path(), b"changed").unwrap();
        for checksum in [&sha256, &sha512, &sha512_hex] {
            assert!(!verified(file.path(), checksum).unwrap());
        }
    }
}
