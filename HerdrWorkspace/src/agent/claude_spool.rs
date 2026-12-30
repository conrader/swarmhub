//! Durable local spool fallback for Claude Code `Stop` hook replies when SQLite is busy or stalled.
//!
//! When `capture-claude-reply` cannot persist directly to the journal within its retry window,
//! it atomically writes a private (0600) JSON entry into `<journal_dir>/claude-reply-spool/`.
//! The workspace daemon drains entries oldest-first through its serialized `History` writer on
//! startup and on periodic `bots::desk` ticks.

use crate::history::{self, History, ReplyPublishOutcome};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

pub(crate) const SPOOL_DIR_NAME: &str = "claude-reply-spool";
pub(crate) const MAX_SPOOL_FILE_BYTES: u64 = 256 * 1024;
pub(crate) const MAX_DRAIN_PER_TICK: usize = 32;
pub(crate) const MAX_SPOOL_AGE_MS: i64 = 24 * 60 * 60 * 1_000;
const STALE_TMP_AGE: Duration = Duration::from_secs(300);

static SPOOL_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SpoolEntry {
    pub(crate) launch_key: String,
    pub(crate) source: String,
    pub(crate) text: String,
    pub(crate) event_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) transcript_path: Option<PathBuf>,
    pub(crate) at_ms: i64,
}

pub(crate) fn spool_dir(journal: &Path) -> Option<PathBuf> {
    journal
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(SPOOL_DIR_NAME))
}

/// Returns a deterministic idempotency key for a Claude Code Stop reply.
/// Uses `claude:<session>:<prompt>:<sha256>` when both IDs are present, otherwise a
/// deterministic SHA-256 fallback keyed on `(launch_key, session_id, prompt_id, at_ms, text)`.
pub(crate) fn event_key(
    launch_key: &str,
    session_id: Option<&str>,
    prompt_id: Option<&str>,
    text: &str,
    at_ms: i64,
) -> String {
    if let Some(key) = super::claude_missed::event_key(session_id, prompt_id, text) {
        return key;
    }
    let mut hasher = Sha256::new();
    hasher.update(launch_key.as_bytes());
    hasher.update(b"\0");
    hasher.update(session_id.map(str::trim).unwrap_or_default().as_bytes());
    hasher.update(b"\0");
    hasher.update(prompt_id.map(str::trim).unwrap_or_default().as_bytes());
    hasher.update(b"\0");
    hasher.update(at_ms.to_be_bytes());
    hasher.update(b"\0");
    hasher.update(text.as_bytes());
    format!("claude-spool:{:x}", hasher.finalize())
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: `geteuid()` is thread-safe, takes no arguments, and cannot fail.
    unsafe { libc::geteuid() }
}

fn validate_spool_dir(dir: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::other(
            "Claude reply spool path must be a real directory, not a symlink.",
        ));
    }
    #[cfg(unix)]
    if meta.uid() != current_euid() || meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "Claude reply spool directory must be owned by the current user with mode 0700.",
        ));
    }
    Ok(())
}

/// Atomically writes a spool entry (`0600`, write temp file + `fsync` + `rename`) into
/// `<journal_dir>/claude-reply-spool/<ts>-<pid>-<seq>.json`.
pub(crate) fn write_entry(journal: &Path, entry: &SpoolEntry) -> io::Result<PathBuf> {
    let journal_dir = journal
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid journal path"))?;
    if !journal_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "journal directory does not exist",
        ));
    }
    let dir = journal_dir.join(SPOOL_DIR_NAME);
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    validate_spool_dir(&dir)?;

    let payload = serde_json::to_vec(entry).map_err(io::Error::other)?;
    if payload.len() as u64 > MAX_SPOOL_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "spool payload exceeds 256 KiB limit",
        ));
    }

    let ts = u64::try_from(entry.at_ms).unwrap_or(0);
    let pid = std::process::id();
    let seq = SPOOL_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".{ts:016}-{pid}-{seq}.tmp"));
    let final_path = dir.join(format!("{ts:016}-{pid}-{seq}.json"));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp_path)?;
    let write_res = (|| -> io::Result<()> {
        file.write_all(&payload)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Ok(dir_handle) = File::open(&dir) {
        let _ = dir_handle.sync_all();
    }
    Ok(final_path)
}

fn is_spool_tmp_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| s.ends_with(".tmp"))
}

