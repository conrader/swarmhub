//! A file a bot's reply links to on this machine, sent to the app only when it lies in that bot's own folder
//! (`core::bot_workspace_root()/<bot id>`). Replies often link files they never published; this lets the person
//! open them, old replies included, without letting a link reach anything else on the server.
//!
//! Every path component is opened relative to the one before it without following symbolic links, `..` is
//! refused, and the file must be one plain file (one hard link) no larger than a published file (`MAX_FILE`).

use crate::{
    Workspace,
    core::{self, MAX_FILE},
    results,
};
use axum::{
    Json, Router,
    extract::{Path, Query},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use rustix::{
    fd::OwnedFd,
    fs::{AtFlags, FileType, Mode, OFlags, open, openat, statat},
    io::Errno,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    ffi::OsStr,
    fs::File,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path as FilePath, PathBuf},
};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

/// Why a linked file was not sent. The app shows the message as the reason.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    NoFolder,
    Outside,
    Symlink,
    Missing,
    NotPlain,
    TooLarge,
    /// The server's account may not read it (EACCES, EPERM).
    Unreadable,
    /// Anything else that went wrong while reading (too many open files, an I/O error, a failed task).
    Failed,
}

impl Refusal {
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::NoFolder => {
                "This server keeps no folders for bots, so SwarmHub cannot open files a reply links to. Ask the bot to publish the file."
            }
            Self::Outside => {
                "This file is outside the bot’s own folder, so SwarmHub will not send it. Ask the bot to publish the file."
            }
            Self::Symlink => {
                "This link goes through a symbolic link, so SwarmHub will not send it. Ask the bot to publish the file."
            }
            Self::Missing => "This file is no longer on the bot’s machine.",
            Self::NotPlain => {
                "This is not a plain file, so SwarmHub will not send it. Ask the bot to publish the file."
            }
            Self::TooLarge => {
                "This file is larger than 8 MB, so SwarmHub will not send it. Ask the bot to publish a smaller copy."
            }
            Self::Unreadable => {
                "SwarmHub on the bot’s server is not allowed to read this file. Ask the bot to publish it."
            }
            Self::Failed => "The bot’s server could not read this file. Try again in a moment.",
        }
    }

    /// Never 403: the app reads 403 as a refused connection address.
    fn status(&self) -> StatusCode {
        match self {
            Self::Missing => StatusCode::NOT_FOUND,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Failed => StatusCode::INTERNAL_SERVER_ERROR,
            _ => StatusCode::UNPROCESSABLE_ENTITY,
        }
    }

    /// Only a missing entry is "gone": a path through a file (ENOTDIR) is gone too, but a permission error or a
    /// lack of resources is not.
    fn from_errno(error: Errno) -> Self {
        match error {
            Errno::NOENT | Errno::NOTDIR => Self::Missing,
            Errno::ACCESS | Errno::PERM => Self::Unreadable,
            _ => Self::Failed,
        }
    }

    fn from_io(error: &std::io::Error) -> Self {
        error
            .raw_os_error()
            .map_or(Self::Failed, |code| Self::from_errno(Errno::from_raw_os_error(code)))
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        (self.status(), Json(json!({ "error": self.message() }))).into_response()
    }
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new().route("/api/bots/{id}/linked-file", get(linked_file))
}

#[derive(Deserialize)]
struct LinkedQuery {
    path: String,
    inline: Option<u8>,
}

async fn linked_file(
    Path(bot): Path<String>,
    Query(query): Query<LinkedQuery>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let inline = query.inline.unwrap_or(0) != 0;
    let opened = tokio::task::spawn_blocking(move || {
        let roots = roots().ok_or(Refusal::NoFolder)?;
        open_verified(&roots, &bot, &query.path)
    })
    .await;
    match opened {
        Ok(Ok((name, file, meta))) => {
            crate::media_http::stream_disk_file(file, name, &meta, &headers, &method, inline).await
        }
        Ok(Err(refusal)) => refusal.into_response(),
        Err(_) => Refusal::Failed.into_response(),
    }
}

/// Where bot folders live: the canonical root first (the one opened), then the configured spelling, since a
/// reply may name either.
pub(crate) struct Roots {
    canonical: PathBuf,
    spellings: Vec<PathBuf>,
}

