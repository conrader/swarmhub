//! The usage limits of the AI accounts this server's agents run on, as the agent programs report them.
//!
//! Codex's app server says how much of its rolling windows (a few hours, a week) the signed-in account has used.
//! Each workspace journal keeps the latest snapshot per core and Codex account. Rolling notifications
//! omit the owner, so the stream refetches the snapshot and its account ID together.
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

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
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The shorter rolling window (Codex: five hours) and the longer one (Codex: a week), as the program names them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<Window>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary: Option<Window>,
    pub updated_ms: i64,
}

fn window(value: &Value) -> Option<Window> {
    let used = value.get("usedPercent")?.as_i64()?;
    Some(Window {
        used_percent: used.clamp(0, 100),
        window_mins: value["windowDurationMins"].as_i64().filter(|mins| *mins > 0),
        resets_at: value["resetsAt"].as_i64().filter(|at| *at > 0),
    })
}

/// Merges a Codex `RateLimitSnapshot` into the saved reading. A rolling update is sparse: a window or plan it
/// leaves out keeps its earlier value. Snapshots of other buckets than the account's own are ignored.
fn merge_codex(current: Option<&Quota>, account_id: Option<&str>, snapshot: &Value, now_ms: i64) -> Option<Quota> {
    if snapshot["limitId"].as_str().is_some_and(|id| id != CODEX_LIMIT) {
        return None;
    }
    let mut quota = current.filter(|q| account_id.is_some() && q.account_id.as_deref() == account_id)
        .cloned().unwrap_or_else(|| Quota {
            provider: "Codex".into(), account_id: account_id.map(str::to_owned), ..Quota::default()
        });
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

/// Keep the read/merge/write atomic across agent processes. A legacy read without an account ID
/// replaces the anonymous reading in this workspace in full. The old provider-only JSON file
/// has no trustworthy owner and cannot seed any of these rows.
pub(crate) fn save_codex(journal: &Path, launch: &str, result: &Value) -> Result<(), Box<dyn std::error::Error>> {
    let mut db = crate::history::connection(journal)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let core: String = tx.query_row("SELECT core_id FROM journal WHERE launch_key=?1", [launch], |r| r.get(0))?;
    let account = result["accountId"].as_str().filter(|id| !id.trim().is_empty());
    let key = account.unwrap_or("");
    let previous: Option<String> = tx.query_row(
        "SELECT reading FROM codex_quota WHERE core_id=?1 AND account_id=?2", params![core, key], |r| r.get(0)
    ).optional()?;
    let current = previous.as_deref().map(serde_json::from_str).transpose()?;
    if let Some(quota) = merge_codex(current.as_ref(), account, codex_read(result), crate::history::now()) {
        tx.execute("INSERT INTO codex_quota(core_id,account_id,reading) VALUES(?1,?2,?3)
            ON CONFLICT(core_id,account_id) DO UPDATE SET reading=excluded.reading",
            params![core, key, serde_json::to_string(&quota)?])?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn readings(db: &Connection, core: &str) -> rusqlite::Result<Vec<Quota>> {
    let mut query = db.prepare("SELECT reading FROM codex_quota WHERE core_id=?1 ORDER BY account_id")?;
    query.query_map([core], |row| {
        let json: String = row.get(0)?;
        serde_json::from_str(&json).map_err(|e| rusqlite::Error::FromSqlConversionFailure(
            0, rusqlite::types::Type::Text, Box::new(e)))
    })?.collect()
}

/// The providers whose saved reading says a window is used up, and when that window resets (ms). A full
/// window without a reset time, or one whose reset has passed, counts no more.
pub(crate) fn exhausted(db: &Connection, now_ms: i64) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut query = db.prepare("SELECT reading FROM codex_quota")?;
    let readings = query
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for quota in readings.iter().filter_map(|json| serde_json::from_str::<Quota>(json).ok()) {
        let resets = [&quota.primary, &quota.secondary]
            .into_iter()
            .flatten()
            .filter(|window| window.used_percent >= 100)
            .filter_map(|window| window.resets_at?.checked_mul(1_000))
            .filter(|ms| *ms > now_ms)
            .max();
        if let Some(until) = resets {
            out.push((quota.provider, until));
        }
    }
    Ok(out)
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
        let first = merge_codex(None, Some("A"), &full, 1).unwrap();
        assert_eq!((first.plan.as_deref(), first.secondary.as_ref().unwrap().used_percent), (Some("pro"), 58));
        let sparse = json!({"primary":{"usedPercent":14},"planType":null});
        let next = merge_codex(Some(&first), Some("A"), &sparse, 2).unwrap();
        assert_eq!((next.secondary.as_ref().unwrap().used_percent, next.plan.as_deref(), next.updated_ms), (58, Some("pro"), 2));
        assert_eq!(next.primary.clone().unwrap(), Window { used_percent: 14, window_mins: Some(300), resets_at: Some(1_796_060_000) });
        assert!(merge_codex(Some(&next), Some("A"), &json!({"limitId":"gpt-5.5-codex","primary":{"usedPercent":90}}), 3).is_none());
        assert!(merge_codex(Some(&next), Some("A"), &json!({"credits":null}), 3).is_none(), "nothing new");
        assert_eq!(merge_codex(None, Some("A"), &json!({"secondary":{"usedPercent":140}}), 4).unwrap().secondary.unwrap().used_percent, 100);
    }

    #[test]
    fn a_read_prefers_the_accounts_own_bucket_and_the_file_round_trips() {
        let read = json!({"rateLimits":{"limitId":"other"},"rateLimitsByLimitId":{"codex":{"secondary":{"usedPercent":7}}}});
        assert_eq!(codex_read(&read)["secondary"]["usedPercent"], 7);
        assert_eq!(codex_read(&json!({"rateLimits":{"primary":{"usedPercent":3}}}))["primary"]["usedPercent"], 3);
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        save_codex(history.file(), &launch, &read).unwrap();
        let db = history.db().unwrap();
        let saved = readings(&db, "core").unwrap();
        assert_eq!((saved.len(), saved[0].provider.as_str(), saved[0].secondary.as_ref().unwrap().used_percent), (1, "Codex", 7));
    }

    #[test]
    fn a_codex_reading_at_100_percent_counts_until_its_window_resets() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        save_codex(history.file(), &launch, &json!({"accountId":"A","rateLimitsByLimitId":{"codex":{
            "primary":{"usedPercent":100,"resetsAt":2_000},"secondary":{"usedPercent":40,"resetsAt":9_000}}}})).unwrap();
        let db = history.db().unwrap();
        assert_eq!(exhausted(&db, 1_000_000).unwrap(), [("Codex".to_owned(), 2_000_000)]);
        assert!(exhausted(&db, 2_000_000).unwrap().is_empty(), "the window has reset");
    }

    #[test]
    fn alternating_codex_accounts_keep_their_own_plan_usage_and_reset() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let save = |account: Option<&str>, bucket: Value| {
            save_codex(history.file(), &launch, &json!({"accountId":account,"rateLimitsByLimitId":{"codex":bucket}})).unwrap();
        };
        save(Some("A"), json!({"planType":"pro","primary":{"usedPercent":10,"resetsAt":111}}));
        save(Some("B"), json!({"secondary":{"usedPercent":81,"resetsAt":222}}));
        save(Some("A"), json!({"primary":{"usedPercent":13}}));
        save(Some("B"), json!({"planType":"plus"}));
        save(None, json!({"planType":"pro","primary":{"usedPercent":99,"resetsAt":333}}));
        save(None, json!({"primary":{"usedPercent":1}}));

        let db = history.db().unwrap();
        let saved = readings(&db, "core").unwrap();
        assert!(readings(&db, "other-core").unwrap().is_empty());
        let [unknown, a, b] = saved.as_slice() else { panic!("expected three separate readings") };
        assert_eq!((unknown.account_id.as_ref(), unknown.plan.as_ref(), unknown.primary.as_ref().unwrap().resets_at), (None, None, None));
        assert_eq!((a.account_id.as_deref(), a.plan.as_deref(), &a.secondary), (Some("A"), Some("pro"), &None));
        assert_eq!(a.primary.as_ref().unwrap(), &Window { used_percent: 13, window_mins: None, resets_at: Some(111) });
        assert_eq!((b.account_id.as_deref(), b.plan.as_deref(), &b.primary), (Some("B"), Some("plus"), &None));
        assert_eq!(b.secondary.as_ref().unwrap(), &Window { used_percent: 81, window_mins: None, resets_at: Some(222) });
    }
}
