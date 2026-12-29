//! Per-helper temporary directories (`CLAUDE_CODE_TMPDIR`) and orphan reaping.
//!
//! Each helper launched by the workspace gets a private `0700` directory at
//! `<journal_dir>/helper-tmp/<launch_key>`, matching the workspace convention used
//! for `helpers.sock` and `reviews/`. Directories are removed once the owning helper
//! is confirmed stopped/gone (or its launch fails cleanly), and orphaned directories
//! older than [`ORPHAN_GRACE`] with no live owning helper are swept on startup and
//! periodically thereafter.

use std::{
    collections::HashSet,
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// Environment variable read by Claude Code for its temporary directory.
pub(crate) const ENV: &str = "CLAUDE_CODE_TMPDIR";

/// Directory name beside the workspace journal holding per-helper temp dirs.
pub(crate) const DIR_NAME: &str = "helper-tmp";

/// Grace period before an unowned `helper-tmp/<id>` directory is treated as an
/// orphan and swept, preventing races with a helper that is still mid-spawn.
pub(crate) const ORPHAN_GRACE: Duration = Duration::from_secs(10 * 60);

const MAX_ID_LEN: usize = 64;

/// Root directory for this workspace's per-helper temp dirs, beside `journal`.
pub(crate) fn root_dir(journal: &Path) -> PathBuf {
    journal.with_file_name(DIR_NAME)
}

/// Returns `true` only for safe single-component helper IDs / launch keys:
/// non-empty, at most 64 bytes, ASCII alphanumeric plus `-` and `_`.
/// Rejects `.`, `..`, path separators, NULs, whitespace, and control characters.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Expected path for helper `id` under `journal`'s `helper-tmp` root, or `None`
/// if `id` fails [`valid_id`].
#[cfg(test)]
pub(crate) fn path_for(journal: &Path, id: &str) -> Option<PathBuf> {
    valid_id(id).then(|| root_dir(journal).join(id))
}

fn verify_real_dir(dir: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("refusing non-directory or symlink path: {}", dir.display()),
        ));
    }
    Ok(())
}

fn ensure_real_dir(dir: &Path, create: bool) -> io::Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("refusing non-directory or symlink path: {}", dir.display()),
                ));
            }
            Ok(true)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if !create {
                return Ok(false);
            }
            match fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => Ok(true),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    verify_real_dir(dir)?;
                    Ok(true)
                }
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

fn check_contained(root: &Path, child: &Path) -> io::Result<()> {
    let canon_root = fs::canonicalize(root)?;
    let canon_child = fs::canonicalize(child)?;
    if canon_child.parent() != Some(canon_root.as_path()) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "refusing path outside helper-tmp root: {}",
                child.display()
            ),
        ));
    }
    Ok(())
}

/// Creates (or reuses if already a real directory) a private `0700` temp directory
/// for helper `id` inside `journal`'s `helper-tmp` root. Refuses invalid IDs,
/// symlinks at either the root or child path, and non-directories.
pub(crate) fn create(journal: &Path, id: &str) -> io::Result<PathBuf> {
    if !valid_id(id) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid helper temp dir id",
        ));
    }
    let root = root_dir(journal);
    ensure_real_dir(&root, true)?;
    let child = root.join(id);
    if child.parent() != Some(root.as_path()) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "helper temp dir escaped root",
        ));
    }
    ensure_real_dir(&child, true)?;
    check_contained(&root, &child)?;
    fs::set_permissions(&child, fs::Permissions::from_mode(0o700))?;
    Ok(child)
}

fn remove_validated(root: &Path, child: &Path) -> io::Result<bool> {
    if !ensure_real_dir(root, false)? {
        return Ok(false);
    }
    let Some(name) = child.file_name().and_then(|n| n.to_str()) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid helper temp dir name",
        ));
    };
    if !valid_id(name) || child.parent() != Some(root) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "helper temp dir outside root",
        ));
    }
    if !ensure_real_dir(child, false)? {
        return Ok(false);
    }
    match check_contained(root, child) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    }
    match fs::remove_dir_all(child) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Removes the per-helper temp directory for `id` if it exists as a real directory
/// directly inside `journal`'s `helper-tmp` root. Returns `Ok(true)` if removed,
/// `Ok(false)` if absent, or `Err` on invalid IDs, symlinks, or I/O failures.
pub(crate) fn remove_for_key(journal: &Path, id: &str) -> io::Result<bool> {
    if !valid_id(id) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid helper temp dir id",
        ));
    }
    let root = root_dir(journal);
    let child = root.join(id);
    remove_validated(&root, &child)
}

