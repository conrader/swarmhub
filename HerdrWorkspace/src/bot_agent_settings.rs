//! Per-bot launch preferences. Re-read for each new agent, including a running bot's next helper.
//! Auto mode is on unless the person turned it off for that bot: a bot with no saved row, and a row
//! first written by any other setting, both launch in Auto.
use crate::{
    ApiError, Workspace, bots,
    command_reviewer::Candidate,
    core::{Failure, valid_name},
    helpers::{self, policy::Tier},
    history::StoreError,
    runtimes::{Catalog, CodexEffort},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::get,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The outer option distinguishes omitted fields from an explicit reset (JSON null).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct EffortPatch {
    #[serde(deserialize_with = "effort_field", skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<Option<CodexEffort>>,
    #[serde(deserialize_with = "effort_field", skip_serializing_if = "Option::is_none")]
    pub helper_reasoning_effort: Option<Option<CodexEffort>>,
}

fn effort_field<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<CodexEffort>>, D::Error> {
    Option::<String>::deserialize(d)?
        .map_or(Ok(None), |value| EffortPatch::level(&value))
        .map(Some)
        .map_err(serde::de::Error::custom)
}

impl EffortPatch {
    pub(crate) fn level(value: &str) -> Result<Option<CodexEffort>, String> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("inherit") || trimmed.eq_ignore_ascii_case("default") {
            Ok(None)
        } else {
            CodexEffort::try_from(trimmed.to_owned()).map(Some).map_err(str::to_owned)
        }
    }

    pub(crate) fn needs_validation(&self) -> bool {
        matches!(self.reasoning_effort, Some(Some(_)))
            || matches!(self.helper_reasoning_effort, Some(Some(_)))
    }

    /// Validate before any bot row mutations, including a model or helper choice change in the same patch.
    pub(crate) fn validate(
        &self, db: &Connection, bot: &str, template: Option<&str>, model: Option<&str>,
        templates: &[crate::core::Template],
    ) -> rusqlite::Result<Result<(), String>> {
        self.validate_with_helper(db, bot, template, model, None, templates)
    }

    /// Validate before any DB mutations, checking `helper_reasoning_effort` against `helper_choice`
    /// when a helper template/model change is part of the same call.
    /// `helper_choice`: `None` = unchanged (read DB), `Some(None)` = reset to inherit, `Some(Some(tier))` = newly set.
    pub(crate) fn validate_with_helper(
        &self, db: &Connection, bot: &str, template: Option<&str>, model: Option<&str>,
        helper_choice: Option<Option<&Tier>>, templates: &[crate::core::Template],
    ) -> rusqlite::Result<Result<(), String>> {
        if !self.needs_validation() {
            return Ok(Ok(()));
        }
        let Some(path) = db.path().filter(|p| !p.is_empty()).map(std::path::Path::new) else {
            return Ok(Ok(()));
        };
        let catalog = Catalog::load(path);
        let target = bots::one(db, bot)?;
        let stored = target.as_ref().map_or("", |b| b.template.as_str());
        let requested = template.unwrap_or(stored).trim();
        // Core's first usable non-beta template is the workspace default. The catalog
        // alone cannot tell us Core's order, availability, or short-name aliases.
        let resolved = bots::desk::configured_template(requested, templates, &catalog);
        let template = resolved.map_or(requested, |t| t.name.as_str());
        let defaults = bots::Settings::load(db)?.default_models;
        let fleet = resolved.and_then(|t| bots::desk::fleet_default(t, &catalog, &defaults));
        let kind = resolved
            .and_then(|t| catalog.kind(t))
            .or_else(|| catalog.kind_by_name(template));
        let model = model.or_else(|| target.as_ref().filter(|b| b.template == requested).map(|b| b.model.as_str()))
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .or(fleet.as_deref())
            .or_else(|| {
                kind.and_then(|k| defaults.get(k))
                    .or_else(|| defaults.get("codex").filter(|_| kind.is_none()))
                    .filter(|_| resolved.is_none())
                    .map(String::as_str)
            })
            .or_else(|| catalog.default_model(template))
            .unwrap_or("");
        let format_valid_efforts = |t: &str, m: &str| -> String {
            let valid = catalog.supported_efforts(t, m);
            if valid.is_empty() {
                String::new()
            } else {
                format!(" Valid effort levels: {} (or inherit).", valid.join(", "))
            }
        };
        let supports_bot = |level: &CodexEffort| {
            (!template.is_empty() || target.is_none())
                && catalog.supports_effort_for_kind(kind, template, model, level.as_str())
        };
        if let Some(Some(level)) = &self.reasoning_effort
            && !supports_bot(level)
        {
            return Ok(Err(format!(
                "Choose a reasoning effort supported by this bot's model.{}",
                format_valid_efforts(template, model)
            )));
        }
        if let Some(Some(level)) = &self.helper_reasoning_effort {
            let supports = |tier: &Tier| {
                let tier_kind = templates
                    .iter()
                    .find(|t| t.name == tier.template)
                    .and_then(|t| catalog.kind(t))
                    .or_else(|| catalog.kind_by_name(&tier.template));
                catalog.supports_effort_for_kind(tier_kind, &tier.template, &tier.model, level.as_str())
            };
            let effective_choice = match helper_choice {
                Some(Some(tier)) => Some(tier.clone()),
                Some(None) => None,
                None => for_bot(db, bot)?.choice,
            };
            let (valid, hint) = if let Some(choice) = effective_choice {
                (supports(&choice), format_valid_efforts(&choice.template, &choice.model))
            } else if let Ok(policy) = helpers::policy::Policy::load(path) {
                let tiers: Vec<&Tier> = policy.tiers().map(|(_, tier)| tier).collect();
                let all_ok = tiers.iter().all(|tier| supports(tier));
                let common: Vec<String> = if all_ok {
                    Vec::new()
                } else {
                    tiers
                        .first()
                        .map(|first| {
                            catalog
                                .supported_efforts(&first.template, &first.model)
                                .into_iter()
                                .filter(|e| tiers.iter().all(|t| catalog.supports_effort(&t.template, &t.model, e)))
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let hint = if common.is_empty() {
                    String::new()
                } else {
                    format!(" Valid effort levels: {} (or inherit).", common.join(", "))
                };
                (all_ok, hint)
            } else {
                (supports_bot(level), format_valid_efforts(template, model))
            };
            if !valid {
                return Ok(Err(format!(
                    "Choose a reasoning effort supported by the selected helper models.{hint}"
                )));
            }
        }
        Ok(Ok(()))
    }

    pub(crate) fn save(&self, db: &Connection, bot: &str) -> rusqlite::Result<usize> {
        db.execute(
            "INSERT INTO bot_agent_settings(bot,auto_mode,reasoning_effort,helper_reasoning_effort)
             VALUES(?1,1,?2,?3)
             ON CONFLICT(bot) DO UPDATE SET
               reasoning_effort=CASE WHEN ?4 THEN excluded.reasoning_effort ELSE reasoning_effort END,
               helper_reasoning_effort=CASE WHEN ?5 THEN excluded.helper_reasoning_effort ELSE helper_reasoning_effort END",
            params![bot, self.reasoning_effort.as_ref().and_then(Option::as_ref).map(CodexEffort::as_str),
                self.helper_reasoning_effort.as_ref().and_then(Option::as_ref).map(CodexEffort::as_str),
                self.reasoning_effort.is_some(), self.helper_reasoning_effort.is_some()],
        )
    }
}

/// One sparse snapshot for the workspace poll, including bots without running sessions.
pub(crate) fn workspace_efforts(db: &Connection) -> rusqlite::Result<std::collections::BTreeMap<String, CodexEffort>> {
    db.prepare_cached(
        "SELECT bot, reasoning_effort FROM bot_agent_settings JOIN bots ON bots.id=bot
         WHERE bots.removed_ms IS NULL AND reasoning_effort IS NOT NULL",
    )?.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
}

#[derive(Serialize)]
pub(crate) struct Settings {
    pub reasoning_effort: Option<CodexEffort>,
    pub helper_reasoning_effort: Option<CodexEffort>,
    pub choice: Option<Tier>,
    pub review_choice: Option<Tier>,
    pub supports_review_choice: bool,
    pub supports_reasoning_effort: bool,
    pub auto_mode: bool,
    pub session_cap_cents: Option<i64>,
    pub document_read_only: bool,
    pub review_every_tool: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reviewed_role: Option<ReviewedRole>,
    pub command_reviewer: crate::command_reviewer::Model,
    pub reviewer_bot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer_bots: Option<Vec<Candidate>>,
    pub auto_changed_ms: Option<i64>,
    /// How much the bot asks before acting, as the person set it; `None` follows Auto mode.
    pub autonomy: Option<Autonomy>,
    pub guarded_autonomy: bool,
    /// Per-bot context rotation threshold in tokens; `None` inherits workspace default.
    pub context_rotation_tokens: Option<i64>,
}

pub(crate) const MIN_CONTEXT_ROTATION_TOKENS: i64 = 10_000;
pub(crate) const MAX_CONTEXT_ROTATION_TOKENS: i64 = 300_000;
pub(crate) const MIN_SESSION_CAP_CENTS: i64 = 1;
pub(crate) const MAX_SESSION_CAP_CENTS: i64 = 900_719_925;

/// How much a bot asks the person before it acts. The person can turn it up or down for each bot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Autonomy {
    /// Asks before deleting, sending, spending or deploying, even when the task implies it.
    Careful,
    /// Finishes its task without asking about steps; asks before what cannot be taken back.
    Balanced,
    /// Does not ask for permission. It reports what it did.
    Full,
}

impl Autonomy {
    fn stored(name: Option<&str>) -> Option<Self> {
        match name? {
            "careful" => Some(Self::Careful),
            "balanced" => Some(Self::Balanced),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Careful => "careful",
            Self::Balanced => "balanced",
            Self::Full => "full",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HardBrake {
    ExternalOutboundSend,
    CustomerBillingOrCharge,
    ProdSecretMutation,
    IrreversibleUniqueDataLoss,
}

impl HardBrake {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ExternalOutboundSend => "external_outbound_send",
            Self::CustomerBillingOrCharge => "customer_billing_or_charge",
            Self::ProdSecretMutation => "prod_secret_mutation",
            Self::IrreversibleUniqueDataLoss => "irreversible_unique_data_loss",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct EffectivePolicy {
    pub autonomy: Autonomy,
    pub internal_spend_cap_usd: f64,
    pub internal_spend_scope: Vec<String>,
    pub ephemeral_internal_tokens: bool,
    pub deploy_targets: Vec<String>,
    pub hard_brakes: Vec<HardBrake>,
}

impl From<Autonomy> for EffectivePolicy {
    fn from(autonomy: Autonomy) -> Self {
        Self {
            autonomy,
            internal_spend_cap_usd: 0.0,
            internal_spend_scope: Vec::new(),
            ephemeral_internal_tokens: false,
            deploy_targets: Vec::new(),
            hard_brakes: vec![
                HardBrake::ExternalOutboundSend,
                HardBrake::CustomerBillingOrCharge,
                HardBrake::ProdSecretMutation,
                HardBrake::IrreversibleUniqueDataLoss,
            ],
        }
    }
}

// Store the decimal argument as text for CLI/local-action serialization. It is validated at the write boundary.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PolicyEdit {
    pub internal_spend_cap: Option<String>,
    pub internal_spend_scope: Option<Vec<String>>,
    pub ephemeral_tokens: Option<bool>,
    pub deploy: Option<Vec<String>>,
    pub hard_brakes: Option<Vec<HardBrake>>,
}

impl EffectivePolicy {
    pub(crate) fn load(db: &Connection, bot: &str) -> rusqlite::Result<Self> {
        let autonomy = for_bot(db, bot)?.effective_autonomy();
        let mut policy = db.query_row(
            "SELECT policy_json FROM bot_effective_policy WHERE bot_id=?1",
            [bot],
            |row| {
                serde_json::from_str::<Self>(&row.get::<_, String>(0)?)
                    .map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error)))
            },
        ).optional()?.unwrap_or_else(|| autonomy.into());
        // The existing person-controlled autonomy setting also applies to live sessions.
        policy.autonomy = autonomy;
        Ok(policy)
    }

    pub(crate) fn update(
        ctx: &bots::Ctx<'_>, target: &bots::Bot, actor: Option<&bots::Bot>, edit: PolicyEdit,
    ) -> rusqlite::Result<Result<Self, String>> {
        let mut policy = Self::load(ctx.db, &target.id)?;
        if actor.is_some_and(|bot| !bot.main) {
            return Ok(Err("Only the main bot or the person can edit permissions.".into()));
        }
        let cap = match edit.internal_spend_cap {
            Some(cap) => match cap.parse::<f64>() {
                Ok(cap) if cap.is_finite() && cap >= 0.0 && cap * 100.0 < (1u64 << 53) as f64
                    && ((cap * 100.0).round() - cap * 100.0).abs() < 0.000001 => (cap * 100.0).round() / 100.0,
                _ => return Ok(Err("Use a finite nonnegative USD amount in whole cents.".into())),
            },
            None => policy.internal_spend_cap_usd,
        };
        if actor.is_some() && (cap > policy.internal_spend_cap_usd || edit.hard_brakes.is_some()
            || (cap > 0.0 && edit.internal_spend_scope.as_ref().is_some_and(|scope| {
                scope.iter().any(|entry| !policy.internal_spend_scope.contains(entry))
            })))
        {
            return Ok(Err("Only the person can raise spend exposure or edit hard brakes.".into()));
        }
        let before = serde_json::to_string(&policy).expect("policy serializes");
        policy.internal_spend_cap_usd = cap;
        if let Some(scope) = edit.internal_spend_scope {
            policy.internal_spend_scope = scope;
        }
        if let Some(targets) = edit.deploy {
            policy.deploy_targets = targets;
        }
        if let Some(tokens) = edit.ephemeral_tokens {
            policy.ephemeral_internal_tokens = tokens;
        }
        if let Some(brakes) = edit.hard_brakes {
            policy.hard_brakes = brakes;
        }
        for entries in [&mut policy.internal_spend_scope, &mut policy.deploy_targets] {
            if entries.len() > 8 || entries.iter().any(|entry| entry.is_empty() || entry.len() > 96
                || !entry.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.:@/".contains(&b)))
            {
                return Ok(Err("Use up to eight scope or target identifiers (96 bytes each).".into()));
            }
            entries.sort_unstable();
            entries.dedup();
        }
        if cap > 0.0 && policy.internal_spend_scope.is_empty() {
            return Ok(Err("A positive spend cap requires an internal spend scope.".into()));
        }
        policy.hard_brakes.sort_by_key(|brake| brake.name());
        policy.hard_brakes.dedup();
        let after = serde_json::to_string(&policy).expect("policy serializes");
        if before == after {
            return Ok(Ok(policy));
        }
        ctx.db.execute(
            "INSERT INTO bot_effective_policy(bot_id,policy_json) VALUES (?1,?2)
             ON CONFLICT(bot_id) DO UPDATE SET policy_json=excluded.policy_json",
            params![target.id, after],
        )?;
        let who = actor.map_or("person", |bot| bot.id.as_str());
        ctx.db.execute(
            "INSERT INTO bot_history(bot,kind,code,text,at_ms,unread,notify)
             VALUES (?1,'notice','effective_policy',?2,?3,0,0)",
            params![target.id, format!("{who} updated permissions: {before} → {after}"), ctx.now],
        )?;
        bots::rules::post(ctx, bots::rules::Post {
            bot: &target.id,
            text: &bots::notes::autonomy_changed(policy.clone()),
            cause: "notice",
            deferred: true,
            ..bots::rules::Post::default()
        })?;
        Ok(Ok(policy))
    }
}

async fn read_policy(
    State(w): State<Workspace>, Path(bot): Path<String>,
) -> Result<Json<EffectivePolicy>, ApiError> {
    let db = w.history.db()?;
    let bot = bots::one(&db, &bot).map_err(StoreError::from)?.ok_or(ApiError::NotFound)?;
    Ok(Json(EffectivePolicy::load(&db, &bot.id).map_err(StoreError::from)?))
}

async fn save_policy(
    State(w): State<Workspace>, Path(bot): Path<String>, Json(edit): Json<PolicyEdit>,
) -> Result<Json<EffectivePolicy>, ApiError> {
    let result = bots::write(&w.history, |ctx| {
        bots::one(ctx.db, &bot)?.map(|bot| EffectivePolicy::update(ctx, &bot, None, edit)).transpose()
    })?.ok_or(ApiError::NotFound)?;
    result.map(Json).map_err(|error| Failure::Rejected("blocked".into(), error).into())
}

impl Settings {
    pub(crate) fn launch_effort<'a>(
        &'a self, catalog: &Catalog, template: &crate::core::Template, model: Option<&str>,
        adaptive: Option<crate::fast_desk::EffortHint>,
    ) -> Option<&'a str> {
        let adaptive = adaptive.map(crate::fast_desk::EffortHint::as_str);
        match catalog.kind(template) {
            Some("codex") => self
                .reasoning_effort
                .iter()
                .map(CodexEffort::as_str)
                .chain(adaptive)
                .find(|level| catalog.supports_effort_for_kind(Some("codex"), &template.name, model.unwrap_or(""), level)),
            Some("claude") => {
                let Some(saved) = self.reasoning_effort.as_ref().map(CodexEffort::as_str) else {
                    return adaptive;
                };
                let effective_model = model
                    .filter(|m| !m.is_empty())
                    .or_else(|| {
                        (catalog.kind_by_name(&template.name) == Some("claude"))
                            .then(|| catalog.default_model(&template.name))
                            .flatten()
                    })
                    .unwrap_or("");
                if catalog.supports_effort_for_kind(Some("claude"), &template.name, effective_model, saved) {
                    Some(saved)
                } else {
                    adaptive.filter(|level| {
                        catalog.supports_effort_for_kind(Some("claude"), &template.name, effective_model, level)
                    })
                }
            }
            _ => adaptive,
        }
    }

    /// The level in force: what the person chose, else what Auto mode stands for.
    pub(crate) fn effective_autonomy(&self) -> Autonomy {
        self.autonomy.unwrap_or(if self.auto_mode { Autonomy::Balanced } else { Autonomy::Careful })
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            reasoning_effort: None,
            helper_reasoning_effort: None,
            choice: None,
            review_choice: None,
            supports_review_choice: true,
            supports_reasoning_effort: true,
            auto_mode: true,
            session_cap_cents: None,
            document_read_only: false,
            review_every_tool: false,
            reviewed_role: None,
            command_reviewer: Default::default(),
            reviewer_bot_id: None,
            reviewer_bots: None,
            auto_changed_ms: None,
            autonomy: None,
            guarded_autonomy: true,
            context_rotation_tokens: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Edit {
    Autonomy(AutonomyEdit),
    GuardedAutonomy(GuardedAutonomyEdit),
    Model(ModelEdit),
    ReviewChoice(ReviewChoiceEdit),
    Auto(AutoEdit),
    SessionCap(SessionCapEdit),
    DocumentReview(DocumentReviewEdit),
    ToolReview(ToolReviewEdit),
    Reviewer(ReviewerEdit),
    BotReviewer(BotReviewerEdit),
    ContextRotation(ContextRotationEdit),
    Effort(EffortPatch),
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AutonomyEdit {
    autonomy: Autonomy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuardedAutonomyEdit {
    expected_autonomy: Option<Autonomy>,
    // A named operation keeps older bridges from treating this as an unconditional write.
    change_autonomy: AutonomyChange,
}
#[derive(Deserialize)]
enum AutonomyChange {
    #[serde(rename = "inherit")]
    Inherit,
    #[serde(rename = "set")]
    Set(Autonomy),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelEdit {
    choice: serde_json::Value,
    #[serde(default, deserialize_with = "effort_field")]
    helper_reasoning_effort: Option<Option<CodexEffort>>,
    #[serde(default)]
    existing_agents: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewChoiceEdit {
    #[serde(deserialize_with = "Option::deserialize")]
    review_choice: Option<Tier>,
    #[serde(default)]
    existing_agents: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotReviewerEdit {
    reviewer_bot_id: String,
    #[serde(default)]
    existing_agents: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewerEdit {
    command_reviewer: crate::command_reviewer::Model,
    #[serde(default)]
    existing_agents: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionCapEdit { session_cap_cents: i64 }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentReviewEdit { document_read_only: bool }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextRotationEdit {
    // Require the field to be present in JSON while allowing explicit `null` to reset to inherit.
    #[serde(deserialize_with = "Option::deserialize")]
    context_rotation_tokens: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AutoEdit {
    auto_mode: bool,
    #[serde(default)]
    existing_agents: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolReviewEdit {
    review_every_tool: bool,
    expected_role: Option<ReviewedRole>,
    #[serde(default)]
    existing_agents: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewedRole {
    pub core: String,
    pub bot: String,
    pub template: String,
    pub program: String,
    pub command_sha256: String,
}

pub(crate) const ROLE_UNAVAILABLE: &str =
    "The workspace cannot confirm this bot’s approved per-tool review runtime.";

impl ReviewedRole {
    fn key(bot: &str) -> String {
        format!("reviewed-role:{bot}")
    }

    pub(crate) fn load(db: &Connection, bot: &str) -> rusqlite::Result<Option<Self>> {
        db.query_row("SELECT value FROM bot_state WHERE key=?1", [Self::key(bot)], |row| {
            let value: String = row.get(0)?;
            let role = serde_json::from_str::<Self>(&value).map_err(|error|
                rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error)))?;
            if role.bot != bot {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(role)
        }).optional()
    }

    fn save(&self, db: &Connection) -> Result<(), StoreError> {
        let value = serde_json::to_string(self).map_err(|_| StoreError)?;
        db.execute("INSERT INTO bot_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO NOTHING",
            params![Self::key(&self.bot), value]).map_err(StoreError::from)?;
        Ok(())
    }

    pub(crate) fn command_digest(command: &str) -> String {
        format!("{:x}", Sha256::digest(command.as_bytes()))
    }

    pub(crate) fn matches(&self, template: &crate::core::Template, catalog: &Catalog) -> bool {
        template.name == self.template && valid_name(&template.name) && template.error.is_none()
            && !catalog.retired(template)
            && crate::runtimes::tool_review_program(&template.command) == Some(self.program.as_str())
            && crate::runtimes::review_wrapper(&template.command)
            && Self::command_digest(&template.command) == self.command_sha256
    }

    pub(crate) async fn validate(&self, w: &Workspace) -> Result<(), ApiError> {
        let hello = w.core.identify().await?;
        if hello.core.id != self.core || !hello.supports_reviewed_role() {
            return Err(ApiError::Conflict(ROLE_UNAVAILABLE));
        }
        let templates = w.core.templates().await?;
        let catalog = Catalog::load(w.history.file());
        if !templates.iter().any(|t| self.matches(t, &catalog))
            || !crate::service::review_program_enabled(self.program.clone()).await
            || w.core.identify().await?.core.id != self.core
        {
            return Err(ApiError::Conflict(ROLE_UNAVAILABLE));
        }
        Ok(())
    }
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/bot-agent-settings/{bot}", get(read).post(save))
        .route("/api/bot-effective-policy/{bot}", get(read_policy).post(save_policy))
}

pub(crate) fn for_bot(db: &Connection, id: &str) -> rusqlite::Result<Settings> {
    let mut settings = db
        .query_row(
            "SELECT helper_template,helper_model,auto_mode,auto_changed_ms,command_reviewer,reviewer_bot_id,review_every_tool,session_cap_cents,document_read_only,autonomy,context_rotation_tokens,helper_review_template,helper_review_model,reasoning_effort,helper_reasoning_effort FROM bot_agent_settings WHERE bot=?1",
            [id],
            |r| {
                let template: Option<String> = r.get(0)?;
                let model: Option<String> = r.get(1)?;
                let review_choice = match (r.get(11)?, r.get(12)?) {
                    (Some(template), Some(model)) => Some(Tier { template, model }),
                    (None, None) => None,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                };
                Ok(Settings {
                    reasoning_effort: r.get(13)?,
                    helper_reasoning_effort: r.get(14)?,
                    review_choice,
                    supports_review_choice: true,
                    supports_reasoning_effort: true,
                    guarded_autonomy: true,
                    autonomy: Autonomy::stored(r.get::<_, Option<String>>(9)?.as_deref()),
                    context_rotation_tokens: r.get(10)?,
                    review_every_tool: r.get(6)?,
                    reviewed_role: None,
                    session_cap_cents: r.get(7)?,
                    document_read_only: r.get(8)?,
                    reviewer_bot_id: r.get(5)?,
                    reviewer_bots: None,
                    choice: template
                        .zip(model)
                        .map(|(template, model)| Tier { template, model }),
                    auto_mode: r.get(2)?,
                    auto_changed_ms: r.get(3)?,
                    command_reviewer: crate::command_reviewer::Model::stored(&r.get::<_, String>(4)?),
                })
            },
        )
        .optional()?
        .unwrap_or_default();
    settings.reviewed_role = ReviewedRole::load(db, id)?;
    Ok(settings)
}

pub(crate) fn for_launch(db: &Connection, key: &str) -> rusqlite::Result<Settings> {
    let owner: Option<String> = db.query_row(
        "SELECT parent_bot_id FROM journal WHERE launch_key=?1",
        [key],
        |r| r.get(0),
    )?;
    if let Some(owner) = owner {
        return for_bot(db, &owner);
    }
    // Older sessions, including direct chats whose bot has since been renamed.
    match bots::of_launch(db, key)? {
        bots::Who::Bot(bot) => for_bot(db, &bot.id),
        _ => Ok(Settings::default()),
    }
}

/// Verify the persisted launch and the receiving terminal before recording or typing a task.
pub(crate) fn delivery(
    w: &Workspace, agent: &crate::core::Terminal, core: Option<&str>, owner: Option<&str>,
) -> Result<Option<ReviewedRole>, Failure> {
    let db = w.history.reader().map_err(|error| {
        let _ = StoreError::from(error);
        Failure::Input(ROLE_UNAVAILABLE)
    })?;
    delivery_policy(&db, agent, core, owner).map_err(|_| Failure::Input(ROLE_UNAVAILABLE))
}

// Kept independent of Core so a stale terminal can be checked against synthetic journal rows.
fn delivery_policy(
    db: &Connection, agent: &crate::core::Terminal, core: Option<&str>, owner: Option<&str>,
) -> rusqlite::Result<Option<ReviewedRole>> {
    let invalid = || rusqlite::Error::InvalidQuery;
    let launch = agent.launch_key().map(|key| db.query_row(
        "SELECT parent_bot_id,core_id,address,created_ms,launch_tool_review,launch_auto FROM journal WHERE launch_key=?1",
        [key], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?, r.get::<_, Option<u64>>(3)?,
            r.get::<_, bool>(4)?, r.get::<_, Option<bool>>(5)?)),
    ).optional()).transpose()?.flatten();
    let named = bots::of_agent(db, agent.display_name())?;
    let named_id = named.as_ref().map(|b| b.id.as_str());
    let saved_owner = launch.as_ref().and_then(|row| row.0.as_deref());
    // An old launch can lack a stored owner. The explicit work item and runtime name still identify its policy.
    let mut role = None;
    for (index, id) in [owner, named_id, saved_owner].into_iter().enumerate() {
        let Some(id) = id else { continue };
        if (index > 0 && owner == Some(id)) || (index > 1 && named_id == Some(id)) {
            continue;
        }
        let settings = for_bot(db, id)?;
        if let Some(binding) = settings.reviewed_role {
            let Some((saved_owner, saved_core, address, created, review, auto)) = &launch else { return Err(invalid()) };
            if !settings.review_every_tool || settings.auto_mode || !*review || *auto != Some(false)
                || address.as_deref() != Some(agent.address.as_str()) || *created != Some(agent.created_ms)
                || saved_owner.as_deref() != Some(id) || named_id != Some(id) || owner.is_some_and(|owner| owner != id)
                || saved_core != &binding.core || core.is_some_and(|core| core != binding.core.as_str())
                || agent.template.as_deref() != Some(binding.template.as_str())
                || agent.reviewed_command() != Some(binding.command_sha256.as_str())
                || !named.as_ref().is_some_and(|bot| bot.agent_name == agent.display_name() && bot.template == binding.template)
            {
                return Err(invalid());
            }
            role = Some(binding);
        } else if settings.review_every_tool
            && !launch.as_ref().is_some_and(|row| row.4 && row.5 != Some(true)
                && row.2.as_deref() == Some(agent.address.as_str()) && row.3 == Some(agent.created_ms)
                && row.0.as_deref().is_none_or(|saved| saved == id)
                && core.is_none_or(|core| core == row.1.as_str()))
        {
            return Err(invalid());
        }
    }
    Ok(role)
}

async fn read(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
) -> Result<Json<Settings>, ApiError> {
    if !bots::valid_id(&bot) {
        return Err(Failure::Input(bots::ID_SHAPE).into());
    }
    let settings = for_bot(&*w.history.db()?, &bot).map_err(StoreError::from)?;
    choices(&w, &bot, settings).await
}

async fn choices(
    w: &Workspace,
    owner: &str,
    mut settings: Settings,
) -> Result<Json<Settings>, ApiError> {
    let bots = bots::all(&*w.history.db()?).map_err(StoreError::from)?;
    let eligible: Vec<_> = bots.into_iter().filter(|b| b.id != owner).collect();
    let mut options = Vec::new();
    if !eligible.is_empty()
        && let Ok(templates) = w.core.templates().await
    {
        let catalog = Catalog::load(w.history.file());
        let defaults = bots::Settings::load(&*w.history.db()?).map_err(StoreError::from)?.default_models;
        options.extend(
            eligible
                .iter()
                .filter_map(|b| Candidate::resolve(b, &templates, &catalog, &defaults)),
        );
    }
    settings.reviewer_bots = Some(options);
    Ok(Json(settings))
}

async fn save(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
    Json(body): Json<Edit>,
) -> Result<Json<Settings>, ApiError> {
    let existing: &[String] = match &body {
        Edit::SessionCap(_)
        | Edit::DocumentReview(_)
        | Edit::Autonomy(_)
        | Edit::GuardedAutonomy(_)
        | Edit::ContextRotation(_) => &[],
        Edit::Effort(edit) if *edit == EffortPatch::default() => {
            return Err(Failure::Input("Provide a setting to update.").into());
        }
        Edit::Effort(_) => &[],
        Edit::Model(e) => &e.existing_agents,
        Edit::ReviewChoice(e) => &e.existing_agents,
        Edit::Auto(e) => &e.existing_agents,
        Edit::ToolReview(e) => &e.existing_agents,
        Edit::Reviewer(e) => &e.existing_agents,
        Edit::BotReviewer(e) => &e.existing_agents,
    };
    if !bots::valid_id(&bot) || existing.iter().any(|agent| !valid_name(agent)) {
        return Err(Failure::Input("Invalid bot or agent name.").into());
    }
    let reviewed_role = match &body {
        Edit::ToolReview(edit) if edit.expected_role.is_some() => {
            let role = edit.expected_role.as_ref().unwrap();
            if !edit.review_every_tool || role.bot != bot || bot != bot.to_ascii_lowercase()
                || crate::core::bot_folder_name(&bot).is_none() || !existing.is_empty()
            {
                return Err(ApiError::Conflict(ROLE_UNAVAILABLE));
            }
            role.validate(&w).await?;
            Some(role)
        }
        _ => None,
    };
    let changes_auto = matches!(&body, Edit::Auto(_));
    let _account_guard = if matches!(&body, Edit::Model(_)) {
        Some(crate::ai_accounts::MUTATION.lock().await)
    } else {
        None
    };
    let mut choice_patch: Option<TierPatch> = None;
    if let Edit::Model(edit) = &body {
        choice_patch = Some(match &edit.choice {
            serde_json::Value::Null => TierPatch::Inherit,
            serde_json::Value::Object(map) => {
                let tmpl = map.get("template").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty());
                let mdl = map.get("model").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty());
                let only_known_keys = map.keys().all(|k| k == "template" || k == "model");
                if !only_known_keys || (tmpl.is_none() && mdl.is_none()) {
                    return Err(Failure::Input("Choose a helper AI and model, or use the server settings.").into());
                }
                match (tmpl, mdl) {
                    (Some(template), Some(model)) => TierPatch::Set(Tier {
                        template: template.to_owned(),
                        model: model.to_owned(),
                    }),
                    (template, model) => TierPatch::Incomplete {
                        template: template.map(str::to_owned),
                        model: model.map(str::to_owned),
                    },
                }
            }
            _ => {
                return Err(Failure::Input("Choose a helper AI and model, or use the server settings.").into());
            }
        });
    }
    if let Edit::BotReviewer(edit) = &body
        && (edit.reviewer_bot_id == bot || !bots::valid_id(&edit.reviewer_bot_id))
    {
        return Err(Failure::Input("Choose another Claude bot on this workspace.").into());
    }
    let requires_templates = matches!(&body, Edit::BotReviewer(_))
        || matches!(choice_patch, Some(TierPatch::Set(_) | TierPatch::Incomplete { .. }))
        || matches!(&body, Edit::ReviewChoice(edit) if edit.review_choice.is_some());
    let optional_templates = matches!(&body, Edit::Effort(edit) if edit.needs_validation())
        || matches!(&body, Edit::Model(edit) if matches!(edit.helper_reasoning_effort, Some(Some(_))));
    let templates = if requires_templates {
        w.core.templates().await?
    } else if optional_templates {
        w.core.templates().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let (patch, effort_patch) = match &body {
        Edit::Effort(edit) => (AgentSettingsPatch::default(), edit.clone()),
        Edit::Autonomy(edit) => (
            AgentSettingsPatch {
                autonomy: Some(edit.autonomy.name().to_owned()),
                ..Default::default()
            },
            EffortPatch::default(),
        ),
        Edit::GuardedAutonomy(edit) => (
            AgentSettingsPatch {
                autonomy: Some(match edit.change_autonomy {
                    AutonomyChange::Inherit => "inherit".to_owned(),
                    AutonomyChange::Set(level) => level.name().to_owned(),
                }),
                ..Default::default()
            },
            EffortPatch::default(),
        ),
        Edit::DocumentReview(edit) => (
            AgentSettingsPatch {
                document_read_only: Some(edit.document_read_only),
                ..Default::default()
            },
            EffortPatch::default(),
        ),
        Edit::SessionCap(edit) => (
            AgentSettingsPatch {
                session_cap_cents: Some(SessionCapValue::Cents(edit.session_cap_cents)),
                ..Default::default()
            },
            EffortPatch::default(),
        ),
        Edit::ToolReview(edit) => (
            AgentSettingsPatch {
                review_every_tool: Some(edit.review_every_tool),
                auto_mode: Some(!edit.review_every_tool),
                ..Default::default()
            },
            EffortPatch::default(),
        ),
        Edit::Model(edit) => (
            AgentSettingsPatch {
                choice: choice_patch,
                ..Default::default()
            },
            EffortPatch {
                helper_reasoning_effort: edit.helper_reasoning_effort.clone(),
                ..Default::default()
            },
        ),
        Edit::ReviewChoice(edit) => (
            AgentSettingsPatch {
                review_choice: Some(
                    edit.review_choice
                        .clone()
                        .map_or(TierPatch::Inherit, TierPatch::Set),
                ),
                ..Default::default()
            },
            EffortPatch::default(),
        ),
        Edit::Reviewer(edit) => (
            AgentSettingsPatch {
                command_reviewer: Some(edit.command_reviewer.name().to_owned()),
                ..Default::default()
            },
            EffortPatch::default(),
        ),
        Edit::BotReviewer(edit) => (
            AgentSettingsPatch {
                reviewer_bot_id: Some(Some(edit.reviewer_bot_id.clone())),
                ..Default::default()
            },
            EffortPatch::default(),
        ),
        Edit::Auto(edit) => (
            AgentSettingsPatch {
                auto_mode: Some(edit.auto_mode),
                ..Default::default()
            },
            EffortPatch::default(),
        ),
        Edit::ContextRotation(edit) => (
            AgentSettingsPatch {
                context_rotation_tokens: Some(
                    edit.context_rotation_tokens
                        .map_or(ContextRotationValue::Inherit, ContextRotationValue::Tokens),
                ),
                ..Default::default()
            },
            EffortPatch::default(),
        ),
    };
    let result = {
        let mut db = w.history.db()?;
        let tx = db.transaction().map_err(StoreError::from)?;
        if let Edit::GuardedAutonomy(edit) = &body {
            let current = for_bot(&tx, &bot).map_err(StoreError::from)?;
            if current.autonomy != edit.expected_autonomy {
                return Err(ApiError::Conflict("Autonomy changed since this action was prepared."));
            }
        }
        if let Edit::ToolReview(edit) = &body {
            let current = ReviewedRole::load(&tx, &bot).map_err(StoreError::from)?;
            if current.as_ref().is_some_and(|role| !edit.review_every_tool
                || reviewed_role.is_some_and(|wanted| wanted != role))
            {
                return Err(ApiError::Conflict("This bot keeps its approved per-tool review policy."));
            }
            if let Some(role) = reviewed_role {
                if bots::one(&tx, &bot).map_err(StoreError::from)?
                    .is_some_and(|existing| existing.template != role.template)
                {
                    return Err(ApiError::Conflict(ROLE_UNAVAILABLE));
                }
                role.save(&tx)?;
            }
        }
        let validated = validate_settings_patch_with_context(
            &tx,
            &bot,
            &patch,
            false,
            &templates,
            Some(w.history.file()),
        )
        .map_err(StoreError::from)?
        .map_err(PatchError::into_api_error)?;
        if effort_patch != EffortPatch::default() {
            effort_patch
                .validate_with_helper(&tx, &bot, None, None, validated.choice_override(), &templates)
                .map_err(StoreError::from)?
                .map_err(|msg| Failure::Rejected("invalid_params".into(), msg))?;
        }
        apply_validated_settings_patch_tx(&tx, &bot, &validated, crate::history::now())
            .map_err(StoreError::from)?;
        if effort_patch != EffortPatch::default() {
            effort_patch.save(&tx, &bot).map_err(StoreError::from)?;
        }
        for agent in existing {
            tx.execute(
                "UPDATE journal SET parent_bot_id=?1 WHERE parent_bot_id IS NULL
                        AND launch_key IS NOT NULL AND agent=?2",
                params![bot, agent],
            )
            .map_err(StoreError::from)?;
        }
        let saved = for_bot(&tx, &bot).map_err(StoreError::from)?;
        tx.commit().map_err(StoreError::from)?;
        saved
    };
    if changes_auto { crate::codex_agent::stream::apply_saved_reviewer(&w.history, &bot).await; }
    if matches!(&body, Edit::Auto(edit) if edit.auto_mode) {
        end_session_stuck_without_auto(&w, &bot).await;
    }
    // A running session keeps the rules it read when it started: the bot is told the new ones now.
    if matches!(&body, Edit::Autonomy(_) | Edit::GuardedAutonomy(_)) {
        bots::autonomy_changed(&w, &bot, result.effective_autonomy())?;
    }
    choices(&w, &bot, result).await
}

/// Auto mode was turned on while the bot's session, started without it, sits at a permission prompt. A
/// session keeps the sandbox it started with and that prompt would wait for the person for ever, so the
/// session ends here and the bot's next message starts one in Auto. A session that is working is left alone.
pub(crate) async fn end_session_stuck_without_auto(w: &Workspace, bot: &str) {
    let Some(bot) = w.history.db().ok().and_then(|db| bots::one(&db, bot).ok().flatten()) else {
        return;
    };
    let Ok(bots::desk::Sessions { core_id, mut agents, .. }) = bots::desk::sessions_of(w, &bot).await else {
        return;
    };
    let Some(index) = bots::desk::agent_of(&w.history, &core_id, &agents, &bot) else {
        return;
    };
    let agent = agents.swap_remove(index);
    let at_prompt = if agent.is_holder() {
        // It has no screen to report a prompt from. Its permission prompts are the open approvals.
        agent.launch_key().is_some_and(|key| w.approvals.waits_on(key).unwrap_or(false))
    } else {
        agent
            .status
            .as_ref()
            .is_some_and(|status| status.state == "blocked" && status.kind.as_deref() == Some("permission"))
    };
    let without_auto = agent.launch_key().is_some_and(|key| {
        w.history.db().ok().is_some_and(|db| {
            db.query_row("SELECT launch_auto FROM journal WHERE launch_key=?1", [key], |row| {
                row.get::<_, Option<bool>>(0)
            })
            .ok()
            .flatten()
                == Some(false)
        })
    });
    if at_prompt && without_auto && w.end_agent(&agent).await.is_ok() {
        // SwarmHub ended it, not the person: its open hand-offs are given back on its next turn.
        bots::ended_at_prompt(w, &agent);
    }
}

pub(crate) const AUTO_ENV: &str = "SWARMHUB_PROJECT_AUTO";

/// Value for patching `bot_agent_settings.context_rotation_tokens`: either reset to inherit the
/// workspace default or set a bounded positive token ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextRotationValue {
    Inherit,
    Tokens(i64),
}

/// Value for patching a bot's helper or review-helper `(template, model)` pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TierPatch {
    Inherit,
    Set(Tier),
    Incomplete {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        template: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

/// Value for patching `bot_agent_settings.session_cap_cents`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SessionCapValue {
    Clear,
    Cents(i64),
}

/// Shared validation error for both the HTTP settings route and admin CLI/MCP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PatchError {
    pub conflict: bool,
    pub message: String,
}

impl PatchError {
    fn input(message: impl Into<String>) -> Self {
        Self { conflict: false, message: message.into() }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self { conflict: true, message: message.into() }
    }

    fn into_api_error(self) -> ApiError {
        let kind = if self.conflict { "blocked" } else { "invalid_params" };
        Failure::Rejected(kind.into(), self.message).into()
    }
}

/// Partial update to `bot_agent_settings` fields shared between HTTP route and admin CLI/MCP.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct AgentSettingsPatch {
    pub autonomy: Option<String>,
    pub auto_mode: Option<bool>,
    pub review_every_tool: Option<bool>,
    pub document_read_only: Option<bool>,
    pub context_rotation_tokens: Option<ContextRotationValue>,
    pub choice: Option<TierPatch>,
    pub review_choice: Option<TierPatch>,
    pub command_reviewer: Option<String>,
    pub reviewer_bot_id: Option<Option<String>>,
    pub session_cap_cents: Option<SessionCapValue>,
}

impl AgentSettingsPatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.autonomy.is_none()
            && self.auto_mode.is_none()
            && self.review_every_tool.is_none()
            && self.document_read_only.is_none()
            && self.context_rotation_tokens.is_none()
            && self.choice.is_none()
            && self.review_choice.is_none()
            && self.command_reviewer.is_none()
            && self.reviewer_bot_id.is_none()
            && self.session_cap_cents.is_none()
    }

    pub(crate) fn needs_templates(&self) -> bool {
        self.choice.is_some()
            || self.review_choice.is_some()
            || matches!(self.reviewer_bot_id, Some(Some(_)))
    }
}

#[derive(Debug)]
pub(crate) struct ValidatedAgentSettingsPatch {
    autonomy: Option<Option<Autonomy>>,
    update_auto_or_review: bool,
    next_auto: bool,
    next_review: bool,
    auto_changed: bool,
    document_read_only: Option<bool>,
    context_rotation_tokens: Option<Option<i64>>,
    choice: Option<Option<Tier>>,
    review_choice: Option<Option<Tier>>,
    reviewer_update: Option<(crate::command_reviewer::Model, Option<String>)>,
    session_cap_cents: Option<Option<i64>>,
    prev_effective_autonomy: Autonomy,
    has_changes: bool,
}

impl ValidatedAgentSettingsPatch {
    /// Helper choice change in this validated patch (`None` = unchanged, `Some(None)` = inherit, `Some(Some(tier))` = set).
    pub(crate) fn choice_override(&self) -> Option<Option<&Tier>> {
        self.choice.as_ref().map(|opt| opt.as_ref())
    }
}

fn format_valid_templates(catalog: &Catalog, templates: &[crate::core::Template]) -> String {
    let helper_names = catalog.valid_helper_template_names(templates);
    let names = if helper_names.is_empty() {
        catalog.valid_template_names(templates)
    } else {
        helper_names
    };
    if names.is_empty() {
        "No usable templates are available on this server.".into()
    } else {
        format!("Valid templates: {}.", names.join(", "))
    }
}

fn validate_tier_patch(
    role: &str,
    field_prefix: &str,
    patch: &TierPatch,
    templates: &[crate::core::Template],
    catalog: &Catalog,
    journal: Option<&std::path::Path>,
) -> Result<Option<Tier>, PatchError> {
    match patch {
        TierPatch::Inherit => Ok(None),
        TierPatch::Incomplete { template, .. } => {
            let mut msg = format!(
                "Specify both {field_prefix}_template and {field_prefix}_model (or set both to inherit/null). {}",
                format_valid_templates(catalog, templates)
            );
            if let Some(t) = template.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && let Some(tmpl) = bots::desk::configured_template(t, templates, catalog)
            {
                let models = catalog.known_model_ids(journal, tmpl);
                if !models.is_empty() {
                    msg.push_str(&format!(" Valid models for {}: {}.", tmpl.name, models.join(", ")));
                }
            }
            Err(PatchError::input(msg))
        }
        TierPatch::Set(tier) => {
            let trimmed = Tier {
                template: tier.template.trim().to_owned(),
                model: tier.model.trim().to_owned(),
            };
            match helpers::fit(templates, catalog, &trimmed) {
                Ok(_) => Ok(Some(trimmed)),
                Err(helpers::Unfit::Template) => Err(PatchError::input(format!(
                    "This {role} AI template ({:?}) cannot be started on this server. {}",
                    trimmed.template,
                    format_valid_templates(catalog, templates)
                ))),
                Err(helpers::Unfit::Model) => {
                    let known = templates
                        .iter()
                        .find(|t| t.name == trimmed.template)
                        .map(|t| catalog.known_model_ids(journal, t))
                        .unwrap_or_default();
                    let choices = if known.is_empty() {
                        String::new()
                    } else {
                        format!(" Valid models for {}: {}.", trimmed.template, known.join(", "))
                    };
                    Err(PatchError::input(format!(
                        "This {role} model ({:?}) is not valid for template {:?}.{choices}",
                        trimmed.model, trimmed.template
                    )))
                }
            }
        }
    }
}

/// Validates an [`AgentSettingsPatch`] against the single canonical set of invariants shared by
/// both the HTTP `/api/bot-agent-settings/{bot}` route and admin CLI/MCP, performing zero DB writes.
pub(crate) fn validate_settings_patch_with_context(
    db: &Connection,
    bot_id: &str,
    patch: &AgentSettingsPatch,
    is_bot_actor: bool,
    templates: &[crate::core::Template],
    journal_path: Option<&std::path::Path>,
) -> rusqlite::Result<Result<ValidatedAgentSettingsPatch, PatchError>> {
    let db_path = db.path().filter(|p| !p.is_empty()).map(std::path::Path::new);
    let journal = journal_path.or(db_path);
    let catalog = journal.map(Catalog::load).unwrap_or_default();
    let current = for_bot(db, bot_id)?;

    let autonomy = match patch.autonomy.as_deref() {
        None => None,
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "careful" => Some(Some(Autonomy::Careful)),
            "balanced" => Some(Some(Autonomy::Balanced)),
            "full" => Some(Some(Autonomy::Full)),
            "inherit" => Some(None),
            _ => {
                return Ok(Err(PatchError::input(
                    "Autonomy must be one of: careful, balanced, full, inherit.",
                )));
            }
        },
    };
    let context_rotation_tokens = match patch.context_rotation_tokens {
        None => None,
        Some(ContextRotationValue::Inherit) => Some(None),
        Some(ContextRotationValue::Tokens(tokens)) => {
            if !(MIN_CONTEXT_ROTATION_TOKENS..=MAX_CONTEXT_ROTATION_TOKENS).contains(&tokens) {
                return Ok(Err(PatchError::input(
                    "Enter a context rotation limit between 10,000 and 300,000 tokens, or inherit.",
                )));
            }
            Some(Some(tokens))
        }
    };
    if patch.document_read_only == Some(false) && current.document_read_only {
        return Ok(Err(PatchError::input(
            "This role keeps read-only document access.",
        )));
    }
    if patch.review_every_tool == Some(false) && current.reviewed_role.is_some() {
        return Ok(Err(PatchError::conflict(
            "This bot keeps its approved per-tool review policy.",
        )));
    }
    let update_auto_or_review = patch.auto_mode.is_some() || patch.review_every_tool.is_some();
    let next_review = patch.review_every_tool.unwrap_or(current.review_every_tool);
    let next_auto = match (patch.auto_mode, patch.review_every_tool) {
        (Some(auto_mode), _) => auto_mode,
        (None, Some(true)) => false,
        (None, Some(false)) | (None, None) => current.auto_mode,
    };
    if next_review && next_auto {
        return Ok(Err(PatchError::conflict(
            "Turn off review for every tool before enabling Auto mode.",
        )));
    }

    let choice = match &patch.choice {
        None => None,
        Some(tier_patch) => match validate_tier_patch("helper", "helper", tier_patch, templates, &catalog, journal) {
            Ok(val) => Some(val),
            Err(err) => return Ok(Err(err)),
        },
    };
    let review_choice = match &patch.review_choice {
        None => None,
        Some(tier_patch) => match validate_tier_patch("reviewer", "helper_review", tier_patch, templates, &catalog, journal) {
            Ok(val) => Some(val),
            Err(err) => return Ok(Err(err)),
        },
    };

    let parsed_command_reviewer = match patch.command_reviewer.as_deref() {
        None => None,
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "inherit" | "none" => Some(crate::command_reviewer::Model::Off),
            "haiku" => Some(crate::command_reviewer::Model::Haiku),
            "sonnet" => Some(crate::command_reviewer::Model::Sonnet),
            "opus" => Some(crate::command_reviewer::Model::Opus),
            _ => {
                return Ok(Err(PatchError::input(
                    "Command reviewer must be one of: off, haiku, sonnet, opus, inherit.",
                )));
            }
        },
    };
    let reviewer_update = match (parsed_command_reviewer, &patch.reviewer_bot_id) {
        (Some(model), Some(Some(_))) if model != crate::command_reviewer::Model::Off => {
            return Ok(Err(PatchError::input(
                "Specify either command_reviewer (off, haiku, sonnet, opus) or reviewer_bot_id, not both.",
            )));
        }
        (_, Some(Some(query))) => {
            let defaults = bots::Settings::load(db)?.default_models;
            let all_bots = bots::all(db)?;
            let eligible: Vec<Candidate> = all_bots
                .iter()
                .filter(|b| b.id != bot_id)
                .filter_map(|b| Candidate::resolve(b, templates, &catalog, &defaults))
                .collect();
            let resolved = match bots::admin::resolve_bot(db, query)? {
                Ok(b) => Some(b),
                Err(_) => None,
            };
            let valid_target = resolved
                .filter(|b| b.id != bot_id)
                .and_then(|b| {
                    Candidate::resolve(&b, templates, &catalog, &defaults).map(|_| b.id)
                });
            let Some(reviewer_id) = valid_target else {
                let choices = if eligible.is_empty() {
                    " No eligible reviewer bots are available on this workspace.".to_owned()
                } else {
                    let list: Vec<String> = eligible
                        .iter()
                        .map(|c| format!("{} ({})", c.name, c.id))
                        .collect();
                    format!(" Valid reviewer bots: {}.", list.join(", "))
                };
                return Ok(Err(PatchError::input(format!(
                    "This bot ({query:?}) is unavailable as a command reviewer on this workspace.{choices}"
                ))));
            };
            Some((crate::command_reviewer::Model::Off, Some(reviewer_id)))
        }
        (Some(model), _) => Some((model, None)),
        (None, Some(None)) => Some((current.command_reviewer, None)),
        (None, None) => None,
    };

    let session_cap_cents = match patch.session_cap_cents {
        None => None,
        Some(SessionCapValue::Cents(cents)) => {
            if !(MIN_SESSION_CAP_CENTS..=MAX_SESSION_CAP_CENTS).contains(&cents) {
                return Ok(Err(PatchError::input(format!(
                    "Enter a positive session limit in US cents ({MIN_SESSION_CAP_CENTS} to {MAX_SESSION_CAP_CENTS})."
                ))));
            }
            if is_bot_actor && current.session_cap_cents.is_some_and(|existing| cents > existing) {
                return Ok(Err(PatchError::conflict(
                    "Only the person can raise or clear an existing session cap.",
                )));
            }
            Some(Some(cents))
        }
        Some(SessionCapValue::Clear) => {
            if is_bot_actor && current.session_cap_cents.is_some() {
                return Ok(Err(PatchError::conflict(
                    "Only the person can raise or clear an existing session cap.",
                )));
            }
            Some(None)
        }
    };

    let auto_changed = next_auto != current.auto_mode || next_review != current.review_every_tool;
    Ok(Ok(ValidatedAgentSettingsPatch {
        autonomy,
        update_auto_or_review,
        next_auto,
        next_review,
        auto_changed,
        document_read_only: patch.document_read_only,
        context_rotation_tokens,
        choice,
        review_choice,
        reviewer_update,
        session_cap_cents,
        prev_effective_autonomy: current.effective_autonomy(),
        has_changes: !patch.is_empty(),
    }))
}

/// Applies a validated patch to `bot_agent_settings` inside any SQLite transaction or connection.
fn apply_validated_settings_patch_tx(
    db: &Connection,
    bot_id: &str,
    validated: &ValidatedAgentSettingsPatch,
    now_ms: i64,
) -> rusqlite::Result<()> {
    if !validated.has_changes {
        return Ok(());
    }
    db.execute(
        "INSERT OR IGNORE INTO bot_agent_settings(bot, auto_mode) VALUES(?1, 1)",
        [bot_id],
    )?;
    if let Some(autonomy) = validated.autonomy {
        db.execute(
            "UPDATE bot_agent_settings SET autonomy = ?2 WHERE bot = ?1",
            params![bot_id, autonomy.map(Autonomy::name)],
        )?;
    }
    if validated.document_read_only == Some(true) {
        db.execute(
            "UPDATE bot_agent_settings SET document_read_only = 1 WHERE bot = ?1",
            [bot_id],
        )?;
    }
    if let Some(tokens) = validated.context_rotation_tokens {
        db.execute(
            "UPDATE bot_agent_settings SET context_rotation_tokens = ?2 WHERE bot = ?1",
            params![bot_id, tokens],
        )?;
    }
    if let Some(choice) = &validated.choice {
        db.execute(
            "UPDATE bot_agent_settings SET helper_template = ?2, helper_model = ?3 WHERE bot = ?1",
            params![
                bot_id,
                choice.as_ref().map(|c| &c.template),
                choice.as_ref().map(|c| &c.model)
            ],
        )?;
    }
    if let Some(review_choice) = &validated.review_choice {
        db.execute(
            "UPDATE bot_agent_settings SET helper_review_template = ?2, helper_review_model = ?3 WHERE bot = ?1",
            params![
                bot_id,
                review_choice.as_ref().map(|c| &c.template),
                review_choice.as_ref().map(|c| &c.model)
            ],
        )?;
    }
    if let Some((model, reviewer_bot_id)) = &validated.reviewer_update {
        db.execute(
            "UPDATE bot_agent_settings SET command_reviewer = ?2, reviewer_bot_id = ?3 WHERE bot = ?1",
            params![bot_id, model.name(), reviewer_bot_id.as_deref()],
        )?;
    }
    if let Some(cap) = validated.session_cap_cents {
        db.execute(
            "UPDATE bot_agent_settings SET session_cap_cents = ?2 WHERE bot = ?1",
            params![bot_id, cap],
        )?;
    }
    if validated.update_auto_or_review {
        db.execute(
            "UPDATE bot_agent_settings
             SET review_every_tool = ?2,
                 auto_mode = ?3,
                 auto_changed_ms = CASE WHEN ?4 THEN ?5 ELSE auto_changed_ms END
             WHERE bot = ?1",
            params![
                bot_id,
                validated.next_review,
                validated.next_auto,
                validated.auto_changed,
                now_ms
            ],
        )?;
    }
    Ok(())
}

/// Applies a previously validated [`ValidatedAgentSettingsPatch`] inside an active bot transaction,
/// preserving every untouched column in `bot_agent_settings`.
pub(crate) fn apply_validated_settings_patch(
    ctx: &bots::Ctx<'_>,
    target: &bots::Bot,
    validated: &ValidatedAgentSettingsPatch,
) -> rusqlite::Result<Settings> {
    if !validated.has_changes {
        return for_bot(ctx.db, &target.id);
    }
    apply_validated_settings_patch_tx(ctx.db, &target.id, validated, ctx.now)?;
    let saved = for_bot(ctx.db, &target.id)?;
    if saved.effective_autonomy() != validated.prev_effective_autonomy {
        let policy = EffectivePolicy::load(ctx.db, &target.id)?;
        bots::rules::post(
            ctx,
            bots::rules::Post {
                bot: &target.id,
                text: &bots::notes::autonomy_changed(policy),
                cause: "notice",
                deferred: true,
                ..bots::rules::Post::default()
            },
        )?;
    }
    Ok(saved)
}
pub(crate) fn project_auto() -> bool {
    std::env::var(AUTO_ENV).as_deref() == Ok("1")
}

pub(crate) fn auto_writable_dirs() -> Vec<std::path::PathBuf> {
    auto_writable_dirs_from(
        std::env::var_os(crate::helpers::SPOOL_ENV),
        std::env::var_os("SWARMHUB_RESULTS"),
    )
}

pub(crate) fn auto_writable_dirs_from(
    spool: Option<std::ffi::OsString>,
    results: Option<std::ffi::OsString>,
) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    for value in [spool, results].into_iter().flatten() {
        let path = std::path::PathBuf::from(value);
        if path.is_absolute()
            && path
                .to_str()
                .is_some_and(|s| !s.chars().any(char::is_control))
            && std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir())
            && !dirs.contains(&path)
        {
            dirs.push(path);
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_and_delivery_require_the_same_durable_reviewed_role() {
        let db = Connection::open_in_memory().unwrap();
        crate::history::migrate(&db, Some("UTC")).unwrap();
        let id = "10000000-0000-4000-8000-000000000001";
        let role = ReviewedRole { core: "core".into(), bot: id.into(), template: "reviewed".into(),
            program: "claude".into(), command_sha256: "a".repeat(64) };
        let mut wanted = bots::Registration { id: id.into(), name: Some("Approved".into()),
            agent_name: Some("approved-agent".into()), template: Some(role.template.clone()),
            expected_tool_review: true, ..Default::default() };
        db.execute("INSERT INTO bot_agent_settings(bot,review_every_tool,auto_mode) VALUES(?1,1,0)", [id]).unwrap();
        assert!(bots::register(&db, &wanted, 1).unwrap().is_err());
        role.save(&db).unwrap();
        role.save(&db).unwrap();
        assert_eq!(for_bot(&db, id).unwrap().reviewed_role, Some(role.clone()));
        wanted.verified_role = Some(ReviewedRole { core: "stale".into(), ..role.clone() });
        assert!(bots::register(&db, &wanted, 1).unwrap().is_err());
        wanted.verified_role = Some(role.clone());
        wanted.template = Some("codex".into());
        assert!(bots::register(&db, &wanted, 1).unwrap().is_err());
        wanted.template = Some(role.template.clone());
        assert!(bots::register(&db, &wanted, 1).unwrap().is_ok());

        let mut view = serde_json::json!({"address":"t1","created_ms":42,"name":"approved-agent",
            "template":"reviewed","state":"live","labels":{"swarmhub.launch":"key"}});
        let terminal = |view: &serde_json::Value| serde_json::from_value::<crate::core::Terminal>(view.clone()).unwrap();
        assert!(delivery_policy(&db, &terminal(&view), Some("core"), Some(id)).is_err());
        db.execute("INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,launch_key,parent_bot_id,launch_tool_review,launch_auto)
                    VALUES('core','t1',42,'approved-agent','task','sent','',1,'key',?1,0,0)", [id]).unwrap();
        view["labels"][crate::core::REVIEWED_LABEL] = serde_json::json!(role.command_sha256);
        assert!(delivery_policy(&db, &terminal(&view), Some("core"), Some(id)).is_err());
        db.execute("UPDATE journal SET launch_tool_review=1 WHERE launch_key='key'", []).unwrap();
        let agent = terminal(&view);
        assert_eq!(delivery_policy(&db, &agent, Some("core"), Some(id)).unwrap(), Some(role));
        assert!(delivery_policy(&db, &agent, Some("restarted"), Some(id)).is_err());
        assert!(delivery_policy(&db, &agent, Some("core"), Some("different-bot")).is_err());
        view["created_ms"] = serde_json::json!(43);
        assert!(delivery_policy(&db, &terminal(&view), Some("core"), Some(id)).is_err());
    }

    #[test]
    fn auto_mode_is_on_until_the_person_turns_it_off() {
        let (_dir, history) = crate::bots::testing::journal(&["Doc", "Infra", "Legal", "Strict"]);
        let db = history.db().unwrap();
        let id = crate::bots::testing::id_of;
        // No saved row, and a launch nobody owns.
        assert!(for_bot(&db, &id("Doc")).unwrap().auto_mode);
        assert!(Settings::default().auto_mode);

        // What a workspace held before Auto became the default: rows first written by another
        // setting (a move between servers saves review_every_tool=0) started with Auto off.
        db.execute("INSERT INTO bot_agent_settings(bot,auto_mode,review_every_tool) VALUES(?1,0,0)", [id("Infra")]).unwrap();
        db.execute("INSERT INTO bot_agent_settings(bot,auto_mode,document_read_only) VALUES(?1,0,1)", [id("Legal")]).unwrap();
        db.execute("INSERT INTO bot_agent_settings(bot,auto_mode,review_every_tool) VALUES(?1,0,1)", [id("Strict")]).unwrap();
        db.execute_batch(&include_str!("migrate-auto-default.sql").replace("BEGIN IMMEDIATE;", "").replace("COMMIT;", "")).unwrap();
        let infra = for_bot(&db, &id("Infra")).unwrap();
        assert!(infra.auto_mode && infra.auto_changed_ms.is_some());
        // The two stricter roles keep their choice.
        assert!(!for_bot(&db, &id("Legal")).unwrap().auto_mode);
        assert!(!for_bot(&db, &id("Strict")).unwrap().auto_mode);

        // Afterwards the person's Off stays off.
        db.execute("UPDATE bot_agent_settings SET auto_mode=0 WHERE bot=?1", [id("Infra")]).unwrap();
        assert!(!for_bot(&db, &id("Infra")).unwrap().auto_mode);
    }

    #[test]
    fn codex_effort_migration_preserves_rows_and_replays_safely() {
        let db = Connection::open_in_memory().unwrap();
        for script in crate::history::migrations().iter().take(173) {
            db.execute_batch(script).unwrap();
        }
        db.execute_batch("INSERT INTO bot_agent_settings(bot,auto_mode,helper_template,helper_model)
            VALUES('old',0,'codex','model')").unwrap();
        crate::history::migrate(&db, Some("UTC")).unwrap();
        let original = for_bot(&db, "old").unwrap();
        assert!(original.reasoning_effort.is_none() && original.helper_reasoning_effort.is_none());
        for column in ["reasoning_effort", "helper_reasoning_effort"] {
            for bad in ["", "-x", "a b", "a=b", "high\"", "🦀", &"x".repeat(65)] {
                assert!(db.execute(&format!("UPDATE bot_agent_settings SET {column}=?1"), [bad]).is_err());
            }
        }
        db.execute_batch("UPDATE bot_agent_settings SET reasoning_effort='future-v2',helper_reasoning_effort='none';
            PRAGMA user_version=173;").unwrap();
        crate::history::migrate(&db, Some("UTC")).unwrap();
        let updated = for_bot(&db, "old").unwrap();
        assert!(!updated.auto_mode);
        assert_eq!(updated.choice, original.choice);
        assert_eq!(updated.reasoning_effort.unwrap().as_str(), "future-v2");
        assert_eq!(updated.helper_reasoning_effort.unwrap().as_str(), "none");
    }

    #[test]
    fn codex_effort_is_scoped_to_the_launch_owner_and_runtime() {
        let (_dir, history) = bots::testing::journal(&["Main", "Other"]);
        let main = bots::testing::session(&history, "Main", "t1");
        let other = bots::testing::session(&history, "Other", "t2");
        let (mut template, catalog) = bots::testing::codex_catalog(&history);
        let db = history.db().unwrap();
        db.execute_batch("INSERT INTO bot_agent_settings(bot,reasoning_effort,helper_reasoning_effort)
            VALUES('main-id','persistent','minimal')").unwrap();
        let saved = for_launch(&db, &main).unwrap();
        let adaptive = Some(crate::fast_desk::EffortHint::Low);
        assert_eq!(saved.launch_effort(&catalog, &template, None, adaptive), Some("persistent"));
        assert_eq!(for_launch(&db, &other).unwrap().launch_effort(&catalog, &template, None, adaptive), Some("low"));
        for command in ["run-antigravity", "run-claude", "run-opencode mini"] {
            template.command = format!("/usr/bin/swarmhub-herdr {command}");
            assert_eq!(saved.launch_effort(&catalog, &template, None, None), None);
        }
    }

    #[test]
    fn reviewer_migration_preserves_existing_helper_settings_and_requires_a_pair() {
        let db = Connection::open_in_memory().unwrap();
        for script in crate::history::migrations().iter().take(136) {
            db.execute_batch(script).unwrap();
        }
        db.execute(
            "INSERT INTO bot_agent_settings(bot,helper_template,helper_model) VALUES('bot','codex','gpt-5.4')",
            [],
        ).unwrap();
        crate::history::migrate(&db, Some("UTC")).unwrap();
        let row: (String, String, Option<String>, Option<String>) = db.query_row(
            "SELECT helper_template,helper_model,helper_review_template,helper_review_model FROM bot_agent_settings",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).unwrap();
        assert_eq!(row, ("codex".into(), "gpt-5.4".into(), None, None));
        for column in ["helper_review_template", "helper_review_model"] {
            assert!(db.execute(&format!("UPDATE bot_agent_settings SET {column}='value'"), []).is_err());
        }
    }

    #[test]
    fn guidance_policy_round_trip_and_guards() {
        let (_scratch, history) = bots::testing::journal(&["Jarvis", "RunStage"]);
        let main = bots::testing::bot(&history, "Jarvis");
        let bot = bots::testing::bot(&history, "RunStage");
        bots::write(&history, |ctx| {
            let edit = || PolicyEdit {
                internal_spend_cap: Some("1.00".into()),
                internal_spend_scope: Some(vec!["runstage_prod:usr_runstage_dogfood".into()]),
                ephemeral_tokens: Some(true),
                deploy: Some(vec!["ovh".into()]),
                ..Default::default()
            };
            assert!(EffectivePolicy::update(ctx, &bot, Some(&main), edit())?.is_err());
            assert!(EffectivePolicy::update(ctx, &bot, Some(&bot), edit())?.is_err());
            let saved = EffectivePolicy::update(ctx, &bot, None, edit())?.unwrap();
            assert_eq!(EffectivePolicy::load(ctx.db, &bot.id)?, saved);
            assert_eq!(saved.internal_spend_cap_usd, 1.0);
            let raise_scope = PolicyEdit { internal_spend_scope: Some(vec!["different".into()]), ..Default::default() };
            assert!(EffectivePolicy::update(ctx, &bot, Some(&main), raise_scope)?.is_err());
            let brakes = PolicyEdit { hard_brakes: Some(vec![]), ..Default::default() };
            assert!(EffectivePolicy::update(ctx, &bot, Some(&main), brakes)?.is_err());
            let lines: i64 = ctx.db.query_row("SELECT count(*) FROM bot_history WHERE code='effective_policy'", [], |row| row.get(0))?;
            assert_eq!(lines, 1);
            Ok(())
        }).unwrap();
    }

    #[tokio::test]
    async fn bot_settings_and_helper_policy_round_trip_and_validate() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use serde_json::json;

        let (scratch, history) = crate::bots::testing::journal(&["Jarvis"]);
        let bot_id = crate::bots::testing::id_of("Jarvis");

        // Default is None (inherit workspace default).
        assert_eq!(for_bot(&history.db().unwrap(), &bot_id).unwrap().context_rotation_tokens, None);
        assert_eq!(Settings::default().context_rotation_tokens, None);

        // DB CHECK constraint enforces >= 10000 when non-NULL.
        assert!(
            history
                .db()
                .unwrap()
                .execute(
                    "INSERT INTO bot_agent_settings(bot,context_rotation_tokens,auto_mode) VALUES(?1,9999,1)",
                    [&bot_id],
                )
                .is_err()
        );

        let core_socket = scratch.path().join("core.sock");
        let core_listener = tokio::net::UnixListener::bind(&core_socket).unwrap();
        let core = tokio::spawn(async move {
            while let Ok((mut stream, _)) = core_listener.accept().await {
                let mut line = String::new();
                BufReader::new(&mut stream).read_line(&mut line).await.unwrap();
                let call: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(call["method"], "templates.list");
                let response = json!({
                    "jsonrpc": "2.0", "id": call["id"],
                    "result": {"templates": [{"name": "offline", "description": "Unavailable", "error": "missing"},
                        {"name":"codex","description":"Codex","command":"/usr/bin/swarmhub-herdr run-codex"},
                        {"name": "claude", "description": "Claude", "command": "/usr/bin/swarmhub-herdr run-claude"}]}
                });
                stream.write_all(format!("{response}\n").as_bytes()).await.unwrap();
            }
        });
        let w = Workspace {
            core: crate::core::Core(core_socket),
            history: history.clone(),
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "test-token".into(),
        };
        let sock = scratch.path().join("settings-api.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, helpers::routes().with_state(w)).await.unwrap();
        });
        let client = reqwest::Client::builder()
            .unix_socket(sock)
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let url = format!("http://localhost/api/bot-agent-settings/{bot_id}");
        async fn parse_json(res: reqwest::Response) -> serde_json::Value {
            let bytes = res.bytes().await.unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }
        async fn post_json(
            client: &reqwest::Client,
            url: &str,
            body: serde_json::Value,
        ) -> reqwest::Response {
            client
                .post(url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string())
                .send()
                .await
                .unwrap()
        }

        // GET default returns null.
        let initial = parse_json(client.get(&url).send().await.unwrap()).await;
        assert_eq!(initial["context_rotation_tokens"], serde_json::Value::Null);

        assert_eq!(initial["supports_reasoning_effort"], true);
        assert_eq!(initial.get("reasoning_effort"), Some(&json!(null)));
        std::fs::write(history.file().with_file_name("runtime-catalog.json"), r#"{
            "codex":{"harness":"Codex","models":[
                {"id":"a","label":"A","provider":"OpenAI","supported_efforts":["low","persistent"],"default_effort":"low"},
                {"id":"b","label":"B","provider":"OpenAI","supported_efforts":["low","ultra"]}]}
        }"#).unwrap();
        // A bot with no template uses Core's first usable template, even before its first session.
        history.db().unwrap().execute("UPDATE bots SET template='',model='' WHERE id=?1", [&bot_id]).unwrap();
        for body in [json!({"reasoning_effort":"ultra"}), json!({"helper_reasoning_effort":"ultra"})] {
            assert_eq!(post_json(&client, &url, body).await.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        }
        let inherited = post_json(&client, &url, json!({"reasoning_effort":"persistent"})).await;
        assert_eq!(inherited.status(), reqwest::StatusCode::OK);
        history.db().unwrap().execute("UPDATE bots SET model='b' WHERE id=?1", [&bot_id]).unwrap();
        assert_eq!(post_json(&client, &url, json!({"reasoning_effort":"persistent"})).await.status(),
            reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        history.db().unwrap().execute("UPDATE bots SET template='codex',model='a' WHERE id=?1", [&bot_id]).unwrap();
        let saved = post_json(&client, &url, json!({"reasoning_effort":"persistent","helper_reasoning_effort":"low"})).await;
        assert_eq!(saved.status(), reqwest::StatusCode::OK);
        let saved = parse_json(saved).await;
        assert_eq!(saved["reasoning_effort"], "persistent");
        assert_eq!(saved["helper_reasoning_effort"], "low");
        for bad in [json!({}), json!({"unknown":null}), json!({"reasoning_effort":"ultra"}),
                    json!({"reasoning_effort":"low","helper_reasoning_effort":"a b"}),
                    json!({"reasoning_effort":true})] {
            assert_eq!(post_json(&client, &url, bad.clone()).await.status(),
                reqwest::StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        }
        let saved = parse_json(client.get(&url).send().await.unwrap()).await;
        assert_eq!(saved["reasoning_effort"], "persistent");
        let cleared = parse_json(post_json(&client, &url, json!({"reasoning_effort":null})).await).await;
        assert!(cleared["reasoning_effort"].is_null());
        assert_eq!(cleared["helper_reasoning_effort"], "low");
        assert!(parse_json(post_json(&client, &url, json!({"helper_reasoning_effort":null})).await).await["helper_reasoning_effort"].is_null());

        let choose = |model: &str| json!({"choice":{"template":"codex","model":model},"helper_reasoning_effort":"ultra"});
        let saved = parse_json(post_json(&client, &url, choose("b")).await).await;
        assert_eq!(saved["helper_reasoning_effort"], "ultra");
        assert_eq!(post_json(&client, &url, choose("a")).await.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        let saved = parse_json(client.get(&url).send().await.unwrap()).await;
        assert_eq!(saved["choice"]["model"], "b");
        let reset = parse_json(post_json(&client, &url, json!({"choice":null,"helper_reasoning_effort":null})).await).await;
        assert!(reset["choice"].is_null() && reset["helper_reasoning_effort"].is_null());

        // Invalid bounds are rejected with 422 (Failure::Input) and leave DB untouched.
        for bad in [0_i64, -1, 9_999, 300_001, 500_000] {
            let res = post_json(&client, &url, serde_json::json!({ "context_rotation_tokens": bad })).await;
            assert_eq!(res.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY, "expected 422 for {bad}");
            let body = res.text().await.unwrap();
            assert!(body.contains("10,000") && body.contains("300,000"), "unexpected error for {bad}: {body}");
        }
        assert_eq!(for_bot(&history.db().unwrap(), &bot_id).unwrap().context_rotation_tokens, None);

        // Valid lower, mid, and upper bounds persist in DB and return in GET/POST.
        for valid in [10_000_i64, 50_000, 150_000, 300_000] {
            let res = post_json(&client, &url, serde_json::json!({ "context_rotation_tokens": valid })).await;
            assert_eq!(res.status(), reqwest::StatusCode::OK, "expected 200 for {valid}");
            let body = parse_json(res).await;
            assert_eq!(body["context_rotation_tokens"], serde_json::json!(valid));
            assert_eq!(
                for_bot(&history.db().unwrap(), &bot_id).unwrap().context_rotation_tokens,
                Some(valid)
            );
            assert!(for_bot(&history.db().unwrap(), &bot_id).unwrap().auto_mode);
        }

        // Explicit null resets back to None (inherit workspace default).
        let res = post_json(&client, &url, serde_json::json!({ "context_rotation_tokens": null })).await;
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        let reset = parse_json(res).await;
        assert_eq!(reset["context_rotation_tokens"], serde_json::Value::Null);
        assert_eq!(for_bot(&history.db().unwrap(), &bot_id).unwrap().context_rotation_tokens, None);

        let after = parse_json(client.get(&url).send().await.unwrap()).await;
        assert_eq!(after["context_rotation_tokens"], serde_json::Value::Null);
        let tier = json!({"template": "claude", "model": "haiku"});
        assert_eq!(initial["supports_review_choice"], true);
        assert!(initial["review_choice"].is_null());
        let res = post_json(&client, &url, json!({"review_choice": tier, "existing_agents": ["builder"]})).await;
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        let saved = parse_json(res).await;
        assert_eq!(saved["review_choice"], tier);
        assert_eq!(saved["supports_review_choice"], true);
        assert_eq!(for_bot(&history.db().unwrap(), &bot_id).unwrap().review_choice,
            Some(Tier { template: "claude".into(), model: "haiku".into() }));

        let policy_url = "http://localhost/api/helper-policy";
        let tier_policy = |level: serde_json::Value| json!({"max_running":4,"difficulties":{
            "easy":{"template":"codex","model":"b","reasoning_effort":level}
        }});
        for bad in [
            tier_policy(json!("persistent")),
            tier_policy(json!("in valid")),
            json!({"max_running":4,"difficulties":{"medium":{"template":"claude","model":"haiku","reasoning_effort":"persistent"}}}),
            json!({"max_running":4,"difficulties":{"medium":{"template":"claude","model":"haiku","reasoning_effort":"ultra"}}}),
            json!({"max_running":4,"difficulties":{"medium":{"template":"claude","model":"claude-haiku-4-5-20251001","reasoning_effort":"low"}}}),
        ] {
            assert_eq!(post_json(&client, policy_url, bad).await.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        }
        let claude_supported = post_json(
            &client,
            policy_url,
            json!({"max_running":4,"difficulties":{"medium":{"template":"claude","model":"haiku","reasoning_effort":"low"}}}),
        )
        .await;
        assert_eq!(claude_supported.status(), reqwest::StatusCode::OK);
        assert_eq!(
            parse_json(claude_supported).await["policy"]["difficulties"]["medium"]["reasoning_effort"],
            "low"
        );
        let response = post_json(&client, policy_url, tier_policy(json!("ultra"))).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let mut legacy = tier_policy(json!(null));
        legacy["difficulties"]["easy"].as_object_mut().unwrap().remove("reasoning_effort");
        let kept = parse_json(post_json(&client, policy_url, legacy).await).await;
        assert_eq!(kept["policy"]["difficulties"]["easy"]["reasoning_effort"], "ultra");
        let cleared = parse_json(post_json(&client, policy_url, tier_policy(json!(null))).await).await;
        assert!(cleared["policy"]["difficulties"]["easy"]["reasoning_effort"].is_null());
        let reviewer = |level: &str| json!({"max_running":4,"difficulties":{},
            "review":{"template":"codex","model":"a","reasoning_effort":level}});
        assert_eq!(post_json(&client, policy_url, reviewer("ultra")).await.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        let saved = parse_json(post_json(&client, policy_url, reviewer("persistent")).await).await;
        assert_eq!(saved["policy"]["review"]["reasoning_effort"], "persistent");
        let mut legacy = reviewer("persistent");
        legacy["review"].as_object_mut().unwrap().remove("reasoning_effort");
        let kept = parse_json(post_json(&client, policy_url, legacy.clone()).await).await;
        assert_eq!(kept["policy"]["review"]["reasoning_effort"], "persistent");
        legacy["review"]["reasoning_effort"] = json!(null);
        let reset = parse_json(post_json(&client, policy_url, legacy).await).await;
        assert!(reset["policy"]["review"]["reasoning_effort"].is_null());
        let initial_policy = parse_json(client.get(policy_url).send().await.unwrap()).await;
        assert_eq!(initial_policy["supports_review"], true);
        let res = post_json(&client, policy_url, json!({"max_running": 4, "difficulties": {}, "review": tier})).await;
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        let saved_policy = parse_json(res).await;
        assert_eq!(saved_policy["supports_review"], true);
        assert_eq!(saved_policy["policy"]["review"], tier);

        for valid in [
            json!({"template": "claude", "model": "anthropic/claude-opus-5-5"}),
            json!({"template": "claude", "model": "google/gemini-4-carbon-test"}),
        ] {
            let res = post_json(&client, &url, json!({"review_choice": valid})).await;
            assert_eq!(res.status(), reqwest::StatusCode::OK);
            assert_eq!(parse_json(res).await["review_choice"], valid);
            let res = post_json(&client, policy_url,
                json!({"max_running": 4, "difficulties": {}, "review": valid})).await;
            assert_eq!(res.status(), reqwest::StatusCode::OK);
            assert_eq!(parse_json(res).await["policy"]["review"], valid);
        }
        // Restore `tier` before subsequent assertions.
        assert_eq!(post_json(&client, &url, json!({"review_choice": tier})).await.status(), reqwest::StatusCode::OK);
        assert_eq!(post_json(&client, policy_url, json!({"max_running": 4, "difficulties": {}, "review": tier})).await.status(), reqwest::StatusCode::OK);

        for (invalid, message) in [
            (json!({"template": "claude", "model": "bad model"}), "model"),
            (json!({"template": "missing", "model": "haiku"}), "template"),
        ] {
            let res = post_json(&client, &url, json!({"review_choice": invalid})).await;
            assert_eq!(res.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
            let res = post_json(&client, policy_url,
                json!({"max_running": 4, "difficulties": {}, "review": invalid})).await;
            assert_eq!(res.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
            assert!(parse_json(res).await["error"].as_str().unwrap().contains(message));
        }

        let unrelated = post_json(&client, &url, json!({"context_rotation_tokens": 50_000})).await;
        assert_eq!(parse_json(unrelated).await["review_choice"], tier);
        let omitted = post_json(&client, policy_url, json!({"max_running": 5, "difficulties": {}})).await;
        assert_eq!(parse_json(omitted).await["policy"]["review"], tier);

        let cleared = post_json(&client, &url, json!({"review_choice": null})).await;
        assert_eq!(cleared.status(), reqwest::StatusCode::OK);
        assert!(parse_json(cleared).await["review_choice"].is_null());
        assert_eq!(for_bot(&history.db().unwrap(), &bot_id).unwrap().review_choice, None);
        let cleared = post_json(&client, policy_url, json!({"max_running": 5, "difficulties": {}, "review": null})).await;
        assert_eq!(cleared.status(), reqwest::StatusCode::OK);
        assert!(parse_json(cleared).await["policy"]["review"].is_null());
        let policy = crate::helpers::policy::Policy::load(history.file()).unwrap();
        assert_eq!(policy.review, None);
        core.abort();
        server.abort();
    }

    #[test]
    fn validate_patch_keeps_auto_mode_false_when_disabling_review_every_tool() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "Shop"]);
        let shop = crate::bots::testing::bot(&history, "Shop");
        crate::bots::write(&history, |ctx| {
            let db = ctx.db;
            let validated = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    auto_mode: Some(false),
                    review_every_tool: Some(true),
                    ..Default::default()
                },
                false,
                &[],
                None,
            )?
            .unwrap();
            apply_validated_settings_patch(ctx, &shop, &validated)?;

            let patch = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    review_every_tool: Some(false),
                    ..Default::default()
                },
                false,
                &[],
                None,
            )?
            .unwrap();
            assert!(!patch.next_review);
            assert!(!patch.next_auto);
            let updated = apply_validated_settings_patch(ctx, &shop, &patch)?;
            assert!(!updated.auto_mode);
            assert!(!updated.review_every_tool);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn validate_patch_document_read_only_false_noop_when_unset_and_rejected_when_set() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "Shop"]);
        let shop = crate::bots::testing::bot(&history, "Shop");
        crate::bots::write(&history, |ctx| {
            let db = ctx.db;
            // Currently false: passing document_read_only=false is a no-op success.
            let noop = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    document_read_only: Some(false),
                    ..Default::default()
                },
                false,
                &[],
                None,
            )?
            .unwrap();
            let after_noop = apply_validated_settings_patch(ctx, &shop, &noop)?;
            assert!(!after_noop.document_read_only);

            // Enable document_read_only=true, then disabling it is rejected.
            let enable = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    document_read_only: Some(true),
                    ..Default::default()
                },
                false,
                &[],
                None,
            )?
            .unwrap();
            let after_enable = apply_validated_settings_patch(ctx, &shop, &enable)?;
            assert!(after_enable.document_read_only);

            let Err(err) = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    document_read_only: Some(false),
                    ..Default::default()
                },
                false,
                &[],
                None,
            )? else {
                panic!("expected document_read_only=false to be rejected once set");
            };
            assert!(err.message.contains("read-only document access"), "{err:?}");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn every_http_bot_agent_setting_is_exposed_or_explicitly_excepted() {
        // Exhaustively destructure `Settings` (GET /api/bot-agent-settings/{bot}) and match
        // `Edit` (POST /api/bot-agent-settings/{bot}) so adding a new per-bot setting fails to
        // compile until it is wired into `AgentSettingsPatch`/`EffortPatch` (and main-bot admin)
        // OR added to the short documented exception list below.
        let sample = Settings::default();
        let Settings {
            reasoning_effort: _,
            helper_reasoning_effort: _,
            choice: _,
            review_choice: _,
            auto_mode: _,
            session_cap_cents: _,
            document_read_only: _,
            review_every_tool: _,
            command_reviewer: _,
            reviewer_bot_id: _,
            autonomy: _,
            context_rotation_tokens: _,
            // Exceptions (non-editable or metadata-only fields on GET /api/bot-agent-settings/{bot}):
            // - supports_review_choice, supports_reasoning_effort, guarded_autonomy: HTTP capability flags
            // - reviewed_role: person-locked per-tool review binding (Core wrapper hash)
            // - reviewer_bots: computed candidate list (exposed via bot_settings_models)
            // - auto_changed_ms: server-managed timestamp updated when auto_mode/review_every_tool changes
            supports_review_choice: _,
            supports_reasoning_effort: _,
            guarded_autonomy: _,
            reviewed_role: _,
            reviewer_bots: _,
            auto_changed_ms: _,
        } = sample;

        let check_edit_variant = |edit: Edit| -> &'static str {
            match edit {
                Edit::Autonomy(_) => "autonomy",
                // Exception: optimistic-concurrency wrapper over `autonomy` (same field).
                Edit::GuardedAutonomy(_) => "autonomy",
                Edit::Model(_) => "choice+helper_reasoning_effort",
                Edit::ReviewChoice(_) => "review_choice",
                Edit::Auto(_) => "auto_mode",
                Edit::SessionCap(_) => "session_cap_cents",
                Edit::DocumentReview(_) => "document_read_only",
                Edit::ToolReview(_) => "review_every_tool",
                Edit::Reviewer(_) => "command_reviewer",
                Edit::BotReviewer(_) => "reviewer_bot_id",
                Edit::ContextRotation(_) => "context_rotation_tokens",
                Edit::Effort(_) => "reasoning_effort+helper_reasoning_effort",
            }
        };
        assert_eq!(
            check_edit_variant(Edit::SessionCap(SessionCapEdit { session_cap_cents: 100 })),
            "session_cap_cents"
        );

        // Verify AgentSettingsPatch + EffortPatch serialize every editable per-bot agent setting.
        let full_patch = AgentSettingsPatch {
            autonomy: Some("balanced".into()),
            auto_mode: Some(true),
            review_every_tool: Some(false),
            document_read_only: Some(true),
            context_rotation_tokens: Some(ContextRotationValue::Tokens(50_000)),
            choice: Some(TierPatch::Inherit),
            review_choice: Some(TierPatch::Inherit),
            command_reviewer: Some("haiku".into()),
            reviewer_bot_id: Some(None),
            session_cap_cents: Some(SessionCapValue::Cents(500)),
        };
        let patch_json = serde_json::to_value(&full_patch).unwrap();
        let patch_obj = patch_json.as_object().unwrap();
        for key in [
            "autonomy",
            "auto_mode",
            "review_every_tool",
            "document_read_only",
            "context_rotation_tokens",
            "choice",
            "review_choice",
            "command_reviewer",
            "reviewer_bot_id",
            "session_cap_cents",
        ] {
            assert!(patch_obj.contains_key(key), "missing key {key} in AgentSettingsPatch");
        }
    }

    #[test]
    fn shared_validator_enforces_session_cap_tiers_and_reviewer_invariants() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "Shop", "Reviewer"]);
        let shop = crate::bots::testing::bot(&history, "Shop");
        let reviewer = crate::bots::testing::bot(&history, "Reviewer");
        std::fs::write(
            history.file().with_file_name("runtime-catalog.json"),
            r#"{
                "claude":{"harness":"Claude Code","models":[{"id":"haiku","label":"Haiku","provider":"Anthropic"}]},
                "codex":{"harness":"Codex","models":[
                    {"id":"gpt-5.4","label":"GPT-5.4","provider":"OpenAI","supported_efforts":["low","high"],"default_effort":"low"}
                ]}
            }"#,
        )
        .unwrap();
        history
            .db()
            .unwrap()
            .execute("UPDATE bots SET template='claude' WHERE id=?1", [&reviewer.id])
            .unwrap();
        let templates = vec![
            crate::core::Template {
                name: "claude".into(),
                description: "Claude".into(),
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

        crate::bots::write(&history, |ctx| {
            let db = ctx.db;
            // Incomplete tier names valid templates and valid models for the chosen template.
            let err = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    choice: Some(TierPatch::Incomplete {
                        template: Some("codex".into()),
                        model: None,
                    }),
                    ..Default::default()
                },
                true,
                &templates,
                Some(history.file()),
            )?
            .unwrap_err();
            assert!(err.message.contains("claude") && err.message.contains("codex"), "{}", err.message);
            assert!(err.message.contains("gpt-5.4"), "{}", err.message);

            // Unknown template names valid templates.
            let err = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    review_choice: Some(TierPatch::Set(Tier {
                        template: "bogus".into(),
                        model: "x".into(),
                    })),
                    ..Default::default()
                },
                true,
                &templates,
                Some(history.file()),
            )?
            .unwrap_err();
            assert!(err.message.contains("claude") && err.message.contains("codex"), "{}", err.message);

            // Mutual exclusivity of command_reviewer != off and reviewer_bot_id.
            let err = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    command_reviewer: Some("haiku".into()),
                    reviewer_bot_id: Some(Some(reviewer.id.clone())),
                    ..Default::default()
                },
                true,
                &templates,
                Some(history.file()),
            )?
            .unwrap_err();
            assert!(err.message.contains("not both"), "{}", err.message);

            // Session cap: bot actor may set when unset, lower it, never raise or clear.
            let set = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    session_cap_cents: Some(SessionCapValue::Cents(500)),
                    ..Default::default()
                },
                true,
                &templates,
                Some(history.file()),
            )?
            .unwrap();
            apply_validated_settings_patch(ctx, &shop, &set)?;
            assert_eq!(for_bot(db, &shop.id)?.session_cap_cents, Some(500));

            let lower = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    session_cap_cents: Some(SessionCapValue::Cents(300)),
                    ..Default::default()
                },
                true,
                &templates,
                Some(history.file()),
            )?
            .unwrap();
            apply_validated_settings_patch(ctx, &shop, &lower)?;
            assert_eq!(for_bot(db, &shop.id)?.session_cap_cents, Some(300));

            // Bot actor cannot raise or clear.
            for bad_cap in [SessionCapValue::Cents(400), SessionCapValue::Clear] {
                let err = validate_settings_patch_with_context(
                    db,
                    &shop.id,
                    &AgentSettingsPatch {
                        session_cap_cents: Some(bad_cap),
                        ..Default::default()
                    },
                    true,
                    &templates,
                    Some(history.file()),
                )?
                .unwrap_err();
                assert!(err.conflict, "{err:?}");
                assert!(err.message.contains("Only the person"), "{}", err.message);
            }

            // Person actor (is_bot_actor=false) may raise and clear.
            let raise = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    session_cap_cents: Some(SessionCapValue::Cents(800)),
                    ..Default::default()
                },
                false,
                &templates,
                Some(history.file()),
            )?
            .unwrap();
            apply_validated_settings_patch(ctx, &shop, &raise)?;
            assert_eq!(for_bot(db, &shop.id)?.session_cap_cents, Some(800));

            let clear = validate_settings_patch_with_context(
                db,
                &shop.id,
                &AgentSettingsPatch {
                    session_cap_cents: Some(SessionCapValue::Clear),
                    ..Default::default()
                },
                false,
                &templates,
                Some(history.file()),
            )?
            .unwrap();
            apply_validated_settings_patch(ctx, &shop, &clear)?;
            assert_eq!(for_bot(db, &shop.id)?.session_cap_cents, None);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn claude_launch_effort_and_validation_handle_supported_unset_and_unsupported_models() {
        let (_dir, history) = bots::testing::journal(&["ClaudeBot"]);
        let journal = history.file();
        std::fs::write(
            journal.with_file_name("runtime-catalog.json"),
            r#"{"swarmhub-claude":{"harness":"Claude Code","provider":"Anthropic","models":[
                {"id":"opus","label":"Opus 5.6","provider":"Anthropic"},
                {"id":"sonnet","label":"Sonnet 5.6","provider":"Anthropic"}
            ]}}"#,
        )
        .unwrap();
        let catalog = Catalog::load(journal);
        let claude_tpl = crate::core::Template {
            name: "swarmhub-claude".into(),
            description: String::new(),
            error: None,
            command: "/usr/bin/swarmhub-herdr run-claude --workspace-approvals".into(),
        };

        // Unset launches preserve adaptive hint identically to today (and None when unset).
        let unset = Settings::default();
        assert_eq!(unset.launch_effort(&catalog, &claude_tpl, Some("opus"), None), None);
        assert_eq!(
            unset.launch_effort(&catalog, &claude_tpl, Some("opus"), Some(crate::fast_desk::EffortHint::Low)),
            Some("low")
        );

        // Saved xhigh and max pass through verbatim and win over adaptive hints.
        let saved_xhigh = Settings {
            reasoning_effort: Some(CodexEffort::try_from("xhigh".to_owned()).unwrap()),
            ..Default::default()
        };
        assert_eq!(
            saved_xhigh.launch_effort(&catalog, &claude_tpl, Some("opus"), Some(crate::fast_desk::EffortHint::Low)),
            Some("xhigh")
        );
        assert_eq!(
            saved_xhigh.launch_effort(&catalog, &claude_tpl, None, None),
            Some("xhigh")
        );
        // Switching / fallback to Opus 4.6 drops unsupported `xhigh` safely (never an error).
        assert_eq!(
            saved_xhigh.launch_effort(&catalog, &claude_tpl, Some("claude-opus-4-6"), None),
            None
        );
        // Switching / fallback to Haiku 4.5 (no effort support) leaves effort out even with adaptive hint.
        assert_eq!(
            saved_xhigh.launch_effort(&catalog, &claude_tpl, Some("claude-haiku-4-5-20251001"), Some(crate::fast_desk::EffortHint::Medium)),
            None
        );
        let saved_max = Settings {
            reasoning_effort: Some(CodexEffort::try_from("max".to_owned()).unwrap()),
            ..Default::default()
        };
        assert_eq!(
            saved_max.launch_effort(&catalog, &claude_tpl, Some("claude-opus-4-6"), None),
            Some("max")
        );

        // Validation accepts supported Claude levels and rejects unsupported ones without saying "Codex".
        let db = history.db().unwrap();
        let xhigh_patch: EffortPatch = serde_json::from_value(serde_json::json!({"reasoning_effort": "xhigh"})).unwrap();
        assert!(xhigh_patch.validate(&db, "claudebot-id", Some("swarmhub-claude"), Some("opus"), &[claude_tpl.clone()]).unwrap().is_ok());
        let err = xhigh_patch.validate(&db, "claudebot-id", Some("swarmhub-claude"), Some("claude-opus-4-6"), &[claude_tpl.clone()]).unwrap().unwrap_err();
        assert!(!err.contains("Codex"), "error must not say Codex for Claude: {err}");
        let err_old = xhigh_patch.validate(&db, "claudebot-id", Some("swarmhub-claude"), Some("claude-haiku-4-5-20251001"), &[claude_tpl.clone()]).unwrap().unwrap_err();
        assert!(!err_old.contains("Codex"), "error must not say Codex for Claude: {err_old}");

        // Codex-only levels must never be accepted or launched for Claude models (even without catalog entry).
        let uncataloged_claude = crate::core::Template {
            name: "custom-claude".into(),
            description: String::new(),
            error: None,
            command: "/usr/bin/swarmhub-herdr run-claude".into(),
        };
        for codex_only in ["persistent", "ultra", "minimal"] {
            let patch: EffortPatch = serde_json::from_value(serde_json::json!({"reasoning_effort": codex_only})).unwrap();
            assert!(
                patch.validate(&db, "claudebot-id", Some("swarmhub-claude"), Some("opus"), &[claude_tpl.clone()]).unwrap().is_err(),
                "{codex_only} must be rejected for cataloged Claude"
            );
            assert!(
                patch.validate(&db, "claudebot-id", Some("custom-claude"), Some("opus"), &[uncataloged_claude.clone()]).unwrap().is_err(),
                "{codex_only} must be rejected for uncataloged Claude"
            );
            let saved = Settings {
                reasoning_effort: Some(CodexEffort::try_from(codex_only.to_owned()).unwrap()),
                ..Default::default()
            };
            assert_eq!(saved.launch_effort(&catalog, &claude_tpl, Some("opus"), None), None);
            assert_eq!(saved.launch_effort(&catalog, &uncataloged_claude, Some("opus"), None), None);
        }
    }
}
