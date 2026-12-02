//! Operator-scoped sb-codejob observations. No managed-job or native session records participate.
use crate::{Core, core::Machine};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

pub(crate) const PROBE: &str = include_str!("codejob_activity/probe.py");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Host {
    id: String,
    machine: Option<String>,
    target: Option<String>,
    scope: Scope,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    runner_host: String,
    #[serde(default)]
    root: String,
    owners: Vec<Owner>,
    #[serde(default)]
    executables: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    auto: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    include_labels: bool,
    /// Seconds of ended jobs a wake read asks for (the probe bounds it to 15 minutes..a day).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_window: Option<u64>,
    /// Seconds back to the wake read's last read: only jobs since then (or not yet woken) get tails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tail_within: Option<u64>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    agent: String,
    workdir: String,
    bot_id: String,
}

fn absolute(path: &str) -> bool {
    path.len() <= 1024
        && path.starts_with('/')
        && !path.chars().any(char::is_control)
        && path[1..].split('/').all(|p| !matches!(p, "" | "." | ".."))
}

fn label(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The probe's `MODEL` pattern: 1–80 bytes of `[A-Za-z0-9._:/@+-]`, starting alphanumeric.
fn model(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/@+-".contains(&b))
}

fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

impl Host {
    fn valid(&self) -> bool {
        let s = &self.scope;
        label(&self.id)
            && label(&s.hostname)
            && label(&s.runner_host)
            && absolute(&s.root)
            && match (&self.machine, &self.target) {
                (None, None) => true,
                (Some(m), Some(t)) => {
                    crate::core::valid_name(m)
                        && !t.is_empty()
                        && t.len() <= 254
                        && !t.chars().any(char::is_whitespace)
                        && !t.chars().any(char::is_control)
                }
                _ => false,
            }
            && (1..=64).contains(&s.owners.len())
            && s.owners.iter().all(|o| {
                uuid(&o.bot_id)
                    && absolute(&o.workdir)
                    && (1..=64).contains(&o.agent.len())
                    && o.agent.as_bytes()[0].is_ascii_alphanumeric()
                    && o.agent
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
            })
            && !s.executables.is_empty()
            && s.executables
                .iter()
                .all(|(k, p)| matches!(k.as_str(), "codex" | "claude") && absolute(p))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Working,
    Queued,
    Wrapper,
    Unknown,
    /// Ended within the probe's window (15 minutes). Sent to an app only when it asks.
    Ended,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Job {
    owner: String,
    job: String,
    state: State,
    provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    /// The model id sb-codejob recorded for the job; absent from older runners and probes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    /// Ended jobs only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    minutes: Option<f64>,
    /// An ended job's wake details (log, workdir, redacted tail): for its bot, never for the app.
    #[serde(default, skip_serializing)]
    finish: Option<crate::codejob_wake::Finish>,
}

impl Job {
    fn ended_fields_fit(&self) -> bool {
        match self.state {
            State::Ended => {
                self.provider.is_none()
                    && self.finish.as_ref().is_some_and(crate::codejob_wake::Finish::valid)
                    && self.exit_code.is_none_or(|c| (-1024..=1024).contains(&c))
                    && self.minutes.is_none_or(|m| m.is_finite() && (0.0..=1e6).contains(&m))
            }
            _ => self.exit_code.is_none() && self.minutes.is_none() && self.finish.is_none(),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Reading {
    complete: bool,
    jobs: Vec<Job>,
    /// The probe left out newer ended jobs (wake reads only).
    #[serde(default, skip_serializing)]
    ended_capped: bool,
}

impl Reading {
    fn ended(&self) -> impl Iterator<Item = crate::codejob_wake::Remote<'_>> {
        self.jobs.iter().filter_map(|j| {
            Some(crate::codejob_wake::Remote {
                job: &j.job,
                owner: &j.owner,
                exit_code: j.exit_code,
                minutes: j.minutes,
                finish: j.finish.as_ref().filter(|_| matches!(j.state, State::Ended))?,
            })
        })
    }

    /// Older apps cannot decode an ended job, so only an app that asks receives them.
    /// The sidebar shows jobs that ended in the last 15 minutes, whatever window was read.
    fn for_app(mut self, include_ended: bool) -> Self {
        self.jobs.retain(|j| {
            !matches!(j.state, State::Ended)
                || include_ended && j.finish.as_ref().is_some_and(|f| f.age() <= 900)
        });
        self
    }
}

#[derive(Serialize)]
pub(crate) struct HostReading {
    host: String,
    #[serde(flatten)]
    reading: Reading,
}

impl Host {
    fn connection<'a>(&self, machines: &'a [Machine]) -> Option<&'a Machine> {
        let name = self.machine.as_ref()?;
        let mut named = machines.iter().filter(|m| &m.name == name);
        let m = named.next()?;
        (named.next().is_none()
            && !m.temporary
            && !m.via
            && m.state == "connected"
            && Some(&m.target) == self.target.as_ref())
        .then_some(m)
    }

    fn scope_json(&self, wake: Option<crate::codejob_wake::WakeScope>) -> Option<String> {
        let mut scope = serde_json::to_value(&self.scope).ok()?;
        if let Some(wake) = wake {
            scope["ended_window"] = wake.window.into();
            scope["tail_within"] = wake.tail_within.into();
        }
        serde_json::to_string(&scope).ok()
    }

    async fn read(&self, core: &Core, machines: &[Machine], wake: Option<crate::codejob_wake::WakeScope>) -> Option<Reading> {
        if self.machine.is_some() {
            self.connection(machines)?;
        }
        let scope = self.scope_json(wake)?;
        let ran = core
            .codejob_activity(self.machine.as_deref(), &scope)
            .await
            .ok()?;
        self.decode(ran)
    }

    fn decode(&self, ran: crate::core::Ran) -> Option<Reading> {
        if ran.code != Some(0)
            || ran.timed_out
            || ran.truncated
            || ran.signal.is_some()
            || ran.stdout.len() > 128 * 1024
        {
            return None;
        }
        let mut reading: Reading = serde_json::from_slice(&STANDARD.decode(ran.stdout).ok()?).ok()?;
        // A bad ended row is dropped alone: it never blanks the host's running jobs.
        reading.jobs.retain(|j| !matches!(j.state, State::Ended) || j.ended_fields_fit());
        let mut jobs = HashSet::new();
        (reading.jobs.len() <= 256
            && reading.jobs.iter().all(|j| {
                crate::fleet_policy::principals::hex(&j.job, 64)
                    && jobs.insert(&j.job)
                    && self.scope.owners.iter().any(|o| o.bot_id == j.owner)
                    && j.label.as_deref().is_none_or(label)
                    && j.model.as_deref().is_none_or(model)
                    && j.ended_fields_fit()
                    && match (&j.state, &j.provider) {
                        (State::Working, Some(p)) => {
                            if self.scope.auto {
                                matches!(p.as_str(), "codex" | "claude" | "gemini" | "opencode")
                            } else {
                                self.scope.executables.contains_key(p)
                            }
                        }
                        (State::Working, None) => false,
                        (_, provider) => provider.is_none(),
                    }
            }))
        .then_some(reading)
    }
}

fn configured_hosts() -> Option<Vec<Host>> {
    let raw = match std::env::var("SWARMHUB_CODEJOB_HOSTS") {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => return Some(vec![]),
        Err(_) => return None,
    };
    if raw.len() > 64 * 1024 {
        return None;
    }
    let hosts: Vec<Host> = serde_json::from_str(&raw).ok()?;
    let mut ids = HashSet::new();
    let mut endpoints = HashSet::new();
    if hosts.len() > 8
        || !hosts
            .iter()
            .all(|h| h.valid() && ids.insert(&h.id) && endpoints.insert(&h.target))
    {
        return None;
    }
    Some(hosts)
}

fn auto_hosts(history: &crate::history::History, machines: &[Machine]) -> Vec<Host> {
    let bots = match history.db().ok().and_then(|db| crate::bots::all(&db).ok()) {
        Some(bots) if !bots.is_empty() => bots,
        _ => return vec![],
    };
    let owners: Vec<Owner> = bots
        .into_iter()
        .filter(|b| uuid(&b.id) && !b.name.trim().is_empty())
        .take(64)
        .map(|b| Owner {
            agent: b.name,
            workdir: "/".to_owned(),
            bot_id: b.id,
        })
        .collect();
    if owners.is_empty() {
        return vec![];
    }
    let mut hosts = Vec::new();
    let mut ids = HashSet::new();
    let mut endpoints = HashSet::new();
    for m in machines {
        if hosts.len() >= 8 {
            break;
        }
        if m.temporary
            || m.via
            || m.state != "connected"
            || !label(&m.name)
            || !crate::core::valid_name(&m.name)
            || m.target.is_empty()
            || !ids.insert(m.name.clone())
            || !endpoints.insert(Some(m.target.clone()))
        {
            continue;
        }
        hosts.push(Host {
            id: m.name.clone(),
            machine: Some(m.name.clone()),
            target: Some(m.target.clone()),
            scope: Scope {
                hostname: String::new(),
                runner_host: String::new(),
                root: String::new(),
                owners: owners.clone(),
                executables: BTreeMap::new(),
                auto: true,
                include_labels: true,
                ended_window: None,
                tail_within: None,
            },
        });
    }
    let local_root = std::env::var_os("SB_CODEJOB_WORKROOT")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("work")));
    if hosts.len() < 8
        && local_root.is_some_and(|p| p.is_dir())
        && ids.insert("local".to_owned())
    {
        hosts.push(Host {
            id: "local".to_owned(),
            machine: None,
            target: None,
            scope: Scope {
                hostname: String::new(),
                runner_host: String::new(),
                root: String::new(),
                owners,
                executables: BTreeMap::new(),
                auto: true,
                include_labels: true,
                ended_window: None,
                tail_within: None,
            },
        });
    }
    hosts
}

fn resolved_hosts(history: &crate::history::History, machines: &[Machine]) -> Option<Vec<Host>> {
    let explicit = std::env::var_os("SWARMHUB_CODEJOB_HOSTS").is_some();
    let hosts = configured_hosts()?;
    if explicit {
        Some(hosts)
    } else {
        Some(auto_hosts(history, machines))
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct LogTail {
    text: Option<String>,
}

pub(crate) async fn log_tail(
    axum::extract::State(workspace): axum::extract::State<crate::Workspace>,
    axum::extract::Path((host_id, owner, job)): axum::extract::Path<(String, String, String)>,
) -> Result<axum::Json<LogTail>, axum::http::StatusCode> {
    use axum::http::StatusCode;
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    if !label(&host_id) || !uuid(&owner) || !crate::fleet_policy::principals::hex(&job, 64) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let _slot = SLOTS.try_acquire().map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let core = &workspace.core;
    let machines = core.machines().await.unwrap_or_default();
    let host = resolved_hosts(&workspace.history, &machines).ok_or(StatusCode::SERVICE_UNAVAILABLE)?.into_iter()
        .find(|h| h.id == host_id && h.scope.owners.iter().any(|o| o.bot_id.eq_ignore_ascii_case(&owner)))
        .ok_or(StatusCode::NOT_FOUND)?;
    let before = if host.machine.is_some() {
        let m = host.connection(&machines).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        Some((m.session.clone(), m.host.clone(), m.since_ms))
    } else { None };
    let mut scope = serde_json::to_value(&host.scope).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    scope["preview"] = serde_json::json!({"job": job, "owner": owner.to_lowercase()});
    let ran = core.codejob_activity(host.machine.as_deref(), &scope.to_string()).await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if let Some(before) = before {
        let machines = core.machines().await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if !host.connection(&machines).is_some_and(|m| (&m.session, &m.host, m.since_ms) == (&before.0, &before.1, before.2)) {
            return Err(StatusCode::CONFLICT);
        }
    }
    if ran.code != Some(0) || ran.signal.is_some() || ran.timed_out || ran.truncated || ran.stdout.len() > 100 * 1024 {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let bytes = STANDARD.decode(ran.stdout).map_err(|_| StatusCode::BAD_GATEWAY)?;
    let tail: LogTail = serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_GATEWAY)?;
    Ok(axum::Json(tail))
}

/// Each host's reading, None when it failed or its connection changed while the probe ran.
async fn read_hosts(
    core: &Core,
    hosts: &[Host],
    machines: &[Machine],
    supports_exec: bool,
    windows: &[Option<crate::codejob_wake::WakeScope>],
) -> Vec<Option<Reading>> {
    let mut results = join_all(hosts.iter().enumerate().map(|(i, host)| async move {
        if supports_exec { host.read(core, machines, windows.get(i).copied().flatten()).await } else { None }
    }))
    .await;
    // Core machine names can be rebound during a read. Discard observations if
    // the persistent registration or connection changed while the probe ran.
    if hosts.iter().any(|h| h.connection(machines).is_some()) {
        let current = core.machines().await.unwrap_or_default();
        for (host, result) in hosts.iter().zip(&mut results) {
            if host.machine.is_some()
                && !host
                    .connection(machines)
                    .zip(host.connection(&current))
                    .is_some_and(|(a, b)| {
                        a.session == b.session && a.host == b.host && a.since_ms == b.since_ms
                    })
            {
                *result = None;
            }
        }
    }
    results
}

const WAKE_READS: std::time::Duration = std::time::Duration::from_secs(60);

/// Reads the codejob hosts on its own schedule and wakes bots whose jobs ended there.
pub(crate) fn start_wakes(core: Core, history: crate::history::History) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(WAKE_READS);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Ok(hello) = core.identify().await else { continue };
            if !hello.supports("machine.exec") {
                continue;
            }
            let machines = core.machines().await.unwrap_or_default();
            // Host resolution and the per-host windows read the database: off the async workers.
            let planned = {
                let (history, machines) = (history.clone(), machines.clone());
                tokio::task::spawn_blocking(move || {
                    let hosts = resolved_hosts(&history, &machines)?;
                    let at = crate::history::now();
                    let windows = hosts
                        .iter()
                        .map(|h| crate::codejob_wake::wake_window(&history, &h.id, at).ok().flatten())
                        .collect::<Vec<_>>();
                    Some((hosts, windows))
                })
                .await
            };
            let Ok(Some((hosts, windows))) = planned else { continue };
            if hosts.is_empty() {
                continue;
            }
            let readings = read_hosts(&core, &hosts, &machines, true, &windows).await;
            let read: Vec<(String, bool, Reading)> = hosts
                .into_iter()
                .zip(readings)
                .filter_map(|(host, reading)| Some((host.id, host.machine.is_none(), reading?)))
                .collect();
            let history = history.clone();
            let woke = tokio::task::spawn_blocking(move || {
                let mut posted = false;
                for (host, local, reading) in &read {
                    let jobs: Vec<_> = reading.ended().collect();
                    let read = crate::codejob_wake::HostRead { host, local: *local, capped: reading.ended_capped, jobs: &jobs };
                    posted |= crate::codejob_wake::remote(&history, &read, crate::history::now())?;
                }
                Ok::<_, crate::history::StoreError>(posted)
            })
            .await;
            match woke {
                Ok(Ok(true)) => crate::bots::desk::kick(),
                Ok(Ok(false)) | Err(_) => {}
                Ok(Err(error)) => eprintln!("Could not tell a bot its remote sb-codejob job ended: {error:?}"),
            }
        }
    });
}

