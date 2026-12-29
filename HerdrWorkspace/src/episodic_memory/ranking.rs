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

/// How many episodes each method proposes. With 60, and 20 of the person's own, a bot with 4,000 episodes lost
/// the right one before the ranking began: neither method "found" what stood at place 61.
pub(super) const CANDIDATES: usize = 150;
/// How many of the person's own messages each method adds. Short messages stand far below long
/// reports in both methods, so without places of their own they never reach the ranking.
const PERSON_LANE: usize = 60;

/// Small, so that a place near the top of one method is worth more than two places in the middle.
const RRF_K: f64 = 15.0;
const WEIGHT_FTS: f64 = 1.15;
const WEIGHT_VEC: f64 = 1.0;
/// The person's own words next to the query, whatever the bot wrote beside them.
const WEIGHT_OWN: f64 = 1.0;
/// What a text match is still worth that has next to none of what the query says.
const LEAST_TRUST: f64 = 0.3;
/// A text match with less of the query than this keeps no place of its own in the answer.
const STRONG_COVERAGE: f64 = 0.5;
/// What the method that placed an episode lower still adds. Adding it in full let episodes that both
/// methods found mediocre pass the best hit of either one.
const AGREEMENT: f64 = 0.2;

/// How much closeness in meaning moves a score, and the most it takes away (`closeness_factor`). In a replay of 117
/// questions the right answers moved up with any weight from 1 to 5. The limit is what protects the rest: without one,
/// a pile of close reports passes an exact text match, and the short message whose bot reply was about something else.
const CLOSENESS_WEIGHT: f64 = 2.0;
const CLOSENESS_LIMIT: f64 = 0.12;

/// The first two of each method stay in the answer (`search::keep_strongest`).
const STRONG_PLACE: usize = 2;

/// Longest message that is read as a decision about what was said just before it.
const MAX_DECISION_CHARS: usize = 600;
/// A message this short, right after an answer, can be about it without naming it.
const SHORT_REACTION_CHARS: usize = 160;
/// "Always as steer" has one word of its own: too few to be about something else.
const BARE_REACTION_WORDS: usize = 1;
/// So close to the query a message must be to count as the same subject without a word in common.
const SAME_SUBJECT_SIMILARITY: f32 = 0.5;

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
    /// Among the person's messages the newer one still comes first. Places lie close together (the fifth is worth
    /// four fifths of the first), so the square root of the decay cost an answer of two weeks ago four of them.
    fn age(self, decay: f64) -> f64 {
        if self.is_person() { decay.powf(0.3) } else { decay }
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

/// Where the search methods put one episode.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Places {
    pub(super) text: Option<usize>,
    /// How much of what the query says the text match has, from 0 to 1 (`coverage`).
    pub(super) coverage: f64,
    pub(super) meaning: Option<usize>,
    /// By the person's own words alone.
    pub(super) own: Option<usize>,
}

/// The score of an episode. `None`: no method found it.
///
/// Text search always has a first place to give, also when the right episode is in another language and the best
/// match shares nothing with the query but a name. So a text place counts for as much of the query as it holds.
pub(super) fn score(at: Places, voice: Voice, decay: f64) -> Option<f64> {
    if at.text.is_none() && at.meaning.is_none() && at.own.is_none() {
        return None;
    }
    let part = |weight: f64, place: Option<usize>| place.map_or(0.0, |place| weight / (RRF_K + place as f64));
    let trust = LEAST_TRUST + (1.0 - LEAST_TRUST) * at.coverage.clamp(0.0, 1.0);
    let text = part(WEIGHT_FTS * trust, at.text);
    // Both are the same method: they do not confirm each other.
    let meaning = part(WEIGHT_VEC, at.meaning).max(part(WEIGHT_OWN, at.own));
    let found = text.max(meaning) + AGREEMENT * text.min(meaning);
    Some(found * voice.weight() * voice.age(decay))
}

/// What an episode keeps of its score for its closeness to the query, next to the closest one found: from 0.89 to 1.
///
/// A place tells that an episode is third, but not whether it is nearly as close as the first or far behind it. And
/// `score` counts only the better of the person's words and the whole episode, while here they confirm each other.
pub(super) fn closeness_factor(closeness: f32, closest: f32) -> f64 {
    (CLOSENESS_WEIGHT * f64::from(closeness - closest)).clamp(-CLOSENESS_LIMIT, 0.0).exp()
}

