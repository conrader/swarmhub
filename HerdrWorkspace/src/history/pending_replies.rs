//! Durable fallback for keyed Codex Stop events when a WAL writer is stalled.
//! Only replies are retried. No prompt is ever replayed from this directory.
use super::*;
use sha2::{Digest, Sha256};
use std::io::ErrorKind;

#[derive(Serialize, Deserialize)]
pub(super) struct Pending {
    #[serde(default)]
    captured_at: Option<SystemTime>,
    launch: String,
    event: String,
    text: String,
    // Capture the original target while WAL readers can still see it.
    // None is meaningful for a helper turn and must never be re-resolved.
    target: Option<i64>,
    #[serde(default)]
    explicit: Vec<i64>,
    after: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chain: Option<crate::helpers::cli::ChainSnapshot>,
}

// Separate from the directory lock used to quarantine invalid records.
// Hook processes and the background drain must take this before scanning.
pub(super) fn publication_lock(path: &Path) -> Result<File, StoreError> {
    let lock = private_file(&path.with_extension("pending-replies.lock")).map_err(|_| StoreError)?;
    lock.lock().map_err(|_| StoreError)?;
    Ok(lock)
}

fn folder(path: &Path) -> PathBuf {
    path.with_extension("pending-replies")
}

fn file(path: &Path, launch: &str, event: &str) -> PathBuf {
    let hash = Sha256::digest(format!("{launch}\0{event}"));
    folder(path).join(format!("{hash:x}.json"))
}

pub(super) fn exists(path: &Path, launch: &str, event: &str) -> bool {
    validated(path, &file(path, launch, event)).is_some()
}

// A retry and a drain may discover the same broken file. Serialize the
// recheck and rename so neither can quarantine a replacement from the other.
fn validated(path: &Path, record: &Path) -> Option<Pending> {
    if !record.is_file() {
        return None;
    }
    if let Ok(data) = read(path, record) {
        return Some(data);
    }
    let dir = File::open(folder(path)).ok()?;
    dir.lock().ok()?;
    if let Ok(data) = read(path, record) {
        return Some(data);
    }
    if record.is_file() {
        let quarantine = record.with_extension(format!("{}.corrupt", now()));
        if fs::rename(record, quarantine).is_err() {
            eprintln!("Cannot quarantine an unreadable queued Codex reply.");
        }
    }
    None
}

pub(super) fn capture(
    path: &Path,
    launch: &str,
    event: &str,
    text: &str,
) -> Result<Option<Pending>, StoreError> {
    let captured_at = Some(SystemTime::now());
    let mut reader = open_reader(path)?;
    let db = reader.transaction()?;
    let session = db
        .query_row(
            "SELECT core_id,address,created_ms FROM journal WHERE launch_key=?1",
            [launch],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((core, addr, created)) = session else {
        return Ok(None);
    };
    let after = db.query_row("SELECT max(id) FROM journal", [], |row| row.get(0))?;
    let (ids, clean) = parse_reply_to_tag(text);
    let explicit =
        explicit_reply_tasks(&db, launch, i64::MAX, &core, addr.as_deref(), created, &ids)?;
    let target = if explicit.is_empty() {
        implicit_reply_task(&db, launch, i64::MAX, &core, addr.as_deref(), created)?
    } else {
        None
    };
    let chain = if clean.trim().is_empty() {
        None
    } else {
        crate::helpers::cli::snapshot_chain(&db, launch, Some(event))
    };
    db.commit()?;
    Ok(Some(Pending {
        chain,
        captured_at,
        launch: launch.into(),
        event: event.into(),
        text: text.into(),
        target,
        explicit,
        after: Some(after),
    }))
}

pub(super) fn persist(path: &Path, data: Pending) -> Result<bool, StoreError> {
    let dir = folder(path);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|_| StoreError)?;
    let meta = fs::symlink_metadata(&dir).map_err(|_| StoreError)?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        return Err(StoreError);
    }
    let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(|_| StoreError)?;
    serde_json::to_writer(tmp.as_file_mut(), &data).map_err(|_| StoreError)?;
    tmp.as_file().sync_all().map_err(|_| StoreError)?;
    let record = file(path, &data.launch, &data.event);
    // A competing writer may have installed a file since the first check.
    let saved = match tmp.persist_noclobber(&record) {
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
            if validated(path, &record).is_some() {
                return Ok(true);
            }
            e.file.persist_noclobber(&record)
        }
        result => result,
    };
    match saved {
        Ok(_) => File::open(dir)
            .and_then(|f| f.sync_all())
            .map_err(|_| StoreError)?,
        Err(e)
            if e.error.kind() == ErrorKind::AlreadyExists && validated(path, &record).is_some() =>
        {
            ()
        }
        Err(_) => return Err(StoreError),
    }
    Ok(true)
}

