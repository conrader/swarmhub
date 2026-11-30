//! Zero-token local server & service health probes:
//! - `systemd`: unit active state (`systemctl is-active`)
//! - `http`: local/LAN/HTTPS endpoint status & optional body check
//! - `disk`: free space threshold via `statvfs`
//! - `memory`: available memory threshold via `/proc/meminfo`
//! - `log_spike`: recent error pattern spike in a log file

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "probe", rename_all = "snake_case")]
pub(crate) enum HealthProbeConfig {
    Systemd {
        unit: String,
    },
    Http {
        url: String,
        #[serde(default = "default_expected_status")]
        expected_status: u16,
        #[serde(default)]
        expect_body_contains: Option<String>,
    },
    Disk {
        path: String,
        /// Fires when free percentage falls below this threshold (e.g. 10.0 for <10% free).
        min_free_percent: f64,
    },
    Memory {
        /// Fires when available RAM percentage falls below this threshold (e.g. 10.0 for <10% free).
        min_available_percent: f64,
    },
    LogSpike {
        path: String,
        pattern: String,
        #[serde(default = "default_tail_lines")]
        tail_lines: usize,
        #[serde(default = "default_spike_threshold")]
        threshold: usize,
    },
}

fn default_expected_status() -> u16 {
    200
}
fn default_tail_lines() -> usize {
    200
}
fn default_spike_threshold() -> usize {
    5
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProbeResult {
    Healthy,
    Unhealthy {
        dedupe_key: String,
        severity: &'static str,
        summary: String,
        payload: Value,
    },
}

pub(crate) fn validate_config(cfg: &HealthProbeConfig) -> Result<(), String> {
    match cfg {
        HealthProbeConfig::Systemd { unit } => {
            let valid = !unit.is_empty()
                && unit.len() <= 128
                && unit
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._@-".contains(&b));
            if !valid {
                return Err("Invalid systemd unit name.".into());
            }
        }
        HealthProbeConfig::Http { url, expected_status, .. } => {
            if !(100..=599).contains(expected_status) {
                return Err("expected_status must be a valid HTTP status code.".into());
            }
            let parsed = reqwest::Url::parse(url).map_err(|_| "Invalid probe URL.")?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err("HTTP probe URL must use http:// or https://.".into());
            }
        }
        HealthProbeConfig::Disk { path, min_free_percent } => {
            if !Path::new(path).is_absolute() || path.chars().any(char::is_control) {
                return Err("Disk probe path must be an absolute path.".into());
            }
            if !min_free_percent.is_finite() || !(0.1..=99.0).contains(min_free_percent) {
                return Err("min_free_percent must be between 0.1 and 99.0.".into());
            }
        }
        HealthProbeConfig::Memory { min_available_percent } => {
            if !min_available_percent.is_finite() || !(0.1..=99.0).contains(min_available_percent) {
                return Err("min_available_percent must be between 0.1 and 99.0.".into());
            }
        }
        HealthProbeConfig::LogSpike { path, pattern, tail_lines, threshold } => {
            if !Path::new(path).is_absolute() || path.chars().any(char::is_control) {
                return Err("Log spike path must be an absolute path.".into());
            }
            if pattern.trim().is_empty() || pattern.len() > 200 {
                return Err("Log spike pattern must be 1 to 200 characters.".into());
            }
            if *tail_lines == 0 || *tail_lines > 5_000 || *threshold == 0 {
                return Err("Log spike tail_lines must be 1..=5000 and threshold >= 1.".into());
            }
        }
    }
    Ok(())
}

/// Evaluates a single health probe with zero LLM calls.
pub(crate) async fn run_probe(client: &reqwest::Client, cfg: &HealthProbeConfig) -> ProbeResult {
    match cfg {
        HealthProbeConfig::Systemd { unit } => {
            let unit_owned = unit.clone();
            let state = tokio::task::spawn_blocking(move || {
                Command::new("systemctl")
                    .args(["is-active", &unit_owned])
                    .output()
                    .ok()
                    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| "unknown".into());
            evaluate_systemd(unit, &state)
        }
        HealthProbeConfig::Http {
            url,
            expected_status,
            expect_body_contains,
        } => match client.get(url).send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let body = resp.text().await.unwrap_or_default();
                if status != *expected_status {
                    ProbeResult::Unhealthy {
                        dedupe_key: format!("http:{url}:status:{status}"),
                        severity: "urgent",
                        summary: format!("HTTP probe {url} returned status {status} (expected {expected_status})."),
                        payload: json!({"url": url, "status": status, "expected": expected_status}),
                    }
                } else if let Some(needle) = expect_body_contains
                    && !body.contains(needle)
                {
                    ProbeResult::Unhealthy {
                        dedupe_key: format!("http:{url}:body_mismatch"),
                        severity: "normal",
                        summary: format!("HTTP probe {url} returned {status} but body did not contain `{needle}`."),
                        payload: json!({"url": url, "status": status, "missing": needle}),
                    }
                } else {
                    ProbeResult::Healthy
                }
            }
            Err(error) => ProbeResult::Unhealthy {
                dedupe_key: format!("http:{url}:unreachable"),
                severity: "urgent",
                summary: format!("HTTP probe {url} failed: {error}"),
                payload: json!({"url": url, "error": error.to_string()}),
            },
        },
        HealthProbeConfig::Disk { path, min_free_percent } => {
            let Some(free_pct) = disk_free_percent(Path::new(path)) else {
                return ProbeResult::Unhealthy {
                    dedupe_key: format!("disk:{path}:stat_failed"),
                    severity: "normal",
                    summary: format!("Disk probe could not stat path `{path}`."),
                    payload: json!({"path": path}),
                };
            };
            evaluate_disk(path, free_pct, *min_free_percent)
        }
        HealthProbeConfig::Memory { min_available_percent } => {
            let Ok(meminfo) = fs::read_to_string("/proc/meminfo") else {
                return ProbeResult::Healthy;
            };
            let Some(avail_pct) = parse_meminfo_available_percent(&meminfo) else {
                return ProbeResult::Healthy;
            };
            evaluate_memory(avail_pct, *min_available_percent)
        }
        HealthProbeConfig::LogSpike {
            path,
            pattern,
            tail_lines,
            threshold,
        } => {
            let Ok(content) = fs::read_to_string(path) else {
                return ProbeResult::Healthy;
            };
            evaluate_log_spike(path, &content, pattern, *tail_lines, *threshold)
        }
    }
}

