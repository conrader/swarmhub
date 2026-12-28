use super::*;
use crate::{
    bots::Bot,
    history::{self, History},
    project_notes::embedder::{EmbedError, EmbedFuture, EmbedMode, Embedder, HttpEmbedder, encode_f16_le},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) fn temp_history() -> (TempDir, History) {
    let dir = TempDir::new().expect("tempdir");
    let history = History::open_at(&dir.path().join("data")).expect("open history");
    (dir, history)
}

pub(super) fn insert_bot(db: &Connection, id: &str, name: &str, agent_name: &str) {
    db.execute(
        "INSERT INTO bots (id, name, agent_name, template, model, instructions, created_ms, updated_ms)
         VALUES (?1, ?2, ?3, 'claude', 'sonnet', 'be helpful', 1000, 1000)",
        params![id, name, agent_name],
    )
    .expect("insert bot");
}

pub(super) fn insert_launch(
    db: &Connection,
    launch_key: &str,
    core_id: &str,
    address: &str,
    created_ms: i64,
    agent: &str,
    task_text: &str,
    at_ms: i64,
) -> i64 {
    db.execute(
        "INSERT INTO journal (launch_key, core_id, address, created_ms, agent, kind, state, text, task_origin, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, 'task', 'sent', ?6, 'user', ?7)",
        params![launch_key, core_id, address, created_ms, agent, task_text, at_ms],
    )
    .expect("insert launch");
    db.last_insert_rowid()
}

pub(super) fn insert_reply(
    db: &Connection,
    launch_key: &str,
    core_id: &str,
    address: &str,
    created_ms: i64,
    agent: &str,
    reply_text: &str,
    at_ms: i64,
    linked_task_id: Option<i64>,
) -> i64 {
    db.execute(
        "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, 'reply', 'received', ?6, 'Agent', ?7)",
        params![launch_key, core_id, address, created_ms, agent, reply_text, at_ms],
    )
    .expect("insert reply");
    let reply_id = db.last_insert_rowid();
    if let Some(tid) = linked_task_id {
        db.execute(
            "INSERT OR IGNORE INTO journal_reply_links (reply_id, task_id) VALUES (?1, ?2)",
            params![reply_id, tid],
        )
        .expect("link reply");
    }
    reply_id
}

fn fake_bot(id: &str, name: &str, agent_name: &str) -> Bot {
    Bot {
        id: id.to_owned(),
        name: name.to_owned(),
        agent_name: agent_name.to_owned(),
        main: false,
        template: "claude".into(),
        model: "sonnet".into(),
        instructions: String::new(),
        projects: Vec::new(),
        may_message: true,
        takes_messages: true,
        takes_initiative: true,
        sleeping: false,
        notifications: true,
        fallback: false,
        noted_launch: None,
        read_through: 0,
        created_ms: 1000,
        updated_ms: 1000,
        revision: 0,
    }
}

#[test]
fn migration_v172_is_idempotent_and_creates_schema_and_fts_triggers() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();

    let version: usize = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, history::latest_version());
    assert!(version >= 172);

    // Re-running migration must be completely idempotent.
    history::migrate(&db, None).unwrap();
    let version_after: usize = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version_after, version);

    for table in ["bot_episodes", "bot_episodes_fts", "bot_episode_chunks"] {
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
                [table],
                |r| r.get(0),
            )
            .unwrap();
        assert!(exists, "missing table {table}");
    }

    // Verify FTS insert + Polish `ł` folding + cascade delete when bot is deleted.
    insert_bot(&db, "bot-oskar", "Oskar", "reactor-c6a4a9");
    let ep = ingest::insert_episode(
        &db,
        "bot-oskar",
        "turn_pair",
        None,
        None,
        Some("user"),
        1_700_000_000_000,
        None,
        "Płatność faktury Łódź",
        "Ustaliliśmy że płatność za Łódź zostanie wykonana w piątek przez bank.",
        DEFAULT_MAX_BOT_STORAGE_BYTES,
    )
    .unwrap()
    .expect("episode inserted");

    // Polish query without diacritics (`platnosc lodz`) must hit via FTS5 `ł -> l` + `remove_diacritics 2`.
    let fts_hits: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM bot_episodes_fts f
             JOIN bot_episodes e ON e.id = f.rowid
             WHERE bot_episodes_fts MATCH '\"platnosc\"* AND \"lodz\"*' AND e.bot_id = 'bot-oskar'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_hits, 1);

    // Deleting the bot must cascade-delete bot_episodes and clean bot_episodes_fts via trigger.
    db.execute("DELETE FROM bots WHERE id = 'bot-oskar'", [])
        .unwrap();
    let ep_left: i64 = db
        .query_row("SELECT COUNT(*) FROM bot_episodes WHERE id = ?1", [ep], |r| r.get(0))
        .unwrap();
    assert_eq!(ep_left, 0);
    let fts_left: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM bot_episodes_fts WHERE bot_episodes_fts MATCH '\"lodz\"*'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_left, 0);
}

#[test]
fn ingestion_distills_envelopes_strips_raw_tool_logs_and_redacts_secrets() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    insert_bot(&db, "bot-oskar", "Oskar", "reactor-c6a4a9");

    // Fixtures are built from pieces, so the release privacy gate does not take them for real secrets.
    let fake_openai_key = concat!("sk", "-proj-", "SuperSecretTokenValue999999999999");
    let fake_github_token = concat!("gh", "p_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789");
    let fake_rotation_key = concat!("sk", "-proj-", "RotationSecret98765432109876543210");

    // 1. Envelope unwrapping + raw tool log stripping + secret redaction.
    let task_text = format!(
        "Please check invoice 42 with api_key={fake_openai_key}\n```stdout\nRAW_TOOL_DUMP_SHOULD_NOT_BE_STORED\n```\nConfirm payout date."
    );
    let wrapped_task = crate::profiles::launch_message(
        &task_text,
        "Long standing instructions that must never be indexed.",
    )
    .unwrap();
    let launch_id = insert_launch(
        &db,
        "lk-oskar-1",
        "core1",
        "t1",
        100,
        "reactor-c6a4a9",
        &wrapped_task,
        1_700_000_000_000,
    );
    let reply_text = format!(
        "Confirmed payout for invoice 42 on Monday. Also scrubbed token {fake_github_token} and hasło: TajneHaslo2026!\n```tool\nINTERNAL_TOOL_STDOUT_SECRET_BLOAT\n```"
    );
    let reply_id = insert_reply(
        &db,
        "lk-oskar-1",
        "core1",
        "t1",
        100,
        "reactor-c6a4a9",
        &reply_text,
        1_700_000_010_000,
        Some(launch_id),
    );

    let ep_id = ingest::ingest_journal_reply_inner(&db, reply_id, false, None, DEFAULT_MAX_BOT_STORAGE_BYTES)
        .unwrap()
        .expect("distilled turn_pair ingested");

    let (title, body): (String, String) = db
        .query_row(
            "SELECT title, body FROM bot_episodes WHERE id = ?1",
            [ep_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();

    // Must contain distilled content, NO standing instructions, NO raw tool dumps, NO secrets.
    assert!(body.contains("invoice 42"), "body={body}");
    assert!(body.contains("Confirm payout date"), "body={body}");
    assert!(!body.contains("Long standing instructions"), "envelope leaked");
    assert!(!body.contains("RAW_TOOL_DUMP_SHOULD_NOT_BE_STORED"), "stdout leaked");
    assert!(!body.contains("INTERNAL_TOOL_STDOUT_SECRET_BLOAT"), "tool log leaked");
    for secret in [fake_openai_key, fake_github_token, "TajneHaslo2026!"] {
        assert!(!body.contains(secret), "secret leaked in body: {secret}");
        assert!(!title.contains(secret), "secret leaked in title: {secret}");
        // Verify secret is also completely absent from FTS5 index!
        let fts_leak: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM bot_episodes_fts WHERE bot_episodes_fts MATCH ?1",
                [format!("\"{}\"", secret.replace('"', "\"\""))],
                |r| r.get(0),
            )
            .unwrap_or(0);
        assert_eq!(fts_leak, 0, "secret leaked in FTS5: {secret}");
    }

    // 2. Short ack (<24 chars) must be skipped.
    let short_reply = insert_reply(
        &db,
        "lk-oskar-1",
        "core1",
        "t1",
        100,
        "reactor-c6a4a9",
        "Got it, thanks!",
        1_700_000_020_000,
        Some(launch_id),
    );
    assert_eq!(
        ingest::ingest_journal_reply_inner(&db, short_reply, false, None, DEFAULT_MAX_BOT_STORAGE_BYTES)
            .unwrap(),
        None
    );

    // 3. Routine short system/cron tick (<120 chars) must be skipped.
    db.execute(
        "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, task_origin, at_ms)
         VALUES ('core1', 't1', 100, 'reactor-c6a4a9', 'task', 'sent', '[From SwarmHub] heartbeat tick', 'system', 1700000025000)",
        [],
    )
    .unwrap();
    let sys_task = db.last_insert_rowid();
    let sys_reply = insert_reply(
        &db,
        "lk-oskar-1",
        "core1",
        "t1",
        100,
        "reactor-c6a4a9",
        "Heartbeat acknowledged, all queues green.",
        1_700_000_026_000,
        Some(sys_task),
    );
    assert_eq!(
        ingest::ingest_journal_reply_inner(&db, sys_reply, false, None, DEFAULT_MAX_BOT_STORAGE_BYTES)
            .unwrap(),
        None
    );

    // 4. Rotation summary ingestion + idempotency.
    let rotation_handoff = format!(
        "# Conversation so far\nDecided to deploy Reactor v4.2 on Thursday after QA sign-off. Never leak {fake_rotation_key}."
    );
    db.execute(
        "INSERT INTO bot_context_rotations (launch, bot, handoff, at_ms) VALUES (?1, 'bot-oskar', ?2, 1700000050000)",
        params![launch_id, rotation_handoff],
    )
    .unwrap();
    let rot_ep = ingest::ingest_rotation_by_launch_key(&db, "lk-oskar-1")
        .unwrap()
        .expect("rotation ingested");
    let rot_body: String = db
        .query_row("SELECT body FROM bot_episodes WHERE id = ?1", [rot_ep], |r| r.get(0))
        .unwrap();
    assert!(rot_body.contains("Reactor v4.2"));
    assert!(!rot_body.contains(fake_rotation_key));
    // Re-ingesting same rotation is idempotent.
    assert_eq!(
        ingest::ingest_rotation_by_launch_key(&db, "lk-oskar-1").unwrap(),
        None
    );

    // 5. Helper replies must NEVER be ingested as bot episodes.
    let helper_launch = insert_launch(
        &db,
        "lk-helper-1",
        "core1",
        "t9",
        200,
        "fix-c6a4a9",
        "Run helper task",
        1_700_000_060_000,
    );
    db.execute(
        "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model) VALUES (?1, 'lk-oskar-1', 'fix', 'medium', 'claude', 'sonnet')",
        [helper_launch],
    )
    .unwrap();
    let helper_reply = insert_reply(
        &db,
        "lk-helper-1",
        "core1",
        "t9",
        200,
        "fix-c6a4a9",
        "This is a long helper final reply that must not pollute parent bot episodic memory.",
        1_700_000_061_000,
        Some(helper_launch),
    );
    assert_eq!(
        ingest::ingest_journal_reply_inner(&db, helper_reply, false, None, DEFAULT_MAX_BOT_STORAGE_BYTES)
            .unwrap(),
        None
    );
}

