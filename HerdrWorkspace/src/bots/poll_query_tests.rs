//! The queries the server repeats every few seconds: each must keep the plan that reads little, and must answer
//! what the same query answers when SQLite chooses the plan itself.

use super::{circuit_breaker, desk, goals, helper_followups, missions, plans, rules, todos};
use crate::{fast_desk, helpers, history, history::History, triggers};
use rusqlite::{Connection, params_from_iter, types::Value};

const CORE: &str = "core";
const NOW: i64 = 1_000_000;

/// Every query with example parameters, and what its plan must contain.
fn queries() -> Vec<(&'static str, Vec<Vec<Value>>, &'static [&'static str])> {
    let text = |s: &str| Value::Text(s.into());
    let int = Value::Integer;
    let bots = 0..4;
    let live = text(r#"["p0-2","p1-2","h3","h40","h59"]"#);
    let keys = || bots.clone().flat_map(|b| (0..3).map(move |s| Value::Text(format!("p{b}-{s}"))));
    let mut views = Vec::new();
    let mut answers = Vec::new();
    for bot in bots.clone() {
        for agent in [Value::Null, text(&format!("agent{bot}"))] {
            answers.push(vec![text(&format!("p{bot}-2")), text(CORE), agent.clone()]);
            for limit in [0, 7, i64::MAX] {
                views.push(vec![text(&format!("p{bot}-2")), text(CORE), int(limit), live.clone(), int(5), agent.clone(), int(4)]);
            }
        }
    }
    let each = |more: &dyn Fn(i64) -> Vec<Value>| bots.clone().map(more).collect::<Vec<_>>();
    vec![
        (helpers::HELPER_VIEWS, views, &["SEARCH h USING INTEGER PRIMARY KEY (rowid=?)", "SEARCH j USING INTEGER PRIMARY KEY (rowid=?)"]),
        (helpers::LAST_ANSWER, answers, &["r USING COVERING INDEX journal_reply_launches"]),
        (plans::UNANSWERED, vec![vec![int(NOW - 50)], vec![int(0)]], &["o USING INDEX bot_outbox_unanswered_checkins"]),
        (plans::NEWEST_TURN, bots.clone().flat_map(|b| [("zz%", 5, 9, NOW), ("text 1%", 9, 5, NOW), ("zz%", 0, 50, 120), ("zz%", NOW, 0, NOW)]
            .map(|(not, since, window, now)| vec![text(&format!("agent{b}")), text(not), int(since), int(window), int(now)])).collect(),
            &["SEARCH l USING INDEX journal_launch_sessions (agent=?)",
              "SEARCH t USING INDEX journal_session_task_times (core_id=? AND address=? AND created_ms=? AND at_ms>? AND at_ms<?)",
              "SEARCH t USING INDEX journal_launch_sessions (agent=? AND at_ms>? AND at_ms<?)"]),
        (plans::LAST_FIRED, each(&|b| vec![text(&format!("b{b}"))]), &["USING COVERING INDEX bot_checkins_by_bot (bot=?)"]),
        (plans::TRIES, vec![vec![int(1), int(50)]], &["USING COVERING INDEX bot_outbox_checkins (checkin=? AND created_ms>?)"]),
        // By its agent's name, by the launch it is known by, and by one that belongs to another bot or to a helper.
        (goals::NEWEST_USAGE, bots.clone().flat_map(|b| [(format!("agent{b}"), format!("p{b}-2")), ("nobody".into(), format!("p{b}-2")),
                ("nobody".into(), format!("p{}-2", (b + 1) % 4)), ("nobody".into(), "h2".into())]
            .map(|(agent, key)| vec![text(&agent), text(&key), text(&format!("b{b}"))])).collect(),
            &["INDEX journal_usage_by_agent (agent=?)", "SEARCH j USING INDEX sqlite_autoindex_journal_1 (launch_key=?)"]),
        (triggers::WAITING_BATCHES, vec![vec![]], &["SCAN b", "SEARCH e USING INTEGER PRIMARY KEY (rowid=?)"]),
        (triggers::RUNNING_AGAIN, vec![vec![text("")]], &["SCAN b", "SEARCH e USING INTEGER PRIMARY KEY (rowid=?)"]),
        (desk::WATCHED_HELPERS, vec![vec![int(0), text(CORE)], vec![int(40), text(CORE)]], &["SEARCH h USING INTEGER PRIMARY KEY (rowid>?)"]),
        (desk::NOTES_SEEN, keys().map(|key| vec![key, text("text 1")]).collect(), &["MULTI-INDEX OR"]),
        (desk::NUDGE_TURN, keys().map(|key| vec![key]).collect(), &["MULTI-INDEX OR"]),
        (desk::LATEST_TURN_REPLIED, keys().map(|key| vec![key]).collect(), &["MULTI-INDEX OR"]),
        (todos::BOT_PROGRESS, each(&|b| vec![text(&format!("b{b}"))]),
            &["p USING COVERING INDEX journal_agent_launches (agent=?)",
              "j USING COVERING INDEX journal_launch_times (id=?)"]),
        (fast_desk::TASK_STATUSES, vec![vec![]], &["l USING INDEX sqlite_autoindex_journal_1 (launch_key=?)"]),
        (fast_desk::RECENT_MESSAGES, each(&|b| vec![text(&format!("b{b}")), text(&format!("agent{b}")), int(10)]),
            &["USING INDEX journal_parent_bot (parent_bot_id=?)", "USING INDEX journal_conversation_by_agent (agent=?)"]),
        // Sessions with tasks, a helper's, one that has no address yet and one that nobody knows.
        (rules::NEWEST_TASK, keys().chain(["h2", "h41", "late", "nobody"].map(text))
            .flat_map(|key| [i64::MAX, 300, 40, 1].map(|before| vec![key.clone(), int(before)])).collect(),
            &["SEARCH t USING INDEX sqlite_autoindex_journal_1 (launch_key=?)",
              "SEARCH t USING INDEX by_session (core_id=? AND address=? AND created_ms=? AND id<?)"]),
        (rules::RECENT_TELLS, (0..16).map(|n| vec![text(&format!("b{}", n / 4)), text(&format!("b{}", n % 4)), int(50)]).collect(),
            &["m USING INDEX bot_messages_by_", "=? AND sent_ms>?)"]),
        (rules::SENT_IN_WINDOW, each(&|b| vec![text(&format!("b{b}")), int(100)]), &["USING INDEX bot_messages_by_sender (sender=? AND sent_ms>?)"]),
        (helper_followups::PENDING_FOLLOWUPS, vec![vec![]], &["f USING INDEX pending_helper_followups"]),
    ]
}

#[test]
fn open_exchanges_are_found_by_state_and_are_the_same_ones() {
    let (_folder, history) = seeded(3);
    let db = history.db().unwrap();
    db.execute("UPDATE bot_messages SET state='open' WHERE id%7=0", []).unwrap();
    let plan = plan(&db, &rules::exchanges_sql(true));
    assert!(plan.contains("USING INDEX bot_messages_by_state (state=?)"), "{plan}");
    for open in [true, false] {
        let shown = rules::exchanges_sql(open);
        let columns = &shown[..shown.find("FROM bot_messages WHERE").unwrap()];
        let before = format!("{columns}FROM bot_messages WHERE (sender=?1 OR receiver=?1) AND kind IN ('ask','tell','handoff')
            AND (?2=0 OR state IN ('open','accepted')) ORDER BY id DESC LIMIT 100");
        for bot in ["b0", "b1", "b2", "b3"] {
            let bot = Value::Text(bot.into());
            let now = rows(&db, &shown, std::slice::from_ref(&bot));
            assert!(!now.is_empty());
            assert_eq!(now, rows(&db, &before, &[bot, Value::Integer(i64::from(open))]));
        }
    }
}

#[test]
fn ended_goals_and_check_ins_are_not_read_and_the_others_are_the_same_ones() {
    let (_folder, history) = seeded(4);
    let db = history.db().unwrap();
    // `b2` has a queued goal too, but it sleeps.
    for (state, bot) in [("queued", "b0"), ("running", "b1")] {
        let shown = goals::awake_sql(state);
        let plan = plan(&db, &shown);
        assert!(plan.contains("bot_goals USING INDEX bot_goals_active"), "{plan}");
        let columns = &shown[..shown.find("INDEXED BY").unwrap()];
        let before = format!("{columns}WHERE state='{state}' AND NOT EXISTS (SELECT 1 FROM bots WHERE id=bot_goals.bot AND sleeping)
            ORDER BY id LIMIT 64");
        let now = rows(&db, &shown, &[]);
        assert_eq!(now.len(), 1);
        assert_eq!(now[0][1], Value::Text(bot.into()));
        assert_eq!(now, rows(&db, &before, &[]));
    }
    for state in ["pending", "in_review"] {
        let plan = plan(&db, &format!("SELECT objective FROM bot_goal_subtasks WHERE state='{state}' ORDER BY id"));
        assert!(plan.contains("USING INDEX bot_goal_subtasks_by_state (state=?)"), "{plan}");
    }
    for bot in [None, Some("b0"), Some("b3")] {
        for all in [false, true] {
            let shown = plans::checkins_sql(bot.is_some(), all);
            let plan = plan(&db, &shown);
            match (bot, all) {
                (_, false) => assert!(plan.contains("SEARCH c USING INDEX bot_checkins_due (state=?)"), "{plan}"),
                (Some(_), true) => assert!(plan.contains("SEARCH c USING INDEX bot_checkins_by_bot (bot=?)"), "{plan}"),
                (None, true) => {}
            }
            let columns = &shown[..shown.find("FROM bot_checkins c WHERE").unwrap()];
            let before = format!("{columns}FROM bot_checkins c WHERE (?1 IS NULL OR c.bot=?1) AND (?2 OR c.state='planned')
                ORDER BY c.state!='planned', CASE WHEN c.state='planned' THEN c.next_ms END, c.id DESC LIMIT 200");
            let bot = bot.map_or(Value::Null, |bot| Value::Text(bot.into()));
            let now = rows(&db, &shown, std::slice::from_ref(&bot));
            assert!(!now.is_empty());
            assert_eq!(now, rows(&db, &before, &[bot, Value::Integer(i64::from(all))]));
        }
    }
}

/// The queries that were rewritten and not only steered.
const NEWEST_TURN_BEFORE: &str =
    "SELECT max(t.at_ms) FROM journal l JOIN journal t
       ON t.id=l.id OR (t.core_id=l.core_id AND t.address=l.address AND t.created_ms=l.created_ms)
     WHERE l.launch_key IS NOT NULL AND l.agent=?1 AND t.kind='task' AND t.state!='not_sent' AND t.text!=''
       AND t.text NOT LIKE ?2 AND t.at_ms>?3 AND t.at_ms>?4 AND t.at_ms<=?5";
const NEWEST_USAGE_BEFORE: &str =
    "SELECT session_usage FROM journal j WHERE (agent=?1 OR (launch_key=?2
       AND (parent_bot_id IS NULL OR parent_bot_id=?3) AND NOT EXISTS (SELECT 1 FROM helpers WHERE launch=j.id)))
     AND session_usage IS NOT NULL ORDER BY id DESC LIMIT 1";
const LAST_ANSWER_BEFORE: &str =
    "WITH parent_keys(key) AS (
         SELECT ?1 UNION SELECT launch_key FROM journal
         WHERE ?3 IS NOT NULL AND agent=?3 AND core_id=?2 AND launch_key IS NOT NULL
     )
     SELECT h.launch FROM helpers h JOIN journal j ON j.id=h.launch
     JOIN helper_replies r ON r.id=(SELECT id FROM helper_replies WHERE reply_for=j.launch_key
         ORDER BY boundary DESC,captured_ns DESC,id DESC LIMIT 1)
     WHERE h.parent_key IN (SELECT key FROM parent_keys) AND j.core_id=?2
       AND r.boundary>=coalesce((SELECT max(t.id) FROM journal t WHERE t.kind='task' AND t.core_id=j.core_id
         AND t.address=j.address AND t.created_ms=j.created_ms AND t.state!='not_sent'),j.id)
     ORDER BY r.id DESC LIMIT 1";
const RECENT_MESSAGES_BEFORE: &str =
    "SELECT kind, text FROM (
        SELECT id, kind, text FROM journal
        WHERE (parent_bot_id = ?1 OR agent = ?2)
          AND (kind = 'reply' OR (kind = 'task' AND state = 'sent'))
          AND length(trim(text)) > 0
          AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = journal.id)
        ORDER BY id DESC LIMIT ?3
     ) ORDER BY id ASC";

