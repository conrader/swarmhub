//! Bot-scoped, bounded runbooks matched against the task at delivery time.
use super::{Bot, Ctx};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::{Arc, Mutex}};

const MAX_BODY: usize = 3 * 1024;
const MAX_INJECTION: usize = 6 * 1024;
const MAX_INJECTION_SLOTS: usize = 2;
const MAX_ALWAYS_SLOTS: usize = 1;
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

    fn render(&self, now: i64) -> String {
        let date = self.date();
        let verified = if self.verified_at_ms == 0 { "unverified".into() } else { format!("verified {date}") };
        let mut text = format!("[Matched Playbook: {} | {verified}]\n", self.slug);
        if self.stale(now) {
            let last = if self.verified_at_ms == 0 { "never" } else { &date };
            text.push_str(&format!("[STALE PLAYBOOK — last verified {last}; verify paths/accounts before running]\n"));
        }
        text.push_str(&self.body_md);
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
    let _ = compiled(&serde_json::to_string(&draft.triggers).expect("triggers serialize"))
        .ok_or("Invalid playbook regular expression.")?;
    if !person {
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
    let mut always_candidates = Vec::new();
    let mut turn_candidates = Vec::new();
    for row in enabled_for_bot(db, bot)? {
        let (always, hits) = match_info(&row, task, &lower, error_tags);
        if !always && hits == 0 {
            continue;
        }
        let block = row.render(now);
        match (always, hits > 0) {
            (true, true) => {
                always_candidates.push((hits, row.priority, row.slug.clone(), block.clone()));
                turn_candidates.push((hits, row.priority, row.slug, block));
            }
            (true, false) => always_candidates.push((hits, row.priority, row.slug, block)),
            (false, true) => turn_candidates.push((hits, row.priority, row.slug, block)),
            (false, false) => {}
        }
    }
    let rank = |a: &(usize, i64, String, String), b: &(usize, i64, String, String)| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    };
    always_candidates.sort_by(rank);
    turn_candidates.sort_by(rank);

    // Reserve byte budget for the highest-ranked turn-matched playbook so an unconditional
    // always=true playbook cannot crowd out keyword/regex/error-code matches by slot or size.
    let turn_reserve = turn_candidates
        .iter()
        .map(|(_, _, _, block)| block.len())
        .find(|&len| len <= MAX_INJECTION)
        .unwrap_or(0);

    let mut prefix = String::new();
    let mut selected_slugs = Vec::with_capacity(MAX_INJECTION_SLOTS);
    let mut always_selected = 0;
    for (hits, _, slug, block) in always_candidates {
        let reserve = if hits > 0 { 0 } else { turn_reserve };
        if prefix.len() + block.len() + reserve <= MAX_INJECTION {
            prefix.push_str(&block);
            selected_slugs.push(slug);
            always_selected += 1;
            if always_selected == MAX_ALWAYS_SLOTS || selected_slugs.len() == MAX_INJECTION_SLOTS {
                break;
            }
        }
    }
    for (_, _, slug, block) in turn_candidates {
        if selected_slugs.len() == MAX_INJECTION_SLOTS {
            break;
        }
        if selected_slugs.iter().any(|picked| picked == &slug) {
            continue;
        }
        if prefix.len() + block.len() <= MAX_INJECTION {
            prefix.push_str(&block);
            selected_slugs.push(slug);
        }
    }
    Ok(prefix)
}

