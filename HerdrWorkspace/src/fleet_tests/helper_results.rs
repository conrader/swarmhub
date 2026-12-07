//! A helper stopped for going too long without an answer leaves its last output as its answer, and the bot that
//! asked for it gets that output instead of "closed without a saved answer".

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
