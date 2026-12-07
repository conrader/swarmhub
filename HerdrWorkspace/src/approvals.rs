use crate::{
    Workspace,
    agent::read_input,
    approval_rules::{ExactRead, Rules},
    history::{History, StoreError, now},
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use std::io::{Read, Write};
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::{fs::FileTypeExt, net::UnixStream as BlockingStream},
    path::{Path as FilePath, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::oneshot,
    time::timeout,
};

const MAX_MESSAGE: usize = 48 * 1024;
const MAX_PENDING: usize = 24;
const WAIT: Duration = Duration::from_secs(45);

#[derive(Clone, Default)]
pub struct Desk {
    pending: Arc<Mutex<BTreeMap<i64, Pending>>>,
    rules: Arc<Mutex<Rules>>,
}

struct Pending {
    info: Review,
    launch: String,
    every_tool: bool,
    until: Instant,
    answer: Option<oneshot::Sender<Decision>>,
}

pub(crate) struct ChildApproval {
    pub id: i64,
    pub helper_name: String,
    pub tool: String,
    pub provider: &'static str,
    pub cwd: String,
    pub arguments: String,
}

#[derive(Serialize)]
pub(crate) struct ApprovalSummary {
    id: i64,
    agent: String,
    provider: &'static str,
    tool: String,
    terminal: Option<(String, String, u64)>,
    model: Option<String>,
}

impl Desk {
    pub(crate) fn waits_on(&self, key: &str) -> Result<bool, StoreError> {
        Ok(self.pending.lock().map_err(|_| StoreError)?.values()
            .any(|item| item.launch == key && item.answer.is_some() && Instant::now() < item.until))
    }

    pub(crate) fn summary(&self, history: &History) -> Result<Vec<ApprovalSummary>, StoreError> {
        let pending = self
            .pending
            .lock()
            .map_err(|_| StoreError)?
            .values()
            .filter(|item| item.answer.is_some() && Instant::now() < item.until)
            .map(|item| {
                (
                    ApprovalSummary {
                        id: item.info.id,
                        agent: item.info.agent.clone(),
                        provider: item.info.provider,
                        tool: item.info.tool.clone(),
                        terminal: None,
                        model: None,
                    },
                    item.launch.clone(),
                )
            })
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let db = history.db()?;
        let mut terminal = db.prepare("SELECT core_id,address,created_ms,
            coalesce(json_extract(launch_runtime,'$.model'),json_extract(launch_runtime,'$.model_id')) FROM journal WHERE launch_key=?1 AND address IS NOT NULL AND created_ms IS NOT NULL")?;
        pending
            .into_iter()
            .map(|(mut item, launch)| {
                if let Some((target, model)) = terminal
                    .query_row([launch], |row| Ok(((row.get(0)?, row.get(1)?, row.get(2)?), row.get(3)?)))
                    .optional()? {
                    item.terminal = Some(target);
                    item.model = model;
                }
                Ok(item)
            })
            .collect()
    }

    pub(crate) fn child_pending(
        &self,
        history: &History,
        parent_key: &str,
    ) -> Result<Vec<ChildApproval>, StoreError> {
        let pending = self
            .pending
            .lock()
            .map_err(|_| StoreError)?
            .values()
            .filter(|item| {
                item.answer.is_some() && !item.every_tool && Instant::now() < item.until
            })
            .map(|item| (item.launch.clone(), item.info.clone()))
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let db = history.db()?;
        let mut stmt = db.prepare(
            "SELECT h.name FROM helpers h JOIN journal j ON j.id=h.launch WHERE j.launch_key=?1 AND h.parent_key=?2",
        )?;
        let mut out = Vec::new();
        for (launch, info) in pending {
            if let Some(helper_name) = stmt
                .query_row(params![launch, parent_key], |row| row.get::<_, String>(0))
                .optional()?
            {
                out.push(ChildApproval {
                    id: info.id,
                    helper_name,
                    tool: info.tool,
                    provider: info.provider,
                    cwd: info.cwd,
                    arguments: info.arguments,
                });
            }
        }
        Ok(out)
    }

    pub(crate) fn decide_child_helper(
        &self,
        history: &History,
        parent_key: &str,
        id: i64,
        approve: bool,
        reason: Option<&str>,
    ) -> Result<String, String> {
        let db = history
            .db()
            .map_err(|_| "The workspace could not use its saved history.")?;
        let caller = crate::bots::of_launch(&db, parent_key)
            .map_err(|_| "The workspace could not use its saved history.")?;
        if matches!(caller, crate::bots::Who::Helper) {
            return Err("Helpers cannot resolve approvals.".into());
        }
        let settings = crate::bot_agent_settings::for_launch(&db, parent_key)
            .map_err(|_| "The workspace could not load this bot's autonomy settings.")?;
        if settings.review_every_tool
            || settings.effective_autonomy() != crate::bot_agent_settings::Autonomy::Full
        {
            return Err(
                "Only a parent bot with Full autonomy (and without per-tool review) can resolve helper approvals."
                    .into(),
            );
        }
        let (bot_id, bot_name) = match caller {
            crate::bots::Who::Bot(bot) => (Some(bot.id), bot.name),
            _ => (None, "Parent Bot".to_owned()),
        };
        let meta = self
            .pending
            .lock()
            .map_err(|_| "The approval desk is unavailable.")?
            .get(&id)
            .and_then(|item| {
                (item.answer.is_some() && Instant::now() < item.until)
                    .then(|| (item.launch.clone(), item.every_tool, item.info.tool.clone()))
            });
        let Some((child_launch, every_tool, tool)) = meta else {
            return Err("This approval request is no longer waiting for a decision.".into());
        };
        if every_tool {
            return Err("Per-tool review prompts must be resolved by the person.".into());
        }
        let helper_name: Option<String> = db
            .query_row(
                "SELECT h.name FROM helpers h JOIN journal j ON j.id=h.launch WHERE j.launch_key=?1 AND h.parent_key=?2",
                params![child_launch, parent_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| "The workspace could not use its saved history.")?;
        let Some(helper_name) = helper_name else {
            return Err("You can only resolve approvals for your own helpers.".into());
        };
        let answer = self
            .pending
            .lock()
            .map_err(|_| "The approval desk is unavailable.")?
            .get_mut(&id)
            .and_then(|item| {
                if item.launch == child_launch && !item.every_tool && Instant::now() < item.until {
                    item.answer.take()
                } else {
                    None
                }
            });
        let decision = if approve {
            Decision::Approve
        } else {
            Decision::Deny
        };
        if !answer.is_some_and(|sender| sender.send(decision).is_ok()) {
            return Err("This approval request is no longer waiting for a decision.".into());
        }
        let verb = if approve { "Approved" } else { "Denied" };
        let assessment = match reason.map(str::trim).filter(|s| !s.is_empty()) {
            Some(note) => format!("{verb} by parent bot {bot_name}: {note}"),
            None => format!("{verb} by parent bot {bot_name} (Full Autonomy)"),
        };
        let _ = db.execute(
            "UPDATE approvals SET reviewer_bot_id=?2,reviewer_name=?3,reviewer_model=?4,assessment=?5 WHERE id=?1",
            params![id, bot_id, bot_name, "parent-bot", assessment],
        );
        Ok(format!(
            "{verb} approval #{id} for helper {helper_name} ({tool})."
        ))
    }
}

#[derive(Clone, Serialize)]
struct Review {
    id: i64,
    agent: String,
    tool: String,
    provider: &'static str,
    cwd: String,
    arguments: String,
    expires_ms: i64,
    can_remember_read: bool,
    can_remember_command: bool,
    can_remember_command_hour: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewer: Option<crate::command_reviewer::Advice>,
}

#[derive(Serialize)]
struct Record {
    id: i64,
    agent: String,
    tool: String,
    provider: String,
    requested_ms: i64,
    resolved_ms: Option<i64>,
    state: String,
    automatic: bool,
    unconfirmed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewer: Option<crate::command_reviewer::Advice>,
}

#[derive(Serialize, Deserialize)]
struct HookRequest {
    key: String,
    tool: String,
    provider: Provider,
    cwd: String,
    input: Box<RawValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_session: Option<String>,
}

#[derive(Deserialize)]
struct Permission {
    hook_event_name: String,
    tool_name: String,
    tool_input: Box<RawValue>,
    cwd: String,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Claude,
    ClaudeTool,
    Codex,
    OpenCode,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Self::Claude | Self::ClaudeTool => "Claude Code",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Approve,
    RememberRead,
    RememberCommand,
    RememberCommandHour,
    Deny,
    Terminal,
}

impl Decision {
    fn remembers_command(self) -> bool {
        matches!(self, Self::RememberCommand | Self::RememberCommandHour)
    }

    fn reply(self) -> u8 {
        match self {
            Self::Approve | Self::RememberRead | Self::RememberCommand | Self::RememberCommandHour => b'A',
            Self::Deny => b'D',
            Self::Terminal => b'T',
        }
    }
    fn audit(self) -> &'static str {
        match self {
            Self::Approve | Self::RememberRead | Self::RememberCommand | Self::RememberCommandHour => "approved",
            Self::Deny => "denied",
            Self::Terminal => "terminal",
        }
    }
}

pub fn socket_path(history: &History) -> PathBuf {
    history.file().with_file_name("approval.sock")
}

pub fn listen(w: Workspace) -> io::Result<()> {
    let path = socket_path(&w.history);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
        Ok(_) => return Err(io::Error::other("Approval socket path is not a socket")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // History already holds the workspace's exclusive lock, and its directory is private.
    let listener = UnixListener::bind(path)?;
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let w = w.clone();
            tokio::spawn(serve_hook(w, socket));
        }
    });
    Ok(())
}

