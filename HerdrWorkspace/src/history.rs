mod checkpoint;
mod pending_replies;

use crate::core::Terminal;
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior,
    params,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
pub struct History(Arc<Store>);

#[derive(Clone)]
pub(crate) struct WeakHistory(std::sync::Weak<Store>);

impl WeakHistory {
    pub(crate) fn upgrade(&self) -> Option<History> {
        self.0.upgrade().map(History)
    }
}

/// Runs synchronous blocking work (SQLite lock acquisition or I/O) off a Tokio multi-threaded
/// worker core when called inside one, while staying safe in `current_thread` runtimes and
/// plain OS threads where `tokio::task::block_in_place` would panic.
pub(crate) fn run_blocking<T>(work: impl FnOnce() -> T) -> T {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);
    if let Ok(handle) = tokio::runtime::Handle::try_current()
        && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        && let Ok(_slot) = SLOTS.try_acquire()
    {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

struct Store {
    // Drop read-only connections before the read-write connection so SQLite
    // can cleanly checkpoint the WAL when the last handle to History closes.
    readers: Mutex<Vec<Connection>>,
    // SQLite data_version values are comparable only on the same connection.
    revision_reader: Mutex<Connection>,
    db: Mutex<Connection>,
    helper_views: crate::helpers::ViewCache,
    bots_cache: crate::bots::BotsCache,
    read_slots: Arc<tokio::sync::Semaphore>,
    /// The places to wait for one of `read_slots`, so that callers cannot pile up.
    read_queue: tokio::sync::Semaphore,
    admission_slots: Arc<tokio::sync::Semaphore>,
    file: PathBuf,
    _lock: File,
    /// Counts the times `watch_changes` saw the journal move, for the event streams (`events`).
    changed: tokio::sync::watch::Sender<u64>,
    watching_changes: AtomicBool,
    last_seen_sig: AtomicI64,
    note_vectors: crate::project_notes::VectorCache,
}

pub(crate) struct MessageReceipt {
    pub task_id: i64,
    pub queued: bool,
    pub priority: Option<&'static str>,
}

pub(crate) enum MessageAdmission {
    New(i64, Option<String>),
    Existing(MessageReceipt),
}

/// How often `watch_changes` looks at the journal while an event stream is open.
const WATCH_EVERY: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub struct StoreError;

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        // Avoid logging SQL-related data or private conversation content.
        eprintln!("SwarmHub storage error: {:?}", error.sqlite_error());
        Self
    }
}

#[derive(Serialize)]
pub struct Item {
    id: i64,
    kind: String,
    state: String,
    text: String,
    detail: Option<String>,
    at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    launch_instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_revision: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    live_reply_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    codex_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    codex_rerouted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reaction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<ReplyQuote>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_session: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    followups: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer_to: Option<ReplyQuote>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rendered: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<TaskFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skill_proposal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    routine_proposal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_proposal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email_draft: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to_excerpt: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reply_to_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_user_message: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_message_id: Option<String>,
    /// The list of steps the bot showed for this answer, or for a task that got none (`turn_steps`).
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<crate::turn_steps::View>,
}

#[derive(Serialize)]
struct TaskFile {
    id: i64,
    name: String,
    bytes: usize,
}

#[derive(Serialize)]
pub struct DirectThread {
    original: Item,
    #[serde(flatten)]
    history: Page,
}

#[derive(Serialize)]
pub struct ReplyQuote {
    pub id: i64,
    pub text: String,
}

#[derive(Serialize)]
pub struct LibraryItem {
    id: i64,
    title: String,
    agent: String,
    at_ms: i64,
    pinned: bool,
}

pub enum LibraryScope {
    Profile(i64),
    Session(String, String, u64),
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResultKind {
    Page,
    File,
    Snapshot,
}

impl ResultKind {
    fn name(&self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::File => "file",
            Self::Snapshot => "snapshot",
        }
    }
}

#[derive(Serialize)]
pub struct AgentResult {
    id: i64,
    title: String,
    kind: String,
    at_ms: i64,
    pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<i64>,
}

#[derive(Serialize)]
pub struct Archive {
    core: String,
    address: String,
    created_ms: u64,
    agent: String,
    at_ms: i64,
}

#[derive(Serialize)]
pub struct Page {
    pub items: Vec<Item>,
    pub before: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<bool>,
}

impl Item {
    pub(crate) fn id(&self) -> i64 {
        self.id
    }

    fn render_reply(&mut self) {
        if self.kind == "reply" {
            self.rendered =
                crate::markdown::reply(crate::markdown::ReplyKey::Direct(self.id), &self.text);
        }
    }
}

impl Page {
    pub fn with_markup(mut self) -> Self {
        self.items.iter_mut().for_each(Item::render_reply);
        self
    }
}

impl DirectThread {
    pub fn with_markup(mut self) -> Self {
        self.original.render_reply();
        self.history = self.history.with_markup();
        self
    }
}

pub enum State {
    Sent,
    NotSent,
    StartNotObserved,
    Unconfirmed,
}

impl State {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            State::Sent => "sent",
            State::NotSent => "not_sent",
            State::StartNotObserved => "start_not_observed",
            State::Unconfirmed => "unconfirmed",
        }
    }
}

