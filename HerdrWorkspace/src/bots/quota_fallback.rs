//! Quota fallback: a bot whose provider says its quota or usage limit is used up keeps working on the fleet's
//! fallback model after trying another managed account of the same provider. A choice card lets the person
//! keep using fallback or hold new work until the primary quota resets. The saved bot stays unchanged.
//!
//! - Detection is `quota_event`: one table of wordings per program, read from an agent's `error` status. Anything
//!   else (a sign-in error, a crash that mentions a limit) is not a quota event and never switches a bot.
//!   `status_event` also counts an `error` status whose provider has a usage reading at 100 % (`ai_quota`; not
//!   Claude, whose own error must say so). A
//!   bot's reply is its answer and is never read for quota errors. Each agent's error counts once.
//! - A switch is not an edit: the bot's saved template and model stay. `bot_state` `quota_fallback:<bot>`
//!   records `{from, to, since_ms, until_ms, reason, strikes, …}` and a launch during the fallback uses `to`.
//! - `bot_state` `quota_out:<provider>` remembers until when a provider said it is out; with a Codex reading
//!   at 100 %, or every Claude account's, that is `out_of_quota`, which fallbacks, helpers and the `quota` fleet
//!   note read.
use super::{Bot, Ctx, notes, rules};
use crate::runtimes::ModelAgent;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

const MINUTE_MS: i64 = 60_000;
/// When the provider gives no reset time.
const DEFAULT_MS: i64 = 60 * MINUTE_MS;
/// A doubled wait never grows past this.
const MAX_MS: i64 = 24 * 60 * MINUTE_MS;
/// A quota error this soon after going back counts as a repeat.
const REPEAT_MS: i64 = 60 * MINUTE_MS;
/// At most one switch per bot this often.
const SWITCH_GAP_MS: i64 = 10 * MINUTE_MS;
/// Going back waits for this long without a turn.
const IDLE_MS: i64 = 10 * MINUTE_MS;
/// A typed task without a reply this young is a turn still going on.
const LONG_TURN_MS: i64 = 2 * 60 * MINUTE_MS;
/// The carry-over a new agent reads with its first task.
pub(crate) const CARRY_LIMIT: usize = 8 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QuotaEvent {
    pub(crate) provider: String,
    pub(crate) until_ms: i64,
    /// The provider said when it resets.
    pub(crate) stated: bool,
}

/// What a template's program is, by the template's name (`swarmhub-codex` or `codex`).
fn program(template: &str) -> Option<ModelAgent> {
    crate::ai_accounts::model_agent(template)
        .or_else(|| ModelAgent::from_tag(template.strip_prefix("swarmhub-").unwrap_or(template)))
}

/// Whose quota a template's agent spends.
pub(crate) fn provider(template: &str) -> Option<&'static str> {
    Some(match program(template)? {
        ModelAgent::Codex => "Codex",
        ModelAgent::Claude => "Claude",
        ModelAgent::Gemini => "Gemini",
        ModelAgent::Antigravity => "Antigravity",
        ModelAgent::OpenCode => "OpenCode",
    })
}

fn quota_scope(template: &str) -> Option<&str> {
    if crate::ai_accounts::managed_id(template).is_some() { Some(template) } else { provider(template) }
}

/// Wordings of a used-up quota, lowercase, per program. A bare "limit" or "quota" is not one of them.
const GOOGLE: &[&str] = &[
    "resource_exhausted",
    "resource has been exhausted",
    "quota exceeded",
    "exceeded your current quota",
    "quota exhausted",
    "quota has been exhausted",
    "individual quota reached",
    "exhausted your capacity",
    "quota will reset",
    "rate limit exceeded",
];
const CLAUDE: &[&str] = &[
    "usage limit reached",
    "usage limit has been reached",
    "hit your limit",
    "hit your weekly limit",
    "limit reached ∙ resets",
    "limit reached · resets",
    "rate_limit_error",
    "out of extra usage",
];
const CODEX: &[&str] = &[
    "usage limit",
    "usage_limit_reached",
    "rate limit reached",
    "rate limit exceeded",
    "rate_limit_exceeded",
    "insufficient_quota",
    "exceeded your current quota",
];
const OPENCODE: &[&str] = &[
    "rate limit reached",
    "rate limit exceeded",
    "rate_limit_exceeded",
    "insufficient_quota",
    "quota exceeded",
    "exceeded your current quota",
    "resource_exhausted",
    "usage limit",
];

fn table(agent: ModelAgent) -> &'static [&'static str] {
    match agent {
        ModelAgent::Gemini | ModelAgent::Antigravity => GOOGLE,
        ModelAgent::Claude => CLAUDE,
        ModelAgent::Codex => CODEX,
        ModelAgent::OpenCode => OPENCODE,
    }
}

/// An HTTP 429 standing on its own (not part of a longer number), next to words of a limit.
fn too_many_requests(lower: &str) -> bool {
    let standalone = lower.match_indices("429").any(|(at, _)| {
        let before = lower[..at].chars().next_back();
        let after = lower[at + 3..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric()) && !after.is_some_and(|c| c.is_ascii_alphanumeric())
    });
    standalone
        && ["too many requests", "quota", "rate limit", "exhausted"]
            .iter()
            .any(|word| lower.contains(word))
}

/// A provider's "quota or usage limit used up" in an agent's error text, with when it resets: the time the
/// message gives, else in 60 minutes. `None` for anything else.
pub(crate) fn quota_event(template: &str, text: &str, now_ms: i64) -> Option<QuotaEvent> {
    let agent = program(template)?;
    let lower = text.to_lowercase();
    if !table(agent).iter().any(|wording| lower.contains(wording)) && !too_many_requests(&lower) {
        return None;
    }
    let reset = reset_at(text, now_ms).filter(|until| *until > now_ms);
    let until_ms = reset.unwrap_or(now_ms.saturating_add(DEFAULT_MS)).min(now_ms.saturating_add(MAX_MS));
    Some(QuotaEvent { provider: quota_scope(template)?.to_owned(), until_ms, stated: reset.is_some() })
}

/// Until when a session waits that stopped on a limit at `at_ms`: the reset its message names, else an hour.
pub(crate) fn limit_until(text: &str, at_ms: i64) -> i64 {
    reset_at(text, at_ms)
        .filter(|until| *until > at_ms)
        .unwrap_or(at_ms.saturating_add(DEFAULT_MS))
        .min(at_ms.saturating_add(MAX_MS))
}

/// The event of a Claude session without a terminal (`dispatch::structured`). Claude Code named the kind of its error
/// there, so the wording does not matter. An account that is signed out or on hold cannot work either.
pub(crate) fn kind_event(template: &str, kind: &str, text: &str, now_ms: i64) -> Option<QuotaEvent> {
    if program(template)? != ModelAgent::Claude || !crate::agent::claude_stream::stops_account(kind) {
        return None;
    }
    Some(QuotaEvent {
        provider: quota_scope(template)?.to_owned(),
        until_ms: limit_until(text, now_ms),
        stated: reset_at(text, now_ms).is_some_and(|until| until > now_ms),
    })
}

/// An agent in `error` status: the quota event its message names, or, when the message says nothing we know,
/// a saved usage reading at 100 % for its provider (until that window resets). Not for Claude: its reading can
/// be full while extra usage keeps it working, and it may belong to another account, so only Claude's own
/// quota error counts.
pub(crate) fn status_event(db: &Connection, template: &str, msg: &str, now_ms: i64) -> Option<QuotaEvent> {
    quota_event(template, msg, now_ms).or_else(|| {
        if program(template)? == ModelAgent::Claude {
            return None;
        }
        let name = quota_scope(template)?;
        let (_, until) = crate::ai_quota::exhausted(db, now_ms).ok()?.into_iter().find(|(out, _)| out == name)?;
        Some(QuotaEvent { provider: name.to_owned(), until_ms: until.min(now_ms.saturating_add(MAX_MS)), stated: true })
    })
}

/// A reset further away than this is not believed: the default wait applies.
const SANE_MS: i64 = 30 * 24 * 60 * MINUTE_MS;

/// When the message says the limit resets: a Unix time after `|` (Claude), a span ("in 2h 13m", "after 45
/// minutes") or a clock time ("resets 3pm (Europe/Warsaw)", "try again at 15:05").
fn reset_at(text: &str, now_ms: i64) -> Option<i64> {
    if let Some((_, tail)) = text.trim().rsplit_once('|')
        && tail.len() == 10
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        return tail
            .parse::<i64>()
            .ok()
            .and_then(|seconds| seconds.checked_mul(1_000))
            .filter(|at| *at > now_ms && *at - now_ms <= SANE_MS);
    }
    // Every position is found in, and sliced from, the lowercase text; the original is read only for a zone's
    // name, whose case matters.
    let lower = text.to_lowercase();
    for lead in ["try again in ", "retry in ", "resets in ", "reset in ", "reset after ", "resets after ",
        "retry after ", "available in ", "again in "] {
        if let Some(at) = lower.find(lead)
            && let Some(span) = span_ms(&lower[at + lead.len()..])
        {
            return now_ms.checked_add(span);
        }
    }
    for lead in ["resets at ", "reset at ", "try again at ", "available at ", "continue automatically at ", "resets "] {
        if let Some(at) = lower.find(lead) {
            let tail = &lower[at + lead.len()..];
            if let Some(until) = month_day_clock_at(tail, named_zone(text), now_ms)
                .or_else(|| clock_at(tail, named_zone(text), now_ms))
            {
                return Some(until);
            }
        }
    }
    None
}

/// Parses a reset timestamp from Claude Code's quota-limit TUI menu (e.g.,
/// `"2. Wait here, then continue automatically at Jan 3 at 10pm"` or `"Jan 3 at 10pm"`).
pub(crate) fn claude_menu_reset_at(text: &str, now_ms: i64) -> Option<i64> {
    reset_at(text, now_ms).or_else(|| {
        let lower = text.to_lowercase();
        month_day_clock_at(lower.trim(), named_zone(text), now_ms)
            .or_else(|| clock_at(lower.trim(), named_zone(text), now_ms))
    })
}

/// `"jan 3 at 10pm"`, `"jan 3, 10:30 pm"`, `"feb 12 15:00"` at the start of `text`:
/// the next such local date/time after `now_ms`, in `zone`, else the server's timezone.
fn month_day_clock_at(text: &str, zone: Option<chrono_tz::Tz>, now_ms: i64) -> Option<i64> {
    use chrono::{Datelike, NaiveDate, NaiveTime, TimeZone};
    let rest = text.trim_start();
    let month_len = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
    let month = match &rest[..month_len] {
        "jan" | "january" => 1,
        "feb" | "february" => 2,
        "mar" | "march" => 3,
        "apr" | "april" => 4,
        "may" => 5,
        "jun" | "june" => 6,
        "jul" | "july" => 7,
        "aug" | "august" => 8,
        "sep" | "sept" | "september" => 9,
        "oct" | "october" => 10,
        "nov" | "november" => 11,
        "dec" | "december" => 12,
        _ => return None,
    };
    let after_month = rest[month_len..].trim_start_matches(['.', ' ']);
    let day_len = after_month.find(|c: char| !c.is_ascii_digit()).unwrap_or(after_month.len());
    if day_len == 0 {
        return None;
    }
    let day: u32 = after_month[..day_len].parse().ok()?;
    let after_day = after_month[day_len..]
        .trim_start_matches(|c: char| c == ',' || c.is_whitespace());
    let after_day = after_day.strip_prefix("at ").map(str::trim_start).unwrap_or(after_day);
    let (hour, minute) = parse_clock_hm(after_day)?;
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let zone: chrono_tz::Tz = zone
        .or_else(|| super::configured_server_timezone().and_then(|name| name.parse().ok()))
        .unwrap_or(chrono_tz::UTC);
    let now = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms)?.with_timezone(&zone);
    for year_offset in [0, 1] {
        let Some(date) = NaiveDate::from_ymd_opt(now.year() + year_offset, month, day) else {
            continue;
        };
        let Some(at) = zone.from_local_datetime(&date.and_time(time)).earliest() else {
            continue;
        };
        let ms = at.timestamp_millis();
        if ms > now_ms && ms - now_ms <= SANE_MS {
            return Some(ms);
        }
    }
    None
}

fn parse_clock_hm(text: &str) -> Option<(u32, u32)> {
    let text = text.trim_start();
    let end = text.find(|c: char| !(c.is_ascii_digit() || c == ':')).unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    let (hour, minute) = match text[..end].split_once(':') {
        Some((hour, minute)) => (hour.parse::<u32>().ok()?, minute.parse::<u32>().ok()?),
        None => (text[..end].parse::<u32>().ok()?, 0),
    };
    let rest = text[end..].trim_start().to_lowercase();
    let hour = if rest.starts_with("pm") && hour < 12 {
        hour + 12
    } else if rest.starts_with("am") && hour == 12 {
        0
    } else if rest.starts_with("am") || rest.starts_with("pm") || end > 2 || text[..end].contains(':') {
        hour
    } else {
        return None;
    };
    Some((hour, minute))
}

