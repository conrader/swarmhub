//! Main-bot administration for per-bot settings and integration access rights/grants
//! (Gmail, Google Drive, Google Calendar, WhatsApp).
//!
//! Only the main bot or operator may administer settings and rights. A bot can also change
//! its own reasoning effort settings. Updates reuse canonical validators, emit non-notifying audit rows
//! in `bot_history`, and trigger `History::notify_changed()` in `bots::desk`.

use super::{Bot, Ctx, Registration, notes};
use crate::bot_agent_settings::{
    self, AgentSettingsPatch, ContextRotationValue, EffectivePolicy, EffortPatch, SessionCapValue,
    TierPatch,
};
use crate::command_reviewer::Candidate;
use crate::helpers::policy::Policy as HelperPolicy;
use crate::runtimes::Catalog;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const RIGHTS_MAIN_ONLY: &str =
    "Only the main bot can update bot integration rights.";
pub(crate) const SETTINGS_MAIN_ONLY: &str = "Only the main bot can change settings beyond your own reasoning effort.";
pub(crate) const RIGHTS_READ_MAIN_ONLY: &str =
    "Only the main bot can inspect another bot's integration rights.";
pub(crate) const SETTINGS_READ_MAIN_ONLY: &str =
    "Only the main bot can inspect another bot's settings.";

/// Partial update to a bot's row settings (`bots`) and agent settings (`bot_agent_settings`).
/// Omitted fields are preserved, except that changing templates resets an omitted model.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct BotSettingsEdit {
    #[serde(flatten)]
    pub effort: EffortPatch,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projects: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autonomy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_every_tool: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_rotation_tokens: Option<ContextRotationValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helper_choice: Option<TierPatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helper_review_choice: Option<TierPatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_reviewer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer_bot_id: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_cap_cents: Option<SessionCapValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sleeping: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub takes_messages: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub may_message: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub takes_initiative: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notifications: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<bool>,
}

impl BotSettingsEdit {
    pub(crate) fn has_bot_row_changes(&self) -> bool {
        self.name.is_some()
            || self.template.is_some()
            || self.model.is_some()
            || self.instructions.is_some()
            || self.projects.is_some()
            || self.sleeping.is_some()
            || self.takes_messages.is_some()
            || self.may_message.is_some()
            || self.takes_initiative.is_some()
            || self.notifications.is_some()
            || self.fallback.is_some()
    }

    pub(crate) fn agent_patch(&self) -> AgentSettingsPatch {
        AgentSettingsPatch {
            autonomy: self.autonomy.clone(),
            auto_mode: self.auto_mode,
            review_every_tool: self.review_every_tool,
            document_read_only: self.document_read_only,
            context_rotation_tokens: self.context_rotation_tokens,
            choice: self.helper_choice.clone(),
            review_choice: self.helper_review_choice.clone(),
            command_reviewer: self.command_reviewer.clone(),
            reviewer_bot_id: self.reviewer_bot_id.clone(),
            session_cap_cents: self.session_cap_cents,
        }
    }

    pub(crate) fn needs_templates(&self) -> bool {
        self.effort.needs_validation()
            || self.template.is_some()
            || self.model.is_some()
            || self.agent_patch().needs_templates()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.effort == EffortPatch::default() && self.only_effort()
    }

    fn only_effort(&self) -> bool {
        !self.has_bot_row_changes() && self.agent_patch().is_empty()
    }
}

/// Resolves a bot query by exact id (case-insensitive), canonical name (case-insensitive), or
/// `agent_name`. Rejects unknown or ambiguous names cleanly.
pub(crate) fn resolve_bot(db: &Connection, query: &str) -> rusqlite::Result<Result<Bot, String>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Err("Bot name cannot be empty.".into()));
    }
    if let Some(bot) = super::one(db, &trimmed.to_ascii_lowercase())? {
        return Ok(Ok(bot));
    }
    let bots = super::all(db)?;
    let wanted = notes::line(trimmed).to_lowercase();
    let by_name: Vec<Bot> = bots
        .iter()
        .filter(|bot| notes::line(&bot.name).to_lowercase() == wanted)
        .cloned()
        .collect();
    let matches = if !by_name.is_empty() {
        by_name
    } else {
        bots.into_iter()
            .filter(|bot| {
                bot.id.eq_ignore_ascii_case(trimmed)
                    || bot.agent_name.eq_ignore_ascii_case(trimmed)
            })
            .collect()
    };
    let label: String = notes::line(trimmed).chars().take(40).collect();
    match matches.as_slice() {
        [bot] => Ok(Ok(bot.clone())),
        [] => Ok(Err(format!(
            "No bot named \"{label}\" here. `bot list` shows the bots."
        ))),
        _ => Ok(Err(format!(
            "More than one bot matches \"{label}\". Use an exact bot name or id from `bot list`."
        ))),
    }
}

fn actor_label(actor: Option<&Bot>) -> String {
    match actor {
        Some(bot) => format!("{} ({})", notes::line(&bot.name), bot.id),
        None => "person".into(),
    }
}

fn record_audit(
    ctx: &Ctx<'_>,
    target_bot_id: &str,
    code: &str,
    text: &str,
) -> rusqlite::Result<()> {
    ctx.db.execute(
        "INSERT INTO bot_history(bot,kind,code,text,at_ms,unread,notify)
         VALUES (?1,'notice',?2,?3,?4,0,0)",
        params![target_bot_id, code, text, ctx.now],
    )?;
    Ok(())
}

/// Lists connected Gmail, Google Drive, Google Calendar, and WhatsApp accounts and their grants.
pub(crate) fn rights_show(
    ctx: &Ctx<'_>,
    actor: Option<&Bot>,
    bot: Option<&str>,
) -> rusqlite::Result<Result<String, String>> {
    let target: Option<Bot> = match (actor, bot) {
        (Some(caller), Some(name)) if !caller.main => {
            let resolved = match resolve_bot(ctx.db, name)? {
                Ok(b) => b,
                Err(err) => return Ok(Err(err)),
            };
            if resolved.id != caller.id {
                return Ok(Err(RIGHTS_READ_MAIN_ONLY.into()));
            }
            Some(resolved)
        }
        (Some(caller), None) if !caller.main => Some(caller.clone()),
        (_, Some(name)) => match resolve_bot(ctx.db, name)? {
            Ok(b) => Some(b),
            Err(err) => return Ok(Err(err)),
        },
        (_, None) => None,
    };
    let filter = target.as_ref().map(|b| b.name.as_str());
    let mut gmail = crate::gmail_integration::list_rights(ctx.db, filter)?;
    let mut gdrive = crate::gdrive_integration::list_rights(ctx.db, filter)?;
    let mut gcal = crate::gcal_integration::list_rights(ctx.db, filter)?;
    let mut github = crate::github_integration::list_rights(ctx.db, filter)?;
    let mut whatsapp = crate::whatsapp_integration::list_rights(ctx.db, filter)?;
    let mut telegram = crate::telegram_integration::list_rights(ctx.db, filter)?;
    let mut line = crate::line_integration::list_rights(ctx.db, filter)?;
    let mut wechat = crate::wechat_integration::list_rights(ctx.db, filter)?;
    let mut messenger = crate::messenger_integration::list_rights(ctx.db, filter)?;
    if actor.is_some_and(|caller| !caller.main) {
        let has_grants = |account: &Value| {
            account
                .get("grants")
                .and_then(Value::as_array)
                .is_some_and(|g| !g.is_empty())
        };
        gmail.retain(has_grants);
        gdrive.retain(has_grants);
        gcal.retain(has_grants);
        github.retain(has_grants);
        whatsapp.retain(has_grants);
        telegram.retain(has_grants);
        line.retain(has_grants);
        wechat.retain(has_grants);
        messenger.retain(has_grants);
    }
    let body = json!({
        "bot": target.as_ref().map(|b| json!({ "id": b.id, "name": b.name })),
        "gmail": gmail,
        "gdrive": gdrive,
        "gcal": gcal,
        "github": github,
        "whatsapp": whatsapp,
        "telegram": telegram,
        "line": line,
        "wechat": wechat,
        "messenger": messenger,
    });
    Ok(Ok(serde_json::to_string_pretty(&body)
        .expect("rights view serializes")))
}

/// One change to a bot's integration access.
pub(crate) struct RightsChange<'a> {
    pub provider: &'a str,
    pub bot: &'a str,
    pub access: &'a str,
    pub account: Option<&'a str>,
    pub allow_groups: Option<bool>,
    /// GitHub only: the repositories the bot may use. None keeps the saved list.
    pub repos: Option<&'a crate::github_integration::RepoChoice>,
}

#[cfg(test)]
pub(crate) fn rights_set(
    ctx: &Ctx<'_>,
    actor: Option<&Bot>,
    provider: &str,
    bot: &str,
    access: &str,
    account: Option<&str>,
    allow_groups: Option<bool>,
) -> rusqlite::Result<Result<String, String>> {
    change_rights(ctx, actor, RightsChange { provider, bot, access, account, allow_groups, repos: None })
}

