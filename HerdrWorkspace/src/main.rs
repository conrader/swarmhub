// The bot MCP tool list in bots/mcp.rs is one large json! literal.
#![recursion_limit = "256"]

// Keep the daemon's descriptors intact for subprocesses and in-place update execs.
#[macro_use]
mod daemon_log;

mod activity;
mod ai_accounts;
mod ai_quota;
mod server_load;
mod ai_sign_in;
mod agent;
mod agent_fifo;
mod alerts;
mod app_layout;
mod appearance;
mod approval_rules;
mod command_reviewer;
mod command_summary;
mod quick_ack;
mod fast_desk;
mod project_command_rules;
mod approvals;
mod attention;
mod background_commands;
mod bot_agent_settings;
mod bot_messages;
mod bots;
mod browser_box;
mod codex_agent;
mod core;
mod core_rest;
mod desktop;
mod dispatch;
mod drive_access;
mod drive_files;
mod drive_oauth;
mod gdrive_integration;
mod gdrive_oauth;
mod gmail_integration;
mod gmail_oauth;
mod google_oauth_broker;
mod google_oauth_handover;
mod google_scopes;
mod email_drafts;
mod episodic_memory;
mod events;
mod fleet_notes;
mod fleet_policy;
#[cfg(test)]
mod fleet_tests;
mod file_preview;
mod media_http;
mod first_time;
mod gcal_integration;
mod gcal_oauth;
mod gemini_agent;
mod antigravity_agent;
mod antigravity_reaper;
mod git_tools;
mod github_api;
mod github_auth;
mod github_integration;
mod github_project;
mod grok_import;
mod group_forms;
mod integration_page;
mod group_handoffs;
mod group_preview;
mod group_routes;
mod groups;
mod helpers;
mod history;
mod holder;
mod line_integration;
mod line_runtime;
mod wechat_bridge;
mod wechat_integration;
mod wechat_runtime;
mod messenger_bridge;
mod messenger_integration;
mod messenger_runtime;
mod history_http;
mod job_reviews;
mod job_worker;
mod jobs;
mod launch_capacity;
mod linked_files;
mod live_reply;
mod machines;
mod node;
mod markdown;
mod meetings;
mod memory_proposals;
mod opencode_agent;
mod page_share;
mod pages;
mod outbound;
mod parks;
mod pdf_assets;
mod person_profile;
mod platform;
mod portable_profiles;
mod profile_avatars;
mod profiles;
mod projects;
mod project_notes;
mod pwa;
mod ci_push;
mod reactions;
mod read_only;
mod results;
mod roster_sections;
mod routine_drafts;
mod routine_proposals;
mod routine_routes;
mod routines;
mod runtimes;
mod secret_mask;
mod session_metrics;
mod search;
mod service;
mod sessions;
mod session_usage;
mod runtime_account;
mod skill_proposals;
mod skills;
mod skillshare;
mod slack_events;
mod task_files;
mod telegram_integration;
mod telegram_runtime;
mod terminal;
mod todo_steps;
mod tool_activity;
mod transcripts;
mod triggers;
mod turn_steps;
mod update;
mod vault;
mod voice;
mod warm;
mod webdav;
mod whatsapp_accounts;
mod whatsapp_bridge;
mod whatsapp_integration;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use core::{Core, Failure};
use dispatch::TurnTransport;
use sessions::SessionBackend;
use history::{History, State as DeliveryState, StoreError};
use serde::Deserialize;
use serde_json::json;
use std::{net::Ipv4Addr, path::PathBuf};

#[derive(Clone)]
struct Workspace {
    core: Core,
    worker_core: Option<Core>,
    history: History,
    fleet_policy: Result<Option<fleet_policy::Authority>, fleet_policy::Error>,
    parks: parks::Service,
    approvals: approvals::Desk,
    drafts: live_reply::Drafts,
    connected_files: Option<webdav::Folder>,
    drive_access: drive_access::Desk,
    drive_files: Option<drive_files::Drive>,
    github_project: Option<github_project::Project>,
    vault: Option<vault::Vault>,
    slack: Option<slack_events::Signing>,
    browser_boxes: std::sync::Arc<browser_box::Boxes>,
    port: u16,
    token: String,
}

/// Every delivery looks at the holder's sessions, so one that hangs must not stop the bots on Core.
const HOLDER_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

impl Workspace {
    fn fleet_authority(&self) -> fleet_policy::Inspection {
        fleet_policy::inspect_configuration(&self.fleet_policy)
    }

    /// Lists terminals from Core plus any live/recorded sessions from the Holder backend
    /// when this workspace uses holder sessions.
    pub(crate) async fn agents(&self) -> Result<Vec<core::Terminal>, Failure> {
        Ok(self.listed_agents().await?.0)
    }

    /// `agents`, and whether the holder listed its sessions too. After `false` a holder session that is missing
    /// from the list can still run.
    pub(crate) async fn listed_agents(&self) -> Result<(Vec<core::Terminal>, bool), Failure> {
        if !sessions::holder::holder_active_for(&self.history) {
            return Ok((self.core.agents().await?, true));
        }
        let mut agents = match core_rest::of(&self.history) {
            Some(rest) => rest.ended,
            None => self.core.agents().await?,
        };
        let Ok(Ok(holder_agents)) = tokio::time::timeout(
            HOLDER_LOOKUP_TIMEOUT,
            sessions::holder_for(&self.history).list(),
        )
        .await
        else {
            return Ok((agents, false));
        };
        for terminal in holder_agents {
            if !agents
                .iter()
                .any(|a| a.address == terminal.address && a.created_ms == terminal.created_ms)
            {
                agents.push(terminal);
            }
        }
        Ok((agents, true))
    }

    /// What Core says about itself. Core is not asked while no session runs in it (`core_rest`), so do not start or
    /// type anything on the strength of this answer.
    pub(crate) async fn core_hello(&self) -> Result<core::Hello, Failure> {
        match core_rest::of(&self.history) {
            Some(rest) => Ok(rest.hello),
            None => self.core.identify().await,
        }
    }

    /// Core's templates. While no session runs in Core, it is asked again only when a template file changed.
    pub(crate) async fn templates(&self) -> Result<Vec<core::Template>, Failure> {
        if let Some(templates) = core_rest::templates(&self.history) {
            return Ok(templates);
        }
        let before_hello = core_rest::of(&self.history).map(|rest| rest.hello);
        let stamp = service::templates_stamp();
        let templates = self.core.templates().await?;
        core_rest::keep_templates(&self.history, &templates, stamp, before_hello.as_ref());
        Ok(templates)
    }

    /// Whether this bot's sessions start in the session holder or not at all. False when that cannot be read, so that
    /// Core is asked.
    pub(crate) fn holder_only(&self, bot: &str) -> bool {
        self.history
            .reader()
            .ok()
            .and_then(|db| sessions::effective_session_backend(&db, Some(bot)).ok())
            .is_some_and(|backend| {
                backend.session_backend == sessions::SessionBackendKind::Holder && backend.strict
            })
    }

    /// Core's hello for a launch. A launch that may start in Core always asks it. One that is `holder_only` needs
    /// nothing from Core, so the kept answer is enough.
    async fn launch_hello(&self, holder_only: bool) -> Result<core::Hello, Failure> {
        if holder_only && let Some(rest) = core_rest::of(&self.history) {
            return Ok(rest.hello);
        }
        let hello = self.core.identify().await?;
        core_rest::met(&self.history, &hello);
        Ok(hello)
    }

    /// Core's templates for a launch, by the same rule as `launch_hello`.
    pub(crate) async fn launch_templates(&self, holder_only: bool) -> Result<Vec<core::Template>, Failure> {
        if holder_only { self.templates().await } else { self.core.templates().await }
    }

    /// `Core::probe_blocked_window`. A session in the holder has no window that could hold a message back.
    pub(crate) async fn probe_blocked_window(
        &self,
        agent: &core::Terminal,
    ) -> Result<Option<core::BlockedWindow>, ()> {
        if agent.is_holder() {
            return Ok(None);
        }
        self.core.probe_blocked_window(agent).await
    }

    /// `Core::dialog_text`. A session in the holder has no screen to read one from.
    pub(crate) async fn dialog_text(&self, agent: &core::Terminal) -> Option<String> {
        if agent.is_holder() {
            return None;
        }
        self.core.dialog_text(agent).await
    }

    /// Core's id. Core is not asked while no session runs in it (`core_rest`).
    pub(crate) async fn core_id(&self) -> Result<String, Failure> {
        Ok(self.core_id_and_events().await?.0)
    }

    /// `core_id`, and whether Core reports the events of its sessions. While none runs in it, it has none to report.
    pub(crate) async fn core_id_and_events(&self) -> Result<(String, bool), Failure> {
        if let Some(rest) = core_rest::of(&self.history) {
            return Ok((rest.hello.core.id, false));
        }
        let hello = self.core.identify().await?;
        let events = hello.supports("events.subscribe");
        Ok((hello.core.id, events))
    }

    /// The Core id that the launch with this key is recorded under. A launch in the holder keeps the one it was
    /// recorded with, so Core is not asked. Any other launch belongs to the Core that runs now.
    pub(crate) async fn launch_core_id(&self, key: &str) -> Result<String, Failure> {
        // Check `session_launches` and `bot_state` (`holder_launch:<key>`) in one snapshot so a concurrent
        // `session_launches` insert + marker delete cannot cause both checks to miss.
        let recorded = self.history.reader().ok().and_then(|db| {
            db.query_row(
                "SELECT j.core_id FROM journal j
                 WHERE j.launch_key=?1 AND j.core_id!=''
                   AND (EXISTS(SELECT 1 FROM session_launches s WHERE s.backend='holder' AND s.launch_key=?1)
                     OR EXISTS(SELECT 1 FROM bot_state b WHERE b.key='holder_launch:'||?1))
                 ORDER BY j.id DESC LIMIT 1",
                [key],
                |row| row.get::<_, String>(0),
            )
            .ok()
        });
        match recorded {
            Some(id) => Ok(id),
            None => self.core_id().await,
        }
    }

    /// `launch_core_id` for a session by its address and start time.
    pub(crate) async fn session_core_id(&self, address: &str, created: u64) -> Result<String, Failure> {
        match self.holder_launch_core_id("s.address=?1 AND s.created_ms=?2", address, Some(created)) {
            Some(id) => Ok(id),
            None => self.core_id().await,
        }
    }

    fn holder_launch_core_id(&self, which: &str, id: &str, created: Option<u64>) -> Option<String> {
        let db = self.history.reader().ok()?;
        db.query_row(
            &format!(
                "SELECT j.core_id FROM session_launches s JOIN journal j ON j.launch_key=s.launch_key
                 WHERE s.backend='holder' AND {which} AND j.core_id!='' LIMIT 1"
            ),
            rusqlite::params![id, created],
            |row| row.get(0),
        )
        .ok()
    }

    /// False when this workspace has holder sessions and the holder does not list them, so that a session
    /// missing from `agents` can still run.
    pub(crate) async fn holder_answers(&self) -> bool {
        !sessions::holder::holder_active_for(&self.history)
            || matches!(
                tokio::time::timeout(HOLDER_LOOKUP_TIMEOUT, sessions::holder_for(&self.history).list()).await,
                Ok(Ok(_))
            )
    }

    /// Looks up a single terminal by `(id, created)` from Holder or Core.
    pub(crate) async fn agent(&self, id: &str, created: u64) -> Result<core::Terminal, Failure> {
        if sessions::is_holder_session(&self.history, id, created).await {
            tokio::time::timeout(
                HOLDER_LOOKUP_TIMEOUT,
                sessions::holder_for(&self.history).get(id, created),
            )
            .await
            .unwrap_or(Err(Failure::Unreachable))
        } else {
            self.core.agent(id, created).await
        }
    }

    /// Refreshes an already-resolved `Terminal` from its owning backend (Holder or Core).
    pub(crate) async fn refresh_agent(
        &self,
        agent: &core::Terminal,
    ) -> Result<core::Terminal, Failure> {
        if agent.is_holder()
            || sessions::is_holder_session(&self.history, &agent.address, agent.created_ms).await
        {
            tokio::time::timeout(
                HOLDER_LOOKUP_TIMEOUT,
                sessions::holder_for(&self.history).get(&agent.address, agent.created_ms),
            )
            .await
            .unwrap_or(Err(Failure::Unreachable))
        } else {
            self.core.agent(&agent.address, agent.created_ms).await
        }
    }

    /// What a terminal shows, from its owning backend. Core gives the screen. The holder has only the raw output or
    /// the frames of the session, which can quote any text: do not look for a dialog or a prompt in them.
    pub(crate) async fn output(&self, agent: &core::Terminal) -> Result<core::Output, Failure> {
        if agent.is_holder()
            || sessions::is_holder_session(&self.history, &agent.address, agent.created_ms).await
        {
            tokio::time::timeout(
                HOLDER_LOOKUP_TIMEOUT,
                sessions::holder_for(&self.history).observe(agent),
            )
            .await
            .unwrap_or(Err(Failure::Unreachable))
        } else {
            self.core.output(agent).await
        }
    }

    /// Stages a file for a terminal on its owning backend (Holder or Core). Core knows no holder session.
    pub(crate) async fn stage_file(
        &self,
        agent: &core::Terminal,
        name: &str,
        bytes: &[u8],
    ) -> Result<core::StagedFile, Failure> {
        if agent.is_holder()
            || sessions::is_holder_session(&self.history, &agent.address, agent.created_ms).await
        {
            sessions::holder_for(&self.history).stage(agent, name, bytes).await
        } else {
            self.core.stage(agent, name, bytes).await
        }
    }

    /// Ends a terminal on its owning backend (Holder or Core).
    pub(crate) async fn end_agent(
        &self,
        agent: &core::Terminal,
    ) -> Result<core::Terminal, Failure> {
        let result = if agent.is_holder()
            || sessions::is_holder_session(&self.history, &agent.address, agent.created_ms).await
        {
            sessions::holder_for(&self.history).end_session(agent).await
        } else {
            self.core.end(agent).await
        };
        if matches!(&result, Ok(_) | Err(Failure::Missing))
            && let Some(key) = agent.launch_key()
        {
            let _ = dispatch::structured::clear_ended(&self.history, agent);
            let _ = crate::helpers::tmp::remove_for_key_async(self.history.file().to_path_buf(), key.to_owned()).await;
        }
        result
    }

    /// Ends a specific previously-abandoned session identified by exact `(address, created_ms)`.
    /// Returns `Ok(())` only when the session is confirmed ended or already missing.
    pub(crate) async fn end_exact_session(
        &self,
        address: &str,
        created_ms: u64,
        holder: bool,
    ) -> Result<(), Failure> {
        if holder || sessions::is_holder_session(&self.history, address, created_ms).await {
            let backend = sessions::holder_for(&self.history);
            match backend.get(address, created_ms).await {
                Ok(term) => match backend.end_session(&term).await {
                    Ok(_) | Err(Failure::Missing) => Ok(()),
                    Err(err) => Err(err),
                },
                Err(Failure::Missing) => Ok(()),
                Err(err) => Err(err),
            }
        } else {
            match self.core.agent(address, created_ms).await {
                Ok(term) => {
                    if term.require_live().is_err() {
                        return Ok(());
                    }
                    match self.core.end(&term).await {
                        Ok(_) | Err(Failure::Missing) => Ok(()),
                        Err(err) => Err(err),
                    }
                }
                Err(Failure::Missing) => Ok(()),
                Err(err) => Err(err),
            }
        }
    }

    async fn send_to_agent_with_group(
        &self,
        agent: &core::Terminal,
        prompt: String,
        group: Option<group_preview::Binding>,
    ) -> Result<core::Delivery, Failure> {
        let _turn = task_turn(self, &agent.address, agent.created_ms).await;
        let sent = self
            .send_to_agent_waiting(agent, prompt, group, None, warm::Wait::Background { queued: false })
            .await?;
        refuse_blocked(sent)
    }

    /// `wait`: who waits if the agent was started ahead of its first task and is not ready yet (`warm`).
    async fn send_to_agent_waiting(
        &self,
        agent: &core::Terminal,
        prompt: String,
        group: Option<group_preview::Binding>,
        record: Option<i64>,
        wait: warm::Wait,
    ) -> Result<core::Delivery, Failure> {
        self.send_to_agent_waiting_with_riders(agent, prompt, group, record, wait, Vec::new())
            .await
    }

    async fn send_to_agent_waiting_with_riders(
        &self,
        agent: &core::Terminal,
        prompt: String,
        group: Option<group_preview::Binding>,
        record: Option<i64>,
        wait: warm::Wait,
        riders: Vec<i64>,
    ) -> Result<core::Delivery, Failure> {
        let started = std::time::Instant::now();
        let sent = warm::send_with_riders(self, agent, prompt, group, record, wait, riders).await;
        dispatch::observe_legacy(agent, &sent, started.elapsed());
        if let Some(task) = record
            && sent.as_ref().is_ok_and(|d| d.started == Some(true))
        {
            fast_desk::observed_start(&self.history, task);
        }
        sent
    }

    async fn send_opencode(&self, agent: &core::Terminal, prompt: String, group: Option<group_preview::Binding>,
                           wait: warm::Wait) -> Result<core::Delivery, Failure> {
        core::validate_task(&prompt)?;
        let current = self
            .core
            .agent(&agent.address, agent.created_ms)
            .await
            .map_err(|_| {
                Failure::Input("The OpenCode session could not be checked. The task was not sent.")
            })?;
        if !current.uses_opencode_api() || current.launch_key() != agent.launch_key() {
            return Err(Failure::Missing);
        }
        current.require_live()?;
        if current
            .status
            .as_ref()
            .is_some_and(|status| status.state == "blocked")
        {
            return Err(Failure::Rejected(
                "blocked".into(),
                "This agent needs attention before it can receive another task.".into(),
            ));
        }
        let person_profile::Prompt { text: prompt, shown } =
            person_profile::prompt(&self.history, current.display_name(), prompt)?;
        wait.before_write(self, &current)?;
        let sent = match group {
            Some(binding) => {
                opencode_agent::follow_up::send_group(
                    self.history.file(),
                    &current,
                    &prompt,
                    binding,
                )
                .await
            }
            None => opencode_agent::follow_up::send(self.history.file(), &current, &prompt).await,
        };
        if sent.is_ok() {
            shown.delivered(&self.history);
        }
        sent
    }
}

fn main() -> std::process::ExitCode {
    use std::process::Termination;
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|cmd| cmd == "service" && args.next().is_some_and(|verb| verb == "run")) {
        daemon_log::enable();
        if let Err(error) = run() {
            eprintln!("Error: {error:?}");
            return std::process::ExitCode::FAILURE;
        }
        return std::process::ExitCode::SUCCESS;
    }
    run().report()
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Run synchronous CLI commands (especially `update-watch`, which forks via `platform::detach`)
    // and `service::prepare_run` (which mutates process env) before creating any multi-threaded
    // Tokio worker pool: calling `fork()` or `setenv()` in a multi-threaded macOS process is UB
    // and caused detached `update-watch` children to deadlock indefinitely.
    let mut service_cli = false;
    let mut async_command: Option<std::ffi::OsString> = None;
    if let Some(command) = std::env::args_os().nth(1) {
        if command == "node" {
            return node::cli();
        }
        if command == "holder" {
            return holder::cli();
        }
        if command == "cleanup-helper-todos" {
            return bots::todos::cleanup_cli();
        }
        if command == "import-board" {
            return bots::board::import_cli();
        }
        if command == "board-compare" {
            return bots::board::compare::cli();
        }
        if let Some(program) = command.to_str().and_then(|s| s.strip_prefix("run-")) {
            ai_accounts::apply_template_home(program)?;
        }
        // Both login help and status execute agy. Never probe the host on isolation failure.
        if command == "antigravity-account" && ai_accounts::isolate_agy().is_err() {
            println!("{}", serde_json::to_string(&runtime_account::Account::default())?);
            return Ok(());
        }
        if command == "run-antigravity" || command == "antigravity-models"
            || command == "antigravity-usage"
            || (command == "sign-in" && std::env::args_os().nth(2).is_some_and(|p| p == "antigravity"))
        {
            ai_accounts::isolate_agy()?;
        }
        if command == "sign-in" {
            return ai_sign_in::cli();
        }
        if command == "codex-account"
            || command == "opencode-account"
            || command == "opencode-readiness"
            || command == "claude-account"
            || command == "gemini-account"
            || command == "antigravity-account"
            || command == codex_agent::stream::COMMAND
            || command == "mcp-browser"
        {
            async_command = Some(command);
        } else if command != "service" {
            return agent::run(&command);
        } else if std::env::args_os().nth(2).is_none_or(|verb| verb != "run") {
            service_cli = true;
        } else {
            service::prepare_run()?;
        }
    }
fn server_worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(8, 16))
        .unwrap_or(8)
}

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(server_worker_threads())
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        if let Some(command) = async_command {
            if command == codex_agent::stream::COMMAND {
                return codex_agent::stream::run().await;
            }
            if command == "mcp-browser" {
                return browser_box::relay::client().await;
            }
            return runtime_account::cli(&command.to_string_lossy()).await;
        }
        if service_cli {
            return service::cli().await;
        }
        helpers::remember_review_bridge();
        let served = serve().await;
        // A new version that cannot start gives its place back to the one before it (`update`).
        if let Err(error) = &served {
            update::failed_start(&error.to_string());
        }
        served
    })
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let began = std::time::Instant::now();
    update::init()?;
    let socket = PathBuf::from(
        std::env::var_os("HC_SOCKET")
            .ok_or("Set HC_SOCKET to the running Herdr Core's Unix socket.")?,
    );
    if !socket.is_absolute() {
        return Err("HC_SOCKET must be an absolute path.".into());
    }
    let token = std::env::var(TOKEN_ENV)
        .map_err(|_| "Set SWARMHUB_ACCESS_TOKEN to a random 64-character hex string.")?;
    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("SWARMHUB_ACCESS_TOKEN must be a random 64-character hex string.".into());
    }
    core::agent_cwd().map_err(|_| core::AGENT_CWD_ERROR)?;
    let port = std::env::var("SWARMHUB_PORT")
        .unwrap_or_else(|_| "8787".into())
        .parse()?;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let port = listener.local_addr()?.port();
    // The count of Core calls starts with the server, not with the first call.
    core::calls();
    let history = History::open()?;
    let fleet_policy = fleet_policy::Authority::configured(fleet_policy::Role::Bridge);
    if let Err(error) = &fleet_policy {
        eprintln!("SwarmHub fleet authority held: {error}");
    }
    if let Ok(Some(store)) = &fleet_policy {
        match history.db() {
            Ok(mut db) => {
                if let Err(error) = store.audit(&mut db) {
                    eprintln!("SwarmHub fleet policy audit unavailable: {error}");
                }
            }
            Err(_) => eprintln!("SwarmHub fleet policy audit could not open the journal."),
        }
    }
    let vault = vault::Vault::configured(history.file())?;
    let workspace = Workspace {
        worker_core: jobs::configured_core(&socket),
        core: Core(socket),
        connected_files: webdav::Folder::configured(&history, vault.as_ref())?,
        drive_access: drive_access::Desk::default(),
        drive_files: drive_files::Drive::configured(&history, vault.as_ref(), port)?,
        github_project: github_project::Project::configured(&history, vault.as_ref())?,
        slack: slack_events::Signing::configured(&history, vault.as_ref())?,
        history,
        fleet_policy,
        parks: parks::Service::default(),
        approvals: approvals::Desk::default(),
        drafts: live_reply::Drafts::default(),
        vault,
        browser_boxes: Default::default(),
        port,
        token,
    };
    if let Err(error) = approvals::listen(workspace.clone()) {
        eprintln!(
            "SwarmHub browser approvals unavailable; the provider can still prompt in its terminal: {error}"
        );
    }
    if vault::listen(workspace.clone()).is_err() {
        eprintln!("SwarmHub agent access to the Vault is unavailable.");
    }
    // Before any new work. It runs on its own thread and keeps what a live session has saved meanwhile.
    codex_agent::recover_sessions(workspace.history.file());
    let writer_epoch = dispatch::start_reconciling(workspace.history.clone())?;
    let holder_backend = sessions::holder_for(&workspace.history);
    holder_backend.set_writer_epoch(writer_epoch.max(1) as u64);
    // Drain any Claude Code replies spooled during a prior SQLite stall before reconciling outbox state.
    {
        let history = workspace.history.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || {
            agent::claude_spool::drain(&history);
        })
        .await
        {
            eprintln!("Startup Claude reply spool drain task failed: {err}");
        }
    }
    // Before the first request: afterwards a row in `typing` may be a delivery of this run.
    bots::desk::recover_outbox(&workspace.history);
    let holder = await_holder(recover_holder(&workspace), HOLDER_WAIT).await;
    if let Err(error) = live_reply::listen(workspace.clone()) {
        eprintln!(
            "SwarmHub live reply previews unavailable; final replies can still be saved: {error}"
        );
    }
    if let Err(error) = drive_access::listen(workspace.clone()) {
        eprintln!("SwarmHub agent access to Drive is unavailable: {error}");
    }
    if let Err(error) = github_project::access::listen(workspace.clone()) {
        eprintln!("SwarmHub agent access to GitHub is unavailable: {error}");
    }
    // Before the first request too: it holds back every browser start until its leftovers are gone. Docker is only
    // asked by the tasks it starts.
    browser_box::start_serving(workspace.clone());
    service::keep_core_running();
    workspace.history.watch_changes();
    start_workers(&workspace);
    let background = workspace.clone();
    let app = workspace_router(workspace);
    println!("SwarmHub · http://127.0.0.1:{port}");
    eprintln!("SwarmHub startup: serving after {} ms", began.elapsed().as_millis());
    update::started();
    start_slow_workers(&background, holder);
    axum::serve(listener, app).await?;
    Ok(())
}

/// How long the start waits for the session holder. A slower one is waited for in the background; until it answers, its
/// sessions are found in the journal.
const HOLDER_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// How much longer the reconciling of session metrics waits for it.
const HOLDER_BACKGROUND_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Reads the sessions that outlived the last run, once. The task goes on when nobody waits for it any more, so the
/// holder is never left in the middle of an answer or asked a second time.
fn recover_holder(w: &Workspace) -> tokio::task::JoinHandle<()> {
    let holder = sessions::holder_for(&w.history);
    tokio::spawn(async move {
        if let Err(error) = holder.recover_startup().await {
            eprintln!("SwarmHub session holder startup recovery warning: {error:?}");
        }
    })
}

/// Waits for `recovery` and gives it back when it is not over within `wait`.
async fn await_holder(
    mut recovery: tokio::task::JoinHandle<()>,
    wait: std::time::Duration,
) -> Option<tokio::task::JoinHandle<()>> {
    let answered = tokio::time::timeout(wait, &mut recovery).await;
    match answered {
        Ok(Ok(())) => None,
        Ok(Err(error)) => {
            eprintln!("SwarmHub session holder startup recovery failed: {error}");
            None
        }
        Err(_) => {
            eprintln!("SwarmHub session holder did not answer within {} s.", wait.as_secs());
            Some(recovery)
        }
    }
}

/// The server's own work, apart from answering requests. Each of these only starts tasks and returns without waiting
/// for the journal, so they run before the server says that it started: a panic here fails the start.
fn start_workers(w: &Workspace) {
    // Waiting messages go first.
    bots::start_serving(w.clone());
    helpers::start_serving(w.clone());
    routine_routes::start(w.clone());
    results::start(w.history.clone());
    page_share::start_cleanup(w.history.clone());
    antigravity_agent::start_step_polling(w.clone());
    antigravity_agent::start_quota_probe(w.clone());
    codex_agent::start_quota_probe(w.clone());
    tokio::spawn(ci_push::deliver(w.history.clone()));
    tokio::spawn(alerts::deliver(w.history.clone()));
    episodic_memory::start_serving(w.history.clone());
    triggers::start_serving(w.clone());
    gmail_integration::start_polling(w.clone());
    warm::start_sweeping(w.clone());
    bots::live_watchdog::start_serving(w.history.clone());
}

/// The work whose start reads or writes the journal, or waits for the session holder. On a loaded computer that can
/// take longer than an update may take to start (`update::TRIAL_SECONDS`), so nothing waits for it, and each part
/// starts on its own: a slow or failed one does not hold up the others.
fn start_slow_workers(w: &Workspace, holder: Option<tokio::task::JoinHandle<()>>) {
    let metrics = w.clone();
    tokio::spawn(async move {
        if let Some(holder) = holder {
            await_holder(holder, HOLDER_BACKGROUND_WAIT).await;
        }
        session_metrics::reconcile_startup(&metrics).await;
    });
    start_slow("turn steps", w, turn_steps::start);
    start_slow("WhatsApp", w, |w| {
        whatsapp_bridge::manager_for(&w.history).start_enabled_accounts();
    });
    start_slow("Telegram", w, |w| {
        telegram_runtime::manager_for(&w.history).start_enabled_accounts(w.vault.clone());
    });
    start_slow("LINE", w, |w| {
        line_runtime::manager_for(&w.history).start_enabled_accounts(w.vault.clone());
    });
    start_slow("WeChat", w, |w| {
        wechat_runtime::manager_for(&w.history).start_enabled_accounts(w.vault.clone());
    });
    start_slow("Messenger", w, |w| {
        messenger_runtime::manager_for(&w.history).start_enabled_accounts(w.vault.clone());
    });
}

/// Runs `start` where it may block, and says which part is missing when it panics.
fn start_slow(name: &'static str, w: &Workspace, start: impl FnOnce(Workspace) + Send + 'static) {
    let w = w.clone();
    tokio::spawn(async move {
        if let Err(error) = tokio::task::spawn_blocking(move || start(w)).await {
            eprintln!("SwarmHub ERROR: {name} did not start and stays off until the next restart: {error}");
        }
    });
}

fn workspace_router(workspace: Workspace) -> Router {
    Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("../web/index.html")) }),
        )
        .route(
            "/workspace.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/workspace.css"),
                )
            }),
        )
        .route(
            "/workspace.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/workspace.js"),
                )
            }),
        )
        .route(
            "/groups.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/groups.js"),
                )
            }),
        )
        .route(
            "/runtime-setup.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/runtime-setup.js"),
                )
            }),
        )
        .route(
            "/voice-memos.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/voice-memos.js"),
                )
            }),
        )
        .route(
            "/dictation.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/dictation.js"),
                )
            }),
        )
        .merge(group_routes::routes())
        .merge(group_handoffs::routes())
        .merge(helpers::routes())
        .merge(bots::routes())
        .merge(quick_ack::routes())
        .merge(triggers::routes())
        .merge(person_profile::routes())
        .merge(jobs::routes())
        .merge(machines::routes())
        .merge(projects::routes())
        .merge(events::routes())
        .merge(reactions::routes())
        .merge(grok_import::routes())
        .merge(routine_routes::routes())
        .merge(routine_proposals::routes())
        .merge(memory_proposals::routes())
        .merge(email_drafts::routes())
        .merge(session_metrics::routes())
        .merge(bots::live_watchdog::routes())
        .merge(runtimes::model_discovery::routes())
        .merge(ai_accounts::routes())
        .merge(runtime_account::routes().merge(ai_sign_in::routes()))
        .merge(opencode_agent::models::routes())
        .merge(slack_events::routes())
        .merge(terminal::routes())
        .merge(desktop::routes())
        .merge(browser_box::routes())
        .merge(approvals::routes())
        .merge(bots::dialogs::routes())
        .merge(parks::routes())
        .merge(job_reviews::routes())
        .merge(outbound::routes())
        .merge(attention::routes())
        .merge(ci_push::routes())
        .merge(alerts::routes())
        .merge(linked_files::routes())
        .merge(service::routes())
        .merge(activity::routes())
        .merge(skills::routes())
        .merge(skillshare::routes())
        .merge(skill_proposals::routes())
        .merge(profiles::routes())
        .merge(pwa::routes())
        .merge(appearance::routes())
        .merge(app_layout::routes())
        .merge(portable_profiles::routes())
        .merge(drive_access::routes())
        .merge(roster_sections::routes())
        .merge(pages::routes())
        .merge(project_notes::routes())
        .merge(meetings::routes())
        .merge(voice::routes())
        .merge(page_share::routes())
        .merge(pdf_assets::routes())
        .merge(search::routes())
        .merge(live_reply::routes())
        .merge(transcripts::routes())
        .merge(update::routes())
        .merge(task_files::routes())
        .merge(webdav::routes())
        .merge(drive_files::routes())
        .merge(drive_oauth::routes())
        .merge(gcal_oauth::routes())
        .merge(gcal_integration::routes())
        .merge(gdrive_integration::routes())
        .merge(gdrive_oauth::routes())
        .merge(gmail_oauth::routes())
        .merge(gmail_integration::routes())
        .route(gmail_oauth::CALLBACK_PATH, get(google_oauth_callback))
        .merge(google_oauth_handover::routes())
        .merge(github_integration::routes())
        .merge(github_project::routes())
        .merge(vault::routes())
        .merge(whatsapp_integration::routes())
        .merge(telegram_integration::routes())
        .merge(line_integration::routes())
        .merge(wechat_integration::routes())
        .merge(messenger_integration::routes())
        .route("/api/workspace", get(workspace_state))
        .route("/api/remote-hosts", post(add_remote_host))
        .route("/api/health", get(|| async { StatusCode::OK }))
        .route("/api/server-load", get(server_load))
        .route("/api/agents/{id}/{created}/geometry", get(terminal_geometry))
        .route("/api/agents", post(launch))
        .route(
            "/api/agents/with-files",
            post(launch_with_files).layer(DefaultBodyLimit::max(task_files::UPLOAD_LIMIT)),
        )
        .route("/api/agents/{id}/{created}/output", get(output))
        .route("/api/agents/{id}/{created}/steer", post(steer))
        .route("/api/agents/{id}/{created}/steer/with-files", post(steer_files).layer(DefaultBodyLimit::max(task_files::UPLOAD_LIMIT)))
        .merge(bot_messages::routes())
        .route("/api/agents/{id}/{created}/messages", post(send))
        .route("/api/agents/{id}/{created}/message", post(send))
        .route(
            "/api/agents/{id}/{created}/message/with-files",
            post(send_with_files).layer(DefaultBodyLimit::max(task_files::UPLOAD_LIMIT)),
        )
        .route(
            "/api/agents/{id}/{created}/messages/with-files",
            post(send_with_files).layer(DefaultBodyLimit::max(task_files::UPLOAD_LIMIT)),
        )
        .route(
            "/api/agents/{id}/{created}/attachments",
            post(attach_file).layer(DefaultBodyLimit::max(core::MAX_FILE)),
        )
        .route("/api/agents/{id}/{created}/snapshots", post(save_snapshot))
        .route("/api/history/{core}/{id}/{created}", get(conversation))
        .route(
            "/api/history/{core}/{id}/{created}/threads/{root}",
            get(direct_thread),
        )
        .route(
            "/direct-threads.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/direct-threads.js"),
                )
            }),
        )
        .route(
            "/reply-markup.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/reply-markup.js"),
                )
            }),
        )
        .route("/api/library", get(library))
        .route("/api/library/agent", get(agent_library))
        .route("/api/library/pins/{kind}/{id}", post(set_library_pin))
        .route("/api/library/conversations", get(saved_conversations))
        .route("/api/library/files", get(files))
        .route("/api/library/files/{id}", get(file_info))
        .route("/api/library/files/{id}/image", get(file_image))
        .route("/api/library/files/{id}/download", get(download_file))
        .route("/api/library/{id}", get(snapshot))
        .route("/api/agents/{id}/{created}/interrupt", post(interrupt))
        .route("/api/agents/{id}/{created}/end", post(end))
        .route("/api/agents/{id}/{created}/end-if-idle", post(end_if_idle))
        .route_layer(middleware::from_fn_with_state(
            workspace.clone(),
            bots::live_watchdog::track_api_latency,
        ))
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(middleware::from_fn(compress_json_response))
        .layer(middleware::from_fn_with_state(
            workspace.clone(),
            local_browser,
        ))
        .with_state(workspace)
}

const GZIP_MIN_BYTES: usize = 1024;
const GZIP_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

fn accepts_gzip(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|token| {
            let mut parts = token.split(';').map(str::trim);
            let Some(encoding) = parts.next() else {
                return false;
            };
            if !encoding.eq_ignore_ascii_case("gzip") {
                return false;
            }
            !parts.any(|param| {
                param
                    .strip_prefix("q=")
                    .or_else(|| param.strip_prefix("Q="))
                    .and_then(|q| q.trim().parse::<f32>().ok())
                    .is_some_and(|q| q <= 0.0)
            })
        })
}

fn is_compressible_content_type(headers: &axum::http::HeaderMap) -> bool {
    let Some(ct) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let mime = ct.split(';').next().unwrap_or("").trim();
    if mime.eq_ignore_ascii_case("text/event-stream") {
        return false;
    }
    mime.eq_ignore_ascii_case("application/json")
        || mime.eq_ignore_ascii_case("text/plain")
        || mime.eq_ignore_ascii_case("text/css")
        || mime.eq_ignore_ascii_case("text/javascript")
        || mime.eq_ignore_ascii_case("application/javascript")
        || mime.eq_ignore_ascii_case("text/html")
}

