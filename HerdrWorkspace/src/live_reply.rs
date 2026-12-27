use crate::{
    Workspace,
    codex_agent::stream::health::Health,
    agent::claude_preview,
    group_preview,
    history::{History, StoreError},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::get,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    os::unix::fs::FileTypeExt,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{Semaphore, watch},
};

const TEXT_LIMIT: usize = 32 * 1024;
const FRAME_LIMIT: usize = TEXT_LIMIT * 6 + 1024;
const STEPS_SESSIONS: usize = 256;
const HEALTH_TURNS_PER_LAUNCH: usize = 8;

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Draft {
    pub id: String,
    pub text: String,
}

/// What a launch is doing right now: the reply so far, its newest tool calls, and its live checklist.
#[derive(Default, Serialize)]
pub(crate) struct Preview {
    pub draft: Option<Draft>,
    /// The launch's newest tool calls, oldest first (`tool_activity`).
    pub tools: Vec<crate::tool_activity::Call>,
    /// The steps of the running turn's list (`turn_steps`), for apps that do not know `plan`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<crate::todo_steps::TodoStep>,
    /// The same list with its sentence and whether it waits for a helper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<crate::turn_steps::View>,
}

/// Standalone live checklist update sent on the live socket (e.g. Codex `turn/plan/updated`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepsUpdate {
    pub key: String,
    pub steps: Vec<crate::todo_steps::TodoStep>,
}

impl StepsUpdate {
    pub(crate) fn valid(&self) -> bool {
        self.key.len() == 32
            && self.key.bytes().all(|byte| byte.is_ascii_hexdigit())
            && crate::todo_steps::valid_steps(&self.steps)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HealthUpdate {
    key: String,
    codex_health: Health,
}

#[derive(Deserialize)]
struct Update {
    key: String,
    id: String,
    text: String,
}

#[derive(Default)]
struct DraftState {
    /// The reply so far of an agent that sends the whole text on one connection: OpenCode's plugin and the
    /// Codex follower (`codex_agent::stream`). The number is the connection, so a newer one wins.
    streamed: HashMap<String, (u64, Draft)>,
    /// Live streaming replies or contextual acknowledgements from Fast Front Desk (`fast_desk`).
    /// Yields automatically as soon as the heavy lane emits its own `streamed` or `claude` preview.
    fast_desk: HashMap<String, Draft>,
    claude: claude_preview::Previews,
    /// Live intermediate or streaming replies read from Antigravity's `transcript.jsonl`.
    antigravity: HashMap<String, Draft>,
    group: group_preview::Previews,
    tools: crate::tool_activity::Activity,
    plans: crate::turn_steps::Plans,
    codex_health: HashMap<String, Vec<Health>>,
    /// What each launch had shown when `Drafts::got_on` last asked.
    shown: HashMap<String, Shown>,
}

/// Digests of what a launch has shown of its work, to tell a turn that gets on from one that hangs.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Shown {
    /// Its tool calls, the reply so far and its newest saved reply.
    work: u64,
    /// The words on its screen, once it could be read.
    screen: Option<u64>,
}

/// A digest of the words on a screen. A spinner, a timer and a token count move on their own while an agent
/// hangs, so whatever has a digit or no letter is left out.
fn screen_words(screen: &str) -> u64 {
    let mut digest = DefaultHasher::new();
    for word in screen.split_whitespace() {
        if word.contains(char::is_alphabetic) && !word.contains(char::is_numeric) {
            word.hash(&mut digest);
        }
    }
    digest.finish()
}

impl DraftState {
    fn preview(&self, key: &str) -> Preview {
        Preview {
            tools: self.tools.snapshot(key),
            draft: self
                .fast_desk
                .get(key)
                .cloned()
                .or_else(|| self.streamed.get(key).map(|(_, draft)| draft.clone()))
                .or_else(|| {
                    self.claude.get(key).map(|(id, text)| Draft {
                        id: id.to_owned(),
                        text: text.to_owned(),
                    })
                })
                .or_else(|| self.antigravity.get(key).cloned()),
            steps: self.plans.steps(key),
            plan: self.plans.view(key),
        }
    }

