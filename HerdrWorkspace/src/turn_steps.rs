//! The list of steps a bot shows while it works on something longer: one sentence and a few steps in plain words.
//!
//! A bot sets it with the `steps` tool (`swarmhub-herdr bot steps`), the same for every AI. The checklists an AI
//! keeps by itself (`todo_steps`) go to the same place, but never replace a list set with the tool in that turn.
//!
//! A call only changes memory, under the lock of the live replies. A background task then saves the list with a
//! connection of its own. The list belongs to the turn's task in the journal, and once the turn is over to its
//! answer (`populate`), so it is there after a restart and on every device.
//!
//! What a list says must be true. When a turn ends, open steps are not done: they become `unfinished`. While a
//! helper still works for the bot, the list stays open after the turn and says so. When the session ends, it closes.

use crate::{
    Workspace,
    bots::{self, Who},
    core::Terminal,
    history,
    todo_steps::{TodoStep, clean_title},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

pub(crate) const MIN_STEPS: usize = 3;
pub(crate) const MAX_STEPS: usize = 8;
const STEP_CHARS: usize = 100;
const INTRO_CHARS: usize = 300;
/// Lists held in memory at once.
const LAUNCHES: usize = 256;
/// Changes that come close together are saved once.
const SAVE_AFTER: Duration = Duration::from_millis(300);
const SAVE_AGAIN: Duration = Duration::from_secs(3);
/// How often open lists are compared with what their sessions do.
const CHECK: Duration = Duration::from_secs(5);
/// A session that does nothing for this long has ended its turn, also when no answer was saved (a stop).
const IDLE_MS: i64 = 20_000;
/// A list that waits for a helper is closed after this long without a change.
const WAIT_MS: i64 = 24 * 60 * 60 * 1000;
/// A turn SwarmHub started (a helper's result) may go on with a closed list this young.
const RESUME_MS: i64 = 6 * 60 * 60 * 1000;
/// Lists loaded when the workspace starts.
const RESTORE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

const NO_TURN: &str = "No turn of yours is running, so there is nothing to show steps for.";
const NO_LIST: &str = "This turn has no list yet. Send `intro` and `steps` first.";

/// One call of the `steps` tool.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Change {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intro: Option<String>,
    /// The whole list. A step whose words stay the same keeps its result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<String>>,
    /// Step numbers, from 1.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub done: Vec<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<usize>,
}

/// The turn a session is in: the task it works on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Turn {
    pub task: i64,
    /// A person wrote the task. Other turns (a helper's result, a check-in) go on with the open list.
    pub by_person: bool,
    /// An answer is already saved.
    pub answered: bool,
}