/// Gzip-compresses large JSON/text responses when the client sends `Accept-Encoding: gzip`.
/// Never buffers or compresses `text/event-stream` (SSE) or already-encoded responses.
async fn compress_json_response(request: Request, next: Next) -> Response {
    let is_head = request.method() == axum::http::Method::HEAD;
    let client_accepts_gzip = !is_head && accepts_gzip(request.headers());
    let response = next.run(request).await;
    if !client_accepts_gzip
        || response.headers().contains_key(header::CONTENT_ENCODING)
        || !is_compressible_content_type(response.headers())
    {
        return response;
    }
    if let Some(len) = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && (len < GZIP_MIN_BYTES || len > GZIP_MAX_BODY_BYTES)
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, GZIP_MAX_BODY_BYTES).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if bytes.len() < GZIP_MIN_BYTES {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    if std::io::Write::write_all(&mut encoder, &bytes).is_err() {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    }
    let Ok(compressed) = encoder.finish() else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    if compressed.len() >= bytes.len() {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    }
    parts.headers.insert(
        header::CONTENT_ENCODING,
        axum::http::HeaderValue::from_static("gzip"),
    );
    parts.headers.insert(
        header::CONTENT_LENGTH,
        axum::http::HeaderValue::from(compressed.len()),
    );
    let has_vary_ae = parts
        .headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("accept-encoding"))
        });
    if !has_vary_ae {
        parts.headers.append(
            header::VARY,
            axum::http::HeaderValue::from_static("accept-encoding"),
        );
    }
    Response::from_parts(parts, axum::body::Body::from(compressed))
}

#[derive(Deserialize)]
struct GoogleOAuthCallbackQuery {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug)]
pub(crate) enum PendingTake<T> {
    Taken(T),
    Rejected,
    NotFound,
}

/// Shared Google Cloud Console OAuth callback (`/api/integrations/google/oauth/callback`).
/// Dispatches to Gmail, Google Drive, or Google Calendar based on which integration owns the PKCE
/// `state` token, so the operator only registers a single Redirect URI in their Google Cloud Console app.
async fn google_oauth_callback(
    State(w): State<Workspace>,
    headers: HeaderMap,
    Query(query): Query<GoogleOAuthCallbackQuery>,
) -> Response {
    if let Some(state) = query.state.as_deref().filter(|s| !s.is_empty()) {
        match gmail_oauth::take_pending_if(w.history.file(), state, |pending| {
            callback_host_matches_redirect(&headers, w.port, &pending.redirect_uri)
        }) {
            Ok(PendingTake::Taken(pending)) => {
                return gmail_oauth::finish_oauth_callback(
                    w,
                    pending,
                    query.code.as_deref(),
                    query.error.as_deref(),
                )
                .await;
            }
            Ok(PendingTake::Rejected) => return StatusCode::FORBIDDEN.into_response(),
            Ok(PendingTake::NotFound) | Err(_) => {}
        }
        match gdrive_oauth::take_pending_if(state, |flow| {
            callback_host_matches_redirect(&headers, w.port, &flow.redirect_uri)
        }) {
            Ok(PendingTake::Taken(flow)) => {
                return gdrive_oauth::finish_oauth_callback(
                    w,
                    flow,
                    query.code.as_deref(),
                    query.error.as_deref(),
                )
                .await;
            }
            Ok(PendingTake::Rejected) => return StatusCode::FORBIDDEN.into_response(),
            Ok(PendingTake::NotFound) | Err(_) => {}
        }
        match gcal_oauth::take_pending_if(state, |attempt| {
            callback_host_matches_redirect(&headers, w.port, &attempt.redirect_uri)
        }) {
            Ok(PendingTake::Taken(attempt)) => {
                return gcal_oauth::finish_oauth_callback(
                    w,
                    attempt,
                    query.code.as_deref(),
                    query.error.as_deref(),
                )
                .await;
            }
            Ok(PendingTake::Rejected) => return StatusCode::FORBIDDEN.into_response(),
            Ok(PendingTake::NotFound) | Err(_) => {}
        }
    }
    integration_page::incomplete(
        integration_page::Service::Google,
        "Google sign-in incomplete",
        "This sign-in link has expired, was cancelled, or was already used.",
        "Close this tab, return to Integrations in SwarmHub and try again.",
    )
}

async fn local_browser(State(state): State<Workspace>, request: Request, next: Next) -> Response {
    let line_webhook = request.method() == axum::http::Method::POST
        && line_integration::is_webhook_path(request.uri().path())
        && !request.headers().contains_key(header::ORIGIN);
    let wechat_webhook = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::POST
    ) && wechat_integration::is_webhook_path(request.uri().path())
        && !request.headers().contains_key(header::ORIGIN);
    let local_hook = (request.uri().path().starts_with("/hooks/routines/")
        || request.uri().path().starts_with("/hooks/triggers/")
        || request.uri().path() == "/hooks/slack"
        || line_webhook
        || wechat_webhook)
        && !request.headers().contains_key(header::ORIGIN);
    let oauth_callback = request.method() == axum::http::Method::GET
        && is_oauth_callback_path(request.uri().path());
    let oauth_browser_page = oauth_callback
        || (request.method() == axum::http::Method::GET
            && is_oauth_result_path(request.uri().path()));
    if oauth_browser_page && request.headers().contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let api = request.uri().path().starts_with("/api/")
        && !oauth_callback
        && !line_webhook
        && !wechat_webhook;
    let authorized = api && request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| token_matches(value, &state.token));
    let remote_hosts = effective_remote_hosts(&state.history);
    // The Chrome extension's socket: no token (it authenticates by its first message), only from the pinned
    // extension Origin on an allowed Host. Nothing else on that path passes.
    let extension = request.uri().path() == browser_box::chrome::SOCKET_PATH
        && chrome_extension_socket(
            request.method(),
            request.uri().path(),
            request.headers(),
            state.port,
            &remote_hosts,
        );
    if request.uri().path() == browser_box::chrome::SOCKET_PATH && !extension {
        return StatusCode::FORBIDDEN.into_response();
    }
    // A webhook trigger opened to the remote address (`triggers::remote`). Its handler checks the signature.
    let remote_trigger = request.method() == axum::http::Method::POST
        && remote_client(request.headers(), &remote_hosts)
        && triggers::remote::accepts(&state.history, request.uri().path());
    let forwarded = remote_trigger
        || (authorized && ssh_forward(request.headers(), state.port))
        || (authorized
            && !request.headers().contains_key(header::ORIGIN)
            && remote_client(request.headers(), &remote_hosts))
        || (request.method() == axum::http::Method::GET
            && terminal::forwarded_resource(request.uri().path(), request.headers(), &remote_hosts))
        || (line_webhook
            && remote_client(request.headers(), &remote_hosts))
        || (wechat_webhook
            && remote_client(request.headers(), &remote_hosts))
        || (oauth_browser_page
            && forwarded_oauth_callback(
                request.method(),
                request.uri().path(),
                request.headers(),
                &remote_hosts,
            ));
    if !extension
        && !forwarded
        && (!local_host(request.headers(), state.port)
            || (matches!(*request.method(), axum::http::Method::POST | axum::http::Method::PUT | axum::http::Method::DELETE | axum::http::Method::PATCH)
                && !local_hook
                && !same_origin(request.headers(), state.port)))
    {
        if !local_host(request.headers(), state.port) {
            triggers::remote::refused(&state.history, request.uri().path(), history::now());
        }
        return StatusCode::FORBIDDEN.into_response();
    }
    if api && !authorized && !extension {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"Enter the workspace access token to connect."})),
        )
            .into_response();
    }
    if !extension {
        update::seen(request.headers());
    }
    if authorized {
        state.history.bots_cache().presence().seen(request.headers(), history::now());
    }
    let pdf_worker = request.uri().path() == "/vendor/pdfjs/pdf.worker.min.mjs";
    let page_viewer = request.uri().path() == "/view/page";
    let default_policy = if !page_viewer && !pdf_worker {
        Some(default_csp(state.port, request.headers(), &remote_hosts))
    } else {
        None
    };
    let trigger_path = remote_trigger.then(|| request.uri().path().to_owned());
    let mut response = next.run(request).await;
    if let Some(path) = trigger_path
        && response.status() == StatusCode::UNAUTHORIZED
    {
        triggers::remote::refused(&state.history, &path, history::now());
    }
    let headers = response.headers_mut();
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    }
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    let policy = if page_viewer {
        "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'".into()
    } else if pdf_worker {
        // Image decoding in the PDF parser worker may compile WebAssembly.
        "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'".into()
    } else {
        default_policy.unwrap_or_default()
    };
    headers.insert(header::CONTENT_SECURITY_POLICY, policy.parse().unwrap());
    response
}

pub(crate) fn default_csp(port: u16, headers: &HeaderMap, remote_hosts: &[String]) -> String {
    let remote_wss = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|host| remote_hosts.iter().any(|allowed| allowed.eq_ignore_ascii_case(host)))
        .map(|host| format!(" wss://{host}"))
        .unwrap_or_default();
    format!(
        "default-src 'none'; script-src 'self'; worker-src 'self'; manifest-src 'self'; style-src 'self' 'unsafe-inline'; img-src blob: 'self'; media-src blob:; font-src data:; connect-src 'self' ws://127.0.0.1:{port} ws://localhost:{port}{remote_wss}; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    )
}

/// The workspace access token's variable, the app's credential. This server keeps it, and so does its own re-exec
/// (an update or a rollback starts the same server again, `update::reexec`); every other child it starts, and every
/// agent a wrapper execs, is spawned without it (`no_token`).
pub(crate) const TOKEN_ENV: &str = "SWARMHUB_ACCESS_TOKEN";

/// A child that is not this server itself: it does not inherit the workspace access token.
pub(crate) fn no_token(command: &mut std::process::Command) -> &mut std::process::Command {
    command.env_remove(TOKEN_ENV)
}

fn token_matches(actual: &str, expected: &str) -> bool {
    actual.len() == expected.len()
        && actual
            .bytes()
            .zip(expected.bytes())
            .fold(0, |difference, (actual, expected)| {
                difference | (actual ^ expected)
            })
            == 0
}

fn local_host(headers: &HeaderMap, port: u16) -> bool {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|host| {
            host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
        })
}

fn same_origin(headers: &HeaderMap, port: u16) -> bool {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    local_host(headers, port)
        && host.is_some_and(|host| origin == Some(format!("http://{host}").as_str()))
}

const REMOTE_HOSTS_STATE_KEY: &str = "remote_hosts";
const MAX_SAVED_REMOTE_HOSTS: usize = 16;
const REMOTE_HOSTS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

static REMOTE_HOSTS_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, (std::time::Instant, Vec<String>)>>,
> = std::sync::LazyLock::new(Default::default);

fn invalidate_remote_hosts_cache(path: &std::path::Path) {
    REMOTE_HOSTS_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(path);
}

/// Addresses a native client may use to reach this API through a private network that forwards to the
/// loopback listener, such as `tailscale serve` (which keeps its own name in Host). From
/// `SWARMHUB_REMOTE_HOSTS`: comma-separated `host` or `host:port`, compared without case.
fn env_remote_hosts() -> &'static [String] {
    static HOSTS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    HOSTS.get_or_init(|| parse_remote_hosts(&std::env::var("SWARMHUB_REMOTE_HOSTS").unwrap_or_default()))
}

fn merge_remote_hosts(primary: &[String], extra: &[String]) -> Vec<String> {
    let mut merged = Vec::with_capacity(primary.len() + extra.len());
    for host in primary.iter().chain(extra.iter()) {
        if !merged.iter().any(|seen: &String| seen.eq_ignore_ascii_case(host)) {
            merged.push(host.clone());
        }
    }
    merged
}

fn saved_remote_hosts_strict(db: &rusqlite::Connection) -> rusqlite::Result<Vec<String>> {
    use rusqlite::OptionalExtension;
    let raw: Option<String> = db
        .query_row(
            "SELECT value FROM bot_state WHERE key=?1",
            [REMOTE_HOSTS_STATE_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.map(|text| parse_remote_hosts(&text)).unwrap_or_default())
}

fn saved_remote_hosts(db: &rusqlite::Connection) -> Vec<String> {
    saved_remote_hosts_strict(db).unwrap_or_default()
}

pub(crate) fn effective_remote_hosts_with_db(db: &rusqlite::Connection) -> Vec<String> {
    merge_remote_hosts(env_remote_hosts(), &saved_remote_hosts(db))
}

pub(crate) fn effective_remote_hosts(history: &History) -> Vec<String> {
    let now = std::time::Instant::now();
    if let Some(cached) = REMOTE_HOSTS_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(history.file())
        .filter(|(at, _)| now.saturating_duration_since(*at) < REMOTE_HOSTS_CACHE_TTL)
        .map(|(_, hosts)| hosts.clone())
    {
        return cached;
    }
    let hosts = match history.reader() {
        Ok(db) => effective_remote_hosts_with_db(&db),
        Err(_) => env_remote_hosts().to_vec(),
    };
    REMOTE_HOSTS_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(history.file().to_owned(), (now, hosts.clone()));
    hosts
}

fn save_remote_host(db: &rusqlite::Connection, host: &str) -> Result<Vec<String>, rusqlite::Error> {
    db.execute_batch("BEGIN IMMEDIATE")?;
    let res = (|| {
        let existing = saved_remote_hosts_strict(db)?;
        let saved = merge_remote_hosts(&existing, &[host.to_owned()]);
        if saved.len() > MAX_SAVED_REMOTE_HOSTS {
            return Err(rusqlite::Error::InvalidParameterCount(saved.len(), MAX_SAVED_REMOTE_HOSTS));
        }
        let serialized = saved.join(",");
        db.execute(
            "INSERT INTO bot_state (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            rusqlite::params![REMOTE_HOSTS_STATE_KEY, serialized],
        )?;
        Ok(merge_remote_hosts(env_remote_hosts(), &saved))
    })();
    match res {
        Ok(hosts) => {
            db.execute_batch("COMMIT")?;
            Ok(hosts)
        }
        Err(err) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(err)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddRemoteHost {
    host: String,
}

fn valid_remote_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 253 || trimmed.contains(',') {
        return None;
    }
    let (name, port) = match trimmed.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (trimmed.as_str(), None),
    };
    if let Some(p) = port {
        let num: u16 = p.parse().ok()?;
        if num == 0 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    if name.is_empty() || name == "localhost" || !name.contains('.') {
        return None;
    }
    let labels: Vec<&str> = name.split('.').collect();
    if labels.iter().any(|l| {
        l.is_empty()
            || l.len() > 63
            || l.starts_with('-')
            || l.ends_with('-')
            || !l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) {
        return None;
    }
    Some(trimmed)
}

async fn add_remote_host(
    State(w): State<Workspace>,
    Json(wanted): Json<AddRemoteHost>,
) -> Result<Response, StoreError> {
    let Some(host) = valid_remote_host(&wanted.host) else {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "Give one valid hostname or host:port."})),
        )
            .into_response());
    };
    let db = w.history.db()?;
    let hosts = save_remote_host(&db, &host)?;
    invalidate_remote_hosts_cache(w.history.file());
    Ok(Json(json!({"remote_hosts": hosts})).into_response())
}

fn parse_remote_hosts(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|host| host.trim().to_ascii_lowercase())
        .filter(|host| {
            !host.is_empty()
                && host.len() <= 253
                && host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        })
        .collect()
}

/// The SwarmHub Chrome extension opening its socket: GET on exactly that path, the pinned extension Origin,
/// and a Host that is a configured remote address (`tailscale serve`) or this loopback listener.
fn chrome_extension_socket(
    method: &axum::http::Method,
    path: &str,
    headers: &HeaderMap,
    port: u16,
    hosts: &[String],
) -> bool {
    let pinned = format!("chrome-extension://{}", browser_box::chrome::EXTENSION_ID);
    *method == axum::http::Method::GET
        && path == browser_box::chrome::SOCKET_PATH
        && headers
            .get(header::ORIGIN)
            .is_some_and(|origin| origin.as_bytes() == pinned.as_bytes())
        && (local_host(headers, port)
            || headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|host| {
                    hosts
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(host))
                }))
}

/// A native client on a configured private address. It carries the access token and no Origin: a
/// browser page on another site cannot send either, so this opens nothing to cross-site requests.
/// Only the API is reachable this way; the browser UI stays on loopback.
fn remote_client(headers: &HeaderMap, hosts: &[String]) -> bool {
    !headers.contains_key(header::ORIGIN)
        && headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|host| hosts.iter().any(|allowed| allowed.eq_ignore_ascii_case(host)))
}

#[cfg(test)]
#[test]
fn saved_remote_hosts_merge_and_persist_without_duplicates() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE bot_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .unwrap();
    assert!(saved_remote_hosts(&db).is_empty());
    let merged = merge_remote_hosts(
        &["one.ts.net:8444".to_owned()],
        &["ONE.ts.net:8444".to_owned(), "two.ts.net:8444".to_owned()],
    );
    assert_eq!(merged, ["one.ts.net:8444", "two.ts.net:8444"]);
    save_remote_host(&db, "mybox.tail123.ts.net:8444").unwrap();
    save_remote_host(&db, "mybox.tail123.ts.net:8444").unwrap();
    save_remote_host(&db, "second.tail123.ts.net:8444").unwrap();
    assert_eq!(
        saved_remote_hosts(&db),
        ["mybox.tail123.ts.net:8444", "second.tail123.ts.net:8444"]
    );
    assert_eq!(
        valid_remote_host(" MyBox.Tail123.ts.net:8444 ").as_deref(),
        Some("mybox.tail123.ts.net:8444")
    );
    assert_eq!(valid_remote_host(""), None);
    assert_eq!(valid_remote_host("a.ts.net:8444,b.ts.net:8444"), None);
    assert_eq!(valid_remote_host("bad host:8444"), None);
    assert_eq!(valid_remote_host(":8444"), None);
    assert_eq!(valid_remote_host("-bad.ts.net"), None);
}

#[cfg(test)]
#[test]
fn a_remote_client_needs_a_configured_host_and_no_origin() {
    let hosts = parse_remote_hosts(" myserver.example.ts.net:8444 ,, bad host,Other.ts.net");
    assert_eq!(hosts, ["myserver.example.ts.net:8444", "other.ts.net"]);
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, "MYSERVER.example.ts.net:8444".parse().unwrap());
    assert!(remote_client(&headers, &hosts));
    assert!(!remote_client(&headers, &[]), "nothing is reachable unless configured");
    headers.insert(header::HOST, "myserver.example.ts.net".parse().unwrap());
    assert!(!remote_client(&headers, &hosts), "the port is part of the address");
    headers.insert(header::HOST, "other.ts.net".parse().unwrap());
    assert!(remote_client(&headers, &hosts));
    headers.insert(header::ORIGIN, "https://other.ts.net".parse().unwrap());
    assert!(!remote_client(&headers, &hosts), "a browser page never passes");
}

#[cfg(test)]
#[test]
fn chrome_extension_socket_needs_the_pinned_origin_and_host() {
    use axum::http::Method;
    let path = browser_box::chrome::SOCKET_PATH;
    let hosts = parse_remote_hosts("myserver.example.ts.net");
    let pinned = format!("chrome-extension://{}", browser_box::chrome::EXTENSION_ID);
    let headers = |origin: Option<&str>, host: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, host.parse().unwrap());
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, origin.parse().unwrap());
        }
        headers
    };
    let pass = |method: &Method, path: &str, headers: &HeaderMap| {
        chrome_extension_socket(method, path, headers, 8787, &hosts)
    };
    assert!(pass(
        &Method::GET,
        path,
        &headers(Some(&pinned), "myserver.example.ts.net")
    ));
    assert!(pass(
        &Method::GET,
        path,
        &headers(Some(&pinned), "MyServer.example.ts.net")
    ));
    assert!(pass(
        &Method::GET,
        path,
        &headers(Some(&pinned), "127.0.0.1:8787")
    ));
    assert!(pass(
        &Method::GET,
        path,
        &headers(Some(&pinned), "localhost:8787")
    ));
    // A web page, another extension, no Origin at all.
    assert!(!pass(
        &Method::GET,
        path,
        &headers(Some("http://evil.test"), "myserver.example.ts.net")
    ));
    assert!(!pass(
        &Method::GET,
        path,
        &headers(
            Some("https://myserver.example.ts.net"),
            "myserver.example.ts.net"
        )
    ));
    let other = format!("chrome-extension://{}", "b".repeat(32));
    assert!(!pass(
        &Method::GET,
        path,
        &headers(Some(&other), "myserver.example.ts.net")
    ));
    assert!(!pass(
        &Method::GET,
        path,
        &headers(Some(&format!("{pinned}/")), "myserver.example.ts.net")
    ));
    assert!(!pass(
        &Method::GET,
        path,
        &headers(None, "myserver.example.ts.net")
    ));
    // A Host that is not configured, or another loopback port.
    assert!(!pass(
        &Method::GET,
        path,
        &headers(Some(&pinned), "other.ts.net")
    ));
    assert!(!pass(
        &Method::GET,
        path,
        &headers(Some(&pinned), "127.0.0.1:8788")
    ));
    assert!(!chrome_extension_socket(
        &Method::GET,
        path,
        &headers(Some(&pinned), "myserver.example.ts.net"),
        8787,
        &[]
    ));
    // Only this one route, only GET.
    assert!(!pass(
        &Method::POST,
        path,
        &headers(Some(&pinned), "myserver.example.ts.net")
    ));
    assert!(!pass(
        &Method::GET,
        "/api/browser-chrome",
        &headers(Some(&pinned), "myserver.example.ts.net")
    ));
    assert!(!pass(
        &Method::GET,
        "/api/browser-chrome/socket/",
        &headers(Some(&pinned), "myserver.example.ts.net")
    ));
    assert!(!pass(
        &Method::GET,
        "/api/browser-chrome/code",
        &headers(Some(&pinned), "myserver.example.ts.net")
    ));
}

/// A token-authenticated desktop client can reach this API through a loopback SSH listener on
/// another port. URLSession may substitute that listener’s authority in Host.
fn ssh_forward(headers: &HeaderMap, port: u16) -> bool {
    let loopback_listener = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|host| host.rsplit_once(':'))
        .is_some_and(|(host, port)| {
            matches!(host, "127.0.0.1" | "localhost") && port.parse::<u16>().is_ok_and(|p| p > 0)
        });
    loopback_listener
        && headers.get("x-swarmhub-ssh-forward").is_some_and(|value| value == "1")
        && headers.get(header::ORIGIN).is_some_and(|origin| {
            origin == format!("http://127.0.0.1:{port}").as_str()
        })
}

#[cfg(test)]
#[test]
fn ssh_forward_requires_a_loopback_listener_and_the_bridge_origin() {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, "127.0.0.1:49152".parse().unwrap());
    headers.insert(header::ORIGIN, "http://127.0.0.1:8787".parse().unwrap());
    assert!(!ssh_forward(&headers, 8787));
    headers.insert("x-swarmhub-ssh-forward", "1".parse().unwrap());
    assert!(ssh_forward(&headers, 8787));
    assert!(!ssh_forward(&headers, 8788));
    headers.insert(header::HOST, "external.test:49152".parse().unwrap());
    assert!(!ssh_forward(&headers, 8787));
}

fn is_oauth_callback_path(path: &str) -> bool {
    matches!(
        path,
        gmail_oauth::CALLBACK_PATH
            | gmail_oauth::LEGACY_CALLBACK_PATH
            | gdrive_oauth::LEGACY_CALLBACK_PATH
            | gcal_oauth::LEGACY_CALLBACK_PATH
    )
}

fn is_oauth_result_path(path: &str) -> bool {
    matches!(path, gmail_oauth::CONNECTED_PATH | gmail_oauth::INCOMPLETE_PATH)
}

fn single_host_header(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::HOST).iter();
    let host = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    Some(host)
}

fn parse_canonical_port(port: &str) -> Option<u16> {
    let parsed = port.parse::<u16>().ok()?;
    if parsed == 0 || parsed.to_string() != port {
        return None;
    }
    Some(parsed)
}

fn parse_loopback_host_port(host: &str) -> Option<u16> {
    let (name, port) = host.rsplit_once(':')?;
    let loopback = matches!(name, "127.0.0.1" | "[::1]") || name.eq_ignore_ascii_case("localhost");
    if !loopback {
        return None;
    }
    parse_canonical_port(port)
}

fn parse_host_header(host: &str) -> Option<(&str, Option<u16>)> {
    if host.is_empty() || host.len() > 259 {
        return None;
    }
    if let Some(rest) = host.strip_prefix('[') {
        let close = rest.find(']')?;
        let inner = &rest[..close];
        if inner.is_empty() || inner.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        let name = &host[..=close + 1];
        let after = &rest[close + 1..];
        let port = if after.is_empty() {
            None
        } else {
            let port_str = after.strip_prefix(':')?;
            Some(parse_canonical_port(port_str)?)
        };
        return Some((name, port));
    }
    let (name, port) = match host.split_once(':') {
        Some((name, port_str)) => (name, Some(parse_canonical_port(port_str)?)),
        None => (host, None),
    };
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return None;
    }
    Some((name, port))
}

fn default_scheme_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

fn host_names_match(req_host: &str, redirect_host: &str) -> bool {
    if let (Some(req_ip), Some(redir_ip)) = (
        req_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.parse::<std::net::Ipv6Addr>().ok()),
        redirect_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.parse::<std::net::Ipv6Addr>().ok()),
    ) {
        return req_ip == redir_ip;
    }
    req_host.eq_ignore_ascii_case(redirect_host)
}

/// A browser completing Google OAuth through an SSH loopback tunnel (e.g. `127.0.0.1:49152 -> :8787`)
/// or a configured remote host (e.g. `tailscale serve` or reverse proxy) sends a top-level GET with
/// that authority in `Host` and no `Origin`, `Authorization`, or `X-SwarmHub-SSH-Forward` header.
/// Only the exact OAuth callback and Gmail result paths pass, with a single canonical loopback
/// `Host` (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`, `port > 0`) or a configured
/// remote host, and no `Origin` header (blocking cross-origin XHR/fetch and DNS rebinding).
fn forwarded_oauth_callback(
    method: &axum::http::Method,
    path: &str,
    headers: &HeaderMap,
    remote_hosts: &[String],
) -> bool {
    *method == axum::http::Method::GET
        && (is_oauth_callback_path(path) || is_oauth_result_path(path))
        && !headers.contains_key(header::ORIGIN)
        && single_host_header(headers).is_some_and(|host| {
            parse_loopback_host_port(host).is_some()
                || remote_hosts
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(host))
        })
}

/// Verify that an OAuth callback's `Host` header is authorized for the pending flow's bound
/// `redirect_uri`:
/// - Direct loopback requests to this listener (`local_host`) always pass.
/// - Forwarded loopback requests (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`) must
///   match a loopback `redirect_uri` on that exact port.
/// - Non-loopback requests (e.g. a configured `remote_client` / Tailscale / reverse-proxy `Host`)
///   must match the parsed `redirect_uri` hostname (case-insensitively) and port (explicit or
///   scheme default).
pub(crate) fn callback_host_matches_redirect(
    headers: &HeaderMap,
    server_port: u16,
    redirect_uri: &str,
) -> bool {
    if server_port == 0 {
        return true;
    }
    let Some(raw_host) = single_host_header(headers) else {
        return false;
    };
    if local_host(headers, server_port) {
        return true;
    }
    let Ok(parsed) = reqwest::Url::parse(redirect_uri) else {
        return false;
    };
    let Some(scheme_default_port) = default_scheme_port(parsed.scheme()) else {
        return false;
    };
    let Some(redirect_host) = parsed.host_str() else {
        return false;
    };
    let Some(redirect_port) = parsed.port_or_known_default() else {
        return false;
    };
    if let Some(host_port) = parse_loopback_host_port(raw_host) {
        let loopback_redirect = matches!(redirect_host, "127.0.0.1" | "[::1]")
            || redirect_host.eq_ignore_ascii_case("localhost");
        return loopback_redirect && redirect_port == host_port;
    }
    let Some((req_host, req_port)) = parse_host_header(raw_host) else {
        return false;
    };
    let effective_port = req_port.unwrap_or(scheme_default_port);
    host_names_match(req_host, redirect_host) && effective_port == redirect_port
}

#[cfg(test)]
#[test]
fn forwarded_oauth_callback_accepts_only_loopback_get_without_origin() {
    use axum::http::Method;

    let make_headers = |host: Option<&str>, origin: Option<&str>| {
        let mut h = HeaderMap::new();
        if let Some(host) = host {
            h.insert(header::HOST, host.parse().unwrap());
        }
        if let Some(origin) = origin {
            h.insert(header::ORIGIN, origin.parse().unwrap());
        }
        h
    };

    for path in [
        gmail_oauth::CALLBACK_PATH,
        gmail_oauth::LEGACY_CALLBACK_PATH,
        gdrive_oauth::LEGACY_CALLBACK_PATH,
        gcal_oauth::LEGACY_CALLBACK_PATH,
        gmail_oauth::CONNECTED_PATH,
        gmail_oauth::INCOMPLETE_PATH,
    ] {
        for host in ["127.0.0.1:49152", "localhost:49152", "LOCALHOST:49152", "[::1]:49152"] {
            assert!(
                forwarded_oauth_callback(&Method::GET, path, &make_headers(Some(host), None), &[]),
                "expected pass for {path} with Host: {host}"
            );
        }
        assert!(
            !forwarded_oauth_callback(
                &Method::GET,
                path,
                &make_headers(Some("127.0.0.1:49152"), Some("https://evil.test")),
                &[]
            ),
            "Origin must be rejected for {path}"
        );
        assert!(
            !forwarded_oauth_callback(
                &Method::POST,
                path,
                &make_headers(Some("127.0.0.1:49152"), None),
                &[]
            ),
            "POST must be rejected for {path}"
        );
    }

    // Configured remote hosts (Tailscale / reverse proxy) pass on OAuth GET routes without Origin.
    let remote_hosts = parse_remote_hosts("mybox.tail123.ts.net:8444,proxy.example.com");
    for path in [
        gmail_oauth::CALLBACK_PATH,
        gmail_oauth::LEGACY_CALLBACK_PATH,
        gdrive_oauth::LEGACY_CALLBACK_PATH,
        gcal_oauth::LEGACY_CALLBACK_PATH,
        gmail_oauth::CONNECTED_PATH,
        gmail_oauth::INCOMPLETE_PATH,
    ] {
        for host in ["MYBOX.tail123.ts.net:8444", "proxy.example.com"] {
            assert!(
                forwarded_oauth_callback(
                    &Method::GET,
                    path,
                    &make_headers(Some(host), None),
                    &remote_hosts
                ),
                "expected configured remote host pass for {path} with Host: {host}"
            );
        }
        assert!(
            !forwarded_oauth_callback(
                &Method::GET,
                path,
                &make_headers(Some("mybox.tail123.ts.net:8444"), Some("https://evil.test")),
                &remote_hosts
            ),
            "Origin must be rejected on configured remote host for {path}"
        );
        assert!(
            !forwarded_oauth_callback(
                &Method::POST,
                path,
                &make_headers(Some("mybox.tail123.ts.net:8444"), None),
                &remote_hosts
            ),
            "POST must be rejected on configured remote host for {path}"
        );
    }

    for bad_host in [
        "evil.test:49152",
        "127.0.0.1.evil.test:49152",
        "localhost.evil.test:49152",
        "127.0.0.2:49152",
        "0.0.0.0:49152",
        "127.0.0.1:0",
        "localhost:0",
        "[::1]:0",
        "127.0.0.1:+49152",
        "127.0.0.1:049152",
        "127.0.0.1",
        "localhost",
        "[::1]",
        "::1:49152",
    ] {
        assert!(
            !forwarded_oauth_callback(
                &Method::GET,
                gmail_oauth::CALLBACK_PATH,
                &make_headers(Some(bad_host), None),
                &remote_hosts
            ),
            "Host {bad_host} must be rejected"
        );
    }

    // Missing or duplicate Host headers must be rejected.
    assert!(!forwarded_oauth_callback(
        &Method::GET,
        gmail_oauth::CALLBACK_PATH,
        &make_headers(None, None),
        &remote_hosts
    ));
    let mut dup_host = make_headers(Some("127.0.0.1:49152"), None);
    dup_host.append(header::HOST, "evil.test:49152".parse().unwrap());
    assert!(!forwarded_oauth_callback(
        &Method::GET,
        gmail_oauth::CALLBACK_PATH,
        &dup_host,
        &remote_hosts
    ));
    let mut dup_remote = make_headers(Some("mybox.tail123.ts.net:8444"), None);
    dup_remote.append(header::HOST, "evil.test:8444".parse().unwrap());
    assert!(!forwarded_oauth_callback(
        &Method::GET,
        gmail_oauth::CALLBACK_PATH,
        &dup_remote,
        &remote_hosts
    ));

    // Non-callback routes must never pass via forwarded_oauth_callback.
    for other_path in [
        "/api/health",
        "/api/workspace",
        "/api/integrations/gmail/oauth/start",
        "/api/integrations/google/oauth/callback/extra",
        "/",
    ] {
        assert!(
            !forwarded_oauth_callback(
                &Method::GET,
                other_path,
                &make_headers(Some("127.0.0.1:49152"), None),
                &remote_hosts
            ),
            "non-callback path {other_path} must be rejected"
        );
        assert!(
            !forwarded_oauth_callback(
                &Method::GET,
                other_path,
                &make_headers(Some("mybox.tail123.ts.net:8444"), None),
                &remote_hosts
            ),
            "non-callback path {other_path} must be rejected on remote host"
        );
    }

    // Redirect URI port binding check for forwarded loopback callbacks.
    assert!(callback_host_matches_redirect(
        &make_headers(Some("127.0.0.1:49152"), None),
        8787,
        "http://127.0.0.1:49152/api/integrations/google/oauth/callback"
    ));
    assert!(callback_host_matches_redirect(
        &make_headers(Some("localhost:49152"), None),
        8787,
        "http://127.0.0.1:49152/api/integrations/google/oauth/callback"
    ));
    assert!(callback_host_matches_redirect(
        &make_headers(Some("[::1]:49152"), None),
        8787,
        "http://127.0.0.1:49152/api/integrations/google/oauth/callback"
    ));
    assert!(!callback_host_matches_redirect(
        &make_headers(Some("127.0.0.1:49152"), None),
        8787,
        "http://127.0.0.1:8787/api/integrations/google/oauth/callback"
    ));
    assert!(!callback_host_matches_redirect(
        &make_headers(Some("127.0.0.1:49152"), None),
        8787,
        "https://proxy.example.com:49152/api/integrations/google/oauth/callback"
    ));
    assert!(callback_host_matches_redirect(
        &make_headers(Some("127.0.0.1:8787"), None),
        8787,
        "https://proxy.example.com/api/integrations/google/oauth/callback"
    ));

    // Redirect URI host + port binding check for non-loopback (remote_client / Tailscale / proxy) Hosts.
    assert!(callback_host_matches_redirect(
        &make_headers(Some("mybox.tail123.ts.net"), None),
        8787,
        "https://mybox.tail123.ts.net/api/integrations/google/oauth/callback"
    ));
    assert!(callback_host_matches_redirect(
        &make_headers(Some("MYBOX.TAIL123.TS.NET"), None),
        8787,
        "https://mybox.tail123.ts.net/api/integrations/google/oauth/callback"
    ));
    assert!(callback_host_matches_redirect(
        &make_headers(Some("mybox.tail123.ts.net:443"), None),
        8787,
        "https://mybox.tail123.ts.net/api/integrations/google/oauth/callback"
    ));
    assert!(callback_host_matches_redirect(
        &make_headers(Some("MYBOX.tail123.ts.net:8444"), None),
        8787,
        "https://mybox.tail123.ts.net:8444/api/integrations/google/oauth/callback"
    ));
    assert!(callback_host_matches_redirect(
        &make_headers(Some("proxy.example.com"), None),
        8787,
        "http://proxy.example.com/api/integrations/google/oauth/callback"
    ));
    assert!(callback_host_matches_redirect(
        &make_headers(Some("proxy.example.com:80"), None),
        8787,
        "http://proxy.example.com/api/integrations/google/oauth/callback"
    ));
    assert!(!callback_host_matches_redirect(
        &make_headers(Some("mybox.tail123.ts.net"), None),
        8787,
        "https://mybox.tail123.ts.net:8444/api/integrations/google/oauth/callback"
    ));
    assert!(!callback_host_matches_redirect(
        &make_headers(Some("mybox.tail123.ts.net:80"), None),
        8787,
        "https://mybox.tail123.ts.net/api/integrations/google/oauth/callback"
    ));
    assert!(!callback_host_matches_redirect(
        &make_headers(Some("mybox.tail123.ts.net:9999"), None),
        8787,
        "https://mybox.tail123.ts.net:8444/api/integrations/google/oauth/callback"
    ));
    assert!(!callback_host_matches_redirect(
        &make_headers(Some("other.tail123.ts.net:8444"), None),
        8787,
        "https://mybox.tail123.ts.net:8444/api/integrations/google/oauth/callback"
    ));
    assert!(!callback_host_matches_redirect(
        &make_headers(Some("mybox.tail123.ts.net:8444"), None),
        8787,
        "http://127.0.0.1:8444/api/integrations/google/oauth/callback"
    ));
    assert!(!callback_host_matches_redirect(
        &make_headers(Some("mybox.tail123.ts.net:0"), None),
        8787,
        "https://mybox.tail123.ts.net/api/integrations/google/oauth/callback"
    ));
    assert!(!callback_host_matches_redirect(
        &make_headers(Some("mybox.tail123.ts.net:08444"), None),
        8787,
        "https://mybox.tail123.ts.net:8444/api/integrations/google/oauth/callback"
    ));
    assert!(!callback_host_matches_redirect(
        &dup_remote,
        8787,
        "https://mybox.tail123.ts.net:8444/api/integrations/google/oauth/callback"
    ));
}