/// The first "(Area/City)" in the text that names a time zone.
fn named_zone(text: &str) -> Option<chrono_tz::Tz> {
    text.split('(')
        .skip(1)
        .filter_map(|part| part.split_once(')'))
        .find_map(|(name, _)| name.trim().parse().ok())
}

/// "2h13m", "2 hours 13 minutes", "45 minutes", "13.5s": the span at the start of `text`.
fn span_ms(text: &str) -> Option<i64> {
    let mut total = 0.0;
    let mut rest = text.trim_start();
    loop {
        let digits = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        if digits == 0 {
            break;
        }
        let Ok(count) = rest[..digits].parse::<f64>() else { break };
        let after = rest[digits..].trim_start();
        let unit_len = after.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(after.len());
        let factor = match &after[..unit_len] {
            "d" | "day" | "days" => 86_400_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
            _ => break,
        };
        total += count * factor;
        rest = after[unit_len..].trim_start_matches([' ', ',']);
        rest = rest.strip_prefix("and ").unwrap_or(rest);
    }
    (total.is_finite() && (1_000.0..=SANE_MS as f64).contains(&total)).then_some(total as i64)
}

/// "3pm", "3:05 PM", "15:05" at the start of `text`: the next such time after `now_ms`, in `zone`, else the
/// server's.
fn clock_at(text: &str, zone: Option<chrono_tz::Tz>, now_ms: i64) -> Option<i64> {
    use chrono::{NaiveTime, TimeZone};
    let (hour, minute) = parse_clock_hm(text)?;
    let zone: chrono_tz::Tz = zone
        .or_else(|| super::configured_server_timezone().and_then(|name| name.parse().ok()))
        .unwrap_or(chrono_tz::UTC);
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let now = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms)?.with_timezone(&zone);
    (0..2).find_map(|days| {
        let date = now.date_naive() + chrono::Duration::days(days);
        let at = zone.from_local_datetime(&date.and_time(time)).earliest()?;
        (at.timestamp_millis() > now_ms).then(|| at.timestamp_millis())
    })
}

/// A template and the model it starts on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Target {
    pub(crate) template: String,
    pub(crate) model: String,
}

impl Target {
    /// "Codex gpt-6.2-sol".
    fn label(&self) -> String {
        let name = provider(&self.template).unwrap_or(&self.template);
        if self.model.is_empty() { name.to_owned() } else { format!("{name} {}", self.model) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Preference {
    Continue,
    Wait,
}

/// `bot_state` `quota_fallback:<bot>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Fallback {
    /// The bot's saved template and model.
    pub(crate) from: Target,
    /// Where it works now. None while the bot waits by choice or has no available fallback.
    pub(crate) to: Option<Target>,
    /// Whose quota ran out.
    pub(crate) provider: String,
    pub(crate) since_ms: i64,
    pub(crate) until_ms: i64,
    pub(crate) reason: String,
    pub(crate) strikes: u32,
    /// How long this wait was set to: a repeat doubles it.
    #[serde(default)]
    pub(crate) span_ms: i64,
    #[serde(default)]
    pub(crate) switched_ms: i64,
    /// When the bot went back to its own model. The record stays an hour to see a repeat.
    #[serde(default)]
    pub(crate) back_ms: Option<i64>,
    /// The next new agent of the bot reads the carry-over with its first task.
    #[serde(default)]
    pub(crate) carry: bool,
    /// The journal task that failed; it is typed again, so the carry-over leaves it out.
    #[serde(default)]
    pub(crate) failed_task: Option<i64>,
    /// The person was told the bot can't work.
    #[serde(default)]
    pub(crate) stop_noticed: bool,
    /// Journal reply for the current fallback target.
    #[serde(default)]
    pub(super) card_reply: Option<i64>,
    #[serde(default)]
    pub(super) preference: Option<Preference>,
}

fn key(bot: &str) -> String {
    format!("quota_fallback:{bot}")
}

fn load(db: &Connection, bot: &str) -> rusqlite::Result<Option<Fallback>> {
    Ok(db
        .query_row("SELECT value FROM bot_state WHERE key=?1", [key(bot)], |row| row.get::<_, String>(0))
        .optional()?
        .and_then(|json| serde_json::from_str(&json).ok()))
}

fn store(db: &Connection, bot: &str, record: &Fallback) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO bot_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key(bot), serde_json::to_string(record).unwrap_or_default()],
    )?;
    Ok(())
}

/// The fallback a bot works on now.
pub(crate) fn active(db: &Connection, bot: &str) -> Option<Fallback> {
    load(db, bot).ok().flatten().filter(|record| record.back_ms.is_none() && record.to.is_some())
}

/// The bot waits for primary quota by choice or because no fallback is available.
pub(crate) fn held(db: &Connection, bot: &str) -> bool {
    load(db, bot).ok().flatten().is_some_and(|record| record.back_ms.is_none() && record.to.is_none())
}

/// The bot as a launch starts it: on the fallback's template and model while there is one.
pub(crate) fn launch_as(db: &Connection, bot: &Bot) -> Bot {
    match active(db, &bot.id).and_then(|record| record.to) {
        Some(to) => Bot { template: to.template, model: to.model, ..bot.clone() },
        None => bot.clone(),
    }
}

/// What the app shows on the bot's row: `{to, until, provider}`, `to` null while the bot waits.
pub(crate) fn view(db: &Connection, bot: &str) -> rusqlite::Result<Option<serde_json::Value>> {
    Ok(load(db, bot)?.filter(|record| record.back_ms.is_none()).map(|record|
        serde_json::json!({"to": record.to, "until": record.until_ms, "provider": record.provider})
    ))
}

/// Records until when a provider is out of quota, at most a day ahead. A guessed time (the provider stated
/// none) never moves a mark that still holds, so an error seen again and again cannot keep it out forever.
fn mark_out(db: &Connection, provider: &str, until_ms: i64, now: i64, stated: bool) -> rusqlite::Result<()> {
    let until = until_ms.min(now.saturating_add(MAX_MS));
    db.execute(
        "INSERT INTO bot_state(key,value) VALUES(?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=CASE
           WHEN CAST(value AS INTEGER)<=?3 THEN excluded.value
           WHEN ?4 AND CAST(excluded.value AS INTEGER)>CAST(value AS INTEGER) THEN excluded.value
           ELSE value END",
        params![format!("quota_out:{provider}"), until.to_string(), now, stated],
    )?;
    Ok(())
}

/// Rows of a bot that waits for its quota, or whose next switch the 10-minute limit holds back (its agent stopped
/// on a quota error, and nothing is typed into it meanwhile): they do not expire meanwhile (`rules::give_up`).
/// `?1` is the time now.
pub(crate) fn held_row() -> String {
    format!(
        "EXISTS (SELECT 1 FROM bot_state q WHERE q.key='quota_fallback:'||bot_outbox.bot
           AND json_extract(q.value,'$.back_ms') IS NULL
           AND (json_extract(q.value,'$.to') IS NULL OR json_extract(q.value,'$.switched_ms')>?1-{SWITCH_GAP_MS}))"
    )
}

fn seen_key(bot: &str) -> String {
    format!("quota_seen:{bot}")
}

/// Each agent's quota error counts once, however often its status is looked at.
fn seen(db: &Connection, bot: &str, launch: Option<&str>) -> rusqlite::Result<bool> {
    let Some(launch) = launch else { return Ok(false) };
    let last: Option<String> = db
        .query_row("SELECT value FROM bot_state WHERE key=?1", [seen_key(bot)], |row| row.get(0))
        .optional()?;
    Ok(last.as_deref() == Some(launch))
}

fn remember(db: &Connection, bot: &str, launch: Option<&str>) -> rusqlite::Result<()> {
    if let Some(launch) = launch {
        db.execute(
            "INSERT INTO bot_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![seen_key(bot), launch],
        )?;
    }
    Ok(())
}

/// A removed bot leaves nothing behind.
pub(crate) fn forget(db: &Connection, bot: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM bot_state WHERE key IN (?1,?2)", params![key(bot), seen_key(bot)])?;
    db.execute("DELETE FROM bot_fallback_off WHERE bot=?1", [bot])?;
    Ok(())
}

/// A fleet admin can move a managed account back to its stock template
/// while the person is working on fallback. Save that default for reset
/// without undoing Continue. Direct edits and distinct targets still switch.
pub(super) fn template_changed(
    ctx: &Ctx<'_>, old: &Bot, bot: &Bot, actor: Option<&Bot>,
) -> rusqlite::Result<()> {
    if actor.is_some_and(|b| b.main) && bot.fallback && old.model == bot.model
        && crate::ai_accounts::stock_template(&old.template) == Some(bot.template.as_str())
        && let Some(mut record) = load(ctx.db, &bot.id)?
        && record.preference == Some(Preference::Continue) && record.to.is_some()
        && record.back_ms.is_none() && record.until_ms > ctx.now && record.provider == old.template
    {
        record.from = Target { template: bot.template.clone(), model: bot.model.clone() };
        return store(ctx.db, &bot.id, &record);
    }
    ctx.db.execute("DELETE FROM bot_state WHERE key IN (?1,?2)", params![key(&bot.id), seen_key(&bot.id)])?;
    Ok(())
}

const MARKED_OUT_SQL: &str =
    "SELECT substr(key,11),CAST(value AS INTEGER) FROM bot_state WHERE key GLOB 'quota_out:*'";

/// The providers whose agents reported a used-up quota, and until when, by name.
pub(crate) fn marked_out(db: &Connection, now: i64) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut marked = db
        .prepare_cached(MARKED_OUT_SQL)?
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    marked.retain(|(_, until)| *until > now);
    Ok(marked)
}

/// The providers out of quota now, and until when, by name.
pub(crate) fn out_of_quota(db: &Connection, now: i64) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut out: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for (provider, until) in marked_out(db, now)?.into_iter().chain(crate::ai_quota::exhausted(db, now)?) {
        if until > now {
            let slot = out.entry(provider).or_insert(until);
            *slot = (*slot).max(until);
        }
    }
    Ok(out.into_iter().collect())
}

/// Whether the provider of this template is out of quota in `out`.
pub(crate) fn is_out(out: &[(String, i64)], template: &str) -> bool {
    quota_scope(template).is_some_and(|name| out.iter().any(|(out, _)| out == name))
}

/// Whether `scope` names the quota of this template as a whole.
pub(crate) fn is_scope(scope: &str, template: &str) -> bool {
    quota_scope(template) == Some(scope)
}

fn choose_target(
    ctx: &Ctx<'_>, record: &Fallback, event: &QuotaEvent, out: &[(String, i64)],
) -> rusqlite::Result<Option<Target>> {
    // The failed launch may have used a fleet default, or itself been a fallback.
    let current = record.to.as_ref().unwrap_or(&record.from);
    let agent = program(&event.provider).or_else(|| ModelAgent::from_tag(&event.provider.to_ascii_lowercase()));
    let available = |template: &str, model: &str| -> rusqlite::Result<bool> {
        if quota_scope(template) == Some(&record.provider) || is_out(out, template)
            || crate::runtimes::retired_name(template)
        {
            return Ok(false);
        }
        Ok(crate::ai_accounts::model_agent(template) != Some(ModelAgent::Antigravity)
            || !crate::ai_quota::group_exhausted(ctx.db, template, model, ctx.now)?)
    };
    if let Some(agent) = agent {
        for template in crate::ai_accounts::fallback_accounts(ctx.db, agent)? {
            if available(&template, &current.model)? {
                return Ok(Some(Target { template, model: current.model.clone() }));
            }
        }
    }
    for model in &ctx.set.fallback_models {
        if !available(&model.template, &model.model)? { continue; }
        if let Some(agent) = crate::ai_accounts::model_agent(&model.template)
            && !crate::ai_accounts::fallback_accounts(ctx.db, agent)?.contains(&model.template)
        {
            continue;
        }
        return Ok(Some(Target { template: model.template.clone(), model: model.model.clone() }));
    }
    Ok(None)
}

/// What `on_quota` did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    /// The bot's fallback switch is off: nothing changed.
    LeftAlone,
    /// Nothing to do now (a switch less than 10 minutes ago, or the bot already waits).
    Held,
    /// The bot works on this now: its running agent is to be ended so the next delivery starts it there.
    Switched(Target),
    /// Every fallback is out of quota too: the bot waits, and the person was told once.
    Stopped,
}

