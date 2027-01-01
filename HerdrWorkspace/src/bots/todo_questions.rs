//! Questions, in both directions.
//!
//! 1. A short question of the person that is answered closes its Todo after ten quiet minutes. The rule is narrow
//!    on purpose: whatever hints at more work keeps the Todo open. Opening it again is the undo, and a new message on
//!    the same subject does it too. The rule never closes the same Todo twice.
//! 2. A bot has at most `OPEN_QUESTIONS_MAX` open questions for the person. Todos that wait for the same answer share
//!    one question. Nothing is closed or hidden over the limit: a new question is refused with the open ones listed,
//!    and the cleanup prompt asks the bot to merge.

use super::{Ctx, todo_autotrack, todos};
use rusqlite::{Connection, OptionalExtension, params};

const QUIET_MS: i64 = 10 * 60_000;
const REOPEN_WINDOW_MS: i64 = 48 * 60 * 60_000;
const QUICK_QUESTION: &str = "quick_question";
const QUESTION_MAX_CHARS: usize = 200;
const QUESTION_MAX_LINES: usize = 3;
/// More replies than this to one message are a piece of work, not an answer.
const REPLIES_MAX: usize = 5;

pub(super) const OPEN_QUESTIONS_MAX: usize = 5;
const QUESTIONS_SHOWN: usize = 10;
const TODOS_SHOWN: usize = 6;
pub(super) const WAIT_KINDS: [&str; 6] = ["person", "bot", "release", "todo", "date", "event"];

// ---- 1. Answered questions ----

/// Words that ask for work where a question mark alone would not show it.
const REQUEST_LEADS: &[&str] = &[
    "can you", "could you", "would you", "will you", "please", "pls", "i want", "i need", "let s", "możesz", "mozesz",
    "mógłbyś", "moglbys", "mogłabyś", "moglabys", "proszę", "prosze", "zrobisz", "chcę", "chce", "potrzebuję", "potrzebuje",
];
/// Words that may stand before the verb of an order.
const CLAUSE_FILLERS: &[&str] = &["ok", "okay", "hey", "hi", "so", "now", "just", "hej", "dobra", "no", "teraz"];
/// Words after which a new clause starts.
const CLAUSE_JOINTS: &[&str] = &["and", "then", "to", "also", "or", "i", "oraz", "potem", "lub", "albo"];

/// Whether a message is only a short question. Orders put as questions ("can you fix it?") are work.
fn is_quick_question(raw: &str) -> bool {
    let text = raw.trim();
    if text.chars().count() > QUESTION_MAX_CHARS
        || text.lines().filter(|line| !line.trim().is_empty()).count() > QUESTION_MAX_LINES
        || !text.trim_end_matches(['"', '”', '\'', ')', '*', ' ']).ends_with('?')
    {
        return false;
    }
    let words = format!(" {} ", todo_autotrack::normalize_short_phrase(text));
    if REQUEST_LEADS.iter().any(|lead| words.contains(&format!(" {lead} "))) {
        return false;
    }
    !text.split(['.', '!', '?', ';', ':', ',', '\n', '-', '–', '—']).any(|clause| {
        let clause = todo_autotrack::normalize_short_phrase(clause);
        let mut starts = true;
        clause.split_whitespace().any(|word| {
            if starts && todo_autotrack::SHORT_TASK_VERBS.contains(&word) {
                return true;
            }
            starts = CLAUSE_JOINTS.contains(&word) || (starts && CLAUSE_FILLERS.contains(&word));
            false
        })
    })
}

/// The words of a reply without code, quotes and links.
fn spoken(reply: &str) -> String {
    let mut fenced = false;
    let mut said = String::new();
    for line in reply.lines() {
        let line = line.trim();
        // A line with more backticks after the first ones is a code span ("```a ? b```"), not the start of a block.
        let fence = line.starts_with("```") && (fenced || !line.trim_start_matches('`').contains('`'));
        if fence {
            fenced = !fenced;
        } else if !fenced && !line.starts_with('>') {
            // Every second part stands between backticks.
            for part in line.split('`').step_by(2) {
                said.push_str(part);
                said.push(' ');
            }
            said.push('\n');
        }
    }
    said
}

/// Whether a reply asks the person something, so that the next word is theirs.
fn asks_back(reply: &str) -> bool {
    const ASKS: &[&str] = &[
        "let me know which", "let me know whether", "let me know what", "let me know how", "tell me which", "tell me whether",
        "tell me what", "your call", "up to you", "daj znać, czy", "daj znać czy", "daj znać, któr", "daj znać któr",
        "powiedz, czy", "powiedz czy", "powiedz, któr", "powiedz któr", "twoja decyzja", "wybierz",
    ];
    let said = spoken(reply);
    let lower = said.to_lowercase();
    // A question mark inside a link has more of the link after it.
    said.char_indices().any(|(at, c)| c == '?' && !said[at + 1..].starts_with(|next: char| next.is_alphanumeric() || next == '&'))
        || ASKS.iter().any(|ask| lower.contains(ask))
}