impl Failure {
    fn http_body(self) -> (StatusCode, serde_json::Value) {
        let (status, message) = match self {
            Self::Unreachable => (StatusCode::SERVICE_UNAVAILABLE, "Cannot reach Herdr Core. Check that it is running and that the workspace points to its socket.".into()),
            Self::Protocol => (StatusCode::BAD_GATEWAY, "Herdr Core did not return a compatible response.".into()),
            Self::Uncertain => return (StatusCode::BAD_GATEWAY, json!({
                "error":"Herdr Core did not confirm the action. Check the agent's output before trying again.",
                "outcome":"unconfirmed"
            })),
            Self::Missing => (StatusCode::NOT_FOUND, "This agent session is no longer available.".into()),
            Self::Input(message) => (StatusCode::UNPROCESSABLE_ENTITY, message.into()),
            Self::Rejected(kind, message) => {
                let status = match kind.as_str() {
                    "not_found" => StatusCode::NOT_FOUND,
                    "blocked" | "status_mismatch" | "name_taken" | "finished" | warm::NOT_READY => StatusCode::CONFLICT,
                    "invalid_params" | "invalid_template" => StatusCode::UNPROCESSABLE_ENTITY,
                    launch_capacity::REFUSAL => StatusCode::TOO_MANY_REQUESTS,
                    _ => StatusCode::BAD_GATEWAY,
                };
                // Give clients the kind for temporary refusals that can be retried.
                if matches!(kind.as_str(), warm::NOT_READY | launch_capacity::REFUSAL) {
                    return (status, json!({ "error":message, "kind":kind }));
                }
                (status, message)
            }
        };
        (status, json!({ "error":message }))
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, body) = self.http_body();
        (status, Json(body)).into_response()
    }
}

const HISTORY_ERROR: &str = "The workspace could not access its saved history. Check the workspace server.";

impl IntoResponse for StoreError {
    fn into_response(self) -> Response {
        (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({
            "error":HISTORY_ERROR
        }))).into_response()
    }
}

