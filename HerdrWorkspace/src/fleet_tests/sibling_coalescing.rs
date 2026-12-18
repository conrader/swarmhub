//! Integration tests for sibling-outcome coalescing (`bot_outbox` + `bot_outbox_rides`).
use super::job_delivery::{FakeCore, session, workspace};
use crate::{
    Workspace,
    bots::{
        self,
        cli::TellOptions,
        coalesce::{self, DEFAULT_COALESCE_MS},
        desk,
        rules::{self, Closing, Kind},
        testing,
    },
    history::now,
};
use rusqlite::params;

const PARENT: &str = "parent-id";

struct Fixture {
    _tmp: tempfile::TempDir,
    w: Workspace,
    core: FakeCore,
}

impl Fixture {
    fn new() -> Self {
        let (tmp, history) = testing::journal(&["Parent", "Comms", "Operator", "Worker"]);
        let w = workspace(tmp.path(), history);
        let core = FakeCore::start(&w.core.0);
        core.agents(vec![session(&w.history, PARENT, "t1", 42, "idle")]);
        Self { _tmp: tmp, w, core }
    }

    async fn drain(&self) {
        for task in desk::drain(&self.w) {
            tokio::time::timeout(std::time::Duration::from_secs(10), task)
                .await
                .unwrap()
                .unwrap();
        }
    }

    fn typed(&self) -> Vec<String> {
        self.core
            .writes()
            .iter()
            .map(|write| write["text"].as_str().unwrap().to_owned())
            .collect()
    }

    fn outbox_for_parent(&self) -> Vec<(i64, String, i64, i64, i64, i64)> {
        let db = self.w.history.db().unwrap();
        db.prepare(
            "SELECT id, state, retry_after_ms, coalesce_hold_until_ms, coalesce_hold_ms, coalesced_siblings
             FROM bot_outbox WHERE bot=?1 AND cause='outcome' ORDER BY id",
        )
        .unwrap()
        .query_map([PARENT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }
}

#[tokio::test]
async fn single_flight_outcome_delivers_immediately_with_zero_hold() {
    let f = Fixture::new();
    let parent = testing::bot(&f.w.history, "Parent");
    let comms = testing::bot(&f.w.history, "Comms");
    let set = bots::Settings::default();
    let t0 = now();

    let ask = testing::at(&f.w.history, t0, &set, |ctx| {
        rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Comms", "Status check?", "test", &TellOptions::default(),
        )
    })
    .unwrap()
    .id;

    testing::at(&f.w.history, t0 + 1_000, &set, |ctx| {
        rules::close(ctx, &comms, ask, Closing::Reply("All green."), "test")
    })
    .unwrap();

    let rows = f.outbox_for_parent();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "pending");
    assert_eq!(rows[0].2, 0, "0ms retry_after_ms on single-flight");
    assert_eq!(rows[0].3, 0, "0ms coalesce_hold_until_ms on single-flight");
    assert_eq!(rows[0].4, 0, "0ms coalesce_hold_ms on single-flight");
    assert_eq!(rows[0].5, 0, "0 coalesced_siblings on single-flight");

    f.drain().await;
    let typed = f.typed();
    assert_eq!(typed.len(), 1);
    assert!(typed[0].contains("All green."), "{}", typed[0]);
}