/// What Claude's `TaskCreate` and `TaskUpdate` say about one step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeTask {
    /// `TaskCreate` numbers the tasks of a session; without its answer the next number is taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub create: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl NativeTask {
    /// Reads a finished call of `TaskCreate` or `TaskUpdate`; `made` is the id that `TaskCreate` answered with.
    pub(crate) fn read(tool: &str, input: &serde_json::Value, made: Option<&str>) -> Option<Self> {
        let text = |name: &str| input.get(name).and_then(serde_json::Value::as_str);
        let create = match tool {
            "TaskCreate" => true,
            "TaskUpdate" => false,
            _ => return None,
        };
        let id = if create { made } else { Some(text("taskId")?) };
        let task = Self {
            id: id.map(str::to_owned),
            create,
            title: text("subject").and_then(clean_title),
            status: text("status").filter(|_| !create).map(str::to_owned),
        };
        task.valid().then_some(task)
    }

    pub(crate) fn valid(&self) -> bool {
        let short = |text: &str| !text.is_empty() && text.len() <= 64 && !text.chars().any(char::is_control);
        self.id.as_deref().is_none_or(short)
            && self.status.as_deref().is_none_or(short)
            && self.title.as_deref().is_none_or(|title| {
                title.chars().count() <= crate::todo_steps::MAX_TITLE_CHARS && !title.chars().any(char::is_control)
            })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Body {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    intro: Option<String>,
    steps: Vec<TodoStep>,
    /// Set with the `steps` tool, not read from an AI's own checklist.
    #[serde(default)]
    own: bool,
    /// The ids of `TaskCreate`, one for each step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The turn's task in the journal; 0 when it is not known, and then the list is not saved.
    task: i64,
    body: Body,
    open: bool,
    /// Helpers the bot waits for after its turn ended.
    helpers: usize,
    started_ms: i64,
    updated_ms: i64,
    /// Grows with every change, so a slower reader can tell that it looked at an older list.
    revision: u64,
}

/// A list as the apps read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct View {
    #[serde(skip_serializing_if = "Option::is_none")]
    intro: Option<String>,
    steps: Vec<TodoStep>,
    /// `live`, `waiting` (for `helpers`) or `ended`.
    state: &'static str,
    #[serde(skip_serializing_if = "is_zero")]
    helpers: usize,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

fn finished(status: &str) -> bool {
    matches!(status, "done" | "failed" | "skipped")
}

impl Body {
    /// The list of a turn that is over: what is not finished is neither done nor going on.
    fn ended(mut self) -> View {
        for step in &mut self.steps {
            if !finished(&step.status) {
                step.status = "unfinished".into();
            }
        }
        View { intro: self.intro, steps: self.steps, state: "ended", helpers: 0 }
    }

    /// Makes the first open step the current one when no step is.
    fn advance(&mut self) {
        if !self.steps.iter().any(|step| step.status == "in_progress")
            && let Some(next) = self.steps.iter_mut().find(|step| step.status == "pending")
        {
            next.status = "in_progress".into();
        }
    }
}

impl Plan {
    fn new(task: i64, body: Body, at: i64) -> Self {
        Self { task, body, open: true, helpers: 0, started_ms: at, updated_ms: at, revision: 0 }
    }

    fn view(&self) -> View {
        if !self.open {
            return self.body.clone().ended();
        }
        View {
            intro: self.body.intro.clone(),
            steps: self.body.steps.clone(),
            state: if self.helpers > 0 { "waiting" } else { "live" },
            helpers: self.helpers,
        }
    }

    fn unfinished(&self) -> bool {
        self.body.steps.iter().any(|step| !finished(&step.status))
    }

    /// Whether `turn` works on what this list shows, so that a new list replaces it.
    fn goes_on_in(&self, turn: Turn) -> bool {
        self.task == turn.task || (!turn.by_person && self.open)
    }

    /// Whether a call from `turn` may mark steps of this list. A person may write while the bot works or waits:
    /// an open list can always be marked.
    fn takes_marks(&self, turn: Turn, at: i64) -> bool {
        self.open
            || self.goes_on_in(turn)
            || (!turn.by_person && self.unfinished() && at - self.updated_ms < RESUME_MS)
    }
}

/// A list to save. A closed list is looked up its answer, which is older than the task `before`.
#[derive(Clone, Debug)]
pub(crate) struct Unsaved {
    key: String,
    plan: Plan,
    before: Option<i64>,
}

/// The newest list of each launch, and what is still to be saved.
#[derive(Default)]
pub(crate) struct Plans {
    by_launch: HashMap<String, Plan>,
    unsaved: BTreeMap<i64, Unsaved>,
    revision: u64,
    /// Counts what a reader would see change.
    shown: u64,
}

impl Plans {
    pub(crate) fn shown(&self) -> u64 {
        self.shown
    }

    pub(crate) fn has_unsaved(&self) -> bool {
        !self.unsaved.is_empty()
    }

    /// The list to show as live.
    fn open(&self, key: &str) -> Option<&Plan> {
        self.by_launch.get(key).filter(|plan| plan.open && !plan.body.steps.is_empty())
    }

    pub(crate) fn view(&self, key: &str) -> Option<View> {
        self.open(key).map(Plan::view)
    }

    /// Only a list being worked on. Apps that do not know `plan` take steps as a sign that the bot has begun, which
    /// would be untrue of a message sent while an earlier list waits for its helper.
    pub(crate) fn steps(&self, key: &str) -> Vec<TodoStep> {
        self.open(key).filter(|plan| plan.helpers == 0).map(|plan| plan.body.steps.clone()).unwrap_or_default()
    }

    pub(crate) fn all(&self) -> Vec<(String, Vec<TodoStep>)> {
        self.by_launch
            .keys()
            .filter_map(|key| Some((key.clone(), self.open(key)?.body.steps.clone())))
            .collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.by_launch.values().any(|plan| plan.open)
    }

    fn put(&mut self, key: &str, mut plan: Plan, before: Option<i64>) {
        self.revision += 1;
        self.shown += 1;
        plan.revision = self.revision;
        if plan.task > 0 {
            self.unsaved.insert(plan.task, Unsaved { key: key.to_owned(), plan: plan.clone(), before });
        }
        if !self.by_launch.contains_key(key) && self.by_launch.len() >= LAUNCHES {
            // Closed lists go first: they are saved with their answer.
            let oldest = self
                .by_launch
                .iter()
                .min_by_key(|(_, plan)| (plan.open, plan.updated_ms))
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.by_launch.remove(&oldest);
            }
        }
        self.by_launch.insert(key.to_owned(), plan);
    }

    /// Shows `body` for `turn`: in place of the turn's list, or as a new list, which closes the one before it.
    fn show(&mut self, key: &str, turn: Turn, body: Body, at: i64) {
        let old = self.by_launch.get(key).cloned();
        let mut plan = match old {
            Some(old) if old.goes_on_in(turn) => Plan { body, open: true, helpers: 0, updated_ms: at, ..old },
            old => {
                if old.is_some_and(|old| old.open) {
                    self.close_before(key, at, Some(turn.task));
                }
                Plan::new(turn.task, body, at)
            }
        };
        if plan.task == 0 {
            plan.task = turn.task;
        }
        self.put(key, plan, None);
    }

    /// Ends the launch's list. Says whether one was open.
    pub(crate) fn close(&mut self, key: &str, at: i64) -> bool {
        self.close_before(key, at, None)
    }

    fn close_before(&mut self, key: &str, at: i64, before: Option<i64>) -> bool {
        let Some(plan) = self.by_launch.get(key).filter(|plan| plan.open).cloned() else {
            return false;
        };
        self.put(key, Plan { open: false, helpers: 0, updated_ms: at, ..plan }, before);
        true
    }

    /// A call of the `steps` tool. Answers in a few words, or says what is wrong with the call.
    fn change(&mut self, key: &str, turn: Turn, change: &Change, at: i64) -> Result<String, String> {
        let old = self
            .by_launch
            .get(key)
            .filter(|plan| if change.steps.is_some() { plan.goes_on_in(turn) } else { plan.takes_marks(turn, at) })
            .cloned();
        let intro = change.intro.as_deref().map(|text| words(text, "The sentence", INTRO_CHARS)).transpose()?;
        let mut body = match (&change.steps, &old) {
            (Some(titles), old) => {
                if !(MIN_STEPS..=MAX_STEPS).contains(&titles.len()) {
                    return Err(format!("Give {MIN_STEPS} to {MAX_STEPS} steps, or no list for a quick answer."));
                }
                let old = old.as_ref().map(|plan| &plan.body).filter(|body| body.own);
                let mut steps = Vec::with_capacity(titles.len());
                for title in titles {
                    let title = words(title, "A step", STEP_CHARS)?;
                    let status = old
                        .and_then(|old| old.steps.iter().find(|step| step.title == title && finished(&step.status)))
                        .map_or("pending", |step| step.status.as_str())
                        .to_owned();
                    steps.push(TodoStep { title, status });
                }
                let intro = intro
                    .or_else(|| old.and_then(|old| old.intro.clone()))
                    .ok_or("Add `intro`: one sentence that says what the person gets.")?;
                Body { intro: Some(intro), steps, own: true, ids: Vec::new() }
            }
            (None, Some(old)) if old.body.own => {
                let mut body = old.body.clone();
                if intro.is_some() {
                    body.intro = intro;
                }
                body
            }
            (None, _) => return Err(NO_LIST.into()),
        };
        let count = body.steps.len();
        let marks = [("done", &change.done), ("failed", &change.failed), ("skipped", &change.skipped)];
        for (status, numbers) in marks {
            for number in numbers {
                step(&mut body.steps, *number)?.status = status.into();
            }
        }
        if let Some(number) = change.current {
            step(&mut body.steps, number)?;
            for step in &mut body.steps {
                if step.status == "in_progress" {
                    step.status = "pending".into();
                }
            }
            step(&mut body.steps, number)?.status = "in_progress".into();
        }
        body.advance();
        let said = match body.steps.iter().position(|step| step.status == "in_progress") {
            Some(index) => format!("Step {} of {count} is current.", index + 1),
            None => format!("No open step is left of {count}."),
        };
        match (&change.steps, old) {
            // Marks stay on the list they were made for, whatever turn they come from.
            (None, Some(old)) => {
                self.put(key, Plan { body, open: true, helpers: 0, updated_ms: at, ..old }, None);
            }
            _ => self.show(key, turn, body, at),
        }
        Ok(said)
    }

    /// The whole checklist an AI keeps by itself. Says whether something changed.
    pub(crate) fn native(&mut self, key: &str, turn: Turn, steps: Vec<TodoStep>, at: i64) -> bool {
        if let Some(plan) = self.by_launch.get(key).filter(|plan| plan.goes_on_in(turn) || turn.task == 0) {
            if plan.body.own || (plan.open && plan.body.steps == steps) {
                return false;
            }
            if steps.is_empty() {
                return self.close(key, at);
            }
        } else if steps.is_empty() {
            return false;
        }
        self.show(key, turn, Body { steps, ..Body::default() }, at);
        true
    }

    /// The checklist read again and again from an AI's own file. Reading it is no sign that the bot works, so it
    /// never opens a list that is over.
    pub(crate) fn polled(&mut self, key: &str, turn: Turn, steps: Vec<TodoStep>, at: i64) -> bool {
        let over = turn.answered
            || self.by_launch.get(key).is_some_and(|plan| {
                !plan.open && plan.task == turn.task && plan.body.steps == steps
            });
        !over && self.native(key, turn, steps, at)
    }

    /// One change of Claude's task list, which has no call with the whole list.
    pub(crate) fn native_task(&mut self, key: &str, turn: Turn, task: &NativeTask, at: i64) -> bool {
        let old = self.by_launch.get(key).filter(|plan| plan.goes_on_in(turn)).map(|plan| plan.body.clone());
        if old.as_ref().is_some_and(|body| body.own) {
            return false;
        }
        let mut body = old.unwrap_or_default();
        // A list of another tool has no ids to go on with.
        if body.ids.len() != body.steps.len() {
            body = Body::default();
        }
        let title = task.title.as_deref().and_then(clean_title);
        let id = task.id.clone().unwrap_or_else(|| {
            (body.ids.iter().filter_map(|id| id.parse::<u64>().ok()).max().unwrap_or(0) + 1).to_string()
        });
        match body.ids.iter().position(|known| *known == id) {
            Some(index) if task.status.as_deref() == Some("deleted") => {
                body.ids.remove(index);
                body.steps.remove(index);
            }
            Some(index) => {
                if let Some(title) = title {
                    body.steps[index].title = title;
                }
                if let Some(status) = &task.status {
                    body.steps[index].status = crate::todo_steps::normalize_status(status).into();
                }
            }
            None => {
                let Some(title) = title.filter(|_| task.create && body.steps.len() < crate::todo_steps::MAX_STEPS)
                else {
                    return false;
                };
                body.ids.push(id);
                body.steps.push(TodoStep { title, status: "pending".into() });
            }
        }
        self.show(key, turn, body, at);
        true
    }

    /// Ends the list an AI kept by itself, when that AI no longer has one. A list of the `steps` tool stays.
    pub(crate) fn close_native(&mut self, key: &str, at: i64) -> bool {
        self.by_launch.get(key).is_some_and(|plan| plan.open && !plan.body.own) && self.close(key, at)
    }

    /// Not a change of the list itself, so it is not saved.
    fn wait_for(&mut self, key: &str, revision: u64, helpers: usize) {
        if let Some(plan) = self.by_launch.get_mut(key)
            && plan.open
            && plan.revision == revision
            && plan.helpers != helpers
        {
            plan.helpers = helpers;
            self.shown += 1;
        }
    }

    pub(crate) fn open_plans(&self) -> Vec<(String, Plan)> {
        self.by_launch
            .iter()
            .filter(|(_, plan)| plan.open)
            .map(|(key, plan)| (key.clone(), plan.clone()))
            .collect()
    }

    fn open_plan(&self, key: &str) -> Option<Plan> {
        self.by_launch.get(key).filter(|plan| plan.open).cloned()
    }

    /// Ends the list when it is still the one that was looked at, after it was saved as ended.
    fn closed(&mut self, key: &str, revision: u64) -> bool {
        match self.by_launch.get_mut(key) {
            Some(plan) if plan.open && plan.revision == revision => {
                plan.open = false;
                plan.helpers = 0;
                let task = plan.task;
                self.unsaved.remove(&task);
                self.shown += 1;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn restore(&mut self, saved: Vec<(String, Plan)>) {
        self.shown += 1;
        for (key, plan) in saved {
            self.by_launch.entry(key).or_insert(plan);
        }
    }

    pub(crate) fn take_unsaved(&mut self) -> Vec<Unsaved> {
        std::mem::take(&mut self.unsaved).into_values().collect()
    }

    /// Puts back what could not be saved, unless a newer change waits already.
    pub(crate) fn put_back(&mut self, unsaved: Vec<Unsaved>) {
        for item in unsaved {
            self.unsaved.entry(item.plan.task).or_insert(item);
        }
    }
}

fn step(steps: &mut [TodoStep], number: usize) -> Result<&mut TodoStep, String> {
    let count = steps.len();
    number
        .checked_sub(1)
        .and_then(|index| steps.get_mut(index))
        .ok_or_else(|| format!("There is no step {number}. The list has steps 1 to {count}."))
}

/// Text for the person: one line, not too long, and nothing that must stay secret.
fn words(text: &str, what: &str, limit: usize) -> Result<String, String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    if text.is_empty() {
        return Err(format!("{what} is empty."));
    }
    if text.chars().count() > limit {
        return Err(format!("{what} is longer than {limit} characters."));
    }
    if let Some(kind) = bots::board::detect_disallowed_content(&text) {
        return Err(format!("{what} contains a {kind}. Leave it out: the person's screen shows this."));
    }
    Ok(text)
}

/// The newest answer of the launch to the task or a later one. Suggestions and instant replies are none.
fn newest_answer(db: &Connection, key: &str, task: i64, before: Option<i64>) -> rusqlite::Result<Option<i64>> {
    let mut statement = db.prepare_cached(
        "SELECT r.id, r.detail FROM journal r
         WHERE r.reply_for=?1 AND r.kind='reply' AND r.state='received' AND r.id>?2 AND r.id<?3
           AND NOT EXISTS (SELECT 1 FROM journal_reply_boundaries b WHERE b.reply_id=r.id AND b.after_id<?2)
         ORDER BY r.id DESC LIMIT 20",
    )?;
    let mut rows = statement.query(params![key, task, before.unwrap_or(i64::MAX)])?;
    while let Some(row) = rows.next()? {
        let detail: Option<String> = row.get(1)?;
        if !history::is_non_turn_reply_detail(detail.as_deref()) {
            return Ok(Some(row.get(0)?));
        }
    }
    Ok(None)
}

/// The turn the launch's session is in, or was in last.
pub(crate) fn turn(db: &Connection, key: &str) -> rusqlite::Result<Option<Turn>> {
    let active = db
        .prepare_cached("SELECT task_id,is_user FROM session_active_task WHERE launch_key=?1")?
        .query_row([key], |row| Ok(Turn { task: row.get(0)?, by_person: row.get(1)?, answered: false }))
        .optional()?;
    if active.is_some() {
        return Ok(active);
    }
    let Some(task) = bots::rules::newest_task(db, key, None)? else {
        return Ok(None);
    };
    let by_person = db.query_row(
        "SELECT coalesce(task_origin,'')='user' OR coalesce(detail,'')='steer' FROM journal WHERE id=?1",
        [task],
        |row| row.get(0),
    )?;
    Ok(Some(Turn { task, by_person, answered: newest_answer(db, key, task, None)?.is_some() }))
}

/// Helpers the launch started that still work, and helpers whose result has not reached it yet. `live` are the
/// launches that run; without it, a helper without an answer counts as working.
fn helpers_at_work(db: &Connection, key: &str, live: Option<&HashSet<String>>) -> rusqlite::Result<usize> {
    let mut statement = db.prepare_cached(
        "SELECT j.launch_key, j.state,
                EXISTS(SELECT 1 FROM helper_replies r WHERE r.reply_for=j.launch_key AND r.id>j.id
                       AND r.boundary>=coalesce((SELECT max(s.id) FROM journal s
                           WHERE s.core_id=j.core_id AND s.address=j.address AND s.created_ms=j.created_ms
                             AND s.kind='task' AND s.state!='not_sent'),j.id)),
                EXISTS(SELECT 1 FROM helper_followups f LEFT JOIN bot_outbox o ON o.id=f.outbox
                       WHERE f.launch=h.launch AND f.cancelled=0
                         AND (f.outbox IS NULL OR o.state IN ('pending','typing')))
         FROM helpers h JOIN journal j ON j.id=h.launch
         WHERE h.parent_key=?1 AND j.state!='not_sent'",
    )?;
    let mut rows = statement.query([key])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let (helper, state): (Option<String>, String) = (row.get(0)?, row.get(1)?);
        let (answered, undelivered): (bool, bool) = (row.get(2)?, row.get(3)?);
        let runs = state == "pending"
            || live.is_none_or(|live| helper.as_ref().is_some_and(|helper| live.contains(helper)));
        if (!answered && runs) || (undelivered && (answered || runs)) {
            count += 1;
        }
    }
    let own_agents: usize = db
        .prepare_cached(
            "SELECT count(*) FROM native_children n JOIN journal j ON j.id=n.launch WHERE j.launch_key=?1
             AND json_extract(n.summary,'$.state') IN ('working','running','blocked','starting')",
        )?
        .query_row([key], |row| row.get(0))?;
    Ok(count + own_agents)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
    Goes,
    Waits(usize),
    Over,
}

/// Whether the turn of `plan` goes on, waits for helpers or is over. `idle`: the session has stopped working.
fn standing(
    db: &Connection,
    key: &str,
    plan: &Plan,
    live: Option<&HashSet<String>>,
    idle: bool,
    at: i64,
) -> rusqlite::Result<Standing> {
    if live.is_some_and(|live| !live.contains(key)) {
        return Ok(Standing::Over);
    }
    if !idle {
        if newest_answer(db, key, plan.task, None)?.is_none() {
            return Ok(Standing::Goes);
        }
        if turn(db, key)?.is_some_and(|turn| !turn.answered && (turn.task == plan.task || !turn.by_person)) {
            return Ok(Standing::Goes);
        }
    }
    if !plan.unfinished() || at - plan.updated_ms > WAIT_MS {
        return Ok(Standing::Over);
    }
    Ok(match helpers_at_work(db, key, live)? {
        0 => Standing::Over,
        count => Standing::Waits(count),
    })
}

fn save(db: &Connection, item: &Unsaved) -> rusqlite::Result<()> {
    let plan = &item.plan;
    let reply = if plan.open { None } else { newest_answer(db, &item.key, plan.task, item.before)? };
    let body = serde_json::to_string(&plan.body).map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
    // A task whose row is gone has nothing to show a list with.
    db.prepare_cached(
        "INSERT INTO turn_steps(task,launch_key,reply,body,open,started_ms,updated_ms)
         SELECT id,?2,?3,?4,?5,?6,?7 FROM journal WHERE id=?1
         ON CONFLICT(task) DO UPDATE SET launch_key=excluded.launch_key, reply=excluded.reply, body=excluded.body,
           open=excluded.open, updated_ms=excluded.updated_ms",
    )?
    .execute(params![plan.task, item.key, reply, body, plan.open, plan.started_ms, plan.updated_ms])?;
    Ok(())
}

/// The newest list of every launch that had one lately.
pub(crate) fn load(db: &Connection, at: i64) -> rusqlite::Result<Vec<(String, Plan)>> {
    db.prepare(
        "SELECT launch_key,task,body,open,started_ms,updated_ms FROM turn_steps t
         WHERE updated_ms>?1 AND task=(SELECT max(task) FROM turn_steps n
             WHERE n.launch_key=t.launch_key AND n.updated_ms>?1)
         ORDER BY updated_ms DESC LIMIT ?2",
    )?
    .query_map(params![at - RESTORE_MS, LAUNCHES as i64], |row| {
        let body: String = row.get(2)?;
        Ok((
            row.get(0)?,
            Plan {
                task: row.get(1)?,
                body: serde_json::from_str(&body).unwrap_or_default(),
                open: row.get(3)?,
                helpers: 0,
                started_ms: row.get(4)?,
                updated_ms: row.get(5)?,
                revision: 0,
            },
        ))
    })?
    .collect()
}

/// The ended list that belongs to a saved row: to the answer, or to the task when no answer came.
pub(crate) fn of_row(db: &Connection, id: i64, kind: &str) -> rusqlite::Result<Option<View>> {
    let sql = match kind {
        "reply" => "SELECT body FROM turn_steps WHERE reply=?1 AND open=0 ORDER BY task DESC LIMIT 1",
        "task" => "SELECT body FROM turn_steps WHERE task=?1 AND reply IS NULL AND open=0",
        _ => return Ok(None),
    };
    let body: Option<String> = db.prepare_cached(sql)?.query_row([id], |row| row.get(0)).optional()?;
    Ok(body
        .and_then(|body| serde_json::from_str::<Body>(&body).ok())
        .filter(|body| !body.steps.is_empty())
        .map(Body::ended))
}

/// Answers the `steps` tool for the agent with this launch key: always its own turn, there is no other to name.
pub(crate) fn command(w: &Workspace, key: &str, change: &Change) -> Result<String, String> {
    const STORAGE: &str = "The workspace could not read its journal. Nothing was changed.";
    let turn = {
        let db = w.history.reader().map_err(|_| STORAGE)?;
        match bots::of_launch(&db, key).map_err(|_| STORAGE)? {
            Who::Bot(_) => {}
            Who::Helper => return Err("Helpers show no steps: the bot that started you does.".into()),
            Who::Nobody => return Err("Only a bot of this workspace can show steps.".into()),
        }
        turn(&db, key).map_err(|_| STORAGE)?.ok_or(NO_TURN)?
    };
    w.drafts.plans(|plans| plans.change(key, turn, change, history::now())).ok_or(STORAGE)?
}

/// An answer of the launch was saved: its list waits for a helper or is over.
pub(crate) fn answered(w: &Workspace, key: &str) {
    let Some(plan) = w.drafts.plans(|plans| plans.open_plan(key)).flatten() else {
        return;
    };
    let (w, key) = (w.clone(), key.to_owned());
    tokio::task::spawn_blocking(move || settle(&w, vec![(key, plan, false)], None));
}

/// Compares lists with what their sessions do. A list that is over is saved first and then no longer live, so a
/// reader finds it with the answer at once.
fn settle(w: &Workspace, plans: Vec<(String, Plan, bool)>, live: Option<&HashSet<String>>) {
    let Ok(db) = history::connection(w.history.file()) else {
        return;
    };
    let at = history::now();
    for (key, plan, idle) in plans {
        let Ok(standing) = standing(&db, &key, &plan, live, idle, at) else {
            continue;
        };
        let revision = plan.revision;
        match standing {
            Standing::Goes => {
                w.drafts.plans(|plans| plans.wait_for(&key, revision, 0));
            }
            Standing::Waits(count) => {
                w.drafts.plans(|plans| plans.wait_for(&key, revision, count));
            }
            Standing::Over => {
                let ended = Unsaved {
                    key: key.clone(),
                    plan: Plan { open: false, helpers: 0, updated_ms: at, ..plan },
                    before: None,
                };
                if ended.plan.task > 0 && save(&db, &ended).is_err() {
                    continue;
                }
                let closed = w.drafts.plans(|plans| plans.closed(&key, revision));
                if closed == Some(false) && ended.plan.task > 0 {
                    // The bot went on meanwhile: what it shows now is saved again.
                    w.drafts.plans(|plans| {
                        if let Some(plan) = plans.open_plan(&key) {
                            plans.put(&key, plan, None);
                        }
                    });
                }
            }
        }
    }
}

fn works(agent: &Terminal) -> Option<bool> {
    agent
        .status
        .as_ref()
        .map(|status| matches!(status.state.as_str(), "working" | "running" | "blocked" | "error"))
}

/// Loads the lists of the last days, then saves changes and closes lists whose turn is over.
pub(crate) fn start(w: Workspace) {
    if let Ok(db) = w.history.reader()
        && let Ok(saved) = load(&db, history::now())
    {
        w.drafts.plans(|plans| plans.restore(saved));
    }
    tokio::spawn(save_changes(w.clone()));
    tokio::spawn(async move {
        let mut idle_since: HashMap<String, i64> = HashMap::new();
        loop {
            tokio::time::sleep(CHECK).await;
            let open = w.drafts.plans(|plans| plans.open_plans()).unwrap_or_default();
            if open.is_empty() {
                idle_since.clear();
                continue;
            }
            let Ok(mut agents) = w.agents().await else {
                continue;
            };
            // Sessions of a holder that is slow to answer are missing from the list, not over.
            if !w.holder_answers().await {
                continue;
            }
            crate::dispatch::structured::reconcile_terminals(&w.history, &mut agents);
            let live: HashMap<String, Option<bool>> = agents
                .iter()
                .filter(|agent| agent.require_live().is_ok())
                .filter_map(|agent| Some((agent.launch_key()?.to_owned(), works(agent))))
                .collect();
            let at = history::now();
            idle_since.retain(|key, _| open.iter().any(|(open, _)| open == key));
            let plans = open
                .into_iter()
                .map(|(key, plan)| {
                    let idle = if live.get(&key) == Some(&Some(false)) {
                        at - *idle_since.entry(key.clone()).or_insert(at) >= IDLE_MS
                            && at - plan.updated_ms >= IDLE_MS
                    } else {
                        idle_since.remove(&key);
                        false
                    };
                    (key, plan, idle)
                })
                .collect();
            let w = w.clone();
            let live: HashSet<String> = live.into_keys().collect();
            let _ = tokio::task::spawn_blocking(move || settle(&w, plans, Some(&live))).await;
        }
    });
}

async fn save_changes(w: Workspace) {
    loop {
        w.drafts.plan_changed().await;
        tokio::time::sleep(SAVE_AFTER).await;
        let changed = w.drafts.plans(Plans::take_unsaved).unwrap_or_default();
        if changed.is_empty() {
            continue;
        }
        let file = w.history.file().to_owned();
        let left = tokio::task::spawn_blocking(move || {
            let Ok(db) = history::connection(&file) else {
                return changed;
            };
            changed.into_iter().filter(|item| save(&db, item).is_err()).collect()
        })
        .await
        .unwrap_or_default();
        if !left.is_empty() {
            w.drafts.plans(|plans| plans.put_back(left));
            tokio::time::sleep(SAVE_AGAIN).await;
        }
    }
}

#[cfg(test)]
mod tests;
