//! The usage limits of the AI accounts this server's agents run on, as the agent programs report them.
//!
//! Codex's app server says how much of its rolling windows (a few hours, a week) the signed-in account has used.
//! Each Codex agent's stream keeps the latest reading in one small file beside the history; the workspace feed
//! passes it on with the time it was read. Nothing here asks a provider for anything, and no other program reports
//! a limit yet, so a provider is only listed after one of its agents reported it.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const FILE: &str = "ai-quota.json";
/// The metered bucket that is the account's own Codex limit. Others are per-model aliases.
const CODEX_LIMIT: &str = "codex";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Window {
    pub used_percent: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_mins: Option<i64>,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Quota {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The shorter rolling window (Codex: five hours) and the longer one (Codex: a week), as the program names them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<Window>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary: Option<Window>,
    pub updated_ms: i64,
}

fn path(journal: &Path) -> PathBuf {
    journal.with_file_name(FILE)
}

fn window(value: &Value) -> Option<Window> {
    let used = value.get("usedPercent")?.as_i64()?;
    Some(Window {
        used_percent: used.clamp(0, 100),
        window_mins: value["windowDurationMins"].as_i64().filter(|mins| *mins > 0),
        resets_at: value["resetsAt"].as_i64().filter(|at| *at > 0),
    })
}

fn load(file: &Path) -> BTreeMap<String, Quota> {
    fs::read(file).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// Merges a Codex `RateLimitSnapshot` into the saved reading. A rolling update is sparse: a window or plan it
/// leaves out keeps its earlier value. Snapshots of other buckets than the account's own are ignored.
pub(crate) fn merge_codex(current: Option<&Quota>, snapshot: &Value, now_ms: i64) -> Option<Quota> {
    if snapshot["limitId"].as_str().is_some_and(|id| id != CODEX_LIMIT) {
        return None;
    }
    let mut quota = current.cloned().unwrap_or_else(|| Quota { provider: "Codex".into(), ..Quota::default() });
    let mut heard = false;
    for (slot, key) in [(&mut quota.primary, "primary"), (&mut quota.secondary, "secondary")] {
        if let Some(mut reading) = window(&snapshot[key]) {
            // A field the update leaves out keeps its earlier value.
            if let Some(earlier) = slot.as_ref() {
                reading.window_mins = reading.window_mins.or(earlier.window_mins);
                reading.resets_at = reading.resets_at.or(earlier.resets_at);
            }
            *slot = Some(reading);
            heard = true;
        }
    }
    if let Some(plan) = snapshot["planType"].as_str().filter(|plan| *plan != "unknown") {
        quota.plan = Some(plan.to_owned());
        heard = true;
    }
    if !heard {
        return None;
    }
    quota.updated_ms = now_ms;
    Some(quota)
}

/// The snapshot of the account's own bucket in an `account/rateLimits/read` answer.
pub(crate) fn codex_read(result: &Value) -> &Value {
    match &result["rateLimitsByLimitId"][CODEX_LIMIT] {
        Value::Null => &result["rateLimits"],
        own => own,
    }
}

pub(crate) fn save_codex(journal: &Path, snapshot: &Value) -> std::io::Result<()> {
    let file = path(journal);
    let mut all = load(&file);
    let Some(quota) = merge_codex(all.get(CODEX_LIMIT), snapshot, crate::history::now()) else {
        return Ok(());
    };
    all.insert(CODEX_LIMIT.into(), quota);
    let mut tmp = tempfile::NamedTempFile::new_in(file.parent().unwrap_or(Path::new(".")))?;
    tmp.write_all(&serde_json::to_vec(&all)?)?;
    tmp.persist(&file).map_err(|error| error.error)?;
    Ok(())
}

/// Every saved reading, for the workspace feed.
pub(crate) fn readings(journal: &Path) -> Vec<Quota> {
    load(&path(journal)).into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_sparse_codex_update_keeps_what_it_leaves_out() {
        let full = json!({"limitId":"codex","planType":"pro",
            "primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1_796_060_000},
            "secondary":{"usedPercent":58,"windowDurationMins":10080,"resetsAt":1_796_400_000}});
        let first = merge_codex(None, &full, 1).unwrap();
        assert_eq!((first.plan.as_deref(), first.secondary.as_ref().unwrap().used_percent), (Some("pro"), 58));
        let sparse = json!({"primary":{"usedPercent":14},"planType":null});
        let next = merge_codex(Some(&first), &sparse, 2).unwrap();
        assert_eq!((next.secondary.as_ref().unwrap().used_percent, next.plan.as_deref(), next.updated_ms), (58, Some("pro"), 2));
        assert_eq!(next.primary.clone().unwrap(), Window { used_percent: 14, window_mins: Some(300), resets_at: Some(1_796_060_000) });
        assert!(merge_codex(Some(&next), &json!({"limitId":"gpt-5.5-codex","primary":{"usedPercent":90}}), 3).is_none());
        assert!(merge_codex(Some(&next), &json!({"credits":null}), 3).is_none(), "nothing new");
        assert_eq!(merge_codex(None, &json!({"secondary":{"usedPercent":140}}), 4).unwrap().secondary.unwrap().used_percent, 100);
    }

    #[test]
    fn a_read_prefers_the_accounts_own_bucket_and_the_file_round_trips() {
        let read = json!({"rateLimits":{"limitId":"other"},"rateLimitsByLimitId":{"codex":{"secondary":{"usedPercent":7}}}});
        assert_eq!(codex_read(&read)["secondary"]["usedPercent"], 7);
        assert_eq!(codex_read(&json!({"rateLimits":{"primary":{"usedPercent":3}}}))["primary"]["usedPercent"], 3);
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("workspace.sqlite3");
        assert!(readings(&journal).is_empty());
        save_codex(&journal, codex_read(&read)).unwrap();
        let saved = readings(&journal);
        assert_eq!((saved.len(), saved[0].provider.as_str(), saved[0].secondary.as_ref().unwrap().used_percent), (1, "Codex", 7));
    }
}
