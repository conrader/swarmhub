//! Page -> Vault: the server reads a key that a site shows once, and the bot never sees it.
//!
//! What keeps the value from the bot:
//! - The press that creates the key happens in here. From before the press until every new key-shaped text is
//!   on the mask list (`secrets`), all other browser calls of this bot are refused on every connection, and a
//!   capture does not start while one is still running (`Gate`).
//! - The page's answers go to this module only. Errors are fixed texts, and nothing here derives `Debug`.
//! - Afterwards the relay masks the value in text. Pictures are refused while any open tab shows it, and answers
//!   written to a file, which nobody masks, are refused for a day (`Boxes::capture_shield`).
//!
//! What a determined bot could still do: `browser_evaluate` can read a shown key and return it encoded, which no
//! text match finds (see `secrets`), and it can change the page before the press. This keeps the key out of
//! ordinary transcripts; it is not a wall against a bot that means harm. A key drawn on a canvas, shown in a
//! cross-origin frame or opened in a new tab is not found here: the capture then fails, key-shaped text is hidden
//! for `QUIET` and pictures are refused for as long.

use super::{Boxes, secrets};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const PAGE: &str = include_str!("vault-capture.js");
const POLL: Duration = Duration::from_millis(400);
pub(crate) const WAIT_DEFAULT: u64 = 20;
pub(crate) const WAIT_MOST: u64 = 60;
/// After a press that gave no usable key: it may still appear.
const QUIET: Duration = Duration::from_secs(60);
/// Page and network logs of the tab can hold the key, and a file is not masked.
const FILES_OFF_MS: i64 = 24 * 60 * 60 * 1000;
const LONGEST: usize = 4096;
/// For an element the bot named, or a copy the press made.
const SHORTEST: usize = 12;
/// For a text found by itself, where a short one is likely an ordinary word.
const SHORTEST_FOUND: usize = 16;

pub(crate) const BUSY: &str = "A key is being captured into Vault in this browser right now. Wait for that call's answer, then try again.";
const IN_FLIGHT: &str = "Another browser call is still running. Wait for its answer, then capture again. Nothing was pressed.";
const NOT_WRITABLE: &str = "SwarmHub could not write its list of hidden values, so nothing was pressed. Tell the person.";
const JAMMED: &str = "A key was made, but SwarmHub could not put it on the list of hidden values. It was not kept, and this browser stays closed to you. Tell the person: close that tab, delete the new key at the site, then restart SwarmHub.";
const NOT_HTTPS: &str = "Keys are only captured from https:// pages.";
const NO_TAB: &str = "That tab does not exist in the Browser Box.";
const NOT_FOUND: &str = "Nothing visible matches 'target'. Use a CSS selector, an element id or a name. Snapshot refs such as e12 do not work here.";
const MANY: &str = "'target' matches more than one visible element. Name exactly one.";
const NOT_A_KEY: &str = "The 'target' element does not hold one key: a single line without spaces, 12 to 4096 characters, and not shortened or masked.";
const AMBIGUOUS: &str = "More than one new key-shaped text appeared, so none was taken. All of them are hidden from you. The key may already exist: find the element that holds it (its text shows as ••••) and call browser_vault_capture again with only 'target' set to it.";
const NOTHING: &str = "No key appeared after the press. If the page now asks for a name or a confirmation, fill it in and capture with the button that finishes it. If the key was made but not found, delete it at the site. Screenshots are off and key-shaped text is hidden for a minute.";
const LATER: &str = "Screenshots and answers written to a file are off for a minute after a capture that found no key. Use browser_snapshot without a filename.";
const ON_PAGE: &str = "A captured key is still shown in an open tab, so pictures are off. Close its dialog or leave the page, then try again. browser_snapshot works and hides the key.";
const UNCHECKED: &str = "SwarmHub could not check whether a captured key is still shown, so pictures are off. Open the page you need with browser_navigate and try again, or use browser_snapshot.";
const FILES_OFF: &str = "Answers written to a file are off for a day after a key was captured, because a file is not checked for the key. Call the tool again without 'filename'.";

fn reason(code: Option<&str>) -> String {
    match code {
        Some("press_none") => "Nothing visible matches 'press'. Use a CSS selector, an element id, a name or the button's exact text. Snapshot refs such as e12 do not work here. Nothing was pressed.",
        Some("press_many") => "'press' matches more than one visible element. Name exactly one. Nothing was pressed.",
        Some("press_disabled") => "The button in 'press' is disabled. Fill in what the page still asks for first.",
        Some("too_much") => "This page shows too many separate texts to tell which one is new. Capture with 'target' instead.",
        _ => "The page could not be read.",
    }
    .into()
}

// MARK: One capture at a time, and nothing else meanwhile

