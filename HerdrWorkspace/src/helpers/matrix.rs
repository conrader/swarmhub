//! Which model a helper runs on for a kind of task (`helper start --kind`): one row of `bot_state`, edited by the
//! owner (`/api/helper-capabilities`) and, within limits, by the main bot (`helper_matrix_set`). It is read again
//! for every start. While `enabled` is false the difficulty tiers decide and the matrix's choice is only recorded.
//! Models that a kind lists in one quality tier are equally good for it: the one whose quota is on course to end its
//! period least used starts. A better tier goes before a worse one whatever its projection, until it is out of quota
//! or, for a kind without `spend_near_limit`, near its limit.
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
    /// An account that may go away, for spillover only: nothing depends on it. It is skipped unless its template is
    /// installed and its quota was read in the last 24 hours, and it blocks neither a save nor the account's removal.
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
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

/// One entry of a kind's order: a model by its short name, alone or as `{"model": NAME, "tier": 1}`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(from = "Entry", into = "Entry")]
pub(crate) struct Candidate {
    pub key: String,
    /// How good the model is for the kind, 1 the best (`tiers`).
    pub tier: Option<u32>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, expecting = "an order lists models by name, or as {\"model\": NAME, \"tier\": 1} where models of equal quality share a tier")]
enum Entry {
    Name(String),
    Tiered(TieredEntry),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TieredEntry {
    model: String,
    #[serde(default)]
    tier: Option<u32>,
}

impl From<Entry> for Candidate {
    fn from(entry: Entry) -> Self {
        match entry {
            Entry::Name(key) => Self { key, tier: None },
            Entry::Tiered(TieredEntry { model, tier }) => Self { key: model, tier },
        }
    }
}

impl From<Candidate> for Entry {
    fn from(candidate: Candidate) -> Self {
        match candidate.tier {
            None => Self::Name(candidate.key),
            tier => Self::Tiered(TieredEntry { model: candidate.key, tier }),
        }
    }
}

const WORST_TIER: u32 = 99;

/// The quality tier and name of each entry. An entry without a tier is one below the entry before it, so a plain
/// list of names, as saved before there were tiers, is a strict order.
fn tiers(order: &[Candidate]) -> Vec<(u32, &str)> {
    let mut last: u32 = 0;
    order.iter().map(|entry| {
        last = entry.tier.unwrap_or(last.saturating_add(1));
        (last, entry.key.as_str())
    }).collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KindRow {
    pub difficulty: Difficulty,
    /// Whether this kind may use a model whose pool is near its limit while another still has room.
    #[serde(default, skip_serializing_if = "is_false")]
    pub spend_near_limit: bool,
    /// Best first: a tier never goes before a better one.
    pub order: Vec<Candidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub easy: Option<Vec<Candidate>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard: Option<Vec<Candidate>>,
}

impl KindRow {
    fn order(&self, difficulty: Difficulty) -> &[Candidate] {
        match difficulty {
            Difficulty::Easy => self.easy.as_ref(),
            Difficulty::Hard => self.hard.as_ref(),
            Difficulty::Medium => None,
        }
        .unwrap_or(&self.order)
    }

    fn orders(&self) -> impl Iterator<Item = &Vec<Candidate>> {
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
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Skipped {
    pub model: String,
    pub why: &'static str,
    /// For `busier`: the use in percent its quota is on course to end its period with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_pct: Option<f64>,
}

impl Skipped {
    fn new(model: &str, why: &'static str) -> Self {
        Self { model: model.to_owned(), why, projected_pct: None }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pick {
    pub key: String,
    pub tier: Tier,
    /// Its place in the order: 1 is the first choice.
    pub rank: i64,
    /// The models before it that were passed over, and its equals that are busier, in the kind's order.
    pub skipped: Vec<Skipped>,
    pub pool: PoolState,
    pub effort: Option<CodexEffort>,
}

impl Pick {
    /// Which choice it is and why the others were passed over, for the start reply and `helper_routes`.
    pub(crate) fn reason(&self) -> String {
        let mut text = if self.rank == 1 { "1st choice".to_owned() } else { format!("choice {}", self.rank) };
        for skipped in &self.skipped {
            text.push_str(&format!(", {} ", skipped.model));
            match (skipped.why, skipped.projected_pct, self.pool.projected_pct) {
                ("busier", Some(busier), Some(own)) => text.push_str(&format!(
                    "is as good but on course to use {busier:.0}% of its quota by the reset, against {own:.0}%"
                )),
                ("near", ..) => text.push_str("is near its limit"),
                ("out", ..) => text.push_str("has no quota left"),
                ("off", ..) => text.push_str("is off"),
                ("no_reading", ..) => text.push_str("has no recent quota reading"),
                _ => text.push_str("is not available"),
            }
        }
        text
    }

    /// What its quota is on course to end its period with, then the most used of its windows now. `None`: no recent
    /// reading.
    fn load(&self) -> Option<(f64, i64)> {
        Some((self.pool.projected_pct?, self.pool.week.max(self.pool.five_hour).unwrap_or(0)))
    }
}

/// Of models that are equally good, in the kind's order, the one with the lowest load; the first of equal ones. A
/// model without a recent reading cannot be compared and keeps its place in the order. `passed`: the models passed
/// over so far, by rank.
fn least_burdened(mut peers: Vec<Pick>, passed: &[(i64, Skipped)]) -> Option<Pick> {
    let (best, _) = peers.iter().map(Pick::load).enumerate().reduce(|best, next| match (best.1, next.1) {
        (Some(least), Some(load)) if load < least => next,
        _ => best,
    })?;
    let mut pick = peers.remove(best);
    let mut skipped: Vec<_> = passed.iter().filter(|(rank, _)| *rank < pick.rank).cloned().collect();
    for peer in &peers {
        match (peer.load(), pick.load()) {
            (Some(load), Some(least)) if load > least => skipped.push((peer.rank, Skipped {
                projected_pct: peer.pool.projected_pct, ..Skipped::new(&peer.key, "busier")
            })),
            _ if peer.rank < pick.rank => skipped.push((peer.rank, Skipped::new(&peer.key, "no_reading"))),
            _ => {}
        }
    }
    skipped.sort_by_key(|(rank, _)| *rank);
    pick.skipped = skipped.into_iter().map(|(_, skipped)| skipped).collect();
    Some(pick)
}

/// What the start of a helper knows about the installed programs.
#[derive(Clone, Copy)]
pub(crate) struct Installed<'a> {
    pub templates: &'a [core::Template],
    pub catalog: &'a Catalog,
    /// The template whose offered models were read, and those models. `None`: not known, which excludes nothing.
    pub discovered: Option<(&'a str, &'a [String])>,
    /// Every tool call must be reviewed: only Claude Code may start, not a Claude model in another program.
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
        let usable = |what: &str, order: &[&str]| {
            if let Some(unknown) = order.iter().find(|key| !self.models.contains_key(**key)) {
                return Err(format!("{what} names {unknown:?}, which is not a listed model"));
            }
            if !order.iter().any(|key| self.models[*key].enabled && !self.models[*key].optional) {
                return Err(format!("{what} needs at least one model that is on and not optional"));
            }
            Ok(())
        };
        for kind in Kind::ALL {
            let row = self.kinds.get(&kind).ok_or_else(|| format!("{} is missing", kind.name()))?;
            for order in row.orders() {
                usable(kind.name(), &order.iter().map(|entry| entry.key.as_str()).collect::<Vec<_>>())?;
                if order.iter().filter_map(|entry| entry.tier).any(|tier| !(1..=WORST_TIER).contains(&tier)) {
                    return Err(format!("{} needs quality tiers from 1 (the best) to {WORST_TIER}", kind.name()));
                }
                if let Some(pair) = tiers(order).windows(2).find(|pair| pair[1].0 < pair[0].0) {
                    return Err(format!(
                        "{} lists {:?} after {:?}, which has a worse quality tier: put the better one first",
                        kind.name(), pair[1].1, pair[0].1
                    ));
                }
            }
        }
        usable("review", &self.review.order.iter().map(String::as_str).collect::<Vec<_>>())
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

    /// The least burdened model (`least_burdened`) of the best quality tier that has one which can start and has
    /// room; else that of the best tier with one near its limit.
    pub(crate) fn route(
        &self, db: &Connection, kind: Kind, difficulty: Difficulty, installed: Installed<'_>, now: i64,
    ) -> Result<Pick, String> {
        let row = self.row(kind);
        let order: Vec<(i64, (u32, &str))> = (1..).zip(tiers(row.order(difficulty))).collect();
        let mut passed: Vec<(i64, Skipped)> = Vec::new();
        let mut near: Option<Pick> = None;
        let mut resets: Vec<i64> = Vec::new();
        for peers in order.chunk_by(|(_, a), (_, b)| a.0 == b.0) {
            let (mut with_room, mut tight) = (Vec::new(), Vec::new());
            for &(rank, (_, key)) in peers {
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
                    && !installed.templates.iter().any(|t| t.name == tier.template && crate::runtimes::tool_review_program(&t.command) == Some("claude"))
                {
                    Some("tool_review")
                } else {
                    None
                };
                if let Some(why) = refusal {
                    passed.push((rank, Skipped::new(key, why)));
                    continue;
                }
                let pool = crate::ai_quota::pool_state(db, &tier.template, &tier.model, self.near, now)
                    .map_err(|_| super::STORAGE)?;
                if pool.level == PoolLevel::Out {
                    resets.extend(pool.resets_ms);
                    passed.push((rank, Skipped::new(key, "out")));
                    continue;
                }
                if model.optional && pool.unknown {
                    passed.push((rank, Skipped::new(key, "no_reading")));
                    continue;
                }
                let has_room = pool.level == PoolLevel::Ok || row.spend_near_limit;
                let pick = Pick {
                    key: key.to_owned(), tier, rank, skipped: Vec::new(), effort: model.effort.get(&difficulty).cloned(), pool,
                };
                if has_room { with_room.push(pick) } else { tight.push(pick) }
            }
            let near_here: Vec<_> = tight.iter().map(|pick| (pick.rank, Skipped::new(&pick.key, "near"))).collect();
            if near.is_none() {
                near = least_burdened(tight, &passed);
            }
            passed.extend(near_here);
            if let Some(pick) = least_burdened(with_room, &passed) {
                return Ok(pick);
            }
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
        // A model that is off, or optional, may name a program that is not installed (any more).
        if let Some((key, model)) = next.models.iter().find(|(_, m)| m.enabled && !m.optional && fit(templates, catalog, &m.tier()).is_err()) {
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
                "\n- {key}{}: {}, week {}%, 5 hours {}%{}",
                if model.enabled { "" } else { " (off)" },
                if pool["unknown"] == true { "no recent reading" } else { pool["level"].as_str().unwrap_or("unknown") },
                use_of("week"), use_of("five_hour"),
                pool["projected_pct"].as_f64().map_or_else(String::new, |pct| format!(", on course for {pct:.0}% by the reset")),
            ));
        }
        text
    }
}

/// The matrix rows that need `template`, for the check before an AI account is removed. An optional row does not.
pub(crate) fn accounts_in_use(db: &Connection, template: &str) -> Vec<String> {
    let matrix = Matrix::load(db).0;
    matrix.models.iter().filter(|(_, m)| m.template == template && !m.optional).map(|(key, _)| format!("Helper kinds: {key}")).collect()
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
        put(db, provider, &value);
    }

    fn put(db: &Connection, provider: &str, reading: &Value) {
        db.execute("INSERT INTO codex_quota(core_id,account_id,reading) VALUES('core',?1,?2) ON CONFLICT(core_id,account_id) DO UPDATE SET reading=excluded.reading",
            params![format!("{provider}:"), reading.to_string()]).unwrap();
    }

    /// A reading of now. Each window: its use in percent, and the hours until it resets.
    fn windows(db: &Connection, provider: &str, five_hour: (i64, i64), week: (i64, i64)) {
        let now = crate::history::now();
        let window = |(used, left): (i64, i64), mins: i64| json!({"used_percent": used, "window_mins": mins, "resets_at": (now + left * HOUR) / 1000});
        put(db, provider, &json!({"provider": provider, "updated_ms": now, "primary": window(five_hour, 300), "secondary": window(week, 10_080)}));
    }

    /// A model that could start, on course for `load.0` percent with `load.1` percent used now.
    fn peer(key: &str, rank: i64, load: Option<(f64, i64)>) -> Pick {
        Pick {
            key: key.into(),
            tier: Tier { template: "fixture".into(), model: key.into() },
            rank,
            skipped: Vec::new(),
            pool: PoolState {
                pool: None, level: PoolLevel::Ok, unknown: load.is_none(), week: load.map(|load| load.1), five_hour: None,
                projected_pct: load.map(|load| load.0), resets_ms: None,
            },
            effort: None,
        }
    }

    fn with(test: impl Fn(&mut Connection, &[core::Template], &Catalog)) {
        let (_scratch, history) = crate::bots::testing::journal(&["Main"]);
        let (codex, catalog) = crate::bots::testing::codex_catalog(&history);
        let templates = [codex, template("swarmhub-claude", "run-claude"), template("swarmhub-antigravity", "run-antigravity")];
        let mut db = history.db().unwrap();
        test(&mut db, &templates, &catalog);
    }

    fn pick(db: &Connection, matrix: &Matrix, templates: &[core::Template], catalog: &Catalog, kind: Kind) -> Result<Pick, String> {
        pick_at(db, matrix, templates, catalog, kind, matrix.row(kind).difficulty)
    }

    fn pick_at(
        db: &Connection, matrix: &Matrix, templates: &[core::Template], catalog: &Catalog, kind: Kind, difficulty: Difficulty,
    ) -> Result<Pick, String> {
        let installed = Installed { templates, catalog, discovered: None, tool_review: false };
        matrix.route(db, kind, difficulty, installed, crate::history::now())
    }

    /// A made-up second Antigravity account. Its id has the form of a managed account's, so its quota is its own.
    const EXTRA: &str = "swarmhub-agy-123456abcdef";

    /// The built-in matrix with that account last in every kind's orders, as an owner may add one for spillover.
    fn with_extra_account() -> Matrix {
        let mut matrix = Matrix::built_in();
        let extra = Model { template: EXTRA.into(), optional: true, ..matrix.models["neon-high"].clone() };
        matrix.models.insert("neon-high-extra".into(), extra);
        for row in matrix.kinds.values_mut() {
            for order in [Some(&mut row.order), row.easy.as_mut(), row.hard.as_mut()].into_iter().flatten() {
                order.push(Candidate { key: "neon-high-extra".into(), tier: None });
            }
        }
        matrix
    }

    /// A reading of the second Antigravity account's Gemini quota, `age` ms old.
    fn extra_reading(db: &Connection, week: i64, age: i64) {
        let now = crate::history::now();
        let value = json!({"provider": "Antigravity Gemini", "template": EXTRA, "updated_ms": now - age,
            "secondary": {"used_percent": week, "window_mins": 10080, "resets_at": (now + 48 * HOUR) / 1000}});
        db.execute("INSERT INTO codex_quota(core_id,account_id,reading) VALUES('core',?1,?2) ON CONFLICT(core_id,account_id) DO UPDATE SET reading=excluded.reading",
            params![EXTRA, value.to_string()]).unwrap();
    }

    fn equal_tier_one(models: &[&str]) -> Vec<Candidate> {
        models.iter().map(|key| Candidate { key: (*key).into(), tier: Some(1) }).collect()
    }

    #[test]
    fn opus_is_used_only_for_vision_video_3d_and_other_kinds_route_to_gemini() {
        with(|db, templates, catalog| {
            let matrix = Matrix::built_in();
            let key = |kind, difficulty| pick_at(db, &matrix, templates, catalog, kind, difficulty).unwrap().key;
            // Even when Claude is nearly idle and Gemini is busier, non-video/3D kinds stay off Opus.
            windows(db, "Claude", (1, 4), (0, 100));
            windows(db, "Antigravity Gemini", (12, 4), (0, 100));
            for difficulty in [Difficulty::Easy, Difficulty::Medium, Difficulty::Hard] {
                assert_eq!(key(Kind::VisionVideo3d, difficulty), "opus", "{difficulty:?}");
                assert_eq!(key(Kind::ArchitectureReview, difficulty), "neon-high", "{difficulty:?}");
                assert_eq!(key(Kind::WritingPl, difficulty), "neon-high", "{difficulty:?}");
                assert_eq!(key(Kind::OpsQuick, difficulty), "helium-high", "{difficulty:?}");
            }
            assert_eq!(key(Kind::Coding, Difficulty::Easy), "neon-medium");
            assert_eq!(key(Kind::Coding, Difficulty::Medium), "neon-high");
            assert_eq!(key(Kind::Coding, Difficulty::Hard), "neon-high");
            assert_eq!(key(Kind::ResearchLongCtx, Difficulty::Easy), "neon-medium");
            assert_eq!(key(Kind::ResearchLongCtx, Difficulty::Medium), "neon-high");
            assert_eq!(key(Kind::ResearchLongCtx, Difficulty::Hard), "neon-high");

            for kind in Kind::ALL {
                let row = matrix.row(kind);
                let has_opus = row.orders().flatten().any(|c| matches!(c.key.as_str(), "opus" | "ag-opus"));
                assert_eq!(has_opus, kind == Kind::VisionVideo3d, "{kind:?}");
            }
            assert!(!matrix.review.order.iter().any(|key| matches!(key.as_str(), "opus" | "ag-opus")));
            assert!(matrix.review.effort.is_empty());
        });
    }

    #[test]
    fn when_antigravity_is_out_non_video_kinds_fall_back_to_sonnet_never_opus() {
        with(|db, templates, catalog| {
            let matrix = Matrix::built_in();
            let sonnet = &matrix.models["sonnet"];
            assert_eq!(
                (sonnet.template.as_str(), sonnet.model.as_str(), sonnet.weight, sonnet.enabled, sonnet.optional),
                ("swarmhub-claude", "sonnet", 2, true, false)
            );
            assert_eq!(matrix.review.order, ["neon-high", "ag-sonnet", "sonnet"]);
            assert!(matrix.review.effort.is_empty());

            reading(db, "Antigravity Gemini", 100, 0, 48 * HOUR, 0);
            reading(db, "Antigravity Claude and GPT", 100, 0, 48 * HOUR, 0);
            reading(db, "Claude", 20, 10, 48 * HOUR, 0);

            for difficulty in [Difficulty::Easy, Difficulty::Medium, Difficulty::Hard] {
                let coding = pick_at(db, &matrix, templates, catalog, Kind::Coding, difficulty).unwrap();
                assert_eq!(
                    (coding.key.as_str(), coding.tier.template.as_str(), coding.tier.model.as_str()),
                    ("sonnet", "swarmhub-claude", "sonnet"),
                    "{difficulty:?}"
                );
                assert_ne!(coding.key, "opus");
            }
            for (kind, difficulty) in [
                (Kind::ArchitectureReview, Difficulty::Hard),
                (Kind::ResearchLongCtx, Difficulty::Medium),
                (Kind::ResearchLongCtx, Difficulty::Easy),
                (Kind::WritingPl, Difficulty::Easy),
            ] {
                let fallback = pick_at(db, &matrix, templates, catalog, kind, difficulty).unwrap();
                assert_eq!(
                    (fallback.key.as_str(), fallback.tier.template.as_str(), fallback.tier.model.as_str()),
                    ("sonnet", "swarmhub-claude", "sonnet"),
                    "{kind:?} {difficulty:?}"
                );
            }

            let video = pick(db, &matrix, templates, catalog, Kind::VisionVideo3d).unwrap();
            assert_eq!(
                (video.key.as_str(), video.tier.template.as_str(), video.tier.model.as_str()),
                ("opus", "swarmhub-claude", "opus")
            );
        });
    }

    #[test]
    fn antigravitys_claude_pool_takes_over_when_opus_or_gemini_is_out() {
        with(|db, templates, catalog| {
            let matrix = Matrix::built_in();
            for (key, model) in [("ag-opus", "claude-opus-5-5-high"), ("ag-sonnet", "claude-sonnet-5-5-medium")] {
                let row = &matrix.models[key];
                assert_eq!((row.template.as_str(), row.model.as_str(), row.enabled, row.optional), ("swarmhub-antigravity", model, true, false));
            }
            let key = |kind, difficulty| pick_at(db, &matrix, templates, catalog, kind, difficulty).unwrap().key;
            reading(db, "Claude", 100, 0, 48 * HOUR, 0);
            assert_eq!(key(Kind::VisionVideo3d, Difficulty::Hard), "ag-opus");
            assert_eq!(key(Kind::Coding, Difficulty::Hard), "neon-high");
            assert_eq!(key(Kind::ArchitectureReview, Difficulty::Hard), "neon-high");
            assert_eq!(key(Kind::Coding, Difficulty::Medium), "neon-high");
            reading(db, "Antigravity Gemini", 100, 0, 48 * HOUR, 0);
            assert_eq!(key(Kind::VisionVideo3d, Difficulty::Hard), "ag-opus");
            assert_eq!(key(Kind::Coding, Difficulty::Medium), "ag-sonnet");
            assert_eq!(key(Kind::ArchitectureReview, Difficulty::Hard), "ag-sonnet");
            assert_eq!(key(Kind::OpsQuick, Difficulty::Easy), "ag-sonnet");
            reading(db, "Antigravity Claude and GPT", 100, 0, 48 * HOUR, 0);
            assert!(pick(db, &matrix, templates, catalog, Kind::Coding).is_err());
            assert!(pick(db, &matrix, templates, catalog, Kind::VisionVideo3d).is_err());
        });
    }

    #[test]
    fn the_second_antigravity_account_takes_what_is_left_over_and_nothing_depends_on_it() {
        assert!(Matrix::built_in().models.values().all(|model| !model.optional), "a server adds its own extra account");
        with(|db, templates, catalog| {
            let matrix = with_extra_account();
            assert_eq!(matrix.check(), Ok(()));
            let mut both = templates.to_vec();
            both.push(template(EXTRA, "run-antigravity"));
            assert!(fit(&both, catalog, &matrix.models["neon-high-extra"].tier()).is_ok());
            let why = |pick: &Pick| pick.skipped.iter().find(|s| s.model == "neon-high-extra").map(|s| s.why);

            extra_reading(db, 5, 0);
            assert_eq!(pick(db, &matrix, &both, catalog, Kind::OpsQuick).unwrap().key, "helium-high", "the main accounts go first");
            for provider in ["Claude", "Antigravity Gemini", "Antigravity Claude and GPT"] {
                reading(db, provider, 100, 0, 48 * HOUR, 0);
            }
            for kind in Kind::ALL {
                for difficulty in [Difficulty::Easy, Difficulty::Medium, Difficulty::Hard] {
                    let spill = pick_at(db, &matrix, &both, catalog, kind, difficulty).unwrap();
                    assert_eq!((spill.key.as_str(), spill.tier.template.as_str()), ("neon-high-extra", EXTRA), "{kind:?} {difficulty:?}");
                    // Without the account the answer is the usual one: when there is quota again.
                    let refused = pick_at(db, &matrix, templates, catalog, kind, difficulty).unwrap_err();
                    assert!(refused.contains("has quota left. Next reset"), "{refused}");
                }
            }
            // An account that ended is not read any more, and one that is used up or off is skipped too.
            extra_reading(db, 5, 25 * HOUR);
            assert!(pick(db, &matrix, &both, catalog, Kind::Coding).is_err());
            extra_reading(db, 100, 0);
            assert!(pick(db, &matrix, &both, catalog, Kind::Coding).is_err());
            extra_reading(db, 5, 0);
            let mut off = matrix.clone();
            off.models.get_mut("neon-high-extra").unwrap().enabled = false;
            assert!(off.check().is_ok() && pick(db, &off, &both, catalog, Kind::Coding).is_err());

            // First in an order it is still only skipped.
            reading(db, "Claude", 10, 0, 48 * HOUR, 0);
            let mut first = matrix.clone();
            first.kinds.get_mut(&Kind::Coding).unwrap().order = ["neon-high-extra", "opus"]
                .map(|key| Candidate { key: key.into(), tier: None }).to_vec();
            let missing = pick(db, &first, templates, catalog, Kind::Coding).unwrap();
            assert_eq!((missing.key.as_str(), why(&missing)), ("opus", Some("unavailable")));
            extra_reading(db, 5, 25 * HOUR);
            let ended = pick(db, &first, &both, catalog, Kind::Coding).unwrap();
            assert_eq!((ended.key.as_str(), why(&ended)), ("opus", Some("no_reading")));

            // It holds up neither a save without its template nor the removal of the account.
            assert!(Matrix::save(matrix.clone(), db, templates, catalog, false).is_ok());
            assert!(accounts_in_use(db, EXTRA).is_empty() && !accounts_in_use(db, "swarmhub-antigravity").is_empty());
            // An order may not consist of it alone.
            first.kinds.get_mut(&Kind::Coding).unwrap().order.truncate(1);
            assert!(first.check().unwrap_err().contains("not optional"));
        });
    }

    #[test]
    fn each_kind_starts_on_its_first_choice_while_every_pool_has_room() {
        with(|db, templates, catalog| {
            let matrix = Matrix::built_in();
            assert!(matrix.check().is_ok() && !matrix.enabled && !matrix.review.allow_same_provider);
            for (kind, first) in [
                (Kind::VisionVideo3d, "opus"), (Kind::Coding, "neon-high"), (Kind::ArchitectureReview, "neon-high"),
                (Kind::ResearchLongCtx, "neon-high"), (Kind::OpsQuick, "helium-high"), (Kind::WritingPl, "neon-high"),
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
            reading(db, "Antigravity Gemini", 86, 10, 48 * HOUR, 0);
            let coding = pick(db, &matrix, templates, catalog, Kind::Coding).unwrap();
            assert_eq!((coding.key.as_str(), coding.rank), ("ag-sonnet", 3));
            assert_eq!(coding.skipped, [Skipped::new("neon-high", "near"), Skipped::new("neon-medium", "near")]);
            assert!(coding.reason().contains("neon-high is near its limit"));
            assert_eq!(pick(db, &matrix, templates, catalog, Kind::ArchitectureReview).unwrap().key, "neon-high");

            reading(db, "Claude", 86, 10, 48 * HOUR, 0);
            assert_eq!(pick(db, &matrix, templates, catalog, Kind::VisionVideo3d).unwrap().key, "opus");

            reading(db, "Claude", 100, 10, 48 * HOUR, 0);
            let video = pick(db, &matrix, templates, catalog, Kind::VisionVideo3d).unwrap();
            assert_eq!(video.key, "ag-opus");
            assert_eq!(video.skipped.iter().map(|s| (s.model.as_str(), s.why)).collect::<Vec<_>>(), [("opus", "out")]);

            reading(db, "Antigravity Gemini", 100, 10, 24 * HOUR, 0);
            // The other Antigravity group keeps its room.
            assert_eq!(pick(db, &matrix, templates, catalog, Kind::Coding).unwrap().key, "ag-sonnet");
            let state = |model: &str| crate::ai_quota::pool_state(db, "swarmhub-antigravity", model, matrix.near, crate::history::now()).unwrap().level;
            assert_eq!((state("gemini-4-neon-high"), state("claude-sonnet-5-5-medium")), (PoolLevel::Out, PoolLevel::Ok));
            reading(db, "Antigravity Claude and GPT", 100, 10, 24 * HOUR, 0);
            let refused = pick(db, &matrix, templates, catalog, Kind::Coding).unwrap_err();
            assert!(refused.contains("No flat-rate model for coding has quota left. Next reset: 2"), "{refused}");

            // When both Claude and Antigravity Claude are out, video/3D falls back to Gemini.
            reading(db, "Antigravity Gemini", 10, 10, 24 * HOUR, 0);
            let fallback = pick(db, &matrix, templates, catalog, Kind::VisionVideo3d).unwrap();
            assert_eq!(fallback.key, "neon-high");
            assert_eq!(
                fallback.skipped.iter().map(|s| (s.model.as_str(), s.why)).collect::<Vec<_>>(),
                [("opus", "out"), ("ag-opus", "out"), ("astra", "off")]
            );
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
    fn of_equal_models_the_one_that_ends_its_period_less_used_starts() {
        with(|db, templates, catalog| {
            let mut matrix = Matrix::built_in();
            matrix.kinds.get_mut(&Kind::Coding).unwrap().order = equal_tier_one(&["opus", "neon-high"]);
            let coding = || pick(db, &matrix, templates, catalog, Kind::Coding).unwrap();
            // Both have used 40% of their five hours: one with an hour left, one with four.
            windows(db, "Claude", (40, 1), (0, 100));
            windows(db, "Antigravity Gemini", (40, 4), (0, 100));
            let first = coding();
            assert_eq!((first.key.as_str(), first.rank, first.pool.projected_pct), ("opus", 1, Some(50.0)));
            assert_eq!(first.reason(), "1st choice, neon-high is as good but on course to use 200% of its quota by the reset, against 50%");
            windows(db, "Claude", (40, 4), (0, 100));
            windows(db, "Antigravity Gemini", (40, 1), (0, 100));
            let second = coding();
            assert_eq!((second.key.as_str(), second.rank), ("neon-high", 2));
            assert_eq!(second.skipped.iter().map(|s| (s.model.as_str(), s.why)).collect::<Vec<_>>(), [("opus", "busier")]);
            assert!(second.skipped[0].projected_pct.is_some_and(|pct| (pct - 200.0).abs() < 1.0), "{:?}", second.skipped);
            assert!(second.reason().starts_with("choice 2, opus is as good but on course to use 200%"), "{}", second.reason());
        });
    }

    #[test]
    fn the_more_strained_of_the_five_hours_and_the_week_counts() {
        with(|db, templates, catalog| {
            let mut matrix = Matrix::built_in();
            // A kind with equals that may spend a pool near its limit, so only the projection decides.
            let writing = matrix.kinds.get_mut(&Kind::WritingPl).unwrap();
            writing.order = equal_tier_one(&["opus", "neon-high"]);
            writing.spend_near_limit = true;
            let audit = || pick(db, &matrix, templates, catalog, Kind::WritingPl).unwrap().key;
            windows(db, "Claude", (10, 4), (85, 6 * 24));
            windows(db, "Antigravity Gemini", (35, 1), (30, 3 * 24));
            assert_eq!(audit(), "neon-high", "a week that is nearly gone on its first day");
            windows(db, "Claude", (10, 4), (60, 2 * 24));
            windows(db, "Antigravity Gemini", (80, 4), (5, 3 * 24));
            assert_eq!(audit(), "opus", "five hours that are nearly gone in the first");
        });
    }

    #[test]
    fn a_better_tier_goes_first_however_busy_until_it_is_out() {
        with(|db, templates, catalog| {
            let matrix = Matrix::built_in();
            let key = |kind: Kind| pick(db, &matrix, templates, catalog, kind).unwrap().key;
            // On course for 60% against 5%: Opus is the better tier for video/3D, while non-video kinds use Gemini.
            windows(db, "Claude", (12, 4), (0, 100));
            windows(db, "Antigravity Gemini", (1, 4), (0, 100));
            assert_eq!((key(Kind::VisionVideo3d).as_str(), key(Kind::WritingPl).as_str()), ("opus", "neon-high"));
            windows(db, "Claude", (60, 4), (0, 100));
            assert_eq!(key(Kind::VisionVideo3d), "opus", "on course for 300%, with room now");
            windows(db, "Claude", (100, 4), (0, 100));
            assert_eq!(key(Kind::VisionVideo3d), "ag-opus");
            windows(db, "Antigravity Claude and GPT", (100, 4), (0, 100));
            assert_eq!(key(Kind::VisionVideo3d), "neon-high");
            assert_eq!(key(Kind::Coding), "neon-high");
        });
    }

    #[test]
    fn a_model_without_a_recent_reading_keeps_its_place_in_the_order() {
        with(|db, templates, catalog| {
            let mut matrix = Matrix::built_in();
            matrix.kinds.get_mut(&Kind::WritingPl).unwrap().order = equal_tier_one(&["opus", "neon-high"]);
            let writing = || pick(db, &matrix, templates, catalog, Kind::WritingPl).unwrap();
            windows(db, "Antigravity Gemini", (1, 1), (1, 24));
            assert_eq!(writing().key, "opus", "no reading of the first");
            windows(db, "Claude", (40, 4), (0, 100));
            reading(db, "Antigravity Gemini", 1, 1, 24 * HOUR, 25 * HOUR);
            assert_eq!((writing().key.as_str(), writing().skipped.len()), ("opus", 0), "an old reading of the second");
            // Nothing that is unknown opens a pool that is known to be used up.
            windows(db, "Claude", (100, 4), (0, 100));
            assert_eq!((writing().key.as_str(), writing().skipped), ("neon-high", vec![Skipped::new("opus", "out")]));
        });
        let chosen = |peers: Vec<Pick>| {
            let pick = least_burdened(peers, &[]).unwrap();
            (pick.key, pick.skipped.iter().map(|s| (s.model.clone(), s.why)).collect::<Vec<_>>())
        };
        let passed = |model: &str, why: &'static str| (model.to_owned(), why);
        assert_eq!(
            chosen(vec![peer("a", 1, Some((90.0, 9))), peer("b", 2, None), peer("c", 3, Some((10.0, 9)))]),
            ("c".to_owned(), vec![passed("a", "busier"), passed("b", "no_reading")])
        );
        assert_eq!(chosen(vec![peer("a", 1, None), peer("b", 2, Some((10.0, 9)))]), ("a".to_owned(), vec![]));
        assert!(least_burdened(Vec::new(), &[]).is_none());
    }

    #[test]
    fn equal_loads_go_to_the_less_used_one_and_then_to_the_first() {
        with(|db, templates, catalog| {
            let mut matrix = Matrix::built_in();
            matrix.kinds.get_mut(&Kind::Coding).unwrap().order = equal_tier_one(&["opus", "neon-high"]);
            let coding = || pick(db, &matrix, templates, catalog, Kind::Coding).unwrap();
            // Both are on course for 50%.
            windows(db, "Claude", (40, 1), (0, 100));
            windows(db, "Antigravity Gemini", (20, 3), (0, 100));
            assert_eq!(coding().key, "neon-high");
            windows(db, "Antigravity Gemini", (40, 1), (0, 100));
            for _ in 0..3 {
                let pick = coding();
                assert_eq!((pick.key.as_str(), pick.skipped.len(), pick.reason().as_str()), ("opus", 0, "1st choice"));
            }
        });
    }

    #[test]
    fn a_matrix_saved_before_there_were_tiers_is_still_a_strict_order() {
        with(|db, templates, catalog| {
            let mut old = serde_json::to_value(Matrix::built_in()).unwrap();
            assert_eq!(old["kinds"]["coding"]["order"][0], json!("neon-high"));
            assert_eq!(old["kinds"]["vision_video_3d"]["order"], json!(["opus", "ag-opus", "astra", "neon-high"]));
            for (kind, order) in [
                ("coding", json!(["opus", "neon-high", "neon-medium"])), ("architecture_review", json!(["opus", "neon-high"])),
                ("writing_pl", json!(["opus", "neon-high"])),
            ] {
                old["kinds"][kind]["order"] = order;
            }
            db.execute("INSERT INTO bot_state(key,value) VALUES(?1,?2)", params![KEY, old.to_string()]).unwrap();
            let (matrix, problem) = Matrix::load(db);
            assert_eq!(problem, None);
            assert_eq!(serde_json::to_value(&matrix).unwrap(), old, "it is written back as it was");
            windows(db, "Claude", (40, 4), (0, 100));
            windows(db, "Antigravity Gemini", (1, 1), (0, 100));
            assert_eq!(pick(db, &matrix, templates, catalog, Kind::Coding).unwrap().key, "opus");
        });
    }

    #[test]
    fn tiers_go_from_the_best_to_the_worst() {
        with(|db, templates, catalog| {
            let mut save = |order: Value| {
                let change = json!({"rev": Matrix::load(db).0.rev, "kinds": {"coding": {"order": order}}});
                let next = Matrix::load(db).0.merged(&change.to_string())?;
                match Matrix::save(next, db, templates, catalog, true) {
                    Ok(saved) => Ok(tiers(&saved.row(Kind::Coding).order).into_iter().map(|(tier, key)| (tier, key.to_owned())).collect::<Vec<_>>()),
                    Err(SaveError::Refused(why)) => Err(why),
                    Err(_) => Err("not saved".to_owned()),
                }
            };
            let mixed = save(json!([{"model": "neon-high", "tier": 2}, {"model": "opus", "tier": 2}, "neon-medium", {"model": "hydrogen-medium"}])).unwrap();
            assert_eq!(mixed, [(2, "neon-high".to_owned()), (2, "opus".into()), (3, "neon-medium".into()), (4, "hydrogen-medium".into())]);
            for (order, why) in [
                (json!(["neon-high", "neon-medium", {"model": "opus", "tier": 1}]), "worse quality tier"),
                (json!([{"model": "opus", "tier": 0}]), "from 1 (the best)"),
                (json!([{"model": "opus", "tier": 100}]), "from 1 (the best)"),
                (json!([{"model": "opus", "level": 1}]), "share a tier"),
                (json!([{"model": "missing", "tier": 1}]), "not a listed model"),
            ] {
                let refused = save(order).unwrap_err();
                assert!(refused.contains(why), "{refused}");
            }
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
            let installed = Installed { templates, catalog, discovered: None, tool_review: true };
            let video = matrix.route(db, Kind::VisionVideo3d, Difficulty::Hard, installed, crate::history::now()).unwrap();
            assert_eq!(
                (video.key.as_str(), video.tier.template.as_str(), video.tier.model.as_str()),
                ("opus", "swarmhub-claude", "opus")
            );
            for (kind, difficulty) in [
                (Kind::Coding, Difficulty::Medium),
                (Kind::Coding, Difficulty::Easy),
                (Kind::ResearchLongCtx, Difficulty::Medium),
                (Kind::ResearchLongCtx, Difficulty::Easy),
                (Kind::ArchitectureReview, Difficulty::Hard),
                (Kind::WritingPl, Difficulty::Easy),
            ] {
                let pick = matrix.route(db, kind, difficulty, installed, crate::history::now()).unwrap();
                assert_eq!(
                    (pick.key.as_str(), pick.tier.template.as_str(), pick.tier.model.as_str()),
                    ("sonnet", "swarmhub-claude", "sonnet"),
                    "{kind:?} {difficulty:?}"
                );
            }
            let coding = matrix.route(db, Kind::Coding, Difficulty::Medium, installed, crate::history::now()).unwrap();
            assert_eq!(
                coding.skipped,
                vec![
                    Skipped::new("neon-high", "tool_review"),
                    Skipped::new("neon-medium", "tool_review"),
                    Skipped::new("ag-sonnet", "tool_review"),
                ]
            );

            let offered = ["gemini-4-neon-medium".to_owned()];
            let installed = Installed { templates, catalog, discovered: Some(("swarmhub-antigravity", &offered)), tool_review: false };
            assert_eq!(matrix.route(db, Kind::ResearchLongCtx, Difficulty::Medium, installed, crate::history::now()).unwrap().key, "neon-medium");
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
                r#"{"rev":2,"models":{"opus":{"optional":true}}}"#,
                r#"{"kinds":{}}"#,
            ] {
                assert!(matches!(by_bot(db, refused), Err(SaveError::Refused(_))), "{refused}");
            }
            let off = by_bot(db, r#"{"rev":2,"kinds":{"coding":{"order":["neon-high","opus"]}},"models":{"hydrogen-medium":{"enabled":false}}}"#).ok().unwrap();
            assert_eq!(tiers(&off.row(Kind::Coding).order), [(1, "neon-high"), (2, "opus")], "names alone are a strict order");
            assert!(by_bot(db, r#"{"rev":3,"models":{"hydrogen-medium":{"enabled":true}}}"#).ok().unwrap().models["hydrogen-medium"].enabled);

            let mut carbon = Matrix::load(db).0;
            for banned in ["GEMINI-4-CARBON-HIGH", "gemini-pro-orchestrator"] {
                carbon.models.get_mut("astra").unwrap().model = banned.into();
                assert!(matches!(Matrix::save(carbon.clone(), db, templates, catalog, false), Err(SaveError::Refused(_))), "{banned}");
            }
            carbon.models.get_mut("astra").unwrap().model = "gemini-pro-orchestrator-neon".into();
            assert!(Matrix::save(carbon, db, templates, catalog, false).is_ok());
        });
    }
}