#[tokio::test]
async fn two_parallel_outcomes_early_flush_together_in_one_turn_via_rides() {
    let f = Fixture::new();
    let parent = testing::bot(&f.w.history, "Parent");
    let comms = testing::bot(&f.w.history, "Comms");
    let operator = testing::bot(&f.w.history, "Operator");
    let set = bots::Settings::default();
    let t0 = now();

    let (ask_id, handoff_id) = testing::at(&f.w.history, t0, &set, |ctx| -> rusqlite::Result<(i64, i64)> {
        let a = rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Comms", "Check queue", "test", &TellOptions::default(),
        )?
        .unwrap()
        .id;
        let h = rules::send_with_options(
            ctx, &parent, None, Kind::Handoff, "Operator", "Sync catalog", "test", &TellOptions::default(),
        )?
        .unwrap()
        .id;
        Ok((a, h))
    });

    // Operator accepts handoff -> still an open sibling (state='accepted').
    testing::at(&f.w.history, t0 + 500, &set, |ctx| {
        rules::close(ctx, &operator, handoff_id, Closing::Accept, "test")
    })
    .unwrap();

    // Comms replies at t0 -> open_siblings == 1 -> held up to t0 + 30s.
    testing::at(&f.w.history, t0, &set, |ctx| {
        rules::close(ctx, &comms, ask_id, Closing::Reply("Queue has 2 items."), "test")
    })
    .unwrap();

    let rows = f.outbox_for_parent();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].2, t0 + DEFAULT_COALESCE_MS, "held for 30s window");
    assert_eq!(rows[0].3, t0 + DEFAULT_COALESCE_MS);
    assert_eq!(rows[0].5, 1, "observed 1 open sibling");

    // Draining while held must NOT wake Parent yet.
    f.drain().await;
    assert!(f.typed().is_empty(), "must stay held while sibling is open");

    // Operator reports handoff result at t0 + 10s -> open_siblings drops to 0 -> immediate early flush!
    testing::at(&f.w.history, t0 + 10_000, &set, |ctx| {
        rules::close(ctx, &operator, handoff_id, Closing::Reply("Catalog synced 14 SKUs."), "test")
    })
    .unwrap();

    let rows = f.outbox_for_parent();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].2, 0, "1st outcome early-flushed");
    assert_eq!(rows[0].3, 0, "hold cleared on early flush");
    assert_eq!(rows[0].4, 10_000, "exact 10s coalesce_hold_ms telemetry recorded");
    assert_eq!(rows[0].5, 1, "coalesced_siblings preserved");
    assert_eq!(rows[1].2, 0, "2nd outcome delivers immediately");
    assert_eq!(rows[1].4, 0, "2nd outcome had 0ms hold");

    // One drain delivers BOTH outcomes in 1 single turn via bot_outbox_rides!
    f.drain().await;
    let typed = f.typed();
    assert_eq!(typed.len(), 1, "both outcomes coalesced into 1 turn: {typed:?}");
    assert!(typed[0].contains("Queue has 2 items."), "{}", typed[0]);
    assert!(typed[0].contains("Catalog synced 14 SKUs."), "{}", typed[0]);

    let db = f.w.history.db().unwrap();
    let (s0, task0, receipt0): (String, Option<i64>, Option<String>) = db
        .query_row(
            "SELECT state, task, delivery_receipt FROM bot_outbox WHERE id=?1",
            [rows[0].0],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let (s1, task1, receipt1): (String, Option<i64>, Option<String>) = db
        .query_row(
            "SELECT state, task, delivery_receipt FROM bot_outbox WHERE id=?1",
            [rows[1].0],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((s0.as_str(), receipt0.as_deref()), ("typed", Some("acknowledged")));
    assert_eq!((s1.as_str(), receipt1.as_deref()), ("typed", Some("acknowledged")));
    let carrier_task = task0.expect("1st outcome is carrier");
    assert!(task1.is_none(), "2nd outcome rode with carrier");
    let (ride_carrier, ride_task): (i64, i64) = db
        .query_row(
            "SELECT carrier, task FROM bot_outbox_rides WHERE outbox=?1",
            [rows[1].0],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((ride_carrier, ride_task), (rows[0].0, carrier_task));
}

#[tokio::test]
async fn helper_and_interbot_siblings_coalesce_into_one_turn_regardless_of_order() {
    let f = Fixture::new();
    let parent = testing::bot(&f.w.history, "Parent");
    let comms = testing::bot(&f.w.history, "Comms");
    let set = bots::Settings::default();
    let t0 = now();

    // Parent starts an ask to Comms AND a helper with helper_followups.
    let ask_id = testing::at(&f.w.history, t0, &set, |ctx| {
        rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Comms", "Check vendor", "test", &TellOptions::default(),
        )
    })
    .unwrap()
    .id;

    let db = f.w.history.db().unwrap();
    db.execute_batch(
        "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
             (100,'parent-lk','core','t1',1,'parent','task','sent','parent turn',1),
             (101,'helper-lk','core','t9',2,'helper','task','sent','audit repo',2);
         INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
             VALUES(101,'parent-lk','audit-1','easy','code','default');
         INSERT INTO helper_followups(task,launch,bot,instruction)
             VALUES(101,101,'parent-id','combine results');",
    )
    .unwrap();
    drop(db);

    // Helper finishes first at t0 while ask_id is still open -> held!
    let helper_outbox = testing::at(&f.w.history, t0, &set, |ctx| -> rusqlite::Result<i64> {
        let id = rules::post(
            ctx,
            rules::Post {
                bot: PARENT,
                text: "[From SwarmHub] Your helper audit-1 finished its assignment.\n\nHelper reply:\nAudit clean.",
                cause: "outcome",
                ..Default::default()
            },
        )?;
        ctx.db.execute("UPDATE helper_followups SET outbox=?1 WHERE task=101", [id])?;
        let wake = coalesce::apply_for_outcomes(ctx, PARENT, &[id], false, None, DEFAULT_COALESCE_MS)?;
        assert!(!wake, "helper outcome must hold while ask sibling is open");
        Ok(id)
    });

    // Comms replies at t0 + 7s -> open_siblings == 0 -> early-flushes helper_outbox!
    testing::at(&f.w.history, t0 + 7_000, &set, |ctx| {
        rules::close(ctx, &comms, ask_id, Closing::Reply("Vendor confirmed."), "test")
    })
    .unwrap();

    // Drain delivers BOTH the Comms exchange reply (carrier) AND the earlier helper_outbox (rider) in 1 turn!
    f.drain().await;
    let typed = f.typed();
    assert_eq!(typed.len(), 1, "exchange + helper outcome coalesced into 1 turn: {typed:?}");
    assert!(typed[0].contains("Vendor confirmed."), "{}", typed[0]);
    assert!(typed[0].contains("Audit clean."), "{}", typed[0]);

    let rode: bool = f
        .w
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_outbox_rides WHERE outbox=?1)",
            [helper_outbox],
            |r| r.get(0),
        )
        .unwrap();
    assert!(rode, "helper outcome rode cleanly in bot_outbox_rides");
}

