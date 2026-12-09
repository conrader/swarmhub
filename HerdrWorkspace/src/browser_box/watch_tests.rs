use super::*;
use crate::browser_box::{
    WaitingForPerson,
    keys::{PageProbeOutcome, PageTabSnapshot, StoredPasskey, TotpAlgorithm, TotpDraft},
    secrets,
};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

fn fast_timings() -> WatchTimings {
    WatchTimings {
        poll_interval: Duration::from_millis(20),
        settle_debounce: Duration::from_millis(35),
        max_settle_wait: Duration::from_millis(120),
    }
}

fn default_spec(reason: Option<&str>) -> WatchSpec {
    WatchSpec {
        reason: reason.map(str::to_string),
        url_contains: None,
        url_not_contains: None,
        text_appears: None,
        text_gone: None,
        on_reload: None,
        timeout: Duration::from_secs(60),
        notify_on_timeout: false,
        tab_index: None,
        clear_waiting: None,
    }
}

fn tab(target_id: &str, url: &str, title: &str, ready_state: &str) -> PageProbeOutcome {
    tab_with_origin(target_id, url, title, ready_state, Some("1000"))
}

fn tab_with_origin(
    target_id: &str,
    url: &str,
    title: &str,
    ready_state: &str,
    time_origin: Option<&str>,
) -> PageProbeOutcome {
    PageProbeOutcome::Tab(PageTabSnapshot {
        target_id: target_id.into(),
        url: url.into(),
        title: title.into(),
        ready_state: ready_state.into(),
        time_origin: time_origin.map(str::to_string),
        text_appears_match: None,
        text_gone_present: None,
    })
}

#[test]
fn evaluator_default_url_change_debounce_multihop_and_blank_guard() {
    let base = Baseline {
        target_id: "T1".into(),
        url: "https://accounts.example.com/challenge?flow=123#step1".into(),
        title: "Approve sign-in".into(),
        time_origin: Some("1000".into()),
    };
    let timings = WatchTimings {
        poll_interval: Duration::from_millis(1500),
        settle_debounce: Duration::from_millis(1500),
        max_settle_wait: Duration::from_millis(4500),
    };
    let mut ev = WatchEvaluator::new(default_spec(Some("Approve 2FA")), base, timings);
    let t0 = Instant::now();

    // Unchanged URL (or fragment-only change) does not trigger.
    assert_eq!(
        ev.evaluate(
            t0,
            &tab(
                "T1",
                "https://accounts.example.com/challenge?flow=123#step2",
                "Approve sign-in",
                "complete"
            )
        ),
        EvalAction::Continue
    );

    // Transient about:blank during redirect is ignored.
    assert_eq!(
        ev.evaluate(t0 + Duration::from_millis(500), &tab("T1", "about:blank", "", "loading")),
        EvalAction::Continue
    );

    // First hop of OAuth redirect detected -> enters settling debounce.
    let hop1 = tab(
        "T1",
        "https://accounts.example.com/oauth/callback?code=SECRET_OAUTH_CODE",
        "Signing in...",
        "interactive",
    );
    assert!(matches!(
        ev.evaluate(t0 + Duration::from_millis(1500), &hop1),
        EvalAction::Settling(_)
    ));

    // Flicker back to baseline cancels settling cleanly.
    assert_eq!(
        ev.evaluate(
            t0 + Duration::from_millis(2000),
            &tab(
                "T1",
                "https://accounts.example.com/challenge?flow=123",
                "Approve sign-in",
                "complete"
            )
        ),
        EvalAction::Continue
    );

    // Real 2FA approval -> hop1 -> hop2 -> settles on final dashboard.
    let start = t0 + Duration::from_millis(3000);
    assert!(matches!(ev.evaluate(start, &hop1), EvalAction::Settling(_)));

    let hop2 = tab(
        "T1",
        "https://dashboard.stripe.com/payments?session=tok_secret_999",
        "Payments — Stripe",
        "complete",
    );
    // Multi-hop change during debounce resets settle timer to let final destination settle.
    assert!(matches!(
        ev.evaluate(start + Duration::from_millis(1500), &hop2),
        EvalAction::Settling(_)
    ));

    // Once stable for settle_debounce, fires with sanitized host+path URLs (no query tokens!).
    let EvalAction::Fire(summary) = ev.evaluate(start + Duration::from_millis(3100), &hop2) else {
        panic!("expected Fire after debounce settled");
    };
    assert_eq!(
        summary,
        "URL changed from https://accounts.example.com/challenge to https://dashboard.stripe.com/payments"
    );
    assert!(!summary.contains("tok_secret_999"));
    assert!(!summary.contains("SECRET_OAUTH_CODE"));
}

