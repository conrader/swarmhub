use crate::core::{Template, valid_name};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet}, env, ffi::OsString, fs::OpenOptions, io::Read,
    os::unix::fs::OpenOptionsExt, path::Path,
};

pub mod model_discovery;

const MAX_CATALOG: u64 = 64 * 1024;
pub const MODEL_ENV: &str = "SWARMHUB_LAUNCH_MODEL";
pub const EFFORT_ENV: &str = "SWARMHUB_EFFORT";
pub(crate) const INVALID_API_TEMPLATE: &str =
    "Use a literal swarmhub-herdr run-opencode --api-first-task mini command for this template.";
pub const CUSTOM_MODEL_ENV: &str = "SWARMHUB_MODEL_ID";
/// Gemini CLI's full name. Google retired Gemini CLI for free, AI Pro and AI Ultra accounts in June 2026 in favour of
/// Antigravity CLI, so it is retired here too: no place where a program is chosen offers it (`Catalog::retired`),
/// a request for it is refused with `GEMINI_RETIRED`, and the bots that ran it were moved to Antigravity
/// (`migrate-retire-gemini.sql`). Its wrapper (`gemini_agent`) stays compiled for one release so an agent that is
/// still running, and its saved transcripts and child sessions, keep working until they end; removing the module
/// is a later release.
pub(crate) const GEMINI: &str = "Gemini CLI";
/// Why a Gemini CLI template is refused, and what to choose instead.
pub(crate) const GEMINI_RETIRED: &str = "Gemini CLI is retired: Google ended it for free, AI Pro and AI Ultra accounts. Choose Antigravity, which runs Gemini through Antigravity CLI.";
/// The starter template the retired program's bots move to.
pub(crate) const ANTIGRAVITY_TEMPLATE: &str = "swarmhub-antigravity";

/// Whether a template's name is the retired Gemini CLI's (`swarmhub-gemini` or `gemini`), for places that see only a
/// name (a bot's saved template, the fleet's fallback list).
pub(crate) fn retired_name(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    name.strip_prefix("swarmhub-").unwrap_or(&name) == "gemini"
}

const BETA_NOTE: &str = "Gemini is in beta: a reply arrives all at once, it asks for permission in its terminal and not in the chat, and a model change applies the next time it starts.";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ModelAgent {
    Claude,
    Codex,
    OpenCode,
    Gemini,
    Antigravity,
}