#[tokio::test]
async fn hard_cap_flushes_at_30s_from_first_held_outcome_even_with_mid_window_arrival() {
    let f = Fixture::new();
    let parent = testing::bot(&f.w.history, "Parent");
    let comms = testing::bot(&f.w.history, "Comms");
    let operator = testing::bot(&f.w.history, "Operator");
    let set = bots::Settings::default();
    // Use a past anchor so after sweep at t0 + 30_000, give_up_ms > now() and retry_after_ms == 0.
    let t0 = now() - DEFAULT_COALESCE_MS - 1_000;

    let (ask1, ask2, _ask3) = testing::at(&f.w.history, t0, &set, |ctx| -> rusqlite::Result<(i64, i64, i64)> {
        let a1 = rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Comms", "Q1", "test", &TellOptions::default(),
        )?.unwrap().id;
        let a2 = rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Operator", "Q2", "test", &TellOptions::default(),
        )?.unwrap().id;
        let a3 = rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Worker", "Q3", "test", &TellOptions::default(),
        )?.unwrap().id;
        Ok((a1, a2, a3))
    });

    // Q1 finishes at t0 -> held to t0 + 30s (2 open siblings).
    testing::at(&f.w.history, t0, &set, |ctx| {
        rules::close(ctx, &comms, ask1, Closing::Reply("Answer 1."), "test")
    })
    .unwrap();

    // Q2 finishes mid-window at t0 + 15s while Q3 is still open -> anchored to t0 + 30s (NOT t0 + 45s!).
    testing::at(&f.w.history, t0 + 15_000, &set, |ctx| {
        rules::close(ctx, &operator, ask2, Closing::Reply("Answer 2."), "test")
    })
    .unwrap();

    let rows = f.outbox_for_parent();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].2, t0 + DEFAULT_COALESCE_MS, "1st anchored at t0 + 30s");
    assert_eq!(rows[1].2, t0 + DEFAULT_COALESCE_MS, "2nd shares hard cap t0 + 30s (no starvation)");

    // At t0 + 29_999, sweep does not release yet.
    let early = testing::at(&f.w.history, t0 + DEFAULT_COALESCE_MS - 1, &set, |ctx| {
        coalesce::sweep(ctx, None)
    });
    assert!(!early);

    // At t0 + 30_000, hard cap expires -> sweep releases BOTH even though Q3 is still open!
    let flushed = testing::at(&f.w.history, t0 + DEFAULT_COALESCE_MS, &set, |ctx| {
        coalesce::sweep(ctx, None)
    });
    assert!(flushed);

    let rows = f.outbox_for_parent();
    assert_eq!(rows[0].2, 0);
    assert_eq!(rows[1].2, 0);
    assert_eq!(rows[0].4, DEFAULT_COALESCE_MS, "1st held full 30s");
    assert_eq!(rows[1].4, DEFAULT_COALESCE_MS - 15_000, "2nd held remaining 15s");

    f.drain().await;
    let typed = f.typed();
    assert_eq!(typed.len(), 1, "1st + 2nd flushed together at hard cap in 1 turn");
    assert!(typed[0].contains("Answer 1.") && typed[0].contains("Answer 2."), "{}", typed[0]);
}

