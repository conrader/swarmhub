//! One agent session as a stream of Server-Sent Events, so a client follows a turn without polling.
//!
//! `GET /api/agents/{address}/{created_ms}/events` answers with a `snapshot` and then sends what changes: saved
//! rows (`history`), the reply so far (`draft`, `draft_append`), tool calls (`tool`), the turn's list of steps
//! (`steps`, `plan`), the agent's state and status (`agent`) and its running helpers (`helpers`). Everything is read from the same places as the polling routes
//! (`/api/history/…`, `…/draft`, `/api/workspace`, `…/helpers`), so both show the same ids and the same `seq`.
//!
//! A stream holds no queue of changes. It is woken when something may have changed, reads the current state and
//! sends the difference from what it sent before. A slow reader therefore gets fewer, larger updates, the hooks
//! that report text and tool calls never wait for a reader, and a stream's memory stays within what it last sent.

use crate::{
    AgentView, ApiError, Workspace,
    core::{self, Failure},
    helpers,
    history::{Page, StoreError},
    live_reply::{self, Draft},
    todo_steps::TodoStep,
    tool_activity::Call,
    turn_steps::View,
};
use axum::{
    Router,
    extract::{Path, Query, State},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Notify, Semaphore, SemaphorePermit, mpsc},
    task::JoinHandle,
    time::{MissedTickBehavior, interval, sleep, timeout},
};

/// Open streams, for all agents together. Each holds one task, two subscriptions to Core and what it last sent.
const STREAMS: usize = 48;
static OPEN: Semaphore = Semaphore::const_new(STREAMS);
/// Events waiting for a reader. A full queue makes the stream wait, not grow.
const QUEUE: usize = 16;
/// A reader that takes nothing for this long is gone.
const STALLED: Duration = Duration::from_secs(60);
const HEARTBEAT: Duration = Duration::from_secs(15);
/// Everything is read again this often, in case a wake-up was missed or the reply so far went stale.
const RECHECK: Duration = Duration::from_secs(5);
/// The same, for a Core without `events.subscribe`: the agent's status is then only learned by asking.
const RECHECK_WITHOUT_CORE_EVENTS: Duration = Duration::from_secs(1);
/// A change in Core often comes as several events; read once for all of them.
const SETTLE: Duration = Duration::from_millis(50);
/// After the agent's program ended, its hook may still save the last reply.
const LAST_REPLY: Duration = Duration::from_secs(2);
/// Pages of 30 rows read to reach `after`, and to catch up when many rows were written at once.
const PAGES: usize = 8;