impl ModelAgent {
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::Gemini => GEMINI,
            Self::Antigravity => "Antigravity CLI",
        }
    }

    pub(crate) const ALL: [Self; 5] = [
        Self::Claude,
        Self::Codex,
        Self::OpenCode,
        Self::Gemini,
        Self::Antigravity,
    ];

    pub(crate) fn from_tag(tag: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|agent| agent.tag() == tag)
    }

    pub(crate) fn tag(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Gemini => "gemini",
            Self::Antigravity => "antigravity",
        }
    }

    pub fn selection(self, id: &str) -> String {
        format!("{}:{id}", self.tag())
    }

    pub(crate) fn accepts(self, id: &str) -> bool {
        if !valid_model_id(id) {
            return false;
        }
        match self {
            Self::OpenCode => id.split_once('/').is_some_and(|(provider, model)| {
                provider
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
                    && starts_alphanumeric(model)
            }),
            Self::Claude | Self::Codex | Self::Gemini | Self::Antigravity => true,
        }
    }

    pub(crate) fn env_model(self) -> Result<Option<String>, &'static str> {
        let Some(value) = env::var_os(MODEL_ENV).filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        let id = value
            .to_str()
            .and_then(|value| value.split_once(':'))
            .filter(|(agent, id)| *agent == self.tag() && self.accepts(id))
            .map(|(_, id)| id)
            .ok_or("This model selection does not match the agent template.")?;
        Ok(Some(id.to_owned()))
    }

    pub fn add_model_arg(self, args: &mut Vec<OsString>) -> Result<(), &'static str> {
        let Some(id) = self.env_model()? else {
            return Ok(());
        };
        let supported = match self {
            Self::OpenCode => args.len() == 1 && args[0] == "mini",
            Self::Claude | Self::Codex | Self::Gemini | Self::Antigravity => args.is_empty(),
        };
        if !supported {
            return Err("The selected model requires a template without fixed agent arguments.");
        }
        args.extend(["--model".into(), id.into()]);
        Ok(())
    }

    /// Reads an adaptive thinking effort hint from `EFFORT_ENV` (`low`/`medium`/`high`).
    pub(crate) fn env_effort() -> Option<crate::fast_desk::EffortHint> {
        let value = env::var(EFFORT_ENV).ok()?;
        crate::fast_desk::EffortHint::parse(&value)
    }

    /// Appends harness-supported thinking effort flags when `plain` (no fixed template args)
    /// and `EFFORT_ENV` carries a valid effort token or `EffortHint`.
    pub(crate) fn add_effort_arg(self, args: &mut Vec<OsString>, plain: bool) {
        if !plain {
            return;
        }
        if matches!(self, Self::Claude) {
            let Ok(raw) = env::var(EFFORT_ENV) else {
                return;
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            // Keep exact validated Claude effort tokens (`low`, `medium`, `high`, `xhigh`, `max`)
            // without folding `xhigh`/`max` down to `high`, while still accepting adaptive hints.
            let Some(level) = claude_effort_arg_value(trimmed) else {
                return;
            };
            args.extend([OsString::from("--effort"), OsString::from(level)]);
            return;
        }
        let Some(effort) = Self::env_effort() else {
            return;
        };
        let extra = crate::fast_desk::harness_effort_args(self, effort);
        if !extra.is_empty() {
            args.extend(extra);
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ModelTransport {
    Environment,
}

#[derive(Clone, Copy)]
pub enum ModelTarget {
    Builtin(ModelAgent),
    Environment,
}

pub enum LaunchModel {
    Builtin(String),
    Environment(String),
}

impl LaunchModel {
    pub fn builtin(&self) -> Option<&str> {
        match self {
            Self::Builtin(id) => Some(id),
            Self::Environment(_) => None,
        }
    }

    pub fn environment(&self) -> Option<&str> {
        match self {
            Self::Environment(id) => Some(id),
            Self::Builtin(_) => None,
        }
    }
}

impl ModelTarget {
    fn name(self, harness: &str) -> String {
        match self {
            Self::Builtin(agent) => agent.name().to_owned(),
            Self::Environment => harness.to_owned(),
        }
    }

    pub fn selection(self, id: &str) -> LaunchModel {
        match self {
            Self::Builtin(agent) => LaunchModel::Builtin(agent.selection(id)),
            Self::Environment => LaunchModel::Environment(id.to_owned()),
        }
    }

    pub fn accepts(self, id: &str) -> bool {
        match self {
            Self::Builtin(agent) => agent.accepts(id),
            Self::Environment => valid_model_id(id),
        }
    }
}

/// A model advertises its own effort tokens. Only literal tokens may reach `-c` or `--effort`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct CodexEffort(String);

impl CodexEffort {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CodexEffort {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() <= 64 && starts_alphanumeric(&value)
            && value.bytes().all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        {
            Ok(Self(value))
        } else {
            Err("Use a reasoning effort token of up to 64 ASCII letters, digits, dots, underscores or dashes.")
        }
    }
}

/// Confirmed Claude Code default effort level for a model that supports effort.
/// Source: Anthropic Platform Docs (`platform.claude.com/docs`, Effort parameter):
/// Opus 5.6, Opus 5.5, Sonnet 5.6, and Haiku 5.5 default to `medium`; every other
/// effort-supporting Claude model defaults to `high`.
pub(crate) fn claude_default_effort(
    id: &str,
    label: Option<&str>,
    supported: &[CodexEffort],
) -> Option<CodexEffort> {
    if supported.is_empty() {
        return None;
    }
    let base = strip_bracket_variant(id).to_ascii_lowercase();
    let label_lower = label.map(|l| l.trim().to_ascii_lowercase());
    let has_medium_label = label_lower.as_deref().is_some_and(|l| {
        l.contains("opus 5.6")
            || l.contains("opus 5.5")
            || l.contains("sonnet 5.6")
            || l.contains("haiku 5.5")
    });
    let has_other_version_label = label_lower.as_deref().is_some_and(|l| {
        !has_medium_label && l.bytes().any(|b| b.is_ascii_digit())
    });
    let is_medium_default = matches_claude_prefix(&base, "claude-opus-5-6")
        || matches_claude_prefix(&base, "claude-opus-5-5")
        || matches_claude_prefix(&base, "claude-sonnet-5-6")
        || matches_claude_prefix(&base, "claude-haiku-5-5")
        || has_medium_label
        || (matches!(base.as_str(), "opus" | "sonnet" | "haiku") && !has_other_version_label);
    let wanted = if is_medium_default { "medium" } else { "high" };
    supported.iter().find(|e| e.as_str() == wanted).cloned()
}

/// Confirmed Claude Code effort levels per model ID (ignoring `[1m]` bracket variants).
/// Sources:
/// - Installed Claude Code CLI 2.1.358 (`claude --help` + `initialize` `control_response` models):
///   `opus` (`claude-opus-5-6`), `sonnet` (`claude-sonnet-5-6`), `haiku` (`claude-haiku-5-5`),
///   `fable` (`claude-fable-5-2`), `claude-opus-5-5`, `claude-sonnet-5-5`, `claude-fable-5-1`,
///   `claude-sonnet-5`, `claude-opus-5`, `claude-fable-5`, `claude-opus-4-8`, `claude-opus-4-7`,
///   `claude-mythos-5-2`, `claude-mythos-5-1` -> `low, medium, high, xhigh, max`;
///   `claude-opus-4-6` -> `low, medium, high, max` (no `xhigh`);
///   `claude-haiku-4-5-20251001` -> no effort support.
/// - Anthropic Platform Docs (`platform.claude.com/docs`, Effort parameter): defaults and 4.7+/5.x support.
/// Unconfirmed and older models receive no effort list.
pub(crate) fn claude_effort_options(id: &str, label: Option<&str>) -> EffortOptions {
    let base = strip_bracket_variant(id).to_ascii_lowercase();
    let levels: &[&str] = if matches!(base.as_str(), "opus" | "sonnet" | "haiku" | "fable")
        || matches_claude_prefix(&base, "claude-opus-5-6")
        || matches_claude_prefix(&base, "claude-opus-5-5")
        || matches_claude_prefix(&base, "claude-opus-5")
        || matches_claude_prefix(&base, "claude-sonnet-5-6")
        || matches_claude_prefix(&base, "claude-sonnet-5-5")
        || matches_claude_prefix(&base, "claude-sonnet-5")
        || matches_claude_prefix(&base, "claude-haiku-5-5")
        || matches_claude_prefix(&base, "claude-fable-5-2")
        || matches_claude_prefix(&base, "claude-fable-5-1")
        || matches_claude_prefix(&base, "claude-fable-5")
        || matches_claude_prefix(&base, "claude-mythos-5-2")
        || matches_claude_prefix(&base, "claude-mythos-5-1")
        || matches_claude_prefix(&base, "claude-opus-4-8")
        || matches_claude_prefix(&base, "claude-opus-4-7")
    {
        &["low", "medium", "high", "xhigh", "max"]
    } else if matches_claude_prefix(&base, "claude-opus-4-6") {
        &["low", "medium", "high", "max"]
    } else {
        return EffortOptions::default();
    };
    let supported_efforts: Vec<CodexEffort> = levels
        .iter()
        .map(|level| CodexEffort((*level).to_owned()))
        .collect();
    let default_effort = claude_default_effort(id, label, &supported_efforts);
    EffortOptions {
        supported_efforts,
        default_effort,
    }
}

fn claude_effort_arg_value(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

fn strip_bracket_variant(id: &str) -> &str {
    id.strip_suffix(']')
        .and_then(|s| s.rsplit_once('['))
        .filter(|(base, variant)| !base.is_empty() && !variant.trim().is_empty())
        .map_or(id, |(base, _)| base)
}

fn matches_claude_prefix(lower_base: &str, prefix: &str) -> bool {
    lower_base == prefix
        || lower_base
            .strip_prefix(prefix)
            .is_some_and(|rest| {
                // Match dated snapshots like `claude-opus-4-6-20260205`, but not `claude-opus-5-5`
                // when checking `claude-opus-5` (still safe since both are 5-level, and exact for 4-6).
                rest.starts_with('-')
                    && rest[1..].len() == 8
                    && rest[1..].bytes().all(|b| b.is_ascii_digit())
            })
}

impl rusqlite::types::FromSql for CodexEffort {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        Self::try_from(value.as_str()?.to_owned()).map_err(|_| rusqlite::types::FromSqlError::InvalidType)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct EffortOptions {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub supported_efforts: Vec<CodexEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<CodexEffort>,
}

/// Launch labels, not a provider connection or evidence of inference.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    harness: String,
    pub(crate) provider: Option<String>,
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model_id: Option<String>,
    /// The agent program's short name for people ("Claude" for Claude Code): the catalog's, or the one the
    /// workspace knows for the program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed_account_id: Option<String>,
}

/// The short name of an agent program the workspace knows.
fn short_name(harness: &str) -> Option<String> {
    match harness {
        "Claude Code" => Some("Claude".to_owned()),
        "Codex" | "OpenCode" => Some(harness.to_owned()),
        "Antigravity CLI" | GEMINI => Some("Gemini".to_owned()),
        _ => None,
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelChoice {
    pub id: String,
    pub(crate) provider: String,
    label: String,
    #[serde(flatten)]
    effort: EffortOptions,
}

impl ModelChoice {
    // Older clients omit effort metadata. It describes the picker, not the model identity.
    pub(crate) fn same_model(&self, other: &Self) -> bool {
        self.id == other.id && self.provider == other.provider && self.label == other.label
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    harness: String,
    provider: Option<String>,
    model: Option<String>,
    /// The agent program's short name for people, when the workspace's own is not wanted.
    display_name: Option<String>,
    managed_account_id: Option<String>,
    #[serde(default)]
    models: Vec<ModelChoice>,
    #[serde(skip)]
    discovered_efforts: BTreeMap<String, EffortOptions>,
    #[serde(skip)]
    discovered_no_effort: BTreeSet<String>,
    model_transport: Option<ModelTransport>,
    #[serde(default)]
    discover_models: Option<bool>,
}

impl Entry {
    pub(crate) fn discovers_models(&self, agent: ModelAgent) -> bool {
        self.discover_models.unwrap_or(matches!(agent, ModelAgent::Claude))
    }

    pub(crate) fn discovers_models_for_harness(&self) -> bool {
        self.discover_models
            .unwrap_or_else(|| self.harness.eq_ignore_ascii_case("Claude Code"))
    }
}

#[derive(Default)]
pub struct Catalog {
    entries: BTreeMap<String, Entry>,
    pub warning: Option<&'static str>,
}

#[derive(Serialize)]
pub struct Choice {
    supports_tool_review: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_review_program: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_review_command_sha256: Option<String>,
    supports_session_cap: bool,
    supports_document_review: bool,
    name: String,
    description: String,
    error: Option<&'static str>,
    runtime: Runtime,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    models: Vec<ModelChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_agent: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    discover_models: bool,
    /// The program is in beta here. Clients list it after the others and never choose it by default.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    beta: bool,
    /// One sentence for the place where the program is chosen: what it cannot do yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
}

/// The same choices with the beta programs last, each group in the order Core gave. "The first one" is the
/// default everywhere, so a beta program is the default only when it is the only program.
pub fn beta_last(mut choices: Vec<Choice>) -> Vec<Choice> {
    choices.sort_by_key(|choice| choice.beta);
    choices
}

impl Catalog {
    pub fn load(journal: &Path) -> Self {
        let input = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(journal.with_file_name("runtime-catalog.json"));
        if input
            .as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Self::default();
        }
        let entries = input.ok().and_then(|file| {
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            let mut bytes = Vec::new();
            file.take(MAX_CATALOG + 1).read_to_end(&mut bytes).ok()?;
            if bytes.len() as u64 > MAX_CATALOG {
                return None;
            }
            let entries: BTreeMap<String, Entry> = serde_json::from_slice(&bytes).ok()?;
            entries
                .iter()
                .all(|(name, entry)| valid_name(name) && entry.valid())
                .then_some(entries)
        });
        match entries {
            Some(mut entries) => {
                model_discovery::apply_cached_efforts(journal, &mut entries);
                // Enrich confirmed Claude presets when a saved catalog predates effort metadata.
                for entry in entries.values_mut() {
                    if entry.harness.eq_ignore_ascii_case("Claude Code") {
                        for preset in &mut entry.models {
                            if preset.effort == EffortOptions::default()
                                && !entry.discovered_no_effort.contains(&preset.id)
                            {
                                preset.effort = claude_effort_options(&preset.id, Some(&preset.label));
                            }
                        }
                    }
                }
                Self { entries, warning: None }
            }
            None => Self {
                warning: Some(
                    "SwarmHub couldn't read runtime-catalog.json. Herdr templates are still available.",
                ),
                ..Self::default()
            },
        }
    }

    /// Absent metadata on Codex (including older bridges) permits any safe token.
    /// For Claude Code, only confirmed models and levels are supported; older models without
    /// effort support and Codex-only levels (such as `persistent` or `ultra`) return `false`.
    pub(crate) fn supports_effort(&self, template: &str, model: &str, effort: &str) -> bool {
        self.supports_effort_for_kind(self.kind_by_name(template), template, model, effort)
    }

    pub(crate) fn supports_effort_for_kind(
        &self,
        kind: Option<&str>,
        template: &str,
        model: &str,
        effort: &str,
    ) -> bool {
        let is_claude = kind == Some("claude")
            || (kind.is_none()
                && self
                    .entries
                    .get(template)
                    .is_some_and(|entry| entry.harness.eq_ignore_ascii_case("Claude Code")));
        if is_claude {
            let entry = self
                .entries
                .get(template)
                .filter(|entry| entry.harness.eq_ignore_ascii_case("Claude Code"));
            let model = if model.is_empty() {
                match entry.and_then(|entry| entry.models.first()) {
                    Some(first) => first.id.as_str(),
                    None => return false,
                }
            } else {
                model
            };
            if let Some(entry) = entry {
                if let Some(options) = entry.discovered_efforts.get(model) {
                    return !options.supported_efforts.is_empty()
                        && options.supported_efforts.iter().any(|e| e.as_str() == effort);
                }
                if entry.discovered_no_effort.contains(model) {
                    return false;
                }
                if let Some(preset) = entry.models.iter().find(|m| m.id == model)
                    && !preset.effort.supported_efforts.is_empty()
                {
                    return preset.effort.supported_efforts.iter().any(|e| e.as_str() == effort);
                }
            }
            let known = claude_effort_options(model, None);
            return !known.supported_efforts.is_empty()
                && known.supported_efforts.iter().any(|e| e.as_str() == effort);
        }
        if matches!(kind, Some(other) if other != "codex") {
            return false;
        }
        let Some(entry) = self.entries.get(template) else { return true };
        let options = entry.discovered_efforts.get(model)
            .or_else(|| entry.models.iter().find(|m| m.id == model).map(|m| &m.effort));
        options.is_none_or(|o| {
            o.supported_efforts.is_empty() || o.supported_efforts.iter().any(|e| e.as_str() == effort)
        })
    }

    /// Supported effort levels known for `(template, model)` from catalog or cached discovery.
    pub(crate) fn supported_efforts(&self, template: &str, model: &str) -> Vec<&str> {
        let Some(entry) = self.entries.get(template) else { return Vec::new() };
        let options = entry.discovered_efforts.get(model)
            .or_else(|| entry.models.iter().find(|m| m.id == model).map(|m| &m.effort));
        options
            .map(|o| o.supported_efforts.iter().map(CodexEffort::as_str).collect())
            .unwrap_or_default()
    }

    /// Default effort level known for `(template, model)` from catalog or cached discovery.
    pub(crate) fn default_effort(&self, template: &str, model: &str) -> Option<&str> {
        let entry = self.entries.get(template)?;
        let options = entry.discovered_efforts.get(model)
            .or_else(|| entry.models.iter().find(|m| m.id == model).map(|m| &m.effort))?;
        options.default_effort.as_ref().map(CodexEffort::as_str)
    }

    /// Usable, non-retired template names in offered order (non-beta before beta).
    pub(crate) fn valid_template_names(&self, templates: &[Template]) -> Vec<String> {
        self.offered(templates.to_vec())
            .into_iter()
            .filter(|choice| choice.error.is_none())
            .map(|choice| choice.name)
            .collect()
    }

    /// Usable template names accepted for helper/review tier selection (`helpers::fit`).
    pub(crate) fn valid_helper_template_names(&self, templates: &[Template]) -> Vec<String> {
        let mut names = Vec::new();
        for name in self.valid_template_names(templates) {
            if let Some(tmpl) = templates.iter().find(|t| t.name == name)
                && !crate::opencode_agent::first_task::OptIn::requested(tmpl)
                && self.model_target(tmpl).is_some()
            {
                names.push(name);
            }
        }
        names
    }

    /// Known model IDs for `template` (catalog presets + any cached discovered models).
    pub(crate) fn known_model_ids(&self, journal: Option<&Path>, template: &Template) -> Vec<String> {
        let mut ids = Vec::new();
        if let Some((_, models)) = self.models(template) {
            for model in models {
                if !ids.contains(&model.id) {
                    ids.push(model.id.clone());
                }
            }
        }
        if let Some(journal) = journal {
            for discovered in model_discovery::cached_models(journal, &template.name) {
                if !ids.contains(&discovered.id) {
                    ids.push(discovered.id);
                }
            }
        }
        ids
    }

    /// Detailed model choices for `template` combining catalog presets with cached discovery.
    pub(crate) fn detailed_models(&self, journal: Option<&Path>, template: &Template) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        if let Some((_, models)) = self.models(template) {
            for m in models {
                seen.insert(m.id.clone());
                let efforts = self.supported_efforts(&template.name, &m.id);
                let default_effort = self.default_effort(&template.name, &m.id);
                out.push(serde_json::json!({
                    "id": m.id,
                    "label": m.label,
                    "provider": m.provider,
                    "supported_efforts": efforts,
                    "default_effort": default_effort,
                }));
            }
        }
        if let Some(journal) = journal {
            for m in model_discovery::cached_models(journal, &template.name) {
                if seen.insert(m.id.clone()) {
                    let efforts: Vec<&str> = m.effort.supported_efforts.iter().map(CodexEffort::as_str).collect();
                    let default_effort = m.effort.default_effort.as_ref().map(CodexEffort::as_str);
                    out.push(serde_json::json!({
                        "id": m.id,
                        "label": m.label,
                        "provider": m.provider,
                        "supported_efforts": efforts,
                        "default_effort": default_effort,
                    }));
                }
            }
        }
        out
    }

    pub(crate) fn default_model(&self, template: &str) -> Option<&str> {
        self.entries.get(template)?.models.first().map(|m| m.id.as_str())
    }

    pub(crate) fn kind_by_name(&self, template: &str) -> Option<&'static str> {
        let entry = self.entries.get(template)?;
        match entry.harness.as_str() {
            "Codex" => Some("codex"),
            "Claude Code" => Some("claude"),
            "OpenCode" => Some("opencode"),
            "Antigravity CLI" => Some("antigravity"),
            GEMINI => Some("gemini"),
            _ => None,
        }
    }

    pub(crate) fn supports_effort_kind(&self, template: &Template) -> bool {
        matches!(self.kind(template), Some("codex" | "claude"))
    }

    pub fn runtime(&self, template: &Template) -> Runtime {
        self.entries
            .get(&template.name)
            .map(Entry::runtime)
            .unwrap_or_else(|| {
                let harness = recognize(&template.command);
                Runtime {
                    harness: harness.to_owned(),
                    provider: None,
                    model: None,
                    model_id: None,
                    display_name: short_name(harness),
                    managed_account_id: None,
                }
            })
    }

    /// Distinct short names of the valid AI programs currently connected on this server (e.g. `["Claude", "Codex"]`).
    pub fn connected_programs(&self, templates: &[Template]) -> Vec<String> {
        let mut names = std::collections::BTreeSet::new();
        for template in templates {
            if template.error.is_some() || !valid_name(&template.name) || self.retired(template) {
                continue;
            }
            let runtime = self.runtime(template);
            let label = runtime
                .display_name
                .as_deref()
                .or_else(|| (!runtime.harness.is_empty()).then_some(runtime.harness.as_str()))
                .map(str::trim)
                .filter(|name| !name.is_empty());
            if let Some(name) = label {
                names.insert(name.to_owned());
            }
        }
        names.into_iter().collect()
    }

    pub fn choice(&self, template: Template) -> Choice {
        let runtime = self.runtime(&template);
        let discover_models = model_discovery::Probe::for_template(self, &template).is_some();
        let (models, model_agent) =
            self.models(&template)
                .map_or((Vec::new(), None), |(target, models)| {
                    (
                        models.into_iter().cloned().collect(),
                        Some(target.name(&runtime.harness)),
                    )
                });
        let error = if template.error.is_some() {
            Some("Herdr could not load this template.")
        } else if !valid_name(&template.name) {
            Some(
                "This template name must use 1–32 lowercase letters, digits, dots, dashes or underscores.",
            )
        } else if crate::opencode_agent::first_task::OptIn::requested(&template)
            && crate::opencode_agent::first_task::OptIn::new(&template).is_none()
        {
            Some(INVALID_API_TEMPLATE)
        } else {
            None
        };
        let beta = matches!(runtime.harness.as_str(), GEMINI | "Antigravity CLI");
        let api_launch = crate::opencode_agent::first_task::OptIn::new(&template).is_some();
        Choice {
            supports_tool_review: supports_tool_review(&template.command),
            tool_review_program: tool_review_program(&template.command),
            tool_review_command_sha256: review_wrapper(&template.command)
                .then(|| crate::bot_agent_settings::ReviewedRole::command_digest(&template.command)),
            supports_session_cap: api_launch,
            supports_document_review: api_launch,
            name: template.name,
            description: template.description,
            error,
            runtime,
            models,
            model_agent,
            discover_models,
            beta,
            note: beta.then_some(BETA_NOTE),
        }
    }

    /// Whether the template starts Gemini CLI, which is retired: it is listed nowhere a program is chosen and starts
    /// no new agent (`GEMINI`).
    pub(crate) fn retired(&self, template: &Template) -> bool {
        (self.runtime(template).harness == GEMINI
            && crate::ai_accounts::model_agent(&template.name) != Some(ModelAgent::Gemini))
            || retired_name(&template.name)
    }

    /// The choices a client may offer: every template but the retired ones.
    pub(crate) fn offered(&self, templates: Vec<Template>) -> Vec<Choice> {
        beta_last(
            templates
                .into_iter()
                .filter(|template| !self.retired(template))
                .map(|template| self.choice(template))
                .collect(),
        )
    }

    /// Whether the template starts a program that is in beta here.
    pub(crate) fn beta(&self, template: &Template) -> bool {
        matches!(self.runtime(template).harness.as_str(), GEMINI | "Antigravity CLI")
    }

    pub(crate) fn is_codex(&self, template: &Template) -> bool {
        self.runtime(template).harness == "Codex"
    }

    pub fn model_target(&self, template: &Template) -> Option<ModelTarget> {
        if template.error.is_some() {
            return None;
        }
        match self
            .entries
            .get(&template.name)
            .and_then(|entry| entry.model_transport)
        {
            // A custom template explicitly declares that its entrypoint consumes the chosen ID.
            Some(ModelTransport::Environment) => Some(ModelTarget::Environment),
            None => model_agent(&template.command).map(ModelTarget::Builtin),
        }
    }

    /// The program kind of a template as the fleet default models name it ("codex", "claude", ...).
    pub(crate) fn kind(&self, template: &Template) -> Option<&'static str> {
        match self.model_target(template)? {
            ModelTarget::Builtin(agent) => Some(agent.tag()),
            ModelTarget::Environment => None,
        }
    }

    pub fn models(&self, template: &Template) -> Option<(ModelTarget, Vec<&ModelChoice>)> {
        let target = self.model_target(template)?;
        let models = self
            .entries
            .get(&template.name)
            .into_iter()
            .flat_map(|entry| &entry.models)
            .filter(|model| target.accepts(&model.id))
            .collect();
        Some((target, models))
    }
}

impl Catalog {
    /// The label the catalog gives a model of a template ("Sonnet 5.5"), when it lists that model.
    pub(crate) fn model_label(&self, template: &str, model: &str) -> Option<String> {
        self.entries
            .get(template)?
            .models
            .iter()
            .find(|choice| choice.id == model)
            .map(|choice| choice.label.clone())
    }

    /// First catalog model configured for a template matching `agent`.
    pub(crate) fn first_model_for_agent(&self, agent: ModelAgent) -> Option<String> {
        self.entries.values().find_map(|entry| {
            let matches = match agent {
                ModelAgent::Antigravity => entry.harness == "Antigravity CLI",
                ModelAgent::Claude => entry.harness == "Claude Code",
                ModelAgent::Codex => entry.harness == "Codex",
                ModelAgent::OpenCode => entry.harness == "OpenCode",
                ModelAgent::Gemini => entry.harness == GEMINI,
            };
            matches
                .then(|| entry.models.iter().find(|m| agent.accepts(&m.id)).map(|m| m.id.clone()))
                .flatten()
        })
    }
}

impl Runtime {
    pub fn with_model(mut self, target: ModelTarget, choice: &ModelChoice) -> Self {
        self.harness = target.name(&self.harness);
        self.model_id = Some(choice.id.clone());
        self.provider = Some(choice.provider.clone());
        self.model = Some(choice.label.clone());
        self
    }

    pub fn with_model_id(mut self, target: ModelTarget, id: &str) -> Self {
        self.harness = target.name(&self.harness);
        self.model_id = Some(id.to_owned());
        self.model = Some(id.to_owned());
        self.provider = if matches!(target, ModelTarget::Builtin(ModelAgent::OpenCode)) {
            id.split_once('/').map(|(provider, _)| provider.to_owned())
        } else {
            None
        };
        self
    }

    /// Pins both `model` and `model_id` to the exact canonical model ID for review helpers so
    /// launch and verdict verification can fail closed on exact equality even for catalog presets
    /// whose display label differs from their model ID.
    pub(crate) fn pin_review_model_id(&mut self, id: &str) {
        self.model = Some(id.to_owned());
        self.model_id = Some(id.to_owned());
    }
}

fn label(value: &str) -> bool {
    !value.is_empty()
        && value.trim() == value
        && value.chars().count() <= 100
        && !value.chars().any(char::is_control)
}

impl Entry {
    fn runtime(&self) -> Runtime {
        Runtime {
            harness: self.harness.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            model_id: None,
            managed_account_id: self.managed_account_id.clone(),
            display_name: self
                .display_name
                .clone()
                .or_else(|| short_name(&self.harness)),
        }
    }

    fn valid(&self) -> bool {
        label(&self.harness)
            && self.display_name.as_deref().is_none_or(label)
            && self.provider.as_deref().is_none_or(label)
            && self.model.as_deref().is_none_or(label)
            && self.models.len() <= 32
            && self.models.iter().enumerate().all(|(index, model)| {
                valid_model_id(&model.id)
                    && label(&model.provider)
                    && label(&model.label)
                    && self.models[..index]
                        .iter()
                        .all(|previous| previous.id != model.id)
            })
    }
}

/// Provider family for an observed model ID, including historical launches. Bare aliases carry no evidence.
pub(crate) fn observed_provider_family(agent: ModelAgent, id: &str) -> Option<&'static str> {
    if !valid_model_id(id) {
        return None;
    }
    match agent {
        ModelAgent::Claude if ["claude-opus-", "claude-sonnet-", "claude-haiku-", "claude-fable-"]
            .iter().any(|prefix| id.strip_prefix(prefix).is_some_and(|version| {
                version.as_bytes().first().is_some_and(u8::is_ascii_digit)
            })) => Some("claude"),
        ModelAgent::Codex if id.strip_prefix("gpt-").is_some_and(|version| {
            version.as_bytes().first().is_some_and(u8::is_ascii_digit)
        }) => Some("codex"),
        _ => None,
    }
}

pub(crate) fn valid_model_id(id: &str) -> bool {
    id.len() <= 160
        && starts_alphanumeric(id)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-:/@+#[]".contains(&byte))
}

fn starts_alphanumeric(value: &str) -> bool {
    value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
}

pub(crate) fn command_words(command: &str) -> Option<impl Iterator<Item = &str>> {
    Some(literal_words(command)?.skip_while(|word| assignment(word).is_some()))
}

// Keep assignments visible to callers validating the complete argv. Service
// templates quote an executable containing spaces. Accept a whole quoted
// executable only, without expanding substitutions or shell fragments.
pub(crate) fn literal_words(command: &str) -> Option<impl Iterator<Item = &str>> {
    let command = command.trim_start_matches([' ', '\t']);
    let (program, rest) = match command.chars().next()? {
        quote @ ('\'' | '"') => {
            let (path, rest) = command[1..].split_once(quote)?;
            if !path.starts_with('/') || !rest.starts_with([' ', '\t'])
                || path.chars().any(char::is_control)
                || (quote == '"' && path.contains(['$', '`', '\\']))
            {
                return None;
            }
            (Some(path), rest)
        }
        _ => (None, command),
    };
    if rest.contains([
        '\n', '\r', '\'', '"', '$', '\\', '`', '&', '|', ';', '<', '>', '(', ')', '#',
    ]) {
        return None;
    }
    Some(program.into_iter().chain(rest.split_ascii_whitespace()))
}

pub(crate) fn assignment(word: &str) -> Option<(&str, &str)> {
    word.split_once('=').filter(|(name, _)| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && !name.as_bytes()[0].is_ascii_digit()
    })
}

/// Skips leading environment assignments only when they match the verified managed AI account
/// prefix for `agent` (and optional `template_name`), rejecting any other override.
pub(crate) fn skip_managed_account_env<'a, I>(
    words: &mut std::iter::Peekable<I>,
    agent: ModelAgent,
    template_name: Option<&str>,
) -> bool
where
    I: Iterator<Item = &'a str>,
{
    let allow_managed =
        template_name.is_none_or(|name| crate::ai_accounts::model_agent(name) == Some(agent));
    let expected_home = crate::ai_accounts::managed_template_home(agent);
    let mut seen_home = false;
    let mut seen_template = false;
    while let Some(&word) = words.peek() {
        let Some((name, value)) = assignment(word) else {
            break;
        };
        if !allow_managed {
            return false;
        }
        if name == expected_home && !value.is_empty() && !seen_home {
            seen_home = true;
        } else if name == "SWARMHUB_AI_ACCOUNT_TEMPLATE"
            && !seen_template
            && crate::ai_accounts::model_agent(value) == Some(agent)
            && template_name.is_none_or(|expected| value == expected)
        {
            seen_template = true;
        } else {
            return false;
        }
        words.next();
    }
    true
}

