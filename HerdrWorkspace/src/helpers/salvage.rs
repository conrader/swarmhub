//! What a helper leaves behind when the workspace stops it for going too long without an answer.
//!
//! Before such a helper's terminal is ended, its last output is saved as its answer, so the agent that asked for it
//! (and a saved follow-up, `bots::helper_followups`) gets the work done so far instead of nothing: the reply it was
//! writing, or else the end of its screen, and the files it saved or edited.

use crate::history::{History, StoreError, now};
use rusqlite::params;

/// The saved reply's source (`journal.detail`), so readers can tell it from an answer the helper gave.
pub(crate) const SOURCE: &str = "SwarmHub: helper stopped";
/// How much of the reply it was writing is kept, from its end.
const DRAFT_CHARS: usize = 12_000;
/// How many of the screen's last non-empty lines are kept when there is no reply in progress.
const SCREEN_LINES: usize = 40;
const LIST_LIMIT: usize = 12;

/// The answer saved for a helper stopped after `seconds` without one.
pub(crate) fn text(
    seconds: u64,
    draft: Option<&str>,
    screen: Option<&str>,
    saved: &[String],
    edited: &[String],
) -> String {
    let minutes = seconds.div_ceil(60).max(1);
    let mut text = format!("Stopped after {minutes} min without a final answer — last output:\n\n");
    let draft = draft.map(str::trim).filter(|draft| !draft.is_empty());
    let screen = screen.map(last_lines).filter(|screen| !screen.is_empty());
    match (draft, screen) {
        (Some(draft), _) => text.push_str(&tail(draft, DRAFT_CHARS)),
        (None, Some(screen)) => {
            text.push_str("Its terminal showed:\n");
            text.push_str(&screen);
        }
        (None, None) => text.push_str("Nothing it wrote could be read."),
    }
    for (label, files) in [("Files it saved", saved), ("Files it edited", edited)] {
        if !files.is_empty() {
            let shown: Vec<_> = files.iter().take(LIST_LIMIT).map(String::as_str).collect();
            text.push_str(&format!("\n\n{label}: {}", shown.join(", ")));
            if files.len() > LIST_LIMIT {
                text.push_str(&format!(" and {} more", files.len() - LIST_LIMIT));
            }
        }
    }
    text
}

fn tail(text: &str, chars: usize) -> String {
    let count = text.chars().count();
    if count <= chars {
        return text.to_owned();
    }
    let kept: String = text.chars().skip(count - chars).collect();
    format!("…{kept}")
}

fn last_lines(screen: &str) -> String {
    let lines: Vec<&str> = screen
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(SCREEN_LINES)..].join("\n")
}

/// The files the helper published as results (`publish_artifact`) since its task `task` was sent.
pub(crate) fn saved_files(history: &History, key: &str, task: i64) -> Result<Vec<String>, StoreError> {
    let db = history.db()?;
    let mut rows = db.prepare_cached(
        "SELECT detail FROM journal WHERE reply_for=?1 AND kind='artifact' AND id>?2 AND detail IS NOT NULL
         ORDER BY id",
    )?;
    Ok(rows
        .query_map(params![key, task], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Saves `text` as the helper's answer to task `task`, unless an answer came in the meantime. A repeat saves
/// nothing. True when this call saved it.
pub(crate) fn save(history: &History, key: &str, task: i64, text: &str) -> Result<bool, StoreError> {
    let db = history.db()?;
    let changed = db.execute(
        "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms, event_key)
         SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', ?3, ?4, ?5, ?6
         FROM journal WHERE launch_key = ?1
           AND NOT EXISTS (SELECT 1 FROM journal WHERE reply_for=?1 AND kind='reply' AND id>?2)
         ON CONFLICT(reply_for, event_key) WHERE event_key IS NOT NULL DO NOTHING",
        params![key, task, text, SOURCE, now(), format!("stopped:{task}")],
    )?;
    Ok(changed == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_saved_answer_carries_the_reply_in_progress_or_else_the_screen() {
        let with_draft = text(
            1800,
            Some("  Found 3 failing tests; fixed two.  "),
            Some("> ignored"),
            &["RESULT.md".into()],
            &["Edit · lib.rs".into()],
        );
        assert_eq!(
            with_draft,
            "Stopped after 30 min without a final answer — last output:\n\nFound 3 failing tests; fixed two.\n\nFiles it saved: RESULT.md\n\nFiles it edited: Edit · lib.rs"
        );
        let screen: String = (1..=50).map(|n| format!("line {n}\n\n")).collect();
        let from_screen = text(600, Some("   "), Some(&screen), &[], &[]);
        assert!(from_screen.starts_with(
            "Stopped after 10 min without a final answer — last output:\n\nIts terminal showed:\nline 11\nline 12\n"
        ));
        assert!(from_screen.ends_with("line 50") && !from_screen.contains("line 10\n"));
        assert_eq!(
            text(61, None, None, &[], &[]),
            "Stopped after 2 min without a final answer — last output:\n\nNothing it wrote could be read."
        );
        let long = "x".repeat(DRAFT_CHARS + 5);
        let kept = text(1800, Some(&format!("start{long}")), None, &[], &[]);
        assert!(kept.contains('…') && !kept.contains("start"));
        let many: Vec<String> = (0..15).map(|n| format!("f{n}")).collect();
        assert!(text(1800, Some("a"), None, &many, &[]).ends_with("f11 and 3 more"));
    }

    #[test]
    fn a_stopped_answer_never_replaces_a_real_one_and_is_saved_once() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                  (1,'helper-key','core','t2',2,'helper','task','sent','count files',1),
                  (2,'other-key','core','t3',3,'helper','task','sent','count dirs',1);
                 INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,detail,at_ms)
                  VALUES('helper-key','core','t2',2,'helper','artifact','saved','','RESULT.md',2);",
            )
            .unwrap();
        assert_eq!(saved_files(&history, "helper-key", 1).unwrap(), ["RESULT.md"]);
        assert!(saved_files(&history, "other-key", 2).unwrap().is_empty());
        assert!(save(&history, "helper-key", 1, "Stopped after 30 min").unwrap());
        assert!(!save(&history, "helper-key", 1, "Stopped after 30 min").unwrap());
        crate::history::publish_reply(history.file(), "other-key", "Codex", "Real answer", None).unwrap();
        assert!(!save(&history, "other-key", 2, "Stopped after 30 min").unwrap());
        let replies: Vec<(String, String)> = history
            .db()
            .unwrap()
            .prepare("SELECT reply_for,detail FROM journal WHERE kind='reply' ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            replies,
            [
                ("helper-key".to_owned(), SOURCE.to_owned()),
                ("other-key".to_owned(), "Codex".to_owned())
            ]
        );
    }
}
