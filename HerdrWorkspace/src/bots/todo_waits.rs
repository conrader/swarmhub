//! Todos that wait for a person, a date, another Todo or an event; why a Todo was dismissed; and the
//! texts an edit replaced.
//!
//! `bot_todos.status` has a CHECK the previous server shares, so a waiting Todo is stored as `queued`
//! with a row in `bot_todo_waits`. Everything that reads a [`BotTodo`] sees the status `waiting`.

use super::todos::{self, BotTodo, Checked, TodoPatch};
use super::{Ctx, notes, rules, todo_questions};
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use chrono_tz::Tz;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

pub(crate) const WAITING: &str = "waiting";
const WHAT_MAX_CHARS: usize = 240;
const REASON_MAX_CHARS: usize = 300;
/// The newest replaced texts of a Todo. Its first title is kept as well (`keep`).
const EDITS_KEPT: i64 = 10;
const DISMISSED_SHOWN: i64 = 5;

pub(super) fn mcp_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "todo_wait",
            "description": "Let a task wait for a person, a date, another task or an event. It is not open work until the next check, when you get it back with this reason. `todo_start`, `todo_done` and `todo_dismiss` end the wait. You can have 5 open questions for the person: tasks that wait for the same answer use the same words in `for`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "minimum": 1},
                    "for": {"type": "string", "description": "What it waits for. Start with #todo-N to wait until that task is finished."},
                    "next": {"type": "string", "description": "Next check: YYYY-MM-DD or YYYY-MM-DDTHH:MM in the person's time zone."},
                    "on": {"type": "string", "enum": todo_questions::WAIT_KINDS, "description": "What kind of thing it waits for; `person` for an answer or decision of the person."}
                },
                "required": ["id", "for", "next"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "todo_edit",
            "description": "Change the title, detail or ETA of your task. The old text is kept; without a change this shows the earlier texts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "minimum": 1}, "title": {"type": "string"},
                    "detail": {"type": "string"}, "eta": {"type": "string"}
                },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
    ]
}

/// What a waiting Todo waits for, as the apps and the lists show it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Wait {
    #[serde(rename = "for")]
    pub what: String,
    /// The next check as a date, or a date and time, in the person's time zone.
    pub next: String,
    pub next_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todo_id: Option<i64>,
    pub since_ms: i64,
}

/// Reads the waits and dismissal reasons of `todos` and gives waiting ones their status.
pub(super) fn attach(db: &Connection, todos: &mut [BotTodo]) -> rusqlite::Result<()> {
    for chunk in todos.chunks_mut(200) {
        let by_id: HashMap<i64, usize> =
            chunk.iter().enumerate().map(|(index, todo)| (todo.id, index)).collect();
        let marks = vec!["?"; chunk.len()].join(", ");
        let mut waits = db.prepare_cached(&format!(
            "SELECT todo_id, what, next_text, next_ms, on_todo, since_ms
             FROM bot_todo_waits WHERE todo_id IN ({marks})"
        ))?;
        let mut rows = waits.query(rusqlite::params_from_iter(by_id.keys()))?;
        while let Some(row) = rows.next()? {
            let todo = &mut chunk[by_id[&row.get::<_, i64>(0)?]];
            if todo.status == "queued" {
                todo.status = WAITING.into();
                todo.waiting = Some(Wait {
                    what: row.get(1)?,
                    next: row.get(2)?,
                    next_ms: row.get(3)?,
                    todo_id: row.get(4)?,
                    since_ms: row.get(5)?,
                });
            }
        }
        if chunk.iter().any(|todo| todo.status == "dismissed") {
            let mut reasons = db.prepare_cached(&format!(
                "SELECT todo_id, reason FROM bot_todo_dismissals WHERE todo_id IN ({marks})"
            ))?;
            let mut rows = reasons.query(rusqlite::params_from_iter(by_id.keys()))?;
            while let Some(row) = rows.next()? {
                let todo = &mut chunk[by_id[&row.get::<_, i64>(0)?]];
                if todo.status == "dismissed" {
                    todo.dismiss_reason = Some(row.get(1)?);
                }
            }
        }
        for todo in chunk.iter_mut().filter(|todo| todo.status == "done") {
            todo.auto_closed_ms = todo_questions::closed_ms(db, todo.id)?;
        }
    }
    Ok(())
}

/// Every change of status ends a wait, and a Todo that is open again has no reason for its dismissal and did not
/// close by itself.
pub(super) fn status_changed(db: &Connection, id: i64, status: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM bot_todo_waits WHERE todo_id = ?1", [id])?;
    if status != "dismissed" {
        db.execute("DELETE FROM bot_todo_dismissals WHERE todo_id = ?1", [id])?;
    }
    todo_questions::status_changed(db, id, status)
}

