//! What decides the order of `memory_search` hits beside the two search methods: who spoke, how high
//! one method alone placed an episode, and whether the person later decided something else.
//!
//! No SQL and no clock here: `search` reads the rows and asks these functions.

use crate::project_notes::is_stopword;
use regex::Regex;
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

/// How many episodes each method proposes.
pub(super) const CANDIDATES: usize = 60;
/// How many of the person's own messages each method adds. Short messages stand far below long
/// reports in both methods, so without places of their own they never reach the ranking.
const PERSON_LANE: usize = 20;

/// Small, so that a place near the top of one method is worth more than two places in the middle.
const RRF_K: f64 = 15.0;
const WEIGHT_FTS: f64 = 1.15;
const WEIGHT_VEC: f64 = 1.0;
/// What the method that placed an episode lower still adds. Adding it in full let episodes that both
/// methods found mediocre pass the best hit of either one.
const AGREEMENT: f64 = 0.2;

/// The first two of each method stay in the answer (`search::keep_strongest`).
const STRONG_PLACE: usize = 2;

/// Longest message that is read as a decision about what was said just before it.
const MAX_DECISION_CHARS: usize = 600;
/// A message this short, right after an answer, is about that answer.
const SHORT_REACTION_CHARS: usize = 160;

/// Who an episode comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Voice {
    /// The person's message in an episode of its own: a steer, or one that got no reply.
    Message,
    /// A turn the person started.
    Turn,
    /// The bot spoke without a known request.
    Bot,
    /// The digest of a session.
    Digest,
    /// Another bot, a trigger or a routine.
    Background,
    /// A helper's report, a planned check-in or another notice from SwarmHub.
    Notice,
}

/// How the first line of such a request starts, as `ingest` stores it now and as it did earlier.
const NOTICE_LEADS: &[&str] = &["[From SwarmHub]", "Planned check-in #", "[Planned check-in", "[Mission cycle"];
const BACKGROUND_LEADS: &[&str] = &[
    "[Message from the bot", "[Answer from the bot", "[Report from the bot", "[Open hand-off", "Open hand-off #",
];
/// The header `ingest` writes for a message from another bot: `Ann (answer to your ask #8):`.
static BOT_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\S.{0,60}? \((?:answer |report )?(?:message|(?:to your |on your )?(?:ask|tell|hand-off) #\d+)\):").unwrap()
});

impl Voice {
    /// `own`: the episode is one message, not a turn. `paired`: the request of the turn is known.
    pub(super) fn of(kind: &str, origin: Option<&str>, own: bool, paired: bool, title: &str) -> Self {
        let title = title.trim_start();
        if own {
            Self::Message
        } else if kind == "rotation_summary" {
            Self::Digest
        } else if NOTICE_LEADS.iter().any(|lead| title.starts_with(lead)) {
            Self::Notice
        } else if BACKGROUND_LEADS.iter().any(|lead| title.starts_with(lead)) || BOT_HEADER.is_match(title) {
            Self::Background
        } else {
            match origin {
                Some("user") => Self::Turn,
                Some(_) => Self::Background,
                None if paired => Self::Turn,
                None => Self::Bot,
            }
        }
    }

    pub(super) fn is_person(self) -> bool {
        matches!(self, Self::Message | Self::Turn)
    }

    fn weight(self) -> f64 {
        match self {
            Self::Message => 1.25,
            Self::Turn => 1.15,
            Self::Bot => 1.0,
            Self::Digest => 0.95,
            Self::Background => 0.85,
            Self::Notice => 0.65,
        }
    }

    /// What a person decided stays true for longer than a report does, so it loses less with age.
    /// Among the person's messages the newer one still comes first.
    fn age(self, decay: f64) -> f64 {
        if self.is_person() { decay.sqrt() } else { decay }
    }
}

/// The place one search method gives each episode, starting at 1.
#[derive(Debug, Clone, Default)]
pub(super) struct Arm(HashMap<i64, usize>);

impl Arm {
    /// `rows`: best first, as (episode, from the person, nearly as strong as the best one).
    pub(super) fn from_rows(rows: impl IntoIterator<Item = (i64, bool, bool)>) -> Self {
        let mut places = HashMap::new();
        let mut lane = 0;
        for (at, (id, person, strong)) in rows.into_iter().enumerate() {
            let mut place = at + 1;
            if person && strong && lane < PERSON_LANE {
                lane += 1;
                place = place.min(2 + 2 * lane);
            } else if place > CANDIDATES {
                continue;
            }
            places.entry(id).or_insert(place);
        }
        Self(places)
    }

    pub(super) fn place(&self, id: i64) -> Option<usize> {
        self.0.get(&id).copied()
    }

    pub(super) fn ids(&self) -> impl Iterator<Item = i64> + '_ {
        self.0.keys().copied()
    }
}

