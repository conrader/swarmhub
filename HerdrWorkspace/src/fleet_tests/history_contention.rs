use super::{
    current_turn_files::{BOUNDARY, multipart},
    job_delivery::{AUTH, FakeCore, ORIGIN, TestApi, session, terminal, workspace},
};
use crate::{DIRECT_SEND_HEADER, DIRECT_SEND_VERSION, Workspace, bots::testing, history};
use axum::http::{StatusCode, header};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{sleep, timeout};

const DIRECT: &str = "/api/history/core/t1/1";
const MESSAGE: &str = "/api/agents/t1/1/messages";
const TEXT: &str = "Message during contention";

fn fixture() -> (tempfile::TempDir, Workspace, FakeCore, TestApi) {
    let (root, history) = testing::journal(&["Jarvis"]);
    let w = workspace(root.path(), history);
    let core = FakeCore::start(&w.core.0);
    core.agents(vec![session(&w.history, "jarvis-id", "t1", 1, "idle")]);
    let api = TestApi::start(root.path(), &w);
    (root, w, core, api)
}

async fn get(api: &TestApi, path: &str) -> reqwest::Response {
    api.client
        .get(format!("{ORIGIN}{path}"))
        .bearer_auth(AUTH)
        .send()
        .await
        .unwrap()
}

async fn body(response: reqwest::Response) -> Value {
    serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
}

