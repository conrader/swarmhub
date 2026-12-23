//! Legacy sessions mask saved tokens. Vault-enabled bot chats stage recognized credentials before delivery.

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
        .header("content-type", "application/json")
        .body(json!({ "text": text }).to_string())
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

#[tokio::test]
async fn chat_passcode_to_vault_requires_person_save_and_separate_access() {
    use crate::vault;
    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (tmp, history) = testing::journal(&["Infra"]);
    let mut w = workspace(tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let agent = session(&w.history, "infra-id", "t7", 42, "idle");
    let vault = vault::Vault::fixture();
    let token = vault.bot_session(agent["labels"]["swarmhub.launch"].as_str().unwrap(), "Infra", Some("infra-id")).unwrap();
    core.agents(vec![agent]);
    w.vault = Some(vault);
    vault::listen(w.clone()).unwrap();
    let api = TestApi::start(tmp.path(), &w);
    let post = |path: &str, body: Value| api.client.post(format!("{ORIGIN}{path}"))
        .bearer_auth(AUTH).header("origin", ORIGIN).header("content-type", "application/json")
        .body(body.to_string()).send();
    let response = post("/api/agents/t7/42/messages", json!({
        "text": "passcode for revolut - 004912 remember this"
    })).await.unwrap();
    assert!(response.status().is_success());
    let writes = core.writes();
    let prompt = writes[0]["text"].as_str().unwrap();
    assert!(!prompt.contains("004912"));
    let id = prompt.split_once("--from-chat ").unwrap().1.split_whitespace().next().unwrap();
    let call = async |action: Value| {
        let mut socket = BufReader::new(tokio::net::UnixStream::connect(
            w.history.file().with_file_name("vault.sock")).await.unwrap());
        let message = json!({"session":token,"action":action});
        socket.get_mut().write_all(format!("{message}\n").as_bytes()).await.unwrap();
        let mut reply = String::new();
        socket.read_line(&mut reply).await.unwrap();
        serde_json::from_str::<Value>(&reply).unwrap()
    };
    let name = "REVOLUT_PASSCODE";
    let propose = json!({"Propose":{"name":name,"source":{"Chat":id}}});
    assert_eq!(call(propose.clone()).await, json!({"Status":"pending"}));
    assert_eq!(call(propose).await, json!({"Status":"unavailable"}));
    let pending = api.status("/api/vault/requests").await;
    assert_eq!(pending[0]["proposal"], true);
    assert_eq!(pending[0]["needs_value"], false);
    assert_eq!(pending[0]["can_allow_permanently"], false);
    assert!(!pending.to_string().contains("004912"));
    assert_eq!(api.status("/api/vault").await["entries"], json!([]));
    let exec = json!({"Exec":{"names":[name]}});
    assert_eq!(call(exec.clone()).await, "Denied");
    let path = format!("/api/vault/requests/{}", pending[0]["id"].as_str().unwrap());
    for bad in [json!({"action":"save"}), json!({"action":"allow_permanently"}),
        json!({"action":"accept_proposal","value":"substitution"})] {
        assert!(!post(&path, bad).await.unwrap().status().is_success());
    }
    assert!(post(&path, json!({"action":"accept_proposal"})).await.unwrap().status().is_success());
    assert_eq!(api.status("/api/vault").await["entries"][0]["name"], name);
    assert_eq!(call(json!({"Status":{"name":name}})).await, json!({"Status":"saved"}));
    assert_eq!(call(exec).await, "Denied");
    let vault = w.vault.as_ref().unwrap();
    assert_eq!(vault.lookup(&w.history, name).unwrap().as_deref(), Some("004912"));
    let stdin = json!({"Propose":{"name":"REPORTS_PIN","source":{"Stdin":"034985"}}});
    assert_eq!(call(stdin).await, json!({"Status":"pending"}));
    let pending = api.status("/api/vault/requests").await;
    assert!(!pending.to_string().contains("034985"));
    assert_eq!(pending[0]["label"], "Value supplied by the agent");
    let path = format!("/api/vault/requests/{}", pending[0]["id"].as_str().unwrap());
    assert!(post(&path, json!({"action":"cancel"})).await.unwrap().status().is_success());
    assert!(vault.lookup(&w.history, "REPORTS_PIN").unwrap().is_none());
    let db = w.history.db().unwrap();
    let playbook = crate::bots::playbooks::match_turn(&db, "infra-id", "Login to Revolut", &[]).unwrap();
    assert!(playbook.contains(name) && !playbook.contains(id) && !playbook.contains("004912"));
    for table in ["journal", "bot_history", "bot_outbox"] {
        let count: i64 = db.query_row(&format!("SELECT count(*) FROM {table} WHERE instr(text,'004912')>0 OR instr(text,?1)>0"), [id], |r| r.get(0)).unwrap();
        assert_eq!(count, 0, "{table}");
    }
}

#[tokio::test]
async fn vault_socket_rebind_preserves_live_core_credentials_and_rechecks_liveness() {
    use crate::vault;
    use std::{fs, os::unix::fs::PermissionsExt};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (tmp, history) = testing::journal(&["Infra"]);
    let mut w = workspace(tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let mut agent = session(&w.history, "infra-id", "t7", 42, "idle");
    let key = tmp.path().join("vault-key");
    fs::write(&key, "ab".repeat(32)).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let vault = vault::Vault::from_file(&key, w.history.file()).unwrap();
    let launch = agent["labels"]["swarmhub.launch"].as_str().unwrap();
    let token = vault.bot_session(launch, "Infra", Some("infra-id")).unwrap();
    agent["labels"]["swarmhub.vault_kid"] = json!(vault.session_key_id().unwrap());
    core.agents(vec![agent.clone()]);
    w.vault = Some(vault);
    let socket = w.history.file().with_file_name("vault.sock");
    let status = async || {
        let mut stream = BufReader::new(tokio::net::UnixStream::connect(&socket).await.unwrap());
        let message = json!({"session":token,"action":{"Status":{"name":"REPORTS"}}});
        stream.get_mut().write_all(format!("{message}\n").as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_line(&mut reply).await.unwrap();
        serde_json::from_str::<serde_json::Value>(&reply).unwrap()
    };
    vault::listen(w.clone()).unwrap();
    assert_eq!(status().await, json!({"Status":"unavailable"})); // no approval

    let slot = tmp.path().join("vault-key.grants/session-signing-v1");
    fs::set_permissions(&slot, fs::Permissions::from_mode(0o644)).unwrap();
    w.vault = Some(vault::Vault::from_file(&key, w.history.file()).unwrap());
    vault::listen(w.clone()).unwrap();
    assert_eq!(status().await, "Unavailable"); // signer unavailable, not an invalid credential
    fs::set_permissions(&slot, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(status().await, json!({"Status":"unavailable"}));
    agent["labels"]["swarmhub.vault_kid"] = json!("different");
    core.agents(vec![agent]);
    assert_eq!(status().await, "Inactive");
    core.agents(vec![]);
    assert_eq!(status().await, "Inactive");
}

#[tokio::test]
async fn vault_outage_keeps_roster_boolean_and_recovery_retries_the_signer() {
    use crate::vault::Vault;
    use std::{fs, os::unix::fs::PermissionsExt};

    let (tmp, history) = testing::journal(&["Infra"]);
    let mut w = workspace(tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let mut agent = session(&w.history, "infra-id", "t7", 42, "idle");
    w.history.db().unwrap().execute(
        "UPDATE journal SET parent_bot_id='infra-id' WHERE launch_key=?1",
        [agent["labels"]["swarmhub.launch"].as_str().unwrap()],
    ).unwrap();
    agent["labels"]["swarmhub.vault_kid"] = json!("old-key");
    core.agents(vec![agent]);

    let key = tmp.path().join("vault-key");
    fs::write(&key, "ab".repeat(32)).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let original = Vault::from_file(&key, w.history.file()).unwrap();
    let slot = tmp.path().join("vault-key.grants/session-signing-v1");
    fs::set_permissions(&slot, fs::Permissions::from_mode(0o644)).unwrap();
    w.vault = Some(Vault::from_file(&key, w.history.file()).unwrap());
    let api = TestApi::start(tmp.path(), &w);
    let roster = api.status("/api/workspace").await;
    assert_eq!(roster["agents"][0]["vault_session_stale"], false);

    let recover = || api.client.post(format!("{ORIGIN}/api/vault/recover-session"))
        .bearer_auth(AUTH).header("origin", ORIGIN).header("content-type", "application/json")
        .body(json!({
            "core":"core", "bot":"infra-id", "target":{"address":"t7","created_ms":42}
        }).to_string()).send();
    assert_eq!(recover().await.unwrap().status(), reqwest::StatusCode::CONFLICT);
    assert!(core.writes().is_empty());

    fs::set_permissions(&slot, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(recover().await.unwrap().status(), reqwest::StatusCode::OK);
    assert_eq!(w.vault.as_ref().unwrap().session_key_id(), original.session_key_id());
    assert_eq!(core.writes()[0]["method"], "terminal.kill");
}

#[tokio::test]
async fn vault_reveal_is_person_only_no_store_and_preserves_bot_masking() {
    use crate::vault;
    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (tmp, history) = testing::journal(&["Infra"]);
    let mut w = workspace(tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let agent = session(&w.history, "infra-id", "t7", 42, "idle");
    let vault = vault::Vault::fixture();
    let bot_token = vault
        .bot_session(
            agent["labels"]["swarmhub.launch"].as_str().unwrap(),
            "Infra",
            Some("infra-id"),
        )
        .unwrap();
    core.agents(vec![agent]);
    w.vault = Some(vault);
    vault::listen(w.clone()).unwrap();
    let api = TestApi::start(tmp.path(), &w);

    let secret_name = "My API Key";
    let secret_value = "synthetic-reveal-secret-42";

    let create = api
        .client
        .post(format!("{ORIGIN}/api/vault"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header("content-type", "application/json")
        .body(json!({ "name": secret_name, "value": secret_value }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    // Person-authenticated POST with valid Origin succeeds with Cache-Control: no-store.
    let revealed = api
        .client
        .post(format!("{ORIGIN}/api/vault/secrets/My%20API%20Key/reveal"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .send()
        .await
        .unwrap();
    assert_eq!(revealed.status(), reqwest::StatusCode::OK);
    let cache_control = revealed
        .headers()
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        cache_control.contains("no-store"),
        "expected Cache-Control: no-store, got {cache_control:?}"
    );
    let body: Value = serde_json::from_str(&revealed.text().await.unwrap()).unwrap();
    assert_eq!(body, json!({ "name": secret_name, "value": secret_value }));

    // GET must not be allowed so prefetch/history cannot trigger a reveal.
    let get_attempt = api
        .client
        .get(format!("{ORIGIN}/api/vault/secrets/My%20API%20Key/reveal"))
        .bearer_auth(AUTH)
        .send()
        .await
        .unwrap();
    assert_eq!(get_attempt.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);

    // Missing secret returns 404.
    let missing = api
        .client
        .post(format!("{ORIGIN}/api/vault/secrets/NON_EXISTENT/reveal"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    // Invalid names return 422 (Failure::Input).
    for bad in ["bad!name", "%20LEADING"] {
        let invalid = api
            .client
            .post(format!("{ORIGIN}/api/vault/secrets/{bad}/reveal"))
            .bearer_auth(AUTH)
            .header("origin", ORIGIN)
            .send()
            .await
            .unwrap();
        assert_eq!(
            invalid.status(),
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}"
        );
    }

    // Unauthenticated request returns 401.
    let unauth = api
        .client
        .post(format!("{ORIGIN}/api/vault/secrets/My%20API%20Key/reveal"))
        .header("origin", ORIGIN)
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Bad Origin returns 403.
    let bad_origin = api
        .client
        .post(format!("{ORIGIN}/api/vault/secrets/My%20API%20Key/reveal"))
        .bearer_auth(AUTH)
        .header("origin", "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), reqwest::StatusCode::FORBIDDEN);

    // Bot CLI and vault socket still cannot reveal or exec without approval.
    assert!(!vault::USAGE.to_ascii_lowercase().contains("reveal"));
    let mut socket = BufReader::new(
        tokio::net::UnixStream::connect(w.history.file().with_file_name("vault.sock"))
            .await
            .unwrap(),
    );
    let exec_msg = json!({"session": bot_token, "action": {"Exec": {"names": [secret_name]}}});
    socket
        .get_mut()
        .write_all(format!("{exec_msg}\n").as_bytes())
        .await
        .unwrap();
    let mut reply = String::new();
    socket.read_line(&mut reply).await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&reply).unwrap(), "Unavailable");
    assert!(!reply.contains(secret_value));
}