#[test]
fn evaluator_title_change_and_popup_closed() {
    let base = Baseline {
        target_id: "T1".into(),
        url: "https://bank.example/3ds".into(),
        title: "Verify payment".into(),
        time_origin: Some("1000".into()),
    };
    let timings = WatchTimings {
        poll_interval: Duration::from_millis(100),
        settle_debounce: Duration::from_millis(100),
        max_settle_wait: Duration::from_millis(300),
    };
    let mut ev = WatchEvaluator::new(default_spec(None), base.clone(), timings);
    let t0 = Instant::now();

    // Title change while still loading does not fire yet.
    assert_eq!(
        ev.evaluate(
            t0,
            &tab("T1", "https://bank.example/3ds", "Loading...", "loading")
        ),
        EvalAction::Continue
    );

    // Settled title change on same URL triggers after debounce.
    let done = tab("T1", "https://bank.example/3ds", "Payment approved", "complete");
    assert!(matches!(ev.evaluate(t0 + Duration::from_millis(50), &done), EvalAction::Settling(_)));
    let EvalAction::Fire(summary) = ev.evaluate(t0 + Duration::from_millis(200), &done) else {
        panic!("expected Fire on settled title change");
    };
    assert!(
        summary.contains("page title changed from \"Verify payment\" to \"Payment approved\""),
        "{summary}"
    );

    // Watched popup tab closed also triggers cleanly after settle.
    let mut ev2 = WatchEvaluator::new(default_spec(None), base, timings);
    assert!(matches!(
        ev2.evaluate(t0, &PageProbeOutcome::TargetClosed),
        EvalAction::Settling(_)
    ));
    assert_eq!(
        ev2.evaluate(t0 + Duration::from_millis(150), &PageProbeOutcome::TargetClosed),
        EvalAction::Fire("watched tab/popup closed".into())
    );
}

#[test]
fn evaluator_explicit_predicates_and_semantics() {
    let base = Baseline {
        target_id: "T1".into(),
        url: "https://accounts.example.com/two-factor".into(),
        title: "2FA".into(),
        time_origin: Some("1000".into()),
    };
    let timings = WatchTimings {
        poll_interval: Duration::from_millis(10),
        settle_debounce: Duration::ZERO,
        max_settle_wait: Duration::from_millis(50),
    };
    let spec = WatchSpec {
        reason: Some("Finish login".into()),
        url_contains: Some("/DASHBOARD".into()),
        url_not_contains: Some("two-factor".into()),
        text_appears: Some("Welcome back".into()),
        text_gone: Some("Check your phone".into()),
        on_reload: None,
        timeout: Duration::from_secs(60),
        notify_on_timeout: false,
        tab_index: None,
        clear_waiting: None,
    };
    let mut ev = WatchEvaluator::new(spec, base, timings);
    let now = Instant::now();

    // Missing text_appears -> Continue.
    assert_eq!(
        ev.evaluate(
            now,
            &PageProbeOutcome::Tab(PageTabSnapshot {
                target_id: "T1".into(),
                url: "https://accounts.example.com/dashboard".into(),
                title: "Home".into(),
                ready_state: "complete".into(),
                time_origin: Some("1000".into()),
                text_appears_match: Some(false),
                text_gone_present: Some(false),
            })
        ),
        EvalAction::Continue
    );

    // text_gone still present -> Continue.
    assert_eq!(
        ev.evaluate(
            now,
            &PageProbeOutcome::Tab(PageTabSnapshot {
                target_id: "T1".into(),
                url: "https://accounts.example.com/dashboard".into(),
                title: "Home".into(),
                ready_state: "complete".into(),
                time_origin: Some("1000".into()),
                text_appears_match: Some(true),
                text_gone_present: Some(true),
            })
        ),
        EvalAction::Continue
    );

    // All predicates satisfied -> Fire!
    let EvalAction::Fire(summary) = ev.evaluate(
        now,
        &PageProbeOutcome::Tab(PageTabSnapshot {
            target_id: "T1".into(),
            url: "https://accounts.example.com/dashboard?token=SHOULD_NOT_LEAK".into(),
            title: "Home".into(),
            ready_state: "complete".into(),
            time_origin: Some("1000".into()),
            text_appears_match: Some(true),
            text_gone_present: Some(false),
        }),
    ) else {
        panic!("expected Fire when all explicit predicates match");
    };
    assert!(summary.contains("URL matched \"/DASHBOARD\""), "{summary}");
    assert!(summary.contains("URL no longer contains \"two-factor\""), "{summary}");
    assert!(summary.contains("page text appeared: \"Welcome back\""), "{summary}");
    assert!(summary.contains("page text disappeared: \"Check your phone\""), "{summary}");
    assert!(!summary.contains("SHOULD_NOT_LEAK"), "{summary}");
}