#[tokio::test]
async fn person_pending_urgent_failure_and_outbound_requests_bypass_hold() {
    let f = Fixture::new();
    let parent = testing::bot(&f.w.history, "Parent");
    let comms = testing::bot(&f.w.history, "Comms");
    let operator = testing::bot(&f.w.history, "Operator");
    let worker = testing::bot(&f.w.history, "Worker");
    let set = bots::Settings::default();
    let t0 = now();

    // 1. Outbound ask/handoff requests (`cause='message'`) NEVER get coalesce-held even when receiver has open siblings.
    let (ask_a, ask_b, ask_c, ask_d) = testing::at(&f.w.history, t0, &set, |ctx| -> rusqlite::Result<(i64, i64, i64, i64)> {
        let a = rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Comms", "A", "test", &TellOptions::default(),
        )?.unwrap().id;
        let b = rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Operator", "B", "test", &TellOptions::default(),
        )?.unwrap().id;
        let c = rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Worker", "C", "test", &TellOptions::default(),
        )?.unwrap().id;
        // Outbound ask from Comms to Parent (while Parent has open siblings) must have 0ms hold.
        let d = rules::send_with_options(
            ctx, &comms, None, Kind::Ask, "Parent", "Inbound ask to Parent", "test", &TellOptions::default(),
        )?.unwrap().id;
        Ok((a, b, c, d))
    });

    let outbound_retry: i64 = f
        .w
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT retry_after_ms FROM bot_outbox WHERE message=?1 AND cause='message'",
            [ask_d],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(outbound_retry, 0, "outbound ask request must have 0ms hold");

    // 2. Urgent/P0 reply bypasses hold (0ms) even while ask_b and ask_c are open.
    testing::at(&f.w.history, t0, &set, |ctx| {
        rules::close(ctx, &comms, ask_a, Closing::Reply("P0: database outage detected"), "test")
    })
    .unwrap();
    let rows = f.outbox_for_parent();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].2, 0, "P0 outcome bypasses hold");
    assert_eq!(rows[0].4, 0, "0ms coalesce_hold_ms on P0 bypass");

    // 3. Declined ask (failure) bypasses hold (0ms) even while ask_c is open.
    testing::at(&f.w.history, t0 + 1_000, &set, |ctx| {
        rules::close(ctx, &operator, ask_b, Closing::Decline("Cannot access repo"), "test")
    })
    .unwrap();
    let rows = f.outbox_for_parent();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].2, 0, "declined outcome bypasses hold");

    // 4. Active person_pending on Parent bypasses hold (0ms) even with another open sibling.
    let _ask_e = testing::at(&f.w.history, t0 + 2_000, &set, |ctx| {
        rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Comms", "E", "test", &TellOptions::default(),
        )
    })
    .unwrap()
    .id;
    let agent: crate::core::Terminal =
        serde_json::from_value(session(&f.w.history, PARENT, "t1", 42, "idle")).unwrap();
    let (task_id, _) = f.w.history.start_task("core", &agent, "Human message", None, false, &[]).unwrap();
    f.w.history
        .enqueue_person_pending(Some(PARENT), "core", &agent, task_id, "Human message")
        .unwrap();

    testing::at(&f.w.history, t0 + 3_000, &set, |ctx| {
        rules::close(ctx, &worker, ask_c, Closing::Reply("Routine result."), "test")
    })
    .unwrap();
    let rows = f.outbox_for_parent();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2].2, 0, "person_pending bypasses coalesce hold (0ms)");
    assert_eq!(rows[2].4, 0, "0ms coalesce_hold_ms when person_pending active");
}