    fn apply_health(&mut self, update: HealthUpdate) -> bool {
        if self.codex_health.len() >= STEPS_SESSIONS && !self.codex_health.contains_key(&update.key)
            && let Some(evict) = self.codex_health.keys().next().cloned()
        {
            self.codex_health.remove(&evict);
        }
        let turns = self.codex_health.entry(update.key).or_default();
        let health = update.codex_health;
        if let Some(index) = turns.iter().position(|old| old.reference == health.reference) {
            if turns[index] == health { return false; }
            turns.remove(index);
        }
        if turns.len() == HEALTH_TURNS_PER_LAUNCH { turns.remove(0); }
        turns.push(health);
        true
    }

    fn apply_antigravity_draft(&mut self, key: &str, id: String, text: String) -> bool {
        let trimmed = if text.len() > TEXT_LIMIT {
            let mut end = TEXT_LIMIT;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            text[..end].to_owned()
        } else {
            text
        };
        let next = Draft { id, text: trimmed };
        if self.antigravity.get(key).is_some_and(|existing| existing == &next) {
            return false;
        }
        if !self.antigravity.contains_key(key) && self.antigravity.len() >= STEPS_SESSIONS {
            if let Some(evict) = self.antigravity.keys().next().cloned() {
                self.antigravity.remove(&evict);
            }
        }
        self.fast_desk.remove(key);
        self.antigravity.insert(key.to_owned(), next);
        true
    }
}

struct Shared {
    state: Mutex<DraftState>,
    /// Counts the changes to a reply so far or a tool call, for the event streams (`events`).
    changed: watch::Sender<u64>,
    /// A list of steps waits to be saved (`turn_steps`).
    plan_changed: tokio::sync::Notify,
}

#[derive(Clone)]
pub struct Drafts(Arc<Shared>);

impl Default for Drafts {
    fn default() -> Self {
        Self(Arc::new(Shared {
            state: Mutex::default(),
            changed: watch::Sender::new(0),
            plan_changed: tokio::sync::Notify::new(),
        }))
    }
}

impl Drafts {
    pub(crate) fn group_drafts(
        &self,
        history: &History,
        group: i64,
    ) -> Result<Vec<group_preview::Draft>, StoreError> {
        let entries = self.lock().map_err(|_| StoreError)?.group.snapshot(group);
        group_preview::feed(history, group, entries)
    }

    fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, DraftState>> {
        self.0.state.lock()
    }

    /// Wakes the event streams. Never waits: a hook's line is handled the same with or without a listener.
    fn announce(&self) {
        self.0
            .changed
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// Changes whenever any launch's reply so far or tool calls may have changed.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.0.changed.subscribe()
    }

    pub(crate) fn helper_activity(&self, key: &str, since_ms: i64) -> Result<Option<crate::tool_activity::HelperActivity>, StoreError> {
        Ok(self.lock().map_err(|_| StoreError)?.tools.helper_activity(key, since_ms))
    }

    pub(crate) fn open_commands(&self, key: &str) -> Vec<(u64, String)> {
        self.lock().map(|state| state.tools.open_commands(key)).unwrap_or_default()
    }

    /// Returns `(total_calls_for_launch, retained_recent_calls_since_ms)` for per-turn tool counting.
    pub(crate) fn tool_call_counts(&self, key: &str, since_ms: i64) -> Result<(u64, u64), StoreError> {
        let state = self.lock().map_err(|_| StoreError)?;
        let total = state.tools.count(key).unwrap_or(0);
        let recent_since = state.tools.recent_count_since(key, since_ms);
        Ok((total, recent_since))
    }

    /// The tool calls of a launch that ended (`tool_activity::Activity::take_count`).
    /// Also ends the launch's list of steps and clears its Antigravity draft.
    pub(crate) fn ended_tool_calls(&self, key: &str) -> Result<Option<u64>, StoreError> {
        let mut state = self.lock().map_err(|_| StoreError)?;
        let cleared_steps = state.plans.close(key, crate::history::now());
        let cleared_agy = state.antigravity.remove(key).is_some();
        let cleared_fast = state.fast_desk.remove(key).is_some();
        let count = state.tools.take_count(key);
        state.shown.remove(key);
        drop(state);
        if cleared_steps {
            self.0.plan_changed.notify_one();
        }
        if cleared_steps || cleared_agy || cleared_fast {
            self.announce();
        }
        Ok(count)
    }