/// A one-off handover summarizer: `handoff-` and twelve hex digits of a UUID (`HerdrClient.compactorName` in the
/// app). A bot's own agent ends in six digits and a group agent in twenty-four, so neither is taken for one.
/// The app writes every message to it, so none of them is the person's.
pub(crate) fn is_handoff_summarizer(agent: &str) -> bool {
    agent.strip_prefix("handoff-").is_some_and(|id| {
        id.len() == 12 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Called at bridge startup after acquiring workspace.lock. Preserve the claimed
/// attempt and any partial evidence for reconciliation, without touching the effect.
fn recover_interrupted_parks(db: &Connection) -> Result<(), rusqlite::Error> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO park_decisions(park_id,action,actor,source,basis,at_ms)
         SELECT id,'hold','workspace','backstop','reconciliation: executor interrupted at startup',?1
         FROM parks WHERE state='executing'",
        [now()],
    )?;
    tx.execute("UPDATE parks SET state='reconciliation' WHERE state='executing'", [])?;
    tx.commit()
}

impl History {
    pub fn open() -> Result<Self, Box<dyn std::error::Error>> {
        Self::open_at(&private_directory()?)
    }

    pub(crate) fn default_db_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
        Ok(private_directory()?.join("workspace.sqlite3"))
    }

    pub(crate) fn note_vectors(&self) -> &crate::project_notes::VectorCache {
        &self.0.note_vectors
    }

    pub(crate) fn open_at(directory: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        if fs::symlink_metadata(directory)?.permissions().mode() & 0o077 != 0 {
            return Err("The workspace data directory must be private (mode 0700).".into());
        }
        let lock = private_file(&directory.join("workspace.lock"))?;
        lock.try_lock()
            .map_err(|_| "Another workspace server may already be using this data directory.")?;
        let file = directory.join("workspace.sqlite3");
        private_file(&file)?;
        let db = connection(&file)?;
        // Agent helpers open independent connections to this same local journal.
        // Require a release with the WAL fixes before activating WAL.
        if rusqlite::version_number() < 3_051_003 {
            return Err(
                "SwarmHub requires SQLite 3.51.3 or newer for its workspace journal.".into(),
            );
        }
        let version: usize = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > latest_version() {
            return Err("This workspace database was created by a newer version.".into());
        }
        let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        if mode != "wal" {
            return Err(
                "SwarmHub could not enable WAL. Keep its data directory on local storage.".into(),
            );
        }
        db.pragma_update(None, "synchronous", "NORMAL")?;
        // `checkpoint` copies the log back. A commit must never do it while it holds the mutex of `db`.
        leave_checkpoints_to_the_server(&db)?;
        // One desk round needs about 3 MB of pages, more than SQLite's default of 2 MB, so every round read all of
        // them again. Up to 16 MB, for this connection only: readers lose their cache at each commit anyway.
        db.pragma_update(None, "cache_size", -16_000)?;
        migrate(&db, crate::bots::configured_server_timezone().as_deref())?;
        recover_interrupted_parks(&db)?;
        let tx = Transaction::new_unchecked(&db, TransactionBehavior::Immediate)?;
        // A bot upload cannot cross the terminal write boundary without committing
        // dispatch_ms. Restore pre-write claims after a crash, never ambiguous writes.
        tx.execute_batch(
            "CREATE TEMP TABLE interrupted_uploads AS
                SELECT p.task FROM person_pending p JOIN journal j ON j.id=p.task
                 WHERE p.bot_message=1 AND p.state='delivering' AND p.dispatch_ms IS NULL AND j.state='pending'
                   AND NOT EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id=p.task)
                   AND NOT EXISTS (SELECT 1 FROM task_reply_receipts WHERE task=p.task);
             DELETE FROM person_turn_members WHERE task IN interrupted_uploads;
             DELETE FROM session_active_task WHERE task_id IN interrupted_uploads;
             UPDATE journal SET address=NULL,created_ms=NULL,detail='Waiting to retry after restart.'
               WHERE id IN interrupted_uploads;
             UPDATE person_pending SET state='pending',claimed_at_ms=NULL WHERE task IN interrupted_uploads;
             DROP TABLE interrupted_uploads;"
        )?;
        // A reply is durable proof of delivery even when the process stopped before
        // committing the queue settlement. Other interrupted writes are ambiguous.
        tx.execute(
            "UPDATE journal SET state='sent' WHERE state='pending' AND id IN (
                SELECT p.task FROM person_pending p JOIN person_turn_members m ON m.task=p.task
                WHERE p.state='delivering' AND (
                    EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id=p.task) OR
                    EXISTS (SELECT 1 FROM task_reply_receipts WHERE task=m.lead)
                )
             )",
            [],
        )?;
        let interrupted: Vec<(i64, bool)> = tx.prepare(
            "UPDATE journal SET state = 'unconfirmed' WHERE state = 'pending'
               AND NOT EXISTS (SELECT 1 FROM person_pending WHERE task = journal.id AND state = 'pending')
             RETURNING id, kind = 'task' AND detail IS 'steer'",
        )?.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        tx.execute(
            "UPDATE person_pending SET state=CASE WHEN EXISTS (
                 SELECT 1 FROM journal WHERE id=person_pending.task AND state='sent'
             ) THEN 'delivered' ELSE 'failed' END,
             finished_ms=?1, prompt='' WHERE state='delivering'",
            [now()],
        )?;
        reconcile_stale_active_tasks(&tx)?;
        tx.commit()?;
        // These steers get no `finish_state` any more, so this is where memory hears of them.
        for (id, _) in interrupted.into_iter().filter(|(_, steer)| *steer) {
            crate::episodic_memory::steer_recovered(&db, id);
        }
        db.execute(
            "UPDATE group_deliveries SET state = 'unconfirmed' WHERE state = 'pending'",
            [],
        )?;
        db.execute(
            "UPDATE routine_runs SET state = 'unconfirmed' WHERE state = 'pending'",
            [],
        )?;
        db.execute(
            "UPDATE approvals SET state='terminal',resolved_ms=?1 WHERE state='pending'",
            [now()],
        )?;
        // Keep revision_reader unattached until changes()/signature() is used so
        // callers that only open History do not hold an extra WAL reader.
        let revision_reader = open_reader(&file)?;
        Ok(Self(Arc::new(Store {
            readers: Mutex::default(),
            revision_reader: Mutex::new(revision_reader),
            db: Mutex::new(db),
            helper_views: Default::default(),
            bots_cache: Default::default(),
            read_slots: Arc::new(tokio::sync::Semaphore::new(CACHED_READERS)),
            read_queue: tokio::sync::Semaphore::new(QUEUED_READS),
            admission_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            file,
            _lock: lock,
            changed: tokio::sync::watch::Sender::new(0),
            watching_changes: AtomicBool::new(false),
            last_seen_sig: AtomicI64::new(0),
            note_vectors: crate::project_notes::VectorCache::default(),
        })))
    }

    pub(crate) fn downgrade(&self) -> WeakHistory {
        WeakHistory(Arc::downgrade(&self.0))
    }

    pub(crate) fn signature(&self) -> Result<i64, StoreError> {
        run_blocking(|| {
            let db = self.0.revision_reader.lock().map_err(|_| StoreError)?;
            Ok(db.query_row("PRAGMA data_version", [], |row| row.get(0))?)
        })
    }

    pub(crate) fn helper_views(&self) -> &crate::helpers::ViewCache {
        &self.0.helper_views
    }

    pub(crate) fn bots_cache(&self) -> &crate::bots::BotsCache {
        &self.0.bots_cache
    }

    /// Changes shortly after anything was written to the journal, once `watch_changes` runs.
    pub(crate) fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        if self.0.changed.receiver_count() == 0
            && let Ok(sig) = self.signature()
        {
            self.0.last_seen_sig.store(sig, Ordering::Release);
        }
        self.0.changed.subscribe()
    }

    /// Immediately wakes live SSE watchers after an in-process journal commit (e.g. Fast Front Desk).
    pub(crate) fn notify_changed(&self) {
        self.0
            .changed
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// Starts the lightweight `PRAGMA data_version` watcher task at most once per `History`
    /// (holding a weak reference so isolated test stores are not kept alive after drop).
    pub(crate) fn ensure_watching_changes(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        if self
            .0
            .watching_changes
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        if let Ok(sig) = self.signature() {
            self.0.last_seen_sig.store(sig, Ordering::Release);
        }
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(WATCH_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(store) = weak.upgrade() else {
                    break;
                };
                if store.changed.receiver_count() == 0 {
                    continue;
                }
                let store_for_read = Arc::clone(&store);
                let Ok(Ok(now)) = tokio::task::spawn_blocking(move || {
                    store_for_read
                        .revision_reader
                        .lock()
                        .ok()
                        .and_then(|db| db.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0)).ok())
                        .ok_or(())
                })
                .await
                else {
                    continue;
                };
                let prev = store.last_seen_sig.swap(now, Ordering::AcqRel);
                if prev != now {
                    store
                        .changed
                        .send_modify(|count| *count = count.wrapping_add(1));
                }
            }
        });
    }

    /// Starts the server's background work on the journal: replies still to save, checkpoints of the log, and telling
    /// `changes` when the journal moved (that one reads two counters and no rows, and only while someone listens).
    pub(crate) fn watch_changes(&self) {
        pending_replies::start(self.file().to_owned());
        checkpoint::start(self);
        self.ensure_watching_changes();
    }

    pub fn file(&self) -> &Path {
        &self.0.file
    }

    /// Serializes writes on the workspace connection. Use a reader for SELECT-only work.
    pub(crate) fn db(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StoreError> {
        // A slow disk read under the writer lock can park every Tokio worker,
        // starving even independent receipt reads and the SSH health check.
        // Give the scheduler a replacement only while actually waiting. Bound
        // the extra workers even if a burst of requests arrives during a stall.
        static WAITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);
        match self.0.db.try_lock() {
            Ok(db) => return Ok(db),
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(StoreError),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        let wait_started = std::time::Instant::now();
        let guard = if let Ok(handle) = tokio::runtime::Handle::try_current()
            && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
            && let Ok(_slot) = WAITS.try_acquire()
        {
            tokio::task::block_in_place(|| self.0.db.lock().map_err(|_| StoreError))
        } else {
            self.0.db.lock().map_err(|_| StoreError)
        }?;
        let wait_ms = wait_started.elapsed().as_millis() as u64;
        let watchdog = self.0.bots_cache.live_watchdog();
        if wait_ms > watchdog.server_stall_warn_ms() {
            watchdog.record_sqlite_writer_stall("lock_wait", wait_ms);
        }
        Ok(guard)
    }

    pub(crate) fn reader_slot(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.0.read_slots.clone().try_acquire_owned().ok()
    }

    /// A reader slot, in turn: a short burst waits for one instead of being refused. `None` when none got free
    /// within `READ_WAIT`, and at once when `QUEUED_READS` others already wait. A caller that goes away leaves
    /// the queue.
    pub(crate) async fn queued_reader_slot(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        if let Some(slot) = self.reader_slot() {
            return Some(slot);
        }
        let _place = self.0.read_queue.try_acquire().ok()?;
        tokio::time::timeout(READ_WAIT, self.0.read_slots.clone().acquire_owned()).await.ok()?.ok()
    }

    /// Pollers cannot consume these permits. The idle cache is not a connection limit.
    pub(crate) async fn admission_slot(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.0.admission_slots.clone().acquire_owned().await.expect("admission stays open")
    }

    /// Lease an independent read-only WAL connection. The pool lock only protects idle handles.
    pub(crate) fn reader(&self) -> rusqlite::Result<Reader<'_>> {
        let cached = match self.0.readers.try_lock() {
            Ok(mut pool) => pool.pop(),
            Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner().pop(),
            Err(std::sync::TryLockError::WouldBlock) => run_blocking(|| {
                self.0
                    .readers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pop()
            }),
        };
        let db = match cached {
            Some(db) => db,
            None => run_blocking(|| open_reader(self.file()))?,
        };
        Ok(Reader {
            db: Some(db),
            pool: &self.0.readers,
        })
    }

    pub(crate) fn read_snapshot<T>(
        &self,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        run_blocking(|| {
            let mut db = self.reader()?;
            let tx = db.transaction()?;
            let result = work(&tx)?;
            tx.commit()?;
            Ok(result)
        })
    }

    pub fn start_launch(
        &self,
        core_id: &str,
        name: &str,
        task: &str,
        profile: Option<i64>,
        runtime: &str,
        instructions: &str,
    ) -> Result<Option<(i64, String)>, StoreError> {
        Ok(Self::insert_launch(&*self.db()?, core_id, name, task, profile, runtime, instructions)?)
    }

    /// `start_launch` for a launch that only the session holder may start (`sessions::bound::mark_holder_only`).
    pub(crate) fn start_launch_in_holder(
        &self,
        core_id: &str,
        name: &str,
        task: &str,
        profile: Option<i64>,
        runtime: &str,
        instructions: &str,
    ) -> Result<Option<(i64, String)>, StoreError> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let launch = Self::insert_launch(&tx, core_id, name, task, profile, runtime, instructions)?;
        if let Some((_, key)) = &launch {
            crate::sessions::bound::mark_holder_only(&tx, key)?;
        }
        tx.commit()?;
        Ok(launch)
    }

    fn insert_launch(
        db: &Connection,
        core_id: &str,
        name: &str,
        task: &str,
        profile: Option<i64>,
        runtime: &str,
        instructions: &str,
    ) -> rusqlite::Result<Option<(i64, String)>> {
        db.query_row(
            "INSERT INTO journal (launch_key, core_id, agent, kind, state, text, at_ms, profile_id, launch_runtime, launch_instructions, task_origin)
             SELECT lower(hex(randomblob(16))), ?1, ?2, 'task', 'pending', ?3, ?4, ?5, ?6, NULLIF(?7,''), ?8
             WHERE ?5 IS NULL OR NOT EXISTS (
                SELECT 1 FROM journal WHERE profile_id=?5 AND core_id=?1 AND state='pending'
                   AND launch_key IS NOT NULL
             )
             RETURNING id, launch_key",
            params![core_id, name, task, now(), profile, runtime, instructions,
                crate::bots::rotation::background_marker(task).map(|_| "system")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()
    }

    pub fn save_launch_files(&self, task: i64, files: &[crate::groups::Upload]) -> Result<(), StoreError> {
        let mut db = self.db()?;
        let tx = db.transaction()?;
        for file in files {
            tx.execute(
                "INSERT INTO direct_task_files (task_id,name,data) VALUES (?1,?2,?3)",
                params![task, file.name, file.data.as_ref()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn start_task(
        &self,
        core_id: &str,
        agent: &Terminal,
        task: &str,
        quote: Option<&ReplyQuote>,
        allow_thread_answer: bool,
        files: &[crate::groups::Upload],
    ) -> Result<(i64, Option<String>), StoreError> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Ok(Self::insert_task(tx, core_id, agent, task, quote, allow_thread_answer, files, Some("system"), None)?)
    }

    /// Starts or reuses the journal task row for an outbox delivery inside an active write
    /// transaction. When `retry_task:<outbox_id>` points to a `not_sent` task row with no
    /// receipts/answers, resets and reuses that row in place instead of inserting another row.
    pub(crate) fn start_outbox_task_on(
        db: &Connection,
        outbox_id: i64,
        core_id: &str,
        agent: &Terminal,
        task: &str,
    ) -> rusqlite::Result<i64> {
        let retry_id: Option<i64> = db
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='retry_task:'||?1",
                [outbox_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = retry_id {
            let reused: Option<i64> = db
                .query_row(
                    "UPDATE journal
                     SET core_id=?2, address=?3, created_ms=?4, agent=?5, text=?6, at_ms=?7,
                         state='pending', detail=NULL, task_origin='system'
                     WHERE id=?1 AND kind='task' AND state='not_sent'
                       AND (launch_key IS NULL OR (core_id=?2 AND address=?3 AND created_ms=?4))
                       AND NOT EXISTS (SELECT 1 FROM task_reply_receipts WHERE task=journal.id)
                       AND NOT EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id=journal.id)
                       AND NOT EXISTS (SELECT 1 FROM journal WHERE answers_task=journal.id)
                       AND NOT EXISTS (SELECT 1 FROM bot_outbox WHERE task=journal.id)
                       -- A recorded attempt is bound to its session and text. Another session or
                       -- text needs a task of its own.
                       AND ((address IS ?3 AND created_ms IS ?4 AND text=?6) OR NOT EXISTS (
                            SELECT 1 FROM dispatch_attempts WHERE logical_delivery='task:'||journal.id))
                     RETURNING id",
                    params![
                        id,
                        core_id,
                        agent.address,
                        agent.created_ms,
                        agent.display_name(),
                        task,
                        now(),
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = reused {
                return Ok(id);
            }
        }
        if let Some(id) = crate::warm::take_first_task(db, core_id, agent, task, now())? {
            db.execute(
                "UPDATE journal SET task_origin='system', client_message_id=NULL WHERE id=?1",
                [id],
            )?;
            return Ok(id);
        }
        db.query_row(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms, task_origin)
             VALUES (?1, ?2, ?3, ?4, 'task', 'pending', ?5, ?6, 'system') RETURNING id",
            params![
                core_id,
                agent.address,
                agent.created_ms,
                agent.display_name(),
                task,
                now(),
            ],
            |row| row.get(0),
        )
    }

    pub(crate) fn message_receipt(
        db: &Connection, core: &str, address: &str, created: u64, message_id: &str,
    ) -> rusqlite::Result<Option<MessageReceipt>> {
        db.query_row(
            "SELECT j.id, j.client_message_warm_queued,
                    EXISTS(SELECT 1 FROM person_pending p WHERE p.task=j.id)
             FROM journal j WHERE j.core_id=?1 AND j.address=?2 AND j.created_ms=?3
               AND j.client_message_id=?4 AND j.kind='task' AND j.state!='not_sent'",
            params![core, address, created, message_id],
            |row| {
                let person: bool = row.get(2)?;
                Ok(MessageReceipt {
                    task_id: row.get(0)?,
                    queued: person || row.get::<_, bool>(1)?,
                    priority: person.then_some("person"),
                })
            },
        ).optional()
    }

    pub(crate) fn mark_warm_message_queued(&self, task: i64) -> Result<(), StoreError> {
        self.db()?.execute("UPDATE journal SET client_message_warm_queued=1 WHERE id=?1", [task])?;
        Ok(())
    }

    /// Admit before staging files. Retry only setup and refused BEGIN IMMEDIATE.
    /// Once acquired, run the complete transaction exactly once.
    pub(crate) async fn start_message(
        &self,
        core_id: &str,
        agent: &Terminal,
        task: &str,
        quote: Option<&ReplyQuote>,
        allow_thread_answer: bool,
        files: &[crate::groups::Upload],
        client_message_id: Option<&str>,
    ) -> rusqlite::Result<Option<MessageAdmission>> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        // A zero-timeout BEGIN samples the writer only once. Keep sampling short gaps
        // between background writes, without blocking a runtime thread or holding a lock.
        let mut attempts = tokio::time::interval(Duration::from_millis(75));
        attempts.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut connection: Option<Connection> = None;
        loop {
            attempts.tick().await;
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            // Connection setup can itself need the schema lock, before BEGIN.
            let db = match &mut connection {
                Some(db) => db,
                None => match connect(self.file(), Duration::ZERO) {
                    Ok(db) => connection.insert(db),
                    Err(error) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => continue,
                    Err(error) => return Err(error),
                },
            };
            match db.transaction_with_behavior(TransactionBehavior::Immediate) {
                Ok(tx) => {
                    // BEGIN IMMEDIATE serializes the lookup with all other writes.
                    // Another request that committed since the early HTTP check wins here.
                    if let Some(key) = client_message_id
                        && let Some(receipt) = Self::message_receipt(&tx, core_id, &agent.address, agent.created_ms, key)?
                    {
                        return Ok(Some(MessageAdmission::Existing(receipt)));
                    }
                    // A summarizer's later chunks take this route too. Like its launch row, they have no origin.
                    let origin = (!is_handoff_summarizer(agent.display_name())).then_some("user");
                    let (id, token) = Self::insert_task(
                        tx, core_id, agent, task, quote, allow_thread_answer, files, origin, client_message_id,
                    )?;
                    return Ok(Some(MessageAdmission::New(id, token)));
                }
                Err(error) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn insert_task(
        tx: Transaction<'_>,
        core_id: &str,
        agent: &Terminal,
        task: &str,
        quote: Option<&ReplyQuote>,
        allow_thread_answer: bool,
        files: &[crate::groups::Upload],
        origin: Option<&str>,
        client_message_id: Option<&str>,
    ) -> rusqlite::Result<(i64, Option<String>)> {
        // The first message to an agent that was started ahead of it is that agent's launch row (`warm`).
        if quote.is_none()
            && let Some(id) = crate::warm::take_first_task(&tx, core_id, agent, task, now())?
        {
            tx.execute(
                "UPDATE journal SET task_origin=?2,client_message_id=?3 WHERE id=?1",
                params![id, origin, client_message_id],
            )?;
            for file in files {
                tx.execute(
                    "INSERT INTO direct_task_files (task_id,name,data) VALUES (?1,?2,?3)",
                    params![id, file.name, file.data.as_ref()],
                )?;
            }
            if origin == Some("user") {
                crate::fast_desk::TaskStatus::legacy(&tx, agent, id, false)?;
            }
            tx.commit()?;
            return Ok((id, None));
        }
        let (id,token) = tx.query_row(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms, in_reply_to, reply_excerpt, thread_reply_token, task_origin, client_message_id)
             VALUES (?1, ?2, ?3, ?4, 'task', 'pending', ?5, ?6, ?7, ?8,
                    CASE WHEN ?9 THEN lower(hex(randomblob(16))) END, ?10, ?11) RETURNING id,thread_reply_token",
            params![
                core_id,
                agent.address,
                agent.created_ms,
                agent.display_name(),
                task,
                now(),
                quote.map(|quote| quote.id),
                quote.map(|quote| quote.text.as_str()),
                quote.is_some() && allow_thread_answer,
                origin,
                client_message_id,
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        for file in files {
            tx.execute(
                "INSERT INTO direct_task_files (task_id,name,data) VALUES (?1,?2,?3)",
                params![id, file.name, file.data.as_ref()],
            )?;
        }
        if origin == Some("user") {
            crate::fast_desk::TaskStatus::legacy(&tx, agent, id, false)?;
        }
        tx.commit()?;
        Ok((id, token))
    }

    pub(crate) fn set_active_task(
        &self,
        launch_key: &str,
        task_id: i64,
        is_user: bool,
    ) -> Result<(), StoreError> {
        let db = self.db()?;
        set_active_task_on(&db, launch_key, task_id, is_user)?;
        Ok(())
    }

    pub(crate) fn set_active_task_from_journal(
        &self,
        launch_key: &str,
        task_id: i64,
    ) -> Result<(), StoreError> {
        self.db()?.execute(
            "INSERT INTO session_active_task (launch_key, task_id, is_user, dispatched_ms)
             SELECT ?1, id, CASE WHEN task_origin = 'user' OR detail = 'steer' THEN 1 ELSE 0 END, ?3
             FROM journal WHERE id = ?2
             ON CONFLICT(launch_key) DO UPDATE SET
               task_id = excluded.task_id,
               is_user = excluded.is_user,
               dispatched_ms = excluded.dispatched_ms
             WHERE NOT (
               EXISTS (
                 SELECT 1 FROM journal
                 WHERE id = excluded.task_id AND detail = 'steer' AND task_origin IS NULL
               )
               AND session_active_task.is_user = 1
               AND EXISTS (
                 SELECT 1 FROM journal
                 WHERE id = session_active_task.task_id AND task_origin = 'user'
               )
             )",
            params![launch_key, task_id, now()],
        )?;
        Ok(())
    }

    pub fn direct_reply_quote(
        db: &Connection,
        core: &str,
        address: &str,
        created: u64,
        id: i64,
    ) -> rusqlite::Result<Option<ReplyQuote>> {
        let text: Option<String> = db.query_row(
            "SELECT text FROM journal WHERE id=?1 AND core_id=?2 AND address=?3 AND created_ms=?4 AND kind='reply' AND in_reply_to IS NULL",
            params![id, core, address, created],
            |row| row.get(0),
        ).optional()?;
        Ok(text.map(|text| {
            let mut chars = text
                .chars()
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'));
            let mut text: String = chars.by_ref().take(320).collect();
            if chars.next().is_some() {
                text.push('…');
            }
            ReplyQuote { id, text }
        }))
    }

    pub fn finish(
        &self,
        id: i64,
        state: State,
        detail: Option<&str>,
        terminal: Option<&Terminal>,
    ) -> Result<(), StoreError> {
        self.finish_state(id, state, detail, terminal).map(|_| ())
    }

    pub(crate) fn finish_state(
        &self, id: i64, state: State, detail: Option<&str>, terminal: Option<&Terminal>,
    ) -> Result<String, StoreError> {
        let db = self.db()?;
        let saved: String = db.query_row(
            "UPDATE journal SET state = CASE WHEN ?2='start_not_observed' AND EXISTS
                (SELECT 1 FROM task_reply_receipts WHERE task=?1) THEN 'sent'
                WHEN ?2='unconfirmed' AND ?4 IS NOT NULL AND EXISTS (
                    SELECT 1 FROM review_reply_receipts WHERE launch=?1
                ) THEN 'sent' ELSE ?2 END, detail = ?3,
               client_message_id = CASE WHEN ?2='not_sent' THEN NULL ELSE client_message_id END,
               address = coalesce(?4, address), created_ms = coalesce(?5, created_ms)
             WHERE id = ?1 AND state = 'pending' RETURNING state",
            params![id, state.as_str(), detail, terminal.map(|t| &t.address), terminal.map(|t| t.created_ms)],
            |r| r.get(0),
        )?;
        if saved == "not_sent" {
            let _ = crate::bots::rules::delete_person_message(&db, id);
        }
        crate::episodic_memory::task_delivered(&db, id, detail, &saved);
        Ok(saved)
    }

    /// Read-only check via `reader()` whether `recover_launch` or `link_profile` needs to acquire
    /// the global writer mutex for this session. Returns `(needs_recover, needs_link)`.
    pub(crate) fn launch_bookkeeping_needed(
        &self,
        core_id: &str,
        agent: &Terminal,
    ) -> Result<(bool, bool), StoreError> {
        let Some(key) = agent.launch_key() else {
            return Ok((false, false));
        };
        let db = self.reader()?;
        let row: Option<(Option<String>, Option<u64>, String, Option<String>)> = db
            .prepare_cached(
                "SELECT address, created_ms, state, launch_template
                 FROM journal
                 WHERE core_id=?1 AND launch_key=?2
                 LIMIT 1",
            )?
            .query_row(params![core_id, key], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .optional()?;
        let Some((address, created_ms, state, launch_template)) = row else {
            return Ok((false, false));
        };
        let needs_recover = address.is_none() && state == "unconfirmed";
        let needs_link = agent.template.is_some()
            && launch_template.is_none()
            && (needs_recover
                || (address.as_deref() == Some(agent.address.as_str())
                    && created_ms == Some(agent.created_ms)));
        Ok((needs_recover, needs_link))
    }

    pub fn recover_launch(&self, core_id: &str, agent: &Terminal) -> Result<(), StoreError> {
        if let Some(key) = agent.launch_key()
            && self.reader()?.query_row(
                "SELECT EXISTS(SELECT 1 FROM journal WHERE core_id=?1 AND launch_key=?2
                 AND address IS NULL AND state='unconfirmed')",
                params![core_id, key], |row| row.get::<_, bool>(0),
            )?
        {
            let not_sent = agent.first_message.as_ref().is_some_and(|first| !first.sent);
            let db = self.db()?;
            db.execute(
                "UPDATE journal SET address = ?3, created_ms = ?4,
                   state = CASE WHEN ?5 THEN 'not_sent' ELSE state END,
                   client_message_id = CASE WHEN ?5 THEN NULL ELSE client_message_id END, detail = coalesce(?6, detail)
                 WHERE core_id = ?1 AND launch_key = ?2 AND address IS NULL AND state = 'unconfirmed'",
                params![core_id, key, agent.address, agent.created_ms,
                    not_sent,
                    agent.first_message.as_ref().and_then(|first| first.reason.as_deref())],
            )?;
            if not_sent {
                let _ = db.execute(
                    "DELETE FROM bot_history WHERE code=?1 AND journal IN (
                        SELECT id FROM journal WHERE core_id=?2 AND launch_key=?3 AND state='not_sent'
                    )",
                    params![crate::bots::rules::PERSON_MESSAGE_CODE, core_id, key],
                );
            }
        }
        Ok(())
    }

    pub fn page(
        &self,
        core_id: &str,
        address: &str,
        created: u64,
        before: Option<i64>,
    ) -> Result<Page, StoreError> {
        Ok(self.read_snapshot(|db| Self::page_from(db, core_id, address, created, before))?)
    }

    pub(crate) fn page_from(
        db: &Connection,
        core_id: &str,
        address: &str,
        created: u64,
        before: Option<i64>,
    ) -> rusqlite::Result<Page> {
        Self::page_from_with_options(db, core_id, address, created, before, None, 30)
    }

    pub(crate) fn page_from_with_options(
        db: &Connection,
        core_id: &str,
        address: &str,
        created: u64,
        before: Option<i64>,
        after: Option<i64>,
        limit: usize,
    ) -> rusqlite::Result<Page> {
        let limit = limit.clamp(1, 100);
        let select_cols = "SELECT journal.id, CASE WHEN kind='artifact' AND page_id IS NOT NULL THEN 'page' ELSE kind END, state,
                    CASE kind WHEN 'snapshot' THEN '' ELSE text END,
                    CASE WHEN kind='artifact' AND page_id IS NOT NULL THEN workspace_pages.title ELSE detail END,
                    at_ms, launch_instructions, page_id,
                    CASE WHEN kind='artifact' AND page_id IS NOT NULL THEN workspace_pages.revision ELSE page_revision END,
                    workspace_pages.title,
                    CASE WHEN journal.event_key LIKE 'opencode:%' THEN substr(journal.event_key, 10) END,
                    reaction, in_reply_to, reply_excerpt,
                    CASE WHEN kind='reply' AND in_reply_to IS NULL THEN (
                      SELECT count(*) FROM journal followup WHERE followup.in_reply_to=journal.id AND followup.kind='task'
                    ) END,
                    answers_task, (SELECT substr(text,1,180) FROM journal task WHERE task.id=journal.answers_task),
                    telemetry.model, telemetry.rerouted, coalesce(journal.client_message_id,(SELECT client_id FROM person_pending WHERE task=journal.id))
             FROM journal LEFT JOIN workspace_pages ON workspace_pages.id=journal.page_id
             LEFT JOIN codex_turn_models telemetry ON telemetry.launch=journal.reply_for AND telemetry.event=journal.event_key";
        if let Some(after_id) = after
            && before.is_none()
        {
            // Fetch up to `limit + 1` newest rows strictly after `after_id` (DESC), then reverse to ASC.
            // When `<= limit` rows exist, returns every newer row contiguously (`more: Some(false)`, `before: None`).
            // When `> limit` rows exist (large offline gap), returns the newest `limit` tail immediately with
            // `more: Some(true)` and `before: Some(oldest_returned_id)` so clients jump straight to the latest
            // messages without crawling `limit` rows at a time.
            let mut statement = db.prepare(&format!(
                "{select_cols}
                 WHERE core_id=?1 AND address=?2 AND created_ms=?3 AND journal.id>?4 AND {}
                 ORDER BY journal.id DESC LIMIT ?5",
                crate::warm::SHOWN
            ))?;
            let mut items = statement
                .query_map(
                    params![core_id, address, created, after_id, (limit + 1) as i64],
                    item,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            let more = items.len() > limit;
            if more {
                items.pop();
            }
            items.reverse();
            let gap_before = if more {
                items.first().map(|item| item.id)
            } else {
                None
            };
            if !items.is_empty() {
                populate_task_files(db, &mut items)?;
                populate_proposals(db, &mut items)?;
                populate_reply_links(db, &mut items)?;
                populate_plans(db, &mut items)?;
            }
            return Ok(Page {
                items,
                before: gap_before,
                more: Some(more),
            });
        }
        let mut statement = db.prepare(&format!(
            "{select_cols}
             WHERE core_id=?1 AND address=?2 AND created_ms=?3 AND journal.id<?4 AND {}
             ORDER BY journal.id DESC LIMIT ?5",
            crate::warm::SHOWN
        ))?;
        let mut items = statement
            .query_map(
                params![core_id, address, created, before.unwrap_or(i64::MAX), (limit + 1) as i64],
                item,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        if !items.is_empty() {
            populate_task_files(db, &mut items)?;
            populate_proposals(db, &mut items)?;
            populate_reply_links(db, &mut items)?;
            populate_plans(db, &mut items)?;
        }
        Ok(chronological_page_with_limit(items, limit))
    }

    /// The rows a quiet turn took out of the conversation, with no text, oldest first: those among the session's
    /// newest 200 rows up to `through`. A reader that holds one of them drops it on receiving it like this.
    pub(crate) fn withdrawn(
        db: &Connection,
        core: &str,
        address: &str,
        created: u64,
        through: i64,
    ) -> rusqlite::Result<Vec<Item>> {
        db.prepare_cached(
            "SELECT j.id,j.kind,j.state,'',NULL,j.at_ms,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL
             FROM (SELECT id FROM journal WHERE core_id=?1 AND address=?2 AND created_ms=?3 AND id<=?4
                   ORDER BY id DESC LIMIT 200) recent
             CROSS JOIN quiet_turns q ON q.id=recent.id CROSS JOIN journal j ON j.id=q.id ORDER BY j.id",
        )?
        .query_map(params![core, address, created, through], item)?
        .collect()
    }

    pub fn direct_thread(
        db: &Connection,
        core: &str,
        address: &str,
        created: u64,
        root: i64,
        before: Option<i64>,
    ) -> rusqlite::Result<Option<DirectThread>> {
        let Some(original) = db.query_row(
            "SELECT id,kind,state,text,detail,at_ms,NULL,NULL,NULL,NULL,NULL,reaction,NULL,NULL,NULL,NULL,NULL, telemetry.model,telemetry.rerouted, NULL
             FROM journal LEFT JOIN codex_turn_models telemetry ON telemetry.launch=journal.reply_for AND telemetry.event=journal.event_key
             WHERE id=?1 AND core_id=?2 AND address=?3 AND created_ms=?4 AND kind='reply' AND in_reply_to IS NULL",
            params![root, core, address, created], item,
        ).optional()? else {
            return Ok(None);
        };
        let mut statement = db.prepare(
            "SELECT id,kind,state,text,detail,at_ms,NULL,NULL,NULL,NULL,NULL,reaction,in_reply_to,reply_excerpt,NULL,
                    answers_task,(SELECT substr(text,1,180) FROM journal task WHERE task.id=journal.answers_task),
                    telemetry.model,telemetry.rerouted, NULL
             FROM journal LEFT JOIN codex_turn_models telemetry ON telemetry.launch=journal.reply_for AND telemetry.event=journal.event_key
             WHERE id<?2 AND (
                 (in_reply_to=?1 AND (
                    (core_id=?3 AND address=?4 AND created_ms=?5)
                    OR EXISTS(SELECT 1 FROM person_pending p WHERE p.task=journal.id AND p.bot_message=1)))
                 OR id IN (
                    SELECT l.reply_id FROM journal t JOIN person_pending p ON p.task=t.id
                    JOIN journal_reply_links l ON l.task_id=t.id
                    WHERE t.in_reply_to=?1 AND p.bot_message=1))
             ORDER BY id DESC LIMIT 31",
        )?;
        let mut items = statement
            .query_map(
                params![root, before.unwrap_or(i64::MAX), core, address, created],
                item,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        populate_task_files(db, &mut items)?;
        populate_reply_links(db, &mut items)?;
        Ok(Some(DirectThread {
            original,
            history: chronological_page(items),
        }))
    }

    pub fn save_snapshot(
        &self,
        core_id: &str,
        agent: &Terminal,
        title: &str,
        text: &str,
    ) -> Result<i64, StoreError> {
        Ok(self.db()?.query_row(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
             VALUES (?1, ?2, ?3, ?4, 'snapshot', 'saved', ?5, ?6, ?7) RETURNING id",
            params![core_id, agent.address, agent.created_ms, agent.display_name(), text, title, now()],
            |row| row.get(0),
        )?)
    }

    pub fn library(&self, kind: &str) -> Result<Vec<LibraryItem>, StoreError> {
        let db = self.db()?;
        let mut statement = db.prepare(
            "SELECT j.id,j.detail,j.agent,j.at_ms,p.item_id IS NOT NULL AS pinned
             FROM journal j LEFT JOIN library_pins p ON p.item_id=j.id AND p.kind=?2
             WHERE j.kind=?1 AND j.page_id IS NULL ORDER BY pinned DESC,j.id DESC LIMIT 100",
        )?;
        let name = if kind == "artifact" { "file" } else { kind };
        Ok(statement
            .query_map([kind, name], |row| {
                Ok(LibraryItem {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    agent: row.get(2)?,
                    at_ms: row.get(3)?,
                    pinned: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn agent_library(
        &self,
        scope: LibraryScope,
        kind: Option<ResultKind>,
    ) -> Result<Vec<AgentResult>, StoreError> {
        let (profile, core, address, created) = match &scope {
            LibraryScope::Profile(id) => (Some(*id), None, None, None),
            LibraryScope::Session(core, address, created) => (
                None,
                Some(core.as_str()),
                Some(address.as_str()),
                Some(*created),
            ),
        };
        let kind = kind.as_ref().map(ResultKind::name);
        let db = self.db()?;
        let mut query = db.prepare(
            "WITH sessions(core_id,address,created_ms) AS (
                SELECT DISTINCT core_id,address,created_ms FROM journal
                WHERE profile_id=?1 AND launch_key IS NOT NULL AND address IS NOT NULL
                UNION ALL SELECT ?2,?3,?4 WHERE ?1 IS NULL
             ), results AS (
                SELECT coalesce(p.id,j.id) AS id,coalesce(p.title,j.detail) AS title,
                    CASE WHEN p.id IS NOT NULL THEN 'page' WHEN j.kind='artifact' THEN 'file'
                         ELSE j.kind END AS kind,coalesce(p.updated_ms,j.at_ms) AS at_ms,p.revision
                FROM sessions s JOIN journal j USING(core_id,address,created_ms)
                LEFT JOIN workspace_pages p ON p.id=j.page_id
                WHERE j.kind IN ('snapshot','artifact') AND j.detail IS NOT NULL
             ) SELECT r.id,r.title,r.kind,r.at_ms,r.revision,p.item_id IS NOT NULL AS pinned
               FROM results r LEFT JOIN library_pins p ON p.item_id=r.id AND p.kind=r.kind
               WHERE ?5 IS NULL OR r.kind=?5 ORDER BY pinned DESC,r.at_ms DESC,r.id DESC,r.kind LIMIT 100",
        )?;
        Ok(query
            .query_map(params![profile, core, address, created, kind], |row| {
                Ok(AgentResult {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    kind: row.get(2)?,
                    at_ms: row.get(3)?,
                    revision: row.get(4)?,
                    pinned: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn set_library_pin(
        &self,
        kind: ResultKind,
        id: i64,
        pinned: bool,
    ) -> Result<bool, StoreError> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists = match kind {
            ResultKind::Page => "SELECT EXISTS(SELECT 1 FROM workspace_pages WHERE id=?1)",
            ResultKind::File => {
                "SELECT EXISTS(SELECT 1 FROM journal j JOIN artifacts USING(id)
                                 WHERE j.id=?1 AND j.kind='artifact' AND j.page_id IS NULL)"
            }
            ResultKind::Snapshot => {
                "SELECT EXISTS(SELECT 1 FROM journal WHERE id=?1 AND kind='snapshot')"
            }
        };
        if !tx.query_row(exists, [id], |row| row.get::<_, bool>(0))? {
            return Ok(false);
        }
        tx.execute(
            if pinned {
                "INSERT OR IGNORE INTO library_pins(kind,item_id) VALUES (?1,?2)"
            } else {
                "DELETE FROM library_pins WHERE kind=?1 AND item_id=?2"
            },
            params![kind.name(), id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn snapshot(&self, id: i64) -> Result<Option<Item>, StoreError> {
        Ok(self.db()?.query_row(
            "SELECT id, kind, state, text, detail, at_ms, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL FROM journal WHERE kind = 'snapshot' AND id = ?1",
            [id], item,
        ).optional()?)
    }

    pub fn direct_file(
        &self,
        core: &str,
        address: &str,
        created: u64,
        task: i64,
        file: i64,
    ) -> Result<Option<(String, Vec<u8>)>, StoreError> {
        Ok(self.db()?.query_row(
            "SELECT f.name,f.data FROM direct_task_files f JOIN journal j ON j.id=f.task_id
             WHERE f.id=?5 AND j.id=?4 AND j.kind='task' AND j.core_id=?1 AND j.address=?2 AND j.created_ms=?3",
            params![core,address,created,task,file], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional()?)
    }

    pub fn artifact(&self, id: i64) -> Result<Option<(String, Vec<u8>)>, StoreError> {
        Ok(Self::artifact_on(&*self.db()?, id)?)
    }

    pub(crate) fn artifact_on(
        db: &Connection,
        id: i64,
    ) -> rusqlite::Result<Option<(String, Vec<u8>)>> {
        db.query_row(
            "SELECT journal.detail, artifacts.data FROM journal JOIN artifacts USING(id)
             WHERE journal.kind = 'artifact' AND id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
    }

    /// Artifact filename and total byte size without reading the BLOB overflow chain.
    pub(crate) fn artifact_meta_on(
        db: &Connection,
        id: i64,
    ) -> rusqlite::Result<Option<(String, u64)>> {
        db.query_row(
            "SELECT journal.detail, length(artifacts.data) FROM journal JOIN artifacts USING(id)
             WHERE journal.kind = 'artifact' AND id = ?1",
            [id],
            |row| {
                let name: String = row.get(0)?;
                let len: i64 = row.get(1)?;
                Ok((name, len.max(0) as u64))
            },
        )
        .optional()
    }

    /// Reads a byte slice `[offset, offset + len)` of an artifact BLOB using SQLite's 1-based `substr()`.
    pub(crate) fn artifact_slice_on(
        db: &Connection,
        id: i64,
        offset: u64,
        len: usize,
    ) -> rusqlite::Result<Option<Vec<u8>>> {
        let start = i64::try_from(offset.saturating_add(1)).unwrap_or(i64::MAX);
        let take = i64::try_from(len).unwrap_or(i64::MAX);
        db.query_row(
            "SELECT substr(artifacts.data, ?2, ?3) FROM journal JOIN artifacts USING(id)
             WHERE journal.kind = 'artifact' AND id = ?1",
            params![id, start, take],
            |row| row.get(0),
        )
        .optional()
    }

    pub fn record_attachment(
        &self,
        core_id: &str,
        agent: &Terminal,
        name: &str,
        path: &str,
    ) -> Result<(), StoreError> {
        self.db()?.execute(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
             VALUES (?1, ?2, ?3, ?4, 'attachment', 'saved', ?5, ?6, ?7)",
            params![core_id, agent.address, agent.created_ms, agent.display_name(), path, name, now()],
        )?;
        Ok(())
    }

    pub fn conversations(&self) -> Result<Vec<Archive>, StoreError> {
        let db = self.db()?;
        let mut statement = db.prepare(&format!(
            "SELECT core_id, address, created_ms, agent, max(at_ms) FROM journal
             WHERE address IS NOT NULL AND {}
             GROUP BY core_id, address, created_ms
             ORDER BY max(id) DESC LIMIT 100",
            crate::warm::SHOWN
        ))?;
        Ok(statement
            .query_map([], |row| {
                Ok(Archive {
                    core: row.get(0)?,
                    address: row.get(1)?,
                    created_ms: row.get(2)?,
                    agent: row.get(3)?,
                    at_ms: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PersonPending {
    pub id: i64,
    pub bot: Option<String>,
    pub core_id: String,
    pub address: String,
    pub created_ms: u64,
    pub task: i64,
    pub prompt: String,
}

impl History {
    #[cfg(test)]
    pub(crate) fn enqueue_person_pending(
        &self, bot: Option<&str>, core_id: &str, agent: &Terminal, task: i64, prompt: &str,
    ) -> Result<i64, StoreError> {
        self.enqueue_person_pending_with_triage(bot, core_id, agent, task, prompt, false)
    }

    /// The triage deadline gates background interruption only. A free agent
    /// can immediately claim any pending task for normal delivery.
    pub(crate) fn enqueue_person_pending_with_triage(
        &self,
        bot: Option<&str>,
        core_id: &str,
        agent: &Terminal,
        task: i64,
        prompt: &str,
        triage: bool,
    ) -> Result<i64, StoreError> {
        let db = self.db()?;
        let at = now();
        let preempt_after = if triage {
            at + crate::fast_desk::BUSY_TRIAGE_TIMEOUT.as_millis() as i64
        } else {
            0
        };
        let id = db.query_row(
            "INSERT INTO person_pending
                 (bot, core_id, address, created_ms, task, prompt, state, created_at_ms, preempt_after_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8)
             RETURNING id",
            params![bot, core_id, agent.address, agent.created_ms, task, prompt, at, preempt_after],
            |row| row.get(0),
        )?;
        if let Some(bot_id) = bot {
            let _ = crate::bots::missions::reset_backoff(&db, bot_id, at);
        }
        drop(db);
        crate::bots::desk::wake_people();
        Ok(id)
    }

    pub(crate) fn release_fast_desk_preemption(&self, task: i64) -> Result<bool, StoreError> {
        Ok(self.db()?.execute(
            "UPDATE person_pending SET preempt_after_ms=0 WHERE task=?1 AND state='pending'",
            [task],
        )? == 1)
    }

    #[cfg(test)]
    pub(crate) fn waiting_to_preempt(db: &Connection, bot: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(
            "SELECT min(created_at_ms) FROM person_pending
             WHERE bot=?1 AND state IN ('pending','delivering') AND preempt_after_ms<=?2",
            params![bot, now()], |r| r.get(0),
        )
    }

    #[cfg(test)]
    pub(crate) fn fast_desk_task_waiting(
        db: &Connection, task: i64, bot: &str, key: &str,
    ) -> rusqlite::Result<bool> {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM person_pending p JOIN journal j
                ON j.core_id=p.core_id AND j.address=p.address AND j.created_ms=p.created_ms
                WHERE p.task=?1 AND p.bot=?2 AND j.launch_key=?3 AND p.state='pending')",
            params![task, bot, key], |row| row.get(0),
        )
    }

    /// The delivery worker and the Fast Front Desk can only settle a task once.
    #[cfg(test)]
    pub(crate) fn reconcile_fast_desk_task(
        db: &Connection, task: i64, bot: &str, key: &str,
    ) -> rusqlite::Result<bool> {
        if !Self::fast_desk_task_waiting(db, task, bot, key)? {
            return Ok(false);
        }
        db.execute(
            "UPDATE person_pending SET state='delivered', finished_ms=?2, prompt=''
             WHERE task=?1 AND state='pending'",
            params![task, now()],
        ).map(|changed| changed == 1)
    }

    /// True while a bot has any person-priority message waiting or currently being delivered.
    pub(crate) fn has_person_pending_for_bot(db: &Connection, bot: &str) -> rusqlite::Result<bool> {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM person_pending WHERE bot = ?1 AND state IN ('pending', 'delivering'))",
            [bot],
            |row| row.get(0),
        )
    }

    /// True while a bot or plain agent session has any person-priority message waiting or delivering.
    pub(crate) fn has_person_pending_for_session(
        db: &Connection,
        bot: Option<&str>,
        core_id: &str,
        address: &str,
        created_ms: u64,
    ) -> rusqlite::Result<bool> {
        match bot {
            Some(bot) => Self::has_person_pending_for_bot(db, bot),
            None => db.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM person_pending
                    WHERE bot IS NULL AND core_id = ?1 AND address = ?2 AND created_ms = ?3
                      AND state IN ('pending', 'delivering')
                 )",
                params![core_id, address, created_ms],
                |row| row.get(0),
            ),
        }
    }

    /// The oldest waiting person-priority message for each bot (or non-bot session), oldest first.
    /// A bot/session that already has a row in `delivering` is skipped until that delivery settles.
    pub(crate) fn pending_person_messages(db: &Connection) -> rusqlite::Result<Vec<PersonPending>> {
        let mut stmt = db.prepare_cached(
            "SELECT p.id, p.bot, p.core_id, p.address, p.created_ms, p.task, p.prompt
             FROM person_pending p
             WHERE p.state = 'pending'
               AND NOT EXISTS (
                   SELECT 1 FROM person_pending older
                   WHERE older.state IN ('pending', 'delivering')
                     AND older.id < p.id
                     AND ((p.bot IS NOT NULL AND older.bot = p.bot)
                          OR (p.bot IS NULL AND older.bot IS NULL
                              AND older.core_id = p.core_id
                              AND older.address = p.address
                              AND older.created_ms = p.created_ms))
               )
             ORDER BY p.id ASC
             LIMIT 200",
        )?;
        stmt.query_map([], |row| {
            Ok(PersonPending {
                id: row.get(0)?,
                bot: row.get(1)?,
                core_id: row.get(2)?,
                address: row.get(3)?,
                created_ms: row.get(4)?,
                task: row.get(5)?,
                prompt: row.get(6)?,
            })
        })?
        .collect()
    }

    /// The oldest waiting person-priority message for this bot (or non-bot session),
    /// returning `None` if an older row is still `pending` or `delivering`.
    pub(crate) fn oldest_person_pending(
        db: &Connection,
        bot: Option<&str>,
        core_id: &str,
        address: &str,
        created_ms: i64,
    ) -> rusqlite::Result<Option<PersonPending>> {
        let map_row = |row: &rusqlite::Row<'_>| {
            Ok(PersonPending {
                id: row.get(0)?,
                bot: row.get(1)?,
                core_id: row.get(2)?,
                address: row.get(3)?,
                created_ms: row.get(4)?,
                task: row.get(5)?,
                prompt: row.get(6)?,
            })
        };
        match bot {
            Some(bot) => db.query_row(
                "SELECT p.id, p.bot, p.core_id, p.address, p.created_ms, p.task, p.prompt
                 FROM person_pending p
                 WHERE p.bot = ?1 AND p.state = 'pending'
                   AND NOT EXISTS (
                       SELECT 1 FROM person_pending older
                       WHERE older.bot = p.bot
                         AND older.state IN ('pending', 'delivering')
                         AND older.id < p.id
                   )
                 ORDER BY p.id ASC
                 LIMIT 1",
                [bot],
                map_row,
            ).optional(),
            None => db.query_row(
                "SELECT p.id, p.bot, p.core_id, p.address, p.created_ms, p.task, p.prompt
                 FROM person_pending p
                 WHERE p.bot IS NULL
                   AND p.core_id = ?1
                   AND p.address = ?2
                   AND p.created_ms = ?3
                   AND p.state = 'pending'
                   AND NOT EXISTS (
                       SELECT 1 FROM person_pending older
                       WHERE older.bot IS NULL
                         AND older.core_id = p.core_id
                         AND older.address = p.address
                         AND older.created_ms = p.created_ms
                         AND older.state IN ('pending', 'delivering')
                         AND older.id < p.id
                   )
                 ORDER BY p.id ASC
                 LIMIT 1",
                params![core_id, address, created_ms],
                map_row,
            ).optional(),
        }
    }

    /// Claims the consecutive messages that can share one delivery. The journal keeps
    /// the individual task IDs, while the first task identifies the runtime turn.
    /// A message sent to the bot (`bot_message`) shares it only with other such messages that ask for the same
    /// model. A reply in a thread, a message with files and a command always go alone.
    pub(crate) fn claim_person_burst(
        db: &mut Connection,
        head: &PersonPending,
        coalesce: bool,
    ) -> rusqlite::Result<Option<(Vec<PersonPending>, String)>> {
        Self::claim_person_burst_for(db, head, coalesce, None)
    }

    pub(crate) fn claim_person_burst_for(
        db: &mut Connection, head: &PersonPending, coalesce: bool,
        binding: Option<(&str, &Terminal)>,
    ) -> rusqlite::Result<Option<(Vec<PersonPending>, String)>> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(prompt) = tx.query_row(
            "SELECT prompt FROM person_pending
             WHERE id=?1 AND state='pending' AND address=?2 AND created_ms=?3
               AND NOT EXISTS (SELECT 1 FROM person_pending older WHERE older.bot=person_pending.bot
                 AND older.id<person_pending.id AND older.state IN ('pending','delivering'))",
            params![head.id, head.address, head.created_ms],
            |row| row.get::<_, String>(0),
        ).optional()? else {
            return Ok(None);
        };
        // Queued again after it was typed into a running turn, and answered from there since: never typed twice.
        if crate::bots::todo_autotrack::requeued_steer_answered(&tx, head.task)? {
            Self::finish_person_pending(&tx, head.id, "delivered")?;
            tx.execute("DELETE FROM task_status WHERE task=?1", [head.task])?;
            tx.commit()?;
            return Ok(None);
        }
        let mut batch = vec![PersonPending { prompt: prompt.clone(), ..head.clone() }];
        let mut prompt = prompt;
        if coalesce && head.bot.is_some() {
            let mut rows = tx.prepare_cached(
                "SELECT p.id,p.core_id,p.address,p.created_ms,p.task,p.prompt,
                        j.text,j.in_reply_to IS NOT NULL OR EXISTS(
                            SELECT 1 FROM direct_task_files WHERE task_id=p.task)
                            OR p.bot_message IS NOT lead.bot_message
                            OR p.requested_template IS NOT lead.requested_template
                            OR p.requested_model IS NOT lead.requested_model
                 FROM person_pending p JOIN journal j ON j.id=p.task JOIN person_pending lead ON lead.id=?2
                 WHERE p.bot=?1 AND p.state='pending' AND p.id>=?2 ORDER BY p.id",
            )?;
            let mut rows = rows.query(params![head.bot, head.id])?;
            const SEPARATOR: &str = "\n\n--- Next queued message ---\n\n";
            while let Some(row) = rows.next()? {
                let text: String = row.get(6)?;
                if row.get::<_, bool>(7)? || text.trim_start().starts_with('/')
                    || crate::agent::claude_control::is_control_message(&text)
                {
                    break;
                }
                let id = row.get(0)?;
                if id == head.id {
                    continue;
                }
                let next = PersonPending {
                    id,
                    bot: head.bot.clone(),
                    core_id: row.get(1)?,
                    address: row.get(2)?,
                    created_ms: row.get(3)?,
                    task: row.get(4)?,
                    prompt: row.get(5)?,
                };
                if next.core_id != head.core_id || next.address != head.address
                    || next.created_ms != head.created_ms
                    || crate::bots::todo_autotrack::requeued_steer_answered(&tx, next.task)?
                    || prompt.len() + SEPARATOR.len() + next.prompt.len() > crate::core::MAX_TASK_BYTES
                {
                    break;
                }
                prompt.push_str(SEPARATOR);
                prompt.push_str(&next.prompt);
                batch.push(next);
            }
        }
        for item in &batch {
            Self::claim_person_pending(&tx, item.id)?;
            tx.execute(
                "INSERT INTO person_turn_members(task, lead) VALUES (?1, ?2)",
                params![item.task, head.task],
            )?;
        }
        if let Some((core, agent)) = binding {
            // Every message of the batch belongs to the session that gets it, so each finds its own answer.
            for item in &batch {
                tx.execute(
                    "UPDATE journal SET core_id=?2,address=?3,created_ms=?4,agent=?5,detail=NULL WHERE id=?1",
                    params![item.task,core,agent.address,agent.created_ms,agent.display_name()],
                )?;
            }
        }
        tx.commit()?;
        Ok(Some((batch, prompt)))
    }

    pub(crate) fn release_person_burst(
        db: &mut Connection,
        batch: &[PersonPending],
        launch: Option<&str>,
        previous: Option<(i64, i64, i64)>,
    ) -> rusqlite::Result<()> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(key) = launch {
            let lead = batch[0].task;
            if let Some((task, is_user, dispatched)) = previous {
                tx.execute(
                    "UPDATE session_active_task SET task_id=?3,is_user=?4,dispatched_ms=?5
                     WHERE launch_key=?1 AND task_id=?2",
                    params![key, lead, task, is_user, dispatched],
                )?;
            } else {
                tx.execute(
                    "DELETE FROM session_active_task WHERE launch_key=?1 AND task_id=?2",
                    params![key, lead],
                )?;
            }
        }
        for item in batch {
            Self::release_person_pending(&tx, item.id)?;
            tx.execute(
                "UPDATE journal SET address=NULL,created_ms=NULL,detail='Waiting to retry delivery.'
                 WHERE id=?1 AND state='pending' AND EXISTS (
                   SELECT 1 FROM person_pending WHERE task=?1 AND bot_message=1 AND state='pending')",
                [item.task],
            )?;
            tx.execute("DELETE FROM person_turn_members WHERE task=?1", [item.task])?;
            if let Some(key) = launch {
                tx.execute(
                    "DELETE FROM antigravity_dispatches WHERE task=?1 AND launch=?2",
                    params![item.task, key],
                )?;
            }
        }
        tx.commit()
    }

    /// Takes the waiting messages of `bot` off a session that ended before they were typed. From then on they are
    /// messages to the bot (`bot_message`), so its next session gets them, in the same order. Returns how many moved.
    pub(crate) fn unbind_person_pending(
        db: &mut Connection,
        bot: &str,
        address: &str,
        created_ms: u64,
    ) -> rusqlite::Result<usize> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let tasks: Vec<i64> = {
            let mut rows = tx.prepare(
                "UPDATE OR IGNORE person_pending SET bot_message=1,core_id='',address='',created_ms=0,
                    client_id=coalesce(client_id,(SELECT client_message_id FROM journal WHERE id=person_pending.task))
                 WHERE bot=?1 AND address=?2 AND created_ms=?3 AND bot_message=0 AND state='pending'
                 RETURNING task",
            )?;
            let moved = rows
                .query_map(params![bot, address, created_ms], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            moved
        };
        for task in &tasks {
            tx.execute(
                "UPDATE journal SET core_id='',address=NULL,created_ms=NULL,task_origin='user',parent_bot_id=?2,
                    detail='Waiting for the bot.'
                 WHERE id=?1 AND state='pending'",
                params![task, bot],
            )?;
        }
        tx.commit()?;
        Ok(tasks.len())
    }

    pub(crate) fn finish_person_burst(
        db: &mut Connection,
        batch: &[PersonPending],
        queue_state: &str,
        state: State,
        detail: Option<&str>,
    ) -> rusqlite::Result<()> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let lead = batch[0].task;
        for item in batch {
            tx.execute(
                "UPDATE journal SET state=CASE WHEN ?2='start_not_observed' AND (
                    EXISTS (SELECT 1 FROM task_reply_receipts WHERE task=?4)
                    OR EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id=?1)
                 ) THEN 'sent' ELSE ?2 END, detail=?3,
                 client_message_id = CASE WHEN ?2='not_sent' THEN NULL ELSE client_message_id END
                 WHERE id=?1 AND state='pending'",
                params![item.task, state.as_str(), detail, lead],
            )?;
            Self::finish_person_pending(&tx, item.id, queue_state)?;
        }
        tx.commit()
    }

    /// Atomically claims a pending person message for delivery (`pending` -> `delivering`).
    pub(crate) fn claim_person_pending(db: &Connection, id: i64) -> rusqlite::Result<bool> {
        let changed = db.execute(
            "UPDATE person_pending SET state = 'delivering', claimed_at_ms = ?2
             WHERE id = ?1 AND state = 'pending'",
            params![id, now()],
        )?;
        Ok(changed == 1)
    }

    /// Returns a claimed person message back to `pending` when the agent is still busy or unreachable.
    pub(crate) fn release_person_pending(db: &Connection, id: i64) -> rusqlite::Result<()> {
        db.execute(
            "UPDATE person_pending SET state = 'pending', claimed_at_ms = NULL, dispatch_ms=NULL
             WHERE id = ?1 AND state = 'delivering'",
            [id],
        )?;
        Ok(())
    }

    /// Settles a person-priority queue row as `delivered`, `failed`, or `cancelled`, clearing the stored prompt.
    pub(crate) fn finish_person_pending(db: &Connection, id: i64, state: &str) -> rusqlite::Result<()> {
        db.execute(
            "UPDATE person_pending SET state = ?2, finished_ms = ?3, prompt = ''
             WHERE id = ?1 AND state IN ('pending', 'delivering')",
            params![id, state, now()],
        )?;
        Ok(())
    }

    // A queued message can outlive a long-running background turn without losing its priority.
    const PERSON_PENDING_TTL_MS: i64 = 24 * 60 * 60 * 1_000;
    const PERSON_DELIVERING_TTL_MS: i64 = 10 * 60 * 1_000;

    pub(crate) fn expire_stale_person_pending(db: &Connection) -> rusqlite::Result<usize> {
        Self::expire_stale_person_pending_at(db, now())
    }

    fn expire_stale_person_pending_at(db: &Connection, now_ms: i64) -> rusqlite::Result<usize> {
        // A message held because no message box was seen waits as long as its session is there.
        let holds = crate::bots::desk::HOLDS.join("','");
        let expired = format!("(bot_message=0 AND state = 'pending' AND created_at_ms <= ?1
                AND NOT EXISTS (SELECT 1 FROM journal held WHERE held.id=person_pending.task
                    AND held.detail IN ('{holds}')))
            OR (state = 'delivering' AND COALESCE(claimed_at_ms, created_at_ms) <= ?2)");
        let waiting_cutoff = now_ms.saturating_sub(Self::PERSON_PENDING_TTL_MS);
        let delivery_cutoff = now_ms.saturating_sub(Self::PERSON_DELIVERING_TTL_MS);
        if !db.prepare_cached(&format!("SELECT EXISTS(SELECT 1 FROM person_pending WHERE {expired})"))?
            .query_row(params![waiting_cutoff, delivery_cutoff], |row| row.get::<_, bool>(0))?
        {
            return Ok(0);
        }

        // Recheck under the write lock so a concurrent claim or release uses the current state.
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        tx.prepare_cached(&format!(
            "WITH expired AS (SELECT task, state FROM person_pending WHERE {expired})
             UPDATE journal
             SET state = CASE expired.state WHEN 'pending' THEN 'not_sent' ELSE 'unconfirmed' END,
                 client_message_id = CASE expired.state WHEN 'pending' THEN NULL ELSE client_message_id END,
                 detail = CASE expired.state
                     WHEN 'pending' THEN 'Timed out waiting in queue before reaching the bot.'
                     ELSE 'Timed out before delivery to the bot could be confirmed.' END
             FROM expired WHERE journal.id = expired.task AND journal.state = 'pending'"
        ))?
        .execute(params![waiting_cutoff, delivery_cutoff])?;
        let count = tx.prepare_cached(&format!(
            "UPDATE person_pending SET state = 'failed', finished_ms = ?3, prompt = ''
             WHERE {expired}"
        ))?
        .execute(params![waiting_cutoff, delivery_cutoff, now_ms])?;
        tx.commit()?;
        Ok(count)
    }
}

const CACHED_READERS: usize = 8;
/// How many reads may wait for a reader at once. More would only wait to be refused.
pub(crate) const QUEUED_READS: usize = 32;
/// How long a read waits for a reader before it is refused.
pub(crate) const READ_WAIT: Duration = Duration::from_secs(1);

pub(crate) struct Reader<'a> {
    db: Option<Connection>,
    pool: &'a Mutex<Vec<Connection>>,
}

impl std::ops::Deref for Reader<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.db.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for Reader<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.db.as_mut().unwrap()
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        let mut pool = self.pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_autocommit() && pool.len() < CACHED_READERS {
            pool.push(self.db.take().unwrap());
        }
    }
}

// A read-only connection cannot checkpoint, so it needs no `wal_autocheckpoint`.
fn open_reader(file: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(100))?;
    let _ = db.pragma_update(None, "cache_size", -8_000);
    Ok(db)
}

pub(crate) fn connection(path: &Path) -> rusqlite::Result<Connection> {
    connect(path, Duration::from_secs(3))
}

pub(crate) fn connect(path: &Path, wait: Duration) -> rusqlite::Result<Connection> {
    writer_connection(path, |db| db.busy_timeout(wait))
}

// Dedicated blocking writers in different agent processes can wake in lockstep
// with SQLite's fixed busy_timeout schedule. Replace that handler (including
// during setup) with at most 64 sleeps of 1..96 ms, under 6 s total per lock.
// SQLite retries the lock itself, never a transaction body or commit.
pub(crate) fn queued_writer(path: &Path) -> rusqlite::Result<Connection> {
    writer_connection(path, |db| db.busy_handler(Some(writer_backoff)))
}

const PUBLISH_ARTIFACT_RETRY_BUDGET: Duration = Duration::from_secs(20);

pub(crate) fn is_busy_or_locked(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// Returns `true` for genuine transient SQLite contention/locking errors that should be
/// retried or spooled rather than dropped. Never classifies `SQLITE_ABORT`, `SQLITE_READONLY`,
/// or constraint/trigger failures as transient.
pub(crate) fn is_transient_sqlite_error(err: &rusqlite::Error) -> bool {
    if is_busy_or_locked(err) {
        return true;
    }
    let Some(sqlite) = err.sqlite_error() else {
        return false;
    };
    // Lock-contention extended SQLITE_IOERR_* codes and SQLITE_PROTOCOL (15):
    // SQLITE_IOERR_UNLOCK (2058), SQLITE_IOERR_RDLOCK (2314), SQLITE_IOERR_BLOCKED (2826),
    // SQLITE_IOERR_CHECKRESERVEDLOCK (3594), SQLITE_IOERR_LOCK (3850), SQLITE_IOERR_SHMLOCK (5130).
    matches!(
        sqlite.extended_code,
        15 | 2058 | 2314 | 2826 | 3594 | 3850 | 5130
    )
}

pub(crate) fn run_queued_write_with_budget<T>(
    path: &Path,
    budget: Duration,
    mut op: impl FnMut(&mut Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let deadline = std::time::Instant::now() + budget;
    let mut attempt: u32 = 0;
    loop {
        let mut db = match queued_writer(path) {
            Ok(db) => db,
            Err(err) if is_busy_or_locked(&err) && std::time::Instant::now() < deadline => {
                attempt = attempt.saturating_add(1);
                let sleep_ms = (50 * u64::from(attempt)).min(250);
                std::thread::sleep(Duration::from_millis(sleep_ms));
                continue;
            }
            Err(err) => return Err(err),
        };
        match op(&mut db) {
            Ok(val) => return Ok(val),
            Err(err) if is_busy_or_locked(&err) && std::time::Instant::now() < deadline => {
                attempt = attempt.saturating_add(1);
                let sleep_ms = (50 * u64::from(attempt)).min(250);
                std::thread::sleep(Duration::from_millis(sleep_ms));
                continue;
            }
            Err(err) => return Err(err),
        }
    }
}

fn writer_backoff(attempt: i32) -> bool {
    use std::hash::{BuildHasher, RandomState};
    if !(0..64).contains(&attempt) {
        return false;
    }
    let base = 1_u64 << attempt.min(6);
    let jitter = RandomState::new().hash_one(attempt) % (base / 2 + 1);
    std::thread::sleep(Duration::from_millis(base + jitter));
    true
}

fn writer_connection(
    path: &Path,
    configure: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    configure(&db)?;
    db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
    leave_checkpoints_to_the_server(&db)?;
    Ok(db)
}

/// For every connection that writes to the workspace journal, also the short-lived ones of agent hooks: a commit that
/// checkpoints can take longer than a hook may run. The last connection to close still copies the log.
/// SQLite reuses a log it has copied but never shrinks the file, so one busy hour kept hundreds of megabytes: the
/// commit that starts the log over also cuts it back to `WAL_KEEP_BYTES`.
pub(crate) fn leave_checkpoints_to_the_server(db: &Connection) -> rusqlite::Result<()> {
    db.pragma_update(None, "wal_autocheckpoint", 0)?;
    db.pragma_update(None, "journal_size_limit", WAL_KEEP_BYTES)
}

/// How much of a log that was copied back stays on the disk to be written again.
const WAL_KEEP_BYTES: i64 = 64 << 20;

/// Used on blocking workers so maintenance cannot hold the browser's database mutex
/// while SQLite waits on another process. The next poll can pick up deferred work.
pub(crate) struct BackgroundJournal {
    db: Option<Connection>,
    history: History,
}

impl BackgroundJournal {
    pub fn new(history: History) -> Self {
        Self { db: None, history }
    }

    pub fn db(&mut self) -> Result<Option<&mut Connection>, StoreError> {
        if self.db.is_none() {
            self.db = defer_if_busy(connect(self.history.file(), Duration::from_millis(200)))?;
        }
        Ok(self.db.as_mut())
    }
}

pub(crate) fn defer_if_busy<T>(result: rusqlite::Result<T>) -> Result<Option<T>, StoreError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn background_write(db: &mut Connection) -> Result<Option<Transaction<'_>>, StoreError> {
    defer_if_busy(db.transaction_with_behavior(TransactionBehavior::Immediate))
}

pub(crate) fn migrations() -> &'static [&'static str] {
    &[
        include_str!("migrate-replies.sql"),
        include_str!("migrate-files.sql"),
        include_str!("migrate-groups.sql"),
        include_str!("migrate-routines.sql"),
        include_str!("migrate-approvals.sql"),
        include_str!("migrate-codex.sql"),
        include_str!("migrate-skills.sql"),
        include_str!("migrate-group-members.sql"),
        include_str!("migrate-profiles.sql"),
        include_str!("migrate-runtimes.sql"),
        include_str!("migrate-profile-instructions.sql"),
        include_str!("migrate-group-files.sql"),
        include_str!("migrate-group-questions.sql"),
        include_str!("migrate-group-forms.sql"),
        include_str!("migrate-pages.sql"),
        include_str!("migrate-page-tasks.sql"),
        include_str!("migrate-attention.sql"),
        include_str!("migrate-result-folders.sql"),
        include_str!("migrate-profile-copies.sql"),
        include_str!("migrate-roster-sections.sql"),
        include_str!("migrate-profile-avatars.sql"),
        include_str!("migrate-grok-import.sql"),
        include_str!("migrate-grok-routine-drafts.sql"),
        include_str!("migrate-reactions.sql"),
        include_str!("migrate-direct-replies.sql"),
        include_str!("migrate-direct-threads.sql"),
        include_str!("migrate-thread-answers.sql"),
        include_str!("migrate-activity.sql"),
        include_str!("migrate-activity-notices.sql"),
        include_str!("migrate-routine-outcomes.sql"),
        include_str!("migrate-routine-webhooks.sql"),
        include_str!("migrate-grok-files.sql"),
        include_str!("migrate-group-drafts.sql"),
        include_str!("migrate-webhook-review.sql"),
        include_str!("migrate-vault.sql"),
        include_str!("migrate-page-revisions.sql"),
        include_str!("migrate-library-pins.sql"),
        include_str!("migrate-direct-task-files.sql"),
        include_str!("migrate-skill-proposals.sql"),
        include_str!("migrate-routine-proposals.sql"),
        include_str!("migrate-memory-proposals.sql"),
        include_str!("migrate-email-drafts.sql"),
        include_str!("migrate-group-handoffs.sql"),
        include_str!("migrate-approval-rules.sql"),
        include_str!("migrate-grok-skill-drafts.sql"),
        include_str!("migrate-page-sharing.sql"),
        include_str!("migrate-helpers.sql"),
        include_str!("migrate-projects.sql"),
        include_str!("migrate-warm-launches.sql"),
        include_str!("migrate-bots.sql"),
        include_str!("migrate-vault-requests.sql"),
        include_str!("migrate-parks.sql"),
        include_str!("migrate-jobs.sql"),
        include_str!("migrate-job-delivery.sql"),
        include_str!("migrate-fleet-policy.sql"),
        include_str!("migrate-worker-hosts.sql"),
        include_str!("migrate-job-reviews.sql"),
        include_str!("migrate-workload-grants.sql"),
        include_str!("migrate-outbound-drafts.sql"),
        include_str!("migrate-outbound-receipts.sql"),
        include_str!("migrate-completion-backoff.sql"),
        include_str!("migrate-person-profile.sql"),
        include_str!("migrate-routine-rezone.sql"),
        include_str!("migrate-bot-agent-settings.sql"),
        include_str!("migrate-routine-transfers.sql"),
        include_str!("migrate-launch-review.sql"),
        include_str!("migrate-message-delivery.sql"),
        include_str!("migrate-codex-effective.sql"),
        include_str!("migrate-checkin-control.sql"),
        include_str!("migrate-helper-followups.sql"),
        include_str!("migrate-command-reviewer.sql"),
        include_str!("migrate-session-usage.sql"),
        include_str!("migrate-codex-session-model.sql"),
        include_str!("migrate-ci-review.sql"),
        include_str!("migrate-project-command-rules.sql"),
        include_str!("migrate-command-rule-expiry.sql"),
        include_str!("migrate-named-reviewer.sql"),
        include_str!("migrate-tool-review.sql"),
        include_str!("migrate-codex-children.sql"),
        include_str!("migrate-claude-children.sql"),
        include_str!("migrate-opencode-children.sql"),
        include_str!("migrate-gemini-children.sql"),
        include_str!("migrate-opencode-spend.sql"),
        include_str!("migrate-document-review.sql"),
        include_str!("migrate-ci-push.sql"),
        include_str!("migrate-routine-pages.sql"),
        include_str!("migrate-bot-final-status.sql"),
        include_str!("migrate-auto-default.sql"),
        include_str!("migrate-bot-goals.sql"),
        include_str!("migrate-autonomy.sql"),
        include_str!("migrate-bot-goals-budget.sql"),
        include_str!("migrate-multi-bot-goals.sql"),
        include_str!("migrate-triggers.sql"),
        include_str!("migrate-bot-missions.sql"),
        include_str!("migrate-codex-quota.sql"),
        include_str!("migrate-trigger-sources.sql"),
        include_str!("migrate-bot-sleep.sql"),
        include_str!("migrate-bot-fyi-events.sql"),
        include_str!("migrate-fleet-reliability.sql"),
        include_str!("migrate-outbox-busy.sql"),
        include_str!("migrate-handoff-turn-receipts.sql"),
        include_str!("migrate-fleet-stalls.sql"),
        include_str!("migrate-browser-box-cleanup.sql"),
        include_str!("migrate-fleet-notes.sql"),
        include_str!("migrate-outbox-deferred.sql"),
        include_str!("migrate-tell-groups.sql"),
        include_str!("migrate-quota-fallback.sql"),
        include_str!("migrate-bot-revision.sql"),
        include_str!("migrate-app-layout.sql"),
        include_str!("migrate-retire-gemini.sql"),
        include_str!("migrate-card-defaults.sql"),
        include_str!("migrate-trigger-batches.sql"),
        include_str!("migrate-session-metrics.sql"),
        include_str!("migrate-card-life.sql"),
        include_str!("migrate-helper-worktrees.sql"),
        include_str!("migrate-codejob-windows.sql"),
        include_str!("migrate-project-notes.sql"),
        include_str!("migrate-project-identities.sql"),
        include_str!("migrate-person-queue.sql"),
        include_str!("migrate-reply-to.sql"),
        include_str!("migrate-disable-card-defaults.sql"),
        include_str!("migrate-project-notes-phase1.sql"),
        include_str!("migrate-project-notes-phase2.sql"),
        include_str!("migrate-bot-todos.sql"),
        include_str!("migrate-helper-review-kind.sql"),
        include_str!("migrate-note-chunk-trim.sql"),
        include_str!("migrate-card-life-drafts.sql"),
        include_str!("migrate-browser-chrome-cleanup.sql"),
        include_str!("migrate-note-archive-purge.sql"),
        include_str!("migrate-helper-chain-review.sql"),
        include_str!("migrate-context-rotation.sql"),
        include_str!("migrate-note-events.sql"),
        include_str!("migrate-gmail-integration.sql"),
        include_str!("migrate-gdrive-integration.sql"),
        include_str!("migrate-gcal-integration.sql"),
        include_str!("migrate-whatsapp-integration.sql"),
        include_str!("migrate-helper-review-choice.sql"),
        include_str!("migrate-ai-accounts.sql"),
        include_str!("migrate-bot-permissions.sql"),
        include_str!("migrate-playbooks.sql"),
        include_str!("migrate-circuit-breaker.sql"),
        include_str!("migrate-circuit-breaker-incremental.sql"),
        include_str!("migrate-note-revision-supersession.sql"),
        include_str!("migrate-person-queue-claim-time.sql"),
        include_str!("migrate-bot-todo-waterfalls.sql"),
        include_str!("migrate-client-message-id.sql"),
        include_str!("migrate-retry-not-sent.sql"),
        include_str!("migrate-person-queue-triage.sql"),
        include_str!("migrate-bot-person-messages.sql"),
        include_str!("migrate-browser-box-handoff.sql"),
        include_str!("migrate-person-effects.sql"),
        include_str!("migrate-vault-grants.sql"),
        include_str!("migrate-bot-todo-nudges.sql"),
        include_str!("migrate-vault-wakes.sql"),
        include_str!("migrate-project-transports.sql"),
        include_str!("migrate-mission-hybrid.sql"),
        include_str!("migrate-whatsapp-direct-drafts.sql"),
        include_str!("migrate-mission-no-pause.sql"),
        include_str!("migrate-gmail-draft-only.sql"),
        include_str!("migrate-bot-todos-external.sql"),
        include_str!("migrate-telegram-integration.sql"),
        include_str!("migrate-line-integration.sql"),
        include_str!("migrate-wechat-integration.sql"),
        include_str!("migrate-mission-gaps.sql"),
        include_str!("migrate-whatsapp-direct-send.sql"),
        include_str!("migrate-sibling-outcome-coalescing.sql"),
        include_str!("migrate-warm-launches-pending-index.sql"),
        include_str!("migrate-email-drafts-send.sql"),
        include_str!("migrate-note-events-telemetry.sql"),
        include_str!("migrate-note-fts-polish-frontmatter.sql"),
        include_str!("migrate-dispatch-telemetry.sql"),
        include_str!("migrate-bot-episodic-memory.sql"),
        include_str!("migrate-messenger-integration.sql"),
        include_str!("migrate-codex-reasoning-effort.sql"),
        include_str!("migrate-bot-episode-search-events.sql"),
        include_str!("migrate-email-drafts-from.sql"),
        include_str!("migrate-gmail-drafts.sql"),
        include_str!("migrate-whatsapp-media.sql"),
        include_str!("migrate-vault-cards.sql"),
        include_str!("migrate-whatsapp-bot-accounts.sql"),
        include_str!("migrate-email-drafts-saved.sql"),
        include_str!("migrate-github-integration.sql"),
        include_str!("migrate-mission-outbox-indexes.sql"),
    ]
}

pub(crate) fn migrate(
    db: &Connection,
    server_zone: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    const FLEET_STALLS_VERSION: usize = 102;
    let scripts = migrations();
    let mut version: usize = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    // The unpublished Browser Box draft used version 102 for its cleanup table.
    // A copy opened by the integration projection may already report 103.
    if matches!(version, 102 | 103)
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                           WHERE type='table' AND name='browser_box_cleanup')
                AND NOT EXISTS(SELECT 1 FROM sqlite_schema
                               WHERE name IN ('bot_stall_conditions', 'bot_goal_waits',
                                              'bot_warning_notices', 'bot_context_rotations',
                                              'antigravity_terminals'))",
            [],
            |row| row.get::<_, bool>(0),
        )?
    {
        db.execute_batch(scripts[FLEET_STALLS_VERSION - 1])?;
        version = FLEET_STALLS_VERSION;
    }
    // Each script runs once, in order, by the version it declares (`migrations_are_numbered_one_to_latest` keeps
    // that list whole).
    if version > latest_version() {
        return Err("This workspace database was created by a newer version.".into());
    }
    for script in scripts {
        let target = declared_version(script).ok_or("A migration does not declare its version.")?;
        if target <= version {
            continue;
        }
        if target == 62 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(script)?;
            crate::person_profile::migrate(&tx, server_zone)?;
            tx.commit()?;
        } else if target == 120 {
            let has_reply_to: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('journal') WHERE name = 'reply_to_id')",
                [],
                |row| row.get(0),
            )?;
            let has_task_origin: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('journal') WHERE name = 'task_origin')",
                [],
                |row| row.get(0),
            )?;
            if has_reply_to || has_task_origin {
                let mut sql = String::from("BEGIN IMMEDIATE;\n");
                if !has_reply_to {
                    sql.push_str("ALTER TABLE journal ADD COLUMN reply_to_id INTEGER REFERENCES journal(id);\n");
                }
                if !has_task_origin {
                    sql.push_str("ALTER TABLE journal ADD COLUMN task_origin TEXT;\n");
                }
                sql.push_str(
                    "CREATE INDEX IF NOT EXISTS journal_reply_to ON journal(reply_to_id, id) WHERE reply_to_id IS NOT NULL;
                     CREATE TABLE IF NOT EXISTS journal_reply_links (
                       reply_id INTEGER NOT NULL REFERENCES journal(id) ON DELETE CASCADE,
                       task_id INTEGER NOT NULL REFERENCES journal(id) ON DELETE CASCADE,
                       PRIMARY KEY (reply_id, task_id)
                     );
                     CREATE INDEX IF NOT EXISTS journal_reply_links_by_task ON journal_reply_links(task_id, reply_id);
                     CREATE TABLE IF NOT EXISTS session_active_task (
                       launch_key TEXT PRIMARY KEY,
                       task_id INTEGER NOT NULL REFERENCES journal(id) ON DELETE CASCADE,
                       is_user INTEGER NOT NULL CHECK (is_user IN (0, 1)),
                       dispatched_ms INTEGER NOT NULL
                     );
                     PRAGMA user_version = 120;
                     COMMIT;",
                );
                db.execute_batch(&sql)?;
            } else {
                db.execute_batch(script)?;
            }
        } else if target == 122 {
            let has_archived_ms: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('note_revisions') WHERE name = 'archived_ms')",
                [],
                |row| row.get(0),
            )?;
            if has_archived_ms {
                let idempotent = script.replace("ALTER TABLE note_revisions ADD COLUMN archived_ms INTEGER;\n", "");
                db.execute_batch(&idempotent)?;
            } else {
                db.execute_batch(script)?;
            }
        } else if target == 123 {
            let has_auto_approve: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('projects') WHERE name = 'auto_approve_trusted_bots')",
                [],
                |row| row.get(0),
            )?;
            if has_auto_approve {
                let idempotent = script.replace(
                    "ALTER TABLE projects ADD COLUMN auto_approve_trusted_bots INTEGER NOT NULL DEFAULT 0 CHECK (auto_approve_trusted_bots IN (0, 1));\n",
                    "",
                );
                db.execute_batch(&idempotent)?;
            } else {
                db.execute_batch(script)?;
            }
        } else if target == 125 {
            let has_is_review: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('helpers') WHERE name = 'is_review')",
                [],
                |row| row.get(0),
            )?;
            if has_is_review {
                let idempotent = script.replace(
                    "ALTER TABLE helpers ADD COLUMN is_review INTEGER NOT NULL DEFAULT 0 CHECK (is_review IN (0, 1));\n",
                    "",
                );
                db.execute_batch(&idempotent)?;
            } else {
                db.execute_batch(script)?;
            }
        } else if target == 126 {
            let has_chunk_table: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'note_chunk_vectors')",
                [],
                |row| row.get(0),
            )?;
            let mut touched = false;
            if has_chunk_table {
                let compacted = crate::project_notes::compact_legacy_f32_vectors(db)?;
                let trimmed = db.execute(
                    "UPDATE note_chunk_vectors SET text = '' WHERE text <> ''",
                    [],
                )?;
                touched = trimmed > 0 || compacted > 0;
            }
            // Commit user_version = 126 only after the data rewrite has succeeded.
            db.execute_batch(script)?;
            if touched {
                let _ = db.execute_batch("VACUUM;");
            }
        } else if target == 127 {
            let has_kind: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('bot_cards') WHERE name = 'kind')",
                [],
                |row| row.get(0),
            )?;
            if has_kind {
                db.execute_batch("PRAGMA user_version = 127;")?;
            } else {
                db.execute_batch(script)?;
            }
        } else if target == 130 {
            let has_chain_review_base: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('helpers') WHERE name = 'chain_review_base')",
                [],
                |row| row.get(0),
            )?;
            if has_chain_review_base {
                let idempotent = script.replace("ALTER TABLE helpers ADD COLUMN chain_review_base TEXT;\n", "");
                db.execute_batch(&idempotent)?;
            } else {
                db.execute_batch(script)?;
            }
        } else if target == 131 {
            let has_context_rotation_tokens: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('bot_agent_settings') WHERE name = 'context_rotation_tokens')",
                [],
                |row| row.get(0),
            )?;
            if has_context_rotation_tokens {
                db.execute_batch("PRAGMA user_version = 131;")?;
            } else {
                db.execute_batch(script)?;
            }
        } else if matches!(target, 137 | 138) {
            // The FIFO migration can reset user_version without removing newer schema.
            let sql = if target == 137 {
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('bot_agent_settings') WHERE name='helper_review_model')"
            } else {
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='ai_accounts')"
            };
            let already_applied: bool = db.query_row(sql, [], |row| row.get(0))?;
            if already_applied {
                db.pragma_update(None, "user_version", target)?;
            } else {
                db.execute_batch(script)?;
            }
        } else if matches!(target, 139 | 140 | 148 | 149 | 151 | 169 | 174 | 176 | 178 | 179 | 180) {
            // A historical migration may be replayed and reset user_version while keeping newer columns.
            let mut sql = String::new();
            for line in script.lines() {
                if let Some((table, definition)) = line.strip_prefix("ALTER TABLE ")
                    .and_then(|line| line.split_once(" ADD COLUMN "))
                {
                    let column = definition.split_whitespace().next().ok_or("Missing migration column name.")?;
                    let exists = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
                        params![table, column], |row| row.get::<_, bool>(0),
                    )?;
                    if exists { continue; }
                }
                sql.push_str(line);
                sql.push('\n');
            }
            db.execute_batch(&sql)?;
        } else if target == 142 {
            let has_recent_hops: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('bot_work_breaker') WHERE name = 'recent_hops_json')",
                [],
                |row| row.get(0),
            )?;
            if has_recent_hops {
                // The column, pair ledger and backfill were committed together.
                db.pragma_update(None, "user_version", 142)?;
            } else {
                db.execute_batch(script)?;
            }
        } else if target == 181 {
            // It rebuilds the table, so a replay would lose the columns it added.
            let has_gmail_draft: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('email_drafts') WHERE name = 'gmail_draft_id')",
                [],
                |row| row.get(0),
            )?;
            if has_gmail_draft {
                db.pragma_update(None, "user_version", target)?;
            } else {
                db.execute_batch(script)?;
            }
        } else {
            db.execute_batch(script)?;
        }
        version = target;
    }
    crate::project_notes::prepare_search(db)?;
    // Upgrade the original v151 view atomically, retaining its boundary rows.
    let metadata = db.unchecked_transaction()?;
    let old_view: bool = metadata.query_row(
        "SELECT (count(*)>0 AND count(*) FILTER (WHERE name='captured_ns')=0)
             OR EXISTS(SELECT 1 FROM sqlite_schema WHERE type='view' AND name='helper_replies'
                 AND instr(sql,'Claude Code error')=0)
         FROM pragma_table_info('helper_replies')",
        [], |row| row.get(0),
    )?;
    if old_view {
        metadata.execute_batch("DROP VIEW helper_replies")?;
    }
    metadata.execute_batch(include_str!("history/reply-boundaries.sql"))?;
    // Keep the journal layout readable by the previous release on rollback.
    metadata.execute_batch(include_str!("migrate-dispatch-attempts.sql"))?;
    crate::dispatch::structured::allow_claude_stream(&metadata)?;
    metadata.execute_batch(include_str!("migrate-helper-in-review-cleanup.sql"))?;
    metadata.execute_batch(include_str!("migrate-bot-todo-waits.sql"))?;
    metadata.execute_batch(include_str!("migrate-bot-todo-questions.sql"))?;
    metadata.execute_batch(include_str!("migrate-bot-board.sql"))?;
    metadata.execute_batch(include_str!("migrate-turn-steps.sql"))?;
    metadata.execute_batch(include_str!("migrate-dialogs.sql"))?;
    metadata.execute_batch(include_str!("migrate-trigger-refusals.sql"))?;
    metadata.execute_batch(include_str!("migrate-quiet-turns.sql"))?;
    metadata.execute_batch(include_str!("migrate-text-questions.sql"))?;
    metadata.execute_batch(include_str!("migrate-background-commands.sql"))?;
    let summarised: bool = metadata.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('background_commands') WHERE name = 'summary')",
        [], |row| row.get(0),
    )?;
    if !summarised {
        metadata.execute_batch("ALTER TABLE background_commands ADD COLUMN summary TEXT")?;
    }
    metadata.execute_batch(include_str!("migrate-bot-board-inbound.sql"))?;
    metadata.execute_batch(include_str!("migrate-card-fallback.sql"))?;
    // Added after the table's first release, which ignores them after a rollback.
    // `route`: jarvis_first or fallback. `gate_until_ms`: the person does not see the card before this, unless
    // `gate_ended` says how that ended: answered, escalated, expired or person. `class`: routine, unclear, team_send or
    // person. `matched`: the word that decided it, and where it stands. `team`: the member's key.
    for (column, kind) in [
        ("route", "TEXT"),
        ("gate_until_ms", "INTEGER"),
        ("gate_ended", "TEXT"),
        ("class", "TEXT"),
        ("matched", "TEXT"),
        ("team", "TEXT"),
        ("rules_version", "INTEGER"),
    ] {
        let there: bool = metadata.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('bot_card_fallbacks') WHERE name = ?1)",
            [column], |row| row.get(0),
        )?;
        if !there {
            metadata.execute_batch(&format!("ALTER TABLE bot_card_fallbacks ADD COLUMN {column} {kind}"))?;
        }
    }
    metadata.execute_batch(
        "CREATE INDEX IF NOT EXISTS bot_card_fallbacks_gated ON bot_card_fallbacks (gate_until_ms)
             WHERE gate_ended IS NULL AND gate_until_ms IS NOT NULL",
    )?;
    metadata.commit()?;
    db.execute_batch(include_str!("history/task-status.sql"))?;
    crate::helpers::prepare_routes(db)?;
    // Idempotent burst membership schema and hot-path indexes.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS quota_replays (
             outbox INTEGER PRIMARY KEY REFERENCES bot_outbox(id) ON DELETE CASCADE,
             original_task INTEGER NOT NULL REFERENCES journal(id) ON DELETE CASCADE
         );
         CREATE TABLE IF NOT EXISTS person_turn_members (
             task INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
             lead INTEGER NOT NULL REFERENCES journal(id) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS person_turn_members_by_lead ON person_turn_members(lead);
         CREATE TABLE IF NOT EXISTS user_link_repairs (
             reply INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE
         );
         CREATE TRIGGER IF NOT EXISTS repair_receipt_link AFTER INSERT ON task_reply_receipts
         BEGIN
             INSERT OR IGNORE INTO user_link_repairs VALUES(NEW.reply);
         END;
         CREATE TRIGGER IF NOT EXISTS repair_turn_links AFTER INSERT ON person_turn_members
         BEGIN
             INSERT OR IGNORE INTO user_link_repairs
             SELECT reply_id FROM journal_reply_links WHERE task_id IN
                 (SELECT task FROM person_turn_members WHERE lead=NEW.lead);
         END;
         CREATE INDEX IF NOT EXISTS helper_followups_by_bot ON helper_followups(bot, launch);
         CREATE INDEX IF NOT EXISTS journal_nudge_tasks ON journal(core_id,address,created_ms,id)
             WHERE kind='task' AND task_origin='user' AND state IN ('sent','unconfirmed') AND in_reply_to IS NULL;
         CREATE INDEX IF NOT EXISTS bot_outbox_uncertain ON bot_outbox(state,id) WHERE delivery_receipt='uncertain';
         CREATE INDEX IF NOT EXISTS bot_history_by_journal ON bot_history(journal) WHERE journal IS NOT NULL;
         CREATE TRIGGER IF NOT EXISTS person_turn_reply_observed AFTER INSERT ON task_reply_receipts
         BEGIN
             UPDATE journal SET state='sent' WHERE state='start_not_observed'
                 AND id IN (SELECT task FROM person_turn_members WHERE lead=NEW.task);
         END;
         CREATE INDEX IF NOT EXISTS journal_launch_by_agent ON journal(agent, id DESC) WHERE launch_key IS NOT NULL;
         CREATE INDEX IF NOT EXISTS journal_parent_bot ON journal(parent_bot_id, id) WHERE parent_bot_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS journal_parent_bot_agent ON journal(parent_bot_id, agent, id) WHERE parent_bot_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS journal_session_artifacts ON journal(core_id, address, created_ms, id) WHERE kind IN ('artifact', 'page');
         CREATE INDEX IF NOT EXISTS journal_pending_by_profile ON journal(profile_id, core_id) WHERE state = 'pending';
         CREATE INDEX IF NOT EXISTS bot_history_unread ON bot_history(bot, id) WHERE unread = 1;
         CREATE INDEX IF NOT EXISTS bot_history_by_message ON bot_history(message) WHERE message IS NOT NULL;
         CREATE INDEX IF NOT EXISTS bot_outbox_by_message ON bot_outbox(message, id) WHERE message IS NOT NULL;",
    )?;
    db.execute_batch(POLL_INDEXES)?;
    db.execute_batch(crate::episodic_memory::INDEXES)?;
    crate::episodic_memory::add_tables_and_columns(&db)?;
    Ok(())
}

