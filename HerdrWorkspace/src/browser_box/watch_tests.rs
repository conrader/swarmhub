use super::*;
use crate::browser_box::{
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
        on_dom_change: None,
        clear_waiting: None,
        timeout: Duration::from_secs(60),
        notify_on_timeout: false,
        tab_index: None,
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
    tab_full(target_id, url, title, ready_state, time_origin, None, None)
}

fn tab_full(
    target_id: &str,
    url: &str,
    title: &str,
    ready_state: &str,
    time_origin: Option<&str>,
    content_hash: Option<&str>,
    iframe_sig: Option<&str>,
) -> PageProbeOutcome {
    PageProbeOutcome::Tab(PageTabSnapshot {
        target_id: target_id.into(),
        url: url.into(),
        title: title.into(),
        ready_state: ready_state.into(),
        time_origin: time_origin.map(str::to_string),
        text_appears_match: None,
        text_gone_present: None,
        content_hash: content_hash.map(str::to_string),
        iframe_sig: iframe_sig.map(str::to_string),
    })
}

#[test]
fn evaluator_default_url_change_debounce_multihop_and_blank_guard() {
    let base = Baseline {
        target_id: "T1".into(),
        url: "https://accounts.example.com/challenge?flow=123#step1".into(),
        title: "Approve sign-in".into(),
        time_origin: Some("1000".into()),
        content_hash: None,
        iframe_sig: None,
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
    let EvalAction::Fire { summary, positive_transition } = ev.evaluate(start + Duration::from_millis(3100), &hop2) else {
        panic!("expected Fire after debounce settled");
    };
    assert!(positive_transition);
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
        content_hash: None,
        iframe_sig: None,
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
    let EvalAction::Fire { summary, positive_transition } = ev.evaluate(t0 + Duration::from_millis(200), &done) else {
        panic!("expected Fire on settled title change");
    };
    assert!(positive_transition);
    assert!(
        summary.contains("page title changed from \"Verify payment\" to \"Payment approved\""),
        "{summary}"
    );

    // Watched popup tab closed also triggers cleanly after settle, with positive_transition=false.
    let mut ev2 = WatchEvaluator::new(default_spec(None), base, timings);
    assert!(matches!(
        ev2.evaluate(t0, &PageProbeOutcome::TargetClosed),
        EvalAction::Settling(_)
    ));
    assert_eq!(
        ev2.evaluate(t0 + Duration::from_millis(150), &PageProbeOutcome::TargetClosed),
        EvalAction::Fire {
            summary: "watched tab/popup closed".into(),
            positive_transition: false,
        }
    );
}

#[test]
fn evaluator_explicit_predicates_and_semantics() {
    let base = Baseline {
        target_id: "T1".into(),
        url: "https://accounts.example.com/two-factor".into(),
        title: "2FA".into(),
        time_origin: Some("1000".into()),
        content_hash: None,
        iframe_sig: None,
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
        on_dom_change: None,
        clear_waiting: None,
        timeout: Duration::from_secs(60),
        notify_on_timeout: false,
        tab_index: None,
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
                content_hash: None,
                iframe_sig: None,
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
                content_hash: None,
                iframe_sig: None,
            })
        ),
        EvalAction::Continue
    );

    // All predicates satisfied -> Fire!
    let EvalAction::Fire { summary, positive_transition } = ev.evaluate(
        now,
        &PageProbeOutcome::Tab(PageTabSnapshot {
            target_id: "T1".into(),
            url: "https://accounts.example.com/dashboard?token=SHOULD_NOT_LEAK".into(),
            title: "Home".into(),
            ready_state: "complete".into(),
            time_origin: Some("1000".into()),
            text_appears_match: Some(true),
            text_gone_present: Some(false),
            content_hash: None,
            iframe_sig: None,
        }),
    ) else {
        panic!("expected Fire when all explicit predicates match");
    };
    assert!(positive_transition);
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

    let gh_tok = format!("{}{}", "gh", "p_1234567890abcdef1234567890abcdef1234");
    let notice = format_wake_notice(
        data,
        "op",
        "URL changed from https://a.test/SuperSecretPass99 to https://b.test/ok",
        Some(&format!(
            "seed JBSWY3DPEHPK3PXP pk PRIVATEKEYMATERIAL123456 tok {gh_tok}"
        )),
        true,
    );
    assert!(notice.starts_with("[From SwarmHub]"), "{notice}");
    assert!(!notice.contains("SuperSecretPass99"), "{notice}");
    assert!(!notice.contains("JBSWY3DPEHPK3PXP"), "{notice}");
    assert!(!notice.contains("PRIVATEKEYMATERIAL123456"), "{notice}");
    assert!(!notice.contains(&gh_tok), "{notice}");
    assert!(notice.contains("waiting-for-person hold has been released"), "{notice}");
    assert!(notice.contains("browser_snapshot"), "{notice}");
    assert!(notice.contains(secrets::MASK), "{notice}");

    let held_notice = format_wake_notice(
        data,
        "op",
        "watched tab/popup closed",
        Some("Approve 3DS"),
        false,
    );
    assert!(held_notice.contains("was NOT released"), "{held_notice}");
}