#[derive(Debug)]
enum ApiError {
    Recorded(Box<ApiError>, i64),
    Core(Failure),
    Storage(StoreError),
    Journal(history_http::Error),
    NotFound,
    Conflict(&'static str),
    PayloadTooLarge(&'static str),
    ConnectedFiles(&'static str),
    TooMany(&'static str),
}

impl From<Failure> for ApiError {
    fn from(value: Failure) -> Self {
        Self::Core(value)
    }
}

impl From<StoreError> for ApiError {
    fn from(value: StoreError) -> Self {
        Self::Storage(value)
    }
}

impl ApiError {
    fn recorded(self, id: i64) -> Self {
        Self::Recorded(Box::new(self), id)
    }

    /// Only message/launch routes expose delivery semantics. Keep the existing
    /// status and human-readable error (including legacy not_ready.kind).
    fn task_response(self) -> Response {
        let (error, record) = match self {
            Self::Recorded(error, id) => (*error, Some(id)),
            error => (error, None),
        };
        let (status, mut body, outcome) = match error {
            Self::Core(failure) => {
                let (state, _) = delivery_failure(&failure);
                let (status, body) = failure.http_body();
                (status, body, state)
            }
            Self::Conflict(reason) => (StatusCode::CONFLICT, json!({"error":reason}), DeliveryState::NotSent),
            // These are preflight lookup/size refusals, before a task could run.
            Self::NotFound => (StatusCode::NOT_FOUND, json!({"error":"This saved item is no longer available."}), DeliveryState::NotSent),
            Self::PayloadTooLarge(reason) => (StatusCode::PAYLOAD_TOO_LARGE, json!({"error":reason}), DeliveryState::NotSent),
            // Wrapped only after finish(NotSent) succeeds, before dispatch.
            Self::Storage(_) if record.is_some() => (StatusCode::INTERNAL_SERVER_ERROR, json!({"error":HISTORY_ERROR}), DeliveryState::NotSent),
            other => return other.into_response(),
        };
        if let Some(id) = record { body["task_id"] = json!(id); }
        if matches!(outcome, DeliveryState::NotSent) { body["outcome"] = json!("not_sent"); }
        else if record.is_some() { body["outcome"] = json!("unconfirmed"); }
        (status, Json(body)).into_response()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            recorded @ Self::Recorded(..) => recorded.task_response(),
            Self::Core(error) => error.into_response(),
            Self::Storage(error) => error.into_response(),
            Self::Journal(error) => error.into_response(),
            Self::Conflict(error) => {
                (StatusCode::CONFLICT, Json(json!({ "error": error }))).into_response()
            }
            Self::PayloadTooLarge(error) => {
                (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error":error}))).into_response()
            }
            Self::ConnectedFiles(error) => {
                (StatusCode::BAD_GATEWAY, Json(json!({"error":error}))).into_response()
            }
            Self::TooMany(error) => {
                (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error":error}))).into_response()
            }
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                Json(json!({
                "error":"This saved item is no longer available."
                })),
            )
                .into_response(),
        }
    }
}

#[tokio::test]
async fn phone_delivery_errors_preserve_status_and_journal_identity() {
    for (failure, status, outcome, legacy_kind) in [
        (Failure::Rejected("blocked".into(), "Needs input".into()), StatusCode::CONFLICT, "not_sent", None),
        (Failure::Rejected(warm::NOT_READY.into(), "Still starting".into()), StatusCode::CONFLICT, "not_sent", Some(warm::NOT_READY)),
        (Failure::Rejected(launch_capacity::REFUSAL.into(), "Full".into()), StatusCode::TOO_MANY_REQUESTS, "not_sent", Some(launch_capacity::REFUSAL)),
        (Failure::Uncertain, StatusCode::BAD_GATEWAY, "unconfirmed", None),
        (Failure::Rejected("unknown".into(), "Unknown".into()), StatusCode::BAD_GATEWAY, "unconfirmed", None),
    ] {
        let response = ApiError::Core(failure).recorded(42).task_response();
        assert_eq!(response.status(), status);
        let bytes = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["outcome"], outcome);
        assert_eq!(body["task_id"], 42);
        assert!(body["error"].is_string());
        assert_eq!(body["kind"].as_str(), legacy_kind);
    }
}

fn delivery_failure(error: &Failure) -> (DeliveryState, Option<&str>) {
    // After the call reaches Core, a rejected send can still have partially typed
    // the payload. Only report a definite failure where none could have been sent.
    match error {
        Failure::Input(detail) => (DeliveryState::NotSent, Some(*detail)),
        Failure::Missing | Failure::Unreachable => (DeliveryState::NotSent, None),
        Failure::Rejected(kind, detail)
            if matches!(
                kind.as_str(),
                "blocked"
                    | "status_mismatch"
                    | "name_taken"
                    | "config"
                    | "invalid_params"
                    | "invalid_template"
                    | "spawn_failed"
                    | launch_capacity::REFUSAL
                    | warm::NOT_READY
            ) =>
        {
            (DeliveryState::NotSent, Some(detail.as_str()))
        }
        _ => (DeliveryState::Unconfirmed, None),
    }
}

fn record_failure(history: &History, record: i64, error: &Failure) -> Result<(), StoreError> {
    let (state, detail) = delivery_failure(error);
    // Persist a reachable refusal before publishing not_sent. Reconciliation may
    // run on the next clock tick or after a restart, without the typed Core error.
    if matches!(error, Failure::Rejected(kind, _) if matches!(kind.as_str(), "status_mismatch" | "blocked")) {
        history.db()?.execute("UPDATE bot_outbox_busy SET refused_task=?1 WHERE outbox IN
            (SELECT id FROM bot_outbox WHERE task=?1 AND state='typing')", [record])?;
    }
    history.finish(record, state, detail, None)
}

/// An agent as `/api/workspace` lists it and as its event stream reports it (`events`).
#[derive(serde::Serialize)]
struct AgentView<'a> {
    #[serde(flatten)]
    terminal: &'a core::Terminal,
    opencode_api: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_human_task: Option<i64>,
    /// Core says `working` only for a command that a finished turn left behind (`background_only`). The roster
    /// and the event stream set it, so a client does not show such an agent as busy.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    background_only: bool,
    /// Set for a bot's own agent: the shell commands it has running in the background, during a turn too. They are
    /// no helpers and no work of the bot.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    background_commands: Vec<background_commands::BackgroundCommand>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    codex_health: Vec<codex_agent::stream::health::Health>,
    /// Set for a helper: the agent that started it (`helpers`).
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<helpers::ParentRef>,
    /// Set for a running Codex session that could not show its replies as they are written: why
    /// (`codex_agent::stream`). Its replies still arrive, each in one piece.
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_arrives_whole: Option<String>,
    #[serde(flatten)]
    launch_status: codex_agent::stream::LaunchStatus,
    vault_session_stale: bool,
    /// Set for a bot's own agent: the bot's id, whose browser box the Desktop button opens.
    #[serde(skip_serializing_if = "Option::is_none")]
    bot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewed_role: Option<bot_agent_settings::ReviewedRole>,
    /// `ready`, `warm` and `warm_ends_ms`: whether a task sent now is typed at once (`warm`).
    #[serde(flatten)]
    start: warm::Start,
}

impl<'a> AgentView<'a> {
    fn new(
        w: &Workspace,
        hello: &core::Hello,
        terminal: &'a core::Terminal,
        parent: Option<helpers::ParentRef>,
    ) -> Self {
        let history = &w.history;
        let bot = terminal.launch_key().and_then(|key| match bots::of_launch(&*history.reader().ok()?, key) {
            Ok(bots::Who::Bot(bot)) => Some(bot.id),
            _ => None,
        });
        Self {
            terminal,
            vault_session_stale: match &w.vault {
                Some(vault) if terminal.state == "live" && terminal.launch_key().is_some() =>
                    vault.session_credentials_stale(terminal.created_ms, terminal.vault_kid()).unwrap_or(false),
                _ => false,
            },
            launch_status: codex_agent::stream::launch_status(history, terminal.launch_key()),
            reviewed_role: hello.supports_reviewed_role()
                .then(|| bot_agent_settings::delivery(w, terminal, Some(&hello.core.id), None).ok().flatten())
                .flatten(),
            opencode_api: terminal.uses_opencode_api(),
            active_human_task: terminal.launch_key().and_then(|key| {
                if terminal.uses_opencode_api() || terminal.state != "live" || !terminal.status.as_ref()
                    .is_some_and(|s| matches!(s.state.as_str(), "working" | "running"))
                    || w.approvals.waits_on(key).unwrap_or(true)
                {
                    return None;
                }
                let db = history.reader().ok()?;
                if bots::desk::latest_turn_replied(&db, key) {
                    return None;
                }
                let (task, _, kind) = bots::turn_guard::active_turn_kind(
                    &db, &hello.core.id, &terminal.address, terminal.created_ms, Some(key),
                ).ok()?;
                (task > 0 && kind == bots::turn_guard::ActiveTurnKind::Human).then_some(task)
            }),
            background_only: false,
            background_commands: terminal
                .launch_key()
                .filter(|_| terminal.state == "live" && bot.is_some())
                .and_then(|key| background_commands::of(&*history.reader().ok()?, key).ok())
                .unwrap_or_default(),
            codex_health: terminal.launch_key().map(|key| w.drafts.codex_health(key)).unwrap_or_default(),
            bot,
            parent,
            reply_arrives_whole: terminal
                .launch_key()
                .filter(|_| terminal.state == "live")
                .and_then(|key| codex_agent::stream::whole_reason(history.file(), key)),
            start: warm::Start::of(history, terminal),
        }
    }
}

/// Whether Core says `working` only for a command that the agent's last turn left in the background. That turn has
/// replied and the composer is idle, but Core keeps the word for as long as the command runs, which can be days.
/// A structured session says itself when it is busy, and an unreadable screen leaves the agent working.
async fn background_only(w: &Workspace, agent: &core::Terminal) -> bool {
    if !antigravity_agent::working(agent)
        || !matches!(dispatch::structured::route(&w.history, agent, None), Ok(None))
    {
        return false;
    }
    bots::desk::completed_background_only(w, agent).await
}

fn one_minute_load() -> Option<f64> {
    server_load::one_minute_load()
}

fn count_active_views(agents: &[AgentView<'_>]) -> (usize, usize) {
    let mut bots = 0usize;
    let mut helpers = 0usize;
    for agent in agents {
        let is_working = agent.terminal.state == "live"
            && agent
                .terminal
                .status
                .as_ref()
                .is_some_and(|status| status.state == "working")
            && !agent.start.warm
            && agent.start.ready;
        if !is_working {
            continue;
        }
        if agent.parent.is_some() {
            helpers += 1;
        } else {
            bots += 1;
        }
    }
    (bots, helpers)
}

async fn active_counts_fast(w: &Workspace) -> Option<(usize, usize)> {
    let (core_id, mut terminals) = tokio::time::timeout(
        std::time::Duration::from_millis(150),
        async { tokio::try_join!(w.core_id(), w.agents()) },
    )
    .await
    .ok()?
    .ok()?;
    let history = w.history.clone();
    tokio::task::spawn_blocking(move || {
        // The holder reports no status. The transport of a structured session knows whether a turn runs.
        dispatch::structured::reconcile_terminals(&history, &mut terminals);
        let parents = helpers::parents(&history, &core_id, &terminals).ok()?;
        let mut bots = 0usize;
        let mut helpers_count = 0usize;
        for terminal in &terminals {
            if terminal.state != "live"
                || !terminal
                    .status
                    .as_ref()
                    .is_some_and(|status| status.state == "working")
            {
                continue;
            }
            let start = warm::Start::of(&history, terminal);
            if start.warm || !start.ready {
                continue;
            }
            if terminal
                .launch_key()
                .and_then(|key| parents.get(key))
                .and_then(|entry| entry.as_ref())
                .is_some()
            {
                helpers_count += 1;
            } else {
                bots += 1;
            }
        }
        Some((bots, helpers_count))
    })
    .await
    .ok()
    .flatten()
}

async fn server_load(State(w): State<Workspace>) -> Json<serde_json::Value> {
    let counts = active_counts_fast(&w).await;
    let payload = tokio::task::spawn_blocking(move || server_load::snapshot(counts))
        .await
        .unwrap_or_default();
    Json(serde_json::to_value(payload).unwrap_or_else(|_| json!({ "one_minute_load_average": null })))
}

#[derive(Default, Deserialize)]
struct WorkspaceQuery {
    /// Include saved helper parents for the session sidebar. Older clients use the deprecated alias.
    #[serde(default, alias = "codejobs")]
    helper_parents: bool,
}

async fn workspace_state(State(w): State<Workspace>, Query(query): Query<WorkspaceQuery>) -> Result<Json<serde_json::Value>, ApiError> {
    let hello = w.core_hello().await?;
    let (mut agents, templates) = tokio::try_join!(w.agents(), w.templates())?;
    let mut only_background = OnlyBackground::new();
    for agent in &mut agents {
        if let Some(direct) = dispatch::structured::route(&w.history, agent, None)? {
            if let Ok(updated) = direct.reconcile(agent).await { *agent = updated; }
            continue;
        }
        if antigravity_agent::artifact_footer(agent)
            && let Some(updated) = antigravity_agent::recover_footer_if_free(&w, agent).await
        {
            *agent = updated;
        }
        if background_only(&w, agent).await {
            only_background.insert((agent.address.clone(), agent.created_ms));
        }
        background_commands::refresh(&w, agent).await;
    }
    tokio::task::spawn_blocking(move || workspace_roster(&w, hello, agents, &only_background, templates, query))
        .await.map_err(|_| StoreError)?
}

/// The agents, by address and creation time, for which `background_only` holds.
type OnlyBackground = std::collections::HashSet<(String, u64)>;

fn workspace_roster(
    w: &Workspace,
    hello: core::Hello,
    agents: Vec<core::Terminal>,
    only_background: &OnlyBackground,
    templates: Vec<core::Template>,
    query: WorkspaceQuery,
) -> Result<Json<serde_json::Value>, ApiError> {
    let catalog = runtimes::Catalog::load(w.history.file());
    // Gemini CLI is retired: no picker lists it (`runtimes::GEMINI`).
    let templates = catalog.offered(templates);
    for agent in &agents {
        w.history.recover_launch(&hello.core.id, agent)?;
        w.history.link_profile(&hello.core.id, agent)?;
    }
    let parents = helpers::parents(&w.history, &hello.core.id, &agents)?;
    let session_parents = if query.helper_parents {
        Some((helpers::session_parents(&w.history, &hello.core.id, &agents)?,
              helpers::archived_parents(&w.history, &hello.core.id, &agents)?))
    } else { None };
    let agents: Vec<_> = agents
        .iter()
        .map(|terminal| {
            (
                terminal,
                terminal.launch_key().and_then(|key| parents.get(key)),
            )
        })
        // A helper that has ended leaves the roster; its conversation stays in the history.
        .filter(|(terminal, helper)| helper.is_none() || terminal.state == "live")
        .map(|(terminal, helper)| {
            let mut view = AgentView::new(w, &hello, terminal, helper.cloned().flatten());
            view.background_only = only_background.contains(&(terminal.address.clone(), terminal.created_ms));
            view
        })
        .collect();
    let (timezone, remote_hosts, ai_quota, bot_targets, bot_efforts) = {
        let db = w.history.reader().map_err(StoreError::from)?;
        (
            person_profile::effective_timezone(&db).map_err(StoreError::from)?,
            effective_remote_hosts_with_db(&db),
            ai_quota::readings_for_workspace(&db, &hello.core.id).map_err(StoreError::from)?,
            bots::all(&db).map_err(StoreError::from)?.into_iter().map(|bot| json!({
                "id":bot.id, "agent_name":bot.agent_name, "template":bot.template, "model":bot.model
            })).collect::<Vec<_>>(),
            bot_agent_settings::workspace_efforts(&db).map_err(StoreError::from)?,
        )
    };
    let active_counts = count_active_views(&agents);
    let mut roster = json!({"timezone":timezone,"version":hello.version,"core":hello.core.id,"bridge":update::info(),"agents":agents,"templates":templates,
               "demo":std::env::var("SWARMHUB_DEMO").as_deref() == Ok("1"),
               "runtime_catalog_warning":catalog.warning,
               "attachments":hello.supports("terminal.put"),"terminal_preview":true,"bot_sleep":true,"bot_workspaces":true,"routine_transfers":true,"launch_attachments":true,"group_workflow_file":true,"codex_turn_steer":true,"terminal_turn_steer":true,"current_turn_steer":true,"steer_queue_fallback":true,"helper_results":true,"message_idempotency":true,"bot_message_queue":true,"bot_choice_reply":true,"bot_history_person":true,"async_message_ingest":true,"end_if_idle":true,"relaunch_preserves_handoffs":true,"bot_goals":true,"bot_missions":true,"alerts":true,"server_ais":true,
               "remote_hosts":remote_hosts,
               "reviewed_roles_v1":hello.supports_reviewed_role(),
               "workspace_root":core::bot_workspace_root().ok().flatten(),"terminal_attach":hello.supports("terminal.attach"),
               "connected_files":w.connected_files.is_some() || w.drive_files.as_ref().is_some_and(drive_files::Drive::connected)});
    roster["ai_quota"] = json!(ai_quota);
    roster["server_load"] = json!(server_load::snapshot(Some(active_counts)));
    roster["bot_targets"] = json!(bot_targets);
    roster["bot_reasoning_efforts"] = json!(bot_efforts);
    roster["task_statuses"] = json!(fast_desk::statuses(
        &*w.history.reader().map_err(StoreError::from)?, None, Some(w),
    ).map_err(StoreError::from)?);
    roster["helper_parents_query"] = json!(true);
    if let Some((session_parents, archived_helper_parents)) = session_parents {
        roster["helper_session_parents"] = json!(session_parents);
        roster["archived_helper_parents"] = json!(archived_helper_parents);
    }
    Ok(Json(roster))
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    name: String,
    template: String,
    turn_reference: Option<String>,
    /// The first task. Left out with `warm`.
    #[serde(default)]
    task: String,
    /// Start the agent's program and type nothing: the first task comes later, as a message (`warm`).
    #[serde(default)]
    warm: bool,
    profile_id: Option<i64>,
    expected_runtime: Option<runtimes::Runtime>,
    model_choice: Option<runtimes::ModelChoice>,
    model_id: Option<String>,
    #[serde(default)]
    effort: Option<fast_desk::EffortHint>,
    reasoning_effort: Option<runtimes::CodexEffort>,
    workspace_id: Option<String>,
    expected_session_cap_cents: Option<i64>,
    #[serde(default)]
    expected_document_read_only: bool,
    #[serde(default)]
    expected_tool_review: bool,
    #[serde(default)]
    expected_reviewed_role: bool,
    expected_core: Option<String>,
    standing_instructions: Option<String>,
    instructions_revision: Option<i64>,
    #[serde(default)]
    collect_results: bool,
    /// Ids of the projects on other machines this agent may use (`projects`).
    #[serde(default)]
    projects: Vec<i64>,
}

#[derive(serde::Serialize)]
struct CreatedLaunch {
    task_id: i64,
    launch_tool_review: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewed_role: Option<bot_agent_settings::ReviewedRole>,
    #[serde(flatten)]
    terminal: core::Terminal,
    core: String,
    profile_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    open_code_first_task: Option<opencode_agent::first_task::Outcome>,
    #[serde(flatten)]
    start: warm::Start,
}

async fn launch(
    State(w): State<Workspace>,
    Json(body): Json<Launch>,
) -> Result<impl IntoResponse, Response> {
    Ok((
        StatusCode::CREATED,
        Json(launch_agent(w, body, None, None, vec![]).await.map_err(ApiError::task_response)?),
    ))
}

async fn launch_with_files(
    State(w): State<Workspace>,
    multipart: Multipart,
) -> Result<impl IntoResponse, ApiError> {
    let (body, files): (Launch, _) = task_files::read(multipart).await?;
    if body.expected_core.is_none() || body.warm {
        return Err(Failure::Input("Choose the current Herdr Core and include a first task with attachments.").into());
    }
    Ok((
        StatusCode::CREATED,
        Json(launch_agent(w, body, None, None, files).await?),
    ))
}

struct CompletionStart {
    core: String,
    owner: String,
    agent_name: String,
}

const STARTED_IN_CORE: &str = "The structured provider did not start. The session was started in Core instead.";

/// Starts an agent as `POST /api/agents` asks. `own_instructions` is for a start the workspace decides on
/// itself (`bots`, for a bot whose agent is not running): those instructions go with the first task, whatever
/// the profile has saved.
///
/// A bot that is not pinned to the session holder starts in Core when its session there did not come up. That is a
/// launch of its own: the key of the first one stays with the session that ended, whose wrapper may have used it, and
/// `core_rest` has to see a launch that is newer than its answer.
async fn launch_agent(
    w: Workspace,
    body: Launch,
    own_instructions: Option<String>,
    fixture: Option<CompletionStart>,
    files: Vec<groups::Upload>,
) -> Result<CreatedLaunch, ApiError> {
    let again = fixture.is_none().then(|| (body.clone(), own_instructions.clone(), files.clone()));
    let failure = match launch_once(w.clone(), body, own_instructions, fixture, files, false).await {
        Err(failure) => failure,
        created => return created,
    };
    let ApiError::Recorded(_, record) = &failure else { return Err(failure) };
    let record = *record;
    let failed = w.history.reader().and_then(|db| dispatch::structured::failed_in_holder(&db, record));
    let (Some((body, own_instructions, files)), Ok(Some(failed))) = (again, failed) else {
        return Err(failure);
    };
    let bot = failed.bot.as_deref().unwrap_or_default();
    let created = launch_once(w.clone(), body, own_instructions, None, files, true).await;
    match &created {
        Ok(created) => {
            sessions::holder_for(&w.history).count_fallback();
            // The reason itself stays in `structured_launches`.
            if let Ok(db) = w.history.db() {
                let _ = db.execute(
                    "UPDATE journal SET detail=?2 WHERE id=?1 AND state='not_sent'",
                    rusqlite::params![record, STARTED_IN_CORE],
                );
            }
            eprintln!(
                "holder_canary_fallback bot_id={bot:?} launch_key={} turn_transport={} error_kind={} core_launch_key={} core_session={}",
                failed.key,
                failed.transport,
                failed.kind,
                created.terminal.launch_key().unwrap_or_default(),
                created.terminal.address,
            );
        }
        Err(error) => eprintln!(
            "holder_canary_fallback_failed bot_id={bot:?} launch_key={} turn_transport={} error_kind={} core_error={error:?}",
            failed.key, failed.transport, failed.kind,
        ),
    }
    created.map_err(|error| match error {
        recorded @ ApiError::Recorded(..) => recorded,
        // Nothing was recorded for Core, so the answer names the launch that failed.
        error => error.recorded(record),
    })
}

/// One launch. With `on_core` it goes to Core, unless the bot was pinned to the holder in the meantime.
async fn launch_once(
    w: Workspace,
    body: Launch,
    own_instructions: Option<String>,
    fixture: Option<CompletionStart>,
    files: Vec<groups::Upload>,
    on_core: bool,
) -> Result<CreatedLaunch, ApiError> {
    let arrival = tokio::time::Instant::now();
    let person_launch = own_instructions.is_none() && fixture.is_none() && !body.warm;
    if !body.warm {
        core::validate_task(&body.task)?;
    } else if !body.task.is_empty() || body.turn_reference.is_some() {
        return Err(Failure::Input(
            "Leave out the task to start an agent ahead of it, or leave out warm to start it with the task.",
        )
        .into());
    }
    if (body.profile_id.is_some() && body.standing_instructions.is_some())
        || (body.profile_id.is_none() && body.instructions_revision.is_some())
    {
        return Err(Failure::Input("Use the saved instructions for an existing profile.").into());
    }
    let first_instructions =
        profiles::validate_instructions(body.standing_instructions.as_deref().unwrap_or(""))?;
    // The owner is resolved again below, together with everything else that is saved for it.
    let pinned_to_holder = {
        let db = w.history.reader().map_err(StoreError::from)?;
        resolve_launch_owner(&db, body.workspace_id.as_deref(), None, &body.name)
            .map_err(StoreError::from)?
            .is_some_and(|owner| {
                sessions::effective_session_backend(&db, Some(&owner)).is_ok_and(|backend| {
                    backend.session_backend == sessions::SessionBackendKind::Holder
                        && backend.strict
                })
            })
    };
    let hello = w.launch_hello(pinned_to_holder).await?;
    if body.expected_core.as_ref().is_some_and(|core| *core != hello.core.id) {
        return Err(ApiError::Conflict("Herdr Core changed. The task was not sent."));
    }
    if fixture.as_ref().is_some_and(|fixture| {
        fixture.core != hello.core.id || !hello.supports_completion_start()
    }) {
        return Err(ApiError::Conflict("Herdr Core changed before the fixture launch."));
    }
    if let Some(id) = body.profile_id {
        let name = w
            .history
            .profile_runtime_name(id)?
            .ok_or(ApiError::NotFound)?;
        if name != body.name {
            return Err(Failure::Input("Start this profile with its saved runtime name.").into());
        }
        for agent in w.agents().await? {
            if agent.state == "live"
                && w.history.session_profile(&hello.core.id, &agent)? == Some(id)
            {
                return Err(ApiError::Conflict(
                    "End the running session before starting another session for this profile.",
                ));
            }
        }
    }
    let templates = w.launch_templates(pinned_to_holder).await?;
    let catalog = runtimes::Catalog::load(w.history.file());
    let connected_ais = catalog.connected_programs(&templates);
    let template = templates
        .into_iter()
        .find(|template| {
            template.name == body.template
                && template.error.is_none()
                && core::valid_name(&template.name)
        })
        .ok_or(Failure::Input("Choose an available Herdr template."))?;
    if catalog.retired(&template) {
        return Err(Failure::Input(runtimes::GEMINI_RETIRED).into());
    }
    let api_first_task = opencode_agent::first_task::OptIn::new(&template).is_some();
    if !api_first_task && opencode_agent::first_task::OptIn::requested(&template) {
        return Err(Failure::Input(runtimes::INVALID_API_TEMPLATE).into());
    }
    let runtime = catalog.runtime(&template);
    if body
        .expected_runtime
        .as_ref()
        .is_some_and(|expected| expected != &runtime)
    {
        return Err(ApiError::Conflict(
            "The runtime labels changed. Reopen the launch dialog and review your selection.",
        ));
    }
    if body.model_choice.is_some() && body.model_id.is_some() {
        return Err(Failure::Input("Choose a preset or enter a model ID.").into());
    }
    let (runtime, model) = if let Some(choice) = body.model_choice {
        let (target, _) = catalog.models(&template)
            .filter(|(_, models)| models.iter().any(|m| m.same_model(&choice)))
            .ok_or(ApiError::Conflict(
                "This model choice is no longer available. Reopen the launch dialog and choose a model.",
            ))?;
        (
            runtime.with_model(target, &choice),
            Some(target.selection(&choice.id)),
        )
    } else if let Some(id) = body.model_id.as_deref() {
        let (target, models) = catalog.models(&template).ok_or(Failure::Input(
            "This template does not support selecting a model.",
        ))?;
        if !target.accepts(id) {
            return Err(Failure::Input("Enter a valid model ID for this template.").into());
        }
        let runtime = match models.into_iter().find(|model| model.id == id) {
            Some(preset) => runtime.with_model(target, preset),
            None => runtime.with_model_id(target, id),
        };
        (runtime, Some(target.selection(id)))
    } else {
        (runtime, None)
    };
    let selected_model = runtime.model_id.clone();
    if let Some(level) = &body.reasoning_effort
        && (!catalog.supports_effort_kind(&template)
            || !selected_model
                .as_deref()
                .or_else(|| (catalog.kind(&template) == Some("claude")).then(|| catalog.default_model(&template.name)).flatten())
                .is_some_and(|id| catalog.supports_effort_for_kind(catalog.kind(&template), &template.name, id, level.as_str())))
    {
        return Err(Failure::Input("Choose a reasoning effort supported by the selected model.").into());
    }
    let runtime = serde_json::to_string(&runtime).map_err(|_| StoreError)?;
    let launch_projects = projects::wanted(&w.history, &body.projects)?
        .ok_or(Failure::Input(projects::LAUNCH_SHAPE))?;
    let project_hint = projects::launch_hint(&launch_projects);
    // The agent of a registered bot reads the workspace's notes for bots with its first task (`bots`).
    let bot_note = bots::launch_note_for(&w, &body.name, &connected_ais)?;
    let (owner, vault_owner, settings, effective_effort) = {
        let db = w.history.db()?;
        let owner = resolve_launch_owner(
            &db,
            body.workspace_id.as_deref(),
            bot_note.as_ref().map(|(id, _)| id.as_str()),
            &body.name,
        )
        .map_err(StoreError::from)?;
        let named = bots::of_agent(&db, &body.name).map_err(StoreError::from)?;
        if let Some(named) = &named
            && owner.as_deref() != Some(named.id.as_str())
            && bot_agent_settings::ReviewedRole::load(&db, &named.id).map_err(StoreError::from)?.is_some()
        {
            return Err(ApiError::Conflict(bot_agent_settings::ROLE_UNAVAILABLE));
        }
        if body.warm && let Some(id) = &owner
            && bots::one(&db, id).map_err(StoreError::from)?.is_some_and(|bot| bot.sleeping)
        {
            return Err(ApiError::Conflict("This bot is sleeping until woken."));
        }
        let settings = match owner.as_deref() {
            Some(id) => bot_agent_settings::for_bot(&db, id).map_err(StoreError::from)?,
            None => bot_agent_settings::Settings::default(),
        };
        let effective_effort = fast_desk::resolve_effort_for_bot(
            &db,
            owner.as_deref(),
            body.effort.or_else(|| owner.as_deref().and_then(|id| fast_desk::latest_turn_effort(&db, id))),
            (!body.warm && !body.task.is_empty()).then_some(body.task.as_str()),
        );
        if let (Some(id), Some(eff)) = (owner.as_deref(), effective_effort) {
            let _ = fast_desk::record_turn_effort(&db, id, eff, "launch");
        }
        if let Some(role) = &settings.reviewed_role
            && (body.workspace_id.as_deref() != Some(role.bot.as_str())
                || named.as_ref().is_none_or(|bot| bot.id != role.bot || bot.agent_name != body.name || bot.template != role.template))
        {
            return Err(ApiError::Conflict(bot_agent_settings::ROLE_UNAVAILABLE));
        }
        // Historical journal associations alone cannot grant Vault authority.
        let vault_owner = owner.clone().filter(|id| body.workspace_id.is_some()
            || named.as_ref().is_some_and(|bot| bot.id == *id));
        (owner, vault_owner, settings, effective_effort)
    };
    // A bot pin wins over adaptive hints on Codex and Claude templates (including fallback).
    let launch_effort = body.reasoning_effort.as_ref().map(runtimes::CodexEffort::as_str)
        .or_else(|| settings.launch_effort(&catalog, &template, selected_model.as_deref(), effective_effort))
        .map(str::to_owned);
    let auto_mode = settings.auto_mode;
    let review_every_tool = settings.review_every_tool;
    if body.expected_session_cap_cents.is_some() && body.expected_session_cap_cents != settings.session_cap_cents {
        return Err(ApiError::Conflict("The workspace has a different session spending limit for this bot. Check its settings before sending."));
    }
    if body.expected_tool_review && (!review_every_tool || auto_mode) {
        return Err(ApiError::Conflict("The workspace could not confirm per-tool approval for this bot."));
    }
    if body.expected_reviewed_role && settings.reviewed_role.is_none() {
        return Err(ApiError::Conflict(bot_agent_settings::ROLE_UNAVAILABLE));
    }
    let autonomy = settings.effective_autonomy();
    let reviewed = settings.reviewed_role;
    if let Some(role) = &reviewed {
        if !review_every_tool || auto_mode || !hello.supports_reviewed_role()
            || role.core != hello.core.id || body.expected_core.as_deref() != Some(role.core.as_str())
            || !role.matches(&template, &catalog)
            || !service::review_program_enabled(role.program.clone()).await
        {
            return Err(ApiError::Conflict(bot_agent_settings::ROLE_UNAVAILABLE));
        }
        let current = w.core.identify().await?;
        if current.core.id != role.core || !current.supports_reviewed_role() {
            return Err(ApiError::Conflict(bot_agent_settings::ROLE_UNAVAILABLE));
        }
        let db = w.history.db()?;
        if !bots::one(&db, &role.bot).map_err(StoreError::from)?.is_some_and(|bot|
            bot.agent_name == body.name && bot.template == role.template && (!body.warm || !bot.sleeping))
        {
            return Err(ApiError::Conflict(bot_agent_settings::ROLE_UNAVAILABLE));
        }
    }
    if body.expected_document_read_only && !settings.document_read_only {
        return Err(ApiError::Conflict("Read-only document access has not been set up for this bot."));
    }
    if settings.document_read_only && !api_first_task {
        return Err(Failure::Input("Read-only document review requires the standard OpenCode API template.").into());
    }
    if settings.session_cap_cents.is_some() && !api_first_task {
        return Err(Failure::Input("This bot has a session spending limit. Choose the standard OpenCode API template.").into());
    }
    if review_every_tool && !runtimes::supports_tool_review(&template.command) {
        return Err(Failure::Input("This bot requires approval before each tool call. Choose a template that supports per-tool approval.").into());
    }
    if let Some(vault) = &w.vault {
        vault.ensure_session_signer(w.history.file()).await.map_err(ApiError::Conflict)?;
    }
    // No awaits between checking the saved revision and recording the launch.
    let mut instructions = if let Some(own) = own_instructions {
        own
    } else if let Some((id, revision)) = body.profile_id.zip(body.instructions_revision) {
        w.history.saved_instructions(id, revision)?.ok_or(ApiError::Conflict(
            "Standing instructions changed. Reopen the launch dialog and review the new version.",
        ))?
    } else {
        first_instructions.to_owned()
    };
    if owner.is_some() && autonomy == bot_agent_settings::Autonomy::Full {
        instructions = instructions.replace(command_reviewer::OPERATIONAL_APPROVAL.trim(), "");
    }
    let folder = core::bot_workspace(body.workspace_id.as_deref(), &body.name)
        .map_err(|_| Failure::Input("Could not prepare this bot’s private workspace folder."))?;
    let carry = match (&bot_note, &folder) {
        (Some((id, _)), Some(folder)) if body.workspace_id.as_ref().is_none_or(|owner| owner.eq_ignore_ascii_case(id)) =>
            bots::rotation::stage_handoff(&*w.history.db()?, id, folder)?,
        _ => None,
    };
    let hints: Vec<&str> = body
        .collect_results
        .then_some(warm::RESULTS_HINT)
        .into_iter()
        .chain(project_hint.as_deref())
        .chain(carry.as_ref().map(|(_, hint)| hint.as_str()))
        .chain(bot_note.as_ref().map(|(_, note)| note.as_str()))
        .chain(w.vault.as_ref().map(|_| vault::NOTE))
        .collect();
    if let Some(folder) = &folder
        && serde_json::from_str::<serde_json::Value>(&runtime)
            .ok()
            .and_then(|labels| labels["harness"].as_str().map(str::to_owned))
            .is_some_and(|harness| harness.to_ascii_lowercase().contains("claude"))
    {
        first_time::trust_workspace(w.history.file(), folder)
            .map_err(|_| Failure::Input("Claude Code’s folder trust could not be saved. Check Claude Code’s settings on the host."))?;
    }
    let staged = if files.is_empty() {
        None
    } else {
        let directory = folder.as_deref().ok_or(Failure::Input("This bot needs a workspace folder for attachments."))?;
        Some(task_files::stage_launch_files(directory, &files)?)
    };
    let text = match (&w.vault, &vault_owner) {
        (Some(vault), Some(bot)) if person_launch => vault.chat_prompt(bot, &body.task),
        _ => body.task.clone(),
    };
    let task = runtime_task(&text, body.turn_reference.as_deref())?;
    let first_task = staged.as_ref().map(|(_, suffix)| format!("{task}{suffix}"));
    let dynamic_note = if body.warm {
        None
    } else {
        bots::launch_dynamic_note(&w, &body.name)?
    };
    // A warm agent reads the same words around its first message. Check now that a message still fits.
    let turn = first_task.as_deref().unwrap_or(&task);
    let playbook = if !body.warm
        && let Some(bot) = owner.as_deref()
    {
        bots::playbooks::match_turn(&*w.history.db()?, bot, &body.task, &[]).unwrap_or_default()
    } else {
        String::new()
    };
    let message = if body.warm {
        warm::first_message_with_dynamic("A first message.", &instructions, &hints, None, false)?
    } else {
        warm::first_message_with_playbook(
            turn,
            &playbook,
            &instructions,
            &hints,
            dynamic_note.as_deref(),
            false,
            bots::notes::STANDING_LEAD,
        )?
    };
    let (message, shown) = if body.warm {
        (message, person_profile::Shown::default())
    } else {
        let prompt = person_profile::prompt(&w.history, &body.name, message)?;
        (prompt.text, prompt.shown)
    };
    if let Some(fixture) = &fixture {
        let db = w.history.db()?;
        if !bots::one(&db, &fixture.owner).map_err(StoreError::from)?.is_some_and(|bot| {
            !bot.sleeping && bot.takes_messages && bot.agent_name == fixture.agent_name
        }) {
            return Err(ApiError::Conflict("The owner changed before the fixture launch."));
        }
    }
    let mut route = dispatch::structured::launch_route(
        &*w.history.reader().map_err(StoreError::from)?, owner.as_deref(), catalog.model_target(&template).as_ref(), &template.command,
    ).map_err(StoreError::from)?.map_err(ApiError::Conflict)?;
    if on_core {
        if route.backend.session_backend == sessions::SessionBackendKind::Holder
            && route.backend.strict
        {
            return Err(ApiError::Conflict(
                "The bot was pinned to the holder before fallback could start in Core.",
            ));
        }
        route = route.on_core();
    }
    let transport = route.transport;
    // A strict holder route never falls back to Core (`launch_with_canary`).
    let holder_only = route.backend.session_backend == sessions::SessionBackendKind::Holder
        && route.backend.strict;
    // The bot was pinned to the holder a moment ago and no longer is: Core may start it, so verify Core's live
    // hello and templates before launching against Core.
    if pinned_to_holder && !holder_only {
        let live_hello = w.launch_hello(false).await?;
        if live_hello.core.id != hello.core.id
            || fixture.as_ref().is_some_and(|fixture| {
                fixture.core != live_hello.core.id || !live_hello.supports_completion_start()
            })
        {
            return Err(ApiError::Conflict("Herdr Core changed. The task was not sent."));
        }
        let live_templates = w.launch_templates(false).await?;
        if !live_templates.iter().any(|live| {
            live.name == template.name && live.error.is_none() && live.command == template.command
        }) {
            return Err(ApiError::Conflict(
                "Herdr Core templates changed. Retry the launch.",
            ));
        }
    }
    if transport.is_some() && (reviewed.is_some() || fixture.is_some()) {
        return Err(ApiError::Conflict("The selected turn transport requires a compatible built-in template."));
    }
    if let Some(bot_id) = owner.as_deref() {
        use rusqlite::OptionalExtension;
        let pending_abandoned: Option<String> = w
            .history
            .db()?
            .query_row(
                "SELECT value FROM bot_state WHERE key='abandoned_session:'||?1",
                [bot_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::from)?;
        if let Some(raw) = pending_abandoned {
            #[derive(Deserialize)]
            struct AbandonedSession {
                address: String,
                created_ms: u64,
                #[serde(default)]
                holder: bool,
            }
            match serde_json::from_str::<AbandonedSession>(&raw) {
                Ok(abandoned) => {
                    if w.end_exact_session(
                        &abandoned.address,
                        abandoned.created_ms,
                        abandoned.holder,
                    )
                    .await
                    .is_err()
                    {
                        return Err(ApiError::Conflict(
                            "End the running session before starting another session for this bot.",
                        ));
                    }
                    w.history
                        .db()?
                        .execute(
                            "DELETE FROM bot_state WHERE key='abandoned_session:'||?1 AND value=?2",
                            rusqlite::params![bot_id, raw],
                        )
                        .map_err(StoreError::from)?;
                }
                Err(_) => {
                    let _ = w.history.db().and_then(|db| {
                        db.execute(
                            "DELETE FROM bot_state WHERE key='abandoned_session:'||?1 AND value=?2",
                            rusqlite::params![bot_id, raw],
                        )
                        .map(|_| ())
                        .map_err(StoreError::from)
                    });
                }
            }
        }
    }
    let started = if body.warm {
        let start = if holder_only { warm::start_in_holder } else { warm::start };
        start(
            &w.history,
            &hello.core.id,
            &body.name,
            body.profile_id,
            &runtime,
            &instructions,
            &hints,
        )?
    } else {
        // The agent is launched with the real task; the saved copy hides secret-shaped text (`secret_mask`).
        let start = if holder_only { History::start_launch_in_holder } else { History::start_launch };
        start(
            &w.history,
            &hello.core.id,
            &body.name,
            &secret_mask::mask(&body.task),
            body.profile_id,
            &runtime,
            &instructions,
        )?
    };
    let (record, key) = started.ok_or(ApiError::Conflict(
        "A session for this profile is already starting.",
    ))?;
    if let Some(protocol) = transport {
        let pinned = protocol.pin(&*w.history.db()?, &key);
        if let Err(error) = pinned {
            w.history.finish(record, DeliveryState::NotSent, Some("Could not pin turn transport."), None)?;
            return Err(ApiError::from(StoreError::from(error)).recorded(record));
        }
    }
    if !body.warm {
        if person_launch && bots::rotation::background_marker(&body.task).is_none()
            && let Some(bot) = owner.as_deref()
            && let Ok(db) = w.history.db()
            && let Ok(status) = fast_desk::TaskStatus::begin(&db, bot, record, false, false)
        {
            status.start(&w, arrival, None);
        }
        // The person asked this agent for something on a cold start (or after rotation): a bot may take its browser back.
        let written_at_ms = browser_box::person_wrote(&body.name);
        browser_box::cancel_page_watch_for_agent(&w, owner.as_deref(), &body.name, written_at_ms);
    }
    if let Some(id) = owner.as_deref() {
        if let Err(error) = w.history.db().and_then(|db| {
            db.execute("UPDATE journal SET parent_bot_id=?1,launch_auto=?3,launch_tool_review=?4,session_cap_cents=?5,document_read_only=?6 WHERE id=?2", rusqlite::params![id, record, auto_mode, review_every_tool && reviewed.is_none(), settings.session_cap_cents, settings.document_read_only])
                .map(|_| ()).map_err(StoreError::from)
        }) {
            w.history.finish(record, DeliveryState::NotSent, Some("The bot for this launch could not be saved."), None)?;
            return Err(ApiError::from(error).recorded(record));
        }
    }
    if !files.is_empty() {
        if let Err(error) = w.history.save_launch_files(record, &files) {
            w.history.finish(record, DeliveryState::NotSent, Some("The attachments could not be saved."), None)?;
            return Err(ApiError::from(error).recorded(record));
        }
    }
    // The note is left out of a first task that has no room for it; a warm agent gets it with its first task.
    let noted = bot_note
        .filter(|(_, note)| body.warm || message.contains(note.as_str()))
        .map(|(bot, _)| (w.history.clone(), bot, key.clone()));
    if !launch_projects.is_empty() && !projects::grant_prepared_launch(&w.history, &key, &launch_projects)? {
        w.history.finish(
            record,
            DeliveryState::NotSent,
            Some("A project for this session was removed while it was starting."),
            None,
        )?;
        return Err(ApiError::Core(Failure::Input(projects::LAUNCH_SHAPE)).recorded(record));
    }
    let results = if body.collect_results {
        match results::enable(&w.history, record) {
            Ok(path) => Some(path),
            Err(_) => {
                w.history.finish(
                    record,
                    DeliveryState::NotSent,
                    Some("The results folder could not be created."),
                    None,
                )?;
                return Err(ApiError::Core(Failure::Input(
                    "Could not create a private folder for this session’s results.",
                )).recorded(record));
            }
        }
    } else {
        None
    };
    for (directory, _) in staged.into_iter().chain(carry) {
        // The agent will read these paths after launch, including when a reply is disconnected.
        let _ = directory.keep();
    }
    let person_owner = (!body.warm && person_launch && bots::rotation::background_marker(&body.task).is_none())
        .then_some(owner.clone())
        .flatten();
    let has_files = !files.is_empty();
    let action = tokio::spawn(async move {
        use opencode_agent::first_task::{Outcome, Prepared};
        let journal = w.history.file().to_str().ok_or(Failure::Input(
            "The workspace data directory must have a UTF-8 path.",
        ))?;
        let approval_socket = approvals::socket_path(&w.history);
        let prepared = if api_first_task {
            match Prepared::new(w.history.file(), &key, (!body.warm).then_some(message.as_str())) {
                Ok(task) if task.path().to_str().is_some() => Some(task),
                _ => {
                    let description = "Could not prepare the first task for OpenCode.";
                    w.history
                        .finish(record, DeliveryState::NotSent, Some(description), None)
                        .map_err(|_| Failure::Uncertain)?;
                    return Err(Failure::Input(description));
                }
            }
        } else {
            None
        };
        let vault_session = w.vault.as_ref().and_then(|vault| {
            vault.bot_session(&key, &body.name, vault_owner.as_deref()).zip(vault.session_key_id())
        });
        let first = (transport.is_some() && !body.warm).then(|| message.clone());
        if !body.warm && transport.is_none() {
            antigravity_agent::record_launch_dispatch(&w.history, &key, record, &message);
        }
        gemini_agent::startup::watch(&w.core, w.history.file(), &key, &template);
        let session_backend_policy = route.backend;
        let template_command = template.command.clone();
        let launch_source = if let Some(role) = reviewed.clone() {
            core::LaunchSource::Reviewed { role, task: (!body.warm).then_some(message) }
        } else if api_first_task {
            core::LaunchSource::DirectOpenCode(body.template, template.command)
        } else if let Some(fixture) = fixture {
            core::LaunchSource::FixtureWarm {
                template: body.template,
                core: fixture.core,
            }
        } else if body.warm || transport.is_some() {
            core::LaunchSource::Warm(body.template)
        } else {
            core::LaunchSource::Template(body.template, message)
        };
        let launch_env = core::LaunchEnv {
            key: &key,
            auto_mode,
            review_every_tool,
            journal,
            approval_socket: approval_socket.to_str().unwrap_or_default(),
            vault_session,
            model: model.as_ref(),
            effort: launch_effort.as_deref(),
            results: results.as_deref().and_then(std::path::Path::to_str),
            opencode_first_task: prepared.as_ref().and_then(|task| task.path().to_str()),
            helper: None,
            workspace: folder.as_deref().and_then(std::path::Path::to_str),
        };
        let launched = if session_backend_policy.session_backend == sessions::SessionBackendKind::Holder {
            sessions::holder_for(&w.history)
                .launch_with_canary(
                    &w.core,
                    session_backend_policy,
                    owner.as_deref(),
                    body.name,
                    launch_source,
                    &template_command,
                    launch_env,
                )
                .await
        } else {
            w.core.launch_session(body.name, launch_source, launch_env).await
        };
        match launched {
            Ok(mut terminal) => {
                if reviewed.is_some() {
                    w.history.db().map_err(|_| Failure::Uncertain)?
                        .execute("UPDATE journal SET launch_tool_review=1 WHERE id=?1", [record])
                        .map_err(|_| Failure::Uncertain)?;
                }
                let open_code_first_task = if let Some(prepared) = prepared {
                    Some(prepared.outcome().await)
                } else {
                    None
                };
                if transport.is_some() {
                    let result = async {
                        dispatch::structured::bind(&w.history, &terminal, &key).await?;
                        if let Some(text) = first {
                            let _turn = task_turn(&w, &terminal.address, terminal.created_ms).await;
                            dispatch::structured::route(&w.history, &terminal, Some(record))?
                                .ok_or(Failure::Uncertain)?.submit(&terminal, &text, None).await?;
                            terminal.first_message = Some(core::FirstMessage { sent: true, reason: None });
                        }
                        Ok::<_, Failure>(())
                    }.await;
                    if let Err(error) = result {
                        let (state, detail) = delivery_failure(&error);
                        // A Core session stays for the next retry, which reuses it.
                        if matches!(state, DeliveryState::NotSent) && terminal.is_holder() {
                            match w.end_agent(&terminal).await {
                                Ok(_) | Err(Failure::Missing) => {
                                    if let Some(ref bot_id) = owner {
                                        let _ = w.history.db().and_then(|db| {
                                            db.execute(
                                                "DELETE FROM bot_state WHERE key='abandoned_session:'||?1",
                                                [bot_id],
                                            )
                                            .map(|_| ())
                                            .map_err(StoreError::from)
                                        });
                                    }
                                }
                                Err(_) => {
                                    if let Some(ref bot_id) = owner {
                                        let payload = serde_json::json!({
                                            "address": terminal.address,
                                            "created_ms": terminal.created_ms,
                                            "holder": terminal.is_holder(),
                                        })
                                        .to_string();
                                        let _ = w.history.db().and_then(|db| {
                                            db.execute(
                                                "INSERT OR REPLACE INTO bot_state(key,value) VALUES('abandoned_session:'||?1,?2)",
                                                rusqlite::params![bot_id, payload],
                                            )
                                            .map(|_| ())
                                            .map_err(StoreError::from)
                                        });
                                    }
                                }
                            }
                        }
                        w.history.finish(record, state, detail, Some(&terminal)).map_err(|_| Failure::Uncertain)?;
                        return Err(error);
                    }
                }
                let (state, detail) = match (open_code_first_task, &terminal.first_message) {
                    (Some(Outcome::Ready | Outcome::Submitted), _)
                    | (None, Some(core::FirstMessage { sent: true, .. })) => {
                        (DeliveryState::Sent, None)
                    }
                    (Some(Outcome::NotSent), _) => (
                        DeliveryState::NotSent,
                        Some("OpenCode did not accept the first task."),
                    ),
                    (Some(Outcome::Uncertain), _) => (
                        DeliveryState::Unconfirmed,
                        Some(
                            "OpenCode did not confirm the first task. Check the conversation before resending.",
                        ),
                    ),
                    (None, Some(first)) => (DeliveryState::NotSent, first.reason.as_deref()),
                    // Nothing was to be typed: the program runs, which is all a warm launch asks for.
                    (None, None) if body.warm => (DeliveryState::Sent, None),
                    (None, None) => (DeliveryState::Unconfirmed, None),
                };
                if matches!(state, DeliveryState::Sent) {
                    shown.delivered(&w.history);
                }
                let launch_delivered = !matches!(state, DeliveryState::NotSent);
                w.history
                    .finish(record, state, detail, Some(&terminal))
                    .map_err(|_| Failure::Uncertain)?;
                if launch_delivered
                    && let Some(ref id) = person_owner
                    && let Ok(db) = w.history.db()
                {
                    let skip: bool = db
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM group_members WHERE launch_key=?1)
                                 OR EXISTS(SELECT 1 FROM helpers WHERE launch=?2)",
                            rusqlite::params![&key, record],
                            |row| row.get(0),
                        )
                        .unwrap_or(false);
                    if !skip {
                        let at_ms: i64 = db
                            .query_row("SELECT at_ms FROM journal WHERE id=?1", [record], |r| r.get(0))
                            .unwrap_or_else(|_| history::now());
                        let _ = bots::rules::record_person_message(&db, id, record, &body.task, at_ms, has_files);
                    }
                }
                w.history
                    .link_profile(&hello.core.id, &terminal)
                    .map_err(|_| Failure::Uncertain)?;
                let profile_id = w
                    .history
                    .session_profile(&hello.core.id, &terminal)
                    .map_err(|_| Failure::Uncertain)?;
                if let Some(outcome) = open_code_first_task.filter(|outcome| *outcome != Outcome::Ready) {
                    terminal.first_message = Some(core::FirstMessage {
                        sent: outcome == Outcome::Submitted,
                        reason: detail.map(str::to_owned),
                    });
                }
                Ok(CreatedLaunch {
                    task_id: record,
                    launch_tool_review: review_every_tool,
                    reviewed_role: reviewed,
                    start: warm::Start::of(&w.history, &terminal),
                    terminal,
                    core: hello.core.id,
                    profile_id,
                    open_code_first_task,
                })
            }
            Err(error) => {
                let error = match &error {
                    Failure::Rejected(kind, _) if kind == "invalid_template" => {
                        Failure::Input("Herdr could not load this template.")
                    }
                    _ => error,
                };
                record_failure(&w.history, record, &error).map_err(|_| Failure::Uncertain)?;
                Err(error)
            }
        }
    });
    let result = action.await.unwrap_or(Err(Failure::Uncertain))
        .map_err(|error| ApiError::Core(error).recorded(record))?;
    if let Some((history, bot, key)) = noted {
        let _ = bots::noted(&history, &bot, &key);
    }
    Ok(result)
}

async fn terminal_geometry(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
) -> Result<impl IntoResponse, Failure> {
    let agent = w.agent(&id, created).await?;
    agent.require_live()?;
    Ok(Json(json!({"cols":agent.cols,"rows":agent.rows})))
}

async fn output(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
) -> Result<impl IntoResponse, Failure> {
    if sessions::is_holder_session(&w.history, &id, created).await {
        let holder = sessions::holder_for(&w.history);
        let agent = holder.get(&id, created).await?;
        return Ok(Json(holder.observe(&agent).await?));
    }
    let agent = w.core.agent(&id, created).await?;
    Ok(Json(w.core.observe(&agent).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    text: String,
    requested_model: Option<String>,
    requested_template: Option<String>,
    legacy_task_id: Option<i64>,
    legacy_created_ms: Option<i64>,
    #[serde(default)]
    reconcile_only: bool,
    client_message_id: Option<String>,
    turn_reference: Option<String>,
    reply_to: Option<ReplyTarget>,
    #[serde(default)]
    choice_reply: Option<ChoiceReplyPayload>,
    expected_core: Option<String>,
    #[serde(default)]
    queue_if_busy: bool,
    #[serde(default)]
    queue_only: bool,
    #[serde(default)]
    async_accept: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChoiceReplyPayload {
    #[serde(default)]
    card: Option<i64>,
    #[serde(default)]
    card_key: Option<String>,
    #[serde(default)]
    quote: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyTarget {
    core: String,
    id: i64,
}

async fn send(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
    Json(body): Json<Message>,
) -> Result<Response, Response> {
    send_message(w, id, created, body, vec![]).await.map_err(ApiError::task_response)
}

async fn send_with_files(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
    multipart: Multipart,
) -> Result<Response, ApiError> {
    let (body, files): (Message, _) = task_files::read(multipart).await?;
    if body.expected_core.is_none() {
        return Err(Failure::Input(
            "Choose the agent’s current Herdr Core before sending attachments.",
        )
        .into());
    }
    send_message(w, id, created, body, files).await
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TerminalAccess {
    Task,
    Interactive,
}

/// One gate per terminal incarnation. The task gate serializes sends and helper admission.
/// Interactive attachments share a separate gate so normal sends still respect Core's input queue.
fn terminal_gate(w: &Workspace, address: &str, created: u64, access: TerminalAccess)
    -> std::sync::Arc<tokio::sync::RwLock<()>>
{
    use std::{collections::BTreeMap, sync::{Arc, Mutex, Weak}};
    type Key = (PathBuf, String, u64, TerminalAccess);
    type Gate = tokio::sync::RwLock<()>;
    static TURNS: Mutex<BTreeMap<Key, Weak<Gate>>> = Mutex::new(BTreeMap::new());
    let mut gates = TURNS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    gates.retain(|_, gate| gate.strong_count() != 0);
    let slot = gates.entry((w.history.file().to_owned(), address.to_owned(), created, access)).or_default();
    slot.upgrade().unwrap_or_else(|| {
        let gate = Arc::new(Gate::new(()));
        *slot = Arc::downgrade(&gate);
        gate
    })
}

type MessageKey = (PathBuf, String, u64, String);
type MessageLock = tokio::sync::Mutex<()>;
static MESSAGE_GATES: std::sync::Mutex<std::collections::BTreeMap<MessageKey, std::sync::Weak<MessageLock>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

struct MessageAdmission {
    key: MessageKey,
    gate: Option<std::sync::Arc<MessageLock>>,
}

impl MessageAdmission {
    fn new(w: &Workspace, address: &str, created: u64, message: &str) -> Self {
        let key = (w.history.file().to_owned(), address.to_owned(), created, message.to_owned());
        let mut gates = MESSAGE_GATES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = gates.entry(key.clone()).or_default();
        let gate = slot.upgrade().unwrap_or_else(|| {
            let gate = std::sync::Arc::new(MessageLock::new(()));
            *slot = std::sync::Arc::downgrade(&gate);
            gate
        });
        Self { key, gate: Some(gate) }
    }

    async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.gate.as_ref().unwrap().lock().await
    }
}

impl Drop for MessageAdmission {
    fn drop(&mut self) {
        let mut gates = MESSAGE_GATES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Release our reference under the map lock so simultaneous departures cannot miss the last one.
        drop(self.gate.take());
        if gates.get(&self.key).is_some_and(|gate| gate.strong_count() == 0) {
            gates.remove(&self.key);
        }
    }
}

async fn task_turn(w: &Workspace, address: &str, created: u64) -> tokio::sync::OwnedRwLockWriteGuard<()> {
    terminal_gate(w, address, created, TerminalAccess::Task).write_owned().await
}

const HOLDER_UNSTRUCTURED: &str = "This session runs in the session holder without a structured turn transport, so it cannot take messages. Nothing was sent.";

/// The agent that a person's message or steer is for, from the backend that runs it. A holder session is reached
/// only through its structured turn transport. The text for any other one would go to Core, which does not know the
/// terminal, so it is refused here, before anything is recorded or staged.
async fn holder_messaged_agent(w: &Workspace, id: &str, created: u64) -> Result<core::Terminal, ApiError> {
    let agent = tokio::time::timeout(
        HOLDER_LOOKUP_TIMEOUT,
        sessions::holder_for(&w.history).get(id, created),
    )
    .await
    .unwrap_or(Err(Failure::Unreachable))?;
    // Receipts and turn locks are kept by address. Under another name of the session (`holder:<launch key>`) a
    // repeated message would not be recognized.
    if agent.address != id {
        return Err(Failure::Missing.into());
    }
    if dispatch::structured::route(&w.history, &agent, None)?.is_none() {
        return Err(ApiError::Conflict(HOLDER_UNSTRUCTURED));
    }
    Ok(agent)
}

/// The Core id that the messages of a session are kept under, and whether files can be staged for it. A holder
/// session keeps the id its launch is recorded under and stages its own files, so Core is asked only when that id is
/// unknown or is not the one the client `expected`.
async fn session_host(
    w: &Workspace,
    id: &str,
    created: u64,
    expected: Option<&str>,
) -> Result<(String, bool), Failure> {
    let holder = sessions::is_holder_session(&w.history, id, created).await;
    if holder
        && let Some(recorded) = recorded_holder_core(&w.history, id, created)
        && expected.is_none_or(|core| core == recorded)
    {
        return Ok((recorded, true));
    }
    let hello = w.core.identify().await?;
    let files = holder || hello.supports("terminal.put");
    Ok((hello.core.id, files))
}

fn recorded_holder_core(history: &History, address: &str, created: u64) -> Option<String> {
    let db = history.reader().ok()?;
    db.query_row(
        "SELECT j.core_id FROM session_launches s JOIN journal j ON j.launch_key=s.launch_key
         WHERE s.backend='holder' AND s.address=?1 AND s.created_ms=?2 AND s.launch_key!='' AND j.core_id!=''
         ORDER BY j.id DESC LIMIT 1",
        rusqlite::params![address, created],
        |row| row.get(0),
    )
    .ok()
}

async fn messaged_agent(w: &Workspace, id: &str, created: u64) -> Result<core::Terminal, ApiError> {
    if !sessions::is_holder_session(&w.history, id, created).await {
        return Ok(w.core.agent(id, created).await?);
    }
    holder_messaged_agent(w, id, created).await
}

async fn stage_message(w: &Workspace, agent: &core::Terminal, core_id: &str, text: &str, files: &[groups::Upload]) -> Result<String, ApiError> {
    const CHANGED: ApiError = ApiError::Conflict("The terminal changed during file staging.");
    let mut paths = Vec::new();
    for file in files {
        const STAGING: ApiError =
            ApiError::Conflict("A file could not be attached. The task was not sent.");
        // The holder keeps the files of its sessions, whatever Core runs now.
        if !agent.is_holder() && w.core.identify().await?.core.id != core_id {
            return Err(CHANGED);
        }
        let staged = w
            .stage_file(agent, &file.name, &file.data)
            .await
            .map_err(|_| STAGING)?;
        if staged.bytes != file.data.len()
            || staged.path.is_empty()
            || staged.path.chars().any(char::is_control)
        {
            return Err(STAGING);
        }
        paths.push((file.name.as_str(), staged.path));
    }
    let text = if paths.is_empty() {
        text.to_owned()
    } else {
        if !agent.is_holder() && w.core.identify().await?.core.id != core_id {
            return Err(CHANGED);
        }
        let current = w.refresh_agent(agent).await?;
        current.require_live()?;
        if current.launch_key() != agent.launch_key() {
            return Err(CHANGED);
        }
        let attachment_list: Vec<_> = paths
            .iter()
            .map(|(name, path)| json!({"name":name,"path":path}))
            .collect();
        format!(
            "{}\n\nAttached files (name and terminal path):\n{}",
            text,
            json!(attachment_list)
        )
    };
    Ok(text)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Steer {
    expected_human_task: Option<i64>,
    client_message_id: Option<String>,
    expected_core: String,
    reference: String,
    text: String,
}

async fn steer(State(w): State<Workspace>, Path(target): Path<(String, u64)>, Json(body): Json<Steer>) -> Result<Response, ApiError> {
    steer_turn(w, target, body, vec![]).await
}

async fn steer_files(State(w): State<Workspace>, Path(target): Path<(String, u64)>, multipart: Multipart) -> Result<Response, ApiError> {
    let (body, files) = task_files::read(multipart).await?;
    steer_turn(w, target, body, files).await
}

/// A steer `reference` that names no app turn: the agent's turn in progress, whoever started it (a check-in, a mission
/// cycle, another bot). The person's message then joins that work instead of waiting for it to end.
pub(crate) const CURRENT_TURN: &str = "current";

fn validate_turn_reference(reference: &str) -> Result<(), Failure> {
    if reference == CURRENT_TURN { return Ok(()); }
    if reference.len() == 36 && reference.bytes().enumerate().all(|(i, c)| {
        if matches!(i, 8 | 13 | 18 | 23) { c == b'-' } else { c.is_ascii_hexdigit() }
    }) {
        Ok(())
    } else {
        Err(Failure::Input("Invalid turn reference."))
    }
}

fn chat_prompt(w: &Workspace, agent: &core::Terminal, text: &str) -> Result<String, ApiError> {
    if let (Some(vault), Some(key)) = (&w.vault, agent.launch_key())
        && secret_mask::mask(text) != text
        && let bots::Who::Bot(bot) = bots::of_launch(&*w.history.db()?, key).map_err(StoreError::from)?
    {
        return Ok(vault.chat_prompt(&bot.id, text));
    }
    Ok(text.to_owned())
}

/// The provider must see the reference to match an in-progress turn. Keep the journal's task text verbatim.
fn runtime_task(text: &str, reference: Option<&str>) -> Result<String, Failure> {
    match reference {
        Some(reference) => {
            validate_turn_reference(reference)?;
            let marked = format!("[SwarmHub turn {reference}]\n{text}");
            core::validate_task(&marked)?;
            Ok(marked)
        }
        None => Ok(text.to_owned()),
    }
}

#[cfg(test)]
#[test]
fn scoped_turn_keeps_the_journal_text_separate_from_the_runtime_input() {
    let reference = "ec7b6242-eed2-4d59-84a3-e8daa44c9f64";
    let task = "Review the changes";
    let message: Message = serde_json::from_value(json!({"text": task, "turn_reference": reference})).unwrap();
    let launch: Launch = serde_json::from_value(json!({"name": "bot", "template": "codex", "task": task,
        "turn_reference": reference})).unwrap();
    for (saved, scope) in [(&message.text, &message.turn_reference), (&launch.task, &launch.turn_reference)] {
        assert_eq!(saved, task);
        assert_eq!(runtime_task(saved, scope.as_deref()).unwrap(), format!("[SwarmHub turn {reference}]\n{task}"));
    }
    assert_eq!(runtime_task(task, None).unwrap(), task);
    assert!(runtime_task(task, Some("invalid")).is_err());
    assert!(runtime_task(&"a".repeat(16_384), Some(reference)).is_err());
    assert!(!message.queue_if_busy);
    let queued: Message = serde_json::from_value(json!({"text": task, "queue_if_busy": true})).unwrap();
    assert!(queued.queue_if_busy);
}

const STEER_OUTBOX_PREFIX: &str =
    "[URGENT MESSAGE FROM THE PERSON — pause/wrap up your current background step and answer this directly:]\n";

fn steering_bot_outbox_turn(
    history: &History,
    key: &str,
    core_id: &str,
    agent: &core::Terminal,
) -> Result<bool, StoreError> {
    let db = history.db()?;
    Ok(db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM bot_outbox o
             WHERE o.task = (
                 SELECT t.id FROM journal t
                 WHERE (t.launch_key = ?1 OR (t.core_id = ?2 AND t.address = ?3 AND t.created_ms = ?4))
                   AND t.kind = 'task' AND t.state != 'not_sent' AND t.text != ''
                   AND t.in_reply_to IS NULL AND t.thread_reply_token IS NULL
                 ORDER BY t.id DESC LIMIT 1
             )
         )",
        rusqlite::params![key, core_id, agent.address, agent.created_ms],
        |row| row.get(0),
    )?)
}

fn steer_runtime_text(text: &str, on_outbox_turn: bool) -> String {
    if !on_outbox_turn {
        return text.to_owned();
    }
    let prefixed = format!("{STEER_OUTBOX_PREFIX}{text}");
    if core::validate_task(&prefixed).is_ok() {
        prefixed
    } else {
        text.to_owned()
    }
}

enum SteerRecord {
    New(i64),
    /// This message already has a task, from an earlier steer or from the bot's queue.
    Known(i64),
}

/// The workspace keeps the message under this task; the client has nothing to send again.
fn steer_kept(task: i64) -> Response {
    Json(json!({"delivered":false,"queued":true,"task_id":task})).into_response()
}

#[allow(clippy::too_many_arguments)]
fn record_steer_task(
    w: &Workspace, arrival: tokio::time::Instant, client_id: Option<&str>, bot: Option<&str>,
    core_id: &str,
    agent: &core::Terminal,
    text: &str,
    files: &[groups::Upload],
    claim: &mut Option<bot_messages::SteerClaim>,
) -> Result<SteerRecord, StoreError> {
    let history = &w.history;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let mut db = history.db()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let (Some(bot), Some(client)) = (bot, client_id)
        && let Some(task) = bot_messages::known_task(&tx, bot, client)?
    {
        return Ok(SteerRecord::Known(task));
    }
    let id: i64 = tx.query_row(
        "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
         VALUES (?1, ?2, ?3, ?4, 'task', 'pending', ?5, 'steer', ?6)
         RETURNING id",
        rusqlite::params![
            core_id,
            agent.address,
            agent.created_ms,
            agent.display_name(),
            text,
            now_ms,
        ],
        |row| row.get(0),
    )?;
    for file in files {
        tx.execute(
            "INSERT INTO direct_task_files (task_id, name, data) VALUES (?1, ?2, ?3)",
            rusqlite::params![id, file.name, file.data.as_ref()],
        )?;
    }
    let status = fast_desk::TaskStatus::legacy(&tx, agent, id, true)?;
    let mut bound = None;
    if let Some(client) = client_id {
        tx.execute("UPDATE task_status SET client_id=?1 WHERE task=?2", rusqlite::params![client,id])?;
        // In the same transaction, so the queue admits this ID only once, whichever comes first.
        if let Some(bot) = bot {
            let steer = bot_messages::SteerClaim { bot: bot.to_owned(), client: client.to_owned(), task: id };
            steer.bind(&tx)?;
            bound = Some(steer);
        }
    }
    tx.commit()?;
    drop(db);
    *claim = bound;
    status.start(w, arrival, Some(agent));
    Ok(SteerRecord::New(id))
}

fn set_steer_task_state(history: &History, id: i64, state: &str) -> Result<(), StoreError> {
    let db = history.db()?;
    db.execute(
        "UPDATE journal SET state = ?1,
         client_message_id = CASE WHEN ?1='not_sent' THEN NULL ELSE client_message_id END
         WHERE id = ?2",
        rusqlite::params![state, id],
    )?;
    episodic_memory::task_delivered(&db, id, Some("steer"), state);
    Ok(())
}

fn finish_steer_task(
    history: &History,
    record: i64,
    outcome: Result<core::Delivery, Failure>,
) -> Result<core::Delivery, Failure> {
    match outcome {
        Ok(mut delivery) => {
            let state = if delivery.blocked_before_send {
                DeliveryState::NotSent
            } else if delivery.started == Some(false) {
                DeliveryState::StartNotObserved
            } else {
                DeliveryState::Sent
            };
            let saved = history
                .finish_state(record, state, Some("steer"), None)
                .map_err(|_| Failure::Uncertain)?;
            if delivery.started == Some(false) && saved == "sent" {
                delivery.started = Some(true);
            }
            Ok(delivery)
        }
        Err(error) => {
            let state = match error {
                Failure::Uncertain => DeliveryState::Unconfirmed,
                _ => DeliveryState::NotSent,
            };
            let _ = history.finish_state(record, state, Some("steer"), None);
            Err(error)
        }
    }
}

/// Checks whether a terminal whose `if:"working"` steer was rejected is still live and ready
/// for clean fallback delivery (idle/done, or falsely `working` due to a hanging background task).
async fn fallback_steerable_agent(
    w: &Workspace,
    address: &str,
    created: u64,
    key: &str,
) -> Option<core::Terminal> {
    let current = dispatch::structured::reconcile_terminal(
        &w.history,
        w.core.agent(address, created).await.ok()?,
    );
    current.require_live().ok()?;
    if current.launch_key() != Some(key) || current.uses_opencode_api() {
        return None;
    }
    if w.approvals.waits_on(key).unwrap_or(false) {
        return None;
    }
    match current.status.as_ref().map(|s| s.state.as_str()) {
        Some("idle" | "done") => Some(current),
        Some("working" | "running") => {
            (!bots::desk::effectively_working(w, &current).await).then_some(current)
        }
        _ => None,
    }
}

/// Delivers a fallback steer through the normal send path while updating the single already-recorded
/// steer journal row (no duplicate journal row, preserving `detail='steer'`).
async fn deliver_steer_fallback(
    w: &Workspace,
    agent: &core::Terminal,
    record: i64,
    prompt: String,
) -> Result<core::Delivery, Failure> {
    let written_at_ms = browser_box::person_wrote(&agent.display_name());
    browser_box::cancel_page_watch_for_agent(w, None, &agent.display_name(), written_at_ms);
    if let Some(key) = agent.launch_key() {
        let _ = w.history.set_active_task_from_journal(key, record);
    }
    let wait = if warm::starting(&w.history, agent) {
        warm::Wait::Queued
    } else {
        warm::Wait::Held
    };
    let outcome = w
        .send_to_agent_waiting(agent, prompt, None, Some(record), wait)
        .await;
    finish_steer_task(&w.history, record, outcome)
}

fn validate_steer_target(
    w: &Workspace,
    agent: &core::Terminal,
    core_id: &str,
    key: &str,
    expected_human_task: Option<i64>,
) -> Result<(), ApiError> {
    if agent.require_live().is_err() || agent.launch_key() != Some(key) {
        return Err(ApiError::Conflict("The intended turn is no longer available."));
    }
    if w.approvals.waits_on(key).unwrap_or(true)
        || agent.status.as_ref().is_some_and(|status| status.state == "blocked")
    {
        return Err(ApiError::Conflict("Waiting for approval or a terminal decision."));
    }
    if let Some(expected) = expected_human_task {
        let (task, _, kind) = bots::turn_guard::active_turn_kind(
            &*w.history.reader().map_err(StoreError::from)?, core_id, &agent.address, agent.created_ms, Some(key),
        ).map_err(StoreError::from)?;
        if task <= 0 || task != expected || kind != bots::turn_guard::ActiveTurnKind::Human
            || !match dispatch::structured::route(&w.history, agent, None)? {
                Some(direct) => direct.busy(agent).unwrap_or(false),
                None => agent.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "working" | "running")),
            }
        {
            return Err(ApiError::Conflict("The intended turn is no longer available."));
        }
    }
    Ok(())
}

/// Steers into the running turn. A message with a client ID is kept once it is recorded: what was certainly not
/// typed goes to the bot's queue, and what may have been typed is watched by the desk. Only a message no agent can
/// take (400) and a steer refused before it was recorded are given back to the client.
async fn steer_turn(w: Workspace, target: (String, u64), body: Steer, files: Vec<groups::Upload>) -> Result<Response, ApiError> {
    // A client that hangs up must not stop a steer half way: its message is then neither sent nor refused.
    tokio::spawn(async move {
        let raw = body.text.clone();
        let mut claim = None;
        let result = steer_once(w.clone(), target, body, files, &mut claim).await;
        match (claim, result) {
            (Some(claim), Err(error)) => keep_failed_steer(&w, &claim, &raw, error),
            (_, result) => result,
        }
    })
    .await
    .unwrap_or_else(|_| Err(Failure::Uncertain.into()))
}

/// Whether this refusal proves that nothing was typed into the agent.
fn steer_not_typed(error: &ApiError) -> bool {
    match error {
        ApiError::Recorded(error, _) => steer_not_typed(error),
        ApiError::Conflict(_) => true,
        ApiError::Core(error) => {
            error.output_unsettled() || matches!(delivery_failure(error).0, DeliveryState::NotSent)
        }
        _ => false,
    }
}

fn is_input_error(error: &ApiError) -> bool {
    match error {
        ApiError::Recorded(inner, _) => is_input_error(inner),
        // The message is fine, only its session ended: the bot's queue takes it.
        ApiError::Core(error @ Failure::Input(_)) => !error.not_running(),
        _ => false,
    }
}

#[cfg(test)]
#[test]
fn a_steer_into_an_ended_session_is_kept_for_the_bot_and_not_given_back() {
    let ended = ApiError::from(Failure::Input(core::NOT_RUNNING)).recorded(7);
    assert!(steer_not_typed(&ended));
    assert!(!is_input_error(&ended));
    assert!(is_input_error(&ApiError::from(Failure::Input("Invalid turn reference."))));
}

fn keep_failed_steer(
    w: &Workspace, claim: &bot_messages::SteerClaim, raw: &str, error: ApiError,
) -> Result<Response, ApiError> {
    if is_input_error(&error) {
        claim.release(&w.history)?;
        return Err(error);
    }
    if steer_not_typed(&error) {
        match claim.queue(w, raw) {
            Ok(Some(task)) => return Ok(steer_kept(task)),
            Ok(None) => {
                // Steer stayed `pending` (error before state transition): release key so fallback cannot be eaten.
                let _ = claim.release_if_pending(&w.history);
                return Err(error);
            }
            Err(_) => {
                let _ = claim.release_if_pending(&w.history);
                return Err(error);
            }
        }
    }
    if claim.watch(&w.history, raw).unwrap_or(false) {
        return Ok(steer_kept(claim.task));
    }
    let _ = claim.release_if_pending(&w.history);
    Err(error)
}

async fn steer_once(
    w: Workspace, (address, created): (String, u64), body: Steer, files: Vec<groups::Upload>,
    claim: &mut Option<bot_messages::SteerClaim>,
) -> Result<Response, ApiError> {
    let arrival = tokio::time::Instant::now();
    core::validate_task(&body.text)?;
    validate_turn_reference(&body.reference)?;
    let client_id = body.client_message_id.as_deref().map(str::trim);
    if client_id.is_some_and(|id| id.is_empty() || id.chars().count() > 128) {
        return Err(Failure::Input("client_message_id must contain 1 to 128 characters.").into());
    }
    let (core_id, takes_files) = session_host(&w, &address, created, Some(&body.expected_core)).await?;
    if body.expected_core != core_id || (!files.is_empty() && !takes_files) {
        return Err(ApiError::Conflict("The selected workspace cannot receive this follow-up."));
    }
    let agent = messaged_agent(&w, &address, created).await?;
    let was_holder = agent.is_holder();
    let key = agent.launch_key().ok_or(ApiError::Conflict("No steerable session."))?;
    validate_steer_target(&w, &agent, &core_id, key, body.expected_human_task)?;
    let reviewed = bot_agent_settings::delivery(&w, &agent, Some(&core_id), None)?;
    let text = chat_prompt(&w, &agent, &body.text)?;
    let text = stage_message(&w, &agent, &core_id, &text, &files).await?;
    core::validate_task(&text)?;
    // A holder session has only its structured route, so what its template runs is not asked.
    let is_codex = if reviewed.is_none() && !agent.is_holder() {
        let templates = w.core.templates().await.unwrap_or_default();
        let catalog = runtimes::Catalog::load(w.history.file());
        codex_agent::stream::has_socket(w.history.file(), key)
            || agent.template.as_deref()
                .and_then(|name| templates.iter().find(|t| t.name == name))
                .is_some_and(|t| catalog.is_codex(t))
    } else {
        false
    };
    if reviewed.is_none()
        && !is_codex
        && (antigravity_agent::artifact_footer(&agent) || antigravity_agent::working(&agent))
    {
        antigravity_agent::recover_footer_if_free(&w, &agent).await;
    }

    let on_outbox_turn = steering_bot_outbox_turn(&w.history, key, &core_id, &agent)?;
    let mut prompt = steer_runtime_text(&text, on_outbox_turn);
    let mut steer_bot_id: Option<String> = None;
    if let Ok(db) = w.history.db()
        && let Ok(bots::Who::Bot(bot)) = bots::of_launch(&db, key)
    {
        if let Ok(playbook) = bots::playbooks::match_turn(&db, &bot.id, &body.text, &[]) {
            bots::playbooks::prepend(&mut prompt, &playbook, 0);
        }
        steer_bot_id = Some(bot.id);
    }
    let masked = secret_mask::mask(&body.text);

    // Staging, runtime discovery and the gate wait can all outlive the intended turn.
    // Keep the gate through dispatch, including socket-based Codex steers.
    let _turn = task_turn(&w, &address, created).await;
    let refreshed = if was_holder {
        holder_messaged_agent(&w, &address, created).await
    } else {
        messaged_agent(&w, &address, created).await
    };
    let agent = match refreshed {
        Err(ApiError::Core(Failure::Missing)) => return Err(ApiError::Conflict("The intended turn is no longer available.")),
        result => result?,
    };
    validate_steer_target(&w, &agent, &core_id, key, body.expected_human_task)?;
    if let Some(role) = reviewed {
        bot_agent_settings::delivery(&w, &agent, Some(&core_id), Some(&role.bot))?;
        let record = match record_steer_task(
            &w, arrival, client_id, steer_bot_id.as_deref(), &core_id, &agent, &masked, &files, claim,
        )? {
            SteerRecord::New(record) => record,
            SteerRecord::Known(task) => return Ok(steer_kept(task)),
        };
        let (prompt, tracked_bot) =
            track_person_delivery(&w.history, steer_bot_id.as_deref(), record, &body.text, prompt);
        let sent = match w.core.send_reviewed(&role, &agent, &prompt, Some("working")).await {
            Ok(delivery) => {
                if delivery.started == Some(true) {
                    fast_desk::steer_accepted(&w.history, record);
                }
                Ok(delivery)
            }
            Err(Failure::Rejected(kind, _)) if kind == "status_mismatch" && body.expected_human_task.is_none() => {
                match w.core.agent(&address, created).await {
                    Ok(current)
                        if current.require_live().is_ok()
                            && current.launch_key() == Some(key)
                            && current
                                .status
                                .as_ref()
                                .is_some_and(|s| matches!(s.state.as_str(), "idle" | "done"))
                            && !w.approvals.waits_on(key).unwrap_or(false) =>
                    {
                        w.core.send_reviewed(&role, &current, &prompt, None).await
                    }
                    _ => Err(Failure::Rejected(
                        kind,
                        "The intended turn is no longer available.".into(),
                    )),
                }
            }
            Err(err) => Err(err),
        };
        if let Some(window) = held_by_window(&sent)
            && let Some(held) = hold_steer(&w, &core_id, &agent, key, record, &text, &body.text, !files.is_empty(), &window)
        {
            return Ok(held);
        }
        let delivery = match finish_steer_task(&w.history, record, sent) {
            Ok(delivery) => delivery,
            Err(err) => {
                rollback_person_delivery(&w.history, tracked_bot.as_deref(), record);
                return Err(err.into());
            }
        };
        if let Some(ref window) = delivery.blocked_window {
            bots::desk::note_blocked_window_for_launch(
                &w.history,
                key,
                &agent.address,
                window,
                Some((record, false)),
                None,
            );
        }
        let delivered = delivery.started != Some(false);
        if !delivered {
            rollback_person_delivery(&w.history, tracked_bot.as_deref(), record);
        }
        if let Ok(db) = w.history.db() {
            let _ = bots::rules::note_person_steer(&db, key);
            if delivered {
                mirror_person_message_for_launch(&db, key, record, &body.text, !files.is_empty());
            }
        }
        if !delivered && watch_steer(&w, claim.as_ref(), &body.text) {
            return Ok(steer_kept(record));
        }
        return Ok(Json(json!({"delivered":delivered,"task_id":record})).into_response());
    }
    if let Some(mut transport) = dispatch::structured::route(&w.history, &agent, None)? {
        let record = match record_steer_task(
            &w, arrival, client_id, steer_bot_id.as_deref(), &core_id, &agent, &masked, &files, claim,
        )? {
            SteerRecord::New(record) => record,
            SteerRecord::Known(task) => return Ok(steer_kept(task)),
        };
        if !transport.protocol.steers() {
            // No steer over ACP or a Claude stream. Queue against the exact session, never a successor bot.
            // Store raw `&text` (not playbook-prefixed `&prompt`) because `deliver_person`
            // injects Standing Rules / matched playbooks at dequeue time via `warm::send`.
            if let Err(error) = w.history.enqueue_person_pending_with_triage(
                None, &core_id, &agent, record, &text, false,
            ) {
                set_steer_task_state(&w.history, record, "not_sent")?;
                return Err(ApiError::Storage(error).recorded(record));
            }
            if let Ok(db) = w.history.db() {
                mirror_person_message_for_launch(&db, key, record, &body.text, !files.is_empty());
            }
            return Ok(Json(json!({"delivered":false,"queued":true,"task_id":record})).into_response());
        }
        transport.task = Some(record);
        transport.reference = Some(body.reference.clone());
        let (prompt, tracked_bot) =
            track_person_delivery(&w.history, steer_bot_id.as_deref(), record, &body.text, prompt);
        let result = transport.steer(&agent, &prompt).await.map(|s| s.delivery);
        let delivery = match finish_steer_task(&w.history, record, result) {
            Ok(delivery) => delivery,
            Err(err) => {
                rollback_person_delivery(&w.history, tracked_bot.as_deref(), record);
                return Err(err.into());
            }
        };
        if delivery.started == Some(false) {
            rollback_person_delivery(&w.history, tracked_bot.as_deref(), record);
        }
        fast_desk::steer_accepted(&w.history, record);
        if let Ok(db) = w.history.db() {
            let _ = bots::rules::note_person_steer(&db, key);
            if delivery.started != Some(false) {
                mirror_person_message_for_launch(&db, key, record, &body.text, !files.is_empty());
            }
        }
        return Ok(Json(json!({"delivered":true,"task_id":record})).into_response());
    }
    if is_codex {
        let record = match record_steer_task(
            &w, arrival, client_id, steer_bot_id.as_deref(), &core_id, &agent, &masked, &files, claim,
        )? {
            SteerRecord::New(record) => record,
            SteerRecord::Known(task) => return Ok(steer_kept(task)),
        };
        let (prompt, tracked_bot) =
            track_person_delivery(&w.history, steer_bot_id.as_deref(), record, &body.text, prompt);
        if let Err(err) = codex_agent::stream::steer(w.history.file(), key, &body.reference, &prompt).await {
            let _ = set_steer_task_state(&w.history, record, "not_sent");
            rollback_person_delivery(&w.history, tracked_bot.as_deref(), record);
            return Err(err.into());
        }
        set_steer_task_state(&w.history, record, "sent")?;
        fast_desk::steer_accepted(&w.history, record);
        if let Ok(db) = w.history.db() {
            let _ = bots::rules::note_person_steer(&db, key);
            mirror_person_message_for_launch(&db, key, record, &body.text, !files.is_empty());
        }
        return Ok(Json(json!({"delivered":true,"task_id":record})).into_response());
    }
    if agent.uses_opencode_api() {
        return Err(ApiError::Conflict("No steerable session."));
    }
    let status_state = agent.status.as_ref().map(|s| s.state.as_str());
    let can_steer_working = matches!(status_state, Some("working" | "running"));
    let can_fallback_idle = body.expected_human_task.is_none() && matches!(status_state, Some("idle" | "done"));
    if !can_steer_working && !can_fallback_idle {
        return Err(ApiError::Conflict("The intended turn is no longer available."));
    }

    let record = match record_steer_task(
        &w, arrival, client_id, steer_bot_id.as_deref(), &core_id, &agent, &masked, &files, claim,
    )? {
        SteerRecord::New(record) => record,
        SteerRecord::Known(task) => return Ok(steer_kept(task)),
    };
    let (prompt, tracked_bot) =
        track_person_delivery(&w.history, steer_bot_id.as_deref(), record, &body.text, prompt);
    // The fallback's normal send path adds rules and playbooks itself, so it gets the original text
    // with the tag only. Tracking the same record again returns the same todo.
    let (fallback_text, _) =
        track_person_delivery(&w.history, steer_bot_id.as_deref(), record, &body.text, text.clone());
    let outcome: Result<core::Delivery, Failure> = if can_steer_working {
        let probe = antigravity_agent::Dispatch::begin(&w.history, &agent, Some(record), &prompt);
        match w.core.steer(&agent, &prompt).await {
            Ok(sent) => {
                // Guard A: verify steer submission so pasted text is never left stranded in `>`
                // or swallowed on an idle-with-background-tasks screen.
                let observed = || probe.as_ref().is_some_and(|p| p.observed(&w.history));
                let mut recovered = w
                    .core
                    .recover_send(&agent, &prompt, &text, sent, observed, |_| true)
                    .await;
                if let Ok(delivery) = &mut recovered
                    && delivery.started == Some(false)
                    && observed()
                {
                    delivery.started = Some(true);
                }
                if recovered.as_ref().is_ok_and(|d| d.started == Some(true)) {
                    fast_desk::steer_accepted(&w.history, record);
                }
                finish_steer_task(&w.history, record, recovered)
            }
            Err(Failure::Rejected(kind, why)) if kind == "blocked" => {
                Err(Failure::Rejected(kind, why))
            }
            Err(Failure::Rejected(_, _)) if body.expected_human_task.is_none() => {
                // Guard B: `if:"working"` rejected (409 / status_mismatch race). If the terminal
                // is still live and idle (or idle with hanging background tasks), fall back to
                // normal delivery using the same recorded journal row instead of dropping the steer.
                match fallback_steerable_agent(&w, &address, created, key).await {
                    Some(current) => deliver_steer_fallback(&w, &current, record, fallback_text).await,
                    None => {
                        let _ = set_steer_task_state(&w.history, record, "not_sent");
                        rollback_person_delivery(&w.history, tracked_bot.as_deref(), record);
                        return Err(ApiError::Conflict("The intended turn is no longer available."));
                    }
                }
            }
            Err(other) => finish_steer_task(&w.history, record, Err(other)),
        }
    } else {
        // Guard B: terminal is already live and idle/done; deliver via the normal send path
        // using this single recorded journal task row instead of dropping the user's steer.
        deliver_steer_fallback(&w, &agent, record, fallback_text).await
    };

    if let Some(window) = held_by_window(&outcome)
        && let Some(held) = hold_steer(&w, &core_id, &agent, key, record, &text, &body.text, !files.is_empty(), &window)
    {
        return Ok(held);
    }
    let delivery = match outcome {
        Ok(delivery) => delivery,
        Err(err) => {
            // The queue could not take it either, so the person sees it as not sent.
            if matches!(&err, Failure::Rejected(kind, _) if kind == "blocked") {
                let _ = set_steer_task_state(&w.history, record, "not_sent");
            }
            rollback_person_delivery(&w.history, tracked_bot.as_deref(), record);
            return Err(err.into());
        }
    };
    if let Some(ref window) = delivery.blocked_window {
        bots::desk::note_blocked_window_for_launch(
            &w.history,
            key,
            &agent.address,
            window,
            Some((record, false)),
            None,
        );
    }
    let delivered = delivery.started != Some(false);
    if !delivered {
        // Without a client ID nothing delivers it later: the person sees it as not started and sends it again.
        rollback_person_delivery(&w.history, tracked_bot.as_deref(), record);
    }
    if let Ok(db) = w.history.db() {
        let _ = bots::rules::note_person_steer(&db, key);
        if delivered {
            mirror_person_message_for_launch(&db, key, record, &body.text, !files.is_empty());
        }
    }
    if !delivered && watch_steer(&w, claim.as_ref(), &body.text) {
        return Ok(steer_kept(record));
    }
    Ok(Json(json!({"delivered":delivered,"task_id":record})).into_response())
}

fn watch_steer(w: &Workspace, claim: Option<&bot_messages::SteerClaim>, raw: &str) -> bool {
    claim.is_some_and(|claim| claim.watch(&w.history, raw).unwrap_or(false))
}

/// A steer that met no message box waits in the queue of its session instead of being given back.
#[allow(clippy::too_many_arguments)]
fn hold_steer(
    w: &Workspace,
    core_id: &str,
    agent: &core::Terminal,
    key: &str,
    record: i64,
    text: &str,
    shown: &str,
    has_files: bool,
    window: &core::BlockedWindow,
) -> Option<Response> {
    hold_for_window(w, core_id, agent, record, text, Some(window))?;
    if let Ok(db) = w.history.db() {
        mirror_person_message_for_launch(&db, key, record, shown, has_files);
    }
    Some(Json(json!({"delivered":false,"queued":true,"task_id":record})).into_response())
}

fn track_person_delivery(
    history: &History,
    bot_id: Option<&str>,
    task_id: i64,
    raw_text: &str,
    prompt: String,
) -> (String, Option<String>) {
    let Some(bot_id) = bot_id else {
        return (prompt, None);
    };
    let tracked = history.db().ok().and_then(|db| {
        let (id, _) = bots::todo_autotrack::track_person_task(&db, bot_id, task_id, raw_text, history::now())
            .ok()
            .flatten()?;
        Some((id, bots::todo_autotrack::has_raw_title(&db, id).unwrap_or(false)))
    });
    if let Some((todo_id, raw_title)) = tracked {
        (
            bots::todo_autotrack::append_person_tag(&prompt, todo_id, raw_title, |_| true),
            Some(bot_id.to_owned()),
        )
    } else {
        (prompt, None)
    }
}

fn rollback_person_delivery(history: &History, bot_id: Option<&str>, task_id: i64) {
    if let Some(bot_id) = bot_id
        && let Ok(db) = history.db()
    {
        let _ = bots::todo_autotrack::rollback_person_task(&db, bot_id, task_id);
    }
}

fn mirror_person_message_for_launch(
    db: &rusqlite::Connection,
    launch_key: &str,
    record: i64,
    text: &str,
    has_files: bool,
) {
    let at_ms: i64 = db
        .query_row("SELECT at_ms FROM journal WHERE id=?1", [record], |r| r.get(0))
        .unwrap_or_else(|_| history::now());
    let _ = bots::rules::record_person_message_for_launch(db, launch_key, record, text, at_ms, has_files);
}

async fn send_message(
    w: Workspace,
    id: String,
    created: u64,
    mut body: Message,
    files: Vec<groups::Upload>,
) -> Result<Response, ApiError> {
    if body.queue_only {
        return Err(Failure::Input("Send queue-only messages to the bot message endpoint.").into());
    }
    if body.requested_model.is_some() || body.requested_template.is_some() || body.legacy_task_id.is_some() || body.legacy_created_ms.is_some() || body.reconcile_only {
        return Err(Failure::Input("Send model selections to the bot message endpoint.").into());
    }
    let Some(key) = body.client_message_id.as_deref() else {
        return send_message_inner(w, id, created, body, files).await;
    };
    let key = key.trim();
    if key.is_empty() || key.chars().count() > 128 {
        return Err(Failure::Input("client_message_id must contain 1 to 128 characters.").into());
    }
    body.client_message_id = Some(key.to_owned());
    // An HTTP disconnect must not cancel delivery after the journal claims the ID.
    tokio::spawn(send_message_inner(w, id, created, body, files))
        .await.map_err(|_| Failure::Uncertain)?
}

/// The bot whose session this was, also when the session is gone.
fn session_bot(history: &History, address: &str, created: u64) -> Option<String> {
    let db = history.reader().ok()?;
    let key: String = db
        .query_row(
            "SELECT launch_key FROM journal WHERE address=?1 AND created_ms=?2 AND launch_key IS NOT NULL
             ORDER BY id DESC LIMIT 1",
            rusqlite::params![address, created],
            |row| row.get(0),
        )
        .ok()?;
    match bots::of_launch(&db, &key) {
        Ok(bots::Who::Bot(bot)) => Some(bot.id),
        _ => None,
    }
}

async fn send_message_inner(
    w: Workspace,
    id: String,
    created: u64,
    mut body: Message,
    files: Vec<groups::Upload>,
) -> Result<Response, ApiError> {
    let arrival = tokio::time::Instant::now();
    core::validate_task(&body.text)?;
    let (session_core, takes_files) = session_host(&w, &id, created, body.expected_core.as_deref()).await?;
    const CHANGED: ApiError = ApiError::Conflict("Herdr Core changed. The task was not sent.");
    if body
        .expected_core
        .as_ref()
        .is_some_and(|core| core != &session_core)
    {
        return Err(CHANGED);
    }
    let admission = body.client_message_id.as_deref().map(|key| MessageAdmission::new(&w, &id, created, key));
    let _admitted = if let (Some(admission), Some(key)) = (&admission, body.client_message_id.as_deref()) {
        let gate = admission.lock().await;
        let core = session_core.clone();
        let address = id.clone();
        let key = key.to_owned();
        // An earlier POST may have succeeded and lost its response. Only a
        // successful lookup can rule out a receipt for this key.
        let receipt = history_http::before_message(&w.history, move |db| {
            History::message_receipt(db, &core, &address, created, &key)
        }).await.map_err(|_| Failure::Uncertain)?;
        if let Some(receipt) = receipt {
            return Ok(duplicate_message_receipt(receipt));
        }
        Some(gate)
    } else {
        None
    };
    if !files.is_empty() && (!takes_files || body.text.len() > 12 * 1024) {
        return Err(Failure::Input(
            "Attachments require file staging support and a task of 12 KiB or less.",
        )
        .into());
    }
    let found = messaged_agent(&w, &id, created).await;
    let ended = match &found {
        Ok(agent) => agent.require_live().is_err(),
        Err(error) => matches!(error, ApiError::Core(Failure::Missing))
            || matches!(error, ApiError::Core(Failure::Rejected(kind, _)) if kind == "not_found"),
    };
    // The session ended, its bot did not. Without an ID of its own a repeated message could not be recognized.
    if ended
        && body.client_message_id.is_some()
        && let Some(bot) = session_bot(&w.history, &id, created)
    {
        body.expected_core = None;
        return bot_messages::admit_for_next_session(&w, &bot, body, &files, arrival).map(bot_messages::accepted);
    }
    let agent = found?;
    agent.require_live()?;
    let quote = if let Some(target) = body.reply_to {
        if target.core != session_core {
            return Err(ApiError::NotFound);
        }
        if body.text.len() > 14 * 1024 {
            return Err(Failure::Input(
                "Keep a reply under 14 KiB so there is room for the quoted message.",
            )
            .into());
        }
        let address = id.clone();
        let quote = history_http::before_message(&w.history, move |db| {
            History::direct_reply_quote(db, &target.core, &address, created, target.id)
        }).await?;
        Some(quote.ok_or(ApiError::NotFound)?)
    } else {
        None
    };
    bot_agent_settings::delivery(&w, &agent, Some(&session_core), None)?;
    let text = chat_prompt(&w, &agent, &body.text)?;
    let task = runtime_task(&text, body.turn_reference.as_deref())?;
    const INTRO: &str = "The user is replying to this excerpt from your earlier message (a JSON string for context):";
    let base = quote
        .as_ref()
        .map(|quote| format!("{INTRO}\n{}\n\nCurrent task:\n{}", json!(quote.text), task))
        .unwrap_or(task);
    let instruction = (quote.is_some() && agent.launch_key().is_some())
        .then(|| std::env::current_exe().ok())
        .flatten()
        .and_then(|exe| exe.into_os_string().into_string().ok())
        .filter(|exe| !exe.chars().any(char::is_control))
        .map(|exe| format!(
            " To post one answer in this thread, pipe only the answer text into this command (leave the token out of your answer): {} thread-reply ",
            agent::shell_quote(&exe)
        ))
        .filter(|instruction| base.len() + instruction.len() + 32 <= core::MAX_TASK_BYTES);
    core::validate_task(&base)?;
    // Keep both the raw value and any temporary Vault reference out of history.
    let attempt = w.history.start_message(
        &session_core,
        &agent,
        &secret_mask::mask(&body.text),
        quote.as_ref(),
        instruction.is_some(),
        &files,
        body.client_message_id.as_deref(),
    ).await.map_err(|error| ApiError::Journal(history_http::Error::writing(error)))?
        .ok_or(ApiError::Journal(history_http::Error::AdmissionBusy))?;
    let (record, token) = match attempt {
        history::MessageAdmission::Existing(receipt) => return Ok(duplicate_message_receipt(receipt)),
        history::MessageAdmission::New(record, token) => (record, token),
    };
    if files.is_empty() && bots::quota_fallback::is_choice(&body.text)
        && let Some(key) = agent.launch_key()
        && bots::write(&w.history, |ctx| {
            let bots::Who::Bot(bot) = bots::of_launch(ctx.db, key)? else { return Ok(false) };
            if !bots::quota_fallback::answer(ctx.db, ctx.now, &bot.id, &body.text, quote.as_ref().map(|q| q.id))? {
                return Ok(false);
            }
            ctx.db.execute("UPDATE journal SET state='sent',detail='quota_choice' WHERE id=?1", [record])?;
            let _ = bots::rules::record_person_message_for_launch(ctx.db, key, record, &body.text, ctx.now, false);
            Ok(true)
        })?
    {
        bots::desk::kick();
        return message_receipt(record, Ok(core::Delivery::default()));
    }
    fast_desk::TaskStatus::resume(&w, record, arrival, &agent);
    // Only the winning admission may upload files. A refused or duplicate POST
    // must leave no terminal copies, even when the client retries the whole body.
    let mut prompt = if files.is_empty() {
        base
    } else {
        let staged = stage_message(&w, &agent, &session_core, &base, &files).await
            .and_then(|prompt| {
                core::validate_task(&prompt)?;
                Ok(prompt)
            });
        match staged {
            Ok(prompt) => prompt,
            Err(error) => {
                w.history.finish(
                    record, DeliveryState::NotSent, Some("The workspace could not prepare the message."), None,
                ).map_err(ApiError::Storage)?;
                return Err(error.recorded(record));
            }
        }
    };
    // The person asked this agent for something: a bot may take its browser back from a take-over.
    let written_at_ms = browser_box::person_wrote(&agent.display_name());
    browser_box::cancel_page_watch_for_agent(&w, None, &agent.display_name(), written_at_ms);
    if let (Some(instruction), Some(token)) = (instruction, token)
        && prompt.len() + instruction.len() + token.len() <= core::MAX_TASK_BYTES
    {
        prompt.insert_str(INTRO.len(), &format!("{instruction}{token}"));
    }
    let (bot_id, bot_launch_key) = w.history.reader().ok().and_then(|db| {
        // A terminal can lose its launch label while the journal still knows its owner.
        let key: String = if let Some(key) = agent.launch_key() {
            key.to_owned()
        } else {
            db.query_row(
                "SELECT launch_key FROM journal WHERE agent=?1 AND core_id=?2
                 AND address=?3 AND created_ms=?4 AND launch_key IS NOT NULL AND state!='not_sent'
                 ORDER BY id DESC LIMIT 1",
                rusqlite::params![agent.display_name(), session_core, agent.address, agent.created_ms],
                |row| row.get(0),
            ).ok()?
        };
        let bot_id = match bots::of_launch(&db, &key).ok()? {
            bots::Who::Bot(bot) => Some(bot.id),
            _ => None,
        };
        if agent.launch_key().is_none() && !(body.queue_if_busy || body.async_accept) {
            return Some((None, Some(key)));
        }
        Some((bot_id, Some(key)))
    }).unwrap_or((None, None));
    if let Some(ref bid) = bot_id
        && let Ok(db) = w.history.db()
    {
        let _ = bots::missions::reset_backoff(&db, bid, history::now());
    }
    let has_files = !files.is_empty();
    if bot_id.is_some() {
        let tag = format!("[SwarmHub message #{record}]\n");
        if prompt.len() + tag.len() <= core::MAX_TASK_BYTES {
            prompt.insert_str(0, &tag);
        }
    }
    if body.queue_if_busy || body.async_accept {
        let agent_busy = agent
            .status
            .as_ref()
            .is_some_and(|s| s.state == "blocked")
            || bots::desk::effectively_working(&w, &agent).await
            || agent
                .launch_key()
                .is_some_and(|key| w.approvals.waits_on(key).unwrap_or(true));
        let has_pending = w.history.db().is_ok_and(|db| {
            let _ = History::expire_stale_person_pending(&db);
            History::has_person_pending_for_session(
                &db,
                bot_id.as_deref(),
                &session_core,
                &agent.address,
                agent.created_ms,
            )
            .unwrap_or(false)
        });
        if agent_busy || has_pending || body.async_accept {
            if let Err(err) = w.history.enqueue_person_pending_with_triage(
                bot_id.as_deref(),
                &session_core,
                &agent,
                record,
                &prompt,
                false,
            ) {
                let _ = w.history.finish(
                    record,
                    DeliveryState::NotSent,
                    Some("The workspace could not queue the message."),
                    None,
                );
                return Err(ApiError::Storage(err).recorded(record));
            }
            if let Some(ref key) = bot_launch_key
                && let Ok(db) = w.history.db()
            {
                mirror_person_message_for_launch(&db, key, record, &body.text, has_files);
            }
            // ACK generation never owns preemption or delivery.
            if agent_busy && let Some(bot_id) = bot_id.clone() {
                let core_id = session_core.clone();
                let w_preempt = w.clone();
                tokio::spawn(async move {
                    if !w_preempt.history.release_fast_desk_preemption(record).unwrap_or(false) {
                        return;
                    }
                    // Antigravity's delayed interrupt needs a launch label to revalidate the turn.
                    if antigravity_agent::working(&agent) && agent.launch_key().is_some() {
                        bots::turn_guard::preempt_antigravity_background_turn(
                            &w_preempt, &core_id, &bot_id, &agent,
                        ).await;
                    } else {
                        let _ = bots::turn_guard::preempt_background_turn_if_working(
                            &w_preempt, &core_id, &agent,
                        ).await;
                    }
                });
            }
            if body.async_accept && !agent_busy && !has_pending {
                bots::desk::dispatch_person_now(
                    w.clone(),
                    bot_id,
                    session_core.clone(),
                    id.clone(),
                    created as i64,
                );
            }
            bots::desk::kick();
            if body.async_accept {
                return Ok(bot_messages::accepted(record));
            }
            let payload = json!({"task_id": record, "queued": true, "priority": "person"});
            return Ok((StatusCode::ACCEPTED, Json(payload)).into_response());
        }
    }
    // The journal keeps the person's own words; a bot's agent is typed the person's message first with any waiting quiet tells below a separator.
    let base_prompt = prompt.clone();
    let (prompt, riding) = bots::desk::with_person_riders_for_task(&w.history, &agent, Some(record), prompt);
    let queued = warm::starting(&w.history, &agent);
    if queued && body.client_message_id.is_some() {
        // Keep the 202 receipt even after the warm agent becomes ready.
        if let Err(error) = w.history.mark_warm_message_queued(record) {
            let _ = w.history.finish(record, DeliveryState::NotSent, None, None);
            return Err(ApiError::Storage(error).recorded(record));
        }
    }
    if queued
        && let Some(ref key) = bot_launch_key
        && let Ok(db) = w.history.db()
    {
        mirror_person_message_for_launch(&db, key, record, &body.text, has_files);
    }
    let (prompt, tracked_bot) =
        track_person_delivery(&w.history, bot_id.as_deref(), record, &body.text, prompt);
    enum DirectOutcome {
        Sent(core::Delivery),
        Queued,
    }
    let person_text = body.text;
    let core_id = session_core.clone();
    let action = tokio::spawn(async move {
        let _turn = task_turn(&w, &agent.address, agent.created_ms).await;
        let wait = if queued {
            warm::Wait::Queued
        } else {
            warm::Wait::Held
        };
        let enqueue_for_blocked = |window: Option<&core::BlockedWindow>| -> bool {
            bots::desk::release_person_riders(&w.history, &riding);
            if w.history
                .enqueue_person_pending_with_triage(
                    bot_id.as_deref(),
                    &core_id,
                    &agent,
                    record,
                    &base_prompt,
                    false,
                )
                .is_err()
            {
                return false;
            }
            if let Ok(db) = w.history.db() {
                // Without a window it only waits behind an earlier message, like any other queued one.
                if let Some(window) = window {
                    let _ = db.execute(
                        "UPDATE journal SET detail=?2 WHERE id=?1 AND state='pending'",
                        rusqlite::params![record, bots::desk::wait_for(window)],
                    );
                }
                if !queued
                    && let Some(ref key) = bot_launch_key
                {
                    mirror_person_message_for_launch(&db, key, record, &person_text, has_files);
                }
            }
            if let Some(window) = window
                && let Some(ref key) = bot_launch_key
            {
                bots::desk::note_blocked_window_for_launch(
                    &w.history,
                    key,
                    &agent.address,
                    window,
                    Some((record, true)),
                    None,
                );
            }
            bots::desk::kick();
            true
        };
        // Preserve FIFO order behind any already-pending person message (e.g. from an earlier
        // blocked-window send) so a second direct message never overtakes the first.
        let already_pending = w.history.db().is_ok_and(|db| {
            let _ = History::expire_stale_person_pending(&db);
            History::has_person_pending_for_session(
                &db,
                bot_id.as_deref(),
                &core_id,
                &agent.address,
                agent.created_ms,
            )
            .unwrap_or(false)
        });
        if already_pending {
            let probed = if let Some(ref key) = bot_launch_key
                && bots::desk::has_blocked_window(&w.history, key)
            {
                w.probe_blocked_window(&agent).await.unwrap_or(Some(core::BlockedWindow::Unreadable))
            } else {
                None
            };
            if enqueue_for_blocked(probed.as_ref()) {
                return Ok(DirectOutcome::Queued);
            }
        }
        if let Some(ref key) = bot_launch_key
            && bots::desk::has_blocked_window(&w.history, key)
        {
            match w.probe_blocked_window(&agent).await {
                Ok(Some(window)) => {
                    if enqueue_for_blocked(Some(&window)) {
                        return Ok(DirectOutcome::Queued);
                    }
                }
                Ok(None) => bots::desk::clear_blocked_window(&w.history, key),
                Err(()) => {
                    if enqueue_for_blocked(Some(&core::BlockedWindow::Unreadable)) {
                        return Ok(DirectOutcome::Queued);
                    }
                }
            }
        }
        let previous_active = agent.launch_key().and_then(|key| {
            w.history.db().ok().and_then(|db| {
                db.query_row(
                    "SELECT task_id,is_user,dispatched_ms FROM session_active_task WHERE launch_key=?1",
                    [key],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                )
                .ok()
            })
        });
        if let Some(key) = agent.launch_key() {
            let _ = w.history.set_active_task_from_journal(key, record);
        }
        let outcome = w
            .send_to_agent_waiting_with_riders(&agent, prompt, None, Some(record), wait, riding.clone())
            .await;
        if let Ok(ref delivery) = outcome
            && delivery.blocked_before_send
            && let Some(ref window) = delivery.blocked_window
        {
            if let Some(key) = agent.launch_key()
                && let Ok(db) = w.history.db()
            {
                if let Some((prev_task, is_user, dispatched)) = previous_active {
                    let _ = db.execute(
                        "UPDATE session_active_task SET task_id=?3,is_user=?4,dispatched_ms=?5
                         WHERE launch_key=?1 AND task_id=?2",
                        rusqlite::params![key, record, prev_task, is_user, dispatched],
                    );
                } else {
                    let _ = db.execute(
                        "DELETE FROM session_active_task WHERE launch_key=?1 AND task_id=?2",
                        rusqlite::params![key, record],
                    );
                }
            }
            if enqueue_for_blocked(Some(window)) {
                return Ok(DirectOutcome::Queued);
            }
        }
        // The session ended before it took the message. The desk gives it to the bot's next session.
        if let Err(ref error) = outcome
            && bot_id.is_some()
            && agent.is_holder()
            && bots::desk::ended_unsent(&w, &agent, error).await
            && enqueue_for_blocked(None)
        {
            return Ok(DirectOutcome::Queued);
        }
        let sent = finish_task(&w.history, record, outcome);
        if let Ok(ref delivery) = sent
            && let Some(ref window) = delivery.blocked_window
            && let Some(ref key) = bot_launch_key
        {
            bots::desk::note_blocked_window_for_launch(
                &w.history,
                key,
                &agent.address,
                window,
                Some((record, false)),
                None,
            );
        }
        if sent.is_ok() {
            bots::desk::person_rode(&w.history, &riding, record);
            if !queued
                && let Some(ref key) = bot_launch_key
                && let Ok(db) = w.history.db()
            {
                mirror_person_message_for_launch(&db, key, record, &person_text, has_files);
            }
        } else {
            rollback_person_delivery(&w.history, tracked_bot.as_deref(), record);
            if !riding.is_empty() {
                bots::desk::settle_person_riders(&w.history);
            }
            if queued
                && let Ok(db) = w.history.db()
            {
                let _ = bots::rules::delete_person_message(&db, record);
            }
        }
        sent.map(DirectOutcome::Sent)
    });
    if queued {
        return Ok((
            StatusCode::ACCEPTED,
            Json(json!({"task_id":record,"status":null,"started":null,"queued":true})),
        ).into_response());
    }
    match action.await.unwrap_or(Err(Failure::Uncertain)) {
        Ok(DirectOutcome::Queued) => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"task_id": record, "queued": true, "priority": "person"})),
        )
            .into_response()),
        Ok(DirectOutcome::Sent(delivery)) => message_receipt(record, Ok(delivery)),
        Err(err) => message_receipt(record, Err(err)),
    }
}

