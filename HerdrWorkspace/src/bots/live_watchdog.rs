//! Lightweight, read-only live-usage invariant & anomaly watchdog.
//!
//! Periodically inspects the workspace SQLite journal (always via `History::reader()`,
//! never taking the writer mutex) plus filesystem metadata for the WAL file and Claude
//! reply spool directory to detect live fleet regressions early:
//!
//! 1. `wal_bloat`: `<journal>-wal` exceeds 80 MiB (WAL checkpoint regressions).
//! 2. `spool_backlog`: `claude-reply-spool/` contains `.json` files older than 60s.
//! 3. `stuck_user_turn`: recent user message (`task_origin='user'`, `state='sent'`, last 2h)
//!    whose wait age from `journal.at_ms` exceeds 90s while `task_status.state = 'working'`
//!    with no active session task (`session_active_task`) and no reply in
//!    `journal_reply_links` or `task_reply_receipts`.
//! 4. `stale_active_logical`: `structured_launches.active_logical IS NOT NULL` while
//!    `session_active_task` is empty for that launch and a `person_pending` row has waited >60s.
//! 5. `long_person_wait`: `person_pending` row waiting >120s while no active task is running
//!    for that bot's own launch/session (ignoring child helper sessions).
//!
//! Findings are kept in a bounded in-memory ring buffer (default 200 events), deduplicated in
//! place per `(kind, key)` while active, and exposed read-only at `GET /api/metrics/live-anomalies`
//! and `swarmhub-herdr metrics anomalies`.

use crate::{
    Workspace,
    history::{History, now},
};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, UNIX_EPOCH},
};

pub(crate) const KIND_WAL_BLOAT: &str = "wal_bloat";
pub(crate) const KIND_SPOOL_BACKLOG: &str = "spool_backlog";
pub(crate) const KIND_STUCK_USER_TURN: &str = "stuck_user_turn";
pub(crate) const KIND_STALE_ACTIVE_LOGICAL: &str = "stale_active_logical";
pub(crate) const KIND_LONG_PERSON_WAIT: &str = "long_person_wait";

const SWEEP_EVERY: Duration = Duration::from_secs(30);
const DEFAULT_WAL_BLOAT_BYTES: u64 = 80 * 1024 * 1024;
const DEFAULT_SPOOL_BACKLOG_MS: i64 = 60_000;
const DEFAULT_STUCK_USER_TURN_MS: i64 = 90_000;
const DEFAULT_STUCK_USER_TURN_WINDOW_MS: i64 = 2 * 60 * 60 * 1_000;
const DEFAULT_STALE_ACTIVE_LOGICAL_WAIT_MS: i64 = 60_000;
const DEFAULT_LONG_PERSON_WAIT_MS: i64 = 120_000;
const DEFAULT_RING_CAPACITY: usize = 200;

/// Drives from tiny `task_status` into `journal` by integer primary key via `CROSS JOIN`
/// so SQLite never scans `journal`.
const STUCK_USER_TURN_SQL: &str = "SELECT ts.task, ts.bot, ts.observed_launch, j.at_ms
    FROM task_status ts
    CROSS JOIN journal j ON j.id = ts.task
    WHERE ts.state = 'working'
      AND j.kind = 'task'
      AND j.task_origin = 'user'
      AND j.state = 'sent'
      AND j.at_ms >= ?1
      AND j.at_ms <= ?2
      AND NOT EXISTS (
          SELECT 1 FROM session_active_task sat
          WHERE sat.task_id = ts.task
      )
      AND NOT EXISTS (
          SELECT 1 FROM journal_reply_links rl
          WHERE rl.task_id = ts.task
      )
      AND NOT EXISTS (
          SELECT 1 FROM task_reply_receipts tr
          WHERE tr.task = ts.task
      )
    ORDER BY j.at_ms ASC
    LIMIT 100";

/// Drives from `structured_launches` + `person_pending` (`person_pending_waiting` partial index)
/// with primary-key lookups on `bots` and `session_active_task`. Never touches `journal`.
const STALE_ACTIVE_LOGICAL_SQL: &str = "SELECT sl.launch_key,
           sl.turn_transport,
           sl.active_logical,
           p.id,
           p.bot,
           p.task,
           p.created_at_ms
    FROM structured_launches sl
    CROSS JOIN person_pending p
    LEFT JOIN bots b ON b.id = p.bot AND b.removed_ms IS NULL
    WHERE sl.active_logical IS NOT NULL
      AND p.state = 'pending'
      AND p.created_at_ms <= ?1
      AND NOT EXISTS (
          SELECT 1 FROM session_active_task sat
          WHERE sat.launch_key = sl.launch_key
      )
      AND (
          (b.noted_launch IS NOT NULL AND b.noted_launch = sl.launch_key)
          OR (
              sl.address IS NOT NULL AND sl.address != ''
              AND p.address = sl.address
              AND p.created_ms = sl.created_ms
          )
      )
    ORDER BY p.created_at_ms ASC
    LIMIT 100";

/// Drives from `person_pending` (`person_pending_waiting` partial index) with PK lookup on `bots`
/// and a tiny `session_active_task` check joined into `journal` only by unique `launch_key`.
/// Matches only the bot's own launch (`b.noted_launch`), non-helper `b.agent_name` launch, or exact
/// `(core_id, address, created_ms)` session so active child helpers do not suppress `long_person_wait`.
const LONG_PERSON_WAIT_SQL: &str = "SELECT p.id, p.bot, p.task, p.created_at_ms
    FROM person_pending p
    LEFT JOIN bots b ON b.id = p.bot AND b.removed_ms IS NULL
    WHERE p.state = 'pending'
      AND p.created_at_ms <= ?1
      AND coalesce(b.sleeping, 0) = 0
      AND NOT EXISTS (
          SELECT 1
          FROM session_active_task sat
          LEFT JOIN journal l ON l.launch_key = sat.launch_key
          WHERE (b.noted_launch IS NOT NULL AND sat.launch_key = b.noted_launch)
             OR (
                 p.bot IS NOT NULL
                 AND b.agent_name IS NOT NULL
                 AND l.agent = b.agent_name
                 AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = l.id)
             )
             OR (p.address != '' AND l.core_id = p.core_id AND l.address = p.address AND l.created_ms = p.created_ms)
      )
    ORDER BY p.created_at_ms ASC
    LIMIT 100";

