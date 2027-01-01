//! What a helper leaves behind when the workspace stops it for going too long without an answer.
//!
//! Before such a helper's terminal is ended, its last output is saved as its answer, so the agent that asked for it
//! (and a saved follow-up, `bots::helper_followups`) gets the work done so far instead of nothing: the reply it was
//! writing, or else the end of its screen, and the files it saved or edited.

use crate::history::{History, StoreError, now};
use rusqlite::{OptionalExtension, params};

/// The saved reply's source (`journal.detail`), so readers can tell it from an answer the helper gave.
pub(crate) const SOURCE: &str = "SwarmHub: helper stopped";
/// The saved reply's source when a helper closed unexpectedly before giving a final answer.
pub(crate) const SOURCE_CLOSED: &str = "SwarmHub: helper closed";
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
    append_body(&mut text, draft, screen, saved, edited);
    text
}

/// The answer saved for a helper that closed unexpectedly without a final answer.
pub(crate) fn closed_text(
    reason: Option<&str>,
    exit_code: Option<i32>,
    draft: Option<&str>,
    screen: Option<&str>,
    saved: &[String],
    edited: &[String],
) -> String {
    let mut details = Vec::new();
    if let Some(reason) = reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        details.push(format!("reason: {reason}"));
    }
    if let Some(code) = exit_code {
        details.push(format!("exit code: {code}"));
    }
    let mut text = if details.is_empty() {
        "Closed without a final answer — last output:\n\n".to_owned()
    } else {
        format!(
            "Closed without a final answer ({}) — last output:\n\n",
            details.join(", ")
        )
    };
    append_body(&mut text, draft, screen, saved, edited);
    text
}

/// The answer saved for a helper that was stopped on request before it gave a final answer.
pub(crate) fn request_text(
    draft: Option<&str>,
    screen: Option<&str>,
    saved: &[String],
    edited: &[String],
) -> String {
    let mut text = "Stopped on request before a final answer — last output:\n\n".to_owned();
    append_body(&mut text, draft, screen, saved, edited);
    text
}

/// The answer saved for a helper stopped because its provider hit a flat-rate usage limit.
pub(crate) fn quota_exhausted_text(
    reset_hint: Option<&str>,
    draft: Option<&str>,
    screen: Option<&str>,
    saved: &[String],
    edited: &[String],
) -> String {
    let mut text = match reset_hint.map(str::trim).filter(|s| !s.is_empty()) {
        Some(reset) => format!(
            "Stopped because Claude reached its flat-rate usage limit (resets {reset}); usage credits are disabled — last output:\n\n"
        ),
        None => "Stopped because Claude reached its flat-rate usage limit; usage credits are disabled — last output:\n\n".to_owned(),
    };
    append_body(&mut text, draft, screen, saved, edited);
    text
}

/// The answer saved for a helper stopped for exceeding its call, context, or polling budget.
pub(crate) fn budget_text(
    reason: &str,
    draft: Option<&str>,
    screen: Option<&str>,
    saved: &[String],
    edited: &[String],
) -> String {
    let reason = reason.trim();
    let mut text = if reason.is_empty() {
        "Stopped for exceeding helper budget without a final answer — last output:\n\n".to_owned()
    } else {
        format!("Stopped for exceeding helper budget ({reason}) — last output:\n\n")
    };
    append_body(&mut text, draft, screen, saved, edited);
    text
}

fn append_body(
    text: &mut String,
    draft: Option<&str>,
    screen: Option<&str>,
    saved: &[String],
    edited: &[String],
) {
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
    save_with_source(history, key, task, text, SOURCE)
}