pub fn routes() -> Router<Workspace> {
    Router::new().route("/api/agents/{id}/{created}/events", get(follow))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resume {
    /// The newest saved row the reader already has. Only rows after it are sent.
    after: Option<i64>,
}

async fn follow(
    State(w): State<Workspace>,
    Path((address, created)): Path<(String, u64)>,
    Query(resume): Query<Resume>,
) -> Result<Response, ApiError> {
    let permit = OPEN.try_acquire().map_err(|_| {
        ApiError::TooMany("Too many live connections are open. Close one, or read the session with the history routes.")
    })?;
    let hello = if crate::sessions::is_holder_session(&w.history, &address, created).await {
        core::Hello::recorded(w.session_core_id(&address, created).await?)
    } else {
        w.core.identify().await?
    };
    let agent = w.agent(&address, created).await?;
    // Fast read-only check via `reader()`: when the launch is already recovered and linked
    // (the 99.9% hot path), skip the global SQLite writer mutex completely. If recovery or
    // linking is actually needed, run it in the background so SSE headers flush immediately.
    let (needs_recover, needs_link) = {
        let history = w.history.clone();
        let core_id = hello.core.id.clone();
        let agent_check = agent.clone();
        tokio::task::spawn_blocking(move || history.launch_bookkeeping_needed(&core_id, &agent_check))
            .await
            .map_err(|_| StoreError)??
    };
    if needs_recover || needs_link {
        let history = w.history.clone();
        let core_id = hello.core.id.clone();
        let agent_fix = agent.clone();
        tokio::task::spawn_blocking(move || {
            if needs_recover {
                let _ = history.recover_launch(&core_id, &agent_fix);
            }
            if needs_link {
                let _ = history.link_profile(&core_id, &agent_fix);
            }
            history.notify_changed();
        });
    }
    let (queue, events) = mpsc::channel(QUEUE);
    let stream = Stream {
        core_events: hello.supports("events.subscribe"),
        core_id: hello.core.id.clone(),
        hello,
        address,
        created,
        key: None,
        journal: None,
        rows: BTreeMap::new(),
        draft: None,
        tools: Vec::new(),
        steps: Vec::new(),
        plan: None,
        agent: Value::Null,
        helpers: Value::Null,
        helper_failures: 0,
        codex_child_revision: 0,
        queue,
        w,
    };
    tokio::spawn(stream.run(resume.after, agent, permit));
    let events = futures_util::stream::unfold(events, |mut events| async move {
        events
            .recv()
            .await
            .map(|event| (Ok::<_, Infallible>(event), events))
    });
    Ok(Sse::new(events)
        .keep_alive(KeepAlive::new().interval(HEARTBEAT).text("heartbeat"))
        .into_response())
}

/// The reader is gone, or the session is: either way the stream is over.
struct Over;

/// A saved row as it goes to the reader, with a hash to tell later whether it changed.
struct Row {
    id: i64,
    hash: u64,
    text: String,
}

#[derive(Serialize)]
struct Snapshot<'a> {
    core: &'a str,
    address: &'a str,
    created_ms: u64,
    agent: &'a Value,
    /// Saved rows after `after`, oldest first; `before` is set when older ones were left out.
    history: Page,
    draft: &'a Option<Draft>,
    tools: &'a [Call],
    /// The running turn's list, as the draft route has it.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    steps: &'a [TodoStep],
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: &'a Option<View>,
    /// `null` until the session's first task is recorded.
    helpers: &'a Value,
}

struct Stream {
    w: Workspace,
    hello: core::Hello,
    core_events: bool,
    core_id: String,
    address: String,
    created: u64,
    /// The session's launch, which the reply so far, the tool calls and the helpers are kept under.
    key: Option<String>,
    /// The journal's signature when the rows were last read.
    journal: Option<i64>,
    /// The newest saved rows and a hash of each as it was sent, to tell a new or changed row from a known one.
    rows: BTreeMap<i64, u64>,
    draft: Option<Draft>,
    /// `seq` and whether its end was sent.
    tools: Vec<(u64, bool)>,
    steps: Vec<TodoStep>,
    plan: Option<View>,
    agent: Value,
    helpers: Value,
    helper_failures: u8,
    codex_child_revision: i64,
    queue: mpsc::Sender<Event>,
}

/// Core's events for this agent and for its helpers, ended with the stream.
struct CoreEvents(JoinHandle<()>, JoinHandle<()>);

impl Drop for CoreEvents {
    fn drop(&mut self) {
        self.0.abort();
        self.1.abort();
    }
}

fn follow_core(core: core::Core, filter: Value, changed: Arc<Notify>) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            core.follow(filter.clone(), &changed).await;
            // Core went away or is busy. It announces nothing meanwhile; the stream's own rereading covers that.
            sleep(RECHECK).await;
        }
    })
}