#[tokio::test]
async fn watch_fires_once_and_cleans_up() {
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
    let spec = default_spec(Some("phone 2FA — finish checkout"));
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
    use crate::browser_box::{WaitingForPerson, cleanup, lifecycle_tests};
    lifecycle_tests::fake_cleanup_db(dir.path());
    cleanup::begin(dir.path(), "watch-timeout", "fixture", false, false).unwrap();
    cleanup::started(dir.path(), "watch-timeout").unwrap();
    cleanup::hold(dir.path(), "watch-timeout", &WaitingForPerson {
        since_ms: 42,
        handback_seq: 0,
        reason: Some("phone".into()),
        tab_index: None,
        door_digest: vec![0; 32],
    }).unwrap();
    let mut silent_spec = default_spec(Some("phone"));
    silent_spec.timeout = Duration::from_millis(80);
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
        cleanup::handoff(dir.path(), "watch-timeout").unwrap().is_some(),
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
        content_hash: None,
        iframe_sig: None,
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
    let EvalAction::Fire { summary, positive_transition } =
        ev_default.evaluate(t0 + Duration::from_millis(3100), &hop2_complete)
    else {
        panic!("expected Fire after multi-hop reload settled");
    };
    assert!(positive_transition);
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
    let EvalAction::Fire { summary: summary_explicit, positive_transition } =
        ev_explicit_true.evaluate(t0, &hop2_complete)
    else {
        panic!("expected Fire when on_reload is explicitly true");
    };
    assert!(positive_transition);
    assert_eq!(
        summary_explicit,
        "page reloaded on https://app.example.com/session"
    );
}

