//! Automatic todo continuity (Workstream A, P0-2):
//! 1. Substantive person messages auto-create an `in_progress` todo (`external_ref='journal:<task_id>'`)
//!    with bilingual PL/EN filtering for acks, thanks, plain yes/no, automatic messages, and same-topic follow-ups.
//! 2. Inter-bot asks (`external_ref='message:<msg_id>'`) and hand-offs (`external_ref='handoff:<msg_id>'`)
//!    auto-track on delivery without duplicates, inject `#todo-<id>` into the prompt, and close on answer
//!    (recorded as closed because answered — never fabricated as `completed_verified`; kept open with the
//!    owning bot when the answer reports a blocker, failure, or open review findings).
//! 3. Deterministic DB-backed open todos (`#todo-<id> [status] age title`, firm byte cap) for session
//!    rotations, new session boots (`warm_launches`), and quota fallback switches.
//! 4. Uncovered mid-turn steers (`task_status.state = 'steer_accepted'`) whose turn ended without covering
//!    them are re-queued into `person_pending` on `Turn::Ready` (reusing `#todo-5409` and `person_pending`).
//! 5. Failed `helper_followups` outbox rows are retried once with a 30-minute deadline and their linked todo
//!    is marked ready (`queued`) for the next wake.

use super::{Ctx, notes, rules, todo_questions, todo_waits, todos};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;

pub(crate) const BOOT_TODOS_LEAD: &str = "[Open Todos from DB]";
pub(crate) const BOOT_TODOS_MAX_BYTES: usize = 1_200;
const BOOT_TODOS_MAX_ITEMS: usize = 12;
const BOOT_TITLE_MAX_BYTES: usize = 80;
const BOOT_WAITING_MAX_ITEMS: usize = 3;

pub(crate) const STEER_SETTLE_GRACE_MS: i64 = 3 * 1_000;
pub(crate) const HELPER_FOLLOWUP_RETRY_DEADLINE_MS: i64 = 30 * 60 * 1_000;
/// A message typed into a session that ended is given to the next session only this long.
pub(super) const LOST_STEER_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1_000;

const PERSON_TITLE_MAX_CHARS: usize = 180;
const ASK_TITLE_MAX_CHARS: usize = 180;
const SENDER_MAX_CHARS: usize = 40;
const DETAIL_MAX_CHARS: usize = 500;

pub(crate) fn prompt_tracking_tag(todo_id: i64) -> String {
    format!("[Tracked as #todo-{todo_id} — update/close this ID, do NOT call todo_add]")
}

/// What a bot is asked for while its Todo still has a person's raw words as the title.
pub(crate) const NAME_TODO: &str = "first give it a real title with todo_edit: one line of at most 80 characters \
     that starts with a verb, in the language of the message";

/// The tag for a person's message whose Todo has no written title yet. The Todo keeps its link to the message.
fn prompt_naming_tag(todo_id: i64) -> String {
    format!(
        "[Tracked as #todo-{todo_id} — update/close this ID, do NOT call todo_add. If this is work, {NAME_TODO}, \
         and the detail \"Done when: ...\"]"
    )
}

/// Whether the title is still what the server took from a person's message. Every change of a title is kept in
/// `bot_todo_edits`, whoever made it.
pub(crate) fn has_raw_title(db: &Connection, todo_id: i64) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM bot_todos t
             WHERE t.id = ?1 AND t.source = 'bot' AND t.external_ref GLOB 'journal:*'
               AND NOT EXISTS (SELECT 1 FROM bot_todo_edits e WHERE e.todo_id = t.id AND e.field = 'title'))",
    )?
    .query_row([todo_id], |r| r.get(0))
}

/// Removes tracking tags, only in the exact form SwarmHub adds, with the blank line before them,
/// so a person never sees them in a chat. Similar words typed by a person stay.
pub(crate) fn strip_tracking_tags(mut text: String) -> String {
    const PREFIX: &str = "[Tracked as #todo-";
    let mut from = 0;
    while let Some(start) = text[from..].find(PREFIX).map(|at| from + at) {
        let digits = text[start + PREFIX.len()..].bytes().take_while(u8::is_ascii_digit).count();
        let tag = text[start + PREFIX.len()..][..digits].parse::<i64>().ok().and_then(|id| {
            [prompt_tracking_tag(id), prompt_naming_tag(id)].into_iter().find(|tag| text[start..].starts_with(tag.as_str()))
        });
        match tag {
            Some(tag) => {
                let before = text[..start].trim_end_matches('\n').len();
                text.replace_range(before..start + tag.len(), "");
                from = before;
            }
            None => from = start + PREFIX.len(),
        }
    }
    text
}

/// Extracts every `#todo-<id>` already injected via [`append_tracking_tag`] in `prompt`.
pub(crate) fn extract_tracked_todo_ids(prompt: &str) -> Vec<i64> {
    const PREFIX: &str = "[Tracked as #todo-";
    let mut ids = Vec::new();
    let mut rest = prompt;
    while let Some(pos) = rest.find(PREFIX) {
        let after = &rest[pos + PREFIX.len()..];
        let digits_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0
            && let Ok(id) = after[..digits_len].parse::<i64>()
            && id > 0
            && !ids.contains(&id)
        {
            ids.push(id);
        }
        rest = &after[digits_len..];
    }
    ids
}

/// Appends the compact tracking tag without breaking trailing `Before finishing your turn, ...`
/// hand-off closing instructions and without duplicating an existing tag for the same ID.
pub(crate) fn append_tracking_tag(prompt: &str, todo_id: i64) -> String {
    append_tag(prompt, todo_id, &prompt_tracking_tag(todo_id))
}

/// The same for a person's message: with a raw title the bot is asked for a real one. The longer tag gives way to the
/// plain one where it does not fit.
pub(crate) fn append_person_tag(prompt: &str, todo_id: i64, raw_title: bool, fits: impl Fn(&str) -> bool) -> String {
    if raw_title {
        let tagged = append_tag(prompt, todo_id, &prompt_naming_tag(todo_id));
        if tagged != prompt && fits(&tagged) {
            return tagged;
        }
    }
    let tagged = append_tracking_tag(prompt, todo_id);
    if fits(&tagged) { tagged } else { prompt.to_owned() }
}

fn append_tag(prompt: &str, todo_id: i64, tag: &str) -> String {
    let needle = format!("[Tracked as #todo-{todo_id} ");
    if prompt.contains(&needle) {
        return prompt.to_owned();
    }
    let combined = notes::append_dynamic(prompt, tag);
    if crate::core::validate_task(&combined).is_ok() {
        combined
    } else {
        prompt.to_owned()
    }
}

// ---- 1. Substantive Person Message Classifier & Auto-Tracker ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PersonMessageDecision {
    Skip(&'static str),
    Reuse(i64),
    Create,
}

const AUTOMATIC_PREFIXES: &[&str] = &[
    "[From SwarmHub]",
    "[Planned check-in",
    "[Mission cycle",
    "[SwarmHub",
    "[Message from the bot",
    "[Answer from the bot",
    "[Report from the bot",
    "[Open hand-off",
    "FIRST run: ",
    "Standing instructions for this whole conversation:",
    "The chat so far, carried over",
    "The person's last message, which your earlier model could not answer:",
    "[Trigger",
    "Auto-approved",
    "NOTHING TO REPORT",
];

const ACK_AND_THANKS_PHRASES: &[&str] = &[
    // English
    "ok", "okay", "k", "kk", "okey", "okey dokey", "thanks", "thank you", "thx", "ty", "tysm",
    "got it", "understood", "noted", "cool", "great", "awesome", "nice", "perfect", "sounds good",
    "lgtm", "makes sense", "all good", "good", "fine", "sure thing", "cheers", "np", "no problem",
    "welcome", "roger", "ack", "copy", "copy that", "will do", "done", "sweet", "super",
    "brilliant", "amazing", "wonderful", "thanks a lot", "thank you so much", "appreciate it",
    "looks good", "good job", "well done", "nice work", "great job", "hi", "hello", "hey", "yo",
    "ping", "test", "testing", "alright", "all right", "fair enough", "right", "great thanks",
    "ok thanks", "okay thanks", "ok thank you", "got it thanks", "cool thanks", "nice thanks",
    "perfect thanks", "awesome thanks", "sounds good thanks", "thank you very much",
    "good morning", "good afternoon", "good evening", "good night", "see you", "bye",
    // Polish
    "okej", "dzięki", "dzieki", "dziękuję", "dziekuje", "dziękuje", "dziękuję bardzo",
    "dziekuje bardzo", "świetnie", "swietnie", "ekstra", "extra", "git", "spoko", "jasne",
    "rozumiem", "zrozumiałem", "zrozumialem", "zrozumiałam", "zrozumialam", "zanotowane",
    "przyjąłem", "przyjalem", "przyjęłam", "przyjelam", "dobra", "dobrze", "fajnie", "idealnie",
    "brzmi dobrze", "wygląda dobrze", "wyglada dobrze", "w porządku", "w porzadku", "ok dzięki",
    "ok dzieki", "okej dzięki", "okej dzieki", "dzięki wielkie", "dzieki wielkie", "super dzięki",
    "super dzieki", "świetna robota", "swietna robota", "dobra robota", "brawo", "elegancko",
    "lux", "gitara", "cześć", "czesc", "hej", "hejka", "siema", "dzieki wielkie", "dzięki bardzo",
    "dzieki bardzo", "jasne dzięki", "jasne dzieki", "spoko dzięki", "spoko dzieki",
    "rozumiem dzięki", "rozumiem dzieki", "super robota", "wszystko jasne", "wszystko ok",
    "wszystko okej", "jest ok", "jest git", "działa", "dziala",
    "dzień dobry", "dzien dobry", "dobry wieczór", "dobry wieczor", "dobranoc",
    "na razie", "do zobaczenia", "nie ma sprawy", "nie ma za co", "miłego dnia", "milego dnia",
];

const ACK_FILLER_TOKENS: &[&str] = &[
    "ok", "okay", "k", "kk", "okej", "thanks", "thank", "you", "thx", "ty", "tysm", "a", "lot",
    "so", "much", "very", "great", "awesome", "cool", "nice", "perfect", "super", "good", "fine",
    "got", "it", "noted", "understood", "sounds", "looks", "lgtm", "cheers", "roger", "copy",
    "that", "all", "job", "work", "well", "done", "hi", "hello", "hey", "appreciate",
    "dzięki", "dzieki", "dziękuję", "dziekuje", "dziękuje", "bardzo", "wielkie", "świetnie",
    "swietnie", "ekstra", "extra", "git", "spoko", "jasne", "rozumiem", "dobra", "dobrze",
    "fajnie", "idealnie", "brzmi", "wygląda", "wyglada", "w", "porządku", "porzadku", "brawo",
    "robota", "elegancko", "lux", "gitara", "cześć", "czesc", "hej", "siema", "wszystko", "jest",
];

const YES_NO_PHRASES: &[&str] = &[
    // English
    "yes", "yeah", "yep", "yup", "ya", "no", "nope", "nah", "sure", "go", "go ahead", "proceed",
    "approved", "approve", "confirm", "confirmed", "do it", "go for it", "yes please",
    "no thanks", "no thank you", "cancel", "stop", "skip", "skip it", "leave it", "never mind",
    "nevermind", "abort",
    "option 1", "option 2", "option 3", "1", "2", "3", "a", "b", "c", "yes go ahead",
    "yes proceed", "yes do it", "no skip it", "no leave it", "not now", "later", "pass",
    // Polish
    "tak", "nie", "pewnie", "dawaj", "działaj", "dzialaj", "rób", "rob", "rób to", "rob to",
    "ok rób", "ok rob", "zatwierdzam", "potwierdzam", "zgadzam się", "zgadzam sie", "zgoda",
    "anuluj", "odpuść", "odpusc", "pomiń", "pomin", "opcja 1", "opcja 2", "opcja 3",
    "tak poproszę", "tak poprosze", "nie dzięki", "nie dzieki", "tak dawaj", "tak działaj",
    "tak dzialaj", "tak zrób", "tak zrob", "nie trzeba", "nie rób", "nie rob", "zostaw",
    "zostaw to", "nie teraz", "później", "pozniej", "możesz", "mozesz", "śmiało", "smialo",
    "tak śmiało", "tak smialo", "tak potwierdzam", "tak zgoda", "nie anuluj",
];

pub(super) const SHORT_TASK_VERBS: &[&str] = &[
    // English
    "fix", "check", "run", "deploy", "build", "test", "add", "remove", "delete", "update",
    "merge", "revert", "restart", "investigate", "debug", "review", "create", "write", "send",
    "ship", "open", "close", "clean", "sync", "migrate", "refactor", "audit", "verify", "push",
    "pull", "rebasing", "rebase", "bump", "release", "bump", "inspect", "read", "find", "search",
    "compare", "summarize", "list", "show", "explain", "measure", "benchmark", "profile",
    // Polish
    "napraw", "sprawdź", "sprawdz", "uruchom", "odpal", "wdroż", "wdroz", "zbuduj", "przetestuj",
    "dodaj", "usuń", "usun", "zaktualizuj", "zmerguj", "cofnij", "zrestartuj", "zbadaj",
    "przejrzyj", "utwórz", "utworz", "stwórz", "stworz", "napisz", "wyślij", "wyslij", "otwórz",
    "otworz", "zamknij", "wyczyść", "wyczysc", "zsynchronizuj", "zrefaktoruj", "zweryfikuj",
    "wypchnij", "wydaj", "porównaj", "porownaj", "podsumuj", "pokaż", "pokaz", "wyjaśnij",
    "wyjasnij", "policz", "zmierz", "znajdź", "znajdz", "poszukaj", "zrób", "zrob", "ogarnij",
    "zmień", "zmien", "popraw", "dopisz", "prześlij", "przeslij",
];

const STOPWORDS: &[&str] = &[
    // English
    "the", "and", "for", "that", "this", "with", "from", "have", "will", "would", "could",
    "should", "please", "also", "just", "make", "sure", "into", "about", "when", "where",
    "what", "which", "there", "their", "them", "then", "than", "been", "being", "were",
    "your", "more", "some", "need", "want", "still", "only", "after", "before", "over",
    // Polish
    "oraz", "albo", "jest", "było", "bylo", "będzie", "bedzie", "może", "moze", "żeby", "zeby",
    "przez", "jako", "który", "ktory", "która", "ktora", "które", "ktore", "tutaj", "teraz",
    "jeszcze", "tylko", "bardzo", "proszę", "prosze", "tego", "temu", "tym", "taki", "taka",
    "takie", "więc", "wiec", "albo", "jeśli", "jesli", "kiedy", "gdzie", "przed", "mnie", "sobie",
];

pub(super) fn normalize_short_phrase(raw: &str) -> String {
    let stripped = raw.trim();
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = false;
    for ch in stripped.chars() {
        let lower_iter = ch.to_lowercase();
        if ch.is_alphanumeric() {
            for lc in lower_iter {
                out.push(lc);
            }
            prev_space = false;
        } else if ch.is_whitespace() || matches!(ch, ',' | ';' | ':' | '.' | '!' | '?' | '-' | '–' | '—' | '/' | '(' | ')') {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        }
    }
    out.trim().to_owned()
}

pub(super) fn strip_message_tag(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("[SwarmHub message #")
        && let Some(end) = rest.find(']')
        && end > 0
        && rest[..end].bytes().all(|b| b.is_ascii_digit())
    {
        return rest[end + 1..].trim_start_matches(['\r', '\n', ' ', '\t']);
    }
    trimmed
}

fn is_automatic_message(raw: &str) -> bool {
    let trimmed = raw.trim_start();
    if trimmed.is_empty() {
        return true;
    }
    AUTOMATIC_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
        || super::quota_fallback::is_choice(trimmed)
}

/// Matches a short phrase (up to 6 tokens, no `?`) that decomposes completely into 1..=3
/// multi-char phrases from `ACK_AND_THANKS_PHRASES` / `YES_NO_PHRASES`. Single-character option
/// replies (`"1"`, `"a"`, `"k"`) are excluded from composition so they only match standalone.
fn matches_phrase_composition(normalized: &str, require_yes_no: bool) -> bool {
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.is_empty() || tokens.len() > 6 {
        return false;
    }
    fn dfs(tokens: &[&str], pos: usize, parts: usize, saw_yes_no: bool, require_yes_no: bool) -> bool {
        if pos == tokens.len() {
            return !require_yes_no || saw_yes_no;
        }
        if parts >= 3 {
            return false;
        }
        let max_end = (pos + 4).min(tokens.len());
        for end in (pos + 1..=max_end).rev() {
            let seg = tokens[pos..end].join(" ");
            if seg.chars().count() < 2 {
                continue;
            }
            let is_yes_no = YES_NO_PHRASES.contains(&seg.as_str());
            let is_ack = ACK_AND_THANKS_PHRASES.contains(&seg.as_str());
            let allowed = if require_yes_no {
                is_yes_no || is_ack
            } else {
                is_ack
            };
            if allowed && dfs(tokens, end, parts + 1, saw_yes_no || is_yes_no, require_yes_no) {
                return true;
            }
        }
        false
    }
    dfs(&tokens, 0, 0, false, require_yes_no)
}

fn is_ack_or_thanks(raw: &str, normalized: &str) -> bool {
    if normalized.is_empty() {
        return true;
    }
    if ACK_AND_THANKS_PHRASES.contains(&normalized) {
        return true;
    }
    if !raw.contains('?') && matches_phrase_composition(normalized, false) {
        return true;
    }
    // Compound ack/thanks made exclusively of ack/filler tokens (e.g. "ok, super dzięki wielkie!").
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if !tokens.is_empty()
        && tokens.len() <= 5
        && !raw.contains('?')
        && tokens.iter().all(|tok| ACK_FILLER_TOKENS.contains(tok))
    {
        return true;
    }
    false
}

fn is_plain_yes_no(raw: &str, normalized: &str) -> bool {
    if normalized.is_empty() {
        return false;
    }
    if YES_NO_PHRASES.contains(&normalized) {
        return true;
    }
    // Quoted choice-card answer (`“Question”\nOption` or `In reply to “Question”\nOption`) is always an answer to an open card.
    if (raw.starts_with('“') || raw.starts_with("In reply to “")) && raw.contains("”\n") {
        return true;
    }
    // Short compound yes/no + ack replies with or without punctuation (e.g. "Yep, go ahead",
    // "ok go", "jasne, działaj", "No thanks, skip it", "Nie trzeba, zostaw to").
    if !raw.contains('?') && matches_phrase_composition(normalized, true) {
        return true;
    }
    false
}