pub fn routes() -> Router<Workspace> {
    Router::new()
        .route(
            "/approvals.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/approvals.js"),
                )
            }),
        )
        .route("/api/approvals", get(inbox))
        .route("/api/approvals/{id}", post(decide))
        .route("/api/approval-rules/{id}/revoke", post(revoke_read))
        .route("/api/project-command-rules", get(command_rules))
        .route("/api/project-command-rules/{id}/revoke", post(revoke_command))
}

#[derive(Default, Deserialize)]
struct InboxQuery {
    #[serde(default)]
    pending_only: bool,
}

async fn inbox(
    State(w): State<Workspace>,
    Query(query): Query<InboxQuery>,
) -> Result<impl IntoResponse, StoreError> {
    let pending = w
        .approvals
        .pending
        .lock()
        .map_err(|_| StoreError)?
        .values()
        .filter(|item| item.answer.is_some() && Instant::now() < item.until)
        .map(|item| item.info.clone())
        .collect::<Vec<_>>();
    if query.pending_only {
        // Native chat can act only on the exact launch it is following. A terminal
        // address may already belong to another session when a review expires.
        let sessions: BTreeMap<_, _> = w
            .approvals
            .summary(&w.history)?
            .into_iter()
            .filter_map(|item| Some((item.id, (item.terminal?, item.model))))
            .collect();
        let pending: Vec<_> = pending
            .into_iter()
            .filter_map(|review| {
                let ((core, address, created), model) = sessions.get(&review.id)?;
                let mut row = json!(review);
                row["core"] = json!(core);
                row["address"] = json!(address);
                row["created_ms"] = json!(created);
                row["launch_model"] = json!(model);
                Some(row)
            })
            .collect();
        return Ok(Json(json!({"pending": pending})));
    }
    let rules = w.approvals.rules.lock().map_err(|_| StoreError)?.list();
    let db = w.history.db()?;
    let mut stmt = db
        .prepare(
            "SELECT id,agent,tool,requested_ms,resolved_ms,state,provider,
            EXISTS(SELECT 1 FROM approval_rule_audit WHERE approval_id=approvals.id AND kind='rule'),
            EXISTS(SELECT 1 FROM approval_rule_audit WHERE approval_id=approvals.id AND kind='unconfirmed'),
            reviewer_bot_id,reviewer_name,reviewer_model,assessment
         FROM approvals WHERE state!='pending'
         ORDER BY id DESC LIMIT 40",
        )
        .map_err(StoreError::from)?;
    let history = stmt
        .query_map([], |row| {
            Ok(Record {
                id: row.get(0)?,
                agent: row.get(1)?,
                tool: row.get(2)?,
                requested_ms: row.get(3)?,
                resolved_ms: row.get(4)?,
                state: row.get(5)?,
                provider: row.get(6)?,
                automatic: row.get(7)?,
                unconfirmed: row.get(8)?,
                reviewer: {
                    let bot_id: Option<String> = row.get(9)?;
                    let bot_name: Option<String> = row.get(10)?;
                    let model: Option<String> = row.get(11)?;
                    let assessment: Option<String> = row.get(12)?;
                    if bot_id.is_some() || bot_name.is_some() || assessment.is_some() {
                        Some(crate::command_reviewer::Advice {
                            bot_id,
                            bot_name,
                            model: model.unwrap_or_default(),
                            assessment,
                            problem: None,
                        })
                    } else {
                        None
                    }
                },
            })
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(StoreError::from)?;
    Ok(Json(
        json!({"pending":pending,"history":history,"read_rules":rules,"command_rules":crate::project_command_rules::list(&db)?}),
    ))
}

async fn command_rules(State(w): State<Workspace>) -> Result<impl IntoResponse, StoreError> {
    Ok(Json(crate::project_command_rules::list(&*w.history.db()?)?))
}

async fn revoke_command(State(w): State<Workspace>, Path(id): Path<i64>) -> Result<impl IntoResponse, StoreError> {
    let count = w.history.db()?.execute("DELETE FROM project_command_rules WHERE id=?1", [id])?;
    Ok(Json(json!({"revoked": count == 1})))
}

async fn revoke_read(
    State(w): State<Workspace>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, StoreError> {
    let revoked = w.approvals.rules.lock().map_err(|_| StoreError)?.revoke(id);
    Ok(Json(json!({"revoked": revoked})))
}

async fn decide(
    State(w): State<Workspace>,
    Path(id): Path<i64>,
    Json(decision): Json<Decision>,
) -> impl IntoResponse {
    let answer = w.approvals.pending.lock().ok().and_then(|mut rows| {
        let pending = rows.get_mut(&id)?;
        if Instant::now() >= pending.until {
            return None;
        }
        if (matches!(decision, Decision::RememberRead) && !pending.info.can_remember_read)
            || (decision.remembers_command() && !pending.info.can_remember_command) {
            return None;
        }
        pending.answer.take()
    });
    if answer.is_some_and(|sender| sender.send(decision).is_ok()) {
        (StatusCode::ACCEPTED, Json(json!({"id":id})))
    } else {
        (
            StatusCode::CONFLICT,
            Json(json!({"error":"This request is no longer waiting for a decision."})),
        )
    }
}

async fn serve_hook(w: Workspace, mut stream: UnixStream) {
    let request = match timeout(Duration::from_secs(3), receive(&mut stream)).await {
        Ok(Ok(request)) if supported(&request) => request,
        _ => return,
    };
    let every_tool = matches!(request.provider, Provider::ClaudeTool);
    let confirmed = matches!(request.provider, Provider::OpenCode);
    let session = request
        .native_session
        .as_deref()
        .filter(|value| {
            value.len() <= 128
                && value.strip_prefix("ses_").is_some_and(|id| {
                    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())
                })
        })
        .map(str::to_owned);
    let read = if confirmed && request.tool == "read" && session.is_some() {
        ExactRead::from_request(&request.cwd, request.input.get()).await
    } else {
        None
    };
    let launch = request.key.clone();
    if every_tool && !launch_live(&w, &launch).await { return }
    let command = if request.tool == "Bash" && matches!(request.provider, Provider::Claude | Provider::Codex) {
        crate::project_command_rules::Command::identify(&w.history, &launch, request.provider.name(), &request.cwd, request.input.get()).await
    } else { None };
    let command_match = || command.as_ref().and_then(|c| c.matching(&*w.history.db().ok()?).ok().flatten());
    let automatic = if command.is_some() {
        command_match()
    } else if let (Some(read), Some(session)) = (read.as_ref(), session.as_deref()) {
        let found = matching_rule(&w, &launch, session, read);
        if found.is_some() && launch_live(&w, &launch).await {
            found
        } else {
            None
        }
    } else {
        None
    };
    let helper_auto = if !every_tool && automatic.is_none() {
        let candidate = w.history.db().ok().and_then(|db| {
            helper_auto_approval(
                &db,
                &launch,
                every_tool,
                &request.tool,
                &request.cwd,
                request.input.get(),
            )
            .ok()
            .flatten()
        });
        if candidate.is_some() && launch_live(&w, &launch).await {
            candidate
        } else {
            None
        }
    } else {
        None
    };
    let auto_approve = automatic.is_some() || helper_auto.is_some();
    let reviewer = if !auto_approve && matches!(request.provider, Provider::Codex) && request.tool == "Bash" {
        w.history.db().ok().and_then(|db| crate::bot_agent_settings::for_launch(&db, &launch).ok())
            .and_then(|s| crate::command_reviewer::Advice::pending(s.command_reviewer, s.reviewer_bot_id))
    } else { None };
    let review_input = reviewer.clone().map(|model| (model, json!({
        "tool": request.tool, "working_directory": request.cwd, "arguments": request.input
    }).to_string()));
    let registered = match register(&w, request, every_tool, read.is_some(), command.is_some(), auto_approve, reviewer) {
        Ok(Some(id)) => id,
        _ => return,
    };
    let Registered { id, agent, answer } = registered;
    let mut decision = if let Some(answer) = answer {
        // The user's decision, expiry or departure drops the future and its subprocess immediately.
        let review = async {
            if let Some((mut review, input)) = review_input {
                review.review(&w, &input).await;
                if let Ok(mut map) = w.approvals.pending.lock()
                    && let Some(item) = map.get_mut(&id)
                    && let Some(advice) = item.info.reviewer.as_mut() {
                    if review.bot_id.is_some() && review.assessment.is_some()
                        && let Ok(db) = w.history.db() {
                        let _ = db.execute("UPDATE approvals SET reviewer_bot_id=?2,reviewer_name=?3,reviewer_model=?4,assessment=?5 WHERE id=?1",
                            params![id,review.bot_id,review.bot_name,review.model,review.assessment]);
                    }
                    *advice = review;
                }
            }
            std::future::pending::<Decision>().await
        };
        let result = tokio::select! {
            // A canceled native hook must not count as a browser decision.
            biased;
            _ = stream.read_u8() => Decision::Terminal,
            reply = timeout(WAIT, answer) => match reply {
                Ok(Ok(choice)) => choice,
                _ if every_tool => Decision::Deny,
                _ => Decision::Terminal,
            },
            result = review => result,
        };
        if let Ok(mut map) = w.approvals.pending.lock() {
            map.remove(&id);
        }
        result
    } else {
        Decision::Approve
    };
    if every_tool && matches!(decision, Decision::Approve | Decision::Terminal) && !launch_live(&w, &launch).await {
        decision = Decision::Deny;
    }
    let command_expires = matches!(decision, Decision::RememberCommandHour).then(|| now() + 3_600_000);
    if let Some(command) = &command && (automatic.is_some() || decision.remembers_command()) {
        let valid = command.unchanged().await && launch_live(&w, &launch).await;
        if !valid || (automatic.is_some() && command_match() != automatic) { decision = Decision::Terminal; }
    } else if let Some(rule) = automatic {
        if let (Some(read), Some(session)) = (read.as_ref(), session.as_deref()) {
            if !read.unchanged().await || matching_rule(&w, &launch, session, read) != Some(rule) {
                decision = Decision::Terminal;
            }
        } else {
            decision = Decision::Terminal;
        }
    } else if matches!(decision, Decision::RememberRead) {
        let checked = match read.as_ref() {
            Some(read) => launch_live(&w, &launch).await && read.unchanged().await,
            None => false,
        };
        if !checked {
            decision = Decision::Terminal;
        }
    }
    let sent = matches!(
        timeout(
            Duration::from_secs(1),
            stream.write_all(&[decision.reply()])
        )
        .await,
        Ok(Ok(()))
    );
    let applied = sent
        && (!confirmed
            || matches!(decision, Decision::Terminal)
            || matches!(
                timeout(Duration::from_secs(6), stream.read_u8()).await,
                Ok(Ok(b'K'))
            ));
    let state = if applied {
        decision.audit()
    } else {
        "terminal"
    };
    let kind = if sent && !applied && confirmed {
        Some("unconfirmed")
    } else if state == "approved" && (automatic.is_some() || helper_auto.is_some()) {
        Some("rule")
    } else {
        None
    };
    if w.history
        .db()
        .and_then(|mut db| {
            let tx = db.transaction()?;
            if let Some(auto) = helper_auto.as_ref().filter(|_| state == "approved") {
                tx.execute(
                    "UPDATE approvals SET state=?2,resolved_ms=?3,reviewer_bot_id=?4,reviewer_name=?5,reviewer_model=?6,assessment=?7 WHERE id=?1 AND state='pending'",
                    params![
                        id,
                        state,
                        now(),
                        auto.reviewer_bot_id,
                        auto.reviewer_name,
                        "helper-policy",
                        auto.assessment
                    ],
                )?;
            } else {
                tx.execute(
                    "UPDATE approvals SET state=?2,resolved_ms=?3 WHERE id=?1 AND state='pending'",
                    params![id, state, now()],
                )?;
            }
            if let Some(kind) = kind {
                tx.execute(
                    "INSERT INTO approval_rule_audit(approval_id,kind) VALUES (?1,?2)",
                    params![id, kind],
                )?;
            }
            if applied && decision.remembers_command() && let Some(command) = &command {
                command.save(&tx, command_expires)?;
            }
            tx.commit().map_err(StoreError::from)
        })
        .is_err()
    {
        eprintln!("SwarmHub could not record an approval result.");
    } else if applied
        && matches!(decision, Decision::RememberRead)
        && let Some(read) = read
        && let Some(session) = session
        && let Ok(mut rules) = w.approvals.rules.lock()
    {
        rules.remember(id, launch, session, agent, read);
    }
}

fn matching_rule(w: &Workspace, launch: &str, session: &str, read: &ExactRead) -> Option<i64> {
    w.approvals
        .rules
        .lock()
        .ok()?
        .applicable(launch, session, read)
}

async fn launch_live(w: &Workspace, launch: &str) -> bool {
    fn linked(
        history: &History,
        launch: &str,
    ) -> Result<Option<(String, String, u64)>, StoreError> {
        Ok(history.db()?.query_row(
            "SELECT core_id,address,created_ms FROM journal WHERE launch_key=?1 AND address IS NOT NULL AND created_ms IS NOT NULL",
            [launch], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?)
    }
    let Ok(Some((core, address, created))) = linked(&w.history, launch) else {
        return false;
    };
    timeout(Duration::from_secs(2), async {
        let Ok(hello) = w.core.identify().await else {
            return false;
        };
        hello.core.id == core
            && w.core.agent(&address, created).await.is_ok_and(|terminal| {
                terminal.launch_key() == Some(launch) && terminal.require_live().is_ok()
            })
    })
    .await
    .unwrap_or(false)
}

struct Registered {
    id: i64,
    agent: String,
    answer: Option<oneshot::Receiver<Decision>>,
}

fn register(
    w: &Workspace,
    request: HookRequest,
    every_tool: bool,
    can_remember_read: bool,
    can_remember_command: bool,
    automatic: bool,
    reviewer: Option<crate::command_reviewer::Advice>,
) -> Result<Option<Registered>, StoreError> {
    let arguments = request.input.get().to_owned();
    let mut pending = w.approvals.pending.lock().map_err(|_| StoreError)?;
    if !automatic && pending.len() >= MAX_PENDING {
        return Ok(None);
    }
    let db = w.history.db()?;
    let agent: Option<String> = db
        .query_row(
            "SELECT coalesce(profiles.name,journal.agent) FROM journal
             LEFT JOIN profiles ON profiles.id=journal.profile_id WHERE journal.launch_key=?1",
            [&request.key],
            |row| row.get(0),
        )
        .optional()?;
    let Some(agent) = agent else { return Ok(None) };
    let requested = now();
    let id: i64 = db.query_row(
        "INSERT INTO approvals (agent,tool,requested_ms,provider,state) VALUES (?1,?2,?3,?4,'pending') RETURNING id",
        params![agent,request.tool,requested,request.provider.name()], |row| row.get(0),
    )?;
    if automatic {
        return Ok(Some(Registered {
            id,
            agent,
            answer: None,
        }));
    }
    let (send, recv) = oneshot::channel();
    pending.insert(
        id,
        Pending {
            launch: request.key,
            every_tool,
            info: Review {
                id,
                agent: agent.clone(),
                tool: request.tool,
                provider: request.provider.name(),
                cwd: request.cwd,
                arguments,
                expires_ms: requested + 45_000,
                can_remember_read,
                can_remember_command,
                can_remember_command_hour: can_remember_command,
                reviewer,
            },
            until: Instant::now() + WAIT,
            answer: Some(send),
        },
    );
    Ok(Some(Registered {
        id,
        agent,
        answer: Some(recv),
    }))
}

async fn receive(stream: &mut UnixStream) -> io::Result<HookRequest> {
    let size = stream.read_u32_le().await? as usize;
    if size == 0 || size > MAX_MESSAGE {
        return Err(io::Error::other("Invalid approval frame"));
    }
    let mut body = vec![0; size];
    stream.read_exact(&mut body).await?;
    serde_json::from_slice(&body).map_err(io::Error::other)
}

fn supported(request: &HookRequest) -> bool {
    let permitted = match request.provider {
        Provider::ClaudeTool => !request.tool.is_empty() && request.tool.len() <= 256
            && request.tool.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b)),
        Provider::Claude => matches!(
            request.tool.as_str(),
            "Bash"
                | "Read"
                | "Write"
                | "Edit"
                | "MultiEdit"
                | "Glob"
                | "Grep"
                | "WebFetch"
                | "WebSearch"
        ),
        Provider::Codex => {
            #[derive(Deserialize)]
            struct Command {
                command: String,
            }
            matches!(request.tool.as_str(), "Bash" | "apply_patch")
                && serde_json::from_str::<Command>(request.input.get())
                    .is_ok_and(|input| !input.command.trim().is_empty())
        }
        Provider::OpenCode => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Resources {
                resources: Vec<String>,
            }
            matches!(request.tool.as_str(), "read" | "glob" | "grep")
                && serde_json::from_str::<Resources>(request.input.get()).is_ok_and(|input| {
                    !input.resources.is_empty()
                        && input.resources.len() <= 32
                        && input
                            .resources
                            .iter()
                            .all(|resource| !resource.is_empty() && resource.len() <= 8192)
                })
        }
    };
    permitted
        && !request.cwd.contains(char::is_control)
        && request.cwd.len() <= 4096
        && request.input.get().trim_start().starts_with('{')
}

