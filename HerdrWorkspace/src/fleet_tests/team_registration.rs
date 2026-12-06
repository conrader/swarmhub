#[tokio::test]
async fn team_registration_http_body_boundary() {
    use super::job_delivery::{AUTH, ORIGIN, workspace};
    use crate::history::History;
    use axum::{
        ServiceExt,
        body::{Body, to_bytes},
        extract::Request,
        http::StatusCode,
        response::Response,
    };
    use serde_json::{Value, json};
    use std::convert::Infallible;

    let root = tempfile::tempdir().unwrap();
    let history = History::open_at(&root.path().join("journal")).unwrap();
    let app = crate::workspace_router(workspace(root.path(), history));
    async fn dispatch(
        mut app: impl ServiceExt<Request, Response = Response, Error = Infallible>,
        req: Request,
    ) -> Response {
        app.call(req).await.unwrap()
    }
    let request = |method, path: &str, token: &str, origin: &str, body: Vec<u8>| {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("Host", "localhost:41053")
            .header("Origin", origin)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .header("Content-Length", body.len())
            .body(Body::from(body))
            .unwrap();
        dispatch(app.clone(), req)
    };
    let post = |body, token: &str, origin: &str| {
        let response = request("POST", "/api/bots", token, origin, body);
        async move { response.await.status() }
    };
    let directory = || async {
        let response = request("GET", "/api/bots", AUTH, ORIGIN, vec![]).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let settings = serde_json::to_vec(&json!({"ask_seconds": 910})).unwrap();
    assert_eq!(
        request("POST", "/api/bots/settings", AUTH, ORIGIN, settings)
            .await
            .status(),
        StatusCode::OK
    );
    let instructions = "雪".repeat(4096); // 12 KiB decoded, independently of the request limit.
    let peer = |text: &str| {
        serde_json::to_vec(&json!({"bots": [{
            "id": "other-install", "name": "Other installation", "instructions": text
        }]}))
        .unwrap()
    };
    assert_eq!(
        post(peer(&instructions), AUTH, ORIGIN).await,
        StatusCode::OK
    );
    assert_eq!(
        post(peer(&format!("{instructions}x")), AUTH, ORIGIN).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let original = directory().await;
    assert_eq!(original["bots"][0]["instructions"], instructions);
    assert_eq!(original["settings"]["ask_seconds"], 910);

    let mut bots: Vec<Value> = (0..25)
        .map(|i| {
            json!({
                "id": format!("bot-{i}"), "name": format!("Bot {i}"), "main": i == 0,
                "instructions": "雪\n\"\\".repeat(520),
            })
        })
        .collect();
    let encode = |bots: &[Value]| serde_json::to_vec(&json!({"bots": bots})).unwrap();
    let padding = 128_896 - encode(&bots).len();
    for (i, bot) in bots.iter_mut().enumerate() {
        let extra = "x".repeat(padding / 25 + usize::from(i < padding % 25));
        bot["instructions"] = format!("{}{extra}", bot["instructions"].as_str().unwrap()).into();
    }
    let saved = encode(&bots);
    assert_eq!(saved.len(), 128_896);
    assert_eq!(post(saved.clone(), AUTH, ORIGIN).await, StatusCode::OK);
    let mut boundary = saved;
    boundary.resize(131_072, b' '); // JSON trailing whitespace also counts on the wire.
    assert_eq!(post(boundary.clone(), AUTH, ORIGIN).await, StatusCode::OK);
    boundary.push(b' ');
    assert_eq!(
        post(boundary.clone(), AUTH, ORIGIN).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        post(boundary.clone(), "wrong", ORIGIN).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(boundary, AUTH, "http://other.test").await,
        StatusCode::FORBIDDEN
    );

    bots[0]["main"] = false.into();
    bots.push(
        json!({"id":"bot-25", "name":"Bot 25", "instructions":"x".repeat(5100), "main":true}),
    );
    assert_eq!(
        post(encode(&bots), AUTH, ORIGIN).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let before = directory().await;
    assert_eq!(before["bots"].as_array().unwrap().len(), 26);
    assert_eq!(before["main"], "bot-0");

    // The promotion commits first. Every omitted peer survives each upsert and its retry.
    for batch in [&bots[25..], &bots[..25], &bots[..25]] {
        assert_eq!(post(encode(batch), AUTH, ORIGIN).await, StatusCode::OK);
        let directory = directory().await;
        assert_eq!(directory["main"], "bot-25");
        let listed = directory["bots"].as_array().unwrap();
        assert_eq!(listed.len(), 27);
        assert!(listed.contains(&original["bots"][0]));
        assert_eq!(directory["settings"], original["settings"]);
    }
    let after = directory().await;
    for bot in bots {
        let saved = after["bots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|saved| saved["id"] == bot["id"])
            .unwrap();
        assert_eq!(saved["instructions"], bot["instructions"]);
    }
}

#[test]
fn sleeping_migrates_and_survives_reopen() {
    use crate::{bots, history};
    use rusqlite::Connection;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workspace.sqlite3");
    let db = Connection::open(&path).unwrap();
    for sql in &history::migrations()[..96] { db.execute_batch(sql).unwrap(); }
    db.execute("INSERT INTO bots(id,name,agent_name,takes_messages,created_ms,updated_ms)
                VALUES ('owner','Owner','owner',0,1,1)", []).unwrap();
    history::migrate(&db, None).unwrap();
    let bot = bots::one(&db, "owner").unwrap().unwrap();
    assert!(!bot.sleeping);
    bots::testing::set_sleeping(&db, &bot, true, 2).unwrap();
    drop(db);
    let db = Connection::open(path).unwrap();
    let partial = bots::Registration { id: bot.id, name: Some("Renamed".into()), ..Default::default() };
    let saved = bots::register(&db, &partial, 3).unwrap().unwrap().0;
    assert!(saved.sleeping && !saved.takes_messages && saved.takes_initiative);
}

#[test]
fn sleeping_cold_launch_keeps_standing_instructions_after_wake() {
    use crate::{bots, person_profile};
    let (temp, history) = bots::testing::journal(&["Owner"]);
    let bot = bots::testing::bot(&history, "Owner");
    let w = super::job_delivery::workspace(temp.path(), history);
    let note = || bots::launch_note(&w, &bot.agent_name).unwrap().unwrap().1;
    let prompt = || person_profile::prompt(&w.history, &bot.agent_name, "Direct question".into()).unwrap().text;
    let standing = note();
    bots::testing::set_sleeping(&w.history.db().unwrap(), &bot, true, 1).unwrap();
    assert_eq!(note(), standing);
    assert!(!standing.contains(bots::notes::SLEEP_NOTE));
    assert!(prompt().contains(bots::notes::SLEEP_NOTE));
    bots::testing::set_sleeping(&w.history.db().unwrap(), &bot, false, 2).unwrap();
    assert_eq!(note(), standing);
    assert!(!prompt().contains(bots::notes::SLEEP_NOTE));
}

#[tokio::test]
async fn sleeping_accepts_direct_tasks_and_skips_warm_and_queued_wakes() {
    use super::job_delivery::{AUTH, ORIGIN, FakeCore, TestApi, drain, session, workspace};
    use crate::{bots, warm};
    use serde_json::json;
    let (temp, history) = bots::testing::journal(&["Owner"]);
    let bot = bots::testing::bot(&history, "Owner");
    let terminal = session(&history, &bot.id, "t1", 42, "idle");
    let w = workspace(temp.path(), history);
    let core = FakeCore::start(&w.core.0);
    core.agents(vec![terminal]);
    let api = TestApi::start(temp.path(), &w);
    bots::write(&w.history, |ctx| {
        bots::rules::post(ctx, bots::rules::Post { bot: &bot.id, text: "Background", cause: "note", ..Default::default() })?;
        bots::testing::set_sleeping(ctx.db, &bot, true, ctx.now)
    }).unwrap();
    assert!(warm::start(&w.history, "core", &bot.agent_name, None, "{}", "", &[]).unwrap().is_none());
    drain(&w).await;
    assert!(core.writes().is_empty());
    let response = api.client.post(format!("{ORIGIN}/api/agents/t1/42/messages")).bearer_auth(AUTH)
        .header("Origin", ORIGIN).header(crate::DIRECT_SEND_HEADER, crate::DIRECT_SEND_VERSION)
        .header("Content-Type","application/json").body(json!({"text":"Direct question","expected_core":"core"}).to_string()).send().await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK, "{}", response.text().await.unwrap());
    let writes = core.writes();
    assert_eq!(writes.len(), 1);
    let prompt = writes[0].to_string();
    assert!(prompt.contains("Direct question") && prompt.contains(bots::notes::SLEEP_NOTE));
    assert!(bots::one(&w.history.db().unwrap(), &bot.id).unwrap().unwrap().sleeping);
}