fn extract_explicit_todo_ref(raw: &str) -> Option<i64> {
    let lower = raw.to_ascii_lowercase();
    let idx = lower.find("#todo-")?;
    let digits = &lower[idx + "#todo-".len()..];
    let len = digits.bytes().take_while(|b| b.is_ascii_digit()).count();
    if len == 0 {
        return None;
    }
    digits[..len].parse::<i64>().ok().filter(|&id| id > 0)
}

pub(super) fn extract_numeric_refs(raw: &str) -> HashSet<String> {
    let mut refs = HashSet::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > start {
                refs.insert(format!("#{}", &raw[start..end]));
            }
            i = end;
        } else {
            i += 1;
        }
    }
    refs
}

/// Simple prefix stemmer (up to 6 chars) so Polish inflections ("logowanie"/"logowania",
/// "migracja"/"migracji") and English variants ("deploy"/"deploying") match cleanly.
fn stem_token(tok: &str) -> String {
    let chars: Vec<char> = tok.chars().collect();
    if chars.len() <= 5 {
        tok.to_owned()
    } else {
        chars[..6.min(chars.len())].iter().collect()
    }
}

fn content_stems(raw: &str) -> HashSet<String> {
    let normalized = normalize_short_phrase(raw);
    normalized
        .split_whitespace()
        .filter(|tok| {
            tok.chars().count() >= 4
                && !STOPWORDS.contains(tok)
                && !SHORT_TASK_VERBS.contains(tok)
        })
        .map(stem_token)
        .collect()
}

fn looks_like_short_task(raw: &str, normalized: &str) -> bool {
    let char_count = raw.trim().chars().count();
    if char_count >= 25 {
        return true;
    }
    if char_count < 4 {
        return false;
    }
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.is_empty() {
        return false;
    }
    if raw.contains('#') || raw.contains('/') || raw.contains("http") || raw.contains('?') {
        return tokens.len() >= 2 || char_count >= 10;
    }
    if tokens.iter().any(|t| SHORT_TASK_VERBS.contains(t)) {
        return true;
    }
    // Two or more meaningful words (e.g. "status deployu", "CI failure") is usually a real short ask.
    tokens.len() >= 2 && tokens.iter().any(|t| t.chars().count() >= 4)
}

/// Words that turn up in the Todos of any bot and so say nothing about which one is meant (as stems).
const EVERYDAY_STEMS: &[&str] = &[
    "bots", "todo", "todos", "task", "tasks", "agent", "agents", "progra", "server", "person", "messag",
    "projec", "apps", "applic", "boty", "botów", "botow", "botom", "botami", "zadani", "zadań", "zadan",
    "agenta", "agenci", "serwer", "wiadom", "aplika",
];

/// The open Todo a message is clearly about, if there is exactly one best match. Only the title counts:
/// the detail also holds words SwarmHub wrote and every message attached earlier, so each of them would
/// make the next unrelated one match.
fn clear_topic_match(raw: &str, normalized: &str, open: &[&todos::BotTodo]) -> Option<i64> {
    let topic = |text: &str| -> HashSet<String> {
        content_stems(text).into_iter().filter(|stem| !EVERYDAY_STEMS.contains(&stem.as_str())).collect()
    };
    let message = topic(raw);
    // "Co z migracją?" asks about the one thing it names. "Uruchom Safari" is an order of its own.
    let asks_about_one = message.len() == 1
        && raw.trim().chars().count() <= 45
        && (raw.contains('?') || !normalized.split_whitespace().any(|word| SHORT_TASK_VERBS.contains(&word)));
    let mut best: Option<(usize, i64)> = None;
    let mut tied = false;
    for todo in open {
        let title = topic(&todo.title);
        let shared = message.intersection(&title).count();
        // Two shared words are chance in a long text: they must be much of the title and of the message.
        let clear = (shared >= 2 && shared * 2 >= title.len() && shared * 3 >= message.len())
            || (shared == 1 && asks_about_one);
        if !clear {
            continue;
        }
        match best {
            Some((most, _)) if shared < most => {}
            Some((most, _)) if shared == most => tied = true,
            _ => (best, tied) = (Some((shared, todo.id)), false),
        }
    }
    best.filter(|_| !tied).map(|(_, id)| id)
}

/// The newest open Todo that has one of the message's `#123` numbers in its title or detail.
fn todo_with_number(raw: &str, open: &[&todos::BotTodo]) -> Option<i64> {
    let refs = extract_numeric_refs(raw);
    if refs.is_empty() {
        return None;
    }
    open.iter()
        .find(|todo| {
            let text = format!("{} {}", todo.title, todo.detail.as_deref().unwrap_or_default());
            !extract_numeric_refs(&text).is_disjoint(&refs)
        })
        .map(|todo| todo.id)
}

/// The one of `todos` a message is clearly about: its `#todo-<id>`, a number they share or the topic.
pub(super) fn subject_of(raw: &str, todos: &[&todos::BotTodo]) -> Option<i64> {
    extract_explicit_todo_ref(raw)
        .filter(|id| todos.iter().any(|todo| todo.id == *id))
        .or_else(|| todo_with_number(raw, todos))
        .or_else(|| clear_topic_match(raw, &normalize_short_phrase(raw), todos))
}

/// Decides whether a person message should be skipped, reuse an open todo, or create a new one.
/// Conservative by design: when unsure whether a follow-up belongs to an open todo or asks for
/// something new, creates a new todo so nothing is lost.
pub(crate) fn classify_person_message(
    db: &Connection,
    bot_id: &str,
    text: &str,
) -> rusqlite::Result<PersonMessageDecision> {
    let trimmed = strip_message_tag(text);
    if is_automatic_message(trimmed) {
        return Ok(PersonMessageDecision::Skip("automatic"));
    }
    let normalized = normalize_short_phrase(trimmed);
    if is_ack_or_thanks(trimmed, &normalized) {
        return Ok(PersonMessageDecision::Skip("ack_or_thanks"));
    }
    if is_plain_yes_no(trimmed, &normalized) {
        return Ok(PersonMessageDecision::Skip("yes_no_reply"));
    }

    // The open local todos, those worked on first, then by most recently updated.
    let mut stmt = db.prepare_cached(
        "SELECT t.id, t.bot, b.name, t.title, t.status, t.source,
                t.helper_launch, t.helper_name, t.eta, t.detail,
                t.created_ms, t.updated_ms, t.completed_ms, t.parent_id, t.sort_order,
                t.external_ref, t.source_url
         FROM bot_todos t
         JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
         WHERE t.bot = ?1
           AND t.source IN ('bot', 'user')
           AND t.status NOT IN ('done', 'dismissed')
         ORDER BY
           CASE t.status WHEN 'in_progress' THEN 0 WHEN 'in_review' THEN 1 ELSE 2 END,
           t.updated_ms DESC,
           t.id DESC",
    )?;
    let mut open: Vec<todos::BotTodo> = stmt
        .query_map([bot_id], todos::read_todo)?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    todo_waits::attach(db, &mut open)?;

    // A named `#todo-<id>` always means that open todo, whatever its state.
    if let Some(ref_id) = extract_explicit_todo_ref(trimmed)
        && open.iter().any(|t| t.id == ref_id)
    {
        return Ok(PersonMessageDecision::Reuse(ref_id));
    }

    // Otherwise attach only on another named number (`#412`) or a clear match with a todo that is worked
    // on or waits, never because a todo happens to be open. When unsure, create a new one: a request
    // hidden in the detail of an unrelated todo gets lost.
    let current: Vec<&todos::BotTodo> = open
        .iter()
        .filter(|t| matches!(t.status.as_str(), "in_progress" | "in_review" | todo_waits::WAITING))
        .take(25)
        .collect();
    if let Some(id) = todo_with_number(trimmed, &current)
        .or_else(|| clear_topic_match(trimmed, &normalized, &current))
    {
        return Ok(PersonMessageDecision::Reuse(id));
    }

    // Short non-task fragments (after checking explicit todo refs & topic match).
    if !looks_like_short_task(trimmed, &normalized) {
        return Ok(PersonMessageDecision::Skip("non_substantive"));
    }

    Ok(PersonMessageDecision::Create)
}

fn collapse_single_line(raw: &str, max_chars: usize) -> String {
    let masked = crate::secret_mask::mask(raw);
    let mut out = String::new();
    let mut prev_space = false;
    let mut count = 0usize;
    let mut truncated = false;
    for ch in masked.trim().chars() {
        let normalized = if ch.is_control() || ch.is_whitespace() { ' ' } else { ch };
        if normalized == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(normalized);
        count += 1;
    }
    if truncated {
        let keep = max_chars.saturating_sub(1);
        let prefix: String = out.chars().take(keep).collect();
        format!("{}…", prefix.trim_end())
    } else {
        out.trim().to_owned()
    }
}

fn extract_first_meaningful_line(raw: &str, max_chars: usize) -> String {
    for raw_line in raw.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        loop {
            let trimmed = line
                .trim_start_matches(['#', '>', '-', '*', '•'])
                .trim_start();
            if trimmed.len() == line.len() {
                break;
            }
            line = trimmed;
        }
        let cleaned = collapse_single_line(line, max_chars);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    collapse_single_line(raw, max_chars)
}

fn next_root_order(db: &Connection, bot_id: &str) -> rusqlite::Result<i64> {
    let max: i64 = db.query_row(
        "SELECT coalesce(max(sort_order), 0) FROM bot_todos WHERE bot = ?1 AND parent_id IS NULL",
        [bot_id],
        |r| r.get(0),
    )?;
    Ok(max.saturating_add(1))
}

/// Inserts an `in_progress` `source='bot'` todo keyed idempotently by `(bot, external_ref)`.
/// Returns `(id, created_new)`.
fn upsert_bot_tracked_todo(
    db: &Connection,
    bot_id: &str,
    external_ref: &str,
    title: &str,
    detail: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<(i64, bool)>> {
    if let Some(existing_id) = db
        .query_row(
            "SELECT id FROM bot_todos WHERE bot = ?1 AND external_ref = ?2",
            params![bot_id, external_ref],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(Some((existing_id, false)));
    }
    let bot_exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bots WHERE id = ?1 AND removed_ms IS NULL)",
        [bot_id],
        |r| r.get(0),
    )?;
    if !bot_exists {
        return Ok(None);
    }
    let order = next_root_order(db, bot_id)?;
    let title = collapse_single_line(title, PERSON_TITLE_MAX_CHARS);
    let title = if title.is_empty() {
        format!("Tracked task ({external_ref})")
    } else {
        title
    };
    let detail = collapse_single_line(detail, DETAIL_MAX_CHARS);
    db.execute(
        "INSERT OR IGNORE INTO bot_todos
            (bot, title, status, source, detail, created_ms, updated_ms, sort_order, external_ref)
         VALUES (?1, ?2, 'in_progress', 'bot', ?3, ?4, ?4, ?5, ?6)",
        params![bot_id, title, detail, now_ms, order, external_ref],
    )?;
    let created = db.changes() > 0;
    let id: Option<i64> = db
        .query_row(
            "SELECT id FROM bot_todos WHERE bot = ?1 AND external_ref = ?2",
            params![bot_id, external_ref],
            |r| r.get(0),
        )
        .optional()?;
    if created {
        let _ = super::missions::reset_backoff(db, bot_id, now_ms);
    }
    Ok(id.map(|id| (id, created)))
}

fn person_task_state_key(bot_id: &str, task_id: i64) -> String {
    format!("person_todo:{bot_id}:{task_id}")
}

fn person_task_detail_key(bot_id: &str, task_id: i64) -> String {
    format!("person_todo_detail:{bot_id}:{task_id}")
}

fn append_followup_detail(existing: Option<&str>, task_id: i64, raw_text: &str) -> String {
    let marker = format!("[journal:{task_id}]");
    let existing_trimmed = existing.map(str::trim).unwrap_or("");
    if existing_trimmed.contains(&marker) {
        return existing_trimmed.to_owned();
    }
    let summary = collapse_single_line(raw_text, 220);
    let entry = if summary.is_empty() {
        format!("Follow-up {marker}")
    } else {
        format!("Follow-up {marker}: {summary}")
    };
    if existing_trimmed.is_empty() {
        return collapse_single_line(&entry, DETAIL_MAX_CHARS);
    }
    let sep = " | ";
    let combined = format!("{existing_trimmed}{sep}{entry}");
    if combined.chars().count() <= DETAIL_MAX_CHARS {
        return combined;
    }
    // Always preserve the newly added follow-up request within the 500-char detail cap.
    let entry_chars = entry.chars().count();
    let keep_prefix = DETAIL_MAX_CHARS.saturating_sub(entry_chars + sep.len() + 1);
    if keep_prefix >= 12 {
        let prefix: String = existing_trimmed.chars().take(keep_prefix).collect();
        format!("{}…{sep}{entry}", prefix.trim_end())
    } else {
        collapse_single_line(&entry, DETAIL_MAX_CHARS)
    }
}