#[test]
fn url_sanitization_and_secret_redaction_never_leak_tokens_or_passwords() {
    assert_eq!(
        sanitize_url_for_notice(
            "https://user:pass@app.example.com/callback?code=abc123&state=xyz#access_token=secret"
        ),
        "https://app.example.com/callback"
    );
    // JWT path segment is redacted.
    assert_eq!(
        sanitize_url_for_notice(
            "https://auth.example.com/magic/eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjMifQ.sig123456"
        ),
        "https://auth.example.com/magic/[redacted]"
    );
    // Long hex token path segment is redacted; normal IDs stay intact.
    assert_eq!(
        sanitize_url_for_notice(
            "https://auth.example.com/verify/0123456789abcdef0123456789abcdef/done"
        ),
        "https://auth.example.com/verify/[redacted]/done"
    );
    assert_eq!(
        sanitize_url_for_notice("https://shop.example.com/orders/12345/receipt"),
        "https://shop.example.com/orders/12345/receipt"
    );

    // Imported passwords + TOTP seeds + WebAuthn private keys are redacted via secrets::redact.
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    secrets::remember(data, "op", ["SuperSecretPass99"]).unwrap();
    keys::add_totp(
        data,
        "op",
        TotpDraft {
            issuer: "GitHub".into(),
            account: "konrad".into(),
            secret: "JBSWY3DPEHPK3PXP".into(),
            digits: 6,
            period: 30,
            algorithm: TotpAlgorithm::Sha1,
        },
    )
    .unwrap();
    keys::upsert_passkey(
        data,
        "op",
        StoredPasskey {
            id: "cred1".into(),
            rp_id: "github.com".into(),
            user_handle: None,
            user_name: None,
            private_key: "PRIVATEKEYMATERIAL123456".into(),
            is_resident_key: true,
            sign_count: 1,
            created_at_ms: 1,
            last_used_at_ms: None,
        },
    )
    .unwrap();

    let notice = format_wake_notice(
        data,
        "op",
        "URL changed from https://a.test/SuperSecretPass99 to https://b.test/ok",
        Some("seed JBSWY3DPEHPK3PXP pk PRIVATEKEYMATERIAL123456"),
    );
    assert!(notice.starts_with("[From SwarmHub]"), "{notice}");
    assert!(!notice.contains("SuperSecretPass99"), "{notice}");
    assert!(!notice.contains("JBSWY3DPEHPK3PXP"), "{notice}");
    assert!(!notice.contains("PRIVATEKEYMATERIAL123456"), "{notice}");
    assert!(notice.contains(secrets::MASK), "{notice}");
}