#[tokio::test]
async fn positive_spa_and_iframe_transitions_release_scoped_waiting_hold() {
    use crate::browser_box::{WaitingForPerson, cleanup, lifecycle_tests};

    for (bot, case_name, next_hash, next_iframe, expected_substr) in [
        (
            "watch-spa-release",
            "spa_content_hash",
            Some("fedcba9876543210"),
            Some("1:https://3ds.bank.example/challenge"),
            "page content changed",
        ),
        (
            "watch-iframe-release",
            "iframe_sig",
            Some("0123456789abcdef"),
            Some("0:"),
            "embedded verification frame changed",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        lifecycle_tests::fake_cleanup_db(dir.path());
        cleanup::begin(dir.path(), bot, "fixture", false, false).unwrap();
        cleanup::started(dir.path(), bot).unwrap();
        let wait = WaitingForPerson {
            since_ms: crate::history::now(),
            handback_seq: crate::desktop::handback_seq(
                &crate::desktop::Screen::Box { bot: bot.into() }.key(),
            ),
            reason: Some("Approve 3DS on phone — finish payment".into()),
            tab_index: Some(0),
            door_digest: vec![7; 32],
        };
        cleanup::hold(dir.path(), bot, &wait).unwrap();

        let boxes = Arc::new(Boxes::default());
        let _ = boxes.watch_timings.set(fast_timings());
        boxes.set_asked(Arc::new(|_, _| ("Operator".into(), false)));

        let current = Arc::new(Mutex::new(tab_full(
            "T1",
            "https://checkout.example.com/pay",
            "Checkout",
            "complete",
            Some("1000"),
            Some("0123456789abcdef"),
            Some("1:https://3ds.bank.example/challenge"),
        )));
        {
            let current = current.clone();
            let _ = boxes
                .page_probe
                .set(Arc::new(move |_, _| Ok(current.lock().unwrap().clone())));
        }
        let notices = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let notices = notices.clone();
            boxes.set_notify(Arc::new(move |_, text| {
                notices.lock().unwrap().push(text.to_string());
                true
            }));
        }

        let mut spec = default_spec(Some("Approve 3DS on phone — finish payment"));
        spec.clear_waiting = Some(wait.clone());
        let armed = boxes.arm_page_watch(dir.path(), bot, spec).await.unwrap();
        assert!(armed.on_dom_change, "{case_name}");

        // Same-URL SPA or iframe transition settles and releases the matching WaitingForPerson hold!
        *current.lock().unwrap() = tab_full(
            "T1",
            "https://checkout.example.com/pay",
            "Checkout",
            "complete",
            Some("1000"),
            next_hash,
            next_iframe,
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        while notices.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "{case_name}: watcher never fired");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            cleanup::handoff(dir.path(), bot).unwrap().is_none(),
            "{case_name}: positive transition must release matching WaitingForPerson hold"
        );
        let wake = notices.lock().unwrap().remove(0);
        assert!(wake.contains(expected_substr), "{case_name}: {wake}");
        assert!(
            wake.contains("waiting-for-person hold has been released"),
            "{case_name}: {wake}"
        );
        assert!(wake.contains("browser_snapshot"), "{case_name}: {wake}");
        assert!(
            wake.contains("without waiting for the person to reply"),
            "{case_name}: {wake}"
        );
    }
}

#[tokio::test]
async fn target_closed_and_about_blank_never_release_waiting_hold() {
    use crate::browser_box::{WaitingForPerson, cleanup, lifecycle_tests};

    let dir = tempfile::tempdir().unwrap();
    let bot = "watch-no-release-closed";
    lifecycle_tests::fake_cleanup_db(dir.path());
    cleanup::begin(dir.path(), bot, "fixture", false, false).unwrap();
    cleanup::started(dir.path(), bot).unwrap();
    let wait = WaitingForPerson {
        since_ms: crate::history::now(),
        handback_seq: crate::desktop::handback_seq(
            &crate::desktop::Screen::Box { bot: bot.into() }.key(),
        ),
        reason: Some("Approve bank prompt".into()),
        tab_index: Some(0),
        door_digest: vec![3; 32],
    };
    cleanup::hold(dir.path(), bot, &wait).unwrap();

    let boxes = Arc::new(Boxes::default());
    let _ = boxes.watch_timings.set(fast_timings());
    boxes.set_asked(Arc::new(|_, _| ("Operator".into(), false)));

    let current = Arc::new(Mutex::new(tab(
        "T1",
        "https://bank.example/2fa",
        "Approve",
        "complete",
    )));
    {
        let current = current.clone();
        let _ = boxes
            .page_probe
            .set(Arc::new(move |_, _| Ok(current.lock().unwrap().clone())));
    }
    let notices = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let notices = notices.clone();
        boxes.set_notify(Arc::new(move |_, text| {
            notices.lock().unwrap().push(text.to_string());
            true
        }));
    }

    let mut spec = default_spec(Some("Approve bank prompt"));
    spec.clear_waiting = Some(wait.clone());
    boxes.arm_page_watch(dir.path(), bot, spec).await.unwrap();

    // Transient about:blank must neither wake nor release the hold.
    *current.lock().unwrap() = tab("T1", "about:blank", "", "complete");
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(notices.lock().unwrap().is_empty());
    assert_eq!(cleanup::handoff(dir.path(), bot).unwrap(), Some(wait.clone()));

    // TargetClosed (e.g. Chrome crash or popup close) wakes with hold-retained notice and NEVER releases hold.
    *current.lock().unwrap() = PageProbeOutcome::TargetClosed;
    let deadline = Instant::now() + Duration::from_secs(3);
    while notices.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "expected TargetClosed wake");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        cleanup::handoff(dir.path(), bot).unwrap(),
        Some(wait),
        "TargetClosed must NEVER release WaitingForPerson hold"
    );
    let wake = notices.lock().unwrap().remove(0);
    assert!(wake.contains("watched tab/popup closed"), "{wake}");
    assert!(wake.contains("was NOT released"), "{wake}");
}

