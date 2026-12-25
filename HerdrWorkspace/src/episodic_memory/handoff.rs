//! Group dispatches after ranking, before taking the top K. Keep the winning
//! episode intact, including its own score, date and source.
use std::{collections::HashSet, sync::LazyLock};
use regex::Regex;

static ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bhand[- ]?off\s*#\s*(\d+)\b").unwrap());

/// How `ingest` stores the header of a delivered hand-off: `Name (hand-off #12):`.
static DELIVERED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\S.* \(handoff #\d+\):").unwrap());

static OUTCOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(resolved|completed|shipped|fixed|verified|closed|deployed|merged|declined|blocked|outcome|result|done)\b").unwrap()
});

pub(super) struct Handoff {
    id: Option<u64>,
    words: HashSet<String>,
    outcome: bool,
}

impl Handoff {
    pub(super) fn detect(title: &str, body: &str) -> Option<Self> {
        let (task, reply) = body.split_once("\nReply:").unwrap_or((body, ""));
        if !body.to_ascii_lowercase().contains("hand") && !title.to_ascii_lowercase().contains("hand") {
            return None;
        }
        let header = format!("{title}\n{task}").to_lowercase().replace("hand-off", "handoff");
        let mut ids = ID.captures_iter(&header).filter_map(|c| c[1].parse::<u64>().ok());
        let id = ids.next();
        // A digest or task discussing several exchanges is not a reissue.
        if ids.any(|other| Some(other) != id) {
            return None;
        }
        let dispatch = header.contains("open handoff")
            || header.contains("you were working on handoff")
            || (header.contains("[message from the bot") && header.contains("handoff"))
            || DELIVERED.is_match(&header);
        if !dispatch && id.is_none() {
            return None;
        }
        let outcome = header.contains("[report from the bot")
            || header.contains("(report on your handoff #")
            || OUTCOME.is_match(if dispatch { reply } else { body });
        let mut words = HashSet::new();
        if dispatch {
            for word in task.split(|c: char| !c.is_alphanumeric()) {
                let word = word.to_lowercase();
                if !word.is_empty() && !matches!(word.as_str(),
                    "open" | "handoff" | "hand" | "off" | "from" | "swarmhub" | "you" |
                    "were" | "working" | "on" | "reissued" | "again")
                    && !word.bytes().all(|c| c.is_ascii_digit())
                {
                    words.insert(word);
                }
            }
        }
        Some(Self { id, words, outcome })
    }

    pub(super) fn same(&self, other: &Self) -> bool {
        if self.id.is_some() && self.id == other.id {
            return true;
        }
        if self.id.is_some() && other.id.is_some() {
            return false;
        }
        let n = self.words.len().max(other.words.len());
        n >= 6 && self.words.intersection(&other.words).count() * 5 >= n * 4
    }

    pub(super) fn has_outcome(&self) -> bool {
        self.outcome
    }
}
