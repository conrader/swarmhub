//! The usage limits of the AI accounts this server's agents run on, as the agent programs report them.
//!
//! Codex's app server says how much of its rolling windows (a few hours, a week) the signed-in account has used.
//! Rolling notifications omit the owner, so the stream refetches the snapshot and its account ID together.
//! Claude Code hands its status line command the subscription's five-hour and weekly use (`rate_limits`) after
//! every update; SwarmHub's status line saves it. Antigravity's `agy usage --json` reads the account's quota
//! groups without a model call; its hooks run that after a prompt or a reply.
//! Each workspace journal keeps the latest snapshot per core, program and account (`codex_quota`, whose name
//! predates the others: Codex rows keep the bare account ID as their key, others prefix it with the provider).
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
    let account = result["accountId"].as_str().filter(|id| !id.trim().is_empty());
    let now = crate::history::now();
    upsert(journal, launch, account.unwrap_or(""), |current| merge_codex(current, account, codex_read(result), now))
}

/// The row key of a reading other than Codex's: its provider, then its account ("" when the program names none).
fn key(provider: &str, account: Option<&str>) -> String {
    format!("{provider}:{}", account.unwrap_or(""))
}

/// Reads, merges and writes one row in a single write transaction. `update` gets the saved reading and returns
/// the one to save, or `None` to leave the row as it is.
fn upsert(journal: &Path, launch: &str, key: &str, update: impl FnOnce(Option<&Quota>) -> Option<Quota>)
    -> Result<(), Box<dyn std::error::Error>> {
    let mut db = crate::history::connection(journal)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let core: String = tx.query_row("SELECT core_id FROM journal WHERE launch_key=?1", [launch], |r| r.get(0))?;
    let previous: Option<String> = tx.query_row(
        "SELECT reading FROM codex_quota WHERE core_id=?1 AND account_id=?2", params![core, key], |r| r.get(0)
    ).optional()?;
    let current: Option<Quota> = previous.as_deref().map(serde_json::from_str).transpose()?;
    if let Some(quota) = update(current.as_ref()) {
        tx.execute("INSERT INTO codex_quota(core_id,account_id,reading) VALUES(?1,?2,?3)
            ON CONFLICT(core_id,account_id) DO UPDATE SET reading=excluded.reading",
            params![core, key, serde_json::to_string(&quota)?])?;
    }
    tx.commit()?;
    Ok(())
}

/// A status line update comes every few hundred milliseconds while Claude works. An unchanged reading is
/// rewritten at most this often, only to move its "as of" time.
const UNCHANGED_MS: i64 = 60_000;

const FIVE_HOURS: i64 = 5 * 60;
const WEEK: i64 = 7 * 24 * 60;

/// Unix seconds from a JSON number, integral or not; nothing for zero or less (Antigravity's "no reset": 1970).
fn seconds(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_f64().map(|f| f as i64)).filter(|at| *at > 0)
}

/// A Claude Code status line window (`rate_limits.five_hour`): `used_percentage` 0-100 and `resets_at` seconds.
fn claude_window(value: &Value, mins: i64) -> Option<Window> {
    let used = value.get("used_percentage")?.as_f64()?;
    Some(Window { used_percent: (used.round() as i64).clamp(0, 100), window_mins: Some(mins), resets_at: seconds(&value["resets_at"]) })
}

/// Merges the status line's `rate_limits` into the saved reading of this account. Claude Code drops a window
/// once it resets, so a window the update leaves out keeps its earlier value only until its own reset.
/// `None`: nothing to save (no subscription windows, or the same reading saved less than a minute ago).
fn merge_claude(current: Option<&Quota>, account: Option<&str>, plan: Option<&str>, limits: &Value, now_ms: i64) -> Option<Quota> {
    let earlier = current.filter(|q| q.account_id.as_deref() == account);
    let still = |window: Option<&Window>| window.filter(|w| w.resets_at.is_some_and(|at| at.saturating_mul(1000) > now_ms)).cloned();
    let primary = claude_window(&limits["five_hour"], FIVE_HOURS);
    let secondary = claude_window(&limits["seven_day"], WEEK);
    if primary.is_none() && secondary.is_none() {
        return None;
    }
    let quota = Quota {
        provider: "Claude".into(),
        account_id: account.map(str::to_owned),
        plan: plan.map(str::to_owned).or_else(|| earlier.and_then(|q| q.plan.clone())),
        primary: primary.or_else(|| still(earlier.and_then(|q| q.primary.as_ref()))),
        secondary: secondary.or_else(|| still(earlier.and_then(|q| q.secondary.as_ref()))),
        updated_ms: now_ms,
    };
    if let Some(earlier) = earlier
        && (Quota { updated_ms: now_ms, ..earlier.clone() }) == quota
        && now_ms - earlier.updated_ms < UNCHANGED_MS
    {
        return None;
    }
    Some(quota)
}