#[tokio::test]
async fn busy_bot_becoming_idle_past_hard_cap_adds_no_extra_hold() {
    let f = Fixture::new();
    let parent = testing::bot(&f.w.history, "Parent");
    let comms = testing::bot(&f.w.history, "Comms");
    let set = bots::Settings::default();
    let t0 = now() - DEFAULT_COALESCE_MS - 10_000;

    let (ask1, _ask2) = testing::at(&f.w.history, t0, &set, |ctx| -> rusqlite::Result<(i64, i64)> {
        let a1 = rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Comms", "Q1", "test", &TellOptions::default(),
        )?.unwrap().id;
        let a2 = rules::send_with_options(
            ctx, &parent, None, Kind::Ask, "Operator", "Q2", "test", &TellOptions::default(),
        )?.unwrap().id;
        Ok((a1, a2))
    });

    // Helper outcome arrives at t0 while ask1 & ask2 are open -> held to t0 + 30s.
    let helper_id = testing::at(&f.w.history, t0, &set, |ctx| -> rusqlite::Result<i64> {
        let id = rules::post(
            ctx,
            rules::Post {
                bot: PARENT,
                text: "[From SwarmHub] Your helper h1 finished its assignment.\n\nHelper reply:\nDone.",
                cause: "outcome",
                ..Default::default()
            },
        )?;
        let wake = coalesce::apply_for_outcomes(ctx, PARENT, &[id], false, None, DEFAULT_COALESCE_MS)?;
        assert!(!wake);
        Ok(id)
    });

    // Simulate Parent being busy past the 30s hard cap (t0 + 40s), then becoming idle.
    let db = f.w.history.db().unwrap();
    db.execute(
        "INSERT INTO bot_outbox_busy(outbox, original_deadline_ms, last_live_ms, reason)
         VALUES (?1, ?2, ?3, 'working')",
        params![helper_id, t0 + 600_000, t0 + 5_000],
    )
    .unwrap();
    drop(db);

    // Sweep / ready at t0 + 40s (past hard cap) -> finalize hold; when bot is idle, retry_after_ms is 0.
    testing::at(&f.w.history, t0 + DEFAULT_COALESCE_MS + 10_000, &set, |ctx| {
        ctx.db.execute("UPDATE bot_outbox_busy SET reason='ready' WHERE outbox=?1", [helper_id])?;
        coalesce::sweep(ctx, None).map(|_| ())
    });

    let (retry, hold_until, hold_ms): (i64, i64, i64) = f
        .w
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT retry_after_ms, coalesce_hold_until_ms, coalesce_hold_ms FROM bot_outbox WHERE id=?1",
            [helper_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(retry, 0, "no extra hold past hard cap once idle");
    assert_eq!(hold_until, 0);
    assert_eq!(hold_ms, DEFAULT_COALESCE_MS, "hold telemetry capped at 30s");

    // Clean up ask1 reply to ensure no stale interactions.
    let _ = testing::at(&f.w.history, t0 + DEFAULT_COALESCE_MS + 11_000, &set, |ctx| {
        rules::close(ctx, &comms, ask1, Closing::Reply("Ok."), "test")
    });
}
