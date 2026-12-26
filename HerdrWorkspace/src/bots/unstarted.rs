//! Messages that were typed into a session without a turn starting. After three minutes the person and the
//! bot in charge hear of each one once, and what they were told is taken back when the turn starts. Nothing
//! here reads a screen, presses a key or types.

use super::{Ctx, Who, desk, notes, plans, rules};
use crate::core::Terminal;
use rusqlite::{OptionalExtension, params};

/// How long a typed message may wait for its turn before it is told.
const NOTE_MS: i64 = 3 * 60_000;
/// A message that never starts is not looked at any longer than this.
const FOLLOW_MS: i64 = 24 * 60 * 60_000;
const PREFIX: &str = "unstarted:";
/// The code of the notice in the bot's chat.
const CODE: &str = "not_taken";

#[derive(serde::Serialize, serde::Deserialize)]
struct Unstarted {
    key: String,
    address: String,
    /// The session's turn when the message was typed.
    turn: u64,
    typed_ms: i64,
    #[serde(default)]
    told: bool,
    /// The notice in the bot's chat, when there is one.
    #[serde(default)]
    notice: Option<i64>,
}

fn state(agent: &Terminal) -> &str {
    agent.status.as_ref().map_or("", |status| status.state.as_str())
}

/// Remembers a message that was typed into a resting session and started nothing. A message typed into a
/// running turn is left out: the turn can take it without another one starting.
pub(crate) fn follow(history: &crate::History, agent: &Terminal, turn: u64, task: i64) {
    let Some(key) = agent.launch_key().filter(|_| matches!(state(agent), "idle" | "done")) else {
        return;
    };
    let _ = super::write(history, |ctx| {
        save(ctx, task, &Unstarted {
            key: key.to_owned(),
            address: agent.address.clone(),
            turn,
            typed_ms: ctx.now,
            told: false,
            notice: None,
        })
    });
}

fn save(ctx: &Ctx<'_>, task: i64, message: &Unstarted) -> rusqlite::Result<()> {
    if let Ok(raw) = serde_json::to_string(message) {
        ctx.db.execute(
            "INSERT OR REPLACE INTO bot_state(key,value) VALUES(?1,?2)",
            params![format!("{PREFIX}{task}"), raw],
        )?;
    }
    Ok(())
}

/// Looks at every message that is followed, with the sessions as Core lists them now.
pub(super) fn check(history: &crate::History, agents: &[Terminal], at: i64) {
    let some = history.reader().is_ok_and(|db| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key GLOB ?1)",
            [format!("{PREFIX}*")],
            |r| r.get(0),
        )
        .unwrap_or(false)
    });
    if some {
        let _ = super::write(history, |ctx| check_on(&Ctx { now: at, ..*ctx }, agents));
    }
}

fn check_on(ctx: &Ctx<'_>, agents: &[Terminal]) -> rusqlite::Result<()> {
    let followed: Vec<(String, String)> = ctx
        .db
        .prepare_cached("SELECT key,value FROM bot_state WHERE key GLOB ?1")?
        .query_map([format!("{PREFIX}*")], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (row, raw) in followed {
        let task: Option<i64> = row.strip_prefix(PREFIX).and_then(|id| id.parse().ok());
        let (Some(task), Ok(mut message)) = (task, serde_json::from_str::<Unstarted>(&raw)) else {
            ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [&row])?;
            continue;
        };
        // The journal's word on the message, whether the person wrote it, and whether the session has
        // replied since.
        let journal: Option<(String, bool, bool)> = ctx
            .db
            .prepare_cached(
                "SELECT state,coalesce(task_origin,'')='user',
                        EXISTS(SELECT 1 FROM journal r WHERE r.kind='reply' AND r.id>j.id AND r.core_id=j.core_id
                               AND r.address=j.address AND r.created_ms=j.created_ms)
                 FROM journal j WHERE id=?1",
            )?
            .query_row([task], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let live = agents
            .iter()
            .find(|agent| agent.launch_key() == Some(message.key.as_str()) && agent.require_live().is_ok());
        let started = live.is_some_and(|agent| {
            agent.turn() > message.turn || matches!(state(agent), "working" | "running")
        });
        let (unstarted, persons) = match &journal {
            // Its delivery has not returned yet, or it was given back to be typed again.
            Some((state, _, _))
                if state == "pending" && !started && ctx.now - message.typed_ms < FOLLOW_MS =>
            {
                continue;
            }
            Some((state, persons, replied)) => (state == "start_not_observed" && !replied && !started, *persons),
            None => (false, false),
        };
        if !unstarted {
            if message.told {
                if let Some(notice) = message.notice {
                    ctx.db.execute("DELETE FROM bot_history WHERE id=?1", [notice])?;
                }
                desk::take_back(ctx, &row, "The message was taken.")?;
            }
            ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [&row])?;
            continue;
        }
        // A session at a prompt or in an error is told of as that.
        let resting = live.is_none_or(|agent| matches!(state(agent), "idle" | "done"));
        if !message.told && resting && ctx.now - message.typed_ms >= NOTE_MS {
            tell(ctx, &row, task, persons, &mut message)?;
            message.told = true;
            save(ctx, task, &message)?;
        }
        if ctx.now - message.typed_ms >= FOLLOW_MS {
            ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [&row])?;
        }
    }
    Ok(())
}

