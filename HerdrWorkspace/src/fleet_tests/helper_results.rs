//! A helper stopped for going too long without an answer leaves its last output as its answer, and the bot that
//! asked for it gets that output instead of "closed without a saved answer". The same goes for one that is stopped on
//! request. A follow-up to a structured helper waits for the end of its turn.

use super::job_delivery::{FakeCore, session, terminal, workspace};
use crate::{bots::testing, history};
use rusqlite::params;
use serde_json::json;

#[tokio::test]
async fn an_unanswered_helper_leaves_its_last_output_as_its_answer_before_it_is_stopped() {
    let (_tmp, history) = testing::journal(&["Infra"]);
    let w = workspace(_tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let parent = session(&w.history, "infra-id", "t7", 42, "idle");
    let parent_key = parent["labels"]["swarmhub.launch"].as_str().unwrap().to_owned();
    let (launch, child) = w
        .history
        .start_launch("core", "audit-t7", "Audit the release notes", None, "{}", "")
        .unwrap()
        .unwrap();
    let helper = terminal("audit-t7", &child, "t8", 43, "done");
    w.history
        .finish(
            launch,
            history::State::Sent,
            None,
            Some(&serde_json::from_value(helper.clone()).unwrap()),
        )
        .unwrap();
    {
        let db = w.history.db().unwrap();
        db.execute(
            "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(?1,?2,'audit','medium','fixture','small')",
            params![launch, parent_key],
        )
        .unwrap();
        // Its task went out 31 minutes ago, longer than the 30 minutes a medium helper may go without answering
        // (a hard one has 2 hours).
        db.execute(
            "UPDATE journal SET at_ms=?2 WHERE id=?1",
            params![launch, history::now() - 31 * 60_000],
        )
        .unwrap();
    }
    crate::bots::helper_followups::register(&w.history, &parent_key, "audit", "Merge the audit")
        .unwrap();
    core.agents(vec![parent.clone(), helper.clone()]);
    core.screen(concat!("Checked 41 of 44 notes.\nexport GH_TOKEN=gh", "p_R2d2C3poX9yZ8wV7uT6sR5qP4oN3mL2kJ1hG\nWrote AUDIT.md with 3 open questions.\n> "));

    crate::helpers::stop_answered(&w).await;

    // It was stopped, and its last output was saved first as its answer.
    let kills: Vec<_> = core
        .writes()
        .into_iter()
        .filter(|write| write["method"] == "terminal.kill")
        .collect();
    assert_eq!(kills.len(), 1, "{:?}", core.writes());
    let (text, source): (String, String) = w
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT text,detail FROM journal WHERE reply_for=?1 AND kind='reply'",
            [&child],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(source, crate::helpers::STOPPED_SOURCE);
    assert!(
        text.starts_with("Stopped after 30 min without a final answer — last output:\n\n")
            && text.contains("Wrote AUDIT.md with 3 open questions.")
            // A token its screen showed is not kept in the saved answer.
            && text.contains("GH_TOKEN=[secret hidden: GitHub token …J1hG]")
            && !text.contains(concat!("gh", "p_R2d2")),
        "{text}"
    );

    // Its bot hears what it did, as with any answer, and not that the work was lost.
    let mut ended = helper.clone();
    ended["state"] = json!("finished");
    core.agents(vec![parent, ended.clone()]);
    let agents: Vec<crate::core::Terminal> = vec![serde_json::from_value(ended).unwrap()];
    let pending = crate::bots::helper_followups::pending(&w.history).unwrap();
    crate::bots::helper_followups::check(&w.history, "core", &agents, pending).unwrap();
    let told: String = w
        .history
        .db()
        .unwrap()
        .query_row("SELECT text FROM bot_outbox WHERE bot='infra-id'", [], |row| row.get(0))
        .unwrap();
    assert!(
        told.contains("was stopped before it gave a final answer")
            && told.contains("Merge the audit")
            && told.contains("Wrote AUDIT.md")
            && !told.contains("without a saved answer"),
        "{told}"
    );
}

#[tokio::test]
async fn an_unexpectedly_closed_helper_saves_exit_reason_and_masked_screen_before_followup() {
    let (_tmp, history) = testing::journal(&["Infra"]);
    let w = workspace(_tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let parent = session(&w.history, "infra-id", "t13j", 42, "idle");
    let parent_key = parent["labels"]["swarmhub.launch"].as_str().unwrap().to_owned();
    let (launch, child) = w
        .history
        .start_launch("core", "easy-3-t13j", "Run the migration check", None, "{}", "")
        .unwrap()
        .unwrap();
    let mut crashed = terminal("easy-3-t13j", &child, "t8", 43, "working");
    crashed["state"] = json!("finished");
    crashed["exit_code"] = json!(1);
    crashed["reason"] = json!("exited");
    w.history
        .finish(
            launch,
            history::State::Sent,
            None,
            Some(&serde_json::from_value(crashed.clone()).unwrap()),
        )
        .unwrap();
    w.history
        .db()
        .unwrap()
        .execute(
            "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(?1,?2,'easy-3','easy','fixture','small')",
            params![launch, parent_key],
        )
        .unwrap();
    crate::bots::helper_followups::register(&w.history, &parent_key, "easy-3", "Inspect migration error")
        .unwrap();
    core.agents(vec![parent.clone(), crashed.clone()]);
    core.screen(concat!(
        "Running cargo check...\nexport GH_TOKEN=gh",
        "p_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8\nerror: database connection refused\n"
    ));

    // A single sweep saves the closed helper's masked screen + exit details BEFORE helper_followups::check runs.
    crate::helpers::stop_answered(&w).await;

    let kills: Vec<_> = core
        .writes()
        .into_iter()
        .filter(|write| write["method"] == "terminal.kill")
        .collect();
    assert!(kills.is_empty(), "{kills:?}");

    let (text, source): (String, String) = w
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT text,detail FROM journal WHERE reply_for=?1 AND kind='reply'",
            [&child],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(source, crate::helpers::CLOSED_SOURCE);
    assert!(
        text.starts_with("Closed without a final answer (reason: exited, exit code: 1) — last output:\n\n")
            && text.contains("error: database connection refused")
            && text.contains("GH_TOKEN=[secret hidden: GitHub token …Q7r8]")
            && !text.contains(concat!("gh", "p_A1b2")),
        "{text}"
    );

    let told: String = w
        .history
        .db()
        .unwrap()
        .query_row("SELECT text FROM bot_outbox WHERE bot='infra-id'", [], |row| row.get(0))
        .unwrap();
    assert!(
        told.contains("Your helper easy-3 closed without a final answer. Its last output is below: check it before you go on.")
            && told.contains("Inspect migration error")
            && told.contains("reason: exited, exit code: 1")
            && told.contains("error: database connection refused")
            && !told.contains(concat!("gh", "p_A1b2"))
            && !told.contains("closed without a saved answer"),
        "{told}"
    );

    // Even after the parent bot rotates to a new session (t143), `helper list` and `helper read easy-3` find it.
    let rotated = session(&w.history, "infra-id", "t143", 50, "idle");
    let rotated_key = rotated["labels"]["swarmhub.launch"].as_str().unwrap().to_owned();
    core.agents(vec![rotated, crashed]);
    let spool = _tmp.path().join("spool");
    std::fs::create_dir_all(&spool).unwrap();
    let listener = crate::helpers::fixture::listen(w.clone(), spool.clone());
    let listed = crate::helpers::fixture::ask(&spool, &rotated_key, crate::helpers::Action::List)
        .await
        .unwrap();
    assert!(listed.contains("easy-3"), "{listed}");
    let read = crate::helpers::fixture::ask(
        &spool,
        &rotated_key,
        crate::helpers::Action::Read { name: "easy-3".into(), lines: None },
    )
    .await
    .unwrap();
    assert!(
        read.contains("Closed without a final answer (reason: exited, exit code: 1)")
            && read.contains("error: database connection refused")
            && !read.contains(concat!("gh", "p_A1b2")),
        "{read}"
    );
    listener.abort();
}

/// The helper `audit` of `infra-id`, with a saved next step, in the terminal `t8` with `status`. Returns the launch key
/// of its parent, its own launch and key, and both terminals.
fn audit_helper(w: &crate::Workspace, status: &str) -> (String, i64, String, [serde_json::Value; 2]) {
    let parent = session(&w.history, "infra-id", "t7", 42, "idle");
    let parent_key = parent["labels"]["swarmhub.launch"].as_str().unwrap().to_owned();
    let (launch, child) =
        w.history.start_launch("core", "audit-t7", "Audit the release notes", None, "{}", "").unwrap().unwrap();
    let helper = terminal("audit-t7", &child, "t8", 43, status);
    w.history
        .finish(launch, history::State::Sent, None, Some(&serde_json::from_value(helper.clone()).unwrap()))
        .unwrap();
    w.history
        .db()
        .unwrap()
        .execute(
            "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(?1,?2,'audit','medium','fixture','small')",
            params![launch, parent_key],
        )
        .unwrap();
    crate::bots::helper_followups::register(&w.history, &parent_key, "audit", "Merge the audit").unwrap();
    (parent_key, launch, child, [parent, helper])
}

/// Claude Code over its stream takes nothing during a turn. The follow-up was refused with "The provider is busy or the
/// intended turn ended.", and the helper then read as one whose task was not delivered.
#[tokio::test]
async fn a_follow_up_to_a_structured_helper_in_its_turn_is_held_and_not_refused() {
    use crate::helpers::{Action, fixture::act};
    let (_tmp, history) = testing::journal(&["Infra"]);
    let w = workspace(_tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let (parent_key, launch, child, terminals) = audit_helper(&w, "working");
    core.agents(terminals.to_vec());
    w.history
        .db()
        .unwrap()
        .execute(
            "INSERT INTO structured_launches(launch_key,turn_transport,provider_session,endpoint,active_logical,address,created_ms)
             VALUES(?1,'claude_stream','session-1','/nonexistent/turn','task:'||?2,'t8',43)",
            params![child, launch],
        )
        .unwrap();

    let sent = act(&w, &parent_key, Action::Send { name: "audit".into(), text: "Use PIP as the narrator".into() })
        .await
        .unwrap();
    assert!(sent.starts_with("Held for audit: it is working on its task"), "{sent}");
    {
        let db = w.history.db().unwrap();
        let (task, state, detail): (i64, String, Option<String>) = db
            .query_row("SELECT id,state,detail FROM journal WHERE text='Use PIP as the narrator'", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!((state.as_str(), detail.as_deref()), ("pending", Some(crate::bots::desk::QUEUE_WAIT)));
        let count = |sql: &str| db.query_row(sql, [task], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(count("SELECT count(*) FROM person_pending WHERE task=?1 AND state='pending'"), 1);
        // No attempt was made, so none can run out before the turn ends.
        assert_eq!(count("SELECT count(*) FROM dispatch_attempts WHERE task=?1"), 0);
    }
    assert!(core.writes().is_empty(), "{:?}", core.writes());

    // The helper goes on with its task, and its bot reads so.
    let listed = act(&w, &parent_key, Action::List).await.unwrap();
    assert!(listed.contains("audit · medium · small · t8 · working · "), "{listed}");
    let read = act(&w, &parent_key, Action::Read { name: "audit".into(), lines: None }).await.unwrap();
    assert!(read.contains("): working\n") && !read.contains("not delivered"), "{read}");
}

/// A bot stopped its working helpers itself. Nothing said so: they had no answer and no error, and the main bot was told
/// that they "stopped without an answer".
#[tokio::test]
async fn a_helper_stopped_on_request_leaves_its_last_output_and_no_silent_end() {
    use crate::helpers::{Action, fixture::act};
    let (_tmp, history) = testing::journal(&["Infra"]);
    let w = workspace(_tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let (parent_key, launch, child, [parent, helper]) = audit_helper(&w, "idle");
    core.agents(vec![parent.clone(), helper.clone()]);
    core.screen(concat!("Read 3 of 9 notes.\nexport GH_TOKEN=gh", "p_R2d2C3poX9yZ8wV7uT6sR5qP4oN3mL2kJ1hG\n> "));
    // An earlier follow-up was refused. It must not hide the task the helper works on.
    let agent: crate::core::Terminal = serde_json::from_value(helper.clone()).unwrap();
    let (refused, _) = w.history.start_task("core", &agent, "Use PIP", None, false, &[]).unwrap();
    w.history.finish(refused, history::State::NotSent, None, None).unwrap();

    let stopped = act(&w, &parent_key, Action::Stop { name: "audit".into() }).await.unwrap();
    assert!(stopped.starts_with("Stopped audit."), "{stopped}");
    let (text, source, after): (String, String, i64) = w
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT r.text,r.detail,b.after_id FROM journal r JOIN journal_reply_boundaries b ON b.reply_id=r.id
             WHERE r.reply_for=?1 AND r.kind='reply'",
            [&child],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((source.as_str(), after), (crate::helpers::STOPPED_SOURCE, launch));
    assert!(
        text.starts_with("Stopped on request before a final answer — last output:\n\n")
            && text.contains("Read 3 of 9 notes.")
            && !text.contains(concat!("gh", "p_R2d2")),
        "{text}"
    );

    let mut ended = helper;
    ended["state"] = json!("finished");
    core.agents(vec![parent, ended.clone()]);
    let agents: Vec<crate::core::Terminal> = vec![serde_json::from_value(ended).unwrap()];
    let pending = crate::bots::helper_followups::pending(&w.history).unwrap();
    crate::bots::helper_followups::check(&w.history, "core", &agents, pending).unwrap();
    let told: String = w
        .history
        .db()
        .unwrap()
        .query_row("SELECT text FROM bot_outbox WHERE bot='infra-id'", [], |row| row.get(0))
        .unwrap();
    assert!(
        told.contains("was stopped before it gave a final answer")
            && told.contains("Merge the audit")
            && !told.contains("without a saved answer"),
        "{told}"
    );
}