fn read(path: &Path, record: &Path) -> Result<Pending, StoreError> {
    let data: Pending = serde_json::from_reader(File::open(record).map_err(|_| StoreError)?)
        .map_err(|_| StoreError)?;
    if !data.event.starts_with("codex:") || file(path, &data.launch, &data.event) != record {
        return Err(StoreError);
    }
    Ok(data)
}

pub(super) fn publish(
    tx: &Connection,
    data: Pending,
) -> Result<(bool, Option<ChainEvidence>), StoreError> {
    // Legacy files only prove the launch and any saved implicit target existed.
    // Never resolve their raw tags against the current journal.
    let after = match data.after.or(data.target) {
        Some(id) => id,
        None => tx.query_row(
            "SELECT id FROM journal WHERE launch_key=?1",
            [&data.launch],
            |r| r.get(0),
        )?,
    };
    let captured_ns = data
        .captured_at
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .and_then(|elapsed| i64::try_from(elapsed.as_nanos()).ok());
    let mut tasks = data.explicit;
    tasks.extend(data.target);
    let (saved, inserted) = publish_reply_with_links(
        tx,
        &data.launch,
        "Codex",
        &data.text,
        Some(&data.event),
        ReplyLinks::Captured {
            tasks,
            after,
            captured_ns,
        },
    )?;
    Ok((saved, inserted.zip(data.chain)))
}

fn age_ms(at: Option<SystemTime>, now: SystemTime) -> u128 {
    at.and_then(|at| now.duration_since(at).ok())
        .unwrap_or_default()
        .as_millis()
}

pub(super) fn finish(record: &Path, at: Option<SystemTime>) {
    // A competing drain can commit and unlink the same event first.
    let outcome = match fs::remove_file(record) {
        Ok(()) => "published",
        Err(e) if e.kind() == ErrorKind::NotFound => return,
        Err(_) => "cleanup_failed",
    };
    eprintln!(
        "journal.pending_reply outcome={outcome} queue_age_ms={}",
        age_ms(at, SystemTime::now())
    );
}

// False means the database-wide writer stayed busy for the entire budget.
fn replay(path: &Path, record: &Path, data: Pending) -> Result<bool, StoreError> {
    let Some(mut db) = defer_if_busy(queued_writer(path))? else {
        return Ok(false);
    };
    let launch = data.launch.clone();
    let at = data.captured_at;
    let Some(tx) = background_write(&mut db)? else {
        return Ok(false);
    };
    let (saved, evidence) = publish(&tx, data)?;
    if !saved {
        return Err(StoreError);
    }
    commit_hook_reply(tx, path, &launch, evidence)?;
    // Retrying after a crash here is harmless: (reply_for,event_key) is unique.
    finish(record, at);
    crate::live_reply::notify_reply(path, &launch);
    crate::bots::desk::kick();
    Ok(true)
}

pub(super) type Queued = (Option<SystemTime>, PathBuf, Pending);