fn hashed(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn event(name: &str, data: &impl Serialize) -> Event {
    // serde_json escapes every line break, which is all an event's data must not contain.
    Event::default()
        .event(name)
        .data(serde_json::to_string(data).unwrap_or_else(|_| "null".into()))
}

/// What to send for the reply so far: nothing, the added text with where it starts, or the whole text again.
fn draft_change(sent: &Option<Draft>, now: &Option<Draft>) -> Option<(&'static str, Value)> {
    match (sent, now) {
        (None, None) => None,
        (Some(sent), Some(now)) if sent == now => None,
        (Some(sent), Some(now))
            if sent.id == now.id
                && now.text.len() > sent.text.len()
                && now.text.starts_with(&sent.text) =>
        {
            // Both are whole strings, so the cut never falls inside a character.
            Some((
                "draft_append",
                json!({"id":now.id,"offset":sent.text.len(),"text":now.text[sent.text.len()..]}),
            ))
        }
        (_, now) => Some(("draft", json!(now))),
    }
}

impl Stream {
    async fn run(
        mut self,
        after: Option<i64>,
        agent: core::Terminal,
        _permit: SemaphorePermit<'static>,
    ) {
        let _ = self.follow(after, agent).await;
    }

    async fn send(&self, event: Event) -> Result<(), Over> {
        match timeout(STALLED, self.queue.send(event)).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(Over),
        }
    }

    async fn follow(&mut self, after: Option<i64>, agent: core::Terminal) -> Result<(), Over> {
        // Listen before the first reading, so nothing falls between the snapshot and the first event.
        let mut live = self.w.drafts.changes();
        let mut journal = self.w.history.changes();
        let (own, children) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let _core_events = self.core_events.then(|| {
            CoreEvents(
                follow_core(
                    self.w.core.clone(),
                    json!({"terminal":self.address}),
                    own.clone(),
                ),
                follow_core(
                    self.w.core.clone(),
                    json!({"children_of":self.address}),
                    children.clone(),
                ),
            )
        });
        let mut recheck = interval(if self.core_events {
            RECHECK
        } else {
            RECHECK_WITHOUT_CORE_EVENTS
        });
        recheck.set_missed_tick_behavior(MissedTickBehavior::Delay);
        recheck.tick().await;

        let running = agent.state == "live";
        self.snapshot(after, &agent).await?;
        drop(agent);
        if !running {
            return self.end("ended").await;
        }
        loop {
            let (mut agent_changed, mut helpers_changed) = (false, false);
            tokio::select! {
                () = self.queue.closed() => return Err(Over),
                changed = live.changed() => if changed.is_err() { return Err(Over) },
                changed = journal.changed() => {
                    if changed.is_err() { return Err(Over); }
                    if let Some(key) = self.key.as_ref() {
                        let revision = self.w.history.reader().ok().and_then(|db| db.query_row(
                            "SELECT coalesce(sum(c.revision),0) FROM native_children c JOIN journal p ON p.id=c.launch WHERE p.launch_key=?1",
                            [key], |r| r.get::<_,i64>(0)).ok());
                        if let Some(revision) = revision {
                            helpers_changed = self.codex_child_revision != revision;
                            self.codex_child_revision = revision;
                        }
                    }
                },
                () = own.notified() => { sleep(SETTLE).await; agent_changed = true }
                () = children.notified() => { sleep(SETTLE).await; helpers_changed = true }
                _ = recheck.tick() => { agent_changed = true; helpers_changed = self.helper_failures > 0 || !self.no_helpers() }
            }
            // Saved rows go first: the hook saves the reply before the reply so far is cleared, and a reader
            // must not see the text vanish before the row that replaces it.
            helpers_changed |= self.saved_rows().await?;
            self.live().await?;
            if agent_changed && !self.agent().await? {
                sleep(LAST_REPLY).await;
                self.saved_rows().await?;
                self.live().await?;
                return self.end("ended").await;
            }
            if helpers_changed {
                self.helpers().await?;
            }
        }
    }

    async fn end(&self, reason: &str) -> Result<(), Over> {
        self.send(event("end", &json!({"reason":reason}))).await?;
        Err(Over)
    }

    fn no_helpers(&self) -> bool {
        self.helpers["helpers"]
            .as_array()
            .is_some_and(|helpers| helpers.is_empty())
            && !self.helpers["gemini_threads"].as_array().is_some_and(|threads|
                threads.iter().any(|child| child["state"] == "working"))
    }

    fn find_launch(&mut self) -> Result<(), StoreError> {
        if self.key.is_none() {
            self.key = live_reply::launch_key(
                &self.w.history,
                &self.core_id,
                &self.address,
                self.created,
            )?;
        }
        Ok(())
    }

    async fn view(&self, agent: &core::Terminal) -> Result<Value, StoreError> {
        let background_only = crate::background_only(&self.w, agent).await;
        crate::background_commands::refresh(&self.w, agent).await;
        let parent = helpers::parents(&self.w.history, &self.core_id, std::slice::from_ref(agent))?
            .into_values()
            .next()
            .flatten();
        let mut view = AgentView::new(&self.w, &self.hello, agent, parent);
        view.background_only = background_only;
        serde_json::to_value(view).map_err(|_| StoreError)
    }

    async fn listing(&self) -> Option<Value> {
        let parent = helpers::ParentRef {
            address: self.address.clone(),
            created_ms: self.created,
        };
        let listing = helpers::listing(&self.w, self.core_id.clone(), self.key.as_deref()?, parent, true)
            .await
            .ok()?;
        serde_json::to_value(listing).ok()
    }

    /// The session's newest rows as they are sent: one page, or with `after` every page back to that row.
    /// The page that is returned holds only the rows after `after`.
    fn rows_after(&self, after: Option<i64>) -> Result<(Page, Vec<Row>), StoreError> {
        let (mut items, mut before) = (Vec::new(), None);
        for _ in 0..PAGES {
            let mut page = self
                .w
                .history
                .page(&self.core_id, &self.address, self.created, before)?
                .with_markup();
            before = page.before;
            page.items.append(&mut items);
            items = page.items;
            let reached =
                after.is_none_or(|after| items.first().is_none_or(|item| item.id() <= after));
            if reached || before.is_none() {
                break;
            }
        }
        let mut rows = Vec::with_capacity(items.len());
        for item in &items {
            let text = serde_json::to_string(item).map_err(|_| StoreError)?;
            rows.push(Row {
                id: item.id(),
                hash: hashed(&text),
                text,
            });
        }
        if let Some(after) = after {
            let known = items.iter().take_while(|item| item.id() <= after).count();
            // With `after` reached, the reader has every older row: nothing is left out.
            if known > 0 {
                before = None;
            }
            items.drain(..known);
        }
        Ok((
            Page {
                items,
                before,
                more: None,
            },
            rows,
        ))
    }

    async fn snapshot(&mut self, after: Option<i64>, agent: &core::Terminal) -> Result<(), Over> {
        self.find_launch().map_err(|_| Over)?;
        self.journal = self.w.history.signature().ok();
        let (history, sent) = self.rows_after(after).map_err(|_| Over)?;
        self.rows = sent.into_iter().map(|row| (row.id, row.hash)).collect();
        let preview = match &self.key {
            Some(key) => self.w.drafts.preview(key).map_err(|_| Over)?,
            None => live_reply::Preview::default(),
        };
        self.tools = preview
            .tools
            .iter()
            .map(|call| (call.seq(), call.finished()))
            .collect();
        self.draft = preview.draft;
        self.steps = preview.steps;
        self.plan = preview.plan;
        self.agent = self.view(agent).await.map_err(|_| Over)?;
        self.helpers = self.listing().await.unwrap_or(Value::Null);
        self.send(event(
            "snapshot",
            &Snapshot {
                core: &self.core_id,
                address: &self.address,
                created_ms: self.created,
                agent: &self.agent,
                history,
                draft: &self.draft,
                tools: &preview.tools,
                steps: &self.steps,
                plan: &self.plan,
                helpers: &self.helpers,
            },
        ))
        .await?;
        match after {
            Some(after) => self.withdraw(after, |_| true).await,
            None => Ok(()),
        }
    }

    /// Sends the rows up to `through` that a quiet turn took out of the conversation and that the reader may hold
    /// from before (`held`), without their text: a chat shows nothing for such a row.
    async fn withdraw(&self, through: i64, held: impl Fn(i64) -> bool) -> Result<(), Over> {
        let rows = self.w.history.read_snapshot(|db| {
            crate::history::History::withdrawn(db, &self.core_id, &self.address, self.created, through)
        });
        for row in rows.unwrap_or_default().iter().filter(|row| held(row.id())) {
            self.send(event("history", row)).await?;
        }
        Ok(())
    }

    /// Sends the rows that are new or changed since they were last sent. Says whether the journal had moved.
    async fn saved_rows(&mut self) -> Result<bool, Over> {
        let Ok(signature) = self.w.history.signature() else {
            return Ok(false);
        };
        if self.journal == Some(signature) {
            return Ok(false);
        }
        if self.find_launch().is_err() {
            return Ok(false);
        }
        // Rows up to the oldest one still remembered may have changed (a task's delivery state, a reaction).
        let oldest = self.rows.keys().next().map_or(0, |id| id - 1);
        let Ok((_, rows)) = self.rows_after(Some(oldest)) else {
            return Ok(false);
        };
        self.journal = Some(signature);
        for row in &rows {
            if self.rows.get(&row.id) != Some(&row.hash) {
                self.send(Event::default().event("history").data(&row.text))
                    .await?;
            }
        }
        // A check-in is sent when it is typed. Its answer may then say that there is nothing to show.
        let gone: Vec<i64> =
            self.rows.keys().copied().filter(|id| !rows.iter().any(|row| row.id == *id)).collect();
        if let Some(&through) = gone.last() {
            self.withdraw(through, |id| gone.contains(&id)).await?;
        }
        // Remember the newest page only; an older row's later change is read with the history route.
        let keep = rows.len().saturating_sub(30);
        self.rows = rows
            .into_iter()
            .skip(keep)
            .map(|row| (row.id, row.hash))
            .collect();
        Ok(true)
    }

    /// Sends what changed in the reply so far and in the tool calls.
    async fn live(&mut self) -> Result<(), Over> {
        let Some(key) = &self.key else {
            return Ok(());
        };
        let Ok(preview) = self.w.drafts.preview(key) else {
            return Ok(());
        };
        // Provider updates arrive independently of Core's terminal status.
        let health = self.w.drafts.codex_health(key);
        if !health.is_empty() {
            let health = serde_json::to_value(health).map_err(|_| Over)?;
            if self.agent["codex_health"] != health {
                self.agent["codex_health"] = health;
                self.send(event("agent", &self.agent)).await?;
            }
        }
        for call in &preview.tools {
            let known = self.tools.iter().find(|(seq, _)| *seq == call.seq());
            if known.is_none_or(|(_, finished)| *finished != call.finished()) {
                self.send(event("tool", call)).await?;
            }
        }
        self.tools = preview
            .tools
            .iter()
            .map(|call| (call.seq(), call.finished()))
            .collect();
        // `steps` is what apps read that do not know `plan`. An empty list and `null` end it.
        if self.plan != preview.plan {
            self.send(event("plan", &preview.plan)).await?;
            self.plan = preview.plan;
        }
        if self.steps != preview.steps {
            self.send(event("steps", &preview.steps)).await?;
            self.steps = preview.steps;
        }
        if let Some((name, change)) = draft_change(&self.draft, &preview.draft) {
            self.send(event(name, &change)).await?;
            self.draft = preview.draft;
        }
        Ok(())
    }

    /// Sends the agent when its state or status changed. `false` once its program has ended.
    async fn agent(&mut self) -> Result<bool, Over> {
        let agent = match self.w.agent(&self.address, self.created).await {
            // The holder reports no status. The session's transport knows whether a turn runs.
            Ok(agent) if agent.is_holder() => {
                crate::dispatch::structured::reconcile_terminal(&self.w.history, agent)
            }
            Ok(agent) => agent,
            Err(Failure::Missing) => return self.end("gone").await.map(|()| false),
            Err(Failure::Rejected(kind, _)) if kind == "not_found" => {
                return self.end("gone").await.map(|()| false);
            }
            // Core is restarting or busy: the agent may be fine, so ask again later.
            Err(_) => return Ok(true),
        };
        let view = self.view(&agent).await;
        if let Ok(view) = view
            && view != self.agent
        {
            self.send(event("agent", &view)).await?;
            self.agent = view;
        }
        Ok(agent.state == "live")
    }

    async fn helpers(&mut self) -> Result<(), Over> {
        let read = self.listing().await;
        if let Some(listing) = helper_update(read, &mut self.helper_failures)
            && listing != self.helpers
        {
            self.send(event("helpers", &listing)).await?;
            self.helpers = listing;
        }
        Ok(())
    }
}