#[tokio::test]
async fn watch_fires_once_clears_waiting_lock_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let boxes = Arc::new(Boxes::default());
    let _ = boxes.watch_timings.set(fast_timings());

    let current = Arc::new(Mutex::new(tab(
        "T1",
        "https://accounts.example.com/2fa",
        "Check phone",
        "complete",
    )));
    {
        let current = current.clone();
        let _ = boxes.page_probe.set(Arc::new(move |_, _| {
            Ok(current.lock().unwrap().clone())
        }));
    }
    let notices = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    {
        let notices = notices.clone();
        boxes.set_notify(Arc::new(move |bot, text| {
            notices.lock().unwrap().push((bot.to_string(), text.to_string()));
            true
        }));
    }

    assert!(!boxes.has_page_watch("watch-oneshot"));
    boxes.set_waiting_for_person(
        "watch-oneshot",
        WaitingForPerson {
            since_ms: 100,
            handback_seq: 0,
            reason: Some("phone 2FA".into()),
            tab_index: Some(0),
        },
    );

    let mut spec = default_spec(Some("phone 2FA — finish checkout"));
    spec.clear_waiting = Some((100, 0));
    let armed = boxes
        .arm_page_watch(dir.path(), "watch-oneshot", spec)
        .await
        .unwrap();
    assert_eq!(armed.target_id, "T1");
    assert_eq!(armed.baseline_url, "https://accounts.example.com/2fa");
    assert!(boxes.has_page_watch("watch-oneshot"));

    // Transition page as if Konrad approved on phone.
    *current.lock().unwrap() = tab(
        "T1",
        "https://app.example.com/checkout?token=hidden123",
        "Checkout",
        "complete",
    );

    // Wait for wake notice.
    let deadline = Instant::now() + Duration::from_secs(3);
    while notices.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "watcher never fired");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Strictly one-shot: another page transition must NOT fire a second notice.
    *current.lock().unwrap() = tab(
        "T1",
        "https://app.example.com/another-page",
        "Another",
        "complete",
    );
    tokio::time::sleep(Duration::from_millis(150)).await;

    let got = notices.lock().unwrap().clone();
    assert_eq!(got.len(), 1, "must fire at most once: {got:?}");
    assert_eq!(got[0].0, "watch-oneshot");
    assert!(got[0].1.contains("https://app.example.com/checkout"), "{got:?}");
    assert!(!got[0].1.contains("hidden123"), "{got:?}");
    assert!(got[0].1.contains("phone 2FA — finish checkout"), "{got:?}");
    assert!(!boxes.has_page_watch("watch-oneshot"));
    assert!(boxes.waiting_for_person("watch-oneshot").is_none());
}

#[tokio::test]
async fn watch_pauses_during_take_control_and_cancels_on_manual_handback() {
    let dir = tempfile::tempdir().unwrap();
    let bot = "watch-take-control";
    let key = crate::desktop::Screen::Box { bot: bot.into() }.key();
    let boxes = Arc::new(Boxes::default());
    let _ = boxes.watch_timings.set(fast_timings());

    let probe_count = Arc::new(AtomicUsize::new(0));
    let current = Arc::new(Mutex::new(tab(
        "T1",
        "https://accounts.example.com/2fa",
        "2FA",
        "complete",
    )));
    {
        let current = current.clone();
        let probe_count = probe_count.clone();
        let _ = boxes.page_probe.set(Arc::new(move |_, _| {
            probe_count.fetch_add(1, Ordering::SeqCst);
            Ok(current.lock().unwrap().clone())
        }));
    }
    let notices = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let notices = notices.clone();
        boxes.set_notify(Arc::new(move |_, text| {
            notices.lock().unwrap().push(text.to_string());
            true
        }));
    }

    boxes
        .arm_page_watch(dir.path(), bot, default_spec(Some("2FA")))
        .await
        .unwrap();

    // Person clicks Take Control.
    let held = crate::desktop::acquire(key.clone()).unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let probes_while_taken_start = probe_count.load(Ordering::SeqCst);

    // Page changes while person is actively using Take Control!
    *current.lock().unwrap() = tab(
        "T1",
        "https://app.example.com/done",
        "Done",
        "complete",
    );
    tokio::time::sleep(Duration::from_millis(160)).await;

    assert!(
        notices.lock().unwrap().is_empty(),
        "watcher MUST NOT wake bot while person holds Take Control"
    );
    assert_eq!(
        probe_count.load(Ordering::SeqCst),
        probes_while_taken_start,
        "watcher must not probe CDP during Take Control"
    );

    // Person clicks Hand back -> watcher cancels silently (Hand back already sends BOX_HANDBACK_NOTICE).
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(2);
    while boxes.has_page_watch(bot) {
        assert!(Instant::now() < deadline, "watcher did not cancel after manual handback");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        notices.lock().unwrap().is_empty(),
        "watcher must not send duplicate wake notice after manual handback"
    );
}

