//! Server-side bot creation by the main bot (`swarmhub-herdr bot create` / MCP `bot_create`).
//!
//! Only the server's main bot (`actor.main == true`) may create a bot directly. Non-main bots and helpers are
//! strictly rejected. When template/model are omitted, the new bot inherits from the main bot (or uses the server
//! default when a different template is requested without an explicit model) — never hardcoded model IDs.

use super::{Bot, Ctx, NAME_SHAPE, Registration, TEXT_SHAPE, missions, notes, rules};
use crate::bot_agent_settings::Autonomy;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MAIN_ONLY: &str = "Only the server's main bot can create a bot.";
pub(crate) const CLI_USAGE: &str = "Use bot create NAME --instructions TEXT [--template T] [--model M] [--mission TEXT] [--autonomy careful|balanced|full] [--document-read-only], or bot create - with JSON on stdin.";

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
    let answer = Created {
        id: bot.id,
        name: bot.name,
        agent_name: bot.agent_name,
        template: bot.template,
        model: bot.model,
        autonomy: effective_autonomy,
        document_read_only,
        mission: planted_mission,
    };
    Ok(Ok(
        serde_json::to_string_pretty(&answer).expect("created bot serializes"),
    ))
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
}
