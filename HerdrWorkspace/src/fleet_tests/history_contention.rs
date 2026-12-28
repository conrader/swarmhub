use super::{
    current_turn_files::{BOUNDARY, multipart},
    job_delivery::{AUTH, FakeCore, ORIGIN, TestApi, session, terminal, workspace},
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
async fn client_message_id_retry_waits_for_refusal_and_sends_a_new_task() {
    let (_root, w, core, api) = fixture();
    let key = "retry-after-refusal";
    let gate_key = (w.history.file().to_owned(), "t1".to_owned(), 1, key.to_owned());
    let hold = core.hold_next_send();
    core.reject_next_send("blocked");
    let first = tokio::spawn(idempotent_send(&api, MESSAGE, key, false).send());
    timeout(Duration::from_secs(2), core.wait_for_send()).await.unwrap();

    let mut retry = tokio::spawn(idempotent_send(&api, MESSAGE, key, false).send());
    assert!(timeout(Duration::from_millis(150), &mut retry).await.is_err());
    assert_eq!(crate::MESSAGE_GATES.lock().unwrap()[&gate_key].strong_count(), 2);
    hold.notify_one();

    let failure = first.await.unwrap().unwrap();
    assert_eq!(failure.status(), StatusCode::CONFLICT);
    let failure = body(failure).await;
    assert_eq!(failure["outcome"], "not_sent");
    let retry = retry.await.unwrap().unwrap();
    assert_eq!(retry.status(), StatusCode::OK);
    let retry = body(retry).await;
    assert_ne!(retry["task_id"], failure["task_id"]);
    assert_eq!(core.writes().len(), 1);
    let db = w.history.db().unwrap();
    let rows = db.prepare("SELECT state, client_message_id FROM journal WHERE text=?1 ORDER BY id")
        .unwrap().query_map([TEXT], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)))
        .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(rows, vec![("not_sent".into(), None), ("sent".into(), Some(key.into()))]);
    // The failed row cannot block or impersonate the new receipt even if its key is retained.
    db.execute("UPDATE journal SET client_message_id=?1 WHERE id=?2", rusqlite::params![key, failure["task_id"].as_i64().unwrap()]).unwrap();
    let receipt = history::History::message_receipt(&db, "core", "t1", 1, key).unwrap().unwrap();
    assert_eq!(Some(receipt.task_id), retry["task_id"].as_i64());
    assert!(!crate::MESSAGE_GATES.lock().unwrap().keys().any(|entry| entry.0 == gate_key.0));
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

fn upload(api: &TestApi) -> reqwest::RequestBuilder {
    api.client.post(format!("{ORIGIN}/api/agents/t1/1/message/with-files"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header("content-type", format!("multipart/form-data; boundary={BOUNDARY}"))
        .body(multipart(
            &json!({"text":TEXT,"expected_core":"core","client_message_id":"attachment"}),
            &[("item.png", vec![1, 2, 3])],
        ))
}

#[tokio::test]
async fn failed_staging_releases_the_message_id_for_retry() {
    let (_root, w, core, api) = fixture();
    core.stages_files();
    core.reject_next_put();
    let failed = upload(&api).send().await.unwrap();
    assert_eq!(failed.status(), StatusCode::CONFLICT);
    let failed = body(failed).await;
    assert_eq!(failed["outcome"], "not_sent");
    assert!(core.writes().is_empty());
    let released: bool = w.history.db().unwrap().query_row(
        "SELECT state='not_sent' AND client_message_id IS NULL FROM journal WHERE id=?1",
        [failed["task_id"].as_i64().unwrap()], |row| row.get(0),
    ).unwrap();
    assert!(released);
    let retry = upload(&api).send().await.unwrap();
    assert_eq!(retry.status(), StatusCode::OK);
    assert_ne!(body(retry).await["task_id"], failed["task_id"]);
    assert_eq!(core.writes().len(), 2);
}

#[tokio::test]
async fn multipart_stages_once_across_admission_refusal_retry_and_duplicate() {
    let (_root, w, core, api) = fixture();
    core.stages_files();
    let mut other = history::connection(w.history.file()).unwrap();
    let writer = other.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
    let refused = upload(&api).send().await.unwrap();
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let refusal = body(refused).await;
    assert_eq!(refusal["outcome"], "not_sent");
    assert_eq!(refusal["kind"], "history_busy");
    assert!(core.writes().is_empty());
    assert_eq!(records(&w), 0);
    writer.rollback().unwrap();

    let response = upload(&api).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let first = body(response).await;
    let response = upload(&api).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let retry = body(response).await;
    assert_eq!(retry["task_id"], first["task_id"]);
    assert_eq!(retry["deduplicated"], true);
    let writes = core.writes();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0]["name"], "item.png");
    assert!(writes[1]["text"].as_str().unwrap().contains("/staged/item.png"));
    assert_eq!(records(&w), 1);
}

