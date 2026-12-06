//! Durable cleanup obligations. Bot deletion promotes the same row inside its journal transaction.
use super::runtime::{self, Runtime};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub(super) struct Record {
    pub daemon: String,
    pub pending: bool,
    pub network: bool,
    pub profile: bool,
    pub deleted: bool,
    pub recheck_ms: i64,
}

fn db(data: &Path) -> Result<Connection, String> {
    crate::history::connection(&data.join("workspace.sqlite3")).map_err(error)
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

pub(super) fn recover_active(data: &Path) -> Result<(), String> {
    db(data)?
        .execute(
            "UPDATE browser_box_cleanup SET pending=1 WHERE active=1",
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
    let mut list = conn.prepare("SELECT DISTINCT daemon FROM browser_box_cleanup").map_err(error)?;
    list.query_map([], |row| row.get(0))
        .map_err(error)?
        .collect::<Result<_, _>>()
        .map_err(error)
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
    let owner = runtime::Owner::new(data, bot)?;
    let Some(row) = record(data, bot)? else {
        return Ok(None);
    };
    if runtime.daemon.as_deref() != Some(&row.daemon) {
        return Err(
            "Reconnect the original Docker daemon to finish this bot's pending cleanup.".into(),
        );
    }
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
