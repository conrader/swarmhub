//! Copies the write-ahead log back into the journal, away from every request.
//!
//! SQLite's own `wal_autocheckpoint` does this inside the commit that crosses its limit. On a slow disk that took
//! 20 to 28 seconds, with the workspace's writer mutex held. It is therefore off on the workspace's writing
//! connections, and this task does the work on a connection of its own.
//! Normally PASSIVE only: it never waits for a reader or a writer, and copies what it can. If repeated PASSIVE
//! passes remain stuck above `WARN_BYTES` (e.g. continuous short-lived readers preventing the WAL from rolling over),
//! it escalates to a strictly bounded `RESTART` pass (`ESCALATE_BUSY_WAIT`) with a cooldown so transient readers drain
//! without stalling the server if a reader is truly wedged.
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
/// Brief pause between stuck `PASSIVE` passes so short-lived readers can finish their snapshot and
/// let the checkpoint advance without escalating.
const PASSIVE_RETRY_DELAY: Duration = Duration::from_millis(25);
/// After this many consecutive partial checkpoints above `WARN_BYTES`, try one bounded `RESTART`.
const ESCALATE_AFTER_PARTIALS: u32 = 6;
/// Upper bound on how long a `RESTART` escalation may wait for active readers/writers.
const ESCALATE_BUSY_WAIT: Duration = Duration::from_millis(250);
/// Minimum interval between bounded `RESTART` escalations while WAL remains pinned above `WARN_BYTES`.
const ESCALATE_EVERY: Duration = Duration::from_secs(30);
/// Writes go on during a long pass, and the log starts over only once all of it is copied. The next pass has just
/// those writes to copy, so it is short and usually catches up.
const PASSES: usize = 4;

#[derive(Debug, Clone, Copy)]
struct Checkpoint {
    /// Another connection was checkpointing, or a reader/writer blocked bounded escalation.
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

fn run_checkpoint_pragma(db: &Connection, mode: &str, page: i64) -> rusqlite::Result<Checkpoint> {
    let sql = format!("PRAGMA wal_checkpoint({mode})");
    db.query_row(&sql, [], |row| {
        let frames: i64 = row.get(1)?;
        Ok(Checkpoint {
            busy: row.get::<_, i64>(0)? != 0,
            frames,
            copied: row.get(2)?,
            bytes: frames.max(0).saturating_mul(page),
        })
    })
}

/// Needs only an independent connection, so it cannot take the mutex of `History::db`.
fn passive_on(db: &Connection) -> rusqlite::Result<Checkpoint> {
    passive_on_with_delay(db, PASSIVE_RETRY_DELAY)
}

fn passive_on_with_delay(db: &Connection, retry_delay: Duration) -> rusqlite::Result<Checkpoint> {
    let page: i64 = db.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let mut last = run_checkpoint_pragma(db, "PASSIVE", page)?;
    let mut stuck_retries = 0usize;
    for _ in 1..PASSES {
        if last.busy || last.complete() {
            break;
        }
        let next = run_checkpoint_pragma(db, "PASSIVE", page)?;
        let stuck = next.copied <= last.copied;
        last = next;
        if stuck {
            // A short-lived reader may still hold an older WAL read mark. Pause briefly once or
            // twice before giving up so transient snapshots do not leave the WAL un-reset.
            stuck_retries += 1;
            if stuck_retries >= 2 || retry_delay.is_zero() {
                break;
            }
            std::thread::sleep(retry_delay);
        } else {
            stuck_retries = 0;
        }
    }
    Ok(last)
}

/// Runs a single bounded `PRAGMA wal_checkpoint(RESTART)` with a short `busy_timeout`, always
/// restoring `BUSY_WAIT` afterwards so an wedged external reader cannot stall the checkpointer.
fn bounded_restart_on(db: &Connection, wait: Duration) -> rusqlite::Result<Checkpoint> {
    let page: i64 = db.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    db.busy_timeout(wait)?;
    let result = run_checkpoint_pragma(db, "RESTART", page);
    let _ = db.busy_timeout(BUSY_WAIT);
    result
}

#[cfg(test)]
fn passive(journal: &Path) -> rusqlite::Result<Checkpoint> {
    let db = connect(journal, BUSY_WAIT)?;
    passive_on(&db)
}

fn data_version(db: &Connection) -> rusqlite::Result<i64> {
    db.query_row("PRAGMA data_version", [], |row| row.get(0))
}

struct Checkpointer {
    journal: PathBuf,
    wal: PathBuf,
    looks: u32,
    /// Persistent connection owned solely by the checkpointer.
    ///
    /// IMPORTANT: Never open or close `-shm` / `-wal` directly via `std::fs::File` in the same
    /// process as live SQLite connections! Closing any file descriptor referencing `-shm`
    /// releases all POSIX `fcntl` byte-range locks held by every SQLite connection in the process,
    /// causing a subsequent `sqlite3_close` to think it is the last connection and unlink/truncate
    /// `-shm` out from under live `mmap`s (`SIGBUS` in `walFindFrame`).
    db: Option<Connection>,
    /// `PRAGMA data_version` on `self.db` when the entire WAL had been checkpointed. SQLite
    /// increments `data_version` deterministically whenever any other connection commits a write,
    /// without touching filesystem `open`/`close` or relying on coarse `mtime` granularity.
    settled_version: Option<i64>,
    warned: Option<Instant>,
    consecutive_partials: u32,
    last_escalated: Option<Instant>,
    warn_bytes: i64,
    escalate_after_partials: u32,
    escalate_every: Duration,
    escalate_wait: Duration,
}

impl Checkpointer {
    fn new(journal: &Path) -> Self {
        let mut wal = journal.as_os_str().to_owned();
        wal.push("-wal");
        Self {
            journal: journal.to_owned(),
            wal: wal.into(),
            looks: 0,
            db: None,
            settled_version: None,
            warned: None,
            consecutive_partials: 0,
            last_escalated: None,
            warn_bytes: WARN_BYTES,
            escalate_after_partials: ESCALATE_AFTER_PARTIALS,
            escalate_every: ESCALATE_EVERY,
            escalate_wait: ESCALATE_BUSY_WAIT,
        }
    }

