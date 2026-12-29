//! Secrets that `project_notes::secret_scan` and `secret_mask` do not know: `id:secret` key pairs as fal.ai hands
//! them out, and passcodes, which are nothing but a few digits. `ingest::sanitize_text` and
//! `ingest::sanitize_episode` call this for everything that is stored, repaired, scrubbed at start or embedded.
//!
//! Both only hide the value. Running them on their own result changes nothing, which the scrub at start and
//! `memory repair` rely on.

use super::steers;
use regex::{Captures, Regex};
use std::{collections::HashSet, ops::Range, sync::LazyLock};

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
    r"|has[lł](?:o|a|em)[ -]jednoraz\w*",
    // `sb-mail wait-code` prints the one-time code that a service sent by mail.
    r"|wait[-_]codes?)\b",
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
/// Words after which even `#4821` is a code and not the number of a task, or a prefixed token (`totp-482913`) is a code.
const LABELS: &[&str] = &[
    "pin", "passcode", "password", "code", "otp", "totp", "2fa", "mfa", "sms", "kod", "haslo", "hasło",
];

// What tells an ordinary number from a passcode. All of these look only at the text right beside the number.

/// How much of the text in front of a number is looked at.
const BESIDE_CHARS: usize = 80;
/// `the code is`, `kod z tej wiadomości:`, `` wait-code ` ``: a label, and nothing after it that is about something else.
static LABELLED: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!(
    r"(?i)\b(?:pass[ -]?codes?|passwords?|codes?|pins?|t?otps?|2fa|mfa|sms|kod(?:u|em|y|ów)?|has[lł](?:o|a|em)|wait[-_]codes?)\b",
    r#"(?:[\s:=>→–—"'`*(-]|\b(?:is|was|are|gave|returned|got|printed|to|jest|był|by|from|in|via|the|this|that|new|now|my|your|message|msg|e?-?mail|sms"#,
    r"|z|ze|do|w|tej|tego|nowy|teraz|mój|twój|wiadomo[sś]ci|maila)\b)*",
    // `kod do Revoluta to`, `the PIN for the card is`.
    r#"(?:[ \t]+(?:for|to|do)[ \t]+(?:\w+[ \t]+){0,2}?[\w.-]+[ \t]*(?:\b(?:is|was|to|jest)\b|[:=–—-])[\s"'`*]*)?$"#,
)).unwrap());
/// `4821 is the PIN`, `FB-12345 is your confirmation code`.
static NAMED_AFTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r#"(?i)^["'`*]*[ \t]+(?:is|was|as|to|jest|jako)[ \t]+(?:\w+[ \t]+){0,4}?(?:pass[ -]?code|password|code|pin|t?otp|kod|has[lł]o)\b"#,
).unwrap());
/// `use 2026`, `wpisz 2026`, `gave 2026`: somebody types it or a command printed it.
static TYPED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\b(?:enter\w*|typed?|used?|with|gave|returned|got|printed|wpis\w*|poda\w*)[ \t]+["'`*]*$"#).unwrap());
/// `msg 12345`, `todos 7230, 7231 and`, `wiadomość nr`.
static NUMBERED: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!(
    r"(?i)\b(?:todos?|tasks?|msgs?|messages?|issues?|tickets?|prs?|mrs?|episodes?|hand-?offs?|events?|jobs?|commits?|builds?",
    r"|lines?|ports?|pids?|iso|rfc|zadani[aeu]|wiadomo[sś](?:ć|c|ci)|zg[lł]oszeni[aeu])",
    r"(?:[ \t]+(?:nr|no|id|ids|number|numer)\b[.:]?)?[ \t]+(?:#?[0-9]+(?:,|[ \t]+(?:and|or|i|oraz|lub)\b|[ \t]*&)[ \t]+)*$",
)).unwrap());
/// The word a number is glued to: `todo-7230`, `issues/7230`.
static GLUED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([^\W_]{2,})[-/]$").unwrap());
/// `search.rs:1048`, `example.com:8443`, `localhost:8080`.
static PLACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:[./][\w-]*[^\W\d_][\w-]*|\blocalhost):$").unwrap());
/// `28 December`, `Dec 28, `, `Q4 `, `year `: an explicit date right in front of a year.
static DATE_BEFORE: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!(
    r"(?i)\b(?:(?:jan|feb|mar|apr|may|june?|july?|aug|sept?|oct|nov|dec)(?:uary|ruary|ch|il|ust|ember|ober)?\.?",
    r"|stycz\w*|lut(?:y|ego)|mar(?:zec|ca)|kwie\w*|maja?|czerw\w*|lip(?:iec|ca)|sierp\w*|wrze\w*|pa[zź]dz\w*|listopad\w*|grud\w*",
    r"|q[1-4]|year|rok|roku)",
    r"(?:[ \t]+[0-9]{1,2}(?:st|nd|rd|th)?)?,?[ \t]+$",
)).unwrap());
/// `in 2026`, `since 2025`, `od 2024`: a bare preposition in front of a year, only trusted when not directly labelled.
static PREP_BEFORE: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r"(?i)\b(?:in|since|until|till|by|from|of|during|before|after|w|od|do|z|ze|przed|po)[ \t]+$",
).unwrap());
static DATE_AFTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[ \t]*(?:r\.|roku?\b|year\b)").unwrap());
/// Years people write about without a date around them: "the 2026 budget". A birth year is a common PIN and not here.
const YEARS_NOW: std::ops::RangeInclusive<u32> = 2010..=2039;
const YEARS: std::ops::RangeInclusive<u32> = 1900..=2099;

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