pub(crate) fn evaluate_systemd(unit: &str, state: &str) -> ProbeResult {
    if state == "active" {
        return ProbeResult::Healthy;
    }
    ProbeResult::Unhealthy {
        dedupe_key: format!("systemd:{unit}:{state}"),
        severity: "urgent",
        summary: format!("systemd unit `{unit}` is `{state}` (expected `active`)."),
        payload: json!({"unit": unit, "state": state}),
    }
}

pub(crate) fn evaluate_disk(path: &str, free_percent: f64, min_free_percent: f64) -> ProbeResult {
    if free_percent >= min_free_percent {
        return ProbeResult::Healthy;
    }
    ProbeResult::Unhealthy {
        dedupe_key: format!("disk:{path}:low"),
        severity: if free_percent < 5.0 { "urgent" } else { "normal" },
        summary: format!(
            "Disk free space on `{path}` is {free_percent:.1}% (threshold: {min_free_percent:.1}%)."
        ),
        payload: json!({"path": path, "free_percent": free_percent, "threshold": min_free_percent}),
    }
}

pub(crate) fn parse_meminfo_available_percent(meminfo: &str) -> Option<f64> {
    let mut total: Option<f64> = None;
    let mut avail: Option<f64> = None;
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = rest.split_whitespace().next()?.parse::<f64>().ok();
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail = rest.split_whitespace().next()?.parse::<f64>().ok();
        }
    }
    let (total, avail) = (total?, avail?);
    (total > 0.0).then_some((avail / total) * 100.0)
}

pub(crate) fn evaluate_memory(avail_percent: f64, min_available_percent: f64) -> ProbeResult {
    if avail_percent >= min_available_percent {
        return ProbeResult::Healthy;
    }
    ProbeResult::Unhealthy {
        dedupe_key: "memory:low".into(),
        severity: if avail_percent < 5.0 { "urgent" } else { "normal" },
        summary: format!(
            "Available memory is {avail_percent:.1}% (threshold: {min_available_percent:.1}%)."
        ),
        payload: json!({"available_percent": avail_percent, "threshold": min_available_percent}),
    }
}

pub(crate) fn evaluate_log_spike(
    path: &str,
    content: &str,
    pattern: &str,
    tail_lines: usize,
    threshold: usize,
) -> ProbeResult {
    let needle = pattern.to_ascii_lowercase();
    let lines: Vec<&str> = content.lines().rev().take(tail_lines).collect();
    let matches: Vec<&str> = lines
        .into_iter()
        .filter(|line| line.to_ascii_lowercase().contains(&needle))
        .collect();
    if matches.len() < threshold {
        return ProbeResult::Healthy;
    }
    let sample: Vec<&str> = matches.iter().take(5).copied().collect();
    ProbeResult::Unhealthy {
        dedupe_key: format!("log_spike:{path}:{needle}"),
        severity: "normal",
        summary: format!(
            "Log spike in `{path}`: {} lines matched `{pattern}` in last {tail_lines} lines (threshold: {threshold}).",
            matches.len()
        ),
        payload: json!({"path": path, "pattern": pattern, "count": matches.len(), "sample": sample}),
    }
}

fn disk_free_percent(path: &Path) -> Option<f64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    if stat.f_blocks == 0 {
        return None;
    }
    Some((stat.f_bavail as f64 / stat.f_blocks as f64) * 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_evaluators_are_quiet_when_healthy_and_flag_real_anomalies() {
        assert_eq!(evaluate_systemd("nginx.service", "active"), ProbeResult::Healthy);
        assert!(matches!(
            evaluate_systemd("nginx.service", "failed"),
            ProbeResult::Unhealthy { severity: "urgent", .. }
        ));

        assert_eq!(evaluate_disk("/", 42.0, 15.0), ProbeResult::Healthy);
        assert!(matches!(
            evaluate_disk("/", 4.2, 15.0),
            ProbeResult::Unhealthy { severity: "urgent", .. }
        ));

        let mem = "MemTotal:       16000000 kB\nMemAvailable:    1200000 kB\n";
        let pct = parse_meminfo_available_percent(mem).unwrap();
        assert!((pct - 7.5).abs() < 0.01);
        assert!(matches!(
            evaluate_memory(pct, 10.0),
            ProbeResult::Unhealthy { .. }
        ));

        let logs = "INFO ok\nERROR db timeout\nERROR db timeout\nERROR db timeout\n";
        assert_eq!(evaluate_log_spike("/var/log/app.log", logs, "ERROR", 50, 4), ProbeResult::Healthy);
        assert!(matches!(
            evaluate_log_spike("/var/log/app.log", logs, "ERROR", 50, 3),
            ProbeResult::Unhealthy { .. }
        ));
    }
}