    fn connection(&mut self) -> rusqlite::Result<&Connection> {
        if self.db.is_none() {
            self.db = Some(connect(&self.journal, BUSY_WAIT)?);
            self.settled_version = None;
        }
        Ok(self.db.as_ref().expect("connection initialized above"))
    }

    /// Blocks on the disk. Returns what a checkpoint did, or `None` when none was due or it failed.
    fn look(&mut self) -> Option<Checkpoint> {
        self.looks = self.looks.wrapping_add(1);
        // `stat(2)` only — never opens or closes an fd on `-wal` or `-shm`.
        let wal_len = fs::metadata(&self.wal).ok()?.len();
        let due = wal_len > DUE_BYTES
            || (wal_len > SMALL_BYTES && self.looks.is_multiple_of(SMALL_LOOKS));
        if !due {
            return None;
        }
        let settled = self.settled_version;
        let warn_bytes = self.warn_bytes;
        let escalate_after = self.escalate_after_partials;
        let escalate_every = self.escalate_every;
        let escalate_wait = self.escalate_wait;
        let should_escalate_now = self
            .last_escalated
            .is_none_or(|at| at.elapsed() >= escalate_every);
        if let Err(error) = self.connection() {
            self.warn(&format!("outcome=open_failed error={:?}", error.sqlite_error_code()));
            return None;
        }
        let before = match data_version(self.db.as_ref().expect("connection initialized above")) {
            Ok(v) => v,
            Err(error) => {
                self.warn(&format!("outcome=version_failed error={:?}", error.sqlite_error_code()));
                return None;
            }
        };
        if settled == Some(before) {
            return None;
        }
        let started = Instant::now();
        let passive_res = passive_on(self.db.as_ref().expect("connection initialized above"));
        match passive_res {
            Ok(mut done) => {
                let mut mode = "passive";
                if !done.complete() {
                    self.consecutive_partials = self.consecutive_partials.saturating_add(1);
                    if done.bytes > warn_bytes
                        && self.consecutive_partials >= escalate_after
                        && should_escalate_now
                    {
                        self.last_escalated = Some(Instant::now());
                        mode = "restart";
                        if let Ok(escalated) = bounded_restart_on(
                            self.db.as_ref().expect("connection initialized above"),
                            escalate_wait,
                        ) {
                            done = escalated;
                        }
                    }
                }
                let after = data_version(self.db.as_ref().expect("connection initialized above")).ok();
                if done.complete() {
                    self.consecutive_partials = 0;
                    // Only mark settled if the whole WAL was copied AND no concurrent commit bumped
                    // `data_version` while checkpointing was running.
                    self.settled_version = if after == Some(before) {
                        Some(before)
                    } else {
                        None
                    };
                } else {
                    self.settled_version = None;
                    if done.bytes > warn_bytes {
                        let elapsed_ms = started.elapsed().as_millis();
                        self.warn(&format!(
                            "outcome=partial mode={mode} busy={} frames={} copied={} bytes={} wal_file_bytes={} consecutive_partials={} elapsed_ms={elapsed_ms}",
                            done.busy,
                            done.frames,
                            done.copied,
                            done.bytes,
                            wal_len,
                            self.consecutive_partials,
                        ));
                    }
                }
                Some(done)
            }
            Err(error) => {
                self.settled_version = None;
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
    fn a_log_that_starts_over_gives_its_disk_space_back() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let limit = |db: &Connection| db.query_row("PRAGMA journal_size_limit", [], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(limit(&history.db().unwrap()), WAL_KEEP_BYTES);
        assert_eq!(limit(&connection(history.file()).unwrap()), WAL_KEEP_BYTES);
        assert_eq!(limit(&queued_writer(history.file()).unwrap()), WAL_KEEP_BYTES);

        // The same with a small limit, so that the test writes little.
        history.db().unwrap().pragma_update(None, "journal_size_limit", 1 << 20).unwrap();
        let mut wal = history.file().as_os_str().to_owned();
        wal.push("-wal");
        let size = || fs::metadata(&wal).unwrap().len();
        write(&history.db().unwrap(), 5 << 20);
        assert!(passive(history.file()).unwrap().complete());
        assert!(size() > 5 << 20, "a checkpoint alone leaves the file as it is");
        write(&history.db().unwrap(), 1024);
        assert!(size() <= 1 << 20, "{}", size());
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

    #[test]
    fn concurrent_readers_and_writers_survive_repeated_checkpoints_without_breaking_shm() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let mut shm = history.file().as_os_str().to_owned();
        shm.push("-shm");
        let shm = PathBuf::from(shm);

        let mut checkpointer = Checkpointer::new(history.file());
        // Seed a >4 MB WAL while another reader & writer connection stay open across checkpoints.
        write(&history.db().unwrap(), 5 << 20);
        let reader = history.reader().unwrap();
        for round in 0..8 {
            assert!(checkpointer.look().unwrap().complete(), "round {round} checkpoint");
            assert!(checkpointer.look().is_none(), "round {round} idle tick");
            assert!(fs::metadata(&shm).is_ok(), "round {round}: -shm must stay live while connections are open");
            write(&history.db().unwrap(), 4096);
            let rows: i64 = reader
                .query_row("SELECT count(*) FROM checkpoint_fixture", [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, round + 2);
        }
    }

    #[test]
    fn passive_retries_past_brief_transient_reader() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        write(&history.db().unwrap(), 1024);
        let (tx, rx) = std::sync::mpsc::channel();
        let reader_history = history.clone();
        let holder = std::thread::spawn(move || {
            let mut reader = reader_history.reader().unwrap();
            let snapshot = reader.transaction().unwrap();
            let _: i64 = snapshot
                .query_row("SELECT count(*) FROM checkpoint_fixture", [], |r| r.get(0))
                .unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(15));
            drop(snapshot);
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        write(&history.db().unwrap(), 256 * 1024);
        let done = passive(history.file()).unwrap();
        holder.join().unwrap();
        assert!(done.complete(), "brief transient reader should not cause partial checkpoint: {done:?}");
    }

    #[test]
    fn persistent_partial_escalates_to_bounded_restart_and_recovers() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        write(&history.db().unwrap(), 1024);
        let mut reader = history.reader().unwrap();
        let snapshot = reader.transaction().unwrap();
        let _: i64 = snapshot
            .query_row("SELECT count(*) FROM checkpoint_fixture", [], |r| r.get(0))
            .unwrap();
        write(&history.db().unwrap(), 5 << 20);

        let mut checkpointer = Checkpointer::new(history.file());
        checkpointer.warn_bytes = 1 << 20;
        checkpointer.escalate_after_partials = 2;
        checkpointer.escalate_wait = Duration::from_millis(40);
        checkpointer.escalate_every = Duration::from_secs(60);

        // First partial increments consecutive_partials without escalating yet.
        let first = checkpointer.look().unwrap();
        assert!(!first.complete(), "{first:?}");
        assert_eq!(checkpointer.consecutive_partials, 1);
        assert!(checkpointer.last_escalated.is_none());

        // Second partial crosses escalate_after_partials: bounded RESTART runs and returns promptly.
        let started = Instant::now();
        let second = checkpointer.look().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "escalation must stay bounded");
        assert!(!second.complete(), "{second:?}");
        assert_eq!(checkpointer.consecutive_partials, 2);
        assert!(checkpointer.last_escalated.is_some());

        // Once the wedged reader drops, the next look completes and clears consecutive_partials.
        drop(snapshot);
        let recovered = checkpointer.look().unwrap();
        assert!(recovered.complete(), "{recovered:?}");
        assert_eq!(checkpointer.consecutive_partials, 0);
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
