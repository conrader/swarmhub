//! Bots on the server: who they are, what they write to each other, when they plan to come back, and what they
//! promised (`docs/bot-communication.md`).
//!
//! A bot is the app's record: a name, instructions, an agent program and a model. The app registers its bots
//! here (`routes`), so the workspace can type a message into a bot's agent, and start that agent when it is not
//! running, with no app connected. An app that registers no bot gets none of this: no note is added to any
//! task and no command below does anything.
//!
//! - `rules`: the messages between bots (ask, tell, hand off, reply, accept, decline), who owns a piece of work,
//!   how every ask and hand-off ends, the limits, and what a stop ends. Everything there is one SQLite
//!   transaction that writes rows; nothing in it talks to Herdr Core.
//! - `plans`: planned check-ins, open promises, and what the main bot is told about.
//! - `desk`: what does talk to Core. It types what `rules` and `plans` left in the outbox into the bots' agents,
//!   starts an agent that is not running, reads the replies agents save, and runs the clocks.
//! - `cli`: `swarmhub-herdr bot|checkin|promise …`, run by an agent in its own terminal, over the same road as
//!   `helper` and `project` (socket, or files for a sandboxed command).
//! - `routes`: the API and the event stream for the app.

use crate::history::{History, StoreError, now};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

mod blocks;
mod review_merge;
pub(crate) mod admin;
pub(crate) mod board;
pub(crate) mod browser;
pub(crate) mod card_defaults;
pub(crate) mod card_fallback;
pub(crate) mod card_life;
mod stalls;
pub(crate) mod quiet_turns;
pub(crate) mod rotation;
pub(crate) mod helper_followups;
mod ci;
pub(crate) mod coalesce;
pub(crate) mod completions;
pub(crate) mod cli;
pub(crate) mod create;
pub(crate) mod desk;
pub(crate) mod fleet_todos;
pub(crate) mod goals;
pub(crate) mod inbox;
pub(crate) mod live_watchdog;
pub(crate) mod memory;
pub(crate) mod missions;
pub(crate) mod mcp;
pub(crate) mod notes;
pub(crate) mod playbooks;
pub(crate) mod plans;
#[cfg(test)]
mod poll_query_tests;
pub(crate) mod quota_fallback;
pub(crate) mod retired;
mod routes;
pub(crate) mod rules;
pub(crate) mod starter;
pub(crate) mod circuit_breaker;
pub(crate) mod subtasks;
pub(crate) mod text_question;
pub(crate) mod todo_autotrack;
pub(crate) mod dialogs;
mod todo_questions;
pub(crate) mod todo_waits;
pub(crate) mod todos;
pub(crate) mod turn_guard;
pub(crate) mod unstarted;

pub(crate) use cli::Ask;
pub(crate) use desk::{answer, ended_at_prompt, session_ended, start_serving, stopped_agent};
pub(crate) use plans::rezone as rezone_plans;
pub(crate) use routes::{BotsCache, routes};

/// How an agent's shell reaches the commands: the workspace's own program, so an agent started by another
/// build of it still talks to this one.
pub(crate) fn command() -> String {
    // The notes name it about twenty times and share one task of limited size. A test binary's own path is as long
    // as the checkout it was built in, so what fits would depend on the machine: tests use an installed one's path.
    if cfg!(test) {
        return "/home/ada/.local/bin/swarmhub-herdr".to_owned();
    }
    static COMMAND: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    COMMAND
        .get_or_init(|| {
            let own = std::env::current_exe().ok();
            let named = own
                .as_deref()
                .and_then(|path| path.file_name())
                .and_then(|name| name.to_str())
                .unwrap_or("swarmhub-herdr");
            // The plain name when that is what a shell would run anyway.
            let on_path = std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|folder| folder.join(named))
                    .find(|path| path.is_file())
            });
            match (own.as_deref(), on_path) {
                (Some(own), Some(found))
                    if std::fs::canonicalize(&found).ok().as_deref() == Some(own) =>
                {
                    named.to_owned()
                }
                (Some(own), _) => own
                    .to_str()
                    .filter(|path| !path.chars().any(|c| c.is_whitespace() || c == '\''))
                    .map_or_else(|| "swarmhub-herdr".to_owned(), str::to_owned),
                (None, _) => "swarmhub-herdr".to_owned(),
            }
        })
        .clone()
}

/// The time limits and the limits on messages, check-ins and promises. The defaults are the numbers of
/// `docs/bot-communication.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    /// An ask that is not answered this long after it was typed into the receiver's agent ends unanswered.
    pub ask_seconds: u64,
    /// A hand-off that is not accepted this long after it was typed ends unaccepted.
    pub handoff_accept_seconds: u64,
    /// Messages between the same two bots about one piece of work.
    pub pair_messages: u32,
    /// New messages (ask, tell, hand-off) one bot may send within `window_seconds`.
    pub messages_per_window: u32,
    pub window_seconds: u64,
    /// A message that could not be typed into the receiver's agent this long after it was sent is given up.
    pub deliver_seconds: u64,
    /// Two check-ins of one bot fire at least this far apart.
    pub checkin_gap_seconds: u64,
    pub checkins_per_bot: u32,
    /// A check-in whose agent has not answered after this long is recorded as unanswered.
    pub checkin_answer_seconds: u64,
    pub promises_per_bot: u32,
    /// An overdue promise is raised with the bot; this long after that, with the person.
    pub promise_grace_seconds: u64,
    /// The main bot gets at most one note about problems per this long.
    pub initiative_seconds: u64,
    /// Notify the main bot of an undeliverable job completion.
    pub completion_fallback_to_main: bool,
    pub auto_rotate_context_tokens: u64,
    pub auto_rotate_idle_context_tokens: u64,
    pub auto_rotate_idle_seconds: u64,
    pub stuck_waiting_goal_seconds: u64,
    /// The fallback IANA time zone when the workspace person has no saved zone.
    pub timezone: String,
    /// The model a bot or helper of each program starts on when it has none of its own. Key: the program kind
    /// ("codex", "claude", "gemini", "opencode", "antigravity").
    pub default_models: std::collections::BTreeMap<String, String>,
    /// Where a bot goes when its provider says its quota is used up, in order (`quota_fallback`).
    pub fallback_models: Vec<FallbackModel>,
}

/// One entry of the fleet's quota fallback list: a template and the model it starts on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FallbackModel {
    pub template: String,
    pub model: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ask_seconds: 600,
            handoff_accept_seconds: 300,
            pair_messages: 20,
            messages_per_window: 20,
            window_seconds: 600,
            deliver_seconds: 600,
            checkin_gap_seconds: 300,
            checkins_per_bot: 10,
            checkin_answer_seconds: 900,
            promises_per_bot: 20,
            promise_grace_seconds: 600,
            initiative_seconds: 300,
            completion_fallback_to_main: false,
            auto_rotate_context_tokens: 100_000,
            auto_rotate_idle_context_tokens: 90_000,
            auto_rotate_idle_seconds: 7200,
            stuck_waiting_goal_seconds: 7200,
            timezone: configured_server_timezone().unwrap_or_else(|| "UTC".to_owned()),
            default_models: std::collections::BTreeMap::new(),
            fallback_models: Vec::new(),
        }
    }
}

/// The lowest and highest value each number may be set to.
pub(crate) const BOUNDS: [(&str, u64, u64); 16] = [
    ("auto_rotate_context_tokens", 0, 100_000_000),
    ("auto_rotate_idle_context_tokens", 0, 100_000_000),
    ("auto_rotate_idle_seconds", 0, 31_536_000),
    ("stuck_waiting_goal_seconds", 1, 31_536_000),
    ("ask_seconds", 30, 86_400),
    ("handoff_accept_seconds", 30, 86_400),
    ("pair_messages", 2, 64),
    ("messages_per_window", 1, 100),
    ("window_seconds", 60, 86_400),
    ("deliver_seconds", 60, 3_600),
    ("checkin_gap_seconds", 60, 86_400),
    ("checkins_per_bot", 0, 50),
    ("checkin_answer_seconds", 60, 86_400),
    ("promises_per_bot", 0, 100),
    ("promise_grace_seconds", 30, 86_400),
    ("initiative_seconds", 30, 86_400),
];

pub(crate) fn configured_server_timezone() -> Option<String> {
    std::env::var("TZ")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/timezone").ok())
        .map(|zone| zone.trim().trim_start_matches(':').to_owned())
        .filter(|zone| zone.parse::<chrono_tz::Tz>().is_ok())
}

impl Settings {
    pub(crate) fn saved(db: &Connection) -> rusqlite::Result<Option<String>> {
        db.query_row(
            "SELECT value FROM bot_state WHERE key='settings'",
            [],
            |row| row.get(0),
        )
        .optional()
    }

    /// Older clients and persisted settings may include this retired field.
    /// All other unknown keys still fail validation.
    fn decode(mut value: serde_json::Value) -> serde_json::Result<Self> {
        if let Some(fields) = value.as_object_mut() {
            fields.remove("chain_bots");
        }
        serde_json::from_value(value)
    }

    pub(crate) fn load(db: &Connection) -> rusqlite::Result<Self> {
        let settings = Self::saved(db)?
            .and_then(|text| serde_json::from_str(&text).and_then(Self::decode).ok())
            .unwrap_or_default();
        Ok(settings)
    }

    /// Why these settings cannot be saved.
    pub(crate) fn problem(&self) -> Option<String> {
        let value = serde_json::to_value(self).ok()?;
        for (name, low, high) in BOUNDS {
            let number = value[name].as_u64().unwrap_or(0);
            if !(low..=high).contains(&number) {
                return Some(format!("{name} must be between {low} and {high}."));
            }
        }
        if self.timezone.parse::<chrono_tz::Tz>().is_err() {
            return Some("timezone must be an IANA time zone such as Europe/Warsaw.".into());
        }
        for (kind, model) in &self.default_models {
            if crate::runtimes::ModelAgent::from_tag(kind).is_none() {
                return Some(format!("default_models has no program {kind:?}."));
            }
            if model.is_empty() || model.chars().count() > 64 || model.chars().any(char::is_whitespace) {
                return Some(format!(
                    "default_models {kind} must be a model of at most 64 characters without spaces."
                ));
            }
        }
        if self.fallback_models.len() > 8 {
            return Some("fallback_models may list at most 8 models.".into());
        }
        for entry in &self.fallback_models {
            if entry.template.len() > 32 || !crate::core::valid_name(&entry.template) {
                return Some(format!("fallback_models has no template {:?}.", entry.template));
            }
            if crate::runtimes::retired_name(&entry.template) {
                return Some(format!("fallback_models: {}", crate::runtimes::GEMINI_RETIRED));
            }
            if entry.model.is_empty() || entry.model.chars().count() > 64 || entry.model.chars().any(char::is_whitespace) {
                return Some(format!(
                    "fallback_models {} must be a model of at most 64 characters without spaces.",
                    entry.template
                ));
            }
        }
        None
    }

    pub(crate) fn save(&self, db: &Connection) -> rusqlite::Result<()> {
        db.execute(
            "INSERT INTO bot_state (key,value) VALUES ('settings',?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [serde_json::to_string(self).unwrap_or_default()],
        )?;
        Ok(())
    }

    pub(crate) fn zone(&self) -> chrono_tz::Tz {
        self.timezone.parse().unwrap_or(chrono_tz::UTC)
    }
}

/// A bot as the app registered it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Bot {
    pub id: String,
    pub name: String,
    pub agent_name: String,
    pub main: bool,
    pub template: String,
    pub model: String,
    pub instructions: String,
    pub projects: Vec<i64>,
    /// It may write to other bots. Off: its messages are refused and it is told to ask the person.
    pub may_message: bool,
    /// Other bots may write to it.
    pub takes_messages: bool,
    /// Its planned check-ins fire, and (the main bot) it is told about problems.
    pub takes_initiative: bool,
    pub sleeping: bool,
    /// History entries for it may raise a notification.
    pub notifications: bool,
    /// When its provider is out of quota it works on the fleet's fallback model (`quota_fallback`).
    pub fallback: bool,
    #[serde(skip)]
    pub noted_launch: Option<String>,
    pub read_through: i64,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// One more on every change to its settings, whoever made it (`migrate-bot-revision.sql`). The app sends the
    /// revision it last read as `base_revision`, so a change made on the server is not overwritten by an old copy.
    pub revision: i64,
}

const BOT: &str = "id,name,agent_name,main,template,model,instructions,projects,may_message,takes_messages,takes_initiative,notifications,noted_launch,read_through,created_ms,updated_ms,sleeping,NOT EXISTS(SELECT 1 FROM bot_fallback_off WHERE bot=bots.id),coalesce((SELECT revision FROM bot_revisions WHERE bot=bots.id),0)";

fn read_bot(row: &Row<'_>) -> rusqlite::Result<Bot> {
    Ok(Bot {
        id: row.get(0)?,
        name: row.get(1)?,
        agent_name: row.get(2)?,
        main: row.get(3)?,
        template: row.get(4)?,
        model: row.get(5)?,
        instructions: row.get(6)?,
        projects: serde_json::from_str(&row.get::<_, String>(7)?).unwrap_or_default(),
        may_message: row.get(8)?,
        takes_messages: row.get(9)?,
        takes_initiative: row.get(10)?,
        notifications: row.get(11)?,
        noted_launch: row.get(12)?,
        read_through: row.get(13)?,
        created_ms: row.get(14)?,
        updated_ms: row.get(15)?,
        sleeping: row.get(16)?,
        fallback: row.get(17)?,
        revision: row.get(18)?,
    })
}