    /// Whether the launch got on with its work since this was last asked: a tool call started or ended, its reply
    /// so far changed, it saved a reply (`reply` is its newest), or its screen shows other words. The first time
    /// counts as getting on. A screen that could not be read (`None`) says nothing.
    pub(crate) fn got_on(&self, key: &str, reply: Option<i64>, screen: Option<&str>) -> Result<bool, StoreError> {
        let mut state = self.lock().map_err(|_| StoreError)?;
        let mut work = DefaultHasher::new();
        reply.hash(&mut work);
        state.tools.latest(key).hash(&mut work);
        state.streamed.get(key).map(|(_, draft)| draft.text.as_str()).hash(&mut work);
        state.claude.get(key).hash(&mut work);
        state.antigravity.get(key).map(|draft| draft.text.as_str()).hash(&mut work);
        let before = state.shown.get(key).copied();
        let now = Shown {
            work: work.finish(),
            screen: screen.map(screen_words).or(before.and_then(|before| before.screen)),
        };
        if before.is_none()
            && state.shown.len() >= STEPS_SESSIONS
            && let Some(evict) = state.shown.keys().next().cloned()
        {
            state.shown.remove(&evict);
        }
        state.shown.insert(key.to_owned(), now);
        Ok(before != Some(now))
    }

    /// Publishes or updates the live Antigravity intermediate/streaming draft for `key`.
    pub(crate) fn apply_antigravity_draft(&self, key: &str, id: String, text: String) {
        if let Ok(mut state) = self.lock()
            && state.apply_antigravity_draft(key, id, text)
        {
            drop(state);
            self.announce();
        }
    }

    /// Clears any live Antigravity draft for `key`.
    pub(crate) fn clear_antigravity_draft(&self, key: &str) {
        if let Ok(mut state) = self.lock()
            && state.antigravity.remove(key).is_some()
        {
            drop(state);
            self.announce();
        }
    }

    /// Reads or changes the lists of steps (`turn_steps`). Tells the event streams and the saver when there is
    /// something for them.
    pub(crate) fn plans<T>(&self, work: impl FnOnce(&mut crate::turn_steps::Plans) -> T) -> Option<T> {
        let mut state = self.lock().ok()?;
        let shown = state.plans.shown();
        let done = work(&mut state.plans);
        let (changed, unsaved) = (state.plans.shown() != shown, state.plans.has_unsaved());
        drop(state);
        if unsaved {
            self.0.plan_changed.notify_one();
        }
        if changed {
            self.announce();
        }
        Some(done)
    }

    pub(crate) async fn plan_changed(&self) {
        self.0.plan_changed.notified().await;
    }

    /// Replaces the live checklist steps for `key` in a turn that is not known. An empty list ends it.
    #[cfg(test)]
    pub(crate) fn apply_steps(&self, key: &str, steps: Vec<crate::todo_steps::TodoStep>) {
        let turn = crate::turn_steps::Turn { task: 0, by_person: true, answered: false };
        self.plans(|plans| plans.native(key, turn, steps, crate::history::now()));
    }

    /// Ends the live list of `key`, because its session ends: open steps show as not finished.
    pub(crate) fn clear_steps(&self, key: &str) {
        self.plans(|plans| plans.close(key, crate::history::now()));
    }

    /// Returns all launches with a live list of steps.
    pub(crate) fn all_steps(&self) -> Vec<(String, Vec<crate::todo_steps::TodoStep>)> {
        self.lock().map(|state| state.plans.all()).unwrap_or_default()
    }

    /// As if a hook had reported this tool call on the live socket.
    #[cfg(test)]
    pub(crate) fn apply_tool(&self, frame: crate::tool_activity::Frame) {
        self.apply_tool_at(frame, crate::history::now());
    }

    #[cfg(test)]
    pub(crate) fn apply_tool_at(&self, frame: crate::tool_activity::Frame, at_ms: i64) {
        self.lock().unwrap().tools.apply(frame, at_ms.max(0) as u64);
    }

    pub(crate) fn codex_health(&self, key: &str) -> Vec<Health> {
        self.lock().ok().and_then(|state| state.codex_health.get(key).cloned()).unwrap_or_default()
    }