#[test]
fn lru_eviction_enforces_per_bot_storage_cap_and_vector_cache_cap() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    insert_bot(&db, "bot-oskar", "Oskar", "reactor-c6a4a9");

    // Cap small enough to hold ~2 episodes (~750 B each), forcing LRU eviction on the 3rd.
    let cap_bytes = 1_800;
    let body1 = format!("First episode alpha-unique-token-1 {}", "a".repeat(520));
    let body2 = format!("Second episode beta-unique-token-2 {}", "b".repeat(520));
    let body3 = format!("Third episode gamma-unique-token-3 {}", "c".repeat(520));

    let ep1 = ingest::insert_episode(
        &db,
        "bot-oskar",
        "turn_pair",
        None,
        None,
        Some("user"),
        1_000,
        None,
        "Episode 1",
        &body1,
        cap_bytes,
    )
    .unwrap()
    .unwrap();

    let _ep2 = ingest::insert_episode(
        &db,
        "bot-oskar",
        "turn_pair",
        None,
        None,
        Some("user"),
        2_000,
        None,
        "Episode 2",
        &body2,
        cap_bytes,
    )
    .unwrap()
    .unwrap();

    // Mark ep1 as recently accessed (LRU touch) so ep2 becomes the least-recently-used victim!
    search::touch_accessed(&db, "bot-oskar", &[ep1], 5_000).unwrap();

    let ep3 = ingest::insert_episode(
        &db,
        "bot-oskar",
        "turn_pair",
        None,
        None,
        Some("user"),
        3_000,
        None,
        "Episode 3",
        &body3,
        cap_bytes,
    )
    .unwrap()
    .unwrap();

    let total = ingest::bot_storage_bytes(&db, "bot-oskar").unwrap();
    assert!(total <= cap_bytes, "storage {total} exceeded cap {cap_bytes}");

    let remaining: Vec<i64> = db
        .prepare("SELECT id FROM bot_episodes WHERE bot_id = 'bot-oskar' ORDER BY id ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    // ep2 was LRU (last_accessed_ms=2000 < ep3=3000 < ep1=5000), so ep2 MUST be evicted while ep1 & ep3 survive!
    assert_eq!(remaining, vec![ep1, ep3]);

    // Verify evicted ep2 is also gone from FTS5!
    let fts_ep2: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM bot_episodes_fts WHERE bot_episodes_fts MATCH '\"beta\"*'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_ep2, 0);

    // Verify 90-day TTL pruning removes expired rows.
    let now_ms = 100 * 86_400_000_i64;
    let pruned = ingest::prune_expired_episodes(&db, now_ms, 90).unwrap();
    assert_eq!(pruned, 2);

    // Verify in-memory BoundedVectorLru strictly caps RAM usage and evicts LRU bots.
    let mut cache = search::BoundedVectorLru::new(100);
    let idx_a = search::BotVectorIndex::load(&db, "bot-a").unwrap();
    assert_eq!(idx_a.byte_size(), 0);
    cache.put("bot-a".into(), idx_a);
    assert_eq!(cache.len(), 1);
    assert!(cache.total_bytes() <= 100);
}

async fn spawn_mock_ollama_server(
    expected_dim: usize,
    saw_keep_alive: Arc<AtomicBool>,
    call_count: Arc<AtomicUsize>,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock embed server");
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let saw_ka = saw_keep_alive.clone();
            let calls = call_count.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let mut total = 0usize;
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = match stream.read(&mut buf[total..]).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    total += n;
                    if header_end.is_none()
                        && let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(he) = header_end
                        && total >= he + content_len
                    {
                        break;
                    }
                }
                let he = header_end.unwrap_or(0);
                let req_body = &buf[he..he + content_len];
                let parsed: Value = serde_json::from_slice(req_body).unwrap_or_else(|_| json!({}));
                if parsed.get("keep_alive").is_some() {
                    saw_ka.store(true, Ordering::SeqCst);
                }
                calls.fetch_add(1, Ordering::SeqCst);
                let inputs = parsed
                    .get("input")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut embeddings = Vec::with_capacity(inputs.len());
                for item in inputs {
                    let s = item.as_str().unwrap_or("").to_ascii_lowercase();
                    // Deterministic orthogonal semantic space:
                    // - "quantum" / "qubit" / "photonic" -> axis 0
                    // - "billing" / "invoice" / "faktura" -> axis 1
                    // - otherwise -> axis 2
                    let mut v = vec![0.0f32; expected_dim];
                    if s.contains("quantum") || s.contains("qubit") || s.contains("photonic") {
                        v[0] = 1.0;
                    } else if s.contains("billing") || s.contains("invoice") || s.contains("faktura") {
                        v[1] = 1.0;
                    } else {
                        v[2] = 1.0;
                    }
                    embeddings.push(v);
                }
                let resp_body = serde_json::to_vec(&json!({ "embeddings": embeddings })).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&resp_body).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    format!("http://127.0.0.1:{}/api/embed", addr.port())
}

static EMBED_TEST_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

pub(super) fn embed_test_lock() -> &'static tokio::sync::Mutex<()> {
    EMBED_TEST_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[tokio::test]