/// The registered bots, oldest first.
pub(crate) fn all(db: &Connection) -> rusqlite::Result<Vec<Bot>> {
    db.prepare_cached(&format!(
        "SELECT {BOT} FROM bots WHERE removed_ms IS NULL ORDER BY created_ms,id"
    ))?
    .query_map([], read_bot)?
    .collect()
}

pub(crate) fn one(db: &Connection, id: &str) -> rusqlite::Result<Option<Bot>> {
    db.prepare_cached(&format!(
        "SELECT {BOT} FROM bots WHERE id=?1 AND removed_ms IS NULL"
    ))?
    .query_row([id], read_bot)
    .optional()
}

/// A bot's name wherever it was removed since, for a line about something it did.
pub(crate) fn name_of(db: &Connection, id: &str) -> String {
    db.query_row("SELECT name FROM bots WHERE id=?1", [id], |row| row.get(0))
        .unwrap_or_else(|_| "a bot that was removed".to_owned())
}

pub(crate) fn main_bot(db: &Connection) -> rusqlite::Result<Option<Bot>> {
    db.prepare_cached(&format!(
        "SELECT {BOT} FROM bots WHERE main=1 AND removed_ms IS NULL ORDER BY updated_ms DESC LIMIT 1"
    ))?
    .query_row([], read_bot)
    .optional()
}

/// The end of an agent's name: the start of its bot's id, which stays when the bot is renamed.
pub(crate) fn suffix(name: &str) -> &str {
    name.rsplit('-').next().unwrap_or(name)
}

/// The name a bot's agent runs under, as the app derives it: the bot's name in lowercase letters, digits and
/// dashes, then the first six letters and digits of its id.
pub(crate) fn agent_name(name: &str, id: &str) -> String {
    let tail: String = id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .take(6)
        .collect();
    let mut slug = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let room = 32usize.saturating_sub(tail.len() + 1);
    let mut slug: String = slug.trim_end_matches('-').chars().take(room).collect();
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        format!("agent-{tail}")
    } else {
        format!("{slug}-{tail}")
    }
}

/// The bot an agent of this name belongs to: the same name, or the same id ending after a rename.
pub(crate) fn of_agent(db: &Connection, agent: &str) -> rusqlite::Result<Option<Bot>> {
    let bots = all(db)?;
    Ok(bots
        .iter()
        .find(|bot| bot.agent_name == agent)
        .or_else(|| {
            bots.iter()
                .find(|bot| agent.contains('-') && suffix(&bot.agent_name) == suffix(agent))
        })
        .cloned())
}

/// Who runs a command: a bot's own agent, a helper, or an agent of no registered bot.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Who {
    Bot(Box<Bot>),
    Helper,
    Nobody,
}

pub(crate) fn of_launch(db: &Connection, key: &str) -> rusqlite::Result<Who> {
    let launch: Option<(i64, String, Option<String>)> = db
        .query_row(
            "SELECT id,agent,parent_bot_id FROM journal WHERE launch_key=?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((launch, agent, parent_bot_id)) = launch else {
        return Ok(Who::Nobody);
    };
    let helper: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM helpers WHERE launch=?1)",
        [launch],
        |row| row.get(0),
    )?;
    if helper {
        return Ok(Who::Helper);
    }
    // Authoritative match via bots.noted_launch handles renamed bots even when agent_name diverged.
    if let Some(bot) = db
        .prepare_cached(&format!(
            "SELECT {BOT} FROM bots WHERE noted_launch=?1 AND removed_ms IS NULL LIMIT 1"
        ))?
        .query_row([key], read_bot)
        .optional()?
    {
        return Ok(Who::Bot(Box::new(bot)));
    }
    // Non-helper launch with explicit parent_bot_id (e.g., workspace-bound session after rename).
    if let Some(ref pid) = parent_bot_id
        && let Some(bot) = one(db, pid)?
    {
        return Ok(Who::Bot(Box::new(bot)));
    }
    Ok(of_agent(db, &agent)?.map_or(Who::Nobody, |bot| Who::Bot(Box::new(bot))))
}

/// The registered bot that started this helper launch, if any.
pub(crate) fn helper_parent_bot(db: &Connection, key: &str) -> rusqlite::Result<Option<Bot>> {
    let parent: Option<(Option<String>, String)> = db
        .query_row(
            "SELECT j.parent_bot_id, h.parent_key
             FROM helpers h
             JOIN journal j ON j.id = h.launch
             WHERE j.launch_key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((parent_bot_id, parent_key)) = parent else {
        return Ok(None);
    };
    if let Some(id) = parent_bot_id.as_deref().filter(|id| !id.is_empty())
        && let Some(bot) = one(db, id)?
    {
        return Ok(Some(bot));
    }
    match of_launch(db, &parent_key)? {
        Who::Bot(bot) => Ok(Some(*bot)),
        _ => Ok(None),
    }
}

/// What the app sends for one bot. A field that is left out keeps its value; a new bot gets the defaults.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registration {
    #[serde(default)]
    pub expected_tool_review: bool,
    #[serde(skip)]
    pub(crate) verified_role: Option<crate::bot_agent_settings::ReviewedRole>,
    pub id: String,
    pub name: Option<String>,
    pub agent_name: Option<String>,
    pub main: Option<bool>,
    pub template: Option<String>,
    pub model: Option<String>,
    pub instructions: Option<String>,
    pub projects: Option<Vec<i64>>,
    pub may_message: Option<bool>,
    pub takes_messages: Option<bool>,
    pub takes_initiative: Option<bool>,
    #[serde(default)]
    pub sleeping: Option<bool>,
    pub notifications: Option<bool>,
    #[serde(default)]
    pub fallback: Option<bool>,
    /// The mission a new bot starts with (`missions`). Ignored for a bot the server already has.
    #[serde(default)]
    pub mission: Option<String>,
    /// The bot's revision when the app last read it. When the bot changed since, a field the request changes that
    /// was changed on the server too is refused (`Refused::Conflict`); the others are saved. None: today's behaviour.
    #[serde(default)]
    pub base_revision: Option<i64>,
    /// The values the request's fields had when the app last read the bot. Without one, a field sent on a stale
    /// base is refused whenever it differs from the server's.
    #[serde(default)]
    pub base: Option<Base>,
}

/// The fields of a bot as the app last read them (`Registration::base`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Base {
    pub name: Option<String>,
    pub template: Option<String>,
    pub model: Option<String>,
    pub instructions: Option<String>,
    pub projects: Option<Vec<i64>>,
    pub main: Option<bool>,
    pub may_message: Option<bool>,
    pub takes_messages: Option<bool>,
    pub takes_initiative: Option<bool>,
    pub sleeping: Option<bool>,
    pub notifications: Option<bool>,
    pub fallback: Option<bool>,
}

/// Why a registration was not saved.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The request is malformed: what to send instead.
    Invalid(String),
    /// A field the request changes was changed on the server since the app read the bot: the bot as it is now.
    Conflict(Box<Bot>),
    /// A revisioned registration (`base_revision` set) targeted a bot that was removed on the server: it stays
    /// removed rather than being recreated or failing a batch with missing required fields. The bot as it was.
    Removed(Box<Bot>),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Invalid(why) => f.write_str(why),
            Refused::Conflict(bot) => write!(f, "{} was changed on the server since it was read.", bot.name),
            Refused::Removed(bot) => write!(f, "{} was removed on the server.", bot.name),
        }
    }
}

/// A field the request changes on a stale base, that was also changed on the server since: compared with the
/// request's base value when it gave one, otherwise any difference from the server's value counts.
fn conflicts(wanted: &Registration, before: &Bot) -> bool {
    if wanted.base_revision.is_none_or(|read| read >= before.revision) {
        return false;
    }
    fn clash<T: PartialEq>(sent: Option<T>, base: Option<T>, current: T) -> bool {
        sent.is_some_and(|sent| sent != current && base.is_none_or(|base| base != current))
    }
    fn text(value: &Option<String>) -> Option<&str> {
        value.as_deref().map(str::trim)
    }
    let base = wanted.base.as_ref();
    let base_text = |field: fn(&Base) -> &Option<String>| base.and_then(|b| text(field(b)));
    let base_flag = |field: fn(&Base) -> Option<bool>| base.and_then(field);
    clash(text(&wanted.name), base_text(|b| &b.name), before.name.as_str())
        || clash(text(&wanted.template), base_text(|b| &b.template), before.template.as_str())
        || clash(text(&wanted.model), base_text(|b| &b.model), before.model.as_str())
        || clash(text(&wanted.instructions), base_text(|b| &b.instructions), before.instructions.as_str())
        || clash(wanted.projects.as_ref(), base.and_then(|b| b.projects.as_ref()), &before.projects)
        || clash(wanted.main, base_flag(|b| b.main), before.main)
        || clash(wanted.may_message, base_flag(|b| b.may_message), before.may_message)
        || clash(wanted.takes_messages, base_flag(|b| b.takes_messages), before.takes_messages)
        || clash(wanted.takes_initiative, base_flag(|b| b.takes_initiative), before.takes_initiative)
        || clash(wanted.sleeping, base_flag(|b| b.sleeping), before.sleeping)
        || clash(wanted.notifications, base_flag(|b| b.notifications), before.notifications)
        || clash(wanted.fallback, base_flag(|b| b.fallback), before.fallback)
}

pub(crate) const ID_SHAPE: &str =
    "Give each bot an id of 1 to 64 letters, digits and dashes that stays the same for that bot.";
pub(crate) const NAME_SHAPE: &str = "Give the bot a name of 1 to 40 characters on one line.";
pub(crate) const TEXT_SHAPE: &str = "Use plain text: up to 32 characters for a template, 160 for a model and 12 KB for instructions.";

pub(crate) fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn plain(text: &str, limit: usize) -> bool {
    text.len() <= limit
        && !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
}