fn legacy_send(api: &TestApi) -> reqwest::RequestBuilder {
    api.client
        .post(format!("{ORIGIN}{MESSAGE}"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header("content-type", "application/json")
        .body(json!({"text":TEXT,"expected_core":"core"}).to_string())
}

fn send(api: &TestApi) -> reqwest::RequestBuilder {
    legacy_send(api).header(DIRECT_SEND_HEADER, DIRECT_SEND_VERSION)
}

fn upload(api: &TestApi, files: &[(&str, Vec<u8>)]) -> reqwest::RequestBuilder {
    api.client
        .post(format!("{ORIGIN}{MESSAGE}/with-files"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header("content-type", format!("multipart/form-data; boundary={BOUNDARY}"))
        .body(multipart(&json!({"text":TEXT,"expected_core":"core"}), files))
}

async fn terminal_checked(core: &FakeCore) {
    timeout(Duration::from_secs(2), async {
        while core.agent_checks() == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
}

fn task(w: &Workspace) -> (i64, String) {
    w.history.db().unwrap().query_row("SELECT id,state FROM journal WHERE text=?1", [TEXT], |r| {
        Ok((r.get(0)?, r.get(1)?))
    }).unwrap()
}

fn records(w: &Workspace) -> usize {
    w.history
        .db()
        .unwrap()
        .query_row("SELECT count(*) FROM journal WHERE text=?1", [TEXT], |r| {
            r.get(0)
        })
        .unwrap()
}

#[tokio::test]
async fn released_writer_admits_one_task_and_stages_the_attachment_once() {
    let (_root, w, core, api) = fixture();
    core.stages_files();
    let mut other = history::connection(w.history.file()).unwrap();
    let writer = other
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let request = upload(&api, &[("item.png", vec![1, 2, 3])]).header(DIRECT_SEND_HEADER, DIRECT_SEND_VERSION);
    let response = tokio::spawn(request.send());
    terminal_checked(&core).await;
    // Allow multiple admission attempts on this single-thread runtime. WAL readers can still see the previous page.
    sleep(Duration::from_millis(250)).await;
    assert!(!response.is_finished());
    assert_eq!(get(&api, DIRECT).await.status(), StatusCode::OK);
    assert_eq!(records(&w), 0);
    assert!(core.writes().is_empty());
    writer.rollback().unwrap();

    let response = response.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await["task_id"], task(&w).0);
    let writes = core.writes();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0]["name"], "item.png");
    assert!(
        writes[1]["text"]
            .as_str()
            .unwrap()
            .contains("/staged/item.png")
    );
    assert_eq!(records(&w), 1);
    let page = body(get(&api, DIRECT).await).await;
    let task = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["text"] == TEXT)
        .unwrap();
    assert_eq!(task["state"], "sent");
    assert_eq!(task["files"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn busy_writer_exhaustion_refuses_before_record_or_dispatch() {
    let (_root, w, core, api) = fixture();
    core.stages_files();
    let mut other = history::connection(w.history.file()).unwrap();
    let writer = other
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let request = upload(&api, &[("item.png", vec![1, 2, 3])]).header(DIRECT_SEND_HEADER, DIRECT_SEND_VERSION);
    let response = timeout(Duration::from_secs(7), request.send())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let refusal = body(response).await;
    assert_eq!(refusal["outcome"], "not_sent");
    assert_eq!(refusal["kind"], "history_busy");
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("temporarily busy")
    );
    writer.rollback().unwrap();
    assert_eq!(records(&w), 0);
    assert!(core.writes().is_empty());
}

#[tokio::test]
async fn finish_failure_after_dispatch_is_uncertain_and_never_resent() {
    let (_root, w, core, api) = fixture();
    w.history
        .db()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_finish BEFORE UPDATE OF state ON journal
        WHEN OLD.state='pending' AND NEW.state='sent' BEGIN SELECT RAISE(FAIL,'fixture'); END",
        )
        .unwrap();
    let response = send(&api).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let refusal = body(response).await;
    assert_eq!(refusal["outcome"], "unconfirmed");
    assert_eq!(refusal["task_id"], task(&w).0);
    assert_eq!(task(&w).1, "pending");
    assert_eq!(core.writes().len(), 1);
    assert_eq!(records(&w), 1);
}

#[tokio::test]
async fn unobserved_start_has_a_receipt_and_never_uses_terminal_recovery() {
    let (_root, w, core, api) = fixture();
    core.bound_start_unobserved();
    let response = send(&api).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let refusal = body(response).await;
    let (id, state) = task(&w);
    assert_eq!(refusal["task_id"], id);
    assert_eq!(refusal["outcome"], "unconfirmed");
    assert_eq!(state, "start_not_observed");
    assert_eq!(core.writes().len(), 1);
}

#[tokio::test]
async fn a_core_change_during_admission_refuses_without_staging_or_sending() {
    let (_root, w, core, api) = fixture();
    core.stages_files();
    let mut other = history::connection(w.history.file()).unwrap();
    let writer = other.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
    let request = upload(&api, &[("item.png", vec![1, 2, 3])]).header(DIRECT_SEND_HEADER, DIRECT_SEND_VERSION);
    let response = tokio::spawn(request.send());
    terminal_checked(&core).await;
    core.change_core("replacement");
    writer.rollback().unwrap();
    let response = response.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let refusal = body(response).await;
    assert_eq!(refusal["task_id"], task(&w).0);
    assert_eq!(refusal["outcome"], "not_sent");
    assert_eq!(task(&w).1, "not_sent");
    assert!(core.writes().is_empty());
}

#[tokio::test]
async fn the_core_binding_refuses_a_replacement_at_the_write_boundary() {
    let (_root, w, core, api) = fixture();
    core.replace_process_on_bound_send();
    let response = send(&api).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let refusal = body(response).await;
    assert_eq!(refusal["task_id"], task(&w).0);
    assert_eq!(refusal["outcome"], "not_sent");
    assert!(core.writes().is_empty());
}

#[tokio::test]
async fn advertised_methods_without_a_terminal_binding_cannot_admit_a_task() {
    let (_root, w, core, api) = fixture();
    let mut unbound = terminal("Jarvis", "fixture", "t1", 1, "idle");
    unbound["direct_binding"] = Value::Null;
    core.agents(vec![unbound]);
    let response = send(&api).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body(response).await["kind"], "direct_send_binding_required");
    assert_eq!(records(&w), 0);
    assert!(core.writes().is_empty());
}

#[tokio::test]
async fn the_task_gate_rechecks_the_launch_label_before_staging() {
    let (_root, w, core, api) = fixture();
    core.stages_files();
    let gate = crate::task_turn(&w, "t1", 1).await;
    let request = upload(&api, &[("item.png", vec![1])]).header(DIRECT_SEND_HEADER, DIRECT_SEND_VERSION);
    let response = tokio::spawn(request.send());
    timeout(Duration::from_secs(2), async {
        while records(&w) == 0 { sleep(Duration::from_millis(5)).await; }
    }).await.unwrap();
    assert!(core.writes().is_empty());
    core.agents(vec![terminal("Jarvis", "replacement", "t1", 1, "idle")]);
    drop(gate);
    let response = response.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(body(response).await["task_id"], task(&w).0);
    assert!(core.writes().is_empty());
}

#[tokio::test]
async fn admitted_task_settles_after_the_http_caller_disconnects() {
    let (_root, w, core, api) = fixture();
    let release = core.hold_next_send_reply();
    let first = tokio::spawn(send(&api).send());
    timeout(Duration::from_secs(2), async {
        while core.writes().is_empty() { sleep(Duration::from_millis(5)).await; }
    }).await.unwrap();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let response = legacy_send(&api).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
    release.notify_one();
    timeout(Duration::from_secs(2), async {
        while task(&w).1 != "sent" { sleep(Duration::from_millis(5)).await; }
    }).await.unwrap();
    assert_eq!(core.writes().len(), 1);
    assert_eq!(records(&w), 1);
}

#[tokio::test]
async fn queued_warm_message_returns_its_receipt_and_sends_once_when_ready() {
    let (_root, w, core, api) = fixture();
    let created = history::now() as u64;
    let (id, key) = crate::warm::start(&w.history, "core", "Warm fixture", None, "{}", "", &[]).unwrap().unwrap();
    let mut agent = terminal("Warm fixture", &key, "t2", created, "idle");
    agent["status"] = Value::Null;
    w.history.finish(id, history::State::Sent, None, Some(&serde_json::from_value(agent.clone()).unwrap())).unwrap();
    core.agents(vec![agent.clone()]);
    let response = api.client.post(format!("{ORIGIN}/api/agents/t2/{created}/messages"))
        .bearer_auth(AUTH).header("origin", ORIGIN).header(DIRECT_SEND_HEADER, DIRECT_SEND_VERSION)
        .header("content-type", "application/json")
        .body(json!({"text":TEXT,"expected_core":"core"}).to_string()).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let receipt = body(response).await;
    assert_eq!(receipt["task_id"], id);
    assert_eq!(receipt["queued"], true);
    assert!(core.writes().is_empty());
    agent["status"] = json!({"state":"idle"});
    core.agents(vec![agent]);
    timeout(Duration::from_secs(2), async {
        while task(&w).1 != "sent" { sleep(Duration::from_millis(5)).await; }
    }).await.unwrap();
    assert_eq!(core.writes().len(), 1);
    assert_eq!(records(&w), 1);
}

#[tokio::test]
async fn a_partial_upload_keeps_the_saved_files_and_does_not_dispatch() {
    let (_root, w, core, api) = fixture();
    core.stages_files();
    core.reject_attachment("second.png");
    let response = upload(&api, &[("first.png", vec![1]), ("second.png", vec![2])])
        .header(DIRECT_SEND_HEADER, DIRECT_SEND_VERSION).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(body(response).await["task_id"], task(&w).0);
    assert_eq!(task(&w).1, "not_sent");
    assert_eq!(core.writes().len(), 1);
    assert_eq!(core.writes()[0]["name"], "first.png");
    let page = body(get(&api, DIRECT).await).await;
    let row = page["items"].as_array().unwrap().iter().find(|row| row["text"] == TEXT).unwrap();
    assert_eq!(row["files"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn old_clients_wrong_versions_and_legacy_core_fail_before_any_effect() {
    let (_root, w, core, api) = fixture();
    core.stages_files();
    for request in [
        legacy_send(&api).header("x-swarmhub-app", "0.8.156 (190)").header("x-swarmhub-api", "5"),
        legacy_send(&api).header("x-swarmhub-app", "ios"),
        legacy_send(&api),
        legacy_send(&api).header(DIRECT_SEND_HEADER, "0"),
        send(&api).header(DIRECT_SEND_HEADER, "2"),
        upload(&api, &[("item.png", vec![1])]),
    ] {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
        let refusal = body(response).await;
        assert_eq!(refusal["kind"], "direct_send_client_required");
        assert!(refusal.get("task_id").is_none());
    }
    assert_eq!(core.agent_checks(), 0);
    core.legacy_direct_send();
    let response = send(&api).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body(response).await["kind"], "direct_send_binding_required");
    assert!(core.writes().is_empty());
    assert_eq!(records(&w), 0);
    assert_eq!(get(&api, DIRECT).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn busy_reads_offer_backoff_but_storage_faults_report_failure() {
    let (_root, w, core, api) = fixture();
    // A normal WAL writer permits reads. In this disposable database, rollback mode lets
    // an independent EXCLUSIVE writer reliably produce real SQLITE_BUSY on SELECT.
    w.history
        .db()
        .unwrap()
        .pragma_update(None, "journal_mode", "DELETE")
        .unwrap();
    let mut other = history::connection(w.history.file()).unwrap();
    let writer = other
        .transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)
        .unwrap();
    let paths = [DIRECT, "/api/bots/history?bot=jarvis-id", "/api/bots"];
    for path in paths {
        let response = get(&api, path).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        let problem = body(response).await;
        assert_eq!(problem["kind"], "history_busy");
        assert!(problem.get("outcome").is_none());
    }
    let quoted = send(&api)
        .body(json!({"text":TEXT,"expected_core":"core","reply_to":{"core":"core","id":1}}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(quoted.status(), StatusCode::CONFLICT);
    assert_eq!(body(quoted).await["outcome"], "not_sent");
    assert!(core.writes().is_empty());
    writer.rollback().unwrap();
    for path in paths {
        assert_eq!(get(&api, path).await.status(), StatusCode::OK, "{path}");
    }
    let page = body(get(&api, DIRECT).await).await;
    assert_eq!(page["items"][0]["text"], "Fixture first task");

    other
        .execute_batch("DROP TABLE direct_task_files; DROP TABLE bot_history;")
        .unwrap();
    for path in paths {
        let response = get(&api, path).await;
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{path}"
        );
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
        assert!(
            body(response).await["error"]
                .as_str()
                .unwrap()
                .contains("Check the workspace server")
        );
    }
}