/// Grants, updates, or revokes (`"none"`) an integration grant for a bot. Main bot (or operator) only.
pub(crate) fn change_rights(
    ctx: &Ctx<'_>,
    actor: Option<&Bot>,
    change: RightsChange<'_>,
) -> rusqlite::Result<Result<String, String>> {
    let RightsChange { provider, bot, access, account, allow_groups, repos } = change;
    if actor.is_some_and(|caller| !caller.main) {
        return Ok(Err(RIGHTS_MAIN_ONLY.into()));
    }
    let provider = provider.trim().to_ascii_lowercase();
    if !matches!(
        provider.as_str(),
        "gmail" | "gdrive" | "gcal" | "github" | "whatsapp" | "telegram" | "line" | "wechat" | "messenger"
    ) {
        return Ok(Err(
            "Provider must be one of: gmail, gdrive, gcal, github, whatsapp, telegram, line, wechat, messenger.".into(),
        ));
    }
    if !matches!(provider.as_str(), "whatsapp" | "telegram" | "line" | "wechat" | "messenger") && allow_groups.is_some() {
        return Ok(Err(
            "`allow_groups` is only supported for the whatsapp, telegram, line, wechat, and messenger providers."
                .into(),
        ));
    }
    if provider != "github" && repos.is_some() {
        return Ok(Err("`repos` is only supported for the github provider.".into()));
    }
    let target = match resolve_bot(ctx.db, bot)? {
        Ok(b) => b,
        Err(err) => return Ok(Err(err)),
    };
    let updated = match provider.as_str() {
        "github" => crate::github_integration::set_bot_grant(
            ctx.db,
            &target.name,
            access,
            account,
            repos,
            ctx.now,
        )?,
        "gmail" => {
            crate::gmail_integration::set_bot_grant(ctx.db, &target.name, access, account, ctx.now)?
        }
        "gdrive" => crate::gdrive_integration::set_bot_grant(
            ctx.db,
            &target.name,
            access,
            account,
            ctx.now,
        )?,
        "gcal" => {
            crate::gcal_integration::set_bot_grant(ctx.db, &target.name, access, account, ctx.now)?
        }
        "whatsapp" => crate::whatsapp_integration::set_bot_grant(
            ctx.db,
            &target.name,
            access,
            account,
            allow_groups,
            ctx.now,
        )?,
        "telegram" => crate::telegram_integration::set_bot_grant(
            ctx.db,
            &target.name,
            access,
            account,
            allow_groups,
            ctx.now,
        )?,
        "line" => crate::line_integration::set_bot_grant(
            ctx.db,
            &target.name,
            access,
            account,
            allow_groups,
            ctx.now,
        )?,
        "wechat" => crate::wechat_integration::set_bot_grant(
            ctx.db,
            &target.name,
            access,
            account,
            allow_groups,
            ctx.now,
        )?,
        "messenger" => crate::messenger_integration::set_bot_grant(
            ctx.db,
            &target.name,
            access,
            account,
            allow_groups,
            ctx.now,
        )?,
        _ => unreachable!(),
    };
    let updated = match updated {
        Ok(rows) => rows,
        Err(err) => return Ok(Err(err)),
    };
    let level = access.trim().to_ascii_lowercase();
    let summary_accounts: Vec<String> = updated
        .iter()
        .map(|row| {
            let ident = row["email"]
                .as_str()
                .or_else(|| row["login"].as_str())
                .or_else(|| row["username"].as_str())
                .or_else(|| row["basic_id"].as_str())
                .or_else(|| row["account_handle"].as_str())
                .or_else(|| row["corp_id"].as_str())
                .or_else(|| row["app_id"].as_str())
                .or_else(|| row["phone_number"].as_str())
                .or_else(|| row["label"].as_str())
                .or_else(|| row["account_id"].as_str())
                .unwrap_or("?");
            let prev = row["previous"].as_str().unwrap_or("none");
            let next = row["access"].as_str().unwrap_or(&level);
            format!("{ident}: {prev} -> {next}")
        })
        .collect();
    let audit = format!(
        "{} updated {} rights for {} ({})",
        actor_label(actor),
        provider,
        notes::line(&target.name),
        summary_accounts.join(", ")
    );
    record_audit(ctx, &target.id, "integration_rights", &audit)?;
    let out = json!({
        "provider": provider,
        "bot": { "id": target.id, "name": target.name },
        "access": level,
        "updated": updated,
    });
    Ok(Ok(serde_json::to_string_pretty(&out)
        .expect("rights update serializes")))
}

/// What `helper start --kind` does now. `pinned`: this bot's own helper model wins over any kind.
fn helper_kinds(
    db: &Connection, templates: &[crate::core::Template], catalog: &Catalog, tool_review: bool, pinned: bool,
) -> Value {
    let installed = crate::helpers::Installed { templates, catalog, discovered: None, tool_review };
    crate::helpers::Matrix::for_bots(db, installed, crate::history::now(), pinned)
}

fn render_settings_view(
    db: &Connection,
    bot: &Bot,
    templates: &[crate::core::Template],
) -> rusqlite::Result<Value> {
    let agent = bot_agent_settings::for_bot(db, &bot.id)?;
    let policy = EffectivePolicy::load(db, &bot.id)?;
    let ws_settings = super::Settings::load(db)?;
    let journal_path = db.path().filter(|p| !p.is_empty()).map(std::path::Path::new);
    let catalog = journal_path.map(Catalog::load).unwrap_or_default();
    let (helper_policy, helper_policy_problem) = match journal_path.map(HelperPolicy::load) {
        Some(Ok(hp)) => (Some(hp), None),
        Some(Err(unusable)) => (None, Some(unusable.for_owner().to_owned())),
        None => (None, None),
    };

    let own_template = (!bot.template.is_empty()).then_some(bot.template.as_str());
    let inherited_template = super::desk::configured_template("", templates, &catalog)
        .map(|t| t.name.as_str());
    let resolved_template = super::desk::bot_template(bot, templates, &catalog);
    let effective_template = resolved_template
        .map(|t| t.name.as_str())
        .or(own_template)
        .or(inherited_template);

    let own_model = (!bot.model.is_empty()).then_some(bot.model.as_str());
    let inherited_model: Option<String> = resolved_template.and_then(|t| {
        super::desk::fleet_default(t, &catalog, &ws_settings.default_models).or_else(|| {
            catalog
                .models(t)
                .and_then(|(_, offered)| offered.first().map(|m| m.id.clone()))
        })
    }).or_else(|| {
        effective_template.and_then(|t| catalog.default_model(t).map(str::to_owned))
    });
    let effective_model: Option<String> = resolved_template
        .and_then(|t| super::desk::bot_model(bot, t, &catalog, &ws_settings.default_models))
        .or_else(|| own_model.map(str::to_owned))
        .or_else(|| inherited_model.clone());

    let inherited_effort = effective_template.and_then(|t| {
        effective_model
            .as_deref()
            .and_then(|m| catalog.default_effort(t, m))
    });
    let effective_effort = agent
        .reasoning_effort
        .as_ref()
        .map(|e| e.as_str())
        .or(inherited_effort);

    let server_helper_tiers: Value = helper_policy
        .as_ref()
        .map(|hp| {
            let mut map = serde_json::Map::new();
            for (diff, tier) in hp.tiers() {
                map.insert(
                    diff.name().to_owned(),
                    json!({
                        "template": tier.template,
                        "model": tier.model,
                        "reasoning_effort": hp.effort(diff, tier),
                    }),
                );
            }
            Value::Object(map)
        })
        .unwrap_or(Value::Null);
    let effective_helper_choice = if let Some(choice) = &agent.choice {
        json!(choice)
    } else if !server_helper_tiers.is_null() {
        server_helper_tiers.clone()
    } else {
        json!({ "template": effective_template, "model": effective_model })
    };

    let server_review_tier: Value = helper_policy
        .as_ref()
        .and_then(|hp| hp.review.as_ref())
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    let effective_review_choice = if let Some(review) = &agent.review_choice {
        json!(review)
    } else {
        server_review_tier.clone()
    };

    let inherited_helper_effort: Value = if let Some(choice) = &agent.choice {
        json!(catalog.default_effort(&choice.template, &choice.model))
    } else if let Some(hp) = &helper_policy {
        let mut map = serde_json::Map::new();
        for (diff, tier) in hp.tiers() {
            let eff = hp
                .effort(diff, tier)
                .map(|e| e.as_str())
                .or_else(|| catalog.default_effort(&tier.template, &tier.model));
            map.insert(diff.name().to_owned(), json!(eff));
        }
        Value::Object(map)
    } else {
        json!(inherited_effort)
    };
    let effective_helper_effort = if let Some(own) = &agent.helper_reasoning_effort {
        json!(own)
    } else {
        inherited_helper_effort.clone()
    };

    let inherited_autonomy = if agent.auto_mode {
        bot_agent_settings::Autonomy::Balanced
    } else {
        bot_agent_settings::Autonomy::Careful
    };
    let inherited_context_rotation = ws_settings.auto_rotate_context_tokens as i64;
    let effective_context_rotation = agent
        .context_rotation_tokens
        .unwrap_or(inherited_context_rotation);
    let effective_command_reviewer = if let Some(bot_id) = &agent.reviewer_bot_id {
        json!({ "kind": "bot", "reviewer_bot_id": bot_id })
    } else {
        json!({ "kind": "model", "command_reviewer": agent.command_reviewer })
    };

    let pair = |own: Value, inherited: Value, effective: Value| {
        json!({
            "own": own,
            "inherited": inherited,
            "effective": effective,
        })
    };

    Ok(json!({
        "bot": {
            "id": bot.id,
            "name": bot.name,
            "agent_name": bot.agent_name,
            "main": bot.main,
            "template": bot.template,
            "model": bot.model,
            "instructions": bot.instructions,
            "projects": bot.projects,
            "sleeping": bot.sleeping,
            "takes_messages": bot.takes_messages,
            "may_message": bot.may_message,
            "takes_initiative": bot.takes_initiative,
            "notifications": bot.notifications,
            "fallback": bot.fallback,
            "revision": bot.revision,
            "updated_ms": bot.updated_ms,
        },
        "agent_settings": {
            "autonomy": agent.autonomy,
            "effective_autonomy": agent.effective_autonomy(),
            "auto_mode": agent.auto_mode,
            "auto_changed_ms": agent.auto_changed_ms,
            "review_every_tool": agent.review_every_tool,
            "document_read_only": agent.document_read_only,
            "context_rotation_tokens": agent.context_rotation_tokens,
            "reasoning_effort": agent.reasoning_effort,
            "helper_reasoning_effort": agent.helper_reasoning_effort,
            "helper_template": agent.choice.as_ref().map(|t| &t.template),
            "helper_model": agent.choice.as_ref().map(|t| &t.model),
            "helper_review_template": agent.review_choice.as_ref().map(|t| &t.template),
            "helper_review_model": agent.review_choice.as_ref().map(|t| &t.model),
            "helper_models": {
                "choice": agent.choice,
                "review_choice": agent.review_choice,
            },
            "command_reviewer": agent.command_reviewer,
            "reviewer_bot_id": agent.reviewer_bot_id,
            "session_cap_cents": agent.session_cap_cents,
            "reviewed_role": agent.reviewed_role,
        },
        "effective_policy": policy,
        "helper_policy": helper_policy,
        "helper_policy_problem": helper_policy_problem,
        "helper_kinds": helper_kinds(db, templates, &catalog, agent.review_every_tool, agent.choice.is_some()),
        "resolved": {
            "name": pair(json!(bot.name), Value::Null, json!(bot.name)),
            "template": pair(json!(own_template), json!(inherited_template), json!(effective_template)),
            "model": pair(json!(own_model), json!(inherited_model), json!(effective_model)),
            "instructions": pair(json!(bot.instructions), json!(""), json!(bot.instructions)),
            "projects": pair(json!(bot.projects), json!([]), json!(bot.projects)),
            "sleeping": pair(json!(bot.sleeping), json!(false), json!(bot.sleeping)),
            "takes_messages": pair(json!(bot.takes_messages), json!(true), json!(bot.takes_messages)),
            "may_message": pair(json!(bot.may_message), json!(true), json!(bot.may_message)),
            "takes_initiative": pair(json!(bot.takes_initiative), json!(true), json!(bot.takes_initiative)),
            "notifications": pair(json!(bot.notifications), json!(true), json!(bot.notifications)),
            "fallback": pair(json!(bot.fallback), json!(true), json!(bot.fallback)),
            "autonomy": pair(json!(agent.autonomy), json!(inherited_autonomy), json!(agent.effective_autonomy())),
            "auto_mode": pair(json!(agent.auto_mode), json!(true), json!(agent.auto_mode)),
            "review_every_tool": pair(json!(agent.review_every_tool), json!(false), json!(agent.review_every_tool)),
            "document_read_only": pair(json!(agent.document_read_only), json!(false), json!(agent.document_read_only)),
            "context_rotation_tokens": pair(
                json!(agent.context_rotation_tokens),
                json!(inherited_context_rotation),
                json!(effective_context_rotation),
            ),
            "reasoning_effort": pair(json!(agent.reasoning_effort), json!(inherited_effort), json!(effective_effort)),
            "helper_choice": pair(json!(agent.choice), server_helper_tiers, effective_helper_choice),
            "helper_review_choice": pair(json!(agent.review_choice), server_review_tier, effective_review_choice),
            "helper_reasoning_effort": pair(
                json!(agent.helper_reasoning_effort),
                inherited_helper_effort,
                effective_helper_effort,
            ),
            "command_reviewer": pair(
                json!(agent.command_reviewer),
                json!("off"),
                effective_command_reviewer.clone(),
            ),
            "reviewer_bot_id": pair(
                json!(agent.reviewer_bot_id),
                Value::Null,
                effective_command_reviewer,
            ),
            "session_cap_cents": pair(
                json!(agent.session_cap_cents),
                Value::Null,
                json!(agent.session_cap_cents),
            ),
        },
    }))
}

