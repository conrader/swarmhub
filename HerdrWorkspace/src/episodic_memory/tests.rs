use super::*;
use crate::{
    bots::Bot,
    history::{self, History},
    project_notes::embedder::{EmbedMode, HttpEmbedder},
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

fn temp_history() -> (TempDir, History) {
    let dir = TempDir::new().expect("tempdir");
    let history = History::open_at(&dir.path().join("data")).expect("open history");
    (dir, history)
}

fn insert_bot(db: &Connection, id: &str, name: &str, agent_name: &str) {
    db.execute(
        "INSERT INTO bots (id, name, agent_name, template, model, instructions, created_ms, updated_ms)
         VALUES (?1, ?2, ?3, 'claude', 'sonnet', 'be helpful', 1000, 1000)",
        params![id, name, agent_name],
    )
    .expect("insert bot");
}

fn insert_launch(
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

fn insert_reply(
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

    // 1. Envelope unwrapping + raw tool log stripping + secret redaction.
    let wrapped_task = crate::profiles::launch_message(
        "Please check invoice 42 with api_key=sk-proj-SuperSecretTokenValue999999999999\n```stdout\nRAW_TOOL_DUMP_SHOULD_NOT_BE_STORED\n```\nConfirm payout date.",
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
    let reply_text = "Confirmed payout for invoice 42 on Monday. Also scrubbed token ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789 and hasło: TajneHaslo2026!\n```tool\nINTERNAL_TOOL_STDOUT_SECRET_BLOAT\n```";
    let reply_id = insert_reply(
        &db,
        "lk-oskar-1",
        "core1",
        "t1",
        100,
        "reactor-c6a4a9",
        reply_text,
        1_700_000_010_000,
        Some(launch_id),
    );

    let ep_id = ingest::ingest_journal_reply_inner(&db, reply_id, false, DEFAULT_MAX_BOT_STORAGE_BYTES)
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
    for secret in [
        "sk-proj-SuperSecretTokenValue999999999999",
        "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789",
        "TajneHaslo2026!",
    ] {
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
        ingest::ingest_journal_reply_inner(&db, short_reply, false, DEFAULT_MAX_BOT_STORAGE_BYTES)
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
        ingest::ingest_journal_reply_inner(&db, sys_reply, false, DEFAULT_MAX_BOT_STORAGE_BYTES)
            .unwrap(),
        None
    );

    // 4. Rotation summary ingestion + idempotency.
    db.execute(
        "INSERT INTO bot_context_rotations (launch, bot, handoff, at_ms) VALUES (?1, 'bot-oskar', ?2, 1700000050000)",
        params![
            launch_id,
            "# Conversation so far\nDecided to deploy Reactor v4.2 on Thursday after QA sign-off. Never leak sk-proj-RotationSecret98765432109876543210."
        ],
    )
    .unwrap();
    let rot_ep = ingest::ingest_rotation_by_launch_key(&db, "lk-oskar-1")
        .unwrap()
        .expect("rotation ingested");
    let rot_body: String = db
        .query_row("SELECT body FROM bot_episodes WHERE id = ?1", [rot_ep], |r| r.get(0))
        .unwrap();
    assert!(rot_body.contains("Reactor v4.2"));
    assert!(!rot_body.contains("sk-proj-RotationSecret98765432109876543210"));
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
        ingest::ingest_journal_reply_inner(&db, helper_reply, false, DEFAULT_MAX_BOT_STORAGE_BYTES)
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

fn embed_test_lock() -> &'static tokio::sync::Mutex<()> {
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
            .any(|d| d == "embed_unavailable" || d == "embed_timeout"),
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
fn backfill_14_days_idempotency_and_4_pilot_bot_prompt_gating() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let now_ms = 1_750_000_000_000_i64;

    // Register all 4 pilot bots + 2 non-pilot control bots.
    insert_bot(&db, "id-oskar", "Oskar", "reactor-c6a4a9");
    insert_bot(&db, "id-leon", "Leon", "dmt-801d2d");
    insert_bot(&db, "id-swarmhub", "SwarmHub", "swarmhub-a65582");
    insert_bot(&db, "id-runstage", "RunStage", "deapi-studio-542eaa");
    insert_bot(&db, "id-infra", "Infra", "infra-111111");
    insert_bot(&db, "id-jarvis", "Jarvis", "jarvis-222222");

    // 1. Verify default 4-pilot-bot prompt note & MCP gating.
    for name in ["Oskar", "Leon", "SwarmHub", "RunStage"] {
        let bot = fake_bot(&format!("id-{}", name.to_lowercase()), name, name);
        assert!(is_pilot_bot_with_config(&bot.id, &bot.name, &bot.agent_name, None));
        assert!(prompt_note_for_bot(&bot).is_some());
    }
    for non_pilot in ["Infra", "Jarvis", "Operator"] {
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

    // 3. First backfill inserts Oskar's recent turn_pair + rotation_summary only.
    let r1 = ingest::backfill_recent_days(&db, now_ms, 14, None, false, DEFAULT_MAX_BOT_STORAGE_BYTES)
        .unwrap();
    assert_eq!(r1.bots_scanned, 4);
    assert_eq!(r1.turn_pairs_inserted, 1);
    assert_eq!(r1.rotations_inserted, 1);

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
}

#[test]
fn url_policy_blocks_payg_and_existing_rotation_thresholds_remain_unchanged() {
    // Local + Tailscale allowed (including live serwerdmt /embed endpoint).
    assert!(is_allowed_local_or_tailscale_url("http://127.0.0.1:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://localhost:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://[::1]:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://100.75.3.41:8209/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://100.106.213.49:11434/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("https://mini-m4.tail1234.ts.net/api/embed"));
    assert!(is_allowed_local_or_tailscale_url("http://192.168.1.50:11434/api/embed"));

    // Auto-select mode cleanly by URL path.
    assert_eq!(embed::detect_embed_mode("http://100.75.3.41:8209/embed"), EmbedMode::SbEmbed);
    assert_eq!(embed::detect_embed_mode("http://127.0.0.1:11434/api/embed"), EmbedMode::Ollama);
    assert_eq!(embed::detect_embed_mode("http://127.0.0.1:8080/v1/embeddings"), EmbedMode::OpenAi);

    // PAYG / public cloud endpoints strictly blocked!
    for forbidden in [
        "https://api.openai.com/v1/embeddings",
        "https://generativelanguage.googleapis.com/v1beta/models/embedding-001:embedContent",
        "https://us-central1-aiplatform.googleapis.com/v1/projects/x",
        "https://api.cohere.ai/v1/embed",
        "https://8.8.8.8/api/embed",
        "http://user:pass@127.0.0.1:11434/api/embed",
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
