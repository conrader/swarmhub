use super::job_delivery::{AUTH, FakeCore, ORIGIN, TestApi, session, terminal, workspace};
use crate::{
    Workspace,
    bots::{desk, rotation, testing},
    core::Terminal,
    history,
};
use rusqlite::params;
use serde_json::{Value, json};

struct Fixture {
    tmp: tempfile::TempDir,
    w: Workspace,
    core: FakeCore,
    agent: Value,
}

impl Fixture {
    fn new(tokens: i64, state: &str, since: i64) -> Self {
        let (tmp, history) = testing::journal(&["Infra"]);
        let w = workspace(tmp.path(), history);
        let core = FakeCore::start(&w.core.0);
        let mut agent = session(&w.history, "infra-id", "t7", 42, state);
        agent["status_ms"] = json!(since);
        let usage = json!({"context_tokens":tokens,"total_tokens":9999999}).to_string();
        w.history
            .db()
            .unwrap()
            .execute(
                "UPDATE journal SET session_usage=? WHERE launch_key=?",
                params![usage, agent["labels"]["swarmhub.launch"].as_str().unwrap()],
            )
            .unwrap();
        core.agents(vec![agent.clone()]);
        Self {
            tmp,
            w,
            core,
            agent,
        }
    }

    async fn rotate(&self) {
        let agent: Terminal = serde_json::from_value(self.agent.clone()).unwrap();
        let _ = rotation::rotate_if_due(&self.w, "core", &agent).await;
    }

