//! Server-side bot creation by the main bot (`swarmhub-herdr bot create` / MCP `bot_create`).
//!
//! Only the server's main bot (`actor.main == true`) may create a bot directly. Non-main bots and helpers are
//! strictly rejected. When template/model are omitted, the new bot inherits from the main bot (or uses the server
//! default when a different template is requested without an explicit model) — never hardcoded model IDs.
//!
//! A `create_bot` block with `"decision":"ask"` is a card in the app, which creates the bot itself when the person
//! accepts it. The app then reports the decision here (`decided`), so the new bot gets its first brief and the bot
//! that proposed it is woken.

use super::{Bot, Ctx, NAME_SHAPE, Registration, TEXT_SHAPE, blocks, missions, notes, rules};
use crate::bot_agent_settings::Autonomy;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MAIN_ONLY: &str = "Only the server's main bot can create a bot.";
pub(crate) const CLI_USAGE: &str = "Use bot create NAME --instructions TEXT [--initial-brief TEXT] [--template T] [--model M] [--mission TEXT] [--autonomy careful|balanced|full] [--document-read-only], or bot create - with JSON on stdin.";

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateRequest {
    pub name: String,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission: Option<String>,
    /// The first task, handed to the new bot by its creator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_brief: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autonomy: Option<Autonomy>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub document_read_only: bool,
}

#[derive(Debug, Serialize)]
struct Created {
    id: String,
    name: String,
    agent_name: String,
    template: String,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    autonomy: Option<Autonomy>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    document_read_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    mission: Option<String>,
    /// What became of the brief; left out when none was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    initial_brief: Option<String>,
}

/// What the person (or, with `by_person` false, the main bot itself) decided about a proposed bot.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProposalDecision {
    /// The client's id of the proposal. The same id again changes nothing and gets the first answer.
    pub proposal: String,
    pub name: String,
    pub outcome: ProposalOutcome,
    /// The new bot's id, when it was created. It has to be registered already.
    #[serde(default)]
    pub bot: Option<String>,
    #[serde(default)]
    pub initial_brief: Option<String>,
    #[serde(default = "by_person")]
    pub by_person: bool,
}

