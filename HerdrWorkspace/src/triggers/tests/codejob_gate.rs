use super::*;
use crate::history::History;

fn receive(history: &History, trigger: &Trigger, at: i64, body: Value) -> (i64, bool) {
    let result = testing::at(history, at, &Settings::default(), |ctx| {
        receive_webhook(ctx, trigger, &HeaderMap::new(), &body)
    });
    let Hooked::Fired(Some(event)) = result else {
        panic!("{result:?}")
    };
    event
}

fn job(history: &History, trigger: &Trigger, at: i64, n: i64) -> i64 {
    let (id, kept) = receive(
        history,
        trigger,
        at,
        json!({
            "source": "sb-codejob-watch", "ended": "2025-11-17T17:20:00Z",
            "id": format!("job-{n}"), "summary": format!("Completion [{n}] {}", "測試".repeat(50))
        }),
    );
    assert!(kept);
    id
}

#[test]
fn stale_replays_are_visible_without_outbox_rows() {
    let (_scratch, history) = testing::journal(&["Infra"]);
    let trigger = webhook(&history, "Infra", "Jobs", None);
    let ended = "2025-11-17T16:19:59.999+01:00"; // Two hours and one millisecond before T0.
    for body in [
        json!({"source":"sb-codejob", "id":"a", "ended":ended}),
        json!({"message":"source: sb-codejob-watch\nagent: Infra", "summary":"job ended", "id":"b", "ended":ended}),
    ] {
        let (id, kept) = receive(&history, &trigger, T0, body);
        assert!(!kept);
        let event = events(&history.db().unwrap(), trigger.id, 1)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            (event.id, event.state.as_str(), event.batch),
            (id, "suppressed", None)
        );
        assert_eq!(
            event.outcome_summary,
            format!("stale replay (ended {ended})")
        );
    }
    tick(&history, T0 + 60_000);
    let db = history.db().unwrap();
    for table in [
        "bot_outbox",
        "trigger_codejob_events",
        "trigger_event_batches",
    ] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0,
            "{table}"
        );
    }
}

#[test]
fn basic_iso_completion_timestamps_are_also_comparable() {
    for ended in ["20251117T151959Z", "2025-11-17T16:19:59+0100"] {
        assert_eq!(
            codejob::stale_reason(&json!({"ended":ended}), T0),
            Some(format!("stale replay (ended {ended})"))
        );
    }
}

#[test]
fn uses_completion_age_and_accepts_unknown_or_boundary_times() {
    let (_scratch, history) = testing::journal(&["Infra"]);
    // Each event is the first in its own window, so its normal delivery can be verified.
    for (n, ended) in [
        Some("2025-11-17T15:20:00Z"),
        Some("2025-11-17T17:19:59Z"),
        None,
        Some("bad date"),
    ]
    .into_iter()
    .enumerate()
    {
        let trigger = webhook(&history, "Infra", &format!("Jobs {n}"), None);
        let mut body =
            json!({"source":"sb-codejob", "started":"2025-11-14T00:00:00Z", "summary":"completed"});
        if let Some(ended) = ended {
            body["ended"] = json!(ended);
        }
        let (id, kept) = receive(&history, &trigger, T0, body);
        assert!(kept);
        let row = wakes(&history, "infra-id").pop().unwrap();
        assert!(row.3.contains(&format!("Event #{id} ")));
        type_row(&history, T0, row.0);
    }
}

#[test]
fn thirty_arrivals_make_one_immediate_wake_and_one_durable_digest() {
    let (scratch, history) = testing::journal(&["Infra"]);
    let trigger = webhook(&history, "Infra", "Jobs", None);
    let first = job(&history, &trigger, T0, 0);
    let mut ids = Vec::new();
    for n in 1..5 {
        ids.push(job(&history, &trigger, T0 + n * 2_000, n));
    }
    drop(history);
    let history = History::open_at(&scratch.path().join("workspace")).unwrap();
    for n in 5..30 {
        ids.push(job(&history, &trigger, T0 + n * 2_000, n));
    }
    tick(&history, T0 + 59_999);
    let before = wakes(&history, "infra-id");
    assert_eq!(before.len(), 1);
    assert!(before[0].3.contains(&format!("Event #{first} ")));
    assert!(!before[0].3.contains("Completion [1]"));
    assert!(is_held(&history.db().unwrap(), ids[0]).unwrap());

    // Even when the first row hasn't been typed, the digest is a separate, immutable batch.
    tick(&history, T0 + 60_000);
    tick(&history, T0 + 60_001);
    let rows = wakes(&history, "infra-id");
    assert_eq!(rows.len(), 2);
    assert_eq!(before[0], rows[0]);
    assert!(rows[1].3.contains("29 events"));
    for (n, id) in ids.iter().enumerate() {
        assert!(rows[1].3.contains(&format!("Event #{id} ")));
        assert!(rows[1].3.contains(&format!("Completion [{}]", n + 1)));
    }
    for row in rows {
        type_row(&history, T0 + 61_000, row.0);
    }
    tick(&history, T0 + 3_700_000);
    assert_eq!(wakes(&history, "infra-id").len(), 2);
    assert_eq!(waiting(&history, trigger.id), 0);
}

