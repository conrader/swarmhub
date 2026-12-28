//! What keeps a payment card that was filled into a page away from the bot.
//!
//! The values live in this process's memory only. On disk there is one small marker per bot: which Vault entry and
//! revision is in which tab. After a restart the values are read from Vault again for masking; when that fails the
//! browser tools stay shut until the tab closes. `secrets::remember` writes values to a file, so it never gets one.
//!
//! Text matching cannot see an encoded value, so while a card is in the page the tools that run code, take pictures
//! or write files are refused, and until the tab closes also those that read the network log and the console.

use super::secrets::{MASK, Redacted};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs, io,
    io::Write as _,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard},
};

const DIR: &str = "browser-cards";
/// Loader IDs kept of pages the bot ran code in; more than any session has open or can go back to.
const MOST_LOADERS: usize = 512;
pub(crate) const LOCKED: &str = "A payment card may still be in a Browser Box tab, and SwarmHub cannot open Vault to hide it, so browser tools are paused. Ask the person to unlock Vault or to close that tab in Desktop.";
pub(crate) const FILLED: &str = "A payment card is filled in on this page, so pictures, browser_evaluate and saving to a file are off. Use browser_snapshot. They work again when the payment page is left.";
pub(crate) const LOGS: &str = "A payment card was used in an open tab, so the network log and the console are off until that tab is closed.";

/// Without `Debug`, `Display`, `Clone` and `Serialize`, like the card in Vault.
pub(crate) struct CardValues {
    pub(crate) number: String,
    pub(crate) exp_month: u8,
    pub(crate) exp_year: u16,
    pub(crate) cvc: Option<String>,
    pub(crate) name: String,
}

/// All that is written to disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Marker {
    pub(crate) entry: String,
    pub(crate) revision: i64,
    pub(crate) tab: String,
}

struct Guarded {
    marker: Marker,
    /// `None` after a restart, until Vault gave the card again.
    card: Option<CardValues>,
    /// The page's documents when it was filled. `None` after a restart: then only closing the tab ends it.
    loaders: Option<Vec<String>>,
    filled: bool,
    closed: bool,
}

type Guards = HashMap<PathBuf, Vec<Guarded>>;
static GUARDS: LazyLock<Mutex<Guards>> = LazyLock::new(Mutex::default);
static CODE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(Mutex::default);

fn marker_file(data: &Path, bot: &str) -> PathBuf {
    data.join(DIR).join(format!("{bot}.json"))
}

fn code_file(data: &Path, bot: &str) -> PathBuf {
    data.join(DIR).join(format!("{bot}.pages.json"))
}

