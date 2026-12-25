use super::*;
use crate::{bots::testing, history::History, live_reply::Drafts, steer_turn_tests::test_workspace};
use serde_json::{Value, json};

const KEY: &str = "00112233445566778899aabbccddeeff";
const PERSON: Turn = Turn { task: 1, by_person: true, answered: false };

fn list(intro: &str, steps: &[&str]) -> Change {
    Change {
        intro: Some(intro.into()),
        steps: Some(steps.iter().map(|step| (*step).to_owned()).collect()),
        ..Change::default()
    }
}

fn done(steps: &[usize]) -> Change {
    Change { done: steps.to_vec(), ..Change::default() }
}

fn states(steps: &[TodoStep]) -> Vec<&str> {
    steps.iter().map(|step| step.status.as_str()).collect()
}

fn shown(plans: &Plans) -> Vec<TodoStep> {
    plans.steps(KEY)
}

/// A row of the session `t1` that `testing::session` made. Returns its id.
fn row(history: &History, kind: &str, reply_for: Option<&str>, origin: Option<&str>, text: &str) -> i64 {
    let state = if kind == "reply" { "received" } else { "sent" };
    history
        .db()
        .unwrap()
        .query_row(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,reply_for,task_origin)
             VALUES('core','t1',42,'agent',?1,?2,?3,?4,?5,?6) RETURNING id",
            params![kind, state, text, history::now(), reply_for, origin],
            |row| row.get(0),
        )
        .unwrap()
}

fn answer(history: &History, key: &str) -> i64 {
    let reply = row(history, "reply", Some(key), None, "Here is the result.");
    history.db().unwrap().execute("DELETE FROM session_active_task WHERE launch_key=?1", [key]).unwrap();
    reply
}

fn helper(history: &History, parent: &str, name: &str, key: &str) -> i64 {
    let db = history.db().unwrap();
    let launch: i64 = db
        .query_row(
            "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(?1,'core',?2,7,?2,'task','sent','A part of the work.',1) RETURNING id",
            params![key, name],
            |row| row.get(0),
        )
        .unwrap();
    db.execute(
        "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(?1,?2,?3,'easy','fixture','m')",
        params![launch, parent, name],
    )
    .unwrap();
    launch
}

/// The row as the history route sends it.
fn sent(history: &History, id: i64) -> Value {
    let page = serde_json::to_value(history.page("core", "t1", 42, None).unwrap()).unwrap();
    page["items"].as_array().unwrap().iter().find(|item| item["id"] == id).cloned().unwrap()
}

fn workspace() -> (tempfile::TempDir, Workspace, String) {
    let (dir, history) = testing::journal(&["Atlas"]);
    let key = testing::session(&history, "Atlas", "t1");
    let w = test_workspace(dir.path().join("core.sock"), history);
    (dir, w, key)
}

#[test]
fn one_call_sets_the_list_and_one_call_moves_it_on() {
    let mut plans = Plans::default();
    let plan = list("You get a price table.", &["Read the offers", "Compare prices", "Write the table"]);
    assert_eq!(plans.change(KEY, PERSON, &plan, 10).unwrap(), "Step 1 of 3 is current.");
    assert_eq!(states(&shown(&plans)), ["in_progress", "pending", "pending"]);
    assert_eq!(plans.change(KEY, PERSON, &done(&[1]), 11).unwrap(), "Step 2 of 3 is current.");
    assert_eq!(states(&shown(&plans)), ["done", "in_progress", "pending"]);
    let failed = Change { failed: vec![2], skipped: vec![3], ..Change::default() };
    assert_eq!(plans.change(KEY, PERSON, &failed, 12).unwrap(), "No open step is left of 3.");
    assert_eq!(states(&shown(&plans)), ["done", "failed", "skipped"]);
    // Work that starts again on a step.
    plans.change(KEY, PERSON, &Change { current: Some(2), ..Change::default() }, 13).unwrap();
    assert_eq!(states(&shown(&plans)), ["done", "in_progress", "skipped"]);
}