#[tokio::test]
async fn watch_timeout_silent_by_default_and_notifies_when_requested() {
    let dir = tempfile::tempdir().unwrap();
    let boxes = Arc::new(Boxes::default());
    let _ = boxes.watch_timings.set(fast_timings());
    let _ = boxes.page_probe.set(Arc::new(|_, _| {
        Ok(tab("T1", "https://accounts.example.com/2fa", "2FA", "complete"))
    }));
    let notices = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let notices = notices.clone();
        boxes.set_notify(Arc::new(move |_, text| {
            notices.lock().unwrap().push(text.to_string());
            true
        }));
    }

    // Silent timeout (notify_on_timeout: false) keeps waiting_for_person intact and sends no notice.
    boxes.set_waiting_for_person(
        "watch-timeout",
        WaitingForPerson {
            since_ms: 42,
            handback_seq: 0,
            reason: Some("phone".into()),
            tab_index: None,
        },
    );
    let mut silent_spec = default_spec(Some("phone"));
    silent_spec.timeout = Duration::from_millis(80);
    silent_spec.clear_waiting = Some((42, 0));
    boxes
        .arm_page_watch(dir.path(), "watch-timeout", silent_spec)
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while boxes.has_page_watch("watch-timeout") {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(notices.lock().unwrap().is_empty());
    assert!(
        boxes.waiting_for_person("watch-timeout").is_some(),
        "timeout must not silently clear waiting_for_person"
    );

    // Explicit notify_on_timeout: true sends a timeout notice.
    let mut notify_spec = default_spec(Some("Approve push"));
    notify_spec.timeout = Duration::from_millis(80);
    notify_spec.notify_on_timeout = true;
    boxes
        .arm_page_watch(dir.path(), "watch-timeout", notify_spec)
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while notices.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "expected timeout notice");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let got = notices.lock().unwrap().clone();
    assert_eq!(got.len(), 1);
    assert!(got[0].contains("timed out"), "{got:?}");
    assert!(got[0].contains("Approve push"), "{got:?}");
    assert!(!boxes.has_page_watch("watch-timeout"));
}

#[tokio::test]
async fn replacing_or_cancelling_watch_prevents_old_watch_from_firing() {
    let dir = tempfile::tempdir().unwrap();
    let boxes = Arc::new(Boxes::default());
    let _ = boxes.watch_timings.set(fast_timings());
    let current = Arc::new(Mutex::new(tab(
        "T1",
        "https://accounts.example.com/2fa",
        "2FA",
        "complete",
    )));
    {
        let current = current.clone();
        let _ = boxes.page_probe.set(Arc::new(move |_, _| {
            Ok(current.lock().unwrap().clone())
        }));
    }
    let notices = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let notices = notices.clone();
        boxes.set_notify(Arc::new(move |_, text| {
            notices.lock().unwrap().push(text.to_string());
            true
        }));
    }

    // Arm first watch (default URL change), then replace with explicit predicate that won't match.
    boxes
        .arm_page_watch(dir.path(), "watch-replace", default_spec(Some("old")))
        .await
        .unwrap();
    let mut replacement = default_spec(Some("new"));
    replacement.url_contains = Some("/never-matches".into());
    boxes
        .arm_page_watch(dir.path(), "watch-replace", replacement)
        .await
        .unwrap();

    *current.lock().unwrap() = tab(
        "T1",
        "https://app.example.com/other",
        "Other",
        "complete",
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        notices.lock().unwrap().is_empty(),
        "replaced watch must never fire"
    );

    // Explicit cancel removes active watch cleanly.
    assert!(boxes.cancel_page_watch("watch-replace"));
    assert!(!boxes.cancel_page_watch("watch-replace"));
    assert!(!boxes.has_page_watch("watch-replace"));
}

