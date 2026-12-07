//! Automatic choice-card defaults are disabled.
//!
//! SwarmHub never clicks or auto-answers a `choices` card for the person. Every `choices` card may still name a
//! `recommended:` option (a visual badge only), and legacy `default:` / `deadline:` lines in closed `choices` fences
//! are stripped from the parsed question so older bots do not leak metadata into card titles.
//!
//! This module retains `asked()`, `same_question()`, and `CODE` for `card_life` (24 h expiry, `bot card withdraw`,
//! `bot card keep`, superseded cards) and historical transcript compatibility, while `record()` is a no-op and
//! `fire_due()` settles any pre-existing `waiting` rows in `bot_card_defaults` to `'disabled'` without queueing
//! outbox deliveries or posting `choice_default` messages.

use super::{Bot, Ctx};

/// The history code historically used when the server sent a choice default (`Chosen automatically after ...`).
/// Retained for historical transcript compatibility; new rows with this code are never written.
#[allow(dead_code)]
pub(crate) const CODE: &str = "choice_default";

/// `- x`, `* x`, `+ x`, `1. x` or `1) x` → `x`, as the app reads an option.
fn option(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let rest = if let Some(rest) = trimmed.strip_prefix(['-', '*', '+']) {
        rest.strip_prefix(' ')?
    } else {
        let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 || digits > 3 {
            return None;
        }
        trimmed[digits..].strip_prefix(['.', ')'])?.strip_prefix(' ')?
    };
    let rest = rest.trim();
    (!rest.is_empty()).then_some(rest)
}

/// The `default:`, `deadline:` or `recommended:` field a line holds, and its value.
fn field(line: &str) -> Option<(&'static str, &str)> {
    let (key, value) = line.split_once(':')?;
    match key.trim().to_lowercase().as_str() {
        "default" => Some(("default", value.trim())),
        "deadline" => Some(("deadline", value.trim())),
        "recommended" => Some(("recommended", value.trim())),
        _ => None,
    }
}

/// The option a `recommended:` value names: its text (any case, quotes dropped) or its number.
fn named<'a>(options: &[&'a str], value: &str) -> Option<&'a str> {
    let wanted = value.trim_matches(|c| matches!(c, '"' | '“' | '”' | '\''));
    match wanted.parse::<usize>() {
        Ok(number) if (1..=options.len()).contains(&number) => Some(options[number - 1]),
        _ => options.iter().copied().find(|option| option.to_lowercase() == wanted.to_lowercase()),
    }
}

/// One `choices` card of a reply (`card_life` keeps every card's lifecycle).
#[derive(Debug, PartialEq)]
pub(crate) struct Asked {
    /// Its place among the reply's `choices` fences.
    pub ordinal: i64,
    pub question: String,
    pub options: Vec<String>,
    /// The option its `recommended:` line names, if any.
    #[allow(dead_code)]
    pub recommended: Option<String>,
}

/// Every `choices` card of a reply, read as the app reads them.
/// Legacy `default:` and `deadline:` lines are stripped from the question text.
pub(crate) fn asked(text: &str) -> Vec<Asked> {
    let lines: Vec<&str> = text.lines().collect();
    let (mut found, mut ordinal, mut index, mut prose_start) = (Vec::new(), 0i64, 0usize, 0usize);
    while index < lines.len() {
        let line = lines[index];
        let indent = line.len() - line.trim_start_matches(' ').len();
        let trimmed = line.trim_start_matches(' ');
        let ticks = trimmed.chars().take_while(|c| *c == '`').count();
        if indent > 3 || ticks < 3 {
            index += 1;
            continue;
        }
        let info = trimmed[ticks..].split_whitespace().next().unwrap_or("").to_lowercase();
        let close = |line: &str| {
            let line = line.trim();
            line.len() >= ticks && line.chars().all(|c| c == '`')
        };
        let start = index + 1;
        let end = (start..lines.len()).find(|at| close(lines[*at]));
        let prose = lines[prose_start..index].join("\n");
        index = end.map_or(lines.len(), |end| end + 1);
        prose_start = index;
        let Some(end) = end else { break };
        if info != "choices" {
            continue;
        }
        let body = &lines[start..end];
        let options: Vec<&str> = body.iter().filter_map(|line| option(line)).collect();
        if options.len() < 2 {
            continue;
        }
        let this = ordinal;
        ordinal += 1;
        let prompt: Vec<&str> = body
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty() && option(line).is_none())
            .collect();
        let mut recommended = None;
        for line in &prompt {
            if let Some(("recommended", value)) = field(line) {
                recommended = named(&options, value);
            }
        }
        let asked: Vec<&str> = prompt.iter().copied().filter(|line| field(line).is_none()).collect();
        let question = if asked.is_empty() { prose.trim().to_owned() } else { asked.join(" ") };
        let question = if question.is_empty() { format!("Choice {} ({})", this + 1, options.join(" / ")) } else { question };
        let options = options.iter().map(|option| (*option).to_owned()).collect();
        found.push(Asked { ordinal: this, question, options, recommended: recommended.map(str::to_owned) });
    }
    found
}