/// Async wrapper that offloads recursive directory deletion onto a blocking thread.
pub(crate) async fn remove_for_key_async(journal: PathBuf, id: String) -> io::Result<bool> {
    tokio::task::spawn_blocking(move || remove_for_key(&journal, &id))
        .await
        .map_err(|err| io::Error::other(format!("helper temp cleanup task failed: {err}")))?
}

/// Sweeps orphaned `helper-tmp/<id>` directories that are not in `active_keys`
/// and whose modification time is strictly older than `grace`.
/// Never follows symlinks and skips invalid directory names.
pub(crate) fn sweep_orphans(journal: &Path, active_keys: &HashSet<&str>, grace: Duration) -> usize {
    sweep_orphans_at(journal, active_keys, grace, SystemTime::now())
}

/// Async wrapper that offloads orphan directory scanning and recursive deletion onto a blocking thread.
pub(crate) async fn sweep_orphans_async(
    journal: PathBuf,
    active_keys: HashSet<String>,
    grace: Duration,
) -> usize {
    tokio::task::spawn_blocking(move || {
        let refs: HashSet<&str> = active_keys.iter().map(String::as_str).collect();
        sweep_orphans(&journal, &refs, grace)
    })
    .await
    .unwrap_or(0)
}

fn sweep_orphans_at(
    journal: &Path,
    active_keys: &HashSet<&str>,
    grace: Duration,
    now: SystemTime,
) -> usize {
    let root = root_dir(journal);
    if !matches!(ensure_real_dir(&root, false), Ok(true)) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(&root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !valid_id(name) || active_keys.contains(name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let is_old = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|elapsed| elapsed > grace);
        if !is_old {
            continue;
        }
        if matches!(remove_validated(&root, &path), Ok(true)) {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal_in(dir: &Path) -> PathBuf {
        dir.join("journal")
    }

    #[test]
    fn valid_id_rejects_traversal_and_unsafe_names() {
        for ok in [
            "0123456789abcdef0123456789abcdef",
            "helper_1-a",
            "A",
            &"a".repeat(MAX_ID_LEN),
        ] {
            assert!(valid_id(ok), "expected valid id: {ok:?}");
        }
        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "foo.bar",
            "foo bar",
            "foo\0bar",
            "foo\nbar",
            &"a".repeat(MAX_ID_LEN + 1),
        ] {
            assert!(!valid_id(bad), "expected rejected id: {bad:?}");
        }
    }

    #[test]
    fn create_uses_private_0700_dirs_and_remove_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal_in(dir.path());
        let id = "0123456789abcdef0123456789abcdef";

        let created = create(&journal, id).unwrap();
        assert_eq!(created, path_for(&journal, id).unwrap());
        assert!(created.is_dir());
        assert_eq!(
            fs::metadata(root_dir(&journal))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&created).unwrap().permissions().mode() & 0o777,
            0o700
        );

        // Nested temp files are removed cleanly on stop/cleanup.
        let nested = created.join("sub");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("scratch.tmp"), b"temp").unwrap();

        assert!(remove_for_key(&journal, id).unwrap());
        assert!(!created.exists());
        // Removing an already-absent dir is an idempotent no-op.
        assert!(!remove_for_key(&journal, id).unwrap());
    }

    #[test]
    fn create_and_remove_refuse_invalid_ids_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal_in(dir.path());
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("keep.txt");
        fs::write(&sentinel, b"must survive").unwrap();

        for bad in ["", ".", "..", "../escape", "a/b", "a..b"] {
            assert!(path_for(&journal, bad).is_none());
            assert!(create(&journal, bad).is_err());
            assert!(remove_for_key(&journal, bad).is_err());
        }

        // Symlink as child inside helper-tmp must be refused and target left intact.
        let root = root_dir(&journal);
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let link_id = "deadbeefdeadbeefdeadbeefdeadbeef";
        let child_link = root.join(link_id);
        std::os::unix::fs::symlink(outside.path(), &child_link).unwrap();

        assert!(create(&journal, link_id).is_err());
        assert!(remove_for_key(&journal, link_id).is_err());
        assert!(sentinel.exists());
        assert!(child_link.symlink_metadata().unwrap().file_type().is_symlink());

        // Symlink as helper-tmp root itself must also be refused.
        let dir2 = tempfile::tempdir().unwrap();
        let journal2 = journal_in(dir2.path());
        let root_link = root_dir(&journal2);
        std::os::unix::fs::symlink(outside.path(), &root_link).unwrap();

        assert!(create(&journal2, link_id).is_err());
        assert!(remove_for_key(&journal2, link_id).is_err());
        assert_eq!(sweep_orphans(&journal2, &HashSet::new(), Duration::ZERO), 0);
        assert!(sentinel.exists());
    }

    #[test]
    fn create_and_remove_refuse_regular_file_at_helper_path() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal_in(dir.path());
        let root = root_dir(&journal);
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let id = "11111111111111111111111111111111";
        let file = root.join(id);
        fs::write(&file, b"not a dir").unwrap();

        assert!(create(&journal, id).is_err());
        assert!(remove_for_key(&journal, id).is_err());
        assert!(file.exists());
    }

    #[test]
    fn sweep_orphans_keeps_active_recent_and_symlinks_and_removes_stale() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal_in(dir.path());
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("keep.txt");
        fs::write(&sentinel, b"must survive").unwrap();

        let active_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let recent_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let orphan_id = "cccccccccccccccccccccccccccccccc";
        let link_id = "dddddddddddddddddddddddddddddddd";

        let active_dir = create(&journal, active_id).unwrap();
        let recent_dir = create(&journal, recent_id).unwrap();
        let orphan_dir = create(&journal, orphan_id).unwrap();
        fs::write(orphan_dir.join("file.tmp"), b"stale").unwrap();

        let link_path = root_dir(&journal).join(link_id);
        std::os::unix::fs::symlink(outside.path(), &link_path).unwrap();

        let active: HashSet<&str> = [active_id].into_iter().collect();

        // Within grace period: nothing is removed.
        let now_within = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(sweep_orphans_at(&journal, &active, ORPHAN_GRACE, now_within), 0);
        assert!(active_dir.exists());
        assert!(recent_dir.exists());
        assert!(orphan_dir.exists());

        // Advance `recent_dir`? We instead test using `now` past ORPHAN_GRACE for orphan_dir
        // while keeping `recent_dir` untouched by verifying a future `now` removes unowned dirs
        // only when elapsed > grace, never active dirs, and never symlinks.
        let past_grace = SystemTime::now() + ORPHAN_GRACE + Duration::from_secs(5);
        // Set recent_dir's mtime forward using a freshly created dir after measuring `past_grace`
        // isn't needed: test exact boundary by setting `grace` vs `elapsed`.
        // First verify active_dir is kept and symlink target survives while orphan_dir is removed.
        let active_plus_recent: HashSet<&str> = [active_id, recent_id].into_iter().collect();
        assert_eq!(
            sweep_orphans_at(&journal, &active_plus_recent, ORPHAN_GRACE, past_grace),
            1
        );
        assert!(active_dir.exists(), "active helper dir must be preserved");
        assert!(recent_dir.exists(), "active-listed dir must be preserved");
        assert!(!orphan_dir.exists(), "stale orphan dir must be removed");
        assert!(sentinel.exists(), "symlink target must never be deleted");
        assert!(
            link_path.symlink_metadata().unwrap().file_type().is_symlink(),
            "symlink itself must be left untouched"
        );

        // With `now` before `recent_dir` mtime + grace, recent_dir stays even when unowned.
        assert_eq!(sweep_orphans_at(&journal, &active, ORPHAN_GRACE, now_within), 0);
        assert!(recent_dir.exists(), "recent unowned dir within grace must stay");

        // With a future `now` strictly past grace, unowned recent_dir is now reaped.
        assert_eq!(sweep_orphans_at(&journal, &active, ORPHAN_GRACE, past_grace), 1);
        assert!(!recent_dir.exists(), "unowned dir past grace must be reaped");
        assert!(active_dir.exists(), "active helper dir must remain");
    }

    #[test]
    fn concurrent_create_and_remove_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal_in(dir.path());
        let id = "11111111111111111111111111111111";

        let handles: Vec<_> = (0..8)
            .map(|i| {
                let j = journal.clone();
                let key = format!("{id}_{i}");
                std::thread::spawn(move || create(&j, &key).unwrap())
            })
            .collect();
        for handle in handles {
            assert!(handle.join().unwrap().is_dir());
        }

        let target = format!("{id}_0");
        let rm_handles: Vec<_> = (0..8)
            .map(|_| {
                let j = journal.clone();
                let key = target.clone();
                std::thread::spawn(move || remove_for_key(&j, &key))
            })
            .collect();
        let mut removed_count = 0usize;
        for handle in rm_handles {
            if handle.join().unwrap().expect("concurrent remove must not fail with NotFound") {
                removed_count += 1;
            }
        }
        // `std::fs::remove_dir_all` treats concurrent ENOENT as `Ok(())`, so more than one
        // racing thread may legitimately observe `Ok(true)`.
        assert!(removed_count >= 1, "at least one concurrent remove must report removal");
        assert!(!path_for(&journal, &target).unwrap().exists());
        assert!(!remove_for_key(&journal, &target).unwrap());
    }
}
