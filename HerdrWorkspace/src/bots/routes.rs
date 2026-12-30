//! Bots for the app: the directory it registers its bots in, each bot's history, check-ins and promises, the
//! settings, and one stream of events for all bots. The README has the contract ("Bots on the server").

use super::{Bot, Refused, Registration, Settings, create, desk, goals, missions, plans, playbooks, rules};
use crate::Workspace;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, patch, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, mpsc};

/// Open event streams. An app holds one.
static OPEN: Semaphore = Semaphore::const_new(16);
/// Fallback tick for time-dependent fleet fields (stall warnings, card expiry) when idle.
const FALLBACK_LOOK: Duration = Duration::from_secs(20);
/// Maximum age of a shared `/api/bots/events` DB snapshot before a fallback tick refreshes it.
const SNAPSHOT_TTL: Duration = Duration::from_secs(15);
const HEARTBEAT: Duration = Duration::from_secs(15);
const STALLED: Duration = Duration::from_secs(60);
const PAGE: usize = 200;

/// Shared per-`History` caches for bot agent mapping and `/api/bots/events` fleet snapshots.
#[derive(Default)]
pub(crate) struct BotsCache {
    agents: std::sync::Mutex<Option<(i64, Arc<HashMap<String, Vec<String>>>)>>,
    fleet: tokio::sync::Mutex<Option<Arc<FleetDbSnapshot>>>,
    presence: super::card_fallback::Presence,
    live_watchdog: super::live_watchdog::Watchdog,
    #[cfg(test)]
    fleet_recomputes: std::sync::atomic::AtomicU64,
}

impl BotsCache {
    pub(crate) fn presence(&self) -> &super::card_fallback::Presence {
        &self.presence
    }

    pub(crate) fn live_watchdog(&self) -> &super::live_watchdog::Watchdog {
        &self.live_watchdog
    }
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/bot-guidance", axum::routing::post(super::desk::person_guidance))
        .route("/api/bots", get(list).post(sync))
        .route("/api/bots/settings", get(settings).post(set_settings))
        .route("/api/bots/history", get(history))
        .route("/api/bots/card-decisions", get(card_decisions))
        .route("/api/bots/fleet-policy", get(fleet_policy))
        .route("/api/bots/fleet-notes", get(fleet_notes).post(set_fleet_note))
        .route("/api/fleet/todos", get(super::fleet_todos::route))
        .route("/api/fleet/board", get(fleet_board_list))
        .route("/api/fleet/board/{id}", get(fleet_board_entry))
        .route("/api/bots/events", get(events))
        .route("/api/bots/{id}", post(update))
        .route("/api/bots/{id}/remove", post(remove))
        .route("/api/bots/{id}/stop", post(stop))
        .route("/api/bots/{id}/read", post(read))
        .route("/api/bots/{id}/proposals/decision", post(decide_proposal))
        .route("/api/bots/{id}/journal", get(bot_journal))
        .route("/api/bots/{id}/playbooks", get(list_playbooks).post(upsert_playbook))
        .route("/api/bots/{id}/playbooks/{slug}/verify", post(verify_playbook))
        .route("/api/bots/{id}/playbooks/{slug}", patch(toggle_playbook))
        .route("/api/bots/{id}/memory", get(memory))
        .route("/api/bots/{id}/exchanges", get(exchanges))
        .route("/api/bots/{id}/exchanges/{message}/cancel", post(cancel_exchange))
        .route("/api/bots/{id}/checkins", get(checkins).post(plan))
        .route("/api/bots/{id}/checkins/{checkin}/enabled", post(checkin_enabled))
        .route("/api/bots/{id}/checkins/{checkin}/cancel", post(cancel))
        .route("/api/bots/{id}/goal", get(goal).post(set_goal))
        .route("/api/bots/{id}/goal/approve", post(approve_goal))
        .route("/api/bots/{id}/goal/subtasks", get(goal_subtasks))
        .route("/api/bots/{id}/goal/stop", post(stop_goal))
        .route("/api/bots/{id}/goal/resume", post(resume_goal))
        .route("/api/bots/{id}/mission", get(mission).post(set_mission).put(set_mission))
        .route("/api/bots/{id}/mission/plant", post(plant_mission))
        .route("/api/bots/{id}/mission/pause", post(pause_mission))
        .route("/api/bots/{id}/mission/resume", post(resume_mission))
        .route("/api/bots/{id}/mission/run", post(run_mission))
        .route("/api/bots/{id}/mission/stop", post(stop_mission))
        .route("/api/bots/{id}/mission/note", post(note_mission))
        .route("/api/bots/{id}/promises", get(promises))
        .route(
            "/api/bots/{id}/promises/{promise}/close",
            post(close_promise),
        )
        .route("/api/bots/{id}/todos", get(bot_todos).post(create_todo))
        .route("/api/bots/{id}/todos/plan", post(create_todo_plan))
        .route("/api/bots/{id}/todos/external", put(upsert_external_todos))
        .route("/api/bots/{id}/todos/{todo}", patch(update_todo))
        .route("/api/dispatch/status", get(dispatch_status))
        .route(
            "/api/bots/{id}/turn-transport",
            get(get_turn_transport).post(set_turn_transport),
        )
        .route(
            "/api/bots/{id}/session-backend",
            get(get_session_backend).post(set_session_backend),
        )
}

type Refusal = (StatusCode, Json<Value>);

fn refusal(status: StatusCode, kind: &str, error: &str) -> Refusal {
    (status, Json(json!({"error":error,"kind":kind})))
}

fn invalid(error: &str) -> Refusal {
    refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid", error)
}

fn storage<T>(_: T) -> Refusal {
    refusal(
        StatusCode::INTERNAL_SERVER_ERROR,
        "storage",
        crate::HISTORY_ERROR,
    )
}

fn unknown() -> Refusal {
    refusal(
        StatusCode::NOT_FOUND,
        "bot_unknown",
        "No bot with this id is registered on this server.",
    )
}

fn answered(result: Result<Response, Refusal>) -> Response {
    result.unwrap_or_else(IntoResponse::into_response)
}

fn body<T: for<'a> Deserialize<'a>>(bytes: &[u8], shape: &str) -> Result<T, Refusal> {
    serde_json::from_slice(bytes).map_err(|_| invalid(shape))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnTransportBody {
    transport: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionBackendBody {
    session_backend: String,
    #[serde(default)]
    strict: bool,
}

async fn dispatch_status(State(w): State<Workspace>) -> Response {
    let mut status = match (|| {
        let db = w.history.reader().map_err(storage)?;
        crate::dispatch::status_snapshot(&db).map_err(storage)
    })() {
        Ok(s) => s,
        Err(refusal) => return refusal.into_response(),
    };
    let holder_status = crate::sessions::holder_for(&w.history).status_snapshot().await;
    status["holder"] = holder_status;
    status["core_calls"] = crate::core::calls().snapshot();
    Json(status).into_response()
}

async fn get_session_backend(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let db = w.history.reader().map_err(storage)?;
        let bot = super::one(&db, &id.to_ascii_lowercase())
            .map_err(storage)?
            .ok_or_else(unknown)?;
        let cfg = crate::sessions::get_bot_session_backend(&db, &bot.id).map_err(storage)?;
        Ok(Json(json!({
            "bot_id": bot.id,
            "session_backend": cfg.session_backend,
            "strict": cfg.strict,
        }))
        .into_response())
    })())
}

async fn set_session_backend(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    answered((|| {
        let req: SessionBackendBody = body(
            &bytes,
            r#"Send {"session_backend":"core"|"holder","strict":false}."#,
        )?;
        let Some(kind) = crate::sessions::SessionBackendKind::parse(&req.session_backend) else {
            return Err(invalid(
                "Choose one of 'core' or 'holder' for session_backend.",
            ));
        };
        if kind == crate::sessions::SessionBackendKind::Core && req.strict {
            return Err(invalid(
                "'strict' can only be enabled when session_backend is 'holder'.",
            ));
        }
        let db = w.history.db().map_err(storage)?;
        let bot = super::one(&db, &id.to_ascii_lowercase())
            .map_err(storage)?
            .ok_or_else(unknown)?;
        crate::sessions::set_bot_session_backend(&db, &bot.id, kind, req.strict)
            .map_err(storage)?;
        Ok(Json(json!({
            "bot_id": bot.id,
            "session_backend": kind,
            "strict": req.strict,
        }))
        .into_response())
    })())
}

async fn get_turn_transport(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let db = w.history.reader().map_err(storage)?;
        let bot = super::one(&db, &id.to_ascii_lowercase())
            .map_err(storage)?
            .ok_or_else(unknown)?;
        let transport =
            crate::dispatch::structured::get_bot_transport(&db, &bot.id).map_err(storage)?;
        Ok(Json(json!({
            "bot_id": bot.id,
            "transport": transport,
        }))
        .into_response())
    })())
}

fn streams_claude(template: &crate::core::Template) -> bool {
    crate::runtimes::own_claude_wrapper(&template.command)
}

async fn set_turn_transport(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    answered(
        async {
            let req: TurnTransportBody = body(
                &bytes,
                r#"Send {"transport":"core"|"codex_rpc"|"agy_acp"|"claude_stream"}."#,
            )?;
            let transport = req.transport.trim();
            if !crate::dispatch::structured::valid_transport_name(transport) {
                return Err(invalid(
                    "Choose one of 'core', 'codex_rpc', 'agy_acp', or 'claude_stream' for transport.",
                ));
            }
            // Only `claude_stream` depends on the template, so the others are saved without Core too.
            let templates = if transport == "claude_stream" {
                Some(w.templates().await.map_err(|_| {
                    refusal(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "templates_unavailable",
                        "Herdr Core did not list its templates, so the bot's template could not be checked. Nothing was changed. Try again.",
                    )
                })?)
            } else {
                None
            };
            let db = w.history.db().map_err(storage)?;
            let bot = super::one(&db, &id.to_ascii_lowercase())
                .map_err(storage)?
                .ok_or_else(unknown)?;
            if let Some(templates) = &templates {
                let catalog = crate::runtimes::Catalog::load(w.history.file());
                if !super::desk::configured_template(&bot.template, templates, &catalog).is_some_and(streams_claude) {
                    return Err(invalid(
                        "Only a bot on the built-in Claude template can use 'claude_stream'. A template with its own command needs a terminal.",
                    ));
                }
            }
            crate::dispatch::structured::set_bot_transport(&db, &bot.id, transport)
                .map_err(storage)?;
            Ok(Json(json!({
                "bot_id": bot.id,
                "transport": transport,
            }))
            .into_response())
        }
        .await,
    )
}

/// The directory as the app reads it: every bot with its counts, the main bot, the settings.
pub(super) fn directory(db: &rusqlite::Connection) -> rusqlite::Result<Value> {
    directory_inner(db, None)
}

fn directory_inner(
    db: &rusqlite::Connection,
    cache: Option<(&BotsCache, i64)>,
) -> rusqlite::Result<Value> {
    let bots = super::all(db)?;
    let settings = Settings::load(db)?;
    let warnings = super::stalls::warnings(db, crate::history::now(), &settings, None)?;
    let windows = desk::standing_windows(db, crate::history::now())?;
    let bot_agents = match cache {
        Some((bots_cache, data_version)) => {
            agents_by_bot_cached(db, &bots, bots_cache, data_version)?
        }
        None => Arc::new(agents_by_bot(db, &bots)?),
    };
    let mut unread_counts: HashMap<String, i64> = HashMap::new();
    let mut planned_counts: HashMap<String, i64> = HashMap::new();
    let mut promised_counts: HashMap<String, i64> = HashMap::new();
    let mut waiting_counts: HashMap<String, i64> = HashMap::new();
    if !bots.is_empty() {
        for row in db
            .prepare_cached(
                "SELECT bh.bot, count(*)
                 FROM bot_history bh
                 JOIN bots b ON b.id = bh.bot
                 WHERE b.removed_ms IS NULL AND bh.unread = 1 AND bh.id > b.read_through
                 GROUP BY bh.bot",
            )?
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?
        {
            let (bot_id, count) = row?;
            unread_counts.insert(bot_id, count);
        }
        for row in db
            .prepare_cached(
                "SELECT bot, count(*) FROM bot_checkins WHERE state='planned' GROUP BY bot",
            )?
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?
        {
            let (bot_id, count) = row?;
            planned_counts.insert(bot_id, count);
        }
        for row in db
            .prepare_cached(
                "SELECT bot, count(*) FROM bot_promises WHERE state IN ('open','raised','overdue') GROUP BY bot",
            )?
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?
        {
            let (bot_id, count) = row?;
            promised_counts.insert(bot_id, count);
        }
        for row in db
            .prepare_cached(
                "SELECT sender, receiver FROM bot_messages WHERE state IN ('open','accepted')",
            )?
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        {
            let (sender, receiver) = row?;
            *waiting_counts.entry(sender.clone()).or_default() += 1;
            if receiver != sender {
                *waiting_counts.entry(receiver).or_default() += 1;
            }
        }
    }
    let mut listed = Vec::with_capacity(bots.len());
    for bot in &bots {
        let unread = unread_counts.get(&bot.id).copied().unwrap_or(0);
        let planned = planned_counts.get(&bot.id).copied().unwrap_or(0);
        let promised = promised_counts.get(&bot.id).copied().unwrap_or(0);
        let waiting = waiting_counts.get(&bot.id).copied().unwrap_or(0);
        let mut view = serde_json::to_value(bot).unwrap_or(Value::Null);
        view["unread"] = unread.into();
        view["checkins"] = planned.into();
        view["promises"] = promised.into();
        view["open_exchanges"] = waiting.into();
        let agents = bot_agents.get(&bot.id).map(Vec::as_slice).unwrap_or(&[]);
        view["last"] = last_line(db, bot, agents)?;
        if let Some(session) = latest_session(db, bot, agents)? {
            view["latest_session"] = session;
        }
        view["warnings"] = json!(warnings.iter().filter(|w| w.bot == bot.id).collect::<Vec<_>>());
        view["quota_fallback"] = super::quota_fallback::view(db, &bot.id)?.unwrap_or(Value::Null);
        view["blocked_window"] = json!(windows.get(&bot.id));
        if crate::bot_agent_settings::for_bot(db, &bot.id)?.document_read_only {
            view["document_read_only"] = true.into();
        }
        listed.push(view);
    }
    Ok(json!({
        "bots": listed,
        "main": bots.iter().find(|bot| bot.main).map(|bot| &bot.id),
        "settings": settings,
        "command": super::command(),
    }))
}

fn agents_by_bot_cached(
    db: &rusqlite::Connection,
    bots: &[Bot],
    cache: &BotsCache,
    data_version: i64,
) -> rusqlite::Result<Arc<HashMap<String, Vec<String>>>> {
    if let Ok(guard) = cache.agents.lock()
        && let Some((cached_ver, map)) = guard.as_ref()
        && *cached_ver == data_version
    {
        return Ok(Arc::clone(map));
    }
    let map = Arc::new(agents_by_bot(db, bots)?);
    if let Ok(mut guard) = cache.agents.lock() {
        let replace = guard.as_ref().is_none_or(|(ver, _)| data_version >= *ver);
        if replace {
            *guard = Some((data_version, Arc::clone(&map)));
        }
    }
    Ok(map)
}

/// A conversation line kept for the list is cut to this many characters.
const LAST_CHARS: usize = 600;

/// Index skip-scan over `journal_conversation_by_agent(agent, id) WHERE kind IN ('task', 'reply')`
/// so we collect distinct agent names in O(distinct_agents * log N) without scanning journal rows.
/// `INDEXED BY journal_conversation_by_agent` is required: without it, SQLite prefers `by_kind(kind, id)`
/// for `kind IN ('task', 'reply')` and rescans every conversation row on each recursive step.
const DISTINCT_CONVERSATION_AGENTS_SQL: &str = "WITH RECURSIVE agents(agent) AS (
            SELECT min(agent) FROM journal INDEXED BY journal_conversation_by_agent
            WHERE kind IN ('task','reply')
            UNION ALL
            SELECT (
                SELECT min(agent) FROM journal INDEXED BY journal_conversation_by_agent
                WHERE kind IN ('task','reply') AND agent > agents.agent
            )
            FROM agents
            WHERE agents.agent IS NOT NULL
        )
        SELECT agent FROM agents WHERE agent IS NOT NULL";

/// Covering-index scan over `journal_parent_bot_agent(parent_bot_id, agent, id) WHERE parent_bot_id IS NOT NULL`
/// so collecting `(parent_bot_id, agent)` pairs never touches the `journal` heap.
const PARENT_BOT_AGENTS_SQL: &str = "SELECT DISTINCT j.parent_bot_id, j.agent FROM journal j
         WHERE j.parent_bot_id IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = j.id)";

/// Maps each registered bot id to all `journal.agent` names that can carry its conversation:
/// its current `agent_name`, any earlier name sharing its `-<id-prefix>` suffix after a rename
/// (matching `bots::of_agent`), and any non-helper launch bound to it via `parent_bot_id`.
fn agents_by_bot(
    db: &rusqlite::Connection,
    bots: &[Bot],
) -> rusqlite::Result<std::collections::HashMap<String, Vec<String>>> {
    let mut map: std::collections::HashMap<String, Vec<String>> = bots
        .iter()
        .map(|bot| (bot.id.clone(), vec![bot.agent_name.clone()]))
        .collect();
    if bots.is_empty() {
        return Ok(map);
    }
    // Include the agent name from each bot's authoritative `noted_launch`, covering renamed bots
    // whose live session still runs under an earlier agent_name (even if its suffix diverged).
    let mut noted_stmt = db.prepare_cached(
        "SELECT j.agent FROM journal j
         WHERE j.launch_key = ?1
           AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = j.id)
         LIMIT 1",
    )?;
    for bot in bots {
        if let Some(ref launch_key) = bot.noted_launch {
            use rusqlite::OptionalExtension;
            if let Some(agent) = noted_stmt
                .query_row([launch_key], |row| row.get::<_, String>(0))
                .optional()?
            {
                let list = map.entry(bot.id.clone()).or_default();
                if !list.contains(&agent) {
                    list.push(agent);
                }
            }
        }
    }
    // Covering index scan over `journal_parent_bot_agent` for all non-helper rows with an explicit `parent_bot_id`.
    let mut by_parent_stmt = db.prepare_cached(PARENT_BOT_AGENTS_SQL)?;
    let mut non_helper_parents_by_agent: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    let parent_rows = by_parent_stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in parent_rows {
        let (parent_bot_id, agent) = row?;
        non_helper_parents_by_agent
            .entry(agent.clone())
            .or_default()
            .insert(parent_bot_id.clone());
        if bots.iter().any(|b| b.id == parent_bot_id)
            && !bots.iter().any(|other| other.id != parent_bot_id && other.agent_name == agent)
        {
            let list = map.entry(parent_bot_id).or_default();
            if !list.contains(&agent) {
                list.push(agent);
            }
        }
    }

    // Check helper-only status lazily via covering index `journal_launch_by_agent` only for the
    // handful of suffix-matched candidates, instead of joining every helper against `journal`.
    let mut has_helper_launch_stmt = db.prepare_cached(
        "SELECT 1 FROM journal l
         WHERE l.agent = ?1
           AND l.launch_key IS NOT NULL
           AND EXISTS (SELECT 1 FROM helpers h WHERE h.launch = l.id)
         LIMIT 1",
    )?;
    let mut has_non_helper_launch_stmt = db.prepare_cached(
        "SELECT 1 FROM journal l
         WHERE l.agent = ?1
           AND l.launch_key IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = l.id)
         LIMIT 1",
    )?;

    let mut distinct_stmt = db.prepare_cached(DISTINCT_CONVERSATION_AGENTS_SQL)?;
    let journal_agents: Vec<String> = distinct_stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;

    for agent in journal_agents {
        let owner = bots
            .iter()
            .find(|bot| bot.agent_name == agent)
            .or_else(|| {
                if !agent.contains('-') {
                    return None;
                }
                let tail = super::suffix(&agent);
                if tail.is_empty() {
                    return None;
                }
                bots.iter()
                    .find(|bot| bot.agent_name.contains('-') && super::suffix(&bot.agent_name) == tail)
            });
        if let Some(bot) = owner {
            if map.get(&bot.id).is_some_and(|list| list.contains(&agent)) {
                continue;
            }
            if non_helper_parents_by_agent
                .get(&agent)
                .is_some_and(|parents| !parents.contains(&bot.id))
            {
                continue;
            }
            if has_helper_launch_stmt.exists([&agent])?
                && !has_non_helper_launch_stmt.exists([&agent])?
            {
                continue;
            }
            map.entry(bot.id.clone()).or_default().push(agent);
        }
    }

    Ok(map)
}

/// Newest non-helper conversation line (`task`/`reply`) in `journal` for one candidate `agent` name of `bot`.
/// A turn that told the person nothing is no line, and a recurring check-in is none while its answer is awaited:
/// it would move the bot up for a minute every time it fires. One that got no answer is a line again.
fn newest_said_for_agent(
    db: &rusqlite::Connection,
    agent: &str,
    bot_id: &str,
) -> rusqlite::Result<Option<(String, String, String, i64, i64)>> {
    use rusqlite::OptionalExtension;
    db.prepare_cached(
        "SELECT j.kind, j.state, j.text, j.at_ms, j.id
         FROM journal j
         WHERE j.agent = ?1
           AND j.kind IN ('task', 'reply')
           AND j.id NOT IN (SELECT id FROM quiet_turns)
           AND NOT EXISTS (SELECT 1 FROM bot_outbox o
                           WHERE o.task = j.id AND o.checkin IS NOT NULL AND o.quiet = 1 AND o.outcome IS NULL)
           AND (j.parent_bot_id IS NULL OR j.parent_bot_id = ?2)
           AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = j.id)
           AND (j.reply_for IS NULL OR NOT EXISTS (
               SELECT 1 FROM journal hl
               WHERE hl.launch_key = j.reply_for
                 AND (EXISTS (SELECT 1 FROM helpers h WHERE h.launch = hl.id)
                      OR (hl.parent_bot_id IS NOT NULL AND hl.parent_bot_id != ?2))
           ))
           AND (j.address IS NULL OR j.created_ms IS NULL OR NOT EXISTS (
               SELECT 1 FROM journal hl
               WHERE hl.agent = j.agent
                 AND hl.launch_key IS NOT NULL
                 AND hl.core_id = j.core_id
                 AND hl.address = j.address
                 AND hl.created_ms = j.created_ms
                 AND (EXISTS (SELECT 1 FROM helpers h WHERE h.launch = hl.id)
                      OR (hl.parent_bot_id IS NOT NULL AND hl.parent_bot_id != ?2))
           ))
         ORDER BY j.id DESC
         LIMIT 1",
    )?
    .query_row(rusqlite::params![agent, bot_id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
    })
    .optional()
}