fn tell(ctx: &Ctx<'_>, flag: &str, task: i64, persons: bool, message: &mut Unstarted) -> rusqlite::Result<()> {
    let address = &message.address;
    let report = |whose: String| {
        format!(
            "A message to {whose} was typed into its session ({address}) 3 minutes ago, but no turn has started. Its text may still be in the message box, where the next message would go out together with it. Do not send it a second time before that is checked."
        )
    };
    match super::of_launch(ctx.db, &message.key)? {
        Who::Bot(bot) => {
            let name = notes::line(&bot.name);
            let subject = if persons { "Your message".to_owned() } else { format!("A message to {name}") };
            message.notice = Some(rules::entry(
                ctx,
                &bot.id,
                "notice",
                &format!(
                    "{subject} has not been taken. It was typed into the session ({address}) 3 minutes ago, but no turn has started. Its text may still be in the message box: look in the terminal before you send it again."
                ),
                rules::About { code: Some(CODE), journal: Some(task), ..rules::About::default() },
                true,
                true,
            )?);
            // A note to the main bot about its own session would go into the same box.
            if !bot.main {
                plans::flag(ctx, "unstarted", flag, &report(format!("the bot {name}")))?;
            }
        }
        // A helper has no chat of its own. The bot that started it is in charge.
        Who::Helper => {
            let owner = desk::helper_owner(ctx.db, &message.key);
            if owner.as_ref().is_some_and(|bot| !bot.main) {
                desk::tell_helper_owner(ctx, &message.key, flag, &report("your helper".to_owned()))?;
            } else {
                let whose = owner.map_or_else(|| "a helper".to_owned(), |bot| format!("a helper of the bot {}", notes::line(&bot.name)));
                plans::flag(ctx, "unstarted", flag, &report(whose))?;
            }
        }
        Who::Nobody => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    const RULE: &str = "────────────────────────────────────────";

    fn screen(held: &str, below: &str) -> String {
        format!("● Done.\n\n{RULE}\n❯ {held}\n{RULE}\n  {below}\n")
    }

    fn row(address: &str, key: &str, state: &str, turn: u64) -> Value {
        json!({
            "address": address, "created_ms": 42, "name": "agent", "state": "live", "template": "claude",
            "status": {"state": state}, "turn": turn,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key},
        })
    }

    fn terminal(address: &str, key: &str, state: &str, turn: u64) -> Terminal {
        serde_json::from_value(row(address, key, state, turn)).unwrap()
    }

    /// The chat notices, the flags for the main bot, and the notes waiting for `bot`.
    fn told(history: &crate::History, bot: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
        let db = history.db().unwrap();
        let all = |sql: &str, of: &[&dyn rusqlite::ToSql]| -> Vec<String> {
            let mut stmt = db.prepare(sql).unwrap();
            stmt.query_map(of, |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        };
        (
            all("SELECT text FROM bot_history WHERE code=?1 AND bot=?2 AND unread=1", &[&CODE, &bot]),
            all("SELECT text FROM bot_flags WHERE kind='unstarted'", &[]),
            all("SELECT text FROM bot_outbox WHERE bot=?1 AND state='pending'", &[&bot]),
        )
    }

    fn counts(history: &crate::History, bot: &str) -> (usize, usize, usize) {
        let (chat, flags, notes) = told(history, bot);
        (chat.len(), flags.len(), notes.len())
    }

    fn task(history: &crate::History, agent: &Terminal) -> i64 {
        let (task, _) = history.start_task("core", agent, "Do the work.", None, false, &[]).unwrap();
        history.finish(task, crate::history::State::StartNotObserved, None, None).unwrap();
        task
    }

    fn typed_ms(history: &crate::History, task: i64) -> i64 {
        let raw: String = history
            .db()
            .unwrap()
            .query_row("SELECT value FROM bot_state WHERE key=?1", [format!("{PREFIX}{task}")], |r| r.get(0))
            .unwrap();
        serde_json::from_str::<Unstarted>(&raw).unwrap().typed_ms
    }

    /// The whole way: a long message is pasted, its Enter is lost, and a hint stands below the box.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lost_enter_is_pressed_once_and_a_message_that_still_does_not_start_is_told_once() {
        let (scratch, history) = testing::journal(&["Main", "Operator"]);
        let bot = testing::bot(&history, "Operator");
        let key = testing::session(&history, "Operator", "t1");
        let text = "One line of the work.\n".repeat(66) + "Thanks.";
        let mut shown = row("t1", &key, "idle", 1);
        shown["test_screen"] = json!(screen("", "? for shortcuts"));
        shown["test_after_paste"] = json!(screen("[Pasted text #1 +66 lines]", "paste again to expand"));
        let terminals = Arc::new(Mutex::new(vec![shown]));
        let sends = Arc::new(Mutex::new(Vec::new()));
        let socket = scratch.path().join("core.sock");
        let server =
            desk::tests::spawn_mock_error_core(socket.clone(), terminals.clone(), Arc::default(), sends.clone());
        let w = desk::tests::test_workspace(&history, socket.clone());
        let agent = w.core.agent("t1", 42).await.unwrap();
        let (record, _) = history.start_task("core", &agent, &text, None, false, &[]).unwrap();
        assert!(crate::deliver_or_hold(&w, "core", &agent, record, text.clone()).await.unwrap().is_none());
        assert_eq!(sends.lock().unwrap().len(), 1, "typed once");
        assert_eq!(terminals.lock().unwrap()[0]["test_keys"], json!(["enter"]), "submitted once");

        let typed = typed_ms(&history, record);
        let mut seen = desk::Seen::default();
        desk::watch_at(&w, &mut seen, typed + NOTE_MS - 1).await;
        assert_eq!(counts(&history, &bot.id), (0, 0, 0));
        // A restart between the looks.
        drop(w);
        let w = desk::tests::test_workspace(&history, socket);
        for later in [NOTE_MS, NOTE_MS + 5_000, NOTE_MS + 600_000] {
            desk::watch_at(&w, &mut seen, typed + later).await;
            assert_eq!(counts(&history, &bot.id), (1, 1, 0), "one notice for a message");
        }
        let (chat, flags, _) = told(&history, &bot.id);
        assert!(chat[0].contains("has not been taken") && chat[0].contains("t1"), "{chat:?}");
        assert!(flags[0].contains("the bot Operator"), "{flags:?}");
        assert_eq!(sends.lock().unwrap().len(), 1, "never typed again");
        assert_eq!(terminals.lock().unwrap()[0]["test_keys"], json!(["enter"]), "never submitted again");

        terminals.lock().unwrap()[0]["status"]["state"] = json!("working");
        desk::watch_at(&w, &mut seen, typed + NOTE_MS + 605_000).await;
        assert_eq!(counts(&history, &bot.id), (0, 0, 0), "taken back when the turn starts");
        terminals.lock().unwrap()[0]["status"]["state"] = json!("idle");
        terminals.lock().unwrap()[0]["turn"] = json!(2);
        desk::watch_at(&w, &mut seen, typed + NOTE_MS + 900_000).await;
        assert_eq!(counts(&history, &bot.id), (0, 0, 0));
        server.abort();
    }

    #[test]
    fn a_turn_a_reply_or_the_journal_ends_the_wait_and_a_prompt_or_a_running_turn_is_not_told() {
        let (_scratch, history) = testing::journal(&["Main", "Operator"]);
        let bot = testing::bot(&history, "Operator");
        let key = testing::session(&history, "Operator", "t1");
        let idle = terminal("t1", &key, "idle", 4);
        let follows = |task: i64| {
            history
                .db()
                .unwrap()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key=?1)",
                    [format!("{PREFIX}{task}")],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap()
        };
        let late = |task: i64| typed_ms(&history, task) + NOTE_MS;

        // Typed into a running turn: the turn may take it, so it is not followed.
        let steer = task(&history, &idle);
        follow(&history, &terminal("t1", &key, "working", 4), 4, steer);
        assert!(!follows(steer));

        // A turn that already ended counts as started, although the session rests again.
        let ended = task(&history, &idle);
        follow(&history, &idle, 4, ended);
        check(&history, &[terminal("t1", &key, "idle", 5)], late(ended));
        assert!(!follows(ended));

        // The journal learned of the start by itself.
        let sent = task(&history, &idle);
        follow(&history, &idle, 4, sent);
        history.db().unwrap().execute("UPDATE journal SET state='sent' WHERE id=?1", [sent]).unwrap();
        check(&history, std::slice::from_ref(&idle), late(sent));
        assert!(!follows(sent));

        // Core missed the turn, but the session replied.
        let replied = task(&history, &idle);
        follow(&history, &idle, 4, replied);
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES('core','t1',42,'agent','reply','received','Done.',1)",
                [],
            )
            .unwrap();
        check(&history, std::slice::from_ref(&idle), late(replied));
        assert!(!follows(replied));
        assert_eq!(counts(&history, &bot.id), (0, 0, 0));

        // A session at a prompt is told of as that. The message is told once the session rests or is gone.
        for after in [vec![idle.clone()], Vec::new()] {
            let waiting = task(&history, &idle);
            follow(&history, &idle, 4, waiting);
            let at = late(waiting);
            check(&history, &[terminal("t1", &key, "blocked", 4)], at);
            assert_eq!(counts(&history, &bot.id).0, 0);
            check(&history, &after, at);
            assert_eq!(counts(&history, &bot.id).0, 1);
            check(&history, &[terminal("t1", &key, "idle", 5)], at + 1);
            assert_eq!(counts(&history, &bot.id), (0, 0, 0));
        }
    }

    #[test]
    fn the_bot_that_started_a_helper_is_told_and_the_main_bot_never_of_its_own_session() {
        let (_scratch, history) = testing::journal(&["Main", "Operator"]);
        let (main, owner) = (testing::bot(&history, "Main"), testing::bot(&history, "Operator"));
        let parent = testing::session(&history, "Operator", "t1");
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES('helper-launch','core','t9',42,'helper','task','sent','work',1)",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                 VALUES(?1,?2,'sub','easy','claude','default')",
                params![db.last_insert_rowid(), parent],
            )
            .unwrap();
        }
        let helper = terminal("t9", "helper-launch", "idle", 1);
        let first = task(&history, &helper);
        follow(&history, &helper, 1, first);
        let at = typed_ms(&history, first) + NOTE_MS;
        for _ in 0..2 {
            check(&history, std::slice::from_ref(&helper), at);
            assert_eq!(counts(&history, &owner.id), (0, 0, 1));
        }
        check(&history, &[terminal("t9", "helper-launch", "working", 1)], at + 5_000);
        assert_eq!(counts(&history, &owner.id), (0, 0, 0));

        let own = testing::session(&history, "Main", "t2");
        let session = terminal("t2", &own, "idle", 1);
        let second = task(&history, &session);
        follow(&history, &session, 1, second);
        check(&history, std::slice::from_ref(&session), typed_ms(&history, second) + NOTE_MS);
        assert_eq!(counts(&history, &main.id), (1, 0, 0), "the person reads it, the stuck session gets nothing more");
    }
}