/// A bot's agent reported `event`. Records it, and moves the bot to the first fallback whose provider has
/// quota, or makes it wait when there is none. The failed task is put back to be typed again.
pub(crate) fn on_quota(
    ctx: &Ctx<'_>,
    bot: &Bot,
    launch: Option<&str>,
    event: &QuotaEvent,
    reason: &str,
) -> rusqlite::Result<Decision> {
    if seen(ctx.db, &bot.id, launch)? {
        return Ok(if bot.fallback { Decision::Held } else { Decision::LeftAlone });
    }
    let (decision, settled) = decide(ctx, bot, launch, event, reason)?;
    // A switch the 10-minute limit held back is tried again on a later look at the same agent.
    if settled {
        remember(ctx.db, &bot.id, launch)?;
    }
    Ok(decision)
}

fn decide(
    ctx: &Ctx<'_>,
    bot: &Bot,
    launch: Option<&str>,
    event: &QuotaEvent,
    reason: &str,
) -> rusqlite::Result<(Decision, bool)> {
    let now = ctx.now;
    let record = load(ctx.db, &bot.id)?;
    if !bot.fallback {
        mark_out(ctx.db, &event.provider, event.until_ms, now, event.stated)?;
        return Ok((Decision::LeftAlone, true));
    }
    let live = record.as_ref().filter(|record| record.back_ms.is_none());
    if live.is_some_and(|r| r.preference == Some(Preference::Wait)) {
        mark_out(ctx.db, &event.provider, event.until_ms, now, event.stated)?;
        return Ok((Decision::Held, true));
    }
    let fallback_ran_out = live
        .and_then(|record| record.to.as_ref())
        .is_some_and(|to| quota_scope(&to.template) == Some(event.provider.as_str()));
    let waiting = live.is_some_and(|record| record.to.is_none());
    if live.is_some() && !fallback_ran_out && !waiting {
        // The agent the bot left still reports its own provider's error.
        mark_out(ctx.db, &event.provider, event.until_ms, now, event.stated)?;
        return Ok((Decision::Held, true));
    }
    if record.as_ref().is_some_and(|record| record.to.is_some() && now - record.switched_ms < SWITCH_GAP_MS) {
        mark_out(ctx.db, &event.provider, event.until_ms, now, event.stated)?;
        return Ok((Decision::Held, false));
    }
    let mut next = match (live, &record) {
        (Some(live), _) => {
            mark_out(ctx.db, &event.provider, event.until_ms, now, event.stated)?;
            live.clone()
        }
        (None, Some(back)) if back.back_ms.is_some_and(|at| now - at < REPEAT_MS) && back.provider == event.provider => {
            let span = back.span_ms.max(DEFAULT_MS).saturating_mul(2).min(MAX_MS);
            let until = (now + span).max(event.until_ms);
            mark_out(ctx.db, &event.provider, until, now, true)?;
            Fallback {
                since_ms: now,
                until_ms: until,
                span_ms: span,
                reason: one_line(reason),
                strikes: back.strikes + 1,
                back_ms: None,
                stop_noticed: false,
                card_reply: None,
                preference: None,
                failed_task: None,
                to: None,
                ..back.clone()
            }
        }
        _ => {
            mark_out(ctx.db, &event.provider, event.until_ms, now, event.stated)?;
            Fallback {
                from: Target { template: bot.template.clone(), model: bot.model.clone() },
                to: None,
                provider: event.provider.clone(),
                since_ms: now,
                until_ms: event.until_ms,
                reason: one_line(reason),
                strikes: 1,
                span_ms: event.until_ms - now,
                switched_ms: 0,
                back_ms: None,
                carry: false,
                failed_task: None,
                stop_noticed: false,
                card_reply: None,
                preference: None,
            }
        }
    };
    let out = out_of_quota(ctx.db, now)?;
    let target = choose_target(ctx, &next, event, &out)?;
    let failed = requeue_failed(ctx, bot, launch)?;
    if failed.is_some() {
        next.failed_task = failed;
    }
    let name = notes::line(&bot.name);
    let Some(target) = target else {
        let was_noticed = next.stop_noticed && next.to.is_none();
        withdraw_card(ctx, bot, &next, "No fallback is available.")?;
        next.to = None;
        let decision = if was_noticed { Decision::Held } else { Decision::Stopped };
        if !was_noticed {
            let mut providers: Vec<&str> = vec![next.provider.as_str()];
            let mut until = next.until_ms;
            for model in &ctx.set.fallback_models {
                if let Some(name) = quota_scope(&model.template)
                    && let Some((_, at)) = out.iter().find(|(out, _)| out == name)
                    && !providers.contains(&name)
                {
                    providers.push(name);
                    until = until.min(*at);
                }
            }
            let line = format!(
                "{name} can't work: {} are out of quota until {}.",
                listed(&providers),
                notes::clock(until, ctx.zone)
            );
            notice(ctx, &bot.id, &line)?;
            next.stop_noticed = true;
        }
        store(ctx.db, &bot.id, &next)?;
        return Ok((decision, true));
    };
    if next.to.as_ref() != Some(&target) {
        withdraw_card(ctx, bot, &next, "The fallback changed.")?;
        next.card_reply = None;
        next.preference = None;
    }
    next.to = Some(target.clone());
    next.switched_ms = now;
    next.carry = true;
    next.stop_noticed = false;
    if next.card_reply.is_none() && let Some(key) = launch {
        next.card_reply = post_card(ctx, bot, key, &next, &target)?;
    }
    store(ctx.db, &bot.id, &next)?;
    let label = if crate::ai_accounts::managed_id(&target.template).is_some() {
        account_label(ctx.db, &target.template)?
    } else {
        target.label()
    };
    let line = format!(
        "{name} is on {label} until {}'s quota resets ({}).",
        account_label(ctx.db, &next.provider)?,
        notes::clock(next.until_ms, ctx.zone)
    );
    notice(ctx, &bot.id, &line)?;
    Ok((Decision::Switched(target), true))
}

const CONTINUE: &str = "Continue on fallback";
const WAIT: &str = "Wait for reset and switch back";

fn account_label(db: &Connection, scope: &str) -> rusqlite::Result<String> {
    let Some(id) = crate::ai_accounts::managed_id(scope) else { return Ok(scope.to_owned()) };
    let label: Option<String> = db.query_row(
        "SELECT label FROM ai_accounts WHERE template_name=?1", [scope], |r| r.get(0),
    ).optional()?;
    let label = one_line(label.as_deref().unwrap_or(id)).replace(['`', '“', '”'], "");
    Ok(format!("{} ({label})", provider(scope).unwrap_or("Account")))
}

fn post_card(
    ctx: &Ctx<'_>, bot: &Bot, key: &str, record: &Fallback, target: &Target,
) -> rusqlite::Result<Option<i64>> {
    let primary = account_label(ctx.db, &record.provider)?;
    let fallback = account_label(ctx.db, quota_scope(&target.template).unwrap_or(&target.template))?;
    let reset = notes::clock(record.until_ms, ctx.zone);
    let text = format!(
        "Switched to {fallback}.\n\n```choices\n{primary} is out of quota until {reset}. Keep working on {fallback}?\n- {CONTINUE}\n- {WAIT}\nrecommended: {CONTINUE}\n```"
    );
    let reply: Option<i64> = ctx.db.query_row(
        "INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,detail,at_ms)
         SELECT launch_key,core_id,address,created_ms,agent,'reply','received',?2,'quota_choice',?3
         FROM journal WHERE launch_key=?1 RETURNING id",
        params![key, text, ctx.now], |r| r.get(0),
    ).optional()?;
    if let Some(reply) = reply {
        super::card_life::record(ctx, bot, key, reply, &text)?;
        rules::entry(ctx, &bot.id, "said", &text, rules::About {
            code: Some("quota_choice"), journal: Some(reply), ..Default::default()
        }, true, false)?;
    }
    Ok(reply)
}

fn withdraw_card(ctx: &Ctx<'_>, bot: &Bot, record: &Fallback, why: &str) -> rusqlite::Result<()> {
    if let Some(reply) = record.card_reply {
        super::card_life::close_choice(ctx.db, ctx.now, &bot.id, reply, "withdrawn", Some(why))?;
    }
    Ok(())
}

pub(crate) fn is_choice(text: &str) -> bool {
    matches!(text.split_once("”\n").map_or(text, |(_, body)| body).trim(), WAIT | CONTINUE)
}

/// Consume only an exact option for this bot's current system card. Ordinary messages,
/// including unquoted text identical to a button, retain normal delivery priority.
pub(crate) fn answer(
    db: &Connection, now: i64, bot: &str, text: &str, reply_to: Option<i64>,
) -> rusqlite::Result<bool> {
    let body = text.split_once("”\n").map_or(text, |(_, body)| body).trim();
    if !matches!(body, WAIT | CONTINUE) { return Ok(false); }
    let Some(mut record) = load(db, bot)?.filter(|r| r.back_ms.is_none() && r.to.is_some()) else { return Ok(false) };
    let Some(reply) = record.card_reply else { return Ok(false) };
    let question: Option<String> = db.query_row(
        "SELECT question FROM bot_cards WHERE reply=?1 AND bot=?2 AND kind='choice' AND state='open'",
        params![reply, bot], |r| r.get(0),
    ).optional()?;
    let Some(question) = question else { return Ok(false) };
    let matches = match reply_to {
        Some(id) => id == reply && text.trim() == body,
        None => super::card_life::clicked(text, &question),
    };
    if !matches { return Ok(false); }
    if !super::card_life::close_choice(db, now, bot, reply, "answered", None)? { return Ok(false); }
    if body == WAIT {
        record.preference = Some(Preference::Wait);
        record.to = None;
    } else {
        record.preference = Some(Preference::Continue);
    }
    store(db, bot, &record)?;
    Ok(true)
}

fn listed(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

pub(super) fn one_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    line.chars().take(200).collect()
}

/// One Needs Attention notice for the person, in the bot's history.
fn notice(ctx: &Ctx<'_>, bot: &str, line: &str) -> rusqlite::Result<()> {
    rules::entry(
        ctx,
        bot,
        "notice",
        line,
        rules::About { code: Some("quota_fallback"), ..rules::About::default() },
        true,
        true,
    )?;
    Ok(())
}

/// Requeues the unanswered outbox task (and any riders) that was typed into `launch` onto `bot`.
/// Returns `Some((task_id, carrier_outbox_id))` when `launch` had an unanswered task, or `None` when
/// no task existed or the newest task already received a reply.
pub(super) fn requeue_outbox_task(
    ctx: &Ctx<'_>,
    bot: &Bot,
    launch: &str,
) -> rusqlite::Result<Option<(i64, Option<i64>)>> {
    let floor: i64 = ctx
        .db
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='floor:'||?1",
            [launch],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let Some(task): Option<i64> = ctx.db.query_row(
        "SELECT max(t.id) FROM journal l JOIN journal t
           ON t.id=l.id OR (t.core_id=l.core_id AND t.address=l.address AND t.created_ms=l.created_ms)
         WHERE l.launch_key=?1 AND t.kind='task' AND t.state!='not_sent' AND t.detail IS NOT 'quota_choice' AND t.text!='' AND t.id>?2
           AND NOT EXISTS (SELECT 1 FROM person_pending p WHERE p.task=t.id AND p.state!='delivered')",
        params![launch, floor],
        |row| row.get(0),
    )? else {
        return Ok(None);
    };
    // A task the agent answered did not fail: it is not typed again.
    let answered: bool = ctx.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM journal WHERE kind='reply' AND detail IS NOT 'quota_choice' AND reply_for=?1 AND id>?2)",
        params![launch, task],
        |row| row.get(0),
    )?;
    if answered {
        return Ok(None);
    }
    let carrier: Option<i64> = ctx
        .db
        .query_row("SELECT id FROM bot_outbox WHERE task=?1 AND bot=?2", params![task, bot.id], |row| row.get(0))
        .optional()?;
    let riders = ctx
        .db
        .prepare("SELECT outbox FROM bot_outbox_rides WHERE task=?1")?
        .query_map([task], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let deliver = rules::seconds(ctx.set.deliver_seconds);
    // Rows go back by cause: merged job wakes and main-bot notes are typed again as themselves, and only quiet
    // tells and SwarmHub notices ride again in front of a later task.
    for rider in riders.iter().filter(|rider| Some(**rider) != carrier) {
        ctx.db.execute(
            "UPDATE bot_outbox SET typed_ms=NULL,task=NULL,retry_after_ms=0,
               state=CASE WHEN cause IN ('outcome','note') THEN 'pending' ELSE 'deferred' END,
               give_up_ms=CASE WHEN cause IN ('outcome','note') THEN max(give_up_ms,?2+?3) ELSE give_up_ms END,
               delivery_receipt=CASE WHEN cause IN ('message','outcome','checkin') THEN 'unsent' END
             WHERE id=?1 AND state='typed'",
            params![rider, ctx.now, deliver],
        )?;
    }
    ctx.db.execute("DELETE FROM bot_outbox_rides WHERE task=?1", [task])?;
    if let Some(row) = carrier {
        ctx.db.execute(
            "UPDATE bot_outbox SET state='pending',task=NULL,typed_ms=NULL,detail=NULL,retry_after_ms=0,
               delivery_receipt=CASE WHEN cause IN ('message','outcome','checkin') THEN 'unsent' END,
               give_up_ms=max(give_up_ms,?2+?3)
             WHERE id=?1 AND state IN ('typing','typed') AND outcome IS NULL
               AND NOT EXISTS (SELECT 1 FROM job_deliveries WHERE outbox=bot_outbox.id)",
            params![row, ctx.now, deliver],
        )?;
    }
    Ok(Some((task, carrier)))
}

