//! Several job, helper and SwarmHub notices waiting for one bot are typed as one turn, one section each.
use super::job_delivery::{FakeCore, session, workspace};
use crate::{
    Workspace,
    bots::{self, cli::TellOptions, desk, rules::{self, Kind, Post}, testing},
};

const INFRA: &str = "infra-id";
const SECTION: &str = "\n\n---\n\n";

struct Fixture {
    _tmp: tempfile::TempDir,
    w: Workspace,
    core: FakeCore,
}

impl Fixture {
    fn new() -> Self {
        let (tmp, history) = testing::journal(&["Infra", "Sender"]);
        let w = workspace(tmp.path(), history);
        let core = FakeCore::start(&w.core.0);
        core.agents(vec![session(&w.history, INFRA, "t7", 42, "idle")]);
        Self { _tmp: tmp, w, core }
    }

    fn post(&self, cause: &str, text: &str) -> i64 {
        bots::write(&self.w.history, |ctx| {
            rules::post(ctx, Post { bot: INFRA, text, cause, ..Post::default() })
        })
        .unwrap()
    }

    fn ask(&self, text: &str) -> i64 {
        let sender = testing::bot(&self.w.history, "Sender");
        let message = bots::write(&self.w.history, |ctx| {
            rules::send_with_options(ctx, &sender, None, Kind::Ask, "Infra", text, "test", &TellOptions::default())
        })
        .unwrap()
        .unwrap()
        .id;
        self.w.history.db().unwrap()
            .query_row("SELECT id FROM bot_outbox WHERE message=?1", [message], |r| r.get(0))
            .unwrap()
    }

    async fn drain(&self) {
        for task in desk::drain(&self.w) {
            tokio::time::timeout(std::time::Duration::from_secs(10), task).await.unwrap().unwrap();
        }
    }

    fn typed(&self) -> Vec<String> {
        self.core.writes().iter().map(|write| write["text"].as_str().unwrap().to_owned()).collect()
    }