    /// The same reading `/draft` returns for this launch.
    pub(crate) fn preview(&self, key: &str) -> Result<Preview, StoreError> {
        Ok(self.lock().map_err(|_| StoreError)?.preview(key))
    }

    /// Whether the underlying agent itself (excluding Fast Front Desk acknowledgements)
    /// currently has a live streaming draft.
    pub(crate) fn has_agent_draft(&self, key: &str) -> Result<bool, StoreError> {
        let state = self.lock().map_err(|_| StoreError)?;
        Ok(state.streamed.contains_key(key)
            || state.claude.get(key).is_some()
            || state.antigravity.contains_key(key))
    }

    #[cfg(test)]
    pub(crate) fn set_agent_draft(&self, key: &str, id: &str, text: &str) {
        if let Ok(mut state) = self.lock() {
            state.streamed.insert(
                key.to_owned(),
                (
                    1,
                    Draft {
                        id: id.to_owned(),
                        text: text.to_owned(),
                    },
                ),
            );
        }
    }

    /// Publishes a live streaming draft delta from Fast Front Desk (`fast_desk`), waking SSE streams.
    pub(crate) fn set_fast_draft(&self, key: &str, id: &str, text: &str) {
        if let Ok(mut state) = self.lock() {
            let trimmed = if text.len() > TEXT_LIMIT {
                let mut end = TEXT_LIMIT;
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                &text[..end]
            } else {
                text
            };
            let next = Draft {
                id: id.to_owned(),
                text: trimmed.to_owned(),
            };
            if state.fast_desk.get(key).is_some_and(|existing| existing == &next) {
                return;
            }
            if !state.fast_desk.contains_key(key) && state.fast_desk.len() >= STEPS_SESSIONS {
                if let Some(evict) = state.fast_desk.keys().next().cloned() {
                    state.fast_desk.remove(&evict);
                }
            }
            state.fast_desk.insert(key.to_owned(), next);
            drop(state);
            self.announce();
        }
    }

    /// Clears any live Fast Front Desk draft for `key` and notifies SSE streams.
    pub(crate) fn clear_fast_draft(&self, key: &str) {
        if let Ok(mut state) = self.lock()
            && state.fast_desk.remove(key).is_some()
        {
            drop(state);
            self.announce();
        }
    }

    /// Clears a live Fast Front Desk draft only when its ID matches `id`, avoiding races with a newer task.
    pub(crate) fn clear_fast_draft_if_id(&self, key: &str, id: &str) {
        if let Ok(mut state) = self.lock()
            && state.fast_desk.get(key).is_some_and(|d| d.id == id)
        {
            state.fast_desk.remove(key);
            drop(state);
            self.announce();
        }
    }
}

/// Local-only wake signal sent over `replies.sock` (0600); knowing a valid launch key only
/// triggers an idempotent `bots::desk::kick()` early wake without mutating state.
#[derive(Deserialize, Serialize)]
struct ReplyWake {
    key: String,
    reply_wake: bool,
}

/// Best-effort wake sent over `replies.sock` right after a reply/Stop hook commits to the journal,
/// so the running workspace wakes `bots::desk::kick()` immediately instead of waiting on polling.
pub(crate) fn notify_reply(journal: &std::path::Path, key: &str) {
    use std::io::Write as _;
    if key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let Ok(mut bytes) = serde_json::to_vec(&ReplyWake {
        key: key.to_owned(),
        reply_wake: true,
    }) else {
        return;
    };
    bytes.push(b'\n');
    let Ok(mut stream) =
        std::os::unix::net::UnixStream::connect(journal.with_file_name("replies.sock"))
    else {
        return;
    };
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(200)));
    let _ = stream.write_all(&bytes);
}

fn launch_exists(w: &Workspace, key: &str) -> bool {
    key.len() == 32
        && w.history.reader().is_ok_and(|db| {
            db.query_row("SELECT 1 FROM journal WHERE launch_key=?1", [key], |_| {
                Ok(())
            })
            .is_ok()
        })
}

fn current_turn(w: &Workspace, key: &str) -> Option<crate::turn_steps::Turn> {
    crate::turn_steps::turn(&*w.history.reader().ok()?, key).ok()?
}

