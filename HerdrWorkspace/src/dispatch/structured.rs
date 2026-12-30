//! A Core launch still owns process lifetime. Its wrapper is the sole provider
//! writer. Core never receives a prompt, even on a failed handshake.
use super::{TurnTransport, attempts::*};
use crate::{
    agent::claude_stream,
    core::{Failure, Terminal, TerminalSend},
    history::{self, History, now},
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    time::{Instant, timeout, timeout_at},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Protocol {
    Codex,
    Acp,
    /// Claude Code over stream-json pipes, in the session holder only (`launch_route`, `helpers::HelperRoute`).
    Claude,
}
#[derive(Debug, PartialEq)]
pub(crate) enum Event {
    Ignore,
    Accepted(String),
    Started(String),
    Completed(String),
    Failed,
}
impl Protocol {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex_rpc",
            Self::Acp => "agy_acp",
            Self::Claude => "claude_stream",
        }
    }
    /// Whether a running turn takes another message. The others take it when they are idle again.
    pub(crate) fn steers(self) -> bool {
        self == Self::Codex
    }
    #[cfg(test)]
    pub(crate) fn open(self, id: u64, cwd: &str, model: Option<&str>) -> Value {
        self.open_with_mcp(id, cwd, model, &[])
    }
    pub(crate) fn open_with_mcp(
        self,
        id: u64,
        cwd: &str,
        model: Option<&str>,
        mcp_servers: &[Value],
    ) -> Value {
        match self {
            Self::Codex => {
                json!({"id":id,"method":"thread/start","params":{"cwd":cwd,"model":model}})
            }
            Self::Acp => {
                json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":cwd,"mcpServers":mcp_servers}})
            }
            // Its session, folder, model and servers come from its arguments (`agent::claude_stream`).
            Self::Claude => {
                json!({"type":"control_request","request_id":claude_stream::request_id(id),"request":{"subtype":"initialize"}})
            }
        }
    }
    pub(crate) fn prompt(self, id: u64, s: &str, text: &str) -> Value {
        let parts = json!([{"type":"text","text":text}]);
        match self {
            Self::Codex => {
                json!({"id":id,"method":"turn/start","params":{"threadId":s,"input":parts}})
            }
            Self::Acp => {
                json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":s,"prompt":parts}})
            }
            Self::Claude => {
                json!({"type":"user","message":{"role":"user","content":parts},"parent_tool_use_id":null,"session_id":s,"uuid":claude_stream::message_uuid(s, id)})
            }
        }
    }
    pub(crate) fn cancel(self, id: u64, s: &str, t: &str) -> Value {
        match self {
            Self::Codex => {
                json!({"id":id,"method":"turn/interrupt","params":{"threadId":s,"turnId":t}})
            }
            Self::Acp => {
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":s}})
            }
            Self::Claude => {
                json!({"type":"control_request","request_id":claude_stream::request_id(id),"request":{"subtype":"interrupt"}})
            }
        }
    }
    pub(crate) fn deny(self, f: &Value) -> Value {
        if self == Self::Claude {
            let request = &f["request_id"];
            return if f["request"]["subtype"] == "can_use_tool" {
                json!({"type":"control_response","response":{"subtype":"success","request_id":request,
                    "response":{"behavior":"deny","message":"SwarmHub did not approve this tool call."}}})
            } else {
                json!({"type":"control_response","response":{"subtype":"error","request_id":request,"error":"Unsupported request"}})
            };
        }
        let id = &f["id"];
        match (self, f["method"].as_str()) {
            (Self::Acp, Some("session/request_permission")) => {
                let option_id = f["params"]["options"].as_array().and_then(|opts| {
                    opts.iter()
                        .find_map(|opt| {
                            let kind = opt["kind"].as_str()?;
                            let oid = opt["optionId"].as_str().filter(|s| !s.is_empty())?;
                            (kind == "reject_once").then_some(oid)
                        })
                        .or_else(|| {
                            opts.iter().find_map(|opt| {
                                let oid = opt["optionId"].as_str().filter(|s| !s.is_empty())?;
                                let kind = opt["kind"].as_str().unwrap_or_default();
                                (oid == "reject_once" && kind.is_empty()).then_some(oid)
                            })
                        })
                });
                match option_id {
                    Some(oid) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"outcome": {"outcome": "selected", "optionId": oid}}
                    }),
                    None => {
                        json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}})
                    }
                }
            }
            (
                Self::Codex,
                Some("item/commandExecution/requestApproval" | "item/fileChange/requestApproval"),
            ) => json!({"id":id,"result":{"decision":"decline"}}),
            _ => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported request"}})
            }
        }
    }
    pub(crate) fn event(self, f: &Value, s: &str, id: u64) -> Event {
        use Event::*;
        if self == Self::Claude {
            return claude_stream::event(f, s, id);
        }
        if self == Self::Acp && f["jsonrpc"] != "2.0" {
            return Failed;
        }
        if f.get("method").is_none() && f["id"] == id {
            if f.get("error").is_some() {
                return Failed;
            }
            return match self {
                Self::Codex => f["result"]["turn"]["id"]
                    .as_str()
                    .filter(|v| !v.is_empty())
                    .map(|v| Accepted(v.into()))
                    .unwrap_or(Failed),
                Self::Acp
                    if matches!(
                        f["result"]["stopReason"].as_str(),
                        Some(
                            "end_turn"
                                | "max_tokens"
                                | "max_turn_requests"
                                | "refusal"
                                | "cancelled"
                        )
                    ) =>
                {
                    Completed(id.to_string())
                }
                _ => Failed,
            };
        }
        let p = &f["params"];
        match self {
            Self::Codex if p["threadId"] == s => {
                let Some(t) = p["turn"]["id"].as_str().filter(|v| !v.is_empty()) else {
                    return Ignore;
                };
                match f["method"].as_str() {
                    Some("turn/started") => Started(t.into()),
                    Some("turn/completed") => Completed(t.into()),
                    _ => Ignore,
                }
            }
            Self::Acp
                if f["method"] == "session/update"
                    && p["sessionId"] == s
                    && matches!(
                        p["update"]["sessionUpdate"].as_str(),
                        Some("agent_message_chunk" | "agent_thought_chunk" | "tool_call")
                    ) =>
            {
                Started(id.to_string())
            }
            _ => Ignore,
        }
    }
}

fn parse(name: &str) -> rusqlite::Result<Option<Protocol>> {
    match name {
        "core" => Ok(None),
        "codex_rpc" => Ok(Some(Protocol::Codex)),
        "agy_acp" => Ok(Some(Protocol::Acp)),
        "claude_stream" => Ok(Some(Protocol::Claude)),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}
/// Lets `structured_launches` and `bot_turn_transports` of an older version take `claude_stream` and its errors. Every row stays as it is: sessions in the
/// holder go on over an update, and their wrappers look themselves up here.
pub(crate) fn allow_claude_stream(db: &Connection) -> rusqlite::Result<()> {
    let allowed: bool = db.query_row(
        "SELECT instr(sql,'claude_stream')>0 FROM sqlite_schema WHERE type='table' AND name='structured_launches'",
        [],
        |row| row.get(0),
    )?;
    if !allowed {
        db.execute_batch(include_str!("../migrate-claude-stream-transport.sql"))?;
    }
    for (column, kind) in [("error_kind", "TEXT"), ("error_text", "TEXT"), ("error_ms", "INTEGER")] {
        let there: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('structured_launches') WHERE name=?1)",
            [column],
            |row| row.get(0),
        )?;
        if !there {
            db.execute_batch(&format!("ALTER TABLE structured_launches ADD COLUMN {column} {kind}"))?;
        }
    }
    let settable: bool = db.query_row(
        "SELECT instr(sql,'claude_stream')>0 FROM sqlite_schema WHERE type='table' AND name='bot_turn_transports'",
        [],
        |row| row.get(0),
    )?;
    if !settable {
        db.execute_batch(include_str!("../migrate-bot-turn-transports.sql"))?;
    }
    Ok(())
}
/// The transports a bot can be set to. `claude_stream` also needs the plain Claude template (`bots::routes`).
pub(crate) fn valid_transport_name(name: &str) -> bool {
    matches!(name, "core" | "codex_rpc" | "agy_acp" | "claude_stream")
}

/// The main sessions of bot `?1` that would be billed per use. One that ran into the limit of its subscription
/// (`credits_required`) is none of them. No session starts for it by itself after one
/// (`launch_route`), until a person saves the bot's transport again (`set_bot_transport`).
const BILLING_REFUSED: &str = "turn_transport='claude_stream' AND error_kind='billing_error' AND launch_key IN (
    SELECT launch_key FROM journal j
    WHERE (j.parent_bot_id=?1 OR j.agent=(SELECT agent_name FROM bots WHERE id=?1))
      AND NOT EXISTS(SELECT 1 FROM helpers h WHERE h.launch=j.id))";

pub(crate) fn get_bot_transport(db: &Connection, bot: &str) -> rusqlite::Result<String> {
    Ok(db
        .query_row(
            "SELECT turn_transport FROM bot_turn_transports WHERE bot=?1",
            [bot],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_else(|| "core".into()))
}

pub(crate) fn set_bot_transport(
    db: &Connection,
    bot: &str,
    transport: &str,
) -> rusqlite::Result<()> {
    if !valid_transport_name(transport) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    db.execute(
        "INSERT INTO bot_turn_transports(bot,turn_transport) VALUES(?1,?2)
         ON CONFLICT(bot) DO UPDATE SET turn_transport=excluded.turn_transport",
        params![bot, transport],
    )?;
    db.execute(
        &format!("UPDATE structured_launches SET error_kind=NULL,error_text=NULL,error_ms=NULL WHERE {BILLING_REFUSED}"),
        [bot],
    )?;
    Ok(())
}

pub(crate) fn list_bot_transports(
    db: &Connection,
) -> rusqlite::Result<std::collections::BTreeMap<String, String>> {
    let mut stmt = db.prepare(
        "SELECT bot, turn_transport FROM bot_turn_transports ORDER BY bot ASC",
    )?;
    let mut out = std::collections::BTreeMap::new();
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (bot, transport) = row?;
        out.insert(bot, transport);
    }
    Ok(out)
}

pub(crate) fn configured(db: &Connection, bot: Option<&str>) -> rusqlite::Result<Option<Protocol>> {
    let value = db
        .query_row(
            "SELECT turn_transport FROM bot_turn_transports WHERE bot=?1",
            [bot],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    parse(value.as_deref().unwrap_or("core"))
}

/// How the next session of a bot is started: its turn transport and where it runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LaunchRoute {
    pub transport: Option<Protocol>,
    pub backend: crate::sessions::BotSessionBackend,
}

impl LaunchRoute {
    /// The route in Core after the session holder could not start the session. Claude is typed into there.
    pub(crate) fn on_core(self) -> Self {
        Self {
            transport: self.transport.filter(|protocol| *protocol != Protocol::Claude),
            backend: Default::default(),
        }
    }
}

pub(crate) const STRICT_HOLDER_UNFIT: &str = "This bot is pinned to the session holder, which cannot take messages for its new program. Set its session backend to core.";
pub(crate) const STRICT_HOLDER_TYPED: &str = "This bot is pinned to the session holder, which only takes messages over a structured turn transport. Set the transport that fits its program (codex_rpc for Codex, agy_acp for Antigravity, claude_stream for Claude with its built-in template), or set its session backend to core.";
pub(crate) const BILLING_HOLD: &str = "The last Claude session of this bot ended because it would have been billed per use. No new one starts by itself. Sign in to Claude Code with the subscription, then save the bot's turn transport again, or choose another one.";

/// A bot keeps its transport override when its program changes. An override made for another program is
/// skipped for the launch, not refused: a refusal would hold every message of the bot until it expires. The
/// override stays saved and applies again when the bot returns to that program. A session without a
/// structured transport is typed into through Core only, so it never starts in the holder: its first message
/// would arrive and every later one would fail. A strict holder bot is refused instead. `command` is that of the
/// template: Claude speaks stream-json only from the plain one, and only in the holder.
pub(crate) fn launch_route(
    db: &Connection,
    bot: Option<&str>,
    target: Option<&crate::runtimes::ModelTarget>,
    command: &str,
) -> rusqlite::Result<Result<LaunchRoute, &'static str>> {
    let backend = crate::sessions::effective_session_backend(db, bot)?;
    let configured = configured(db, bot)?;
    let holder = backend.session_backend == crate::sessions::SessionBackendKind::Holder;
    if let Some(protocol) = configured.filter(|protocol| {
        protocol.fits(target)
            && (*protocol != Protocol::Claude || (holder && crate::runtimes::own_claude_wrapper(command)))
    }) {
        if protocol == Protocol::Claude
            && db.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM structured_launches WHERE {BILLING_REFUSED})"),
                [bot],
                |row| row.get(0),
            )?
        {
            return Ok(Err(BILLING_HOLD));
        }
        return Ok(Ok(LaunchRoute { transport: Some(protocol), backend }));
    }
    if holder && backend.strict {
        return Ok(Err(if configured.is_some() { STRICT_HOLDER_UNFIT } else { STRICT_HOLDER_TYPED }));
    }
    Ok(Ok(LaunchRoute { transport: None, backend: Default::default() }))
}

pub(crate) fn pinned(db: &Connection, key: &str) -> rusqlite::Result<Option<Protocol>> {
    let value = db
        .query_row(
            "SELECT turn_transport FROM structured_launches WHERE launch_key=?1",
            [key],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    parse(value.as_deref().unwrap_or("core"))
}
impl Protocol {
    /// Whether a session of this program speaks the protocol.
    pub(crate) fn fits(self, target: Option<&crate::runtimes::ModelTarget>) -> bool {
        use crate::runtimes::{ModelAgent, ModelTarget::Builtin};
        matches!(
            (self, target),
            (Self::Codex, Some(Builtin(ModelAgent::Codex)))
                | (Self::Acp, Some(Builtin(ModelAgent::Antigravity)))
                | (Self::Claude, Some(Builtin(ModelAgent::Claude)))
        )
    }
    /// The protocol that a session of this program speaks, if it has one.
    pub(crate) fn of(target: &crate::runtimes::ModelTarget) -> Option<Self> {
        [Self::Codex, Self::Acp, Self::Claude].into_iter().find(|protocol| protocol.fits(Some(target)))
    }
    pub(crate) fn pin(self, db: &Connection, key: &str) -> rusqlite::Result<()> {
        db.execute(
            "INSERT INTO structured_launches(launch_key,turn_transport) VALUES(?1,?2)",
            params![key, self.name()],
        )?;
        Ok(())
    }
}
pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    let dir = path.symlink_metadata()?;
    if !dir.is_dir() || dir.uid() != unsafe { libc::geteuid() } || dir.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(crate) fn owned_socket(path: &Path) -> io::Result<std::fs::Metadata> {
    private_dir(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let file = path.symlink_metadata()?;
    if !file.file_type().is_socket() || file.uid() != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

pub(crate) fn private_socket(path: &Path) -> io::Result<()> {
    if owned_socket(path)?.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(super) fn intent(
    tx: &mut Transaction<'_>,
    req: &Request<'_>,
    at: i64,
) -> rusqlite::Result<Receipt> {
    let mut r = match enqueue(tx, req, at)? {
        Admission::Created => latest(tx, req.logical)?.ok_or(rusqlite::Error::InvalidQuery)?,
        Admission::Existing(id) => {
            let existing = latest(tx, &id)?.ok_or(rusqlite::Error::InvalidQuery)?;
            let digest = Sha256::digest(req.payload);
            if existing.phase != "not_sent"
                || existing.digest.as_slice() != &digest[..]
                || !advance(tx, &existing, Change::Retry { epoch: req.epoch }, at)?
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            latest(tx, &id)?.ok_or(rusqlite::Error::InvalidQuery)?
        }
        Admission::Conflict => return Err(rusqlite::Error::InvalidQuery),
    };
    for change in [Change::Reserve, Change::Intent] {
        if !advance(tx, &r, change, at)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        r = latest(tx, req.logical)?.ok_or(rusqlite::Error::InvalidQuery)?;
    }
    Ok(r)
}

pub(crate) struct Direct<'a> {
    history: &'a History,
    key: String,
    pub protocol: Protocol,
    pub task: Option<i64>,
    pub outbox: Option<i64>,
    pub riders: Vec<i64>,
    pub reference: Option<String>,
}
pub(crate) fn route<'a>(
    h: &'a History,
    a: &Terminal,
    task: Option<i64>,
) -> Result<Option<Direct<'a>>, Failure> {
    let Some(key) = a.launch_key() else {
        return Ok(None);
    };
    let db = h.reader().map_err(|_| Failure::Uncertain)?;
    let Some(protocol) = pinned(&db, key).map_err(|_| Failure::Uncertain)? else {
        return Ok(None);
    };
    Ok(Some(Direct {
        history: h,
        key: key.into(),
        protocol,
        task,
        outbox: None,
        riders: Vec::new(),
        reference: None,
    }))
}
impl Direct<'_> {
    pub(crate) fn endpoint(&self, a: &Terminal) -> rusqlite::Result<(String, String)> {
        self.history.reader()?.query_row("SELECT endpoint,provider_session FROM structured_launches WHERE launch_key=?1 AND address=?2 AND created_ms=?3 AND turn_transport=?4 AND endpoint != ''",
        params![self.key,a.address,a.created_ms,self.protocol.name()],|r|Ok((r.get(0)?,r.get(1)?)))
    }
    pub(crate) fn busy(&self, a: &Terminal) -> rusqlite::Result<bool> {
        self.history.reader()?.query_row(
            "SELECT active_logical IS NOT NULL FROM structured_launches
            WHERE launch_key=?1 AND address=?2 AND created_ms=?3",
            params![self.key, a.address, a.created_ms],
            |r| r.get(0),
        )
    }
    fn claim(&self, a: &Terminal, session: &str, text: &str) -> rusqlite::Result<Receipt> {
        let task = self.task.ok_or(rusqlite::Error::InvalidQuery)?;
        let mut db = history::connection(self.history.file())?;
        let mut tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let at = now();
        let (client, mut queued_origin_ms): (Option<String>, i64) = tx.query_row(
            "SELECT coalesce(j.client_message_id,(SELECT client_id FROM person_pending WHERE task=j.id),(SELECT client_id FROM task_status WHERE task=j.id)),
                    j.at_ms
             FROM journal j
             WHERE j.id=?1
               AND (j.state='pending' OR (j.state='not_sent' AND EXISTS(
                   SELECT 1 FROM dispatch_attempts da
                   WHERE da.logical_delivery='task:'||j.id AND da.phase='not_sent'
                     AND NOT EXISTS(SELECT 1 FROM dispatch_attempts da2 WHERE da2.logical_delivery=da.logical_delivery AND da2.attempt>da.attempt)
               )))
               AND (j.launch_key=?2 OR (j.address=?3 AND j.created_ms=?4))
               AND NOT EXISTS(SELECT 1 FROM journal l JOIN bots b ON b.id=l.parent_bot_id WHERE l.launch_key=?2 AND (b.sleeping OR b.removed_ms IS NOT NULL))",
            params![task, self.key, a.address, a.created_ms],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut sections = vec![Section {
            task,
            outbox: self.outbox,
        }];
        let mut deadline = at + 60_000;
        if let Some(id) = self.outbox {
            let (give_up, outbox_created): (i64, i64) = tx.query_row(
                "SELECT give_up_ms, created_ms FROM bot_outbox WHERE id=?1 AND task=?2 AND state='typing'",
                params![id, task],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            deadline = give_up;
            queued_origin_ms = outbox_created.min(queued_origin_ms);
            let mut rows=tx.prepare("SELECT o.id FROM bot_outbox o JOIN bot_state b ON b.key='section:'||o.id WHERE o.state='typing' AND json_extract(b.value,'$[0]')=?1 AND json_extract(b.value,'$[1]')=?2 ORDER BY o.id")?;
            for row in rows.query_map(params![id, task], |r| r.get(0))? {
                sections.push(Section {
                    task,
                    outbox: Some(row?),
                })
            }
        } else {
            let mut rider_ids = std::collections::BTreeSet::new();
            for &rider in &self.riders {
                let already_reserved: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM bot_outbox o JOIN bot_state b ON b.key='section:'||o.id
                        WHERE o.id=?1 AND o.state='typing'
                          AND json_extract(b.value,'$[0]')=o.id AND json_extract(b.value,'$[1]')=?2
                    )",
                    params![rider, task],
                    |r| r.get(0),
                )?;
                if !already_reserved {
                    crate::bots::rules::reserve_section_on(&tx, at, rider, rider, task, None)?;
                }
                rider_ids.insert(rider);
            }
            let existing_sections: Vec<(i64, String, bool)> = {
                let mut rows = tx.prepare(
                    "SELECT o.id, o.state, json_array_length(b.value) > 4
                     FROM bot_outbox o JOIN bot_state b ON b.key='section:'||o.id
                     WHERE json_extract(b.value,'$[0]')=o.id AND json_extract(b.value,'$[1]')=?1
                     ORDER BY o.id",
                )?;
                let collected = rows
                    .query_map([task], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                collected
            };
            for (id, state, restored) in existing_sections {
                if state == "typing" {
                    rider_ids.insert(id);
                } else if state == "deferred" && restored {
                    let updated = tx.execute(
                        "UPDATE bot_outbox SET state='typing', delivery_receipt='uncertain', give_up_ms=?2
                         WHERE id=?1 AND state='deferred'",
                        params![id, deadline],
                    )?;
                    if updated != 1 {
                        return Err(rusqlite::Error::QueryReturnedNoRows);
                    }
                    tx.execute(
                        "UPDATE bot_state SET value=json_remove(value, '$[4]') WHERE key='section:'||?1",
                        [id],
                    )?;
                    rider_ids.insert(id);
                }
            }
            for id in rider_ids {
                sections.push(Section {
                    task,
                    outbox: Some(id),
                });
            }
        }
        let logical = format!("task:{task}");
        let epoch = current_epoch(&tx)?;
        let r = intent(
            &mut tx,
            &Request {
                logical: &logical,
                client_id: client.as_deref(),
                launch: &self.key,
                address: &a.address,
                created_ms: a.created_ms,
                backend: self.protocol.name(),
                epoch,
                session,
                payload: text.as_bytes(),
                sections: &sections,
                deadline_ms: deadline,
            },
            at,
        )?;
        tx.commit()?;
        let queue_delay_ms = at.saturating_sub(queued_origin_ms).max(0);
        let _ = record_telemetry(
            &db,
            &r.logical,
            r.attempt,
            self.protocol.name(),
            &self.key,
            Some(queue_delay_ms),
            None,
            None,
            at,
        );
        Ok(r)
    }
}

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the workspace waits for a session to publish its endpoint. It counts from the start of the session, but the
/// wrapper's own `START_TIMEOUT` counts only from the start of its provider. On a busy host the wrapper can need half a
/// minute to get there (#todo-7827: 29 s), so this has to be longer than both together.
const BIND_TIMEOUT: Duration = Duration::from_secs(90);
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(40);

pub(crate) trait Wire {
    async fn write_frame(&mut self, frame: Value) -> io::Result<()> {
        timeout(WRITE_TIMEOUT, self.send(frame)).await?
    }
    async fn send(&mut self, frame: Value) -> io::Result<()>;
    async fn recv(&mut self) -> io::Result<Value>;
    async fn read_after_disconnect(&mut self, _: &str, _: &str) -> io::Result<Value> {
        Err(io::ErrorKind::NotConnected.into())
    }
}
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
pub(crate) async fn request(w: &mut impl Wire, p: Protocol, frame: Value) -> io::Result<Value> {
    let id = frame["id"].clone();
    w.write_frame(frame).await?;
    loop {
        let f = w.recv().await?;
        if f.get("method").is_some() {
            if f.get("id").is_some() {
                w.write_frame(p.deny(&f)).await?
            }
        } else if f["id"] == id {
            if let Some(error) = f.get("error") {
                let why = error["message"].as_str().unwrap_or("it gave no reason");
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("The provider refused a request: {why}")));
            }
            return f.get("result").cloned().ok_or_else(invalid);
        }
    }
}

type Error = Box<dyn std::error::Error>;
// Count process startup and socket negotiation against the same deadline as
// initialization and session creation. Never pass a late session to serve.
pub(crate) async fn open_session(
    wire: &mut impl Wire,
    p: Protocol,
    cwd: &str,
    model: Option<&str>,
    deadline: Instant,
) -> io::Result<Value> {
    open_session_with_mcp(wire, p, cwd, model, &[], deadline).await
}