/// Whether one method alone is sure enough of an episode to keep it in the answer.
pub(super) fn is_strong(at: Places, voice: Voice) -> bool {
    let text = at.text.filter(|_| at.coverage >= STRONG_COVERAGE);
    voice != Voice::Notice && [text, at.meaning, at.own].into_iter().flatten().any(|place| place <= STRONG_PLACE)
}

/// The share of the query each episode holds. `found`: for each word of the query the episodes with it, `total`: how
/// many the bot has. A rare word says more than a common one, and a word that is nowhere says the most: its
/// absence tells that the text is written in other words, or in another language.
pub(super) fn coverage(found: &[Vec<i64>], total: usize) -> HashMap<i64, f64> {
    let weight = |ids: &Vec<i64>| {
        let (all, with) = (total.max(ids.len()) as f64, ids.len() as f64);
        (1.0 + (all - with + 0.5) / (with + 0.5)).ln()
    };
    let whole: f64 = found.iter().map(weight).sum();
    let mut held = HashMap::new();
    for ids in found {
        for id in ids {
            *held.entry(*id).or_insert(0.0) += weight(ids) / whole;
        }
    }
    held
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

/// How the app starts a message that answers one of the bot's questions: `In reply to “Leon: Which hotel?”`, and
/// the person's own words on the next line.
const QUOTE_LEAD: &str = "In reply to “";
/// Longest name of a bot in front of the question.
const MAX_NAME_CHARS: usize = 40;

/// The question a message answers, without the name of the bot, and what the person said to it. The app wrote the
/// line around the question: its words are in every such message, so they must not count as a subject in common.
fn split_quote(said: &str) -> (&str, &str) {
    let Some(rest) = said.strip_prefix(QUOTE_LEAD) else {
        return ("", said);
    };
    let Some((quoted, own)) = rest.split_once("”\r\n").or_else(|| rest.split_once("”\n")) else {
        return ("", said);
    };
    let question = match quoted.split_once(": ") {
        Some((name, question)) if name.chars().count() <= MAX_NAME_CHARS => question,
        _ => quoted,
    };
    (question, own.trim())
}

/// A text without its questions: "Is that our number? This is wrong" decides nothing about numbers.
/// Keeps internal periods (e.g. domains like `hotel.com`, decimals, versions) attached to their sentence so a
/// question containing a dot does not leak its prefix into the statement.
fn stated(said: &str) -> String {
    let mut out = String::with_capacity(said.len());
    let mut start = 0;
    let bytes = said.as_bytes();
    for (idx, ch) in said.char_indices() {
        let next = idx + ch.len_utf8();
        let at_boundary = match ch {
            '\n' => true,
            '.' | '!' | '?' => {
                next >= bytes.len()
                    || bytes[next].is_ascii_whitespace()
                    || matches!(bytes[next], b'"' | b'\'' | b')' | b']')
            }
            _ => false,
        };
        if at_boundary {
            let part = &said[start..next];
            if !part
                .trim_end_matches(|c: char| matches!(c, '"' | '\'' | ')' | ']') || c.is_whitespace())
                .ends_with('?')
            {
                out.push_str(part);
            }
            start = next;
        }
    }
    if start < said.len() {
        out.push_str(&said[start..]);
    }
    out
}

/// The words that say what a text is about, cut to their stem: `models` and `modele` are one subject.
fn subject(text: &str) -> HashSet<String> {
    words(text)
        .into_iter()
        .filter(|word| {
            word.chars().count() >= 3
                && word.chars().any(char::is_alphabetic)
                && !is_stopword(word)
                && !DECISION_WORDS.contains(&word.as_str())
        })
        .map(|word| word.chars().take(5).collect())
        .collect()
}

/// What the person said within the hour after a turn.
pub(super) struct Reaction<'a> {
    pub(super) said: &'a str,
    /// What the stored message says it answers.
    pub(super) answers: &'a str,
    /// The person decided nothing else in between.
    pub(super) next: bool,
    /// How close the person's words are to the query, when that is known.
    pub(super) similarity: Option<f32>,
}