/// Saves one bot as the app describes it and gives it back, with what changed that the rules care about.
pub(crate) fn register(
    db: &Connection,
    wanted: &Registration,
    at: i64,
) -> rusqlite::Result<Result<(Bot, Change), Refused>> {
    let id = wanted.id.to_ascii_lowercase();
    if !valid_id(&id) {
        return Ok(Err(Refused::Invalid(ID_SHAPE.into())));
    }
    let role = crate::bot_agent_settings::ReviewedRole::load(db, &id)?;
    if wanted.expected_tool_review || role.is_some() {
        let policy = crate::bot_agent_settings::for_bot(db, &id)?;
        if !policy.review_every_tool || policy.auto_mode
            || (wanted.expected_tool_review && (role.is_none() || role != wanted.verified_role))
        {
            return Ok(Err(Refused::Invalid(crate::bot_agent_settings::ROLE_UNAVAILABLE.into())));
        }
    }
    let before = one(db, &id)?;
    if before.is_none() && wanted.base_revision.is_some() {
        let removed = db
            .prepare_cached(&format!("SELECT {BOT} FROM bots WHERE id=?1 AND removed_ms IS NOT NULL"))?
            .query_row([&id], read_bot)
            .optional()?;
        if let Some(removed) = removed {
            return Ok(Err(Refused::Removed(Box::new(removed))));
        }
    }
    if let Some(before) = before.as_ref().filter(|before| conflicts(wanted, before)) {
        return Ok(Err(Refused::Conflict(Box::new(before.clone()))));
    }
    let name = match (wanted.name.as_deref().map(str::trim), &before) {
        (Some(name), _) => name.to_owned(),
        (None, Some(before)) => before.name.clone(),
        (None, None) => return Ok(Err(Refused::Invalid(NAME_SHAPE.into()))),
    };
    if name.is_empty() || name.chars().count() > 40 || name.chars().any(char::is_control) {
        return Ok(Err(Refused::Invalid(NAME_SHAPE.into())));
    }
    let keep = |new: Option<&String>, old: Option<&String>| {
        new.or(old)
            .map(|text| text.trim().to_owned())
            .unwrap_or_default()
    };
    let template = keep(
        wanted.template.as_ref(),
        before.as_ref().map(|b| &b.template),
    );
    if let Some(role) = &role
        && (template != role.template || (before.is_none() && !wanted.expected_tool_review))
    {
        return Ok(Err(Refused::Invalid(crate::bot_agent_settings::ROLE_UNAVAILABLE.into())));
    }
    let model = keep(wanted.model.as_ref(), before.as_ref().map(|b| &b.model));
    let instructions = keep(
        wanted.instructions.as_ref(),
        before.as_ref().map(|b| &b.instructions),
    );
    if !plain(&template, 32) || !plain(&model, 160) || !plain(&instructions, 12 * 1024) {
        return Ok(Err(Refused::Invalid(TEXT_SHAPE.into())));
    }
    // Gemini CLI is retired: no bot is created on it or moved to it (`runtimes::GEMINI`).
    if crate::runtimes::retired_name(&template) && before.as_ref().is_none_or(|b| b.template != template) {
        return Ok(Err(Refused::Invalid(crate::runtimes::GEMINI_RETIRED.into())));
    }
    // A registration can restore a removed ID or come from an older app that
    // sends a new slug on rename. The runtime keeps its original journal identity.
    let agent = match (&before, &wanted.agent_name) {
        (Some(existing), _) => existing.agent_name.clone(),
        (None, Some(agent)) => agent.trim().to_owned(),
        (None, None) => agent_name(&name, &id),
    };
    if !crate::core::valid_name(&agent) {
        return Ok(Err(Refused::Invalid(
            "agent_name must be 1 to 32 lowercase letters, digits, dots, dashes or underscores."
                .into(),
        )));
    }
    let projects = wanted
        .projects
        .clone()
        .or_else(|| before.as_ref().map(|b| b.projects.clone()))
        .unwrap_or_default();
    if projects.len() > 64 {
        return Ok(Err(Refused::Invalid("A bot can be given at most 64 projects.".into())));
    }
    if wanted.projects.is_some() {
        for id in &projects {
            if crate::projects::one(db, *id)?.is_none() {
                return Ok(Err(Refused::Invalid("A selected project is unavailable. Refresh the project list.".into())));
            }
        }
    }
    let flag = |new: Option<bool>, old: Option<bool>, default: bool| new.or(old).unwrap_or(default);
    let bot = Bot {
        id: id.clone(),
        name,
        agent_name: agent,
        main: flag(wanted.main, before.as_ref().map(|b| b.main), false),
        template,
        model,
        instructions,
        projects,
        may_message: flag(
            wanted.may_message,
            before.as_ref().map(|b| b.may_message),
            true,
        ),
        takes_messages: flag(
            wanted.takes_messages,
            before.as_ref().map(|b| b.takes_messages),
            true,
        ),
        takes_initiative: flag(
            wanted.takes_initiative,
            before.as_ref().map(|b| b.takes_initiative),
            true,
        ),
        sleeping: flag(wanted.sleeping, before.as_ref().map(|b| b.sleeping), false),
        notifications: flag(
            wanted.notifications,
            before.as_ref().map(|b| b.notifications),
            true,
        ),
        fallback: flag(wanted.fallback, before.as_ref().map(|b| b.fallback), true),
        noted_launch: before.as_ref().and_then(|b| b.noted_launch.clone()),
        read_through: before.as_ref().map_or(0, |b| b.read_through),
        created_ms: before.as_ref().map_or(at, |b| b.created_ms),
        updated_ms: at,
        revision: before.as_ref().map_or(0, |b| b.revision),
    };
    if before.as_ref()
        == Some(&Bot {
            updated_ms: before.as_ref().map_or(at, |b| b.updated_ms),
            ..bot.clone()
        })
    {
        return Ok(Ok((before.unwrap_or(bot), Change::default())));
    }
    db.execute_batch("SAVEPOINT bot_register")?;
    let outcome: rusqlite::Result<(Bot, Change)> = (|| {
        // One main bot per server: the newest choice wins.
        if bot.main {
            db.execute(
                "UPDATE bots SET main=0,updated_ms=?2 WHERE main=1 AND id!=?1",
                params![bot.id, at],
            )?;
        }
        if bot.fallback {
            db.execute("DELETE FROM bot_fallback_off WHERE bot=?1", [&bot.id])?;
        } else {
            db.execute("INSERT OR IGNORE INTO bot_fallback_off(bot) VALUES(?1)", [&bot.id])?;
        }
        db.execute(
            "INSERT INTO bots (id,name,agent_name,main,template,model,instructions,projects,may_message,
                               takes_messages,takes_initiative,notifications,created_ms,updated_ms,removed_ms,sleeping)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,NULL,?15)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name,main=excluded.main,
               template=excluded.template,model=excluded.model,instructions=excluded.instructions,
               projects=excluded.projects,may_message=excluded.may_message,takes_messages=excluded.takes_messages,
               takes_initiative=excluded.takes_initiative,notifications=excluded.notifications,
               updated_ms=excluded.updated_ms,removed_ms=NULL,sleeping=excluded.sleeping",
            params![
                bot.id,
                bot.name,
                bot.agent_name,
                bot.main,
                bot.template,
                bot.model,
                bot.instructions,
                serde_json::to_string(&bot.projects).unwrap_or_else(|_| "[]".into()),
                bot.may_message,
                bot.takes_messages,
                bot.takes_initiative,
                bot.notifications,
                bot.created_ms,
                at,
                bot.sleeping
            ],
        )?;
        if let Some(old) = before.as_ref().filter(|old| old.name != bot.name) {
            migrate_renamed_bot_grants(db, &bot.id, &old.name, &bot.name, at)?;
        }
        // Read back after the triggers that count the revision have run.
        let bot = one(db, &bot.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if !bot.sleeping && before.as_ref().is_some_and(|b| b.sleeping) {
            crate::routines::skip_sleeping_interval(db, &bot, at)?;
            // Restore sleep-deferred outcomes before the desk can observe a busy agent.
            // They need the same wake timestamp and delivery window as pending work.
            db.execute("UPDATE bot_outbox SET state='pending',detail=NULL
                WHERE bot=?1 AND state='deferred' AND cause='outcome'
                  AND detail='Waiting for the bot to wake.'", [&bot.id])?;
            // Pending work held by sleep gets a normal delivery window when its recipient returns.
            let window = rules::seconds(Settings::load(db)?.deliver_seconds).max(rules::MIN_WAKE_GRACE_MS);
            db.execute("INSERT INTO bot_outbox_wake(outbox,wake_ms)
                SELECT id,?2 FROM bot_outbox WHERE bot=?1 AND state='pending'
                ON CONFLICT(outbox) DO UPDATE SET wake_ms=excluded.wake_ms", params![bot.id, at])?;
            db.execute("UPDATE bot_outbox SET give_up_ms=max(coalesce(
                (SELECT original_deadline_ms FROM bot_outbox_busy WHERE outbox=bot_outbox.id),give_up_ms),?2)
                WHERE bot=?1 AND state='pending'", params![bot.id, at.saturating_add(window)])?;
            db.execute("DELETE FROM bot_outbox_busy WHERE outbox IN
                (SELECT id FROM bot_outbox WHERE bot=?1 AND state='pending')", [&bot.id])?;
        }
        if bot.sleeping || !bot.takes_initiative { missions::hold_untyped(db, &bot.id)?; }
        let change = Change {
            messaging_off: before.as_ref().is_some_and(|b| b.may_message) && !bot.may_message,
        };
        db.execute_batch("RELEASE SAVEPOINT bot_register")?;
        Ok((bot, change))
    })();
    match outcome {
        Ok(result) => Ok(Ok(result)),
        Err(err) => {
            let _ = db.execute_batch("ROLLBACK TO SAVEPOINT bot_register; RELEASE SAVEPOINT bot_register");
            Err(err)
        }
    }
}

#[derive(Clone, Copy)]
enum GrantColumns {
    /// `(account_id, bot_name, access, updated_ms)`
    Basic,
    /// `(account_id, bot_name, access, allow_groups, updated_ms)`
    WithGroups,
    /// `(account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)`
    WithGroupsAndAllowlist,
    /// `(account_id, bot_name, access, repo_scope, repo_allowlist, updated_ms)`
    WithRepos,
}

impl GrantColumns {
    /// Every kind reads as `GrantRow`; a column its table lacks reads as empty.
    fn select(self) -> &'static str {
        match self {
            Self::Basic => "account_id, bot_name, access, 0, NULL, updated_ms, NULL, NULL",
            Self::WithGroups => "account_id, bot_name, access, allow_groups, NULL, updated_ms, NULL, NULL",
            Self::WithGroupsAndAllowlist => {
                "account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms, NULL, NULL"
            }
            Self::WithRepos => "account_id, bot_name, access, 0, NULL, updated_ms, repo_scope, repo_allowlist",
        }
    }
}

/// Every integration permission table keyed by `bot_name` instead of `bots.id`.
const INTEGRATION_GRANT_TABLES: [(&str, GrantColumns); 9] = [
    ("whatsapp_bot_grants", GrantColumns::WithGroups),
    ("gmail_bot_grants", GrantColumns::Basic),
    ("gdrive_bot_grants", GrantColumns::Basic),
    ("gcal_bot_grants", GrantColumns::Basic),
    ("github_bot_grants", GrantColumns::WithRepos),
    ("telegram_grants", GrantColumns::WithGroupsAndAllowlist),
    ("line_bot_grants", GrantColumns::WithGroupsAndAllowlist),
    ("wechat_bot_grants", GrantColumns::WithGroupsAndAllowlist),
    ("messenger_bot_grants", GrantColumns::WithGroupsAndAllowlist),
];

/// Draft tables keyed by `bot_name` where active (`pending`/`approved`) rows trigger bot notifications.
const INTEGRATION_DRAFT_TABLES: [&str; 6] = [
    "whatsapp_outbound_drafts",
    "telegram_drafts",
    "line_drafts",
    "wechat_drafts",
    "messenger_drafts",
    "github_drafts",
];

#[derive(Clone, Debug)]
struct GrantRow {
    account_id: String,
    bot_name: String,
    access: String,
    allow_groups: i64,
    chat_allowlist: Option<String>,
    updated_ms: i64,
    repo_scope: Option<String>,
    repo_allowlist: Option<String>,
}

fn table_exists(db: &Connection, table: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )
}

