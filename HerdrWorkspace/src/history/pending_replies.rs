//! Durable fallback for keyed Codex Stop events when a WAL writer is stalled.
//! Only replies are retried. No prompt is ever replayed from this directory.
use super::*;
use sha2::{Digest, Sha256};
use std::io::ErrorKind;

#[derive(Serialize, Deserialize)]
struct Pending {
    launch: String,
    event: String,
    text: String,
    // Capture the original target while WAL readers can still see it.
    // None is meaningful for a helper turn and must never be re-resolved.
    target: Option<i64>,
}

fn folder(path: &Path) -> PathBuf {
    path.with_extension("pending-replies")
}

fn file(path: &Path, launch: &str, event: &str) -> PathBuf {
    let hash = Sha256::digest(format!("{launch}\0{event}"));
    folder(path).join(format!("{hash:x}.json"))
}

pub(super) fn exists(path: &Path, launch: &str, event: &str) -> bool {
    file(path, launch, event).is_file()
}

pub(super) fn save(path: &Path, launch: &str, event: &str, text: &str) -> Result<bool, StoreError> {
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
        return Ok(false);
    };
    let target = implicit_reply_task(&db, launch, i64::MAX, &core, addr.as_deref(), created)?;
    db.commit()?;
    let data = Pending {
        launch: launch.into(),
        event: event.into(),
        text: text.into(),
        target,
    };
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
    match tmp.persist_noclobber(file(path, launch, event)) {
        Ok(_) => File::open(dir)
            .and_then(|f| f.sync_all())
            .map_err(|_| StoreError)?,
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => (),
        Err(_) => return Err(StoreError),
    }
    Ok(true)
}

fn replay(path: &Path, record: &Path) -> Result<(), StoreError> {
    let data: Pending = serde_json::from_reader(File::open(record).map_err(|_| StoreError)?)
        .map_err(|_| StoreError)?;
    if !data.event.starts_with("codex:") || file(path, &data.launch, &data.event) != record {
        return Err(StoreError);
    }
    let mut db = connect(path, Duration::from_millis(500))?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let saved = publish_reply_with_links(
        &tx,
        &data.launch,
        "Codex",
        &data.text,
        Some(&data.event),
        ReplyLinks::Captured(data.target),
    )?;
    if !saved {
        return Err(StoreError);
    }
    tx.commit()?;
    // Retrying after a crash here is harmless: (reply_for,event_key) is unique.
    fs::remove_file(record).map_err(|_| StoreError)?;
    crate::live_reply::notify_reply(path, &data.launch);
    Ok(())
}

fn drain(path: &Path) {
    let Ok(dir) = fs::read_dir(folder(path)) else {
        return;
    };
    for entry in dir.flatten() {
        if entry.path().extension().is_some_and(|s| s == "json")
            && entry.file_type().is_ok_and(|t| t.is_file())
            && replay(path, &entry.path()).is_err()
        {
            eprintln!("A queued Codex reply is still waiting for the journal.");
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
