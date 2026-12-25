//! Global fleet todo summary (`GET /api/fleet/todos`): open promises, open/accepted handoffs & asks,
//! active goals, active scheduled check-ins, and live agent checklists across all active bots.

use super::{Ctx, Settings, plans};
use crate::{Workspace, live_reply::Drafts, todo_steps::TodoStep};
use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FleetTodos {
    pub generated_ms: i64,
    pub promises: Vec<PromiseTodo>,
    pub handoffs: Vec<HandoffTodo>,
    pub goals: Vec<GoalTodo>,
    pub checkins: Vec<CheckinTodo>,
    pub live_checklists: Vec<LiveChecklist>,
    #[serde(default)]
    pub todos: Vec<super::todos::BotTodo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct PromiseTodo {
    pub id: i64,
    pub bot_id: String,
    pub bot_name: String,
    pub text: String,
    pub due_ms: Option<i64>,
    pub created_ms: i64,
    pub overdue: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct HandoffTodo {
    pub id: i64,
    pub kind: String,
    pub state: String,
    pub sender_id: String,
    pub sender_name: String,
    pub receiver_id: String,
    pub receiver_name: String,
    pub text: String,
    pub created_ms: i64,
    pub deadline_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct GoalTodo {
    pub id: i64,
    pub bot_id: String,
    pub bot_name: String,
    pub objective: String,
    pub state: String,
    pub pause: Option<String>,
    pub detail: String,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct CheckinTodo {
    pub id: i64,
    pub bot_id: String,
    pub bot_name: String,
    pub text: String,
    pub schedule: String,
    pub next_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct LiveChecklist {
    pub bot_id: String,
    pub bot_name: String,
    pub launch_key: String,
    pub steps: Vec<TodoStep>,
    /// The same list with its sentence and whether it waits for a helper (`turn_steps`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<crate::turn_steps::View>,
}

pub(crate) async fn route(State(w): State<Workspace>) -> Response {
    let drafts = w.drafts.clone();
    crate::history_http::read(&w.history, move |db| {
        collect(db, &drafts, crate::history::now())
    })
    .await
    .map(|body| Json(body).into_response())
    .unwrap_or_else(IntoResponse::into_response)
}

pub(crate) fn collect(
    db: &Connection,
    drafts: &Drafts,
    now_ms: i64,
) -> rusqlite::Result<FleetTodos> {
    let settings = Settings::load(db)?;
    let zone = crate::person_profile::zone(db, settings.zone())?;
    let ctx = Ctx {
        db,
        now: now_ms,
        set: &settings,
        zone,
        cmd: "",
    };

    let promises: Vec<PromiseTodo> = db
        .prepare_cached(
            "SELECT p.id, p.bot, b.name, p.what, p.due_ms, p.created_ms, p.state
             FROM bot_promises p
             JOIN bots b ON b.id = p.bot AND b.removed_ms IS NULL
             WHERE p.state IN ('open', 'raised', 'overdue')
             ORDER BY p.due_ms ASC NULLS LAST, p.id ASC
             LIMIT 200",
        )?
        .query_map([], |row| {
            let due_ms: Option<i64> = row.get(4)?;
            let state: String = row.get(6)?;
            let overdue = state == "overdue" || due_ms.is_some_and(|due| due < now_ms);
            Ok(PromiseTodo {
                id: row.get(0)?,
                bot_id: row.get(1)?,
                bot_name: row.get(2)?,
                text: row.get(3)?,
                due_ms,
                created_ms: row.get(5)?,
                overdue,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    let handoffs: Vec<HandoffTodo> = db
        .prepare_cached(
            "SELECT m.id, m.kind, m.state, m.sender, s.name, m.receiver, r.name, m.text, m.sent_ms, m.deadline_ms
             FROM bot_messages m
             JOIN bots s ON s.id = m.sender AND s.removed_ms IS NULL
             JOIN bots r ON r.id = m.receiver AND r.removed_ms IS NULL
             WHERE m.state IN ('open', 'accepted')
               AND m.kind IN ('handoff', 'ask')
             ORDER BY m.sent_ms DESC, m.id DESC
             LIMIT 200",
        )?
        .query_map([], |row| {
            Ok(HandoffTodo {
                id: row.get(0)?,
                kind: row.get(1)?,
                state: row.get(2)?,
                sender_id: row.get(3)?,
                sender_name: row.get(4)?,
                receiver_id: row.get(5)?,
                receiver_name: row.get(6)?,
                text: row.get(7)?,
                created_ms: row.get(8)?,
                deadline_ms: row.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    let goals: Vec<GoalTodo> = db
        .prepare_cached(
            "SELECT g.id, g.bot, b.name, g.objective, g.state, g.pause, g.detail, g.updated_ms
             FROM bot_goals g
             JOIN bots b ON b.id = g.bot AND b.removed_ms IS NULL
             WHERE g.state IN ('queued', 'running', 'waiting')
             ORDER BY g.updated_ms DESC, g.id DESC
             LIMIT 100",
        )?
        .query_map([], |row| {
            Ok(GoalTodo {
                id: row.get(0)?,
                bot_id: row.get(1)?,
                bot_name: row.get(2)?,
                objective: row.get(3)?,
                state: row.get(4)?,
                pause: row.get(5)?,
                detail: row.get(6)?,
                updated_ms: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    let checkins: Vec<CheckinTodo> = db
        .prepare_cached(
            "SELECT c.id, c.bot, b.name, c.what, c.schedule, c.next_ms
             FROM bot_checkins c
             JOIN bots b ON b.id = c.bot AND b.removed_ms IS NULL
             WHERE c.state = 'planned' AND c.enabled = 1
             ORDER BY c.next_ms ASC NULLS LAST, c.id ASC
             LIMIT 200",
        )?
        .query_map([], |row| {
            let raw_schedule: String = row.get(4)?;
            let schedule = serde_json::from_str::<plans::Schedule>(&raw_schedule)
                .map(|parsed| parsed.words(&ctx))
                .unwrap_or(raw_schedule);
            Ok(CheckinTodo {
                id: row.get(0)?,
                bot_id: row.get(1)?,
                bot_name: row.get(2)?,
                text: row.get(3)?,
                schedule,
                next_ms: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut resolve_bot = db.prepare_cached(
        "SELECT b.id, b.name
         FROM journal j
         JOIN bots b
           ON (j.parent_bot_id IS NOT NULL AND b.id = j.parent_bot_id)
           OR (j.parent_bot_id IS NULL AND b.agent_name = j.agent)
         WHERE j.launch_key = ?1
           AND b.removed_ms IS NULL
         ORDER BY j.id DESC
         LIMIT 1",
    )?;
    let mut live_checklists = Vec::new();
    for (launch_key, steps) in drafts.all_steps() {
        if steps.is_empty() {
            continue;
        }
        let bot: Option<(String, String)> = resolve_bot
            .query_row([&launch_key], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if let Some((bot_id, bot_name)) = bot {
            live_checklists.push(LiveChecklist {
                bot_id,
                bot_name,
                plan: drafts.plans(|plans| plans.view(&launch_key)).flatten(),
                launch_key,
                steps,
            });
        }
    }
    live_checklists.sort_by(|a, b| {
        a.bot_name
            .cmp(&b.bot_name)
            .then_with(|| a.bot_id.cmp(&b.bot_id))
            .then_with(|| a.launch_key.cmp(&b.launch_key))
    });

    let todos = super::todos::collect_fleet(db, now_ms)?;

    Ok(FleetTodos {
        generated_ms: now_ms,
        promises,
        handoffs,
        goals,
        checkins,
        live_checklists,
        todos,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::History;
    use rusqlite::params;

    #[test]
    fn collects_active_promises_handoffs_goals_checkins_and_live_checklists() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace.sqlite3")).unwrap();
        let db = history.db().unwrap();
        let now_ms = 1_796_644_800_000_i64;

        db.execute(
            "INSERT INTO bots (id, name, agent_name, main, created_ms, updated_ms)
             VALUES ('alpha', 'Alpha', 'AlphaAgent', 1, 1000, 1000),
                    ('beta', 'Beta', 'BetaAgent', 0, 1000, 1000),
                    ('gone', 'Gone', 'GoneAgent', 0, 1000, 1000)",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE bots SET removed_ms = 2000 WHERE id = 'gone'",
            [],
        )
        .unwrap();

        // Promises: open (future), open (overdue), done (excluded), removed bot (excluded).
        db.execute(
            "INSERT INTO bot_promises (id, bot, what, due_ms, state, created_ms)
             VALUES (1, 'alpha', 'Later promise', ?1, 'open', 1000),
                    (2, 'beta', 'Overdue promise', ?2, 'open', 1000),
                    (3, 'alpha', 'Finished promise', ?2, 'done', 1000),
                    (4, 'gone', 'Removed bot promise', ?1, 'open', 1000)",
            params![now_ms + 60_000, now_ms - 60_000],
        )
        .unwrap();

        // Work & handoffs/asks.
        db.execute(
            "INSERT INTO bot_work (id, started_by, owner, origin, chain, state, started_ms)
             VALUES (1, 'alpha', 'beta', 'alpha', '[\"alpha\",\"beta\"]', 'open', 1000)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_messages (id, work, kind, sender, receiver, text, state, sent_ms, deadline_ms)
             VALUES (10, 1, 'handoff', 'alpha', 'beta', 'Deploy build', 'accepted', 5000, NULL),
                    (11, 1, 'ask', 'beta', 'alpha', 'Approve schema?', 'open', 6000, 9000),
                    (12, 1, 'tell', 'alpha', 'beta', 'FYI note', 'sent', 7000, NULL),
                    (13, 1, 'handoff', 'alpha', 'gone', 'To removed bot', 'open', 8000, NULL)",
            [],
        )
        .unwrap();

        // Goals: active running, active waiting, completed (excluded), removed bot (excluded).
        db.execute(
            "INSERT INTO bot_goals (id, bot, objective, state, pause, step_limit, detail, created_ms, updated_ms)
             VALUES (20, 'alpha', 'Ship Todo UI', 'running', NULL, 10, 'Coding backend', 1000, 9000),
                    (21, 'beta', 'Review PR', 'waiting', 'blocked', 5, 'Waiting CI', 1000, 8000),
                    (22, 'alpha', 'Old goal', 'completed', NULL, 5, 'Done', 1000, 7000),
                    (23, 'gone', 'Removed goal', 'running', NULL, 5, '', 1000, 9500)",
            [],
        )
        .unwrap();

        // Checkins: planned + enabled, planned + disabled (excluded), cancelled (excluded), removed bot (excluded).
        db.execute(
            "INSERT INTO bot_checkins (id, bot, what, schedule, next_ms, state, enabled, created_ms)
             VALUES (30, 'alpha', 'Check deploy health', '{\"kind\":\"interval\",\"seconds\":3600}', ?1, 'planned', 1, 1000),
                    (31, 'beta', 'Disabled checkin', '{\"kind\":\"interval\",\"seconds\":3600}', ?2, 'planned', 0, 1000),
                    (32, 'alpha', 'Cancelled checkin', '{\"kind\":\"interval\",\"seconds\":3600}', ?2, 'cancelled', 1, 1000),
                    (33, 'gone', 'Removed checkin', '{\"kind\":\"interval\",\"seconds\":3600}', ?2, 'planned', 1, 1000)",
            params![now_ms + 300_000, now_ms + 100_000],
        )
        .unwrap();

        // Journal launches + live steps in Drafts.
        let key_alpha = "00000000000000000000000000000001";
        let key_gone = "00000000000000000000000000000002";
        db.execute(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key, parent_bot_id)
             VALUES ('core1', 'a1', 100, 'AlphaAgent', 'task', 'sent', 'go', 1000, ?1, 'alpha'),
                    ('core1', 'a2', 101, 'GoneAgent', 'task', 'sent', 'go', 1000, ?2, 'gone')",
            params![key_alpha, key_gone],
        )
        .unwrap();

        let drafts = Drafts::default();
        drafts.apply_steps(
            key_alpha,
            vec![
                TodoStep {
                    title: "Inspect DB".into(),
                    status: "done".into(),
                },
                TodoStep {
                    title: "Wire route".into(),
                    status: "in_progress".into(),
                },
            ],
        );
        drafts.apply_steps(
            key_gone,
            vec![TodoStep {
                title: "Should be filtered out".into(),
                status: "pending".into(),
            }],
        );

        let todos = collect(&db, &drafts, now_ms).unwrap();
        assert_eq!(todos.generated_ms, now_ms);

        assert_eq!(todos.promises.len(), 2);
        assert_eq!(todos.promises[0].id, 2);
        assert!(todos.promises[0].overdue);
        assert_eq!(todos.promises[0].bot_name, "Beta");
        assert_eq!(todos.promises[1].id, 1);
        assert!(!todos.promises[1].overdue);

        assert_eq!(todos.handoffs.len(), 2);
        assert_eq!(todos.handoffs[0].id, 11);
        assert_eq!(todos.handoffs[0].kind, "ask");
        assert_eq!(todos.handoffs[0].deadline_ms, Some(9000));
        assert_eq!(todos.handoffs[1].id, 10);
        assert_eq!(todos.handoffs[1].kind, "handoff");
        assert_eq!(todos.handoffs[1].state, "accepted");

        assert_eq!(todos.goals.len(), 2);
        assert_eq!(todos.goals[0].id, 20);
        assert_eq!(todos.goals[0].state, "running");
        assert_eq!(todos.goals[1].id, 21);
        assert_eq!(todos.goals[1].pause.as_deref(), Some("blocked"));

        assert_eq!(todos.checkins.len(), 1);
        assert_eq!(todos.checkins[0].id, 30);
        assert_eq!(todos.checkins[0].bot_id, "alpha");
        assert!(todos.checkins[0].schedule.contains("every"));

        assert_eq!(todos.live_checklists.len(), 1);
        assert_eq!(todos.live_checklists[0].bot_id, "alpha");
        assert_eq!(todos.live_checklists[0].bot_name, "Alpha");
        assert_eq!(todos.live_checklists[0].launch_key, key_alpha);
        assert_eq!(todos.live_checklists[0].steps.len(), 2);

        assert!(todos.todos.is_empty());
    }

    #[test]
    fn collects_bot_todos_in_priority_order_with_recent_done_and_excludes_dismissed() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace.sqlite3")).unwrap();
        let db = history.db().unwrap();
        let now_ms = 1_796_644_800_000_i64;

        db.execute(
            "INSERT INTO bots (id, name, agent_name, main, created_ms, updated_ms)
             VALUES ('alpha', 'Alpha', 'AlphaAgent', 1, 1000, 1000)",
            [],
        )
        .unwrap();

        let q = crate::bots::todos::create(&db, "alpha", "Queued task", "queued", "user", Some("~10m"), now_ms - 5_000)
            .unwrap()
            .unwrap();
        let active = crate::bots::todos::create(&db, "alpha", "Active task", "in_progress", "bot", None, now_ms - 4_000)
            .unwrap()
            .unwrap();
        let fail = crate::bots::todos::create(&db, "alpha", "Failed task", "in_progress", "bot", None, now_ms - 3_000)
            .unwrap()
            .unwrap();
        crate::bots::todos::transition(&db, "alpha", fail.id, "failed", Some("Timed out after 30m"), None, now_ms - 2_000)
            .unwrap()
            .unwrap();
        let recent_done = crate::bots::todos::create(&db, "alpha", "Done today", "queued", "bot", None, now_ms - 10_000)
            .unwrap()
            .unwrap();
        crate::bots::todos::transition(&db, "alpha", recent_done.id, "done", None, None, now_ms - 1_000)
            .unwrap()
            .unwrap();
        let old_done = crate::bots::todos::create(&db, "alpha", "Done 2 days ago", "queued", "bot", None, now_ms - 200_000_000)
            .unwrap()
            .unwrap();
        crate::bots::todos::transition(&db, "alpha", old_done.id, "done", None, None, now_ms - 172_800_000)
            .unwrap()
            .unwrap();
        let dismissed = crate::bots::todos::create(&db, "alpha", "Dismissed task", "queued", "user", None, now_ms - 500)
            .unwrap()
            .unwrap();
        crate::bots::todos::transition(&db, "alpha", dismissed.id, "dismissed", None, None, now_ms - 100)
            .unwrap()
            .unwrap();

        let drafts = Drafts::default();
        let payload = collect(&db, &drafts, now_ms).unwrap();
        let ids: Vec<(i64, &str)> = payload.todos.iter().map(|t| (t.id, t.status.as_str())).collect();
        assert_eq!(
            ids,
            vec![
                (fail.id, "failed"),
                (active.id, "in_progress"),
                (q.id, "queued"),
                (recent_done.id, "done"),
            ]
        );
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["todos"][0]["detail"], "Timed out after 30m");
        assert_eq!(json["todos"][2]["eta"], "~10m");
    }
}
