//! Passwords imported into a bot's box never reach its agent as text. The box's Chrome fills them in, and
//! Playwright's page snapshot (and `browser_evaluate`) would then show the field's value; the relay replaces
//! every imported password in a tool's answer with `••••` (`redact`). Filling keeps working: the agent never
//! needs the value. Kept per bot next to the journal, readable by this user only, removed with the bot.
//!
//! This is best-effort against a determined bot: `browser_evaluate` can read a field and return it encoded
//! (base64, reversed, split, char codes), which no text match finds. It is kept because ordinary work needs it.
//! The real protection is who has the browser at all: one bot per server, the main bot the person trusts
//! (`browser_box::holder`). What the relay can make sure of: the literal and JSON-escaped forms never pass,
//! an answer it cannot read is hidden rather than passed on (`Redacted::Unreadable`), and the raw-code tool
//! is not offered (`relay::NOT_OFFERED`).

use serde_json::Value;
use std::{
    fs, io,
    io::Write as _,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

const DIR: &str = "browser-secrets";
pub(crate) const MASK: &str = "••••";
/// Shorter values would mask ordinary words in every answer; no saved password is this short.
const SHORTEST: usize = 4;

fn file(data: &Path, bot: &str) -> PathBuf {
    data.join(DIR).join(format!("{bot}.json"))
}

pub(crate) fn load(data: &Path, bot: &str) -> Vec<String> {
    fs::read(file(data, bot)).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// Adds these passwords to the bot's list (`bot` is a checked id, `runtime::valid_bot`).
pub(crate) fn remember<'a>(data: &Path, bot: &str, passwords: impl IntoIterator<Item = &'a str>) -> io::Result<()> {
    let mut known = load(data, bot);
    for password in passwords {
        if password.chars().count() >= SHORTEST && !known.iter().any(|k| k == password) {
            known.push(password.to_owned());
        }
    }
    let dir = data.join(DIR);
    if !dir.exists() {
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
    }
    // A temporary file is created 0600; renaming it keeps the mode.
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.write_all(&serde_json::to_vec(&known).map_err(io::Error::other)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(file(data, bot)).map_err(|e| e.error)?;
    Ok(())
}

pub(crate) fn forget(data: &Path, bot: &str) {
    let _ = fs::remove_file(file(data, bot));
    let _ = fs::remove_file(captured_file(data, bot));
}

/// Which of the bot's hidden values were captured from a page (`vault_capture`), by digest, and when.
fn captured_file(data: &Path, bot: &str) -> PathBuf {
    data.join(DIR).join(format!("{bot}.captured.json"))
}

pub(crate) fn digest(value: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, value.as_bytes());
    digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn captured(data: &Path, bot: &str) -> Vec<(String, i64)> {
    fs::read(captured_file(data, bot)).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// Call it after `remember`, which makes the folder.
pub(crate) fn note_captured<'a>(data: &Path, bot: &str, values: impl IntoIterator<Item = &'a str>, at: i64) -> io::Result<()> {
    let mut known = captured(data, bot);
    known.extend(values.into_iter().map(|value| (digest(value), at)));
    let mut tmp = tempfile::NamedTempFile::new_in(data.join(DIR))?;
    tmp.write_all(&serde_json::to_vec(&known).map_err(io::Error::other)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(captured_file(data, bot)).map_err(|e| e.error)?;
    Ok(())
}

/// What a tool's answer line becomes before it reaches the agent.
#[derive(Debug, PartialEq)]
pub(crate) enum Redacted {
    /// No password in it: passed on as it is.
    Clean,
    /// Every password replaced by `MASK`.
    Masked(Vec<u8>),
    /// Not UTF-8 JSON, so it could not be checked: hidden, never passed on.
    Unreadable,
}

/// Masks every password in a line; image data is left alone. With no passwords kept, nothing is checked.
pub(crate) fn redact(line: &[u8], secrets: &[String]) -> Redacted {
    if secrets.is_empty() {
        return Redacted::Clean;
    }
    let (Ok(raw), Ok(mut value)) = (std::str::from_utf8(line), serde_json::from_slice::<Value>(line)) else {
        return Redacted::Unreadable;
    };
    // A password shows as itself, or JSON-escaped inside a text (an evaluation's result is JSON).
    let escaped = |text: &str| serde_json::to_string(text).ok().map(|s| s[1..s.len() - 1].to_owned());
    let forms: Vec<String> = secrets
        .iter()
        .flat_map(|secret| [Some(secret.clone()), escaped(secret)])
        .flatten()
        .collect();
    // Cheap first: each form appears in the line once more JSON-escaped.
    let present: Vec<&String> =
        forms.iter().filter(|form| escaped(form).is_some_and(|e| raw.contains(&e))).collect();
    if present.is_empty() {
        return Redacted::Clean;
    }
    walk(&mut value, &present);
    serde_json::to_vec(&value).map_or(Redacted::Unreadable, Redacted::Masked)
}

fn walk(value: &mut Value, secrets: &[&String]) {
    match value {
        Value::String(text) => {
            // The escaped forms are longer: replaced first.
            let mut longest: Vec<&&String> = secrets.iter().collect();
            longest.sort_by_key(|s| std::cmp::Reverse(s.len()));
            for secret in longest {
                if text.contains(secret.as_str()) {
                    *text = text.replace(secret.as_str(), MASK);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| walk(item, secrets)),
        Value::Object(fields) => {
            let image = fields.get("type").and_then(Value::as_str) == Some("image");
            for (key, item) in fields.iter_mut() {
                if !(image && key == "data") {
                    walk(item, secrets);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_filled_password_never_reaches_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        remember(dir.path(), "ana", ["Hunter2Secret", "abc", "pa\"ss\\wörd"]).unwrap();
        remember(dir.path(), "ana", ["Hunter2Secret"]).unwrap();
        assert_eq!(load(dir.path(), "ana"), vec!["Hunter2Secret", "pa\"ss\\wörd"], "short values are not kept, nor twice");
        let mode = std::os::unix::fs::PermissionsExt::mode(&fs::metadata(file(dir.path(), "ana")).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);
        let secrets = load(dir.path(), "ana");
        // What Playwright MCP 0.0.86 answers for a page whose password field Chrome filled in.
        let snapshot = json!({"jsonrpc":"2.0","id":3,"result":{"content":[
            {"type":"text","text":"### Snapshot\n```yaml\n- generic [ref=e2]:\n  - textbox [ref=e3]: alice\n  - textbox [ref=e4]: Hunter2Secret\n```"},
            {"type":"text","text":"### Result\n\"pa\\\"ss\\\\wörd\""},
            {"type":"image","mimeType":"image/png","data":"SHunter2SecretX"}]}});
        let line = serde_json::to_vec(&snapshot).unwrap();
        let Redacted::Masked(masked) = redact(&line, &secrets) else { panic!("not masked") };
        let out: Value = serde_json::from_slice(&masked).unwrap();
        let text = out["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("textbox [ref=e4]: ••••") && text.contains("textbox [ref=e3]: alice"), "{text}");
        assert_eq!(out["result"]["content"][1]["text"], "### Result\n\"••••\"");
        assert_eq!(out["result"]["content"][2]["data"], "SHunter2SecretX", "image data is not text");
        assert!(!String::from_utf8_lossy(&serde_json::to_vec(&out["result"]["content"][0]).unwrap()).contains("Hunter2"));
        // A line without any password passes untouched.
        assert_eq!(redact(br#"{"id":1,"result":{"content":[{"type":"text","text":"hello"}]}}"#, &secrets), Redacted::Clean);
        // Fail closed: a line that is not UTF-8 JSON cannot be checked, so it is hidden.
        assert_eq!(redact(b"{\"id\":1,\"result\":\"Hunter2Secret\xff\"}", &secrets), Redacted::Unreadable);
        assert_eq!(redact(b"not json Hunter2Secret", &secrets), Redacted::Unreadable);
        // Without kept passwords there is nothing to check.
        assert_eq!(redact(b"\xff", &[]), Redacted::Clean);
        forget(dir.path(), "ana");
        assert!(load(dir.path(), "ana").is_empty());
    }
}