pub(crate) fn stale_status(db: &Connection, bot: &str, now: i64) -> rusqlite::Result<String> {
    Ok(enabled_for_bot(db, bot)?.into_iter().filter(|row| row.stale(now)).map(|row| {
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
    if !read && actor.is_some_and(|bot| if scope == "*" { !bot.main } else { scope != bot.id }) {
        return Ok(Err("Only the main bot or person can write fleet playbooks. Other writes require the owning bot or person.".into()));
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
            Ok("Seeded three playbooks. Verify each after a successful run.".into())
        }
    })
}

/// Use just the original peer payload, not the wrapper's generic instructions, to select a playbook.
pub(super) fn for_outbox(db: &Connection, bot: &str, outbox: i64) -> rusqlite::Result<String> {
    let payload: Option<(String, Option<String>)> = db.query_row(
        "SELECT m.text, o.playbook_retry_error FROM bot_outbox o JOIN bot_messages m ON m.id=o.message
         WHERE o.id=?1 AND o.cause='message' AND m.kind IN ('ask','handoff')",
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
    if !prefix.is_empty() && prompt.len() + prefix.len() + overhead <= crate::core::MAX_TASK_BYTES {
        prompt.insert_str(0, prefix);
    }
}

fn seeds() -> [Draft; 3] {
    [
        Draft {
            slug: "runstage-render-clip".into(),
            title: "RunStage clip render".into(),
            triggers: Triggers {
                keywords: vec!["runstage".into(), "render a clip".into()],
                error_codes: vec!["http:401:runstage.dev".into()],
                ..Triggers::default()
            },
            priority: 80, stale_after_d: 14,
            body_md: include_str!("playbook-seeds/runstage-render-clip.md").into(),
        },
        Draft {
            slug: "operator-browser-box-auth".into(),
            title: "Operator Browser Box authentication".into(),
            triggers: Triggers { keywords: vec!["browser box auth".into(), "browser box sign-in".into()],
                regex: vec!["(?i)browser box.{0,60}(login|sign.?in|auth)".into()], ..Triggers::default() },
            priority: 60, stale_after_d: 14,
            body_md: include_str!("playbook-seeds/operator-browser-box-auth.md").into(),
        },
        Draft {
            slug: "comms-apex-credential-lookup".into(),
            title: "Comms/Apex credential lookup".into(),
            triggers: Triggers { regex: vec!["(?i)(apex.{0,60}(credential|password|login)|(?:credential|password|login).{0,60}apex)".into()],
                ..Triggers::default() },
            priority: 60, stale_after_d: 14,
            body_md: include_str!("playbook-seeds/comms-apex-credential-lookup.md").into(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{testing, write};

    #[test]
    fn disabled_bot_playbook_shadows_enabled_fleet_playbook() {
        let (_scratch, history) = testing::journal(&["Jarvis", "RunStage"]);
        let bot = testing::bot(&history, "RunStage");
        write(&history, |ctx| {
            let draft = seeds().into_iter().find(|draft| draft.slug == "runstage-render-clip").unwrap();
            let task = "RunStage director";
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
            let mut draft = seeds().into_iter().next().unwrap();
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
            assert_eq!(rows(ctx.db, "*", false)?.len(), 3);
            let slug = "runstage-render-clip";
            command(ctx, Some(&main), "*", Command::Verify(slug.into()))?.unwrap();
            let matched = match_at(ctx.db, &bot.id, "RunStage director", &["http:401:runstage.dev".into()], ctx.now)?;
            assert!(matched.starts_with("[Matched Playbook: runstage-render-clip | verified "), "{matched}");
            assert!(!matched.contains("STALE PLAYBOOK"));
            let stale = match_at(ctx.db, &bot.id, "RunStage director", &[], ctx.now + 15 * DAY)?;
            assert!(stale.contains("[STALE PLAYBOOK — last verified"));
            assert!(stale_status(ctx.db, &bot.id, ctx.now + 15 * DAY)?.contains(slug));
            assert!(match_at(ctx.db, &bot.id, "Sort this grocery list", &[], ctx.now)?.is_empty());
            command(ctx, Some(&main), "*", Command::Disable(slug.into()))?.unwrap();
            command(ctx, Some(&main), "*", Command::Seed)?.unwrap();
            assert!(match_at(ctx.db, &bot.id, "RunStage director", &[], ctx.now)?.is_empty());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn guidance_peer_retry_matches_the_original_payload_and_error() {
        let (_scratch, history) = testing::journal(&["Jarvis", "RunStage"]);
        let sender = testing::bot(&history, "Jarvis");
        let receiver = testing::bot(&history, "RunStage");
        write(&history, |ctx| {
            command(ctx, Some(&sender), "*", Command::Seed)?.unwrap();
            super::super::rules::send(ctx, &sender, None, super::super::rules::Kind::Ask, "RunStage",
                "Please check this failed request.", "command")?.unwrap();
            let id: i64 = ctx.db.query_row("SELECT id FROM bot_outbox WHERE cause='message'", [], |row| row.get(0))?;
            assert!(for_outbox(ctx.db, &receiver.id, id)?.is_empty());
            ctx.db.execute("UPDATE bot_outbox SET playbook_retry_error='HTTP 401 from runstage.dev' WHERE id=?1", [id])?;
            let text = for_outbox(ctx.db, &receiver.id, id)?;
            assert!(text.starts_with("[Matched Playbook: runstage-render-clip | unverified]"));
            assert!(text.contains("[STALE PLAYBOOK — last verified never"));
            Ok(())
        }).unwrap();
    }

    #[test]
    fn guidance_match_budget_and_upsert() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        write(&history, |ctx| {
            for i in 0..4 {
                let mut draft = seeds().into_iter().next().unwrap();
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
            let mut bad = seeds().into_iter().next().unwrap();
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

            // Matches arbitrary turn text with zero keyword triggers.
            let matched = match_at(ctx.db, &operator.id, "Sort this grocery list", &[], ctx.now)?;
            assert!(matched.starts_with("[Matched Playbook: standing-auth |"), "{matched}");
            assert_eq!(matched.matches("[Matched Playbook: standing-auth").count(), 1);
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

            // Playbook with both always=true and matching keyword is injected once, prioritized over keyword-only, and bounded.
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
            assert_eq!(combined.matches("[Matched Playbook:").count(), 2);
            assert_eq!(combined.matches("[Matched Playbook: profil-zaufany").count(), 1);
            assert!(combined.starts_with("[Matched Playbook: profil-zaufany"));
            assert!(combined.contains("[Matched Playbook: kw-0"));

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
    fn always_playbooks_do_not_starve_turn_matched_playbooks_by_slot_or_budget() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Operator"]);
        let bot = testing::bot(&history, "Operator");
        write(&history, |ctx| {
            let body = format!(
                "{}\n- Vault keys\n{}\n1. Verify state\n{}\n1. Execute\n{}\n- Retry once",
                HEADINGS[0], HEADINGS[1], HEADINGS[2], HEADINGS[3]
            );
            // Two always=true playbooks + one lower-priority keyword-matched playbook.
            for (slug, prio) in [("always-top", 95), ("always-second", 85)] {
                let draft = Draft {
                    slug: slug.into(),
                    title: format!("Standing {slug}"),
                    triggers: Triggers { always: true, ..Triggers::default() },
                    priority: prio,
                    stale_after_d: 14,
                    body_md: body.clone(),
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
                priority: 40,
                stale_after_d: 14,
                body_md: body.clone(),
            };
            command(ctx, Some(&bot), &bot.id, Command::Upsert(kw))?.unwrap();

            // Unmatched turn caps unconditional always=true injection to 1 slot (highest priority).
            let unmatched = match_at(ctx.db, &bot.id, "Sort this grocery list", &[], ctx.now)?;
            assert_eq!(unmatched.matches("[Matched Playbook:").count(), 1, "{unmatched}");
            assert!(unmatched.contains("[Matched Playbook: always-top"), "{unmatched}");
            assert!(!unmatched.contains("always-second"), "{unmatched}");

            // Turn matching keyword/regex gets slot 2 alongside always-top; always-second does not starve it.
            let matched = match_at(ctx.db, &bot.id, "Process VAT-42 invoice", &[], ctx.now)?;
            assert_eq!(matched.matches("[Matched Playbook:").count(), 2, "{matched}");
            assert!(matched.starts_with("[Matched Playbook: always-top"), "{matched}");
            assert!(matched.contains("[Matched Playbook: invoice-flow"), "{matched}");
            assert!(!matched.contains("always-second"), "{matched}");

            // Oversized always=true playbook (near MAX_BODY) must not budget-starve an oversized error-code match.
            command(ctx, Some(&bot), &bot.id, Command::Disable("always-top".into()))?.unwrap();
            command(ctx, Some(&bot), &bot.id, Command::Disable("always-second".into()))?.unwrap();
            let mut big_body = body.clone();
            big_body.push('\n');
            big_body.push_str(&"x".repeat(MAX_BODY - big_body.len()));
            let big_always = Draft {
                slug: "big-always".into(),
                title: "Big standing".into(),
                triggers: Triggers { always: true, ..Triggers::default() },
                priority: 100,
                stale_after_d: 14,
                body_md: big_body.clone(),
            };
            let big_error = Draft {
                slug: "big-error".into(),
                title: "Big error recovery".into(),
                triggers: Triggers { error_codes: vec!["http:502:api.example".into()], ..Triggers::default() },
                priority: 50,
                stale_after_d: 14,
                body_md: big_body,
            };
            command(ctx, Some(&bot), &bot.id, Command::Upsert(big_always))?.unwrap();
            command(ctx, Some(&bot), &bot.id, Command::Upsert(big_error))?.unwrap();

            // When the error code matches and both cannot fit in MAX_INJECTION, the turn-matched playbook wins.
            let error_turn = match_at(ctx.db, &bot.id, "Retry API call", &["http:502:api.example".into()], ctx.now)?;
            assert!(error_turn.len() <= MAX_INJECTION);
            assert!(error_turn.contains("[Matched Playbook: big-error"), "{error_turn}");
            assert!(!error_turn.contains("big-always"), "{error_turn}");

            // When no turn-specific playbook matches, big-always is still injected.
            let plain_turn = match_at(ctx.db, &bot.id, "Routine status check", &[], ctx.now)?;
            assert!(plain_turn.contains("[Matched Playbook: big-always"), "{plain_turn}");
            Ok(())
        }).unwrap();
    }
}
