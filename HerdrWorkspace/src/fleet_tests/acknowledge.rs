//! `POST /api/bots/{id}/acknowledge` refuses bad input and unknown bots; it never needs a CLI for that.
use super::job_delivery::{AUTH, ORIGIN, TestApi, workspace};
use crate::bots::testing;
use axum::http::StatusCode;
use serde_json::{Value, json};

async fn post(api: &TestApi, id: &str, body: &Value) -> StatusCode {
    api.client.post(format!("{ORIGIN}/api/bots/{id}/acknowledge"))
        .bearer_auth(AUTH).header("origin", ORIGIN).header("content-type", "application/json").body(body.to_string()).send().await.unwrap().status()
}

#[tokio::test]
async fn acknowledge_rejects_bad_input_and_unknown_bots() {
    let (root, history) = testing::journal(&["Main"]);
    let w = workspace(root.path(), history);
    let api = TestApi::start(root.path(), &w);
    let line = json!({"role":"person","text":"hi"});
    let id = "123e4567-e89b-12d3-a456-426614174000";
    let body = |before: Vec<Value>| json!({"message_id":id,"text":"add the step","before":before,"status":"queued"});

    let four = body(vec![line.clone(); 4]);
    assert_eq!(post(&api, "main-id", &four).await, StatusCode::BAD_REQUEST);
    assert_eq!(post(&api, "nobody-id", &body(vec![])).await, StatusCode::NOT_FOUND);
}