#[tokio::test]
async fn a_history_page_waits_out_a_burst_of_reads() {
    let (_root, w, _core, api) = fixture();
    let pollers: Vec<_> = std::iter::from_fn(|| w.history.reader_slot()).collect();
    assert!(!pollers.is_empty());
    let (response, ()) = tokio::join!(get(&api, DIRECT), async move {
        sleep(Duration::from_millis(200)).await;
        drop(pollers);
    });
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await["items"][0]["text"], "Fixture first task");
}

#[tokio::test]
async fn quoted_send_has_headroom_even_when_pollers_fill_every_slot() {
    let (_root, w, core, api) = fixture();
    let reply: i64 = {
        let db = w.history.db().unwrap();
        let key: String = db.query_row(
            "SELECT launch_key FROM journal WHERE address='t1'", [], |row| row.get(0),
        ).unwrap();
        assert!(history::publish_reply_on(&db, &key, "Agent", "Earlier reply", None).unwrap());
        db.query_row("SELECT id FROM journal WHERE kind='reply'", [], |row| row.get(0)).unwrap()
    };
    let pollers: Vec<_> = std::iter::from_fn(|| w.history.reader_slot()).collect();
    assert!(!pollers.is_empty());
    assert_eq!(get(&api, DIRECT).await.status(), StatusCode::SERVICE_UNAVAILABLE);

    let response = send(&api)
        .body(json!({"text":TEXT, "client_message_id":"quoted",
                     "reply_to":{"core":"core","id":reply}}).to_string())
        .send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let writes = core.writes();
    assert_eq!(writes.len(), 1);
    assert!(writes[0]["text"].as_str().unwrap().contains("Earlier reply"));
    assert_eq!(records(&w), 1);
    drop(pollers);
}

#[tokio::test]
async fn lost_response_then_busy_receipt_lookup_preserves_uncertainty() {
    let (_root, w, core, api) = fixture();
    let key = "lost-response";
    w.history.db().unwrap().pragma_update(None, "journal_mode", "DELETE").unwrap();
    // Discard the original receipt after dispatch.
    drop(idempotent_send(&api, MESSAGE, key, false).send().await.unwrap());
    assert_eq!(core.writes().len(), 1);

    let mut other = history::connection(w.history.file()).unwrap();
    let writer = other.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive).unwrap();
    let retry = idempotent_send(&api, MESSAGE, key, false).send().await.unwrap();
    assert_eq!(retry.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(body(retry).await["outcome"], "unconfirmed");
    writer.rollback().unwrap();

    let recovered = idempotent_send(&api, MESSAGE, key, false).send().await.unwrap();
    assert_eq!(body(recovered).await["deduplicated"], true);
    assert_eq!(records(&w), 1);
    assert_eq!(core.writes().len(), 1);
}

#[tokio::test]
async fn receipt_read_waits_out_a_transient_exclusive_lock() {
    let (_root, w, core, api) = fixture();
    w.history.db().unwrap().pragma_update(None, "journal_mode", "DELETE").unwrap();
    let mut other = history::connection(w.history.file()).unwrap();
    let writer = other.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive).unwrap();
    let request = tokio::spawn(idempotent_send(&api, MESSAGE, "transient", false).send());
    sleep(Duration::from_millis(350)).await;
    assert!(!request.is_finished());
    assert!(core.writes().is_empty());
    writer.rollback().unwrap();
    assert_eq!(request.await.unwrap().unwrap().status(), StatusCode::OK);
    assert_eq!(records(&w), 1);
    assert_eq!(core.writes().len(), 1);
}

