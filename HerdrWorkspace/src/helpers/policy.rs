//! `helper-policy.json`, next to the workspace database: what a helper of each difficulty runs on.
//!
//! The workspace owner writes this file, by hand or through `/api/helper-policy` (`settings`). An agent names
//! only the difficulty; the template, the model, the number of helpers one agent may have running and how long an
//! answered helper stays come from here and are read again for every request.

use crate::{core::valid_name, runtimes::CodexEffort};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub(crate) const FILE: &str = "helper-policy.json";
const MAX_FILE: u64 = 16 * 1024;
pub(crate) const MAX_RUNNING: usize = 16;
/// How long an answered helper stays before the workspace stops it, unless the file says otherwise.
pub(crate) const STOP_AFTER_SECONDS: u64 = 60;
pub(crate) const STOP_AFTER_RANGE: std::ops::RangeInclusive<u64> = 5..=86_400;
/// How long a helper may go without answering its latest task before the workspace stops it.
pub(crate) const STOP_UNANSWERED_AFTER_SECONDS: u64 = 1800;
pub(crate) const STOP_UNANSWERED_AFTER_RANGE: std::ops::RangeInclusive<u64> = 60..=604_800;
/// The same for a hard helper, unless the file says otherwise: long audits and builds take most of an hour.
pub(crate) const STOP_UNANSWERED_HARD_AFTER_SECONDS: u64 = 7200;

/// Why there is no policy to apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unusable {
    Missing,
    Invalid,
}

impl Unusable {
    /// For the agent that asked for a helper.
    pub(crate) fn for_agent(self) -> &'static str {
        match self {
            Self::Missing => {
                "Helpers are not enabled here: the workspace has no helper-policy.json. Do the task yourself."
            }
            Self::Invalid => {
                "Helpers are unavailable: the workspace's helper-policy.json is not a valid helper policy. Do the task yourself and tell the user."
            }
        }
    }

    /// For the person who owns the workspace.
    pub(crate) fn for_owner(self) -> &'static str {
        match self {
            Self::Missing => "No helper policy is saved, so agents cannot start helpers.",
            Self::Invalid => {
                "helper-policy.json is not a valid helper policy, so agents cannot start helpers. Saving a policy replaces the file."
            }
        }
    }
}

fn stop_after_default() -> u64 {
    STOP_AFTER_SECONDS
}

fn stop_unanswered_after_default() -> u64 {
    STOP_UNANSWERED_AFTER_SECONDS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Difficulty {
    Easy,
    Medium,
    Hard,
}

impl Difficulty {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "easy" => Ok(Self::Easy),
            "medium" => Ok(Self::Medium),
            "hard" => Ok(Self::Hard),
            _ => Err(format!(
                "Unknown difficulty {:?}. Use easy, medium or hard.",
                value.chars().take(40).collect::<String>()
            )),
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Easy => "easy",
            Self::Medium => "medium",
            Self::Hard => "hard",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Tier {
    pub template: String,
    pub model: String,
}

/// The id of "Orchestrator (Carbon)", which does not say that it is Carbon. `gemini-pro-orchestrator-neon` is Neon.
const CARBON_ALIAS: &str = "gemini-pro-orchestrator";

/// Models no helper may run on, whatever a setting says. Matches every spelling: `gemini-4-carbon-low`,
/// `GEMINI-4-CARBON-HIGH`, `google/gemini-4-carbon-low`, and `CARBON_ALIAS` alone or behind a provider.
pub(crate) fn banned_model(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.contains("carbon") || model.rsplit('/').next() == Some(CARBON_ALIAS)
}

/// Keep effort on policy tiers only. A bot’s model choice has its own independent override.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PolicyTier {
    #[serde(flatten)]
    pub(super) tier: Tier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) reasoning_effort: Option<CodexEffort>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
    /// How many helpers one agent may have running at once.
    pub max_running: usize,
    /// Seconds an idle helper stays after its answer was saved. Left out of the file: 60.
    #[serde(default = "stop_after_default")]
    pub stop_after_seconds: u64,
    /// Seconds after its latest task at which a helper that has not answered is stopped, stuck or still
    /// working. Left out of the file: 1800.
    #[serde(default = "stop_unanswered_after_default")]
    pub stop_unanswered_after_seconds: u64,
    /// The same for hard helpers. Left out of the file: the longer of `stop_unanswered_after_seconds` and 7200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_unanswered_hard_after_seconds: Option<u64>,
    /// Optional pinned tier for `--review` helpers; when set, overrides cross-provider selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<PolicyTier>,
    difficulties: BTreeMap<Difficulty, PolicyTier>,
}