#[tokio::test]
async fn human_reply_cancels_active_watch_silently_without_duplicate_wake() {
    use crate::browser_box::{WaitingForPerson, cleanup, lifecycle_tests};
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().unwrap();
    let bot = "watch-human-reply";
    lifecycle_tests::fake_cleanup_db(dir.path());
    cleanup::begin(dir.path(), bot, "fixture", false, false).unwrap();
    cleanup::started(dir.path(), bot).unwrap();
    let wait = WaitingForPerson {
        since_ms: crate::history::now(),
        handback_seq: 0,
        reason: Some("Phone 2FA".into()),
        tab_index: None,
        door_digest: vec![5; 32],
    };
    cleanup::hold(dir.path(), bot, &wait).unwrap();

    let boxes = Arc::new(Boxes::default());
    let _ = boxes.watch_timings.set(fast_timings());
    let human_replied = Arc::new(AtomicBool::new(false));
    {
        let human_replied = human_replied.clone();
        boxes.set_asked(Arc::new(move |_, _| {
            ("Operator".into(), human_replied.load(Ordering::SeqCst))
        }));
    }

    let current = Arc::new(Mutex::new(tab(
        "T1",
        "https://accounts.example.com/2fa",
        "2FA",
        "complete",
    )));
    {
        let current = current.clone();
        let _ = boxes
            .page_probe
            .set(Arc::new(move |_, _| Ok(current.lock().unwrap().clone())));
    }
    let notices = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let notices = notices.clone();
        boxes.set_notify(Arc::new(move |_, text| {
            notices.lock().unwrap().push(text.to_string());
            true
        }));
    }

    let mut spec = default_spec(Some("Phone 2FA"));
    spec.clear_waiting = Some(wait);
    boxes.arm_page_watch(dir.path(), bot, spec).await.unwrap();
    assert!(boxes.has_page_watch(bot));

    // Human replies AND page changes simultaneously -> watch cancels silently with zero duplicate wake!
    human_replied.store(true, Ordering::SeqCst);
    *current.lock().unwrap() = tab(
        "T1",
        "https://accounts.example.com/dashboard",
        "Dashboard",
        "complete",
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    while boxes.has_page_watch(bot) {
        assert!(Instant::now() < deadline, "watch did not cancel on human reply");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        notices.lock().unwrap().is_empty(),
        "human reply must suppress duplicate page-change wake"
    );
}