fn verified_wrapper_executable(command: &str) -> Option<(&str, ModelAgent)> {
    let agent = model_agent(command)
        .filter(|agent| matches!(agent, ModelAgent::Claude | ModelAgent::Codex | ModelAgent::Antigravity))?;
    let mut words = literal_words(command)?.peekable();
    if !skip_managed_account_env(&mut words, agent, None) {
        return None;
    }
    let program = words.next()?;
    if program.rsplit('/').next() != Some("swarmhub-herdr") {
        return None;
    }
    Some((program, agent))
}

/// Only the standard Claude, Codex, and Antigravity wrappers can enforce per-call review. Catalog labels and shell wrappers are insufficient.
pub(crate) fn supports_tool_review(command: &str) -> bool {
    tool_review_program(command).is_some()
}

pub(crate) fn tool_review_program(command: &str) -> Option<&'static str> {
    verified_wrapper_executable(command).map(|(_, agent)| agent.tag())
}

/// A reviewed role needs the running bridge's wrapper. A same-named executable is insufficient.
pub(crate) fn review_wrapper(command: &str) -> bool {
    let Some((program, _)) = verified_wrapper_executable(command) else {
        return false;
    };
    is_running_executable(program)
}

fn is_running_executable(program: &str) -> bool {
    let path = std::path::Path::new(program);
    path.is_absolute() && std::env::current_exe().ok().is_some_and(|exe|
        path.canonicalize().ok().zip(exe.canonicalize().ok()).is_some_and(|(path, exe)| path == exe))
}