/// Whether `later` decides what the turn `earlier` was about. `closeness`: of that turn to the query.
///
/// That it was said soon after, and has a "no" in it, is not enough: the person goes from one subject to the next
/// within minutes. Either it shares the subject, or it names none of its own and answers that very turn. When it
/// quotes the question it answers, that question tells which turn it is about.
pub(super) fn settles(later: &Reaction, earlier: &str, query: &[String], closeness: Option<f32>) -> bool {
    let (quoted, said) = split_quote(later.said);
    let statement = stated(said);
    if !is_decision(said) || !is_decision(&statement) {
        return false;
    }
    let (own, mut known) = (subject(&statement), subject(&earlier.replacen(QUOTE_LEAD, "", 1)));
    let shared = |one: &HashSet<String>, other: &HashSet<String>| one.intersection(other).count();
    let question = subject(quoted);
    let asked = shared(&question, &known);
    let answers = shared(&subject(later.answers), &known) >= 2;
    known.extend(subject(&query.join(" ")));
    // When the message explicitly quotes a substantive question, that quoted question decides which turn it is about
    // so an answer to a different question cannot settle `earlier` by coincidental word overlap.
    if !question.is_empty() {
        return (asked >= 2 && asked * 2 >= question.len()) || (asked == 1 && question.len() <= 2);
    }
    // One word in common says little when there are several others: "3D models" and "AI video models". Neither do
    // two among many: a long reply holds a few words of nearly everything.
    let same = shared(&own, &known);
    if (same >= 2 && same * 3 >= own.len()) || (same == 1 && own.len() <= 2) {
        return true;
    }
    if !later.next || said.trim().chars().count() > SHORT_REACTION_CHARS {
        return false;
    }
    // With a question in it, the message can be close to the query for what it asks, not for what it decides.
    let near = later.similarity
        .filter(|similarity| *similarity >= SAME_SUBJECT_SIMILARITY && statement.len() == said.len());
    if own.len() <= BARE_REACTION_WORDS {
        return answers || near.is_some();
    }
    near.zip(closeness).is_some_and(|(later, earlier)| later >= earlier)
}

/// Whether `said`, at any later time, decides what the query and the turn `earlier` are both about. A question it
/// quotes counts, since "Yes" means nothing without it; one that the person asks does not.
pub(super) fn revises(said: &str, earlier: &str, query: &[String]) -> bool {
    let (quoted, own) = split_quote(said);
    let statement = stated(own);
    let earlier_clean = earlier.replacen(QUOTE_LEAD, "", 1);
    is_decision(own)
        && is_decision(&statement)
        && same_subject(query, &format!("{quoted}\n{statement}"), &earlier_clean)
}

