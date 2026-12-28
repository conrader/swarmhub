//! Copies the write-ahead log back into the journal, away from every request.
//!
//! SQLite's own `wal_autocheckpoint` does this inside the commit that crosses its limit. On a slow disk that took
//! 20 to 28 seconds, with the workspace's writer mutex held. It is therefore off on the workspace's writing
//! connections, and this task does the work on a connection of its own.
//! PASSIVE only: it never waits for a reader or a writer, and copies what it can. TRUNCATE and RESTART would block them.
use super::*;
use std::{sync::Weak, time::Instant};

/// How often the size of the `-wal` file is looked at.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// A log over this size is copied at the next look (SQLite's own default limit is 1000 pages, also about 4 MB).
const DUE_BYTES: u64 = 4 << 20;
/// A log over this size is copied too, but only at every `SMALL_LOOKS`th look (one minute).
const SMALL_BYTES: u64 = 1 << 20;
const SMALL_LOOKS: u32 = 12;
/// A log that holds more than this and could not be copied whole is worth a line in the server's log.
const WARN_BYTES: i64 = 64 << 20;
const WARN_EVERY: Duration = Duration::from_secs(60);
const BUSY_WAIT: Duration = Duration::from_millis(500);
/// Writes go on during a long pass, and the log starts over only once all of it is copied. The next pass has just
/// those writes to copy, so it is short and usually catches up.
const PASSES: usize = 4;

#[derive(Debug, Clone, Copy)]
struct Checkpoint {
    /// Another connection was checkpointing.
    busy: bool,
    frames: i64,
    copied: i64,
    bytes: i64,
}

impl Checkpoint {
    fn complete(&self) -> bool {
        !self.busy && self.frames >= 0 && self.copied == self.frames
    }
}

/// Needs only the journal's path, so it cannot take the mutex of `History::db`.
fn passive(journal: &Path) -> rusqlite::Result<Checkpoint> {
    let db = connect(journal, BUSY_WAIT)?;
    let page: i64 = db.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let pass = || {
        db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
            let frames: i64 = row.get(1)?;
            Ok(Checkpoint {
                busy: row.get::<_, i64>(0)? != 0,
                frames,
                copied: row.get(2)?,
                bytes: frames.max(0).saturating_mul(page),
            })
        })
    };
    let mut last = pass()?;
    for _ in 1..PASSES {
        if last.busy || last.complete() {
            break;
        }
        let next = pass()?;
        // An open reader holds the rest back. A later look tries again.
        let stuck = next.copied <= last.copied;
        last = next;
        if stuck {
            break;
        }
    }
    Ok(last)
}

/// Compact content stamp of the WAL and WAL-index headers. Unlike `mtime`, `mxFrame` and `aSalt`
/// in `-shm` and the 32-byte `-wal` header change deterministically on every commit and WAL reset.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WalStamp {
    wal_len: u64,
    wal_head: Vec<u8>,
    shm_head: Vec<u8>,
}

fn read_prefix(path: &Path, max: usize) -> Vec<u8> {
    use std::io::Read;
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut buf = vec![0u8; max];
    let n = file.read(&mut buf).unwrap_or(0);
    buf.truncate(n);
    buf
}

struct Checkpointer {
    journal: PathBuf,
    wal: PathBuf,
    shm: PathBuf,
    looks: u32,
    /// The log's content stamp when all of it had been copied. SQLite keeps the file's size, so size alone would
    /// make an idle server do this again at every look.
    settled: Option<WalStamp>,
    warned: Option<Instant>,
}

impl Checkpointer {
    fn new(journal: &Path) -> Self {
        let mut wal = journal.as_os_str().to_owned();
        wal.push("-wal");
        let mut shm = journal.as_os_str().to_owned();
        shm.push("-shm");
        Self {
            journal: journal.to_owned(),
            wal: wal.into(),
            shm: shm.into(),
            looks: 0,
            settled: None,
            warned: None,
        }
    }

    fn stamp(&self) -> Option<WalStamp> {
        let wal_len = fs::metadata(&self.wal).ok()?.len();
        Some(WalStamp {
            wal_len,
            wal_head: read_prefix(&self.wal, 56),
            shm_head: read_prefix(&self.shm, 136),
        })
    }

