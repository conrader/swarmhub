use super::job_delivery::{AUTH, FakeCore, ORIGIN, TestApi, session, workspace};
use crate::{
    bots,
    helpers::{self, Action},
    project_notes::Command,
    projects,
};
use reqwest::StatusCode;
use serde_json::{Value, json};

#[tokio::test]
async fn project_notes_spool_to_operator_library_and_back() {
    let (dir, history) = bots::testing::journal(&["Writer"]);
    let w = workspace(dir.path(), history.clone());
    let core = FakeCore::start(&w.core.0);
    history
        .db()
        .unwrap()
        .execute_batch(
            "INSERT INTO projects(id,name,machine,folder,created_ms)
        VALUES(1,'One','local','/one',0),(2,'Two','local','/two',0);
        UPDATE bots SET projects='[1,2]' WHERE id='writer-id';",
        )
        .unwrap();
    let agent = session(&history, "writer-id", "t1", 10, "idle");
    let key = agent["labels"]["swarmhub.launch"]
        .as_str()
        .unwrap()
        .to_owned();
    core.agents(vec![agent]);
    assert!(projects::grant_launch(&history, &key, &[1]).unwrap());
    let spool = dir.path().join("spool");
    let listener = helpers::fixture::listen(w.clone(), spool.clone());
    let api = TestApi::start(dir.path(), &w);
    let command = |name, args| {
        Action::Bot(bots::Ask::ProjectNote {
            command: Command::parse(name, &args).unwrap(),
        })
    };
    let propose = command(
        "note_propose",
        json!({"project":1,"key":"guide","title":"Bicycle","body":"Replace the chain","source":"Synthetic manual"}),
    );
    let raw = helpers::fixture::ask(&spool, &key, propose).await.unwrap();
    let id = serde_json::from_str::<Value>(&raw).unwrap()["proposal"]
        .as_i64()
        .unwrap();
    let draft = format!("/api/projects/1/note-proposals/{id}");
    let other = format!("/api/projects/2/note-proposals/{id}");
    assert_eq!(
        api.client
            .get(format!("{ORIGIN}{draft}"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api.status("/api/projects/1/notes?q=Bicycle").await,
        json!([])
    );
    assert_eq!(api.status(&draft).await["body"], "Replace the chain");
    let decide = |path: &str| {
        api.client
            .post(format!("{ORIGIN}{path}"))
            .header("Origin", ORIGIN)
            .bearer_auth(AUTH)
            .header("Content-Type", "application/json")
            .body(r#"{"approve":true}"#)
    };
    assert_eq!(
        decide(&other).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        decide(&draft).send().await.unwrap().status(),
        StatusCode::OK
    );
    let item = &api.status("/api/projects/1/notes?q=Bicycle").await[0];
    assert_eq!(item["note"], id);
    assert_eq!(item["revision"], 1);
    let get = || command("note_get", json!({"project":1,"note":id,"revision":1}));
    let read = helpers::fixture::ask(&spool, &key, get()).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&read).unwrap()["source"],
        "Synthetic manual"
    );
    // Delay dispatch of an already composed query past a revocation. The server resolves
    // both the bot registration and the launch's current grants at execution.
    let queued = command("note_search", json!({"project":1,"query":"Bicycle"}));
    assert!(projects::grant_launch(&history, &key, &[]).unwrap());
    assert!(helpers::fixture::ask(&spool, &key, queued).await.is_err());
    assert!(helpers::fixture::ask(&spool, &key, get()).await.is_err());
    listener.abort();
    let _ = listener.await;
}