fn load_grant_rows_by_name(
    db: &Connection,
    table: &str,
    cols: GrantColumns,
    bot_name: &str,
) -> rusqlite::Result<Vec<GrantRow>> {
    let sql = format!(
        "SELECT {}
         FROM {table}
         WHERE lower(bot_name) = lower(?1)
         ORDER BY account_id ASC, updated_ms DESC, bot_name ASC",
        cols.select()
    );
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt
        .query_map([bot_name], |row| {
            Ok(GrantRow {
                account_id: row.get(0)?,
                bot_name: row.get(1)?,
                access: row.get(2)?,
                allow_groups: row.get(3)?,
                chat_allowlist: row.get(4)?,
                updated_ms: row.get(5)?,
                repo_scope: row.get(6)?,
                repo_allowlist: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_grant_rows_for_account_and_name(
    db: &Connection,
    table: &str,
    cols: GrantColumns,
    account_id: &str,
    bot_name: &str,
) -> rusqlite::Result<Vec<GrantRow>> {
    let sql = format!(
        "SELECT {}
         FROM {table}
         WHERE account_id = ?1 AND lower(bot_name) = lower(?2)
         ORDER BY updated_ms DESC, bot_name ASC",
        cols.select()
    );
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt
        .query_map(params![account_id, bot_name], |row| {
            Ok(GrantRow {
                account_id: row.get(0)?,
                bot_name: row.get(1)?,
                access: row.get(2)?,
                allow_groups: row.get(3)?,
                chat_allowlist: row.get(4)?,
                updated_ms: row.get(5)?,
                repo_scope: row.get(6)?,
                repo_allowlist: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Picks the canonical winning row when a case-sensitive grant table contains multiple case
/// variants for the same `(account_id, lower(bot_name))`:
/// newest `updated_ms` > exact name match > non-'none' access > lexicographical `bot_name`.
/// Matches runtime lookup order (`ORDER BY (lower(bot_name) = lower(?2)) DESC, updated_ms DESC`)
/// so a newer revocation is never resurrected and a newer active grant is never masked by an older
/// exact-case `'none'` row.
fn pick_best_grant_row(mut rows: Vec<GrantRow>, preferred_exact: &str) -> GrantRow {
    rows.sort_by(|a, b| {
        let a_exact = a.bot_name == preferred_exact;
        let b_exact = b.bot_name == preferred_exact;
        let a_active = a.access != "none";
        let b_active = b.access != "none";
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| b_exact.cmp(&a_exact))
            .then_with(|| b_active.cmp(&a_active))
            .then_with(|| a.bot_name.cmp(&b.bot_name))
    });
    rows.into_iter().next().expect("non-empty grant rows")
}

fn insert_grant_row(
    db: &Connection,
    table: &str,
    cols: GrantColumns,
    row: &GrantRow,
    canonical_name: &str,
    at: i64,
) -> rusqlite::Result<()> {
    let updated_ms = row.updated_ms.max(at);
    match cols {
        GrantColumns::Basic => {
            db.execute(
                &format!(
                    "INSERT INTO {table} (account_id, bot_name, access, updated_ms)
                     VALUES (?1, ?2, ?3, ?4)"
                ),
                params![row.account_id, canonical_name, row.access, updated_ms],
            )?;
        }
        GrantColumns::WithGroups => {
            db.execute(
                &format!(
                    "INSERT INTO {table} (account_id, bot_name, access, allow_groups, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)"
                ),
                params![
                    row.account_id,
                    canonical_name,
                    row.access,
                    row.allow_groups,
                    updated_ms
                ],
            )?;
        }
        GrantColumns::WithGroupsAndAllowlist => {
            db.execute(
                &format!(
                    "INSERT INTO {table} (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
                ),
                params![
                    row.account_id,
                    canonical_name,
                    row.access,
                    row.allow_groups,
                    row.chat_allowlist,
                    updated_ms
                ],
            )?;
        }
        GrantColumns::WithRepos => {
            db.execute(
                &format!(
                    "INSERT INTO {table} (account_id, bot_name, access, repo_scope, repo_allowlist, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
                ),
                params![
                    row.account_id,
                    canonical_name,
                    row.access,
                    row.repo_scope,
                    row.repo_allowlist,
                    updated_ms
                ],
            )?;
        }
    }
    Ok(())
}

/// Atomically migrates every `bot_name`-keyed integration grant (and active draft) row when a bot
/// is renamed from `old_name` to `new_name` inside the active SQLite transaction/savepoint.
fn migrate_renamed_bot_grants(
    db: &Connection,
    bot_id: &str,
    old_name: &str,
    new_name: &str,
    at: i64,
) -> rusqlite::Result<()> {
    if old_name == new_name {
        return Ok(());
    }
    let same_ci = old_name.eq_ignore_ascii_case(new_name);
    let other_uses_old: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bots WHERE id != ?1 AND removed_ms IS NULL AND lower(name) = lower(?2))",
        params![bot_id, old_name],
        |row| row.get(0),
    )?;
    let other_uses_new: bool = if same_ci {
        other_uses_old
    } else {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bots WHERE id != ?1 AND removed_ms IS NULL AND lower(name) = lower(?2))",
            params![bot_id, new_name],
            |row| row.get(0),
        )?
    };

    for (table, cols) in INTEGRATION_GRANT_TABLES {
        if !table_exists(db, table)? {
            continue;
        }
        let source_rows = load_grant_rows_by_name(db, table, cols, old_name)?;
        if source_rows.is_empty() {
            continue;
        }
        let mut by_account: std::collections::BTreeMap<String, Vec<GrantRow>> =
            std::collections::BTreeMap::new();
        for row in source_rows {
            by_account.entry(row.account_id.clone()).or_default().push(row);
        }

        if same_ci {
            // Case-only rename (e.g. "reactor" -> "Reactor"): only canonicalize when no other
            // active bot shares the case-insensitive name.
            if !other_uses_old {
                for (account_id, rows) in by_account {
                    let winner = pick_best_grant_row(rows, old_name);
                    db.execute(
                        &format!(
                            "DELETE FROM {table} WHERE account_id = ?1 AND lower(bot_name) = lower(?2)"
                        ),
                        params![account_id, old_name],
                    )?;
                    insert_grant_row(db, table, cols, &winner, new_name, at)?;
                }
            }
            continue;
        }

        for (account_id, rows) in by_account {
            let source = pick_best_grant_row(rows, old_name);
            let dest_rows = load_grant_rows_for_account_and_name(db, table, cols, &account_id, new_name)?;
            let existing = if dest_rows.is_empty() {
                None
            } else {
                Some(pick_best_grant_row(dest_rows, new_name))
            };

            let winner = match existing {
                _ if other_uses_new => None,
                Some(dest) => match source.updated_ms.cmp(&dest.updated_ms) {
                    std::cmp::Ordering::Greater => Some(source),
                    std::cmp::Ordering::Less => Some(dest),
                    std::cmp::Ordering::Equal => {
                        if dest.access != "none" && source.access == "none" {
                            Some(dest)
                        } else {
                            Some(source)
                        }
                    }
                },
                None => Some(source),
            };

            if !other_uses_old {
                db.execute(
                    &format!(
                        "DELETE FROM {table} WHERE account_id = ?1 AND lower(bot_name) = lower(?2)"
                    ),
                    params![account_id, old_name],
                )?;
            }

            if let Some(chosen) = winner {
                db.execute(
                    &format!(
                        "DELETE FROM {table} WHERE account_id = ?1 AND lower(bot_name) = lower(?2)"
                    ),
                    params![account_id, new_name],
                )?;
                insert_grant_row(db, table, cols, &chosen, new_name, at)?;
            }
        }
    }

    if !other_uses_old {
        for table in INTEGRATION_DRAFT_TABLES {
            if !table_exists(db, table)? {
                continue;
            }
            db.execute(
                &format!(
                    "UPDATE {table} SET bot_name = ?2
                     WHERE status IN ('pending', 'approved')
                       AND lower(bot_name) = lower(?1)"
                ),
                params![old_name, new_name],
            )?;
        }
    }
    Ok(())
}

/// What a registration changed that ends something.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Change {
    /// "May message other bots" was turned off: the exchanges the bot is part of end.
    pub messaging_off: bool,
}

/// Remembers that the agent of this launch was given the notes for bots.
pub(crate) fn noted(history: &History, bot: &str, key: &str) -> Result<(), StoreError> {
    let db = history.db()?;
    db.execute(
        "UPDATE bots SET noted_launch=?2 WHERE id=?1",
        params![bot, key],
    )?;
    starter::note_launch_offers(&db, bot, key)?;
    Ok(())
}

/// The note a new agent of a registered bot reads with its first task, and the bot it is for. `None` for an
/// agent of no registered bot, which is told nothing.
#[cfg_attr(not(test), expect(dead_code))]
pub(crate) fn launch_note(
    w: &crate::Workspace,
    agent: &str,
) -> Result<Option<(String, String)>, StoreError> {
    launch_note_for(w, agent, &[])
}

/// Same as `launch_note`, with the distinct AI programs connected on this server so the main bot knows when
/// cross-AI review can be proposed. Kept free of volatile per-launch state (peers, sleeping bots, standing
/// mission, Browser Box holder) so Standing instructions + `notes::standing` stay byte-identical across
/// rotated sessions; see [`launch_dynamic_note`] for the trailing dynamic block appended at the tail of Turn 1.
pub(crate) fn launch_note_for(
    w: &crate::Workspace,
    agent: &str,
    connected_ais: &[String],
) -> Result<Option<(String, String)>, StoreError> {
    let db = w.history.db()?;
    let Some(bot) = of_agent(&db, agent)? else {
        return Ok(None);
    };
    let policy = crate::bot_agent_settings::EffectivePolicy::load(&db, &bot.id)?;
    let playbooks = playbooks::enabled_summaries(&db, &bot.id)?;
    let note = notes::standing_with_playbooks(
        &bot,
        &command(),
        w.fleet_authority().configured().is_ok(),
        policy,
        connected_ais,
        &playbooks,
    );
    Ok(Some((bot.id.clone(), note)))
}

/// Volatile per-launch context (active peers, sleeping peers, standing mission, Browser Box holder,
/// compact bot memory) appended at the tail of Turn 1 so the leading standing-note prefix remains
/// cache-stable.
pub(crate) fn launch_dynamic_note(
    w: &crate::Workspace,
    agent: &str,
) -> Result<Option<String>, StoreError> {
    launch_dynamic_note_excluding(w, agent, &[], None)
}

/// Same as [`launch_dynamic_note`], omitting todos already being delivered in this prompt
/// (`exclude_todo_ids` or auto-tracked from `current_task_id`) so a message is never repeated
/// by its own new todo in the prompt that delivers it.
pub(crate) fn launch_dynamic_note_excluding(
    w: &crate::Workspace,
    agent: &str,
    exclude_todo_ids: &[i64],
    current_task_id: Option<i64>,
) -> Result<Option<String>, StoreError> {
    let db = w.history.db()?;
    let Some(bot) = of_agent(&db, agent)? else {
        return Ok(None);
    };
    let others = all(&db)?;
    let data = w.history.file().parent().unwrap_or(std::path::Path::new("."));
    let holder = crate::browser_box::holder(&db, data)?;
    let cmd = command();
    let mission = missions::standing(&db, &bot)?;
    let granted_brains = crate::projects::granted_brains_for_ids(&db, &bot.projects)?;
    let mut note = notes::dynamic_context_with_brains(
        &bot,
        &others,
        &cmd,
        holder.as_ref(),
        &mission,
        &granted_brains,
    );
    let offers = starter::offers(&db, &bot, &others, holder.as_ref(), &cmd)?;
    if !offers.is_empty() {
        if note.is_empty() {
            note.push_str(notes::DYNAMIC_LEAD);
        }
        note.push('\n');
        note.push_str(&offers);
    }
    if let Some(gmail_hint) =
        crate::gmail_integration::prompt_hint_for_bot(&db, &bot.name, Some(&bot.id), &cmd)?
    {
        if !note.is_empty() {
            note.push('\n');
        }
        note.push_str(&gmail_hint);
    }
    if let Some(wa_hint) = crate::whatsapp_integration::prompt_hint_for_bot(
        &db,
        &bot.name,
        Some(&bot.id),
        Some(&bot.agent_name),
        &cmd,
    )? {
        if !note.is_empty() {
            note.push('\n');
        }
        note.push_str(&wa_hint);
    }
    if let Some(fb_hint) = crate::messenger_integration::prompt_hint_for_bot(
        &db,
        &bot.name,
        Some(&bot.id),
        Some(&bot.agent_name),
        &cmd,
    )? {
        if !note.is_empty() {
            note.push('\n');
        }
        note.push_str(&fb_hint);
    }
    if let Some(gh_hint) = crate::github_integration::prompt_hint_for_bot(&db, &bot.name, &cmd)? {
        if !note.is_empty() {
            note.push('\n');
        }
        note.push_str(&gh_hint);
    }
    if let Some(ep_hint) = crate::episodic_memory::prompt_note_for_bot(&bot) {
        if !note.is_empty() {
            note.push('\n');
        }
        note.push_str(ep_hint);
    }
    if let Some(mem) = memory::compact_for_launch_without_todos(&db, &bot.id)? {
        if !note.is_empty() {
            note.push_str("\n\n");
        }
        note.push_str(&mem);
    }
    let mut excluded: Vec<i64> = exclude_todo_ids.to_vec();
    if let Some(task_id) = current_task_id
        && let Ok(Some(id)) = db
            .query_row(
                "SELECT id FROM bot_todos WHERE bot = ?1 AND external_ref = ?2",
                params![bot.id, format!("journal:{task_id}")],
                |r| r.get::<_, i64>(0),
            )
            .optional()
        && !excluded.contains(&id)
    {
        excluded.push(id);
    }
    let boot_todos = todo_autotrack::format_open_todos_for_boot_excluding(
        &db,
        &bot.id,
        now(),
        todo_autotrack::BOOT_TODOS_MAX_BYTES,
        &excluded,
    )?;
    if !boot_todos.is_empty() {
        if !note.is_empty() {
            note.push_str("\n\n");
        }
        note.push_str(&boot_todos);
    }
    Ok((!note.is_empty()).then_some(note))
}

/// Adds the current Todo queue to a later turn when the message has space.
pub(crate) fn with_live_todos(history: &crate::history::History, agent: &str, task: String) -> String {
    with_live_todos_for_task(history, agent, None, task)
}

/// Same as [`with_live_todos`], omitting todos already tracked for this prompt (tagged `#todo-<id>`
/// or `current_task_id`). A person's earlier message stays in the list for as long as its Todo is open:
/// that it was typed into the same session does not show that the bot took it up.
pub(crate) fn with_live_todos_for_task(
    history: &crate::history::History,
    agent: &str,
    current_task_id: Option<i64>,
    task: String,
) -> String {
    if task.contains(notes::TODO_LEAD) || task.contains(todo_autotrack::BOOT_TODOS_LEAD) {
        return task;
    }
    let mut exclude_ids = todo_autotrack::extract_tracked_todo_ids(&task);
    let mut todo_context = || -> Result<String, StoreError> {
        let db = history.db()?;
        let Some(bot) = of_agent(&db, agent)? else {
            return Ok(String::new());
        };
        if let Some(task_id) = current_task_id
            && let Some(id) = db
                .query_row(
                    "SELECT id FROM bot_todos WHERE bot = ?1 AND external_ref = ?2",
                    params![bot.id, format!("journal:{task_id}")],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            && !exclude_ids.contains(&id)
        {
            exclude_ids.push(id);
        }
        Ok(notes::todo_context_excluding(&db, &bot.id, &exclude_ids)?)
    };
    let Ok(todos) = todo_context() else {
        return task;
    };
    if todos.is_empty() {
        return task;
    }
    let combined = notes::append_dynamic(&task, &todos);
    if crate::core::validate_task(&combined).is_ok() { combined } else { task }
}

/// The person changed how much a bot asks. Its running agent read the earlier notes, so it is told with its
/// next task: the change does not start a turn of its own.
pub(crate) fn autonomy_changed(
    w: &crate::Workspace,
    bot: &str,
    level: crate::bot_agent_settings::Autonomy,
) -> Result<(), StoreError> {
    write(&w.history, |ctx| {
        if one(ctx.db, bot)?.is_some() {
            rules::post(
                ctx,
                rules::Post { bot, text: &notes::autonomy_changed(crate::bot_agent_settings::EffectivePolicy {
                    autonomy: level, ..crate::bot_agent_settings::EffectivePolicy::load(ctx.db, bot)?
                }), cause: "notice", deferred: true, ..rules::Post::default() },
            )?;
        }
        Ok(())
    })
}

/// Whether any bot is registered. Without one the workspace does nothing here.
pub(crate) fn any(history: &History) -> bool {
    history.db().is_ok_and(|db| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bots WHERE removed_ms IS NULL)",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false)
    })
}

/// One clock for a transaction of rules: the time, the settings and the command agents run.
pub(crate) struct Ctx<'a> {
    pub db: &'a Connection,
    pub now: i64,
    pub set: &'a Settings,
    pub zone: chrono_tz::Tz,
    pub cmd: &'a str,
}

const WRITE_HOLD_LOG_MS: u64 = 2_000;
const WRITE_PHASE_LOG_MS: u64 = 500;

fn record_write_timing(
    history: &History,
    hold_op: &str,
    caller: &std::panic::Location<'_>,
    begin_ms: u64,
    body_ms: u64,
    commit_ms: u64,
    exec_ms: u64,
) {
    let watchdog = history.bots_cache().live_watchdog();
    let warn_ms = watchdog.server_stall_warn_ms();
    if begin_ms > warn_ms {
        watchdog.record_sqlite_writer_stall("sqlite_begin_wait", begin_ms);
    }
    if exec_ms > warn_ms {
        watchdog.record_sqlite_writer_stall(hold_op, exec_ms);
    }
    let total_ms = begin_ms.saturating_add(exec_ms);
    if total_ms > WRITE_HOLD_LOG_MS {
        eprintln!(
            "sqlite writer stall ({hold_op}) at {}:{}: begin_ms={begin_ms} body_ms={body_ms} commit_ms={commit_ms} exec_ms={exec_ms} total_ms={total_ms}",
            caller.file(),
            caller.line(),
        );
    } else if body_ms > WRITE_PHASE_LOG_MS || commit_ms > WRITE_PHASE_LOG_MS {
        eprintln!(
            "sqlite writer slow ({hold_op}) at {}:{}: begin_ms={begin_ms} body_ms={body_ms} commit_ms={commit_ms} exec_ms={exec_ms} total_ms={total_ms}",
            caller.file(),
            caller.line(),
        );
    }
}

/// Runs `work` in one write transaction with the saved settings.
#[track_caller]
pub(crate) fn write<T>(
    history: &History,
    work: impl FnOnce(&Ctx<'_>) -> rusqlite::Result<T>,
) -> Result<T, StoreError> {
    let caller = std::panic::Location::caller();
    let mut begin_ms = 0u64;
    let mut body_ms = 0u64;
    let mut commit_ms = 0u64;
    let mut exec_ms = 0u64;
    let result: Result<T, StoreError> = (|| {
        let mut db = history.db()?;
        let begin_started = std::time::Instant::now();
        let tx_res = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate);
        begin_ms = begin_started.elapsed().as_millis() as u64;
        let tx = tx_res?;
        let exec_started = std::time::Instant::now();
        let tx_body = (|| -> rusqlite::Result<T> {
            let set = Settings::load(&tx)?;
            let cmd = command();
            work(&Ctx {
                db: &tx,
                now: now(),
                set: &set,
                zone: crate::person_profile::zone(&tx, set.zone())?,
                cmd: &cmd,
            })
        })();
        body_ms = exec_started.elapsed().as_millis() as u64;
        let commit_started = std::time::Instant::now();
        let done = match tx_body {
            Ok(done) => {
                let commit_res = tx.commit();
                commit_ms = commit_started.elapsed().as_millis() as u64;
                exec_ms = exec_started.elapsed().as_millis() as u64;
                commit_res?;
                done
            }
            Err(err) => {
                drop(tx);
                commit_ms = commit_started.elapsed().as_millis() as u64;
                exec_ms = exec_started.elapsed().as_millis() as u64;
                return Err(err.into());
            }
        };
        Ok(done)
    })();
    record_write_timing(history, "bots_write_hold", caller, begin_ms, body_ms, commit_ms, exec_ms);
    result
}

/// Like `write`, for a change that is all or nothing: what `work` wrote is kept only when it says `Ok`.
#[track_caller]
pub(crate) fn attempt<T, E>(
    history: &History,
    work: impl FnOnce(&Ctx<'_>) -> rusqlite::Result<Result<T, E>>,
) -> Result<Result<T, E>, StoreError> {
    let caller = std::panic::Location::caller();
    let mut begin_ms = 0u64;
    let mut body_ms = 0u64;
    let mut commit_ms = 0u64;
    let mut exec_ms = 0u64;
    let result: Result<Result<T, E>, StoreError> = (|| {
        let mut db = history.db()?;
        let begin_started = std::time::Instant::now();
        let tx_res = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate);
        begin_ms = begin_started.elapsed().as_millis() as u64;
        let tx = tx_res?;
        let exec_started = std::time::Instant::now();
        let tx_body = (|| -> rusqlite::Result<Result<T, E>> {
            let set = Settings::load(&tx)?;
            let cmd = command();
            work(&Ctx {
                db: &tx,
                now: now(),
                set: &set,
                zone: crate::person_profile::zone(&tx, set.zone())?,
                cmd: &cmd,
            })
        })();
        body_ms = exec_started.elapsed().as_millis() as u64;
        let commit_started = std::time::Instant::now();
        let done = match tx_body {
            Ok(done) => {
                let commit_res = if done.is_ok() {
                    tx.commit()
                } else {
                    drop(tx);
                    Ok(())
                };
                commit_ms = commit_started.elapsed().as_millis() as u64;
                exec_ms = exec_started.elapsed().as_millis() as u64;
                commit_res?;
                done
            }
            Err(err) => {
                drop(tx);
                commit_ms = commit_started.elapsed().as_millis() as u64;
                exec_ms = exec_started.elapsed().as_millis() as u64;
                return Err(err.into());
            }
        };
        Ok(done)
    })();
    record_write_timing(history, "bots_attempt_hold", caller, begin_ms, body_ms, commit_ms, exec_ms);
    result
}

pub(crate) fn profile_moved(
    db: &Connection,
    now: i64,
    before: chrono_tz::Tz,
    after: chrono_tz::Tz,
    city_changed: bool,
) -> rusqlite::Result<()> {
    if before == after && !city_changed {
        return Ok(());
    }
    let Some(main) = main_bot(db)?.filter(|bot| !bot.sleeping) else {
        return Ok(());
    };
    const MOVE_NOTE_GAP_MS: i64 = 60_000;
    let recently_noted: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_history WHERE bot=?1 AND code='user_moved' AND at_ms>?2)",
        params![main.id, now.saturating_sub(MOVE_NOTE_GAP_MS)],
        |row| row.get(0),
    )?;
    if recently_noted {
        return Ok(());
    }
    let line = if before != after {
        format!("User moved: {before} -> {after}")
    } else {
        "User moved: location updated.".to_owned()
    };
    let set = Settings::load(db)?;
    let ctx = Ctx {
        db,
        now,
        set: &set,
        zone: after,
        cmd: &command(),
    };
    rules::entry(
        &ctx,
        &main.id,
        "notice",
        &line,
        rules::About {
            code: Some("user_moved"),
            ..rules::About::default()
        },
        true,
        false,
    )?;
    rules::post(
        &ctx,
        rules::Post {
            bot: &main.id,
            text: &format!("{} {line}", notes::MAIN_LEAD),
            cause: "note",
            ..rules::Post::default()
        },
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A journal with bots registered under these names; the first is the main bot.
    pub(crate) fn journal(names: &[&str]) -> (tempfile::TempDir, History) {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        for (index, name) in names.iter().enumerate() {
            let db = history.db().unwrap();
            register(
                &db,
                &Registration {
                    id: id_of(name),
                    name: Some((*name).to_owned()),
                    main: Some(index == 0),
                    template: Some("fixture".into()),
                    ..Registration::default()
                },
                1_000,
            )
            .unwrap()
            .unwrap();
        }
        (scratch, history)
    }

    /// The id a test bot of this name is registered under: its first word.
    pub(crate) fn id_of(name: &str) -> String {
        format!(
            "{}-id",
            name.split(' ').next().unwrap_or(name).to_lowercase()
        )
    }

    /// A codex template and a catalogue whose models are `gpt-6.1-sol` then `gpt-6.2-sol`.
    pub(crate) fn codex_catalog(history: &History) -> (crate::core::Template, crate::runtimes::Catalog) {
        std::fs::write(
            history.file().with_file_name("runtime-catalog.json"),
            r#"{"swarmhub-codex":{"harness":"Codex","models":[
                {"id":"gpt-6.1-sol","label":"6.1","provider":"OpenAI"},
                {"id":"gpt-6.2-sol","label":"6.2","provider":"OpenAI"}]}}"#,
        )
        .unwrap();
        let template = serde_json::from_value(serde_json::json!({
            "name":"swarmhub-codex","description":"","error":null,
            "command":"/usr/bin/swarmhub-herdr run-codex"
        }))
        .unwrap();
        (template, crate::runtimes::Catalog::load(history.file()))
    }

    pub(crate) fn bot(history: &History, name: &str) -> Bot {
        one(&history.db().unwrap(), &id_of(name)).unwrap().unwrap()
    }

    pub(crate) fn set_sleeping(db: &Connection, bot: &Bot, sleeping: bool, at: i64) -> rusqlite::Result<Bot> {
        let registration = Registration { id: bot.id.clone(), sleeping: Some(sleeping), ..Default::default() };
        Ok(register(db, &registration, at)?.unwrap().0)
    }

    /// Runs rules at a chosen time with chosen settings.
    pub(crate) fn at<T>(
        history: &History,
        now: i64,
        set: &Settings,
        work: impl FnOnce(&Ctx<'_>) -> rusqlite::Result<T>,
    ) -> T {
        let mut db = history.db().unwrap();
        let tx = db.transaction().unwrap();
        let done = work(&Ctx {
            db: &tx,
            now,
            set,
            zone: crate::person_profile::zone(&tx, set.zone()).unwrap(),
            cmd: "swarmhub-herdr",
        })
        .unwrap();
        tx.commit().unwrap();
        done
    }

    /// A running session for a bot, as a launch would record it: its launch key.
    pub(crate) fn session(history: &History, name: &str, address: &str) -> String {
        let bot = bot(history, name);
        let (launch, key) = history
            .start_launch(
                "core",
                &bot.agent_name,
                "A message of the person.",
                None,
                "{}",
                "",
            )
            .unwrap()
            .unwrap();
        let terminal: crate::core::Terminal = serde_json::from_value(serde_json::json!({
            "address":address,"name":bot.agent_name,"state":"live","status":null,"template":"fixture",
            "created_ms":42,"exit_code":null,"reason":null,"first_message":null,
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }))
        .unwrap();
        history
            .finish(launch, crate::history::State::Sent, None, Some(&terminal))
            .unwrap();
        key
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renaming_a_bot_preserves_its_registered_agent_and_journal() {
        let (_scratch, history) = testing::journal(&["Infra"]);
        let key = testing::session(&history, "Infra", "t1");
        let db = crate::history::connection(history.file()).unwrap();
        let original = testing::bot(&history, "Infra");
        let rename = Registration {
            id: original.id.clone(), name: Some("Ops".into()),
            agent_name: Some(agent_name("Ops", &original.id)), ..Default::default()
        };
        let (saved, _) = register(&db, &rename, 2_000).unwrap().unwrap();
        assert_eq!(saved.name, "Ops");
        assert_eq!(saved.agent_name, original.agent_name);
        let joined: String = db.query_row("SELECT b.name FROM bots b JOIN journal j ON b.agent_name=j.agent
            WHERE j.launch_key=?1", [&key], |r| r.get(0)).unwrap();
        assert_eq!(joined, "Ops");
        // A pre-upgrade journal can already have a different slug. The recorded
        // direct launch still identifies its telemetry without guessing by suffix.
        noted(&history, &original.id, &key).unwrap();
        db.execute(r#"UPDATE journal SET agent='legacy-infra',session_usage='{"cost_usd":2.5}' WHERE launch_key=?1"#, [&key]).unwrap();
        let bot = one(&db, &original.id).unwrap().unwrap();
        assert_eq!(goals::current_session_spend_usd(&db, &bot), Some(2.5));
        db.execute("UPDATE bots SET removed_ms=3000 WHERE id=?1", [&original.id]).unwrap();
        let (restored, _) = register(&db, &rename, 4_000).unwrap().unwrap();
        assert_eq!(restored.agent_name, original.agent_name);
        assert_eq!(one(&db, &original.id).unwrap().unwrap(), restored);
    }

    #[test]
    fn a_bot_is_registered_once_and_an_agent_is_found_by_its_name_or_the_end_of_it() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra Bot"]);
        let db = history.db().unwrap();
        // The app's own name for the agent, from the bot's name and the start of its id.
        assert_eq!(
            agent_name("Jarvis", "A79B16C2-0000-4000-8000-000000000000"),
            "jarvis-a79b16"
        );
        assert_eq!(agent_name("  Ünï code!! Bot ", "xy"), "n-code-bot-xy");
        assert_eq!(agent_name("…", "0f-1e"), "agent-0f1e");
        assert_eq!(agent_name(&"long".repeat(20), "abcdef12").len(), 32);
        assert_eq!(
            one(&db, "infra-id").unwrap().unwrap().agent_name,
            "infra-bot-infrai"
        );
        let jarvis = one(&db, "jarvis-id").unwrap().unwrap();
        assert!(jarvis.main && jarvis.may_message && jarvis.takes_messages);
        assert!(jarvis.takes_initiative && jarvis.notifications);
        assert_eq!(jarvis.agent_name, "jarvis-jarvis");
        assert_eq!(main_bot(&db).unwrap().unwrap().id, "jarvis-id");
        assert_eq!(
            of_agent(&db, "jarvis-jarvis").unwrap().unwrap().id,
            "jarvis-id"
        );
        // Renamed in the app: the agent that still runs under the old name is the same bot's.
        assert_eq!(
            of_agent(&db, "old-name-jarvis").unwrap().unwrap().id,
            "jarvis-id"
        );
        assert!(of_agent(&db, "someone-else").unwrap().is_none());
        assert!(of_agent(&db, "jarvis").unwrap().is_none());

        // A field that is left out keeps its value, and a second main bot takes the role.
        let (changed, change) = register(
            &db,
            &Registration {
                id: "INFRA-ID".into(),
                main: Some(true),
                may_message: Some(false),
                ..Registration::default()
            },
            2_000,
        )
        .unwrap()
        .unwrap();
        assert!(changed.main && !changed.may_message && change.messaging_off);
        assert_eq!(
            (changed.name.as_str(), changed.template.as_str()),
            ("Infra Bot", "fixture")
        );
        assert_eq!(main_bot(&db).unwrap().unwrap().id, "infra-id");
        assert!(!one(&db, "jarvis-id").unwrap().unwrap().main);
        // The same registration again changes nothing.
        let again = Registration {
            id: "infra-id".into(),
            ..Registration::default()
        };
        let (same, change) = register(&db, &again, 3_000).unwrap().unwrap();
        assert_eq!((same.updated_ms, change), (2_000, Change::default()));

        for refused in [
            Registration {
                id: "bad id".into(),
                name: Some("X".into()),
                ..Registration::default()
            },
            Registration {
                id: "new".into(),
                ..Registration::default()
            },
            Registration {
                id: "new".into(),
                name: Some("two\nlines".into()),
                ..Registration::default()
            },
            Registration {
                id: "new".into(),
                name: Some("X".into()),
                agent_name: Some("Not Valid".into()),
                ..Registration::default()
            },
        ] {
            assert!(register(&db, &refused, 4_000).unwrap().is_err());
        }
    }

    fn revision(db: &Connection, id: &str) -> i64 {
        db.query_row("SELECT revision FROM bot_revisions WHERE bot=?1", [id], |row| row.get(0)).unwrap()
    }

    #[test]
    fn any_change_bumps_the_revision() {
        let (_scratch, history) = testing::journal(&["Main", "Infra"]);
        let db = crate::history::connection(history.file()).unwrap();
        let first = revision(&db, "infra-id");
        assert!(first > 0);
        // The same registration again changes nothing.
        register(&db, &Registration { id: "infra-id".into(), ..Default::default() }, 2_000).unwrap().unwrap();
        assert_eq!(revision(&db, "infra-id"), first);
        let changed = |db: &Connection, wanted: Registration| {
            let before = revision(db, &wanted.id);
            let (bot, _) = register(db, &wanted, 3_000).unwrap().unwrap();
            assert_eq!(bot.revision, before + 1, "{wanted:?}");
        };
        changed(&db, Registration { id: "infra-id".into(), instructions: Some("Use gpt-6.2".into()), ..Default::default() });
        changed(&db, Registration { id: "infra-id".into(), model: Some("gpt-6.2".into()), ..Default::default() });
        changed(&db, Registration { id: "infra-id".into(), notifications: Some(false), ..Default::default() });
        changed(&db, Registration { id: "infra-id".into(), fallback: Some(false), ..Default::default() });
        // Whoever changes the row: a command line or a bot writes the table directly.
        let before = revision(&db, "infra-id");
        db.execute("UPDATE bots SET instructions='Use gpt-6.3' WHERE id='infra-id'", []).unwrap();
        assert_eq!(revision(&db, "infra-id"), before + 1);
        // The main role moving away is a change to the bot that loses it.
        let main = revision(&db, "main-id");
        changed(&db, Registration { id: "infra-id".into(), main: Some(true), ..Default::default() });
        assert_eq!(revision(&db, "main-id"), main + 1);
        // What is not a setting changes no revision: what the bot read, the agent it noted, its sleep.
        let before = revision(&db, "infra-id");
        noted(&history, "infra-id", "launch").unwrap();
        db.execute("UPDATE bots SET read_through=9,sleeping=1,updated_ms=9 WHERE id='infra-id'", []).unwrap();
        assert_eq!(revision(&db, "infra-id"), before);
        // A bot that was removed and comes back is a change too.
        db.execute("UPDATE bots SET removed_ms=4000 WHERE id='infra-id'", []).unwrap();
        let back = Registration { id: "infra-id".into(), name: Some("Infra".into()), ..Default::default() };
        assert_eq!(revision(&db, "infra-id"), before + 1);
        register(&db, &back, 5_000).unwrap().unwrap();
        // Restored, and with a new bot's defaults its quota fallback is on again: two changes.
        assert_eq!(revision(&db, "infra-id"), before + 3);
    }

    /// The app read the bot at `read`, then the server changed its instructions.
    fn changed_on_the_server(db: &Connection) -> i64 {
        let read = revision(db, "infra-id");
        db.execute("UPDATE bots SET instructions='Use gpt-6.2' WHERE id='infra-id'", []).unwrap();
        read
    }

    #[test]
    fn a_stale_base_that_touches_a_server_changed_field_is_refused() {
        let (_scratch, history) = testing::journal(&["Main", "Infra"]);
        let db = history.db().unwrap();
        let read = changed_on_the_server(&db);
        let with_base = Registration {
            id: "infra-id".into(),
            instructions: Some("Use gpt-6.1, edited".into()),
            base_revision: Some(read),
            base: Some(Base { instructions: Some(String::new()), ..Default::default() }),
            ..Default::default()
        };
        let without_base = Registration {
            id: "infra-id".into(),
            instructions: Some("Use gpt-6.1, edited".into()),
            base_revision: Some(read),
            ..Default::default()
        };
        for wanted in [&with_base, &without_base] {
            match register(&db, wanted, 2_000).unwrap() {
                Err(Refused::Conflict(current)) => assert_eq!(current.instructions, "Use gpt-6.2"),
                other => panic!("expected a conflict, got {other:?}"),
            }
        }
        assert_eq!(one(&db, "infra-id").unwrap().unwrap().instructions, "Use gpt-6.2");
        // Sending what the server already has is no conflict, and neither is a base that is not stale.
        let same = Registration { id: "infra-id".into(), instructions: Some("Use gpt-6.2".into()), base_revision: Some(read), ..Default::default() };
        register(&db, &same, 2_000).unwrap().unwrap();
        let fresh = Registration {
            id: "infra-id".into(),
            instructions: Some("Mine".into()),
            base_revision: Some(revision(&db, "infra-id")),
            ..Default::default()
        };
        assert_eq!(register(&db, &fresh, 3_000).unwrap().unwrap().0.instructions, "Mine");
    }

    #[test]
    fn a_stale_base_on_a_different_field_merges() {
        let (_scratch, history) = testing::journal(&["Main", "Infra"]);
        let db = history.db().unwrap();
        let read = changed_on_the_server(&db);
        let wanted = Registration {
            id: "infra-id".into(),
            model: Some("gpt-6.2-sol".into()),
            base_revision: Some(read),
            base: Some(Base { model: Some(String::new()), ..Default::default() }),
            ..Default::default()
        };
        let (bot, _) = register(&db, &wanted, 2_000).unwrap().unwrap();
        assert_eq!((bot.instructions.as_str(), bot.model.as_str()), ("Use gpt-6.2", "gpt-6.2-sol"));
        assert!(bot.revision > read + 1);
    }

    #[test]
    fn a_base_of_revision_zero_cannot_overwrite_a_bot_the_server_has() {
        let (_scratch, history) = testing::journal(&["Main", "Infra"]);
        let db = history.db().unwrap();
        // A bot from before revisions is counted from 1, so revision 0 is older than every bot the server has.
        db.execute("DELETE FROM bot_revisions WHERE bot='infra-id'", []).unwrap();
        db.execute_batch(include_str!("migrate-bot-revision.sql")).unwrap();
        assert_eq!(revision(&db, "infra-id"), 1);
        let whole = |id: &str, instructions: &str| Registration {
            id: id.into(), name: Some("Infra".into()), instructions: Some(instructions.into()), base_revision: Some(0),
            ..Default::default()
        };
        assert!(matches!(register(&db, &whole("infra-id", "An old copy"), 2_000).unwrap(), Err(Refused::Conflict(_))));
        // The same values are no conflict, and a bot the server does not have is created.
        register(&db, &whole("infra-id", ""), 2_000).unwrap().unwrap();
        assert_eq!(register(&db, &whole("new-id", "Fresh"), 2_000).unwrap().unwrap().0.instructions, "Fresh");
    }

    #[test]
    fn a_base_of_revision_zero_does_not_bring_back_a_bot_removed_on_the_server() {
        let (_scratch, history) = testing::journal(&["Main", "Infra"]);
        let db = history.db().unwrap();
        db.execute("UPDATE bots SET removed_ms=3000 WHERE id='infra-id'", []).unwrap();
        let unread = Registration { id: "infra-id".into(), name: Some("Infra".into()), base_revision: Some(0), ..Default::default() };
        match register(&db, &unread, 4_000).unwrap() {
            Err(Refused::Removed(bot)) => assert_eq!(bot.id, "infra-id"),
            other => panic!("expected the bot to stay removed, got {other:?}"),
        }
        // A partial update with a stale positive base_revision (e.g. notes sync without `name`) must also
        // report `Refused::Removed` rather than failing the whole batch with `Refused::Invalid(NAME_SHAPE)`.
        let stale_partial = Registration {
            id: "infra-id".into(),
            instructions: Some("Updated notes.".into()),
            base_revision: Some(1),
            ..Default::default()
        };
        match register(&db, &stale_partial, 4_500).unwrap() {
            Err(Refused::Removed(bot)) => assert_eq!(bot.id, "infra-id"),
            other => panic!("expected stale partial update to report Removed, got {other:?}"),
        }
        assert!(one(&db, "infra-id").unwrap().is_none());
        // A registration without a base restores it, as before.
        let restore = Registration { id: "infra-id".into(), name: Some("Infra".into()), ..Default::default() };
        register(&db, &restore, 5_000).unwrap().unwrap();
        assert!(one(&db, "infra-id").unwrap().is_some());
    }

    #[test]
    fn a_registration_without_base_behaves_as_today() {
        let (_scratch, history) = testing::journal(&["Main", "Infra"]);
        let db = history.db().unwrap();
        changed_on_the_server(&db);
        let wanted = Registration { id: "infra-id".into(), instructions: Some("Use gpt-6.1".into()), ..Default::default() };
        assert_eq!(register(&db, &wanted, 2_000).unwrap().unwrap().0.instructions, "Use gpt-6.1");
    }

    #[test]
    fn who_runs_a_command_is_a_bot_a_helper_or_nobody() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let key = testing::session(&history, "Jarvis", "t7");
        let (_, stranger) = history
            .start_launch("core", "stranger-123456", "Hi", None, "{}", "")
            .unwrap()
            .unwrap();
        let db = history.db().unwrap();
        assert!(matches!(of_launch(&db, &key).unwrap(), Who::Bot(bot) if bot.name == "Jarvis"));
        assert_eq!(of_launch(&db, &stranger).unwrap(), Who::Nobody);
        assert_eq!(of_launch(&db, "no-such-key").unwrap(), Who::Nobody);
        // A helper's terminal is named after its parent's address, and it is in the helpers table.
        db.execute(
            "INSERT INTO journal (launch_key,core_id,agent,kind,state,text,at_ms) VALUES ('helperkey','core','easy-1-t7','task','sent','Count',1)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
             SELECT id,?1,'easy-1','easy','fixture','small' FROM journal WHERE launch_key='helperkey'",
            [&key],
        )
        .unwrap();
        assert_eq!(of_launch(&db, "helperkey").unwrap(), Who::Helper);
    }

    #[test]
    fn settings_reject_a_model_with_spaces() {
        let with = |kind: &str, model: &str| Settings {
            default_models: [(kind.to_owned(), model.to_owned())].into(),
            ..Settings::default()
        };
        assert!(with("codex", "gpt-6.2-sol").problem().is_none());
        assert!(with("codex", "gpt 6").problem().unwrap().contains("default_models"));
        assert!(with("codex", &"x".repeat(65)).problem().unwrap().contains("default_models"));
        assert!(with("codex", "").problem().is_some() && with("nope", "x").problem().is_some());
    }

    #[test]
    fn settings_keep_to_their_bounds_and_default_to_the_numbers_of_the_specification() {
        let (_scratch, history) = testing::journal(&[]);
        let db = history.db().unwrap();
        let set = Settings::load(&db).unwrap();
        assert_eq!(
            (
                set.ask_seconds,
                set.handoff_accept_seconds,
                set.pair_messages
            ),
            (600, 300, 20)
        );
        assert_eq!(
            (
                set.messages_per_window,
                set.window_seconds,
                set.checkin_gap_seconds,
                set.checkins_per_bot
            ),
            (20, 600, 300, 10)
        );
        assert_eq!(
            (
                set.auto_rotate_context_tokens,
                set.auto_rotate_idle_context_tokens
            ),
            (100_000, 90_000)
        );
        assert!(set.default_models.is_empty());
        assert!(set.fallback_models.is_empty());
        assert!(set.problem().is_none());
        let short = Settings {
            checkin_gap_seconds: 59,
            ..set.clone()
        };
        assert!(short.problem().unwrap().contains("checkin_gap_seconds"));
        let nowhere = Settings {
            timezone: "Mars/Olympus".into(),
            ..set.clone()
        };
        assert!(nowhere.problem().unwrap().contains("timezone"));
        let changed = Settings {
            ask_seconds: 120,
            timezone: "Europe/Warsaw".into(),
            ..set
        };
        changed.save(&db).unwrap();
        assert_eq!(Settings::load(&db).unwrap(), changed);
        drop(db);
        assert!(!any(&history));
    }

    #[test]
    fn settings_default_has_no_hardcoded_models_and_preserves_any_configured_models() {
        let (_scratch, history) = testing::journal(&[]);
        let db = history.db().unwrap();
        assert!(Settings::default().default_models.is_empty());
        assert!(Settings::default().fallback_models.is_empty());

        let configured = Settings {
            timezone: "Europe/Warsaw".into(),
            default_models: [
                ("antigravity".into(), "gemini-4-carbon-medium".into()),
                ("claude".into(), "sonnet".into()),
                ("codex".into(), "gpt-6.2-sol".into()),
            ]
            .into(),
            fallback_models: vec![
                FallbackModel {
                    template: "swarmhub-antigravity".into(),
                    model: "gemini-4-carbon-low".into(),
                },
                FallbackModel {
                    template: "swarmhub-opencode".into(),
                    model: "anthropic/claude-sonnet-4-6".into(),
                },
                FallbackModel {
                    template: "swarmhub-codex".into(),
                    model: "gpt-6.2-sol".into(),
                },
            ],
            ..Settings::default()
        };
        assert!(configured.problem().is_none());
        configured.save(&db).unwrap();

        let loaded = Settings::load(&db).unwrap();
        assert_eq!(loaded, configured);
        assert!(loaded.problem().is_none());
    }

    fn seed_all_integration_accounts(db: &Connection) {
        db.execute(
            "INSERT INTO whatsapp_accounts(id,label,phone_number,jid,status,enabled,ingest_groups,self_chat_drafts,created_ms,updated_ms)
             VALUES('wa1','Personal','+48123456789','48123456789@s.whatsapp.net','connected',1,1,1,100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO gmail_accounts(id,email,label,scopes,enabled,vault_token_key,created_ms,updated_ms)
             VALUES('gm1','work@example.com','Work','modify',1,'k_gm1',100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO gdrive_accounts(id,email,label,scopes,enabled,vault_token_key,created_ms,updated_ms)
             VALUES('gd1','drive@example.com','Main Drive','drive',1,'k_gd1',100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO gcal_accounts(id,email,label,scopes,default_calendar_id,timezone,enabled,vault_token_key,created_ms,updated_ms)
             VALUES('gc1','cal@example.com','Main Cal','calendar','primary','UTC',1,'k_gc1',100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO github_accounts(id,github_user_id,login,auth_kind,vault_token_key,created_ms,updated_ms)
             VALUES('gh1',7,'octo-example','app','k_gh1',100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO telegram_accounts(id,mode,label,username,status,enabled,ingest_groups,created_ms,updated_ms)
             VALUES('tg1','bot_api','Ops TG','swarm_tg_bot','connected',1,1,100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO line_accounts(id,mode,label,basic_id,display_name,status,enabled,ingest_groups,created_ms,updated_ms)
             VALUES('ln1','messaging_api','Support LINE','@swarm_line','Support LINE','connected',1,1,100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO wechat_accounts(id,mode,label,corp_id,agent_id,account_handle,display_name,status,enabled,ingest_groups,created_ms,updated_ms)
             VALUES('wc1','wecom','WeCom Ops','ww_corp_1',1000002,'@swarm_wechat','WeCom Ops','connected',1,1,100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO messenger_accounts(id,mode,label,account_handle,display_name,status,enabled,ingest_groups,created_ms,updated_ms)
             VALUES('fb1','browser_bridge','Personal FB','@konrad_fb','Konrad','connected',1,1,100,100)",
            [],
        ).unwrap();
    }

    fn seed_bot_grants_across_all_tables(db: &Connection, bot_name: &str, updated_ms: i64) {
        db.execute(
            "INSERT INTO whatsapp_bot_grants(account_id,bot_name,access,allow_groups,updated_ms)
             VALUES('wa1',?1,'read_send',1,?2)",
            params![bot_name, updated_ms],
        ).unwrap();
        db.execute(
            "INSERT INTO gmail_bot_grants(account_id,bot_name,access,updated_ms)
             VALUES('gm1',?1,'read_draft',?2)",
            params![bot_name, updated_ms],
        ).unwrap();
        db.execute(
            "INSERT INTO gdrive_bot_grants(account_id,bot_name,access,updated_ms)
             VALUES('gd1',?1,'read_write',?2)",
            params![bot_name, updated_ms],
        ).unwrap();
        db.execute(
            "INSERT INTO gcal_bot_grants(account_id,bot_name,access,updated_ms)
             VALUES('gc1',?1,'read',?2)",
            params![bot_name, updated_ms],
        ).unwrap();
        db.execute(
            "INSERT INTO telegram_grants(account_id,bot_name,access,allow_groups,chat_allowlist,updated_ms)
             VALUES('tg1',?1,'read_send',1,'[\"chat-1\"]',?2)",
            params![bot_name, updated_ms],
        ).unwrap();
        db.execute(
            "INSERT INTO line_bot_grants(account_id,bot_name,access,allow_groups,chat_allowlist,updated_ms)
             VALUES('ln1',?1,'read_draft',1,'[\"U123\"]',?2)",
            params![bot_name, updated_ms],
        ).unwrap();
        db.execute(
            "INSERT INTO wechat_bot_grants(account_id,bot_name,access,allow_groups,chat_allowlist,updated_ms)
             VALUES('wc1',?1,'read_only',0,'[\"wx-room\"]',?2)",
            params![bot_name, updated_ms],
        ).unwrap();
        db.execute(
            "INSERT INTO messenger_bot_grants(account_id,bot_name,access,allow_groups,chat_allowlist,updated_ms)
             VALUES('fb1',?1,'read_draft',0,'[\"10001\"]',?2)",
            params![bot_name, updated_ms],
        ).unwrap();
        db.execute(
            "INSERT INTO github_bot_grants(account_id,bot_name,access,repo_scope,repo_allowlist,updated_ms)
             VALUES('gh1',?1,'comment','selected','[{\"id\":11,\"full_name\":\"acme/api\"}]',?2)",
            params![bot_name, updated_ms],
        ).unwrap();
    }

    #[test]
    fn renaming_bot_migrates_all_integration_grants_and_active_drafts_without_touching_others() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Reactor", "Infra"]);
        let db = history.db().unwrap();
        seed_all_integration_accounts(&db);
        seed_bot_grants_across_all_tables(&db, "Reactor", 1_000);
        seed_bot_grants_across_all_tables(&db, "Infra", 1_000);

        // Seed active (pending/approved) and historical (sent) drafts across draft tables.
        db.execute(
            "INSERT INTO whatsapp_outbound_drafts(id,account_id,bot_name,chat_jid,recipient_name,body,status,created_ms,updated_ms)
             VALUES('wa-p','wa1','Reactor','c1@s.whatsapp.net','Alice','hi','pending',100,100),
                   ('wa-s','wa1','Reactor','c1@s.whatsapp.net','Alice','old','sent',90,90),
                   ('wa-o','wa1','Infra','c1@s.whatsapp.net','Bob','stay','pending',100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO telegram_drafts(id,account_id,bot_name,chat_id,recipient_name,body,status,created_ms,updated_ms)
             VALUES('tg-a','tg1','Reactor','100','Alice','hi','approved',100,100),
                   ('tg-o','tg1','Infra','100','Bob','stay','pending',100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO line_drafts(id,account_id,bot_name,chat_id,recipient_name,body,status,created_ms,updated_ms)
             VALUES('ln-p','ln1','Reactor','U1','Alice','hi','pending',100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO wechat_drafts(id,account_id,bot_name,chat_id,recipient_name,body,status,created_ms,updated_ms)
             VALUES('wc-p','wc1','Reactor','W1','Alice','hi','pending',100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO messenger_drafts(id,account_id,bot_name,chat_id,recipient_name,body,status,created_ms,updated_ms)
             VALUES('fb-p','fb1','Reactor','10001','Alice','hi','pending',100,100)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO github_drafts(id,account_id,bot_name,repo_id,repo_full_name,action,payload_json,payload_digest,status,created_ms,updated_ms)
             VALUES('gh-p','gh1','Reactor',11,'acme/api','comment','{}','d','pending',100,100),
                   ('gh-s','gh1','Reactor',11,'acme/api','comment','{}','d','sent',90,90)",
            [],
        ).unwrap();
        drop(db);

        // Rename Reactor -> Oskar via the canonical route save transaction path.
        let reactor = testing::bot(&history, "Reactor");
        let renamed = attempt(&history, |ctx| {
            routes::save(
                ctx,
                &Registration {
                    id: reactor.id.clone(),
                    name: Some("Oskar".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap()
        .unwrap();
        assert_eq!(renamed.name, "Oskar");

        let db = history.db().unwrap();
        for (table, _) in INTEGRATION_GRANT_TABLES {
            let old_count: i64 = db
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE lower(bot_name) = 'reactor'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(old_count, 0, "orphaned Reactor row left in {table}");

            let new_count: i64 = db
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE bot_name = 'Oskar'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(new_count, 1, "missing migrated Oskar row in {table}");

            let other_count: i64 = db
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE bot_name = 'Infra'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(other_count, 1, "unrelated Infra row mutated in {table}");
        }

        // Verify full column fidelity (access, allow_groups, chat_allowlist).
        let (wa_access, wa_groups): (String, i64) = db
            .query_row(
                "SELECT access, allow_groups FROM whatsapp_bot_grants WHERE account_id='wa1' AND bot_name='Oskar'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((wa_access.as_str(), wa_groups), ("read_send", 1));

        let (tg_access, tg_groups, tg_allow): (String, i64, Option<String>) = db
            .query_row(
                "SELECT access, allow_groups, chat_allowlist FROM telegram_grants WHERE account_id='tg1' AND bot_name='Oskar'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((tg_access.as_str(), tg_groups, tg_allow.as_deref()), ("read_send", 1, Some("[\"chat-1\"]")));

        let github: (String, String, String) = db
            .query_row(
                "SELECT access, repo_scope, repo_allowlist FROM github_bot_grants WHERE account_id='gh1' AND bot_name='Oskar'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(github, ("comment".into(), "selected".into(), r#"[{"id":11,"full_name":"acme/api"}]"#.into()));
        for (draft, owner) in [("gh-p", "Oskar"), ("gh-s", "Reactor")] {
            let name: String =
                db.query_row("SELECT bot_name FROM github_drafts WHERE id=?1", [draft], |r| r.get(0)).unwrap();
            assert_eq!(name, owner, "{draft}");
        }

        // Active drafts migrated; historical sent draft & Infra's draft untouched.
        let wa_p: String = db.query_row("SELECT bot_name FROM whatsapp_outbound_drafts WHERE id='wa-p'", [], |r| r.get(0)).unwrap();
        let wa_s: String = db.query_row("SELECT bot_name FROM whatsapp_outbound_drafts WHERE id='wa-s'", [], |r| r.get(0)).unwrap();
        let wa_o: String = db.query_row("SELECT bot_name FROM whatsapp_outbound_drafts WHERE id='wa-o'", [], |r| r.get(0)).unwrap();
        assert_eq!(wa_p, "Oskar");
        assert_eq!(wa_s, "Reactor");
        assert_eq!(wa_o, "Infra");
        assert_eq!(db.query_row::<String, _, _>("SELECT bot_name FROM telegram_drafts WHERE id='tg-a'", [], |r| r.get(0)).unwrap(), "Oskar");
        assert_eq!(db.query_row::<String, _, _>("SELECT bot_name FROM telegram_drafts WHERE id='tg-o'", [], |r| r.get(0)).unwrap(), "Infra");
        assert_eq!(db.query_row::<String, _, _>("SELECT bot_name FROM line_drafts WHERE id='ln-p'", [], |r| r.get(0)).unwrap(), "Oskar");
        assert_eq!(db.query_row::<String, _, _>("SELECT bot_name FROM wechat_drafts WHERE id='wc-p'", [], |r| r.get(0)).unwrap(), "Oskar");
        assert_eq!(db.query_row::<String, _, _>("SELECT bot_name FROM messenger_drafts WHERE id='fb-p'", [], |r| r.get(0)).unwrap(), "Oskar");
        drop(db);

        // Verify rights_show reports all 7 integrations for Oskar.
        let jarvis = testing::bot(&history, "Jarvis");
        let shown = write(&history, |ctx| admin::rights_show(ctx, Some(&jarvis), Some("Oskar")))
            .unwrap()
            .unwrap();
        let view: serde_json::Value = serde_json::from_str(&shown).unwrap();
        for key in ["gmail", "gdrive", "gcal", "github", "whatsapp", "telegram", "line", "wechat", "messenger"] {
            assert_eq!(
                view[key][0]["grants"][0]["bot_name"], "Oskar",
                "rights_show missing migrated Oskar grant for {key}"
            );
        }
    }

    #[test]
    fn renaming_bot_handles_case_variants_conflicts_case_only_rename_and_shared_names() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Reactor", "Guard"]);
        let reactor = testing::bot(&history, "Reactor");
        let db = history.db().unwrap();
        seed_all_integration_accounts(&db);

        // 1) Duplicate case variants on BINARY table (whatsapp_bot_grants) + stale 'none' conflict under target name.
        db.execute(
            "INSERT INTO whatsapp_bot_grants(account_id,bot_name,access,allow_groups,updated_ms)
             VALUES('wa1','reactor','none',0,100),
                   ('wa1','Reactor','read_draft',1,200),
                   ('wa1','oskar','none',0,150)",
            [],
        ).unwrap();
        // 2) Newer active grant already present under target name on gmail_bot_grants -> keep newer active grant, remove old orphan.
        db.execute(
            "INSERT INTO gmail_bot_grants(account_id,bot_name,access,updated_ms)
             VALUES('gm1','reactor','read',100),
                   ('gm1','oskar','read_send',500)",
            [],
        ).unwrap();
        // 3) COLLATE NOCASE tables (gdrive_bot_grants & gcal_bot_grants) with lowercase stored name.
        db.execute(
            "INSERT INTO gdrive_bot_grants(account_id,bot_name,access,updated_ms)
             VALUES('gd1','reactor','read_write',150)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO gcal_bot_grants(account_id,bot_name,access,updated_ms)
             VALUES('gc1','REACTOR','read_write',150)",
            [],
        ).unwrap();

        let (oskar, _) = register(
            &db,
            &Registration {
                id: reactor.id.clone(),
                name: Some("Oskar".into()),
                ..Default::default()
            },
            2_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(oskar.name, "Oskar");

        // Stale 'none' under 'oskar' lost to Reactor's active 'read_draft'; zero 'reactor' rows left.
        let (wa_name, wa_access, wa_groups): (String, String, i64) = db
            .query_row(
                "SELECT bot_name, access, allow_groups FROM whatsapp_bot_grants WHERE account_id='wa1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((wa_name.as_str(), wa_access.as_str(), wa_groups), ("Oskar", "read_draft", 1));
        assert_eq!(
            db.query_row::<i64, _, _>("SELECT COUNT(*) FROM whatsapp_bot_grants", [], |r| r.get(0)).unwrap(),
            1
        );

        // Newer active 'oskar' ('read_send') preserved and normalized to 'Oskar'; 'reactor' deleted.
        let (gm_name, gm_access): (String, String) = db
            .query_row(
                "SELECT bot_name, access FROM gmail_bot_grants WHERE account_id='gm1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((gm_name.as_str(), gm_access.as_str()), ("Oskar", "read_send"));
        assert_eq!(
            db.query_row::<i64, _, _>("SELECT COUNT(*) FROM gmail_bot_grants", [], |r| r.get(0)).unwrap(),
            1
        );

        // Case-only rename ("Oskar" -> "OSKAR") works cleanly on both BINARY and COLLATE NOCASE tables.
        let (upper, _) = register(
            &db,
            &Registration {
                id: reactor.id.clone(),
                name: Some("OSKAR".into()),
                ..Default::default()
            },
            3_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(upper.name, "OSKAR");
        assert_eq!(
            db.query_row::<String, _, _>("SELECT bot_name FROM whatsapp_bot_grants WHERE account_id='wa1'", [], |r| r.get(0)).unwrap(),
            "OSKAR"
        );
        assert_eq!(
            db.query_row::<String, _, _>("SELECT bot_name FROM gdrive_bot_grants WHERE account_id='gd1'", [], |r| r.get(0)).unwrap(),
            "OSKAR"
        );
        assert_eq!(
            db.query_row::<String, _, _>("SELECT bot_name FROM gcal_bot_grants WHERE account_id='gc1'", [], |r| r.get(0)).unwrap(),
            "OSKAR"
        );

        // Renaming into an unrelated active bot's name ("Guard") must NOT overwrite Guard's existing grant
        // or grant Guard access to accounts where Guard previously had no row.
        db.execute(
            "INSERT INTO gmail_bot_grants(account_id,bot_name,access,updated_ms)
             VALUES('gm1','Guard','read',50)",
            [],
        ).unwrap();
        register(
            &db,
            &Registration {
                id: reactor.id.clone(),
                name: Some("Guard".into()),
                ..Default::default()
            },
            4_000,
        )
        .unwrap()
        .unwrap();
        let guard_access: String = db
            .query_row(
                "SELECT access FROM gmail_bot_grants WHERE account_id='gm1' AND bot_name='Guard'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(guard_access, "read");
        assert_eq!(
            db.query_row::<i64, _, _>("SELECT COUNT(*) FROM gmail_bot_grants WHERE lower(bot_name)='oskar'", [], |r| r.get(0)).unwrap(),
            0
        );
        for table in ["whatsapp_bot_grants", "gdrive_bot_grants", "gcal_bot_grants"] {
            assert_eq!(
                db.query_row::<i64, _, _>(
                    &format!("SELECT COUNT(*) FROM {table} WHERE lower(bot_name)='guard'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap(),
                0,
                "Guard must not inherit OSKAR's grant in {table}"
            );
            assert_eq!(
                db.query_row::<i64, _, _>(
                    &format!("SELECT COUNT(*) FROM {table} WHERE lower(bot_name)='oskar'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap(),
                0,
                "OSKAR's old grant in {table} should be removed"
            );
        }
    }

    #[test]
    fn renaming_bot_mixed_case_conflict_prefers_newest_updated_ms() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Reactor"]);
        let reactor = testing::bot(&history, "Reactor");
        let db = history.db().unwrap();
        seed_all_integration_accounts(&db);

        // (a) Older exact-case active (t=100) + newer different-case 'none' (t=200) -> preserves 'none'.
        db.execute(
            "INSERT INTO whatsapp_bot_grants(account_id,bot_name,access,allow_groups,updated_ms)
             VALUES('wa1','Reactor','read_draft',1,100),
                   ('wa1','reactor','none',0,200)",
            [],
        )
        .unwrap();
        // (b) Older exact-case 'none' (t=100) + newer different-case active (t=200) -> preserves active grant.
        db.execute(
            "INSERT INTO gmail_bot_grants(account_id,bot_name,access,updated_ms)
             VALUES('gm1','Reactor','none',100),
                   ('gm1','reactor','read_send',200)",
            [],
        )
        .unwrap();

        register(
            &db,
            &Registration {
                id: reactor.id.clone(),
                name: Some("Oskar".into()),
                ..Default::default()
            },
            2_000,
        )
        .unwrap()
        .unwrap();

        let (wa_name, wa_access): (String, String) = db
            .query_row(
                "SELECT bot_name, access FROM whatsapp_bot_grants WHERE account_id='wa1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((wa_name.as_str(), wa_access.as_str()), ("Oskar", "none"));

        let (gm_name, gm_access): (String, String) = db
            .query_row(
                "SELECT bot_name, access FROM gmail_bot_grants WHERE account_id='gm1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((gm_name.as_str(), gm_access.as_str()), ("Oskar", "read_send"));

        // Exercise the same mixed-case conflict priority on case-only rename ("Oskar" -> "OSKAR").
        db.execute(
            "INSERT INTO telegram_grants(account_id,bot_name,access,allow_groups,chat_allowlist,updated_ms)
             VALUES('tg1','Oskar','read_send',1,NULL,100),
                   ('tg1','oskar','none',0,NULL,200)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO line_bot_grants(account_id,bot_name,access,allow_groups,chat_allowlist,updated_ms)
             VALUES('ln1','Oskar','none',0,NULL,100),
                   ('ln1','oskar','read_draft',1,NULL,200)",
            [],
        )
        .unwrap();

        register(
            &db,
            &Registration {
                id: reactor.id.clone(),
                name: Some("OSKAR".into()),
                ..Default::default()
            },
            3_000,
        )
        .unwrap()
        .unwrap();

        let (tg_name, tg_access): (String, String) = db
            .query_row(
                "SELECT bot_name, access FROM telegram_grants WHERE account_id='tg1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((tg_name.as_str(), tg_access.as_str()), ("OSKAR", "none"));

        let (ln_name, ln_access): (String, String) = db
            .query_row(
                "SELECT bot_name, access FROM line_bot_grants WHERE account_id='ln1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((ln_name.as_str(), ln_access.as_str()), ("OSKAR", "read_draft"));
    }

    #[test]
    fn renaming_bot_preserves_newer_explicit_revocation_over_older_orphaned_dest_grant() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Reactor"]);
        let reactor = testing::bot(&history, "Reactor");
        let db = history.db().unwrap();
        seed_all_integration_accounts(&db);

        // Source has a newer explicit revocation (t=200); target has an older orphaned active grant (t=100).
        db.execute(
            "INSERT INTO gmail_bot_grants(account_id,bot_name,access,updated_ms)
             VALUES('gm1','Reactor','none',200),
                   ('gm1','Oskar','read_send',100)",
            [],
        )
        .unwrap();

        register(
            &db,
            &Registration {
                id: reactor.id.clone(),
                name: Some("Oskar".into()),
                ..Default::default()
            },
            2_000,
        )
        .unwrap()
        .unwrap();

        let (gm_name, gm_access): (String, String) = db
            .query_row(
                "SELECT bot_name, access FROM gmail_bot_grants WHERE account_id='gm1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((gm_name.as_str(), gm_access.as_str()), ("Oskar", "none"));
        assert_eq!(
            db.query_row::<i64, _, _>(
                "SELECT COUNT(*) FROM gmail_bot_grants WHERE lower(bot_name)='reactor'",
                [],
                |r| r.get(0),
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn renaming_bot_rolls_back_atomically_if_grant_migration_fails() {
        let (_scratch, history) = testing::journal(&["Reactor"]);
        let reactor = testing::bot(&history, "Reactor");
        let db = history.db().unwrap();
        seed_all_integration_accounts(&db);
        seed_bot_grants_across_all_tables(&db, "Reactor", 1_000);

        // Force failure partway through grant migration (after whatsapp/gmail/gdrive/gcal/telegram/line).
        db.execute_batch(
            "CREATE TRIGGER fail_wechat_rename BEFORE DELETE ON wechat_bot_grants
             BEGIN SELECT RAISE(ABORT, 'forced wechat failure'); END;",
        )
        .unwrap();

        let err = register(
            &db,
            &Registration {
                id: reactor.id.clone(),
                name: Some("Oskar".into()),
                ..Default::default()
            },
            2_000,
        );
        assert!(err.is_err(), "expected forced trigger error");

        // Both bots.name AND earlier grant tables must remain completely rolled back.
        assert!(db.is_autocommit(), "savepoint must be released after rollback");
        assert_eq!(one(&db, &reactor.id).unwrap().unwrap().name, "Reactor");
        for (table, _) in INTEGRATION_GRANT_TABLES {
            let old_count: i64 = db
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE bot_name = 'Reactor'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let new_count: i64 = db
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE bot_name = 'Oskar'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(old_count, 1, "rollback lost Reactor grant in {table}");
            assert_eq!(new_count, 0, "rollback leaked Oskar grant in {table}");
        }
    }

    #[test]
    fn register_rolls_back_and_releases_savepoint_if_release_savepoint_fails() {
        let (_scratch, history) = testing::journal(&["Reactor"]);
        let reactor = testing::bot(&history, "Reactor");
        let db = history.db().unwrap();
        seed_all_integration_accounts(&db);
        seed_bot_grants_across_all_tables(&db, "Reactor", 1_000);

        // Force RELEASE SAVEPOINT bot_register to fail via a deferred foreign key violation.
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE deferred_fk_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE deferred_fk_child(
                 parent_id INTEGER REFERENCES deferred_fk_parent(id) DEFERRABLE INITIALLY DEFERRED
             );
             CREATE TRIGGER fail_on_bot_register_release AFTER UPDATE ON bots
             BEGIN
                 INSERT INTO deferred_fk_child(parent_id) VALUES(999);
             END;",
        )
        .unwrap();

        let err = register(
            &db,
            &Registration {
                id: reactor.id.clone(),
                name: Some("Oskar".into()),
                ..Default::default()
            },
            2_000,
        );
        assert!(err.is_err(), "expected deferred foreign key error on RELEASE SAVEPOINT");
        assert!(
            db.is_autocommit(),
            "savepoint must be rolled back and released when RELEASE SAVEPOINT fails"
        );
        assert_eq!(one(&db, &reactor.id).unwrap().unwrap().name, "Reactor");
        for (table, _) in INTEGRATION_GRANT_TABLES {
            let old_count: i64 = db
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE bot_name = 'Reactor'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let new_count: i64 = db
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE bot_name = 'Oskar'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(old_count, 1, "rollback lost Reactor grant in {table}");
            assert_eq!(new_count, 0, "rollback leaked Oskar grant in {table}");
        }
    }

    #[test]
    fn record_write_timing_splits_begin_wait_from_transaction_hold() {
        let (_scratch, history) = testing::journal(&["Worker"]);
        let caller = std::panic::Location::caller();

        // Below 500ms warn threshold for both phases records nothing.
        record_write_timing(&history, "bots_write_hold", caller, 400, 350, 50, 400);
        assert_eq!(history.bots_cache().live_watchdog().snapshot().counts.active, 0);

        // Only BEGIN IMMEDIATE stalled -> records sqlite_begin_wait only.
        record_write_timing(&history, "bots_write_hold", caller, 650, 15, 5, 20);
        let snap1 = history.bots_cache().live_watchdog().snapshot();
        assert_eq!(snap1.counts.active, 1);
        assert_eq!(snap1.active[0].key, "sqlite:sqlite_begin_wait");

        // Only transaction body/commit stalled -> records bots_write_hold.
        record_write_timing(&history, "bots_write_hold", caller, 15, 620, 100, 720);
        let snap2 = history.bots_cache().live_watchdog().snapshot();
        assert_eq!(snap2.counts.active, 2);
        assert!(snap2.active.iter().any(|e| e.key == "sqlite:sqlite_begin_wait"));
        assert!(snap2.active.iter().any(|e| e.key == "sqlite:bots_write_hold"));

        // bots_attempt_hold is tracked under its own key independently.
        record_write_timing(&history, "bots_attempt_hold", caller, 10, 200, 650, 850);
        let snap3 = history.bots_cache().live_watchdog().snapshot();
        assert_eq!(snap3.counts.active, 3);
        assert!(snap3.active.iter().any(|e| e.key == "sqlite:bots_attempt_hold"));
    }
}
