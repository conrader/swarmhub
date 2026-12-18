//! Single-call compatibility adapter. Policy, reviewed sends, OpenCode, Codex
//! steering and any existing recovery writes stay with their current owners.
use crate::core::{Core, Delivery, Failure, Terminal, TerminalSend};
use std::{io::Write, time::Duration};

// Compatibility reader/writer ships before any live claims use it.
#[allow(dead_code)]
pub(crate) mod attempts;
#[cfg(test)]
mod fixtures;

pub(crate) trait TurnTransport {
    async fn submit(
        &self,
        agent: &Terminal,
        text: &str,
        guard: Option<&str>,
    ) -> Result<TerminalSend, Failure>;
    async fn steer(&self, agent: &Terminal, text: &str) -> Result<TerminalSend, Failure>;
    async fn interrupt_turn(&self, agent: &Terminal) -> Result<String, Failure>;
    /// Snapshot only. Never invoke recover_send here, as it can write.
    #[allow(dead_code)]
    async fn reconcile(&self, agent: &Terminal) -> Result<Terminal, Failure>;
}

impl TurnTransport for Core {
    async fn submit(
        &self,
        agent: &Terminal,
        text: &str,
        guard: Option<&str>,
    ) -> Result<TerminalSend, Failure> {
        self.send_terminal(agent, text, guard).await
    }
    async fn steer(&self, agent: &Terminal, text: &str) -> Result<TerminalSend, Failure> {
        self.send_if_working(agent, text).await
    }
    async fn interrupt_turn(&self, agent: &Terminal) -> Result<String, Failure> {
        self.interrupt(agent).await
    }
    async fn reconcile(&self, agent: &Terminal) -> Result<Terminal, Failure> {
        let current = self.agent(&agent.address, agent.created_ms).await?;
        if current.launch_key() != agent.launch_key() {
            return Err(Failure::Missing);
        }
        Ok(current)
    }
}

/// No transport handle, task text or journal access. Legacy start hints
/// cannot acknowledge an attempt. Elapsed includes warm readiness waits.
fn shadow_decision(result: &Result<Delivery, Failure>) -> &'static str {
    match result {
        Ok(d) if d.started == Some(true) => "start_observed",
        Err(error)
            if matches!(
                crate::delivery_failure(error).0,
                crate::history::State::NotSent
            ) =>
        {
            "not_sent"
        }
        _ => "reconcile",
    }
}

pub(crate) fn observe_legacy(
    agent: &Terminal,
    result: &Result<Delivery, Failure>,
    elapsed: Duration,
) {
    if std::env::var_os("SWARMHUB_DISPATCH_SHADOW").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let provider = match agent.template.as_deref() {
        Some(name @ ("codex" | "antigravity" | "opencode")) => name,
        _ => "other",
    };
    let _ = writeln!(
        std::io::stderr(),
        "dispatch_shadow provider={provider} decision={} legacy_wait_us={}",
        shadow_decision(result),
        elapsed.as_micros()
    );
}
pub(crate) mod structured;

const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);

/// Advance the workspace writer epoch on startup, fence prior-epoch attempts,
/// and run an initial reconciliation pass (cutoffs + late reply-receipt ACKs).
pub(crate) fn init_startup(
    history: &crate::history::History,
    at: i64,
) -> rusqlite::Result<(i64, attempts::ReconcileReport)> {
    let mut db = crate::history::connection(history.file())?;
    let (epoch, fenced) = attempts::init_epoch(&mut db, at)?;
    let mut report = attempts::reconcile(&mut db, at)?;
    report.fenced = fenced;
    Ok((epoch, report))
}

/// Run one periodic reconciliation pass for cutoffs and late reply-receipt ACKs.
pub(crate) fn reconcile_once(
    history: &crate::history::History,
    at: i64,
) -> rusqlite::Result<attempts::ReconcileReport> {
    let mut db = crate::history::connection(history.file())?;
    attempts::reconcile(&mut db, at)
}

