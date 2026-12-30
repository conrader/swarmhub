//! Single-call compatibility adapter. Policy, reviewed sends, OpenCode, Codex
//! steering and any existing recovery writes stay with their current owners.
use crate::core::{Core, Delivery, Failure, Terminal, TerminalSend};
use std::{io::Write, time::Duration};

// Compatibility reader/writer ships before any live claims use it.
#[allow(dead_code)]
pub(crate) mod attempts;
#[cfg(test)]
mod fixtures;

pub(crate) trait TurnTransport {
    async fn submit(
        &self,
        agent: &Terminal,
        text: &str,
        guard: Option<&str>,
    ) -> Result<TerminalSend, Failure>;
    async fn steer(&self, agent: &Terminal, text: &str) -> Result<TerminalSend, Failure>;
    async fn interrupt_turn(&self, agent: &Terminal) -> Result<String, Failure>;
    /// Snapshot only. Never invoke recover_send here, as it can write.
    #[allow(dead_code)]
    async fn reconcile(&self, agent: &Terminal) -> Result<Terminal, Failure>;
}

impl TurnTransport for Core {
    async fn submit(
        &self,
        agent: &Terminal,
        text: &str,
        guard: Option<&str>,
    ) -> Result<TerminalSend, Failure> {
        self.send_terminal(agent, text, guard).await
    }
    async fn steer(&self, agent: &Terminal, text: &str) -> Result<TerminalSend, Failure> {
        self.send_if_working(agent, text).await
    }
    async fn interrupt_turn(&self, agent: &Terminal) -> Result<String, Failure> {
        self.interrupt(agent).await
    }
    async fn reconcile(&self, agent: &Terminal) -> Result<Terminal, Failure> {
        let current = self.agent(&agent.address, agent.created_ms).await?;
        if current.launch_key() != agent.launch_key() {
            return Err(Failure::Missing);
        }
        Ok(current)
    }
}

/// No transport handle, task text or journal access. Legacy start hints
/// cannot acknowledge an attempt. Elapsed includes warm readiness waits.
fn shadow_decision(result: &Result<Delivery, Failure>) -> &'static str {
    match result {
        Ok(d) if d.started == Some(true) => "start_observed",
        Err(error)
            if matches!(
                crate::delivery_failure(error).0,
                crate::history::State::NotSent
            ) =>
        {
            "not_sent"
        }
        _ => "reconcile",
    }
}

pub(crate) fn observe_legacy(
    agent: &Terminal,
    result: &Result<Delivery, Failure>,
    elapsed: Duration,
) {
    if std::env::var_os("SWARMHUB_DISPATCH_SHADOW").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let provider = match agent.template.as_deref() {
        Some(name @ ("codex" | "antigravity" | "opencode")) => name,
        _ => "other",
    };
    let _ = writeln!(
        std::io::stderr(),
        "dispatch_shadow provider={provider} decision={} legacy_wait_us={}",
        shadow_decision(result),
        elapsed.as_micros()
    );
}
pub(crate) mod structured;

const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);

/// Advance the workspace writer epoch on startup, fence prior-epoch attempts,
/// and run an initial reconciliation pass (cutoffs + late reply-receipt ACKs).
pub(crate) fn init_startup(
    history: &crate::history::History,
    at: i64,
) -> rusqlite::Result<(i64, attempts::ReconcileReport)> {
    let mut db = crate::history::connection(history.file())?;
    let (epoch, fenced) = attempts::init_epoch(&mut db, at)?;
    let mut report = attempts::reconcile(&mut db, at)?;
    report.fenced = fenced;
    report.settled = settle_acknowledged(&mut db)?;
    Ok((epoch, report))
}

/// Run one periodic reconciliation pass for cutoffs and late reply-receipt ACKs.
pub(crate) fn reconcile_once(
    history: &crate::history::History,
    at: i64,
) -> rusqlite::Result<attempts::ReconcileReport> {
    let mut db = crate::history::connection(history.file())?;
    let mut report = attempts::reconcile(&mut db, at)?;
    report.settled = settle_acknowledged(&mut db)?;
    if report.settled > 0 {
        history.notify_changed();
    }
    Ok(report)
}