#[test]
fn a_wrong_call_changes_nothing_and_says_why() {
    let mut plans = Plans::default();
    assert_eq!(plans.change(KEY, PERSON, &done(&[1]), 1).unwrap_err(), NO_LIST);
    for (change, why) in [
        (list("Plan", &["one", "two"]), "3 to 8"),
        (list("Plan", &["1", "2", "3", "4", "5", "6", "7", "8", "9"]), "3 to 8"),
        (Change { intro: None, ..list("", &["one", "two", "three"]) }, "intro"),
        (list("Plan", &["one", " ", "three"]), "empty"),
        (list("Plan", &["one", &"x".repeat(101), "three"]), "longer"),
        (list("Plan", &["one", &format!("Use ghp_{}", "a1B2".repeat(9)), "three"]), "contains a"),
    ] {
        let error = plans.change(KEY, PERSON, &change, 1).unwrap_err();
        assert!(error.contains(why), "{error}");
    }
    assert!(plans.view(KEY).is_none());
    plans.change(KEY, PERSON, &list("Plan", &["one", "two", "three"]), 1).unwrap();
    assert!(plans.change(KEY, PERSON, &done(&[1, 4]), 2).unwrap_err().contains("no step 4"));
    assert_eq!(states(&shown(&plans)), ["in_progress", "pending", "pending"]);
}

#[test]
fn a_changed_plan_keeps_what_is_finished() {
    let mut plans = Plans::default();
    plans.change(KEY, PERSON, &list("Plan", &["one", "two", "three"]), 1).unwrap();
    plans.change(KEY, PERSON, &done(&[1]), 2).unwrap();
    let changed = Change { intro: None, ..list("", &["one", "two and a half", "three", "four"]) };
    plans.change(KEY, PERSON, &changed, 3).unwrap();
    assert_eq!(states(&shown(&plans)), ["done", "in_progress", "pending", "pending"]);
    assert_eq!(plans.view(KEY).unwrap().intro.as_deref(), Some("Plan"));
}

#[test]
fn a_new_task_starts_a_new_list_and_a_helpers_result_goes_on_with_the_old_one() {
    let mut plans = Plans::default();
    plans.change(KEY, PERSON, &list("Plan", &["one", "two", "three"]), 1).unwrap();
    plans.take_unsaved();

    let result = Turn { task: 5, by_person: false, answered: false };
    plans.change(KEY, result, &done(&[1]), 2).unwrap();
    assert_eq!(plans.open_plan(KEY).unwrap().task, 1);

    let next = Turn { task: 9, by_person: true, answered: false };
    // The person asks how it goes: the open list can still be marked.
    plans.change(KEY, next, &done(&[2]), 3).unwrap();
    assert_eq!(plans.open_plan(KEY).unwrap().task, 1);
    plans.change(KEY, next, &list("Other", &["four", "five", "six"]), 4).unwrap();
    assert_eq!(plans.open_plan(KEY).unwrap().task, 9);
    let unsaved = plans.take_unsaved();
    assert_eq!(unsaved.len(), 2);
    assert_eq!((unsaved[0].plan.task, unsaved[0].plan.open, unsaved[0].before), (1, false, Some(9)));
    assert_eq!(states(&unsaved[0].plan.view().steps), ["done", "done", "unfinished"]);

    // A finished list is never written over by a later turn that nobody asked for.
    plans.close(KEY, 5);
    let checkin = Turn { task: 12, by_person: false, answered: false };
    plans.change(KEY, checkin, &list("Check", &["seven", "eight", "nine"]), 6).unwrap();
    assert_eq!(plans.open_plan(KEY).unwrap().task, 12);
}

#[test]
fn an_ended_list_never_turns_open_steps_into_done_ones() {
    let body = Body {
        intro: None,
        steps: ["done", "failed", "skipped", "in_progress", "pending"]
            .map(|status| TodoStep { title: status.into(), status: status.into() })
            .into(),
        ..Body::default()
    };
    let view = body.ended();
    assert_eq!(states(&view.steps), ["done", "failed", "skipped", "unfinished", "unfinished"]);
    assert_eq!(view.state, "ended");
}