/// Whether a reply says that there is more to come.
fn promises_more(reply: &str) -> bool {
    const PROMISES: &[&str] = &[
        "i'll ", "i will ", "i'm going to", "i am going to", "we'll ", "we will ", "working on", "still running", "in progress",
        "will report", "back to you", "as soon as", "once it ", "not done yet", "started a helper", "helper is",
        "zrobię", "sprawdzę", "wrócę", "dam znać", "dam ci znać", "zajmę się", "pracuję nad", "w toku", "jeszcze trwa",
        "za chwilę", "napiszę", "przygotuję", "poprawię", "dokończę", "uruchomiłem", "uruchomiłam", "zleciłem", "zleciłam",
    ];
    let lower = spoken(reply).to_lowercase().replace('’', "'");
    PROMISES.iter().any(|promise| lower.contains(promise))
}

struct Candidate {
    id: i64,
    bot: String,
    agent: String,
    task: i64,
    /// Also the last change: only untouched Todos are candidates.
    created_ms: i64,
    detail: Option<String>,
    message: String,
}

/// Closes the Todos of short questions that are answered, `QUIET_MS` after the last word. Only a Todo nobody touched
/// since the message is looked at: a new title, a detail, an ETA or a follow-up means that it is work.
pub(super) fn close_answered(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    let db = ctx.db;
    let candidates: Vec<Candidate> = db
        .prepare_cached(
            "SELECT t.id, t.bot, b.agent_name, j.id, t.created_ms, t.detail, j.text
             FROM bots b JOIN bot_todos t ON t.bot = b.id AND t.status = 'in_progress'
             JOIN journal j ON j.id = CAST(substr(t.external_ref, 9) AS INTEGER) AND j.kind = 'task' AND j.state = 'sent'
             WHERE b.removed_ms IS NULL AND t.source = 'bot' AND t.external_ref GLOB 'journal:[0-9]*'
               AND t.created_ms = t.updated_ms AND t.created_ms <= ?1 AND t.eta IS NULL AND t.parent_id IS NULL
               AND j.agent = b.agent_name
               AND NOT EXISTS (SELECT 1 FROM bot_todo_auto_closures c WHERE c.todo_id = t.id)
               AND NOT EXISTS (SELECT 1 FROM bot_todo_edits e WHERE e.todo_id = t.id)
               AND NOT EXISTS (SELECT 1 FROM bot_todos s WHERE s.bot = t.bot AND s.parent_id = t.id)
               AND NOT EXISTS (SELECT 1 FROM bot_todo_deps d WHERE d.todo_id = t.id)
               AND NOT EXISTS (SELECT 1 FROM bot_todo_deps d WHERE d.depends_on_id = t.id)",
        )?
        .query_map([ctx.now - QUIET_MS], |r| {
            Ok(Candidate {
                id: r.get(0)?,
                bot: r.get(1)?,
                agent: r.get(2)?,
                task: r.get(3)?,
                created_ms: r.get(4)?,
                detail: r.get(5)?,
                message: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut closed = 0;
    for candidate in candidates {
        let message = todo_autotrack::strip_tracking_tags(candidate.message.clone());
        if !is_quick_question(todo_autotrack::strip_message_tag(&message)) {
            continue;
        }
        let Some(reply) = final_answer(ctx, &candidate)? else {
            continue;
        };
        if has_open_ends(ctx, &candidate)? {
            continue;
        }
        let evidence = format!(
            "Closed by itself: a short question, answered (reply {reply}), then {} quiet minutes. Open it again if there is more to do.",
            QUIET_MS / 60_000
        );
        closed += usize::from(close(db, &candidate, &evidence, ctx.now)?);
    }
    Ok(closed)
}

/// Closes the Todo and records it, both or neither. Whoever changed the Todo since it was read wins: then nothing is
/// written.
fn close(db: &Connection, todo: &Candidate, evidence: &str, now: i64) -> rusqlite::Result<bool> {
    let closed = todos::atomic(db, || {
        // The write comes first, so that it takes the lock. `detail` is compared as well, because the undo needs it.
        let updated = db.execute(
            "UPDATE bot_todos SET status = 'done', detail = ?2, updated_ms = ?3, completed_ms = ?3
             WHERE id = ?1 AND status = 'in_progress' AND updated_ms = ?4 AND detail IS ?5",
            params![todo.id, evidence, now, todo.created_ms, todo.detail],
        )?;
        if updated == 1 {
            db.execute(
                "INSERT INTO bot_todo_auto_closures(todo_id, rule, evidence, prev_detail, closed_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![todo.id, QUICK_QUESTION, evidence, todo.detail, now],
            )?;
        }
        Ok(Ok(updated == 1))
    })?;
    Ok(closed.unwrap_or(false))
}

/// The last reply, if the message is answered, the chat has been quiet since, and no reply leaves anything open.
fn final_answer(ctx: &Ctx<'_>, todo: &Candidate) -> rusqlite::Result<Option<i64>> {
    let db = ctx.db;
    // Exactly this message has an answer, as in `todos::person_requests`.
    let answered: bool = db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id = ?1)
                 OR EXISTS (SELECT 1 FROM task_reply_receipts WHERE task = ?1)
                 OR EXISTS (SELECT 1 FROM journal WHERE answers_task = ?1 AND kind = 'reply' AND state = 'received')",
        )?
        .query_row([todo.task], |r| r.get(0))?;
    if !answered {
        return Ok(None);
    }
    // A later message of the person belongs to the talk. What SwarmHub sent itself does not count, but it must have
    // its reply as well: the last entry is always a reply.
    let person_wrote: bool = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM journal WHERE agent = ?1 AND id > ?2 AND kind = 'task'
                 AND task_origin IS NOT 'system' AND state != 'not_sent')",
        )?
        .query_row(params![todo.agent, todo.task], |r| r.get(0))?;
    let last: Option<(String, i64)> = db
        .prepare_cached(
            "SELECT kind, at_ms FROM journal WHERE agent = ?1 AND kind IN ('task', 'reply') AND state != 'not_sent'
             ORDER BY id DESC LIMIT 1",
        )?
        .query_row([&todo.agent], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    if person_wrote || !last.is_some_and(|(kind, at)| kind == "reply" && ctx.now - at >= QUIET_MS) {
        return Ok(None);
    }
    let replies: Vec<(i64, String)> = db
        .prepare_cached(
            "SELECT id, text FROM journal WHERE agent = ?1 AND id > ?2 AND kind = 'reply' AND detail IS NOT 'fast_desk'
             ORDER BY id LIMIT ?3",
        )?
        .query_map(params![todo.agent, todo.task, REPLIES_MAX as i64 + 1], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let settled = replies.len() <= REPLIES_MAX
        && replies.iter().all(|(_, text)| {
            !text.trim().is_empty()
                && !asks_back(text)
                && !promises_more(text)
                && todo_autotrack::answer_reports_open_issue(text).is_none()
        });
    Ok(replies.last().map(|(id, _)| *id).filter(|_| settled))
}

/// Whether the bot has anything open that may belong to the question. Cards, drafts and whatever is on its way count
/// without a look at what they are about; the rest counts if it is newer than the question or names its Todo.
fn has_open_ends(ctx: &Ctx<'_>, todo: &Candidate) -> rusqlite::Result<bool> {
    let db = ctx.db;
    let open: bool = db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM bot_cards WHERE bot = ?1 AND state = 'open')
                 OR EXISTS (SELECT 1 FROM person_pending WHERE bot = ?1 AND state IN ('pending', 'delivering'))
                 OR EXISTS (SELECT 1 FROM bot_outbox WHERE bot = ?1 AND state IN ('pending', 'typing'))
                 OR EXISTS (SELECT 1 FROM bot_todos WHERE bot = ?1 AND source = 'helper'
                                AND (created_ms >= ?2 OR status IN ('queued', 'in_progress')))
                 OR EXISTS (SELECT 1 FROM helpers h JOIN journal j ON j.id = h.launch
                            WHERE h.launch > ?3 AND j.parent_bot_id = ?1)
                 OR EXISTS (SELECT 1 FROM bot_promises WHERE bot = ?1 AND state IN ('open', 'raised', 'overdue')
                                AND created_ms >= ?2)
                 OR EXISTS (SELECT 1 FROM bot_checkins WHERE bot = ?1 AND state = 'planned' AND enabled = 1
                                AND created_ms >= ?2)
                 OR EXISTS (SELECT 1 FROM bot_goals WHERE bot = ?1 AND state IN ('queued', 'running', 'waiting')
                                AND created_ms >= ?2)
                 OR EXISTS (SELECT 1 FROM bot_messages WHERE sender = ?1 AND kind IN ('handoff', 'ask')
                                AND state IN ('open', 'accepted') AND sent_ms >= ?2)
                 OR EXISTS (SELECT 1 FROM bot_board_waits WHERE bot = ?1 AND active = 1 AND created_ms >= ?2)",
        )?
        .query_row(params![todo.bot, todo.created_ms, todo.task], |r| r.get(0))?;
    if open || !crate::background_commands::of_bot(db, &todo.bot)?.is_empty() {
        return Ok(true);
    }
    match todos::one(db, &todo.bot, todo.id)? {
        Some(todo) => todos::is_waiting_in_progress(db, &todo, ctx.now),
        None => Ok(true),
    }
}