/// The task the failed turn was given goes back to pending, so it is typed again on the fallback: the outbox
/// row it was typed for, or the person's own message as a new row. What rode with it waits for the next task
/// again. Gives the journal task.
fn requeue_failed(ctx: &Ctx<'_>, bot: &Bot, launch: Option<&str>) -> rusqlite::Result<Option<i64>> {
    let Some(launch) = launch else { return Ok(None) };
    let Some((task, carrier)) = requeue_outbox_task(ctx, bot, launch)? else { return Ok(None) };
    if carrier.is_none() {
        let already = load(ctx.db, &bot.id)?.is_some_and(|record| record.failed_task == Some(task));
        let text: String = ctx.db.query_row("SELECT text FROM journal WHERE id=?1", [task], |row| row.get(0))?;
        if !already && !text.trim().is_empty() {
            let outbox = rules::post(
                ctx,
                rules::Post {
                    bot: &bot.id,
                    text: &format!("The person's last message, which your earlier model could not answer:\n\n{text}"),
                    cause: "notice",
                    ..rules::Post::default()
                },
            )?;
            // The notice owns one dispatch at a time. Requeueing it unsets
            // bot_outbox.task, so a late reply on a retired attempt cannot win.
            ctx.db.execute(
                "INSERT INTO quota_replays(outbox,original_task)
                 SELECT ?1,t.id FROM journal t JOIN journal l ON l.launch_key=?3
                 WHERE t.id=?2 AND t.task_origin='user' AND t.kind='task'
                   AND (t.parent_bot_id=?4 OR (t.parent_bot_id IS NULL AND t.agent=l.agent))
                   AND (l.parent_bot_id=?4 OR (l.parent_bot_id IS NULL AND l.agent=?5))
                   AND NOT EXISTS(SELECT 1 FROM person_pending p WHERE p.task=t.id AND p.bot IS NOT NULL AND p.bot!=?4)",
                params![outbox, task, launch, bot.id, bot.agent_name],
            )?;
        }
    }
    Ok(Some(task))
}

/// The chat so far, from the journal of the bot's agent: newest kept, oldest dropped first, at most
/// `limit_bytes` in all. Empty when there is nothing to carry.
pub(crate) fn carry_over(db: &Connection, bot: &Bot, limit_bytes: usize) -> String {
    const LEAD: &str = "The chat so far, carried over from your previous session (oldest first; older messages left out):\n\n";
    let skip = load(db, &bot.id).ok().flatten().and_then(|record| record.failed_task).unwrap_or(0);
    let rows: Vec<(String, String)> = db
        .prepare(
            "SELECT kind,text FROM journal WHERE agent=?1 AND id!=?2 AND kind IN ('task','reply') AND text!=''
               AND detail IS NOT 'quota_choice' AND ((kind='task' AND state='sent') OR kind='reply')
             ORDER BY id DESC LIMIT 200",
        )
        .and_then(|mut rows| {
            rows.query_map(params![bot.agent_name, skip], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .unwrap_or_default();
    let Some(mut room) = limit_bytes.checked_sub(LEAD.len()) else { return String::new() };
    let mut kept: Vec<String> = Vec::new();
    for (kind, text) in rows {
        let who = if kind == "reply" { "You" } else { "To you" };
        let entry = format!("{who}: {}\n\n", text.trim());
        if entry.len() <= room {
            room -= entry.len();
            kept.push(entry);
            continue;
        }
        if kept.is_empty() && room > 64 {
            // The newest message alone is too long: its end is kept.
            let head = format!("{who}: …");
            let mut from = entry.len() - (room - head.len());
            while !entry.is_char_boundary(from) {
                from += 1;
            }
            kept.push(format!("{head}{}", entry[from..].trim_start()));
        }
        break;
    }
    if kept.is_empty() {
        return String::new();
    }
    kept.reverse();
    let mut text = format!("{LEAD}{}", kept.concat());
    while text.len() > limit_bytes {
        text.pop();
    }
    text.trim_end().to_owned()
}

/// The carry-over for the first task of a new agent of a bot that switched or went back, when there is one to
/// give: `launch` has had no task yet.
/// A bot moved off the retired Gemini CLI carries its chat over the same way (`retired`).
pub(crate) fn carry_for(db: &Connection, bot: &Bot, launch: &str, room: usize) -> Option<String> {
    if !super::retired::carry_pending(db, &bot.id) {
        load(db, &bot.id).ok().flatten().filter(|record| record.carry)?;
    }
    if rules::newest_task(db, launch, None).ok()?.is_some() {
        return None;
    }
    let limit = room.min(CARRY_LIMIT);
    let boot_todos = super::todo_autotrack::format_open_todos_for_boot(
        db,
        &bot.id,
        crate::history::now(),
        limit.min(super::todo_autotrack::BOOT_TODOS_MAX_BYTES),
    )
    .unwrap_or_default();
    let chat_limit = if boot_todos.is_empty() {
        limit
    } else {
        limit.saturating_sub(boot_todos.len() + 2)
    };
    let chat = carry_over(db, bot, chat_limit);
    let combined = match (chat.is_empty(), boot_todos.is_empty()) {
        (true, true) => String::new(),
        (false, true) => chat,
        (true, false) => boot_todos,
        (false, false) => format!("{chat}\n\n{boot_todos}"),
    };
    Some(combined).filter(|text| !text.is_empty())
}

/// The first task of a new agent: the carry-over, then the task.
pub(crate) fn with_carry(carry: &str, request: &str) -> String {
    format!("{carry}\n\n---\n\n{request}")
}

/// The carry-over was typed.
pub(crate) fn carried(db: &Connection, bot: &str) -> rusqlite::Result<()> {
    super::retired::carried(db, bot)?;
    if let Some(mut record) = load(db, bot)? {
        record.carry = false;
        store(db, bot, &record)?;
    }
    Ok(())
}

const DUE_BACK_RECORDS_SQL: &str =
    "SELECT substr(key,16),value FROM bot_state WHERE key GLOB 'quota_fallback:*'";

const HAS_DUE_BACK_WORK_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key GLOB 'quota_fallback:*')";

const DUE_BACK_BUSY_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM person_pending WHERE bot=?1 AND state='delivering')
         OR EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?1 AND state='typing')
         OR (?3 AND EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?1 AND state='pending')
             AND NOT EXISTS(SELECT 1 FROM person_pending WHERE bot=?1 AND state='pending' AND bot_message=1))
         OR EXISTS(SELECT 1 FROM journal j INDEXED BY journal_agent_activity_time
             WHERE j.agent=?2 AND j.kind IN ('task','reply')
               AND j.detail IS NOT 'quota_choice' AND j.at_ms>?4
               AND NOT EXISTS(SELECT 1 FROM person_pending p WHERE p.task=j.id AND p.bot=?1
                   AND p.state='pending' AND p.bot_message=1))
         OR EXISTS(SELECT 1 FROM bot_outbox o INDEXED BY bot_outbox_typed_by_bot
             JOIN journal t ON t.id=o.task
             WHERE o.bot=?1 AND o.state='typed' AND o.task IS NOT NULL AND o.typed_ms>?5
               AND NOT EXISTS(SELECT 1 FROM journal r INDEXED BY journal_conversation_by_agent
                   WHERE r.agent=t.agent AND r.kind IN ('task','reply') AND r.kind='reply'
                     AND r.detail IS NOT 'quota_choice' AND r.id>t.id))";

/// Fast read-only precheck so callers can skip opening a write transaction when no bot has a
/// quota-fallback record to return or clean up.
pub(crate) fn has_due_back_work(db: &Connection) -> rusqlite::Result<bool> {
    db.prepare_cached(HAS_DUE_BACK_WORK_SQL)?
        .query_row([], |row| row.get(0))
}

