//! Bot-scoped, bounded runbooks matched against the task at delivery time.
use super::{Bot, Ctx};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::{Arc, Mutex}};

pub(crate) const STANDING_RULES_LEAD: &str = "[Standing Rules — follow on every turn]";
pub(crate) const STANDING_RULES_END: &str = "[/Standing Rules]";
pub(crate) const MATCHED_PLAYBOOK_END: &str = "[/Matched Playbook]";
const MAX_BODY: usize = 3 * 1024;
const MAX_STANDING_SLOTS: usize = 3;
const MAX_STANDING_BYTES: usize = 3 * 1024;
const MAX_INJECTION: usize = 6 * 1024;
const MAX_CONDITIONAL_SLOTS: usize = 2;
const DAY: i64 = 86_400_000;
const HEADINGS: [&str; 4] = [
    "## Canonical State",
    "## Preflight (run before delegating or reporting a block)",
    "## Steps",
    "## Known Error Recovery",
];

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Triggers {
    keywords: Vec<String>,
    regex: Vec<String>,
    error_codes: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    always: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Draft {
    pub(super) slug: String,
    title: String,
    #[serde(default)]
    triggers: Triggers,
    #[serde(default = "priority")]
    priority: i64,
    body_md: String,
    #[serde(default = "stale_after")]
    stale_after_d: i64,
}

fn priority() -> i64 { 50 }
fn stale_after() -> i64 { 14 }

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Command {
    List,
    Show(String),
    Upsert(Draft),
    Verify(String),
    Disable(String),
    Enable(String),
    Seed,
}

#[derive(Serialize)]
struct Playbook {
    slug: String,
    title: String,
    triggers_json: String,
    priority: i64,
    body_md: String,
    verified_at_ms: i64,
    stale_after_d: i64,
    enabled: bool,
    version: i64,
    bot_id: String,
}

#[derive(Serialize)]
pub(super) struct PlaybookView {
    slug: String,
    title: String,
    triggers: Triggers,
    priority: i64,
    body_md: String,
    verified_at_ms: i64,
    stale_after_d: i64,
    stale: bool,
    enabled: bool,
    version: i64,
    bot_id: String,
    is_fleet: bool,
}

impl PlaybookView {
    fn from_row(row: Playbook, now: i64) -> rusqlite::Result<Self> {
        let triggers = serde_json::from_str(&row.triggers_json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(error))
        })?;
        let stale = row.stale(now);
        Ok(Self {
            slug: row.slug,
            title: row.title,
            triggers,
            priority: row.priority,
            body_md: row.body_md,
            verified_at_ms: row.verified_at_ms,
            stale_after_d: row.stale_after_d,
            stale,
            enabled: row.enabled,
            version: row.version,
            is_fleet: row.bot_id == "*",
            bot_id: row.bot_id,
        })
    }
}

pub(super) fn list_views(db: &Connection, bot: &str, now: i64) -> rusqlite::Result<Vec<PlaybookView>> {
    let mut list = rows(db, bot, true)?;
    list.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.slug.cmp(&b.slug)));
    list.into_iter().map(|row| PlaybookView::from_row(row, now)).collect()
}

pub(super) fn view(ctx: &Ctx<'_>, bot: &str, slug: &str) -> rusqlite::Result<Option<PlaybookView>> {
    rows(ctx.db, bot, false)?.into_iter().find(|row| row.slug == slug)
        .map(|row| PlaybookView::from_row(row, ctx.now)).transpose()
}

impl Playbook {
    fn is_always(&self) -> bool {
        compiled(&self.triggers_json).is_some_and(|value| value.triggers.always)
    }

    fn stale(&self, now: i64) -> bool {
        self.verified_at_ms == 0 || now.saturating_sub(self.verified_at_ms) > self.stale_after_d.saturating_mul(DAY)
    }

    fn date(&self) -> String {
        if self.verified_at_ms == 0 {
            return "unverified".into();
        }
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(self.verified_at_ms)
            .map_or_else(|| "unknown".into(), |date| date.format("%Y-%m-%d").to_string())
    }

    fn render_standing(&self) -> String {
        format!("### {} ({})\n{}", self.title, self.slug, self.body_md.trim_end())
    }

    fn render(&self, now: i64) -> String {
        let date = self.date();
        let verified = if self.verified_at_ms == 0 { "unverified".into() } else { format!("verified {date}") };
        let mut text = format!("[Matched Playbook: {} | {verified}]\n", self.slug);
        if !self.is_always() && self.stale(now) {
            let last = if self.verified_at_ms == 0 { "never" } else { &date };
            text.push_str(&format!("[STALE PLAYBOOK — last verified {last}; verify paths/accounts before running]\n"));
        }
        text.push_str(self.body_md.trim_end());
        text.push('\n');
        text.push_str(MATCHED_PLAYBOOK_END);
        text.push_str("\n\n");
        text
    }
}

