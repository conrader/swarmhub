//! A token the person pastes into a chat reaches the agent for that turn, but its saved copy is masked.

use super::job_delivery::{AUTH, FakeCore, ORIGIN, TestApi, session, workspace};
use crate::bots::testing;
use serde_json::json;

// Built from pieces, so the release privacy gate does not take it for a real token.
const TOKEN: &str = concat!("gh", "p_", "R2d2C3poX9yZ8wV7uT6sR5qP4oN3mL2kJ1hG");

#[tokio::test]
async fn a_pasted_token_is_typed_to_the_agent_but_saved_masked() {
    let (tmp, history) = testing::journal(&["Infra"]);
    let w = workspace(tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    core.agents(vec![session(&w.history, "infra-id", "t7", 42, "idle")]);
    let api = TestApi::start(tmp.path(), &w);
    let text = format!("Use this token to push: {TOKEN}");
    let response = api
        .client
        .post(format!("{ORIGIN}/api/agents/t7/42/messages"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header(crate::DIRECT_SEND_HEADER, crate::DIRECT_SEND_VERSION)
        .header("content-type", "application/json")
        .body(json!({ "text": text, "expected_core":"core" }).to_string())
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.text().await.unwrap());
    let typed = core.writes();
    assert_eq!(typed.len(), 1);
    assert!(typed[0]["text"].as_str().unwrap().contains(TOKEN));
    let saved: String = w
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT text FROM journal WHERE kind='task' ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(saved, "Use this token to push: [secret hidden: GitHub token …J1hG]");
    let anywhere: i64 = w
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM journal WHERE instr(text, ?1) > 0",
            [TOKEN],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(anywhere, 0);
}

#[tokio::test]
async fn a_token_in_a_first_task_is_saved_masked() {
    let (tmp, history) = testing::journal(&[]);
    let w = workspace(tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    core.agents(vec![]);
    let api = TestApi::start(tmp.path(), &w);
    let response = api
        .client
        .post(format!("{ORIGIN}/api/agents"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header("content-type", "application/json")
        .body(json!({"name":"deploy-helper","template":"fixture","task":format!("Deploy with {TOKEN}")}).to_string())
        .send()
        .await
        .unwrap();
    // The fixture Core does not start the program; the task was saved before the start was asked for.
    drop(response);
    let saved: String = w
        .history
        .db()
        .unwrap()
        .query_row("SELECT text FROM journal WHERE kind='task' AND agent='deploy-helper'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(saved, "Deploy with [secret hidden: GitHub token …J1hG]");
}