fn duplicate_message_receipt(receipt: history::MessageReceipt) -> Response {
    Json(json!({
        "delivered": true,
        "task_id": receipt.task_id,
        "queued": receipt.queued,
        "priority": receipt.priority,
        "deduplicated": true,
    })).into_response()
}

fn message_receipt(record: i64, outcome: Result<core::Delivery, Failure>) -> Result<Response, ApiError> {
    #[derive(serde::Serialize)]
    struct MessageReceipt {
        task_id: i64,
        #[serde(flatten)]
        delivery: core::Delivery,
    }
    let delivery = outcome.map_err(|error| ApiError::Core(error).recorded(record))?;
    Ok(Json(MessageReceipt { task_id: record, delivery }).into_response())
}

async fn deliver_task(
    w: Workspace,
    agent: core::Terminal,
    record: i64,
    prompt: String,
) -> Result<core::Delivery, Failure> {
    deliver_task_waiting(w, agent, record, prompt, warm::Wait::Held).await
}

/// For paths without a queue of their own: a session without its message box is a refusal with its reason,
/// never "sent".
fn refuse_blocked(sent: core::Delivery) -> Result<core::Delivery, Failure> {
    if sent.blocked_before_send {
        return Err(sent.blocked_window.unwrap_or(core::BlockedWindow::Unreadable).refusal());
    }
    Ok(sent)
}

