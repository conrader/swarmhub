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

/// Bounded fallback TTL when a Claude CLI quota-limit TUI menu appears without a known `resets_at`.
pub(crate) const CLAUDE_LATCH_FALLBACK_TTL_SECS: i64 = 3_600;
/// Tolerance when checking whether an upstream probe advanced to a strictly newer reset window.
const LATCH_RESET_ADVANCE_TOLERANCE_SECS: i64 = 60;

/// Authoritative CLI-observed exhaustion latch (e.g., Claude Code TUI hard-block prompt while upstream
/// probe lags at <100%). Prevents lagging `<100%` probes for the same reset window from clearing `100%`/`out`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExhaustedLatch {
    pub latched_ms: i64,
    /// Unix seconds until which the latch holds (real `resets_at`, or bounded TTL when unknown).
    pub until_secs: i64,
    /// `"primary"` (5h) or `"secondary"` (7d / weekly).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    /// True when `until_secs` came from an actual reset timestamp rather than the bounded fallback TTL.
    #[serde(default)]
    pub known_reset: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Quota {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The shorter rolling window (Codex: five hours) and the longer one (Codex: a week), as the program names them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<Window>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary: Option<Window>,
    /// Whether the account can continue past a full window using Codex credits or Claude extra usage.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub extra_usage: bool,
    pub updated_ms: i64,
    /// Active CLI-observed hard-block exhaustion latch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exhausted_latch: Option<ExhaustedLatch>,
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
fn merge_codex(
    current: Option<&Quota>,
    account_id: Option<&str>,
    account_email: Option<&str>,
    snapshot: &Value,
    now_ms: i64,
) -> Option<Quota> {
    if snapshot["limitId"].as_str().is_some_and(|id| id != CODEX_LIMIT) {
        return None;
    }
    let mut quota = current.filter(|q| account_id.is_some() && q.account_id.as_deref() == account_id)
        .cloned().unwrap_or_else(|| Quota {
            provider: "Codex".into(), account_id: account_id.map(str::to_owned), ..Quota::default()
        });
    if let Some(email) = account_email {
        quota.account_email = Some(email.to_owned());
    }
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
    let credits = &snapshot["credits"];
    let spend_control_reached = credits["spendControlReached"].as_bool() == Some(true)
        || snapshot["spendControlReached"].as_bool() == Some(true);
    if spend_control_reached {
        quota.extra_usage = false;
        heard = true;
    } else if credits.is_object() {
        let unlimited = credits["unlimited"].as_bool();
        let has_credits = credits["hasCredits"].as_bool();
        if unlimited.is_some() || has_credits.is_some() {
            quota.extra_usage = unlimited == Some(true) || has_credits == Some(true);
        }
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
    let template = std::env::var("SWARMHUB_AI_ACCOUNT_TEMPLATE").ok();
    let (key, merge) = codex_update(result, template.as_deref(), crate::history::now());
    upsert(journal, launch, &key, merge)
}

/// Saves an account probe directly under the Core ID.
pub(crate) fn save_codex_for_core(journal: &Path, core: &str, result: &Value) -> Result<(), Box<dyn std::error::Error>> {
    save_codex_for_template(journal, core, result, None)
}

pub(crate) fn save_codex_for_template(journal: &Path, core: &str, result: &Value, template: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let (key, merge) = codex_update(result, template, crate::history::now());
    upsert_for_core(&mut crate::history::queued_writer(journal)?, core, &key, merge)
}

fn codex_update<'a>(result: &'a Value, template: Option<&'a str>, now: i64)
    -> (String, impl Fn(Option<&Quota>) -> Option<Quota> + 'a)
{
    let account = result["accountId"].as_str().map(str::trim).filter(|id| !id.is_empty());
    let email = result["accountEmail"]
        .as_str()
        .or_else(|| result["account"]["email"].as_str())
        .map(str::trim)
        .filter(|e| is_safe_email(e));
    let managed = template.and_then(crate::ai_accounts::managed_id);
    let key = if let Some(template) = template.filter(|_| managed.is_some()) {
        format!("managed:{template}")
    } else {
        account.unwrap_or("").to_owned()
    };
    (key, move |current| {
        let mut quota = merge_codex(current, account, email, codex_read(result), now)?;
        quota.template = template.filter(|_| managed.is_some()).map(str::to_owned);
        quota.managed_account_id = managed.map(str::to_owned);
        Some(quota)
    })
}

/// The row key of a reading other than Codex's: its provider, then its account ("" when the program names none).
fn key(provider: &str, account: Option<&str>) -> String {
    format!("{provider}:{}", account.unwrap_or(""))
}

/// Reads, merges and writes one row in a single write transaction. `update` gets the saved reading and returns
/// the one to save, or `None` to leave the row as it is.
fn upsert(journal: &Path, launch: &str, key: &str, update: impl Fn(Option<&Quota>) -> Option<Quota>)
    -> Result<(), Box<dyn std::error::Error>> {
    upsert_on(&mut crate::history::queued_writer(journal)?, launch, key, update)
}

fn upsert_for_core(
    db: &mut Connection,
    core: &str,
    key: &str,
    update: impl Fn(Option<&Quota>) -> Option<Quota>,
) -> Result<(), Box<dyn std::error::Error>> {
    merge_reading(db, key, |_| Ok((core.to_owned(), None)), update)
}

fn upsert_on(db: &mut Connection, launch: &str, key: &str, update: impl Fn(Option<&Quota>) -> Option<Quota>)
    -> Result<(), Box<dyn std::error::Error>> {
    merge_reading(db, key, |db| {
        db.query_row("SELECT core_id, launch_template FROM journal WHERE launch_key=?1", [launch], |r| Ok((r.get(0)?, r.get(1)?)))
    }, update)
}

// Parse and serialize before writer admission. Unchanged status lines and
// irrelevant buckets never queue for the lock. Recheck both the launch binding
// and raw reading under BEGIN IMMEDIATE so concurrent sparse updates compose.
fn merge_reading(
    db: &mut Connection,
    key: &str,
    resolve: impl Fn(&Connection) -> rusqlite::Result<(String, Option<String>)>,
    update: impl Fn(Option<&Quota>) -> Option<Quota>,
) -> Result<(), Box<dyn std::error::Error>> {
    let read = |db: &Connection| -> rusqlite::Result<_> {
        // Hooks can run outside the template shell. Recheck the journal binding under the lock.
        let (core, template) = resolve(db)?;
        let managed = template.filter(|t| matches!(crate::ai_accounts::stock_template(t),
            Some("swarmhub-claude" | "swarmhub-antigravity")));
        let key = match &managed {
            Some(t) => format!("managed:{t}:{}", key.split_once(':').map_or(key, |(provider, _)| provider)),
            None => key.to_owned(),
        };
        let reading: Option<String> = db.query_row(
            "SELECT reading FROM codex_quota WHERE core_id=?1 AND account_id=?2",
            params![core, key], |r| r.get(0),
        ).optional()?;
        Ok((core, key, managed, reading))
    };
    let merge = |raw: Option<&str>, managed: Option<&str>| -> serde_json::Result<Option<String>> {
        let current = raw.map(serde_json::from_str).transpose()?;
        let Some(mut quota) = update(current.as_ref()) else { return Ok(None) };
        if let Some(template) = managed {
            quota.template = Some(template.to_owned());
            quota.managed_account_id = crate::ai_accounts::managed_id(template).map(str::to_owned);
        }
        serde_json::to_string(&quota).map(Some)
    };
    let previous = read(db)?;
    let Some(mut reading) = merge(previous.3.as_deref(), previous.2.as_deref())? else {
        return Ok(());
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = read(&tx)?;
    if current != previous {
        let Some(updated) = merge(current.3.as_deref(), current.2.as_deref())? else {
            return Ok(());
        };
        reading = updated;
    }
    tx.execute("INSERT INTO codex_quota(core_id,account_id,reading) VALUES(?1,?2,?3)
        ON CONFLICT(core_id,account_id) DO UPDATE SET reading=excluded.reading",
        params![current.0, current.1, reading])?;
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
    // Floor: 99.5 % is not used up, and only 100 % may read as a full window.
    Some(Window { used_percent: (used.floor() as i64).clamp(0, 100), window_mins: Some(mins), resets_at: seconds(&value["resets_at"]) })
}

/// Merges the status line's `rate_limits` into the saved reading of this account. Claude Code drops a window
/// once it resets, so a window the update leaves out keeps its earlier value only until its own reset.
/// Preserves an active CLI-observed `exhausted_latch` against lagging `<100%` probes for the same reset window,
/// clearing cleanly once `now_ms >= latch.until_secs * 1000` or upstream reports a strictly newer reset window.
/// `None`: nothing to save (no subscription windows, or the same reading saved less than a minute ago).
fn merge_claude(current: Option<&Quota>, who: &ClaudeAccount, limits: &Value, now_ms: i64) -> Option<Quota> {
    let account = who.account.as_deref();
    let same_account = current.filter(|q| q.account_id.as_deref() == account);
    let latch_source = same_account.or_else(|| {
        current.filter(|q| q.account_id.is_none() && q.exhausted_latch.is_some())
    });
    let still = |window: Option<&Window>| window.filter(|w| w.resets_at.is_some_and(|at| at.saturating_mul(1000) > now_ms)).cloned();
    let incoming_primary = claude_window(&limits["five_hour"], FIVE_HOURS);
    let incoming_secondary = claude_window(&limits["seven_day"], WEEK);
    if incoming_primary.is_none() && incoming_secondary.is_none() {
        return None;
    }
    let mut primary = incoming_primary.clone().or_else(|| still(same_account.and_then(|q| q.primary.as_ref())));
    let mut secondary = incoming_secondary.clone().or_else(|| still(same_account.and_then(|q| q.secondary.as_ref())));
    let mut extra_usage = who.extra_usage;
    let mut exhausted_latch = None;

    if let Some(latch) = latch_source.and_then(|q| q.exhausted_latch.as_ref())
        && active_latch_until_raw(latch, now_ms).is_some()
    {
        let is_primary = latch.window.as_deref() == Some("primary");
        let incoming_for_latched = if is_primary { incoming_primary.as_ref() } else { incoming_secondary.as_ref() };
        let advanced_reset = latch.known_reset
            && incoming_for_latched
                .and_then(|w| w.resets_at)
                .is_some_and(|at| at > latch.until_secs.saturating_add(LATCH_RESET_ADVANCE_TOLERANCE_SECS));
        if !advanced_reset {
            exhausted_latch = Some(latch.clone());
            extra_usage = false;
            let (slot, default_mins) = if is_primary { (&mut primary, FIVE_HOURS) } else { (&mut secondary, WEEK) };
            let prev_mins = slot.as_ref().and_then(|w| w.window_mins).unwrap_or(default_mins);
            *slot = Some(Window {
                used_percent: 100,
                window_mins: Some(prev_mins),
                resets_at: Some(latch.until_secs),
            });
        }
    }

    let quota = Quota {
        provider: "Claude".into(),
        account_id: account.map(str::to_owned),
        template: same_account.and_then(|q| q.template.clone()),
        managed_account_id: same_account.and_then(|q| q.managed_account_id.clone()),
        account_label: same_account.and_then(|q| q.account_label.clone()),
        account_email: who.email.clone().or_else(|| same_account.and_then(|q| q.account_email.clone())),
        plan: who.plan.clone().or_else(|| same_account.and_then(|q| q.plan.clone())),
        primary,
        secondary,
        extra_usage,
        updated_ms: now_ms,
        exhausted_latch,
    };
    if let Some(earlier) = same_account
        && (Quota { updated_ms: now_ms, ..earlier.clone() }) == quota
        && now_ms - earlier.updated_ms < UNCHANGED_MS
    {
        return None;
    }
    Some(quota)
}

fn active_latch_until_raw(latch: &ExhaustedLatch, now_ms: i64) -> Option<i64> {
    let until_ms = latch.until_secs.checked_mul(1_000)?;
    (until_ms > now_ms).then_some(until_ms)
}

fn active_latch_until(quota: &Quota, now_ms: i64) -> Option<i64> {
    active_latch_until_raw(quota.exhausted_latch.as_ref()?, now_ms)
}

fn apply_claude_latch(quota: &mut Quota, parsed_resets_at_secs: Option<i64>, now_ms: i64) -> i64 {
    let now_secs = now_ms / 1_000;
    let parsed = parsed_resets_at_secs.filter(|at| at.saturating_mul(1_000) > now_ms);
    let active_primary = quota.primary.as_ref().filter(|w| window_active(w, now_ms));
    let active_secondary = quota.secondary.as_ref().filter(|w| window_active(w, now_ms));
    let existing_latch = quota
        .exhausted_latch
        .as_ref()
        .filter(|l| active_latch_until_raw(l, now_ms).is_some())
        .cloned();

    let (is_primary, until_secs, known_reset) = if let Some(parsed_secs) = parsed {
        let far_weekly = parsed_secs.saturating_sub(now_secs) > FIVE_HOURS * 60 + 3_600;
        let pick_primary = if far_weekly {
            false
        } else if active_secondary
            .and_then(|w| w.resets_at)
            .is_some_and(|at| (at - parsed_secs).abs() <= 7_200)
        {
            false
        } else if active_primary.is_some() {
            true
        } else {
            active_secondary.is_none_or(|w| w.used_percent < 80)
        };
        let existing_reset = if pick_primary {
            active_primary.and_then(|w| w.resets_at)
        } else {
            active_secondary.and_then(|w| w.resets_at)
        };
        let chosen_reset = existing_reset
            .filter(|at| (*at - parsed_secs).abs() <= 7_200)
            .unwrap_or(parsed_secs);
        (pick_primary, chosen_reset, true)
    } else if let Some(sec) = active_secondary.filter(|w| w.used_percent >= 80 || active_primary.is_none()) {
        match sec.resets_at {
            Some(at) => (false, at, true),
            None => (false, now_secs.saturating_add(CLAUDE_LATCH_FALLBACK_TTL_SECS), false),
        }
    } else if let Some(pri) = active_primary {
        match pri.resets_at {
            Some(at) => (true, at, true),
            None => (true, now_secs.saturating_add(CLAUDE_LATCH_FALLBACK_TTL_SECS), false),
        }
    } else if let Some(sec) = active_secondary {
        match sec.resets_at {
            Some(at) => (false, at, true),
            None => (false, now_secs.saturating_add(CLAUDE_LATCH_FALLBACK_TTL_SECS), false),
        }
    } else if let Some(latch) = existing_latch {
        (latch.window.as_deref() == Some("primary"), latch.until_secs, latch.known_reset)
    } else {
        (false, now_secs.saturating_add(CLAUDE_LATCH_FALLBACK_TTL_SECS), false)
    };

    let (slot, default_mins, win_name) = if is_primary {
        (&mut quota.primary, FIVE_HOURS, "primary")
    } else {
        (&mut quota.secondary, WEEK, "secondary")
    };
    let mins = slot.as_ref().and_then(|w| w.window_mins).unwrap_or(default_mins);
    *slot = Some(Window { used_percent: 100, window_mins: Some(mins), resets_at: Some(until_secs) });
    quota.provider = "Claude".into();
    quota.extra_usage = false;
    quota.updated_ms = now_ms;
    quota.exhausted_latch = Some(ExhaustedLatch {
        latched_ms: now_ms,
        until_secs,
        window: Some(win_name.to_owned()),
        known_reset,
    });
    until_secs.saturating_mul(1_000)
}

/// Immediately latches Claude quota `exhausted` (`100%` / `out`) in `codex_quota` when the CLI hits
/// its hard-block TUI menu, preserving existing account metadata and `resets_at` (or parsed menu reset /
/// bounded TTL). Returns the latched reset time in ms.
pub(crate) fn latch_claude_exhausted_db(
    db: &Connection,
    core: &str,
    managed_template: Option<&str>,
    parsed_resets_at_secs: Option<i64>,
    now_ms: i64,
) -> rusqlite::Result<i64> {
    let mut query = db.prepare("SELECT core_id, account_id, reading FROM codex_quota")?;
    let rows: Vec<(String, String, Quota)> = query
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
        .filter_map(|row| {
            let (row_core, row_key, json) = row.ok()?;
            let quota: Quota = serde_json::from_str(&json).ok()?;
            (quota.provider == "Claude"
                && quota.template.as_deref() == managed_template
                && now_ms.saturating_sub(quota.updated_ms) <= CLAUDE_STALE_MS)
                .then_some((row_core, row_key, quota))
        })
        .collect();
    drop(query);

    let mut until_ms = None;
    for (row_core, row_key, mut quota) in rows {
        let prev = quota.clone();
        let latched_until = apply_claude_latch(&mut quota, parsed_resets_at_secs, now_ms);
        until_ms = Some(until_ms.map_or(latched_until, |cur: i64| cur.max(latched_until)));
        let same_latch = prev.exhausted_latch.as_ref().zip(quota.exhausted_latch.as_ref()).is_some_and(|(a, b)| {
            a.until_secs == b.until_secs && a.window == b.window && a.known_reset == b.known_reset
        });
        let unchanged = same_latch
            && prev.extra_usage == quota.extra_usage
            && prev.primary == quota.primary
            && prev.secondary == quota.secondary
            && now_ms.saturating_sub(prev.updated_ms) < UNCHANGED_MS;
        if unchanged {
            continue;
        }
        if let Ok(encoded) = serde_json::to_string(&quota) {
            db.execute(
                "INSERT INTO codex_quota(core_id,account_id,reading) VALUES(?1,?2,?3)
                 ON CONFLICT(core_id,account_id) DO UPDATE SET reading=excluded.reading",
                params![row_core, row_key, encoded],
            )?;
        }
    }
    if let Some(until_ms) = until_ms {
        return Ok(until_ms);
    }

    let mut quota = Quota { provider: "Claude".into(), ..Quota::default() };
    let row_key = if let Some(template) = managed_template {
        quota.template = Some(template.to_owned());
        quota.managed_account_id = crate::ai_accounts::managed_id(template).map(str::to_owned);
        format!("managed:{template}:Claude")
    } else {
        let host = HostIdentities::from_env()
            .claude_config
            .as_deref()
            .and_then(cached_claude_config_identity);
        if let Some(who) = host {
            quota.account_id = who.account.clone();
            quota.account_email = who.email;
            quota.plan = who.plan;
        }
        key("Claude", quota.account_id.as_deref())
    };
    let latched_until = apply_claude_latch(&mut quota, parsed_resets_at_secs, now_ms);
    if let Ok(encoded) = serde_json::to_string(&quota) {
        db.execute(
            "INSERT INTO codex_quota(core_id,account_id,reading) VALUES(?1,?2,?3)
             ON CONFLICT(core_id,account_id) DO UPDATE SET reading=excluded.reading",
            params![core, row_key, encoded],
        )?;
    }
    Ok(latched_until)
}

/// The signed-in Claude account (`oauthAccount` in `.claude.json`): its UUID, email, plan name and whether it
/// buys extra usage. None is a credential; tokens live elsewhere and are never read.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ClaudeAccount {
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub plan: Option<String>,
    pub extra_usage: bool,
}

pub(crate) fn claude_account(config: &Value) -> ClaudeAccount {
    let account = &config["oauthAccount"];
    let text = |key: &str| account[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    ClaudeAccount {
        account: text("accountUuid"),
        email: text("emailAddress").filter(|e| is_safe_email(e)),
        plan: text("planDisplayName"),
        extra_usage: account["hasExtraUsageEnabled"].as_bool().unwrap_or(false),
    }
}

/// `.claude.json` is a few hundred KB and the status line runs often: its account is kept beside the journal
/// (`claude-account.json`) with the file's path, size and modification time, and read again only when they change.
pub(crate) fn cached_claude_account(cache: &Path, config: &Path) -> ClaudeAccount {
    #[derive(Deserialize, Serialize)]
    struct Cached { path: std::path::PathBuf, stamp: (u64, u128), who: ClaudeAccount }
    let Ok(meta) = std::fs::metadata(config) else { return ClaudeAccount::default() };
    let modified = meta.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    let stamp = (meta.len(), modified);
    if let Some(hit) = std::fs::read(cache).ok().and_then(|bytes| serde_json::from_slice::<Cached>(&bytes).ok())
        && hit.path == config && hit.stamp == stamp
    {
        return hit.who;
    }
    let who = std::fs::read(config).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .map(|value: Value| claude_account(&value)).unwrap_or_default();
    if let Some(folder) = cache.parent()
        && let Ok(mut file) = tempfile::NamedTempFile::new_in(folder)
        && serde_json::to_writer(&mut file, &Cached { path: config.to_path_buf(), stamp, who: who.clone() }).is_ok()
    {
        let _ = file.persist(cache);
    }
    who
}

/// The status line waits at most this long for the journal; a busy journal skips this update, not the line.
const STATUS_LINE_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// Saves the `rate_limits` of one Claude Code status line input (JSON) for this launch's core.
pub(crate) fn save_claude(journal: &Path, launch: &str, status: &Value, who: &ClaudeAccount) -> Result<(), Box<dyn std::error::Error>> {
    let limits = &status["rate_limits"];
    if !limits.is_object() {
        return Ok(());
    }
    let mut db = crate::history::connect(journal, STATUS_LINE_WAIT)?;
    let now = crate::history::now();
    upsert_on(&mut db, launch, &key("Claude", who.account.as_deref()), |current| merge_claude(current, who, limits, now))
}

/// The windows of a `rate_limit_event` of Claude Code over stream-json, as the status line gives them. An event tells
/// `utilization` as a fraction (0 to 1, above 1 past the limit) and `resetsAt` in Unix seconds. The fields beside
/// `unifiedWindows` are about the one window that `rateLimitType` names. Windows with other names are left out.
fn claude_event_limits(info: &Value) -> Value {
    let mut limits = serde_json::Map::new();
    for name in ["five_hour", "seven_day"] {
        let window = &info["unifiedWindows"][name];
        let named = (info["rateLimitType"] == name).then_some(info);
        let Some(used) = window["utilization"].as_f64().or_else(|| named?["utilization"].as_f64()).filter(|used| *used >= 0.0) else {
            continue;
        };
        // 0.29 * 100 is a little less than 29, which `claude_window` would floor to 28.
        let percent = (used * 100.0 * 1e6).round() / 1e6;
        let resets_at = seconds(&window["resetsAt"]).or_else(|| seconds(&named?["resetsAt"]));
        limits.insert(name.into(), serde_json::json!({"used_percentage": percent, "resets_at": resets_at}));
    }
    Value::Object(limits)
}

/// `merge_claude` for an event. A window that comes without its reset keeps the saved one until then.
fn merge_claude_event(current: Option<&Quota>, who: &ClaudeAccount, limits: &Value, now_ms: i64) -> Option<Quota> {
    let mut limits = limits.clone();
    let earlier = current.filter(|quota| quota.account_id == who.account);
    for (name, saved) in [
        ("five_hour", earlier.and_then(|quota| quota.primary.as_ref())),
        ("seven_day", earlier.and_then(|quota| quota.secondary.as_ref())),
    ] {
        if let Some(window) = limits.get_mut(name)
            && window["resets_at"].is_null()
            && let Some(at) = saved.and_then(|saved| saved.resets_at).filter(|at| at.saturating_mul(1000) > now_ms)
        {
            window["resets_at"] = at.into();
        }
    }
    merge_claude(current, who, &limits, now_ms)
}

/// Saves the `rate_limit_info` of one `rate_limit_event` for this launch's core. A stream has no status line.
pub(crate) fn save_claude_event(journal: &Path, launch: &str, info: &Value, who: &ClaudeAccount) -> Result<(), Box<dyn std::error::Error>> {
    let limits = claude_event_limits(info);
    if limits.as_object().is_none_or(serde_json::Map::is_empty) {
        return Ok(());
    }
    let mut db = crate::history::connect(journal, STATUS_LINE_WAIT)?;
    let now = crate::history::now();
    upsert_on(&mut db, launch, &key("Claude", who.account.as_deref()), |current| merge_claude_event(current, who, &limits, now))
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
            // Floor: a sliver left is not used up; 100 % means the bucket refuses work.
            let used = if remaining > 0.0 { (((1.0 - remaining) * 100.0).floor() as i64).min(99) } else { 100 };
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

/// The right to ask `agy usage` now: held while it runs, so a second hook leaves it alone, and dated, so an
/// attempt (failed or not) waits `every_ms` before the next one. `None` when another holds it or it is too soon.
pub(crate) fn claim_antigravity(file: &Path, now_ms: i64, every_ms: i64) -> Option<std::fs::File> {
    claim_probe(file, now_ms, every_ms)
}

/// The right to run a background Codex quota probe now: same single-flight + backoff semantics as `claim_antigravity`.
pub(crate) fn claim_codex_probe(file: &Path, now_ms: i64, every_ms: i64) -> Option<std::fs::File> {
    claim_probe(file, now_ms, every_ms)
}

fn claim_probe(file: &Path, now_ms: i64, every_ms: i64) -> Option<std::fs::File> {
    use std::io::{Read, Seek, Write};
    let mut claim = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(file).ok()?;
    claim.try_lock().ok()?;
    let mut text = String::new();
    claim.read_to_string(&mut text).ok()?;
    if text.trim().parse::<i64>().is_ok_and(|last| (0..every_ms).contains(&(now_ms - last))) {
        return None;
    }
    claim.set_len(0).ok()?;
    claim.rewind().ok()?;
    write!(claim, "{now_ms}").ok()?;
    claim.sync_data().ok()?;
    Some(claim)
}

/// Saves every quota group of one `agy usage --json` answer for this launch's core. Antigravity names no
/// account, so each group has one reading per core.
#[cfg(test)]
pub(crate) fn save_antigravity(journal: &Path, launch: &str, usage: &Value) -> Result<(), Box<dyn std::error::Error>> {
    save_antigravity_with_email(journal, launch, usage, None)
}

pub(crate) fn save_antigravity_with_email(
    journal: &Path,
    launch: &str,
    usage: &Value,
    account_email: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let email = account_email.map(str::trim).filter(|e| is_safe_email(e));
    for quota in antigravity_readings(usage, crate::history::now()) {
        upsert(journal, launch, &key(&quota.provider, None), |current| {
            let mut next = quota.clone();
            next.account_email = email
                .map(str::to_owned)
                .or_else(|| current.and_then(|q| q.account_email.clone()));
            Some(next)
        })?;
    }
    Ok(())
}

/// Saves every quota group of one `agy usage --json` probe directly under `core_id` (optionally scoped
/// to a managed Antigravity template such as `swarmhub-agy-<id>`).
#[cfg(test)]
pub(crate) fn save_antigravity_for_template(
    journal: &Path,
    core: &str,
    usage: &Value,
    template: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    save_antigravity_for_template_with_email(journal, core, usage, template, None)
}

pub(crate) fn save_antigravity_for_template_with_email(
    journal: &Path,
    core: &str,
    usage: &Value,
    template: Option<&str>,
    account_email: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let readings = antigravity_readings(usage, crate::history::now());
    if readings.is_empty() {
        return Ok(());
    }
    let email = account_email.map(str::trim).filter(|e| is_safe_email(e));
    let mut db = crate::history::queued_writer(journal)?;
    for quota in readings {
        merge_reading(
            &mut db,
            &key(&quota.provider, None),
            |_| Ok((core.to_owned(), template.map(str::to_owned))),
            |current| {
                let mut next = quota.clone();
                next.account_email = email
                    .map(str::to_owned)
                    .or_else(|| current.and_then(|q| q.account_email.clone()));
                Some(next)
            },
        )?;
    }
    Ok(())
}

/// Safe, non-secret check for display email strings extracted from local CLI metadata.
pub(crate) fn is_safe_email(candidate: &str) -> bool {
    let s = candidate.trim();
    if s.is_empty() || s.len() > 254 || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some((local, domain)) = s.split_once('@') else { return false };
    !local.is_empty() && !domain.is_empty() && !domain.contains('@') && domain.contains('.')
        && !domain.starts_with('.') && !domain.ends_with('.')
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CodexIdentity {
    pub account_id: Option<String>,
    pub email: Option<String>,
}

/// Decodes ONLY the non-secret identity claims (`account_id` and JWT `id_token` `email` claim)
/// from a Codex `auth.json` file. Never returns, stores, or logs any credential or token.
pub(crate) fn parse_codex_auth_identity(value: &Value) -> CodexIdentity {
    let tokens = &value["tokens"];
    let mut account_id = tokens["account_id"]
        .as_str()
        .or_else(|| value["account_id"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut email: Option<String> = None;
    if let Some(jwt) = tokens["id_token"].as_str()
        && let Some(payload_b64) = jwt.split('.').nth(1)
        && let Some(claims) = decode_jwt_payload(payload_b64)
    {
        email = claims["email"]
            .as_str()
            .map(str::trim)
            .filter(|e| is_safe_email(e))
            .map(str::to_owned);
        if account_id.is_none() {
            account_id = claims["https://api.openai.com/auth"]["chatgpt_account_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }
    CodexIdentity { account_id, email }
}

fn decode_jwt_payload(segment: &str) -> Option<Value> {
    use base64::{Engine, engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD}};
    let bytes = URL_SAFE_NO_PAD
        .decode(segment)
        .or_else(|_| URL_SAFE.decode(segment))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn file_stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 2 * 1024 * 1024 {
        return None;
    }
    let modified = meta
        .modified()
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((meta.len(), modified))
}

fn cached_codex_identity(path: &Path) -> Option<CodexIdentity> {
    use std::{collections::HashMap, path::PathBuf, sync::{LazyLock, Mutex}};
    type Cache = HashMap<PathBuf, (u64, u128, Option<CodexIdentity>)>;
    static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

    let stamp = file_stamp(path)?;
    if let Ok(cache) = CACHE.lock()
        && let Some((len, modified, identity)) = cache.get(path)
        && (*len, *modified) == stamp
    {
        return identity.clone();
    }
    let identity = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map(|val| parse_codex_auth_identity(&val))
        .filter(|id| id.account_id.is_some() || id.email.is_some());
    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(path.to_path_buf(), (stamp.0, stamp.1, identity.clone()));
    }
    identity
}

fn cached_claude_config_identity(path: &Path) -> Option<ClaudeAccount> {
    use std::{collections::HashMap, path::PathBuf, sync::{LazyLock, Mutex}};
    type Cache = HashMap<PathBuf, (u64, u128, Option<ClaudeAccount>)>;
    static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

    let stamp = file_stamp(path)?;
    if let Ok(cache) = CACHE.lock()
        && let Some((len, modified, account)) = cache.get(path)
        && (*len, *modified) == stamp
    {
        return account.clone();
    }
    let account = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map(|val| claude_account(&val))
        .filter(|acc| acc.account.is_some() || acc.email.is_some());
    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(path.to_path_buf(), (stamp.0, stamp.1, account.clone()));
    }
    account
}

/// Optional host-default CLI auth/config paths used to enrich unmanaged default readings with
/// human-readable account emails without making network calls or exposing secrets.
#[derive(Clone, Debug, Default)]
pub(crate) struct HostIdentities {
    pub codex_auth: Option<std::path::PathBuf>,
    pub claude_config: Option<std::path::PathBuf>,
}

impl HostIdentities {
    pub(crate) fn from_env() -> Self {
        let codex_auth = std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| std::path::PathBuf::from(h).join(".codex"))
            })
            .map(|dir| dir.join("auth.json"));
        let claude_config = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| crate::first_time::claude_file(&std::path::PathBuf::from(h)));
        Self { codex_auth, claude_config }
    }
}

/// Cross-core fallback readings whose reset times have all passed by more than this are dropped.
const CROSS_CORE_RESET_GRACE_MS: i64 = 24 * 3_600_000;

fn is_stale_cross_core(quota: &Quota, now_ms: i64) -> bool {
    if quota.provider == "Claude" && now_ms - quota.updated_ms > CLAUDE_STALE_MS {
        return true;
    }
    let latest_reset_ms = [&quota.primary, &quota.secondary]
        .into_iter()
        .flatten()
        .filter_map(|w| w.resets_at.and_then(|s| s.checked_mul(1_000)))
        .max();
    match latest_reset_ms {
        Some(reset_ms) => now_ms - reset_ms > CROSS_CORE_RESET_GRACE_MS,
        None => now_ms - quota.updated_ms > CLAUDE_STALE_MS,
    }
}

#[cfg(test)]
pub(crate) fn readings(db: &Connection, core: &str) -> rusqlite::Result<Vec<Quota>> {
    readings_at_with_host(db, core, crate::history::now(), &HostIdentities::default())
}

pub(crate) fn readings_for_workspace(db: &Connection, core: &str) -> rusqlite::Result<Vec<Quota>> {
    readings_at_with_host(db, core, crate::history::now(), &HostIdentities::from_env())
}

#[cfg(test)]
fn readings_at(db: &Connection, core: &str, now_ms: i64) -> rusqlite::Result<Vec<Quota>> {
    readings_at_with_host(db, core, now_ms, &HostIdentities::default())
}

fn readings_at_with_host(
    db: &Connection,
    core: &str,
    now_ms: i64,
    host: &HostIdentities,
) -> rusqlite::Result<Vec<Quota>> {
    let mut query = db.prepare("SELECT core_id, account_id, reading FROM codex_quota")?;
    let rows = query.query_map([], |row| {
        let row_core: String = row.get(0)?;
        let row_key: String = row.get(1)?;
        let json: String = row.get(2)?;
        let quota: Quota = serde_json::from_str(&json).map_err(|e| rusqlite::Error::FromSqlConversionFailure(
            2, rusqlite::types::Type::Text, Box::new(e)))?;
        Ok((row_core, row_key, quota))
    })?;
    type AccountKey = (String, Option<String>, Option<String>, Option<String>);
    type AccountEntry = (String, bool, Quota);
    let mut by_account: std::collections::HashMap<AccountKey, AccountEntry> =
        std::collections::HashMap::new();
    for row in rows {
        let (row_core, row_key, quota) = row?;
        let is_current = row_core == core;
        if !is_current && is_stale_cross_core(&quota, now_ms) {
            continue;
        }
        let dedupe_key = (
            quota.provider.clone(),
            quota.template.clone(),
            quota.account_id.clone(),
            quota.account_id.is_none().then_some(row_core),
        );
        match by_account.get_mut(&dedupe_key) {
            None => {
                by_account.insert(dedupe_key, (row_key, is_current, quota));
            }
            Some(existing) => {
                let replace = (is_current && !existing.1)
                    || (is_current == existing.1 && quota.updated_ms > existing.2.updated_ms);
                if replace {
                    *existing = (row_key, is_current, quota);
                }
            }
        }
    }
    let mut ordered: Vec<(String, Quota)> = by_account.into_values().map(|(k, _, q)| (k, q)).collect();
    let managed_accounts = crate::ai_accounts::all_accounts(db).unwrap_or_default();
    let mut managed_codex_identities: Vec<(&crate::ai_accounts::Account, CodexIdentity)> = Vec::new();
    let mut managed_claude_emails: std::collections::HashMap<&str, String> = std::collections::HashMap::new();

    if !managed_accounts.is_empty() {
        let mut by_template: std::collections::HashMap<&str, &crate::ai_accounts::Account> =
            std::collections::HashMap::new();
        let mut by_id: std::collections::HashMap<&str, &crate::ai_accounts::Account> =
            std::collections::HashMap::new();
        for account in &managed_accounts {
            by_template.insert(account.template_name.as_str(), account);
            by_id.insert(account.id.as_str(), account);
            if account.program == "codex"
                && let Some(identity) = cached_codex_identity(&account.cred_dir.join("auth.json"))
            {
                managed_codex_identities.push((account, identity));
            } else if account.program == "claude"
                && let Some(identity) = cached_claude_config_identity(&account.cred_dir.join(".claude.json"))
                && let Some(email) = identity.email
            {
                managed_claude_emails.insert(account.id.as_str(), email);
            }
        }
        let managed_codex_by_id: std::collections::HashMap<&str, &CodexIdentity> = managed_codex_identities
            .iter()
            .map(|(acc, id)| (acc.id.as_str(), id))
            .collect();

        for (_, quota) in &mut ordered {
            let matched = quota
                .template
                .as_deref()
                .and_then(|t| by_template.get(t).copied())
                .or_else(|| {
                    quota
                        .managed_account_id
                        .as_deref()
                        .and_then(|id| by_id.get(id).copied())
                })
                .or_else(|| {
                    quota
                        .template
                        .as_deref()
                        .and_then(crate::ai_accounts::managed_id)
                        .and_then(|id| by_id.get(id).copied())
                });
            if let Some(account) = matched {
                // Always reflect the authoritative label from ai_accounts (handles renames too).
                quota.account_label = Some(account.label.clone());
                if quota.managed_account_id.is_none() {
                    quota.managed_account_id = Some(account.id.clone());
                }
                if quota.account_email.is_none() {
                    if account.program == "codex"
                        && let Some(id) = managed_codex_by_id.get(account.id.as_str())
                        && let Some(email) = &id.email
                    {
                        quota.account_email = Some(email.clone());
                    } else if account.program == "claude"
                        && let Some(email) = managed_claude_emails.get(account.id.as_str())
                    {
                        quota.account_email = Some(email.clone());
                    }
                }
            }
        }

        let represented_templates: std::collections::HashSet<String> = ordered
            .iter()
            .filter_map(|(_, quota)| quota.template.clone())
            .collect();
        let represented_ids: std::collections::HashSet<String> = ordered
            .iter()
            .filter_map(|(_, quota)| {
                quota.managed_account_id.clone().or_else(|| {
                    quota
                        .template
                        .as_deref()
                        .and_then(crate::ai_accounts::managed_id)
                        .map(str::to_owned)
                })
            })
            .collect();
        for account in &managed_accounts {
            if account.sign_in_status == "signed_out"
                || represented_templates.contains(&account.template_name)
                || represented_ids.contains(&account.id)
            {
                continue;
            }
            let Some(provider) = (match account.program.as_str() {
                "antigravity" => Some("Antigravity"),
                "codex" => Some("Codex"),
                "claude" => Some("Claude"),
                _ => None,
            }) else {
                continue;
            };
            let account_email = if account.program == "codex" {
                managed_codex_by_id
                    .get(account.id.as_str())
                    .and_then(|id| id.email.clone())
            } else if account.program == "claude" {
                managed_claude_emails.get(account.id.as_str()).cloned()
            } else {
                None
            };
            ordered.push((
                format!("managed:{}:{provider}", account.template_name),
                Quota {
                    provider: provider.to_owned(),
                    template: Some(account.template_name.clone()),
                    managed_account_id: Some(account.id.clone()),
                    account_label: Some(account.label.clone()),
                    account_email,
                    ..Quota::default()
                },
            ));
        }
    }

    // Propagate account_email across sibling Antigravity quota groups of the same account.
    let mut agy_emails: std::collections::HashMap<(Option<String>, Option<String>), String> =
        std::collections::HashMap::new();
    for (_, quota) in &ordered {
        if quota.provider.starts_with("Antigravity")
            && let Some(email) = &quota.account_email
        {
            agy_emails
                .entry((quota.template.clone(), quota.managed_account_id.clone()))
                .or_insert_with(|| email.clone());
        }
    }
    for (_, quota) in &mut ordered {
        if quota.provider.starts_with("Antigravity")
            && quota.account_email.is_none()
            && let Some(email) = agy_emails.get(&(quota.template.clone(), quota.managed_account_id.clone()))
        {
            quota.account_email = Some(email.clone());
        }
    }

    // Enrich unmanaged default Codex / Claude rows from host auth metadata (non-secret email only).
    let default_codex = host.codex_auth.as_deref().and_then(cached_codex_identity);
    let default_claude = host.claude_config.as_deref().and_then(cached_claude_config_identity);
    for (_, quota) in &mut ordered {
        if quota.template.is_some() || quota.managed_account_id.is_some() {
            continue;
        }
        if quota.provider == "Codex" && quota.account_email.is_none() {
            if let Some(ref identity) = default_codex
                && let Some(ref email) = identity.email
                && (quota.account_id.is_none()
                    || identity.account_id.as_deref() == quota.account_id.as_deref())
            {
                quota.account_email = Some(email.clone());
            } else if let Some(raw_id) = quota.account_id.as_deref()
                && let Some((account, identity)) = managed_codex_identities
                    .iter()
                    .find(|(_, id)| id.account_id.as_deref() == Some(raw_id))
            {
                if let Some(ref email) = identity.email {
                    quota.account_email = Some(email.clone());
                }
                if quota.account_label.is_none() {
                    quota.account_label = Some(account.label.clone());
                }
            }
        } else if quota.provider == "Claude"
            && quota.account_email.is_none()
            && let Some(ref identity) = default_claude
            && let Some(ref email) = identity.email
            && (quota.account_id.is_none()
                || identity.account.as_deref() == quota.account_id.as_deref())
        {
            quota.account_email = Some(email.clone());
        }
    }

    ordered.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(ordered.into_iter().map(|(_, q)| q).collect())
}

/// A reading's used-up windows: when the last of them resets (ms), if any still holds. A full window without a
/// reset time, or one whose reset has passed, counts no more.
fn full_until(quota: &Quota, now_ms: i64) -> Option<i64> {
    [&quota.primary, &quota.secondary]
        .into_iter()
        .flatten()
        .filter(|window| window.used_percent >= 100)
        .filter_map(|window| window.resets_at?.checked_mul(1_000))
        .filter(|ms| *ms > now_ms)
        .chain(active_latch_until(quota, now_ms))
        .max()
}

/// Whether a bot's configured template + model pool is currently exhausted (including Antigravity model groups).
pub(crate) fn pool_exhausted_for_bot(db: &Connection, template: &str, model: &str, now_ms: i64) -> rusqlite::Result<bool> {
    let managed = crate::ai_accounts::managed_id(template).map(|_| template);
    let Some(pool) = pool_name(template, model) else {
        return Ok(false);
    };
    let all = saved_readings(db)?;
    let matching: Vec<&Quota> = all
        .iter()
        .filter(|q| q.template.as_deref() == managed && q.provider == pool)
        .filter(|q| now_ms.saturating_sub(q.updated_ms) <= CLAUDE_STALE_MS)
        .collect();
    if matching.is_empty() {
        return Ok(false);
    }
    Ok(matching.iter().all(|q| {
        active_latch_until(q, now_ms).is_some() || (!q.extra_usage && full_until(q, now_ms).is_some())
    }))
}

/// A managed Antigravity account can have room for Gemini but none for Claude/GPT, or vice versa.
pub(crate) fn group_exhausted(db: &Connection, template: &str, model: &str, now: i64) -> rusqlite::Result<bool> {
    let model = model.to_ascii_lowercase();
    let group = if model.contains("gemini") {
        "Antigravity Gemini"
    } else if model.contains("claude") || model.contains("gpt") {
        "Antigravity Claude and GPT"
    } else {
        return Ok(false);
    };
    let mut stmt = db.prepare_cached("SELECT reading FROM codex_quota")?;
    for row in stmt.query_map([], |row| row.get::<_, String>(0))? {
        if let Ok(q) = serde_json::from_str::<Quota>(&row?)
            && q.template.as_deref() == Some(template) && q.provider == group
            && !q.extra_usage && full_until(&q, now).is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A reading older than this says nothing about what a helper may start on.
const FLAT_RATE_STALE_MS: i64 = 24 * 3_600_000;
const WEEK_MINS: i64 = 7 * 24 * 60;
const FIVE_HOURS_MINS: i64 = 5 * 60;
/// The least share of a window that counts as gone, so that the first prompts of a window are not taken for its pace.
const LEAST_ELAPSED: f64 = 0.05;

/// The quota a template's model spends, named as its readings are.
pub(crate) fn pool_name(template: &str, model: &str) -> Option<&'static str> {
    let provider = crate::bots::quota_fallback::provider(template)?;
    if provider != "Antigravity" {
        return Some(provider);
    }
    let model = model.to_ascii_lowercase();
    if model.contains("gemini") {
        Some("Antigravity Gemini")
    } else if model.contains("claude") || model.contains("gpt") {
        Some("Antigravity Claude and GPT")
    } else {
        None
    }
}

/// When a reading's last used-up window resets (ms), whether or not the account could go on with credits. A full
/// window that names no reset holds as long as the reading does.
fn flat_rate_full_until(quota: &Quota, now_ms: i64) -> Option<i64> {
    [&quota.primary, &quota.secondary]
        .into_iter()
        .flatten()
        .filter(|window| window.used_percent >= 100 && window_active(window, now_ms))
        .map(|window| {
            window
                .resets_at
                .and_then(|at| at.checked_mul(1_000))
                .unwrap_or(quota.updated_ms.saturating_add(FLAT_RATE_STALE_MS))
        })
        .chain(active_latch_until(quota, now_ms))
        .max()
}

/// The readings of the last 24 hours that count for `template` (`None`: the default accounts) and `pool`.
/// Several default Claude accounts can be in use at once, so all of theirs count; otherwise only the newest does.
fn flat_rate_readings<'a>(all: &'a [Quota], template: Option<&str>, pool: &str, now_ms: i64) -> Vec<&'a Quota> {
    let mut fresh: Vec<&Quota> = all
        .iter()
        .filter(|q| q.template.as_deref() == template && q.provider == pool)
        .filter(|q| now_ms.saturating_sub(q.updated_ms) <= FLAT_RATE_STALE_MS)
        .collect();
    if pool != "Claude" {
        fresh.sort_by_key(|q| std::cmp::Reverse(q.updated_ms));
        fresh.truncate(1);
    }
    fresh
}

fn saved_readings(db: &Connection) -> rusqlite::Result<Vec<Quota>> {
    let mut query = db.prepare_cached("SELECT reading FROM codex_quota")?;
    let readings = query
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(readings.iter().filter_map(|json| serde_json::from_str(json).ok()).collect())
}

/// The name under which a pool is listed as out: its own, or `TEMPLATE POOL` for a managed account.
fn pool_scope(template: Option<&str>, pool: &str) -> String {
    template.map_or_else(|| pool.to_owned(), |template| format!("{template} {pool}"))
}

/// The pools whose flat-rate quota is used up by a reading, and until when (ms). Unlike `exhausted`, which decides
/// for bots, this ignores credits and extra usage: a helper never spends them.
pub(crate) fn flat_rate_full(db: &Connection, now_ms: i64) -> rusqlite::Result<Vec<(String, i64)>> {
    let all = saved_readings(db)?;
    let pools: std::collections::BTreeSet<(Option<&str>, &str)> =
        all.iter().map(|q| (q.template.as_deref(), q.provider.as_str())).collect();
    Ok(pools
        .into_iter()
        .filter_map(|(template, pool)| {
            let readings = flat_rate_readings(&all, template, pool, now_ms);
            // With several accounts, one that has room keeps the pool open; the first reset opens it again.
            let until = readings
                .iter()
                .map(|q| flat_rate_full_until(q, now_ms))
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .min()?;
            Some((pool_scope(template, pool), until))
        })
        .collect())
}

/// Everything a helper may not start on now: full pools (`flat_rate_full`) and providers marked out of quota.
pub(crate) fn helper_out(db: &Connection, now_ms: i64) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut out = crate::bots::quota_fallback::marked_out(db, now_ms)?;
    out.extend(flat_rate_full(db, now_ms)?);
    Ok(out)
}

/// Until when `out` (`helper_out` or `flat_rate_full`) rules out this template's model, if it does.
pub(crate) fn out_until(out: &[(String, i64)], template: &str, model: &str) -> Option<i64> {
    let managed = crate::ai_accounts::managed_id(template).map(|_| template);
    let pool = pool_name(template, model).map(|pool| pool_scope(managed, pool));
    out.iter()
        .filter(|(scope, _)| {
            crate::bots::quota_fallback::is_scope(scope, template)
                || pool.as_deref().is_some_and(|pool| scope.eq_ignore_ascii_case(pool))
        })
        .map(|(_, until)| *until)
        .max()
}

/// From which use on a pool counts as near its limit, in percent (`helpers::matrix`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NearLimits {
    pub week: i64,
    pub five_hour: i64,
    /// Weekly use from which the pace counts too.
    pub pace_from: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PoolLevel {
    Ok,
    Near,
    Out,
}

/// What the readings say about the quota one template's model spends.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PoolState {
    pub pool: Option<String>,
    pub level: PoolLevel,
    /// No reading of the last 24 hours. Such a pool counts as `Ok`.
    pub unknown: bool,
    pub week: Option<i64>,
    pub five_hour: Option<i64>,
    /// The use in percent its most burdened window ends with at the pace so far (`projected_load`).
    pub projected_pct: Option<f64>,
    /// When a pool that is out opens again (ms).
    pub resets_ms: Option<i64>,
}

/// The active five-hour and weekly windows. A program may name its only window first, so the length decides.
fn five_hour_and_week(quota: &Quota, now_ms: i64) -> (Option<&Window>, Option<&Window>) {
    let long = |window: &Window, second: bool| window.window_mins.map_or(second, |mins| mins >= 24 * 60);
    let mut found = (None, None);
    for (window, second) in [(&quota.primary, false), (&quota.secondary, true)] {
        let Some(window) = window.as_ref().filter(|window| window_active(window, now_ms)) else { continue };
        if long(window, second) { found.1 = Some(window) } else { found.0 = Some(window) }
    }
    found
}

/// Whether the use so far, continued at the same rate, reaches 100% before the window resets.
fn runs_out(window: &Window, now_ms: i64) -> bool {
    let length = window.window_mins.filter(|mins| *mins > 0).unwrap_or(WEEK_MINS).saturating_mul(60_000);
    let Some(reset) = window.resets_at.and_then(|at| at.checked_mul(1_000)) else { return false };
    let elapsed = length - (reset - now_ms);
    elapsed > 0 && i128::from(window.used_percent) * i128::from(length) >= 100 * i128::from(elapsed)
}

/// The use in percent a window ends with if it goes on at the pace so far; above 100 it runs out before it resets.
/// `length_mins` counts when the program does not say how long the window is.
fn projected_pct(window: &Window, length_mins: i64, now_ms: i64) -> f64 {
    let used = window.used_percent.max(0) as f64;
    // Without a reset nothing says how much of the window is left: it ends with at least what is used now.
    let Some(reset) = window.resets_at.and_then(|at| at.checked_mul(1_000)) else { return used };
    let length = window.window_mins.filter(|mins| *mins > 0).unwrap_or(length_mins) as f64 * 60_000.0;
    let left = reset.saturating_sub(now_ms) as f64;
    used / ((length - left) / length).clamp(LEAST_ELAPSED, 1.0)
}

/// How burdened a reading's account is at the end of its quota periods, to a tenth of a percent: the highest
/// projection of its windows, so that a strained week counts although the five hours are fresh, and the reverse. A
/// window that has reset since the reading counts as unused. `None`: the reading names no window.
fn projected_load(quota: &Quota, now_ms: i64) -> Option<f64> {
    [(&quota.primary, FIVE_HOURS_MINS), (&quota.secondary, WEEK_MINS)]
        .into_iter()
        .filter_map(|(window, length_mins)| {
            let window = window.as_ref()?;
            Some(if window_active(window, now_ms) { projected_pct(window, length_mins, now_ms) } else { 0.0 })
        })
        .reduce(f64::max)
        .map(|pct| (pct * 10.0).round() / 10.0)
}

pub(crate) fn pool_state(
    db: &Connection, template: &str, model: &str, near: NearLimits, now_ms: i64,
) -> rusqlite::Result<PoolState> {
    let managed = crate::ai_accounts::managed_id(template).map(|_| template);
    let pool = pool_name(template, model);
    let all = saved_readings(db)?;
    let readings = pool.map(|pool| flat_rate_readings(&all, managed, pool, now_ms)).unwrap_or_default();
    // The account with the most room decides, as in `flat_rate_full`.
    let best = readings
        .into_iter()
        .map(|quota| {
            let (five_hour, week) = five_hour_and_week(quota, now_ms);
            let is_near = week.is_some_and(|w| {
                w.used_percent >= near.week || (w.used_percent >= near.pace_from && runs_out(w, now_ms))
            }) || five_hour.is_some_and(|w| w.used_percent >= near.five_hour);
            let full = flat_rate_full_until(quota, now_ms).is_some();
            let level = if full { PoolLevel::Out } else if is_near { PoolLevel::Near } else { PoolLevel::Ok };
            let used = (level, week.map(|w| w.used_percent), five_hour.map(|w| w.used_percent));
            (used, projected_load(quota, now_ms))
        })
        .min_by_key(|(used, _)| *used);
    let resets_ms = out_until(&helper_out(db, now_ms)?, template, model);
    let ((level, week, five_hour), projected_pct) = best.unwrap_or(((PoolLevel::Ok, None, None), None));
    Ok(PoolState {
        pool: pool.map(|pool| pool_scope(managed, pool)),
        level: if resets_ms.is_some() { PoolLevel::Out } else { level },
        unknown: best.is_none(),
        week,
        five_hour,
        projected_pct,
        resets_ms,
    })
}

/// Weekly Antigravity Claude usage threshold at which `--review` helpers avoid burning AG Claude quota.
pub(crate) const AG_CLAUDE_WEEKLY_GUARD_PERCENT: i64 = 80;
/// Five-hour Antigravity Claude usage threshold at which `--review` helpers avoid burning AG Claude quota.
pub(crate) const AG_CLAUDE_5H_GUARD_PERCENT: i64 = 90;

/// Whether a window reading is still active at `now_ms` (either no reset time was reported or reset is in the future).
fn window_active(window: &Window, now_ms: i64) -> bool {
    window
        .resets_at
        .is_none_or(|at| at.saturating_mul(1_000) > now_ms)
}

/// Whether cached Antigravity Claude quota usage is tight (`weekly >= 80%` or `5h >= 90%`), so `--review`
/// helpers should fall back to non-Claude models instead of burning the last of the weekly Claude budget.
pub(crate) fn antigravity_claude_tight(db: &Connection, now_ms: i64) -> rusqlite::Result<bool> {
    let mut query = db.prepare("SELECT reading FROM codex_quota")?;
    let readings = query
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for json in &readings {
        let Ok(quota) = serde_json::from_str::<Quota>(json) else { continue };
        let lower = quota.provider.to_ascii_lowercase();
        if quota.template.is_some() || !lower.starts_with("antigravity ") || !lower.contains("claude") {
            continue;
        }
        let weekly_tight = quota.secondary.as_ref().is_some_and(|w| {
            window_active(w, now_ms) && w.used_percent >= AG_CLAUDE_WEEKLY_GUARD_PERCENT
        });
        let primary_tight = quota.primary.as_ref().is_some_and(|w| {
            window_active(w, now_ms) && w.used_percent >= AG_CLAUDE_5H_GUARD_PERCENT
        });
        if weekly_tight || primary_tight {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A Claude reading older than this is an account no agent uses any more: it neither keeps Claude working nor
/// marks it out.
const CLAUDE_STALE_MS: i64 = 7 * 24 * 3_600_000;

/// The providers out by their saved readings, and until when (ms). A full Codex reading counts if that
/// account cannot spend credits. Claude counts only when every Claude account read on this server is full
/// and none buys extra usage: one
/// account used up leaves the others' bots and helpers on Claude, and its window then resets first.
/// Other names ("Antigravity Gemini") are listed as they are and match no program.
pub(crate) fn exhausted(db: &Connection, now_ms: i64) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut query = db.prepare("SELECT reading FROM codex_quota")?;
    let readings = query
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let readings: Vec<Quota> = readings.iter().filter_map(|json| serde_json::from_str(json).ok()).collect();
    let mut out = Vec::new();
    let mut claude: Option<Option<i64>> = None;
    for quota in &readings {
        let until = if let Some(latch_until) = active_latch_until(quota, now_ms) {
            Some(full_until(quota, now_ms).map_or(latch_until, |u| u.max(latch_until)))
        } else if quota.extra_usage {
            None
        } else {
            full_until(quota, now_ms)
        };
        if quota.provider == "Claude" {
            if now_ms - quota.updated_ms > CLAUDE_STALE_MS {
                continue;
            }
            if let Some(template) = &quota.template {
                if let Some(until) = until { out.push((template.clone(), until)); }
                continue;
            }
            let both = claude.unwrap_or(Some(i64::MAX));
            claude = Some(match (both, until) {
                (Some(earliest), Some(until)) => Some(earliest.min(until)),
                _ => None,
            });
        } else if quota.provider.starts_with("Antigravity ") && quota.template.is_some() {
            // Exhausting one model group does not exhaust the account.
            continue;
        } else if let Some(until) = until {
            out.push((quota.template.clone().unwrap_or_else(|| quota.provider.clone()), until));
        }
    }
    if let Some(Some(until)) = claude {
        out.push(("Claude".to_owned(), until));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_exhaustion_latch_overrides_lagging_probe_and_clears_after_reset() {
        let (_scratch, history) = crate::bots::testing::journal(&[]);
        let db = history.db().unwrap();
        let now_ms: i64 = 1_798_774_963_613; // 2027-01-01 04:42:43 CET
        let resets_at: i64 = 1_799_010_000; // 2027-01-03 22:00:00 CET
        let account_uuid = "7699d417-7bbb-460e-a42f-bd23a1a421f6";
        let who = ClaudeAccount {
            account: Some(account_uuid.into()),
            email: Some("owner@example.com".into()),
            plan: Some("Max".into()),
            extra_usage: false,
        };
        // Seed lagging 97% weekly reading (matching live RSI #348 incident).
        let seed = merge_claude(
            None,
            &who,
            &json!({"seven_day": {"used_percentage": 97.0, "resets_at": resets_at}}),
            now_ms - 10_000,
        )
        .unwrap();
        db.execute(
            "INSERT INTO codex_quota(core_id,account_id,reading) VALUES('core',?1,?2)",
            params![format!("Claude:{account_uuid}"), serde_json::to_string(&seed).unwrap()],
        )
        .unwrap();

        let near = NearLimits { week: 80, five_hour: 90, pace_from: 50 };
        assert_eq!(pool_state(&db, "swarmhub-claude", "opus", near, now_ms).unwrap().level, PoolLevel::Near);

        // Latch Claude exhausted (e.g., on Claude Code quota-limit TUI prompt).
        let until_ms = latch_claude_exhausted_db(&db, "core", None, Some(resets_at), now_ms).unwrap();
        assert_eq!(until_ms, resets_at * 1_000);
        let state = pool_state(&db, "swarmhub-claude", "opus", near, now_ms).unwrap();
        assert_eq!(state.level, PoolLevel::Out);
        assert_eq!(state.week, Some(100));
        assert_eq!(state.resets_ms, Some(resets_at * 1_000));
        assert!(out_until(&helper_out(&db, now_ms).unwrap(), "swarmhub-claude", "opus").is_some());
        assert!(exhausted(&db, now_ms).unwrap().iter().any(|(p, _)| p == "Claude"));

        // Subsequent lagging upstream probe at 97% for the SAME resets_at window MUST NOT clear the latch!
        let latched: Quota = serde_json::from_str(
            &db.query_row("SELECT reading FROM codex_quota WHERE account_id=?1", [format!("Claude:{account_uuid}")], |r| r.get::<_, String>(0)).unwrap()
        ).unwrap();
        let after_lagging = merge_claude(
            Some(&latched),
            &who,
            &json!({"seven_day": {"used_percentage": 97.0, "resets_at": resets_at}}),
            now_ms + 120_000,
        )
        .unwrap();
        assert_eq!(after_lagging.secondary.as_ref().unwrap().used_percent, 100);
        assert!(after_lagging.exhausted_latch.is_some());
        db.execute(
            "UPDATE codex_quota SET reading=?1 WHERE account_id=?2",
            params![serde_json::to_string(&after_lagging).unwrap(), format!("Claude:{account_uuid}")],
        )
        .unwrap();
        assert_eq!(pool_state(&db, "swarmhub-claude", "opus", near, now_ms + 120_000).unwrap().level, PoolLevel::Out);

        // Once now >= resets_at, the latch expires cleanly even before a new probe, and the next probe clears it.
        let after_reset_ms = resets_at * 1_000;
        assert_eq!(pool_state(&db, "swarmhub-claude", "opus", near, after_reset_ms).unwrap().level, PoolLevel::Ok);
        assert!(out_until(&helper_out(&db, after_reset_ms).unwrap(), "swarmhub-claude", "opus").is_none());
        let fresh_probe = merge_claude(
            Some(&after_lagging),
            &who,
            &json!({"seven_day": {"used_percentage": 4.0, "resets_at": resets_at + 7 * 86_400}}),
            after_reset_ms + 1_000,
        )
        .unwrap();
        assert_eq!(fresh_probe.secondary.as_ref().unwrap().used_percent, 4);
        assert!(fresh_probe.exhausted_latch.is_none());

        // Also: if upstream reports a strictly newer reset window before resets_at, the latch clears cleanly.
        let early_new_window = merge_claude(
            Some(&after_lagging),
            &who,
            &json!({"seven_day": {"used_percentage": 3.0, "resets_at": resets_at + 7 * 86_400}}),
            now_ms + 300_000,
        )
        .unwrap();
        assert_eq!(early_new_window.secondary.as_ref().unwrap().used_percent, 3);
        assert!(early_new_window.exhausted_latch.is_none());
    }

    #[test]
    fn a_window_is_projected_to_the_use_it_ends_with() {
        const HOUR: i64 = 3_600_000;
        let now = 1_800_000_000_000;
        let window = |used_percent: i64, mins: Option<i64>, left_hours: i64| Window {
            used_percent, window_mins: mins, resets_at: Some((now + left_hours * HOUR) / 1_000),
        };
        for (used, left_hours, projected) in [
            (40, 1, 50.0), (40, 4, 200.0), (0, 4, 0.0), (0, 5, 0.0), (90, 0, 90.0),
            // The start of a window counts as a twentieth of it, and so does a reset further away than the window is long.
            (2, 5, 40.0), (2, 9, 40.0),
        ] {
            let found = projected_pct(&window(used, Some(300), left_hours), WEEK_MINS, now);
            assert!((found - projected).abs() < 1e-9, "{used}% with {left_hours} hours left: {found}");
        }
        assert_eq!(projected_pct(&window(40, None, 1), FIVE_HOURS_MINS, now), projected_pct(&window(40, Some(300), 1), WEEK_MINS, now));
        assert_eq!(projected_pct(&Window { used_percent: 30, window_mins: Some(300), resets_at: None }, 300, now), 30.0);

        let load = |primary, secondary| projected_load(&Quota { primary, secondary, ..Quota::default() }, now);
        let week = |used, left_hours| Some(window(used, Some(WEEK_MINS), left_hours));
        assert_eq!(load(Some(window(10, Some(300), 4)), week(85, 144)), Some(595.0), "the week");
        assert_eq!(load(Some(window(80, Some(300), 4)), week(30, 72)), Some(400.0), "the five hours");
        assert_eq!(load(Some(window(100, Some(300), -1)), week(30, 72)), Some(52.5), "the five hours have reset");
        assert_eq!(load(Some(window(100, Some(300), -1)), None), Some(0.0));
        assert_eq!(load(None, None), None);
    }

    #[test]
    fn managed_codex_readings_keep_template_metadata_and_scope() {
        let (_scratch, history) = crate::bots::testing::journal(&[]);
        let work = "swarmhub-codex-aabbcc112233";
        let other = "swarmhub-codex-112233aabbcc";
        let now = crate::history::now();
        let reading = |used| json!({"accountId":"same-provider-id","rateLimits":{"primary":{
            "usedPercent":used,"resetsAt":now / 1000 + 300
        }}});
        save_codex_for_template(history.file(), "core", &reading(100), Some(work)).unwrap();
        save_codex_for_template(history.file(), "core", &reading(2), Some(other)).unwrap();
        save_codex_for_core(history.file(), "core", &reading(5)).unwrap();
        let db = crate::history::connection(history.file()).unwrap();
        let all = readings(&db, "core").unwrap();
        assert_eq!(all.len(), 3);
        let work_reading = all.iter().find(|quota| quota.template.as_deref() == Some(work)).unwrap();
        assert_eq!(work_reading.managed_account_id.as_deref(), Some("aabbcc112233"));
        assert_eq!(exhausted(&db, now).unwrap().into_iter().map(|(scope, _)| scope).collect::<Vec<_>>(), [work]);
    }

    #[test]
    fn a_sparse_codex_update_keeps_what_it_leaves_out() {
        let full = json!({"limitId":"codex","planType":"pro",
            "primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1_796_060_000},
            "secondary":{"usedPercent":58,"windowDurationMins":10080,"resetsAt":1_796_400_000}});
        let first = merge_codex(None, Some("A"), None, &full, 1).unwrap();
        assert_eq!((first.plan.as_deref(), first.secondary.as_ref().unwrap().used_percent), (Some("pro"), 58));
        let sparse = json!({"primary":{"usedPercent":14},"planType":null});
        let next = merge_codex(Some(&first), Some("A"), None, &sparse, 2).unwrap();
        assert_eq!((next.secondary.as_ref().unwrap().used_percent, next.plan.as_deref(), next.updated_ms), (58, Some("pro"), 2));
        assert_eq!(next.primary.clone().unwrap(), Window { used_percent: 14, window_mins: Some(300), resets_at: Some(1_796_060_000) });
        assert!(merge_codex(Some(&next), Some("A"), None, &json!({"limitId":"gpt-5.5-codex","primary":{"usedPercent":90}}), 3).is_none());
        assert!(merge_codex(Some(&next), Some("A"), None, &json!({"credits":null}), 3).is_none(), "nothing new");
        assert_eq!(merge_codex(None, Some("A"), None, &json!({"secondary":{"usedPercent":140}}), 4).unwrap().secondary.unwrap().used_percent, 100);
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
    fn codex_credits_keep_a_full_account_available_until_used_or_spend_controlled() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let save = |limits: Value| {
            save_codex(history.file(), &launch, &json!({"accountId":"A","rateLimits":limits})).unwrap();
        };
        let db = history.db().unwrap();
        let out = || exhausted(&db, 1_000_000).unwrap();
        save(json!({
            "primary":{"usedPercent":100,"resetsAt":2_000},
            "credits":{"hasCredits":true,"unlimited":false,"balance":"12.50"}
        }));
        assert!(out().is_empty());
        assert_eq!(readings(&db, "core").unwrap()[0].primary.as_ref().unwrap().used_percent, 100);
        save(json!({"primary":{"usedPercent":100},"credits":null}));
        assert!(out().is_empty(), "a sparse update keeps the credit state");
        save(json!({"credits":{"hasCredits":false,"unlimited":false,"balance":"0"}}));
        assert_eq!(out(), [("Codex".to_owned(), 2_000_000)]);
        save(json!({"credits":{"hasCredits":false,"unlimited":true}}));
        assert!(out().is_empty());
        save(json!({"credits":{"hasCredits":true,"unlimited":true,"spendControlReached":true}}));
        assert_eq!(out(), [("Codex".to_owned(), 2_000_000)]);
    }

    #[test]
    fn codex_balance_only_update_preserves_credit_availability() {
        let current = merge_codex(None, Some("A"), None, &json!({"credits":{"hasCredits":true}}), 1).unwrap();
        let balance_only = json!({"credits":{"balance":"10.00"}});
        let updated = merge_codex(Some(&current), Some("A"), None, &balance_only, 2).unwrap();
        assert!(updated.extra_usage);
        assert_eq!(updated.updated_ms, 2);

        for stop in [
            json!({"credits":{"hasCredits":false}}),
            json!({"credits":{"balance":"10.00","spendControlReached":true}}),
            json!({"credits":{"balance":"10.00"},"spendControlReached":true}),
        ] {
            let stopped = merge_codex(Some(&updated), Some("A"), None, &stop, 3).unwrap();
            assert!(!stopped.extra_usage);
            assert!(!merge_codex(Some(&stopped), Some("A"), None, &balance_only, 4).unwrap().extra_usage);
        }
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
        // On another core, expired readings A (resetsAt=111) and B (resetsAt=222) are dropped,
        // while the fresh undated anonymous reading still falls back across cores.
        let other = readings(&db, "other-core").unwrap();
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].account_id, None);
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

    fn who(account: &str, extra_usage: bool) -> ClaudeAccount {
        ClaudeAccount { account: Some(account.into()), email: None, plan: Some("Ultra".into()), extra_usage }
    }

    #[test]
    fn claude_status_line_limits_are_saved_per_account_and_a_reset_window_is_dropped() {
        let status: Value = serde_json::from_str(CLAUDE_STATUS).unwrap();
        let u1 = who("U1", false);
        let first = merge_claude(None, &u1, &status["rate_limits"], 1_000).unwrap();
        assert_eq!((first.provider.as_str(), first.account_id.as_deref(), first.plan.as_deref(), &first.primary), ("Claude", Some("U1"), Some("Ultra"), &None));
        assert_eq!(first.secondary, Some(Window { used_percent: 48, window_mins: Some(WEEK), resets_at: Some(1_796_590_800) }));
        assert!(merge_claude(Some(&first), &u1, &status["rate_limits"], 30_000).is_none(), "unchanged and recent");
        assert_eq!(merge_claude(Some(&first), &u1, &status["rate_limits"], 61_001).unwrap().updated_ms, 61_001);

        let both = json!({"five_hour":{"used_percentage":23.5,"resets_at":1_738_425_600},"seven_day":{"used_percentage":99.5,"resets_at":1_738_857_600}});
        let next = merge_claude(Some(&first), &ClaudeAccount { plan: None, ..u1.clone() }, &both, 2_000).unwrap();
        assert_eq!((next.primary.as_ref().unwrap().used_percent, next.secondary.as_ref().unwrap().used_percent, next.plan.as_deref()), (23, 99, Some("Ultra")), "floored, so 99.5 % is not full");
        // The five-hour window is left out after its reset; before it, the earlier value stands.
        let weekly = json!({"seven_day":{"used_percentage":42,"resets_at":1_738_857_600}});
        assert_eq!(merge_claude(Some(&next), &u1, &weekly, 1_738_425_599_000).unwrap().primary.unwrap().used_percent, 23);
        assert!(merge_claude(Some(&next), &u1, &weekly, 1_738_425_600_000).unwrap().primary.is_none());
        // Another account starts afresh; an API-key session (no rate_limits) and a gateway's spend limit save nothing.
        assert!(merge_claude(Some(&next), &who("U2", true), &weekly, 3_000).unwrap().primary.is_none());
        assert!(merge_claude(Some(&next), &who("U2", true), &weekly, 3_000).unwrap().extra_usage);
        assert!(merge_claude(None, &ClaudeAccount::default(), &json!({"spend_limit":{"used_percentage":63}}), 1).is_none());
        assert_eq!(claude_summary(&json!({"rate_limits":both})).as_deref(), Some("Claude usage: 5-hour 23% · weekly 99%"));
        assert_eq!(claude_summary(&json!({})), None);
    }

    #[test]
    fn a_claude_rate_limit_event_fills_the_windows_it_names_and_keeps_the_rest() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let (soon, later) = (4_000_000_000_i64, 4_000_500_000_i64);
        let save = |info: Value| {
            save_claude_event(history.file(), &launch, &info, &who("U1", false)).unwrap();
            let saved = readings(&history.db().unwrap(), "core").unwrap();
            assert!(saved.len() <= 1);
            saved.into_iter().next()
        };
        let window = |used_percent, mins, at| Some(Window { used_percent, window_mins: Some(mins), resets_at: Some(at) });
        // Nothing that can be named: no windows, an unknown one, or no number.
        for nothing in [
            Value::Null,
            json!({"status":"allowed","resetsAt":soon,"rateLimitType":"five_hour","isUsingOverage":false}),
            json!({"rateLimitType":"overage","utilization":0.5,"unifiedWindows":{"seven_day_new":{"utilization":0.5}}}),
            json!({"unifiedWindows":{"five_hour":{"utilization":null},"seven_day":{"utilization":-1.0}}}),
        ] {
            assert_eq!(save(nothing), None);
        }
        // Fractions become whole percents. The reset beside the windows is that of the named one.
        let first = save(json!({"status":"allowed","resetsAt":later,"rateLimitType":"seven_day","isUsingOverage":false,
            "unifiedWindows":{"five_hour":{"utilization":0.995,"resetsAt":soon},"seven_day":{"utilization":0.29}}})).unwrap();
        assert_eq!((first.provider.as_str(), first.account_id.as_deref()), ("Claude", Some("U1")));
        assert_eq!((first.primary, first.secondary), (window(99, FIVE_HOURS, soon), window(29, WEEK, later)));
        // A sparse event changes one window and takes neither its reset nor the other window away.
        let next = save(json!({"rateLimitType":"five_hour","resetsAt":soon,"unifiedWindows":{"seven_day":{"utilization":0.31}}})).unwrap();
        assert_eq!((next.primary, next.secondary), (window(99, FIVE_HOURS, soon), window(31, WEEK, later)));
        // Past the limit is full. Without `unifiedWindows` the fields of the event are about the window it names.
        let full = save(json!({"status":"rejected","rateLimitType":"five_hour","utilization":1.2,"resetsAt":soon})).unwrap();
        assert_eq!((full.primary, full.secondary), (window(100, FIVE_HOURS, soon), window(31, WEEK, later)));
    }

    #[test]
    fn claude_limits_reach_the_feed_beside_codex_without_reading_credentials() {
        let (dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let config = dir.path().join(".claude.json");
        let cache = dir.path().join("claude-account.json");
        std::fs::write(&config, r#"{"projects":{"/secret/repo":{}},"oauthAccount":{"accountUuid":"7699d417","planDisplayName":"Ultra","hasExtraUsageEnabled":false,"emailAddress":"someone@example.com"}}"#).unwrap();
        let account = cached_claude_account(&cache, &config);
        assert_eq!(account, ClaudeAccount { email: Some("someone@example.com".into()), ..who("7699d417", false) });
        assert!(!std::fs::read_to_string(&cache).unwrap().contains("/secret/repo"), "the cache keeps only safe account metadata");
        // Same path, size and time: the cache answers, not the file.
        std::fs::write(&cache, std::fs::read_to_string(&cache).unwrap().replace("7699d417", "cached00")).unwrap();
        assert_eq!(cached_claude_account(&cache, &config).account.as_deref(), Some("cached00"));
        std::fs::write(&config, r#"{"oauthAccount":{"accountUuid":"8800aa11","hasExtraUsageEnabled":true}}"#).unwrap();
        assert_eq!(cached_claude_account(&cache, &config), ClaudeAccount { account: Some("8800aa11".into()), email: None, plan: None, extra_usage: true });
        assert_eq!(cached_claude_account(&cache, &dir.path().join("missing")), ClaudeAccount::default());

        let status: Value = serde_json::from_str(CLAUDE_STATUS).unwrap();
        save_claude(history.file(), &launch, &status, &account).unwrap();
        save_claude(history.file(), &launch, &json!({"model":{}}), &account).unwrap();
        save_codex(history.file(), &launch, &json!({"accountId":"A","rateLimits":{"primary":{"usedPercent":3}}})).unwrap();
        let db = history.db().unwrap();
        let saved = readings(&db, "core").unwrap();
        let [codex, claude] = saved.as_slice() else { panic!("expected Codex and Claude, got {saved:?}") };
        assert_eq!((codex.provider.as_str(), claude.provider.as_str()), ("Codex", "Claude"));
        assert_eq!((claude.account_id.as_deref(), claude.account_email.as_deref(), claude.plan.as_deref()), (Some("7699d417"), Some("someone@example.com"), Some("Ultra")));
        assert_eq!(claude.secondary.as_ref().unwrap().used_percent, 48);
        assert_eq!(claude_account(&json!({})), ClaudeAccount::default());
    }

    #[test]
    fn concurrent_sparse_quota_saves_merge_after_writer_admission() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let path = history.file();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for field in ["primary", "secondary"] {
                let (launch, barrier) = (&launch, &barrier);
                scope.spawn(move || {
                    let mut db = crate::history::queued_writer(path).unwrap();
                    let snapshot = json!({(field): {"usedPercent": 33}});
                    let first = std::cell::Cell::new(true);
                    upsert_on(&mut db, launch, "account", |current| {
                        if first.replace(false) {
                            // Both writers observed the same empty row.
                            assert!(current.is_none());
                            barrier.wait();
                        }
                        merge_codex(current, Some("account"), None, &snapshot, 1)
                    }).unwrap();
                });
            }
        });
        let saved = readings(&history.db().unwrap(), "core").unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].primary.as_ref().unwrap().used_percent, 33);
        assert_eq!(saved[0].secondary.as_ref().unwrap().used_percent, 33);
    }

    #[test]
    fn an_unchanged_status_line_reading_takes_no_write_lock() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let status: Value = serde_json::from_str(CLAUDE_STATUS).unwrap();
        let u1 = who("U1", false);
        save_claude(history.file(), &launch, &status, &u1).unwrap();
        // Another process holds the journal's write lock.
        let mut writer = crate::history::connection(history.file()).unwrap();
        let held = writer.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        let started = std::time::Instant::now();
        save_claude(history.file(), &launch, &status, &u1).unwrap();
        let changed = json!({"rate_limits":{"seven_day":{"used_percentage":49,"resets_at":1796590800}}});
        assert!(save_claude(history.file(), &launch, &changed, &u1).is_err(), "a change waits only briefly, then is skipped");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        held.rollback().unwrap();
        save_claude(history.file(), &launch, &changed, &u1).unwrap();
        assert_eq!(readings(&history.db().unwrap(), "core").unwrap()[0].secondary.as_ref().unwrap().used_percent, 49);
    }

    #[test]
    fn managed_claude_still_requires_an_explicit_quota_error() {
        use crate::bots::quota_fallback::{is_out, status_event};
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let db = history.db().unwrap();
        let template = "swarmhub-claude-123456abcdef";
        db.execute("UPDATE journal SET launch_template=? WHERE launch_key=?", params![template, launch]).unwrap();
        let full = json!({"rate_limits":{"seven_day":{"used_percentage":100,"resets_at":4_000_000_000_i64}}});
        save_claude(history.file(), &launch, &full, &who("A", false)).unwrap();
        let now = crate::history::now();
        assert!(is_out(&exhausted(&db, now).unwrap(), template));
        assert_eq!(status_event(&db, template, "stream disconnected", now), None);
        assert_eq!(status_event(&db, template, "Claude usage limit reached", now).unwrap().provider, template);
        save_claude(history.file(), &launch, &full, &who("A", true)).unwrap();
        assert!(!is_out(&exhausted(&db, now).unwrap(), template));
    }

    #[test]
    fn claude_is_out_only_when_every_account_is_full_and_none_buys_extra_usage() {
        use crate::bots::quota_fallback::{is_out, out_of_quota, status_event};
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let full = |percent: i64| json!({"rate_limits":{"seven_day":{"used_percentage":percent,"resets_at":4_000_000_000_i64}}});
        let now = 1_000;
        save_claude(history.file(), &launch, &full(100), &who("A", false)).unwrap();
        save_claude(history.file(), &launch, &full(40), &who("B", false)).unwrap();
        let db = history.db().unwrap();
        let out = out_of_quota(&db, now).unwrap();
        // Account A is used up; B's bots and helpers stay on Claude, and A's reading alone is no quota error.
        assert!(!is_out(&out, "swarmhub-claude"), "{out:?}");
        assert_eq!(status_event(&db, "swarmhub-claude", "Error: stream disconnected", now), None);
        save_claude(history.file(), &launch, &full(100), &who("B", false)).unwrap();
        let out = out_of_quota(&db, now).unwrap();
        assert!(is_out(&out, "swarmhub-claude") && !is_out(&out, "swarmhub-codex"));
        assert_eq!(status_event(&db, "swarmhub-claude", "Error: stream disconnected", now), None, "still needs Claude's own error");
        // An account not read for over a week does not keep Claude working; one read lately does.
        let mut db_rw = crate::history::connection(history.file()).unwrap();
        let mut stale = merge_claude(None, &who("B", false), &full(40)["rate_limits"], now - CLAUDE_STALE_MS - 1).unwrap();
        upsert_on(&mut db_rw, &launch, &key("Claude", Some("B")), |_| Some(stale.clone())).unwrap();
        assert!(is_out(&out_of_quota(&db, now).unwrap(), "swarmhub-claude"), "stale non-full B, current full A");
        stale.updated_ms = now - 1;
        upsert_on(&mut db_rw, &launch, &key("Claude", Some("B")), |_| Some(stale.clone())).unwrap();
        assert!(!is_out(&out_of_quota(&db, now).unwrap(), "swarmhub-claude"), "fresh non-full B");
        // Extra usage keeps a full account working.
        save_claude(history.file(), &launch, &full(100), &who("B", true)).unwrap();
        assert!(!is_out(&out_of_quota(&db, now).unwrap(), "swarmhub-claude"));
        // Codex is unchanged: one full account still marks it out.
        save_codex(history.file(), &launch, &json!({"accountId":"X","rateLimits":{"primary":{"usedPercent":100,"resetsAt":4_000_000_000_i64}}})).unwrap();
        save_codex(history.file(), &launch, &json!({"accountId":"Y","rateLimits":{"primary":{"usedPercent":1}}})).unwrap();
        assert!(is_out(&out_of_quota(&db, now).unwrap(), "swarmhub-codex"));
    }

    #[test]
    fn an_antigravity_usage_claim_is_held_by_one_and_dated_for_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("antigravity-usage.claim");
        let first = claim_antigravity(&file, 1_000, 60_000).expect("first claim");
        assert!(claim_antigravity(&file, 900_000, 60_000).is_none(), "held by a running attempt");
        drop(first);
        assert!(claim_antigravity(&file, 30_000, 60_000).is_none(), "an attempt a moment ago, failed or not");
        assert!(claim_antigravity(&file, 61_000, 60_000).is_some());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "61000");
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
    fn managed_hooks_keep_each_group_and_claude_window_separate() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let db = history.db().unwrap();
        let usage: Value = serde_json::from_str(AGY_USAGE).unwrap();
        for id in ["123456abcdef", "abcdef123456"] {
            for program in ["claude", "antigravity"] {
                let template = format!("swarmhub-{program}-{id}");
                db.execute("UPDATE journal SET launch_template=? WHERE launch_key=?", params![template, launch]).unwrap();
                if program == "claude" {
                    save_claude(history.file(), &launch, &json!({"rate_limits":{"five_hour":{"used_percentage":35}}}), &who("same", false)).unwrap();
                } else {
                    save_antigravity(history.file(), &launch, &usage).unwrap();
                }
            }
        }
        let rows = readings(&db, "core").unwrap();
        assert_eq!(rows.len(), 6);
        for id in ["123456abcdef", "abcdef123456"] {
            assert_eq!(rows.iter().filter(|q| q.managed_account_id.as_deref() == Some(id)).count(), 3);
        }
    }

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
        save_antigravity(history.file(), &launch, &usage).unwrap();
        save_antigravity(history.file(), &launch, &usage).unwrap();
        let db = history.db().unwrap();
        assert_eq!(readings(&db, "core").unwrap().len(), 2);
        // A used-up group is not the whole program: the quota fallback's "Antigravity" stays available.
        save_antigravity(history.file(), &launch, &empty).unwrap();
        let out: Vec<String> = exhausted(&db, 0).unwrap().into_iter().map(|(name, _)| name).collect();
        assert_eq!(out, ["Antigravity Gemini"]);
    }

    #[test]
    fn cross_core_fallback_surfaces_fresh_reading_prefers_current_core_and_dedupes() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let mut db_rw = crate::history::connection(history.file()).unwrap();
        let now_ms = 1_800_000_000_000_i64;
        let future_reset_s = (now_ms / 1_000) + 3_600;
        let old_older = Quota {
            provider: "Codex".into(),
            account_id: Some("acct-1".into()),
            template: None,
            managed_account_id: None,
            account_label: None,
            account_email: None,
            plan: Some("plus".into()),
            primary: Some(Window { used_percent: 20, window_mins: Some(FIVE_HOURS), resets_at: Some(future_reset_s) }),
            secondary: None,
            extra_usage: false,
            updated_ms: now_ms - 600_000,
            exhausted_latch: None,
        };
        let old_newer = Quota {
            provider: "Codex".into(),
            account_id: Some("acct-1".into()),
            template: None,
            managed_account_id: None,
            account_label: None,
            account_email: None,
            plan: Some("pro".into()),
            primary: Some(Window { used_percent: 35, window_mins: Some(FIVE_HOURS), resets_at: Some(future_reset_s) }),
            secondary: Some(Window { used_percent: 50, window_mins: Some(WEEK), resets_at: Some(future_reset_s + 86_400) }),
            extra_usage: false,
            updated_ms: now_ms - 60_000,
            exhausted_latch: None,
        };
        upsert_for_core(&mut db_rw, "core-1", "acct-1", |_| Some(old_older.clone())).unwrap();
        upsert_for_core(&mut db_rw, "core-2", "acct-1", |_| Some(old_newer.clone())).unwrap();

        let db = history.db().unwrap();
        // New core has no row yet: surfaces the most recent non-stale Codex reading from core-2, deduped.
        let fallback = readings_at(&db, "core-3", now_ms).unwrap();
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].plan.as_deref(), Some("pro"));
        assert_eq!(fallback[0].primary.as_ref().unwrap().used_percent, 35);

        // Once core-3 writes its own row (even with an older or newer timestamp), core-3 wins with no duplicates.
        let current = Quota {
            provider: "Codex".into(),
            account_id: Some("acct-1".into()),
            template: None,
            managed_account_id: None,
            account_label: None,
            account_email: None,
            plan: Some("pro".into()),
            primary: Some(Window { used_percent: 42, window_mins: Some(FIVE_HOURS), resets_at: Some(future_reset_s) }),
            secondary: None,
            extra_usage: false,
            updated_ms: now_ms - 120_000,
            exhausted_latch: None,
        };
        upsert_for_core(&mut db_rw, "core-3", "acct-1", |_| Some(current.clone())).unwrap();
        let after = readings_at(&db, "core-3", now_ms).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].primary.as_ref().unwrap().used_percent, 42);
    }

    #[test]
    fn cross_core_fallback_skips_expired_and_stale_readings() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let mut db_rw = crate::history::connection(history.file()).unwrap();
        let now_ms = 1_800_000_000_000_i64;
        let now_s = now_ms / 1_000;

        // Expired > 24h ago: skipped on new core.
        let expired_codex = Quota {
            provider: "Codex".into(),
            account_id: Some("expired".into()),
            template: None,
            managed_account_id: None,
            account_label: None,
            account_email: None,
            plan: Some("pro".into()),
            primary: Some(Window { used_percent: 80, window_mins: Some(FIVE_HOURS), resets_at: Some(now_s - 24 * 3_600 - 60) }),
            secondary: None,
            extra_usage: false,
            updated_ms: now_ms - 10_000,
            exhausted_latch: None,
        };
        // Expired < 24h ago (within grace): kept on new core.
        let recent_codex = Quota {
            provider: "Codex".into(),
            account_id: Some("recent".into()),
            template: None,
            managed_account_id: None,
            account_label: None,
            account_email: None,
            plan: Some("pro".into()),
            primary: Some(Window { used_percent: 15, window_mins: Some(FIVE_HOURS), resets_at: Some(now_s - 3_600) }),
            secondary: None,
            extra_usage: false,
            updated_ms: now_ms - 10_000,
            exhausted_latch: None,
        };
        // Claude reading older than CLAUDE_STALE_MS even with a future reset: skipped on new core.
        let stale_claude = Quota {
            provider: "Claude".into(),
            account_id: Some("claude-old".into()),
            template: None,
            managed_account_id: None,
            account_label: None,
            account_email: None,
            plan: Some("Max".into()),
            primary: Some(Window { used_percent: 10, window_mins: Some(FIVE_HOURS), resets_at: Some(now_s + 3_600) }),
            secondary: None,
            extra_usage: false,
            updated_ms: now_ms - CLAUDE_STALE_MS - 1,
            exhausted_latch: None,
        };
        // Undated reading older than CLAUDE_STALE_MS: skipped on new core.
        let stale_undated = Quota {
            provider: "Codex".into(),
            account_id: Some("undated-old".into()),
            template: None,
            managed_account_id: None,
            account_label: None,
            account_email: None,
            plan: Some("plus".into()),
            primary: Some(Window { used_percent: 5, window_mins: Some(FIVE_HOURS), resets_at: None }),
            secondary: None,
            extra_usage: false,
            updated_ms: now_ms - CLAUDE_STALE_MS - 1,
            exhausted_latch: None,
        };
        upsert_for_core(&mut db_rw, "old-core", "expired", |_| Some(expired_codex.clone())).unwrap();
        upsert_for_core(&mut db_rw, "old-core", "recent", |_| Some(recent_codex.clone())).unwrap();
        upsert_for_core(&mut db_rw, "old-core", &key("Claude", Some("claude-old")), |_| Some(stale_claude.clone())).unwrap();
        upsert_for_core(&mut db_rw, "old-core", "undated-old", |_| Some(stale_undated.clone())).unwrap();

        let db = history.db().unwrap();
        let fallback = readings_at(&db, "new-core", now_ms).unwrap();
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].account_id.as_deref(), Some("recent"));
    }

    #[test]
    fn save_codex_for_core_persists_snapshot_directly_under_core_id() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let snapshot = json!({
            "accountId": "acct-pro-1",
            "rateLimitsByLimitId": {
                "codex": {
                    "limitId": "codex",
                    "planType": "pro",
                    "primary": {"usedPercent": 18, "windowDurationMins": 300, "resetsAt": 1_896_060_000},
                    "secondary": {"usedPercent": 64, "windowDurationMins": 10080, "resetsAt": 1_896_400_000}
                }
            }
        });
        save_codex_for_core(history.file(), "core-live", &snapshot).unwrap();
        let db = history.db().unwrap();
        let saved = readings(&db, "core-live").unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].provider, "Codex");
        assert_eq!(saved[0].account_id.as_deref(), Some("acct-pro-1"));
        assert_eq!(saved[0].plan.as_deref(), Some("pro"));
        assert_eq!(saved[0].primary, Some(Window { used_percent: 18, window_mins: Some(300), resets_at: Some(1_896_060_000) }));
        assert_eq!(saved[0].secondary, Some(Window { used_percent: 64, window_mins: Some(10080), resets_at: Some(1_896_400_000) }));
    }

    #[test]
    fn readings_keeps_unnamed_accounts_from_distinct_cores_separate() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let mut db_rw = crate::history::connection(history.file()).unwrap();
        let now_ms = 1_800_000_000_000_i64;
        let future_reset_s = (now_ms / 1_000) + 3_600;
        let core1_unnamed = Quota {
            provider: "Codex".into(),
            account_id: None,
            template: None,
            managed_account_id: None,
            account_label: None,
            account_email: None,
            plan: Some("plus".into()),
            primary: Some(Window { used_percent: 10, window_mins: Some(FIVE_HOURS), resets_at: Some(future_reset_s) }),
            secondary: None,
            extra_usage: false,
            updated_ms: now_ms - 10_000,
            exhausted_latch: None,
        };
        let core2_unnamed = Quota {
            provider: "Codex".into(),
            account_id: None,
            template: None,
            managed_account_id: None,
            account_label: None,
            account_email: None,
            plan: Some("pro".into()),
            primary: Some(Window { used_percent: 55, window_mins: Some(FIVE_HOURS), resets_at: Some(future_reset_s) }),
            secondary: None,
            extra_usage: false,
            updated_ms: now_ms - 5_000,
            exhausted_latch: None,
        };
        upsert_for_core(&mut db_rw, "core-1", "", |_| Some(core1_unnamed.clone())).unwrap();
        upsert_for_core(&mut db_rw, "core-2", "", |_| Some(core2_unnamed.clone())).unwrap();

        let db = history.db().unwrap();
        let all = readings_at(&db, "core-3", now_ms).unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn antigravity_claude_guard_triggers_at_80_weekly_or_90_5h_only_when_active() {
        let (_dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let now_ms = 1_700_000_000_000_i64;
        let save_group = |weekly_rem: f64, h5_rem: f64, reset: &str| {
            let usage = json!({"command":{"data":{"groups":[
                {"name":"Gemini Models","buckets":[
                    {"window":"weekly","remaining_fraction":0.05,"reset_time":"2099-01-01T00:00:00Z"}]},
                {"name":"Claude and GPT models","buckets":[
                    {"window":"weekly","remaining_fraction":weekly_rem,"reset_time":reset},
                    {"window":"5h","remaining_fraction":h5_rem,"reset_time":reset}]}]}}});
            save_antigravity(history.file(), &launch, &usage).unwrap();
        };
        let db = history.db().unwrap();
        assert!(!antigravity_claude_tight(&db, now_ms).unwrap());
        // 79% weekly, 50% 5h -> not tight (even though Gemini is 95%).
        save_group(0.21, 0.50, "2099-01-01T00:00:00Z");
        assert!(!antigravity_claude_tight(&db, now_ms).unwrap());
        // 89% weekly (remaining 0.11) -> tight.
        save_group(0.11, 0.06, "2099-01-01T00:00:00Z");
        assert!(antigravity_claude_tight(&db, now_ms).unwrap());
        // Exact 80% weekly (remaining 0.20), low 5h -> tight.
        save_group(0.20, 0.50, "2099-01-01T00:00:00Z");
        assert!(antigravity_claude_tight(&db, now_ms).unwrap());
        // Low weekly (20%), high 5h (90%, remaining 0.10) -> tight.
        save_group(0.80, 0.10, "2099-01-01T00:00:00Z");
        assert!(antigravity_claude_tight(&db, now_ms).unwrap());
        // Reset timestamp already in the past -> no longer tight.
        save_group(0.05, 0.05, "2020-01-01T00:00:00Z");
        assert!(!antigravity_claude_tight(&db, now_ms).unwrap());
    }

    #[test]
    fn readings_include_account_labels_and_all_connected_managed_accounts() {
        let (dir, history) = crate::bots::testing::journal(&["Agent"]);
        let db = history.db().unwrap();

        // Create two signed-in managed Antigravity accounts (one probed, one awaiting probe)
        // plus one signed-out managed Antigravity account (should not appear).
        let mk_agy = |name: &str, signed_in: bool| {
            let root = dir.path().join(name);
            let cli = root.join(".gemini").join("antigravity-cli");
            std::fs::create_dir_all(&cli).unwrap();
            if signed_in {
                std::fs::write(cli.join("antigravity-oauth-token-unified"), "tok").unwrap();
            }
            root
        };
        let agy_work_dir = mk_agy("agy-work", true);
        let agy_spare_dir = mk_agy("agy-spare", true);
        let agy_signed_out_dir = mk_agy("agy-out", false);

        db.execute(
            "INSERT INTO ai_accounts (id,program,label,template_name,cred_dir,created_ms) VALUES
             ('111111aaaaaa','antigravity','Work','swarmhub-agy-111111aaaaaa',?1,100),
             ('222222bbbbbb','antigravity','Spare','swarmhub-agy-222222bbbbbb',?2,200),
             ('333333cccccc','antigravity','LoggedOut','swarmhub-agy-333333cccccc',?3,300)",
            params![
                agy_work_dir.to_string_lossy(),
                agy_spare_dir.to_string_lossy(),
                agy_signed_out_dir.to_string_lossy(),
            ],
        ).unwrap();

        let usage: Value = serde_json::from_str(AGY_USAGE).unwrap();
        // Default Antigravity + managed Work Antigravity have readings; Spare has not been probed yet.
        save_antigravity_for_template(history.file(), "core", &usage, None).unwrap();
        save_antigravity_for_template(history.file(), "core", &usage, Some("swarmhub-agy-111111aaaaaa")).unwrap();

        let all = readings(&db, "core").unwrap();
        // 2 default groups + 2 Work groups + 1 connected Spare awaiting reading = 5 (signed-out omitted).
        assert_eq!(all.len(), 5, "{all:?}");
        assert!(all.iter().all(|q| q.account_label.as_deref() != Some("LoggedOut")));

        let work_rows: Vec<_> = all.iter().filter(|q| q.template.as_deref() == Some("swarmhub-agy-111111aaaaaa")).collect();
        assert_eq!(work_rows.len(), 2);
        assert!(work_rows.iter().all(|q| q.account_label.as_deref() == Some("Work")));
        assert!(work_rows.iter().all(|q| q.managed_account_id.as_deref() == Some("111111aaaaaa")));

        let spare_rows: Vec<_> = all.iter().filter(|q| q.template.as_deref() == Some("swarmhub-agy-222222bbbbbb")).collect();
        assert_eq!(spare_rows.len(), 1);
        assert_eq!(spare_rows[0].provider, "Antigravity");
        assert_eq!(spare_rows[0].account_label.as_deref(), Some("Spare"));
        assert_eq!(spare_rows[0].updated_ms, 0);

        // Once Spare is probed, the placeholder is replaced by its real quota group readings.
        save_antigravity_for_template(history.file(), "core", &usage, Some("swarmhub-agy-222222bbbbbb")).unwrap();
        let after = readings(&db, "core").unwrap();
        assert_eq!(after.len(), 6);
        let spare_after: Vec<_> = after.iter().filter(|q| q.template.as_deref() == Some("swarmhub-agy-222222bbbbbb")).collect();
        assert_eq!(spare_after.len(), 2);
        assert!(spare_after.iter().all(|q| q.account_label.as_deref() == Some("Spare") && q.updated_ms > 0));
    }

    #[test]
    fn codex_and_claude_resolve_account_emails_and_managed_renames_without_exposing_tokens() {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let (dir, history) = crate::bots::testing::journal(&["Agent"]);
        let launch = crate::bots::testing::session(&history, "Agent", "t1");
        let db = history.db().unwrap();

        let make_jwt = |claims: Value| {
            let hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
            let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
            format!("{hdr}.{payload}.fake-signature-never-exposed")
        };

        // Default host Codex auth.json with raw UUID + JWT email claim.
        let default_codex_auth = dir.path().join("default-codex-auth.json");
        let default_uuid = "9b626512-c590-4d67-9773-5573042f6233";
        let default_jwt = make_jwt(json!({
            "email": "alex@example.com",
            "https://api.openai.com/auth": {"chatgpt_account_id": default_uuid}
        }));
        std::fs::write(&default_codex_auth, serde_json::to_vec(&json!({
            "tokens": {
                "id_token": default_jwt,
                "access_token": "secret-access-token",
                "refresh_token": "secret-refresh-token",
                "account_id": default_uuid
            }
        })).unwrap()).unwrap();

        // Managed Codex account with its own auth.json.
        let managed_codex_dir = dir.path().join("managed-codex");
        std::fs::create_dir_all(&managed_codex_dir).unwrap();
        let managed_jwt = make_jwt(json!({"email": "team@company.com"}));
        std::fs::write(managed_codex_dir.join("auth.json"), serde_json::to_vec(&json!({
            "tokens": {
                "id_token": managed_jwt,
                "account_id": "11112222-3333-4444-5555-666677778888"
            }
        })).unwrap()).unwrap();

        // Managed Antigravity account with legacy template name mismatch vs ai_accounts.
        let managed_agy_dir = dir.path().join("managed-agy");
        std::fs::create_dir_all(managed_agy_dir.join(".gemini/antigravity-cli")).unwrap();
        std::fs::write(managed_agy_dir.join(".gemini/antigravity-cli/antigravity-oauth-token-unified"), "tok").unwrap();

        // Default host .claude.json
        let default_claude_cfg = dir.path().join(".claude.json");
        std::fs::write(&default_claude_cfg, serde_json::to_vec(&json!({
            "oauthAccount": {"accountUuid": "claude-uuid-1", "emailAddress": "claude-user@example.com"}
        })).unwrap()).unwrap();

        db.execute(
            "INSERT INTO ai_accounts (id,program,label,template_name,cred_dir,created_ms) VALUES
             ('123456abcdef','antigravity','Apex','swarmhub-agy-123456abcdef',?1,100),
             ('aabbcc112233','codex','Team Codex','swarmhub-codex-aabbcc112233',?2,200)",
            params![managed_agy_dir.to_string_lossy(), managed_codex_dir.to_string_lossy()],
        ).unwrap();

        // Save default Codex reading with raw UUID and NO accountEmail in snapshot.
        save_codex_for_core(history.file(), "core", &json!({
            "accountId": default_uuid,
            "rateLimits": {"planType": "pro", "primary": {"usedPercent": 15}}
        })).unwrap();

        // Save Antigravity readings with email on default + managed account saved under legacy prefix.
        let usage: Value = serde_json::from_str(AGY_USAGE).unwrap();
        save_antigravity_for_template_with_email(history.file(), "core", &usage, None, Some("konrad@gmail.com")).unwrap();
        save_antigravity_for_template_with_email(
            history.file(),
            "core",
            &usage,
            Some("swarmhub-antigravity-123456abcdef"),
            Some("apex@example.com"),
        ).unwrap();

        // Save legacy Claude reading without email; enriched from default .claude.json.
        save_claude(
            history.file(),
            &launch,
            &serde_json::from_str::<Value>(CLAUDE_STATUS).unwrap(),
            &who("claude-uuid-1", false),
        ).unwrap();

        let host = HostIdentities {
            codex_auth: Some(default_codex_auth),
            claude_config: Some(default_claude_cfg),
        };
        let rows = readings_at_with_host(&db, "core", crate::history::now(), &host).unwrap();

        // Serialized JSON must never contain any token secrets.
        let serialized = serde_json::to_string(&rows).unwrap();
        assert!(!serialized.contains("secret-access-token") && !serialized.contains("secret-refresh-token") && !serialized.contains("fake-signature"));

        let default_codex = rows.iter().find(|q| q.provider == "Codex" && q.template.is_none()).unwrap();
        assert_eq!(default_codex.account_email.as_deref(), Some("alex@example.com"));

        let managed_codex = rows.iter().find(|q| q.template.as_deref() == Some("swarmhub-codex-aabbcc112233")).unwrap();
        assert_eq!(managed_codex.account_label.as_deref(), Some("Team Codex"));
        assert_eq!(managed_codex.account_email.as_deref(), Some("team@company.com"));

        let default_agy: Vec<_> = rows.iter().filter(|q| q.provider.starts_with("Antigravity ") && q.template.is_none()).collect();
        assert_eq!(default_agy.len(), 2);
        assert!(default_agy.iter().all(|q| q.account_email.as_deref() == Some("konrad@gmail.com")));

        // Legacy template name still resolves managed label by managed_account_id and avoids duplicate placeholder.
        let managed_agy: Vec<_> = rows.iter().filter(|q| q.managed_account_id.as_deref() == Some("123456abcdef")).collect();
        assert_eq!(managed_agy.len(), 2);
        assert!(managed_agy.iter().all(|q| q.account_label.as_deref() == Some("Apex") && q.account_email.as_deref() == Some("apex@example.com")));

        let claude = rows.iter().find(|q| q.provider == "Claude").unwrap();
        assert_eq!(claude.account_email.as_deref(), Some("claude-user@example.com"));

        // Renaming the managed account in ai_accounts immediately updates account_label.
        db.execute("UPDATE ai_accounts SET label='Apex Renamed' WHERE id='123456abcdef'", []).unwrap();
        let renamed = readings_at_with_host(&db, "core", crate::history::now(), &host).unwrap();
        let renamed_agy: Vec<_> = renamed.iter().filter(|q| q.managed_account_id.as_deref() == Some("123456abcdef")).collect();
        assert!(renamed_agy.iter().all(|q| q.account_label.as_deref() == Some("Apex Renamed")));
    }
}