pub(crate) const CLI_USAGE: &str = "Live metrics:
  swarmhub-herdr metrics anomalies [--refresh]   inspect live-usage watchdog anomalies as JSON";

#[derive(Clone, Copy, Debug)]
pub(crate) struct Config {
    pub wal_bloat_bytes: u64,
    pub spool_backlog_ms: i64,
    pub stuck_user_turn_ms: i64,
    pub stuck_user_turn_window_ms: i64,
    pub stale_active_logical_wait_ms: i64,
    pub long_person_wait_ms: i64,
    pub ring_capacity: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            wal_bloat_bytes: DEFAULT_WAL_BLOAT_BYTES,
            spool_backlog_ms: DEFAULT_SPOOL_BACKLOG_MS,
            stuck_user_turn_ms: DEFAULT_STUCK_USER_TURN_MS,
            stuck_user_turn_window_ms: DEFAULT_STUCK_USER_TURN_WINDOW_MS,
            stale_active_logical_wait_ms: DEFAULT_STALE_ACTIVE_LOGICAL_WAIT_MS,
            long_person_wait_ms: DEFAULT_LONG_PERSON_WAIT_MS,
            ring_capacity: DEFAULT_RING_CAPACITY,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Severity {
    Warn,
    Critical,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AnomalyEvent {
    pub kind: &'static str,
    pub key: String,
    pub severity: Severity,
    pub subject: String,
    pub detail: String,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    pub resolved_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Counts {
    pub active: usize,
    pub active_warn: usize,
    pub active_critical: usize,
    pub recent: usize,
    pub total_detected: u64,
    pub by_kind: BTreeMap<&'static str, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Snapshot {
    pub last_sweep_ms: Option<i64>,
    pub sweep_duration_ms: u64,
    pub active: Vec<AnomalyEvent>,
    pub recent: Vec<AnomalyEvent>,
    pub counts: Counts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Finding {
    kind: &'static str,
    key: String,
    severity: Severity,
    subject: String,
    detail: String,
}

struct WatchdogState {
    config: Config,
    last_sweep_ms: Option<i64>,
    sweep_duration_ms: u64,
    total_detected: u64,
    ring: VecDeque<AnomalyEvent>,
}

impl WatchdogState {
    fn new(config: Config) -> Self {
        Self {
            config,
            last_sweep_ms: None,
            sweep_duration_ms: 0,
            total_detected: 0,
            ring: VecDeque::with_capacity(config.ring_capacity.min(256)),
        }
    }

    fn apply(&mut self, findings: Vec<Finding>, now_ms: i64, duration_ms: u64, capacity: usize) {
        let cap = capacity.max(1);
        let mut seen: HashSet<(&'static str, String)> = HashSet::with_capacity(findings.len());

        for finding in findings {
            let id = (finding.kind, finding.key.clone());
            if !seen.insert(id) {
                continue;
            }
            if let Some(existing) = self.ring.iter_mut().find(|event| {
                event.resolved_ms.is_none()
                    && event.kind == finding.kind
                    && event.key == finding.key
            }) {
                existing.last_seen_ms = now_ms;
                existing.severity = finding.severity;
                existing.subject = finding.subject;
                existing.detail = finding.detail;
            } else {
                self.total_detected = self.total_detected.saturating_add(1);
                self.evict_for_insert(cap);
                self.ring.push_back(AnomalyEvent {
                    kind: finding.kind,
                    key: finding.key,
                    severity: finding.severity,
                    subject: finding.subject,
                    detail: finding.detail,
                    first_seen_ms: now_ms,
                    last_seen_ms: now_ms,
                    resolved_ms: None,
                });
            }
        }

        for event in &mut self.ring {
            if event.resolved_ms.is_none() && !seen.contains(&(event.kind, event.key.clone())) {
                event.resolved_ms = Some(now_ms);
            }
        }

        while self.ring.len() > cap {
            self.evict_one();
        }

        self.last_sweep_ms = Some(now_ms);
        self.sweep_duration_ms = duration_ms;
    }

    fn evict_for_insert(&mut self, cap: usize) {
        while self.ring.len() >= cap {
            self.evict_one();
        }
    }

    /// Prefers evicting the oldest resolved anomaly so active alerts remain visible.
    fn evict_one(&mut self) {
        if let Some(idx) = self.ring.iter().position(|event| event.resolved_ms.is_some()) {
            self.ring.remove(idx);
        } else {
            self.ring.pop_front();
        }
    }

    fn snapshot(&self) -> Snapshot {
        let mut active = Vec::new();
        let mut active_warn = 0usize;
        let mut active_critical = 0usize;
        let mut by_kind = BTreeMap::from([
            (KIND_WAL_BLOAT, 0usize),
            (KIND_SPOOL_BACKLOG, 0usize),
            (KIND_STUCK_USER_TURN, 0usize),
            (KIND_STALE_ACTIVE_LOGICAL, 0usize),
            (KIND_LONG_PERSON_WAIT, 0usize),
        ]);

        for event in self.ring.iter().rev() {
            if event.resolved_ms.is_none() {
                match event.severity {
                    Severity::Warn => active_warn += 1,
                    Severity::Critical => active_critical += 1,
                }
                *by_kind.entry(event.kind).or_insert(0) += 1;
                active.push(event.clone());
            }
        }

        let recent: Vec<AnomalyEvent> = self.ring.iter().rev().cloned().collect();
        let counts = Counts {
            active: active.len(),
            active_warn,
            active_critical,
            recent: recent.len(),
            total_detected: self.total_detected,
            by_kind,
        };

        Snapshot {
            last_sweep_ms: self.last_sweep_ms,
            sweep_duration_ms: self.sweep_duration_ms,
            active,
            recent,
            counts,
        }
    }
}

pub(crate) struct Watchdog {
    state: Mutex<WatchdogState>,
}

impl Default for Watchdog {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl Watchdog {
    pub(crate) fn new(config: Config) -> Self {
        Self {
            state: Mutex::new(WatchdogState::new(config)),
        }
    }

    pub(crate) fn has_swept(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_sweep_ms
            .is_some()
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot()
    }

    /// Runs a full read-only sweep using the default configuration and current wall clock.
    pub(crate) fn sweep(&self, history: &History) -> rusqlite::Result<Snapshot> {
        let config = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .config;
        self.sweep_at(history, now(), config)
    }

    /// Runs a full read-only sweep at `now_ms` with explicit thresholds.
    /// Always uses `History::reader()` and never acquires the writer mutex.
    pub(crate) fn sweep_at(
        &self,
        history: &History,
        now_ms: i64,
        config: Config,
    ) -> rusqlite::Result<Snapshot> {
        let started = Instant::now();
        let mut findings = Vec::new();

        check_wal_bloat(history.file(), config, &mut findings);
        check_spool_backlog(history.file(), now_ms, config, &mut findings);

        {
            let reader = history.reader()?;
            check_stuck_user_turn(&reader, now_ms, config, &mut findings)?;
            check_stale_active_logical(&reader, now_ms, config, &mut findings)?;
            check_long_person_wait(&reader, now_ms, config, &mut findings)?;
        }

        let duration_ms = started.elapsed().as_millis() as u64;
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.apply(findings, now_ms, duration_ms, config.ring_capacity);
        Ok(guard.snapshot())
    }
}

fn wal_path(journal: &Path) -> PathBuf {
    let mut path = journal.as_os_str().to_owned();
    path.push("-wal");
    path.into()
}

fn check_wal_bloat(journal: &Path, config: Config, out: &mut Vec<Finding>) {
    // `stat(2)` only — never opens or closes an fd on `-wal` or `-shm`.
    let Ok(meta) = fs::metadata(wal_path(journal)) else {
        return;
    };
    let bytes = meta.len();
    if bytes > config.wal_bloat_bytes {
        let mib = bytes as f64 / (1024.0 * 1024.0);
        let limit_mib = config.wal_bloat_bytes as f64 / (1024.0 * 1024.0);
        out.push(Finding {
            kind: KIND_WAL_BLOAT,
            key: "journal-wal".to_owned(),
            severity: Severity::Critical,
            subject: "journal-wal".to_owned(),
            detail: format!(
                "WAL size {bytes} bytes ({mib:.1} MiB) exceeds threshold {} bytes ({limit_mib:.1} MiB)",
                config.wal_bloat_bytes
            ),
        });
    }
}

fn check_spool_backlog(journal: &Path, now_ms: i64, config: Config, out: &mut Vec<Finding>) {
    let Some(dir) = crate::agent::claude_spool::spool_dir(journal) else {
        return;
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let now_sys = UNIX_EPOCH + Duration::from_millis(u64::try_from(now_ms).unwrap_or(0));
    let threshold = Duration::from_millis(u64::try_from(config.spool_backlog_ms).unwrap_or(60_000));
    let mut stale_count = 0usize;
    let mut oldest_age = Duration::ZERO;

    for entry in rd.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(|s| s.ends_with(".json")) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let age = now_sys.duration_since(modified).unwrap_or(Duration::ZERO);
        if age > threshold {
            stale_count += 1;
            if age > oldest_age {
                oldest_age = age;
            }
        }
    }

    if stale_count > 0 {
        let critical_threshold = threshold.saturating_mul(5);
        let severity = if oldest_age >= critical_threshold || stale_count >= 10 {
            Severity::Critical
        } else {
            Severity::Warn
        };
        out.push(Finding {
            kind: KIND_SPOOL_BACKLOG,
            key: "claude-reply-spool".to_owned(),
            severity,
            subject: "claude-reply-spool".to_owned(),
            detail: format!(
                "{stale_count} spooled Claude reply file(s) older than {}s (oldest {}s)",
                threshold.as_secs(),
                oldest_age.as_secs()
            ),
        });
    }
}

fn check_stuck_user_turn(
    db: &Connection,
    now_ms: i64,
    config: Config,
    out: &mut Vec<Finding>,
) -> rusqlite::Result<()> {
    let window_start = now_ms.saturating_sub(config.stuck_user_turn_window_ms);
    let cutoff_ms = now_ms.saturating_sub(config.stuck_user_turn_ms);
    let mut stmt = db.prepare_cached(STUCK_USER_TURN_SQL)?;
    let rows = stmt.query_map(params![window_start, cutoff_ms], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;

    for row in rows {
        let (task_id, bot_id, observed_launch, at_ms) = row?;
        let age_secs = now_ms.saturating_sub(at_ms).max(0) / 1_000;
        let launch_note = observed_launch
            .as_deref()
            .filter(|k| !k.is_empty())
            .map(|k| format!(" on launch {k}"))
            .unwrap_or_default();
        out.push(Finding {
            kind: KIND_STUCK_USER_TURN,
            key: format!("task:{task_id}"),
            severity: Severity::Critical,
            subject: format!("bot:{bot_id} task:{task_id}"),
            detail: format!(
                "User task #{task_id}{launch_note} waited {age_secs}s since journal.at_ms with task_status='working', no session_active_task, and no reply"
            ),
        });
    }
    Ok(())
}

fn check_stale_active_logical(
    db: &Connection,
    now_ms: i64,
    config: Config,
    out: &mut Vec<Finding>,
) -> rusqlite::Result<()> {
    let cutoff_ms = now_ms.saturating_sub(config.stale_active_logical_wait_ms);
    let mut stmt = db.prepare_cached(STALE_ACTIVE_LOGICAL_SQL)?;
    let rows = stmt.query_map([cutoff_ms], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
        ))
    })?;

    let mut seen_launches: HashSet<String> = HashSet::new();
    for row in rows {
        let (launch_key, transport, active_logical, pending_id, bot_id, task_id, created_at_ms) =
            row?;
        if !seen_launches.insert(launch_key.clone()) {
            continue;
        }
        let wait_secs = now_ms.saturating_sub(created_at_ms).max(0) / 1_000;
        let target = bot_id
            .as_deref()
            .map(|b| format!("bot:{b} launch:{launch_key}"))
            .unwrap_or_else(|| format!("launch:{launch_key}"));
        out.push(Finding {
            kind: KIND_STALE_ACTIVE_LOGICAL,
            key: format!("launch:{launch_key}"),
            severity: Severity::Critical,
            subject: target,
            detail: format!(
                "Structured launch ({transport}) holds active_logical='{active_logical}' with empty session_active_task while person_pending #{pending_id} (task #{task_id}) waited {wait_secs}s"
            ),
        });
    }
    Ok(())
}

fn check_long_person_wait(
    db: &Connection,
    now_ms: i64,
    config: Config,
    out: &mut Vec<Finding>,
) -> rusqlite::Result<()> {
    let cutoff_ms = now_ms.saturating_sub(config.long_person_wait_ms);
    let mut stmt = db.prepare_cached(LONG_PERSON_WAIT_SQL)?;
    let rows = stmt.query_map([cutoff_ms], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;

    let critical_wait_ms = config.long_person_wait_ms.saturating_mul(2).max(300_000);
    for row in rows {
        let (pending_id, bot_id, task_id, created_at_ms) = row?;
        let wait_ms = now_ms.saturating_sub(created_at_ms).max(0);
        let wait_secs = wait_ms / 1_000;
        let severity = if wait_ms >= critical_wait_ms {
            Severity::Critical
        } else {
            Severity::Warn
        };
        let subject = bot_id
            .as_deref()
            .map(|b| format!("bot:{b} task:{task_id}"))
            .unwrap_or_else(|| format!("task:{task_id}"));
        out.push(Finding {
            kind: KIND_LONG_PERSON_WAIT,
            key: format!("pending:{pending_id}"),
            severity,
            subject,
            detail: format!(
                "person_pending #{pending_id} (task #{task_id}) waited {wait_secs}s with no active session_active_task"
            ),
        });
    }
    Ok(())
}

/// Spawns the periodic read-only watchdog sweep task (every 30s, off the SQLite write lock).
pub(crate) fn start_serving(history: History) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let h = history.clone();
            match tokio::task::spawn_blocking(move || h.bots_cache().live_watchdog().sweep(&h))
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => eprintln!("Live watchdog sweep failed: {err}"),
                Err(err) => eprintln!("Live watchdog sweep task failed: {err}"),
            }
        }
    });
}