#[test]
fn an_ais_own_checklist_does_not_replace_the_list_of_the_tool() {
    let mut plans = Plans::default();
    let native = |title: &str| vec![TodoStep { title: title.into(), status: "in_progress".into() }];
    assert!(plans.native(KEY, PERSON, native("cargo test"), 1));
    plans.change(KEY, PERSON, &list("Plan", &["one", "two", "three"]), 2).unwrap();
    assert!(!plans.native(KEY, PERSON, native("cargo build"), 3));
    assert!(!plans.close_native(KEY, 3));
    assert_eq!(shown(&plans)[0].title, "one");

    // An AI's own file, read again after the turn, does not bring the list back.
    let next = Turn { task: 2, by_person: true, answered: false };
    assert!(plans.polled(KEY, next, native("cargo test"), 4));
    plans.close(KEY, 5);
    assert!(!plans.polled(KEY, next, native("cargo test"), 6));
    assert!(!plans.polled(KEY, Turn { answered: true, ..next }, native("cargo fmt"), 7));
    assert!(plans.view(KEY).is_none());
}

#[test]
fn reads_claudes_task_list_one_change_at_a_time() {
    let mut plans = Plans::default();
    let create = |title: &str, id: Option<&str>| NativeTask::read("TaskCreate", &json!({"subject": title, "description": "x"}), id).unwrap();
    let update = |id: &str, status: &str| NativeTask::read("TaskUpdate", &json!({"taskId": id, "status": status}), None).unwrap();
    assert!(NativeTask::read("Bash", &json!({"subject": "x"}), None).is_none());
    plans.native_task(KEY, PERSON, &create("Read", Some("4")), 1);
    plans.native_task(KEY, PERSON, &create("Write", None), 2);
    plans.native_task(KEY, PERSON, &create("Send", Some("6")), 3);
    plans.native_task(KEY, PERSON, &update("4", "completed"), 4);
    plans.native_task(KEY, PERSON, &update("5", "in_progress"), 5);
    assert_eq!(states(&shown(&plans)), ["done", "in_progress", "pending"]);
    plans.native_task(KEY, PERSON, &update("6", "deleted"), 6);
    assert_eq!(shown(&plans).len(), 2);
    assert!(!plans.native_task(KEY, PERSON, &update("99", "completed"), 7));
}

#[tokio::test]
async fn only_the_bot_itself_shows_steps_and_the_call_writes_nothing() {
    let (_dir, w, key) = workspace();
    let plan = list("You get a report.", &["Collect", "Compare", "Write"]);
    let before = w.history.signature().unwrap();
    assert_eq!(command(&w, &key, &plan).unwrap(), "Step 1 of 3 is current.");
    assert_eq!(w.history.signature().unwrap(), before);
    assert_eq!(w.drafts.all_steps().len(), 1);

    let helper_key = "f".repeat(32);
    helper(&w.history, &key, "easy-1", &helper_key);
    assert!(command(&w, &helper_key, &plan).unwrap_err().contains("Helpers"));
    assert!(command(&w, &"e".repeat(32), &plan).unwrap_err().contains("Only a bot"));
}

#[tokio::test]
async fn the_ended_list_stays_with_its_answer_also_after_a_restart() {
    let (_dir, w, key) = workspace();
    let task = turn(&w.history.reader().unwrap(), &key).unwrap().unwrap().task;
    command(&w, &key, &list("You get a report.", &["Collect", "Compare", "Write"])).unwrap();
    command(&w, &key, &done(&[1])).unwrap();
    let live = serde_json::to_value(w.drafts.preview(&key).unwrap()).unwrap();
    assert_eq!(live["plan"]["state"], "live");
    assert_eq!(live["steps"][1], json!({"title": "Compare", "status": "in_progress"}));

    let reply = answer(&w.history, &key);
    let plan = w.drafts.plans(|plans| plans.open_plan(&key)).flatten().unwrap();
    settle(&w, vec![(key.clone(), plan, false)], None);
    assert!(w.drafts.preview(&key).unwrap().plan.is_none());
    let row = sent(&w.history, reply);
    assert_eq!(row["plan"]["state"], "ended");
    assert_eq!(row["plan"]["intro"], "You get a report.");
    let steps = &row["plan"]["steps"];
    assert_eq!((&steps[0]["status"], &steps[1]["status"]), (&json!("done"), &json!("unfinished")));
    assert!(sent(&w.history, task).get("plan").is_none());

    // A new process: the saved list is known and stays closed.
    let again = Drafts::default();
    let saved = load(&w.history.reader().unwrap(), history::now()).unwrap();
    again.plans(|plans| plans.restore(saved));
    assert!(again.preview(&key).unwrap().plan.is_none());
}