    /// The row's state and the task it was typed with, its own or the one it was merged into.
    fn row(&self, id: i64) -> (String, Option<i64>) {
        self.w.history.db().unwrap().query_row(
            "SELECT o.state,coalesce(o.task,r.task) FROM bot_outbox o LEFT JOIN bot_outbox_rides r ON r.outbox=o.id
             WHERE o.id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap()
    }
}

fn wake(n: usize) -> String {
    format!("[From SwarmHub] Job wake {n}: the job job-{n} succeeded (exit 0).")
}

#[tokio::test]
async fn five_job_wakes_become_one_turn() {
    let f = Fixture::new();
    let rows: Vec<i64> = (0..5).map(|n| f.post("outcome", &wake(n))).collect();
    f.drain().await;
    let typed = f.typed();
    assert_eq!(typed.len(), 1, "one turn for five wakes: {typed:?}");
    let text = &typed[0];
    let sections = (0..5).map(wake).collect::<Vec<_>>().join(SECTION);
    assert!(text.contains(&sections), "one section each, oldest first: {text}");
    let task = f.row(rows[0]).1.expect("the oldest carries the task");
    for row in rows {
        assert_eq!(f.row(row), ("typed".into(), Some(task)));
    }
    // Nothing is left to type again.
    f.drain().await;
    assert_eq!(f.typed().len(), 1);
}

#[tokio::test]
async fn merged_rows_stay_pending_when_typing_fails() {
    let f = Fixture::new();
    let rows: Vec<i64> = (0..5).map(|n| f.post("outcome", &wake(n))).collect();
    f.core.reject_next_send("blocked");
    f.drain().await;
    assert!(f.typed().is_empty());
    for row in rows {
        assert_eq!(f.row(row), ("pending".into(), None), "row {row}");
    }
    let rides: i64 = f.w.history.db().unwrap()
        .query_row("SELECT count(*) FROM bot_outbox_rides", [], |r| r.get(0)).unwrap();
    assert_eq!(rides, 0);
}

/// The task as Core checks it: the typed text without the person-profile block every prompt gets after it.
fn task_part(typed: &str) -> &str {
    assert!(crate::person_profile::validate_prompt(typed).is_ok(), "Core would refuse {} bytes", typed.len());
    typed.rsplit_once("\n\n[SwarmHub person profile] ").map_or(typed, |(task, _)| task)
}

/// A big wake, a second sized so that both together are exactly `MAX_TASK_BYTES + over` bytes, then three small
/// ones. Gives the typed task and the five states.
async fn fill_to_the_cap(over: usize) -> (String, Vec<String>) {
    let big = |n: usize, size: usize| format!("{}\n{}", wake(n), "x".repeat(size));
    // The first wake, typed alone into a fresh fixture, measures the task without sections.
    let alone = Fixture::new();
    alone.post("outcome", &big(0, 6_000));
    alone.drain().await;
    let base = task_part(&alone.typed()[0]).len();

    let f = Fixture::new();
    let size = (crate::core::MAX_TASK_BYTES + over).checked_sub(base + SECTION.len() + big(1, 0).len()).unwrap();
    let mut rows = vec![f.post("outcome", &big(0, 6_000)), f.post("outcome", &big(1, size))];
    rows.extend((2..5).map(|n| f.post("outcome", &wake(n))));
    f.drain().await;
    let typed = f.typed();
    assert_eq!(typed.len(), 1);
    (task_part(&typed[0]).to_owned(), rows.iter().map(|row| f.row(*row).0).collect())
}

#[tokio::test]
async fn merged_text_respects_the_task_limit() {
    // Exactly at the cap: the second wake is a section, and the small ones behind it wait (oldest first).
    let (task, states) = fill_to_the_cap(0).await;
    assert_eq!(task.len(), crate::core::MAX_TASK_BYTES, "the sections fill the cap exactly");
    assert_eq!(states, ["typed", "typed", "pending", "pending", "pending"]);
    assert!(task.contains(&wake(1)) && !task.contains(&wake(2)));
    // One byte over: the first wake goes alone, and everything behind it waits for the next turn.
    let (task, states) = fill_to_the_cap(1).await;
    assert!(task.len() <= crate::core::MAX_TASK_BYTES);
    assert_eq!(states, ["typed", "pending", "pending", "pending", "pending"]);
    assert!(task.contains(&wake(0)) && !task.contains(&wake(1)) && !task.contains(&wake(2)));
}

#[tokio::test]
async fn messages_and_checkins_are_not_merged() {
    // A background wake (lane 4) runs before a check-in (lane 5). The check-in breaks the merge run.
    let f = Fixture::new();
    let first = f.post("outcome", &wake(0));
    let checkin = f.post("checkin", "[From SwarmHub] Check-in: look at the queue.");
    let second = f.post("outcome", &wake(1));
    f.drain().await;
    let typed = f.typed();
    assert_eq!(typed.len(), 1);
    assert!(typed[0].contains(&wake(0)) && !typed[0].contains("Check-in: look at the queue.") && !typed[0].contains(&wake(1)), "{}", typed[0]);
    assert_eq!(f.row(first).0, "typed");
    assert_eq!(f.row(checkin), ("pending".into(), None));
    assert_eq!(f.row(second), ("pending".into(), None));

    // An ask is not a carrier for the wakes behind it.
    let g = Fixture::new();
    let ask = g.ask("Does the deploy pass?");
    let wake_row = g.post("outcome", &wake(2));
    let note = g.post("note", "[SwarmHub note] Something to look at.");
    g.drain().await;
    let typed = g.typed();
    assert_eq!(typed.len(), 1);
    assert!(typed[0].contains("Does the deploy pass?") && !typed[0].contains(&wake(2)) && !typed[0].contains("Something to look at"));
    assert_eq!(g.row(ask).0, "typed");
    assert_eq!(g.row(wake_row), ("pending".into(), None));
    assert_eq!(g.row(note), ("pending".into(), None));
}

#[tokio::test]
async fn deferred_tells_ride_in_front_of_merged_notices() {
    let f = Fixture::new();
    let sender = testing::bot(&f.w.history, "Sender");
    bots::write(&f.w.history, |ctx| {
        rules::send_with_options(ctx, &sender, None, Kind::Tell, "Infra", "The build server moved to build-2.", "test", &TellOptions::default())
    }).unwrap().unwrap();
    let rows: Vec<i64> = (0..2).map(|n| f.post("note", &wake(n))).collect();
    f.drain().await;
    let typed = f.typed();
    assert_eq!(typed.len(), 1);
    let text = &typed[0];
    let tell = text.find("build-2").expect("the tell rides");
    let task = text.find("\n\n---\n\nYour task:\n\n").expect("task header");
    let notices = text.find(&format!("{}{SECTION}{}", wake(0), wake(1))).expect("both notices, in sections");
    assert!(tell < task && task < notices, "{text}");
    let carrier = f.row(rows[0]).1.unwrap();
    assert_eq!(f.row(rows[1]), ("typed".into(), Some(carrier)));
}

#[tokio::test]
async fn a_quota_requeue_types_merged_wakes_again_as_notices_not_as_tells() {
    let f = Fixture::new();
    let sender = testing::bot(&f.w.history, "Sender");
    bots::write(&f.w.history, |ctx| {
        rules::send_with_options(ctx, &sender, None, Kind::Tell, "Infra", "The build server moved to build-2.", "test", &TellOptions::default())
    }).unwrap().unwrap();
    let rows: Vec<i64> = (0..2).map(|n| f.post("outcome", &wake(n))).collect();
    f.drain().await;
    assert_eq!(f.typed().len(), 1);
    assert_eq!(f.row(rows[1]).0, "typed", "the second wake was merged");
    // The agent reports a quota error before answering: the task and everything it carried go back.
    let launch: String = f.w.history.db().unwrap()
        .query_row("SELECT launch_key FROM journal WHERE launch_key IS NOT NULL ORDER BY id LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let bot = testing::bot(&f.w.history, "Infra");
    let event = crate::bots::quota_fallback::QuotaEvent { provider: "Antigravity".into(), until_ms: i64::MAX / 2, stated: true };
    bots::write(&f.w.history, |ctx| crate::bots::quota_fallback::on_quota(ctx, &bot, Some(&launch), &event, "quota")).unwrap();
    for row in &rows {
        assert_eq!(f.row(*row), ("pending".into(), None), "wake {row} is typed again as a notice");
    }
    // Let the bot work again on its own model, as after going back.
    f.w.history.db().unwrap().execute("DELETE FROM bot_state WHERE key LIKE 'quota%'", []).unwrap();
    // The old agent ended; the bot's next agent takes the work.
    f.core.agents(vec![session(&f.w.history, INFRA, "t8", 43, "idle")]);
    f.drain().await;
    let typed = f.typed();
    assert_eq!(typed.len(), 2, "{typed:?}");
    let text = &typed[1];
    let task = text.find("Your task:").expect("task header");
    let wakes = text.find(&format!("{}{SECTION}{}", wake(0), wake(1))).expect("both wakes, in sections");
    assert!(task < wakes, "the wakes are the task, not quiet messages: {text}");
    if let Some(lead) = text.find("Messages from other bots") {
        assert!(lead < task && !text[lead..task].contains("Job wake"), "{text}");
    }
    assert!(text[..task].contains("build-2"), "the tell rides again in front: {text}");
}

#[tokio::test]
async fn completions_exchange_outcomes_goal_and_mission_notes_are_never_merged() {
    // Each kind sits right behind a wake that could carry it: the wake goes alone.
    for kind in ["completion", "exchange", "goal", "mission"] {
        let f = Fixture::new();
        let carrier = f.post("outcome", &wake(0));
        let special = format!("[From SwarmHub] The {kind} row.");
        let row = f.post(if kind == "goal" || kind == "mission" { "note" } else { "outcome" }, &special);
        {
            let db = f.w.history.db().unwrap();
            db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
            match kind {
                // Its own delivery is not due yet: only whether the wake carries it is looked at.
                "completion" => db.execute(
                    "INSERT INTO job_deliveries(job_id,attempt,outbox,retry_ms) VALUES('job-x',1,?1,?2)",
                    rusqlite::params![row, i64::MAX / 2],
                ),
                "exchange" => db.execute("UPDATE bot_outbox SET message=999 WHERE id=?1", [row]),
                "goal" => db.execute("UPDATE bot_outbox SET goal=999 WHERE id=?1", [row]),
                _ => db.execute("UPDATE bot_outbox SET mission=999 WHERE id=?1", [row]),
            }
            .unwrap();
            db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        }
        f.drain().await;
        let typed = f.typed();
        assert!(!typed.is_empty(), "{kind}: one row is typed");
        if kind == "exchange" {
            // Exchange outcomes (priority lane 1) preempt background wakes (lane 5) and never merge them.
            assert!(typed[0].contains(&special) && !typed[0].contains(&wake(0)), "{kind}: {}", typed[0]);
            assert_eq!(f.row(row).0, "typed", "{kind}");
            assert_eq!(f.row(carrier), ("pending".into(), None), "{kind}");
        } else {
            assert!(typed[0].contains(&wake(0)) && !typed[0].contains(&special), "{kind}: {}", typed[0]);
            assert_eq!(f.row(carrier).0, "typed", "{kind}");
        }
        let rode: bool = f.w.history.db().unwrap()
            .query_row("SELECT EXISTS(SELECT 1 FROM bot_outbox_rides WHERE outbox=?1)", [row], |r| r.get(0))
            .unwrap();
        assert!(!rode, "{kind}: never merged into another task");
    }
}

#[tokio::test]
async fn a_fleet_note_is_shown_again_when_the_turn_was_not_sent() {
    let f = Fixture::new();
    crate::fleet_notes::set(&f.w.history.db().unwrap(), "deploy", "Frozen until Friday", "person", 5).unwrap();
    f.post("outcome", &wake(0));
    f.core.reject_next_send("blocked");
    f.drain().await;
    assert!(f.typed().is_empty(), "the send failed");
    f.w.history.db().unwrap().execute("UPDATE bot_outbox SET retry_after_ms=0", []).unwrap();
    f.drain().await;
    let typed = f.typed();
    assert_eq!(typed.len(), 1);
    assert!(typed[0].contains("Fleet notes: deploy: Frozen until Friday."), "{}", typed[0]);
    // Seen once delivered.
    let launch: String = f.w.history.db().unwrap()
        .query_row("SELECT launch_key FROM journal WHERE launch_key IS NOT NULL ORDER BY id DESC LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(crate::fleet_notes::unseen(&f.w.history.db().unwrap(), &launch, true).unwrap(), None);
}