/// A question as written again later: same words, any case, spacing or end punctuation.
pub(crate) fn same_question(question: &str) -> String {
    let joined = question.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    joined.trim_end_matches(|c: char| "?.!:".contains(c) || c.is_whitespace()).to_owned()
}

/// Automatic choice defaults are disabled: never record rows or send refusal notes.
pub(crate) fn record(_ctx: &Ctx<'_>, _bot: &Bot, _key: &str, _reply: i64, _text: &str) -> rusqlite::Result<usize> {
    Ok(0)
}

/// Automatic choice defaults are disabled: no-op for the reply reader.
pub(crate) fn record_isolated(ctx: &Ctx<'_>, bot: &Bot, key: &str, reply: i64, text: &str) {
    let _ = record(ctx, bot, key, reply, text);
}

/// One tick's work, isolated: an error here is logged and undone alone, never the rest of the tick.
pub(crate) fn tick(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    if let Err(error) = ctx.db.execute_batch("SAVEPOINT card_defaults") {
        eprintln!("SwarmHub could not settle choice-card defaults ({error}); it will try again.");
        return Ok(());
    }
    match fire_due(ctx) {
        Ok(_) => ctx.db.execute_batch("RELEASE card_defaults"),
        Err(error) => {
            eprintln!("SwarmHub could not settle choice-card defaults ({error}); it will try again.");
            ctx.db.execute_batch("ROLLBACK TO card_defaults; RELEASE card_defaults")
        }
    }
}