fn rows(db: &Connection, bot: &str, include_fleet: bool) -> rusqlite::Result<Vec<Playbook>> {
    db.prepare_cached(
        "SELECT slug,title,triggers_json,priority,body_md,verified_at_ms,stale_after_d,enabled,version,bot_id
         FROM bot_playbooks WHERE (bot_id=?1 OR (?2 AND bot_id='*'))
         ORDER BY slug, bot_id=?1 DESC",
    )?.query_map(params![bot, include_fleet], |row| Ok(Playbook {
        slug: row.get(0)?, title: row.get(1)?, triggers_json: row.get(2)?, priority: row.get(3)?,
        body_md: row.get(4)?, verified_at_ms: row.get(5)?, stale_after_d: row.get(6)?,
        enabled: row.get(7)?, version: row.get(8)?, bot_id: row.get(9)?,
    }))?.collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlaybookSummary {
    pub(crate) slug: String,
    pub(crate) title: String,
    pub(crate) always: bool,
}

pub(crate) fn enabled_summaries(db: &Connection, bot: &str) -> rusqlite::Result<Vec<PlaybookSummary>> {
    let mut entries: Vec<(bool, i64, PlaybookSummary)> = enabled_for_bot(db, bot)?
        .into_iter()
        .map(|row| {
            let always = row.is_always();
            let priority = row.priority;
            (
                always,
                priority,
                PlaybookSummary {
                    slug: row.slug,
                    title: row.title,
                    always,
                },
            )
        })
        .collect();
    entries.sort_by(|(a_always, a_priority, a), (b_always, b_priority, b)| {
        b_always
            .cmp(a_always)
            .then_with(|| b_priority.cmp(a_priority))
            .then_with(|| a.slug.cmp(&b.slug))
    });
    Ok(entries.into_iter().map(|(_, _, summary)| summary).collect())
}

fn enabled_for_bot(db: &Connection, bot: &str) -> rusqlite::Result<Vec<Playbook>> {
    let mut rows = rows(db, bot, true)?;
    rows.dedup_by(|later, first| later.slug == first.slug);
    rows.retain(|row| row.enabled);
    Ok(rows)
}

fn valid_slug(slug: &str) -> bool {
    !slug.is_empty() && slug.len() <= 64 && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn patterns(triggers: &Triggers) -> Result<Vec<Regex>, regex::Error> {
    triggers.regex.iter().map(|pattern| regex::RegexBuilder::new(pattern)
        .size_limit(256 * 1024)
        .build()).collect()
}

fn validate(draft: &Draft, person: bool) -> Result<(), String> {
    if !valid_slug(&draft.slug) || draft.title.trim().is_empty() || draft.title.len() > 160
        || draft.title.chars().any(char::is_control) || !(1..=365).contains(&draft.stale_after_d)
        || !(0..=100).contains(&draft.priority) {
        return Err("Use a lowercase slug, a one-line title, priority 0–100 and freshness 1–365 days.".into());
    }
    if draft.body_md.trim().is_empty() || draft.body_md.len() > MAX_BODY
        || draft.body_md.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(format!("Use nonempty Markdown up to {} KiB.", MAX_BODY / 1024));
    }
    let triggers = draft.triggers.keywords.iter()
        .chain(&draft.triggers.regex).chain(&draft.triggers.error_codes);
    if triggers.clone().count() > 24 || triggers.clone().any(|s| s.trim().is_empty() || s.len() > 160) {
        return Err("Supply up to 24 nonempty triggers of up to 160 bytes each.".into());
    }
    if triggers.map(String::as_str).chain([draft.title.as_str(), draft.body_md.as_str(), draft.slug.as_str()])
        .any(|value| crate::secret_mask::mask(value) != value)
    {
        return Err("Remove secrets from the playbook. Use credential reference names.".into());
    }
    if [draft.title.as_str(), draft.body_md.as_str()].into_iter().any(|value| {
        value.contains(STANDING_RULES_END) || value.contains(MATCHED_PLAYBOOK_END)
    }) {
        return Err(format!(
            "Remove reserved delimiters ({STANDING_RULES_END} or {MATCHED_PLAYBOOK_END}) from the title and body."
        ));
    }
    let _ = compiled(&serde_json::to_string(&draft.triggers).expect("triggers serialize"))
        .ok_or("Invalid playbook regular expression.")?;
    if !person && !draft.triggers.always {
        validate_headings(&draft.body_md)?;
    }
    Ok(())
}

fn validate_headings(markdown: &str) -> Result<(), String> {
    let sections = markdown.split_inclusive('\n').filter(|line| line.starts_with("## ")).map(str::trim_end);
    if !sections.eq(HEADINGS) {
        return Err(format!("Use these headings in order:\n{}", HEADINGS.join("\n")));
    }
    let mut remaining = markdown.trim_start();
    for (i, header) in HEADINGS.iter().enumerate() {
        let Some(body) = remaining.strip_prefix(header).and_then(|part| part.strip_prefix("\r\n").or_else(|| part.strip_prefix('\n'))) else {
            return Err("Start the body with the required sections.".into());
        };
        let end = HEADINGS.get(i + 1).and_then(|next| body.find(&format!("\n{next}"))).map_or(body.len(), |at| at + 1);
        let section = body[..end].trim();
        if section.is_empty() {
            return Err(format!("Fill in {header}."));
        }
        if matches!(i, 1 | 2) && !section.starts_with("1. ") {
            return Err(format!("Start the numbered list under {header} with 1."));
        }
        remaining = &body[end..];
    }
    Ok(())
}

struct Compiled {
    triggers: Triggers,
    patterns: Vec<Regex>,
}

fn compiled(json: &str) -> Option<Arc<Compiled>> {
    static CACHE: Mutex<BTreeMap<String, Arc<Compiled>>> = Mutex::new(BTreeMap::new());
    let mut cache = CACHE.lock().ok()?;
    if let Some(value) = cache.get(json) {
        return Some(value.clone());
    }
    let triggers = serde_json::from_str(json).ok()?;
    let patterns = patterns(&triggers).ok()?;
    let value = Arc::new(Compiled { triggers, patterns });
    if cache.len() >= 128 {
        cache.clear();
    }
    cache.insert(json.to_owned(), value.clone());
    Some(value)
}

fn match_info(row: &Playbook, text: &str, lower: &str, error_tags: &[String]) -> (bool, usize) {
    let Some(value) = compiled(&row.triggers_json) else { return (false, 0) };
    let keywords = value.triggers.keywords.iter().filter(|s| lower.contains(&s.to_lowercase())).count();
    let regex = value.patterns.iter().filter(|pattern| pattern.is_match(text)).count();
    let errors = value.triggers.error_codes.iter().filter(|code| {
        error_tags.iter().any(|tag| tag.eq_ignore_ascii_case(code))
            || lower.contains(&code.to_ascii_lowercase())
            || code.split_once("http:").and_then(|(_, rest)| rest.split_once(':'))
                .is_some_and(|(status, domain)| lower.contains(domain) && lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| part == status))
    }).count();
    (value.triggers.always, keywords + 2 * regex + 4 * errors)
}

pub(crate) fn match_turn(db: &Connection, bot: &str, task: &str, error_tags: &[String]) -> rusqlite::Result<String> {
    match_at(db, bot, task, error_tags, crate::history::now())
}

fn match_at(db: &Connection, bot: &str, task: &str, error_tags: &[String], now: i64) -> rusqlite::Result<String> {
    let lower = task.to_lowercase();
    let mut standing_candidates = Vec::new();
    let mut conditional_candidates = Vec::new();
    for row in enabled_for_bot(db, bot)? {
        let (always, hits) = match_info(&row, task, &lower, error_tags);
        if always {
            let body_bytes = row.body_md.len();
            let entry = row.render_standing();
            standing_candidates.push((row.priority, row.slug, body_bytes, entry));
        } else if hits > 0 {
            let block = row.render(now);
            conditional_candidates.push((hits, row.priority, row.slug, block));
        }
    }
    standing_candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    conditional_candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    // Dedicated Standing Rules budget (up to 3 rules / 3,072 body bytes total) so keyword/regex
    // matches can never evict Standing Rules.
    let mut standing_entries = Vec::with_capacity(MAX_STANDING_SLOTS);
    let mut standing_body_bytes = 0usize;
    for (_, _, body_bytes, entry) in standing_candidates {
        if standing_entries.len() == MAX_STANDING_SLOTS {
            break;
        }
        if standing_body_bytes + body_bytes <= MAX_STANDING_BYTES {
            standing_body_bytes += body_bytes;
            standing_entries.push(entry);
        }
    }

    let mut prefix = String::new();
    if !standing_entries.is_empty() {
        prefix.push_str(STANDING_RULES_LEAD);
        prefix.push('\n');
        prefix.push_str(&standing_entries.join("\n\n"));
        prefix.push('\n');
        prefix.push_str(STANDING_RULES_END);
        prefix.push_str("\n\n");
    }

    // Conditional playbooks get up to 2 slots in the remaining budget up to 6 KiB total.
    let mut conditional_selected = 0usize;
    for (_, _, _, block) in conditional_candidates {
        if conditional_selected == MAX_CONDITIONAL_SLOTS {
            break;
        }
        if prefix.len() + block.len() <= MAX_INJECTION {
            prefix.push_str(&block);
            conditional_selected += 1;
        }
    }
    Ok(prefix)
}

