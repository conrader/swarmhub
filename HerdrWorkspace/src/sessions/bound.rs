//! Looks up a session together with the Core id that the journal keeps it under. A session in the holder has that id
//! from its launch, so neither it nor its id needs Core. Every other session belongs to the Core that runs now.

use super::{SessionBackend, holder::holder_active_for, holder_for, is_holder_session};
use crate::{
    Workspace,
    core::{Failure, Terminal},
    history::History,
};
use rusqlite::{Connection, OptionalExtension, params};

impl Workspace {
    /// The Core id of a session, which can have ended. `Missing` when no launch of a holder session is recorded.
    pub(crate) async fn bound_core(&self, id: &str, created: u64) -> Result<String, Failure> {
        if is_holder_session(&self.history, id, created).await {
            return recorded_core(&self.history, id, created)?.ok_or(Failure::Missing);
        }
        Ok(self.core.identify().await?.core.id)
    }

    /// A session and its Core id. The status of a holder session is the one its structured transport has.
    pub(crate) async fn bound_session(&self, id: &str, created: u64) -> Result<(String, Terminal), Failure> {
        let core = self.bound_core(id, created).await?;
        let agent = self.agent(id, created).await?;
        // The journal knows a session by its address only, not by its other name `holder:<launch key>`.
        if agent.address != id {
            return Err(Failure::Missing);
        }
        Ok((core, self.with_turn_status(agent)))
    }

    /// The session when `core` is its Core id, and `None` when it belongs to another one.
    pub(crate) async fn session_under(
        &self,
        core: &str,
        id: &str,
        created: u64,
    ) -> Result<Option<Terminal>, Failure> {
        if self.bound_core(id, created).await? != core {
            return Ok(None);
        }
        let agent = self.agent(id, created).await?;
        Ok(Some(self.with_turn_status(agent)))
    }

    /// The holder reports no status, so a holder session gets the one of its transport. Core's word stays.
    pub(crate) fn with_turn_status(&self, agent: Terminal) -> Terminal {
        if agent.is_holder() {
            crate::dispatch::structured::reconcile_terminal(&self.history, agent)
        } else {
            agent
        }
    }

    /// The running session of a launch. A launch in the holder is looked for there alone.
    pub(crate) async fn launched_session(&self, key: &str) -> Result<Option<Terminal>, Failure> {
        if launched_in_holder(&self.history, key)? {
            if !holder_active_for(&self.history) {
                return Ok(None);
            }
            let found = tokio::time::timeout(
                crate::HOLDER_LOOKUP_TIMEOUT,
                holder_for(&self.history).live_launch(key),
            )
            .await
            .map_err(|_| Failure::Unreachable)?;
            return Ok(found.map(|agent| self.with_turn_status(agent)));
        }
        Ok(self
            .core
            .agents()
            .await?
            .into_iter()
            .find(|agent| agent.launch_key() == Some(key) && agent.require_live().is_ok()))
    }

    /// Ends what a launch left in the holder although its start was answered with an error. True when none of its
    /// sessions runs any more, false when nobody can tell. A session whose start was not answered is recorded nowhere,
    /// so the holder's own list decides.
    pub(crate) async fn end_left_in_holder(&self, key: &str) -> bool {
        let listed = tokio::time::timeout(crate::HOLDER_LOOKUP_TIMEOUT, holder_for(&self.history).list()).await;
        let Ok(Ok(sessions)) = listed else { return false };
        for left in &sessions {
            if left.launch_key() == Some(key)
                && left.require_live().is_ok()
                && !matches!(self.end_agent(left).await, Ok(_) | Err(Failure::Missing))
            {
                return false;
            }
        }
        true
    }

    /// Refuses a holder session that a task cannot reach, before the task is recorded: the text would go to Core,
    /// which does not know the terminal. Only a structured transport delivers there, and only Core types for a
    /// reviewed role.
    pub(crate) fn takes_tasks(&self, agent: &Terminal, core: Option<&str>) -> Result<(), Failure> {
        if !agent.is_holder() {
            return Ok(());
        }
        if crate::bot_agent_settings::delivery(self, agent, core, None)?.is_some() {
            return Err(Failure::Input(crate::bot_agent_settings::ROLE_UNAVAILABLE));
        }
        if crate::dispatch::structured::route(&self.history, agent, None)?.is_none() {
            return Err(Failure::Input(crate::HOLDER_UNSTRUCTURED));
        }
        Ok(())
    }
}

