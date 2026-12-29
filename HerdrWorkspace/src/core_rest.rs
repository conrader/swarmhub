//! Whether Core has to be asked at all. While every running session is in the session holder, Core's answer to "what
//! runs?" cannot change by itself: only a launch adds a session, and every launch is in the journal before it starts.
//! So once Core has listed no running session, its answer is kept here until the journal shows a launch that may have
//! gone to Core. A workspace without holder sessions never keeps one and asks Core as before.
//!
//! The answer is also saved in the journal's database, so that it holds over a restart of the workspace. A saved one is
//! checked against the journal like any other: a launch that may have gone to Core since then makes it void.

use crate::{
    core::{Hello, Template, Terminal},
    history::History,
    sessions::holder::holder_active_for,
};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::json;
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

/// The key of the saved answer in `bot_state`.
const SAVED: &str = "core_rest";

/// Core's last answer: no session runs in it.
#[derive(Clone, Deserialize)]
pub(crate) struct Rest {
    pub(crate) hello: Hello,
    /// The ended sessions Core still lists.
    pub(crate) ended: Vec<Terminal>,
    /// Core's templates, once something asked for them.
    templates: Option<Templates>,
    /// No launch up to this journal row can still start a session in Core.
    row: i64,
}

#[derive(Clone, Deserialize)]
struct Templates {
    list: Vec<Template>,
    /// `service::templates_stamp` from before Core was asked.
    stamp: String,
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

fn saved(history: &History) -> Option<Rest> {
    let db = history.reader().ok()?;
    let value: String =
        db.query_row("SELECT value FROM bot_state WHERE key=?1", [SAVED], |r| r.get(0)).ok()?;
    serde_json::from_str(&value).ok()
}

fn save(history: &History, rest: &Rest) {
    let value = json!({
        "hello": rest.hello,
        "ended": rest.ended.iter().map(Terminal::saved).collect::<Vec<_>>(),
        "templates": rest.templates.as_ref().map(|kept| json!({
            "list": kept.list.iter().map(Template::saved).collect::<Vec<_>>(),
            "stamp": kept.stamp,
        })),
        "row": rest.row,
    });
    // Without it the next start asks Core once more.
    if let Ok(db) = history.db() {
        let _ = db.execute(
            "INSERT INTO bot_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![SAVED, value.to_string()],
        );
    }
}

/// Core's last answer, while it still holds.
pub(crate) fn of(history: &History) -> Option<Rest> {
    if !holder_active_for(history) {
        rests().remove(history.file());
        return None;
    }
    let kept = rests().get(history.file()).cloned();
    let rest = match kept {
        Some(rest) => rest,
        None => saved(history)?,
    };
    let checked = history.reader().ok().and_then(|db| {
        // The newest row first: a launch recorded in between is looked at again the next time.
        let row = newest(&db).ok()?;
        (!launched_on_core(&db, rest.row, &rest.hello.core.id).ok()?).then_some(row)
    });
    let mut all = rests();
    match checked {
        Some(row) => {
            let kept = all.entry(history.file().to_owned()).or_insert_with(|| rest.clone());
            kept.row = kept.row.max(row);
            Some(rest)
        }
        None => {
            all.remove(history.file());
            None
        }
    }
}

/// Keeps what Core answered at `at` when no session runs in it. `agents` may also hold the holder's sessions, and
/// `row` is the `newest_row` from before Core was asked.
pub(crate) fn note(history: &History, hello: &Hello, agents: &[Terminal], row: i64, at: i64) {
    if !holder_active_for(history) {
        rests().remove(history.file());
        return;
    }
    if agents.iter().any(|a| !a.is_holder() && a.require_live().is_ok()) {
        return;
    }
    let settled = history.reader().is_ok_and(|db| {
        db.query_row(UNSETTLED_OR_NEW_LAUNCH, params![row, hello.core.id, at - LAUNCH_SETTLE_MS], |r| r.get(0))
            .is_ok_and(|launched: bool| !launched)
    });
    if !settled {
        return;
    }
    let ended: Vec<Terminal> = agents.iter().filter(|a| !a.is_holder()).cloned().collect();
    let rest = Rest { hello: hello.clone(), ended, templates: None, row };
    {
        let mut all = rests();
        // The answer that is kept already came back here: nothing new to save.
        if let Some(kept) = all.get_mut(history.file())
            && kept.hello == rest.hello
        {
            kept.ended = rest.ended;
            kept.row = kept.row.max(row);
            return;
        }
        all.insert(history.file().to_owned(), rest.clone());
    }
    save(history, &rest);
}

/// Core answered a launch. A kept answer of another Core, or of this one before an update, is out of date.
pub(crate) fn met(history: &History, hello: &Hello) {
    let kept = rests().get(history.file()).cloned();
    let Some(rest) = kept.or_else(|| saved(history)) else { return };
    if rest.hello == *hello {
        return;
    }
    rests().remove(history.file());
    if rest.hello.core.id == hello.core.id {
        // It is checked against the journal when it is read again.
        save(history, &Rest { hello: hello.clone(), templates: None, ..rest });
    } else if let Ok(db) = history.db() {
        let _ = db.execute("DELETE FROM bot_state WHERE key=?1", [SAVED]);
    }
}

/// Core's templates as it last listed them, while its answer holds and no template file has changed.
pub(crate) fn templates(history: &History) -> Option<Vec<Template>> {
    let kept = of(history)?.templates?;
    (kept.stamp == crate::service::templates_stamp()).then_some(kept.list)
}

/// Keeps the templates Core listed. `stamp` is `service::templates_stamp` from before it was asked.
pub(crate) fn keep_templates(history: &History, list: &[Template], stamp: String) {
    if of(history).is_none() {
        return;
    }
    let rest = {
        let mut all = rests();
        let Some(kept) = all.get_mut(history.file()) else { return };
        kept.templates = Some(Templates { list: list.to_vec(), stamp });
        kept.clone()
    };
    save(history, &rest);
}

/// Forgets what is only in memory, as a restart of the workspace does.
#[cfg(test)]
pub(crate) fn restart(history: &History) {
    rests().remove(history.file());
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
        let hello = Hello::recorded("core".into());
        note(&history, &hello, &[], row, now_ms);
        assert!(
            of(&history).is_none(),
            "backdated row must not hide fresh unsettled Core launch from core_rest::note"
        );

        // Once enough time has elapsed past the fresh launch, Rest is cached.
        note(&history, &hello, &[], row, now_ms + 10 * 60_000);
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

    #[test]
    fn an_answer_holds_over_a_restart_until_a_launch_or_another_core() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let now_ms = crate::history::now();
        let launch = |key: &str, at: i64| {
            history.db().unwrap().execute(
                "INSERT INTO journal(launch_key,core_id,agent,kind,state,text,at_ms)
                 VALUES(?1,'core','bot','task','pending','work',?2)",
                params![key, at],
            ).unwrap();
        };
        let in_holder = |key: &str| {
            history.db().unwrap().execute(
                "INSERT INTO session_launches(workspace_id,session_id,created_ms,backend,launch_key,address)
                 VALUES('ws',?1,1,'holder',?1,?1)",
                [key],
            ).unwrap();
        };
        launch("first", now_ms - 10 * 60_000);
        in_holder("first");
        let hello = |version: &str, id: &str| -> Hello {
            serde_json::from_value(json!({
                "generation": 1, "version": version, "methods": ["terminal.put"], "core": {"id": id},
            })).unwrap()
        };
        let ended: Terminal = serde_json::from_value(json!({
            "address": "t1", "created_ms": 42, "state": "exited", "template": "fixture", "turn": 3,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": "gone"},
            "status": {"state": "idle", "app": "codex"},
        })).unwrap();
        let template: Template = serde_json::from_value(json!({
            "name": "fixture", "description": "test", "error": null, "command": "/bin/fixture --run",
        })).unwrap();
        note(&history, &hello("1", "core"), &[ended], newest_row(&history).unwrap(), now_ms);
        keep_templates(&history, &[template], crate::service::templates_stamp());

        restart(&history);
        let rest = of(&history).unwrap();
        assert_eq!(rest.hello, hello("1", "core"));
        assert_eq!((rest.ended[0].launch_key(), rest.ended[0].turn()), (Some("gone"), 3));
        assert_eq!(rest.ended[0].status.as_ref().unwrap().app, "codex");
        assert_eq!(templates(&history).unwrap()[0].command, "/bin/fixture --run");

        // Templates read before a template file changed are not used.
        keep_templates(&history, &[], "earlier".into());
        assert!(templates(&history).is_none());
        assert!(of(&history).is_some());

        // A launch voids the answer, also a saved one, until it is known to be in the holder.
        launch("second", now_ms);
        assert!(of(&history).is_none());
        restart(&history);
        assert!(of(&history).is_none());
        in_holder("second");
        assert!(of(&history).is_some());

        // An updated Core keeps its id. Another Core does not have the answer of this one.
        met(&history, &hello("2", "core"));
        restart(&history);
        assert_eq!(of(&history).unwrap().hello.version, "2");
        met(&history, &hello("2", "other"));
        assert!(of(&history).is_none());
        restart(&history);
        assert!(of(&history).is_none());
    }
}
