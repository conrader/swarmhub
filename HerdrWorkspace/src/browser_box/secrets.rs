//! Passwords imported into a bot's box never reach its agent as text. The box's Chrome fills them in, and
//! Playwright's page snapshot (and `browser_evaluate`) would then show the field's value; the relay replaces
//! every imported password in a tool's answer with `••••` (`redact`). Filling keeps working: the agent never
//! needs the value. Kept per bot next to the journal, readable by this user only, removed with the bot.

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
}

/// The line with every password replaced by `MASK`, or `None` when it holds none. Image data is left alone.
pub(crate) fn redact(line: &[u8], secrets: &[String]) -> Option<Vec<u8>> {
    // A password shows as itself, or JSON-escaped inside a text (an evaluation's result is JSON).
    let escaped = |text: &str| serde_json::to_string(text).ok().map(|s| s[1..s.len() - 1].to_owned());
    let forms: Vec<String> = secrets
        .iter()
        .flat_map(|secret| [Some(secret.clone()), escaped(secret)])
        .flatten()
        .collect();
    // Cheap first: each form appears in the line once more JSON-escaped.
    let raw = std::str::from_utf8(line).ok()?;
    let present: Vec<&String> =
        forms.iter().filter(|form| escaped(form).is_some_and(|e| raw.contains(&e))).collect();
    if present.is_empty() {
        return None;
    }
    let mut value: Value = serde_json::from_slice(line).ok()?;
    walk(&mut value, &present);
    serde_json::to_vec(&value).ok()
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
        let out: Value = serde_json::from_slice(&redact(&line, &secrets).expect("redacted")).unwrap();
        let text = out["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("textbox [ref=e4]: ••••") && text.contains("textbox [ref=e3]: alice"), "{text}");
        assert_eq!(out["result"]["content"][1]["text"], "### Result\n\"••••\"");
        assert_eq!(out["result"]["content"][2]["data"], "SHunter2SecretX", "image data is not text");
        assert!(!String::from_utf8_lossy(&serde_json::to_vec(&out["result"]["content"][0]).unwrap()).contains("Hunter2"));
        // A line without any password passes untouched.
        assert_eq!(redact(br#"{"id":1,"result":{"content":[{"type":"text","text":"hello"}]}}"#, &secrets), None);
        forget(dir.path(), "ana");
        assert!(load(dir.path(), "ana").is_empty());
    }
}