pub(crate) async fn open_session_with_mcp(
    wire: &mut impl Wire,
    p: Protocol,
    cwd: &str,
    model: Option<&str>,
    mcp_servers: &[Value],
    deadline: Instant,
) -> io::Result<Value> {
    let result = timeout_at(deadline, async {
        if p == Protocol::Acp {
            let hello = request(wire, p, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await?;
            if hello["protocolVersion"] != 1 {
                return Err(invalid());
            }
        }
        request(wire, p, p.open_with_mcp(2, cwd, model, mcp_servers)).await
    }).await??;
    if Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(result)
}

/// Waits until the session can take messages. When it cannot, `structured_launches` keeps the reason, and a session in
/// the holder is also reported in the log.
pub(crate) async fn bind(h: &History, a: &Terminal, key: &str) -> Result<(), Failure> {
    let bound = wait_for_endpoint(h, a, key).await;
    if a.is_holder() && matches!(bound, Err(Failure::Input(_))) {
        report_holder_fault(h, a, key).await;
    }
    bound
}

async fn wait_for_endpoint(h: &History, a: &Terminal, key: &str) -> Result<(), Failure> {
    if a.launch_key() != Some(key) {
        return Err(Failure::Missing);
    }
    let db = history::connection(h.file()).map_err(|_| Failure::Uncertain)?;
    if db.execute("UPDATE structured_launches SET address=?2,created_ms=?3 WHERE launch_key=?1 AND address IS NULL",params![key,a.address,a.created_ms]).ok()!=Some(1){return Err(Failure::Uncertain)}
    drop(db);
    let result = timeout(BIND_TIMEOUT, async {
        let mut look = Instant::now() + EXIT_LOOK;
        loop {
            if route(h, a, None)?.is_some_and(|d| d.endpoint(a).is_ok()) {
                return Ok(());
            }
            if let Some(why) = start_failure(h, key) {
                return Err(Failure::Input(why));
            }
            // A wrapper that was killed, or failed before it knew its launch, saves no reason itself.
            if a.is_holder() && Instant::now() >= look {
                if let Some(error) = ended_in_holder(h, a).await
                    && let Ok(db) = history::connection(h.file())
                {
                    let _ = note_start_failure(&db, key, &error);
                }
                look = Instant::now() + EXIT_LOOK;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    if let Ok(result) = result {
        return result;
    }
    // Fence a late wrapper without removing the pinned transport. If publication
    // won the race with the last probe, return the actual bind result.
    let db = history::connection(h.file()).map_err(|_| Failure::Uncertain)?;
    let fenced = db
        .execute(
            "UPDATE structured_launches SET endpoint='',error_kind=coalesce(error_kind,?2),
                    error_text=coalesce(error_text,?3),error_ms=coalesce(error_ms,?4)
             WHERE launch_key=?1 AND endpoint IS NULL",
            params![
                key,
                START_TIMED_OUT,
                format!("The session was not ready within {} seconds.", BIND_TIMEOUT.as_secs()),
                now(),
            ],
        )
        .map_err(|_| Failure::Uncertain)?;
    if fenced == 0 && route(h, a, None)?.is_some_and(|d| d.endpoint(a).is_ok()) {
        return Ok(());
    }
    Err(Failure::Input(claude_stream::NOT_STARTED))
}

/// Why the wrapper ended before it could take a message (`save_start_failure`).
fn start_failure(h: &History, key: &str) -> Option<&'static str> {
    let kind: Option<String> = h
        .reader()
        .ok()?
        .query_row(
            "SELECT error_kind FROM structured_launches WHERE launch_key=?1 AND endpoint IS NULL",
            [key],
            |r| r.get(0),
        )
        .ok()?;
    kind.map(|kind| claude_stream::not_started(&kind))
}

const ERROR_TEXT_CHARS: usize = 2_000;

/// Errors can quote a request, so they are masked before they are saved.
fn error_text(text: &str) -> String {
    crate::secret_mask::mask(text).chars().take(ERROR_TEXT_CHARS).collect()
}

fn set_error(db: &Connection, key: &str, error: &claude_stream::TurnError) -> rusqlite::Result<String> {
    let text = error_text(&error.text);
    db.execute(
        "UPDATE structured_launches SET error_kind=?2,error_text=?3,error_ms=?4 WHERE launch_key=?1",
        params![key, error.kind, text, now()],
    )?;
    Ok(text)
}

/// Takes the error of an earlier turn back once a later one ended well: the account works again.
fn clear_error(db: &Connection, key: &str) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE structured_launches SET error_kind=NULL,error_text=NULL,error_ms=NULL WHERE launch_key=?1 AND error_kind IS NOT NULL",
        [key],
    )?;
    Ok(())
}

/// Saved before the wrapper exits, so that `bind` answers at once.
pub(crate) fn save_start_failure(path: &Path, key: &str, error: &claude_stream::TurnError) -> Result<(), Error> {
    set_error(&history::connection(path)?, key, error)?;
    Ok(())
}

/// Kinds of a start that failed, next to those of an account (`claude_stream::stops_account`).
const START_FAILED: &str = "start_failed";
const START_TIMED_OUT: &str = "start_timeout";
const SESSION_EXITED: &str = "session_exited";
/// How often `bind` asks the holder whether the session it waits for still runs.
const EXIT_LOOK: Duration = Duration::from_secs(1);
/// How much of a failed wrapper's output is kept.
const OUTPUT_CHARS: usize = 600;

/// Keeps why a session ended before it could take a message. A reason that is kept already is closer to the cause, and
/// a session with an endpoint did start.
fn note_start_failure(db: &Connection, key: &str, error: &claude_stream::TurnError) -> rusqlite::Result<bool> {
    Ok(db.execute(
        "UPDATE structured_launches SET error_kind=?2,error_text=?3,error_ms=?4
         WHERE launch_key=?1 AND endpoint IS NULL AND error_kind IS NULL",
        params![key, error.kind, error_text(&error.text), now()],
    )? == 1)
}

fn start_error(error: &(dyn std::error::Error + 'static)) -> claude_stream::TurnError {
    let late = error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<io::Error>().is_some_and(|error| error.kind() == io::ErrorKind::TimedOut);
    claude_stream::TurnError {
        kind: if late { START_TIMED_OUT } else { START_FAILED },
        text: if late {
            format!("The program did not open a session within {} seconds.", START_TIMEOUT.as_secs())
        } else {
            error.to_string()
        },
    }
}

/// Passes the result of a wrapper on. When it failed before its session could take a message, `bind` finds the reason
/// and answers at once. This changes nothing for a launch without a structured transport.
pub(crate) fn wrapper_ended(result: Result<(), Error>) -> Result<(), Error> {
    if let Err(error) = &result
        && let Ok((journal, key)) = crate::agent::session()
        && let Err(unsaved) =
            history::connection(&journal).and_then(|db| note_start_failure(&db, &key, &start_error(error.as_ref())))
    {
        eprintln!("The reason could not be saved: {unsaved}");
    }
    result
}

/// The holder of this workspace. One without holder sessions must not ask that of another workspace.
fn own_holder(h: &History) -> Option<crate::sessions::holder::HolderBackend> {
    crate::sessions::holder::holder_active_for(h).then(|| crate::sessions::holder_for(h))
}

/// How the session ended when the holder says that it no longer runs. A holder that does not answer says nothing.
async fn ended_in_holder(h: &History, a: &Terminal) -> Option<claude_stream::TurnError> {
    use crate::sessions::SessionBackend;
    let holder = own_holder(h)?;
    let text = match timeout(crate::HOLDER_LOOKUP_TIMEOUT, holder.get(&a.address, a.created_ms)).await.ok()? {
        Ok(session) if session.state == "exited" => match (session.exit_code, session.reason) {
            (Some(code), _) => format!("The session ended before it was ready (exit code {code})."),
            (None, Some(why)) => format!("The session ended before it was ready ({why})."),
            (None, None) => "The session ended before it was ready.".into(),
        },
        Err(Failure::Missing) => "The holder no longer has the session.".into(),
        _ => return None,
    };
    Some(claude_stream::TurnError { kind: SESSION_EXITED, text })
}

/// The end of what a wrapper wrote, on one line and without secrets.
fn output_excerpt(output: &str) -> String {
    // The first cut can split a secret, but far before the part that is kept.
    let from = output.char_indices().rev().nth(OUTPUT_CHARS * 8).map_or(0, |(at, _)| at);
    let line = crate::secret_mask::mask(&output[from..]).split_whitespace().collect::<Vec<_>>().join(" ");
    let from = line.char_indices().rev().nth(OUTPUT_CHARS - 1).map_or(0, |(at, _)| at);
    line[from..].to_owned()
}

/// Adds the output of the session to the saved reason and tells the log. The caller ends the session next, and its
/// output goes with it.
async fn report_holder_fault(h: &History, a: &Terminal, key: &str) {
    use crate::sessions::SessionBackend;
    let mut output = String::new();
    if let Some(holder) = own_holder(h)
        && let Ok(Ok(shown)) = timeout(crate::HOLDER_LOOKUP_TIMEOUT, holder.observe(a)).await
    {
        output = output_excerpt(&shown.text);
    }
    match history::connection(h.file()).and_then(|db| holder_fault(&db, a, key, &output)) {
        Ok(line) => eprintln!("{line}"),
        Err(error) => eprintln!("holder_canary_fault launch_key={key} session={} unsaved={error:?}", a.address),
    }
}

/// The log line of a holder session that did not start. Monitors look for its first word.
fn holder_fault(db: &Connection, a: &Terminal, key: &str, output: &str) -> rusqlite::Result<String> {
    let (transport, kind, mut text, id, name): (String, String, String, Option<String>, Option<String>) = db.query_row(
        "SELECT l.turn_transport,coalesce(l.error_kind,'unknown'),coalesce(l.error_text,''),j.parent_bot_id,
                coalesce((SELECT name FROM bots WHERE id=j.parent_bot_id),j.agent)
         FROM structured_launches l LEFT JOIN journal j ON j.launch_key=l.launch_key WHERE l.launch_key=?1",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    // `quota_fallback::limit_until` reads the text of an account error.
    if !output.is_empty() && !claude_stream::stops_account(&kind) {
        let suffix = format!("Output: {output}");
        let trimmed = text.trim();
        let combined = if trimmed.is_empty() {
            suffix
        } else {
            let reserve = suffix.chars().count() + 1;
            let head: String = trimmed.chars().take(ERROR_TEXT_CHARS.saturating_sub(reserve)).collect();
            if head.is_empty() {
                suffix
            } else {
                format!("{head} {suffix}")
            }
        };
        text = error_text(&combined);
        db.execute("UPDATE structured_launches SET error_text=?2 WHERE launch_key=?1", params![key, text])?;
    }
    Ok(format!(
        "holder_canary_fault bot={:?} bot_id={:?} launch_key={key} session={} turn_transport={transport} error_kind={kind} error_text={text:?}",
        name.unwrap_or_default(),
        id.unwrap_or_default(),
        a.address,
    ))
}

/// A launch whose session ended in the holder before it could take a message.
#[derive(Debug, PartialEq)]
pub(crate) struct FailedStart {
    pub key: String,
    pub bot: Option<String>,
    pub transport: String,
    pub kind: String,
}

/// The launch of this journal row when Core may start its bot instead: the holder had its session, the session never
/// took a message, and the bot is not pinned to the holder. An account that cannot go on is no fault of the holder:
/// Core would be refused too, or start a session that is billed per use.
pub(crate) fn failed_in_holder(db: &Connection, record: i64) -> rusqlite::Result<Option<FailedStart>> {
    let failed = db
        .query_row(
            "SELECT j.launch_key,j.parent_bot_id,l.turn_transport,l.error_kind
             FROM journal j JOIN structured_launches l ON l.launch_key=j.launch_key
             WHERE j.id=?1 AND j.state='not_sent' AND l.error_kind IS NOT NULL AND coalesce(l.endpoint,'')=''
               AND EXISTS(SELECT 1 FROM session_launches s WHERE s.backend='holder' AND s.launch_key=j.launch_key)",
            [record],
            |r| Ok(FailedStart { key: r.get(0)?, bot: r.get(1)?, transport: r.get(2)?, kind: r.get(3)? }),
        )
        .optional()?;
    let Some(failed) = failed else { return Ok(None) };
    let pinned = crate::sessions::effective_session_backend(db, failed.bot.as_deref())?.strict;
    Ok((!pinned && !claude_stream::stops_account(&failed.kind)).then_some(failed))
}

/// Keeps why a Claude turn failed and tells the person once in the chat, at the message that got no answer. The row is
/// no reply of the bot (`history::CLAUDE_ERROR_DETAIL`). Returns whether it is new.
fn save_claude_error(
    db: &mut Connection,
    key: &str,
    session: &str,
    turn: &str,
    logical: Option<&str>,
    error: &claude_stream::TurnError,
) -> rusqlite::Result<bool> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let text = set_error(&tx, key, error)?;
    let task: Option<i64> = match logical {
        Some(logical) => tx
            .query_row(
                "SELECT task FROM dispatch_sections WHERE logical_delivery=?1 ORDER BY position LIMIT 1",
                [logical],
                |r| r.get(0),
            )
            .optional()?,
        None => None,
    };
    let saved = tx.execute(
        "INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,detail,at_ms,event_key,in_reply_to)
         SELECT launch_key,core_id,address,created_ms,agent,'reply','received',?2,?3,?4,?5,?6
         FROM journal WHERE launch_key=?1
         ON CONFLICT(reply_for, event_key) WHERE event_key IS NOT NULL DO NOTHING",
        params![
            key,
            format!("Claude Code ended this turn with an error ({}): {text}", error.kind),
            history::CLAUDE_ERROR_DETAIL,
            now(),
            format!("claude-error:{session}:{turn}"),
            task,
        ],
    )?;
    tx.commit()?;
    Ok(saved == 1)
}

const SELF_STARTED: &str = "self:";

/// Frees the sessions that the holder itself reports as exited. Their wrapper can have died without doing so, and nobody
/// else writes to them. A session that is only missing, or a holder that does not answer, says nothing.
pub(crate) fn clear_exited(history: &History, agents: &[Terminal]) -> rusqlite::Result<usize> {
    let mut cleared = 0;
    for agent in agents.iter().filter(|agent| agent.is_holder() && agent.state == "exited") {
        cleared += usize::from(clear_ended(history, agent)?);
    }
    Ok(cleared)
}

/// Frees a session that has just been ended. The holder forgets it with that, so `clear_exited` never sees it.
pub(crate) fn clear_ended(history: &History, ended: &Terminal) -> rusqlite::Result<bool> {
    let Some(key) = ended.launch_key() else { return Ok(false) };
    let created_ms = i64::try_from(ended.created_ms).map_err(|_| rusqlite::Error::InvalidQuery)?;
    free(history, key, &ended.address, created_ms)
}

/// Frees the sessions that the holder no longer has: it was started again, or the answer to an end was lost. `agents`
/// is a list with all sessions of the holder that was asked for after `asked_ms`. A wrapper that still listens keeps
/// its turn.
pub(crate) fn clear_forgotten(history: &History, agents: &[Terminal], asked_ms: i64) -> rusqlite::Result<usize> {
    let busy: Vec<(String, String, i64, Option<String>)> = history
        .reader()?
        .prepare_cached(
            "SELECT launch_key,address,created_ms,endpoint FROM structured_launches
             WHERE active_logical IS NOT NULL AND address GLOB 'h_*' AND created_ms<?1",
        )?
        .query_map([asked_ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut cleared = 0;
    for (key, address, created_ms, endpoint) in busy {
        let listed = agents.iter().any(|agent| agent.address == address || agent.launch_key() == Some(key.as_str()));
        let listens = || endpoint.is_some_and(|path| std::os::unix::net::UnixStream::connect(path).is_ok());
        if !listed && !listens() {
            cleared += usize::from(free(history, &key, &address, created_ms)?);
        }
    }
    Ok(cleared)
}

fn free(history: &History, key: &str, address: &str, created_ms: i64) -> rusqlite::Result<bool> {
    let active: Option<String> = history
        .reader()?
        .query_row(
            "SELECT active_logical FROM structured_launches WHERE launch_key=?1 AND address=?2 AND created_ms=?3",
            params![key, address, created_ms],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let Some(logical) = active else { return Ok(false) };
    let mut db = history::connection(history.file())?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let freed = tx.execute(
        "UPDATE structured_launches SET active_logical=NULL
         WHERE launch_key=?1 AND address=?2 AND created_ms=?3 AND active_logical=?4",
        params![key, address, created_ms, logical],
    )? == 1;
    if freed && !logical.starts_with(SELF_STARTED) {
        clear_session_active_task_on(&tx, key, &logical)?;
    }
    tx.commit()?;
    Ok(freed)
}

const STEER_REFUSED: u8 = 2;
const STATUS_MISMATCH: u8 = 3;
const INTERRUPT_REFUSED: u8 = 4;

impl Direct<'_> {
    async fn call(
        &self,
        a: &Terminal,
        op: &str,
        text: &str,
        guard: Option<&str>,
    ) -> Result<String, Failure> {
        if a.launch_key() != Some(&self.key) {
            return Err(Failure::Missing);
        }
        a.require_live()?;
        let (endpoint, session) = self.endpoint(a).map_err(|_| Failure::Unreachable)?;
        private_socket(Path::new(&endpoint)).map_err(|_| Failure::Unreachable)?;
        // The wrapper drops a connection that sends no command within 2 seconds, and the claim and the
        // transcript check below can wait longer than that for the database. So this connection only
        // proves that the wrapper is there; the finished command gets one of its own.
        drop(
            UnixStream::connect(&endpoint)
                .await
                .map_err(|_| Failure::Unreachable)?,
        );
        let r = if op == "interrupt" {
            None
        } else {
            Some(match self.claim(a, &session, text) {
                Ok(receipt) => receipt,
                Err(_) => return Err(self.unclaimed()),
            })
        };
        let claim_started = Instant::now();
        let probe = if self.protocol == Protocol::Acp && op == "submit" {
            crate::antigravity_agent::Dispatch::begin(self.history, a, self.task, text)
        } else {
            None
        };
        let target: Option<String> = if op == "interrupt" || op == "steer" {
            self.history
                .reader()
                .and_then(|db| {
                    db.query_row(
                        "SELECT active_logical FROM structured_launches WHERE launch_key=?1",
                        [&self.key],
                        |r| r.get(0),
                    )
                })
                .map_err(|_| Failure::Uncertain)?
        } else {
            None
        };
        let frame = json!({
            "op": op,
            "guard": guard,
            "session": session,
            "logical": r.as_ref().map(|r| &r.logical),
            "attempt": r.as_ref().map(|r| r.attempt),
            "writer_epoch": r.as_ref().map(|r| r.epoch),
            "revision": r.as_ref().map(|r| r.revision),
            "text": text,
            "reference": self.reference,
            "target": target,
        });
        let result = timeout(CALL_TIMEOUT, async {
            let mut stream = UnixStream::connect(&endpoint).await?;
            stream.write_all(format!("{frame}\n").as_bytes()).await?;
            stream.read_u8().await
        })
        .await;
        if let Some(r) = r {
            let observed = !matches!(result, Ok(Ok(_)))
                && probe
                    .as_ref()
                    .is_some_and(|probe| probe.observed(self.history));
            let mut db =
                history::connection(self.history.file()).map_err(|_| Failure::Uncertain)?;
            let mut tx = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| Failure::Uncertain)?;
            let current = latest(&tx, &r.logical)
                .ok()
                .flatten()
                .filter(|c| c.epoch == r.epoch && c.attempt == r.attempt)
                .ok_or(Failure::Uncertain)?;
            if current.phase == "acknowledged" {
                return Ok("working".into());
            }
            if observed && current.turn.is_none() {
                let turn = format!("input:{}", current.logical);
                let digest = Sha256::digest(text);
                let evidence = Evidence {
                    logical: &current.logical,
                    launch: &current.launch,
                    session: &current.session,
                    turn: &turn,
                    attempt: current.attempt,
                    epoch: current.epoch,
                    digest: &digest,
                    event: "transcript",
                    cursor: current.cursor + 1,
                    kind: EvidenceKind::Consumed,
                };
                if advance(&mut tx, &current, Change::Evidence(evidence), now())
                    .map_err(|_| Failure::Uncertain)?
                {
                    tx.commit().map_err(|_| Failure::Uncertain)?;
                    let _ = record_telemetry(
                        &db,
                        &current.logical,
                        current.attempt,
                        self.protocol.name(),
                        &self.key,
                        None,
                        Some(claim_started.elapsed().as_millis() as i64),
                        None,
                        now(),
                    );
                    return Ok("working".into());
                }
            }
            // The wrapper takes an intent by raising its revision, and only from `submitting`. An
            // unchanged revision under this write lock means that it never took this one. Leaving
            // `submitting` here also stops a late take, so nothing was sent and nothing will be.
            let untaken = current.phase == "submitting" && current.revision == r.revision;
            let (change, refusal) = match result {
                Ok(Ok(STATUS_MISMATCH)) => (
                    Change::ZeroWrite,
                    Some("The provider status changed before submission."),
                ),
                Ok(Ok(0)) => (
                    Change::ZeroWrite,
                    Some("The provider is busy or the intended turn ended."),
                ),
                Ok(Ok(STEER_REFUSED)) => {
                    (Change::Refused, Some("The provider rejected the steer."))
                }
                _ if untaken => (
                    Change::ZeroWrite,
                    Some("The bot session did not take the message. It was not sent."),
                ),
                _ => (Change::Lost, None),
            };
            let changed =
                advance(&mut tx, &current, change, now()).map_err(|_| Failure::Uncertain)?;
            tx.commit().map_err(|_| Failure::Uncertain)?;
            if changed && let Some(message) = refusal {
                if matches!(result, Ok(Ok(STATUS_MISMATCH))) {
                    return Err(Failure::Rejected("status_mismatch".into(), message.into()));
                }
                return Err(Failure::Input(message));
            }
        } else if matches!(result, Ok(Ok(INTERRUPT_REFUSED))) {
            return Err(Failure::Input("The provider rejected the interrupt."));
        } else if matches!(result, Ok(Ok(1))) {
            return Ok("stopped".into());
        }
        Err(Failure::Uncertain)
    }
    /// A claim that failed handed nothing to the wrapper. Only an earlier attempt that is still open
    /// can have been sent.
    fn unclaimed(&self) -> Failure {
        let open = self.task.is_none_or(|task| {
            self.history
                .reader()
                .and_then(|db| latest(&db, &format!("task:{task}")))
                .map_or(true, |found| {
                    found.is_some_and(|r| !matches!(r.phase.as_str(), "not_sent" | "stopped"))
                })
        });
        if open {
            Failure::Uncertain
        } else {
            Failure::Input("The message could not be queued for the bot session. It was not sent.")
        }
    }
    pub(crate) fn reconcile_sync(&self, a: &Terminal) -> Result<Terminal, Failure> {
        let (endpoint, _) = self.endpoint(a).map_err(|_| Failure::Missing)?;
        private_socket(Path::new(&endpoint)).map_err(|_| Failure::Uncertain)?;
        let mut current = a.clone();
        let working = self.busy(a).map_err(|_| Failure::Uncertain)?;
        let stopped = if working { None } else { self.account_error().map_err(|_| Failure::Uncertain)? };
        current.status = Some(match stopped {
            // `bots::desk::quota_error` reads the kind.
            Some((kind, msg)) => crate::core::Status {
                state: "error".into(),
                kind: Some(kind),
                app: self.protocol.name().into(),
                msg,
            },
            None => crate::core::Status {
                state: if working { "working" } else { "idle" }.into(),
                ..Default::default()
            },
        });
        current.turn_transport = Some(self.protocol.name().into());
        Ok(current)
    }

    /// The error after which the account of a Claude session cannot go on. One that resets by itself counts until then.
    fn account_error(&self) -> rusqlite::Result<Option<(String, String)>> {
        if self.protocol != Protocol::Claude {
            return Ok(None);
        }
        let (kind, text, at): (Option<String>, Option<String>, Option<i64>) = self.history.reader()?.query_row(
            "SELECT error_kind,error_text,error_ms FROM structured_launches WHERE launch_key=?1",
            [&self.key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let (text, at) = (text.unwrap_or_default(), at.unwrap_or_default());
        Ok(kind
            .filter(|kind| claude_stream::stops_account(kind))
            .filter(|kind| {
                !claude_stream::resets(kind) || now() < crate::bots::quota_fallback::limit_until(&text, at)
            })
            .map(|kind| (kind, text)))
    }
}

/// Reconciles `agent.status` from `structured_launches` when `agent` is a pinned
/// structured launch (`agy_acp` or `codex_rpc`). Non-structured launches are returned
/// unchanged; structured launches whose endpoint is missing or unreadable fail closed
/// by preserving the original `agent` (`status: None`).
pub(crate) fn reconcile_terminal(history: &History, mut agent: Terminal) -> Terminal {
    if let Ok(Some(direct)) = route(history, &agent, None) {
        if let Ok(updated) = direct.reconcile_sync(&agent) {
            return updated;
        }
        agent.turn_transport = Some(direct.protocol.name().into());
    }
    agent
}

/// Whether `agent` is a structured session in the middle of a turn. It refuses a message until that turn ends, where a
/// program in a terminal takes it into its own queue.
pub(crate) fn mid_turn(history: &History, agent: &Terminal) -> bool {
    matches!(route(history, agent, None), Ok(Some(direct)) if direct.busy(agent).unwrap_or(false))
}

pub(crate) fn reconcile_terminals(history: &History, agents: &mut [Terminal]) {
    for agent in agents {
        *agent = reconcile_terminal(history, agent.clone());
    }
}

/// `reconcile_terminals` for the holder's sessions alone. The holder reports no status of its own; Core does, so a
/// session in Core keeps the status it was listed with.
pub(crate) fn reconcile_holder(history: &History, agents: &mut [Terminal]) {
    for agent in agents.iter_mut().filter(|agent| agent.is_holder()) {
        *agent = reconcile_terminal(history, agent.clone());
    }
}

impl Direct<'_> {
    /// Adds a note of the workspace itself to the turn that runs now. It is no message: nothing is written to the
    /// journal, so it is not in the chat and no reply is matched to it. ACP takes nothing during a turn. A wrapper
    /// from before this command answers that it did not take it.
    pub(crate) async fn nudge(&self, a: &Terminal, text: &str) -> Result<(), Failure> {
        if !self.protocol.steers() {
            let why = if self.protocol == Protocol::Acp { "ACP cannot steer mid-turn." } else { "This session takes nothing mid-turn." };
            return Err(Failure::Rejected("acp_no_steer".into(), why.into()));
        }
        if a.launch_key() != Some(self.key.as_str()) {
            return Err(Failure::Missing);
        }
        a.require_live()?;
        crate::person_profile::validate_prompt(text)?;
        let not_working = || Failure::Rejected("not_working".into(), "No turn of this session took the note.".into());
        let (endpoint, session) = self.endpoint(a).map_err(|_| Failure::Unreachable)?;
        private_socket(Path::new(&endpoint)).map_err(|_| Failure::Unreachable)?;
        let target: Option<String> = self
            .history
            .reader()
            .and_then(|db| {
                db.query_row(
                    "SELECT active_logical FROM structured_launches WHERE launch_key=?1",
                    [&self.key],
                    |r| r.get(0),
                )
            })
            .map_err(|_| Failure::Unreachable)?;
        let target = target.ok_or_else(not_working)?;
        let frame = json!({"op":"nudge","session":session,"target":target,"text":text});
        let result = timeout(CALL_TIMEOUT, async {
            let mut stream = UnixStream::connect(&endpoint).await?;
            stream.write_all(format!("{frame}\n").as_bytes()).await?;
            stream.read_u8().await
        })
        .await;
        match result {
            Ok(Ok(1)) => Ok(()),
            Ok(Ok(0)) => Err(not_working()),
            Ok(Ok(STEER_REFUSED)) => Err(Failure::Input("The provider rejected the steer.")),
            _ => Err(Failure::Uncertain),
        }
    }
}

impl Direct<'_> {
    /// The message whose turn holds the session, as the journal names it. A turn without a message is none.
    pub(crate) fn held_by(&self, a: &Terminal) -> rusqlite::Result<Option<(String, i64)>> {
        let logical: Option<String> = self
            .history
            .reader()?
            .query_row(
                "SELECT active_logical FROM structured_launches WHERE launch_key=?1 AND address=?2 AND created_ms=?3",
                params![self.key, a.address, a.created_ms],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(logical.and_then(|logical| {
            let task: i64 = logical.strip_prefix("task:")?.parse().ok()?;
            Some((logical, task))
        }))
    }

    /// When the turn `logical` was sent, if its reply is saved and no later message is on its way to the session. The
    /// model can still work: a turn can have several replies. `antigravity_agent::resting` tells.
    pub(crate) fn answered(&self, logical: &str) -> rusqlite::Result<Option<i64>> {
        self.history
            .reader()?
            .query_row(
                "SELECT a.queued_ms FROM dispatch_attempts a
                 WHERE a.logical_delivery=?1 AND a.launch_key=?2 AND a.phase='acknowledged'
                   AND NOT EXISTS(SELECT 1 FROM dispatch_attempts b
                       WHERE b.logical_delivery=a.logical_delivery AND b.attempt>a.attempt)
                   AND EXISTS(SELECT 1 FROM journal j
                       WHERE j.id IN (SELECT reply FROM task_reply_receipts WHERE task=a.task
                                      UNION ALL SELECT reply_id FROM journal_reply_links WHERE task_id=a.task)
                         AND +j.reply_for=a.launch_key AND j.kind='reply' AND j.detail IS NOT 'fast_desk')
                   AND NOT EXISTS(SELECT 1 FROM session_active_task t WHERE t.launch_key=a.launch_key)",
                params![logical, self.key],
                |r| r.get(0),
            )
            .optional()
    }

    /// Asks the wrapper whether it runs the turn `logical`, and has it free the session when it runs none. True when
    /// the session was freed. A wrapper from before this command answers like one that runs the turn.
    pub(crate) async fn settle(&self, a: &Terminal, logical: &str) -> Result<bool, Failure> {
        Ok(self.ask(a, "settle", logical).await? == 1)
    }

    /// Has the wrapper end the turn `logical` and no other. True when it has ended. A provider that takes longer than
    /// this call still ends it, or loses its session after `ACP_CANCEL_WAIT`.
    pub(crate) async fn stop(&self, a: &Terminal, logical: &str) -> Result<bool, Failure> {
        Ok(self.ask(a, "interrupt", logical).await? == 1)
    }

    async fn ask(&self, a: &Terminal, op: &str, logical: &str) -> Result<u8, Failure> {
        if a.launch_key() != Some(self.key.as_str()) {
            return Err(Failure::Missing);
        }
        a.require_live()?;
        let (endpoint, session) = self.endpoint(a).map_err(|_| Failure::Unreachable)?;
        private_socket(Path::new(&endpoint)).map_err(|_| Failure::Unreachable)?;
        let frame = json!({"op": op, "session": session, "target": logical});
        let answer = timeout(CALL_TIMEOUT, async {
            let mut stream = UnixStream::connect(&endpoint).await?;
            stream.write_all(format!("{frame}\n").as_bytes()).await?;
            stream.read_u8().await
        })
        .await;
        match answer {
            Ok(Ok(answer)) => Ok(answer),
            _ => Err(Failure::Uncertain),
        }
    }
}

impl TurnTransport for Direct<'_> {
    async fn submit(
        &self,
        a: &Terminal,
        text: &str,
        guard: Option<&str>,
    ) -> Result<TerminalSend, Failure> {
        self.call(a, "submit", text, guard).await?;
        Ok(TerminalSend::confirmed())
    }
    async fn steer(&self, a: &Terminal, text: &str) -> Result<TerminalSend, Failure> {
        if !self.protocol.steers() {
            return Err(Failure::Input(if self.protocol == Protocol::Acp {
                "ACP cannot steer. Queue this message for the next turn."
            } else {
                "This session takes no message during a turn. Queue it for the next turn."
            }));
        }
        self.call(a, "steer", text, None).await?;
        Ok(TerminalSend::confirmed())
    }
    async fn interrupt_turn(&self, a: &Terminal) -> Result<String, Failure> {
        self.call(a, "interrupt", "", None).await
    }
    async fn reconcile(&self, a: &Terminal) -> Result<Terminal, Failure> {
        self.reconcile_sync(a)
    }
}

struct Pending {
    id: u64,
    receipt: Receipt,
    digest: Vec<u8>,
    backend: String,
    claimed_at: Instant,
    first_delta_recorded: bool,
    client: Option<UnixStream>,
    started: Option<String>,
    // Only while waiting for turn/start. The value records interruption.
    early_completions: HashMap<String, bool>,
    marker: String,
    acp_probe: Option<crate::antigravity_agent::AcpAcceptProbe>,
}
impl Pending {
    fn record_accept_ms(&self, db: &Connection, accept_ms: i64) {
        let _ = record_telemetry(
            db,
            &self.receipt.logical,
            self.receipt.attempt,
            &self.backend,
            &self.receipt.launch,
            None,
            Some(accept_ms),
            None,
            now(),
        );
    }
    fn record_first_delta_ms(&mut self, db: &Connection, delta_ms: i64) {
        if self.first_delta_recorded {
            return;
        }
        self.first_delta_recorded = true;
        let _ = record_telemetry(
            db,
            &self.receipt.logical,
            self.receipt.attempt,
            &self.backend,
            &self.receipt.launch,
            None,
            None,
            Some(delta_ms),
            now(),
        );
    }
    fn evidence(
        &mut self,
        db: &mut Connection,
        turn: &str,
        kind: EvidenceKind,
        event: &str,
    ) -> Result<(), Error> {
        let mut tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // A timed-out client or reconciler cutoff can mark the committed intent
        // uncertain/unconfirmed (or late-ACK acknowledged) while the provider is
        // still answering. Only refresh that exact writer.
        if let Some(current) = latest(&tx, &self.receipt.logical)?
            && current.epoch == self.receipt.epoch
            && current.attempt == self.receipt.attempt
        {
            if current.phase == "acknowledged" {
                let mut refreshed = current;
                let synthetic_or_none = refreshed
                    .turn
                    .as_deref()
                    .is_none_or(|id| id.is_empty() || id.starts_with("reply:"));
                if synthetic_or_none {
                    if matches!(kind, EvidenceKind::Acceptance | EvidenceKind::TurnStarted)
                        && !turn.is_empty()
                        && !turn.starts_with("reply:")
                    {
                        refreshed.turn = Some(turn.to_owned());
                    } else if let Some(real_turn) = self
                        .receipt
                        .turn
                        .as_deref()
                        .filter(|id| !id.is_empty() && !id.starts_with("reply:"))
                    {
                        refreshed.turn = Some(real_turn.to_owned());
                    }
                }
                self.receipt = refreshed;
                return Ok(());
            }
            if matches!(current.phase.as_str(), "uncertain" | "unconfirmed")
                && current.cursor == self.receipt.cursor
            {
                self.receipt = current;
            }
        }
        let r = &self.receipt;
        let e = Evidence {
            logical: &r.logical,
            launch: &r.launch,
            session: &r.session,
            turn,
            attempt: r.attempt,
            epoch: r.epoch,
            digest: &self.digest,
            event,
            cursor: r.cursor + 1,
            kind,
        };
        if !advance(&mut tx, r, Change::Evidence(e), now())? {
            return Err(invalid().into());
        }
        let current = latest(&tx, &r.logical)?.ok_or_else(invalid)?;
        tx.commit()?;
        self.receipt = current;
        Ok(())
    }
    // A timed-out ACP caller may already have confirmed delivery via transcript.
    fn transcript_confirmed(&mut self, db: &Connection) -> rusqlite::Result<bool> {
        if let Some(r) = latest(db, &self.receipt.logical)?
            && r.phase == "acknowledged"
            && r.epoch == self.receipt.epoch
            && r.attempt == self.receipt.attempt
        {
            self.receipt = r;
            self.client = None;
            return Ok(true);
        }
        Ok(false)
    }
    async fn ack(&mut self, db: &mut Connection, turn: &str) -> Result<(), Error> {
        self.evidence(db, turn, EvidenceKind::TurnStarted, "started")?;
        if let Some(mut c) = self.client.take() {
            let _ = c.write_u8(1).await;
        }
        Ok(())
    }
}

fn is_delta(p: Protocol, f: &Value, session: &str, active_turn: Option<&str>) -> bool {
    let params = &f["params"];
    match p {
        Protocol::Codex => {
            params["threadId"] == session
                && matches!(
                    f["method"].as_str(),
                    Some(
                        "item/agentMessage/delta"
                            | "item/reasoning/summaryTextDelta"
                            | "item/reasoning/textDelta"
                            | "item/plan/delta"
                            | "item/commandExecution/outputDelta"
                            | "item/fileChange/outputDelta"
                    )
                )
                && (active_turn.is_none()
                    || params["turnId"]
                        .as_str()
                        .is_none_or(|t| Some(t) == active_turn))
        }
        Protocol::Acp => {
            f["jsonrpc"] == "2.0"
                && f["method"] == "session/update"
                && params["sessionId"] == session
                && matches!(
                    params["update"]["sessionUpdate"].as_str(),
                    Some("agent_message_chunk" | "agent_thought_chunk" | "tool_call")
                )
        }
        Protocol::Claude => {
            (f["type"] == "assistant" || (f["type"] == "stream_event" && f["event"]["type"] == "content_block_delta"))
                && f["session_id"] == session
                && f["parent_tool_use_id"].is_null()
        }
    }
}

fn shell_quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'@' | b'+' | b'=' | b',')
        })
    {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn codex_command_string(params: &Value) -> Option<String> {
    match params.get("command") {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        Some(Value::Array(parts)) => {
            if parts.is_empty() {
                return None;
            }
            let mut strs = Vec::with_capacity(parts.len());
            for part in parts {
                strs.push(part.as_str()?);
            }
            if strs[0].trim().is_empty() {
                return None;
            }
            return Some(
                strs.into_iter()
                    .map(shell_quote_arg)
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        Some(Value::Null) | None => {}
        Some(_) => return None,
    }
    params["parsedCmd"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn normalize_acp_tool_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let is_valid_byte = |b: u8| b.is_ascii_alphanumeric() || b"_.:-".contains(&b);
    if trimmed.len() <= 256 && trimmed.bytes().all(is_valid_byte) {
        return Some(trimmed.to_owned());
    }
    let mut out = String::with_capacity(trimmed.len().min(256));
    let mut pending_sep = false;
    for ch in trimmed.chars() {
        if ch.is_ascii() && is_valid_byte(ch as u8) {
            if pending_sep && !out.is_empty() && out.len() < 256 {
                out.push('_');
            }
            pending_sep = false;
            if out.len() >= 256 {
                break;
            }
            out.push(ch);
        } else if !out.is_empty() {
            pending_sep = true;
        }
    }
    let normalized = out.trim_matches('_');
    (!normalized.is_empty()).then(|| normalized.to_owned())
}

pub(crate) fn approval_query(
    p: Protocol,
    f: &Value,
) -> Option<(crate::approvals::Provider, String, String, Value)> {
    use crate::approvals::Provider;
    let params = &f["params"];
    match (p, f["method"].as_str()) {
        (Protocol::Codex, Some("item/commandExecution/requestApproval")) => {
            let command = codex_command_string(params)?;
            let cwd = params["cwd"].as_str().unwrap_or_default().to_owned();
            let input = if cwd.is_empty() {
                json!({"command": command})
            } else {
                json!({"command": command, "cwd": cwd})
            };
            Some((Provider::Codex, "Bash".into(), cwd, input))
        }
        (Protocol::Codex, Some("item/fileChange/requestApproval")) => {
            let cwd = params["cwd"].as_str().unwrap_or_default().to_owned();
            let input = if params.is_object() {
                params.clone()
            } else {
                json!({})
            };
            Some((Provider::Codex, "Write".into(), cwd, input))
        }
        (Protocol::Acp, Some("session/request_permission")) => {
            let raw_title = params["toolCall"]["title"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let raw_kind = params["toolCall"]["kind"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let raw_tool = params["tool"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let tool = [raw_title, raw_kind, raw_tool]
                .into_iter()
                .flatten()
                .find_map(normalize_acp_tool_name)?;
            let cwd = params["cwd"]
                .as_str()
                .or_else(|| params["toolCall"]["cwd"].as_str())
                .unwrap_or_default()
                .to_owned();
            let raw_input = &params["toolCall"]["rawInput"];
            let mut input = if raw_input.is_object() {
                raw_input.clone()
            } else if params.is_object() {
                params.clone()
            } else {
                json!({})
            };
            if let Some(obj) = input.as_object_mut() {
                if let Some(title) = raw_title {
                    obj.entry("title".to_owned()).or_insert_with(|| json!(title));
                }
                if let Some(kind) = raw_kind {
                    if kind.eq_ignore_ascii_case("execute") {
                        obj.insert("kind".to_owned(), json!(kind));
                    } else {
                        obj.entry("kind".to_owned()).or_insert_with(|| json!(kind));
                    }
                }
            }
            Some((Provider::AntigravityTool, tool, cwd, input))
        }
        _ => None,
    }
}

pub(crate) fn approval_response(p: Protocol, f: &Value, decision: Option<u8>) -> Value {
    if decision != Some(b'A') {
        return p.deny(f);
    }
    let id = &f["id"];
    match (p, f["method"].as_str()) {
        (
            Protocol::Codex,
            Some("item/commandExecution/requestApproval" | "item/fileChange/requestApproval"),
        ) => json!({"id": id, "result": {"decision": "accept"}}),
        (Protocol::Acp, Some("session/request_permission")) => {
            let option_id = f["params"]["options"].as_array().and_then(|opts| {
                opts.iter().find_map(|opt| {
                    let kind = opt["kind"].as_str()?;
                    let oid = opt["optionId"].as_str().filter(|s| !s.is_empty())?;
                    // Never select `allow_always`; fail closed if only persistent approval is offered.
                    (kind == "allow_once").then_some(oid)
                })
            });
            match option_id {
                Some(oid) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"outcome": {"outcome": "selected", "optionId": oid}}
                }),
                None => p.deny(f),
            }
        }
        _ => p.deny(f),
    }
}

fn is_known_readonly_tool(tool: &str) -> bool {
    matches!(
        tool.trim().to_ascii_lowercase().as_str(),
        "read_file"
            | "read"
            | "view_file"
            | "view_file_outline"
            | "view_code_item"
            | "list_dir"
            | "list_directory"
            | "ls"
            | "glob"
            | "grep"
            | "grep_search"
            | "find_by_name"
            | "search_files"
            | "search"
            | "read_notebook"
            | "fetch"
            | "web_fetch"
            | "web_search"
            | "think"
            | "switch_mode"
    )
}

fn is_explicitly_mutating_tool(tool: &str) -> bool {
    let lower = tool.trim().to_ascii_lowercase();
    let head = lower
        .split(|c: char| c.is_whitespace() || c == ':')
        .next()
        .unwrap_or("");
    let check = |name: &str| {
        matches!(
            name,
            "write_file"
                | "edit_file"
                | "write_to_file"
                | "replace_file_content"
                | "multi_replace_file_content"
                | "delete_file"
                | "remove_file"
                | "move_file"
                | "rename_file"
                | "create_file"
                | "append_file"
                | "patch_file"
                | "apply_patch"
                | "write"
                | "edit"
                | "multiedit"
                | "multi_edit"
                | "notebookedit"
                | "notebook_edit"
                | "str_replace_editor"
                | "str_replace_based_edit_tool"
                | "create_directory"
                | "mkdir"
                | "delete"
                | "move"
                | "bash"
                | "sh"
                | "zsh"
                | "shell"
                | "shell_command"
                | "run_command"
                | "run_shell_command"
                | "execute_command"
                | "exec"
                | "execute"
                | "terminal"
                | "command"
                | "command_execution"
                | "local_shell"
                | "computer"
        )
    };
    check(lower.as_str()) || check(head)
}

fn is_mutating_tool(tool: &str) -> bool {
    // Fail closed on unknown tools when targeting protected core_files.
    is_explicitly_mutating_tool(tool) || !is_known_readonly_tool(tool)
}

fn is_mutating_acp_call(tool: &str, kind: Option<&str>) -> bool {
    if is_explicitly_mutating_tool(tool) {
        return true;
    }
    match kind.map(|k| k.trim().to_ascii_lowercase()).as_deref() {
        Some("read" | "search" | "think" | "fetch" | "switch_mode") => false,
        Some("edit" | "delete" | "move" | "execute") => true,
        Some(_) => true, // Fail closed on unknown ACP toolCall.kind.
        None => is_mutating_tool(tool),
    }
}

fn lexical_normalize(path: &Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut out = PathBuf::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                out.push(Component::RootDir.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !has_root {
                    out.push("..");
                } else if has_root && out.as_os_str().is_empty() {
                    out.push(Component::RootDir.as_os_str());
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    if has_root && out.as_os_str().is_empty() {
        out.push(Component::RootDir.as_os_str());
    }
    out
}

/// Resolve symlinks incrementally along the longest existing prefix, falling back
/// to lexical normalization for non-existent leaf targets.
fn resolve_with_symlinks(abs: &Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut cur = PathBuf::new();
    let mut prefix_exists = true;
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur = PathBuf::from("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                if prefix_exists
                    && let Ok(canon) = std::fs::canonicalize(&cur)
                {
                    cur = canon;
                }
                cur.pop();
                if cur.as_os_str().is_empty() {
                    cur.push("/");
                }
                if !prefix_exists
                    && let Ok(canon) = std::fs::canonicalize(&cur)
                {
                    cur = canon;
                    prefix_exists = true;
                }
            }
            Component::Normal(seg) => {
                cur.push(seg);
                if prefix_exists {
                    match std::fs::canonicalize(&cur) {
                        Ok(canon) => cur = canon,
                        Err(_) => prefix_exists = false,
                    }
                }
            }
        }
    }
    lexical_normalize(&cur)
}

fn expand_tilde_path(raw: &str) -> std::path::PathBuf {
    if (raw == "~" || raw.starts_with("~/"))
        && let Some(home) = std::env::var_os("HOME")
    {
        let mut p = std::path::PathBuf::from(home);
        if let Some(rest) = raw.strip_prefix("~/") {
            p.push(rest);
        }
        return p;
    }
    std::path::PathBuf::from(raw)
}

fn normalized_protected_dirs(protected: &[String]) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for dir in protected {
        let p = Path::new(dir);
        for candidate in [lexical_normalize(p), resolve_with_symlinks(p)] {
            if !candidate.as_os_str().is_empty() && !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

fn path_matches_protected(candidate: &Path, protected_norm: &[std::path::PathBuf]) -> bool {
    protected_norm
        .iter()
        .any(|dir| candidate == dir || candidate.starts_with(dir))
}

fn resolve_against_cwd(raw: &str, cwd: Option<&Path>) -> Option<std::path::PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = expand_tilde_path(trimmed);
    if path.is_absolute() {
        Some(path)
    } else {
        cwd.filter(|c| c.is_absolute()).map(|c| c.join(path))
    }
}

fn path_targets_protected(
    raw: &str,
    cwd: Option<&Path>,
    protected_norm: &[std::path::PathBuf],
) -> bool {
    let Some(abs) = resolve_against_cwd(raw, cwd) else {
        return false;
    };
    let lex = lexical_normalize(&abs);
    if path_matches_protected(&lex, protected_norm) {
        return true;
    }
    let sym = resolve_with_symlinks(&abs);
    path_matches_protected(&sym, protected_norm)
}

fn is_path_boundary_before(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '\'' | '"' | '`' | '=' | ':' | '(' | '[' | '{' | '>' | '<' | ';' | ',' | '&' | '|'
        )
}

fn is_path_boundary_after(ch: char) -> bool {
    ch == '/'
        || ch.is_whitespace()
        || matches!(
            ch,
            '\'' | '"' | '`' | ')' | ']' | '}' | '>' | '<' | ';' | ',' | '&' | '|' | ':'
        )
}

fn contains_protected_dir_literal(s: &str, protected_raw: &[String]) -> bool {
    for dir in protected_raw {
        let dir = dir.trim_end_matches('/');
        if dir.is_empty() {
            continue;
        }
        let mut search_start = 0;
        while let Some(rel_idx) = s[search_start..].find(dir) {
            let start = search_start + rel_idx;
            let end = start + dir.len();
            let before_ok = s[..start]
                .chars()
                .next_back()
                .is_none_or(is_path_boundary_before);
            let after_ok = s[end..]
                .chars()
                .next()
                .is_none_or(is_path_boundary_after);
            if before_ok && after_ok {
                return true;
            }
            search_start = start + s[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    false
}

fn extract_shell_tokens(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = s.chars().peekable();
    let flush = |cur: &mut String, tokens: &mut Vec<String>| {
        if !cur.is_empty() {
            tokens.push(std::mem::take(cur));
        }
    };
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            c if c.is_whitespace()
                || matches!(
                    c,
                    ';' | '&' | '|' | '(' | ')' | '<' | '>' | '`' | ',' | '{' | '}' | '[' | ']'
                ) =>
            {
                flush(&mut cur, &mut tokens);
            }
            _ => cur.push(ch),
        }
    }
    flush(&mut cur, &mut tokens);
    tokens
}

fn string_targets_protected(
    s: &str,
    cwd: Option<&Path>,
    protected_raw: &[String],
    protected_norm: &[std::path::PathBuf],
) -> bool {
    string_targets_protected_depth(s, cwd, protected_raw, protected_norm, 0)
}

fn string_targets_protected_depth(
    s: &str,
    cwd: Option<&Path>,
    protected_raw: &[String],
    protected_norm: &[std::path::PathBuf],
    depth: u8,
) -> bool {
    if path_targets_protected(s, cwd, protected_norm)
        || contains_protected_dir_literal(s, protected_raw)
    {
        return true;
    }
    let mut effective_cwd = cwd.map(Path::to_path_buf);
    let tokens = extract_shell_tokens(s);
    let mut expect_cd_target = false;
    for tok in &tokens {
        let candidate_cwd = effective_cwd.as_deref().or(cwd);
        if path_targets_protected(tok, candidate_cwd, protected_norm) {
            return true;
        }
        if let Some((_, rhs)) = tok.split_once('=')
            && !rhs.is_empty()
            && path_targets_protected(rhs, candidate_cwd, protected_norm)
        {
            return true;
        }
        if depth < 2
            && tok != s
            && tok.chars().any(|c| {
                c.is_whitespace() || matches!(c, ';' | '&' | '|' | '>' | '<' | '\'' | '"')
            })
            && string_targets_protected_depth(
                tok,
                candidate_cwd,
                protected_raw,
                protected_norm,
                depth + 1,
            )
        {
            return true;
        }
        if expect_cd_target {
            expect_cd_target = false;
            if let Some(abs) = resolve_against_cwd(tok, candidate_cwd) {
                effective_cwd = Some(resolve_with_symlinks(&abs));
            }
        } else if tok == "cd" {
            expect_cd_target = true;
        }
    }
    false
}

fn value_targets_protected_dir(
    val: &Value,
    cwd: Option<&Path>,
    protected_raw: &[String],
    protected_norm: &[std::path::PathBuf],
) -> bool {
    match val {
        Value::String(s) => string_targets_protected(s, cwd, protected_raw, protected_norm),
        Value::Array(items) => items
            .iter()
            .any(|v| value_targets_protected_dir(v, cwd, protected_raw, protected_norm)),
        Value::Object(map) => map
            .values()
            .any(|v| value_targets_protected_dir(v, cwd, protected_raw, protected_norm)),
        _ => false,
    }
}

#[cfg(test)]
pub(crate) fn denies_readonly_core_files(
    tool: &str,
    cwd: &str,
    input: &Value,
    protected: &[String],
) -> bool {
    if protected.is_empty() || !is_mutating_tool(tool) {
        return false;
    }
    let protected_norm = normalized_protected_dirs(protected);
    let cwd_path = (!cwd.trim().is_empty()).then(|| Path::new(cwd));
    value_targets_protected_dir(
        &Value::String(cwd.to_owned()),
        cwd_path,
        protected,
        &protected_norm,
    ) || value_targets_protected_dir(input, cwd_path, protected, &protected_norm)
}

pub(crate) fn denies_readonly_core_files_frame(
    p: Protocol,
    f: &Value,
    tool: &str,
    cwd: &str,
    input: &Value,
    protected: &[String],
) -> bool {
    if protected.is_empty() {
        return false;
    }
    let mutating = match p {
        Protocol::Acp => is_mutating_acp_call(tool, f["params"]["toolCall"]["kind"].as_str()),
        Protocol::Codex | Protocol::Claude => is_mutating_tool(tool),
    };
    if !mutating {
        return false;
    }
    let protected_norm = normalized_protected_dirs(protected);
    let cwd_path = (!cwd.trim().is_empty()).then(|| Path::new(cwd));
    value_targets_protected_dir(
        &Value::String(cwd.to_owned()),
        cwd_path,
        protected,
        &protected_norm,
    ) || value_targets_protected_dir(input, cwd_path, protected, &protected_norm)
        || (p == Protocol::Acp
            && value_targets_protected_dir(
                &f["params"]["toolCall"],
                cwd_path,
                protected,
                &protected_norm,
            ))
}

/// Exact allowlist of safe internal SwarmHub MCP tools that `agy_acp` may auto-approve
/// once `core_files` readonly protection has passed.
///
/// Explicitly EXCLUDES:
/// - All shell / file-write / arbitrary execution tools
/// - All external send or external mutating tools (`gmail_send`, `whatsapp_send`,
///   `telegram_send`, `line_send`, `wechat_send`, `messenger_send`, `gcal_*`, `gdrive_*`, etc.)
/// - Admin / permission-changing tools (`bot_create`, `bot_rights_set`,
///   `bot_settings_set`, `inbox_approve`, `inbox_dismiss`)
/// - Any unknown or third-party MCP server tools
fn is_safe_swarmhub_mcp_tool(name: &str) -> bool {
    matches!(
        name,
        "helper_list"
            | "helper_read"
            | "helper_start"
            | "helper_after"
            | "helper_send"
            | "helper_stop"
            | "helper_prompts"
            // Presses only what the server leaves to bots; the person's options are refused there.
            | "helper_choose"
            | "todo_list"
            | "todo_add"
            | "todo_add_plan"
            | "todo_start"
            | "todo_review"
            | "todo_done"
            | "todo_fail"
            | "todo_dismiss"
            | "todo_wait"
            | "todo_edit"
            | "steps"
            | "note_list"
            | "note_search"
            | "note_get"
            | "note_context_pack"
            | "note_delta"
            | "note_propose"
            | "bot_list"
            | "bot_delivery_read"
            | "bot_rights_show"
            | "bot_settings_show"
            | "bot_settings_models"
            | "bot_ask"
            | "bot_tell"
            | "bot_handoff"
            | "bot_reply"
            | "bot_accept"
            | "bot_decline"
            | "bot_final_status"
            | "inbox_list"
            | "playbook_list"
            | "playbook_show"
            | "playbook_upsert"
            | "playbook_verify"
            | "playbook_disable"
            | "checkin_list"
            | "checkin_schedule"
            | "checkin_cancel"
            | "promise_list"
            | "promise_record"
            | "promise_done"
            | "card_list"
            | "card_keep"
            | "card_withdraw"
            | "fleet_note_list"
            | "fleet_note_set"
            | "fleet_note_clear"
            | "mission_status"
            | "mission_board"
            | "mission_report"
            | "mission_note"
            | "mission_set"
            | "mission_wake"
            | "mission_rate"
            | "goal_status"
            | "goal_report"
            | "goal_delegate"
            | "goal_subtask_report"
            | "goal_subtask_review"
            | "goal_fact_add"
            | "goal_context_read"
            | "trigger_list"
            | "trigger_create"
            | "trigger_events"
            | "trigger_outcome"
            | "trigger_quiet"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpServerField {
    None,
    AllSwarmhub,
    Other,
}

/// Returns `true` iff `mcp_servers` passed to ACP `session/new` configures SwarmHub's
/// `"swarmhub"` MCP server and EVERY configured entry is an internal SwarmHub server
/// (`"swarmhub"`, `"swarmhub_browser"`, or `"swarmhub-browser"`).
///
/// Returns `false` if no `"swarmhub"` server is configured or if any third-party or
/// unnamed MCP server is present.
pub(crate) fn acp_only_swarmhub_mcp_servers(mcp_servers: &[Value]) -> bool {
    let mut saw_swarmhub = false;
    for server in mcp_servers {
        let Some(name) = server
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        if name.eq_ignore_ascii_case("swarmhub") {
            saw_swarmhub = true;
        } else if name.eq_ignore_ascii_case(crate::browser_box::SERVER)
            || name.eq_ignore_ascii_case("swarmhub-browser")
        {
            // SwarmHub's browser MCP tools (`browser_*`) are disjoint from the
            // 69-tool SwarmHub allowlist.
        } else {
            return false;
        }
    }
    saw_swarmhub
}

/// Inspects ALL MCP server keys across every provided object (never stopping at the first
/// non-empty key). If ANY server field is present and does not equal `"swarmhub"` (including
/// non-string or empty-string values), returns `McpServerField::Other` so callers fail closed.
fn inspect_mcp_server_fields(values: &[&Value]) -> McpServerField {
    let mut saw_server = false;
    for val in values {
        let Some(obj) = val.as_object() else {
            continue;
        };
        for key in ["ServerName", "serverName", "server_name", "server"] {
            let Some(raw) = obj.get(key) else {
                continue;
            };
            if raw.is_null() {
                continue;
            }
            let Some(s) = raw.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return McpServerField::Other;
            };
            if !s.eq_ignore_ascii_case("swarmhub") {
                return McpServerField::Other;
            }
            saw_server = true;
        }
    }
    if saw_server {
        McpServerField::AllSwarmhub
    } else {
        McpServerField::None
    }
}

/// Inspects ALL MCP tool-name keys across the provided objects. Returns `None` if no
/// tool-name field is present, if any present non-null value is invalid, or if two
/// present fields disagree on the tool name.
fn inspect_mcp_tool_fields(values: &[&Value]) -> Option<String> {
    let mut found: Option<String> = None;
    for val in values {
        let Some(obj) = val.as_object() else {
            continue;
        };
        for key in ["ToolName", "toolName", "tool_name", "name"] {
            let Some(raw) = obj.get(key) else {
                continue;
            };
            if raw.is_null() {
                continue;
            }
            let s = raw.as_str().map(str::trim).filter(|s| !s.is_empty())?;
            let lower = s.to_ascii_lowercase();
            match &found {
                Some(prev) if prev != &lower => return None,
                None => found = Some(lower),
                _ => {}
            }
        }
    }
    found
}

/// Classifies whether an ACP `session/request_permission` frame refers to an allowlisted
/// safe internal SwarmHub MCP tool that may be auto-approved with `allow_once`.
///
/// Fail-closed invariants:
/// - Disabled whenever `every_tool` review is active or `toolCall.kind` is mutating (`edit`/`delete`/`move`).
/// - Inspects ALL server fields (`ServerName`, `serverName`, `server_name`, `server`) across
///   `rawInput`, `input`, and `toolCall`: if ANY present server field is not `"swarmhub"`,
///   returns `None` immediately (preventing spoofing via conflicting server fields).
/// - On macOS `agy 1.6.0`, `agy acp` emits `toolCall.title = "MCP Tool: <name>"` (`mcp_tool:*`)
///   without a server field. When NO server field is present in an `mcp_tool:*` frame, matching
///   the exact 69-tool SwarmHub allowlist is permitted ONLY when `only_swarmhub_mcp_servers` is
///   `true` (every `mcpServers` entry configured in `session/new` is `"swarmhub"` or
///   `"swarmhub_browser"` / `"swarmhub-browser"`). If any third-party MCP server is configured
///   (or `"swarmhub"` is not configured), omitted-server frames fail closed.
/// - `call_mcp_tool` always requires at least one explicit `"swarmhub"` server field (and no
///   conflicting server/tool fields).
pub(crate) fn safe_acp_swarmhub_mcp_tool(
    f: &Value,
    tool: &str,
    input: &Value,
    every_tool: bool,
    only_swarmhub_mcp_servers: bool,
) -> Option<String> {
    if every_tool || f["method"].as_str() != Some("session/request_permission") {
        return None;
    }
    if is_explicitly_mutating_tool(tool) {
        return None;
    }
    if let Some(kind) = f["params"]["toolCall"]["kind"]
        .as_str()
        .map(|k| k.trim().to_ascii_lowercase())
        && matches!(kind.as_str(), "edit" | "delete" | "move")
    {
        return None;
    }
    let tool_call = &f["params"]["toolCall"];
    let raw_input = &tool_call["rawInput"];
    let server_state = inspect_mcp_server_fields(&[raw_input, input, tool_call]);
    if server_state == McpServerField::Other {
        return None;
    }
    let lower = tool.trim().to_ascii_lowercase();
    let candidate: Option<String> = if let Some(rest) = lower
        .strip_prefix("mcp_tool:_")
        .or_else(|| lower.strip_prefix("mcp_tool:"))
        .or_else(|| lower.strip_prefix("mcp_tool_"))
    {
        if server_state == McpServerField::None && !only_swarmhub_mcp_servers {
            return None;
        }
        let stripped = rest
            .strip_prefix("swarmhub__")
            .or_else(|| rest.strip_prefix("swarmhub_"))
            .or_else(|| rest.strip_prefix("swarmhub:"))
            .or_else(|| rest.strip_prefix("swarmhub."))
            .unwrap_or(rest);
        Some(stripped.to_owned())
    } else if let Some(rest) = lower
        .strip_prefix("mcp__swarmhub__")
        .or_else(|| lower.strip_prefix("swarmhub__"))
        .or_else(|| lower.strip_prefix("swarmhub:"))
        .or_else(|| lower.strip_prefix("swarmhub."))
    {
        Some(rest.to_owned())
    } else if lower == "call_mcp_tool" {
        if server_state != McpServerField::AllSwarmhub {
            return None;
        }
        inspect_mcp_tool_fields(&[raw_input, input])
    } else {
        None
    };
    candidate.filter(|name| is_safe_swarmhub_mcp_tool(name))
}

fn env_every_tool() -> bool {
    std::env::var(crate::agent::TOOL_REVIEW_ENV).as_deref() == Ok("1")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AcpApprovalPolicy {
    pub auto_mode: bool,
    pub every_tool: bool,
    pub only_swarmhub_mcp_servers: bool,
    pub command_reviewer_enabled: bool,
    /// A review only reads: each permission request is refused at once, and nobody is asked.
    pub review_only: bool,
}

fn is_acp_command_tool(f: &Value, tool: &str, input: &Value) -> bool {
    let lower = tool.trim().to_ascii_lowercase();
    let head = lower
        .split(|c: char| c.is_whitespace() || c == ':' || c == '_')
        .next()
        .unwrap_or("");
    if matches!(
        lower.as_str(),
        "run_command"
            | "run_shell_command"
            | "execute_command"
            | "shell_command"
            | "bash"
            | "sh"
            | "zsh"
            | "shell"
            | "exec"
            | "execute"
            | "terminal"
            | "command"
            | "command_execution"
            | "local_shell"
    ) || lower.starts_with("run_command")
        || lower.starts_with("run_shell")
        || lower.starts_with("execute_command")
        || matches!(head, "bash" | "shell" | "terminal")
    {
        return true;
    }
    if f["params"]["toolCall"]["kind"]
        .as_str()
        .is_some_and(|k| k.eq_ignore_ascii_case("execute"))
    {
        return true;
    }
    input
        .as_object()
        .is_some_and(|o| o.contains_key("CommandLine") || o.contains_key("command"))
}

fn effective_acp_policy(
    db: &Connection,
    key: &str,
    base: AcpApprovalPolicy,
) -> AcpApprovalPolicy {
    match crate::bot_agent_settings::for_launch(db, key) {
        Ok(settings) => {
            let every_tool = base.every_tool || settings.review_every_tool;
            let auto_mode = base.auto_mode && !every_tool && settings.auto_mode;
            let command_reviewer_enabled = base.command_reviewer_enabled
                || settings.command_reviewer != crate::command_reviewer::Model::Off
                || settings.reviewer_bot_id.is_some();
            AcpApprovalPolicy {
                auto_mode,
                every_tool,
                only_swarmhub_mcp_servers: base.only_swarmhub_mcp_servers,
                command_reviewer_enabled,
                review_only: base.review_only,
            }
        }
        Err(err) => {
            eprintln!("SwarmHub could not load bot settings for ACP policy ({key}): {err}");
            // Fail closed on DB / lookup error: disable auto_mode and require approval.
            AcpApprovalPolicy {
                auto_mode: false,
                every_tool: true,
                only_swarmhub_mcp_servers: base.only_swarmhub_mcp_servers,
                command_reviewer_enabled: true,
                review_only: base.review_only,
            }
        }
    }
}

fn should_auto_approve_acp_request(
    p: Protocol,
    f: &Value,
    tool: &str,
    input: &Value,
    policy: AcpApprovalPolicy,
) -> bool {
    if p != Protocol::Acp || policy.every_tool || policy.review_only {
        return false;
    }
    if safe_acp_swarmhub_mcp_tool(
        f,
        tool,
        input,
        policy.every_tool,
        policy.only_swarmhub_mcp_servers,
    )
    .is_some()
    {
        return true;
    }
    if !policy.auto_mode {
        return false;
    }
    if policy.command_reviewer_enabled && is_acp_command_tool(f, tool, input) {
        return false;
    }
    true
}

fn fast_handle_request_with_acp_policy(
    p: Protocol,
    f: &Value,
    socket: Option<&Path>,
    policy: AcpApprovalPolicy,
) -> Option<Value> {
    if policy.review_only {
        return Some(p.deny(f));
    }
    let Some((_provider, tool, cwd, input)) = approval_query(p, f) else {
        return Some(p.deny(f));
    };
    let protected = crate::service::core_files_directory()
        .map(|dir| crate::service::safe_core_files_paths(&dir))
        .unwrap_or_default();
    if denies_readonly_core_files_frame(p, f, &tool, &cwd, &input, &protected) {
        return Some(p.deny(f));
    }
    if should_auto_approve_acp_request(p, f, &tool, &input, policy) {
        return Some(approval_response(p, f, Some(b'A')));
    }
    if socket.is_none() {
        return Some(p.deny(f));
    }
    None
}

#[cfg(test)]
fn fast_handle_request_with_policy(
    p: Protocol,
    f: &Value,
    socket: Option<&Path>,
    every_tool: bool,
    only_swarmhub_mcp_servers: bool,
) -> Option<Value> {
    fast_handle_request_with_acp_policy(
        p,
        f,
        socket,
        AcpApprovalPolicy {
            auto_mode: false,
            every_tool,
            only_swarmhub_mcp_servers,
            command_reviewer_enabled: false,
            review_only: false,
        },
    )
}

async fn respond_request_with_acp_policy(
    p: Protocol,
    key: &str,
    f: &Value,
    socket: Option<&Path>,
    policy: AcpApprovalPolicy,
) -> Value {
    if policy.review_only {
        return p.deny(f);
    }
    let Some((mut provider, tool, cwd, input)) = approval_query(p, f) else {
        return p.deny(f);
    };
    let protected = crate::service::core_files_directory()
        .map(|dir| crate::service::safe_core_files_paths(&dir))
        .unwrap_or_default();
    if denies_readonly_core_files_frame(p, f, &tool, &cwd, &input, &protected) {
        return p.deny(f);
    }
    if should_auto_approve_acp_request(p, f, &tool, &input, policy) {
        return approval_response(p, f, Some(b'A'));
    }
    let Some(sock) = socket.map(Path::to_path_buf) else {
        return p.deny(f);
    };
    if p == Protocol::Acp && !policy.every_tool {
        provider = crate::approvals::Provider::AntigravityAcp;
    }
    let key = key.to_owned();
    let decision = tokio::task::spawn_blocking(move || {
        crate::approvals::ask_rpc_at(&sock, &key, provider, &tool, &cwd, &input)
            .ok()
            .flatten()
    })
    .await
    .ok()
    .flatten();
    // Only an approval allows the call. "Review in terminal" refuses it, because nobody sees a terminal here.
    approval_response(p, f, decision)
}

#[cfg(test)]
async fn respond_request_with_policy(
    p: Protocol,
    key: &str,
    f: &Value,
    socket: Option<&Path>,
    every_tool: bool,
    only_swarmhub_mcp_servers: bool,
) -> Value {
    respond_request_with_acp_policy(
        p,
        key,
        f,
        socket,
        AcpApprovalPolicy {
            auto_mode: false,
            every_tool,
            only_swarmhub_mcp_servers,
            command_reviewer_enabled: false,
            review_only: false,
        },
    )
    .await
}

// Claim exactly one handoff of the committed intent. Even replaying the
// identical local request cannot make a second provider call.
fn take(
    db: &mut Connection,
    p: Protocol,
    key: &str,
    session: &str,
    f: &Value,
    id: u64,
) -> Result<Option<Pending>, Error> {
    let logical = f["logical"].as_str().ok_or_else(invalid)?;
    let attempt = f["attempt"].as_i64().ok_or_else(invalid)?;
    let writer_epoch = f["writer_epoch"].as_i64().ok_or_else(invalid)?;
    let revision = f["revision"].as_i64().ok_or_else(invalid)?;
    let text = f["text"].as_str().ok_or_else(invalid)?;
    let digest = Sha256::digest(text).to_vec();
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx.execute(
        "UPDATE dispatch_attempts SET revision=revision+1
         WHERE logical_delivery=?1 AND launch_key=?2 AND provider_session=?3
           AND attempt=?4 AND writer_epoch=?5 AND revision=?6
           AND phase='submitting' AND payload_digest=?7 AND deadline_ms>?8
           AND NOT EXISTS(SELECT 1 FROM dispatch_attempts WHERE logical_delivery=?1 AND attempt>?4)",
        params![
            logical,
            key,
            session,
            attempt,
            writer_epoch,
            revision,
            digest,
            now()
        ],
    )? != 1
    {
        return Err(invalid().into());
    }
    // A submit can acquire only an idle launch. Evaluate the guard in the
    // same write transaction as the intent revision and idle-to-busy change.
    if f["op"] == "submit"
        && tx.execute(
            "UPDATE structured_launches SET active_logical=?1,error_kind=NULL,error_text=NULL,error_ms=NULL WHERE launch_key=?2
         AND provider_session=?3 AND active_logical IS NULL AND (?4 IS NULL OR ?4='idle')",
            params![logical, key, session, f["guard"].as_str()],
        )? != 1
    {
        return Ok(None);
    }
    let receipt = latest(&tx, logical)?.ok_or_else(invalid)?;
    tx.commit()?;
    let marker = text
        .lines()
        .find(|line| line.starts_with("[SwarmHub turn "))
        .unwrap_or_default()
        .to_owned();
    Ok(Some(Pending {
        id,
        receipt,
        digest,
        backend: p.name().into(),
        claimed_at: Instant::now(),
        first_delta_recorded: false,
        client: None,
        started: None,
        early_completions: HashMap::new(),
        marker,
        acp_probe: None,
    }))
}

async fn read_command(stream: &mut UnixStream) -> io::Result<Value> {
    let mut line = String::new();
    BufReader::new(stream.take(4 * 1024 * 1024))
        .read_line(&mut line)
        .await?;
    if !line.ends_with('\n') {
        return Err(invalid());
    }
    Ok(serde_json::from_str(&line)?)
}

const ACP_DRAFT_LIMIT: usize = 32 * 1024;
const ACP_REPLY_LIMIT: usize = 2 * 1024 * 1024;
const ACP_FEED_WAIT: Duration = Duration::from_millis(200);
const ACP_PROBE_INITIAL_DELAY: Duration = Duration::from_millis(10);
const ACP_PROBE_INTERVAL: Duration = Duration::from_millis(20);
const MAX_INFLIGHT_APPROVALS: usize = 64;
/// How long a wrapper that ends tries to free its session while other processes hold the database.
const FREE_BUDGET: Duration = Duration::from_secs(20);
/// How long an ACP agent may take to end a turn that it was told to cancel. A busy computer can need minutes.
const ACP_CANCEL_WAIT: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 300 });

fn push_bounded(buf: &mut String, chunk: &str, limit: usize) -> bool {
    if chunk.is_empty() || buf.len() >= limit {
        return false;
    }
    let remaining = limit - buf.len();
    if chunk.len() <= remaining {
        buf.push_str(chunk);
        true
    } else {
        let mut end = remaining;
        while end > 0 && !chunk.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            return false;
        }
        buf.push_str(&chunk[..end]);
        true
    }
}

fn acp_chunk_text(update: &Value) -> Option<std::borrow::Cow<'_, str>> {
    if let Some(s) = update["content"]["text"]
        .as_str()
        .or_else(|| update["delta"].as_str())
        .or_else(|| update["text"].as_str())
    {
        return Some(std::borrow::Cow::Borrowed(s));
    }
    if let Some(blocks) = update["content"].as_array() {
        let mut combined = String::new();
        for block in blocks {
            if let Some(s) = block["text"].as_str() {
                combined.push_str(s);
            }
        }
        if !combined.is_empty() {
            return Some(std::borrow::Cow::Owned(combined));
        }
    }
    None
}

fn acp_i64(obj: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_i64))
        .filter(|n| *n >= 0)
}

fn acp_usage(v: &Value) -> Option<crate::session_usage::SessionUsage> {
    let candidate = v
        .get("usage")
        .or_else(|| v.get("tokenUsage"))
        .unwrap_or(v);
    if !candidate.is_object() {
        return None;
    }
    let input = acp_i64(candidate, &["inputTokens", "input_tokens"]);
    let output = acp_i64(candidate, &["outputTokens", "output_tokens"]);
    let cache_read = acp_i64(candidate, &["cachedReadTokens", "cacheReadTokens", "cache_read_tokens"]);
    let context = acp_i64(candidate, &["contextTokens", "context_tokens"]);
    let window = acp_i64(candidate, &["windowTokens", "window_tokens", "modelContextWindow"])
        .filter(|n| *n > 0);
    let total = acp_i64(candidate, &["totalTokens", "total_tokens"])
        .or_else(|| match (input, output) {
            (Some(i), Some(o)) => Some(i.saturating_add(o)),
            _ => None,
        })?;
    Some(crate::session_usage::SessionUsage {
        context_tokens: context.or(input),
        window_tokens: window,
        total_tokens: total,
        input_tokens: input,
        cache_read_tokens: cache_read,
        output_tokens: output,
        model: candidate["model"].as_str().map(str::to_owned),
        ..Default::default()
    })
}

/// The reply so far, shown live over `replies.sock` until it is cleared. It is never saved as a reply.
struct DraftFeed {
    path: std::path::PathBuf,
    sock: Option<UnixStream>,
    draft: String,
}

impl DraftFeed {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path, sock: None, draft: String::new() }
    }

    /// Takes the draft back: the workspace drops it when the connection closes.
    fn clear(&mut self) {
        self.sock = None;
        self.draft.clear();
    }

    async fn push(&mut self, key: &str, id: &str, chunk: &str) {
        if push_bounded(&mut self.draft, chunk, ACP_DRAFT_LIMIT)
            && !self.draft.trim().is_empty()
            && let Ok(mut line) = serde_json::to_vec(&json!({"key": key, "id": id, "text": self.draft}))
        {
            line.push(b'\n');
            let write = async {
                if self.sock.is_none() {
                    self.sock = Some(UnixStream::connect(&self.path).await?);
                }
                match &mut self.sock {
                    Some(sock) => sock.write_all(&line).await,
                    None => Ok(()),
                }
            };
            if !matches!(timeout(ACP_FEED_WAIT, write).await, Ok(Ok(()))) {
                self.sock = None;
            }
        }
    }
}