/// Whether `command` is the plain Claude wrapper of the running workspace, which can speak stream-json. A template
/// with arguments or variables of its own, a shell command and another installation's wrapper need a terminal.
pub(crate) fn own_claude_wrapper(command: &str) -> bool {
    if model_agent(command) != Some(ModelAgent::Claude) {
        return false;
    }
    let Some(words) = literal_words(command) else {
        return false;
    };
    let mut words = words.peekable();
    skip_managed_account_env(&mut words, ModelAgent::Claude, None) && words.next().is_some_and(is_running_executable)
}

fn model_agent(command: &str) -> Option<ModelAgent> {
    let mut words = command_words(command)?;
    let program = words.next()?;
    // Cargo gives the unit test executable a hashed filename.
    let bridge = program.rsplit('/').next() == Some("swarmhub-herdr");
    #[cfg(test)]
    let bridge = bridge || std::env::current_exe().ok().as_deref() == Some(std::path::Path::new(program));
    if !bridge {
        return None;
    }
    let wrapper = words.next()?;
    let mut first = words.next();
    if first == Some("--workspace-approvals") {
        first = words.next();
    }
    if wrapper == "run-opencode" && first == Some(crate::opencode_agent::first_task::FLAG) {
        first = words.next();
    }
    if wrapper == "run-claude" && first == Some(crate::agent::claude_preview::FLAG) {
        first = words.next();
    }
    let agent = match (wrapper, first) {
        ("run-opencode", Some("mini")) => ModelAgent::OpenCode,
        ("run-claude", None) => ModelAgent::Claude,
        ("run-codex", None) => ModelAgent::Codex,
        ("run-antigravity", None) => ModelAgent::Antigravity,
        ("run-gemini", None) => ModelAgent::Gemini,
        _ => return None,
    };
    words.next().is_none().then_some(agent)
}