/// The messages of an episode that are a code and nothing else.
fn sent_alone<'a>(title: &'a str, body: &'a str) -> impl Iterator<Item = &'a str> {
    std::iter::once(title)
        .chain(steers::said(body).split("\n---\n").flat_map(|part| part.split("\n\n")))
        .filter(|text| only_a_code(text))
}

/// Whether an episode has to do with a passcode: it says so, or the person sent nothing but one.
fn about_a_code(title: &str, body: &str) -> bool {
    PASSCODE.is_match(title) || PASSCODE.is_match(body) || sent_alone(title, body).next().is_some()
}

fn digits(number: &str) -> String {
    number.chars().filter(char::is_ascii_digit).collect()
}

/// Whether the text beside a number says that it is a year, or the number of a task, a message or a line, and not a
/// passcode. In doubt it is a passcode.
fn ordinary(text: &str, code: &Range<usize>) -> bool {
    let (mut before, after) = (&text[..code.start], &text[code.end..]);
    // The marker of a code that is gone already has the word "passcode" in it.
    if let Some((_, rest)) = before.rsplit_once("[secret hidden:") {
        before = rest.split_once(']').map_or("", |(_, rest)| rest);
    }
    if let Some((at, _)) = before.char_indices().rev().nth(BESIDE_CHARS) {
        before = &before[at..];
    }
    if NAMED_AFTER.is_match(after) {
        return false;
    }
    if let Some(word) = GLUED.captures(before).and_then(|found| found.get(1)) {
        // `G-482913` and `FB-12345` are how some services write a code.
        return word.as_str().chars().any(char::is_lowercase) && !LABELS.contains(&word.as_str().to_lowercase().as_str());
    }
    let year = Some(&text[code.clone()]).filter(|number| number.len() == 4).and_then(|number| number.parse::<u32>().ok());
    if year.is_some_and(|year| YEARS.contains(&year)) && (DATE_BEFORE.is_match(before) || DATE_AFTER.is_match(after)) {
        return true;
    }
    if LABELLED.is_match(before) {
        return false;
    }
    if year.is_some_and(|year| YEARS.contains(&year)) && PREP_BEFORE.is_match(before) {
        return true;
    }
    NUMBERED.is_match(before) || PLACE.is_match(before)
        || (year.is_some_and(|year| YEARS_NOW.contains(&year)) && !TYPED.is_match(before))
}

/// `hides`: whether this one of the possible codes goes.
fn hide_codes(text: &str, hidden: &str, hides: impl Fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for code in codes(text).into_iter().filter(|code| hides(&text[code.clone()])) {
        out.push_str(&text[from..code.start]);
        out.push_str(hidden);
        from = code.end;
    }
    out.push_str(&text[from..]);
    out
}

