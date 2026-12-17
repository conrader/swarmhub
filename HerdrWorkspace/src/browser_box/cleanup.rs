//! Durable cleanup obligations. Bot deletion promotes the same row inside its journal transaction.
use super::runtime::{self, Runtime};
use rusqlite::{Connection, OptionalExtension, params};
use std::{path::Path, time::Duration};

pub(super) struct Record {
    pub daemon: String,
    pub pending: bool,
    pub network: bool,
    pub profile: bool,
    pub deleted: bool,
    pub recheck_ms: i64,
}

fn db(data: &Path) -> Result<Connection, String> {
    // History enables WAL at initialization. Reuse its connection settings, but
    // allow one more attempt if contention hits the opening PRAGMAs themselves.
    let path = data.join("workspace.sqlite3");
    let conn = crate::history::connection(&path).or_else(|err| {
        if err.sqlite_error_code() != Some(rusqlite::ErrorCode::DatabaseBusy) {
            return Err(err);
        }
        std::thread::sleep(Duration::from_millis(50));
        crate::history::connection(&path)
    }).map_err(error)?;
    // SQLite retries the individual statement while another writer commits.
    // Never replay the Docker operation or a partially completed transaction.
    conn.busy_timeout(Duration::from_secs(6)).map_err(error)?;
    Ok(conn)
}

fn error(e: rusqlite::Error) -> String {
    format!("Could not access the browser box cleanup journal: {e}")
}

pub(super) fn record(data: &Path, bot: &str) -> Result<Option<Record>, String> {
    db(data)?
        .query_row(
            "SELECT daemon,pending,remove_network,remove_profile,recheck_ms,deleted
        FROM browser_box_cleanup WHERE bot=?1",
            [bot],
            |r| {
                Ok(Record {
                    daemon: r.get(0)?,
                    pending: r.get(1)?,
                    network: r.get(2)?,
                    profile: r.get(3)?,
                    recheck_ms: r.get(4)?,
                    deleted: r.get(5)?,
                })
            },
        )
        .optional()
        .map_err(error)
}

/// Bridge startup leaves held pairs alone. Desktop handback counters are process-local.
pub(super) fn recover_bridge(data: &Path) -> Result<(), String> {
    db(data)?.execute_batch(
        "BEGIN IMMEDIATE;
         UPDATE browser_box_handoff SET handback_seq=0;
         UPDATE browser_box_cleanup SET pending=1 WHERE active=1
            AND NOT EXISTS (SELECT 1 FROM browser_box_handoff h WHERE h.bot=browser_box_cleanup.bot);
         COMMIT;",
    ).map_err(error)
}

pub(super) fn handoff(data: &Path, bot: &str) -> Result<Option<super::WaitingForPerson>, String> {
    db(data)?.query_row(
        "SELECT since_ms,handback_seq,reason,tab_index,door_digest FROM browser_box_handoff WHERE bot=?1",
        [bot], |r| Ok(super::WaitingForPerson {
            since_ms: r.get(0)?,
            handback_seq: r.get(1)?,
            reason: r.get(2)?,
            tab_index: r.get(3)?,
            door_digest: r.get(4)?,
        }),
    ).optional().map_err(error)
}

pub(super) fn hold(data: &Path, bot: &str, wait: &super::WaitingForPerson) -> Result<(), String> {
    let changed = db(data)?.execute(
        "INSERT OR REPLACE INTO browser_box_handoff(bot,since_ms,handback_seq,reason,tab_index,door_digest)
         SELECT bot,?2,?3,?4,?5,?6 FROM browser_box_cleanup
         WHERE bot=?1 AND active=1 AND pending=0 AND deleted=0",
        params![bot, wait.since_ms, wait.handback_seq, wait.reason, wait.tab_index, wait.door_digest],
    ).map_err(error)?;
    if changed == 0 {
        return Err(super::HELD_UNAVAILABLE.into());
    }
    Ok(())
}

pub(super) fn release(data: &Path, bot: &str, wait: &super::WaitingForPerson) -> Result<bool, String> {
    let changed = db(data)?.execute(
        "DELETE FROM browser_box_handoff WHERE bot=?1 AND since_ms=?2 AND handback_seq=?3 AND door_digest=?4",
        params![bot, wait.since_ms, wait.handback_seq, wait.door_digest],
    ).map_err(error)?;
    Ok(changed != 0)
}

