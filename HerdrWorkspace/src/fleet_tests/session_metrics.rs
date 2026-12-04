//! How long each helper and each job took, and how many tools a helper called: kept in `session_metrics` and read
//! at `GET /api/metrics/sessions`.

use super::job_delivery::{FakeCore, TestApi, session, terminal, workspace};
use crate::{history, jobs::{self, tests as jobs_fixture}};
use rusqlite::params;
use serde_json::{Value, json};

#[tokio::test]
async fn helper_and_job_durations_and_tool_counts_are_listed_by_bot_and_date() {
    let tmp = tempfile::tempdir().unwrap();
    let history = jobs_fixture::journal(&tmp.path().join("journal"));
    let w = workspace(tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let api = TestApi::start(tmp.path(), &w);

    // A helper of the bot, which called two tools and then ended.
    let parent = session(&w.history, jobs_fixture::OWNER, "t7", 42, "idle");
    let parent_key = parent["labels"]["swarmhub.launch"].as_str().unwrap().to_owned();
    let (launch, child) = w
        .history
        .start_launch("core", "count-t7", "Count the files", None, "{}", "")
        .unwrap()
        .unwrap();
    let helper = terminal("count-t7", &child, "t8", 43, "working");
    w.history
        .finish(launch, history::State::Sent, None, Some(&serde_json::from_value(helper.clone()).unwrap()))
        .unwrap();
    w.history
        .db()
        .unwrap()
        .execute(
            "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(?1,?2,'count','easy','fixture','small')",
            params![launch, parent_key],
        )
        .unwrap();
    for (id, finished) in [("c1", false), ("c1", true), ("c2", false)] {
        let item = json!({"type":"commandExecution","id":id,"command":"ls","status":"completed","exitCode":0});
        w.drafts.apply_tool(crate::tool_activity::Frame::codex_command(&child, &item, finished).unwrap());
    }
    core.agents(vec![parent.clone(), helper.clone()]);
    crate::helpers::stop_answered(&w).await;
    let mut ended = helper;
    ended["state"] = json!("finished");
    core.agents(vec![parent, ended]);
    crate::helpers::stop_answered(&w).await;

    // A job the bot ran.
    let mut db = w.history.db().unwrap();
    let job = jobs_fixture::submit_fixture(&mut db, "metrics");
    jobs_fixture::dispatch(&mut db, &job);
    jobs::finish(&mut db, &job.id, jobs_fixture::ATTEMPT, &jobs_fixture::success()).unwrap();
    drop(db);

    let today = chrono::DateTime::from_timestamp_millis(history::now()).unwrap().date_naive().to_string();
    let listed = api
        .status(&format!("/api/metrics/sessions?bot={}&from={today}&to={today}", jobs_fixture::OWNER))
        .await;
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2, "{listed}");
    let of = |kind: &str| -> &Value { sessions.iter().find(|s| s["kind"] == kind).unwrap() };
    let (helper, job_row) = (of("helper"), of("job"));
    assert_eq!(helper["name"], "count");
    assert_eq!(helper["bot"], jobs_fixture::OWNER);
    assert_eq!(helper["tool_calls"], 2);
    assert!(helper["ended_ms"].as_i64().unwrap() >= helper["started_ms"].as_i64().unwrap());
    assert_eq!(
        helper["duration_ms"].as_i64().unwrap(),
        helper["ended_ms"].as_i64().unwrap() - helper["started_ms"].as_i64().unwrap()
    );
    assert_eq!(job_row["name"], job.id.as_str());
    assert!(job_row["tool_calls"].is_null() && job_row["duration_ms"].as_i64().unwrap() >= 0);

    // Another bot, or another day, lists nothing.
    let other = api.status("/api/metrics/sessions?bot=someone-else").await;
    assert!(other["sessions"].as_array().unwrap().is_empty());
    let past = api.status("/api/metrics/sessions?from=2020-01-01&to=2020-01-02").await;
    assert!(past["sessions"].as_array().unwrap().is_empty());
    let all = api.status("/api/metrics/sessions").await;
    assert_eq!(all["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(all["truncated"], false);
    // Past 500 sessions the list says it was cut short.
    w.history.db().unwrap().execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<500)
         INSERT INTO session_metrics(kind,ref,bot,name,started_ms) SELECT 'job','old#'||i,NULL,'old',i FROM n;",
    ).unwrap();
    let many = api.status("/api/metrics/sessions").await;
    assert_eq!(many["sessions"].as_array().unwrap().len(), 500);
    assert_eq!(many["truncated"], true);
}