/// Lists valid templates, models, supported effort levels, and eligible reviewer bots.
pub(crate) fn settings_models(
    ctx: &Ctx<'_>,
    template_filter: Option<&str>,
    templates: &[crate::core::Template],
) -> rusqlite::Result<Result<String, String>> {
    let journal_path = ctx.db.path().filter(|p| !p.is_empty()).map(std::path::Path::new);
    let catalog = journal_path.map(Catalog::load).unwrap_or_default();
    let defaults = super::Settings::load(ctx.db)?.default_models;
    let usable_names = catalog.valid_template_names(templates);
    let filter = template_filter.map(str::trim).filter(|s| !s.is_empty());

    let mut template_views = Vec::new();
    for name in &usable_names {
        if let Some(wanted) = filter
            && !name.eq_ignore_ascii_case(wanted)
            && name.strip_prefix("swarmhub-").is_none_or(|short| !short.eq_ignore_ascii_case(wanted))
        {
            continue;
        }
        let Some(tmpl) = templates.iter().find(|t| t.name == *name) else {
            continue;
        };
        let runtime = catalog.runtime(tmpl);
        let models = catalog.detailed_models(journal_path, tmpl);
        let default_model = super::desk::fleet_default(tmpl, &catalog, &defaults).or_else(|| {
            catalog
                .models(tmpl)
                .and_then(|(_, offered)| offered.first().map(|m| m.id.clone()))
        });
        template_views.push(json!({
            "name": tmpl.name,
            "description": tmpl.description,
            "runtime": runtime,
            "beta": catalog.beta(tmpl),
            "default_model": default_model,
            "accepts_custom_model_id": catalog.model_target(tmpl).is_some(),
            "models": models,
        }));
    }
    if let Some(wanted) = filter && template_views.is_empty() {
        let valid = if usable_names.is_empty() {
            "No usable templates are available on this server.".to_owned()
        } else {
            format!("Valid templates: {}.", usable_names.join(", "))
        };
        return Ok(Err(format!("Unknown or unavailable template {wanted:?}. {valid}")));
    }

    let reviewer_bots: Vec<Candidate> = super::all(ctx.db)?
        .iter()
        .filter_map(|b| Candidate::resolve(b, templates, &catalog, &defaults))
        .collect();
    let helper_policy = journal_path.and_then(|p| HelperPolicy::load(p).ok());
    let body = json!({
        "templates": template_views,
        "command_reviewers": ["off", "haiku", "sonnet", "opus"],
        "reviewer_bots": reviewer_bots,
        "autonomy_levels": ["careful", "balanced", "full", "inherit"],
        "server_helper_policy": helper_policy,
        "server_helper_kinds": helper_kinds(ctx.db, templates, &catalog, false, false),
    });
    Ok(Ok(serde_json::to_string_pretty(&body)
        .expect("settings models view serializes")))
}

/// Shows a bot's row settings, agent settings, resolved (own/inherited/effective) values, and effective policy.
pub(crate) fn settings_show(
    ctx: &Ctx<'_>,
    actor: Option<&Bot>,
    bot: Option<&str>,
    templates: &[crate::core::Template],
) -> rusqlite::Result<Result<String, String>> {
    let target = match bot {
        Some(name) => match resolve_bot(ctx.db, name)? {
            Ok(b) => b,
            Err(err) => return Ok(Err(err)),
        },
        None => match actor {
            Some(caller) => caller.clone(),
            None => return Ok(Err("Specify a bot name or id.".into())),
        },
    };
    if actor.is_some_and(|caller| !caller.main && caller.id != target.id) {
        return Ok(Err(SETTINGS_READ_MAIN_ONLY.into()));
    }
    let view = render_settings_view(ctx.db, &target, templates)?;
    Ok(Ok(serde_json::to_string_pretty(&view)
        .expect("settings view serializes")))
}