async fn caller_scoped_memory_search_isolation_fts_fallback_and_hybrid_mock_embedder() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let now_ms = 1_750_000_000_000_i64;
    {
        let db = history.db().unwrap();
        insert_bot(&db, "bot-oskar", "Oskar", "reactor-c6a4a9");
        insert_bot(&db, "bot-leon", "Leon", "dmt-801d2d");
        insert_bot(&db, "bot-infra", "Infra", "infra-999999");

        insert_launch(&db, "lk-oskar", "c1", "t1", 10, "reactor-c6a4a9", "hi", now_ms - 10_000);
        insert_launch(&db, "lk-leon", "c1", "t2", 10, "dmt-801d2d", "hi", now_ms - 10_000);
        insert_launch(&db, "lk-infra", "c1", "t3", 10, "infra-999999", "hi", now_ms - 10_000);

        // Helper under Oskar inherits Oskar's read scope.
        let h_launch = insert_launch(&db, "lk-oskar-helper", "c1", "t4", 10, "helper-c6a4a9", "help", now_ms - 5_000);
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model) VALUES (?1, 'lk-oskar', 'helper', 'medium', 'claude', 'sonnet')",
            [h_launch],
        )
        .unwrap();

        // Oskar episodes: one recent (1d ago), one older (45d ago), one semantic-only ("photonic").
        ingest::insert_episode(
            &db,
            "bot-oskar",
            "turn_pair",
            None,
            None,
            Some("user"),
            now_ms - 1 * 86_400_000,
            Some("lk-oskar"),
            "Reactor billing decision (recent)",
            "Recent Reactor billing policy approved for Q4 settlement with 14-day net terms.",
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .unwrap();
        ingest::insert_episode(
            &db,
            "bot-oskar",
            "turn_pair",
            None,
            None,
            Some("user"),
            now_ms - 45 * 86_400_000,
            Some("lk-oskar"),
            "Reactor billing decision (older)",
            "Older Reactor billing policy approved for Q2 settlement with 30-day net terms.",
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .unwrap();
        ingest::insert_episode(
            &db,
            "bot-oskar",
            "rotation_summary",
            None,
            None,
            Some("system"),
            now_ms - 2 * 86_400_000,
            Some("lk-oskar"),
            "Session rotation 2026-12-17",
            "Photonic waveguide calibration finished at 99.4% fidelity on bench 3.",
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .unwrap();

        // Leon episode containing a secret-to-Leon unique phrase that Oskar must NEVER see.
        ingest::insert_episode(
            &db,
            "bot-leon",
            "turn_pair",
            None,
            None,
            Some("user"),
            now_ms - 3_600_000,
            Some("lk-leon"),
            "DMT confidential pricing",
            "Exclusive DMT zebra-monolith-7712 contract price is 42000 EUR for Leon only.",
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .unwrap();
    }

    // 1. Strict MCP argument validation rejects `bot_id` parameter (server-enforced isolation).
    assert!(SearchCommand::parse_mcp(&json!({"query": "billing", "bot_id": "bot-leon"})).is_err());
    assert!(SearchCommand::parse_mcp(&json!({"query": ""})).is_err());
    assert!(SearchCommand::parse_mcp(&json!({"query": "ok", "limit": 99})).is_err());

    // 2. Non-pilot bot (`Infra`) is rejected cleanly.
    let infra_cmd = SearchCommand::parse_mcp(&json!({"query": "billing"})).unwrap();
    let infra_err = bot_command_async_with_embedder(&history, "lk-infra", infra_cmd, None)
        .await
        .unwrap_err();
    assert!(infra_err.contains("not enabled"));

    // 3. Cross-bot isolation (FTS5-only fallback when embedder is None):
    // Oskar searching Leon's unique phrase gets ZERO hits.
    let cross_cmd = SearchCommand::parse_mcp(&json!({"query": "zebra-monolith-7712"})).unwrap();
    let oskar_cross: Value = serde_json::from_str(
        &bot_command_async_with_embedder(&history, "lk-oskar", cross_cmd.clone(), None)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(oskar_cross["hits"].as_array().unwrap().len(), 0);
    assert_eq!(oskar_cross["meta"]["bot_id"], "bot-oskar");
    assert_eq!(oskar_cross["meta"]["layer"], "episodic");
    assert_eq!(oskar_cross["meta"]["authority"], "non_canonical_working_memory");

    // Leon searching the same phrase gets his own hit!
    let leon_own: Value = serde_json::from_str(
        &bot_command_async_with_embedder(&history, "lk-leon", cross_cmd, None)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(leon_own["hits"].as_array().unwrap().len(), 1);
    assert_eq!(leon_own["meta"]["bot_id"], "bot-leon");

    // 4. Recency decay (14-day half-life): recent billing episode outranks 45-day-old episode.
    let billing_cmd = SearchCommand::parse_mcp(&json!({"query": "Reactor billing policy"})).unwrap();
    let oskar_billing = search::search_for_bot(&history, "bot-oskar", &billing_cmd, None, now_ms)
        .await
        .unwrap();
    assert_eq!(oskar_billing.hits.len(), 2);
    assert!(oskar_billing.hits[0].title.contains("recent"));
    assert!(oskar_billing.hits[0].score > oskar_billing.hits[1].score);

    // Helper under Oskar inherits Oskar's episodic read scope (and still cannot read Leon).
    let helper_res: Value = serde_json::from_str(
        &bot_command_async_with_embedder(&history, "lk-oskar-helper", billing_cmd.clone(), None)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(helper_res["meta"]["bot_id"], "bot-oskar");
    assert_eq!(helper_res["hits"].as_array().unwrap().len(), 2);

    // 5. Mock local HTTP embed server: async batcher embeds pending episodes, NEVER sends keep_alive,
    //    and enables hybrid semantic retrieval on zero-lexical-overlap query ("quantum qubit").
    let saw_keep_alive = Arc::new(AtomicBool::new(false));
    let call_count = Arc::new(AtomicUsize::new(0));
    let mock_url = spawn_mock_ollama_server(8, saw_keep_alive.clone(), call_count.clone()).await;
    let mock_embedder = HttpEmbedder::new(
        mock_url,
        "bge-m3",
        EmbedMode::Ollama,
        Duration::from_secs(2),
        Duration::from_secs(5),
    )
    .unwrap();

    // Foreground query guard causes background batcher to yield immediately.
    {
        let _fg = embed::ForegroundQueryGuard::enter();
        let yielded = embed::drain_one_batch(&history, &mock_embedder, 24, DEFAULT_MAX_BOT_STORAGE_BYTES)
            .await
            .unwrap();
        assert!(yielded.yielded_to_foreground);
        assert_eq!(yielded.chunks_embedded, 0);
    }

    // Drain batch when idle -> embeds all 4 episodes across Oskar & Leon.
    let stats = embed::drain_one_batch(&history, &mock_embedder, 24, DEFAULT_MAX_BOT_STORAGE_BYTES)
        .await
        .unwrap();
    assert!(!stats.yielded_to_foreground);
    assert!(stats.embed_error.is_none());
    assert_eq!(stats.episodes_embedded, 4);
    assert_eq!(stats.skipped_secret, 0);
    assert!(stats.chunks_embedded >= 4);
    assert!(!saw_keep_alive.load(Ordering::SeqCst), "must NEVER override Ollama keep_alive");

    // Semantic-only query ("quantum qubit") has ZERO lexical overlap with "Photonic waveguide",
    // yet hits Oskar's rotation_summary via vector cosine similarity!
    let sem_cmd = SearchCommand::parse_mcp(&json!({"query": "quantum qubit", "kind": "rotation_summary"})).unwrap();
    let sem_resp = search::search_for_bot(&history, "bot-oskar", &sem_cmd, Some(&mock_embedder), now_ms)
        .await
        .unwrap();
    assert_eq!(sem_resp.hits.len(), 1);
    assert_eq!(sem_resp.hits[0].kind, "rotation_summary");
    assert_eq!(sem_resp.hits[0].evidence, "semantic");
    assert!(sem_resp.hits[0].snippet.contains("Photonic waveguide"));
    assert!(sem_resp.meta.degraded.is_empty());
    assert_eq!(sem_resp.meta.vector_coverage.indexed, 3);
    assert_eq!(sem_resp.meta.vector_coverage.total, 3);

    // 6. Unreachable embed server degrades gracefully to FTS5 BM25 with `degraded: ["embed_unavailable"]`.
    let dead_embedder = HttpEmbedder::new(
        "http://127.0.0.1:1/api/embed",
        "bge-m3",
        EmbedMode::Ollama,
        Duration::from_millis(400),
        Duration::from_millis(400),
    )
    .unwrap();
    let degraded_resp =
        search::search_for_bot(&history, "bot-oskar", &billing_cmd, Some(&dead_embedder), now_ms)
            .await
            .unwrap();
    assert_eq!(degraded_resp.hits.len(), 2);
    assert_eq!(degraded_resp.hits[0].evidence, "lexical");
    assert!(
        degraded_resp
            .meta
            .degraded
            .iter()
            .any(|&d| d == "embed_unavailable" || d == "embed_timeout"),
        "expected degraded marker, got {:?}",
        degraded_resp.meta.degraded
    );

    // 7. Confirm zero Layer-1 auto-promotion (`note_proposals` / `note_revisions` untouched).
    let db = history.db().unwrap();
    let proposals: i64 = db
        .query_row("SELECT COUNT(*) FROM note_proposals", [], |r| r.get(0))
        .unwrap();
    assert_eq!(proposals, 0);
}

#[test]
fn operator_live_hooks_ingest_replies_and_rotations_by_default() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    insert_bot(&db, "id-operator", "Operator", "ops-agent");
    let (launch, reply) = seed_operator_turn_and_rotation(&db, 1_750_000_000_000);

    assert!(mcp_enabled_for_launch(&db, "lk-operator"));
    assert!(!is_pilot_bot_with_config(
        "id-operator",
        "Operator",
        "ops-agent",
        Some("Oskar,Leon"),
    ));

    let turn = ingest::ingest_journal_reply_by_id(&db, reply)
        .unwrap()
        .unwrap();
    let rotation = ingest::ingest_rotation_by_launch_key(&db, "lk-operator")
        .unwrap()
        .unwrap();
    for (episode, source, kind) in [
        (turn, reply, "turn_pair"),
        (rotation, launch, "rotation_summary"),
    ] {
        let matches: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_episodes WHERE id = ?1 AND bot_id = 'id-operator'
                 AND source_journal_id = ?2 AND kind = ?3)",
                params![episode, source, kind],
                |r| r.get(0),
            )
            .unwrap();
        assert!(matches);
    }
}

fn seed_operator_turn_and_rotation(db: &Connection, at_ms: i64) -> (i64, i64) {
    let launch = insert_launch(
        db,
        "lk-operator",
        "c",
        "ops",
        4,
        "ops-agent",
        "Check the daily queue",
        at_ms,
    );
    let reply = insert_reply(
        db,
        "lk-operator",
        "c",
        "ops",
        4,
        "ops-agent",
        "Completed the daily queue review and resolved pending items.",
        at_ms + 500,
        Some(launch),
    );
    db.execute(
        "INSERT INTO bot_context_rotations (launch, bot, handoff, at_ms)
         VALUES (?1, 'id-operator', 'Daily queue review complete. Follow up tomorrow.', ?2)",
        params![launch, at_ms + 1_000],
    )
    .unwrap();
    (launch, reply)
}

#[test]
fn backfill_14_days_idempotency_and_default_pilot_prompt_gating() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let now_ms = 1_750_000_000_000_i64;

    // Register the default pilots and two non-pilot controls.
    insert_bot(&db, "id-oskar", "Oskar", "reactor-c6a4a9");
    insert_bot(&db, "id-leon", "Leon", "dmt-801d2d");
    insert_bot(&db, "id-swarmhub", "SwarmHub", "swarmhub-a65582");
    insert_bot(&db, "id-runstage", "RunStage", "deapi-studio-542eaa");
    insert_bot(&db, "id-infra", "Infra", "infra-111111");
    insert_bot(&db, "id-jarvis", "Jarvis", "jarvis-222222");
    insert_bot(&db, "id-operator", "Operator", "ops-agent");

    // 1. Verify default pilot prompt note & MCP gating.
    for name in ["Oskar", "Leon", "SwarmHub", "RunStage", "Operator"] {
        let bot = fake_bot(&format!("id-{}", name.to_lowercase()), name, name);
        assert!(is_pilot_bot_with_config(&bot.id, &bot.name, &bot.agent_name, None));
        assert!(prompt_note_for_bot(&bot).is_some());
    }
    for non_pilot in ["Infra", "Jarvis"] {
        let bot = fake_bot(&format!("id-{}", non_pilot.to_lowercase()), non_pilot, non_pilot);
        assert!(!is_pilot_bot_with_config(&bot.id, &bot.name, &bot.agent_name, None));
        assert!(prompt_note_for_bot(&bot).is_none());
    }
    // Custom env override support.
    assert!(is_pilot_bot_with_config("id-infra", "Infra", "infra-111111", Some("*")));
    assert!(is_pilot_bot_with_config("id-infra", "Infra", "infra-111111", Some("Infra,Jarvis")));
    assert!(!is_pilot_bot_with_config("id-oskar", "Oskar", "reactor-c6a4a9", Some("off")));

    // 2. Seed recent (3d ago) and old (25d ago) journal turns + rotations for pilots and non-pilots.
    let recent_ms = now_ms - 3 * 86_400_000;
    let old_ms = now_ms - 25 * 86_400_000;

    seed_operator_turn_and_rotation(&db, recent_ms);
    let l_oskar_recent = insert_launch(&db, "lk-bf-oskar-1", "c", "t1", 1, "reactor-c6a4a9", "Recent Oskar task about budget", recent_ms);
    insert_reply(&db, "lk-bf-oskar-1", "c", "t1", 1, "reactor-c6a4a9", "Recent Oskar reply confirming Q4 budget allocation.", recent_ms + 500, Some(l_oskar_recent));
    db.execute(
        "INSERT INTO bot_context_rotations (launch, bot, handoff, at_ms) VALUES (?1, 'id-oskar', 'Recent Oskar rotation summary covering Reactor milestones.', ?2)",
        params![l_oskar_recent, recent_ms + 1_000],
    )
    .unwrap();

    // Old (>14d) Oskar turn must NOT be backfilled by 14-day window.
    let l_oskar_old = insert_launch(&db, "lk-bf-oskar-old", "c", "t2", 2, "reactor-c6a4a9", "Old Oskar task from 25 days ago", old_ms);
    insert_reply(&db, "lk-bf-oskar-old", "c", "t2", 2, "reactor-c6a4a9", "Old Oskar reply that sits outside the 14-day backfill window.", old_ms + 500, Some(l_oskar_old));

    // Recent non-pilot Infra turn must NOT be backfilled by default pilot backfill.
    let l_infra_recent = insert_launch(&db, "lk-bf-infra-1", "c", "t3", 3, "infra-111111", "Recent Infra task", recent_ms);
    insert_reply(&db, "lk-bf-infra-1", "c", "t3", 3, "infra-111111", "Recent Infra reply that should remain excluded for non-pilot bots.", recent_ms + 500, Some(l_infra_recent));

    // Verify MCP enablement helper by launch key.
    assert!(mcp_enabled_for_launch(&db, "lk-bf-oskar-1"));
    assert!(!mcp_enabled_for_launch(&db, "lk-bf-infra-1"));

    // 3. First backfill inserts recent turns and rotations for Oskar and Operator.
    let r1 = ingest::backfill_recent_days(&db, now_ms, 14, None, false, DEFAULT_MAX_BOT_STORAGE_BYTES)
        .unwrap();
    assert_eq!(r1.bots_scanned, 5);
    assert_eq!(r1.turn_pairs_inserted, 2);
    assert_eq!(r1.rotations_inserted, 2);

    // 4. Second backfill is 100% idempotent (0 new inserts).
    let r2 = ingest::backfill_recent_days(&db, now_ms, 14, None, false, DEFAULT_MAX_BOT_STORAGE_BYTES)
        .unwrap();
    assert_eq!(r2.turn_pairs_inserted, 0);
    assert_eq!(r2.rotations_inserted, 0);

    // Non-pilot Infra still has 0 episodes.
    let infra_eps: i64 = db
        .query_row("SELECT COUNT(*) FROM bot_episodes WHERE bot_id = 'id-infra'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(infra_eps, 0);

    // FTS5 index remains intact and searchable after post-backfill `optimize`.
    let bf_cmd = SearchCommand::parse_mcp(&json!({"query": "Q4 budget allocation"})).unwrap();
    let bf_hits = search::search_sync_on_db(&db, "id-oskar", &bf_cmd, None, now_ms).unwrap();
    assert_eq!(bf_hits.len(), 1);
    assert!(bf_hits[0].snippet.contains("Q4 budget"));
}

#[test]
fn url_policy_blocks_payg_and_existing_rotation_thresholds_remain_unchanged() {
    // Local + Tailscale allowed (including live serwerdmt /embed endpoint).
    assert!(is_allowed_local_or_tailscale_url("http://127.0.0.1:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://localhost:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://sub.localhost:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://mini-m4.local:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://[::1]:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://[fd7a:115c:a1e0::1]:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://100.75.3.41:8209/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://100.106.213.49:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("https://mini-m4.tail1234.ts.net/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://192.168.1.50:11434/api/embed"));

    // Auto-select mode cleanly by URL path.
    assert_eq!(embed::detect_embed_mode("http://100.75.3.41:8209/embed"), EmbedMode::SbEmbed);
    assert_eq!(embed::detect_embed_mode("http://127.0.0.1:11434/api/embed"), EmbedMode::Ollama);
    assert_eq!(embed::detect_embed_mode("http://127.0.0.1:8080/v1/embeddings"), EmbedMode::OpenAi);

    // PAYG / public cloud endpoints, URL tricks (`?`/`#`), empty labels, schemes, and credentials strictly blocked!
    for forbidden in [
        "https://api.openai.com/v1/embeddings",
        "https://api.openai.com?x=.ts.net",
        "https://api.openai.com?x=.local",
        "https://api.openai.com#.local",
        "https://api.openai.com#.ts.net",
        "https://api.openai.com/.ts.net",
        "https://.ts.net/api/embed",
        "https://..ts.net/api/embed",
        "https://foo..ts.net/api/embed",
        "https://.local/api/embed",
        "https://.localhost/api/embed",
        "https://-bad.ts.net/api/embed",
        "https://generativelanguage.googleapis.com/v1beta/models/embedding-001:embedContent",
        "https://us-central1-aiplatform.googleapis.com/v1/projects/x",
        "https://api.cohere.ai/v1/embed",
        "https://8.8.8.8/api/embed",
        "http://user:pass@127.0.0.1:11434/api/embed",
        "http://user@127.0.0.1:11434/api/embed",
        "http://:pass@127.0.0.1:11434/api/embed",
        "http://api.openai.com@127.0.0.1:11434/api/embed",
        "ftp://127.0.0.1:11434/api/embed",
        "file:///etc/passwd",
    ] {
        assert!(!is_allowed_local_or_tailscale_url(forbidden), "must block {forbidden}");
        assert!(embed::resolve_embed_url(Some(forbidden), None).is_err());
    }

    // Explicit `off` disables embedding cleanly (instant rollback).
    assert_eq!(embed::resolve_embed_url(Some("off"), None).unwrap(), None);
    assert_eq!(embed::resolve_embed_url(Some("disabled"), None).unwrap(), None);
    assert_eq!(embed::resolve_embed_url(Some(""), None).unwrap(), None);

    // Fallback chain: SWARMHUB_EPISODIC_EMBED_URL -> SWARMHUB_NOTE_EMBED_URL -> localhost default.
    assert_eq!(
        embed::resolve_embed_url(Some("http://100.106.213.49:11434/api/embed"), Some("http://127.0.0.1:11434/api/embed")).unwrap(),
        Some("http://100.106.213.49:11434/api/embed".to_owned())
    );
    assert_eq!(
        embed::resolve_embed_url(None, Some("http://100.106.213.49:11434/api/embed")).unwrap(),
        Some("http://100.106.213.49:11434/api/embed".to_owned())
    );

    // Strict exclusion invariant: existing 500k/300k/10m rotation thresholds are UNCHANGED.
    assert_eq!(crate::bots::rotation::POST_REPLY_GRACE_MS, 600_000);
    assert_eq!(crate::bots::rotation::PROACTIVE_CONTEXT_CEILING_TOKENS, 150_000);
    assert_eq!(crate::bots::rotation::PROACTIVE_IDLE_CONTEXT_CEILING_TOKENS, 130_000);
}

#[tokio::test]
async fn sb_embed_endpoint_contract_passage_and_query_kinds_work_end_to_end() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let now_ms = 1_750_000_000_000_i64;
    {
        let db = history.db().unwrap();
        insert_bot(&db, "bot-runstage", "RunStage", "deapi-studio-542eaa");
        ingest::insert_episode(
            &db,
            "bot-runstage",
            "turn_pair",
            None,
            None,
            Some("user"),
            now_ms - 3_600_000,
            None,
            "Render pipeline telemetry",
            "Photonic shader pass completed cleanly at 60fps on RunStage worker.",
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .unwrap();
    }

    let saw_passage = Arc::new(AtomicBool::new(false));
    let saw_query = Arc::new(AtomicBool::new(false));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let sp = saw_passage.clone();
    let sq = saw_query.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            let sp = sp.clone();
            let sq = sq.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let mut total = 0;
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = match stream.read(&mut buf[total..]).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    total += n;
                    if header_end.is_none()
                        && let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        for line in String::from_utf8_lossy(&buf[..pos]).lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(he) = header_end && total >= he + content_len {
                        break;
                    }
                }
                let he = header_end.unwrap_or(0);
                let parsed: Value = serde_json::from_slice(&buf[he..he + content_len]).unwrap_or_else(|_| json!({}));
                match parsed.get("kind").and_then(Value::as_str) {
                    Some("passage") => sp.store(true, Ordering::SeqCst),
                    Some("query") => sq.store(true, Ordering::SeqCst),
                    _ => {}
                }
                let texts = parsed.get("texts").and_then(Value::as_array).cloned().unwrap_or_default();
                let vectors: Vec<Vec<f32>> = texts
                    .iter()
                    .map(|t| {
                        let s = t.as_str().unwrap_or("").to_ascii_lowercase();
                        let mut v = vec![0.0f32; 8];
                        if s.contains("photonic") || s.contains("quantum") {
                            v[0] = 1.0;
                        } else {
                            v[1] = 1.0;
                        }
                        v
                    })
                    .collect();
                let body = serde_json::to_vec(&json!({
                    "vectors": vectors,
                    "dims": 8,
                    "model": "bge-m3"
                }))
                .unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let url = format!("http://127.0.0.1:{port}/embed");
    let emb = embed::build_embedder_from_vars(Some(&url), None, Some("bge-m3"), Some("1500"))
        .expect("build /embed embedder");

    let stats = embed::drain_one_batch(&history, &emb, embed::DEFAULT_BATCH_CHUNKS, DEFAULT_MAX_BOT_STORAGE_BYTES)
        .await
        .unwrap();
    assert_eq!(stats.episodes_embedded, 1);
    assert!(saw_passage.load(Ordering::SeqCst), "indexing must send kind=passage");

    let cmd = SearchCommand::parse_mcp(&json!({"query": "quantum"})).unwrap();
    let resp = search::search_for_bot(&history, "bot-runstage", &cmd, Some(&emb), now_ms)
        .await
        .unwrap();
    assert!(saw_query.load(Ordering::SeqCst), "query embed must send kind=query");
    assert_eq!(resp.hits.len(), 1);
    assert_eq!(resp.hits[0].evidence, "semantic");
    assert!(resp.hits[0].snippet.contains("Photonic shader"));
}

struct MutatingMockEmbedder {
    history: History,
    delete_ep: i64,
    archive_ep: i64,
}

impl Embedder for MutatingMockEmbedder {
    fn model(&self) -> &str {
        "bge-m3"
    }

    fn embed_batch<'a>(&'a self, texts: &'a [String], _is_query: bool) -> EmbedFuture<'a> {
        let history = self.history.clone();
        let delete_ep = self.delete_ep;
        let archive_ep = self.archive_ep;
        let count = texts.len();
        Box::pin(async move {
            // Simulate concurrent eviction/deletion and archiving while HTTP embed is in flight.
            let db = history.db().map_err(|_| EmbedError::Unavailable("db".into()))?;
            let _ = db.execute("DELETE FROM bot_episodes WHERE id = ?1", [delete_ep]);
            let _ = db.execute(
                "UPDATE bot_episodes SET archived_ms = 123456 WHERE id = ?1",
                [archive_ep],
            );
            Ok(vec![vec![1.0f32, 0.0, 0.0, 0.0]; count])
        })
    }
}

#[tokio::test]
async fn drain_one_batch_redacts_title_secrets_and_deletes_stale_chunks() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let ep_id: i64 = {
        let db = history.db().unwrap();
        insert_bot(&db, "bot-oskar", "Oskar", "reactor-c6a4a9");
        // Insert directly with a secret in `title` (detectable by `secret_mask::mask`) and clean body.
        db.execute(
            "INSERT INTO bot_episodes (
                bot_id, kind, created_ms, last_accessed_ms, title, body, body_hash, embed_state
             ) VALUES ('bot-oskar', 'turn_pair', 1000, 1000, ?1, ?2, 'hash-title-secret', 'pending')",
            params![
                "Deploy note hasło: SuperSecretTitlePass99!",
                "Routine clean body with no secrets at all for deployment checklist."
            ],
        )
        .unwrap();
        let id = db.last_insert_rowid();
        // Plant a pre-existing chunk to prove secret redaction cleans `bot_episode_chunks` too.
        db.execute(
            "INSERT INTO bot_episode_chunks (
                episode_id, bot_id, chunk_index, byte_start, byte_end, input_hash, model, dim, vector
             ) VALUES (?1, 'bot-oskar', 0, 0, 10, 'h', 'bge-m3', 4, ?2)",
            params![id, encode_f16_le(&[1.0, 0.0, 0.0, 0.0])],
        )
        .unwrap();
        id
    };

    let saw_keep_alive = Arc::new(AtomicBool::new(false));
    let call_count = Arc::new(AtomicUsize::new(0));
    let mock_url = spawn_mock_ollama_server(4, saw_keep_alive, call_count.clone()).await;
    let emb = HttpEmbedder::new(
        mock_url,
        "bge-m3",
        EmbedMode::Ollama,
        Duration::from_secs(2),
        Duration::from_secs(5),
    )
    .unwrap();

    let stats = embed::drain_one_batch(&history, &emb, 12, DEFAULT_MAX_BOT_STORAGE_BYTES)
        .await
        .unwrap();
    assert_eq!(stats.skipped_secret, 1);
    assert_eq!(stats.episodes_embedded, 0);
    assert_eq!(call_count.load(Ordering::SeqCst), 0, "must never send secret title to embedder");

    let db = history.db().unwrap();
    let (state, title, body): (String, String, String) = db
        .query_row(
            "SELECT embed_state, title, body FROM bot_episodes WHERE id = ?1",
            [ep_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(state, "skipped_secret");
    assert_eq!(title, "[REDACTED_SECRET]");
    assert_eq!(body, "[REDACTED_SECRET]");

    let chunks_left: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM bot_episode_chunks WHERE episode_id = ?1",
            [ep_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(chunks_left, 0);

    let fts_left: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM bot_episodes_fts WHERE bot_episodes_fts MATCH '\"SuperSecretTitlePass99\"'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_left, 0);
}

#[tokio::test]
async fn drain_one_batch_skips_concurrently_deleted_or_archived_episodes_without_failing_batch() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let (ep_del, ep_arch, ep_keep) = {
        let db = history.db().unwrap();
        insert_bot(&db, "bot-oskar", "Oskar", "reactor-c6a4a9");
        let e1 = ingest::insert_episode(
            &db,
            "bot-oskar",
            "turn_pair",
            None,
            None,
            Some("user"),
            1_000,
            None,
            "Episode deleted in flight",
            "First episode body that will be concurrently deleted during HTTP embedding.",
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .unwrap()
        .unwrap();
        let e2 = ingest::insert_episode(
            &db,
            "bot-oskar",
            "turn_pair",
            None,
            None,
            Some("user"),
            2_000,
            None,
            "Episode archived in flight",
            "Second episode body that will be concurrently archived during HTTP embedding.",
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .unwrap()
        .unwrap();
        let e3 = ingest::insert_episode(
            &db,
            "bot-oskar",
            "turn_pair",
            None,
            None,
            Some("user"),
            3_000,
            None,
            "Episode surviving batch",
            "Third episode body that must commit cleanly even when siblings disappear.",
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .unwrap()
        .unwrap();
        (e1, e2, e3)
    };

    let emb = MutatingMockEmbedder {
        history: history.clone(),
        delete_ep: ep_del,
        archive_ep: ep_arch,
    };
    let stats = embed::drain_one_batch(&history, &emb, 12, DEFAULT_MAX_BOT_STORAGE_BYTES)
        .await
        .unwrap();
    assert!(stats.embed_error.is_none());
    assert_eq!(stats.episodes_embedded, 1);
    assert_eq!(stats.chunks_embedded, 1);

    let db = history.db().unwrap();
    let keep_state: String = db
        .query_row("SELECT embed_state FROM bot_episodes WHERE id = ?1", [ep_keep], |r| r.get(0))
        .unwrap();
    assert_eq!(keep_state, "embedded");

    let arch_state: String = db
        .query_row("SELECT embed_state FROM bot_episodes WHERE id = ?1", [ep_arch], |r| r.get(0))
        .unwrap();
    assert_eq!(arch_state, "pending", "archived episode must not be transitioned to embedded");

    let keep_chunks: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM bot_episode_chunks WHERE episode_id = ?1",
            [ep_keep],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(keep_chunks, 1);

    let stale_chunks: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM bot_episode_chunks WHERE episode_id IN (?1, ?2)",
            params![ep_del, ep_arch],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale_chunks, 0);
}

#[test]
fn worker_wait_plan_enforces_backoff_without_notify_and_backlog_pacing() {
    assert_eq!(
        embed::plan_worker_wait(1, true, false),
        embed::WorkerWait::Backoff(embed::backoff_duration(1))
    );
    assert_eq!(
        embed::plan_worker_wait(3, true, true),
        embed::WorkerWait::Backoff(embed::backoff_duration(3))
    );
    assert!(matches!(
        embed::plan_worker_wait(0, true, true),
        embed::WorkerWait::YieldRetry(d) if d < Duration::from_secs(2)
    ));
    assert!(matches!(
        embed::plan_worker_wait(0, true, false),
        embed::WorkerWait::BacklogPace(d) if d <= Duration::from_millis(500)
    ));
    assert!(matches!(
        embed::plan_worker_wait(0, false, false),
        embed::WorkerWait::Idle(d) if d == Duration::from_secs(5 * 60)
    ));
}

#[test]
fn backfill_recent_days_leaves_non_target_bot_untouched_and_captures_renamed_target_bot() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let now_ms = 1_750_000_000_000_i64;
    let recent_ms = now_ms - 2 * 86_400_000;

    // `oskar-c6a4a9`.ends_with("a9") is true — reproduces the old brittle trailing-suffix collision
    // against non-target `infra-a9`!
    insert_bot(&db, "id-oskar", "Oskar", "oskar-c6a4a9");
    insert_bot(&db, "id-infra", "Infra", "infra-a9");

    // Pre-populate non-target `Infra` with one episode right under a tight per-bot storage cap.
    let tight_cap = 1_100;
    let infra_existing = ingest::insert_episode(
        &db,
        "id-infra",
        "turn_pair",
        None,
        None,
        Some("user"),
        recent_ms - 10_000,
        None,
        "Existing Infra episode",
        &format!("Pre-existing Infra memory that must NEVER be evicted {}", "x".repeat(450)),
        tight_cap,
    )
    .unwrap()
    .unwrap();

    // Non-target `Infra` has a recent reply whose suffix collides with `oskar-c6a4a9`.
    let l_infra = insert_launch(
        &db,
        "lk-infra-a9",
        "c",
        "t1",
        1,
        "infra-a9",
        "Infra task",
        recent_ms,
    );
    insert_reply(
        &db,
        "lk-infra-a9",
        "c",
        "t1",
        1,
        "infra-a9",
        &format!("Long Infra reply that would evict existing row if ingested {}", "y".repeat(500)),
        recent_ms + 500,
        Some(l_infra),
    );

    // Target `Oskar` has a reply recorded under its pre-rename agent name (`reactor-c6a4a9`),
    // which resolves to `id-oskar` via `bots::of_launch` -> `bots::of_agent`.
    let l_oskar_old_name = insert_launch(
        &db,
        "lk-oskar-renamed",
        "c",
        "t2",
        2,
        "reactor-c6a4a9",
        "Oskar task before bot rename",
        recent_ms,
    );
    insert_reply(
        &db,
        "lk-oskar-renamed",
        "c",
        "t2",
        2,
        "reactor-c6a4a9",
        "Oskar reply under pre-rename agent name that must still be backfilled.",
        recent_ms + 500,
        Some(l_oskar_old_name),
    );

    // Backfill ONLY Oskar with the tight storage cap.
    let report = ingest::backfill_recent_days(&db, now_ms, 14, Some("Oskar"), false, tight_cap)
        .unwrap();
    assert_eq!(report.bots_scanned, 1);
    assert_eq!(report.turn_pairs_inserted, 1);

    // Non-target `Infra`'s pre-existing episode MUST survive untouched (zero eviction, zero inserts).
    let infra_eps: Vec<i64> = db
        .prepare("SELECT id FROM bot_episodes WHERE bot_id = 'id-infra' ORDER BY id ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(infra_eps, vec![infra_existing]);

    // Target `Oskar` captured the renamed-bot reply.
    let oskar_eps: i64 = db
        .query_row("SELECT COUNT(*) FROM bot_episodes WHERE bot_id = 'id-oskar'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(oskar_eps, 1);
}

#[test]
fn mixed_dimension_vector_search_and_cache_generation_guard() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let now_ms = 1_750_000_000_000_i64;
    insert_bot(&db, "bot-dim", "Oskar", "reactor-dim");

    // Older episode embedded with legacy 4-dim model.
    let ep_old = ingest::insert_episode(
        &db,
        "bot-dim",
        "turn_pair",
        None,
        None,
        Some("user"),
        now_ms - 10_000,
        None,
        "Legacy 4-dim episode",
        "Alpha archival record encoded with an older four-dimensional model.",
        DEFAULT_MAX_BOT_STORAGE_BYTES,
    )
    .unwrap()
    .unwrap();
    // Newer episode embedded with new 8-dim model.
    let ep_new = ingest::insert_episode(
        &db,
        "bot-dim",
        "turn_pair",
        None,
        None,
        Some("user"),
        now_ms - 5_000,
        None,
        "New 8-dim episode",
        "Photonic calibration note encoded with an eight-dimensional model.",
        DEFAULT_MAX_BOT_STORAGE_BYTES,
    )
    .unwrap()
    .unwrap();

    db.execute(
        "INSERT INTO bot_episode_chunks (
            episode_id, bot_id, chunk_index, byte_start, byte_end, input_hash, model, dim, vector
         ) VALUES (?1, 'bot-dim', 0, 0, 20, 'h4', 'old-4d', 4, ?2)",
        params![ep_old, encode_f16_le(&[1.0, 0.0, 0.0, 0.0])],
    )
    .unwrap();
    db.execute(
        "INSERT INTO bot_episode_chunks (
            episode_id, bot_id, chunk_index, byte_start, byte_end, input_hash, model, dim, vector
         ) VALUES (?1, 'bot-dim', 0, 0, 20, 'h8', 'bge-m3', 8, ?2)",
        params![ep_new, encode_f16_le(&[0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])],
    )
    .unwrap();
    db.execute(
        "UPDATE bot_episodes SET embed_state = 'embedded' WHERE id IN (?1, ?2)",
        params![ep_old, ep_new],
    )
    .unwrap();
    search::invalidate_bot_cache("bot-dim");

    // Query with 8-dim vector (zero lexical overlap) MUST find `ep_new` despite older 4-dim row!
    let cmd = SearchCommand::parse_mcp(&json!({"query": "zzzznomatch"})).unwrap();
    let q8 = [0.0f32, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let hits8 = search::search_sync_on_db(&db, "bot-dim", &cmd, Some(&q8), now_ms).unwrap();
    assert_eq!(hits8.len(), 1);
    assert_eq!(hits8[0].episode_id, ep_new);
    assert_eq!(hits8[0].evidence, "semantic");

    // Query with 4-dim vector MUST find `ep_old` cleanly (dimension-aware cache lookup).
    let q4 = [1.0f32, 0.0, 0.0, 0.0];
    let hits4 = search::search_sync_on_db(&db, "bot-dim", &cmd, Some(&q4), now_ms).unwrap();
    assert_eq!(hits4.len(), 1);
    assert_eq!(hits4[0].episode_id, ep_old);

    // Monotonic generation counter prevents a stale read snapshot from overwriting an invalidation.
    let mut cache = search::BoundedVectorLru::new(1024 * 1024);
    let gen_before = cache.generation("bot-dim");
    let stale_snapshot = search::BotVectorIndex::load_for_dim(&db, "bot-dim", 8).unwrap();
    cache.invalidate("bot-dim");
    assert!(
        !cache.put_if_generation("bot-dim".into(), gen_before, stale_snapshot.clone()),
        "stale snapshot must be rejected after concurrent invalidation"
    );
    assert_eq!(cache.len(), 0);
    let gen_after = cache.generation("bot-dim");
    assert!(cache.put_if_generation("bot-dim".into(), gen_after, stale_snapshot));
    assert_eq!(cache.len(), 1);
}

#[test]
fn live_reply_hooks_ingest_publish_reply_replay_and_thread_answer_without_duplicates() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    insert_bot(&db, "id-oskar", "Oskar", "reactor-c6a4a9");
    let launch_id = insert_launch(
        &db,
        "lk-live-1",
        "core1",
        "t1",
        100,
        "reactor-c6a4a9",
        "Please summarize the quarterly Reactor roadmap milestones.",
        1_700_000_000_000,
    );

    // 1. Live reply with event_key ingests once.
    assert!(
        history::publish_reply_on(
            &db,
            "lk-live-1",
            "Agent",
            "Quarterly Reactor roadmap milestones are locked for Q4 delivery.",
            Some("ev-live-1"),
        )
        .unwrap()
    );
    // 2. Duplicate event_key replay path must NOT double-ingest.
    assert!(
        history::publish_reply_on(
            &db,
            "lk-live-1",
            "Agent",
            "Quarterly Reactor roadmap milestones are locked for Q4 delivery.",
            Some("ev-live-1"),
        )
        .unwrap()
    );
    let count_after_replay: i64 = db
        .query_row("SELECT COUNT(*) FROM bot_episodes WHERE bot_id = 'id-oskar'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count_after_replay, 1);

    // 3. Threaded answer (`publish_thread_answer`) also live-ingests and pairs with `answers_task`.
    db.execute(
        "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, task_origin, at_ms, in_reply_to, thread_reply_token)
         VALUES ('core1', 't1', 100, 'reactor-c6a4a9', 'task', 'sent', 'What is the Reactor SLA target?', 'user', 1700000010000, ?1, 'tok-sla-1')",
        [launch_id],
    )
    .unwrap();
    let threaded_task_id = db.last_insert_rowid();
    drop(db);

    assert!(
        history::publish_thread_answer(
            history.file(),
            "lk-live-1",
            "tok-sla-1",
            "The Reactor SLA target is 99.95% monthly uptime across all regions.",
        )
        .unwrap()
    );

    let db = history.db().unwrap();
    let count_after_thread: i64 = db
        .query_row("SELECT COUNT(*) FROM bot_episodes WHERE bot_id = 'id-oskar'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count_after_thread, 2);
    let paired_task: Option<i64> = db
        .query_row(
            "SELECT source_task_id FROM bot_episodes WHERE bot_id = 'id-oskar' ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(paired_task, Some(threaded_task_id));
}

#[tokio::test]
async fn embed_batch_enforces_smaller_chunk_and_char_caps_while_allowing_single_large_episode() {
    let _serial = embed_test_lock().lock().await;
    assert_eq!(embed::DEFAULT_BATCH_CHUNKS, 4);
    assert_eq!(embed::MAX_BATCH_CHUNKS, 6);
    assert_eq!(embed::MAX_BATCH_CHARS, 6_000);

    let saw_keep_alive = Arc::new(AtomicBool::new(false));
    let call_count = Arc::new(AtomicUsize::new(0));
    let mock_url = spawn_mock_ollama_server(8, saw_keep_alive, call_count).await;
    let emb = HttpEmbedder::new(
        mock_url,
        "bge-m3",
        EmbedMode::Ollama,
        Duration::from_secs(2),
        Duration::from_secs(5),
    )
    .unwrap();

    // 1. Chunk count cap: 12 short episodes -> DEFAULT_BATCH_CHUNKS embeds 4, clamped MAX embeds 6.
    {
        let (_dir, history) = temp_history();
        {
            let db = history.db().unwrap();
            insert_bot(&db, "bot-cap-chunks", "Oskar", "reactor-cap1");
            for i in 0..12_i64 {
                ingest::insert_episode(
                    &db,
                    "bot-cap-chunks",
                    "turn_pair",
                    None,
                    None,
                    Some("user"),
                    1_000 + i * 1_000,
                    None,
                    &format!("Short episode #{i}"),
                    &format!("Compact turn body number {i} covering deployment checklist."),
                    DEFAULT_MAX_BOT_STORAGE_BYTES,
                )
                .unwrap();
            }
        }
        let s1 = embed::drain_one_batch(
            &history,
            &emb,
            embed::DEFAULT_BATCH_CHUNKS,
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(s1.episodes_embedded, 4);
        assert_eq!(s1.chunks_embedded, 4);
        assert!(s1.has_more);

        // Passing 24 must clamp to MAX_BATCH_CHUNKS = 6.
        let s2 = embed::drain_one_batch(&history, &emb, 24, DEFAULT_MAX_BOT_STORAGE_BYTES)
            .await
            .unwrap();
        assert_eq!(s2.episodes_embedded, 6);
        assert_eq!(s2.chunks_embedded, 6);
        assert!(s2.has_more);

        // Remaining 2 drain cleanly.
        let s3 = embed::drain_one_batch(
            &history,
            &emb,
            embed::DEFAULT_BATCH_CHUNKS,
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(s3.episodes_embedded, 2);
        assert!(!s3.has_more);
    }

    // 2. Character cap (~6000 chars): 3 medium episodes (~3,500 chars each, ~2-3 chunks each) ->
    //    only 1 episode fits under MAX_BATCH_CHARS (adding 2nd would exceed 6,000 chars).
    {
        let (_dir, history) = temp_history();
        {
            let db = history.db().unwrap();
            insert_bot(&db, "bot-cap-chars", "Oskar", "reactor-cap2");
            let para = "Alpha bravo charlie delta echo foxtrot golf hotel india juliet. ".repeat(14); // ~896 chars
            let medium_body = format!("{para}\n\n{para}\n\n{para}\n\n{para}"); // ~3,590 chars
            for i in 0..3_i64 {
                ingest::insert_episode(
                    &db,
                    "bot-cap-chars",
                    "turn_pair",
                    None,
                    None,
                    Some("user"),
                    1_000 + i * 1_000,
                    None,
                    &format!("Medium episode #{i}"),
                    &format!("Episode {i}:\n\n{medium_body}"),
                    DEFAULT_MAX_BOT_STORAGE_BYTES,
                )
                .unwrap();
            }
        }
        let s1 = embed::drain_one_batch(
            &history,
            &emb,
            embed::MAX_BATCH_CHUNKS,
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(
            s1.episodes_embedded, 1,
            "second ~3.6k-char episode must wait so batch stays <= 6000 chars"
        );
        assert!(s1.chunks_embedded >= 2 && s1.chunks_embedded <= 4);
        assert!(s1.has_more);
    }

    // 3. Single oversized episode (> MAX_BATCH_CHARS) is STILL allowed so the queue never stalls.
    {
        let (_dir, history) = temp_history();
        {
            let db = history.db().unwrap();
            insert_bot(&db, "bot-cap-large", "Oskar", "reactor-cap3");
            let para = "Oversized diagnostic summary line for single-episode progress. ".repeat(16);
            let huge_body = format!("{para}\n\n{para}\n\n{para}\n\n{para}\n\n{para}\n\n{para}\n\n{para}");
            assert!(huge_body.chars().count() > embed::MAX_BATCH_CHARS);
            db.execute(
                "INSERT INTO bot_episodes (
                    bot_id, kind, created_ms, last_accessed_ms, title, body, body_hash, embed_state
                 ) VALUES ('bot-cap-large', 'rotation_summary', 1000, 1000, 'Large rotation', ?1, 'hash-huge', 'pending')",
                [huge_body],
            )
            .unwrap();
        }
        let s = embed::drain_one_batch(
            &history,
            &emb,
            embed::DEFAULT_BATCH_CHUNKS,
            DEFAULT_MAX_BOT_STORAGE_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(s.episodes_embedded, 1);
        assert!(s.chunks_embedded >= 1);
        assert!(!s.has_more);
    }
}

#[tokio::test]
async fn drain_one_batch_throttles_storage_cap_enforcement_and_enforces_at_interval_and_drain_end() {
    let _serial = embed_test_lock().lock().await;

    // 1. Pure throttle counter cadence: 9 false, 10th true, drain-end forces true & removes key.
    //    Checking without committing (`should_enforce_storage_cap_for_bot` alone) must not mutate
    //    the counter.
    let probe_bot = "bot-throttle-probe";
    embed::reset_storage_cap_counter_for_bot(probe_bot);
    for batch in 1..embed::STORAGE_CAP_ENFORCE_EVERY_N_BATCHES {
        assert!(
            !embed::should_enforce_storage_cap_for_bot(probe_bot, false),
            "batch {batch} should be throttled"
        );
        // Repeated un-committed checks must not advance the counter.
        assert!(
            !embed::should_enforce_storage_cap_for_bot(probe_bot, false),
            "uncommitted check on batch {batch} must not mutate counter"
        );
        embed::record_storage_cap_batch_committed(probe_bot, false);
    }
    assert!(
        embed::should_enforce_storage_cap_for_bot(probe_bot, false),
        "Nth batch must enforce storage cap"
    );
    embed::record_storage_cap_batch_committed(probe_bot, true);
    assert!(!embed::should_enforce_storage_cap_for_bot(probe_bot, false));
    assert!(
        embed::should_enforce_storage_cap_for_bot(probe_bot, true),
        "drain completion must always enforce storage cap"
    );
    embed::record_storage_cap_batch_committed(probe_bot, true);
    assert!(!embed::should_enforce_storage_cap_for_bot(probe_bot, false));

    let saw_keep_alive = Arc::new(AtomicBool::new(false));
    let call_count = Arc::new(AtomicUsize::new(0));
    let mock_url = spawn_mock_ollama_server(8, saw_keep_alive, call_count).await;
    let emb = HttpEmbedder::new(
        mock_url,
        "bge-m3",
        EmbedMode::Ollama,
        Duration::from_secs(2),
        Duration::from_secs(5),
    )
    .unwrap();

    // 2. Multi-batch drain: 12 pending episodes (~750 B each = ~9,000 B total).
    //    With batch_chunks=1 and tight_cap=3,200 B:
    //    - Batches 1..9 (`has_more=true`) skip storage-cap enforcement (all 12 rows remain).
    //    - Batch 10 (`STORAGE_CAP_ENFORCE_EVERY_N_BATCHES`) enforces cap (bytes <= tight_cap).
    let bot_id = "bot-throttle-e2e";
    embed::reset_storage_cap_counter_for_bot(bot_id);
    let (_dir, history) = temp_history();
    let tight_cap = 3_200;
    {
        let db = history.db().unwrap();
        insert_bot(&db, bot_id, "Oskar", "reactor-thr1");
        for i in 0..12_i64 {
            ingest::insert_episode(
                &db,
                bot_id,
                "turn_pair",
                None,
                None,
                Some("user"),
                1_000 + i * 1_000,
                None,
                &format!("Throttle ep #{i}"),
                &format!("Throttle payload {i} {}", "z".repeat(520)),
                DEFAULT_MAX_BOT_STORAGE_BYTES,
            )
            .unwrap();
        }
    }

    for batch in 1..embed::STORAGE_CAP_ENFORCE_EVERY_N_BATCHES {
        let stats = embed::drain_one_batch(&history, &emb, 1, tight_cap)
            .await
            .unwrap();
        assert_eq!(stats.episodes_embedded, 1);
        assert!(stats.has_more);
        let db = history.db().unwrap();
        let rows: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM bot_episodes WHERE bot_id = ?1",
                [bot_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rows, 12,
            "batch {batch} must not run storage cap eviction while throttled"
        );
    }

    // 10th batch fires storage cap enforcement inside the write tx.
    let stats_10 = embed::drain_one_batch(&history, &emb, 1, tight_cap)
        .await
        .unwrap();
    assert_eq!(stats_10.episodes_embedded, 1);
    {
        let db = history.db().unwrap();
        let bytes = ingest::bot_storage_bytes(&db, bot_id).unwrap();
        assert!(
            bytes <= tight_cap,
            "10th batch must enforce cap: {bytes} > {tight_cap}"
        );
    }

    // 3. Small burst finishing in <10 batches still enforces storage cap at drain completion (!has_more).
    let end_bot = "bot-throttle-drain-end";
    embed::reset_storage_cap_counter_for_bot(end_bot);
    let (_dir2, history2) = temp_history();
    let end_cap = 1_600;
    {
        let db = history2.db().unwrap();
        insert_bot(&db, end_bot, "Oskar", "reactor-thr2");
        for i in 0..3_i64 {
            ingest::insert_episode(
                &db,
                end_bot,
                "turn_pair",
                None,
                None,
                Some("user"),
                1_000 + i * 1_000,
                None,
                &format!("End ep #{i}"),
                &format!("Drain end payload {i} {}", "q".repeat(520)),
                DEFAULT_MAX_BOT_STORAGE_BYTES,
            )
            .unwrap();
        }
    }
    let end_stats = embed::drain_one_batch(&history2, &emb, embed::DEFAULT_BATCH_CHUNKS, end_cap)
        .await
        .unwrap();
    assert_eq!(end_stats.episodes_embedded, 3);
    assert!(!end_stats.has_more);
    {
        let db = history2.db().unwrap();
        let bytes = ingest::bot_storage_bytes(&db, end_bot).unwrap();
        assert!(
            bytes <= end_cap,
            "drain completion must enforce cap: {bytes} > {end_cap}"
        );
    }
}

#[tokio::test]
async fn drain_one_batch_enforces_storage_cap_per_bot_when_bot_a_finishes_before_bot_b() {
    let _serial = embed_test_lock().lock().await;

    let saw_keep_alive = Arc::new(AtomicBool::new(false));
    let call_count = Arc::new(AtomicUsize::new(0));
    let mock_url = spawn_mock_ollama_server(8, saw_keep_alive, call_count).await;
    let emb = HttpEmbedder::new(
        mock_url,
        "bge-m3",
        EmbedMode::Ollama,
        Duration::from_secs(2),
        Duration::from_secs(5),
    )
    .unwrap();

    let bot_a = "bot-multibot-a";
    let bot_b = "bot-multibot-b";
    embed::reset_storage_cap_counter_for_bot(bot_a);
    embed::reset_storage_cap_counter_for_bot(bot_b);

    let (_dir, history) = temp_history();
    let tight_cap = 1_600;
    {
        let db = history.db().unwrap();
        insert_bot(&db, bot_a, "BotA", "reactor-mba");
        insert_bot(&db, bot_b, "BotB", "reactor-mbb");
        // Insert 3 episodes for Bot A (created_ms 1000..3000) and 3 for Bot B (4000..6000).
        for i in 0..3_i64 {
            ingest::insert_episode(
                &db,
                bot_a,
                "turn_pair",
                None,
                None,
                Some("user"),
                1_000 + i * 1_000,
                None,
                &format!("Bot A ep #{i}"),
                &format!("Bot A payload {i} {}", "a".repeat(520)),
                DEFAULT_MAX_BOT_STORAGE_BYTES,
            )
            .unwrap();
        }
        for i in 0..3_i64 {
            ingest::insert_episode(
                &db,
                bot_b,
                "turn_pair",
                None,
                None,
                Some("user"),
                4_000 + i * 1_000,
                None,
                &format!("Bot B ep #{i}"),
                &format!("Bot B payload {i} {}", "b".repeat(520)),
                DEFAULT_MAX_BOT_STORAGE_BYTES,
            )
            .unwrap();
        }
    }

    // Batch 1 (max_chunks = 4): embeds all 3 of Bot A + 1 of Bot B.
    // Global queue still has 2 pending episodes for Bot B (`has_more == true`),
    // but Bot A has 0 pending episodes and must receive drain-end cap enforcement immediately.
    let stats_1 = embed::drain_one_batch(&history, &emb, 4, tight_cap)
        .await
        .unwrap();
    assert_eq!(stats_1.episodes_embedded, 4);
    assert!(stats_1.has_more);
    {
        let db = history.db().unwrap();
        let bytes_a = ingest::bot_storage_bytes(&db, bot_a).unwrap();
        assert!(
            bytes_a <= tight_cap,
            "Bot A finished its last pending episode and must be capped immediately: {bytes_a} > {tight_cap}"
        );
        let rows_b: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM bot_episodes WHERE bot_id = ?1",
                [bot_b],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rows_b, 3,
            "Bot B still has pending episodes and must remain throttled on batch 1"
        );
    }

    // Batch 2: finishes Bot B's remaining 2 episodes; Bot B now gets drain-end cap enforcement.
    let stats_2 = embed::drain_one_batch(&history, &emb, 4, tight_cap)
        .await
        .unwrap();
    assert_eq!(stats_2.episodes_embedded, 2);
    assert!(!stats_2.has_more);
    {
        let db = history.db().unwrap();
        let bytes_b = ingest::bot_storage_bytes(&db, bot_b).unwrap();
        assert!(
            bytes_b <= tight_cap,
            "Bot B finished its last pending episode and must be capped: {bytes_b} > {tight_cap}"
        );
    }
}

#[test]
fn strips_launch_blocks_before_clipping_without_losing_the_reply() {
    let rules = format!(
        "Standing instructions for this whole conversation:\r\nBe brief.\r\n\r\n\
         [SwarmHub notes for the bot \"Leon\"]\n[Effective Permissions (authoritative)]\n{}\n\n\
         Choice cards for the person: instructions\n\n```choices\nExample\n```\n\n\
         Drafts for approval: instructions\n\nDelegate a self-contained task in your shell\n\n\
         SwarmHub team commands: example\n\n[SwarmHub person profile]\nZone\n[/SwarmHub person profile]",
        "- Mode: example\n".repeat(200)
    );
    let task = "Ship the Łódź fix.\n\nRetain #32.";
    assert_eq!(ingest::distill_task_text(&format!("{rules}\n\n{task}")), task);
    assert_eq!(ingest::distill_task_text(&format!("{task}\n\n{rules}")), task);
    let mut title = "[Effective Permissions (authoritative)]".to_owned();
    let mut body = format!("Request:\n{}\n\nReply:\nVerified the Łódź deployment.", ingest::clip_chars(&rules, 1600));
    ingest::clean_episode(&mut title, &mut body);
    assert_eq!(title, "Verified the Łódź deployment.");
    assert_eq!(body, title);
}

#[test]
fn existing_episodes_survive_upgrade_and_open_handoffs_collapse_before_limit() {
    let db = Connection::open_in_memory().unwrap();
    for script in history::migrations().iter().take(174) {
        db.execute_batch(script).unwrap();
    }
    insert_bot(&db, "legacy", "Oskar", "legacy");
    let launch = insert_launch(&db, "legacy-key", "c", "a", 1, "legacy", "request", 10);
    let seed = |at, title: &str, body: &str| {
        let journal = insert_reply(&db, "legacy-key", "c", "a", 1, "legacy", body, at, Some(launch));
        let id = ingest::insert_episode(&db, "legacy", "turn_pair", Some(journal), Some(launch),
            Some("user"), at, None, title, body, DEFAULT_MAX_BOT_STORAGE_BYTES).unwrap().unwrap();
        (id, journal)
    };
    let now = 5_000_000_000;
    let (resolved, source) = seed(100, "Billing handoff #4291",
        "Request:\n[Report from the bot Ops, passed on by SwarmHub] on your hand-off #4291\nBilling fixed. Verified the deployment.");
    let dispatch = "[Open hand-off, from SwarmHub] You were working on hand-off #4291 from Ops: Billing migration";
    seed(now, "Billing", dispatch);
    seed(now - 1, "Billing", &format!("{dispatch}\n(Your session ended before you reported back.)"));
    let first = "Open handoff: billing report for the finance team needs the annual summary by Friday";
    seed(now - 2, "Billing", first);
    seed(now - 3, "Billing", &format!("{first} again"));
    let (other, _) = seed(now - 100, "[SwarmHub notes for the bot \"Oskar\"]",
        "Request:\n[SwarmHub notes for the bot \"Oskar\"]\n[Effective Permissions]\n- Mode: full…\n\nReply:\nBilling refund approved.");
    history::migrate(&db, None).unwrap();
    history::migrate(&db, None).unwrap();
    assert_eq!(db.query_row("SELECT count(*) FROM bot_episode_search_events", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    let cmd = SearchCommand::parse_mcp(&json!({"query":"billing","limit":3})).unwrap();
    let hits = search::search_sync_on_db(&db, "legacy", &cmd, None, now).unwrap();
    assert_eq!(hits.len(), 3);
    let winner = hits.iter().find(|h| h.episode_id == resolved).unwrap();
    assert_eq!(winner.source_journal_id, Some(source));
    assert_eq!(winner.created_at, "1970-01-01T00:00:00Z");
    assert!(winner.snippet.contains("fixed"));
    let clean = hits.iter().find(|h| h.episode_id == other).unwrap();
    assert_eq!(clean.title, "Billing refund approved.");
    assert_eq!(clean.snippet, clean.title);
    assert_eq!(hits.iter().filter(|h| h.snippet.contains("annual summary")).count(), 1);
    assert_eq!(db.query_row("SELECT count(*) FROM bot_episodes", [], |r| r.get::<_, i64>(0)).unwrap(), 6);
}

/// A search answers before its line is in the log.
pub(super) fn wait_for_events(history: &History, count: i64) {
    let started = std::time::Instant::now();
    loop {
        let stored: i64 = history
            .read_snapshot(|db| db.query_row("SELECT count(*) FROM bot_episode_search_events", [], |r| r.get(0)))
            .unwrap();
        if stored >= count {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{stored} of {count} events");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct SearchEmbedder(Option<EmbedError>);

impl Embedder for SearchEmbedder {
    fn model(&self) -> &str { "fixture" }

    fn embed_batch<'a>(&'a self, _: &'a [String], _: bool) -> EmbedFuture<'a> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(2)).await;
            match &self.0 {
                Some(e) => Err(e.clone()),
                None => Ok(vec![vec![1.0, 0.0]]),
            }
        })
    }
}

#[test]
fn serialized_cli_and_mcp_events_match_the_wire_and_only_log_structured_facts() {
    use crate::{bots::{cli::Ask, mcp}, helpers::Action};
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let _serial = rt.block_on(embed_test_lock().lock());
    let (_dir, history) = temp_history();
    let now = history::now();
    let main = "private-launch";
    let helper = "private-helper";
    let (main_id, helper_id) = {
        let db = history.db().unwrap();
        insert_bot(&db, "wire", "Leon", "wire");
        let previous = insert_launch(&db, "older", "c", "a", 1, "wire", "task", now - 8000);
        db.execute("INSERT INTO bot_context_rotations (launch,bot,at_ms) VALUES (?1,'wire',?2)",
            params![previous, now - 5000]).unwrap();
        let launch = insert_launch(&db, main, "c", "b", 2, "wire", "task", now - 3000);
        let child = insert_launch(&db, helper, "c", "d", 3, "child", "task", now - 1000);
        db.execute("INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
            VALUES (?1,?2,'child','medium','claude','sonnet')", params![child, main]).unwrap();
        for n in 0..12 {
            let body = format!("needle private-snippet {n} {}", "🦀Ł中\n\t\"\\\u{0001}".repeat(350));
            let id = ingest::insert_episode(&db, "wire", "turn_pair", None, None, Some("user"),
                now - n, None, &format!("Escaped \"title\" \\ {n}"), &body, DEFAULT_MAX_BOT_STORAGE_BYTES)
                .unwrap().unwrap();
            db.execute("INSERT INTO bot_episode_chunks VALUES (?1,'wire',0,0,10,'h','fixture',2,?2)",
                params![id, encode_f16_le(&[1.0, 0.0])]).unwrap();
        }
        db.execute("UPDATE bot_episodes SET embed_state='embedded'", []).unwrap();
        (launch, child)
    };
    search::invalidate_bot_cache("wire");
    let query = "needle private-query";
    for (i, (mcp_path, error, reason)) in [
        (false, None, None),
        (true, None, None),
        (false, Some(EmbedError::Timeout), Some("embed_timeout")),
        (true, Some(EmbedError::Unavailable("private-error /tmp/private-path".into())), Some("embed_unavailable")),
        (false, None, Some("fts_only")),
    ].into_iter().enumerate() {
        let embedder = SearchEmbedder(error);
        let run = |cmd| rt.block_on(bot_command_async_with_embedder(
            &history, if mcp_path { helper } else { main }, cmd,
            (reason != Some("fts_only")).then_some(&embedder as &dyn Embedder),
        ));
        let (payload, chars) = if mcp_path {
            let id = "rpc-🦀-\\\"".repeat(24);
            let request = json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"memory_search","arguments":{"query":query,"limit":12,"max_chars":100000}}});
            let rpc = mcp::handle_message(&request, true, &|ask| {
                let bytes = serde_json::to_vec(&ask).unwrap();
                let Action::Bot(Ask::MemorySearch { command }) = serde_json::from_slice(&bytes).unwrap() else { panic!() };
                run(command)
            }).unwrap();
            assert_eq!(rpc["id"], id);
            assert_eq!(rpc["result"]["isError"], false);
            let text = rpc["result"]["content"][0]["text"].as_str().unwrap();
            (text.to_owned(), rpc.to_string().chars().count())
        } else {
            let cmd = parse_search_cli_args(["--query", query, "--max-chars", "999999", "--limit", "12"]
                .into_iter().map(Into::into)).unwrap();
            let text = run(cmd).unwrap();
            let chars = text.chars().count();
            (text, chars)
        };
        assert!(chars + 1 <= RESPONSE_CAP);
        let result: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(result["meta"]["conflict_rule"], CONFLICT_RULE);
        let hits = result["hits"].as_array().unwrap();
        assert!(!hits.is_empty() && hits.len() < 12);
        assert!(hits[0]["snippet"].as_str().unwrap().contains('🦀'));
        let ids: Vec<_> = hits.iter().map(|h| h["episode_id"].as_i64().unwrap()).collect();
        wait_for_events(&history, i as i64 + 1);
        let db = history.db().unwrap();
        let mut stmt = db.prepare("SELECT * FROM bot_episode_search_events ORDER BY id DESC LIMIT 1").unwrap();
        assert_eq!(stmt.column_count(), 17);
        let mut rows = stmt.query([]).unwrap();
        let event = rows.next().unwrap().unwrap();
        assert_eq!(event.get::<_, usize>("id").unwrap(), i + 1);
        assert_eq!(event.get::<_, String>("bot_id").unwrap(), "wire");
        assert_eq!(event.get::<_, Option<String>>("reader_bot_id").unwrap(), None);
        assert_eq!(event.get::<_, String>("role").unwrap(), if mcp_path { "helper" } else { "main" });
        assert_eq!(event.get::<_, String>("transport").unwrap(), if mcp_path { "mcp" } else { "cli" });
        assert_eq!(event.get::<_, i64>("launch_id").unwrap(), if mcp_path { helper_id } else { main_id });
        assert_eq!(event.get::<_, i64>("turn").unwrap(), 1);
        assert!(event.get::<_, i64>("ms_since_rotation").unwrap() >= 5000);
        let embed = event.get::<_, i64>("embed_latency_ms").unwrap();
        assert_eq!(embed > 0, reason != Some("fts_only"));
        assert!(event.get::<_, i64>("total_latency_ms").unwrap() >= embed);
        assert_eq!(event.get::<_, bool>("warm").unwrap(), i == 1);
        assert_eq!(event.get::<_, usize>("hit_count").unwrap(), ids.len());
        assert_eq!(event.get::<_, String>("hit_episode_ids").unwrap(), json!(ids).to_string());
        assert_eq!(event.get::<_, usize>("response_chars").unwrap(), chars);
        assert_eq!(event.get::<_, bool>("degraded").unwrap(), reason.is_some());
        assert_eq!(event.get::<_, Option<String>>("fallback_reason").unwrap().as_deref(), reason);
        assert!(!format!("{event:?}").contains("private-"));
        eprintln!("mcp={mcp_path} reason={reason:?} hits={} chars={chars}", ids.len());
    }
}