/// Newest non-helper session `(id, core_id, address, created_ms)` in `journal` for one candidate `agent` name of `bot`.
fn newest_session_for_agent(
    db: &rusqlite::Connection,
    agent: &str,
    bot_id: &str,
) -> rusqlite::Result<Option<(i64, String, String, u64)>> {
    use rusqlite::OptionalExtension;
    let launch: Option<(i64, String, String, u64)> = db
        .prepare_cached(
            "SELECT j.id, j.core_id, j.address, j.created_ms
             FROM journal j
             WHERE j.agent = ?1
               AND j.launch_key IS NOT NULL
               AND j.address IS NOT NULL
               AND j.created_ms IS NOT NULL
               AND (j.parent_bot_id IS NULL OR j.parent_bot_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = j.id)
               AND NOT EXISTS (SELECT 1 FROM warm_launches w WHERE w.launch = j.id AND w.first_task_ms IS NULL)
             ORDER BY j.id DESC
             LIMIT 1",
        )?
        .query_row(rusqlite::params![agent, bot_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;
    if launch.is_some() {
        return Ok(launch);
    }
    db.prepare_cached(
        "SELECT j.id, j.core_id, j.address, j.created_ms
         FROM journal j
         WHERE j.agent = ?1
           AND j.kind IN ('task', 'reply')
           AND j.address IS NOT NULL
           AND j.created_ms IS NOT NULL
           AND (j.parent_bot_id IS NULL OR j.parent_bot_id = ?2)
           AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = j.id)
           AND NOT EXISTS (SELECT 1 FROM warm_launches w WHERE w.launch = j.id AND w.first_task_ms IS NULL)
           AND (j.reply_for IS NULL OR NOT EXISTS (
               SELECT 1 FROM journal hl
               WHERE hl.launch_key = j.reply_for
                 AND (EXISTS (SELECT 1 FROM helpers h WHERE h.launch = hl.id)
                      OR EXISTS (SELECT 1 FROM warm_launches w WHERE w.launch = hl.id AND w.first_task_ms IS NULL)
                      OR (hl.parent_bot_id IS NOT NULL AND hl.parent_bot_id != ?2))
           ))
           AND NOT EXISTS (
               SELECT 1 FROM journal hl
               WHERE hl.agent = j.agent
                 AND hl.launch_key IS NOT NULL
                 AND hl.core_id = j.core_id
                 AND hl.address = j.address
                 AND hl.created_ms = j.created_ms
                 AND (EXISTS (SELECT 1 FROM helpers h WHERE h.launch = hl.id)
                      OR EXISTS (SELECT 1 FROM warm_launches w WHERE w.launch = hl.id AND w.first_task_ms IS NULL)
                      OR (hl.parent_bot_id IS NOT NULL AND hl.parent_bot_id != ?2))
           )
         ORDER BY j.id DESC
         LIMIT 1",
    )?
    .query_row(rusqlite::params![agent, bot_id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })
    .optional()
}

/// Resolves the bot's newest non-helper session `(id, core, address, created_ms)` across its
/// authoritative `noted_launch` and all candidate `journal.agent` names.
fn latest_session_tuple(
    db: &rusqlite::Connection,
    bot: &Bot,
    agents: &[String],
) -> rusqlite::Result<Option<(i64, String, String, u64)>> {
    use rusqlite::OptionalExtension;
    let mut best: Option<(i64, String, String, u64)> = None;
    if let Some(ref launch_key) = bot.noted_launch {
        if let Some(row) = db
            .prepare_cached(
                "SELECT j.id, j.core_id, j.address, j.created_ms
                 FROM journal j
                 WHERE j.launch_key = ?1
                   AND j.address IS NOT NULL
                   AND j.created_ms IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = j.id)
                   AND NOT EXISTS (SELECT 1 FROM warm_launches w WHERE w.launch = j.id AND w.first_task_ms IS NULL)
                 LIMIT 1",
            )?
            .query_row([launch_key], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .optional()?
        {
            best = Some(row);
        }
    }
    let fallback = std::slice::from_ref(&bot.agent_name);
    for agent in if agents.is_empty() { fallback } else { agents } {
        if let Some(row) = newest_session_for_agent(db, agent, &bot.id)? {
            if best.as_ref().is_none_or(|cur| row.0 > cur.0) {
                best = Some(row);
            }
        }
    }
    Ok(best)
}

/// The bot's newest non-helper session, returned as `latest_session` on `GET /api/bots`
/// so clients can resolve the current session without an extra `/api/profiles` round-trip.
fn latest_session(
    db: &rusqlite::Connection,
    bot: &Bot,
    agents: &[String],
) -> rusqlite::Result<Option<Value>> {
    Ok(latest_session_tuple(db, bot, agents)?.map(|(_, core, address, created_ms)| {
        json!({"core": core, "address": address, "created_ms": created_ms})
    }))
}

/// The newest line of the bot's conversation for the phone's list: what its agent was told or answered, or the
/// workspace's newest line in its history, whichever is later. A first task loses the standing instructions
/// before the person's words. Null for a bot with neither.
fn last_line(db: &rusqlite::Connection, bot: &Bot, agents: &[String]) -> rusqlite::Result<Value> {
    use rusqlite::OptionalExtension;
    let mut said: Option<(String, String, String, i64, i64)> = None;
    let fallback = std::slice::from_ref(&bot.agent_name);
    for agent in if agents.is_empty() { fallback } else { agents } {
        if let Some(row) = newest_said_for_agent(db, agent, &bot.id)? {
            let newer = match &said {
                None => true,
                Some(best) => (row.3, row.4) > (best.3, best.4),
            };
            if newer {
                said = Some(row);
            }
        }
    }
    let noted: Option<(String, String, i64)> = db
        // Only what the phone's chat shows from the bot's history: its notices.
        .prepare_cached("SELECT kind,text,at_ms FROM bot_history WHERE bot=?1 AND kind='notice' AND coalesce(code,'')!='person_message' ORDER BY id DESC LIMIT 1")?
        .query_row([&bot.id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()?;
    let (kind, state, text, at) = match (said, noted) {
        (Some(said), Some((kind, text, at))) if at > said.3 => (kind, String::new(), text, at),
        (Some((kind, state, text, at, _)), _) => (kind, state, text, at),
        (None, Some((kind, text, at))) => (kind, String::new(), text, at),
        (None, None) => return Ok(Value::Null),
    };
    let text = match text.find("\n\nMy first message:\n") {
        Some(at) if kind == "task" => &text[at + "\n\nMy first message:\n".len()..],
        _ => text.as_str(),
    };
    // The workspace's notes come off before the cut, so a long note never fills the line in place of the message.
    let text = if kind == "task" { without_notes(text) } else { text };
    let mut cut: String = text.chars().take(LAST_CHARS).collect();
    if cut.len() < text.len() {
        cut.push('…');
    }
    Ok(json!({"kind": kind, "state": state, "text": cut, "at_ms": at}))
}

/// A task without the workspace's notes, as the phone's chat shows it (`Transcript.task`): notes before the
/// message end at the last paragraph after their lead that is not one of their items; notes after it are cut off.
/// A task that is only notes keeps just their lead, which the chat shows as "SwarmHub notes for this bot".
fn without_notes(text: &str) -> &str {
    let lead = crate::warm::NOTE_LEAD;
    let mut text = text;
    if text.starts_with(lead) {
        let (mut offset, mut start) = (0, None);
        for (index, part) in text.split("\n\n").enumerate() {
            if index > 0 && !part.starts_with('-') && !part.starts_with(' ') {
                start = Some(offset);
            }
            offset += part.len() + 2;
        }
        match start {
            Some(start) => text = &text[start..],
            None => return lead,
        }
    }
    match text.find(&format!("\n\n{lead}")) {
        Some(at) => &text[..at],
        None => text,
    }
}

async fn list(State(w): State<Workspace>) -> Response {
    let history = w.history.clone();
    let sig = history.signature().ok();
    crate::history_http::read(&w.history, move |db| {
        directory_inner(db, sig.map(|v| (history.bots_cache(), v)))
    })
    .await
    .map(|body| Json(body).into_response())
    .unwrap_or_else(IntoResponse::into_response)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaybookScope {
    fleet: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaybookToggle {
    enabled: bool,
    #[serde(default)]
    fleet: bool,
}

fn playbook_scope(bot: &Bot, fleet: bool) -> &str {
    if fleet { "*" } else { &bot.id }
}

async fn list_playbooks(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let db = w.history.db().map_err(storage)?;
        let bot = super::one(&db, &id.to_ascii_lowercase()).map_err(storage)?.ok_or_else(unknown)?;
        let list = playbooks::list_views(&db, &bot.id, crate::history::now()).map_err(storage)?;
        Ok(Json(json!({"playbooks": list})).into_response())
    })())
}

async fn upsert_playbook(State(w): State<Workspace>, Path(id): Path<String>, bytes: Bytes) -> Response {
    answered((|| {
        let mut fields: serde_json::Map<String, Value> = body(&bytes, "Provide a playbook draft.")?;
        let fleet = fields.remove("fleet").map(serde_json::from_value).transpose()
            .map_err(|_| invalid("Provide a fleet boolean."))?.unwrap_or_default();
        let draft: playbooks::Draft = serde_json::from_value(Value::Object(fields))
            .map_err(|_| invalid("Provide a playbook draft."))?;
        let result = for_bot(&w, &id, |ctx, bot| {
            let scope = playbook_scope(bot, fleet);
            match playbooks::upsert(ctx.db, scope, &draft, true)? {
                Ok(()) => Ok(Ok(playbooks::view(ctx, scope, &draft.slug)?)),
                Err(error) => Ok(Err(error)),
            }
        })?;
        playbook_response(result.map_err(|error| invalid(&error))?)
    })())
}

async fn verify_playbook(
    State(w): State<Workspace>,
    Path((id, slug)): Path<(String, String)>,
    Query(query): Query<PlaybookScope>,
    bytes: Bytes,
) -> Response {
    answered((|| {
        let payload = if bytes.is_empty() {
            PlaybookScope::default()
        } else {
            body(&bytes, "Provide an optional fleet boolean.")?
        };
        let fleet = payload.fleet.or(query.fleet).unwrap_or_default();
        playbook_response(for_bot(&w, &id, |ctx, bot| {
            let scope = playbook_scope(bot, fleet);
            if playbooks::verify(ctx.db, scope, &slug, ctx.now)? {
                playbooks::view(ctx, scope, &slug)
            } else {
                Ok(None)
            }
        })?)
    })())
}

async fn toggle_playbook(
    State(w): State<Workspace>, Path((id, slug)): Path<(String, String)>, bytes: Bytes,
) -> Response {
    answered((|| {
        let change: PlaybookToggle = body(&bytes, "Provide an enabled boolean and optional fleet boolean.")?;
        playbook_response(for_bot(&w, &id, |ctx, bot| {
            let scope = playbook_scope(bot, change.fleet);
            if playbooks::set_enabled(ctx.db, scope, &slug, change.enabled)? {
                playbooks::view(ctx, scope, &slug)
            } else {
                Ok(None)
            }
        })?)
    })())
}

fn playbook_response(view: Option<playbooks::PlaybookView>) -> Result<Response, Refusal> {
    let view = view.ok_or_else(|| refusal(
        StatusCode::NOT_FOUND, "playbook_unknown", "No playbook with that slug in this scope.",
    ))?;
    Ok(Json(json!({"playbook": view})).into_response())
}

async fn memory(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered(
        crate::history_http::read(&w.history, move |db| super::memory::build(db, &id))
            .await
            .map_err(|_| storage(()))
            .and_then(|snap| snap.ok_or_else(unknown))
            .map(|snap| Json(snap).into_response()),
    )
}

async fn fleet_policy(State(w): State<Workspace>) -> Response {
    answered(tokio::task::spawn_blocking(move || {
        w.fleet_authority()
    })
    .await
    .map(|view| Json(view).into_response())
    .map_err(storage))
}

fn notes_view(db: &rusqlite::Connection) -> Result<Value, Refusal> {
    let notes = crate::fleet_notes::list(db).map_err(storage)?;
    let notes: Vec<Value> = notes
        .into_iter()
        .map(|note| json!({"key":note.key,"text":note.text,"author":note.author,"updated_ms":note.updated_ms}))
        .collect();
    Ok(json!({"notes":notes}))
}

async fn fleet_notes(State(w): State<Workspace>) -> Response {
    answered((|| {
        let db = w.history.db().map_err(storage)?;
        Ok(Json(notes_view(&db)?).into_response())
    })())
}

/// The person sets a fleet note, or clears it with `"text": null`.
fn save_fleet_note(history: &crate::history::History, bytes: &[u8]) -> Result<Value, Refusal> {
    const SHAPE: &str = "Send the note as {\"key\":\"...\",\"text\":\"...\"}; text null clears it.";
    let wanted: Value = body(bytes, SHAPE)?;
    let (Some(key), Some(text)) = (wanted.get("key").and_then(Value::as_str), wanted.get("text")) else {
        return Err(invalid(SHAPE));
    };
    let db = history.db().map_err(storage)?;
    match text {
        Value::Null => {
            crate::fleet_notes::clear(&db, key).map_err(storage)?;
        }
        Value::String(text) => {
            crate::fleet_notes::set(&db, key, text, "person", crate::history::now())
                .map_err(|refusal| invalid(&refusal.0))?;
        }
        _ => return Err(invalid(SHAPE)),
    }
    notes_view(&db)
}

async fn set_fleet_note(State(w): State<Workspace>, bytes: Bytes) -> Response {
    answered(save_fleet_note(&w.history, &bytes).map(|view| Json(view).into_response()))
}

#[derive(Deserialize, Default)]
struct FleetBoardQuery {
    state: Option<String>,
    channel: Option<String>,
    bot: Option<String>,
    limit: Option<usize>,
    query: Option<String>,
}

async fn fleet_board_list(
    State(w): State<Workspace>,
    Query(query): Query<FleetBoardQuery>,
) -> Response {
    if let Err(err) = super::board::normalize_state_filter(query.state.as_deref(), "all") {
        return invalid(&err).into_response();
    }
    let filter = super::board::ListFilter {
        state: query.state,
        channel: query.channel,
        bot: query.bot,
        limit: query.limit,
        query: query.query,
        reserved: false,
    };
    let generated_ms = crate::history::now();
    crate::history_http::read(&w.history, move |db| {
        let counts = super::board::counts(db)?;
        let entries = super::board::list_entries(db, &filter, "all", super::board::Viewer::Person)?.unwrap_or_default();
        Ok(json!({
            "generated_ms": generated_ms,
            "counts": counts,
            // What each filter (`?state=`) shows.
            "filters": {
                "new": counts.open, "claimed": counts.claimed, "done": counts.closed, "no_action": counts.no_action,
            },
            "entries": entries,
        }))
    })
    .await
    .map(|body| Json(body).into_response())
    .unwrap_or_else(IntoResponse::into_response)
}

async fn fleet_board_entry(State(w): State<Workspace>, Path(id): Path<i64>) -> Response {
    if id <= 0 {
        return invalid("Board entry id must be a positive integer.").into_response();
    }
    match crate::history_http::read(&w.history, move |db| {
        super::board::get_entry_with_history(db, id, super::board::Viewer::Person)
    })
    .await
    {
        Ok(Some(detail)) => Json(detail).into_response(),
        Ok(None) => refusal(
            StatusCode::NOT_FOUND,
            "board_unknown",
            "No board entry with this id exists.",
        )
        .into_response(),
        Err(error) => error.into_response(),
    }
}

/// Saves a bot and ends what the change ends.
pub(super) fn save(ctx: &super::Ctx<'_>, wanted: &Registration) -> rusqlite::Result<Result<Bot, Refused>> {
    save_as(ctx, wanted, None)
}

pub(super) fn save_as(
    ctx: &super::Ctx<'_>, wanted: &Registration, actor: Option<&Bot>,
) -> rusqlite::Result<Result<Bot, Refused>> {
    if let Some(template) = wanted.template.as_deref()
        && !crate::ai_accounts::template_registered(ctx.db, template.trim())?
    {
        return Ok(Err(Refused::Invalid("This AI account no longer exists.".into())));
    }
    let before = super::one(ctx.db, &wanted.id.to_ascii_lowercase())?;
    let new = before.is_none();
    let browser = super::browser::holder_id(ctx)?;
    Ok(match super::register(ctx.db, wanted, ctx.now)? {
        Ok((bot, change)) => {
            if let Some(old) = &before && old.template != bot.template {
                super::quota_fallback::template_changed(ctx, old, &bot, actor)?;
            }
            // A new main bot has the browser when nobody was given it.
            super::browser::moved(ctx, browser.as_deref())?;
            if change.messaging_off {
                rules::stop(ctx, &bot, rules::Why::Switch)?;
            }
            // A bot is created with its mission: the standing direction it works on from its first hour.
            match wanted.mission.as_deref().map(str::trim).filter(|mission| new && !mission.is_empty()) {
                Some(mission) => missions::set(ctx, &bot, mission, &missions::Options::default(), missions::Author::Person)?
                    .map(|_| bot)
                    .map_err(Refused::Invalid),
                None => Ok(bot),
            }
        }
        Err(why) => Err(why),
    })
}

fn forget(ctx: &super::Ctx<'_>, bot: &Bot) -> rusqlite::Result<()> {
    let browser = super::browser::holder_id(ctx)?;
    ctx.db.execute("UPDATE browser_box_cleanup SET pending=1,remove_network=1,remove_profile=1,deleted=1 WHERE bot=?1", [&bot.id])?;
    rules::stop(ctx, bot, rules::Why::Removed)?;
    missions::stop(ctx, &bot.id)?;
    ctx.db.execute(
        "UPDATE bot_checkins SET state='cancelled',next_ms=NULL WHERE bot=?1 AND state='planned'",
        [&bot.id],
    )?;
    ctx.db.execute(
        "UPDATE bot_promises SET state='dropped',closed_ms=?2,note='The bot was removed.' WHERE bot=?1 AND state IN ('open','raised','overdue')",
        rusqlite::params![bot.id, ctx.now],
    )?;
    ctx.db.execute(
        "UPDATE bot_outbox SET state='dropped',detail='The bot was removed.' WHERE bot=?1 AND state IN ('pending','deferred')
           AND NOT EXISTS (SELECT 1 FROM job_deliveries WHERE outbox=bot_outbox.id)",
        [&bot.id],
    )?;
    ctx.db.execute(
        "UPDATE bots SET removed_ms=?2,main=0 WHERE id=?1",
        rusqlite::params![bot.id, ctx.now],
    )?;
    super::quota_fallback::forget(ctx.db, &bot.id)?;
    super::browser::removed(ctx, &bot.id, browser.as_deref())?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sync {
    bots: Vec<Registration>,
    /// The list is all of the app's bots on this server: a bot that is not in it is removed.
    #[serde(default)]
    replace: bool,
}

const SYNC_SHAPE: &str = "Send bots: a list of bots, each with an id and a name.";

/// A bot whose request changed a field that was changed on the server too: the bot as the server has it now. Or,
/// `removed`, a bot removed on the server that a client which never read it sent again.
fn conflict(bot: &Bot, removed: bool) -> Value {
    let mut answer = json!({"id":bot.id,"conflict":true,"bot":bot});
    if removed {
        answer["removed"] = true.into();
    }
    answer
}

async fn verify_registration(w: &Workspace, wanted: &mut Registration) -> Result<(), Refusal> {
    if wanted.expected_tool_review {
        let role = crate::bot_agent_settings::ReviewedRole::load(
            &*w.history.db().map_err(storage)?, &wanted.id.to_ascii_lowercase(),
        ).map_err(storage)?.ok_or_else(|| invalid(crate::bot_agent_settings::ROLE_UNAVAILABLE))?;
        role.validate(w).await.map_err(|_| invalid(crate::bot_agent_settings::ROLE_UNAVAILABLE))?;
        wanted.verified_role = Some(role);
    }
    Ok(())
}

async fn sync(State(w): State<Workspace>, bytes: Bytes) -> Response {
    let _account_guard = crate::ai_accounts::MUTATION.lock().await;
    answered(async {
        let mut wanted: Sync = body(&bytes, SYNC_SHAPE)?;
        if wanted.bots.len() > 200 {
            return Err(invalid("A server takes at most 200 bots."));
        }
        for bot in &mut wanted.bots {
            verify_registration(&w, bot).await?;
        }
        let (saved, removed) = sync_bots(&w.history, &wanted)?;
        // The removal has committed: a removed bot's browser box, network and profile go with it.
        for bot in removed {
            crate::browser_box::finish_bot_removal(w.clone(), bot);
        }
        desk::kick();
        Ok(Json(saved).into_response())
    }.await)
}

/// Saves the bots and answers the directory. A bot refused for a conflict (`base_revision`) is listed in
/// `conflicts` and the others are saved; any other refusal saves none.
fn sync_bots(history: &crate::history::History, wanted: &Sync) -> Result<(Value, Vec<String>), Refusal> {
    if wanted.bots.len() > 200 {
        return Err(invalid("A server takes at most 200 bots."));
    }
    super::attempt(history, |ctx| {
        let (mut kept, mut conflicts) = (Vec::new(), Vec::new());
        for bot in &wanted.bots {
            match save(ctx, bot)? {
                Ok(bot) => kept.push(bot.id),
                Err(Refused::Conflict(current)) => {
                    kept.push(current.id.clone());
                    conflicts.push(conflict(&current, false));
                }
                Err(Refused::Removed(gone)) => conflicts.push(conflict(&gone, true)),
                Err(Refused::Invalid(why)) => return Ok(Err(format!("{} ({why})", bot.id))),
            }
        }
        let mut removed = Vec::new();
        if wanted.replace {
            for bot in super::all(ctx.db)? {
                if !kept.contains(&bot.id) {
                    forget(ctx, &bot)?;
                    removed.push(bot.id);
                }
            }
        }
        let mut answer = directory(ctx.db)?;
        if !conflicts.is_empty() {
            answer["conflicts"] = conflicts.into();
        }
        Ok(Ok((answer, removed)))
    })
    .map_err(storage)?
    .map_err(|why| invalid(&format!("This bot could not be saved: {why}")))
}

async fn update(State(w): State<Workspace>, Path(id): Path<String>, bytes: Bytes) -> Response {
    let _account_guard = crate::ai_accounts::MUTATION.lock().await;
    answered(async {
        let mut wanted: Registration = update_registration(id, &bytes)?;
        verify_registration(&w, &mut wanted).await?;
        let bot = save_update(&w.history, &wanted)?;
        if wanted.template.is_some() {
            crate::fast_desk::invalidate_warm_acp();
            desk::rotate_idle_templates_now(w.clone());
        }
        desk::kick();
        let mut answer = json!({"bot":bot});
        if let Some(role) = wanted.verified_role {
            answer["reviewed_role"] = json!(role);
        }
        Ok(Json(answer).into_response())
    }.await)
}

fn update_registration(id: String, bytes: &[u8]) -> Result<Registration, Refusal> {
    let mut wanted: Value = body(bytes, "Send the fields of the bot that change.")?;
    if !wanted.is_object() {
        return Err(invalid("Send the fields of the bot that change."));
    }
    wanted["id"] = id.into();
    serde_json::from_value(wanted).map_err(|_| invalid("Send the fields of the bot that change."))
}

#[cfg(test)]
fn update_bot(history: &crate::history::History, id: String, bytes: &[u8]) -> Result<Bot, Refusal> {
    save_update(history, &update_registration(id, bytes)?)
}

/// A conflict (`base_revision`) answers 409 with the bot's current settings.
fn save_update(history: &crate::history::History, wanted: &Registration) -> Result<Bot, Refusal> {
    super::attempt(history, |ctx| save(ctx, wanted))
        .map_err(storage)?
        .map_err(|refused| match refused {
            Refused::Conflict(current) => (StatusCode::CONFLICT, Json(conflict(&current, false))),
            Refused::Removed(gone) => (StatusCode::CONFLICT, Json(conflict(&gone, true))),
            Refused::Invalid(why) => invalid(&why),
        })
}

/// Runs `work` for the bot with this id, or answers that there is none.
fn for_bot<T>(
    w: &Workspace,
    id: &str,
    work: impl FnOnce(&super::Ctx<'_>, &Bot) -> rusqlite::Result<T>,
) -> Result<T, Refusal> {
    let id = id.to_ascii_lowercase();
    super::write(&w.history, |ctx| match super::one(ctx.db, &id)? {
        Some(bot) => Ok(Some(work(ctx, &bot)?)),
        None => Ok(None),
    })
    .map_err(storage)?
    .ok_or_else(unknown)
}

async fn remove(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let bot = for_bot(&w, &id, |ctx, bot| forget(ctx, bot).map(|()| bot.id.clone()))?;
        // The removal has committed: the bot's browser box, network and profile go with it.
        crate::browser_box::finish_bot_removal(w.clone(), bot.clone());
        desk::kick();
        Ok(Json(json!({"removed":bot})).into_response())
    })())
}

async fn stop(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let ended = for_bot(&w, &id, |ctx, bot| {
            rules::stop(ctx, bot, rules::Why::Person)
        })?;
        desk::kick();
        Ok(Json(json!({"ended":ended})).into_response())
    })())
}

/// The person's answer to a bot's proposal for a new bot, reported by the app that showed the card and created it.
async fn decide_proposal(State(w): State<Workspace>, Path(id): Path<String>, bytes: Bytes) -> Response {
    answered((|| {
        let decision: create::ProposalDecision = body(
            &bytes,
            "Send proposal, name and outcome (created or declined), for a created bot its id as bot, and optionally initial_brief and by_person.",
        )?;
        let answer = for_bot(&w, &id, |ctx, bot| create::decided(ctx, bot, &decision))?.map_err(|why| match why {
            create::DecisionRefusal::NotRegistered => refusal(
                StatusCode::CONFLICT,
                "bot_not_registered",
                "The new bot is not registered on this server yet. Register it, then send this again.",
            ),
            create::DecisionRefusal::Invalid(why) => invalid(why),
        })?;
        desk::kick();
        Ok(Json(json!({"decision":answer})).into_response())
    })())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    through: i64,
}

async fn read(State(w): State<Workspace>, Path(id): Path<String>, bytes: Bytes) -> Response {
    answered((|| {
        let read: Read = body(
            &bytes,
            "Send through: the id of the newest history line that was read.",
        )?;
        let through = for_bot(&w, &id, |ctx, bot| {
            ctx.db.execute(
                "UPDATE bots SET read_through=max(read_through,?2) WHERE id=?1",
                rusqlite::params![bot.id, read.through],
            )?;
            Ok(bot.read_through.max(read.through))
        })?;
        Ok(Json(json!({"read_through":through})).into_response())
    })())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryQuery {
    bot: Option<String>,
    kind: Option<String>,
    after: Option<i64>,
    before: Option<i64>,
    limit: Option<usize>,
    #[serde(default)]
    include_person: Option<String>,
    #[serde(default)]
    compact: Option<String>,
}

async fn history(State(w): State<Workspace>, Query(query): Query<HistoryQuery>) -> Response {
    crate::history_http::read(&w.history, move |db| history_payload(db, &query))
        .await
        .map(|body| Json(body).into_response())
        .unwrap_or_else(IntoResponse::into_response)
}

/// What the main bot decided for the person in the last seven days. Nothing of it notifies.
async fn card_decisions(State(w): State<Workspace>) -> Response {
    crate::history_http::read(&w.history, |db| super::card_fallback::decisions(db, crate::history::now()))
        .await
        .map(|decisions| Json(json!({"decisions": decisions})).into_response())
        .unwrap_or_else(IntoResponse::into_response)
}

fn history_payload(db: &rusqlite::Connection, query: &HistoryQuery) -> rusqlite::Result<Value> {
    let limit = query.limit.unwrap_or(PAGE).clamp(1, 500);
    let bot = query.bot.as_deref().map(str::to_ascii_lowercase);
    let include_person = query
        .include_person
        .as_deref()
        .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    let compact = bot.as_deref().is_some_and(|b| !b.is_empty())
        && query
            .compact
            .as_deref()
            .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    let mut items = rules::entries(
        db,
        &rules::Lines {
            bot: bot.as_deref(),
            kind: query.kind.as_deref(),
            after: query.after,
            before: query.before,
            limit: limit + 1,
            include_person,
        },
    )?;
    let more = items.len() > limit;
    if more {
        // The extra line is the one furthest from where the reader is.
        if query.after.is_some() && query.before.is_none() {
            items.pop();
        } else {
            items.remove(0);
        }
    }
    if compact {
        let cards = super::card_life::feed_for_bot(db, bot.as_deref().unwrap_or_default(), crate::history::now())?;
        let max_id: i64 = db.query_row("SELECT coalesce(max(id), 0) FROM bot_history", [], |row| row.get(0))?;
        return Ok(json!({"items": items, "more": more, "cards": cards, "max_id": max_id}));
    }
    // Every bot's newest goal comes with the feed the app already reads, so the app shows a goal the
    // workspace advanced while it was closed without asking again.
    let goals = goals::latest_all(db)?;
    let missions = missions::latest_all(db, crate::history::now())?;
    let sleeping: Vec<String> = db.prepare_cached("SELECT id FROM bots WHERE sleeping AND removed_ms IS NULL")
        .and_then(|mut stmt| stmt.query_map([], |row| row.get(0))?.collect())?;
    let bots = super::all(db)?;
    let fallbacks = quota_fallbacks(db, &bots)?;
    let windows = blocked_windows(db, &bots)?;
    let revisions = revisions(&bots);
    // Every card's state, so the app greys out the ones that no longer hold (`card_life`).
    let cards = super::card_life::feed(db, crate::history::now())?;
    let max_id: i64 = db.query_row("SELECT coalesce(max(id), 0) FROM bot_history", [], |row| row.get(0))?;
    Ok(json!({"items":items,"more":more,"max_id":max_id,"goals":goals,"missions":missions,"sleeping_bots":sleeping,
            "quota_fallbacks":fallbacks,"blocked_windows":windows,"bot_revisions":revisions,"cards":cards,
            // The app then waits for a card's state before it alerts: the main bot may have the card first.
            "card_jarvis_first":super::card_fallback::Config::load(db)?.card_jarvis_first}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotJournalQuery {
    before: Option<i64>,
    after: Option<i64>,
    limit: Option<usize>,
    #[serde(default)]
    markup: Option<String>,
}

async fn bot_journal(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(query): Query<BotJournalQuery>,
) -> Response {
    let want_markup = query
        .markup
        .as_deref()
        .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    let limit = query.limit.unwrap_or(60).clamp(1, 100);
    let id = id.to_ascii_lowercase();
    match crate::history_http::read(&w.history, move |db| {
        bot_journal_payload(db, &id, query.before, query.after, limit, want_markup)
    })
    .await
    {
        Ok(Some(body)) => Json(body).into_response(),
        Ok(None) => unknown().into_response(),
        Err(err) => err.into_response(),
    }
}

fn bot_journal_payload(
    db: &rusqlite::Connection,
    bot_id: &str,
    before: Option<i64>,
    after: Option<i64>,
    limit: usize,
    want_markup: bool,
) -> rusqlite::Result<Option<Value>> {
    let Some(bot) = super::one(db, bot_id)? else {
        return Ok(None);
    };
    let bots = super::all(db)?;
    let agents_map = agents_by_bot(db, &bots)?;
    let agents = agents_map.get(&bot.id).map(Vec::as_slice).unwrap_or(&[]);
    let Some((_, core, address, created_ms)) = latest_session_tuple(db, &bot, agents)? else {
        return Ok(Some(json!({
            "session": null,
            "items": [],
            "before": null,
            "more": false
        })));
    };
    let page = crate::history::History::page_from_with_options(
        db,
        &core,
        &address,
        created_ms,
        before,
        after,
        limit,
    )?;
    let page = if want_markup { page.with_markup() } else { page };
    let mut body = serde_json::to_value(page).unwrap_or_else(|_| json!({"items": [], "before": null}));
    body["session"] = json!({"core": core, "address": address, "created_ms": created_ms});
    Ok(Some(body))
}

/// Each bot's revision, so the app reads the directory again only after a bot was changed on the server.
fn revisions(bots: &[Bot]) -> serde_json::Map<String, Value> {
    bots.iter().map(|bot| (bot.id.clone(), bot.revision.into())).collect()
}

/// Each bot's quota fallback setting and the fallback it is on (null when none), for the feed the app polls.
fn quota_fallbacks(db: &rusqlite::Connection, bots: &[Bot]) -> rusqlite::Result<Vec<Value>> {
    bots.iter()
        .map(|bot| {
            let on = super::quota_fallback::view(db, &bot.id)?.unwrap_or(Value::Null);
            Ok(json!({"bot":bot.id,"fallback":bot.fallback,"quota_fallback":on}))
        })
        .collect()
}

/// The bots whose own session stands at a window, since when and in which terminal, for the feed the app polls.
fn blocked_windows(db: &rusqlite::Connection, bots: &[Bot]) -> rusqlite::Result<Vec<Value>> {
    let windows = desk::standing_windows(db, crate::history::now())?;
    Ok(bots
        .iter()
        .filter_map(|bot| {
            let window = windows.get(&bot.id)?;
            Some(json!({"bot":bot.id,"since_ms":window.since_ms,"terminal":window.terminal}))
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewGoal {
    objective: String,
    #[serde(default)]
    step_limit: Option<i64>,
    #[serde(default)]
    budget_usd: Option<f64>,
    #[serde(default)]
    per_goal_budget: bool,
    #[serde(default)]
    attachments: Vec<String>,
}

async fn goal(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let view = for_bot(&w, &id, |ctx, bot| {
            let goal = goals::latest(ctx.db, &bot.id)?;
            Ok(json!({"goal":goal, "warnings":super::stalls::for_item(ctx, &bot.id, "stuck_waiting_goal")?}))
        })?;
        Ok(Json(view).into_response())
    })())
}

/// Sets the bot's goal. The workspace types its steps from here on, also with no app open.
async fn set_goal(State(w): State<Workspace>, Path(id): Path<String>, bytes: Bytes) -> Response {
    answered((|| {
        let wanted: NewGoal = body(&bytes, "Send the objective in words, and optionally step_limit, budget_usd, per_goal_budget, and attachments.")?;
        let set = for_bot(&w, &id, |ctx, bot| {
            goals::start_with(
                ctx,
                bot,
                &wanted.objective,
                goals::StartOptions {
                    step_limit: wanted.step_limit,
                    budget_usd: wanted.budget_usd,
                    per_goal_budget: wanted.per_goal_budget,
                    attachments: wanted.attachments.clone(),
                },
            )
        })?
        .map_err(|why| invalid(&why))?;
        desk::kick();
        Ok((StatusCode::CREATED, Json(json!({"goal":set}))).into_response())
    })())
}

async fn stop_goal(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let stopped = for_bot(&w, &id, |ctx, bot| goals::stop(ctx, &bot.id))?;
        let Some(stopped) = stopped else {
            return Err(refusal(StatusCode::CONFLICT, "no_goal", "This bot has no active goal."));
        };
        Ok(Json(json!({"goal":stopped})).into_response())
    })())
}

async fn resume_goal(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let resumed = for_bot(&w, &id, |ctx, bot| goals::resume(ctx, &bot.id))?;
        let Some(resumed) = resumed else {
            return Err(refusal(StatusCode::CONFLICT, "not_waiting", "This bot has no goal that is waiting."));
        };
        desk::kick();
        Ok(Json(json!({"goal":resumed})).into_response())
    })())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewMission {
    /// Left out, only the settings below change (the Heartbeat switch); empty, the mission is cleared.
    #[serde(default)]
    objective: Option<String>,
    #[serde(default)]
    interval_seconds: Option<i64>,
    #[serde(default)]
    daily_budget_usd: Option<f64>,
    /// Take the daily budget away.
    #[serde(default)]
    no_budget: bool,
    #[serde(default)]
    wake_mode: Option<missions::WakeMode>,
}