/// Indexes for queries the server repeats every few seconds. Without them each round read tens of megabytes.
/// Created at every start and not by a numbered migration, so an older server can still open the database.
/// `INDEXED BY` names `bot_outbox_unanswered_checkins`, `journal_launch_times`, `journal_reply_launches`,
/// `journal_launch_sessions`, `journal_session_task_times` and `journal_usage_by_agent`: keep those names.
const POLL_INDEXES: &str =
    "CREATE INDEX IF NOT EXISTS bot_outbox_unanswered_checkins ON bot_outbox(id) WHERE cause='checkin' AND outcome IS NULL;
     CREATE INDEX IF NOT EXISTS bot_messages_by_sender ON bot_messages(sender, sent_ms);
     CREATE INDEX IF NOT EXISTS bot_messages_by_receiver ON bot_messages(receiver, sent_ms);
     CREATE INDEX IF NOT EXISTS journal_launch_times ON journal(id, state, at_ms, launch_key) WHERE launch_key IS NOT NULL;
     CREATE INDEX IF NOT EXISTS journal_reply_launches ON journal(id, reply_for) WHERE kind='reply';
     CREATE INDEX IF NOT EXISTS trigger_events_urgent ON trigger_events(created_ms)
         WHERE lower(severity) IN ('urgent', 'critical', 'high', 'p0', 'p1');
     CREATE INDEX IF NOT EXISTS journal_launch_sessions ON journal(agent, at_ms, core_id, address, created_ms)
         WHERE launch_key IS NOT NULL AND kind='task';
     CREATE INDEX IF NOT EXISTS journal_session_task_times ON journal(core_id, address, created_ms, at_ms)
         WHERE kind='task' AND state!='not_sent';
     CREATE INDEX IF NOT EXISTS journal_usage_by_agent ON journal(agent, id) WHERE session_usage IS NOT NULL;
     CREATE INDEX IF NOT EXISTS bot_checkins_by_bot ON bot_checkins(bot, last_fired_ms);
     CREATE INDEX IF NOT EXISTS bot_outbox_checkins ON bot_outbox(checkin, created_ms) WHERE cause='checkin';
     CREATE INDEX IF NOT EXISTS bot_goal_subtasks_by_state ON bot_goal_subtasks(state, id);
     CREATE INDEX IF NOT EXISTS bot_messages_open_by_receiver ON bot_messages(receiver, id) WHERE state='open';
     CREATE INDEX IF NOT EXISTS bot_messages_active_by_receiver ON bot_messages(receiver, id)
         WHERE state IN ('open', 'accepted');
     CREATE INDEX IF NOT EXISTS bot_todos_helper_launch_status ON bot_todos(helper_launch, status) WHERE helper_launch IS NOT NULL;
     CREATE INDEX IF NOT EXISTS bot_todos_helper_active ON bot_todos(status, id)
         WHERE source='helper' AND status IN ('in_review', 'in_progress');
     CREATE INDEX IF NOT EXISTS bot_todos_helper_launch_open ON bot_todos(helper_launch)
         WHERE helper_launch IS NOT NULL AND status IN ('queued', 'in_progress');
     CREATE INDEX IF NOT EXISTS helper_followups_active_by_launch ON helper_followups(launch, task DESC)
         WHERE cancelled = 0;
     CREATE INDEX IF NOT EXISTS trigger_events_dispatched ON trigger_events(trigger_id, id)
         WHERE state='dispatched';
     CREATE INDEX IF NOT EXISTS journal_tasks_by_time ON journal(at_ms, id)
         WHERE kind='task' AND state!='not_sent';
     CREATE INDEX IF NOT EXISTS journal_tasks_by_time_session ON journal(at_ms, core_id, address, created_ms, id, state)
         WHERE kind='task' AND state!='not_sent';
     CREATE INDEX IF NOT EXISTS journal_session_launches ON journal(core_id, address, created_ms, id)
         WHERE launch_key IS NOT NULL;
     CREATE INDEX IF NOT EXISTS journal_agent_launches ON journal(agent, launch_key, core_id, address, created_ms, id)
         WHERE launch_key IS NOT NULL;
     CREATE INDEX IF NOT EXISTS journal_replies_by_launch ON journal(reply_for, id, detail)
         WHERE kind='reply' AND detail IS NOT 'quota_choice';
     CREATE INDEX IF NOT EXISTS journal_task_states ON journal(id, state)
         WHERE state IN ('sent', 'not_sent');
     CREATE INDEX IF NOT EXISTS journal_agent_activity_time ON journal(agent, at_ms, id, kind, detail)
         WHERE kind IN ('task', 'reply') AND detail IS NOT 'quota_choice';
     CREATE INDEX IF NOT EXISTS bot_outbox_typed_by_bot ON bot_outbox(bot, typed_ms, task)
         WHERE state='typed' AND task IS NOT NULL;
     CREATE INDEX IF NOT EXISTS bot_todos_unsent_person ON bot_todos(id)
         WHERE status='in_progress' AND source='bot' AND external_ref IS NOT NULL;
     CREATE INDEX IF NOT EXISTS bot_todos_failed_helpers ON bot_todos(id, updated_ms)
         WHERE source='helper' AND status='failed';";

