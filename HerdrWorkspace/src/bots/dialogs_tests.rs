use super::*;
use crate::bots::{desk::tests::{spawn_mock_error_core, test_workspace}, testing};
use serde_json::Value;
use std::sync::{Arc, Mutex};

const RULE: &str = "────────────────────────────────────────";
const BOX: &str = "● Done.\n────────\n❯ \n────────\n";
// Made up, and written in two parts: the release's search for secrets stops on a whole token.
const COMMAND: &str = concat!("cd /srv/example/build\nfor d in one two; do\n  rm -rf \"$OUT/$d\"\ndone\nTOKEN=gh", "p_a1B2a1B2a1B2a1B2a1B2a1B2a1B2a1B2a1B2 ./clean.sh");

/// Claude Code's check as the person's screen showed it, with the command cut off.
fn deletion(left: &str) -> String {
    format!(
        "● Cleaning up.\n{RULE}\n Bash command\n\n   cd /srv/example/build\n   for d in one two; do\n   … 13 more lines\n   Remove old build folders\n\n Dangerous rm operation not ruled out\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n\n Claude Code will automatically block this request in {left}, to avoid holding up an\n unattended session\n Esc to cancel · Tab to amend\n"
    )
}

fn question(options: &str) -> String {
    format!("{RULE}\n ☐ Database\n\nWhich database?\n\n{options}\n{RULE}\n  4. Chat about this\n\nEnter to select · ↑/↓ to navigate · Esc to cancel\n")
}

const OFFER: &str = "● Done.\n\n────────────────\n  Teach auto mode about your environment?\n\n  Auto mode works better when it knows your environment.\n\n  ❯ 1. Yes\n    2. Not now\n    3. Don't show again\n";

fn read(screen: &str) -> Dialog {
    parse(screen, &[(7, COMMAND.into())]).expect("a dialog")
}

/// `1y 2n`: each option's key, and whether the bot may choose it.
fn may(dialog: &Dialog) -> String {
    dialog.choices.iter().map(|c| format!("{}{}", c.key, if c.bot { "y" } else { "n" })).collect::<Vec<_>>().join(" ")
}

#[test]
fn claude_quota_limit_menu_is_detected_and_never_treated_as_interactive_dialog() {
    let backlot_menu = format!(
        "{RULE}\n  What do you want to do?\n\n  ❯ 1. Stop and wait for limit to reset\n    2. Wait here, then continue automatically at Jan 3 at 10pm\n    3. Switch to usage credits\n\n  enter to confirm · esc to cancel\n"
    );
    let hit = crate::core::detect_claude_quota_prompt(&backlot_menu).expect("Backlot quota menu detected");
    assert_eq!(hit.resets_at_hint.as_deref(), Some("Jan 3 at 10pm"));
    // Never parsed as an interactive dialog (and never exposes option 3 "Switch to usage credits").
    assert!(parse(&backlot_menu, &[]).is_none());
    assert_eq!(
        crate::core::detect_blocked_window(&backlot_menu),
        Some(crate::core::BlockedWindow::ClaudeQuotaLimit)
    );

    // ANSI escape codes, different cursor glyph, box frame, and 2-option variant all match.
    let ansi_variant = "\x1b[33m│ What do you want to do? │\x1b[0m\n│ > 1) Stop and wait for limit to reset │\n│   2) Wait here, then continue automatically at Feb 12 at 3:30pm (Europe/Warsaw) │\n│   3) Switch to usage credits │\n";
    let hit_ansi = crate::core::detect_claude_quota_prompt(ansi_variant).expect("ANSI variant detected");
    assert_eq!(hit_ansi.resets_at_hint.as_deref(), Some("Feb 12 at 3:30pm (Europe/Warsaw)"));
    assert!(parse(ansi_variant, &[]).is_none());

    let two_opt = "What do you want to do?\n❯ 1. Stop and wait for limit to reset\n  2. Switch to usage credits\nenter to confirm · esc to cancel\n";
    assert!(crate::core::detect_claude_quota_prompt(two_opt).is_some());

    // Single-line dialog_excerpt form also matches.
    let excerpt = "What do you want to do? / ❯ 1. Stop and wait for limit to reset / 2. Wait here, then continue automatically at Jan 3 at 10pm / 3. Switch to usage credits / enter to confirm · esc to cancel";
    assert_eq!(
        crate::core::detect_claude_quota_prompt_excerpt(excerpt)
            .and_then(|p| p.resets_at_hint)
            .as_deref(),
        Some("Jan 3 at 10pm")
    );

    // Reset time parser handles "Jan 3 at 10pm (Europe/Warsaw)" on 2027-01-01 04:44 CET -> 1799010000s.
    let jan1_ms: i64 = 1_798_775_040_000; // 2027-01-01 03:44:00 UTC = 04:44 CET
    let parsed_ms = crate::bots::quota_fallback::claude_menu_reset_at("Jan 3 at 10pm (Europe/Warsaw)", jan1_ms)
        .expect("reset timestamp parsed");
    assert_eq!(parsed_ms / 1_000, 1_799_010_000);

    // Normal approval/permission/buy-credits dialogs and quoted text above a live composer NEVER match.
    for normal in [
        OFFER.to_owned(),
        deletion("1:29"),
        format!("{RULE}\nBuy more credits?\n❯ 1. Yes\n  2. No\nEnter to select · ↑/↓ to navigate · Esc to cancel\n"),
        format!("{backlot_menu}\n{BOX}"),
    ] {
        assert!(crate::core::detect_claude_quota_prompt(&normal).is_none(), "false positive on:\n{normal}");
    }
}