fn records(path: &Path) -> Result<Vec<Queued>, StoreError> {
    let dir = match fs::read_dir(folder(path)) {
        Ok(dir) => dir,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(StoreError),
    };
    let mut queued = Vec::new();
    for entry in dir {
        let entry = entry.map_err(|_| StoreError)?;
        let record = entry.path();
        if record.extension().is_some_and(|s| s == "json")
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            let Some(mut data) = validated(path, &record) else {
                continue;
            };
            let at = data
                .captured_at
                .or_else(|| entry.metadata().ok()?.modified().ok());
            data.captured_at = at;
            queued.push((at, record, data));
        }
    }
    Ok(queued)
}

fn sort_records(queued: &mut [Queued]) {
    queued.sort_by(|(at, path, _), (other, other_path, _)| (at, path).cmp(&(other, other_path)));
}

// The publication lock keeps the snapshot stable through writer admission.
pub(super) fn before(path: &Path, live: &Pending) -> Result<Vec<Queued>, StoreError> {
    let mut queued = records(path)?;
    queued.retain(|(at, _, data)| data.launch == live.launch && *at <= live.captured_at);
    sort_records(&mut queued);
    Ok(queued)
}

fn drain(path: &Path) {
    if !folder(path).is_dir() { return; }
    let Ok(_publication) = publication_lock(path) else { return };
    if let Ok(queued) = records(path) {
        replay_in_order(path, queued);
    }
}

fn replay_in_order(path: &Path, mut queued: Vec<Queued>) {
    sort_records(&mut queued);
    let mut blocked = std::collections::HashSet::new();
    for (at, record, data) in queued {
        if blocked.contains(&data.launch) {
            continue;
        }
        let launch = data.launch.clone();
        match replay(path, &record, data) {
            Ok(true) => continue,
            // One database-wide wait per pass, even with many launches.
            Ok(false) => {
                eprintln!(
                    "journal.pending_reply outcome=busy queue_age_ms={}",
                    age_ms(at, SystemTime::now())
                );
                break;
            }
            Err(_) => {
                eprintln!(
                    "journal.pending_reply outcome=failed queue_age_ms={}",
                    age_ms(at, SystemTime::now())
                );
                blocked.insert(launch);
            }
        }
    }
}