/// Automatic choice defaults are disabled: settle any pre-existing `waiting` rows in `bot_card_defaults`
/// cleanly to `'disabled'` (with `settled_ms = ctx.now`) and return `Ok(0)` without touching `bot_outbox`
/// or posting any `choice_default` message.
pub(crate) fn fire_due(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    ctx.db.execute(
        "UPDATE bot_card_defaults SET state='disabled', settled_ms=?1 WHERE state='waiting'",
        [ctx.now],
    )?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::rules::{self, Post};
    use crate::bots::{Settings, testing};
    use crate::history::History;
    use rusqlite::params;

    const NOON: i64 = 1_800_000_000_000;
    const MINUTE: i64 = 60_000;
    const CARD: &str = "The release is blocked on the image.\n\n```choices\nPush the image, or release without the Browser Box?\n- Push the image (needs your OK)\n- Revert #382\ndefault: Revert #382\ndeadline: 45m\n```";
    const DONT_MERGE: &str = "```choices\nMerge #50 now?\n- Merge #50\n- don't merge #50\nrecommended: Merge #50\ndefault: don't merge #50\ndeadline: 45m\n```";

    struct Fixture {
        _scratch: tempfile::TempDir,
        history: History,
        set: Settings,
        key: String,
    }

    impl Fixture {
        fn new() -> Self {
            let (scratch, history) = testing::journal(&["Jarvis"]);
            let key = testing::session(&history, "Jarvis", "t7");
            Fixture { _scratch: scratch, history, set: Settings::default(), key }
        }

        fn reply(&self, text: &str, at: i64) -> i64 {
            crate::history::publish_reply(self.history.file(), &self.key, "Agent", text, None).unwrap();
            let db = self.history.db().unwrap();
            let id: i64 = db.query_row("SELECT max(id) FROM journal", [], |row| row.get(0)).unwrap();
            db.execute("UPDATE journal SET at_ms=?2 WHERE id=?1", params![id, at]).unwrap();
            drop(db);
            let bot = testing::bot(&self.history, "Jarvis");
            testing::at(&self.history, at, &self.set, |ctx| rules::on_reply(ctx, &bot, &self.key, id, text));
            id
        }

        fn fire(&self, at: i64) -> usize {
            testing::at(&self.history, at, &self.set, fire_due)
        }

        fn rows(&self) -> Vec<(String, Option<i64>)> {
            let db = self.history.db().unwrap();
            let mut statement = db.prepare("SELECT state, settled_ms FROM bot_card_defaults ORDER BY id").unwrap();
            statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap()
        }

        fn outbox(&self) -> Vec<String> {
            let db = self.history.db().unwrap();
            let mut statement = db.prepare("SELECT text FROM bot_outbox ORDER BY id").unwrap();
            statement.query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        }

        fn shown(&self) -> Vec<(Option<String>, String, Option<i64>)> {
            rules::entries(&self.history.db().unwrap(), &rules::Lines { bot: Some("jarvis-id"), after: Some(0), limit: 50, ..rules::Lines::default() })
                .unwrap()
                .into_iter()
                .filter(|entry| entry.code.as_deref() == Some(CODE))
                .map(|entry| (entry.code, entry.text, entry.journal))
                .collect()
        }
    }

    #[test]
    fn asked_parses_cards_and_strips_legacy_default_and_deadline_lines() {
        let cards = asked(DONT_MERGE);
        assert_eq!(cards, vec![Asked {
            ordinal: 0,
            question: "Merge #50 now?".into(),
            options: vec!["Merge #50".into(), "don't merge #50".into()],
            recommended: Some("Merge #50".into()),
        }]);
        let two = format!("```choices\nFirst?\n- A\n- B\n```\n{CARD}");
        let parsed = asked(&two);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].ordinal, 1);
        assert_eq!(parsed[1].question, "Push the image, or release without the Browser Box?");
        assert_eq!(asked("```choices\nGo?\n- A\n- B\nrecommended: A\nrecommended: Maybe\n```")[0].recommended, None);
        assert_eq!(asked("```choices\nGo?\n- A\n- B\nrecommended: Maybe\nrecommended: 2\n```")[0].recommended.as_deref(), Some("B"));
        assert_eq!(same_question("Merge #412 ?"), same_question("merge  #412?"));
        assert_eq!(same_question("Merge ? ."), same_question("Merge"));
    }

    #[test]
    fn record_records_nothing_and_sends_no_refusal_note() {
        let f = Fixture::new();
        let bot = testing::bot(&f.history, "Jarvis");
        // Direct calls to record() and record_isolated() are no-ops.
        let r1 = f.reply(CARD, NOON);
        let r2 = f.reply(DONT_MERGE, NOON + MINUTE);
        let unsafe_card = "```choices\nMerge #412?\n- Merge and release #412\n- Hold\ndefault: Merge and release #412\ndeadline: 30m\n```";
        let r3 = f.reply(unsafe_card, NOON + 2 * MINUTE);
        assert_eq!(testing::at(&f.history, NOON + 3 * MINUTE, &f.set, |ctx| record(ctx, &bot, &f.key, r1, CARD)), 0);
        assert_eq!(testing::at(&f.history, NOON + 3 * MINUTE, &f.set, |ctx| record(ctx, &bot, &f.key, r2, DONT_MERGE)), 0);
        assert_eq!(testing::at(&f.history, NOON + 3 * MINUTE, &f.set, |ctx| record(ctx, &bot, &f.key, r3, unsafe_card)), 0);
        testing::at(&f.history, NOON + 3 * MINUTE, &f.set, |ctx| {
            record_isolated(ctx, &bot, &f.key, r3, unsafe_card);
            Ok::<_, rusqlite::Error>(())
        });
        assert!(f.rows().is_empty(), "no bot_card_defaults rows may be recorded");
        assert!(f.outbox().is_empty(), "no refusal notes or defaults may be queued");
        assert!(f.shown().is_empty(), "no choice_default history entries may be posted");
    }

    #[test]
    fn fire_due_settles_legacy_waiting_rows_to_disabled_without_queuing_anything() {
        let f = Fixture::new();
        let bot = testing::bot(&f.history, "Jarvis");
        let db = f.history.db().unwrap();
        // Pre-existing waiting rows from before the upgrade: one past-due ("don't merge #50"),
        // one future-due ("Revert #382"), plus an already-settled historical 'sent' row.
        db.execute(
            "INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
             VALUES (?1,?2,10,0,'Merge #50?','don''t merge #50',45,?3,?4,'waiting',?3)",
            params![bot.id, f.key, NOON, NOON + 45 * MINUTE],
        ).unwrap();
        db.execute(
            "INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
             VALUES (?1,?2,11,0,'Push or revert?','Revert #382',45,?3,?4,'waiting',?3)",
            params![bot.id, f.key, NOON + 60 * MINUTE, NOON + 105 * MINUTE],
        ).unwrap();
        db.execute(
            "INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms,settled_ms)
             VALUES (?1,?2,9,0,'Older?','Hold',45,?3,?4,'sent',?3,?5)",
            params![bot.id, f.key, NOON - 60 * MINUTE, NOON - 15 * MINUTE, NOON - 14 * MINUTE],
        ).unwrap();
        drop(db);

        let now = NOON + 50 * MINUTE;
        assert_eq!(f.fire(now), 0);
        assert_eq!(f.rows(), vec![
            ("disabled".into(), Some(now)),
            ("disabled".into(), Some(now)),
            ("sent".into(), Some(NOON - 14 * MINUTE)),
        ]);
        assert!(f.outbox().is_empty(), "must never queue don't merge #50 or Revert #382");
        assert!(f.shown().is_empty(), "must never post choice_default history entries");
        // Idempotent on subsequent ticks.
        assert_eq!(f.fire(NOON + 120 * MINUTE), 0);
        assert_eq!(f.rows()[0].1, Some(now));
        assert!(f.outbox().is_empty() && f.shown().is_empty());
    }

    #[test]
    fn every_state_the_code_writes_is_allowed_by_the_table() {
        let f = Fixture::new();
        let db = f.history.db().unwrap();
        for (index, state) in ["waiting", "queued", "sent", "expired", "answered", "superseded", "gone", "refused", "disabled"].iter().enumerate() {
            db.execute(
                "INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
                 VALUES ('jarvis-id','k',?1,0,'Q','Hold',5,0,0,?2,0)",
                params![index as i64 + 1, state],
            ).unwrap();
        }
        assert!(db.execute(
            "INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
             VALUES ('jarvis-id','k',99,0,'Q','Hold',5,0,0,'other',0)",
            [],
        ).is_err());
    }

    #[test]
    fn an_error_here_does_not_undo_the_rest_of_the_tick() {
        let f = Fixture::new();
        let kept = testing::at(&f.history, NOON + 50 * MINUTE, &f.set, |ctx| {
            let id = rules::post(ctx, Post { bot: "jarvis-id", text: "Other work of the tick.", cause: "note", ..Post::default() })?;
            ctx.db.execute_batch("ALTER TABLE bot_card_defaults RENAME COLUMN state TO broken")?;
            tick(ctx)?;
            ctx.db.execute_batch("ALTER TABLE bot_card_defaults RENAME COLUMN broken TO state")?;
            Ok(id)
        });
        let db = f.history.db().unwrap();
        let text: String = db.query_row("SELECT text FROM bot_outbox WHERE id=?1", [kept], |row| row.get(0)).unwrap();
        assert_eq!(text, "Other work of the tick.");
    }
}