/// Fence prior-epoch attempts synchronously at startup and spawn the periodic
/// reconciler for expired cutoffs and late reply-receipt ACKs.
pub(crate) fn start_reconciling(history: crate::history::History) {
    if let Err(error) = init_startup(&history, crate::history::now()) {
        eprintln!("SwarmHub dispatch startup reconciliation failed: {error}");
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        loop {
            tick.tick().await;
            let h = history.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = reconcile_once(&h, crate::history::now());
            })
            .await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::History;

    #[test]
    fn startup_fences_prior_epoch_and_periodic_reconcile_repairs_and_closes() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (task1, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let (task2, _) = history
            .start_launch("core", "bot2", "second", None, "{}", "")
            .unwrap()
            .unwrap();
        {
            let mut db = crate::history::connection(history.file()).unwrap();
            let mut tx = db.transaction().unwrap();
            for (task, deadline) in [(task1, 2000_i64), (task2, 2000_i64)] {
                let sections = [attempts::Section { task, outbox: None }];
                let logical = format!("task:{task}");
                let req = attempts::Request {
                    logical: &logical,
                    client_id: None,
                    launch: &key,
                    address: "t1",
                    created_ms: 10,
                    backend: "codex_rpc",
                    epoch: 1,
                    session: "s1",
                    payload: b"hello",
                    sections: &sections,
                    deadline_ms: deadline,
                };
                assert_eq!(
                    attempts::enqueue(&mut tx, &req, 100).unwrap(),
                    attempts::Admission::Created
                );
                let cur = attempts::latest(&tx, &logical).unwrap().unwrap();
                assert!(attempts::advance(&mut tx, &cur, attempts::Change::Reserve, 101).unwrap());
                let cur = attempts::latest(&tx, &logical).unwrap().unwrap();
                assert!(attempts::advance(&mut tx, &cur, attempts::Change::Intent, 102).unwrap());
            }
            let cur2 = attempts::latest(&tx, &format!("task:{task2}"))
                .unwrap()
                .unwrap();
            assert!(attempts::advance(&mut tx, &cur2, attempts::Change::Refused, 103).unwrap());
            tx.commit().unwrap();
        }

        // Startup fences epoch 1 -> epoch 2 (task1 submitting->uncertain, task2 stays not_sent@epoch2).
        let (epoch, start_rep) = init_startup(&history, 1000).unwrap();
        assert_eq!(epoch, 2);
        assert_eq!(start_rep.fenced, 2);
        assert_eq!(start_rep.cutoffs, 0);

        // Periodic reconcile after deadline closes task1 -> unconfirmed, task2 -> stopped.
        let rep = reconcile_once(&history, 2500).unwrap();
        assert_eq!(rep.cutoffs, 2);
        assert_eq!(rep.late_acks, 0);
        let db = history.db().unwrap();
        assert_eq!(
            attempts::latest(&db, &format!("task:{task1}"))
                .unwrap()
                .unwrap()
                .phase,
            "unconfirmed"
        );
        assert_eq!(
            attempts::latest(&db, &format!("task:{task2}"))
                .unwrap()
                .unwrap()
                .phase,
            "stopped"
        );

        // Late reply receipt repairs unconfirmed task1 -> acknowledged.
        let reply_id: i64 = db
            .query_row(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES('core','t1',10,'bot','reply','received','done',3000) RETURNING id",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO task_reply_receipts(task, reply) VALUES(?1, ?2)",
            rusqlite::params![task1, reply_id],
        )
        .unwrap();
        drop(db);

        let rep = reconcile_once(&history, 3100).unwrap();
        assert_eq!(rep.late_acks, 1);
        let db = history.db().unwrap();
        assert_eq!(
            attempts::latest(&db, &format!("task:{task1}"))
                .unwrap()
                .unwrap()
                .phase,
            "acknowledged"
        );
    }
}