fn recorded_core(history: &History, address: &str, created: u64) -> Result<Option<String>, Failure> {
    let db = history.reader().map_err(|_| Failure::Uncertain)?;
    db.query_row(
        "SELECT j.core_id FROM session_launches s JOIN journal j ON j.launch_key=s.launch_key
         WHERE s.backend='holder' AND s.address=?1 AND s.created_ms=?2 AND j.core_id!=''
         ORDER BY j.id DESC LIMIT 1",
        params![address, created],
        |row| row.get(0),
    )
    .optional()
    .map_err(|_| Failure::Uncertain)
}

/// Notes that a launch can only start in the session holder: its bot is pinned there, so it never falls back to Core.
/// Call it in the transaction that records the launch. Then nobody takes the launch for one that may run in Core,
/// neither before its session is recorded in `session_launches` nor after it failed. `core_rest` reads the notes too.
///
/// A recorded session says the same as its note, so the notes of those launches are removed here, along with orphan
/// notes whose journal row is gone and settled terminal launches (>1h old) already below the saved `core_rest` row.
/// Recent or post-watermark failed launch notes stay, so `core_rest` never mistakes them for Core launches.
pub(crate) fn mark_holder_only(db: &Connection, key: &str) -> rusqlite::Result<()> {
    let stale_before = crate::history::now().saturating_sub(60 * 60_000);
    db.execute(
        "DELETE FROM bot_state WHERE key GLOB 'holder_launch:*' AND (
             EXISTS(
                 SELECT 1 FROM session_launches s
                 WHERE s.backend='holder' AND s.launch_key=substr(bot_state.key,length('holder_launch:')+1)
             )
             OR NOT EXISTS(
                 SELECT 1 FROM journal j
                 WHERE j.launch_key=substr(bot_state.key,length('holder_launch:')+1)
             )
             OR EXISTS(
                 SELECT 1 FROM journal j
                 JOIN bot_state r ON r.key='core_rest' AND json_valid(r.value)
                 WHERE j.launch_key=substr(bot_state.key,length('holder_launch:')+1)
                   AND j.state!='pending'
                   AND j.at_ms<?1
                   AND j.id<=CAST(json_extract(r.value,'$.row') AS INTEGER)
             )
         )",
        [stale_before],
    )?;
    db.execute("INSERT OR REPLACE INTO bot_state(key,value) VALUES('holder_launch:'||?1,'1')", [key])?;
    Ok(())
}

/// The Core id of a launch that only the holder may start, also while its session is not recorded yet.
#[cfg(test)]
pub(crate) fn holder_only_core(history: &History, key: &str) -> Option<String> {
    history
        .reader()
        .ok()?
        .query_row(
            "SELECT core_id FROM journal WHERE launch_key=?1 AND core_id!=''
               AND EXISTS(SELECT 1 FROM bot_state WHERE key='holder_launch:'||?1)",
            [key],
            |row| row.get(0),
        )
        .ok()
}