/// The `user_version` a migration script ends with.
pub(crate) fn declared_version(script: &str) -> Option<usize> {
    let at = script.rfind("PRAGMA user_version")? + "PRAGMA user_version".len();
    let rest = script[at..].trim_start().strip_prefix('=')?.trim_start();
    rest[..rest.find(|c: char| !c.is_ascii_digit())?].parse().ok()
}

/// The version a database has once every migration ran.
pub(crate) fn latest_version() -> usize {
    migrations().iter().filter_map(|script| declared_version(script)).max().unwrap_or(0)
}

/// Publish at most one answer for the issued follow-up, using the session's launch identity.
pub fn publish_thread_answer(
    path: &Path,
    launch: &str,
    token: &str,
    text: &str,
) -> Result<bool, StoreError> {
    let db = connection(path)?;
    let at = now();
    let saved: Option<(i64, i64)> = db.query_row(
        "INSERT INTO journal
            (reply_for,core_id,address,created_ms,agent,kind,state,text,detail,at_ms,in_reply_to,reply_excerpt,answers_task)
         SELECT launch.launch_key,task.core_id,task.address,task.created_ms,task.agent,
                'reply','received',?3,'Agent',?4,task.in_reply_to,task.reply_excerpt,task.id
         FROM journal task JOIN journal launch ON launch.launch_key=?1
            AND launch.core_id=task.core_id AND launch.address=task.address AND launch.created_ms=task.created_ms
         WHERE task.thread_reply_token=?2 AND task.kind='task' AND task.in_reply_to IS NOT NULL
            AND task.state IN ('pending','sent','start_not_observed','unconfirmed')
         ON CONFLICT(answers_task) WHERE answers_task IS NOT NULL DO NOTHING
         RETURNING id,answers_task",
        params![launch, token, text, at],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    if let Some((id, task)) = saved {
        let _ = record_reply_boundary_on(&db, id, task);
        let _ = clear_active_task_up_to_on(&db, launch, task);
        crate::bots::circuit_breaker::threaded_reply(&db, launch, task, at, id, text);
        let _ = crate::episodic_memory::ingest::ingest_journal_reply_by_id(&db, id);
        crate::live_reply::notify_reply(path, launch);
        crate::bots::desk::kick();
    }
    Ok(saved.is_some())
}

/// Called by a local agent hook, which can publish while the browser service is down.
pub fn publish_reply(
    path: &Path,
    launch_key: &str,
    source: &str,
    text: &str,
    event_key: Option<&str>,
) -> Result<bool, StoreError> {
    // A keyed Codex event can survive a longer writer stall outside the
    // journal. Unkeyed hooks cannot be retried safely, so keep their full wait.
    let durable = event_key.filter(|key| source == "Codex" && key.starts_with("codex:"));
    // Serialize keyed hooks from capture through commit or durable fallback.
    // Charge time behind another publisher to the same SQLite wait budget.
    let started = std::time::Instant::now();
    let _publication = durable.map(|_| pending_replies::publication_lock(path)).transpose()?;
    if let Some(event) = durable
        && pending_replies::exists(path, launch_key, event)
    {
        return Ok(true);
    }
    // Take one WAL snapshot before waiting for a writer. Both immediate
    // publication and deferred replay must use the same original target.
    let captured = if let Some(event) = durable {
        let Some(data) = pending_replies::capture(path, launch_key, event, text)? else {
            return Ok(false);
        };
        Some(data)
    } else {
        None
    };
    let wait = match durable {
        Some(_) => Duration::from_secs(4).saturating_sub(started.elapsed()),
        None => Duration::from_secs(u64::from(crate::agent::REPLY_HOOK_SECONDS).saturating_sub(10)),
    };
    // Directory enumeration, JSON decoding and quarantine can block on I/O
    // or a directory lock. Never do them while holding the WAL writer.
    let older = match &captured {
        Some(data) => pending_replies::before(path, data)?,
        None => Vec::new(),
    };
    let mut db = match connect(path, wait) {
        Ok(db) => db,
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) && captured.is_some() => {
            return pending_replies::persist(path, captured.unwrap());
        }
        Err(e) => return Err(e.into()),
    };
    let snapshot = if captured.is_none() {
        capture_hook_snapshot(&db, launch_key, source, text, event_key)
    } else {
        None
    };
    let tx = match db.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(tx) => tx,
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) && captured.is_some() => {
            return pending_replies::persist(path, captured.unwrap());
        }
        Err(e) => return Err(e.into()),
    };
    let mut evidence = Vec::new();
    let mut replayed = Vec::with_capacity(older.len());
    for (at, record, data) in older {
        let (saved, patch) = pending_replies::publish(&tx, data)?;
        evidence.extend(patch);
        if !saved {
            return Err(StoreError);
        }
        replayed.push((at, record));
    }
    let (saved, patch) = match captured {
        Some(data) => pending_replies::publish(&tx, data)?,
        None => publish_hook_reply_on(&tx, launch_key, source, text, event_key, snapshot)?,
    };
    evidence.extend(patch);
    commit_hook_reply(tx, path, launch_key, evidence)?;
    for (at, record) in replayed {
        pending_replies::finish(&record, at);
    }
    if saved {
        crate::live_reply::notify_reply(path, launch_key);
        crate::bots::desk::kick();
    }
    Ok(saved)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyPublishOutcome {
    Saved,
    LaunchNotFound,
    TransientError,
    PermanentError,
}

pub(crate) fn clean_reply_text(text: &str) -> &str {
    parse_reply_to_tag(text).1
}

/// Hook-side reply publish with caller-controlled busy wait and transient/permanent
/// error classification so Stop hooks can fall back to durable local spooling before
/// hitting their execution timeout.
///
/// `publish_hook_reply_on` resolves `ON CONFLICT(reply_for, event_key) DO NOTHING` replays
/// against the existing journal row and returns `saved = true`, so retrying an already-committed
/// `event_key` returns `ReplyPublishOutcome::Saved` (never `LaunchNotFound`).
pub(crate) fn publish_claude_hook_reply(
    path: &Path,
    launch_key: &str,
    source: &str,
    text: &str,
    event_key: Option<&str>,
    wait: Duration,
) -> ReplyPublishOutcome {
    let result = (|| -> rusqlite::Result<bool> {
        let mut db = connect(path, wait)?;
        let snapshot = capture_hook_snapshot(&db, launch_key, source, text, event_key);
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (saved, patch) =
            publish_hook_reply_on(&tx, launch_key, source, text, event_key, snapshot)?;
        if !saved {
            drop(tx);
            return Ok(false);
        }
        commit_hook_reply(tx, path, launch_key, patch)?;
        Ok(true)
    })();
    match result {
        Ok(true) => {
            crate::live_reply::notify_reply(path, launch_key);
            crate::bots::desk::kick();
            ReplyPublishOutcome::Saved
        }
        Ok(false) => ReplyPublishOutcome::LaunchNotFound,
        Err(err) => {
            eprintln!("SwarmHub storage error: {:?}", err.sqlite_error());
            if is_transient_sqlite_error(&err) {
                ReplyPublishOutcome::TransientError
            } else {
                ReplyPublishOutcome::PermanentError
            }
        }
    }
}

impl History {
    /// Persists a spooled Claude Code reply through the daemon's serialized writer.
    /// Idempotent across repeated drains (`event_key` replays return `Saved`, never
    /// `LaunchNotFound`) and deduplicates against replies already recovered by
    /// `claude_missed::recover` for the same turn without swallowing legitimately repeated
    /// replies (e.g. `"Done."`) for a newer task.
    pub(crate) fn publish_spooled_reply(
        &self,
        launch_key: &str,
        source: &str,
        text: &str,
        event_key: &str,
        at_ms: i64,
    ) -> ReplyPublishOutcome {
        let Ok(mut db) = self.db() else {
            return ReplyPublishOutcome::TransientError;
        };
        let path = self.file();
        let result = (|| -> rusqlite::Result<bool> {
            let snapshot = capture_hook_snapshot(&db, launch_key, source, text, Some(event_key));
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (explicit_ids, clean_text) = parse_reply_to_tag(text);
            let recovered_dup: Option<(
                i64,
                Option<i64>,
                Option<i64>,
                String,
                Option<String>,
                Option<i64>,
            )> = tx
                .query_row(
                    "SELECT r.id,
                            b.after_id,
                            coalesce(
                                r.reply_to_id,
                                (SELECT MAX(rl.task_id) FROM journal_reply_links rl WHERE rl.reply_id = r.id)
                            ),
                            r.core_id,
                            r.address,
                            r.created_ms
                     FROM journal r
                     LEFT JOIN journal_reply_boundaries b ON b.reply_id = r.id
                     WHERE r.reply_for = ?1
                       AND r.kind = 'reply'
                       AND r.event_key LIKE 'claude-recovered:%'
                       AND trim(r.text) = trim(?2)
                       AND r.at_ms >= ?3 - 60000
                     ORDER BY r.id DESC LIMIT 1",
                    params![launch_key, clean_text, at_ms],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((
                existing_id,
                existing_after_id,
                recovered_task_id,
                core_id,
                address,
                created_ms,
            )) = recovered_dup
            {
                let same_turn = if !explicit_ids.is_empty() {
                    let mut matched = false;
                    for &tid in &explicit_ids {
                        if recovered_task_id == Some(tid)
                            || tx.query_row(
                                "SELECT EXISTS(SELECT 1 FROM journal_reply_links WHERE reply_id = ?1 AND task_id = ?2)",
                                params![existing_id, tid],
                                |row| row.get::<_, bool>(0),
                            )?
                        {
                            matched = true;
                            break;
                        }
                    }
                    matched
                } else {
                    let bound = recovered_task_id.unwrap_or(0);
                    let newer_active: bool = tx.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM session_active_task a
                             JOIN journal t ON t.id = a.task_id
                             WHERE a.launch_key = ?1
                               AND a.task_id > ?2
                               AND t.at_ms <= ?3
                         )",
                        params![launch_key, bound, at_ms],
                        |row| row.get(0),
                    )?;
                    let newer_unanswered: bool = if newer_active {
                        true
                    } else if let (Some(addr), Some(created)) = (address.as_deref(), created_ms) {
                        tx.query_row(
                            "SELECT EXISTS(
                                 SELECT 1 FROM journal t
                                 WHERE t.core_id = ?1
                                   AND t.address = ?2
                                   AND t.created_ms = ?3
                                   AND t.kind = 'task'
                                   AND t.state != 'not_sent'
                                   AND coalesce(t.detail, '') != 'steer'
                                   AND coalesce(t.task_origin, 'user') = 'user'
                                   AND t.id > ?4
                                   AND t.at_ms <= ?5
                                   AND NOT EXISTS (SELECT 1 FROM task_reply_receipts tr WHERE tr.task = t.id)
                                   AND NOT EXISTS (SELECT 1 FROM journal_reply_links rl WHERE rl.task_id = t.id)
                                   AND NOT EXISTS (SELECT 1 FROM journal rr WHERE rr.answers_task = t.id)
                             )",
                            params![core_id, addr, created, bound, at_ms],
                            |row| row.get(0),
                        )?
                    } else {
                        false
                    };
                    !newer_unanswered
                };
                if same_turn {
                    if !is_non_turn_reply_detail(Some(source)) {
                        let clear_bound = existing_after_id
                            .map_or(existing_id, |after_id| existing_id.min(after_id));
                        clear_active_task_up_to_on(&tx, launch_key, clear_bound)?;
                        if !clean_text.trim().is_empty()
                            && !matches!(
                                source,
                                crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE
                            )
                        {
                            clear_steer_task_status_up_to_on(
                                &tx,
                                &core_id,
                                address.as_deref(),
                                created_ms,
                                clear_bound,
                            )?;
                        }
                    }
                    tx.commit()?;
                    return Ok(true);
                }
            }
            let (saved, patch) =
                publish_hook_reply_on(&tx, launch_key, source, text, Some(event_key), snapshot)?;
            if !saved {
                drop(tx);
                return Ok(false);
            }
            commit_hook_reply(tx, path, launch_key, patch)?;
            Ok(true)
        })();
        drop(db);
        match result {
            Ok(true) => {
                crate::live_reply::notify_reply(path, launch_key);
                crate::bots::desk::kick();
                ReplyPublishOutcome::Saved
            }
            Ok(false) => ReplyPublishOutcome::LaunchNotFound,
            Err(err) => {
                eprintln!("SwarmHub storage error: {:?}", err.sqlite_error());
                if is_transient_sqlite_error(&err) {
                    ReplyPublishOutcome::TransientError
                } else {
                    ReplyPublishOutcome::PermanentError
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnansweredQuestion {
    pub id: i64,
    pub excerpt: String,
}

/// A chat row that says why a Claude turn failed. It is no answer of the bot, and nobody who waits for one gets it.
pub(crate) const CLAUDE_ERROR_DETAIL: &str = "Claude Code error";

pub(crate) const NON_TURN_REPLY_DETAILS: &[&str] = &[
    "fast_desk",
    "quota_choice",
    "whatsapp_draft",
    "telegram_draft",
    "line_draft",
    "wechat_draft",
    "messenger_draft",
    "github_draft",
    "Email draft",
    "Memory suggestion",
    "Routine proposal",
    "Skill proposal",
    CLAUDE_ERROR_DETAIL,
];

pub(crate) fn is_non_turn_reply_detail(detail: Option<&str>) -> bool {
    detail.is_some_and(|d| NON_TURN_REPLY_DETAILS.contains(&d))
}

pub(crate) fn record_reply_boundary_on(
    db: &Connection,
    reply_id: i64,
    after_id: i64,
) -> rusqlite::Result<usize> {
    if after_id >= reply_id {
        return Ok(0);
    }
    db.execute(
        "INSERT OR IGNORE INTO journal_reply_boundaries(reply_id, after_id) VALUES (?1, ?2)",
        params![reply_id, after_id],
    )
}

pub(crate) fn clear_active_task_up_to_on(
    db: &Connection,
    launch_key: &str,
    max_task_id: i64,
) -> rusqlite::Result<usize> {
    db.execute(
        "DELETE FROM session_active_task WHERE launch_key = ?1 AND task_id <= ?2",
        params![launch_key, max_task_id],
    )
}

/// Retires accepted mid-turn steer status rows (`task_status.state = 'steer_accepted'`)
/// for the same session (`core_id`, `address`, `created_ms`) up to `max_task_id` when a
/// non-empty, real turn reply is published. Intentionally does NOT write
/// `journal_reply_links` or `task_reply_receipts`.
pub(crate) fn clear_steer_task_status_up_to_on(
    db: &Connection,
    core_id: &str,
    address: Option<&str>,
    created_ms: Option<i64>,
    max_task_id: i64,
) -> rusqlite::Result<usize> {
    let (Some(address), Some(created_ms)) = (address, created_ms) else {
        return Ok(0);
    };
    db.execute(
        "DELETE FROM task_status
         WHERE state = 'steer_accepted'
           AND task <= ?4
           AND EXISTS (
               SELECT 1 FROM journal j
               WHERE j.id = task_status.task
                 AND j.kind = 'task'
                 AND j.detail = 'steer'
                 AND j.core_id = ?1
                 AND j.address = ?2
                 AND j.created_ms = ?3
           )",
        params![core_id, address, created_ms, max_task_id],
    )
}

pub(crate) const DROP_STALE_ACTIVE_TASKS: &str =
    "DELETE FROM session_active_task
         WHERE EXISTS (
             SELECT 1 FROM journal r
             WHERE r.reply_for = session_active_task.launch_key
               AND r.kind = 'reply'
               AND r.state = 'received'
               AND r.id > session_active_task.task_id
               AND (r.answers_task IS NULL OR r.answers_task >= session_active_task.task_id)
               AND coalesce(r.detail, '') NOT IN (
                   'fast_desk', 'quota_choice',
                   'whatsapp_draft', 'telegram_draft', 'line_draft', 'wechat_draft', 'messenger_draft', 'github_draft',
                   'Email draft', 'Memory suggestion', 'Routine proposal', 'Skill proposal', 'Claude Code error'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM journal_reply_boundaries b
                   WHERE b.reply_id = r.id AND b.after_id < session_active_task.task_id
               )
         )
         OR EXISTS (
             SELECT 1 FROM journal t
             WHERE t.id = session_active_task.task_id AND t.state = 'not_sent'
         )
         OR EXISTS (
             SELECT 1 FROM journal l
             CROSS JOIN bots b ON b.removed_ms IS NULL AND b.agent_name = l.agent
             CROSS JOIN journal nl ON nl.launch_key = b.noted_launch
             WHERE l.launch_key = session_active_task.launch_key
               AND b.noted_launch != session_active_task.launch_key
               AND +nl.id > l.id
         )";

/// Clears `session_active_task` rows that are provably stale from durable journal state:
/// 1. A non-synthetic reply (`kind='reply'`, `state='received'`, `id > task_id`) already exists
///    for `launch_key` (excluding delayed captured/salvaged replies whose boundary predates
///    `task_id` and threaded replies whose `answers_task` predates `task_id`).
/// 2. The pointed-to task was never sent (`state='not_sent'`).
/// 3. The launch has already been superseded by a newer `bots.noted_launch` for the same bot.
// SQLite has no statistics for `journal` and takes any index on `kind`, `core_id` or `id` for selective, although
// one value can match every row. `CROSS JOIN` fixes the join order; `+column` keeps a term from choosing an index.
pub(crate) fn reconcile_stale_active_tasks(db: &Connection) -> rusqlite::Result<usize> {
    db.execute(
        DROP_STALE_ACTIVE_TASKS,
        [],
    )
}

pub(crate) fn set_active_task_on(
    db: &Connection,
    launch_key: &str,
    task_id: i64,
    is_user: bool,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO session_active_task (launch_key, task_id, is_user, dispatched_ms)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(launch_key) DO UPDATE SET
           task_id = excluded.task_id,
           is_user = excluded.is_user,
           dispatched_ms = excluded.dispatched_ms",
        params![launch_key, task_id, i64::from(is_user), now()],
    )?;
    Ok(())
}

/// Truncates `text` to at most `max_chars` characters, collapsing whitespace/control characters
/// into single spaces and appending `…` if truncated.
pub(crate) fn preview_excerpt(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    let mut count = 0usize;
    let mut truncated = false;
    for ch in text.trim().chars() {
        let normalized = if ch.is_control() || ch.is_whitespace() { ' ' } else { ch };
        if normalized == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(normalized);
        count += 1;
    }
    if truncated {
        out = out.trim_end().to_owned();
        out.push('…');
    }
    out
}

/// Parses an optional leading `[reply-to:100]` or `[reply-to:100,101]` tag from `text`.
/// Returns `(parsed_ids, stripped_text)`. If no valid leading tag is present, returns `(Vec::new(), text)`.
pub(crate) fn parse_reply_to_tag(text: &str) -> (Vec<i64>, &str) {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix("[reply-to:") else {
        return (Vec::new(), text);
    };
    let Some(close) = rest.find(']') else {
        return (Vec::new(), text);
    };
    let inside = &rest[..close];
    let mut ids = Vec::new();
    for part in inside.split(',') {
        let part = part.trim();
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return (Vec::new(), text);
        }
        let Ok(id) = part.parse::<i64>() else {
            return (Vec::new(), text);
        };
        if id <= 0 {
            return (Vec::new(), text);
        }
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return (Vec::new(), text);
    }
    let after = &rest[close + 1..];
    let stripped = after.trim_start_matches([' ', '\t', '\r', '\n']);
    (ids, stripped)
}

/// Returns unanswered user questions in the session identified by `launch_key`, oldest first.
pub(crate) fn unanswered_user_questions(
    db: &Connection,
    launch_key: &str,
) -> rusqlite::Result<Vec<UnansweredQuestion>> {
    let mut stmt = db.prepare_cached(
        "SELECT t.id, t.text
         FROM journal l
         JOIN journal t
           ON t.core_id = l.core_id AND t.address = l.address AND t.created_ms = l.created_ms
         WHERE l.launch_key = ?1
           AND t.kind = 'task'
           AND t.task_origin = 'user'
           AND t.state IN ('sent', 'unconfirmed')
           AND t.in_reply_to IS NULL
           AND NOT EXISTS (SELECT 1 FROM journal_reply_links rl WHERE rl.task_id = t.id)
           -- Its own delivery still brings it to the bot: a reminder would be a second copy.
           AND NOT EXISTS (SELECT 1 FROM person_pending p WHERE p.task = t.id AND p.state IN ('pending', 'delivering'))
         ORDER BY t.id ASC",
    )?;
    stmt.query_map([launch_key], |row| {
        let id: i64 = row.get(0)?;
        let text: String = row.get(1)?;
        Ok(UnansweredQuestion {
            id,
            excerpt: preview_excerpt(&text, 80),
        })
    })?
    .collect()
}

pub(crate) fn link_reply_to_task(db: &Connection, reply_id: i64, task_id: i64) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO journal_reply_links (reply_id, task_id)
         SELECT ?1, ?2 UNION ALL
         SELECT ?1, task FROM person_turn_members
         WHERE lead=(SELECT lead FROM person_turn_members WHERE task=?2)",
        params![reply_id, task_id],
    )?;
    db.execute(
        "UPDATE journal SET state='sent' WHERE state='start_not_observed'
         AND id IN (SELECT l.task_id FROM journal_reply_links l
                    JOIN person_turn_members m ON m.task=l.task_id WHERE l.reply_id=?1)",
        [reply_id],
    )?;
    Ok(())
}

fn explicit_reply_tasks(
    db: &Connection,
    launch_key: &str,
    reply_id: i64,
    core_id: &str,
    address: Option<&str>,
    created_ms: Option<i64>,
    explicit_ids: &[i64],
) -> rusqlite::Result<Vec<i64>> {
    let mut valid = Vec::new();
    for &task_id in explicit_ids {
        if task_id >= reply_id {
            continue;
        }
        let matches_session: bool = match (address, created_ms) {
            (Some(addr), Some(created)) => db.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM journal
                     WHERE id = ?1 AND kind = 'task' AND id < ?2
                       AND core_id = ?3 AND address = ?4 AND created_ms = ?5
                 )",
                params![task_id, reply_id, core_id, addr, created],
                |row| row.get(0),
            )?,
            _ => db.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM journal
                     WHERE id = ?1 AND kind = 'task' AND id < ?2 AND launch_key = ?3
                 )",
                params![task_id, reply_id, launch_key],
                |row| row.get(0),
            )?,
        };
        if matches_session {
            valid.push(task_id);
        }
    }
    Ok(valid)
}

/// Resolve only the exact system dispatch carried by this launch. Keep the
/// dispatch ID through Codex WAL capture and recheck the binding at commit.
fn quota_replay_original(db: &Connection, key: &str, task: i64) -> rusqlite::Result<Option<i64>> {
    db.prepare_cached(
        "SELECT u.id FROM bot_outbox o JOIN quota_replays q ON q.outbox=o.id
         JOIN journal u ON u.id=q.original_task JOIN journal t ON t.id=o.task
         JOIN journal l ON l.launch_key=?1
         WHERE o.task=?2 AND o.state IN ('typing','typed') AND o.cause='notice'
           AND t.kind='task' AND t.task_origin='system' AND t.state!='not_sent'
           AND (t.launch_key=?1 OR (t.launch_key IS NULL AND t.core_id=l.core_id
                AND t.address=l.address AND t.created_ms=l.created_ms))
           AND t.id>coalesce((SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='floor:'||?1),0)
           AND EXISTS(SELECT 1 FROM bots b WHERE b.id=o.bot AND b.removed_ms IS NULL
               AND (l.parent_bot_id=b.id OR (l.parent_bot_id IS NULL AND b.agent_name=l.agent)))
           AND NOT EXISTS(SELECT 1 FROM helpers WHERE launch=l.id)
           AND u.kind='task' AND u.task_origin='user' AND u.state!='not_sent' AND u.detail IS NOT 'quota_choice'
           AND NOT EXISTS(SELECT 1 FROM person_pending WHERE task=u.id AND state!='delivered')
           AND NOT EXISTS(SELECT 1 FROM journal_reply_links WHERE task_id=u.id)
           AND NOT EXISTS(SELECT 1 FROM task_reply_receipts WHERE task=u.id)",
    )?.query_row(params![key, task], |row| row.get(0)).optional()
}

fn stamp_reply_links(
    db: &Connection,
    launch_key: &str,
    reply_id: i64,
    core_id: &str,
    address: Option<&str>,
    created_ms: Option<i64>,
    explicit_ids: &[i64],
    links: ReplyLinks,
    final_answer: bool,
) -> rusqlite::Result<()> {
    let live = matches!(links, ReplyLinks::Live);
    let mut tasks = match links {
        ReplyLinks::Live => explicit_reply_tasks(db, launch_key, reply_id, core_id, address, created_ms, explicit_ids)?,
        ReplyLinks::Captured { tasks, after, captured_ns } => {
            db.execute(
                "INSERT INTO journal_reply_boundaries(reply_id,after_id) VALUES(?1,?2)",
                params![reply_id, after],
            )?;
            if let Some(ns) = captured_ns {
                db.execute(
                    "INSERT INTO journal_reply_captures(reply_id,captured_ns) VALUES(?1,?2)",
                    params![reply_id, ns],
                )?;
            }
            // The queue is outside the database. Recheck ownership in this
            // transaction without ever resolving a replacement active task.
            let mut owned = db.prepare_cached(
                "SELECT 1 FROM journal WHERE id=?1 AND id<=?2 AND kind='task'
                 AND state!='not_sent' AND core_id=?3 AND
                 (launch_key=?4 OR (launch_key IS NULL AND address=?5 AND created_ms=?6))",
            )?;
            let mut valid = Vec::new();
            for task in tasks {
                if owned.exists(params![task, after, core_id, launch_key, address, created_ms])? {
                    valid.push(task);
                }
            }
            valid
        }
        #[cfg(test)]
        ReplyLinks::Interim => return Ok(()),
    };
    if tasks.is_empty() && live {
        tasks.extend(implicit_reply_task(db, launch_key, reply_id, core_id, address, created_ms)?);
    }
    if let [dispatch] = tasks.as_mut_slice()
        && let Some(original) = quota_replay_original(db, launch_key, *dispatch)?
    {
        // An explicit tag alone must not revive an old system dispatch.
        if !final_answer || (!explicit_ids.is_empty() && !explicit_ids.contains(dispatch)
            && !explicit_ids.contains(&original))
            || (explicit_ids.contains(dispatch) && !db.prepare_cached(
                "SELECT 1 FROM session_active_task WHERE launch_key=?1 AND task_id=?2",
            )?.exists(params![launch_key, *dispatch])?)
        {
            return Ok(());
        }
        // Receipts are one-to-one. The answered task is the original user
        // message, while reply_for remains the fallback launch.
        db.execute(
            "INSERT INTO task_reply_receipts(task,reply) VALUES(?1,?2)",
            params![original, reply_id],
        )?;
        *dispatch = original;
    } else {
        // Never fall through and stamp an unresolved task_origin='system'
        // dispatch (e.g. a captured or explicitly tagged quota replay whose
        // binding became invalid before commit).
        let mut is_system = db.prepare_cached(
            "SELECT 1 FROM journal WHERE id=?1 AND task_origin='system'",
        )?;
        let mut kept = Vec::with_capacity(tasks.len());
        for task in tasks {
            if !is_system.exists([task])? {
                kept.push(task);
            }
        }
        tasks = kept;
    }
    if let Some(&first) = tasks.first() {
        db.execute(
            "UPDATE journal SET reply_to_id = ?1 WHERE id = ?2",
            params![first, reply_id],
        )?;
        if final_answer {
            db.execute(
                "INSERT OR IGNORE INTO task_reply_receipts(task, reply)
                 SELECT id, ?2 FROM journal
                 WHERE id = ?1 AND kind = 'task' AND (task_origin = 'user' OR ?3)",
                params![first, reply_id, is_summary_chunk(db, first)?],
            )?;
        }
        for task in tasks {
            link_reply_to_task(db, reply_id, task)?;
        }
    }
    Ok(())
}

enum ReplyLinks {
    Live,
    #[cfg(test)]
    Interim,
    Captured { tasks: Vec<i64>, after: i64, captured_ns: Option<i64> },
}

/// A message the app sent to a handover summarizer. The app waits for the answer to exactly this one.
fn is_summary_chunk(db: &Connection, task: i64) -> rusqlite::Result<bool> {
    let agent: Option<String> = db
        .query_row(
            "SELECT agent FROM journal
             WHERE id = ?1 AND kind = 'task' AND task_origin IS NULL AND state != 'not_sent'",
            [task],
            |row| row.get(0),
        )
        .optional()?;
    Ok(agent.is_some_and(|agent| is_handoff_summarizer(&agent)))
}

