use super::job_delivery::{AUTH, FakeCore, ORIGIN, TestApi, session, terminal, workspace};
use crate::{
    Workspace,
    bots::{rotation, testing},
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
        let notices: usize = db
            .query_row(
                "SELECT count(*) FROM bot_history WHERE code='context_rotation'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(notices, count);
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
    let f = Fixture::new(199_999, "done", history::now());
    f.rotate().await;
    f.assert_rotations(0);
}

#[tokio::test]
async fn idle_at_context_limit_rotates_once_with_handoff() {
    let f = Fixture::new(200_000, "idle", history::now());
    f.rotate().await;
    f.rotate().await;
    f.assert_rotations(1);
}

#[tokio::test]
async fn idle_ttl_rotates_at_lower_context_limit() {
    let f = Fixture::new(150_000, "done", history::now() - 7_200_000);
    f.rotate().await;
    f.assert_rotations(1);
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
async fn bound_chat_send_leaves_an_unfenced_artifact_footer_alone() {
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
        .header(crate::DIRECT_SEND_HEADER, crate::DIRECT_SEND_VERSION)
        .header("content-type", "application/json")
        .body(json!({"text":"Continue","expected_core":"core"}).to_string())
        .send()
        .await
        .unwrap();
    assert!(
        response.status() == reqwest::StatusCode::CONFLICT,
        "{}",
        response.text().await.unwrap()
    );
    assert!(f.core.writes().is_empty());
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
            .header(crate::DIRECT_SEND_HEADER, crate::DIRECT_SEND_VERSION)
            .header("content-type", "application/json")
            .body(json!({"text":"Continue","expected_core":"core"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        assert!(f.core.writes().is_empty());
    }
}