fn recognize(command: &str) -> &'static str {
    const GENERIC: &str = "Custom agent";
    let Some(mut words) = command_words(command) else {
        return GENERIC;
    };
    match words.next().and_then(|exe| exe.rsplit('/').next()) {
        Some("claude") => "Claude Code",
        Some("codex") => "Codex",
        Some("opencode") => "OpenCode",
        Some("gemini") => GEMINI,
        Some("pi") => "Pi",
        Some("swarmhub-herdr") => match words.next() {
            Some("run-claude") => "Claude Code",
            Some("run-codex") => "Codex",
            Some("run-opencode") => "OpenCode",
            Some("run-antigravity") => "Antigravity CLI",
            Some("run-gemini") => GEMINI,
            _ => GENERIC,
        },
        _ => GENERIC,
    }
}

#[cfg(test)]
mod tests {
    use super::recognize;

    #[test]
    fn guarded_role_requires_the_actual_review_wrapper() {
        let standard = "/opt/bin/swarmhub-herdr run-claude --workspace-approvals --workspace-preview";
        assert_eq!(super::tool_review_program(standard), Some("claude"));
        assert!(super::supports_tool_review(standard));
        for command in [
            "/opt/bin/swarmhub-herdr run-antigravity",
            "/opt/bin/swarmhub-herdr run-antigravity --workspace-approvals",
        ] {
            assert_eq!(super::tool_review_program(command), Some("antigravity"), "{command}");
            assert!(super::supports_tool_review(command), "{command}");
        }
        for codex in [
            "/opt/bin/swarmhub-herdr run-codex",
            "/opt/bin/swarmhub-herdr run-codex --workspace-approvals",
        ] {
            assert_eq!(super::tool_review_program(codex), Some("codex"), "{codex}");
            assert!(super::supports_tool_review(codex), "{codex}");
        }
        for command in [
            "/opt/bin/swarmhub-herdr run-gemini",
            "/opt/bin/swarmhub-herdr run-opencode mini",
            "claude",
            "codex",
            "agy",
            "SWARMHUB_REVIEW_EVERY_TOOL=0 /opt/bin/swarmhub-herdr run-claude",
            "SWARMHUB_REVIEW_EVERY_TOOL=0 /opt/bin/swarmhub-herdr run-codex",
            "SWARMHUB_REVIEW_EVERY_TOOL=0 /opt/bin/swarmhub-herdr run-antigravity",
            "/opt/bin/swarmhub-herdr run-claude --settings other",
            "/opt/bin/swarmhub-herdr run-codex -c approval_policy=never",
            "/opt/bin/swarmhub-herdr run-antigravity --settings other",
            "/opt/bin/swarmhub-herdr run-antigravity --mode auto",
        ] {
            assert_eq!(super::tool_review_program(command), None, "{command}");
            assert!(!super::supports_tool_review(command));
        }
    }