fn by_person() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProposalOutcome {
    Created,
    Declined,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProposalAnswer {
    pub outcome: ProposalOutcome,
    /// The hand-off that carries the brief.
    pub handoff: Option<i64>,
    /// Why a brief was not delivered. The proposing bot is told as well.
    pub brief_refused: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DecisionRefusal {
    /// The app registers a new bot a moment after it creates it: ask again.
    NotRegistered,
    Invalid(&'static str),
}

fn parse_autonomy(raw: &str) -> Result<Autonomy, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "careful" => Ok(Autonomy::Careful),
        "balanced" => Ok(Autonomy::Balanced),
        "full" => Ok(Autonomy::Full),
        _ => Err("`autonomy` must be one of: careful, balanced, full.".into()),
    }
}

/// Parses `swarmhub-herdr bot create ...` arguments (or `bot create -` JSON on stdin).
pub(crate) fn parse_cli(
    rest: &[&str],
    stdin: impl FnOnce() -> Result<String, String>,
) -> Result<CreateRequest, String> {
    if rest == ["-"] {
        let raw = stdin()?;
        return serde_json::from_str(&raw).map_err(|e| format!("Invalid bot create JSON: {e}"));
    }
    let Some((&name, mut tail)) = rest.split_first() else {
        return Err(CLI_USAGE.into());
    };
    if name.starts_with("--") || name == "-" {
        return Err(CLI_USAGE.into());
    }
    let mut instructions: Option<String> = None;
    let mut template: Option<String> = None;
    let mut model: Option<String> = None;
    let mut mission: Option<String> = None;
    let mut initial_brief: Option<String> = None;
    let mut autonomy: Option<Autonomy> = None;
    let mut document_read_only = false;
    let mut stdin = Some(stdin);
    let mut read_text = |value: &str| -> Result<String, String> {
        if value == "-" {
            let reader = stdin
                .take()
                .ok_or_else(|| "Only one option may read from standard input (`-`).".to_owned())?;
            reader()
        } else {
            Ok(value.to_owned())
        }
    };
    while let Some(first) = tail.first().copied() {
        if first == "--document-read-only" {
            document_read_only = true;
            tail = &tail[1..];
            continue;
        }
        if !first.starts_with("--") {
            return Err(CLI_USAGE.into());
        }
        let (flag, value, consumed) = match first.split_once('=') {
            Some((flag, value)) => (flag, value, 1),
            None => (first, *tail.get(1).ok_or(CLI_USAGE)?, 2),
        };
        match flag {
            "--instructions" if instructions.is_none() => instructions = Some(read_text(value)?),
            "--template" if template.is_none() => template = Some(value.to_owned()),
            "--model" if model.is_none() => model = Some(value.to_owned()),
            "--mission" if mission.is_none() => mission = Some(read_text(value)?),
            "--initial-brief" if initial_brief.is_none() => initial_brief = Some(read_text(value)?),
            "--autonomy" if autonomy.is_none() => autonomy = Some(parse_autonomy(value)?),
            _ => return Err(format!("Unknown or repeated bot create flag: {flag}.")),
        }
        tail = &tail[consumed..];
    }
    let instructions = instructions.ok_or_else(|| "Provide standing instructions with --instructions TEXT.".to_owned())?;
    Ok(CreateRequest {
        name: name.to_owned(),
        instructions,
        template,
        model,
        mission,
        initial_brief,
        autonomy,
        document_read_only,
    })
}

/// Parses MCP `bot_create` tool arguments.
pub(crate) fn parse_mcp(args: &serde_json::Map<String, Value>) -> Result<CreateRequest, String> {
    let required = |key: &str| -> Result<String, String> {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| format!("Missing or empty required string argument `{key}`."))
    };
    let optional_str = |key: &str| -> Result<Option<String>, String> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok((!text.trim().is_empty()).then(|| text.clone())),
            Some(_) => Err(format!("Argument `{key}` must be a string.")),
        }
    };
    let autonomy = match optional_str("autonomy")? {
        Some(raw) => Some(parse_autonomy(&raw)?),
        None => None,
    };
    let document_read_only = match args.get("document_read_only") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("Argument `document_read_only` must be a boolean.".into()),
    };
    Ok(CreateRequest {
        name: required("name")?,
        instructions: required("instructions")?,
        template: optional_str("template")?,
        model: optional_str("model")?,
        mission: optional_str("mission")?,
        initial_brief: optional_str("initial_brief")?,
        autonomy,
        document_read_only,
    })
}

fn new_uuid_v4() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    use std::fmt::Write;
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("system random for UUID v4");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut uuid = String::with_capacity(36);
    for (index, byte) in bytes.into_iter().enumerate() {
        if [4, 6, 8, 10].contains(&index) {
            uuid.push('-');
        }
        write!(uuid, "{byte:02x}").expect("writing to String");
    }
    uuid
}

fn plain(text: &str, limit: usize) -> bool {
    text.len() <= limit
        && !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
}

fn single_line(text: &str, limit: usize) -> bool {
    text.len() <= limit && !text.chars().any(char::is_control)
}

fn autonomy_rank(autonomy: Autonomy) -> u8 {
    match autonomy {
        Autonomy::Careful => 0,
        Autonomy::Balanced => 1,
        Autonomy::Full => 2,
    }
}