/// Extracts only the leading `[Standing Rules — follow on every turn] ... [/Standing Rules]\n\n`
/// block from a `match_turn` prefix when present.
pub(crate) fn standing_rules_only(prefix: &str) -> Option<&str> {
    if !prefix.starts_with(STANDING_RULES_LEAD) {
        return None;
    }
    let marker = format!("\n{STANDING_RULES_END}\n\n");
    if let Some(pos) = prefix.find(&marker) {
        return Some(&prefix[..pos + marker.len()]);
    }
    prefix.find(STANDING_RULES_END).map(|pos| &prefix[..pos + STANDING_RULES_END.len()])
}

pub(crate) fn stale_status(db: &Connection, bot: &str, now: i64) -> rusqlite::Result<String> {
    Ok(enabled_for_bot(db, bot)?.into_iter().filter(|row| !row.is_always() && row.stale(now)).map(|row| {
        format!("Stale playbook: {} (last verified {})", row.slug, row.date())
    }).collect::<Vec<_>>().join("\n"))
}

fn save(db: &Connection, bot: &str, draft: &Draft, seed: bool, reenable: bool) -> rusqlite::Result<()> {
    let conflict = if seed {
        "DO NOTHING"
    } else {
        "DO UPDATE SET title=excluded.title,triggers_json=excluded.triggers_json,priority=excluded.priority,
         body_md=excluded.body_md,verified_at_ms=0,stale_after_d=excluded.stale_after_d,
         enabled=(enabled OR ?8),version=version+1"
    };
    let sql = format!(
        "INSERT INTO bot_playbooks(bot_id,slug,title,triggers_json,priority,body_md,verified_at_ms,stale_after_d)
         VALUES (?1,?2,?3,?4,?5,?6,0,?7) ON CONFLICT(bot_id,slug) {conflict}"
    );
    let triggers = serde_json::to_string(&draft.triggers).expect("triggers serialize");
    let values = params![bot, draft.slug, draft.title, triggers, draft.priority, draft.body_md, draft.stale_after_d, reenable];
    db.execute(&sql, &values[..if seed { 7 } else { 8 }])?;
    Ok(())
}

/// Keep a key-only fallback if the bot rotated before it could finish its
/// checklist. Never overwrite an authored or disabled playbook.
pub(crate) fn seed_vault_reference(db: &Connection, bot: &str, name: &str) -> rusqlite::Result<()> {
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_playbooks WHERE bot_id=?1 AND instr(body_md,?2)>0)",
        params![bot, name], |row| row.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    let mut slug = String::from("vault");
    for part in name.split('_').filter(|part| !part.is_empty()) {
        slug.push('-');
        slug.push_str(&part.to_ascii_lowercase());
    }
    slug.truncate(64); // Vault environment names are ASCII.
    if slug.ends_with('-') {
        slug.pop();
    }
    let mut keywords = vec![name.to_owned()];
    if let Some((service, _)) = name.split_once('_') && service.len() >= 3 {
        keywords.push(service.to_owned());
    }
    let draft = Draft {
        slug,
        title: format!("Vault key {name}"),
        triggers: Triggers { keywords, ..Default::default() },
        priority: priority(),
        stale_after_d: stale_after(),
        body_md: format!(
            "## Canonical State\nVault key `{name}`\n\
             ## Preflight (run before delegating or reporting a block)\n1. Confirm the task requires this credential. Check `vault status --name {name}`.\n\
             ## Steps\n1. Request Vault access if needed. Only after approval use `vault exec --name {name} -- COMMAND`.\n\
             ## Known Error Recovery\nIf unavailable, report the block. Never ask for a value in chat."
        ),
    };
    if validate(&draft, false).is_ok() {
        save(db, bot, &draft, true, false)?;
    }
    Ok(())
}

pub(super) fn upsert(
    db: &Connection, bot_id: &str, draft: &Draft, person: bool,
) -> rusqlite::Result<Result<(), String>> {
    if let Err(error) = validate(draft, person) {
        return Ok(Err(error));
    }
    save(db, bot_id, draft, false, !person)?;
    Ok(Ok(()))
}

pub(super) fn verify(db: &Connection, bot_id: &str, slug: &str, now: i64) -> rusqlite::Result<bool> {
    Ok(db.execute(
        "UPDATE bot_playbooks SET verified_at_ms=?3 WHERE bot_id=?1 AND slug=?2",
        params![bot_id, slug, now],
    )? != 0)
}

pub(super) fn set_enabled(db: &Connection, bot_id: &str, slug: &str, enabled: bool) -> rusqlite::Result<bool> {
    Ok(db.execute(
        "UPDATE bot_playbooks SET enabled=?3 WHERE bot_id=?1 AND slug=?2",
        params![bot_id, slug, enabled],
    )? != 0)
}