/// Saves `text` as the helper's answer to task `task` with an explicit salvage `source` (`SOURCE` or `SOURCE_CLOSED`),
/// unless an answer already exists after `task`. A repeat saves nothing. True when this call saved it.
pub(crate) fn save_with_source(
    history: &History,
    key: &str,
    task: i64,
    text: &str,
    source: &str,
) -> Result<bool, StoreError> {
    let prefix = if source == SOURCE_CLOSED { "closed" } else { "stopped" };
    let db = history.db()?;
    let reply_id: Option<i64> = db
        .query_row(
            "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms, event_key)
             SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', ?3, ?4, ?5, ?6
             FROM journal WHERE launch_key = ?1
               AND NOT EXISTS (SELECT 1 FROM helper_replies WHERE reply_for=?1 AND id>?2 AND boundary>=?2)
             ON CONFLICT(reply_for, event_key) WHERE event_key IS NOT NULL DO NOTHING
             RETURNING id",
            params![key, task, text, source, now(), format!("{prefix}:{task}")],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(reply_id) = reply_id {
        let _ = crate::history::record_reply_boundary_on(&db, reply_id, task);
        let _ = crate::history::clear_active_task_up_to_on(&db, key, task);
    }
    Ok(reply_id.is_some())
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

    #[test]
    fn closed_text_formats_reason_exit_code_and_body_and_saves_with_closed_source() {
        assert_eq!(
            closed_text(
                Some("exited"),
                Some(1),
                None,
                Some("fatal: out of memory\n"),
                &["OUT.md".into()],
                &["main.rs".into()],
            ),
            "Closed without a final answer (reason: exited, exit code: 1) — last output:\n\nIts terminal showed:\nfatal: out of memory\n\nFiles it saved: OUT.md\n\nFiles it edited: main.rs"
        );
        assert_eq!(
            closed_text(Some("exited"), None, Some("partial"), None, &[], &[]),
            "Closed without a final answer (reason: exited) — last output:\n\npartial"
        );
        assert_eq!(
            closed_text(None, Some(137), None, None, &[], &[]),
            "Closed without a final answer (exit code: 137) — last output:\n\nNothing it wrote could be read."
        );
        assert_eq!(
            closed_text(Some("  "), None, None, None, &[], &[]),
            "Closed without a final answer — last output:\n\nNothing it wrote could be read."
        );

        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                  (1,'crashed-key','core','t2',2,'helper','task','sent','run tests',1),
                  (2,'answered-key','core','t3',3,'helper','task','sent','run lint',1);",
            )
            .unwrap();
        let msg = closed_text(Some("exited"), Some(1), None, Some("segfault"), &[], &[]);
        assert!(save_with_source(&history, "crashed-key", 1, &msg, SOURCE_CLOSED).unwrap());
        assert!(!save_with_source(&history, "crashed-key", 1, &msg, SOURCE_CLOSED).unwrap());
        crate::history::publish_reply(history.file(), "answered-key", "Claude", "All green", None).unwrap();
        assert!(!save_with_source(&history, "answered-key", 2, &msg, SOURCE_CLOSED).unwrap());
        let saved: (String, String) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT detail, text FROM journal WHERE reply_for='crashed-key' AND kind='reply'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved.0, SOURCE_CLOSED);
        assert!(saved.1.contains("reason: exited, exit code: 1") && saved.1.contains("segfault"));
    }

    #[test]
    fn a_stop_on_request_is_named_as_one() {
        assert_eq!(
            request_text(Some(" Read 3 of 9 files. "), None, &["PLAN.md".into()], &[]),
            "Stopped on request before a final answer — last output:\n\nRead 3 of 9 files.\n\nFiles it saved: PLAN.md"
        );
        assert_eq!(
            request_text(None, None, &[], &[]),
            "Stopped on request before a final answer — last output:\n\nNothing it wrote could be read."
        );
    }

    #[test]
    fn budget_text_formats_reason_and_body() {
        assert_eq!(
            budget_text(
                "hard call limit reached (150/150 calls)",
                Some("  partial answer  "),
                Some("ignored screen"),
                &["OUT.md".into()],
                &["lib.rs".into()],
            ),
            "Stopped for exceeding helper budget (hard call limit reached (150/150 calls)) — last output:\n\npartial answer\n\nFiles it saved: OUT.md\n\nFiles it edited: lib.rs"
        );
        assert_eq!(
            budget_text("   ", None, None, &[], &[]),
            "Stopped for exceeding helper budget without a final answer — last output:\n\nNothing it wrote could be read."
        );
    }

    #[test]
    fn late_salvaged_reply_records_boundary_and_does_not_clear_newer_active_task() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                  (1,'helper-key','core','t2',2,'helper','task','sent','older task',1);
                 INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                  (2,'core','t2',2,'helper','task','sent','newer task',2);",
            )
            .unwrap();
            crate::history::set_active_task_on(&db, "helper-key", 2, false).unwrap();
        }

        assert!(save_with_source(&history, "helper-key", 1, "Stopped after 30 min", SOURCE).unwrap());

        let db = history.db().unwrap();
        let boundary: Option<i64> = db
            .query_row(
                "SELECT b.after_id FROM journal j
                 JOIN journal_reply_boundaries b ON b.reply_id = j.id
                 WHERE j.reply_for = 'helper-key' AND j.kind = 'reply'",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(boundary, Some(1));
        assert_eq!(crate::history::reconcile_stale_active_tasks(&db).unwrap(), 0);
        let active: Option<i64> = db
            .query_row(
                "SELECT task_id FROM session_active_task WHERE launch_key = 'helper-key'",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(
            active,
            Some(2),
            "late salvaged reply for older task must not clear newer active task on save or reconcile"
        );
    }
}