/// Creates a new bot on the server on behalf of `actor` (strictly main-bot-only).
pub(crate) fn create(
    ctx: &Ctx<'_>,
    actor: &Bot,
    request: CreateRequest,
) -> rusqlite::Result<Result<String, String>> {
    if !actor.main {
        return Ok(Err(MAIN_ONLY.to_owned()));
    }
    let name = request.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 40 || name.chars().any(char::is_control) {
        return Ok(Err(NAME_SHAPE.to_owned()));
    }
    let lowered = name.to_lowercase();
    if super::all(ctx.db)?
        .iter()
        .any(|existing| existing.name.to_lowercase() == lowered)
    {
        return Ok(Err(format!(
            "A bot named \"{name}\" already exists on this server."
        )));
    }
    let instructions = request.instructions.trim().to_owned();
    if instructions.is_empty() {
        return Ok(Err("Provide standing instructions for the new bot.".into()));
    }
    if !plain(&instructions, 12 * 1024) {
        return Ok(Err(TEXT_SHAPE.to_owned()));
    }
    let brief = request.initial_brief.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if brief.is_some_and(|text| text.chars().count() > blocks::MESSAGE_CHARS) {
        return Ok(Err("`initial_brief` takes up to 4000 characters.".into()));
    }
    let template = match request.template.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => {
            if !plain(explicit, 32) {
                return Ok(Err(TEXT_SHAPE.to_owned()));
            }
            if crate::runtimes::retired_name(explicit) {
                return Ok(Err(crate::runtimes::GEMINI_RETIRED.to_owned()));
            }
            if !crate::ai_accounts::template_registered(ctx.db, explicit)? {
                return Ok(Err("This AI account no longer exists.".into()));
            }
            explicit.to_owned()
        }
        None => actor.template.clone(),
    };
    let model = match request.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => {
            if !single_line(explicit, 160) {
                return Ok(Err(TEXT_SHAPE.to_owned()));
            }
            explicit.to_owned()
        }
        None if template == actor.template => actor.model.clone(),
        None => String::new(),
    };
    let actor_settings = crate::bot_agent_settings::for_bot(ctx.db, &actor.id)?;
    let max_autonomy = actor_settings
        .autonomy
        .or((!actor_settings.auto_mode).then_some(Autonomy::Careful));
    if let (Some(requested), Some(limit)) = (request.autonomy, max_autonomy)
        && autonomy_rank(requested) > autonomy_rank(limit)
    {
        return Ok(Err(format!(
            "Cannot create a bot with `{}` autonomy when {} is limited to `{}`.",
            requested.name(),
            notes::line(&actor.name),
            limit.name()
        )));
    }
    let effective_autonomy = request
        .autonomy
        .or_else(|| (max_autonomy == Some(Autonomy::Careful)).then_some(Autonomy::Careful));
    let document_read_only = request.document_read_only || actor_settings.document_read_only;
    let mut projects = Vec::new();
    for project_id in &actor.projects {
        if crate::projects::one(ctx.db, *project_id)?.is_some() {
            projects.push(*project_id);
        }
    }
    let id = new_uuid_v4();
    let registration = Registration {
        id: id.clone(),
        name: Some(name),
        agent_name: None,
        main: Some(false),
        template: Some(template),
        model: Some(model),
        instructions: Some(instructions),
        projects: Some(projects),
        may_message: Some(true),
        takes_messages: Some(true),
        takes_initiative: Some(true),
        sleeping: Some(false),
        notifications: Some(true),
        fallback: Some(true),
        ..Default::default()
    };
    let bot = match super::register(ctx.db, &registration, ctx.now)? {
        Ok((bot, _)) => bot,
        Err(refused) => return Ok(Err(refused.to_string())),
    };
    if effective_autonomy.is_some() || document_read_only {
        let autonomy_name = effective_autonomy.map(Autonomy::name);
        ctx.db.execute(
            "INSERT INTO bot_agent_settings(bot,autonomy,document_read_only,auto_mode) VALUES(?1,?2,?3,1)
             ON CONFLICT(bot) DO UPDATE SET autonomy=coalesce(excluded.autonomy, autonomy),
               document_read_only=max(document_read_only, excluded.document_read_only)",
            params![bot.id, autonomy_name, document_read_only],
        )?;
    }
    let planted_mission = match request.mission.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(objective) => {
            match missions::set(
                ctx,
                &bot,
                objective,
                &missions::Options::default(),
                missions::Author::Person,
            )? {
                Ok(mission) => Some(mission.objective),
                Err(why) => return Ok(Err(why)),
            }
        }
        None => None,
    };
    rules::entry(
        ctx,
        &actor.id,
        "notice",
        &format!(
            "{} created bot \"{}\" ({}).",
            notes::line(&actor.name),
            notes::line(&bot.name),
            bot.agent_name
        ),
        rules::About {
            code: Some("bot_created"),
            ..rules::About::default()
        },
        false,
        false,
    )?;
    // The bot exists either way: a brief that could not be sent is said in the answer.
    let initial_brief = match brief {
        Some(text) => Some(match rules::brief(ctx, actor, &bot, text, false)? {
            Ok(sent) => format!("Delivered as hand-off #{}. Its result comes to you later as a message.", sent.id),
            Err(why) => format!("NOT delivered: {}", why.text()),
        }),
        None => None,
    };
    let answer = Created {
        id: bot.id,
        name: bot.name,
        agent_name: bot.agent_name,
        template: bot.template,
        model: bot.model,
        autonomy: effective_autonomy,
        document_read_only,
        mission: planted_mission,
        initial_brief,
    };
    Ok(Ok(
        serde_json::to_string_pretty(&answer).expect("created bot serializes"),
    ))
}