#[derive(Deserialize)]
struct JournalQuery {
    limit: Option<i64>,
}

/// The bot's newest mission with its metrics and the end of its journal.
async fn mission(State(w): State<Workspace>, Path(id): Path<String>, Query(query): Query<JournalQuery>) -> Response {
    answered((|| {
        let limit = query.limit.unwrap_or(100).clamp(1, 500);
        let found = for_bot(&w, &id, |ctx, bot| {
            let Some(mission) = missions::latest(ctx.db, &bot.id, ctx.now)? else {
                return Ok(json!({"mission":null,"journal":[], "warnings":[]}));
            };
            let journal = missions::journal(ctx.db, mission.id, limit)?;
            Ok(json!({"mission":mission,"journal":journal, "warnings":super::stalls::for_item(ctx, &bot.id, "sleeping_active_mission")?}))
        })?;
        Ok(Json(found).into_response())
    })())
}

/// Sets the bot's mission, changes the one it has, or clears/stops it when `objective` is empty. Without an
/// `objective` only the rhythm, wake mode and budget change.
async fn set_mission(State(w): State<Workspace>, Path(id): Path<String>, bytes: Bytes) -> Response {
    answered((|| {
        let wanted: NewMission = body(&bytes, "Send the objective in words (empty clears the mission; left out, only the settings change), and optionally interval_seconds, daily_budget_usd, no_budget or wake_mode.")?;
        let set = for_bot(&w, &id, |ctx, bot| {
            let options = missions::Options {
                interval_seconds: wanted.interval_seconds,
                daily_budget_usd: wanted.daily_budget_usd,
                no_budget: wanted.no_budget,
                wake_mode: wanted.wake_mode,
            };
            match wanted.objective.as_deref() {
                Some(objective) => missions::save_or_clear(ctx, bot, objective, &options, missions::Author::Person),
                None => missions::save_settings(ctx, bot, &options),
            }
        })?
        .map_err(|why| invalid(&why))?;
        desk::kick();
        Ok(Json(json!({"mission":set})).into_response())
    })())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChiefMission {
    chief: String,
    objective: String,
    reason: String,
}

async fn plant_mission(State(w): State<Workspace>, Path(id): Path<String>, bytes: Bytes) -> Response {
    answered((|| {
        let wanted: ChiefMission = body(&bytes, "Send the creating main bot, objective and reason.")?;
        let mission = for_bot(&w, &id, |ctx, bot| missions::plant(ctx, bot, &wanted.chief, &wanted.objective, &wanted.reason))?
            .map_err(|why| invalid(&why))?;
        desk::kick();
        Ok(Json(json!({"mission":mission})).into_response())
    })())
}

fn changed_mission(
    w: &Workspace,
    id: &str,
    change: impl FnOnce(&super::Ctx<'_>, &str) -> rusqlite::Result<Option<missions::Mission>>,
    kind: &str,
    refused: &str,
) -> Result<Response, Refusal> {
    let changed = for_bot(w, id, |ctx, bot| change(ctx, &bot.id))?;
    let Some(changed) = changed else {
        return Err(refusal(StatusCode::CONFLICT, kind, refused));
    };
    desk::kick();
    Ok(Json(json!({"mission":changed})).into_response())
}

async fn pause_mission(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        for_bot(&w, &id, |ctx, bot| Ok(missions::pause(ctx, &bot.id)))?
            .map_err(|why| refusal(StatusCode::CONFLICT, "mission_pause_disabled", &why))?;
        Ok(Json(json!({"mission": null})).into_response())
    })())
}

async fn resume_mission(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered(changed_mission(&w, &id, missions::resume, "no_mission", "This bot has no live mission."))
}

async fn run_mission(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered(changed_mission(&w, &id, missions::run_now, "not_idle", "This bot has no active mission between cycles."))
}

async fn stop_mission(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered(changed_mission(&w, &id, missions::stop, "no_mission", "This bot has no mission."))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MissionNote {
    text: String,
}

/// The person keeps a fact or decision in the mission's journal: every later cycle reads it.
async fn note_mission(State(w): State<Workspace>, Path(id): Path<String>, bytes: Bytes) -> Response {
    answered((|| {
        let wanted: MissionNote = body(&bytes, "Send the note as text.")?;
        for_bot(&w, &id, |ctx, bot| missions::note_by_person(ctx, bot, &wanted.text))?.map_err(|why| invalid(&why))?;
        Ok(Json(json!({"kept":true})).into_response())
    })())
}

async fn approve_goal(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let approved = for_bot(&w, &id, |ctx, bot| super::subtasks::approve_plan(ctx, &bot.id))?;
        let Some(approved) = approved else {
            return Err(refusal(
                StatusCode::CONFLICT,
                "not_awaiting_approval",
                "This bot has no multi-bot goal plan awaiting approval.",
            ));
        };
        desk::kick();
        Ok(Json(json!({"goal":approved})).into_response())
    })())
}

async fn goal_subtasks(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let payload = for_bot(&w, &id, |ctx, bot| {
            let Some(goal) = goals::latest(ctx.db, &bot.id)? else {
                return Ok(json!({"goal_id": null, "subtasks": [], "facts": []}));
            };
            let facts = super::subtasks::facts_for_goal(ctx.db, goal.id)?;
            Ok(json!({
                "goal_id": goal.id,
                "plan_approval": goal.plan_approval,
                "subtasks": goal.subtasks,
                "facts": facts,
            }))
        })?;
        Ok(Json(payload).into_response())
    })())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Which {
    /// Also what has ended.
    #[serde(default)]
    all: Option<String>,
}

fn wants_all(which: &Which) -> bool {
    which
        .all
        .as_deref()
        .is_some_and(|all| all != "0" && all != "false")
}

async fn exchanges(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(which): Query<Which>,
) -> Response {
    answered((|| {
        let all = wants_all(&which);
        let found = for_bot(&w, &id, |ctx, bot| rules::exchanges(ctx.db, &bot.id, !all))?;
        Ok(Json(json!({"exchanges":found})).into_response())
    })())
}

async fn checkins(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(which): Query<Which>,
) -> Response {
    answered((|| {
        let all = wants_all(&which);
        let (found, set) = for_bot(&w, &id, |ctx, bot| {
            Ok((
                plans::checkins(ctx.db, Some(&bot.id), all)?.into_iter().map(|item| {
                    let mut value = json!(item);
                    value["trigger"] = json!(item.schedule.words(ctx));
                    value
                }).collect::<Vec<_>>(),
                ctx.set.clone(),
            ))
        })?;
        Ok(Json(json!({"checkins":found,"limit":set.checkins_per_bot,"gap_seconds":set.checkin_gap_seconds}))
            .into_response())
    })())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    what: String,
    when: plans::When,
}