#[test]
fn evaluator_on_dom_change_default_and_explicit_override() {
    let base = Baseline {
        target_id: "T1".into(),
        url: "https://app.example.com/2fa".into(),
        title: "Verify".into(),
        time_origin: Some("1000".into()),
        content_hash: Some("1111111111111111".into()),
        iframe_sig: Some("1:https://auth.example/frame".into()),
    };
    let instant_timings = WatchTimings {
        poll_interval: Duration::from_millis(10),
        settle_debounce: Duration::ZERO,
        max_settle_wait: Duration::from_millis(50),
    };
    let t0 = Instant::now();
    let changed = tab_full(
        "T1",
        "https://app.example.com/2fa",
        "Verify",
        "complete",
        Some("1000"),
        Some("2222222222222222"),
        Some("1:https://auth.example/frame"),
    );

    // Default (no explicit predicates): on_dom_change defaults to true.
    let spec_default = default_spec(None);
    assert!(spec_default.watch_dom_change());
    assert!(spec_default.probe_query(None).include_content_hash);
    let mut ev_default = WatchEvaluator::new(spec_default, base.clone(), instant_timings);
    assert!(matches!(
        ev_default.evaluate(t0, &changed),
        EvalAction::Fire { positive_transition: true, .. }
    ));

    // Explicit on_dom_change: false suppresses DOM hash wakes.
    let mut spec_off = default_spec(None);
    spec_off.on_dom_change = Some(false);
    assert!(!spec_off.watch_dom_change());
    assert!(!spec_off.probe_query(None).include_content_hash);
    let mut ev_off = WatchEvaluator::new(spec_off, base.clone(), instant_timings);
    assert_eq!(ev_off.evaluate(t0, &changed), EvalAction::Continue);

    // Explicit URL/text predicate sets on_dom_change default to false unless explicitly enabled.
    let mut spec_pred = default_spec(None);
    spec_pred.url_contains = Some("/done".into());
    assert!(!spec_pred.watch_dom_change());
    let mut ev_pred = WatchEvaluator::new(spec_pred, base, instant_timings);
    assert_eq!(ev_pred.evaluate(t0, &changed), EvalAction::Continue);
}

#[tokio::test]
async fn cancel_page_watch_at_ignores_pre_arm_and_cancels_at_or_after_arm() {
    use crate::browser_box::{WaitingForPerson, cleanup, lifecycle_tests};

    let dir = tempfile::tempdir().unwrap();
    let bot = "watch-cancel-at";
    lifecycle_tests::fake_cleanup_db(dir.path());
    cleanup::begin(dir.path(), bot, "fixture", false, false).unwrap();
    cleanup::started(dir.path(), bot).unwrap();

    let armed_at: i64 = 1_700_000_000_000;
    let wait = WaitingForPerson {
        since_ms: armed_at,
        handback_seq: 0,
        reason: Some("Phone 2FA".into()),
        tab_index: None,
        door_digest: vec![9; 32],
    };
    cleanup::hold(dir.path(), bot, &wait).unwrap();

    let boxes = Arc::new(Boxes::default());
    let _ = boxes.watch_timings.set(fast_timings());
    boxes.set_asked(Arc::new(|_, _| ("Operator".into(), false)));
    let _ = boxes.page_probe.set(Arc::new(|_, _| {
        Ok(tab(
            "T1",
            "https://accounts.example.com/2fa",
            "2FA",
            "complete",
        ))
    }));

    let mut spec = default_spec(Some("Phone 2FA"));
    spec.clear_waiting = Some(wait.clone());
    boxes.arm_page_watch(dir.path(), bot, spec.clone()).await.unwrap();
    assert!(boxes.has_page_watch(bot));
    assert!(boxes.has_page_watch_since(bot, armed_at));
    assert!(boxes.has_page_watch_since(bot, armed_at - 1));
    assert!(!boxes.has_page_watch_since(bot, armed_at + 1));

    // A delayed pre-handoff message (created before the watch was armed) MUST NOT cancel it.
    assert!(!boxes.cancel_page_watch_at(bot, armed_at - 1));
    assert!(!boxes.cancel_page_watch_at(bot, armed_at - 5_000));
    assert!(boxes.has_page_watch(bot));

    // A message created at the exact arm timestamp cancels it (matching `person_wrote_at` / `asked`).
    assert!(boxes.cancel_page_watch_at(bot, armed_at));
    assert!(!boxes.has_page_watch(bot));
    assert!(!boxes.cancel_page_watch_at(bot, armed_at + 1));

    // Re-arm and verify a post-arm message timestamp cancels it cleanly.
    boxes.arm_page_watch(dir.path(), bot, spec).await.unwrap();
    assert!(boxes.has_page_watch(bot));
    assert!(boxes.cancel_page_watch_at(bot, armed_at + 42));
    assert!(!boxes.has_page_watch(bot));
}

