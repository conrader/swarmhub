use super::super::{Settings, routes, testing};
use super::*;
use crate::history::{History, now, publish_reply};
use serde_json::{Value, json};

const QUIET: &str = "NOTHING TO REPORT";

/// A bot's running session in which the person's first message is answered.
struct Chat {
    _dir: tempfile::TempDir,
    history: History,
    key: String,
}

impl Chat {
    fn new() -> Self {
        let (dir, history) = testing::journal(&["Jarvis"]);
        let key = testing::session(&history, "Jarvis", "t7");
        let chat = Self { _dir: dir, history, key };
        chat.answer("Hello.");
        chat
    }

    fn run(&self, sql: &str, values: impl rusqlite::Params) {
        self.history.db().unwrap().execute(sql, values).unwrap();
    }

    fn count(&self, sql: &str) -> i64 {
        self.history.db().unwrap().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn task(&self, text: &str, origin: &str) -> i64 {
        let agent = testing::bot(&self.history, "Jarvis").agent_name;
        self.history
            .db()
            .unwrap()
            .query_row(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
                 VALUES('core','t7',42,?1,'task','sent',?2,?3,?4) RETURNING id",
                params![agent, text, now(), origin],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Something the workspace typed: its outbox row and its task.
    fn typed(&self, cause: &str, checkin: Option<i64>, quiet: bool, text: &str) -> (i64, i64) {
        let task = self.task(text, "system");
        let outbox = self
            .history
            .db()
            .unwrap()
            .query_row(
                "INSERT INTO bot_outbox(bot,text,cause,checkin,quiet,state,created_ms,give_up_ms,typed_ms,task)
                 VALUES('jarvis-id',?1,?2,?3,?4,'typed',1,2,1,?5) RETURNING id",
                params![text, cause, checkin, quiet, task],
                |row| row.get(0),
            )
            .unwrap();
        (outbox, task)
    }

    fn checkin(&self) -> (i64, i64) {
        self.typed("checkin", Some(7), true, "[Planned check-in #7, from SwarmHub] Is the flag file there?")
    }

    fn wake(&self) -> (i64, i64) {
        let (outbox, task) = self.typed("outcome", None, false, "[From SwarmHub] Trigger #1 fired.");
        self.run(
            "INSERT OR IGNORE INTO triggers(id,name,owner_bot,source_kind,config_json,created_ms,updated_ms)
             VALUES(1,'Orders','jarvis-id','webhook','{}',1,1)",
            [],
        );
        self.run(
            "INSERT INTO trigger_events(id,trigger_id,dedupe_key,summary,created_ms,updated_ms)
             VALUES(?1,1,'event '||?1,'An order',1,1)",
            [outbox],
        );
        self.run("INSERT INTO trigger_event_batches(event,batch,delivered_ms) VALUES(?1,?1,1)", [outbox]);
        (outbox, task)
    }

    /// Saves an answer as the hook does.
    fn answer(&self, text: &str) -> i64 {
        publish_reply(self.history.file(), &self.key, "Agent", text, None).unwrap();
        self.count("SELECT max(id) FROM journal WHERE kind='reply'")
    }

    /// The desk reads the saved answer.
    fn read(&self, reply: i64, text: &str) {
        let set = Settings::load(&self.history.db().unwrap()).unwrap();
        let bot = testing::bot(&self.history, "Jarvis");
        testing::at(&self.history, now(), &set, |ctx| rules::on_reply(ctx, &bot, &self.key, reply, text));
    }

    fn backfill(&self) {
        let set = Settings::load(&self.history.db().unwrap()).unwrap();
        testing::at(&self.history, now(), &set, backfill);
    }

    fn page(&self, before: Option<i64>, after: Option<i64>, limit: usize) -> (Vec<i64>, Option<i64>, Option<bool>) {
        let page = self
            .history
            .read_snapshot(|db| History::page_from_with_options(db, "core", "t7", 42, before, after, limit))
            .unwrap();
        (page.items.iter().map(|item| item.id()).collect(), page.before, page.more)
    }

    fn shown(&self) -> Vec<i64> {
        self.page(None, None, 100).0
    }

    /// The bot as the list shows it: its newest line and its unread count.
    fn listed(&self) -> (Value, Value) {
        let list = routes::directory(&self.history.db().unwrap()).unwrap();
        (list["bots"][0]["last"].clone(), list["bots"][0]["unread"].clone())
    }
}

#[test]
fn a_quiet_check_in_leaves_the_chat_and_the_bot_list_as_they_were() {
    let chat = Chat::new();
    let (shown, listed) = (chat.shown(), chat.listed());
    let (_, task) = chat.checkin();
    assert!(chat.shown().contains(&task), "a check-in without an answer is shown");
    assert_eq!(chat.listed(), listed, "and does not move the bot while its answer is awaited");
    let reply = chat.answer(QUIET);
    // Before the desk has read it: the mark was set together with the answer.
    assert_eq!(chat.shown(), shown);
    chat.read(reply, QUIET);
    assert_eq!(chat.shown(), shown);
    assert_eq!(chat.listed(), listed);
    assert_eq!(chat.count("SELECT count(*) FROM bot_history"), 0, "nothing unread and nothing to notify");
    assert_eq!(chat.count("SELECT count(*) FROM workspace_activity WHERE unread=1"), 1, "only the first answer");
    // The journal keeps both rows for the bot's memory, search and handoffs.
    assert_eq!(chat.count(&format!("SELECT count(*) FROM journal WHERE id IN ({task},{reply})")), 2);
}

#[test]
fn a_quiet_trigger_wake_leaves_nothing_and_one_with_news_is_shown() {
    let chat = Chat::new();
    let shown = chat.shown();
    chat.wake();
    let reply = chat.answer("Nothing to report.");
    chat.read(reply, "Nothing to report.");
    assert_eq!(chat.shown(), shown);
    assert_eq!(chat.count("SELECT count(*) FROM bot_history"), 0);

    let (_, task) = chat.wake();
    let news = "An order needs your answer.";
    let reply = chat.answer(news);
    chat.read(reply, news);
    assert_eq!(chat.shown(), [shown, vec![task, reply]].concat());
    assert_eq!(chat.count("SELECT count(*) FROM bot_history WHERE code='outcome' AND unread=1"), 1);
}

#[test]
fn what_is_more_than_a_quiet_turn_stays() {
    let stays = |name: &str, answer: &str, typed: &dyn Fn(&Chat)| {
        let chat = Chat::new();
        typed(&chat);
        let reply = chat.answer(answer);
        chat.read(reply, answer);
        assert_eq!(chat.count("SELECT count(*) FROM quiet_turns"), 0, "{name}");
        assert_eq!(chat.shown().last(), Some(&reply), "{name}");
    };
    stays("an answer with a reason", "Nothing to report: the flag file is not there yet.", &|chat| {
        chat.checkin();
    });
    stays("an answer with a card", "NOTHING TO REPORT\n\n```choices\nA\nB\n```", &|chat| {
        chat.checkin();
    });
    stays("a check-in that fires once", QUIET, &|chat| {
        chat.typed("checkin", Some(7), false, "[Planned check-in #7, from SwarmHub] Check the backup.");
    });
    stays("an answer to the person", QUIET, &|chat| {
        chat.task("Anything new?", "user");
    });
    stays("a text of the person that reads like a check-in", QUIET, &|chat| {
        chat.task("[Planned check-in #7, from SwarmHub] Is the flag file there?", "user");
    });
    stays("the person wrote before the check-in", QUIET, &|chat| {
        chat.task("Anything new?", "user");
        chat.checkin();
    });
    stays("the person wrote after the check-in", QUIET, &|chat| {
        chat.checkin();
        chat.task("Anything new?", "user");
    });
    stays("a turn that published a file", QUIET, &|chat| {
        chat.checkin();
        chat.run(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,detail,at_ms)
             VALUES('core','t7',42,'jarvis-jarvis','artifact','received','','report.pdf',1)",
            [],
        );
    });
    stays("an outcome that is no trigger", QUIET, &|chat| {
        chat.typed("outcome", None, false, "[From SwarmHub] The helper finished.");
    });
}

#[test]
fn a_check_in_that_carried_another_message_stays_without_its_quiet_answer() {
    let chat = Chat::new();
    let shown = chat.shown();
    let (outbox, task) = chat.checkin();
    let rider = chat.typed("message", None, false, "[Message from the bot Infra] The disk is full.").0;
    chat.run("UPDATE bot_outbox SET task=NULL WHERE id=?1", [rider]);
    chat.run("DELETE FROM journal WHERE id>?1", [task]);
    let reply = chat.answer(QUIET);
    assert_eq!(chat.shown(), shown);
    // What rode along is recorded when the task is confirmed: here after the answer.
    chat.run("INSERT INTO bot_outbox_rides(outbox,carrier,task) VALUES(?1,?2,?3)", params![rider, outbox, task]);
    chat.read(reply, QUIET);
    assert_eq!(chat.shown(), [shown, vec![task]].concat());
}

#[test]
fn pages_are_full_and_end_where_only_quiet_rows_are_left() {
    let chat = Chat::new();
    let quiet_turns = |count: usize| {
        for _ in 0..count {
            chat.checkin();
            chat.answer(QUIET);
        }
    };
    // More quiet rows in one run than a page holds, at both ends and in the middle.
    let mut all = chat.shown();
    quiet_turns(20);
    for turn in 0..8 {
        all.push(chat.task("Go on.", "user"));
        all.push(chat.answer("Done."));
        quiet_turns(if turn == 3 { 20 } else { 1 });
    }
    quiet_turns(20);
    assert_eq!(chat.count("SELECT count(*) FROM quiet_turns"), 2 * 67);
    let (mut read, mut before, mut pages): (Vec<i64>, Option<i64>, usize) = (Vec::new(), None, 0);
    loop {
        let (items, older, _) = chat.page(before, None, 5);
        read = [items.clone(), read].concat();
        pages += 1;
        let Some(older) = older else { break };
        assert_eq!((items.len(), items[0]), (5, older));
        before = Some(older);
    }
    assert_eq!(read, all);
    assert_eq!(pages, all.len().div_ceil(5));

    // A reader at the newest shown row, or at a hidden one, is told that there is nothing newer.
    let newest = *all.last().unwrap();
    let last_hidden = chat.count("SELECT max(id) FROM quiet_turns");
    for after in [newest, newest + 1, last_hidden] {
        assert_eq!(chat.page(None, Some(after), 5), (Vec::new(), None, Some(false)));
    }
    // Rows after a gap: the newest ones and where the older ones go on.
    let (items, gap, more) = chat.page(None, Some(all[0]), 5);
    assert_eq!((items.as_slice(), more), (&all[all.len() - 5..], Some(true)));
    assert_eq!(gap, Some(items[0]));
}

#[test]
fn a_reader_that_holds_a_hidden_row_gets_it_without_text() {
    let chat = Chat::new();
    let (_, task) = chat.checkin();
    let reply = chat.answer(QUIET);
    let withdrawn = |through: i64| -> Vec<Value> {
        let rows = chat.history.read_snapshot(|db| History::withdrawn(db, "core", "t7", 42, through)).unwrap();
        rows.iter().map(|row| serde_json::to_value(row).unwrap()).map(|row| json!([row["id"], row["kind"], row["text"]])).collect()
    };
    assert_eq!(withdrawn(reply), vec![json!([task, "task", ""]), json!([reply, "reply", ""])]);
    assert_eq!(withdrawn(task), vec![json!([task, "task", ""])]);
}

#[test]
fn quiet_turns_from_before_the_marks_are_found_a_few_rows_at_a_time() {
    let chat = Chat::new();
    let mut shown = chat.shown();
    let quiet = |chat: &Chat, wake: bool| {
        let task = if wake { chat.wake().1 } else { chat.checkin().1 };
        (task, chat.answer(QUIET))
    };
    quiet(&chat, false);
    let (_, triggered) = quiet(&chat, true);
    // A check-in that got no answer, and the next one, which did.
    let unanswered = chat.checkin().1;
    quiet(&chat, false);
    // A quiet answer that the person wrote a follow-up to.
    let (asked, quoted) = quiet(&chat, false);
    let followup = chat.task("Why not?", "user");
    chat.run("UPDATE journal SET in_reply_to=?1,reply_excerpt='NOTHING TO REPORT' WHERE id=?2", [quoted, followup]);
    // As the previous server left them, with a Stop of the person after all of them.
    chat.run("DELETE FROM quiet_turns", []);
    chat.run("UPDATE bot_outbox SET outcome='replied'", []);
    chat.run("UPDATE bot_outbox SET outcome='unanswered' WHERE task=?1", [unanswered]);
    chat.run(
        "INSERT INTO bot_history(bot,kind,text,at_ms,unread,notify,code,journal)
         VALUES('jarvis-id','said','NOTHING TO REPORT',1,1,0,'outcome',?1)",
        [triggered],
    );
    chat.run("INSERT INTO bot_state(key,value) VALUES('floor:'||?1,1000000)", [&chat.key]);
    for _ in 0..450 {
        chat.run("INSERT INTO bot_outbox(bot,text,cause,created_ms,give_up_ms) VALUES('jarvis-id','','note',1,2)", []);
    }
    assert_eq!(chat.listed().1, 1);

    chat.backfill();
    assert_eq!(chat.count("SELECT count(*) FROM quiet_turns"), 0, "one step looks at 200 rows");
    chat.backfill();
    chat.backfill();
    assert_eq!(chat.count("SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='quiet_turns_backfill'"), 0);
    shown.extend([unanswered, asked, quoted, followup]);
    assert_eq!(chat.shown(), shown);
    assert_eq!(chat.listed().1, 0);
    let lines = |chat: &Chat| {
        rules::entries(&chat.history.db().unwrap(), &rules::Lines { limit: 10, ..Default::default() }).unwrap().len()
    };
    assert_eq!(lines(&chat), 0);
    assert_eq!(chat.count("SELECT count(*) FROM bot_history"), 1, "the row itself stays");
    // It is through: a later clock step reads no outbox row again.
    chat.run("DELETE FROM quiet_turns", []);
    chat.backfill();
    assert_eq!(chat.count("SELECT count(*) FROM quiet_turns"), 0);
}

#[test]
fn hidden_rows_are_passed_over_by_their_id() {
    let chat = Chat::new();
    let db = chat.history.db().unwrap();
    let plan = |sql: &str| -> String {
        let mut statement = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let steps: Vec<String> = statement.query_map([], |row| row.get(3)).unwrap().map(Result::unwrap).collect();
        steps.join("\n")
    };
    let page = plan(&format!(
        "SELECT journal.id,text FROM journal WHERE core_id='core' AND address='t7' AND created_ms=42 AND journal.id<9
         AND {} ORDER BY journal.id DESC LIMIT 31",
        crate::warm::SHOWN
    ));
    assert!(page.contains("SEARCH journal USING INDEX by_session (core_id=? AND address=? AND created_ms=? AND id<?)"), "{page}");
    assert!(page.contains("USING ROWID SEARCH ON TABLE quiet_turns FOR IN-OPERATOR"), "{page}");
    assert!(!page.contains("TEMP B-TREE"), "{page}");
    let rides = plan("SELECT 1 FROM bot_outbox_rides WHERE task=1");
    assert!(rides.contains("bot_outbox_rides_by_task"), "{rides}");
}