/// What was seen instead of the message box, when nothing was typed because of that.
fn held_by_window(outcome: &Result<core::Delivery, Failure>) -> Option<core::BlockedWindow> {
    match outcome {
        Ok(delivery) if delivery.blocked_before_send => {
            Some(delivery.blocked_window.clone().unwrap_or(core::BlockedWindow::Unreadable))
        }
        Err(Failure::Rejected(kind, why)) if kind == "blocked" => Some(core::BlockedWindow::of_refusal(why)),
        _ => None,
    }
}

/// Keeps a recorded message in the queue of exactly this session. It stays there in order, through a
/// restart too, and is typed when the message box is back (`desk::deliver_person`). Without a `window` it
/// waits behind an earlier message. Returns why it waits, `None` when it could not be kept.
fn hold_for_window(
    w: &Workspace,
    core_id: &str,
    agent: &core::Terminal,
    record: i64,
    prompt: &str,
    window: Option<&core::BlockedWindow>,
) -> Option<&'static str> {
    w.history.enqueue_person_pending_with_triage(None, core_id, agent, record, prompt, false).ok()?;
    let why = match (window, agent.launch_key()) {
        (Some(window), _) => bots::desk::wait_for(window),
        (None, Some(key)) => bots::desk::join_hold(&w.history, key, record),
        (None, None) => bots::desk::QUEUE_WAIT,
    };
    if let Ok(db) = w.history.db() {
        let _ = db.execute(
            "UPDATE journal SET state='pending', detail=?2 WHERE id=?1 AND state IN ('pending','not_sent')",
            rusqlite::params![record, why],
        );
    }
    if let (Some(window), Some(key)) = (window, agent.launch_key()) {
        bots::desk::note_blocked_window_for_launch(
            &w.history,
            key,
            &agent.address,
            window,
            Some((record, true)),
            None,
        );
    }
    bots::desk::kick();
    Some(why)
}

/// Types a follow-up into a helper, or holds it while its message box is not seen or older ones still wait.
/// One to a structured session in the middle of a turn waits for the end of that turn (`desk::deliver_person`).
/// Says why it was held (`desk::HOLDS` or `desk::TURN_WAIT`), `None` when it was typed.
pub(crate) async fn deliver_or_hold(
    w: &Workspace,
    core_id: &str,
    agent: &core::Terminal,
    record: i64,
    prompt: String,
) -> Result<Option<&'static str>, Failure> {
    let queued = w.history.db().is_ok_and(|db| {
        History::has_person_pending_for_session(&db, None, core_id, &agent.address, agent.created_ms)
            .unwrap_or(false)
    });
    if queued {
        return hold_for_window(w, core_id, agent, record, &prompt, None).map(Some).ok_or(Failure::Uncertain);
    }
    if dispatch::structured::mid_turn(&w.history, agent) {
        hold_for_window(w, core_id, agent, record, &prompt, None).ok_or(Failure::Uncertain)?;
        return Ok(Some(bots::desk::TURN_WAIT));
    }
    let outcome = deliver_task(w.clone(), agent.clone(), record, prompt.clone()).await;
    if let Some(window) = held_by_window(&outcome)
        && let Some(why) = hold_for_window(w, core_id, agent, record, &prompt, Some(&window))
    {
        return Ok(Some(why));
    }
    outcome.and_then(refuse_blocked).map(|_| None)
}

/// Types a recorded task into its agent and records how that went.
async fn deliver_task_waiting(
    w: Workspace,
    agent: core::Terminal,
    record: i64,
    prompt: String,
    wait: warm::Wait,
) -> Result<core::Delivery, Failure> {
    let action = tokio::spawn(async move {
        let _turn = task_turn(&w, &agent.address, agent.created_ms).await;
        type_recorded_task(&w, &agent, record, prompt, wait).await
    });
    action.await.map_err(|_| Failure::Uncertain)?
}

async fn type_recorded_task(
    w: &Workspace,
    agent: &core::Terminal,
    record: i64,
    prompt: String,
    wait: warm::Wait,
) -> Result<core::Delivery, Failure> {
    type_recorded_task_with_riders(w, agent, record, prompt, wait, Vec::new()).await
}

async fn type_recorded_task_with_riders(
    w: &Workspace,
    agent: &core::Terminal,
    record: i64,
    prompt: String,
    wait: warm::Wait,
    riders: Vec<i64>,
) -> Result<core::Delivery, Failure> {
    if let Some(key) = agent.launch_key() {
        let _ = w.history.set_active_task_from_journal(key, record);
    }
    let outcome = w
        .send_to_agent_waiting_with_riders(agent, prompt, None, Some(record), wait, riders)
        .await;
    finish_task(&w.history, record, outcome)
}

fn finish_task(
    history: &History,
    record: i64,
    outcome: Result<core::Delivery, Failure>,
) -> Result<core::Delivery, Failure> {
    match outcome {
        Ok(mut delivery) => {
            let (state, detail) = if delivery.blocked_before_send {
                let why = delivery.blocked_window.as_ref().map_or(bots::desk::SCREEN_WAIT, bots::desk::wait_for);
                (DeliveryState::NotSent, Some(why))
            } else if delivery.started == Some(false) {
                (DeliveryState::StartNotObserved, None)
            } else {
                (DeliveryState::Sent, None)
            };
            let saved = history.finish_state(record, state, detail, None).map_err(|_| Failure::Uncertain)?;
            if delivery.started == Some(false) && saved == "sent" {
                delivery.started = Some(true);
            }
            Ok(delivery)
        }
        Err(error) => {
            record_failure(history, record, &error).map_err(|_| Failure::Uncertain)?;
            Err(error)
        }
    }
}

/// Offers a completion only against a current, idle launch. The fixture Core also compares the
/// same launch and turn when accepting the write, since a provider can change state independently.
async fn deliver_completion(
    w: &Workspace,
    core: &str,
    agent: &core::Terminal,
    outbox: i64,
    owner: &str,
    text: &str,
) {
    use bots::{
        completions::{self, Blocker},
        desk::{self, CompletionLaunch},
    };
    let defer = |blocker| {
        let _ = bots::write(&w.history, |ctx| completions::defer(ctx, outbox, blocker));
    };
    let _turn = task_turn(w, &agent.address, agent.created_ms).await;
    let agents = if agent.is_holder() {
        if !core::HOLDER_COMPLETIONS {
            return defer(Blocker::Unsupported);
        }
        match w.refresh_agent(agent).await {
            Ok(current) => vec![dispatch::structured::reconcile_terminal(&w.history, current)],
            Err(Failure::Missing) => return defer(Blocker::Changed),
            Err(_) => return defer(Blocker::NotReady),
        }
    } else {
        let Ok(hello) = w.core.identify().await else {
            return defer(Blocker::Core);
        };
        if hello.core.id != core {
            return defer(Blocker::Changed);
        }
        if !hello.supports_completion_send() {
            return defer(Blocker::Unsupported);
        }
        let Ok(agents) = w.agents().await else {
            return defer(Blocker::Core);
        };
        agents
    };
    let Some(key) = agent.launch_key() else {
        return defer(Blocker::Unmapped);
    };
    let current = match desk::completion_launch(w, core, &agents, owner) {
        Ok(CompletionLaunch::Current(index)) => &agents[index],
        Ok(CompletionLaunch::Unmapped) => return defer(Blocker::Unmapped),
        Ok(CompletionLaunch::Absent) => return defer(Blocker::Changed),
        Err(_) => return,
    };
    if current.address != agent.address
        || current.created_ms != agent.created_ms
        || current.launch_key() != Some(key)
    {
        return defer(Blocker::Changed);
    }
    if bot_agent_settings::delivery(w, current, Some(core), Some(owner)).is_err() {
        return defer(Blocker::Unmapped);
    }
    if current.uses_opencode_api() {
        return defer(Blocker::Unsupported);
    }
    if let Err(blocker) = completions::availability(current) {
        return defer(blocker);
    }
    let Ok(Some(record)) = bots::write(&w.history, |ctx| {
        completions::reserve(ctx, outbox, owner, core, current, text)
    }) else {
        return;
    };
    let _ = w.history.set_active_task(key, record, false);
    let outcome = warm::send_completion(w, core, current, key, record, text.to_owned()).await;
    let state = match outcome {
        Ok(delivery) if delivery.started == Some(false) => DeliveryState::StartNotObserved,
        Ok(_) => DeliveryState::Sent,
        Err(error) => delivery_failure(&error).0,
    };
    let _ = w.history.finish(record, state, None, None);
    let _ = completions::reconcile_one(&w.history, outbox);
}

#[derive(Deserialize)]
struct HistoryQuery {
    before: Option<i64>,
    after: Option<i64>,
    limit: Option<usize>,
    markup: Option<String>,
}

impl HistoryQuery {
    fn want_markup(&self) -> bool {
        self.markup
            .as_deref()
            .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
    }
}

async fn conversation(
    State(w): State<Workspace>,
    Path((core, id, created)): Path<(String, String, u64)>,
    Query(query): Query<HistoryQuery>,
) -> Result<Response, history_http::Error> {
    if core == grok_import::ARCHIVE_CORE {
        let page = history_http::read(&w.history, move |db| {
            grok_import::page(db, &id, created, query.before)
        }).await?;
        return Ok(Json(page).into_response());
    }
    let want_markup = query.want_markup();
    let limit = query.limit.unwrap_or(30).clamp(1, 100);
    let page = history_http::read(&w.history, move |db| {
        History::page_from_with_options(db, &core, &id, created, query.before, query.after, limit)
    }).await?;
    let page = if want_markup { page.with_markup() } else { page };
    Ok(Json(page).into_response())
}