#[derive(Default)]
struct Flights {
    calls: usize,
    capturing: bool,
    quiet_until: Option<Instant>,
}

/// Per bot, across all its connections: the browser calls under way, or the one capture.
#[derive(Clone, Default)]
pub(crate) struct Gate(Arc<Mutex<HashMap<String, Flights>>>);

impl Gate {
    fn with<T>(&self, bot: &str, act: impl FnOnce(&mut Flights) -> T) -> T {
        act(self.0.lock().unwrap_or_else(|e| e.into_inner()).entry(bot.to_owned()).or_default())
    }

    pub(crate) fn busy(&self, bot: &str) -> bool {
        self.with(bot, |f| f.capturing)
    }

    /// One browser call; it counts until the result is dropped.
    pub(crate) fn enter(&self, bot: &str) -> Result<Flight, String> {
        self.with(bot, |f| {
            if f.capturing {
                return Err(BUSY.to_string());
            }
            f.calls += 1;
            Ok(())
        })?;
        Ok(Flight { gate: self.clone(), bot: bot.to_owned() })
    }

    pub(crate) fn begin(&self, bot: &str) -> Result<Capturing, String> {
        self.with(bot, |f| {
            if f.capturing {
                return Err(BUSY.to_string());
            }
            if f.calls > 0 {
                return Err(IN_FLIGHT.to_string());
            }
            f.capturing = true;
            Ok(())
        })?;
        Ok(Capturing { gate: self.clone(), bot: bot.to_owned(), jammed: false })
    }

    fn quieten(&self, bot: &str) {
        self.with(bot, |f| f.quiet_until = Some(Instant::now() + QUIET));
    }

    pub(crate) fn quiet(&self, bot: &str) -> bool {
        self.with(bot, |f| f.quiet_until.is_some_and(|until| until > Instant::now()))
    }
}

pub(crate) struct Flight {
    gate: Gate,
    bot: String,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.gate.with(&self.bot, |f| f.calls = f.calls.saturating_sub(1));
    }
}

pub(crate) struct Capturing {
    gate: Gate,
    bot: String,
    jammed: bool,
}

impl Drop for Capturing {
    fn drop(&mut self) {
        if !self.jammed {
            self.gate.with(&self.bot, |f| f.capturing = false);
        }
    }
}

// MARK: What counts as a key

fn plausible(text: &str, shortest: usize) -> bool {
    (shortest..=LONGEST).contains(&text.len())
        && text.bytes().all(|b| b.is_ascii_graphic())
        && !["...", "***", "://"].iter().any(|part| text.contains(part))
        && text.bytes().collect::<std::collections::HashSet<_>>().len() >= 6
}

/// Stricter, for a text nobody pointed at.
fn key_shaped(text: &str) -> bool {
    plausible(text, SHORTEST_FOUND)
        && text.bytes().any(|b| b.is_ascii_digit())
        && text.bytes().any(|b| b.is_ascii_alphabetic())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.=+/~:|".contains(&b))
}