/// An open status undoes a closure: the old detail comes back, and the closure stays on record as undone.
pub(super) fn status_changed(db: &Connection, id: i64, status: &str) -> rusqlite::Result<()> {
    if matches!(status, "done" | "dismissed") {
        return Ok(());
    }
    db.execute(
        "UPDATE bot_todos SET detail = (SELECT prev_detail FROM bot_todo_auto_closures WHERE todo_id = ?1)
         WHERE id = ?1 AND detail IS NULL
           AND EXISTS (SELECT 1 FROM bot_todo_auto_closures WHERE todo_id = ?1 AND undone_ms IS NULL)",
        [id],
    )?;
    db.execute(
        "UPDATE bot_todo_auto_closures SET undone_ms = (SELECT updated_ms FROM bot_todos WHERE id = ?1)
         WHERE todo_id = ?1 AND undone_ms IS NULL",
        [id],
    )?;
    Ok(())
}

/// When a rule closed the Todo, unless that was undone. The apps offer the undo for it.
pub(super) fn closed_ms(db: &Connection, id: i64) -> rusqlite::Result<Option<i64>> {
    db.prepare_cached("SELECT closed_ms FROM bot_todo_auto_closures WHERE todo_id = ?1 AND undone_ms IS NULL")?
        .query_row([id], |r| r.get(0))
        .optional()
}