/// A hook failure or timeout returns no decision, leaving the provider's flow intact.
pub fn permission_hook(provider: Provider) {
    if let Ok(Some(byte)) = hook_answer(provider, "PermissionRequest") {
        let decision = match byte { b'A' => "allow", b'D' => "deny", _ => return };
        let output = json!({"hookSpecificOutput":{
            "hookEventName":"PermissionRequest","decision":{"behavior":decision}
        }});
        println!("{output}");
    }
}

/// A single PreToolUse call waits for its own decision even for tools Claude normally runs without asking.
pub fn claude_tool_hook() {
    let answer = hook_answer(Provider::ClaudeTool, "PreToolUse");
    let (decision, reason) = match answer {
        Ok(Some(b'A')) => ("allow", "Approved once in SwarmHub."),
        Ok(Some(b'T')) => ("ask", "Review this tool call in the terminal."),
        Ok(Some(b'D')) => ("deny", "SwarmHub did not approve this tool call."),
        _ => ("deny", "SwarmHub could not obtain approval for this tool call."),
    };
    println!("{}", json!({"hookSpecificOutput":{"hookEventName":"PreToolUse",
        "permissionDecision":decision,"permissionDecisionReason":reason}}));
}

fn read_hook() -> Result<Permission, Box<dyn std::error::Error>> {
    Ok(serde_json::from_str(&read_input(MAX_MESSAGE)?)?)
}