/// The score of an episode. `None`: neither method found it.
pub(super) fn score(fts: Option<usize>, vec: Option<usize>, voice: Voice, decay: f64) -> Option<f64> {
    if fts.is_none() && vec.is_none() {
        return None;
    }
    let part = |weight: f64, place: Option<usize>| place.map_or(0.0, |place| weight / (RRF_K + place as f64));
    let (text, meaning) = (part(WEIGHT_FTS, fts), part(WEIGHT_VEC, vec));
    let found = text.max(meaning) + AGREEMENT * text.min(meaning);
    Some(found * voice.weight() * voice.age(decay))
}

/// Whether one method alone is sure enough of an episode to keep it in the answer.
pub(super) fn is_strong(fts: Option<usize>, vec: Option<usize>, voice: Voice) -> bool {
    voice != Voice::Notice && [fts, vec].into_iter().flatten().any(|place| place <= STRONG_PLACE)
}

/// The words of a query that say what it is about; all of them when it has no such word. Words like
/// "what" and "the" match nearly every episode: they cost a full scan and say nothing.
pub(super) fn content_words(tokens: &[String]) -> Vec<String> {
    let content: Vec<String> = tokens.iter().filter(|token| !is_stopword(token)).cloned().collect();
    if content.is_empty() { tokens.to_vec() } else { content }
}