const NEWEST_TASK_BEFORE: &str =
    "SELECT max(t.id) FROM journal l JOIN journal t
       ON t.id=l.id OR (t.core_id=l.core_id AND t.address=l.address AND t.created_ms=l.created_ms)
     WHERE l.launch_key=?1 AND t.kind='task' AND t.state!='not_sent' AND t.detail IS NOT 'fast_desk_direct'
       AND t.detail IS NOT 'fast_desk_action' AND t.detail IS NOT 'quota_choice' AND t.text!='' AND t.id<?2";
const WORK_ARTIFACTS_BEFORE: &str =
    "WITH tasks(id) AS (
        SELECT anchor FROM bot_work WHERE id=?1 AND anchor IS NOT NULL
        UNION
        SELECT task FROM bot_outbox WHERE work=?1 AND task IS NOT NULL
          AND NOT EXISTS (SELECT 1 FROM bot_state WHERE key='person_steered:'||task)
          AND NOT EXISTS (SELECT 1 FROM bot_work WHERE anchor=task AND id!=?1)
     )
     SELECT count(DISTINCT a.id) FROM tasks JOIN journal t ON t.id=tasks.id
     JOIN journal a ON a.core_id=t.core_id AND a.address IS t.address AND a.created_ms=t.created_ms
       AND a.id>t.id AND a.kind='artifact'
     JOIN artifacts ON artifacts.id=a.id
     WHERE (SELECT t.id FROM journal t
            WHERE t.core_id=a.core_id AND t.address IS a.address AND t.created_ms=a.created_ms
              AND t.kind='task' AND t.state!='not_sent' AND t.id<a.id
            ORDER BY t.id DESC LIMIT 1)=t.id";

