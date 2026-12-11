use super::{
    current_turn_files::{BOUNDARY, multipart},
    job_delivery::{AUTH, FakeCore, ORIGIN, TestApi, session, workspace},
};
use crate::{Workspace, bots::testing, history};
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

fn send(api: &TestApi) -> reqwest::RequestBuilder {
    api.client
        .post(format!("{ORIGIN}{MESSAGE}"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header("content-type", "application/json")
        .body(json!({"text":TEXT}).to_string())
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

fn idempotent_send(api: &TestApi, path: &str, key: &str, queue_if_busy: bool) -> reqwest::RequestBuilder {
    api.client.post(format!("{ORIGIN}{path}"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header("content-type", "application/json")
        .body(json!({"text":TEXT, "client_message_id":key, "queue_if_busy":queue_if_busy}).to_string())
}

#[tokio::test]
async fn client_message_id_deduplicates_concurrent_direct_posts() {
    let (_root, w, core, api) = fixture();
    let singular = "/api/agents/t1/1/message";
    let (a, b) = tokio::join!(
        idempotent_send(&api, MESSAGE, " client-a ", false).send(),
        idempotent_send(&api, singular, "client-a", false).send(),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.status(), StatusCode::OK);
    assert_eq!(b.status(), StatusCode::OK);
    let (a, b) = (body(a).await, body(b).await);
    let (original, duplicate) = if a["deduplicated"] == true { (b, a) } else { (a, b) };
    assert_eq!(duplicate, json!({
        "task_id":original["task_id"],"delivered":true,"queued":false,
        "priority":null,"deduplicated":true,
    }));
    assert_eq!(core.writes().len(), 1);
    let response = idempotent_send(&api, singular, "client-b", false).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_ne!(body(response).await["task_id"], original["task_id"]);
    assert_eq!(core.writes().len(), 2);
    assert_eq!(records(&w), 2);

    for key in ["  ".to_owned(), "x".repeat(129)] {
        let response = idempotent_send(&api, MESSAGE, &key, false).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(records(&w), 2);
}

#[tokio::test]
async fn client_message_id_preserves_the_person_pending_receipt() {
    let (_root, w, core, api) = fixture();
    core.agents(vec![session(&w.history, "jarvis-id", "t1", 1, "blocked")]);
    let response = idempotent_send(&api, MESSAGE, "queued-one", true).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let first = body(response).await;
    let response = idempotent_send(&api, MESSAGE, "queued-one", true).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await, json!({
        "task_id":first["task_id"],"delivered":true,"queued":true,
        "priority":"person","deduplicated":true,
    }));
    let response = idempotent_send(&api, MESSAGE, "queued-two", true).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_ne!(body(response).await["task_id"], first["task_id"]);
    assert_eq!(records(&w), 2);
    let pending: i64 = w.history.db().unwrap().query_row(
        "SELECT count(*) FROM person_pending WHERE state='pending'", [], |row| row.get(0),
    ).unwrap();
    assert_eq!(pending, 2);
    assert!(core.writes().is_empty());
}

#[tokio::test]
async fn client_message_id_deduplicates_multipart_before_staging() {
    let (_root, w, core, api) = fixture();
    core.stages_files();
    let upload = || api.client.post(format!("{ORIGIN}/api/agents/t1/1/message/with-files"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header("content-type", format!("multipart/form-data; boundary={BOUNDARY}"))
        .body(multipart(
            &json!({"text":TEXT,"expected_core":"core","client_message_id":"attachment"}),
            &[("item.png", vec![1, 2, 3])],
        ));
    let response = upload().send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let first = body(response).await;
    let response = upload().send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let retry = body(response).await;
    assert_eq!(retry["task_id"], first["task_id"]);
    assert_eq!(retry["deduplicated"], true);
    assert_eq!(core.writes().len(), 2);
    assert_eq!(records(&w), 1);
}

#[tokio::test]
async fn released_writer_admits_one_task_and_stages_the_attachment_once() {
    let (_root, w, core, api) = fixture();
    core.stages_files();
    let mut other = history::connection(w.history.file()).unwrap();
    let writer = other
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let request = api
        .client
        .post(format!("{ORIGIN}{MESSAGE}/with-files"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(multipart(
            &json!({"text":TEXT,"expected_core":"core"}),
            &[("item.png", vec![1, 2, 3])],
        ));
    let response = tokio::spawn(request.send());
    timeout(Duration::from_secs(2), async {
        while core.writes().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // Allow multiple admission attempts on this single-thread runtime. WAL readers can still see the previous page.
    sleep(Duration::from_millis(250)).await;
    assert!(!response.is_finished());
    assert_eq!(get(&api, DIRECT).await.status(), StatusCode::OK);
    assert_eq!(records(&w), 0);
    assert_eq!(core.writes().len(), 1);
    writer.rollback().unwrap();

    let response = response.await.unwrap().unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await.unwrap()
    );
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
    let mut other = history::connection(w.history.file()).unwrap();
    let writer = other
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let response = timeout(Duration::from_secs(7), send(&api).send())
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
    assert_eq!(body(response).await["outcome"], "unconfirmed");
    assert_eq!(core.writes().len(), 1);
    assert_eq!(records(&w), 1);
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
        .body(json!({"text":TEXT,"reply_to":{"core":"core","id":1}}).to_string())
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
