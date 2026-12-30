//! A bot whose program changed while its old session still runs: the next message goes to a new session of
//! the right kind, once, and the main bot can renew an idle session.
use super::*;
use crate::{
    dispatch::structured::{self, Protocol},
    holder::{
        auth::bind_private_socket,
        protocol::SessionMode,
        server::{HolderConfig, HolderServer},
    },
    sessions::{
        SessionBackend, SessionBackendKind,
        holder::{HolderBackend, set_bot_session_backend, set_holder_for_test},
    },
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::watch,
};

const OLD: &str = "swarmhub-antigravity";
const NEW: &str = "swarmhub-claude";
/// Its command is this test program, because a review starts only the workspace's own wrapper.
const CODEX: &str = "codex";
/// Antigravity as the workspace's own wrapper, which reviews need too.
const AGY: &str = "agy";
/// The bot runs on Google, so a Gemini reviewer would be passed over (`helpers::review_tier_with_rule`).
const AGY_REVIEWER: &str = "claude-sonnet-5-5-medium";
/// Claude as the workspace's own wrapper. `NEW` is that of another installation, so it keeps its terminal in Core.
const CLAUDE: &str = "claude-own";
const TEXT: &str = "Please check the build of the sample project.";
/// A dialog Core reports as an idle session.
const DIALOG: &str = "● Done.\n\n────────────────\n  Teach auto mode about your environment?\n\n  ❯ 1. Yes\n    2. Not now\n";
const BOX: &str = "────────\n❯ \n────────\n";

/// What the old session's wrapper does with a prompt.
#[derive(Clone, Copy, PartialEq)]
enum Wrapper {
    /// Hangs up before it takes the message, as one that cannot open the database does.
    Refuses,
    /// Takes the message, so it may reach the provider, then hangs up without an acknowledgement.
    TakesAndDies,
    /// Takes the message, and the provider starts on it.
    Accepts,
}

struct Desk {
    w: Workspace,
    history: crate::History,
    holder: Option<HolderBackend>,
    /// Where the wrapper of a structured session listens.
    endpoint: Option<std::path::PathBuf>,
    terminals: Arc<Mutex<Vec<Value>>>,
    sends: Arc<Mutex<Vec<String>>>,
    bot: Bot,
    old: Terminal,
    old_key: String,
    chief_key: String,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    stop: Option<watch::Sender<bool>>,
    _dirs: Vec<tempfile::TempDir>,
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|task| task.abort());
    }
}

/// A Core that starts, lists, types into and ends terminals. `test_screen` is what a terminal shows, null for a
/// screen that cannot be read. `test_kill` is what goes wrong when it is ended: "refused", or "unanswered" for
/// a terminal that ends although the answer is an error. `test_publish` is the socket of a wrapper that is there
/// from the first `terminal.get` on.
fn core(
    socket: std::path::PathBuf,
    terminals: Arc<Mutex<Vec<Value>>>,
    sends: Arc<Mutex<Vec<String>>>,
) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (terminals, sends) = (terminals.clone(), sends.clone());
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let params = &req["params"];
                    let find = |list: &[Value]| {
                        list.iter().position(|t| t["address"] == params["terminal"])
                    };
                    let result = match req["method"].as_str().unwrap_or("") {
                        "hello" => Ok(json!({"generation":1,"version":"test","core":{"id":"core"},"methods":[
                            "templates.list","terminal.get","terminal.list","terminal.run","terminal.read",
                            "terminal.send","terminal.interrupt","terminal.kill","terminal.keys","terminal.put"]})),
                        "templates.list" => Ok(json!({"templates":[
                            {"name":OLD,"description":"test","command":"/usr/bin/swarmhub-herdr run-antigravity"},
                            {"name":NEW,"description":"test","command":"/usr/bin/swarmhub-herdr run-claude"},
                            {"name":CODEX,"description":"test","command":format!("{} run-codex",
                                std::env::current_exe().unwrap().canonicalize().unwrap().display())},
                            {"name":AGY,"description":"test","command":format!("{} run-antigravity",
                                std::env::current_exe().unwrap().canonicalize().unwrap().display())},
                            {"name":CLAUDE,"description":"test","command":format!("{} run-claude --workspace-approvals --workspace-preview",
                                std::env::current_exe().unwrap().canonicalize().unwrap().display())}]})),
                        "terminal.list" => Ok(json!({"terminals": terminals.lock().unwrap().clone()})),
                        "terminal.get" => {
                            let list = terminals.lock().unwrap();
                            let found = find(&list).map(|i| list[i].clone());
                            if let Some(path) = found.as_ref().and_then(|t| t["test_publish"].as_str()) {
                                // The file stays when the listener goes, and only the file is looked at.
                                drop(bind_private_socket(std::path::Path::new(path)).unwrap());
                            }
                            found.ok_or(())
                        }
                        "terminal.read" => {
                            let list = terminals.lock().unwrap();
                            let screen = find(&list).and_then(|i| list[i].get("test_screen").cloned()).unwrap_or(json!(">\n"));
                            screen.as_str().map(|text| json!({"text": text, "complete": true})).ok_or(())
                        }
                        "terminal.run" => {
                            let mut list = terminals.lock().unwrap();
                            // A review runs a program of its own. Only its label has the template.
                            let template = match params["labels"]["swarmhub.review-template"].is_null() {
                                true => params["argv"][0].clone(),
                                false => Value::Null,
                            };
                            let started = json!({
                                "address": format!("t{}", list.len() + 11), "created_ms": now(),
                                "name": params["name"], "state": "live", "template": template,
                                "turn": 0, "labels": params["labels"],
                                "status": {"state": "idle", "app": "claude", "msg": ""}
                            });
                            list.push(started.clone());
                            Ok(started)
                        }
                        "terminal.send" => {
                            sends.lock().unwrap().push(params.to_string());
                            Ok(json!({"status": "working", "started": true, "turn": 1}))
                        }
                        "terminal.kill" => {
                            let mut list = terminals.lock().unwrap();
                            match find(&list) {
                                Some(i) if list[i]["test_kill"] == "refused" => Err(()),
                                Some(i) => {
                                    let mut ended = list.remove(i);
                                    ended["state"] = json!("ended");
                                    if ended["test_kill"] == "unanswered" { Err(()) } else { Ok(ended) }
                                }
                                None => Err(()),
                            }
                        }
                        "terminal.put" => Ok(json!({"bytes": 0, "path": ""})),
                        _ => Ok(json!({})),
                    };
                    let reply = match result {
                        Ok(result) => json!({"jsonrpc":"2.0","id":req["id"],"result":result}),
                        Err(()) if req["method"] == "terminal.get" => json!({"jsonrpc":"2.0","id":req["id"],
                            "error":{"code":-32000,"message":"terminal not found","data":{"kind":"not_found"}}}),
                        Err(()) => json!({"jsonrpc":"2.0","id":req["id"],
                            "error":{"code":-32000,"message":"not possible now","data":{"kind":"unavailable"}}}),
                    };
                    let _ = writer.write_all(format!("{reply}\n").as_bytes()).await;
                }
            });
        }
    })
}

/// "Worker" has a live, idle session of the old program on the holder, with the structured transport of that
/// program. "Chief" is the main bot.
async fn desk(wrapper: Wrapper, strict: bool) -> Desk {
    let hdir = tempfile::Builder::new().prefix("shld-stale-").tempdir_in("/tmp").unwrap();
    let hsock = hdir.path().join("st").join("h.sock");
    let hlistener = bind_private_socket(&hsock).unwrap();
    let server = HolderServer::new(HolderConfig::default()).unwrap();
    let (stop, stopped) = watch::channel(false);
    let mut tasks = vec![tokio::spawn(async move {
        let _ = server.serve(hlistener, stopped).await;
    })];

    let (scratch, history) = testing::journal(&["Chief", "Worker"]);
    let chief_key = testing::session(&history, "Chief", "t1");
    let old_key = testing::session(&history, "Worker", "t2");
    let bot = testing::bot(&history, "Worker");
    {
        let db = history.db().unwrap();
        db.execute("UPDATE bots SET template=?1", [OLD]).unwrap();
        set_bot_session_backend(&db, &bot.id, SessionBackendKind::Holder, strict).unwrap();
        structured::set_bot_transport(&db, &bot.id, "agy_acp").unwrap();
        Protocol::Acp.pin(&db, &old_key).unwrap();
    }
    let holder = HolderBackend::new(hsock, 1, "ws-stale", Some(history.clone()));
    set_holder_for_test(&history, holder.clone());
    let old = holder
        .spawn_direct(
            bot.agent_name.clone(),
            old_key.clone(),
            "/bin/sh".into(),
            vec!["-c".into(), "sleep 120".into()],
            None,
            BTreeMap::new(),
            SessionMode::Pipe,
            BTreeMap::from([("swarmhub.template".to_owned(), OLD.to_owned())]),
        )
        .await
        .unwrap();

    let endpoint = hdir.path().join("st").join("turn");
    let turns = bind_private_socket(&endpoint).unwrap();
    {
        let db = history.db().unwrap();
        db.execute(
            "UPDATE structured_launches SET endpoint=?2,provider_session='old-session',address=?3,created_ms=?4
             WHERE launch_key=?1",
            params![old_key, endpoint.to_str().unwrap(), old.address, old.created_ms],
        )
        .unwrap();
        db.execute(
            "UPDATE journal SET address=?2,created_ms=?3 WHERE launch_key=?1",
            params![old_key, old.address, old.created_ms],
        )
        .unwrap();
        db.execute("UPDATE bots SET noted_launch=?2 WHERE id=?1", params![bot.id, old_key]).unwrap();
    }
    let journal = history.clone();
    tasks.push(tokio::spawn(async move {
        while let Ok((stream, _)) = turns.accept().await {
            let mut line = String::new();
            let _ = BufReader::new(stream).read_line(&mut line).await;
            // A connection without a command only asks whether the wrapper is there.
            if line.is_empty() {
                continue;
            }
            if wrapper == Wrapper::TakesAndDies {
                let frame: Value = serde_json::from_str(&line).unwrap();
                let taken = journal.db().unwrap().execute(
                    "UPDATE dispatch_attempts SET revision=revision+1
                     WHERE logical_delivery=?1 AND revision=?2 AND phase='submitting'",
                    params![frame["logical"].as_str(), frame["revision"].as_i64()],
                );
                assert_eq!(taken.unwrap(), 1);
            }
            if wrapper == Wrapper::Accepts {
                let frame: Value = serde_json::from_str(&line).unwrap();
                let accepted = journal.db().unwrap().execute(
                    "UPDATE dispatch_attempts SET phase='acknowledged',revision=revision+1
                     WHERE logical_delivery=?1 AND revision=?2 AND phase='submitting'",
                    params![frame["logical"].as_str(), frame["revision"].as_i64()],
                );
                assert_eq!(accepted.unwrap(), 1);
            }
        }
    }));

    let (terminals, sends) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
    let socket = scratch.path().join("core.sock");
    tasks.push(core(socket.clone(), terminals.clone(), sends.clone()));
    let w = test_workspace(&history, socket);
    let bot = testing::bot(&history, "Worker");
    Desk {
        w, history, terminals, sends, bot, old, old_key, chief_key, tasks,
        holder: Some(holder),
        endpoint: Some(endpoint),
        stop: Some(stop),
        _dirs: vec![hdir, scratch],
    }
}

/// The same with the old session in a Core terminal that shows `screen`, typed into as usual.
async fn core_desk(screen: Value) -> Desk {
    let (scratch, history) = testing::journal(&["Chief", "Worker"]);
    let chief_key = testing::session(&history, "Chief", "t1");
    let old_key = testing::session(&history, "Worker", "t2");
    {
        let db = history.db().unwrap();
        db.execute("UPDATE bots SET template=?1", [OLD]).unwrap();
        db.execute("UPDATE bots SET noted_launch=?1 WHERE name='Worker'", [&old_key]).unwrap();
    }
    let bot = testing::bot(&history, "Worker");
    let old = json!({
        "address": "t2", "created_ms": 42, "name": bot.agent_name, "state": "live", "template": OLD, "turn": 1,
        "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": old_key},
        "status": {"state": "idle", "app": "antigravity", "msg": ""}, "test_screen": screen,
    });
    let (terminals, sends) = (Arc::new(Mutex::new(vec![old.clone()])), Arc::new(Mutex::new(Vec::new())));
    let socket = scratch.path().join("core.sock");
    let tasks = vec![core(socket.clone(), terminals.clone(), sends.clone())];
    Desk {
        w: test_workspace(&history, socket),
        old: serde_json::from_value(old).unwrap(),
        history, terminals, sends, bot, old_key, chief_key, tasks,
        holder: None,
        endpoint: None,
        stop: None,
        _dirs: vec![scratch],
    }
}

impl Desk {
    fn change_program(&self) {
        self.history.db().unwrap()
            .execute("UPDATE bots SET template=?2 WHERE id=?1", params![self.bot.id, NEW]).unwrap();
    }

    /// A hand-off from "Chief", as `bot handoff` queues it.
    fn hand_off(&self) -> i64 {
        let chief = testing::bot(&self.history, "Chief");
        crate::bots::write(&self.history, |ctx| {
            rules::send(ctx, &chief, None, rules::Kind::Handoff, "Worker", TEXT, "command")
        })
        .unwrap()
        .unwrap();
        self.history.db().unwrap()
            .query_row("SELECT id FROM bot_outbox WHERE bot=?1", [&self.bot.id], |r| r.get(0)).unwrap()
    }

    async fn deliver(&self) -> Outcome {
        let ready = ready_outbox_at(&self.history.db().unwrap(), now() + 10);
        assert_eq!(ready.len(), 1, "one message is ready to go");
        deliver(&self.w, &ready[0]).await
    }