/// Patches a bot's row settings (`bots`) and/or agent settings (`bot_agent_settings`).
/// Self-service edits are restricted to reasoning effort.
pub(crate) fn settings_set(
    ctx: &Ctx<'_>,
    actor: Option<&Bot>,
    bot: &str,
    mut edit: BotSettingsEdit,
    templates: &[crate::core::Template],
) -> rusqlite::Result<Result<String, String>> {
    if edit.is_empty() {
        return Ok(Err("Provide at least one setting to update.".into()));
    }
    let target = match resolve_bot(ctx.db, bot)? {
        Ok(b) => b,
        Err(err) => return Ok(Err(err)),
    };
    if let Some(caller) = actor
        && !caller.main
        && (caller.id != target.id || !edit.only_effort())
    {
        return Ok(Err(SETTINGS_MAIN_ONLY.into()));
    }

    let journal_path = ctx.db.path().filter(|p| !p.is_empty()).map(std::path::Path::new);
    let catalog = journal_path.map(Catalog::load).unwrap_or_default();

    // Validate requested template and model against Core's live templates when available,
    // naming the valid choices on error.
    if let Some(raw_template) = edit.template.as_deref().map(str::trim)
        && !raw_template.is_empty()
    {
        if crate::runtimes::retired_name(raw_template) {
            let valid = catalog.valid_template_names(templates);
            let suffix = if valid.is_empty() {
                String::new()
            } else {
                format!(" Valid templates: {}.", valid.join(", "))
            };
            return Ok(Err(format!("{}{suffix}", crate::runtimes::GEMINI_RETIRED)));
        }
        if !templates.is_empty()
            && super::desk::configured_template(raw_template, templates, &catalog).is_none()
        {
            let valid = catalog.valid_template_names(templates);
            let choices = if valid.is_empty() {
                "No usable templates are available on this server.".to_owned()
            } else {
                format!("Valid templates: {}.", valid.join(", "))
            };
            return Ok(Err(format!(
                "Unknown or unavailable template {raw_template:?}. {choices}"
            )));
        }
    }
    // A model ID belongs to its template. Save the same default we validate on a switch.
    if edit.model.is_none() && edit.template.as_deref().is_some_and(|t| t.trim() != target.template) {
        edit.model = Some(String::new());
    }
    if let Some(raw_model) = edit.model.as_deref().map(str::trim)
        && !raw_model.is_empty()
        && raw_model != "@provider-default"
        && !templates.is_empty()
    {
        let eff_template_name = edit
            .template
            .as_deref()
            .map(str::trim)
            .unwrap_or(target.template.as_str());
        if let Some(tmpl) = super::desk::configured_template(eff_template_name, templates, &catalog) {
            match catalog.model_target(tmpl) {
                None => {
                    return Ok(Err(format!(
                        "Template {:?} does not accept a model override.",
                        tmpl.name
                    )));
                }
                Some(model_target) if !model_target.accepts(raw_model) => {
                    let known = catalog.known_model_ids(journal_path, tmpl);
                    let choices = if known.is_empty() {
                        String::new()
                    } else {
                        format!(" Valid models for {}: {}.", tmpl.name, known.join(", "))
                    };
                    return Ok(Err(format!(
                        "Model {raw_model:?} is not valid for template {:?}.{choices}",
                        tmpl.name
                    )));
                }
                Some(_) => {}
            }
        }
    }

    // Validate agent settings BEFORE any DB mutation so validation failures leave zero writes.
    let agent_patch = edit.agent_patch();
    let validated_agent = match bot_agent_settings::validate_settings_patch_with_context(
        ctx.db,
        &target.id,
        &agent_patch,
        actor.is_some(),
        templates,
        journal_path,
    )? {
        Ok(v) => v,
        Err(err) => return Ok(Err(err.message)),
    };
    if edit.effort != EffortPatch::default()
        && let Err(reason) = edit.effort.validate_with_helper(
            ctx.db,
            &target.id,
            edit.template.as_deref(),
            edit.model.as_deref(),
            validated_agent.choice_override(),
            templates,
        )?
    {
        return Ok(Err(reason));
    }
    let updated_bot = if edit.has_bot_row_changes() {
        let wanted = Registration {
            id: target.id.clone(),
            name: edit.name.clone(),
            template: edit.template.clone(),
            model: edit.model.clone(),
            instructions: edit.instructions.clone(),
            projects: edit.projects.clone(),
            sleeping: edit.sleeping,
            takes_messages: edit.takes_messages,
            may_message: edit.may_message,
            takes_initiative: edit.takes_initiative,
            notifications: edit.notifications,
            fallback: edit.fallback,
            ..Registration::default()
        };
        match super::routes::save_as(ctx, &wanted, actor)? {
            Ok(saved) => saved,
            Err(refused) => return Ok(Err(refused.to_string())),
        }
    } else {
        target
    };
    bot_agent_settings::apply_validated_settings_patch(ctx, &updated_bot, &validated_agent)?;
    if edit.effort != EffortPatch::default() {
        edit.effort.save(ctx.db, &updated_bot.id)?;
    }
    let summary = serde_json::to_string(&edit).unwrap_or_else(|_| "{}".into());
    let audit = format!(
        "{} updated settings for {}: {}",
        actor_label(actor),
        notes::line(&updated_bot.name),
        summary
    );
    record_audit(ctx, &updated_bot.id, "bot_settings", &audit)?;
    let view = render_settings_view(ctx.db, &updated_bot, templates)?;
    Ok(Ok(serde_json::to_string_pretty(&view)
        .expect("settings view serializes")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{testing, write};

    fn seed_integrations(history: &crate::history::History) {
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO gmail_accounts(id,email,label,scopes,enabled,vault_token_key,created_ms,updated_ms)
             VALUES('gm1','work@example.com','Work','readonly',1,'k1',100,100),
                   ('gm2','personal@example.com','Personal','modify',1,'k2',200,200)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO gdrive_accounts(id,email,label,scopes,enabled,vault_token_key,created_ms,updated_ms)
             VALUES('gd1','drive@example.com','Main Drive','drive',1,'kd1',100,100)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO gcal_accounts(id,email,label,scopes,default_calendar_id,timezone,enabled,vault_token_key,created_ms,updated_ms)
             VALUES('gc1','cal@example.com','Main Cal','calendar','primary','UTC',1,'kc1',100,100)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO whatsapp_accounts(id,label,phone_number,jid,status,enabled,ingest_groups,self_chat_drafts,created_ms,updated_ms)
             VALUES('wa1','Personal','+48123456789','48123456789@s.whatsapp.net','connected',1,1,1,100,100)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO telegram_accounts(id,mode,label,username,status,enabled,ingest_groups,created_ms,updated_ms)
             VALUES('tg1','bot_api','Ops Bot','swarm_ops_bot','connected',1,1,100,100)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO line_accounts(id,mode,label,basic_id,display_name,status,enabled,ingest_groups,created_ms,updated_ms)
             VALUES('ln1','messaging_api','Support OA','@swarm_line','Support OA','connected',1,1,100,100)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO wechat_accounts(id,mode,label,corp_id,agent_id,account_handle,display_name,status,enabled,ingest_groups,created_ms,updated_ms)
             VALUES('wc1','wecom','WeCom Ops','ww_corp_1',1000002,'@swarm_wechat','WeCom Ops','connected',1,1,100,100)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn main_bot_manages_all_integration_grants_by_email_id_and_all_and_revokes() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop", "Infra"]);
        seed_integrations(&history);
        let jarvis = testing::bot(&history, "Jarvis");

        // Multi-account Gmail without --account is refused safely.
        let err = write(&history, |ctx| {
            rights_set(ctx, Some(&jarvis), "gmail", "shop", "read", None, None)
        })
        .unwrap()
        .unwrap_err();
        assert!(err.contains("Multiple Gmail accounts"), "{err}");

        // Grant Gmail by case-insensitive email (resolves canonical bot name "Shop").
        let res = write(&history, |ctx| {
            rights_set(
                ctx,
                Some(&jarvis),
                "gmail",
                "shop",
                "read_draft",
                Some("WORK@EXAMPLE.COM"),
                None,
            )
        })
        .unwrap()
        .unwrap();
        let parsed: Value = serde_json::from_str(&res).unwrap();
        assert_eq!(parsed["bot"]["name"], "Shop");
        assert_eq!(parsed["updated"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["updated"][0]["account_id"], "gm1");
        assert_eq!(parsed["updated"][0]["access"], "read_draft");

        // Grant Gmail across all accounts via --account all.
        let res_all = write(&history, |ctx| {
            rights_set(ctx, Some(&jarvis), "gmail", "Shop", "read", Some("all"), None)
        })
        .unwrap()
        .unwrap();
        let parsed_all: Value = serde_json::from_str(&res_all).unwrap();
        assert_eq!(parsed_all["updated"].as_array().unwrap().len(), 2);

        // Revoke Gmail on gm2 by exact ID -> row deleted cleanly.
        write(&history, |ctx| {
            rights_set(ctx, Some(&jarvis), "gmail", "Shop", "none", Some("gm2"), None)
        })
        .unwrap()
        .unwrap();
        let gm2_count: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM gmail_bot_grants WHERE account_id='gm2' AND lower(bot_name)='shop'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gm2_count, 0);

        // Single-account Drive, Calendar, WhatsApp work with omitted account!
        write(&history, |ctx| {
            rights_set(ctx, Some(&jarvis), "gdrive", "Shop", "read_write", None, None)
        })
        .unwrap()
        .unwrap();
        write(&history, |ctx| {
            rights_set(ctx, Some(&jarvis), "gcal", "Shop", "read_write", None, None)
        })
        .unwrap()
        .unwrap();
        write(&history, |ctx| {
            rights_set(
                ctx,
                Some(&jarvis),
                "whatsapp",
                "Shop",
                "read_draft",
                None,
                Some(true),
            )
        })
        .unwrap()
        .unwrap();
        write(&history, |ctx| {
            rights_set(
                ctx,
                Some(&jarvis),
                "telegram",
                "Shop",
                "read_draft",
                None,
                Some(true),
            )
        })
        .unwrap()
        .unwrap();
        write(&history, |ctx| {
            rights_set(
                ctx,
                Some(&jarvis),
                "line",
                "Shop",
                "read_draft",
                None,
                Some(true),
            )
        })
        .unwrap()
        .unwrap();

        // Inspect filtered to Shop.
        let shown = write(&history, |ctx| rights_show(ctx, Some(&jarvis), Some("shop")))
            .unwrap()
            .unwrap();
        let view: Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(view["gmail"][0]["grants"][0]["bot_name"], "Shop");
        assert_eq!(view["gmail"][0]["grants"][0]["access"], "read");
        assert_eq!(view["gmail"][1]["grants"].as_array().unwrap().len(), 0);
        assert_eq!(view["gdrive"][0]["grants"][0]["access"], "read_write");
        assert_eq!(view["gcal"][0]["grants"][0]["access"], "read_write");
        assert_eq!(view["whatsapp"][0]["grants"][0]["access"], "read_draft");
        assert_eq!(view["whatsapp"][0]["grants"][0]["allow_groups"], true);
        assert_eq!(view["telegram"][0]["grants"][0]["access"], "read_draft");
        assert_eq!(view["telegram"][0]["grants"][0]["allow_groups"], true);

        // Revoke Drive, Calendar, WhatsApp, Telegram -> rows deleted cleanly.
        for provider in ["gdrive", "gcal", "whatsapp", "telegram", "line"] {
            write(&history, |ctx| {
                rights_set(ctx, Some(&jarvis), provider, "Shop", "none", None, None)
            })
            .unwrap()
            .unwrap();
        }
        let shown_after = write(&history, |ctx| rights_show(ctx, Some(&jarvis), Some("Shop")))
            .unwrap()
            .unwrap();
        let after: Value = serde_json::from_str(&shown_after).unwrap();
        assert!(after["gdrive"][0]["grants"].as_array().unwrap().is_empty());
        assert!(after["gcal"][0]["grants"].as_array().unwrap().is_empty());
        assert!(after["whatsapp"][0]["grants"].as_array().unwrap().is_empty());
        assert!(after["telegram"][0]["grants"].as_array().unwrap().is_empty());
        assert!(after["line"][0]["grants"].as_array().unwrap().is_empty());

        // Non-notifying audit rows recorded in bot_history.
        let audits: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM bot_history WHERE bot=?1 AND code='integration_rights' AND unread=0 AND notify=0",
                [testing::id_of("Shop")],
                |r| r.get(0),
            )
            .unwrap();
        assert!(audits >= 6, "expected audit entries, got {audits}");
    }

    #[test]
    fn non_main_bot_cannot_mutate_rights_or_settings_or_peek_at_others() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop", "Infra"]);
        seed_integrations(&history);
        let shop = testing::bot(&history, "Shop");
        let before_infra = testing::bot(&history, "Infra");

        // Mutations strictly rejected with zero DB mutation.
        let err = write(&history, |ctx| {
            rights_set(ctx, Some(&shop), "gdrive", "Shop", "read", None, None)
        })
        .unwrap()
        .unwrap_err();
        assert_eq!(err, RIGHTS_MAIN_ONLY);

        let err = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&shop),
                "Infra",
                BotSettingsEdit {
                    sleeping: Some(true),
                    ..Default::default()
                },
                &[],
            )
        })
        .unwrap()
        .unwrap_err();
        assert_eq!(err, SETTINGS_MAIN_ONLY);

        // Non-main cannot inspect another bot's rights or settings, but CAN inspect its own.
        assert_eq!(
            write(&history, |ctx| rights_show(ctx, Some(&shop), Some("Infra")))
                .unwrap()
                .unwrap_err(),
            RIGHTS_READ_MAIN_ONLY
        );
        assert!(
            write(&history, |ctx| settings_show(ctx, Some(&shop), Some("Infra"), &[]))
                .unwrap()
                .unwrap_err()
                == SETTINGS_READ_MAIN_ONLY
        );
        assert!(
            write(&history, |ctx| rights_show(ctx, Some(&shop), None))
                .unwrap()
                .is_ok()
        );
        assert!(
            write(&history, |ctx| settings_show(ctx, Some(&shop), Some("Shop"), &[]))
                .unwrap()
                .is_ok()
        );

        // Confirm zero DB mutation occurred.
        let grants: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM gdrive_bot_grants", [], |r| r.get(0))
            .unwrap();
        assert_eq!(grants, 0);
        let after_infra = testing::bot(&history, "Infra");
        assert_eq!(after_infra.sleeping, before_infra.sleeping);
        assert_eq!(after_infra.revision, before_infra.revision);
    }

    #[test]
    fn codex_effort_validates_the_new_template_and_saves_the_same_model() {
        let (_scratch, history) = testing::journal(&["Shop"]);
        std::fs::write(history.file().with_file_name("runtime-catalog.json"), r#"{
            "codex":{"harness":"Codex","models":[
                {"id":"a","label":"A","provider":"OpenAI","supported_efforts":["low"]},
                {"id":"b","label":"B","provider":"OpenAI","supported_efforts":["high"]}]}
        }"#).unwrap();
        let templates = [crate::core::Template {
            name: "codex".into(), description: "Codex".into(), error: None,
            command: "/usr/bin/swarmhub-herdr run-codex".into(),
        }];
        let apply = |body: Value| {
            let edit = serde_json::from_value(body).unwrap();
            write(&history, |ctx| settings_set(ctx, None, "Shop", edit, &templates)).unwrap()
        };
        let efforts = || bot_agent_settings::workspace_efforts(&history.db().unwrap()).unwrap();
        history.db().unwrap().execute_batch("UPDATE bots SET template='claude', model='sonnet'").unwrap();
        let before = testing::bot(&history, "Shop");
        assert!(apply(json!({"template":"codex","reasoning_effort":"high"})).is_err());
        assert_eq!(testing::bot(&history, "Shop").revision, before.revision);
        assert!(efforts().is_empty());

        apply(json!({"template":"codex","reasoning_effort":"low"})).unwrap();
        let switched = testing::bot(&history, "Shop");
        assert_eq!(switched.template, "codex");
        assert_eq!(switched.model, "");
        assert_eq!(efforts()[&switched.id].as_str(), "low");

        apply(json!({"model":"b","reasoning_effort":"high"})).unwrap();
        assert!(apply(json!({"template":"codex","reasoning_effort":"low"})).is_err());
        assert_eq!(testing::bot(&history, "Shop").model, "b");
        apply(json!({"reasoning_effort":null})).unwrap();
        assert!(efforts().is_empty());

        history.db().unwrap().execute_batch(r#"
            UPDATE bots SET template='claude', model='sonnet';
            INSERT OR REPLACE INTO bot_state(key,value) VALUES ('settings','{"default_models":{"codex":"b"}}');
        "#).unwrap();
        assert!(apply(json!({"template":"codex","reasoning_effort":"low"})).is_err());
        apply(json!({"template":"codex","model":"a","reasoning_effort":"low"})).unwrap();
        assert_eq!(testing::bot(&history, "Shop").model, "a");
    }

    #[test]
    fn main_bot_reads_and_patches_settings_without_clobbering_and_bumps_revision() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let jarvis = testing::bot(&history, "Jarvis");
        let shop_before = testing::bot(&history, "Shop");

        // Pre-seed helper_template/helper_model and command_reviewer to prove untouched columns stay intact.
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO bot_agent_settings(bot,helper_template,helper_model,command_reviewer,auto_mode)
                 VALUES(?1,'codex','gpt-custom-helper','sonnet',1)",
                [&shop_before.id],
            )
            .unwrap();

        let res = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                "shop",
                BotSettingsEdit {
                    model: Some("custom-runtime-model-v9".into()),
                    autonomy: Some("full".into()),
                    context_rotation_tokens: Some(ContextRotationValue::Tokens(64_000)),
                    sleeping: Some(true),
                    fallback: Some(false),
                    ..Default::default()
                },
                &[],
            )
        })
        .unwrap()
        .unwrap();
        let view: Value = serde_json::from_str(&res).unwrap();
        assert_eq!(view["bot"]["model"], "custom-runtime-model-v9");
        assert_eq!(view["bot"]["sleeping"], true);
        assert_eq!(view["bot"]["fallback"], false);
        assert_eq!(view["bot"]["takes_messages"], shop_before.takes_messages);
        assert_eq!(view["bot"]["may_message"], shop_before.may_message);
        assert_eq!(view["bot"]["takes_initiative"], shop_before.takes_initiative);
        assert_eq!(view["bot"]["notifications"], shop_before.notifications);
        assert_eq!(view["bot"]["template"], shop_before.template);
        assert!(view["bot"]["revision"].as_i64().unwrap() > shop_before.revision);

        assert_eq!(view["agent_settings"]["autonomy"], "full");
        assert_eq!(view["agent_settings"]["effective_autonomy"], "full");
        assert_eq!(view["agent_settings"]["context_rotation_tokens"], 64_000);
        assert_eq!(view["agent_settings"]["auto_mode"], true);
        assert_eq!(view["agent_settings"]["helper_template"], "codex");
        assert_eq!(view["agent_settings"]["helper_model"], "gpt-custom-helper");
        assert_eq!(view["agent_settings"]["command_reviewer"], "sonnet");
        assert_eq!(view["effective_policy"]["autonomy"], "full");

        // Audit row recorded.
        let audit_count: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM bot_history WHERE bot=?1 AND code='bot_settings' AND unread=0 AND notify=0",
                [&shop_before.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(audit_count, 1);
    }

    #[test]
    fn validation_errors_perform_zero_db_mutation() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        seed_integrations(&history);
        let jarvis = testing::bot(&history, "Jarvis");
        let shop_before = testing::bot(&history, "Shop");

        // Unknown bot, unknown account, invalid access tier.
        assert!(
            write(&history, |ctx| {
                rights_set(ctx, Some(&jarvis), "gdrive", "Nobody", "read", None, None)
            })
            .unwrap()
            .is_err()
        );
        assert!(
            write(&history, |ctx| {
                rights_set(
                    ctx,
                    Some(&jarvis),
                    "gmail",
                    "Shop",
                    "read",
                    Some("missing@example.com"),
                    None,
                )
            })
            .unwrap()
            .is_err()
        );
        assert!(
            write(&history, |ctx| {
                rights_set(ctx, Some(&jarvis), "gdrive", "Shop", "superadmin", None, None)
            })
            .unwrap()
            .is_err()
        );

        // Invalid autonomy paired with a bots field must leave bots untouched too!
        let err = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                "Shop",
                BotSettingsEdit {
                    sleeping: Some(true),
                    autonomy: Some("reckless".into()),
                    ..Default::default()
                },
                &[],
            )
        })
        .unwrap()
        .unwrap_err();
        assert!(err.contains("careful, balanced, full"), "{err}");

        // Out-of-bounds context rotation tokens (both below min and above max).
        for bad in [500_i64, 9_999, 300_001] {
            let err = write(&history, |ctx| {
                settings_set(
                    ctx,
                    Some(&jarvis),
                    "Shop",
                    BotSettingsEdit {
                        context_rotation_tokens: Some(ContextRotationValue::Tokens(bad)),
                        ..Default::default()
                    },
                    &[],
                )
            })
            .unwrap()
            .unwrap_err();
            assert!(err.contains("10,000") && err.contains("300,000"), "bad={bad}: {err}");
        }

        // Conflicting auto_mode=true + review_every_tool=true.
        let err = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                "Shop",
                BotSettingsEdit {
                    auto_mode: Some(true),
                    review_every_tool: Some(true),
                    ..Default::default()
                },
                &[],
            )
        })
        .unwrap()
        .unwrap_err();
        assert!(err.contains("Turn off review"), "{err}");

        // Verify zero mutations happened.
        let shop_after = testing::bot(&history, "Shop");
        assert_eq!(shop_after.sleeping, shop_before.sleeping);
        assert_eq!(shop_after.revision, shop_before.revision);
        let agent = bot_agent_settings::for_bot(&history.db().unwrap(), &shop_before.id).unwrap();
        assert_eq!(agent.autonomy, None);
        assert_eq!(agent.context_rotation_tokens, None);
    }

    #[test]
    fn non_main_bot_rights_show_hides_ungranted_accounts() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop", "Infra"]);
        seed_integrations(&history);
        let jarvis = testing::bot(&history, "Jarvis");
        let shop = testing::bot(&history, "Shop");

        // Grant Shop access to gm1 only, and Infra access to gm2 and gdrive.
        write(&history, |ctx| {
            rights_set(
                ctx,
                Some(&jarvis),
                "gmail",
                "Shop",
                "read",
                Some("gm1"),
                None,
            )
        })
        .unwrap()
        .unwrap();
        write(&history, |ctx| {
            rights_set(
                ctx,
                Some(&jarvis),
                "gmail",
                "Infra",
                "read",
                Some("gm2"),
                None,
            )
        })
        .unwrap()
        .unwrap();
        write(&history, |ctx| {
            rights_set(ctx, Some(&jarvis), "gdrive", "Infra", "read", None, None)
        })
        .unwrap()
        .unwrap();

        let shown = write(&history, |ctx| rights_show(ctx, Some(&shop), None))
            .unwrap()
            .unwrap();
        let view: Value = serde_json::from_str(&shown).unwrap();
        let gmail = view["gmail"].as_array().unwrap();
        assert_eq!(gmail.len(), 1);
        assert_eq!(gmail[0]["id"], "gm1");
        assert_eq!(gmail[0]["email"], "work@example.com");
        assert!(view["gdrive"].as_array().unwrap().is_empty());
        assert!(view["gcal"].as_array().unwrap().is_empty());
        assert!(view["whatsapp"].as_array().unwrap().is_empty());
        assert!(view["telegram"].as_array().unwrap().is_empty());
        assert!(view["line"].as_array().unwrap().is_empty());
        assert!(view["wechat"].as_array().unwrap().is_empty());
    }

    #[test]
    fn telegram_multi_account_rights_require_disambiguation_and_filter_non_main() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        seed_integrations(&history);
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO telegram_accounts(id,mode,label,username,status,enabled,ingest_groups,created_ms,updated_ms)
                 VALUES('tg2','bot_api','Alerts Bot','swarm_alerts_bot','connected',1,0,200,200)",
                [],
            )
            .unwrap();
        let jarvis = testing::bot(&history, "Jarvis");
        let shop = testing::bot(&history, "Shop");

        let err = write(&history, |ctx| {
            rights_set(ctx, Some(&jarvis), "telegram", "Shop", "read_only", None, None)
        })
        .unwrap()
        .unwrap_err();
        assert!(err.contains("Multiple Telegram accounts"), "{err}");

        let ok = write(&history, |ctx| {
            rights_set(
                ctx,
                Some(&jarvis),
                "telegram",
                "Shop",
                "read_send",
                Some("@SWARM_ALERTS_BOT"),
                Some(false),
            )
        })
        .unwrap()
        .unwrap();
        let parsed: Value = serde_json::from_str(&ok).unwrap();
        assert_eq!(parsed["updated"][0]["account_id"], "tg2");
        assert_eq!(parsed["updated"][0]["access"], "read_send");

        // Non-main bot sees only the granted tg2 account, never ungranted tg1.
        let shown = write(&history, |ctx| rights_show(ctx, Some(&shop), None))
            .unwrap()
            .unwrap();
        let view: Value = serde_json::from_str(&shown).unwrap();
        let tg = view["telegram"].as_array().unwrap();
        assert_eq!(tg.len(), 1);
        assert_eq!(tg[0]["id"], "tg2");
    }

    #[test]
    fn wechat_multi_account_rights_require_disambiguation_and_filter_non_main() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        seed_integrations(&history);
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO wechat_accounts(id,mode,label,corp_id,agent_id,account_handle,display_name,status,enabled,ingest_groups,created_ms,updated_ms)
                 VALUES('wx2','wecom','WeCom Alerts','ww9999888877776666',1000009,'@wecom_alerts','WeCom Alerts','connected',1,0,200,200)",
                [],
            )
            .unwrap();
        let jarvis = testing::bot(&history, "Jarvis");
        let shop = testing::bot(&history, "Shop");

        let err = write(&history, |ctx| {
            rights_set(ctx, Some(&jarvis), "wechat", "Shop", "read", None, None)
        })
        .unwrap()
        .unwrap_err();
        assert!(err.contains("Multiple WeChat accounts"), "{err}");

        let ok = write(&history, |ctx| {
            rights_set(
                ctx,
                Some(&jarvis),
                "wechat",
                "Shop",
                "read_send",
                Some("ww9999888877776666"),
                Some(false),
            )
        })
        .unwrap()
        .unwrap();
        let parsed: Value = serde_json::from_str(&ok).unwrap();
        assert_eq!(parsed["updated"][0]["account_id"], "wx2");
        assert_eq!(parsed["updated"][0]["access"], "read_send");

        let shown = write(&history, |ctx| rights_show(ctx, Some(&shop), None))
            .unwrap()
            .unwrap();
        let view: Value = serde_json::from_str(&shown).unwrap();
        let wx = view["wechat"].as_array().unwrap();
        assert_eq!(wx.len(), 1);
        assert_eq!(wx[0]["id"], "wx2");
    }

    #[test]
    fn whatsapp_rights_set_supports_read_send_and_send_only() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        seed_integrations(&history);
        let jarvis = testing::bot(&history, "Jarvis");
        let shop = testing::bot(&history, "Shop");

        for tier in ["read_send", "send_only"] {
            let ok = write(&history, |ctx| {
                rights_set(ctx, Some(&jarvis), "whatsapp", "Shop", tier, None, Some(true))
            })
            .unwrap()
            .unwrap();
            let parsed: Value = serde_json::from_str(&ok).unwrap();
            assert_eq!(parsed["updated"][0]["account_id"], "wa1");
            assert_eq!(parsed["updated"][0]["access"], tier);
            assert_eq!(parsed["updated"][0]["allow_groups"], true);

            let shown = write(&history, |ctx| rights_show(ctx, Some(&shop), None))
                .unwrap()
                .unwrap();
            let view: Value = serde_json::from_str(&shown).unwrap();
            let wa = view["whatsapp"].as_array().unwrap();
            assert_eq!(wa.len(), 1);
            assert_eq!(wa[0]["grants"][0]["access"], tier);
        }
    }

    #[test]
    fn settings_set_updates_bot_instructions_for_main_bot_only() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let jarvis = testing::bot(&history, "Jarvis");
        let shop = testing::bot(&history, "Shop");

        let denied = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&shop),
                "Shop",
                BotSettingsEdit {
                    instructions: Some("Unauthorized edit".into()),
                    ..Default::default()
                },
                &[],
            )
        })
        .unwrap()
        .unwrap_err();
        assert_eq!(denied, SETTINGS_MAIN_ONLY);

        let updated = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                "Shop",
                BotSettingsEdit {
                    instructions: Some("Always verify vendor invoice totals before paying.".into()),
                    ..Default::default()
                },
                &[],
            )
        })
        .unwrap()
        .unwrap();
        let parsed: Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(
            parsed["bot"]["instructions"],
            "Always verify vendor invoice totals before paying."
        );
        let reloaded = testing::bot(&history, "Shop");
        assert_eq!(
            reloaded.instructions,
            "Always verify vendor invoice totals before paying."
        );
    }

    #[test]
    fn settings_set_accepts_300k_context_rotation_tokens_and_inherit() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let jarvis = testing::bot(&history, "Jarvis");
        let shop = testing::bot(&history, "Shop");

        for valid in [10_000_i64, 150_000, 300_000] {
            let res = write(&history, |ctx| {
                settings_set(
                    ctx,
                    Some(&jarvis),
                    "Shop",
                    BotSettingsEdit {
                        context_rotation_tokens: Some(ContextRotationValue::Tokens(valid)),
                        ..Default::default()
                    },
                    &[],
                )
            })
            .unwrap()
            .unwrap();
            let view: Value = serde_json::from_str(&res).unwrap();
            assert_eq!(view["agent_settings"]["context_rotation_tokens"], valid);
            assert_eq!(
                bot_agent_settings::for_bot(&history.db().unwrap(), &shop.id)
                    .unwrap()
                    .context_rotation_tokens,
                Some(valid)
            );
        }

        let inherited = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                "Shop",
                BotSettingsEdit {
                    context_rotation_tokens: Some(ContextRotationValue::Inherit),
                    ..Default::default()
                },
                &[],
            )
        })
        .unwrap()
        .unwrap();
        let view: Value = serde_json::from_str(&inherited).unwrap();
        assert!(view["agent_settings"]["context_rotation_tokens"].is_null());
        assert_eq!(
            bot_agent_settings::for_bot(&history.db().unwrap(), &shop.id)
                .unwrap()
                .context_rotation_tokens,
            None
        );
    }

    #[test]
    fn main_bot_manages_all_new_settings_resets_efforts_show_and_models() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop", "Reviewer"]);
        let jarvis = testing::bot(&history, "Jarvis");
        let shop = testing::bot(&history, "Shop");
        let reviewer = testing::bot(&history, "Reviewer");

        // Seed projects, runtime catalog, and server helper policy.
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO projects(id,name,machine,folder,note,created_ms)
                 VALUES (101,'Alpha','local','/tmp/a','',1),
                        (102,'Beta','local','/tmp/b','',2);",
            )
            .unwrap();
        history
            .db()
            .unwrap()
            .execute("UPDATE bots SET template='claude' WHERE id=?1", [&reviewer.id])
            .unwrap();
        history
            .db()
            .unwrap()
            .execute("UPDATE bots SET template='', model='' WHERE id=?1", [&shop.id])
            .unwrap();
        std::fs::write(
            history.file().with_file_name("runtime-catalog.json"),
            r#"{
                "claude":{"harness":"Claude Code","models":[
                    {"id":"sonnet","label":"Sonnet","provider":"Anthropic"},
                    {"id":"haiku","label":"Haiku","provider":"Anthropic"}
                ]},
                "codex":{"harness":"Codex","models":[
                    {"id":"model-a","label":"Model A","provider":"OpenAI","supported_efforts":["low","persistent"],"default_effort":"low"},
                    {"id":"model-b","label":"Model B","provider":"OpenAI","supported_efforts":["low","ultra"],"default_effort":"low"}
                ]}
            }"#,
        )
        .unwrap();
        std::fs::write(
            history.file().with_file_name("helper-policy.json"),
            r#"{
                "max_running": 4,
                "difficulties": {
                    "easy": {"template": "codex", "model": "model-a", "reasoning_effort": "low"},
                    "hard": {"template": "claude", "model": "sonnet"}
                },
                "review": {"template": "claude", "model": "haiku"}
            }"#,
        )
        .unwrap();
        let templates = vec![
            crate::core::Template {
                name: "claude".into(),
                description: "Claude Code".into(),
                error: None,
                command: "/usr/bin/swarmhub-herdr run-claude".into(),
            },
            crate::core::Template {
                name: "codex".into(),
                description: "Codex".into(),
                error: None,
                command: "/usr/bin/swarmhub-herdr run-codex".into(),
            },
        ];

        // 5. `show` reports own, inherited, effective values + server helper policy.
        let initial_str = write(&history, |ctx| {
            settings_show(ctx, Some(&jarvis), Some("Shop"), &templates)
        })
        .unwrap()
        .unwrap();
        let initial: Value = serde_json::from_str(&initial_str).unwrap();
        assert_eq!(initial["helper_policy"]["max_running"], 4);
        assert_eq!(initial["resolved"]["template"]["own"], Value::Null);
        assert_eq!(initial["resolved"]["template"]["inherited"], "claude");
        assert_eq!(initial["resolved"]["template"]["effective"], "claude");
        assert_eq!(initial["resolved"]["model"]["own"], Value::Null);
        assert_eq!(initial["resolved"]["model"]["inherited"], "sonnet");
        assert_eq!(initial["resolved"]["model"]["effective"], "sonnet");
        assert_eq!(initial["resolved"]["helper_choice"]["own"], Value::Null);
        assert_eq!(initial["resolved"]["helper_choice"]["inherited"]["easy"]["model"], "model-a");
        assert_eq!(initial["resolved"]["helper_choice"]["effective"]["easy"]["model"], "model-a");
        assert_eq!(initial["resolved"]["helper_review_choice"]["own"], Value::Null);
        assert_eq!(initial["resolved"]["helper_review_choice"]["inherited"]["model"], "haiku");
        assert_eq!(initial["resolved"]["helper_review_choice"]["effective"]["model"], "haiku");
        // Kinds are in trial until the person turns them on, and no program of the built-in order is installed here.
        assert_eq!(initial["helper_kinds"]["picks_the_model"], false);
        assert_eq!(initial["helper_kinds"]["kinds"]["vision_video_3d"]["difficulty"], "hard");
        assert!(initial["helper_kinds"]["kinds"]["coding"]["problem"].is_string());

        // 6. `settings_models` lists valid templates, models, supported efforts, reviewer bots, helper policy.
        let models_str = write(&history, |ctx| settings_models(ctx, None, &templates))
            .unwrap()
            .unwrap();
        let models_json: Value = serde_json::from_str(&models_str).unwrap();
        let tmpl_names: Vec<&str> = models_json["templates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(tmpl_names, vec!["claude", "codex"]);
        let codex_entry = models_json["templates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "codex")
            .unwrap();
        assert_eq!(codex_entry["models"][0]["supported_efforts"], json!(["low", "persistent"]));
        assert_eq!(codex_entry["models"][0]["default_effort"], "low");
        assert_eq!(models_json["reviewer_bots"][0]["id"], reviewer.id);
        assert_eq!(models_json["server_helper_policy"]["max_running"], 4);
        assert_eq!(models_json["server_helper_kinds"]["kinds"].as_object().unwrap().len(), 6);
        let filtered_err = write(&history, |ctx| settings_models(ctx, Some("nope"), &templates))
            .unwrap()
            .unwrap_err();
        assert!(filtered_err.contains("claude") && filtered_err.contains("codex"), "{filtered_err}");

        // 2. Helper model + helper effort in ONE call checked against the NEW model:
        //    unsupported effort for model-a fails with zero writes.
        let bad_combo = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                "Shop",
                BotSettingsEdit {
                    helper_choice: Some(TierPatch::Set(crate::helpers::policy::Tier {
                        template: "codex".into(),
                        model: "model-a".into(),
                    })),
                    effort: EffortPatch {
                        helper_reasoning_effort: Some(Some(
                            crate::runtimes::CodexEffort::try_from("ultra".to_owned()).unwrap(),
                        )),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &templates,
            )
        })
        .unwrap()
        .unwrap_err();
        assert!(bad_combo.contains("low") && bad_combo.contains("persistent"), "{bad_combo}");
        assert!(bot_agent_settings::for_bot(&history.db().unwrap(), &shop.id).unwrap().choice.is_none());

        //    supported effort for model-b succeeds in one call!
        let good_combo = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                "Shop",
                BotSettingsEdit {
                    name: Some("Shop Renamed".into()),
                    projects: Some(vec![101, 102]),
                    template: Some("codex".into()),
                    model: Some("model-a".into()),
                    helper_choice: Some(TierPatch::Set(crate::helpers::policy::Tier {
                        template: "codex".into(),
                        model: "model-b".into(),
                    })),
                    helper_review_choice: Some(TierPatch::Set(crate::helpers::policy::Tier {
                        template: "claude".into(),
                        model: "sonnet".into(),
                    })),
                    effort: EffortPatch {
                        helper_reasoning_effort: Some(Some(
                            crate::runtimes::CodexEffort::try_from("ultra".to_owned()).unwrap(),
                        )),
                        ..Default::default()
                    },
                    reviewer_bot_id: Some(Some("Reviewer".into())),
                    session_cap_cents: Some(SessionCapValue::Cents(500)),
                    ..Default::default()
                },
                &templates,
            )
        })
        .unwrap()
        .unwrap();
        let after: Value = serde_json::from_str(&good_combo).unwrap();
        assert_eq!(after["bot"]["name"], "Shop Renamed");
        assert_eq!(after["bot"]["projects"], json!([101, 102]));
        assert_eq!(after["bot"]["template"], "codex");
        assert_eq!(after["bot"]["model"], "model-a");
        assert_eq!(after["agent_settings"]["helper_template"], "codex");
        assert_eq!(after["agent_settings"]["helper_model"], "model-b");
        assert_eq!(after["agent_settings"]["helper_review_template"], "claude");
        assert_eq!(after["agent_settings"]["helper_review_model"], "sonnet");
        assert_eq!(after["agent_settings"]["helper_reasoning_effort"], "ultra");
        assert_eq!(after["agent_settings"]["reviewer_bot_id"], reviewer.id);
        assert_eq!(after["agent_settings"]["command_reviewer"], "off");
        assert_eq!(after["agent_settings"]["session_cap_cents"], 500);
        assert_eq!(after["resolved"]["helper_choice"]["own"]["model"], "model-b");
        assert_eq!(after["resolved"]["helper_choice"]["effective"]["model"], "model-b");
        assert_eq!(after["resolved"]["helper_choice"]["inherited"]["easy"]["model"], "model-a");

        // 3. Session cap: main bot may lower (500 -> 250), never raise (250 -> 400) or clear.
        assert!(
            write(&history, |ctx| {
                settings_set(
                    ctx,
                    Some(&jarvis),
                    &shop.id,
                    BotSettingsEdit {
                        session_cap_cents: Some(SessionCapValue::Cents(250)),
                        ..Default::default()
                    },
                    &templates,
                )
            })
            .unwrap()
            .is_ok()
        );
        for refused_cap in [SessionCapValue::Cents(400), SessionCapValue::Clear] {
            let err = write(&history, |ctx| {
                settings_set(
                    ctx,
                    Some(&jarvis),
                    &shop.id,
                    BotSettingsEdit {
                        session_cap_cents: Some(refused_cap),
                        ..Default::default()
                    },
                    &templates,
                )
            })
            .unwrap()
            .unwrap_err();
            assert!(err.contains("Only the person"), "{err}");
        }
        // Person (actor = None) can raise and clear.
        assert!(
            write(&history, |ctx| {
                settings_set(
                    ctx,
                    None,
                    &shop.id,
                    BotSettingsEdit {
                        session_cap_cents: Some(SessionCapValue::Clear),
                        ..Default::default()
                    },
                    &templates,
                )
            })
            .unwrap()
            .is_ok()
        );

        // 1. Reset every new setting to inherited/default value.
        let reset_str = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                &shop.id,
                BotSettingsEdit {
                    template: Some(String::new()),
                    model: Some(String::new()),
                    projects: Some(Vec::new()),
                    helper_choice: Some(TierPatch::Inherit),
                    helper_review_choice: Some(TierPatch::Inherit),
                    command_reviewer: Some("inherit".into()),
                    effort: EffortPatch {
                        helper_reasoning_effort: Some(None),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &templates,
            )
        })
        .unwrap()
        .unwrap();
        let reset: Value = serde_json::from_str(&reset_str).unwrap();
        assert_eq!(reset["bot"]["template"], "");
        assert_eq!(reset["bot"]["model"], "");
        assert_eq!(reset["bot"]["projects"], json!([]));
        assert!(reset["agent_settings"]["helper_template"].is_null());
        assert!(reset["agent_settings"]["helper_review_template"].is_null());
        assert!(reset["agent_settings"]["reviewer_bot_id"].is_null());
        assert_eq!(reset["agent_settings"]["command_reviewer"], "off");
        assert_eq!(reset["resolved"]["helper_choice"]["own"], Value::Null);
        assert_eq!(reset["resolved"]["helper_choice"]["effective"]["easy"]["model"], "model-a");

        // 4. document_read_only stays one-way; non-main bot cannot use any new field on itself.
        assert!(
            write(&history, |ctx| {
                settings_set(
                    ctx,
                    Some(&jarvis),
                    &shop.id,
                    BotSettingsEdit {
                        document_read_only: Some(true),
                        ..Default::default()
                    },
                    &templates,
                )
            })
            .unwrap()
            .is_ok()
        );
        let dro_err = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                &shop.id,
                BotSettingsEdit {
                    document_read_only: Some(false),
                    ..Default::default()
                },
                &templates,
            )
        })
        .unwrap()
        .unwrap_err();
        assert!(dro_err.contains("read-only document access"), "{dro_err}");

        let reloaded_shop = testing::bot(&history, "Shop Renamed");
        for forbidden in [
            BotSettingsEdit { name: Some("Hijack".into()), ..Default::default() },
            BotSettingsEdit { projects: Some(vec![101]), ..Default::default() },
            BotSettingsEdit { helper_choice: Some(TierPatch::Inherit), ..Default::default() },
            BotSettingsEdit { helper_review_choice: Some(TierPatch::Inherit), ..Default::default() },
            BotSettingsEdit { command_reviewer: Some("haiku".into()), ..Default::default() },
            BotSettingsEdit { reviewer_bot_id: Some(Some("Reviewer".into())), ..Default::default() },
            BotSettingsEdit { session_cap_cents: Some(SessionCapValue::Cents(100)), ..Default::default() },
        ] {
            let err = write(&history, |ctx| {
                settings_set(ctx, Some(&reloaded_shop), &reloaded_shop.id, forbidden, &templates)
            })
            .unwrap()
            .unwrap_err();
            assert_eq!(err, SETTINGS_MAIN_ONLY);
        }

        // Unknown bot template or invalid project ID is refused cleanly.
        let unknown_tmpl = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                &shop.id,
                BotSettingsEdit {
                    template: Some("does-not-exist".into()),
                    ..Default::default()
                },
                &templates,
            )
        })
        .unwrap()
        .unwrap_err();
        assert!(unknown_tmpl.contains("claude") && unknown_tmpl.contains("codex"), "{unknown_tmpl}");

        let bad_project = write(&history, |ctx| {
            settings_set(
                ctx,
                Some(&jarvis),
                &shop.id,
                BotSettingsEdit {
                    projects: Some(vec![999_999]),
                    ..Default::default()
                },
                &templates,
            )
        })
        .unwrap()
        .unwrap_err();
        assert!(bad_project.contains("project"), "{bad_project}");
    }

    #[test]
    fn every_app_route_per_bot_setting_is_available_to_main_bot_or_excepted() {
        // Exhaustively destructure `Registration` (POST /api/bots/{id}) so adding a new field
        // fails to compile until it is either wired into `BotSettingsEdit`+CLI+MCP+`show` OR
        // explicitly added to the short exception list below with a reason.
        //
        // Route-level exceptions (not exposed to main bot):
        // - `Registration.main`: moving the main-bot role is a human-only privilege boundary.
        // - `/api/bot-effective-policy/{bot}` (`hard_brakes`, spend caps): human-only safety boundary.
        // - `/api/bots/{id}/turn-transport`, `/api/bots/{id}/session-backend`: internal runtime plumbing.
        //
        // Field-level exceptions on `Registration`:
        // - `id`: route path identifier (immutable primary key).
        // - `agent_name`: immutable runtime journal identity after creation.
        // - `main`: human-only role transfer (above).
        // - `mission`: creation-only initial mission (managed via `bot mission set`).
        // - `base_revision`, `base`: HTTP optimistic concurrency metadata for app sync.
        // - `expected_tool_review`, `verified_role`: Core wrapper verification for reviewed role creation.
        let Registration {
            name: _,
            template: _,
            model: _,
            instructions: _,
            projects: _,
            may_message: _,
            takes_messages: _,
            takes_initiative: _,
            sleeping: _,
            notifications: _,
            fallback: _,
            // Documented exceptions:
            id: _,
            agent_name: _,
            main: _,
            mission: _,
            base_revision: _,
            base: _,
            expected_tool_review: _,
            verified_role: _,
        } = Registration::default();

        // Populate every field on `BotSettingsEdit` and verify `resolved` in `settings_show`
        // covers every per-bot setting from both `/api/bots/{id}` and `/api/bot-agent-settings/{bot}`.
        let full = BotSettingsEdit {
            effort: EffortPatch {
                reasoning_effort: Some(None),
                helper_reasoning_effort: Some(None),
            },
            name: Some("Bot".into()),
            template: Some("codex".into()),
            model: Some("gpt-5.4".into()),
            instructions: Some("Hi".into()),
            projects: Some(vec![]),
            autonomy: Some("balanced".into()),
            auto_mode: Some(true),
            review_every_tool: Some(false),
            document_read_only: Some(true),
            context_rotation_tokens: Some(ContextRotationValue::Inherit),
            helper_choice: Some(TierPatch::Inherit),
            helper_review_choice: Some(TierPatch::Inherit),
            command_reviewer: Some("off".into()),
            reviewer_bot_id: Some(None),
            session_cap_cents: Some(SessionCapValue::Cents(100)),
            sleeping: Some(false),
            takes_messages: Some(true),
            may_message: Some(true),
            takes_initiative: Some(true),
            notifications: Some(true),
            fallback: Some(true),
        };
        let edit_json = serde_json::to_value(&full).unwrap();
        let edit_obj = edit_json.as_object().unwrap();

        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let jarvis = testing::bot(&history, "Jarvis");
        let shown = write(&history, |ctx| settings_show(ctx, Some(&jarvis), Some("Shop"), &[]))
            .unwrap()
            .unwrap();
        let view: Value = serde_json::from_str(&shown).unwrap();
        let resolved = view["resolved"].as_object().unwrap();

        let required_settings = [
            // From POST /api/bots/{id} (`Registration`)
            "name",
            "template",
            "model",
            "instructions",
            "projects",
            "sleeping",
            "takes_messages",
            "may_message",
            "takes_initiative",
            "notifications",
            "fallback",
            // From POST /api/bot-agent-settings/{bot} (`Settings` / `Edit`)
            "autonomy",
            "auto_mode",
            "review_every_tool",
            "document_read_only",
            "context_rotation_tokens",
            "reasoning_effort",
            "helper_reasoning_effort",
            "helper_choice",
            "helper_review_choice",
            "command_reviewer",
            "reviewer_bot_id",
            "session_cap_cents",
        ];
        for key in required_settings {
            assert!(
                edit_obj.contains_key(key),
                "per-bot setting `{key}` missing from BotSettingsEdit"
            );
            let entry = resolved
                .get(key)
                .unwrap_or_else(|| panic!("per-bot setting `{key}` missing from settings_show resolved"));
            assert!(
                entry.get("own").is_some()
                    && entry.get("inherited").is_some()
                    && entry.get("effective").is_some(),
                "settings_show resolved.{key} must include own, inherited, and effective"
            );
        }
        // Excluded fields must NOT exist on BotSettingsEdit.
        for forbidden in ["main", "hard_brakes", "internal_spend_cap", "transport", "session_backend"] {
            assert!(!edit_obj.contains_key(forbidden), "forbidden setting `{forbidden}` exposed");
            assert!(
                serde_json::from_value::<BotSettingsEdit>(json!({ forbidden: true })).is_err(),
                "BotSettingsEdit must reject `{forbidden}`"
            );
        }
    }
}