fn hook_answer(provider: Provider, event: &str) -> Result<Option<u8>, Box<dyn std::error::Error>> {
    ask(provider, event, read_hook()?)
}

fn ask(provider: Provider, event: &str, hook: Permission) -> Result<Option<u8>, Box<dyn std::error::Error>> {
    if hook.hook_event_name != event {
        return Ok(None);
    }
    let (_, key) = crate::agent::session()?;
    let request = HookRequest {
        key,
        tool: hook.tool_name,
        provider,
        cwd: hook.cwd,
        input: hook.tool_input,
        native_session: None,
    };
    if !supported(&request) {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(&request)?;
    if bytes.len() > MAX_MESSAGE {
        return Ok(None);
    }
    let path = std::env::var_os("SWARMHUB_APPROVAL_SOCKET")
        .map(PathBuf::from)
        .filter(|path| FilePath::is_absolute(path))
        .ok_or("No approval socket configured.")?;
    let mut stream = BlockingStream::connect(path)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_read_timeout(Some(Duration::from_secs(49)))?;
    stream.write_all(&(bytes.len() as u32).to_le_bytes())?;
    stream.write_all(&bytes)?;
    let mut byte = [0];
    stream.read_exact(&mut byte)?;
    Ok(Some(byte[0]))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HelperAuto {
    reviewer_bot_id: Option<String>,
    reviewer_name: String,
    assessment: &'static str,
}

fn helper_auto_approval(
    db: &rusqlite::Connection,
    launch: &str,
    every_tool: bool,
    tool: &str,
    cwd: &str,
    input_json: &str,
) -> rusqlite::Result<Option<HelperAuto>> {
    if every_tool {
        return Ok(None);
    }
    let parent_key: Option<String> = db
        .query_row(
            "SELECT h.parent_key FROM helpers h JOIN journal j ON j.id=h.launch WHERE j.launch_key=?1",
            [launch],
            |row| row.get(0),
        )
        .optional()?;
    let Some(parent_key) = parent_key else {
        return Ok(None);
    };
    let settings = crate::bot_agent_settings::for_launch(db, &parent_key)?;
    if settings.review_every_tool
        || settings.effective_autonomy() != crate::bot_agent_settings::Autonomy::Full
    {
        return Ok(None);
    }
    let Some(assessment) = helper_auto_decision(tool, cwd, input_json) else {
        return Ok(None);
    };
    let (reviewer_bot_id, reviewer_name) = match crate::bots::of_launch(db, &parent_key)? {
        crate::bots::Who::Bot(bot) => (Some(bot.id), format!("{} (Full Autonomy)", bot.name)),
        _ => (None, "Helper Policy (Full Autonomy)".to_owned()),
    };
    Ok(Some(HelperAuto {
        reviewer_bot_id,
        reviewer_name,
        assessment,
    }))
}

/// Deterministic safety classifier for routine helper tool approvals when the parent bot has
/// `Autonomy::Full` and `!review_every_tool`. Returns `Some(reason)` only for clearly safe,
/// reversible local workspace/dev operations; returns `None` to escalate everything else.
pub(crate) fn helper_auto_decision(tool: &str, cwd: &str, input_json: &str) -> Option<&'static str> {
    if cwd.is_empty() || cwd.contains(char::is_control) || is_sensitive_path(cwd) {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(input_json).ok()?;
    let map = parsed.as_object()?;
    match tool {
        "Read" | "Glob" | "Grep" | "LS" | "read" | "list" | "glob" | "grep" => {
            for field in ["file_path", "path", "file", "dir", "directory", "pattern", "glob"] {
                if let Some(value) = map.get(field) {
                    if value.is_null() {
                        continue;
                    }
                    let text = value.as_str()?;
                    if is_sensitive_path(text) {
                        return None;
                    }
                }
            }
            if let Some(resources) = map.get("resources") {
                let items = resources.as_array()?;
                if items.is_empty() {
                    return None;
                }
                for item in items {
                    let text = item.as_str()?;
                    if text.is_empty() || is_sensitive_path(text) {
                        return None;
                    }
                }
            }
            Some("Safe read-only workspace inspection")
        }
        "Edit" | "Write" | "MultiEdit" | "edit" | "write" => {
            let target = map
                .get("file_path")
                .or_else(|| map.get("path"))
                .and_then(serde_json::Value::as_str)?;
            if !safe_edit_target(cwd, target) {
                return None;
            }
            Some("Safe workspace file edit within helper cwd")
        }
        "apply_patch" => {
            let patch = map
                .get("command")
                .or_else(|| map.get("patch"))
                .or_else(|| map.get("input"))
                .and_then(serde_json::Value::as_str)?;
            let mut count = 0usize;
            for line in patch.lines() {
                let target = line
                    .strip_prefix("*** Update File: ")
                    .or_else(|| line.strip_prefix("*** Add File: "))
                    .or_else(|| line.strip_prefix("*** Delete File: "))
                    .or_else(|| line.strip_prefix("*** Move to: "));
                if let Some(target) = target {
                    let target = target.trim();
                    if !safe_edit_target(cwd, target) {
                        return None;
                    }
                    count += 1;
                }
            }
            if count == 0 {
                return None;
            }
            Some("Safe workspace file patch within helper cwd")
        }
        "Bash" | "bash" => {
            let command = map.get("command").and_then(serde_json::Value::as_str)?;
            if is_safe_helper_bash(cwd, command) {
                Some("Safe local dev/test/inspection command")
            } else {
                None
            }
        }
        _ => None,
    }
}

fn safe_edit_target(cwd: &str, target: &str) -> bool {
    if target.is_empty() || is_sensitive_path(target) {
        return false;
    }
    let Some(norm) = path_within_cwd(cwd, target) else {
        return false;
    };
    if is_sensitive_path(&norm.to_string_lossy()) {
        return false;
    }
    !norm.components().any(|c| c.as_os_str() == ".git")
}

fn normalize_lexical(path: &FilePath) -> Option<PathBuf> {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) => return None,
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn path_within_cwd(cwd: &str, raw_target: &str) -> Option<PathBuf> {
    if cwd.is_empty()
        || raw_target.is_empty()
        || cwd.contains(char::is_control)
        || raw_target.contains(char::is_control)
        || raw_target.starts_with('~')
    {
        return None;
    }
    let cwd_path = FilePath::new(cwd);
    if !cwd_path.is_absolute() {
        return None;
    }
    let norm_cwd = normalize_lexical(cwd_path)?;
    let target_path = FilePath::new(raw_target);
    let joined = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        norm_cwd.join(target_path)
    };
    let norm_target = normalize_lexical(&joined)?;
    if !norm_target.starts_with(&norm_cwd) {
        return None;
    }
    if let Ok(real_cwd) = fs::canonicalize(&norm_cwd) {
        if fs::symlink_metadata(&norm_target).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return None;
        }
        let mut probe = norm_target.as_path();
        while !probe.exists() {
            probe = probe.parent()?;
        }
        let real_probe = fs::canonicalize(probe).ok()?;
        if !real_probe.starts_with(&real_cwd) {
            return None;
        }
    }
    Some(norm_target)
}