    /// Blocks on the disk. Returns what a checkpoint did, or `None` when none was due or it failed.
    fn look(&mut self) -> Option<Checkpoint> {
        self.looks = self.looks.wrapping_add(1);
        let seen = self.stamp()?;
        let due = seen.wal_len > DUE_BYTES
            || (seen.wal_len > SMALL_BYTES && self.looks.is_multiple_of(SMALL_LOOKS));
        if !due || self.settled.as_ref() == Some(&seen) {
            return None;
        }
        match passive(&self.journal) {
            Ok(done) => {
                // Re-read the stamp AFTER the checkpoint finishes so any write that landed concurrently
                // during `passive()` is not masked as settled.
                self.settled = if done.complete() { self.stamp() } else { None };
                if !done.complete() && done.bytes > WARN_BYTES {
                    self.warn(&format!(
                        "outcome=partial busy={} frames={} copied={}",
                        done.busy, done.frames, done.copied
                    ));
                }
                Some(done)
            }
            Err(error) => {
                self.warn(&format!("outcome=failed error={:?}", error.sqlite_error_code()));
                None
            }
        }
    }

    fn warn(&mut self, line: &str) {
        if self.warned.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
            self.warned = Some(Instant::now());
            eprintln!("journal.checkpoint {line}");
        }
    }
}

/// Runs until the last handle to this `History` is gone; it does not keep the store alive itself.
pub(super) fn start(history: &History) -> tokio::task::JoinHandle<()> {
    let store: Weak<Store> = Arc::downgrade(&history.0);
    let mut checkpointer = Checkpointer::new(history.file());
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(LOOK_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if store.strong_count() == 0 {
                break;
            }
            let looked = tokio::task::spawn_blocking(move || {
                checkpointer.look();
                checkpointer
            });
            match looked.await {
                Ok(back) => checkpointer = back,
                Err(_) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn autocheckpoint(db: &Connection) -> i64 {
        db.query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0)).unwrap()
    }

    fn write(db: &Connection, bytes: usize) {
        db.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS checkpoint_fixture(value BLOB);
             INSERT INTO checkpoint_fixture VALUES(zeroblob({bytes}));"
        ))
        .unwrap();
    }

    #[test]
    fn writing_connections_never_checkpoint_inside_a_commit() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        assert_eq!(autocheckpoint(&history.db().unwrap()), 0);
        assert_eq!(autocheckpoint(&connection(history.file()).unwrap()), 0);
        assert_eq!(autocheckpoint(&queued_writer(history.file()).unwrap()), 0);
    }

    #[test]
    fn a_checkpoint_completes_while_the_writer_mutex_is_held() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let writer = history.db().unwrap();
        write(&writer, 256 * 1024);
        let (send, receive) = std::sync::mpsc::channel();
        let journal = history.file().to_owned();
        std::thread::spawn(move || send.send(passive(&journal)));
        let done = receive
            .recv_timeout(Duration::from_secs(10))
            .expect("the checkpoint waited for the writer mutex")
            .unwrap();
        assert!(done.complete() && done.frames > 64, "{done:?}");
        drop(writer);
    }

    #[test]
    fn an_open_reader_keeps_its_snapshot_and_only_delays_the_rest() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        write(&history.db().unwrap(), 1024);
        let count = |db: &Connection| {
            db.query_row("SELECT count(*) FROM checkpoint_fixture", [], |row| row.get::<_, i64>(0)).unwrap()
        };
        let mut reader = history.reader().unwrap();
        let snapshot = reader.transaction().unwrap();
        assert_eq!(count(&snapshot), 1);
        write(&history.db().unwrap(), 256 * 1024);
        let held = passive(history.file()).unwrap();
        assert!(!held.complete() && held.copied < held.frames, "{held:?}");
        assert_eq!(count(&snapshot), 1);
        drop(snapshot);
        assert!(passive(history.file()).unwrap().complete());
    }

    #[test]
    fn only_a_large_log_with_new_writes_is_copied() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        // Migrations leave a log of their own. Closing the last connection clears it.
        drop(history);
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let mut checkpointer = Checkpointer::new(history.file());
        assert!(checkpointer.look().is_none(), "a small log can wait");
        write(&history.db().unwrap(), 5 << 20);
        assert!(checkpointer.look().unwrap().complete());
        assert!(checkpointer.look().is_none(), "nothing was written since");
        write(&history.db().unwrap(), 1024);
        assert!(checkpointer.look().unwrap().complete());
    }

    #[tokio::test(start_paused = true)]
    async fn the_task_ends_with_its_history() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let store = Arc::downgrade(&history.0);
        let task = start(&history);
        tokio::task::yield_now().await;
        drop(history);
        assert!(store.upgrade().is_none(), "the task must not keep the store open");
        tokio::time::timeout(LOOK_EVERY * 3, task).await.unwrap().unwrap();
    }
}