#[test]
fn five_use_normal_batching_and_other_sources_and_triggers_can_wake() {
    let (_scratch, history) = testing::journal(&["Infra"]);
    let a = webhook(&history, "Infra", "Mixed", None);
    let b = webhook(&history, "Infra", "Other jobs", None);
    for n in 0..5 {
        job(&history, &a, T0 + n, n);
    }
    let other = receive(
        &history,
        &a,
        T0 + 5,
        json!({
            "source":"unrelated", "message":"source: sb-codejob", "summary":"unrelated alarm",
            "ended":"2020-01-01T00:00:00Z"
        }),
    );
    assert!(other.1);
    let independent = job(&history, &b, T0 + 6, 10);
    let before = wakes(&history, "infra-id");
    assert_eq!(before.len(), 1);
    assert!(before[0].3.contains(&format!("Event #{} ", other.0)));
    assert!(before[0].3.contains(&format!("Event #{independent} ")));
    assert!(!before[0].3.contains("Completion [1]"));
    tick(&history, T0 + 60_000);
    let after = wakes(&history, "infra-id");
    assert_eq!(
        after.len(),
        1,
        "five completions use the normal pending wake"
    );
    for n in 0..5 {
        assert!(after[0].3.contains(&format!("Completion [{n}]")));
    }
}

#[test]
fn digest_respects_the_cap_and_retries_only_a_definitively_unsent_wake() {
    let (_scratch, history) = testing::journal(&["Infra"]);
    let trigger = webhook(&history, "Infra", "Jobs", Some(1));
    for n in 0..6 {
        job(&history, &trigger, T0 + n, n);
    }
    tick(&history, T0 + 60_000);
    let rows = wakes(&history, "infra-id");
    assert_eq!(
        rows.len(),
        1,
        "the pending first wake reserves the daily turn"
    );
    type_row(&history, T0 + 60_000, rows[0].0);
    let release = T0 + 60_000 + DAY_MS + 1;
    tick(&history, release);
    let digest = wakes(&history, "infra-id")[1].clone();
    assert!(digest.3.contains("5 events"));
    testing::at(&history, release + 1, &Settings::default(), |ctx| {
        crate::bots::rules::untyped(ctx, digest.0, "transport unavailable")
    });
    tick(&history, release + 3_599_999);
    assert_eq!(wakes(&history, "infra-id")[1].0, digest.0);
    tick(&history, release + 3_600_000);
    let retry = wakes(&history, "infra-id")[1].clone();
    assert_ne!(retry.0, digest.0);
    assert_eq!(retry.3, digest.3);
    history
        .db()
        .unwrap()
        .execute(
            "UPDATE bot_outbox SET state='failed',delivery_receipt='uncertain' WHERE id=?1",
            [retry.0],
        )
        .unwrap();
    tick(&history, release + 8_000_000);
    assert_eq!(wakes(&history, "infra-id")[1].0, retry.0);
}

#[test]
fn closed_digest_reserves_the_turn_when_ingest_beats_the_clock() {
    for source in ["sb-codejob", "unrelated"] {
        let (_scratch, history) = testing::journal(&["Infra"]);
        let trigger = webhook(&history, "Infra", "Mixed", Some(1));
        for n in 0..6 {
            job(&history, &trigger, T0 + n, n);
        }
        let first = wakes(&history, "infra-id")[0].0;
        type_row(&history, T0 + 10, first);
        tick(&history, T0 + 60_000);
        assert_eq!(wakes(&history, "infra-id").len(), 1);

        let at = T0 + 10 + DAY_MS + 1;
        let (next, kept) = receive(
            &history,
            &trigger,
            at,
            json!({"source": source, "id": "next", "summary": "New arrival"}),
        );
        assert!(kept);
        let rows = wakes(&history, "infra-id");
        assert_eq!(rows.len(), 2);
        assert!(rows[1].3.contains("sb-codejob burst digest"));
        assert!(!rows[1].3.contains("New arrival"));
        assert_eq!(events(&history.db().unwrap(), trigger.id, 1).unwrap()[0].batch, None);
        tick(&history, at);
        assert_eq!(wakes(&history, "infra-id"), rows);

        type_row(&history, at + 1, rows[1].0);
        tick(&history, at + DAY_MS + 2);
        let rows = wakes(&history, "infra-id");
        assert_eq!(rows.len(), 3);
        assert!(rows[2].3.contains(&format!("Event #{next} ")));
    }
}