#[tokio::test]
async fn arm_page_watch_for_handoff_refuses_to_clobber_newer_handoff_or_watch() {
    use crate::browser_box::{WaitingForPerson, cleanup, lifecycle_tests};

    let dir = tempfile::tempdir().unwrap();
    let bot = "watch-no-clobber";
    lifecycle_tests::fake_cleanup_db(dir.path());
    cleanup::begin(dir.path(), bot, "fixture", false, false).unwrap();
    cleanup::started(dir.path(), bot).unwrap();

    let wait_old = WaitingForPerson {
        since_ms: 1_700_000_000_000,
        handback_seq: 0,
        reason: Some("Old 2FA".into()),
        tab_index: None,
        door_digest: vec![1; 32],
    };
    let wait_new = WaitingForPerson {
        since_ms: 1_700_000_005_000,
        handback_seq: 0,
        reason: Some("New 2FA".into()),
        tab_index: None,
        door_digest: vec![1; 32],
    };
    cleanup::hold(dir.path(), bot, &wait_old).unwrap();

    let boxes = Arc::new(Boxes::default());
    let _ = boxes.watch_timings.set(fast_timings());
    boxes.set_asked(Arc::new(|_, _| ("Operator".into(), false)));

    let supersede_mid_probe = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let flag = supersede_mid_probe.clone();
        let data = dir.path().to_path_buf();
        let wait_new_clone = wait_new.clone();
        let _ = boxes.page_probe.set(Arc::new(move |_, _| {
            if flag.swap(false, Ordering::SeqCst) {
                cleanup::hold(&data, bot, &wait_new_clone).unwrap();
            }
            Ok(tab("T1", "https://bank.example/2fa", "2FA", "complete"))
        }));
    }

    // 1. Mid-probe handoff replacement: stale handoff must return Ok(None) and arm nothing.
    supersede_mid_probe.store(true, Ordering::SeqCst);
    let mut old_spec = default_spec(Some("Old 2FA"));
    old_spec.clear_waiting = Some(wait_old.clone());
    let res = boxes
        .arm_page_watch_for_handoff(dir.path(), bot, &wait_old, old_spec.clone())
        .await
        .unwrap();
    assert!(res.is_none(), "superseded handoff must not arm a watch");
    assert!(!boxes.has_page_watch(bot));
    assert_eq!(cleanup::handoff(dir.path(), bot).unwrap(), Some(wait_new.clone()));

    // 2. Arm the newer handoff's watch cleanly, then prove old handoff cannot clobber it.
    let mut new_spec = default_spec(Some("New 2FA"));
    new_spec.clear_waiting = Some(wait_new.clone());
    let armed_new = boxes
        .arm_page_watch_for_handoff(dir.path(), bot, &wait_new, new_spec)
        .await
        .unwrap();
    assert!(armed_new.is_some());
    assert!(boxes.has_page_watch_since(bot, wait_new.since_ms));

    let stale_retry = boxes
        .arm_page_watch_for_handoff(dir.path(), bot, &wait_old, old_spec)
        .await
        .unwrap();
    assert!(stale_retry.is_none());
    assert!(boxes.has_page_watch_since(bot, wait_new.since_ms));

    // 3. Even if the same handoff is still stored, an already-armed watch at >= since_ms is preserved.
    let mut dup_spec = default_spec(Some("New 2FA"));
    dup_spec.clear_waiting = Some(wait_new.clone());
    let dup = boxes
        .arm_page_watch_for_handoff(dir.path(), bot, &wait_new, dup_spec)
        .await
        .unwrap();
    assert!(dup.is_none());
    assert!(boxes.has_page_watch_since(bot, wait_new.since_ms));
}