pub fn listen(w: Workspace) -> io::Result<()> {
    let path = w.history.file().with_file_name("replies.sock");
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
        Ok(_) => return Err(io::Error::other("Live reply socket path is not a socket")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    let slots = Arc::new(Semaphore::new(32));
    tokio::spawn(async move {
        let mut source = 0_u64;
        while let Ok((socket, _)) = listener.accept().await {
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                continue;
            };
            source = source.wrapping_add(1);
            let w = w.clone();
            tokio::spawn(async move {
                let _permit = permit;
                read_updates(w, socket, source).await;
            });
        }
    });
    Ok(())
}

async fn read_updates(w: Workspace, socket: UnixStream, source: u64) {
    let mut input = BufReader::new(socket);
    let mut frame = Vec::new();
    let mut launch = None;
    let mut grouped: Option<(i64, String, group_preview::Binding, String)> = None;
    loop {
        frame.clear();
        let got_frame = (&mut input)
            .take(FRAME_LIMIT as u64)
            .read_until(b'\n', &mut frame)
            .await;
        if !matches!(got_frame, Ok(count) if count > 0) || frame.last() != Some(&b'\n') {
            break;
        }
        if let Ok(wake) = serde_json::from_slice::<ReplyWake>(&frame) {
            if wake.reply_wake
                && launch.is_none()
                && grouped.is_none()
                && launch_exists(&w, &wake.key)
            {
                w.drafts.clear_antigravity_draft(&wake.key);
                w.drafts.clear_fast_draft(&wake.key);
                w.history.notify_changed();
                crate::turn_steps::answered(&w, &wake.key);
                crate::bots::desk::kick();
            }
            continue;
        }
        if let Ok(mut update) = serde_json::from_slice::<crate::tool_activity::Frame>(&frame) {
            if launch.is_none()
                && grouped.is_none()
                && update.valid()
                && launch_exists(&w, &update.key)
            {
                let key = update.key.clone();
                let (steps, task) = (update.steps.take(), update.task.take());
                let turn = (steps.is_some() || task.is_some()).then(|| current_turn(&w, &key)).flatten();
                let at = crate::history::now();
                let Ok(mut drafts) = w.drafts.lock() else { break };
                drafts.tools.apply(update, at.max(0) as u64);
                drop(drafts);
                if let Some(turn) = turn {
                    w.drafts.plans(|plans| {
                        if let Some(steps) = steps {
                            plans.native(&key, turn, steps, at);
                        }
                        if let Some(task) = task {
                            plans.native_task(&key, turn, &task, at);
                        }
                    });
                }
                w.drafts.announce();
            }
            break;
        }
        if let Ok(update) = serde_json::from_slice::<HealthUpdate>(&frame) {
            if launch.is_none() && grouped.is_none() && update.codex_health.valid()
                && launch_exists(&w, &update.key)
            {
                let changed = w.drafts.lock().ok().map(|mut drafts| drafts.apply_health(update));
                if changed == Some(true) { w.drafts.announce(); }
                if changed.is_some() { let _ = input.get_mut().write_all(&[0]).await; }
            }
            break;
        }
        if let Ok(update) = serde_json::from_slice::<StepsUpdate>(&frame) {
            if launch.is_none()
                && grouped.is_none()
                && update.valid()
                && launch_exists(&w, &update.key)
                && let Some(turn) = current_turn(&w, &update.key)
            {
                w.drafts
                    .plans(|plans| plans.native(&update.key, turn, update.steps, crate::history::now()));
            }
            break;
        }
        if let Ok(update) = serde_json::from_slice::<claude_preview::Update>(&frame) {
            if launch.is_none()
                && grouped.is_none()
                && update.valid()
                && launch_exists(&w, &update.key)
            {
                let accepted = if let Ok(mut drafts) = w.drafts.lock() {
                    drafts.fast_desk.remove(&update.key);
                    drafts.claude.apply(update);
                    true
                } else {
                    false
                };
                if accepted {
                    w.drafts.announce();
                    let _ = input.get_mut().write_all(&[0]).await;
                }
            }
            break;
        }
        if let Ok(update) = serde_json::from_slice::<group_preview::Update>(&frame) {
            if launch.is_some() || !update.valid() {
                break;
            }
            let group = if let Some((group, key, binding, id)) = &grouped {
                if key != &update.key || binding != &update.group_preview || id != &update.draft_id
                {
                    break;
                }
                *group
            } else {
                let Some(group) =
                    group_preview::group(&w.history, &update.key, &update.group_preview)
                else {
                    break;
                };
                grouped = Some((
                    group,
                    update.key.clone(),
                    update.group_preview.clone(),
                    update.draft_id.clone(),
                ));
                group
            };
            if let Ok(mut drafts) = w.drafts.lock() {
                drafts.group.update(group, source, update);
            }
            continue;
        }
        if grouped.is_some() {
            break;
        }
        let Ok(update) = serde_json::from_slice::<Update>(&frame) else {
            break;
        };
        if update.text.len() > TEXT_LIMIT || !crate::opencode_agent::valid_reply_id(&update.id) {
            break;
        }
        if let Some(launch) = &launch {
            if launch != &update.key {
                break;
            }
        } else {
            if !launch_exists(&w, &update.key) {
                break;
            }
            launch = Some(update.key.clone());
        }
        if let Ok(mut drafts) = w.drafts.lock()
            && drafts
                .streamed
                .get(&update.key)
                .is_none_or(|(previous, _)| *previous <= source)
        {
            drafts.fast_desk.remove(&update.key);
            drafts.streamed.insert(
                update.key,
                (
                    source,
                    Draft {
                        id: update.id,
                        text: update.text,
                    },
                ),
            );
            drop(drafts);
            w.drafts.announce();
        }
    }
    if let Some(launch) = launch
        && let Ok(mut drafts) = w.drafts.lock()
        && drafts
            .streamed
            .get(&launch)
            .is_some_and(|(previous, _)| *previous == source)
    {
        drafts.streamed.remove(&launch);
        drop(drafts);
        w.drafts.announce();
    }
    if let Some((_, _, binding, _)) = grouped
        && let Ok(mut drafts) = w.drafts.lock()
    {
        drafts.group.close(binding.delivery, source);
    }
}