fn launched_in_holder(history: &History, key: &str) -> Result<bool, Failure> {
    let db = history.reader().map_err(|_| Failure::Uncertain)?;
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_launches WHERE backend='holder' AND launch_key=?1)
             OR EXISTS(SELECT 1 FROM bot_state WHERE key='holder_launch:'||?1)",
        [key],
        |row| row.get(0),
    )
    .map_err(|_| Failure::Uncertain)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::{holder::protocol::SessionMode, staging_tests::Desk};
    use std::collections::BTreeMap;

    /// Starts the session of a recorded launch in the holder of `desk`.
    pub(crate) async fn start(desk: &Desk, record: i64, key: &str, name: &str) -> Terminal {
        let history = &desk.w.history;
        let agent = holder_for(history)
            .spawn_direct(
                name.into(),
                key.into(),
                "/bin/sh".into(),
                vec!["-c".into(), "sleep 60".into()],
                None,
                BTreeMap::new(),
                SessionMode::Pipe,
                BTreeMap::new(),
            )
            .await
            .unwrap();
        history.finish(record, crate::history::State::Sent, None, Some(&agent)).unwrap();
        agent
    }

    /// A holder session with a launch in the journal under the Core id `core`.
    pub(crate) async fn recorded(desk: &Desk, core: &str) -> Terminal {
        let (record, key) =
            desk.w.history.start_launch(core, "recorded", "Hello", None, "{}", "").unwrap().unwrap();
        start(desk, record, &key, "recorded").await
    }

    /// Core has answered that no session runs in it, long after the last launch.
    pub(crate) async fn rest(desk: &Desk) {
        let history = &desk.w.history;
        let row = crate::core_rest::newest_row(history).unwrap();
        let hello = desk.w.core.identify().await.unwrap();
        crate::core_rest::note(history, &hello, &[], row, crate::history::now() + 10 * 60_000);
        assert!(crate::core_rest::of(history).is_some());
    }

    /// The methods that Core was asked for since the last look.
    pub(crate) fn core_calls(desk: &Desk) -> Vec<String> {
        std::mem::take(&mut *desk.calls.lock().unwrap()).into_iter().map(|(method, _)| method).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};
    use crate::staging_tests::desk;

    #[tokio::test]
    async fn a_holder_session_and_its_core_id_are_found_without_core() {
        let desk = desk().await;
        // Core has another id by now: the session keeps the one it was launched under.
        let agent = recorded(&desk, "earlier-core").await;
        let (w, id, created) = (&desk.w, agent.address.as_str(), agent.created_ms);

        let (core, found) = w.bound_session(id, created).await.unwrap();
        assert_eq!(core, "earlier-core");
        assert_eq!(found.launch_key(), agent.launch_key());
        assert!(w.session_under("earlier-core", id, created).await.unwrap().is_some());
        assert!(w.session_under("core", id, created).await.unwrap().is_none());
        let key = agent.launch_key().unwrap();
        assert!(w.launched_session(key).await.unwrap().is_some());
        let other_name = w.bound_session(&format!("holder:{key}"), created).await;
        assert!(matches!(other_name, Err(Failure::Missing)));

        w.end_agent(&agent).await.unwrap();
        assert!(matches!(w.bound_session(id, created).await, Err(Failure::Missing)));
        assert_eq!(w.bound_core(id, created).await.unwrap(), "earlier-core");
        assert!(w.launched_session(key).await.unwrap().is_none());
        assert!(core_calls(&desk).is_empty());
        desk.close().await;
    }

    #[tokio::test]
    async fn a_launch_pinned_to_the_holder_is_not_looked_for_in_core_before_its_session_is_recorded() {
        let desk = desk().await;
        let w = &desk.w;
        let launch = |pinned: bool| {
            let start = if pinned { History::start_launch_in_holder } else { History::start_launch };
            start(&w.history, "earlier-core", "pinned", "Hello", None, "{}", "").unwrap().unwrap()
        };
        let (record, key) = launch(true);
        assert_eq!(w.launch_core_id(&key).await.unwrap(), "earlier-core");
        assert!(w.launched_session(&key).await.unwrap().is_none());
        let agent = start(&desk, record, &key, "pinned").await;
        assert!(w.launched_session(&key).await.unwrap().is_some());
        assert!(core_calls(&desk).is_empty());

        // The recorded session replaces the note. A launch that failed keeps its own.
        let (_, failed) = launch(true);
        let (_, latest) = launch(true);
        let noted = |key: &str| holder_only_core(&w.history, key).is_some();
        assert_eq!((noted(&key), noted(&failed), noted(&latest)), (false, true, true));

        // Any other launch may run in Core.
        let (_, other) = launch(false);
        assert!(w.launched_session(&other).await.unwrap().is_none());
        assert!(!core_calls(&desk).is_empty());
        w.end_agent(&agent).await.unwrap();
        desk.close().await;
    }

    #[tokio::test]
    async fn a_core_session_is_still_looked_up_in_core() {
        let desk = desk().await;
        let (core, agent) = desk.w.bound_session("t1", 42).await.unwrap();
        assert_eq!((core.as_str(), agent.address.as_str()), ("core", "t1"));
        assert_eq!(core_calls(&desk), ["hello", "terminal.get"]);
        // Another Core is not asked for the session.
        assert!(desk.w.session_under("other", "t1", 42).await.unwrap().is_none());
        assert_eq!(core_calls(&desk), ["hello"]);
        desk.w.takes_tasks(&agent, Some(&core)).unwrap();
        desk.close().await;
    }
}