    fn assert_rotations(&self, count: usize) {
        assert_eq!(self.core.writes().len(), count);
        let db = self.w.history.db().unwrap();
        let rotations: usize = db
            .query_row("SELECT count(*) FROM bot_context_rotations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rotations, count);
        let notices: usize = db
            .query_row(
                "SELECT count(*) FROM bot_history WHERE code IN ('context_rotation', 'context_rotation_result')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(notices, 0, "routine rotation should not write chat notices");
        let staged = rotation::stage_handoff(&db, "infra-id", self.tmp.path()).unwrap();
        assert_eq!(staged.is_some(), count == 1);
        if let Some((dir, hint)) = staged {
            assert!(hint.contains("conversation-so-far.md"));
            assert!(
                std::fs::read_to_string(dir.path().join("1-conversation-so-far.md"))
                    .unwrap()
                    .contains("Fixture first task")
            );
        }
    }
}

#[tokio::test]
async fn awake_below_context_limit_keeps_session() {
    let f = Fixture::new(99_999, "done", history::now());
    f.rotate().await;
    f.assert_rotations(0);
}

#[tokio::test]
async fn rotation_handoff_shows_the_current_todo_queue() {
    let f = Fixture::new(100_000, "idle", history::now() - rotation::POST_REPLY_GRACE_MS);
    f.rotate().await;
    let db = f.w.history.db().unwrap();
    // Work can change between the rotation and the next launch.
    let task = crate::bots::todos::create(&db, "infra-id", "Finish OAuth setup", "queued", "user", None, history::now())
        .unwrap().unwrap();
    crate::bots::todos::create(&db, "infra-id", "Old helper", "in_progress", "helper", None, history::now())
        .unwrap().unwrap();
    let (dir, _) = rotation::stage_handoff(&db, "infra-id", f.tmp.path()).unwrap().unwrap();
    let text = std::fs::read_to_string(dir.path().join("1-conversation-so-far.md")).unwrap();
    assert!(text.contains(&format!("#todo-{} [queued] <1m Finish OAuth setup", task.id)));
    assert!(text.contains("Fixture first task"));
    assert!(!text.contains("Old helper"));
}

#[tokio::test]
async fn idle_at_context_limit_rotates_once_with_handoff() {
    let f = Fixture::new(100_000, "idle", history::now() - rotation::POST_REPLY_GRACE_MS);
    f.rotate().await;
    f.rotate().await;
    f.assert_rotations(1);
}

#[tokio::test]
async fn failed_rotation_records_only_failure_notice() {
    let f = Fixture::new(100_000, "idle", history::now() - rotation::POST_REPLY_GRACE_MS);
    f.core.reject_next_kill("kill_failed");
    let agent: Terminal = serde_json::from_value(f.agent.clone()).unwrap();
    assert!(rotation::rotate_if_due(&f.w, "core", &agent).await.is_err());
    assert!(f.core.writes().is_empty());
    let db = f.w.history.db().unwrap();
    let rotations: usize = db
        .query_row("SELECT count(*) FROM bot_context_rotations", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(rotations, 1);
    let mut stmt = db
        .prepare("SELECT code, text FROM bot_history ORDER BY id")
        .unwrap();
    let rows: Vec<(Option<String>, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![(
            Some("context_rotation_result".to_owned()),
            "Automatic session rotation did not finish. Check the session before retrying manually.".to_owned(),
        )]
    );
}

#[tokio::test]
async fn idle_ttl_rotates_at_lower_context_limit() {
    let below = Fixture::new(89_999, "done", history::now() - 7_200_000);
    below.rotate().await;
    below.assert_rotations(0);

    let f = Fixture::new(90_000, "done", history::now() - 7_200_000);
    f.rotate().await;
    f.assert_rotations(1);
}

#[tokio::test]
async fn busy_pending_outbox_rotates_at_100k_after_grace_before_delivering() {
    let f = Fixture::new(100_000, "done", history::now() - rotation::POST_REPLY_GRACE_MS);
    let now = history::now();
    let outbox_id: i64 = f
        .w
        .history
        .db()
        .unwrap()
        .query_row(
            "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms,retry_after_ms)
             VALUES('infra-id','message','Next queued task at turn boundary','pending',?1,?2,0)
             RETURNING id",
            params![now, now + 600_000],
            |r| r.get(0),
        )
        .unwrap();
    for task in desk::drain(&f.w) {
        task.await.unwrap();
    }
    f.assert_rotations(1);
    let (state, retry_after_ms): (String, i64) = f
        .w
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT state, retry_after_ms FROM bot_outbox WHERE id=?1",
            [outbox_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        state, "pending",
        "queued message stays pending for the fresh session instead of typing into the 100k session"
    );
    assert_eq!(
        retry_after_ms, 0,
        "turn-boundary rotation should not add retry_unavailable backoff"
    );
}

#[tokio::test]
async fn typing_outbox_defers_rotation_until_pending() {
    let f = Fixture::new(110_000, "done", history::now() - rotation::POST_REPLY_GRACE_MS);
    let now = history::now();
    let outbox_id: i64 = f
        .w
        .history
        .db()
        .unwrap()
        .query_row(
            "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms,retry_after_ms)
             VALUES('infra-id','message','In-flight delivery','typing',?1,?2,0)
             RETURNING id",
            params![now, now + 600_000],
            |r| r.get(0),
        )
        .unwrap();
    f.rotate().await;
    f.assert_rotations(0);
    f.w.history
        .db()
        .unwrap()
        .execute(
            "UPDATE bot_outbox SET state='pending' WHERE id=?1",
            [outbox_id],
        )
        .unwrap();
    f.rotate().await;
    f.assert_rotations(1);
}

#[tokio::test]
async fn rotation_handoff_strips_swarmhub_boilerplate_and_caps_size() {
    let f = Fixture::new(100_000, "done", history::now() - rotation::POST_REPLY_GRACE_MS);
    let key = f.agent["labels"]["swarmhub.launch"].as_str().unwrap();
    let standing: String = (0..60)
        .map(|i| format!("- Standing SwarmHub rule {i} duplicated into every launch.\n"))
        .collect();
    let db = f.w.history.db().unwrap();
    db.execute(
        "UPDATE journal SET text=?1 WHERE launch_key=?2",
        params![
            format!(
                "[SwarmHub notes for the bot \"Infra\"] These hold for this whole conversation.\n{standing}\n\
                 [SwarmHub person profile] Time zone Asia/Bangkok. [/SwarmHub person profile]\n\n\
                 Merging and releasing: before merging into main, run `scripts/release-preflight.sh` on the PR branch when the repository has it; if it fails, do not merge.\n\n\
                 Fixture first task: bootstrap cluster."
            ),
            key
        ],
    )
    .unwrap();
    let mut ts = history::now();
    for n in 1..=10 {
        ts += 10;
        db.execute(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES('core','t7',42,'infra-agent','task','sent',?1,?2)",
            params![
                format!("Turn #{n}: deploy PR #{n}10 {}", "x".repeat(800)),
                ts
            ],
        )
        .unwrap();
        ts += 10;
        db.execute(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,reply_for)
             VALUES('core','t7',42,'infra-agent','reply','sent',?1,?2,?3)",
            params![
                format!("Reply #{n}: verified PR #{n}10 {}", "y".repeat(800)),
                ts,
                key
            ],
        )
        .unwrap();
    }
    ts += 10;
    db.execute(
        "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
         VALUES('core','t7',42,'infra-agent','task','sent','[Planned check-in #99, from SwarmHub] Audit.',?1)",
        params![ts],
    )
    .unwrap();
    ts += 10;
    db.execute(
        "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,reply_for)
         VALUES('core','t7',42,'infra-agent','reply','sent','NOTHING TO REPORT',?1,?2)",
        params![ts, key],
    )
    .unwrap();
    ts += 10;
    db.execute(
        "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
         VALUES('core','t7',42,'infra-agent','task','sent','Active hand-off #3093: finish PR #544 and verify.',?1)",
        params![ts],
    )
    .unwrap();
    ts += 10;
    db.execute(
        "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,reply_for)
         VALUES('core','t7',42,'infra-agent','reply','sent','Decided: rotate at 150k; active IDs: #3093, PR #544; next step: ship.',?1,?2)",
        params![ts, key],
    )
    .unwrap();
    drop(db);

    f.rotate().await;
    assert_eq!(f.core.writes().len(), 1);
    let db = f.w.history.db().unwrap();
    let (dir, _hint) = rotation::stage_handoff(&db, "infra-id", f.tmp.path())
        .unwrap()
        .expect("staged handoff");
    let saved = std::fs::read_to_string(dir.path().join("1-conversation-so-far.md")).unwrap();
    assert!(
        saved.len() <= 6 * 1024,
        "handoff should be capped at <= 6 KB, got {} bytes",
        saved.len()
    );
    assert!(!saved.contains("[SwarmHub notes"));
    assert!(!saved.contains("Standing SwarmHub rule"));
    assert!(!saved.contains("SwarmHub person profile"));
    assert!(!saved.contains("Merging and releasing:"));
    assert!(!saved.contains("NOTHING TO REPORT"));
    assert!(saved.contains("hand-off #3093"));
    assert!(saved.contains("PR #544"));
    assert!(saved.contains("next step: ship."));
}

#[tokio::test]
async fn working_helper_and_sleep_defer_until_idle() {
    let mut f = Fixture::new(220_000, "working", 1);
    f.rotate().await;
    f.assert_rotations(0);
    f.agent["status"]["state"] = json!("idle");
    let parent = f.agent["labels"]["swarmhub.launch"].as_str().unwrap();
    let (launch, child) =
        f.w.history
            .start_launch("core", "medium-1-t7", "check", None, "{}", "")
            .unwrap()
            .unwrap();
    let helper = terminal("medium-1-t7", &child, "t8", 43, "working");
    f.w.history
        .finish(
            launch,
            history::State::Sent,
            None,
            Some(&serde_json::from_value(helper.clone()).unwrap()),
        )
        .unwrap();
    f.w.history.db().unwrap().execute("INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(?,?,'medium-1','medium','fixture','small')",
        params![launch,parent]).unwrap();
    f.core.agents(vec![f.agent.clone(), helper]);
    f.rotate().await;
    f.assert_rotations(0);
    f.core.agents(vec![f.agent.clone()]);
    f.w.history
        .db()
        .unwrap()
        .execute("UPDATE bots SET sleeping=1", [])
        .unwrap();
    f.rotate().await;
    f.assert_rotations(0);
    f.w.history
        .db()
        .unwrap()
        .execute("UPDATE bots SET sleeping=0", [])
        .unwrap();
    let viewer = crate::terminal_gate(&f.w, "t7", 42, crate::TerminalAccess::Interactive)
        .read_owned()
        .await;
    f.rotate().await;
    f.assert_rotations(0);
    drop(viewer);
    f.rotate().await;
    f.assert_rotations(1);
}

#[tokio::test]
async fn completed_artifact_footer_unblocks_chat_send() {
    use std::{ffi::CStr, fs::File, os::fd::FromRawFd};
    let mut f = Fixture::new(1, "blocked", 1);
    f.agent["status"] =
        json!({"state":"blocked","app":"antigravity","kind":"permission","msg":"Approve plan"});
    f.core.agents(vec![f.agent.clone()]);
    // Real PTY: the fixture Core reads the same OSC bytes as the terminal emulator.
    let (mut master, mut slave) = (-1, -1);
    let mut name = [0 as libc::c_char; 256];
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                name.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let master_file = unsafe { File::from_raw_fd(master) };
    let _slave_file = unsafe { File::from_raw_fd(slave) };
    assert_eq!(
        unsafe { libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    let path = unsafe { CStr::from_ptr(name.as_ptr()) }.to_str().unwrap();
    let key = f.agent["labels"]["swarmhub.launch"].as_str().unwrap();
    history::publish_reply(
        f.w.history.file(),
        key,
        "Antigravity CLI",
        "Finished",
        Some("agy:test:3"),
    )
    .unwrap();
    f.w.history
        .db()
        .unwrap()
        .execute(
            "INSERT INTO antigravity_terminals SELECT id,? FROM journal WHERE launch_key=?",
            params![path, key],
        )
        .unwrap();
    f.core.artifact_terminal(
        "Finished\n1 artifact · /artifact to review\n> ",
        master_file,
    );
    let api = TestApi::start(f.tmp.path(), &f.w);
    let response = api
        .client
        .post(format!("{ORIGIN}/api/agents/t7/42/messages"))
        .bearer_auth(AUTH)
        .header("origin", ORIGIN)
        .header("content-type", "application/json")
        .body(json!({"text":"Continue"}).to_string())
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );
    assert_eq!(f.core.writes().len(), 1);
}

#[tokio::test]
async fn auth_and_interactive_permissions_keep_chat_blocked() {
    let mut f = Fixture::new(1, "blocked", 1);
    let api = TestApi::start(f.tmp.path(), &f.w);
    for (kind, msg) in [
        ("auth", "Approve plan"),
        ("permission", "Run shell command"),
        ("permission", "Approve plan"),
    ] {
        f.agent["status"] = json!({"state":"blocked","app":"antigravity","kind":kind,"msg":msg});
        f.core.agents(vec![f.agent.clone()]);
        let response = api
            .client
            .post(format!("{ORIGIN}/api/agents/t7/42/messages"))
            .bearer_auth(AUTH)
            .header("origin", ORIGIN)
            .header("content-type", "application/json")
            .body(json!({"text":"Continue"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        assert!(f.core.writes().is_empty());
    }
}