fn handoff_initialized(conn: &Connection) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='browser_box_handoff' AND type='table')",
        [],
        |row| row.get(0),
    )
    .map_err(error)
}

pub(super) fn handoff_bots(data: &Path) -> Result<Vec<String>, String> {
    if !initialized(data)? {
        return Ok(Vec::new());
    }
    let conn = db(data)?;
    if !handoff_initialized(&conn)? {
        return Ok(Vec::new());
    }
    let mut list = conn
        .prepare("SELECT bot FROM browser_box_handoff ORDER BY bot")
        .map_err(error)?;
    list.query_map([], |row| row.get(0))
        .map_err(error)?
        .collect::<Result<_, _>>()
        .map_err(error)
}

/// Explicit disable/service removal ends holds even if Docker is offline. Keep the
/// pending stop durable for retry. This also works with a pre-handoff CLI database.
pub(super) fn recover_active(data: &Path) -> Result<(), String> {
    db(data)?
        .execute(
            "UPDATE browser_box_cleanup SET active=0,pending=1 WHERE active=1",
            [],
        )
        .map_err(error)?;
    Ok(())
}

pub(super) fn pending(data: &Path) -> Result<Vec<String>, String> {
    let conn = db(data)?;
    let mut list = conn
        .prepare("SELECT bot FROM browser_box_cleanup WHERE pending")
        .map_err(error)?;
    list.query_map([], |r| r.get(0))
        .map_err(error)?
        .collect::<Result<_, _>>()
        .map_err(error)
}

pub(super) fn daemons(data: &Path) -> Result<Vec<String>, String> {
    if !initialized(data)? {
        return Ok(Vec::new());
    }
    let conn = db(data)?;
    let sql = if chrome_initialized(&conn)? {
        "SELECT daemon FROM browser_box_cleanup UNION SELECT daemon FROM browser_chrome_cleanup"
    } else {
        "SELECT DISTINCT daemon FROM browser_box_cleanup"
    };
    let mut list = conn.prepare(sql).map_err(error)?;
    list.query_map([], |row| row.get(0))
        .map_err(error)?
        .collect::<Result<_, _>>()
        .map_err(error)
}

fn chrome_initialized(conn: &Connection) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='browser_chrome_cleanup' AND type='table')",
        [], |row| row.get(0),
    ).map_err(error)
}

pub(super) struct ChromeJob {
    pub bot: String,
    pub session: String,
    daemon: String,
    create_finished: bool,
}

pub(super) fn chrome_jobs(data: &Path) -> Result<Vec<ChromeJob>, String> {
    if !initialized(data)? {
        return Ok(Vec::new());
    }
    let conn = db(data)?;
    if !chrome_initialized(&conn)? {
        return Ok(Vec::new());
    }
    let mut list = conn.prepare(
        "SELECT bot, session, daemon, create_finished FROM browser_chrome_cleanup ORDER BY bot, session",
    ).map_err(error)?;
    list.query_map([], |row| Ok(ChromeJob {
        bot: row.get(0)?,
        session: row.get(1)?,
        daemon: row.get(2)?,
        create_finished: row.get(3)?,
    })).map_err(error)?.collect::<Result<_, _>>().map_err(error)
}

pub(super) fn begin_chrome(data: &Path, bot: &str, session: &str, daemon: &str) -> Result<(), String> {
    db(data)?.execute(
        "INSERT INTO browser_chrome_cleanup(bot, session, daemon) VALUES(?1,?2,?3)",
        params![bot, session, daemon],
    ).map_err(error)?;
    Ok(())
}

pub(super) fn chrome_create_finished(data: &Path, bot: &str, session: &str) -> Result<(), String> {
    db(data)?.execute(
        "UPDATE browser_chrome_cleanup SET create_finished=1 WHERE bot=?1 AND session=?2",
        params![bot, session],
    ).map_err(error)?;
    Ok(())
}