/// Title and body of an episode without its passcodes. `None`: it has none. Where a passcode is the subject, every
/// number that can be one goes, unless the text beside it says what else it is (`ordinary`): which of the others is the
/// passcode cannot be told, and a lost order number costs less. A number that is a passcode in one place goes in all.
pub(super) fn without_passcodes(title: &str, body: &str) -> Option<(String, String)> {
    if (codes(title).is_empty() && codes(body).is_empty()) || !about_a_code(title, body) {
        return None;
    }
    let mut secret: HashSet<String> = HashSet::new();
    for text in [title, body] {
        secret.extend(codes(text).iter().filter(|code| !ordinary(text, code)).map(|code| digits(&text[(*code).clone()])));
    }
    for text in sent_alone(title, body) {
        secret.extend(codes(text).into_iter().map(|code| digits(&text[code])));
    }
    if secret.is_empty() {
        return None;
    }
    let without = |text: &str| hide_codes(text, HIDDEN_CODE, |number| secret.contains(&digits(number)));
    let (title, body) = (without(title), without(body));
    // What went no longer stands beside the others. Going on until nothing more goes keeps the promise that a second
    // run changes nothing; each round takes at least one number.
    without_passcodes(&title, &body).or(Some((title, body)))
}

/// `text` with every possible code, hidden or not, written the same way. Whether a turn holds a message must not
/// depend on which of the two spoke of a passcode: a message taken for a new one would be stored with its digits.
pub(super) fn comparable(text: &str) -> String {
    hide_codes(&text.replace(HIDDEN_CODE, "•"), "•", |_| true)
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
            format!("FAL_KEY={} from msg 12345 of 2026", pair()),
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
        // An episode of an earlier version lost the number of the todo. It still holds the message that names it.
        assert_eq!(comparable("the PIN fix, todo-7230"), comparable("the PIN fix, todo-[secret hidden: passcode]"));
    }

    /// What the gate leaves of a turn in which the person said `said`.
    fn left(said: &str, reply: &str) -> String {
        let body = format!("Request:\n{said}\n\nReply:\n{reply}");
        let Some((_, clean)) = without_passcodes("A turn", &body) else { return body };
        assert_eq!(without_passcodes("A turn", &clean), None, "a second run changes nothing: {clean}");
        clean
    }

    #[test]
    fn the_code_that_wait_code_prints_is_hidden() {
        for reply in [
            "`sb-mail wait-code` gave `482913`, and I am signed in.", "sb-mail wait-code --from apple: 482913. Signed in.",
            "wait-code 482913", "I ran wait-code.\n\n482913\n\nThen the page opened.", "wait_code returned {\"code\":\"482913\"}",
            "wait-code → message 482913", "Used 482913 from `sb-mail wait-code` for msg 71174.",
        ] {
            let clean = left("Sign in to the store", reply);
            assert!(!clean.contains("482913") && clean.contains(HIDDEN_CODE), "{clean}");
            assert_eq!(clean.contains("71174"), reply.contains("71174"), "{clean}");
        }
        let text = "Request:\nHow long does wait-code wait?\n\nReply:\nUp to 120 seconds, see todo-7230.";
        assert_eq!(without_passcodes("t", text), None);
    }

    #[test]
    fn a_payment_passcode_goes_wherever_it_stands() {
        for (said, reply) in [
            ("The Revolut passcode is 4821", "Entered 4821, the payment went through."), ("4821", "I used 4821 for todo-4821 and it worked."),
            ("Revolut PIN: 1987", "I typed 1987 and paid."), ("Open the Revolut app with 2026", "The passcode was accepted."),
            ("the pin is `2026`", "Paid with it."), ("2026 is the PIN", "Paid."), ("kod do Revoluta to 2026", "Kod aplikacji przyjęty."),
            ("PIN:\n2026", "Paid."), ("The code from the message 482913", "The SMS code worked."),
            ("kod z tej wiadomości 482913", "Kod SMS przyjęty."), ("FB-48213 is your confirmation code", "Done."),
        ] {
            let clean = left(said, reply);
            for number in ["4821", "1987", "2026", "482913", "48213"] {
                assert!(!clean.contains(number), "{clean}");
            }
        }
    }

    #[test]
    fn years_and_the_numbers_of_messages_and_todos_stay_beside_a_passcode() {
        for text in [
            "The new PIN page is due in 2026, the passcode audit in January 2027.", "On 28 December 2025 the 2FA login broke.",
            "2FA since Dec 28, 2025; the 2026 budget covers it.", "Kod SMS działa od 28 grudnia 2026 r.",
            "The OTP fix is msg 12345, see also #54321 and #7230.", "Message 12345 asks for the 2FA setup, message id 71174 answers it.",
            "The passcode rule is in todo-7230 (branch helper/fix-7142-pr2), todo 7273 and todos 7230, 7231 and 7232.",
            "Verification code page: issue 4821, PR 1234, hand-off 14351, episode 10244, build 4821.",
            "The PIN check stands in search.rs:1048 and runs on localhost:8443.", "Wiadomość nr 12345 jest o kodzie SMS, zadanie 7230 też.",
            "ISO 8601 dates on the 2FA page, https://example.com/issues/54321 has more.",
        ] {
            assert_eq!(left(text, "Noted, thanks for that."), format!("Request:\n{text}\n\nReply:\nNoted, thanks for that."));
        }
        // One number of each kind beside a real code.
        let clean = left("The OTP for todo-7230 of 28 December 2026 is 482913", "msg 12345 has it too.");
        assert!(clean.contains("todo-7230 of 28 December 2026 is [secret hidden: passcode]") && clean.contains("msg 12345"), "{clean}");
        // Nothing beside it says what it is.
        assert!(!left("The 2FA page shows 54321", "I see it.").contains("54321"));
    }

    #[test]
    fn year_like_wait_codes_prefixed_codes_and_labelled_years_are_hidden() {
        for reply in [
            "wait_code: 2026", "`sb-mail wait-code` gave `2026`", "wait-code returned 2026",
            "wait_code got 2026", "sb-mail wait-code printed 2026", "The PIN returned 2026",
        ] {
            let clean = left("Sign in", reply);
            assert!(!clean.contains("2026") && clean.contains(HIDDEN_CODE), "{reply} -> {clean}");
        }
        for token in [
            "totp-482913", "2fa-482913", "mfa-482913", "sms-482913", "password-482913",
            "haslo-482913", "hasło-482913", "wait-code-482913", "wait_code-482913",
        ] {
            let clean = left("Sign in with the OTP", token);
            assert!(!clean.contains("482913") && clean.contains(HIDDEN_CODE), "{token} -> {clean}");
        }
        for token in ["totp-2026", "wait-code-2026", "wait_code-2026"] {
            let clean = left("Sign in with the OTP", token);
            assert!(!clean.contains("2026") && clean.contains(HIDDEN_CODE), "{token} -> {clean}");
        }
        for (phrase, reply, number) in [
            ("kod do 1984", "Kod SMS przyjęty.", "1984"), ("PIN from 1984", "Done.", "1984"),
            ("passcode in 2026", "Done.", "2026"), ("kod z 1984", "Kod SMS przyjęty.", "1984"),
            ("PIN in 2026", "Done.", "2026"),
        ] {
            let clean = left(phrase, reply);
            assert!(!clean.contains(number) && clean.contains(HIDDEN_CODE), "{phrase} -> {clean}");
        }
        for (text, reply) in [
            ("The 2FA rollout happened in 1984.", "Noted."),
            ("passcode in January 2026", "Noted."),
            ("kod do 28 grudnia 2026", "Kod SMS przyjęty."),
            ("kod z 28 grudnia 2026", "Kod SMS przyjęty."),
            ("PIN from 2026 r.", "Noted."),
            ("The OTP rule is tracked in todo-7273.", "Noted."),
        ] {
            assert_eq!(left(text, reply), format!("Request:\n{text}\n\nReply:\n{reply}"), "{text}");
        }
    }
}
