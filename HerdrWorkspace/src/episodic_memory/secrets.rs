//! Secrets that `project_notes::secret_scan` and `secret_mask` do not know: `id:secret` key pairs as fal.ai hands
//! them out, and passcodes, which are nothing but a few digits. `ingest::sanitize_text` and
//! `ingest::sanitize_episode` call this for everything that is stored, repaired, scrubbed at start or embedded.
//!
//! Both only hide the value. Running them on their own result changes nothing, which the scrub at start and
//! `memory repair` rely on.

use super::steers;
use regex::{Captures, Regex};
use std::{ops::Range, sync::LazyLock};

const HIDDEN_PAIR: &str = "[secret hidden: key pair]";
const HIDDEN_FAL: &str = "[secret hidden: fal.ai key]";
/// The label `secret_mask` uses for a labelled PIN.
const HIDDEN_CODE: &str = "[secret hidden: passcode]";

/// An identifier, a colon and a long secret. Greedy, so both sides are whole words.
static PAIR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([A-Za-z0-9_-]{16,}):([A-Za-z0-9_-]{24,})").unwrap());
/// `FAL_KEY=…`, `fal.ai api key is …`.
static FAL_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r#"(?i)(\bfal(?:[._ -]?ai)?[._ -]*(?:api[._ -]*)?(?:key|klucz|secret|token)(?:[._ -]?(?:id|secret))?["'`]?\s*(?:is\b|to\b|[:=–—-])?\s*["'`]?)([A-Za-z0-9_:-]{16,})"#,
).unwrap());
/// `the key for fal.ai: …`, `klucz do fal: …`.
static KEY_FOR_FAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r#"(?i)(\b(?:key|klucz|secret|token)\b[^\n]{0,24}?\bfal(?:\.ai)?\b[^\n]{0,12}?)([A-Za-z0-9_:-]{20,})"#,
).unwrap());

/// What an episode with a passcode in it says somewhere, in English or Polish.
static PASSCODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!(
    r"(?i)\b(?:pass[ -]?codes?|pins?|pin-?(?:u|em|ie|y|ów|owi)|t?otps?|2fa|mfa",
    r"|(?:verification|security|confirmation|one[ -]time|log-?[ ]?in|sign-?[ ]?in|auth\w*|access|sms|unlock|revolut)[ -](?:pass)?(?:codes?|words?|pins?)",
    r"|kod(?:u|em|zie|y|ów)?[ -](?:z[ -]|do[ -])?(?:weryfik|autoryz|jednoraz|potwierdz|dost[eę]p|sms|pin|bezpiecz|aktywac|revolu|aplikac|logowan)\w*",
    r"|has[lł](?:o|a|em)[ -]jednoraz\w*)\b",
)).unwrap());

/// A number with everything that belongs to it: `4821`, `2026-12-28`, `1,500.00`.
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+(?:[-.,:/][0-9]+)*").unwrap());

/// Words that may stand beside a code without making it anything else.
const FILLER: &[&str] = &[
    "again", "now", "try", "here", "use", "enter", "code", "pin", "passcode", "otp", "new", "it", "s", "its", "is", "the", "my",
    "please", "ok", "kod", "nowy", "teraz", "jeszcze", "raz", "znowu", "ponownie", "proszę", "prosze", "masz", "tu", "to", "jest",
    "wpisz", "mój", "moj",
];
const MAX_FILLER: usize = 3;
/// Words after which even `#4821` is a code and not the number of a task.
const LABELS: &[&str] = &["pin", "passcode", "code", "otp", "kod"];