/// The query as SQLite would plan it by itself.
fn unsteered(sql: &str) -> String {
    match sql {
        helpers::LAST_ANSWER => return LAST_ANSWER_BEFORE.into(),
        fast_desk::RECENT_MESSAGES => return RECENT_MESSAGES_BEFORE.into(),
        plans::NEWEST_TURN => return NEWEST_TURN_BEFORE.into(),
        goals::NEWEST_USAGE => return NEWEST_USAGE_BEFORE.into(),
        rules::NEWEST_TASK => return NEWEST_TASK_BEFORE.into(),
        _ => {}
    }
    let mut sql = sql.replace("CROSS JOIN", "JOIN");
    for alias in ["h", "j", "t", "l", "nl"] {
        sql = sql.replace(&format!("+{alias}."), &format!("{alias}."));
    }
    let mut words = sql.split(' ');
    let mut kept = Vec::new();
    while let Some(word) = words.next() {
        if word == "INDEXED" {
            words.nth(1); // BY, the name; a line break after the name belongs to the next word
            kept.push("\n");
        } else {
            kept.push(word);
        }
    }
    kept.join(" ")
}

fn rows(db: &Connection, sql: &str, with: &[Value]) -> Vec<Vec<Value>> {
    let mut query = db.prepare(sql).unwrap_or_else(|error| panic!("{error}: {sql}"));
    let columns = query.column_count();
    query
        .query_map(params_from_iter(with), |row| (0..columns).map(|at| row.get(at)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn plan(db: &Connection, sql: &str) -> String {
    let mut query = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let mut found = query.raw_query();
    let mut lines = String::new();
    while let Some(row) = found.next().unwrap() {
        lines += &row.get::<_, String>(3).unwrap();
        lines.push('\n');
    }
    lines
}

/// Bots with several sessions, helpers, replies out of order, messages, check-ins, goals and trigger events.
fn seeded(seed: u64) -> (tempfile::TempDir, History) {
    let folder = tempfile::tempdir().unwrap();
    let history = History::open_at(&folder.path().join("data")).unwrap();
    let db = history.db().unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF; BEGIN").unwrap();
    let mut state = seed;
    let mut pick = move |below: i64| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        ((state >> 33) as i64) % below
    };
    let launch = |key: &str, core: &str, agent: &str, state: &str, bot: Option<&str>, at: i64| -> i64 {
        db.query_row(
            "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,parent_bot_id)
             VALUES(?1,?2,'at-'||?1,7,?3,'task',?4,'text '||?6,?6,?5) RETURNING id",
            rusqlite::params![key, core, agent, state, bot, at], |row| row.get(0),
        ).unwrap()
    };
    let mut sessions = Vec::new();
    for bot in 0..4 {
        db.execute("INSERT INTO bots(id,name,agent_name,created_ms,updated_ms,noted_launch) VALUES('b'||?1,'Bot '||?1,'agent'||?1,1,1,'p'||?1||'-2')", [bot]).unwrap();
        for session in 0..3 {
            let key = format!("p{bot}-{session}");
            launch(&key, CORE, &format!("agent{bot}"), "sent", Some(&format!("b{bot}")), pick(200));
            sessions.push(key);
        }
    }
    for n in 0..60 {
        let key = format!("h{n}");
        let core = if pick(8) == 0 { "other" } else { CORE };
        let state = ["sent", "sent", "not_sent", "pending"][pick(4) as usize];
        let id = launch(&key, core, &format!("helper-{n}"), state, None, pick(300));
        db.execute("INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(?1,?2,?3,'easy','t','m')",
            rusqlite::params![id, sessions[pick(9) as usize], key]).unwrap();
        db.execute("INSERT INTO helper_followups(task,launch,bot,instruction,outbox,cancelled) VALUES(?1,?1,'b0','next',?2,?3)",
            rusqlite::params![id, (pick(3) == 0).then_some(id), i64::from(pick(3) == 0)]).unwrap();
        sessions.push(key);
    }
    for n in 0..500 {
        let key = sessions[pick(sessions.len() as i64) as usize].clone();
        let reply = pick(2) == 0;
        let body = if pick(9) == 0 { "  ".to_owned() } else { format!("text {n}") };
        let id: i64 = db.query_row(
            "INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms,parent_bot_id)
             SELECT CASE WHEN ?2 THEN ?1 END,core_id,address,created_ms,agent,CASE WHEN ?2 THEN 'reply' ELSE 'task' END,
                    CASE WHEN ?2 THEN 'received' ELSE ?3 END,?4,?5,CASE WHEN ?6 THEN 'b1' ELSE parent_bot_id END
             FROM journal WHERE launch_key=?1 RETURNING id",
            rusqlite::params![key, reply, ["sent", "not_sent"][usize::from(pick(6) == 0)], body, pick(400), pick(10) == 0],
            |row| row.get(0),
        ).unwrap();
        if reply && pick(3) == 0 {
            db.execute("INSERT INTO journal_reply_boundaries(reply_id,after_id) VALUES(?1,?2)", [id, id - 1 - pick(60)]).unwrap();
            db.execute("INSERT INTO journal_reply_captures(reply_id,captured_ns) VALUES(?1,?2)", [id, pick(5)]).unwrap();
        }
        if !reply && pick(12) == 0 {
            db.execute("INSERT OR REPLACE INTO session_active_task(launch_key,task_id,is_user,dispatched_ms) VALUES(?1,?2,1,1)", rusqlite::params![key, id]).unwrap();
            db.execute("INSERT INTO task_status(task,bot,client_id,revision,state) VALUES(?1,'b0','c'||?1,'r','working')", [id]).unwrap();
        }
    }
    for n in 0..300 {
        let kind = ["tell", "tell", "ask", "handoff"][pick(4) as usize];
        db.execute("INSERT INTO bot_messages(id,work,kind,sender,receiver,text,state,sent_ms) VALUES(?1,1,?2,'b'||?3,'b'||?4,'m','sent',?5)",
            rusqlite::params![n + 1, kind, pick(4), pick(4), pick(200)]).unwrap();
        let checkin = pick(3) == 0;
        db.execute("INSERT INTO bot_outbox(bot,text,cause,created_ms,give_up_ms,message,checkin,state,outcome) VALUES('b1','m',?1,?2,?2,?3,?4,?5,?6)",
            rusqlite::params![if checkin { "checkin" } else { "message" }, pick(200), (!checkin).then_some(n + 1), checkin.then_some(1),
                ["typed", "typed", "failed", "dropped", "pending"][pick(5) as usize], (pick(3) == 0).then_some("replied")]).unwrap();
        if pick(6) == 0 {
            db.execute("INSERT INTO bot_history(bot,kind,text,at_ms,message,notify) SELECT receiver,'message','m',1,id,1 FROM bot_messages WHERE id=?1", [n + 1]).unwrap();
        }
    }
    for n in 1..=40 {
        db.execute("INSERT OR IGNORE INTO triggers(id,name,owner_bot,source_kind,config_json,created_ms,updated_ms) VALUES(?1,'t','b1','webhook','{}',1,1)", [n % 5 + 1]).unwrap();
        db.execute("INSERT INTO trigger_events(id,trigger_id,dedupe_key,summary,created_ms,updated_ms,state) VALUES(?1,?2,?1,'s',1,1,?3)",
            rusqlite::params![n, n % 5 + 1, if pick(2) == 0 { "dispatched" } else { "ignored" }]).unwrap();
        db.execute("INSERT INTO trigger_event_batches(event,delivered_ms) VALUES(?1,?2)", rusqlite::params![n, (pick(3) == 0).then_some(1)]).unwrap();
    }
    for n in 0..80 {
        db.execute("INSERT INTO bot_checkins(bot,what,schedule,next_ms,state,created_ms,last_fired_ms) VALUES('b'||?1,'what '||?2,'{}',?3,?4,1,?5)",
            rusqlite::params![n % 4, n, pick(20), ["planned", "done", "cancelled"][pick(3) as usize], (pick(3) == 0).then_some(pick(300))]).unwrap();
        db.execute("INSERT INTO bot_goals(bot,objective,state,step_limit,created_ms,updated_ms) VALUES('b'||?1,'goal '||?2,?3,1,1,1)",
            rusqlite::params![n % 4, n, ["completed", "stopped"][pick(2) as usize]]).unwrap();
    }
    db.execute_batch(
        "UPDATE bot_goals SET state='queued' WHERE id IN (41,43);
         UPDATE bot_goals SET state='running' WHERE id=42;
         UPDATE bot_goals SET state='waiting' WHERE id=44;
         UPDATE bots SET sleeping=1 WHERE id='b2';
         UPDATE journal SET session_usage=json_object('cost_usd',id) WHERE id%3=0;
         -- A session that has no address yet.
         INSERT INTO journal(launch_key,core_id,agent,kind,state,text,at_ms) VALUES('late','core','agent3','task','pending','text late',900);
         COMMIT",
    ).unwrap();
    drop(db);
    (folder, history)
}

#[test]
fn polled_queries_never_walk_a_whole_core_or_kind() {
    let folder = tempfile::tempdir().unwrap();
    let history = History::open_at(&folder.path().join("data")).unwrap();
    let db = history.db().unwrap();
    let mut all: Vec<(&str, &[&str])> = queries().into_iter().map(|(sql, _, wanted)| (sql, wanted)).collect();
    all.push((history::DROP_STALE_ACTIVE_TASKS, &["nl USING COVERING INDEX sqlite_autoindex_journal_1 (launch_key=?)"]));
    let mut wrong = String::new();
    for (sql, wanted) in all {
        let plan = plan(&db, sql);
        for part in wanted {
            if !plan.contains(part) {
                wrong += &format!("\n{part} is missing in\n{plan}of {sql}\n");
            }
        }
        for line in plan.lines() {
            // One value of `core_id` or `kind` can match every row of the journal.
            if line.contains("(core_id=?)") || line.contains("by_kind (kind=?)")
                || ["journal", "j", "t", "l", "nl", "o", "m", "e", "bot_messages", "bot_outbox"].iter()
                    .any(|table| line == format!("SCAN {table}"))
            {
                wrong += &format!("\n{line} in\n{plan}of {sql}\n");
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

#[test]
fn polled_queries_answer_as_before() {
    let mut found = std::collections::BTreeMap::<&str, usize>::new();
    for seed in 1..=6 {
        let (_folder, history) = seeded(seed);
        let db = history.db().unwrap();
        for (sql, uses, _) in queries() {
            for with in uses {
                let now = rows(&db, sql, &with);
                assert_eq!(now, rows(&db, &unsteered(sql), &with), "seed {seed}, {with:?}: {sql}");
                *found.entry(sql).or_default() += now.len();
            }
        }
        // The deletion: the same sessions stay.
        let left = |sql: &str| {
            db.execute_batch("SAVEPOINT compare").unwrap();
            let gone = db.execute(sql, []).unwrap();
            let kept = rows(&db, "SELECT launch_key,task_id FROM session_active_task ORDER BY 1", &[]);
            db.execute_batch("ROLLBACK TO compare; RELEASE compare").unwrap();
            (gone, kept)
        };
        let now = left(history::DROP_STALE_ACTIVE_TASKS);
        assert_eq!(now, left(&unsteered(history::DROP_STALE_ACTIVE_TASKS)), "seed {seed}");
        *found.entry("deleted").or_default() += now.0;
    }
    // An equal answer proves nothing when there was none.
    for (sql, rows) in found {
        assert!(rows > 0, "no rows for {sql}");
    }
}

/// The desk asks this of every session it starts ahead of its first message, with the writer's mutex held.
#[test]
fn the_newest_task_of_a_session_without_one_is_not_looked_for_in_the_other_sessions() {
    let (_folder, history) = seeded(5);
    let db = history.db().unwrap();
    db.execute(
        "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
         VALUES('fresh',?1,'at-fresh',7,'agent0','task','sent','',1)", [CORE]).unwrap();
    assert_eq!(rules::newest_task(&db, "fresh", None).unwrap(), None);
    let steps = |sql: &str| {
        let mut query = db.prepare(sql).unwrap();
        query.query_row(rusqlite::params!["fresh", i64::MAX], |row| row.get::<_, Option<i64>>(0)).unwrap();
        query.get_status(rusqlite::StatementStatus::VmStep)
    };
    let few = steps(rules::NEWEST_TASK);
    db.execute_batch(
        "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)
         SELECT 'core','at-p0-0',7,'agent0','task','sent','more',i FROM n;",
    ).unwrap();
    assert_eq!(steps(rules::NEWEST_TASK), few, "the tasks of other sessions cost nothing");
}

/// Every reply that reports a block counts them, inside its write transaction.
#[test]
fn a_piece_of_work_counts_the_same_artifacts_without_reading_all_of_them() {
    let mut counted = 0;
    for seed in 1..=6 {
        let (_folder, history) = seeded(seed);
        let db = history.db().unwrap();
        // Artifacts between the tasks of every session, some without data; works that share sessions, whose tasks
        // are also replies, artifacts and refused tasks; and tasks that the person steered.
        db.execute_batch(
            "UPDATE journal SET kind='artifact',state='saved' WHERE kind='reply' AND id%3!=0;
             INSERT INTO artifacts(id,data) SELECT id,x'00' FROM journal WHERE kind='artifact' AND id%7!=0;
             INSERT INTO bot_work(started_by,owner,origin,anchor,chain,started_ms)
                WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<8)
                SELECT 'b1','b1','none',CASE WHEN i%4!=0 THEN i*17 END,'[]',1 FROM n;
             UPDATE bot_outbox SET task=id*2,work=1+id%8 WHERE id%5!=0;
             INSERT INTO bot_state(key,value) SELECT 'person_steered:'||task,'1' FROM bot_outbox WHERE task%11=0;",
        ).unwrap();
        for work in 0..=9 {
            let now = rows(&db, circuit_breaker::WORK_ARTIFACTS, &[Value::Integer(work)]);
            assert_eq!(now, rows(&db, WORK_ARTIFACTS_BEFORE, &[Value::Integer(work)]), "seed {seed}, work {work}");
            let Value::Integer(found) = now[0][0] else { panic!("a count is a number") };
            counted += found;
        }
        let plan = plan(&db, circuit_breaker::WORK_ARTIFACTS);
        for part in ["SEARCH a USING INDEX journal_session_artifacts (core_id=? AND address=? AND created_ms=? AND id>? AND id<?)",
                     "SEARCH n USING INDEX by_session (core_id=? AND address=? AND created_ms=? AND id>?)"] {
            assert!(plan.contains(part), "{plan}");
        }
        assert!(!plan.contains("by_kind"), "{plan}");
    }
    assert!(counted > 0, "an equal answer proves nothing when there was none");
}

#[test]
fn the_feed_reads_only_the_metrics_of_its_missions() {
    let folder = tempfile::tempdir().unwrap();
    let history = History::open_at(&folder.path().join("data")).unwrap();
    assert_eq!(plan(&history.db().unwrap(), missions::METRICS),
        "SEARCH bot_mission_metrics USING INDEX bot_mission_metrics_by_mission (mission=?)\n");
}

#[test]
fn the_poll_indexes_need_no_new_version_and_return_at_the_next_start() {
    let folder = tempfile::tempdir().unwrap();
    let names = "SELECT count(*) FROM sqlite_schema WHERE type='index' AND name IN ('bot_outbox_unanswered_checkins',
        'bot_messages_by_sender','bot_messages_by_receiver','journal_launch_times','journal_reply_launches','trigger_events_urgent',
        'journal_launch_sessions','journal_session_task_times','journal_usage_by_agent','bot_checkins_by_bot','bot_outbox_checkins',
        'bot_goal_subtasks_by_state')";
    let look = |history: &History| {
        let db = history.db().unwrap();
        let number = |sql: &str| db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
        (number(names), number("PRAGMA user_version"), number("PRAGMA cache_size"), number("PRAGMA synchronous"))
    };
    let history = History::open_at(&folder.path().join("data")).unwrap();
    let first = look(&history);
    assert_eq!(first, (12, history::latest_version() as i64, -16_000, 1));
    history.db().unwrap().execute_batch("DROP INDEX journal_launch_times; DROP INDEX journal_reply_launches").unwrap();
    drop(history);
    assert_eq!(look(&History::open_at(&folder.path().join("data")).unwrap()), first);
}