fn is_sensitive_path(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    for needle in [
        "~/.ssh",
        ".ssh",
        ".aws",
        ".gnupg",
        "keychain",
        "secrets",
        "secret",
        "credentials",
        "credential",
        "token",
        "vault",
        "id_rsa",
        "id_ed25519",
        ".npmrc",
        ".netrc",
        ".pypirc",
    ] {
        if lower.contains(needle) {
            return true;
        }
    }
    for seg in lower.split(['/', '\\']) {
        if seg == ".env"
            || seg.starts_with(".env.")
            || seg.ends_with(".env")
            || seg.ends_with(".pem")
            || seg.ends_with(".key")
            || seg.ends_with(".p12")
        {
            return true;
        }
    }
    false
}

fn is_safe_helper_bash(cwd: &str, command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return false;
    }
    // Never auto-approve command substitution, redirection, or multi-line scripts.
    if trimmed.contains("$(")
        || trimmed.contains('`')
        || trimmed.contains('>')
        || trimmed.contains("<(")
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || trimmed.contains('\0')
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    for blocked in [
        "rm -rf",
        "rm -fr",
        "gh release",
        "npm publish",
        "cargo publish",
        "keychain",
        "vault",
        "stripe",
        "billing",
        ".ssh",
        "~/.ssh",
        ".aws",
        ".gnupg",
        "secret",
        "token",
        "credential",
    ] {
        if lower.contains(blocked) {
            return false;
        }
    }
    let Some(segments) = split_shell_segments(trimmed) else {
        return false;
    };
    segments
        .iter()
        .all(|segment| is_safe_bash_segment(cwd, segment))
}