/// Default concurrent helpers per agent when spawning on demand without a saved `helper-policy.json`.
pub(crate) const DEFAULT_ON_DEMAND_MAX_RUNNING: usize = 6;

impl Policy {
    /// Synthesizes a safe default policy when no `helper-policy.json` has been written yet so bots
    /// can spawn helper bots on demand using their own or default runtime.
    pub(crate) fn on_demand_default(tier: Tier) -> Self {
        let mut difficulties = BTreeMap::new();
        for level in [Difficulty::Easy, Difficulty::Medium, Difficulty::Hard] {
            difficulties.insert(
                level,
                PolicyTier { tier: tier.clone(), reasoning_effort: None },
            );
        }
        Self {
            max_running: DEFAULT_ON_DEMAND_MAX_RUNNING,
            stop_after_seconds: STOP_AFTER_SECONDS,
            stop_unanswered_after_seconds: STOP_UNANSWERED_AFTER_SECONDS,
            stop_unanswered_hard_after_seconds: None,
            review: None,
            difficulties,
        }
    }

    pub(crate) fn load(journal: &Path) -> Result<Self, Unusable> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(journal.with_file_name(FILE))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(Unusable::Missing),
            Err(_) => return Err(Unusable::Invalid),
        };
        if !file.metadata().is_ok_and(|meta| meta.is_file()) {
            return Err(Unusable::Invalid);
        }
        let mut bytes = Vec::new();
        if file.take(MAX_FILE + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_FILE
        {
            return Err(Unusable::Invalid);
        }
        Self::parse(&bytes).ok_or(Unusable::Invalid)
    }

    /// How long a helper stays after its answer, and how long without one, in seconds: also when there is no
    /// usable policy to say so.
    pub(crate) fn delays(journal: &Path) -> (u64, u64) {
        Self::load(journal).map_or(
            (STOP_AFTER_SECONDS, STOP_UNANSWERED_AFTER_SECONDS),
            |policy| {
                (
                    policy.stop_after_seconds,
                    policy.stop_unanswered_after_seconds,
                )
            },
        )
    }

    /// Seconds a helper of `difficulty` may go without answering its latest task.
    pub(crate) fn unanswered_after(&self, difficulty: Difficulty) -> u64 {
        match difficulty {
            Difficulty::Hard => self.stop_unanswered_hard_after_seconds.unwrap_or(
                self.stop_unanswered_after_seconds
                    .max(STOP_UNANSWERED_HARD_AFTER_SECONDS),
            ),
            Difficulty::Easy | Difficulty::Medium => self.stop_unanswered_after_seconds,
        }
    }

    /// How long a helper may go without an answer, for easy and medium helpers and for hard ones: also when there
    /// is no usable policy to say so.
    pub(crate) fn unanswered(journal: &Path) -> (u64, u64) {
        Self::load(journal).map_or(
            (STOP_UNANSWERED_AFTER_SECONDS, STOP_UNANSWERED_HARD_AFTER_SECONDS),
            |policy| {
                (
                    policy.unanswered_after(Difficulty::Medium),
                    policy.unanswered_after(Difficulty::Hard),
                )
            },
        )
    }

    /// Replaces the file in one step, in a form a person can still read and edit.
    pub(crate) fn save(&self, journal: &Path) -> io::Result<()> {
        let mut text = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        text.push(b'\n');
        let fresh = journal.with_file_name(format!("{FILE}.new"));
        // A leftover from an interrupted save, or anything else put in its place.
        match fs::remove_file(&fresh) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&fresh)?;
        file.write_all(&text)?;
        file.sync_all()?;
        fs::rename(fresh, journal.with_file_name(FILE))
    }

    pub(crate) fn tiers(&self) -> impl Iterator<Item = (Difficulty, &Tier)> {
        self.difficulties.iter().map(|(level, tier)| (*level, &tier.tier))
    }

    pub(crate) fn effort(&self, difficulty: Difficulty, selected: &Tier) -> Option<&CodexEffort> {
        let saved = self.difficulties.get(&difficulty)?;
        if &saved.tier != selected { return None }
        saved.reasoning_effort.as_ref()
    }

    pub(crate) fn review_tier(&self) -> Option<&Tier> {
        self.review.as_ref().map(|r| &r.tier)
    }

    pub(super) fn review_effort(&self, selected: &Tier) -> Option<&CodexEffort> {
        self.review.as_ref().filter(|r| &r.tier == selected)?.reasoning_effort.as_ref()
    }

    pub(super) fn preserve_efforts(&mut self, saved: &Policy, body: &serde_json::Value) {
        if let Some(review) = &mut self.review
            && body["review"].get("reasoning_effort").is_none()
        {
            review.reasoning_effort = saved.review_effort(&review.tier).cloned();
        }
        for (difficulty, current) in &mut self.difficulties {
            if body["difficulties"][difficulty.name()].get("reasoning_effort").is_none() {
                current.reasoning_effort = saved.effort(*difficulty, &current.tier).cloned();
            }
        }
    }

    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        let policy: Self = serde_json::from_slice(bytes).ok()?;
        let plain = |model: &str| {
            (1..=160).contains(&model.len())
                && !model.chars().any(|c| c.is_control() || c.is_whitespace())
        };
        let valid_tier = |tier: &Tier| valid_name(&tier.template) && plain(&tier.model);
        (policy.max_running <= MAX_RUNNING
            && STOP_AFTER_RANGE.contains(&policy.stop_after_seconds)
            && STOP_UNANSWERED_AFTER_RANGE.contains(&policy.stop_unanswered_after_seconds)
            && policy
                .stop_unanswered_hard_after_seconds
                .is_none_or(|seconds| STOP_UNANSWERED_AFTER_RANGE.contains(&seconds))
            && policy.difficulties.values().all(|d| valid_tier(&d.tier))
            && policy.review_tier().is_none_or(valid_tier))
        .then_some(policy)
    }

    pub(crate) fn tier(&self, difficulty: Difficulty) -> Result<&Tier, String> {
        self.difficulties.get(&difficulty).map(|d| &d.tier).ok_or_else(|| {
            let allowed: Vec<_> = self.difficulties.keys().map(|level| level.name()).collect();
            if allowed.is_empty() {
                "The workspace's helper policy does not allow any helpers.".to_owned()
            } else {
                format!(
                    "The workspace's helper policy does not allow {} helpers. Allowed: {}.",
                    difficulty.name(),
                    allowed.join(", ")
                )
            }
        })
    }

    /// Whether an agent with `running` helpers may start one more.
    pub(crate) fn admit(&self, running: usize) -> Result<(), String> {
        if running < self.max_running {
            return Ok(());
        }
        Err(match self.max_running {
            0 => "The workspace's helper policy allows no running helpers.".to_owned(),
            limit => format!(
                "You already have {running} helpers running and the limit is {limit}. A helper is stopped {} seconds after it answers: wait for one, or stop one you no longer need with `swarmhub-herdr helper stop NAME`, then try again.",
                self.stop_after_seconds
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"max_running":3,"difficulties":{
        "easy":{"template":"swarmhub-claude","model":"sonnet"},
        "medium":{"template":"swarmhub-codex","model":"gpt-6.1-sol"}}}"#;

    #[test]
    fn carbon_is_banned_under_every_name_and_neon_is_not() {
        for banned in [
            "gemini-4-carbon-low", "GEMINI-4-CARBON-HIGH", "google/gemini-4-carbon-low",
            "gemini-pro-orchestrator", "Gemini-Pro-Orchestrator", "google/gemini-pro-orchestrator",
        ] {
            assert!(banned_model(banned), "{banned}");
        }
        for allowed in [
            "gemini-pro-orchestrator-neon", "GEMINI-PRO-ORCHESTRATOR-NEON", "google/gemini-pro-orchestrator-neon",
            "gemini-4-neon-high", "claude-opus-5-5-high",
        ] {
            assert!(!banned_model(allowed), "{allowed}");
        }
    }

    #[test]
    fn the_policy_decides_template_and_model_for_a_difficulty() {
        let policy = Policy::parse(SAMPLE.as_bytes()).unwrap();
        assert_eq!(
            policy.tier(Difficulty::Easy).unwrap(),
            &Tier {
                template: "swarmhub-claude".into(),
                model: "sonnet".into()
            }
        );
        assert_eq!(
            policy.tier(Difficulty::Medium).unwrap().model,
            "gpt-6.1-sol"
        );
        // A difficulty the owner left out is refused, and the message names what is allowed.
        let refused = policy.tier(Difficulty::Hard).unwrap_err();
        assert!(refused.contains("hard") && refused.contains("easy, medium"));
        assert_eq!(Difficulty::parse("hard"), Ok(Difficulty::Hard));
        for unknown in ["", "Easy", "extreme", "easy "] {
            assert!(
                Difficulty::parse(unknown)
                    .unwrap_err()
                    .contains("easy, medium or hard")
            );
        }
    }

    #[test]
    fn the_limit_counts_running_helpers() {
        let policy = Policy::parse(SAMPLE.as_bytes()).unwrap();
        assert!(policy.admit(0).is_ok() && policy.admit(2).is_ok());
        let full = policy.admit(3).unwrap_err();
        assert!(
            full.contains("limit is 3") && full.contains("stopped 60 seconds after it answers")
        );
        assert!(policy.admit(9).is_err());
        let closed = Policy::parse(br#"{"max_running":0,"difficulties":{}}"#).unwrap();
        assert!(closed.admit(0).is_err());
        assert!(closed.tier(Difficulty::Easy).is_err());

        let fallback = Policy::on_demand_default(Tier {
            template: "swarmhub-claude".into(),
            model: "sonnet".into(),
        });
        assert_eq!(fallback.max_running, DEFAULT_ON_DEMAND_MAX_RUNNING);
        for level in [Difficulty::Easy, Difficulty::Medium, Difficulty::Hard] {
            assert_eq!(fallback.tier(level).unwrap().template, "swarmhub-claude");
        }
        assert!(fallback.admit(5).is_ok());
        assert!(fallback.admit(6).is_err());
    }

    #[test]
    fn hard_helpers_may_go_longer_without_an_answer() {
        assert_eq!(DEFAULT_ON_DEMAND_MAX_RUNNING, 6);
        let policy = Policy::parse(SAMPLE.as_bytes()).unwrap();
        assert_eq!(policy.unanswered_after(Difficulty::Easy), 1800);
        assert_eq!(policy.unanswered_after(Difficulty::Medium), 1800);
        assert_eq!(policy.unanswered_after(Difficulty::Hard), 7200);
        // A longer limit for every helper holds for hard ones too.
        let long = Policy::parse(br#"{"max_running":1,"stop_unanswered_after_seconds":10000,"difficulties":{}}"#).unwrap();
        assert_eq!(long.unanswered_after(Difficulty::Hard), 10000);
        // The owner can set the hard limit by itself, shorter as well.
        let own = Policy::parse(
            br#"{"max_running":1,"stop_unanswered_hard_after_seconds":900,"difficulties":{}}"#,
        )
        .unwrap();
        assert_eq!(
            (own.unanswered_after(Difficulty::Easy), own.unanswered_after(Difficulty::Hard)),
            (1800, 900)
        );
        for bad in [
            r#"{"max_running":1,"stop_unanswered_hard_after_seconds":59,"difficulties":{}}"#,
            r#"{"max_running":1,"stop_unanswered_hard_after_seconds":604801,"difficulties":{}}"#,
        ] {
            assert!(Policy::parse(bad.as_bytes()).is_none(), "{bad}");
        }
        // A policy saved without the hard limit is written back without it.
        let scratch = tempfile::tempdir().unwrap();
        let journal = scratch.path().join("workspace.sqlite3");
        assert_eq!(Policy::unanswered(&journal), (1800, 7200));
        policy.save(&journal).unwrap();
        let text = std::fs::read_to_string(scratch.path().join(FILE)).unwrap();
        assert!(!text.contains("hard_after"), "{text}");
        own.save(&journal).unwrap();
        assert_eq!(Policy::unanswered(&journal), (1800, 900));
    }

    #[test]
    fn refuses_policies_it_does_not_fully_understand() {
        for bad in [
            "",
            "[]",
            r#"{"difficulties":{}}"#,
            r#"{"max_running":17,"difficulties":{}}"#,
            r#"{"max_running":-1,"difficulties":{}}"#,
            r#"{"max_running":1,"difficulties":{},"extra":true}"#,
            r#"{"max_running":1,"stop_after_seconds":4,"difficulties":{}}"#,
            r#"{"max_running":1,"stop_after_seconds":86401,"difficulties":{}}"#,
            r#"{"max_running":1,"stop_after_seconds":"60","difficulties":{}}"#,
            r#"{"max_running":1,"stop_unanswered_after_seconds":59,"difficulties":{}}"#,
            r#"{"max_running":1,"stop_unanswered_after_seconds":604801,"difficulties":{}}"#,
            r#"{"max_running":1,"stop_unanswered_seconds":600,"difficulties":{}}"#,
            r#"{"max_running":1,"difficulties":{"extreme":{"template":"a","model":"b"}}}"#,
            r#"{"max_running":1,"difficulties":{"easy":{"template":"a"}}}"#,
            r#"{"max_running":1,"difficulties":{"easy":{"template":"Not Valid","model":"b"}}}"#,
            r#"{"max_running":1,"difficulties":{"easy":{"template":"a","model":"b c"}}}"#,
            r#"{"max_running":1,"difficulties":{"easy":{"template":"a","model":""}}}"#,
            r#"{"max_running":1,"difficulties":{"easy":{"template":"a","model":"b","args":"-x"}}}"#,
        ] {
            assert!(Policy::parse(bad.as_bytes()).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_missing_or_broken_file_is_reported_as_such() {
        let scratch = tempfile::tempdir().unwrap();
        let journal = scratch.path().join("workspace.sqlite3");
        assert_eq!(Policy::load(&journal).unwrap_err(), Unusable::Missing);
        assert_eq!(Policy::delays(&journal), (60, 1800));
        std::fs::write(scratch.path().join(FILE), "{").unwrap();
        assert_eq!(Policy::load(&journal).unwrap_err(), Unusable::Invalid);
        std::fs::write(scratch.path().join(FILE), SAMPLE).unwrap();
        let loaded = Policy::load(&journal).unwrap();
        // A file written before the delays existed keeps working, with the default delays.
        assert_eq!(
            (
                loaded.max_running,
                loaded.stop_after_seconds,
                loaded.stop_unanswered_after_seconds
            ),
            (3, 60, 1800)
        );
        std::fs::remove_file(scratch.path().join(FILE)).unwrap();
        std::os::unix::fs::symlink("/dev/null", scratch.path().join(FILE)).unwrap();
        assert_eq!(Policy::load(&journal).unwrap_err(), Unusable::Invalid);
    }

    #[test]
    fn a_saved_policy_reads_back_and_stays_editable_by_hand() {
        let scratch = tempfile::tempdir().unwrap();
        let journal = scratch.path().join("workspace.sqlite3");
        // Whatever sits at the two paths is replaced, a symbolic link included.
        std::os::unix::fs::symlink("/dev/null", scratch.path().join(FILE)).unwrap();
        std::fs::write(scratch.path().join(format!("{FILE}.new")), "left over").unwrap();
        let policy = Policy::parse(
            br#"{"max_running":2,"stop_after_seconds":90,"stop_unanswered_after_seconds":600,"difficulties":{"hard":{"template":"a","model":"b"}}}"#,
        )
        .unwrap();
        policy.save(&journal).unwrap();
        let text = std::fs::read_to_string(scratch.path().join(FILE)).unwrap();
        assert_eq!(
            text,
            "{\n  \"max_running\": 2,\n  \"stop_after_seconds\": 90,\n  \"stop_unanswered_after_seconds\": 600,\n  \"difficulties\": {\n    \"hard\": {\n      \"template\": \"a\",\n      \"model\": \"b\"\n    }\n  }\n}\n"
        );
        let loaded = Policy::load(&journal).unwrap();
        assert_eq!(
            (
                loaded.max_running,
                loaded.stop_after_seconds,
                loaded.tiers().count()
            ),
            (2, 90, 1)
        );
        assert!(!scratch.path().join(format!("{FILE}.new")).exists());
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(scratch.path().join(FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
    }

    #[test]
    fn review_tier_is_validated_and_round_tripped() {
        let with_review = br#"{"max_running":3,"review":{"template":"swarmhub-antigravity","model":"gemini-4-neon-medium"},"difficulties":{"easy":{"template":"swarmhub-claude","model":"sonnet"}}}"#;
        let policy = Policy::parse(with_review).unwrap();
        assert_eq!(
            policy.review_tier().cloned(),
            Some(Tier {
                template: "swarmhub-antigravity".into(),
                model: "gemini-4-neon-medium".into()
            })
        );
        // Save and reload preserves review; saving without review omits the key.
        let scratch = tempfile::tempdir().unwrap();
        let journal = scratch.path().join("workspace.sqlite3");
        policy.save(&journal).unwrap();
        let text = std::fs::read_to_string(scratch.path().join(FILE)).unwrap();
        assert!(text.contains("\"review\""), "{text}");
        assert_eq!(Policy::load(&journal).unwrap().review, policy.review);

        let without_review = Policy::parse(SAMPLE.as_bytes()).unwrap();
        assert_eq!(without_review.review, None);
        without_review.save(&journal).unwrap();
        let text_without = std::fs::read_to_string(scratch.path().join(FILE)).unwrap();
        assert!(!text_without.contains("\"review\""), "{text_without}");

        // Invalid review tiers are rejected just like invalid difficulties.
        for bad in [
            r#"{"max_running":1,"review":{"template":"Not Valid","model":"b"},"difficulties":{}}"#,
            r#"{"max_running":1,"review":{"template":"a","model":""},"difficulties":{}}"#,
            r#"{"max_running":1,"review":{"template":"a","model":" gemini-4-neon-medium"},"difficulties":{}}"#,
            r#"{"max_running":1,"review":{"template":"a","model":"b c"},"difficulties":{}}"#,
            r#"{"max_running":1,"review":{"template":"a"},"difficulties":{}}"#,
            r#"{"max_running":1,"review":{"template":"a","model":"b","extra":1},"difficulties":{}}"#,
        ] {
            assert!(Policy::parse(bad.as_bytes()).is_none(), "{bad}");
        }
    }
}


/// A delegated job uses its current parent bot's stable owner and project grant.
/// It cannot browse or act on jobs already filed by that owner.
pub(crate) fn job_owner(
    db: &Connection, core: &str, launch: &str, delegated_submit: bool,
) -> rusqlite::Result<Option<crate::bots::Bot>> {
    let bound: Option<(bool, Option<String>)> = db.query_row(
        "SELECT h.launch IS NOT NULL,h.parent_key FROM journal j
         LEFT JOIN helpers h ON h.launch=j.id WHERE j.launch_key=?1 AND j.core_id=?2",
        params![launch, core],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let owner_launch = match &bound {
        Some((false, _)) => launch,
        Some((true, Some(parent))) if delegated_submit => parent,
        _ => return Ok(None),
    };
    let registered_here: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM journal WHERE launch_key=?1 AND core_id=?2)",
        params![owner_launch, core], |row| row.get(0),
    )?;
    Ok(match crate::bots::of_launch(db, owner_launch)? {
        crate::bots::Who::Bot(bot) if registered_here && bot.noted_launch.as_deref() == Some(owner_launch) => Some(*bot),
        _ => None,
    })
}


#[cfg(test)]
mod job_scope_tests {
    use super::*;
    use crate::{bots, history, jobs::tests::OWNER};

    #[test]
    fn gapplan_10_unit_delegation_requires_a_current_parent_and_parent_project_grant() {
        let temp = tempfile::tempdir().unwrap();
        let h = crate::jobs::tests::journal(&temp.path().join("journal"));
        let bot = bots::one(&h.db().unwrap(), OWNER).unwrap().unwrap();
        let launch = |name| h.start_launch("core", name, "fixture", None, "{}", "").unwrap().unwrap();
        let (_, parent) = launch(&bot.agent_name);
        bots::noted(&h, OWNER, &parent).unwrap();
        let (helper_launch, helper) = launch("fixture-helper");
        let db = h.db().unwrap();
        db.execute(
            "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
             VALUES (?1,?2,'fixture','easy','fixture','fixture')", params![helper_launch, parent],
        ).unwrap();
        db.execute(
            "INSERT INTO projects (id,name,machine,folder,note,created_ms)
             VALUES (1,'fixture','mini-m4','/fixture','',?1)", [history::now()],
        ).unwrap();
        assert_eq!(job_owner(&db, "core", &helper, true).unwrap().unwrap().id, OWNER);
        assert!(job_owner(&db, "core", &helper, false).unwrap().is_none());
        assert!(job_owner(&db, "other-core", &helper, true).unwrap().is_none());
        assert!(!crate::projects::can_use(&db, &helper, 1).unwrap());
        drop(db);
        assert!(crate::projects::grant_launch(&h, &parent, &[1]).unwrap());
        assert!(crate::projects::can_use(&h.db().unwrap(), &helper, 1).unwrap());

        let (_, replacement) = launch(&bot.agent_name);
        bots::noted(&h, OWNER, &replacement).unwrap();
        let db = h.db().unwrap();
        assert!(job_owner(&db, "core", &helper, true).unwrap().is_none());
        assert!(job_owner(&db, "core", &parent, false).unwrap().is_none());
        assert_eq!(job_owner(&db, "core", &replacement, false).unwrap().unwrap().id, OWNER);
    }
}