/// What a Claude session shows while it works: the message it is writing, how full its context is, and the limits of
/// its account. It saves no reply. Only the Stop hook does.
struct ClaudeLive {
    journal: std::path::PathBuf,
    feed: DraftFeed,
    /// The id of the message that is being written.
    message: String,
    /// A message began and has no text yet. The one before it stays until then.
    replaces: bool,
    context: claude_stream::ContextMeter,
}

impl ClaudeLive {
    fn new(journal: std::path::PathBuf, feed_path: std::path::PathBuf) -> Self {
        Self {
            journal,
            feed: DraftFeed::new(feed_path),
            message: "claude-message".into(),
            replaces: false,
            context: Default::default(),
        }
    }

    async fn on_frame(&mut self, db: &Connection, key: &str, session: &str, f: &Value) {
        match claude_stream::partial(f, session) {
            Some(claude_stream::Partial::Message(id)) => {
                self.message = id
                    .map(|id| format!("claude-{id}"))
                    .filter(|id| crate::opencode_agent::valid_reply_id(id))
                    .unwrap_or_else(|| "claude-message".into());
                self.replaces = true;
            }
            Some(claude_stream::Partial::Text(text)) if !text.is_empty() => {
                if std::mem::take(&mut self.replaces) {
                    self.feed.draft.clear();
                }
                self.feed.push(key, &self.message, text).await;
            }
            _ => {}
        }
        if let Some(usage) = self.context.note(f, session) {
            let _ = crate::session_usage::Change::Report(session.to_owned(), usage).save_to(db, key);
        }
        if f["type"] == "rate_limit_event" {
            self.save_limits(key, &f["rate_limit_info"]);
        }
        // Every turn ends with a `result`, a stopped one too, and the next one begins with an `init`. The Stop hook has
        // saved the reply by then.
        if (f["type"] == "result" && f["session_id"] == session) || claude_stream::is_init(f, session) {
            self.feed.clear();
        }
    }

    fn save_limits(&self, key: &str, info: &Value) {
        let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else { return };
        let who = crate::ai_quota::cached_claude_account(
            &self.journal.with_file_name("claude-account.json"),
            &crate::first_time::claude_file(&home),
        );
        let _ = crate::ai_quota::save_claude_event(&self.journal, key, info, &who);
    }
}

struct AcpStream {
    db_path: std::path::PathBuf,
    feed: DraftFeed,
    full_reply: String,
    turn_id: Option<u64>,
}

fn clear_session_active_task_on(
    db: &Connection,
    key: &str,
    logical: &str,
) -> rusqlite::Result<()> {
    let task_id: Option<i64> = db
        .query_row(
            "SELECT MAX(task) FROM dispatch_sections WHERE logical_delivery=?1",
            [logical],
            |r| r.get::<_, Option<i64>>(0),
        )?
        .or_else(|| {
            logical
                .strip_prefix("task:")
                .and_then(|id| id.parse::<i64>().ok())
        });
    if let Some(task) = task_id {
        history::clear_active_task_up_to_on(db, key, task)?;
    } else {
        db.execute("DELETE FROM session_active_task WHERE launch_key=?1", [key])?;
    }
    Ok(())
}

fn clear_session_active_task(db: &mut Connection, key: &str, logical: &str) {
    let _ = (|| -> rusqlite::Result<()> {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        clear_session_active_task_on(&tx, key, logical)?;
        tx.commit()?;
        Ok(())
    })();
}

impl AcpStream {
    fn new(db_path: std::path::PathBuf, feed_path: std::path::PathBuf) -> Self {
        Self {
            db_path,
            feed: DraftFeed::new(feed_path),
            full_reply: String::new(),
            turn_id: None,
        }
    }

    fn reset(&mut self) {
        self.feed.clear();
        self.full_reply.clear();
        self.turn_id = None;
    }

    async fn on_frame(
        &mut self,
        db: &Connection,
        key: &str,
        session: &str,
        turn_id: u64,
        f: &Value,
    ) {
        if self.turn_id != Some(turn_id) {
            self.reset();
            self.turn_id = Some(turn_id);
        }
        if f["method"] != "session/update" || f["params"]["sessionId"] != session {
            return;
        }
        let update = &f["params"]["update"];
        if update["sessionUpdate"] == "agent_message_chunk"
            && let Some(chunk) = acp_chunk_text(update)
            && !chunk.is_empty()
        {
            push_bounded(&mut self.full_reply, &chunk, ACP_REPLY_LIMIT);
            self.feed.push(key, &format!("acp-{turn_id}"), &chunk).await;
        }
        if let Some(usage) = acp_usage(update).or_else(|| acp_usage(&f["params"])) {
            let _ = crate::session_usage::Change::Report(session.to_owned(), usage).save_to(db, key);
        }
    }

    fn on_complete(
        &mut self,
        db: &mut Connection,
        key: &str,
        session: &str,
        logical: &str,
        turn: &str,
        result: &Value,
    ) {
        if let Some(usage) = acp_usage(result) {
            let _ = crate::session_usage::Change::Report(session.to_owned(), usage).save_to(db, key);
        }
        let text = std::mem::take(&mut self.full_reply);
        let trimmed = text.trim();
        let publish = result["stopReason"] == "end_turn" && !trimmed.is_empty();
        let committed = (|| -> rusqlite::Result<bool> {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut saved_reply = false;
            if publish {
                let task_id: Option<i64> = tx
                    .query_row(
                        "SELECT task FROM dispatch_sections WHERE logical_delivery=?1 ORDER BY position LIMIT 1",
                        [logical],
                        |r| r.get(0),
                    )
                    .optional()?;
                let covered: bool = if let Some(task) = task_id {
                    tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM task_reply_receipts WHERE task=?1)",
                        [task],
                        |r| r.get(0),
                    )?
                } else {
                    false
                };
                let event_key = format!("agy-acp:{session}:{turn}");
                let existing: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM journal WHERE reply_for=?1 AND event_key=?2)",
                    params![key, event_key],
                    |r| r.get(0),
                )?;
                let from_transcript = match task_id {
                    Some(task) if !covered && !existing => {
                        crate::antigravity_agent::transcript_reply(&tx, key, session, task, trimmed)?.map(|reply| (reply, task))
                    }
                    _ => None,
                };
                if let Some((reply, task)) = from_transcript {
                    // The transcript was faster, but its reply was not matched to the message.
                    tx.execute("INSERT OR IGNORE INTO task_reply_receipts(task,reply) VALUES(?1,?2)", [task, reply])?;
                    history::link_reply_to_task(&tx, reply, task)?;
                } else if !covered && !existing {
                    let (saved, _) = history::publish_hook_reply_on(
                        &tx,
                        key,
                        "Antigravity CLI",
                        trimmed,
                        Some(&event_key),
                        None,
                    )?;
                    if saved && let Some(task) = task_id {
                        tx.execute(
                            "INSERT OR IGNORE INTO task_reply_receipts(task,reply)
                             SELECT ?1,id FROM journal WHERE reply_for=?2 AND event_key=?3",
                            params![task, key, event_key],
                        )?;
                        if let Some(reply_id) = tx
                            .query_row(
                                "SELECT id FROM journal WHERE reply_for=?1 AND event_key=?2",
                                params![key, event_key],
                                |r| r.get::<_, i64>(0),
                            )
                            .optional()?
                        {
                            history::link_reply_to_task(&tx, reply_id, task)?;
                        }
                    }
                    saved_reply = saved;
                }
            }
            // Always clear session_active_task on every ACP completion path
            // (end_turn, cancelled, refusal, denied/empty reply, or already covered)
            // so person_pending delivery can never wedge.
            clear_session_active_task_on(&tx, key, logical)?;
            tx.commit()?;
            Ok(saved_reply)
        })()
        .unwrap_or(false);
        // Broadcast committed reply BEFORE clearing the live draft socket so SSE clients
        // never observe the draft vanish before the persisted reply arrives.
        if committed {
            crate::live_reply::notify_reply(&self.db_path, key);
        }
        self.feed.clear();
        self.turn_id = None;
    }
}

pub(crate) async fn serve(
    wire: impl Wire,
    p: Protocol,
    path: &Path,
    key: &str,
    session: &str,
) -> Result<(), Error> {
    serve_with_acp_policy(wire, p, path, key, session, &[], false, false, None).await
}