/// Once the wait is over and the bot is idle, close the record so its next agent uses the saved model
/// and reads the carry-over. A queued person message can wait for that agent.
/// A provider still out of quota (a later reading) moves `until` instead. Gives the bots that went back.
pub(crate) fn due_back(ctx: &Ctx<'_>, working: &[String]) -> rusqlite::Result<Vec<String>> {
    let now = ctx.now;
    let records = ctx
        .db
        .prepare_cached(DUE_BACK_RECORDS_SQL)?
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let out = out_of_quota(ctx.db, now)?;
    let mut back = Vec::new();
    for (bot_id, json) in records {
        let Ok(mut record) = serde_json::from_str::<Fallback>(&json) else { continue };
        let Some(bot) = super::one(ctx.db, &bot_id)? else {
            ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [key(&bot_id)])?;
            continue;
        };
        if let Some(at) = record.back_ms {
            if now - at >= REPEAT_MS {
                ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [key(&bot_id)])?;
            }
            continue;
        }
        if record.until_ms > now {
            continue;
        }
        // A reading can name a weekly reset: the bot is looked at again within a day.
        if let Some((_, until)) = out.iter().find(|(name, _)| *name == record.provider) {
            record.until_ms = (*until).min(now + MAX_MS);
            store(ctx.db, &bot_id, &record)?;
            continue;
        }
        withdraw_card(ctx, &bot, &record, "The primary quota window has reset.")?;
        let waiting = record.to.is_none();
        // A durable message waiting for primary blocks the outbox. Neither queued item is an
        // active turn, even if the message just arrived. Never interrupt a claimed delivery.
        let busy: bool = working.contains(&bot.id) || ctx.db.prepare_cached(DUE_BACK_BUSY_SQL)?.query_row(
            params![bot.id, bot.agent_name, !waiting, now - IDLE_MS, now - LONG_TURN_MS],
            |row| row.get(0),
        )?;
        if busy {
            continue;
        }
        // What waited while the bot was held gets a fresh delivery window.
        ctx.db.execute(
            "UPDATE bot_outbox SET give_up_ms=max(give_up_ms,?2+?3) WHERE bot=?1 AND state='pending'",
            params![bot.id, now, rules::seconds(ctx.set.deliver_seconds)],
        )?;
        record.back_ms = Some(now);
        record.carry = true;
        record.stop_noticed = false;
        store(ctx.db, &bot_id, &record)?;
        back.push(bot_id);
    }
    Ok(back)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{FallbackModel, Settings, testing};

    /// 2030-03-17 17:46:40 UTC, after anything the journal records with the real clock.
    const NOW: i64 = 1_900_000_000_000;

    fn event(template: &str, text: &str) -> QuotaEvent {
        quota_event(template, text, NOW).unwrap_or_else(|| panic!("a quota event: {text}"))
    }

    #[test]
    fn due_back_and_marked_out_use_indexed_plans_and_precheck() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let db = history.db().unwrap();
        assert!(!has_due_back_work(&db).unwrap());

        for (name, sql) in [
            ("DUE_BACK_RECORDS_SQL", DUE_BACK_RECORDS_SQL),
            ("HAS_DUE_BACK_WORK_SQL", HAS_DUE_BACK_WORK_SQL),
            ("MARKED_OUT_SQL", MARKED_OUT_SQL),
        ] {
            let steps = db
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert!(
                steps.iter().any(|s| s.contains("PRIMARY KEY (key>? AND key<?)")),
                "{name} must range-scan bot_state PRIMARY KEY instead of full table scan: {steps:?}"
            );
        }

        let busy_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {DUE_BACK_BUSY_SQL}"))
            .unwrap()
            .query_map(params!["jarvis-id", "jarvis", true, NOW - IDLE_MS, NOW - LONG_TURN_MS], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            busy_steps.iter().any(|s| s.contains("journal_agent_activity_time")),
            "DUE_BACK_BUSY_SQL must use journal_agent_activity_time: {busy_steps:?}"
        );
        assert!(
            busy_steps.iter().any(|s| s.contains("bot_outbox_typed_by_bot")),
            "DUE_BACK_BUSY_SQL must use bot_outbox_typed_by_bot: {busy_steps:?}"
        );
        assert!(
            !busy_steps.iter().any(|s| s.contains("by_kind")),
            "DUE_BACK_BUSY_SQL must never scan journal by_kind: {busy_steps:?}"
        );

        db.execute(
            "INSERT INTO bot_state(key,value) VALUES('quota_fallback:jarvis-id','{}')",
            [],
        )
        .unwrap();
        assert!(has_due_back_work(&db).unwrap());
    }

    #[test]
    fn a_claude_session_that_needs_credits_is_out_of_quota_until_its_limit_resets() {
        let of = |kind: &str, text: &str| kind_event("swarmhub-claude", kind, text, NOW);
        let credits = of("credits_required", crate::agent::claude_stream::not_started("credits_required")).unwrap();
        assert_eq!((credits.provider.as_str(), credits.until_ms, credits.stated), ("Claude", NOW + DEFAULT_MS, false));
        let stated = of("credits_required", "credits_required: resets in 2h").unwrap();
        assert_eq!((stated.until_ms, stated.stated), (NOW + 120 * MINUTE_MS, true));
        assert_eq!(of("billing_error", "no").unwrap().provider, "Claude");
        assert_eq!(of("server_error", "no"), None);
        assert_eq!(kind_event("swarmhub-codex", "credits_required", "no", NOW), None);
    }

    #[test]
    fn managed_quota_errors_never_disable_a_sibling_or_default() {
        for program in ["codex", "claude", "antigravity", "gemini", "opencode"] {
            let stock = format!("swarmhub-{program}");
            let a = format!("{stock}-123456abcdef");
            let b = format!("{stock}-abcdef123456");
            let error = event(&a, "429 Too Many Requests");
            let out = vec![(error.provider, error.until_ms)];
            assert!(is_out(&out, &a));
            assert!(!is_out(&out, &b));
            assert!(!is_out(&out, &stock));
        }
    }

    #[test]
    fn managed_codex_quota_stays_with_its_template() {
        let fixture = Fixture::new();
        let db = fixture.db();
        let work = "swarmhub-codex-aabbcc112233";
        let other = "swarmhub-codex-112233aabbcc";
        assert_eq!(provider(work), Some("Codex"));
        let event = quota_event(work, "usage limit reached", NOW).unwrap();
        mark_out(&db, &event.provider, event.until_ms, NOW, event.stated).unwrap();
        let out = out_of_quota(&db, NOW).unwrap();
        assert!(is_out(&out, work));
        assert!(!is_out(&out, other));
        assert!(!is_out(&out, "swarmhub-codex"));
    }

    #[test]
    fn gemini_resource_exhausted_is_a_quota_event() {
        let incident = r#"Error: {"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;
        assert_eq!(
            event("swarmhub-antigravity", incident),
            QuotaEvent { provider: "Antigravity".into(), until_ms: NOW + 60 * MINUTE_MS, stated: false }
        );
        let capacity = "You have exhausted your capacity on this model. Your quota will reset after 2h13m.";
        assert_eq!(event("swarmhub-gemini", capacity).until_ms, NOW + (2 * 60 + 13) * MINUTE_MS);
        assert_eq!(event("antigravity", "429 Too Many Requests").provider, "Antigravity");
    }

    #[test]
    fn antigravity_individual_quota_uses_quota_recovery() {
        let message = "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 95h11m7s.";
        assert_eq!(
            event("swarmhub-antigravity", message),
            QuotaEvent { provider: "Antigravity".into(), until_ms: NOW + MAX_MS, stated: true }
        );
    }

    #[test]
    fn claude_usage_limit_with_reset_time_sets_until() {
        assert_eq!(event("swarmhub-claude", "Claude AI usage limit reached|1900010000").until_ms, 1_900_010_000_000);
        let clock = event("swarmhub-claude", "5-hour limit reached ∙ resets 9pm (UTC)");
        assert_eq!(clock.until_ms, 1_900_011_600_000);
        let warsaw = event("swarmhub-claude", "You've hit your limit · resets 10pm (Europe/Warsaw)");
        assert_eq!(warsaw.until_ms, 1_900_011_600_000, "22:00 in Warsaw is 21:00 UTC in March");
        let tomorrow = event("swarmhub-codex", "You've hit your usage limit. Try again at 9:15 AM (UTC).");
        assert_eq!(tomorrow.until_ms, 1_900_000_000_000 + (15 * 60 + 28) * MINUTE_MS + 20_000, "the next 9:15 is tomorrow");
        assert_eq!(event("swarmhub-claude", "Claude usage limit reached.").until_ms, NOW + 60 * MINUTE_MS);
    }

    #[test]
    fn codex_rate_limit_is_a_quota_event() {
        let limit = "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro) or try again in 1 hour 30 minutes.";
        assert_eq!(event("swarmhub-codex", limit), QuotaEvent { provider: "Codex".into(), until_ms: NOW + 90 * MINUTE_MS, stated: true });
        assert_eq!(event("swarmhub-codex", "stream error: Rate limit reached for gpt-6.2-sol. Please try again in 20s.").until_ms, NOW + 20_000);
        assert_eq!(event("swarmhub-opencode", "insufficient_quota: You exceeded your current quota").provider, "OpenCode");
    }

    #[test]
    fn a_sign_in_error_is_not_a_quota_event() {
        for (template, text) in [
            ("swarmhub-antigravity", "You are not logged into Antigravity. Run `agy login` to sign in."),
            ("swarmhub-claude", "Invalid API key · Please run /login"),
            ("swarmhub-codex", "Your access token could not be refreshed. Please log out and sign in again."),
            ("swarmhub-gemini", "Failed to login. Message: Request had invalid authentication credentials."),
        ] {
            assert_eq!(quota_event(template, text, NOW), None, "{text}");
        }
    }

    #[test]
    fn a_crash_mentioning_limit_is_not_a_quota_event() {
        for text in [
            "thread 'main' panicked at src/main.rs:12:5: memory limit exceeded",
            "Error: context window limit reached; start a new session",
            "ulimit: open files limit too low (4290 needed)",
            "Request failed with status 500: internal error (limit 429 ms)",
        ] {
            for template in ["swarmhub-antigravity", "swarmhub-claude", "swarmhub-codex", "swarmhub-gemini", "swarmhub-opencode"] {
                assert_eq!(quota_event(template, text, NOW), None, "{template}: {text}");
            }
        }
        assert_eq!(quota_event("custom", "RESOURCE_EXHAUSTED", NOW), None, "an unknown program has no table");
    }

    /// A Gemini bot on Antigravity with a session that was given an outbox task.
    struct Fixture {
        _scratch: tempfile::TempDir,
        history: crate::History,
        set: Settings,
        key: String,
    }

    impl Fixture {
        fn new() -> Self {
            let (scratch, history) = testing::journal(&["Main", "Gem"]);
            let gem = testing::bot(&history, "Gem");
            super::super::register(
                &history.db().unwrap(),
                &super::super::Registration {
                    id: gem.id.clone(),
                    template: Some("swarmhub-antigravity".into()),
                    model: Some("gemini-3-pro".into()),
                    ..Default::default()
                },
                1_000,
            )
            .unwrap()
            .unwrap();
            let key = testing::session(&history, "Gem", "t7");
            let set = Settings {
                timezone: "UTC".into(),
                fallback_models: vec![FallbackModel {
                    template: "swarmhub-codex".into(),
                    model: "gpt-6.2-sol".into(),
                }],
                ..Settings::default()
            };
            Self { _scratch: scratch, history, set, key }
        }

        /// A connection of its own: `History::db` is one shared connection.
        fn db(&self) -> Connection {
            crate::history::connection(self.history.file()).unwrap()
        }

        fn bot(&self) -> Bot {
            testing::bot(&self.history, "Gem")
        }

        fn at<T>(&self, now: i64, work: impl FnOnce(&Ctx<'_>) -> rusqlite::Result<T>) -> T {
            testing::at(&self.history, now, &self.set, work)
        }

        fn quota(&self, now: i64, template: &str) -> Decision {
            self.quota_with(now, template, &self.key)
        }

        /// A quota error reported by the agent of `launch`.
        fn quota_with(&self, now: i64, template: &str, launch: &str) -> Decision {
            let bot = self.bot();
            let event = quota_event(template, "RESOURCE_EXHAUSTED: quota exceeded", now)
                .or_else(|| quota_event(template, "usage limit reached", now))
                .unwrap();
            self.at(now, |ctx| on_quota(ctx, &bot, Some(launch), &event, "RESOURCE_EXHAUSTED"))
        }

        /// The bots that go back now, none of whose agents is working.
        fn back(&self, now: i64) -> Vec<String> {
            self.at(now, |ctx| due_back(ctx, &[]))
        }

        fn reply(&self, text: &str) {
            crate::history::publish_reply(self.history.file(), &self.key, "Agent", text, None).unwrap();
        }

        fn notices(&self) -> Vec<String> {
            self.db()
                .prepare("SELECT text FROM bot_history WHERE code='quota_fallback' ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        }

        /// A task typed for an outbox row into the session, as the desk does.
        fn typed(&self, text: &str, at: i64) -> i64 {
            let db = self.db();
            db.execute(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                 SELECT core_id,address,created_ms,agent,'task','sent',?2,?3 FROM journal WHERE launch_key=?1",
                params![self.key, text, at],
            )
            .unwrap();
            let task = db.last_insert_rowid();
            db.execute(
                "INSERT INTO bot_outbox(bot,text,cause,state,created_ms,give_up_ms,typed_ms,task)
                 VALUES(?1,?2,'notice','typed',?3,?3+600000,?3,?4)",
                params![self.bot().id, text, at, task],
            )
            .unwrap();
            db.last_insert_rowid()
        }
    }

    impl Fixture {
        fn account(&self, program: &str, id: &str, credential: Option<&str>) -> String {
            let home = self._scratch.path().join(id);
            if let Some(file) = credential {
                let path = home.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "{}").unwrap();
            }
            let prefix = if program == "antigravity" { "agy" } else { program };
            let template = format!("swarmhub-{prefix}-{id}");
            self.db().execute("INSERT INTO ai_accounts(id,program,label,template_name,cred_dir,created_ms)
                VALUES(?1,?2,?3,?4,?5,1)", params![id, program, format!("Work {id}"), template, home.to_str()]).unwrap();
            template
        }

        fn cards(&self) -> Vec<serde_json::Value> {
            super::super::card_life::feed(&self.db(), NOW).unwrap()
        }
    }

    #[test]
    fn managed_sibling_before_fleet_preserves_model_and_skips_failed_accounts() {
        for (program, file) in [
            ("codex", "auth.json"), ("claude", ".credentials.json"),
            ("gemini", ".gemini/oauth_creds.json"), ("opencode", "opencode/auth.json"),
            ("antigravity", ".gemini/antigravity-cli/antigravity-oauth-token"),
        ] {
            let mut f = Fixture::new();
            f.set.fallback_models = vec![FallbackModel { template: "swarmhub-claude".into(), model: "haiku".into() }];
            let primary = f.account(program, "111111111111", Some(file));
            f.account(program, "222222222222", None);
            let spare = f.account(program, "333333333333", Some(file));
            let db = f.db();
            db.execute("UPDATE bots SET template=?1,model='original' WHERE id=?2", params![primary, f.bot().id]).unwrap();
            assert_eq!(f.quota(NOW, &primary), Decision::Switched(Target { template: spare.clone(), model: "original".into() }));
            assert_eq!(f.cards().len(), 1);
            let key = testing::session(&f.history, "Gem", "t9");
            assert_eq!(f.quota_with(NOW + SWITCH_GAP_MS, &spare, &key),
                Decision::Switched(Target { template: "swarmhub-claude".into(), model: "haiku".into() }));
            let cards = f.cards();
            assert_eq!(cards.len(), 2);
            let old = cards.iter().find(|c| c["state"] == "withdrawn").unwrap();
            assert!(old["question"].as_str().unwrap().contains("Work 333333333333"));
            let current = cards.iter().find(|c| c["state"] == "open").unwrap();
            assert!(current["question"].as_str().unwrap().contains("Keep working on Claude?"));
            assert_eq!(f.bot().template, primary);
        }
    }

    #[test]
    fn antigravity_group_exhaustion_only_skips_the_matching_model() {
        let f = Fixture::new();
        let spare = f.account("antigravity", "123456abcdef", Some(".gemini/antigravity-cli/antigravity-oauth-token"));
        let db = f.db();
        db.execute("INSERT INTO codex_quota(core_id,account_id,reading) VALUES('core','group',?1)",
            [serde_json::json!({"template":spare,"provider":"Antigravity Gemini","updated_ms":NOW,
                "primary":{"used_percent":100,"resets_at":NOW/1000+3600}}).to_string()]).unwrap();
        assert!(!crate::ai_quota::group_exhausted(&db, &spare, "claude-opus", NOW).unwrap());
        assert_eq!(f.quota(NOW, "swarmhub-antigravity"),
            Decision::Switched(Target { template: "swarmhub-codex".into(), model: "gpt-6.2-sol".into() }));
    }

    #[test]
    fn full_codex_sibling_and_missing_managed_fallback_are_skipped() {
        let mut f = Fixture::new();
        let spare = f.account("codex", "111111111111", Some("auth.json"));
        crate::ai_quota::save_codex_for_template(f.history.file(), "core", &serde_json::json!({
            "accountId":"A","rateLimits":{"primary":{"usedPercent":100,"resetsAt":NOW/1000+3600}}
        }), Some(&spare)).unwrap();
        f.set.fallback_models = vec![
            FallbackModel { template: "swarmhub-claude-999999999999".into(), model: "haiku".into() },
            FallbackModel { template: "swarmhub-antigravity".into(), model: "gemini".into() },
        ];
        f.db().execute("UPDATE bots SET template='swarmhub-codex' WHERE id=?1", [f.bot().id]).unwrap();
        assert_eq!(f.quota(NOW, "swarmhub-codex"),
            Decision::Switched(Target { template: "swarmhub-antigravity".into(), model: "gemini".into() }));
    }

    #[test]
    fn quota_card_is_one_chat_reply_and_withdrawn_even_if_still_busy() {
        let f = Fixture::new();
        let bot = f.bot();
        f.reply("The previous task is complete.");
        f.quota(NOW, &bot.template);
        assert_eq!(f.quota(NOW+1, &bot.template), Decision::Held);
        let cards = f.cards();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["state"], "open");
        let text: String = f.db().query_row(
            "SELECT j.text FROM bot_history h JOIN journal j ON j.id=h.journal
             WHERE h.kind='said' AND h.bot=?1 AND j.id=?2 AND h.text=j.text",
            params![bot.id, cards[0]["journal"].as_i64()], |r| r.get(0)).unwrap();
        assert!(text.contains("Codex") && text.contains("Antigravity"));
        assert_eq!(super::super::card_defaults::asked(&text)[0].recommended.as_deref(), Some(CONTINUE));
        assert!(!carry_over(&f.db(), &bot, CARRY_LIMIT).contains("recommended:"));
        let reset = NOW + DEFAULT_MS;
        assert!(f.at(reset, |ctx| due_back(ctx, std::slice::from_ref(&bot.id))).is_empty());
        assert_eq!(f.cards()[0]["state"], "withdrawn");
        assert_eq!(f.back(reset+1), [bot.id]);
        assert_eq!(f.cards()[0]["state"], "withdrawn");
    }

    #[test]
    fn changing_fallback_replaces_the_card_and_rejects_the_old_choice() {
        let mut f = Fixture::new();
        f.set.fallback_models.push(FallbackModel { template: "swarmhub-claude".into(), model: "sonnet".into() });
        let bot = f.bot();
        f.quota(NOW, &bot.template);
        let first = &f.cards()[0];
        let old = first["journal"].as_i64().unwrap();
        let question = first["question"].as_str().unwrap();
        assert!(question.contains("Codex"));

        let launch = testing::session(&f.history, "Gem", "t8");
        let at = NOW + SWITCH_GAP_MS;
        f.quota_with(at, "swarmhub-codex", &launch);
        let cards = f.cards();
        assert_eq!(cards.len(), 2);
        assert_eq!(cards.iter().find(|c| c["journal"] == old).unwrap()["state"], "withdrawn");
        let second = cards.iter().find(|c| c["state"] == "open").unwrap();
        assert!(second["question"].as_str().unwrap().contains("Claude"));
        let db = f.db();
        assert!(!answer(&db, at, &bot.id, CONTINUE, Some(old)).unwrap());
        let stale = format!("In reply to “Gem: {question}”\n{CONTINUE}");
        assert!(!answer(&db, at, &bot.id, &stale, None).unwrap());
        assert!(answer(&db, at, &bot.id, CONTINUE, second["journal"].as_i64()).unwrap());
    }

    #[test]
    fn legacy_quota_scan_ignores_other_reply_targets_and_attachments() {
        let f = Fixture::new();
        let bot = f.bot();
        f.reply("Another reply");
        let db = f.db();
        let other: i64 = db.query_row("SELECT id FROM journal WHERE kind='reply'", [], |r| r.get(0)).unwrap();
        f.quota(NOW, &bot.template);
        let question = f.cards()[0]["question"].as_str().unwrap().to_owned();
        let text = format!("In reply to “Gem: {question}”\n{WAIT}");
        for reply in [Some(other), None] {
            db.execute("INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,in_reply_to)
                SELECT core_id,address,created_ms,agent,'task','sent',?2,?3,?4 FROM journal WHERE launch_key=?1",
                params![f.key, text, NOW+1, reply]).unwrap();
            if reply.is_none() {
                db.execute("INSERT INTO direct_task_files(task_id,name,data) VALUES(?1,'note.txt',X'41')",
                    [db.last_insert_rowid()]).unwrap();
            }
        }
        assert_eq!(f.at(NOW+2, super::super::card_life::evaluate), 0);
        assert_eq!(f.cards()[0]["state"], "open");
        assert_eq!(active(&db, &bot.id).unwrap().preference, None);
    }

    #[test]
    fn quoted_wait_is_scoped_to_one_window_and_never_relaunches_on_another_error() {
        let f = Fixture::new();
        let bot = f.bot();
        f.quota(NOW, &bot.template);
        let question = f.cards()[0]["question"].as_str().unwrap().to_owned();
        let db = f.db();
        assert!(!answer(&db, NOW, &bot.id, WAIT, None).unwrap());
        assert!(!answer(&db, NOW, &bot.id, WAIT, Some(-1)).unwrap());
        let key = testing::session(&f.history, "Gem", "t9");
        db.execute("INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
            SELECT core_id,address,created_ms,agent,'task','sent',?2,?3 FROM journal WHERE launch_key=?1",
            params![key, format!("Standing instructions for this whole conversation:\nBe brief.\n\nMy first message:\nIn reply to “Gem: {question}”\n{WAIT}"), NOW+1]).unwrap();
        assert_eq!(f.at(NOW+2, super::super::card_life::evaluate), 1);
        assert!(held(&db, &bot.id));
        assert_eq!(f.cards()[0]["state"], "answered");
        assert_eq!(f.quota_with(NOW + SWITCH_GAP_MS, "swarmhub-codex", &key), Decision::Held);
        assert!(held(&db, &bot.id));
        assert_eq!(f.back(NOW+DEFAULT_MS), [bot.id.clone()]);
        assert!(f.bot().fallback);
        assert!(!held(&db, &bot.id));
    }

    #[test]
    fn primary_recovery_unblocks_person_ahead_of_pending_outbox_without_interrupting_delivery() {
        let f = Fixture::new();
        let bot = f.bot();
        let row = f.typed("Retry this later", NOW-1000);
        f.quota(NOW, &bot.template);
        let task = crate::bot_messages::admit(&f.history, &bot.id, serde_json::from_value(
            serde_json::json!({"client_message_id":"first","text":"Person first"})
        ).unwrap(), &[]).unwrap();
        let db = f.db();
        let reset = NOW + DEFAULT_MS;
        db.execute("UPDATE person_pending SET state='delivering' WHERE task=?1", [task]).unwrap();
        assert!(f.back(reset).is_empty(), "person delivery is in progress");
        db.execute("UPDATE person_pending SET state='pending' WHERE task=?1", [task]).unwrap();
        db.execute("UPDATE bot_outbox SET state='typing' WHERE id=?1", [row]).unwrap();
        assert!(f.back(reset + 1).is_empty(), "outbox delivery is in progress");
        db.execute("UPDATE bot_outbox SET state='pending' WHERE id=?1", [row]).unwrap();
        db.execute("UPDATE journal SET at_ms=?1 WHERE id=?2", params![reset + 1, task]).unwrap();
        assert_eq!(f.back(reset + 2), [bot.id]);
        assert_eq!(crate::History::pending_person_messages(&db).unwrap()[0].task, task);
        assert!(db.query_row("SELECT state='pending' FROM bot_outbox WHERE id=?1", [row], |r| r.get::<_, bool>(0)).unwrap());
    }

    #[test]
    fn direct_choice_receipt_is_idempotent_and_preserves_pending_person_message() {
        for option in [WAIT, CONTINUE] {
            let f = Fixture::new();
            let bot = f.bot();
            f.quota(NOW, &bot.template);
            let reply = f.cards()[0]["journal"].as_i64().unwrap();
            let submit = |body| crate::bot_messages::admit(&f.history, &bot.id,
                serde_json::from_value(body).unwrap(), &[]).unwrap();
            let first = submit(serde_json::json!({"client_message_id":"first","text":"Keep this queued"}));
            let click = serde_json::json!({"client_message_id":"click","text":option,
                "reply_to":{"core":"core","id":reply}});
            let task = submit(click.clone());
            assert_eq!(submit(click), task);
            assert_eq!(f.cards()[0]["state"], "answered");
            assert_eq!(held(&f.db(), &bot.id), option == WAIT);
            assert_eq!(active(&f.db(), &bot.id).is_some(), option == CONTINUE);
            let queue = crate::History::pending_person_messages(&f.db()).unwrap();
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].task, first);
            assert!(f.bot().fallback);
        }
    }

    impl Fixture {
        fn failed_user(&self) -> (i64, i64) {
            let db = self.db();
            let bot = self.bot();
            let task = crate::bot_messages::admit(&self.history, &bot.id, serde_json::from_value(
                serde_json::json!({"client_message_id":"original","text":"Which checks passed?"})
            ).unwrap(), &[]).unwrap();
            db.execute("UPDATE person_pending SET state='delivered' WHERE task=?1", [task]).unwrap();
            db.execute("UPDATE journal SET state='sent',core_id='core',address='t7',created_ms=42 WHERE id=?1", [task]).unwrap();
            assert!(matches!(self.quota(NOW, &bot.template), Decision::Switched(_)));
            let outbox = db.query_row("SELECT id FROM bot_outbox WHERE cause='notice' AND state='pending'",
                [], |r| r.get(0)).unwrap();
            (task, outbox)
        }

        // A warm first send reuses the launch row. A subsequent send has a
        // separate task on the same terminal incarnation.
        fn dispatch_replay(&self, outbox: i64, address: &str, warm: bool) -> (String, i64) {
            let key = testing::session(&self.history, "Gem", address);
            let db = self.db();
            let dispatch: i64 = if warm {
                db.query_row("UPDATE journal SET task_origin='system',text=(SELECT text FROM bot_outbox WHERE id=?2)
                    WHERE launch_key=?1 RETURNING id", params![key, outbox], |r| r.get(0)).unwrap()
            } else {
                db.query_row("INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
                    SELECT core_id,address,created_ms,agent,'task','sent',(SELECT text FROM bot_outbox WHERE id=?2),?3,'system'
                    FROM journal WHERE launch_key=?1 RETURNING id", params![key, outbox, NOW+1], |r| r.get(0)).unwrap()
            };
            assert_eq!(db.execute("UPDATE bot_outbox SET state='typed',task=?1 WHERE id=?2 AND state='pending'",
                params![dispatch, outbox]).unwrap(), 1);
            self.history.set_active_task_from_journal(&key, dispatch).unwrap();
            (key, dispatch)
        }

        fn attribution(&self, task: i64) -> (Vec<i64>, Vec<i64>) {
            let db = self.db();
            let ids = |sql| db.prepare(sql).unwrap().query_map([task], |r| r.get(0)).unwrap()
                .collect::<rusqlite::Result<Vec<i64>>>().unwrap();
            (ids("SELECT reply_id FROM journal_reply_links WHERE task_id=?1"),
             ids("SELECT reply FROM task_reply_receipts WHERE task=?1"))
        }
    }

    #[test]
    fn quota_replay_links_only_the_codex_answer_on_either_dispatch_shape() {
        for warm in [true, false] {
            let f = Fixture::new();
            let (original, outbox) = f.failed_user();
            let (key, dispatch) = f.dispatch_replay(outbox, if warm { "t820" } else { "t826" }, warm);
            let card = f.cards()[0]["journal"].as_i64().unwrap();
            let choice = crate::bot_messages::admit(&f.history, &f.bot().id, serde_json::from_value(
                serde_json::json!({"client_message_id":"choice","text":CONTINUE,"reply_to":{"core":"core","id":card}})
            ).unwrap(), &[]).unwrap();
            assert_eq!(f.attribution(original), (vec![], vec![]));
            // Exercise the keyed Stop path, including WAL capture and duplicate delivery.
            for _ in 0..2 {
                crate::history::publish_reply(f.history.file(), &key, "Codex", "Checks passed.", Some("codex:answer")).unwrap();
            }
            let reply: i64 = f.db().query_row("SELECT id FROM journal WHERE reply_for=?1 AND reply_to_id=?2
                AND event_key='codex:answer'", params![key, original], |r| r.get(0)).unwrap();
            assert_eq!(f.attribution(original), (vec![reply], vec![reply]));
            assert_eq!(f.attribution(choice), (vec![], vec![]));
            assert_eq!(f.attribution(dispatch), (vec![], vec![]));
        }
    }

    #[test]
    fn quota_replay_failure_retry_and_cancellation_never_infer_an_answer() {
        let f = Fixture::new();
        let bot = f.bot();
        let (original, outbox) = f.failed_user();
        let (key, _) = f.dispatch_replay(outbox, "t820", true);
        let db = f.db();
        let publish = |launch, source, text| {
            crate::history::publish_reply(f.history.file(), launch, source, text, None).unwrap();
            assert_eq!(f.attribution(original), (vec![], vec![]));
        };
        publish(&key, "quota_choice", "Keep working?");
        f.at(NOW+2, |ctx| requeue_outbox_task(ctx, &bot, &key)).unwrap();
        let (retry, dispatch) = f.dispatch_replay(outbox, "t826", false);
        publish(&key, "Codex", "Late on retired attempt");
        for (source, text) in [("fast_desk","Working"), ("Codex","  "), (crate::helpers::STOPPED_SOURCE,"Partial"),
            (crate::helpers::CLOSED_SOURCE,"Closed"), ("Codex","[reply-to:99999] Other task")]
        {
            f.history.set_active_task_from_journal(&retry, dispatch).unwrap();
            publish(&retry, source, text);
        }
        // Neither the old dispatch tag nor a failed send authorizes a receipt.
        let old_tag = format!("[reply-to:{dispatch}] Different turn");
        crate::history::publish_reply(f.history.file(), &retry, "Codex", &old_tag, Some("codex:later")).unwrap();
        assert_eq!(f.attribution(original), (vec![], vec![]));
        f.history.set_active_task_from_journal(&retry, dispatch).unwrap();
        db.execute("UPDATE bot_outbox SET state='failed' WHERE id=?1", [outbox]).unwrap();
        publish(&retry, "Codex", "Late after failure");
        db.execute("UPDATE bot_outbox SET state='typed' WHERE id=?1", [outbox]).unwrap();
        f.history.set_active_task_from_journal(&retry, dispatch).unwrap();
        f.at(NOW+3, |ctx| rules::floor(ctx, &retry));
        publish(&retry, "Codex", "Late after stop");
        let unrelated = testing::session(&f.history, "Gem", "t999");
        publish(&unrelated, "Codex", "Another turn");
    }

    #[test]
    fn quota_replay_success_after_retry_keeps_the_original_user_identity() {
        let f = Fixture::new();
        let bot = f.bot();
        let (original, outbox) = f.failed_user();
        let (key, _) = f.dispatch_replay(outbox, "t820", true);
        f.at(NOW+2, |ctx| requeue_outbox_task(ctx, &bot, &key)).unwrap();
        let (retry, _) = f.dispatch_replay(outbox, "t826", false);
        assert_eq!(f.attribution(original), (vec![], vec![]));
        crate::history::publish_reply(f.history.file(), &retry, "Codex", "Done", None).unwrap();
        let reply = f.db().query_row("SELECT id FROM journal WHERE reply_for=?1", [retry], |r| r.get::<_,i64>(0)).unwrap();
        assert_eq!(f.attribution(original), (vec![reply], vec![reply]));
    }

    #[test]
    fn a_quota_error_relaunches_on_the_fallback_with_carry_over_and_redelivers_the_failed_task() {
        let f = Fixture::new();
        crate::history::publish_reply(f.history.file(), &f.key, "Antigravity CLI", "The parser is half done.", None).unwrap();
        let row = f.typed("Finish the parser and run the tests.", NOW - 1_000);
        assert_eq!(
            f.quota(NOW, "swarmhub-antigravity"),
            Decision::Switched(Target { template: "swarmhub-codex".into(), model: "gpt-6.2-sol".into() })
        );
        let db = f.db();
        let bot = f.bot();
        assert_eq!((bot.template.as_str(), bot.model.as_str()), ("swarmhub-antigravity", "gemini-3-pro"), "saved model unchanged");
        let launched = launch_as(&db, &bot);
        assert_eq!((launched.template.as_str(), launched.model.as_str()), ("swarmhub-codex", "gpt-6.2-sol"));
        let (state, task): (String, Option<i64>) = db
            .query_row("SELECT state,task FROM bot_outbox WHERE id=?1", [row], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!((state.as_str(), task), ("pending", None), "the failed task is typed again");
        assert_eq!(f.notices(), ["Gem is on Codex gpt-6.2-sol until Antigravity's quota resets (17 Mar 18:46)."]);

        // The fallback's new agent: its first task is the carry-over, then the task.
        let fresh = testing::session(&f.history, "Gem", "t8");
        let fresh: String = db
            .query_row("SELECT launch_key FROM journal WHERE launch_key=?1", [&fresh], |r| r.get(0))
            .unwrap();
        db.execute("UPDATE journal SET text='' WHERE launch_key=?1", [&fresh]).unwrap();
        let carry = carry_for(&db, &bot, &fresh, 16_384).expect("a carry-over");
        assert!(carry.len() <= CARRY_LIMIT);
        assert!(carry.contains("You: The parser is half done."), "{carry}");
        assert!(!carry.contains("Finish the parser"), "the failed task is typed once, after the carry-over");
        let first = with_carry(&carry, "Finish the parser and run the tests.");
        assert!(first.find("The parser is half done").unwrap() < first.find("Finish the parser").unwrap());
        carried(&db, &bot.id).unwrap();
        assert_eq!(carry_for(&db, &bot, &fresh, 16_384), None, "carried once");
    }

    #[test]
    fn the_carry_over_keeps_the_newest_within_its_limit() {
        let f = Fixture::new();
        for n in 0..40 {
            f.typed(&format!("Message {n}: {}", "x".repeat(400)), NOW - 100_000 + n);
        }
        let carry = carry_over(&f.db(), &f.bot(), CARRY_LIMIT);
        assert!(carry.len() <= CARRY_LIMIT && carry.len() > CARRY_LIMIT - 600, "{}", carry.len());
        assert!(carry.contains("Message 39") && !carry.contains("Message 0:"), "oldest dropped first");
    }

    #[test]
    fn the_bot_goes_back_after_until_when_idle() {
        let f = Fixture::new();
        f.quota(NOW, "swarmhub-antigravity");
        let until = NOW + 60 * MINUTE_MS;
        let db = f.db();
        db.execute("UPDATE bot_outbox SET state='typed'", []).unwrap();
        assert!(f.back(until - 1).is_empty(), "not before until");
        assert_eq!(f.back(until + 1), [f.bot().id]);
        assert_eq!(active(&db, &f.bot().id), None);
        assert_eq!(launch_as(&db, &f.bot()).template, "swarmhub-antigravity");
        assert!(load(&db, &f.bot().id).unwrap().unwrap().carry, "the saved model's agent reads the carry-over too");
        assert!(f.back(until + 2).is_empty(), "once");
    }

    #[test]
    fn goes_back_waits_while_busy() {
        let f = Fixture::new();
        f.quota(NOW, "swarmhub-antigravity");
        let until = NOW + 60 * MINUTE_MS;
        let db = f.db();
        db.execute(
            "INSERT INTO bot_outbox(bot,text,cause,state,created_ms,give_up_ms) VALUES(?1,'Next','notice','pending',?2,?2+600000)",
            params![f.bot().id, until],
        )
        .unwrap();
        assert!(f.back(until + 1).is_empty(), "a row waits for the fallback");
        db.execute("UPDATE bot_outbox SET state='typed'", []).unwrap();
        f.typed("A turn on the fallback", until - 5 * MINUTE_MS);
        db.execute("UPDATE bot_outbox SET state='typed'", []).unwrap();
        f.reply("Done on the fallback.");
        assert!(f.back(until + 1).is_empty(), "a turn less than 10 minutes ago");
        assert_eq!(f.back(until + 5 * MINUTE_MS + 1), [f.bot().id]);
    }

    #[test]
    fn a_repeat_within_the_hour_doubles_until_up_to_24h() {
        let f = Fixture::new();
        let db = f.db();
        let mut now = NOW;
        let mut expected = 60 * MINUTE_MS;
        for strike in 1..=7 {
            assert!(matches!(f.quota_with(now, "swarmhub-antigravity", &format!("strike-{strike}")), Decision::Switched(_)), "strike {strike}");
            let record = active(&db, &f.bot().id).unwrap();
            assert_eq!((record.strikes, record.until_ms - now), (strike, expected), "strike {strike}");
            db.execute("UPDATE bot_outbox SET state='typed'", []).unwrap();
            db.execute("DELETE FROM bot_state WHERE key LIKE 'quota_out:%'", []).unwrap();
            now = record.until_ms + 1;
            assert_eq!(f.back(now).len(), 1);
            now += 30 * MINUTE_MS;
            expected = (expected * 2).min(24 * 60 * MINUTE_MS);
        }
        // A quota error more than an hour after going back starts over.
        db.execute("UPDATE bot_outbox SET state='typed'", []).unwrap();
        db.execute("DELETE FROM bot_state WHERE key LIKE 'quota_out:%'", []).unwrap();
        now += 31 * MINUTE_MS;
        f.quota_with(now, "swarmhub-antigravity", "later");
        assert_eq!(active(&db, &f.bot().id).unwrap().strikes, 1);
    }

    #[test]
    fn every_fallback_out_of_quota_stops_with_one_notice() {
        let f = Fixture::new();
        let db = f.db();
        mark_out(&db, "Codex", NOW + 30 * MINUTE_MS, NOW, true).unwrap();
        assert_eq!(f.quota(NOW, "swarmhub-antigravity"), Decision::Stopped);
        assert!(held(&db, &f.bot().id) && active(&db, &f.bot().id).is_none());
        assert_eq!(launch_as(&db, &f.bot()).template, "swarmhub-antigravity", "no relaunch on a fallback");
        for later in 1..5 {
            assert_eq!(f.quota(NOW + later * 20_000, "swarmhub-antigravity"), Decision::Held);
        }
        assert_eq!(f.notices(), ["Gem can't work: Antigravity and Codex are out of quota until 17 Mar 18:16."]);
        // Exactly one row is typed again, however often the error is seen.
        let pending: i64 = db.query_row("SELECT count(*) FROM bot_outbox WHERE state='pending'", [], |r| r.get(0)).unwrap();
        assert!(pending <= 1);
    }

    #[test]
    fn at_most_one_switch_per_bot_per_ten_minutes() {
        let mut f = Fixture::new();
        f.set.fallback_models.push(FallbackModel { template: "swarmhub-claude".into(), model: "sonnet".into() });
        assert!(matches!(f.quota(NOW, "swarmhub-antigravity"), Decision::Switched(_)));
        // The fallback runs out five minutes later: no second switch yet.
        assert_eq!(f.quota_with(NOW + 5 * MINUTE_MS, "swarmhub-codex", "codex-launch"), Decision::Held);
        let db = f.db();
        assert_eq!(active(&db, &f.bot().id).unwrap().to.unwrap().template, "swarmhub-codex");
        assert_eq!(
            f.quota_with(NOW + 11 * MINUTE_MS, "swarmhub-codex", "codex-launch"),
            Decision::Switched(Target { template: "swarmhub-claude".into(), model: "sonnet".into() })
        );
        let record = active(&db, &f.bot().id).unwrap();
        assert_eq!((record.provider.as_str(), record.since_ms), ("Antigravity", NOW), "still waiting for Antigravity");
        assert_eq!(f.notices().len(), 2, "one notice per switch");
    }

    #[test]
    fn a_bot_with_fallback_off_is_left_alone() {
        let f = Fixture::new();
        f.account("antigravity", "123456abcdef", Some(".gemini/antigravity-cli/antigravity-oauth-token"));
        let db = f.db();
        let registration = super::super::Registration { id: f.bot().id, fallback: Some(false), ..Default::default() };
        super::super::register(&db, &registration, 2_000).unwrap().unwrap();
        assert!(!f.bot().fallback);
        let row = f.typed("A task", NOW - 1_000);
        assert_eq!(f.quota(NOW, "swarmhub-antigravity"), Decision::LeftAlone);
        assert_eq!(load(&db, &f.bot().id).unwrap(), None);
        assert!(f.notices().is_empty());
        assert!(f.cards().is_empty());
        let state: String = db.query_row("SELECT state FROM bot_outbox WHERE id=?1", [row], |r| r.get(0)).unwrap();
        assert_eq!(state, "typed");
        assert_eq!(out_of_quota(&db, NOW).unwrap(), [("Antigravity".to_owned(), NOW + 60 * MINUTE_MS)], "others still skip it");
    }

    #[test]
    fn a_multibyte_carry_over_is_cut_on_a_character() {
        let f = Fixture::new();
        // Both kinds of entry: their prefixes ("To you: ", "You: ") differ in length by an odd number of bytes.
        f.typed(&"ą".repeat(5_000), NOW);
        let carry = carry_over(&f.db(), &f.bot(), CARRY_LIMIT);
        assert!(carry.len() <= CARRY_LIMIT && carry.contains("ąąą"));
        f.reply(&"ą".repeat(5_000));
        let carry = carry_over(&f.db(), &f.bot(), CARRY_LIMIT);
        assert!(carry.len() <= CARRY_LIMIT, "{}", carry.len());
        assert!(carry.contains("ąąą") && carry.len() > CARRY_LIMIT / 2, "the newest message's end is kept");
    }

    #[test]
    fn going_back_waits_for_a_long_turn_on_the_fallback() {
        let f = Fixture::new();
        f.quota(NOW, "swarmhub-antigravity");
        let until = NOW + 60 * MINUTE_MS;
        f.db().execute("UPDATE bot_outbox SET state='typed'", []).unwrap();
        f.typed("A long job on the fallback", NOW + 5 * MINUTE_MS);
        assert!(f.back(until + 1).is_empty(), "the typed task has no reply yet");
        f.reply("The long job is done.");
        let bot = f.bot().id;
        assert!(f.at(until + 1, |ctx| due_back(ctx, std::slice::from_ref(&bot))).is_empty(), "its agent is working");
        assert_eq!(f.back(until + 2), [bot]);
    }

    #[test]
    fn a_lasting_error_does_not_keep_its_provider_out() {
        let f = Fixture::new();
        let db = f.db();
        let registration = super::super::Registration { id: f.bot().id, fallback: Some(false), ..Default::default() };
        super::super::register(&db, &registration, 2_000).unwrap().unwrap();
        let out = || out_of_quota(&f.db(), NOW).unwrap();
        f.quota_with(NOW, "swarmhub-antigravity", "l1");
        assert_eq!(out(), [("Antigravity".to_owned(), NOW + 60 * MINUTE_MS)]);
        // The same agent still shows its error on every look: counted once.
        f.quota_with(NOW + 30 * MINUTE_MS, "swarmhub-antigravity", "l1");
        // Another agent's error without a reset time does not move the mark either.
        f.quota_with(NOW + 40 * MINUTE_MS, "swarmhub-antigravity", "l2");
        assert_eq!(out(), [("Antigravity".to_owned(), NOW + 60 * MINUTE_MS)]);
        // A reset time the provider states does.
        let stated = quota_event("swarmhub-antigravity", "RESOURCE_EXHAUSTED. Your quota will reset after 3h.", NOW).unwrap();
        let bot = f.bot();
        f.at(NOW, |ctx| on_quota(ctx, &bot, Some("l3"), &stated, "x"));
        assert_eq!(out(), [("Antigravity".to_owned(), NOW + 180 * MINUTE_MS)]);
    }

    #[test]
    fn a_requeue_puts_merged_rows_back_by_cause() {
        let f = Fixture::new();
        let carrier = f.typed("[From SwarmHub] Job wake 0: the job job-0 succeeded (exit 0).", NOW - 1_000);
        let db = f.db();
        let task: i64 = db.query_row("SELECT task FROM bot_outbox WHERE id=?1", [carrier], |r| r.get(0)).unwrap();
        let ride = |cause: &str, text: &str| -> i64 {
            db.execute(
                "INSERT INTO bot_outbox(bot,text,cause,state,created_ms,give_up_ms,typed_ms)
                 VALUES(?1,?2,?3,'typed',?4,?4+600000,?4)",
                params![f.bot().id, text, cause, NOW - 1_000],
            )
            .unwrap();
            let row = db.last_insert_rowid();
            db.execute("INSERT INTO bot_outbox_rides(outbox,carrier,task) VALUES(?1,?2,?3)", params![row, carrier, task])
                .unwrap();
            row
        };
        let wake = ride("outcome", "[From SwarmHub] Job wake 1: the job job-1 succeeded (exit 0).");
        let note = ride("note", "[Main bot note] Look at the failing deploy.");
        let tell = ride("message", "[Message from Main] The build server moved to build-2.");
        let notice = ride("notice", "[From SwarmHub] A quiet notice.");
        assert!(matches!(f.quota(NOW, "swarmhub-antigravity"), Decision::Switched(_)));
        let state = |row: i64| -> (String, Option<i64>, i64) {
            db.query_row("SELECT state,task,give_up_ms FROM bot_outbox WHERE id=?1", [row], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap()
        };
        for row in [carrier, wake, note] {
            let (state, task, give_up) = state(row);
            assert_eq!((state.as_str(), task), ("pending", None), "row {row} is typed again as itself");
            assert!(give_up > NOW, "row {row} gets a fresh delivery window");
        }
        assert_eq!(state(tell).0, "deferred", "a quiet tell rides again");
        assert_eq!(state(notice).0, "deferred", "a quiet notice rides again");
    }

    #[test]
    fn an_answered_task_is_not_typed_again() {
        let f = Fixture::new();
        let row = f.typed("A task it finished", NOW - 2_000);
        f.reply("Finished.");
        assert!(matches!(f.quota(NOW, "swarmhub-antigravity"), Decision::Switched(_)));
        let db = f.db();
        let state: String = db.query_row("SELECT state FROM bot_outbox WHERE id=?1", [row], |r| r.get(0)).unwrap();
        assert_eq!(state, "typed");
        let pending: i64 = db.query_row("SELECT count(*) FROM bot_outbox WHERE state='pending'", [], |r| r.get(0)).unwrap();
        assert_eq!(pending, 0, "nothing is typed again");
    }

    #[test]
    fn rows_wait_while_the_bot_is_held_and_go_after_it_goes_back() {
        let f = Fixture::new();
        let db = f.db();
        mark_out(&db, "Codex", NOW + 30 * MINUTE_MS, NOW, true).unwrap();
        let row = f.typed("The task that failed", NOW - 1_000);
        assert_eq!(f.quota(NOW, "swarmhub-antigravity"), Decision::Stopped);
        let bot = f.bot().id;
        let later = f.at(NOW + 10 * MINUTE_MS, |ctx| {
            rules::post(ctx, rules::Post { bot: &bot, text: "A new task", cause: "notice", ..rules::Post::default() })
        });
        let two_hours = NOW + 120 * MINUTE_MS;
        f.at(two_hours, rules::give_up);
        let failed: i64 = db.query_row("SELECT count(*) FROM bot_outbox WHERE state='failed'", [], |r| r.get(0)).unwrap();
        assert_eq!(failed, 0, "nothing expires while the bot is held");
        assert_eq!(f.back(two_hours), [bot.clone()]);
        for id in [row, later] {
            let (state, give_up): (String, i64) = db
                .query_row("SELECT state,give_up_ms FROM bot_outbox WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!(state, "pending");
            assert!(give_up > two_hours, "a fresh delivery window after going back");
        }
    }

    #[test]
    fn rows_do_not_expire_while_a_held_back_switch_waits() {
        let f = Fixture::new();
        let db = f.db();
        assert!(matches!(f.quota(NOW, "swarmhub-antigravity"), Decision::Switched(_)));
        // The fallback runs out too within ten minutes: the next switch is held back.
        let fresh = testing::session(&f.history, "Gem", "t8");
        assert_eq!(f.quota_with(NOW + MINUTE_MS, "swarmhub-codex", &fresh), Decision::Held);
        let bot = f.bot().id;
        let row = f.at(NOW + MINUTE_MS, |ctx| {
            rules::post(ctx, rules::Post { bot: &bot, text: "A new task", cause: "notice", ..rules::Post::default() })
        });
        db.execute("UPDATE bot_outbox SET give_up_ms=?2 WHERE id=?1", params![row, NOW + 2 * MINUTE_MS]).unwrap();
        f.at(NOW + 5 * MINUTE_MS, rules::give_up);
        let state = || -> String { db.query_row("SELECT state FROM bot_outbox WHERE id=?1", [row], |r| r.get(0)).unwrap() };
        assert_eq!(state(), "pending", "nothing expires while the switch is held back");
        // Past the gap the switch is no longer held back, and an old row expires as usual.
        f.at(NOW + SWITCH_GAP_MS + MINUTE_MS, rules::give_up);
        assert_eq!(state(), "failed");
    }

    #[test]
    fn a_lowercase_that_changes_length_keeps_the_reset_time() {
        let at = event("swarmhub-claude", "İİİ: You've hit your limit · resets at 10pm (Europe/Warsaw)");
        assert_eq!(at.until_ms, 1_900_011_600_000);
        let span = event("swarmhub-codex", "İ usage limit; try again in 2 hours");
        assert_eq!(span.until_ms, NOW + 120 * MINUTE_MS);
    }

    #[test]
    fn a_reset_is_at_most_a_day_away() {
        assert_eq!(event("swarmhub-codex", "usage limit; try again in 3 days").until_ms, NOW + 24 * 60 * MINUTE_MS);
        assert_eq!(event("swarmhub-codex", "usage limit; try again in 99999999999999999999 hours").until_ms, NOW + 60 * MINUTE_MS);
        assert_eq!(event("swarmhub-claude", "Claude AI usage limit reached|9999999999").until_ms, NOW + 60 * MINUTE_MS);
        let f = Fixture::new();
        mark_out(&f.db(), "Codex", i64::MAX, NOW, true).unwrap();
        assert_eq!(out_of_quota(&f.db(), NOW).unwrap(), [("Codex".to_owned(), NOW + 24 * 60 * MINUTE_MS)]);
    }

    #[test]
    fn a_weekly_codex_reading_holds_a_bot_at_most_a_day_at_a_time() {
        let f = Fixture::new();
        let bot = f.bot();
        let codex = QuotaEvent { provider: "Codex".into(), until_ms: NOW + MINUTE_MS, stated: true };
        f.at(NOW, |ctx| on_quota(ctx, &bot, Some(&f.key), &codex, "usage limit"));
        let week = NOW / 1_000 + 7 * 24 * 3_600;
        crate::ai_quota::save_codex(
            f.history.file(),
            &f.key,
            &serde_json::json!({"accountId":"A","rateLimitsByLimitId":{"codex":{"secondary":{"usedPercent":100,"resetsAt":week}}}}),
        )
        .unwrap();
        let later = NOW + 2 * MINUTE_MS;
        assert!(f.back(later).is_empty(), "Codex is still out");
        let until = load(&f.db(), &bot.id).unwrap().unwrap().until_ms;
        assert_eq!(until, later + MAX_MS, "a day from now, then looked at again");
    }

    #[test]
    fn an_error_status_with_a_full_quota_reading_is_a_quota_event() {
        let f = Fixture::new();
        let db = f.db();
        assert_eq!(status_event(&db, "swarmhub-codex", "Error: stream disconnected", NOW), None);
        crate::ai_quota::save_codex(
            f.history.file(),
            &f.key,
            &serde_json::json!({"accountId":"A","rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":100,"resetsAt":1_900_005_000}}}}),
        )
        .unwrap();
        assert_eq!(
            status_event(&db, "swarmhub-codex", "Error: stream disconnected", NOW),
            Some(QuotaEvent { provider: "Codex".into(), until_ms: 1_900_005_000_000, stated: true })
        );
        assert_eq!(status_event(&db, "swarmhub-antigravity", "Error: stream disconnected", NOW), None, "no reading for it");
        assert_eq!(status_event(&db, "swarmhub-antigravity", "RESOURCE_EXHAUSTED", NOW).unwrap().provider, "Antigravity");
    }

    #[test]
    fn a_fallback_on_the_app_row() {
        let f = Fixture::new();
        f.quota(NOW, "swarmhub-antigravity");
        let view = view(&f.db(), &f.bot().id).unwrap().unwrap();
        assert_eq!(
            view,
            serde_json::json!({"to":{"template":"swarmhub-codex","model":"gpt-6.2-sol"},"until":NOW + 60 * MINUTE_MS,"provider":"Antigravity"})
        );
    }
}
