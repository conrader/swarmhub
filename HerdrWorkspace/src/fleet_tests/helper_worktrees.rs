//! A helper started with `--worktree` makes and removes its own git worktree; the workspace runs no git. When the
//! helper has ended and its worktree folder is still there, the parent bot's outcome message says so.

use super::job_delivery::{FakeCore, session, terminal, workspace};
use crate::{bots::testing, helpers::worktree, history};
use rusqlite::params;
use serde_json::json;

#[tokio::test]
async fn the_parent_hears_of_a_worktree_its_helper_left_behind() {
    let (tmp, history) = testing::journal(&["Infra"]);
    let w = workspace(tmp.path(), history);
    let core = FakeCore::start(&w.core.0);
    let parent = session(&w.history, "infra-id", "t7", 42, "idle");
    let parent_key = parent["labels"]["swarmhub.launch"].as_str().unwrap().to_owned();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    let mut ended = Vec::new();
    for (name, address, created, keeps) in [("kept", "t8", 43, true), ("tidy", "t9", 44, false)] {
        let (launch, key) = w
            .history
            .start_launch("core", &format!("{name}-t7"), "Audit one module", None, "{}", "")
            .unwrap()
            .unwrap();
        let shown = terminal(&format!("{name}-t7"), &key, address, created, "done");
        w.history
            .finish(launch, history::State::Sent, None, Some(&serde_json::from_value(shown.clone()).unwrap()))
            .unwrap();
        let plan = worktree::plan(repo.clone(), name, &key, None);
        {
            let db = w.history.db().unwrap();
            db.execute(
                "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(?1,?2,?3,'hard','fixture','small')",
                params![launch, parent_key, name],
            )
            .unwrap();
            worktree::remember(&db, launch, &plan).unwrap();
        }
        // The helper made its worktree; one kept it, the other removed it before answering.
        if keeps {
            std::fs::create_dir_all(plan.path()).unwrap();
        }
        crate::history::publish_reply(w.history.file(), &key, "Agent", "Done.", None).unwrap();
        crate::bots::helper_followups::register(&w.history, &parent_key, name, "Merge it").unwrap();
        let mut shown = shown;
        shown["state"] = json!("finished");
        ended.push(shown);
    }
    let mut all = vec![parent];
    all.extend(ended.iter().cloned());
    core.agents(all);
    let agents: Vec<crate::core::Terminal> =
        ended.into_iter().map(|shown| serde_json::from_value(shown).unwrap()).collect();
    let pending = crate::bots::helper_followups::pending(&w.history).unwrap();
    crate::bots::helper_followups::check(&w.history, "core", &agents, pending).unwrap();
    let told: Vec<String> = w
        .history
        .db()
        .unwrap()
        .prepare("SELECT text FROM bot_outbox WHERE bot='infra-id' ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(told.len(), 2, "{told:?}");
    let kept = told.iter().find(|text| text.contains("helper kept")).unwrap();
    assert!(kept.contains("is still there") && kept.contains("git worktree remove .swarmhub-worktrees/kept-"), "{kept}");
    let tidy = told.iter().find(|text| text.contains("helper tidy")).unwrap();
    assert!(!tidy.contains("still there"), "{tidy}");
}