impl Roots {
    pub(crate) fn new(canonical: PathBuf, configured: Option<PathBuf>) -> Self {
        let mut spellings = vec![canonical.clone()];
        spellings.extend(configured.filter(|path| path.is_absolute() && *path != canonical));
        Self {
            canonical,
            spellings,
        }
    }
}

fn roots() -> Option<Roots> {
    let canonical = core::bot_workspace_root().ok().flatten()?;
    let configured = core::agent_cwd().ok().flatten().map(PathBuf::from).or_else(|| {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join("swarmhub-agents"))
    });
    Some(Roots::new(canonical, configured))
}

/// Opens and verifies the linked file at `path` inside `bot`'s folder without buffering its bytes in RAM.
pub(crate) fn open_verified(
    roots: &Roots,
    bot: &str,
    path: &str,
) -> Result<(String, File, std::fs::Metadata), Refusal> {
    let folder = core::bot_folder_name(bot).ok_or(Refusal::Outside)?;
    let path = FilePath::new(path);
    if !path.is_absolute()
        || path.as_os_str().as_bytes().contains(&0)
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(Refusal::Outside);
    }
    let rest = roots
        .spellings
        .iter()
        .find_map(|root| path.strip_prefix(root.join(&folder)).ok())
        .ok_or(Refusal::Outside)?;
    let names = rest
        .components()
        .map(|part| match part {
            Component::Normal(name) => Ok(name),
            _ => Err(Refusal::Outside),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (name, folders) = names.split_last().ok_or(Refusal::Outside)?;
    let root = open(&roots.canonical, DIRECTORY, Mode::empty()).map_err(|error| match error {
        Errno::NOENT | Errno::NOTDIR => Refusal::NoFolder,
        error => Refusal::from_errno(error),
    })?;
    let mut dir = step(&root, OsStr::new(&folder))?;
    for each in folders {
        dir = step(&dir, each)?;
    }
    let before = statat(&dir, *name, AtFlags::SYMLINK_NOFOLLOW).map_err(Refusal::from_errno)?;
    match FileType::from_raw_mode(before.st_mode) {
        FileType::RegularFile => {}
        FileType::Symlink => return Err(Refusal::Symlink),
        _ => return Err(Refusal::NotPlain),
    }
    let opened = openat(&dir, *name, FILE, Mode::empty()).map_err(|error| why(&dir, name, error))?;
    let file = File::from(opened);
    let meta = file.metadata().map_err(|error| Refusal::from_io(&error))?;
    if meta.dev() != before.st_dev as u64 || meta.ino() != before.st_ino as u64 {
        return Err(Refusal::Missing);
    }
    if meta.is_file() && meta.len() > MAX_FILE as u64 {
        return Err(Refusal::TooLarge);
    }
    if !results::bounded_regular_artifact(&meta, MAX_FILE) {
        return Err(Refusal::NotPlain);
    }
    Ok((name.to_string_lossy().into_owned(), file, meta))
}

/// The linked file at `path` when it lies in the folder of the app's bot `bot`: its name and contents.
/// Checked by name only (no link is followed, no `..` is read) and then opened one component at a time from the
/// canonical root, so a link or a renamed folder cannot move the walk elsewhere between check and open.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn read(roots: &Roots, bot: &str, path: &str) -> Result<(String, Vec<u8>), Refusal> {
    let (name, mut file, _meta) = open_verified(roots, bot, path)?;
    let mut data = Vec::new();
    (&mut file)
        .take(MAX_FILE as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|error| Refusal::from_io(&error))?;
    if data.len() > MAX_FILE {
        return Err(Refusal::TooLarge);
    }
    Ok((name, data))
}

/// Opens the folder `name` inside `dir`, refusing a symbolic link.
fn step(dir: &OwnedFd, name: &OsStr) -> Result<OwnedFd, Refusal> {
    openat(dir, name, DIRECTORY, Mode::empty()).map_err(|error| why(dir, name, error))
}

/// Systems differ in the error a refused link gives (ELOOP, ENOTDIR, EMLINK), so look at the entry itself;
/// anything that is not a link keeps the reason the open gave.
fn why(dir: &OwnedFd, name: &OsStr, error: Errno) -> Refusal {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => Refusal::Symlink,
        _ => Refusal::from_errno(error),
    }
}

#[cfg(test)]
mod tests {
    use super::{Refusal, Roots, read};
    use crate::core::MAX_FILE;
    use std::{fs, os::unix::fs::symlink, path::Path};