pub(super) fn start(path: PathBuf) {
    tokio::spawn(async move {
        loop {
            let journal = path.clone();
            let _ = tokio::task::spawn_blocking(move || drain(&journal)).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn save(path: &Path, launch: &str, event: &str, text: &str) -> Result<bool, StoreError> {
        persist(path, capture(path, launch, event, text)?.unwrap())
    }

    #[test]
    fn stalled_drain_preserves_capture_age_and_retries_once_after_unlock() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let path = history.file();
        let (task, key) = history
            .start_launch("core", "bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let mut db = history.db().unwrap();
        set_active_task_on(&db, &key, task, true).unwrap();
        let mut data = capture(path, &key, "codex:stall", "answer").unwrap().unwrap();
        let at = SystemTime::now();
        data.captured_at = Some(at - Duration::from_secs(61));
        persist(path, data).unwrap();
        let writer = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        let record = file(path, &key, "codex:stall");
        assert!(!replay(path, &record, read(path, &record).unwrap()).unwrap());
        let queued = records(path).unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(age_ms(queued[0].0, at), 61_000);
        assert_eq!(age_ms(Some(at), at - Duration::from_secs(1)), 0);
        writer.commit().unwrap();
        drain(path);
        // Replay the snapshot a competing drain took before the unlink.
        replay_in_order(path, queued);
        assert!(!record.exists());
        let count: i64 = db.query_row(
            "SELECT count(*) FROM journal j JOIN journal_reply_links l ON l.reply_id=j.id
             WHERE j.event_key='codex:stall' AND l.task_id=?1",
            [task], |r| r.get(0),
        ).unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn v151_replay_is_atomic_and_survives_legacy_writes_and_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let path = root.join("workspace.sqlite3");
        private_file(&path).unwrap();
        let legacy = Connection::open(&path).unwrap();
        for script in migrations().iter().take(151) {
            legacy.execute_batch(script).unwrap();
        }
        let version = |db: &Connection| {
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(version(&legacy), 151);
        legacy.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(1,'key','core','t1',1,'bot','task','sent','first',1);",
        ).unwrap();
        let layout = |db: &Connection| {
            db.query_row(
                "SELECT sql FROM sqlite_schema WHERE name='journal'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        };
        legacy.execute_batch(
            "CREATE TABLE journal_reply_boundaries(reply_id INTEGER PRIMARY KEY, after_id INTEGER NOT NULL);
             CREATE VIEW helper_replies AS SELECT id,id AS boundary FROM journal WHERE kind='reply';",
        ).unwrap();
        let original = layout(&legacy);
        drop(legacy);

        let history = History::open_at(&root).unwrap();
        let db = history.db().unwrap();
        assert_eq!(layout(&db), original);
        set_active_task_on(&db, "key", 1, true).unwrap();
        assert!(save(&path, "key", "codex:retry", "queued").unwrap());
        let record = file(&path, "key", "codex:retry");
        let bytes = fs::read(&record).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_boundary BEFORE INSERT ON journal_reply_boundaries
             BEGIN SELECT RAISE(ABORT,'write failed'); END;",
        )
        .unwrap();
        assert!(replay(&path, &record, read(&path, &record).unwrap()).is_err());
        assert_eq!(fs::read(&record).unwrap(), bytes);
        assert!(
            !db.prepare("SELECT 1 FROM journal WHERE kind='reply'")
                .unwrap()
                .exists([])
                .unwrap()
        );
        db.execute_batch("DROP TRIGGER reject_boundary").unwrap();
        replay(&path, &record, read(&path, &record).unwrap()).unwrap();
        drop(db);
        drop(history);

        // Rollback uses user_version and the old journal statements. It
        // doesn't need to read or populate the supplemental table.
        let legacy = connection(&path).unwrap();
        assert_eq!(version(&legacy), latest_version() as i64);
        assert_eq!(
            legacy
                .query_row(
                    "SELECT text FROM journal WHERE reply_for='key' AND reply_to_id=1",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .unwrap(),
            "queued"
        );
        legacy
            .execute_batch(
                "INSERT INTO journal(reply_for,core_id,agent,kind,state,text,at_ms)
             VALUES('key','core','bot','reply','received','ordinary',2);",
            )
            .unwrap();
        drop(legacy);

        let history = History::open_at(&root).unwrap();
        fs::write(&record, bytes).unwrap();
        replay(&path, &record, read(&path, &record).unwrap()).unwrap();
        let db = history.db().unwrap();
        let rows: Vec<(String, bool)> = db
            .prepare(
                "SELECT text,boundary=CASE WHEN text='queued' THEN 1 ELSE id END
             FROM helper_replies WHERE reply_for='key' ORDER BY boundary,id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![("queued".into(), true), ("ordinary".into(), true)]
        );
        assert_eq!(version(&db), latest_version() as i64);
        assert!(!record.exists());
    }

    #[test]
    fn newer_layout_is_rejected_without_relabeling_or_installing_boundaries() {
        let db = Connection::open_in_memory().unwrap();
        let newer = latest_version() + 1;
        db.pragma_update(None, "user_version", newer).unwrap();
        assert!(migrate(&db, None).is_err());
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, usize>(0))
                .unwrap(),
            newer
        );
        assert!(
            !db.prepare("SELECT 1 FROM sqlite_schema WHERE name='journal_reply_boundaries'")
                .unwrap()
                .exists([])
                .unwrap()
        );
    }

    #[test]
    fn queued_tags_only_link_tasks_valid_at_enqueue_and_legacy_tags_never_retarget() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let path = history.file();
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
             (1,'key','core','t1',1,'bot','task','sent','first',1),
             (2,NULL,'core','t1',1,'bot','task','sent','second',2),
             (3,'other','core','t2',2,'bot','task','sent','other session',3);",
        ).unwrap();
        set_active_task_on(&db, "key", 1, true).unwrap();
        assert!(save(path, "key", "codex:mixed", "[reply-to:4,3,2,1] mixed").unwrap());
        assert!(save(path, "key", "codex:future", "[reply-to:4] fallback").unwrap());
        fs::write(
            file(path, "key", "codex:legacy"),
            r#"{"launch":"key","event":"codex:legacy","text":"[reply-to:4] legacy","target":1}"#,
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(4,'core','t1',1,'bot','task','sent','later',4);",
        )
        .unwrap();
        set_active_task_on(&db, "key", 4, true).unwrap();
        drain(path);
        assert!(publish_reply_on(&db, "key", "Codex", "[reply-to:4] live", None).unwrap());
        let rows: Vec<(String, i64, i64)> = db.prepare(
            "SELECT j.text,j.reply_to_id,l.task_id FROM journal j JOIN journal_reply_links l ON l.reply_id=j.id
             ORDER BY j.text,l.task_id",
        ).unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap().collect::<Result<_,_>>().unwrap();
        assert_eq!(
            rows,
            vec![
                ("fallback".into(), 1, 1),
                ("legacy".into(), 1, 1),
                ("live".into(), 4, 4),
                ("mixed".into(), 2, 1),
                ("mixed".into(), 2, 2),
            ]
        );
    }

    #[test]
    fn direct_followups_use_the_original_turn_even_when_replayed_late() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let path = history.file();
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(1,'key','core','t1',1,'bot','task','sent','first',1);",
        ).unwrap();
        assert!(publish_reply_on(&db, "key", "Codex", "first answer", None).unwrap());
        assert!(save(path, "key", "codex:extra", "extra answer").unwrap());
        db.execute_batch(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES('core','t1',1,'bot','task','sent','second',3);",
        )
        .unwrap();
        drain(path);
        let extra = db
            .query_row(
                "SELECT id FROM journal WHERE event_key='codex:extra'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert!(publish_reply_on(&db, "key", "Codex", "second answer", None).unwrap());
        let ids = db
            .prepare(include_str!("../bots/direct-followups.sql"))
            .unwrap()
            .query_map([0, 100], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(ids, vec![extra]);
    }

    #[test]
    fn stalled_capture_replayed_after_a_newer_reply_keeps_capture_order() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let path = history.file();
        let (task, key) = history
            .start_launch("core", "bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let db = history.db().unwrap();
        set_active_task_on(&db, &key, task, false).unwrap();
        let mut old = capture(path, &key, "codex:old", "old").unwrap().unwrap();
        let mut new = capture(path, &key, "codex:new", "new").unwrap().unwrap();
        old.captured_at = Some(UNIX_EPOCH + Duration::from_nanos(1));
        new.captured_at = Some(UNIX_EPOCH + Duration::from_nanos(2));
        assert!(publish(&db, new).unwrap().0);
        assert!(persist(path, old).unwrap());
        drain(path);
        let answers = db
            .prepare(
                "SELECT text,id FROM helper_replies WHERE reply_for=?1 AND boundary=?2
             ORDER BY boundary DESC,captured_ns DESC,id DESC",
            )
            .unwrap()
            .query_map(params![key, task], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0].0, "new");
        assert!(answers[0].1 < answers[1].1);
    }

    #[test]
    fn corrupt_queue_entries_are_quarantined_and_retries_recover() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let path = history.file();
        let (_, key) = history
            .start_launch("core", "bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        for event in ["codex:retry", "codex:drain", "codex:race"] {
            save(path, &key, event, "original").unwrap();
            let record = file(path, &key, event);
            fs::write(&record, b"{").unwrap();
            match event {
                "codex:retry" => {
                    assert!(publish_reply(path, &key, "Codex", "retry", Some(event)).unwrap())
                }
                "codex:drain" => {
                    drain(path);
                    assert!(!record.exists());
                    assert!(save(path, &key, event, "retry").unwrap());
                }
                _ => assert!(save(path, &key, event, "retry").unwrap()),
            }
            drain(path);
        }
        assert_eq!(
            fs::read_dir(folder(path))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "corrupt"))
                .count(),
            3
        );
        assert_eq!(
            history
                .db()
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM journal WHERE kind='reply' AND text='retry'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            3
        );
    }

    #[test]
    fn publisher_waits_for_older_fallback_before_scanning() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let path = history.file();
        let (_, key) = history.start_launch("core", "bot", "Boot", None, "{}", "").unwrap().unwrap();
        let guard = publication_lock(path).unwrap();
        let old = capture(path, &key, "codex:first", "first").unwrap().unwrap();
        std::thread::scope(|scope| {
            let (done, result) = std::sync::mpsc::channel();
            let launch = &key;
            scope.spawn(move || {
                done.send(publish_reply(path, launch, "Codex", "second", Some("codex:second"))).unwrap();
            });
            assert!(matches!(result.recv_timeout(Duration::from_millis(200)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
            // The newer hook cannot own the SQLite writer while awaiting the fence.
            history.db().unwrap().execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
            persist(path, old).unwrap();
            drop(guard);
            assert!(result.recv().unwrap().unwrap());
        });
        let answers = history.db().unwrap().prepare(
            "SELECT text FROM journal WHERE kind='reply' ORDER BY id"
        ).unwrap().query_map([], |r| r.get::<_, String>(0)).unwrap()
            .collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(answers, ["first", "second"]);
    }

    #[test]
    fn live_reply_follows_queued_answer_at_the_same_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let path = history.file();
        let (task, key) = history
            .start_launch("core", "bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let db = history.db().unwrap();
        set_active_task_on(&db, &key, task, false).unwrap();
        assert!(save(path, &key, "codex:old", "old").unwrap());
        assert!(publish_reply(path, &key, "Codex", "live", Some("codex:live")).unwrap());
        assert!(!exists(path, &key, "codex:old"));
        drain(path);
        let answers = db
            .prepare(
                "SELECT text FROM helper_replies WHERE reply_for=?1 AND boundary=?2
                      ORDER BY boundary DESC,captured_ns DESC,id DESC",
            )
            .unwrap()
            .query_map(params![key, task], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(answers, ["live", "old"]);
    }

    #[test]
    fn reversed_directory_order_keeps_latest_helper_answer_last() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let path = history.file();
        let (task, key) = history
            .start_launch("core", "bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let db = history.db().unwrap();
        set_active_task_on(&db, &key, task, false).unwrap();
        let queue = |event, text, seconds| {
            let mut data = capture(path, &key, event, text).unwrap().unwrap();
            data.captured_at = Some(UNIX_EPOCH + Duration::from_secs(seconds));
            assert!(persist(path, data).unwrap());
            let record = file(path, &key, event);
            let saved = read(path, &record).unwrap();
            (saved.captured_at, record, saved)
        };
        let old = queue("codex:old", "old", 1);
        let new = queue("codex:new", "new", 2);
        replay_in_order(path, vec![new, old]);
        let latest: String = db
            .query_row(
                "SELECT text FROM helper_replies WHERE reply_for=?1 AND boundary=?2
             ORDER BY boundary DESC,captured_ns DESC,id DESC LIMIT 1",
                params![key, task],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(latest, "new");
    }

    #[test]
    fn replay_revalidates_implicit_and_explicit_targets_without_retargeting() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let path = history.file();
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
             (1,'key','core','t1',1,'bot','task','sent','first',1),
             (2,'foreign','core','t2',2,'bot','task','sent','other session',2),
             (3,'other','core','t1',1,'bot','task','sent','other launch',3),
             (4,NULL,'core','t1',1,'bot','task','not_sent','stale',4),
             (5,NULL,'core','t1',1,'bot','task','sent','future',5);",
        ).unwrap();
        set_active_task_on(&db, "key", 1, true).unwrap();
        for event in ["codex:implicit", "codex:explicit"] {
            let mut data = capture(path, "key", event, "answer").unwrap().unwrap();
            data.after = Some(4);
            data.target = (event == "codex:implicit").then_some(2);
            if data.target.is_none() {
                data.explicit = vec![2, 3, 4, 5, 999];
            }
            assert!(persist(path, data).unwrap());
        }
        drain(path);
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM journal WHERE kind='reply' AND reply_to_id IS NULL",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        assert!(
            !db.prepare("SELECT 1 FROM journal_reply_links")
                .unwrap()
                .exists([])
                .unwrap()
        );
    }

    #[test]
    fn delayed_helper_reply_cannot_finish_a_newer_assignment() {
        for legacy in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let history = History::open_at(&temp.path().join("workspace")).unwrap();
            let path = history.file();
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                 (1,'parent','core','t1',1,'parent','task','sent','parent',1),
                 (2,'child','core','t2',2,'helper','task','sent','first',2);
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                 VALUES(2,'parent','child','easy','code','default');
                 INSERT INTO helper_followups(task,launch,bot,instruction,cancelled)
                 VALUES(2,2,'owner','first',1);",
            ).unwrap();
            set_active_task_on(&db, "child", 2, false).unwrap();
            assert!(save(path, "child", "codex:old", "first answer").unwrap());
            if legacy {
                fs::write(file(path, "child", "codex:old"),
                    r#"{"launch":"child","event":"codex:old","text":"[reply-to:3] first answer","target":null}"#).unwrap();
            }
            db.execute_batch(
                "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES(3,'core','t2',2,'helper','task','sent','second',3);",
            )
            .unwrap();
            drain(path);
            let active = || {
                crate::bots::helper_followups::has_active_sibling_helpers(
                    &db,
                    "core",
                    "owner",
                    Some(&std::collections::HashSet::from(["child"])),
                )
                .unwrap()
            };
            assert!(active());
            assert_eq!(
                db.query_row("SELECT count(*) FROM journal_reply_links", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            db.execute("INSERT INTO helper_followups(task,launch,bot,instruction) VALUES(3,2,'owner','second')", []).unwrap();
            let ready = || crate::bots::helper_followups::has_ready_on(&db, "core", "[]").unwrap();
            assert!(!ready());
            assert!(save(path, "child", "codex:new", "second answer").unwrap());
            drain(path);
            assert!(ready());
            db.execute("UPDATE helper_followups SET cancelled=1", [])
                .unwrap();
            assert!(!active());
        }
    }

    #[test]
    fn busy_reply_survives_restart_and_a_new_turn_without_retargeting_or_duplicating() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        let history = History::open_at(&root).unwrap();
        let (first, key) = history
            .start_launch("core", "bot", "Boot", None, "{}", "")
            .unwrap()
            .unwrap();
        let mut db = history.db().unwrap();
        set_active_task_on(&db, &key, first, true).unwrap();
        let writer = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let path = history.file().to_owned();
        assert!(publish_reply(&path, &key, "Codex", "Saved", Some("codex:blocked")).unwrap());
        let pending = file(&path, &key, "codex:blocked");
        assert!(pending.is_file());
        assert!(publish_reply(&path, &key, "Codex", "Duplicate", Some("codex:blocked")).unwrap());
        writer.commit().unwrap();
        db.execute(
            "INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                    VALUES('core','bot','task','sent','New question',5)",
            [],
        )
        .unwrap();
        let next = db.last_insert_rowid();
        set_active_task_on(&db, &key, next, true).unwrap();
        drop(db);
        drop(history);
        let reopened = History::open_at(&root).unwrap();
        let bytes = fs::read(&pending).unwrap();
        drain(&path);
        assert!(!pending.exists());
        fs::write(&pending, bytes).unwrap();
        drain(&path);
        assert!(!pending.exists());
        let db = reopened.db().unwrap();
        let saved: Vec<(String, i64)> = db.prepare(
            "SELECT j.text,l.task_id FROM journal j LEFT JOIN journal_reply_links l ON l.reply_id=j.id
             WHERE j.event_key='codex:blocked'"
        ).unwrap().query_map([], |r| Ok((r.get(0)?,r.get(1)?))).unwrap().collect::<Result<_,_>>().unwrap();
        assert_eq!(saved, vec![("Saved".to_owned(), first)]);
    }
}