/// The next check as text and time. A date alone means the start of that day where the person is.
fn next_check(raw: &str, zone: Tz, now: i64) -> Result<(String, i64), String> {
    let raw = raw.trim();
    let (local, format) = if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        (date.and_time(NaiveTime::MIN), "%Y-%m-%d")
    } else if let Ok(at) = DateTime::parse_from_rfc3339(raw) {
        (at.with_timezone(&zone).naive_local(), "%Y-%m-%d %H:%M")
    } else if let Some(at) = ["%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(raw, format).ok())
    {
        (at, "%Y-%m-%d %H:%M")
    } else {
        return Err(
            "Give the next check as YYYY-MM-DD or YYYY-MM-DDTHH:MM, as in --next 2031-05-04T09:00.".into(),
        );
    };
    // A time the clocks skip in spring counts as one hour later.
    let at = zone
        .from_local_datetime(&local)
        .earliest()
        .or_else(|| zone.from_local_datetime(&(local + Duration::hours(1))).earliest())
        .map_or(0, |at| at.timestamp_millis());
    if at <= now {
        return Err("The next check must be in the future. For a check later today give a time too.".into());
    }
    Ok((local.format(format).to_string(), at))
}

/// `#todo-12 …` at the start names the Todo it waits for. A number further on is part of the words.
fn awaited_todo(what: &str) -> Option<i64> {
    let what = what.trim_start_matches('#');
    let digits = what.get(..5).filter(|lead| lead.eq_ignore_ascii_case("todo-")).map(|_| &what[5..])?;
    let len = digits.bytes().take_while(u8::is_ascii_digit).count();
    if digits[len..].starts_with(|c: char| c.is_alphanumeric()) {
        return None;
    }
    digits[..len].parse().ok()
}

pub(super) fn wait(
    ctx: &Ctx<'_>,
    bot: &str,
    id: i64,
    what: &str,
    next: &str,
    kind: Option<&str>,
) -> Checked<Option<BotTodo>> {
    let db = ctx.db;
    let what = todos::collapse_line(what, WHAT_MAX_CHARS);
    if what.is_empty() {
        return Ok(Err("Say what the todo waits for: a person, a date, another todo or an event.".into()));
    }
    if let Some(kind) = kind.filter(|kind| !todo_questions::WAIT_KINDS.contains(kind)) {
        return Ok(Err(format!("`{kind}` is no kind of wait. Use one of: {}.", todo_questions::WAIT_KINDS.join(", "))));
    }
    let (next_text, next_ms) = match next_check(next, ctx.zone, ctx.now) {
        Ok(next) => next,
        Err(why) => return Ok(Err(why)),
    };
    let Some(todo) = todos::one(db, bot, id)? else {
        return Ok(Ok(None));
    };
    if !matches!(todo.source.as_str(), "user" | "bot") {
        return Ok(Err("Only your own todos can wait, not those of a helper or another system.".into()));
    }
    if !todo.is_open() {
        return Ok(Err(format!("#todo-{id} is {}. Start it first if it is needed again.", todo.status)));
    }
    let on_todo = awaited_todo(&what);
    if let Some(other) = on_todo {
        let status: Option<String> = db
            .query_row("SELECT status FROM bot_todos WHERE id = ?1", [other], |r| r.get(0))
            .optional()?;
        match status.as_deref() {
            _ if other == id => return Ok(Err("A todo cannot wait for itself.".into())),
            None => return Ok(Err(format!("There is no #todo-{other} to wait for."))),
            Some("done" | "dismissed") => {
                return Ok(Err(format!("#todo-{other} is already closed, so #todo-{id} can go on.")));
            }
            Some(_) => {}
        }
    }
    if let Some(why) = todo_questions::refusal(db, bot, id, &what, kind, on_todo.is_some())? {
        return Ok(Err(why));
    }
    todos::atomic(db, || {
        // The detail stays: it is what the bot needs when the wait is over.
        db.execute(
            "UPDATE bot_todos SET status = 'queued', updated_ms = ?2, completed_ms = NULL WHERE id = ?1",
            params![id, ctx.now],
        )?;
        db.execute(
            "INSERT OR REPLACE INTO bot_todo_waits(todo_id, what, next_text, next_ms, on_todo, since_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, what, next_text, next_ms, on_todo, ctx.now],
        )?;
        todo_questions::keep_kind(db, id, kind, ctx.now)?;
        Ok(Ok(todos::one(db, bot, id)?))
    })
}

pub(crate) const BRING_BACK_ENDED_SQL: &str =
    "SELECT * FROM (
         SELECT w.todo_id, t.bot, w.next_ms, w.on_todo IS NOT NULL AND NOT EXISTS (
                    SELECT 1 FROM bot_todos p
                    WHERE p.id = w.on_todo AND p.status NOT IN ('done', 'dismissed')) AS finished
         FROM bot_todo_waits w
         CROSS JOIN bot_todos t ON t.id = w.todo_id AND t.status = 'queued'
         CROSS JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL AND NOT b.sleeping)
     WHERE next_ms <= ?1 OR finished ORDER BY todo_id";