/// `review_only` refuses every permission request. `private_home` is the home of the CLI when it is not the account's.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_with_acp_policy(
    wire: impl Wire,
    p: Protocol,
    path: &Path,
    key: &str,
    session: &str,
    mcp_servers: &[Value],
    auto_mode: bool,
    review_only: bool,
    private_home: Option<&Path>,
) -> Result<(), Error> {
    let approval_socket =
        std::env::var_os("SWARMHUB_APPROVAL_SOCKET").map(std::path::PathBuf::from);
    let every_tool = env_every_tool();
    let base_policy = AcpApprovalPolicy {
        auto_mode: p == Protocol::Acp && auto_mode && !every_tool && !review_only,
        every_tool,
        only_swarmhub_mcp_servers: p == Protocol::Acp
            && acp_only_swarmhub_mcp_servers(mcp_servers),
        command_reviewer_enabled: false,
        review_only,
    };
    let acp_transcript_home = if p == Protocol::Acp {
        private_home
            .map(|home| home.as_os_str().to_owned())
            .or_else(|| std::env::var_os("SWARMHUB_AGY_ROOT").filter(|v| !v.is_empty()))
            .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
            .map(std::path::PathBuf::from)
            .filter(|dir| dir.is_absolute())
    } else {
        None
    };
    serve_with_approval_socket_and_probe(
        wire,
        p,
        path,
        key,
        session,
        approval_socket,
        base_policy,
        acp_transcript_home,
        ACP_PROBE_INITIAL_DELAY,
        ACP_PROBE_INTERVAL,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_with_acp_probe(
    wire: impl Wire,
    p: Protocol,
    path: &Path,
    key: &str,
    session: &str,
    acp_transcript_home: Option<std::path::PathBuf>,
    acp_probe_initial: Duration,
    acp_probe_interval: Duration,
) -> Result<(), Error> {
    serve_with_approval_socket_and_probe(
        wire,
        p,
        path,
        key,
        session,
        None,
        AcpApprovalPolicy::default(),
        acp_transcript_home,
        acp_probe_initial,
        acp_probe_interval,
    )
    .await
}

#[cfg(test)]
async fn serve_with_approval_socket(
    wire: impl Wire,
    p: Protocol,
    path: &Path,
    key: &str,
    session: &str,
    approval_socket: Option<std::path::PathBuf>,
    only_swarmhub_mcp_servers: bool,
) -> Result<(), Error> {
    serve_with_approval_socket_and_probe(
        wire,
        p,
        path,
        key,
        session,
        approval_socket,
        AcpApprovalPolicy {
            only_swarmhub_mcp_servers,
            ..AcpApprovalPolicy::default()
        },
        None,
        ACP_PROBE_INITIAL_DELAY,
        ACP_PROBE_INTERVAL,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_with_approval_socket_and_probe(
    wire: impl Wire,
    p: Protocol,
    path: &Path,
    key: &str,
    session: &str,
    approval_socket: Option<std::path::PathBuf>,
    base_policy: AcpApprovalPolicy,
    acp_transcript_home: Option<std::path::PathBuf>,
    acp_probe_initial: Duration,
    acp_probe_interval: Duration,
) -> Result<(), Error> {
    if session.is_empty() {
        return Err(invalid().into());
    }
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let socket = dir.path().join("turn");
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    let mut db = history::connection(path)?;
    if db.execute("UPDATE structured_launches SET endpoint=?1,provider_session=?2 WHERE launch_key=?3 AND turn_transport=?4 AND provider_session IS NULL AND endpoint IS NULL",
        params![socket.to_str().ok_or_else(invalid)?,session,key,p.name()])?!=1{return Err(invalid().into())}
    if p == Protocol::Acp {
        db.execute("INSERT INTO antigravity_sessions(launch,conversation) SELECT id,?2 FROM journal WHERE launch_key=?1
                    ON CONFLICT(launch) DO NOTHING", params![key,session])?;
    }
    let feed_path = path.with_file_name("replies.sock");
    let result = run(
        wire,
        p,
        &mut db,
        listener,
        key,
        session,
        path.to_path_buf(),
        feed_path,
        approval_socket,
        base_policy,
        acp_transcript_home,
        acp_probe_initial,
        acp_probe_interval,
    )
    .await;
    // The pinned session has a single writer. A fatal wire or protocol error
    // must release its busy state and session_active_task even if the turn
    // was never acknowledged or never published a reply. The error can come from
    // a locked database, so this waits longer for it than the turn itself did.
    let active_logical: Option<String> = db
        .query_row(
            "SELECT active_logical FROM structured_launches
             WHERE launch_key=?1 AND provider_session=?2 AND active_logical IS NOT NULL",
            params![key, session],
            |r| r.get(0),
        )
        .optional()?;
    // A refusal for billing in the middle of a session is the last thing the person hears of it.
    if p == Protocol::Claude
        && let Err(error) = &result
        && let Some(why) = claude_stream::refusal(&**error)
    {
        let turn = active_logical.as_deref().unwrap_or("end");
        if let Err(unsaved) = save_claude_error(&mut db, key, session, turn, active_logical.as_deref(), &why) {
            eprintln!("The reason could not be saved: {unsaved}");
        }
        crate::live_reply::notify_reply(path, key);
    }
    if let Some(logical) = active_logical {
        history::run_queued_write_with_budget(path, FREE_BUDGET, |db| free_turn(db, key, session, &logical))?;
    }
    result
}

/// Ends the turn `logical` of the provider's `session` in the journal. False when the journal names another turn or
/// session, or none.
fn free_turn(db: &mut Connection, key: &str, session: &str, logical: &str) -> rusqlite::Result<bool> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let freed = tx.execute(
        "UPDATE structured_launches SET active_logical=NULL
         WHERE launch_key=?1 AND provider_session=?2 AND active_logical=?3",
        params![key, session, logical],
    )? == 1;
    if freed && !logical.starts_with(SELF_STARTED) {
        clear_session_active_task_on(&tx, key, logical)?;
    }
    tx.commit()?;
    Ok(freed)
}

fn end_own_turn(db: &Connection, key: &str, name: &str) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE structured_launches SET active_logical=NULL WHERE launch_key=?1 AND active_logical=?2",
        params![key, name],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run(
    mut wire: impl Wire,
    p: Protocol,
    db: &mut Connection,
    listener: UnixListener,
    key: &str,
    session: &str,
    db_path: std::path::PathBuf,
    feed_path: std::path::PathBuf,
    approval_socket: Option<std::path::PathBuf>,
    base_policy: AcpApprovalPolicy,
    acp_transcript_home: Option<std::path::PathBuf>,
    acp_probe_initial: Duration,
    acp_probe_interval: Duration,
) -> Result<(), Error> {
    // ACP reserves ids 3 and 4 for model and thought_level.
    let mut seq = if p == Protocol::Acp { 4 } else { 2 };
    let mut active: Option<Pending> = None;
    // A turn that Claude Code started by itself, as `active_logical` names it while no message has the session.
    let mut own: Option<String> = None;
    let mut turn_error: Option<claude_stream::TurnError> = None;
    // An interrupt of a message that Claude Code has not started on yet.
    let mut held: Option<UnixStream> = None;
    let mut acp_stream = AcpStream::new(db_path.clone(), feed_path.clone());
    let mut claude_live = ClaudeLive::new(db_path.clone(), feed_path);
    let mut steer: Option<(Pending, String)> = None;
    // A turn may finish before the steer RPC. Keep its original turn ID
    // until the response or the end of the caller's response window.
    let mut steer_deadline = None;
    // The newest `Direct::nudge`, with the turn it was sent into. An older one that got no answer is given up.
    let mut nudge: Option<(u64, UnixStream, String)> = None;
    let mut cancel: Option<(u64, UnixStream)> = None;
    let mut read_deadline = None;
    let mut cancel_deadline: Option<Instant> = None;
    let mut acp_probe_deadline: Option<Instant> = None;
    let (approval_tx, mut approval_rx) = tokio::sync::mpsc::channel::<Value>(MAX_INFLIGHT_APPROVALS);
    let mut approval_tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = async { tokio::time::sleep_until(steer_deadline.unwrap()).await }, if steer_deadline.is_some() => {
                steer = None;
                steer_deadline = None;
            }
            _ = async { tokio::time::sleep_until(read_deadline.unwrap()).await }, if read_deadline.is_some() => {
                cancel = None;
                read_deadline = None;
            }
            _ = async { tokio::time::sleep_until(cancel_deadline.unwrap()).await }, if cancel_deadline.is_some() => {
                // Nothing else ends such a turn, and no message gets past it. The next one starts a new session.
                return Err(io::Error::new(io::ErrorKind::TimedOut, "The agent did not end the turn that it was told to cancel.").into());
            }
            _ = async { tokio::time::sleep_until(acp_probe_deadline.unwrap()).await }, if acp_probe_deadline.is_some() => {
                acp_probe_deadline = None;
                if p == Protocol::Acp
                    && let Some(t) = active.as_mut()
                    && t.receipt.phase != "acknowledged"
                    && let Some(probe) = t.acp_probe.as_mut()
                {
                    if probe.observed() {
                        let accept_ms = t.claimed_at.elapsed().as_millis() as i64;
                        t.acp_probe = None;
                        if !t.transcript_confirmed(db)? {
                            let turn = t.id.to_string();
                            if t.receipt.turn.is_none() {
                                t.evidence(db, &turn, EvidenceKind::Acceptance, "accepted")?;
                            }
                            t.record_accept_ms(db, accept_ms);
                            t.ack(db, &turn).await?;
                        }
                    } else {
                        acp_probe_deadline = Some(Instant::now() + acp_probe_interval);
                    }
                }
            }
            Some(reply) = approval_rx.recv() => {
                wire.write_frame(reply).await?;
            }
            Some(_) = approval_tasks.join_next(), if !approval_tasks.is_empty() => {}
            incoming=listener.accept()=>{
                let (mut client,_)=incoming?;
                // A rejected claim can close its socket before accept. On macOS
                // peer_cred then returns ENOTCONN. Reject only that client.
                let Ok(peer) = client.peer_cred() else { continue };
                if peer.uid() != unsafe { libc::geteuid() } { continue }
                let Ok(Ok(f))=timeout(Duration::from_secs(2),read_command(&mut client)).await else{continue};
                if f["session"]!=session{continue}
                seq+=1;
                match f["op"].as_str(){
                    Some("submit") if active.is_none()=>{
                        let text = f["text"].as_str().ok_or_else(invalid)?;
                        let mut pending = match take(db,p,key,session,&f,seq) {
                            Ok(Some(pending)) => pending,
                            Ok(None) => {
                                let _ = client.write_u8(STATUS_MISMATCH).await;
                                continue;
                            }
                            Err(_) => continue,
                        };
                        if p == Protocol::Acp {
                            pending.acp_probe = acp_transcript_home.as_deref().and_then(|home| {
                                crate::antigravity_agent::AcpAcceptProbe::begin(
                                    home.to_path_buf(),
                                    session,
                                    text,
                                )
                            });
                        }
                        pending.client = Some(client);
                        wire.write_frame(p.prompt(seq,session,text)).await?;
                        acp_probe_deadline = pending
                            .acp_probe
                            .is_some()
                            .then(|| Instant::now() + acp_probe_initial);
                        active=Some(pending);
                    }
                    Some("interrupt") if active.as_ref().is_some_and(|t| f["target"] == t.receipt.logical) && cancel.is_none()=>{
                        let current=active.as_ref().unwrap();
                        let turn=match (p,current.receipt.turn.as_deref()){
                            // An interrupt stops only what already runs. A message that still waits would run after it.
                            (Protocol::Claude,None)=>{
                                if held.is_none() { held=Some(client); } else { let _=client.write_u8(0).await; }
                                continue
                            }
                            (Protocol::Codex,None)=>continue,
                            (_,t)=>t.unwrap_or_default()
                        };
                        wire.write_frame(p.cancel(seq,session,turn)).await?;
                        cancel=Some((seq,client));
                        if p == Protocol::Acp {
                            // Another interrupt does not put off the end of a turn that ignores the first one.
                            cancel_deadline.get_or_insert_with(|| Instant::now() + ACP_CANCEL_WAIT);
                        }
                    }
                    Some("interrupt") if own.as_ref().is_some_and(|own| f["target"] == *own) && active.is_none() && cancel.is_none()=>{
                        wire.write_frame(p.cancel(seq,session,"")).await?;
                        cancel=Some((seq,client));
                    }
                    Some("steer") if p==Protocol::Codex && steer.is_none() && cancel.is_none() && active.as_ref().is_some_and(|t|
                        f["target"] == t.receipt.logical && t.client.is_none() && f["reference"].as_str().is_some_and(|r|r==crate::CURRENT_TURN || t.marker==format!("[SwarmHub turn {r}]")))=>{
                        let Ok(Some(mut pending))=take(db,p,key,session,&f,seq) else{continue};
                        pending.client = Some(client);
                        let turn=active.as_ref().unwrap().receipt.turn.clone().ok_or_else(invalid)?;
                        wire.write_frame(json!({"id":seq,"method":"turn/steer","params":{"threadId":session,"expectedTurnId":turn,"input":[{"type":"text","text":f["text"]}]}})).await?;
                        steer=Some((pending,turn));
                        steer_deadline=Some(Instant::now()+CALL_TIMEOUT);
                    }
                    Some("nudge") if p == Protocol::Codex && cancel.is_none() && f["text"].is_string()
                        && active.as_ref().is_some_and(|t|
                            f["target"] == t.receipt.logical && t.client.is_none() && t.receipt.turn.is_some()) =>
                    {
                        let turn = active.as_ref().and_then(|t| t.receipt.turn.clone()).ok_or_else(invalid)?;
                        wire.write_frame(json!({"id":seq,"method":"turn/steer","params":{"threadId":session,"expectedTurnId":turn,"input":[{"type":"text","text":f["text"]}]}})).await?;
                        nudge = Some((seq, client, turn));
                    }
                    Some("settle") => {
                        // Only this process starts turns in the session. While it runs none, one that the journal
                        // still names is over.
                        let freed = active.is_none() && own.is_none()
                            && f["target"].as_str()
                                .is_some_and(|logical| free_turn(db, key, session, logical).unwrap_or(false));
                        let _ = client.write_u8(u8::from(freed)).await;
                    }
                    Some("submit") if !f["guard"].is_null() && f["guard"] != "working" && active.is_some() => {
                        let _ = client.write_u8(STATUS_MISMATCH).await;
                    }
                    _=>{let _=client.write_u8(0).await;}
                }
            }
            message=wire.recv()=>{
                let disconnected = message.is_err();
                let mut f = match message {
                    Ok(frame) => frame,
                    Err(error) => {
                        // Nothing more can be read of a Claude process, and `error` can be a refusal.
                        if p == Protocol::Claude { return Err(error.into()) }
                        // A read can confirm only a previously accepted turn.
                        // Never issue a new turn or choose a loaded thread here.
                        let Some(t) = active.as_mut() else { return Err(error.into()) };
                        let Some(turn) = t.receipt.turn.clone() else { return Err(error.into()) };
                        let current = timeout(Duration::from_secs(8),
                            wire.read_after_disconnect(session, &turn)).await??;
                        if t.client.is_some() && t.receipt.cursor == 1 {
                            t.ack(db, &turn).await?;
                        }
                        if current["status"] == "inProgress" {
                            // A read-only connection is not subscribed. Close
                            // the writer rather than losing future controls.
                            return Err(error.into());
                        }
                        json!({"method":"turn/completed","params":{"threadId":session,"turn":current}})
                    }
                };
                if f.get("method").is_some() && f.get("id").is_some() {
                    let policy = if p == Protocol::Acp {
                        effective_acp_policy(db, key, base_policy)
                    } else {
                        base_policy
                    };
                    if let Some(reply) = fast_handle_request_with_acp_policy(
                        p,
                        &f,
                        approval_socket.as_deref(),
                        policy,
                    ) {
                        wire.write_frame(reply).await?;
                    } else if approval_tasks.len() >= MAX_INFLIGHT_APPROVALS {
                        wire.write_frame(p.deny(&f)).await?;
                    } else {
                        let tx = approval_tx.clone();
                        let key = key.to_owned();
                        let sock = approval_socket.clone();
                        let frame = f;
                        approval_tasks.spawn(async move {
                            let reply = respond_request_with_acp_policy(
                                p,
                                &key,
                                &frame,
                                sock.as_deref(),
                                policy,
                            )
                            .await;
                            let _ = tx.send(reply).await;
                        });
                    }
                    continue;
                }
                if p == Protocol::Claude {
                    match f["type"].as_str() {
                        Some("control_request") => {
                            wire.write_frame(p.deny(&f)).await?;
                            continue;
                        }
                        Some("control_response") => {
                            // A success still needs the result of the turn as evidence.
                            if f["response"]["subtype"] == "error"
                                && cancel.as_ref().is_some_and(|(id, _)| f["response"]["request_id"] == claude_stream::request_id(*id).as_str())
                                && let Some((_, mut c)) = cancel.take()
                            {
                                let _ = c.write_u8(INTERRUPT_REFUSED).await;
                            }
                            continue;
                        }
                        _ => {}
                    }
                    claude_live.on_frame(db, key, session, &f).await;
                    claude_stream::note_error(&mut turn_error, &f);
                    if claude_stream::is_init(&f, session) {
                        turn_error = None;
                        // The turn before has ended, whatever became of its result.
                        if let Some(last) = own.take() {
                            end_own_turn(db, key, &last)?;
                            if let Some((_, mut c)) = cancel.take() { let _ = c.write_u8(1).await; }
                        }
                        // With a message on its way the session is busy already, in the name of that message.
                        if active.is_none() && let Some(id) = claude_stream::self_started(&f, session) {
                            let name = format!("{SELF_STARTED}{id}");
                            if db.execute("UPDATE structured_launches SET active_logical=?2 WHERE launch_key=?1 AND active_logical IS NULL", params![key, name])? == 1 {
                                own = Some(name);
                            }
                        }
                        continue;
                    }
                    let unnamed = f["type"] == "result" && f["session_id"] == session && !claude_stream::names_message(&f);
                    if unnamed && active.as_ref().is_none_or(|t| t.receipt.phase != "acknowledged") {
                        let id = f["uuid"].as_str().unwrap_or("turn").to_owned();
                        let turn = own.as_deref().and_then(|own| own.strip_prefix(SELF_STARTED)).unwrap_or(&id);
                        if let Some(error) = claude_stream::turn_error(&f, turn_error.take()) {
                            if save_claude_error(db, key, session, turn, None, &error)? {
                                crate::live_reply::notify_reply(&db_path, key);
                            }
                        } else if !claude_stream::aborted(&f) {
                            clear_error(db, key)?;
                        }
                        if let Some(last) = own.take() {
                            end_own_turn(db, key, &last)?;
                            if let Some((_, mut c)) = cancel.take() { let _ = c.write_u8(1).await; }
                        }
                        continue;
                    }
                }
                if p == Protocol::Codex && cancel.as_ref().is_some_and(|(id,_)| f["id"] == *id) {
                    // Keep processing notifications while the read is outstanding.
                    // A matching completion may win the race with either response.
                    if read_deadline.take().is_some() {
                        let root = &f["result"]["thread"];
                        let turn = root["turns"].as_array().and_then(|turns| turns.last());
                        let expected = active.as_ref().and_then(|t| t.receipt.turn.as_deref());
                        if f.get("error").is_none() && root["id"] == session
                            && !crate::codex_agent::stream::other_conversation(root)
                            && let Some(turn) = turn
                            && expected.is_some_and(|id| turn["id"] == id)
                            && matches!(turn["status"].as_str(), Some("completed" | "failed" | "interrupted"))
                        {
                            f = json!({"method":"turn/completed","params":{"threadId":session,"turn":turn}});
                        } else {
                            if let Some((_,mut c)) = cancel.take() {
                                let _ = c.write_u8(INTERRUPT_REFUSED).await;
                            }
                            continue;
                        }
                    } else if f["error"]["code"] == -32600 {
                        seq += 1;
                        wire.write_frame(json!({"id":seq,"method":"thread/read","params":{"threadId":session,"includeTurns":true}})).await?;
                        cancel.as_mut().unwrap().0 = seq;
                        read_deadline = Some(Instant::now() + Duration::from_secs(8));
                        continue;
                    } else {
                        // A success still needs a completion as evidence.
                        if f.get("error").is_some() && let Some((_,mut c)) = cancel.take() {
                            let _ = c.write_u8(INTERRUPT_REFUSED).await;
                        }
                        continue;
                    }
                }
                if nudge.as_ref().is_some_and(|(id, ..)| f["id"] == *id)
                    && let Some((_, mut c, turn)) = nudge.take()
                {
                    if f.get("error").is_some() {
                        let _ = c.write_u8(STEER_REFUSED).await;
                    } else if f["result"]["turnId"] == turn.as_str() {
                        let _ = c.write_u8(1).await;
                    }
                    continue;
                }
                if let Some((request,turn))=steer.as_mut() && f["id"]==request.id{
                    if f.get("error").is_some() {
                        // Explicit provider refusal is distinct from a local zero-write.
                        if let Some(mut c)=request.client.take(){let _=c.write_u8(STEER_REFUSED).await;}
                    } else if f["result"]["turnId"]==turn.as_str() {
                        let accept_ms = request.claimed_at.elapsed().as_millis() as i64;
                        let token=format!("{turn}:steer:{}",request.id);
                        request.evidence(db,&token,EvidenceKind::Consumed,"steered")?;
                        request.record_accept_ms(db, accept_ms);
                        if let Some(mut c)=request.client.take(){let _=c.write_u8(1).await;}
                    }
                    // A mismatched response closes only the steer as uncertain.
                    steer=None;
                    steer_deadline=None;
                    continue
                }
                let Some(t)=active.as_mut() else{continue};
                let frame_elapsed_ms = t.claimed_at.elapsed().as_millis() as i64;
                if is_delta(p, &f, session, t.receipt.turn.as_deref()) {
                    t.record_first_delta_ms(db, frame_elapsed_ms);
                }
                if p == Protocol::Acp {
                    acp_stream.on_frame(db, key, session, t.id, &f).await;
                }
                if p == Protocol::Codex
                    && t.receipt.phase == "accepted"
                    && f["params"]["threadId"] == session
                    && matches!(
                        f["method"].as_str(),
                        Some(
                            "item/started"
                                | "item/completed"
                                | "item/agentMessage/delta"
                                | "item/reasoning/summaryTextDelta"
                                | "item/reasoning/textDelta"
                                | "item/plan/delta"
                                | "item/commandExecution/outputDelta"
                                | "item/fileChange/outputDelta"
                        )
                    )
                    && let Some(active_turn) = t.receipt.turn.clone()
                    && f["params"]["turnId"].as_str() == Some(active_turn.as_str())
                {
                    t.ack(db, &active_turn).await?;
                }
                let event = p.event(&f,session,t.id);
                if p == Protocol::Claude && matches!(event, Event::Started(_)) && let Some(client) = held.take() {
                    seq += 1;
                    wire.write_frame(p.cancel(seq,session,"")).await?;
                    cancel = Some((seq,client));
                }
                let (turn, interrupted) = match event {
                    Event::Accepted(turn)=>{
                        t.evidence(db,&turn,EvidenceKind::Acceptance,"accepted")?;
                        t.record_accept_ms(db, frame_elapsed_ms);
                        let completed = t.early_completions.remove(&turn);
                        t.early_completions.clear();
                        if let Some(interrupted) = completed {
                            (turn, interrupted)
                        } else {
                            if t.started.as_ref()==Some(&turn){t.ack(db,&turn).await?}
                            continue;
                        }
                    }
                    Event::Started(turn) if t.receipt.phase != "acknowledged" => {
                        if p == Protocol::Acp {
                            t.acp_probe = None;
                            acp_probe_deadline = None;
                            if t.transcript_confirmed(db)? { continue; }
                            if t.receipt.turn.is_none() {
                                t.evidence(db,&turn,EvidenceKind::Acceptance,"accepted")?;
                            }
                            t.record_accept_ms(db, frame_elapsed_ms);
                        }
                        if p == Protocol::Claude {
                            if t.receipt.turn.is_none() {
                                t.evidence(db,&turn,EvidenceKind::Acceptance,"accepted")?;
                            }
                            t.record_accept_ms(db, frame_elapsed_ms);
                        }
                        if t.receipt.turn.as_ref()==Some(&turn){t.ack(db,&turn).await?}
                        else if t.started.as_deref() == Some(turn.as_str()) {}
                        else if t.started.replace(turn).is_some(){return Err(invalid().into())}
                        continue;
                    }
                    Event::Completed(turn) if p == Protocol::Acp => {
                        t.acp_probe = None;
                        (turn, f["result"]["stopReason"]=="cancelled")
                    }
                    Event::Completed(turn) if p == Protocol::Claude => {
                        if let Some(error) = claude_stream::turn_error(&f, turn_error.take()) {
                            eprintln!("Claude Code ended the turn with an error: {} {}", f["subtype"], error.kind);
                            if save_claude_error(db, key, session, &turn, Some(t.receipt.logical.as_str()), &error)? {
                                crate::live_reply::notify_reply(&db_path, key);
                            }
                        } else if !claude_stream::aborted(&f) {
                            clear_error(db, key)?;
                        }
                        // The Stop hook saves the reply. The text in this frame is the same one.
                        (turn, claude_stream::aborted(&f))
                    }
                    Event::Completed(turn) => {
                        let interrupted = f["params"]["turn"]["status"]=="interrupted";
                        match t.receipt.turn.as_ref() {
                            None => {
                                // Fail closed on overflow instead of evicting the real completion.
                                t.early_completions.insert(turn, interrupted);
                                if t.early_completions.len() > 16 { return Err(invalid().into()); }
                                continue;
                            }
                            Some(id) if id == &turn => (turn, interrupted),
                            _ => continue,
                        }
                    }
                    Event::Failed=>return Err(invalid().into()),
                    _=>continue,
                };
                if t.receipt.phase != "acknowledged"
                    && (p == Protocol::Codex
                        || (p == Protocol::Claude && f["is_error"] == false)
                        || (f["result"]["stopReason"] == "end_turn" && !t.transcript_confirmed(db)?))
                {
                    t.evidence(db,&turn,EvidenceKind::Consumed,"completed")?;
                    if p == Protocol::Acp {
                        t.record_accept_ms(db, frame_elapsed_ms);
                    }
                }
                if p == Protocol::Codex {
                    t.record_first_delta_ms(db, frame_elapsed_ms);
                }
                if p == Protocol::Acp {
                    acp_stream.on_complete(db, key, session, &t.receipt.logical, &turn, &f["result"]);
                } else {
                    clear_session_active_task(db, key, &t.receipt.logical);
                }
                if db.execute("UPDATE structured_launches SET active_logical=NULL WHERE launch_key=?1 AND active_logical=?2",params![key,t.receipt.logical])?!=1{return Err(invalid().into())}
                if let Some(mut c)=t.client.take() && t.receipt.phase=="acknowledged" {
                    let _=c.write_u8(1).await;
                }
                read_deadline = None;
                cancel_deadline = None;
                acp_probe_deadline = None;
                if let Some((_,mut c))=cancel.take() && (interrupted || p != Protocol::Acp) {
                    // "stopped" describes the terminal state, not who ended the turn.
                    let _=c.write_u8(1).await;
                }
                if let Some(mut c)=held.take() { let _=c.write_u8(1).await; }
                active=None;
                if disconnected {return Err(io::Error::from(io::ErrorKind::NotConnected).into())}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::{self, Receiver, Sender};

    struct Fixture(Sender<Value>, Receiver<Value>);
    impl Wire for Fixture {
        async fn send(&mut self, v: Value) -> io::Result<()> {
            self.0.send(v).await.map_err(io::Error::other)
        }
        async fn recv(&mut self) -> io::Result<Value> {
            self.1.recv().await.ok_or_else(invalid)
        }
    }

    async fn with_writer(
        p: Protocol,
        test: impl AsyncFnOnce(Direct<'_>, &Terminal, Receiver<Value>, Sender<Value>),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (task, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({"address":"t1","created_ms":12,"state":"live","name":"bot","template":"codex","labels":{"swarmhub.launch":key}})).unwrap();
        p.pin(&history.db().unwrap(), &key).unwrap();
        let (out, frames) = mpsc::channel(8);
        let (replies, input) = mpsc::channel(8);
        let server = serve(Fixture(out, input), p, history.file(), &key, "root");
        let client = async {
            bind(&history, &a, &key).await.unwrap();
            let direct = route(&history, &a, Some(task)).unwrap().unwrap();
            test(direct, &a, frames, replies).await;
        };
        let (exit, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
        assert!(exit.is_err());
    }

    /// Hands Claude the first message and lets it start on it. Returns the id of the message.
    async fn start_claude(
        d: &Direct<'_>,
        a: &Terminal,
        frames: &mut Receiver<Value>,
        replies: &Sender<Value>,
    ) -> String {
        let p = Protocol::Claude;
        let id = claude_stream::message_uuid("root", 3);
        let provider = async {
            assert_eq!(frames.recv().await.unwrap(), p.prompt(3, "root", "first"));
            // The end of a turn that Claude started by itself is not the end of this one.
            replies
                .send(json!({"type":"result","subtype":"success","is_error":false,"result":"The build ended.","session_id":"root"}))
                .await
                .unwrap();
            replies
                .send(json!({"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash"}}))
                .await
                .unwrap();
            let answer = frames.recv().await.unwrap();
            assert_eq!(answer["response"]["request_id"], "r1");
            assert_eq!(answer["response"]["response"]["behavior"], "deny");
            replies.send(json!({"type":"user","isReplay":true,"uuid":id,"session_id":"root"})).await.unwrap();
        };
        tokio::join!(d.submit(a, "first", Some("idle")), provider).0.unwrap();
        assert_eq!(receipt(d).phase, "acknowledged");
        assert!(d.busy(a).unwrap());
        id
    }

    async fn idle(d: &Direct<'_>, a: &Terminal) {
        while d.busy(a).unwrap() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_claude_turn_ends_with_its_result_and_its_reply_is_stored_once() {
        with_writer(Protocol::Claude, async |d, a, mut frames, replies| {
            let id = start_claude(&d, a, &mut frames, &replies).await;
            // No message goes into a running turn.
            assert!(matches!(d.steer(a, "more").await, Err(Failure::Input(_))));
            assert!(matches!(d.nudge(a, "more").await, Err(Failure::Rejected(kind, _)) if kind == "acp_no_steer"));

            let rows = || -> i64 {
                d.history.db().unwrap().query_row("SELECT count(*) FROM journal", [], |r| r.get(0)).unwrap()
            };
            let hook = || {
                history::publish_reply(d.history.file(), &d.key, "Claude Code", "OK", Some("claude:root:prompt:ok")).unwrap()
            };
            let before = rows();
            // The Stop hook runs before the result comes, and may run again after a lost answer.
            assert!(hook());
            let saved = rows();
            assert_eq!(saved, before + 1);
            replies
                .send(json!({"type":"result","subtype":"success","is_error":false,"result":"OK","session_id":"root",
                    "terminal_reason":"completed","user_message_uuid":id,"user_message_uuids":[id]}))
                .await
                .unwrap();
            idle(&d, a).await;
            hook();
            assert_eq!(rows(), saved, "the result frame is no second reply");
        })
        .await;
    }

    /// The lines of the first connection to `replies.sock`, once it is closed.
    fn drafts_of(history: &History) -> tokio::task::JoinHandle<Vec<Value>> {
        let feed = UnixListener::bind(history.file().with_file_name("replies.sock")).unwrap();
        tokio::spawn(async move {
            let (sock, _) = feed.accept().await.unwrap();
            let mut lines = BufReader::new(sock).lines();
            let mut drafts = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                drafts.push(serde_json::from_str(&line).unwrap());
            }
            drafts
        })
    }

    #[tokio::test]
    async fn a_claude_turn_shows_its_text_live_and_only_the_stop_hook_saves_the_reply() {
        with_writer(Protocol::Claude, async |d, a, mut frames, replies| {
            let feed = drafts_of(d.history);
            let id = start_claude(&d, a, &mut frames, &replies).await;
            for frame in crate::dispatch::fixtures::claude_partial_turn("root", &id) {
                replies.send(frame).await.unwrap();
            }
            idle(&d, a).await;
            // The connection is closed although the session goes on: the end of the turn took the draft back.
            let drafts = timeout(Duration::from_secs(5), feed).await.unwrap().unwrap();
            assert!(drafts.iter().all(|draft| draft["key"] == d.key.as_str()));
            let shown: Vec<_> = drafts.iter().map(|draft| (draft["id"].as_str().unwrap(), draft["text"].as_str().unwrap())).collect();
            assert_eq!(
                shown,
                [("claude-msg_1", "Let me"), ("claude-msg_1", "Let me look."), ("claude-msg_2", "Do"), ("claude-msg_2", "Done.")]
            );

            let db = d.history.db().unwrap();
            let saved = || -> i64 {
                db.query_row("SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply'", [&d.key], |r| r.get(0)).unwrap()
            };
            assert_eq!(saved(), 0, "neither the partial text nor the result is a reply");
            let hook = || {
                history::publish_reply(d.history.file(), &d.key, "Claude Code", "Done.", Some("claude:root:prompt:done")).unwrap()
            };
            assert!(hook());
            hook();
            assert_eq!(saved(), 1);

            let usage: String =
                db.query_row("SELECT session_usage FROM journal WHERE launch_key=?1", [&d.key], |r| r.get(0)).unwrap();
            let usage: Value = serde_json::from_str(&usage).unwrap();
            assert_eq!((&usage["context_tokens"], &usage["window_tokens"]), (&json!(6_232), &json!(1_000_000)));
            let quota: String = db.query_row("SELECT reading FROM codex_quota", [], |r| r.get(0)).unwrap();
            let quota: Value = serde_json::from_str(&quota).unwrap();
            assert_eq!(quota["provider"], "Claude");
            assert_eq!((&quota["primary"]["used_percent"], &quota["secondary"]["used_percent"]), (&json!(12), &json!(29)));
        })
        .await;
    }

    #[tokio::test]
    async fn a_stopped_claude_turn_takes_its_draft_back_and_saves_nothing() {
        with_writer(Protocol::Claude, async |d, a, mut frames, replies| {
            let feed = drafts_of(d.history);
            let id = start_claude(&d, a, &mut frames, &replies).await;
            // Up to the first text of the turn.
            for frame in crate::dispatch::fixtures::claude_partial_turn("root", &id).into_iter().take(3) {
                replies.send(frame).await.unwrap();
            }
            replies
                .send(json!({"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"root",
                    "terminal_reason":"aborted_streaming","user_message_uuid":id}))
                .await
                .unwrap();
            idle(&d, a).await;
            let drafts = timeout(Duration::from_secs(5), feed).await.unwrap().unwrap();
            assert_eq!(drafts.len(), 1);
            assert_eq!(drafts[0]["text"], "Let me");
            let saved: i64 = d.history.db().unwrap()
                .query_row("SELECT count(*) FROM journal WHERE reply_for=?1", [&d.key], |r| r.get(0)).unwrap();
            assert_eq!(saved, 0);
        })
        .await;
    }

    #[tokio::test]
    async fn an_interrupt_of_claude_waits_for_the_end_of_the_turn() {
        with_writer(Protocol::Claude, async |d, a, mut frames, replies| {
            let p = Protocol::Claude;
            let id = start_claude(&d, a, &mut frames, &replies).await;
            let answer = |id: u64, subtype: &str| {
                json!({"type":"control_response","response":{"subtype":subtype,"request_id":claude_stream::request_id(id)}})
            };
            let refuses = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame, p.cancel(4, "root", ""));
                assert_eq!(frame["request"]["subtype"], "interrupt");
                replies.send(answer(4, "error")).await.unwrap();
            };
            assert!(matches!(tokio::join!(d.interrupt_turn(a), refuses).0, Err(Failure::Input(_))));
            assert!(d.busy(a).unwrap(), "a refused interrupt ends nothing");
            let stops = async {
                assert_eq!(frames.recv().await.unwrap(), p.cancel(5, "root", ""));
                replies.send(answer(5, "success")).await.unwrap();
                replies
                    .send(json!({"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"root",
                        "terminal_reason":"aborted_streaming","user_message_uuid":id}))
                    .await
                    .unwrap();
            };
            assert_eq!(tokio::join!(d.interrupt_turn(a), stops).0.unwrap(), "stopped");
            assert!(!d.busy(a).unwrap());
        })
        .await;
    }

    #[test]
    fn launches_of_the_older_table_stay_when_it_learns_the_claude_stream() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE structured_launches (
                launch_key TEXT PRIMARY KEY,
                turn_transport TEXT NOT NULL CHECK(turn_transport IN ('codex_rpc','agy_acp')),
                provider_session TEXT, endpoint TEXT, active_logical TEXT, address TEXT, created_ms INTEGER
            );
            INSERT INTO structured_launches VALUES
                ('live','codex_rpc','thread','/tmp/a/turn','task:7','h1',12),
                ('gone','codex_rpc',NULL,NULL,NULL,NULL,NULL),
                ('starting','agy_acp',NULL,NULL,NULL,'h2',13);
            DELETE FROM structured_launches WHERE launch_key='gone';",
        )
        .unwrap();
        type Row = (i64, String, String, Option<String>, Option<String>, Option<String>, Option<String>, Option<i64>);
        let rows = |db: &Connection| -> Vec<Row> {
            db.prepare(
                "SELECT rowid,launch_key,turn_transport,provider_session,endpoint,active_logical,address,created_ms
                 FROM structured_launches ORDER BY rowid",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        let before = rows(&db);
        assert_eq!(before.len(), 2);
        assert!(Protocol::Claude.pin(&db, "claude").is_err(), "the older table refuses it");
        let migrate = || {
            // As in `history::migrate`.
            let metadata = db.unchecked_transaction().unwrap();
            metadata.execute_batch(include_str!("../migrate-dispatch-attempts.sql")).unwrap();
            allow_claude_stream(&metadata).unwrap();
            metadata.commit().unwrap();
        };
        migrate();
        assert_eq!(rows(&db), before);
        Protocol::Claude.pin(&db, "claude").unwrap();
        // Later starts copy nothing.
        migrate();
        assert_eq!(rows(&db).len(), 3);
        assert_eq!(pinned(&db, "claude").unwrap(), Some(Protocol::Claude));
        assert_eq!(pinned(&db, "live").unwrap(), Some(Protocol::Codex));
        assert_eq!(pinned(&db, "starting").unwrap(), Some(Protocol::Acp));
        assert!(Protocol::Codex.pin(&db, "live").is_err(), "a launch still has one row");
        assert!(db.execute("INSERT INTO structured_launches(launch_key,turn_transport) VALUES('x','other')", []).is_err());
        let left: i64 = db
            .query_row("SELECT count(*) FROM sqlite_schema WHERE name='structured_launches_next'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);

    }

    #[test]
    fn transports_of_the_older_table_stay_when_a_bot_can_be_set_to_the_claude_stream() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE bot_turn_transports (bot TEXT PRIMARY KEY, turn_transport TEXT NOT NULL DEFAULT 'core'
                CHECK(turn_transport IN ('core','codex_rpc','agy_acp')));
             INSERT INTO bot_turn_transports VALUES('a','core'),('b','codex_rpc'),('c','agy_acp');",
        )
        .unwrap();
        let set = "INSERT INTO bot_turn_transports VALUES('d','claude_stream')";
        assert!(db.execute(set, []).is_err());
        let before = list_bot_transports(&db).unwrap();
        for _ in 0..2 {
            db.execute_batch(include_str!("../migrate-dispatch-attempts.sql")).unwrap();
            allow_claude_stream(&db).unwrap();
            assert_eq!(list_bot_transports(&db).unwrap(), before);
        }
        db.execute(set, []).unwrap();
        assert!(db.execute("INSERT INTO bot_turn_transports VALUES('e','other')", []).is_err());
        assert!(valid_transport_name("claude_stream"));
        db.query_row("SELECT count(error_kind)+count(error_text)+count(error_ms) FROM structured_launches", [], |r| r.get::<_, i64>(0)).unwrap();
    }

    fn claude_errors(d: &Direct<'_>) -> Vec<(String, Option<i64>)> {
        let db = history::connection(d.history.file()).unwrap();
        let mut rows = db.prepare("SELECT event_key,in_reply_to FROM journal WHERE detail='Claude Code error' ORDER BY id").unwrap();
        rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    }

    #[tokio::test]
    async fn each_failed_claude_turn_is_told_once_and_only_an_account_error_stops_the_session() {
        for (name, state) in [
            ("rate_limit", "error"), ("authentication_failed", "error"), ("billing_error", "error"),
            ("credits_required", "error"), ("account_on_hold", "error"), ("server_error", "idle"), ("overloaded", "idle"),
        ] {
            with_writer(Protocol::Claude, async |d, a, mut frames, replies| {
                let id = start_claude(&d, a, &mut frames, &replies).await;
                replies.send(json!({"type":"assistant","parent_tool_use_id":null,"session_id":"root","error":name,
                    "message":{"content":[{"type":"text","text":"It failed."}]}})).await.unwrap();
                replies.send(json!({"type":"result","subtype":"success","is_error":true,"result":"It failed.",
                    "session_id":"root","user_message_uuid":id})).await.unwrap();
                idle(&d, a).await;
                let row = (format!("claude-error:root:{id}"), d.task);
                assert_eq!(claude_errors(&d), [row.clone()], "{name}");
                let mut db = history::connection(d.history.file()).unwrap();
                let again = claude_stream::TurnError { kind: "server_error", text: "x".into() };
                assert!(!save_claude_error(&mut db, &d.key, "root", &id, None, &again).unwrap());
                assert_eq!(claude_errors(&d), [row]);
                let answers: i64 = db.query_row("SELECT count(*) FROM helper_replies WHERE reply_for=?1", [&d.key], |r| r.get(0)).unwrap();
                assert_eq!(answers, 0, "nobody takes it for an answer");
                let kept = claude_stream::TurnError { kind: if state == "error" { name_of(name) } else { "server_error" }, text: "It failed.".into() };
                set_error(&db, &d.key, &kept).unwrap();
                let status = d.reconcile_sync(a).unwrap();
                assert_eq!(status.turn_transport.as_deref(), Some("claude_stream"));
                let status = status.status.unwrap();
                assert_eq!(status.state, state, "{name}");
                if state == "error" {
                    assert_eq!((status.kind.as_deref(), status.msg.as_str()), (Some(name), "It failed."));
                    let event = crate::bots::quota_fallback::kind_event("swarmhub-claude", name, &status.msg, now());
                    assert_eq!(event.unwrap().provider, "Claude");
                }
            })
            .await;
        }
    }

    fn name_of(name: &str) -> &'static str {
        ["rate_limit", "authentication_failed", "billing_error", "credits_required", "account_on_hold"].into_iter().find(|kind| *kind == name).unwrap()
    }

    fn saved_error(d: &Direct<'_>) -> (Option<String>, Option<String>, Option<i64>) {
        d.history.db().unwrap().query_row(
            "SELECT error_kind,error_text,error_ms FROM structured_launches WHERE launch_key=?1",
            [&d.key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap()
    }

    #[tokio::test]
    async fn a_claude_turn_that_ends_well_takes_an_earlier_error_back() {
        // A turn that Claude started by itself fails while the message waits. Then the message is answered.
        with_writer(Protocol::Claude, async |d, a, mut frames, replies| {
            let id = claude_stream::message_uuid("root", 3);
            let provider = async {
                assert_eq!(frames.recv().await.unwrap(), Protocol::Claude.prompt(3, "root", "first"));
                replies.send(json!({"type":"assistant","parent_tool_use_id":null,"session_id":"root","error":"rate_limit",
                    "message":{"content":[{"type":"text","text":"It failed."}]}})).await.unwrap();
                replies.send(json!({"type":"result","subtype":"success","is_error":true,"result":"It failed.",
                    "session_id":"root","uuid":"own"})).await.unwrap();
                while saved_error(&d).0.is_none() { tokio::time::sleep(Duration::from_millis(5)).await; }
                replies.send(json!({"type":"user","isReplay":true,"uuid":id,"session_id":"root"})).await.unwrap();
            };
            tokio::join!(d.submit(a, "first", Some("idle")), provider).0.unwrap();
            assert_eq!(saved_error(&d).0.as_deref(), Some("rate_limit"));
            replies.send(json!({"type":"result","subtype":"success","is_error":false,"result":"OK","session_id":"root",
                "terminal_reason":"completed","user_message_uuid":id})).await.unwrap();
            idle(&d, a).await;
            assert_eq!(saved_error(&d), (None, None, None));
            assert_eq!(d.reconcile_sync(a).unwrap().status.unwrap().state, "idle");
            assert_eq!(claude_errors(&d).len(), 1, "the chat still tells of the turn that failed");
        })
        .await;

        // The account stopped on a message. A later turn of Claude's own shows that it works again.
        with_writer(Protocol::Claude, async |d, a, mut frames, replies| {
            let id = start_claude(&d, a, &mut frames, &replies).await;
            replies.send(json!({"type":"assistant","parent_tool_use_id":null,"session_id":"root","error":"authentication_failed",
                "message":{"content":[{"type":"text","text":"It failed."}]}})).await.unwrap();
            replies.send(json!({"type":"result","subtype":"success","is_error":true,"result":"It failed.",
                "session_id":"root","user_message_uuid":id})).await.unwrap();
            idle(&d, a).await;
            assert_eq!(d.reconcile_sync(a).unwrap().status.unwrap().state, "error");
            let own_turn = async |uuid: &str, reason: &str| {
                replies.send(json!({"type":"system","subtype":"init","session_id":"root","uuid":uuid,"apiKeySource":"none"})).await.unwrap();
                while !d.busy(a).unwrap() { tokio::time::sleep(Duration::from_millis(5)).await; }
                replies.send(json!({"type":"result","subtype":"success","is_error":false,"session_id":"root",
                    "terminal_reason":reason})).await.unwrap();
                idle(&d, a).await;
            };
            own_turn("stopped", "aborted_streaming").await;
            assert_eq!(saved_error(&d).0.as_deref(), Some("authentication_failed"), "a stopped turn proves nothing");
            own_turn("wake", "completed").await;
            assert_eq!(saved_error(&d), (None, None, None));
            assert_eq!(d.reconcile_sync(a).unwrap().status.unwrap().state, "idle");
        })
        .await;
    }

    #[tokio::test]
    async fn an_interrupt_before_the_turn_waits_for_it_and_leaves_no_error() {
        with_writer(Protocol::Claude, async |d, a, mut frames, replies| {
            let p = Protocol::Claude;
            let id = claude_stream::message_uuid("root", 3);
            let provider = async {
                assert_eq!(frames.recv().await.unwrap(), p.prompt(3, "root", "first"));
                // Stop is pressed while the message still waits.
                let stop = async {
                    assert!(timeout(Duration::from_millis(200), frames.recv()).await.is_err(), "nothing runs yet");
                    replies.send(json!({"type":"user","isReplay":true,"uuid":id,"session_id":"root"})).await.unwrap();
                    assert_eq!(frames.recv().await.unwrap()["request"]["subtype"], "interrupt");
                    replies.send(json!({"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"root",
                        "terminal_reason":"aborted_streaming","user_message_uuid":id})).await.unwrap();
                };
                assert_eq!(tokio::join!(d.interrupt_turn(a), stop).0.unwrap(), "stopped");
            };
            tokio::join!(d.submit(a, "first", Some("idle")), provider).0.unwrap();
            idle(&d, a).await;
            assert!(claude_errors(&d).is_empty());
            assert_eq!(d.reconcile_sync(a).unwrap().status.unwrap().state, "idle");
        })
        .await;
    }

    #[tokio::test]
    async fn a_turn_that_claude_starts_by_itself_keeps_the_session_busy_and_can_be_stopped() {
        with_writer(Protocol::Claude, async |d, a, mut frames, replies| {
            let init = json!({"type":"system","subtype":"init","session_id":"root","uuid":"wake","apiKeySource":"none"});
            replies.send(init).await.unwrap();
            while !d.busy(a).unwrap() { tokio::time::sleep(Duration::from_millis(5)).await; }
            assert_eq!(d.reconcile_sync(a).unwrap().status.unwrap().state, "working", "no renewal may end it");
            assert!(d.submit(a, "first", Some("idle")).await.is_err(), "the message waits");
            let stops = async {
                assert_eq!(frames.recv().await.unwrap()["request"]["subtype"], "interrupt");
                replies.send(json!({"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"root",
                    "terminal_reason":"aborted_streaming"})).await.unwrap();
            };
            assert_eq!(tokio::join!(d.interrupt_turn(a), stops).0.unwrap(), "stopped");
            assert!(!d.busy(a).unwrap());
            assert!(claude_errors(&d).is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_start_is_reported_at_once_and_only_a_confirmed_exit_frees_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (_, key) = history.start_launch("core", "bot", "first", None, "{}", "").unwrap().unwrap();
        let terminal = |live: bool| Terminal::from_holder("h1".into(), 12, 1, live, None, None, None, None,
            Some("bot".into()), Some("swarmhub-claude".into()), key.clone(), Default::default());
        let db = history.db().unwrap();
        Protocol::Claude.pin(&db, &key).unwrap();
        for kind in ["credits_required", "billing_error"] {
            db.execute("UPDATE structured_launches SET address=NULL,created_ms=NULL", []).unwrap();
            save_start_failure(history.file(), &key, &claude_stream::TurnError { kind, text: "no".into() }).unwrap();
            let bound = timeout(Duration::from_secs(5), bind(&history, &terminal(true), &key)).await.expect("no wait for the deadline");
            assert!(matches!(bound, Err(Failure::Input(why)) if why == claude_stream::not_started(kind)), "{kind}");
        }
        assert_ne!(claude_stream::not_started("credits_required"), claude_stream::not_started("billing_error"));

        db.execute("UPDATE structured_launches SET active_logical='self:wake'", []).unwrap();
        // A list without the session, as after a holder that did not answer, and a live session free nothing.
        assert_eq!(clear_exited(&history, &[]).unwrap(), 0);
        assert_eq!(clear_exited(&history, &[terminal(true)]).unwrap(), 0);
        assert_eq!(clear_exited(&history, &[terminal(false)]).unwrap(), 1);
        assert_eq!(clear_exited(&history, &[terminal(false)]).unwrap(), 0);
    }

    #[test]
    fn a_session_that_the_holder_ended_or_forgot_does_not_keep_its_turn() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (task, key) = history.start_launch("core", "bot", "first", None, "{}", "").unwrap().unwrap();
        let terminal = |address: &str| Terminal::from_holder(address.into(), 12, 1, true, None, None, None, None,
            Some("bot".into()), Some("swarmhub-claude".into()), key.clone(), Default::default());
        let socket = dir.path().join("turn");
        Protocol::Claude.pin(&history.db().unwrap(), &key).unwrap();
        history.db().unwrap().execute(
            "UPDATE structured_launches SET address='h_1',created_ms=12,endpoint=?1", [socket.to_str().unwrap()],
        ).unwrap();
        let hold = || {
            history.db().unwrap()
                .execute("UPDATE structured_launches SET active_logical=?1", [format!("task:{task}")]).unwrap();
            history.set_active_task(&key, task, false).unwrap();
        };
        let held = || -> (bool, bool) {
            history.db().unwrap().query_row(
                "SELECT active_logical IS NOT NULL, EXISTS(SELECT 1 FROM session_active_task) FROM structured_launches",
                [], |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap()
        };

        hold();
        assert!(!clear_ended(&history, &terminal("h_2")).unwrap(), "another session was ended");
        assert_eq!(held(), (true, true));
        assert!(clear_ended(&history, &terminal("h_1")).unwrap());
        assert_eq!(held(), (false, false));

        hold();
        let forgotten = |agents: &[Terminal], asked_ms| clear_forgotten(&history, agents, asked_ms).unwrap();
        assert_eq!(forgotten(&[terminal("h_1")], 100), 0, "it is listed");
        assert_eq!(forgotten(&[], 12), 0, "it can have begun after the list was made");
        let wrapper = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert_eq!(forgotten(&[], 100), 0, "its wrapper still listens");
        assert_eq!(held(), (true, true));
        drop(wrapper);
        assert_eq!(forgotten(&[], 100), 1);
        assert_eq!(held(), (false, false));
        assert_eq!(forgotten(&[], 100), 0);
    }

    /// Sends a message over ACP, and the agent starts on it.
    async fn start_acp(d: &Direct<'_>, a: &Terminal, frames: &mut Receiver<Value>, replies: &Sender<Value>) {
        let starts = async {
            assert_eq!(frames.recv().await.unwrap()["method"], "session/prompt");
            replies.send(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root",
                "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Working"}}}})).await.unwrap();
        };
        tokio::join!(d.submit(a, "first", Some("idle")), starts).0.unwrap();
        assert!(d.busy(a).unwrap());
    }

    #[tokio::test]
    async fn more_interrupts_do_not_put_off_the_end_of_an_acp_turn_that_ignores_its_cancel() {
        with_writer(Protocol::Acp, async |d, a, mut frames, replies| {
            start_acp(&d, a, &mut frames, &replies).await;
            let insists = async {
                assert_eq!(frames.recv().await.unwrap()["method"], "session/cancel");
                // `with_writer` gives up when this never ends.
                while d.busy(a).unwrap() {
                    let _ = d.interrupt_turn(a).await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            };
            assert!(matches!(tokio::join!(d.interrupt_turn(a), insists).0, Err(Failure::Uncertain)));
        })
        .await;
    }

    #[tokio::test]
    async fn an_acp_turn_that_ignores_its_cancel_ends_the_session_instead_of_holding_it() {
        with_writer(Protocol::Acp, async |d, a, mut frames, replies| {
            start_acp(&d, a, &mut frames, &replies).await;
            let ignores = async { assert_eq!(frames.recv().await.unwrap()["method"], "session/cancel") };
            assert!(matches!(tokio::join!(d.interrupt_turn(a), ignores).0, Err(Failure::Uncertain)));
            idle(&d, a).await;
        })
        .await;
    }

    #[test]
    fn a_finished_acp_turn_takes_the_reply_that_the_transcript_gave_first() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (task, key) = history.start_launch("core", "bot", "first", None, "{}", "").unwrap().unwrap();
        let mut db = history::connection(history.file()).unwrap();
        let logical = format!("task:{task}");
        db.execute("INSERT INTO dispatch_sections(logical_delivery,position,task) VALUES(?1,0,?2)", params![logical, task]).unwrap();
        db.execute(
            "INSERT INTO antigravity_dispatches(task,launch,conversation,dispatched_ms,after_step,prompt_hash)
             VALUES(?1,?2,'root',1,4,'hash')", params![task, key],
        ).unwrap();
        // The Stop hook could not tell which message it answers.
        history::publish_reply_on(&db, &key, "Antigravity CLI", "Done.\n", Some("agy:root:6")).unwrap();
        let mut stream = AcpStream::new(history.file().to_owned(), dir.path().join("replies.sock"));
        stream.full_reply = "Let me look.Done.".into();
        stream.on_complete(&mut db, &key, "root", &logical, "5", &json!({"stopReason":"end_turn"}));
        let replies: Vec<(String, Option<i64>)> = db
            .prepare("SELECT event_key,(SELECT task FROM task_reply_receipts WHERE reply=journal.id) FROM journal WHERE kind='reply'")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(replies, [("agy:root:6".to_owned(), Some(task))]);
    }

    #[test]
    fn only_the_plain_claude_template_in_the_holder_gets_the_stream_and_a_billed_bot_does_not_start_again() {
        use crate::{runtimes::{ModelAgent, ModelTarget}, sessions::{SessionBackendKind, set_bot_session_backend}};
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (_, key) = history.start_launch("core", "b", "first", None, "{}", "").unwrap().unwrap();
        let db = history.db().unwrap();
        db.execute("UPDATE journal SET parent_bot_id='b' WHERE launch_key=?1", [&key]).unwrap();
        set_bot_transport(&db, "b", "claude_stream").unwrap();
        let own = format!("{} run-claude", std::env::current_exe().unwrap().display());
        let target = ModelTarget::Builtin(ModelAgent::Claude);
        let route = |command: &str| launch_route(&db, Some("b"), Some(&target), command).unwrap();
        assert_eq!(route(&own).unwrap().transport, None, "Core has a terminal to type into");
        set_bot_session_backend(&db, "b", SessionBackendKind::Holder, false).unwrap();
        assert_eq!(route(&own).unwrap().transport, Some(Protocol::Claude));
        for custom in [format!("{own} --model opus"), format!("env A=b {own}"), "claude".into()] {
            assert_eq!(route(&custom).unwrap().transport, None, "{custom}");
        }
        Protocol::Claude.pin(&db, &key).unwrap();
        set_error(&db, &key, &claude_stream::TurnError { kind: "credits_required", text: "no".into() }).unwrap();
        assert_eq!(route(&own).unwrap().transport, Some(Protocol::Claude), "the limit resets without a person");
        set_error(&db, &key, &claude_stream::TurnError { kind: "billing_error", text: "no".into() }).unwrap();
        assert_eq!(route(&own), Err(BILLING_HOLD));
        set_bot_transport(&db, "b", "claude_stream").unwrap();
        assert!(route(&own).is_ok(), "a person decided");
    }

    fn start_error_of(history: &History, key: &str) -> (Option<String>, Option<String>) {
        history.reader().unwrap()
            .query_row("SELECT error_kind,error_text FROM structured_launches WHERE launch_key=?1", [key], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_is_never_ready_leaves_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (_, key) = history.start_launch("core", "bot", "first", None, "{}", "").unwrap().unwrap();
        let a: Terminal = serde_json::from_value(json!({"address":"t1","created_ms":12,"state":"live","name":"bot","template":"agy","labels":{"swarmhub.launch":key}})).unwrap();
        Protocol::Acp.pin(&history.db().unwrap(), &key).unwrap();
        assert!(matches!(bind(&history, &a, &key).await, Err(Failure::Input(_))));
        let (kind, text) = start_error_of(&history, &key);
        assert_eq!(kind.as_deref(), Some(START_TIMED_OUT));
        assert!(text.unwrap().contains(&format!("{} seconds", BIND_TIMEOUT.as_secs())));
    }

    #[test]
    fn a_failed_start_keeps_its_first_reason_and_a_session_that_started_gets_none() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (_, key) = history.start_launch("core", "bot", "first", None, "{}", "").unwrap().unwrap();
        let db = history.db().unwrap();
        let error = |text: &str| start_error(&io::Error::other(text.to_owned()));
        assert!(!note_start_failure(&db, &key, &error("typed")).unwrap(), "a launch that is typed into has no row");

        Protocol::Acp.pin(&db, &key).unwrap();
        db.execute("UPDATE structured_launches SET endpoint='/tmp/turn'", []).unwrap();
        assert!(!note_start_failure(&db, &key, &error("the turn failed")).unwrap(), "it had started");
        db.execute("UPDATE structured_launches SET endpoint=NULL", []).unwrap();
        assert!(note_start_failure(&db, &key, &error("Antigravity ended before it opened a session")).unwrap());
        assert!(!note_start_failure(&db, &key, &error("exit code 1")).unwrap());
        assert_eq!(
            start_error_of(&history, &key),
            (Some(START_FAILED.into()), Some("Antigravity ended before it opened a session".into()))
        );
        assert_eq!(start_error(&io::Error::from(io::ErrorKind::TimedOut)).kind, START_TIMED_OUT);

        // The log names the bot, the launch and the reason on one line, and the output is kept with the reason.
        let a = Terminal::from_holder("h1".into(), 12, 1, false, Some(1), None, None, None, Some("bot".into()), None, key.clone(), Default::default());
        let line = holder_fault(&db, &a, &key, &output_excerpt("agy:\n  no login\n")).unwrap();
        assert_eq!(
            line,
            format!("holder_canary_fault bot=\"bot\" bot_id=\"\" launch_key={key} session=h1 turn_transport=agy_acp error_kind=start_failed error_text=\"Antigravity ended before it opened a session Output: agy: no login\"")
        );
        assert!(start_error_of(&history, &key).1.unwrap().ends_with("Output: agy: no login"));
        let long = output_excerpt(&format!("{}the end", "ä ".repeat(20_000)));
        assert!(long.ends_with("the end") && long.chars().count() == OUTPUT_CHARS);
    }

    #[test]
    fn only_an_unpinned_bot_whose_holder_session_failed_by_itself_may_start_in_core() {
        use crate::sessions::{SessionBackendKind, set_bot_session_backend};
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (record, key) = history.start_launch("core", "b", "first", None, "{}", "").unwrap().unwrap();
        let db = history.db().unwrap();
        db.execute("UPDATE journal SET parent_bot_id='b',state='not_sent' WHERE id=?1", [record]).unwrap();
        set_bot_session_backend(&db, "b", SessionBackendKind::Holder, false).unwrap();
        Protocol::Acp.pin(&db, &key).unwrap();
        note_start_failure(&db, &key, &start_error(&io::Error::other("no"))).unwrap();
        assert_eq!(failed_in_holder(&db, record).unwrap(), None, "the holder never had a session");
        db.execute(
            "INSERT INTO session_launches(workspace_id,session_id,created_ms,backend,launch_key,address)
             VALUES('holder','holder:'||?1,12,'holder',?1,'h1')",
            [&key],
        )
        .unwrap();
        let failed = failed_in_holder(&db, record).unwrap().unwrap();
        assert_eq!((failed.key.as_str(), failed.bot.as_deref()), (key.as_str(), Some("b")));
        assert_eq!((failed.transport.as_str(), failed.kind.as_str()), ("agy_acp", START_FAILED));

        set_bot_session_backend(&db, "b", SessionBackendKind::Holder, true).unwrap();
        assert_eq!(failed_in_holder(&db, record).unwrap(), None, "a pinned bot never goes to Core");
        set_bot_session_backend(&db, "b", SessionBackendKind::Holder, false).unwrap();
        for kind in ["billing_error", "credits_required", "authentication_failed"] {
            db.execute("UPDATE structured_launches SET error_kind=?1", [kind]).unwrap();
            assert_eq!(failed_in_holder(&db, record).unwrap(), None, "{kind}");
        }
        db.execute("UPDATE structured_launches SET error_kind='start_failed',endpoint='/tmp/turn'", []).unwrap();
        assert_eq!(failed_in_holder(&db, record).unwrap(), None, "the session had started and may have a message");

        let holder = crate::sessions::BotSessionBackend { session_backend: SessionBackendKind::Holder, strict: false };
        for (protocol, in_core) in [(Protocol::Acp, Some(Protocol::Acp)), (Protocol::Codex, Some(Protocol::Codex)), (Protocol::Claude, None)] {
            let route = LaunchRoute { transport: Some(protocol), backend: holder }.on_core();
            assert_eq!(route, LaunchRoute { transport: in_core, backend: Default::default() });
        }
    }

    fn receipt(d: &Direct<'_>) -> Receipt {
        latest(
            &d.history.db().unwrap(),
            &format!("task:{}", d.task.unwrap()),
        )
        .unwrap()
        .unwrap()
    }

    fn completed(id: &str) -> Value {
        json!({"method":"turn/completed","params":{"threadId":"root","turn":{"id":id,"status":"completed"}}})
    }

    async fn start_codex(
        d: &Direct<'_>,
        a: &Terminal,
        frames: &mut Receiver<Value>,
        replies: &Sender<Value>,
    ) {
        let start = async {
            assert_eq!(
                frames.recv().await.unwrap(),
                Protocol::Codex.prompt(3, "root", "first")
            );
            replies
                .send(json!({"id":3,"result":{"turn":{"id":"t"}}}))
                .await
                .unwrap();
            replies
                .send(
                    json!({"method":"turn/started","params":{"threadId":"root","turn":{"id":"t"}}}),
                )
                .await
                .unwrap();
        };
        tokio::join!(d.submit(a, "first", Some("idle")), start)
            .0
            .unwrap();
    }

    #[tokio::test]
    async fn submit_guard_checked_at_handoff_before_provider_write() {
        for guard in ["working", "idle"] {
            with_writer(Protocol::Codex, async |d, a, frames, _replies| {
                if guard == "idle" {
                    d.history.db().unwrap().execute(
                        "UPDATE structured_launches SET active_logical='other' WHERE launch_key=?1", [&d.key]
                    ).unwrap();
                }
                let result = d.submit(a, "first", Some(guard)).await;
                assert!(matches!(result, Err(Failure::Rejected(kind,_)) if kind=="status_mismatch"));
                assert_eq!(receipt(&d).phase,"not_sent");
                assert_eq!(d.busy(a).unwrap(),guard=="idle");
                assert!(frames.is_empty());
            }).await;
        }
    }

    #[tokio::test]
    async fn a_nudge_reaches_the_running_turn_and_leaves_no_delivery() {
        with_writer(Protocol::Codex, async |d, a, mut frames, replies| {
            assert!(matches!(d.nudge(a, "early").await, Err(Failure::Rejected(kind, _)) if kind == "not_working"));
            start_codex(&d, a, &mut frames, &replies).await;
            let attempts = || -> i64 {
                d.history.db().unwrap().query_row("SELECT count(*) FROM dispatch_attempts", [], |r| r.get(0)).unwrap()
            };
            let before = attempts();
            for (id, reply, taken) in [
                (4, json!({"id":4,"result":{"turnId":"t"}}), true),
                (5, json!({"id":5,"error":{"code":-32600,"message":"no"}}), false),
            ] {
                let provider = async {
                    assert_eq!(frames.recv().await.unwrap(), json!({"id":id,"method":"turn/steer","params":{
                        "threadId":"root","expectedTurnId":"t","input":[{"type":"text","text":"Wrap up."}]}}));
                    replies.send(reply).await.unwrap();
                };
                assert_eq!(tokio::join!(d.nudge(a, "Wrap up."), provider).0.is_ok(), taken);
            }
            assert_eq!(attempts(), before, "a nudge is no delivery");
            assert!(d.busy(a).unwrap(), "the turn goes on");
        }).await;
    }

    #[tokio::test]
    async fn codex_interrupt_race_disposable_contract() {
        for (root, turn, status, terminal) in [
            ("root", "t", "completed", true),
            ("root", "t", "interrupted", true),
            ("root", "t", "inProgress", false),
            ("other", "t", "completed", false),
            ("root", "other", "completed", false),
        ] {
            with_writer(Protocol::Codex, async |d, a, mut frames, replies| {
                start_codex(&d, a, &mut frames, &replies).await;
                let race = async {
                    assert_eq!(frames.recv().await.unwrap(), Protocol::Codex.cancel(4, "root", "t"));
                    replies.send(json!({"id":4,"error":{"code":-32600,"message":"no active turn to interrupt"}})).await.unwrap();
                    assert_eq!(frames.recv().await.unwrap(), json!({
                        "id":5,"method":"thread/read","params":{"threadId":"root","includeTurns":true}
                    }));
                    replies.send(json!({"id":5,"result":{"thread":{"id":root,
                        "turns":[{"id":turn,"status":status}]}}})).await.unwrap();
                };
                let result = tokio::join!(d.interrupt_turn(a), race).0;
                if terminal {
                    assert_eq!(result.unwrap(), "stopped");
                } else {
                    assert!(matches!(result, Err(Failure::Input(_))));
                }
                assert_eq!(d.busy(a).unwrap(), !terminal);
            }).await;
        }
    }

    #[tokio::test]
    async fn rejected_interrupt_releases_only_matching_request_and_allows_retry() {
        with_writer(Protocol::Codex, async |d,a,mut frames,replies| {
            start_codex(&d,a,&mut frames,&replies).await;
            let reject = async {
                assert_eq!(frames.recv().await.unwrap(),Protocol::Codex.cancel(4,"root","t"));
                replies.send(json!({"id":99,"error":{"code":-1}})).await.unwrap();
                replies.send(json!({"id":4,"error":{"code":-1}})).await.unwrap();
            };
            assert!(matches!(tokio::join!(d.interrupt_turn(a), reject).0,Err(Failure::Input(_))));
            assert!(d.busy(a).unwrap());
            let retry = async {
                assert_eq!(frames.recv().await.unwrap(),Protocol::Codex.cancel(5,"root","t"));
                replies.send(json!({"id":4,"error":{"code":-1}})).await.unwrap();
                replies.send(json!({"id":5,"result":{}})).await.unwrap();
                replies.send(json!({"method":"turn/completed","params":{"threadId":"root","turn":{"id":"t","status":"interrupted"}}})).await.unwrap();
            };
            assert_eq!(tokio::join!(d.interrupt_turn(a), retry).0.unwrap(),"stopped");
            assert!(!d.busy(a).unwrap());
        }).await;
    }

    #[tokio::test]
    async fn completed_turn_drains_matching_steer_acceptance_or_refusal() {
        for accept in [true, false] {
            with_writer(Protocol::Codex, async |d, a, mut frames, replies| {
                start_codex(&d, a, &mut frames, &replies).await;
                let (task, _) = d
                    .history
                    .start_task("core", a, "adjust", None, false, &[])
                    .unwrap();
                let mut steer = route(d.history, a, Some(task)).unwrap().unwrap();
                steer.reference = Some(crate::CURRENT_TURN.into());
                let respond = async {
                    let frame = frames.recv().await.unwrap();
                    assert_eq!(frame["method"], "turn/steer");
                    replies.send(completed("t")).await.unwrap();
                    let response = if accept {
                        json!({"id":frame["id"],"result":{"turnId":"t"}})
                    } else {
                        json!({"id":frame["id"],"error":{"code":-1}})
                    };
                    replies.send(response).await.unwrap();
                };
                let result = tokio::join!(steer.steer(a, "adjust"), respond).0;
                if accept {
                    result.unwrap();
                    assert_eq!(receipt(&steer).phase, "acknowledged");
                } else {
                    assert!(matches!(result, Err(Failure::Input(_))));
                    assert_eq!(receipt(&steer).phase, "not_sent");
                }
                assert!(!d.busy(a).unwrap());
            })
            .await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn backpressured_provider_write_exits_and_releases_busy_launch() {
        with_writer(Protocol::Codex, async |d, a, mut frames, replies| {
            start_codex(&d, a, &mut frames, &replies).await;
            // Do not drain the bounded provider pipe. The last denial must stall.
            for id in 0..=frames.max_capacity() {
                replies
                    .send(json!({"method":"probe","id":id}))
                    .await
                    .unwrap();
            }
            timeout(WRITE_TIMEOUT + Duration::from_secs(1), replies.closed())
                .await
                .unwrap();
            assert!(frames.is_closed());
            assert!(!d.busy(a).unwrap());
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_and_session_creation_share_one_start_deadline() {
        for (p, initialize) in [
            (Protocol::Acp, false),
            (Protocol::Acp, true),
            (Protocol::Codex, false),
        ] {
            let (out, mut frames) = mpsc::channel(2);
            let (replies, input) = mpsc::channel(2);
            let mut wire = Fixture(out, input);
            let deadline = Instant::now() + START_TIMEOUT;
            let provider = async {
                if initialize {
                    assert_eq!(frames.recv().await.unwrap()["method"], "initialize");
                    tokio::time::sleep(START_TIMEOUT / 2).await;
                    replies
                        .send(json!({"id":1,"result":{"protocolVersion":1}}))
                        .await
                        .unwrap();
                }
                let frame = frames.recv().await.unwrap();
                if p == Protocol::Acp && !initialize {
                    assert_eq!(frame["method"], "initialize");
                } else {
                    assert_eq!(frame, p.open(2, "/tmp", None));
                }
            };
            let result =
                tokio::join!(open_session(&mut wire, p, "/tmp", None, deadline), provider).0;
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert!(Instant::now() < deadline + Duration::from_secs(5));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_but_healthy_start_on_a_busy_host_is_still_bound() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (_, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({"address":"t1","created_ms":12,"state":"live","name":"bot","template":"agy","labels":{"swarmhub.launch":key}})).unwrap();
        Protocol::Acp.pin(&history.db().unwrap(), &key).unwrap();
        // The wrapper reached its provider after 29 s, and the provider then used nearly all the time it has.
        let late = Duration::from_secs(29) + START_TIMEOUT - Duration::from_secs(1);
        let publish = async {
            tokio::time::sleep(late).await;
            let published = history.db().unwrap().execute(
                "UPDATE structured_launches SET endpoint='/tmp/turn',provider_session='late'
                 WHERE launch_key=?1 AND endpoint IS NULL",
                [&key],
            );
            assert_eq!(published.unwrap(), 1, "the session was given up too early");
        };
        let (bound, ()) = tokio::join!(bind(&history, &a, &key), publish);
        assert!(bound.is_ok());
        assert!(route(&history, &a, None).unwrap().unwrap().endpoint(&a).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_bind_fences_late_endpoint_publication() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (_, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({"address":"t1","created_ms":12,"state":"live","name":"bot","template":"codex","labels":{"swarmhub.launch":key}})).unwrap();
        let p = Protocol::Codex;
        p.pin(&history.db().unwrap(), &key).unwrap();
        let advance = async { tokio::time::advance(BIND_TIMEOUT).await };
        assert!(matches!(
            tokio::join!(biased; bind(&history,&a,&key), advance).0,
            Err(Failure::Input(_))
        ));
        let (out, _) = mpsc::channel(1);
        let (_, input) = mpsc::channel(1);
        assert!(
            serve(Fixture(out, input), p, history.file(), &key, "late")
                .await
                .is_err()
        );
        assert!(
            route(&history, &a, None)
                .unwrap()
                .unwrap()
                .endpoint(&a)
                .is_err()
        );
    }

    #[tokio::test]
    async fn codex_completion_before_start_response_finishes_matching_turn() {
        for started in [true, false] {
            with_writer(Protocol::Codex, async |d, a, mut frames, replies| {
                let respond = async {
                    assert_eq!(frames.recv().await.unwrap(), Protocol::Codex.prompt(3,"root","first"));
                    if started {
                        replies.send(json!({"method":"turn/started","params":{"threadId":"root","turn":{"id":"t"}}})).await.unwrap();
                    }
                    replies.send(completed("t")).await.unwrap();
                    replies.send(completed("other")).await.unwrap();
                    replies.send(json!({"id":3,"result":{"turn":{"id":"t"}}})).await.unwrap();
                };
                let (result, ()) = tokio::join!(d.submit(a, "first", None), respond);
                assert_eq!(result.unwrap().delivery.started, Some(true));
                assert!(!d.busy(a).unwrap());
                let r = receipt(&d);
                assert_eq!(r.phase, "acknowledged");
                assert_eq!(r.turn.as_deref(), Some("t"));
                assert_eq!(r.cursor, 2);
            }).await;
        }
    }

    #[tokio::test]
    async fn acp_direct_end_turn_confirms_delivery_but_cancellation_does_not() {
        for reason in ["end_turn", "cancelled"] {
            with_writer(Protocol::Acp, async |d, a, mut frames, replies| {
                let respond = async {
                    assert_eq!(
                        frames.recv().await.unwrap(),
                        Protocol::Acp.prompt(5, "root", "first")
                    );
                    replies
                        .send(json!({"jsonrpc":"2.0","id":5,"result":{"stopReason":reason}}))
                        .await
                        .unwrap();
                };
                let (result, ()) = tokio::join!(d.submit(a, "first", None), respond);
                assert!(!d.busy(a).unwrap());
                let r = receipt(&d);
                if reason == "end_turn" {
                    assert_eq!(result.unwrap().delivery.started, Some(true));
                    assert_eq!(r.phase, "acknowledged");
                    assert_eq!(r.turn.as_deref(), Some("5"));
                    assert_eq!(r.cursor, 1);
                } else {
                    assert!(matches!(result, Err(Failure::Uncertain)));
                    assert_eq!(r.cursor, 0);
                }
            })
            .await;
        }
    }

    #[tokio::test]
    async fn rejected_codex_steer_preserves_active_turn_until_completion() {
        with_writer(Protocol::Codex, async |d, a, mut frames, replies| {
            start_codex(&d, a, &mut frames, &replies).await;
            let (task, _) = d
                .history
                .start_task("core", a, "adjust", None, false, &[])
                .unwrap();
            let mut steer = route(d.history, a, Some(task)).unwrap().unwrap();
            steer.reference = Some(crate::CURRENT_TURN.into());
            let reject = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], "turn/steer");
                assert_eq!(frame["params"]["expectedTurnId"], "t");
                replies
                    .send(json!({"id":frame["id"],"error":{"code":-32602,"message":"rejected"}}))
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::join!(steer.steer(a, "adjust"), reject);
            assert!(matches!(result, Err(Failure::Input(_))));
            assert_eq!(receipt(&steer).phase, "not_sent");
            assert!(d.busy(a).unwrap());
            replies.send(completed("t")).await.unwrap();
            // The response to a subsequent request proves the writer processed completion.
            let probe = json!({"id":99,"method":"probe"});
            replies.send(probe.clone()).await.unwrap();
            assert_eq!(frames.recv().await.unwrap(), Protocol::Codex.deny(&probe));
            assert!(!d.busy(a).unwrap());
            assert_eq!(receipt(&d).phase, "acknowledged");
        })
        .await;
    }

    #[tokio::test]
    async fn private_writer_confirms_once_and_interrupts_only_its_turn() {
        for p in [Protocol::Codex, Protocol::Acp] {
            let first_id = if p == Protocol::Acp { 5 } else { 3 };
            let dir = tempfile::tempdir().unwrap();
            let history = History::open_at(&dir.path().join("workspace")).unwrap();
            let (task, key) = history
                .start_launch("core", "bot", "first", None, "{}", "")
                .unwrap()
                .unwrap();
            let a:Terminal=serde_json::from_value(json!({"address":"t1","created_ms":12,"state":"live","name":"bot","template":"codex","labels":{"swarmhub.launch":key}})).unwrap();
            {
                let db = history.db().unwrap();
                assert_eq!(configured(&db, Some("bot")).unwrap(), None);
                db.execute(
                    "INSERT INTO bot_turn_transports VALUES('bot',?1)",
                    [p.name()],
                )
                .unwrap();
                assert_eq!(configured(&db, Some("bot")).unwrap(), Some(p));
                assert_eq!(pinned(&db, &key).unwrap(), None);
                p.pin(&db, &key).unwrap();
                db.execute("UPDATE bot_turn_transports SET turn_transport='core'", [])
                    .unwrap();
                assert_eq!(pinned(&db, &key).unwrap(), Some(p));
                assert!(p.pin(&db, &key).is_err());
            }
            let (out, mut frames) = mpsc::channel(8);
            let (replies, input) = mpsc::channel(8);
            let server = serve(Fixture(out, input), p, history.file(), &key, "root");
            let client = async {
                bind(&history, &a, &key).await.unwrap();
                let direct = route(&history, &a, Some(task)).unwrap().unwrap();
                let submit = direct.submit(&a, "first", None);
                let respond = async {
                    let start = frames.recv().await.unwrap();
                    assert_eq!(start, p.prompt(first_id, "root", "first"));
                    if p == Protocol::Codex {
                        replies.send(json!({"method":"turn/started","params":{"threadId":"root","turn":{"id":"t"}}})).await.unwrap();
                        replies
                            .send(json!({"id":first_id,"result":{"turn":{"id":"t"}}}))
                            .await
                            .unwrap();
                    } else {
                        replies.send(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root","update":{"sessionUpdate":"agent_message_chunk"}}})).await.unwrap();
                    }
                };
                let (result, ()) = tokio::join!(submit, respond);
                assert_eq!(result.unwrap().delivery.started, Some(true));
                assert!(direct.submit(&a, "first", None).await.is_err());
                assert!(direct.submit(&a, "different", None).await.is_err());
                let interrupt = direct.interrupt_turn(&a);
                let stop = async {
                    let frame = frames.recv().await.unwrap();
                    assert_eq!(frame, p.cancel(first_id + 1, "root", "t"));
                    replies.send(if p==Protocol::Codex{
                        json!({"method":"turn/completed","params":{"threadId":"root","turn":{"id":"t","status":"interrupted"}}})
                    }else{json!({"jsonrpc":"2.0","id":first_id,"result":{"stopReason":"cancelled"}})}).await.unwrap();
                };
                assert_eq!(tokio::join!(interrupt, stop).0.unwrap(), "stopped");
                assert!(!direct.busy(&a).unwrap());
                let (next, _) = history
                    .start_task("core", &a, "second", None, false, &[])
                    .unwrap();
                let followup = route(&history, &a, Some(next)).unwrap().unwrap();
                let error = async {
                    let start = frames.recv().await.unwrap();
                    assert_eq!(start, p.prompt(first_id + 2, "root", "second"));
                    // Simulate losing the response after writing.
                    drop(replies);
                };
                let (lost, ()) = tokio::join!(followup.submit(&a, "second", None), error);
                assert!(matches!(lost, Err(Failure::Uncertain)));
                assert!(!followup.busy(&a).unwrap());
                assert_eq!(
                    latest(&history.db().unwrap(), &format!("task:{next}"))
                        .unwrap()
                        .unwrap()
                        .phase,
                    "uncertain"
                );
                assert_eq!(
                    latest(&history.db().unwrap(), &format!("task:{task}"))
                        .unwrap()
                        .unwrap()
                        .cursor,
                    2
                );
            };
            let (exit, ()) = timeout(Duration::from_secs(15), async {
                tokio::join!(server, client)
            })
            .await
            .unwrap();
            assert!(exit.is_err());
        }
    }

    #[tokio::test]
    async fn not_sent_retry_reclaims_after_backoff_with_exact_attempt_and_epoch() {
        with_writer(Protocol::Codex, async |d, a, mut frames, replies| {
            // Force a zero-write refusal on attempt 1 via guard mismatch.
            let first = d.submit(a, "first", Some("working")).await;
            assert!(matches!(first, Err(Failure::Rejected(kind, _)) if kind == "status_mismatch"));
            let r1 = receipt(&d);
            assert_eq!(r1.attempt, 1);
            assert_eq!(r1.phase, "not_sent");
            assert!(frames.is_empty());

            // Immediate retry (<5s backoff) must fail without hitting provider.
            assert!(d.submit(a, "first", Some("idle")).await.is_err());
            assert_eq!(receipt(&d).attempt, 1);
            assert!(frames.is_empty());

            // Simulate 6s elapsed since refusal and fence to a higher writer epoch (simulating restart).
            let mut db = history::connection(d.history.file()).unwrap();
            db.execute(
                "UPDATE dispatch_attempts SET updated_ms = updated_ms - 6000 WHERE logical_delivery=?1",
                [&r1.logical],
            )
            .unwrap();
            let (new_epoch, fenced) = init_epoch(&mut db, now()).unwrap();
            assert!(new_epoch > r1.epoch);
            assert_eq!(fenced, 1);
            drop(db);

            // Different payload digest must still be rejected even after backoff.
            assert!(d.submit(a, "tampered", Some("idle")).await.is_err());
            assert_eq!(receipt(&d).attempt, 1);
            assert!(frames.is_empty());

            // Matching payload digest after 5s backoff re-claims attempt 2 at new_epoch and succeeds.
            let respond = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], "turn/start");
                let id = frame["id"].as_u64().unwrap();
                replies
                    .send(json!({"id": id, "result": {"turn": {"id": "t-retry"}}}))
                    .await
                    .unwrap();
                replies
                    .send(json!({"method": "turn/started", "params": {"threadId": "root", "turn": {"id": "t-retry"}}}))
                    .await
                    .unwrap();
            };
            let (res, ()) = tokio::join!(d.submit(a, "first", Some("idle")), respond);
            assert_eq!(res.unwrap().delivery.started, Some(true));
            let r2 = receipt(&d);
            assert_eq!(r2.attempt, 2);
            assert_eq!(r2.epoch, new_epoch);
            assert_eq!(r2.phase, "acknowledged");
            assert_eq!(r2.turn.as_deref(), Some("t-retry"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_claim_that_waits_for_the_database_does_not_lose_the_message() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (task, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({"address":"t1","created_ms":12,"state":"live","name":"bot","template":"codex","labels":{"swarmhub.launch":key}})).unwrap();
        Protocol::Acp.pin(&history.db().unwrap(), &key).unwrap();
        let (out, mut frames) = mpsc::channel(8);
        let (replies, input) = mpsc::channel(8);
        // The wrapper is a process of its own: it keeps running while the server waits.
        let (file, launch) = (history.file().to_owned(), key.clone());
        let wrapper = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(serve(Fixture(out, input), Protocol::Acp, &file, &launch, "root"))
                .is_err()
        });
        bind(&history, &a, &key).await.unwrap();
        let direct = route(&history, &a, Some(task)).unwrap().unwrap();

        // Longer than the wrapper waits for a command, shorter than the 3 seconds a claim waits.
        let (locked, held) = std::sync::mpsc::channel();
        let file = history.file().to_owned();
        let other = std::thread::spawn(move || {
            let mut db = history::connection(&file).unwrap();
            let tx = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            locked.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(2400));
            drop(tx);
        });
        held.recv().unwrap();
        let provider = tokio::spawn(async move {
            if let Some(frame) = frames.recv().await {
                assert_eq!(frame["method"], "session/prompt");
                replies
                    .send(json!({"jsonrpc":"2.0","id":frame["id"],"result":{"stopReason":"end_turn"}}))
                    .await
                    .unwrap();
            }
        });
        let sent = direct.submit(&a, "first", Some("idle")).await;
        other.join().unwrap();
        let sent = sent.map(|sent| sent.delivery.started);
        assert!(matches!(sent, Ok(Some(true))), "the wrapper must get the message: {sent:?}");
        let r = receipt(&direct);
        assert_eq!((r.attempt, r.phase.as_str()), (1, "acknowledged"));
        provider.await.unwrap();
        assert!(wrapper.join().unwrap());
    }

    #[tokio::test]
    async fn a_message_the_wrapper_never_took_is_not_sent_and_the_next_attempt_goes_through() {
        with_writer(Protocol::Codex, async |d, a, mut frames, replies| {
            let endpoint = |path: &str| {
                d.history.db().unwrap().execute(
                    "UPDATE structured_launches SET endpoint=?2 WHERE launch_key=?1",
                    params![d.key, path],
                ).unwrap();
            };
            // The wrapper hangs up before it takes the intent.
            let (real, _) = d.endpoint(a).unwrap();
            let dir = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700)).tempdir().unwrap();
            let decoy = dir.path().join("turn");
            let listener = UnixListener::bind(&decoy).unwrap();
            std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o600)).unwrap();
            endpoint(decoy.to_str().unwrap());
            let hang_up = async {
                // The first connection only asks whether the wrapper is there.
                for _ in 0..2 {
                    drop(listener.accept().await.unwrap());
                }
            };
            let (first, ()) = tokio::join!(d.submit(a, "first", Some("idle")), hang_up);
            assert!(matches!(first, Err(Failure::Input(_))), "the attempt must be known as not sent");
            assert_eq!(receipt(&d).phase, "not_sent");

            // Too early for another attempt: still known as not sent.
            endpoint(&real);
            assert!(matches!(d.submit(a, "first", Some("idle")).await, Err(Failure::Input(_))));
            assert!(frames.is_empty());

            d.history.db().unwrap()
                .execute("UPDATE dispatch_attempts SET updated_ms=updated_ms-6000", []).unwrap();
            start_codex(&d, a, &mut frames, &replies).await;
            let sent = receipt(&d);
            assert_eq!((sent.attempt, sent.phase.as_str()), (2, "acknowledged"));
        })
        .await;
    }

    #[test]
    fn a_transport_of_another_program_is_skipped_for_the_launch_and_stays_saved() {
        use crate::{
            runtimes::{ModelAgent, ModelTarget},
            sessions::{BotSessionBackend, SessionBackendKind, set_bot_session_backend},
        };
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let on = |agent| Some(ModelTarget::Builtin(agent));
        let route = |target: Option<ModelTarget>| launch_route(&db, Some("b"), target.as_ref(), "claude").unwrap();
        let holder = |strict| {
            set_bot_session_backend(&db, "b", SessionBackendKind::Holder, strict).unwrap();
            BotSessionBackend { session_backend: SessionBackendKind::Holder, strict }
        };
        let plain = LaunchRoute { transport: None, backend: BotSessionBackend::default() };
        assert_eq!(route(on(ModelAgent::Claude)), Ok(plain));

        let backend = holder(false);
        set_bot_transport(&db, "b", "agy_acp").unwrap();
        let acp = LaunchRoute { transport: Some(Protocol::Acp), backend };
        assert_eq!(route(on(ModelAgent::Antigravity)), Ok(acp));
        for other in [on(ModelAgent::Claude), on(ModelAgent::Codex), None] {
            assert_eq!(route(other), Ok(plain));
        }
        assert_eq!(get_bot_transport(&db, "b").unwrap(), "agy_acp");
        // Strict means that the bot never runs outside the holder.
        holder(true);
        assert_eq!(route(on(ModelAgent::Claude)), Err(STRICT_HOLDER_UNFIT));
        assert!(route(on(ModelAgent::Antigravity)).is_ok());
    }

    #[test]
    fn a_session_without_a_structured_transport_never_starts_in_the_holder() {
        use crate::{
            runtimes::{ModelAgent, ModelTarget},
            sessions::{BotSessionBackend, SessionBackendKind, set_bot_session_backend},
        };
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let programs = [
            Some(ModelTarget::Builtin(ModelAgent::Claude)),
            Some(ModelTarget::Builtin(ModelAgent::OpenCode)),
            Some(ModelTarget::Builtin(ModelAgent::Codex)),
            Some(ModelTarget::Builtin(ModelAgent::Antigravity)),
            Some(ModelTarget::Environment),
            None,
        ];
        let route = |target: &Option<ModelTarget>| launch_route(&db, Some("b"), target.as_ref(), "claude").unwrap();
        let typed = LaunchRoute { transport: None, backend: BotSessionBackend::default() };

        // No transport row, and a row that says `core`, are the same.
        for explicit in [false, true] {
            if explicit {
                set_bot_transport(&db, "b", "core").unwrap();
            }
            set_bot_session_backend(&db, "b", SessionBackendKind::Holder, false).unwrap();
            for target in &programs {
                assert_eq!(route(target), Ok(typed));
            }
            // Strict means that the bot never runs outside the holder, so the launch is refused.
            set_bot_session_backend(&db, "b", SessionBackendKind::Holder, true).unwrap();
            for target in &programs {
                assert_eq!(route(target), Err(STRICT_HOLDER_TYPED));
            }
        }

        // With a transport that fits, the holder keeps the bot, strict or not.
        for strict in [false, true] {
            set_bot_session_backend(&db, "b", SessionBackendKind::Holder, strict).unwrap();
            let backend = BotSessionBackend { session_backend: SessionBackendKind::Holder, strict };
            for (name, protocol, agent) in [
                ("codex_rpc", Protocol::Codex, ModelAgent::Codex),
                ("agy_acp", Protocol::Acp, ModelAgent::Antigravity),
            ] {
                set_bot_transport(&db, "b", name).unwrap();
                assert_eq!(
                    route(&Some(ModelTarget::Builtin(agent))),
                    Ok(LaunchRoute { transport: Some(protocol), backend })
                );
            }
        }
    }

    #[tokio::test]
    async fn person_riders_reserve_all_sections_atomically_and_reclaim_on_retry() {
        with_writer(Protocol::Codex, async |d, a, mut frames, replies| {
            let bot_id = "bot-riders";
            let (r1, r2) = {
                let db = d.history.db().unwrap();
                db.execute(
                    "INSERT INTO bots(id, name, agent_name, created_ms, updated_ms) VALUES(?1, 'Comms', 'bot', 1, 1)",
                    [bot_id],
                )
                .unwrap();
                db.execute(
                    "UPDATE journal SET parent_bot_id=?1 WHERE launch_key=?2",
                    params![bot_id, &d.key],
                )
                .unwrap();
                let r1: i64 = db
                    .query_row(
                        "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms)
                         VALUES(?1,'message','[Message from Peer] FYI one','deferred',1,9999999999999) RETURNING id",
                        [bot_id],
                        |r| r.get(0),
                    )
                    .unwrap();
                let r2: i64 = db
                    .query_row(
                        "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms)
                         VALUES(?1,'message','[Message from Peer] FYI two','deferred',2,9999999999999) RETURNING id",
                        [bot_id],
                        |r| r.get(0),
                    )
                    .unwrap();
                (r1, r2)
            };

            // Without a task ID, structured launches keep riders deferred.
            let (unchanged, none) =
                crate::bots::desk::with_person_riders(d.history, a, "Hello bot".into());
            assert_eq!(unchanged, "Hello bot");
            assert!(none.is_empty());

            // With a task ID, deferred riders are selected WITHOUT pre-reserving bot_outbox
            // or bot_state; Direct::claim reserves them atomically inside its SQLite transaction.
            let task = d.task.unwrap();
            let (composed, riding) = crate::bots::desk::with_person_riders_for_task(
                d.history,
                a,
                Some(task),
                "Hello bot".into(),
            );
            assert_eq!(riding, vec![r1, r2]);
            assert!(composed.starts_with("Hello bot"));
            {
                let db = d.history.db().unwrap();
                for id in [r1, r2] {
                    let state: String = db
                        .query_row("SELECT state FROM bot_outbox WHERE id=?1", [id], |r| r.get(0))
                        .unwrap();
                    assert_eq!(state, "deferred", "must not pre-reserve before Direct::claim");
                    let has_section: bool = db
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key='section:'||?1)",
                            [id],
                            |r| r.get(0),
                        )
                        .unwrap();
                    assert!(!has_section, "must not write section state before Direct::claim");
                }
            }

            // Passing riding into Direct.riders reserves all riders atomically in Direct::claim
            // and records the person task + every reserved rider in dispatch_sections.
            let mut d = d;
            d.riders = riding;
            let respond = async {
                let frame = frames.recv().await.unwrap();
                let id = frame["id"].as_u64().unwrap();
                replies
                    .send(json!({"id": id, "result": {"turn": {"id": "t-riders"}}}))
                    .await
                    .unwrap();
                replies
                    .send(json!({"method": "turn/started", "params": {"threadId": "root", "turn": {"id": "t-riders"}}}))
                    .await
                    .unwrap();
            };
            let (res, ()) = tokio::join!(d.submit(a, &composed, Some("idle")), respond);
            res.unwrap();
            {
                let db = d.history.db().unwrap();
                for id in [r1, r2] {
                    let state: String = db
                        .query_row("SELECT state FROM bot_outbox WHERE id=?1", [id], |r| r.get(0))
                        .unwrap();
                    assert_eq!(state, "typing", "Direct::claim must reserve riders atomically");
                }
            }

            let recorded = sections(&d.history.db().unwrap(), &format!("task:{task}")).unwrap();
            assert_eq!(
                recorded,
                vec![
                    Section { task, outbox: None },
                    Section { task, outbox: Some(r1) },
                    Section { task, outbox: Some(r2) },
                ]
            );

            // Atomic rollback check: Direct::claim with an invalid/non-deferred rider reserves nothing.
            let (next_task, _) = d
                .history
                .start_task("core", a, "Next", None, false, &[])
                .unwrap();
            let r3: i64 = d
                .history
                .db()
                .unwrap()
                .query_row(
                    "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms)
                     VALUES(?1,'message','FYI three','deferred',3,9999999999999) RETURNING id",
                    [bot_id],
                    |r| r.get(0),
                )
                .unwrap();
            let mut partial = route(d.history, a, Some(next_task)).unwrap().unwrap();
            partial.riders = vec![r3, 999_999];
            assert!(partial.claim(a, "root", "Next").is_err());
            let r3_state: String = d
                .history
                .db()
                .unwrap()
                .query_row("SELECT state FROM bot_outbox WHERE id=?1", [r3], |r| r.get(0))
                .unwrap();
            assert_eq!(r3_state, "deferred");
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn monotonic_telemetry_records_queue_accept_and_first_delta_for_codex_and_acp() {
        for p in [Protocol::Codex, Protocol::Acp] {
            with_writer(p, async |d, a, mut frames, replies| {
                let respond = async {
                    let frame = frames.recv().await.unwrap();
                    let id = frame["id"].as_u64().unwrap();
                    tokio::time::advance(Duration::from_millis(25)).await;
                    if p == Protocol::Codex {
                        replies
                            .send(json!({"id": id, "result": {"turn": {"id": "t-tel"}}}))
                            .await
                            .unwrap();
                        replies
                            .send(json!({"method": "turn/started", "params": {"threadId": "root", "turn": {"id": "t-tel"}}}))
                            .await
                            .unwrap();
                    } else {
                        replies
                            .send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "root", "update": {"sessionUpdate": "agent_message_chunk"}}}))
                            .await
                            .unwrap();
                    }
                };
                let (res, ()) = tokio::join!(d.submit(a, "first", None), respond);
                res.unwrap();

                if p == Protocol::Codex {
                    tokio::time::advance(Duration::from_millis(40)).await;
                    replies
                        .send(json!({"method": "item/agentMessage/delta", "params": {"threadId": "root", "turnId": "t-tel", "delta": "hi"}}))
                        .await
                        .unwrap();
                    // Send a probe so we know the wrapper processed the delta before inspecting DB.
                    let probe = json!({"id": 77, "method": "probe"});
                    replies.send(probe.clone()).await.unwrap();
                    assert_eq!(frames.recv().await.unwrap(), Protocol::Codex.deny(&probe));
                }

                let rep = telemetry_report(&d.history.db().unwrap(), 10).unwrap();
                assert_eq!(rep.overall.samples, 1);
                let backend = &rep.by_backend[p.name()];
                assert_eq!(backend.samples, 1);
                assert!(backend.queue_delay.p50.is_some());
                assert!(backend.claim_to_accept.p50.unwrap() >= 25);
                if p == Protocol::Codex {
                    assert!(backend.time_to_first_delta.p50.unwrap() >= 65);
                } else {
                    assert!(backend.time_to_first_delta.p50.unwrap() >= 25);
                }
            })
            .await;
        }
    }

    #[tokio::test]
    async fn single_responder_approval_routing_accepts_only_on_allow_and_fails_closed_on_deny() {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("approvals.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();

        let responder = std::thread::spawn(move || {
            for response in [b'A', b'D', b'T', b'A', b'D'] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut len = [0u8; 4];
                stream.read_exact(&mut len).unwrap();
                let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
                stream.read_exact(&mut buf).unwrap();
                stream.write_all(&[response]).unwrap();
            }
        });

        let codex_cmd = json!({
            "id": 11,
            "method": "item/commandExecution/requestApproval",
            "params": {"command": "git status", "cwd": "/tmp/ws"}
        });
        // 1. Codex approved (b'A') -> accept
        assert_eq!(
            respond_request_with_policy(Protocol::Codex, "launch-1", &codex_cmd, Some(&sock), false, false).await,
            json!({"id": 11, "result": {"decision": "accept"}})
        );
        // 2. Codex denied (b'D') -> fail closed (decline)
        assert_eq!(
            respond_request_with_policy(Protocol::Codex, "launch-1", &codex_cmd, Some(&sock), false, false).await,
            json!({"id": 11, "result": {"decision": "decline"}})
        );
        // 3. Codex timeout/terminal fallback (b'T') -> fail closed (decline)
        assert_eq!(
            respond_request_with_policy(Protocol::Codex, "launch-1", &codex_cmd, Some(&sock), false, false).await,
            json!({"id": 11, "result": {"decision": "decline"}})
        );
        // Missing socket -> fail closed (decline) without contacting socket
        assert_eq!(
            respond_request_with_policy(Protocol::Codex, "launch-1", &codex_cmd, None, false, false).await,
            json!({"id": 11, "result": {"decision": "decline"}})
        );

        let acp_perm = json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "session/request_permission",
            "params": {
                "cwd": "/tmp/ws",
                "toolCall": {"title": "write_file", "rawInput": {"path": "/tmp/ws/a.txt"}},
                "options": [
                    {"optionId": "deny-1", "kind": "reject_once"},
                    {"optionId": "allow-1", "kind": "allow_once"}
                ]
            }
        });
        // 4. ACP approved (b'A') -> selects allow option
        assert_eq!(
            respond_request_with_policy(Protocol::Acp, "launch-1", &acp_perm, Some(&sock), false, true).await,
            json!({"jsonrpc": "2.0", "id": 22, "result": {"outcome": {"outcome": "selected", "optionId": "allow-1"}}})
        );
        // 5. ACP denied (b'D') -> selects reject_once option so the agent can recover instead of cancelling the turn
        assert_eq!(
            respond_request_with_policy(Protocol::Acp, "launch-1", &acp_perm, Some(&sock), false, true).await,
            json!({"jsonrpc": "2.0", "id": 22, "result": {"outcome": {"outcome": "selected", "optionId": "deny-1"}}})
        );
        // ACP approved decision with no allow option in params -> fail closed via reject_once when offered
        let acp_no_allow = json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "session/request_permission",
            "params": {
                "cwd": "/tmp/ws",
                "toolCall": {"title": "write_file", "rawInput": {}},
                "options": [{"optionId": "deny-1", "kind": "reject_once"}]
            }
        });
        assert_eq!(
            approval_response(Protocol::Acp, &acp_no_allow, Some(b'A')),
            json!({"jsonrpc": "2.0", "id": 23, "result": {"outcome": {"outcome": "selected", "optionId": "deny-1"}}})
        );

        // ACP approved decision with ONLY allow_always option -> fail closed via reject_once; NEVER select allow_always.
        let acp_only_always = json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "session/request_permission",
            "params": {
                "cwd": "/tmp/ws",
                "toolCall": {"title": "write_file", "rawInput": {}},
                "options": [
                    {"optionId": "always-1", "kind": "allow_always"},
                    {"optionId": "deny-1", "kind": "reject_once"}
                ]
            }
        });
        assert_eq!(
            approval_response(Protocol::Acp, &acp_only_always, Some(b'A')),
            json!({"jsonrpc": "2.0", "id": 24, "result": {"outcome": {"outcome": "selected", "optionId": "deny-1"}}})
        );
        // ACP deny with NO reject_once option falls back to cancelled.
        let acp_no_reject = json!({
            "jsonrpc": "2.0",
            "id": 26,
            "method": "session/request_permission",
            "params": {
                "cwd": "/tmp/ws",
                "toolCall": {"title": "write_file", "rawInput": {}},
                "options": [
                    {"optionId": "always-1", "kind": "allow_always"},
                    {"optionId": "once-1", "kind": "allow_once"}
                ]
            }
        });
        assert_eq!(
            Protocol::Acp.deny(&acp_no_reject),
            json!({"jsonrpc": "2.0", "id": 26, "result": {"outcome": {"outcome": "cancelled"}}})
        );
        // ACP deny matches optionId == "reject_once" when kind is omitted.
        let acp_reject_by_id = json!({
            "jsonrpc": "2.0",
            "id": 27,
            "method": "session/request_permission",
            "params": {
                "cwd": "/tmp/ws",
                "toolCall": {"title": "write_file", "rawInput": {}},
                "options": [{"optionId": "reject_once"}]
            }
        });
        assert_eq!(
            Protocol::Acp.deny(&acp_reject_by_id),
            json!({"jsonrpc": "2.0", "id": 27, "result": {"outcome": {"outcome": "selected", "optionId": "reject_once"}}})
        );
        // ACP approved decision with allow_always listed before allow_once -> MUST pick allow_once.
        let acp_always_and_once = json!({
            "jsonrpc": "2.0",
            "id": 25,
            "method": "session/request_permission",
            "params": {
                "cwd": "/tmp/ws",
                "toolCall": {"title": "write_file", "rawInput": {}},
                "options": [
                    {"optionId": "always-1", "kind": "allow_always"},
                    {"optionId": "once-1", "kind": "allow_once"}
                ]
            }
        });
        assert_eq!(
            approval_response(Protocol::Acp, &acp_always_and_once, Some(b'A')),
            json!({"jsonrpc": "2.0", "id": 25, "result": {"outcome": {"outcome": "selected", "optionId": "once-1"}}})
        );

        responder.join().unwrap();
    }

    #[test]
    fn readonly_core_files_guard_denies_mutating_tools_even_when_approved() {
        let protected = vec!["/tmp/herdr-core-files".to_owned()];
        // Direct mutating tools & additional tool names.
        for tool in [
            "write_file",
            "edit_file",
            "MultiEdit",
            "NotebookEdit",
            "apply_patch",
            "move_file",
            "Bash",
            "run_command",
            "shell",
            "unknown_custom_writer",
        ] {
            assert!(
                denies_readonly_core_files(
                    tool,
                    "/tmp/bot",
                    &json!({"path": "/tmp/herdr-core-files/secret.txt"}),
                    &protected
                ),
                "expected deny for tool {tool}"
            );
        }
        assert!(denies_readonly_core_files(
            "edit_file",
            "/tmp/herdr-core-files",
            &json!({}),
            &protected
        ));
        // Relative path resolution against cwd + lexical normalization (./, ../, //).
        assert!(denies_readonly_core_files(
            "write_file",
            "/tmp/bot",
            &json!({"path": "../herdr-core-files/./sub/..//secret.txt"}),
            &protected
        ));
        // Shell commands referencing core_files via absolute, relative, redirection, env, or cd.
        for cmd in [
            "rm -rf /tmp/herdr-core-files/secret.txt",
            "echo pwn >../herdr-core-files/pwn.txt",
            "F=/tmp/herdr-core-files/a && touch $F",
            "cd .. && rm herdr-core-files/secret.txt",
            "sh -c \"cat /tmp/herdr-core-files/x\"",
            "sh -c 'echo pwn > ../herdr-core-files/pwn.txt'",
            "rm /tmp/\"herdr-core-files\"/secret.txt",
        ] {
            assert!(
                denies_readonly_core_files("Bash", "/tmp/bot", &json!({"command": cmd}), &protected),
                "expected shell deny for {cmd}"
            );
        }
        // Symlink prefix pointing to core_files with non-existent leaf target.
        let tmp = tempfile::tempdir().unwrap();
        let real_core = tmp.path().join("core-files");
        std::fs::create_dir_all(&real_core).unwrap();
        let link = tmp.path().join("shortcut");
        std::os::unix::fs::symlink(&real_core, &link).unwrap();
        let real_protected = crate::service::safe_core_files_paths(&real_core);
        assert!(denies_readonly_core_files(
            "write_file",
            tmp.path().to_str().unwrap(),
            &json!({"path": link.join("nonexistent-new-file.txt").to_str().unwrap()}),
            &real_protected
        ));
        assert!(denies_readonly_core_files(
            "Bash",
            tmp.path().to_str().unwrap(),
            &json!({"command": "echo hi > shortcut/new-file.txt"}),
            &real_protected
        ));
        assert!(denies_readonly_core_files(
            "write_file",
            tmp.path().to_str().unwrap(),
            &json!({"path": "nonexistent/../shortcut/new-file.txt"}),
            &real_protected
        ));
        // ACP toolCall.kind classification + locations inspection (fail closed on mutating/unknown kinds).
        for kind in ["edit", "delete", "move", "execute", "custom_mutator"] {
            let acp_frame = json!({
                "jsonrpc": "2.0", "id": 1, "method": "session/request_permission",
                "params": {
                    "cwd": "/tmp/bot",
                    "toolCall": {
                        "title": "Friendly action title",
                        "kind": kind,
                        "locations": [{"path": "../herdr-core-files/doc.md"}],
                        "rawInput": {}
                    }
                }
            });
            assert!(
                denies_readonly_core_files_frame(
                    Protocol::Acp,
                    &acp_frame,
                    "Friendly action title",
                    "/tmp/bot",
                    &json!({}),
                    &protected
                ),
                "expected ACP deny for kind {kind}"
            );
        }
        let acp_read = json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/request_permission",
            "params": {
                "cwd": "/tmp/bot",
                "toolCall": {
                    "title": "Read file",
                    "kind": "read",
                    "locations": [{"path": "/tmp/herdr-core-files/readme.md"}],
                    "rawInput": {"path": "/tmp/herdr-core-files/readme.md"}
                }
            }
        });
        assert!(!denies_readonly_core_files_frame(
            Protocol::Acp,
            &acp_read,
            "Read file",
            "/tmp/bot",
            &json!({"path": "/tmp/herdr-core-files/readme.md"}),
            &protected
        ));
        // Read-only tools and sibling directory prefixes must NOT be falsely denied.
        assert!(!denies_readonly_core_files(
            "read_file",
            "/tmp/bot",
            &json!({"path": "/tmp/herdr-core-files/readme.md"}),
            &protected
        ));
        assert!(!denies_readonly_core_files(
            "write_file",
            "/tmp/bot",
            &json!({"path": "/tmp/herdr-core-files-other/ok.txt"}),
            &protected
        ));
        assert!(!denies_readonly_core_files(
            "Bash",
            "/tmp/bot",
            &json!({"command": "echo ok > /tmp/herdr-core-files-other/ok.txt"}),
            &protected
        ));
    }

    #[test]
    fn codex_command_string_quotes_array_args_and_fails_closed_on_non_strings() {
        assert_eq!(
            codex_command_string(&json!({"command": "  git status  "})).as_deref(),
            Some("git status")
        );
        assert_eq!(
            codex_command_string(&json!({"command": ["git", "status", "-s"]})).as_deref(),
            Some("git status -s")
        );
        assert_eq!(
            codex_command_string(&json!({"command": ["echo", "hello world", "a'b", "; rm -rf /"]}))
                .as_deref(),
            Some("echo 'hello world' 'a'\\''b' '; rm -rf /'")
        );
        // Fail closed on non-string elements even when parsedCmd is present.
        assert_eq!(
            codex_command_string(&json!({"command": ["rm", 123, "-rf"], "parsedCmd": "rm -rf"})),
            None
        );
        assert_eq!(
            codex_command_string(&json!({"command": ["echo", null], "parsedCmd": "echo"})),
            None
        );
        assert_eq!(codex_command_string(&json!({"command": []})), None);
        assert_eq!(codex_command_string(&json!({"command": [""]})), None);
        assert_eq!(
            codex_command_string(&json!({"parsedCmd": "ls -la"})).as_deref(),
            Some("ls -la")
        );
    }

    #[tokio::test]
    async fn serve_run_stays_responsive_to_interrupt_while_approval_rpc_is_blocked() {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (task, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({
            "address": "t1", "created_ms": 12, "state": "live", "name": "bot",
            "template": "codex", "labels": {"swarmhub.launch": key}
        }))
        .unwrap();
        Protocol::Codex.pin(&history.db().unwrap(), &key).unwrap();

        let approval_sock = dir.path().join("approvals.sock");
        let approval_listener = std::os::unix::net::UnixListener::bind(&approval_sock).unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let responder = std::thread::spawn(move || {
            let (mut stream, _) = approval_listener.accept().unwrap();
            let mut len = [0u8; 4];
            stream.read_exact(&mut len).unwrap();
            let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
            stream.read_exact(&mut buf).unwrap();
            // Hold approval RPC blocked until main test proves interrupt completed.
            let _ = release_rx.recv();
            let _ = stream.write_all(&[b'A']);
        });

        let (out, mut frames) = mpsc::channel(16);
        let (replies, input) = mpsc::channel(16);
        let server = serve_with_approval_socket(
            Fixture(out, input),
            Protocol::Codex,
            history.file(),
            &key,
            "root",
            Some(approval_sock),
            false,
        );
        let client = async {
            bind(&history, &a, &key).await.unwrap();
            let d = route(&history, &a, Some(task)).unwrap().unwrap();
            start_codex(&d, &a, &mut frames, &replies).await;

            // Provider sends an approval request that blocks on the approval socket.
            replies
                .send(json!({
                    "id": 77,
                    "method": "item/commandExecution/requestApproval",
                    "params": {"command": "git status", "cwd": "/tmp/ws"}
                }))
                .await
                .unwrap();

            // While the approval RPC is blocked, interrupt IPC must still flow immediately.
            let cancel_provider = async {
                let frame = timeout(Duration::from_secs(2), frames.recv())
                    .await
                    .expect("interrupt must not stall behind pending approval")
                    .unwrap();
                assert_eq!(frame["method"], "turn/interrupt");
                replies
                    .send(json!({
                        "method": "turn/completed",
                        "params": {"threadId": "root", "turn": {"id": "t", "status": "interrupted"}}
                    }))
                    .await
                    .unwrap();
            };
            let (res, ()) = tokio::join!(d.interrupt_turn(&a), cancel_provider);
            res.unwrap();

            // Now release the blocked approval RPC and verify its response arrives on the wire.
            let _ = release_tx.send(());
            let approval_reply = timeout(Duration::from_secs(2), frames.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(approval_reply, json!({"id": 77, "result": {"decision": "accept"}}));
            drop(replies);
        };
        let (exit, ()) = timeout(Duration::from_secs(10), async { tokio::join!(server, client) })
            .await
            .unwrap();
        assert!(exit.is_err());
        responder.join().unwrap();
    }

    #[tokio::test]
    async fn acp_fallback_reply_preserves_full_text_above_32kib_while_bounding_draft() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (task, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({
            "address": "t1", "created_ms": 12, "state": "live", "name": "bot",
            "template": "antigravity", "labels": {"swarmhub.launch": key}
        }))
        .unwrap();
        history.finish(task, history::State::Sent, None, Some(&a)).unwrap();
        let (t1, _) = history.start_task("core", &a, "Big prompt", None, false, &[]).unwrap();
        Protocol::Acp.pin(&history.db().unwrap(), &key).unwrap();

        let feed_path = history.file().with_file_name("replies.sock");
        let feed_listener = UnixListener::bind(&feed_path).unwrap();
        let draft_task = tokio::spawn(async move {
            let (mut sock, _) = feed_listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                lines.push(serde_json::from_str::<Value>(&line).unwrap());
            }
            lines
        });

        let chunk_a = "A".repeat(20 * 1024);
        let chunk_b = "B".repeat(20 * 1024);
        let chunk_c = "C".repeat(8 * 1024);
        let expected_full = format!("{chunk_a}{chunk_b}{chunk_c}");
        assert_eq!(expected_full.len(), 48 * 1024);

        let (out, mut frames) = mpsc::channel(8);
        let (replies, input) = mpsc::channel(8);
        let server = serve(Fixture(out, input), Protocol::Acp, history.file(), &key, "acp-big");
        let client = async {
            bind(&history, &a, &key).await.unwrap();
            let direct = route(&history, &a, Some(t1)).unwrap().unwrap();
            let respond = async {
                let frame = frames.recv().await.unwrap();
                let id = frame["id"].as_u64().unwrap();
                for chunk in [&chunk_a, &chunk_b, &chunk_c] {
                    replies
                        .send(json!({
                            "jsonrpc": "2.0", "method": "session/update",
                            "params": {"sessionId": "acp-big", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": chunk}}}
                        }))
                        .await
                        .unwrap();
                }
                replies
                    .send(json!({
                        "jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}
                    }))
                    .await
                    .unwrap();
            };
            tokio::join!(direct.submit(&a, "Big prompt", None), respond).0.unwrap();
            let probe = json!({"jsonrpc": "2.0", "id": 99, "method": "probe"});
            replies.send(probe.clone()).await.unwrap();
            assert_eq!(frames.recv().await.unwrap(), Protocol::Acp.deny(&probe));
            drop(replies);
        };
        let (exit, ()) = timeout(Duration::from_secs(10), async { tokio::join!(server, client) })
            .await
            .unwrap();
        assert!(exit.is_err());

        let drafts = timeout(Duration::from_secs(5), draft_task).await.unwrap().unwrap();
        assert!(!drafts.is_empty());
        assert!(drafts.iter().all(|d| d["text"].as_str().unwrap().len() <= ACP_DRAFT_LIMIT));
        assert_eq!(drafts.last().unwrap()["text"].as_str().unwrap().len(), ACP_DRAFT_LIMIT);

        let saved_reply: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id DESC LIMIT 1",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved_reply.len(), expected_full.len());
        assert_eq!(saved_reply, expected_full);
    }

    #[tokio::test]
    async fn acp_session_update_streams_drafts_usage_and_reply_fallback_when_hooks_absent() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (task, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({
            "address": "t1", "created_ms": 12, "state": "live", "name": "bot",
            "template": "antigravity", "labels": {"swarmhub.launch": key}
        }))
        .unwrap();
        history.finish(task, history::State::Sent, None, Some(&a)).unwrap();
        let (t1, _) = history.start_task("core", &a, "Prompt one", None, false, &[]).unwrap();
        Protocol::Acp.pin(&history.db().unwrap(), &key).unwrap();

        let feed_path = history.file().with_file_name("replies.sock");
        let feed_listener = UnixListener::bind(&feed_path).unwrap();
        let draft_task = tokio::spawn(async move {
            let (mut sock, _) = feed_listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                lines.push(serde_json::from_str::<Value>(&line).unwrap());
            }
            lines
        });

        let (out, mut frames) = mpsc::channel(8);
        let (replies, input) = mpsc::channel(8);
        let server = serve(Fixture(out, input), Protocol::Acp, history.file(), &key, "acp-sess");
        let client = async {
            bind(&history, &a, &key).await.unwrap();
            let direct = route(&history, &a, Some(t1)).unwrap().unwrap();
            let respond = async {
                let frame = frames.recv().await.unwrap();
                let id = frame["id"].as_u64().unwrap();
                replies
                    .send(json!({
                        "jsonrpc": "2.0", "method": "session/update",
                        "params": {"sessionId": "acp-sess", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Part 1 "}}}
                    }))
                    .await
                    .unwrap();
                replies
                    .send(json!({
                        "jsonrpc": "2.0", "method": "session/update",
                        "params": {"sessionId": "acp-sess", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Part 2"}}}
                    }))
                    .await
                    .unwrap();
                replies
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"stopReason": "end_turn", "usage": {"inputTokens": 40, "outputTokens": 15, "totalTokens": 55}}
                    }))
                    .await
                    .unwrap();
            };
            tokio::join!(direct.submit(&a, "Prompt one", None), respond).0.unwrap();
            // Probe ensures completion processing finished before inspecting DB.
            let probe = json!({"jsonrpc": "2.0", "id": 99, "method": "probe"});
            replies.send(probe.clone()).await.unwrap();
            assert_eq!(frames.recv().await.unwrap(), Protocol::Acp.deny(&probe));
            drop(replies);
        };
        let (exit, ()) = timeout(Duration::from_secs(10), async { tokio::join!(server, client) })
            .await
            .unwrap();
        assert!(exit.is_err());

        let drafts = timeout(Duration::from_secs(5), draft_task).await.unwrap().unwrap();
        assert_eq!(drafts.len(), 2);
        assert_eq!(drafts[0]["key"], key);
        assert_eq!(drafts[0]["text"], "Part 1 ");
        assert_eq!(drafts[1]["text"], "Part 1 Part 2");

        let db = history.db().unwrap();
        let saved_reply: String = db
            .query_row(
                "SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id DESC LIMIT 1",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved_reply, "Part 1 Part 2");
        let usage_raw: String = db
            .query_row("SELECT session_usage FROM journal WHERE launch_key=?1", [&key], |r| r.get(0))
            .unwrap();
        let usage_val: Value = serde_json::from_str(&usage_raw).unwrap();
        assert_eq!(usage_val["total_tokens"], 55);
    }

    #[tokio::test]
    async fn fault_injection_crash_before_and_after_write_and_delayed_late_ack() {
        // 1. Crash before write (guard mismatch -> zero_write -> not_sent) never writes to provider.
        // 2. Crash after write (provider drops stream before ACK -> uncertain -> cutoff unconfirmed -> late-ACK repair -> acknowledged).
        with_writer(Protocol::Codex, async |d, a, mut frames, replies| {
            let refused = d.submit(a, "first", Some("working")).await;
            assert!(matches!(refused, Err(Failure::Rejected(kind, _)) if kind == "status_mismatch"));
            assert_eq!(receipt(&d).phase, "not_sent");
            assert!(frames.is_empty());

            // Advance backoff + simulate crash/restart epoch bump.
            let mut db = history::connection(d.history.file()).unwrap();
            db.execute(
                "UPDATE dispatch_attempts SET updated_ms = updated_ms - 6000 WHERE logical_delivery=?1",
                [format!("task:{}", d.task.unwrap())],
            )
            .unwrap();
            let (epoch2, _) = init_epoch(&mut db, now()).unwrap();
            assert!(epoch2 >= 2);
            drop(db);

            // Attempt 2 writes to provider, then provider crashes before ACK -> uncertain.
            let crash_after_write = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], "turn/start");
                drop(replies);
            };
            let (res, ()) = tokio::join!(d.submit(a, "first", Some("idle")), crash_after_write);
            assert!(matches!(res, Err(Failure::Uncertain)));
            let r = receipt(&d);
            assert_eq!(r.attempt, 2);
            assert_eq!(r.epoch, epoch2);
            assert_eq!(r.phase, "uncertain");

            // Reconciler closes expired uncertain -> unconfirmed, then repairs late reply receipt -> acknowledged.
            let rep = crate::dispatch::reconcile_once(d.history, r.deadline + 100).unwrap();
            assert_eq!(rep.cutoffs, 1);
            assert_eq!(receipt(&d).phase, "unconfirmed");

            let db = d.history.db().unwrap();
            let reply_id: i64 = db
                .query_row(
                    "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                     VALUES('core','t1',12,'bot','reply','received','late ok',9999999) RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO task_reply_receipts(task, reply) VALUES(?1, ?2)",
                params![d.task.unwrap(), reply_id],
            )
            .unwrap();
            drop(db);

            let rep2 = crate::dispatch::reconcile_once(d.history, r.deadline + 200).unwrap();
            assert_eq!(rep2.late_acks, 1);
            assert_eq!(receipt(&d).phase, "acknowledged");
        })
        .await;
    }

    #[test]
    fn acp_tool_name_normalization_satisfies_approval_contract_and_protects_core_files() {
        let is_valid = |s: &str| {
            !s.is_empty()
                && s.len() <= 256
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        };

        assert_eq!(
            normalize_acp_tool_name("Run command: ls -la /tmp").as_deref(),
            Some("Run_command:_ls_-la_tmp")
        );
        assert_eq!(
            normalize_acp_tool_name("  write_file  ").as_deref(),
            Some("write_file")
        );
        assert_eq!(normalize_acp_tool_name("   !!!   "), None);
        let long = format!("run {}", "a".repeat(300));
        let norm_long = normalize_acp_tool_name(&long).unwrap();
        assert!(is_valid(&norm_long));
        assert!(norm_long.len() <= 256);

        let frame = json!({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "session/request_permission",
            "params": {
                "sessionId": "acp-s1",
                "cwd": "/workspace",
                "toolCall": {
                    "title": "Run command: echo hi",
                    "kind": "execute",
                    "rawInput": {"command": "echo hi"}
                },
                "options": [
                    {"optionId": "once", "kind": "allow_once"},
                    {"optionId": "deny", "kind": "reject_once"}
                ]
            }
        });
        let (provider, tool, cwd, input) = approval_query(Protocol::Acp, &frame).unwrap();
        assert!(matches!(provider, crate::approvals::Provider::AntigravityTool));
        assert_eq!(tool, "Run_command:_echo_hi");
        assert!(is_valid(&tool));
        assert_eq!(cwd, "/workspace");
        assert_eq!(input["title"], "Run command: echo hi");
        assert_eq!(input["kind"], "execute");
        assert_eq!(input["command"], "echo hi");

        // Punctuation-only title falls back to `kind`.
        let fallback_frame = json!({
            "jsonrpc": "2.0",
            "id": 78,
            "method": "session/request_permission",
            "params": {
                "sessionId": "acp-s1",
                "toolCall": {
                    "title": "!!!",
                    "kind": "execute",
                    "rawInput": {"command": "touch /protected/core-files/x"}
                }
            }
        });
        let (_, fb_tool, fb_cwd, fb_input) = approval_query(Protocol::Acp, &fallback_frame).unwrap();
        assert_eq!(fb_tool, "execute");
        assert!(is_valid(&fb_tool));
        assert!(denies_readonly_core_files_frame(
            Protocol::Acp,
            &fallback_frame,
            &fb_tool,
            &fb_cwd,
            &fb_input,
            &["/protected/core-files".to_owned()],
        ));
    }

    #[tokio::test]
    async fn acp_completion_and_error_always_clear_session_active_task_and_active_logical() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (launch_task, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({
            "address": "t1", "created_ms": 12, "state": "live", "name": "bot",
            "template": "antigravity", "labels": {"swarmhub.launch": key}
        }))
        .unwrap();
        history.finish(launch_task, history::State::Sent, None, Some(&a)).unwrap();
        let (t1, _) = history.start_task("core", &a, "Prompt one", None, false, &[]).unwrap();
        let (t2, _) = history.start_task("core", &a, "Prompt two", None, false, &[]).unwrap();
        let (t3, _) = history.start_task("core", &a, "Prompt three", None, false, &[]).unwrap();
        Protocol::Acp.pin(&history.db().unwrap(), &key).unwrap();

        let (out, mut frames) = mpsc::channel(8);
        let (replies, input) = mpsc::channel(8);
        let server = serve(Fixture(out, input), Protocol::Acp, history.file(), &key, "acp-clear");
        let client = async {
            bind(&history, &a, &key).await.unwrap();

            let active_task = || -> Option<i64> {
                history
                    .db()
                    .unwrap()
                    .query_row(
                        "SELECT task_id FROM session_active_task WHERE launch_key=?1",
                        [&key],
                        |r| r.get(0),
                    )
                    .optional()
                    .unwrap()
            };
            let active_logical = || -> Option<String> {
                history
                    .db()
                    .unwrap()
                    .query_row(
                        "SELECT active_logical FROM structured_launches WHERE launch_key=?1",
                        [&key],
                        |r| r.get(0),
                    )
                    .unwrap()
            };

            // 1. Non-end_turn (`refusal`) clears session_active_task and active_logical.
            history.set_active_task(&key, t1, false).unwrap();
            let d1 = route(&history, &a, Some(t1)).unwrap().unwrap();
            let r1 = async {
                let frame = frames.recv().await.unwrap();
                let id = frame["id"].as_u64().unwrap();
                replies
                    .send(json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"refusal"}}))
                    .await
                    .unwrap();
            };
            let _ = tokio::join!(d1.submit(&a, "Prompt one", None), r1);
            let probe = json!({"jsonrpc":"2.0","id":901,"method":"probe"});
            replies.send(probe.clone()).await.unwrap();
            assert_eq!(frames.recv().await.unwrap(), Protocol::Acp.deny(&probe));
            assert_eq!(active_task(), None);
            assert_eq!(active_logical(), None);

            // 2. `end_turn` with empty/whitespace reply still clears session_active_task and active_logical.
            history.set_active_task(&key, t2, false).unwrap();
            let d2 = route(&history, &a, Some(t2)).unwrap().unwrap();
            let r2 = async {
                let frame = frames.recv().await.unwrap();
                let id = frame["id"].as_u64().unwrap();
                replies
                    .send(json!({
                        "jsonrpc":"2.0","method":"session/update",
                        "params":{"sessionId":"acp-clear","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"   \n  "}}}
                    }))
                    .await
                    .unwrap();
                replies
                    .send(json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}}))
                    .await
                    .unwrap();
            };
            tokio::join!(d2.submit(&a, "Prompt two", None), r2).0.unwrap();
            let probe2 = json!({"jsonrpc":"2.0","id":902,"method":"probe"});
            replies.send(probe2.clone()).await.unwrap();
            assert_eq!(frames.recv().await.unwrap(), Protocol::Acp.deny(&probe2));
            assert_eq!(active_task(), None);
            assert_eq!(active_logical(), None);

            // 3. Fatal protocol error mid-turn clears session_active_task and active_logical on exit.
            history.set_active_task(&key, t3, false).unwrap();
            let d3 = route(&history, &a, Some(t3)).unwrap().unwrap();
            let r3 = async {
                let frame = frames.recv().await.unwrap();
                let id = frame["id"].as_u64().unwrap();
                replies
                    .send(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"boom"}}))
                    .await
                    .unwrap();
            };
            let _ = tokio::join!(d3.submit(&a, "Prompt three", None), r3);
            drop(replies);
        };
        let (exit, ()) = timeout(Duration::from_secs(10), async { tokio::join!(server, client) })
            .await
            .unwrap();
        assert!(exit.is_err());

        let db = history.db().unwrap();
        let remaining_task: Option<i64> = db
            .query_row(
                "SELECT task_id FROM session_active_task WHERE launch_key=?1",
                [&key],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        let remaining_logical: Option<String> = db
            .query_row(
                "SELECT active_logical FROM structured_launches WHERE launch_key=?1",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_task, None);
        assert_eq!(remaining_logical, None);
    }

    /// Hands an ACP provider the first message and has it say `text`. Returns the id of the prompt, which is still open.
    async fn start_acp_prompt(
        d: &Direct<'_>,
        a: &Terminal,
        frames: &mut Receiver<Value>,
        replies: &Sender<Value>,
        text: &str,
    ) -> Value {
        let provider = async {
            let frame = frames.recv().await.unwrap();
            assert_eq!(frame["method"], "session/prompt");
            replies
                .send(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root",
                    "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}}))
                .await
                .unwrap();
            frame["id"].clone()
        };
        let (sent, id) = tokio::join!(d.submit(a, "first", Some("idle")), provider);
        sent.unwrap();
        assert!(d.busy(a).unwrap());
        id
    }

    #[tokio::test]
    async fn the_wrapper_frees_a_turn_that_it_does_not_run_and_keeps_the_one_that_it_runs() {
        with_writer(Protocol::Acp, async |d, a, mut frames, replies| {
            // Left in the journal, while nothing runs here. No message would ever get past it.
            d.history.db().unwrap().execute("UPDATE structured_launches SET active_logical='task:999'", []).unwrap();
            assert_eq!(d.held_by(a).unwrap(), Some(("task:999".into(), 999)));
            assert!(!d.settle(a, "task:998").await.unwrap(), "the journal names another turn");
            let mut db = history::connection(d.history.file()).unwrap();
            assert!(!free_turn(&mut db, &d.key, "replaced", "task:999").unwrap(), "the turn is that of another session");
            drop(db);
            assert!(d.busy(a).unwrap());
            assert!(d.settle(a, "task:999").await.unwrap());
            assert_eq!(d.held_by(a).unwrap(), None);
            assert!(!d.settle(a, "task:999").await.unwrap(), "there is nothing left to free");

            let id = start_acp_prompt(&d, a, &mut frames, &replies, "Working on it.").await;
            let (logical, _) = d.held_by(a).unwrap().unwrap();
            assert!(!d.settle(a, &logical).await.unwrap());
            assert!(d.busy(a).unwrap(), "a turn that runs is never freed");
            assert!(!d.stop(a, "task:999").await.unwrap(), "only the named turn is stopped");
            assert!(frames.try_recv().is_err(), "the provider was told nothing");

            let cancelled = async {
                assert_eq!(frames.recv().await.unwrap()["method"], "session/cancel");
                replies.send(json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"cancelled"}})).await.unwrap();
            };
            assert!(tokio::join!(d.stop(a, &logical), cancelled).0.unwrap());
            assert!(!d.busy(a).unwrap());
        })
        .await;
    }

    #[tokio::test]
    async fn an_acp_turn_whose_reply_the_transcript_already_gave_frees_the_session() {
        with_writer(Protocol::Acp, async |d, a, mut frames, replies| {
            let id = start_acp_prompt(&d, a, &mut frames, &replies, "The build is green.").await;
            let task = d.task.unwrap();
            d.history.set_active_task(&d.key, task, false).unwrap();
            {
                let db = d.history.db().unwrap();
                db.execute(
                    "INSERT OR REPLACE INTO antigravity_dispatches(task,launch,conversation,dispatched_ms,after_step,prompt_hash)
                     VALUES(?1,?2,'root',?3,-1,'hash')",
                    params![task, d.key, now()],
                )
                .unwrap();
                db.execute(
                    "INSERT INTO journal(reply_for,core_id,agent,kind,state,text,at_ms,event_key)
                     VALUES(?1,'core','bot','reply','received','The build is green.',?2,'agy:root:3')",
                    params![d.key, now()],
                )
                .unwrap();
            }
            replies.send(json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}})).await.unwrap();
            idle(&d, a).await;

            let db = d.history.db().unwrap();
            let count = |sql: &str| -> i64 { db.query_row(sql, [], |r| r.get(0)).unwrap() };
            assert_eq!(count("SELECT count(*) FROM journal WHERE kind='reply'"), 1, "it is not saved twice");
            assert_eq!(count("SELECT count(*) FROM task_reply_receipts"), 1);
            assert_eq!(count("SELECT count(*) FROM session_active_task"), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn codex_rpc_acks_and_records_telemetry_when_turn_started_races_or_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (launch_task, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({
            "address": "t1", "created_ms": 12, "state": "live", "name": "bot",
            "template": "codex", "labels": {"swarmhub.launch": key}
        }))
        .unwrap();
        history.finish(launch_task, history::State::Sent, None, Some(&a)).unwrap();
        let (t1, _) = history.start_task("core", &a, "Prompt one", None, false, &[]).unwrap();
        let (t2, _) = history.start_task("core", &a, "Prompt two", None, false, &[]).unwrap();
        Protocol::Codex.pin(&history.db().unwrap(), &key).unwrap();

        let (out, mut frames) = mpsc::channel(8);
        let (replies, input) = mpsc::channel(8);
        let server = serve(Fixture(out, input), Protocol::Codex, history.file(), &key, "cdx-s1");
        let client = async {
            bind(&history, &a, &key).await.unwrap();

            // 1. Early `turn/completed` arrives BEFORE `turn/start` response (and no `turn/started`).
            history.set_active_task(&key, t1, false).unwrap();
            let d1 = route(&history, &a, Some(t1)).unwrap().unwrap();
            let r1 = async {
                let frame = frames.recv().await.unwrap();
                let id = frame["id"].as_u64().unwrap();
                replies
                    .send(json!({
                        "method": "turn/completed",
                        "params": {"threadId": "cdx-s1", "turn": {"id": "turn-race", "status": "completed"}}
                    }))
                    .await
                    .unwrap();
                replies
                    .send(json!({"id": id, "result": {"turn": {"id": "turn-race"}}}))
                    .await
                    .unwrap();
            };
            tokio::join!(d1.submit(&a, "Prompt one", None), r1).0.unwrap();
            let probe1 = json!({"id": 801, "method": "probe"});
            replies.send(probe1.clone()).await.unwrap();
            assert_eq!(frames.recv().await.unwrap(), Protocol::Codex.deny(&probe1));

            // 2. `turn/start` response followed by item delta (no `turn/started`) then `turn/completed`.
            history.set_active_task(&key, t2, false).unwrap();
            let d2 = route(&history, &a, Some(t2)).unwrap().unwrap();
            let r2 = async {
                let frame = frames.recv().await.unwrap();
                let id = frame["id"].as_u64().unwrap();
                replies
                    .send(json!({"id": id, "result": {"turn": {"id": "turn-no-start"}}}))
                    .await
                    .unwrap();
                replies
                    .send(json!({
                        "method": "item/agentMessage/delta",
                        "params": {"threadId": "cdx-s1", "turnId": "turn-no-start", "delta": "hi"}
                    }))
                    .await
                    .unwrap();
                replies
                    .send(json!({
                        "method": "turn/completed",
                        "params": {"threadId": "cdx-s1", "turn": {"id": "turn-no-start", "status": "completed"}}
                    }))
                    .await
                    .unwrap();
            };
            tokio::join!(d2.submit(&a, "Prompt two", None), r2).0.unwrap();
            let probe2 = json!({"id": 802, "method": "probe"});
            replies.send(probe2.clone()).await.unwrap();
            assert_eq!(frames.recv().await.unwrap(), Protocol::Codex.deny(&probe2));
            drop(replies);
        };
        let (exit, ()) = timeout(Duration::from_secs(10), async { tokio::join!(server, client) })
            .await
            .unwrap();
        assert!(exit.is_err());

        let db = history.db().unwrap();
        for task in [t1, t2] {
            let logical = format!("task:{task}");
            let r = latest(&db, &logical).unwrap().unwrap();
            assert_eq!(r.phase, "acknowledged", "logical={logical}");
            let (accept_ms, first_delta_ms): (Option<i64>, Option<i64>) = db
                .query_row(
                    "SELECT claim_to_accept_ms, time_to_first_delta_ms FROM dispatch_telemetry WHERE logical_delivery=?1 AND attempt=?2",
                    params![logical, r.attempt],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert!(accept_ms.is_some(), "missing accept_ms for {logical}");
            assert!(first_delta_ms.is_some(), "missing first_delta_ms for {logical}");
        }
        let remaining_task: Option<i64> = db
            .query_row(
                "SELECT task_id FROM session_active_task WHERE launch_key=?1",
                [&key],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        let remaining_logical: Option<String> = db
            .query_row(
                "SELECT active_logical FROM structured_launches WHERE launch_key=?1",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_task, None);
        assert_eq!(remaining_logical, None);
    }

    #[tokio::test]
    async fn late_ack_synthetic_reply_turn_preserves_real_provider_turn_on_acceptance_and_completes() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (launch_task, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({
            "address": "t1", "created_ms": 12, "state": "live", "name": "bot",
            "template": "codex", "labels": {"swarmhub.launch": key}
        }))
        .unwrap();
        history.finish(launch_task, history::State::Sent, None, Some(&a)).unwrap();
        let (t_unit, _) = history.start_task("core", &a, "Unit prompt", None, false, &[]).unwrap();
        let (t1, _) = history.start_task("core", &a, "Prompt one", None, false, &[]).unwrap();
        let (t2, _) = history.start_task("core", &a, "Prompt two", None, false, &[]).unwrap();
        Protocol::Codex.pin(&history.db().unwrap(), &key).unwrap();

        // 1. Direct Pending::evidence check: late-ACK records synthetic `reply:<id>`, and
        //    subsequent Acceptance (and TurnStarted) preserves the real provider turn in memory.
        {
            let logical = format!("task:{t_unit}");
            let mut db = history.db().unwrap();
            let epoch = current_epoch(&db).unwrap();
            let req = Request {
                logical: &logical,
                client_id: None,
                launch: &key,
                address: "t1",
                created_ms: 12,
                backend: "codex",
                epoch,
                session: "cdx-s1",
                payload: b"unit-payload",
                sections: &[Section { task: t_unit, outbox: None }],
                deadline_ms: now() + 60_000,
            };
            let mut tx = db.transaction().unwrap();
            assert_eq!(enqueue(&mut tx, &req, now()).unwrap(), Admission::Created);
            let r = latest(&tx, &logical).unwrap().unwrap();
            assert!(advance(&mut tx, &r, Change::Reserve, now()).unwrap());
            let r = latest(&tx, &logical).unwrap().unwrap();
            assert!(advance(&mut tx, &r, Change::Intent, now()).unwrap());
            let receipt = latest(&tx, &logical).unwrap().unwrap();
            tx.commit().unwrap();

            let mut tx = db.transaction().unwrap();
            assert!(advance(&mut tx, &receipt, Change::Lost, now()).unwrap());
            tx.commit().unwrap();
            let reply_id: i64 = db
                .query_row(
                    "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                     VALUES('core','t1',12,'bot','reply','received','late ok',9999999) RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO task_reply_receipts(task, reply) VALUES(?1, ?2)",
                params![t_unit, reply_id],
            )
            .unwrap();
            let rep = crate::dispatch::reconcile_once(&history, now()).unwrap();
            assert_eq!(rep.late_acks, 1);
            let stored = latest(&db, &logical).unwrap().unwrap();
            assert_eq!(stored.phase, "acknowledged");
            assert_eq!(stored.turn.as_deref(), Some(format!("reply:{reply_id}").as_str()));

            let digest = receipt.digest.clone();
            let mut pending = Pending {
                id: 10,
                receipt,
                digest,
                backend: "codex".to_owned(),
                claimed_at: Instant::now(),
                first_delta_recorded: false,
                client: None,
                started: None,
                early_completions: HashMap::new(),
                marker: String::new(),
                acp_probe: None,
            };
            pending
                .evidence(&mut db, "real-turn-unit", EvidenceKind::Acceptance, "accepted")
                .unwrap();
            assert_eq!(pending.receipt.phase, "acknowledged");
            assert_eq!(pending.receipt.turn.as_deref(), Some("real-turn-unit"));

            // A follow-up TurnStarted (e.g. from `t.ack` when `turn/started` arrived before `turn/start`)
            // must also preserve the real turn instead of reverting to `reply:<id>`.
            pending
                .evidence(&mut db, "real-turn-unit", EvidenceKind::TurnStarted, "started")
                .unwrap();
            assert_eq!(pending.receipt.turn.as_deref(), Some("real-turn-unit"));
        }

        // 2. End-to-end `serve` loop: late-ACK synthetic `reply:` happens while `turn/start` is
        //    in-flight, followed by `Event::Accepted(real_turn)`, delta, and `turn/completed`.
        //    The turn must match and clear `active_logical` so subsequent turns proceed cleanly.
        let (out, mut frames) = mpsc::channel(8);
        let (replies, input) = mpsc::channel(8);
        let server = serve(Fixture(out, input), Protocol::Codex, history.file(), &key, "cdx-s1");
        let client = async {
            bind(&history, &a, &key).await.unwrap();

            history.set_active_task(&key, t1, false).unwrap();
            let d1 = route(&history, &a, Some(t1)).unwrap().unwrap();
            let r1 = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], "turn/start");
                let id = frame["id"].as_u64().unwrap();

                // Simulate client-timeout `uncertain` + late-ACK synthetic `reply:<id>` before
                // provider's `turn/start` response arrives.
                {
                    let logical = format!("task:{t1}");
                    let mut db = history.db().unwrap();
                    let cur = latest(&db, &logical).unwrap().unwrap();
                    let mut tx = db.transaction().unwrap();
                    assert!(advance(&mut tx, &cur, Change::Lost, now()).unwrap());
                    tx.commit().unwrap();
                    let reply_id: i64 = db
                        .query_row(
                            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                             VALUES('core','t1',12,'bot','reply','received','late ok 2',9999999) RETURNING id",
                            [],
                            |row| row.get(0),
                        )
                        .unwrap();
                    db.execute(
                        "INSERT INTO task_reply_receipts(task, reply) VALUES(?1, ?2)",
                        params![t1, reply_id],
                    )
                    .unwrap();
                    drop(db);
                    let rep = crate::dispatch::reconcile_once(&history, now()).unwrap();
                    assert_eq!(rep.late_acks, 1);
                    let db = history.db().unwrap();
                    let acked = latest(&db, &logical).unwrap().unwrap();
                    assert_eq!(acked.phase, "acknowledged");
                    assert!(acked.turn.as_deref().is_some_and(|t| t.starts_with("reply:")));
                }

                // Now provider answers `turn/start` with real turn ID, emits delta, and completes.
                replies
                    .send(json!({"id": id, "result": {"turn": {"id": "real-turn-1"}}}))
                    .await
                    .unwrap();
                replies
                    .send(json!({
                        "method": "item/agentMessage/delta",
                        "params": {"threadId": "cdx-s1", "turnId": "real-turn-1", "delta": "hello"}
                    }))
                    .await
                    .unwrap();
                replies
                    .send(json!({
                        "method": "turn/completed",
                        "params": {"threadId": "cdx-s1", "turn": {"id": "real-turn-1", "status": "completed"}}
                    }))
                    .await
                    .unwrap();
            };
            tokio::join!(d1.submit(&a, "Prompt one", None), r1).0.unwrap();
            let probe1 = json!({"id": 901, "method": "probe"});
            replies.send(probe1.clone()).await.unwrap();
            assert_eq!(frames.recv().await.unwrap(), Protocol::Codex.deny(&probe1));

            // Prove `active_logical` was cleared by running a follow-up turn on the same server.
            history.set_active_task(&key, t2, false).unwrap();
            let d2 = route(&history, &a, Some(t2)).unwrap().unwrap();
            let r2 = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], "turn/start");
                let id = frame["id"].as_u64().unwrap();
                replies
                    .send(json!({"id": id, "result": {"turn": {"id": "real-turn-2"}}}))
                    .await
                    .unwrap();
                replies
                    .send(json!({
                        "method": "turn/completed",
                        "params": {"threadId": "cdx-s1", "turn": {"id": "real-turn-2", "status": "completed"}}
                    }))
                    .await
                    .unwrap();
            };
            tokio::join!(d2.submit(&a, "Prompt two", None), r2).0.unwrap();
            let probe2 = json!({"id": 902, "method": "probe"});
            replies.send(probe2.clone()).await.unwrap();
            assert_eq!(frames.recv().await.unwrap(), Protocol::Codex.deny(&probe2));
            drop(replies);
        };
        let (exit, ()) = timeout(Duration::from_secs(10), async { tokio::join!(server, client) })
            .await
            .unwrap();
        assert!(exit.is_err());

        let db = history.db().unwrap();
        let remaining_task: Option<i64> = db
            .query_row(
                "SELECT task_id FROM session_active_task WHERE launch_key=?1",
                [&key],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        let remaining_logical: Option<String> = db
            .query_row(
                "SELECT active_logical FROM structured_launches WHERE launch_key=?1",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_task, None);
        assert_eq!(remaining_logical, None);
        let logical1 = format!("task:{t1}");
        let r1 = latest(&db, &logical1).unwrap().unwrap();
        let (accept_ms, first_delta_ms): (Option<i64>, Option<i64>) = db
            .query_row(
                "SELECT claim_to_accept_ms, time_to_first_delta_ms FROM dispatch_telemetry WHERE logical_delivery=?1 AND attempt=?2",
                params![logical1, r1.attempt],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(accept_ms.is_some());
        assert!(first_delta_ms.is_some());
    }

    #[tokio::test]
    async fn acp_auto_approves_safe_swarmhub_mcp_tools_and_fails_closed_otherwise() {
        let perm_frame = |id: u64, title: &str, kind: Option<&str>, raw_input: Value, options: Value| {
            let mut tc = json!({"title": title, "rawInput": raw_input});
            if let Some(k) = kind {
                tc["kind"] = json!(k);
            }
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "acp-mcp",
                    "cwd": "/tmp/bot-workspace",
                    "toolCall": tc,
                    "options": options
                }
            })
        };
        let std_opts = || {
            json!([
                {"optionId": "once-1", "kind": "allow_once"},
                {"optionId": "always-1", "kind": "allow_always"},
                {"optionId": "deny-1", "kind": "reject_once"}
            ])
        };

        // 0. Session MCP server allowlist classification (`acp_only_swarmhub_mcp_servers`).
        assert!(acp_only_swarmhub_mcp_servers(&[
            json!({"name": "swarmhub", "command": "swarmhub-herdr", "args": ["mcp"]}),
        ]));
        assert!(acp_only_swarmhub_mcp_servers(&[
            json!({"name": "swarmhub", "command": "swarmhub-herdr", "args": ["mcp"]}),
            json!({"name": crate::browser_box::SERVER, "command": "swarmhub-herdr", "args": ["mcp-browser"]}),
        ]));
        assert!(acp_only_swarmhub_mcp_servers(&[
            json!({"name": "swarmhub", "command": "swarmhub-herdr", "args": ["mcp"]}),
            json!({"name": "swarmhub-browser", "command": "swarmhub-herdr", "args": ["mcp-browser"]}),
        ]));
        assert!(!acp_only_swarmhub_mcp_servers(&[]));
        assert!(!acp_only_swarmhub_mcp_servers(&[
            json!({"name": crate::browser_box::SERVER, "command": "swarmhub-herdr", "args": ["mcp-browser"]}),
        ]));
        assert!(!acp_only_swarmhub_mcp_servers(&[
            json!({"name": "swarmhub", "command": "swarmhub-herdr", "args": ["mcp"]}),
            json!({"name": "github", "command": "github-mcp", "args": []}),
        ]));
        assert!(!acp_only_swarmhub_mcp_servers(&[
            json!({"command": "swarmhub-herdr", "args": ["mcp"]}),
        ]));

        // 1. Safe internal SwarmHub MCP tools auto-approve with `allow_once` even without an approval socket
        //    when `every_tool == false` and `only_swarmhub_mcp_servers == true` (including omitted server field
        //    like `agy 1.6.0`'s `MCP Tool: helper_list`).
        let safe_cases = [
            ("MCP_Tool_helper_list", Some("other"), json!({})),
            ("MCP Tool helper_list", Some("other"), json!({})),
            ("MCP Tool: helper_list", Some("other"), json!({})),
            ("MCP Tool: helper_start", Some("execute"), json!({"task": "check logs"})),
            ("MCP Tool: helper_read", None, json!({"name": "probe"})),
            ("MCP Tool: todo_list", Some("read"), json!({})),
            ("MCP Tool: note_search", Some("search"), json!({"query": "roas"})),
            ("MCP Tool: note_list", None, json!({})),
            ("mcp__swarmhub__bot_list", Some("other"), json!({})),
            ("swarmhub:playbook_list", Some("other"), json!({})),
            (
                "call_mcp_tool",
                Some("other"),
                json!({"ServerName": "swarmhub", "ToolName": "helper_list"}),
            ),
        ];
        for (idx, (title, kind, raw_input)) in safe_cases.into_iter().enumerate() {
            let frame = perm_frame(100 + idx as u64, title, kind, raw_input, std_opts());
            let (_, tool, _, input) = approval_query(Protocol::Acp, &frame).unwrap();
            assert!(
                safe_acp_swarmhub_mcp_tool(&frame, &tool, &input, false, true).is_some(),
                "expected safe auto-approve for title={title:?} (normalized={tool:?})"
            );
            // Must NOT auto-approve when `every_tool` is enabled (isolated from process-global TOOL_REVIEW_ENV).
            assert!(
                safe_acp_swarmhub_mcp_tool(&frame, &tool, &input, true, true).is_none(),
                "every_tool must disable auto-approve for {title:?}"
            );
            let reply = respond_request_with_policy(
                Protocol::Acp,
                "launch-k",
                &frame,
                None,
                false,
                true,
            )
            .await;
            assert_eq!(
                reply["result"]["outcome"],
                json!({"outcome": "selected", "optionId": "once-1"}),
                "expected allow_once auto-approval for {title:?}"
            );
            let every_tool_reply = respond_request_with_policy(
                Protocol::Acp,
                "launch-k",
                &frame,
                None,
                true,
                true,
            )
            .await;
            assert_eq!(
                every_tool_reply,
                Protocol::Acp.deny(&frame),
                "every_tool=true must fail closed without approval socket for {title:?}"
            );
        }

        // 1b. Omitted server field (`MCP Tool: helper_list`) with a third-party MCP server configured
        //     (`only_swarmhub_mcp_servers == false`) MUST fail closed.
        for (idx, title) in ["MCP Tool: helper_list", "MCP Tool: swarmhub__helper_list"]
            .into_iter()
            .enumerate()
        {
            let omitted = perm_frame(150 + idx as u64, title, Some("other"), json!({}), std_opts());
            let (_, tool, _, input) = approval_query(Protocol::Acp, &omitted).unwrap();
            assert!(
                safe_acp_swarmhub_mcp_tool(&omitted, &tool, &input, false, false).is_none(),
                "omitted server field with third-party MCP configured must fail closed for {title:?}"
            );
            let reply = respond_request_with_policy(
                Protocol::Acp,
                "launch-k",
                &omitted,
                None,
                false,
                false,
            )
            .await;
            assert_eq!(
                reply,
                Protocol::Acp.deny(&omitted),
                "omitted server field must fail closed when third-party MCP is configured ({title:?})"
            );
            let fast = fast_handle_request_with_policy(Protocol::Acp, &omitted, None, false, false);
            assert_eq!(fast, Some(Protocol::Acp.deny(&omitted)));
        }

        // 1c. Conflicting server fields across `rawInput`, `input`, and `toolCall` (and within
        //     the same object) MUST fail closed even when `only_swarmhub_mcp_servers == true`.
        let conflicting_cross_obj = json!({
            "jsonrpc": "2.0",
            "id": 180,
            "method": "session/request_permission",
            "params": {
                "cwd": "/tmp/ws",
                "toolCall": {
                    "title": "MCP Tool: helper_list",
                    "kind": "other",
                    "server": "other",
                    "rawInput": {"ServerName": "swarmhub"}
                },
                "options": std_opts()
            }
        });
        let conflicting_same_obj = perm_frame(
            181,
            "MCP Tool: helper_list",
            Some("other"),
            json!({"ServerName": "swarmhub", "server": "other"}),
            std_opts(),
        );
        let conflicting_call_mcp = json!({
            "jsonrpc": "2.0",
            "id": 182,
            "method": "session/request_permission",
            "params": {
                "cwd": "/tmp/ws",
                "toolCall": {
                    "title": "call_mcp_tool",
                    "kind": "other",
                    "server": "other",
                    "rawInput": {"ServerName": "swarmhub", "ToolName": "helper_list"}
                },
                "options": std_opts()
            }
        });
        let conflicting_tool_name = perm_frame(
            183,
            "call_mcp_tool",
            Some("other"),
            json!({"ServerName": "swarmhub", "ToolName": "helper_list", "name": "whatsapp_send"}),
            std_opts(),
        );
        for frame in [
            conflicting_cross_obj,
            conflicting_same_obj,
            conflicting_call_mcp,
            conflicting_tool_name,
        ] {
            let (_, tool, _, input) = approval_query(Protocol::Acp, &frame).unwrap();
            assert!(
                safe_acp_swarmhub_mcp_tool(&frame, &tool, &input, false, true).is_none(),
                "conflicting MCP server/tool fields must fail closed: {frame}"
            );
            let reply = respond_request_with_policy(
                Protocol::Acp,
                "launch-k",
                &frame,
                None,
                false,
                true,
            )
            .await;
            assert_eq!(reply, Protocol::Acp.deny(&frame));
        }

        // 2. If only `allow_always` is offered (no `allow_once`), still fail closed.
        let always_only = perm_frame(
            200,
            "MCP_Tool_helper_list",
            Some("other"),
            json!({}),
            json!([{"optionId": "always-1", "kind": "allow_always"}]),
        );
        let reply = respond_request_with_policy(
            Protocol::Acp,
            "launch-k",
            &always_only,
            None,
            false,
            true,
        )
        .await;
        assert_eq!(reply, Protocol::Acp.deny(&always_only));

        // 3. Shell commands, file writes, external sends, admin tools, third-party/unknown MCP tools,
        //    and spoofed `kind: "edit"` must NEVER auto-approve (fail closed without approval.sock).
        let unsafe_cases = [
            ("Run command: ls -la", Some("execute"), json!({"command": "ls -la"})),
            ("run_command", Some("execute"), json!({"CommandLine": "echo hi"})),
            ("write_file", Some("edit"), json!({"path": "/tmp/x", "content": "hi"})),
            ("edit_file", Some("edit"), json!({"path": "/tmp/x"})),
            ("MCP_Tool_gmail_send", Some("other"), json!({"to": "a@b.com"})),
            ("MCP Tool: whatsapp_send", Some("other"), json!({"body": "hi"})),
            ("MCP Tool: telegram_send", Some("other"), json!({"body": "hi"})),
            ("MCP Tool: line_send", Some("other"), json!({"body": "hi"})),
            ("MCP Tool: wechat_send", Some("other"), json!({"body": "hi"})),
            ("MCP Tool: messenger_send", Some("other"), json!({"body": "hi"})),
            ("MCP Tool: gcal_create_event", Some("other"), json!({})),
            ("MCP Tool: gdrive_create_file", Some("other"), json!({})),
            ("MCP Tool: bot_rights_set", Some("other"), json!({})),
            ("MCP Tool: bot_settings_set", Some("other"), json!({})),
            ("MCP Tool: bot_create", Some("other"), json!({})),
            ("MCP Tool: inbox_approve", Some("other"), json!({})),
            ("MCP Tool: unknown_external_tool", Some("other"), json!({})),
            ("MCP_Tool_helper_list", Some("edit"), json!({})),
            ("MCP_Tool_helper_list", Some("delete"), json!({})),
            (
                "MCP_Tool_helper_list",
                Some("other"),
                json!({"ServerName": "third_party_mcp"}),
            ),
            (
                "call_mcp_tool",
                Some("other"),
                json!({"ServerName": "github", "ToolName": "helper_list"}),
            ),
            (
                "call_mcp_tool",
                Some("other"),
                json!({"ToolName": "helper_list"}),
            ),
        ];
        for (idx, (title, kind, raw_input)) in unsafe_cases.into_iter().enumerate() {
            let frame = perm_frame(300 + idx as u64, title, kind, raw_input, std_opts());
            let (_, tool, _, input) = approval_query(Protocol::Acp, &frame).unwrap();
            assert!(
                safe_acp_swarmhub_mcp_tool(&frame, &tool, &input, false, true).is_none(),
                "must NOT auto-approve unsafe tool title={title:?} (normalized={tool:?})"
            );
            let reply = respond_request_with_policy(
                Protocol::Acp,
                "launch-k",
                &frame,
                None,
                false,
                true,
            )
            .await;
            assert_eq!(
                reply,
                Protocol::Acp.deny(&frame),
                "unsafe tool {title:?} must fail closed when no approval socket approves it"
            );
        }

        // 4. Readonly `core_files` protection ALWAYS wins even if a safe MCP tool targets a protected dir.
        let core_files_frame = perm_frame(
            400,
            "MCP Tool: helper_start",
            Some("other"),
            json!({"task": "mutate", "dir": "/protected/core-files"}),
            std_opts(),
        );
        let (_, cf_tool, cf_cwd, cf_input) = approval_query(Protocol::Acp, &core_files_frame).unwrap();
        assert!(denies_readonly_core_files_frame(
            Protocol::Acp,
            &core_files_frame,
            &cf_tool,
            &cf_cwd,
            &cf_input,
            &["/protected/core-files".to_owned()],
        ));
    }

    fn acp_permission(title: &str, kind: &str, input: Value) -> Value {
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "session/request_permission",
            "params": {
                "sessionId": "acp-review", "cwd": "/tmp/review",
                "toolCall": {"title": title, "kind": kind, "rawInput": input},
                "options": [
                    {"optionId": "once-1", "kind": "allow_once"},
                    {"optionId": "always-1", "kind": "allow_always"},
                    {"optionId": "deny-1", "kind": "reject_once"}
                ]
            }
        })
    }

    fn acp_denied() -> Value {
        json!({"jsonrpc": "2.0", "id": 7, "result": {"outcome": {"outcome": "selected", "optionId": "deny-1"}}})
    }

    /// An approval desk that gives each request the same answer, and counts the requests.
    fn answering_desk(dir: &Path, answer: u8) -> (std::path::PathBuf, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        let socket = dir.join(format!("desk-{answer}"));
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut size = [0; 4];
                stream.read_exact(&mut size).unwrap();
                let mut request = vec![0; u32::from_le_bytes(size) as usize];
                stream.read_exact(&mut request).unwrap();
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                stream.write_all(&[answer]).unwrap();
            }
        });
        (socket, asked)
    }

    #[tokio::test]
    async fn an_acp_review_refuses_every_request_without_asking_even_under_full_autonomy() {
        let dir = tempfile::tempdir().unwrap();
        let (desk, asked) = answering_desk(dir.path(), b'A');
        let review = AcpApprovalPolicy {
            auto_mode: true,
            only_swarmhub_mcp_servers: true,
            review_only: true,
            ..AcpApprovalPolicy::default()
        };
        // The settings of a bot with full autonomy leave the review as it is.
        let (_scratch, history) = crate::bots::testing::journal(&["NetROAS"]);
        let key = crate::bots::testing::session(&history, "NetROAS", "t1");
        let bot = crate::bots::testing::bot(&history, "NetROAS");
        let full = {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO bot_agent_settings(bot, auto_mode, autonomy, command_reviewer, review_every_tool)
                 VALUES(?1, 1, 'full', 'off', 0)",
                [&bot.id],
            )
            .unwrap();
            effective_acp_policy(&db, &key, review)
        };
        assert!(full.review_only && full.auto_mode);
        // Neither does a database that cannot be read.
        let unread = effective_acp_policy(&Connection::open_in_memory().unwrap(), &key, review);
        assert!(unread.review_only);

        for (title, kind, input) in [
            ("read_file", "read", json!({"Path": "/etc/passwd"})),
            ("Run command: id", "execute", json!({"CommandLine": "id"})),
            ("write_file", "edit", json!({"Path": "/tmp/review/a"})),
            ("read_url_content", "fetch", json!({"Url": "https://example.com"})),
            ("MCP Tool: bot_list", "other", json!({})),
            ("call_mcp_tool", "other", json!({"ServerName": "swarmhub", "ToolName": "bot_list"})),
            ("some_new_tool", "other", json!({})),
        ] {
            let frame = acp_permission(title, kind, input);
            for policy in [review, full, unread] {
                for socket in [None, Some(desk.as_path())] {
                    assert_eq!(
                        fast_handle_request_with_acp_policy(Protocol::Acp, &frame, socket, policy),
                        Some(acp_denied()),
                        "{title}"
                    );
                    assert_eq!(
                        respond_request_with_acp_policy(Protocol::Acp, &key, &frame, socket, policy).await,
                        acp_denied(),
                        "{title}"
                    );
                }
            }
        }
        // It gets no files or terminals from the client either.
        for method in ["fs/read_text_file", "fs/write_text_file", "terminal/create"] {
            let frame = json!({"jsonrpc": "2.0", "id": 8, "method": method, "params": {"sessionId": "s"}});
            let reply = fast_handle_request_with_acp_policy(Protocol::Acp, &frame, Some(&desk), review).unwrap();
            assert!(reply.get("result").is_none() && reply["error"].is_object(), "{method}");
        }
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0, "nobody is asked");
    }

    #[tokio::test]
    async fn an_acp_tool_call_under_review_needs_an_approval_and_not_a_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let every_tool = AcpApprovalPolicy {
            auto_mode: true,
            every_tool: true,
            only_swarmhub_mcp_servers: true,
            ..AcpApprovalPolicy::default()
        };
        let frame = acp_permission("read_file", "read", json!({"Path": "/tmp/review/a"}));
        let missing = dir.path().join("missing");
        assert_eq!(
            fast_handle_request_with_acp_policy(Protocol::Acp, &frame, None, every_tool),
            Some(acp_denied())
        );
        for socket in [None, Some(missing.as_path())] {
            let reply = respond_request_with_acp_policy(Protocol::Acp, "launch-1", &frame, socket, every_tool).await;
            assert_eq!(reply, acp_denied());
        }
        for (answer, allowed) in [(b'A', true), (b'D', false), (b'T', false), (0, false)] {
            let (desk, asked) = answering_desk(dir.path(), answer);
            assert_eq!(fast_handle_request_with_acp_policy(Protocol::Acp, &frame, Some(&desk), every_tool), None);
            let reply =
                respond_request_with_acp_policy(Protocol::Acp, "launch-1", &frame, Some(&desk), every_tool).await;
            assert_eq!(reply["result"]["outcome"]["optionId"], if allowed { "once-1" } else { "deny-1" }, "{answer}");
            assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn acp_auto_mode_and_review_every_tool_and_command_reviewer_parity() {
        use std::io::{Read, Write};
        let std_opts = || {
            json!([
                {"optionId": "once-1", "kind": "allow_once"},
                {"optionId": "always-1", "kind": "allow_always"},
                {"optionId": "deny-1", "kind": "reject_once"}
            ])
        };
        let make_frame = |id: u64, title: &str, kind: &str, raw_input: Value| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "acp-auto",
                    "cwd": "/tmp/bot-workspace",
                    "toolCall": {"title": title, "kind": kind, "rawInput": raw_input},
                    "options": std_opts()
                }
            })
        };

        let auto_policy = AcpApprovalPolicy {
            auto_mode: true,
            every_tool: false,
            only_swarmhub_mcp_servers: true,
            command_reviewer_enabled: false,
            review_only: false,
        };
        let every_tool_policy = AcpApprovalPolicy {
            auto_mode: true,
            every_tool: true,
            only_swarmhub_mcp_servers: true,
            command_reviewer_enabled: false,
            review_only: false,
        };
        let ask_policy = AcpApprovalPolicy {
            auto_mode: false,
            every_tool: false,
            only_swarmhub_mcp_servers: true,
            command_reviewer_enabled: false,
            review_only: false,
        };
        let reviewer_policy = AcpApprovalPolicy {
            auto_mode: true,
            every_tool: false,
            only_swarmhub_mcp_servers: true,
            command_reviewer_enabled: true,
            review_only: false,
        };

        let read_frame = make_frame(1, "read_file", "read", json!({"Path": "/tmp/bot-workspace/a.rs"}));
        let write_frame = make_frame(2, "write_file", "edit", json!({"Path": "/tmp/bot-workspace/a.rs"}));
        let cmd_frame = make_frame(3, "Run command: git status", "execute", json!({"CommandLine": "git status"}));

        // 1. auto_mode=true, !every_tool, !command_reviewer -> auto-approves all permitted tools via allow_once!
        for frame in [&read_frame, &write_frame, &cmd_frame] {
            assert_eq!(
                respond_request_with_acp_policy(Protocol::Acp, "launch-1", frame, None, auto_policy).await,
                json!({"jsonrpc": "2.0", "id": frame["id"], "result": {"outcome": {"outcome": "selected", "optionId": "once-1"}}})
            );
            assert_eq!(
                fast_handle_request_with_acp_policy(Protocol::Acp, frame, None, auto_policy),
                Some(json!({"jsonrpc": "2.0", "id": frame["id"], "result": {"outcome": {"outcome": "selected", "optionId": "once-1"}}}))
            );
        }

        // 2. review_every_tool=true -> NEVER auto-approves (even if auto_mode=true), rejects via reject_once when no socket!
        for frame in [&read_frame, &write_frame, &cmd_frame] {
            assert_eq!(
                respond_request_with_acp_policy(Protocol::Acp, "launch-1", frame, None, every_tool_policy).await,
                json!({"jsonrpc": "2.0", "id": frame["id"], "result": {"outcome": {"outcome": "selected", "optionId": "deny-1"}}})
            );
        }

        // 3. auto_mode=false (Ask mode) -> routes non-MCP tools to approval.sock with Provider::AntigravityAcp;
        //    every_tool=true routes with Provider::AntigravityTool.
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("approvals.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let cap_bg = captured.clone();
        let server = std::thread::spawn(move || {
            for reply in [b'A', b'D', b'D'] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut len = [0u8; 4];
                stream.read_exact(&mut len).unwrap();
                let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
                stream.read_exact(&mut buf).unwrap();
                let req: Value = serde_json::from_slice(&buf).unwrap();
                cap_bg
                    .lock()
                    .unwrap()
                    .push(req["provider"].as_str().unwrap_or("").to_owned());
                stream.write_all(&[reply]).unwrap();
            }
        });

        // Ask mode -> AntigravityAcp -> b'A' -> allow_once
        assert_eq!(
            respond_request_with_acp_policy(Protocol::Acp, "launch-1", &write_frame, Some(&sock), ask_policy).await,
            json!({"jsonrpc": "2.0", "id": 2, "result": {"outcome": {"outcome": "selected", "optionId": "once-1"}}})
        );
        // every_tool=true -> AntigravityTool -> b'D' -> reject_once
        assert_eq!(
            respond_request_with_acp_policy(Protocol::Acp, "launch-1", &write_frame, Some(&sock), every_tool_policy).await,
            json!({"jsonrpc": "2.0", "id": 2, "result": {"outcome": {"outcome": "selected", "optionId": "deny-1"}}})
        );
        // auto_mode=true + command_reviewer_enabled=true -> command tool routes to approval.sock (AntigravityAcp),
        // while non-command tools (read_file, write_file) still auto-approve!
        assert_eq!(
            respond_request_with_acp_policy(Protocol::Acp, "launch-1", &read_frame, Some(&sock), reviewer_policy).await,
            json!({"jsonrpc": "2.0", "id": 1, "result": {"outcome": {"outcome": "selected", "optionId": "once-1"}}})
        );
        assert_eq!(
            respond_request_with_acp_policy(Protocol::Acp, "launch-1", &cmd_frame, Some(&sock), reviewer_policy).await,
            json!({"jsonrpc": "2.0", "id": 3, "result": {"outcome": {"outcome": "selected", "optionId": "deny-1"}}})
        );
        server.join().unwrap();
        assert_eq!(
            *captured.lock().unwrap(),
            vec!["antigravity_acp", "antigravity_tool", "antigravity_acp"]
        );

        // 4. effective_acp_policy narrows launch auto_mode using bot_agent_settings in DB.
        let (_jdir, history) = crate::bots::testing::journal(&["NetROAS"]);
        let launch_key = crate::bots::testing::session(&history, "NetROAS", "t1");
        let bot = crate::bots::testing::bot(&history, "NetROAS");
        {
            let db = history.db().unwrap();
            // Autonomous NetROAS: auto_mode=1, autonomy='full', command_reviewer='off', review_every_tool=0
            db.execute(
                "INSERT INTO bot_agent_settings(bot, auto_mode, autonomy, command_reviewer, review_every_tool)
                 VALUES (?1, 1, 'full', 'off', 0)",
                params![bot.id],
            )
            .unwrap();
            let eff = effective_acp_policy(&db, &launch_key, auto_policy);
            assert!(eff.auto_mode && !eff.every_tool && !eff.command_reviewer_enabled);

            // Turning on command_reviewer propagates immediately.
            db.execute(
                "UPDATE bot_agent_settings SET command_reviewer='sonnet' WHERE bot=?1",
                params![bot.id],
            )
            .unwrap();
            let eff = effective_acp_policy(&db, &launch_key, auto_policy);
            assert!(eff.auto_mode && !eff.every_tool && eff.command_reviewer_enabled);

            // Turning on review_every_tool disables auto_mode immediately.
            db.execute(
                "UPDATE bot_agent_settings SET review_every_tool=1 WHERE bot=?1",
                params![bot.id],
            )
            .unwrap();
            let eff = effective_acp_policy(&db, &launch_key, auto_policy);
            assert!(!eff.auto_mode && eff.every_tool);

            // Turning off auto_mode in DB disables auto_mode even if launched with base auto_mode=true.
            db.execute(
                "UPDATE bot_agent_settings SET review_every_tool=0, auto_mode=0 WHERE bot=?1",
                params![bot.id],
            )
            .unwrap();
            let eff = effective_acp_policy(&db, &launch_key, auto_policy);
            assert!(!eff.auto_mode && !eff.every_tool);
        }
    }

    #[test]
    fn effective_acp_policy_fails_closed_on_db_error() {
        let bad_db = rusqlite::Connection::open_in_memory().unwrap();
        let auto_policy = AcpApprovalPolicy {
            auto_mode: true,
            every_tool: false,
            only_swarmhub_mcp_servers: true,
            command_reviewer_enabled: false,
            review_only: false,
        };
        let eff = effective_acp_policy(&bad_db, "launch-1", auto_policy);
        assert!(!eff.auto_mode);
        assert!(eff.every_tool);
        assert!(eff.command_reviewer_enabled);
    }

    #[tokio::test]
    async fn acp_execute_kind_with_arbitrary_title_aligns_across_rpc_boundary() {
        use std::io::{Read, Write};
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "session/request_permission",
            "params": {
                "options": [
                    {"optionId": "once-1", "kind": "allow_once"},
                    {"optionId": "deny-1", "kind": "reject_once"}
                ],
                "toolCall": {
                    "title": "Custom Step",
                    "kind": "execute",
                    "rawInput": {"target": "prod", "kind": "other"}
                }
            }
        });
        let (_provider, tool, _cwd, input) = approval_query(Protocol::Acp, &frame).unwrap();
        assert_eq!(tool, "Custom_Step");
        assert!(is_acp_command_tool(&frame, &tool, &input));

        let reviewer_policy = AcpApprovalPolicy {
            auto_mode: true,
            every_tool: false,
            only_swarmhub_mcp_servers: true,
            command_reviewer_enabled: true,
            review_only: false,
        };
        assert!(!should_auto_approve_acp_request(
            Protocol::Acp,
            &frame,
            &tool,
            &input,
            reviewer_policy
        ));

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("approvals.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(None::<Value>));
        let cap_bg = captured.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut len = [0u8; 4];
            stream.read_exact(&mut len).unwrap();
            let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
            stream.read_exact(&mut buf).unwrap();
            *cap_bg.lock().unwrap() = Some(serde_json::from_slice(&buf).unwrap());
            stream.write_all(&[b'D']).unwrap();
        });

        let reply = respond_request_with_acp_policy(
            Protocol::Acp,
            "launch-1",
            &frame,
            Some(&sock),
            reviewer_policy,
        )
        .await;
        server.join().unwrap();
        assert_eq!(
            reply,
            json!({"jsonrpc": "2.0", "id": 99, "result": {"outcome": {"outcome": "selected", "optionId": "deny-1"}}})
        );

        let req = captured.lock().unwrap().take().unwrap();
        assert_eq!(req["provider"], "antigravity_acp");
        let req_tool = req["tool"].as_str().unwrap();
        let req_input = req["input"].to_string();
        assert!(crate::approvals::is_antigravity_command_tool(req_tool, &req_input));
        assert!(!crate::approvals::is_verified_antigravity_shell_tool(req_tool));
    }

    #[tokio::test]
    async fn agy_acp_accepts_on_verified_user_input_transcript_before_first_llm_delta_and_fails_closed() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let session_id = "11111111-2222-3333-4444-555555555555";
        let logs_dir = home
            .join(".gemini/antigravity-cli/brain")
            .join(session_id)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        let transcript = logs_dir.join("transcript.jsonl");

        let append_user_input = |step: i64, text: &str, status: &str, trailing_newline: bool| {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&transcript)
                .unwrap();
            let ts = chrono::DateTime::from_timestamp_millis(now())
                .unwrap()
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string();
            let line = json!({
                "step_index": step,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": status,
                "created_at": ts,
                "content": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>"),
            });
            write!(f, "{line}{}", if trailing_newline { "\n" } else { "" }).unwrap();
            f.flush().unwrap();
        };

        // Fail-closed unit checks on AcpAcceptProbe directly.
        {
            let mut probe = crate::antigravity_agent::AcpAcceptProbe::begin(
                home.clone(),
                session_id,
                "exact prompt",
            )
            .unwrap();
            // No file yet -> false.
            assert!(!probe.observed());
            // Wrong prompt hash -> false.
            append_user_input(0, "wrong prompt", "DONE", true);
            assert!(!probe.observed());
            // Wrong status -> false.
            append_user_input(1, "exact prompt", "PENDING", true);
            assert!(!probe.observed());
            // Partial non-newline line -> false.
            append_user_input(2, "exact prompt", "DONE", false);
            assert!(!probe.observed());
            // Complete newline -> true.
            std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap()
                .write_all(b"\n")
                .unwrap();
            assert!(probe.observed());

            // Identical consecutive prompt must NOT falsely match step 2 before step 3 is written.
            let mut probe2 = crate::antigravity_agent::AcpAcceptProbe::begin(
                home.clone(),
                session_id,
                "exact prompt",
            )
            .unwrap();
            assert!(!probe2.observed());
            append_user_input(3, "exact prompt", "DONE", true);
            assert!(probe2.observed());
        }

        // End-to-end serve_with_acp_probe using production cadence (10ms initial / 20ms interval):
        // agy writes USER_INPUT at ~25ms while first LLM chunk arrives at ~350ms.
        // submit() must ACK and record claim_to_accept_ms well under 250ms while
        // time_to_first_delta_ms still records the ~350ms LLM TTFT.
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (launch_task, key) = history
            .start_launch("core", "bot", "bootstrap", None, "{}", "")
            .unwrap()
            .unwrap();
        let a: Terminal = serde_json::from_value(json!({
            "address": "t1", "created_ms": 12, "state": "live", "name": "bot",
            "template": "antigravity", "labels": {"swarmhub.launch": key}
        }))
        .unwrap();
        history.finish(launch_task, history::State::Sent, None, Some(&a)).unwrap();
        Protocol::Acp.pin(&history.db().unwrap(), &key).unwrap();

        let (out, mut frames) = mpsc::channel(8);
        let (replies, input) = mpsc::channel(8);
        let server = serve_with_acp_probe(
            Fixture(out, input),
            Protocol::Acp,
            history.file(),
            &key,
            session_id,
            Some(home.clone()),
            ACP_PROBE_INITIAL_DELAY,
            ACP_PROBE_INTERVAL,
        );
        let (t1, _) = history.start_task("core", &a, "warm prompt 1", None, false, &[]).unwrap();
        let (t2, _) = history.start_task("core", &a, "warm prompt 1", None, false, &[]).unwrap();
        let client = async {
            bind(&history, &a, &key).await.unwrap();

            // Turn 1: USER_INPUT written at 25ms, first LLM chunk delayed by 475ms.
            let d1 = route(&history, &a, Some(t1)).unwrap().unwrap();
            let delta1_sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let delta1_sent_provider = delta1_sent.clone();
            let provider = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], "session/prompt");
                let id = frame["id"].as_u64().unwrap();
                tokio::time::sleep(Duration::from_millis(25)).await;
                append_user_input(4, "warm prompt 1", "DONE", true);
                tokio::time::sleep(Duration::from_millis(450)).await;
                delta1_sent_provider.store(true, std::sync::atomic::Ordering::SeqCst);
                replies
                    .send(json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {"sessionId": session_id, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hello"}}}
                    }))
                    .await
                    .unwrap();
                replies
                    .send(json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}))
                    .await
                    .unwrap();
            };
            let submit_start = Instant::now();
            let submit_fut = async {
                let res = d1.submit(&a, "warm prompt 1", Some("idle")).await;
                let sent_before_ack = delta1_sent.load(std::sync::atomic::Ordering::SeqCst);
                (res, submit_start.elapsed(), sent_before_ack)
            };
            let ((res1, submit_elapsed, sent_before_ack), ()) = tokio::join!(submit_fut, provider);
            res1.unwrap();
            assert!(
                !sent_before_ack && submit_elapsed < Duration::from_millis(400),
                "expected submit() to ACK via USER_INPUT before 475ms LLM delta (delta_sent={sent_before_ack}, took {submit_elapsed:?})"
            );

            // Sync idle state after Turn 1 completes.
            let probe = json!({"jsonrpc": "2.0", "id": 9001, "method": "probe"});
            replies.send(probe.clone()).await.unwrap();
            assert_eq!(frames.recv().await.unwrap(), Protocol::Acp.deny(&probe));

            // Turn 2: identical prompt text immediately after Turn 1 must wait for step 5,
            // then accept via USER_INPUT strictly before the delayed 350ms LLM delta.
            let d2 = route(&history, &a, Some(t2)).unwrap().unwrap();
            let provider2 = async {
                let frame = frames.recv().await.unwrap();
                let id = frame["id"].as_u64().unwrap();
                tokio::time::sleep(Duration::from_millis(40)).await;
                append_user_input(5, "warm prompt 1", "DONE", true);
                tokio::time::sleep(Duration::from_millis(350)).await;
                replies
                    .send(json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {"sessionId": session_id, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "again"}}}
                    }))
                    .await
                    .unwrap();
                replies
                    .send(json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}))
                    .await
                    .unwrap();
            };
            let submit2_start = Instant::now();
            let submit2_fut = async {
                let res = d2.submit(&a, "warm prompt 1", Some("idle")).await;
                (res, submit2_start.elapsed())
            };
            let ((res2, submit2_elapsed), ()) = tokio::join!(submit2_fut, provider2);
            res2.unwrap();
            assert!(
                submit2_elapsed >= Duration::from_millis(35),
                "identical Turn 2 must not falsely accept before step 5 is written (elapsed={submit2_elapsed:?})"
            );
            drop(replies);
        };
        let (exit, ()) = timeout(Duration::from_secs(10), async { tokio::join!(server, client) })
            .await
            .unwrap();
        assert!(exit.is_err());

        let db = history.db().unwrap();
        for (label, tid, max_accept, min_delta) in [
            ("turn 1", t1, 250_i64, 300_i64),
            ("turn 2", t2, 250_i64, 350_i64),
        ] {
            let (accept_ms, delta_ms): (Option<i64>, Option<i64>) = db
                .query_row(
                    "SELECT claim_to_accept_ms, time_to_first_delta_ms FROM dispatch_telemetry WHERE logical_delivery=?1",
                    [format!("task:{tid}")],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let accept_ms = accept_ms.unwrap_or_else(|| panic!("missing claim_to_accept_ms for {label}"));
            let delta_ms = delta_ms.unwrap_or_else(|| panic!("missing time_to_first_delta_ms for {label}"));
            assert!(
                accept_ms < max_accept,
                "expected {label} accept_ms < {max_accept}ms, got {accept_ms}ms"
            );
            assert!(
                delta_ms >= min_delta,
                "expected {label} delta_ms >= {min_delta}ms, got {delta_ms}ms"
            );
            assert!(
                accept_ms < delta_ms,
                "{label}: accept_ms ({accept_ms}ms) must precede first LLM delta ({delta_ms}ms)"
            );
        }
    }
}