/// The signed-in Claude account (`oauthAccount` in `.claude.json`): its account UUID and plan name. Neither is
/// a credential; tokens live elsewhere and are never read.
pub(crate) fn claude_account(config: &Value) -> (Option<String>, Option<String>) {
    let account = &config["oauthAccount"];
    let text = |key: &str| account[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    (text("accountUuid"), text("planDisplayName"))
}

/// Saves the `rate_limits` of one Claude Code status line input (JSON) for this launch's core.
pub(crate) fn save_claude(journal: &Path, launch: &str, status: &Value, config: &Value) -> Result<(), Box<dyn std::error::Error>> {
    let limits = &status["rate_limits"];
    if !limits.is_object() {
        return Ok(());
    }
    let (account, plan) = claude_account(config);
    let now = crate::history::now();
    upsert(journal, launch, &key("Claude", account.as_deref()), |current| {
        merge_claude(current, account.as_deref(), plan.as_deref(), limits, now)
    })
}

/// "5-hour 12% · weekly 48%": what SwarmHub's Claude status line shows when the person has none of their own.
pub(crate) fn claude_summary(status: &Value) -> Option<String> {
    let limits = &status["rate_limits"];
    let parts: Vec<String> = [("5-hour", "five_hour"), ("weekly", "seven_day")].into_iter()
        .filter_map(|(name, key)| Some(format!("{name} {}%", claude_window(&limits[key], 0)?.used_percent)))
        .collect();
    (!parts.is_empty()).then(|| format!("Claude usage: {}", parts.join(" · ")))
}

/// The quota groups of `agy usage --json` (`command.data.groups`), one reading each: "Gemini Models" becomes
/// the provider "Antigravity Gemini". Each group's models share a five-hour and a weekly bucket, given as the
/// fraction remaining. They are kept apart from the plain "Antigravity" name, which the quota fallback reads as
/// the whole program: one group used up leaves the other's models working.
pub(crate) fn antigravity_readings(usage: &Value, now_ms: i64) -> Vec<Quota> {
    let Some(groups) = usage["command"]["data"]["groups"].as_array() else { return Vec::new() };
    groups.iter().filter_map(|group| {
        let name = group["name"].as_str()?.trim();
        let short = name.strip_suffix(" Models").or_else(|| name.strip_suffix(" models")).unwrap_or(name).trim();
        if short.is_empty() {
            return None;
        }
        let mut quota = Quota { provider: format!("Antigravity {short}"), updated_ms: now_ms, ..Quota::default() };
        for bucket in group["buckets"].as_array()? {
            let Some(remaining) = bucket["remaining_fraction"].as_f64().filter(|f| f.is_finite()) else { continue };
            let remaining = remaining.clamp(0.0, 1.0);
            // A sliver left is not used up: 100 % means the bucket refuses work.
            let used = ((1.0 - remaining) * 100.0).round() as i64;
            let used = if remaining > 0.0 { used.min(99) } else { 100 };
            let resets_at = bucket["reset_time"].as_str()
                .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                .map(|at| at.timestamp()).filter(|at| *at > 0);
            let (slot, mins) = match bucket["window"].as_str() {
                Some("5h") => (&mut quota.primary, FIVE_HOURS),
                Some("weekly") => (&mut quota.secondary, WEEK),
                _ => continue,
            };
            *slot = Some(Window { used_percent: used, window_mins: Some(mins), resets_at });
        }
        (quota.primary.is_some() || quota.secondary.is_some()).then_some(quota)
    }).collect()
}

/// Whether this core's Antigravity readings are younger than `max_age_ms`, so another `agy usage` can wait.
pub(crate) fn antigravity_fresh(journal: &Path, launch: &str, now_ms: i64, max_age_ms: i64) -> Result<bool, Box<dyn std::error::Error>> {
    let db = crate::history::connection(journal)?;
    let newest = db.prepare("SELECT q.reading FROM codex_quota q JOIN journal j ON j.core_id=q.core_id
        WHERE j.launch_key=?1 AND q.account_id GLOB 'Antigravity *'")?
        .query_map([launch], |row| row.get::<_, String>(0))?
        .filter_map(|json| serde_json::from_str::<Quota>(&json.ok()?).ok())
        .map(|quota| quota.updated_ms).max();
    Ok(newest.is_some_and(|at| now_ms - at < max_age_ms))
}

/// Saves every quota group of one `agy usage --json` answer for this launch's core. Antigravity names no
/// account, so each group has one reading per core.
pub(crate) fn save_antigravity(journal: &Path, launch: &str, usage: &Value) -> Result<(), Box<dyn std::error::Error>> {
    for quota in antigravity_readings(usage, crate::history::now()) {
        upsert(journal, launch, &key(&quota.provider, None), |_| Some(quota.clone()))?;
    }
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

    /// The status line input Claude Code 2.1.336 gave on this Mac before the session's first prompt (trimmed):
    /// only the weekly window, cached from earlier use.
    const CLAUDE_STATUS: &str = r#"{"session_id":"cfdb786d","version":"2.1.336","model":{"display_name":"Opus"},
        "rate_limits":{"seven_day":{"used_percentage":48,"resets_at":1796590800}}}"#;

    #[test]
    fn claude_status_line_limits_are_saved_per_account_and_a_reset_window_is_dropped() {
        let status: Value = serde_json::from_str(CLAUDE_STATUS).unwrap();
        let first = merge_claude(None, Some("U1"), Some("Ultra"), &status["rate_limits"], 1_000).unwrap();
        assert_eq!((first.provider.as_str(), first.account_id.as_deref(), first.plan.as_deref(), &first.primary), ("Claude", Some("U1"), Some("Ultra"), &None));
        assert_eq!(first.secondary, Some(Window { used_percent: 48, window_mins: Some(WEEK), resets_at: Some(1_796_590_800) }));
        assert!(merge_claude(Some(&first), Some("U1"), Some("Ultra"), &status["rate_limits"], 30_000).is_none(), "unchanged and recent");
        assert_eq!(merge_claude(Some(&first), Some("U1"), None, &status["rate_limits"], 61_001).unwrap().updated_ms, 61_001);

        let both = json!({"five_hour":{"used_percentage":23.5,"resets_at":1_738_425_600},"seven_day":{"used_percentage":41.2,"resets_at":1_738_857_600}});
        let next = merge_claude(Some(&first), Some("U1"), None, &both, 2_000).unwrap();
        assert_eq!((next.primary.as_ref().unwrap().used_percent, next.secondary.as_ref().unwrap().used_percent, next.plan.as_deref()), (24, 41, Some("Ultra")));
        // The five-hour window is left out after its reset; before it, the earlier value stands.
        let weekly = json!({"seven_day":{"used_percentage":42,"resets_at":1_738_857_600}});
        assert_eq!(merge_claude(Some(&next), Some("U1"), None, &weekly, 1_738_425_599_000).unwrap().primary.unwrap().used_percent, 24);
        assert!(merge_claude(Some(&next), Some("U1"), None, &weekly, 1_738_425_600_000).unwrap().primary.is_none());
        // Another account starts afresh; an API-key session (no rate_limits) and a gateway's spend limit save nothing.
        assert!(merge_claude(Some(&next), Some("U2"), None, &weekly, 3_000).unwrap().primary.is_none());
        assert!(merge_claude(None, None, None, &json!({"spend_limit":{"used_percentage":63}}), 1).is_none());
        assert_eq!(claude_summary(&json!({"rate_limits":both})).as_deref(), Some("Claude usage: 5-hour 24% · weekly 41%"));
        assert_eq!(claude_summary(&json!({})), None);
    }

    #[test]
    fn claude_limits_reach_the_feed_beside_codex_without_reading_credentials() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let config = json!({"oauthAccount":{"accountUuid":"7699d417","planDisplayName":"Ultra","emailAddress":"someone@example.com"}});
        let status: Value = serde_json::from_str(CLAUDE_STATUS).unwrap();
        save_claude(history.file(), &launch, &status, &config).unwrap();
        save_claude(history.file(), &launch, &json!({"model":{}}), &config).unwrap();
        save_codex(history.file(), &launch, &json!({"accountId":"A","rateLimits":{"primary":{"usedPercent":3}}})).unwrap();
        let db = history.db().unwrap();
        let saved = readings(&db, "core").unwrap();
        let [codex, claude] = saved.as_slice() else { panic!("expected Codex and Claude, got {saved:?}") };
        assert_eq!((codex.provider.as_str(), claude.provider.as_str()), ("Codex", "Claude"));
        assert_eq!((claude.account_id.as_deref(), claude.plan.as_deref()), (Some("7699d417"), Some("Ultra")));
        assert_eq!(claude.secondary.as_ref().unwrap().used_percent, 48);
        assert_eq!(claude_account(&json!({})), (None, None));
    }

    /// `agy usage --json` from Antigravity CLI 1.5.23 on this Mac (descriptions trimmed).
    const AGY_USAGE: &str = r#"{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},
        "command":{"name":"usage","data":{"groups":[
          {"name":"Gemini Models","buckets":[
            {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.0004912699805572629,"reset_time":"2026-12-08T07:22:07Z"},
            {"id":"gemini-5h","window":"5h","remaining_fraction":0.9992769956588745,"reset_time":"2026-12-04T09:43:29Z"}]},
          {"name":"Claude and GPT models","buckets":[
            {"id":"3p-weekly","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
            {"id":"3p-5h","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#;

    #[test]
    fn antigravity_usage_gives_one_reading_per_quota_group() {
        let usage: Value = serde_json::from_str(AGY_USAGE).unwrap();
        let [gemini, other] = antigravity_readings(&usage, 7).try_into().unwrap();
        assert_eq!((gemini.provider.as_str(), other.provider.as_str()), ("Antigravity Gemini", "Antigravity Claude and GPT"));
        assert_eq!(gemini.secondary, Some(Window { used_percent: 99, window_mins: Some(WEEK), resets_at: Some(1_796_714_527) }));
        assert_eq!(gemini.primary, Some(Window { used_percent: 0, window_mins: Some(FIVE_HOURS), resets_at: Some(1_796_377_409) }));
        assert_eq!(other.secondary, Some(Window { used_percent: 0, window_mins: Some(WEEK), resets_at: None }));
        assert_eq!((gemini.account_id.as_ref(), gemini.updated_ms), (None, 7));
        let empty = json!({"command":{"data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0,"reset_time":"2099-01-01T00:00:00Z"}]}]}}});
        assert_eq!(antigravity_readings(&empty, 1)[0].secondary.as_ref().unwrap().used_percent, 100);
        assert!(antigravity_readings(&json!({"status":"ERROR"}), 1).is_empty());

        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        assert!(!antigravity_fresh(history.file(), &launch, crate::history::now(), 60_000).unwrap());
        save_antigravity(history.file(), &launch, &usage).unwrap();
        save_antigravity(history.file(), &launch, &usage).unwrap();
        assert!(antigravity_fresh(history.file(), &launch, crate::history::now(), 60_000).unwrap());
        let db = history.db().unwrap();
        assert_eq!(readings(&db, "core").unwrap().len(), 2);
        // A used-up group is not the whole program: the quota fallback's "Antigravity" stays available.
        save_antigravity(history.file(), &launch, &empty).unwrap();
        let out: Vec<String> = exhausted(&db, 0).unwrap().into_iter().map(|(name, _)| name).collect();
        assert_eq!(out, ["Antigravity Gemini"]);
    }
}