fn words(text: &str) -> HashSet<String> {
    text.replace(['ł', 'Ł'], "l")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Words a decision or a correction is made of, with `ł` written as `l`.
const DECISION_WORDS: &[&str] = &[
    "yes", "no", "not", "never", "always", "only", "instead", "stop", "don", "must", "confirm", "confirmed",
    "approve", "approved", "agreed", "change", "switch", "keep", "wrong",
    "tak", "nie", "nigdy", "zawsze", "tylko", "zamiast", "jednak", "potwierdzam", "zatwierdzam", "zgoda",
    "zmień", "zmien", "wstrzymaj", "musi", "muszą", "musza", "wolę", "wole", "odtąd", "odtad",
];

/// Whether the person states what should be, rather than asks or tells about something else.
pub(super) fn is_decision(said: &str) -> bool {
    let said = said.trim();
    !said.is_empty()
        && !said.ends_with('?')
        && said.chars().count() <= MAX_DECISION_CHARS
        && {
            let words = words(said);
            DECISION_WORDS.iter().any(|word| words.contains(*word))
        }
}

/// Whether `later`, said by the person soon after the turn `earlier`, decides what that turn was about.
/// `next`: the person decided nothing else between them.
pub(super) fn settles(later: &str, earlier: &str, next: bool) -> bool {
    if !is_decision(later) {
        return false;
    }
    if next && later.trim().chars().count() <= SHORT_REACTION_CHARS {
        return true;
    }
    let earlier = words(earlier);
    words(later).iter().any(|word| {
        word.chars().count() >= 4
            && !is_stopword(word)
            && !DECISION_WORDS.contains(&word.as_str())
            && earlier.contains(word)
    })
}

/// Whether both texts hold the same two words of the query, or its only one.
pub(super) fn same_subject(query: &[String], one: &str, other: &str) -> bool {
    let (one, other) = (words(one), words(other));
    let holds = |text: &HashSet<String>, token: &str| {
        text.iter().any(|word| word == token || (token.chars().count() >= 3 && word.starts_with(token)))
    };
    let shared = query.iter().filter(|token| holds(&one, token) && holds(&other, token)).count();
    shared > 0 && shared >= query.len().min(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(query: &str) -> Vec<String> {
        super::super::search::tokenize_query(query)
    }

    #[test]
    fn the_stored_title_tells_who_spoke() {
        let of = |origin, title| Voice::of("turn_pair", origin, false, true, title);
        assert_eq!(Voice::of("turn_pair", Some("user"), true, true, "Always as steer"), Voice::Message);
        assert_eq!(of(Some("user"), "Which hotel should we take?"), Voice::Turn);
        assert_eq!(of(None, "Which hotel should we take?"), Voice::Turn);
        assert_eq!(Voice::of("turn_pair", None, false, false, "The build is done."), Voice::Bot);
        assert_eq!(Voice::of("rotation_summary", Some("system"), false, false, "Session rotation 2026-12-17"), Voice::Digest);
        for title in ["[From SwarmHub] Your helper scan finished its assignment.", "Planned check-in #12: look at the queue",
            "[Planned check-in #12, from SwarmHub] It was planned", "[Mission cycle 4]"] {
            assert_eq!(of(Some("system"), title), Voice::Notice, "{title}");
            assert_eq!(of(None, title), Voice::Notice, "{title}");
        }
        for title in ["Ann (tell #7):", "Ann (answer to your ask #8):", "Ops Bot (report on your hand-off #4291):", "Ann (message):",
            "[Message from the bot Ann, passed on by SwarmHub] tell #7", "Open hand-off #31 from Ann: billing", "A new WhatsApp message"] {
            assert_eq!(of(Some("system"), title), Voice::Background, "{title}");
        }
        assert_eq!(of(Some("user"), "Look at this (tell me #7 again)"), Voice::Turn, "a person may write brackets");
    }

    #[test]
    fn a_strong_hit_of_one_method_passes_mediocre_hits_of_both() {
        let at = |fts, vec| score(fts, vec, Voice::Turn, 1.0).unwrap();
        // Question 1 (text second) and question 20 (meaning second) fell to 7 and 9 before.
        assert!(at(Some(2), None) > at(Some(8), Some(8)));
        assert!(at(None, Some(2)) > at(Some(14), Some(14)));
        assert!(at(Some(2), Some(2)) > at(Some(2), None), "agreement still counts");
        assert!(at(Some(1), Some(1)) > at(Some(1), Some(30)));
        assert_eq!(score(None, None, Voice::Turn, 1.0), None);
        assert!(is_strong(Some(2), None, Voice::Turn) && is_strong(Some(40), Some(1), Voice::Background));
        assert!(!is_strong(Some(3), Some(3), Voice::Turn) && !is_strong(Some(1), Some(1), Voice::Notice));
    }

    #[test]
    fn the_person_passes_notices_at_the_same_place_and_old_decisions_keep_their_weight() {
        let at = |voice, place, decay| score(Some(place), Some(place), voice, decay).unwrap();
        assert!(at(Voice::Message, 1, 1.0) > at(Voice::Turn, 1, 1.0));
        assert!(at(Voice::Turn, 6, 1.0) > at(Voice::Notice, 1, 1.0), "a report found first by both methods");
        // Two weeks against a report from today.
        assert!(at(Voice::Message, 4, 0.675) > at(Voice::Notice, 1, 1.0));
        assert!(at(Voice::Message, 3, 0.95) > at(Voice::Message, 3, 0.675), "newer first");
        assert!(at(Voice::Notice, 1, 1.0) > at(Voice::Turn, 30, 1.0), "a report asked for is still found");
    }

    #[test]
    fn the_persons_messages_have_places_of_their_own() {
        // 200 reports, then a message at place 201 and a weak one at 202.
        let rows = (1..=200).map(|id| (id, false, true)).chain([(900, true, true), (901, true, false)]);
        let arm = Arm::from_rows(rows);
        assert_eq!(arm.place(900), Some(4));
        assert_eq!(arm.place(901), None, "not every message of the person, only strong ones");
        assert_eq!((arm.place(60), arm.place(61)), (Some(60), None));
        assert_eq!(arm.ids().count(), CANDIDATES + 1);
        let first = Arm::from_rows([(5, true, true), (6, true, true)]);
        assert_eq!((first.place(5), first.place(6)), (Some(1), Some(2)), "a better place is kept");
        let many = Arm::from_rows((1..=500).map(|id| (id, true, true)));
        assert_eq!(many.ids().count(), CANDIDATES, "the lane is bounded");
    }

    #[test]
    fn filler_words_are_left_out_unless_there_is_nothing_else() {
        assert_eq!(content_words(&tokens("What did we ask for about the effort of Codex?")), ["ask", "effort", "codex"]);
        assert_eq!(content_words(&tokens("Czy to jest w kolejce?")), ["kolejce"]);
        assert_eq!(content_words(&tokens("Czy to jest dla nas?")), ["czy", "to", "jest", "dla", "nas"]);
        assert_eq!(content_words(&tokens("what is this")), ["what", "is", "this"]);
    }

    #[test]
    fn a_decision_is_told_from_a_question_and_from_another_subject() {
        for said in ["Always as steer.", "Zawsze jako steer", "Nie, od razu", "Confirm and purchase", "No, use the other card."] {
            assert!(is_decision(said), "{said}");
        }
        for said in ["", "Should it always wait?", "The hotel is nice.", &format!("Never {}", "word ".repeat(200))] {
            assert!(!is_decision(said), "{said}");
        }
        let answer = "Request:\nHow do WhatsApp messages arrive?\n\nReply:\nThey wait in the queue until your turn ends.";
        assert!(settles("Always as steer", answer, true), "short, and right after the answer");
        assert!(!settles("Always as steer", answer, false), "another decision lies between, and no word in common");
        assert!(settles("No. The queue is only for mail.", answer, false));
        assert!(!settles("The queue is long today.", answer, true), "not a decision");
    }

    #[test]
    fn the_same_subject_needs_two_words_of_the_query_or_its_only_one() {
        let query = content_words(&tokens("refund deadline for riders"));
        assert!(same_subject(&query, "Refunds have a deadline of 14 days.", "No refund after the deadline of 30 days."));
        assert!(!same_subject(&query, "Refunds have a deadline of 14 days.", "Never refund a gift card."));
        assert!(same_subject(&tokens("refund"), "The refund is out.", "No refund."));
        assert!(!same_subject(&tokens("refund"), "The refund is out.", "No invoice."));
        assert!(!same_subject(&[], "a", "a"));
    }
}