/// Ensures a substantive delivered person message (`journal:<task_id>`) has a single `in_progress`
/// todo (or reuses the matching active todo on follow-up, appending the new request to its detail).
/// Idempotent across retries and restarts.
pub(crate) fn track_person_task(
    db: &Connection,
    bot_id: &str,
    task_id: i64,
    raw_text: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<(i64, bool)>> {
    if task_id <= 0 {
        return Ok(None);
    }
    let ext_ref = format!("journal:{task_id}");
    let followup_marker = format!("[{ext_ref}]");
    if let Some(existing_id) = db
        .query_row(
            "SELECT id FROM bot_todos
             WHERE bot = ?1 AND (external_ref = ?2 OR instr(coalesce(detail, ''), ?3) > 0)
             LIMIT 1",
            params![bot_id, ext_ref, followup_marker],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(Some((existing_id, false)));
    }
    let state_key = person_task_state_key(bot_id, task_id);
    if let Some(stored) = db
        .query_row(
            "SELECT value FROM bot_state WHERE key = ?1",
            [&state_key],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        && let Ok(existing_id) = stored.parse::<i64>()
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_todos WHERE id = ?1 AND bot = ?2)",
            params![existing_id, bot_id],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(Some((existing_id, false)));
    }
    let cleaned = strip_message_tag(raw_text);
    let mut decision = classify_person_message(db, bot_id, cleaned)?;
    // Nothing open is meant. A question that closed by itself may be: it opens again and gets the message.
    if matches!(decision, PersonMessageDecision::Create | PersonMessageDecision::Skip("non_substantive"))
        && let Some(reopened) = todo_questions::reopen_for(db, bot_id, cleaned, now_ms)?
    {
        decision = PersonMessageDecision::Reuse(reopened);
    }
    match decision {
        PersonMessageDecision::Skip(_) => Ok(None),
        PersonMessageDecision::Reuse(existing_id) => {
            let current_detail: Option<String> = db
                .query_row(
                    "SELECT detail FROM bot_todos WHERE id = ?1 AND bot = ?2",
                    params![existing_id, bot_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let next_detail = append_followup_detail(current_detail.as_deref(), task_id, cleaned);
            db.execute(
                "UPDATE bot_todos SET detail = ?3, updated_ms = max(updated_ms, ?4)
                 WHERE id = ?1 AND bot = ?2 AND status NOT IN ('done', 'dismissed')",
                params![existing_id, bot_id, next_detail, now_ms],
            )?;
            let _ = db.execute(
                "INSERT OR REPLACE INTO bot_state(key, value) VALUES (?1, ?2)",
                params![state_key, existing_id.to_string()],
            );
            // Appending may cut a long detail: keep the old one for a rollback.
            let _ = db.execute(
                "INSERT OR REPLACE INTO bot_state(key, value) VALUES (?1, ?2)",
                params![
                    person_task_detail_key(bot_id, task_id),
                    serde_json::json!({"before": current_detail, "after": next_detail}).to_string()
                ],
            );
            Ok(Some((existing_id, false)))
        }
        PersonMessageDecision::Create => {
            let title = extract_first_meaningful_line(cleaned, PERSON_TITLE_MAX_CHARS);
            let detail = format!("Auto-tracked person message {ext_ref}");
            let res = upsert_bot_tracked_todo(db, bot_id, &ext_ref, &title, &detail, now_ms)?;
            if let Some((id, _)) = res {
                let _ = db.execute(
                    "INSERT OR REPLACE INTO bot_state(key, value) VALUES (?1, ?2)",
                    params![state_key, id.to_string()],
                );
            }
            Ok(res)
        }
    }
}

/// Cleans up an untouched auto-created person todo (or strips an appended follow-up marker)
/// if the person message was not sent or released back for retry.
pub(crate) fn rollback_person_task(
    db: &Connection,
    bot_id: &str,
    task_id: i64,
) -> rusqlite::Result<usize> {
    if task_id <= 0 {
        return Ok(0);
    }
    let state_key = person_task_state_key(bot_id, task_id);
    let _ = db.execute("DELETE FROM bot_state WHERE key = ?1", [&state_key]);
    let ext_ref = format!("journal:{task_id}");
    let deleted = db.execute(
        "DELETE FROM bot_todos
         WHERE bot = ?1 AND source = 'bot' AND external_ref = ?2
           AND status = 'in_progress' AND created_ms = updated_ms",
        params![bot_id, ext_ref],
    )?;
    if deleted > 0 {
        return Ok(deleted);
    }
    // If this task was appended as a follow-up to an existing todo, take its part out again.
    let detail_key = person_task_detail_key(bot_id, task_id);
    let saved: Option<serde_json::Value> = db
        .query_row("SELECT value FROM bot_state WHERE key = ?1", [&detail_key], |r| r.get::<_, String>(0))
        .optional()?
        .and_then(|raw| serde_json::from_str(&raw).ok());
    db.execute("DELETE FROM bot_state WHERE key = ?1", [&detail_key])?;
    let needle = format!("Follow-up [{ext_ref}]");
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT id, detail FROM bot_todos
             WHERE bot = ?1 AND instr(coalesce(detail, ''), ?2) > 0 LIMIT 1",
            params![bot_id, needle],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((todo_id, detail)) = row {
        let restored = match &saved {
            Some(saved) if saved["after"].as_str() == Some(detail.as_str()) => {
                saved["before"].as_str().map(str::to_owned)
            }
            _ => Some(without_followup(&detail, &needle)),
        };
        db.execute(
            "UPDATE bot_todos SET detail = nullif(?3, '') WHERE id = ?1 AND bot = ?2",
            params![todo_id, bot_id, restored],
        )?;
    }
    Ok(0)
}

/// The detail without one follow-up; what stands before it and later follow-ups stay.
fn without_followup(detail: &str, needle: &str) -> String {
    const SEP: &str = " | ";
    let Some(start) = detail.find(needle) else {
        return detail.to_owned();
    };
    let before = detail[..start].trim_end_matches(SEP).trim_end();
    let after = detail[start + needle.len()..]
        .find(" | Follow-up [journal:")
        .map_or("", |at| &detail[start + needle.len() + at + SEP.len()..]);
    match (before.is_empty(), after.is_empty()) {
        (_, true) => before.to_owned(),
        (true, false) => after.to_owned(),
        (false, false) => format!("{before}{SEP}{after}"),
    }
}

// ---- 2. Inter-bot Asks & Handoffs Auto-Tracking & Evidence-Gated Closure ----

fn format_ask_title(message_id: i64, sender_name: &str, text: &str) -> String {
    let sender = collapse_single_line(sender_name, SENDER_MAX_CHARS);
    let prefix = if sender.is_empty() {
        format!("Ask #{message_id}")
    } else {
        format!("Ask #{message_id} ({sender})")
    };
    let summary_budget = ASK_TITLE_MAX_CHARS.saturating_sub(prefix.chars().count() + 2);
    let summary = if summary_budget >= 8 {
        extract_first_meaningful_line(text, summary_budget)
    } else {
        String::new()
    };
    if summary.is_empty() {
        prefix
    } else {
        collapse_single_line(&format!("{prefix}: {summary}"), ASK_TITLE_MAX_CHARS)
    }
}

fn format_ask_detail(message_id: i64, sender_name: &str, text: &str) -> String {
    let sender = collapse_single_line(sender_name, SENDER_MAX_CHARS);
    let lead = if sender.is_empty() {
        format!("Auto-tracked message:{message_id}")
    } else {
        format!("Auto-tracked message:{message_id} from {sender}")
    };
    let budget = DETAIL_MAX_CHARS.saturating_sub(lead.chars().count() + 3);
    let summary = if budget >= 16 {
        collapse_single_line(text, budget)
    } else {
        String::new()
    };
    if summary.is_empty() {
        collapse_single_line(&lead, DETAIL_MAX_CHARS)
    } else {
        format!("{lead} — {summary}")
    }
}

/// Ensures an inter-bot `ask` has exactly one `in_progress` todo (`external_ref='message:<id>'`).
/// Idempotent across retries and restarts.
pub(crate) fn ensure_ask_todo(
    db: &Connection,
    bot_id: &str,
    message_id: i64,
    sender_name: &str,
    text: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<i64>> {
    if message_id <= 0 {
        return Ok(None);
    }
    let ext_ref = format!("message:{message_id}");
    let title = format_ask_title(message_id, sender_name, text);
    let detail = format_ask_detail(message_id, sender_name, text);
    Ok(upsert_bot_tracked_todo(db, bot_id, &ext_ref, &title, &detail, now_ms)?.map(|(id, _)| id))
}

/// Ensures an inter-bot `handoff` has exactly one `in_progress` todo (`external_ref='handoff:<id>'`).
/// Reuses any existing row by `external_ref` OR legacy `handoff_id=<id>` marker without duplicating.
pub(crate) fn ensure_handoff_todo(
    db: &Connection,
    bot_id: &str,
    handoff_id: i64,
    sender_name: &str,
    text: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<i64>> {
    if handoff_id <= 0 {
        return Ok(None);
    }
    let ext_ref = format!("handoff:{handoff_id}");
    if let Some(existing_id) = db
        .query_row(
            "SELECT id FROM bot_todos WHERE bot = ?1 AND external_ref = ?2",
            params![bot_id, ext_ref],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        // Promote queued -> in_progress on delivery/accept if still open, without reopening closed ones.
        db.execute(
            "UPDATE bot_todos SET status = 'in_progress', updated_ms = max(updated_ms, ?3)
             WHERE id = ?1 AND bot = ?2 AND status = 'queued'",
            params![existing_id, bot_id, now_ms],
        )?;
        return Ok(Some(existing_id));
    }
    let Some(todo) = todos::on_handoff_accepted(db, bot_id, handoff_id, sender_name, text, now_ms)? else {
        return Ok(None);
    };
    let _ = db.execute(
        "UPDATE bot_todos SET external_ref = ?3
         WHERE id = ?1 AND bot = ?2 AND external_ref IS NULL",
        params![todo.id, bot_id, ext_ref],
    );
    Ok(Some(todo.id))
}

/// Ensures the tracking todo for an outbox row carrying an inter-bot `ask`, `handoff`, or
/// `given_back` hand-off resume. Returns the `#todo-<id>` to inject into the prompt.
pub(crate) fn ensure_outbox_message_todo(
    db: &Connection,
    outbox_id: i64,
    now_ms: i64,
) -> rusqlite::Result<Option<i64>> {
    let row: Option<(String, String, Option<i64>)> = db
        .query_row(
            "SELECT bot, cause, message FROM bot_outbox WHERE id = ?1",
            [outbox_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((bot_id, cause, msg_id)) = row else {
        return Ok(None);
    };
    if cause == "message"
        && let Some(msg_id) = msg_id
    {
        let msg: Option<(String, String, String, String)> = db
            .query_row(
                "SELECT kind, state, sender, text FROM bot_messages WHERE id = ?1 AND receiver = ?2",
                params![msg_id, bot_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        if let Some((kind, state, sender, text)) = msg {
            let sender_name = super::name_of(db, &sender);
            if kind == "ask" && state == "open" {
                return ensure_ask_todo(db, &bot_id, msg_id, &sender_name, &text, now_ms);
            }
            if kind == "handoff" && matches!(state.as_str(), "open" | "accepted") {
                return ensure_handoff_todo(db, &bot_id, msg_id, &sender_name, &text, now_ms);
            }
        }
    }
    // Resumed/given-back hand-off (stored in `bot_handoff_resume`).
    let resumed: Option<(i64, String, String)> = db
        .query_row(
            "SELECT m.id, m.sender, m.text
             FROM bot_handoff_resume r
             JOIN bot_messages m ON m.id = r.message
             WHERE r.outbox = ?1 AND m.receiver = ?2 AND m.kind = 'handoff'
               AND m.state IN ('open', 'accepted')",
            params![outbox_id, bot_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((handoff_id, sender, text)) = resumed {
        let sender_name = super::name_of(db, &sender);
        return ensure_handoff_todo(db, &bot_id, handoff_id, &sender_name, &text, now_ms);
    }
    Ok(None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExchangeCloseOutcome {
    ClosedAnswered { verified: bool },
    KeptOpenForIssue(&'static str),
    NoTodo,
}

fn has_negated_issue_phrase(lower: &str, keyword: &str) -> bool {
    let mut offset = 0;
    let mut saw_positive = false;
    while let Some(rel) = lower[offset..].find(keyword) {
        let idx = offset + rel;
        offset = idx + keyword.len();
        let before = lower[..idx].trim_end();
        let prev_word = before
            .rsplit(|c: char| !c.is_alphanumeric())
            .find(|w| !w.is_empty());
        let prev_two: Vec<&str> = before
            .rsplit(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .take(3)
            .collect();
        let negated = matches!(prev_word, Some("0" | "no" | "zero" | "none" | "without" | "brak" | "bez"))
            || prev_two.iter().any(|w| matches!(*w, "fixed" | "resolved" | "cleared" | "naprawiono" | "rozwiązano" | "rozwiazano"));
        if !negated {
            saw_positive = true;
            break;
        }
    }
    saw_positive
}

/// Returns `Some(reason)` when an exchange reply reports an unresolved blocker, failure, or
/// open review findings — in which case the tracking todo MUST stay open with the owning bot.
pub(crate) fn answer_reports_open_issue(reply_text: &str) -> Option<&'static str> {
    let lower = reply_text.to_ascii_lowercase();
    if let Some(outcome) = rules::WorkOutcome::classify(reply_text, false, false) {
        match outcome {
            rules::WorkOutcome::BlockedAccess => return Some("blocker (access)"),
            rules::WorkOutcome::BlockedPolicy => return Some("blocker (policy)"),
            rules::WorkOutcome::EscalatedHuman => return Some("blocker (escalation)"),
            rules::WorkOutcome::CompletedVerified | rules::WorkOutcome::RescuedCompleted => {}
        }
    }
    // Review verdicts on the leading non-empty line or explicit `Verdict:` line.
    if let Some(verdict) = todos::parse_review_verdict(reply_text) {
        match verdict {
            todos::ReviewVerdict::Fail => return Some("open review findings (FAIL)"),
            todos::ReviewVerdict::Concerns => return Some("open review findings (CONCERNS)"),
            todos::ReviewVerdict::Pass => {}
        }
    }
    for line in reply_text.lines() {
        let trimmed = line.trim();
        let l = trimmed.to_ascii_lowercase();
        if let Some(rest) = l.strip_prefix("verdict:") {
            let word = rest.trim().split_whitespace().next().unwrap_or("");
            if word.starts_with("fail") || word.starts_with("concerns") {
                return Some("open review findings");
            }
        }
    }
    // Open review findings phrases.
    for phrase in [
        "open review findings",
        "review findings remain",
        "blocking findings",
        "changes requested",
        "needs fixes",
        "must fix before",
        "unresolved findings",
        "unresolved review",
        "uwagi z review",
        "do poprawy przed",
    ] {
        if has_negated_issue_phrase(&lower, phrase) {
            return Some("open review findings");
        }
    }
    // Blocker phrases.
    for phrase in [
        "blocked:",
        "blocked by",
        "blocker:",
        "still blocked",
        "cannot proceed",
        "can't proceed",
        "unable to complete",
        "permission denied",
        "access denied",
        "waiting for approval",
        "zablokowane",
        "blokada:",
        "brak dostępu",
        "brak dostepu",
    ] {
        if has_negated_issue_phrase(&lower, phrase) {
            return Some("blocker");
        }
    }
    // Failure phrases (with negation checks so "0 failed", "fixed the build failure" do NOT trip).
    for phrase in [
        "build failed",
        "tests failed",
        "test failed",
        "verification failed",
        "not verified",
        "did not pass",
        "could not complete",
        "couldn't complete",
        "still failing",
        "still broken",
        "failed to",
        "nie udało się",
        "nie udalo sie",
        "testy nie przeszły",
        "testy nie przeszly",
    ] {
        if has_negated_issue_phrase(&lower, phrase) {
            return Some("failure");
        }
    }
    None
}

fn close_or_keep_todo(
    db: &Connection,
    bot_id: &str,
    todo_id: i64,
    keep_open: Option<&'static str>,
    verified: bool,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let Some(todo) = todos::one(db, bot_id, todo_id)? else {
        return Ok(false);
    };
    if !matches!(todo.status.as_str(), "queued" | "in_progress" | "in_review" | "failed") {
        return Ok(false);
    }
    let note = match keep_open {
        Some(issue) => {
            let base = format!("Kept open: answer reported {issue}");
            // Preserve legacy handoff_id=<id> marker in detail so subsequent answers still match.
            if let Some(existing) = todo.detail.as_deref()
                && let Some(pos) = existing.find("handoff_id=")
            {
                let rest = &existing[pos..];
                let token_len = rest
                    .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')'))
                    .unwrap_or(rest.len());
                let marker = &rest[..token_len];
                format!("{marker} — {base}")
            } else {
                base
            }
        }
        None if verified => "Closed because answered (verified)".to_owned(),
        None => "Closed because answered".to_owned(),
    };
    let next_status = if keep_open.is_some() { "in_progress" } else { "done" };
    Ok(todos::patch(
        db,
        bot_id,
        todo.id,
        todos::TodoPatch {
            status: Some(next_status.to_owned()),
            detail: Some(note),
            force: true,
            ..todos::TodoPatch::default()
        },
        now_ms,
    )?
    .ok()
    .flatten()
    .is_some())
}

/// Handles closing (or keeping open) the tracking todo when an ask or hand-off is answered.
/// - Never fabricates `completed_verified` or verified status anywhere.
/// - Records clean closure as `"Closed because answered"` (or `"(verified)"` only with evidence).
/// - When `reply_text` reports a blocker, failure, or open review findings, keeps the todo open
///   with the owning bot (`bot_work.owner` for hand-offs; receiver for asks).
pub(crate) fn on_exchange_answered(
    db: &Connection,
    responder_bot_id: &str,
    work_id: i64,
    message_id: i64,
    kind: &str,
    reply_text: &str,
    now_ms: i64,
) -> rusqlite::Result<ExchangeCloseOutcome> {
    if message_id <= 0 {
        return Ok(ExchangeCloseOutcome::NoTodo);
    }
    let issue = answer_reports_open_issue(reply_text);
    let verified = issue.is_none()
        && matches!(
            rules::WorkOutcome::classify(reply_text, false, false),
            Some(rules::WorkOutcome::CompletedVerified | rules::WorkOutcome::RescuedCompleted)
        );
    let ext_ref = if kind == "handoff" {
        format!("handoff:{message_id}")
    } else {
        format!("message:{message_id}")
    };

    // Collect responder's linked todo IDs (by external_ref, and for handoffs also legacy markers).
    let mut responder_ids: Vec<i64> = Vec::new();
    if let Some(id) = db
        .query_row(
            "SELECT id FROM bot_todos WHERE bot = ?1 AND external_ref = ?2",
            params![responder_bot_id, ext_ref],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        responder_ids.push(id);
    }
    if kind == "handoff" {
        let marker = format!("handoff_id={message_id}");
        let prefix = format!("Handoff #{message_id}");
        let mut stmt = db.prepare_cached(
            "SELECT id FROM bot_todos
             WHERE bot = ?1 AND source IN ('user', 'bot')
               AND status IN ('queued', 'in_progress', 'in_review', 'failed')
               AND (instr(coalesce(detail, ''), ?2) > 0 OR title LIKE ?3 || '%' ESCAPE '\\')",
        )?;
        let rows = stmt.query_map(params![responder_bot_id, marker, prefix], |r| r.get::<_, i64>(0))?;
        for row in rows {
            let id = row?;
            if !responder_ids.contains(&id) {
                responder_ids.push(id);
            }
        }
    }

    if let Some(issue_reason) = issue {
        let owning_bot: String = if kind == "handoff" {
            db.query_row("SELECT owner FROM bot_work WHERE id = ?1", [work_id], |r| r.get(0))
                .optional()?
                .unwrap_or_else(|| responder_bot_id.to_owned())
        } else {
            responder_bot_id.to_owned()
        };

        if owning_bot == responder_bot_id {
            let mut kept = false;
            for id in responder_ids {
                kept |= close_or_keep_todo(db, responder_bot_id, id, Some(issue_reason), false, now_ms)?;
            }
            if !kept {
                // Ensure the owning bot still has an open todo even if none existed before.
                let title = if kind == "handoff" {
                    format!("Handoff #{message_id} (open issue)")
                } else {
                    format!("Ask #{message_id} (open issue)")
                };
                let detail = format!("Kept open: answer reported {issue_reason}");
                let _ = upsert_bot_tracked_todo(db, &owning_bot, &ext_ref, &title, &detail, now_ms)?;
            }
        } else {
            // Ownership returned to parent hand-off owner: ensure the owning bot holds an open todo
            // for the reported issue, and close responder's sub-handoff as answered-returned.
            for id in responder_ids {
                let _ = todos::patch(
                    db,
                    responder_bot_id,
                    id,
                    todos::TodoPatch {
                        status: Some("done".to_owned()),
                        detail: Some(format!("Closed because answered (returned {issue_reason} to owning bot)")),
                        force: true,
                        ..todos::TodoPatch::default()
                    },
                    now_ms,
                )?;
            }
            let owner_ref = format!("handoff_issue:{message_id}");
            let existing_parent: Option<i64> = db
                .query_row(
                    "SELECT t.id FROM bot_todos t
                     JOIN bot_messages m ON m.work = ?2 AND m.kind = 'handoff' AND m.receiver = ?1 AND m.state = 'accepted'
                     WHERE t.bot = ?1 AND t.status IN ('queued', 'in_progress', 'in_review')
                       AND (t.external_ref = 'handoff:' || m.id OR instr(coalesce(t.detail, ''), 'handoff_id=' || m.id) > 0)
                     ORDER BY m.id DESC LIMIT 1",
                    params![owning_bot, work_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(parent_todo_id) = existing_parent {
                let _ = close_or_keep_todo(db, &owning_bot, parent_todo_id, Some(issue_reason), false, now_ms)?;
            } else {
                let title = format!("Handoff #{message_id}: unresolved {issue_reason}");
                let detail = format!("Kept open with owning bot: answer reported {issue_reason}");
                let _ = upsert_bot_tracked_todo(db, &owning_bot, &owner_ref, &title, &detail, now_ms)?;
            }
        }
        return Ok(ExchangeCloseOutcome::KeptOpenForIssue(issue_reason));
    }

    let mut closed = 0usize;
    for id in responder_ids {
        if close_or_keep_todo(db, responder_bot_id, id, None, verified, now_ms)? {
            closed += 1;
        }
    }
    if closed > 0 {
        Ok(ExchangeCloseOutcome::ClosedAnswered { verified })
    } else {
        Ok(ExchangeCloseOutcome::NoTodo)
    }
}

/// Dismisses an open ask or hand-off tracking todo when declined or failed before delivery.
pub(crate) fn on_exchange_dismissed(
    db: &Connection,
    bot_id: &str,
    message_id: i64,
    kind: &str,
    reason: &str,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    if message_id <= 0 {
        return Ok(0);
    }
    let mut closed = 0usize;
    if kind == "handoff" {
        closed += todos::on_handoff_declined(db, bot_id, message_id, now_ms)?;
    }
    let ext_ref = if kind == "handoff" {
        format!("handoff:{message_id}")
    } else {
        format!("message:{message_id}")
    };
    if let Some(id) = db
        .query_row(
            "SELECT id FROM bot_todos WHERE bot = ?1 AND external_ref = ?2
               AND status IN ('queued', 'in_progress', 'in_review', 'failed')",
            params![bot_id, ext_ref],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        if todos::patch(
            db,
            bot_id,
            id,
            todos::TodoPatch {
                status: Some("dismissed".to_owned()),
                detail: Some(collapse_single_line(reason, DETAIL_MAX_CHARS)),
                force: true,
                ..todos::TodoPatch::default()
            },
            now_ms,
        )?
        .ok()
        .flatten()
        .is_some()
        {
            closed += 1;
        }
    }
    Ok(closed)
}

// ---- 3. Deterministic DB-Backed Open Todos on Rotation / Boot / Fallback ----

pub(crate) fn format_age(now_ms: i64, created_ms: i64) -> String {
    let delta_secs = now_ms.saturating_sub(created_ms).max(0) / 1_000;
    if delta_secs < 60 {
        "<1m".to_owned()
    } else if delta_secs < 3_600 {
        format!("{}m", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h", delta_secs / 3_600)
    } else {
        format!("{}d", delta_secs / 86_400)
    }
}

/// Formats open local (`source IN ('bot', 'user')`) todos directly from the database with
/// `#todo-<id> [status] <age> <title>`, strictly capped at `max_bytes.min(BOOT_TODOS_MAX_BYTES)`.
pub(crate) fn format_open_todos_for_boot(
    db: &Connection,
    bot_id: &str,
    now_ms: i64,
    max_bytes: usize,
) -> rusqlite::Result<String> {
    format_open_todos_for_boot_excluding(db, bot_id, now_ms, max_bytes, &[])
}

/// Same as [`format_open_todos_for_boot`], omitting todos in `exclude_ids` (e.g. a todo just
/// created for the message being delivered in this prompt, which already carries `#todo-<id>`).
pub(crate) fn format_open_todos_for_boot_excluding(
    db: &Connection,
    bot_id: &str,
    now_ms: i64,
    max_bytes: usize,
    exclude_ids: &[i64],
) -> rusqlite::Result<String> {
    let limit = max_bytes.min(BOOT_TODOS_MAX_BYTES);
    let header = format!("{BOOT_TODOS_LEAD} (continue these; call `todo_list` for full details):");
    if limit < header.len() + 16 {
        return Ok(String::new());
    }
    let mut items = todos::open_local(db, bot_id, 200)?;
    if !exclude_ids.is_empty() {
        items.retain(|t| !exclude_ids.contains(&t.id));
    }
    if items.is_empty() {
        return Ok(String::new());
    }
    let (waiting, mut items): (Vec<_>, Vec<_>) = items.into_iter().partition(|t| t.waiting.is_some());
    let header = if items.is_empty() { format!("{BOOT_TODOS_LEAD} No open work.") } else { header };
    let requests = todos::person_requests(db, bot_id, now_ms)?;
    // The person's own requests first. Then in_progress and in_review, failed, unblocked queued, blocked queued.
    items.sort_by_key(|t| {
        let rank = match t.status.as_str() {
            "in_progress" => 0,
            "in_review" => 1,
            "failed" => 2,
            "queued" if !t.is_blocked() => 3,
            _ => 4,
        };
        (!requests.contains_key(&t.id), rank, std::cmp::Reverse(t.updated_ms), t.id)
    });

    let footer = |omitted: usize| format!("\n- (+{omitted} more; call todo_list)");
    let mut lines: Vec<String> = Vec::new();
    let mut used = header.len();

    for todo in items.iter().take(BOOT_TODOS_MAX_ITEMS) {
        let age = format_age(now_ms, todo.created_ms);
        let single = todo.title.split_whitespace().collect::<Vec<_>>().join(" ");
        let masked_title = crate::secret_mask::mask(&single);
        let title = super::rotation::clip_bytes(&masked_title, BOOT_TITLE_MAX_BYTES);
        let line = crate::secret_mask::mask(&format!(
            "\n- #todo-{} [{}] {} {}",
            todo.id, todo.status, age, title
        ));
        let remaining = items.len().saturating_sub(lines.len() + 1);
        let reserve = if remaining > 0 { footer(remaining).len() } else { 0 };
        if used + line.len() + reserve > limit {
            break;
        }
        used += line.len();
        lines.push(line);
    }

    loop {
        let mut out = String::with_capacity(limit);
        out.push_str(&header);
        for line in &lines {
            out.push_str(line);
        }
        let omitted = items.len().saturating_sub(lines.len());
        if omitted > 0 {
            let more = footer(omitted);
            if out.len() + more.len() <= limit {
                out.push_str(&more);
            }
        }
        if !waiting.is_empty() {
            let mut group = format!("\nWaiting ({}), not open work:", waiting.len());
            for todo in waiting.iter().take(BOOT_WAITING_MAX_ITEMS) {
                let title = super::rotation::clip_bytes(&todo.title, BOOT_TITLE_MAX_BYTES);
                let line = todo_waits::line(todo, &title);
                group.push_str(&format!("\n- {}", super::rotation::clip_bytes(&line, 200)));
            }
            // Open work comes first: the group is left out when there is no room for it.
            if crate::secret_mask::mask(&format!("{out}{group}")).len() <= limit {
                out.push_str(&group);
            }
        }
        let masked = crate::secret_mask::mask(&out);
        if masked.len() <= limit || lines.is_empty() {
            return Ok(if lines.is_empty() {
                super::rotation::clip_bytes(&masked, limit)
            } else {
                masked
            });
        }
        lines.pop();
    }
}

/// Removes any `[Open Todos from DB]` paragraph from `text` so a prompt that already carries
/// DB-backed boot todos (e.g. from quota fallback carry-over) never includes them twice.
pub(crate) fn strip_boot_todos_section(text: &str) -> String {
    if !text.contains(BOOT_TODOS_LEAD) {
        return text.to_owned();
    }
    text.split("\n\n")
        .filter(|part| !part.trim_start().starts_with(BOOT_TODOS_LEAD))
        .collect::<Vec<_>>()
        .join("\n\n")
}

// ---- 4. Steer-into-Closing-Turn Recovery (Reusing #todo-5409 + person_pending) ----

/// Re-queues any accepted mid-turn steer (`task_status.state = 'steer_accepted'`) on `launch_key`
/// whose turn ended without covering it (not cleared by `history::clear_steer_task_status_up_to_on`).
/// Those typed into an earlier session of this bot, which ended before it answered them, are moved to
/// this one: nothing else looks at a session that is gone.
/// Cross-joined from `task_status` (tiny) into `journal` by primary key so SQLite never inverts the
/// join order to scan `journal` via `by_kind` on every 2-second desk tick.
/// The last column is when the newest reply that ended before the steer was saved, if any.
const UNCOVERED_STEERS_SQL: &str = "SELECT j.id, j.text, j.at_ms,
                (
                    SELECT max(r.at_ms) FROM journal r
                    JOIN journal_reply_boundaries b ON b.reply_id = r.id
                    WHERE r.reply_for = ?4 AND r.kind = 'reply' AND r.state = 'received'
                      AND r.id > j.id AND b.after_id < j.id
                      AND coalesce(r.detail, '') NOT IN (
                          'fast_desk', 'quota_choice',
                          'whatsapp_draft', 'telegram_draft', 'line_draft', 'wechat_draft', 'messenger_draft', 'github_draft',
                          'Email draft', 'Memory suggestion', 'Routine proposal', 'Skill proposal', 'Claude Code error'
                      )
                ) AS pre_steer_reply_at
         FROM task_status ts
         CROSS JOIN journal j ON j.id = ts.task
         WHERE ts.state = 'steer_accepted'
           AND ts.bot = ?5
           AND j.kind = 'task'
           AND j.detail = 'steer'
           AND j.state IN ('sent', 'start_not_observed')
           AND j.core_id = ?1 AND j.address = ?2 AND j.created_ms = ?3
           AND trim(coalesce(j.text, '')) != ''
           AND NOT EXISTS (SELECT 1 FROM person_pending p WHERE p.task = j.id)
           AND NOT EXISTS (SELECT 1 FROM bot_state s WHERE s.key = 'steer_redelivered:' || j.id)
           AND NOT EXISTS (SELECT 1 FROM journal_reply_links rl WHERE rl.task_id = j.id)
           AND NOT EXISTS (SELECT 1 FROM task_reply_receipts tr WHERE tr.task = j.id)
           AND NOT EXISTS (
               SELECT 1 FROM journal r
               WHERE r.answers_task = j.id AND r.kind = 'reply' AND r.state = 'received'
           )
           AND NOT EXISTS (
               SELECT 1 FROM journal r
               WHERE r.reply_for = ?4 AND r.kind = 'reply' AND r.state = 'received'
                 AND r.id > j.id
                 AND (r.answers_task IS NULL OR r.answers_task >= j.id)
                 AND coalesce(r.detail, '') NOT IN (
                     'fast_desk', 'quota_choice',
                     'whatsapp_draft', 'telegram_draft', 'line_draft', 'wechat_draft', 'messenger_draft', 'github_draft',
                     'Email draft', 'Memory suggestion', 'Routine proposal', 'Skill proposal', 'Claude Code error'
                 )
                 AND NOT EXISTS (
                     SELECT 1 FROM journal_reply_boundaries b
                     WHERE b.reply_id = r.id AND b.after_id < j.id
                 )
           )
         ORDER BY j.id ASC";

/// A reply its own session saved after the steer covers it here too: a fast reply can be saved before the steer is
/// marked accepted, so it did not retire the mark, and an answered message must not start the next session.
const ENDED_SESSION_STEERS_SQL: &str = "SELECT j.id, j.text, j.at_ms, 0
             FROM task_status ts
             CROSS JOIN journal j ON j.id = ts.task
             CROSS JOIN bots b ON b.id = ts.bot AND b.agent_name = j.agent
             WHERE ts.state = 'steer_accepted' AND ts.bot = ?1
               AND j.kind = 'task' AND j.detail = 'steer' AND j.state IN ('sent', 'start_not_observed')
               AND j.at_ms > ?5 AND trim(coalesce(j.text, '')) != ''
               AND NOT (j.core_id = ?2 AND j.address = ?3 AND j.created_ms = ?4)
               AND NOT EXISTS (SELECT 1 FROM person_pending p WHERE p.task = j.id)
               AND NOT EXISTS (SELECT 1 FROM bot_state s WHERE s.key = 'steer_redelivered:' || j.id)
               AND NOT EXISTS (SELECT 1 FROM journal_reply_links rl WHERE rl.task_id = j.id)
               AND NOT EXISTS (SELECT 1 FROM task_reply_receipts tr WHERE tr.task = j.id)
               AND NOT EXISTS (
                   SELECT 1 FROM journal r
                   WHERE r.answers_task = j.id AND r.kind = 'reply' AND r.state = 'received'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM journal r
                   WHERE r.core_id = j.core_id AND r.address = j.address AND r.created_ms = j.created_ms
                     AND r.id > j.id AND +r.kind = 'reply' AND r.state = 'received'
                     AND (r.answers_task IS NULL OR r.answers_task >= j.id)
                     AND trim(coalesce(r.text, '')) != ''
                     AND coalesce(r.detail, '') NOT IN (
                         'fast_desk', 'quota_choice',
                         'whatsapp_draft', 'telegram_draft', 'line_draft', 'wechat_draft', 'messenger_draft', 'github_draft',
                         'Email draft', 'Memory suggestion', 'Routine proposal', 'Skill proposal', 'Claude Code error'
                     )
                     AND coalesce(r.detail, '') NOT IN (?6, ?7)
                     AND NOT EXISTS (
                         SELECT 1 FROM journal_reply_boundaries b
                         WHERE b.reply_id = r.id AND b.after_id < j.id
                     )
               )
               AND NOT EXISTS (
                   SELECT 1 FROM bot_todos t
                   WHERE t.bot = ts.bot AND t.external_ref = 'journal:' || j.id
                     AND t.status IN ('done', 'dismissed')
               )
             ORDER BY j.id ASC";

/// How the value of `steer_redelivered:<task_id>` starts when the steer was moved to the next session. A reply of
/// that session says nothing about the copy the ended session had.
const MOVED_STEER: &str = "moved:";

/// Whether `task` is a steer that was queued again and has been answered since from its first copy, which was typed
/// into the running turn: by an exact link or receipt, or by a real reply of the same session after it.
pub(crate) fn requeued_steer_answered(db: &Connection, task: i64) -> rusqlite::Result<bool> {
    let Some(value) = db
        .prepare_cached("SELECT value FROM bot_state WHERE key = 'steer_redelivered:' || ?1")?
        .query_row([task], |r| r.get::<_, String>(0))
        .optional()?
    else {
        return Ok(false);
    };
    db.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id = ?1)
             OR EXISTS (SELECT 1 FROM task_reply_receipts WHERE task = ?1)
             OR (?2 AND EXISTS (
                 SELECT 1 FROM journal j CROSS JOIN journal r
                 WHERE j.id = ?1 AND r.core_id = j.core_id AND r.address = j.address
                   AND r.created_ms = j.created_ms AND r.id > j.id
                   AND +r.kind = 'reply' AND r.state = 'received'
                   AND (r.answers_task IS NULL OR r.answers_task >= j.id)
                   AND trim(coalesce(r.text, '')) != ''
                   AND coalesce(r.detail, '') NOT IN (
                       'fast_desk', 'quota_choice',
                       'whatsapp_draft', 'telegram_draft', 'line_draft', 'wechat_draft', 'messenger_draft', 'github_draft',
                       'Email draft', 'Memory suggestion', 'Routine proposal', 'Skill proposal', 'Claude Code error'
                   )
                   AND coalesce(r.detail, '') NOT IN (?3, ?4)
                   AND NOT EXISTS (
                       SELECT 1 FROM journal_reply_boundaries b
                       WHERE b.reply_id = r.id AND b.after_id < j.id
                   )
             ))",
    )?
    .query_row(
        params![
            task,
            !value.starts_with(MOVED_STEER),
            crate::helpers::STOPPED_SOURCE,
            crate::helpers::CLOSED_SOURCE
        ],
        |r| r.get(0),
    )
}

/// Candidate steers that were accepted (or start_not_observed) on this session and were NOT
/// retired by `clear_steer_task_status_up_to_on` when a covering reply arrived.
/// Reuses `person_pending` for delivery; idempotent via `bot_state('steer_redelivered:<task_id>')`.
pub(crate) fn requeue_uncovered_steers_on_ready(
    ctx: &Ctx<'_>,
    bot_id: &str,
    launch_key: Option<&str>,
) -> rusqlite::Result<usize> {
    let Some(key) = launch_key else {
        return Ok(0);
    };
    let launch_info: Option<(String, String, i64)> = ctx
        .db
        .query_row(
            "SELECT core_id, address, created_ms FROM journal
             WHERE launch_key = ?1 AND address IS NOT NULL AND created_ms IS NOT NULL",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((core_id, address, created_ms)) = launch_info else {
        return Ok(0);
    };

    let mut stmt = ctx.db.prepare_cached(UNCOVERED_STEERS_SQL)?;
    let candidates: Vec<(i64, String, i64, Option<i64>)> = stmt
        .query_map(params![core_id, address, created_ms, key, bot_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    let lost = steers_of_ended_sessions(ctx, bot_id, key, (core_id.as_str(), address.as_str(), created_ms))?;
    for (task_id, ..) in &lost {
        // The answer is matched by session, so the message now belongs to the one that gets it.
        ctx.db.execute(
            "UPDATE journal SET core_id = ?2, address = ?3, created_ms = ?4 WHERE id = ?1",
            params![task_id, core_id, address, created_ms],
        )?;
    }
    let moved = lost.len();
    let candidates: Vec<_> = lost.into_iter().chain(candidates).collect();

    let mut requeued = 0usize;
    for (index, (task_id, text, at_ms, pre_steer_reply_at)) in candidates.into_iter().enumerate() {
        // Wait a short settle window while idle, so we never double-deliver a steer that was just accepted
        // milliseconds ago. After a reply that ended before the steer, the window starts at that reply: the
        // agent may take the message it holds as its next turn right then.
        let quiet_since = pre_steer_reply_at.map_or(at_ms, |at| at.max(at_ms));
        let settling = index >= moved
            && ctx.now.saturating_sub(quiet_since) < STEER_SETTLE_GRACE_MS
            && (pre_steer_reply_at.is_none() || quiet_since <= ctx.now);
        if settling {
            continue;
        }
        let mark = if index < moved { format!("{MOVED_STEER}{}", ctx.now) } else { ctx.now.to_string() };
        ctx.db.execute(
            "INSERT OR IGNORE INTO bot_state(key, value) VALUES('steer_redelivered:' || ?1, ?2)",
            params![task_id, mark],
        )?;
        if ctx.db.changes() == 0 {
            continue;
        }
        ctx.db.execute(
            "INSERT INTO person_pending
                (bot, core_id, address, created_ms, task, prompt, state, created_at_ms, preempt_after_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, 0)",
            params![bot_id, core_id, address, created_ms, task_id, text, ctx.now],
        )?;
        ctx.db.execute(
            "UPDATE task_status SET state = 'queued'
             WHERE task = ?1 AND state = 'steer_accepted'",
            [task_id],
        )?;
        let _ = super::missions::reset_backoff(ctx.db, bot_id, ctx.now);
        requeued += 1;
    }
    Ok(requeued)
}

/// Accepted steers of the last day whose session is not the bot's current one, without an answer that
/// covers them and with no closed Todo: `(task, text, at_ms, Some(0))`, oldest first. Nothing is left to wait for.
fn steers_of_ended_sessions(
    ctx: &Ctx<'_>,
    bot_id: &str,
    launch_key: &str,
    (core_id, address, created_ms): (&str, &str, i64),
) -> rusqlite::Result<Vec<(i64, String, i64, Option<i64>)>> {
    // Only the bot's newest session may take over, never an older one that is still shown.
    let newest: bool = ctx.db.query_row(
        "SELECT NOT EXISTS (
             SELECT 1 FROM journal mine JOIN journal later
               ON later.agent = mine.agent AND later.id > mine.id
             WHERE mine.launch_key = ?1 AND later.launch_key IS NOT NULL AND later.state != 'not_sent')",
        [launch_key],
        |r| r.get(0),
    )?;
    if !newest {
        return Ok(Vec::new());
    }
    ctx.db
        .prepare_cached(ENDED_SESSION_STEERS_SQL)?
        .query_map(
            params![
                bot_id,
                core_id,
                address,
                created_ms,
                ctx.now.saturating_sub(LOST_STEER_MAX_AGE_MS),
                crate::helpers::STOPPED_SOURCE,
                crate::helpers::CLOSED_SOURCE
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?
        .collect()
}

// ---- 5. Failed Helper Follow-Up Retry Once (30m) + Mark Todo Ready ----

/// If `outbox_id` is a failed non-cancelled `helper_followups` delivery that has not yet been
/// retried once and is proven not to have reached the bot, requeues it with a 30-minute deadline
/// and marks its linked todo ready (`queued`) for the next wake. Idempotent and capped at one retry.
pub(crate) fn recover_failed_helper_followup(
    ctx: &Ctx<'_>,
    outbox_id: i64,
) -> rusqlite::Result<bool> {
    let linked: Vec<(i64, String)> = ctx
        .db
        .prepare_cached(
            "SELECT f.launch, f.bot
             FROM helper_followups f
             JOIN bot_outbox o ON o.id = f.outbox
             JOIN bots b ON b.id = f.bot AND b.removed_ms IS NULL
             WHERE f.outbox = ?1
               AND f.cancelled = 0
               AND NOT EXISTS (
                   SELECT 1 FROM helper_followups f2
                   WHERE f2.outbox = o.id AND f2.cancelled != 0
               )
               AND o.state = 'failed'
               AND o.typed_ms IS NULL
               AND o.outcome IS NULL
               AND (o.delivery_receipt IS NULL OR o.delivery_receipt IN ('unsent', 'expired'))
               AND NOT EXISTS (SELECT 1 FROM bot_outbox_rides r WHERE r.outbox = o.id)
               AND NOT EXISTS (SELECT 1 FROM job_deliveries d WHERE d.outbox = o.id)
               AND (
                   o.task IS NULL
                   OR (
                       EXISTS (SELECT 1 FROM journal j WHERE j.id = o.task AND j.state = 'not_sent')
                       AND NOT EXISTS (SELECT 1 FROM task_reply_receipts tr WHERE tr.task = o.task)
                       AND NOT EXISTS (SELECT 1 FROM journal_reply_links rl WHERE rl.task_id = o.task)
                       AND NOT EXISTS (SELECT 1 FROM journal r WHERE r.answers_task = o.task)
                   )
               )
             ORDER BY f.task ASC",
        )?
        .query_map([outbox_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if linked.is_empty() {
        return Ok(false);
    }

    let retry_key = format!("helper_followup_retried:{outbox_id}");
    ctx.db.execute(
        "INSERT OR IGNORE INTO bot_state(key, value) VALUES (?1, ?2)",
        params![retry_key, ctx.now.to_string()],
    )?;
    if ctx.db.changes() == 0 {
        return Ok(false);
    }

    let deadline = ctx.now.saturating_add(HELPER_FOLLOWUP_RETRY_DEADLINE_MS);
    let requeued = ctx.db.execute(
        "UPDATE bot_outbox
         SET state = 'pending',
             task = NULL,
             typed_ms = NULL,
             detail = 'Auto-retried once after failed helper follow-up delivery.',
             retry_after_ms = 0,
             coalesce_hold_until_ms = 0,
             delivery_receipt = 'unsent',
             give_up_ms = ?2
         WHERE id = ?1
           AND state = 'failed'
           AND typed_ms IS NULL
           AND outcome IS NULL
           AND (delivery_receipt IS NULL OR delivery_receipt IN ('unsent', 'expired'))",
        params![outbox_id, deadline],
    )?;
    if requeued == 0 {
        return Ok(false);
    }
    ctx.db.execute("DELETE FROM bot_outbox_busy WHERE outbox = ?1", [outbox_id])?;
    ctx.db.execute(
        "DELETE FROM bot_state WHERE key = 'held_outcome:' || ?1",
        [outbox_id],
    )?;

    let mut woken_bots: HashSet<String> = HashSet::new();
    for (launch, bot_id) in linked {
        ctx.db.execute(
            "UPDATE bot_todos
             SET status = 'queued',
                 detail = 'Ready: helper follow-up retried (30m deadline)',
                 updated_ms = ?3,
                 completed_ms = NULL
             WHERE helper_launch = ?1 AND bot = ?2 AND status != 'dismissed'",
            params![launch, bot_id, ctx.now],
        )?;
        if woken_bots.insert(bot_id.clone()) {
            ctx.db.execute(
                "INSERT INTO bot_todo_wakes(bot, user_wake_ms) VALUES (?1, ?2)
                 ON CONFLICT(bot) DO UPDATE SET user_wake_ms = max(user_wake_ms, excluded.user_wake_ms)",
                params![bot_id, ctx.now],
            )?;
            let _ = super::missions::reset_backoff(ctx.db, &bot_id, ctx.now);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{Settings, testing};

    #[test]
    fn bilingual_pl_en_person_message_classifier_benchmark() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let db = history.db().unwrap();

        // 56 realistic PL + EN cases covering: real tasks (short & long), acks/thanks,
        // plain yes/no to open questions, automatic messages.
        // Expected: true => Create, false => Skip.
        let cases: &[(&str, bool)] = &[
            // --- Real English tasks (short & long) ---
            ("Fix CI", true),
            ("Yes, and also rotate the key", true),
            ("Go fix the staging build", true),
            ("Deploy backend to staging", true),
            ("Check server logs for 502 errors", true),
            ("Please refactor the auth token refresh logic and add unit tests.", true),
            ("Add rate limiting to /api/webhook endpoint", true),
            ("Compare staging and prod database schemas for drift", true),
            ("Investigate why nightly backup missed table sessions", true),
            ("Update README with new CLI flags", true),
            ("Can you check if PR #412 passed checks?", true),
            ("Run cargo test on HerdrWorkspace and report failures", true),
            ("Merge feature branch after preflight passes", true),
            ("Summarize last week's incident timeline", true),
            ("Open a ticket for the flaky Safari layout bug", true),
            ("Revert commit 9a8b7c6 on staging", true),
            // --- Real Polish tasks (short & long) ---
            ("Napraw build", true),
            ("Tak, i jeszcze sprawdź logi na stagingu", true),
            ("Sprawdź logi na serwerze produkcyjnym", true),
            ("Dodaj testy jednostkowe dla modułu płatności i puść CI", true),
            ("Zaktualizuj zależności w package.json i sprawdź czy wszystko przechodzi", true),
            ("Porównaj konfigurację nginx między stagingiem a produkcją", true),
            ("Zrób podsumowanie otwartych błędów z tego tygodnia", true),
            ("Sprawdź dlaczego cron nie wykonał się o 3 w nocy", true),
            ("Wyślij raport z wdrożenia do zespołu", true),
            ("Zmień limit timeoutu w kliencie HTTP na 30 sekund", true),
            ("Zbadaj wyciek pamięci w workerze kolejki", true),
            ("Usuń nieużywane flagi z konfiguracji", true),
            ("Przejrzyj PR #518 pod kątem bezpieczeństwa", true),
            ("Ogarnij problem z logowaniem na Safari", true),
            ("Policz ile zapytań dziennie trafia do endpointu /health", true),
            // --- Acknowledgements & thanks (EN + PL) ---
            ("ok", false),
            ("OK!", false),
            ("thanks", false),
            ("Thank you!", false),
            ("Got it, thanks!", false),
            ("Sounds good", false),
            ("LGTM", false),
            ("Awesome, appreciate it!", false),
            ("Great, will do!", false),
            ("Great job!", false),
            ("dzięki", false),
            ("Dziękuję bardzo!", false),
            ("super, dzięki", false),
            ("Super, dzięki wielkie", false),
            ("Okej, rozumiem", false),
            ("Jasne, spoko", false),
            ("Świetna robota!", false),
            ("W porządku", false),
            // --- Plain yes/no to open questions (EN + PL) ---
            ("yes", false),
            ("no", false),
            ("Yep, go ahead", false),
            ("ok go", false),
            ("ok, go ahead", false),
            ("Approved", false),
            ("Option 1", false),
            ("tak", false),
            ("nie", false),
            ("Tak, dawaj", false),
            ("jasne, działaj", false),
            ("jasne działaj", false),
            ("Dobra, dawaj!", false),
            ("Nie, dzięki", false),
            ("Zatwierdzam", false),
            // --- Automatic / system messages ---
            ("[From SwarmHub] Your helper finished its assignment.", false),
            ("[Planned check-in #12, from SwarmHub] Hourly sweep.", false),
        ];

        let mut wrong = Vec::new();
        for (idx, (msg, expect_create)) in cases.iter().enumerate() {
            let decision = classify_person_message(&db, &bot.id, msg).unwrap();
            let got_create = decision == PersonMessageDecision::Create;
            if got_create != *expect_create {
                wrong.push((idx, *msg, *expect_create, decision));
            }
        }
        eprintln!(
            "CLASSIFIER_BENCHMARK_RESULT: {}/{} wrong ({:.2}%)",
            wrong.len(),
            cases.len(),
            (wrong.len() as f64) * 100.0 / (cases.len() as f64)
        );
        assert!(
            wrong.is_empty(),
            "Classifier errors ({}/{}): {:?}",
            wrong.len(),
            cases.len(),
            wrong
        );
    }

    #[test]
    fn a_message_is_not_attached_to_an_unrelated_open_todo() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let db = history.db().unwrap();
        let mut now = 1_700_000_000_000_i64;
        let mut task = 200;
        let mut track = |text: &str| {
            now += 60_000;
            task += 1;
            track_person_task(&db, &bot.id, task, text, now).unwrap().unwrap()
        };
        let (replace, _) = track("Replace the old Zephyr program with Quill, the bots should keep their settings");
        // Set-up of bots shares only everyday words with the open todo.
        let (setup, created) = track(
            "Set up two new bots for the garden project: one waters the plants, one writes a weekly report. \
             Give both the same settings as the kitchen bots and tell me when they run",
        );
        assert!(created && setup != replace, "attached to #todo-{setup}");
        // The words SwarmHub itself writes into a detail are no topic.
        let (own_words, created) = track("Every person should get a message in the morning, tracked per day");
        assert!(created && ![setup, replace].contains(&own_words), "attached to #todo-{own_words}");
        // An order that shares one word is not a question about the open todo.
        let (order, created) = track("Uruchom Quill");
        assert!(created && order != replace, "attached to #todo-{order}");
        // What was attached earlier does not widen the topic.
        let (named, created) = track(&format!("#todo-{replace} must also move the lantern archive and violet folders"));
        assert_eq!((named, created), (replace, false));
        let (lantern, created) = track("Clean the lantern archive");
        assert!(created && lantern != replace, "attached to #todo-{lantern}");
        // A clear match still attaches.
        assert_eq!(track("Replace Zephyr with Quill in the settings as well"), (replace, false));
        // Two that match equally well are no clear match.
        let (first, _) = track("Prune the apricot hedge near the gate");
        let (second, _) = track("Water the apricot trees by the lake");
        let (asked, created) = track("How is the apricot?");
        assert!(created && ![first, second].contains(&asked), "attached to #todo-{asked}");
        // A named todo gets the message while it waits or stands in the queue, and stays as it is.
        for (id, wait) in [(first, true), (second, false)] {
            db.execute("UPDATE bot_todos SET status = 'queued' WHERE id = ?1", [id]).unwrap();
            if wait {
                db.execute(
                    "INSERT INTO bot_todo_waits(todo_id, what, next_text, next_ms, since_ms)
                     VALUES (?1, 'Alice', '2099-01-01', 4070908800000, 1)",
                    [id],
                ).unwrap();
            }
            assert_eq!(track(&format!("#todo-{id} Alice said yes to the violet one")), (id, false));
            let todo = todos::one(&db, &bot.id, id).unwrap().unwrap();
            assert_eq!(todo.status, if wait { "waiting" } else { "queued" });
            assert!(todo.detail.unwrap().contains("Alice said yes"));
        }
    }

    #[test]
    fn followups_on_same_topic_reuse_and_append_detail_while_new_requests_create() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let db = history.db().unwrap();
        let t0 = 1_700_000_000_000_i64;

        let (todo_id, created) = track_person_task(
            &db,
            &bot.id,
            101,
            "Investigate Safari OAuth login redirect loop on PR #412",
            t0,
        )
        .unwrap()
        .unwrap();
        assert!(created);

        // 1. Retry / restart with same task_id is idempotent.
        let (same_id, created_again) = track_person_task(
            &db,
            &bot.id,
            101,
            "Investigate Safari OAuth login redirect loop on PR #412",
            t0 + 5_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(same_id, todo_id);
        assert!(!created_again);

        // 2. Same-topic follow-up referencing PR #412 reuses the todo AND appends the new request to detail.
        let (topic_match, c2) = track_person_task(
            &db,
            &bot.id,
            102,
            "PR #412 also needs Safari OAuth callback tests",
            t0 + 60_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(topic_match, todo_id);
        assert!(!c2);
        let detail_after_c2 = todos::one(&db, &bot.id, todo_id).unwrap().unwrap().detail.unwrap();
        assert!(
            detail_after_c2.contains("PR #412 also needs Safari OAuth callback tests"),
            "follow-up request must be added to detail: {detail_after_c2}"
        );

        // 2b. Retrying the reused follow-up (same task_id=102) is idempotent and does not double-append.
        let (retry_c2, c2_again) = track_person_task(
            &db,
            &bot.id,
            102,
            "PR #412 also needs Safari OAuth callback tests",
            t0 + 65_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(retry_c2, todo_id);
        assert!(!c2_again);
        assert_eq!(
            todos::one(&db, &bot.id, todo_id).unwrap().unwrap().detail.unwrap(),
            detail_after_c2
        );

        // 3. Explicit #todo-<id> reference reuses the todo AND appends the request to detail.
        let (explicit_ref, c3) = track_person_task(
            &db,
            &bot.id,
            103,
            &format!("W #todo-{todo_id} sprawdź też nagłówki CSP"),
            t0 + 120_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(explicit_ref, todo_id);
        assert!(!c3);
        let detail_after_c3 = todos::one(&db, &bot.id, todo_id).unwrap().unwrap().detail.unwrap();
        assert!(detail_after_c3.contains("nagłówki CSP"));

        // 4. Leading "Also ..." asking for something new (even 1 minute later!) MUST create a new todo.
        let (also_new, c4) = track_person_task(
            &db,
            &bot.id,
            104,
            "Also update the README with the new CLI flags",
            t0 + 130_000,
        )
        .unwrap()
        .unwrap();
        assert!(c4);
        assert_ne!(also_new, todo_id);

        // 5. Leading Polish "Przy okazji ..." asking for something new MUST create a new todo.
        let (przy_okazji_new, c5) = track_person_task(
            &db,
            &bot.id,
            105,
            "Przy okazji skonfiguruj retencję nocnych backupów PostgreSQL",
            t0 + 140_000,
        )
        .unwrap()
        .unwrap();
        assert!(c5);
        assert_ne!(przy_okazji_new, todo_id);
        assert_ne!(przy_okazji_new, also_new);

        let count: i64 = db
            .query_row("SELECT count(*) FROM bot_todos WHERE bot = ?1", [&bot.id], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3);
    }

    #[test]
    fn ask_and_handoff_track_idempotently_and_respect_evidence_gated_closure() {
        let (_dir, history) = testing::journal(&["Sender", "Worker"]);
        let sender = testing::bot(&history, "Sender");
        let worker = testing::bot(&history, "Worker");
        let db = history.db().unwrap();
        let now = 1_700_000_000_000_i64;

        // Seed bot_work owned by Worker.
        db.execute(
            "INSERT INTO bot_work(id, origin, owner, state, chain, started_ms, started_by)
             VALUES (10, 'bot', ?1, 'open', '[]', ?2, ?3)",
            params![worker.id, now, sender.id],
        )
        .unwrap();

        // 1. Ask created on delivery; duplicate calls (retry/restart) produce 1 row.
        let ask_todo = ensure_ask_todo(&db, &worker.id, 501, &sender.name, "What is the API latency?", now)
            .unwrap()
            .unwrap();
        let ask_todo_dup = ensure_ask_todo(&db, &worker.id, 501, &sender.name, "What is the API latency?", now + 1000)
            .unwrap()
            .unwrap();
        assert_eq!(ask_todo, ask_todo_dup);

        // Clean answer WITHOUT verification evidence -> closes as "Closed because answered", NOT verified!
        let outcome = on_exchange_answered(
            &db,
            &worker.id,
            10,
            501,
            "ask",
            "Current p95 latency is 120ms.",
            now + 2000,
        )
        .unwrap();
        assert_eq!(outcome, ExchangeCloseOutcome::ClosedAnswered { verified: false });
        let row = todos::one(&db, &worker.id, ask_todo).unwrap().unwrap();
        assert_eq!(row.status, "done");
        assert_eq!(row.detail.as_deref(), Some("Closed because answered"));

        // 2. Ask answered with a blocker -> stays OPEN with the owning bot!
        let blocked_ask = ensure_ask_todo(&db, &worker.id, 502, &sender.name, "Rotate webhook key", now)
            .unwrap()
            .unwrap();
        let outcome2 = on_exchange_answered(
            &db,
            &worker.id,
            10,
            502,
            "ask",
            "Blocked: missing vault access to rotate the webhook key.",
            now + 3000,
        )
        .unwrap();
        assert!(matches!(outcome2, ExchangeCloseOutcome::KeptOpenForIssue(_)));
        let row2 = todos::one(&db, &worker.id, blocked_ask).unwrap().unwrap();
        assert_eq!(row2.status, "in_progress");
        assert!(row2.completed_ms.is_none());

        // 3. Handoff created on delivery + accept -> single todo, no duplicate!
        let ho_todo = ensure_handoff_todo(&db, &worker.id, 601, &sender.name, "Ship parser fix", now)
            .unwrap()
            .unwrap();
        let ho_todo_retry = ensure_handoff_todo(&db, &worker.id, 601, &sender.name, "Ship parser fix", now + 500)
            .unwrap()
            .unwrap();
        assert_eq!(ho_todo, ho_todo_retry);

        // Answer reporting open review findings -> stays OPEN!
        let outcome3 = on_exchange_answered(
            &db,
            &worker.id,
            10,
            601,
            "handoff",
            "CONCERNS: parser still drops trailing commas; needs fixes before merge.",
            now + 4000,
        )
        .unwrap();
        assert!(matches!(outcome3, ExchangeCloseOutcome::KeptOpenForIssue(_)));
        assert_eq!(todos::one(&db, &worker.id, ho_todo).unwrap().unwrap().status, "in_progress");

        // Follow-up answer with Verified evidence -> closes and marks verified.
        let outcome4 = on_exchange_answered(
            &db,
            &worker.id,
            10,
            601,
            "handoff",
            "Fixed trailing commas.\nVerified: cargo test parser passed (0 failures).",
            now + 5000,
        )
        .unwrap();
        assert_eq!(outcome4, ExchangeCloseOutcome::ClosedAnswered { verified: true });
        let row3 = todos::one(&db, &worker.id, ho_todo).unwrap().unwrap();
        assert_eq!(row3.status, "done");
        assert!(row3.detail.as_deref().unwrap_or("").contains("Closed because answered (verified)"));
    }

    #[test]
    fn boot_todos_include_number_status_age_title_with_firm_size_limit() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let db = history.db().unwrap();
        let now = 1_700_000_000_000_i64;

        for i in 1..=20 {
            let status = if i <= 3 { "in_progress" } else if i <= 6 { "in_review" } else { "queued" };
            let created = now - i * 3_600_000;
            db.execute(
                "INSERT INTO bot_todos(bot, title, status, source, created_ms, updated_ms, sort_order)
                 VALUES (?1, ?2, ?3, 'bot', ?4, ?4, ?5)",
                params![bot.id, format!("Task number {i} with a descriptive title for testing budget bounds"), status, created, i],
            )
            .unwrap();
        }
        let block = format_open_todos_for_boot(&db, &bot.id, now, BOOT_TODOS_MAX_BYTES).unwrap();
        assert!(block.starts_with(BOOT_TODOS_LEAD));
        assert!(block.len() <= BOOT_TODOS_MAX_BYTES, "len {} > {}", block.len(), BOOT_TODOS_MAX_BYTES);
        assert!(block.contains("[in_progress] 1h "));
        assert!(block.contains("[in_review] 4h "));
        assert!(block.contains("more; call todo_list"));

        // Tight custom cap also respected strictly.
        let tight = format_open_todos_for_boot(&db, &bot.id, now, 300).unwrap();
        assert!(tight.len() <= 300, "tight len {} > 300", tight.len());
    }

    #[test]
    fn uncovered_steer_requeues_once_on_ready_and_covered_steer_does_not() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let key = testing::session(&history, "Alpha", "t1");
        let set = Settings::default();
        let t0 = 1_700_000_000_000_i64;

        let (steer_uncovered, steer_covered) = {
            let db = history.db().unwrap();
            let (core, addr, created): (String, String, i64) = db
                .query_row(
                    "SELECT core_id, address, created_ms FROM journal WHERE launch_key = ?1",
                    [&key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            let s1: i64 = db
                .query_row(
                    "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     VALUES (?1, ?2, ?3, ?4, 'task', 'sent', 'Also check staging DB', 'steer', ?5) RETURNING id",
                    params![core, addr, created, bot.agent_name, t0],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO task_status(task, bot, client_id, state)
                 VALUES (?1, ?2, 'c1', 'steer_accepted')",
                params![s1, bot.id],
            )
            .unwrap();
            let s2: i64 = db
                .query_row(
                    "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     VALUES (?1, ?2, ?3, ?4, 'task', 'sent', 'Already answered steer', 'steer', ?5) RETURNING id",
                    params![core, addr, created, bot.agent_name, t0 + 100],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO task_status(task, bot, client_id, state)
                 VALUES (?1, ?2, 'c2', 'steer_accepted')",
                params![s2, bot.id],
            )
            .unwrap();
            // Simulate a covering reply retiring s2 via the existing #todo-5409 helper.
            crate::history::clear_steer_task_status_up_to_on(&db, &core, Some(&addr), Some(created), s2).unwrap();
            // Restore s1 as still unretired (as when reply had boundary < s1).
            db.execute(
                "INSERT INTO task_status(task, bot, client_id, state)
                 VALUES (?1, ?2, 'c1', 'steer_accepted')",
                params![s1, bot.id],
            )
            .unwrap();
            (s1, s2)
        };

        // Too soon (< 3s) without pre-steer boundary -> waits.
        let n0 = testing::at(&history, t0 + 500, &set, |ctx| {
            requeue_uncovered_steers_on_ready(ctx, &bot.id, Some(&key))
        });
        assert_eq!(n0, 0);

        // Once settled at Turn::Ready -> requeues s1 into person_pending, NOT s2.
        let n1 = testing::at(&history, t0 + STEER_SETTLE_GRACE_MS + 100, &set, |ctx| {
            requeue_uncovered_steers_on_ready(ctx, &bot.id, Some(&key))
        });
        assert_eq!(n1, 1);

        // Second tick / restart is idempotent -> 0 new rows.
        let n2 = testing::at(&history, t0 + STEER_SETTLE_GRACE_MS + 5_000, &set, |ctx| {
            requeue_uncovered_steers_on_ready(ctx, &bot.id, Some(&key))
        });
        assert_eq!(n2, 0);

        let db = history.db().unwrap();
        let queued: Vec<i64> = db
            .prepare("SELECT task FROM person_pending WHERE state = 'pending'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(queued, vec![steer_uncovered]);
        assert!(!queued.contains(&steer_covered));
    }

    #[test]
    fn a_steer_lost_with_its_session_reaches_the_next_session_once() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let old = testing::session(&history, "Alpha", "t1");
        let set = Settings::default();
        let t0 = 1_700_000_000_000_i64;
        let steer = |text: &str, at: i64| -> i64 {
            let db = history.db().unwrap();
            let id: i64 = db
                .query_row(
                    "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     SELECT core_id, address, created_ms, ?2, 'task', 'sent', ?3, 'steer', ?4
                     FROM journal WHERE launch_key = ?1 RETURNING id",
                    params![old, bot.agent_name, text, at],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO task_status(task, bot, client_id, state) VALUES (?1, ?2, ?3, 'steer_accepted')",
                params![id, bot.id, format!("c{id}")],
            )
            .unwrap();
            id
        };
        steer("Look at the old invoice", t0 - 2 * LOST_STEER_MAX_AGE_MS);
        let closed = steer("Rename the beta channel", t0);
        let lost = steer("Rotate the staging key", t0 + 1);
        let lost_todo = {
            let db = history.db().unwrap();
            let (done, _) = track_person_task(&db, &bot.id, closed, "Rename the beta channel", t0).unwrap().unwrap();
            todos::transition(&db, &bot.id, done, "done", None, None, t0 + 1).unwrap().unwrap().unwrap();
            track_person_task(&db, &bot.id, lost, "Rotate the staging key", t0 + 1).unwrap().unwrap().0
        };

        // The session is replaced before anyone sees its turn end.
        let new = testing::session(&history, "Alpha", "t2");
        let ready = |at: i64| {
            testing::at(&history, at, &set, |ctx| requeue_uncovered_steers_on_ready(ctx, &bot.id, Some(&new)))
        };
        assert_eq!(ready(t0 + 1_000), 1);
        assert_eq!(ready(t0 + 60_000), 0, "at most once");

        let db = history.db().unwrap();
        let queued: Vec<(i64, String, String)> = db
            .prepare(
                "SELECT p.task, p.address, j.address FROM person_pending p JOIN journal j ON j.id = p.task
                 WHERE p.state = 'pending'",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(queued, [(lost, "t2".to_owned(), "t2".to_owned())]);
        // Its delivery joins the Todo it already has.
        let again = track_person_task(&db, &bot.id, lost, "Rotate the staging key", t0 + 61_000).unwrap();
        assert_eq!(again, Some((lost_todo, false)));
    }

    fn accepted_steer(history: &crate::history::History, bot: &super::super::Bot, key: &str, text: &str, at: i64) -> i64 {
        let db = history.db().unwrap();
        let id: i64 = db
            .query_row(
                "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, detail, task_origin, at_ms)
                 SELECT core_id, address, created_ms, ?2, 'task', 'sent', ?3, 'steer', 'user', ?4
                 FROM journal WHERE launch_key = ?1 RETURNING id",
                params![key, bot.agent_name, text, at],
                |r| r.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO task_status(task, bot, client_id, state) VALUES (?1, ?2, ?3, 'steer_accepted')",
            params![id, bot.id, format!("c{id}")],
        )
        .unwrap();
        id
    }

    #[test]
    fn a_steer_answered_after_it_was_queued_again_is_not_typed_twice() {
        for answered in [true, false] {
            let (_dir, history) = testing::journal(&["Alpha"]);
            let bot = testing::bot(&history, "Alpha");
            let key = testing::session(&history, "Alpha", "t1");
            let t0 = 1_700_000_000_000_i64;
            let steer = accepted_steer(&history, &bot, &key, "Also check staging", t0);
            let requeued = testing::at(&history, t0 + STEER_SETTLE_GRACE_MS + 1, &Settings::default(), |ctx| {
                requeue_uncovered_steers_on_ready(ctx, &bot.id, Some(&key))
            });
            assert_eq!(requeued, 1);
            let head = crate::history::History::pending_person_messages(&history.db().unwrap()).unwrap().remove(0);
            assert_eq!(head.task, steer);
            // It is on its way already: the reminder of unanswered messages must not carry it as well.
            assert!(crate::history::unanswered_user_questions(&history.db().unwrap(), &key).unwrap().is_empty());
            if answered {
                // The agent held the first copy and answers it now.
                crate::history::publish_reply(history.file(), &key, "Codex", "Staging is fine.", None).unwrap();
            }
            let claimed = crate::history::History::claim_person_burst(&mut history.db().unwrap(), &head, true).unwrap();
            assert_eq!(claimed.is_none(), answered);
            let state: String = history
                .db()
                .unwrap()
                .query_row("SELECT state FROM person_pending WHERE task = ?1", [steer], |r| r.get(0))
                .unwrap();
            assert_eq!(state, if answered { "delivered" } else { "delivering" });
        }
    }

    #[test]
    fn a_steer_settles_after_the_reply_that_ended_before_it() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let key = testing::session(&history, "Alpha", "t1");
        let t0 = 1_700_000_000_000_i64;
        let steer = accepted_steer(&history, &bot, &key, "Also check staging", t0);
        {
            let db = history.db().unwrap();
            assert!(crate::history::publish_recovered_reply_on(&db, &key, "Codex", "The turn before.", "r:before", steer - 1).unwrap());
            db.execute("UPDATE journal SET at_ms = ?1 WHERE event_key = 'r:before'", [t0 + 60_000]).unwrap();
        }
        let ready = |at: i64| {
            testing::at(&history, at, &Settings::default(), |ctx| {
                requeue_uncovered_steers_on_ready(ctx, &bot.id, Some(&key))
            })
        };
        assert_eq!(ready(t0 + 60_100), 0, "the agent may take the message it holds as its next turn");
        assert_eq!(ready(t0 + 60_000 + STEER_SETTLE_GRACE_MS), 1);
    }

    #[test]
    fn an_answered_steer_does_not_start_the_next_session_after_a_rotation() {
        for (source, text, redelivered) in [
            ("Codex", "Renamed, as you asked.", 0),
            // Neither is an answer: the message is still owed one.
            ("fast_desk", "Message received.", 1),
            (crate::helpers::STOPPED_SOURCE, "Stopped.", 1),
        ] {
            let (_dir, history) = testing::journal(&["Alpha"]);
            let bot = testing::bot(&history, "Alpha");
            let old = testing::session(&history, "Alpha", "t1");
            let t0 = 1_700_000_000_000_i64;
            let steer = accepted_steer(&history, &bot, &old, "Rename the beta channel", t0);
            {
                // The reply is saved before the steer is marked accepted, so it leaves the mark behind.
                let db = history.db().unwrap();
                db.execute("UPDATE task_status SET state = 'steer_requested' WHERE task = ?1", [steer]).unwrap();
            }
            // No link names the steer, so only the reply itself shows that it was answered.
            let reply = |key: &str, source: &str, text: &str| {
                history
                    .db()
                    .unwrap()
                    .execute(
                        "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, detail, reply_for, at_ms)
                         SELECT core_id, address, created_ms, agent, 'reply', 'received', ?3, ?2, ?1, ?4
                         FROM journal WHERE launch_key = ?1",
                        params![key, source, text, t0 + 1_000],
                    )
                    .unwrap();
            };
            reply(&old, source, text);
            crate::fast_desk::steer_accepted(&history, steer);
            let new = testing::session(&history, "Alpha", "t2");
            let requeued = testing::at(&history, t0 + 60_000, &Settings::default(), |ctx| {
                requeue_uncovered_steers_on_ready(ctx, &bot.id, Some(&new))
            });
            assert_eq!(requeued, redelivered, "{source}");
            if redelivered == 1 {
                // What the next session says before it got the message does not answer it.
                reply(&new, "Codex", "Something else.");
                assert!(!requeued_steer_answered(&history.db().unwrap(), steer).unwrap());
            }
        }
    }

    #[test]
    fn failed_helper_followup_retries_once_with_30m_deadline_and_marks_todo_ready() {
        let (_dir, history) = testing::journal(&["Parent"]);
        let bot = testing::bot(&history, "Parent");
        let set = Settings::default();
        let now = 1_700_000_000_000_i64;

        let (outbox_id, todo_id) = {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal(id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (10, 'p-key', 'core', 't1', 1, ?1, 'task', 'sent', 'parent', 1),
                        (11, 'h-key', 'core', 't2', 2, 'helper', 'task', 'sent', 'helper work', 2)",
                [&bot.agent_name],
            )
            .unwrap();
            db.execute(
                "INSERT INTO helpers(launch, parent_key, name, difficulty, template, model)
                 VALUES (11, 'p-key', 'worker', 'easy', 'code', 'default')",
                [],
            )
            .unwrap();
            let todo_id: i64 = db
                .query_row(
                    "INSERT INTO bot_todos(bot, title, status, source, helper_launch, helper_name, created_ms, updated_ms)
                     VALUES (?1, 'Helper task', 'in_review', 'helper', 11, 'worker', ?2, ?2) RETURNING id",
                    params![bot.id, now - 10_000],
                    |r| r.get(0),
                )
                .unwrap();
            let outbox_id: i64 = db
                .query_row(
                    "INSERT INTO bot_outbox(bot, cause, text, state, created_ms, give_up_ms)
                     VALUES (?1, 'outcome', '[From SwarmHub] Your helper worker finished.', 'failed', ?2, ?3) RETURNING id",
                    params![bot.id, now - 60_000, now - 1_000],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO helper_followups(task, launch, bot, instruction, outbox, cancelled)
                 VALUES (11, 11, ?1, 'verify result', ?2, 0)",
                params![bot.id, outbox_id],
            )
            .unwrap();
            (outbox_id, todo_id)
        };

        // First failure -> retried once with 30m deadline, linked todo marked ready (queued).
        let retried = testing::at(&history, now, &set, |ctx| {
            recover_failed_helper_followup(ctx, outbox_id)
        });
        assert!(retried);

        let db = history.db().unwrap();
        let (state, give_up_ms): (String, i64) = db
            .query_row("SELECT state, give_up_ms FROM bot_outbox WHERE id = ?1", [outbox_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(state, "pending");
        assert_eq!(give_up_ms, now + HELPER_FOLLOWUP_RETRY_DEADLINE_MS);

        let todo = todos::one(&db, &bot.id, todo_id).unwrap().unwrap();
        assert_eq!(todo.status, "queued");
        assert!(todo.completed_ms.is_none());

        // If it fails a second time -> NOT retried again!
        db.execute("UPDATE bot_outbox SET state = 'failed' WHERE id = ?1", [outbox_id])
            .unwrap();
        drop(db);
        let retried_again = testing::at(&history, now + HELPER_FOLLOWUP_RETRY_DEADLINE_MS + 1_000, &set, |ctx| {
            recover_failed_helper_followup(ctx, outbox_id)
        });
        assert!(!retried_again);
    }

    /// Tasks, asks and hand-offs stay open, also after ten quiet minutes. The one exception, an answered short
    /// question, is tested in `todo_questions`.
    #[test]
    fn turn_end_never_auto_closes_open_todos() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let key = testing::session(&history, "Alpha", "t1");
        let now = 1_700_000_000_000_i64;

        let (person_todo, ask_todo, ho_todo) = {
            let db = history.db().unwrap();
            let (p, _) = track_person_task(&db, &bot.id, 901, "Build and verify P0-2 continuity", now)
                .unwrap()
                .unwrap();
            let a = ensure_ask_todo(&db, &bot.id, 902, "Peer", "Check staging health", now)
                .unwrap()
                .unwrap();
            let h = ensure_handoff_todo(&db, &bot.id, 903, "Peer", "Deploy migration", now)
                .unwrap()
                .unwrap();
            (p, a, h)
        };

        // Publish a turn reply and run Turn::Ready reconciliation.
        crate::history::publish_reply(history.file(), &key, "Agent", "Done looking into it.", None).unwrap();
        testing::at(&history, now + 5_000, &Settings::default(), |ctx| {
            requeue_uncovered_steers_on_ready(ctx, &bot.id, Some(&key))
        });
        testing::at(&history, crate::history::now() + 60 * 60_000, &Settings::default(), todo_questions::close_answered);

        let db = history.db().unwrap();
        for id in [person_todo, ask_todo, ho_todo] {
            let t = todos::one(&db, &bot.id, id).unwrap().unwrap();
            assert_eq!(t.status, "in_progress", "todo #{id} must stay open after turn ends");
        }
    }

    #[test]
    fn prewritten_48_bilingual_examples_error_rate_benchmark() {
        // 48 made-up Polish and English examples written BEFORE running the classifier/rules
        // against them, covering standalone tasks, acks/thanks, yes/no, automatic messages,
        // same-topic vs new follow-ups (including leading "also" / "przy okazji"), and
        // inter-bot reply open-issue detection.
        let (_dir, history) = testing::journal(&["Alpha", "Beta"]);
        let alpha = testing::bot(&history, "Alpha");
        let beta = testing::bot(&history, "Beta");
        let db = history.db().unwrap();
        let now = 1_700_000_000_000_i64;

        // Part 1: 32 standalone person-message cases (no open todos on Alpha).
        // Expected: true => Create, false => Skip.
        let standalone: &[(&str, bool)] = &[
            // 6 English real tasks
            ("Rotate the staging Redis password and verify worker reconnects", true),
            ("Debug 504 gateway timeout on /v2/reports", true),
            ("Write a migration to add index on orders.customer_id", true),
            ("Can you check why the macOS notarization step hung?", true),
            ("Clean up orphaned Docker images on the build runner", true),
            ("Export last month's error counts as CSV", true),
            // 6 Polish real tasks
            ("Zrotuj klucz webhooka Stripe na stagingu i potwierdź odbiór zdarzeń", true),
            ("Sprawdź czemu indeksowanie w SQLite trwa ponad 10 sekund", true),
            ("Napisz test regresyjny dla parsowania polskich znaków w tytułach", true),
            ("Wyczyść stare artefakty CI z katalogu /var/cache/runner", true),
            ("Porównaj zużycie RAM przed i po ostatnim releasie", true),
            ("Czy możesz przejrzeć PR #891 i wypisać ryzyka?", true),
            // 4 English acks/thanks/pleasantries
            ("Awesome, thanks a lot!", false),
            ("Got it, sounds good", false),
            ("Good morning!", false),
            ("Cheers, noted.", false),
            // 4 Polish acks/thanks/pleasantries
            ("Super, dzięki wielkie!", false),
            ("Dzień dobry", false),
            ("Jasne, rozumiem, wszystko git", false),
            ("Miłego dnia!", false),
            // 4 English yes/no & choice answers
            ("Yes, go ahead", false),
            ("No thanks, skip it", false),
            ("Option 2", false),
            ("In reply to “Deploy to staging now?”\nYes, deploy", false),
            // 4 Polish yes/no & choice answers
            ("Tak, potwierdzam", false),
            ("Nie trzeba, zostaw to", false),
            ("Opcja 3", false),
            ("In reply to “Czy zrestartować worker?”\nTak", false),
            // 4 Automatic / system messages
            ("[From SwarmHub] Scheduled maintenance window starts in 15m.", false),
            ("[Planned check-in #44, from SwarmHub] Daily health check.", false),
            ("[Mission cycle #9] Continue backlog sweep.", false),
            ("[Trigger #3] Heartbeat ping", false),
        ];

        // Part 2: 8 follow-up cases against two open todos on Beta.
        let (stripe_todo, _) = track_person_task(
            &db,
            &beta.id,
            5001,
            "Fix Stripe webhook signature verification on PR #784",
            now,
        )
        .unwrap()
        .unwrap();
        let (cal_todo, _) = track_person_task(
            &db,
            &beta.id,
            5002,
            "Napraw synchronizację kalendarza Google w cronie",
            now + 1_000,
        )
        .unwrap()
        .unwrap();

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum ExpectFollowup {
            Reuse(i64),
            Create,
        }
        let followups: Vec<(String, ExpectFollowup)> = vec![
            // 4 genuine same-topic follow-ups -> Reuse
            (
                format!("W #todo-{cal_todo} sprawdź jeszcze strefę czasową UTC"),
                ExpectFollowup::Reuse(cal_todo),
            ),
            (
                "PR #784 also needs retry tests for expired Stripe timestamps".to_owned(),
                ExpectFollowup::Reuse(stripe_todo),
            ),
            (
                "Check Stripe webhook payload raw body handling too".to_owned(),
                ExpectFollowup::Reuse(stripe_todo),
            ),
            (
                "Co z kalendarzem?".to_owned(),
                ExpectFollowup::Reuse(cal_todo),
            ),
            // 4 new / unrelated requests with leading continuation cues -> Create
            (
                "Also add a dark mode toggle to the settings screen".to_owned(),
                ExpectFollowup::Create,
            ),
            (
                "Btw can you audit S3 bucket lifecycle rules for old logs?".to_owned(),
                ExpectFollowup::Create,
            ),
            (
                "Przy okazji podbij wersję Node w Dockerfile do 22".to_owned(),
                ExpectFollowup::Create,
            ),
            (
                "Jeszcze wygeneruj raport faktur za listopad".to_owned(),
                ExpectFollowup::Create,
            ),
        ];

        // Part 3: 8 inter-bot reply open-issue detection cases (true => keep open, false => close).
        let reply_checks: &[(&str, bool)] = &[
            ("Blocked: missing AWS KMS decrypt permission for staging bucket.", true),
            ("CONCERNS: race condition in session lock; needs fixes before merge.", true),
            ("Build failed with 2 linker errors on linux-x86_64.", true),
            ("Zablokowane: brak dostępu do repozytorium sekretów.", true),
            ("Testy nie przeszły na gałęzi release — 3 asercje poległy.", true),
            ("Fixed the build failure; cargo test passed with 0 failed tests.", false),
            ("Latency is 45ms p95 across EU nodes.", false),
            ("Brak uwag z review, migracja gotowa do wdrożenia.", false),
        ];

        let total = standalone.len() + followups.len() + reply_checks.len();
        assert_eq!(total, 48);

        let mut errors: Vec<String> = Vec::new();
        for (idx, (msg, expect_create)) in standalone.iter().enumerate() {
            let decision = classify_person_message(&db, &alpha.id, msg).unwrap();
            let got_create = decision == PersonMessageDecision::Create;
            if got_create != *expect_create {
                errors.push(format!(
                    "standalone[{idx}] {msg:?}: expected create={expect_create}, got {decision:?}"
                ));
            }
        }
        for (idx, (msg, expect)) in followups.iter().enumerate() {
            let decision = classify_person_message(&db, &beta.id, msg).unwrap();
            let ok = match (*expect, &decision) {
                (ExpectFollowup::Reuse(id), PersonMessageDecision::Reuse(got)) => *got == id,
                (ExpectFollowup::Create, PersonMessageDecision::Create) => true,
                _ => false,
            };
            if !ok {
                errors.push(format!(
                    "followup[{idx}] {msg:?}: expected {expect:?}, got {decision:?}"
                ));
            }
        }
        for (idx, (reply, expect_open)) in reply_checks.iter().enumerate() {
            let got = answer_reports_open_issue(reply);
            if got.is_some() != *expect_open {
                errors.push(format!(
                    "reply[{idx}] {reply:?}: expected open_issue={expect_open}, got {got:?}"
                ));
            }
        }

        eprintln!(
            "PREWRITTEN_BENCHMARK_RESULT: {}/{} wrong ({:.2}%)",
            errors.len(),
            total,
            (errors.len() as f64) * 100.0 / (total as f64)
        );
        for err in &errors {
            eprintln!("  BENCHMARK_MISS: {err}");
        }
        assert!(
            errors.len() <= 4,
            "Benchmark error rate too high ({}/{}): {:#?}",
            errors.len(),
            total,
            errors
        );
    }

    #[test]
    fn rules_ask_and_handoff_lifecycle_with_restart_and_nested_owner() {
        let (_dir, history) = testing::journal(&["Owner", "Lead", "Sub"]);
        let owner = testing::bot(&history, "Owner");
        let lead = testing::bot(&history, "Lead");
        let sub = testing::bot(&history, "Sub");
        let set = Settings::default();
        let t0 = 1_700_000_000_000_i64;

        // 1. Ask from Owner -> Lead: track on delivery, duplicate delivery makes no 2nd todo.
        let ask_id = testing::at(&history, t0, &set, |ctx| {
            rules::send(ctx, &owner, None, rules::Kind::Ask, "Lead", "Sprawdź wersję bazy na stagingu", "cli")
        })
        .unwrap()
        .id;
        let ask_outbox: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT id FROM bot_outbox WHERE cause='message' AND message=?1",
                [ask_id],
                |r| r.get(0),
            )
            .unwrap();
        let todo_a1 = ensure_outbox_message_todo(&history.db().unwrap(), ask_outbox, t0 + 100)
            .unwrap()
            .expect("ask tracked on delivery");
        let todo_a2 = ensure_outbox_message_todo(&history.db().unwrap(), ask_outbox, t0 + 200)
            .unwrap()
            .expect("restart/duplicate delivery reuses same ask todo");
        assert_eq!(todo_a1, todo_a2);

        // Clean answer closes as "Closed because answered", NEVER completed_verified without evidence.
        testing::at(&history, t0 + 500, &set, |ctx| {
            rules::close(ctx, &lead, ask_id, rules::Closing::Reply("PostgreSQL 16.4 działa."), "cli")
        })
        .unwrap();
        let ask_row = todos::one(&history.db().unwrap(), &lead.id, todo_a1).unwrap().unwrap();
        assert_eq!(ask_row.status, "done");
        assert_eq!(ask_row.detail.as_deref(), Some("Closed because answered"));

        // 2. Nested handoff: Owner -> Lead (#h1) -> Sub (#h2).
        let h1 = testing::at(&history, t0 + 1_000, &set, |ctx| {
            rules::send(ctx, &owner, None, rules::Kind::Handoff, "Lead", "Wdróż poprawkę parsera JSON", "cli")
        })
        .unwrap()
        .id;
        let h1_outbox: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT id FROM bot_outbox WHERE cause='message' AND message=?1",
                [h1],
                |r| r.get(0),
            )
            .unwrap();
        // Record the delivery task on Lead's outbox row so Lead's nested delegation joins h1's bot_work.
        history
            .db()
            .unwrap()
            .execute("UPDATE bot_outbox SET task=7001 WHERE id=?1", [h1_outbox])
            .unwrap();
        let h1_todo = ensure_outbox_message_todo(&history.db().unwrap(), h1_outbox, t0 + 1_100)
            .unwrap()
            .expect("handoff tracked on delivery");
        // Accepting h1 extends the same todo — NO second todo!
        testing::at(&history, t0 + 1_200, &set, |ctx| {
            rules::close(ctx, &lead, h1, rules::Closing::Accept, "cli")
        })
        .unwrap();
        let lead_handoff_count: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM bot_todos WHERE bot=?1 AND external_ref=?2",
                params![lead.id, format!("handoff:{h1}")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(lead_handoff_count, 1);

        // Lead delegates sub-handoff #h2 to Sub within the same work.
        let h2 = testing::at(&history, t0 + 1_300, &set, |ctx| {
            rules::send(ctx, &lead, Some(7001), rules::Kind::Handoff, "Sub", "Review parser diff for edge cases", "cli")
        })
        .unwrap()
        .id;
        let h2_outbox: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT id FROM bot_outbox WHERE cause='message' AND message=?1",
                [h2],
                |r| r.get(0),
            )
            .unwrap();
        let h2_todo = ensure_outbox_message_todo(&history.db().unwrap(), h2_outbox, t0 + 1_400)
            .unwrap()
            .expect("sub-handoff tracked on delivery");
        testing::at(&history, t0 + 1_500, &set, |ctx| {
            rules::close(ctx, &sub, h2, rules::Closing::Accept, "cli")
        })
        .unwrap();

        // Sub replies reporting open review findings -> Lead's owning todo stays OPEN!
        testing::at(&history, t0 + 1_600, &set, |ctx| {
            rules::close(
                ctx,
                &sub,
                h2,
                rules::Closing::Reply("FAIL: parser panics on empty array; open review findings remain."),
                "cli",
            )
        })
        .unwrap();
        let lead_h1 = todos::one(&history.db().unwrap(), &lead.id, h1_todo).unwrap().unwrap();
        assert_eq!(lead_h1.status, "in_progress", "owning bot todo must stay open on review findings");
        assert!(lead_h1.detail.as_deref().unwrap_or("").contains("Kept open"));
        let sub_h2 = todos::one(&history.db().unwrap(), &sub.id, h2_todo).unwrap().unwrap();
        assert_eq!(sub_h2.status, "done");
    }

    #[test]
    fn boot_todos_wired_for_rotation_new_session_fallback_once_and_not_helpers() {
        let (dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let now = crate::history::now();
        let todo_id: i64 = {
            let db = history.db().unwrap();
            let id: i64 = db
                .query_row(
                    "INSERT INTO bot_todos(bot, title, status, source, created_ms, updated_ms, sort_order)
                     VALUES (?1, 'Ship boot continuity', 'in_progress', 'bot', ?2, ?2, 1) RETURNING id",
                    params![bot.id, now - 7_200_000],
                    |r| r.get(0),
                )
                .unwrap();
            // Seed a rotation handoff for Alpha.
            db.execute(
                "INSERT INTO journal(id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (50, 'rot-old', 'core', 't1', 1, ?1, 'task', 'sent', 'old work', 1)",
                [&bot.agent_name],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_context_rotations(launch, bot, handoff, at_ms)
                 VALUES (50, ?1, 'Previous session summary', ?2)",
                params![bot.id, now - 60_000],
            )
            .unwrap();
            // Seed quota fallback carry flag + fresh session launch.
            db.execute(
                "INSERT INTO bot_state(key, value) VALUES (?1, ?2)",
                params![
                    format!("quota_fallback:{}", bot.id),
                    serde_json::json!({
                        "from": {"template": bot.template, "model": ""},
                        "to": {"template": "codex", "model": "gpt-6.2-sol"},
                        "provider": "Antigravity",
                        "since_ms": now - 60_000,
                        "until_ms": now + 3_600_000,
                        "reason": "quota",
                        "strikes": 1,
                        "carry": true,
                        "stop_noticed": false
                    })
                    .to_string()
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (51, 'fallback-fresh', 'core', 't2', 2, ?1, 'task', 'sent', '', 2)",
                [&bot.agent_name],
            )
            .unwrap();
            id
        };

        // 1. Rotation staged handoff includes #todo-<id> [in_progress] 2h title once within size cap.
        let (staged_dir, _hint) = super::super::rotation::stage_handoff(
            &history.db().unwrap(),
            &bot.id,
            dir.path(),
        )
        .unwrap()
        .expect("staged handoff");
        let staged_md = std::fs::read_to_string(staged_dir.path().join("1-conversation-so-far.md")).unwrap();
        assert_eq!(staged_md.matches(BOOT_TODOS_LEAD).count(), 1);
        assert!(staged_md.len() <= 6 * 1024);
        assert!(staged_md.contains(&format!("#todo-{todo_id} [in_progress] 2h Ship boot continuity")));

        // 2. Fallback model switch carry_for includes boot todos once, respects tight room limit,
        // and stripping dynamic avoids duplicates.
        let tight_carry = super::super::quota_fallback::carry_for(
            &history.db().unwrap(),
            &bot,
            "fallback-fresh",
            280,
        )
        .expect("tight fallback carry");
        assert!(tight_carry.len() <= 280, "tight carry {} > 280", tight_carry.len());
        assert_eq!(tight_carry.matches(BOOT_TODOS_LEAD).count(), 1);

        let carry = super::super::quota_fallback::carry_for(
            &history.db().unwrap(),
            &bot,
            "fallback-fresh",
            4_096,
        )
        .expect("fallback carry");
        assert_eq!(carry.matches(BOOT_TODOS_LEAD).count(), 1);
        assert!(carry.contains(&format!("#todo-{todo_id} [in_progress] 2h Ship boot continuity")));
        let boot_block = format_open_todos_for_boot(&history.db().unwrap(), &bot.id, now, BOOT_TODOS_MAX_BYTES).unwrap();
        let dyn_combined = format!("{}\n\n{boot_block}", notes::DYNAMIC_LEAD);
        let stripped = strip_boot_todos_section(&dyn_combined);
        assert!(!stripped.contains(BOOT_TODOS_LEAD));
        let final_prompt = notes::append_dynamic(&carry, &stripped);
        assert_eq!(final_prompt.matches(BOOT_TODOS_LEAD).count(), 1);

        // 3. New session prompt with boot todos is NOT duplicated by with_live_todos.
        let new_session_prompt = notes::append_dynamic("Do the task", &boot_block);
        let after_live = super::super::with_live_todos(&history, &bot.agent_name, new_session_prompt.clone());
        assert_eq!(after_live, new_session_prompt);
        assert_eq!(after_live.matches(BOOT_TODOS_LEAD).count(), 1);
        assert!(!after_live.contains(notes::TODO_LEAD));

        // 4. Helpers do NOT receive boot todos (neither via with_live_todos nor launch_dynamic_note).
        let helper_prompt = super::super::with_live_todos(&history, "Alpha-helper-1", "Helper task".to_owned());
        assert_eq!(helper_prompt, "Helper task");
        assert!(!helper_prompt.contains(BOOT_TODOS_LEAD));
    }

    #[test]
    fn wired_helper_followup_failure_recovers_once_via_give_up_and_untyped() {
        let (_dir, history) = testing::journal(&["Parent"]);
        let bot = testing::bot(&history, "Parent");
        let set = Settings::default();
        let now = 1_700_000_000_000_i64;

        let seed_followup = |launch_id: i64, state: &str, give_up_ms: i64| -> (i64, i64) {
            let db = history.db().unwrap();
            db.execute(
                "INSERT OR IGNORE INTO journal(id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (10, 'p-key', 'core', 't1', 1, ?1, 'task', 'sent', 'parent', 1)",
                [&bot.agent_name],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (?1, 'h-key-' || ?1, 'core', 't' || ?1, ?1, 'helper', 'task', 'sent', 'helper work', ?1)",
                [launch_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO helpers(launch, parent_key, name, difficulty, template, model)
                 VALUES (?1, 'p-key', 'worker-' || ?1, 'easy', 'code', 'default')",
                [launch_id],
            )
            .unwrap();
            let todo_id: i64 = db
                .query_row(
                    "INSERT INTO bot_todos(bot, title, status, source, helper_launch, helper_name, created_ms, updated_ms)
                     VALUES (?1, 'Helper task', 'in_review', 'helper', ?2, 'worker', ?3, ?3) RETURNING id",
                    params![bot.id, launch_id, now - 10_000],
                    |r| r.get(0),
                )
                .unwrap();
            let outbox_id: i64 = db
                .query_row(
                    "INSERT INTO bot_outbox(bot, cause, text, state, delivery_receipt, created_ms, give_up_ms)
                     VALUES (?1, 'outcome', '[From SwarmHub] Helper finished.', ?2, 'unsent', ?3, ?4) RETURNING id",
                    params![bot.id, state, now - 60_000, give_up_ms],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO helper_followups(task, launch, bot, instruction, outbox, cancelled)
                 VALUES (?1, ?1, ?2, 'verify result', ?3, 0)",
                params![launch_id, bot.id, outbox_id],
            )
            .unwrap();
            (outbox_id, todo_id)
        };

        // Path A: pending row expires in rules::give_up -> recovered once with 30m deadline.
        let (outbox_a, todo_a) = seed_followup(101, "pending", now - 1_000);
        testing::at(&history, now, &set, |ctx| rules::give_up(ctx));
        {
            let db = history.db().unwrap();
            let (state, give_up_ms, receipt): (String, i64, Option<String>) = db
                .query_row(
                    "SELECT state, give_up_ms, delivery_receipt FROM bot_outbox WHERE id = ?1",
                    [outbox_a],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(state, "pending");
            assert_eq!(give_up_ms, now + HELPER_FOLLOWUP_RETRY_DEADLINE_MS);
            assert_eq!(receipt.as_deref(), Some("unsent"));
            assert_eq!(todos::one(&db, &bot.id, todo_a).unwrap().unwrap().status, "queued");
        }
        // Second expiration after 30m -> stays failed permanently (once per row).
        testing::at(&history, now + HELPER_FOLLOWUP_RETRY_DEADLINE_MS + 1_000, &set, |ctx| {
            rules::give_up(ctx)
        });
        {
            let db = history.db().unwrap();
            let state: String = db
                .query_row("SELECT state FROM bot_outbox WHERE id = ?1", [outbox_a], |r| r.get(0))
                .unwrap();
            assert_eq!(state, "failed");
        }

        // Path B: direct rules::untyped (e.g. desk Outcome::Failed) -> recovered once, then stays failed.
        let (outbox_b, todo_b) = seed_followup(102, "pending", now + 60_000);
        testing::at(&history, now, &set, |ctx| rules::untyped(ctx, outbox_b, "could not fit"));
        {
            let db = history.db().unwrap();
            let (state, give_up_ms): (String, i64) = db
                .query_row(
                    "SELECT state, give_up_ms FROM bot_outbox WHERE id = ?1",
                    [outbox_b],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(state, "pending");
            assert_eq!(give_up_ms, now + HELPER_FOLLOWUP_RETRY_DEADLINE_MS);
            assert_eq!(todos::one(&db, &bot.id, todo_b).unwrap().unwrap().status, "queued");
        }
        testing::at(&history, now + 5_000, &set, |ctx| rules::untyped(ctx, outbox_b, "still fails"));
        {
            let db = history.db().unwrap();
            let state: String = db
                .query_row("SELECT state FROM bot_outbox WHERE id = ?1", [outbox_b], |r| r.get(0))
                .unwrap();
            assert_eq!(state, "failed");
        }
    }

    #[test]
    fn wired_helper_followup_failure_skips_cancelled_removed_uncertain_typed_and_old_failed() {
        let (_dir, history) = testing::journal(&["Parent", "Gone"]);
        let bot = testing::bot(&history, "Parent");
        let gone = testing::bot(&history, "Gone");
        let set = Settings::default();
        let now = 1_700_000_000_000_i64;

        let seed = |bot_id: &str,
                    agent_name: &str,
                    launch_id: i64,
                    state: &str,
                    receipt: Option<&str>,
                    typed_ms: Option<i64>,
                    give_up_ms: i64,
                    cancelled: i64|
         -> (i64, i64) {
            let db = history.db().unwrap();
            db.execute(
                "INSERT OR IGNORE INTO journal(id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (10, 'p-key', 'core', 't1', 1, ?1, 'task', 'sent', 'parent', 1)",
                [agent_name],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (?1, 'h-key-' || ?1, 'core', 't' || ?1, ?1, 'helper', 'task', 'sent', 'helper work', ?1)",
                [launch_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO helpers(launch, parent_key, name, difficulty, template, model)
                 VALUES (?1, 'p-key', 'worker-' || ?1, 'easy', 'code', 'default')",
                [launch_id],
            )
            .unwrap();
            let todo_id: i64 = db
                .query_row(
                    "INSERT INTO bot_todos(bot, title, status, source, helper_launch, helper_name, created_ms, updated_ms)
                     VALUES (?1, 'Helper task', 'in_review', 'helper', ?2, 'worker', ?3, ?3) RETURNING id",
                    params![bot_id, launch_id, now - 10_000],
                    |r| r.get(0),
                )
                .unwrap();
            let outbox_id: i64 = db
                .query_row(
                    "INSERT INTO bot_outbox(bot, cause, text, state, delivery_receipt, typed_ms, created_ms, give_up_ms)
                     VALUES (?1, 'outcome', '[From SwarmHub] Helper finished.', ?2, ?3, ?4, ?5, ?6) RETURNING id",
                    params![bot_id, state, receipt, typed_ms, now - 60_000, give_up_ms],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO helper_followups(task, launch, bot, instruction, outbox, cancelled)
                 VALUES (?1, ?1, ?2, 'verify result', ?3, ?4)",
                params![launch_id, bot_id, outbox_id, cancelled],
            )
            .unwrap();
            (outbox_id, todo_id)
        };

        // 1. Cancelled followup -> stays failed.
        let (cancelled_ob, cancelled_todo) =
            seed(&bot.id, &bot.agent_name, 201, "pending", Some("unsent"), None, now - 1_000, 1);
        // 2. Uncertain delivery expiring in give_up -> stays failed with delivery_receipt='uncertain'.
        let (uncertain_giveup_ob, uncertain_giveup_todo) =
            seed(&bot.id, &bot.agent_name, 202, "typing", Some("uncertain"), None, now - 1_000, 0);
        // 3. Uncertain delivery passed to rules::untyped -> stays failed with delivery_receipt='uncertain'.
        let (uncertain_untyped_ob, _) =
            seed(&bot.id, &bot.agent_name, 203, "typing", Some("uncertain"), None, now + 60_000, 0);
        // 4. Already typed (typed_ms IS NOT NULL) -> stays failed.
        let (typed_ob, _) =
            seed(&bot.id, &bot.agent_name, 204, "pending", Some("unsent"), Some(now - 5_000), now + 60_000, 0);
        // 5. Already acknowledged -> stays failed.
        let (acked_ob, _) =
            seed(&bot.id, &bot.agent_name, 205, "pending", Some("acknowledged"), None, now + 60_000, 0);
        // 6. Removed bot -> stays failed.
        let (removed_ob, _) =
            seed(&gone.id, &gone.agent_name, 206, "pending", Some("unsent"), None, now + 60_000, 0);
        {
            let db = history.db().unwrap();
            db.execute("UPDATE bots SET removed_ms = ?2 WHERE id = ?1", params![gone.id, now - 500])
                .unwrap();
        }
        // 7. Pre-existing failed row from before this version started -> untouched by startup/tick!
        let (old_failed_ob, old_failed_todo) =
            seed(&bot.id, &bot.agent_name, 207, "failed", Some("expired"), None, now - 300_000, 0);

        super::super::desk::recover_outbox(&history);
        testing::at(&history, now, &set, |ctx| {
            rules::give_up(ctx)?;
            rules::untyped(ctx, uncertain_untyped_ob, "transport error")?;
            rules::untyped(ctx, typed_ob, "already typed")?;
            rules::untyped(ctx, acked_ob, "already acked")?;
            rules::untyped(ctx, removed_ob, "the bot was removed.")?;
            Ok(())
        });

        let db = history.db().unwrap();
        for (label, id) in [
            ("cancelled", cancelled_ob),
            ("uncertain_giveup", uncertain_giveup_ob),
            ("uncertain_untyped", uncertain_untyped_ob),
            ("typed_ms", typed_ob),
            ("acked", acked_ob),
            ("removed", removed_ob),
            ("old_failed", old_failed_ob),
        ] {
            let state: String = db
                .query_row("SELECT state FROM bot_outbox WHERE id = ?1", [id], |r| r.get(0))
                .unwrap();
            assert_eq!(state, "failed", "{label} must stay failed");
        }
        for id in [uncertain_giveup_ob, uncertain_untyped_ob] {
            let receipt: Option<String> = db
                .query_row("SELECT delivery_receipt FROM bot_outbox WHERE id = ?1", [id], |r| r.get(0))
                .unwrap();
            assert_eq!(receipt.as_deref(), Some("uncertain"), "uncertain receipt must be preserved");
        }
        for (label, tid) in [
            ("cancelled", cancelled_todo),
            ("uncertain_giveup", uncertain_giveup_todo),
            ("old_failed", old_failed_todo),
        ] {
            assert_eq!(
                todos::one(&db, &bot.id, tid).unwrap().unwrap().status,
                "in_review",
                "{label} todo must not be reset to queued"
            );
        }
        // Even direct call to recover_failed_helper_followup must refuse uncertain/typed/acked rows.
        drop(db);
        for (label, id) in [
            ("uncertain_giveup", uncertain_giveup_ob),
            ("typed_ms", typed_ob),
            ("acked", acked_ob),
        ] {
            let retried = testing::at(&history, now + 1_000, &set, |ctx| {
                recover_failed_helper_followup(ctx, id)
            });
            assert!(!retried, "direct recover must refuse {label}");
        }
    }

    #[test]
    fn tracking_tags_are_removed_only_in_their_exact_form() {
        let tagged = append_tracking_tag("Sprawdź żółty przycisk 🙂", 7);
        assert_ne!(tagged, "Sprawdź żółty przycisk 🙂");
        assert_eq!(strip_tracking_tags(tagged.clone()), "Sprawdź żółty przycisk 🙂");
        assert_eq!(strip_tracking_tags(format!("{tagged}\nscreen goes on")), "Sprawdź żółty przycisk 🙂\nscreen goes on");
        for typed in ["Why [Tracked as #todo-7]?", "[Tracked as #todo-", "[Tracked as #todo-ż", "[Tracked as #todo-99999999999999999999 — x]", ""] {
            assert_eq!(strip_tracking_tags(typed.to_owned()), typed);
        }
    }

    #[test]
    fn a_bot_is_asked_once_for_a_real_title_and_the_message_stays_linked() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let now = 1_700_000_000_000_i64;
        let raw = "and please also add a csv export to the invoice page because the accountant asked me for it";
        let id = {
            let db = history.db().unwrap();
            let (id, created) = track_person_task(&db, &bot.id, 812, raw, now).unwrap().unwrap();
            assert!(created && has_raw_title(&db, id).unwrap());
            id
        };
        let asked = append_person_tag(raw, id, true, |_| true);
        assert!(asked.starts_with(raw) && asked.contains("todo_edit") && asked.contains("Done when: ..."), "{asked}");
        assert_eq!(extract_tracked_todo_ids(&asked), [id]);
        assert_eq!(strip_tracking_tags(asked.clone()), raw, "a person never sees the tag");
        assert_eq!(append_person_tag(&asked, id, true, |_| true), asked, "one tag is enough");
        assert_eq!(append_person_tag(raw, id, false, |_| true), append_tracking_tag(raw, id));
        let plain = append_tracking_tag(raw, id);
        assert_eq!(append_person_tag(raw, id, true, |text| text.len() <= plain.len()), plain, "the short tag still fits");
        assert_eq!(append_person_tag(raw, id, true, |_| false), raw);

        let set = super::super::Settings::default();
        let edit = |title: Option<&str>, detail: Option<&str>| {
            testing::at(&history, now + 1_000, &set, |ctx| {
                todo_waits::edit(ctx, &bot.id, id, title.map(Into::into), detail.map(Into::into), None)
            })
            .unwrap()
            .unwrap()
        };
        edit(None, Some("Done when: the button downloads all invoices of the month"));
        assert!(has_raw_title(&history.db().unwrap(), id).unwrap(), "only a title counts");
        edit(Some("Add a CSV export to the invoice page"), None);
        for n in 0..15 {
            edit(None, Some(&format!("Done when: step {n} works")));
        }
        let db = history.db().unwrap();
        assert!(!has_raw_title(&db, id).unwrap(), "also after many later edits");
        let todo = todos::one(&db, &bot.id, id).unwrap().unwrap();
        assert_eq!(todo.title, "Add a CSV export to the invoice page");
        assert_eq!(todo.external_ref.as_deref(), Some("journal:812"));
        assert_eq!(track_person_task(&db, &bot.id, 812, raw, now + 2_000).unwrap(), Some((id, false)));
        drop(db);
        let earlier = testing::at(&history, now + 3_000, &set, |ctx| todo_waits::edit(ctx, &bot.id, id, None, None, None));
        assert!(earlier.unwrap().unwrap().contains(raw), "the person's words are still there");
    }

    #[test]
    fn rollback_person_task_handles_empty_detail_later_followup_polish_and_emoji() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let bot = testing::bot(&history, "Alpha");
        let db = history.db().unwrap();
        let t0 = 1_700_000_000_000_i64;

        // 1. Existing todo with EMPTY (NULL) old detail: append follow-up (no " | " separator) and roll back.
        let empty_todo: i64 = db
            .query_row(
                "INSERT INTO bot_todos(bot, title, status, source, detail, created_ms, updated_ms)
                 VALUES (?1, 'Napraw logowanie Safari 🚀', 'in_progress', 'user', NULL, ?2, ?2)
                 RETURNING id",
                params![bot.id, t0],
                |r| r.get(0),
            )
            .unwrap();
        let (reused_id, created) = track_person_task(
            &db,
            &bot.id,
            101,
            &format!("W #todo-{empty_todo} sprawdź też ciasteczka żółć 🔐"),
            t0 + 1_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(reused_id, empty_todo);
        assert!(!created);
        let detail_with_f1 = todos::one(&db, &bot.id, empty_todo).unwrap().unwrap().detail.unwrap();
        assert!(detail_with_f1.starts_with("Follow-up [journal:101]:"));
        rollback_person_task(&db, &bot.id, 101).unwrap();
        let after_empty_rb = todos::one(&db, &bot.id, empty_todo).unwrap().unwrap().detail;
        assert!(
            after_empty_rb.as_deref().unwrap_or("").is_empty(),
            "empty old detail must be restored cleanly, got: {after_empty_rb:?}"
        );

        // 2. Empty old detail + TWO follow-ups: rolling back the FIRST must keep the SECOND cleanly.
        track_person_task(
            &db,
            &bot.id,
            201,
            &format!("W #todo-{empty_todo} sprawdź pierwszy przypadek ąęćłńóśźż 🧪"),
            t0 + 2_000,
        )
        .unwrap()
        .unwrap();
        track_person_task(
            &db,
            &bot.id,
            202,
            &format!("W #todo-{empty_todo} dodaj testy końcowe ✅🚀"),
            t0 + 3_000,
        )
        .unwrap()
        .unwrap();
        rollback_person_task(&db, &bot.id, 201).unwrap();
        let kept_second = todos::one(&db, &bot.id, empty_todo)
            .unwrap()
            .unwrap()
            .detail
            .unwrap_or_default();
        assert!(
            !kept_second.contains("[journal:201]"),
            "rolled-back follow-up must be removed: {kept_second}"
        );
        assert!(
            kept_second.starts_with("Follow-up [journal:202]:") && kept_second.contains("✅🚀"),
            "later follow-up must remain without leading separator: {kept_second}"
        );
        rollback_person_task(&db, &bot.id, 202).unwrap();
        assert!(
            todos::one(&db, &bot.id, empty_todo)
                .unwrap()
                .unwrap()
                .detail
                .as_deref()
                .unwrap_or("")
                .is_empty()
        );

        // 3. Non-empty Polish+emoji old detail + TWO follow-ups: rolling back the first keeps old detail AND later follow-up.
        let non_empty_todo: i64 = db
            .query_row(
                "INSERT INTO bot_todos(bot, title, status, source, detail, created_ms, updated_ms)
                 VALUES (?1, 'Migracja bazy PostgreSQL', 'in_progress', 'user', ?2, ?3, ?3)
                 RETURNING id",
                params![bot.id, "Wstępny plan migracji żółć 🛠️ | etap 1", t0],
                |r| r.get(0),
            )
            .unwrap();
        track_person_task(
            &db,
            &bot.id,
            301,
            &format!("W #todo-{non_empty_todo} zweryfikuj indeksy ąćęłńóśźż 🔍"),
            t0 + 4_000,
        )
        .unwrap()
        .unwrap();
        track_person_task(
            &db,
            &bot.id,
            302,
            &format!("W #todo-{non_empty_todo} zrób backup przed uruchomieniem 🔥"),
            t0 + 5_000,
        )
        .unwrap()
        .unwrap();
        rollback_person_task(&db, &bot.id, 301).unwrap();
        let after_mid_rb = todos::one(&db, &bot.id, non_empty_todo)
            .unwrap()
            .unwrap()
            .detail
            .unwrap_or_default();
        assert!(after_mid_rb.contains("Wstępny plan migracji żółć 🛠️ | etap 1"), "got: {after_mid_rb}");
        assert!(!after_mid_rb.contains("[journal:301]"), "got: {after_mid_rb}");
        assert!(after_mid_rb.contains("Follow-up [journal:302]:") && after_mid_rb.contains("🔥"), "got: {after_mid_rb}");

        // 4. Long Polish+emoji old detail truncated by append_followup_detail: rollback restores FULL untruncated old detail.
        let long_old = format!(
            "{} 🚀🔥✅👨‍👩‍👧‍👦 koniec żółć",
            "Zażółć gęślą jaźń — długi opis zadania ".repeat(11)
        );
        assert!(long_old.chars().count() > 430 && long_old.chars().count() <= DETAIL_MAX_CHARS);
        let long_todo: i64 = db
            .query_row(
                "INSERT INTO bot_todos(bot, title, status, source, detail, created_ms, updated_ms)
                 VALUES (?1, 'Obsługa polskich znaków i emoji', 'in_progress', 'user', ?2, ?3, ?3)
                 RETURNING id",
                params![bot.id, long_old, t0],
                |r| r.get(0),
            )
            .unwrap();
        track_person_task(
            &db,
            &bot.id,
            401,
            &format!("W #todo-{long_todo} dopisz pełną obsługę wielobajtowych znaków UTF-8 oraz emotek 🎉✨🚀 w walidatorze"),
            t0 + 6_000,
        )
        .unwrap()
        .unwrap();
        let cut_detail = todos::one(&db, &bot.id, long_todo).unwrap().unwrap().detail.unwrap();
        assert!(cut_detail.contains("… | Follow-up [journal:401]:"), "expected truncation: {cut_detail}");
        rollback_person_task(&db, &bot.id, 401).unwrap();
        let restored_long = todos::one(&db, &bot.id, long_todo).unwrap().unwrap().detail.unwrap();
        assert_eq!(restored_long, long_old, "rollback must restore exact untruncated Polish+emoji detail");
    }

    #[test]
    fn steer_recovery_queries_drive_from_task_status_not_journal_by_kind() {
        let (_root, history) = testing::journal(&["Worker"]);
        let bot = testing::bot(&history, "Worker");
        let db = history.db().unwrap();

        let ended_plan: Vec<String> = db
            .prepare(&format!("EXPLAIN QUERY PLAN {ENDED_SESSION_STEERS_SQL}"))
            .unwrap()
            .query_map(params![bot.id, "core", "t1", 1_i64, 0_i64, "Stopped", "Closed"], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            ended_plan.iter().any(|l| l.contains("SEARCH ts USING INDEX")),
            "steers_of_ended_sessions must drive from task_status: {ended_plan:?}"
        );
        assert!(
            ended_plan.iter().any(|l| l.contains("SEARCH j USING INTEGER PRIMARY KEY")),
            "steers_of_ended_sessions must look up journal by primary key: {ended_plan:?}"
        );
        assert!(
            !ended_plan.iter().any(|l| l.contains("by_kind")),
            "steers_of_ended_sessions must never scan journal via by_kind: {ended_plan:?}"
        );

        let uncovered_plan: Vec<String> = db
            .prepare(&format!("EXPLAIN QUERY PLAN {UNCOVERED_STEERS_SQL}"))
            .unwrap()
            .query_map(params!["core", "t1", 1_i64, "k1", bot.id], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            uncovered_plan.iter().any(|l| l.contains("SEARCH ts USING INDEX")),
            "requeue_uncovered_steers_on_ready must drive from task_status: {uncovered_plan:?}"
        );
        assert!(
            uncovered_plan.iter().any(|l| l.contains("SEARCH j USING INTEGER PRIMARY KEY")),
            "requeue_uncovered_steers_on_ready must look up journal by primary key: {uncovered_plan:?}"
        );
        assert!(
            !uncovered_plan.iter().any(|l| l.contains("by_kind")),
            "requeue_uncovered_steers_on_ready must never scan journal via by_kind: {uncovered_plan:?}"
        );
    }
}