// Older clients clear their rows on null. Tolerate transient failures just as the app poll does.
fn helper_update(listing: Option<Value>, failures: &mut u8) -> Option<Value> {
    if listing.is_some() {
        *failures = 0;
        return listing;
    }
    *failures = failures.saturating_add(1);
    (*failures >= 5).then_some(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn codex_provider_health_wakes_chat_stream_and_survives_a_new_subscriber() {
        use crate::steer_turn_tests::{spawn_mock_core, test_workspace};
        use futures_util::StreamExt;
        use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::UnixStream};

        let (root, history) = crate::bots::testing::journal(&["Main"]);
        let key = crate::bots::testing::session(&history, "Main", "t1");
        let core = root.path().join("core.sock");
        let (_, _, core_task) = spawn_mock_core(&core, json!({
            "address":"t1","created_ms":1,"name":"Main","state":"live","template":"fixture",
            "status":{"state":"working"},"labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }));
        let workspace = test_workspace(core, history.clone());
        live_reply::listen(workspace.clone()).unwrap();
        let subscribe = || async {
            follow(State(workspace.clone()), Path(("t1".into(), 1)), Query(Resume { after: None }))
                .await.unwrap().into_body().into_data_stream()
        };
        let mut events = subscribe().await;
        let snapshot = timeout(Duration::from_secs(3), events.next()).await.unwrap().unwrap().unwrap();
        assert!(String::from_utf8_lossy(&snapshot).contains("event: snapshot"));
        let reference = "0b0c3f1e-1111-4222-8333-944455556666";
        let update = json!({"key":key,"codex_health":{"reference":reference,"state":"reconnecting","attempt":[1,5]}});
        let mut socket = UnixStream::connect(history.file().with_file_name("replies.sock")).await.unwrap();
        socket.write_all(format!("{update}\n").as_bytes()).await.unwrap();
        assert_eq!(socket.read_u8().await.unwrap(), 0);

        let event = timeout(Duration::from_secs(3), events.next()).await.unwrap().unwrap().unwrap();
        let event = String::from_utf8_lossy(&event);
        assert!(event.contains("event: agent") && event.contains(reference) && event.contains("reconnecting"), "{event}");
        let mut resumed = subscribe().await;
        let snapshot = timeout(Duration::from_secs(3), resumed.next()).await.unwrap().unwrap().unwrap();
        let snapshot = String::from_utf8_lossy(&snapshot);
        assert!(snapshot.contains("event: snapshot") && snapshot.contains(reference) && snapshot.contains("reconnecting"), "{snapshot}");
        core_task.abort();
    }

    /// Whether the stream sent the row with this id without a text.
    fn blank(seen: &str, id: i64) -> bool {
        seen.split("\n\n").any(|event| {
            event.contains("event: history") && event.contains(&format!("\"id\":{id},")) && event.contains("\"text\":\"\"")
        })
    }

    #[tokio::test]
    async fn a_check_in_with_nothing_to_report_is_taken_back_from_an_open_chat() {
        use crate::steer_turn_tests::{spawn_mock_core, test_workspace};
        use futures_util::StreamExt;

        let (root, history) = crate::bots::testing::journal(&["Atlas"]);
        let key = crate::bots::testing::session(&history, "Atlas", "t1");
        crate::history::publish_reply(history.file(), &key, "Agent", "Hello.", None).unwrap();
        let check_in = || -> i64 {
            let db = history.db().unwrap();
            let task: i64 = db
                .query_row(
                    "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
                     VALUES('core','t1',42,'atlas-atlas','task','sent','[Planned check-in #7, from SwarmHub] Look.',1,'system')
                     RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO bot_outbox(bot,text,cause,checkin,quiet,state,created_ms,give_up_ms,typed_ms,task)
                 VALUES('atlas-id','Look.','checkin',7,1,'typed',1,2,1,?1)",
                [task],
            )
            .unwrap();
            task
        };
        let answer = || {
            crate::history::publish_reply(history.file(), &key, "Agent", "NOTHING TO REPORT", None).unwrap();
            history.notify_changed();
        };
        // One turn ended while the chat was closed: the app has its task from before.
        let first = check_in();
        answer();
        let second = check_in();

        let core = root.path().join("core.sock");
        let (_, _, core_task) = spawn_mock_core(&core, json!({
            "address":"t1","created_ms":42,"name":"Atlas","state":"live","template":"fixture",
            "status":{"state":"working"},"labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }));
        let workspace = test_workspace(core, history.clone());
        let mut events = follow(State(workspace), Path(("t1".into(), 42)), Query(Resume { after: Some(first) }))
            .await.unwrap().into_body().into_data_stream();
        let mut seen = String::new();
        while !blank(&seen, first) {
            let event = timeout(Duration::from_secs(5), events.next()).await.expect("the first is taken back");
            seen.push_str(&String::from_utf8_lossy(&event.unwrap().unwrap()));
        }
        assert!(seen.contains("event: snapshot") && seen.contains("Planned check-in"), "{seen}");
        assert!(!blank(&seen, second), "it waits for its answer: {seen}");
        answer();
        while !blank(&seen, second) {
            let event = timeout(Duration::from_secs(5), events.next()).await.expect("the second is taken back");
            seen.push_str(&String::from_utf8_lossy(&event.unwrap().unwrap()));
        }
        assert!(!seen.contains("NOTHING TO REPORT"), "{seen}");
        core_task.abort();
    }

    #[tokio::test]
    async fn steps_reach_an_open_stream_and_move_to_the_answer_when_the_turn_ends() {
        use crate::steer_turn_tests::{spawn_mock_core, test_workspace};
        use futures_util::StreamExt;
        use tokio::{io::AsyncWriteExt, net::UnixStream};

        let (root, history) = crate::bots::testing::journal(&["Atlas"]);
        let key = crate::bots::testing::session(&history, "Atlas", "t1");
        let core = root.path().join("core.sock");
        let (_, _, core_task) = spawn_mock_core(&core, json!({
            "address":"t1","created_ms":42,"name":"Atlas","state":"live","template":"fixture",
            "status":{"state":"working"},"labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }));
        let w = test_workspace(core, history.clone());
        live_reply::listen(w.clone()).unwrap();
        let mut events = follow(State(w.clone()), Path(("t1".into(), 42)), Query(Resume { after: None }))
            .await.unwrap().into_body().into_data_stream();
        let mut until = async |wanted: &str| {
            let mut seen = String::new();
            while !seen.contains(wanted) {
                let next = timeout(Duration::from_secs(5), events.next()).await;
                seen.push_str(&String::from_utf8_lossy(&next.expect(wanted).unwrap().unwrap()));
            }
            seen
        };
        until("event: snapshot").await;
        let change = |value: Value| serde_json::from_value::<crate::turn_steps::Change>(value).unwrap();
        let list = change(json!({"intro":"You get a report.","steps":["Collect","Compare","Write"]}));
        crate::turn_steps::command(&w, &key, &list).unwrap();
        // Apps that know only `steps` see the same list.
        let seen = until("event: steps").await;
        assert!(seen.contains("event: plan") && seen.contains(r#""status":"in_progress""#), "{seen}");
        assert!(seen.contains("You get a report.") && seen.contains(r#""state":"live""#), "{seen}");

        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,reply_for)
                 VALUES('core','t1',42,'agent','reply','received','Here it is.',1,?1)", [&key]).unwrap();
            db.execute("DELETE FROM session_active_task", []).unwrap();
        }
        let mut socket = UnixStream::connect(history.file().with_file_name("replies.sock")).await.unwrap();
        socket.write_all(format!("{}\n", json!({"key":key,"reply_wake":true})).as_bytes()).await.unwrap();
        let seen = until("data: []").await;
        assert!(seen.contains("event: plan\ndata: null") && seen.contains("event: steps"), "{seen}");
        let page = serde_json::to_string(&history.page("core", "t1", 42, None).unwrap()).unwrap();
        assert!(page.contains(r#""state":"ended""#) && page.contains(r#""status":"unfinished""#), "{page}");
        core_task.abort();
    }

    #[test]
    fn helper_updates_distinguish_transient_failure_from_empty_and_unavailable() {
        let mut failures = 0;
        let empty = json!({ "helpers": [] });
        for _ in 0..4 { assert_eq!(helper_update(None, &mut failures), None); }
        assert_eq!(helper_update(Some(empty.clone()), &mut failures), Some(empty));
        for _ in 0..4 { assert_eq!(helper_update(None, &mut failures), None); }
        assert_eq!(helper_update(None, &mut failures), Some(Value::Null));
    }

    fn draft(id: &str, text: &str) -> Option<Draft> {
        Some(Draft {
            id: id.into(),
            text: text.into(),
        })
    }

    #[test]
    fn a_growing_reply_is_sent_as_additions_and_a_replaced_one_whole() {
        assert_eq!(draft_change(&None, &None), None);
        assert_eq!(draft_change(&draft("a", "One"), &draft("a", "One")), None);
        assert_eq!(
            draft_change(&None, &draft("a", "Zürich")),
            Some(("draft", json!({"id":"a","text":"Zürich"})))
        );
        // The offset counts the UTF-8 bytes of the text the reader already has: "Zürich" is seven.
        assert_eq!(
            draft_change(&draft("a", "Zürich"), &draft("a", "Zürich is")),
            Some(("draft_append", json!({"id":"a","offset":7,"text":" is"})))
        );
        // Another message, or text that no longer starts the same way, replaces what the reader has.
        for (sent, now) in [
            (draft("a", "One"), draft("b", "One two")),
            (draft("a", "One"), draft("a", "Two")),
            (draft("a", "One two"), draft("a", "One")),
        ] {
            assert_eq!(draft_change(&sent, &now), Some(("draft", json!(now))));
        }
        assert_eq!(
            draft_change(&draft("a", "One"), &None),
            Some(("draft", Value::Null))
        );
    }

    #[test]
    fn launch_bookkeeping_fast_path_skips_writer_lock_and_detects_missing_recovery() {
        let scratch = tempfile::tempdir().unwrap();
        let history = crate::history::History::open_at(&scratch.path().join("workspace")).unwrap();
        let make_terminal = |key: &str, address: &str, created_ms: u64| -> core::Terminal {
            serde_json::from_value(json!({
                "address": address,
                "created_ms": created_ms,
                "name": "alpha",
                "state": "live",
                "template": "codex-default",
                "labels": { "swarmhub.launch": key }
            }))
            .unwrap()
        };

        // Case 1: Already recovered and profile-linked launch.
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,launch_template)
                 VALUES ('lk-ready','core-1','t-ready',100,'alpha','task','sent','hi',1000,'codex-default')",
                [],
            )
            .unwrap();
        }
        let ready = make_terminal("lk-ready", "t-ready", 100);
        // Hold the global SQLite writer mutex: the read-only fast path must NOT deadlock or block!
        let _writer_guard = history.db().unwrap();
        assert_eq!(
            history.launch_bookkeeping_needed("core-1", &ready).unwrap(),
            (false, false),
            "already-recovered and linked launch must skip writer mutex completely"
        );
        drop(_writer_guard);

        // Case 2: Unconfirmed launch missing address/created_ms and launch_template.
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal (launch_key,core_id,agent,kind,state,text,at_ms)
                 VALUES ('lk-unconfirmed','core-1','alpha','task','unconfirmed','hi',2000)",
                [],
            )
            .unwrap();
        }
        let unconfirmed = make_terminal("lk-unconfirmed", "t-new", 200);
        assert_eq!(
            history.launch_bookkeeping_needed("core-1", &unconfirmed).unwrap(),
            (true, true),
            "unconfirmed launch with template must trigger background recovery and profile linking"
        );
        history.recover_launch("core-1", &unconfirmed).unwrap();
        history.link_profile("core-1", &unconfirmed).unwrap();
        assert_eq!(
            history.launch_bookkeeping_needed("core-1", &unconfirmed).unwrap(),
            (false, false),
            "once recovered and linked, subsequent SSE connects must hit the fast path"
        );
    }
}