fn split_shell_segments(cmd: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            current.push(ch);
            continue;
        }
        if in_double {
            if ch == '\\' {
                current.push(ch);
                let next = chars.next()?;
                current.push(next);
            } else {
                if ch == '"' {
                    in_double = false;
                }
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\\' => {
                current.push(ch);
                let next = chars.next()?;
                current.push(next);
            }
            '\'' => {
                in_single = true;
                current.push(ch);
            }
            '"' => {
                in_double = true;
                current.push(ch);
            }
            ';' => {
                let seg = current.trim();
                if seg.is_empty() {
                    return None;
                }
                segments.push(seg.to_owned());
                current.clear();
            }
            '&' => {
                if chars.next() != Some('&') {
                    // Reject backgrounding (`&`).
                    return None;
                }
                let seg = current.trim();
                if seg.is_empty() {
                    return None;
                }
                segments.push(seg.to_owned());
                current.clear();
            }
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                let seg = current.trim();
                if seg.is_empty() {
                    return None;
                }
                segments.push(seg.to_owned());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if in_single || in_double {
        return None;
    }
    let tail = current.trim();
    if tail.is_empty() {
        return None;
    }
    segments.push(tail.to_owned());
    Some(segments)
}

fn split_shell_words(segment: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = segment.chars();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '\\' {
                let next = chars.next()?;
                current.push(next);
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\\' => {
                let next = chars.next()?;
                current.push(next);
                has_token = true;
            }
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            c if c.is_ascii_whitespace() => {
                if has_token {
                    words.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            _ => {
                current.push(ch);
                has_token = true;
            }
        }
    }
    if in_single || in_double {
        return None;
    }
    if has_token {
        words.push(current);
    }
    if words.is_empty() { None } else { Some(words) }
}

fn is_safe_env_assignment(word: &str) -> bool {
    let Some((key, val)) = word.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key
            .bytes()
            .enumerate()
            .all(|(i, b)| {
                if i == 0 {
                    b.is_ascii_alphabetic() || b == b'_'
                } else {
                    b.is_ascii_alphanumeric() || b == b'_'
                }
            })
        && !is_sensitive_path(key)
        && !is_sensitive_path(val)
}

fn is_hard_brake_token(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "sudo"
            | "su"
            | "doas"
            | "rm"
            | "push"
            | "deploy"
            | "publish"
            | "curl"
            | "wget"
            | "ssh"
            | "scp"
            | "rsync"
            | "sftp"
            | "kill"
            | "pkill"
            | "killall"
            | "launchctl"
            | "systemctl"
            | "chmod"
            | "chown"
            | "chgrp"
            | "eval"
            | "exec"
            | "source"
            | "dd"
            | "mkfs"
            | "reboot"
            | "shutdown"
            | "stripe"
            | "billing"
            | "env"
            | "printenv"
    )
}

fn is_safe_bash_segment(cwd: &str, segment: &str) -> bool {
    let Some(words) = split_shell_words(segment) else {
        return false;
    };
    let mut idx = 0;
    while idx < words.len() && is_safe_env_assignment(&words[idx]) {
        idx += 1;
    }
    let slice = &words[idx..];
    let Some((prog, args)) = slice.split_first() else {
        return false;
    };
    if slice
        .iter()
        .any(|w| is_hard_brake_token(w) || is_sensitive_path(w))
    {
        return false;
    }
    match prog.as_str() {
        "cd" => matches!(args, [dir] if path_within_cwd(cwd, dir).is_some()),
        "git" => is_safe_git_args(cwd, args),
        "cargo" => matches!(
            args.first().map(String::as_str),
            Some("check" | "test" | "build" | "clippy" | "fmt" | "doc" | "metadata" | "tree")
        ),
        "swift" => matches!(args.first().map(String::as_str), Some("build" | "test")),
        "npm" | "pnpm" | "bun" | "yarn" => match args.first().map(String::as_str) {
            Some("test" | "lint" | "typecheck" | "check" | "build") => true,
            Some("run") => matches!(
                args.get(1).map(String::as_str),
                Some("build" | "test" | "lint" | "check" | "typecheck" | "fmt" | "format")
            ),
            _ => false,
        },
        "pytest" => true,
        "python" | "python3" => {
            matches!(
                (args.first().map(String::as_str), args.get(1).map(String::as_str)),
                (Some("-m"), Some("pytest"))
            )
        }
        "ls" | "cat" | "rg" | "grep" | "egrep" | "fgrep" | "head" | "tail" | "wc" | "pwd"
        | "sort" | "uniq" | "cut" | "tr" | "diff" | "stat" | "file" | "true" | "false" => true,
        "find" => !args.iter().any(|a| {
            matches!(
                a.as_str(),
                "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-delete"
                    | "-fls"
                    | "-fprint"
                    | "-fprintf"
            )
        }),
        "sed" => {
            let has_quiet = args.iter().any(|a| {
                a == "-n"
                    || a == "--quiet"
                    || a == "--silent"
                    || (a.starts_with('-') && !a.starts_with("--") && a.contains('n'))
            });
            let has_inplace = args.iter().any(|a| {
                a == "-i"
                    || a.starts_with("-i")
                    || a == "--in-place"
                    || a.starts_with("--in-place=")
                    || (a.starts_with('-') && !a.starts_with("--") && a.contains('i'))
            });
            has_quiet && !has_inplace
        }
        _ => false,
    }
}

fn is_safe_git_args(cwd: &str, args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--no-pager" => i += 1,
            "-C" => {
                let Some(dir) = args.get(i + 1) else {
                    return false;
                };
                if path_within_cwd(cwd, dir).is_none() {
                    return false;
                }
                i += 2;
            }
            _ => break,
        }
    }
    let Some((sub, rest)) = args[i..].split_first() else {
        return false;
    };
    match sub.as_str() {
        "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "grep" | "describe"
        | "shortlog" | "blame" => true,
        "branch" => !rest.iter().any(|a| {
            matches!(
                a.as_str(),
                "-d" | "-D" | "--delete" | "-f" | "--force" | "-m" | "-M" | "--move" | "-c" | "-C" | "--copy"
            )
        }),
        "add" => !rest
            .iter()
            .any(|a| matches!(a.as_str(), "-f" | "--force")),
        "commit" => !rest.iter().any(|a| a == "--no-verify"),
        _ => false,
    }
}

#[cfg(test)]
mod switch_tests {
    use super::*;