#[tokio::test]
async fn busy_connection_setup_retries_before_begin() {
    let (_root, w, _core, _api) = fixture();
    let agent = serde_json::from_value(json!({
        "state":"live","address":"t1","created_ms":1,"name":"operator"
    })).unwrap();
    w.history.db().unwrap().pragma_update(None, "journal_mode", "DELETE").unwrap();
    let mut other = history::connection(w.history.file()).unwrap();
    let writer = other.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive).unwrap();
    let (result, ()) = tokio::join!(
        w.history.start_message("core", &agent, TEXT, None, false, &[], None),
        async {
            sleep(Duration::from_millis(250)).await;
            writer.rollback().unwrap();
        }
    );
    assert!(matches!(result.unwrap(), Some(history::MessageAdmission::New(..))));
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
    // Allow multiple admission attempts on this single-thread runtime. WAL readers can still see the previous page.
    sleep(Duration::from_millis(250)).await;
    assert!(!response.is_finished());
    assert_eq!(get(&api, DIRECT).await.status(), StatusCode::OK);
    assert_eq!(records(&w), 0);
    assert!(core.writes().is_empty());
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

fn summary_chunk(api: &TestApi, part: usize) -> reqwest::RequestBuilder {
    let message = json!({
        "text":format!("The attached files continue the same conversation (message {part} of 4)."),
        "expected_core":"core", "client_message_id":format!("chunk-{part}"),
    });
    api.client.post(format!("{ORIGIN}/api/agents/t1/1/message/with-files"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header("content-type", format!("multipart/form-data; boundary={BOUNDARY}"))
        .body(multipart(&message, &[("older-part.md", b"part".to_vec())]))
}

/// On a loaded machine the app stopped waiting for the second of four chunks while Core was still typing it. The
/// task was left unconfirmed and the last two chunks were never sent.
#[tokio::test]
async fn a_handover_goes_on_after_the_app_loses_the_answer_to_a_chunk() {
    let (root, history) = testing::journal(&["Jarvis"]);
    let w = workspace(root.path(), history);
    let core = FakeCore::start(&w.core.0);
    core.stages_files();
    let api = TestApi::start(root.path(), &w);
    let name = "handoff-fa6a20e50ab8";
    let (launch, key) = w.history
        .start_launch("core", name, "You are preparing a handover.", None, "{}", "")
        .unwrap().unwrap();
    let idle = terminal(name, &key, "t1", 1, "idle");
    w.history.finish(launch, history::State::Sent, None,
        Some(&serde_json::from_value(idle.clone()).unwrap())).unwrap();

    for part in 2..=4 {
        core.agents(vec![idle.clone()]);
        let response = if part == 2 {
            let hold = core.hold_next_send();
            let lost = tokio::spawn(summary_chunk(&api, part).send());
            timeout(Duration::from_secs(5), core.wait_for_send()).await.unwrap();
            lost.abort();
            assert!(lost.await.unwrap_err().is_cancelled());
            // The same chunk again waits for the first delivery and gets its receipt.
            let mut again = tokio::spawn(summary_chunk(&api, part).send());
            assert!(timeout(Duration::from_millis(150), &mut again).await.is_err());
            hold.notify_one();
            again.await.unwrap().unwrap()
        } else {
            summary_chunk(&api, part).send().await.unwrap()
        };
        assert_eq!(response.status(), StatusCode::OK, "chunk {part}");
        let receipt = body(response).await;
        assert_eq!(receipt["deduplicated"] == true, part == 2, "chunk {part}");
        let task = receipt["task_id"].as_i64().unwrap();

        let db = w.history.db().unwrap();
        let saved: (String, Option<String>) = db.query_row(
            "SELECT state,task_origin FROM journal WHERE id=?1", [task],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(saved, ("sent".into(), None), "chunk {part}");
        assert!(history::publish_reply_on(&db, &key, "Claude Code", &format!("Summary {part}"), None).unwrap());
        let answered: Option<i64> = db.query_row(
            "SELECT reply_to_id FROM journal WHERE kind='reply' ORDER BY id DESC LIMIT 1", [], |row| row.get(0),
        ).unwrap();
        assert_eq!(answered, Some(task), "chunk {part}");
    }

    let typed: Vec<String> = core.writes().iter()
        .filter_map(|write| write["text"].as_str().map(str::to_owned)).collect();
    assert_eq!(typed.len(), 3, "each chunk is typed once: {typed:?}");
    for (text, part) in typed.iter().zip(2..=4) {
        assert!(text.contains(&format!("message {part} of 4")) && text.contains("/staged/older-part.md"));
    }
}