pub fn routes() -> Router<Workspace> {
    Router::new().route("/api/history/{core}/{id}/{created}/draft", get(current))
}

async fn current(
    State(w): State<Workspace>,
    Path((core, id, created)): Path<(String, String, u64)>,
) -> Result<Json<Preview>, StoreError> {
    let empty = {
        let drafts = w.drafts.lock().map_err(|_| StoreError)?;
        drafts.fast_desk.is_empty()
            && drafts.streamed.is_empty()
            && !drafts.claude.visible()
            && drafts.antigravity.is_empty()
            && drafts.tools.is_empty()
            && drafts.plans.is_empty()
    };
    if empty {
        return Ok(Json(Preview::default()));
    }
    Ok(Json(match launch_key(&w.history, &core, &id, created)? {
        Some(key) => w.drafts.preview(&key)?,
        None => Preview::default(),
    }))
}

/// The launch a session belongs to, once its first task has been recorded.
pub(crate) fn launch_key(
    history: &History,
    core: &str,
    address: &str,
    created: u64,
) -> Result<Option<String>, StoreError> {
    Ok(history.reader()?.query_row(
        "SELECT launch_key FROM journal WHERE core_id=?1 AND address=?2 AND created_ms=?3 AND launch_key IS NOT NULL LIMIT 1",
        params![core, address, created],
        |row| row.get(0),
    ).optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::todo_steps::TodoStep;

    const KEY: &str = "00112233445566778899aabbccddeeff";

    #[test]
    fn apply_steps_surfaces_in_preview_and_all_steps_and_clears_on_end() {
        let drafts = Drafts::default();
        let initial = drafts.preview(KEY).unwrap();
        assert!(initial.steps.is_empty());
        let serialized = serde_json::to_value(&initial).unwrap();
        assert!(serialized.get("steps").is_none());

        let steps = vec![
            TodoStep {
                title: "Audit schema".into(),
                status: "done".into(),
            },
            TodoStep {
                title: "Implement endpoint".into(),
                status: "in_progress".into(),
            },
        ];
        drafts.apply_steps(KEY, steps.clone());

        let preview = drafts.preview(KEY).unwrap();
        assert_eq!(preview.steps, steps);
        let serialized = serde_json::to_value(&preview).unwrap();
        assert_eq!(serialized["steps"].as_array().unwrap().len(), 2);

        let all = drafts.all_steps();
        assert_eq!(all, vec![(KEY.to_owned(), steps.clone())]);

        // Clearing via empty vec removes the entry.
        drafts.apply_steps(KEY, Vec::new());
        assert!(drafts.preview(KEY).unwrap().steps.is_empty());
        assert!(drafts.all_steps().is_empty());

        // Re-apply and verify ended_tool_calls clears steps too.
        drafts.apply_steps(KEY, steps);
        assert_eq!(drafts.all_steps().len(), 1);
        let _ = drafts.ended_tool_calls(KEY).unwrap();
        assert!(drafts.all_steps().is_empty());
    }

    #[test]
    fn a_launch_gets_on_with_new_words_tool_calls_and_replies_but_not_with_a_spinner() {
        let tool = |phase: &str| -> crate::tool_activity::Frame {
            serde_json::from_value(serde_json::json!({
                "key":KEY,"activity":{"phase":phase,"tool":"shell","detail":"cargo test","call":"1"}
            }))
            .unwrap()
        };
        let drafts = Drafts::default();
        let got_on = |reply, screen| drafts.got_on(KEY, reply, screen).unwrap();
        assert!(got_on(None, Some("⠋ Thinking (59s · 3.1k tokens)")), "the first look");
        assert!(!got_on(None, Some("⠙ Thinking (1m 4s · 3.2k tokens)")), "a spinner, a timer and a count");
        assert!(!got_on(None, None), "a screen that cannot be read");
        assert!(!got_on(None, Some("⠹ Thinking (1m 6s · 3.2k tokens)")), "the same screen after it");
        assert!(got_on(None, Some("⠹ Running the tests (1m 8s)")));

        let screen = Some("⠹ Running the tests (2m 8s)");
        drafts.apply_tool_at(tool("started"), 1_000);
        assert!(got_on(None, screen), "a tool call started");
        assert!(!got_on(None, screen));
        drafts.apply_tool_at(tool("finished"), 2_000);
        assert!(got_on(None, screen), "a tool call ended");
        drafts.set_agent_draft(KEY, "1", "The tests");
        assert!(got_on(None, screen), "the reply so far");
        assert!(got_on(Some(7), screen), "a saved reply");
        assert!(!got_on(Some(7), screen));
        // What the Fast Front Desk says is not the agent's work.
        drafts.set_fast_draft(KEY, "2", "On it.");
        assert!(!got_on(Some(7), screen));
    }

    #[test]
    fn steps_update_validates_key_and_steps() {
        let valid = StepsUpdate {
            key: KEY.into(),
            steps: vec![TodoStep {
                title: "Ship".into(),
                status: "pending".into(),
            }],
        };
        assert!(valid.valid());

        let bad_key = StepsUpdate {
            key: "short".into(),
            steps: valid.steps.clone(),
        };
        assert!(!bad_key.valid());

        let bad_status = StepsUpdate {
            key: KEY.into(),
            steps: vec![TodoStep {
                title: "Ship".into(),
                status: "unknown".into(),
            }],
        };
        assert!(!bad_status.valid());
    }

    #[test]
    fn apply_antigravity_draft_surfaces_in_preview_yields_to_streamed_and_clears_on_end() {
        let drafts = Drafts::default();
        assert!(drafts.preview(KEY).unwrap().draft.is_none());

        drafts.apply_antigravity_draft(KEY, "agy-turn-1".into(), "Checking logs now...".into());
        let preview = drafts.preview(KEY).unwrap();
        assert_eq!(
            preview.draft.as_ref().map(|d| (d.id.as_str(), d.text.as_str())),
            Some(("agy-turn-1", "Checking logs now..."))
        );

        // Streamed provider draft takes precedence if present.
        drafts.set_agent_draft(KEY, "codex-1", "Codex reply");
        assert_eq!(
            drafts.preview(KEY).unwrap().draft.as_ref().map(|d| d.text.as_str()),
            Some("Codex reply")
        );

        // Clearing via clear_antigravity_draft or ended_tool_calls removes the entry.
        drafts.clear_antigravity_draft(KEY);
        drafts.apply_antigravity_draft(KEY, "agy-turn-2".into(), "Second draft".into());
        let _ = drafts.ended_tool_calls(KEY).unwrap();
        assert!(drafts.lock().unwrap().antigravity.is_empty());
    }
}