#[test]
fn evaluator_on_reload_default_multihop_suppress_and_explicit_override() {
    let base = Baseline {
        target_id: "T1".into(),
        url: "https://app.example.com/session?token=secret_1".into(),
        title: "Verify account".into(),
        time_origin: Some("1000.5".into()),
    };
    let timings = WatchTimings {
        poll_interval: Duration::from_millis(1500),
        settle_debounce: Duration::from_millis(1500),
        max_settle_wait: Duration::from_millis(4500),
    };
    let t0 = Instant::now();

    // (a) & (b): Default mode (on_reload: None) detects same-URL, same-title reload,
    // debounces multi-hop reloads while waiting for ready_state == "complete", and fires once.
    let mut ev_default = WatchEvaluator::new(default_spec(None), base.clone(), timings);
    assert!(ev_default.spec().watch_reload());
    assert_eq!(
        ev_default.evaluate(
            t0,
            &tab_with_origin(
                "T1",
                "https://app.example.com/session?token=secret_1",
                "Verify account",
                "complete",
                Some("1000.5"),
            )
        ),
        EvalAction::Continue
    );

    // First reload hop (still loading): enters Settling.
    let hop1 = tab_with_origin(
        "T1",
        "https://app.example.com/session?token=secret_1",
        "Verify account",
        "loading",
        Some("2000.0"),
    );
    assert!(matches!(
        ev_default.evaluate(t0 + Duration::from_millis(500), &hop1),
        EvalAction::Settling(_)
    ));

    // Second reload hop mid-debounce: resets settle window and keeps waiting while loading.
    let hop2_loading = tab_with_origin(
        "T1",
        "https://app.example.com/session?token=secret_1",
        "Verify account",
        "interactive",
        Some("3000.0"),
    );
    assert!(matches!(
        ev_default.evaluate(t0 + Duration::from_millis(1500), &hop2_loading),
        EvalAction::Settling(_)
    ));

    // Still loading at t0 + 2900ms: does not fire prematurely before ready_state == "complete".
    assert!(matches!(
        ev_default.evaluate(t0 + Duration::from_millis(2900), &hop2_loading),
        EvalAction::Settling(_)
    ));

    // Once settled and ready_state == "complete" for settle_debounce -> fires once with sanitized URL.
    let hop2_complete = tab_with_origin(
        "T1",
        "https://app.example.com/session?token=secret_1",
        "Verify account",
        "complete",
        Some("3000.0"),
    );
    let EvalAction::Fire(summary) =
        ev_default.evaluate(t0 + Duration::from_millis(3100), &hop2_complete)
    else {
        panic!("expected Fire after multi-hop reload settled");
    };
    assert_eq!(summary, "page reloaded on https://app.example.com/session");
    assert!(!summary.contains("secret_1"));

    // (c1): Explicit on_reload: false suppresses same-URL, same-title reload wakes.
    let mut no_reload_spec = default_spec(None);
    no_reload_spec.on_reload = Some(false);
    assert!(!no_reload_spec.watch_reload());
    let mut ev_suppressed = WatchEvaluator::new(no_reload_spec, base.clone(), timings);
    assert_eq!(
        ev_suppressed.evaluate(t0, &hop2_complete),
        EvalAction::Continue
    );

    // (c2): Explicit narrower filter with on_reload: None overrides default and suppresses reload.
    let mut explicit_spec = default_spec(None);
    explicit_spec.url_contains = Some("/dashboard".into());
    assert!(!explicit_spec.watch_reload());
    let mut ev_explicit_default = WatchEvaluator::new(explicit_spec, base.clone(), timings);
    assert_eq!(
        ev_explicit_default.evaluate(t0, &hop2_complete),
        EvalAction::Continue
    );

    // (d): Explicit on_reload: true works both standalone and alongside an explicit predicate.
    let mut explicit_reload = default_spec(None);
    explicit_reload.on_reload = Some(true);
    explicit_reload.url_contains = Some("/dashboard".into());
    assert!(explicit_reload.watch_reload());
    let mut ev_explicit_true = WatchEvaluator::new(
        explicit_reload,
        base,
        WatchTimings {
            poll_interval: Duration::from_millis(10),
            settle_debounce: Duration::ZERO,
            max_settle_wait: Duration::from_millis(50),
        },
    );
    let EvalAction::Fire(summary_explicit) = ev_explicit_true.evaluate(t0, &hop2_complete) else {
        panic!("expected Fire when on_reload is explicitly true");
    };
    assert_eq!(
        summary_explicit,
        "page reloaded on https://app.example.com/session"
    );
}