    const BOT: &str = "264AA7D8-3C46-48C1-974A-D13023343A35";
    const FOLDER: &str = "264aa7d8-3c46-48c1-974a-d13023343a35";
    const OTHER: &str = "11111111-2222-3333-4444-555555555555";

    struct Fixture {
        _temp: tempfile::TempDir,
        root: std::path::PathBuf,
        outside: std::path::PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let root = base.join("agents");
            let outside = base.join("outside");
            fs::create_dir_all(root.join(FOLDER).join("research/studies")).unwrap();
            fs::create_dir_all(root.join(OTHER)).unwrap();
            fs::create_dir_all(&outside).unwrap();
            fs::write(
                root.join(FOLDER).join("research/studies/study.md"),
                "# Study\n",
            )
            .unwrap();
            fs::write(root.join(OTHER).join("secret.md"), "other bot").unwrap();
            fs::write(outside.join("secret.md"), "outside").unwrap();
            Self {
                _temp: temp,
                root,
                outside,
            }
        }

        fn roots(&self) -> Roots {
            Roots::new(self.root.clone(), None)
        }

        fn path(&self, rest: &str) -> String {
            format!("{}/{FOLDER}/{rest}", self.root.display())
        }
    }

    #[test]
    fn sends_a_file_inside_the_bots_folder() {
        let f = Fixture::new();
        let (name, data) = read(&f.roots(), BOT, &f.path("research/studies/study.md")).unwrap();
        assert_eq!(name, "study.md");
        assert_eq!(data, b"# Study\n");
    }

    #[test]
    fn accepts_the_configured_spelling_of_the_root() {
        let f = Fixture::new();
        let alias = f.root.parent().unwrap().join("alias");
        symlink(&f.root, &alias).unwrap();
        let roots = Roots::new(f.root.clone(), Some(alias.clone()));
        let path = format!("{}/{FOLDER}/research/studies/study.md", alias.display());
        assert_eq!(read(&roots, BOT, &path).unwrap().1, b"# Study\n");
        // Only the root's own spelling may be a link; nothing below it.
        let unconfigured = Roots::new(f.root.clone(), None);
        assert_eq!(read(&unconfigured, BOT, &path), Err(Refusal::Outside));
    }

    #[test]
    fn refuses_parent_steps_even_when_they_land_inside() {
        let f = Fixture::new();
        for rest in [
            "../../outside/secret.md",
            "research/../research/studies/study.md",
            &format!("../{OTHER}/secret.md"),
        ] {
            assert_eq!(read(&f.roots(), BOT, &f.path(rest)), Err(Refusal::Outside), "{rest}");
        }
    }

    #[test]
    fn refuses_another_bots_folder_and_paths_outside_the_root() {
        let f = Fixture::new();
        let other = format!("{}/{OTHER}/secret.md", f.root.display());
        assert_eq!(read(&f.roots(), BOT, &other), Err(Refusal::Outside));
        let outside = f.outside.join("secret.md");
        assert_eq!(
            read(&f.roots(), BOT, outside.to_str().unwrap()),
            Err(Refusal::Outside)
        );
        assert_eq!(read(&f.roots(), BOT, "/etc/passwd"), Err(Refusal::Outside));
        assert_eq!(read(&f.roots(), BOT, "study.md"), Err(Refusal::Outside));
        assert_eq!(read(&f.roots(), BOT, &f.path("")), Err(Refusal::Outside));
        // A bot id that is not one cannot name a folder.
        let path = format!("{}/agent-x/study.md", f.root.display());
        assert_eq!(read(&f.roots(), "agent-x", &path), Err(Refusal::Outside));
    }

    #[test]
    fn refuses_a_symlinked_file_or_folder() {
        let f = Fixture::new();
        let folder = f.root.join(FOLDER);
        symlink(f.outside.join("secret.md"), folder.join("file-link.md")).unwrap();
        symlink(&f.outside, folder.join("dir-link")).unwrap();
        symlink(folder.join("research/studies/study.md"), folder.join("inside-link.md")).unwrap();
        for rest in ["file-link.md", "dir-link/secret.md", "inside-link.md"] {
            assert_eq!(read(&f.roots(), BOT, &f.path(rest)), Err(Refusal::Symlink), "{rest}");
        }
    }

    #[test]
    fn refuses_a_bot_folder_that_is_a_symlink() {
        let f = Fixture::new();
        let bot = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        symlink(&f.outside, f.root.join(bot)).unwrap();
        let path = format!("{}/{bot}/secret.md", f.root.display());
        assert_eq!(read(&f.roots(), bot, &path), Err(Refusal::Symlink));
    }

    #[test]
    fn refuses_what_is_not_one_plain_file() {
        let f = Fixture::new();
        let folder = f.root.join(FOLDER);
        assert_eq!(read(&f.roots(), BOT, &f.path("research")), Err(Refusal::NotPlain));
        let fifo = folder.join("pipe");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(read(&f.roots(), BOT, &f.path("pipe")), Err(Refusal::NotPlain));
        // A second name for a file elsewhere: refused like published files are.
        fs::hard_link(f.outside.join("secret.md"), folder.join("hard.md")).unwrap();
        assert_eq!(read(&f.roots(), BOT, &f.path("hard.md")), Err(Refusal::NotPlain));
    }

    #[test]
    fn refuses_a_file_too_large_to_publish_and_reports_missing_ones() {
        let f = Fixture::new();
        let big = f.root.join(FOLDER).join("big.bin");
        fs::File::create(&big)
            .unwrap()
            .set_len(MAX_FILE as u64 + 1)
            .unwrap();
        assert_eq!(read(&f.roots(), BOT, &f.path("big.bin")), Err(Refusal::TooLarge));
        let exact = f.root.join(FOLDER).join("exact.bin");
        fs::File::create(&exact).unwrap().set_len(MAX_FILE as u64).unwrap();
        assert_eq!(read(&f.roots(), BOT, &f.path("exact.bin")).unwrap().1.len(), MAX_FILE);
        assert_eq!(read(&f.roots(), BOT, &f.path("gone.md")), Err(Refusal::Missing));
        assert_eq!(read(&f.roots(), BOT, &f.path("gone/x.md")), Err(Refusal::Missing));
        assert_eq!(
            read(&f.roots(), BOT, &f.path("research/studies/study.md/x")),
            Err(Refusal::Missing)
        );
        assert!(Path::new(&f.path("gone.md")).is_absolute());
    }

    #[test]
    fn refusals_never_use_the_status_the_app_reads_as_a_refused_host() {
        use axum::response::IntoResponse;
        for refusal in [
            Refusal::NoFolder,
            Refusal::Outside,
            Refusal::Symlink,
            Refusal::Missing,
            Refusal::NotPlain,
            Refusal::TooLarge,
            Refusal::Unreadable,
            Refusal::Failed,
        ] {
            let status = refusal.into_response().status();
            assert!(status.is_client_error() || status.is_server_error());
            assert!(status.as_u16() != 403 && status.as_u16() != 401);
        }
    }

    #[test]
    fn only_a_missing_entry_reads_as_gone() {
        use rustix::io::Errno;
        assert_eq!(Refusal::from_errno(Errno::NOENT), Refusal::Missing);
        assert_eq!(Refusal::from_errno(Errno::NOTDIR), Refusal::Missing);
        assert_eq!(Refusal::from_errno(Errno::ACCESS), Refusal::Unreadable);
        assert_eq!(Refusal::from_errno(Errno::PERM), Refusal::Unreadable);
        assert_eq!(Refusal::from_errno(Errno::MFILE), Refusal::Failed);
        assert_eq!(Refusal::from_errno(Errno::IO), Refusal::Failed);
        assert_eq!(
            Refusal::from_io(&std::io::Error::other("no code")),
            Refusal::Failed
        );
        assert_eq!(
            Refusal::Failed.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn a_file_or_folder_the_server_may_not_read_is_not_called_gone() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return; // root reads regardless of mode bits
        }
        let f = Fixture::new();
        let folder = f.root.join(FOLDER);
        fs::write(folder.join("locked.md"), "x").unwrap();
        fs::set_permissions(folder.join("locked.md"), fs::Permissions::from_mode(0o000)).unwrap();
        fs::create_dir(folder.join("closed")).unwrap();
        fs::write(folder.join("closed/inner.md"), "x").unwrap();
        fs::set_permissions(folder.join("closed"), fs::Permissions::from_mode(0o000)).unwrap();
        let locked = read(&f.roots(), BOT, &f.path("locked.md"));
        let closed = read(&f.roots(), BOT, &f.path("closed/inner.md"));
        fs::set_permissions(folder.join("closed"), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(locked, Err(Refusal::Unreadable));
        assert_eq!(closed, Err(Refusal::Unreadable));
    }
}
