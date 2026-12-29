//! Whether Core has to be asked at all. While every running session is in the session holder, Core's answer to "what
//! runs?" cannot change by itself: only a launch adds a session, and every launch is in the journal before it starts.
//! So once Core has listed no running session, its answer is kept here until the journal shows a launch that may have
//! gone to Core. A workspace without holder sessions never keeps one and asks Core as before.

use crate::{core::Terminal, history::History, sessions::holder::holder_active_for};
use rusqlite::{Connection, params};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{LazyLock, Mutex, PoisonError},
};

/// A launch this old is in Core's list or failed. Core gives up on one well before that.
const LAUNCH_SETTLE_MS: i64 = 5 * 60_000;

/// Whether a launch after the row `?1` may have gone to Core, or was recorded under another Core than `?2`.
const LAUNCHED_ON_CORE: &str = "SELECT EXISTS(SELECT 1 FROM journal j
    WHERE j.id>?1 AND j.launch_key IS NOT NULL
      AND (j.core_id!=?2 OR NOT EXISTS(
          SELECT 1 FROM session_launches s WHERE s.launch_key=j.launch_key AND s.backend='holder')))";

/// Whether any launch after row `?1` or with `at_ms > ?3` may have gone to Core, or was recorded under another
/// Core than `?2`. Checking `at_ms` directly avoids assuming `at_ms` is monotonic with `id` (clock skew / backdating).
const UNSETTLED_OR_NEW_LAUNCH: &str = "SELECT EXISTS(SELECT 1 FROM journal j
    WHERE (j.id>?1 OR j.at_ms>?3) AND j.launch_key IS NOT NULL
      AND (j.core_id!=?2 OR NOT EXISTS(
          SELECT 1 FROM session_launches s WHERE s.launch_key=j.launch_key AND s.backend='holder')))";

/// Core's last answer: no session runs in it.
#[derive(Clone)]
pub(crate) struct Rest {
    pub(crate) core_id: String,
    /// The ended sessions Core still lists.
    pub(crate) ended: Vec<Terminal>,
    /// No launch up to this journal row can still start a session in Core.
    row: i64,
}

static RESTS: LazyLock<Mutex<HashMap<PathBuf, Rest>>> = LazyLock::new(Default::default);

fn rests() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Rest>> {
    RESTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The newest journal row, in a workspace with holder sessions. Read it before Core lists its sessions, and give it
/// to `note`.
pub(crate) fn newest_row(history: &History) -> Option<i64> {
    if !holder_active_for(history) {
        return None;
    }
    newest(&*history.reader().ok()?).ok()
}

fn newest(db: &Connection) -> rusqlite::Result<i64> {
    db.query_row("SELECT coalesce(max(id),0) FROM journal", [], |r| r.get(0))
}

fn launched_on_core(db: &Connection, after: i64, core_id: &str) -> rusqlite::Result<bool> {
    db.query_row(LAUNCHED_ON_CORE, params![after, core_id], |r| r.get(0))
}

/// Core's last answer, while it still holds.
pub(crate) fn of(history: &History) -> Option<Rest> {
    if !holder_active_for(history) {
        rests().remove(history.file());
        return None;
    }
    let rest = rests().get(history.file()).cloned()?;
    let checked = history.reader().ok().and_then(|db| {
        // The newest row first: a launch recorded in between is looked at again the next time.
        let row = newest(&db).ok()?;
        (!launched_on_core(&db, rest.row, &rest.core_id).ok()?).then_some(row)
    });
    let mut kept = rests();
    match checked {
        Some(row) => {
            if let Some(kept) = kept.get_mut(history.file()) {
                kept.row = kept.row.max(row);
            }
            Some(rest)
        }
        None => {
            kept.remove(history.file());
            None
        }
    }
}

/// Keeps what Core answered at `at` when no session runs in it. `agents` may also hold the holder's sessions, and
/// `row` is the `newest_row` from before Core was asked.
pub(crate) fn note(history: &History, core_id: &str, agents: &[Terminal], row: i64, at: i64) {
    if !holder_active_for(history) {
        rests().remove(history.file());
        return;
    }
    if agents.iter().any(|a| !a.is_holder() && a.require_live().is_ok()) {
        return;
    }
    let settled = history.reader().is_ok_and(|db| {
        db.query_row(UNSETTLED_OR_NEW_LAUNCH, params![row, core_id, at - LAUNCH_SETTLE_MS], |r| r.get(0))
            .is_ok_and(|launched: bool| !launched)
    });
    if settled {
        let ended = agents.iter().filter(|a| !a.is_holder()).cloned().collect();
        rests().insert(history.file().to_owned(), Rest { core_id: core_id.to_owned(), ended, row });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backdated_journal_row_does_not_allow_premature_rest_and_holder_flip_invalidates() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let now_ms = crate::history::now();

        {
            let db = history.db().unwrap();
            // Settled holder launch so holder_active_for(&history) is true without touching HOLDERS registry.
            db.execute(
                "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES('old-holder','core','h1',1,'bot','task','sent','old',?1)",
                [now_ms - 10 * 60_000],
            )
            .unwrap();
            db.execute(
                "INSERT INTO session_launches(workspace_id,session_id,created_ms,backend,launch_key,address)
                 VALUES('ws','h1',1,'holder','old-holder','h1')",
                [],
            )
            .unwrap();
            // Fresh launch that may have gone to Core.
            db.execute(
                "INSERT INTO journal(launch_key,core_id,agent,kind,state,text,at_ms)
                 VALUES('fresh-core','core','bot','task','pending','work',?1)",
                [now_ms],
            )
            .unwrap();
            // Backdated/clock-skewed newer row (higher id, older at_ms).
            db.execute(
                "INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                 VALUES('core','bot','reply','received','skewed',?1)",
                [now_ms - 10 * 60_000],
            )
            .unwrap();
        }

        let row = newest_row(&history).unwrap();
        assert_eq!(row, 3);
        note(&history, "core", &[], row, now_ms);
        assert!(
            of(&history).is_none(),
            "backdated row must not hide fresh unsettled Core launch from core_rest::note"
        );

        // Once enough time has elapsed past the fresh launch, Rest is cached.
        note(&history, "core", &[], row, now_ms + 10 * 60_000);
        assert!(of(&history).is_some(), "settled workspace should cache Rest");

        // Flipping holder_active_for to false invalidates Rest immediately.
        history
            .db()
            .unwrap()
            .execute("DELETE FROM session_launches", [])
            .unwrap();
        assert!(!holder_active_for(&history));
        assert!(
            of(&history).is_none(),
            "core_rest::of must invalidate immediately when holder_active_for flips to false"
        );
    }
}