/// Corrects messages that the journal still calls `unconfirmed` although their attempt was acknowledged later.
/// A busy provider can take longer than the caller waits (`structured::CALL_TIMEOUT`). The wrapper then records the
/// acceptance on the attempt alone, after the caller has given the message up (#todo-8305). Only an acknowledged
/// attempt counts, so nothing is sent again. The messages typed in the same prompt follow their first one.
fn settle_acknowledged(db: &mut rusqlite::Connection) -> rusqlite::Result<usize> {
    const LATE: &str = "SELECT s.task FROM dispatch_attempts a
         JOIN dispatch_sections s ON s.logical_delivery=a.logical_delivery
         JOIN journal j ON j.id=s.task
         WHERE a.phase='acknowledged' AND j.kind='task' AND j.state='unconfirmed'";
    // Most passes find nothing, and those take no write lock.
    if !db.query_row(&format!("SELECT EXISTS({LATE})"), [], |r| r.get::<_, bool>(0))? {
        return Ok(0);
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let tasks: Vec<i64> = tx
        .prepare(&format!(
            "WITH late(task) AS ({LATE})
             SELECT task FROM late
             UNION SELECT m.task FROM person_turn_members m JOIN late ON m.lead=late.task"
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut settled = 0;
    for task in tasks {
        settled += tx.execute(
            "UPDATE journal SET state='sent',detail=CASE WHEN detail='steer' THEN detail END
             WHERE id=?1 AND kind='task' AND state='unconfirmed'",
            [task],
        )?;
        tx.execute(
            "UPDATE person_pending SET state='delivered' WHERE task=?1 AND state='failed'
             AND EXISTS(SELECT 1 FROM journal WHERE id=?1 AND state='sent')",
            [task],
        )?;
    }
    tx.commit()?;
    Ok(settled)
}

pub(crate) fn status_snapshot(db: &rusqlite::Connection) -> rusqlite::Result<serde_json::Value> {
    let phase_counts: std::collections::BTreeMap<String, i64> =
        attempts::phase_counts(db)?.into_iter().collect();
    let unresolved = attempts::unresolved(db, 100)?;
    let telemetry_report = attempts::telemetry_report(db, 10_000)?;
    let bot_turn_transports = structured::list_bot_transports(db)?;
    let bot_session_backends = crate::sessions::list_bot_session_backends(db)?;
    let project_transports = crate::projects::list_project_transports(db)?;
    let writer_epoch = attempts::current_epoch(db)?;
    Ok(serde_json::json!({
        "writer_epoch": writer_epoch,
        "phase_counts": phase_counts,
        "unresolved": unresolved,
        "telemetry_report": telemetry_report,
        "bot_turn_transports": bot_turn_transports,
        "bot_session_backends": bot_session_backends,
        "project_transports": project_transports,
    }))
}

const DISPATCH_USAGE: &str = "Structured dispatch operator controls:
  swarmhub-herdr dispatch status
      Inspect phase counts, unresolved attempts, latency percentiles, bot transports, session backends, project transports, and the calls made to Herdr Core.
  swarmhub-herdr dispatch transport <BOT>
      Show the configured turn transport for a bot (core, codex_rpc, agy_acp, or claude_stream).
  swarmhub-herdr dispatch transport <BOT> <core|codex_rpc|agy_acp|claude_stream>
      Set a bot's turn transport override for future launches.
  swarmhub-herdr dispatch session-backend <BOT>
      Show the configured session backend for a bot (core or holder).
  swarmhub-herdr dispatch session-backend <BOT> <core|holder> [--strict]
      Set a bot's session backend override for future launches.
  swarmhub-herdr dispatch project-transport <PROJECT_ID>
      Show the configured project transport (core, local, or node).
  swarmhub-herdr dispatch project-transport <PROJECT_ID> <core|local>
      Set a project's transport binding to core or local.";

#[derive(Debug, PartialEq, Eq)]
enum DispatchCli {
    Help,
    Status,
    GetTransport { bot: String },
    SetTransport { bot: String, transport: String },
    GetSessionBackend { bot: String },
    SetSessionBackend { bot: String, backend: String, strict: bool },
    GetProjectTransport { project_id: i64 },
    SetProjectTransport { project_id: i64, transport: String },
}

fn parse_cli_args(args: &[String]) -> Result<DispatchCli, String> {
    match args.first().map(String::as_str) {
        None | Some("--help" | "-h" | "help") => Ok(DispatchCli::Help),
        Some("status") if args.len() == 1 => Ok(DispatchCli::Status),
        Some("transport") if args.len() == 2 => Ok(DispatchCli::GetTransport {
            bot: args[1].clone(),
        }),
        Some("transport") if args.len() == 3 => {
            let transport = args[2].trim();
            if !structured::valid_transport_name(transport) {
                return Err(format!(
                    "Invalid transport '{transport}'. Choose one of: core, codex_rpc, agy_acp, claude_stream."
                ));
            }
            Ok(DispatchCli::SetTransport {
                bot: args[1].clone(),
                transport: transport.to_owned(),
            })
        }
        Some("session-backend") if args.len() == 2 => Ok(DispatchCli::GetSessionBackend {
            bot: args[1].clone(),
        }),
        Some("session-backend") if args.len() == 3 || (args.len() == 4 && args[3] == "--strict") => {
            let backend = args[2].trim();
            if !crate::sessions::valid_session_backend_name(backend) {
                return Err(format!(
                    "Invalid session backend '{backend}'. Choose one of: core, holder."
                ));
            }
            let strict = args.len() == 4;
            if backend == "core" && strict {
                return Err("--strict is only valid with session backend 'holder'.".into());
            }
            Ok(DispatchCli::SetSessionBackend {
                bot: args[1].clone(),
                backend: backend.to_owned(),
                strict,
            })
        }
        Some("project-transport") if args.len() == 2 => {
            let project_id = args[1]
                .parse::<i64>()
                .map_err(|_| format!("Invalid project id '{}'.", args[1]))?;
            Ok(DispatchCli::GetProjectTransport { project_id })
        }
        Some("project-transport") if args.len() == 3 => {
            let project_id = args[1]
                .parse::<i64>()
                .map_err(|_| format!("Invalid project id '{}'.", args[1]))?;
            let transport = args[2].trim();
            if !matches!(transport, "core" | "local") {
                return Err(format!(
                    "Invalid project transport '{transport}'. Choose one of: core, local."
                ));
            }
            Ok(DispatchCli::SetProjectTransport {
                project_id,
                transport: transport.to_owned(),
            })
        }
        _ => Err(format!("Unknown dispatch arguments.\n{DISPATCH_USAGE}")),
    }
}

fn validate_bot_path_segment(id: &str) -> Result<String, String> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || trimmed
            .chars()
            .any(|c| matches!(c, '/' | '\\' | '?' | '#') || c.is_control())
    {
        return Err(format!("Invalid bot identifier '{trimmed}'."));
    }
    let mut encoded = String::with_capacity(trimmed.len());
    for byte in trimmed.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    Ok(encoded)
}

fn bot_transport_url(origin: &str, id: &str) -> Result<String, String> {
    let safe_id = validate_bot_path_segment(id)?;
    Ok(format!("{origin}/api/bots/{safe_id}/turn-transport"))
}

fn bot_session_backend_url(origin: &str, id: &str) -> Result<String, String> {
    let safe_id = validate_bot_path_segment(id)?;
    Ok(format!("{origin}/api/bots/{safe_id}/session-backend"))
}

async fn resolve_bot_id(
    client: &reqwest::Client,
    origin: &str,
    token: &str,
    query: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err("Bot identifier must not be empty.".into());
    }
    let resp = client
        .get(format!("{origin}/api/bots"))
        .bearer_auth(token)
        .send()
        .await?;
    if !resp.status().is_success() {
        validate_bot_path_segment(trimmed)?;
        return Ok(trimmed.to_owned());
    }
    let bytes = resp.bytes().await?;
    let body: serde_json::Value = serde_json::from_slice(&bytes)?;
    let lower = trimmed.to_ascii_lowercase();
    if let Some(bots) = body["bots"].as_array() {
        if let Some(bot) = bots.iter().find(|b| {
            b["id"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(&lower))
                || b["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&lower))
                || b["agent_name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&lower))
        }) && let Some(id) = bot["id"].as_str()
        {
            validate_bot_path_segment(id)?;
            return Ok(id.to_owned());
        }
    }
    validate_bot_path_segment(trimmed)?;
    Ok(trimmed.to_owned())
}

pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let raw: Result<Vec<String>, _> = std::env::args_os()
        .skip(2)
        .map(|arg| arg.into_string())
        .collect();
    let args = raw.map_err(|_| "Use UTF-8 arguments for dispatch commands.")?;
    let cmd = parse_cli_args(&args)?;
    if cmd == DispatchCli::Help {
        println!("{DISPATCH_USAGE}");
        return Ok(());
    }
    let token = std::env::var(crate::TOKEN_ENV)
        .map_err(|_| format!("Set {} to the workspace access token.", crate::TOKEN_ENV))?;
    let port = std::env::var("SWARMHUB_PORT")
        .unwrap_or_else(|_| "8787".into())
        .parse::<u16>()
        .map_err(|_| "SWARMHUB_PORT must be a port number.")?;
    let origin = format!("http://127.0.0.1:{port}");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let output: serde_json::Value = rt.block_on(async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()?;
        let response = match cmd {
            DispatchCli::Help => unreachable!(),
            DispatchCli::Status => {
                client
                    .get(format!("{origin}/api/dispatch/status"))
                    .bearer_auth(&token)
                    .send()
                    .await?
            }
            DispatchCli::GetTransport { bot } => {
                let id = resolve_bot_id(&client, &origin, &token, &bot).await?;
                let url = bot_transport_url(&origin, &id)?;
                client.get(url).bearer_auth(&token).send().await?
            }
            DispatchCli::SetTransport { bot, transport } => {
                let id = resolve_bot_id(&client, &origin, &token, &bot).await?;
                let url = bot_transport_url(&origin, &id)?;
                client
                    .post(url)
                    .header(reqwest::header::ORIGIN, &origin)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .bearer_auth(&token)
                    .body(serde_json::json!({ "transport": transport }).to_string())
                    .send()
                    .await?
            }
            DispatchCli::GetSessionBackend { bot } => {
                let id = resolve_bot_id(&client, &origin, &token, &bot).await?;
                let url = bot_session_backend_url(&origin, &id)?;
                client.get(url).bearer_auth(&token).send().await?
            }
            DispatchCli::SetSessionBackend {
                bot,
                backend,
                strict,
            } => {
                let id = resolve_bot_id(&client, &origin, &token, &bot).await?;
                let url = bot_session_backend_url(&origin, &id)?;
                client
                    .post(url)
                    .header(reqwest::header::ORIGIN, &origin)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .bearer_auth(&token)
                    .body(
                        serde_json::json!({ "session_backend": backend, "strict": strict })
                            .to_string(),
                    )
                    .send()
                    .await?
            }
            DispatchCli::GetProjectTransport { project_id } => {
                client
                    .get(format!("{origin}/api/projects/{project_id}/transport"))
                    .bearer_auth(&token)
                    .send()
                    .await?
            }
            DispatchCli::SetProjectTransport {
                project_id,
                transport,
            } => {
                client
                    .post(format!("{origin}/api/projects/{project_id}/transport"))
                    .header(reqwest::header::ORIGIN, &origin)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .bearer_auth(&token)
                    .body(serde_json::json!({ "project_transport": transport }).to_string())
                    .send()
                    .await?
            }
        };
        let status = response.status();
        let bytes = response.bytes().await?;
        let parsed: serde_json::Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| serde_json::json!({ "error": String::from_utf8_lossy(&bytes) }));
        if !status.is_success() {
            return Err::<_, Box<dyn std::error::Error>>(
                format!("Workspace returned HTTP {status}: {parsed}").into(),
            );
        }
        Ok(parsed)
    })?;
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

/// Fence prior-epoch attempts synchronously at startup and spawn the periodic
/// reconciler for expired cutoffs and late reply-receipt ACKs.
/// Fails closed if startup epoch fencing fails so the workspace never runs unfenced.
pub(crate) fn start_reconciling(history: crate::history::History) -> rusqlite::Result<i64> {
    let (epoch, _) = init_startup(&history, crate::history::now())?;
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        loop {
            tick.tick().await;
            let h = history.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = reconcile_once(&h, crate::history::now());
            })
            .await;
        }
    });
    Ok(epoch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::History;

    #[test]
    fn startup_fences_prior_epoch_and_periodic_reconcile_repairs_and_closes() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (task1, key) = history
            .start_launch("core", "bot", "first", None, "{}", "")
            .unwrap()
            .unwrap();
        let (task2, _) = history
            .start_launch("core", "bot2", "second", None, "{}", "")
            .unwrap()
            .unwrap();
        {
            let mut db = crate::history::connection(history.file()).unwrap();
            let mut tx = db.transaction().unwrap();
            for (task, deadline) in [(task1, 2000_i64), (task2, 2000_i64)] {
                let sections = [attempts::Section { task, outbox: None }];
                let logical = format!("task:{task}");
                let req = attempts::Request {
                    logical: &logical,
                    client_id: None,
                    launch: &key,
                    address: "t1",
                    created_ms: 10,
                    backend: "codex_rpc",
                    epoch: 1,
                    session: "s1",
                    payload: b"hello",
                    sections: &sections,
                    deadline_ms: deadline,
                };
                assert_eq!(
                    attempts::enqueue(&mut tx, &req, 100).unwrap(),
                    attempts::Admission::Created
                );
                let cur = attempts::latest(&tx, &logical).unwrap().unwrap();
                assert!(attempts::advance(&mut tx, &cur, attempts::Change::Reserve, 101).unwrap());
                let cur = attempts::latest(&tx, &logical).unwrap().unwrap();
                assert!(attempts::advance(&mut tx, &cur, attempts::Change::Intent, 102).unwrap());
            }
            let cur2 = attempts::latest(&tx, &format!("task:{task2}"))
                .unwrap()
                .unwrap();
            assert!(attempts::advance(&mut tx, &cur2, attempts::Change::Refused, 103).unwrap());
            tx.commit().unwrap();
        }

        // Startup fences epoch 1 -> epoch 2 (task1 submitting->uncertain, task2 stays not_sent@epoch2).
        let (epoch, start_rep) = init_startup(&history, 1000).unwrap();
        assert_eq!(epoch, 2);
        assert_eq!(start_rep.fenced, 2);
        assert_eq!(start_rep.cutoffs, 0);

        // Periodic reconcile after deadline closes task1 -> unconfirmed, task2 -> stopped.
        let rep = reconcile_once(&history, 2500).unwrap();
        assert_eq!(rep.cutoffs, 2);
        assert_eq!(rep.late_acks, 0);
        let db = history.db().unwrap();
        assert_eq!(
            attempts::latest(&db, &format!("task:{task1}"))
                .unwrap()
                .unwrap()
                .phase,
            "unconfirmed"
        );
        assert_eq!(
            attempts::latest(&db, &format!("task:{task2}"))
                .unwrap()
                .unwrap()
                .phase,
            "stopped"
        );

        // Late reply receipt repairs unconfirmed task1 -> acknowledged.
        let reply_id: i64 = db
            .query_row(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES('core','t1',10,'bot','reply','received','done',3000) RETURNING id",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO task_reply_receipts(task, reply) VALUES(?1, ?2)",
            rusqlite::params![task1, reply_id],
        )
        .unwrap();
        drop(db);

        let rep = reconcile_once(&history, 3100).unwrap();
        assert_eq!(rep.late_acks, 1);
        let db = history.db().unwrap();
        assert_eq!(
            attempts::latest(&db, &format!("task:{task1}"))
                .unwrap()
                .unwrap()
                .phase,
            "acknowledged"
        );
    }

    /// #todo-8305: the agent took a message 73 s after it was handed over; the caller had given up after 20 s.
    #[test]
    fn a_late_acceptance_settles_the_unconfirmed_message_and_leaves_the_queue_alone() {
        use attempts::{Change, Evidence, EvidenceKind};
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let message = |state: &str, queue: &str, detail: Option<&str>| -> i64 {
            let task = db
                .query_row(
                    "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,detail,at_ms,task_origin)
                     VALUES('core','h1',10,'bot','task',?1,'text',?2,1,'user') RETURNING id",
                    rusqlite::params![state, detail],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO person_pending(bot,core_id,address,created_ms,task,prompt,state,created_at_ms,bot_message)
                 VALUES('b','core','h1',10,?1,'',?2,1,1)",
                rusqlite::params![task, queue],
            )
            .unwrap();
            task
        };
        let card = message("unconfirmed", "failed", Some("Timed out before delivery to the bot could be confirmed."));
        let rider = message("unconfirmed", "failed", None);
        let lost = message("unconfirmed", "failed", None);
        let followup = message("pending", "pending", Some("Waiting for the current task to finish."));
        db.execute("INSERT INTO person_turn_members(task,lead) VALUES(?1,?1),(?2,?1)", [card, rider]).unwrap();
        drop(db);
        let rows = |task: i64| -> (String, Option<String>, String) {
            history
                .db()
                .unwrap()
                .query_row(
                    "SELECT j.state,j.detail,p.state FROM journal j JOIN person_pending p ON p.task=j.id WHERE j.id=?1",
                    [task],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap()
        };
        let step = |task: i64, change: Change<'_>, at: i64| {
            let mut db = crate::history::connection(history.file()).unwrap();
            let mut tx = db.transaction().unwrap();
            let current = attempts::latest(&tx, &format!("task:{task}")).unwrap().unwrap();
            assert!(attempts::advance(&mut tx, &current, change, at).unwrap());
            tx.commit().unwrap();
        };
        for task in [card, lost] {
            let logical = format!("task:{task}");
            let mut db = crate::history::connection(history.file()).unwrap();
            let mut tx = db.transaction().unwrap();
            let request = attempts::Request {
                logical: &logical,
                client_id: None,
                launch: "launch",
                address: "h1",
                created_ms: 10,
                backend: "agy_acp",
                epoch: 1,
                session: "s1",
                payload: b"text",
                sections: &[attempts::Section { task, outbox: None }],
                deadline_ms: 60_000,
            };
            assert_eq!(attempts::enqueue(&mut tx, &request, 100).unwrap(), attempts::Admission::Created);
            tx.commit().unwrap();
            drop(db);
            step(task, Change::Reserve, 101);
            step(task, Change::Intent, 102);
            step(task, Change::Lost, 20_000);
        }

        // Nobody has accepted it yet, so the receipt stays honest.
        assert_eq!(reconcile_once(&history, 30_000).unwrap().settled, 0);
        assert_eq!(rows(card).0, "unconfirmed");

        for (cursor, event, kind) in [(1, "accepted", EvidenceKind::Acceptance), (2, "started", EvidenceKind::TurnStarted)] {
            let current = attempts::latest(&history.db().unwrap(), &format!("task:{card}")).unwrap().unwrap();
            let evidence = Evidence {
                logical: &current.logical,
                launch: &current.launch,
                session: &current.session,
                turn: "46",
                attempt: current.attempt,
                epoch: current.epoch,
                digest: &current.digest,
                event,
                cursor,
                kind,
            };
            step(card, Change::Evidence(evidence), 73_000 + cursor);
        }
        assert_eq!(reconcile_once(&history, 75_000).unwrap().settled, 2);
        assert_eq!(rows(card), ("sent".into(), None, "delivered".into()));
        assert_eq!(rows(rider), ("sent".into(), None, "delivered".into()), "typed in the same prompt");
        assert_eq!(rows(lost), ("unconfirmed".into(), None, "failed".into()), "no proof, no change");
        assert_eq!(
            rows(followup),
            ("pending".into(), Some("Waiting for the current task to finish.".into()), "pending".into())
        );
        assert_eq!(reconcile_once(&history, 80_000).unwrap().settled, 0);
    }

    #[test]
    fn dispatch_cli_parses_status_and_transport_commands() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert_eq!(parse_cli_args(&s(&[])).unwrap(), DispatchCli::Help);
        assert_eq!(parse_cli_args(&s(&["--help"])).unwrap(), DispatchCli::Help);
        assert_eq!(parse_cli_args(&s(&["status"])).unwrap(), DispatchCli::Status);
        assert_eq!(
            parse_cli_args(&s(&["transport", "jarvis"])).unwrap(),
            DispatchCli::GetTransport {
                bot: "jarvis".into()
            }
        );
        for valid in ["core", "codex_rpc", "agy_acp"] {
            assert_eq!(
                parse_cli_args(&s(&["transport", "jarvis", valid])).unwrap(),
                DispatchCli::SetTransport {
                    bot: "jarvis".into(),
                    transport: valid.into()
                }
            );
        }
        assert!(parse_cli_args(&s(&["transport", "jarvis", "invalid"])).is_err());
        assert!(parse_cli_args(&s(&["status", "extra"])).is_err());
        assert_eq!(
            parse_cli_args(&s(&["session-backend", "jarvis"])).unwrap(),
            DispatchCli::GetSessionBackend {
                bot: "jarvis".into()
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["session-backend", "jarvis", "holder"])).unwrap(),
            DispatchCli::SetSessionBackend {
                bot: "jarvis".into(),
                backend: "holder".into(),
                strict: false
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["session-backend", "jarvis", "holder", "--strict"])).unwrap(),
            DispatchCli::SetSessionBackend {
                bot: "jarvis".into(),
                backend: "holder".into(),
                strict: true
            }
        );
        assert!(parse_cli_args(&s(&["session-backend", "jarvis", "core", "--strict"])).is_err());
        assert!(parse_cli_args(&s(&["session-backend", "jarvis", "bogus"])).is_err());
        assert_eq!(
            parse_cli_args(&s(&["project-transport", "42"])).unwrap(),
            DispatchCli::GetProjectTransport { project_id: 42 }
        );
        assert_eq!(
            parse_cli_args(&s(&["project-transport", "42", "local"])).unwrap(),
            DispatchCli::SetProjectTransport {
                project_id: 42,
                transport: "local".into()
            }
        );
        assert!(parse_cli_args(&s(&["project-transport", "42", "invalid"])).is_err());
    }

    #[test]
    fn bot_transport_url_rejects_path_injection_and_encodes_segments() {
        let origin = "http://127.0.0.1:8787";
        assert_eq!(
            bot_transport_url(origin, "bot-123_abc.v1").unwrap(),
            "http://127.0.0.1:8787/api/bots/bot-123_abc.v1/turn-transport"
        );
        assert_eq!(
            bot_transport_url(origin, "bot with space").unwrap(),
            "http://127.0.0.1:8787/api/bots/bot%20with%20space/turn-transport"
        );
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../dispatch/status",
            "foo/bar",
            "foo\\bar",
            "foo?admin=1",
            "foo#frag",
            "a..b",
            "bot\nid",
        ] {
            assert!(
                bot_transport_url(origin, bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn start_reconciling_fails_closed_when_startup_fencing_fails() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        // Drop dispatch_meta/dispatch_attempts to force init_startup failure.
        history
            .db()
            .unwrap()
            .execute_batch("DROP TABLE dispatch_attempts;")
            .unwrap();
        assert!(start_reconciling(history).is_err());
    }
}