    #[test]
    fn only_the_plain_claude_wrapper_of_this_workspace_speaks_the_stream() {
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        let exe = exe.display();
        for args in ["", " --workspace-approvals", " --workspace-preview", " --workspace-approvals --workspace-preview"] {
            assert!(super::own_claude_wrapper(&format!("{exe} run-claude{args}")), "{args}");
        }
        for command in [
            "/usr/bin/swarmhub-herdr run-claude".to_owned(),
            "claude".to_owned(),
            "/usr/bin/claude --model opus".to_owned(),
            format!("{exe} run-codex"),
            format!("{exe} run-claude --model opus"),
            format!("{exe} run-claude --dangerously-skip-permissions"),
            format!("ANTHROPIC_API_KEY=key {exe} run-claude"),
            format!("{exe} run-claude; true"),
            format!("sh -c '{exe} run-claude'"),
            String::new(),
        ] {
            assert!(!super::own_claude_wrapper(&command), "{command}");
        }
    }

    #[test]
    fn recognizes_fixed_harnesses_without_inventing_values_for_wrappers() {
        assert_eq!(recognize("/usr/bin/codex --model sample"), "Codex");
        assert_eq!(
            recognize("MODE=test /usr/bin/swarmhub-herdr run-claude"),
            "Claude Code"
        );
        assert_eq!(recognize("opencode --model test/local"), "OpenCode");
        assert_eq!(recognize("/opt/bin/gemini"), "Gemini CLI");
        assert_eq!(
            recognize("/usr/bin/swarmhub-herdr run-gemini"),
            "Gemini CLI"
        );
        assert_eq!(recognize("echo claude"), "Custom agent");
        assert_eq!(recognize("codex && other-agent"), "Custom agent");
        assert_eq!(recognize("codex --model \"$MODEL\""), "Custom agent");
    }