#[test]
fn closed_small_window_uses_ordinary_waiting_retention() {
    let (_scratch, history) = testing::journal(&["Infra"]);
    let trigger = webhook(&history, "Infra", "Jobs", Some(1));
    job(&history, &trigger, T0, 0);
    for n in 1..=5 {
        job(&history, &trigger, T0 + 60_000 + n, n);
    }
    // The first window's pending wake holds the cap while the second leader is still loose.
    tick(&history, T0 + 60_000 + 5 + KEEP_WAITING_MS + 1);
    assert_eq!(waiting(&history, trigger.id), 0);
    let db = history.db().unwrap();
    assert_eq!(one(&db, trigger.id).unwrap().unwrap().dropped_total, 6);
    assert!(events(&db, trigger.id, 6).unwrap().iter().all(|e| e.state == "dropped"));
}

#[test]
fn explicit_codejob_delivery_keys_distinguish_same_summary_and_dedup_replays() {
    let (_scratch, history) = testing::journal(&["Infra"]);
    let trigger = webhook(&history, "Infra", "Jobs", None);
    // Ingress reloads the trigger, so persist the cooldown before sending deliveries.
    set_limits(
        &history.db().unwrap(),
        trigger.id,
        &TriggerLimits {
            cooldown_secs: Some(300),
            ..Default::default()
        },
        T0,
    )
    .unwrap()
    .unwrap();
    for n in 0..6 {
        let body = json!({
            "message": "source: sb-codejob-watch",
            "summary": "Job completed",
            "dedupe_key": format!("delivery-{n}")
        });
        assert!(receive(&history, &trigger, T0 + n * 2, body.clone()).1);
        assert!(!receive(&history, &trigger, T0 + n * 2 + 1, body).1);
    }
    tick(&history, T0 + 60_000);
    let rows = wakes(&history, "infra-id");
    assert_eq!(rows.len(), 2);
    assert!(rows[1].3.contains("5 events"));
}

#[test]
fn overdue_large_window_keeps_every_member_and_rolls_over_at_sixty_seconds() {
    let (_scratch, history) = testing::journal(&["Infra"]);
    let trigger = webhook(&history, "Infra", "Jobs", Some(1));
    let total = KEEP_WAITING + 5;
    let ids = testing::at(&history, T0, &Settings::default(), |ctx| {
        let mut ids = Vec::new();
        for n in 0..total {
            let body =
                json!({"source":"sb-codejob", "id": n.to_string(), "summary": n.to_string()});
            let Hooked::Fired(Some((id, true))) =
                receive_webhook(ctx, &trigger, &HeaderMap::new(), &body)?
            else {
                panic!("completion {n} was not accepted")
            };
            ids.push(id);
        }
        Ok(ids)
    });
    let row = wakes(&history, "infra-id")[0].0;
    type_row(&history, T0 + 10, row);
    // New ingest can precede the clock step at the exact boundary.
    let next = job(&history, &trigger, T0 + 60_000, total);
    assert_eq!(wakes(&history, "infra-id").len(), 1);
    let expired = T0 + 60_000 + KEEP_WAITING_MS + 1;
    tick(&history, expired);
    let rows = wakes(&history, "infra-id");
    assert_eq!(rows.len(), 2);
    let digest = &rows[1];
    let db = history.db().unwrap();
    let members = db
        .prepare("SELECT event FROM trigger_event_batches WHERE batch=?1 ORDER BY event")
        .unwrap()
        .query_map([digest.0], |r| r.get::<_, i64>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(members, ids[1..]);
    assert!(digest.3.contains("trigger_events"));
    assert_eq!(one(&db, trigger.id).unwrap().unwrap().dropped_total, 1);
    let next_event = events(&db, trigger.id, 1).unwrap().pop().unwrap();
    assert_eq!((next_event.id, next_event.state.as_str()), (next, "dropped"));
    drop(db);
    let owner = testing::bot(&history, "Infra");
    let last_page = testing::at(
        &history,
        expired + 1,
        &Settings::default(),
        |ctx| batch_text(ctx, &owner, ids[1], 500),
    )
    .unwrap();
    assert!(last_page.contains(&format!("Event #{} ", ids.last().unwrap())));
}