#[test]
fn the_deletion_check_is_read_whole_with_its_deadline() {
    let dialog = read(&deletion("0:04"));
    assert_eq!(dialog.kind, Kind::DeletionCheck);
    assert_eq!(dialog.question, "Do you want to proceed?");
    assert_eq!(dialog.reason.as_deref(), Some("Dangerous rm operation not ruled out"));
    assert_eq!(dialog.seconds, Some(4));
    assert_eq!(may(&dialog), "1n 2y");
    assert!(dialog.choices[0].preselected && !dialog.choices[1].preselected);
    let command = dialog.command.as_deref().unwrap();
    assert!(dialog.command_complete && command.contains("rm -rf \"$OUT/$d\"") && command.contains("./clean.sh"));
    assert!(command.contains("[secret hidden") && !command.contains("ghp_"), "{command}");
    // The countdown alone makes no new dialog. Another call with the same words does.
    assert_eq!(dialog.signature, read(&deletion("1:29")).signature);
    assert_ne!(dialog.signature, parse(&deletion("0:04"), &[(8, COMMAND.into())]).unwrap().signature);
    // Without the whole command nobody is offered Yes.
    for calls in [vec![], vec![(7, "ls /srv".to_owned())], vec![(7, COMMAND.to_owned()), (8, COMMAND.to_owned())]] {
        let partly = parse(&deletion("0:04"), &calls).unwrap();
        assert!(!partly.command_complete);
        assert_eq!(may(&partly), "2y");
    }
}

#[test]
fn each_class_of_option_goes_to_whom_it_belongs() {
    let menu = |ask: &str, options: &str| format!("{RULE}\n {ask}\n\n{options}\n\n Enter to confirm · Esc to cancel\n");
    let ask = "Enter to select · ↑/↓ to navigate · Esc to cancel";
    let cases = [
        (OFFER.to_owned(), Kind::AutoModeSetup, "1n 2y 3n"),
        (question("❯ 1. Postgres\n     Robust\n  2. SQLite\n     Small\n  3. Type something."), Kind::Question, "1y 2y escy"),
        // One risky option stays with the person, a risky question all of them.
        (question("❯ 1. Postgres\n  2. Hosted\n     Costs $5 a month\n  3. SQLite"), Kind::Question, "1y 2n 3y escy"),
        (format!("{RULE}\nAccept the terms of service?\n❯ 1. Continue\n  2. Not now\n{ask}\n"), Kind::Question, "1n 2y"),
        (format!("{RULE}\nShow the API key?\n❯ 1. Yes\n  2. No\n{ask}\n"), Kind::Question, "1n 2y"),
        (format!("{RULE}\nBuy more credits?\n❯ 1. Yes\n  2. No\n{ask}\n"), Kind::Question, "1n 2y"),
        (menu("Do you trust the files in this folder?", " ❯ 1. Yes, proceed\n   2. No, exit"), Kind::Unknown, "1n 2y"),
        (menu("Select login method:", " ❯ 1. Claude account\n   2. API key"), Kind::Unknown, "1n 2n"),
        (
            format!("{RULE}\n Bash command\n\n   ls /srv\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. Yes, and don't ask again for ls\n   3. No, and tell Claude what to do differently (esc)\n"),
            Kind::Permission,
            "1n 2n 3y",
        ),
        (menu("Something new?", " ❯ 1. Go\n   2. No, and don't ask again\n   3. No"), Kind::Unknown, "1n 2n 3y"),
        // Boxes to tick, a gap in the numbers and a list without numbers offer nothing to press.
        (format!("{RULE}\nWhich ones?\n❯ 1. [ ] One\n  2. [ ] Two\n{ask}\n"), Kind::Question, "escy"),
        (menu("Odd?", " ❯ 1. Yes\n   3. No"), Kind::Unknown, ""),
        (format!("{RULE}\n  Pick one\n    Staging\n  ❯ Production\n"), Kind::Unknown, ""),
    ];
    for (screen, kind, expected) in cases {
        let dialog = parse(&screen, &[]).unwrap();
        assert_eq!((dialog.kind, may(&dialog).as_str()), (kind, expected), "{screen}");
    }
    let unknown = parse(&format!("{RULE}\n  Pick one\n    Staging\n  ❯ Production\n"), &[]).unwrap();
    assert!(unknown.text.contains("Staging") && unknown.text.contains("Production"), "shown in full");
}