async fn direct_thread(
    State(w): State<Workspace>,
    Path((core, id, created, root)): Path<(String, String, u64, i64)>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<history::DirectThread>, ApiError> {
    if core == grok_import::ARCHIVE_CORE {
        return Err(ApiError::NotFound);
    }
    Ok(Json(
        history_http::read(&w.history, move |db| {
            History::direct_thread(db, &core, &id, created, root, query.before)
        }).await.map_err(ApiError::Journal)?
            .ok_or(ApiError::NotFound)?
            .with_markup(),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotRequest {
    title: String,
}

async fn save_snapshot(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
    Json(body): Json<SnapshotRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let title = body.title.trim();
    if title.is_empty() || title.chars().count() > 100 || title.chars().any(char::is_control) {
        return Err(Failure::Input("Enter a title of up to 100 characters.").into());
    }
    let (core_id, _) = session_host(&w, &id, created, None).await?;
    let agent = w.agent(&id, created).await?;
    let output = w.output(&agent).await?;
    if output.text.trim().is_empty() || output.text.len() > 128 * 1024 {
        return Err(Failure::Input("The terminal screen is empty or too large to save.").into());
    }
    let id = w
        .history
        .save_snapshot(&core_id, &agent, title, &output.text)?;
    Ok((StatusCode::CREATED, Json(json!({"id":id}))))
}

async fn library(State(w): State<Workspace>) -> Result<impl IntoResponse, StoreError> {
    Ok(Json(w.history.library("snapshot")?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentLibraryQuery {
    profile: Option<i64>,
    core: Option<String>,
    address: Option<String>,
    created_ms: Option<u64>,
    kind: Option<history::ResultKind>,
}

async fn agent_library(
    State(w): State<Workspace>,
    Query(query): Query<AgentLibraryQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let scope = match (query.profile, query.core, query.address, query.created_ms) {
        (Some(id), None, None, None) if id > 0 => history::LibraryScope::Profile(id),
        (None, Some(core), Some(address), Some(created))
            if !core.is_empty()
                && core.len() <= 256
                && !address.is_empty()
                && address.len() <= 256
                && created <= i64::MAX as u64 =>
        {
            history::LibraryScope::Session(core, address, created)
        }
        _ => return Err(Failure::Input("Choose one agent profile or session.").into()),
    };
    Ok(Json(w.history.agent_library(scope, query.kind)?))
}

async fn files(State(w): State<Workspace>) -> Result<impl IntoResponse, StoreError> {
    Ok(Json(w.history.library("artifact")?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LibraryPin {
    pinned: bool,
}

async fn set_library_pin(
    State(w): State<Workspace>,
    Path((kind, id)): Path<(history::ResultKind, i64)>,
    Json(body): Json<LibraryPin>,
) -> Result<impl IntoResponse, ApiError> {
    if !w.history.set_library_pin(kind, id, body.pinned)? {
        return Err(ApiError::NotFound);
    }
    Ok(Json(json!({"pinned":body.pinned})))
}

async fn file_info(
    State(w): State<Workspace>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, ApiError> {
    let (name, data) = history_http::read(&w.history, move |db| history::History::artifact_on(db, id))
        .await
        .map_err(ApiError::Journal)?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(file_preview::info(&name, &data)).into_response())
}

async fn file_image(
    State(w): State<Workspace>,
    Path(id): Path<i64>,
    Query(query): Query<media_http::ImageQuery>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    media_http::serve_artifact_image(w.history, id, &headers, &method, query.target_max_dim()).await
}

async fn download_file(
    State(w): State<Workspace>,
    Path(id): Path<i64>,
    Query(query): Query<media_http::DownloadQuery>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if query.thumb.unwrap_or(0) != 0 {
        let image = media_http::ImageQuery {
            thumb: query.thumb,
            max: query.max,
            w: None,
        };
        return media_http::serve_artifact_image(
            w.history,
            id,
            &headers,
            &method,
            image.target_max_dim(),
        )
        .await;
    }
    media_http::serve_artifact(
        w.history,
        id,
        &headers,
        &method,
        query.inline.unwrap_or(0) != 0,
    )
    .await
}

pub(crate) fn file_download_response(name: &str, data: Vec<u8>) -> Response {
    let disposition = media_http::content_disposition(name, false);
    let len = data.len().to_string();
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_DISPOSITION, disposition.as_str()),
            (header::CONTENT_LENGTH, len.as_str()),
            (header::ACCEPT_RANGES, "bytes"),
        ],
        data,
    )
        .into_response()
}

#[derive(Deserialize)]
struct AttachmentQuery {
    name: String,
}

async fn attach_file(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
    Query(query): Query<AttachmentQuery>,
    body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    if !core::valid_filename(&query.name) {
        return Err(
            Failure::Input("Use a filename up to 180 bytes without path separators.").into(),
        );
    }
    let (core_id, takes_files) = session_host(&w, &id, created, None).await?;
    if !takes_files {
        return Err(Failure::Input("This Herdr Core does not support file staging.").into());
    }
    let terminal = w.agent(&id, created).await?;
    stage_attachment(w, terminal, core_id, query.name, body).await
}

async fn stage_attachment(
    w: Workspace,
    terminal: core::Terminal,
    core_id: String,
    name: String,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let transfer = tokio::spawn(async move {
        let file = w.stage_file(&terminal, &name, &body).await?;
        let recorded = w
            .history
            .record_attachment(&core_id, &terminal, &name, &file.path)
            .is_ok();
        Ok::<_, Failure>(Json(
            json!({"path":file.path,"bytes":file.bytes,"recorded":recorded}),
        ))
    });
    let result = transfer.await.map_err(|_| Failure::Uncertain)??;
    Ok((StatusCode::CREATED, result))
}

async fn saved_conversations(State(w): State<Workspace>) -> Result<impl IntoResponse, StoreError> {
    Ok(Json(w.history.conversations()?))
}

async fn snapshot(
    State(w): State<Workspace>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, ApiError> {
    let item = w.history.snapshot(id)?.ok_or(ApiError::NotFound)?;
    Ok(Json(item))
}

/// Gemini CLI runs no hook when a turn is cancelled or a permission refused, so nothing would report that it
/// stopped and it would read as working, or as waiting for an answer, until its next turn. For a Gemini CLI
/// session that is working or asking, this tells its terminal `idle` shortly after the stop key
/// (`gemini_agent::status`). Never while it waits for a sign-in: the stop key does not answer that question, and
/// a program that still asks it must not look ready.
fn gemini_stop(w: &Workspace, agent: &core::Terminal) -> Option<tokio::task::JoinHandle<bool>> {
    let status = agent.status.as_ref()?;
    let stops = match status.state.as_str() {
        "working" => true,
        "blocked" => status.kind.as_deref() != Some("auth"),
        _ => false,
    };
    let key = agent.launch_key()?.to_owned();
    let journal = w.history.file().to_owned();
    if !stops || !gemini_agent::status::known(&journal, &key) {
        return None;
    }
    Some(tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        tokio::task::spawn_blocking(move || gemini_agent::status::after_stop(&journal, &key))
            .await
            .unwrap_or(false)
    }))
}

const HOLDER_UNSTOPPABLE: &str = "This session runs in the session holder without a structured turn transport, so its turn cannot be stopped. End the session instead.";

async fn interrupt(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
) -> Result<impl IntoResponse, Failure> {
    let agent = w.agent(&id, created).await?;
    let gemini = gemini_stop(&w, &agent);
    let api_stop = if agent.uses_opencode_api() {
        opencode_agent::follow_up::interrupt(w.history.file(), &agent).await?
    } else { None };
    let outcome = match api_stop {
        Some(true) => "stopped".to_owned(),
        Some(false) => "still_working".to_owned(),
        None => match dispatch::structured::route(&w.history, &agent, None)? {
            Some(direct) => direct.interrupt_turn(&agent).await?,
            // Core does not know the terminal, and the holder cannot press a stop key.
            None if agent.is_holder() => return Err(Failure::Input(HOLDER_UNSTOPPABLE)),
            None => w.core.interrupt_turn(&agent).await?,
        },
    };
    if let Some(told) = gemini {
        let _ = told.await;
        if outcome == "still_working" {
            // A hook reported after the first `idle`, or the key came later than it. The key is pressed now.
            let journal = w.history.file().to_owned();
            let key = agent.launch_key().unwrap_or_default().to_owned();
            let _ = tokio::task::spawn_blocking(move || {
                gemini_agent::status::after_stop(&journal, &key)
            })
            .await;
        }
    }
    // The person's Stop also ends the exchanges this bot is part of with other bots (`bots`): its asks and its
    // hand-offs, sent and received. Only a session SwarmHub ends on its own keeps hand-offs open.
    bots::stopped_agent(&w, &agent);
    Ok(Json(json!({"outcome": outcome})))
}

#[derive(Deserialize)]
struct IdleRollover {
    expected_core: String,
    unused_only: bool,
    #[serde(default)]
    allow_busy_helpers: bool,
}

/// Serialize a model/Auto rollover with bot messages, check-ins and direct tasks.
/// A rollover keeps the chat and outbox; only an explicit Stop ends exchanges.
async fn end_if_idle(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
    Json(request): Json<IdleRollover>,
) -> Result<impl IntoResponse, ApiError> {
    let _turn = task_turn(&w, &id, created).await;
    let (core_id, _) = session_host(&w, &id, created, Some(&request.expected_core)).await?;
    if core_id != request.expected_core { return Err(ApiError::Conflict("The workspace changed.")); }
    let mut agents = w.agents().await?;
    dispatch::structured::reconcile_terminals(&w.history, &mut agents);
    let agent = agents.iter().find(|a| a.address == id && a.created_ms == created).ok_or(ApiError::NotFound)?;
    agent.require_live()?;
    let key = agent.launch_key().ok_or(ApiError::Conflict("Unknown launch."))?;
    let unused = warm::Start::of(&w.history, agent).warm;
    let idle = rollover_idle(&w, agent).await;
    if !idle || (request.unused_only && !unused) {
        return Err(ApiError::Conflict("The existing session is busy or waiting for a decision."));
    }
    if request.allow_busy_helpers {
        check_human_rollover(&w, &core_id, agent, key)?;
    } else {
        check_rollover(&w, &core_id, &agents, agent, key)?;
    }
    let ended = w.end_agent(agent).await?;
    w.drafts.clear_steps(key);
    Ok(Json(ended))
}

async fn rollover_idle(w: &Workspace, agent: &core::Terminal) -> bool {
    if agent.require_live().is_err() { return false; }
    match dispatch::structured::route(&w.history, agent, None) {
        Ok(Some(direct)) => {
            // Structured launches (`agy_acp`, `codex_rpc`) must fail closed on any
            // reconciliation error or active turn: never fall back to warm-start or
            // PTY background-only heuristics.
            direct
                .reconcile_sync(agent)
                .ok()
                .and_then(|reconciled| reconciled.status)
                .is_some_and(|s| s.state == "idle")
        }
        Err(_) => false,
        Ok(None) => match agent.status.as_ref().map(|s| s.state.as_str()) {
            Some("idle" | "done") => true,
            None => warm::Start::of(&w.history, agent).warm,
            Some("working" | "running") => bots::desk::completed_background_only(w, agent).await,
            _ => false,
        },
    }
}

/// Checks parent-level rollover preconditions (no pending approval or task delivery)
/// without blocking on independent background helper terminals.
fn check_human_rollover(w: &Workspace, core: &str, agent: &core::Terminal, key: &str) -> Result<(), ApiError> {
    if w.approvals.waits_on(key)? {
        return Err(ApiError::Conflict("The existing session is busy or waiting for a decision."));
    }
    let pending: bool = w.history.db()?.query_row(
        "SELECT EXISTS(SELECT 1 FROM journal WHERE core_id=? AND address=? AND created_ms=? AND kind='task' AND state='pending')",
        rusqlite::params![core, agent.address, agent.created_ms], |row| row.get(0)
    ).map_err(StoreError::from)?;
    if pending {
        return Err(ApiError::Conflict("The existing session has a pending delivery."));
    }
    Ok(())
}

fn check_rollover(w: &Workspace, core: &str, agents: &[core::Terminal], agent: &core::Terminal, key: &str) -> Result<(), ApiError> {
    check_human_rollover(w, core, agent, key)?;
    let parents = helpers::parents(&w.history, core, agents)?;
    let helper_busy = agents.iter().filter(|a| a.state == "live").any(|a| {
        a.launch_key().and_then(|key| parents.get(key)).and_then(Option::as_ref)
            .is_some_and(|p| p.address == agent.address && p.created_ms == agent.created_ms)
            && !a.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "idle" | "done"))
    });
    if helper_busy {
        return Err(ApiError::Conflict("The existing session is busy or waiting for a decision."));
    }
    Ok(())
}

/// What `/end` was asked: `{"relaunch": true}` ends the session only to start a fresh one (the app's Restart).
/// No body, or one without it, is the person's End session (older apps send `{}`).
#[derive(Deserialize, Default)]
struct EndRequest {
    #[serde(default)]
    relaunch: bool,
}

fn relaunching(body: &[u8]) -> bool {
    serde_json::from_slice::<EndRequest>(body).unwrap_or_default().relaunch
}

async fn end(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
    body: Bytes,
) -> Result<impl IntoResponse, Failure> {
    let agent = w.agent(&id, created).await?;
    let ended = w.end_agent(&agent).await?;
    if let Some(key) = agent.launch_key() {
        w.drafts.clear_steps(key);
    }
    if relaunching(&body) {
        // A restart: the bot's asks end, its open hand-offs stay open and go to its next session, once.
        bots::session_ended(&w, &agent);
    } else {
        // The person ended the session: every exchange of the bot ends, hand-offs included.
        bots::stopped_agent(&w, &agent);
    }
    Ok(Json(ended))
}

fn resolve_launch_owner(
    db: &rusqlite::Connection,
    workspace_id: Option<&str>,
    bot_note_id: Option<&str>,
    agent_name: &str,
) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    if let Some(id) = workspace_id.or(bot_note_id) {
        return Ok(Some(id.to_ascii_lowercase()));
    }
    if let Some(bot) = bots::of_agent(db, agent_name)? {
        return Ok(Some(bot.id));
    }
    db.query_row(
        "SELECT parent_bot_id FROM journal WHERE agent=?1 AND parent_bot_id IS NOT NULL ORDER BY id DESC LIMIT 1",
        [agent_name],
        |row| row.get::<_, String>(0),
    )
    .optional()
}

#[cfg(test)]
mod launch_owner_tests {
    use super::resolve_launch_owner;
    use crate::{bots, history::History};

    #[test]
    fn resolve_launch_owner_covers_registered_and_group_agents_without_workspace_id() {
        let scratch = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        let history = History::open_at(&scratch.path().join("data")).unwrap();
        {
            let db = history.db().unwrap();
            bots::register(
                &db,
                &bots::Registration {
                    id: "11111111-2222-3333-4444-555555555555".into(),
                    name: Some("Builder".into()),
                    may_message: Some(false),
                    ..Default::default()
                },
                1_000,
            )
            .unwrap()
            .unwrap();

            // Direct/renamed bot launch with no workspace_id or bot_note still resolves to the bot.
            assert_eq!(
                resolve_launch_owner(&db, None, None, "builder-111111").unwrap(),
                Some("11111111-2222-3333-4444-555555555555".into())
            );
        }

        // Group runtime previously associated via existing_agents keeps its owner on relaunch.
        let (record, _) = history
            .start_launch("core", "group-abcdef123456", "hi", None, "{}", "")
            .unwrap()
            .unwrap();
        let db = history.db().unwrap();
        db.execute(
            "UPDATE journal SET parent_bot_id=?1 WHERE id=?2",
            rusqlite::params!["11111111-2222-3333-4444-555555555555", record],
        )
        .unwrap();
        assert_eq!(
            resolve_launch_owner(&db, None, None, "group-abcdef123456").unwrap(),
            Some("11111111-2222-3333-4444-555555555555".into())
        );
    }
}

#[cfg(test)]
mod steer_turn_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
    };

    pub(super) fn test_workspace(socket: PathBuf, history: History) -> Workspace {
        Workspace {
            core: Core(socket),
            worker_core: None,
            history,
            fleet_policy: Ok(None),
            parks: parks::Service::default(),
            approvals: approvals::Desk::default(),
            drafts: live_reply::Drafts::default(),
            connected_files: None,
            drive_access: drive_access::Desk::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "test-token".into(),
        }
    }

    #[test]
    fn opencode_api_does_not_advertise_a_steerable_human_task() {
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let hello = serde_json::from_value(json!({
            "generation": 1, "version": "test", "core": {"id": "core"}, "methods": []
        })).unwrap();
        let mut fixture = json!({
            "address": "t1", "created_ms": 42, "name": bots::testing::bot(&history, "Main").agent_name,
            "state": "live", "status": {"state": "working"}, "template": "fixture",
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let w = test_workspace(root.path().join("core.sock"), history);
        let terminal = serde_json::from_value(fixture.clone()).unwrap();
        assert!(AgentView::new(&w, &hello, &terminal, None).active_human_task.is_some());

        fixture["labels"]["swarmhub.direct-template"] = json!("opencode");
        let direct = serde_json::from_value(fixture).unwrap();
        let view = AgentView::new(&w, &hello, &direct, None);
        assert!(view.opencode_api);
        assert_eq!(view.active_human_task, None);

        // Once the latest turn replies, active_human_task must clear immediately even if Core still reports working.
        assert!(
            history::publish_reply(w.history.file(), &key, "Antigravity CLI", "Answered.", Some("agy:r1"))
                .unwrap()
        );
        assert_eq!(AgentView::new(&w, &hello, &terminal, None).active_human_task, None);
    }

    /// #todo-6682: the roster names an agent that only a left-over background command keeps `working`, and no other.
    #[test]
    fn roster_marks_only_agents_that_just_a_background_command_keeps_working() {
        let (root, history) = bots::testing::journal(&["Oskar", "Apex"]);
        let agents: Vec<core::Terminal> = ["Oskar", "Apex"].iter().zip(["t1", "t2"]).map(|(name, address)| {
            serde_json::from_value(json!({
                "address": address, "created_ms": 42, "name": bots::testing::bot(&history, name).agent_name,
                "state": "live", "status": {"app": "antigravity", "state": "working"}, "template": "fixture",
                "labels": {"swarmhub.workspace": "agent",
                           "swarmhub.launch": bots::testing::session(&history, name, address)}
            })).unwrap()
        }).collect();
        let hello = serde_json::from_value(json!({
            "generation": 1, "version": "test", "core": {"id": "core"}, "methods": []
        })).unwrap();
        background_commands::claude_started(&history.db().unwrap(), agents[0].launch_key().unwrap(), "b1", "npm run dev", None, 7).unwrap();
        let w = test_workspace(root.path().join("core.sock"), history);
        let only = OnlyBackground::from([("t1".to_owned(), 42)]);
        let Json(roster) = workspace_roster(&w, hello, agents, &only, vec![], WorkspaceQuery::default()).unwrap();
        assert_eq!(roster["agents"][0]["background_only"], true);
        assert_eq!(roster["agents"][0]["status"]["state"], "working", "Core's own word stays as it is");
        assert!(roster["agents"][1].get("background_only").is_none());
        // #todo-6702: that command is listed on its own bot, apart from the bot's state and its helpers.
        assert_eq!(roster["agents"][0]["background_commands"], json!([
            {"id": "b1", "command": "npm run dev", "summary": "Running npm run dev", "started_ms": 7}
        ]));
        assert!(roster["agents"][1].get("background_commands").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workspace_health_responds_while_the_writer_is_locked() {
        let (root, history) = crate::bots::testing::journal(&[]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut workspace = test_workspace(root.path().join("core.sock"), history.clone());
        workspace.port = address.port();
        workspace.token = "test-token".into();
        let server = tokio::spawn(async move {
            axum::serve(listener, workspace_router(workspace)).await.unwrap();
        });
        let writer = history.db().unwrap();
        let response = reqwest::Client::new()
            .get(format!("http://{address}/api/health"))
            .bearer_auth("test-token")
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await;
        drop(writer);
        assert_eq!(response.unwrap().status(), StatusCode::OK);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn voice_transcribe_route_requires_workspace_token() {
        let (root, history) = crate::bots::testing::journal(&[]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut workspace = test_workspace(root.path().join("core.sock"), history);
        workspace.port = address.port();
        workspace.token = "voice-test-token".into();
        let server = tokio::spawn(async move {
            axum::serve(listener, workspace_router(workspace)).await.unwrap();
        });
        let client = reqwest::Client::new();
        let url = format!("http://{address}/api/voice/transcribe");
        let origin = format!("http://127.0.0.1:{}", address.port());
        // Without Origin or remote-client auth, middleware refuses with 403.
        let no_origin = client
            .post(&url)
            .header("Content-Type", "multipart/form-data; boundary=B")
            .body("--B--\r\n")
            .send()
            .await
            .unwrap();
        assert_eq!(no_origin.status(), StatusCode::FORBIDDEN);

        // With same-origin header but no Bearer token, middleware refuses with 401.
        let unauth = client
            .post(&url)
            .header("Origin", &origin)
            .header("Content-Type", "multipart/form-data; boundary=B")
            .body("--B--\r\n")
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // With same-origin header and valid Bearer token, request reaches the voice handler.
        let authed = client
            .post(&url)
            .header("Origin", &origin)
            .bearer_auth("voice-test-token")
            .header("Content-Type", "multipart/form-data; boundary=B")
            .body("--B--\r\n")
            .send()
            .await
            .unwrap();
        assert!(
            authed.status() == StatusCode::SERVICE_UNAVAILABLE
                || authed.status() == StatusCode::BAD_REQUEST,
            "unexpected status: {}",
            authed.status()
        );
        server.abort();
    }

    pub(super) fn spawn_mock_core(
        socket: &std::path::Path,
        agent: serde_json::Value,
    ) -> (Arc<Mutex<Vec<String>>>, Arc<tokio::sync::Notify>, tokio::task::JoinHandle<()>) {
        mock_core_with_template_hook(socket, agent, || {})
    }

    fn mock_core_with_template_hook(
        socket: &std::path::Path,
        agent: serde_json::Value,
        on_templates: impl Fn() + Send + Sync + 'static,
    ) -> (Arc<Mutex<Vec<String>>>, Arc<tokio::sync::Notify>, tokio::task::JoinHandle<()>) {
        let on_templates = Arc::new(on_templates);
        let listener = UnixListener::bind(socket).unwrap();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_copy = sent.clone();
        let sent_notice = Arc::new(tokio::sync::Notify::new());
        let notice = sent_notice.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let agent = agent.clone();
                let on_templates = on_templates.clone();
                let sent = sent_copy.clone();
                let notice = notice.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("");
                        let p = &req["params"];
                        let result = match method {
                            "hello" => json!({
                                "generation": 1,
                                "version": "test",
                                "core": {"id": "core"},
                                "methods": [
                                    "templates.list", "terminal.get", "terminal.list",
                                    "terminal.run", "terminal.read", "terminal.send",
                                    "terminal.interrupt", "terminal.kill", "terminal.keys"
                                ]
                            }),
                            "terminal.get" => agent.clone(),
                            "terminal.read" => json!({
                                "text": "⠋ Thinking...\n────────────────────────────────────────\n>\n────────────────────────────────────────\n",
                                "complete": true
                            }),
                            "templates.list" => {
                                on_templates();
                                json!({"templates":[{"name":"fixture","description":"test"}]})
                            }
                            "terminal.send" => {
                                sent.lock().unwrap().push(p["text"].as_str().unwrap().to_owned());
                                notice.notify_one();
                                json!({"status":"working","started":true})
                            }
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let resp = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                        let _ = writer.write_all(resp.as_bytes()).await;
                        let _ = writer.write_all(b"\n").await;
                    }
                });
            }
        });
        (sent, sent_notice, task)
    }

    #[tokio::test]
    async fn person_pending_preempts_a_busy_bot_without_a_launch_label() {
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let bot = bots::testing::bot(&history, "Main");
        history.db().unwrap().execute(
            "UPDATE journal SET text='[From SwarmHub] Your helper finished.', at_ms=1
             WHERE launch_key=?1",
            [&key],
        ).unwrap();

        let terminal = json!({
            "address": "t1", "created_ms": 42, "name": bot.agent_name, "state": "live",
            "template": "antigravity", "status": {"state": "working", "app": "antigravity"},
            "labels": {"swarmhub.workspace": "agent"}
        });
        let agent = serde_json::from_value(terminal.clone()).unwrap();
        let socket = root.path().join("core.sock");
        let (sent, sent_notice, server) = spawn_mock_core(&socket, terminal);
        let w = test_workspace(socket, history.clone());
        assert_eq!(bots::desk::busy_front_desk_turn(&w, "core", &agent), None);
        let body = serde_json::from_value(json!({"text": "Follow-up", "queue_if_busy": true})).unwrap();
        let response = send_message_inner(w, "t1".into(), 42, body, vec![]).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let preempt_after: i64 = history.db().unwrap().query_row(
            "SELECT preempt_after_ms FROM person_pending WHERE bot=?1",
            [&bot.id], |row| row.get(0),
        ).unwrap();
        assert_eq!(preempt_after, 0, "a missing launch label disables triage");
        tokio::time::timeout(std::time::Duration::from_secs(2), sent_notice.notified())
            .await.expect("the busy helper turn should receive a preemption steer");
        assert_eq!(sent.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn steer_turn_records_journal_task_and_prefixes_bot_outbox_turns() {
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let agent_name = bots::testing::bot(&history, "Main").agent_name;
        let agent_json = json!({
            "address": "t1",
            "created_ms": 1,
            "name": agent_name,
            "state": "live",
            "template": "fixture",
            "status": {"state": "working"},
            "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let socket = root.path().join("core.sock");
        let (sent, _, server) = spawn_mock_core(&socket, agent_json);
        let w = test_workspace(socket, history.clone());

        let stale = steer_turn(
            w.clone(), ("t1".into(), 1),
            Steer {
                expected_human_task: Some(999999),
                client_message_id: Some("stale".into()),
                expected_core: "core".into(),
                reference: CURRENT_TURN.into(),
                text: "Stale steer".into(),
            },
            vec![],
        ).await;
        assert!(matches!(stale, Err(ApiError::Conflict(_))));
        assert!(sent.lock().unwrap().is_empty());

        // 1. Steering into a person turn sends clean text and records a journal task with detail='steer'.
        let resp = steer_turn(
            w.clone(),
            ("t1".into(), 1),
            Steer {
                expected_human_task: None,
                client_message_id: Some("mac-steer".into()),
                expected_core: "core".into(),
                reference: CURRENT_TURN.into(),
                text: "Quick question".into(),
            },
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert_eq!(body["delivered"], json!(true));
        let task_id = body["task_id"].as_i64().unwrap();
        {
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert!(sent[0].starts_with("Quick question\n\n[Tracked as #todo-"), "{}", sent[0]);
            assert_eq!(sent[0].matches("[Tracked as #todo-").count(), 1);
            assert_eq!(person_profile::strip_prompt_context(sent[0].clone()), "Quick question");
        }
        let hello = serde_json::from_value(json!({
            "generation":1, "version":"test", "methods":[], "core":{"id":"core"}
        })).unwrap();
        let Json(roster) = workspace_roster(&w, hello, vec![], &OnlyBackground::new(), vec![], WorkspaceQuery::default()).unwrap();
        assert_eq!(roster["task_statuses"][0]["task_id"], task_id);
        assert_eq!(roster["task_statuses"][0]["client_id"], "mac-steer");
        assert_eq!(roster["task_statuses"][0]["state"], "steer_accepted");
        {
            let db = history.db().unwrap();
            let row: (String, String, String, Option<String>) = db
                .query_row(
                    "SELECT kind, state, text, detail FROM journal WHERE id=?1",
                    [task_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(row, ("task".into(), "sent".into(), "Quick question".into(), Some("steer".into())));
        }

        // 2. Steering into a bot_outbox turn prefixes the runtime prompt while storing clean text in journal.
        {
            let db = history.db().unwrap();
            let outbox_task: i64 = db
                .query_row(
                    "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms)
                     VALUES ('core', 't1', 1, ?1, 'task', 'sent', 'Background helper follow-up', 50)
                     RETURNING id",
                    [&agent_name],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO bot_outbox(bot, text, cause, created_ms, give_up_ms, task)
                 VALUES ('main-id', 'Background helper follow-up', 'outcome', 50, 100, ?1)",
                [outbox_task],
            )
            .unwrap();
        }
        let resp = steer_turn(
            w.clone(),
            ("t1".into(), 1),
            Steer {
                expected_human_task: None,
                client_message_id: None,
                expected_core: "core".into(),
                reference: CURRENT_TURN.into(),
                text: "Did the build pass?".into(),
            },
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert_eq!(body["delivered"], json!(true));
        let outbox_steer_id = body["task_id"].as_i64().unwrap();
        {
            let last = sent.lock().unwrap().last().unwrap().clone();
            assert_eq!(last.matches("[Tracked as #todo-").count(), 1, "{last}");
            assert_eq!(
                person_profile::strip_prompt_context(last),
                format!("{STEER_OUTBOX_PREFIX}Did the build pass?")
            );
        }
        {
            let db = history.db().unwrap();
            let row: (String, String, String, Option<String>) = db
                .query_row(
                    "SELECT kind, state, text, detail FROM journal WHERE id=?1",
                    [outbox_steer_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(
                row,
                ("task".into(), "sent".into(), "Did the build pass?".into(), Some("steer".into()))
            );
        }

        server.abort();
    }

    fn keyed_steer(text: &str, client: &str) -> Steer {
        Steer {
            expected_human_task: None,
            client_message_id: Some(client.into()),
            expected_core: "core".into(),
            reference: CURRENT_TURN.into(),
            text: text.into(),
        }
    }

    fn queued_message(text: &str, client: &str) -> Message {
        serde_json::from_value(json!({"text": text, "client_message_id": client})).unwrap()
    }

    #[tokio::test]
    async fn a_steer_and_its_queued_repeat_are_one_task() {
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let bot = bots::testing::bot(&history, "Main");
        let socket = root.path().join("core.sock");
        let (sent, _, server) = spawn_mock_core(&socket, json!({
            "address":"t1", "created_ms":1, "name":bot.agent_name, "state":"live", "template":"fixture",
            "status":{"state":"working"}, "turn":0,
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }));
        let w = test_workspace(socket, history.clone());
        let body = |resp: Response| async move {
            serde_json::from_slice::<serde_json::Value>(
                &axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap()
        };

        // The steer went through, but its answer was lost: the client queues the message under the same ID.
        let first = body(steer_turn(w.clone(), ("t1".into(), 1), keyed_steer("Only once", "k-1"), vec![]).await.unwrap()).await;
        assert_eq!(first["delivered"], json!(true));
        let task = first["task_id"].as_i64().unwrap();
        assert_eq!(bot_messages::admit(&history, &bot.id, queued_message("Only once", "k-1"), &[]).unwrap(), task);
        // The same steer again is not typed again either.
        let again = body(steer_turn(w.clone(), ("t1".into(), 1), keyed_steer("Only once", "k-1"), vec![]).await.unwrap()).await;
        assert_eq!((&again["queued"], again["task_id"].as_i64()), (&json!(true), Some(task)));
        assert_eq!(sent.lock().unwrap().len(), 1);

        // The other way round: the queue took it first, so a late steer types nothing.
        let queued = bot_messages::admit(&history, &bot.id, queued_message("Queue first", "k-2"), &[]).unwrap();
        let late = body(steer_turn(w, ("t1".into(), 1), keyed_steer("Queue first", "k-2"), vec![]).await.unwrap()).await;
        assert_eq!((&late["queued"], late["task_id"].as_i64()), (&json!(true), Some(queued)));
        assert_eq!(sent.lock().unwrap().len(), 1);
        let rows: i64 = history.db().unwrap().query_row(
            "SELECT count(*) FROM person_pending WHERE state='pending'", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1, "only the queued message waits");
        server.abort();
    }

    #[tokio::test]
    async fn a_failed_keyed_steer_is_queued_or_watched_but_never_given_back() {
        let (root, history) = bots::testing::journal(&["Main"]);
        bots::testing::session(&history, "Main", "t1");
        let bot = bots::testing::bot(&history, "Main");
        let w = test_workspace(root.path().join("nobody-listens.sock"), history.clone());
        let steer = |client: &str| {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,detail,at_ms)
                 VALUES('core','t1',1,?1,'task','not_sent','Do this','steer',5)", [&bot.agent_name]).unwrap();
            let claim = bot_messages::SteerClaim {
                bot: bot.id.clone(), client: client.to_owned(), task: db.last_insert_rowid(),
            };
            claim.bind(&db).unwrap();
            claim
        };
        let state = |task: i64| -> (String, Option<String>) {
            history.db().unwrap().query_row(
                "SELECT j.state,p.client_id FROM journal j LEFT JOIN person_pending p ON p.task=j.id WHERE j.id=?1",
                [task], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
        };

        // The turn ended: nothing was typed, so the same task waits in the bot's queue under the same ID.
        let ended = steer("ended");
        let answer = keep_failed_steer(&w, &ended, "Do this", ApiError::Conflict("The intended turn is no longer available."));
        assert_eq!(answer.unwrap().status(), StatusCode::OK);
        assert_eq!(state(ended.task), ("pending".into(), Some("ended".into())));
        assert_eq!(bot_messages::admit(&history, &bot.id, queued_message("Do this", "ended"), &[]).unwrap(), ended.task);

        // Core stopped answering while typing: a second copy could repeat it, so the desk watches it instead.
        let unknown = steer("unknown");
        assert!(keep_failed_steer(&w, &unknown, "Do this", Failure::Uncertain.into()).is_ok());
        assert_eq!(state(unknown.task), ("start_not_observed".into(), None));
        assert_eq!(bot_messages::admit(&history, &bot.id, queued_message("Do this", "unknown"), &[]).unwrap(), unknown.task);

        // The client queued its own copy first: that one is the message, not a second row.
        let raced = steer("raced");
        let own = bot_messages::admit(&history, &bot.id, queued_message("Do this", "raced"), &[]).unwrap();
        assert_ne!(own, raced.task);
        assert!(keep_failed_steer(&w, &raced, "Do this", ApiError::Conflict("The intended turn is no longer available.")).is_ok());
        assert_eq!(state(raced.task), ("not_sent".into(), None));

        // A message no agent can take goes back to the person.
        let invalid = steer("invalid");
        assert!(matches!(keep_failed_steer(&w, &invalid, "Do this", Failure::Input("Too long.").into()),
            Err(ApiError::Core(Failure::Input(_)))));
        assert_eq!(bot_messages::known_task(&history.db().unwrap(), &bot.id, "invalid").unwrap(), None);
    }

    #[tokio::test]
    async fn steer_rechecks_human_task_after_runtime_lookup() {
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let name = bots::testing::bot(&history, "Main").agent_name;
        let expected: i64 = history.db().unwrap().query_row(
            "SELECT id FROM journal WHERE launch_key=?1", [&key], |r| r.get(0),
        ).unwrap();
        let socket = root.path().join("core.sock");
        let agent = json!({
            "address":"t1", "created_ms":42, "name":name, "state":"live",
            "template":"fixture", "status":{"state":"working"},
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        });
        // Replace the human turn after admission, keeping the launch and working status.
        let replacement = history.clone();
        let (sent, _, server) = mock_core_with_template_hook(&socket, agent, move || {
            replacement.db().unwrap().execute(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,task_origin,at_ms)
                 VALUES ('core','t1',42,?1,'task','sent','Replacement','user',2)", [&name],
            ).unwrap();
        });
        let result = steer_turn(test_workspace(socket, history.clone()), ("t1".into(), 42), Steer {
            expected_human_task: Some(expected),
            client_message_id: None,
            expected_core: "core".into(),
            reference: CURRENT_TURN.into(),
            text: "Stale steer".into(),
        }, vec![]).await;
        assert!(matches!(result, Err(ApiError::Conflict("The intended turn is no longer available."))));
        assert!(sent.lock().unwrap().is_empty());
        let counts: (i64, i64) = history.db().unwrap().query_row(
            "SELECT count(*) FILTER (WHERE text='Replacement'), count(*) FILTER (WHERE detail='steer') FROM journal",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(counts, (1, 0));
        server.abort();
    }

    #[tokio::test]
    async fn rejected_steer_does_not_insert_journal_row() {
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let agent_name = bots::testing::bot(&history, "Main").agent_name;
        let agent_json = json!({
            "address": "t1",
            "created_ms": 1,
            "name": agent_name,
            "state": "live",
            "template": "fixture",
            "status": {"state": "blocked"},
            "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let socket = root.path().join("core-blocked.sock");
        let (sent, _, server) = spawn_mock_core(&socket, agent_json);
        let w = test_workspace(socket, history.clone());

        let before: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT count(*) FROM journal WHERE detail='steer'", [], |r| r.get(0))
            .unwrap();
        let err = steer_turn(
            w,
            ("t1".into(), 1),
            Steer {
                expected_human_task: None,
                client_message_id: None,
                expected_core: "core".into(),
                reference: CURRENT_TURN.into(),
                text: "Too late".into(),
            },
            vec![],
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ApiError::Conflict(_)));
        assert!(sent.lock().unwrap().is_empty());
        let after: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT count(*) FROM journal WHERE detail='steer'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, after);

        server.abort();
    }

    #[tokio::test]
    async fn steer_turn_falls_back_cleanly_when_idle_or_if_working_rejects_without_duplicating_journal() {
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let agent_name = bots::testing::bot(&history, "Main").agent_name;

        // Case 1: Agent is already idle -> steer falls back to normal send without dropping or duplicating.
        let idle_agent = json!({
            "address": "t1",
            "created_ms": 1,
            "name": agent_name,
            "state": "live",
            "template": "fixture",
            "status": {"state": "idle"},
            "turn": 2,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let socket_idle = root.path().join("core-idle-fallback.sock");
        let (sent_idle, _, server_idle) = spawn_mock_core(&socket_idle, idle_agent);
        let w_idle = test_workspace(socket_idle, history.clone());

        let resp = steer_turn(
            w_idle,
            ("t1".into(), 1),
            Steer {
                expected_human_task: None,
                client_message_id: None,
                expected_core: "core".into(),
                reference: CURRENT_TURN.into(),
                text: "Please check prod logs".into(),
            },
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(body["delivered"], json!(true));
        let task_id = body["task_id"].as_i64().unwrap();
        let sent_texts = sent_idle.lock().unwrap();
        assert_eq!(sent_texts.len(), 1);
        assert_eq!(
            person_profile::strip_prompt_context(sent_texts[0].clone()).trim(),
            "Please check prod logs"
        );
        {
            let db = history.db().unwrap();
            let count: i64 = db
                .query_row(
                    "SELECT count(*) FROM journal WHERE text='Please check prod logs'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "fallback must not duplicate the user message in journal");
            let row: (String, String, Option<String>) = db
                .query_row(
                    "SELECT kind, state, detail FROM journal WHERE id=?1",
                    [task_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(row, ("task".into(), "sent".into(), Some("steer".into())));
        }
        server_idle.abort();

        // Case 2: Agent reports "working", `if:"working"` rejects with status_mismatch because
        // it transitioned to "idle" mid-flight -> falls back cleanly via normal send, single journal row.
        let socket_race = root.path().join("core-race-fallback.sock");
        let listener = UnixListener::bind(&socket_race).unwrap();
        let state = Arc::new(Mutex::new("working".to_owned()));
        let send_params: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let state_srv = state.clone();
        let sends_srv = send_params.clone();
        let agent_name_srv = agent_name.clone();
        let key_srv = key.clone();
        let server_race = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = state_srv.clone();
                let sends = sends_srv.clone();
                let agent_name = agent_name_srv.clone();
                let key = key_srv.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("");
                        let p = &req["params"];
                        let resp = match method {
                            "hello" => json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {
                                    "generation": 1, "version": "test", "core": {"id": "core"},
                                    "methods": [
                                        "templates.list", "terminal.get", "terminal.list",
                                        "terminal.run", "terminal.read", "terminal.send",
                                        "terminal.interrupt", "terminal.kill", "terminal.keys"
                                    ]
                                }
                            }),
                            "terminal.get" => {
                                let cur_state = state.lock().unwrap().clone();
                                json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {
                                        "address": "t1", "created_ms": 1, "name": agent_name,
                                        "state": "live", "template": "fixture",
                                        "status": {"state": cur_state}, "turn": 2,
                                        "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
                                    }
                                })
                            }
                            "templates.list" => json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {"templates": [{"name": "fixture", "description": "test"}]}
                            }),
                            "terminal.send" => {
                                sends.lock().unwrap().push(p.clone());
                                if p.get("if").and_then(|v| v.as_str()) == Some("working") {
                                    // Transition to idle right as `if:"working"` arrives (409 race).
                                    *state.lock().unwrap() = "idle".to_owned();
                                    json!({
                                        "jsonrpc": "2.0", "id": id,
                                        "error": {"message": "Terminal is idle", "data": {"kind": "status_mismatch"}}
                                    })
                                } else {
                                    *state.lock().unwrap() = "working".to_owned();
                                    json!({
                                        "jsonrpc": "2.0", "id": id,
                                        "result": {"status": "working", "started": true, "turn": 2}
                                    })
                                }
                            }
                            "terminal.read" => json!({
                                "jsonrpc": "2.0", "id": id, "result": {"text": ">\n", "complete": true}
                            }),
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let line = format!("{resp}\n");
                        let _ = writer.write_all(line.as_bytes()).await;
                    }
                });
            }
        });

        let w_race = test_workspace(socket_race, history.clone());
        let resp = steer_turn(
            w_race,
            ("t1".into(), 1),
            Steer {
                expected_human_task: None,
                client_message_id: None,
                expected_core: "core".into(),
                reference: CURRENT_TURN.into(),
                text: "Race condition steer".into(),
            },
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(body["delivered"], json!(true));
        let race_task_id = body["task_id"].as_i64().unwrap();
        let sends = send_params.lock().unwrap();
        assert_eq!(sends.len(), 2, "expected initial if:working attempt + clean fallback send");
        assert_eq!(sends[0]["if"], json!("working"));
        assert!(sends[1].get("if").is_none(), "fallback send must not pass `if` guard");
        let fallback_text =
            person_profile::strip_prompt_context(sends[1]["text"].as_str().unwrap().to_owned());
        let fallback_body = fallback_text
            .split("\n\nOpen persistent Todos")
            .next()
            .unwrap_or("")
            .trim();
        assert_eq!(fallback_body, "Race condition steer");
        {
            let db = history.db().unwrap();
            let count: i64 = db
                .query_row(
                    "SELECT count(*) FROM journal WHERE text='Race condition steer'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "409 fallback must update the single steer journal row without duplicating");
            let row: (String, String, Option<String>) = db
                .query_row(
                    "SELECT kind, state, detail FROM journal WHERE id=?1",
                    [race_task_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(row, ("task".into(), "sent".into(), Some("steer".into())));
        }
        server_race.abort();
    }

    #[tokio::test]
    async fn steer_turn_recovers_stranded_composer_text_above_hanging_bg_task() {
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let agent_name = bots::testing::bot(&history, "Main").agent_name;

        let stuck_screen = "\
Started background server.\n\
────────────────────────────────────────────────────────────────────────────────\n\
> Stop the server and summarize\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        let active_screen = "\
⠋ Thinking...\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";

        let socket = root.path().join("core-stranded-steer.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let screen = Arc::new(Mutex::new(stuck_screen.to_owned()));
        let key_presses: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let screen_srv = screen.clone();
        let keys_srv = key_presses.clone();
        let agent_json = json!({
            "address": "t1",
            "created_ms": 1,
            "name": agent_name,
            "state": "live",
            "template": "antigravity",
            "status": {"state": "working"},
            "turn": 1,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let screen = screen_srv.clone();
                let keys = keys_srv.clone();
                let agent = agent_json.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("");
                        let result = match method {
                            "hello" => json!({
                                "generation": 1, "version": "test", "core": {"id": "core"},
                                "methods": [
                                    "templates.list", "terminal.get", "terminal.list",
                                    "terminal.run", "terminal.read", "terminal.send",
                                    "terminal.interrupt", "terminal.kill", "terminal.keys"
                                ]
                            }),
                            "terminal.get" => agent.clone(),
                            "templates.list" => json!({"templates": [{"name": "antigravity", "description": "test"}]}),
                            "terminal.send" => json!({"status": "working", "started": true, "turn": 1}),
                            "terminal.read" => {
                                let text = screen.lock().unwrap().clone();
                                json!({"text": text, "complete": true})
                            }
                            "terminal.keys" => {
                                keys.lock().unwrap().push(req["params"]["keys"].clone());
                                // Pressing Enter submits the stranded prompt and starts the turn.
                                *screen.lock().unwrap() = active_screen.to_owned();
                                json!({"status": "working", "turn": 1})
                            }
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let resp = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                        let _ = writer.write_all(resp.as_bytes()).await;
                        let _ = writer.write_all(b"\n").await;
                    }
                });
            }
        });

        let w = test_workspace(socket, history.clone());
        let resp = steer_turn(
            w,
            ("t1".into(), 1),
            Steer {
                expected_human_task: None,
                client_message_id: None,
                expected_core: "core".into(),
                reference: CURRENT_TURN.into(),
                text: "Stop the server and summarize".into(),
            },
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(body["delivered"], json!(true));
        let task_id = body["task_id"].as_i64().unwrap();
        assert_eq!(key_presses.lock().unwrap().as_slice(), [json!(["enter"])]);
        {
            let db = history.db().unwrap();
            let row: (String, String, Option<String>) = db
                .query_row(
                    "SELECT kind, state, detail FROM journal WHERE id=?1",
                    [task_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(row, ("task".into(), "sent".into(), Some("steer".into())));
        }
        server.abort();
    }

    #[tokio::test]
    async fn steer_turn_start_not_observed_rolls_back_todo_across_transports_and_fallback() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        async fn spawn_start_not_observed_core(
            socket: &std::path::Path,
            initial_state: &str,
            reject_working_then_idle: bool,
            agent_name: String,
            key: String,
        ) -> tokio::task::JoinHandle<()> {
            let listener = UnixListener::bind(socket).unwrap();
            let state = Arc::new(Mutex::new(initial_state.to_owned()));
            let typed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let state = state.clone();
                    let typed = typed.clone();
                    let agent_name = agent_name.clone();
                    let key = key.clone();
                    tokio::spawn(async move {
                        let (reader, mut writer) = stream.into_split();
                        let mut lines = BufReader::new(reader).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                            let id = req["id"].clone();
                            let method = req["method"].as_str().unwrap_or("");
                            let p = &req["params"];
                            let labels = json!({
                                "swarmhub.workspace": "agent",
                                "swarmhub.launch": key
                            });
                            let resp = match method {
                                "hello" => json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {
                                        "generation": 1, "version": "test", "core": {"id": "core"},
                                        "methods": [
                                            "templates.list", "terminal.get", "terminal.list",
                                            "terminal.run", "terminal.read", "terminal.send",
                                            "terminal.interrupt", "terminal.kill",
                                            "terminal.keys"
                                        ]
                                    }
                                }),
                                "templates.list" => json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {"templates": [{"name": "fixture", "description": "test"}]}
                                }),
                                "terminal.get" => {
                                    let cur = state.lock().unwrap().clone();
                                    json!({
                                        "jsonrpc": "2.0", "id": id,
                                        "result": {
                                            "address": "t1", "created_ms": 1, "name": agent_name,
                                            "state": "live", "template": "fixture",
                                            "status": {"state": cur}, "turn": 2,
                                            "labels": labels
                                        }
                                    })
                                }
                                // The message box before the text is typed, a screen that cannot be read after it.
                                "terminal.read" if typed.load(std::sync::atomic::Ordering::SeqCst) => json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {"text": "", "complete": false}
                                }),
                                "terminal.read" => json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {"text": ">\n", "complete": true}
                                }),
                                "terminal.send" => {
                                    if reject_working_then_idle
                                        && p.get("if").and_then(|v| v.as_str()) == Some("working")
                                    {
                                        *state.lock().unwrap() = "idle".to_owned();
                                        json!({
                                            "jsonrpc": "2.0", "id": id,
                                            "error": {"message": "Terminal is idle", "data": {"kind": "status_mismatch"}}
                                        })
                                    } else {
                                        typed.store(true, std::sync::atomic::Ordering::SeqCst);
                                        json!({
                                            "jsonrpc": "2.0", "id": id,
                                            "result": {"status": "idle", "started": false, "turn": 2}
                                        })
                                    }
                                }
                                other => panic!("unexpected mock core method: {other}"),
                            };
                            let line = format!("{resp}\n");
                            let _ = writer.write_all(line.as_bytes()).await;
                        }
                    });
                }
            })
        }

        // 1. Legacy working steer with started=false -> start_not_observed, nothing delivers later, todo rolled back.
        {
            let (root, history) = bots::testing::journal(&["Main"]);
            let key = bots::testing::session(&history, "Main", "t1");
            let bot = bots::testing::bot(&history, "Main");
            let sock = root.path().join("legacy-working.sock");
            let srv = spawn_start_not_observed_core(&sock, "working", false, bot.agent_name.clone(), key.clone()).await;
            let w = test_workspace(sock, history.clone());

            let resp = steer_turn(
                w,
                ("t1".into(), 1),
                Steer {
                    expected_human_task: None,
                    client_message_id: None,
                    expected_core: "core".into(),
                    reference: CURRENT_TURN.into(),
                    text: "Fix staging webhook timeout".into(),
                },
                vec![],
            )
            .await
            .unwrap();
            let body: serde_json::Value =
                serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
            assert_eq!(body["delivered"], json!(false));
            let task_id = body["task_id"].as_i64().unwrap();

            // Confirm task state is start_not_observed + steer_requested and nothing delivers it later.
            {
                let db = history.db().unwrap();
                let jstate: String = db
                    .query_row("SELECT state FROM journal WHERE id=?1", [task_id], |r| r.get(0))
                    .unwrap();
                assert_eq!(jstate, "start_not_observed");
                let ts_state: String = db
                    .query_row("SELECT state FROM task_status WHERE task=?1", [task_id], |r| r.get(0))
                    .unwrap();
                assert_eq!(ts_state, "steer_requested");
                let pending: i64 = db
                    .query_row("SELECT count(*) FROM person_pending WHERE task=?1", [task_id], |r| r.get(0))
                    .unwrap();
                assert_eq!(pending, 0);
            }
            let requeued = bots::testing::at(
                &history,
                history::now() + bots::todo_autotrack::STEER_SETTLE_GRACE_MS + 10_000,
                &bots::Settings::default(),
                |ctx| bots::todo_autotrack::requeue_uncovered_steers_on_ready(ctx, &bot.id, Some(&key)),
            );
            assert_eq!(requeued, 0, "steer_requested/start_not_observed is not redelivered later");
            let todo_count: i64 = history
                .db()
                .unwrap()
                .query_row("SELECT count(*) FROM bot_todos WHERE bot=?1", [&bot.id], |r| r.get(0))
                .unwrap();
            assert_eq!(todo_count, 0, "legacy working steer with started=false must roll back todo");
            srv.abort();
        }

        // 2. Idle fallback (deliver_steer_fallback) with started=false -> todo rolled back.
        {
            let (root, history) = bots::testing::journal(&["Main"]);
            let key = bots::testing::session(&history, "Main", "t1");
            let bot = bots::testing::bot(&history, "Main");
            let sock = root.path().join("idle-fallback.sock");
            let srv = spawn_start_not_observed_core(&sock, "idle", false, bot.agent_name.clone(), key.clone()).await;
            let w = test_workspace(sock, history.clone());

            let resp = steer_turn(
                w,
                ("t1".into(), 1),
                Steer {
                    expected_human_task: None,
                    client_message_id: None,
                    expected_core: "core".into(),
                    reference: CURRENT_TURN.into(),
                    text: "Audit database migrations".into(),
                },
                vec![],
            )
            .await
            .unwrap();
            let body: serde_json::Value =
                serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
            assert_eq!(body["delivered"], json!(false));
            let todo_count: i64 = history
                .db()
                .unwrap()
                .query_row("SELECT count(*) FROM bot_todos WHERE bot=?1", [&bot.id], |r| r.get(0))
                .unwrap();
            assert_eq!(todo_count, 0, "idle fallback steer with started=false must roll back todo");
            srv.abort();
        }

        // 3. 409 status_mismatch race fallback (deliver_steer_fallback) with started=false -> todo rolled back.
        {
            let (root, history) = bots::testing::journal(&["Main"]);
            let key = bots::testing::session(&history, "Main", "t1");
            let bot = bots::testing::bot(&history, "Main");
            let sock = root.path().join("race-fallback.sock");
            let srv = spawn_start_not_observed_core(&sock, "working", true, bot.agent_name.clone(), key.clone()).await;
            let w = test_workspace(sock, history.clone());

            let resp = steer_turn(
                w,
                ("t1".into(), 1),
                Steer {
                    expected_human_task: None,
                    client_message_id: None,
                    expected_core: "core".into(),
                    reference: CURRENT_TURN.into(),
                    text: "Investigate cache eviction spikes".into(),
                },
                vec![],
            )
            .await
            .unwrap();
            let body: serde_json::Value =
                serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
            assert_eq!(body["delivered"], json!(false));
            let todo_count: i64 = history
                .db()
                .unwrap()
                .query_row("SELECT count(*) FROM bot_todos WHERE bot=?1", [&bot.id], |r| r.get(0))
                .unwrap();
            assert_eq!(todo_count, 0, "409 race fallback with started=false must roll back todo");
            srv.abort();
        }
    }

    #[tokio::test]
    async fn async_accept_idle_returns_immediately_and_delivers_in_background() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let agent_name = bots::testing::bot(&history, "Main").agent_name;
        let agent_json = json!({
            "address": "t1", "created_ms": 1, "name": agent_name,
            "state": "live", "template": "fixture",
            "status": {"state": "idle"}, "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let socket = root.path().join("core.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let release_send = std::sync::Arc::new(tokio::sync::Notify::new());
        let send_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let sent_texts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let release_clone = release_send.clone();
        let started_clone = send_started.clone();
        let sent_clone = sent_texts.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let agent = agent_json.clone();
                let release = release_clone.clone();
                let started = started_clone.clone();
                let sent = sent_clone.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("");
                        let result = match method {
                            "hello" => json!({
                                "generation": 1, "version": "test", "core": {"id": "core"},
                                "methods": [
                                    "templates.list", "terminal.get", "terminal.list",
                                    "terminal.run", "terminal.read", "terminal.send",
                                    "terminal.interrupt", "terminal.kill", "terminal.keys"
                                ]
                            }),
                            "terminal.get" => agent.clone(),
                            "terminal.list" => json!({"terminals": [agent.clone()]}),
                            "terminal.read" => json!({"text": "> ", "complete": true}),
                            "templates.list" => json!({"templates": [{"name": "fixture", "description": "test"}]}),
                            "terminal.send" => {
                                started.notify_one();
                                release.notified().await;
                                sent.lock().unwrap().push(req["params"]["text"].as_str().unwrap_or("").to_owned());
                                json!({"status": "working", "started": true, "turn": 1})
                            }
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let resp = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                        let _ = writer.write_all(resp.as_bytes()).await;
                        let _ = writer.write_all(b"\n").await;
                    }
                });
            }
        });

        let w = test_workspace(socket, history.clone());
        let body: Message = serde_json::from_value(json!({
            "text": "Instant hello",
            "async_accept": true,
            "client_message_id": "msg-async-1"
        })).unwrap();
        // Must return immediately even while terminal.send is blocked on `release_send`.
        let resp = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            send_message(w.clone(), "t1".into(), 1, body, vec![]),
        ).await.expect("async_accept must not block on slow Core delivery").unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let payload: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap(),
        ).unwrap();
        assert!(payload.get("delivered").is_none());
        assert_eq!(payload["queued"], json!(true));
        assert_eq!(payload["priority"], json!("person"));
        assert_eq!(payload["accepted_async"], json!(true));
        let task_id = payload["task_id"].as_i64().unwrap();

        // Duplicate client_message_id must deduplicate to the same task_id.
        let dup_body: Message = serde_json::from_value(json!({
            "text": "Instant hello",
            "async_accept": true,
            "client_message_id": "msg-async-1"
        })).unwrap();
        let dup_resp = send_message(w.clone(), "t1".into(), 1, dup_body, vec![]).await.unwrap();
        let dup_payload: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(dup_resp.into_body(), 64 * 1024).await.unwrap(),
        ).unwrap();
        assert_eq!(dup_payload["task_id"], json!(task_id));
        assert_eq!(dup_payload["deduplicated"], json!(true));

        // Background delivery should reach terminal.send and finish once released.
        tokio::time::timeout(std::time::Duration::from_secs(2), send_started.notified())
            .await.expect("background task should start terminal.send");
        release_send.notify_one();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let state: String = history.db().unwrap()
                .query_row("SELECT state FROM journal WHERE id=?1", [task_id], |r| r.get(0))
                .unwrap();
            if state == "sent" {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "journal should transition to sent, stuck at {state}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let pending_state: String = history.db().unwrap()
            .query_row("SELECT state FROM person_pending WHERE task=?1", [task_id], |r| r.get(0))
            .unwrap();
        assert_eq!(pending_state, "delivered");
        assert_eq!(sent_texts.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn async_accept_busy_triggers_fast_desk_and_preemption() {
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let bot = bots::testing::bot(&history, "Main");
        history.db().unwrap().execute(
            "UPDATE journal SET text='[From SwarmHub] Your helper finished.', at_ms=1
             WHERE launch_key=?1",
            [&key],
        ).unwrap();
        let terminal = json!({
            "address": "t1", "created_ms": 42, "name": bot.agent_name, "state": "live",
            "template": "antigravity", "status": {"state": "working", "app": "antigravity"},
            "labels": {"swarmhub.workspace": "agent"}
        });
        let socket = root.path().join("core.sock");
        let (sent, sent_notice, server) = spawn_mock_core(&socket, terminal);
        let w = test_workspace(socket, history.clone());
        let body = serde_json::from_value(json!({"text": "Follow-up", "async_accept": true})).unwrap();
        let response = send_message_inner(w, "t1".into(), 42, body, vec![]).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let payload: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap(),
        ).unwrap();
        assert_eq!(payload["accepted_async"], json!(true));
        assert_eq!(payload["queued"], json!(true));
        assert_eq!(payload["priority"], json!("person"));
        tokio::time::timeout(std::time::Duration::from_secs(2), sent_notice.notified())
            .await.expect("the busy helper turn should receive a preemption steer");
        assert_eq!(sent.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn async_accept_background_failure_marks_not_sent_and_clears_client_message_id() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let agent_name = bots::testing::bot(&history, "Main").agent_name;
        let agent_json = json!({
            "address": "t1", "created_ms": 1, "name": agent_name,
            "state": "live", "template": "fixture",
            "status": {"state": "idle"}, "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let socket = root.path().join("core.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let agent = agent_json.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("");
                        let resp = match method {
                            "hello" => json!({"jsonrpc": "2.0", "id": id, "result": {
                                "generation": 1, "version": "test", "core": {"id": "core"},
                                "methods": [
                                    "templates.list", "terminal.get", "terminal.list",
                                    "terminal.run", "terminal.read", "terminal.send",
                                    "terminal.interrupt", "terminal.kill", "terminal.keys"
                                ]
                            }}),
                            "terminal.get" => json!({"jsonrpc": "2.0", "id": id, "result": agent.clone()}),
                            "terminal.read" => json!({"jsonrpc": "2.0", "id": id, "result": {"text": "> ", "complete": true}}),
                            "templates.list" => json!({"jsonrpc": "2.0", "id": id, "result": {"templates": [{"name": "fixture", "description": "test"}]}}),
                            "terminal.send" => json!({
                                "jsonrpc": "2.0", "id": id,
                                "error": {"code": -32000, "message": "Terminal rejected input", "data": {"kind": "invalid_params"}}
                            }),
                            other => panic!("unexpected mock core method: {other}"),
                        }.to_string();
                        let _ = writer.write_all(resp.as_bytes()).await;
                        let _ = writer.write_all(b"\n").await;
                    }
                });
            }
        });

        let w = test_workspace(socket, history.clone());
        let body: Message = serde_json::from_value(json!({
            "text": "Will fail",
            "async_accept": true,
            "client_message_id": "msg-fail-1"
        })).unwrap();
        let resp = send_message(w.clone(), "t1".into(), 1, body, vec![]).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let payload: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap(),
        ).unwrap();
        let task_id = payload["task_id"].as_i64().unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let row: (String, Option<String>) = history.db().unwrap()
                .query_row("SELECT state, client_message_id FROM journal WHERE id=?1", [task_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            if row.0 == "not_sent" {
                assert_eq!(row.1, None, "client_message_id must be cleared on not_sent for clean retry");
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "journal should transition to not_sent, stuck at {}", row.0);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let pending_state: String = history.db().unwrap()
            .query_row("SELECT state FROM person_pending WHERE task=?1", [task_id], |r| r.get(0))
            .unwrap();
        assert_eq!(pending_state, "failed");
        server.abort();
    }

    #[tokio::test]
    async fn async_accept_concurrent_sends_deliver_in_fifo_order_without_duplicates() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (root, history) = bots::testing::journal(&["Main"]);
        let key = bots::testing::session(&history, "Main", "t1");
        let bot = bots::testing::bot(&history, "Main");
        let agent_json = json!({
            "address": "t1", "created_ms": 1, "name": bot.agent_name,
            "state": "live", "template": "fixture",
            "status": {"state": "idle"}, "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let socket = root.path().join("core.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let sent_texts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sent_clone = sent_texts.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let agent = agent_json.clone();
                let sent = sent_clone.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("");
                        let result = match method {
                            "hello" => json!({
                                "generation": 1, "version": "test", "core": {"id": "core"},
                                "methods": [
                                    "templates.list", "terminal.get", "terminal.list",
                                    "terminal.run", "terminal.read", "terminal.send",
                                    "terminal.interrupt", "terminal.kill", "terminal.keys"
                                ]
                            }),
                            "terminal.get" => agent.clone(),
                            "terminal.list" => json!({"terminals": [agent.clone()]}),
                            "terminal.read" => json!({"text": "> ", "complete": true}),
                            "templates.list" => json!({"templates": [{"name": "fixture", "description": "test"}]}),
                            "terminal.send" => {
                                sent.lock().unwrap().push(req["params"]["text"].as_str().unwrap_or("").to_owned());
                                json!({"status": "working", "started": true, "turn": 1})
                            }
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let resp = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                        let _ = writer.write_all(resp.as_bytes()).await;
                        let _ = writer.write_all(b"\n").await;
                    }
                });
            }
        });

        let w = test_workspace(socket, history.clone());
        bots::desk::start_serving(w.clone());

        // Send two non-coalescing slash commands via async_accept to verify strict FIFO
        // ordering and zero duplicate deliveries across dispatch_person_now and the desk loop.
        let b1: Message = serde_json::from_value(json!({"text": "/first", "async_accept": true})).unwrap();
        let b2: Message = serde_json::from_value(json!({"text": "/second", "async_accept": true})).unwrap();
        let r1 = send_message(w.clone(), "t1".into(), 1, b1, vec![]).await.unwrap();
        let r2 = send_message(w.clone(), "t1".into(), 1, b2, vec![]).await.unwrap();
        assert_eq!(r1.status(), StatusCode::ACCEPTED);
        assert_eq!(r2.status(), StatusCode::ACCEPTED);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if sent_texts.lock().unwrap().len() >= 2 {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "both messages should deliver");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Brief settle to ensure no duplicate 3rd delivery occurs.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let texts = sent_texts.lock().unwrap().clone();
        assert_eq!(texts.len(), 2, "expected exact 2 deliveries, got {texts:?}");
        assert!(texts[0].contains("/first"), "expected /first first, got {texts:?}");
        assert!(texts[1].contains("/second"), "expected /second second, got {texts:?}");

        server.abort();
    }

    #[tokio::test]
    async fn oauth_callback_allows_forwarded_loopback_host_and_blocks_spoofing() {
        let (root, history) = crate::bots::testing::journal(&[]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let forwarded_port: u16 = if address.port() == 49152 { 49153 } else { 49152 };
        let mut workspace = test_workspace(root.path().join("core.sock"), history);
        workspace.port = address.port();
        workspace.token = "test-token".into();
        let server = tokio::spawn(async move {
            axum::serve(listener, workspace_router(workspace))
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let base = format!("http://{address}");

        // 1. Unified and legacy OAuth callbacks (plus Gmail result pages) pass middleware
        //    on forwarded loopback Host headers without Bearer / SSH-Forward / Origin.
        for path in [
            gmail_oauth::CALLBACK_PATH,
            gmail_oauth::LEGACY_CALLBACK_PATH,
            gdrive_oauth::LEGACY_CALLBACK_PATH,
            gcal_oauth::LEGACY_CALLBACK_PATH,
        ] {
            for host in [
                format!("127.0.0.1:{forwarded_port}"),
                format!("localhost:{forwarded_port}"),
                format!("[::1]:{forwarded_port}"),
            ] {
                let res = client
                    .get(format!("{base}{path}?state=unknown-state&code=abc"))
                    .header(header::HOST, &host)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    res.status(),
                    StatusCode::OK,
                    "expected 200 for GET {path} with Host: {host}"
                );
                assert_eq!(
                    res.headers()
                        .get(header::REFERRER_POLICY)
                        .and_then(|v| v.to_str().ok()),
                    Some("no-referrer"),
                    "expected no-referrer for GET {path} with Host: {host}"
                );
            }
        }

        // Gmail OAuth redirects to /gmail/oauth/connected on success; that page must also load over the tunnel.
        for host in [
            format!("127.0.0.1:{forwarded_port}"),
            format!("localhost:{forwarded_port}"),
            format!("[::1]:{forwarded_port}"),
        ] {
            let res = client
                .get(format!("{base}{}", gmail_oauth::CONNECTED_PATH))
                .header(header::HOST, &host)
                .send()
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::OK,
                "expected 200 for GET /gmail/oauth/connected with Host: {host}"
            );
        }

        // 2. Pending OAuth state bound to forwarded_port completes through the unified callback,
        //    while pending state bound to a different port is rejected with 403 on the forwarded host.
        let creds = google_oauth_broker::Credentials::Custom {
            client_id: "test-client-id".into(),
            client_secret: "test-client-secret".into(),
            source: "test",
        };
        let matching_url = gdrive_oauth::global_flows()
            .begin(
                &creds,
                gdrive_oauth::redirect_uri_for_port(forwarded_port),
                "Tunnel".into(),
                false,
                None,
            )
            .unwrap();
        let matching_state = matching_url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let res = client
            .get(format!(
                "{base}{}?state={matching_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{forwarded_port}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.text().await.unwrap();
        assert!(
            body.contains("Google Drive") && body.contains("access_denied"),
            "expected gdrive callback response, got: {body}"
        );

        let mismatched_url = gdrive_oauth::global_flows()
            .begin(
                &creds,
                gdrive_oauth::redirect_uri_for_port(address.port()),
                "Direct".into(),
                false,
                None,
            )
            .unwrap();
        let mismatched_state = mismatched_url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let res = client
            .get(format!(
                "{base}{}?state={mismatched_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{forwarded_port}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::FORBIDDEN,
            "forwarded host port mismatching pending redirect_uri must return 403"
        );
        // The 403 must NOT have consumed the pending state: retrying on the legitimate host succeeds.
        let res = client
            .get(format!(
                "{base}{}?state={mismatched_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{}", address.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "pending OAuth state must remain intact after a 403 host mismatch"
        );
        let body = res.text().await.unwrap();
        assert!(
            body.contains("Google Drive") && body.contains("access_denied"),
            "expected gdrive callback response after legitimate retry, got: {body}"
        );

        // 3. Rejects non-loopback Host headers with 403 (DNS rebinding / Host spoofing).
        for bad_host in [
            format!("evil.test:{forwarded_port}"),
            format!("127.0.0.1.evil.test:{forwarded_port}"),
            "127.0.0.1:0".to_owned(),
        ] {
            let res = client
                .get(format!("{base}{}?state=unknown", gmail_oauth::CALLBACK_PATH))
                .header(header::HOST, &bad_host)
                .send()
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "expected 403 for Host: {bad_host}"
            );
        }

        // 4. Rejects Origin header (cross-origin XHR/fetch) with 403 on both forwarded and direct ports.
        for host in [
            format!("127.0.0.1:{forwarded_port}"),
            format!("127.0.0.1:{}", address.port()),
        ] {
            let res = client
                .get(format!("{base}{}?state=unknown", gmail_oauth::CALLBACK_PATH))
                .header(header::HOST, &host)
                .header(header::ORIGIN, "https://evil.test")
                .send()
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "expected 403 when Origin header is present with Host: {host}"
            );
        }

        // 5. Rejects non-GET methods (POST) on callback routes with 403.
        for path in [
            gmail_oauth::CALLBACK_PATH,
            gmail_oauth::LEGACY_CALLBACK_PATH,
            gdrive_oauth::LEGACY_CALLBACK_PATH,
            gcal_oauth::LEGACY_CALLBACK_PATH,
        ] {
            let res = client
                .post(format!("{base}{path}?state=unknown"))
                .header(header::HOST, format!("127.0.0.1:{forwarded_port}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "expected 403 for POST {path}"
            );
        }

        // 6. Non-callback routes with forwarded Host and no ssh-forward/Bearer still return 403.
        for route in ["/api/health", "/api/workspace"] {
            let res = client
                .get(format!("{base}{route}"))
                .header(header::HOST, format!("127.0.0.1:{forwarded_port}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "expected 403 for non-callback route {route} on forwarded Host"
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn oauth_callback_remote_host_and_non_destructive_403() {
        let (root, history) = crate::bots::testing::journal(&[]);
        {
            let db = history.db().unwrap();
            save_remote_host(&db, "mybox.tail123.ts.net:8444").unwrap();
            save_remote_host(&db, "other.tail123.ts.net:8444").unwrap();
            save_remote_host(&db, "proxy.tail123.ts.net").unwrap();
        }
        let history_path = history.file().to_path_buf();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let wrong_port: u16 = if address.port() == 49154 { 49155 } else { 49154 };
        let mut workspace = test_workspace(root.path().join("core.sock"), history);
        workspace.port = address.port();
        workspace.token = "test-token".into();
        let server = tokio::spawn(async move {
            axum::serve(listener, workspace_router(workspace))
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let base = format!("http://{address}");
        let creds = google_oauth_broker::Credentials::Custom {
            client_id: "test-client-id".into(),
            client_secret: "test-client-secret".into(),
            source: "test",
        };
        let extract_state = |url: &reqwest::Url| -> String {
            url.query_pairs()
                .find(|(k, _)| k == "state")
                .unwrap()
                .1
                .into_owned()
        };

        // 1. Configured remote Host matching explicit-port redirect_uri succeeds, while a
        //    different configured remote Host returns 403 WITHOUT consuming the pending state.
        let remote_redirect = format!(
            "https://mybox.tail123.ts.net:8444{}",
            gmail_oauth::CALLBACK_PATH
        );
        let remote_url = gdrive_oauth::global_flows()
            .begin(&creds, remote_redirect, "Remote".into(), false, None)
            .unwrap();
        let remote_state = extract_state(&remote_url);

        // Mismatched configured remote host -> 403, state preserved.
        let res = client
            .get(format!(
                "{base}{}?state={remote_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, "other.tail123.ts.net:8444")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Unconfigured host -> 403, state preserved.
        let res = client
            .get(format!(
                "{base}{}?state={remote_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, "evil.test:8444")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Legitimate configured remote host (case-insensitive) -> 200 OK, state completes.
        let res = client
            .get(format!(
                "{base}{}?state={remote_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, "MYBOX.tail123.ts.net:8444")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.text().await.unwrap();
        assert!(
            body.contains("Google Drive") && body.contains("access_denied"),
            "expected remote gdrive callback response, got: {body}"
        );
        assert!(
            gdrive_oauth::take_pending(&remote_state).unwrap().is_none(),
            "legitimate remote callback must consume pending state"
        );

        // 2. Configured remote Host with default HTTPS port (no `:443` in Host or redirect_uri).
        let default_port_url = gdrive_oauth::global_flows()
            .begin(
                &creds,
                format!("https://proxy.tail123.ts.net{}", gmail_oauth::CALLBACK_PATH),
                "Proxy".into(),
                false,
                None,
            )
            .unwrap();
        let default_port_state = extract_state(&default_port_url);
        let res = client
            .get(format!(
                "{base}{}?state={default_port_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, "proxy.tail123.ts.net")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.text().await.unwrap();
        assert!(
            body.contains("Google Drive") && body.contains("access_denied"),
            "expected default-port remote gdrive callback response, got: {body}"
        );

        // Remote Host also allows Gmail result page, while still blocking unauthenticated /api/health.
        let res = client
            .get(format!("{base}{}", gmail_oauth::CONNECTED_PATH))
            .header(header::HOST, "mybox.tail123.ts.net:8444")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = client
            .get(format!("{base}/api/health"))
            .header(header::HOST, "mybox.tail123.ts.net:8444")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // 3. Non-destructive 403 across unified callback (Gmail + Calendar) and all 3 legacy callbacks.
        // 3a. Unified callback: Gmail pending state.
        let (_, gmail_unified_state) = gmail_oauth::global_pending()
            .begin(
                &history_path,
                &creds,
                &format!("http://127.0.0.1:{}{}", address.port(), gmail_oauth::CALLBACK_PATH),
                "Work",
                false,
                "https://accounts.google.com/o/oauth2/v2/auth",
            )
            .unwrap();
        let res = client
            .get(format!(
                "{base}{}?state={gmail_unified_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{wrong_port}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = client
            .get(format!(
                "{base}{}?state={gmail_unified_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{}", address.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.text().await.unwrap();
        assert!(
            body.contains("Google authorization was not completed (access_denied)."),
            "expected Gmail access_denied after legitimate retry, got: {body}"
        );

        // 3b. Unified callback: Google Calendar pending state.
        let gcal_auth_url = reqwest::Url::parse("https://accounts.google.com/o/oauth2/v2/auth").unwrap();
        let gcal_unified_url = gcal_oauth::global_pending()
            .begin(
                &creds,
                &format!("http://127.0.0.1:{}{}", address.port(), gcal_oauth::CALLBACK_PATH),
                "Cal".into(),
                false,
                &gcal_auth_url,
            )
            .unwrap();
        let gcal_unified_state = extract_state(&gcal_unified_url);
        let res = client
            .get(format!(
                "{base}{}?state={gcal_unified_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{wrong_port}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = client
            .get(format!(
                "{base}{}?state={gcal_unified_state}&error=access_denied",
                gmail_oauth::CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{}", address.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.text().await.unwrap();
        assert!(
            body.contains("Google Calendar") && body.contains("access_denied"),
            "expected gcal callback response after legitimate retry, got: {body}"
        );

        // 3c. Legacy Gmail callback.
        let (_, gmail_legacy_state) = gmail_oauth::global_pending()
            .begin(
                &history_path,
                &creds,
                &format!(
                    "http://127.0.0.1:{}{}",
                    address.port(),
                    gmail_oauth::LEGACY_CALLBACK_PATH
                ),
                "Work",
                false,
                "https://accounts.google.com/o/oauth2/v2/auth",
            )
            .unwrap();
        let res = client
            .get(format!(
                "{base}{}?state={gmail_legacy_state}&error=access_denied",
                gmail_oauth::LEGACY_CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{wrong_port}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = client
            .get(format!(
                "{base}{}?state={gmail_legacy_state}&error=access_denied",
                gmail_oauth::LEGACY_CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{}", address.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.text().await.unwrap();
        assert!(
            body.contains("Google authorization was not completed (access_denied)."),
            "expected legacy Gmail callback to succeed after 403, got: {body}"
        );

        // 3d. Legacy Google Drive callback (no `error` query param so state check runs first).
        let gdrive_legacy_url = gdrive_oauth::global_flows()
            .begin(
                &creds,
                format!(
                    "http://127.0.0.1:{}{}",
                    address.port(),
                    gdrive_oauth::LEGACY_CALLBACK_PATH
                ),
                "DriveLegacy".into(),
                false,
                None,
            )
            .unwrap();
        let gdrive_legacy_state = extract_state(&gdrive_legacy_url);
        let res = client
            .get(format!(
                "{base}{}?state={gdrive_legacy_state}",
                gdrive_oauth::LEGACY_CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{wrong_port}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = client
            .get(format!(
                "{base}{}?state={gdrive_legacy_state}",
                gdrive_oauth::LEGACY_CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{}", address.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.text().await.unwrap();
        assert!(
            body.contains("Missing OAuth authorization code."),
            "expected legacy Drive callback to retain state after 403, got: {body}"
        );

        // 3e. Legacy Google Calendar callback (no `error` query param so state check runs first).
        let gcal_legacy_url = gcal_oauth::global_pending()
            .begin(
                &creds,
                &format!(
                    "http://127.0.0.1:{}{}",
                    address.port(),
                    gcal_oauth::LEGACY_CALLBACK_PATH
                ),
                "CalLegacy".into(),
                false,
                &gcal_auth_url,
            )
            .unwrap();
        let gcal_legacy_state = extract_state(&gcal_legacy_url);
        let res = client
            .get(format!(
                "{base}{}?state={gcal_legacy_state}",
                gcal_oauth::LEGACY_CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{wrong_port}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = client
            .get(format!(
                "{base}{}?state={gcal_legacy_state}",
                gcal_oauth::LEGACY_CALLBACK_PATH
            ))
            .header(header::HOST, format!("127.0.0.1:{}", address.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.text().await.unwrap();
        assert!(
            !body.contains("session expired or is invalid"),
            "expected legacy Calendar callback to retain state after 403, got: {body}"
        );

        server.abort();
    }
}

/// Files go to the backend that runs the session.
#[cfg(test)]
mod staging_tests {
    use super::*;
    use crate::{
        core::Terminal,
        holder::{
            auth::bind_private_socket,
            protocol::SessionMode,
            server::{HolderConfig, HolderServer},
        },
        sessions::holder::{HolderBackend, set_holder_for_test},
    };
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
        sync::watch,
    };

    /// A Core that runs `on_core`, and a holder that runs `on_holder`, which this Core does not know.
    pub(super) struct Desk {
        pub(super) w: Workspace,
        pub(super) on_core: Terminal,
        pub(super) on_holder: Terminal,
        /// The names of the files that Core was asked to stage.
        pub(super) puts: Arc<Mutex<Vec<String>>>,
        /// Every call to Core: its method and the terminal it names.
        pub(super) calls: Arc<Mutex<Vec<(String, String)>>>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
        _stop: watch::Sender<bool>,
        _dirs: [tempfile::TempDir; 2],
    }

    impl Desk {
        /// Ends the holder's program, which would outlive the test.
        pub(super) async fn close(&self) {
            let _ = self.w.end_agent(&self.on_holder).await;
        }
    }

    impl Drop for Desk {
        fn drop(&mut self) {
            self.tasks.iter().for_each(|task| task.abort());
        }
    }

    fn fake_core(
        socket: &std::path::Path,
        terminal: serde_json::Value,
        puts: Arc<Mutex<Vec<String>>>,
        calls: Arc<Mutex<Vec<(String, String)>>>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (terminal, puts, calls) = (terminal.clone(), puts.clone(), calls.clone());
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let params = &req["params"];
                        let known = params["terminal"] == terminal["address"];
                        calls.lock().unwrap().push((
                            req["method"].as_str().unwrap_or("").to_owned(),
                            params["terminal"].as_str().unwrap_or("").to_owned(),
                        ));
                        let result = match req["method"].as_str().unwrap_or("") {
                            "hello" => Some(json!({"generation":1,"version":"test","core":{"id":"core"},"methods":[
                                "templates.list","terminal.get","terminal.list","terminal.run","terminal.read",
                                "terminal.send","terminal.interrupt","terminal.kill","terminal.put"]})),
                            "terminal.get" if known => Some(terminal.clone()),
                            // Core lists no session, as in a workspace whose sessions are all in the holder.
                            "terminal.list" => Some(json!({"terminals": []})),
                            "templates.list" => Some(json!({"templates": []})),
                            "terminal.interrupt" if known => Some(json!({"outcome": "stopped"})),
                            "terminal.kill" if known => {
                                let mut ended = terminal.clone();
                                ended["state"] = json!("exited");
                                Some(ended)
                            }
                            "terminal.put" if known => {
                                let name = params["name"].as_str().unwrap().to_owned();
                                let path = format!("/core/{name}");
                                puts.lock().unwrap().push(name);
                                // Every file in these tests has five bytes.
                                Some(json!({"path": path, "bytes": 5}))
                            }
                            _ => None,
                        };
                        let reply = match result {
                            Some(result) => json!({"jsonrpc":"2.0","id":req["id"],"result":result}),
                            None => json!({"jsonrpc":"2.0","id":req["id"],"error":{
                                "code":-32000,"message":"terminal not found","data":{"kind":"not_found"}}}),
                        };
                        let _ = writer.write_all(format!("{reply}\n").as_bytes()).await;
                    }
                });
            }
        })
    }

    pub(super) async fn desk() -> Desk {
        // A socket path has to be short.
        let hdir = tempfile::Builder::new().prefix("shld-put-").tempdir_in("/tmp").unwrap();
        let hsock = hdir.path().join("st").join("h.sock");
        let hlistener = bind_private_socket(&hsock).unwrap();
        let server = HolderServer::new(HolderConfig::default()).unwrap();
        let (stop, stopped) = watch::channel(false);
        let mut tasks = vec![tokio::spawn(async move {
            let _ = server.serve(hlistener, stopped).await;
        })];

        let (scratch, history) = bots::testing::journal(&["Builder"]);
        let key = bots::testing::session(&history, "Builder", "t1");
        let terminal = json!({
            "address": "t1", "created_ms": 42, "name": bots::testing::bot(&history, "Builder").agent_name,
            "state": "live", "template": "fixture", "status": {"state": "idle"},
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let puts = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let socket = scratch.path().join("core.sock");
        tasks.push(fake_core(&socket, terminal.clone(), puts.clone(), calls.clone()));

        let holder = HolderBackend::new(hsock, 1, "ws-put", Some(history.clone()));
        set_holder_for_test(&history, holder.clone());
        let on_holder = holder
            .spawn_direct(
                "kept".into(),
                "lk-put".into(),
                "/bin/sh".into(),
                vec!["-c".into(), "sleep 60".into()],
                None,
                BTreeMap::new(),
                SessionMode::Pipe,
                BTreeMap::new(),
            )
            .await
            .unwrap();
        Desk {
            w: super::steer_turn_tests::test_workspace(socket, history),
            on_core: serde_json::from_value(terminal).unwrap(),
            on_holder,
            puts,
            calls,
            tasks,
            _stop: stop,
            _dirs: [hdir, scratch],
        }
    }

    pub(super) fn upload(name: &str, data: &'static [u8]) -> groups::Upload {
        groups::Upload { name: name.into(), data: Bytes::from_static(data) }
    }

    /// The paths that a message gives the agent.
    fn paths(message: &str) -> Vec<String> {
        let files: Vec<serde_json::Value> = serde_json::from_str(message.lines().last().unwrap()).unwrap();
        files.iter().map(|file| file["path"].as_str().unwrap().to_owned()).collect()
    }

    #[tokio::test]
    async fn the_files_of_a_message_are_staged_where_its_session_runs() {
        let desk = desk().await;
        let files = [upload("image.png", b"first"), upload("image.png", b"other")];

        let message = stage_message(&desk.w, &desk.on_holder, "core", "Look at these.", &files).await.unwrap();
        let staged: Vec<_> = paths(&message).iter().map(|path| std::fs::read(path).unwrap()).collect();
        assert_eq!(staged, [b"first".to_vec(), b"other".to_vec()], "each file keeps its own path");
        assert!(desk.puts.lock().unwrap().is_empty(), "Core was given the files of a holder session");

        let message = stage_message(&desk.w, &desk.on_core, "core", "Look at this.", &files[..1]).await.unwrap();
        assert_eq!(paths(&message), ["/core/image.png"]);
        assert_eq!(*desk.puts.lock().unwrap(), ["image.png"]);
        desk.close().await;
    }

    #[tokio::test]
    async fn an_upload_is_staged_where_its_session_runs() {
        let desk = desk().await;
        let attach = async |agent: &Terminal| {
            let reply = attach_file(
                State(desk.w.clone()),
                Path((agent.address.clone(), agent.created_ms)),
                Query(AttachmentQuery { name: "note.txt".into() }),
                Bytes::from_static(b"hello"),
            )
            .await
            .unwrap()
            .into_response();
            assert_eq!(reply.status(), StatusCode::CREATED);
            let body = axum::body::to_bytes(reply.into_body(), 64 * 1024).await.unwrap();
            let saved: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(saved["bytes"], 5);
            saved["path"].as_str().unwrap().to_owned()
        };

        assert_eq!(std::fs::read(attach(&desk.on_holder).await).unwrap(), b"hello");
        assert!(desk.puts.lock().unwrap().is_empty(), "Core was given the file of a holder session");
        assert_eq!(attach(&desk.on_core).await, "/core/note.txt");
        assert_eq!(*desk.puts.lock().unwrap(), ["note.txt"]);
        desk.close().await;
    }
}

/// A person's message or steer goes to the backend that runs the session.
#[cfg(test)]
mod holder_message_tests {
    use super::*;
    use crate::{
        dispatch::structured::{self, Protocol, Wire},
        staging_tests::{Desk, desk, upload},
    };
    use serde_json::Value;
    use tokio::sync::mpsc;

    struct FakeProvider(mpsc::Sender<Value>, mpsc::Receiver<Value>);
    impl Wire for FakeProvider {
        async fn send(&mut self, frame: Value) -> std::io::Result<()> {
            self.0.send(frame).await.map_err(std::io::Error::other)
        }
        async fn recv(&mut self) -> std::io::Result<Value> {
            self.1.recv().await.ok_or_else(|| std::io::ErrorKind::UnexpectedEof.into())
        }
    }

    fn message(text: &str) -> Message {
        serde_json::from_value(json!({"text": text})).unwrap()
    }

    fn guidance(text: &str) -> Steer {
        Steer {
            expected_human_task: None,
            client_message_id: None,
            expected_core: "core".into(),
            reference: CURRENT_TURN.into(),
            text: text.into(),
        }
    }

    async fn body(response: Response) -> Value {
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap()).unwrap()
    }

    /// The tasks recorded for the holder session: text and state.
    fn recorded(desk: &Desk) -> Vec<(String, String)> {
        let db = desk.w.history.db().unwrap();
        let mut tasks = db
            .prepare("SELECT text,state FROM journal WHERE address=?1 ORDER BY id")
            .unwrap();
        let rows = tasks
            .query_map([&desk.on_holder.address], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        rows
    }

    fn staged(desk: &Desk) -> PathBuf {
        desk.w.history.file().with_file_name("holder-staged").join(&desk.on_holder.address)
    }

    /// Core was not asked about the holder session, and nothing was typed or staged through it.
    fn assert_core_left_alone(desk: &Desk) {
        let calls = desk.calls.lock().unwrap();
        assert!(calls.iter().all(|(_, terminal)| *terminal != desk.on_holder.address), "{calls:?}");
        assert!(calls.iter().all(|(method, _)| method != "terminal.send"), "{calls:?}");
        assert!(desk.puts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_holder_session_without_a_structured_transport_is_refused_before_anything_is_recorded() {
        let desk = desk().await;
        let (address, created) = (desk.on_holder.address.clone(), desk.on_holder.created_ms);
        let files = || vec![upload("image.png", b"first")];

        let sent = send_message_inner(desk.w.clone(), address.clone(), created, message("Hello"), files()).await;
        assert!(matches!(sent, Err(ApiError::Conflict(HOLDER_UNSTRUCTURED))));
        let steered = steer_turn(desk.w.clone(), (address, created), guidance("Hello"), files()).await;
        assert!(matches!(steered, Err(ApiError::Conflict(HOLDER_UNSTRUCTURED))));

        assert!(recorded(&desk).is_empty());
        assert!(!staged(&desk).exists());
        assert_core_left_alone(&desk);
        desk.close().await;
    }

    #[tokio::test]
    async fn a_session_is_looked_up_by_its_exact_address_on_the_backend_that_runs_it() {
        let desk = desk().await;
        let (address, created) = (desk.on_holder.address.as_str(), desk.on_holder.created_ms);
        let key = desk.on_holder.launch_key().unwrap();
        Protocol::Codex.pin(&desk.w.history.db().unwrap(), key).unwrap();

        let found = messaged_agent(&desk.w, address, created).await.unwrap();
        assert!(found.is_holder());
        assert_eq!(found.launch_key(), Some(key));
        let other_name = messaged_agent(&desk.w, &format!("holder:{key}"), created).await;
        assert!(matches!(other_name, Err(ApiError::Core(Failure::Missing))));
        assert_core_left_alone(&desk);

        let found = messaged_agent(&desk.w, "t1", 42).await.unwrap();
        assert!(!found.is_holder());
        assert!(messaged_agent(&desk.w, address, created + 1).await.is_err(), "another start of the session");
        desk.close().await;
    }

    #[tokio::test]
    async fn a_message_and_a_steer_reach_a_structured_holder_session() {
        let desk = desk().await;
        let (address, created) = (desk.on_holder.address.clone(), desk.on_holder.created_ms);
        let key = desk.on_holder.launch_key().unwrap().to_owned();
        let history = desk.w.history.clone();
        Protocol::Codex.pin(&history.db().unwrap(), &key).unwrap();

        let (out, mut frames) = mpsc::channel(8);
        let (replies, input) = mpsc::channel(8);
        let provider = structured::serve(FakeProvider(out, input), Protocol::Codex, history.file(), &key, "root");
        let person = async {
            structured::bind(&history, &desk.on_holder, &key).await.unwrap();

            let start = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], "turn/start");
                replies.send(json!({"id":frame["id"],"result":{"turn":{"id":"t"}}})).await.unwrap();
                replies
                    .send(json!({"method":"turn/started","params":{"threadId":"root","turn":{"id":"t"}}}))
                    .await
                    .unwrap();
                frame["params"]["input"][0]["text"].as_str().unwrap().to_owned()
            };
            let (sent, prompt) = tokio::join!(
                send_message_inner(
                    desk.w.clone(),
                    address.clone(),
                    created,
                    message("Build it"),
                    vec![upload("image.png", b"first")],
                ),
                start,
            );
            assert_eq!(body(sent.unwrap()).await["started"], true);
            assert!(prompt.contains("Build it"), "{prompt}");
            assert!(prompt.contains(staged(&desk).to_str().unwrap()), "{prompt}");

            let accept = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], "turn/steer");
                assert_eq!(frame["params"]["expectedTurnId"], "t");
                replies.send(json!({"id":frame["id"],"result":{"turnId":"t"}})).await.unwrap();
                frame["params"]["input"][0]["text"].as_str().unwrap().to_owned()
            };
            let (steered, prompt) = tokio::join!(
                steer_turn(desk.w.clone(), (address.clone(), created), guidance("Use the new icon"), vec![]),
                accept,
            );
            assert_eq!(body(steered.unwrap()).await["delivered"], true);
            assert!(prompt.contains("Use the new icon"), "{prompt}");
        };
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::select! {
                exit = provider => panic!("the provider ended first: {:?}", exit.err()),
                () = person => {}
            }
        })
        .await
        .expect("the structured session did not answer");

        assert_eq!(
            recorded(&desk),
            [
                ("Build it".to_owned(), "sent".to_owned()),
                ("Use the new icon".to_owned(), "sent".to_owned()),
            ]
        );
        assert_core_left_alone(&desk);
        assert!(staged(&desk).exists());
        desk.close().await;
        assert!(!staged(&desk).exists(), "the files of an ended session stay behind");
    }

    #[tokio::test]
    async fn a_steer_for_an_acp_holder_session_waits_for_its_next_turn() {
        let desk = desk().await;
        let (address, created) = (desk.on_holder.address.clone(), desk.on_holder.created_ms);
        let key = desk.on_holder.launch_key().unwrap();
        Protocol::Acp.pin(&desk.w.history.db().unwrap(), key).unwrap();

        let steered = steer_turn(desk.w.clone(), (address.clone(), created), guidance("Then the tests"), vec![]).await;
        let answer = body(steered.unwrap()).await;
        assert_eq!((&answer["delivered"], &answer["queued"]), (&json!(false), &json!(true)));
        let waiting: (String, u64, i64, String) = desk
            .w
            .history
            .db()
            .unwrap()
            .query_row("SELECT address,created_ms,task,prompt FROM person_pending", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap();
        assert_eq!(waiting, (address, created, answer["task_id"].as_i64().unwrap(), "Then the tests".into()));
        assert_core_left_alone(&desk);
        desk.close().await;
    }

    async fn roster(desk: &Desk) -> Value {
        workspace_state(State(desk.w.clone()), Query(WorkspaceQuery::default())).await.unwrap().0
    }

    fn calls(desk: &Desk) -> Vec<(String, String)> {
        std::mem::take(&mut *desk.calls.lock().unwrap())
    }

    #[tokio::test]
    async fn the_roster_lists_a_holder_session_when_core_lists_none() {
        let desk = desk().await;
        let state = roster(&desk).await;
        let agents = state["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 1, "{agents:?}");
        assert_eq!(agents[0]["address"], json!(desk.on_holder.address));
        assert_eq!(agents[0]["created_ms"], json!(desk.on_holder.created_ms));
        assert_eq!(agents[0]["state"], "live");
        assert_eq!(state["core"], "core");
        assert_core_left_alone(&desk);
        desk.close().await;
    }

    #[tokio::test]
    async fn stop_and_end_of_a_holder_session_make_no_call_to_core() {
        let desk = desk().await;
        let target = || Path((desk.on_holder.address.clone(), desk.on_holder.created_ms));
        let key = desk.on_holder.launch_key().unwrap().to_owned();
        let history = desk.w.history.clone();
        Protocol::Codex.pin(&history.db().unwrap(), &key).unwrap();

        let (out, mut frames) = mpsc::channel(8);
        let (replies, input) = mpsc::channel(8);
        let provider = structured::serve(FakeProvider(out, input), Protocol::Codex, history.file(), &key, "root");
        let person = async {
            structured::bind(&history, &desk.on_holder, &key).await.unwrap();
            // The turn is started on the transport itself: a message route also starts watchers that ask Core.
            let (task, _) = history.start_task("core", &desk.on_holder, "Build it", None, false, &[]).unwrap();
            let direct = structured::route(&history, &desk.on_holder, Some(task)).unwrap().unwrap();
            let start = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], "turn/start");
                replies.send(json!({"id":frame["id"],"result":{"turn":{"id":"t"}}})).await.unwrap();
                replies
                    .send(json!({"method":"turn/started","params":{"threadId":"root","turn":{"id":"t"}}}))
                    .await
                    .unwrap();
            };
            let (sent, ()) = tokio::join!(direct.submit(&desk.on_holder, "Build it", None), start);
            sent.unwrap();
            assert_eq!(roster(&desk).await["agents"][0]["status"]["state"], "working");
            calls(&desk);

            let stopped = async {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], "turn/interrupt");
                assert_eq!(frame["params"]["turnId"], "t");
                replies.send(json!({"id":frame["id"],"result":{}})).await.unwrap();
                replies
                    .send(json!({"method":"turn/completed","params":{"threadId":"root",
                        "turn":{"id":"t","status":"interrupted"}}}))
                    .await
                    .unwrap();
            };
            let (reply, ()) = tokio::join!(interrupt(State(desk.w.clone()), target()), stopped);
            assert_eq!(body(reply.unwrap().into_response()).await["outcome"], "stopped");
            assert!(!direct.busy(&desk.on_holder).unwrap());

            let ended = end(State(desk.w.clone()), target(), Bytes::new()).await.unwrap().into_response();
            let ended = body(ended).await;
            assert_eq!(ended["address"], json!(desk.on_holder.address));
            assert_ne!(ended["state"], "live");
            assert!(sessions::holder_for(&history).list().await.unwrap().is_empty());
            let asked = calls(&desk);
            assert!(asked.is_empty(), "Core was asked about a holder session: {asked:?}");
        };
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::select! {
                exit = provider => panic!("the provider ended first: {:?}", exit.err()),
                () = person => {}
            }
        })
        .await
        .expect("the structured session did not answer");
        desk.close().await;
    }

    #[tokio::test]
    async fn stop_refuses_an_unstructured_holder_session_and_core_sessions_keep_their_route() {
        let desk = desk().await;
        let target = Path((desk.on_holder.address.clone(), desk.on_holder.created_ms));
        let refused = interrupt(State(desk.w.clone()), target).await.err();
        assert!(matches!(refused, Some(Failure::Input(HOLDER_UNSTOPPABLE))));
        assert!(calls(&desk).is_empty());

        let on_core = || Path(("t1".to_owned(), 42));
        let stopped = interrupt(State(desk.w.clone()), on_core()).await.unwrap().into_response();
        assert_eq!(body(stopped).await["outcome"], "stopped");
        let ended = end(State(desk.w.clone()), on_core(), Bytes::new()).await.unwrap().into_response();
        assert_eq!(body(ended).await["state"], "exited");
        let asked = calls(&desk);
        for method in ["terminal.interrupt", "terminal.kill"] {
            assert!(asked.contains(&(method.to_owned(), "t1".to_owned())), "{asked:?}");
        }
        desk.close().await;
    }

    #[tokio::test]
    async fn a_recorded_holder_session_names_its_core_without_asking_it() {
        let desk = desk().await;
        let (address, created) = (desk.on_holder.address.as_str(), desk.on_holder.created_ms);
        {
            let db = desk.w.history.db().unwrap();
            db.execute(
                "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES('lk-recorded','recorded',?1,?2,'kept','task','sent','First',1)",
                rusqlite::params![address, created],
            )
            .unwrap();
            db.execute(
                "INSERT INTO session_launches(workspace_id,session_id,created_ms,backend,launch_key,address)
                 VALUES('ws-recorded','holder:lk-recorded',?2,'holder','lk-recorded',?1)",
                rusqlite::params![address, created],
            )
            .unwrap();
        }
        for expected in [None, Some("recorded")] {
            let host = session_host(&desk.w, address, created, expected).await.unwrap();
            assert_eq!(host, ("recorded".to_owned(), true));
        }
        assert!(calls(&desk).is_empty());
        // A client that names another Core is checked against the one that runs now.
        let host = session_host(&desk.w, address, created, Some("core")).await.unwrap();
        assert_eq!(host.0, "core");
        assert_eq!(calls(&desk).len(), 1);
        desk.close().await;
    }
}