    #[test]
    fn a_runtime_carries_the_programs_short_name_and_the_catalog_labels_its_models() {
        use super::{Catalog, Entry};
        let entries: std::collections::BTreeMap<String, Entry> = serde_json::from_str(
            r#"{"claude-work":{"harness":"Claude Code","models":[{"id":"sonnet","label":"Sonnet 5.5","provider":"Anthropic"}]},
                "codex-work":{"harness":"Codex","display_name":"Codex CLI"},
                "local":{"harness":"Local runner"}}"#,
        )
        .unwrap();
        assert!(entries.values().all(Entry::valid));
        let catalog = Catalog {
            entries,
            warning: None,
        };
        let template = |name: &str, command: &str| -> crate::core::Template {
            serde_json::from_value(
                serde_json::json!({"name":name,"description":"","error":null,"command":command}),
            )
            .unwrap()
        };
        let shown = |name: &str, command: &str| {
            serde_json::to_value(catalog.runtime(&template(name, command))).unwrap()
        };
        // The workspace's own short name, the catalog's when it gives one, and none for a program it does not know.
        assert_eq!(shown("claude-work", "x")["display_name"], "Claude");
        assert_eq!(shown("codex-work", "x")["display_name"], "Codex CLI");
        assert!(shown("local", "x").get("display_name").is_none());
        // A template the catalog does not list is named by its command.
        assert_eq!(
            shown("plain", "/usr/bin/swarmhub-herdr run-codex")["display_name"],
            "Codex"
        );
        assert!(shown("other", "echo hi").get("display_name").is_none());
        // What a client sends back as `expected_runtime` is the same runtime.
        let sent: super::Runtime = serde_json::from_value(shown("claude-work", "x")).unwrap();
        assert_eq!(sent, catalog.runtime(&template("claude-work", "x")));
        let old: super::Runtime =
            serde_json::from_str(r#"{"harness":"Codex","provider":null,"model":null}"#).unwrap();
        assert!(
            serde_json::to_value(old)
                .unwrap()
                .get("display_name")
                .is_none()
        );

        assert_eq!(
            catalog.model_label("claude-work", "sonnet").as_deref(),
            Some("Sonnet 5.5")
        );
        assert_eq!(catalog.model_label("claude-work", "opus"), None);
        assert_eq!(catalog.model_label("nowhere", "sonnet"), None);
    }

    #[test]
    fn gemini_cli_and_antigravity_share_a_short_name_and_keep_their_beta_notes() {
        use super::{Catalog, ModelAgent, beta_last, model_agent};
        let catalog = Catalog::default();
        let template = |name: &str, command: &str| -> crate::core::Template {
            serde_json::from_value(
                serde_json::json!({"name":name,"description":"","error":null,"command":command}),
            )
            .unwrap()
        };
        let gemini = || template("swarmhub-gemini", "/usr/bin/swarmhub-herdr run-gemini");
        let codex = || template("swarmhub-codex", "/usr/bin/swarmhub-herdr run-codex");
        assert!(catalog.beta(&gemini()) && !catalog.beta(&codex()));
        let shown = serde_json::to_value(catalog.choice(gemini())).unwrap();
        assert_eq!(shown["runtime"]["harness"], "Gemini CLI");
        assert_eq!(shown["runtime"]["display_name"], "Gemini");
        assert_eq!(shown["beta"], true);
        assert!(shown["note"].as_str().unwrap().contains("beta"));
        assert_eq!(shown["model_agent"], "Gemini CLI");
        let plain = serde_json::to_value(catalog.choice(codex())).unwrap();
        assert!(plain.get("beta").is_none() && plain.get("note").is_none());
        let antigravity = template("swarmhub-antigravity", "/usr/bin/swarmhub-herdr run-antigravity");
        let shown_antigravity = serde_json::to_value(catalog.choice(antigravity)).unwrap();
        assert_eq!(shown_antigravity["runtime"]["harness"], "Antigravity CLI");
        assert_eq!(shown_antigravity["runtime"]["display_name"], "Gemini");
        assert_eq!(shown_antigravity["beta"], true);
        assert_eq!(shown_antigravity["note"], shown["note"]);
        // What a client echoes back as `expected_runtime` has no new field in it.
        let sent: super::Runtime = serde_json::from_value(shown["runtime"].clone()).unwrap();
        assert_eq!(sent, catalog.runtime(&gemini()));

        // Beta programs go last, the rest keep Core's order; alone, the beta program is first.
        let names = |choices: Vec<super::Choice>| -> Vec<String> {
            beta_last(choices).into_iter().map(|choice| choice.name).collect()
        };
        let claude = template("swarmhub-claude", "/usr/bin/swarmhub-herdr run-claude");
        assert_eq!(
            names(vec![
                catalog.choice(gemini()),
                catalog.choice(codex()),
                catalog.choice(claude)
            ]),
            ["swarmhub-codex", "swarmhub-claude", "swarmhub-gemini"]
        );
        assert_eq!(names(vec![catalog.choice(gemini())]), ["swarmhub-gemini"]);

        // A plain template takes the chosen model; one with arguments of its own does not.
        assert!(matches!(
            model_agent("/usr/bin/swarmhub-herdr run-gemini"),
            Some(ModelAgent::Gemini)
        ));
        assert!(model_agent("/usr/bin/swarmhub-herdr run-gemini --model pro").is_none());
        assert_eq!(ModelAgent::Gemini.selection("flash"), "gemini:flash");
        assert!(ModelAgent::Gemini.accepts("gemini-3-pro-preview"));

        let mut broken = template("swarmhub-broken", "/usr/bin/swarmhub-herdr run-claude");
        broken.error = Some("bad".into());
        assert_eq!(
            catalog.connected_programs(&[
                codex(),
                template("swarmhub-claude", "/usr/bin/swarmhub-herdr run-claude"),
                template("swarmhub-claude-alt", "/usr/bin/swarmhub-herdr run-claude"),
                broken,
            ]),
            ["Claude", "Codex"]
        );
    }