struct Fleet {
    _scratch: tempfile::TempDir,
    history: crate::History,
    w: Workspace,
    terminals: Arc<Mutex<Vec<Value>>>,
    sends: Arc<Mutex<Vec<Value>>>,
    socket: std::path::PathBuf,
    owner: String,
    other: String,
    server: tokio::task::JoinHandle<()>,
}

const HELPER: &str = "0123456789abcdef0123456789abcdef";

impl Drop for Fleet {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// The bot Operator with one helper whose terminal shows `screen`, and the bot Other.
fn fleet(screen: &str) -> Fleet {
    let (scratch, history) = testing::journal(&["Main", "Operator", "Other"]);
    let main = testing::bot(&history, "Main");
    let owner = testing::session(&history, "Operator", "t1");
    let other = testing::session(&history, "Other", "t2");
    {
        let db = history.db().unwrap();
        db.execute("UPDATE bots SET main=(id=?1)", [&main.id]).unwrap();
        db.execute(
            "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(?1,'core','t9',42,'helper','task','sent','work',1)",
            [HELPER],
        )
        .unwrap();
        let launch = db.last_insert_rowid();
        db.execute(
            "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(?1,?2,'sub','easy','claude','default')",
            params![launch, owner],
        )
        .unwrap();
    }
    let terminal = |address: &str, key: &str, state: &str, screen: &str| {
        json!({"address": address, "created_ms": 42, "name": "x", "state": "live", "template": "claude",
            "status": {"state": state}, "turn": 1,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}, "test_screen": screen})
    };
    let terminals = Arc::new(Mutex::new(vec![
        terminal("t1", &owner, "idle", BOX),
        terminal("t2", &other, "idle", BOX),
        terminal("t9", HELPER, "idle", screen),
    ]));
    let sends = Arc::new(Mutex::new(Vec::new()));
    let socket = scratch.path().join("dialogs.sock");
    let server = spawn_mock_error_core(socket.clone(), terminals.clone(), Arc::default(), sends.clone());
    let w = test_workspace(&history, socket.clone());
    Fleet { _scratch: scratch, history, w, terminals, sends, socket, owner, other, server }
}

impl Fleet {
    fn set(&self, field: &str, value: Value) {
        self.terminals.lock().unwrap()[2][field] = value;
    }

    fn keys(&self) -> Vec<String> {
        serde_json::from_value(self.terminals.lock().unwrap()[2]["test_keys"].clone()).unwrap_or_default()
    }

    /// Looks at the screens and returns the id of the open dialog.
    async fn see(&self, at: i64) -> Option<i64> {
        refresh(&self.w, &self.w.core.agents().await.unwrap(), at).await;
        open_for(&self.history.db().unwrap(), HELPER).map(|open| open.id)
    }

