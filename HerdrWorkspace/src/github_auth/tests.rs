use super::*;
use axum::{Json, Router, extract::RawForm, routing::post};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicUsize, Ordering},
};

/// A sign-in server that gives each answer once and counts the token requests.
async fn sign_in_server(answers: Vec<Value>) -> (GitHubApi, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let answers = Arc::new(Mutex::new(VecDeque::from(answers)));
    let counted = hits.clone();
    let app = Router::new()
        .route(
            "/login/device/code",
            post(|| async {
                Json(json!({"device_code": "device-secret", "user_code": "ABCD-1234", "expires_in": 900,
                    "verification_uri": "https://github.com/login/device", "interval": 5}))
            }),
        )
        .route(
            "/login/oauth/access_token",
            post(move |RawForm(form): RawForm| {
                counted.fetch_add(1, Ordering::SeqCst);
                let form = String::from_utf8_lossy(&form).into_owned();
                assert!(form.contains("client_id=Iv1.test") && !form.contains("client_secret"), "{form}");
                let answer = answers.lock().unwrap().pop_front().expect("one more request than planned");
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    Json(answer)
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (GitHubApi::for_test(&origin), hits)
}

fn seeded(expires_at_ms: i64) -> (tempfile::TempDir, History, Vault) {
    let dir = tempfile::tempdir().unwrap();
    let history = History::open_at(&dir.path().join("workspace")).unwrap();
    let vault = Vault::fixture();
    history
        .db()
        .unwrap()
        .execute(
            "INSERT INTO github_accounts(id,github_user_id,login,auth_kind,vault_token_key,created_ms,updated_ms)
             VALUES('acc',7,'octo-example','app','k',1,1)",
            [],
        )
        .unwrap();
    let bundle = TokenBundle {
        kind: AuthKind::App,
        client_id: Some("Iv1.test".into()),
        access_token: "old-access".into(),
        refresh_token: Some("old-refresh".into()),
        expires_at_ms: Some(expires_at_ms),
        refresh_expires_at_ms: None,
    };
    save_bundle(&history, &vault, "acc", &bundle).unwrap();
    (dir, history, vault)
}

fn status(history: &History) -> String {
    history.db().unwrap().query_row("SELECT status FROM github_accounts WHERE id='acc'", [], |r| r.get(0)).unwrap()
}

#[test]
fn only_fine_grained_tokens_are_accepted_and_refusals_never_repeat_them() {
    assert_eq!(fine_grained_token("  github_pat_canary1 "), Ok("github_pat_canary1"));
    for bad in ["ghp_canary", "gho_canary", "canary", "github_pat_", "github_pat_can ary", ""] {
        let why = fine_grained_token(bad).unwrap_err();
        assert!(why.contains("fine-grained") && !why.contains("canary"), "{why}");
    }
}

#[tokio::test]
async fn device_polling_handles_every_github_answer() {
    for (answer, state, failed) in [
        (json!({"error": "authorization_pending"}), AttemptState::Pending, false),
        (json!({"error": "expired_token"}), AttemptState::Expired, false),
        (json!({"error": "access_denied"}), AttemptState::Denied, false),
        (json!({"error": "device_flow_disabled"}), AttemptState::Failed, true),
        (json!({"error": "incorrect_client_credentials"}), AttemptState::Failed, true),
        (json!({"token_type": "bearer"}), AttemptState::Failed, true),
    ] {
        let (api, hits) = sign_in_server(vec![answer.clone()]).await;
        let store = PendingStore::default();
        let started = store.start(&api, "Iv1.test", String::new()).await.unwrap();
        assert!(!serde_json::to_string(&started).unwrap().contains("device-secret"));
        assert!(store.turn(&started.attempt_id, now()).unwrap().is_none(), "not before the first interval");
        store.make_due(&started.attempt_id);
        let turn = store.turn(&started.attempt_id, now()).unwrap().unwrap();
        assert!(store.turn(&started.attempt_id, now() + 60_000).unwrap().is_none(), "one caller at a time");
        assert!(matches!(store.poll(&api, &turn).await.unwrap(), Polled::Waiting));
        let view = store.view(&started.attempt_id, now()).unwrap().unwrap();
        assert_eq!((view.state, view.error.is_some()), (state, failed), "{answer}");
        assert!(store.turn(&started.attempt_id, now()).unwrap().is_none(), "waits for the next interval");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn slow_down_lengthens_the_interval_and_a_sign_in_gives_a_bundle() {
    let (api, _) = sign_in_server(vec![
        json!({"error": "slow_down", "interval": 12}),
        json!({"access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 28_800,
            "refresh_token_expires_in": 15_897_600}),
    ])
    .await;
    let store = PendingStore::default();
    let id = store.start(&api, "Iv1.test", "Work".into()).await.unwrap().attempt_id;
    store.make_due(&id);
    let turn = store.turn(&id, now()).unwrap().unwrap();
    store.poll(&api, &turn).await.unwrap();
    assert_eq!(store.view(&id, now()).unwrap().unwrap().interval_ms, 12_000);
    store.make_due(&id);
    let turn = store.turn(&id, now()).unwrap().unwrap();
    let Polled::SignedIn(bundle) = store.poll(&api, &turn).await.unwrap() else { panic!("signed in") };
    assert!(bundle.usable(now()) && bundle.refresh_token.is_some() && bundle.refresh_expires_at_ms.is_some());
    assert!(store.wanted(&turn).unwrap());
    assert!(store.cancel(&id).unwrap() && !store.wanted(&turn).unwrap());
    assert!(!store.cancel(&id).unwrap());
}

#[test]
fn pending_attempts_are_bounded_and_expire() {
    let store = PendingStore::default();
    let code = || DeviceCode {
        device_code: "d".into(),
        user_code: "u".into(),
        verification_uri: "https://github.com/login/device".into(),
        expires_in: 86_400,
        interval: None,
    };
    let first = store.add(code(), "Iv1.test", String::new(), 0).unwrap();
    assert_eq!((first.expires_at_ms, first.interval_ms), (MAX_ATTEMPT_MS, 5_000));
    for _ in 0..MAX_PENDING_ATTEMPTS {
        store.add(code(), "Iv1.test", String::new(), 0).unwrap();
    }
    assert_eq!(store.0.lock().unwrap().len(), MAX_PENDING_ATTEMPTS);
    assert!(store.view(&first.attempt_id, 0).unwrap().is_none());
    let last = store.add(code(), "Iv1.test", String::new(), 0).unwrap().attempt_id;
    assert!(store.turn(&last, MAX_ATTEMPT_MS).unwrap().is_none());
    assert_eq!(store.view(&last, MAX_ATTEMPT_MS).unwrap().unwrap().state, AttemptState::Expired);
}

#[tokio::test]
async fn simultaneous_refreshes_make_one_request_and_save_the_new_pair() {
    let (api, hits) = sign_in_server(vec![
        json!({"access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 28_800}),
    ])
    .await;
    let (_dir, history, vault) = seeded(now());
    let (one, two) = tokio::join!(
        access_token(&history, &vault, &api, "acc"),
        access_token(&history, &vault, &api, "acc")
    );
    assert_eq!((one.unwrap(), two.unwrap()), ("new-access".to_owned(), "new-access".to_owned()));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let saved = read_bundle(&history, &vault, "acc").unwrap().unwrap();
    assert_eq!(saved.refresh_token.as_deref(), Some("new-refresh"));
    assert_eq!(status(&history), "connected");
}

#[tokio::test]
async fn a_spent_refresh_token_needs_the_person() {
    let (api, _) = sign_in_server(vec![json!({"error": "bad_refresh_token"})]).await;
    let (_dir, history, vault) = seeded(now());
    assert_eq!(access_token(&history, &vault, &api, "acc").await, Err(AuthError::NeedsReconnect));
    assert_eq!(status(&history), "needs_reconnect");
}

#[tokio::test]
async fn a_refused_token_needs_the_person_only_while_it_is_the_current_one() {
    let (_dir, history, vault) = seeded(now() + 86_400_000);
    assert!(matches!(refused(&history, &vault, "acc", "replaced-meanwhile"), AuthError::GitHub(_)));
    assert_eq!(status(&history), "connected");
    assert_eq!(refused(&history, &vault, "acc", "old-access"), AuthError::NeedsReconnect);
    assert_eq!(status(&history), "needs_reconnect");
}

#[test]
fn the_built_in_app_is_used_unless_another_is_configured() {
    assert_eq!(client_id_from(None).as_deref(), Some("Iv23licBOrILrgBWbJSC"));
    assert_eq!(client_id_from(Some(" Iv1.other ")).as_deref(), Some("Iv1.other"));
    for off in ["", " ", "not an id"] {
        assert_eq!(client_id_from(Some(off)), None, "{off:?}");
    }
    let page = |slug: &str| Some(format!("https://github.com/apps/{slug}/installations/new"));
    assert_eq!(install_url_from(Some(APP_CLIENT_ID), None), page("swarmhub-workspace"));
    assert_eq!(install_url_from(Some("Iv1.other"), Some("other-app")), page("other-app"));
    // Another App without its name, or no App at all, never leads to the built-in one.
    assert_eq!(install_url_from(Some("Iv1.other"), None), None);
    assert_eq!(install_url_from(None, None), None);
    assert_eq!(install_url_from(Some(APP_CLIENT_ID), Some("")), None);
}

#[tokio::test]
async fn a_refresh_never_brings_back_a_removed_account() {
    for answer in [
        json!({"access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 28_800}),
        json!({"error": "bad_refresh_token"}),
    ] {
        let (api, hits) = sign_in_server(vec![answer]).await;
        let (_dir, history, vault) = seeded(now());
        let (got, ()) = tokio::join!(access_token(&history, &vault, &api, "acc"), async {
            while hits.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            assert!(vault.remove_connector(&history, &vault_token_key("acc")).is_ok());
            history.db().unwrap().execute("DELETE FROM github_accounts", []).unwrap();
        });
        assert_eq!(got, Err(AuthError::NeedsReconnect));
        assert!(matches!(read_bundle(&history, &vault, "acc"), Ok(None)));
    }
}

#[tokio::test]
async fn a_refresh_keeps_a_newer_sign_in() {
    for answer in [
        json!({"access_token": "late-access", "refresh_token": "late-refresh", "expires_in": 28_800}),
        json!({"error": "bad_refresh_token"}),
    ] {
        let (api, hits) = sign_in_server(vec![answer]).await;
        let (_dir, history, vault) = seeded(now());
        let (got, ()) = tokio::join!(access_token(&history, &vault, &api, "acc"), async {
            while hits.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let newer = TokenBundle {
                kind: AuthKind::App,
                client_id: Some("Iv1.test".into()),
                access_token: "newer-access".into(),
                refresh_token: Some("newer-refresh".into()),
                expires_at_ms: Some(now() + 28_800_000),
                refresh_expires_at_ms: None,
            };
            assert!(save_bundle(&history, &vault, "acc", &newer).is_ok());
        });
        assert_eq!(got.as_deref(), Ok("newer-access"));
        let Ok(Some(saved)) = read_bundle(&history, &vault, "acc") else { panic!("still saved") };
        assert_eq!(saved.refresh_token.as_deref(), Some("newer-refresh"));
        assert_eq!(status(&history), "connected");
    }
}