async fn plan(State(w): State<Workspace>, Path(id): Path<String>, bytes: Bytes) -> Response {
    answered((|| {
        let wanted: Plan = body(
            &bytes,
            "Send what (words for the bot) and when, such as {\"when\":\"in\",\"seconds\":1800}.",
        )?;
        let planned = for_bot(&w, &id, |ctx, bot| {
            plans::plan(ctx, bot, &wanted.when, &wanted.what, "person")
        })?
        .map_err(|why| refusal(StatusCode::CONFLICT, "refused", &why))?;
        Ok((StatusCode::CREATED, Json(json!({"checkin":planned}))).into_response())
    })())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckinControl { enabled: bool, revision: i64 }

async fn checkin_enabled(State(w): State<Workspace>, Path((id, checkin)): Path<(String,i64)>, bytes: Bytes) -> Response {
    answered((|| {
        let change: CheckinControl = body(&bytes, "Specify enabled and the check-in revision.")?;
        let updated = for_bot(&w, &id, |ctx, bot| {
            Ok(plans::set_enabled(ctx, &bot.id, checkin, change.enabled, change.revision)?.map(|item| {
                let mut value = json!(item);
                value["trigger"] = json!(item.schedule.words(ctx));
                value
            }))
        })?.map_err(|why| refusal(StatusCode::CONFLICT, "checkin_changed", why))?;
        Ok(Json(updated).into_response())
    })())
}

async fn cancel(State(w): State<Workspace>, Path((id, checkin)): Path<(String, i64)>) -> Response {
    answered((|| {
        if !for_bot(&w, &id, |ctx, bot| plans::cancel(ctx, &bot.id, checkin))? {
            return Err(refusal(
                StatusCode::NOT_FOUND,
                "checkin_unknown",
                "This bot has no planned check-in with this id.",
            ));
        }
        Ok(Json(json!({"cancelled":checkin})).into_response())
    })())
}

/// The person cancels one open ask or hand-off this bot sent or received.
async fn cancel_exchange(State(w): State<Workspace>, Path((id, message)): Path<(String, i64)>) -> Response {
    answered((|| {
        let said = for_bot(&w, &id, |ctx, bot| {
            if !rules::message(ctx.db, message)?.is_some_and(|m| m.sender == bot.id || m.receiver == bot.id) {
                return Ok(Err(format!("{} has no ask or hand-off #{message}.", bot.name)));
            }
            rules::cancel(ctx, message)
        })?
        .map_err(|why| refusal(StatusCode::CONFLICT, "exchange_closed", &why))?;
        desk::kick();
        Ok(Json(json!({"cancelled": message, "said": said})).into_response())
    })())
}

async fn promises(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(which): Query<Which>,
) -> Response {
    answered((|| {
        let all = wants_all(&which);
        let found = for_bot(&w, &id, |ctx, bot| {
            plans::promises(ctx.db, Some(&bot.id), all)
        })?;
        Ok(Json(json!({"promises":found})).into_response())
    })())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Close {
    /// `done` or `dropped`.
    state: String,
    note: Option<String>,
}

async fn close_promise(
    State(w): State<Workspace>,
    Path((id, promise)): Path<(String, i64)>,
    bytes: Bytes,
) -> Response {
    answered((|| {
        let close: Close = body(&bytes, "Send state: done or dropped.")?;
        if !matches!(close.state.as_str(), "done" | "dropped") {
            return Err(invalid("Send state: done or dropped."));
        }
        if !for_bot(&w, &id, |ctx, bot| {
            plans::settle(ctx, &bot.id, promise, &close.state, close.note.as_deref())
        })? {
            return Err(refusal(
                StatusCode::NOT_FOUND,
                "promise_unknown",
                "This bot has no open promise with this id.",
            ));
        }
        Ok(Json(json!({"closed":promise,"state":close.state})).into_response())
    })())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTodo {
    title: String,
    status: Option<String>,
    eta: Option<String>,
    parent_id: Option<i64>,
    #[serde(default)]
    depends_on: Vec<i64>,
    sort_order: Option<i64>,
    detail: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchTodo {
    status: Option<String>,
    title: Option<String>,
    detail: Option<String>,
    eta: Option<String>,
    #[serde(default)]
    force: bool,
    #[serde(default, deserialize_with = "present_parent")]
    parent_id: Option<Option<i64>>,
    depends_on: Option<Vec<i64>>,
}

fn present_parent<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<i64>>, D::Error> {
    Option::<i64>::deserialize(d).map(Some)
}

async fn bot_todos(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    answered((|| {
        let found = for_bot(&w, &id, |ctx, bot| super::todos::open(ctx.db, &bot.id, false, 200))?;
        Ok(Json(json!({"todos": found})).into_response())
    })())
}

async fn create_todo(State(w): State<Workspace>, Path(id): Path<String>, bytes: Bytes) -> Response {
    answered((|| {
        let wanted: NewTodo = body(
            &bytes,
            "Send a todo title and any optional status, eta, parent_id, depends_on, sort_order, or detail.",
        )?;
        super::todos::validate_sort_order(wanted.sort_order)
            .map_err(|why| refusal(StatusCode::BAD_REQUEST, "invalid", &why))?;
        let item = super::todos::Placement {
            parent_id: wanted.parent_id,
            depends_on: wanted.depends_on,
            detail: wanted.detail,
        }
        .into_item(wanted.title, wanted.status, wanted.eta);
        let created = for_bot(&w, &id, |ctx, bot| {
            let created = super::todos::create_one(ctx.db, &bot.id, item, "user", ctx.now, wanted.sort_order)?;
            if created.as_ref().is_ok_and(super::todos::actionable) {
                super::todos::user_wake(ctx, &bot.id)?;
            }
            Ok(created)
        })?
        .map_err(|why| invalid(&why))?;
        Ok((StatusCode::CREATED, Json(json!({"todo": created}))).into_response())
    })())
}

async fn create_todo_plan(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    answered((|| {
        let plan: super::todos::Plan = body(&bytes, "Send an object with an items array.")?;
        let created = for_bot(&w, &id, |ctx, bot| {
            let created = super::todos::create_plan(ctx.db, &bot.id, plan.items, "user", ctx.now)?;
            if created.as_ref().is_ok_and(|plan| plan.todos.iter().any(super::todos::actionable)) {
                super::todos::user_wake(ctx, &bot.id)?;
            }
            Ok(created)
        })?
        .map_err(|why| invalid(&why))?;
        Ok((StatusCode::CREATED, Json(created)).into_response())
    })())
}

/// Idempotent batch upsert of passive external mirrored todos (`source = 'external'`).
/// Never wakes the bot (`user_wake` / `desk::kick` are intentionally NOT called).
async fn upsert_external_todos(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    answered((|| {
        let request: super::todos::ExternalTodoUpsertRequest = body(
            &bytes,
            "Send an object with an items array of external todos and optional prune_missing or source_prefix.",
        )?;
        let synced = for_bot(&w, &id, |ctx, bot| {
            super::todos::upsert_external(ctx.db, &bot.id, request, ctx.now)
        })?
        .map_err(|why| invalid(&why))?;
        Ok(Json(synced).into_response())
    })())
}

async fn update_todo(
    State(w): State<Workspace>,
    Path((id, todo)): Path<(String, i64)>,
    bytes: Bytes,
) -> Response {
    answered((|| {
        let help =
            "Send a title, status, detail, eta, parent_id, or depends_on to update the todo.";
        let patch: PatchTodo = body(&bytes, help)?;
        if patch.title.is_none()
            && patch.status.is_none()
            && patch.detail.is_none()
            && patch.eta.is_none()
            && patch.parent_id.is_none()
            && patch.depends_on.is_none()
        {
            return Err(invalid(help));
        }
        let updated = for_bot(&w, &id, |ctx, bot| {
            let before = super::todos::one(ctx.db, &bot.id, todo)?;
            let starting = patch.status.as_deref() == Some("in_progress");
            let updated = super::todos::patch(
                ctx.db,
                &bot.id,
                todo,
                super::todos::TodoPatch {
                    title: patch.title,
                    status: patch.status,
                    detail: patch.detail,
                    eta: patch.eta,
                    force: patch.force,
                    parent_id: patch.parent_id,
                    depends_on: patch.depends_on,
                },
                ctx.now,
            )?;
            // A title the person writes is as good as one from the bot, which is then not asked for one.
            if let (Some(before), Ok(Some(change))) = (&before, &updated)
                && before.title != change.todo.title
            {
                super::todo_waits::keep(ctx.db, todo, "title", &before.title, ctx.now)?;
            }
            if let Ok(Some(change)) = &updated
                && (!change.unblocked.is_empty() || change.parent_complete.as_ref().is_some_and(super::todos::actionable)
                    || (super::todos::actionable(&change.todo)
                        && (starting || !before.as_ref().is_some_and(super::todos::actionable))))
            {
                super::todos::user_wake(ctx, &bot.id)?;
            }
            Ok(updated)
        })?
        .map_err(|why| invalid(&why))?
        .ok_or_else(|| {
            refusal(
                StatusCode::NOT_FOUND,
                "todo_unknown",
                "This bot has no todo with this id.",
            )
        })?;
        Ok(Json(updated).into_response())
    })())
}

fn bounds() -> Value {
    Value::Object(
        super::BOUNDS
            .iter()
            .chain(crate::triggers::QUIET_BOUNDS.iter())
            .chain(super::card_fallback::BOUNDS.iter())
            .map(|(name, low, high)| ((*name).to_owned(), json!([low, high])))
            .collect(),
    )
}

async fn settings(State(w): State<Workspace>) -> Response {
    answered((|| {
        let db = w.history.db().map_err(storage)?;
        let set = Settings::load(&db).map_err(storage)?;
        Ok(Json(settings_answer(&db, &set).map_err(storage)?).into_response())
    })())
}

async fn set_settings(State(w): State<Workspace>, bytes: Bytes) -> Response {
    let _account_guard = crate::ai_accounts::MUTATION.lock().await;
    answered((|| {
        let set = save_settings(&w.history, &bytes)?;
        desk::kick();
        let db = w.history.db().map_err(storage)?;
        Ok(Json(settings_answer(&db, &set).map_err(storage)?).into_response())
    })())
}

/// The settings as the app reads them: the fleet settings with the trigger quiet period and the card fallback beside
/// them (each kept under its own key, see `triggers::Quiet` and `card_fallback::Config`), the bounds, and who last
/// changed the quiet period.
fn settings_answer(db: &rusqlite::Connection, set: &Settings) -> rusqlite::Result<Value> {
    let quiet = crate::triggers::Quiet::load(db)?;
    let mut shown = serde_json::to_value(set).unwrap_or(Value::Null);
    shown[super::text_question::SETTING] = json!(super::text_question::enabled(db)?);
    shown["trigger_quiet_seconds"] = json!(quiet.seconds);
    shown["trigger_quiet_max_seconds"] = json!(quiet.max_seconds);
    super::card_fallback::Config::load(db)?.show(&mut shown);
    shown[super::card_fallback::TEAM] = json!(super::card_fallback::Team::load(db)?);
    Ok(json!({"settings":shown,"bounds":bounds(),"trigger_quiet_changed":crate::triggers::quiet_changed(db)?}))
}

fn save_settings(history: &crate::history::History, bytes: &[u8]) -> Result<Settings, Refusal> {
    const SHAPE: &str = "Send the settings that change, by their names.";
    let wanted: Value = body(bytes, SHAPE)?;
    let Some(wanted) = wanted.as_object() else {
        return Err(invalid(SHAPE));
    };
    // The quiet period, the card fallback and the plain-text questions have their own keys; the rest are fleet settings.
    let mut wanted = wanted.clone();
    let text_questions = match wanted.remove(super::text_question::SETTING) {
        None => None,
        Some(Value::Bool(on)) => Some(on),
        Some(_) => return Err(invalid(&format!("{} must be true or false.", super::text_question::SETTING))),
    };
    let quiet_wanted: serde_json::Map<String, Value> = crate::triggers::QUIET_BOUNDS
        .iter()
        .filter_map(|(name, _, _)| wanted.remove(*name).map(|value| ((*name).to_owned(), value)))
        .collect();
    let fallback_wanted: serde_json::Map<String, Value> = super::card_fallback::NAMES
        .iter()
        .filter_map(|name| wanted.remove(*name).map(|value| ((*name).to_owned(), value)))
        .collect();
    // Only the person comes here: no bot tool knows this name (`bot_settings_set` refuses it).
    let team_wanted = wanted.remove(super::card_fallback::TEAM);
    super::attempt(history, |ctx| {
        let mut merged = serde_json::to_value(ctx.set).unwrap_or(Value::Null);
        for (name, value) in &wanted {
            merged[name.as_str()] = value.clone();
        }
        let Ok(set) = Settings::decode(merged) else {
            return Ok(Err(SHAPE.to_owned()));
        };
        if let Some(problem) = set.problem() {
            return Ok(Err(problem));
        }
        let before = crate::triggers::Quiet::load(ctx.db)?;
        let quiet = match before.with(&quiet_wanted) {
            Ok(quiet) => quiet,
            Err(why) => return Ok(Err(why)),
        };
        if let Some(problem) = quiet.problem() {
            return Ok(Err(problem));
        }
        let fallback = match super::card_fallback::Config::load(ctx.db)?.with(&fallback_wanted) {
            Ok(fallback) => fallback,
            Err(why) => return Ok(Err(why)),
        };
        let team = match team_wanted.as_ref().map(super::card_fallback::Team::wanted).transpose() {
            Ok(team) => team,
            Err(why) => return Ok(Err(why)),
        };
        if set.fallback_models != ctx.set.fallback_models {
            for fallback in &set.fallback_models {
                if !crate::ai_accounts::template_registered(ctx.db, &fallback.template)? {
                    return Ok(Err(format!("The fallback AI account {} no longer exists.", fallback.template)));
                }
            }
        }
        set.save(ctx.db)?;
        if let Some(on) = text_questions {
            super::text_question::save(ctx.db, on)?;
        }
        if !fallback_wanted.is_empty() {
            fallback.save(ctx.db)?;
        }
        if let Some(team) = &team {
            team.save(ctx.db)?;
        }
        if quiet != before {
            quiet.save(ctx.db)?;
            crate::triggers::record_quiet_change(ctx.db, "person", None, ctx.now, &quiet)?;
        }
        if set.default_models != ctx.set.default_models {
            ctx.db.execute(
                "INSERT INTO bot_state(key,value) VALUES('default_models_ms',?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [ctx.now],
            )?;
        }
        let zone = crate::person_profile::zone(ctx.db, set.zone())?;
        crate::person_profile::rezone(ctx.db, ctx.now, ctx.zone, zone)?;
        Ok(Ok(set))
    })
    .map_err(storage)?
    .map_err(|why| invalid(&why))
}

// ---- The event stream.

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resume {
    /// The newest history line the reader has. Without it, the stream starts at the newest line there is.
    after: Option<i64>,
}

fn hash_str(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

struct CachedSection {
    json: String,
    hash: u64,
}

impl CachedSection {
    fn from_value(value: &Value) -> Self {
        let json = value.to_string();
        let hash = hash_str(&json);
        Self { json, hash }
    }

    fn from_json(json: String) -> Self {
        let hash = hash_str(&json);
        Self { json, hash }
    }
}

/// Shared serialized DB fleet snapshot reused across all `/api/bots/events` clients until
/// `PRAGMA data_version` advances or `SNAPSHOT_TTL` elapses.
struct FleetDbSnapshot {
    data_version: i64,
    computed_at: Instant,
    bots: CachedSection,
    checkins: CachedSection,
    promises: CachedSection,
    settings: CachedSection,
    cards: CachedSection,
    /// Pre-serialized `{bots,main,command,settings,checkins,promises,cards` without the closing `}`.
    snapshot_prefix: String,
}

fn read_db_snapshot(
    db: &rusqlite::Connection,
    cache: Option<(&BotsCache, i64)>,
    data_version: i64,
) -> rusqlite::Result<FleetDbSnapshot> {
    let mut dir = directory_inner(db, cache)?;
    let settings_val = dir
        .as_object_mut()
        .and_then(|directory| directory.remove("settings"))
        .unwrap_or(Value::Null);
    let checkins_val = json!(plans::checkins(db, None, false)?);
    let promises_val = json!(plans::promises(db, None, false)?);
    let cards_val = json!(super::card_life::feed(db, crate::history::now())?);

    let bots = CachedSection::from_value(&dir);
    let settings = CachedSection::from_value(&json!({"settings": &settings_val}));
    let checkins = CachedSection::from_value(&json!({"checkins": &checkins_val}));
    let promises = CachedSection::from_value(&json!({"promises": &promises_val}));
    let cards = CachedSection::from_value(&json!({"cards": &cards_val}));

    let mut base = dir;
    base["settings"] = settings_val;
    base["checkins"] = checkins_val;
    base["promises"] = promises_val;
    base["cards"] = cards_val;
    let mut snapshot_prefix = base.to_string();
    if snapshot_prefix.ends_with('}') {
        snapshot_prefix.pop();
    }

    Ok(FleetDbSnapshot {
        data_version,
        computed_at: Instant::now(),
        bots,
        checkins,
        promises,
        settings,
        cards,
        snapshot_prefix,
    })
}

async fn read_stream_db_snapshot(w: &Workspace) -> Option<Arc<FleetDbSnapshot>> {
    let mut guard = w.history.bots_cache().fleet.lock().await;
    let sig_before = w.history.signature().ok()?;
    if let Some(cached) = guard.as_ref()
        && cached.data_version == sig_before
        && cached.computed_at.elapsed() < SNAPSHOT_TTL
    {
        return Some(Arc::clone(cached));
    }
    let history = w.history.clone();
    let built = crate::history_http::read(&w.history, move |db| {
        read_db_snapshot(db, Some((history.bots_cache(), sig_before)), sig_before)
    })
    .await
    .ok()?;
    #[cfg(test)]
    w.history
        .bots_cache()
        .fleet_recomputes
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let snap = Arc::new(built);
    *guard = Some(Arc::clone(&snap));
    Some(snap)
}

fn approvals_section(desk: &crate::approvals::Desk) -> (CachedSection, String) {
    let items_json = serde_json::to_string(&desk.pending_values()).unwrap_or_else(|_| "[]".into());
    let wrapped = format!(r#"{{"approvals":{items_json}}}"#);
    (CachedSection::from_json(wrapped), items_json)
}

fn event_json(name: &str, json: &str) -> Event {
    Event::default().event(name).data(json)
}

async fn newest_history_id(w: &Workspace) -> i64 {
    let history = w.history.clone();
    tokio::task::spawn_blocking(move || {
        history
            .reader()
            .ok()
            .and_then(|db| {
                db.query_row(
                    "SELECT coalesce(max(id),0) FROM bot_history WHERE coalesce(code,'')!='person_message'",
                    [],
                    |row| row.get(0),
                )
                .ok()
            })
            .unwrap_or(0)
    })
    .await
    .unwrap_or(0)
}

async fn history_lines_after(w: &Workspace, after: i64) -> Vec<rules::Entry> {
    let history = w.history.clone();
    tokio::task::spawn_blocking(move || {
        history
            .reader()
            .ok()
            .and_then(|db| {
                rules::entries(
                    &db,
                    &rules::Lines {
                        after: Some(after),
                        limit: PAGE,
                        ..rules::Lines::default()
                    },
                )
                .ok()
            })
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

async fn events(State(w): State<Workspace>, Query(resume): Query<Resume>) -> Response {
    let Ok(permit) = OPEN.try_acquire() else {
        return refusal(
            StatusCode::TOO_MANY_REQUESTS,
            "busy",
            "Too many live connections are open. Close one, or read with the history route.",
        )
        .into_response();
    };
    w.history.ensure_watching_changes();
    let (queue, reader) = mpsc::channel::<Event>(32);
    tokio::spawn(async move {
        let _permit = permit;
        let send = |event: Event| {
            let queue = queue.clone();
            async move {
                matches!(
                    tokio::time::timeout(STALLED, queue.send(event)).await,
                    Ok(Ok(()))
                )
            }
        };
        // Subscribe before reading the initial snapshot so changes during startup are never missed.
        let mut db_changes = w.history.changes();
        let mut approval_changes = w.approvals.changes();

        let Some(db_snap) = read_stream_db_snapshot(&w).await else {
            return;
        };
        let (approvals, approvals_items_json) = approvals_section(&w.approvals);
        let mut last = match resume.after {
            Some(after) => after,
            None => newest_history_id(&w).await,
        };
        let missed = if resume.after.is_some() {
            history_lines_after(&w, last).await
        } else {
            Vec::new()
        };
        let more = missed.len() == PAGE;
        if let Some(entry) = missed.last() {
            last = entry.id;
        }
        let history_json = json!({"items": missed, "more": more}).to_string();
        let snapshot_json = format!(
            r#"{},"approvals":{},"history":{},"last":{}}}"#,
            db_snap.snapshot_prefix, approvals_items_json, history_json, last
        );
        if !send(event_json("snapshot", &snapshot_json)).await {
            return;
        }
        let mut sent = [
            db_snap.bots.hash,
            db_snap.checkins.hash,
            db_snap.promises.hash,
            db_snap.settings.hash,
            approvals.hash,
            db_snap.cards.hash,
        ];
        let mut last_db_version = db_snap.data_version;

        loop {
            let wake_delay = match w.approvals.next_expiry() {
                Some(until) => {
                    let until_delay = until
                        .saturating_duration_since(Instant::now())
                        .saturating_add(Duration::from_millis(50));
                    FALLBACK_LOOK.min(until_delay)
                }
                None => FALLBACK_LOOK,
            };
            let (mut db_dirty, mut approvals_dirty, mut fallback_tick) = (false, false, false);
            tokio::select! {
                () = queue.closed() => return,
                changed = db_changes.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    db_dirty = true;
                }
                changed = approval_changes.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    approvals_dirty = true;
                }
                () = tokio::time::sleep(wake_delay) => {
                    fallback_tick = true;
                }
            }
            // Drain any simultaneous notifications so a combined DB+approval change sends together.
            if db_changes.has_changed().unwrap_or(false) {
                let _ = db_changes.borrow_and_update();
                db_dirty = true;
            }
            if approval_changes.has_changed().unwrap_or(false) {
                let _ = approval_changes.borrow_and_update();
                approvals_dirty = true;
            }

            if db_dirty || fallback_tick {
                let current_sig = w.history.signature().ok();
                if current_sig != Some(last_db_version) && newest_history_id(&w).await > last {
                    for entry in history_lines_after(&w, last).await {
                        last = entry.id;
                        let data = serde_json::to_string(&entry).unwrap_or_else(|_| "null".into());
                        if !send(event_json("entry", &data)).await {
                            return;
                        }
                    }
                }
                if let Some(db_snap) = read_stream_db_snapshot(&w).await {
                    last_db_version = db_snap.data_version;
                    for (index, name, section) in [
                        (0usize, "bots", &db_snap.bots),
                        (1usize, "checkins", &db_snap.checkins),
                        (2usize, "promises", &db_snap.promises),
                        (3usize, "settings", &db_snap.settings),
                        (5usize, "cards", &db_snap.cards),
                    ] {
                        if section.hash != sent[index] {
                            sent[index] = section.hash;
                            if !send(event_json(name, &section.json)).await {
                                return;
                            }
                        }
                    }
                }
            }
            if approvals_dirty || fallback_tick {
                let (approvals, _) = approvals_section(&w.approvals);
                if approvals.hash != sent[4] {
                    sent[4] = approvals.hash;
                    if !send(event_json("approvals", &approvals.json)).await {
                        return;
                    }
                }
            }
        }
    });
    let reader = futures_util::stream::unfold(reader, |mut reader| async move {
        reader
            .recv()
            .await
            .map(|event| (Ok::<_, Infallible>(event), reader))
    });
    Sse::new(reader)
        .keep_alive(KeepAlive::new().interval(HEARTBEAT).text("heartbeat"))
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{plans::When, testing};
    use rusqlite::params;

    #[test]
    fn only_the_built_in_claude_template_can_be_set_to_the_claude_stream() {
        let own = std::env::current_exe().unwrap().display().to_string();
        let streams = |command: String| {
            super::streams_claude(&crate::core::Template { name: "claude".into(), description: String::new(), error: None, command })
        };
        assert!(streams(format!("{own} run-claude")));
        for custom in [format!("{own} run-claude --model opus"), format!("{own} run-codex"), "claude".into(), String::new()] {
            assert!(!streams(custom.clone()), "{custom}");
        }
    }

    #[tokio::test]
    async fn the_claude_stream_is_checked_against_the_templates_however_its_name_is_written() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (_journal, history) = testing::journal(&["Jarvis"]);
        history.db().unwrap().execute("UPDATE bots SET template='claude'", []).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let socket = scratch.path().join("core.sock");
        let w = crate::steer_turn_tests::test_workspace(socket.clone(), history.clone());
        let set = async |body: &'static str| {
            let answer = set_turn_transport(State(w.clone()), Path("jarvis-id".into()), Bytes::from_static(body.as_bytes())).await;
            let status = answer.status();
            let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice::<Value>(&bytes).unwrap())
        };
        let saved = || crate::dispatch::structured::get_bot_transport(&history.db().unwrap(), "jarvis-id").unwrap();
        const PLAIN: &str = r#"{"transport":"claude_stream"}"#;
        const ESCAPED: &str = r#"{"transport":"claude\u005fstream"}"#;

        // Core is away: that is no fault of the template.
        for body in [PLAIN, ESCAPED] {
            let (status, answer) = set(body).await;
            assert_eq!((status, &answer["kind"]), (StatusCode::SERVICE_UNAVAILABLE, &json!("templates_unavailable")), "{body}");
            assert_eq!(saved(), "core");
        }
        for body in ["{", r#"{"transport":"claude_stream","more":1}"#, r#"{"transport":"claude_streams"}"#] {
            assert_eq!(set(body).await.0, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        assert_eq!(set(r#"{"transport":"codex_rpc"}"#).await.0, StatusCode::OK, "the others need no templates");

        let own = format!("{} run-claude", std::env::current_exe().unwrap().display());
        let command = Arc::new(std::sync::Mutex::new(format!("{own} --model opus")));
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let listed = command.clone();
        let core = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["method"], "templates.list");
                let command = listed.lock().unwrap().clone();
                let answer = json!({"jsonrpc":"2.0","id":1,"result":{"templates":[
                    {"name":"claude","description":"","command":command}]}});
                stream.get_mut().write_all(format!("{answer}\n").as_bytes()).await.unwrap();
            }
        });
        for body in [PLAIN, ESCAPED] {
            let (status, answer) = set(body).await;
            assert_eq!((status, &answer["kind"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid")), "{body}");
            assert_eq!(saved(), "codex_rpc");
        }
        *command.lock().unwrap() = own;
        let (status, answer) = set(ESCAPED).await;
        assert_eq!((status, answer), (StatusCode::OK, json!({"bot_id":"jarvis-id","transport":"claude_stream"})));
        assert_eq!(saved(), "claude_stream");
        core.abort();
    }

    #[test]
    fn the_directory_carries_each_bots_newest_conversation_line_for_the_phone() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Quiet"]);
        let db = history.db().unwrap();
        let agent = |name: &str| super::super::one(&db, &testing::id_of(name)).unwrap().unwrap().agent_name;
        let said = |name: &str, kind: &str, text: &str, at: i64| {
            db.execute(
                "INSERT INTO journal (core_id,agent,kind,state,text,at_ms) VALUES ('core',?1,?2,'sent',?3,?4)",
                params![agent(name), kind, text, at],
            )
            .unwrap();
        };
        said("Jarvis", "task", "Standing instructions for this whole conversation:\nBe brief.\n\nMy first message:\nHello", 10);
        said("Infra", "task", "Free some disk", 10);
        said("Infra", "reply", &"x".repeat(LAST_CHARS + 5), 20);
        db.execute(
            "INSERT INTO bot_history (bot,kind,text,at_ms) VALUES (?1,'notice','Goal completed.',30)",
            [testing::id_of("Jarvis")],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_history (bot,kind,text,at_ms) VALUES (?1,'notice','Older notice.',5)",
            [testing::id_of("Infra")],
        )
        .unwrap();
        let listed = directory(&db).unwrap();
        let last = |name: &str| {
            listed["bots"].as_array().unwrap().iter().find(|bot| bot["name"] == name).unwrap()["last"].clone()
        };
        assert_eq!(last("Jarvis"), json!({"kind":"notice","state":"","text":"Goal completed.","at_ms":30}), "the later of the two");
        let infra = last("Infra");
        assert_eq!((infra["kind"].as_str(), infra["at_ms"].as_i64()), (Some("reply"), Some(20)));
        assert_eq!(infra["text"].as_str().unwrap().chars().count(), LAST_CHARS + 1, "cut, with an ellipsis");
        assert_eq!(last("Quiet"), Value::Null);
        db.execute("DELETE FROM bot_history", []).unwrap();
        let listed = directory(&db).unwrap();
        let jarvis = listed["bots"].as_array().unwrap().iter().find(|bot| bot["name"] == "Jarvis").unwrap()["last"].clone();
        assert_eq!(jarvis["text"], "Hello", "a first task without the standing instructions");
    }

    #[test]
    fn the_newest_line_for_the_phone_is_never_the_workspaces_notes() {
        let (_scratch, history) = testing::journal(&["Long", "Trailing", "Only", "Said"]);
        let db = history.db().unwrap();
        let agent = |name: &str| super::super::one(&db, &testing::id_of(name)).unwrap().unwrap().agent_name;
        let said = |name: &str, kind: &str, text: &str, at: i64| {
            db.execute(
                "INSERT INTO journal (core_id,agent,kind,state,text,at_ms) VALUES ('core',?1,?2,'sent',?3,?4)",
                params![agent(name), kind, text, at],
            )
            .unwrap();
        };
        // Notes longer than the cut, before what the person typed.
        let items: String = (0..40).map(|n| format!("- Rule number {n} for this bot, kept by the workspace.\n")).collect();
        let notes = format!("[SwarmHub notes for the bot \"Long\"] These hold for this whole conversation.\n\n{items}");
        said("Long", "task", &format!("{notes}\nFree some disk on the build box"), 10);
        // Notes after what the person typed.
        said("Trailing", "task", "Check the backups\n\n[SwarmHub notes for the bot \"Trailing\"] Offer first.\n- Ask before deleting.", 10);
        // Notes and nothing else.
        said("Only", "task", &notes, 10);
        // A bot history line the chat does not show is not the newest line either.
        said("Said", "reply", "Done.", 10);
        db.execute(
            "INSERT INTO bot_history (bot,kind,text,at_ms) VALUES (?1,'said','internal copy of a follow-up',20)",
            [testing::id_of("Said")],
        )
        .unwrap();
        let listed = directory(&db).unwrap();
        let last = |name: &str| {
            listed["bots"].as_array().unwrap().iter().find(|bot| bot["name"] == name).unwrap()["last"].clone()
        };
        assert_eq!(last("Long")["text"], "Free some disk on the build box");
        assert_eq!(last("Trailing")["text"], "Check the backups");
        let only = last("Only")["text"].as_str().unwrap().to_string();
        assert!(!only.contains("Rule number") && only.starts_with("[SwarmHub notes"), "{only}");
        assert_eq!((last("Said")["kind"].as_str(), last("Said")["text"].as_str()), (Some("reply"), Some("Done.")));
    }

    #[test]
    fn renamed_bot_returns_newest_conversation_line_from_prior_agent_name() {
        let scratch = tempfile::tempdir().unwrap();
        let history = crate::history::History::open_at(&scratch.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let bot_id = "542eaae3-b6a0-41f3-af1d-e4b223479436";
        crate::bots::register(
            &db,
            &Registration {
                id: bot_id.into(),
                name: Some("deAPI Studio".into()),
                ..Registration::default()
            },
            1_000,
        )
        .unwrap()
        .unwrap();
        // Existing live session and conversation rows still run under the pre-rename agent name.
        db.execute(
            "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,parent_bot_id)
             VALUES ('lk-old','core','t1',100,'deapi-studio-542eaa','task','sent','First task',1000,?1)",
            [bot_id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES ('lk-old','core','t1',100,'deapi-studio-542eaa','reply','received','Fresh reply from RunStage',5000)",
            [],
        )
        .unwrap();
        // A stale notice from days ago should NOT beat the newer renamed-agent reply.
        db.execute(
            "INSERT INTO bot_history (bot,kind,text,at_ms) VALUES (?1,'notice','Old notice',2000)",
            [bot_id],
        )
        .unwrap();

        // Rename the bot and simulate a legacy rename where `bots.agent_name` changed from
        // `deapi-studio-542eaa` to `runstage-542eaa`.
        crate::bots::register(
            &db,
            &Registration {
                id: bot_id.into(),
                name: Some("RunStage".into()),
                ..Registration::default()
            },
            6_000,
        )
        .unwrap()
        .unwrap();
        let new_agent = crate::bots::agent_name("RunStage", bot_id);
        db.execute("UPDATE bots SET agent_name = ?1 WHERE id = ?2", [&new_agent, bot_id])
            .unwrap();
        assert_eq!(crate::bots::one(&db, bot_id).unwrap().unwrap().agent_name, "runstage-542eaa");

        let listed = directory(&db).unwrap();
        let last = &listed["bots"].as_array().unwrap().iter().find(|b| b["id"] == bot_id).unwrap()["last"];
        assert_eq!(
            *last,
            json!({"kind":"reply","state":"received","text":"Fresh reply from RunStage","at_ms":5000}),
            "renamed bot must surface its live prior-agent reply instead of null or stale notice"
        );

        // Once a newer message is written under the new agent name, it supersedes the old agent's row.
        db.execute(
            "INSERT INTO journal (core_id,agent,kind,state,text,at_ms)
             VALUES ('core','runstage-542eaa','task','sent','New session message',8000)",
            [],
        )
        .unwrap();
        let listed = directory(&db).unwrap();
        let last = &listed["bots"].as_array().unwrap().iter().find(|b| b["id"] == bot_id).unwrap()["last"];
        assert_eq!(
            *last,
            json!({"kind":"task","state":"sent","text":"New session message","at_ms":8000})
        );
    }

    #[test]
    fn helper_sessions_do_not_pollute_parent_bots_last_line() {
        let scratch = tempfile::tempdir().unwrap();
        let history = crate::history::History::open_at(&scratch.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let bot_id = "542eaae3-b6a0-41f3-af1d-e4b223479436";
        let other_id = "11111111-b6a0-41f3-af1d-e4b223479436";
        crate::bots::register(
            &db,
            &Registration {
                id: bot_id.into(),
                name: Some("RunStage".into()),
                ..Registration::default()
            },
            1_000,
        )
        .unwrap()
        .unwrap();
        crate::bots::register(
            &db,
            &Registration {
                id: other_id.into(),
                name: Some("Other".into()),
                ..Registration::default()
            },
            1_000,
        )
        .unwrap()
        .unwrap();

        // Parent bot's own conversation (under pre-rename agent name).
        db.execute(
            "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,parent_bot_id)
             VALUES ('bot-lk','core','t1',100,'deapi-studio-542eaa','task','sent','Bot launch',1000,?1)",
            [bot_id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES ('bot-lk','core','t1',100,'deapi-studio-542eaa','reply','received','Real bot reply',2000)",
            [],
        )
        .unwrap();

        // Helper session whose agent name shares the parent bot's suffix AND sets parent_bot_id.
        let helper_launch: i64 = db
            .query_row(
                "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,parent_bot_id)
                 VALUES ('helper-lk','core','t9',900,'fix-542eaa','task','sent','Helper task',9000,?1) RETURNING id",
                [bot_id],
                |row| row.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
             VALUES (?1,'bot-lk','fix','easy','codex','gpt-5')",
            [helper_launch],
        )
        .unwrap();
        // Helper reply (via reply_for) and helper follow-up task (same core/address/created_ms session).
        db.execute(
            "INSERT INTO journal (reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES ('helper-lk','core','t9',900,'fix-542eaa','reply','received','Helper final answer',9500)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES ('core','t9',900,'fix-542eaa','task','sent','Helper follow-up',9800)",
            [],
        )
        .unwrap();

        // Another bot's session with an explicit parent_bot_id that happens to share the suffix must also be excluded.
        db.execute(
            "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,parent_bot_id)
             VALUES ('other-lk','core','t2',200,'rogue-542eaa','task','sent','Other bot task',9900,?1)",
            [other_id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES ('other-lk','core','t2',200,'rogue-542eaa','reply','received','Other bot reply',9950)",
            [],
        )
        .unwrap();

        let listed = directory(&db).unwrap();
        let runstage_last = &listed["bots"].as_array().unwrap().iter().find(|b| b["id"] == bot_id).unwrap()["last"];
        assert_eq!(
            *runstage_last,
            json!({"kind":"reply","state":"received","text":"Real bot reply","at_ms":2000}),
            "neither helper sessions nor another bot's rows may pollute parent bot's last line"
        );

        let bots = crate::bots::all(&db).unwrap();
        let candidates = agents_by_bot(&db, &bots).unwrap();
        let runstage_candidates = candidates.get(bot_id).unwrap();
        assert!(!runstage_candidates.contains(&"fix-542eaa".to_string()), "pure-helper agent must be excluded");
        assert!(!runstage_candidates.contains(&"rogue-542eaa".to_string()), "foreign parent_bot_id agent must be excluded");
        assert!(candidates.get(other_id).unwrap().contains(&"rogue-542eaa".to_string()), "foreign agent belongs to its parent_bot_id");
    }

    #[test]
    fn distinct_conversation_agents_query_uses_partial_agent_index() {
        let scratch = tempfile::tempdir().unwrap();
        let history = crate::history::History::open_at(&scratch.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let plan: Vec<String> = db
            .prepare(&format!("EXPLAIN QUERY PLAN {DISTINCT_CONVERSATION_AGENTS_SQL}"))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let journal_steps: Vec<&String> = plan.iter().filter(|step| step.contains("journal")).collect();
        assert_eq!(journal_steps.len(), 2, "expected two indexed lookups on journal, got {plan:?}");
        for step in journal_steps {
            assert!(
                step.contains("USING INDEX journal_conversation_by_agent"),
                "expected skip-scan via journal_conversation_by_agent, got {step:?} (full plan: {plan:?})"
            );
            assert!(
                !step.contains("by_kind"),
                "must not fall back to by_kind scan, got {step:?}"
            );
        }
    }

    #[test]
    fn the_history_feed_carries_each_bots_quota_fallback() {
        let (_scratch, history) = testing::journal(&["Main", "Gem"]);
        let gem = testing::bot(&history, "Gem");
        let main = testing::bot(&history, "Main");
        crate::bots::register(&history.db().unwrap(), &Registration { id: gem.id.clone(), fallback: Some(false), ..Registration::default() }, 2_000)
            .unwrap()
            .unwrap();
        let record = json!({"from":{"template":"swarmhub-antigravity","model":"g"},"to":{"template":"swarmhub-codex","model":"gpt-6.2-sol"},
            "provider":"Antigravity","since_ms":1,"until_ms":5_000,"reason":"429","strikes":1});
        history.db().unwrap().execute("INSERT INTO bot_state(key,value) VALUES(?1,?2)", params![format!("quota_fallback:{}", main.id), record.to_string()]).unwrap();
        let db = history.db().unwrap();
        let listed = quota_fallbacks(&db, &crate::bots::all(&db).unwrap()).unwrap();
        let of = |id: &str| listed.iter().find(|entry| entry["bot"] == id).cloned().unwrap();
        assert_eq!(of(&main.id), json!({"bot":main.id,"fallback":true,
            "quota_fallback":{"to":{"template":"swarmhub-codex","model":"gpt-6.2-sol"},"until":5_000,"provider":"Antigravity"}}));
        assert_eq!(of(&gem.id), json!({"bot":gem.id,"fallback":false,"quota_fallback":null}));
        // The directory spells it as its other fields are spelled, as the feed does.
        let listed = directory(&db).unwrap();
        let main_row = listed["bots"].as_array().unwrap().iter().find(|bot| bot["id"] == main.id.as_str()).unwrap();
        assert!(main_row.get("quotaFallback").is_none(), "{main_row}");
        assert_eq!(main_row["quota_fallback"], of(&main.id)["quota_fallback"]);
    }

    #[test]
    fn a_stale_batch_saves_the_others_and_lists_the_conflict_and_one_bot_answers_409() {
        let (_scratch, history) = testing::journal(&["Main", "Infra"]);
        let db = crate::history::connection(history.file()).unwrap();
        let read: Value = serde_json::to_value(directory(&db).unwrap()).unwrap();
        let revision = |name: &str| read["bots"].as_array().unwrap().iter().find(|b| b["name"] == name).unwrap()["revision"].as_i64().unwrap();
        let (infra, main) = (revision("Infra"), revision("Main"));
        assert_eq!(revisions(&crate::bots::all(&db).unwrap())["infra-id"], infra);
        db.execute("UPDATE bots SET instructions='Use gpt-6.2' WHERE id='infra-id'", []).unwrap();
        let wanted: Sync = serde_json::from_value(json!({"bots":[
            {"id":"infra-id","instructions":"Use gpt-6.1","base_revision":infra,"base":{"instructions":""}},
            {"id":"main-id","model":"gpt-6.2-sol","base_revision":main,"base":{"model":""}}
        ]})).unwrap();
        let (answer, _) = sync_bots(&history, &wanted).unwrap();
        assert_eq!(answer["conflicts"].as_array().unwrap().len(), 1);
        assert_eq!(answer["conflicts"][0]["id"], "infra-id");
        assert_eq!(answer["conflicts"][0]["conflict"], true);
        assert_eq!(answer["conflicts"][0]["bot"]["instructions"], "Use gpt-6.2");
        let saved = |id: &str| crate::bots::one(&history.db().unwrap(), id).unwrap().unwrap();
        assert_eq!((saved("infra-id").instructions.as_str(), saved("main-id").model.as_str()), ("Use gpt-6.2", "gpt-6.2-sol"));
        let body = json!({"instructions":"Use gpt-6.1","base_revision":infra}).to_string();
        let (status, Json(refused)) = update_bot(&history, "infra-id".into(), body.as_bytes()).unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!((refused["id"].as_str(), refused["conflict"].as_bool()), (Some("infra-id"), Some(true)));
        assert_eq!(refused["bot"]["revision"], saved("infra-id").revision);
        // On the new base the edit is saved.
        let body = json!({"instructions":"Use gpt-6.1","base_revision":saved("infra-id").revision}).to_string();
        assert_eq!(update_bot(&history, "infra-id".into(), body.as_bytes()).unwrap().instructions, "Use gpt-6.1");
    }

    #[test]
    fn removing_a_bot_forgets_its_quota_fallback() {
        let (_scratch, history) = testing::journal(&["Main", "Gem"]);
        let gem = testing::bot(&history, "Gem");
        crate::bots::register(&history.db().unwrap(), &Registration { id: gem.id.clone(), fallback: Some(false), ..Registration::default() }, 2_000)
            .unwrap()
            .unwrap();
        history.db().unwrap().execute("INSERT INTO bot_state(key,value) VALUES('quota_fallback:gem-id','{}')", []).unwrap();
        crate::bots::write(&history, |ctx| forget(ctx, &gem)).unwrap();
        let left: i64 = history.db().unwrap().query_row(
            "SELECT (SELECT count(*) FROM bot_fallback_off)+(SELECT count(*) FROM bot_state WHERE key LIKE 'quota_fallback:%')",
            [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn removing_the_browser_bot_gives_the_browser_back_to_the_main_bot() {
        let (_scratch, history) = testing::journal(&["Main", "Shop", "Infra"]);
        let data = history.file().parent().unwrap().to_path_buf();
        crate::browser_box::set_holder(&data, Some(&testing::id_of("Shop")), "test").unwrap();
        let notices = |name: &str| -> Vec<String> {
            let db = history.db().unwrap();
            let mut s = db.prepare("SELECT text FROM bot_outbox WHERE bot=?1 AND cause='notice' ORDER BY id").unwrap();
            s.query_map([testing::id_of(name)], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
        };
        // Removing another bot changes nothing.
        let infra = testing::bot(&history, "Infra");
        crate::bots::write(&history, |ctx| forget(ctx, &infra)).unwrap();
        assert_eq!(crate::browser_box::settings(&data).bot, Some(testing::id_of("Shop")));
        assert!(notices("Main").is_empty());
        let shop = testing::bot(&history, "Shop");
        crate::bots::write(&history, |ctx| forget(ctx, &shop)).unwrap();
        assert_eq!(crate::browser_box::settings(&data).bot, None);
        let main = crate::browser_box::holder(&history.db().unwrap(), &data).unwrap().unwrap();
        assert_eq!(main.name, "Main");
        assert_eq!(notices("Main"), vec![crate::bots::browser::given_note()]);
    }

    #[test]
    fn codex_default_and_quota_fallback_are_independent_saved_choices() {
        use crate::bots::{self, quota_fallback};
        let (_scratch, history) = testing::journal(&["Main", "First", "Second"]);
        let (codex, catalog) = testing::codex_catalog(&history);
        let templates = [codex];
        let agy = "swarmhub-agy-123456abcdef";
        history.db().unwrap().execute(
            "UPDATE bots SET template=?1, model='gemini-4-neon-medium' WHERE main=0", [agy],
        ).unwrap();
        let launch = |bot: &Bot| {
            let db = history.db().unwrap();
            let defaults = Settings::load(&db).unwrap().default_models;
            let (template, model) = desk::launch_template_model(&db, bot, &templates, &catalog, &defaults).unwrap();
            assert_eq!(template.name, "swarmhub-codex");
            model
        };
        let switch = |bot: &Bot| {
            let decision = bots::write(&history, |ctx| {
                let event = quota_fallback::quota_event(agy, "RESOURCE_EXHAUSTED", ctx.now).unwrap();
                quota_fallback::on_quota(ctx, bot, None, &event, "quota")
            }).unwrap();
            assert!(matches!(decision, quota_fallback::Decision::Switched(_)));
        };

        // A persisted fallback survives a change to the default model alone.
        save_settings(&history, br#"{"fallback_models":[{"template":"swarmhub-codex","model":"gpt-6.2-sol"}]}"#).unwrap();
        save_settings(&history, br#"{"default_models":{"codex":"gpt-6.3-astra"}}"#).unwrap();
        let mut main = testing::bot(&history, "Main");
        main.template = "swarmhub-codex".into();
        assert_eq!(launch(&main).as_deref(), Some("gpt-6.3-astra"));
        main.model = "gpt-6.2-sol".into();
        assert_eq!(launch(&main).as_deref(), Some("gpt-6.2-sol"));
        main.model = "@provider-default".into();
        assert_eq!(launch(&main), None);

        let first = testing::bot(&history, "First");
        switch(&first);
        assert_eq!(launch(&first).as_deref(), Some("gpt-6.2-sol"));
        save_settings(&history, br#"{"fallback_models":[{"template":"swarmhub-codex","model":"gpt-6.3-astra"}]}"#).unwrap();
        let second = testing::bot(&history, "Second");
        switch(&second);
        assert_eq!(launch(&second).as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(launch(&first).as_deref(), Some("gpt-6.2-sol"), "existing switches retain their target");
        for name in ["First", "Second"] {
            let saved = testing::bot(&history, name);
            assert_eq!((saved.template.as_str(), saved.model.as_str()), (agy, "gemini-4-neon-medium"));
        }
    }

    #[test]
    fn saving_default_models_stamps_the_change_once() {
        let (_scratch, history) = crate::bots::testing::journal(&["Main"]);
        let stamp = || -> Option<i64> {
            history
                .db()
                .unwrap()
                .query_row("SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='default_models_ms'", [], |r| r.get(0))
                .ok()
        };
        let notes = |launch: &str| crate::fleet_notes::changed_for(&history.db().unwrap(), launch, true).unwrap();
        assert_eq!(stamp(), None);
        let before = crate::history::now();
        save_settings(&history, br#"{"default_models":{"codex":"gpt-6.2-sol"}}"#).unwrap();
        let first = stamp().unwrap();
        assert!(first >= before && first <= crate::history::now());
        assert!(notes("L1").unwrap().contains("Codex gpt-6.2-sol"));
        // The identical map again changes nothing.
        std::thread::sleep(std::time::Duration::from_millis(5));
        save_settings(&history, br#"{"default_models":{"codex":"gpt-6.2-sol"},"timezone":"Europe/Warsaw"}"#).unwrap();
        assert_eq!(stamp(), Some(first));
        assert_eq!(notes("L1"), None);
        // A changed map is seen once more.
        std::thread::sleep(std::time::Duration::from_millis(5));
        save_settings(&history, br#"{"default_models":{"codex":"gpt-6.3"}}"#).unwrap();
        assert!(stamp().unwrap() > first);
        assert!(notes("L1").unwrap().contains("Codex gpt-6.3"));
        assert_eq!(notes("L1"), None);
    }

    #[test]
    fn route_round_trips_and_null_clears() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let set = save_fleet_note(&history, br#"{"key":"model","text":"Use gpt-6.2-sol"}"#).unwrap();
        assert_eq!(set["notes"][0]["key"], "model");
        assert_eq!(set["notes"][0]["text"], "Use gpt-6.2-sol");
        assert_eq!(set["notes"][0]["author"], "person");
        assert!(set["notes"][0]["updated_ms"].as_i64().unwrap() > 0);
        assert_eq!(notes_view(&history.db().unwrap()).unwrap(), set);
        let (status, Json(refused)) = save_fleet_note(&history, br#"{"key":"Bad","text":"x"}"#).unwrap_err();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(refused["error"], "A fleet note key is 1 to 32 lowercase letters, digits or dashes.");
        assert!(save_fleet_note(&history, br#"{"key":"model"}"#).is_err());
        let cleared = save_fleet_note(&history, br#"{"key":"model","text":null}"#).unwrap();
        assert_eq!(cleared, json!({"notes":[]}));
    }

    #[test]
    fn a_new_bot_starts_with_its_mission_and_a_known_bot_keeps_its_own() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let created = |id: &str, mission: Option<&str>| {
            let wanted = Registration {
                id: id.into(),
                name: Some("Growth".into()),
                template: Some("fixture".into()),
                mission: mission.map(str::to_owned),
                ..Registration::default()
            };
            crate::bots::attempt(&history, |ctx| save(ctx, &wanted)).unwrap()
        };
        let bot = created("growth-id", Some("  Make the app known ")).unwrap();
        let set = missions::latest(&history.db().unwrap(), &bot.id, 0).unwrap().unwrap();
        assert_eq!((set.objective.as_str(), set.state.as_str(), set.interval_seconds), ("Make the app known", "active", missions::DEFAULT_INTERVAL));
        // The app syncs its bots again and again: the mission of a bot the server has is not set from there.
        created("growth-id", Some("Something else")).unwrap();
        assert_eq!(missions::latest(&history.db().unwrap(), &bot.id, 0).unwrap().unwrap().objective, "Make the app known");
        assert!(created("other-id", Some(&"x".repeat(2_001))).unwrap_err().to_string().starts_with("Give the mission in plain text"));
        // Removing the bot ends its mission.
        crate::bots::write(&history, |ctx| forget(ctx, &bot)).unwrap();
        assert_eq!(missions::latest(&history.db().unwrap(), &bot.id, 0).unwrap().unwrap().state, "stopped");
    }

    #[test]
    fn the_person_changing_the_quiet_period_is_recorded_and_max_must_cover_it() {
        let (_scratch, history) = testing::journal(&["Main"]);
        save_settings(&history, br#"{"timezone":"UTC"}"#).unwrap();
        assert_eq!(crate::triggers::quiet_changed(&crate::history::connection(history.file()).unwrap()).unwrap(), None, "other settings record nothing");
        save_settings(&history, br#"{"trigger_quiet_seconds":90}"#).unwrap();
        let quiet = crate::triggers::Quiet::load(&crate::history::connection(history.file()).unwrap()).unwrap();
        assert_eq!((quiet.seconds, quiet.max_seconds), (90, 600));
        // Kept apart from the fleet settings, which an older server must still read after a rollback.
        let saved = Settings::saved(&crate::history::connection(history.file()).unwrap()).unwrap().unwrap();
        assert!(!saved.contains("trigger_quiet"), "{saved}");
        let answer = settings_answer(&crate::history::connection(history.file()).unwrap(), &Settings::load(&crate::history::connection(history.file()).unwrap()).unwrap()).unwrap();
        assert_eq!((answer["settings"]["trigger_quiet_seconds"].as_u64(), answer["bounds"]["trigger_quiet_seconds"][1].as_u64()), (Some(90), Some(600)));
        for bad in [r#"{"trigger_quiet_seconds":-1}"#, r#"{"trigger_quiet_seconds":"90"}"#, r#"{"trigger_quiet_seconds":1.5}"#] {
            assert_eq!(save_settings(&history, bad.as_bytes()).is_err(), true, "{bad}");
        }
        let changed = crate::triggers::quiet_changed(&crate::history::connection(history.file()).unwrap()).unwrap().unwrap();
        assert_eq!((changed["by"].as_str(), changed["bot"].is_null(), changed["seconds"].as_u64()), (Some("person"), true, Some(90)));
        assert!(save_settings(&history, br#"{"trigger_quiet_seconds":300,"trigger_quiet_max_seconds":200}"#).is_err());
        assert_eq!(crate::triggers::Quiet::load(&crate::history::connection(history.file()).unwrap()).unwrap().seconds, 90);
    }

    #[test]
    fn plain_text_questions_go_to_the_main_bot_until_the_person_turns_that_off() {
        use crate::bots::text_question;
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let db = || crate::history::connection(history.file()).unwrap();
        let shown = || settings_answer(&db(), &Settings::load(&db()).unwrap()).unwrap()["settings"][text_question::SETTING].clone();
        assert_eq!(shown(), true);
        save_settings(&history, br#"{"text_question_jarvis_first":false}"#).unwrap();
        assert_eq!((shown(), text_question::enabled(&db()).unwrap()), (json!(false), false));
        for bad in [r#"{"text_question_jarvis_first":"yes"}"#, r#"{"text_question_jarvis_first":0}"#, r#"{"text_question_jarvis_first":null}"#] {
            assert!(save_settings(&history, bad.as_bytes()).is_err(), "{bad}");
        }
        // Other settings leave it alone, and an older server reads none of it.
        save_settings(&history, br#"{"ask_seconds":700}"#).unwrap();
        assert_eq!(shown(), false);
        assert!(!Settings::saved(&db()).unwrap().unwrap().contains("text_question"));
        save_settings(&history, br#"{"text_question_jarvis_first":true}"#).unwrap();
        assert_eq!(shown(), true);
    }

    #[test]
    fn the_card_fallback_is_saved_beside_the_fleet_settings() {
        use crate::bots::card_fallback::Config;
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let db = || crate::history::connection(history.file()).unwrap();
        let shown = || settings_answer(&db(), &Settings::load(&db()).unwrap()).unwrap();
        assert_eq!(shown()["settings"]["card_jarvis_fallback_minutes"], 10);
        assert_eq!(shown()["settings"]["card_jarvis_offline_immediate"], true);
        assert_eq!(shown()["settings"]["person_offline_grace_minutes"], 5);
        assert_eq!(shown()["bounds"]["card_jarvis_fallback_minutes"], json!([0, 1440]));
        save_settings(&history, br#"{"card_jarvis_fallback_minutes":0,"card_jarvis_offline_immediate":false}"#).unwrap();
        let saved = Config { card_jarvis_fallback_minutes: 0, card_jarvis_offline_immediate: false, ..Config::default() };
        assert_eq!(Config::load(&db()).unwrap(), saved);
        for bad in [
            r#"{"card_jarvis_fallback_minutes":-1}"#,
            r#"{"card_jarvis_fallback_minutes":1441}"#,
            r#"{"card_jarvis_offline_immediate":1}"#,
            r#"{"person_offline_grace_minutes":0}"#,
        ] {
            assert!(save_settings(&history, bad.as_bytes()).is_err(), "{bad}");
        }
        assert_eq!(Config::load(&db()).unwrap(), saved, "a refused change saves nothing");
        // The fleet settings an older server reads carry none of it.
        save_settings(&history, br#"{"ask_seconds":700}"#).unwrap();
        assert!(!Settings::saved(&db()).unwrap().unwrap().contains("card_jarvis"));
    }

    #[test]
    fn the_main_bot_first_is_off_until_the_person_turns_it_on() {
        use crate::bots::card_fallback::Config;
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let db = || crate::history::connection(history.file()).unwrap();
        let shown = || settings_answer(&db(), &Settings::load(&db()).unwrap()).unwrap();
        let feed = || history_payload(&db(), &HistoryQuery {
            bot: None, kind: None, after: None, before: None, limit: None, include_person: None, compact: None,
        }).unwrap();
        assert_eq!((&shown()["settings"]["card_jarvis_first"], &shown()["settings"]["card_jarvis_hold_minutes"]), (&json!(false), &json!(7)));
        assert_eq!(shown()["bounds"]["card_jarvis_hold_minutes"], json!([1, 60]));
        assert_eq!(feed()["card_jarvis_first"], false);
        save_settings(&history, br#"{"card_jarvis_first":true,"card_jarvis_hold_minutes":12}"#).unwrap();
        let saved = Config { card_jarvis_first: true, card_jarvis_hold_minutes: 12, ..Config::default() };
        assert_eq!(Config::load(&db()).unwrap(), saved);
        assert_eq!(feed()["card_jarvis_first"], true, "the app hears that a card may be with the main bot first");
        for bad in [
            r#"{"card_jarvis_first":"yes"}"#,
            r#"{"card_jarvis_hold_minutes":0}"#,
            r#"{"card_jarvis_hold_minutes":61}"#,
            r#"{"card_jarvis_hold_minutes":1.5}"#,
        ] {
            assert!(save_settings(&history, bad.as_bytes()).is_err(), "{bad}");
        }
        assert_eq!(Config::load(&db()).unwrap(), saved, "a refused change saves nothing");
    }

    #[test]
    fn the_persons_team_is_empty_until_they_fill_it_in_and_names_people_not_groups() {
        use crate::bots::card_fallback::Team;
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let db = || crate::history::connection(history.file()).unwrap();
        let shown = || settings_answer(&db(), &Settings::load(&db()).unwrap()).unwrap()["settings"]["internal_team"].clone();
        assert_eq!(shown(), json!({"members":[],"groups":[]}));
        let team = |key: &str, alias: &str, platform: &str, chat: &str| {
            json!({"members":[{"key":key,"name":"Halina","aliases":[alias],
                "chats":[{"platform":platform,"account_id":"test-account","chat_id":chat}]}],"groups":[]})
        };
        let save = |team: &Value| save_settings(&history, json!({"internal_team":team}).to_string().as_bytes());
        let good = team("halina", "halin*", "whatsapp", "test-chat-1@lid");
        save(&good).unwrap();
        assert_eq!(shown(), good);
        let mut group = good.clone();
        group["groups"] = json!([good["members"][0]["chats"][0]]);
        let mut twice = good.clone();
        twice["members"] = json!([good["members"][0], good["members"][0]]);
        for bad in [
            json!(null),
            json!({"members":"Halina"}),
            json!({"members":[],"note":"x"}),
            team("Halina", "halin*", "whatsapp", "test-chat-1@lid"),
            team("halina", "h*", "whatsapp", "test-chat-1@lid"),
            team("halina", "halin*", "email", "test-chat-1@lid"),
            team("halina", "halin*", "whatsapp", ""),
            team("halina", "halin*", "whatsapp", "test-group@g.us"),
            group,
            twice,
        ] {
            assert!(save(&bad).is_err(), "{bad}");
        }
        assert_eq!(shown(), good, "a refused change saves nothing");
        // The fleet settings an older server reads carry none of it, and a value nobody can read excuses nobody.
        assert!(!Settings::saved(&db()).unwrap().unwrap().contains("internal_team"));
        db().execute("UPDATE bot_state SET value='{' WHERE key='internal_team'", []).unwrap();
        assert_eq!(Team::load(&db()).unwrap(), Team::default());
    }

    #[test]
    fn saving_the_fallback_zone_rezones_following_routines_without_a_move_note() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        Settings {
            timezone: "UTC".into(),
            ..Settings::default()
        }
        .save(&db)
        .unwrap();
        db.execute(
            "INSERT INTO routines(core,address,created_ms,agent,name,task,schedule,state,next_at)
             VALUES ('core','1',1,'main','Daily','Do it',?1,'active',?2)",
            params![
                r#"{"kind":"daily","hour":9,"minute":0,"weekdays":false}"#,
                i64::MAX
            ],
        )
        .unwrap();
        drop(db);
        let next = || {
            history
                .db()
                .unwrap()
                .query_row("SELECT next_at FROM routines", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        let at = crate::history::now();
        let saved = save_settings(&history, br#"{"timezone":"Asia/Bangkok","chain_bots":4}"#).unwrap();
        assert!(bounds().get("chain_bots").is_none());
        assert!(serde_json::to_value(&saved).unwrap().get("chain_bots").is_none());
        assert!(save_settings(&history, br#"{"unknown_limit":4}"#).is_err());
        assert_eq!(saved.timezone, "Asia/Bangkok");
        let expected =
            |at| crate::routines::next_local(at, chrono_tz::Asia::Bangkok, 9, 0, false).unwrap();
        assert!((expected(at)..=expected(crate::history::now())).contains(&next()));
        let active_next = next();

        history.db().unwrap().execute(
            "INSERT INTO person_profile_history(timezone,updated_at) VALUES ('Asia/Bangkok',?1)",
            [at],
        ).unwrap();
        save_settings(&history, br#"{"timezone":"Europe/Warsaw"}"#).unwrap();
        assert_eq!(
            crate::person_profile::effective_timezone(&history.db().unwrap()).unwrap(),
            chrono_tz::Asia::Bangkok
        );
        assert_eq!(next(), active_next);
        assert!(save_settings(&history, br#"{"timezone":"Mars/Olympus"}"#).is_err());
        let db = history.db().unwrap();
        assert_eq!(Settings::load(&db).unwrap().timezone, "Europe/Warsaw");
        for sql in [
            "SELECT count(*) FROM bot_history WHERE code='user_moved'",
            "SELECT count(*) FROM bot_outbox",
        ] {
            assert_eq!(
                db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap(),
                0
            );
        }
    }

    #[test]
    fn turning_messages_off_ends_a_bots_exchanges_and_removing_it_ends_everything_it_had() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Shop"]);
        let set = Settings::default();
        let (jarvis, infra, shop) = (
            testing::bot(&history, "Jarvis"),
            testing::bot(&history, "Infra"),
            testing::bot(&history, "Shop"),
        );
        let count = |sql: &str| -> i64 {
            history
                .db()
                .unwrap()
                .query_row(sql, [], |row| row.get(0))
                .unwrap()
        };
        testing::at(&history, 1_000, &set, |ctx| {
            rules::send(
                ctx,
                &jarvis,
                None,
                rules::Kind::Ask,
                "Infra",
                "Which port?",
                "command",
            )?
            .unwrap();
            rules::send(
                ctx,
                &shop,
                None,
                rules::Kind::Ask,
                "Infra",
                "Which price?",
                "command",
            )?
            .unwrap();
            plans::plan(
                ctx,
                &infra,
                &When::In { seconds: 3_600 },
                "Check the deploy.",
                "bot",
            )?
            .unwrap();
            plans::promise(
                ctx,
                &infra,
                Some(plans::Schedule::Once {
                    at_ms: ctx.now + 60_000,
                }),
                "Report.",
            )?
            .unwrap();
            Ok(())
        });
        // The switch: Jarvis may no longer message bots. Its ask ends, and nobody else's does.
        let off = Registration {
            id: "jarvis-id".into(),
            may_message: Some(false),
            ..Registration::default()
        };
        let saved = testing::at(&history, 2_000, &set, |ctx| save(ctx, &off)).unwrap();
        assert!(!saved.may_message);
        assert_eq!(
            count("SELECT count(*) FROM bot_messages WHERE state='stopped' AND sender='jarvis-id'"),
            1
        );
        assert_eq!(
            count("SELECT count(*) FROM bot_messages WHERE state='open' AND sender='shop-id'"),
            1
        );
        let line: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT text FROM bot_history WHERE bot='infra-id' AND code='stopped'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(line.starts_with("Jarvis may no longer message other bots (the person turned that off), so Jarvis's ask #1 to Infra ended"));
        // Saving the same again ends nothing more, and a registration that cannot be saved changes nothing.
        testing::at(&history, 3_000, &set, |ctx| save(ctx, &off)).unwrap();
        assert_eq!(
            count("SELECT count(*) FROM bot_messages WHERE state='stopped'"),
            1
        );
        let bad = Registration {
            id: "jarvis-id".into(),
            name: Some(String::new()),
            ..Registration::default()
        };
        assert!(testing::at(&history, 3_000, &set, |ctx| save(ctx, &bad)).is_err());

        // Removed: the bot that waited on it is told, its check-ins and promises end, and it is in no list.
        testing::at(&history, 4_000, &set, |ctx| forget(ctx, &infra));
        assert_eq!(
            count("SELECT count(*) FROM bot_messages WHERE state='open'"),
            0
        );
        let told: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT text FROM bot_outbox WHERE bot='shop-id' AND state='pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            told.contains(
                "Infra was removed by the person, so your ask #2 ended without an answer"
            )
        );
        assert_eq!(
            count("SELECT count(*) FROM bot_checkins WHERE state='planned'")
                + count("SELECT count(*) FROM bot_promises WHERE state='open'"),
            0
        );
        assert_eq!(
            count("SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND state='pending'"),
            0
        );
        let db = history.db().unwrap();
        assert!(super::super::one(&db, "infra-id").unwrap().is_none());
        let listed = directory(&db).unwrap();
        assert_eq!(listed["bots"].as_array().unwrap().len(), 2);
        assert_eq!(listed["main"], "jarvis-id");
        assert_eq!(listed["bots"][0]["open_exchanges"], 0);
        assert_eq!(listed["settings"]["ask_seconds"], 600);
        // Its history stays readable.
        assert!(
            !rules::entries(
                &db,
                &rules::Lines {
                    bot: Some("infra-id"),
                    after: Some(0),
                    limit: 50,
                    ..rules::Lines::default()
                }
            )
            .unwrap()
            .is_empty()
        );
        drop(db);
        // Registered again under the same id, it is back.
        let again = Registration {
            id: "infra-id".into(),
            name: Some("Infra".into()),
            ..Registration::default()
        };
        assert!(testing::at(&history, 5_000, &set, |ctx| save(ctx, &again)).is_ok());
        assert_eq!(crate::bots::all(&history.db().unwrap()).unwrap().len(), 3);
    }

    #[tokio::test]
    async fn playbook_http_round_trip_and_scope_validation() {
        let scratch = tempfile::tempdir().unwrap();
        let (_journal, history) = testing::journal(&["Jarvis", "RunStage"]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "a".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history,
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let request = |method, path: &str, payload: Option<Value>| {
            let req = client.request(method, format!("{base}{path}"))
                .bearer_auth(&token).header("Origin", &base);
            match payload {
                Some(payload) => req.header("Content-Type", "application/json").body(payload.to_string()),
                None => req,
            }
        };
        async fn response(req: reqwest::RequestBuilder, expected: StatusCode) -> Value {
            let reply = req.send().await.unwrap();
            let status = reply.status();
            let value: Value = serde_json::from_slice(&reply.bytes().await.unwrap()).unwrap();
            assert_eq!(status.as_u16(), expected.as_u16(), "{value}");
            value
        }

        use reqwest::Method;
        let jarvis = "/api/bots/jarvis-id/playbooks";
        let peer = "/api/bots/runstage-id/playbooks";
        let draft = json!({
            "slug":"sign-in","title":"Sign in","priority":20,"stale_after_d":5,
            "body_md":"Open the Work profile and look up the Vault key.",
            "triggers":{"keywords":["login"],"regex":[],"error_codes":[]}
        });
        let saved = response(request(Method::POST, jarvis, Some(draft.clone())), StatusCode::OK).await;
        assert_eq!(saved["playbook"], json!({
            "slug":"sign-in","title":"Sign in","priority":20,"stale_after_d":5,
            "body_md":draft["body_md"], "triggers":draft["triggers"],
            "bot_id":"jarvis-id","is_fleet":false,"verified_at_ms":0,"stale":true,"enabled":true,"version":1
        }));

        let mut fleet = draft.clone();
        fleet["fleet"] = json!(true);
        fleet["priority"] = json!(10);
        let shared = response(request(Method::POST, peer, Some(fleet)), StatusCode::OK).await;
        assert_eq!(shared["playbook"]["bot_id"], "*");
        assert_eq!(shared["playbook"]["is_fleet"], true);
        let listed = response(request(Method::GET, jarvis, None), StatusCode::OK).await;
        assert_eq!(listed["playbooks"], json!([shared["playbook"], saved["playbook"]]));
        let listed = response(request(Method::GET, peer, None), StatusCode::OK).await;
        assert_eq!(listed["playbooks"], json!([shared["playbook"]]));

        for (path, payload) in [
            (format!("{jarvis}/sign-in/verify"), None),
            (format!("{peer}/sign-in/verify?fleet=true"), None),
            (format!("{peer}/sign-in/verify"), Some(json!({"fleet":true}))),
        ] {
            let verified = response(request(Method::POST, &path, payload), StatusCode::OK).await;
            assert!(verified["playbook"]["verified_at_ms"].as_i64().unwrap() > 0);
            assert_eq!(verified["playbook"]["stale"], false);
        }

        let item = format!("{jarvis}/sign-in");
        let disabled = response(request(Method::PATCH, &item, Some(json!({"enabled":false}))), StatusCode::OK).await;
        assert_eq!(disabled["playbook"]["enabled"], false);
        let verified = response(request(Method::POST, &format!("{item}/verify"), None), StatusCode::OK).await;
        assert_eq!(verified["playbook"]["enabled"], false);
        assert_eq!(verified["playbook"]["stale"], false);
        let edited = response(request(Method::POST, jarvis, Some(draft.clone())), StatusCode::OK).await;
        assert_eq!(edited["playbook"]["enabled"], false);
        assert_eq!(edited["playbook"]["version"], 2);
        assert_eq!(edited["playbook"]["stale"], true);
        let enabled = response(request(Method::PATCH, &item, Some(json!({"enabled":true}))), StatusCode::OK).await;
        assert_eq!(enabled["playbook"]["enabled"], true);

        let always_draft = json!({
            "slug":"standing-bank","title":"Standing bank flow","priority":75,"stale_after_d":14,
            "body_md":"Always verify bank vault key first.",
            "triggers":{"always":true}
        });
        let always_saved = response(request(Method::POST, jarvis, Some(always_draft)), StatusCode::OK).await;
        assert_eq!(always_saved["playbook"]["triggers"]["always"], true);

        response(request(Method::PATCH, &format!("{peer}/sign-in"), Some(json!({"enabled":false}))), StatusCode::NOT_FOUND).await;
        response(request(Method::GET, "/api/bots/unknown/playbooks", None), StatusCode::NOT_FOUND).await;
        let mut bad = draft;
        bad["triggers"]["regex"] = json!(["["]);
        response(request(Method::POST, jarvis, Some(bad.clone())), StatusCode::UNPROCESSABLE_ENTITY).await;
        bad["triggers"]["regex"] = json!([]);
        bad["body_md"] = json!(concat!("gh", "p_", "R2d2C3poX9yZ8wV7uT6sR5qP4oN3mL2kJ1hG"));
        let error = response(request(Method::POST, jarvis, Some(bad.clone())), StatusCode::UNPROCESSABLE_ENTITY).await;
        assert!(error["error"].as_str().unwrap().contains("Remove secrets"));
        assert!(!error.to_string().contains(bad["body_md"].as_str().unwrap()));
        server.abort();
    }

    #[tokio::test]
    async fn dispatch_status_and_bot_turn_transport_http_endpoints_enforce_auth_and_validation() {
        let scratch = tempfile::tempdir().unwrap();
        let (_journal, history) = testing::journal(&["Jarvis", "RunStage"]);
        {
            let mut db = crate::history::connection(history.file()).unwrap();
            let mut tx = db.transaction().unwrap();
            let sections = [crate::dispatch::attempts::Section {
                task: 501,
                outbox: None,
            }];
            let req = crate::dispatch::attempts::Request {
                logical: "task:501",
                client_id: None,
                launch: "launch-http",
                address: "t1",
                created_ms: 1,
                backend: "codex_rpc",
                epoch: 1,
                session: "sess-http",
                payload: b"ping",
                sections: &sections,
                deadline_ms: 9_999_999_999_999,
            };
            assert_eq!(
                crate::dispatch::attempts::enqueue(&mut tx, &req, 100).unwrap(),
                crate::dispatch::attempts::Admission::Created
            );
            let cur = crate::dispatch::attempts::latest(&tx, "task:501")
                .unwrap()
                .unwrap();
            assert!(
                crate::dispatch::attempts::advance(
                    &mut tx,
                    &cur,
                    crate::dispatch::attempts::Change::Reserve,
                    101
                )
                .unwrap()
            );
            let cur = crate::dispatch::attempts::latest(&tx, "task:501")
                .unwrap()
                .unwrap();
            assert!(
                crate::dispatch::attempts::advance(
                    &mut tx,
                    &cur,
                    crate::dispatch::attempts::Change::Intent,
                    102
                )
                .unwrap()
            );
            let cur = crate::dispatch::attempts::latest(&tx, "task:501")
                .unwrap()
                .unwrap();
            assert!(
                crate::dispatch::attempts::advance(
                    &mut tx,
                    &cur,
                    crate::dispatch::attempts::Change::Lost,
                    103
                )
                .unwrap()
            );
            tx.commit().unwrap();
            crate::dispatch::attempts::record_telemetry(
                &db,
                "task:501",
                1,
                "codex_rpc",
                "launch-http",
                Some(12),
                Some(34),
                Some(56),
                200,
            )
            .unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "b".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history: history.clone(),
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");

        // Unauthenticated requests must be rejected with 401.
        let unauth = client
            .get(format!("{base}/api/dispatch/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status().as_u16(), StatusCode::UNAUTHORIZED.as_u16());

        // Default transport for a registered bot is "core".
        let current_bytes = client
            .get(format!("{base}/api/bots/jarvis-id/turn-transport"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let current: Value = serde_json::from_slice(&current_bytes).unwrap();
        assert_eq!(current, json!({"bot_id": "jarvis-id", "transport": "core"}));

        // Invalid enum value is rejected with 422.
        let bad = client
            .post(format!("{base}/api/bots/jarvis-id/turn-transport"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({"transport": "invalid_backend"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status().as_u16(), StatusCode::UNPROCESSABLE_ENTITY.as_u16());

        // Unknown bot returns 404.
        let missing = client
            .post(format!("{base}/api/bots/does-not-exist/turn-transport"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({"transport": "codex_rpc"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status().as_u16(), StatusCode::NOT_FOUND.as_u16());

        // Valid overrides persist and appear in GET /api/bots/{id}/turn-transport and GET /api/dispatch/status.
        let updated_bytes = client
            .post(format!("{base}/api/bots/jarvis-id/turn-transport"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({"transport": "codex_rpc"}).to_string())
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let updated: Value = serde_json::from_slice(&updated_bytes).unwrap();
        assert_eq!(updated, json!({"bot_id": "jarvis-id", "transport": "codex_rpc"}));

        let updated2_bytes = client
            .post(format!("{base}/api/bots/runstage-id/turn-transport"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({"transport": "agy_acp"}).to_string())
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let updated2: Value = serde_json::from_slice(&updated2_bytes).unwrap();
        assert_eq!(updated2, json!({"bot_id": "runstage-id", "transport": "agy_acp"}));

        let status_bytes = client
            .get(format!("{base}/api/dispatch/status"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let status: Value = serde_json::from_slice(&status_bytes).unwrap();
        assert_eq!(status["phase_counts"]["uncertain"], 1);
        assert!(status["core_calls"]["since_ms"].as_i64().unwrap() > 0);
        assert!(status["core_calls"]["total"].is_u64());
        assert!(status["core_calls"]["by_method"].is_object());
        assert_eq!(status["unresolved"].as_array().unwrap().len(), 1);
        assert_eq!(status["unresolved"][0]["logical_delivery"], "task:501");
        assert_eq!(
            status["telemetry_report"]["by_backend"]["codex_rpc"]["claim_to_accept"]["p50"],
            34
        );
        assert_eq!(
            status["bot_turn_transports"],
            json!({"jarvis-id": "codex_rpc", "runstage-id": "agy_acp"})
        );
        assert_eq!(status["bot_session_backends"], json!({}));
        assert!(status["holder"].is_object());

        // Session backend canary endpoints: default is core, strict+core is 422, holder persists.
        let sb_default: Value = serde_json::from_slice(
            &client
                .get(format!("{base}/api/bots/jarvis-id/session-backend"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            sb_default,
            json!({"bot_id": "jarvis-id", "session_backend": "core", "strict": false})
        );

        let sb_bad = client
            .post(format!("{base}/api/bots/jarvis-id/session-backend"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({"session_backend": "core", "strict": true}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(sb_bad.status().as_u16(), StatusCode::UNPROCESSABLE_ENTITY.as_u16());

        let sb_set: Value = serde_json::from_slice(
            &client
                .post(format!("{base}/api/bots/jarvis-id/session-backend"))
                .bearer_auth(&token)
                .header("Origin", &base)
                .header("Content-Type", "application/json")
                .body(json!({"session_backend": "holder", "strict": true}).to_string())
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            sb_set,
            json!({"bot_id": "jarvis-id", "session_backend": "holder", "strict": true})
        );

        // Project transport operator route: create workspace-host project and toggle to local.
        let proj_id: i64 = {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO projects(id,name,machine,folder,note,created_ms) VALUES(5001,'local-canary',?1,'/tmp','',1)",
                [crate::projects::WORKSPACE_HOST],
            )
            .unwrap();
            5001
        };
        let pt_set: Value = serde_json::from_slice(
            &client
                .post(format!("{base}/api/projects/{proj_id}/transport"))
                .bearer_auth(&token)
                .header("Origin", &base)
                .header("Content-Type", "application/json")
                .body(json!({"project_transport": "local"}).to_string())
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pt_set["project_transport"], "local");

        let status2: Value = serde_json::from_slice(
            &client
                .get(format!("{base}/api/dispatch/status"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            status2["bot_session_backends"]["jarvis-id"],
            json!({"session_backend": "holder", "strict": true})
        );
        assert_eq!(
            status2["project_transports"][proj_id.to_string()]["project_transport"],
            "local"
        );
        server.abort();
    }

    #[tokio::test]
    async fn bot_todos_http_endpoints_and_fleet_todos_roundtrip() {
        let scratch = tempfile::tempdir().unwrap();
        let (_journal, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        let bot_id = bot.id.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "a".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history: history.clone(),
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let origin = base.clone();
        async fn json_of(response: reqwest::Response) -> Value {
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
        }

        // POST /api/bots/{bot}/todos creates a user-added queued todo.
        let created_resp = client
            .post(format!("{base}/api/bots/{bot_id}/todos"))
            .bearer_auth(&token)
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .body(json!({"title": "Cut v0.8.166 release", "eta": "~15m"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(created_resp.status(), StatusCode::CREATED);
        let created_json = json_of(created_resp).await;
        let todo_id = created_json["todo"]["id"].as_i64().unwrap();
        assert_eq!(created_json["todo"]["status"], "queued");
        assert_eq!(created_json["todo"]["source"], "user");
        assert_eq!(created_json["todo"]["eta"], "~15m");

        // A person-created item can wake immediately despite recent activity.
        let now = crate::history::now();
        history.db().unwrap().execute(
            "INSERT INTO journal(core_id,agent,kind,state,text,at_ms) VALUES('core',?1,'reply','received','ok',?2)",
            rusqlite::params![bot.agent_name, now],
        ).unwrap();
        assert_eq!(testing::at(&history, now, &Default::default(), crate::bots::todos::advance), 1);
        history.db().unwrap().execute("UPDATE bot_outbox SET state='typed'", []).unwrap();
        let take_request = || history.db().unwrap().execute("DELETE FROM bot_todo_wakes", []).unwrap();

        // PATCH /api/bots/{bot}/todos/{id} transitions to failed with detail.
        let failed_resp = client
            .patch(format!("{base}/api/bots/{bot_id}/todos/{todo_id}"))
            .bearer_auth(&token)
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .body(json!({"status": "failed", "detail": "Signing cert expired"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(failed_resp.status(), StatusCode::OK);
        let failed_json = json_of(failed_resp).await;
        assert_eq!(failed_json["todo"]["status"], "failed");
        assert_eq!(failed_json["todo"]["detail"], "Signing cert expired");

        // GET /api/fleet/todos includes the failed todo.
        let fleet_resp = client
            .get(format!("{base}/api/fleet/todos"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(fleet_resp.status(), StatusCode::OK);
        let fleet_json = json_of(fleet_resp).await;
        assert_eq!(fleet_json["todos"].as_array().unwrap().len(), 1);
        assert_eq!(fleet_json["todos"][0]["id"], todo_id);
        assert_eq!(fleet_json["todos"][0]["status"], "failed");

        let renamed = client
            .patch(format!("{base}/api/bots/{bot_id}/todos/{todo_id}"))
            .bearer_auth(&token)
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .body(json!({"title":"Finish OAuth setup"}).to_string())
            .send().await.unwrap();
        assert_eq!(renamed.status(), StatusCode::OK);
        let renamed = json_of(renamed).await;
        assert_eq!(renamed["todo"]["title"], "Finish OAuth setup");
        assert_eq!(renamed["todo"]["status"], "failed");
        assert_eq!(renamed["todo"]["detail"], fleet_json["todos"][0]["detail"]);

        // PATCH to done sets completed_ms, and PATCH unknown id returns 404.
        let done_resp = client
            .patch(format!("{base}/api/bots/{bot_id}/todos/{todo_id}"))
            .bearer_auth(&token)
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .body(json!({"status": "done"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(done_resp.status(), StatusCode::OK);
        let done_json = json_of(done_resp).await;
        assert_eq!(done_json["todo"]["status"], "done");
        assert!(done_json["todo"]["completed_ms"].as_i64().is_some());

        let missing_resp = client
            .patch(format!("{base}/api/bots/{bot_id}/todos/999999"))
            .bearer_auth(&token)
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .body(json!({"status": "dismissed"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

        let endpoint = format!("{base}/api/bots/{bot_id}/todos");
        let request = |method, url, payload: Value| {
            client
                .request(method, url)
                .bearer_auth(&token)
                .header("Origin", &origin)
                .header("Content-Type", "application/json")
                .body(payload.to_string())
        };
        let invalid_order = request(
            reqwest::Method::POST,
            endpoint.clone(),
            json!({"title":"Out of range","sort_order":i64::MAX}),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(invalid_order.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_of(invalid_order).await["error"],
            "sort_order must be between 0 and 1000000000."
        );

        let invalid_plan = request(
            reqwest::Method::POST,
            format!("{endpoint}/plan"),
            json!({"items":[
                {"key":"scene","title":"Rollback scene"},
                {"title":"Invalid child","parent":"unknown"},
            ]}),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(invalid_plan.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let after_rollback = client
            .get(&endpoint)
            .bearer_auth(&token)
            .header("Origin", &origin)
            .send()
            .await
            .unwrap();
        assert!(
            json_of(after_rollback).await["todos"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let plan = request(
            reqwest::Method::POST,
            format!("{endpoint}/plan"),
            json!({"items":[
                {"key":"scene","title":"Scene 2"},
                {"key":"voice","title":"Voice","parent":"scene"},
                {"key":"render","title":"Render","depends_on":["voice"]},
            ]}),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(plan.status(), StatusCode::CREATED);
        let plan = json_of(plan).await;
        let scene = plan["keys"]["scene"].as_i64().unwrap();
        let voice = plan["keys"]["voice"].as_i64().unwrap();
        let render = plan["keys"]["render"].as_i64().unwrap();
        assert_eq!(plan["todos"][1]["parent_id"], scene);
        assert_eq!(plan["todos"][2]["blocked_by"], json!([voice]));
        assert_eq!(take_request(), 1);

        let stills = request(reqwest::Method::POST, endpoint.clone(), json!({
            "title":"Stills","parent_id":scene,"sort_order":0,"depends_on":[voice],"detail":"Use the art brief"
        })).send().await.unwrap();
        assert_eq!(stills.status(), StatusCode::CREATED);
        let stills = json_of(stills).await;
        let stills_id = stills["todo"]["id"].as_i64().unwrap();
        assert_eq!(stills["todo"]["sort_order"], 0);
        assert_eq!(stills["todo"]["detail"], "Use the art brief");
        assert_eq!(take_request(), 0);
        let patch =
            |id, payload| request(reqwest::Method::PATCH, format!("{endpoint}/{id}"), payload);

        let detached = patch(stills_id, json!({"parent_id":null,"depends_on":[]}))
            .send()
            .await
            .unwrap();
        let detached = json_of(detached).await;
        assert!(detached["todo"]["parent_id"].is_null());
        assert_eq!(detached["todo"]["depends_on"], json!([]));
        assert_eq!(take_request(), 1);
        let blocked = patch(render, json!({"status":"in_progress"}))
            .send()
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(take_request(), 0);
        assert!(json_of(blocked).await.to_string().contains("force=true"));
        let forced = patch(render, json!({"status":"in_progress","force":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(json_of(forced).await["todo"]["status"], "in_progress");
        assert_eq!(take_request(), 1);
        let queued = patch(render, json!({"status":"queued"}))
            .send()
            .await
            .unwrap();
        assert_eq!(queued.status(), StatusCode::OK);
        let review = patch(
            voice,
            json!({"status":"in_review","detail":"Approve the read"}),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(json_of(review).await["todo"]["detail"], "Approve the read");
        let approved = patch(voice, json!({"status":"done"})).send().await.unwrap();
        let approved = json_of(approved).await;
        assert_eq!(approved["unblocked"][0]["id"], render);
        assert_eq!(approved["unblocked"][0]["blocked_by"], json!([]));
        assert_eq!(approved["parent_complete"]["id"], scene);
        assert_eq!(take_request(), 1);

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bot_todo_cli_and_mcp_commands_execute_end_to_end() {
        let scratch = tempfile::tempdir().unwrap();
        let (_journal, history) = testing::journal(&["Jarvis", "Beta"]);
        let key = testing::session(&history, "Jarvis", "t1");
        let w = crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history,
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            port: 0,
            token: String::new(),
        };

        w.history.db().unwrap().execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<205)
             INSERT INTO bot_todos (bot, title, source, status, created_ms, updated_ms)
             SELECT 'jarvis-id', 'Stale helper: ' || i, 'helper',
                CASE WHEN i % 2 = 0 THEN 'failed' ELSE 'in_review' END, 1, 1 FROM n",
            [],
        ).unwrap();

        let added = crate::bots::answer(
            &w,
            Ok("core".into()),
            &key,
            crate::bots::Ask::TodoAdd {
                title: "Verify release checksum".into(),
                eta: Some("~5m".into()),
                active: false,
                placement: Default::default(),
            },
        )
        .await
        .unwrap();
        assert!(added.starts_with("#todo-"), "{added}");
        let id: i64 = added.trim_start_matches("#todo-").parse().unwrap();

        let listed = crate::bots::answer(&w, Ok("core".into()), &key, crate::bots::Ask::TodoList)
            .await
            .unwrap();
        assert!(
            listed.contains(&added) && listed.contains("[ready]") && listed.contains("[ETA ~5m]"),
            "{listed}"
        );

        assert_eq!(listed.lines().count(), 1);
        assert!(listed.contains("Verify release checksum"));

        let started = crate::bots::answer(
            &w,
            Ok("core".into()),
            &key,
            crate::bots::Ask::TodoStart { id, force: false },
        )
        .await
        .unwrap();
        assert!(started.contains(&added), "{started}");

        let failed = crate::bots::answer(
            &w,
            Ok("core".into()),
            &key,
            crate::bots::Ask::TodoFail {
                id,
                reason: "SHA mismatch".into(),
            },
        )
        .await
        .unwrap();
        assert!(failed.contains("failed"), "{failed}");

        let listed_failed = crate::bots::answer(&w, Ok("core".into()), &key, crate::bots::Ask::TodoList)
            .await
            .unwrap();
        assert!(listed_failed.contains("[failed]") && listed_failed.contains("SHA mismatch"), "{listed_failed}");

        crate::bots::answer(&w, Ok("core".into()), &key, crate::bots::Ask::TodoDone { id })
            .await
            .unwrap();
        let empty_list = crate::bots::answer(&w, Ok("core".into()), &key, crate::bots::Ask::TodoList)
            .await
            .unwrap();
        assert_eq!(empty_list, "No open todos.");

        let second = crate::bots::answer(
            &w,
            Ok("core".into()),
            &key,
            crate::bots::Ask::TodoAdd {
                title: "Drop me".into(),
                eta: None,
                active: true,
                placement: Default::default(),
            },
        )
        .await
        .unwrap();
        let second_id: i64 = second.trim_start_matches("#todo-").parse().unwrap();
        crate::bots::answer(&w, Ok("core".into()), &key, crate::bots::Ask::TodoDismiss { id: second_id, reason: None })
            .await
            .unwrap();
        let empty_again = crate::bots::answer(&w, Ok("core".into()), &key, crate::bots::Ask::TodoList)
            .await
            .unwrap();
        assert_eq!(empty_again, "No open todos.");

        let execute = |ask| crate::bots::answer(&w, Ok("core".into()), &key, ask);
        let plan = execute(crate::bots::Ask::TodoPlan {
            items: serde_json::from_value(json!([
                {"key":"scene","title":"Scene 4"},
                {"key":"voice","title":"Voice","parent":"scene"},
                {"key":"stills","title":"Stills","parent":"scene","depends_on":["voice"]}
            ]))
            .unwrap(),
        })
        .await
        .unwrap();
        let plan: Value = serde_json::from_str(&plan).unwrap();
        let scene = plan["keys"]["scene"].as_i64().unwrap();
        let voice = plan["keys"]["voice"].as_i64().unwrap();
        let stills = plan["keys"]["stills"].as_i64().unwrap();
        let listed = execute(crate::bots::Ask::TodoList).await.unwrap();
        assert_eq!(
            listed,
            format!(
                "#todo-{scene} [ready] Scene 4 [0/2 done]\n  #todo-{voice} [ready] Voice\n  #todo-{stills} [blocked by #todo-{voice}] Stills"
            )
        );
        assert!(
            execute(crate::bots::Ask::TodoStart {
                id: stills,
                force: false
            })
            .await
            .unwrap_err()
            .contains("Voice")
        );
        let mcp_call = |name, arguments| {
            let request = json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            });
            let reply = super::super::mcp::handle_message(&request, true, &|action| {
                let crate::helpers::Action::Bot(ask) = action else {
                    panic!("expected a bot action");
                };
                tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(execute(ask)))
            }).unwrap();
            let result = &reply["result"];
            assert_ne!(result["isError"], true, "{reply}");
            result["content"][0]["text"].as_str().unwrap().to_owned()
        };
        mcp_call("todo_review", json!({"id":voice,"reviewer":"Beta","detail":"Check the read"}));
        let listed = mcp_call("todo_list", json!({}));
        assert!(listed.contains(&format!("  #todo-{voice} [in_review] Voice — Reviewer: Beta — Check the read")));
        let completed = mcp_call("todo_done", json!({"id":voice}));
        assert!(completed.contains(&format!("Newly unblocked: #todo-{stills} Stills")));
        let listed = mcp_call("todo_list", json!({}));
        assert!(
            listed.contains("Scene 4 [1/2 done]")
                && listed.contains(&format!("  #todo-{stills} [ready]"))
        );
        let completed = mcp_call("todo_done", json!({"id":stills}));
        assert!(completed.contains(&format!("All children of #todo-{scene}")));
        let mcp_plan = mcp_call("todo_add_plan", json!({"items":[
            {"key":"render","title":"Render","parent":scene,"depends_on":[stills],"active":true}
        ]}));
        let mcp_plan: Value = serde_json::from_str(&mcp_plan).unwrap();
        assert_eq!(mcp_plan["todos"][0]["status"], "in_progress");
        assert_eq!(mcp_plan["todos"][0]["parent_id"], scene);
        assert_eq!(mcp_plan["todos"][0]["blocked_by"], json!([]));
        mcp_call("todo_done", json!({"id":scene}));
        let listed = mcp_call("todo_list", json!({}));
        let render = mcp_plan["keys"]["render"].as_i64().unwrap();
        assert!(listed.contains(&format!("#todo-{scene} [done] Scene 4 [2/3 done]")));
        assert!(listed.contains(&format!("  #todo-{render} [in_progress] Render")));
    }

    #[tokio::test]
    async fn mission_http_endpoints_clear_on_empty_objective_and_refuse_pause() {
        let scratch = tempfile::tempdir().unwrap();
        let (_journal, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        let bot_id = bot.id.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "b".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history: history.clone(),
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let endpoint = format!("{base}/api/bots/{bot_id}/mission");
        let send_json = |method: reqwest::Method, url: String, payload: Value| {
            client
                .request(method, url)
                .bearer_auth(&token)
                .header("Origin", &base)
                .header("Content-Type", "application/json")
                .body(payload.to_string())
                .send()
        };
        async fn json_of(response: reqwest::Response) -> Value {
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
        }

        // Set an active mission via POST.
        let created = send_json(
            reqwest::Method::POST,
            endpoint.clone(),
            json!({"objective": "Grow weekly signups"}),
        )
        .await
        .unwrap();
        assert_eq!(created.status(), StatusCode::OK);
        let created_json = json_of(created).await;
        assert_eq!(created_json["mission"]["state"], "active");
        assert_eq!(created_json["mission"]["objective"], "Grow weekly signups");

        // POST /mission/pause returns 409 mission_pause_disabled and keeps the mission active.
        let paused = send_json(
            reqwest::Method::POST,
            format!("{endpoint}/pause"),
            json!({}),
        )
        .await
        .unwrap();
        assert_eq!(paused.status(), StatusCode::CONFLICT);
        let paused_json = json_of(paused).await;
        assert_eq!(paused_json["kind"], "mission_pause_disabled");
        assert!(paused_json["error"].as_str().unwrap().contains("cannot be paused"));
        assert_eq!(missions::latest(&history.db().unwrap(), &bot_id, 0).unwrap().unwrap().state, "active");

        // Without an objective only the settings change. This is the main bot, so its timer cannot be taken away.
        let rhythm = send_json(reqwest::Method::PUT, endpoint.clone(), json!({"interval_seconds": 1800, "wake_mode": "self_timer"}))
            .await
            .unwrap();
        assert_eq!(rhythm.status(), StatusCode::OK);
        let rhythm_json = json_of(rhythm).await;
        assert_eq!(rhythm_json["mission"]["objective"], "Grow weekly signups");
        assert_eq!(rhythm_json["mission"]["interval_seconds"], 1800);
        for refused in [json!({"wake_mode": "main_directed"}), json!({"objective": "Rest", "wake_mode": "main_directed"}), json!({})] {
            let answer = send_json(reqwest::Method::PUT, endpoint.clone(), refused.clone()).await.unwrap();
            assert!(answer.status().is_client_error(), "{refused}");
        }
        let kept = missions::latest(&history.db().unwrap(), &bot_id, 0).unwrap().unwrap();
        assert_eq!((kept.objective.as_str(), kept.wake_mode, kept.state.as_str()), ("Grow weekly signups", missions::WakeMode::SelfTimer, "active"));

        // PUT /mission with whitespace objective clears/stops the active mission cleanly.
        let cleared = send_json(
            reqwest::Method::PUT,
            endpoint.clone(),
            json!({"objective": "   "}),
        )
        .await
        .unwrap();
        assert_eq!(cleared.status(), StatusCode::OK);
        let cleared_json = json_of(cleared).await;
        assert_eq!(cleared_json["mission"]["state"], "stopped");
        assert_eq!(missions::latest(&history.db().unwrap(), &bot_id, 0).unwrap().unwrap().state, "stopped");

        // POST /mission with empty objective when already cleared returns 200 {"mission": null}.
        let cleared_again = send_json(
            reqwest::Method::POST,
            endpoint.clone(),
            json!({"objective": ""}),
        )
        .await
        .unwrap();
        assert_eq!(cleared_again.status(), StatusCode::OK);
        let again_json = json_of(cleared_again).await;
        assert!(again_json["mission"].is_null());

        server.abort();
    }

    #[tokio::test]
    async fn external_todos_http_endpoint_upserts_idempotently_with_zero_wakes() {
        let scratch = tempfile::tempdir().unwrap();
        let (_journal, history) = testing::journal(&["Boppy", "Saldora"]);
        let boppy = testing::bot(&history, "Boppy");
        let saldora = testing::bot(&history, "Saldora");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "c".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history: history.clone(),
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let send_json = |method: reqwest::Method, url: String, payload: Value| {
            client
                .request(method, url)
                .bearer_auth(&token)
                .header("Origin", &base)
                .header("Content-Type", "application/json")
                .body(payload.to_string())
                .send()
        };
        let get_json = |url: String| {
            client
                .get(url)
                .bearer_auth(&token)
                .header("Origin", &base)
                .send()
        };
        async fn json_of(response: reqwest::Response) -> Value {
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
        }

        let boppy_ext = format!("{base}/api/bots/{}/todos/external", boppy.id);
        let saldora_ext = format!("{base}/api/bots/{}/todos/external", saldora.id);

        // 1. Create batch on Boppy (Deastro mirror)
        let batch = json!({
            "source_prefix": "deastro:boppy:",
            "items": [
                {
                    "external_ref": "deastro:boppy:epic-1",
                    "title": "Launch spring campaign",
                    "status": "in_progress",
                    "source_url": "https://deastro.local/boppy/epic-1",
                    "priority": 1
                },
                {
                    "external_ref": "deastro:boppy:task-1",
                    "title": "Approve creative brief",
                    "detail": "Mirrored from Deastro",
                    "status": "review",
                    "source_url": "https://deastro.local/boppy/task-1",
                    "sort_order": 2,
                    "parent_external_ref": "deastro:boppy:epic-1"
                }
            ]
        });
        let resp1 = send_json(reqwest::Method::PUT, boppy_ext.clone(), batch.clone())
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let body1 = json_of(resp1).await;
        assert_eq!(body1["bot_id"], boppy.id);
        assert_eq!(body1["created"], 2);
        assert_eq!(body1["updated"], 0);
        assert_eq!(body1["unchanged"], 0);
        assert_eq!(body1["pruned"], 0);
        assert_eq!(body1["items"][0]["source"], "external");
        assert_eq!(body1["items"][0]["external_ref"], "deastro:boppy:epic-1");
        assert_eq!(body1["items"][0]["source_url"], "https://deastro.local/boppy/epic-1");
        assert_eq!(body1["items"][1]["status"], "in_review");
        let epic_id = body1["items"][0]["id"].as_i64().unwrap();
        let task_id = body1["items"][1]["id"].as_i64().unwrap();
        assert_eq!(body1["items"][1]["parent_id"], epic_id);

        // 2. Repeat exact same PUT -> strict idempotent no-op
        let resp2 = send_json(reqwest::Method::PUT, boppy_ext.clone(), batch)
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let body2 = json_of(resp2).await;
        assert_eq!(body2["created"], 0);
        assert_eq!(body2["updated"], 0);
        assert_eq!(body2["unchanged"], 2);
        assert_eq!(body2["pruned"], 0);
        assert_eq!(body2["items"][0]["id"], epic_id);

        // 3. Same external_ref on Saldora is isolated
        let resp_saldora = send_json(
            reqwest::Method::PUT,
            saldora_ext,
            json!({
                "items": [{"external_ref": "deastro:boppy:epic-1", "title": "Saldora copy", "status": "queued"}]
            }),
        )
        .await
        .unwrap();
        assert_eq!(resp_saldora.status(), StatusCode::OK);
        let body_saldora = json_of(resp_saldora).await;
        assert_eq!(body_saldora["created"], 1);
        assert_ne!(body_saldora["items"][0]["id"], epic_id);

        // 4. Add DMT item on Boppy, then prune only deastro:boppy:* missing task-1
        let dmt_resp = send_json(
            reqwest::Method::PUT,
            boppy_ext.clone(),
            json!({
                "source_prefix": "dmt:",
                "items": [{"external_ref": "dmt:goal-7", "title": "DMT goal", "status": "queued"}]
            }),
        )
        .await
        .unwrap();
        assert_eq!(dmt_resp.status(), StatusCode::OK);

        let prune_resp = send_json(
            reqwest::Method::PUT,
            boppy_ext.clone(),
            json!({
                "source_prefix": "deastro:boppy:",
                "prune_missing": true,
                "items": [
                    {
                        "external_ref": "deastro:boppy:epic-1",
                        "title": "Launch spring campaign (updated)",
                        "status": "in_progress",
                        "source_url": "https://deastro.local/boppy/epic-1",
                        "sort_order": 1
                    }
                ]
            }),
        )
        .await
        .unwrap();
        assert_eq!(prune_resp.status(), StatusCode::OK);
        let prune_body = json_of(prune_resp).await;
        assert_eq!(prune_body["created"], 0);
        assert_eq!(prune_body["updated"], 1);
        assert_eq!(prune_body["unchanged"], 0);
        assert_eq!(prune_body["pruned"], 1);
        assert_eq!(prune_body["pruned_ids"], json!([task_id]));

        // 5. Visible in GET /api/bots/{id}/todos and GET /api/fleet/todos
        let listed = json_of(
            get_json(format!("{base}/api/bots/{}/todos", boppy.id))
                .await
                .unwrap(),
        )
        .await;
        let refs: Vec<&str> = listed["todos"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["external_ref"].as_str())
            .collect();
        assert!(refs.contains(&"deastro:boppy:epic-1"));
        assert!(refs.contains(&"dmt:goal-7"));
        assert!(!refs.contains(&"deastro:boppy:task-1"));

        let fleet = json_of(get_json(format!("{base}/api/fleet/todos")).await.unwrap()).await;
        assert!(
            fleet["todos"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["external_ref"] == "deastro:boppy:epic-1" && t["source"] == "external")
        );

        // 6. PATCH refuses mutating read-only external todos
        let patch_ext = send_json(
            reqwest::Method::PATCH,
            format!("{base}/api/bots/{}/todos/{epic_id}", boppy.id),
            json!({"status": "done"}),
        )
        .await
        .unwrap();
        assert_eq!(patch_ext.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 7. Unknown bot -> 404; invalid status / URL -> 422
        let missing_bot = send_json(
            reqwest::Method::PUT,
            format!("{base}/api/bots/does-not-exist/todos/external"),
            json!({"items": []}),
        )
        .await
        .unwrap();
        assert_eq!(missing_bot.status(), StatusCode::NOT_FOUND);

        let bad_req = send_json(
            reqwest::Method::PUT,
            boppy_ext,
            json!({"items": [{"external_ref": "dmt:1", "title": "X", "status": "bogus"}]}),
        )
        .await
        .unwrap();
        assert_eq!(bad_req.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 8. CRITICAL zero-wake & zero-auto-dispatch invariant:
        //    - bot_todo_wakes has 0 rows
        //    - todos::advance posts 0 outbox entries for either bot!
        let wake_rows: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT count(*) FROM bot_todo_wakes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(wake_rows, 0);
        let posted = testing::at(
            &history,
            crate::bots::todos::CLEANUP_INTERVAL_MS * 2,
            &Settings::default(),
            crate::bots::todos::advance,
        );
        assert_eq!(posted, 0);
        let outbox_rows: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT count(*) FROM bot_outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(outbox_rows, 0);

        server.abort();
    }

    #[tokio::test]
    async fn person_message_via_bot_messages_mirrors_clean_history_with_include_person_opt_in() {
        let scratch = tempfile::tempdir().unwrap();
        let (_journal, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        let bot_id = bot.id.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "c".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history: history.clone(),
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let post_json = |url: String, payload: Value| {
            client
                .post(url)
                .bearer_auth(&token)
                .header("Origin", &base)
                .header("Content-Type", "application/json")
                .body(payload.to_string())
                .send()
        };
        let get_json = |url: String| {
            client
                .get(url)
                .bearer_auth(&token)
                .header("Origin", &base)
                .send()
        };
        async fn json_of(response: reqwest::Response) -> Value {
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
        }

        // Submit a mobile message via POST /api/bots/{id}/messages with a client_message_id.
        let resp = post_json(
            format!("{base}/api/bots/{bot_id}/messages"),
            json!({
                "text": "Hey Jarvis, deploy staging from my phone",
                "client_message_id": "ios-msg-1"
            }),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let accepted = json_of(resp).await;
        let task1 = accepted["task_id"].as_i64().unwrap();

        // Also submit a choice-card answer and a message with an attachment.
        let choice_resp = post_json(
            format!("{base}/api/bots/{bot_id}/messages"),
            json!({
                "text": "Deploy now",
                "client_message_id": "ios-choice-2",
                "choice_reply": { "quote": "Jarvis: Ready to deploy?" }
            }),
        )
        .await
        .unwrap();
        assert_eq!(choice_resp.status(), StatusCode::ACCEPTED);
        let task2 = json_of(choice_resp).await["task_id"].as_i64().unwrap();

        let task3 = crate::bot_messages::admit(
            &history,
            &bot_id,
            serde_json::from_value(json!({
                "text": "Check screenshot",
                "client_message_id": "ios-file-3"
            }))
            .unwrap(),
            &[crate::groups::Upload {
                name: "screen.png".into(),
                data: axum::body::Bytes::from_static(b"png"),
            }],
        )
        .unwrap();

        // Add one normal notice so we verify legacy vs opt-in filtering side-by-side.
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO bot_history (bot,kind,text,at_ms,unread,notify,code) VALUES (?1,'notice','Bot woke up.',9999999999999,0,0,'woke')",
                [&bot_id],
            )
            .unwrap();

        // Legacy GET /api/bots/history (no include_person) and falsy query values must omit person messages completely.
        for suffix in ["", "&include_person=", "&include_person=0", "&include_person=false", "&include_person=FALSE"] {
            let legacy = json_of(
                get_json(format!("{base}/api/bots/history?after=0&limit=50{suffix}"))
                    .await
                    .unwrap(),
            )
            .await;
            let legacy_items = legacy["items"].as_array().unwrap();
            assert_eq!(legacy_items.len(), 1, "person rows leaked for query suffix {suffix:?}");
            assert_eq!(legacy_items[0]["kind"], "notice");
            assert_eq!(legacy_items[0]["text"], "Bot woke up.");
        }

        // Opt-in GET /api/bots/history?include_person=1 returns person entries with clean fields.
        let opt_in = json_of(
            get_json(format!("{base}/api/bots/history?after=0&limit=50&include_person=1"))
                .await
                .unwrap(),
        )
        .await;
        let items = opt_in["items"].as_array().unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0]["kind"], "person");
        assert_eq!(items[0]["text"], "Hey Jarvis, deploy staging from my phone");
        assert_eq!(items[0]["journal"], task1);
        assert_eq!(items[0]["client_message_id"], "ios-msg-1");
        assert_eq!(items[0]["unread"], false);
        assert_eq!(items[0]["notify"], false);
        assert!(items[0].get("files").is_none());

        assert_eq!(items[1]["kind"], "person");
        assert_eq!(items[1]["text"], "In reply to “Jarvis: Ready to deploy?”\nDeploy now");
        assert_eq!(items[1]["journal"], task2);
        assert_eq!(items[1]["client_message_id"], "ios-choice-2");

        assert_eq!(items[2]["kind"], "person");
        assert_eq!(items[2]["text"], "Check screenshot");
        assert_eq!(items[2]["journal"], task3);
        assert_eq!(items[2]["client_message_id"], "ios-file-3");
        assert_eq!(items[2]["files"], json!(["screen.png"]));

        assert_eq!(items[3]["kind"], "notice");
        assert_eq!(items[3]["text"], "Bot woke up.");

        // kind=notice even with include_person=1 must NOT leak person rows; kind=person returns only person rows.
        let only_notices = json_of(
            get_json(format!("{base}/api/bots/history?include_person=1&kind=notice"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(only_notices["items"].as_array().unwrap().len(), 1);
        let only_person = json_of(
            get_json(format!("{base}/api/bots/history?include_person=1&kind=person"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(only_person["items"].as_array().unwrap().len(), 3);

        // Directory unread stays 0 (person messages never increment unread).
        let dir = json_of(get_json(format!("{base}/api/bots")).await.unwrap()).await;
        let listed = dir["bots"].as_array().unwrap();
        assert_eq!(listed[0]["unread"], 0);

        // Bot memory bot_history highlights exclude person_message rows (avoiding journal duplicates).
        let mem = super::super::memory::build(&history.db().unwrap(), &bot_id).unwrap().unwrap();
        assert!(
            !mem.text.contains("[notice/person_message]"),
            "person_message should not appear in bot_history memory highlights: {}",
            mem.text
        );

        // Cancelling a pending bot message removes its mirrored person_message entry.
        assert!(crate::bot_messages::cancel_pending(&history, &bot_id, task1).unwrap());
        let after_cancel = json_of(
            get_json(format!("{base}/api/bots/history?include_person=1&kind=person"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(after_cancel["items"].as_array().unwrap().len(), 2);

        server.abort();
    }

    #[test]
    fn person_message_cleaning_and_launch_scoping_exclude_internal_and_non_bot_tasks() {
        let (_journal, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        let db = history.db().unwrap();

        // Clean envelope stripping preserves user text and choice quotes.
        let wrapped = "Standing instructions for this whole conversation:\nBe helpful.\n\nMy first message:\n[SwarmHub person profile]\nTimezone: Europe/Warsaw\n[/SwarmHub person profile]\n\n[SwarmHub notes for this bot]\n- Rule one\n\nShip the fix\n\nAttached files (name and terminal path):\n[{\"name\":\"a.png\",\"path\":\"/tmp/a.png\"}]";
        assert_eq!(rules::clean_person_message(wrapped), "Ship the fix");
        assert_eq!(
            rules::clean_person_message("[SwarmHub message #7]\nIn reply to “Jarvis: Ship?”\nYes"),
            "In reply to “Jarvis: Ship?”\nYes"
        );
        // Attachment-only messages (without preceding text) strip leading attached-file JSON cleanly.
        assert_eq!(
            rules::clean_person_message(
                "\n\nAttached files (name and terminal path):\n[{\"name\":\"a.png\",\"path\":\"/tmp/a.png\"}]"
            ),
            ""
        );
        assert_eq!(
            rules::clean_person_message(
                "Attached files (name and terminal path):\n[{\"name\":\"a.png\",\"path\":\"/tmp/a.png\"}]"
            ),
            ""
        );
        assert_eq!(
            rules::clean_person_message(
                "[SwarmHub message #42]\nAttached files (name and terminal path):\n[{\"name\":\"a.png\",\"path\":\"/tmp/a.png\"}]"
            ),
            ""
        );

        // Genuine user messages with SwarmHub envelope tags or literal "[SwarmHub]" prefix must NOT be dropped.
        assert!(
            rules::record_person_message(&db, &bot.id, 880, "[SwarmHub message #42]\nHello", 900, false)
                .unwrap()
                .is_some()
        );
        assert!(
            rules::record_person_message(&db, &bot.id, 881, "[SwarmHub] deploy prod", 901, false)
                .unwrap()
                .is_some()
        );
        assert!(
            rules::record_person_message(
                &db,
                &bot.id,
                882,
                "[SwarmHub person profile]\nTimezone: UTC\n[/SwarmHub person profile]\n\nHello profile",
                902,
                false
            )
            .unwrap()
            .is_some()
        );
        assert!(
            rules::record_person_message(
                &db,
                &bot.id,
                883,
                "\n\nAttached files (name and terminal path):\n[{\"name\":\"doc.pdf\",\"path\":\"/tmp/doc.pdf\"}]",
                903,
                true
            )
            .unwrap()
            .is_some()
        );
        let recorded_texts: Vec<(i64, String)> = db
            .prepare("SELECT journal, text FROM bot_history WHERE journal IN (880, 881, 882, 883) ORDER BY journal")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            recorded_texts,
            vec![
                (880, "Hello".to_owned()),
                (881, "[SwarmHub] deploy prod".to_owned()),
                (882, "Hello profile".to_owned()),
                (883, String::new()),
            ]
        );
        db.execute("DELETE FROM bot_history WHERE journal IN (880, 881, 882, 883)", [])
            .unwrap();

        // Internal bot-to-bot, mission, check-in, goal, routine, and [From SwarmHub] tasks are never mirrored.
        for internal in [
            "[From SwarmHub] Your helper h1 finished.",
            "[SwarmHub message #99]\n[From SwarmHub] Check status",
            "[Open hand-off, from SwarmHub] Pick up work",
            "[Message from the bot Scout, passed on by SwarmHub] Check logs",
            "[Mission cycle 3, from SwarmHub] Continue mission",
            "[Scheduled check-in, from SwarmHub] Report status",
            "[Goal step 2, from SwarmHub] Run tests",
            "[Routine run, from SwarmHub] Daily digest",
        ] {
            assert_eq!(
                rules::record_person_message(&db, &bot.id, 900, internal, 1000, false).unwrap(),
                None,
                "internal task must not be recorded: {internal}"
            );
        }

        // Finishing a pending task as NotSent cleans up any mirrored person_message row.
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, task_origin)
             VALUES (950, 'core-1', 't1', 1, ?1, 'task', 'pending', 'Will fail', 1500, 'user')",
            [&bot.agent_name],
        )
        .unwrap();
        assert!(
            rules::record_person_message(&db, &bot.id, 950, "Will fail", 1500, false)
                .unwrap()
                .is_some()
        );
        drop(db);
        history
            .finish(950, crate::history::State::NotSent, Some("failed"), None)
            .unwrap();
        let db = history.db().unwrap();
        let remaining_950: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM bot_history WHERE journal=950 AND code=?1",
                [rules::PERSON_MESSAGE_CODE],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_950, 0, "NotSent finish must remove mirrored person_message");

        // Direct session launch for a registered bot mirrors with journal.client_message_id.
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms, parent_bot_id)
             VALUES (100, 'launch-jarvis', 'core-1', 't1', 1, ?1, 'task', 'sent', 'Init', 1000, ?2)",
            rusqlite::params![&bot.agent_name, &bot.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, task_origin, client_message_id)
             VALUES (101, 'core-1', 't1', 1, ?1, 'task', 'sent', 'From mobile session send', 2000, 'user', 'ios-direct-101')",
            [&bot.agent_name],
        )
        .unwrap();
        let entry_id = rules::record_person_message_for_launch(
            &db,
            "launch-jarvis",
            101,
            "From mobile session send",
            2000,
            false,
        )
        .unwrap();
        assert!(entry_id.is_some());

        // Helper launch is excluded.
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES (200, 'launch-helper', 'core-1', 't2', 2, ?1, 'task', 'sent', 'Help', 3000)",
            [&bot.agent_name],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
             VALUES (200, 'launch-jarvis', 'Helper', 'medium', 'fixture', 'default')",
            [],
        )
        .unwrap();
        assert_eq!(
            rules::record_person_message_for_launch(&db, "launch-helper", 201, "Helper msg", 3100, false).unwrap(),
            None
        );

        // Group chat member launch is excluded.
        db.execute(
            "INSERT INTO groups (id, core, name, created_at) VALUES (1, 'core-1', 'Team', 1000)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES (300, 'launch-group', 'core-1', 't3', 3, ?1, 'task', 'sent', 'Hi group', 4000)",
            [&bot.agent_name],
        )
        .unwrap();
        db.execute(
            "INSERT INTO group_members (group_id, address, created_ms, name, launch_key)
             VALUES (1, 't3', 3, 'Jarvis', 'launch-group')",
            [],
        )
        .unwrap();
        assert_eq!(
            rules::record_person_message_for_launch(&db, "launch-group", 301, "Group msg", 4100, false).unwrap(),
            None
        );

        // Verify entries() projects client_message_id from journal when include_person=true, and hides when false.
        let hidden = rules::entries(&db, &rules::Lines { bot: Some(&bot.id), limit: 50, ..Default::default() }).unwrap();
        assert!(hidden.is_empty());
        let visible = rules::entries(
            &db,
            &rules::Lines {
                bot: Some(&bot.id),
                limit: 50,
                include_person: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].kind, "person");
        assert_eq!(visible[0].text, "From mobile session send");
        assert_eq!(visible[0].journal, Some(101));
        assert_eq!(visible[0].client_message_id.as_deref(), Some("ios-direct-101"));
        assert!(!visible[0].unread && !visible[0].notify);
    }

    #[test]
    fn directory_includes_latest_non_helper_session_for_each_bot() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Quiet"]);
        let db = history.db().unwrap();
        let jarvis = super::super::one(&db, &testing::id_of("Jarvis")).unwrap().unwrap();
        let quiet = super::super::one(&db, &testing::id_of("Quiet")).unwrap().unwrap();

        // Older bot launch, newer bot launch, and an even newer helper launch that must be excluded.
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms, parent_bot_id)
             VALUES (10, 'lk-old', 'core-a', 't1', 1000, ?1, 'task', 'sent', 'Old', 1000, ?2)",
            params![&jarvis.agent_name, &jarvis.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms, parent_bot_id)
             VALUES (20, 'lk-new', 'core-a', 't2', 2000, ?1, 'task', 'sent', 'New', 2000, ?2)",
            params![&jarvis.agent_name, &jarvis.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES (30, 'lk-helper', 'core-a', 't3', 3000, ?1, 'task', 'sent', 'Helper', 3000)",
            [&jarvis.agent_name],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
             VALUES (30, 'lk-new', 'Sub', 'medium', 'codex', 'default')",
            [],
        )
        .unwrap();

        let dir = directory(&db).unwrap();
        let bots = dir["bots"].as_array().unwrap();
        let j_view = bots.iter().find(|b| b["id"] == jarvis.id).unwrap();
        assert_eq!(
            j_view["latest_session"],
            json!({"core": "core-a", "address": "t2", "created_ms": 2000})
        );
        let q_view = bots.iter().find(|b| b["id"] == quiet.id).unwrap();
        assert!(q_view.get("latest_session").is_none());
    }

    #[test]
    fn the_feed_and_the_directory_list_the_window_a_bot_has_stood_at_longest() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Quiet"]);
        let (jarvis, infra) = (testing::id_of("Jarvis"), testing::id_of("Infra"));
        let held = testing::session(&history, "Jarvis", "t1");
        let unseen = testing::session(&history, "Infra", "t2");
        let db = history.db().unwrap();
        let listed = || {
            let query = HistoryQuery {
                bot: None, kind: None, after: None, before: None, limit: None, include_person: None, compact: None,
            };
            let feed = history_payload(&db, &query).unwrap()["blocked_windows"].clone();
            // The directory says the same, bot by bot.
            for bot in directory(&db).unwrap()["bots"].as_array().unwrap() {
                let row = feed.as_array().unwrap().iter().find(|row| row["bot"] == bot["id"]);
                let same = row.map(|row| json!({"since_ms": row["since_ms"], "terminal": row["terminal"]}));
                assert_eq!(bot["blocked_window"], json!(same));
            }
            feed
        };
        assert_eq!(listed(), json!([]));

        // Messages are held for a window Core does not report as blocked. Another session only cannot be read.
        let hold = |key: &str, seen: i64| {
            let record = json!({"signature":"menu","notice_id":0,"person_tasks":[],"bot_outbox":[],"since_ms":4_000,"seen_ms":seen});
            db.execute(
                "INSERT OR REPLACE INTO bot_state(key,value) VALUES('blocked_window:'||?1,?2)",
                params![key, record.to_string()],
            )
            .unwrap();
        };
        hold(&held, 5_000);
        hold(&unseen, 0);
        let first = json!([{"bot": jarvis, "since_ms": 5_000, "terminal": {"address": "t1", "created_ms": 42}}]);
        assert_eq!(listed(), first);

        // A newer window of the same bot in another terminal, a helper's, and one whose countdown is over.
        let open = |launch: &str, bot: &str, helper: Option<&str>, opened: i64, deadline: Option<i64>| {
            db.execute(
                "INSERT INTO dialogs(launch,address,created_ms,bot,helper,kind,signature,body,opened_ms,deadline_ms)
                 VALUES(?1,'t9',43,?2,?3,'question','s','{}',?4,?5)",
                params![launch, bot, helper, opened, deadline],
            )
            .unwrap();
        };
        open("newer", &jarvis, None, 6_000, None);
        open("helper", &infra, Some("sub"), 1_000, None);
        open("over", &infra, None, 1_000, Some(2_000));
        assert_eq!(listed(), first);

        // The older one closes: the other is what the bot stands at now. Then none is left.
        db.execute("DELETE FROM bot_state WHERE key='blocked_window:'||?1", [&held]).unwrap();
        assert_eq!(listed(), json!([{"bot": jarvis, "since_ms": 6_000, "terminal": {"address": "t9", "created_ms": 43}}]));
        db.execute("UPDATE dialogs SET state='closed' WHERE launch='newer'", []).unwrap();
        assert_eq!(listed(), json!([]));
    }

    #[test]
    fn compact_bots_history_returns_delta_notices_and_bot_scoped_cards_only() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let db = history.db().unwrap();
        let jarvis = testing::id_of("Jarvis");
        let infra = testing::id_of("Infra");
        let now = crate::history::now();

        db.execute(
            "INSERT INTO bot_history (id, bot, kind, text, at_ms) VALUES (10, ?1, 'notice', 'Old notice', ?2)",
            params![&jarvis, now - 1000],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_history (id, bot, kind, text, at_ms) VALUES (11, ?1, 'notice', 'New notice', ?2)",
            params![&jarvis, now],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_history (id, bot, kind, text, at_ms) VALUES (12, ?1, 'notice', 'Other bot notice', ?2)",
            params![&infra, now],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES (100, 'c', 't1', 1, 'j', 'reply', 'received', 'q1', ?1),
                    (101, 'c', 't2', 2, 'i', 'reply', 'received', 'q2', ?1)",
            [now],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_cards (bot, launch_key, reply, card, kind, state, posted_ms, created_ms, kept, question, options)
             VALUES (?1, 'lk1', 100, 0, 'choice', 'open', ?3, ?3, 0, 'Ship Jarvis?', 'Yes\nNo'),
                    (?2, 'lk2', 101, 0, 'choice', 'open', ?3, ?3, 0, 'Ship Infra?', 'Yes\nNo')",
            params![&jarvis, &infra, now],
        )
        .unwrap();

        let compact = history_payload(
            &db,
            &HistoryQuery {
                bot: Some(jarvis.clone()),
                kind: None,
                after: Some(10),
                before: None,
                limit: Some(50),
                include_person: None,
                compact: Some("1".into()),
            },
        )
        .unwrap();

        // Delta after=10 returns only id=11 for Jarvis.
        let items = compact["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], 11);
        assert_eq!(compact["more"], false);

        // Fleet-wide fields are omitted in compact mode.
        assert!(compact.get("goals").is_none());
        assert!(compact.get("missions").is_none());
        assert!(compact.get("quota_fallbacks").is_none());
        assert!(compact.get("blocked_windows").is_none());
        assert!(compact.get("bot_revisions").is_none());

        // Cards are scoped strictly to Jarvis.
        let cards = compact["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["bot"], jarvis);
        assert_eq!(cards[0]["question"], "Ship Jarvis?");
    }

    #[test]
    fn directory_excludes_unpromoted_warm_launches_from_latest_session() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Standby"]);
        let db = history.db().unwrap();
        let jarvis = super::super::one(&db, &testing::id_of("Jarvis")).unwrap().unwrap();
        let standby = super::super::one(&db, &testing::id_of("Standby")).unwrap().unwrap();

        // Real prior conversation session for Jarvis.
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms, parent_bot_id)
             VALUES (20, 'lk-real', 'core-a', 't-real', 2000, ?1, 'task', 'sent', 'Hello', 2000, ?2)",
            params![&jarvis.agent_name, &jarvis.id],
        )
        .unwrap();
        // Newer standby warm launch for Jarvis (unpromoted: first_task_ms IS NULL).
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms, parent_bot_id)
             VALUES (40, 'lk-warm', 'core-a', 't-warm', 4000, ?1, 'task', 'sent', '', 4000, ?2)",
            params![&jarvis.agent_name, &jarvis.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO warm_launches (launch, started_ms, instructions, hints)
             VALUES (40, 4000, '', '[]')",
            [],
        )
        .unwrap();
        // Bot with ONLY an unpromoted warm launch must not report any latest_session.
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms, parent_bot_id)
             VALUES (50, 'lk-standby', 'core-a', 't-standby', 5000, ?1, 'task', 'sent', '', 5000, ?2)",
            params![&standby.agent_name, &standby.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO warm_launches (launch, started_ms, instructions, hints)
             VALUES (50, 5000, '', '[]')",
            [],
        )
        .unwrap();

        let dir = directory(&db).unwrap();
        let bots = dir["bots"].as_array().unwrap();
        let j_view = bots.iter().find(|b| b["id"] == jarvis.id).unwrap();
        assert_eq!(
            j_view["latest_session"],
            json!({"core": "core-a", "address": "t-real", "created_ms": 2000})
        );
        let s_view = bots.iter().find(|b| b["id"] == standby.id).unwrap();
        assert!(s_view.get("latest_session").is_none());

        // Once the warm launch receives its first task (promoted), it becomes latest_session.
        db.execute("UPDATE warm_launches SET first_task_ms = 4500 WHERE launch = 40", [])
            .unwrap();
        let dir_after = directory(&db).unwrap();
        let bots_after = dir_after["bots"].as_array().unwrap();
        let j_after = bots_after.iter().find(|b| b["id"] == jarvis.id).unwrap();
        assert_eq!(
            j_after["latest_session"],
            json!({"core": "core-a", "address": "t-warm", "created_ms": 4000})
        );
    }

    #[test]
    fn empty_bot_with_compact_returns_full_fleet_payload() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let db = history.db().unwrap();
        let jarvis = testing::id_of("Jarvis");
        let infra = testing::id_of("Infra");
        let now = crate::history::now();

        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES (100, 'c', 't1', 1, 'j', 'reply', 'received', 'q1', ?1),
                    (101, 'c', 't2', 2, 'i', 'reply', 'received', 'q2', ?1)",
            [now],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_cards (bot, launch_key, reply, card, kind, state, posted_ms, created_ms, kept, question, options)
             VALUES (?1, 'lk1', 100, 0, 'choice', 'open', ?3, ?3, 0, 'Ship Jarvis?', 'Yes\nNo'),
                    (?2, 'lk2', 101, 0, 'choice', 'open', ?3, ?3, 0, 'Ship Infra?', 'Yes\nNo')",
            params![&jarvis, &infra, now],
        )
        .unwrap();

        let full = history_payload(
            &db,
            &HistoryQuery {
                bot: Some(String::new()),
                kind: None,
                after: None,
                before: None,
                limit: Some(50),
                include_person: None,
                compact: Some("1".into()),
            },
        )
        .unwrap();

        // Empty `?bot=&compact=1` must NOT enter compact mode: fleet-wide fields and all cards are returned.
        assert!(full.get("goals").is_some());
        assert!(full.get("missions").is_some());
        assert!(full.get("sleeping_bots").is_some());
        assert!(full.get("quota_fallbacks").is_some());
        assert!(full.get("bot_revisions").is_some());
        let cards = full["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 2);
    }

    #[tokio::test]
    async fn bots_events_emits_approvals_and_cards_in_snapshot_and_on_change() {
        use futures_util::StreamExt;
        use tokio::time::timeout;

        let (scratch, history) = testing::journal(&["Jarvis"]);
        let jarvis = testing::id_of("Jarvis");
        let now = crate::history::now();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (200, 'c', 't1', 1, 'j', 'reply', 'received', 'q1', ?1)",
                [now],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_cards (bot, launch_key, reply, card, kind, state, posted_ms, created_ms, kept, question, options)
                 VALUES (?1, 'lk1', 200, 0, 'choice', 'open', ?2, ?2, 0, 'Ship Jarvis?', 'Yes\nNo')",
                params![&jarvis, now],
            )
            .unwrap();
        }
        let workspace = crate::steer_turn_tests::test_workspace(
            scratch.path().join("core.sock"),
            history.clone(),
        );
        let _hold_initial = workspace
            .approvals
            .push_test_pending(501, "jarvis-1", "Bash", r#"{"command":"ls"}"#);

        let mut stream = events(State(workspace.clone()), Query(Resume { after: None }))
            .await
            .into_body()
            .into_data_stream();

        let first = timeout(Duration::from_secs(3), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let snapshot_text = String::from_utf8_lossy(&first);
        assert!(snapshot_text.contains("event: snapshot"), "{snapshot_text}");
        let data_line = snapshot_text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        let snapshot: Value = serde_json::from_str(data_line).unwrap();
        assert_eq!(snapshot["approvals"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["approvals"][0]["id"], 501);
        assert_eq!(snapshot["cards"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["cards"][0]["question"], "Ship Jarvis?");

        // Mutate both approvals (insert a lower ID to verify deterministic sort order) and cards,
        // then verify incremental events are emitted.
        let _hold_second = workspace
            .approvals
            .push_test_pending(500, "jarvis-1", "Write", r#"{"path":"README.md"}"#);
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE bot_cards SET state='answered', closed_ms=?1 WHERE reply=200",
                [now + 100],
            )
            .unwrap();
        }

        let mut saw_approvals = false;
        let mut saw_cards = false;
        for _ in 0..8 {
            if saw_approvals && saw_cards {
                break;
            }
            let chunk = timeout(Duration::from_secs(4), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let text = String::from_utf8_lossy(&chunk);
            if text.contains("event: approvals") {
                let payload = text
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap();
                let parsed: Value = serde_json::from_str(payload).unwrap();
                let ids: Vec<i64> = parsed["approvals"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| item["id"].as_i64().unwrap())
                    .collect();
                assert_eq!(ids, vec![500, 501]);
                saw_approvals = true;
            }
            if text.contains("event: cards") {
                let payload = text
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap();
                let parsed: Value = serde_json::from_str(payload).unwrap();
                assert_eq!(parsed["cards"][0]["state"], "answered");
                saw_cards = true;
            }
        }
        assert!(saw_approvals, "expected incremental approvals SSE event");
        assert!(saw_cards, "expected incremental cards SSE event");
        workspace.approvals.clear_test_pending(500);
        workspace.approvals.clear_test_pending(501);
    }

    #[test]
    fn mobile_bot_message_reply_and_artifact_sync_into_bot_history_without_duplicates() {
        let (scratch, history) = testing::journal(&["Jarvis"]);
        let key = testing::session(&history, "Jarvis", "t7");
        let jarvis = testing::bot(&history, "Jarvis");

        // Mobile sends a prompt via POST /api/bots/{id}/messages.
        let msg: crate::Message = serde_json::from_value(json!({
            "text": "Generate the weekly report",
            "client_message_id": "ios-mobile-msg-1"
        }))
        .unwrap();
        let task_id = crate::bot_messages::admit(&history, &jarvis.id, msg, &[]).unwrap();

        // Bind task to the live session and publish an artifact + reply.
        let (artifact_id, reply_id): (i64, i64) = {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE journal SET core_id='core', address='t7', created_ms=42, state='sent' WHERE id=?1",
                [task_id],
            )
            .unwrap();
            db.execute(
                "UPDATE person_pending SET state='delivered', address='t7', created_ms=42 WHERE task=?1",
                [task_id],
            )
            .unwrap();
            let artifact_id: i64 = db
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     SELECT launch_key, core_id, address, created_ms, agent, 'artifact', 'saved', '', 'weekly-report.pdf', 5000
                     FROM journal WHERE launch_key=?1 RETURNING id",
                    [&key],
                    |r| r.get(0),
                )
                .unwrap();
            crate::history::publish_reply_on(&db, &key, "Agent", "Here is the weekly report.", None)
                .unwrap();
            let reply_id: i64 = db
                .query_row(
                    "SELECT max(id) FROM journal WHERE reply_for=?1 AND kind='reply'",
                    [&key],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "UPDATE journal SET reply_to_id=?1 WHERE id=?2",
                params![task_id, reply_id],
            )
            .unwrap();
            (artifact_id, reply_id)
        };

        let workspace = crate::steer_turn_tests::test_workspace(
            scratch.path().join("core.sock"),
            history.clone(),
        );
        // Repeated read_replies ticks must mirror the reply exactly once (strict dedup).
        desk::read_replies(&workspace).unwrap();
        desk::read_replies(&workspace).unwrap();
        {
            let db = history.db().unwrap();
            // Even resetting cursors and re-running read_replies must never duplicate the reply.
            db.execute(
                "DELETE FROM bot_state WHERE key IN ('reply_cursor', 'direct_followup_cursor')",
                [],
            )
            .unwrap();
        }
        desk::read_replies(&workspace).unwrap();

        let db = history.reader().unwrap();
        let payload = history_payload(
            &db,
            &HistoryQuery {
                bot: None,
                kind: None,
                after: Some(0),
                before: None,
                limit: Some(50),
                include_person: Some("1".into()),
                compact: None,
            },
        )
        .unwrap();
        let items = payload["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "expected 1 person prompt + 1 mirrored reply, got {items:?}");
        assert_eq!(items[0]["kind"], "person");
        assert_eq!(items[0]["journal"], task_id);
        assert_eq!(items[0]["client_message_id"], "ios-mobile-msg-1");
        assert_eq!(items[0]["text"], "Generate the weekly report");

        assert_eq!(items[1]["kind"], "said");
        assert_eq!(items[1]["code"], rules::PERSON_REPLY_CODE);
        assert_eq!(items[1]["journal"], reply_id);
        assert_eq!(items[1]["reply_to_id"], task_id);
        assert_eq!(items[1]["text"], "Here is the weekly report.");
        let pubs = items[1]["publications"].as_array().unwrap();
        assert_eq!(pubs.len(), 1);
        assert_eq!(pubs[0]["id"], artifact_id);
        assert_eq!(pubs[0]["kind"], "file");
        assert_eq!(pubs[0]["title"], "weekly-report.pdf");
        assert_eq!(payload["max_id"], items[1]["id"]);
    }

    #[test]
    fn renamed_bot_with_diverged_agent_name_resolves_via_noted_launch_in_replies_and_journal() {
        let (scratch, history) = testing::journal(&["RunStage"]);
        let bot_id = testing::id_of("RunStage");
        let launch_key = "af7ae9c4112233445566778899aabbcc";

        // Simulate live RunStage divergence: bots.agent_name is 'runstage-custom', while journal rows
        // and the live terminal still run under 'deapi-studio-legacy', linked via bots.noted_launch.
        let (task_id, artifact_id, reply_id): (i64, i64, i64) = {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE bots SET agent_name='runstage-custom', noted_launch=?2 WHERE id=?1",
                params![&bot_id, launch_key],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal (launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (?1, 'core-1', 't7r2', 9000, 'deapi-studio-legacy', 'task', 'sent', 'Boot session', 9000)",
                [launch_key],
            )
            .unwrap();
            drop(db);

            let msg: crate::Message = serde_json::from_value(json!({
                "text": "Render the preview clip",
                "client_message_id": "ios-runstage-1"
            }))
            .unwrap();
            let task_id = crate::bot_messages::admit(&history, &bot_id, msg, &[]).unwrap();

            let db = history.db().unwrap();
            db.execute(
                "UPDATE journal SET core_id='core-1', address='t7r2', created_ms=9000, agent='deapi-studio-legacy', state='sent' WHERE id=?1",
                [task_id],
            )
            .unwrap();
            db.execute(
                "UPDATE person_pending SET state='delivered', core_id='core-1', address='t7r2', created_ms=9000 WHERE task=?1",
                [task_id],
            )
            .unwrap();
            let artifact_id: i64 = db
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     VALUES (?1, 'core-1', 't7r2', 9000, 'deapi-studio-legacy', 'artifact', 'saved', '', 'preview.mp4', 9100)
                     RETURNING id",
                    [launch_key],
                    |r| r.get(0),
                )
                .unwrap();
            crate::history::publish_reply_on(&db, launch_key, "Agent", "Preview clip rendered.", None)
                .unwrap();
            let reply_id: i64 = db
                .query_row(
                    "SELECT max(id) FROM journal WHERE reply_for=?1 AND kind='reply'",
                    [launch_key],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "UPDATE journal SET reply_to_id=?1 WHERE id=?2",
                params![task_id, reply_id],
            )
            .unwrap();
            (task_id, artifact_id, reply_id)
        };

        // 1. of_launch resolves the renamed bot via noted_launch despite diverged agent_name.
        {
            let db = history.reader().unwrap();
            let who = super::super::of_launch(&db, launch_key).unwrap();
            assert!(matches!(who, super::super::Who::Bot(ref b) if b.id == bot_id), "got {who:?}");
        }

        // 2. read_replies mirrors the reply + artifact into bot_history under RunStage's bot_id.
        let workspace = crate::steer_turn_tests::test_workspace(
            scratch.path().join("core.sock"),
            history.clone(),
        );
        desk::read_replies(&workspace).unwrap();

        let db = history.reader().unwrap();
        let hist = history_payload(
            &db,
            &HistoryQuery {
                bot: Some(bot_id.clone()),
                kind: None,
                after: Some(0),
                before: None,
                limit: Some(50),
                include_person: Some("1".into()),
                compact: None,
            },
        )
        .unwrap();
        let h_items = hist["items"].as_array().unwrap();
        assert_eq!(h_items.len(), 2, "got {h_items:?}");
        assert_eq!(h_items[1]["kind"], "said");
        assert_eq!(h_items[1]["journal"], reply_id);
        assert_eq!(h_items[1]["publications"][0]["id"], artifact_id);

        // 3. GET /api/bots directory reports latest_session for the renamed bot.
        let dir = directory(&db).unwrap();
        let rs = dir["bots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == bot_id)
            .unwrap();
        assert_eq!(
            rs["latest_session"],
            json!({"core": "core-1", "address": "t7r2", "created_ms": 9000})
        );

        // 4. GET /api/bots/{id}/journal returns the authoritative session tail with prompt, artifact, and reply.
        let journal_page = bot_journal_payload(&db, &bot_id, None, None, 60, false)
            .unwrap()
            .unwrap();
        assert_eq!(
            journal_page["session"],
            json!({"core": "core-1", "address": "t7r2", "created_ms": 9000})
        );
        let j_items = journal_page["items"].as_array().unwrap();
        assert!(j_items.iter().any(|i| i["id"] == task_id && i["kind"] == "task" && i["is_user_message"] == true));
        assert!(j_items.iter().any(|i| i["id"] == artifact_id && i["kind"] == "artifact" && i["detail"] == "preview.mp4"));
        assert!(j_items.iter().any(|i| i["id"] == reply_id && i["kind"] == "reply" && i["reply_to_id"] == task_id));
    }

    #[test]
    fn page_publication_attached_to_mirrored_person_reply() {
        let (scratch, history) = testing::journal(&["Ada"]);
        let key = testing::session(&history, "Ada", "t8");
        let ada = testing::bot(&history, "Ada");

        let msg: crate::Message = serde_json::from_value(json!({
            "text": "Publish the Q4 roadmap page",
            "client_message_id": "ios-page-1"
        }))
        .unwrap();
        let task_id = crate::bot_messages::admit(&history, &ada.id, msg, &[]).unwrap();

        let (page_id, page_journal_id, reply_id): (i64, i64, i64) = {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE journal SET core_id='core', address='t8', created_ms=42, state='sent' WHERE id=?1",
                [task_id],
            )
            .unwrap();
            db.execute(
                "UPDATE person_pending SET state='delivered', address='t8', created_ms=42 WHERE task=?1",
                [task_id],
            )
            .unwrap();
            let page_id: i64 = db
                .query_row(
                    "INSERT INTO workspace_pages (owner_launch, title, markdown, revision, updated_ms)
                     VALUES (?1, 'Q4 Roadmap', '# Q4 Plan', 3, 12100) RETURNING id",
                    [&key],
                    |r| r.get(0),
                )
                .unwrap();
            // Matches `pages.rs` publish-page insertion (`kind = 'artifact'` with `page_id IS NOT NULL`).
            let page_journal_id: i64 = db
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms, page_id)
                     SELECT launch_key, core_id, address, created_ms, agent, 'artifact', 'saved', '', 'Q4 Roadmap', 12100, ?2
                     FROM journal WHERE launch_key=?1 RETURNING id",
                    params![&key, page_id],
                    |r| r.get(0),
                )
                .unwrap();
            crate::history::publish_reply_on(&db, &key, "Agent", "Published the Q4 roadmap.", None)
                .unwrap();
            let reply_id: i64 = db
                .query_row(
                    "SELECT max(id) FROM journal WHERE reply_for=?1 AND kind='reply'",
                    [&key],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "UPDATE journal SET reply_to_id=?1 WHERE id=?2",
                params![task_id, reply_id],
            )
            .unwrap();
            (page_id, page_journal_id, reply_id)
        };

        let workspace = crate::steer_turn_tests::test_workspace(
            scratch.path().join("core.sock"),
            history.clone(),
        );
        desk::read_replies(&workspace).unwrap();

        let db = history.reader().unwrap();
        let hist = history_payload(
            &db,
            &HistoryQuery {
                bot: Some(ada.id),
                kind: None,
                after: Some(0),
                before: None,
                limit: Some(50),
                include_person: Some("1".into()),
                compact: None,
            },
        )
        .unwrap();
        let items = hist["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "got {items:?}");
        assert_eq!(items[1]["kind"], "said");
        assert_eq!(items[1]["journal"], reply_id);
        let pubs = items[1]["publications"].as_array().unwrap();
        assert_eq!(pubs.len(), 1);
        assert_eq!(pubs[0]["id"], page_journal_id);
        assert_eq!(pubs[0]["kind"], "page");
        assert_eq!(pubs[0]["title"], "Q4 Roadmap");
        assert_eq!(pubs[0]["page_id"], page_id);
        assert_eq!(pubs[0]["revision"], 3);
    }

    #[test]
    fn synthetic_and_draft_replies_are_not_mirrored_as_person_reply() {
        let (scratch, history) = testing::journal(&["Ada"]);
        let key = testing::session(&history, "Ada", "t9");
        let ada = testing::bot(&history, "Ada");

        let details = [
            "fast_desk",
            "quota_choice",
            "whatsapp_draft",
            "telegram_draft",
            "line_draft",
            "wechat_draft",
            "messenger_draft",
            "github_draft",
        ];
        for (idx, detail) in details.iter().enumerate() {
            let msg: crate::Message = serde_json::from_value(json!({
                "text": format!("Prompt {idx} for {detail}"),
                "client_message_id": format!("ios-draft-{idx}")
            }))
            .unwrap();
            let task_id = crate::bot_messages::admit(&history, &ada.id, msg, &[]).unwrap();

            let db = history.db().unwrap();
            db.execute(
                "UPDATE journal SET core_id='core', address='t9', created_ms=42, state='sent' WHERE id=?1",
                [task_id],
            )
            .unwrap();
            db.execute(
                "UPDATE person_pending SET state='delivered', address='t9', created_ms=42 WHERE task=?1",
                [task_id],
            )
            .unwrap();
            let synth_id: i64 = db
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms, reply_to_id)
                     SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', ?2, ?3, 13100, ?4
                     FROM journal WHERE launch_key=?1 RETURNING id",
                    params![&key, format!("Synthetic {detail}"), detail, task_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(synth_id > 0);
        }

        let workspace = crate::steer_turn_tests::test_workspace(
            scratch.path().join("core.sock"),
            history.clone(),
        );
        desk::read_replies(&workspace).unwrap();

        {
            let db = history.reader().unwrap();
            let hist_before = history_payload(
                &db,
                &HistoryQuery {
                    bot: Some(ada.id.clone()),
                    kind: None,
                    after: Some(0),
                    before: None,
                    limit: Some(50),
                    include_person: Some("1".into()),
                    compact: None,
                },
            )
            .unwrap();
            let before_items = hist_before["items"].as_array().unwrap();
            assert_eq!(
                before_items.len(),
                details.len(),
                "synthetic/draft replies must not mirror as person_reply: {before_items:?}"
            );
            assert!(
                before_items.iter().all(|item| item["kind"] == "person"),
                "expected only person messages before genuine reply: {before_items:?}"
            );
        }

        // Now admit a fresh task and publish a genuine agent reply: it MUST mirror as person_reply.
        let real_msg: crate::Message = serde_json::from_value(json!({
            "text": "Confirm ready to send",
            "client_message_id": "ios-draft-real"
        }))
        .unwrap();
        let real_task_id = crate::bot_messages::admit(&history, &ada.id, real_msg, &[]).unwrap();
        let real_reply_id: i64 = {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE journal SET core_id='core', address='t9', created_ms=42, state='sent' WHERE id=?1",
                [real_task_id],
            )
            .unwrap();
            db.execute(
                "UPDATE person_pending SET state='delivered', address='t9', created_ms=42 WHERE task=?1",
                [real_task_id],
            )
            .unwrap();
            crate::history::publish_reply_on(&db, &key, "Agent", "Draft ready for review.", None)
                .unwrap();
            let real_id: i64 = db
                .query_row(
                    "SELECT max(id) FROM journal WHERE reply_for=?1 AND kind='reply'",
                    [&key],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "UPDATE journal SET reply_to_id=?1 WHERE id=?2",
                params![real_task_id, real_id],
            )
            .unwrap();
            real_id
        };

        desk::read_replies(&workspace).unwrap();

        let db = history.reader().unwrap();
        let hist_after = history_payload(
            &db,
            &HistoryQuery {
                bot: Some(ada.id),
                kind: None,
                after: Some(0),
                before: None,
                limit: Some(50),
                include_person: Some("1".into()),
                compact: None,
            },
        )
        .unwrap();
        let after_items = hist_after["items"].as_array().unwrap();
        let said: Vec<_> = after_items
            .iter()
            .filter(|item| item["kind"] == "said")
            .collect();
        assert_eq!(said.len(), 1, "got {said:?}");
        assert_eq!(said[0]["code"], "person_reply");
        assert_eq!(said[0]["journal"], real_reply_id);
        assert_eq!(said[0]["text"], "Draft ready for review.");
    }

    #[test]
    fn parent_bot_agents_query_uses_covering_index_and_caches_per_data_version() {
        let (_scratch, history) = testing::journal(&["Alpha", "Beta"]);
        let alpha = testing::id_of("Alpha");
        let beta = testing::id_of("Beta");
        {
            let db = history.db().unwrap();
            let plan: Vec<String> = db
                .prepare(&format!("EXPLAIN QUERY PLAN {PARENT_BOT_AGENTS_SQL}"))
                .unwrap()
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                plan.iter()
                    .any(|step| step.contains("USING COVERING INDEX journal_parent_bot_agent")),
                "expected covering index journal_parent_bot_agent, got {plan:?}"
            );

            // Non-helper launch bound to Alpha via parent_bot_id.
            db.execute(
                "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,parent_bot_id)
                 VALUES ('alpha-old','core','t1',10,'legacy-alpha','task','sent','hi',1000,?1)",
                [&alpha],
            )
            .unwrap();
            // Pure-helper launch sharing Alpha's suffix (must be excluded).
            let alpha_agent = super::super::one(&db, &alpha).unwrap().unwrap().agent_name;
            let suffix = super::super::suffix(&alpha_agent);
            let helper_agent = format!("helper-{suffix}");
            let helper_id: i64 = db
                .query_row(
                    "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,parent_bot_id)
                     VALUES ('alpha-helper','core','t2',20,?1,'task','sent','work',2000,?2) RETURNING id",
                    params![&helper_agent, &alpha],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
                 VALUES (?1,'alpha-old','helper','easy','codex','gpt-5')",
                [helper_id],
            )
            .unwrap();
            // Mixed agent (both a helper launch and a non-helper launch) sharing Beta's suffix (must be kept for Beta).
            let beta_agent = super::super::one(&db, &beta).unwrap().unwrap().agent_name;
            let beta_suffix = super::super::suffix(&beta_agent);
            let mixed_agent = format!("mixed-{beta_suffix}");
            let mixed_helper_id: i64 = db
                .query_row(
                    "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
                     VALUES ('beta-helper','core','t3',30,?1,'task','sent','h',3000) RETURNING id",
                    [&mixed_agent],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
                 VALUES (?1,'alpha-old','mixed','easy','codex','gpt-5')",
                [mixed_helper_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES ('beta-real','core','t4',40,?1,'task','sent','real',4000)",
                [&mixed_agent],
            )
            .unwrap();
        }

        let sig1 = history.signature().unwrap();
        let db = history.reader().unwrap();
        let bots = super::super::all(&db).unwrap();
        let cached1 = agents_by_bot_cached(&db, &bots, history.bots_cache(), sig1).unwrap();
        assert!(cached1[&alpha].contains(&"legacy-alpha".to_owned()));
        assert!(!cached1[&alpha].iter().any(|a| a.starts_with("helper-")));
        assert!(cached1[&beta].iter().any(|a| a.starts_with("mixed-")));
        let cached1_again = agents_by_bot_cached(&db, &bots, history.bots_cache(), sig1).unwrap();
        assert!(Arc::ptr_eq(&cached1, &cached1_again), "same data_version must reuse Arc");
        drop(db);

        // Mutating the DB advances PRAGMA data_version and invalidates the cache.
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,parent_bot_id)
                 VALUES ('alpha-new','core','t5',50,'renamed-alpha','task','sent','hi2',5000,?1)",
                [&alpha],
            )
            .unwrap();
        }
        let sig2 = history.signature().unwrap();
        assert_ne!(sig1, sig2);
        let db = history.reader().unwrap();
        let cached2 = agents_by_bot_cached(&db, &bots, history.bots_cache(), sig2).unwrap();
        assert!(!Arc::ptr_eq(&cached1, &cached2));
        assert!(cached2[&alpha].contains(&"renamed-alpha".to_owned()));
    }

    #[tokio::test]
    async fn bots_events_shares_cached_snapshot_and_invalidates_on_db_and_approval_change() {
        use futures_util::StreamExt;
        use std::sync::atomic::Ordering;
        use tokio::time::timeout;

        let (scratch, history) = testing::journal(&["Jarvis"]);
        let jarvis = testing::id_of("Jarvis");
        let workspace = crate::steer_turn_tests::test_workspace(
            scratch.path().join("core.sock"),
            history.clone(),
        );

        let mut s1 = events(State(workspace.clone()), Query(Resume { after: None }))
            .await
            .into_body()
            .into_data_stream();
        let mut s2 = events(State(workspace.clone()), Query(Resume { after: None }))
            .await
            .into_body()
            .into_data_stream();

        for stream in [&mut s1, &mut s2] {
            let first = timeout(Duration::from_secs(3), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let text = String::from_utf8_lossy(&first);
            assert!(text.contains("event: snapshot"), "{text}");
            let data = text.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
            let parsed: Value = serde_json::from_str(data).unwrap();
            assert!(parsed["bots"].is_array());
            assert!(parsed["approvals"].is_array());
        }
        assert_eq!(
            history.bots_cache().fleet_recomputes.load(Ordering::Relaxed),
            1,
            "two SSE clients on the same data_version must share a single fleet snapshot recompute"
        );

        // Approval-only change wakes both streams immediately without recomputing the SQLite fleet snapshot.
        let _hold = workspace
            .approvals
            .push_test_pending(777, "jarvis-1", "Bash", r#"{"command":"pwd"}"#);
        for stream in [&mut s1, &mut s2] {
            let chunk = timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let text = String::from_utf8_lossy(&chunk);
            assert!(text.contains("event: approvals"), "{text}");
            assert!(text.contains("777"), "{text}");
        }
        assert_eq!(
            history.bots_cache().fleet_recomputes.load(Ordering::Relaxed),
            1,
            "approval-only change must not recompute SQLite fleet snapshot"
        );

        // DB change invalidates cache once across both streams and pushes fresh data immediately.
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO bot_history (bot,kind,text,at_ms,unread,notify) VALUES (?1,'notice','Fresh update',9999,1,1)",
                [&jarvis],
            )
            .unwrap();
        }
        for stream in [&mut s1, &mut s2] {
            let mut saw_bots = false;
            for _ in 0..4 {
                let chunk = timeout(Duration::from_secs(3), stream.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let text = String::from_utf8_lossy(&chunk);
                if text.contains("event: bots") {
                    assert!(text.contains("Fresh update"), "{text}");
                    saw_bots = true;
                    break;
                }
            }
            assert!(saw_bots, "expected updated bots event after DB write");
        }
        assert_eq!(
            history.bots_cache().fleet_recomputes.load(Ordering::Relaxed),
            2,
            "both SSE clients must share the single post-invalidation fleet snapshot recompute"
        );
        workspace.approvals.clear_test_pending(777);
    }

    #[tokio::test]
    async fn fleet_board_read_api_auth_filters_history_and_read_only() {
        let (scratch, history) = testing::journal(&["Main", "Comms", "Alpha"]);
        let comms = testing::bot(&history, "Comms");
        let alpha = testing::bot(&history, "Alpha");
        let set = Settings::default();
        let t0 = 1_798_000_000_000i64;

        let post_req = |sender: &str, channel: &str, summary: &str| super::super::board::PostRequest {
            channel: channel.into(),
            account: "ops@example.test".into(),
            message_ref: format!("ref-{sender}"),
            thread_id: format!("thr-{sender}"),
            sender: sender.into(),
            subject: format!("Subject {sender}"),
            summary: summary.into(),
            link: format!("gmail://ref-{sender}"),
            urgency: "normal".into(),
            suggested_bots: vec!["Alpha".into()],
            private: false,
        };

        let open_id = testing::at(&history, t0, &set, |ctx| {
            super::super::board::post_entry(ctx, &comms, &post_req("OpenVendor", "email", "Open item"))
        })
        .unwrap()
        .0
        .id;
        let claimed_id = testing::at(&history, t0 + 1_000, &set, |ctx| {
            super::super::board::post_entry(ctx, &comms, &post_req("ClaimedVendor", "whatsapp", "Claimed item"))
        })
        .unwrap()
        .0
        .id;
        testing::at(&history, t0 + 2_000, &set, |ctx| {
            super::super::board::claim_entry(ctx, &alpha, claimed_id)
        })
        .unwrap();
        let closed_id = testing::at(&history, t0 + 3_000, &set, |ctx| {
            super::super::board::post_entry(ctx, &comms, &post_req("ClosedVendor", "email", "Closed item"))
        })
        .unwrap()
        .0
        .id;
        testing::at(&history, t0 + 4_000, &set, |ctx| {
            super::super::board::claim_entry(ctx, &alpha, closed_id)
        })
        .unwrap();
        testing::at(&history, t0 + 5_000, &set, |ctx| {
            super::super::board::close_entry(ctx, &alpha, closed_id, Some("Done"), None)
        })
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "b".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history: history.clone(),
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let origin = base.clone();

        // Unauthenticated requests are rejected with 401 (same auth as other fleet endpoints).
        let unauth_list = client.get(format!("{base}/api/fleet/board")).send().await.unwrap();
        assert_eq!(unauth_list.status(), StatusCode::UNAUTHORIZED);
        let unauth_one = client
            .get(format!("{base}/api/fleet/board/{open_id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth_one.status(), StatusCode::UNAUTHORIZED);

        // Authenticated list returns open first, then claimed, then closed, plus counts.
        let list_resp = client
            .get(format!("{base}/api/fleet/board"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_json: Value = serde_json::from_slice(&list_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(list_json["counts"], json!({"open": 1, "claimed": 1, "closed": 1}));
        let entries = list_json["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["id"], open_id);
        assert_eq!(entries[1]["id"], claimed_id);
        assert_eq!(entries[2]["id"], closed_id);

        // State filter works; invalid state returns 422.
        let open_only = client
            .get(format!("{base}/api/fleet/board?state=open"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(open_only.status(), StatusCode::OK);
        let open_json: Value = serde_json::from_slice(&open_only.bytes().await.unwrap()).unwrap();
        assert_eq!(open_json["entries"].as_array().unwrap().len(), 1);
        assert_eq!(open_json["entries"][0]["id"], open_id);

        let bad_state = client
            .get(format!("{base}/api/fleet/board?state=bogus"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_state.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Single entry includes full history; missing id returns 404.
        let one_resp = client
            .get(format!("{base}/api/fleet/board/{closed_id}"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(one_resp.status(), StatusCode::OK);
        let one_json: Value = serde_json::from_slice(&one_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(one_json["entry"]["id"], closed_id);
        assert_eq!(one_json["entry"]["state"], "closed");
        let actions: Vec<&str> = one_json["history"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["action"].as_str().unwrap())
            .collect();
        assert_eq!(actions, vec!["posted", "claimed", "closed"]);

        let missing = client
            .get(format!("{base}/api/fleet/board/99999"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // People cannot write via the HTTP API in this release (405 Method Not Allowed).
        let write_list = client
            .post(format!("{base}/api/fleet/board"))
            .bearer_auth(&token)
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(write_list.status(), StatusCode::METHOD_NOT_ALLOWED);
        let write_one = client
            .patch(format!("{base}/api/fleet/board/{open_id}"))
            .bearer_auth(&token)
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(write_one.status(), StatusCode::METHOD_NOT_ALLOWED);

        server.abort();
    }
}