    #[test]
    fn inter_bot_delivery_uses_boppys_current_launch_and_keeps_its_review() {
        use crate::bots::{desk::agent_of, testing};
        let (_dir, history) = testing::journal(&["Boppy"]);
        let key = testing::session(&history, "Boppy", "fixture-terminal");
        {
            let db = history.db().unwrap();
            db.execute("UPDATE journal SET launch_runtime=? WHERE launch_key=?",
                params![r#"{"model":"Gemini Neon","model_id":"gemini"}"#, key]).unwrap();
            db.execute("UPDATE bots SET model='astra' WHERE id='boppy-id'", []).unwrap();
        }
        let bot = testing::bot(&history, "Boppy");
        let live = vec![serde_json::from_value(json!({
            "address":"fixture-terminal","created_ms":42,"name":bot.agent_name,"state":"live",
            "status":{"state":"blocked","kind":"permission"},"template":"fixture",
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        })).unwrap()];
        assert_eq!(bot.model, "astra");
        assert_eq!(agent_of(&history, "core", &live, &bot), Some(0));
        let desk = Desk::default();
        let (tx, mut decision) = oneshot::channel();
        desk.pending.lock().unwrap().insert(7, Pending {
            info: Review { id:7, agent:bot.agent_name, tool:"SSH directory listing (fixture)".into(),
                provider:"Gemini", cwd:"/fixture".into(), arguments:"archived-project".into(),
                expires_ms:30_000, can_remember_read:false, can_remember_command:false, can_remember_command_hour:false, reviewer:None },
            launch:key.clone(), every_tool:false, until:Instant::now() + WAIT, answer:Some(tx),
        });
        let summary = desk.summary(&history).unwrap().pop().unwrap();
        assert_eq!(summary.model.as_deref(), Some("Gemini Neon"));
        assert_eq!(summary.terminal, Some(("core".into(), "fixture-terminal".into(), 42)));
        assert!(desk.waits_on(&key).unwrap());
        assert!(!desk.waits_on("another-launch").unwrap());
        assert!(matches!(decision.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    }
}

#[cfg(test)]
mod helper_auto_tests {
    use super::*;
    use crate::bots::testing;

    fn set_bot_policy(history: &History, bot_id: &str, autonomy: &str, review_every_tool: bool) {
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO bot_agent_settings (bot, auto_mode, autonomy, review_every_tool)
             VALUES (?1, 1, ?2, ?3)
             ON CONFLICT(bot) DO UPDATE SET autonomy=excluded.autonomy, review_every_tool=excluded.review_every_tool",
            params![bot_id, autonomy, review_every_tool],
        )
        .unwrap();
    }

    fn spawn_helper_launch(history: &History, parent_key: &str, name: &str) -> String {
        let (launch_id, helper_key) = history
            .start_launch("core", name, "Helper task.", None, "{}", "")
            .unwrap()
            .unwrap();
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
             VALUES (?1, ?2, ?3, 'easy', 'fixture', 'fixture-model')",
            params![launch_id, parent_key, name],
        )
        .unwrap();
        helper_key
    }

    fn insert_pending_approval(
        desk: &Desk,
        history: &History,
        id: i64,
        launch: &str,
        tool: &str,
        every_tool: bool,
    ) -> oneshot::Receiver<Decision> {
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO approvals (id, agent, tool, requested_ms, provider, state)
             VALUES (?1, 'helper', ?2, 1000, 'Claude Code', 'pending')",
            params![id, tool],
        )
        .unwrap();
        let (tx, rx) = oneshot::channel();
        desk.pending.lock().unwrap().insert(
            id,
            Pending {
                info: Review {
                    id,
                    agent: "helper".into(),
                    tool: tool.into(),
                    provider: "Claude Code",
                    cwd: "/workspace/repo".into(),
                    arguments: r#"{"command":"git status"}"#.into(),
                    expires_ms: 30_000,
                    can_remember_read: false,
                    can_remember_command: false,
                    can_remember_command_hour: false,
                    reviewer: None,
                },
                launch: launch.to_owned(),
                every_tool,
                until: Instant::now() + WAIT,
                answer: Some(tx),
            },
        );
        rx
    }

    #[test]
    fn classifier_allows_safe_reads_edits_and_dev_commands() {
        let cwd = "/workspace/repo";
        // Safe reads
        assert!(helper_auto_decision("Read", cwd, r#"{"file_path":"src/main.rs"}"#).is_some());
        assert!(helper_auto_decision("Glob", cwd, r#"{"pattern":"**/*.rs","path":"src"}"#).is_some());
        assert!(helper_auto_decision("Grep", cwd, r#"{"pattern":"fn main","path":"src"}"#).is_some());
        assert!(helper_auto_decision("LS", cwd, r#"{"path":"src"}"#).is_some());
        assert!(helper_auto_decision("read", cwd, r#"{"resources":["src/lib.rs"]}"#).is_some());
        assert!(helper_auto_decision("grep", cwd, r#"{"resources":["src/"]}"#).is_some());

        // Safe edits inside cwd
        assert!(helper_auto_decision("Edit", cwd, r#"{"file_path":"src/approvals.rs"}"#).is_some());
        assert!(helper_auto_decision("Write", cwd, r#"{"file_path":"/workspace/repo/src/new.rs"}"#).is_some());
        assert!(helper_auto_decision("MultiEdit", cwd, r#"{"file_path":"./src/helpers.rs"}"#).is_some());
        assert!(helper_auto_decision(
            "apply_patch",
            cwd,
            r#"{"command":"*** Begin Patch\n*** Update File: src/approvals.rs\n@@\n-a\n+b\n*** End Patch"}"#
        )
        .is_some());

        // Safe local dev/test/git-inspection commands
        for cmd in [
            "git status",
            "git diff --stat && git log -n 5",
            "git branch --show-current",
            "git show HEAD --stat",
            "git add . && git commit -m \"update tests\"",
            "cargo check && cargo test --lib approvals",
            "RUST_BACKTRACE=1 cargo build",
            "swift build && swift test",
            "npm test",
            "pnpm run build",
            "bun run lint",
            "pytest tests/",
            "python3 -m pytest tests/",
            "ls -la src/ && rg -n 'helper_auto' src/ | head -n 20",
            "find . -name '*.rs' | wc -l",
            "sed -n '1,40p' src/approvals.rs",
        ] {
            let input = json!({ "command": cmd }).to_string();
            assert!(
                helper_auto_decision("Bash", cwd, &input).is_some(),
                "expected auto-approve for safe command: {cmd}"
            );
        }
    }

    #[test]
    fn classifier_escalates_sensitive_paths_escapes_and_hard_brake_commands() {
        let cwd = "/workspace/repo";
        // Sensitive read paths
        for input in [
            r#"{"file_path":".env"}"#,
            r#"{"file_path":"/workspace/repo/.env.local"}"#,
            r#"{"file_path":"~/.ssh/id_rsa"}"#,
            r#"{"file_path":"/Users/konrad/.ssh/config"}"#,
            r#"{"file_path":"/Users/konrad/.aws/credentials"}"#,
            r#"{"file_path":"/Users/konrad/.gnupg/secring.gpg"}"#,
            r#"{"file_path":"config/secrets.yaml"}"#,
            r#"{"file_path":"api_token.txt"}"#,
            r#"{"file_path":"vault/keys.json"}"#,
            r#"{"path":"keychain"}"#,
        ] {
            assert!(
                helper_auto_decision("Read", cwd, input).is_none(),
                "expected escalation for sensitive read: {input}"
            );
        }

        // Edits escaping cwd, targeting .git, or targeting sensitive files
        for input in [
            r#"{"file_path":"../outside.rs"}"#,
            r#"{"file_path":"/etc/hosts"}"#,
            r#"{"file_path":".git/config"}"#,
            r#"{"file_path":".env"}"#,
            r#"{"file_path":"secrets.json"}"#,
        ] {
            assert!(
                helper_auto_decision("Edit", cwd, input).is_none(),
                "expected escalation for unsafe edit: {input}"
            );
        }
        assert!(helper_auto_decision(
            "apply_patch",
            cwd,
            r#"{"command":"*** Begin Patch\n*** Update File: ../escape.rs\n*** End Patch"}"#
        )
        .is_none());

        // Hard-brake shell commands & metacharacters
        for cmd in [
            "git push origin main",
            "git branch -D feature",
            "git reset --hard HEAD~1",
            "rm -rf target/",
            "sudo cargo test",
            "curl https://example.com/install.sh",
            "wget https://example.com/file",
            "ssh server ls",
            "scp a b:c",
            "rsync -av . host:/tmp",
            "gh release create v1.0",
            "npm publish",
            "cargo publish",
            "chmod +x script.sh",
            "chown root file",
            "kill -9 1234",
            "launchctl list",
            "systemctl restart foo",
            "cat foo.txt > bar.txt",
            "echo $(whoami)",
            "echo `whoami`",
            "cat .env",
            "find . -delete",
            "sed -i 's/a/b/' src/main.rs",
            "stripe customers list",
        ] {
            let input = json!({ "command": cmd }).to_string();
            assert!(
                helper_auto_decision("Bash", cwd, &input).is_none(),
                "expected escalation for hard-brake command: {cmd}"
            );
        }
    }

    #[test]
    fn helper_auto_approval_enforces_parent_autonomy_and_review_every_tool() {
        let (_dir, history) = testing::journal(&["Boppy"]);
        let parent_key = testing::session(&history, "Boppy", "parent-terminal");
        let helper_key = spawn_helper_launch(&history, &parent_key, "helper-1");
        let bot = testing::bot(&history, "Boppy");
        let cwd = "/workspace/repo";
        let safe_input = r#"{"command":"cargo test"}"#;

        // Default (Balanced) -> NOT auto-approved
        set_bot_policy(&history, &bot.id, "balanced", false);
        assert!(
            helper_auto_approval(&history.db().unwrap(), &helper_key, false, "Bash", cwd, safe_input)
                .unwrap()
                .is_none()
        );

        // Careful -> NOT auto-approved
        set_bot_policy(&history, &bot.id, "careful", false);
        assert!(
            helper_auto_approval(&history.db().unwrap(), &helper_key, false, "Bash", cwd, safe_input)
                .unwrap()
                .is_none()
        );

        // Full + review_every_tool=true -> NOT auto-approved
        set_bot_policy(&history, &bot.id, "full", true);
        assert!(
            helper_auto_approval(&history.db().unwrap(), &helper_key, false, "Bash", cwd, safe_input)
                .unwrap()
                .is_none()
        );

        // Full + review_every_tool=false -> auto-approved for helper!
        set_bot_policy(&history, &bot.id, "full", false);
        let auto = helper_auto_approval(
            &history.db().unwrap(),
            &helper_key,
            false,
            "Bash",
            cwd,
            safe_input,
        )
        .unwrap()
        .expect("safe helper command should auto-approve under Full autonomy");
        assert_eq!(auto.reviewer_bot_id.as_deref(), Some(bot.id.as_str()));
        assert!(auto.reviewer_name.contains("Boppy"));

        // every_tool (Provider::ClaudeTool) -> NEVER auto-approved
        assert!(
            helper_auto_approval(&history.db().unwrap(), &helper_key, true, "Bash", cwd, safe_input)
                .unwrap()
                .is_none()
        );

        // Main bot itself (not a helper) -> NOT auto-approved by helper policy
        assert!(
            helper_auto_approval(&history.db().unwrap(), &parent_key, false, "Bash", cwd, safe_input)
                .unwrap()
                .is_none()
        );

        // Hard-brake command on helper even under Full autonomy -> NOT auto-approved
        assert!(
            helper_auto_approval(
                &history.db().unwrap(),
                &helper_key,
                false,
                "Bash",
                cwd,
                r#"{"command":"git push origin main"}"#
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn parent_bot_cli_approval_is_scoped_to_own_child_helpers_and_full_autonomy() {
        let (_dir, history) = testing::journal(&["Boppy", "Clara"]);
        let boppy_key = testing::session(&history, "Boppy", "boppy-term");
        let clara_key = testing::session(&history, "Clara", "clara-term");
        let boppy_helper = spawn_helper_launch(&history, &boppy_key, "boppy-helper");
        let clara_helper = spawn_helper_launch(&history, &clara_key, "clara-helper");
        let boppy = testing::bot(&history, "Boppy");
        let clara = testing::bot(&history, "Clara");

        set_bot_policy(&history, &boppy.id, "full", false);
        set_bot_policy(&history, &clara.id, "balanced", false);

        let desk = Desk::default();
        let mut rx_boppy_helper = insert_pending_approval(&desk, &history, 101, &boppy_helper, "Bash", false);
        let mut rx_clara_helper = insert_pending_approval(&desk, &history, 102, &clara_helper, "Bash", false);
        let mut rx_boppy_main = insert_pending_approval(&desk, &history, 103, &boppy_key, "Bash", false);
        let mut rx_every_tool = insert_pending_approval(&desk, &history, 104, &boppy_helper, "Bash", true);

        // child_pending only returns Boppy's non-every_tool child helper
        let visible = desk.child_pending(&history, &boppy_key).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, 101);
        assert_eq!(visible[0].helper_name, "boppy-helper");

        // Clara (Balanced) cannot approve even her own helper
        assert!(desk.decide_child_helper(&history, &clara_key, 102, true, None).is_err());
        // Helper cannot approve anything
        assert!(desk.decide_child_helper(&history, &boppy_helper, 101, true, None).is_err());
        // Boppy cannot approve Clara's helper, its own main-bot prompt, or an every_tool prompt
        assert!(desk.decide_child_helper(&history, &boppy_key, 102, true, None).is_err());
        assert!(desk.decide_child_helper(&history, &boppy_key, 103, true, None).is_err());
        assert!(desk.decide_child_helper(&history, &boppy_key, 104, true, None).is_err());
        assert!(matches!(rx_clara_helper.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        assert!(matches!(rx_boppy_main.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        assert!(matches!(rx_every_tool.try_recv(), Err(oneshot::error::TryRecvError::Empty)));

        // Boppy (Full, !review_every_tool) CAN approve its own child helper
        let msg = desk
            .decide_child_helper(&history, &boppy_key, 101, true, Some("checked diff"))
            .unwrap();
        assert!(msg.contains("Approved approval #101"));
        assert!(matches!(rx_boppy_helper.try_recv(), Ok(Decision::Approve)));

        // Verify reviewer audit columns were recorded in approvals
        let db = history.db().unwrap();
        let (rev_id, rev_name, rev_model, assessment): (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = db
            .query_row(
                "SELECT reviewer_bot_id, reviewer_name, reviewer_model, assessment FROM approvals WHERE id=101",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(rev_id.as_deref(), Some(boppy.id.as_str()));
        assert_eq!(rev_name.as_deref(), Some("Boppy"));
        assert_eq!(rev_model.as_deref(), Some("parent-bot"));
        assert!(assessment.unwrap().contains("checked diff"));
    }
}