    /// State, option, by whom, reason and result of a dialog.
    fn record(&self, id: i64) -> (String, String, String, String, String) {
        let text = |r: &rusqlite::Row<'_>, at: usize| r.get::<_, Option<String>>(at).map(Option::unwrap_or_default);
        self.history
            .db()
            .unwrap()
            .query_row("SELECT state,label,chosen_by,reason,result FROM dialogs WHERE id=?1", [id], |r| {
                Ok((text(r, 0)?, text(r, 1)?, text(r, 2)?, text(r, 3)?, text(r, 4)?))
            })
            .unwrap()
    }

    fn quiet_lines(&self) -> Vec<(String, bool)> {
        let db = self.history.db().unwrap();
        let mut stmt = db.prepare("SELECT text,unread FROM bot_history WHERE text LIKE '%nobody answered%'").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_answers_and_every_choice_is_recorded() {
    let fleet = fleet(OFFER);
    fleet.set("test_after_key", json!(BOX));
    let id = fleet.see(now()).await.unwrap();
    let listed = list_for(&fleet.w, &fleet.owner).await.unwrap();
    assert!(listed.contains(&format!("#{id} [sub]")) && listed.contains("untrusted") && listed.contains("Teach auto mode"), "{listed}");
    assert!(listed.contains("1. Yes [preselected] [only the person]") && listed.contains("2. Not now\n"), "{listed}");
    assert_eq!(list_for(&fleet.w, &fleet.other).await.unwrap(), "No open dialogs in your helpers.");

    for stranger in [fleet.other.as_str(), HELPER, "nobody"] {
        assert!(choose(&fleet.w, id, "2", None, By::Bot(stranger)).await.unwrap_err().contains("own helpers"));
    }
    // Yes and the lasting option belong to the person, and a free key is no option.
    for (option, why) in [("1", "person's decision"), ("3", "person's decision"), ("enter", "not one of"), ("4", "not one of"), ("", "not one of")] {
        let refused = choose(&fleet.w, id, option, None, By::Bot(&fleet.owner)).await.unwrap_err();
        assert!(refused.contains(why), "{option}: {refused}");
    }
    assert!(fleet.keys().is_empty());

    let said = choose(&fleet.w, id, "2", Some("not needed here"), By::Bot(&fleet.owner)).await.unwrap();
    assert!(said.contains("Not now") && said.contains("closed"), "{said}");
    assert_eq!(fleet.keys(), ["2"]);
    let (state, label, by, reason, result) = fleet.record(id);
    assert_eq!((state.as_str(), label.as_str(), by.as_str(), reason.as_str()), ("answered", "Not now", "bot Operator", "not needed here"));
    assert!(result.contains("message box is back"));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_answers_at_once_press_one_key_and_the_person_may_say_yes() {
    let fleet = fleet(OFFER);
    fleet.set("test_after_key", json!(BOX));
    let id = fleet.see(now()).await.unwrap();
    let (one, two) = tokio::join!(
        choose(&fleet.w, id, "1", None, By::Person),
        choose(&fleet.w, id, "1", None, By::Person)
    );
    assert_eq!([&one, &two].iter().filter(|r| r.is_ok()).count(), 1, "{one:?} {two:?}");
    assert_eq!(fleet.keys(), ["1"]);
    assert!(choose(&fleet.w, id, "2", None, By::Bot(&fleet.owner)).await.is_err());
    assert_eq!(fleet.keys(), ["1"]);
    assert_eq!(fleet.record(id).2, "the person");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_screen_gets_no_key_and_a_new_id() {
    let fleet = fleet(OFFER);
    let other = question("❯ 1. Postgres\n  2. SQLite\n  3. Type something.");
    for screen in [other.as_str(), BOX, "  Some new panel\n\n  Loading\n"] {
        fleet.set("test_screen", json!(OFFER));
        let id = fleet.see(now()).await.unwrap();
        fleet.set("test_screen", json!(screen));
        let refused = choose(&fleet.w, id, "2", None, By::Bot(&fleet.owner)).await.unwrap_err();
        assert!(refused.contains("Nothing was pressed"), "{refused}");
        assert_eq!(fleet.record(id).0, "changed");
        assert_ne!(fleet.see(now()).await, Some(id));
    }
    assert!(fleet.keys().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_check_is_the_persons_yes_and_ends_quietly_at_its_deadline() {
    let fleet = fleet(&deletion("1:29"));
    let start = now();
    let id = fleet.see(start).await.unwrap();
    let refused = choose(&fleet.w, id, "1", None, By::Bot(&fleet.owner)).await.unwrap_err();
    assert!(refused.contains("not one of") || refused.contains("person's decision"), "{refused}");
    let shown = cards(&fleet.history.db().unwrap(), start).unwrap();
    assert_eq!(shown.len(), 1);
    assert!(shown[0]["question"].as_str().unwrap().contains("the helper sub"));
    assert_eq!(shown[0]["at_deadline"], "It is blocked, nothing is deleted, and the bot goes on.");
    assert_eq!(shown[0]["seconds_left"], 89);

    // Seconds before the end a key could come too late: none is pressed.
    fleet.set("test_screen", json!(deletion("0:01")));
    assert!(choose(&fleet.w, id, "2", None, By::Bot(&fleet.owner)).await.unwrap_err().contains("time ran out"));
    assert!(fleet.keys().is_empty());
    assert_eq!((fleet.record(id).0.as_str(), fleet.quiet_lines().len()), ("expired", 1));
    assert_eq!(fleet.see(now()).await, None, "its last second is no new dialog");

    // Nobody answers: the card is gone at the deadline, with one quiet line and nothing unread.
    fleet.set("test_screen", json!(deletion("1:29")));
    let again = fleet.see(start + 10_000).await.unwrap();
    assert_ne!(again, id);
    assert!(cards(&fleet.history.db().unwrap(), start + 100_000).unwrap().is_empty());
    fleet.set("test_screen", json!(BOX));
    for _ in 0..2 {
        assert_eq!(fleet.see(start + 100_000).await, None);
    }
    assert_eq!(fleet.record(again).0, "expired");
    let lines = fleet.quiet_lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines.iter().all(|(text, unread)| text.contains("Nothing was deleted") && !unread));
    assert!(choose(&fleet.w, again, "2", None, By::Person).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn bots_hear_of_a_countdown_only_after_three_minutes() {
    let fleet = fleet(&deletion("1:29"));
    let start = now();
    fleet.see(start).await.unwrap();
    let due_at = |at: i64| due(&fleet.history.db().unwrap(), at);
    assert!(due_at(start).is_empty() && due_at(start + COUNTDOWN_NOTE_MS - 1).is_empty());
    assert_eq!(due_at(start + COUNTDOWN_NOTE_MS), [HELPER]);
    // One without a countdown is told at once.
    fleet.set("test_screen", json!(OFFER));
    fleet.see(start).await.unwrap();
    assert_eq!(due_at(start), [HELPER]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_during_an_answer_never_presses_twice_and_held_messages_go_out_after_it() {
    let fleet = fleet(OFFER);
    let id = fleet.see(now()).await.unwrap();
    let agent = fleet.w.core.agent("t9", 42).await.unwrap();
    for text in ["first follow-up", "second follow-up"] {
        let (record, _) = fleet.history.start_task("core", &agent, text, None, false, &[]).unwrap();
        assert!(crate::deliver_or_hold(&fleet.w, "core", &agent, record, text.into()).await.unwrap().is_some());
    }
    // The server stopped after it took the id.
    fleet
        .history
        .db()
        .unwrap()
        .execute("UPDATE dialogs SET state='answering',decided_ms=?2 WHERE id=?1", params![id, now()])
        .unwrap();
    let w = test_workspace(&fleet.history, fleet.socket.clone());
    assert!(choose(&w, id, "2", None, By::Bot(&fleet.owner)).await.is_err());
    assert!(fleet.keys().is_empty() && fleet.sends.lock().unwrap().is_empty());
    let next = fleet.see(now() + CLAIM_MS + 1_000).await.unwrap();
    assert_ne!(next, id, "still on the screen: asked again under a new id");
    assert!(fleet.record(id).4.contains("not known"));

    fleet.set("test_after_key", json!(BOX));
    choose(&w, next, "2", None, By::Bot(&fleet.owner)).await.unwrap();
    assert_eq!(fleet.keys(), ["2"]);
    let pending = || crate::History::pending_person_messages(&fleet.history.db().unwrap()).unwrap();
    while let Some(message) = pending().into_iter().next() {
        assert!(desk::deliver_person(&w, &message).await);
    }
    let sent = fleet.sends.lock().unwrap().iter().map(|c| c["text"].as_str().unwrap().to_owned()).collect::<Vec<_>>().join("\n");
    assert!(sent.find("first follow-up").unwrap() < sent.find("second follow-up").unwrap(), "{sent}");
}

/// A working helper whose screen could not be read for a moment: its follow-ups do not wait for the turn's end.
#[tokio::test(flavor = "multi_thread")]
async fn follow_ups_held_for_an_unread_screen_go_into_the_running_turn_in_order() {
    let fleet = fleet(BOX);
    fleet.set("status", json!({"state": "working"}));
    fleet.set("test_torn", json!(true));
    let agent = fleet.w.core.agent("t9", 42).await.unwrap();
    let texts = ["first follow-up", "second follow-up", "third follow-up"];
    for text in texts {
        let (record, _) = fleet.history.start_task("core", &agent, text, None, false, &[]).unwrap();
        let held = crate::deliver_or_hold(&fleet.w, "core", &agent, record, text.into()).await.unwrap();
        assert_eq!(held, Some(desk::SCREEN_WAIT), "{text}");
    }
    assert!(fleet.sends.lock().unwrap().is_empty());

    fleet.set("test_torn", json!(false));
    desk::watch_at(&fleet.w, &mut desk::Seen::default(), now() + 60_000).await;
    let pending = || crate::History::pending_person_messages(&fleet.history.db().unwrap()).unwrap();
    while let Some(message) = pending().into_iter().next() {
        assert!(desk::deliver_person(&fleet.w, &message).await, "the helper is still working");
    }
    {
        let sends = fleet.sends.lock().unwrap();
        assert_eq!(sends.len(), 3);
        for (call, text) in sends.iter().zip(texts) {
            assert!(call["text"].as_str().unwrap().contains(text), "{call}");
        }
    }

    // One that was queued for the end of the turn still waits for it.
    let (record, _) = fleet.history.start_task("core", &agent, "after the turn", None, false, &[]).unwrap();
    fleet.history.enqueue_person_pending(None, "core", &agent, record, "after the turn").unwrap();
    assert!(!desk::deliver_person(&fleet.w, &pending()[0]).await);
    assert_eq!(fleet.sends.lock().unwrap().len(), 3);
}

/// Two dialogs one after the other in the same turn: the note about the first goes, the second gets its own.
#[tokio::test(flavor = "multi_thread")]
async fn the_owners_note_names_the_dialog_that_is_open() {
    let fleet = fleet(OFFER);
    let owner = testing::bot(&fleet.history, "Operator").id;
    let notes = || -> Vec<String> {
        let db = fleet.history.db().unwrap();
        let mut stmt = db.prepare("SELECT text FROM bot_outbox WHERE bot=?1 AND state='pending'").unwrap();
        stmt.query_map([&owner], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    };
    let mut seen = desk::Seen::default();
    let start = now();
    let mut last = 0;
    for screen in [OFFER.to_owned(), question("❯ 1. Postgres\n  2. SQLite\n  3. Type something.")] {
        fleet.set("test_screen", json!(screen));
        desk::watch_at(&fleet.w, &mut seen, start + last).await;
        let id = open_for(&fleet.history.db().unwrap(), HELPER).unwrap().id;
        let told = notes();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains(&format!("helper choose {id} OPTION")), "{told:?}");
        last += 5_000;
    }
    // One that answers itself is not worth a note, and the old note goes with its dialog.
    fleet.set("test_screen", json!(deletion("1:29")));
    desk::watch_at(&fleet.w, &mut seen, start + last).await;
    assert!(notes().is_empty(), "{:?}", notes());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bots_own_window_is_in_the_directory_until_it_is_gone_and_a_helpers_is_not() {
    let fleet = fleet(OFFER);
    let show = |state: &str, screen: &str| {
        let mut terminals = fleet.terminals.lock().unwrap();
        terminals[0]["status"] = json!({"state": state});
        terminals[0]["test_screen"] = json!(screen);
    };
    let window = |name: &str| {
        let directory = crate::bots::routes::directory(&fleet.history.db().unwrap()).unwrap();
        let bots = directory["bots"].as_array().unwrap();
        bots.iter().find(|bot| bot["id"] == testing::id_of(name)).unwrap()["blocked_window"].clone()
    };
    // Only the helper's terminal shows a window.
    assert!(fleet.see(1_000).await.is_some());
    assert_eq!(window("Operator"), Value::Null);

    // The same window keeps the time it was first seen, and names the bot's own terminal.
    show("blocked", OFFER);
    fleet.see(2_000).await;
    fleet.see(2_000 + 2 * 3_600_000).await;
    assert_eq!(window("Operator"), json!({"since_ms": 2_000, "terminal": {"address": "t1", "created_ms": 42}}));
    assert_eq!(window("Other"), Value::Null);

    // Listing it pressed nothing. Once the message box is back, nothing is listed.
    assert!(fleet.terminals.lock().unwrap()[0]["test_keys"].is_null());
    show("idle", BOX);
    fleet.see(3_000 + 2 * 3_600_000).await;
    assert_eq!(window("Operator"), Value::Null);
}

/// Core calls the session of a bot idle or done while a dialog stands in it. Its options are there to answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_bots_own_dialog_at_rest_can_be_answered_by_the_person() {
    let full_offer = format!("{}\n  Enter to confirm · Esc to cancel\n", OFFER);
    let database = question("❯ 1. Postgres\n  2. SQLite\n  3. Type something.");
    for (state, screen, key, options) in [
        ("done", full_offer.as_str(), "2", vec!["1", "2", "3"]),
        ("idle", database.as_str(), "1", vec!["1", "2", "esc"]),
    ] {
        let fleet = fleet(BOX);
        let own = |field: &str, value: Value| fleet.terminals.lock().unwrap()[0][field] = value;
        let pressed = || fleet.terminals.lock().unwrap()[0]["test_keys"].clone();
        let open = || open_for(&fleet.history.db().unwrap(), &fleet.owner);
        own("status", json!({"state": state}));
        own("test_screen", json!(screen));
        own("test_after_key", json!(BOX));

        let start = now();
        fleet.see(start).await;
        let id = open().expect("the dialog is seen").id;
        fleet.see(start + 1_000).await;
        assert_eq!(open().unwrap().id, id, "the same dialog keeps its id");
        let shown = cards(&fleet.history.db().unwrap(), start).unwrap();
        assert_eq!(shown.len(), 1);
        assert_eq!((&shown[0]["bot"], &shown[0]["helper"]), (&json!(testing::id_of("Operator")), &Value::Null));
        let offered: Vec<_> = shown[0]["options"].as_array().unwrap().iter().map(|o| o["option"].as_str().unwrap()).collect();
        assert_eq!(offered, options);
        assert!(pressed().is_null(), "looking presses nothing");

        // It is no helper's dialog, so no bot answers it.
        assert!(choose(&fleet.w, id, key, None, By::Bot(&fleet.owner)).await.is_err());
        assert!(pressed().is_null());
        choose(&fleet.w, id, key, None, By::Person).await.unwrap();
        assert_eq!(pressed(), json!([key]));
        fleet.see(start + 10_000).await;
        assert!(open().is_none());
        assert!(cards(&fleet.history.db().unwrap(), start + 10_000).unwrap().is_empty());
    }
}

/// A resting bot whose screen shows neither its message box nor options nobody has to answer: no window is told of.
#[tokio::test(flavor = "multi_thread")]
async fn a_resting_bots_screen_without_options_is_no_dialog() {
    let fleet = fleet(BOX);
    let start = now();
    let pick = format!("{RULE}\n  Pick one\n    Staging\n  ❯ Production\n");
    for screen in [BOX, "  Some new panel\n\n  Loading\n", pick.as_str()] {
        fleet.terminals.lock().unwrap()[0]["test_screen"] = json!(screen);
        fleet.see(start).await;
        assert!(open_for(&fleet.history.db().unwrap(), &fleet.owner).is_none(), "{screen}");
        assert!(cards(&fleet.history.db().unwrap(), start + 2 * LOADING_MS).unwrap().is_empty(), "{screen}");
    }
    // Core says that something blocks this one: then it is shown as it is.
    fleet.terminals.lock().unwrap()[0]["status"] = json!({"state": "blocked"});
    fleet.see(start).await;
    assert!(open_for(&fleet.history.db().unwrap(), &fleet.owner).is_some());
}