/// Every key-shaped word in an answer hidden: used for `QUIET` after a press that gave no key.
pub(crate) fn hide_keys(line: Vec<u8>) -> Vec<u8> {
    fn walk(value: &mut Value) {
        match value {
            Value::String(text) => {
                let word = |c: char| c.is_ascii_alphanumeric() || "_-.=+/~".contains(c);
                let mut out = String::with_capacity(text.len());
                let mut rest = text.as_str();
                while let Some(start) = rest.find(word) {
                    let end = rest[start..].find(|c: char| !word(c)).map_or(rest.len(), |len| start + len);
                    out.push_str(&rest[..start]);
                    out.push_str(if key_shaped(&rest[start..end]) { secrets::MASK } else { &rest[start..end] });
                    rest = &rest[end..];
                }
                out.push_str(rest);
                *text = out;
            }
            Value::Array(items) => items.iter_mut().for_each(walk),
            Value::Object(fields) => {
                let image = fields.get("type").and_then(Value::as_str) == Some("image");
                for (key, item) in fields.iter_mut() {
                    if !(image && key == "data") {
                        walk(item);
                    }
                }
            }
            _ => {}
        }
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(&line) else { return line };
    if let Some(result) = value.get_mut("result") {
        walk(result);
    }
    serde_json::to_vec(&value).unwrap_or(line)
}

// MARK: Reading the page

pub(crate) struct How {
    /// The button that makes, reveals or copies the key.
    pub(crate) press: Option<String>,
    /// The element that holds it.
    pub(crate) target: Option<String>,
    pub(crate) tab_index: Option<u64>,
    pub(crate) wait: Duration,
}

/// The value and where it was read. Never printed, so without `Debug`.
pub(crate) struct Found {
    pub(crate) value: String,
    pub(crate) host: String,
}

#[derive(Default)]
struct Seen {
    copied: Vec<String>,
    fresh: Vec<String>,
    /// How many visible elements match, the text of the only one, and its parts.
    target: Option<(u64, String, Vec<String>)>,
}

#[derive(Clone, PartialEq)]
enum Step {
    Wait,
    Take(String),
    Refuse(&'static str),
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str).map(|s| s.trim().to_owned()).collect()
}

impl Seen {
    fn read(value: &Value) -> Self {
        let target = &value["target"];
        Self {
            copied: strings(&value["copied"]),
            fresh: strings(&value["fresh"]),
            target: target.is_object().then(|| {
                let text = target["text"].as_str().unwrap_or_default().trim().to_owned();
                (target["count"].as_u64().unwrap_or(0), text, strings(&target["pieces"]))
            }),
        }
    }

    fn decide(&self, pressed: bool, before: &[String]) -> Step {
        if let Some((count, text, _)) = &self.target {
            return match count {
                0 if pressed => Step::Wait,
                0 => Step::Refuse(NOT_FOUND),
                1 if pressed && before.contains(text) => Step::Wait, // Still what it held before the press.
                1 if plausible(text, SHORTEST) => Step::Take(text.clone()),
                1 if pressed => Step::Wait,
                1 => Step::Refuse(NOT_A_KEY),
                _ => Step::Refuse(MANY),
            };
        }
        let mut found: Vec<&String> = self.copied.iter().filter(|t| plausible(t, SHORTEST))
            .chain(self.fresh.iter().filter(|t| key_shaped(t)))
            .collect();
        found.sort_unstable();
        found.dedup();
        match found.as_slice() {
            [] => Step::Wait,
            [one] => Step::Take((*one).clone()),
            _ => Step::Refuse(AMBIGUOUS),
        }
    }

    /// Everything here that could be a key or a part of one, for the mask list.
    fn to_hide(&self, out: &mut Vec<String>) {
        let mut add = |text: &str| {
            if !out.iter().any(|known| known == text) {
                out.push(text.to_owned());
            }
        };
        self.fresh.iter().filter(|t| key_shaped(t)).for_each(|t| add(t));
        let named = self.target.iter().map(|(_, text, _)| text);
        for text in self.copied.iter().chain(named) {
            if plausible(text, SHORTEST) {
                add(text);
            }
            text.split_whitespace().filter(|word| key_shaped(word)).for_each(&mut add);
        }
        if let Some((_, text, pieces)) = &self.target
            && plausible(text, SHORTEST)
        {
            pieces.iter().filter(|p| p.len() >= 8 && !p.contains(char::is_whitespace)).for_each(|p| add(p));
        }
    }
}

struct Run {
    outcome: Result<Found, String>,
    hide: Vec<String>,
    pressed: bool,
}

fn expression(args: &Value) -> String {
    let args = args.to_string().replace('\u{2028}', "\\u2028").replace('\u{2029}', "\\u2029");
    format!("({PAGE})({args})")
}

async fn page(boxes: &Boxes, bot: &str, tab: &str, args: Value) -> Result<Value, String> {
    let mut answers = boxes.page_eval(bot, Some(tab.to_owned()), expression(&args)).await?;
    let (_, value) = answers.pop().ok_or_else(|| reason(None))?;
    let value = value.map_err(|_| reason(None))?;
    if value["ok"] == true { Ok(value) } else { Err(reason(value["reason"].as_str())) }
}

fn host(value: &Value) -> Result<String, String> {
    let host = value["host"].as_str().unwrap_or_default();
    let plain = |b: u8| b.is_ascii_alphanumeric() || b".-:[]".contains(&b);
    if value["https"] != true || host.is_empty() || host.len() > 260 || !host.bytes().all(plain) {
        return Err(NOT_HTTPS.into());
    }
    Ok(host.to_owned())
}

/// The tab in front, or the one asked for; it must be an https page.
async fn tab(boxes: &Boxes, bot: &str, index: Option<u64>) -> Result<String, String> {
    let tabs = boxes.page_eval(bot, None, expression(&json!({"op": "look"}))).await?;
    let is = |value: &Result<Value, String>, key: &str| value.as_ref().is_ok_and(|v| v[key] == true);
    let chosen = match index {
        Some(index) => usize::try_from(index).ok().and_then(|index| tabs.get(index)),
        None => tabs.iter().find(|(_, v)| is(v, "visible") && is(v, "focused"))
            .or_else(|| tabs.iter().find(|(_, v)| is(v, "visible")))
            .or_else(|| tabs.last()),
    };
    let (session, value) = chosen.ok_or(NO_TAB)?;
    host(value.as_ref().map_err(|_| reason(None))?)?;
    Ok(session.clone())
}

async fn run(boxes: &Boxes, bot: &str, how: &How) -> Run {
    let mut run = Run { outcome: Err(NOTHING.into()), hide: Vec::new(), pressed: false };
    run.outcome = read(boxes, bot, how, &mut run.hide, &mut run.pressed).await;
    run
}

async fn read(boxes: &Boxes, bot: &str, how: &How, hide: &mut Vec<String>, pressed: &mut bool) -> Result<Found, String> {
    let tab = tab(boxes, bot, how.tab_index).await?;
    let mut before = Vec::new();
    if let Some(press) = &how.press {
        before = strings(&page(boxes, bot, &tab, json!({"op": "arm", "press": press})).await?["before"]);
        *pressed = true;
        // A press that leaves the page loses this answer, and the key is then on the next page.
        let _ = page(boxes, bot, &tab, json!({"op": "press"})).await;
    }
    let deadline = Instant::now() + how.wait;
    let mut last = Step::Wait;
    let found = loop {
        let args = json!({"op": "poll", "target": how.target, "search": *pressed, "before": before});
        let (step, at) = match page(boxes, bot, &tab, args).await {
            Ok(value) => {
                let seen = Seen::read(&value);
                seen.to_hide(hide);
                (seen.decide(*pressed, &before), host(&value))
            }
            Err(why) if !*pressed => break Err(why),
            Err(_) => (Step::Wait, Err(String::new())), // Between two pages.
        };
        // Seen twice the same, so a half-drawn key or a second one still to come is not missed.
        if step == last {
            match step {
                Step::Take(value) => break at.map(|host| Found { value, host }),
                Step::Refuse(why) => break Err(why.to_owned()),
                Step::Wait => {}
            }
        } else {
            last = step;
        }
        if Instant::now() >= deadline {
            break Err(NOTHING.into());
        }
        tokio::time::sleep(POLL).await;
    };
    if *pressed {
        let _ = page(boxes, bot, &tab, json!({"op": "end"})).await;
    }
    found
}

/// Reads one key from the bot's page and hides it from the bot. Run it as its own task: if the agent's connection
/// ends halfway, the value must still reach the mask list.
pub(crate) async fn capture(boxes: &Boxes, data: &Path, bot: &str, how: &How) -> Result<Found, String> {
    let mut guard = boxes.capture.begin(bot)?;
    boxes.cancel_page_watch(bot);
    let hide = |values: &[String]| {
        let values = || values.iter().map(String::as_str);
        secrets::remember(data, bot, values()).and_then(|()| secrets::note_captured(data, bot, values(), crate::history::now()))
    };
    hide(&[]).map_err(|_| NOT_WRITABLE.to_string())?;
    let run = run(boxes, bot, how).await;
    if !run.hide.is_empty() && hide(&run.hide).is_err() {
        guard.jammed = true;
        return Err(JAMMED.into());
    }
    if run.pressed && run.outcome.is_err() {
        boxes.capture.quieten(bot);
    }
    boxes.touch(bot);
    run.outcome
}

impl Boxes {
    /// Why this call may not run or answer now: it would give a picture, or a file nobody masks, of a captured key.
    pub(crate) async fn capture_shield(&self, data: &Path, bot: &str, picture: bool, to_file: bool) -> Option<&'static str> {
        if !picture && !to_file {
            return None;
        }
        if self.capture.quiet(bot) {
            return Some(LATER);
        }
        let kept = secrets::captured(data, bot);
        if kept.is_empty() {
            return None;
        }
        let since = crate::history::now() - FILES_OFF_MS;
        if to_file && kept.iter().any(|(_, at)| *at > since) {
            return Some(FILES_OFF);
        }
        if !picture {
            return None;
        }
        let values: Vec<String> = secrets::load(data, bot)
            .into_iter()
            .filter(|value| kept.iter().any(|(digest, _)| *digest == secrets::digest(value)))
            .collect();
        let tabs = self.page_eval(bot, None, expression(&json!({"op": "shows", "values": values}))).await;
        let Ok(tabs) = tabs else { return Some(UNCHECKED) };
        if tabs.iter().any(|(_, tab)| tab.as_ref().is_ok_and(|v| v["shows"] == true)) {
            return Some(ON_PAGE);
        }
        tabs.iter().any(|(_, tab)| !tab.as_ref().is_ok_and(|v| v["ok"] == true)).then_some(UNCHECKED)
    }
}

pub(crate) fn is_picture(tool: &str) -> bool {
    matches!(tool, "browser_take_screenshot" | "browser_screen_snapshot")
}

pub(crate) fn has_picture(reply: &Value) -> bool {
    reply["result"]["content"].as_array().is_some_and(|items| items.iter().any(|item| item["type"] == "image"))
}

#[cfg(test)]
#[path = "vault_capture_tests.rs"]
mod tests;