pub(super) fn command(ctx: &Ctx<'_>, actor: Option<&Bot>, scope: &str, command: Command) -> rusqlite::Result<Result<String, String>> {
    let read = matches!(command, Command::List | Command::Show(_));
    if !read && actor.is_some_and(|bot| !bot.main && scope != bot.id) {
        return Ok(Err("Only the main bot or person can write fleet or other bots' playbooks. Other writes require the owning bot or person.".into()));
    }
    Ok(match command {
        Command::List => {
            let rows = rows(ctx.db, scope, true)?;
            Ok(rows.iter().map(|row| {
                let always = if row.is_always() { " · always" } else { "" };
                format!("{} · {} · {} · v{} · {}{always}", row.bot_id, row.slug, row.title, row.version,
                    if !row.enabled { "disabled" } else if row.stale(ctx.now) { "stale" } else { "verified" })
            }).collect::<Vec<_>>().join("\n"))
        }
        Command::Show(slug) => {
            let result = rows(ctx.db, scope, true)?.into_iter().find(|row| row.slug == slug);
            result.map(|row| serde_json::to_string_pretty(&row).expect("playbook serializes"))
                .ok_or_else(|| "No playbook with that slug.".into())
        }
        Command::Upsert(draft) => upsert(ctx.db, scope, &draft, actor.is_none())?
            .map(|()| format!("Saved {}. Verify it after a successful run.", draft.slug)),
        Command::Verify(ref slug) | Command::Disable(ref slug) | Command::Enable(ref slug) => {
            let updated = match command {
                Command::Verify(_) => verify(ctx.db, scope, slug, ctx.now)?,
                _ => set_enabled(ctx.db, scope, slug, matches!(command, Command::Enable(_)))?,
            };
            if updated {
                Ok(format!("Updated {slug}."))
            } else {
                Err("No playbook with that slug in this scope.".into())
            }
        }
        Command::Seed => {
            for draft in seeds() {
                if let Err(error) = validate(&draft, false) { return Ok(Err(error)); }
                save(ctx.db, scope, &draft, true, false)?;
            }
            Ok("Seeded two playbooks. Verify each after a successful run.".into())
        }
    })
}