/// The app's report of what came of `proposer`'s proposal for a new bot. A bot that was created gets its first
/// brief from the proposer, and the proposer is woken with the outcome, once per proposal. A bot made with
/// `create` has no such note: its creator reads the answer in the same turn.
pub(crate) fn decided(
    ctx: &Ctx<'_>,
    proposer: &Bot,
    decision: &ProposalDecision,
) -> rusqlite::Result<Result<ProposalAnswer, DecisionRefusal>> {
    let proposal = decision.proposal.trim();
    if proposal.is_empty() || !single_line(proposal, 1024) {
        return Ok(Err(DecisionRefusal::Invalid("Send the proposal's id.")));
    }
    let name = decision.name.trim();
    if name.is_empty() || !single_line(name, 1024) {
        return Ok(Err(DecisionRefusal::Invalid(NAME_SHAPE)));
    }
    let key = format!("bot_proposal:{}:{proposal}", proposer.id);
    let saved: Option<String> = ctx
        .db
        .query_row("SELECT value FROM bot_state WHERE key=?1", [&key], |row| row.get(0))
        .optional()?;
    if let Some(answer) = saved.and_then(|raw| serde_json::from_str(&raw).ok()) {
        return Ok(Ok(answer));
    }
    let mut answer = ProposalAnswer {
        outcome: decision.outcome,
        handoff: None,
        brief_refused: None,
    };
    let text = match decision.outcome {
        ProposalOutcome::Declined => notes::proposal_declined(name),
        ProposalOutcome::Created => {
            let Some(id) = decision
                .bot
                .as_deref()
                .map(|id| id.trim().to_ascii_lowercase())
                .filter(|id| !id.is_empty())
            else {
                return Ok(Err(DecisionRefusal::Invalid("Send the new bot's id.")));
            };
            if id == proposer.id {
                return Ok(Err(DecisionRefusal::Invalid("A bot cannot be its own proposal.")));
            }
            let Some(bot) = super::one(ctx.db, &id)? else {
                return Ok(Err(DecisionRefusal::NotRegistered));
            };
            if let Some(brief) = decision.initial_brief.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                match rules::brief(ctx, proposer, &bot, brief, decision.by_person)? {
                    Ok(sent) => answer.handoff = Some(sent.id),
                    Err(why) => answer.brief_refused = Some(why.text()),
                }
            }
            let brief = match (answer.handoff, answer.brief_refused.as_deref()) {
                (Some(handoff), _) => notes::Brief::Delivered(handoff),
                (None, Some(why)) => notes::Brief::Refused(why),
                (None, None) => notes::Brief::None,
            };
            notes::proposal_created(ctx.cmd, &bot.name, &bot.id, &brief, decision.by_person)
        }
    };
    rules::post(
        ctx,
        rules::Post {
            bot: &proposer.id,
            text: &text,
            cause: "note",
            ..rules::Post::default()
        },
    )?;
    ctx.db.execute(
        "INSERT OR REPLACE INTO bot_state(key,value) VALUES(?1,?2)",
        params![key, serde_json::to_string(&answer).expect("proposal answer serializes")],
    )?;
    Ok(Ok(answer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{self, Settings, testing};
    use serde_json::json;

    #[test]
    fn main_bot_creates_bot_inheriting_template_model_and_projects() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Ops"]);
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE bots SET template='swarmhub-codex', model='custom-model-1' WHERE name='Jarvis'",
                [],
            )
            .unwrap();
        }
        let jarvis = testing::bot(&history, "Jarvis");
        let ops = testing::bot(&history, "Ops");

        // Non-main bot is strictly rejected.
        let refused = testing::at(&history, 1_794_830_400_000, &Settings::default(), |ctx| {
            create(
                ctx,
                &ops,
                CreateRequest {
                    name: "Unauthorized".into(),
                    instructions: "Should fail.".into(),
                    ..Default::default()
                },
            )
        });
        assert_eq!(refused.unwrap_err(), MAIN_ONLY);

        // Main bot succeeds, inherits template + model, generates lowercase UUID v4 + slug-xxxxxx agent_name.
        let raw = testing::at(&history, 1_794_830_400_000, &Settings::default(), |ctx| {
            create(
                ctx,
                &jarvis,
                CreateRequest {
                    name: "JetClerk".into(),
                    instructions: "Handle jet bookings and summaries.".into(),
                    mission: Some("Keep travel bookings accurate.".into()),
                    autonomy: Some(Autonomy::Full),
                    document_read_only: true,
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let created: Value = serde_json::from_str(&raw).unwrap();
        let id = created["id"].as_str().unwrap();
        assert_eq!(id.len(), 36);
        assert_eq!(id, id.to_ascii_lowercase());
        assert_eq!(&id[14..15], "4");
        assert_eq!(created["name"], "JetClerk");
        assert_eq!(created["agent_name"], bots::agent_name("JetClerk", id));
        assert_eq!(created["template"], "swarmhub-codex");
        assert_eq!(created["model"], "custom-model-1");
        assert_eq!(created["autonomy"], "full");
        assert_eq!(created["document_read_only"], true);
        assert_eq!(created["mission"], "Keep travel bookings accurate.");

        let db = history.db().unwrap();
        let saved = bots::one(&db, id).unwrap().unwrap();
        assert!(!saved.main);
        assert_eq!(saved.revision, 1);
        assert_eq!(saved.instructions, "Handle jet bookings and summaries.");
        let settings = crate::bot_agent_settings::for_bot(&db, id).unwrap();
        assert_eq!(settings.autonomy, Some(Autonomy::Full));
        assert!(settings.document_read_only);
        assert!(settings.auto_mode);
        let mission = missions::latest(&db, id, 1_794_830_400_000).unwrap().unwrap();
        assert_eq!(mission.objective, "Keep travel bookings accurate.");
        let (unread, notify, text): (bool, bool, String) = db
            .query_row(
                "SELECT unread, notify, text FROM bot_history WHERE bot=?1 AND code='bot_created'",
                [&jarvis.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(!unread && !notify);
        assert!(text.contains("JetClerk"));
        drop(db);

        // Duplicate name rejected case-insensitively.
        let dup = testing::at(&history, 1_794_830_400_000, &Settings::default(), |ctx| {
            create(
                ctx,
                &jarvis,
                CreateRequest {
                    name: "jetclerk".into(),
                    instructions: "Duplicate.".into(),
                    ..Default::default()
                },
            )
        });
        assert!(dup.unwrap_err().contains("already exists"));
    }

    #[test]
    fn explicit_different_template_uses_server_default_model_when_omitted() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE bots SET template='swarmhub-codex', model='codex-model' WHERE name='Jarvis'",
                [],
            )
            .unwrap();
        }
        let jarvis = testing::bot(&history, "Jarvis");
        let raw = testing::at(&history, 1_794_830_400_000, &Settings::default(), |ctx| {
            create(
                ctx,
                &jarvis,
                CreateRequest {
                    name: "Reader".into(),
                    instructions: "Read documents carefully.".into(),
                    template: Some("swarmhub-claude".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let created: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(created["template"], "swarmhub-claude");
        assert_eq!(created["model"], "");
    }

    #[test]
    fn parses_cli_flags_stdin_and_json() {
        let parsed = parse_cli(
            &[
                "JetClerk",
                "--instructions",
                "Handle flight ops.",
                "--template=swarmhub-codex",
                "--model",
                "m-1",
                "--mission",
                "Monitor flights.",
                "--autonomy",
                "balanced",
                "--document-read-only",
            ],
            || unreachable!(),
        )
        .unwrap();
        assert_eq!(parsed.name, "JetClerk");
        assert_eq!(parsed.instructions, "Handle flight ops.");
        assert_eq!(parsed.template.as_deref(), Some("swarmhub-codex"));
        assert_eq!(parsed.model.as_deref(), Some("m-1"));
        assert_eq!(parsed.mission.as_deref(), Some("Monitor flights."));
        assert_eq!(parsed.initial_brief, None);
        assert_eq!(parsed.autonomy, Some(Autonomy::Balanced));
        assert!(parsed.document_read_only);

        let from_stdin = parse_cli(&["Scout", "--instructions", "-"], || Ok("From stdin.".into())).unwrap();
        assert_eq!(from_stdin.instructions, "From stdin.");

        let from_json = parse_cli(&["-"], || {
            Ok(json!({
                "name": "Scout",
                "instructions": "Search primary sources.",
                "autonomy": "careful"
            })
            .to_string())
        })
        .unwrap();
        assert_eq!(from_json.name, "Scout");
        assert_eq!(from_json.autonomy, Some(Autonomy::Careful));

        assert!(parse_cli(&["Scout", "--instructions", "-", "--mission", "-"], || Ok("x".into())).is_err());
        let briefed = parse_cli(&["Scout", "--instructions", "x", "--initial-brief", "-"], || Ok("Compare A and B.".into())).unwrap();
        assert_eq!(briefed.initial_brief.as_deref(), Some("Compare A and B."));
        for (sent, read) in [
            (json!({"name": "Scout", "instructions": "x"}), None),
            (json!({"name": "Scout", "instructions": "x", "initial_brief": null}), None),
            (json!({"name": "Scout", "instructions": "x", "initial_brief": "  "}), None),
            (json!({"name": "Scout", "instructions": "x", "initial_brief": "Go."}), Some("Go.")),
        ] {
            assert_eq!(parse_mcp(sent.as_object().unwrap()).unwrap().initial_brief.as_deref(), read);
        }
        assert!(parse_mcp(json!({"name": "Scout", "instructions": "x", "initial_brief": 1}).as_object().unwrap()).is_err());
        assert!(parse_cli(&["Scout"], || unreachable!()).is_err());
        assert!(parse_cli(&["Scout", "--instructions", "x", "--autonomy", "wild"], || unreachable!()).is_err());
    }

    #[test]
    fn model_rejects_control_characters_including_newline_and_tab() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let jarvis = testing::bot(&history, "Jarvis");
        for bad in ["gpt-6\nrm -rf", "gpt-6\tbad", "gpt-6\x00"] {
            let err = testing::at(&history, 1_794_830_400_000, &Settings::default(), |ctx| {
                create(
                    ctx,
                    &jarvis,
                    CreateRequest {
                        name: "ModelCheck".into(),
                        instructions: "Check model validation.".into(),
                        model: Some(bad.into()),
                        ..Default::default()
                    },
                )
            })
            .unwrap_err();
            assert_eq!(err, TEXT_SHAPE);
        }
    }

    #[test]
    fn constrained_main_bot_cannot_escalate_autonomy_and_inherits_document_read_only() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let jarvis = testing::bot(&history, "Jarvis");
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO bot_agent_settings(bot,autonomy,document_read_only,auto_mode) VALUES(?1,'careful',1,1)",
                [&jarvis.id],
            )
            .unwrap();
        }

        // Escalating above actor's configured Careful autonomy is rejected.
        for escalated in [Autonomy::Balanced, Autonomy::Full] {
            let err = testing::at(&history, 1_794_830_400_000, &Settings::default(), |ctx| {
                create(
                    ctx,
                    &jarvis,
                    CreateRequest {
                        name: "Escalator".into(),
                        instructions: "Should fail.".into(),
                        autonomy: Some(escalated),
                        ..Default::default()
                    },
                )
            })
            .unwrap_err();
            assert!(err.contains("limited to `careful`"));
        }

        // Omitting autonomy/document_read_only inherits Careful + document_read_only=true.
        let raw = testing::at(&history, 1_794_830_400_000, &Settings::default(), |ctx| {
            create(
                ctx,
                &jarvis,
                CreateRequest {
                    name: "SafeBot".into(),
                    instructions: "Read only careful bot.".into(),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let created: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(created["autonomy"], "careful");
        assert_eq!(created["document_read_only"], true);
        let db = history.db().unwrap();
        let saved = crate::bot_agent_settings::for_bot(&db, created["id"].as_str().unwrap()).unwrap();
        assert_eq!(saved.autonomy, Some(Autonomy::Careful));
        assert!(saved.document_read_only);
    }

    const NOW: i64 = 1_794_830_400_000;

    fn decision(sent: Value) -> ProposalDecision {
        serde_json::from_value(sent).unwrap()
    }

    fn decide(history: &crate::history::History, sent: Value) -> Result<ProposalAnswer, DecisionRefusal> {
        let jarvis = testing::bot(history, "Jarvis");
        testing::at(history, NOW, &Settings::default(), |ctx| decided(ctx, &jarvis, &decision(sent)))
    }

    /// Everything waiting to be typed: bot, cause, state, text.
    fn outbox(history: &crate::history::History) -> Vec<(String, String, String, String)> {
        let db = history.db().unwrap();
        let mut rows = db.prepare("SELECT bot,cause,state,text FROM bot_outbox ORDER BY id").unwrap();
        rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn messages(history: &crate::history::History) -> Vec<(String, String, String, String)> {
        let db = history.db().unwrap();
        let mut rows = db.prepare("SELECT kind,sender,receiver,text FROM bot_messages ORDER BY id").unwrap();
        rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn approved_proposal_without_a_brief_wakes_the_proposer_once() {
        // An omitted, null or blank brief is the same: an older app never sends the field.
        for extra in [json!({}), json!({"initial_brief": null}), json!({"initial_brief": " \n "})] {
            let (_scratch, history) = testing::journal(&["Jarvis", "Scout"]);
            let mut sent = json!({"proposal": "m1#scout", "name": "Scout", "outcome": "created", "bot": "SCOUT-ID"});
            sent.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let first = decide(&history, sent.clone()).unwrap();
            assert_eq!(first, ProposalAnswer { outcome: ProposalOutcome::Created, handoff: None, brief_refused: None });
            let waiting = outbox(&history);
            assert_eq!(waiting.len(), 1);
            let (bot, cause, state, text) = &waiting[0];
            assert_eq!((bot.as_str(), cause.as_str(), state.as_str()), ("jarvis-id", "note", "pending"));
            assert!(text.contains("approved your proposal") && text.contains("\"Scout\" now exists (id scout-id)"), "{text}");
            assert!(text.contains("ready for your brief") && text.contains("bot handoff \"Scout\" -"), "{text}");
            assert!(messages(&history).is_empty());

            // The app sends it again when it did not hear the answer.
            assert_eq!(decide(&history, sent).unwrap(), first);
            assert_eq!(outbox(&history).len(), 1);
        }
    }

    #[test]
    fn approved_proposals_hand_over_their_briefs_and_wake_the_proposer() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Scout", "Writer"]);
        // Two bots of one reply: each brief is its own work, so the second is not refused for the first.
        let mut works = Vec::new();
        for (name, id) in [("Scout", "scout-id"), ("Writer", "writer-id")] {
            let sent = json!({"proposal": format!("m1#{name}"), "name": name, "outcome": "created", "bot": id,
                "initial_brief": " Compare A and B. "});
            let answer = decide(&history, sent.clone()).unwrap();
            let handoff = answer.handoff.expect("the brief was delivered");
            assert_eq!(answer.brief_refused, None);
            let (brief, note) = {
                let waiting = outbox(&history);
                (waiting[waiting.len() - 2].clone(), waiting[waiting.len() - 1].clone())
            };
            assert_eq!((brief.0.as_str(), brief.1.as_str(), brief.2.as_str()), (id, "message", "pending"));
            assert!(brief.3.contains("Compare A and B.") && brief.3.contains(&format!("bot accept {handoff}")));
            assert_eq!((note.0.as_str(), note.1.as_str(), note.2.as_str()), ("jarvis-id", "note", "pending"));
            assert!(note.3.contains(&format!("\"{name}\" now exists (id {id})")), "{}", note.3);
            assert!(note.3.contains(&format!("delivered as hand-off #{handoff}")) && !note.3.contains("ready for your brief"));
            let db = history.db().unwrap();
            works.push(rules::message(&db, handoff).unwrap().unwrap().work);
            let lines: i64 = db
                .query_row("SELECT count(*) FROM bot_history WHERE message=?1 AND bot IN ('jarvis-id',?2)", params![handoff, id], |row| row.get(0))
                .unwrap();
            assert_eq!(lines, 2, "both chats show the brief");
            drop(db);
            assert_eq!(decide(&history, sent).unwrap(), answer);
        }
        assert_ne!(works[0], works[1]);
        assert_eq!(outbox(&history).len(), 4);
        for (sent, to) in messages(&history).iter().zip(["scout-id", "writer-id"]) {
            assert_eq!(
                (sent.0.as_str(), sent.1.as_str(), sent.2.as_str(), sent.3.as_str()),
                ("handoff", "jarvis-id", to, "Compare A and B.")
            );
        }
        assert_eq!(messages(&history).len(), 2);
    }

    #[test]
    fn declined_proposal_creates_nothing_and_wakes_the_proposer() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Ops"]);
        let bots_before = bots::all(&history.db().unwrap()).unwrap().len();
        let answer = decide(
            &history,
            json!({"proposal": "m1#scout", "name": "Scout", "outcome": "declined", "initial_brief": "Compare A and B."}),
        )
        .unwrap();
        assert_eq!(answer, ProposalAnswer { outcome: ProposalOutcome::Declined, handoff: None, brief_refused: None });
        assert_eq!(bots::all(&history.db().unwrap()).unwrap().len(), bots_before);
        assert!(messages(&history).is_empty());
        let waiting = outbox(&history);
        assert_eq!(waiting.len(), 1);
        assert_eq!((waiting[0].0.as_str(), waiting[0].2.as_str()), ("jarvis-id", "pending"));
        assert!(waiting[0].3.contains("dismissed your proposal for a bot named \"Scout\""), "{}", waiting[0].3);
    }

    #[test]
    fn a_proposal_waits_for_registration_and_says_when_its_brief_was_refused() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Scout"]);
        let sent = |bot: &str, brief: &str| json!({"proposal": "m1#scout", "name": "Scout", "outcome": "created", "bot": bot, "initial_brief": brief});
        assert_eq!(decide(&history, sent("not-yet", "Go.")), Err(DecisionRefusal::NotRegistered));
        assert!(matches!(decide(&history, sent("jarvis-id", "Go.")), Err(DecisionRefusal::Invalid(_))));
        assert!(outbox(&history).is_empty(), "nothing is said before the bot is there");

        let answer = decide(&history, sent("scout-id", &"x".repeat(blocks::MESSAGE_CHARS + 1))).unwrap();
        assert!(answer.handoff.is_none() && answer.brief_refused.is_some());
        assert!(messages(&history).is_empty());
        let waiting = outbox(&history);
        assert_eq!(waiting.len(), 1);
        assert!(waiting[0].3.contains("NOT delivered") && waiting[0].3.contains("4000 characters"), "{}", waiting[0].3);
    }

    #[test]
    fn a_created_proposal_without_a_bot_id_is_invalid() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        for bot in [json!(null), json!(""), json!(" \n\t ")] {
            let sent = json!({"proposal": "m1#scout", "name": "Scout", "outcome": "created", "bot": bot});
            assert_eq!(
                decide(&history, sent),
                Err(DecisionRefusal::Invalid("Send the new bot's id.")),
                "{bot}"
            );
        }
        assert!(outbox(&history).is_empty());
    }

    #[test]
    fn direct_creation_hands_over_its_brief_without_waking_the_creator() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let jarvis = testing::bot(&history, "Jarvis");
        let make = |name: &str, brief: Option<String>| {
            testing::at(&history, NOW, &Settings::default(), |ctx| {
                create(
                    ctx,
                    &jarvis,
                    CreateRequest {
                        name: name.into(),
                        instructions: "Search primary sources.".into(),
                        initial_brief: brief,
                        ..Default::default()
                    },
                )
            })
        };
        let plain: Value = serde_json::from_str(&make("Plain", None).unwrap()).unwrap();
        assert!(plain.get("initial_brief").is_none());
        assert!(outbox(&history).is_empty());

        let briefed: Value = serde_json::from_str(&make("Scout", Some("Compare A and B.".into())).unwrap()).unwrap();
        assert!(briefed["initial_brief"].as_str().unwrap().starts_with("Delivered as hand-off #"));
        let waiting = outbox(&history);
        assert_eq!(waiting.len(), 1, "the creator already has the answer");
        assert_eq!(waiting[0].0, briefed["id"].as_str().unwrap());
        assert!(waiting[0].3.contains("Compare A and B."));

        assert!(make("Long", Some("x".repeat(blocks::MESSAGE_CHARS + 1))).unwrap_err().contains("4000"));
        assert!(!bots::all(&history.db().unwrap()).unwrap().iter().any(|bot| bot.name == "Long"));
    }
}
