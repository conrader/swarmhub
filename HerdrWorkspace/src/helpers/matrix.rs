//! Which model a helper runs on for a kind of task (`helper start --kind`): one row of `bot_state`, edited by the
//! owner (`/api/helper-capabilities`) and, within limits, by the main bot (`helper_matrix_set`). It is read again
//! for every start. While `enabled` is false the difficulty tiers decide and the matrix's choice is only recorded.
//! It is not part of `helper-policy.json`, which refuses fields it does not know: an older binary must still read that.

use super::{Tier, fit, policy::{Difficulty, banned_model}, reset_time};
use crate::{ai_quota::{NearLimits, PoolLevel, PoolState}, core, runtimes::{Catalog, CodexEffort}};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(crate) const KEY: &str = "helper_capabilities";
const PAST: &str = "helper_capabilities_past";
const KEEP: usize = 10;
const BUILT_IN: &str = include_str!("matrix.json");

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    #[serde(rename = "vision_video_3d")]
    VisionVideo3d,
    Coding,
    ArchitectureReview,
    ResearchLongCtx,
    OpsQuick,
    WritingPl,
}

impl Kind {
    pub(crate) const ALL: [Self; 6] = [
        Self::VisionVideo3d, Self::Coding, Self::ArchitectureReview, Self::ResearchLongCtx, Self::OpsQuick, Self::WritingPl,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::VisionVideo3d => "vision_video_3d",
            Self::Coding => "coding",
            Self::ArchitectureReview => "architecture_review",
            Self::ResearchLongCtx => "research_long_ctx",
            Self::OpsQuick => "ops_quick",
            Self::WritingPl => "writing_pl",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        Self::ALL.into_iter().find(|kind| kind.name() == value).ok_or_else(|| {
            format!(
                "Unknown kind {:?}. Use one of: {}.",
                value.chars().take(40).collect::<String>(),
                Self::ALL.map(Self::name).join(", ")
            )
        })
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Model {
    pub template: String,
    pub model: String,
    /// Shown and reported only. It does not pick a model.
    pub weight: u32,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort: BTreeMap<Difficulty, CodexEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Model {
    fn tier(&self) -> Tier {
        Tier { template: self.template.clone(), model: self.model.clone() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KindRow {
    pub difficulty: Difficulty,
    /// Whether this kind may use a model whose pool is near its limit while another still has room.
    #[serde(default, skip_serializing_if = "is_false")]
    pub spend_near_limit: bool,
    pub order: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub easy: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard: Option<Vec<String>>,
}

impl KindRow {
    fn order(&self, difficulty: Difficulty) -> &[String] {
        match difficulty {
            Difficulty::Easy => self.easy.as_ref(),
            Difficulty::Hard => self.hard.as_ref(),
            Difficulty::Medium => None,
        }
        .unwrap_or(&self.order)
    }

    fn orders(&self) -> impl Iterator<Item = &Vec<String>> {
        [Some(&self.order), self.easy.as_ref(), self.hard.as_ref()].into_iter().flatten()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Review {
    pub order: Vec<String>,
    #[serde(default)]
    pub effort: BTreeMap<String, CodexEffort>,
    #[serde(default)]
    pub allow_same_provider: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Matrix {
    pub v: u32,
    pub rev: i64,
    pub enabled: bool,
    pub near: NearLimits,
    pub models: BTreeMap<String, Model>,
    pub kinds: BTreeMap<Kind, KindRow>,
    pub review: Review,
    /// The models that were on when the owner last saved: the only ones the main bot may turn on again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_enabled: Option<Vec<String>>,
}

/// A model passed over for the next one, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Skipped {
    pub model: String,
    pub why: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pick {
    pub key: String,
    pub tier: Tier,
    /// 1 is the first choice.
    pub rank: i64,
    pub skipped: Vec<Skipped>,
    pub pool: PoolState,
    pub effort: Option<CodexEffort>,
}

impl Pick {
    /// Why it is not the first choice, for the start reply.
    pub(crate) fn reason(&self) -> String {
        if self.rank == 1 {
            return "1st choice".into();
        }
        let skipped: Vec<_> = self.skipped.iter().map(|s| format!("{} {}", s.model, match s.why {
            "near" => "is near its limit",
            "out" => "has no quota left",
            "off" => "is off",
            _ => "is not available",
        })).collect();
        format!("choice {}, {}", self.rank, skipped.join(", "))
    }
}

/// What the start of a helper knows about the installed programs.
#[derive(Clone, Copy)]
pub(crate) struct Installed<'a> {
    pub templates: &'a [core::Template],
    pub catalog: &'a Catalog,
    /// The template whose offered models were read, and those models. `None`: not known, which excludes nothing.
    pub discovered: Option<(&'a str, &'a [String])>,
    /// Every tool call must be reviewed, which only some programs support.
    pub tool_review: bool,
}

pub(crate) enum SaveError {
    /// Someone else saved first.
    Stale,
    Refused(String),
    Storage,
}

impl From<rusqlite::Error> for SaveError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

impl Matrix {
    pub(crate) fn built_in() -> Self {
        serde_json::from_str(BUILT_IN).expect("the built-in helper matrix is valid")
    }

    /// The saved matrix, or the built-in one (off) with what is wrong with the saved one. It never blocks a helper.
    pub(crate) fn load(db: &Connection) -> (Self, Option<String>) {
        let saved: rusqlite::Result<Option<String>> =
            db.query_row("SELECT value FROM bot_state WHERE key=?1", [KEY], |row| row.get(0)).optional();
        let problem = match saved {
            Ok(None) => return (Self::built_in(), None),
            Ok(Some(text)) => match serde_json::from_str::<Self>(&text) {
                Ok(matrix) => match matrix.check() {
                    Ok(()) => return (matrix, None),
                    Err(why) => (serde_json::from_str::<Value>(&text).ok(), why),
                },
                Err(why) => (serde_json::from_str::<Value>(&text).ok(), why.to_string()),
            },
            Err(_) => (None, "it could not be read".to_owned()),
        };
        let mut matrix = Self::built_in();
        // Saving over a broken row must still name the revision it replaces.
        if let Some(rev) = problem.0.and_then(|value| value["rev"].as_i64()) {
            matrix.rev = rev;
        }
        (matrix, Some(format!("The saved model order cannot be used ({}). Helpers follow the difficulty settings.", problem.1)))
    }

    /// Whether the matrix makes sense by itself.
    fn check(&self) -> Result<(), String> {
        let percent = |value: i64| (1..=100).contains(&value);
        if self.v != 1 || !percent(self.near.week) || !percent(self.near.five_hour) || !percent(self.near.pace_from) {
            return Err("near needs week, five_hour and pace_from from 1 to 100, and v must be 1".into());
        }
        for (key, model) in &self.models {
            if !super::valid_helper_name(key) || !core::valid_name(&model.template)
                || !(1..=160).contains(&model.model.len())
                || model.model.chars().any(|c| c.is_control() || c.is_whitespace())
                || model.weight > 1000 || model.note.as_ref().is_some_and(|note| note.len() > 300)
            {
                return Err(format!("the model row {key:?} is not valid"));
            }
            if banned_model(&model.model) {
                return Err(format!("helpers may not run on {}", model.model));
            }
        }
        let usable = |what: &str, order: &[String]| {
            if let Some(unknown) = order.iter().find(|key| !self.models.contains_key(*key)) {
                return Err(format!("{what} names {unknown:?}, which is not a listed model"));
            }
            if !order.iter().any(|key| self.models[key].enabled) {
                return Err(format!("{what} needs at least one model that is on"));
            }
            Ok(())
        };
        for kind in Kind::ALL {
            let row = self.kinds.get(&kind).ok_or_else(|| format!("{} is missing", kind.name()))?;
            for order in row.orders() {
                usable(kind.name(), order)?;
            }
        }
        usable("review", &self.review.order)
    }

    pub(crate) fn row(&self, kind: Kind) -> &KindRow {
        // `check` refuses a matrix without all six.
        &self.kinds[&kind]
    }

    /// The models that may review, first choice first, without those that are off.
    pub(crate) fn review_order(&self) -> Vec<Tier> {
        self.review.order.iter().filter_map(|key| self.models.get(key)).filter(|model| model.enabled).map(Model::tier).collect()
    }

    /// The matrix effort for a reviewer the order lists.
    pub(crate) fn review_effort(&self, tier: &Tier) -> Option<&CodexEffort> {
        let (key, _) = self.models.iter().find(|(_, model)| model.tier() == *tier)?;
        self.review.effort.get(key)
    }

    /// The first model of the kind's order that can start and has room; else the first near its limit.
    pub(crate) fn route(
        &self, db: &Connection, kind: Kind, difficulty: Difficulty, installed: Installed<'_>, now: i64,
    ) -> Result<Pick, String> {
        let row = self.row(kind);
        let mut skipped = Vec::new();
        let mut near: Option<Pick> = None;
        let mut resets: Vec<i64> = Vec::new();
        for (index, key) in row.order(difficulty).iter().enumerate() {
            let Some(model) = self.models.get(key) else { continue };
            let tier = model.tier();
            let refusal = if !model.enabled {
                Some("off")
            } else if fit(installed.templates, installed.catalog, &tier).is_err() {
                Some("unavailable")
            } else if installed.discovered.is_some_and(|(template, models)| {
                template == tier.template && !models.is_empty() && !models.contains(&tier.model)
            }) {
                Some("not_offered")
            } else if installed.tool_review
                && !installed.templates.iter().any(|t| t.name == tier.template && crate::runtimes::supports_tool_review(&t.command))
            {
                Some("tool_review")
            } else {
                None
            };
            if let Some(why) = refusal {
                skipped.push(Skipped { model: key.clone(), why });
                continue;
            }
            let pool = crate::ai_quota::pool_state(db, &tier.template, &tier.model, self.near, now)
                .map_err(|_| super::STORAGE)?;
            if pool.level == PoolLevel::Out {
                resets.extend(pool.resets_ms);
                skipped.push(Skipped { model: key.clone(), why: "out" });
                continue;
            }
            let pick = Pick {
                key: key.clone(),
                tier,
                rank: i64::try_from(index + 1).unwrap_or(i64::MAX),
                skipped: skipped.clone(),
                effort: model.effort.get(&difficulty).cloned(),
                pool,
            };
            if pick.pool.level == PoolLevel::Ok || row.spend_near_limit {
                return Ok(pick);
            }
            skipped.push(Skipped { model: key.clone(), why: "near" });
            near.get_or_insert(pick);
        }
        near.ok_or_else(|| match resets.iter().min() {
            Some(reset) => format!("No flat-rate model for {} has quota left. Next reset: {}.", kind.name(), reset_time(*reset)),
            None => format!("No model for {} can be started here. Do the task yourself and tell the user.", kind.name()),
        })
    }

    /// Saves `next` over revision `next.rev`. `bot`: the main bot asked, which may change only part of it.
    pub(crate) fn save(
        mut next: Self, db: &mut Connection, templates: &[core::Template], catalog: &Catalog, bot: bool,
    ) -> Result<Self, SaveError> {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (current, _) = Self::load(&tx);
        if next.rev != current.rev {
            return Err(SaveError::Stale);
        }
        let on = |matrix: &Self| matrix.models.iter().filter(|(_, m)| m.enabled).map(|(key, _)| key.clone()).collect::<Vec<_>>();
        let owner_on = current.owner_enabled.clone().unwrap_or_else(|| on(&current));
        if bot {
            next.within_bot_rights(&current, &owner_on).map_err(SaveError::Refused)?;
            next.owner_enabled = Some(owner_on);
        } else {
            next.owner_enabled = Some(on(&next));
        }
        next.check().map_err(|why| SaveError::Refused(format!("Nothing was saved: {why}.")))?;
        // A model that is off may name a program that is not installed (any more).
        if let Some((key, model)) = next.models.iter().find(|(_, m)| m.enabled && fit(templates, catalog, &m.tier()).is_err()) {
            return Err(SaveError::Refused(format!(
                "Nothing was saved: {key} cannot start here with the template {} and the model {}.", model.template, model.model
            )));
        }
        next.rev = current.rev.saturating_add(1);
        let mut past = Self::past(&tx);
        past.insert(0, current);
        past.truncate(KEEP);
        for (key, value) in [(KEY, serde_json::to_string(&next)), (PAST, serde_json::to_string(&past))] {
            let value = value.map_err(|_| SaveError::Storage)?;
            tx.execute(
                "INSERT INTO bot_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(next)
    }

    /// The versions before the saved one, newest first, for undo.
    pub(crate) fn past(db: &Connection) -> Vec<Self> {
        db.query_row("SELECT value FROM bot_state WHERE key=?1", [PAST], |row| row.get::<_, String>(0))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn within_bot_rights(&self, current: &Self, owner_on: &[String]) -> Result<(), String> {
        if let Some((key, _)) = self.models.iter().find(|(key, model)| {
            model.enabled && !owner_on.contains(key) && !current.models.get(*key).is_some_and(|old| old.enabled)
        }) {
            return Err(format!("Only the person can turn on {key}: it was off when they last saved."));
        }
        // With what a bot may change set back, nothing may differ.
        let mut rest = self.clone();
        rest.near = current.near;
        rest.owner_enabled = current.owner_enabled.clone();
        rest.review.order = current.review.order.clone();
        for (key, model) in &mut rest.models {
            if let Some(old) = current.models.get(key) {
                (model.weight, model.enabled) = (old.weight, old.enabled);
            }
        }
        for (kind, row) in &mut rest.kinds {
            if let Some(old) = current.kinds.get(kind) {
                *row = KindRow { spend_near_limit: row.spend_near_limit, ..old.clone() };
            }
        }
        if rest != *current {
            return Err("You may change only orders, weights, default difficulties and near limits, and turn a listed model off or on again. The person decides the rest in Settings.".into());
        }
        Ok(())
    }

    /// `change` merged over this matrix: objects field by field (`null` removes one), anything else replaced.
    pub(crate) fn merged(&self, change: &str) -> Result<Self, String> {
        fn merge(into: &mut Value, change: Value) {
            match (into, change) {
                (Value::Object(into), Value::Object(change)) => {
                    for (key, value) in change {
                        if value.is_null() { into.remove(&key); } else { merge(into.entry(key).or_insert(Value::Null), value); }
                    }
                }
                (into, change) => *into = change,
            }
        }
        let change: Value = serde_json::from_str(change).map_err(|why| format!("The change is not JSON: {why}"))?;
        if !change["rev"].is_i64() {
            return Err("Send the `rev` you read with helper_matrix_show.".into());
        }
        let mut whole = serde_json::to_value(self).map_err(|_| super::STORAGE)?;
        merge(&mut whole, change);
        serde_json::from_value(whole).map_err(|why| format!("Nothing was saved: {why}"))
    }

    /// Each kind's pick now, and each pool's state, for `helper kinds` and the settings.
    pub(crate) fn overview(&self, db: &Connection, installed: Installed<'_>, now: i64) -> Value {
        let picks: BTreeMap<_, _> = Kind::ALL.into_iter().map(|kind| {
            let row = self.row(kind);
            (kind.name(), match self.route(db, kind, row.difficulty, installed, now) {
                Ok(pick) => json!({"model": pick.key, "rank": pick.rank, "reason": pick.reason()}),
                Err(why) => json!({"problem": why}),
            })
        }).collect();
        let pools: BTreeMap<_, _> = self.models.iter().map(|(key, model)| {
            (key, crate::ai_quota::pool_state(db, &model.template, &model.model, self.near, now).ok())
        }).collect();
        json!({"picks": picks, "pools": pools})
    }

    /// The kinds as the settings that bots read show them. `pinned`: the bot has its own helper model, which a kind
    /// does not change.
    pub(crate) fn for_bots(db: &Connection, installed: Installed<'_>, now: i64, pinned: bool) -> Value {
        let (matrix, problem) = Self::load(db);
        let mut kinds = matrix.overview(db, installed, now)["picks"].take();
        for kind in Kind::ALL {
            kinds[kind.name()]["difficulty"] = json!(matrix.row(kind).difficulty);
        }
        json!({"picks_the_model": matrix.enabled && !pinned, "rev": matrix.rev, "problem": problem, "kinds": kinds})
    }

    pub(crate) fn kinds_text(&self, db: &Connection, installed: Installed<'_>, now: i64) -> String {
        let overview = self.overview(db, installed, now);
        let mut text = String::from(if self.enabled {
            "Kinds of helper tasks (`helper start --kind KIND TASK`) and the model each would start on now:"
        } else {
            "Kinds of helper tasks. This is a trial: --kind is recorded, and the difficulty still picks the model. The model each kind would get now:"
        });
        for kind in Kind::ALL {
            let pick = &overview["picks"][kind.name()];
            let chosen = match pick["model"].as_str() {
                Some(model) => format!("{model} ({})", pick["reason"].as_str().unwrap_or_default()),
                None => pick["problem"].as_str().unwrap_or_default().to_owned(),
            };
            text.push_str(&format!("\n- {} (default {}): {chosen}", kind.name(), self.row(kind).difficulty.name()));
        }
        text.push_str("\nQuota of each model:");
        for (key, model) in &self.models {
            let pool = &overview["pools"][key];
            let use_of = |field: &str| pool[field].as_i64().map_or_else(|| "?".to_owned(), |n| n.to_string());
            text.push_str(&format!(
                "\n- {key}{}: {}, week {}%, 5 hours {}%",
                if model.enabled { "" } else { " (off)" },
                if pool["unknown"] == true { "no recent reading" } else { pool["level"].as_str().unwrap_or("unknown") },
                use_of("week"), use_of("five_hour"),
            ));
        }
        text
    }
}

/// The matrix rows that use `template`, for the check before an AI account is removed.
pub(crate) fn accounts_in_use(db: &Connection, template: &str) -> Vec<String> {
    let matrix = Matrix::load(db).0;
    matrix.models.iter().filter(|(_, m)| m.template == template).map(|(key, _)| format!("Helper kinds: {key}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;

    fn template(name: &str, command: &str) -> core::Template {
        serde_json::from_value(json!({"name": name, "description": "", "command": format!("/usr/bin/swarmhub-herdr {command}")})).unwrap()
    }

    /// A reading `age` ms old: weekly and five-hour use, with `left` ms until the week resets.
    fn reading(db: &Connection, provider: &str, week: i64, five_hour: i64, left: i64, age: i64) {
        let now = crate::history::now();
        let value = json!({"provider": provider, "updated_ms": now - age, "extra_usage": true,
            "primary": {"used_percent": five_hour, "window_mins": 300, "resets_at": (now + HOUR) / 1000},
            "secondary": {"used_percent": week, "window_mins": 10080, "resets_at": (now + left) / 1000}});
        db.execute("INSERT INTO codex_quota(core_id,account_id,reading) VALUES('core',?1,?2) ON CONFLICT(core_id,account_id) DO UPDATE SET reading=excluded.reading",
            params![format!("{provider}:"), value.to_string()]).unwrap();
    }

    fn with(test: impl Fn(&mut Connection, &[core::Template], &Catalog)) {
        let (_scratch, history) = crate::bots::testing::journal(&["Main"]);
        let (codex, catalog) = crate::bots::testing::codex_catalog(&history);
        let templates = [codex, template("swarmhub-claude", "run-claude"), template("swarmhub-antigravity", "run-antigravity")];
        let mut db = history.db().unwrap();
        test(&mut db, &templates, &catalog);
    }

    fn pick(db: &Connection, matrix: &Matrix, templates: &[core::Template], catalog: &Catalog, kind: Kind) -> Result<Pick, String> {
        let installed = Installed { templates, catalog, discovered: None, tool_review: false };
        matrix.route(db, kind, matrix.row(kind).difficulty, installed, crate::history::now())
    }

    #[test]
    fn each_kind_starts_on_its_first_choice_while_every_pool_has_room() {
        with(|db, templates, catalog| {
            let matrix = Matrix::built_in();
            assert!(matrix.check().is_ok() && !matrix.enabled && !matrix.review.allow_same_provider);
            for (kind, first) in [
                (Kind::VisionVideo3d, "opus"), (Kind::Coding, "opus"), (Kind::ArchitectureReview, "opus"),
                (Kind::ResearchLongCtx, "neon-high"), (Kind::OpsQuick, "helium-high"), (Kind::WritingPl, "opus"),
            ] {
                let pick = pick(db, &matrix, templates, catalog, kind).unwrap();
                assert_eq!((pick.key.as_str(), pick.rank, pick.pool.unknown), (first, 1, true), "{kind:?}");
                assert_eq!(Kind::parse(kind.name()), Ok(kind));
                assert_eq!(serde_json::to_value(kind).unwrap(), kind.name());
            }
            let unknown = Kind::parse("Coding").unwrap_err();
            assert!(Kind::ALL.iter().all(|kind| unknown.contains(kind.name())), "{unknown}");
        });
    }

    #[test]
    fn a_pool_near_its_limit_is_left_to_the_kinds_that_may_spend_it() {
        with(|db, templates, catalog| {
            let matrix = Matrix::built_in();
            reading(db, "Claude", 86, 10, 48 * HOUR, 0);
            let coding = pick(db, &matrix, templates, catalog, Kind::Coding).unwrap();
            assert_eq!((coding.key.as_str(), coding.rank), ("neon-high", 2));
            assert_eq!(coding.skipped, [Skipped { model: "opus".into(), why: "near" }]);
            assert!(coding.reason().contains("opus is near its limit"));
            assert_eq!(pick(db, &matrix, templates, catalog, Kind::VisionVideo3d).unwrap().key, "opus");

            reading(db, "Claude", 100, 10, 48 * HOUR, 0);
            let video = pick(db, &matrix, templates, catalog, Kind::VisionVideo3d).unwrap();
            assert_eq!(video.key, "neon-high");
            assert_eq!(video.skipped.iter().map(|s| (s.model.as_str(), s.why)).collect::<Vec<_>>(), [("opus", "out"), ("astra", "off")]);

            reading(db, "Antigravity Gemini", 100, 10, 24 * HOUR, 0);
            let refused = pick(db, &matrix, templates, catalog, Kind::Coding).unwrap_err();
            assert!(refused.contains("No flat-rate model for coding has quota left. Next reset: 2"), "{refused}");
            // The other Antigravity group keeps its room.
            let state = |model: &str| crate::ai_quota::pool_state(db, "swarmhub-antigravity", model, matrix.near, crate::history::now()).unwrap().level;
            assert_eq!((state("gemini-4-neon-high"), state("claude-sonnet-5-5-medium")), (PoolLevel::Out, PoolLevel::Ok));
        });
    }

    #[test]
    fn the_pace_counts_from_half_of_the_week_and_old_readings_do_not() {
        with(|db, _, _| {
            let near = Matrix::built_in().near;
            let level = |db: &Connection| crate::ai_quota::pool_state(db, "swarmhub-claude", "opus", near, crate::history::now()).unwrap();
            let week = 7 * 24 * HOUR;
            // On course for 109% when the week ends.
            reading(db, "Claude", 55, 0, week - week * 55 / 109, 0);
            assert_eq!(level(db).level, PoolLevel::Near);
            reading(db, "Claude", 40, 0, week - week * 40 / 109, 0);
            assert_eq!(level(db).level, PoolLevel::Ok);
            reading(db, "Claude", 55, 0, week / 10, 0);
            assert_eq!(level(db).level, PoolLevel::Ok);
            reading(db, "Claude", 100, 100, 48 * HOUR, 25 * HOUR);
            let old = level(db);
            assert!(old.level == PoolLevel::Ok && old.unknown, "{old:?}");
            reading(db, "Claude", 100, 0, -HOUR, 0);
            assert_eq!(level(db).level, PoolLevel::Ok, "the week has reset");
        });
    }

    #[test]
    fn credits_never_keep_a_used_up_plan_available_to_helpers() {
        with(|db, _, _| {
            let now = crate::history::now();
            reading(db, "Codex", 100, 0, 48 * HOUR, 0);
            assert!(crate::ai_quota::exhausted(db, now).unwrap().is_empty(), "bots keep their own rule");
            let out = crate::ai_quota::helper_out(db, now).unwrap();
            assert!(crate::ai_quota::out_until(&out, "swarmhub-codex", "gpt-6.3-astra").is_some());
            assert!(crate::ai_quota::out_until(&out, "swarmhub-claude", "opus").is_none());
        });
    }

    #[test]
    fn only_claude_can_have_every_tool_call_reviewed() {
        with(|db, templates, catalog| {
            let matrix = Matrix::built_in();
            for kind in [Kind::Coding, Kind::ResearchLongCtx] {
                let installed = Installed { templates, catalog, discovered: None, tool_review: true };
                let pick = matrix.route(db, kind, Difficulty::Medium, installed, crate::history::now()).unwrap();
                assert_eq!(pick.tier.template, "swarmhub-claude");
            }
            let offered = ["gemini-4-neon-medium".to_owned()];
            let installed = Installed { templates, catalog, discovered: Some(("swarmhub-antigravity", &offered)), tool_review: false };
            assert_eq!(matrix.route(db, Kind::ResearchLongCtx, Difficulty::Medium, installed, crate::history::now()).unwrap().key, "opus");
        });
    }

    #[test]
    fn a_broken_or_missing_row_leaves_the_difficulty_tiers_in_charge() {
        with(|db, _, _| {
            assert_eq!(Matrix::load(db), (Matrix::built_in(), None));
            for broken in ["{", r#"{"v":1,"rev":7,"enabled":true}"#] {
                db.execute("INSERT INTO bot_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![KEY, broken]).unwrap();
                let (matrix, problem) = Matrix::load(db);
                assert!(!matrix.enabled && problem.unwrap().contains("difficulty"), "{broken}");
            }
            assert_eq!(Matrix::load(db).0.rev, 7);
        });
    }

    #[test]
    fn a_save_needs_the_current_revision_and_the_main_bot_has_narrow_rights() {
        with(|db, templates, catalog| {
            let mut wanted = Matrix::built_in();
            wanted.enabled = true;
            let saved = Matrix::save(wanted.clone(), db, templates, catalog, false).ok().unwrap();
            assert_eq!((saved.rev, Matrix::past(db).len()), (2, 1));
            assert!(matches!(Matrix::save(wanted, db, templates, catalog, false), Err(SaveError::Stale)));

            let by_bot = |db: &mut Connection, change: &str| {
                let next = Matrix::load(db).0.merged(change).map_err(SaveError::Refused)?;
                Matrix::save(next, db, templates, catalog, true)
            };
            for refused in [
                r#"{"rev":2,"models":{"astra":{"enabled":true}}}"#,
                r#"{"rev":2,"review":{"allow_same_provider":true}}"#,
                r#"{"rev":2,"enabled":false}"#,
                r#"{"rev":2,"models":{"opus":{"model":"sonnet"}}}"#,
                r#"{"rev":2,"models":{"new":{"template":"swarmhub-claude","model":"haiku","weight":1,"enabled":false}}}"#,
                r#"{"rev":2,"kinds":{"coding":{"order":["missing"]}}}"#,
                r#"{"rev":2,"models":{"opus":{"model":"gemini-4-carbon-low"}}}"#,
                r#"{"kinds":{}}"#,
            ] {
                assert!(matches!(by_bot(db, refused), Err(SaveError::Refused(_))), "{refused}");
            }
            let off = by_bot(db, r#"{"rev":2,"kinds":{"coding":{"order":["neon-high","opus"]}},"models":{"hydrogen-medium":{"enabled":false}}}"#).ok().unwrap();
            assert_eq!(off.row(Kind::Coding).order, ["neon-high", "opus"]);
            assert!(by_bot(db, r#"{"rev":3,"models":{"hydrogen-medium":{"enabled":true}}}"#).ok().unwrap().models["hydrogen-medium"].enabled);

            let mut carbon = Matrix::load(db).0;
            carbon.models.get_mut("astra").unwrap().model = "GEMINI-4-CARBON-HIGH".into();
            assert!(matches!(Matrix::save(carbon, db, templates, catalog, false), Err(SaveError::Refused(_))));
        });
    }
}
