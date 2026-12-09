//! A message with files joins the work a bot is doing now (`reference: "current"`), like text: its files are staged
//! into the agent's terminal and their paths follow the text, as on a normal turn.
use super::job_delivery::{AUTH, ORIGIN, FakeCore, TestApi, terminal, workspace};
use crate::bots::testing;
use axum::http::StatusCode;
use serde_json::{Value, json};

pub(super) const BOUNDARY: &str = "fixture-boundary";

pub(super) fn multipart(message: &Value, files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut body = format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"message\"\r\n\r\n{message}").into_bytes();
    for (name, data) in files {
        body.extend(format!("\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: image/png\r\n\r\n").as_bytes());
        body.extend(data);
    }
    body.extend(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    body
}

async fn steer(api: &TestApi, files: &[(&str, Vec<u8>)]) -> (StatusCode, Value) {
    let message = json!({"expected_core":"core","reference":"current","text":"Look at this"});
    let response = api.client.post(format!("{ORIGIN}/api/agents/t1/5/steer/with-files"))
        .bearer_auth(AUTH).header("origin", ORIGIN)
        .header("content-type", format!("multipart/form-data; boundary={BOUNDARY}"))
        .body(multipart(&message, files)).send().await.unwrap();
    let status = response.status();
    let bytes = response.bytes().await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_message_with_files_joins_the_agents_current_turn() {
    let (root, history) = testing::journal(&["Main"]);
    let w = workspace(root.path(), history);
    let core = FakeCore::start(&w.core.0);
    core.agents(vec![terminal("main", "launch-key", "t1", 5, "working")]);
    let api = TestApi::start(root.path(), &w);

    // A Core that cannot stage files refuses clearly; nothing is typed.
    let (status, body) = steer(&api, &[("shot.png", b"png".to_vec())]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "The selected workspace cannot receive this follow-up.");
    assert!(core.writes().is_empty());

    // A file over the per-file limit is refused before anything reaches the agent.
    core.stages_files();
    let (status, body) = steer(&api, &[("big.png", vec![0; crate::core::MAX_FILE + 1])]).await;
    assert!(status.is_client_error(), "{status} {body}");
    assert!(core.writes().is_empty());

    // Otherwise the file is staged in the terminal and its path follows the text into the work in progress.
    let (status, body) = steer(&api, &[("shot.png", b"png".to_vec())]).await;
    assert_eq!((status, body["delivered"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let writes = core.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(writes[0]["name"], "shot.png");
    let typed = &writes[1];
    assert_eq!(typed["if"], "working");
    let text = typed["text"].as_str().unwrap();
    assert!(text.starts_with("Look at this") && text.contains("/staged/shot.png"), "{text}");
}