fn is_spool_json_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| s.ends_with(".json"))
}

fn is_stale_tmp(path: &Path, now_sys: SystemTime) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    !meta.file_type().is_symlink()
        && meta.is_file()
        && meta
            .modified()
            .ok()
            .is_some_and(|modified| now_sys.duration_since(modified).unwrap_or_default() > STALE_TMP_AGE)
}

/// Fast-path check: returns `false` with zero DB/lock overhead when the spool directory
/// does not exist or has no pending `.json` entries or stale (>5m) `.tmp` files.
/// Fresh `.tmp` files are ignored so active hook writes never trigger `spawn_blocking` every tick.
pub(crate) fn has_entries(journal: &Path) -> bool {
    let Some(dir) = spool_dir(journal) else {
        return false;
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return false;
    };
    let now_sys = SystemTime::now();
    for entry in rd.flatten() {
        let name = entry.file_name();
        if is_spool_json_name(&name) {
            return true;
        }
        if is_spool_tmp_name(&name) && is_stale_tmp(&entry.path(), now_sys) {
            return true;
        }
    }
    false
}

fn claude_transcript_roots(history: &History) -> Vec<PathBuf> {
    let mut homes = vec![super::claude_config_dir()];
    if let Ok(reader) = history.reader()
        && let Ok(mut stmt) =
            reader.prepare("SELECT cred_dir FROM ai_accounts WHERE program='claude'")
        && let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0))
    {
        homes.extend(rows.flatten().map(PathBuf::from));
    }
    let mut roots = Vec::new();
    for home in homes {
        for sub in ["projects", "transcripts"] {
            if let Ok(canon) = fs::canonicalize(home.join(sub)) {
                roots.push(canon);
            }
        }
    }
    #[cfg(test)]
    if let Ok(canon_tmp) = fs::canonicalize(std::env::temp_dir()) {
        roots.push(canon_tmp);
    }
    roots
}

fn validate_transcript_path_under(path: &Path, allowed_roots: &[PathBuf]) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    if meta.uid() != current_euid() {
        return None;
    }
    let canonical = fs::canonicalize(path).ok()?;
    allowed_roots
        .iter()
        .any(|root| canonical.starts_with(root))
        .then_some(canonical)
}

enum ReadSpool {
    Valid(SpoolEntry),
    Invalid(&'static str),
    Missing,
    IoError(io::Error),
}

fn read_spool_entry(path: &Path, now_ms: i64) -> ReadSpool {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ReadSpool::Missing,
        #[cfg(unix)]
        Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::EMLINK)) => {
            return ReadSpool::Invalid("symlink");
        }
        Err(err) => return ReadSpool::IoError(err),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => return ReadSpool::IoError(err),
    };
    if !meta.is_file() {
        return ReadSpool::Invalid("not a regular file");
    }
    #[cfg(unix)]
    if meta.uid() != current_euid() {
        return ReadSpool::Invalid("wrong owner");
    }
    if meta.len() > MAX_SPOOL_FILE_BYTES {
        return ReadSpool::Invalid("oversized");
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    if let Err(err) = file.take(MAX_SPOOL_FILE_BYTES + 1).read_to_end(&mut bytes) {
        return ReadSpool::IoError(err);
    }
    if bytes.len() as u64 > MAX_SPOOL_FILE_BYTES {
        return ReadSpool::Invalid("oversized");
    }
    let entry: SpoolEntry = match serde_json::from_slice(&bytes) {
        Ok(entry) => entry,
        Err(_) => return ReadSpool::Invalid("corrupt json"),
    };
    if entry.launch_key.trim().is_empty()
        || entry.launch_key.len() > 128
        || entry.launch_key.chars().any(char::is_control)
    {
        return ReadSpool::Invalid("invalid launch_key");
    }
    if entry.source.trim().is_empty()
        || entry.source.len() > 64
        || entry.source.chars().any(char::is_control)
    {
        return ReadSpool::Invalid("invalid source");
    }
    if entry.text.trim().is_empty() || entry.text.len() > super::MAX_TEXT {
        return ReadSpool::Invalid("invalid text");
    }
    if entry.event_key.trim().is_empty()
        || entry.event_key.len() > 256
        || entry.event_key.chars().any(char::is_control)
    {
        return ReadSpool::Invalid("invalid event_key");
    }
    if entry.at_ms <= 0 || now_ms.saturating_sub(entry.at_ms) > MAX_SPOOL_AGE_MS {
        return ReadSpool::Invalid("stale");
    }
    ReadSpool::Valid(entry)
}