    #[test]
    fn retired_gemini_cli_is_offered_nowhere_and_antigravity_still_is() {
        use super::{Catalog, retired_name};
        let catalog = Catalog::default();
        let template = |name: &str, command: &str| -> crate::core::Template {
            serde_json::from_value(
                serde_json::json!({"name":name,"description":"","error":null,"command":command}),
            )
            .unwrap()
        };
        let gemini = || template("swarmhub-gemini", "/usr/bin/swarmhub-herdr run-gemini");
        let custom_gemini = || template("my-gemini", "/opt/bin/gemini");
        let antigravity = || template("swarmhub-antigravity", "/usr/bin/swarmhub-herdr run-antigravity");
        let codex = || template("swarmhub-codex", "/usr/bin/swarmhub-herdr run-codex");
        assert!(catalog.retired(&gemini()) && catalog.retired(&custom_gemini()));
        assert!(!catalog.retired(&antigravity()) && !catalog.retired(&codex()));
        let names: Vec<String> = catalog
            .offered(vec![gemini(), codex(), custom_gemini(), antigravity()])
            .into_iter()
            .map(|choice| choice.name)
            .collect();
        assert_eq!(names, ["swarmhub-codex", "swarmhub-antigravity"]);
        assert_eq!(catalog.connected_programs(&[gemini(), codex()]), ["Codex"]);
        assert!(retired_name("swarmhub-gemini") && retired_name(" Gemini ") && !retired_name("swarmhub-antigravity"));
    }

    #[test]
    fn model_validation_defers_to_syntax_without_hardcoded_bans_or_claude_override() {
        use super::{ModelAgent, ModelTarget};
        for model in [
            "gemini-4-carbon-low",
            "gemini-4-carbon-medium",
            "GEMINI-4-CARBON-HIGH",
            "google/gemini-4-carbon-low",
            "SoNnEt",
            "sonnet[1m]",
            "opusplan[1m]",
            "claude-sonnet-5-5-medium",
            "anthropic/claude-sonnet-4-6",
            "anthropic.claude-3-7-sonnet-20250219-v1:0",
            "gemini-4-hydrogen-low",
            "gemini-4-neon-high",
        ] {
            assert!(ModelAgent::Claude.accepts(model), "{model}");
            assert!(ModelAgent::Antigravity.accepts(model), "{model}");
            assert!(ModelTarget::Environment.accepts(model), "{model}");
            if model.contains('/') {
                assert!(ModelAgent::OpenCode.accepts(model), "{model}");
            }
        }
        for invalid in ["", " ", "--model", "bad model", "bad\nmodel"] {
            assert!(!ModelAgent::Claude.accepts(invalid), "{invalid:?}");
            assert!(!ModelAgent::Antigravity.accepts(invalid), "{invalid:?}");
            assert!(!ModelTarget::Environment.accepts(invalid), "{invalid:?}");
        }
        // Without SWARMHUB_LAUNCH_MODEL, add_model_arg leaves args untouched (no hardcoded Claude default).
        if std::env::var_os(super::MODEL_ENV).is_none() {
            let mut args = vec!["--permission-mode".into(), "default".into()];
            ModelAgent::Claude.add_model_arg(&mut args).unwrap();
            assert_eq!(args, ["--permission-mode", "default"]);
            let mut sonnet_args = vec!["--model".into(), "sonnet".into()];
            ModelAgent::Claude.add_model_arg(&mut sonnet_args).unwrap();
            assert_eq!(sonnet_args, ["--model", "sonnet"]);
        }
    }

    #[test]
    fn claude_effort_options_cover_only_confirmed_models_and_preserve_exact_levels() {
        let five: Vec<&str> = ["low", "medium", "high", "xhigh", "max"].into();
        let four: Vec<&str> = ["low", "medium", "high", "max"].into();
        fn levels(opts: &super::EffortOptions) -> Vec<&str> {
            opts.supported_efforts.iter().map(super::CodexEffort::as_str).collect()
        }

        for (id, label, expected_default) in [
            ("opus", Some("Opus 5.6"), "medium"),
            ("sonnet", Some("Sonnet 5.6"), "medium"),
            ("sonnet[1m]", Some("Sonnet 5.6 (1M)"), "medium"),
            ("haiku", Some("Haiku 5.5"), "medium"),
            ("claude-opus-5-5", Some("Opus 5.5"), "medium"),
            ("fable", Some("Fable 5.2"), "high"),
            ("claude-sonnet-5-5", Some("Sonnet 5.5"), "high"),
            ("claude-opus-4-7", Some("Opus 4.7"), "high"),
            ("claude-opus-4-8", Some("Opus 4.8"), "high"),
            ("claude-mythos-5-2", Some("Mythos 5.2"), "high"),
        ] {
            let opts = super::claude_effort_options(id, label);
            assert_eq!(levels(&opts), five, "{id}");
            assert_eq!(opts.default_effort.as_ref().map(super::CodexEffort::as_str), Some(expected_default), "{id}");
        }

        let opus_46 = super::claude_effort_options("claude-opus-4-6", Some("Opus 4.6"));
        assert_eq!(levels(&opus_46), four);
        assert_eq!(opus_46.default_effort.as_ref().map(super::CodexEffort::as_str), Some("high"));

        for unsupported in [
            "claude-haiku-4-5-20251001",
            "claude-haiku-4-5",
            "claude-sonnet-4-5",
            "claude-3-5-sonnet-20241022",
            "claude-unknown-future",
        ] {
            assert_eq!(super::claude_effort_options(unsupported, None), super::EffortOptions::default(), "{unsupported}");
        }

        // Exact pass-through for Claude `--effort`: `xhigh` and `max` must never fold to `high`.
        assert_eq!(super::claude_effort_arg_value("low"), Some("low"));
        assert_eq!(super::claude_effort_arg_value("medium"), Some("medium"));
        assert_eq!(super::claude_effort_arg_value("high"), Some("high"));
        assert_eq!(super::claude_effort_arg_value("xhigh"), Some("xhigh"));
        assert_eq!(super::claude_effort_arg_value("max"), Some("max"));
        assert_eq!(super::claude_effort_arg_value(""), None);
        assert_eq!(super::claude_effort_arg_value("   "), None);
        // Codex-only levels must never reach Claude `--effort`.
        for codex_only in ["persistent", "ultra", "minimal", "none", "future-v2"] {
            assert_eq!(super::claude_effort_arg_value(codex_only), None, "{codex_only}");
        }
    }
}