/// Whether the Todo closed by itself and was opened again.
pub(super) fn was_undone(db: &Connection, id: i64) -> rusqlite::Result<bool> {
    db.prepare_cached("SELECT EXISTS(SELECT 1 FROM bot_todo_auto_closures WHERE todo_id = ?1 AND undone_ms IS NOT NULL)")?
        .query_row([id], |r| r.get(0))
}

/// Opens the Todo that closed by itself in the last two days and that a new message is clearly about.
pub(super) fn reopen_for(db: &Connection, bot: &str, message: &str, now: i64) -> rusqlite::Result<Option<i64>> {
    let ids: Vec<i64> = db
        .prepare_cached(
            "SELECT c.todo_id FROM bot_todo_auto_closures c JOIN bot_todos t ON t.id = c.todo_id
             WHERE t.bot = ?1 AND t.status = 'done' AND c.undone_ms IS NULL AND c.closed_ms > ?2
             ORDER BY c.closed_ms DESC, c.todo_id DESC LIMIT 25",
        )?
        .query_map(params![bot, now - REOPEN_WINDOW_MS], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut closed = Vec::new();
    for id in ids {
        closed.extend(todos::one(db, bot, id)?);
    }
    let Some(id) = todo_autotrack::subject_of(message, &closed.iter().collect::<Vec<_>>()) else {
        return Ok(None);
    };
    Ok(todos::transition(db, bot, id, "in_progress", None, None, now)?.ok().flatten().map(|todo| todo.id))
}

// ---- 2. Questions for the person ----

/// One thing the person has to answer, and the Todos that wait for it.
struct Question {
    words: String,
    todos: Vec<i64>,
    since_ms: i64,
    /// Whether a choice card asks it. The card stays open whatever the Todos wait for.
    from_card: bool,
}

/// Whether the words of a wait ask the person for something. A bot says so itself with `on`; this is for waits
/// without it. Names are not known here, so only words about a decision count.
fn asks_person(what: &str) -> bool {
    const WORDS: &[&str] = &[
        "the person", "person's", "the owner", "the user", "approval", "permission", "decision", "go-ahead", "go ahead", "sign-off",
        "zgod", "decyzj", "akcept", "pozwoleni", "zatwierdz",
    ];
    let lower = what.to_lowercase().replace('’', "'");
    WORDS.iter().any(|word| lower.contains(word))
}

/// Same words, or the same numbered message or question (`#123`; `#todo-123` is no such number).
fn same_question(a: &str, b: &str) -> bool {
    let words = |text: &str| todo_autotrack::normalize_short_phrase(text);
    let (wa, wb) = (words(a), words(b));
    // Only signs or emoji leave no words, and then nothing says that they mean the same.
    (!wa.is_empty() && wa == wb)
        || !todo_autotrack::extract_numeric_refs(a).is_disjoint(&todo_autotrack::extract_numeric_refs(b))
}

/// The open questions of a bot: its choice cards and the waits for the person. Those that hold up the most Todos come
/// first, then the oldest.
fn open_questions(db: &Connection, bot: &str) -> rusqlite::Result<Vec<Question>> {
    let mut found: Vec<Question> = db
        .prepare_cached(
            "SELECT question, posted_ms FROM bot_cards WHERE bot = ?1 AND state = 'open' AND kind = 'choice'
             ORDER BY posted_ms, id",
        )?
        .query_map([bot], |r| {
            Ok(Question { words: r.get(0)?, todos: Vec::new(), since_ms: r.get(1)?, from_card: true })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let waits: Vec<(i64, String, i64, Option<String>, bool)> = db
        .prepare_cached(
            "SELECT w.todo_id, w.what, w.since_ms, k.kind, w.on_todo IS NOT NULL
             FROM bot_todo_waits w JOIN bot_todos t ON t.id = w.todo_id AND t.status = 'queued'
             LEFT JOIN bot_todo_wait_targets k ON k.todo_id = w.todo_id AND k.since_ms = w.since_ms
             WHERE t.bot = ?1 ORDER BY w.since_ms, w.todo_id",
        )?
        .query_map([bot], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, words, since_ms, kind, on_todo) in waits {
        if !is_for_person(kind.as_deref(), on_todo, &words) {
            continue;
        }
        match found.iter_mut().find(|question| same_question(&question.words, &words)) {
            Some(question) => question.todos.push(id),
            None => found.push(Question { words, todos: vec![id], since_ms, from_card: false }),
        }
    }
    found.sort_by_key(|question| (std::cmp::Reverse(question.todos.len()), question.since_ms));
    Ok(found)
}

fn is_for_person(kind: Option<&str>, on_todo: bool, what: &str) -> bool {
    kind.map_or_else(|| !on_todo && asks_person(what), |kind| kind == "person")
}

fn listed(questions: &[Question]) -> String {
    let mut text = String::new();
    for question in questions.iter().take(QUESTIONS_SHOWN) {
        text.push_str(&format!("\n- {}", todos::collapse_line(&question.words, 120)));
        if !question.todos.is_empty() {
            let ids: Vec<_> = question.todos.iter().take(TODOS_SHOWN).map(|id| format!("#todo-{id}")).collect();
            let rest = question.todos.len() - ids.len();
            let more = if rest > 0 { format!(" and {rest} more") } else { String::new() };
            text.push_str(&format!(" ({}{more})", ids.join(", ")));
        }
    }
    if questions.len() > QUESTIONS_SHOWN {
        text.push_str(&format!("\n- and {} more", questions.len() - QUESTIONS_SHOWN));
    }
    text
}

/// Why Todo `id` cannot wait for `what`: it would be one question too many. Joining an open question always works, and
/// so does a new date for its own.
pub(super) fn refusal(
    db: &Connection,
    bot: &str,
    id: i64,
    what: &str,
    kind: Option<&str>,
    on_todo: bool,
) -> rusqlite::Result<Option<String>> {
    if !is_for_person(kind, on_todo, what) {
        return Ok(None);
    }
    let mut open = open_questions(db, bot)?;
    if open.iter().any(|question| same_question(&question.words, what)) {
        return Ok(None);
    }
    // The question this Todo alone waited for until now gives its place to the new one. A choice card
    // still needs its answer, so it keeps its place.
    open.retain(|question| question.from_card || question.todos != [id]);
    if open.len() < OPEN_QUESTIONS_MAX {
        return Ok(None);
    }
    Ok(Some(format!(
        "You already have {} open questions for the person, and the limit is {OPEN_QUESTIONS_MAX}, so #todo-{id} stays as it is. \
         If one of these covers it, repeat its words in `for`; otherwise put related decisions into one question or drop \
         one that matters less. If it does not wait for the person, say so with `on`. Open now:{}",
        open.len(),
        listed(&open)
    )))
}

/// Keeps what kind of thing the wait that began at `since_ms` is for.
pub(super) fn keep_kind(db: &Connection, id: i64, kind: Option<&str>, since_ms: i64) -> rusqlite::Result<()> {
    db.execute("DELETE FROM bot_todo_wait_targets WHERE todo_id = ?1", [id])?;
    if let Some(kind) = kind {
        db.execute(
            "INSERT INTO bot_todo_wait_targets(todo_id, kind, since_ms) VALUES (?1, ?2, ?3)",
            params![id, kind, since_ms],
        )?;
    }
    Ok(())
}

/// For the list and the cleanup prompt: what a bot over a limit has to merge or close. `None` within the limits.
pub(super) fn over_limit(db: &Connection, bot: &str) -> rusqlite::Result<Option<String>> {
    let mut parts = Vec::new();
    let open = open_questions(db, bot)?;
    if open.len() > OPEN_QUESTIONS_MAX {
        parts.push(format!(
            "{} open questions for the person, the limit is {OPEN_QUESTIONS_MAX}. Merge them, most important first: put \
             decisions that belong together into one question, give every Todo that waits for it the same words with \
             `todo_wait`, and close what is no longer needed.{}",
            open.len(),
            listed(&open)
        ));
    }
    let asked: Vec<(i64, String)> = db
        .prepare_cached(
            "SELECT id, title FROM bot_todos t
             WHERE bot = ?1 AND source = 'bot' AND status = 'in_progress' AND external_ref GLOB 'journal:[0-9]*'
               AND NOT EXISTS (SELECT 1 FROM bot_todo_edits e WHERE e.todo_id = t.id AND e.field = 'title')
             ORDER BY id",
        )?
        .query_map([bot], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|(_, title): &(i64, String)| is_quick_question(title))
        .collect();
    if asked.len() > OPEN_QUESTIONS_MAX {
        let mut text = format!(
            "{} questions of the person are still open, the limit is {OPEN_QUESTIONS_MAX}. Answer what is not answered and close \
             the rest with `todo_done`.",
            asked.len()
        );
        for (id, title) in asked.iter().take(QUESTIONS_SHOWN) {
            text.push_str(&format!("\n- #todo-{id} {}", todos::collapse_line(title, 120)));
        }
        if asked.len() > QUESTIONS_SHOWN {
            text.push_str(&format!("\n- and {} more", asked.len() - QUESTIONS_SHOWN));
        }
        parts.push(text);
    }
    Ok((!parts.is_empty()).then(|| parts.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::super::{Settings, testing, todo_waits};
    use super::*;
    use crate::history::History;

    const MINUTE: i64 = 60_000;
    /// 2031-05-01 00:00 UTC.
    const T0: i64 = 1_935_360_000_000;
    const ASKED: &str = "Which port does the preview gateway use?";
    const ANSWER: &str = "The preview gateway uses port 8443.";

    fn entry(db: &Connection, id: i64, kind: &str, text: &str, origin: Option<&str>, answers: Option<i64>, at: i64) {
        let agent = db.query_row("SELECT agent_name FROM bots WHERE id = 'alpha-id'", [], |r| r.get::<_, String>(0)).unwrap();
        let state = if kind == "reply" { "received" } else { "sent" };
        db.execute(
            "INSERT INTO journal(id, core_id, agent, kind, state, text, at_ms, task_origin, answers_task)
             VALUES (?1, 'core', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![id, agent, kind, state, text, at, origin, answers],
        )
        .unwrap();
    }

    /// Alpha with one message of the person, its Todo and the reply a minute later.
    fn asked(message: &str, reply: &str) -> (tempfile::TempDir, History, i64) {
        let (dir, history) = testing::journal(&["Alpha", "Beta"]);
        let db = history.db().unwrap();
        entry(&db, 900, "task", message, Some("user"), None, T0);
        let (todo, _) = todo_autotrack::track_person_task(&db, "alpha-id", 900, message, T0).unwrap().unwrap();
        entry(&db, 901, "reply", reply, None, Some(900), T0 + MINUTE);
        drop(db);
        (dir, history, todo)
    }

    fn sweep(history: &History, at: i64) -> usize {
        testing::at(history, at, &Settings::default(), close_answered)
    }

    fn todo(history: &History, id: i64) -> todos::BotTodo {
        todos::one(&history.db().unwrap(), "alpha-id", id).unwrap().unwrap()
    }

    /// The Todo as `close_answered` reads it.
    fn candidate(history: &History, id: i64) -> Candidate {
        let todo = todo(history, id);
        Candidate {
            id,
            bot: "alpha-id".into(),
            agent: String::new(),
            task: 900,
            created_ms: todo.created_ms,
            detail: todo.detail,
            message: ASKED.into(),
        }
    }

    fn closures(db: &Connection) -> i64 {
        db.query_row("SELECT count(*) FROM bot_todo_auto_closures", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn an_answered_question_closes_after_ten_quiet_minutes_and_can_be_undone_once() {
        let (_dir, history, id) = asked(ASKED, ANSWER);
        assert_eq!(sweep(&history, T0 + 11 * MINUTE - 1), 0);
        assert_eq!(sweep(&history, T0 + 11 * MINUTE), 1);
        let closed = todo(&history, id);
        assert_eq!((closed.status.as_str(), closed.auto_closed_ms), ("done", Some(T0 + 11 * MINUTE)));
        assert!(closed.detail.unwrap().contains("reply 901"));

        let db = history.db().unwrap();
        todos::transition(&db, "alpha-id", id, "in_progress", None, None, T0 + 12 * MINUTE).unwrap().unwrap();
        drop(db);
        let open = todo(&history, id);
        assert_eq!((open.status.as_str(), open.auto_closed_ms), ("in_progress", None));
        assert_eq!(open.detail.as_deref(), Some("Auto-tracked person message journal:900"));
        assert!(was_undone(&history.db().unwrap(), id).unwrap());
        assert_eq!(sweep(&history, T0 + 600 * MINUTE), 0, "a rule closes a Todo only once");
    }

    #[test]
    fn a_reply_that_asks_promises_or_reports_a_problem_keeps_the_todo() {
        for reply in [
            "It uses port 8443. Do you want another one?",
            "Port 8443. Let me know which one you prefer.",
            "Port 8443. I'll check the other gateway too.",
            "Port 8443. Sprawdzę jeszcze drugi serwer.",
        ] {
            let (_dir, history, _) = asked(ASKED, reply);
            assert_eq!(sweep(&history, T0 + 60 * MINUTE), 0, "{reply}");
        }
        // Code, quotes and links are not questions of the bot.
        let (_dir, history, _) = asked(ASKED, "Port 8443, see https://example.com/?a=1\n> which port?\n```\na ? b\n```");
        assert_eq!(sweep(&history, T0 + 60 * MINUTE), 1);
    }

    #[test]
    fn a_code_span_of_three_backticks_does_not_hide_the_rest_of_the_reply() {
        for reply in [
            "Port 8443:\n```curl localhost:8443```\nDo you want another one?",
            "```8443```\nI'll check the other gateway too.",
        ] {
            let (_dir, history, _) = asked(ASKED, reply);
            assert_eq!(sweep(&history, T0 + 60 * MINUTE), 0, "{reply}");
        }
        assert!(!asks_back("```a ? b```\nPort 8443."), "the span itself is code");
        assert!(!asks_back("```sh\na ? b\n```\nPort 8443."));
        assert!(asks_back("```sh\na\n```\nIs that enough?"), "a block ends at its last fence");
        assert!(!asks_back("```sh\n```a ? b```\n```"), "only a fence opens a block, but any closes it");
    }

    #[test]
    fn a_todo_changed_after_it_was_read_is_not_closed() {
        for (what, sql) in [
            ("touched", "UPDATE bot_todos SET updated_ms = updated_ms + 1, detail = 'New facts'"),
            ("new detail in the same millisecond", "UPDATE bot_todos SET detail = 'New facts'"),
            ("not in progress", "UPDATE bot_todos SET status = 'queued', detail = 'New facts'"),
        ] {
            let (_dir, history, id) = asked(ASKED, ANSWER);
            let read = candidate(&history, id);
            let db = history.db().unwrap();
            db.execute_batch(sql).unwrap();
            assert!(!close(&db, &read, "evidence", T0 + 20 * MINUTE).unwrap(), "{what}");
            assert_eq!(closures(&db), 0, "{what}");
            drop(db);
            let kept = todo(&history, id);
            assert!(kept.is_open(), "{what}");
            assert_eq!(kept.detail.as_deref(), Some("New facts"), "{what}");
        }
    }

    #[test]
    fn a_closure_is_written_with_its_record_or_not_at_all() {
        let (_dir, history, id) = asked(ASKED, ANSWER);
        let read = candidate(&history, id);
        let db = history.db().unwrap();
        db.execute_batch(
            "CREATE TEMP TRIGGER stop BEFORE INSERT ON bot_todo_auto_closures BEGIN SELECT RAISE(ABORT, 'stop'); END",
        )
        .unwrap();
        assert!(close(&db, &read, "evidence", T0 + 20 * MINUTE).is_err());
        let kept = todos::one(&db, "alpha-id", id).unwrap().unwrap();
        assert!(kept.is_open());
        assert_eq!(kept.detail, read.detail);

        db.execute_batch("DROP TRIGGER stop").unwrap();
        assert!(close(&db, &read, "evidence", T0 + 20 * MINUTE).unwrap());
        let prev: Option<String> = db.query_row("SELECT prev_detail FROM bot_todo_auto_closures", [], |r| r.get(0)).unwrap();
        assert_eq!(prev.as_deref(), Some("Auto-tracked person message journal:900"));
        assert!(!close(&db, &read, "evidence", T0 + 21 * MINUTE).unwrap(), "it is closed already");
        assert_eq!(closures(&db), 1);
    }

    #[test]
    fn whatever_is_still_open_keeps_the_todo() {
        for (what, sql) in [
            ("helper", "INSERT INTO bot_todos(bot, title, status, source, created_ms, updated_ms)
                        VALUES ('alpha-id', 'Look', 'done', 'helper', 1935360000001, 1935360000001)"),
            ("running helper from before", "INSERT INTO bot_todos(bot, title, status, source, created_ms, updated_ms)
                        VALUES ('alpha-id', 'Look', 'in_progress', 'helper', 1, 1)"),
            ("subtask", "INSERT INTO bot_todos(bot, title, status, source, created_ms, updated_ms, parent_id)
                         SELECT bot, 'Part', 'queued', 'bot', 1, 1, id FROM bot_todos WHERE external_ref = 'journal:900'"),
            ("choice card", "INSERT INTO bot_cards(bot, launch_key, reply, card, kind, question, posted_ms, state, created_ms)
                             VALUES ('alpha-id', 'k', 901, 0, 'choice', 'Which?', 1, 'open', 1)"),
            ("draft", "INSERT INTO bot_cards(bot, launch_key, reply, card, kind, question, posted_ms, state, created_ms)
                       VALUES ('alpha-id', 'k', 901, 0, 'draft', 'Mail', 1, 'open', 1)"),
            ("wait", "UPDATE bot_todos SET status = 'queued';
                      INSERT INTO bot_todo_waits(todo_id, what, next_text, next_ms, since_ms)
                      SELECT id, 'Beta', '2031-06-01', 1938038400000, 1935360000000 FROM bot_todos"),
            ("title written by the bot", "INSERT INTO bot_todo_edits(todo_id, field, old_text, at_ms)
                                          SELECT id, 'title', title, 1 FROM bot_todos"),
            ("touched", "UPDATE bot_todos SET updated_ms = updated_ms + 1"),
        ] {
            let (_dir, history, id) = asked(ASKED, ANSWER);
            history.db().unwrap().execute_batch(sql).unwrap();
            assert_eq!(sweep(&history, T0 + 60 * MINUTE), 0, "{what}");
            assert!(todo(&history, id).is_open(), "{what}");
        }
    }

    #[test]
    fn only_the_last_word_counts_and_it_must_be_a_reply() {
        let (_dir, history, _) = asked(ASKED, ANSWER);
        entry(&history.db().unwrap(), 902, "task", "Continue", Some("system"), None, T0 + 5 * MINUTE);
        assert_eq!(sweep(&history, T0 + 60 * MINUTE), 0, "a turn is running");
        entry(&history.db().unwrap(), 903, "reply", "Nothing else to do.", None, Some(902), T0 + 6 * MINUTE);
        assert_eq!(sweep(&history, T0 + 15 * MINUTE), 0);
        assert_eq!(sweep(&history, T0 + 16 * MINUTE), 1);

        let (_dir, history, _) = asked(ASKED, ANSWER);
        entry(&history.db().unwrap(), 902, "task", "And the old one?", Some("user"), None, T0 + 5 * MINUTE);
        entry(&history.db().unwrap(), 903, "reply", "Port 80.", None, Some(902), T0 + 6 * MINUTE);
        assert_eq!(sweep(&history, T0 + 60 * MINUTE), 0, "the person wrote again");
    }

    #[test]
    fn a_message_on_the_same_subject_opens_it_again_within_two_days() {
        for (after, same) in [(60 * MINUTE, true), (REOPEN_WINDOW_MS + 60 * MINUTE, false)] {
            let (_dir, history, id) = asked(ASKED, ANSWER);
            sweep(&history, T0 + 11 * MINUTE);
            let db = history.db().unwrap();
            let next = "The preview gateway does not answer on that port";
            let (found, _) = todo_autotrack::track_person_task(&db, "alpha-id", 950, next, T0 + after).unwrap().unwrap();
            drop(db);
            assert_eq!(found == id, same);
            assert_eq!(todo(&history, id).is_open(), same);
        }
    }

    #[test]
    fn quick_questions_are_told_from_work() {
        for text in [ASKED, "Dlaczego podgląd nie działa?", "What does the nightly job cost?", "Ile to trwało?"] {
            assert!(is_quick_question(text), "{text}");
        }
        for text in [
            "Can you look into the gateway?", "Fix the gateway, ok?", "Why is it slow, and fix it?", "Możesz to zmienić?",
            "Sprawdź czemu to trwa?", "The gateway is slow", "What is it? Then restart the gateway.",
        ] {
            assert!(!is_quick_question(text), "{text}");
        }
    }

    #[test]
    fn a_bot_has_at_most_five_open_questions_and_todos_can_share_one() {
        let (_dir, history) = testing::journal(&["Alpha", "Beta"]);
        let add = |title: &str| {
            todos::create(&history.db().unwrap(), "alpha-id", title, "queued", "bot", None, T0).unwrap().unwrap().id
        };
        let wait = |id: i64, what: &str, kind: Option<&str>| {
            testing::at(&history, T0, &Settings::default(), |ctx| {
                todo_waits::wait(ctx, "alpha-id", id, what, "2031-05-09", kind)
            })
        };
        let ids: Vec<i64> = (0..5).map(|n| add(&format!("Task {n}"))).collect();
        for (n, id) in ids.iter().enumerate() {
            wait(*id, &format!("the colour of room {n}"), Some("person")).unwrap();
        }
        let extra = add("One more");
        let refused = wait(extra, "a decision about the roof", None).unwrap_err();
        assert!(refused.contains("the limit is 5") && refused.contains(&format!("the colour of room 0 (#todo-{})", ids[0])), "{refused}");
        assert_eq!(todo(&history, extra).status, "queued");
        // The same question, a new date or words for the own one, and other kinds of waits always work.
        wait(extra, "The colour of room 3", Some("person")).unwrap();
        wait(ids[0], "the colour of the hall", Some("person")).unwrap();
        wait(add("Parcel"), "the approval of the store", Some("event")).unwrap();
        assert!(wait(add("Odd"), "x", Some("weather")).unwrap_err().contains("no kind of wait"));
        let alpha = testing::bot(&history, "Alpha");
        let db = history.db().unwrap();
        let open = open_questions(&db, "alpha-id").unwrap();
        assert_eq!((open.len(), &open[0].todos), (5, &vec![ids[3], extra]), "what holds up most comes first");
        assert_eq!(over_limit(&db, "alpha-id").unwrap(), None);
        // Waits from before the limit stay, and the bot is asked to merge them.
        db.execute("INSERT INTO bot_cards(bot, launch_key, reply, card, kind, question, posted_ms, state, created_ms)
                    VALUES ('alpha-id', 'k', 1, 0, 'choice', 'Paint the door?', 1, 'open', 1)", []).unwrap();
        let over = over_limit(&db, "alpha-id").unwrap().unwrap();
        assert!(over.starts_with("6 open questions for the person, the limit is 5.") && over.contains("- Paint the door?"), "{over}");
        assert!(todos::list_text(&db, &alpha).is_ok_and(|list| list.contains(&over)));
        assert_eq!(over_limit(&db, "beta-id").unwrap(), None);
    }

    #[test]
    fn a_choice_card_keeps_its_place_when_its_todo_waits_for_something_else() {
        let (_dir, history) = testing::journal(&["Alpha", "Beta"]);
        let add = |title: &str| {
            todos::create(&history.db().unwrap(), "alpha-id", title, "queued", "bot", None, T0).unwrap().unwrap().id
        };
        let wait = |id: i64, what: &str| {
            testing::at(&history, T0, &Settings::default(), |ctx| {
                todo_waits::wait(ctx, "alpha-id", id, what, "2031-05-09", Some("person"))
            })
        };
        history.db().unwrap().execute(
            "INSERT INTO bot_cards(bot, launch_key, reply, card, kind, question, posted_ms, state, created_ms)
             VALUES ('alpha-id', 'k', 1, 0, 'choice', 'Paint the door?', 1, 'open', 1)",
            [],
        ).unwrap();
        let door = add("Door");
        wait(door, "Paint the door?").unwrap();
        let rooms: Vec<i64> = (0..4).map(|n| add(&format!("Room {n}"))).collect();
        for (n, id) in rooms.iter().enumerate() {
            wait(*id, &format!("the colour of room {n}")).unwrap();
        }
        let refused = wait(door, "the shape of the roof").unwrap_err();
        assert!(refused.contains("already have 5 open questions") && refused.contains("Paint the door?"), "{refused}");
        // Without a card, the old question of the Todo ends and makes room.
        wait(rooms[0], "the shape of the roof").unwrap();
        assert_eq!(open_questions(&history.db().unwrap(), "alpha-id").unwrap().len(), 5);
    }

    #[test]
    fn questions_without_words_are_not_the_same_question() {
        assert!(!same_question("???", "🙂"));
        assert!(!same_question("???", "???"));
        assert!(!same_question("", ""));
        assert!(same_question("The roof?", "the roof"));
        assert!(same_question("#812", "?? #812"), "a shared number still counts");
    }

    #[test]
    fn numbered_questions_are_the_same_question() {
        assert!(same_question("an answer to #812 about the roof", "decision, see #812"));
        assert!(!same_question("decision after #todo-812", "approval, see #todo-812"));
        assert!(!asks_person("the parcel") && asks_person("Zgoda na publikację"));
    }
}
