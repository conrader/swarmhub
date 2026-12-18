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
    // Drop the approval response body and recover from the immutable revision.
    let receipt = json!({"proposal":id,"state":"approved","note":id,"revision":1});
    assert_eq!(api.status(&draft).await, receipt);
    let response = decide(&draft).send().await.unwrap().text().await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&response).unwrap(), receipt);
    assert_eq!(api.status("/api/projects/1/note-proposals").await, json!([]));
    assert_eq!(
        api.status("/api/projects/1/note-proposals?reviewed=true").await[0]["proposal"],
        id
    );
    assert_eq!(
        api.client.get(format!("{ORIGIN}{draft}")).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api.client.get(format!("{ORIGIN}{other}")).bearer_auth(AUTH).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let another = command(
        "note_propose",
        json!({"project":1,"key":"decline","title":"Private","body":"Synthetic private payload","source":"Fixture"}),
    );
    let raw = helpers::fixture::ask(&spool, &key, another).await.unwrap();
    let declined = serde_json::from_str::<Value>(&raw).unwrap()["proposal"].as_i64().unwrap();
    let declined_path = format!("/api/projects/1/note-proposals/{declined}");
    let decline = api.client.post(format!("{ORIGIN}{declined_path}"))
        .header("Origin", ORIGIN).bearer_auth(AUTH)
        .header("Content-Type", "application/json").body(r#"{"approve":false}"#);
    assert_eq!(decline.send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(api.status(&declined_path).await, json!({"proposal":declined,"state":"declined"}));
    assert_eq!(decide(&declined_path).send().await.unwrap().status(), StatusCode::CONFLICT);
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

    // Operator soft-archive & unarchive HTTP endpoint.
    let archive_path = format!("/api/projects/1/notes/{id}/archive");
    let archive_resp = api
        .client
        .post(format!("{ORIGIN}{archive_path}"))
        .header("Origin", ORIGIN)
        .bearer_auth(AUTH)
        .header("Content-Type", "application/json")
        .body(r#"{"archived":true}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(archive_resp.status(), StatusCode::OK);
    assert_eq!(api.status("/api/projects/1/notes?q=Bicycle").await, json!([]));
    assert_eq!(
        api.client
            .get(format!("{ORIGIN}/api/projects/1/notes/{id}"))
            .bearer_auth(AUTH)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api.status(&format!("/api/projects/1/notes/{id}?include_archived=true"))
            .await["title"],
        "Bicycle"
    );

    // Operator bulk import HTTP endpoint enforces secret-scan without echoing secret values.
    let leaked_secret = concat!("sk-", "proj9876543210fedcba987654");
    let bad_import = api
        .client
        .post(format!("{ORIGIN}/api/projects/1/notes/import"))
        .header("Origin", ORIGIN)
        .bearer_auth(AUTH)
        .header("Content-Type", "application/json")
        .body(
            json!({
                "items": [{
                    "key": "wiki/leaked.md",
                    "title": "Leaked",
                    "body": format!("Token: {leaked_secret}"),
                    "source": "wiki/leaked.md"
                }]
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(bad_import.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bad_body = bad_import.text().await.unwrap();
    assert!(!bad_body.contains(leaked_secret), "HTTP 422 MUST NEVER echo secret: {bad_body}");

    let good_import = api
        .client
        .post(format!("{ORIGIN}/api/projects/1/notes/import"))
        .header("Origin", ORIGIN)
        .bearer_auth(AUTH)
        .header("Content-Type", "application/json")
        .body(
            json!({
                "items": [{
                    "key": "wiki/curated.md",
                    "title": "Zgłoszenia vps-98fe3bb4",
                    "body": "Curated operational notes without secrets.",
                    "source": "wiki/curated.md"
                }]
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(good_import.status(), StatusCode::OK);
    let found = api.status("/api/projects/1/notes?q=zgloszenia").await;
    assert_eq!(found.as_array().unwrap().len(), 1);
    assert_eq!(found[0]["title"], "Zgłoszenia vps-98fe3bb4");

    // Phase 2 HTTP routes: search with meta, list, delta, context-pack, policy, export, reindex.
    let with_meta = api.status("/api/projects/1/notes/search?q=zgloszenia").await;
    assert_eq!(with_meta["hits"].as_array().unwrap().len(), 1);
    assert!(with_meta["meta"]["confidence"].is_string());
    assert_eq!(with_meta["meta"]["vector_coverage"]["total"], 1);

    let listed = api.status("/api/projects/1/notes/list?prefix=wiki/").await;
    assert_eq!(listed["total"], 1);

    let delta = api.status("/api/projects/1/notes/delta?since_ms=0").await;
    assert!(delta["count"].as_u64().unwrap() >= 2);

    let pack = api
        .status("/api/projects/1/notes/context-pack?q=vps-98fe3bb4&max_chars=2000")
        .await;
    assert_eq!(pack["items"].as_array().unwrap().len(), 1);
    assert!(pack["items"][0]["content"].as_str().unwrap().contains("Curated operational notes"));

    let policy_resp = api
        .client
        .post(format!("{ORIGIN}/api/projects/1/notes/policy"))
        .header("Origin", ORIGIN)
        .bearer_auth(AUTH)
        .header("Content-Type", "application/json")
        .body(r#"{"auto_approve_trusted_bots":true}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(policy_resp.status(), StatusCode::OK);
    assert_eq!(
        api.status("/api/projects/1/notes/policy").await["auto_approve_trusted_bots"],
        true
    );

    let exported = api.status("/api/projects/1/notes/export").await;
    assert_eq!(exported["count"], 1);
    assert!(exported["files"][0]["content"].as_str().unwrap().starts_with("---\n"));

    let reindex_resp = api
        .client
        .post(format!("{ORIGIN}/api/projects/1/notes/reindex"))
        .header("Origin", ORIGIN)
        .bearer_auth(AUTH)
        .header("Content-Type", "application/json")
        .body(r#"{"batch_size":16,"max_notes":10}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(reindex_resp.status(), StatusCode::OK);

    // Stats endpoint enforces bearer auth, returns 404 for unknown project, and isolates per project.
    assert_eq!(
        api.client
            .get(format!("{ORIGIN}/api/projects/1/notes/stats"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api.client
            .get(format!("{ORIGIN}/api/projects/99999/notes/stats"))
            .bearer_auth(AUTH)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let stats1 = api.status("/api/projects/1/notes/stats?days=7").await;
    assert_eq!(stats1["project_id"], 1);
    assert_eq!(stats1["days"], 7);
    assert_eq!(stats1["active_notes"], 1);
    assert_eq!(stats1["archived_notes"], 1);
    assert!(stats1["writes_24h"].as_i64().unwrap() >= 3);
    assert!(stats1["reads_24h"].as_i64().unwrap() >= 2);
    assert!(stats1["searches_24h"].as_i64().unwrap() >= 4);
    assert!(!stats1["recent_events"].as_array().unwrap().is_empty());

    let stats2 = api.status("/api/projects/2/notes/stats?days=7").await;
    assert_eq!(stats2["project_id"], 2);
    assert_eq!(stats2["active_notes"], 0);
    assert_eq!(stats2["writes_window"], 0);
    assert_eq!(stats2["reads_window"], 0);
    assert_eq!(stats2["searches_window"], 0);
    assert!(stats2["recent_events"].as_array().unwrap().is_empty());

    // `POST /api/projects/{unknown}/notes/sync` must return 404 immediately BEFORE probing disk,
    // even when `dir` points to a nonexistent path.
    let unknown_sync = api
        .client
        .post(format!("{ORIGIN}/api/projects/99999/notes/sync"))
        .header("Origin", ORIGIN)
        .bearer_auth(AUTH)
        .header("Content-Type", "application/json")
        .body(r#"{"dir":"/nonexistent/path/that/must/not/be/probed"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(
        unknown_sync.status(),
        StatusCode::NOT_FOUND,
        "unknown project must return 404 before scanning disk"
    );

    // `GET /api/library/notes/list` must execute on a non-blocking read snapshot and never block
    // on the global SQLite writer mutex.
    {
        let writer_guard = history.db().unwrap();
        writer_guard.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let list_resp = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            api.client
                .get(format!("{ORIGIN}/api/library/notes/list?projects=1"))
                .bearer_auth(AUTH)
                .send(),
        )
        .await
        .expect("library_list must not block on SQLite writer lock")
        .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_body = list_resp.text().await.unwrap();
        let list_json: Value = serde_json::from_str(&list_body).unwrap();
        assert_eq!(list_json["total"], 1);

        writer_guard.execute_batch("ROLLBACK;").unwrap();
    }

    listener.abort();
    let _ = listener.await;
}