#[derive(Deserialize)]
struct LiveAnomaliesQuery {
    refresh: Option<String>,
}

fn wants_refresh(value: Option<&str>) -> bool {
    matches!(value, Some("1" | "true" | "yes"))
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new().route("/api/metrics/live-anomalies", get(live_anomalies))
}

fn sweep_failed_response(detail: impl Into<String>) -> Response {
    let error = detail.into();
    eprintln!("Live watchdog sweep failed: {error}");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "kind": "watchdog_sweep_failed",
            "error": error,
        })),
    )
        .into_response()
}

async fn live_anomalies(
    State(w): State<Workspace>,
    Query(query): Query<LiveAnomaliesQuery>,
) -> Response {
    let needs_sweep = !w.history.bots_cache().live_watchdog().has_swept()
        || wants_refresh(query.refresh.as_deref());
    if needs_sweep {
        let history = w.history.clone();
        return match tokio::task::spawn_blocking(move || {
            history.bots_cache().live_watchdog().sweep(&history)
        })
        .await
        {
            Ok(Ok(snapshot)) => Json(snapshot).into_response(),
            Ok(Err(err)) => sweep_failed_response(err.to_string()),
            Err(err) => sweep_failed_response(format!("sweep task failed: {err}")),
        };
    }
    Json(w.history.bots_cache().live_watchdog().snapshot()).into_response()
}

pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let raw: Result<Vec<String>, _> = std::env::args_os()
        .skip(2)
        .map(|arg| arg.into_string())
        .collect();
    let args = raw.map_err(|_| "Use UTF-8 arguments for metrics commands.")?;
    let mut refresh = false;
    match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => {
            println!("{CLI_USAGE}");
            return Ok(());
        }
        Some("anomalies") => {
            for flag in &args[1..] {
                match flag.as_str() {
                    "--refresh" => refresh = true,
                    "-h" | "--help" => {
                        println!("{CLI_USAGE}");
                        return Ok(());
                    }
                    other => {
                        return Err(format!(
                            "Unknown metrics anomalies option: {other}\n{CLI_USAGE}"
                        )
                        .into());
                    }
                }
            }
        }
        Some(other) => {
            return Err(format!("Unknown metrics subcommand: {other}\n{CLI_USAGE}").into());
        }
    }

    let token = std::env::var(crate::TOKEN_ENV)
        .map_err(|_| format!("Set {} to the workspace access token.", crate::TOKEN_ENV))?;
    let port = std::env::var("SWARMHUB_PORT")
        .unwrap_or_else(|_| "8787".into())
        .parse::<u16>()
        .map_err(|_| "SWARMHUB_PORT must be a port number.")?;
    let query = if refresh { "?refresh=1" } else { "" };
    let url = format!("http://127.0.0.1:{port}/api/metrics/live-anomalies{query}");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let output: serde_json::Value = rt.block_on(async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()?;
        let response = client.get(&url).bearer_auth(&token).send().await?;
        let status = response.status();
        let body = response.bytes().await?;
        if !status.is_success() {
            return Err::<serde_json::Value, Box<dyn std::error::Error>>(
                format!(
                    "HTTP {} from /api/metrics/live-anomalies: {}",
                    status.as_u16(),
                    String::from_utf8_lossy(&body)
                )
                .into(),
            );
        }
        Ok(serde_json::from_slice(&body)?)
    })?;
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing;
    use serde_json::Value;

    #[test]
    fn clean_workspace_produces_zero_active_anomalies() {
        let (_tmp, history) = testing::journal(&["Worker"]);
        let watchdog = Watchdog::default();
        let snap = watchdog.sweep_at(&history, 10_000_000, Config::default()).unwrap();

        assert_eq!(snap.last_sweep_ms, Some(10_000_000));
        assert!(snap.active.is_empty());
        assert!(snap.recent.is_empty());
        assert_eq!(snap.counts.active, 0);
        assert_eq!(snap.counts.active_warn, 0);
        assert_eq!(snap.counts.active_critical, 0);
        assert_eq!(snap.counts.total_detected, 0);
        assert_eq!(snap.counts.by_kind.get(KIND_WAL_BLOAT), Some(&0));
        assert_eq!(snap.counts.by_kind.get(KIND_SPOOL_BACKLOG), Some(&0));
        assert_eq!(snap.counts.by_kind.get(KIND_STUCK_USER_TURN), Some(&0));
        assert_eq!(snap.counts.by_kind.get(KIND_STALE_ACTIVE_LOGICAL), Some(&0));
        assert_eq!(snap.counts.by_kind.get(KIND_LONG_PERSON_WAIT), Some(&0));
    }

    #[test]
    fn wal_bloat_triggers_above_threshold_and_resolves_when_shrunk() {
        let (_tmp, history) = testing::journal(&["Worker"]);
        let config = Config {
            wal_bloat_bytes: 32 * 1024,
            ..Config::default()
        };
        let watchdog = Watchdog::new(config);

        // Grow the real SQLite WAL beyond the configured test threshold via SQLite itself
        // (never opening `-wal` directly with `std::fs::File`).
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS watchdog_wal_fixture(data BLOB);
                 INSERT INTO watchdog_wal_fixture VALUES(zeroblob(131072));",
            )
            .unwrap();
        }
        let wal = wal_path(history.file());
        assert!(
            fs::metadata(&wal).map(|m| m.len()).unwrap_or(0) > config.wal_bloat_bytes,
            "fixture must grow WAL past test threshold"
        );

        let snap1 = watchdog.sweep_at(&history, 1_000_000, config).unwrap();
        assert_eq!(snap1.counts.active, 1);
        assert_eq!(snap1.counts.active_critical, 1);
        assert_eq!(snap1.counts.total_detected, 1);
        assert_eq!(snap1.active[0].kind, KIND_WAL_BLOAT);
        assert_eq!(snap1.active[0].severity, Severity::Critical);
        assert_eq!(snap1.active[0].resolved_ms, None);

        // Truncate the WAL cleanly via SQLite checkpoint and verify resolution.
        {
            let db = history.db().unwrap();
            let (busy, _, _): (i64, i64, i64) = db
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .unwrap();
            assert_eq!(busy, 0, "wal_checkpoint(TRUNCATE) should not be busy");
        }
        assert!(
            fs::metadata(&wal).map(|m| m.len()).unwrap_or(0) <= config.wal_bloat_bytes,
            "WAL should be shrunk below threshold after TRUNCATE checkpoint"
        );

        let snap2 = watchdog.sweep_at(&history, 1_030_000, config).unwrap();
        assert_eq!(snap2.counts.active, 0);
        assert_eq!(snap2.counts.active_critical, 0);
        assert_eq!(snap2.counts.total_detected, 1);
        assert_eq!(snap2.recent.len(), 1);
        assert_eq!(snap2.recent[0].kind, KIND_WAL_BLOAT);
        assert_eq!(snap2.recent[0].resolved_ms, Some(1_030_000));
    }

    #[test]
    fn spool_backlog_triggers_on_stale_json_and_resolves_when_drained() {
        let (_tmp, history) = testing::journal(&["Worker"]);
        let watchdog = Watchdog::default();
        let t0 = 50_000_000_000i64;

        let entry = crate::agent::claude_spool::SpoolEntry {
            launch_key: "launch-fixture-1".to_owned(),
            source: "Claude Code".to_owned(),
            text: "Buffered reply".to_owned(),
            event_key: "claude-spool:fixture-1".to_owned(),
            transcript_path: None,
            at_ms: t0 - 90_000,
        };
        let path = crate::agent::claude_spool::write_entry(history.file(), &entry).unwrap();

        // Set mtime to 90s before `t0` (> 60s warn threshold, < 300s critical threshold).
        let warn_mtime = UNIX_EPOCH + Duration::from_millis((t0 - 90_000) as u64);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(warn_mtime)
            .unwrap();

        let snap1 = watchdog.sweep_at(&history, t0, Config::default()).unwrap();
        assert_eq!(snap1.counts.active, 1);
        assert_eq!(snap1.counts.active_warn, 1);
        assert_eq!(snap1.counts.active_critical, 0);
        assert_eq!(snap1.counts.total_detected, 1);
        assert_eq!(snap1.active[0].kind, KIND_SPOOL_BACKLOG);
        assert_eq!(snap1.active[0].severity, Severity::Warn);

        // Escalates to Critical once >= 5x threshold (300s) without duplicating the event.
        let snap2 = watchdog
            .sweep_at(&history, t0 + 240_000, Config::default())
            .unwrap();
        assert_eq!(snap2.counts.active, 1);
        assert_eq!(snap2.counts.active_critical, 1);
        assert_eq!(snap2.counts.total_detected, 1);
        assert_eq!(snap2.active[0].first_seen_ms, t0);
        assert_eq!(snap2.active[0].last_seen_ms, t0 + 240_000);
        assert_eq!(snap2.active[0].severity, Severity::Critical);

        // Draining the file resolves the anomaly.
        fs::remove_file(&path).unwrap();
        let snap3 = watchdog
            .sweep_at(&history, t0 + 270_000, Config::default())
            .unwrap();
        assert_eq!(snap3.counts.active, 0);
        assert_eq!(snap3.counts.total_detected, 1);
        assert_eq!(snap3.recent.len(), 1);
        assert_eq!(snap3.recent[0].resolved_ms, Some(t0 + 270_000));
    }

    #[test]
    fn stuck_user_turn_triggers_deduplicates_and_resolves_on_reply() {
        let (_tmp, history) = testing::journal(&["Worker"]);
        let bot = testing::bot(&history, "Worker");
        let watchdog = Watchdog::default();
        let t0 = 10_000_000i64;

        let (_, launch_key) = history
            .start_launch("core", &bot.agent_name, "Start", None, "{}", "")
            .unwrap()
            .unwrap();

        let (stranded_task, active_task) = {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, at_ms, task_origin)
                 VALUES('core', 't1', 1000, ?1, 'task', 'sent', 'Stranded prompt', ?2, 'user')",
                params![bot.agent_name, t0 - 120_000],
            )
            .unwrap();
            let stranded = db.last_insert_rowid();
            db.execute(
                "INSERT INTO task_status(bot, client_id, task, state, observed_launch)
                 VALUES(?1, 'client-1', ?2, 'working', ?3)",
                params![bot.id, stranded, launch_key],
            )
            .unwrap();

            // A second task that DOES have an active session_active_task must NOT trigger.
            db.execute(
                "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, at_ms, task_origin)
                 VALUES('core', 't1', 1000, ?1, 'task', 'sent', 'Active prompt', ?2, 'user')",
                params![bot.agent_name, t0 - 120_000],
            )
            .unwrap();
            let active = db.last_insert_rowid();
            db.execute(
                "INSERT INTO task_status(bot, client_id, task, state, observed_launch)
                 VALUES(?1, 'client-2', ?2, 'working', ?3)",
                params![bot.id, active, launch_key],
            )
            .unwrap();
            db.execute(
                "INSERT INTO session_active_task(launch_key, task_id, is_user, dispatched_ms)
                 VALUES(?1, ?2, 1, ?3)",
                params![launch_key, active, t0 - 120_000],
            )
            .unwrap();
            (stranded, active)
        };
        assert_ne!(stranded_task, active_task);

        let snap1 = watchdog.sweep_at(&history, t0, Config::default()).unwrap();
        assert_eq!(snap1.counts.active, 1);
        assert_eq!(snap1.counts.active_critical, 1);
        assert_eq!(snap1.counts.total_detected, 1);
        assert_eq!(snap1.active[0].kind, KIND_STUCK_USER_TURN);
        assert_eq!(snap1.active[0].key, format!("task:{stranded_task}"));
        assert_eq!(snap1.active[0].first_seen_ms, t0);
        assert_eq!(snap1.active[0].last_seen_ms, t0);

        // Repeated sweep deduplicates in place without increasing total_detected or recent length.
        let snap2 = watchdog
            .sweep_at(&history, t0 + 30_000, Config::default())
            .unwrap();
        assert_eq!(snap2.counts.active, 1);
        assert_eq!(snap2.counts.total_detected, 1);
        assert_eq!(snap2.recent.len(), 1);
        assert_eq!(snap2.active[0].first_seen_ms, t0);
        assert_eq!(snap2.active[0].last_seen_ms, t0 + 30_000);

        // Recording a reply resolves the stranded turn.
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal(reply_for, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES(?1, 'core', 't1', 1000, ?2, 'reply', 'received', 'Done.', ?3)",
                params![launch_key, bot.agent_name, t0 + 45_000],
            )
            .unwrap();
            let reply_id = db.last_insert_rowid();
            db.execute(
                "INSERT INTO journal_reply_links(reply_id, task_id) VALUES(?1, ?2)",
                params![reply_id, stranded_task],
            )
            .unwrap();
        }

        let snap3 = watchdog
            .sweep_at(&history, t0 + 60_000, Config::default())
            .unwrap();
        assert_eq!(snap3.counts.active, 0);
        assert_eq!(snap3.counts.total_detected, 1);
        assert_eq!(snap3.recent.len(), 1);
        assert_eq!(snap3.recent[0].resolved_ms, Some(t0 + 60_000));
    }

    #[test]
    fn stale_active_logical_triggers_with_waiting_person_pending_and_resolves() {
        let (_tmp, history) = testing::journal(&["Worker"]);
        let bot = testing::bot(&history, "Worker");
        let watchdog = Watchdog::default();
        let t0 = 20_000_000i64;

        let (_, launch_key) = history
            .start_launch("core", &bot.agent_name, "Start", None, "{}", "")
            .unwrap()
            .unwrap();

        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE bots SET noted_launch = ?1 WHERE id = ?2",
                params![launch_key, bot.id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO structured_launches(launch_key, turn_transport, provider_session, endpoint, active_logical, address, created_ms)
                 VALUES(?1, 'agy_acp', 'prov-1', 'unix:///tmp/acp.sock', 'logical-turn-1', 'h_1', 1000)",
                [&launch_key],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, at_ms, task_origin)
                 VALUES('core', '', 0, ?1, 'task', 'pending', 'Queued follow-up', ?2, 'user')",
                params![bot.agent_name, t0 - 90_000],
            )
            .unwrap();
            let pending_task = db.last_insert_rowid();
            db.execute(
                "INSERT INTO person_pending(bot, core_id, address, created_ms, task, prompt, state, created_at_ms)
                 VALUES(?1, 'core', '', 0, ?2, 'Queued follow-up', 'pending', ?3)",
                params![bot.id, pending_task, t0 - 90_000],
            )
            .unwrap();
        }

        let snap1 = watchdog.sweep_at(&history, t0, Config::default()).unwrap();
        assert_eq!(snap1.counts.by_kind.get(KIND_STALE_ACTIVE_LOGICAL), Some(&1));
        assert!(snap1.active.iter().any(|e| {
            e.kind == KIND_STALE_ACTIVE_LOGICAL
                && e.key == format!("launch:{launch_key}")
                && e.severity == Severity::Critical
        }));

        // Clearing active_logical resolves stale_active_logical.
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE structured_launches SET active_logical = NULL WHERE launch_key = ?1",
                [&launch_key],
            )
            .unwrap();
        }

        let snap2 = watchdog
            .sweep_at(&history, t0 + 10_000, Config::default())
            .unwrap();
        assert_eq!(snap2.counts.by_kind.get(KIND_STALE_ACTIVE_LOGICAL), Some(&0));
        assert!(snap2.recent.iter().any(|e| {
            e.kind == KIND_STALE_ACTIVE_LOGICAL && e.resolved_ms == Some(t0 + 10_000)
        }));
    }

    #[test]
    fn long_person_wait_triggers_only_without_active_task_and_resolves() {
        let (_tmp, history) = testing::journal(&["Worker"]);
        let bot = testing::bot(&history, "Worker");
        let watchdog = Watchdog::default();
        let t0 = 30_000_000i64;

        let (launch_id, launch_key) = history
            .start_launch("core", &bot.agent_name, "Start", None, "{}", "")
            .unwrap()
            .unwrap();

        let pending_id = {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE bots SET noted_launch = ?1 WHERE id = ?2",
                params![launch_key, bot.id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, at_ms, task_origin)
                 VALUES('core', '', 0, ?1, 'task', 'pending', 'Waiting message', ?2, 'user')",
                params![bot.agent_name, t0 - 180_000],
            )
            .unwrap();
            let pending_task = db.last_insert_rowid();
            db.execute(
                "INSERT INTO person_pending(bot, core_id, address, created_ms, task, prompt, state, created_at_ms)
                 VALUES(?1, 'core', '', 0, ?2, 'Waiting message', 'pending', ?3)",
                params![bot.id, pending_task, t0 - 180_000],
            )
            .unwrap();
            let pid = db.last_insert_rowid();
            // While an active task is running for this bot, long_person_wait must NOT fire.
            db.execute(
                "INSERT INTO session_active_task(launch_key, task_id, is_user, dispatched_ms)
                 VALUES(?1, ?2, 1, ?3)",
                params![launch_key, launch_id, t0 - 190_000],
            )
            .unwrap();
            pid
        };

        let snap_busy = watchdog.sweep_at(&history, t0, Config::default()).unwrap();
        assert_eq!(snap_busy.counts.by_kind.get(KIND_LONG_PERSON_WAIT), Some(&0));

        // Once the bot's own session_active_task clears, an active child helper session
        // (linked via parent_bot_id) must NOT suppress long_person_wait for the main bot.
        {
            let db = history.db().unwrap();
            db.execute(
                "DELETE FROM session_active_task WHERE launch_key = ?1",
                [&launch_key],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms, parent_bot_id)
                 VALUES('helper-launch-1', 'core', 'h_helper', 2000, 'Worker-helper', 'task', 'sent', 'Helper task', ?1, ?2)",
                params![t0 - 10_000, bot.id],
            )
            .unwrap();
            let helper_launch_id = db.last_insert_rowid();
            db.execute(
                "INSERT INTO helpers(launch, parent_key, name, difficulty, template, model)
                 VALUES(?1, ?2, 'helper-1', 'easy', 'claude', 'test-model')",
                params![helper_launch_id, launch_key],
            )
            .unwrap();
            db.execute(
                "INSERT INTO session_active_task(launch_key, task_id, is_user, dispatched_ms)
                 VALUES('helper-launch-1', ?1, 0, ?2)",
                params![helper_launch_id, t0 - 10_000],
            )
            .unwrap();
        }

        let snap_stalled = watchdog
            .sweep_at(&history, t0 + 1_000, Config::default())
            .unwrap();
        assert_eq!(snap_stalled.counts.by_kind.get(KIND_LONG_PERSON_WAIT), Some(&1));
        assert_eq!(snap_stalled.active[0].kind, KIND_LONG_PERSON_WAIT);
        assert_eq!(snap_stalled.active[0].key, format!("pending:{pending_id}"));
        assert_eq!(snap_stalled.active[0].severity, Severity::Warn);

        // Delivering the queued message resolves the anomaly.
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE person_pending SET state = 'delivered', finished_ms = ?2 WHERE id = ?1",
                params![pending_id, t0 + 5_000],
            )
            .unwrap();

        let snap_resolved = watchdog
            .sweep_at(&history, t0 + 10_000, Config::default())
            .unwrap();
        assert_eq!(snap_resolved.counts.active, 0);
        assert_eq!(snap_resolved.recent[0].resolved_ms, Some(t0 + 10_000));
    }

    #[test]
    fn ring_buffer_caps_cleanly_and_prefers_keeping_active_events() {
        let mut state = WatchdogState::new(Config {
            ring_capacity: 5,
            ..Config::default()
        });

        // Push 10 sequential resolved anomalies -> ring stays capped at 5 newest.
        for i in 1..=10 {
            let t = i * 10_000;
            state.apply(
                vec![Finding {
                    kind: KIND_STUCK_USER_TURN,
                    key: format!("task:{i}"),
                    severity: Severity::Critical,
                    subject: format!("task:{i}"),
                    detail: format!("synthetic #{i}"),
                }],
                t,
                1,
                5,
            );
            state.apply(Vec::new(), t + 1_000, 1, 5);
        }

        let snap = state.snapshot();
        assert_eq!(snap.counts.total_detected, 10);
        assert_eq!(snap.counts.active, 0);
        assert_eq!(snap.counts.recent, 5);
        assert_eq!(snap.recent.len(), 5);
        assert_eq!(snap.recent[0].key, "task:10");
        assert_eq!(snap.recent[4].key, "task:6");

        // Now keep 1 active event while resolving 6 more -> the active event is NOT evicted.
        state.apply(
            vec![Finding {
                kind: KIND_WAL_BLOAT,
                key: "journal-wal".to_owned(),
                severity: Severity::Critical,
                subject: "journal-wal".to_owned(),
                detail: "still active".to_owned(),
            }],
            200_000,
            1,
            5,
        );
        for i in 11..=16 {
            let t = 200_000 + i * 10_000;
            state.apply(
                vec![
                    Finding {
                        kind: KIND_WAL_BLOAT,
                        key: "journal-wal".to_owned(),
                        severity: Severity::Critical,
                        subject: "journal-wal".to_owned(),
                        detail: "still active".to_owned(),
                    },
                    Finding {
                        kind: KIND_STUCK_USER_TURN,
                        key: format!("task:{i}"),
                        severity: Severity::Critical,
                        subject: format!("task:{i}"),
                        detail: format!("synthetic #{i}"),
                    },
                ],
                t,
                1,
                5,
            );
            state.apply(
                vec![Finding {
                    kind: KIND_WAL_BLOAT,
                    key: "journal-wal".to_owned(),
                    severity: Severity::Critical,
                    subject: "journal-wal".to_owned(),
                    detail: "still active".to_owned(),
                }],
                t + 1_000,
                1,
                5,
            );
        }

        let snap2 = state.snapshot();
        assert_eq!(snap2.recent.len(), 5);
        assert_eq!(snap2.counts.active, 1);
        assert_eq!(snap2.active[0].kind, KIND_WAL_BLOAT);
    }

    #[test]
    fn watchdog_sql_queries_never_scan_journal() {
        let (_tmp, history) = testing::journal(&["Worker"]);
        let reader = history.reader().unwrap();
        let scans_journal = |line: &str| {
            line.contains("SCAN journal")
                || line.contains("SCAN j")
                || line.contains("SCAN l")
        };

        let stuck_plan: Vec<String> = reader
            .prepare(&format!("EXPLAIN QUERY PLAN {STUCK_USER_TURN_SQL}"))
            .unwrap()
            .query_map(params![0_i64, 1_000_000_i64], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !stuck_plan
                .iter()
                .any(|line| scans_journal(line) || line.contains("by_kind")),
            "STUCK_USER_TURN_SQL must never scan journal: {stuck_plan:?}"
        );
        assert!(
            stuck_plan
                .iter()
                .any(|line| line.contains("SEARCH j USING INTEGER PRIMARY KEY")),
            "STUCK_USER_TURN_SQL must look up journal by primary key: {stuck_plan:?}"
        );

        let logical_plan: Vec<String> = reader
            .prepare(&format!("EXPLAIN QUERY PLAN {STALE_ACTIVE_LOGICAL_SQL}"))
            .unwrap()
            .query_map([1_000_000_i64], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !logical_plan
                .iter()
                .any(|line| line.contains("journal") || scans_journal(line)),
            "STALE_ACTIVE_LOGICAL_SQL must not touch journal: {logical_plan:?}"
        );

        let wait_plan: Vec<String> = reader
            .prepare(&format!("EXPLAIN QUERY PLAN {LONG_PERSON_WAIT_SQL}"))
            .unwrap()
            .query_map([1_000_000_i64], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !wait_plan.iter().any(|line| scans_journal(line)),
            "LONG_PERSON_WAIT_SQL must never scan journal: {wait_plan:?}"
        );
    }

    #[tokio::test]
    async fn live_anomalies_http_endpoint_requires_auth_and_returns_valid_json() {
        let scratch = tempfile::tempdir().unwrap();
        let (_journal, history) = testing::journal(&["Worker"]);
        let bot = testing::bot(&history, "Worker");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "b".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://127.0.0.1:{port}/api/metrics/live-anomalies");

        // Unauthenticated requests are rejected with 401.
        let unauth = client.get(&url).send().await.unwrap();
        assert_eq!(unauth.status().as_u16(), StatusCode::UNAUTHORIZED.as_u16());

        // Authenticated clean request triggers an initial read-only sweep and returns valid JSON.
        let resp = client.get(&url).bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), StatusCode::OK.as_u16());
        let body: Value = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
        assert!(body["last_sweep_ms"].as_i64().is_some());
        assert!(body["sweep_duration_ms"].as_u64().is_some());
        assert_eq!(body["active"].as_array().unwrap().len(), 0);
        assert!(body["recent"].is_array());
        assert_eq!(body["counts"]["active"], 0);
        assert_eq!(body["counts"]["active_critical"], 0);
        assert_eq!(body["counts"]["total_detected"], 0);
        assert_eq!(body["counts"]["by_kind"][KIND_STUCK_USER_TURN], 0);

        // Seed a stranded user turn and verify `?refresh=1` surfaces it immediately.
        let stale_at = now() - 180_000;
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, at_ms, task_origin)
                 VALUES('core', 't1', 1000, ?1, 'task', 'sent', 'Synthetic stuck task', ?2, 'user')",
                params![bot.agent_name, stale_at],
            )
            .unwrap();
            let task_id = db.last_insert_rowid();
            db.execute(
                "INSERT INTO task_status(bot, client_id, task, state)
                 VALUES(?1, 'client-http', ?2, 'working')",
                params![bot.id, task_id],
            )
            .unwrap();
        }

        let resp2 = client
            .get(format!("{url}?refresh=1"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status().as_u16(), StatusCode::OK.as_u16());
        let body2: Value = serde_json::from_slice(&resp2.bytes().await.unwrap()).unwrap();
        assert_eq!(body2["counts"]["active"], 1);
        assert_eq!(body2["counts"]["active_critical"], 1);
        assert_eq!(body2["active"][0]["kind"], KIND_STUCK_USER_TURN);
        assert_eq!(body2["active"][0]["severity"], "critical");

        server.abort();
    }

    #[tokio::test]
    async fn live_anomalies_returns_503_when_sweep_fails() {
        let scratch = tempfile::tempdir().unwrap();
        let (_journal, history) = testing::journal(&["Worker"]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "c".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://127.0.0.1:{port}/api/metrics/live-anomalies");

        // Break one of the queried tables so the initial sweep fails instead of returning a false all-clear.
        history
            .db()
            .unwrap()
            .execute("DROP TABLE structured_launches", [])
            .unwrap();

        let resp_initial = client.get(&url).bearer_auth(&token).send().await.unwrap();
        assert_eq!(
            resp_initial.status().as_u16(),
            StatusCode::SERVICE_UNAVAILABLE.as_u16()
        );
        let body_initial: Value =
            serde_json::from_slice(&resp_initial.bytes().await.unwrap()).unwrap();
        assert_eq!(body_initial["kind"], "watchdog_sweep_failed");
        assert!(
            body_initial["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("structured_launches")),
            "expected structured_launches error detail, got {body_initial}"
        );
        assert!(!history.bots_cache().live_watchdog().has_swept());

        // Restoring the table allows a 200 response with `last_sweep_ms` populated.
        history
            .db()
            .unwrap()
            .execute(
                "CREATE TABLE structured_launches (
                    launch_key TEXT PRIMARY KEY,
                    turn_transport TEXT NOT NULL,
                    active_logical TEXT,
                    address TEXT,
                    created_ms INTEGER
                )",
                [],
            )
            .unwrap();
        let resp_ok = client.get(&url).bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp_ok.status().as_u16(), StatusCode::OK.as_u16());
        let body_ok: Value = serde_json::from_slice(&resp_ok.bytes().await.unwrap()).unwrap();
        assert!(body_ok["last_sweep_ms"].as_i64().is_some());

        // Dropping the table again makes `?refresh=1` return 503 instead of stale 200.
        history
            .db()
            .unwrap()
            .execute("DROP TABLE structured_launches", [])
            .unwrap();
        let resp_refresh = client
            .get(format!("{url}?refresh=1"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp_refresh.status().as_u16(),
            StatusCode::SERVICE_UNAVAILABLE.as_u16()
        );
        let body_refresh: Value =
            serde_json::from_slice(&resp_refresh.bytes().await.unwrap()).unwrap();
        assert_eq!(body_refresh["kind"], "watchdog_sweep_failed");
        assert!(
            body_refresh["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("structured_launches")),
            "expected structured_launches error detail on refresh, got {body_refresh}"
        );

        server.abort();
    }
}