    fn row(&self, outbox: i64) -> (String, Option<String>) {
        self.history.db().unwrap()
            .query_row("SELECT state,delivery_receipt FROM bot_outbox WHERE id=?1", [outbox], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    }

    fn phases(&self) -> Vec<String> {
        self.history.db().unwrap()
            .prepare("SELECT phase FROM dispatch_attempts ORDER BY task,attempt").unwrap()
            .query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    }

    async fn old_runs(&self) -> bool {
        let sessions = match &self.holder {
            Some(holder) => holder.list().await.unwrap(),
            None => self.w.core.agents().await.unwrap(),
        };
        sessions.iter().any(|t| t.address == self.old.address && t.state == "live")
    }

    async fn renew(&self) -> Result<String, String> {
        answer(&self.w, Ok("core".into()), &self.chief_key, Ask::SessionRenew { bot: "Worker".into() }).await
    }

    /// Time has passed: the next try is due, and so is the next look at a screen that told nothing.
    fn due(&self) {
        let db = self.history.db().unwrap();
        db.execute("UPDATE bot_outbox SET retry_after_ms=0", []).unwrap();
        db.execute(
            "UPDATE bot_state SET value=json_set(value,'$.next_look_ms',0) WHERE key GLOB ?1",
            [format!("{BLOCKED_WINDOW_STATE_PREFIX}*")],
        ).unwrap();
    }

    fn set_old(&self, field: &str, value: Value) {
        let mut list = self.terminals.lock().unwrap();
        list.iter_mut().find(|t| t["address"] == self.old.address.as_str()).unwrap()[field] = value;
    }

    /// The hand-over notes for the next session.
    fn notes(&self) -> Vec<String> {
        self.history.db().unwrap()
            .prepare("SELECT handoff FROM bot_context_rotations WHERE bot=?1").unwrap()
            .query_map([&self.bot.id], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    }

    fn old_session_replied(&self, text: &str) {
        self.history.db().unwrap().execute(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,reply_for)
             VALUES('core',?1,?2,?3,'reply','received',?4,?5,?6)",
            params![self.old.address, self.old.created_ms, self.bot.agent_name, text, now(), self.old_key],
        ).unwrap();
    }

    fn sent(&self) -> usize {
        self.sends.lock().unwrap().iter().filter(|send| send.contains(TEXT)).count()
    }

    /// The message reached one new session of the new program, once, and the old session is gone.
    async fn assert_moved(&self, outbox: i64) {
        assert!(!self.old_runs().await, "the old session must be gone");
        let started = self.terminals.lock().unwrap().clone();
        assert_eq!(started.len(), 1, "one new session: {started:?}");
        assert_eq!(started[0]["template"], NEW);
        assert_eq!(self.sent(), 1, "the message is typed once");
        assert_eq!(self.row(outbox), ("typed".into(), Some("acknowledged".into())));
        // An override is skipped for the new program, not lost.
        let transport = structured::get_bot_transport(&self.history.db().unwrap(), &self.bot.id).unwrap();
        assert_eq!(transport, if self.holder.is_some() { "agy_acp" } else { "core" });
    }
}

#[tokio::test]
async fn a_changed_program_sends_the_next_message_to_a_new_session_of_that_program() {
    let d = desk(Wrapper::Refuses, false).await;
    d.change_program();
    let outbox = d.hand_off();
    let first = d.deliver().await;
    assert!(matches!(first, Outcome::Rotated), "the idle old session is replaced first, got {first:?}");
    assert!(d.phases().is_empty(), "nothing goes to the old session");
    let second = d.deliver().await;
    assert!(matches!(second, Outcome::Typed), "{second:?}");
    d.assert_moved(outbox).await;
}

#[tokio::test]
async fn a_message_the_old_session_never_took_is_sent_again_to_the_new_one() {
    let d = desk(Wrapper::Refuses, false).await;
    let outbox = d.hand_off();
    let first = d.deliver().await;
    assert!(matches!(first, Outcome::Deferred), "{first:?}");
    assert_eq!(d.phases(), ["not_sent"]);
    assert_eq!(d.row(outbox), ("pending".into(), Some("unsent".into())));

    d.change_program();
    d.due();
    assert!(matches!(d.deliver().await, Outcome::Rotated));
    d.due();
    assert!(matches!(d.deliver().await, Outcome::Typed));
    d.assert_moved(outbox).await;
}

#[tokio::test]
async fn a_message_that_may_have_been_sent_is_never_repeated_and_is_reported_once() {
    let d = desk(Wrapper::TakesAndDies, false).await;
    let outbox = d.hand_off();
    d.deliver().await;
    assert_eq!(d.phases(), ["uncertain"]);
    assert_eq!(d.row(outbox), ("typing".into(), Some("uncertain".into())));

    // Neither a new program nor a renewed session sends it again.
    d.change_program();
    assert!(ready_outbox_at(&d.history.db().unwrap(), now() + 60_000).is_empty());
    answer(&d.w, Ok("core".into()), &d.chief_key, Ask::SessionRenew { bot: "Worker".into() }).await.unwrap();
    assert!(!d.old_runs().await);
    assert!(ready_outbox_at(&d.history.db().unwrap(), now() + 60_000).is_empty());

    let told = || -> i64 {
        d.history.db().unwrap().query_row(
            "SELECT count(*) FROM bot_outbox o JOIN bot_messages m ON m.id=o.message
             WHERE o.bot=m.sender AND o.cause='outcome'", [], |r| r.get(0)).unwrap()
    };
    assert_eq!(told(), 0);
    let set = crate::bots::Settings::load(&d.history.db().unwrap()).unwrap();
    for minutes in [11, 12, 60] {
        testing::at(&d.history, now() + minutes * 60_000, &set, |ctx| {
            rules::give_up(ctx)?;
            rules::expire(ctx)
        });
    }
    assert_eq!(told(), 1, "the sender hears about it once");
    assert_eq!(d.row(outbox), ("failed".into(), Some("uncertain".into())));
    assert_eq!((d.sent(), d.terminals.lock().unwrap().len()), (0, 0));
}

#[tokio::test]
async fn a_strict_holder_bot_keeps_its_session_when_the_new_program_cannot_run_there() {
    let d = desk(Wrapper::Refuses, true).await;
    d.change_program();
    let bot = testing::bot(&d.history, "Worker");
    assert!(!rotate_idle_if_template_mismatched(&d.w, "core", &bot, &d.old).await);
    assert!(d.old_runs().await);
}

#[tokio::test]
async fn a_person_message_also_replaces_the_idle_session_of_the_old_program() {
    let d = desk(Wrapper::Refuses, false).await;
    d.change_program();
    let agent = resolve_bot_agent_for_person(&d.w, "core", &d.bot.id).await.unwrap().unwrap();
    assert_eq!(agent.template.as_deref(), Some(NEW));
    assert!(!d.old_runs().await);
    assert_eq!(d.terminals.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn the_main_bot_renews_only_an_idle_session() {
    let d = desk(Wrapper::Refuses, false).await;
    let ask = |key: &str, bot: &str| {
        let (w, key, bot) = (d.w.clone(), key.to_owned(), bot.to_owned());
        async move { answer(&w, Ok("core".into()), &key, Ask::SessionRenew { bot }).await.unwrap_err() }
    };
    let busy = |logical: Option<&str>| {
        d.history.db().unwrap().execute("UPDATE structured_launches SET active_logical=?1", [logical]).unwrap();
    };

    assert!(ask(&d.old_key, "Worker").await.contains("Only the main bot"));
    assert!(ask(&d.chief_key, "Chief").await.contains("your own session"));
    busy(Some("task:1"));
    assert!(d.renew().await.unwrap_err().contains(SESSION_BUSY), "refused while it works");
    busy(None);
    let _approval = d.w.approvals.push_test_pending(1, &d.bot.agent_name, "Bash", "{}");
    d.w.approvals.assign_test_pending(1, &d.old_key);
    assert!(d.renew().await.unwrap_err().contains(SESSION_BUSY), "refused while an approval waits");
    d.change_program();
    assert!(!rotate_idle_if_template_mismatched(&d.w, "core", &testing::bot(&d.history, "Worker"), &d.old).await);
    d.w.approvals.clear_test_pending(1);
    assert!(d.old_runs().await, "a refusal leaves the session alone");
    assert!(d.notes().is_empty());

    d.old_session_replied("The sample build is green.");
    let said = d.renew().await.unwrap();
    assert!(said.contains("was ended"), "{said}");
    assert!(!d.old_runs().await);
    let notes = d.notes();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("The sample build is green."), "the next session reads the recent exchanges");
    assert!(d.renew().await.unwrap().contains("no running session"));
}

/// Core says "idle" for each of these. A dialog, a panel nobody knows and a screen that cannot be read.
#[tokio::test]
async fn a_dialog_or_an_unread_screen_keeps_the_old_session_until_its_message_box_is_back() {
    for screen in [json!(DIALOG), json!("  Some new panel\n\n  Loading\n"), Value::Null] {
        let d = core_desk(screen.clone()).await;
        d.change_program();
        let outbox = d.hand_off();

        let refused = d.renew().await.unwrap_err();
        assert!(refused.contains(SESSION_DIALOG), "{screen}: {refused}");
        retired_gemini(&d.w, "core", &d.w.agents().await.unwrap()).await;
        let held = d.deliver().await;
        assert!(matches!(held, Outcome::Deferred), "{screen}: {held:?}");
        assert!(d.old_runs().await, "{screen}: the session with the question stays");
        assert!(d.sends.lock().unwrap().is_empty(), "{screen}: nothing is typed");
        assert_eq!(d.row(outbox).0, "pending");
        assert!(d.notes().is_empty());

        d.set_old("test_screen", json!(BOX));
        d.due();
        let ended = d.deliver().await;
        assert!(matches!(ended, Outcome::Rotated), "{screen}: {ended:?}");
        d.due();
        assert!(matches!(d.deliver().await, Outcome::Typed));
        d.assert_moved(outbox).await;
    }
}

#[tokio::test]
async fn a_message_on_its_way_or_a_working_helper_keeps_the_session() {
    let d = core_desk(json!(BOX)).await;
    let turn = crate::task_turn(&d.w, &d.old.address, d.old.created_ms).await;
    assert!(d.renew().await.unwrap_err().contains("a message is on its way"));
    drop(turn);

    // Written down for this session, not typed yet.
    let run = |sql: &str| {
        d.history.db().unwrap().execute(sql, []).unwrap();
    };
    run("INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
         VALUES('core','t2',42,'worker','task','pending','waiting',1)");
    assert!(d.renew().await.unwrap_err().contains(SESSION_BUSY));
    run("UPDATE journal SET state='sent' WHERE text='waiting'");

    d.history.db().unwrap().execute_batch(&format!(
        "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
         VALUES('helper-launch','core','t9',42,'helper','task','sent','work',1);
         INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
         VALUES(last_insert_rowid(),'{}','sub','easy','claude','default');", d.old_key,
    )).unwrap();
    d.terminals.lock().unwrap().push(json!({
        "address": "t9", "created_ms": 42, "name": "helper", "state": "live", "template": NEW, "turn": 1,
        "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": "helper-launch"},
        "status": {"state": "working", "app": "claude", "msg": ""},
    }));
    d.change_program();
    assert!(d.renew().await.unwrap_err().contains(SESSION_BUSY));
    assert!(!rotate_idle_if_template_mismatched(&d.w, "core", &testing::bot(&d.history, "Worker"), &d.old).await);
    assert!(d.old_runs().await);
    assert!(d.notes().is_empty());

    d.terminals.lock().unwrap()[1]["status"]["state"] = json!("idle");
    assert!(d.renew().await.unwrap().contains("was ended"));
    let left = d.terminals.lock().unwrap().clone();
    assert_eq!(left.len(), 1, "the helper's own session stays: {left:?}");
    assert_eq!(left[0]["address"], "t9");
}

#[tokio::test]
async fn a_session_that_could_not_be_ended_loses_nothing_and_leaves_one_hand_over_note() {
    let d = core_desk(json!(BOX)).await;
    d.old_session_replied("The sample build is green.");
    d.set_old("test_kill", json!("refused"));
    let outbox = d.hand_off();
    for _ in 0..2 {
        assert!(d.renew().await.unwrap_err().contains("could not be ended"));
        assert!(d.old_runs().await);
        assert!(d.notes().is_empty(), "the session goes on, so it hands nothing over");
        assert_eq!(d.row(outbox).0, "pending");
    }

    // It ends, but the answer is an error. The next session still gets the note, and only one.
    d.old_session_replied("The sample release is out.");
    d.set_old("test_kill", json!("unanswered"));
    d.change_program();
    let said = d.renew().await.unwrap();
    assert!(said.contains("was ended"), "{said}");
    let notes = d.notes();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("The sample release is out."), "the note is up to date: {notes:?}");
    assert!(matches!(d.deliver().await, Outcome::Typed));
    d.assert_moved(outbox).await;
    assert_eq!(d.notes().len(), 1);
}

#[tokio::test]
async fn the_saved_transport_applies_again_when_the_bot_returns_to_its_program() {
    let d = desk(Wrapper::Refuses, false).await;
    d.change_program();
    let moved = resolve_bot_agent_for_person(&d.w, "core", &d.bot.id).await.unwrap().unwrap();
    assert_eq!((moved.template.as_deref(), moved.is_holder()), (Some(NEW), false));
    let pinned = |agent: &Terminal| structured::pinned(&d.history.db().unwrap(), agent.launch_key().unwrap()).unwrap();
    assert_eq!(pinned(&moved), None);

    // The next session of the old program finds a wrapper that listens.
    let holder = d.holder.as_ref().unwrap();
    holder.register_template_command(OLD, vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]).await;
    let (history, endpoint) = (d.history.clone(), d.endpoint.clone().unwrap());
    let publish = tokio::spawn(async move {
        loop {
            let _ = history.db().unwrap().execute(
                "UPDATE structured_launches SET endpoint=?1,provider_session='new-session' WHERE endpoint IS NULL",
                [endpoint.to_str().unwrap()],
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    d.history.db().unwrap().execute("UPDATE bots SET template=?2 WHERE id=?1", params![d.bot.id, OLD]).unwrap();
    let back = resolve_bot_agent_for_person(&d.w, "core", &d.bot.id).await.unwrap().unwrap();
    publish.abort();
    assert_eq!((back.template.as_deref(), back.is_holder()), (Some(OLD), true));
    assert_eq!(pinned(&back), Some(Protocol::Acp));
    assert!(d.terminals.lock().unwrap().is_empty(), "the session of the other program is gone");
    holder.end_session(&back).await.unwrap();
}

#[tokio::test]
async fn a_holder_session_is_kept_when_nobody_can_tell_what_it_shows() {
    let d = desk(Wrapper::Refuses, false).await;
    assert!(no_dialog(&d.w, &d.old).await, "the questions of a structured session are approvals");
    // Without a structured transport the holder has only the raw output of the terminal.
    d.history.db().unwrap().execute("DELETE FROM structured_launches", []).unwrap();
    assert!(!no_dialog(&d.w, &d.old).await);
    assert!(d.renew().await.unwrap_err().contains("was not renewed"));
    assert!(d.old_runs().await);

    // A holder that does not answer is no proof that the session is gone.
    d.stop.as_ref().unwrap().send(true).unwrap();
    let mut said = d.renew().await;
    for _ in 0..50 {
        if said.as_ref().is_err_and(|why| why.contains(SESSION_CHANGED)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        said = d.renew().await;
    }
    panic!("{said:?}");
}

/// The two other places that end an idle session on their own.
#[tokio::test]
async fn context_rotation_and_the_end_of_a_retired_program_wait_for_the_message_box_too() {
    let d = core_desk(json!(DIALOG)).await;
    d.history.db().unwrap().execute(
        "UPDATE journal SET session_usage='{\"context_tokens\":5000000}' WHERE launch_key=?1", [&d.old_key],
    ).unwrap();
    let rotate = || crate::bots::rotation::rotate_if_due(&d.w, "core", &d.old);
    assert!(matches!(rotate().await, Ok(false)));
    assert!(d.old_runs().await);
    assert!(d.notes().is_empty());
    d.set_old("test_screen", json!(BOX));
    assert!(matches!(rotate().await, Ok(true)));
    assert!(!d.old_runs().await);
    assert_eq!(d.notes().len(), 1);

    let d = core_desk(json!(DIALOG)).await;
    d.set_old("template", json!("swarmhub-gemini"));
    retired_gemini(&d.w, "core", &d.w.agents().await.unwrap()).await;
    assert!(d.old_runs().await);
    d.set_old("test_screen", json!(BOX));
    retired_gemini(&d.w, "core", &d.w.agents().await.unwrap()).await;
    assert!(!d.old_runs().await);
}

impl Desk {
    /// Core goes away. Returns the number of calls that still try to reach it.
    fn without_core(&mut self) -> Arc<AtomicUsize> {
        let socket = self.w.core.0.clone();
        std::fs::remove_file(&socket).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        self.tasks.push(tokio::spawn(async move {
            // Each call opens a connection of its own. It is closed without an answer.
            while let Ok((stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        }));
        calls
    }

    fn started_without_auto(&self) {
        self.history.db().unwrap()
            .execute("UPDATE journal SET launch_auto=0 WHERE launch_key=?1", [&self.old_key]).unwrap();
    }

    async fn reap(&self) {
        // Idle for longer than the limit of the reaper below.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let agents = sessions_of(&self.w, &self.bot).await.unwrap().agents;
        let config = crate::antigravity_reaper::Config { max_idle_count: 0, idle_reap_ms: 1 };
        crate::antigravity_reaper::reap(&self.w, "core", &agents, config).await;
    }
}

#[tokio::test]
async fn a_holder_session_is_found_and_written_to_while_core_is_away() {
    let mut d = desk(Wrapper::Refuses, false).await;
    let outbox = d.hand_off();
    let calls = d.without_core();

    let found = sessions_of(&d.w, &d.bot).await.unwrap();
    assert_eq!(found.core_id, "core", "the id that its launch is recorded under");
    assert_eq!(found.agents.len(), 1);
    assert_eq!((found.agents[0].address.as_str(), found.agents[0].is_holder()), (d.old.address.as_str(), true));

    let mut item = crate::history::PersonPending {
        id: 1, bot: Some(d.bot.id.clone()), core_id: "core".into(), address: String::new(), created_ms: 0,
        task: 1, prompt: TEXT.into(),
    };
    let (core_id, hello) = person_core(&d.w, &item).await.unwrap();
    assert_eq!((core_id.as_str(), hello.is_none()), ("core", true), "a message for the bot");
    item.bot = None;
    (item.address, item.created_ms) = (d.old.address.clone(), d.old.created_ms);
    let (core_id, hello) = person_core(&d.w, &item).await.unwrap();
    assert_eq!((core_id.as_str(), hello.is_none()), ("core", true), "a message for the session");

    // The wrapper hangs up, so the message did reach the transport of the session and waits for the next try.
    let sent = d.deliver().await;
    assert!(matches!(sent, Outcome::Deferred), "{sent:?}");
    assert_eq!(d.phases(), ["not_sent"]);
    assert_eq!(d.row(outbox), ("pending".into(), Some("unsent".into())));
    assert!(d.old_runs().await);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_newer_launch_or_a_missing_session_is_looked_up_in_core_too() {
    let mut d = desk(Wrapper::Refuses, false).await;
    assert!(holder_session_of(&d.w, &d.bot).await.unwrap().is_some());
    let newer = testing::session(&d.history, "Worker", "t3");
    d.history.db().unwrap()
        .execute("UPDATE journal SET parent_bot_id=?1 WHERE launch_key=?2", params![d.bot.id, newer]).unwrap();
    assert!(holder_session_of(&d.w, &d.bot).await.unwrap().is_none(), "the newer launch can run in Core");
    d.history.db().unwrap().execute("UPDATE journal SET parent_bot_id=NULL WHERE launch_key=?1", [&newer]).unwrap();

    d.w.end_agent(&d.old).await.unwrap();
    assert!(holder_session_of(&d.w, &d.bot).await.unwrap().is_none());
    assert!(sessions_of(&d.w, &d.bot).await.unwrap().agents.is_empty());
    let calls = d.without_core();
    assert!(sessions_of(&d.w, &d.bot).await.is_err(), "no session is not the same as no answer");
    assert!(calls.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn auto_mode_ends_a_holder_session_only_at_a_permission_prompt() {
    let mut d = desk(Wrapper::Refuses, false).await;
    d.started_without_auto();
    let calls = d.without_core();
    crate::bot_agent_settings::end_session_stuck_without_auto(&d.w, &d.bot.id).await;
    assert!(d.old_runs().await, "nothing waits for the person");

    let _hold = d.w.approvals.push_test_pending(7, &d.bot.agent_name, "Bash", "{}");
    d.w.approvals.assign_test_pending(7, &d.old_key);
    crate::bot_agent_settings::end_session_stuck_without_auto(&d.w, &d.bot.id).await;
    assert!(!d.old_runs().await);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn an_idle_antigravity_session_in_the_holder_is_reaped_without_core() {
    let mut d = desk(Wrapper::Refuses, false).await;
    let calls = d.without_core();
    let _hold = d.w.approvals.push_test_pending(7, &d.bot.agent_name, "Bash", "{}");
    d.w.approvals.assign_test_pending(7, &d.old_key);
    d.reap().await;
    assert!(d.old_runs().await, "an open approval keeps it");
    d.w.approvals.clear_test_pending(7);
    d.reap().await;
    assert!(!d.old_runs().await);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_core_session_is_still_found_renewed_and_reaped_through_core() {
    let d = core_desk(json!(BOX)).await;
    let found = sessions_of(&d.w, &d.bot).await.unwrap();
    assert_eq!((found.core_id.as_str(), found.agents.len()), ("core", 1));
    assert_eq!((found.agents[0].address.as_str(), found.agents[0].is_holder()), ("t2", false));
    assert!(d.w.output(&d.old).await.unwrap().text.contains('❯'));
    d.started_without_auto();
    crate::bot_agent_settings::end_session_stuck_without_auto(&d.w, &d.bot.id).await;
    assert!(d.old_runs().await);
    d.set_old("status", json!({"state": "blocked", "kind": "permission", "app": "antigravity", "msg": ""}));
    crate::bot_agent_settings::end_session_stuck_without_auto(&d.w, &d.bot.id).await;
    assert!(!d.old_runs().await);

    let d = core_desk(json!(BOX)).await;
    d.reap().await;
    assert!(!d.old_runs().await);
}

impl Desk {
    /// From now on the holder is reached through a relay. `hang_up` says for each next connection whether it is
    /// closed without an answer; the ones after that go through. A list of the sessions takes one connection.
    fn relay_holder(&mut self, hang_up: &[bool]) {
        let dir = self.endpoint.as_ref().unwrap().parent().unwrap().to_owned();
        let (front, back) = (dir.join("relay.sock"), dir.join("h.sock"));
        let listener = bind_private_socket(&front).unwrap();
        let mut hang_up = hang_up.to_vec().into_iter();
        self.tasks.push(tokio::spawn(async move {
            while let Ok((mut near, _)) = listener.accept().await {
                if hang_up.next().unwrap_or(false) {
                    continue;
                }
                let mut far = tokio::net::UnixStream::connect(&back).await.unwrap();
                tokio::spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
                });
            }
        }));
        set_holder_for_test(&self.history, HolderBackend::new(front, 1, "ws-stale", Some(self.history.clone())));
    }
}

/// The list of the sessions still had the error, and the wrapper answers by the time the session is looked at again.
#[tokio::test]
async fn an_errored_session_whose_transport_is_back_is_not_ended() {
    let d = core_desk(json!(BOX)).await;
    let dir = tempfile::Builder::new().prefix("shld-stale-").tempdir_in("/tmp").unwrap();
    let endpoint = dir.path().join("st").join("turn");
    {
        let db = d.history.db().unwrap();
        Protocol::Acp.pin(&db, &d.old_key).unwrap();
        db.execute(
            "UPDATE structured_launches SET endpoint=?2,provider_session='old-session',address=?3,created_ms=?4
             WHERE launch_key=?1",
            params![d.old_key, endpoint.to_str().unwrap(), d.old.address, d.old.created_ms],
        )
        .unwrap();
    }
    d.set_old("status", json!({"state": "error", "app": "antigravity", "msg": "HTTP 503"}));

    let mut seen = Seen::default();
    let start = 1_000_000;
    watch_at(&d.w, &mut seen, start).await;
    assert_eq!(seen.errored.get(&d.old_key).copied(), Some(start), "without its wrapper the reported error counts");

    d.set_old("test_publish", json!(endpoint.to_str().unwrap()));
    watch_at(&d.w, &mut seen, start + ERROR_RECOVERY_MS).await;
    assert!(endpoint.exists(), "the session was looked at again");
    assert!(d.old_runs().await, "its transport says that it is idle");
    assert!(!seen.errored.contains_key(&d.old_key));
    assert!(seen.error_recovery.get(&d.bot.id).is_none_or(|recovery| recovery.consecutive == 0));
}

#[tokio::test]
async fn a_message_for_a_core_session_asks_core_although_the_bot_runs_in_the_holder() {
    let mut d = desk(Wrapper::Refuses, false).await;
    let item = crate::history::PersonPending {
        id: 1, bot: Some(d.bot.id.clone()), core_id: "core".into(), address: "t9".into(), created_ms: 42,
        task: 1, prompt: TEXT.into(),
    };
    assert!(holder_session_of(&d.w, &d.bot).await.unwrap().is_some());
    let (core_id, hello) = person_core(&d.w, &item).await.unwrap();
    assert_eq!(core_id, "core");
    assert!(hello.is_some_and(|hello| hello.supports("terminal.put")), "Core says whether it takes attachments");

    let calls = d.without_core();
    assert!(person_core(&d.w, &item).await.is_err(), "the holder does not vouch for a session of Core");
    assert!(calls.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn a_todo_reminder_waits_while_the_holder_does_not_list_a_helper() {
    let mut d = desk(Wrapper::Refuses, false).await;
    d.history.db().unwrap().execute_batch(&format!(
        "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
         VALUES('helper-launch','core','t9',42,'helper','task','sent','work',1);
         INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
         VALUES(last_insert_rowid(),'{}','sub','easy','claude','default');", d.old_key,
    )).unwrap();
    d.holder.as_ref().unwrap()
        .spawn_direct(
            "helper".into(),
            "helper-launch".into(),
            "/bin/sh".into(),
            vec!["-c".into(), "sleep 120".into()],
            None,
            BTreeMap::new(),
            SessionMode::Pipe,
            BTreeMap::new(),
        )
        .await
        .unwrap();
    let outbox = d.hand_off();
    let mut reminder = ready_outbox_at(&d.history.db().unwrap(), now() + 10).remove(0);
    reminder.todo = true;

    d.relay_holder(&[false, true, true, true]);
    // The bot's own session is found, then the list of all sessions fails.
    let sent = deliver(&d.w, &reminder).await;
    assert!(matches!(sent, Outcome::Later), "{sent:?}");
    // Not even the bot's own session is found.
    let sent = deliver(&d.w, &reminder).await;
    assert!(matches!(sent, Outcome::Later), "{sent:?}");
    // The holder answers again, and its list has the helper.
    let sent = deliver(&d.w, &reminder).await;
    assert!(matches!(sent, Outcome::Deferred), "{sent:?}");

    assert!(d.phases().is_empty(), "nothing goes to the session");
    assert!(d.terminals.lock().unwrap().is_empty(), "no second session is started");
    assert_eq!(d.row(outbox).0, "pending");
}

#[tokio::test]
async fn a_completion_goes_to_a_holder_session_through_its_transport_without_core() {
    use crate::{bots::completions::{self, Blocker}, jobs::{self, tests as fixture}};

    let mut d = desk(Wrapper::Refuses, false).await;
    {
        let mut db = d.history.db().unwrap();
        let job = jobs::submit(&mut db, &d.bot.id, "holder-completion", &fixture::submission()).unwrap();
        assert_eq!(fixture::dispatch(&mut db, &job), jobs::Dispatch::Recorded);
        jobs::finish(&mut db, &job.id, fixture::ATTEMPT, &fixture::success()).unwrap();
    }
    crate::bots::write(&d.history, completions::stage_waiting).unwrap();
    let calls = d.without_core();
    let ready = ready_outbox_at(&d.history.db().unwrap(), now() + 10);
    assert_eq!(ready.len(), 1);
    assert!(ready[0].completion);
    deliver_completion(&d.w, &ready[0]).await;

    // The wrapper hangs up, so the completion did reach the transport of the session and waits for the next try.
    assert_eq!(d.phases(), ["not_sent"]);
    let (state, blocker): (String, Option<String>) = d.history.db().unwrap()
        .query_row("SELECT state,blocker FROM job_deliveries WHERE outbox=?1", [ready[0].id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!((state.as_str(), blocker.as_deref()), ("pending", Some(Blocker::Changed.text())));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

/// Long enough after the launches of the fixture that Core lists them or they failed.
fn later() -> i64 {
    now() + 10 * 60_000
}

impl Desk {
    /// The desk has looked at all sessions once and found none in Core. Then Core goes away.
    async fn all_in_holder(&mut self, seen: &mut Seen) -> Arc<AtomicUsize> {
        watch_at(&self.w, seen, later()).await;
        self.without_core()
    }

    /// A check-in runs in the old session over `protocol`, and a person has waited behind it. Returns the commands
    /// its transport gets, each of which it takes, and the check-in's task.
    fn person_waits_behind_a_checkin(&mut self, protocol: Protocol) -> (Arc<Mutex<Vec<Value>>>, i64) {
        let endpoint = self.endpoint.as_ref().unwrap().with_file_name("guard");
        let turns = bind_private_socket(&endpoint).unwrap();
        let frames = Arc::new(Mutex::new(Vec::new()));
        let got = frames.clone();
        self.tasks.push(tokio::spawn(async move {
            while let Ok((stream, _)) = turns.accept().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                let _ = stream.read_line(&mut line).await;
                if line.is_empty() {
                    continue;
                }
                got.lock().unwrap().push(serde_json::from_str(&line).unwrap());
                let _ = stream.write_u8(1).await;
            }
        }));
        let db = self.history.db().unwrap();
        let (address, created) = (&self.old.address, self.old.created_ms);
        db.execute(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES('core',?1,?2,?3,'task','sent','Daily check-in',?4)",
            params![address, created, self.bot.agent_name, now()],
        ).unwrap();
        let checkin = db.last_insert_rowid();
        db.execute(
            "INSERT INTO bot_outbox(bot,cause,text,state,task,created_ms,give_up_ms)
             VALUES(?1,'checkin','Daily check-in','typed',?2,?3,?3+9999999)",
            params![self.bot.id, checkin, now()],
        ).unwrap();
        db.execute(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
             VALUES('core',?1,?2,?3,'task','pending','Are you there?',?4,'user')",
            params![address, created, self.bot.agent_name, now()],
        ).unwrap();
        db.execute(
            "INSERT INTO person_pending(bot,core_id,address,created_ms,task,prompt,created_at_ms,preempt_after_ms)
             VALUES(?1,'core',?2,?3,?4,'Are you there?',?5,?5)",
            params![self.bot.id, address, created, db.last_insert_rowid(), now() - 60_000],
        ).unwrap();
        db.execute(
            "UPDATE structured_launches SET turn_transport=?2,endpoint=?3,active_logical=?4 WHERE launch_key=?1",
            params![self.old_key, protocol.name(), endpoint.to_str().unwrap(), format!("task:{checkin}")],
        ).unwrap();
        (frames, checkin)
    }

    /// A helper of the bot's session that runs in the holder.
    async fn holder_helper(&self) {
        self.history.db().unwrap().execute_batch(&format!(
            "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES('helper-launch','core','t9',42,'helper','task','sent','work',{});
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
             VALUES(last_insert_rowid(),'{}','sub','easy','claude','default');", now(), self.old_key,
        )).unwrap();
        let started = self.holder.as_ref().unwrap()
            .spawn_direct("helper".into(), "helper-launch".into(), "/bin/sh".into(), vec!["-c".into(), "sleep 120".into()],
                None, BTreeMap::new(), SessionMode::Pipe, BTreeMap::new())
            .await
            .unwrap();
        self.history.db().unwrap().execute(
            "UPDATE journal SET address=?1,created_ms=?2 WHERE launch_key='helper-launch'",
            params![started.address, started.created_ms],
        ).unwrap();
    }

    async fn helpers(&self) -> Vec<Value> {
        let parent = crate::helpers::ParentRef { address: self.old.address.clone(), created_ms: self.old.created_ms };
        let listing = crate::helpers::listing(&self.w, "core".into(), &self.old_key, parent, true).await;
        let Ok(listing) = listing else { panic!("the helpers could not be listed") };
        serde_json::to_value(listing).unwrap()["helpers"].as_array().unwrap().clone()
    }
}

#[tokio::test]
async fn the_watch_leaves_core_alone_while_every_session_runs_in_the_holder() {
    let mut d = desk(Wrapper::Refuses, false).await;
    let mut seen = Seen::default();
    let calls = d.all_in_holder(&mut seen).await;
    for _ in 0..4 {
        watch_at(&d.w, &mut seen, later()).await;
    }
    assert_eq!(d.w.core_id().await.unwrap(), "core");
    let agents = d.w.agents().await.unwrap();
    assert!(agents.iter().any(|agent| agent.address == d.old.address));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");

    // A launch that may have gone to Core: it is asked again at once.
    d.history.db().unwrap().execute(
        "INSERT INTO journal(launch_key,core_id,agent,kind,state,text,at_ms)
         VALUES('typed-launch','core','typed','task','pending','work',?1)", [now()],
    ).unwrap();
    assert!(d.w.agents().await.is_err());
    assert!(d.w.core_id().await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn the_watch_keeps_asking_core_while_a_session_runs_there_or_a_launch_is_fresh() {
    let d = desk(Wrapper::Refuses, false).await;
    // The main bot's launch is only a moment old, so it may still come up in Core.
    watch_at(&d.w, &mut Seen::default(), now()).await;
    assert!(crate::core_rest::of(&d.history).is_none());
    // Its session runs in Core.
    d.terminals.lock().unwrap().push(json!({
        "address": "t1", "created_ms": 42, "name": "chief", "state": "live", "template": OLD, "turn": 1,
        "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": d.chief_key},
        "status": {"state": "idle", "app": "antigravity", "msg": ""}, "test_screen": BOX,
    }));
    watch_at(&d.w, &mut Seen::default(), later()).await;
    assert!(crate::core_rest::of(&d.history).is_none());
    // A workspace whose bots all run in Core never stops asking it.
    let legacy = core_desk(json!(BOX)).await;
    legacy.terminals.lock().unwrap().clear();
    watch_at(&legacy.w, &mut Seen::default(), later()).await;
    assert!(crate::core_rest::of(&legacy.history).is_none());
}

/// The roster an app loads, twice, and the count of working agents.
async fn load_roster(w: &Workspace) -> Value {
    use axum::extract::{Query, State};
    let mut counts = None;
    for _ in 0..20 {
        // It gives up after a short time, which a busy computer can need for the holder's answer.
        if let Some(found) = crate::active_counts_fast(w).await {
            counts = Some(found);
            break;
        }
    }
    assert!(counts.is_some());
    let mut roster = Value::Null;
    for _ in 0..2 {
        let query = Query(crate::WorkspaceQuery::default());
        let Ok(loaded) = crate::workspace_state(State(w.clone()), query).await else {
            panic!("the roster did not load")
        };
        roster = loaded.0;
    }
    roster
}

#[tokio::test]
async fn rosters_project_checks_and_template_checks_leave_core_alone_too() {
    let mut d = desk(Wrapper::Refuses, false).await;
    // This project is on the workspace's own host, which is no machine of Core.
    d.history.db().unwrap().execute(
        "INSERT INTO projects(name,machine,folder,created_ms) VALUES('here',?1,'/srv/here',1)",
        [crate::projects::WORKSPACE_HOST],
    ).unwrap();
    let mut seen = Seen::default();
    watch_at(&d.w, &mut seen, later()).await;
    let templates = d.w.templates().await.unwrap();
    let calls = d.without_core();

    let roster = load_roster(&d.w).await;
    assert_eq!((&roster["core"], &roster["version"]), (&json!("core"), &json!("test")));
    assert_eq!(roster["attachments"], true, "Core's methods are still known");
    assert!(!roster["templates"].as_array().unwrap().is_empty());
    assert!(roster["agents"].as_array().unwrap().iter().any(|agent| agent["address"] == d.old.address.as_str()));
    for _ in 0..3 {
        watch_at(&d.w, &mut seen, later()).await;
    }
    let kept = d.w.templates().await.unwrap();
    assert_eq!(kept.len(), templates.len());
    assert!(kept.iter().zip(&templates).all(|(a, b)| (&a.name, &a.command) == (&b.name, &b.command)));

    // The idle session of the old program is replaced with the templates that are known.
    d.change_program();
    assert!(rotate_idle_if_template_mismatched(&d.w, "core", &testing::bot(&d.history, "Worker"), &d.old).await);
    assert!(!d.old_runs().await);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_restart_with_every_session_in_the_holder_starts_without_core() {
    let mut d = desk(Wrapper::Refuses, false).await;
    watch_at(&d.w, &mut Seen::default(), later()).await;
    d.w.templates().await.unwrap();
    let calls = d.without_core();
    crate::core_rest::restart(&d.history);

    crate::session_metrics::reconcile_startup(&d.w).await;
    let mut seen = Seen::default();
    for _ in 0..3 {
        watch_at(&d.w, &mut seen, later()).await;
    }
    assert_eq!(load_roster(&d.w).await["core"], "core");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");

    // A launch that may have gone to Core just before a restart: it is asked.
    d.history.db().unwrap().execute(
        "INSERT INTO journal(launch_key,core_id,agent,kind,state,text,at_ms)
         VALUES('typed-launch','core','typed','task','pending','work',?1)", [now()],
    ).unwrap();
    crate::core_rest::restart(&d.history);
    assert!(d.w.agents().await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_window_noted_for_a_holder_session_is_not_looked_for_in_core() {
    let mut d = desk(Wrapper::Refuses, false).await;
    let calls = d.without_core();
    note_blocked_window_for_launch(
        &d.history, &d.old_key, &d.old.address, &crate::core::BlockedWindow::ClaudeAutoModeSetup, None, None,
    );
    assert!(has_blocked_window(&d.history, &d.old_key));
    assert_eq!(still_held(&d.w, &d.old, &d.old_key, None, None, later()).await, None);
    assert!(!has_blocked_window(&d.history, &d.old_key), "nothing holds messages back there");
    assert!(d.w.dialog_text(&d.old).await.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_waiting_person_gets_a_note_into_a_background_turn_in_the_holder() {
    let mut d = desk(Wrapper::Refuses, false).await;
    let calls = d.without_core();
    let (frames, checkin) = d.person_waits_behind_a_checkin(Protocol::Codex);
    use crate::bots::turn_guard::preempt_background_turn_if_working as preempt;
    assert!(preempt(&d.w, "core", &d.old).await);
    assert!(!preempt(&d.w, "core", &d.old).await, "once for each turn");
    let frames = frames.lock().unwrap().clone();
    assert_eq!(frames.len(), 1);
    assert_eq!((&frames[0]["op"], &frames[0]["target"]), (&json!("nudge"), &json!(format!("task:{checkin}"))));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_background_turn_that_takes_no_note_is_stopped_for_a_waiting_person() {
    let mut d = desk(Wrapper::Refuses, false).await;
    let calls = d.without_core();
    let (frames, checkin) = d.person_waits_behind_a_checkin(Protocol::Acp);
    use crate::bots::turn_guard::{nudge_human_turn_if_working, preempt_background_turn_if_working as preempt};
    assert!(!nudge_human_turn_if_working(&d.w, "core", &d.bot.id, &d.old).await);
    assert!(preempt(&d.w, "core", &d.old).await);
    for _ in 0..100 {
        if !frames.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let frames = frames.lock().unwrap().clone();
    assert_eq!(frames.len(), 1);
    assert_eq!((&frames[0]["op"], &frames[0]["target"]), (&json!("interrupt"), &json!(format!("task:{checkin}"))));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_failed_held_interrupt_does_not_mark_turn_preempted_and_retries() {
    let mut d = desk(Wrapper::Refuses, false).await;
    let calls = d.without_core();
    let (frames, checkin) = d.person_waits_behind_a_checkin(Protocol::Acp);
    let good_endpoint: String = d
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT endpoint FROM structured_launches WHERE launch_key=?1",
            [&d.old_key],
            |r| r.get(0),
        )
        .unwrap();
    let bad_endpoint = d.endpoint.as_ref().unwrap().with_file_name("guard-fail");
    let failing = bind_private_socket(&bad_endpoint).unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen_attempts = attempts.clone();
    d.tasks.push(tokio::spawn(async move {
        while let Ok((stream, _)) = failing.accept().await {
            seen_attempts.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    }));
    d.history
        .db()
        .unwrap()
        .execute(
            "UPDATE structured_launches SET endpoint=?2 WHERE launch_key=?1",
            params![d.old_key, bad_endpoint.to_str().unwrap()],
        )
        .unwrap();

    use crate::bots::turn_guard::preempt_background_turn_if_working as preempt;
    assert!(preempt(&d.w, "core", &d.old).await);
    for _ in 0..100 {
        if attempts.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(attempts.load(Ordering::SeqCst) >= 1, "expected failing interrupt attempt");
    // Give stop_held_background_turn a moment to finish dropping its in-memory guard.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let marked: i64 = d
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM bot_state WHERE key LIKE 'bg_preempted:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(marked, 0, "failed interrupt must not permanently mark turn preempted in SQLite");

    // Restore a healthy endpoint and verify preemption retries and succeeds.
    d.history
        .db()
        .unwrap()
        .execute(
            "UPDATE structured_launches SET endpoint=?2 WHERE launch_key=?1",
            params![d.old_key, good_endpoint],
        )
        .unwrap();
    assert!(preempt(&d.w, "core", &d.old).await, "preemption must retry after error");
    for _ in 0..100 {
        if !frames.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let frames = frames.lock().unwrap().clone();
    assert_eq!(frames.len(), 1);
    assert_eq!(
        (&frames[0]["op"], &frames[0]["target"]),
        (&json!("interrupt"), &json!(format!("task:{checkin}")))
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    let marked: i64 = d
        .history
        .db()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM bot_state WHERE key LIKE 'bg_preempted:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(marked, 1, "successful interrupt must mark turn preempted in SQLite");
    assert!(!preempt(&d.w, "core", &d.old).await, "must not interrupt same turn twice");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn nobody_looks_for_a_dialog_in_a_holder_session() {
    let mut d = desk(Wrapper::Refuses, false).await;
    // Without its transport nothing but the backend tells that the session has no screen.
    d.history.db().unwrap().execute("DELETE FROM structured_launches", []).unwrap();
    let calls = d.without_core();
    let mut agent = d.old.clone();
    agent.status = Some(crate::core::Status { state: "blocked".into(), ..Default::default() });
    crate::bots::dialogs::refresh(&d.w, &[agent], now()).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn helpers_in_the_holder_are_listed_and_kept_without_core() {
    let mut d = desk(Wrapper::Refuses, false).await;
    d.holder_helper().await;
    let calls = d.all_in_holder(&mut Seen::default()).await;
    let helpers = d.helpers().await;
    assert_eq!(helpers.len(), 1);
    assert_eq!(helpers[0]["name"], "sub");
    crate::helpers::stop_answered(&d.w).await;
    assert_eq!(d.helpers().await.len(), 1, "it has not answered yet");

    // The holder does not list its sessions. Nothing shows that the helper ended.
    d.relay_holder(&[true; 3]);
    crate::helpers::stop_answered(&d.w).await;
    assert_eq!(d.helpers().await.len(), 1);
    let saved: i64 = d.history.db().unwrap()
        .query_row("SELECT count(*) FROM journal WHERE reply_for='helper-launch'", [], |r| r.get(0)).unwrap();
    assert_eq!(saved, 0, "no answer is saved for a helper that may run");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

/// Sessions of the structured programs run `sleep` in this holder. A review still starts its own program.
async fn keep_running(holder: &HolderBackend) {
    for template in [OLD, CODEX, AGY, CLAUDE] {
        holder.register_template_command(template, vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]).await;
    }
}

impl Desk {
    /// The next sessions of the structured programs run `sleep`, and their wrapper listens where the old session's did.
    async fn next_sessions_publish(&mut self) {
        keep_running(self.holder.as_ref().unwrap()).await;
        let (history, endpoint) = (self.history.clone(), self.endpoint.clone().unwrap());
        self.tasks.push(tokio::spawn(async move {
            loop {
                let _ = history.db().unwrap().execute(
                    "UPDATE structured_launches SET endpoint=?1,provider_session='new-session' WHERE endpoint IS NULL",
                    [endpoint.to_str().unwrap()],
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }));
    }

    /// The holder's socket is gone.
    fn without_holder(&self) {
        let missing = self.endpoint.as_ref().unwrap().with_file_name("missing.sock");
        set_holder_for_test(&self.history, HolderBackend::new(missing, 1, "ws-stale", Some(self.history.clone())));
    }

    fn launches(&self) -> i64 {
        self.history.db().unwrap()
            .query_row("SELECT count(*) FROM journal WHERE launch_key IS NOT NULL", [], |r| r.get(0)).unwrap()
    }
}

#[tokio::test]
async fn a_bot_pinned_to_the_holder_gets_its_next_session_without_core() {
    let mut d = desk(Wrapper::Refuses, true).await;
    d.next_sessions_publish().await;
    watch_at(&d.w, &mut Seen::default(), later()).await;
    d.w.templates().await.unwrap();
    let calls = d.without_core();

    d.w.end_agent(&d.old).await.unwrap();
    let item = crate::history::PersonPending {
        id: 1, bot: Some(d.bot.id.clone()), core_id: "core".into(), address: String::new(), created_ms: 0,
        task: 1, prompt: TEXT.into(),
    };
    let (core_id, hello) = person_core(&d.w, &item).await.unwrap();
    assert_eq!(core_id, "core");
    assert!(hello.is_some_and(|hello| hello.supports("terminal.put")), "Core's methods are still known");
    let next = resolve_bot_agent_for_person(&d.w, &core_id, &d.bot.id).await.unwrap().unwrap();
    assert!(next.is_holder());
    assert_ne!(next.address, d.old.address);

    assert_eq!(d.w.core_id().await.unwrap(), "core");
    assert!(d.w.agents().await.unwrap().iter().any(|agent| agent.address == next.address));
    crate::core_rest::restart(&d.history);
    assert!(crate::core_rest::templates(&d.history).is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
    d.w.end_agent(&next).await.unwrap();
}

#[tokio::test]
async fn a_failed_launch_of_a_pinned_bot_does_not_make_the_workspace_ask_core() {
    let mut d = desk(Wrapper::Refuses, true).await;
    watch_at(&d.w, &mut Seen::default(), later()).await;
    d.w.templates().await.unwrap();
    let calls = d.without_core();
    d.without_holder();

    let before = d.launches();
    assert!(start(&d.w, &d.bot, None).await.is_err());
    assert_eq!(d.launches(), before + 1, "the launch is in the journal");
    assert_eq!(d.w.core_id().await.unwrap(), "core");
    crate::core_rest::restart(&d.history);
    assert_eq!(d.w.core_id().await.unwrap(), "core");
    assert!(d.w.agents().await.is_ok());
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_bot_that_may_fall_back_to_core_still_asks_it_for_each_launch() {
    // Core is asked although its last answer is kept.
    let mut d = desk(Wrapper::Refuses, false).await;
    watch_at(&d.w, &mut Seen::default(), later()).await;
    d.w.templates().await.unwrap();
    let calls = d.without_core();
    assert!(start(&d.w, &d.bot, None).await.is_err());
    assert!(calls.load(Ordering::SeqCst) > 0);

    // The holder is gone, so the session starts in Core. The kept answer is void, also after a restart.
    let mut d = desk(Wrapper::Refuses, false).await;
    d.next_sessions_publish().await;
    watch_at(&d.w, &mut Seen::default(), later()).await;
    d.w.templates().await.unwrap();
    assert!(crate::core_rest::of(&d.history).is_some());
    d.without_holder();
    let started = start(&d.w, &d.bot, None).await.unwrap();
    assert!(!started.is_holder());
    assert_eq!(d.terminals.lock().unwrap().len(), 1);
    assert!(crate::core_rest::of(&d.history).is_none());
    crate::core_rest::restart(&d.history);
    assert!(crate::core_rest::of(&d.history).is_none());
}

/// What is kept of a launch whose session in the holder did not start.
#[derive(Debug)]
struct Dead {
    key: String,
    state: String,
    detail: Option<String>,
    kind: Option<String>,
    text: Option<String>,
}

impl Desk {
    /// The program of the next session in the holder ends before it can take a message, as one without a login does.
    async fn holder_programs_end(&self) {
        let script = "echo 'agy: the account has no login' >&2; exit 3";
        self.holder.as_ref().unwrap()
            .register_template_command(OLD, vec!["/bin/sh".into(), "-c".into(), script.into()]).await;
    }

    /// The wrapper of a session in Core listens where the old session's did. Those in the holder stay silent.
    fn core_sessions_publish(&mut self) {
        let (history, endpoint) = (self.history.clone(), self.endpoint.clone().unwrap());
        self.tasks.push(tokio::spawn(async move {
            loop {
                let _ = history.db().unwrap().execute(
                    "UPDATE structured_launches SET endpoint=?1,provider_session='core-session'
                     WHERE endpoint IS NULL AND address IS NOT NULL AND NOT EXISTS(
                         SELECT 1 FROM session_launches s WHERE s.launch_key=structured_launches.launch_key)",
                    [endpoint.to_str().unwrap()],
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }));
    }

    /// The launches after the old session's that the holder had a session for.
    fn dead_in_holder(&self) -> Vec<Dead> {
        let db = self.history.db().unwrap();
        let mut rows = db
            .prepare(
                "SELECT j.launch_key,j.state,j.detail,l.error_kind,l.error_text
                 FROM journal j JOIN session_launches s ON s.launch_key=j.launch_key AND s.backend='holder'
                 JOIN structured_launches l ON l.launch_key=j.launch_key
                 WHERE j.launch_key!=?1 ORDER BY j.id",
            )
            .unwrap();
        rows.query_map([&self.old_key], |r| {
            Ok(Dead { key: r.get(0)?, state: r.get(1)?, detail: r.get(2)?, kind: r.get(3)?, text: r.get(4)? })
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }
}

#[tokio::test]
async fn a_bot_whose_session_does_not_come_up_in_the_holder_starts_in_core() {
    let mut d = desk(Wrapper::Accepts, false).await;
    d.holder_programs_end().await;
    d.core_sessions_publish();
    watch_at(&d.w, &mut Seen::default(), later()).await;
    assert!(crate::core_rest::of(&d.history).is_some());
    d.w.end_agent(&d.old).await.unwrap();
    let before = d.launches();

    let started = start(&d.w, &d.bot, None).await.unwrap();
    assert!(!started.is_holder());
    assert_eq!(d.terminals.lock().unwrap().len(), 1);
    assert_eq!(d.launches(), before + 2, "the launch in Core is one of its own");
    assert_eq!(d.holder.as_ref().unwrap().fallback_count(), 1);
    assert!(crate::core_rest::of(&d.history).is_none(), "Core has a session now");
    let key = started.launch_key().unwrap().to_owned();
    assert_eq!(structured::pinned(&d.history.db().unwrap(), &key).unwrap(), Some(Protocol::Acp));

    // The failed launch keeps its reason and has no session left that a message could go to.
    let dead = d.dead_in_holder();
    assert_eq!(dead.len(), 1, "{dead:?}");
    let dead = &dead[0];
    assert_ne!(dead.key, key);
    assert_eq!(dead.state, "not_sent");
    assert_eq!(dead.detail.as_deref(), Some(crate::STARTED_IN_CORE));
    assert_eq!(dead.kind.as_deref(), Some("session_exited"));
    let text = dead.text.as_deref().unwrap();
    assert!(text.contains("exit code 3") && text.contains("agy: the account has no login"), "{text}");
    assert!(d.w.launched_session(&dead.key).await.unwrap().is_none());
    assert!(d.holder.as_ref().unwrap().list().await.unwrap().is_empty());

    // The next message goes to the session in Core and starts nothing.
    let next = resolve_bot_agent_for_person(&d.w, "core", &d.bot.id).await.unwrap().unwrap();
    assert_eq!(next.address, started.address);
    assert_eq!(d.launches(), before + 2);
}

#[tokio::test]
async fn a_bot_pinned_to_the_holder_does_not_start_in_core_when_its_session_does_not_come_up() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.holder_programs_end().await;
    d.core_sessions_publish();
    d.w.end_agent(&d.old).await.unwrap();
    let before = d.launches();

    let Err(refused) = start(&d.w, &d.bot, None).await else {
        panic!("expected start refusal for strict holder bot");
    };
    assert!(refused.contains("The structured provider did not start."), "{refused}");
    assert!(d.terminals.lock().unwrap().is_empty(), "nothing was started in Core");
    assert_eq!(d.launches(), before + 1);
    assert_eq!(d.holder.as_ref().unwrap().fallback_count(), 0);
    let dead = d.dead_in_holder();
    assert_eq!(dead.len(), 1, "{dead:?}");
    assert_eq!((dead[0].state.as_str(), dead[0].kind.as_deref()), ("not_sent", Some("session_exited")));
    assert!(dead[0].text.as_deref().unwrap().contains("agy: the account has no login"));
}

impl Desk {
    /// Easy helpers run the program of "Worker", medium ones Claude, which has no structured transport, and hard ones
    /// Codex, as reviews do.
    fn helper_policy(&self) {
        self.helper_policy_with_reviewer(CODEX, "gpt-5.4");
    }

    fn helper_policy_with_reviewer(&self, template: &str, model: &str) {
        let policy = json!({"max_running": 3, "difficulties": {
            "easy": {"template": OLD, "model": "gemini-test"},
            "medium": {"template": NEW, "model": "sonnet"},
            "hard": {"template": CODEX, "model": "gpt-5.4"},
        }, "review": {"template": template, "model": model}});
        std::fs::write(self.history.file().with_file_name("helper-policy.json"), policy.to_string()).unwrap();
    }

    /// Medium helpers and reviews run Claude with the workspace's own template.
    fn claude_policy(&self) {
        let claude = json!({"template": CLAUDE, "model": "sonnet"});
        let policy = json!({"max_running": 3, "difficulties": {
            "easy": {"template": OLD, "model": "gemini-test"}, "medium": claude, "hard": {"template": NEW, "model": "sonnet"},
        }, "review": claude});
        std::fs::write(self.history.file().with_file_name("helper-policy.json"), policy.to_string()).unwrap();
    }

    async fn start_helper(&self, difficulty: &str, name: &str) -> Result<String, String> {
        // A folder of the test, so that nothing notes a folder of this computer as trusted.
        let folder = self.endpoint.as_ref().unwrap().parent().unwrap();
        let start = crate::helpers::Action::Start {
            kind: None,
            difficulty: Some(difficulty.into()),
            name: Some(name.into()),
            task: TEXT.into(),
            cwd: Some(folder.to_str().unwrap().into()),
            review: false,
            diff: None,
            fingerprint: None,
            worktree: None,
            after: None,
            chain_review: None,
        };
        crate::helpers::fixture::act(&self.w, &self.old_key, start).await
    }

    async fn start_review(&self, name: &str) -> Result<String, String> {
        let checkout = self.endpoint.as_ref().unwrap().parent().unwrap();
        let start = crate::helpers::Action::Start {
            kind: None,
            difficulty: Some("easy".into()),
            name: Some(name.into()),
            task: "main".into(),
            cwd: Some(checkout.to_str().unwrap().into()),
            review: true,
            diff: Some("diff --git a/x b/x\n+one line\n".into()),
            fingerprint: Some("head=abc123".into()),
            worktree: None,
            after: None,
            chain_review: None,
        };
        crate::helpers::fixture::act(&self.w, &self.old_key, start).await
    }

    /// Core has listed no session and all templates, and is gone from now on. Counts the calls it still gets.
    async fn core_goes_away(&mut self) -> Arc<AtomicUsize> {
        watch_at(&self.w, &mut Seen::default(), later()).await;
        self.w.templates().await.unwrap();
        self.without_core()
    }

    fn transport(&self, key: &str) -> Option<Protocol> {
        structured::pinned(&self.history.db().unwrap(), key).unwrap()
    }

    fn review_folders(&self) -> usize {
        std::fs::read_dir(crate::helpers::cli::reviews_dir(self.history.file())).map(|all| all.count()).unwrap_or(0)
    }

    /// The holder takes the next start, but its answer is lost. With `gone` it answers nothing after that.
    async fn lose_the_next_start(&mut self, gone: bool) {
        let dir = self.endpoint.as_ref().unwrap().parent().unwrap().to_owned();
        let (front, back) = (dir.join("lossy.sock"), dir.join("h.sock"));
        let listener = bind_private_socket(&front).unwrap();
        let lost = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.tasks.push(tokio::spawn(async move {
            while let Ok((near, _)) = listener.accept().await {
                if gone && lost.load(Ordering::SeqCst) {
                    continue;
                }
                let (from_holder, mut to_holder) =
                    tokio::net::UnixStream::connect(&back).await.unwrap().into_split();
                let (from_workspace, mut to_workspace) = near.into_split();
                let lost = lost.clone();
                tokio::spawn(async move {
                    let mut requests = BufReader::new(from_workspace).lines();
                    let mut answers = BufReader::new(from_holder).lines();
                    while let Ok(Some(request)) = requests.next_line().await {
                        to_holder.write_all(format!("{request}\n").as_bytes()).await.unwrap();
                        let Ok(Some(answer)) = answers.next_line().await else { return };
                        if request.contains("session.spawn") && !lost.swap(true, Ordering::SeqCst) {
                            return;
                        }
                        let _ = to_workspace.write_all(format!("{answer}\n").as_bytes()).await;
                    }
                });
            }
        }));
        let holder = HolderBackend::new(front, 1, "ws-stale", Some(self.history.clone()));
        keep_running(&holder).await;
        set_holder_for_test(&self.history, holder);
    }

    /// The live sessions of a launch, as the holder itself lists them.
    async fn left_in_holder(&self, key: &str) -> Vec<Terminal> {
        let mut sessions = self.holder.as_ref().unwrap().list().await.unwrap();
        sessions.retain(|session| session.launch_key() == Some(key) && session.require_live().is_ok());
        sessions
    }

    /// The launch and the name of the chained review of `coder`, once it has one, and the state of the chain.
    fn chained(&self, coder: i64) -> (Option<i64>, Option<String>, String) {
        self.history.db().unwrap()
            .query_row(
                "SELECT review_launch,review_name,state FROM helper_review_chains WHERE source_launch=?1",
                [coder],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    }

    /// The launch key and the delivery state of a helper, and whether its session was recorded in the holder.
    fn helper_launch(&self, name: &str) -> (String, String, bool) {
        self.history.db().unwrap()
            .query_row(
                "SELECT j.launch_key,j.state,
                        EXISTS(SELECT 1 FROM session_launches s WHERE s.backend='holder' AND s.launch_key=j.launch_key)
                 FROM helpers h JOIN journal j ON j.id=h.launch WHERE h.name=?1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    }

    /// "Worker" wants to see each tool call of its helpers first.
    fn review_every_tool(&self) {
        self.history.db().unwrap()
            .execute(
                "INSERT INTO bot_agent_settings(bot,review_every_tool,auto_mode) VALUES(?1,1,0)
                 ON CONFLICT(bot) DO UPDATE SET review_every_tool=1,auto_mode=0",
                [&self.bot.id],
            )
            .unwrap();
        self.history.db().unwrap()
            .execute("UPDATE journal SET parent_bot_id=?1 WHERE launch_key=?2", params![self.bot.id, self.old_key])
            .unwrap();
    }

    /// Core's answer is kept, also over a restart, with its templates.
    fn assert_core_rests(&self) {
        crate::core_rest::restart(&self.history);
        assert!(crate::core_rest::of(&self.history).is_some());
        assert!(crate::core_rest::templates(&self.history).is_some());
    }
}

#[tokio::test]
async fn a_direct_helper_of_a_pinned_bot_starts_works_and_stops_without_core() {
    use crate::helpers::{Action, fixture::act};
    // The longest name a helper can have, next to the long id of its parent's holder session.
    let name = "a-name-of-twenty-chr";
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy();
    d.next_sessions_publish().await;
    watch_at(&d.w, &mut Seen::default(), later()).await;
    d.w.templates().await.unwrap();
    let calls = d.without_core();

    let started = d.start_helper("easy", name).await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, state, in_holder) = d.helper_launch(name);
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    let session = d.w.launched_session(&key).await.unwrap().unwrap();
    assert!(session.is_holder());
    assert_eq!(d.phases(), ["acknowledged"]);
    d.assert_core_rests();

    let sent = act(&d.w, &d.old_key, Action::Send { name: name.into(), text: "And the tests?".into() }).await.unwrap();
    assert!(sent.starts_with("Sent to"), "{sent}");
    assert_eq!(d.phases(), ["acknowledged", "acknowledged"]);
    crate::helpers::stop_answered(&d.w).await;
    let listed = act(&d.w, &d.old_key, Action::List).await.unwrap();
    assert!(listed.contains(name), "{listed}");
    assert_eq!(d.helpers().await.len(), 1);

    let stopped = act(&d.w, &d.old_key, Action::Stop { name: name.into() }).await.unwrap();
    assert!(stopped.starts_with("Stopped"), "{stopped}");
    assert!(d.w.launched_session(&key).await.unwrap().is_none());
    assert!(d.helpers().await.is_empty());
    assert!(d.old_runs().await, "its parent goes on");
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_direct_helper_that_does_not_get_its_task_is_ended_without_core() {
    let mut d = desk(Wrapper::Refuses, true).await;
    d.helper_policy();
    d.next_sessions_publish().await;
    watch_at(&d.w, &mut Seen::default(), later()).await;
    d.w.templates().await.unwrap();
    let calls = d.without_core();

    let refused = d.start_helper("easy", "sub").await.unwrap_err();
    assert!(refused.starts_with("The helper could not be started"), "{refused}");
    let (key, state, _) = d.helper_launch("sub");
    assert_eq!(state, "not_sent");
    assert!(d.w.launched_session(&key).await.unwrap().is_none(), "no session without a task is left");
    assert!(d.helpers().await.is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_failed_start_of_a_direct_helper_neither_falls_back_to_core_nor_makes_it_be_asked() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy();
    watch_at(&d.w, &mut Seen::default(), later()).await;
    d.w.templates().await.unwrap();
    let calls = d.without_core();
    // The parent is looked up twice. Then the holder is gone.
    d.relay_holder(&[false, false, true, true, true, true]);

    let failed = d.start_helper("easy", "sub").await.unwrap_err();
    assert!(failed.starts_with("The helper could not be started"), "{failed}");
    let (_, state, in_holder) = d.helper_launch("sub");
    assert_eq!((state.as_str(), in_holder), ("not_sent", false));
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_helper_without_a_structured_transport_still_starts_in_core() {
    let d = desk(Wrapper::Accepts, true).await;
    d.helper_policy();
    watch_at(&d.w, &mut Seen::default(), later()).await;
    d.w.templates().await.unwrap();
    assert!(crate::core_rest::of(&d.history).is_some());

    let started = d.start_helper("medium", "typed").await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, _, in_holder) = d.helper_launch("typed");
    assert!(!in_holder);
    assert!(crate::sessions::bound::holder_only_core(&d.history, &key).is_none(), "it is not pinned to the holder");
    {
        let terminals = d.terminals.lock().unwrap();
        assert_eq!(terminals.len(), 1);
        assert_eq!(terminals[0]["template"], NEW);
        assert_eq!(terminals[0]["labels"]["swarmhub.launch"], key.as_str());
    }
    assert!(d.phases().is_empty(), "its task is typed");
    assert!(crate::core_rest::of(&d.history).is_none(), "Core has a session now");
}

#[tokio::test]
async fn a_helper_of_another_provider_than_its_pinned_parent_runs_without_core() {
    use crate::helpers::{Action, fixture::act};
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy();
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;

    let started = d.start_helper("hard", "codex").await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, state, in_holder) = d.helper_launch("codex");
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    assert_eq!(d.transport(&d.old_key), Some(Protocol::Acp));
    assert_eq!(d.transport(&key), Some(Protocol::Codex), "it speaks its own transport, not its parent's");
    let session = d.w.launched_session(&key).await.unwrap().unwrap();
    assert!(session.is_holder());
    assert_eq!(session.template.as_deref(), Some(CODEX));
    d.assert_core_rests();

    let sent = act(&d.w, &d.old_key, Action::Send { name: "codex".into(), text: "And the tests?".into() }).await.unwrap();
    assert!(sent.starts_with("Sent to"), "{sent}");
    assert_eq!(d.phases(), ["acknowledged", "acknowledged"]);
    // Its frames come from the holder. There is no screen to ask Core for.
    let read = act(&d.w, &d.old_key, Action::Read { name: "codex".into(), lines: Some(10) }).await;
    assert!(read.is_ok(), "{read:?}");
    crate::helpers::stop_answered(&d.w).await;
    let stopped = act(&d.w, &d.old_key, Action::Stop { name: "codex".into() }).await.unwrap();
    assert!(stopped.starts_with("Stopped"), "{stopped}");
    assert!(d.left_in_holder(&key).await.is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn an_antigravity_helper_of_a_pinned_codex_bot_runs_without_core() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.history.db().unwrap()
        .execute(
            "UPDATE structured_launches SET turn_transport=?2 WHERE launch_key=?1",
            params![d.old_key, Protocol::Codex.name()],
        )
        .unwrap();
    d.helper_policy();
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;

    let started = d.start_helper("easy", "agy").await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, state, in_holder) = d.helper_launch("agy");
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    assert_eq!(d.transport(&key), Some(Protocol::Acp));
    assert_eq!(d.left_in_holder(&key).await.len(), 1);
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_codex_review_of_a_pinned_bot_starts_without_core() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy();
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;

    let started = d.start_review("review").await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, state, in_holder) = d.helper_launch("review");
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    assert_eq!(d.transport(&key), Some(Protocol::Codex));
    assert_eq!(d.phases(), ["acknowledged"], "the brief goes over the transport, once");
    // The launch keeps the marks that make its wrapper start read-only, in the folder with the masked diff.
    assert_eq!(
        crate::codex_agent::launch_role(d.history.file(), &key),
        crate::codex_agent::LaunchRole::ReviewHelper
    );
    assert_eq!(d.review_folders(), 1);
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_review_that_does_not_get_its_brief_is_ended_and_leaves_no_diff() {
    let mut d = desk(Wrapper::Refuses, true).await;
    d.helper_policy();
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;

    let refused = d.start_review("review").await.unwrap_err();
    assert!(refused.starts_with("The helper could not be started"), "{refused}");
    let (key, state, _) = d.helper_launch("review");
    assert_eq!(state, "not_sent");
    assert!(d.left_in_holder(&key).await.is_empty());
    assert_eq!(d.review_folders(), 0);
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_review_of_a_bot_that_may_fall_back_to_core_is_not_typed_there() {
    let mut d = desk(Wrapper::Accepts, false).await;
    d.helper_policy();
    d.next_sessions_publish().await;
    // The parent is looked up twice. Then the holder is gone.
    d.relay_holder(&[false, false, true]);

    let started = d.start_review("review").await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, state, in_holder) = d.helper_launch("review");
    assert_eq!((state.as_str(), in_holder), ("sent", false));
    assert_eq!(d.transport(&key), Some(Protocol::Codex));
    {
        let terminals = d.terminals.lock().unwrap();
        assert_eq!(terminals.len(), 1);
        assert_eq!(terminals[0]["labels"]["swarmhub.review-template"], CODEX);
    }
    assert!(d.sends.lock().unwrap().is_empty(), "its brief goes over the transport only");
    assert_eq!(d.phases(), ["acknowledged"]);
}

#[tokio::test]
async fn a_chained_review_of_a_pinned_bot_starts_without_core() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy();
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;
    let root = d.endpoint.as_ref().unwrap().parent().unwrap();
    let (coder, checkout) =
        crate::helpers::fixture::coder_to_review(&d.history, &d.bot.id, &d.old_key, OLD, root);

    let agents = d.w.agents().await.unwrap();
    crate::helpers::spawn_chained_reviews(&d.w, "core", &agents).await;
    // A chain that has its review is not started again.
    crate::helpers::spawn_chained_reviews(&d.w, "core", &agents).await;

    let (review, name, state) = d.chained(coder);
    assert_eq!(state, "running");
    assert!(review.is_some());
    let (key, state, in_holder) = d.helper_launch(&name.unwrap());
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    assert_eq!(d.transport(&key), Some(Protocol::Codex));
    assert_eq!(d.phases(), ["acknowledged"]);
    assert_eq!(
        crate::codex_agent::launch_role(d.history.file(), &key),
        crate::codex_agent::LaunchRole::ReviewHelper
    );
    assert!(checkout.join("change").is_file(), "the reviewed worktree stays");
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_chained_review_that_the_holder_cannot_start_is_reported_once_without_core() {
    use crate::bots::helper_followups::{check, pending};
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy();
    let calls = d.core_goes_away().await;
    let root = d.endpoint.as_ref().unwrap().parent().unwrap();
    let (coder, _) = crate::helpers::fixture::coder_to_review(&d.history, &d.bot.id, &d.old_key, OLD, root);
    d.without_holder();

    crate::helpers::spawn_chained_reviews(&d.w, "core", &[]).await;
    let (review, name, _) = d.chained(coder);
    assert!(review.is_some());
    let (_, state, in_holder) = d.helper_launch(&name.unwrap());
    assert_eq!((state.as_str(), in_holder), ("not_sent", false));
    assert!(d.terminals.lock().unwrap().is_empty());

    for _ in 0..2 {
        let left = pending(&d.history).unwrap();
        check(&d.history, "core", &[], left).unwrap();
    }
    let told: Vec<String> = d.history.db().unwrap()
        .prepare("SELECT text FROM bot_outbox WHERE bot=?1").unwrap()
        .query_map([&d.bot.id], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("Merge if PASS"), "{told:?}");
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_helper_whose_start_was_not_answered_is_found_in_the_holder_and_ended() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy();
    let calls = d.core_goes_away().await;
    d.lose_the_next_start(false).await;

    let failed = d.start_helper("hard", "sub").await.unwrap_err();
    assert!(failed.starts_with("The helper could not be started"), "{failed}");
    let (key, state, _) = d.helper_launch("sub");
    assert_eq!(state, "not_sent");
    assert!(d.left_in_holder(&key).await.is_empty(), "no session without a task is left");
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_helper_that_may_run_is_not_reported_as_not_started() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy();
    let calls = d.core_goes_away().await;
    d.lose_the_next_start(true).await;

    let failed = d.start_helper("hard", "sub").await.unwrap_err();
    assert_eq!(failed, "The session holder did not confirm the start.");
    let (key, state, _) = d.helper_launch("sub");
    assert_eq!(state, "unconfirmed", "the sweep still has to look for it");
    let left = d.left_in_holder(&key).await;
    assert_eq!(left.len(), 1, "it runs");
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
    d.holder.as_ref().unwrap().end_session(&left[0]).await.unwrap();
}

#[tokio::test]
async fn a_start_that_the_holder_did_not_answer_is_not_repeated_in_core() {
    let mut d = desk(Wrapper::Accepts, false).await;
    d.helper_policy();
    d.lose_the_next_start(false).await;

    d.start_helper("hard", "sub").await.unwrap_err();
    let (key, state, _) = d.helper_launch("sub");
    assert_eq!(state, "not_sent");
    assert!(d.terminals.lock().unwrap().is_empty(), "Core got no second session of the same launch");
    assert!(d.left_in_holder(&key).await.is_empty(), "canary orphan without a task is found and ended");
}

#[tokio::test]
async fn an_antigravity_review_of_a_pinned_bot_starts_without_core() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy_with_reviewer(AGY, AGY_REVIEWER);
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;

    let started = d.start_review("review").await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, state, in_holder) = d.helper_launch("review");
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    assert_eq!(d.transport(&key), Some(Protocol::Acp));
    assert_eq!(d.phases(), ["acknowledged"], "the brief goes over the transport, once");
    // The launch keeps the marks that make its wrapper start read-only, in the folder with the masked diff.
    assert_eq!(
        crate::codex_agent::launch_role(d.history.file(), &key),
        crate::codex_agent::LaunchRole::ReviewHelper
    );
    assert_eq!(d.review_folders(), 1);
    // The folder for its private home is there, and goes with the helper.
    let private = crate::helpers::tmp::path_for(d.history.file(), &key).unwrap();
    assert!(private.is_dir());
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn an_antigravity_helper_with_reviewed_tool_calls_runs_without_core() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy();
    d.review_every_tool();
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;

    let started = d.start_helper("easy", "asks").await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, state, in_holder) = d.helper_launch("asks");
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    assert_eq!(d.transport(&key), Some(Protocol::Acp));
    assert_eq!(d.left_in_holder(&key).await.len(), 1);
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn an_antigravity_review_that_does_not_get_its_brief_is_ended_and_leaves_nothing() {
    let mut d = desk(Wrapper::Refuses, true).await;
    d.helper_policy_with_reviewer(AGY, AGY_REVIEWER);
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;

    let refused = d.start_review("review").await.unwrap_err();
    assert!(refused.starts_with("The helper could not be started"), "{refused}");
    let (key, state, _) = d.helper_launch("review");
    assert_eq!(state, "not_sent");
    assert_eq!(d.transport(&key), Some(Protocol::Acp));
    assert!(d.left_in_holder(&key).await.is_empty());
    assert_eq!(d.review_folders(), 0);
    assert!(!crate::helpers::tmp::path_for(d.history.file(), &key).unwrap().exists(), "no copied login is left");
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn an_antigravity_review_whose_start_was_not_answered_is_ended_and_leaves_nothing() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy_with_reviewer(AGY, AGY_REVIEWER);
    let calls = d.core_goes_away().await;
    d.lose_the_next_start(false).await;

    let failed = d.start_review("review").await.unwrap_err();
    assert!(failed.starts_with("The helper could not be started"), "{failed}");
    let (key, state, _) = d.helper_launch("review");
    assert_eq!(state, "not_sent");
    assert!(d.left_in_holder(&key).await.is_empty(), "no session without a task is left");
    assert_eq!(d.review_folders(), 0);
    assert!(!crate::helpers::tmp::path_for(d.history.file(), &key).unwrap().exists(), "no copied login is left");
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_chained_antigravity_review_of_a_pinned_bot_starts_without_core() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.helper_policy_with_reviewer(AGY, "gemini-test");
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;
    let root = d.endpoint.as_ref().unwrap().parent().unwrap();
    let (coder, checkout) =
        crate::helpers::fixture::coder_to_review(&d.history, &d.bot.id, &d.old_key, CODEX, root);

    let agents = d.w.agents().await.unwrap();
    crate::helpers::spawn_chained_reviews(&d.w, "core", &agents).await;
    // A chain that has its review is not started again.
    crate::helpers::spawn_chained_reviews(&d.w, "core", &agents).await;

    let (review, name, state) = d.chained(coder);
    assert_eq!(state, "running");
    assert!(review.is_some());
    let (key, state, in_holder) = d.helper_launch(&name.unwrap());
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    assert_eq!(d.transport(&key), Some(Protocol::Acp));
    assert_eq!(d.phases(), ["acknowledged"]);
    assert_eq!(
        crate::codex_agent::launch_role(d.history.file(), &key),
        crate::codex_agent::LaunchRole::ReviewHelper
    );
    assert!(checkout.join("change").is_file(), "the reviewed worktree stays");
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_claude_helper_of_a_pinned_bot_starts_works_and_stops_without_core() {
    use crate::helpers::{Action, fixture::act};
    let mut d = desk(Wrapper::Accepts, true).await;
    d.claude_policy();
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;

    let started = d.start_helper("medium", "claude").await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, state, in_holder) = d.helper_launch("claude");
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    assert_eq!(d.transport(&key), Some(Protocol::Claude));
    let session = d.w.launched_session(&key).await.unwrap().unwrap();
    assert!(session.is_holder());
    assert_eq!(session.template.as_deref(), Some(CLAUDE));
    assert!(crate::helpers::tmp::path_for(d.history.file(), &key).unwrap().is_dir(), "it has a temporary folder of its own");

    let sent = act(&d.w, &d.old_key, Action::Send { name: "claude".into(), text: "And the tests?".into() }).await.unwrap();
    assert!(sent.starts_with("Sent to"), "{sent}");
    assert_eq!(d.phases(), ["acknowledged", "acknowledged"]);
    let stopped = act(&d.w, &d.old_key, Action::Stop { name: "claude".into() }).await.unwrap();
    assert!(stopped.starts_with("Stopped"), "{stopped}");
    assert!(d.left_in_holder(&key).await.is_empty());
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_claude_helper_with_a_custom_template_still_starts_in_core() {
    let d = desk(Wrapper::Accepts, true).await;
    d.claude_policy();
    watch_at(&d.w, &mut Seen::default(), later()).await;
    d.w.templates().await.unwrap();

    let started = d.start_helper("hard", "typed").await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, _, in_holder) = d.helper_launch("typed");
    assert!(!in_holder);
    assert_eq!(d.transport(&key), None);
    let terminals = d.terminals.lock().unwrap();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0]["template"], NEW);
}

#[tokio::test]
async fn a_claude_review_of_a_pinned_bot_starts_without_core() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.claude_policy();
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;

    let started = d.start_review("review").await.unwrap();
    assert!(started.starts_with("Started helper"), "{started}");
    let (key, state, in_holder) = d.helper_launch("review");
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    assert_eq!(d.transport(&key), Some(Protocol::Claude));
    assert_eq!(d.phases(), ["acknowledged"], "the brief goes over the transport, once");
    // The launch keeps the marks that make its wrapper start read-only, in the folder with the masked diff.
    assert_eq!(
        crate::codex_agent::launch_role(d.history.file(), &key),
        crate::codex_agent::LaunchRole::ReviewHelper
    );
    assert_eq!(d.review_folders(), 1);
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

#[tokio::test]
async fn a_chained_claude_review_of_a_pinned_bot_starts_without_core() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.claude_policy();
    d.next_sessions_publish().await;
    let calls = d.core_goes_away().await;
    let root = d.endpoint.as_ref().unwrap().parent().unwrap();
    let (coder, checkout) =
        crate::helpers::fixture::coder_to_review(&d.history, &d.bot.id, &d.old_key, CODEX, root);

    let agents = d.w.agents().await.unwrap();
    crate::helpers::spawn_chained_reviews(&d.w, "core", &agents).await;

    let (review, name, state) = d.chained(coder);
    assert_eq!(state, "running");
    assert!(review.is_some());
    let (key, state, in_holder) = d.helper_launch(&name.unwrap());
    assert_eq!((state.as_str(), in_holder), ("sent", true));
    assert_eq!(d.transport(&key), Some(Protocol::Claude));
    assert_eq!(d.phases(), ["acknowledged"]);
    assert_eq!(
        crate::codex_agent::launch_role(d.history.file(), &key),
        crate::codex_agent::LaunchRole::ReviewHelper
    );
    assert!(checkout.join("change").is_file(), "the reviewed worktree stays");
    assert!(d.terminals.lock().unwrap().is_empty());
    d.assert_core_rests();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "Core was called");
}

impl Desk {
    /// The program of the old session dies. The holder still lists the session, as exited.
    async fn old_program_dies(&self) {
        let pid = self.old.saved()["pid"].as_i64().unwrap() as i32;
        assert!(pid > 0, "expected positive pid, got {pid}");
        // SAFETY: this is the `sh` that this test started for the old session.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        for _ in 0..250 {
            if self.w.refresh_agent(&self.old).await.is_ok_and(|agent| agent.require_live().is_err()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the holder did not notice the exit");
    }

    /// The old session was started ahead of its first task, and its program did not come up in time.
    fn old_session_never_got_ready(&self) {
        let db = self.history.db().unwrap();
        db.execute(
            "INSERT INTO warm_launches(launch,started_ms,instructions,hints)
             SELECT id,?2,'','[]' FROM journal WHERE launch_key=?1",
            params![self.old_key, now()],
        )
        .unwrap();
        db.execute(
            "UPDATE structured_launches SET endpoint='',provider_session=NULL WHERE launch_key=?1",
            [&self.old_key],
        )
        .unwrap();
    }

    /// A message from the app to the bot, as `POST /api/bots/{id}/messages` keeps it.
    fn person_writes(&self) -> i64 {
        let body = serde_json::from_value(json!({"text": TEXT, "client_message_id": "message-1"})).unwrap();
        crate::bot_messages::admit(&self.history, &self.bot.id, body, &[]).unwrap()
    }

    fn queued(&self, task: i64) -> crate::history::PersonPending {
        self.history.db().unwrap()
            .query_row(
                "SELECT id,bot,core_id,address,created_ms,task,prompt FROM person_pending WHERE task=?1",
                [task],
                |r| Ok(crate::history::PersonPending {
                    id: r.get(0)?, bot: r.get(1)?, core_id: r.get(2)?, address: r.get(3)?,
                    created_ms: r.get(4)?, task: r.get(5)?, prompt: r.get(6)?,
                }),
            )
            .unwrap()
    }

    /// The states of the queue row and of the message, why it waits or failed, and the session it belongs to.
    fn message(&self, task: i64) -> (String, String, Option<String>, Option<String>) {
        self.history.db().unwrap()
            .query_row(
                "SELECT p.state,j.state,j.detail,j.address FROM person_pending p JOIN journal j ON j.id=p.task WHERE p.task=?1",
                [task],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    }

    /// A message that waits for the old session itself, as a send to that session queues it.
    fn queued_for_the_old_session(&self, bot: Option<&str>) -> i64 {
        let task: i64 = self.history.db().unwrap()
            .query_row(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES('core',?1,?2,?3,'task','pending',?4,?5) RETURNING id",
                params![self.old.address, self.old.created_ms, self.bot.agent_name, TEXT, now()],
                |r| r.get(0),
            )
            .unwrap();
        self.history.enqueue_person_pending_with_triage(bot, "core", &self.old, task, TEXT, false).unwrap();
        task
    }
}

/// The person wrote while the bot's session was starting. The program did not come up and the session ended.
#[tokio::test]
async fn a_message_for_a_session_that_ends_while_it_starts_goes_to_the_next_session() {
    let mut d = desk(Wrapper::Accepts, true).await;
    d.next_sessions_publish().await;
    d.old_session_never_got_ready();
    let task = d.person_writes();
    let item = d.queued(task);

    let delivery = deliver_person(&d.w, &item);
    let death = async {
        // The message is claimed and waits for the program when the session ends.
        while d.message(task).0 != "delivering" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        d.old_program_dies().await;
    };
    let (settled, ()) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(delivery, death) })
        .await
        .unwrap();
    assert!(!settled, "the message is not settled yet");
    let (queue, state, detail, address) = d.message(task);
    assert_eq!((queue.as_str(), state.as_str()), ("pending", "pending"), "it failed: {detail:?}");
    assert_eq!(address, None, "it belongs to no session");
    assert!(d.queued(task).prompt.contains(TEXT), "the text is kept");

    let before = d.launches();
    assert!(deliver_person(&d.w, &d.queued(task)).await);
    let (queue, state, _, address) = d.message(task);
    assert_eq!((queue.as_str(), state.as_str()), ("delivered", "sent"));
    assert_ne!(address.as_deref(), Some(d.old.address.as_str()));
    assert_eq!(d.launches(), before + 1, "one new session took it");
}

#[tokio::test]
async fn a_message_queued_for_an_ended_session_moves_to_its_bot_but_not_from_a_helper() {
    let d = desk(Wrapper::Accepts, true).await;
    let first = d.queued_for_the_old_session(Some(&d.bot.id));
    let second = d.queued_for_the_old_session(Some(&d.bot.id));
    let helper = d.queued_for_the_old_session(None);
    d.old_program_dies().await;

    assert!(!deliver_person(&d.w, &d.queued(first)).await);
    for task in [first, second] {
        let (queue, state, _, address) = d.message(task);
        assert_eq!((queue.as_str(), state.as_str(), address), ("pending", "pending", None));
        let item = d.queued(task);
        assert_eq!((item.address.as_str(), item.created_ms, item.prompt.as_str()), ("", 0, TEXT));
        assert!(person_message::Request::load(&d.w, task).unwrap().is_some(), "it is a message to the bot now");
    }

    assert!(deliver_person(&d.w, &d.queued(helper)).await);
    let (queue, state, detail, _) = d.message(helper);
    assert_eq!((queue.as_str(), state.as_str()), ("failed", "not_sent"));
    assert_eq!(detail.as_deref(), Some("The agent ended before the queued message could be sent."));
}

#[tokio::test]
async fn only_a_send_that_typed_nothing_into_an_ended_session_is_repeated() {
    use crate::core::{Failure, NOT_RUNNING};
    let d = desk(Wrapper::Accepts, true).await;
    let refused = Failure::Input("The provider is busy or the intended turn ended.");
    assert!(!ended_unsent(&d.w, &d.old, &refused).await, "the session runs");
    assert!(ended_unsent(&d.w, &d.old, &Failure::Input(NOT_RUNNING)).await);
    d.old_program_dies().await;
    assert!(ended_unsent(&d.w, &d.old, &refused).await);
    assert!(!ended_unsent(&d.w, &d.old, &Failure::Uncertain).await, "it may have been typed");
}

impl Desk {
    /// The next sessions start, but their program ends before it can take a message.
    async fn next_programs_do_not_come_up(&mut self) {
        keep_running(self.holder.as_ref().unwrap()).await;
        let history = self.history.clone();
        self.tasks.push(tokio::spawn(async move {
            loop {
                let _ = history.db().unwrap().execute(
                    "UPDATE structured_launches SET error_kind='start_failed' WHERE endpoint IS NULL AND error_kind IS NULL",
                    [],
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }));
    }

    fn counted_starts(&self) -> i64 {
        self.history.db().unwrap()
            .query_row("SELECT coalesce(sum(CAST(value AS INTEGER)),0) FROM bot_state WHERE key LIKE 'person_starts:%'", [], |r| r.get(0))
            .unwrap()
    }
}

// Helpers started by kind of task (`helper start --kind`), through a real start.

impl Desk {
    /// A desk whose helpers start in Core or in the holder, with the owner's built-in order turned on when `on`.
    async fn with_kinds(on: bool) -> Desk {
        let mut d = desk(Wrapper::Accepts, true).await;
        d.helper_policy();
        d.next_sessions_publish().await;
        watch_at(&d.w, &mut Seen::default(), later()).await;
        d.w.templates().await.unwrap();
        if on {
            let (status, saved) = d.save_matrix(json!({"rev": 1, "enabled": true})).await;
            assert_eq!((status, &saved["matrix"]["rev"]), (200, &json!(2)), "{saved}");
        }
        d
    }

    /// The owner saves the built-in order with `change` on top.
    async fn save_matrix(&self, change: Value) -> (u16, Value) {
        let matrix = crate::helpers::Matrix::built_in().merged(&change.to_string()).unwrap();
        crate::helpers::fixture::save_matrix(&self.w, &serde_json::to_value(matrix).unwrap()).await
    }

    /// Starts a helper with `fields` on top of what the oldest client sends.
    async fn start_with(&self, fields: Value) -> Result<String, String> {
        let folder = self.endpoint.as_ref().unwrap().parent().unwrap();
        let mut start = json!({"do": "start", "name": null, "task": TEXT, "cwd": folder.to_str().unwrap()});
        start.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        crate::helpers::fixture::act(&self.w, &self.old_key, serde_json::from_value(start).unwrap()).await
    }

    /// The program of `provider` has used `week` percent of its week, which ends in two days.
    fn reading(&self, provider: &str, week: i64) {
        let at = now();
        let reading = json!({"provider": provider, "updated_ms": at,
            "primary": {"used_percent": 0, "window_mins": 300, "resets_at": at / 1000 + 3_600},
            "secondary": {"used_percent": week, "window_mins": 10_080, "resets_at": at / 1000 + 172_800}});
        self.history.db().unwrap()
            .execute("INSERT INTO codex_quota(core_id,account_id,reading) VALUES('core',?1,?2)",
                params![format!("{provider}:"), reading.to_string()])
            .unwrap();
    }

    /// The saved route of a helper, with what it runs on.
    fn route(&self, name: &str) -> Value {
        let row: String = self.history.db().unwrap()
            .query_row(
                "SELECT json_object('template',h.template,'model',h.model,'difficulty',h.difficulty,'source',r.source,
                        'kind',r.kind,'effort',r.effort,'rev',r.config_rev,'rank',r.choice_rank,'skipped',json(r.skipped),
                        'would_pick',r.would_pick,'week',r.pool_week,'finish',r.finish)
                 FROM helpers h JOIN helper_routes r ON r.launch=h.launch WHERE h.name=?1",
                [name],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&row).unwrap()
    }

    fn saved_helpers(&self) -> (i64, i64) {
        self.history.db().unwrap()
            .query_row("SELECT (SELECT count(*) FROM helpers),(SELECT count(*) FROM helper_routes)", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    }
}

#[tokio::test]
async fn a_program_that_never_comes_up_is_started_three_times_for_a_message_which_then_fails() {
    use person_message::{GAVE_UP, MAX_STARTS};
    let mut d = desk(Wrapper::Accepts, true).await;
    d.next_programs_do_not_come_up().await;
    d.w.end_agent(&d.old).await.unwrap();
    let task = d.person_writes();
    let before = d.launches();

    for start in 1..=MAX_STARTS {
        assert!(!deliver_person(&d.w, &d.queued(task)).await, "start {start}");
        let (queue, state, detail, _) = d.message(task);
        assert_eq!((queue.as_str(), state.as_str()), ("pending", "pending"), "start {start}: {detail:?}");
        assert!(detail.unwrap().contains(crate::agent::claude_stream::NOT_STARTED));
        assert_eq!((d.launches(), d.counted_starts()), (before + start, start));
        crate::bots::write(&d.history, rules::give_up).unwrap();
        assert_eq!(d.counted_starts(), start, "the count stays while the message waits");
    }

    assert!(deliver_person(&d.w, &d.queued(task)).await, "the message is settled");
    let (queue, state, detail, _) = d.message(task);
    assert_eq!((queue.as_str(), state.as_str()), ("failed", "not_sent"));
    assert_eq!(detail.as_deref(), Some(GAVE_UP));
    assert!(GAVE_UP.contains(&format!("{MAX_STARTS} times")));
    assert_eq!(d.launches(), before + MAX_STARTS, "nothing was started after the last attempt");
    crate::bots::write(&d.history, rules::give_up).unwrap();
    assert_eq!(d.counted_starts(), 0);
}

#[tokio::test]
async fn a_message_is_not_given_up_while_no_session_can_be_started_at_all() {
    let d = desk(Wrapper::Accepts, true).await;
    d.w.end_agent(&d.old).await.unwrap();
    d.without_holder();
    let task = d.person_writes();
    for _ in 0..person_message::MAX_STARTS + 2 {
        assert!(!deliver_person(&d.w, &d.queued(task)).await);
        let (queue, state, _, _) = d.message(task);
        assert_eq!((queue.as_str(), state.as_str()), ("pending", "pending"));
    }
    assert_eq!(d.counted_starts(), 0);
}

#[tokio::test]
async fn a_kind_without_a_difficulty_gets_its_own_time_limit() {
    let d = Desk::with_kinds(true).await;
    let started = d.start_with(json!({"kind": "vision_video_3d", "name": "video"})).await.unwrap();
    assert!(started.contains("video (vision_video_3d, hard: swarmhub-claude, model opus; 1st choice)"), "{started}");
    let route = d.route("video");
    assert_eq!((&route["difficulty"], &route["effort"], &route["finish"]), (&json!("hard"), &json!("xhigh"), &Value::Null));
    // The policy sets no limit of its own for hard tasks, so it is 7,200 seconds.
    let (key, ..) = d.helper_launch("video");
    let asked = |seconds_ago: i64| {
        d.history.db().unwrap()
            .execute("UPDATE journal SET at_ms=?2 WHERE launch_key=?1", params![key, now() - seconds_ago * 1000])
            .unwrap();
    };
    asked(7_000);
    crate::helpers::stop_answered(&d.w).await;
    assert_eq!(d.route("video")["finish"], Value::Null, "an easy or medium helper would have been stopped");
    asked(7_260);
    crate::helpers::stop_answered(&d.w).await;
    assert_eq!(d.route("video")["finish"], "timeout");
}

#[tokio::test]
async fn a_started_helper_has_its_route_and_its_ending_saved() {
    let d = Desk::with_kinds(true).await;
    d.reading("Claude", 86);
    d.reading("Antigravity Gemini", 86);
    d.reading("Antigravity Claude and GPT", 10);
    let started = d.start_with(json!({"kind": "coding", "name": "coder"})).await.unwrap();
    assert!(
        started.contains("coder (coding, medium: swarmhub-antigravity, model claude-sonnet-5-5-medium; choice 3, neon-high is near its limit, neon-medium is near its limit)"),
        "{started}"
    );
    assert_eq!(d.route("coder"), json!({
        "template": OLD, "model": "claude-sonnet-5-5-medium", "difficulty": "medium", "source": "kind", "kind": "coding",
        "effort": null, "rev": 2, "rank": 3,
        "skipped": [{"model": "neon-high", "why": "near"}, {"model": "neon-medium", "why": "near"}],
        "would_pick": null, "week": 10, "finish": null,
    }));
    // The same reading leaves 3D and video on Opus.
    d.start_with(json!({"kind": "vision_video_3d", "name": "video"})).await.unwrap();
    assert_eq!((&d.route("video")["model"], &d.route("video")["rank"]), (&json!("opus"), &json!(1)));
    assert_eq!(d.saved_helpers(), (2, 2));

    let (key, ..) = d.helper_launch("coder");
    crate::history::publish_reply(d.history.file(), &key, "Antigravity", "Done", Some("a")).unwrap();
    crate::helpers::stop_answered(&d.w).await;
    assert_eq!((&d.route("coder")["finish"], &d.route("video")["finish"]), (&json!("answered"), &Value::Null));
}

#[tokio::test]
async fn of_equal_models_the_one_with_more_quota_left_at_the_reset_starts_and_the_reason_is_saved() {
    let quota = |d: &Desk, name: &str| -> (Option<f64>, Option<String>) {
        d.history.db().unwrap()
            .query_row("SELECT r.pool_projected,r.pick_reason FROM helpers h JOIN helper_routes r ON r.launch=h.launch WHERE h.name=?1",
                [name], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    };
    let equal_coding = json!([{"model": "opus", "tier": 1}, {"model": "neon-high", "tier": 1}]);
    let reason = "choice 2, opus is as good but on course to use 56% of its quota by the reset, against 14%";
    // Five of the seven days are gone.
    let d = Desk::with_kinds(false).await;
    let (status, _) = d.save_matrix(json!({"rev": 1, "enabled": true, "kinds": {"coding": {"order": equal_coding.clone()}}})).await;
    assert_eq!(status, 200);
    d.reading("Claude", 40);
    d.reading("Antigravity Gemini", 10);
    let started = d.start_with(json!({"kind": "coding", "name": "coder"})).await.unwrap();
    assert!(started.contains(&format!("model gemini-4-neon-high; {reason})")), "{started}");
    let route = d.route("coder");
    assert_eq!((&route["rank"], &route["skipped"]), (&json!(2), &json!([{"model": "opus", "why": "busier", "projected_pct": 56.0}])));
    assert_eq!(quota(&d, "coder"), (Some(14.0), Some(reason.to_owned())));
    drop(d);

    // In the trial the difficulty's model starts, and the reason is that of the model the kind would have got.
    let d = Desk::with_kinds(false).await;
    let (status, _) = d.save_matrix(json!({"rev": 1, "enabled": false, "kinds": {"coding": {"order": equal_coding}}})).await;
    assert_eq!(status, 200);
    d.reading("Claude", 40);
    d.reading("Antigravity Gemini", 10);
    d.start_with(json!({"kind": "coding", "name": "trial"})).await.unwrap();
    let route = d.route("trial");
    assert_eq!((&route["model"], &route["would_pick"], &route["skipped"]), (&json!("sonnet"), &json!("neon-high"), &Value::Null));
    assert_eq!(quota(&d, "trial"), (Some(56.0), Some(reason.to_owned())));
}

#[tokio::test]
async fn no_helper_is_saved_when_every_model_of_the_kind_is_out_of_quota() {
    let d = Desk::with_kinds(true).await;
    d.reading("Claude", 100);
    d.reading("Antigravity Gemini", 100);
    d.reading("Antigravity Claude and GPT", 100);
    let refused = d.start_with(json!({"kind": "coding", "name": "coder"})).await.unwrap_err();
    assert!(refused.contains("No flat-rate model for coding has quota left. Next reset: 2"), "{refused}");
    assert_eq!(d.saved_helpers(), (0, 0));
    assert!(d.terminals.lock().unwrap().is_empty() && d.helpers().await.is_empty());
}

#[tokio::test]
async fn a_bots_own_helper_model_wins_over_the_kind() {
    use crate::helpers::{Action, fixture::act};
    let d = Desk::with_kinds(true).await;
    {
        let db = d.history.db().unwrap();
        db.execute("INSERT INTO bot_agent_settings(bot,helper_template,helper_model) VALUES(?1,?2,'sonnet')", params![d.bot.id, NEW]).unwrap();
        db.execute("UPDATE journal SET parent_bot_id=?1 WHERE launch_key=?2", params![d.bot.id, d.old_key]).unwrap();
    }
    d.start_with(json!({"kind": "coding", "name": "pinned"})).await.unwrap();
    let route = d.route("pinned");
    assert_eq!((&route["template"], &route["model"]), (&json!(NEW), &json!("sonnet")));
    assert_eq!((&route["source"], &route["kind"], &route["rank"]), (&json!("bot_pin"), &json!("coding"), &Value::Null));
    let listed = act(&d.w, &d.old_key, Action::List).await.unwrap();
    assert!(listed.contains("pinned · coding, medium · sonnet"), "{listed}");
}

#[tokio::test]
async fn a_start_by_difficulty_alone_picks_the_same_tier_as_before() {
    for on in [false, true] {
        let d = Desk::with_kinds(on).await;
        // What the CLI sends for `--difficulty medium`, and MCP for a call that names neither.
        for (name, fields) in [("cli", json!({"difficulty": "medium"})), ("mcp", json!({}))] {
            let mut fields = fields;
            fields["name"] = json!(name);
            let started = d.start_with(fields).await.unwrap();
            assert!(started.contains(&format!("{name} (medium: swarmhub-claude, model sonnet)")), "{started}");
            let route = d.route(name);
            assert_eq!((&route["source"], &route["kind"], &route["rank"]), (&json!("difficulty"), &Value::Null, &Value::Null));
        }
        if !on {
            // In the trial a kind is only recorded, with the model it would have got.
            d.start_with(json!({"kind": "vision_video_3d", "name": "trial"})).await.unwrap();
            let route = d.route("trial");
            assert_eq!((&route["model"], &route["difficulty"], &route["source"]), (&json!("sonnet"), &json!("medium"), &json!("difficulty")));
            assert_eq!((&route["kind"], &route["would_pick"]), (&json!("vision_video_3d"), &json!("opus")));
        }
    }
}

#[tokio::test]
async fn a_rollback_to_core_ends_the_idle_holder_session_with_a_note_and_leaves_a_working_one() {
    let d = desk(Wrapper::Refuses, false).await;
    let look = async || {
        let mut agents = d.w.agents().await.unwrap();
        structured::reconcile_terminals(&d.history, &mut agents);
        retired_gemini(&d.w, "core", &agents).await;
    };
    let busy = |logical: Option<&str>| {
        d.history.db().unwrap().execute("UPDATE structured_launches SET active_logical=?1", [logical]).unwrap();
    };
    d.old_session_replied("The sample build is green.");
    look().await;
    assert!(d.old_runs().await, "the bot still uses the holder");

    set_bot_session_backend(&d.history.db().unwrap(), &d.bot.id, SessionBackendKind::Core, false).unwrap();
    busy(Some("task:1"));
    look().await;
    assert!(d.old_runs().await, "a working turn is never ended");
    assert!(d.notes().is_empty());

    busy(None);
    look().await;
    assert!(!d.old_runs().await);
    let notes = d.notes();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("The sample build is green."), "the next session reads the recent exchanges");
}

#[tokio::test]
async fn the_next_message_after_a_rollback_starts_a_session_in_core() {
    let d = desk(Wrapper::Refuses, false).await;
    d.old_session_replied("The sample build is green.");
    set_bot_session_backend(&d.history.db().unwrap(), &d.bot.id, SessionBackendKind::Core, false).unwrap();
    d.change_program();
    let agent = resolve_bot_agent_for_person(&d.w, "core", &d.bot.id).await.unwrap().unwrap();
    assert_eq!((agent.template.as_deref(), agent.is_holder()), (Some(NEW), false));
    assert!(!d.old_runs().await);
    assert_eq!(d.terminals.lock().unwrap().len(), 1);
    assert_eq!(d.notes().len(), 1, "the new session reads the recent exchanges");
}

#[tokio::test]
async fn a_bot_that_may_fall_back_keeps_its_core_session_and_a_pinned_one_leaves_it() {
    let d = desk(Wrapper::Refuses, false).await;
    let core: Terminal = serde_json::from_value(json!({
        "address": "t9", "created_ms": 1, "state": "live", "name": "worker", "template": OLD,
    })).unwrap();
    for (backend, strict, leaves_holder, leaves_core) in [
        (SessionBackendKind::Core, false, true, false),
        (SessionBackendKind::Holder, false, false, false),
        (SessionBackendKind::Holder, true, false, true),
    ] {
        let db = d.history.db().unwrap();
        set_bot_session_backend(&db, &d.bot.id, backend, strict).unwrap();
        assert_eq!(left_backend(&db, &d.bot, &d.old), leaves_holder);
        assert_eq!(left_backend(&db, &d.bot, &core), leaves_core);
    }
}

#[tokio::test]
async fn the_workspace_refuses_a_review_with_a_kind_and_an_unknown_kind() {
    let d = Desk::with_kinds(true).await;
    let review = d.start_with(json!({
        "review": true, "kind": "coding", "task": "main", "diff": "diff --git a/x b/x\n+one line\n", "fingerprint": "head=abc123",
    })).await.unwrap_err();
    assert!(review.contains("leave out --kind"), "{review}");
    let unknown = d.start_with(json!({"kind": "painting", "difficulty": "easy"})).await.unwrap_err();
    assert!(crate::helpers::Kind::ALL.iter().all(|kind| unknown.contains(kind.name())), "{unknown}");
    assert_eq!(d.saved_helpers(), (0, 0));
}

#[tokio::test]
async fn a_stale_save_gets_409_and_only_the_main_bot_may_change_part_of_the_matrix() {
    use crate::helpers::{Action, fixture::act};
    let d = Desk::with_kinds(true).await;
    // The app still has revision 1.
    let (status, answer) = d.save_matrix(json!({"rev": 1, "enabled": false})).await;
    assert_eq!(status, 409, "{answer}");
    let (status, answer) = d.save_matrix(json!({"rev": 2, "models": {"opus": {"model": "gemini-4-carbon-low"}}})).await;
    assert!(status == 400 && answer["error"].as_str().unwrap().contains("may not run on"), "{status} {answer}");

    let change = |change: Value| Action::Matrix { change: Some(change.to_string()) };
    let order = json!({"rev": 2, "kinds": {"coding": {"order": ["neon-high", "opus"]}}});
    let refused = act(&d.w, &d.old_key, change(order.clone())).await.unwrap_err();
    assert!(refused.contains("Only the main bot"), "{refused}");

    // The main bot's session runs in Core.
    d.terminals.lock().unwrap().push(json!({
        "address": "t1", "created_ms": 42, "name": "chief", "state": "live", "template": OLD, "turn": 1,
        "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": d.chief_key},
        "status": {"state": "idle", "app": "antigravity", "msg": ""}, "test_screen": BOX,
    }));
    watch_at(&d.w, &mut Seen::default(), later()).await;
    for beyond in [json!({"rev": 2, "models": {"astra": {"enabled": true}}}), json!({"rev": 2, "review": {"allow_same_provider": true}})] {
        assert!(act(&d.w, &d.chief_key, change(beyond)).await.unwrap_err().contains("person"));
    }
    let saved: Value = serde_json::from_str(&act(&d.w, &d.chief_key, change(order)).await.unwrap()).unwrap();
    assert_eq!((&saved["matrix"]["rev"], &saved["matrix"]["kinds"]["coding"]["order"][0]), (&json!(3), &json!("neon-high")));
}

#[tokio::test]
async fn a_session_ended_in_the_middle_of_a_turn_does_not_stay_busy() {
    let hold = |d: &Desk| {
        d.history.db().unwrap()
            .execute("UPDATE structured_launches SET active_logical='task:1',endpoint='/nonexistent/turn'", []).unwrap();
    };
    let held = |d: &Desk| -> bool {
        d.history.db().unwrap()
            .query_row("SELECT active_logical IS NOT NULL FROM structured_launches", [], |r| r.get(0)).unwrap()
    };
    let d = desk(Wrapper::Refuses, false).await;
    hold(&d);
    d.w.end_agent(&d.old).await.unwrap();
    assert!(!held(&d));

    // The holder ended it, but nobody got the answer. No list shows it any more.
    let d = desk(Wrapper::Refuses, false).await;
    hold(&d);
    d.holder.as_ref().unwrap().end_session(&d.old).await.unwrap();
    assert!(held(&d));
    watch_at(&d.w, &mut Seen::default(), later()).await;
    assert!(!held(&d));
}