fn implicit_reply_task(
    db: &Connection,
    launch_key: &str,
    reply_id: i64,
    core_id: &str,
    address: Option<&str>,
    created_ms: Option<i64>,
) -> rusqlite::Result<Option<i64>> {
    // Tier 2: session_active_task lookup for launch_key.
    let active: Option<(i64, i64)> = db
        .query_row(
            "SELECT task_id, is_user FROM session_active_task WHERE launch_key = ?1",
            [launch_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((task_id, is_user)) = active {
        if is_user == 1 && task_id < reply_id {
            let valid_task: bool = db.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM journal
                     WHERE id = ?1 AND kind = 'task' AND state != 'not_sent'
                 )",
                [task_id],
                |row| row.get(0),
            )?;
            if valid_task {
                return Ok(Some(task_id));
            }
        }
        if is_user == 0 && task_id < reply_id && quota_replay_original(db, launch_key, task_id)?.is_some() {
            return Ok(Some(task_id));
        }
        if is_user == 0 && task_id < reply_id && is_summary_chunk(db, task_id)? {
            return Ok(Some(task_id));
        }
        // When is_user == 0 (helper wakeup / desk task), intentionally leave reply_to_id = NULL
        // and do NOT fall through to Tier 3 so a helper wakeup never consumes an unanswered user question.
        return Ok(None);
    }

    // Tier 3: Restart / post-completion fallback (only when session_active_task has no row).
    // Stamp latest delivered non-steer task in the session ONLY if it is a user task
    // (or pre-migration non-outbox task). Never let a mid-turn `detail='steer'` row
    // hide the active user task or hijack a subsequent turn whose queued task has a lower id.
    if let (Some(addr), Some(created)) = (address, created_ms) {
        let latest_non_steer: Option<(i64, Option<String>, bool, bool)> = db
            .query_row(
                "SELECT t.id, t.task_origin,
                        EXISTS(SELECT 1 FROM bot_outbox o WHERE o.task = t.id),
                        EXISTS(SELECT 1 FROM task_reply_receipts tr WHERE tr.task = t.id)
                          OR EXISTS(
                              SELECT 1 FROM journal_reply_links rl
                              JOIN journal r ON r.id = rl.reply_id
                              WHERE rl.task_id = t.id
                                AND r.kind = 'reply' AND r.state = 'received'
                                AND trim(coalesce(r.text, '')) != ''
                                AND r.detail IN ('Codex', 'Claude Code', 'Antigravity CLI', 'OpenCode', 'Agent', 'Gemini CLI')
                          )
                 FROM journal t
                 WHERE t.core_id = ?1 AND t.address = ?2 AND t.created_ms = ?3
                   AND t.kind = 'task' AND t.state != 'not_sent' AND t.id < ?4
                   AND t.detail IS NOT 'fast_desk_direct'
                   AND t.detail IS NOT 'fast_desk_action'
                   AND t.detail IS NOT 'steer'
                   AND NOT EXISTS (SELECT 1 FROM person_pending p WHERE p.task=t.id AND p.state!='delivered')
                   AND t.id NOT IN (SELECT launch FROM warm_launches WHERE first_task_ms IS NULL)
                 ORDER BY t.id DESC LIMIT 1",
                params![core_id, addr, created, reply_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let latest_non_steer_id = latest_non_steer.as_ref().map(|(id, _, _, _)| *id).unwrap_or(0);
        let latest_steer: Option<(i64, bool)> = db
            .query_row(
                "SELECT t.id,
                        NOT EXISTS (SELECT 1 FROM journal_reply_links rl WHERE rl.task_id = t.id)
                          AND NOT EXISTS (SELECT 1 FROM task_reply_receipts tr WHERE tr.task = t.id)
                          AND NOT EXISTS (
                              SELECT 1 FROM journal r
                              WHERE r.reply_for = ?6
                                AND r.kind = 'reply' AND r.state = 'received'
                                AND r.id > t.id AND r.id < ?5
                                AND coalesce(r.detail, '') NOT IN (
                                    'fast_desk', 'quota_choice',
                                    'whatsapp_draft', 'telegram_draft', 'line_draft', 'wechat_draft', 'messenger_draft', 'github_draft',
                                    'Email draft', 'Memory suggestion', 'Routine proposal', 'Skill proposal', 'Claude Code error'
                                )
                          )
                 FROM journal t
                 WHERE t.core_id = ?1 AND t.address = ?2 AND t.created_ms = ?3
                   AND t.kind = 'task' AND t.state != 'not_sent'
                   AND t.detail = 'steer'
                   AND t.id > ?4 AND t.id < ?5
                   AND NOT EXISTS (SELECT 1 FROM person_pending p WHERE p.task=t.id AND p.state!='delivered')
                 ORDER BY t.id DESC LIMIT 1",
                params![core_id, addr, created, latest_non_steer_id, reply_id, launch_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((task_id, origin, in_outbox, already_answered)) = latest_non_steer {
            let is_user = origin.as_deref() == Some("user")
                || (origin.is_none() && !in_outbox);
            if is_user {
                if already_answered || origin.is_none() {
                    if let Some((steer_id, steer_is_fresh)) = latest_steer {
                        return Ok(steer_is_fresh.then_some(steer_id));
                    }
                }
                return Ok(Some(task_id));
            }
            if let Some((steer_id, true)) = latest_steer {
                return Ok(Some(steer_id));
            }
            return Ok(None);
        }
        if let Some((steer_id, true)) = latest_steer {
            return Ok(Some(steer_id));
        }
    }
    Ok(None)
}

type ChainEvidence = (i64, crate::helpers::cli::ChainSnapshot);

// All events in a batch belong to one launch. Select after every boundary,
// receipt and usage update is visible, but before releasing the WAL writer.
pub(crate) fn commit_hook_reply(
    tx: rusqlite::Transaction<'_>,
    path: &Path,
    key: &str,
    evidence: impl IntoIterator<Item = ChainEvidence>,
) -> rusqlite::Result<()> {
    let file = evidence
        .into_iter()
        .find_map(|(id, snapshot)| crate::helpers::cli::bind_chain(&tx, path, key, id, snapshot));
    if let Err(error) = tx.commit() {
        if let Some(file) = file {
            file.remove();
        }
        return Err(error);
    }
    Ok(())
}

// Live hooks capture only in memory before BEGIN IMMEDIATE. A replay or a
// rejected final drops the snapshot without ever creating a review file.
pub(crate) fn capture_hook_snapshot(
    db: &Connection,
    key: &str,
    source: &str,
    text: &str,
    event: Option<&str>,
) -> Option<crate::helpers::cli::ChainSnapshot> {
    debug_assert!(db.is_autocommit());
    if matches!(source, crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE)
        || parse_reply_to_tag(text).1.trim().is_empty()
    {
        return None;
    }
    crate::helpers::cli::snapshot_chain(db, key, event)
}

pub(crate) fn publish_hook_reply_on(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    source: &str,
    text: &str,
    event: Option<&str>,
    snapshot: Option<crate::helpers::cli::ChainSnapshot>,
) -> rusqlite::Result<(bool, Option<ChainEvidence>)> {
    let (saved, inserted) =
        publish_reply_with_links(tx, key, source, text, event, ReplyLinks::Live)?;
    Ok((saved, inserted.zip(snapshot)))
}

pub(crate) fn publish_reply_on(
    db: &Connection,
    launch_key: &str,
    source: &str,
    text: &str,
    event_key: Option<&str>,
) -> Result<bool, StoreError> {
    Ok(publish_reply_with_links(db, launch_key, source, text, event_key, ReplyLinks::Live)?.0)
}

/// A delayed transcript reply must never answer a newer active task.
pub(crate) fn publish_recovered_hook_reply_on(
    db: &Connection,
    launch: &str,
    source: &str,
    text: &str,
    event: &str,
    task: i64,
    snapshot: Option<crate::helpers::cli::ChainSnapshot>,
) -> rusqlite::Result<(bool, Option<ChainEvidence>)> {
    let newer: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM journal t JOIN journal l ON l.launch_key=?1
         WHERE t.core_id=l.core_id AND t.address=l.address AND t.created_ms=l.created_ms
           AND t.kind='task' AND t.id>?2 AND t.state!='not_sent')",
        params![launch, task], |r| r.get(0),
    )?;
    let links = if newer {
        ReplyLinks::Captured { tasks: vec![task], after: task, captured_ns: None }
    } else {
        ReplyLinks::Live
    };
    let (saved, inserted) =
        publish_reply_with_links(db, launch, source, text, Some(event), links)?;
    let evidence = (!newer).then(|| inserted.zip(snapshot)).flatten();
    Ok((saved, evidence))
}

/// A delayed transcript reply must never answer a newer active task.
#[cfg(test)]
pub(crate) fn publish_recovered_reply_on(
    db: &Connection,
    launch: &str,
    source: &str,
    text: &str,
    event: &str,
    task: i64,
) -> rusqlite::Result<bool> {
    publish_recovered_hook_reply_on(db, launch, source, text, event, task, None)
        .map(|(saved, _)| saved)
}

/// An interim reply leaves the queued task awaiting the main bot's answer.
#[cfg(test)]
pub(crate) fn publish_interim_reply_on(
    db: &Connection,
    launch_key: &str,
    source: &str,
    text: &str,
    event_key: &str,
) -> Result<bool, StoreError> {
    Ok(publish_reply_with_links(
        db,
        launch_key,
        source,
        text,
        Some(event_key),
        ReplyLinks::Interim,
    )?
    .0)
}

fn publish_reply_with_links(
    db: &Connection,
    launch_key: &str,
    source: &str,
    text: &str,
    event_key: Option<&str>,
    links: ReplyLinks,
) -> rusqlite::Result<(bool, Option<i64>)> {
    let (explicit_ids, clean_text) = parse_reply_to_tag(text);
    let reply_at = now();
    let inserted: Option<(i64, String, Option<String>, Option<i64>)> = db
        .query_row(
            "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms, event_key)
             SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', ?2, ?3, ?4, ?5
             FROM journal WHERE launch_key = ?1
             ON CONFLICT(reply_for, event_key) WHERE event_key IS NOT NULL DO NOTHING
             RETURNING id, core_id, address, created_ms",
            params![launch_key, clean_text, source, reply_at, event_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    if let Some((reply_id, core_id, address, created_ms)) = inserted {
        let clear_bound = match &links {
            ReplyLinks::Live => reply_id,
            ReplyLinks::Captured { after, .. } => *after,
            #[cfg(test)]
            ReplyLinks::Interim => 0,
        };
        let stale = match &links {
            ReplyLinks::Captured { after, captured_ns, .. } => db.query_row(
                "SELECT EXISTS(SELECT 1 FROM journal WHERE kind='task' AND core_id=?1
                 AND address=?2 AND created_ms=?3 AND id>?4 AND state!='not_sent')
                 OR EXISTS(SELECT 1 FROM helper_replies WHERE reply_for=?5 AND id>?4
                     AND boundary=?4 AND captured_ns>coalesce(?6,0))",
                params![core_id, address, created_ms, after, launch_key, captured_ns],
                |row| row.get::<_, bool>(0),
            )?,
            _ => false,
        };
        #[cfg(test)]
        if matches!(links, ReplyLinks::Interim) {
            return Ok((true, None));
        }
        stamp_reply_links(
            db,
            launch_key,
            reply_id,
            &core_id,
            address.as_deref(),
            created_ms,
            &explicit_ids,
            links,
            !clean_text.trim().is_empty() && matches!(source,
                "Codex" | "Claude Code" | "Antigravity CLI" | "OpenCode" | "Agent" | crate::runtimes::GEMINI),
        )?;
        // Unconditionally clear any active task at or before this reply boundary so
        // no launch stays wedged after replying (even when answers_task/reply_to_id is NULL).
        if !is_non_turn_reply_detail(Some(source)) {
            clear_active_task_up_to_on(db, launch_key, clear_bound)?;
            if !clean_text.trim().is_empty()
                && !matches!(source, crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE)
            {
                clear_steer_task_status_up_to_on(
                    db,
                    &core_id,
                    address.as_deref(),
                    created_ms,
                    clear_bound,
                )?;
            }
        }
        if clean_text.trim().is_empty()
            || matches!(source, crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE)
        {
            return Ok((true, None));
        }
        // A delayed final may still be first in capture order for the original
        // assignment. Only the shared selector can accept its saved snapshot.
        if stale {
            return Ok((true, Some(reply_id)));
        }
        let _ = crate::bots::quiet_turns::settle(db, launch_key, reply_id, clean_text);
        // Salvage writes directly to the journal. Record positive evidence
        // for finish_state only when a final reply wins the launch race.
        let pending_review: Option<i64> = db.query_row(
            "SELECT j.id FROM journal j JOIN helpers h ON h.launch=j.id
             WHERE j.launch_key=?1 AND j.state='pending' AND h.is_review=1",
            [launch_key], |r| r.get(0),
        ).optional()?;
        if let Some(launch) = pending_review {
            db.execute(
                "INSERT OR IGNORE INTO review_reply_receipts(launch,reply_id) VALUES(?1,?2)",
                params![launch, reply_id],
            )?;
        }
        db.execute(
            "UPDATE journal SET state='sent' WHERE launch_key=?1 AND state='unconfirmed'
             AND address IS NOT NULL AND EXISTS (SELECT 1 FROM helpers WHERE launch=journal.id AND is_review=1)
             AND NOT EXISTS (SELECT 1 FROM journal t WHERE t.core_id=journal.core_id
                 AND t.address=journal.address AND t.created_ms=journal.created_ms
                 AND t.kind='task' AND t.id>journal.id AND t.state!='not_sent')",
            [launch_key],
        )?;
        let _ = crate::bots::todos::on_helper_replied(db, launch_key, clean_text, reply_at);
        let _ = crate::episodic_memory::ingest::ingest_journal_reply_by_id(db, reply_id);
        return Ok((true, Some(reply_id)));
    }
    let replay: Option<(i64, Option<i64>, String, Option<String>, Option<i64>)> = match event_key {
        Some(key) => db
            .query_row(
                "SELECT j.id, b.after_id, j.core_id, j.address, j.created_ms
                 FROM journal j
                 LEFT JOIN journal_reply_boundaries b ON b.reply_id = j.id
                 WHERE j.reply_for = ?1 AND j.event_key = ?2",
                params![launch_key, key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()?,
        None => None,
    };
    if let Some((existing_reply_id, existing_after_id, ref core_id, ref address, created_ms)) = replay
        && !is_non_turn_reply_detail(Some(source))
    {
        let bound = match links {
            ReplyLinks::Live => Some(existing_reply_id),
            ReplyLinks::Captured { after, .. } => Some(after),
            #[cfg(test)]
            ReplyLinks::Interim => None,
        }
        .map(|bound| existing_after_id.map_or(bound, |after_id| bound.min(after_id)));
        if let Some(bound) = bound {
            clear_active_task_up_to_on(db, launch_key, bound)?;
            if !clean_text.trim().is_empty()
                && !matches!(source, crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE)
            {
                clear_steer_task_status_up_to_on(
                    db,
                    core_id,
                    address.as_deref(),
                    created_ms,
                    bound,
                )?;
            }
        }
        if !clean_text.trim().is_empty()
            && !matches!(source, crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE)
        {
            // Idempotent via `source_journal_id` UNIQUE index; guarantees replies committed via
            // replay/dedup paths are never missed without double-ingesting.
            let _ = crate::episodic_memory::ingest::ingest_journal_reply_by_id(db, existing_reply_id);
        }
    }
    Ok((replay.is_some(), None))
}

pub fn publish_artifact(
    path: &Path,
    launch_key: &str,
    name: &str,
    data: &[u8],
) -> Result<Option<i64>, StoreError> {
    publish_artifact_with_budget(path, launch_key, name, data, PUBLISH_ARTIFACT_RETRY_BUDGET)
}

fn publish_artifact_with_budget(
    path: &Path,
    launch_key: &str,
    name: &str,
    data: &[u8],
    budget: Duration,
) -> Result<Option<i64>, StoreError> {
    let id = run_queued_write_with_budget(path, budget, |db| {
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let at = now();
        let id = transaction
            .query_row(
                "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                 SELECT launch_key, core_id, address, created_ms, agent, 'artifact', 'saved', '', ?2, ?3
                 FROM journal WHERE launch_key = ?1 RETURNING id",
                params![launch_key, name, at],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            transaction.execute(
                "INSERT INTO artifacts (id, data) VALUES (?1, ?2)",
                params![id, data],
            )?;
            crate::bots::circuit_breaker::saved_artifact(&transaction, id, at);
        }
        transaction.commit()?;
        Ok(id)
    })?;
    Ok(id)
}

fn item(row: &Row<'_>) -> rusqlite::Result<Item> {
    Ok(Item {
        id: row.get(0)?,
        kind: row.get(1)?,
        state: row.get(2)?,
        text: row.get(3)?,
        detail: row.get(4)?,
        at_ms: row.get(5)?,
        launch_instructions: row.get(6)?,
        page_id: row.get(7)?,
        page_revision: row.get(8)?,
        page_title: row.get(9)?,
        live_reply_id: row.get(10)?,
        codex_model: row.get(17)?,
        codex_rerouted: row.get(18)?,
        reaction: row.get(11)?,
        thread_session: None,
        reply_to: match row.get(12)? {
            Some(id) => Some(ReplyQuote {
                id,
                text: row.get(13)?,
            }),
            None => None,
        },
        followups: row.get(14)?,
        answer_to: match row.get(15)? {
            Some(id) => Some(ReplyQuote {
                id,
                text: row.get(16)?,
            }),
            None => None,
        },
        rendered: None,
        files: Vec::new(),
        skill_proposal: None,
        routine_proposal: None,
        memory_proposal: None,
        email_draft: None,
        reply_to_id: None,
        reply_to_excerpt: None,
        reply_to_ids: Vec::new(),
        answer_id: None,
        is_user_message: None,
        client_message_id: row.get(19)?,
        plan: None,
    })
}

fn populate_plans(db: &Connection, items: &mut [Item]) -> rusqlite::Result<()> {
    for item in items {
        item.plan = crate::turn_steps::of_row(db, item.id, &item.kind)?;
    }
    Ok(())
}

fn populate_reply_links(db: &Connection, items: &mut [Item]) -> rusqlite::Result<()> {
    let mut reply_lookup = db.prepare_cached(
        "SELECT j.reply_to_id, t.text
         FROM journal j
         LEFT JOIN journal t ON t.id = j.reply_to_id
         WHERE j.id = ?1",
    )?;
    let mut links_lookup = db.prepare_cached(
        "SELECT task_id FROM journal_reply_links WHERE reply_id = ?1 ORDER BY task_id ASC",
    )?;
    let mut task_origin_lookup = db.prepare_cached(
        "SELECT j.task_origin, EXISTS(SELECT 1 FROM bot_outbox o WHERE o.task = j.id)
         FROM journal j WHERE j.id = ?1",
    )?;
    let mut answer_lookup = db.prepare_cached(
        "SELECT min(reply_id) FROM journal_reply_links WHERE task_id = ?1",
    )?;
    for item in items.iter_mut() {
        if let Some(quote) = &item.reply_to {
            item.thread_session = db.query_row(
                "SELECT core_id,address,created_ms FROM journal WHERE id=?1 AND kind='reply' AND address IS NOT NULL",
                [quote.id], |r| Ok(serde_json::json!({
                    "core":r.get::<_,String>(0)?, "address":r.get::<_,String>(1)?, "created_ms":r.get::<_,i64>(2)?
                })),
            ).optional()?;
        }
        if item.kind == "reply" {
            if let Some((reply_to_id, task_text)) = reply_lookup
                .query_row([item.id], |row| {
                    Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .optional()?
                && let Some(rid) = reply_to_id
            {
                item.reply_to_id = Some(rid);
                item.reply_to_excerpt = task_text.map(|t| preview_excerpt(&t, 180));
            }
            let links: Vec<i64> = links_lookup
                .query_map([item.id], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            if links.len() > 1 {
                item.reply_to_ids = links;
            }
        } else if item.kind == "task" {
            if let Some((origin, in_outbox)) = task_origin_lookup
                .query_row([item.id], |row| {
                    Ok((row.get::<_, Option<String>>(0)?, row.get::<_, bool>(1)?))
                })
                .optional()?
            {
                let is_user = origin.as_deref() == Some("user")
                    || (origin.is_none() && !in_outbox);
                item.is_user_message = Some(is_user);
                if is_user {
                    item.answer_id = answer_lookup.query_row([item.id], |row| row.get(0))?;
                }
            }
        }
    }
    Ok(())
}

fn populate_task_files(db: &Connection, items: &mut [Item]) -> rusqlite::Result<()> {
    let mut lookup = db.prepare(
        "SELECT id,name,length(data) FROM direct_task_files WHERE task_id=?1 ORDER BY id",
    )?;
    for item in items.iter_mut().filter(|item| item.kind == "task") {
        item.files = lookup
            .query_map([item.id], |row| {
                Ok(TaskFile {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    bytes: row.get(2)?,
                })
            })?
            .collect::<Result<_, _>>()?;
    }
    Ok(())
}

fn populate_proposals(db: &Connection, items: &mut [Item]) -> rusqlite::Result<()> {
    for item in items {
        let (field, query) = match item.detail.as_deref() {
            Some("Skill proposal") => (
                &mut item.skill_proposal,
                "SELECT state FROM skill_proposals WHERE message=?1",
            ),
            Some("Routine proposal") => (
                &mut item.routine_proposal,
                "SELECT state FROM routine_proposals WHERE message=?1",
            ),
            Some("Memory suggestion") => (
                &mut item.memory_proposal,
                "SELECT state FROM memory_proposals WHERE message=?1",
            ),
            Some("Email draft") => (
                &mut item.email_draft,
                "SELECT state FROM email_drafts WHERE message=?1",
            ),
            _ => continue,
        };
        *field = db
            .prepare_cached(query)?
            .query_row([item.id], |row| row.get(0))
            .optional()?;
    }
    Ok(())
}

fn chronological_page(items: Vec<Item>) -> Page {
    chronological_page_with_limit(items, 30)
}

fn chronological_page_with_limit(mut items: Vec<Item>, limit: usize) -> Page {
    let before = if items.len() > limit {
        items.pop();
        items.last().map(|item| item.id)
    } else {
        None
    };
    items.reverse();
    Page {
        items,
        before,
        more: None,
    }
}

pub(crate) fn private_directory() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let directory = if let Some(value) = std::env::var_os("SWARMHUB_DATA_DIR") {
        PathBuf::from(value)
    } else if let Some(value) = std::env::var_os("XDG_STATE_HOME") {
        PathBuf::from(value).join("swarmhub-herdr")
    } else {
        PathBuf::from(std::env::var_os("HOME").ok_or("Set SWARMHUB_DATA_DIR or HOME.")?)
            .join(".local/state/swarmhub-herdr")
    };
    if !directory.is_absolute() {
        return Err("The workspace data directory must be an absolute path.".into());
    }
    Ok(directory)
}

fn private_file(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .mode(0o600)
        .read(true)
        .write(true)
        .open(path)?;
    if file.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(std::io::Error::other(
            "Workspace data files must be private (mode 0600).",
        ));
    }
    Ok(file)
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_final_review_reply_confirms_delivery_in_either_order() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let (_, parent) = history.start_launch("core", "parent", "Boot", None, "{}", "").unwrap().unwrap();
        for early in [false, true] {
            let (task, key) = history.start_launch("core", "review", "Review", None, "{}", "").unwrap().unwrap();
            let terminal: Terminal = serde_json::from_value(serde_json::json!({
                "address": format!("t{task}"), "created_ms": task, "state": "live"
            })).unwrap();
            {
                let db = history.db().unwrap();
                db.execute(
                    "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review)
                     VALUES(?1,?2,?3,'easy','code','default',1)",
                    params![task, parent, key],
                ).unwrap();
                publish_interim_reply_on(&db, &key, "fast_desk", "Working", "progress").unwrap();
                // Salvage inserts a synthetic journal row without publishing a final reply.
                db.execute(
                    "INSERT INTO journal(reply_for,core_id,agent,kind,state,text,detail,at_ms)
                     VALUES(?1,'core','review','reply','received','partial',?2,1)",
                    params![key, crate::helpers::STOPPED_SOURCE],
                ).unwrap();
                if early {
                    publish_reply_on(&db, &key, "Codex", "PASS", None).unwrap();
                }
            }
            let state = history.finish_state(task, State::Unconfirmed, None, Some(&terminal)).unwrap();
            if early {
                assert_eq!(state, "sent");
                continue;
            }
            assert_eq!(state, "unconfirmed");
            let db = history.db().unwrap();
            publish_interim_reply_on(&db, &key, "fast_desk", "Working", "more").unwrap();
            publish_reply_on(&db, &key, crate::helpers::CLOSED_SOURCE, "partial", None).unwrap();
            let state = || db.query_row("SELECT state FROM journal WHERE id=?1", [task],
                |r| r.get::<_, String>(0)).unwrap();
            assert_eq!(state(), "unconfirmed");
            publish_reply_on(&db, &key, "Codex", "PASS", None).unwrap();
            assert_eq!(state(), "sent");
        }
    }

    #[test]
    fn hook_waits_for_busy_writer_and_saves_one_linked_reply() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let (task, key) = history.start_launch("core", "bot", "Boot", None, "{}", "").unwrap().unwrap();
        let mut db = history.db().unwrap();
        set_active_task_on(&db, &key, task, true).unwrap();
        let writer = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        let target = history.file().to_path_buf();
        let identity = key.clone();
        let (started, ready) = std::sync::mpsc::channel();
        let hook = std::thread::spawn(move || {
            started.send(()).unwrap();
            publish_reply(&target, &identity, "Codex", "Answer", Some("codex:busy"))
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        // The writer activates another turn while the hook waits for the lock.
        writer.execute(
            "INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
             VALUES('core','bot','task','sent','new turn',2)", [],
        ).unwrap();
        set_active_task_on(&writer, &key, writer.last_insert_rowid(), true).unwrap();
        std::thread::sleep(Duration::from_millis(3400));
        writer.commit().unwrap();
        assert!(hook.join().unwrap().unwrap());
        assert!(publish_reply(history.file(), &key, "Codex", "Answer", Some("codex:busy")).unwrap());
        let linked: i64 = db.query_row(
            "SELECT count(*) FROM journal j JOIN journal_reply_links l ON l.reply_id=j.id
             WHERE j.reply_for=?1 AND j.event_key='codex:busy' AND l.task_id=?2",
            params![key, task], |r| r.get(0),
        ).unwrap();
        assert_eq!(linked, 1);
    }

    #[test]
    fn hook_link_failure_leaves_no_orphan_that_would_mask_a_retry() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let (task, key) = history.start_launch("core", "bot", "Boot", None, "{}", "").unwrap().unwrap();
        let db = history.db().unwrap();
        set_active_task_on(&db, &key, task, true).unwrap();
        db.execute_batch("CREATE TRIGGER reject_link BEFORE INSERT ON journal_reply_links
                          BEGIN SELECT RAISE(ABORT,'link failed'); END;").unwrap();
        assert!(publish_reply(history.file(), &key, "Codex", "Answer", Some("codex:retry")).is_err());
        let count: i64 = db.query_row(
            "SELECT count(*) FROM journal WHERE event_key='codex:retry'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(count, 0);
        db.execute_batch("DROP TRIGGER reject_link").unwrap();
        assert!(publish_reply(history.file(), &key, "Codex", "Answer", Some("codex:retry")).unwrap());
        let linked: i64 = db.query_row(
            "SELECT count(*) FROM journal_reply_links WHERE task_id=?1", [task], |r| r.get(0),
        ).unwrap();
        assert_eq!(linked, 1);
    }

    #[test]
    fn a_writer_wait_does_not_starve_independent_receipt_reads() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let writer = history.db().unwrap();
        let blocked = history.clone();
        let (enter, entered) = std::sync::mpsc::channel();
        let waiter = runtime.spawn(async move {
            enter.send(()).unwrap();
            drop(blocked.db().unwrap());
        });
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let reader = history.clone();
        let probe = runtime.spawn(async move {
            let count = reader.reader().unwrap()
                .query_row("SELECT count(*) FROM person_pending", [], |r| r.get::<_, i64>(0)).unwrap();
            send.send(count).unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(5));
        drop(writer);
        runtime.block_on(waiter).unwrap();
        runtime.block_on(probe).unwrap();
        assert_eq!(result.unwrap(), 0);
    }

    #[test]
    fn revision_and_reader_pool_waits_do_not_starve_tokio_worker() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();

        let rev_guard = history.0.revision_reader.lock().unwrap();
        let readers_guard = history.0.readers.lock().unwrap();
        let (enter_rev, entered_rev) = std::sync::mpsc::channel();
        let (enter_rdr, entered_rdr) = std::sync::mpsc::channel();
        let h1 = history.clone();
        let rev_waiter = runtime.spawn(async move {
            enter_rev.send(()).unwrap();
            h1.signature().unwrap()
        });
        let h2 = history.clone();
        let rdr_waiter = runtime.spawn(async move {
            enter_rdr.send(()).unwrap();
            drop(h2.reader().unwrap());
        });
        entered_rev.recv_timeout(Duration::from_secs(5)).unwrap();
        entered_rdr.recv_timeout(Duration::from_secs(5)).unwrap();

        // While both synchronous locks are held, a fresh Tokio task must still make progress.
        let (tx, rx) = std::sync::mpsc::channel();
        let probe = runtime.spawn(async move {
            tx.send(42u32).unwrap();
        });
        let got = rx.recv_timeout(Duration::from_secs(5));
        drop(rev_guard);
        drop(readers_guard);
        runtime.block_on(rev_waiter).unwrap();
        runtime.block_on(rdr_waiter).unwrap();
        runtime.block_on(probe).unwrap();
        assert_eq!(got.unwrap(), 42);
    }

    #[test]
    fn run_blocking_is_safe_on_current_thread_runtime_and_plain_thread() {
        assert_eq!(run_blocking(|| 7), 7);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let got = rt.block_on(async { run_blocking(|| 9) });
        assert_eq!(got, 9);
    }

    /// Merge gate: the scripts declare versions 1, 2, … up to the newest, each once, in that order. Two branches
    /// that took the same number, or a number skipped, fail here before they reach a workspace.
    #[test]
    fn migrations_are_numbered_one_to_latest() {
        let versions: Vec<usize> = migrations()
            .iter()
            .enumerate()
            .map(|(at, script)| declared_version(script).unwrap_or_else(|| panic!("migration {} declares no version", at + 1)))
            .collect();
        let expected: Vec<usize> = (1..=versions.len()).collect();
        assert_eq!(versions, expected, "migration versions must run 1..=latest with no gap and no duplicate");
        assert_eq!(latest_version(), versions.len());
    }

    #[test]
    fn migrations_preserve_queue_and_browser_handoff() -> rusqlite::Result<()> {
        for start in [0, 148, 150] {
            let db = Connection::open_in_memory()?;
            for script in migrations().iter().take(start) {
                db.execute_batch(script)?;
            }
            let version = || db.query_row("PRAGMA user_version", [], |row| row.get::<_, usize>(0));
            assert_eq!(version()?, start);
            if start >= 148 {
                db.execute_batch(
                    "INSERT INTO journal (id,core_id,address,created_ms,agent,kind,state,text,at_ms)
                         VALUES (1,'core','t1',100,'bot','task','sent','legacy',100);
                     INSERT INTO person_pending (bot,core_id,address,created_ms,task,prompt,created_at_ms)
                         VALUES ('bot','core','t1',100,1,'legacy',100);
                     INSERT INTO browser_box_cleanup (bot,daemon,active) VALUES ('bot','fixture',1);",
                )?;
            }
            migrate(&db, None).unwrap();
            assert_eq!(version()?, latest_version());
            if start >= 148 {
                assert_eq!(db.query_row(
                    "SELECT prompt FROM person_pending WHERE task=1 AND bot_message=0 AND effects_started=0 AND client_id IS NULL",
                    [], |row| row.get::<_, String>(0),
                )?, "legacy");
                db.execute_batch(
                    "INSERT INTO legacy_message_keys VALUES ('bot','client',1);
                     INSERT INTO browser_box_handoff (bot,since_ms,handback_seq,door_digest)
                         SELECT bot,123,7,x'AB' FROM browser_box_cleanup WHERE active=1 AND daemon='fixture';",
                )?;
            }
            migrate(&db, None).unwrap();
            assert_eq!(version()?, latest_version());
            let preserved: usize = db.query_row(
                "SELECT count(*) FROM person_pending p
                 JOIN legacy_message_keys k USING (task,bot)
                 JOIN browser_box_handoff h USING (bot)
                 WHERE p.prompt='legacy' AND k.client_id='client' AND h.handback_seq=7 AND h.door_digest=x'AB'",
                [], |row| row.get(0),
            )?;
            assert_eq!(preserved, usize::from(start >= 148));
        }
        Ok(())
    }

    /// Migrations run by the version they declare: a database at 111 goes to the newest version, opening it again
    /// changes nothing, and a database newer than this build is refused.
    #[test]
    fn migrations_run_by_declared_version() {
        let versions: Vec<usize> = migrations().iter().map(|s| declared_version(s).unwrap()).collect();
        assert!(versions.windows(2).all(|pair| pair[0] < pair[1]), "{versions:?}");
        assert_eq!(declared_version("PRAGMA user_version=105;\nCOMMIT;"), Some(105));
        assert_eq!(latest_version(), *versions.last().unwrap());
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("at-111.sqlite3");
        {
            let db = Connection::open(&file).unwrap();
            for script in migrations().iter().take_while(|s| declared_version(s).unwrap() <= 111) {
                db.execute_batch(script).unwrap();
            }
            let at: usize = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(at, 111);
            migrate(&db, None).unwrap();
            migrate(&db, None).unwrap();
            let now: usize = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(now, latest_version());
            db.execute_batch("PRAGMA user_version=999;").unwrap();
            assert!(migrate(&db, None).is_err());
        }
    }

    /// Version 178 adds the files of WhatsApp messages and drafts. A draft from before keeps its row, and a
    /// replay keeps the files.
    #[test]
    fn migration_178_adds_whatsapp_files_and_can_be_replayed() {
        let db = Connection::open_in_memory().unwrap();
        migrate(&db, None).unwrap();
        // Back to the layout of version 177.
        db.execute_batch("DROP TABLE whatsapp_message_media;").unwrap();
        for column in ["file_path", "file_name", "file_mimetype", "file_kind", "file_size", "file_sha256"] {
            db.execute_batch(&format!("ALTER TABLE whatsapp_outbound_drafts DROP COLUMN {column};")).unwrap();
        }
        db.execute_batch(
            "INSERT INTO whatsapp_accounts(id,created_ms,updated_ms) VALUES('a',1,1);
             INSERT INTO whatsapp_outbound_drafts(id,account_id,bot_name,chat_jid,body,created_ms,updated_ms)
                 VALUES('old','a','Comms','1@s.whatsapp.net','Hi',1,1);
             PRAGMA user_version=177;",
        ).unwrap();
        migrate(&db, None).unwrap();
        let version = || db.query_row("PRAGMA user_version", [], |r| r.get::<_, usize>(0)).unwrap();
        assert_eq!(version(), latest_version());
        let old: (String, String, Option<String>) = db.query_row(
            "SELECT body,status,file_path FROM whatsapp_outbound_drafts WHERE id='old'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(old, ("Hi".into(), "pending".into(), None));

        db.execute_batch(
            "UPDATE whatsapp_outbound_drafts SET file_name='offer.pdf' WHERE id='old';
             INSERT INTO whatsapp_message_media(account_id,message_id,chat_jid,kind,created_ms,updated_ms)
                 VALUES('a','m','1@s.whatsapp.net','image',1,1);
             PRAGMA user_version=177;",
        ).unwrap();
        migrate(&db, None).unwrap();
        assert_eq!(version(), latest_version());
        let kept: (String, i64) = db.query_row(
            "SELECT file_name,(SELECT count(*) FROM whatsapp_message_media) FROM whatsapp_outbound_drafts WHERE id='old'",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(kept, ("offer.pdf".into(), 1));
    }

    #[test]
    fn migrations_add_circuit_breaker_and_incremental_state() {
        let db = Connection::open_in_memory().unwrap();
        for script in migrations().iter().take(140) {
            db.execute_batch(script).unwrap();
        }
        migrate(&db, None).unwrap();
        migrate(&db, None).unwrap();
        assert_eq!(db.pragma_query_value(None, "user_version", |r| r.get::<_, usize>(0)).unwrap(), latest_version());
        db.execute("INSERT INTO bot_work_breaker(work_id,updated_ms) VALUES(1,100)", []).unwrap();
        let state: (i64, String, String, i64, i64, String) = db.query_row(
            "SELECT hop_count,distinct_bots_json,pair_trips_json,block_replies,artifact_count,breaker_state
             FROM bot_work_breaker WHERE work_id=1", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        ).unwrap();
        assert_eq!(state, (0, "[]".into(), "{}".into(), 0, 0, "closed".into()));
        let rows: i64 = db.query_row("SELECT count(*) FROM bot_circuit_breaker_shadow_log", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn migrations_replay_142_without_rebuilding_live_breaker_state() {
        let db = Connection::open_in_memory().unwrap();
        for script in migrations().iter().take(142) {
            db.execute_batch(script).unwrap();
        }
        db.execute_batch(
            "INSERT INTO bot_work(id,started_by,owner,origin,chain,started_ms)
             VALUES(1,'a','a','none','[]',0);
             INSERT INTO bot_messages(work,kind,sender,receiver,text,state,sent_ms)
             VALUES(1,'ask','a','b','check','open',1);
             INSERT INTO bot_work_breaker(work_id,hop_count,recent_hops_json,updated_ms)
             VALUES(1,7,'[9,8,7,6]',10);
             INSERT INTO bot_work_breaker_pairs(work_id,first_bot,second_bot,forward,reverse)
             VALUES(1,'a','b',4,3);
             PRAGMA user_version=140;",
        ).unwrap();

        migrate(&db, None).unwrap();

        assert_eq!(db.pragma_query_value(None, "user_version", |r| r.get::<_, usize>(0)).unwrap(), latest_version());
        let state = db.query_row(
            "SELECT hop_count,recent_hops_json,updated_ms,forward,reverse
             FROM bot_work_breaker JOIN bot_work_breaker_pairs USING(work_id) WHERE work_id=1",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)),
        ).unwrap();
        assert_eq!(state, (7, "[9,8,7,6]".into(), 10, 4, 3));
    }

    #[test]
    fn migrations_backfill_breaker_hops_and_preserve_existing_state() {
        let db = Connection::open_in_memory().unwrap();
        for script in migrations().iter().take(141) {
            db.execute_batch(script).unwrap();
        }
        db.execute_batch(
            "INSERT INTO bot_work(id,started_by,owner,origin,chain,started_ms)
             VALUES(1,'a','a','none','[]',0), (2,'a','a','none','[]',0);
             INSERT INTO bot_messages(work,kind,sender,receiver,text,state,sent_ms) VALUES
               (1,'ask','a','b','check','open',1), (1,'handoff','b','a','check','open',2),
               (1,'ask','a','b','check','open',3), (1,'ask','b','a','check','open',4),
               (1,'ask','a','b','check','open',5), (1,'tell','c','a','FYI','open',6),
               (2,'ask','a','c','check','open',7);
             INSERT INTO bot_work_breaker(work_id,block_replies,artifact_count,breaker_state,shadow_tripped_reason,updated_ms)
             VALUES(1,2,1,'shadow_tripped','repeated_block',8);"
        ).unwrap();
        migrate(&db, None).unwrap();

        let state = db.query_row(
            "SELECT hop_count,distinct_bots_json,pair_trips_json,recent_hops_json,
                    block_replies,artifact_count,shadow_tripped_reason,updated_ms
             FROM bot_work_breaker WHERE work_id=1",
            [],
            |r| Ok((
                r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?, r.get::<_, i64>(7)?,
            )),
        ).unwrap();
        assert_eq!(state, (5, r#"["a","b"]"#.into(), r#"{"[\"a\",\"b\"]":2}"#.into(),
            "[5,4,3,2]".into(), 2, 1, "repeated_block".into(), 8));
        let directions = db.query_row(
            "SELECT forward,reverse FROM bot_work_breaker_pairs WHERE work_id=1",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        ).unwrap();
        assert_eq!(directions, (3, 2));
        let unobserved: i64 = db.query_row(
            "SELECT hop_count FROM bot_work_breaker WHERE work_id=2",
            [],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(unobserved, 1);
    }

    #[test]
    fn thread_receipts_require_a_task_match_within_the_launch() {
        let scratch = tempfile::tempdir().unwrap();
        let db = History::open_at(&scratch.path().join("db")).unwrap();
        let (first, key) = db
            .start_launch("core", "bot", "First", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal =
            serde_json::from_value(serde_json::json!({"state":"live","address":"t1","created_ms":42}))
                .unwrap();
        db.finish(first, State::StartNotObserved, None, Some(&agent))
            .unwrap();
        let state = |id| {
            db.db()
                .unwrap()
                .query_row("SELECT state FROM journal WHERE id=?", [id], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap()
        };
        assert!(publish_reply(db.file(), &key, "Agent", "First reply", Some("one")).unwrap());
        assert_eq!(state(first), "start_not_observed");
        let first_reply = db
            .db()
            .unwrap()
            .query_row(
                "SELECT id FROM journal WHERE reply_for=? AND event_key='one'",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        let quote = History::direct_reply_quote(&db.db().unwrap(), "core", "t1", 42, first_reply)
            .unwrap()
            .unwrap();
        let (next, token) = db
            .start_task("core", &agent, "Follow up", Some(&quote), true, &[])
            .unwrap();
        db.finish(next, State::StartNotObserved, None, None)
            .unwrap();
        assert!(publish_reply(db.file(), &key, "Agent", "First reply", Some("one")).unwrap());
        assert!(publish_reply(db.file(), &key, "Agent", "Uncorrelated chat", Some("two")).unwrap());
        assert_eq!(state(next), "start_not_observed");
        assert!(publish_thread_answer(db.file(), &key, &token.unwrap(), "Thread answer").unwrap());
        assert_eq!(state(next), "sent");
    }

    #[test]
    fn circuit_breaker_audits_threaded_bot_rejection_after_saving_reply() {
        let (_scratch, history) = crate::bots::testing::journal(&["Operator"]);
        let key = crate::bots::testing::session(&history, "Operator", "operator");
        assert!(publish_reply(history.file(), &key, "Agent", "First", Some("first")).unwrap());
        let reply = history.db().unwrap().query_row(
            "SELECT id FROM journal WHERE reply_for=?1 AND event_key='first'",
            [&key], |r| r.get(0),
        ).unwrap();
        let quote = History::direct_reply_quote(&history.db().unwrap(), "core", "operator", 42, reply)
            .unwrap().unwrap();
        let terminal: Terminal = serde_json::from_value(serde_json::json!({
            "state":"live","address":"operator","created_ms":42
        })).unwrap();
        let (task, token) = history.start_task("core", &terminal, "Follow up", Some(&quote), true, &[]).unwrap();
        history.finish(task, State::Sent, None, None).unwrap();
        let token = token.unwrap();
        let rejection = "This action was rejected due to unacceptable risk.";
        assert!(publish_thread_answer(history.file(), &key, &token, rejection).unwrap());
        assert!(!publish_thread_answer(history.file(), &key, &token, rejection).unwrap());
        let saved: (String, i64) = history.db().unwrap().query_row(
            "SELECT j.text,count(*) FROM journal j JOIN bot_circuit_breaker_shadow_log l
               ON l.detail='journal_reply:'||j.id
             WHERE j.answers_task=?1 AND l.reason='codex_auto_review_reject'",
            [task], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(saved, (rejection.into(), 1));
    }

    #[tokio::test]
    async fn client_message_id_is_claimed_atomically_and_scoped_to_the_session() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let mut agent: Terminal = serde_json::from_value(serde_json::json!({
            "state":"live","address":"t1","created_ms":42,"name":"operator",
        })).unwrap();
        let first = history.start_message("core", &agent, "First", None, false, &[], Some("key")).await.unwrap().unwrap();
        let MessageAdmission::New(id, _) = first else { panic!("expected new message"); };
        history.mark_warm_message_queued(id).unwrap();
        let retry = history.start_message("core", &agent, "Retry", None, false, &[], Some("key")).await.unwrap().unwrap();
        let MessageAdmission::Existing(receipt) = retry else { panic!("expected existing message"); };
        assert_eq!(receipt.task_id, id);
        assert!(receipt.queued);
        assert_eq!(receipt.priority, None);
        let another_core = history.start_message("other", &agent, "Other Core", None, false, &[], Some("key")).await.unwrap().unwrap();
        assert!(matches!(another_core, MessageAdmission::New(other, _) if other != id));
        agent.created_ms += 1;
        let another_session = history.start_message("core", &agent, "New session", None, false, &[], Some("key")).await.unwrap().unwrap();
        assert!(matches!(another_session, MessageAdmission::New(other, _) if other != id));
    }

    #[test]
    fn read_snapshots_run_while_the_writer_is_locked_and_see_commits() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let mut writer = history.db().unwrap();
        writer.execute_batch("CREATE TABLE reader_fixture(value INTEGER); INSERT INTO reader_fixture VALUES(1)").unwrap();
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        tx.execute("UPDATE reader_fixture SET value=2", []).unwrap();

        // Keep one reader leased as well as the writer, to require a second
        // read-only connection and exercise WAL snapshot visibility.
        let mut first = history.reader().unwrap();
        let snapshot = first.transaction().unwrap();
        let read = |db: &Connection| db.query_row("SELECT value FROM reader_fixture", [], |row| row.get::<_, i64>(0));
        assert_eq!(read(&snapshot).unwrap(), 1);
        let (send, receive) = std::sync::mpsc::channel();
        let reader = history.clone();
        let worker = std::thread::spawn(move || {
            send.send(reader.read_snapshot(read)).unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(2));
        if result.is_err() {
            drop(tx);
            drop(writer);
            worker.join().unwrap();
            panic!("The snapshot waited for the writer mutex");
        }
        assert_eq!(result.unwrap().unwrap(), 1);
        worker.join().unwrap();
        tx.commit().unwrap();
        assert_eq!(history.read_snapshot(read).unwrap(), 2);
        assert_eq!(read(&snapshot).unwrap(), 1);
        drop(snapshot);
        assert!(first.execute("DELETE FROM reader_fixture", []).is_err());
    }

    #[test]
    fn the_signature_moves_with_every_write_and_only_then() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let empty = history.signature().unwrap();
        assert_eq!(history.signature().unwrap(), empty);
        // The server's own write.
        let (_, key) = history
            .start_launch("core", "agent", "Read this", None, "{}", "")
            .unwrap()
            .unwrap();
        let launched = history.signature().unwrap();
        assert_ne!(launched, empty);
        // A reply hook writes through its own connection.
        assert!(publish_reply(history.file(), &key, "Codex", "Done", None).unwrap());
        let replied = history.signature().unwrap();
        assert_ne!(replied, launched);
        history.page("core", "t1", 1, None).unwrap();
        assert_eq!(history.signature().unwrap(), replied);
    }

    #[tokio::test]
    async fn the_first_write_after_opening_wakes_a_listener_in_either_order() {
        for listen_first in [true, false] {
            let scratch = tempfile::tempdir().unwrap();
            let history = History::open_at(&scratch.path().join("workspace")).unwrap();
            // Nothing has read the revision since opening: these two calls attach the reader.
            let mut changes = if listen_first {
                let changes = history.changes();
                history.ensure_watching_changes();
                changes
            } else {
                history.ensure_watching_changes();
                history.changes()
            };
            // Opening alone is not a change.
            assert!(
                tokio::time::timeout(WATCH_EVERY * 3, changes.changed()).await.is_err(),
                "woke without a write (listen_first={listen_first})"
            );
            history
                .start_launch("core", "agent", "Read this", None, "{}", "")
                .unwrap()
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), changes.changed())
                .await
                .unwrap_or_else(|_| panic!("missed the first write (listen_first={listen_first})"))
                .unwrap();
        }
    }

    #[test]
    fn agent_replies_and_idle_schedules_allow_concurrent_access() {
        let scratch = tempfile::tempdir().unwrap();
        let data = scratch.path().join("workspace");
        let history = History::open_at(&data).unwrap();
        let (_, key) = history
            .start_launch("core", "agent", "Read this", None, "{}", "")
            .unwrap()
            .unwrap();
        let reader = connection(history.file()).unwrap();
        let reply_count = |db: &Connection| {
            db.query_row(
                "SELECT count(*) FROM journal WHERE kind='reply'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        reader.execute_batch("BEGIN").unwrap();
        assert_eq!(reply_count(&reader), 0);
        assert!(
            publish_reply(
                history.file(),
                &key,
                "OpenCode",
                "Finished",
                Some("test:event")
            )
            .unwrap()
        );
        assert_eq!(
            reply_count(&reader),
            0,
            "reader must retain its consistent snapshot"
        );
        reader.execute_batch("COMMIT").unwrap();
        assert_eq!(reply_count(&reader), 1);

        // An idle scheduler must stay read-only even while an agent holds the writer lock.
        let writer = connection(history.file()).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut background = BackgroundJournal::new(history.clone());
        let db = background.db().unwrap().unwrap();
        db.busy_timeout(Duration::ZERO).unwrap();
        assert!(
            crate::routines::claim_schedule(db, now())
                .unwrap()
                .is_empty()
        );
        writer.execute_batch("ROLLBACK").unwrap();
        for name in ["workspace.sqlite3-wal", "workspace.sqlite3-shm"] {
            let permissions = fs::metadata(data.join(name)).unwrap().permissions();
            assert_eq!(permissions.mode() & 0o077, 0, "{name} must remain private");
        }
    }

    #[test]
    fn background_launch_records_system_origin_before_dispatch() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("journal")).unwrap();
        let (id, _) = history.start_launch(
            "core", "Ada", "SwarmHub handoff\n\nMy first message:\n[Mission cycle 2]", None, "{}", "",
        ).unwrap().unwrap();
        let origin: String = history.db().unwrap().query_row(
            "SELECT task_origin FROM journal WHERE id=?1", [id], |r| r.get(0),
        ).unwrap();
        assert_eq!(origin, "system");
    }

    #[tokio::test]
    async fn handover_chunks_are_never_the_persons_and_keep_their_answers() {
        for name in ["handoff-fa6a20e50ab8", "handoff-000000000000"] {
            assert!(is_handoff_summarizer(name), "{name}");
        }
        // A bot called Handoff, a group agent, and names the app never makes.
        for name in [
            "handoff-fa6a20", "handoff-fa6a20e50ab8fa6a20e50ab8", "handoff-FA6A20E50AB8",
            "handoff-reader-one", "my-handoff-fa6a20e50ab8", "handoff-", "handoff", "admin-10d17c",
        ] {
            assert!(!is_handoff_summarizer(name), "{name}");
        }

        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("journal")).unwrap();
        let session = |name: &str, address: &str| {
            let (launch, key) = history
                .start_launch("core", name, "You are preparing a handover.", None, "{}", "")
                .unwrap()
                .unwrap();
            let agent: Terminal = serde_json::from_value(serde_json::json!({
                "state":"live", "address":address, "created_ms":42, "name":name,
            }))
            .unwrap();
            history.finish(launch, State::Sent, None, Some(&agent)).unwrap();
            (launch, key, agent)
        };
        let saved = |task: i64| -> (Option<String>, bool) {
            history.db().unwrap().query_row(
                "SELECT task_origin, EXISTS(SELECT 1 FROM task_status WHERE task=?1) FROM journal WHERE id=?1",
                [task],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap()
        };

        let (launch, key, summarizer) = session("handoff-fa6a20e50ab8", "t1");
        assert_eq!(saved(launch), (None, false));
        assert!(publish_reply(history.file(), &key, "Claude Code", "Summary 1", Some("r1")).unwrap());
        for part in 2..=4 {
            let text = format!("The attached files continue the same conversation (message {part} of 4).");
            let id = format!("chunk-{part}");
            // With and without the ID that an app which can retry sends.
            let id = (part != 3).then_some(id.as_str());
            let MessageAdmission::New(chunk, _) = history
                .start_message("core", &summarizer, &text, None, false, &[], id)
                .await
                .unwrap()
                .unwrap()
            else {
                panic!("expected a new message");
            };
            assert_eq!(saved(chunk), (None, false), "chunk {part} has the origin of the first");
            history.set_active_task_from_journal(&key, chunk).unwrap();
            history.finish(chunk, State::Sent, None, None).unwrap();
            let (answer, event) = (format!("Summary {part}"), format!("r{part}"));
            assert!(publish_reply(history.file(), &key, "Claude Code", &answer, Some(&event)).unwrap());
            let page = history.page("core", "t1", 42, None).unwrap();
            let reply = page.items.iter().find(|item| item.text == answer).unwrap();
            assert_eq!(reply.reply_to_id, Some(chunk), "the app finds the answer to chunk {part}");
        }
        assert!(unanswered_user_questions(&history.db().unwrap(), &key).unwrap().is_empty());

        let (_, _, bot) = session("handoff-fa6a20", "t2");
        let MessageAdmission::New(asked, _) = history
            .start_message("core", &bot, "What is left to do?", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected a new message");
        };
        assert_eq!(saved(asked), (Some("user".into()), true), "a bot called Handoff still hears the person");
    }

    #[test]
    fn person_pending_fifo_lifecycle_and_restart_recovery() {
        let scratch = tempfile::tempdir().unwrap();
        let data = scratch.path().join("workspace");
        let agent_a: Terminal =
            serde_json::from_value(serde_json::json!({"state":"live","address":"t1","created_ms":10}))
                .unwrap();
        let agent_b: Terminal =
            serde_json::from_value(serde_json::json!({"state":"live","address":"t2","created_ms":20}))
                .unwrap();
        let (task1, task2, task3, q1, q2, q3);
        {
            let history = History::open_at(&data).unwrap();
            (task1, _) = history.start_task("core", &agent_a, "First", None, false, &[]).unwrap();
            (task2, _) = history.start_task("core", &agent_a, "Second", None, false, &[]).unwrap();
            (task3, _) = history.start_task("core", &agent_b, "Plain", None, false, &[]).unwrap();

            q1 = history
                .enqueue_person_pending(Some("comms-id"), "core", &agent_a, task1, "First prompt")
                .unwrap();
            q2 = history
                .enqueue_person_pending(Some("comms-id"), "core", &agent_a, task2, "Second prompt")
                .unwrap();
            q3 = history
                .enqueue_person_pending(None, "core", &agent_b, task3, "Plain prompt")
                .unwrap();

            let db = history.db().unwrap();
            assert!(History::has_person_pending_for_bot(&db, "comms-id").unwrap());
            assert!(!History::has_person_pending_for_bot(&db, "other-id").unwrap());
            assert!(History::has_person_pending_for_session(&db, None, "core", "t2", 20).unwrap());

            // Strict FIFO: only the oldest pending row per bot / plain session is returned.
            let waiting = History::pending_person_messages(&db).unwrap();
            assert_eq!(waiting.len(), 2);
            assert_eq!(waiting[0].id, q1);
            assert_eq!(waiting[0].prompt, "First prompt");
            assert_eq!(waiting[1].id, q3);

            // Claiming q1 blocks q2 from being selected while q1 is delivering.
            assert!(History::claim_person_pending(&db, q1).unwrap());
            assert!(!History::claim_person_pending(&db, q1).unwrap());
            let waiting = History::pending_person_messages(&db).unwrap();
            assert_eq!(waiting.iter().map(|p| p.id).collect::<Vec<_>>(), vec![q3]);

            // Releasing q1 puts it back at the head of comms-id's queue.
            History::release_person_pending(&db, q1).unwrap();
            let waiting = History::pending_person_messages(&db).unwrap();
            assert_eq!(waiting.iter().map(|p| p.id).collect::<Vec<_>>(), vec![q1, q3]);

            // Delivering q1 clears its prompt and advances comms-id to q2.
            assert!(History::claim_person_pending(&db, q1).unwrap());
            History::finish_person_pending(&db, q1, "delivered").unwrap();
            let waiting = History::pending_person_messages(&db).unwrap();
            assert_eq!(waiting.iter().map(|p| p.id).collect::<Vec<_>>(), vec![q2, q3]);
            let cleared: String = db
                .query_row("SELECT prompt FROM person_pending WHERE id = ?1", [q1], |r| r.get(0))
                .unwrap();
            assert!(cleared.is_empty());

            // Leave q2 in 'pending' and q3 in 'delivering' across a simulated crash/restart.
            assert!(History::claim_person_pending(&db, q3).unwrap());
        }

        // Reopen: pending person message (q2) preserves journal.state='pending', while
        // in-flight delivering message (q3) becomes unconfirmed/failed so it is not double-typed.
        let reopened = History::open_at(&data).unwrap();
        let db = reopened.db().unwrap();
        let state_of = |table: &str, id: i64| -> String {
            db.query_row(&format!("SELECT state FROM {table} WHERE id = ?1"), [id], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(state_of("person_pending", q2), "pending");
        assert_eq!(state_of("journal", task2), "pending");
        assert_eq!(state_of("person_pending", q3), "failed");
        assert_eq!(state_of("journal", task3), "unconfirmed");
        assert!(History::has_person_pending_for_bot(&db, "comms-id").unwrap());
        assert!(!History::has_person_pending_for_session(&db, None, "core", "t2", 20).unwrap());
    }

    #[test]
    fn person_pending_keeps_commands_atomic_and_preserves_a_single_prompt() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state":"live","address":"t1","created_ms":10
        })).unwrap();
        let mut queued = Vec::new();
        for (text, prompt) in [("First", "  First prompt  "), ("/compact", "/compact"), ("Last", "Last prompt")] {
            let (task, _) = history.start_task("core", &agent, text, None, false, &[]).unwrap();
            let id = history.enqueue_person_pending(Some("bot"), "core", &agent, task, prompt).unwrap();
            queued.push((id, prompt));
        }
        let mut db = history.db().unwrap();
        for (id, original) in queued {
            let waiting = History::pending_person_messages(&db).unwrap();
            let (batch, prompt) = History::claim_person_burst(&mut db, &waiting[0], true).unwrap().unwrap();
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].id, id);
            assert_eq!(prompt, original);
            History::finish_person_burst(&mut db, &batch, "delivered", State::Sent, None).unwrap();
        }
        assert!(History::pending_person_messages(&db).unwrap().is_empty());
    }

    /// Only messages still waiting together go to the bot as one prompt, and each keeps its own journal row.
    #[test]
    fn person_messages_combine_only_while_unsent_and_keep_their_own_rows() {
        let scratch = tempfile::tempdir().unwrap();
        let data = scratch.path().join("workspace");
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state":"live","address":"t1","created_ms":10
        })).unwrap();
        let mut tasks = Vec::new();
        {
            let history = History::open_at(&data).unwrap();
            let mut queue = |text: &str| {
                let (task, _) = history.start_task("core", &agent, text, None, false, &[]).unwrap();
                history.enqueue_person_pending(Some("bot"), "core", &agent, task, text).unwrap();
                tasks.push(task);
                task
            };

            // The second message arrives while the first is being delivered, so it goes out alone.
            let first = queue("First");
            let mut db = history.db().unwrap();
            let head = History::pending_person_messages(&db).unwrap().remove(0);
            let (sent, prompt) = History::claim_person_burst(&mut db, &head, true).unwrap().unwrap();
            assert_eq!(sent.iter().map(|p| p.task).collect::<Vec<_>>(), vec![first]);
            assert_eq!(prompt, "First");
            drop(db);
            let second = queue("Second");
            let mut db = history.db().unwrap();
            assert!(History::pending_person_messages(&db).unwrap().is_empty());
            History::finish_person_burst(&mut db, &sent, "delivered", State::Sent, None).unwrap();

            // The third joins the second: both are still waiting.
            drop(db);
            let third = queue("Third");
            let mut db = history.db().unwrap();
            let head = History::pending_person_messages(&db).unwrap().remove(0);
            let (batch, prompt) = History::claim_person_burst(&mut db, &head, true).unwrap().unwrap();
            assert_eq!(batch.iter().map(|p| p.task).collect::<Vec<_>>(), vec![second, third]);
            assert!(!prompt.contains("First"));
            assert!(prompt.contains("Second") && prompt.contains("Third"));
            History::finish_person_burst(&mut db, &batch, "delivered", State::Sent, None).unwrap();
        }

        let reopened = History::open_at(&data).unwrap();
        let page = reopened.page("core", "t1", 10, None).unwrap();
        let mut rows: Vec<(i64, String)> = page.items.iter()
            .filter(|item| item.kind == "task")
            .map(|item| (item.id, item.text.clone()))
            .collect();
        rows.sort();
        let expected: Vec<(i64, String)> = tasks.into_iter()
            .zip(["First", "Second", "Third"].map(String::from))
            .collect();
        assert_eq!(rows, expected);
    }

    #[test]
    fn person_pending_expires_after_ten_minute_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("workspace");
        let history = History::open_at(&data).unwrap();
        let agent: Terminal =
            serde_json::from_value(serde_json::json!({"state":"live","address":"t1","created_ms":10}))
                .unwrap();
        let (task, _) = history.start_task("core", &agent, "Queued msg", None, false, &[]).unwrap();
        let id = history
            .enqueue_person_pending(Some("comms-id"), "core", &agent, task, "Queued msg")
            .unwrap();
        let db = history.db().unwrap();
        assert!(History::claim_person_pending(&db, id).unwrap());
        let claimed_at_ms: i64 = db
            .query_row("SELECT claimed_at_ms FROM person_pending WHERE id = ?1", [id], |r| r.get(0))
            .unwrap();
        db.execute(
            "UPDATE person_pending SET created_at_ms = ?2 WHERE id = ?1",
            params![id, claimed_at_ms - History::PERSON_PENDING_TTL_MS + 1],
        )
        .unwrap();
        let deadline = claimed_at_ms + History::PERSON_DELIVERING_TTL_MS;
        assert_eq!(History::expire_stale_person_pending_at(&db, deadline - 1).unwrap(), 0);
        assert!(History::has_person_pending_for_bot(&db, "comms-id").unwrap());
        assert_eq!(History::expire_stale_person_pending_at(&db, deadline).unwrap(), 1);
        assert!(!History::has_person_pending_for_bot(&db, "comms-id").unwrap());
        let state: String = db
            .query_row("SELECT state FROM journal WHERE id = ?1", [task], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "unconfirmed");
    }

    #[test]
    fn a_message_held_for_its_message_box_never_expires_in_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let agent: Terminal =
            serde_json::from_value(serde_json::json!({"state":"live","address":"t1","created_ms":10})).unwrap();
        let mut details: Vec<Option<&str>> = crate::bots::desk::HOLDS.into_iter().map(Some).collect();
        details.push(None);
        for detail in &details {
            let (task, _) = history.start_task("core", &agent, "Held msg", None, false, &[]).unwrap();
            history.enqueue_person_pending(None, "core", &agent, task, "Held msg").unwrap();
            history.db().unwrap().execute("UPDATE journal SET detail=?2 WHERE id=?1", params![task, detail]).unwrap();
        }
        let later = now() + History::PERSON_PENDING_TTL_MS + 1_000;
        assert_eq!(History::expire_stale_person_pending_at(&history.db().unwrap(), later).unwrap(), 1);
    }

    #[test]
    fn person_pending_legacy_delivery_expires_from_creation_time() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let agent: Terminal =
            serde_json::from_value(serde_json::json!({"state":"live","address":"t1","created_ms":10}))
                .unwrap();
        let (task, _) = history.start_task("core", &agent, "Queued msg", None, false, &[]).unwrap();
        let id = history
            .enqueue_person_pending(Some("comms-id"), "core", &agent, task, "Queued msg")
            .unwrap();
        let db = history.db().unwrap();
        let created_at_ms = now();
        db.execute(
            "UPDATE person_pending SET state = 'delivering', created_at_ms = ?2 WHERE id = ?1",
            params![id, created_at_ms],
        )
        .unwrap();
        let deadline = created_at_ms + History::PERSON_DELIVERING_TTL_MS;
        assert_eq!(History::expire_stale_person_pending_at(&db, deadline - 1).unwrap(), 0);
        assert_eq!(History::expire_stale_person_pending_at(&db, deadline).unwrap(), 1);
    }

    #[test]
    fn person_pending_survives_long_turn_and_expires_as_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("workspace");
        let history = History::open_at(&data).unwrap();
        let agent: Terminal =
            serde_json::from_value(serde_json::json!({"state":"live","address":"t1","created_ms":10}))
                .unwrap();
        let (task, _) = history.start_task("core", &agent, "Queued msg", None, false, &[]).unwrap();
        let id = history
            .enqueue_person_pending(Some("comms-id"), "core", &agent, task, "Queued msg")
            .unwrap();
        let db = history.db().unwrap();
        let created_at_ms: i64 = db
            .query_row("SELECT created_at_ms FROM person_pending WHERE id = ?1", [id], |r| r.get(0))
            .unwrap();

        // Keep the message queued and ahead of bot traffic through a long background turn.
        assert_eq!(
            History::expire_stale_person_pending_at(&db, created_at_ms + 30 * 60 * 1_000).unwrap(),
            0
        );
        assert!(History::has_person_pending_for_bot(&db, "comms-id").unwrap());

        // At the waiting deadline, the untouched message is safe to retry.
        assert_eq!(
            History::expire_stale_person_pending_at(&db, created_at_ms + History::PERSON_PENDING_TTL_MS).unwrap(),
            1
        );
        assert!(!History::has_person_pending_for_bot(&db, "comms-id").unwrap());
        let p_state: String = db
            .query_row("SELECT state FROM person_pending WHERE id = ?1", [id], |r| r.get(0))
            .unwrap();
        let journal: (String, String) = db
            .query_row("SELECT state, detail FROM journal WHERE id = ?1", [task], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(p_state, "failed");
        assert_eq!(journal.0, "not_sent");
        assert_eq!(journal.1, "Timed out waiting in queue before reaching the bot.");
    }

    #[test]
    fn parse_reply_to_tag_handles_single_multi_and_invalid() {
        assert_eq!(parse_reply_to_tag("[reply-to:100]\nAnswer"), (vec![100], "Answer"));
        assert_eq!(
            parse_reply_to_tag("  [reply-to:100,101] Both done"),
            (vec![100, 101], "Both done")
        );
        assert_eq!(
            parse_reply_to_tag("[reply-to:100, 100, 102]\nDedup"),
            (vec![100, 102], "Dedup")
        );
        assert_eq!(
            parse_reply_to_tag("[reply-to:abc] Not a tag"),
            (Vec::new(), "[reply-to:abc] Not a tag")
        );
        assert_eq!(
            parse_reply_to_tag("[reply-to:0] Zero is invalid"),
            (Vec::new(), "[reply-to:0] Zero is invalid")
        );
        assert_eq!(
            parse_reply_to_tag("Regular reply"),
            (Vec::new(), "Regular reply")
        );
    }

    #[test]
    fn reply_to_migration_creates_columns_and_tables() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("db")).unwrap();
        let db = history.db().unwrap();
        let version: usize = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, latest_version());
        let has_links: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='journal_reply_links')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let has_active: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='session_active_task')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_links);
        assert!(has_active);
    }

    #[tokio::test]
    async fn reply_to_auto_stamping_tier2_and_helper_wakeup_isolation() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("db")).unwrap();
        let (launch_id, key) = history
            .start_launch("core", "bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live",
            "address": "t1",
            "created_ms": 100,
            "name": "bot"
        }))
        .unwrap();
        history.finish(launch_id, State::Sent, None, Some(&agent)).unwrap();

        // 1. User message stamped via Tier 2 (session_active_task.is_user = 1).
        let MessageAdmission::New(user_q1, _) = history
            .start_message("core", &agent, "What is the deploy status?", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new message");
        };
        history.set_active_task_from_journal(&key, user_q1).unwrap();
        history.finish(user_q1, State::Sent, None, None).unwrap();
        assert!(publish_reply(history.file(), &key, "Agent", "Deploy is green.", Some("r1")).unwrap());

        let page = history.page("core", "t1", 100, None).unwrap();
        let q1_item = page.items.iter().find(|i| i.id == user_q1).unwrap();
        let r1_item = page.items.iter().find(|i| i.text == "Deploy is green.").unwrap();
        assert_eq!(r1_item.reply_to_id, Some(user_q1));
        assert_eq!(r1_item.reply_to_excerpt.as_deref(), Some("What is the deploy status?"));
        assert!(r1_item.reply_to_ids.is_empty());
        assert_eq!(q1_item.is_user_message, Some(true));
        assert_eq!(q1_item.answer_id, Some(r1_item.id));
        let r1_json = serde_json::to_value(r1_item).unwrap();
        assert!(r1_json.get("reply_to_ids").is_none());

        // 2. Second user question arrives, then a system/helper wakeup runs before it is answered.
        let MessageAdmission::New(user_q2, _) = history
            .start_message("core", &agent, "Can you also check billing?", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new message");
        };
        history.finish(user_q2, State::Sent, None, None).unwrap();

        let (sys_wakeup, _) = history
            .start_task("core", &agent, "Helper finished background task.", None, false, &[])
            .unwrap();
        history.set_active_task_from_journal(&key, sys_wakeup).unwrap();
        history.finish(sys_wakeup, State::Sent, None, None).unwrap();

        // Helper wakeup reply must NOT falsely consume user_q2.
        assert!(publish_reply(history.file(), &key, "Agent", "Noted helper output.", Some("r2")).unwrap());
        let page = history.page("core", "t1", 100, None).unwrap();
        let r2_item = page.items.iter().find(|i| i.text == "Noted helper output.").unwrap();
        assert_eq!(r2_item.reply_to_id, None);
        assert_eq!(r2_item.reply_to_excerpt, None);

        let sys_item = page.items.iter().find(|i| i.id == sys_wakeup).unwrap();
        assert_eq!(sys_item.is_user_message, Some(false));
        assert_eq!(sys_item.answer_id, None);

        let unanswered = unanswered_user_questions(&history.db().unwrap(), &key).unwrap();
        assert_eq!(unanswered.len(), 1);
        assert_eq!(unanswered[0].id, user_q2);
    }

    #[tokio::test]
    async fn reply_receipt_clears_session_active_task_and_startup_reconciliation_heals_stale_rows() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().join("db");
        let history = History::open_at(&dir).unwrap();
        let (launch1, key1) = history
            .start_launch("core", "bot1", "Boot 1", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent1: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live", "address": "t1", "created_ms": 100, "name": "bot1"
        }))
        .unwrap();
        history.finish(launch1, State::Sent, None, Some(&agent1)).unwrap();

        let (launch2, key2) = history
            .start_launch("core", "bot2", "Boot 2", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent2: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live", "address": "t2", "created_ms": 200, "name": "bot2"
        }))
        .unwrap();
        history.finish(launch2, State::Sent, None, Some(&agent2)).unwrap();

        // 1. Live reply (Antigravity CLI, answers_task IS NULL) unconditionally clears session_active_task.
        let MessageAdmission::New(user_q1, _) = history
            .start_message("core", &agent1, "where did you get it from?", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new message");
        };
        history.set_active_task_from_journal(&key1, user_q1).unwrap();
        history.finish(user_q1, State::Sent, None, None).unwrap();

        // A synthetic fast_desk reply must NOT clear the active CLI task.
        assert!(publish_reply_on(&history.db().unwrap(), &key1, "fast_desk", "Quick ack.", Some("fd-1")).unwrap());
        let still_active: Option<i64> = history
            .db()
            .unwrap()
            .query_row("SELECT task_id FROM session_active_task WHERE launch_key=?1", [&key1], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(still_active, Some(user_q1));

        // Real CLI reply clears session_active_task immediately.
        assert!(publish_reply(history.file(), &key1, "Antigravity CLI", "From the release notes.", Some("agy:1")).unwrap());
        let after_reply: Option<i64> = history
            .db()
            .unwrap()
            .query_row("SELECT task_id FROM session_active_task WHERE launch_key=?1", [&key1], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(after_reply, None);

        // 2. Delayed recovered reply for an older task must NOT clear a newer active task.
        let MessageAdmission::New(newer_q, _) = history
            .start_message("core", &agent1, "deploy ?", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new message");
        };
        history.set_active_task_from_journal(&key1, newer_q).unwrap();
        history.finish(newer_q, State::Sent, None, None).unwrap();
        assert!(
            publish_recovered_reply_on(
                &history.db().unwrap(),
                &key1,
                "Antigravity CLI",
                "Late old answer.",
                "agy:late-old",
                user_q1,
            )
            .unwrap()
        );
        let preserved_newer: Option<i64> = history
            .db()
            .unwrap()
            .query_row("SELECT task_id FROM session_active_task WHERE launch_key=?1", [&key1], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(preserved_newer, Some(newer_q));

        // Replaying the same previously-captured delayed reply via ReplyLinks::Live must
        // honor its persisted journal_reply_boundaries.after_id and keep newer_q active.
        assert!(
            publish_reply_on(
                &history.db().unwrap(),
                &key1,
                "Antigravity CLI",
                "Late old answer.",
                Some("agy:late-old"),
            )
            .unwrap()
        );
        let preserved_after_replay: Option<i64> = history
            .db()
            .unwrap()
            .query_row("SELECT task_id FROM session_active_task WHERE launch_key=?1", [&key1], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(
            preserved_after_replay,
            Some(newer_q),
            "replaying a captured delayed reply via ReplyLinks::Live must not clear a newer active task"
        );

        // 3. Startup reconciliation clears pre-existing stale rows (where reply id > task_id)
        //    while preserving legitimately active rows (no reply after task_id yet).
        let MessageAdmission::New(active_q2, _) = history
            .start_message("core", &agent2, "Still working on this", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new message");
        };
        history.set_active_task_from_journal(&key2, active_q2).unwrap();
        history.finish(active_q2, State::Sent, None, None).unwrap();

        // Simulate a pre-upgrade stale row on key1 (task user_q1 already replied by agy:1).
        history.set_active_task(&key1, user_q1, true).unwrap();
        drop(history);

        let reopened = History::open_at(&dir).unwrap();
        let db = reopened.db().unwrap();
        let stale_after_open: Option<i64> = db
            .query_row("SELECT task_id FROM session_active_task WHERE launch_key=?1", [&key1], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(stale_after_open, None, "startup reconciliation must clear stale replied row");
        let legit_after_open: Option<i64> = db
            .query_row("SELECT task_id FROM session_active_task WHERE launch_key=?1", [&key2], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(legit_after_open, Some(active_q2), "startup reconciliation must preserve active unreplied row");
    }

    #[tokio::test]
    async fn late_threaded_reply_does_not_clear_newer_active_task_on_reconcile() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("db")).unwrap();

        let (l1, key1) = history
            .start_launch("core", "bot1", "Boot 1", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent1: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live", "address": "t1", "created_ms": 100, "name": "bot1"
        }))
        .unwrap();
        history.finish(l1, State::Sent, None, Some(&agent1)).unwrap();

        assert!(publish_reply(history.file(), &key1, "Agent", "Root reply", Some("root-1")).unwrap());
        let root_id: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT id FROM journal WHERE event_key='root-1'", [], |r| r.get(0))
            .unwrap();
        let quote = History::direct_reply_quote(&history.db().unwrap(), "core", "t1", 100, root_id)
            .unwrap()
            .unwrap();
        let MessageAdmission::New(old_thread_q, old_token) = history
            .start_message("core", &agent1, "Older thread question", Some(&quote), true, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new threaded message");
        };
        history.finish(old_thread_q, State::Sent, None, None).unwrap();

        let MessageAdmission::New(newer_q1, _) = history
            .start_message("core", &agent1, "Newer active question", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected newer message");
        };
        history.set_active_task_from_journal(&key1, newer_q1).unwrap();
        history.finish(newer_q1, State::Sent, None, None).unwrap();

        assert!(publish_thread_answer(history.file(), &key1, &old_token.unwrap(), "Late thread answer").unwrap());
        let db = history.db().unwrap();
        let boundary: Option<i64> = db
            .query_row(
                "SELECT b.after_id FROM journal j
                 JOIN journal_reply_boundaries b ON b.reply_id = j.id
                 WHERE j.answers_task = ?1",
                [old_thread_q],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(boundary, Some(old_thread_q));
        assert_eq!(reconcile_stale_active_tasks(&db).unwrap(), 0);
        let active: Option<i64> = db
            .query_row("SELECT task_id FROM session_active_task WHERE launch_key=?1", [&key1], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(active, Some(newer_q1), "late threaded answer must not clear newer active task");

        // Even if a pre-upgrade threaded answer lacked a boundary row, answers_task < task_id protects newer_q1.
        db.execute("DELETE FROM journal_reply_boundaries", []).unwrap();
        assert_eq!(reconcile_stale_active_tasks(&db).unwrap(), 0);
        let active_without_boundary: Option<i64> = db
            .query_row("SELECT task_id FROM session_active_task WHERE launch_key=?1", [&key1], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(
            active_without_boundary,
            Some(newer_q1),
            "pre-existing threaded answer with answers_task < active task_id must not clear newer active task"
        );
    }

    #[tokio::test]
    async fn reply_to_explicit_tag_strips_and_links_multiple_tasks() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("db")).unwrap();
        let (l1, key1) = history
            .start_launch("core", "bot", "Boot 1", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent1: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live",
            "address": "t1",
            "created_ms": 100,
            "name": "bot"
        }))
        .unwrap();
        history.finish(l1, State::Sent, None, Some(&agent1)).unwrap();

        let (l2, _key2) = history
            .start_launch("core", "other", "Boot 2", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent2: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live",
            "address": "t2",
            "created_ms": 200,
            "name": "other"
        }))
        .unwrap();
        history.finish(l2, State::Sent, None, Some(&agent2)).unwrap();

        let MessageAdmission::New(q1, _) = history
            .start_message("core", &agent1, "First question", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new message");
        };
        history.finish(q1, State::Sent, None, None).unwrap();
        let MessageAdmission::New(q2, _) = history
            .start_message("core", &agent1, "Second question", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new message");
        };
        history.finish(q2, State::Sent, None, None).unwrap();
        let MessageAdmission::New(other_q, _) = history
            .start_message("core", &agent2, "Foreign session question", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new message");
        };
        history.finish(other_q, State::Sent, None, None).unwrap();

        // Even with a system task active, explicit [reply-to:q1,q2,other_q] overrides and strips tag.
        let (wakeup, _) = history
            .start_task("core", &agent1, "Wakeup", None, false, &[])
            .unwrap();
        history.set_active_task_from_journal(&key1, wakeup).unwrap();
        history.finish(wakeup, State::Sent, None, None).unwrap();

        let tagged = format!("[reply-to:{q1},{q2},{other_q}]\nAnswered both!");
        assert!(publish_reply(history.file(), &key1, "Agent", &tagged, Some("multi")).unwrap());

        let page = history.page("core", "t1", 100, None).unwrap();
        let reply = page.items.iter().find(|i| i.kind == "reply").unwrap();
        assert_eq!(reply.text, "Answered both!");
        assert_eq!(reply.reply_to_id, Some(q1));
        assert_eq!(reply.reply_to_excerpt.as_deref(), Some("First question"));
        assert_eq!(reply.reply_to_ids, vec![q1, q2]);
        let json = serde_json::to_value(reply).unwrap();
        assert_eq!(json["reply_to_ids"], serde_json::json!([q1, q2]));

        assert_eq!(page.items.iter().find(|i| i.id == q1).unwrap().answer_id, Some(reply.id));
        assert_eq!(page.items.iter().find(|i| i.id == q2).unwrap().answer_id, Some(reply.id));
        assert!(unanswered_user_questions(&history.db().unwrap(), &key1).unwrap().is_empty());
    }

    #[tokio::test]
    async fn reply_to_tier3_restart_fallback_only_stamps_user_tasks() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("db")).unwrap();
        let (l1, key) = history
            .start_launch("core", "bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live",
            "address": "t1",
            "created_ms": 100,
            "name": "bot"
        }))
        .unwrap();
        history.finish(l1, State::Sent, None, Some(&agent)).unwrap();

        // System task with no session_active_task row -> Tier 3 must NOT stamp.
        let (sys_id, _) = history
            .start_task("core", &agent, "System notice", None, false, &[])
            .unwrap();
        history.finish(sys_id, State::Sent, None, None).unwrap();
        assert!(publish_reply(history.file(), &key, "Agent", "Sys ack", Some("t3-sys")).unwrap());
        let r_sys = history
            .page("core", "t1", 100, None)
            .unwrap()
            .items
            .into_iter()
            .find(|i| i.text == "Sys ack")
            .unwrap();
        assert_eq!(r_sys.reply_to_id, None);

        // User task with no session_active_task row -> Tier 3 stamps it.
        let MessageAdmission::New(user_id, _) = history
            .start_message("core", &agent, "User question", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new message");
        };
        history.finish(user_id, State::Sent, None, None).unwrap();
        assert!(publish_reply(history.file(), &key, "Agent", "User ack", Some("t3-user")).unwrap());
        let r_user = history
            .page("core", "t1", 100, None)
            .unwrap()
            .items
            .into_iter()
            .find(|i| i.text == "User ack")
            .unwrap();
        assert_eq!(r_user.reply_to_id, Some(user_id));

        // Pre-migration user task (task_origin IS NULL, not in bot_outbox) -> Tier 3 stamps it.
        let legacy_id: i64 = history
            .db()
            .unwrap()
            .query_row(
                "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES ('core', 't1', 100, 'bot', 'task', 'sent', 'Legacy user prompt', ?1) RETURNING id",
                [now()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(publish_reply(history.file(), &key, "Agent", "Legacy ack", Some("t3-legacy")).unwrap());
        let r_legacy = history
            .page("core", "t1", 100, None)
            .unwrap()
            .items
            .into_iter()
            .find(|i| i.text == "Legacy ack")
            .unwrap();
        assert_eq!(r_legacy.reply_to_id, Some(legacy_id));
    }

    #[tokio::test]
    async fn reply_to_leaves_explicit_thread_answers_untouched() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("db")).unwrap();
        let (l1, key) = history
            .start_launch("core", "bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live",
            "address": "t1",
            "created_ms": 100,
            "name": "bot"
        }))
        .unwrap();
        history.finish(l1, State::Sent, None, Some(&agent)).unwrap();
        assert!(publish_reply(history.file(), &key, "Agent", "Root reply", Some("root")).unwrap());
        let root_id: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT id FROM journal WHERE event_key='root'", [], |r| r.get(0))
            .unwrap();
        let quote = History::direct_reply_quote(&history.db().unwrap(), "core", "t1", 100, root_id)
            .unwrap()
            .unwrap();
        let MessageAdmission::New(followup_id, token) = history
            .start_message("core", &agent, "Thread question", Some(&quote), true, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected new message");
        };
        history.finish(followup_id, State::Sent, None, None).unwrap();

        // Threaded follow-ups (in_reply_to IS NOT NULL) are excluded from unanswered_user_questions.
        assert!(unanswered_user_questions(&history.db().unwrap(), &key).unwrap().is_empty());

        // Explicit thread-reply sets answers_task and leaves reply_to_id NULL.
        assert!(publish_thread_answer(history.file(), &key, &token.unwrap(), "Thread answer").unwrap());
        let (answers_task, reply_to_id): (Option<i64>, Option<i64>) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT answers_task, reply_to_id FROM journal WHERE text='Thread answer'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(answers_task, Some(followup_id));
        assert_eq!(reply_to_id, None);
    }

    #[test]
    fn bot_todo_waterfall_migration_upgrades_v144_and_enforces_links() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        for script in migrations().iter().take(144) {
            db.execute_batch(script).unwrap();
        }
        let insert =
            "INSERT INTO bot_todos (id, bot, title, status, source, created_ms, updated_ms)
                      VALUES (?1, 'bot', 'Task', 'queued', 'user', 0, 0)";
        db.execute(insert, [1]).unwrap();
        migrate(&db, None).unwrap();
        let upgraded: (Option<i64>, i64) = db
            .query_row(
                "SELECT parent_id, sort_order FROM bot_todos WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(upgraded, (None, 0));
        for (index, expected) in [
            ("bot_todos_by_parent", "bot,parent_id,sort_order,id"),
            ("bot_todo_deps_by_dep", "depends_on_id"),
        ] {
            let columns: String = db.query_row(
                "SELECT group_concat(name) FROM (SELECT name FROM pragma_index_info(?1) ORDER BY seqno)",
                [index], |r| r.get(0),
            ).unwrap();
            assert_eq!(columns, expected);
        }
        db.execute(insert, [2]).unwrap();
        assert!(
            db.execute("UPDATE bot_todos SET parent_id = 99 WHERE id = 2", [])
                .is_err()
        );
        db.execute("UPDATE bot_todos SET parent_id = 1 WHERE id = 2", [])
            .unwrap();
        let dep = "INSERT INTO bot_todo_deps (todo_id, depends_on_id) VALUES (?1, ?2)";
        for invalid in [[1, 1], [1, 99], [99, 1]] {
            assert!(db.execute(dep, invalid).is_err());
        }
        db.execute(dep, [1, 2]).unwrap();
        db.execute(dep, [2, 1]).unwrap();
        assert!(db.execute(dep, [2, 1]).is_err());
        db.execute("DELETE FROM bot_todos WHERE id = 1", [])
            .unwrap();
        let parent: Option<i64> = db
            .query_row("SELECT parent_id FROM bot_todos WHERE id = 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        let remaining_deps: i64 = db
            .query_row("SELECT count(*) FROM bot_todo_deps", [], |r| r.get(0))
            .unwrap();
        assert_eq!((parent, remaining_deps), (None, 0));
    }

    #[test]
    fn bot_todos_migration_v124_creates_table_and_indexes() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("db")).unwrap();
        let db = history.db().unwrap();
        let version: usize = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, latest_version());
        assert!(version >= 124);
        for (kind, name) in [
            ("table", "bot_todos"),
            ("index", "bot_todos_by_bot_status"),
            ("index", "bot_todos_by_helper_launch"),
        ] {
            let exists: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = ?1 AND name = ?2)",
                    params![kind, name],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "{kind} {name} must exist after migration v124");
        }
        // Check constraints reject invalid status and source.
        assert!(
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES ('alpha', 'Bad status', 'bogus', 'user', 1, 1)",
                [],
            )
            .is_err()
        );
        assert!(
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES ('alpha', 'Bad source', 'queued', 'bogus', 1, 1)",
                [],
            )
            .is_err()
        );
        // Unique partial index prevents duplicate helper_launch rows while allowing multiple NULLs.
        db.execute(
            "INSERT INTO bot_todos (bot, title, status, source, helper_launch, created_ms, updated_ms)
             VALUES ('alpha', 'One', 'queued', 'user', NULL, 1, 1),
                    ('alpha', 'Two', 'queued', 'user', NULL, 2, 2),
                    ('alpha', 'Helper A', 'in_progress', 'helper', 42, 3, 3)",
            [],
        )
        .unwrap();
        assert!(
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, helper_launch, created_ms, updated_ms)
                 VALUES ('alpha', 'Helper A dup', 'in_progress', 'helper', 42, 4, 4)",
                [],
            )
            .is_err()
        );
    }

    #[test]
    fn bot_todos_external_migration_v160_preserves_data_fks_and_unique_external_ref() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        for script in migrations().iter().take(159) {
            db.execute_batch(script).unwrap();
        }
        // Seed existing local rows including child id < parent id and dependency edges.
        db.execute_batch(
            "INSERT INTO bot_todos (id, bot, title, status, source, created_ms, updated_ms, sort_order)
             VALUES (10, 'alpha', 'Parent', 'queued', 'user', 100, 100, 1),
                    (5,  'alpha', 'Child',  'in_progress', 'bot', 101, 102, 2),
                    (20, 'alpha', 'Dep',    'queued', 'user', 103, 103, 3);
             UPDATE bot_todos SET parent_id = 10 WHERE id = 5;
             INSERT INTO bot_todo_deps (todo_id, depends_on_id) VALUES (20, 5);",
        )
        .unwrap();

        migrate(&db, None).unwrap();

        let version: usize = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, latest_version());
        assert!(version >= 160);

        let fk_violations: i64 = db
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk_violations, 0);

        // Existing rows preserved with NULL external_ref and source_url.
        let (parent_id, ext_ref, src_url): (Option<i64>, Option<String>, Option<String>) = db
            .query_row(
                "SELECT parent_id, external_ref, source_url FROM bot_todos WHERE id = 5",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((parent_id, ext_ref, src_url), (Some(10), None, None));

        // External source is allowed; bogus source is still rejected.
        db.execute(
            "INSERT INTO bot_todos (bot, title, status, source, external_ref, source_url, created_ms, updated_ms)
             VALUES ('alpha', 'DMT Goal 1', 'queued', 'external', 'dmt:goal-1', 'https://dmt.local/goals/1', 200, 200)",
            [],
        )
        .unwrap();
        assert!(
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES ('alpha', 'Bad', 'queued', 'bogus', 200, 200)",
                [],
            )
            .is_err()
        );

        // Unique (bot, external_ref) enforced per bot, isolated across bots.
        assert!(
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, external_ref, created_ms, updated_ms)
                 VALUES ('alpha', 'Dup', 'queued', 'external', 'dmt:goal-1', 201, 201)",
                [],
            )
            .is_err()
        );
        db.execute(
            "INSERT INTO bot_todos (bot, title, status, source, external_ref, created_ms, updated_ms)
             VALUES ('beta', 'Same ref other bot', 'queued', 'external', 'dmt:goal-1', 202, 202)",
            [],
        )
        .unwrap();

        // Foreign keys remain enforced after rebuild.
        db.execute("DELETE FROM bot_todos WHERE id = 10", []).unwrap();
        let child_parent: Option<i64> = db
            .query_row("SELECT parent_id FROM bot_todos WHERE id = 5", [], |r| r.get(0))
            .unwrap();
        assert_eq!(child_parent, None);
        db.execute("DELETE FROM bot_todos WHERE id = 5", []).unwrap();
        let dep_count: i64 = db
            .query_row("SELECT count(*) FROM bot_todo_deps", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dep_count, 0);
    }

    #[test]
    fn note_events_migration_creates_table_and_index_idempotently() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("db")).unwrap();
        let db = history.db().unwrap();
        let version: usize = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, latest_version());
        assert!(version >= 132);
        for (kind, name) in [
            ("table", "note_events"),
            ("index", "idx_note_events_project_created"),
        ] {
            let exists: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = ?1 AND name = ?2)",
                    params![kind, name],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "{kind} {name} must exist after migration");
        }
        migrate(&db, None).unwrap();
    }

    #[test]
    fn history_page_supports_limit_after_markup_skip_and_warm_pending_index() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("db")).unwrap();
        let db = history.db().unwrap();

        // Partial index warm_launches_pending exists from migration.
        let idx_exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'warm_launches_pending')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(idx_exists, "warm_launches_pending partial index must exist");

        for i in 1..=50_i64 {
            let kind = if i % 2 == 0 { "reply" } else { "task" };
            let text = if kind == "reply" {
                format!("**Bold** reply {i}")
            } else {
                format!("Task {i}")
            };
            db.execute(
                "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (?1, 'core-1', 't1', 100, 'jarvis', ?2, 'sent', ?3, ?4)",
                params![i, kind, text, i * 100],
            )
            .unwrap();
        }

        // Custom limit=40 fetches 40 newest rows in 1 query with before cursor set to oldest returned (11).
        let page = History::page_from_with_options(&db, "core-1", "t1", 100, None, None, 40).unwrap();
        assert_eq!(page.items.len(), 40);
        assert_eq!(page.items.first().unwrap().id, 11);
        assert_eq!(page.items.last().unwrap().id, 50);
        assert_eq!(page.before, Some(11));

        // Without with_markup() (markup=0), replies have no server-rendered HTML; with_markup() populates it.
        let reply_raw = page.items.iter().find(|item| item.kind == "reply").unwrap();
        assert!(reply_raw.rendered.is_none());
        let with_html = page.with_markup();
        let reply_html = with_html.items.iter().find(|item| item.kind == "reply").unwrap();
        assert!(reply_html.rendered.is_some());

        // Limit >= total rows returns everything with before=None.
        let all = History::page_from_with_options(&db, "core-1", "t1", 100, None, None, 60).unwrap();
        assert_eq!(all.items.len(), 50);
        assert_eq!(all.before, None);

        // Delta `after=47` returns strictly newer rows (48, 49, 50) in ascending order.
        let delta = History::page_from_with_options(&db, "core-1", "t1", 100, None, Some(47), 60).unwrap();
        let ids: Vec<i64> = delta.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![48, 49, 50]);
        assert_eq!(delta.before, None);
        assert_eq!(delta.more, Some(false));

        // Delta `after=50` when unchanged returns an empty array.
        let empty = History::page_from_with_options(&db, "core-1", "t1", 100, None, Some(50), 60).unwrap();
        assert!(empty.items.is_empty());
        assert_eq!(empty.before, None);
        assert_eq!(empty.more, Some(false));
    }

    #[test]
    fn history_delta_after_large_offline_gap_returns_newest_tail_with_more_and_gap_cursor() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("db")).unwrap();
        let db = history.db().unwrap();

        for i in 1..=150_i64 {
            db.execute(
                "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (?1, 'core-1', 't1', 100, 'jarvis', 'reply', 'sent', ?2, ?3)",
                params![i, format!("Msg {i}"), i * 100],
            )
            .unwrap();
        }

        // Large offline gap (>60 newer rows): returns the newest 60 rows (91..=150) in ASC order,
        // sets `more: Some(true)` and `before: Some(91)` so the client jumps straight to the tail.
        let gap = History::page_from_with_options(&db, "core-1", "t1", 100, None, Some(10), 60).unwrap();
        assert_eq!(gap.items.len(), 60);
        assert_eq!(gap.items.first().unwrap().id, 91);
        assert_eq!(gap.items.last().unwrap().id, 150);
        assert_eq!(gap.before, Some(91));
        assert_eq!(gap.more, Some(true));
        let gap_json = serde_json::to_value(&gap).unwrap();
        assert_eq!(gap_json["more"], true);
        assert_eq!(gap_json["before"], 91);

        // Exact boundary: 60 newer rows (91..=150) after 90 -> no gap (`more: Some(false)`, `before: None`).
        let exact = History::page_from_with_options(&db, "core-1", "t1", 100, None, Some(90), 60).unwrap();
        assert_eq!(exact.items.len(), 60);
        assert_eq!(exact.items.first().unwrap().id, 91);
        assert_eq!(exact.items.last().unwrap().id, 150);
        assert_eq!(exact.before, None);
        assert_eq!(exact.more, Some(false));

        // Just over boundary: 61 newer rows (90..=150) after 89 -> newest 60 (91..=150) with `more: Some(true)`.
        let overflow = History::page_from_with_options(&db, "core-1", "t1", 100, None, Some(89), 60).unwrap();
        assert_eq!(overflow.items.len(), 60);
        assert_eq!(overflow.items.first().unwrap().id, 91);
        assert_eq!(overflow.items.last().unwrap().id, 150);
        assert_eq!(overflow.before, Some(91));
        assert_eq!(overflow.more, Some(true));

        // Non-delta page omits `more` from JSON serialization.
        let normal = History::page_from_with_options(&db, "core-1", "t1", 100, None, None, 60).unwrap();
        assert_eq!(normal.more, None);
        let normal_json = serde_json::to_value(&normal).unwrap();
        assert!(normal_json.get("more").is_none());
    }

    #[test]
    fn publish_artifact_tolerates_concurrent_immediate_writes_without_database_busy() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let (launch_id, key) = history
            .start_launch("core-1", "admin-bot", "Upload KYC PDF", None, "{}", "")
            .unwrap()
            .unwrap();
        let terminal: crate::core::Terminal =
            serde_json::from_value(serde_json::json!({"address":"t1","state":"live","created_ms":1}))
                .unwrap();
        history
            .finish(launch_id, State::Sent, None, Some(&terminal))
            .unwrap();

        // 1. Hold an IMMEDIATE write transaction longer than a short busy wait while publish_artifact runs.
        let db_path = history.file().to_path_buf();
        let (tx_locked, rx_locked) = std::sync::mpsc::channel();
        let locker = std::thread::spawn(move || {
            let mut conn = connection(&db_path).unwrap();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            tx_locked.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(350));
            tx.execute(
                "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES ('core-1', 't1', 1, 'admin-bot', 'reply', 'received', 'concurrent write', 100)",
                [],
            )
            .unwrap();
            tx.commit().unwrap();
        });
        rx_locked.recv().unwrap();

        let first_id = publish_artifact(history.file(), &key, "krs.pdf", b"%PDF-1.7-first")
            .expect("publish_artifact must tolerate concurrent IMMEDIATE writer")
            .expect("launch row exists");
        locker.join().unwrap();

        // 2. Hammer concurrent journal writers and parallel publish_artifact calls together.
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for writer_idx in 0..3_usize {
            let path = history.file().to_path_buf();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for iter in 0..15_usize {
                    let _ = run_queued_write_with_budget(&path, Duration::from_secs(10), |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        tx.execute(
                            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms)
                             VALUES ('core-1', 't1', 1, 'admin-bot', 'reply', 'received', ?1, ?2)",
                            params![format!("bg-{writer_idx}-{iter}"), (iter as i64) + 200],
                        )?;
                        std::thread::sleep(Duration::from_millis(5));
                        tx.commit()
                    })
                    .unwrap();
                }
            }));
        }
        let mut pub_handles = Vec::new();
        for pub_idx in 0..3_usize {
            let path = history.file().to_path_buf();
            let key = key.clone();
            let barrier = barrier.clone();
            pub_handles.push(std::thread::spawn(move || {
                barrier.wait();
                let mut ids = Vec::new();
                for iter in 0..5_usize {
                    let name = format!("doc-{pub_idx}-{iter}.pdf");
                    let payload = format!("payload-{pub_idx}-{iter}").into_bytes();
                    let id = publish_artifact(&path, &key, &name, &payload)
                        .expect("concurrent publish_artifact must not fail with DatabaseBusy")
                        .expect("launch row exists");
                    ids.push((id, name, payload));
                }
                ids
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
        let mut published = vec![(first_id, "krs.pdf".to_owned(), b"%PDF-1.7-first".to_vec())];
        for h in pub_handles {
            published.extend(h.join().unwrap());
        }
        assert_eq!(published.len(), 16);

        let db = history.db().unwrap();
        for (id, name, payload) in published {
            let (stored_name, stored_data): (String, Vec<u8>) = db
                .query_row(
                    "SELECT j.detail, a.data
                     FROM journal j JOIN artifacts a ON a.id = j.id
                     WHERE j.id = ?1 AND j.kind = 'artifact'",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(stored_name, name);
            assert_eq!(stored_data, payload);
        }
    }

    #[tokio::test]
    async fn recovered_hook_reply_suppresses_chain_evidence_when_newer_task_exists() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("journal.db")).unwrap();
        let (launch, key) = history
            .start_launch("core", "helper-bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live", "address": "t1", "created_ms": 100, "name": "helper-bot"
        }))
        .unwrap();
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();

        let make_snapshot = || -> crate::helpers::cli::ChainSnapshot {
            serde_json::from_value(serde_json::json!({
                "identity": {
                    "owner": "owner",
                    "parent": "parent",
                    "core": "core",
                    "source": "source",
                    "plan": { "repo": "/tmp/repo", "dir": "wt", "branch": "br" },
                    "base": "main",
                    "base_oid": "0000000",
                    "head": "1111111"
                },
                "check": "fp",
                "masked": "diff --git a/x b/x"
            }))
            .unwrap()
        };

        let MessageAdmission::New(older_q, _) = history
            .start_message("core", &agent, "First task", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected first task");
        };
        history.finish(older_q, State::Sent, None, None).unwrap();

        // No newer active task yet -> ChainEvidence is preserved.
        let (saved_current, evidence_current) = publish_recovered_hook_reply_on(
            &history.db().unwrap(),
            &key,
            "Antigravity CLI",
            "On-time recovered reply.",
            "agy:current",
            older_q,
            Some(make_snapshot()),
        )
        .unwrap();
        assert!(saved_current);
        assert!(
            evidence_current.is_some(),
            "evidence should be emitted when no newer task exists"
        );

        // Once a newer active task exists on the same launch, delayed recovery for older_q
        // must suppress ChainEvidence so it never captures against the helper's newer state.
        let MessageAdmission::New(newer_q, _) = history
            .start_message("core", &agent, "Second task", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected newer task");
        };
        history.finish(newer_q, State::Sent, None, None).unwrap();

        let (saved_stale, evidence_stale) = publish_recovered_hook_reply_on(
            &history.db().unwrap(),
            &key,
            "Antigravity CLI",
            "Delayed reply for older task.",
            "agy:stale",
            older_q,
            Some(make_snapshot()),
        )
        .unwrap();
        assert!(saved_stale);
        assert!(
            evidence_stale.is_none(),
            "evidence must be None when a newer active task exists on the same launch"
        );
    }

    #[tokio::test]
    async fn invalid_system_dispatch_never_leaks_into_reply_links() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("journal.db")).unwrap();
        let (launch, key) = history
            .start_launch("core", "alpha-bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live", "address": "t1", "created_ms": 100, "name": "alpha-bot"
        }))
        .unwrap();
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();

        let MessageAdmission::New(sys_dispatch, _) = history
            .start_message("core", &agent, "System replay dispatch", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected system dispatch task");
        };
        history.finish(sys_dispatch, State::Sent, None, None).unwrap();

        let db = history.db().unwrap();
        db.execute("UPDATE journal SET task_origin='system' WHERE id=?1", [sys_dispatch])
            .unwrap();

        // 1. Non-Live ReplyLinks::Captured whose quota_replay_original returns None at commit.
        let (saved, _) = publish_recovered_hook_reply_on(
            &db,
            &key,
            "Codex",
            "Captured reply after invalidation.",
            "codex:captured-invalid",
            sys_dispatch,
            None,
        )
        .unwrap();
        assert!(saved);
        let captured_reply_id: i64 = db
            .query_row(
                "SELECT id FROM journal WHERE event_key='codex:captured-invalid'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        // 2. Explicit tag on ReplyLinks::Live whose quota_replay_original returns None at commit.
        db.execute(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES ('core', 't1', 100, 'alpha-bot', 'reply', 'received', 'Explicit reply', 999)",
            [],
        )
        .unwrap();
        let explicit_reply_id = db.last_insert_rowid();
        stamp_reply_links(
            &db,
            &key,
            explicit_reply_id,
            "core",
            Some("t1"),
            Some(100),
            &[sys_dispatch],
            ReplyLinks::Live,
            true,
        )
        .unwrap();

        for reply_id in [captured_reply_id, explicit_reply_id] {
            let reply_to_id: Option<i64> = db
                .query_row("SELECT reply_to_id FROM journal WHERE id=?1", [reply_id], |r| r.get(0))
                .unwrap();
            assert_eq!(reply_to_id, None, "reply {reply_id} must remain unlinked");

            let link_count: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM journal_reply_links WHERE reply_id=?1",
                    [reply_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(link_count, 0, "reply {reply_id} must have 0 journal_reply_links rows");
        }
    }

    fn insert_steer_row(db: &Connection, core_id: &str, agent: &Terminal, text: &str) -> i64 {
        db.query_row(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
             VALUES (?1, ?2, ?3, ?4, 'task', 'sent', ?5, 'steer', ?6)
             RETURNING id",
            params![core_id, agent.address, agent.created_ms, agent.display_name(), text, now()],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn steer_mid_turn_preserves_user_task_reply_links_and_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("journal.db")).unwrap();
        let (launch, key) = history
            .start_launch("core", "backlot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live", "address": "t894", "created_ms": 100, "name": "backlot"
        }))
        .unwrap();
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();

        // Active user turn T1 + multiple mid-turn steers S1, S2.
        let MessageAdmission::New(t1, _) = history
            .start_message("core", &agent, "Is c++ more efficient than three.js ?", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected user task T1");
        };
        history.set_active_task_from_journal(&key, t1).unwrap();
        history.finish(t1, State::Sent, None, None).unwrap();

        let (s1, s2) = {
            let db = history.db().unwrap();
            (
                insert_steer_row(&db, "core", &agent, "and ability to model faces"),
                insert_steer_row(&db, "core", &agent, "also check shader latency"),
            )
        };
        // Even if a steer delivery path calls set_active_task_from_journal, T1 must stay active.
        history.set_active_task_from_journal(&key, s1).unwrap();
        history.set_active_task_from_journal(&key, s2).unwrap();
        let active: Option<(i64, i64)> = history
            .db()
            .unwrap()
            .query_row(
                "SELECT task_id, is_user FROM session_active_task WHERE launch_key=?1",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .unwrap();
        assert_eq!(active, Some((t1, 1)), "mid-turn steer must not overwrite active user task");

        assert!(
            publish_reply(
                history.file(),
                &key,
                "Codex",
                "C++ is the better foundation for facial modeling.",
                Some("codex:r1"),
            )
            .unwrap()
        );
        let db = history.db().unwrap();
        let (r1, reply_to): (i64, Option<i64>) = db
            .query_row(
                "SELECT id, reply_to_id FROM journal WHERE event_key='codex:r1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(reply_to, Some(t1));
        let linked_tasks: Vec<i64> = db
            .prepare("SELECT task_id FROM journal_reply_links WHERE reply_id=?1 ORDER BY task_id")
            .unwrap()
            .query_map([r1], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(linked_tasks, vec![t1]);
        let receipt_reply: Option<i64> = db
            .query_row("SELECT reply FROM task_reply_receipts WHERE task=?1", [t1], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(receipt_reply, Some(r1));
        assert!(unanswered_user_questions(&db, &key).unwrap().is_empty());
    }

    #[tokio::test]
    async fn steer_never_hijacks_subsequent_person_pending_user_task_or_triggers_false_nags() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("journal.db")).unwrap();
        let (launch, key) = history
            .start_launch("core", "backlot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live", "address": "t894", "created_ms": 100, "name": "backlot"
        }))
        .unwrap();
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();

        // 1. T1 (task_origin='user') delivered and active.
        let MessageAdmission::New(t1, _) = history
            .start_message("core", &agent, "Is c++ more efficient than three.js ?", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected T1");
        };
        history.set_active_task_from_journal(&key, t1).unwrap();
        history.finish(t1, State::Sent, None, None).unwrap();

        // 2. T2 (task_origin='user') queued in person_pending BEFORE S1 arrives (so T2.id < S1.id).
        let MessageAdmission::New(t2, _) = history
            .start_message("core", &agent, "I'm talking about token usage", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected T2");
        };
        history
            .enqueue_person_pending_with_triage(None, "core", &agent, t2, "I'm talking about token usage", false)
            .unwrap();

        // 3. S1 (detail='steer', task_origin=NULL) steered mid-turn into T1 (S1.id > T2.id).
        let s1 = {
            let db = history.db().unwrap();
            let s1 = insert_steer_row(&db, "core", &agent, "and ability to model faces");
            assert!(s1 > t2 && t2 > t1);
            // Simulate Codex structured stream clearing session_active_task on turn/completed
            // just before the Codex Stop hook runs publish_reply.
            clear_active_task_up_to_on(&db, &key, t1).unwrap();
            s1
        };

        // 4. R1 arrives for Turn 1 (T1 + S1): must link to T1 (never S1).
        assert!(
            publish_reply(
                history.file(),
                &key,
                "Codex",
                "C++ is the better foundation for Backlot's facial modeling engine.",
                Some("codex:r1"),
            )
            .unwrap()
        );
        let r1: i64 = {
            let db = history.db().unwrap();
            let (r1, reply_to): (i64, Option<i64>) = db
                .query_row("SELECT id, reply_to_id FROM journal WHERE event_key='codex:r1'", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(reply_to, Some(t1), "R1 must attribute to T1, not S1");
            let r1_links: Vec<i64> = db
                .prepare("SELECT task_id FROM journal_reply_links WHERE reply_id=?1 ORDER BY task_id")
                .unwrap()
                .query_map([r1], |r| r.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(r1_links, vec![t1]);
            let t1_receipt: Option<i64> = db
                .query_row("SELECT reply FROM task_reply_receipts WHERE task=?1", [t1], |r| r.get(0))
                .optional()
                .unwrap();
            assert_eq!(t1_receipt, Some(r1));
            r1
        };

        // 5. Queued person_pending T2 is now delivered after R1, then turn/completed clears
        // session_active_task before R2 arrives via Stop hook.
        {
            let db = history.db().unwrap();
            db.execute("UPDATE person_pending SET state='delivered' WHERE task=?1", [t2])
                .unwrap();
        }
        history.set_active_task_from_journal(&key, t2).unwrap();
        history.finish(t2, State::Sent, None, None).unwrap();
        clear_active_task_up_to_on(&history.db().unwrap(), &key, t2).unwrap();

        // 6. R2 arrives for Turn 2 (T2): must link to T2, NEVER back to stale S1!
        assert!(
            publish_reply(
                history.file(),
                &key,
                "Codex",
                "For AI token usage, Three.js often requires less code.",
                Some("codex:r2"),
            )
            .unwrap()
        );
        let db = history.db().unwrap();
        let (r2, reply_to_2): (i64, Option<i64>) = db
            .query_row("SELECT id, reply_to_id FROM journal WHERE event_key='codex:r2'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(reply_to_2, Some(t2), "R2 must attribute to T2, never stale S1");
        let r2_links: Vec<i64> = db
            .prepare("SELECT task_id FROM journal_reply_links WHERE reply_id=?1 ORDER BY task_id")
            .unwrap()
            .query_map([r2], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(r2_links, vec![t2]);
        let t2_receipt: Option<i64> = db
            .query_row("SELECT reply FROM task_reply_receipts WHERE task=?1", [t2], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(t2_receipt, Some(r2));
        let s1_links: i64 = db
            .query_row("SELECT COUNT(*) FROM journal_reply_links WHERE task_id=?1", [s1], |r| r.get(0))
            .unwrap();
        assert_eq!(s1_links, 0, "stale steer S1 must not hijack R1 ({r1}) or R2 ({r2})");

        // 7. Unanswered-message check produces zero false nags for T1 or T2.
        let unanswered = unanswered_user_questions(&db, &key).unwrap();
        assert!(unanswered.is_empty(), "expected zero unanswered user messages, got {unanswered:?}");
        assert_eq!(crate::bots::desk::unanswered_rider(&unanswered), None);
    }

    #[tokio::test]
    async fn unanswered_user_task_after_steer_with_no_reply_remains_detectable() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("journal.db")).unwrap();
        let (launch, key) = history
            .start_launch("core", "backlot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live", "address": "t894", "created_ms": 100, "name": "backlot"
        }))
        .unwrap();
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();

        let MessageAdmission::New(t1, _) = history
            .start_message("core", &agent, "Did the migration succeed?", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected T1");
        };
        history.set_active_task_from_journal(&key, t1).unwrap();
        history.finish(t1, State::Sent, None, None).unwrap();

        let db = history.db().unwrap();
        let _s1 = insert_steer_row(&db, "core", &agent, "check production logs too");

        // No reply arrived: T1 must remain unlinked and detectable.
        let link_count: i64 = db
            .query_row("SELECT COUNT(*) FROM journal_reply_links WHERE task_id=?1", [t1], |r| r.get(0))
            .unwrap();
        let receipt_count: i64 = db
            .query_row("SELECT COUNT(*) FROM task_reply_receipts WHERE task=?1", [t1], |r| r.get(0))
            .unwrap();
        assert_eq!(link_count, 0);
        assert_eq!(receipt_count, 0);

        let unanswered = unanswered_user_questions(&db, &key).unwrap();
        assert_eq!(unanswered.len(), 1);
        assert_eq!(unanswered[0].id, t1);
        let rider = crate::bots::desk::unanswered_rider(&unanswered).unwrap();
        assert!(rider.contains(&format!("#{t1}")), "expected rider to reference #{t1}: {rider}");
    }

    #[tokio::test]
    async fn steer_explicit_reply_to_and_standalone_steer_without_user_task() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("journal.db")).unwrap();
        let (launch, key) = history
            .start_launch("core", "backlot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live", "address": "t894", "created_ms": 100, "name": "backlot"
        }))
        .unwrap();
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();
        // Mark the boot launch row as a system launch (no user task yet).
        history
            .db()
            .unwrap()
            .execute("UPDATE journal SET task_origin='system' WHERE id=?1", [launch])
            .unwrap();

        // 1. Standalone steer on a fresh session (no prior user task) links cleanly via Tier 3.
        let s_fresh = insert_steer_row(&history.db().unwrap(), "core", &agent, "Quick standalone nudge");
        assert!(publish_reply(history.file(), &key, "Codex", "Handled nudge.", Some("codex:sf")).unwrap());
        let db = history.db().unwrap();
        let sf_reply_to: Option<i64> = db
            .query_row("SELECT reply_to_id FROM journal WHERE event_key='codex:sf'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sf_reply_to, Some(s_fresh));

        // 2. A subsequent unsolicited reply must NOT re-link back to the already-answered steer.
        drop(db);
        assert!(publish_reply(history.file(), &key, "Codex", "Extra note.", Some("codex:sf2")).unwrap());
        let db = history.db().unwrap();
        let sf2_reply_to: Option<i64> = db
            .query_row("SELECT reply_to_id FROM journal WHERE event_key='codex:sf2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sf2_reply_to, None);

        // 3. Standalone steer after an already-answered user task T0 links to S_after (not T0).
        drop(db);
        let MessageAdmission::New(t0, _) = history
            .start_message("core", &agent, "Initial check", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected T0");
        };
        history.set_active_task_from_journal(&key, t0).unwrap();
        history.finish(t0, State::Sent, None, None).unwrap();
        assert!(publish_reply(history.file(), &key, "Codex", "Initial ok.", Some("codex:t0")).unwrap());
        let s_after = insert_steer_row(&history.db().unwrap(), "core", &agent, "Follow-up on idle");
        assert!(publish_reply(history.file(), &key, "Codex", "Follow-up ok.", Some("codex:sa")).unwrap());
        let sa_reply_to: Option<i64> = history
            .db()
            .unwrap()
            .query_row("SELECT reply_to_id FROM journal WHERE event_key='codex:sa'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sa_reply_to, Some(s_after));

        // 3b. A subsequent unsolicited reply after the answered standalone steer must remain
        // unlinked rather than falling back to the older answered user task T0.
        assert!(publish_reply(history.file(), &key, "Codex", "Unsolicited note.", Some("codex:sa2")).unwrap());
        let db = history.db().unwrap();
        let (sa2_id, sa2_reply_to): (i64, Option<i64>) = db
            .query_row(
                "SELECT id, reply_to_id FROM journal WHERE event_key='codex:sa2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(sa2_reply_to, None);
        let sa2_links: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM journal_reply_links WHERE reply_id=?1",
                [sa2_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sa2_links, 0);
        drop(db);

        // 4. Explicit [reply-to:ID] overrides implicit attribution cleanly.
        let MessageAdmission::New(t1, _) = history
            .start_message("core", &agent, "First question", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected T1");
        };
        history.finish(t1, State::Sent, None, None).unwrap();
        let MessageAdmission::New(t2, _) = history
            .start_message("core", &agent, "Second question", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected T2");
        };
        history.set_active_task_from_journal(&key, t2).unwrap();
        history.finish(t2, State::Sent, None, None).unwrap();
        let _s_mid = insert_steer_row(&history.db().unwrap(), "core", &agent, "steer during T2");

        assert!(
            publish_reply(
                history.file(),
                &key,
                "Codex",
                &format!("[reply-to:{t1}] Answering first question."),
                Some("codex:exp"),
            )
            .unwrap()
        );
        let db = history.db().unwrap();
        let exp_reply_to: Option<i64> = db
            .query_row("SELECT reply_to_id FROM journal WHERE event_key='codex:exp'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(exp_reply_to, Some(t1));
        // T2 remains unanswered until answered.
        let remaining = unanswered_user_questions(&db, &key).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, t2);
    }

    #[tokio::test]
    async fn steer_after_non_final_progress_reply_preserves_user_task_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("journal.db")).unwrap();
        let (launch, key) = history
            .start_launch("core", "backlot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "state": "live", "address": "t895", "created_ms": 100, "name": "backlot"
        }))
        .unwrap();
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();

        // Active user task T1.
        let MessageAdmission::New(t1, _) = history
            .start_message("core", &agent, "Run full verification", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected T1");
        };
        history.set_active_task_from_journal(&key, t1).unwrap();
        history.finish(t1, State::Sent, None, None).unwrap();

        // Non-final progress reply (final_answer=false) links in journal_reply_links
        // but does NOT write a task_reply_receipts row.
        assert!(publish_reply(history.file(), &key, "Progress", "Running checks...", Some("prog:1")).unwrap());
        {
            let db = history.db().unwrap();
            let prog_id: i64 = db
                .query_row("SELECT id FROM journal WHERE event_key='prog:1'", [], |r| r.get(0))
                .unwrap();
            let prog_links: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM journal_reply_links WHERE reply_id=?1 AND task_id=?2",
                    params![prog_id, t1],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(prog_links, 1);
            let receipts_before: i64 = db
                .query_row("SELECT COUNT(*) FROM task_reply_receipts WHERE task=?1", [t1], |r| r.get(0))
                .unwrap();
            assert_eq!(receipts_before, 0);
        }

        // Mid-turn steer S1 arrives and session_active_task is cleared before the final reply.
        let s1 = insert_steer_row(&history.db().unwrap(), "core", &agent, "Also check release build");
        history
            .db()
            .unwrap()
            .execute("DELETE FROM session_active_task WHERE launch_key=?1", [&key])
            .unwrap();

        // Final reply R1 (final_answer=true) must still link to T1 and write task_reply_receipts(T1, R1).
        assert!(publish_reply(history.file(), &key, "Codex", "Verification passed.", Some("codex:r1")).unwrap());
        let db = history.db().unwrap();
        let (r1_id, r1_reply_to): (i64, Option<i64>) = db
            .query_row(
                "SELECT id, reply_to_id FROM journal WHERE event_key='codex:r1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(r1_reply_to, Some(t1));
        let receipt_reply: i64 = db
            .query_row("SELECT reply FROM task_reply_receipts WHERE task=?1", [t1], |r| r.get(0))
            .unwrap();
        assert_eq!(receipt_reply, r1_id);
        let steer_links: i64 = db
            .query_row("SELECT COUNT(*) FROM journal_reply_links WHERE task_id=?1", [s1], |r| r.get(0))
            .unwrap();
        assert_eq!(steer_links, 0);
    }

    fn insert_steer_status(db: &Connection, bot: &str, client_id: &str, task: i64, state: &str) {
        db.execute(
            "INSERT OR REPLACE INTO task_status(bot, client_id, task, state) VALUES(?1, ?2, ?3, ?4)",
            params![bot, client_id, task, state],
        )
        .unwrap();
    }

    fn has_task_status(db: &Connection, task: i64) -> bool {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_status WHERE task=?1)",
            [task],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn test_live_terminal(address: &str, created_ms: u64, name: &str) -> Terminal {
        serde_json::from_value(serde_json::json!({
            "state": "live", "address": address, "created_ms": created_ms, "name": name
        }))
        .unwrap()
    }

    fn insert_system_task_row(db: &Connection, core_id: &str, agent: &Terminal, text: &str) -> i64 {
        db.query_row(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, task_origin, at_ms)
             VALUES (?1, ?2, ?3, ?4, 'task', 'sent', ?5, 'system', ?6)
             RETURNING id",
            params![core_id, agent.address, agent.created_ms, agent.display_name(), text, now()],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn real_reply_retires_back_to_back_steer_statuses_without_linking_steers() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("h.db")).unwrap();
        let (launch, key) = history.start_launch("core", "research", "Boot", None, "{}", "").unwrap().unwrap();
        let agent = test_live_terminal("term-steer-1", 100, "research");
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();

        let MessageAdmission::New(t1, _) = history
            .start_message("core", &agent, "Research topic", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected user task t1");
        };
        history.set_active_task_from_journal(&key, t1).unwrap();
        history.finish(t1, State::Sent, None, None).unwrap();

        let s1 = insert_steer_row(&history.db().unwrap(), "core", &agent, "First steer");
        let s2 = insert_steer_row(&history.db().unwrap(), "core", &agent, "Second steer");
        {
            let db = history.db().unwrap();
            insert_steer_status(&db, "bot-1", "c-t1", t1, "working");
            insert_steer_status(&db, "bot-1", "c-s1", s1, "steer_accepted");
            insert_steer_status(&db, "bot-1", "c-s2", s2, "steer_accepted");
        }

        // One reply linked only to t1 must retire t1 AND both back-to-back accepted steers,
        // without creating reply links or receipts for the steers.
        assert!(publish_reply(history.file(), &key, "Codex", "Answered all three.", Some("r:1")).unwrap());
        let db = history.db().unwrap();
        let reply_to: Option<i64> = db
            .query_row("SELECT reply_to_id FROM journal WHERE event_key='r:1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(reply_to, Some(t1));
        assert!(!has_task_status(&db, t1));
        assert!(!has_task_status(&db, s1));
        assert!(!has_task_status(&db, s2));
        for steer in [s1, s2] {
            let links: i64 = db
                .query_row("SELECT COUNT(*) FROM journal_reply_links WHERE task_id=?1", [steer], |r| r.get(0))
                .unwrap();
            let receipts: i64 = db
                .query_row("SELECT COUNT(*) FROM task_reply_receipts WHERE task=?1", [steer], |r| r.get(0))
                .unwrap();
            assert_eq!(links, 0);
            assert_eq!(receipts, 0);
        }
    }

    #[tokio::test]
    async fn unlinked_reply_and_intervening_user_task_retire_steer_status_without_links() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("h.db")).unwrap();
        let (launch, key) = history.start_launch("core", "research", "Boot", None, "{}", "").unwrap().unwrap();
        let agent = test_live_terminal("term-steer-2", 200, "research");
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();

        // Case 1: unlinked reply (reply_to_id IS NULL because active task is non-user/system).
        let sys = insert_system_task_row(&history.db().unwrap(), "core", &agent, "Routine check");
        history.set_active_task_from_journal(&key, sys).unwrap();
        let s1 = insert_steer_row(&history.db().unwrap(), "core", &agent, "Steer during routine");
        insert_steer_status(&history.db().unwrap(), "bot-1", "c-s1", s1, "steer_accepted");

        assert!(publish_reply(history.file(), &key, "Codex", "Routine reply.", Some("r:unlinked")).unwrap());
        {
            let db = history.db().unwrap();
            let reply_to: Option<i64> = db
                .query_row("SELECT reply_to_id FROM journal WHERE event_key='r:unlinked'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(reply_to, None);
            assert!(!has_task_status(&db, s1));
            let links: i64 = db
                .query_row("SELECT COUNT(*) FROM journal_reply_links WHERE task_id=?1", [s1], |r| r.get(0))
                .unwrap();
            assert_eq!(links, 0);
        }

        // Case 2: intervening non-steer user task between steer and next real reply in same session.
        let s2 = insert_steer_row(&history.db().unwrap(), "core", &agent, "Steer before user2");
        insert_steer_status(&history.db().unwrap(), "bot-1", "c-s2", s2, "steer_accepted");
        let MessageAdmission::New(u2, _) = history
            .start_message("core", &agent, "Follow-up question", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected user task u2");
        };
        history.finish(u2, State::Sent, None, None).unwrap();
        // Force reply_to_id NULL via non-user active task to match the real-world unlinked shape.
        let sys2 = insert_system_task_row(&history.db().unwrap(), "core", &agent, "Wake");
        history.set_active_task_from_journal(&key, sys2).unwrap();

        assert!(publish_reply(history.file(), &key, "Codex", "Covers both.", Some("r:intervening")).unwrap());
        {
            let db = history.db().unwrap();
            assert!(!has_task_status(&db, s2));
            let links: i64 = db
                .query_row("SELECT COUNT(*) FROM journal_reply_links WHERE task_id=?1", [s2], |r| r.get(0))
                .unwrap();
            let receipts: i64 = db
                .query_row("SELECT COUNT(*) FROM task_reply_receipts WHERE task=?1", [s2], |r| r.get(0))
                .unwrap();
            assert_eq!(links, 0);
            assert_eq!(receipts, 0);
        }
    }

    #[tokio::test]
    async fn non_turn_stopped_empty_and_predating_replies_preserve_steer_status() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("h.db")).unwrap();
        let (launch, key) = history.start_launch("core", "research", "Boot", None, "{}", "").unwrap().unwrap();
        let (other_launch, other_key) = history.start_launch("core", "other", "Boot", None, "{}", "").unwrap().unwrap();
        let agent = test_live_terminal("term-steer-3", 300, "research");
        let other_agent = test_live_terminal("term-steer-other", 301, "other");
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();
        history.finish(other_launch, State::Sent, None, Some(&other_agent)).unwrap();

        let MessageAdmission::New(t1, _) = history
            .start_message("core", &agent, "Task 1", None, false, &[], None)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected user task t1");
        };
        history.finish(t1, State::Sent, None, None).unwrap();
        let s_accepted = insert_steer_row(&history.db().unwrap(), "core", &agent, "Accepted steer");
        let s_requested = insert_steer_row(&history.db().unwrap(), "core", &agent, "Requested steer");
        {
            let db = history.db().unwrap();
            insert_steer_status(&db, "bot-1", "c-acc", s_accepted, "steer_accepted");
            insert_steer_status(&db, "bot-1", "c-req", s_requested, "steer_requested");
        }

        // Empty reply, stopped/closed notices, fast_desk, and another session must not clear s_accepted.
        assert!(publish_reply(history.file(), &key, "Codex", "   ", Some("r:empty")).unwrap());
        assert!(publish_reply(history.file(), &key, crate::helpers::STOPPED_SOURCE, "Stopped.", Some("r:stop")).unwrap());
        assert!(publish_reply(history.file(), &key, crate::helpers::CLOSED_SOURCE, "Closed.", Some("r:close")).unwrap());
        assert!(publish_reply(history.file(), &key, "fast_desk", "Quick ack.", Some("r:fd")).unwrap());
        assert!(publish_reply(history.file(), &other_key, "Codex", "Other session.", Some("r:other")).unwrap());
        {
            let db = history.db().unwrap();
            assert!(has_task_status(&db, s_accepted));
            assert!(has_task_status(&db, s_requested));
        }

        // A delayed/recovered reply whose boundary predates s_accepted (finished before steer)
        // must not retire s_accepted either.
        assert!(publish_recovered_reply_on(
            &history.db().unwrap(),
            &key,
            "Codex",
            "Delayed answer to t1",
            "r:delayed",
            t1,
        )
        .unwrap());
        {
            let db = history.db().unwrap();
            assert!(has_task_status(&db, s_accepted));
            assert!(has_task_status(&db, s_requested));
        }

        // A live real reply clears s_accepted but leaves unaccepted s_requested untouched.
        assert!(publish_reply(history.file(), &key, "Codex", "Real answer.", Some("r:real")).unwrap());
        {
            let db = history.db().unwrap();
            assert!(!has_task_status(&db, s_accepted));
            assert!(has_task_status(&db, s_requested));
        }
    }

    #[test]
    fn transient_sqlite_error_rejects_abort_readonly_and_trigger_failures() {
        let mk = |code: i32| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        assert!(is_transient_sqlite_error(&mk(rusqlite::ffi::SQLITE_BUSY)));
        assert!(is_transient_sqlite_error(&mk(rusqlite::ffi::SQLITE_LOCKED)));
        assert!(is_transient_sqlite_error(&mk(15))); // SQLITE_PROTOCOL
        assert!(is_transient_sqlite_error(&mk(2826))); // SQLITE_IOERR_BLOCKED
        assert!(is_transient_sqlite_error(&mk(3850))); // SQLITE_IOERR_LOCK

        assert!(!is_transient_sqlite_error(&mk(rusqlite::ffi::SQLITE_ABORT)));
        assert!(!is_transient_sqlite_error(&mk(rusqlite::ffi::SQLITE_READONLY)));
        assert!(!is_transient_sqlite_error(&mk(rusqlite::ffi::SQLITE_CONSTRAINT)));
        assert!(!is_transient_sqlite_error(&mk(19 | (7 << 8)))); // SQLITE_CONSTRAINT_TRIGGER
        assert!(!is_transient_sqlite_error(&mk(rusqlite::ffi::SQLITE_CORRUPT)));
        assert!(!is_transient_sqlite_error(&mk(rusqlite::ffi::SQLITE_IOERR)));
    }

    #[test]
    fn publish_claude_hook_and_spooled_reply_distinguish_duplicate_event_key_from_missing_launch() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("h.db")).unwrap();
        let (launch, key) = history
            .start_launch("core", "worker-dup", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent = test_live_terminal("term-dup", 400, "worker-dup");
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();

        let event = "claude:sess-dup:prompt-dup:abc123";
        assert_eq!(
            publish_claude_hook_reply(
                history.file(),
                &key,
                "Claude Code",
                "Committed once.",
                Some(event),
                Duration::from_secs(1),
            ),
            ReplyPublishOutcome::Saved
        );

        // Retrying the exact already-committed event_key must return Saved, NEVER LaunchNotFound.
        assert_eq!(
            publish_claude_hook_reply(
                history.file(),
                &key,
                "Claude Code",
                "Committed once.",
                Some(event),
                Duration::from_secs(1),
            ),
            ReplyPublishOutcome::Saved
        );
        assert_eq!(
            history.publish_spooled_reply(&key, "Claude Code", "Committed once.", event, now()),
            ReplyPublishOutcome::Saved
        );

        let count: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply'",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        // A genuinely missing launch_key returns LaunchNotFound.
        let missing = "ffffffffffffffffffffffffffffffff";
        assert_eq!(
            publish_claude_hook_reply(
                history.file(),
                missing,
                "Claude Code",
                "Orphan.",
                Some("claude:missing:1"),
                Duration::from_secs(1),
            ),
            ReplyPublishOutcome::LaunchNotFound
        );
        assert_eq!(
            history.publish_spooled_reply(
                missing,
                "Claude Code",
                "Orphan.",
                "claude:missing:2",
                now(),
            ),
            ReplyPublishOutcome::LaunchNotFound
        );
    }

    #[test]
    fn publish_spooled_reply_saves_consecutive_identical_short_replies_for_distinct_tasks_within_60s() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("h.db")).unwrap();
        let (launch, key) = history
            .start_launch("core", "worker-done", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let agent = test_live_terminal("term-done", 401, "worker-done");
        history.finish(launch, State::Sent, None, Some(&agent)).unwrap();

        let (t1, _) = history
            .start_task("core", &agent, "First task", None, false, &[])
            .unwrap();
        history.finish(t1, State::Sent, None, None).unwrap();
        history
            .db()
            .unwrap()
            .execute("UPDATE journal SET task_origin='user' WHERE id=?1", [t1])
            .unwrap();

        // Task 1's "Done." was saved via claude-recovered:% within the last 60s.
        assert!(
            publish_recovered_reply_on(
                &history.db().unwrap(),
                &key,
                "Claude Code",
                "Done.",
                &format!("claude-recovered:m1:{t1}"),
                t1,
            )
            .unwrap()
        );

        // Task 2 arrives right away (within 60s) and also gets a spooled "Done." reply.
        let (t2, _) = history
            .start_task("core", &agent, "Second task", None, false, &[])
            .unwrap();
        history.finish(t2, State::Sent, None, None).unwrap();
        history
            .db()
            .unwrap()
            .execute("UPDATE journal SET task_origin='user' WHERE id=?1", [t2])
            .unwrap();
        history.set_active_task(&key, t2, true).unwrap();

        let spooled_at = now() + 1;
        assert_eq!(
            history.publish_spooled_reply(
                &key,
                "Claude Code",
                "Done.",
                "claude:s:p2:done",
                spooled_at,
            ),
            ReplyPublishOutcome::Saved
        );

        // Task 3 with an explicit [reply-to:<t3>] tag within 60s is also saved.
        let (t3, _) = history
            .start_task("core", &agent, "Third task", None, false, &[])
            .unwrap();
        history.finish(t3, State::Sent, None, None).unwrap();
        history
            .db()
            .unwrap()
            .execute("UPDATE journal SET task_origin='user' WHERE id=?1", [t3])
            .unwrap();
        assert_eq!(
            history.publish_spooled_reply(
                &key,
                "Claude Code",
                &format!("[reply-to:{t3}] Done."),
                "claude:s:p3:done",
                spooled_at + 1,
            ),
            ReplyPublishOutcome::Saved
        );

        let rows: Vec<(String, Option<i64>)> = history
            .db()
            .unwrap()
            .prepare("SELECT text, reply_to_id FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id")
            .unwrap()
            .query_map([&key], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("Done.".to_owned(), Some(t1)),
                ("Done.".to_owned(), Some(t2)),
                ("Done.".to_owned(), Some(t3)),
            ]
        );

        // Conversely, with no newer unanswered task after t1/t2/t3, a delayed spool duplicate of
        // the recovered "Done." reply is deduplicated without adding a fourth row.
        assert_eq!(
            history.publish_spooled_reply(
                &key,
                "Claude Code",
                "Done.",
                "claude:s:p1-late-dup:done",
                spooled_at + 2,
            ),
            ReplyPublishOutcome::Saved
        );
        let total: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply'",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(total, 3);
    }
}