fn write(data: &Path, path: &Path, value: &impl Serialize) -> io::Result<()> {
    let dir = data.join(DIR);
    if !dir.exists() {
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
    }
    // A temporary file is created 0600; renaming it keeps the mode.
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.write_all(&serde_json::to_vec(value).map_err(io::Error::other)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The guards of one bot, with those a restart left on disk. A marker that cannot be read counts as a card nobody can
/// hide, so it locks the tools.
fn with<T>(data: &Path, bot: &str, act: impl FnOnce(&mut Vec<Guarded>) -> T) -> T {
    let mut all: MutexGuard<'_, Guards> = GUARDS.lock().unwrap_or_else(|e| e.into_inner());
    let list = all.entry(marker_file(data, bot)).or_insert_with_key(|file| {
        let markers = match fs::read(file) {
            Ok(bytes) => serde_json::from_slice::<Vec<Marker>>(&bytes).ok(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(Vec::new()),
            Err(_) => None,
        };
        markers
            .unwrap_or_else(|| vec![Marker { entry: String::new(), revision: 0, tab: String::new() }])
            .into_iter()
            .map(|marker| Guarded { marker, card: None, loaders: None, filled: true, closed: false })
            .collect()
    });
    act(list)
}

fn save(data: &Path, bot: &str, list: &[Guarded]) -> io::Result<()> {
    let open: Vec<&Marker> = list.iter().filter(|g| !g.closed).map(|g| &g.marker).collect();
    if open.is_empty() {
        return match fs::remove_file(marker_file(data, bot)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    write(data, &marker_file(data, bot), &open)
}

/// Call it before the first digit is typed. On an error nothing may be filled.
pub(crate) fn arm(data: &Path, bot: &str, marker: Marker, card: CardValues, loaders: Vec<String>) -> io::Result<()> {
    with(data, bot, |list| {
        // An older fill in the same tab keeps its own masks: that card can still be on the page.
        list.push(Guarded { marker, card: Some(card), loaders: Some(loaders), filled: true, closed: false });
        save(data, bot, list).inspect_err(|_| {
            list.pop();
        })
    })
}

/// The cards a restart left without their values.
pub(crate) fn unopened(data: &Path, bot: &str) -> Vec<Marker> {
    with(data, bot, |list| list.iter().filter(|g| !g.closed && g.card.is_none()).map(|g| g.marker.clone()).collect())
}

pub(crate) fn reopen(data: &Path, bot: &str, marker: &Marker, card: CardValues) {
    with(data, bot, |list| {
        if let Some(guard) = list.iter_mut().find(|g| g.card.is_none() && g.marker == *marker) {
            guard.card = Some(card);
        }
    });
}

/// Something is guarded in a tab that was still open when last looked.
pub(crate) fn active(data: &Path, bot: &str) -> bool {
    with(data, bot, |list| list.iter().any(|g| !g.closed))
}

/// What is open in the browser now: each tab with its documents (`None` when they could not be read).
pub(crate) fn settle(data: &Path, bot: &str, tabs: &[(String, Option<Vec<String>>)]) {
    with(data, bot, |list| {
        let before = list.iter().filter(|g| g.closed).count();
        for guard in list.iter_mut().filter(|g| !g.closed) {
            if guard.marker.tab.is_empty() {
                // Corrupt-marker sentinel: never auto-clear or unlock on tab settle.
                continue;
            }
            match tabs.iter().find(|(tab, _)| *tab == guard.marker.tab) {
                None => {
                    guard.closed = true;
                    guard.filled = false;
                }
                Some((_, Some(now))) => {
                    // Left when none of the documents that held a field is there any more.
                    if guard.loaders.as_ref().is_some_and(|then| !then.iter().any(|loader| now.contains(loader))) {
                        guard.filled = false;
                    }
                }
                Some((_, None)) => {}
            }
        }
        // A closed tab can be reopened with its form, so the number stays masked while this process lives.
        list.retain(|g| !g.closed || g.card.is_some());
        if list.iter().filter(|g| g.closed).count() != before || list.is_empty() {
            let _ = save(data, bot, list);
        }
    });
}

/// Why this tool may not run now.
pub(crate) fn refusal(data: &Path, bot: &str, tool: &str, to_file: bool) -> Option<&'static str> {
    with(data, bot, |list| {
        let open = || list.iter().filter(|g| !g.closed);
        if open().any(|g| g.card.is_none()) {
            return Some(LOCKED);
        }
        if open().any(|g| g.filled)
            && (to_file || tool == "browser_evaluate" || super::vault_capture::is_picture(tool))
        {
            return Some(FILLED);
        }
        let logs = matches!(tool, "browser_network_requests" | "browser_network_request" | "browser_console_messages");
        (logs && open().next().is_some()).then_some(LOGS)
    })
}

pub(crate) fn forget(data: &Path, bot: &str) {
    with(data, bot, |list| list.clear());
    let _ = fs::remove_file(marker_file(data, bot));
    let _code = CODE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = fs::remove_file(code_file(data, bot));
}

// MARK: pages the bot ran its own code in

#[derive(Default, Serialize, Deserialize)]
struct CodeRan {
    loaders: Vec<String>,
    /// Code ran while the pages could not be listed.
    unknown: bool,
}

fn code_ran(data: &Path, bot: &str) -> CodeRan {
    match fs::read(code_file(data, bot)) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or(CodeRan { loaders: Vec::new(), unknown: true }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => CodeRan::default(),
        Err(_) => CodeRan { loaders: Vec::new(), unknown: true },
    }
}

fn push_loaders(ran: &mut CodeRan, loaders: impl IntoIterator<Item = String>) {
    for loader in loaders {
        ran.loaders.retain(|old| old != &loader);
        ran.loaders.push(loader);
    }
    let over = ran.loaders.len().saturating_sub(MOST_LOADERS);
    ran.loaders.drain(..over);
}

/// The bot is about to run code in one of these documents. Which one is not known, so all of them count.
pub(crate) fn note_code(data: &Path, bot: &str, loaders: Option<Vec<String>>) -> io::Result<()> {
    let _code = CODE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut ran = code_ran(data, bot);
    match loaders {
        None => ran.unknown = true,
        Some(loaders) => push_loaders(&mut ran, loaders),
    }
    write(data, &code_file(data, bot), &ran)
}

pub(crate) fn unknown_code(data: &Path, bot: &str) -> bool {
    let _code = CODE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    code_ran(data, bot).unknown
}

/// Whether the bot's own code ran in one of these documents since they loaded. When `unknown` is set, it is
/// only cleared once *all* currently open tabs' loaders are passed in `all_open`, so other tainted tabs stay recorded.
pub(crate) fn had_code(data: &Path, bot: &str, loaders: &[String], all_open: Option<&[String]>) -> bool {
    let _code = CODE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut ran = code_ran(data, bot);
    if ran.unknown {
        if let Some(open) = all_open {
            ran.unknown = false;
            push_loaders(&mut ran, open.iter().chain(loaders.iter()).cloned());
            let _ = write(data, &code_file(data, bot), &ran);
        } else {
            push_loaders(&mut ran, loaders.iter().cloned());
            let _ = write(data, &code_file(data, bot), &ran);
        }
        return true;
    }
    loaders.iter().any(|loader| ran.loaders.contains(loader))
}

pub(crate) fn any_code(data: &Path, bot: &str) -> bool {
    let _code = CODE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ran = code_ran(data, bot);
    ran.unknown || !ran.loaders.is_empty()
}

// MARK: masking

fn joins(c: char) -> bool {
    matches!(c, ' ' | '-' | '\u{a0}' | '\u{2009}' | '\u{202f}' | '\u{2010}'..='\u{2013}')
}

/// Every run of digits, also with single separators in it, that shows six or more digits of the number in a row; and
/// a group of four that stands alone, except the last one, which people are shown.
fn mask_number(text: &str, number: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        if !chars[at].is_ascii_digit() {
            out.push(chars[at]);
            at += 1;
            continue;
        }
        let mut end = at + 1;
        while end < chars.len() {
            if chars[end].is_ascii_digit() {
                end += 1;
            } else if joins(chars[end]) && chars.get(end + 1).is_some_and(char::is_ascii_digit) {
                end += 2;
            } else {
                break;
            }
        }
        let digits: String = chars[at..end].iter().filter(|c| c.is_ascii_digit()).collect();
        let shown = digits.len() >= 6 && (0..=digits.len() - 6).any(|from| number.contains(&digits[from..from + 6]));
        let alone = (at == 0 || !chars[at - 1].is_alphanumeric())
            && chars.get(end).is_none_or(|c| !c.is_alphanumeric());
        let group = alone
            && digits.len() == 4
            && number.as_bytes().chunks(4).take(number.len().div_ceil(4).saturating_sub(1)).any(|g| g == digits.as_bytes());
        if shown || group {
            out.push_str(MASK);
        } else {
            out.extend(&chars[at..end]);
        }
        at = end;
    }
    out
}

/// Replaces `form` where it stands alone, so that a "123" inside "e1234" or "1123.50" stays readable.
fn mask_token(text: &str, form: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = 0;
    for (at, found) in text.match_indices(form) {
        let inside = |side: Option<char>, beyond: Option<char>| match side {
            Some(c) if c.is_alphanumeric() => true,
            Some('.' | ',') => beyond.is_some_and(|c| c.is_ascii_digit()),
            _ => false,
        };
        let mut before = text[..at].chars().rev();
        let mut after = text[at + found.len()..].chars();
        if inside(before.next(), before.next()) || inside(after.next(), after.next()) {
            continue;
        }
        out.push_str(&text[rest..at]);
        out.push_str(MASK);
        rest = at + found.len();
    }
    out.push_str(&text[rest..]);
    out
}

/// The holder's name in any letter case.
fn mask_name(text: &str, name: &str) -> String {
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let (chars, name): (Vec<char>, Vec<char>) = (text.chars().collect(), name.chars().collect());
    if name.len() < 3 || chars.len() < name.len() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        let hit = chars[at..].len() >= name.len() && chars[at..].iter().zip(&name).all(|(a, b)| same(*a, *b));
        if hit {
            out.push_str(MASK);
            at += name.len();
        } else {
            out.push(chars[at]);
            at += 1;
        }
    }
    out
}

impl CardValues {
    /// The one place that copies a card: the guard keeps its own while the form is filled.
    pub(crate) fn twin(&self) -> Self {
        Self {
            number: self.number.clone(),
            exp_month: self.exp_month,
            exp_year: self.exp_year,
            cvc: self.cvc.clone(),
            name: self.name.clone(),
        }
    }

    fn expiries(&self) -> Vec<String> {
        let (month, year, short) = (self.exp_month, self.exp_year, self.exp_year % 100);
        let mut forms = vec![format!("{year}-{month:02}"), format!("{month:02}{year}"), format!("{month:02}{short:02}")];
        for between in ["/", " / ", "-", " - ", ".", " "] {
            forms.push(format!("{month:02}{between}{year}"));
            forms.push(format!("{month:02}{between}{short:02}"));
            forms.push(format!("{month}{between}{year}"));
            forms.push(format!("{month}{between}{short:02}"));
        }
        // The longest first, so that no part of one is left.
        forms.sort_unstable_by_key(|form| std::cmp::Reverse(form.len()));
        forms.dedup();
        forms
    }

    fn mask(&self, text: &str, all: bool) -> String {
        let mut text = mask_number(text, &self.number);
        if all {
            text = mask_name(&text, &self.name);
            for form in self.expiries().iter().chain(&self.cvc) {
                if text.contains(form.as_str()) {
                    text = mask_token(&text, form);
                }
            }
        }
        text
    }
}

fn mask_all(list: &[Guarded], text: &str) -> String {
    list.iter().fold(text.to_owned(), |text, guard| match &guard.card {
        Some(card) => card.mask(&text, !guard.closed),
        None => text,
    })
}

/// Text on its way to the bot outside a tool's answer, such as a page watcher's notice.
pub(crate) fn mask_text(data: &Path, bot: &str, text: &str) -> String {
    with(data, bot, |list| if list.iter().any(|g| !g.closed && g.card.is_none()) {
        LOCKED.to_owned()
    } else {
        mask_all(list, text)
    })
}

/// A line from the box on its way to the bot. The call's own ID stays as it is: the answer must be matched to it.
pub(crate) fn redact(data: &Path, bot: &str, line: &[u8]) -> Redacted {
    with(data, bot, |list| {
        if list.is_empty() {
            return Redacted::Clean;
        }
        if list.iter().any(|g| !g.closed && g.card.is_none()) {
            return Redacted::Unreadable;
        }
        let Ok(mut message) = serde_json::from_slice::<Value>(line) else { return Redacted::Unreadable };
        let mut changed = false;
        for part in ["result", "error", "params"] {
            if let Some(value) = message.get_mut(part) {
                changed |= walk(value, list);
            }
        }
        if !changed {
            return Redacted::Clean;
        }
        serde_json::to_vec(&message).map_or(Redacted::Unreadable, Redacted::Masked)
    })
}

fn walk(value: &mut Value, list: &[Guarded]) -> bool {
    match value {
        Value::String(text) => {
            let masked = mask_all(list, text);
            let changed = masked != *text;
            *text = masked;
            changed
        }
        Value::Number(number) => {
            let text = number.to_string();
            let hidden = list.iter().filter_map(|g| g.card.as_ref()).any(|card| mask_number(&text, &card.number) != text);
            if hidden {
                *value = MASK.into();
            }
            hidden
        }
        Value::Array(items) => items.iter_mut().fold(false, |changed, item| walk(item, list) | changed),
        Value::Object(fields) => {
            let image = fields.get("type").and_then(Value::as_str) == Some("image");
            fields
                .iter_mut()
                .filter(|(key, _)| !(image && *key == "data"))
                .fold(false, |changed, (_, item)| walk(item, list) | changed)
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "card_guard_tests.rs"]
mod tests;