/// Ends the waits whose date has come or whose Todo is finished. All of a bot's go into one notice that
/// rides with its next task (`Post::deferred`), so none of them wakes the bot.
pub(super) fn bring_back(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    let db = ctx.db;
    // A sleeping bot gets no notices: its waits stay until it is awake.
    let ended: Vec<(i64, String, bool)> = db
        .prepare_cached(BRING_BACK_ENDED_SQL)?
        .query_map([ctx.now], |r| Ok((r.get(0)?, r.get(1)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // The notice each bot has not got yet, if nothing has claimed it for a task.
    let mut notices: BTreeMap<String, Option<i64>> = db
        .prepare_cached(
            "SELECT DISTINCT o.bot, o.id FROM bot_todo_returns r JOIN bot_outbox o ON o.id = r.outbox
             WHERE o.state = 'deferred'
               AND NOT EXISTS (SELECT 1 FROM bot_state WHERE key = 'riding:' || o.id)
             ORDER BY o.id",
        )?
        .query_map([], |r| Ok((r.get(0)?, Some(r.get(1)?))))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, bot, finished) in ended {
        db.execute(
            "INSERT OR REPLACE INTO bot_todo_returns(todo_id, what, next_text, finished_todo, returned_ms)
             SELECT todo_id, what, next_text, CASE WHEN ?2 THEN on_todo END, ?3
             FROM bot_todo_waits WHERE todo_id = ?1",
            params![id, finished, ctx.now],
        )?;
        db.execute("DELETE FROM bot_todo_waits WHERE todo_id = ?1", [id])?;
        db.execute("UPDATE bot_todos SET updated_ms = ?2 WHERE id = ?1", params![id, ctx.now])?;
        notices.entry(bot).or_insert(None);
    }
    for (bot, outbox) in notices {
        write_notice(ctx, &bot, outbox)?;
    }
    Ok(())
}

/// Writes the notice from what is still untouched, so a Todo the bot has dealt with meanwhile is not in it.
fn write_notice(ctx: &Ctx<'_>, bot: &str, outbox: Option<i64>) -> rusqlite::Result<()> {
    let db = ctx.db;
    let back: Vec<(i64, String)> = db
        .prepare_cached(
            "SELECT t.id, t.title, r.what, r.next_text, r.finished_todo
             FROM bot_todo_returns r JOIN bot_todos t ON t.id = r.todo_id
             WHERE t.bot = ?1 AND t.status = 'queued' AND t.updated_ms = r.returned_ms
               AND (r.outbox IS NULL OR r.outbox = ?2)
             ORDER BY t.id",
        )?
        .query_map(params![bot, outbox], |r| {
            let (id, title): (i64, String) = (r.get(0)?, r.get(1)?);
            let (what, next): (String, String) = (r.get(2)?, r.get(3)?);
            let came = match r.get::<_, Option<i64>>(4)? {
                Some(other) => format!("#todo-{other} is finished"),
                None => format!("the check date {next} has come"),
            };
            Ok((id, format!("\n- #todo-{id} {title} — waited for: {what}; {came}")))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if back.is_empty() {
        db.execute(
            "UPDATE bot_outbox SET state = 'dropped', detail = 'The Todos in it were dealt with already.'
             WHERE id = ?1 AND state = 'deferred'",
            [outbox],
        )?;
        return Ok(());
    }
    let mut text = format!("{} Back from waiting:", notes::SERVER_LEAD);
    text.extend(back.iter().map(|(_, line)| line.as_str()));
    text.push_str("\nFor each: go on with `todo_start`, close it, or set the next check with `todo_wait`.");
    let outbox = match outbox {
        Some(outbox) => {
            db.execute(
                "UPDATE bot_outbox SET text = ?2 WHERE id = ?1 AND state = 'deferred' AND text != ?2",
                params![outbox, text],
            )?;
            outbox
        }
        None => rules::post(
            ctx,
            rules::Post { bot, text: &text, cause: "notice", deferred: true, ..Default::default() },
        )?,
    };
    for (id, _) in back {
        db.execute("UPDATE bot_todo_returns SET outbox = ?2 WHERE todo_id = ?1", params![id, outbox])?;
    }
    Ok(())
}

/// When the notice that brought this version of the Todo back reached its bot. It stands for the first
/// nudge about it.
pub(super) fn told_ms(db: &Connection, todo: &BotTodo) -> rusqlite::Result<Option<i64>> {
    db.prepare_cached(
        "SELECT o.typed_ms FROM bot_todo_returns r JOIN bot_outbox o ON o.id = r.outbox
         WHERE r.todo_id = ?1 AND r.returned_ms = ?2 AND o.state = 'typed'",
    )?
    .query_row(params![todo.id, todo.updated_ms], |r| r.get(0))
    .optional()
    .map(Option::flatten)
}

/// For the prompt about a Todo that is back and unchanged: what it waited for.
pub(super) fn waited_for(db: &Connection, todo: &BotTodo) -> rusqlite::Result<Option<String>> {
    db.prepare_cached("SELECT what FROM bot_todo_returns WHERE todo_id = ?1 AND returned_ms = ?2")?
        .query_row(params![todo.id, todo.updated_ms], |r| r.get(0))
        .optional()
}

/// Changes the words of a Todo and keeps the old ones. Without a change it shows the kept ones.
pub(super) fn edit(
    ctx: &Ctx<'_>,
    bot: &str,
    id: i64,
    title: Option<String>,
    detail: Option<String>,
    eta: Option<String>,
) -> Checked<Option<String>> {
    let db = ctx.db;
    let Some(before) = todos::one(db, bot, id)? else {
        return Ok(Ok(None));
    };
    if !matches!(before.source.as_str(), "user" | "bot") {
        return Ok(Err("Only your own todos can be edited, not those of a helper or another system.".into()));
    }
    if title.is_none() && detail.is_none() && eta.is_none() {
        return Ok(Ok(Some(earlier_texts(ctx, &before)?)));
    }
    todos::atomic(db, || {
        let after = match todos::patch(db, bot, id, TodoPatch { title, detail, eta, ..TodoPatch::default() }, ctx.now)? {
            Ok(Some(changed)) => changed.todo,
            Ok(None) => return Ok(Ok(None)),
            Err(why) => return Ok(Err(why)),
        };
        let mut said = Vec::new();
        for (field, old, new) in [
            ("title", Some(before.title), Some(after.title)),
            ("detail", before.detail, after.detail),
            ("eta", before.eta, after.eta),
        ] {
            if old == new {
                continue;
            }
            let old = old.unwrap_or_default();
            keep(db, id, field, &old, ctx.now)?;
            said.push(if old.is_empty() { field.to_owned() } else { format!("{field} (was: {old})") });
        }
        Ok(Ok(Some(if said.is_empty() {
            format!("#todo-{id} already says that.")
        } else {
            format!("Edited #todo-{id}: {}.", said.join("; "))
        })))
    })
}

/// Keeps a text that a change replaces. The first title always stays: it is what the Todo came from.
pub(super) fn keep(db: &Connection, id: i64, field: &str, old: &str, now: i64) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO bot_todo_edits(todo_id, field, old_text, at_ms) VALUES (?1, ?2, ?3, ?4)",
        params![id, field, old, now],
    )?;
    db.execute(
        "DELETE FROM bot_todo_edits WHERE todo_id = ?1
           AND id NOT IN (SELECT id FROM bot_todo_edits WHERE todo_id = ?1 ORDER BY id DESC LIMIT ?2)
           AND id IS NOT (SELECT min(id) FROM bot_todo_edits WHERE todo_id = ?1 AND field = 'title')",
        params![id, EDITS_KEPT],
    )?;
    Ok(())
}

fn earlier_texts(ctx: &Ctx<'_>, todo: &BotTodo) -> rusqlite::Result<String> {
    let mut text = format!("#todo-{} {}", todo.id, todo.title);
    let mut edits = ctx.db.prepare_cached(
        "SELECT field, old_text, at_ms FROM bot_todo_edits WHERE todo_id = ?1 ORDER BY id DESC",
    )?;
    let mut rows = edits.query([todo.id])?;
    let mut any = false;
    while let Some(row) = rows.next()? {
        let (field, old, at): (String, String, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
        let day = DateTime::from_timestamp_millis(at)
            .map(|at| at.with_timezone(&ctx.zone).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        let old = if old.is_empty() { "(empty)" } else { &old };
        text.push_str(&format!("\n- {field} until {day}: {old}"));
        any = true;
    }
    if !any {
        text.push_str("\nNo earlier texts. Change it with --title, --detail or --eta.");
    }
    Ok(text)
}

/// Keeps why a Todo was dismissed and says what was done, or that a reason is wanted.
pub(super) fn dismissed(ctx: &Ctx<'_>, id: i64, reason: Option<&str>) -> rusqlite::Result<String> {
    let reason = todos::collapse_line(reason.unwrap_or_default(), REASON_MAX_CHARS);
    if reason.is_empty() {
        return Ok(format!(
            "Dismissed #todo-{id}. A reason is wanted, so that it is clear later why: {} bot todo dismiss {id} REASON",
            ctx.cmd
        ));
    }
    ctx.db.execute(
        "INSERT OR REPLACE INTO bot_todo_dismissals(todo_id, reason, at_ms) VALUES (?1, ?2, ?3)",
        params![id, reason, ctx.now],
    )?;
    Ok(format!("Dismissed #todo-{id}: {reason}"))
}

/// One waiting Todo in a list: what for and until when.
pub(super) fn line(todo: &BotTodo, title: &str) -> String {
    match &todo.waiting {
        Some(wait) => format!("#todo-{} {title} — for: {}; next check {}", todo.id, wait.what, wait.next),
        None => format!("#todo-{} {title}", todo.id),
    }
}

/// The Todos of a bot dismissed in the last day, with the reason given for each.
pub(super) fn dismissed_lines(db: &Connection, bot: &str, now: i64) -> rusqlite::Result<Vec<String>> {
    db.prepare_cached(
        "SELECT t.id, t.title, d.reason FROM bot_todo_dismissals d
         JOIN bot_todos t ON t.id = d.todo_id AND t.status = 'dismissed'
         WHERE t.bot = ?1 AND d.at_ms >= ?2 ORDER BY d.at_ms DESC, t.id DESC LIMIT ?3",
    )?
    .query_map(params![bot, now - todos::DONE_WINDOW_MS, DISMISSED_SHOWN], |r| {
        Ok(format!("  #todo-{} {} — {}", r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    })?
    .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{Ask, Settings, desk, testing};
    use super::*;
    use crate::history::History;

    const MINUTE: i64 = 60_000;
    const DAY: i64 = 24 * 60 * MINUTE;
    /// 2031-05-01 00:00 UTC.
    const T0: i64 = 1_935_360_000_000;

    struct Bots {
        _dir: tempfile::TempDir,
        history: History,
        keys: HashMap<&'static str, String>,
        set: Settings,
    }

    impl Bots {
        fn new() -> Self {
            let (_dir, history) = testing::journal(&["Alpha", "Beta"]);
            let keys = [("Alpha", "a1"), ("Beta", "b1")]
                .map(|(name, address)| (name, testing::session(&history, name, address)))
                .into();
            history.db().unwrap().execute("UPDATE bots SET takes_initiative = 1", []).unwrap();
            // The daily cleanup prompt is not what these tests look at.
            for name in ["Alpha", "Beta"] {
                history.db().unwrap().execute(
                    "INSERT INTO bot_state(key, value) VALUES ('todo_cleanup_ms:' || ?1, ?2)",
                    params![testing::id_of(name), (T0 + 1_000 * DAY).to_string()],
                ).unwrap();
            }
            let set = Settings { timezone: "UTC".into(), ..Settings::default() };
            Self { _dir, history, keys, set }
        }

        fn ask(&self, at: i64, bot: &str, ask: Ask) -> Result<String, String> {
            testing::at(&self.history, at, &self.set, |ctx| desk::perform_for_test(ctx, &self.keys[bot], ask))
        }

        fn add(&self, bot: &str, title: &str, status: &str) -> i64 {
            let id = testing::id_of(bot);
            todos::create(&self.history.db().unwrap(), &id, title, status, "bot", None, T0).unwrap().unwrap().id
        }

        fn wait(&self, at: i64, bot: &str, id: i64, what: &str, next: &str) -> Result<String, String> {
            self.ask(at, bot, Ask::TodoWait { id, what: what.into(), next: next.into(), on: None })
        }

        fn todo(&self, bot: &str, id: i64) -> BotTodo {
            todos::one(&self.history.db().unwrap(), &testing::id_of(bot), id).unwrap().unwrap()
        }

        fn tick(&self, at: i64) -> usize {
            testing::at(&self.history, at, &self.set, todos::advance)
        }

        /// State and text of everything meant for a bot.
        fn outbox(&self) -> Vec<(i64, String, String)> {
            let db = self.history.db().unwrap();
            let mut rows = db.prepare("SELECT id, state, text FROM bot_outbox ORDER BY id").unwrap();
            rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
        }

        fn sql(&self, sql: &str) {
            self.history.db().unwrap().execute_batch(sql).unwrap();
        }
    }

    #[test]
    fn waiting_todos_stay_quiet_and_come_back_once_in_one_notice() {
        let bots = Bots::new();
        let answer = bots.add("Alpha", "Order the seeds", "queued");
        let parcel = bots.add("Alpha", "Unpack the lamp", "in_progress");
        let handled = bots.add("Alpha", "Paint the fence", "queued");
        assert_eq!(
            bots.wait(T0, "Alpha", answer, "Alice's choice of seeds", "2031-05-04").unwrap(),
            format!("#todo-{answer} waits for: Alice's choice of seeds. You get it back on 2031-05-04.")
        );
        bots.wait(T0, "Alpha", parcel, "the parcel", "2031-05-04T00:00").unwrap();
        bots.wait(T0, "Alpha", handled, "dry weather", "2031-05-04").unwrap();
        let todo = bots.todo("Alpha", parcel);
        assert_eq!(todo.status, WAITING);
        assert!(!todos::actionable(&todo));
        assert_eq!(todo.waiting.unwrap().next_ms, T0 + 3 * DAY);

        // Nothing is said about them before the date, not even after a request to look.
        testing::at(&bots.history, T0, &bots.set, |ctx| todos::user_wake(ctx, &testing::id_of("Alpha")));
        for at in [T0 + 5 * MINUTE, T0 + DAY, T0 + 3 * DAY - 1] {
            assert_eq!(bots.tick(at), 0);
        }
        assert_eq!(bots.outbox(), []);

        // On the date all of them are in one notice that does not wake the bot.
        let due = T0 + 3 * DAY;
        assert_eq!(bots.tick(due), 0);
        let sent = bots.outbox();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].1, "deferred");
        assert!(sent[0].2.contains(&format!(
            "- #todo-{answer} Order the seeds — waited for: Alice's choice of seeds; the check date 2031-05-04 has come"
        )), "{}", sent[0].2);
        assert!(sent[0].2.contains(&format!("#todo-{parcel} ")) && sent[0].2.contains(&format!("#todo-{handled} ")));
        assert_eq!(bots.todo("Alpha", answer).status, "queued");

        // One the bot deals with before it reads the notice is taken out; the others are not sent again.
        bots.ask(due + MINUTE, "Alpha", Ask::TodoDone { id: handled }).unwrap();
        for at in [due + 2 * MINUTE, due + 120 * MINUTE] {
            assert_eq!(bots.tick(at), 0);
        }
        let sent = bots.outbox();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(!sent[0].2.contains(&format!("#todo-{handled} ")), "{}", sent[0].2);

        // The notice stands for the first nudge, so the next one is due a quarter of an hour later.
        let read = due + 180 * MINUTE;
        bots.sql(&format!("UPDATE bot_outbox SET state = 'typed', typed_ms = {read}"));
        assert_eq!(bots.tick(read + 14 * MINUTE), 0);
        assert_eq!(bots.tick(read + 16 * MINUTE), 1);
        let sent = bots.outbox();
        assert_eq!(sent.len(), 2, "one nudge, not one for each: {sent:?}");
        assert!(sent[1].2.contains(&format!("Continue #todo-{answer} ")));
        assert!(sent[1].2.contains("It waited for: Alice's choice of seeds"));
    }

    #[test]
    fn a_notice_whose_todos_are_all_dealt_with_is_dropped() {
        let bots = Bots::new();
        let id = bots.add("Alpha", "Order the seeds", "queued");
        bots.wait(T0, "Alpha", id, "Alice", "2031-05-02").unwrap();
        bots.tick(T0 + DAY);
        bots.wait(T0 + DAY + 1, "Alpha", id, "Alice, who asked for more time", "2031-05-03").unwrap();
        bots.tick(T0 + DAY + MINUTE);
        assert_eq!(bots.outbox()[0].1, "dropped");
        assert_eq!(bots.todo("Alpha", id).status, WAITING);
        bots.tick(T0 + 2 * DAY);
        let sent = bots.outbox();
        assert_eq!((sent.len(), sent[1].1.as_str()), (2, "deferred"));
    }

    #[test]
    fn a_sleeping_bot_keeps_its_waits_until_it_is_awake() {
        let bots = Bots::new();
        let id = bots.add("Beta", "Water the plants", "queued");
        bots.wait(T0, "Beta", id, "the new can", "2031-05-02").unwrap();
        bots.sql("UPDATE bots SET sleeping = 1 WHERE id = 'beta-id'");
        bots.tick(T0 + 2 * DAY);
        assert_eq!((bots.todo("Beta", id).status.as_str(), bots.outbox().len()), (WAITING, 0));
        bots.sql("UPDATE bots SET sleeping = 0 WHERE id = 'beta-id'");
        bots.tick(T0 + 2 * DAY + MINUTE);
        assert_eq!((bots.todo("Beta", id).status.as_str(), bots.outbox().len()), ("queued", 1));
    }

    #[test]
    fn a_wait_for_another_todo_ends_when_that_one_is_finished() {
        let bots = Bots::new();
        let first = bots.add("Beta", "Build the shed", "in_progress");
        let next = bots.add("Alpha", "Move the tools in", "queued");
        let said = bots.wait(T0, "Alpha", next, &format!("#todo-{first}, the shed"), "2031-06-01").unwrap();
        assert!(said.ends_with(&format!("or when #todo-{first} is finished.")), "{said}");
        // A number further on is only part of the words.
        let other = bots.add("Alpha", "Ask about colours", "queued");
        bots.wait(T0, "Alpha", other, &format!("Alice, about #todo-{first}"), "2031-06-01").unwrap();
        bots.tick(T0 + DAY);
        assert_eq!(bots.todo("Alpha", next).status, WAITING);
        bots.ask(T0 + DAY, "Beta", Ask::TodoDone { id: first }).unwrap();
        bots.tick(T0 + DAY + MINUTE);
        assert_eq!(bots.todo("Alpha", next).status, "queued");
        assert_eq!(bots.todo("Alpha", other).status, WAITING);
        let sent = bots.outbox();
        assert!(sent.iter().any(|(_, state, text)| state == "deferred"
            && text.contains(&format!("waited for: #todo-{first}, the shed; #todo-{first} is finished"))), "{sent:?}");
    }

    #[test]
    fn start_done_and_dismiss_end_a_wait_and_starting_keeps_the_detail() {
        let bots = Bots::new();
        for (ask, status) in [
            (Ask::TodoStart { id: 0, force: false }, "in_progress"),
            (Ask::TodoDone { id: 0 }, "done"),
            (Ask::TodoDismiss { id: 0, reason: None }, "dismissed"),
        ] {
            let id = bots.add("Alpha", "Order the seeds", "queued");
            bots.sql(&format!("UPDATE bot_todos SET detail = 'Shop on the corner' WHERE id = {id}"));
            bots.wait(T0, "Alpha", id, "Alice", "2031-05-04").unwrap();
            assert_eq!(bots.todo("Alpha", id).detail.as_deref(), Some("Shop on the corner"));
            let ask = match ask {
                Ask::TodoStart { force, .. } => Ask::TodoStart { id, force },
                Ask::TodoDone { .. } => Ask::TodoDone { id },
                _ => Ask::TodoDismiss { id, reason: None },
            };
            bots.ask(T0 + MINUTE, "Alpha", ask).unwrap();
            let todo = bots.todo("Alpha", id);
            assert_eq!((todo.status.as_str(), todo.waiting.is_none()), (status, true));
            if status == "in_progress" {
                assert_eq!(todo.detail.as_deref(), Some("Shop on the corner"));
                bots.ask(T0 + 2 * MINUTE, "Alpha", Ask::TodoDone { id }).unwrap();
            }
        }
        bots.tick(T0 + 5 * DAY);
        assert_eq!(bots.outbox(), []);
    }

    #[test]
    fn a_wait_needs_a_reason_a_later_date_and_an_open_todo_of_the_bot() {
        let bots = Bots::new();
        let id = bots.add("Alpha", "Order the seeds", "queued");
        let done = bots.add("Alpha", "Old one", "queued");
        bots.ask(T0, "Alpha", Ask::TodoDone { id: done }).unwrap();
        for (todo, what, next, why) in [
            (id, " ", "2031-05-04", "Say what"),
            (id, "Alice", "soon", "YYYY-MM-DD"),
            (id, "Alice", "", "YYYY-MM-DD"),
            (id, "Alice", "2031-05-01", "future"),
            (id, "Alice", "2020-01-01T10:00", "future"),
            (id, &format!("#todo-{id}"), "2031-05-04", "itself"),
            (id, "#todo-9999", "2031-05-04", "no #todo-9999"),
            (id, &format!("#todo-{done}"), "2031-05-04", "already closed"),
            (done, "Alice", "2031-05-04", "is done"),
            (9_999, "Alice", "2031-05-04", "no todo #9999"),
        ] {
            let refused = bots.wait(T0, "Alpha", todo, what, next).unwrap_err();
            assert!(refused.contains(why), "{what} {next}: {refused}");
        }
        assert!(bots.wait(T0, "Beta", id, "Alice", "2031-05-04").is_err(), "not its own todo");
        assert_eq!(bots.todo("Alpha", id).status, "queued");
        // Times are the person's: summer time in Warsaw is two hours ahead of UTC.
        let warsaw = chrono_tz::Europe::Warsaw;
        assert_eq!(next_check("2031-05-04", warsaw, T0), Ok(("2031-05-04".into(), T0 + 3 * DAY - 120 * MINUTE)));
        assert_eq!(
            next_check("2031-05-04T09:30:00Z", warsaw, T0),
            Ok(("2031-05-04 11:30".into(), T0 + 3 * DAY + 570 * MINUTE))
        );
        // 2:30 does not exist on the day the clocks go forward.
        assert_eq!(next_check("2032-03-28 02:30", warsaw, T0), next_check("2032-03-28 03:30", warsaw, T0)
            .map(|(_, at)| ("2032-03-28 02:30".into(), at)));
    }

    #[test]
    fn an_edit_keeps_the_old_texts_and_the_wait() {
        let bots = Bots::new();
        let id = bots.add("Alpha", "Order seeds", "queued");
        bots.wait(T0, "Alpha", id, "Alice", "2031-05-04").unwrap();
        let edit = |title: Option<&str>, detail: Option<&str>, eta: Option<&str>| {
            let own = |text: Option<&str>| text.map(str::to_owned);
            bots.ask(T0 + MINUTE, "Alpha", Ask::TodoEdit { id, title: own(title), detail: own(detail), eta: own(eta) })
        };
        assert_eq!(
            edit(Some("Order twelve seeds"), Some("Corner shop"), None).unwrap(),
            format!("Edited #todo-{id}: title (was: Order seeds); detail.")
        );
        assert_eq!(edit(None, None, Some("2h")).unwrap(), format!("Edited #todo-{id}: eta."));
        assert_eq!(edit(None, None, Some("2h")).unwrap(), format!("#todo-{id} already says that."));
        assert!(edit(Some(" "), Some("Lost"), None).is_err());
        let todo = bots.todo("Alpha", id);
        assert_eq!((todo.title.as_str(), todo.detail.as_deref()), ("Order twelve seeds", Some("Corner shop")));
        assert_eq!((todo.eta.as_deref(), todo.status.as_str()), (Some("2h"), WAITING));
        let earlier = edit(None, None, None).unwrap();
        assert!(earlier.contains("- title until 2031-05-01 00:01: Order seeds"), "{earlier}");
        for round in 0..15 {
            edit(Some(&format!("Title {round}")), None, None).unwrap();
        }
        let earlier = edit(None, None, None).unwrap();
        assert_eq!(earlier.lines().count(), 2 + EDITS_KEPT as usize, "the newest ones and the first title: {earlier}");
        let other = Ask::TodoEdit { id, title: Some("Mine".into()), detail: None, eta: None };
        assert!(bots.ask(T0, "Beta", other).is_err(), "not its own todo");
    }

    #[test]
    fn a_dismissal_keeps_its_reason_or_asks_for_one() {
        let bots = Bots::new();
        let now = crate::history::now();
        let id = bots.add("Alpha", "Order the seeds", "queued");
        let dismiss = |reason: Option<&str>| {
            bots.ask(now, "Alpha", Ask::TodoDismiss { id, reason: reason.map(str::to_owned) }).unwrap()
        };
        let said = dismiss(None);
        assert!(said.contains("A reason is wanted") && said.contains(&format!("todo dismiss {id} REASON")), "{said}");
        assert_eq!(bots.todo("Alpha", id).status, "dismissed");
        assert_eq!(bots.todo("Alpha", id).dismiss_reason, None);
        // It can be given afterwards.
        assert_eq!(dismiss(Some("Alice bought them")), format!("Dismissed #todo-{id}: Alice bought them"));
        assert_eq!(bots.todo("Alpha", id).dismiss_reason.as_deref(), Some("Alice bought them"));
        let list = bots.ask(now, "Alpha", Ask::TodoList).unwrap();
        assert_eq!(
            list,
            format!("No open todos.\nDismissed in the last 24 h:\n  #todo-{id} Order the seeds — Alice bought them")
        );
        bots.ask(now, "Alpha", Ask::TodoStart { id, force: false }).unwrap();
        assert_eq!(bots.todo("Alpha", id).dismiss_reason, None);
        assert!(!bots.ask(now, "Alpha", Ask::TodoList).unwrap().contains("Alice bought them"));
    }

    #[test]
    fn every_list_shows_waiting_todos_apart_from_open_work() {
        let bots = Bots::new();
        let open = bots.add("Alpha", "Rake the leaves", "in_progress");
        let id = bots.add("Alpha", "Order the seeds", "queued");
        bots.wait(T0, "Alpha", id, "Alice's choice", "2031-05-04T09:00").unwrap();
        let line = format!("#todo-{id} Order the seeds — for: Alice's choice; next check 2031-05-04 09:00");
        let group = format!("Waiting (1), not open work:\n  {line}");
        assert_eq!(
            bots.ask(T0, "Alpha", Ask::TodoList).unwrap(),
            format!("#todo-{open} [in_progress] Rake the leaves\n{group}")
        );
        let db = bots.history.db().unwrap();
        let bot = testing::id_of("Alpha");
        for text in [
            notes::todo_context(&db, &bot).unwrap(),
            super::super::todo_autotrack::format_open_todos_for_boot(&db, &bot, T0, 1_200).unwrap(),
        ] {
            let (work, waiting) = text.split_once("\nWaiting (1), not open work:\n- ").expect(&text);
            assert_eq!(waiting, line);
            assert!(work.contains("Rake the leaves") && !work.contains("Order the seeds"), "{text}");
        }

        // The apps get the state, what for and until when, after the open work.
        let fleet = todos::collect_fleet(&db, T0).unwrap();
        assert_eq!(fleet.iter().map(|t| t.id).collect::<Vec<_>>(), [open, id]);
        let json = serde_json::to_value(&fleet[1]).unwrap();
        assert_eq!(json["status"], "waiting");
        assert_eq!(json["waiting"]["for"], "Alice's choice");
        assert_eq!(json["waiting"]["next"], "2031-05-04 09:00");
        assert_eq!(json["waiting"]["next_ms"], T0 + 3 * DAY + 540 * MINUTE);
        assert_eq!(todos::open(&db, &bot, false, 200).unwrap().last().unwrap().status, "waiting");

        drop(db);
        bots.ask(T0, "Alpha", Ask::TodoDone { id: open }).unwrap();
        assert_eq!(bots.ask(T0, "Alpha", Ask::TodoList).unwrap(), format!("No open todos.\n{group}"));
        let db = bots.history.db().unwrap();
        let boot = super::super::todo_autotrack::format_open_todos_for_boot(&db, &bot, T0, 1_200).unwrap();
        assert!(boot.starts_with("[Open Todos from DB] No open work.\nWaiting (1)"), "{boot}");
    }

    #[test]
    fn the_previous_server_sees_a_waiting_todo_as_queued() {
        let bots = Bots::new();
        let id = bots.add("Alpha", "Order the seeds", "in_progress");
        let started = bots.add("Alpha", "Rake the leaves", "queued");
        for id in [id, started] {
            bots.wait(T0, "Alpha", id, "Alice", "2031-05-04").unwrap();
        }
        let db = bots.history.db().unwrap();
        let stored = |id: i64| -> String {
            db.query_row("SELECT status FROM bot_todos WHERE id = ?1", [id], |r| r.get(0)).unwrap()
        };
        assert_eq!(stored(id), "queued");
        let version = |db: &Connection| -> i64 { db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap() };
        let before = version(&db);
        // What that server does knows nothing of waits; back on this one, the started one does not wait.
        db.execute("UPDATE bot_todos SET status = 'in_progress' WHERE id = ?1", [started]).unwrap();
        drop(db);
        // Closed first: one server at a time has the folder.
        let Bots { _dir: dir, history, .. } = bots;
        let folder = history.file().parent().unwrap().to_owned();
        drop(history);
        let again = History::open_at(&folder).unwrap();
        let db = again.db().unwrap();
        assert_eq!(version(&db), before);
        db.execute("UPDATE bot_todos SET status = 'queued' WHERE id = ?1", [started]).unwrap();
        let bot = testing::id_of("Alpha");
        assert_eq!(todos::one(&db, &bot, id).unwrap().unwrap().status, WAITING);
        assert_eq!(todos::one(&db, &bot, started).unwrap().unwrap().status, "queued");
        drop(dir);
    }
}