/// None is a failed configuration read. An empty array is an explicitly unconfigured bridge.
pub(crate) async fn snapshot(
    core: &Core,
    history: &crate::history::History,
    supports_exec: bool,
    include_ended: bool,
) -> Option<Vec<HostReading>> {
    let explicit = std::env::var_os("SWARMHUB_CODEJOB_HOSTS").is_some();
    let configured = configured_hosts()?;
    let machines = if supports_exec && (!explicit || configured.iter().any(|h| h.machine.is_some())) {
        core.machines().await.unwrap_or_default()
    } else {
        vec![]
    };
    let hosts = if explicit {
        configured
    } else if supports_exec {
        auto_hosts(history, &machines)
    } else {
        vec![]
    };
    let readings = read_hosts(core, &hosts, &machines, supports_exec, &[]).await;
    let mut results: Vec<HostReading> = hosts
        .iter()
        .zip(readings)
        .map(|(host, reading)| HostReading {
            host: host.id.clone(),
            reading: reading.unwrap_or_default().for_app(include_ended),
        })
        .collect();
    if !explicit {
        // Hide auto-probed hosts that have no active external jobs to keep workspace payloads lean.
        results.retain(|r| !r.reading.jobs.is_empty());
    }
    Some(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn host() -> Host {
        serde_json::from_value(json!({"id":"builder", "machine":"builder", "target":"runner@builder",
            "scope":{"hostname":"build-host", "runner_host":"build-host", "root":"/work",
            "owners":[{"bot_id":"00112233-4455-6677-8899-aabbccddeeff", "agent":"Swarmhub", "workdir":"/project"}],
            "executables":{"codex":"/opt/bin/codex"}}})).unwrap()
    }

    fn output(jobs: Value) -> crate::core::Ran {
        serde_json::from_value(
            json!({"code":0,"timed_out":false,"truncated":false,"ms":1,"stderr":"",
            "stdout":STANDARD.encode(json!({"jobs":jobs,"complete":true}).to_string())}),
        )
        .unwrap()
    }

    #[test]
    fn only_the_pinned_persistent_connection_qualifies() {
        let h = host();
        let machine = |target, state, via| {
            serde_json::from_value(json!({
                "name":"builder","target":target,"state":state,"via":via
            }))
            .unwrap()
        };
        assert!(
            h.connection(&[machine("runner@builder", "connected", false)])
                .is_some()
        );
        assert!(
            h.connection(&[machine("other@builder", "connected", false)])
                .is_none()
        );
        assert!(
            h.connection(&[machine("runner@builder", "unreachable", false)])
                .is_none()
        );
        assert!(
            h.connection(&[machine("runner@builder", "connected", true)])
                .is_none()
        );
    }

    #[test]
    fn scope_and_reply_are_closed() {
        let mut h = host();
        assert!(h.valid());
        let mut row = json!({"job":"a".repeat(64),"owner":h.scope.owners[0].bot_id,"state":"working","provider":"codex"});
        assert!(h.decode(output(json!([row]))).is_some());
        assert!(h.decode(output(json!([row, row]))).is_none());
        row["provider"] = "claude".into();
        assert!(h.decode(output(json!([row]))).is_none());
        row["provider"] = "codex".into();
        row["owner"] = "Swarmhub".into();
        assert!(h.decode(output(json!([row]))).is_none());
        h.scope.owners[0].agent = "../Swarmhub".into();
        assert!(!h.valid());
    }

    #[test]
    fn auto_scope_accepts_known_providers_and_sanitized_labels() {
        let mut h = host();
        h.scope.auto = true;
        h.scope.include_labels = true;
        h.scope.executables.clear();
        let owner = h.scope.owners[0].bot_id.clone();
        for provider in ["codex", "claude", "gemini", "opencode"] {
            let row = json!({
                "job": "b".repeat(64),
                "owner": owner,
                "state": "working",
                "provider": provider,
                "label": "github-stars-audit"
            });
            let reading = h.decode(output(json!([row]))).expect("auto reading");
            assert_eq!(reading.jobs[0].label.as_deref(), Some("github-stars-audit"));
            assert_eq!(reading.jobs[0].provider.as_deref(), Some(provider));
        }
        let bad_provider = json!({
            "job": "c".repeat(64),
            "owner": owner,
            "state": "working",
            "provider": "bash"
        });
        assert!(h.decode(output(json!([bad_provider]))).is_none());
        let bad_label = json!({
            "job": "d".repeat(64),
            "owner": owner,
            "state": "working",
            "provider": "codex",
            "label": "../escape"
        });
        assert!(h.decode(output(json!([bad_label]))).is_none());
    }

    #[test]
    fn job_model_is_optional_validated_and_passed_through() {
        let h = host();
        let owner = h.scope.owners[0].bot_id.clone();
        let mut row = json!({"job":"e".repeat(64),"owner":owner,"state":"working","provider":"codex"});
        // An older probe sends no model.
        let reading = h.decode(output(json!([row]))).expect("reading without model");
        assert!(reading.jobs[0].model.is_none());
        assert!(serde_json::to_value(&reading).unwrap()["jobs"][0].get("model").is_none());
        row["model"] = "gpt-6.2-astra".into();
        let reading = h.decode(output(json!([row]))).expect("reading with model");
        assert_eq!(reading.jobs[0].model.as_deref(), Some("gpt-6.2-astra"));
        assert_eq!(serde_json::to_value(&reading).unwrap()["jobs"][0]["model"], "gpt-6.2-astra");
        for bad in ["", "gpt 6", "../x", "-gpt", "gpt\n", &"a".repeat(81)] {
            row["model"] = bad.into();
            assert!(h.decode(output(json!([row]))).is_none(), "{bad:?}");
        }
        row["model"] = "openai/gpt-6.2:astra@2026+x".into();
        assert!(h.decode(output(json!([row]))).is_some());
        // Unknown fields stay refused.
        row["reviewer_model"] = "gpt-6.2-astra".into();
        assert!(h.decode(output(json!([row]))).is_none());
    }

    fn ended_row(h: &Host) -> Value {
        json!({"job":"f".repeat(64),"owner":h.scope.owners[0].bot_id,"state":"ended","provider":null,
            "exit_code":1,"minutes":2.5,"finish":{"ended":"2026-12-02T10:00:00+00:00","age":120,"slug":"ovh-build",
            "woke":true,"log":"/work/Swarmhub/20261202T095700Z-ovh-build.log","workdir":"/project","tail":"boom"}})
    }

    #[test]
    fn an_ended_job_is_validated_and_its_wake_details_never_reach_the_app() {
        let h = host();
        let reading = h.decode(output(json!([ended_row(&h)]))).expect("ended reading");
        assert_eq!(reading.ended().count(), 1);
        let wire = serde_json::to_value(reading.for_app(true)).unwrap();
        assert_eq!(wire["jobs"][0]["state"], "ended");
        assert_eq!((wire["jobs"][0]["exit_code"].clone(), wire["jobs"][0]["minutes"].clone()), (json!(1), json!(2.5)));
        let text = wire.to_string();
        assert!(!text.contains("finish") && !text.contains("/project") && !text.contains("boom"), "{text}");
        // An app that did not ask for ended jobs never sees one (older apps cannot decode them).
        let reading = h.decode(output(json!([ended_row(&h)]))).unwrap();
        assert!(reading.for_app(false).jobs.is_empty());

        // A bad ended row is dropped alone; the running jobs beside it still show.
        let running = json!({"job":"a".repeat(64),"owner":h.scope.owners[0].bot_id,"state":"working","provider":"codex"});
        let mut bad = ended_row(&h);
        bad["provider"] = "codex".into();
        let mut relative = ended_row(&h);
        relative["finish"]["workdir"] = "relative".into();
        let mut bare = ended_row(&h);
        bare.as_object_mut().unwrap().remove("finish");
        let mut loose_time = ended_row(&h);
        loose_time["finish"]["ended"] = "2026-12-02 10:00:00".into();
        for bad in [bad, relative, bare, loose_time] {
            let reading = h.decode(output(json!([running.clone(), bad.clone()]))).expect("reading kept");
            assert_eq!(reading.jobs.len(), 1, "{bad}");
            assert_eq!(reading.ended().count(), 0);
        }
        // The sidebar shows 15 minutes even when a wake read asked for more.
        let mut old = ended_row(&h);
        old["finish"]["age"] = 901.into();
        let reading = h.decode(output(json!([old]))).unwrap();
        assert_eq!(reading.ended().count(), 1);
        assert!(reading.for_app(true).jobs.is_empty());
        // A wake read sends its window in the scope; the sidebar read does not.
        assert!(!h.scope_json(None).unwrap().contains("ended_window"));
        let wake = crate::codejob_wake::WakeScope { window: 3_600, tail_within: 1_200 };
        let scope = h.scope_json(Some(wake)).unwrap();
        assert!(scope.contains("\"ended_window\":3600") && scope.contains("\"tail_within\":1200"), "{scope}");
        // Running jobs carry no ended fields.
        let mut bad = json!({"job":"a".repeat(64),"owner":h.scope.owners[0].bot_id,"state":"working","provider":"codex","exit_code":0});
        assert!(h.decode(output(json!([bad.clone()]))).is_none());
        bad.as_object_mut().unwrap().remove("exit_code");
        bad["finish"] = ended_row(&h)["finish"].clone();
        assert!(h.decode(output(json!([bad]))).is_none());
        // A capped reading says so to the wake loop, never to the app.
        let ran = serde_json::from_value(json!({"code":0,"timed_out":false,"truncated":false,"ms":1,"stderr":"",
            "stdout":STANDARD.encode(json!({"jobs":[ended_row(&h)],"complete":true,"ended_capped":true}).to_string())})).unwrap();
        let reading = h.decode(ran).expect("capped reading");
        assert!(reading.ended_capped);
        assert!(!serde_json::to_string(&reading.for_app(true)).unwrap().contains("capped"));
    }
}