#[tokio::test]
async fn a_stopped_session_leaves_no_current_step_and_the_list_stays_with_the_task() {
    let (_dir, w, key) = workspace();
    let task = turn(&w.history.reader().unwrap(), &key).unwrap().unwrap().task;
    command(&w, &key, &list("You get a report.", &["Collect", "Compare", "Write"])).unwrap();
    let plan = w.drafts.plans(|plans| plans.open_plan(&key)).flatten().unwrap();

    // It works: nothing changes. The program is gone: the list ends.
    settle(&w, vec![(key.clone(), plan.clone(), false)], Some(&HashSet::from([key.clone()])));
    assert_eq!(w.drafts.preview(&key).unwrap().plan.unwrap().state, "live");
    settle(&w, vec![(key.clone(), plan, false)], Some(&HashSet::new()));
    assert!(w.drafts.preview(&key).unwrap().plan.is_none());
    let row = sent(&w.history, task);
    assert_eq!(row["plan"]["steps"][0]["status"], "unfinished");
}

#[tokio::test]
async fn the_step_stays_current_while_a_helper_works() {
    let (_dir, w, key) = workspace();
    command(&w, &key, &list("You get a report.", &["Collect", "Compare", "Write"])).unwrap();
    let helper_key = "f".repeat(32);
    let launch = helper(&w.history, &key, "easy-1", &helper_key);
    answer(&w.history, &key);
    let live = HashSet::from([key.clone(), helper_key.clone()]);
    let look = |live: &HashSet<String>| {
        let plan = w.drafts.plans(|plans| plans.open_plan(&key)).flatten().unwrap();
        settle(&w, vec![(key.clone(), plan, false)], Some(live));
        w.drafts.preview(&key).unwrap().plan
    };
    let waiting = look(&live).unwrap();
    assert_eq!((waiting.state, waiting.helpers), ("waiting", 1));
    assert_eq!(states(&waiting.steps), ["in_progress", "pending", "pending"]);
    // Apps that read only `steps` must not take it for work on a message sent meanwhile.
    assert!(w.drafts.preview(&key).unwrap().steps.is_empty());

    // The helper answered, its result is not delivered yet: still waiting.
    let bot = testing::bot(&w.history, "Atlas").id;
    w.history.db().unwrap().execute_batch(&format!(
        "INSERT INTO helper_followups(task,launch,bot,instruction) VALUES({launch},{launch},'{bot}','Go on.');
         INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,reply_for)
         VALUES('core','easy-1',7,'easy-1','reply','received','Done.',2,'{helper_key}');"
    )).unwrap();
    assert_eq!(look(&HashSet::from([key.clone()])).unwrap().state, "waiting");

    // The result starts a turn of the bot, which goes on with the same list.
    let result = row(&w.history, "task", None, None, "[From SwarmHub] Your helper finished.");
    w.history.db().unwrap().execute("UPDATE helper_followups SET cancelled=1", []).unwrap();
    w.history.set_active_task(&key, result, false).unwrap();
    assert_eq!(look(&live).unwrap().state, "live");
    assert_eq!(w.drafts.preview(&key).unwrap().steps.len(), 3);
    assert_eq!(command(&w, &key, &done(&[1])).unwrap(), "Step 2 of 3 is current.");
    let reply = answer(&w.history, &key);
    assert!(look(&live).is_none());
    assert_eq!(sent(&w.history, reply)["plan"]["steps"][0]["status"], "done");
}

#[tokio::test]
async fn a_change_while_the_list_is_being_closed_wins() {
    let (_dir, w, key) = workspace();
    command(&w, &key, &list("You get a report.", &["Collect", "Compare", "Write"])).unwrap();
    let old = w.drafts.plans(|plans| plans.open_plan(&key)).flatten().unwrap();
    command(&w, &key, &done(&[1])).unwrap();
    answer(&w.history, &key);
    settle(&w, vec![(key.clone(), old, false)], None);
    assert_eq!(states(&w.drafts.preview(&key).unwrap().steps), ["done", "in_progress", "pending"]);
    let unsaved = w.drafts.plans(Plans::take_unsaved).unwrap();
    assert!(unsaved.len() == 1 && unsaved[0].plan.open);
}