async fn inspect_and_clean_chrome(data: &Path, owner: &runtime::Owner, runtime: &Runtime, job: &ChromeJob) -> Result<Option<bool>, String> {
    if runtime.daemon.as_deref() != Some(&job.daemon) {
        return Err("Reconnect the original Docker daemon to finish the Chrome tool cleanup.".into());
    }
    let observed = runtime.chrome_session(owner).await?.flatten().as_deref() == Some(job.session.as_str());
    if observed && !job.create_finished {
        // Persist positive evidence before removal in case its reply is lost.
        chrome_create_finished(data, &job.bot, &job.session)?;
    }
    let removed = if observed {
        runtime.remove_chrome_session(owner, &job.session).await?
    } else {
        false
    };
    if !observed && !job.create_finished {
        // Absence, including a different session at the same name, can precede
        // a delayed create. Keep checking without a deadline.
        return Ok(None);
    }
    db(data)?.execute(
        "DELETE FROM browser_chrome_cleanup WHERE bot=?1 AND session=?2 AND daemon=?3",
        params![job.bot, job.session, job.daemon],
    ).map_err(error)?;
    Ok(Some(removed))
}

pub(super) async fn reconcile_chrome(data: &Path, runtime: &Runtime, job: &ChromeJob) -> Result<Option<bool>, String> {
    let owner = runtime::Owner::existing(data, &job.bot)?;
    inspect_and_clean_chrome(data, &owner, runtime, job).await
}

/// Explicit replacement, shutdown or startup may also remove a pre-journal tool.
pub(super) async fn remove_chrome_tool(data: &Path, bot: &str, owner: &runtime::Owner, runtime: &Runtime) -> Result<bool, String> {
    let Some(session) = runtime.chrome_session(owner).await? else {
        return Ok(false);
    };
    let Some(session) = session else {
        return runtime.remove_chrome_tool(owner).await;
    };
    if let Some(job) = chrome_jobs(data)?.into_iter().find(|job| job.bot == bot && job.session == session) {
        if runtime.daemon.as_deref() != Some(&job.daemon) {
            return Err("Reconnect the original Docker daemon to finish the Chrome tool cleanup.".into());
        }
        chrome_create_finished(data, bot, &session)?;
        return inspect_and_clean_chrome(data, owner, runtime, &ChromeJob { create_finished: true, ..job })
            .await
            .map(|removed| removed.unwrap_or(false));
    }
    runtime.remove_chrome_session(owner, &session).await
}

/// Keep the daemon binding even if a spawned Chrome CLI creates its container after
/// the bridge or CLI exits. An existing box cleanup obligation takes precedence.
pub(super) fn remember_binding(data: &Path, bot: &str, daemon: &str) -> Result<(), String> {
    db(data)?.execute(
        "INSERT INTO browser_box_cleanup(bot,daemon,pending) VALUES(?1,?2,0) ON CONFLICT(bot) DO NOTHING",
        params![bot, daemon],
    ).map_err(error)?;
    if record(data, bot)?.is_some_and(|row| row.daemon == daemon && !row.deleted) {
        Ok(())
    } else {
        Err("The browser cleanup journal cannot use this Docker binding for the bot.".into())
    }
}

