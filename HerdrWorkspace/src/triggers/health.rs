//! Zero-token local server & service health probes:
//! - `systemd`: unit active state (`systemctl is-active`)
//! - `http`: local/LAN/HTTPS endpoint status & optional body check
//! - `disk`: free space threshold via `statvfs`
//! - `memory`: available memory threshold via `/proc/meminfo`
//! - `log_spike`: match the initial tail once, then apply the threshold to newly completed
//!   lines in each bounded poll. Counts do not accumulate between polls.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fs, io::{self, Read, Seek, SeekFrom}, path::Path, process::Command};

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
pub(crate) async fn run_probe(client: &reqwest::Client, cfg: &HealthProbeConfig, cursor: Option<&str>) -> (ProbeResult, Option<String>) {
    let result = match cfg {
        HealthProbeConfig::Systemd { unit } => {
            let unit_owned = unit.clone();
            let state = tokio::task::spawn_blocking(move || {
                crate::no_token(&mut Command::new("systemctl"))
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
                return (ProbeResult::Unhealthy {
                    dedupe_key: format!("disk:{path}:stat_failed"),
                    severity: "normal",
                    summary: format!("Disk probe could not stat path `{path}`."),
                    payload: json!({"path": path}),
                }, None);
            };
            evaluate_disk(path, free_pct, *min_free_percent)
        }
        HealthProbeConfig::Memory { min_available_percent } => {
            let Ok(meminfo) = fs::read_to_string("/proc/meminfo") else {
                return (ProbeResult::Healthy, None);
            };
            let Some(avail_pct) = parse_meminfo_available_percent(&meminfo) else {
                return (ProbeResult::Healthy, None);
            };
            evaluate_memory(avail_pct, *min_available_percent)
        }
        HealthProbeConfig::LogSpike {
            path,
            pattern,
            tail_lines,
            threshold,
        } => {
            let path = path.clone();
            let pattern = pattern.clone();
            let (tail_lines, threshold) = (*tail_lines, *threshold);
            let cursor = cursor.and_then(|raw| serde_json::from_str(raw).ok());
            let scan = tokio::task::spawn_blocking(move || {
                scan_log(&path, &pattern, tail_lines, threshold, cursor)
            }).await;
            return match scan {
                Ok(Ok((result, cursor))) => (result, Some(json!(cursor).to_string())),
                _ => (ProbeResult::Healthy, None),
            };
        }
    };
    (result, None)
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

const LOG_POLL_BYTES: u64 = 256 * 1024;

/// At most a pattern prefix and one short sample survive a poll boundary. A
/// match becomes an event only once the writer terminates that line.
#[derive(Default, Debug, Serialize, Deserialize)]
struct LogCursor {
    inode: u64,
    offset: u64,
    suffix: Vec<u8>,
    matched: Option<String>,
    skip_fragment: bool,
}

fn scan_log(path: &str, pattern: &str, tail_lines: usize, threshold: usize, previous: Option<LogCursor>)
    -> io::Result<(ProbeResult, LogCursor)>
{
    // Open before stat so rotation cannot pair the old inode with the new file.
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("log probe requires a regular file"));
    }
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = meta.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |t| t.as_nanos() as u64);
    let initial = previous.is_none();
    let mut cursor = previous.filter(|c| c.inode == inode && c.offset <= meta.len())
        .unwrap_or(LogCursor { inode, ..Default::default() });
    if initial && meta.len() > LOG_POLL_BYTES {
        cursor.offset = meta.len() - LOG_POLL_BYTES;
        file.seek(SeekFrom::Start(cursor.offset - 1))?;
        let mut preceding = [0];
        file.read_exact(&mut preceding)?;
        cursor.skip_fragment = preceding[0] != b'\n';
    }
    file.seek(SeekFrom::Start(cursor.offset))?;
    let mut bytes = Vec::new();
    file.take(LOG_POLL_BYTES.min(meta.len() - cursor.offset)).read_to_end(&mut bytes)?;
    cursor.offset += bytes.len() as u64;
    let mut lines = bytes.as_slice();
    if initial && let Some((at, _)) = bytes.iter().enumerate().rev().filter(|(_, b)| **b == b'\n').nth(tail_lines) {
        lines = &bytes[at + 1..];
        cursor.skip_fragment = false;
    }
    let result = evaluate_log_spike(path, lines, pattern, threshold, &mut cursor);
    Ok((result, cursor))
}

fn evaluate_log_spike(path: &str, bytes: &[u8], pattern: &str, threshold: usize, cursor: &mut LogCursor) -> ProbeResult {
    let needle = pattern.to_ascii_lowercase();
    let mut count = 0;
    let mut sample = Vec::new();
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        let complete = line.ends_with(b"\n");
        if cursor.skip_fragment {
            cursor.skip_fragment = !complete;
            continue;
        }
        if cursor.matched.is_none() {
            cursor.suffix.extend_from_slice(line.strip_suffix(b"\n").unwrap_or(line));
            let text = String::from_utf8_lossy(&cursor.suffix);
            if text.to_ascii_lowercase().contains(&needle) {
                cursor.matched = Some(text.trim_end_matches('\r').chars().take(240).collect());
            }
        }
        if complete {
            if let Some(hit) = cursor.matched.take() {
                count += 1;
                if sample.len() < 5 { sample.push(hit); }
            }
            cursor.suffix.clear();
        } else {
            // A match spanning two writes needs at most needle.len()-1 previous bytes.
            let keep = needle.len().saturating_sub(1);
            cursor.suffix.drain(..cursor.suffix.len().saturating_sub(keep));
        }
    }
    if count < threshold {
        return ProbeResult::Healthy;
    }
    ProbeResult::Unhealthy {
        dedupe_key: format!("log_spike:{path}:{needle}"),
        severity: "normal",
        summary: format!("Log spike in `{path}`: {count} lines matched `{pattern}` (threshold: {threshold})."),
        payload: json!({"path": path, "pattern": pattern, "count": count, "sample": sample}),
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
    fn log_cursor_completes_an_oversized_line_across_the_byte_cap() {
        use std::io::Write;
        let mut log = tempfile::NamedTempFile::new().unwrap();
        let path = log.path().to_str().unwrap().to_owned();
        let (_, initial) = scan_log(&path, "alert", 1, 1, None).unwrap();
        log.write_all(&vec![b'x'; LOG_POLL_BYTES as usize - 2]).unwrap();
        log.write_all(b"ALERT\nalert\nclean\n").unwrap();
        let (quiet, partial) = scan_log(&path, "alert", 1, 1, Some(initial)).unwrap();
        assert_eq!(quiet, ProbeResult::Healthy);
        assert_eq!(partial.offset, LOG_POLL_BYTES);
        assert!(partial.suffix.len() < "alert".len());
        let (result, end) = scan_log(&path, "alert", 1, 1, Some(partial)).unwrap();
        let ProbeResult::Unhealthy { payload, .. } = result else { panic!("expected a spike") };
        assert_eq!(payload["count"], 2);
        assert_eq!(end.offset, log.as_file().metadata().unwrap().len());
    }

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
        assert_eq!(evaluate_log_spike("/var/log/app.log", logs.as_bytes(), "ERROR", 4, &mut LogCursor::default()), ProbeResult::Healthy);
        assert!(matches!(
            evaluate_log_spike("/var/log/app.log", logs.as_bytes(), "ERROR", 3, &mut LogCursor::default()),
            ProbeResult::Unhealthy { .. }
        ));
    }
}