/// Whether both texts hold the same two words of the query, or its only one.
fn same_subject(query: &[String], one: &str, other: &str) -> bool {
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
        let places = |text, meaning| Places { text, coverage: 1.0, meaning, own: None };
        let at = |text, meaning| score(places(text, meaning), Voice::Turn, 1.0).unwrap();
        let is_strong = |text, meaning, voice| super::is_strong(places(text, meaning), voice);
        // Question 1 (text second) and question 20 (meaning second) fell to 7 and 9 before.
        assert!(at(Some(2), None) > at(Some(8), Some(8)));
        assert!(at(None, Some(2)) > at(Some(14), Some(14)));
        assert!(at(Some(2), Some(2)) > at(Some(2), None), "agreement still counts");
        assert!(at(Some(1), Some(1)) > at(Some(1), Some(30)));
        assert_eq!(score(Places::default(), Voice::Turn, 1.0), None);
        assert!(is_strong(Some(2), None, Voice::Turn) && is_strong(Some(40), Some(1), Voice::Background));
        assert!(!is_strong(Some(3), Some(3), Voice::Turn) && !is_strong(Some(1), Some(1), Voice::Notice));
    }

    #[test]
    fn closeness_decides_between_neighbours_and_no_further() {
        assert_eq!((closeness_factor(0.6, 0.6), closeness_factor(0.7, 0.6)), (1.0, 1.0));
        assert!(closeness_factor(0.58, 0.6) > closeness_factor(0.56, 0.6));
        assert_eq!(closeness_factor(0.3, 0.6), closeness_factor(-1.0, 0.6), "there is a limit");
        let at = |place, closeness| {
            score(Places { own: Some(place), ..Places::default() }, Voice::Turn, 1.0).unwrap() * closeness_factor(closeness, 0.6)
        };
        assert!(at(2, 0.6) > at(1, 0.5), "the second is clearly closer than the first");
        assert!(at(1, 0.59) > at(2, 0.6), "a small difference does not turn the order over");
        assert!(at(1, 0.0) > at(4, 0.6), "and a large one is worth two places, not three");
    }

    #[test]
    fn the_person_passes_notices_at_the_same_place_and_old_decisions_keep_their_weight() {
        let at = |voice, place, decay| {
            score(Places { text: Some(place), coverage: 1.0, meaning: Some(place), own: None }, voice, decay).unwrap()
        };
        assert!(at(Voice::Message, 1, 1.0) > at(Voice::Turn, 1, 1.0));
        assert!(at(Voice::Turn, 6, 1.0) > at(Voice::Notice, 1, 1.0), "a report found first by both methods");
        // Two weeks against a report from today.
        assert!(at(Voice::Message, 4, 0.675) > at(Voice::Notice, 1, 1.0));
        assert!(at(Voice::Message, 3, 0.95) > at(Voice::Message, 3, 0.675), "newer first");
        assert!(at(Voice::Notice, 1, 1.0) > at(Voice::Turn, 30, 1.0), "a report asked for is still found");
    }

    #[test]
    fn the_persons_messages_have_places_of_their_own() {
        // 200 reports, then a message at place 201 and a weak one at 202. Both lay behind the limit.
        let rows = (1..=200).map(|id| (id, false, true)).chain([(900, true, true), (901, true, false)]);
        let arm = Arm::from_rows(rows);
        assert_eq!(arm.place(900), Some(4));
        assert_eq!(arm.place(901), None, "not every message of the person, only strong ones");
        assert_eq!((arm.place(150), arm.place(151)), (Some(CANDIDATES), None));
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
        let query = content_words(&tokens("how do WhatsApp messages arrive"));
        let context = "They wait in the queue until your turn ends.";
        let settles = |said, answers, next, similarity| {
            super::settles(&Reaction { said, answers, next, similarity }, answer, &query, Some(0.6))
        };
        assert!(settles("Always as steer", context, true, None), "names nothing else, and answers this very turn");
        assert!(settles("Always as steer", "", true, Some(0.55)), "or is close to the query");
        assert!(!settles("Always as steer", "", true, Some(0.4)) && !settles("Always as steer", "", true, None));
        assert!(!settles("Always as steer", context, false, None), "another decision lies between, and no word in common");
        assert!(settles("No. The queue is only for mail.", "", false, None));
        assert!(settles("Nie, kolejka tylko dla poczty", "", true, Some(0.7)), "another language, closer than the answer");
        assert!(!settles("The queue is long today.", context, true, Some(0.9)), "not a decision");
    }

    #[test]
    fn a_decision_about_something_else_said_within_the_hour_is_not_one_about_the_answer() {
        let answer = "Request:\nWhere do we get more 3D models for the library?\n\nReply:\nFrom open source collections of 3D objects.";
        let query = content_words(&tokens("where do we get more 3D models"));
        let settles = |said, similarity| {
            super::settles(&Reaction { said, answers: "From open source collections of 3D objects.", next: true, similarity }, answer, &query, Some(0.66))
        };
        assert!(!settles("Not only Kling, tell me which video models exist", Some(0.58)), "one common word among others");
        assert!(!settles("Stop, not on the old printer!", Some(0.41)));
        assert!(!settles("No, the invoice goes to Berlin", None), "without vectors only words count");
        assert!(settles("Only open source objects, never paid ones", None));
        assert!(settles("Never buy models", None), "one word in common, and hardly another");
    }

    #[test]
    fn a_quoted_question_tells_what_a_message_is_about_and_the_line_around_it_does_not() {
        // Question 6 of the test of 0.2.187: both messages answer a question of the same bot, not the same question.
        let answer = "Request:\nIn reply to “RunStage: How do you want to start the new Director Desk?”\n\
            Build the working desk with two columns at once\n\nReply:\nBoth tasks are running.";
        let query = content_words(&tokens("Do we build the director desk in stages or at once?"));
        let settles = |said, next, similarity| {
            super::settles(&Reaction { said, answers: "", next, similarity }, answer, &query, Some(0.6))
        };
        let script = "In reply to “RunStage: Shall I rewrite the three flagship scripts for production?”\n\
            Start with only the strongest: “Cliff” (no bunkers, no sliders)";
        assert_eq!(split_quote(script).0, "Shall I rewrite the three flagship scripts for production?");
        assert!(!settles(script, true, Some(0.9)), "it answers another question, however close it is");
        assert!(!revises(script, answer, &query));
        let desk = "In reply to “RunStage: Keep the two columns of the Director Desk?”\nNo, three";
        assert!(settles(desk, false, None), "it answers a question about this very turn");
        assert!(revises(desk, answer, &query), "also on another day");
        // Single-word quoted question (e.g. "Which hotel?") still settles the matching turn.
        let hotel_answer = "Request:\nBook the Lisbon hotel.\n\nReply:\nBooked.";
        let hotel_reply = "In reply to “Leon: Which hotel?”\nNo, cancel it";
        assert!(super::settles(&Reaction { said: hotel_reply, answers: "", next: false, similarity: None }, hotel_answer, &content_words(&tokens("Lisbon hotel")), None));
        // An explicit reply to a different quoted question does not settle `answer` even with coincidental words.
        let other_q = "In reply to “RunStage: Pick a font for invoices?”\nStart with the working two columns";
        assert!(!settles(other_q, true, Some(0.9)));
        assert_eq!(split_quote("In reply to nobody"), ("", "In reply to nobody"));
    }

    #[test]
    fn what_the_person_only_asks_about_is_not_the_subject_of_a_decision() {
        // Question 20 of the test of 0.2.187.
        let answer = "Request:\nRegister the number after buying the starter\n\nReply:\nI will register the number for the company.";
        let query = content_words(&tokens("Who is the number registered to?"));
        let settles = |said, similarity| {
            super::settles(&Reaction { said, answers: "", next: true, similarity }, answer, &query, Some(0.6))
        };
        let asks = "do we have phone number +49??? This is wrong";
        assert_eq!(stated(asks), " This is wrong");
        assert_eq!(stated("Did we book hotel.com? This is wrong"), " This is wrong");
        assert_eq!(stated("Check https://a.com/x?foo=1. Use DMT."), "Check https://a.com/x?foo=1. Use DMT.");
        assert!(!settles(asks, None) && !settles(asks, Some(0.9)) && !revises(asks, answer, &tokens("number")));
        let decides = "No, register the number to me. OK";
        assert!(settles(decides, None) && revises(decides, answer, &tokens("number")));
        let long = "Not now: company lunch on Friday, invoices from Berlin, printer paper, garage keys, \
            train tickets, and the number of chairs";
        assert!(!settles(long, None), "two words in common among many others");
    }

    #[test]
    fn a_text_match_counts_for_what_it_holds_of_the_query() {
        // Three words: one in every episode, one in two, one nowhere (it is written in another language).
        let common: Vec<i64> = (1..=100).collect();
        let held = coverage(&[common, vec![1, 2], vec![]], 100);
        assert!(held[&3] < 0.01, "a name that is everywhere says nothing: {}", held[&3]);
        assert!(held[&1] > 0.3 && held[&1] < 0.5, "{}", held[&1]);
        assert!((coverage(&[vec![1], vec![1]], 100)[&1] - 1.0).abs() < 1e-9, "every word");

        let text = |place, coverage| Places { text: Some(place), coverage, ..Places::default() };
        let meaning = |place| Places { meaning: Some(place), ..Places::default() };
        let at = |places| score(places, Voice::Turn, 1.0).unwrap();
        assert!(at(meaning(5)) > at(text(1, 0.1)), "the first of poor text matches");
        assert!(at(text(1, 1.0)) > at(meaning(1)), "an exact one still wins");
        assert!(!is_strong(text(1, 0.1), Voice::Turn) && is_strong(text(1, 1.0), Voice::Turn));
        // The person's words at place 3 pass a turn where only the bot's long reply is close.
        let own = Places { meaning: Some(12), own: Some(3), ..Places::default() };
        assert!(at(own) > at(meaning(5)) && is_strong(Places { own: Some(1), ..Places::default() }, Voice::Message));
    }

    #[test]
    fn an_old_decision_loses_little_and_a_newer_one_still_comes_first() {
        let at = |place, decay| score(Places { own: Some(place), ..Places::default() }, Voice::Message, decay).unwrap();
        let (today, two_weeks) = (1.0, 0.675);
        assert!(at(1, two_weeks) > at(4, today), "three places, not more");
        assert!(at(3, today) > at(3, two_weeks));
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