/// Record the compensating action before issuing the first Docker mutation.
pub(super) fn begin(
    data: &Path,
    bot: &str,
    daemon: &str,
    network: bool,
    profile: bool,
) -> Result<(), String> {
    let changed = db(data)?.execute("INSERT INTO browser_box_cleanup(bot,daemon,pending,remove_network,remove_profile)
        VALUES(?1,?2,1,?3,?4) ON CONFLICT(bot) DO UPDATE SET pending=1,
        remove_network=max(remove_network,excluded.remove_network),remove_profile=max(remove_profile,excluded.remove_profile)
        WHERE daemon=excluded.daemon", params![bot, daemon, network, profile]).map_err(error)?;
    if changed == 0 {
        return Err("This bot has browser resources on another Docker daemon. Reconnect that daemon to clean them up.".into());
    }
    Ok(())
}

/// Record which Docker daemon owns a bot's persistent files volume without marking a container cleanup pending.
pub(super) fn record_volume_daemon(data: &Path, bot: &str, daemon: &str) -> Result<(), String> {
    let conn = db(data)?;
    if let Some(existing) = conn
        .query_row(
            "SELECT daemon FROM browser_box_cleanup WHERE bot=?1",
            [bot],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(error)?
    {
        if existing != daemon {
            return Err(
                "This bot has browser resources on another Docker daemon. Reconnect that daemon to use its files."
                    .into(),
            );
        }
        return Ok(());
    }
    conn.execute(
        "INSERT OR IGNORE INTO browser_box_cleanup(bot,daemon,active,pending,remove_network,remove_profile)
         VALUES(?1,?2,0,0,0,0)",
        params![bot, daemon],
    )
    .map_err(error)?;
    Ok(())
}

pub(super) fn started(data: &Path, bot: &str) -> Result<(), String> {
    let changed = db(data)?
        .execute(
            "UPDATE browser_box_cleanup SET active=1,pending=0,remove_network=0,remove_profile=0
        WHERE bot=?1 AND deleted=0",
            [bot],
        )
        .map_err(error)?;
    if changed == 0 {
        Err(super::REMOVED.into())
    } else {
        Ok(())
    }
}

pub(super) fn delayed(data: &Path, bot: &str) -> Result<(), String> {
    // A timed-out CLI can return before the daemon commits its mutation. Keep the
    // obligation until a later sweep has independently inspected the objects again.
    db(data)?
        .execute(
            "UPDATE browser_box_cleanup SET recheck_ms=?2 WHERE bot=?1",
            params![bot, crate::history::now() + 300_000],
        )
        .map_err(error)?;
    Ok(())
}

/// A concurrent bot deletion upgrades the obligation. A prior ordinary stop must never clear it.
pub(super) fn settled(data: &Path, bot: &str, done: &Record) -> Result<bool, String> {
    let sql = if done.profile {
        "DELETE FROM browser_box_cleanup WHERE bot=?1 AND remove_network=?2 AND remove_profile=?3 AND recheck_ms<=?4"
    } else {
        "UPDATE browser_box_cleanup SET active=0,pending=0,remove_network=0,recheck_ms=0
         WHERE bot=?1 AND remove_network=?2 AND remove_profile=?3 AND recheck_ms<=?4"
    };
    Ok(db(data)?
        .execute(
            sql,
            params![bot, done.network, done.profile, crate::history::now()],
        )
        .map_err(error)?
        != 0)
}

/// A fresh CLI-only setup or an older workspace may not have a cleanup table yet.
pub(super) fn initialized(data: &Path) -> Result<bool, String> {
    if !data
        .join("workspace.sqlite3")
        .try_exists()
        .map_err(|why| why.to_string())?
    {
        return Ok(false);
    }
    db(data)?.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='browser_box_cleanup')",
        [], |row| row.get(0),
    ).map_err(error)
}

/// Complete only the obligation verified on its original daemon. CLI service removal
/// and the running bridge share this path, including the deferred recheck after a timeout.
pub(super) async fn reconcile(
    data: &Path,
    bot: &str,
    runtime: &Runtime,
    force: bool,
) -> Result<Option<usize>, String> {
    let Some(row) = record(data, bot)? else {
        return Ok(None);
    };
    if runtime.daemon.as_deref() != Some(&row.daemon) {
        return Err(
            "Reconnect the original Docker daemon to finish this bot's pending cleanup.".into(),
        );
    }
    let owner = runtime::Owner::existing(data, bot)?;
    let count = runtime
        .cleanup(&owner, force || row.network, row.network, row.profile)
        .await?;
    if !settled(data, bot, &row)? {
        if row.recheck_ms > crate::history::now() {
            return Err(
                "Docker is settling a timed-out command. The workspace will check again.".into(),
            );
        }
        return Err("The cleanup request changed. The workspace will retry.".into());
    }
    Ok(Some(count))
}

#[test]
fn cleanup_start_waits_for_a_busy_workspace_writer() {
    let scratch = tempfile::tempdir().unwrap();
    let data = scratch.path().join("workspace");
    let history = crate::history::History::open_at(&data).unwrap();
    let (locked, ready) = std::sync::mpsc::sync_channel(0);
    let writer = std::thread::spawn(move || {
        let mut conn = history.db().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        locked.send(()).unwrap();
        // Keep the lock beyond the normal history connection's three-second budget.
        std::thread::sleep(Duration::from_millis(3400));
        tx.commit().unwrap();
    });
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let started = std::time::Instant::now();
    begin(&data, "operator", "daemon", true, false).unwrap();
    let waited = started.elapsed();
    writer.join().unwrap();
    assert!(waited >= Duration::from_secs(3), "cleanup only waited {waited:?}");
    let row = record(&data, "operator").unwrap().unwrap();
    assert!(row.pending && row.network && !row.profile);
    assert_eq!(row.daemon, "daemon");
}