fn mixed(text: &str) -> bool {
    text.bytes().any(|b| b.is_ascii_digit()) && text.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Hides key pairs and fal.ai keys.
pub(super) fn hide_keys(text: &str) -> String {
    let labelled = |c: &Captures| {
        if mixed(&c[2]) { format!("{}{HIDDEN_FAL}", &c[1]) } else { c[0].to_owned() }
    };
    let text = FAL_KEY.replace_all(text, labelled);
    let text = KEY_FOR_FAL.replace_all(&text, labelled);
    PAIR.replace_all(&text, |c: &Captures| {
        // Two hyphenated names around a colon are words, not a key.
        let key = mixed(&c[2]) && (mixed(&c[1]) || !c[2].contains('-'));
        if key { HIDDEN_PAIR.to_owned() } else { c[0].to_owned() }
    }).into_owned()
}

/// Where a run of 4 to 8 digits stands that can be a passcode. Dates, times, amounts, versions and task numbers
/// (`#4821`) are not.
fn codes(text: &str) -> Vec<Range<usize>> {
    let runs: Vec<Range<usize>> = NUMBER.find_iter(text).map(|m| m.range()).collect();
    let mut found = Vec::new();
    let mut at = 0;
    while at < runs.len() {
        let mut run = runs[at].clone();
        at += 1;
        // `482 913`, as text messages write it.
        if run.len() == 3 && runs.get(at).is_some_and(|next| next.len() == 3 && &text[run.end..next.start] == " ") {
            run.end = runs[at].end;
            at += 1;
        }
        let number = &text[run.clone()];
        let digits = number.bytes().filter(u8::is_ascii_digit).count();
        let groups: Vec<&str> = number.split(|c: char| !c.is_ascii_digit()).collect();
        let whole = groups.len() == 1
            || (number.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b' ') && groups.iter().all(|g| g.len() >= 3));
        let (before, after) = (text[..run.start].chars().next_back(), text[run.end..].chars().next());
        let part_of_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let task_number = before == Some('#') && {
            let word = text[..run.start - 1].trim_end_matches([' ', ':', '=', '\t']).rsplit(|c: char| !c.is_alphanumeric()).next();
            !word.is_some_and(|word| LABELS.contains(&word.to_lowercase().as_str()))
        };
        if whole && (4..=8).contains(&digits) && !part_of_word(before) && !part_of_word(after)
            && !matches!(before, Some('$' | '€' | '£')) && !task_number
        {
            found.push(run);
        }
    }
    found
}

/// Whether `text` is a code and at most a few words such as "again" or "kod".
fn only_a_code(text: &str) -> bool {
    let text = text.trim();
    // Longer text is never only a code.
    if text.is_empty() || text.len() > 80 {
        return false;
    }
    let digits = text.bytes().filter(u8::is_ascii_digit).count();
    let words: Vec<String> = text
        .split(|c: char| c.is_whitespace() || matches!(c, ':' | ',' | '.' | '!' | '?' | '=' | '-' | '"' | '\'' | '`' | '(' | ')' | '*'))
        .filter(|word| !word.is_empty() && !word.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_lowercase)
        .collect();
    (4..=8).contains(&digits) && !codes(text).is_empty() && words.len() <= MAX_FILLER
        && words.iter().all(|word| FILLER.contains(&word.as_str()))
}

/// Whether an episode has to do with a passcode: it says so, or the person sent nothing but one.
fn about_a_code(title: &str, body: &str) -> bool {
    PASSCODE.is_match(title)
        || PASSCODE.is_match(body)
        || only_a_code(title)
        || steers::said(body).split("\n---\n").flat_map(|part| part.split("\n\n")).any(only_a_code)
}

fn hide_codes(text: &str, hidden: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for code in codes(text) {
        out.push_str(&text[from..code.start]);
        out.push_str(hidden);
        from = code.end;
    }
    out.push_str(&text[from..]);
    out
}

/// Title and body of an episode without its passcodes. `None`: it has none. Where a passcode is the subject, every
/// number that can be one goes: which of them it is cannot be told, and a lost order number costs less.
pub(super) fn without_passcodes(title: &str, body: &str) -> Option<(String, String)> {
    if (codes(title).is_empty() && codes(body).is_empty()) || !about_a_code(title, body) {
        return None;
    }
    Some((hide_codes(title, HIDDEN_CODE), hide_codes(body, HIDDEN_CODE)))
}