/// Use the original peer payload when `o.message` is present, or `o.text` for non-message outbox
/// turns (`mission`, `checkin`, `todo`, `goal`, `trigger`, `outcome`, etc.) so Standing Rules and
/// matched playbooks inject across all outbox turn types.
pub(super) fn for_outbox(db: &Connection, bot: &str, outbox: i64) -> rusqlite::Result<String> {
    let payload: Option<(String, Option<String>)> = db.query_row(
        "SELECT COALESCE(m.text, o.text), o.playbook_retry_error
         FROM bot_outbox o LEFT JOIN bot_messages m ON m.id=o.message
         WHERE o.id=?1",
        [outbox], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    match payload {
        Some((text, error)) => {
            let tags: Vec<_> = error.into_iter().collect();
            let text = if let Some(error) = tags.first() { format!("{text}\n{error}") } else { text };
            match_turn(db, bot, &text, &tags)
        }
        None => Ok(String::new()),
    }
}

pub(crate) fn prepend(prompt: &mut String, prefix: &str, overhead: usize) {
    if prefix.is_empty() {
        return;
    }
    if prompt.len() + prefix.len() + overhead <= crate::core::MAX_TASK_BYTES {
        prompt.insert_str(0, prefix);
    } else if let Some(standing) = standing_rules_only(prefix)
        && prompt.len() + standing.len() + overhead <= crate::core::MAX_TASK_BYTES
    {
        prompt.insert_str(0, standing);
    }
}

/// The guides `seed` installs. Any installation can get them, so they hold general advice only: no account, host,
/// company or person of ours.
fn seeds() -> [Draft; 2] {
    [
        Draft {
            slug: "browser-box-sign-in".into(),
            title: "Browser Box sign-in".into(),
            triggers: Triggers { keywords: vec!["browser box auth".into(), "browser box sign-in".into()],
                regex: vec!["(?i)browser box.{0,60}(login|sign.?in|auth)".into()], ..Triggers::default() },
            priority: 60, stale_after_d: 14,
            body_md: include_str!("playbook-seeds/browser-box-sign-in.md").into(),
        },
        Draft {
            slug: "credential-lookup".into(),
            title: "Credential lookup".into(),
            triggers: Triggers { regex: vec![
                    r"(?i)\b(find|look.?up|where)\b.{0,60}\b(credentials?|passwords?|api.?keys?)\b".into(),
                    r"(?i)\b(credentials?|passwords?|api.?keys?)\b.{0,40}\b(look.?up|missing|not found)\b".into(),
                ], ..Triggers::default() },
            priority: 60, stale_after_d: 14,
            body_md: include_str!("playbook-seeds/credential-lookup.md").into(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{testing, write};

    /// A guide with keyword and error-code triggers, apart from what `seed` installs.
    fn render_draft() -> Draft {
        Draft {
            slug: "render-clip".into(),
            title: "Clip render".into(),
            triggers: Triggers {
                keywords: vec!["render a clip".into(), "clip render".into()],
                error_codes: vec!["http:401:render.example.com".into()],
                ..Triggers::default()
            },
            priority: 80,
            stale_after_d: 14,
            body_md: format!(
                "{}\n- Render account\n{}\n1. Check the budget\n{}\n1. Render the clip\n{}\n- On a 401, check the account\n",
                HEADINGS[0], HEADINGS[1], HEADINGS[2], HEADINGS[3]
            ),
        }
    }

    #[test]
    fn seeds_are_general_guides_without_our_names_or_accounts() {
        let drafts = seeds();
        let named: Vec<_> = drafts.iter().map(|draft| (draft.slug.as_str(), draft.title.as_str())).collect();
        assert_eq!(named, [("browser-box-sign-in", "Browser Box sign-in"), ("credential-lookup", "Credential lookup")]);
        // A capital inside a sentence is a name: of a person, a company, a product or a bot.
        let name = Regex::new("[a-z,] ([A-Z][A-Za-z]+)").unwrap();
        for draft in &drafts {
            validate(draft, false).unwrap();
            for line in draft.body_md.lines().filter(|line| !line.starts_with("## ")) {
                for found in name.captures_iter(line) {
                    assert!(["Browser", "Box"].contains(&&found[1]), "{} names {}", draft.slug, &found[1]);
                }
            }
            // No address, script, account id or price of ours either.
            let text = serde_json::to_string(draft).unwrap().to_lowercase();
            for private in ["http", "www.", ".mjs", ".sh", "usr_", "_prod", "@", "$"] {
                assert!(!text.contains(private), "{} mentions {private}", draft.slug);
            }
        }
    }

    #[test]
    fn seeded_guides_match_general_tasks_only() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let main = testing::bot(&history, "Jarvis");
        write(&history, |ctx| {
            command(ctx, Some(&main), "*", Command::Seed)?.unwrap();
            for (task, slug) in [
                ("Log in to the shop: Browser Box login expired", "browser-box-sign-in"),
                ("Find the password for the shop account", "credential-lookup"),
                ("The API key is missing", "credential-lookup"),
            ] {
                let matched = match_at(ctx.db, &main.id, task, &[], ctx.now)?;
                assert_eq!(matched.matches("[Matched Playbook:").count(), 1, "{task}: {matched}");
                assert!(matched.starts_with(&format!("[Matched Playbook: {slug} | ")), "{task}: {matched}");
            }
            for task in ["Render a clip", "Sort this grocery list", "Write a page about password managers"] {
                assert!(match_at(ctx.db, &main.id, task, &[], ctx.now)?.is_empty(), "{task}");
            }
            Ok(())
        }).unwrap();
    }

    #[test]
    fn vault_reference_slugs_collapse_separators_and_trim_after_truncation() {
        let (_scratch, history) = testing::journal(&["Research"]);
        let bot = testing::bot(&history, "Research");
        let db = history.db().unwrap();
        let prefix = "A".repeat(57); // The next separator lands at byte 64 after "vault-".
        for (name, slug) in [
            ("__", "vault"),
            ("API__KEY", "vault-api-key"),
            ("_SERVICE_TOKEN_", "vault-service-token"),
            (&format!("{prefix}_PIN"), &format!("vault-{}", prefix.to_ascii_lowercase())),
        ] {
            seed_vault_reference(&db, &bot.id, name).unwrap();
            let body: String = db.query_row(
                "SELECT body_md FROM bot_playbooks WHERE bot_id=?1 AND slug=?2",
                params![bot.id, slug], |row| row.get(0),
            ).unwrap();
            assert!(body.contains(&format!("`{name}`")));
        }
    }

    #[test]
    fn disabled_bot_playbook_shadows_enabled_fleet_playbook() {
        let (_scratch, history) = testing::journal(&["Jarvis", "RunStage"]);
        let bot = testing::bot(&history, "RunStage");
        write(&history, |ctx| {
            let draft = render_draft();
            let task = "Clip render for the launch";
            save(ctx.db, "*", &draft, false, true)?;
            assert!(!match_at(ctx.db, &bot.id, task, &[], ctx.now)?.is_empty());
            save(ctx.db, &bot.id, &draft, false, true)?;
            command(ctx, Some(&bot), &bot.id, Command::Disable(draft.slug.clone()))?.unwrap();
            assert!(match_at(ctx.db, &bot.id, task, &[], ctx.now)?.is_empty());
            assert!(stale_status(ctx.db, &bot.id, ctx.now)?.is_empty());
            assert!(!match_at(ctx.db, "jarvis-id", task, &[], ctx.now)?.is_empty());
            command(ctx, Some(&bot), &bot.id, Command::Enable(draft.slug.clone()))?.unwrap();
            assert!(!match_at(ctx.db, &bot.id, task, &[], ctx.now)?.is_empty());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn person_can_save_freeform_markdown_and_bots_are_scope_checked() {
        let (_scratch, history) = testing::journal(&["Jarvis", "RunStage"]);
        let bot = testing::bot(&history, "RunStage");
        write(&history, |ctx| {
            let mut draft = render_draft();
            draft.body_md = format!("Use Chrome profile Work and Vault key RunStage Login.\r\n{}", "x".repeat(2 * 1024));
            assert!(validate(&draft, true).is_ok());
            assert!(validate(&draft, false).is_err());
            upsert(ctx.db, &bot.id, &draft, true)?.unwrap();
            let matched = match_at(ctx.db, &bot.id, "render a clip", &[], ctx.now)?;
            assert!(matched.contains(&draft.body_md));
            assert!(matched.len() <= MAX_INJECTION);
            for scope in ["*", "jarvis-id"] {
                assert!(command(ctx, Some(&bot), scope, Command::Disable(draft.slug.clone()))?.is_err());
            }
            draft.body_md = "   ".into();
            assert!(validate(&draft, true).is_err());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn guidance_seed_and_match() {
        let (_scratch, history) = testing::journal(&["Jarvis", "RunStage"]);
        let main = testing::bot(&history, "Jarvis");
        let bot = testing::bot(&history, "RunStage");
        write(&history, |ctx| {
            assert!(command(ctx, Some(&bot), "*", Command::Seed)?.is_err());
            for _ in 0..2 {
                command(ctx, Some(&main), "*", Command::Seed)?.unwrap();
            }
            assert_eq!(rows(ctx.db, "*", false)?.len(), seeds().len());
            let slug = "browser-box-sign-in";
            let task = "Browser Box sign-in for the shop";
            command(ctx, Some(&main), "*", Command::Verify(slug.into()))?.unwrap();
            let matched = match_at(ctx.db, &bot.id, task, &[], ctx.now)?;
            assert!(matched.starts_with("[Matched Playbook: browser-box-sign-in | verified "), "{matched}");
            assert!(!matched.contains("STALE PLAYBOOK"));
            let stale = match_at(ctx.db, &bot.id, task, &[], ctx.now + 15 * DAY)?;
            assert!(stale.contains("[STALE PLAYBOOK — last verified"));
            assert!(stale_status(ctx.db, &bot.id, ctx.now + 15 * DAY)?.contains(slug));
            assert!(match_at(ctx.db, &bot.id, "Sort this grocery list", &[], ctx.now)?.is_empty());
            command(ctx, Some(&main), "*", Command::Disable(slug.into()))?.unwrap();
            command(ctx, Some(&main), "*", Command::Seed)?.unwrap();
            assert!(match_at(ctx.db, &bot.id, task, &[], ctx.now)?.is_empty());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn guidance_peer_retry_matches_the_original_payload_and_error() {
        let (_scratch, history) = testing::journal(&["Jarvis", "RunStage"]);
        let sender = testing::bot(&history, "Jarvis");
        let receiver = testing::bot(&history, "RunStage");
        write(&history, |ctx| {
            command(ctx, Some(&sender), "*", Command::Upsert(render_draft()))?.unwrap();
            super::super::rules::send(ctx, &sender, None, super::super::rules::Kind::Ask, "RunStage",
                "Please check this failed request.", "command")?.unwrap();
            let id: i64 = ctx.db.query_row("SELECT id FROM bot_outbox WHERE cause='message'", [], |row| row.get(0))?;
            assert!(for_outbox(ctx.db, &receiver.id, id)?.is_empty());
            ctx.db.execute("UPDATE bot_outbox SET playbook_retry_error='HTTP 401 from render.example.com' WHERE id=?1", [id])?;
            let text = for_outbox(ctx.db, &receiver.id, id)?;
            assert!(text.starts_with("[Matched Playbook: render-clip | unverified]"));
            assert!(text.contains("[STALE PLAYBOOK — last verified never"));
            // An exact error tag matches on its own too.
            let tagged = match_at(ctx.db, &receiver.id, "Try it again", &["http:401:render.example.com".into()], ctx.now)?;
            assert!(tagged.starts_with("[Matched Playbook: render-clip | "), "{tagged}");
            Ok(())
        }).unwrap();
    }

    #[test]
    fn guidance_match_budget_and_upsert() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        write(&history, |ctx| {
            for i in 0..4 {
                let mut draft = render_draft();
                draft.slug = format!("render-{i}");
                if i < 2 {
                    draft.body_md.push_str(&"x".repeat(MAX_BODY - draft.body_md.len()));
                } else {
                    draft.body_md = format!("{}\n- Account\n{}\n1. Check account\n{}\n1. Run\n{}\n- Recheck account",
                        HEADINGS[0], HEADINGS[1], HEADINGS[2], HEADINGS[3]);
                }
                let draft: Draft = serde_json::from_str(&serde_json::to_string(&draft).unwrap()).unwrap();
                command(ctx, Some(&bot), &bot.id, Command::Upsert(draft))?.unwrap();
            }
            let matched = match_at(ctx.db, &bot.id, "render a clip", &[], ctx.now)?;
            assert!(matched.len() <= MAX_INJECTION);
            assert_eq!(matched.matches("[Matched Playbook:").count(), 2);
            assert!(!matched.contains("render-1"));
            assert!(matched.contains("render-2"));
            assert!(!matched.contains("render-3"));
            let mut bad = render_draft();
            bad.body_md.push_str(&"x".repeat(3072));
            assert!(command(ctx, Some(&bot), &bot.id, Command::Upsert(bad))?.is_err());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn always_triggers_serialize_backwards_compatibly_and_match_any_turn() {
        let legacy: Triggers = serde_json::from_str(r#"{"keywords":["bank"],"regex":[],"error_codes":[]}"#).unwrap();
        assert!(!legacy.always);
        let legacy_json = serde_json::to_string(&legacy).unwrap();
        assert!(!legacy_json.contains("always"), "{legacy_json}");

        let always_only: Triggers = serde_json::from_str(r#"{"always":true}"#).unwrap();
        assert!(always_only.always);
        assert!(always_only.keywords.is_empty() && always_only.regex.is_empty() && always_only.error_codes.is_empty());
        let always_json = serde_json::to_string(&always_only).unwrap();
        assert!(always_json.contains(r#""always":true"#), "{always_json}");
        assert_eq!(serde_json::from_str::<Triggers>(&always_json).unwrap(), always_only);

        let explicit_false: Triggers = serde_json::from_str(r#"{"keywords":["bank"],"always":false}"#).unwrap();
        assert!(!explicit_false.always);

        let (_scratch, history) = testing::journal(&["Jarvis", "Operator"]);
        let main = testing::bot(&history, "Jarvis");
        let operator = testing::bot(&history, "Operator");
        write(&history, |ctx| {
            let body = format!(
                "{}\n- Bank vault keys\n{}\n1. Check browser profile\n{}\n1. Sign in via vault\n{}\n- Retry with clean tab",
                HEADINGS[0], HEADINGS[1], HEADINGS[2], HEADINGS[3]
            );
            let fleet_always = Draft {
                slug: "standing-auth".into(),
                title: "Standing auth rules".into(),
                triggers: Triggers { always: true, ..Triggers::default() },
                priority: 70,
                stale_after_d: 14,
                body_md: body.clone(),
            };
            command(ctx, Some(&main), "*", Command::Upsert(fleet_always.clone()))?.unwrap();

            // Matches arbitrary turn text with zero keyword triggers under [Standing Rules — follow on every turn].
            let matched = match_at(ctx.db, &operator.id, "Sort this grocery list", &[], ctx.now)?;
            assert!(matched.starts_with(STANDING_RULES_LEAD), "{matched}");
            assert!(matched.contains("### Standing auth rules (standing-auth)"), "{matched}");
            assert!(matched.contains(STANDING_RULES_END), "{matched}");
            assert!(!matched.contains("[STALE PLAYBOOK"), "always rules must not emit stale banner: {matched}");
            assert_eq!(matched.matches("standing-auth").count(), 1);
            assert!(!match_at(ctx.db, &operator.id, "", &[], ctx.now)?.is_empty());

            // Command::List annotates always playbooks.
            let listed = command(ctx, Some(&operator), &operator.id, Command::List)?.unwrap();
            assert!(listed.contains("* · standing-auth · Standing auth rules · v1 · stale · always"), "{listed}");

            // Disabled bot-scoped playbook shadows the fleet always playbook for that bot only.
            command(ctx, Some(&operator), &operator.id, Command::Upsert(fleet_always.clone()))?.unwrap();
            command(ctx, Some(&operator), &operator.id, Command::Disable("standing-auth".into()))?.unwrap();
            assert!(match_at(ctx.db, &operator.id, "Sort this grocery list", &[], ctx.now)?.is_empty());
            assert!(!match_at(ctx.db, &main.id, "Sort this grocery list", &[], ctx.now)?.is_empty());

            // Enabled bot-scoped override with always=false stops unconditional matching for that bot.
            let mut keyword_only = fleet_always.clone();
            keyword_only.triggers = Triggers { keywords: vec!["bank".into()], ..Triggers::default() };
            command(ctx, Some(&operator), &operator.id, Command::Upsert(keyword_only))?.unwrap();
            assert!(match_at(ctx.db, &operator.id, "Sort this grocery list", &[], ctx.now)?.is_empty());
            assert!(match_at(ctx.db, &operator.id, "Check bank balance", &[], ctx.now)?.contains("standing-auth"));

            // Playbook with both always=true and matching keyword is injected once under Standing Rules,
            // and up to 2 conditional playbooks still fit alongside it within 6 KiB.
            let both = Draft {
                slug: "profil-zaufany".into(),
                title: "Profil Zaufany signing".into(),
                triggers: Triggers { keywords: vec!["signing".into()], always: true, ..Triggers::default() },
                priority: 80,
                stale_after_d: 14,
                body_md: body.clone(),
            };
            command(ctx, Some(&operator), &operator.id, Command::Upsert(both))?.unwrap();
            for i in 0..3 {
                let extra = Draft {
                    slug: format!("kw-{i}"),
                    title: format!("Keyword {i}"),
                    triggers: Triggers { keywords: vec!["signing".into()], ..Triggers::default() },
                    priority: 90 - i,
                    stale_after_d: 14,
                    body_md: body.clone(),
                };
                command(ctx, Some(&operator), &operator.id, Command::Upsert(extra))?.unwrap();
            }
            let combined = match_at(ctx.db, &operator.id, "Handle signing request", &[], ctx.now)?;
            assert!(combined.len() <= MAX_INJECTION);
            assert!(combined.starts_with(STANDING_RULES_LEAD), "{combined}");
            assert_eq!(combined.matches("profil-zaufany").count(), 1);
            assert_eq!(combined.matches("[Matched Playbook:").count(), 2, "{combined}");
            assert!(combined.contains("[Matched Playbook: kw-0"));
            assert!(combined.contains("[Matched Playbook: kw-1"));
            assert!(!combined.contains("[Matched Playbook: kw-2"));

            // enabled_summaries orders always first, then priority DESC, then slug ASC, and skips disabled/shadowed.
            let tie_a = Draft {
                slug: "kw-tie-a".into(),
                title: "Tie A".into(),
                triggers: Triggers { keywords: vec!["tie".into()], ..Triggers::default() },
                priority: 85,
                stale_after_d: 14,
                body_md: body.clone(),
            };
            let tie_b = Draft {
                slug: "kw-tie-b".into(),
                title: "Tie B".into(),
                triggers: Triggers { keywords: vec!["tie".into()], ..Triggers::default() },
                priority: 85,
                stale_after_d: 14,
                body_md: body.clone(),
            };
            command(ctx, Some(&operator), &operator.id, Command::Upsert(tie_b))?.unwrap();
            command(ctx, Some(&operator), &operator.id, Command::Upsert(tie_a))?.unwrap();
            let summaries = enabled_summaries(ctx.db, &operator.id)?;
            assert_eq!(summaries[0].slug, "profil-zaufany");
            assert!(summaries[0].always);
            assert_eq!(summaries[1].slug, "kw-0");
            assert!(!summaries[1].always);
            let tie_a_pos = summaries.iter().position(|s| s.slug == "kw-tie-a").unwrap();
            let tie_b_pos = summaries.iter().position(|s| s.slug == "kw-tie-b").unwrap();
            assert!(tie_a_pos < tie_b_pos, "equal priority must tie-break by slug ASC");
            Ok(())
        }).unwrap();
    }

    #[test]
    fn standing_rules_have_dedicated_budget_and_are_never_evicted_by_keywords() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Operator"]);
        let bot = testing::bot(&history, "Operator");
        write(&history, |ctx| {
            let body = format!(
                "{}\n- Vault keys\n{}\n1. Verify state\n{}\n1. Execute\n{}\n- Retry once",
                HEADINGS[0], HEADINGS[1], HEADINGS[2], HEADINGS[3]
            );
            // Four always=true standing rules: top 3 fit in the dedicated 3-rule / 3 KiB budget.
            for (slug, prio) in [
                ("rule-1", 95),
                ("rule-2", 85),
                ("rule-3", 75),
                ("rule-4", 65),
            ] {
                let draft = Draft {
                    slug: slug.into(),
                    title: format!("Standing {slug}"),
                    triggers: Triggers { always: true, ..Triggers::default() },
                    priority: prio,
                    stale_after_d: 14,
                    body_md: format!("Always follow {slug} before acting."),
                };
                command(ctx, Some(&bot), &bot.id, Command::Upsert(draft))?.unwrap();
            }
            let kw = Draft {
                slug: "invoice-flow".into(),
                title: "Invoice flow".into(),
                triggers: Triggers {
                    keywords: vec!["invoice".into()],
                    regex: vec!["(?i)vat-\\d+".into()],
                    ..Triggers::default()
                },
                priority: 100,
                stale_after_d: 14,
                body_md: body.clone(),
            };
            command(ctx, Some(&bot), &bot.id, Command::Upsert(kw))?.unwrap();

            // All 3 top standing rules inject on unmatched turn AND on keyword-matched turn.
            let matched = match_at(ctx.db, &bot.id, "Process VAT-42 invoice", &[], ctx.now)?;
            assert!(matched.starts_with(STANDING_RULES_LEAD), "{matched}");
            assert!(matched.contains("(rule-1)"), "{matched}");
            assert!(matched.contains("(rule-2)"), "{matched}");
            assert!(matched.contains("(rule-3)"), "{matched}");
            assert!(!matched.contains("(rule-4)"), "{matched}");
            assert!(matched.contains("[Matched Playbook: invoice-flow"), "{matched}");

            // Even a 3 KiB Standing Rule cannot be evicted by a 3 KiB error-code match.
            for slug in ["rule-1", "rule-2", "rule-3", "rule-4", "invoice-flow"] {
                command(ctx, Some(&bot), &bot.id, Command::Disable(slug.into()))?.unwrap();
            }
            let big_rule = Draft {
                slug: "big-standing".into(),
                title: "Big standing".into(),
                triggers: Triggers { always: true, ..Triggers::default() },
                priority: 50,
                stale_after_d: 14,
                body_md: "r".repeat(MAX_STANDING_BYTES),
            };
            let mut big_body = body;
            big_body.push('\n');
            big_body.push_str(&"x".repeat(MAX_BODY - big_body.len()));
            let big_error = Draft {
                slug: "big-error".into(),
                title: "Big error recovery".into(),
                triggers: Triggers { error_codes: vec!["http:502:api.example".into()], ..Triggers::default() },
                priority: 100,
                stale_after_d: 14,
                body_md: big_body,
            };
            command(ctx, Some(&bot), &bot.id, Command::Upsert(big_rule))?.unwrap();
            command(ctx, Some(&bot), &bot.id, Command::Upsert(big_error))?.unwrap();

            let error_turn = match_at(ctx.db, &bot.id, "Retry API call", &["http:502:api.example".into()], ctx.now)?;
            assert!(error_turn.starts_with(STANDING_RULES_LEAD), "{error_turn}");
            assert!(error_turn.contains("(big-standing)"), "{error_turn}");
            assert!(!error_turn.contains("big-error"), "oversized keyword match must not evict Standing Rules: {error_turn}");
            Ok(())
        }).unwrap();
    }

    #[test]
    fn standing_rules_skip_stale_banners_and_stale_status() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Operator"]);
        let bot = testing::bot(&history, "Operator");
        write(&history, |ctx| {
            let standing = Draft {
                slug: "two-factor-routing".into(),
                title: "2FA routing".into(),
                triggers: Triggers { always: true, ..Triggers::default() },
                priority: 90,
                stale_after_d: 1,
                body_md: "Route 2FA codes to the Vault helper.".into(),
            };
            command(ctx, Some(&bot), &bot.id, Command::Upsert(standing))?.unwrap();
            let future = ctx.now + 30 * DAY;
            let injected = match_at(ctx.db, &bot.id, "Check inbox", &[], future)?;
            assert!(injected.contains("Route 2FA codes to the Vault helper."), "{injected}");
            assert!(!injected.contains("[STALE PLAYBOOK"), "{injected}");
            assert!(stale_status(ctx.db, &bot.id, future)?.is_empty());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn for_outbox_injects_standing_rules_and_matches_across_all_causes() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Operator"]);
        let sender = testing::bot(&history, "Jarvis");
        let receiver = testing::bot(&history, "Operator");
        write(&history, |ctx| {
            let standing = Draft {
                slug: "always-2fa".into(),
                title: "Always 2FA".into(),
                triggers: Triggers { always: true, ..Triggers::default() },
                priority: 90,
                stale_after_d: 14,
                body_md: "Never ask the person for 2FA before checking Vault.".into(),
            };
            command(ctx, Some(&receiver), &receiver.id, Command::Upsert(standing))?.unwrap();
            command(ctx, Some(&sender), "*", Command::Seed)?.unwrap();
            command(ctx, Some(&sender), "*", Command::Upsert(render_draft()))?.unwrap();

            // Tell message (o.message IS NOT NULL, m.kind='tell')
            super::super::rules::send(
                ctx, &sender, None, super::super::rules::Kind::Tell, "Operator",
                "Heads up: render a clip soon.", "command",
            )?.unwrap();
            let tell_id: i64 = ctx.db.query_row(
                "SELECT id FROM bot_outbox WHERE bot=?1 AND cause='message' ORDER BY id DESC LIMIT 1",
                [&receiver.id], |r| r.get(0),
            )?;
            let tell_injected = for_outbox(ctx.db, &receiver.id, tell_id)?;
            assert!(tell_injected.contains("(always-2fa)"), "{tell_injected}");
            assert!(tell_injected.contains("[Matched Playbook: render-clip"), "{tell_injected}");

            // Non-message causes (o.message IS NULL): checkin, notice (mission/trigger/todo/goal), outcome.
            for (cause, body) in [
                ("checkin", "Scheduled check-in: inspect the clip render queue."),
                ("notice", "Mission beat: check Browser Box sign-in."),
                ("outcome", "Work outcome: completed background check."),
                ("note", "Trigger event fired for routine sync."),
            ] {
                ctx.db.execute(
                    "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms)
                     VALUES(?1,?2,?3,'pending',?4,?5)",
                    params![receiver.id, cause, body, ctx.now, ctx.now + 60_000],
                )?;
                let id = ctx.db.last_insert_rowid();
                let injected = for_outbox(ctx.db, &receiver.id, id)?;
                assert!(injected.starts_with(STANDING_RULES_LEAD), "cause={cause}: {injected}");
                assert!(injected.contains("(always-2fa)"), "cause={cause}: {injected}");
                if cause == "checkin" {
                    assert!(injected.contains("[Matched Playbook: render-clip"), "{injected}");
                }
                if cause == "notice" {
                    assert!(injected.contains("[Matched Playbook: browser-box-sign-in"), "{injected}");
                }
            }
            Ok(())
        }).unwrap();
    }

    #[test]
    fn main_bot_can_manage_other_bot_playbooks_while_non_main_is_blocked() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Operator", "Shop"]);
        let main = testing::bot(&history, "Jarvis");
        let operator = testing::bot(&history, "Operator");
        let shop = testing::bot(&history, "Shop");
        write(&history, |ctx| {
            let rule = Draft {
                slug: "login-routing".into(),
                title: "Login routing".into(),
                triggers: Triggers { always: true, ..Triggers::default() },
                priority: 80,
                stale_after_d: 14,
                body_md: "Use Chrome profile Work for login.".into(),
            };
            // Non-main bot cannot mutate another bot's or fleet playbooks.
            assert!(command(ctx, Some(&shop), &operator.id, Command::Upsert(rule.clone()))?.is_err());
            assert!(command(ctx, Some(&shop), "*", Command::Upsert(rule.clone()))?.is_err());

            // Main bot can upsert, verify, disable, and enable another bot's bot-scoped playbook.
            assert!(command(ctx, Some(&main), &operator.id, Command::Upsert(rule.clone()))?.is_ok());
            assert!(command(ctx, Some(&main), &operator.id, Command::Verify(rule.slug.clone()))?.is_ok());
            assert!(command(ctx, Some(&shop), &operator.id, Command::Verify(rule.slug.clone()))?.is_err());
            assert!(command(ctx, Some(&shop), &operator.id, Command::Disable(rule.slug.clone()))?.is_err());
            assert!(command(ctx, Some(&main), &operator.id, Command::Disable(rule.slug.clone()))?.is_ok());
            assert!(match_at(ctx.db, &operator.id, "hello", &[], ctx.now)?.is_empty());
            assert!(command(ctx, Some(&shop), &operator.id, Command::Enable(rule.slug.clone()))?.is_err());
            assert!(command(ctx, Some(&main), &operator.id, Command::Enable(rule.slug.clone()))?.is_ok());
            assert!(match_at(ctx.db, &operator.id, "hello", &[], ctx.now)?.contains("(login-routing)"));
            Ok(())
        }).unwrap();
    }

    #[test]
    fn validate_rejects_reserved_closing_delimiters_and_render_closes_matched_playbook() {
        let valid_body = format!(
            "{}\n- Account\n{}\n1. Check account\n{}\n1. Run\n{}\n- Retry",
            HEADINGS[0], HEADINGS[1], HEADINGS[2], HEADINGS[3]
        );
        for delimiter in [STANDING_RULES_END, MATCHED_PLAYBOOK_END] {
            let mut bad_title = Draft {
                slug: "bad-title".into(),
                title: format!("Rule {delimiter} breakout"),
                triggers: Triggers { always: true, ..Triggers::default() },
                priority: 50,
                stale_after_d: 14,
                body_md: valid_body.clone(),
            };
            assert!(validate(&bad_title, true).is_err());
            assert!(validate(&bad_title, false).is_err());

            bad_title.title = "Safe title".into();
            bad_title.body_md = format!("{valid_body}\nNever include {delimiter} here.");
            assert!(validate(&bad_title, true).is_err());
            assert!(validate(&bad_title, false).is_err());
        }

        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        write(&history, |ctx| {
            let draft = Draft {
                slug: "multi-para".into(),
                title: "Multi paragraph".into(),
                triggers: Triggers { keywords: vec!["deploy".into()], ..Triggers::default() },
                priority: 60,
                stale_after_d: 14,
                body_md: format!(
                    "{}\n- Staging host\n\n{}\n1. Check disk\n\n{}\n1. Run deploy\n\n{}\n- Roll back",
                    HEADINGS[0], HEADINGS[1], HEADINGS[2], HEADINGS[3]
                ),
            };
            command(ctx, Some(&bot), &bot.id, Command::Upsert(draft))?.unwrap();
            let rendered = match_at(ctx.db, &bot.id, "Please deploy now", &[], ctx.now)?;
            assert!(rendered.starts_with("[Matched Playbook: multi-para | "), "{rendered}");
            assert!(rendered.ends_with(&format!("\n{MATCHED_PLAYBOOK_END}\n\n")), "{rendered}");
            Ok(())
        }).unwrap();
    }
}