fn remove_spool_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        eprintln!(
            "Failed to remove Claude reply spool file {}: {err}",
            path.file_name().and_then(OsStr::to_str).unwrap_or("entry")
        );
    }
}

/// Drains up to [`MAX_DRAIN_PER_TICK`] spooled Claude Code replies oldest-first through the
/// daemon's serialized `History` writer. Cleans up stale `.tmp` files even when no `.json`
/// entries exist, and returns immediately with zero DB/lock overhead if there are no `.json` entries.
pub(crate) fn drain(history: &History) -> usize {
    let Some(dir) = spool_dir(history.file()) else {
        return 0;
    };
    match validate_spool_dir(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return 0,
        Err(err) => {
            eprintln!("Claude reply spool directory rejected: {err}");
            return 0;
        }
    }
    let read_dir = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return 0,
        Err(err) => {
            eprintln!("Claude reply spool directory unreadable: {err}");
            return 0;
        }
    };

    let now_sys = SystemTime::now();
    let mut candidates: Vec<(std::ffi::OsString, PathBuf)> = Vec::new();
    for entry in read_dir {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name();
        let path = entry.path();
        if is_spool_tmp_name(&name) {
            if is_stale_tmp(&path, now_sys) {
                remove_spool_file(&path);
            }
            continue;
        }
        if !is_spool_json_name(&name) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                eprintln!(
                    "Dropping invalid Claude reply spool entry (symlink): {}",
                    name.to_string_lossy()
                );
                remove_spool_file(&path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
        }
        candidates.push((name, path));
    }

    if candidates.is_empty() {
        return 0;
    }

    candidates.sort_by(|(a, _), (b, _)| a.cmp(b));
    candidates.truncate(MAX_DRAIN_PER_TICK);

    let now_ms = history::now();
    let mut drained = 0usize;
    let mut recover_targets: BTreeSet<(String, PathBuf)> = BTreeSet::new();

    for (name, path) in candidates {
        let label = name.to_string_lossy();
        let entry = match read_spool_entry(&path, now_ms) {
            ReadSpool::Valid(entry) => entry,
            ReadSpool::Missing => continue,
            ReadSpool::Invalid(reason) => {
                eprintln!("Dropping invalid Claude reply spool entry ({reason}): {label}");
                remove_spool_file(&path);
                continue;
            }
            ReadSpool::IoError(err) => {
                eprintln!("Deferring unreadable Claude reply spool entry {label}: {err}");
                continue;
            }
        };

        match history.publish_spooled_reply(
            &entry.launch_key,
            &entry.source,
            &entry.text,
            &entry.event_key,
            entry.at_ms,
        ) {
            ReplyPublishOutcome::Saved => {
                remove_spool_file(&path);
                drained += 1;
                if let Some(transcript) = entry.transcript_path {
                    recover_targets.insert((entry.launch_key, transcript));
                }
            }
            ReplyPublishOutcome::LaunchNotFound => {
                eprintln!("Dropping Claude reply spool entry for unknown launch: {label}");
                remove_spool_file(&path);
            }
            ReplyPublishOutcome::PermanentError => {
                eprintln!(
                    "Dropping Claude reply spool entry after permanent storage error: {label}"
                );
                remove_spool_file(&path);
            }
            ReplyPublishOutcome::TransientError => {
                // DB-wide busy/lock contention: stop draining for this tick and retry on the next.
                eprintln!(
                    "Deferring Claude reply spool drain on transient storage error: {label}"
                );
                break;
            }
        }
    }

    if !recover_targets.is_empty() {
        let allowed_roots = claude_transcript_roots(history);
        for (launch_key, transcript) in recover_targets {
            let Some(canonical) = validate_transcript_path_under(&transcript, &allowed_roots)
            else {
                eprintln!(
                    "Skipping Claude reply spool transcript recovery for rejected path: {}",
                    transcript
                        .file_name()
                        .and_then(OsStr::to_str)
                        .unwrap_or("transcript")
                );
                continue;
            };
            if let Err(err) =
                super::claude_missed::recover_on_history(history, &launch_key, &canonical)
            {
                eprintln!("Claude reply spool transcript recovery deferred: {err}");
            }
        }
    }

    drained
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{TransactionBehavior, params};
    use serde_json::json;

    const TAG: &str = "[SwarmHub message #";

    fn prompt_record(task: i64) -> serde_json::Value {
        json!({
            "type": "user",
            "isSidechain": false,
            "message": {
                "role": "user",
                "content": format!("\n<pasted_content id=\"p\">\n{TAG}{task}]\nStatus?\n</pasted_content>")
            }
        })
    }

    fn reply_record(id: &str, text: &str, stop: &str) -> serde_json::Value {
        json!({
            "type": "assistant",
            "isSidechain": false,
            "message": {
                "id": id,
                "stop_reason": stop,
                "content": [{"type": "text", "text": text}]
            }
        })
    }

    fn fixture() -> (tempfile::TempDir, History, String, crate::core::Terminal, i64) {
        let tmp = tempfile::tempdir().unwrap();
        let db = History::open_at(&tmp.path().join("db")).unwrap();
        let (launch, key) = db
            .start_launch("core", "worker-a", "Start", None, r#"{"harness":"Claude Code"}"#, "")
            .unwrap()
            .unwrap();
        let terminal: crate::core::Terminal =
            serde_json::from_value(json!({"address":"t1","state":"live","created_ms":1})).unwrap();
        db.finish(launch, history::State::Sent, None, Some(&terminal))
            .unwrap();
        let (task, _) = db
            .start_task("core", &terminal, "Check status", None, false, &[])
            .unwrap();
        db.finish(task, history::State::Sent, None, None).unwrap();
        {
            let conn = db.db().unwrap();
            conn.execute("UPDATE journal SET task_origin='user' WHERE id=?1", [task])
                .unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO task_status(bot, client_id, task, state) VALUES('bot-a', 'client-1', ?1, 'working')",
                [task],
            )
            .unwrap();
        }
        db.set_active_task(&key, task, true).unwrap();
        (tmp, db, key, terminal, task)
    }

    #[test]
    fn spool_write_on_busy_creates_private_valid_json_with_and_without_ids() {
        let (tmp, history, key, ..) = fixture();
        let transcript = tmp.path().join("session.jsonl");
        let now_ms = history::now();

        // Case 1: Real SQLite DatabaseBusy (code 5) via an active IMMEDIATE writer transaction
        // with session_id and prompt_id present.
        {
            let mut db = history.db().unwrap();
            let writer = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let outcome = super::super::publish_claude_stop_reply(
                history.file(),
                &key,
                "Busy fallback answer",
                Some("sess-1"),
                Some("prompt-1"),
                Some(&transcript),
                now_ms,
                Duration::ZERO,
            )
            .unwrap();
            assert_eq!(outcome, super::super::PublishStopOutcome::Spooled);
            writer.commit().unwrap();
        }

        let dir = spool_dir(history.file()).unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let files: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        assert_eq!(files.len(), 1);
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(&files[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let saved: SpoolEntry = serde_json::from_slice(&fs::read(&files[0]).unwrap()).unwrap();
        assert_eq!(saved.launch_key, key);
        assert_eq!(saved.source, "Claude Code");
        assert_eq!(saved.text, "Busy fallback answer");
        assert_eq!(
            saved.event_key,
            super::super::claude_missed::event_key(
                Some("sess-1"),
                Some("prompt-1"),
                "Busy fallback answer",
            )
            .unwrap()
        );
        assert_eq!(saved.transcript_path, Some(transcript));
        assert_eq!(saved.at_ms, now_ms);

        // Case 2: Real SQLite DatabaseBusy with absent session_id/prompt_id uses SHA-256 fallback key.
        {
            let mut db = history.db().unwrap();
            let writer = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let outcome = super::super::publish_claude_stop_reply(
                history.file(),
                &key,
                "Busy fallback without ids",
                None,
                None,
                None,
                now_ms + 1,
                Duration::ZERO,
            )
            .unwrap();
            assert_eq!(outcome, super::super::PublishStopOutcome::Spooled);
            writer.commit().unwrap();
        }

        let mut all_files: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        all_files.sort();
        assert_eq!(all_files.len(), 2);
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(&all_files[1])
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let second: SpoolEntry = serde_json::from_slice(&fs::read(&all_files[1]).unwrap()).unwrap();
        assert!(second.event_key.starts_with("claude-spool:"));
        assert_eq!(
            second.event_key,
            event_key(&key, None, None, "Busy fallback without ids", now_ms + 1)
        );
    }

    #[test]
    fn daemon_drain_persists_once_clears_active_state_and_is_idempotent() {
        let (_tmp, history, key, _terminal, task) = fixture();

        // Fast-path when spool dir does not exist.
        assert!(!has_entries(history.file()));
        assert_eq!(drain(&history), 0);

        let now_ms = history::now();
        let entry = SpoolEntry {
            launch_key: key.clone(),
            source: "Claude Code".to_owned(),
            text: "All checks green.".to_owned(),
            event_key: event_key(&key, Some("s1"), Some("p1"), "All checks green.", now_ms),
            transcript_path: None,
            at_ms: now_ms,
        };
        let spooled = write_entry(history.file(), &entry).unwrap();
        assert!(spooled.is_file());
        assert!(has_entries(history.file()));

        assert_eq!(drain(&history), 1);
        assert!(!spooled.exists());
        assert!(!has_entries(history.file()));

        {
            let conn = history.db().unwrap();
            let (reply_id, text, reply_to): (i64, String, Option<i64>) = conn
                .query_row(
                    "SELECT id, text, reply_to_id FROM journal WHERE reply_for=?1 AND kind='reply'",
                    [&key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(text, "All checks green.");
            assert_eq!(reply_to, Some(task));

            let linked: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM journal_reply_links WHERE reply_id=?1 AND task_id=?2)",
                    params![reply_id, task],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(linked);

            let receipted: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM task_reply_receipts WHERE task=?1 AND reply=?2)",
                    params![task, reply_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(receipted);

            let active_count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM session_active_task WHERE launch_key=?1",
                    [&key],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(active_count, 0);

            let status_count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM task_status WHERE task=?1",
                    [task],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status_count, 0);
        }

        // Re-draining the exact same payload must be 100% idempotent.
        let dup_file = write_entry(history.file(), &entry).unwrap();
        assert_eq!(drain(&history), 1);
        assert!(!dup_file.exists());
        let reply_count: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply'",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reply_count, 1);
    }

    #[test]
    fn daemon_drain_retains_spool_on_transient_error_and_retries_later() {
        let (_tmp, history, key, ..) = fixture();
        let now_ms = history::now();
        let entry = SpoolEntry {
            launch_key: key.clone(),
            source: "Claude Code".to_owned(),
            text: "Retry me later.".to_owned(),
            event_key: event_key(&key, Some("s2"), Some("p2"), "Retry me later.", now_ms),
            transcript_path: None,
            at_ms: now_ms,
        };
        let spooled = write_entry(history.file(), &entry).unwrap();

        // Simulate genuine DatabaseBusy by holding a BEGIN IMMEDIATE transaction on a second
        // connection while `history.db()` uses a tiny busy_timeout.
        history
            .db()
            .unwrap()
            .busy_timeout(Duration::from_millis(20))
            .unwrap();
        {
            let mut blocker = history::connect(history.file(), Duration::from_millis(20)).unwrap();
            let writer = blocker
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(drain(&history), 0);
            assert!(spooled.exists());
            writer.commit().unwrap();
        }
        history
            .db()
            .unwrap()
            .busy_timeout(Duration::from_secs(3))
            .unwrap();

        // Next tick drains it cleanly.
        assert_eq!(drain(&history), 1);
        assert!(!spooled.exists());
        let count: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply' AND text='Retry me later.'",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn daemon_drain_drops_per_entry_permanent_error_and_continues_draining_later_entries() {
        let (_tmp, history, key, ..) = fixture();
        let now_ms = history::now();
        let poisoned = SpoolEntry {
            launch_key: key.clone(),
            source: "Claude Code".to_owned(),
            text: "POISONED".to_owned(),
            event_key: event_key(&key, Some("sp"), Some("pp1"), "POISONED", now_ms),
            transcript_path: None,
            at_ms: now_ms,
        };
        let healthy = SpoolEntry {
            launch_key: key.clone(),
            source: "Claude Code".to_owned(),
            text: "Healthy follow-up.".to_owned(),
            event_key: event_key(&key, Some("sp"), Some("pp2"), "Healthy follow-up.", now_ms + 1),
            transcript_path: None,
            at_ms: now_ms + 1,
        };
        let poisoned_path = write_entry(history.file(), &poisoned).unwrap();
        let healthy_path = write_entry(history.file(), &healthy).unwrap();

        // SQLITE_ABORT from a trigger is a permanent error, NOT transient: drain must remove
        // the poisoned entry and still persist later valid entries in the same tick.
        history
            .db()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_poisoned BEFORE INSERT ON journal
                 WHEN NEW.kind='reply' AND NEW.text='POISONED'
                 BEGIN SELECT RAISE(ABORT, 'permanent error'); END;",
            )
            .unwrap();

        assert_eq!(drain(&history), 1);
        assert!(!poisoned_path.exists());
        assert!(!healthy_path.exists());

        let saved: Vec<String> = history
            .db()
            .unwrap()
            .prepare("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id")
            .unwrap()
            .query_map([&key], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(saved, vec!["Healthy follow-up.".to_owned()]);
    }

    #[test]
    fn daemon_drain_cleans_corrupt_oversized_stale_and_unknown_launch_without_crashing() {
        let (_tmp, history, key, ..) = fixture();
        let dir = spool_dir(history.file()).unwrap();
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&dir).unwrap();
        let now_ms = history::now();

        let tmp_file = dir.join(".0000000000000001-1-0.tmp");
        fs::write(&tmp_file, b"partial").unwrap();

        let corrupt = dir.join("0001-corrupt.json");
        fs::write(&corrupt, b"{not valid json").unwrap();

        let oversized = dir.join("0002-oversized.json");
        fs::write(&oversized, vec![b'x'; (MAX_SPOOL_FILE_BYTES + 128) as usize]).unwrap();

        let stale = dir.join("0003-stale.json");
        let stale_entry = SpoolEntry {
            launch_key: key.clone(),
            source: "Claude Code".to_owned(),
            text: "Too old.".to_owned(),
            event_key: "claude:stale:1".to_owned(),
            transcript_path: None,
            at_ms: now_ms - MAX_SPOOL_AGE_MS - 60_000,
        };
        fs::write(&stale, serde_json::to_vec(&stale_entry).unwrap()).unwrap();

        let unknown = dir.join("0004-unknown.json");
        let unknown_entry = SpoolEntry {
            launch_key: "00000000000000000000000000000000".to_owned(),
            source: "Claude Code".to_owned(),
            text: "Orphan launch.".to_owned(),
            event_key: "claude:orphan:1".to_owned(),
            transcript_path: None,
            at_ms: now_ms,
        };
        fs::write(&unknown, serde_json::to_vec(&unknown_entry).unwrap()).unwrap();

        let valid = dir.join("0005-valid.json");
        let valid_entry = SpoolEntry {
            launch_key: key.clone(),
            source: "Claude Code".to_owned(),
            text: "Survives bad neighbors.".to_owned(),
            event_key: event_key(
                &key,
                Some("s3"),
                Some("p3"),
                "Survives bad neighbors.",
                now_ms,
            ),
            transcript_path: None,
            at_ms: now_ms,
        };
        fs::write(&valid, serde_json::to_vec(&valid_entry).unwrap()).unwrap();

        assert_eq!(drain(&history), 1);
        assert!(tmp_file.exists(), "fresh .tmp files must be ignored");
        assert!(!corrupt.exists());
        assert!(!oversized.exists());
        assert!(!stale.exists());
        assert!(!unknown.exists());
        assert!(!valid.exists());

        let saved: Vec<String> = history
            .db()
            .unwrap()
            .prepare("SELECT text FROM journal WHERE kind='reply' ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(saved, vec!["Survives bad neighbors.".to_owned()]);
    }

    #[test]
    fn spool_drain_and_missed_recovery_prevent_duplicates_in_both_orders() {
        // Order A: spool drain persists current turn AND triggers missed recovery for earlier turn.
        {
            let (tmp, history, key, terminal, first) = fixture();
            let (second, _) = history
                .start_task("core", &terminal, "Follow-up question", None, false, &[])
                .unwrap();
            history.finish(second, history::State::Sent, None, None).unwrap();
            history
                .db()
                .unwrap()
                .execute("UPDATE journal SET task_origin='user' WHERE id=?1", [second])
                .unwrap();
            history.set_active_task(&key, second, true).unwrap();

            let transcript = tmp.path().join("order-a.jsonl");
            let lines = [
                prompt_record(first),
                reply_record("m1", "Lost earlier answer.", "end_turn"),
                prompt_record(second),
                reply_record("m2", "Current spooled answer.", "end_turn"),
            ];
            fs::write(
                &transcript,
                lines
                    .iter()
                    .map(|line| format!("{line}\n"))
                    .collect::<String>(),
            )
            .unwrap();

            let now_ms = history::now();
            let entry = SpoolEntry {
                launch_key: key.clone(),
                source: "Claude Code".to_owned(),
                text: "Current spooled answer.".to_owned(),
                event_key: event_key(
                    &key,
                    Some("sa"),
                    Some("pa"),
                    "Current spooled answer.",
                    now_ms,
                ),
                transcript_path: Some(transcript.clone()),
                at_ms: now_ms,
            };
            write_entry(history.file(), &entry).unwrap();

            assert_eq!(drain(&history), 1);
            assert_eq!(
                super::super::claude_missed::recover(history.file(), &key, &transcript).unwrap(),
                0
            );

            let saved: Vec<String> = history
                .db()
                .unwrap()
                .prepare("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id")
                .unwrap()
                .query_map([&key], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(
                saved,
                vec![
                    "Current spooled answer.".to_owned(),
                    "Lost earlier answer.".to_owned(),
                ]
            );
        }

        // Order B: claude_missed::recover runs first, then daemon drains the spool entry for the same turn.
        {
            let (tmp, history, key, terminal, first) = fixture();
            let (second, _) = history
                .start_task("core", &terminal, "Second question", None, false, &[])
                .unwrap();
            history.finish(second, history::State::Sent, None, None).unwrap();
            {
                let conn = history.db().unwrap();
                conn.execute("UPDATE journal SET task_origin='user' WHERE id=?1", [second])
                    .unwrap();
                conn.execute("DELETE FROM session_active_task", []).unwrap();
            }

            let transcript = tmp.path().join("order-b.jsonl");
            let lines = [
                prompt_record(first),
                reply_record("m1", "Shared turn answer.", "end_turn"),
                prompt_record(second),
                reply_record("m2", "Later turn.", "end_turn"),
            ];
            fs::write(
                &transcript,
                lines
                    .iter()
                    .map(|line| format!("{line}\n"))
                    .collect::<String>(),
            )
            .unwrap();

            // In real Stop hook execution, Turn 2's reply is persisted before `recover` runs.
            assert_eq!(
                history::publish_claude_hook_reply(
                    history.file(),
                    &key,
                    "Claude Code",
                    "Later turn.",
                    Some("claude:sb:p2:later"),
                    Duration::from_secs(1),
                ),
                ReplyPublishOutcome::Saved
            );

            assert_eq!(
                super::super::claude_missed::recover(history.file(), &key, &transcript).unwrap(),
                1
            );

            let now_ms = history::now();
            let entry = SpoolEntry {
                launch_key: key.clone(),
                source: "Claude Code".to_owned(),
                text: "Shared turn answer.".to_owned(),
                event_key: event_key(
                    &key,
                    Some("sb"),
                    Some("pb"),
                    "Shared turn answer.",
                    now_ms,
                ),
                transcript_path: Some(transcript),
                at_ms: now_ms,
            };
            let spooled = write_entry(history.file(), &entry).unwrap();

            assert_eq!(drain(&history), 1);
            assert!(!spooled.exists());
            let count: i64 = history
                .db()
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply' AND text='Shared turn answer.'",
                    [&key],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
        }
    }

    #[test]
    fn has_entries_ignores_fresh_tmp_and_drain_cleans_stale_tmp_without_json() {
        let (_tmp, history, ..) = fixture();
        let dir = spool_dir(history.file()).unwrap();
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&dir).unwrap();

        let fresh_tmp = dir.join(".0000000000000001-1-0.tmp");
        fs::write(&fresh_tmp, b"writing").unwrap();
        assert!(
            !has_entries(history.file()),
            "fresh .tmp must not trigger spawn_blocking ticks"
        );
        assert_eq!(drain(&history), 0);
        assert!(fresh_tmp.exists());

        let stale_tmp = dir.join(".0000000000000002-1-0.tmp");
        fs::write(&stale_tmp, b"abandoned").unwrap();
        let old = SystemTime::now() - STALE_TMP_AGE - Duration::from_secs(60);
        File::options()
            .write(true)
            .open(&stale_tmp)
            .unwrap()
            .set_modified(old)
            .unwrap();

        assert!(
            has_entries(history.file()),
            "stale .tmp (>5m) must trigger cleanup drain"
        );
        assert_eq!(drain(&history), 0);
        assert!(!stale_tmp.exists(), "stale .tmp must be cleaned even with no .json files");
        assert!(fresh_tmp.exists());
        assert!(!has_entries(history.file()));
    }

    #[cfg(unix)]
    #[test]
    fn spool_dir_rejects_symlink_and_loose_permissions() {
        let (tmp, history, key, ..) = fixture();
        let dir = spool_dir(history.file()).unwrap();
        let real_target = tmp.path().join("real-target");
        DirBuilder::new().mode(0o700).create(&real_target).unwrap();
        std::os::unix::fs::symlink(&real_target, &dir).unwrap();

        let now_ms = history::now();
        let entry = SpoolEntry {
            launch_key: key.clone(),
            source: "Claude Code".to_owned(),
            text: "Must not write through symlink.".to_owned(),
            event_key: event_key(&key, Some("s"), Some("p"), "Must not write through symlink.", now_ms),
            transcript_path: None,
            at_ms: now_ms,
        };
        assert!(write_entry(history.file(), &entry).is_err());
        assert_eq!(drain(&history), 0);

        fs::remove_file(&dir).unwrap();
        DirBuilder::new().mode(0o755).create(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(write_entry(history.file(), &entry).is_err());
        assert_eq!(drain(&history), 0);
    }

    #[test]
    fn validate_transcript_path_rejects_symlinks_and_paths_outside_allowed_roots() {
        let allowed_tmp = tempfile::tempdir().unwrap();
        let outside_tmp = tempfile::tempdir().unwrap();
        let allowed_root = fs::canonicalize(allowed_tmp.path()).unwrap();

        let valid_file = allowed_tmp.path().join("session.jsonl");
        fs::write(&valid_file, b"{}\n").unwrap();
        let outside_file = outside_tmp.path().join("secret.jsonl");
        fs::write(&outside_file, b"{}\n").unwrap();

        // Regular file inside allowed root passes.
        assert_eq!(
            validate_transcript_path_under(&valid_file, std::slice::from_ref(&allowed_root)),
            Some(fs::canonicalize(&valid_file).unwrap())
        );

        // Relative path and path outside allowed roots are rejected.
        assert_eq!(
            validate_transcript_path_under(Path::new("session.jsonl"), std::slice::from_ref(&allowed_root)),
            None
        );
        assert_eq!(
            validate_transcript_path_under(&outside_file, std::slice::from_ref(&allowed_root)),
            None
        );

        // Directory is rejected.
        assert_eq!(
            validate_transcript_path_under(allowed_tmp.path(), std::slice::from_ref(&allowed_root)),
            None
        );

        // Symlink inside allowed root (even pointing to an allowed or outside file) is rejected.
        #[cfg(unix)]
        {
            let link_to_valid = allowed_tmp.path().join("link-in.jsonl");
            std::os::unix::fs::symlink(&valid_file, &link_to_valid).unwrap();
            assert_eq!(
                validate_transcript_path_under(&link_to_valid, std::slice::from_ref(&allowed_root)),
                None
            );

            let link_to_outside = allowed_tmp.path().join("link-out.jsonl");
            std::os::unix::fs::symlink(&outside_file, &link_to_outside).unwrap();
            assert_eq!(
                validate_transcript_path_under(&link_to_outside, std::slice::from_ref(&allowed_root)),
                None
            );
        }
    }
}