/// `text` with every possible code, hidden or not, written the same way. Whether a turn holds a message must not
/// depend on which of the two spoke of a passcode: a message taken for a new one would be stored with its digits.
pub(super) fn comparable(text: &str) -> String {
    hide_codes(&text.replace(HIDDEN_CODE, "•"), "•")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made up, and put together here so that no scanner takes this file for a leak.
    fn pair() -> String {
        format!("{}:{}", "00000000-aaaa-4bbb-8ccc-111111111111", "0123456789abcdef".repeat(2))
    }

    #[test]
    fn key_pairs_and_fal_keys_are_hidden_and_ordinary_text_is_not() {
        let secret = "0123456789abcdef".repeat(2);
        for text in [
            pair(), format!("Use {} for the renders.", pair()), format!("FAL_KEY={}", pair()), format!("export FAL_KEY=\"{secret}\""),
            format!("fal.ai key: {secret}"), format!("Klucz do fal.ai: {secret}"), format!("my_fal_account_01:{secret}"),
        ] {
            let hidden = hide_keys(&text);
            assert!(hidden.contains("[secret hidden: ") && !hidden.contains("0123456789abcdef"), "{hidden}");
            assert_eq!(hide_keys(&hidden), hidden, "nothing more to hide");
        }
        for text in [
            "fal.ai key is needed for the renders", "The fal key belongs to the RunStage account.", "src/episodic_memory/search.rs:1048",
            "at 2026-12-28T20:43:00 the server started", "swarmhub-workspace-server:the-long-name-of-another-thing",
            "https://example.com:8443/some/long/path/without/secrets",
        ] {
            assert_eq!(hide_keys(text), text);
        }
    }

    #[test]
    fn a_request_that_is_only_a_code_loses_it_everywhere() {
        for said in ["0000", "482913", "0000 again", "kod 0000", "Pin: 0000", "0000 teraz", "482 913", "482-913", "it's 00001111", "`0000`"] {
            let body = format!("Request:\n{said}\n\nReply:\nI entered 0000 and it went through.");
            let (title, body) = without_passcodes(said, &body).unwrap_or_else(|| panic!("{said}"));
            assert!(!title.contains("0000") && !body.contains("0000") && !body.contains("913"), "{title} / {body}");
            assert!(body.contains("it went through."), "the rest stays");
            assert_eq!(without_passcodes(&title, &body), None, "nothing more to hide");
        }
        for said in ["#4821", "Approve 4821 units", "2026-12-28", "Order 4821 for the Berlin team", "123", "123456789"] {
            assert_eq!(without_passcodes(said, &format!("Request:\n{said}\n\nReply:\nDone, it is on its way.")), None, "{said}");
        }
    }

    #[test]
    fn codes_go_wherever_the_episode_speaks_of_a_passcode() {
        for (said, reply) in [
            ("Open the Revolut app with 0000", "The passcode was accepted."), ("Use 482913 for it", "The OTP worked."),
            ("wpisz 0000 i zatwierdź", "Kod weryfikacyjny przyjęty."), ("2FA is 482913", "Logged in."),
            ("the verification code is 482-913", "Logged in."), ("PIN #0000", "Done."), ("G-482913 is the login code", "Done."),
        ] {
            let (_, body) = without_passcodes("t", &format!("Request:\n{said}\n\nReply:\n{reply}")).unwrap_or_else(|| panic!("{said}"));
            assert!(!body.contains("0000") && !body.contains("913"), "{body}");
        }
        let text = "Request:\nThe PIN page for hand-off #14351 of 2026-12-28 costs $1500 and took 1200ms.";
        assert_eq!(without_passcodes("t", text), None, "task numbers, dates, amounts and times stay");
        assert_eq!(without_passcodes("t", "Request:\nBuild 4821 is out.\n\nReply:\nGood."), None);
        assert_eq!(comparable("use 0000 now"), comparable("use [secret hidden: passcode] now"));
    }
}
