//! Only current choices matter. Every `choices` card a bot puts in its reply is recorded here, and stays open only
//! while it still asks something the person can usefully answer. The server decides; the app shows the result
//! (`cards` in the history feed it polls) and falls back to the same rules, read from the chat, on an older server.
//!
//! A card is open while all of these hold:
//! - nobody clicked it ("Answered"; a default the server sent for the person counts as a click);
//! - the person has not written to the bot after it ("Answered in chat": a written answer or a change of topic,
//!   either way the conversation moved on, even before the bot replies);
//! - no newer card of the same bot asks the same question ("Replaced by a newer question"); a card the bot's
//!   latest reply asks again is that newer card, so the question stays open;
//! - it is younger than 24 hours ("Out of date"), unless the bot keeps it open (`bot card keep ID`, a week at most);
//! - its bot was not removed ("The bot's session ended"; sleep and a context rotation are not an end: a sleeping
//!   bot's card waits for it to wake).
//!
//! When unsure, a card stays open: a wrongly disabled approval is worse than a stale one. A card whose default still
//! waits never goes out of date before its deadline and an hour (a click or typed message from the person still
//! closes it and cancels its waiting default); "answered in chat" needs a message the person typed (`typed`: never a
//! card's button, never "Ask again", never a row the app or the workspace sent for them) right after the card's
//! reply; "answered" needs a click that quotes exactly the card's question; "replaced" needs the same question with
//! the same options.
//!
//! The bot may also withdraw its own card (`bot card withdraw ID WHY`). A card that closes takes its waiting
//! default (`card_defaults`) with it. Nobody is told when a card closes: the app greys it out.

use super::{Bot, Ctx};
use super::card_defaults::same_question;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

/// A card older than this is out of date, unless its bot keeps it open.
pub(crate) const MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
/// A kept card still closes after a week.
pub(crate) const KEPT_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// A card whose default still waits stays open until its deadline and this much more.
pub(crate) const GRACE_MS: i64 = 60 * 60 * 1000;
/// The feed sends every open card and the cards asked or closed in this window; the app keeps what it was sent.
pub(crate) const FEED_MS: i64 = 3 * 24 * 60 * 60 * 1000;

/// "45 min", "5 h", "3 days": how long ago a card was asked.
pub(crate) fn ago(ms: i64) -> String {
    let minutes = (ms / 60_000).max(1);
    if minutes < 60 {
        format!("{minutes} min")
    } else if minutes < 48 * 60 {
        format!("{} h", minutes / 60)
    } else {
        format!("{} days", minutes / (24 * 60))
    }
}

/// The words the app shows under a closed card (and the bot reads in `bot card list`).
pub(crate) fn reason(state: &str, note: Option<&str>, posted_ms: i64, now: i64) -> String {
    match state {
        "open" => "Open".into(),
        "answered" => "Answered".into(),
        "answered_in_chat" => "Answered in chat".into(),
        "replaced" => "Replaced by a newer question".into(),
        "out_of_date" => format!("Out of date (asked {} ago)", ago(now - posted_ms)),
        "session_ended" => "The bot's session ended".into(),
        "withdrawn" => match note.map(str::trim).filter(|note| !note.is_empty()) {
            Some(note) => format!("Withdrawn by the bot: {note}"),
            None => "Withdrawn by the bot".into(),
        },
        other => other.into(),
    }
}

/// A bot's reply `reply` (journal id) of launch `key` ended: each of its `choices` cards is recorded open, and the
/// bot's older open cards that ask the same question are replaced by it. Seeing the same reply again changes
/// nothing. Returns how many cards were recorded.
pub(crate) fn record(ctx: &Ctx<'_>, bot: &Bot, key: &str, reply: i64, text: &str) -> rusqlite::Result<usize> {
    let asked = super::card_defaults::asked(&super::blocks::visible(text));
    if asked.is_empty() {
        return Ok(0);
    }
    let ended: i64 = ctx
        .db
        .query_row("SELECT at_ms FROM journal WHERE id=?1", [reply], |row| row.get(0))
        .optional()?
        .unwrap_or(ctx.now);
    let mut added = 0;
    for card in &asked {
        let options = card.options.join("\n");
        let inserted = ctx.db.execute(
            "INSERT INTO bot_cards (bot,launch_key,reply,card,question,options,posted_ms,state,created_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'open',?8) ON CONFLICT(reply,card) DO NOTHING",
            params![bot.id, key, reply, card.ordinal, card.question, options, ended, ctx.now],
        )?;
        if inserted == 0 {
            continue;
        }
        added += 1;
        // The same question with the same options, asked again by the same bot in a later reply.
        let older: Vec<(i64, String)> = ctx
            .db
            .prepare_cached("SELECT id,question FROM bot_cards WHERE bot=?1 AND state='open' AND reply<?2 AND options=?3")?
            .query_map(params![bot.id, reply, options], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (old, other) in older {
            if same_question(&other) == same_question(&card.question) {
                close(ctx, old, "replaced", None)?;
            }
        }
    }
    Ok(added)
}

/// `record` for the reply reader: an error is logged and undone alone, and the reply is handled as if the card
/// were not recorded (the app then reads the card's state from the chat).
pub(crate) fn record_isolated(ctx: &Ctx<'_>, bot: &Bot, key: &str, reply: i64, text: &str) {
    isolated(ctx, "card_life_record", "record a choice card", || record(ctx, bot, key, reply, text).map(|_| ()));
}

/// One tick's work, isolated: an error here is logged and undone alone, never the rest of the tick.
pub(crate) fn tick(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    isolated(ctx, "card_life", "evaluate choice cards", || evaluate(ctx).map(|_| ()));
    Ok(())
}

fn isolated(ctx: &Ctx<'_>, savepoint: &str, what: &str, work: impl FnOnce() -> rusqlite::Result<()>) {
    if let Err(error) = ctx.db.execute_batch(&format!("SAVEPOINT {savepoint}")) {
        eprintln!("SwarmHub could not {what} ({error}); it will try again.");
        return;
    }
    let undo = match work() {
        Ok(()) => format!("RELEASE {savepoint}"),
        Err(error) => {
            eprintln!("SwarmHub could not {what} ({error}); it will try again.");
            format!("ROLLBACK TO {savepoint}; RELEASE {savepoint}")
        }
    };
    if let Err(error) = ctx.db.execute_batch(&undo) {
        eprintln!("SwarmHub could not close the savepoint to {what} ({error}).");
    }
}

/// Closes card `id` as `state`, once, and settles or drops its default if that still waits.
fn close(ctx: &Ctx<'_>, id: i64, state: &str, note: Option<&str>) -> rusqlite::Result<bool> {
    let changed = ctx.db.execute(
        "UPDATE bot_cards SET state=?2,note=?3,closed_ms=?4 WHERE id=?1 AND state='open'",
        params![id, state, note, ctx.now],
    )?;
    if changed == 1 {
        let default_state = if matches!(state, "answered" | "answered_in_chat") { "answered" } else { "superseded" };
        ctx.db.execute(
            "UPDATE bot_card_defaults SET state=?2,settled_ms=?3
             WHERE state='waiting' AND (reply,card)=(SELECT reply,card FROM bot_cards WHERE id=?1)",
            params![id, default_state, ctx.now],
        )?;
        // A default already queued is not typed any more (it then settles as expired and shows nothing).
        // When the card closed because its own default already sent, no row is waiting or queued.
        ctx.db.execute(
            "UPDATE bot_outbox SET state='dropped' WHERE state='pending' AND id IN (
               SELECT outbox FROM bot_card_defaults WHERE state='queued'
                 AND (reply,card)=(SELECT reply,card FROM bot_cards WHERE id=?1))",
            [id],
        )?;
    }
    Ok(changed == 1)
}

/// What the app sends when the person asks an out-of-date card again (`ChoiceLifecycle.askAgainText`).
const ASK_AGAIN: &str = "Is this still relevant? ";
/// A long question is quoted by this many characters of its end, after "…" (`sendCardReply`).
const QUOTED_END: usize = 1200;
/// What the app's buttons on a draft or a Page draft send (`DraftCard`, `PageDraft.Decision`).
const SEND_DRAFT: &str = "Send it";
const SEND_EDITED: &str = "Send this edited draft:";
const PAGE_DECISIONS: [&str; 2] =
    ["I approve the wording of this Page draft.", "Make this Page draft shorter and return a revised draft for review."];

/// A task that answers something the app showed: its quote and what follows ("In reply to “QUOTE”\nBODY").
fn quoted(task: &str) -> Option<(&str, &str)> {
    task.strip_prefix("In reply to “")?.split_once("”\n")
}

/// The question a card's button quotes: "Jarvis: QUESTION" (or "SwarmHub: …" for a default). The composer quotes
/// the bot's words alone, never with a name before them. When unsure it is a card's: that keeps a card open.
fn card_quote(quote: &str) -> Option<&str> {
    let (who, question) = quote.split_once(": ")?;
    let who = who.trim();
    (!who.is_empty() && who.chars().count() <= 64 && !who.contains('\n')).then_some(question)
}

/// A question as the app and the server both name it: `same_question`, and a card with no question of its own by
/// its options ("Choice 3 (Big / Small)": the app counts every block, the server only cards).
fn question_key(question: &str) -> String {
    let same = same_question(question);
    if let Some((number, options)) = same.strip_prefix("choice ").and_then(|rest| rest.split_once(" ("))
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
        && options.ends_with(')')
    {
        return format!("choice ({options}");
    }
    same
}

/// Whether a task is the app's click on the card that asks `question`: the click quotes the card ("In reply to
/// “Jarvis: QUESTION”"), exactly; a question longer than the app quotes is quoted by its end ("…END").
pub(crate) fn clicked(task: &str, question: &str) -> bool {
    let Some((quote, body)) = quoted(task) else { return false };
    let Some(asked) = card_quote(quote) else { return false };
    if body.trim_start().starts_with(ASK_AGAIN.trim_end()) {
        return false;
    }
    let mine = question_key(question);
    if mine.is_empty() {
        return false;
    }
    match asked.trim_start().strip_prefix('…') {
        Some(end) => end.chars().count() >= QUOTED_END - 200 && same_question(question).ends_with(&same_question(end)),
        None => question_key(asked) == mine,
    }
}

/// Whether the person typed `task` themselves: not a row the app or the workspace sent for them, and not any
/// card's button (a choice, a multiple choice, a choice read from the bot's words, a draft's Send, a Page draft's
/// decision, "Ask again", a default SwarmHub sent). The app's rule is `ChoiceLifecycle.personTyped`.
pub(crate) fn typed(task: &str) -> bool {
    if task.trim().is_empty() || automatic(task) {
        return false;
    }
    let (quote, body) = quoted(task).map_or((None, task), |(quote, body)| (Some(quote), body));
    let body = body.trim();
    if body.starts_with(ASK_AGAIN.trim_end())
        || body == SEND_DRAFT
        || body.starts_with(SEND_EDITED)
        || PAGE_DECISIONS.contains(&body)
    {
        return false;
    }
    // A draft or Page draft is quoted as its JSON fields; a card's question with the bot's name.
    quote.is_none_or(|quote| !quote.trim_start().starts_with('{') && card_quote(quote).is_none())
}

/// How the rows the app or the workspace types for the person start (a goal step, a bot's message, a SwarmHub
/// note): they are not the person writing. The app leaves out the same rows (`OpenCardIndex.personWrote`).
const AUTOMATIC: [&str; 9] = [
    "Work on one step toward this goal:", "[Message from the bot", "[Answer from the bot", "[Report from the bot",
    "[Request from the bot", "[Answer from the main bot", "[From SwarmHub", "[Planned check-in",
    "[SwarmHub note for the main bot]",
];

/// Any line of the task starts as such a row does (a standing note or instructions may come before it).
fn automatic(task: &str) -> bool {
    task.lines().any(|line| AUTOMATIC.iter().any(|lead| line.trim_start().starts_with(lead)))
}

/// Closes every open card that no longer holds (see the module's rules). Returns how many closed.
pub(crate) fn evaluate(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    let open: Vec<(i64, String, String, i64, i64, String, i64, bool)> = ctx
        .db
        .prepare_cached(
            "SELECT id,bot,launch_key,reply,card,question,posted_ms,kept FROM bot_cards WHERE state='open' ORDER BY id",
        )?
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut closed = 0;
    for (id, bot_id, launch, reply, card, question, posted_ms, kept) in open {
        let state = verdict(ctx, &bot_id, &launch, reply, card, &question, posted_ms, kept)?;
        if let Some(state) = state
            && close(ctx, id, state, None)?
        {
            closed += 1;
        }
    }
    Ok(closed)
}

#[allow(clippy::too_many_arguments)]
fn verdict(
    ctx: &Ctx<'_>,
    bot_id: &str,
    _launch: &str,
    reply: i64,
    card: i64,
    question: &str,
    posted_ms: i64,
    kept: bool,
) -> rusqlite::Result<Option<&'static str>> {
    // A default the server sent for the person answers the card as a click would; one still waiting or being typed
    // keeps it open.
    let (defaulted, pending): (bool, Option<i64>) = ctx.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_card_defaults WHERE reply=?1 AND card=?2 AND state='sent'),
                (SELECT max(due_ms) FROM bot_card_defaults WHERE reply=?1 AND card=?2 AND state IN ('waiting','queued'))",
        params![reply, card],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if defaulted && pending.is_none() {
        return Ok(Some("answered"));
    }
    // Only a removed bot's session truly ended: a sleeping bot's card waits for it to wake.
    let Some(bot) = super::one(ctx.db, bot_id)? else {
        return Ok(Some("session_ended"));
    };
    // A delivery being typed has its task in the journal a moment before the outbox row names it: look again next
    // tick rather than take it for the person writing.
    let in_flight: bool = ctx.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?1 AND task IS NULL AND state IN ('pending','typing'))",
        [&bot.id],
        |row| row.get(0),
    )?;
    if !in_flight {
        // The bot's next reply after the card's, if any.
        let next: Option<i64> = ctx.db.query_row(
            "SELECT min(r.id) FROM journal r JOIN journal l ON l.launch_key=r.reply_for
              WHERE l.agent=?1 AND r.kind='reply' AND r.id>?2",
            params![bot.agent_name, reply],
            |row| row.get(0),
        )?;
        // What reached any session of this bot after the card, oldest first, not typed by the workspace.
        let after: Vec<(i64, String)> = ctx
            .db
            .prepare_cached(
                "SELECT t.id,t.text FROM journal l JOIN journal t
                   ON t.id=l.id OR (t.core_id=l.core_id AND t.address=l.address AND t.created_ms=l.created_ms)
                 WHERE l.launch_key IS NOT NULL AND l.agent=?1 AND t.kind='task' AND t.state!='not_sent' AND t.text!=''
                   AND t.id>?2 AND NOT EXISTS(SELECT 1 FROM bot_outbox o WHERE o.task=t.id)
                 GROUP BY t.id ORDER BY t.id",
            )?
            .query_map(params![bot.agent_name, reply], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut wrote = false;
        for (task, text) in &after {
            if clicked(text, question) {
                return Ok(Some("answered"));
            }
            let between = next.is_none_or(|next| *task < next);
            if between && typed(text) {
                wrote = true;
            }
        }
        if wrote {
            return Ok(Some("answered_in_chat"));
        }
    }
    if ctx.now >= cutoff(posted_ms, kept, pending) {
        return Ok(Some("out_of_date"));
    }
    Ok(None)
}

/// When an open card goes out of date: a day after it was asked (a week if kept), and never before its waiting
/// default's deadline and an hour.
fn cutoff(posted_ms: i64, kept: bool, due: Option<i64>) -> i64 {
    let age = if kept { KEPT_MS } else { MAX_AGE_MS };
    (posted_ms + age).max(due.map_or(i64::MIN, |due| due + GRACE_MS))
}

/// `bot card withdraw ID WHY`: the bot closes its own open card.
pub(crate) fn withdraw(ctx: &Ctx<'_>, bot: &Bot, id: i64, why: &str) -> rusqlite::Result<Result<String, String>> {
    let why = why.trim();
    if why.is_empty() {
        return Ok(Err("Say why the card no longer applies.".into()));
    }
    let mine: bool = ctx.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_cards WHERE id=?1 AND bot=?2 AND state='open')",
        params![id, bot.id],
        |row| row.get(0),
    )?;
    if !mine || !close(ctx, id, "withdrawn", Some(why))? {
        return Ok(Err(format!("You have no open card #{id}. See yours with: {} bot card list", ctx.cmd)));
    }
    Ok(Ok(format!("Withdrew card #{id}. The person sees it greyed out: \"Withdrawn by the bot: {why}\".")))
}

/// `bot card keep ID`: the bot's card stays open past 24 hours (an out-of-date one opens again).
pub(crate) fn keep(ctx: &Ctx<'_>, bot: &Bot, id: i64) -> rusqlite::Result<Result<String, String>> {
    let changed = ctx.db.execute(
        "UPDATE bot_cards SET kept=1,state='open',note=NULL,closed_ms=NULL
         WHERE id=?1 AND bot=?2 AND state IN ('open','out_of_date') AND posted_ms>?3",
        params![id, bot.id, ctx.now - KEPT_MS],
    )?;
    // An out-of-date card's default is not brought back: it closed only after its deadline and an hour.
    Ok(if changed == 1 {
        Ok(format!("Card #{id} stays open past 24 hours (a week at most), until it is answered, replaced or withdrawn."))
    } else {
        Err(format!("You have no open card #{id}. See yours with: {} bot card list", ctx.cmd))
    })
}

/// `bot card list`: the bot's open cards, newest first.
pub(crate) fn list_text(ctx: &Ctx<'_>, bot: &Bot) -> rusqlite::Result<String> {
    let open: Vec<(i64, String, i64, bool, Option<i64>)> = ctx
        .db
        .prepare_cached(
            "SELECT c.id,c.question,c.posted_ms,c.kept,(SELECT max(d.due_ms) FROM bot_card_defaults d
               WHERE d.reply=c.reply AND d.card=c.card AND d.state IN ('waiting','queued'))
             FROM bot_cards c WHERE c.bot=?1 AND c.state='open' ORDER BY c.id DESC LIMIT 30",
        )?
        .query_map([&bot.id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))?
        .collect::<Result<_, _>>()?;
    if open.is_empty() {
        return Ok("You have no open `choices` cards.".into());
    }
    let cmd = ctx.cmd;
    let mut lines = vec!["Your open `choices` cards:".to_owned()];
    for (id, question, posted_ms, kept, due) in open {
        let question: String = question.chars().take(160).collect();
        let left = format!("out of date in {}", ago(cutoff(posted_ms, kept, due) - ctx.now));
        let life = if kept { format!("kept open, {left}") } else { left };
        lines.push(format!("#{id} {question} (asked {} ago; {life})", ago(ctx.now - posted_ms)));
    }
    lines.push(format!("Withdraw one that no longer applies: {cmd} bot card withdraw ID \"WHY\". Keep one open past 24 h: {cmd} bot card keep ID."));
    Ok(lines.join("\n"))
}

/// The cards for the app's history feed: every open card and every card asked in the last `FEED_MS`.
pub(crate) fn feed(db: &rusqlite::Connection, now: i64) -> rusqlite::Result<Vec<Value>> {
    db.prepare_cached(
        "SELECT id,bot,reply,card,state,note,posted_ms,kept,question,options FROM bot_cards
         WHERE state='open' OR posted_ms>=?1 OR closed_ms>=?1 ORDER BY id DESC LIMIT 2000",
    )?
    .query_map([now - FEED_MS], |row| {
        let (state, note, posted_ms): (String, Option<String>, i64) = (row.get(4)?, row.get(5)?, row.get(6)?);
        Ok(json!({
            "id": row.get::<_, i64>(0)?,
            "bot": row.get::<_, String>(1)?,
            "journal": row.get::<_, i64>(2)?,
            "card": row.get::<_, i64>(3)?,
            "reason": reason(&state, note.as_deref(), posted_ms, now),
            "state": state,
            "note": note,
            "asked_ms": posted_ms,
            "kept": row.get::<_, bool>(7)?,
            "question": row.get::<_, String>(8)?,
            "options": row.get::<_, Option<String>>(9)?.unwrap_or_default().lines().map(str::to_owned).collect::<Vec<_>>(),
        }))
    })?
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{Settings, rules, testing};
    use crate::history::History;

    const NOON: i64 = 1_800_000_000_000;
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const CARD: &str = "Before I go on:\n\n```choices\nKeep the old lease?\n- Keep it\n- Replace it\n```";
    const DEFAULTED: &str = "```choices\nPush the image, or release without the Browser Box?\n- Push the image\n- Revert #382\ndefault: Revert #382\ndeadline: 45m\n```";

    struct Fixture {
        _scratch: tempfile::TempDir,
        history: History,
        set: Settings,
        key: String,
        terminal: crate::core::Terminal,
    }

    impl Fixture {
        fn new() -> Self {
            let (scratch, history) = testing::journal(&["Jarvis"]);
            let key = testing::session(&history, "Jarvis", "t7");
            history.db().unwrap().execute("UPDATE bots SET noted_launch=?1 WHERE id='jarvis-id'", [&key]).unwrap();
            let terminal = serde_json::from_value(serde_json::json!({
                "address":"t7","name":"jarvis-jarvis","state":"live","status":null,"template":"fixture","created_ms":42,
                "exit_code":null,"reason":null,"first_message":null,"labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
            }))
            .unwrap();
            Fixture { _scratch: scratch, history, set: Settings::default(), key, terminal }
        }

        /// The bot's reply, ended at `at`, as the reply reader hands it on.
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

        /// The person types into the bot's session; the app's click arrives the same way, quoting the card.
        fn person(&self, text: &str) {
            let (task, _) = self.history.start_task("core", &self.terminal, text, None, false, &[]).unwrap();
            self.history.finish(task, crate::history::State::Sent, None, None).unwrap();
        }

        fn evaluate(&self, at: i64) -> usize {
            testing::at(&self.history, at, &self.set, evaluate)
        }

        fn states(&self) -> Vec<String> {
            let db = self.history.db().unwrap();
            let mut statement = db.prepare("SELECT state FROM bot_cards ORDER BY id").unwrap();
            statement.query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        }

        fn ids(&self) -> Vec<i64> {
            let db = self.history.db().unwrap();
            let mut statement = db.prepare("SELECT id FROM bot_cards ORDER BY id").unwrap();
            statement.query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        }

        fn run<T>(&self, at: i64, work: impl FnOnce(&Ctx<'_>, &Bot) -> rusqlite::Result<T>) -> T {
            let bot = testing::bot(&self.history, "Jarvis");
            testing::at(&self.history, at, &self.set, |ctx| work(ctx, &bot))
        }
    }

    #[test]
    fn every_choices_card_is_recorded_open_with_or_without_a_default() {
        let f = Fixture::new();
        f.reply(&format!("{CARD}\n\n{DEFAULTED}"), NOON);
        assert_eq!(f.states(), ["open", "open"]);
        assert_eq!(f.evaluate(NOON + HOUR), 0);
        assert_eq!(f.states(), ["open", "open"]);
        // Seeing the same reply again adds nothing.
        let reply: i64 = f.history.db().unwrap().query_row("SELECT reply FROM bot_cards LIMIT 1", [], |r| r.get(0)).unwrap();
        assert_eq!(f.run(NOON + HOUR, |ctx, bot| record(ctx, bot, &f.key, reply, CARD)), 0);
    }

    #[test]
    fn a_click_closes_the_card_as_answered() {
        let f = Fixture::new();
        f.reply(&format!("{CARD}\n\n```choices\nWhich van?\n- Big\n- Small\n```"), NOON);
        f.person("In reply to “Jarvis: Keep the old lease?”\nKeep it");
        assert_eq!(f.evaluate(NOON + MINUTE), 1);
        assert_eq!(f.states(), ["answered", "open"]);
        // A click on one card never settles its sibling, even once the bot has answered the click.
        f.reply("Keeping the lease.", NOON + 2 * MINUTE);
        assert_eq!(f.evaluate(NOON + 3 * MINUTE), 0);
        assert_eq!(f.states(), ["answered", "open"]);
    }

    #[test]
    fn only_a_written_message_right_after_the_cards_reply_settles_it() {
        // A card in an earlier reply is not settled by a message written after a later reply.
        let f = Fixture::new();
        f.reply(CARD, NOON);
        f.reply("The helper finished the tests.", NOON + MINUTE);
        f.person("Thanks, now book the van.");
        f.reply("Booked.", NOON + 3 * MINUTE);
        assert_eq!(f.evaluate(NOON + 4 * MINUTE), 0);
        assert_eq!(f.states(), ["open"]);
        // Rows the app or the workspace sends for the person (a goal step, a bot's message) are not the person.
        let f = Fixture::new();
        f.reply(CARD, NOON);
        f.person("Work on one step toward this goal: ship 0.8.154\nUse the normal workspace approval process.");
        f.person("[Message from the bot Infra, passed on by SwarmHub] tell #3\nThe build is green.");
        f.person("[From SwarmHub] The person changed how much you ask before you act.");
        f.reply("Noted.", NOON + 2 * MINUTE);
        assert_eq!(f.evaluate(NOON + 3 * MINUTE), 0);
        assert_eq!(f.states(), ["open"]);
        // A written reply that quotes something else is the person writing (the composer quotes the bot's words
        // alone; a card's click quotes "Jarvis: QUESTION").
        let f = Fixture::new();
        f.reply(CARD, NOON);
        f.person("In reply to “The van is booked.”\nThanks, and forget the lease for now.");
        f.reply("OK.", NOON + 2 * MINUTE);
        assert_eq!(f.evaluate(NOON + 3 * MINUTE), 1);
        assert_eq!(f.states(), ["answered_in_chat"]);
    }

    #[test]
    fn a_written_message_closes_the_card_immediately_as_answered_in_chat() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        f.person("Actually, let's look at the van first.");
        // Closes immediately, without waiting for the bot to reply.
        assert_eq!(f.evaluate(NOON + MINUTE), 1);
        assert_eq!(f.states(), ["answered_in_chat"]);
        // Stays answered_in_chat once the bot does reply.
        f.reply("The van is booked for 9.", NOON + 2 * MINUTE);
        assert_eq!(f.evaluate(NOON + 3 * MINUTE), 0);
        assert_eq!(f.states(), ["answered_in_chat"]);
    }

    #[test]
    fn a_written_message_or_click_closes_a_card_with_a_waiting_default_and_cancels_the_default() {
        // Plain-text reply closes immediately and settles the waiting default as answered so it never fires.
        let f = Fixture::new();
        f.reply(DEFAULTED, NOON);
        f.person("Wait, let me check #382 myself.");
        assert_eq!(f.evaluate(NOON + MINUTE), 1);
        assert_eq!(f.states(), ["answered_in_chat"]);
        let default: String = f.history.db().unwrap().query_row("SELECT state FROM bot_card_defaults", [], |r| r.get(0)).unwrap();
        assert_eq!(default, "answered");
        assert_eq!(testing::at(&f.history, NOON + 50 * MINUTE, &f.set, super::super::card_defaults::fire_due), 0);

        // A click before the deadline closes immediately as answered and cancels the waiting default too.
        let f = Fixture::new();
        f.reply(DEFAULTED, NOON);
        f.person("In reply to “Jarvis: Push the image, or release without the Browser Box?”\nPush the image");
        assert_eq!(f.evaluate(NOON + MINUTE), 1);
        assert_eq!(f.states(), ["answered"]);
        let default: String = f.history.db().unwrap().query_row("SELECT state FROM bot_card_defaults", [], |r| r.get(0)).unwrap();
        assert_eq!(default, "answered");
        assert_eq!(testing::at(&f.history, NOON + 50 * MINUTE, &f.set, super::super::card_defaults::fire_due), 0);
    }

    #[test]
    fn a_card_the_latest_reply_asks_again_stays_open() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        f.person("What do you think?");
        // The person's message came before the latest reply, which asks the same question again.
        f.reply(&format!("I'd keep it, but it is your call.\n\n{CARD}"), NOON + 5 * MINUTE);
        f.evaluate(NOON + 6 * MINUTE);
        assert_eq!(f.states(), ["replaced", "open"]);
        // A card in the latest reply after the person's message is open, whatever came before.
        let f = Fixture::new();
        f.person("Can you check the lease?");
        f.reply(CARD, NOON);
        assert_eq!(f.evaluate(NOON + MINUTE), 0);
        assert_eq!(f.states(), ["open"]);
    }

    #[test]
    fn a_newer_card_with_the_same_question_replaces_the_older() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        f.reply("```choices\nWhich van?\n- Big\n- Small\n```", NOON + MINUTE);
        assert_eq!(f.states(), ["open", "open"]);
        // The same question with other options is another question.
        f.reply(&CARD.replace("- Replace it", "- Sell it"), NOON + 2 * MINUTE);
        assert_eq!(f.states(), ["open", "open", "open"]);
        f.reply(&CARD.replace("Keep the old lease?", "keep the  old lease"), NOON + 3 * MINUTE);
        assert_eq!(f.states(), ["replaced", "open", "open", "open"]);
    }

    #[test]
    fn a_card_older_than_a_day_is_out_of_date_unless_kept() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        f.reply("```choices\nWhich van?\n- Big\n- Small\n```", NOON + MINUTE);
        assert_eq!(f.evaluate(NOON + 24 * HOUR - 1), 0);
        let ids = f.ids();
        assert!(f.run(NOON + HOUR, |ctx, bot| keep(ctx, bot, ids[1])).is_ok());
        assert_eq!(f.evaluate(NOON + 26 * HOUR), 1);
        assert_eq!(f.states(), ["out_of_date", "open"]);
        assert_eq!(reason("out_of_date", None, NOON, NOON + 26 * HOUR), "Out of date (asked 26 h ago)");
        assert_eq!(reason("out_of_date", None, NOON, NOON + 72 * HOUR), "Out of date (asked 3 days ago)");
        // Keep opens an out-of-date card again.
        assert!(f.run(NOON + 27 * HOUR, |ctx, bot| keep(ctx, bot, ids[0])).is_ok());
        assert_eq!(f.evaluate(NOON + 28 * HOUR), 0);
        assert_eq!(f.states(), ["open", "open"]);
        // Kept, but not for ever: a week at most.
        assert_eq!(f.evaluate(NOON + 7 * 24 * HOUR + 2 * MINUTE), 2);
        assert_eq!(f.states(), ["out_of_date", "out_of_date"]);
    }

    #[test]
    fn a_card_whose_default_still_waits_stays_open_until_its_deadline_and_an_hour() {
        let f = Fixture::new();
        f.reply(&DEFAULTED.replace("deadline: 45m", "deadline: 30h"), NOON);
        // A day old, but its default is still to come: open.
        assert_eq!(f.evaluate(NOON + 25 * HOUR), 0);
        assert_eq!(f.evaluate(NOON + 30 * HOUR + 59 * MINUTE), 0);
        assert_eq!(f.states(), ["open"]);
        assert_eq!(f.evaluate(NOON + 31 * HOUR), 1);
        assert_eq!(f.states(), ["out_of_date"]);
        // Nothing else closes it early either: a sleeping bot's default settles at its deadline.
        let f = Fixture::new();
        f.reply(DEFAULTED, NOON);
        let bot = testing::bot(&f.history, "Jarvis");
        testing::set_sleeping(&f.history.db().unwrap(), &bot, true, NOON + MINUTE).unwrap();
        assert_eq!(f.evaluate(NOON + 2 * MINUTE), 0);
        assert_eq!(f.states(), ["open"]);
    }

    #[test]
    fn sleep_never_closes_a_card_and_a_removed_bot_ends_its_session() {
        // Asleep is not ended: the card waits for the bot to wake.
        let f = Fixture::new();
        f.reply(CARD, NOON);
        let bot = testing::bot(&f.history, "Jarvis");
        testing::set_sleeping(&f.history.db().unwrap(), &bot, true, NOON + MINUTE).unwrap();
        assert_eq!(f.evaluate(NOON + 2 * MINUTE), 0);
        assert_eq!(f.states(), ["open"]);
        testing::set_sleeping(&f.history.db().unwrap(), &bot, false, NOON + 3 * MINUTE).unwrap();
        assert_eq!(f.evaluate(NOON + 4 * MINUTE), 0);
        assert_eq!(f.states(), ["open"]);
        // A removed bot's session truly ended.
        f.history.db().unwrap().execute("UPDATE bots SET removed_ms=?1 WHERE id='jarvis-id'", [NOON + 5 * MINUTE]).unwrap();
        assert_eq!(f.evaluate(NOON + 6 * MINUTE), 1);
        assert_eq!(f.states(), ["session_ended"]);
        assert_eq!(reason("session_ended", None, NOON, NOON), "The bot's session ended");

        // A context rotation (warm/idle next session without a person message) is not the end of the session:
        // the card stays open.
        let f = Fixture::new();
        f.reply(CARD, NOON);
        let newer = testing::session(&f.history, "Jarvis", "t9");
        f.history.db().unwrap().execute("UPDATE journal SET text='' WHERE launch_key=?1", [&newer]).unwrap();
        f.history.db().unwrap().execute("UPDATE bots SET noted_launch=?1 WHERE id='jarvis-id'", [&newer]).unwrap();
        assert_eq!(f.evaluate(NOON + 2 * MINUTE), 0);
        assert_eq!(f.states(), ["open"]);
    }

    #[test]
    fn the_bot_withdraws_its_own_card_and_its_default_with_it() {
        let f = Fixture::new();
        f.reply(DEFAULTED, NOON);
        let id = f.ids()[0];
        assert_eq!(
            f.run(NOON + MINUTE, |ctx, bot| withdraw(ctx, bot, id, "")),
            Err("Say why the card no longer applies.".into())
        );
        let done = f.run(NOON + MINUTE, |ctx, bot| withdraw(ctx, bot, id, "0.8.154 shipped without it"));
        assert!(done.as_ref().is_ok_and(|said| said.contains("Withdrew card #")), "{done:?}");
        assert_eq!(f.states(), ["withdrawn"]);
        let default: String = f.history.db().unwrap().query_row("SELECT state FROM bot_card_defaults", [], |r| r.get(0)).unwrap();
        assert_eq!(default, "superseded");
        assert_eq!(reason("withdrawn", Some("0.8.154 shipped without it"), NOON, NOON), "Withdrawn by the bot: 0.8.154 shipped without it");
        // Not twice, and never another bot's card.
        assert!(f.run(NOON + 2 * MINUTE, |ctx, bot| withdraw(ctx, bot, id, "again")).is_err());
        assert!(f.run(NOON + 2 * MINUTE, |ctx, bot| keep(ctx, bot, id)).is_err());
    }

    #[test]
    fn a_bot_lists_and_touches_only_its_own_cards() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let key = testing::session(&history, "Jarvis", "t7");
        crate::history::publish_reply(history.file(), &key, "Agent", CARD, None).unwrap();
        let reply: i64 = history.db().unwrap().query_row("SELECT max(id) FROM journal", [], |row| row.get(0)).unwrap();
        history.db().unwrap().execute("UPDATE journal SET at_ms=?2 WHERE id=?1", params![reply, NOON]).unwrap();
        let set = Settings::default();
        let (jarvis, infra) = (testing::bot(&history, "Jarvis"), testing::bot(&history, "Infra"));
        testing::at(&history, NOON, &set, |ctx| record(ctx, &jarvis, &key, reply, CARD));
        let id: i64 = history.db().unwrap().query_row("SELECT id FROM bot_cards", [], |row| row.get(0)).unwrap();
        let listed = testing::at(&history, NOON + HOUR, &set, |ctx| list_text(ctx, &jarvis));
        assert!(listed.contains(&format!("#{id} Keep the old lease? (asked 1 h ago; out of date in 23 h)")), "{listed}");
        assert!(listed.contains("bot card withdraw ID"), "{listed}");
        // The real deadline: a kept card lasts a week, one whose default comes later lasts until that and an hour.
        assert!(testing::at(&history, NOON, &set, |ctx| keep(ctx, &jarvis, id)).is_ok());
        let listed = testing::at(&history, NOON + HOUR, &set, |ctx| list_text(ctx, &jarvis));
        assert!(listed.contains(&format!("#{id} Keep the old lease? (asked 1 h ago; kept open, out of date in 6 days)")), "{listed}");
        let later = DEFAULTED.replace("deadline: 45m", "deadline: 30h");
        crate::history::publish_reply(history.file(), &key, "Agent", &later, None).unwrap();
        let second: i64 = history.db().unwrap().query_row("SELECT max(id) FROM journal", [], |row| row.get(0)).unwrap();
        history.db().unwrap().execute("UPDATE journal SET at_ms=?2 WHERE id=?1", params![second, NOON]).unwrap();
        testing::at(&history, NOON, &set, |ctx| rules::on_reply(ctx, &jarvis, &key, second, &later));
        let listed = testing::at(&history, NOON + HOUR, &set, |ctx| list_text(ctx, &jarvis));
        assert!(listed.contains("Browser Box? (asked 1 h ago; out of date in 30 h)"), "{listed}");
        assert_eq!(testing::at(&history, NOON, &set, |ctx| list_text(ctx, &infra)), "You have no open `choices` cards.");
        assert!(testing::at(&history, NOON, &set, |ctx| withdraw(ctx, &infra, id, "not mine")).is_err());
        assert!(testing::at(&history, NOON, &set, |ctx| keep(ctx, &infra, id)).is_err());
    }

    #[test]
    fn the_feed_sends_open_and_recent_cards_with_their_reason() {
        let f = Fixture::new();
        let reply = f.reply(CARD, NOON);
        f.evaluate(NOON + 25 * HOUR);
        let db = f.history.db().unwrap();
        let fed = feed(&db, NOON + 25 * HOUR).unwrap();
        assert_eq!(fed.len(), 1);
        assert_eq!(fed[0]["journal"], reply);
        assert_eq!(fed[0]["card"], 0);
        assert_eq!(fed[0]["bot"], "jarvis-id");
        assert_eq!(fed[0]["state"], "out_of_date");
        assert_eq!(fed[0]["reason"], "Out of date (asked 25 h ago)");
        assert_eq!(fed[0]["asked_ms"], NOON);
        // What the app checks the card against in a turn of several replies.
        assert_eq!(fed[0]["question"], "Keep the old lease?");
        assert_eq!(fed[0]["options"], json!(["Keep it", "Replace it"]));
        // Closed long ago: no longer sent.
        assert!(feed(&db, NOON + 5 * 24 * HOUR).unwrap().is_empty());
    }

    #[test]
    fn a_default_sent_for_the_person_answers_the_card() {
        let f = Fixture::new();
        f.reply(DEFAULTED, NOON);
        testing::at(&f.history, NOON + 45 * MINUTE, &f.set, super::super::card_defaults::fire_due);
        // Queued but not typed yet: still open.
        f.evaluate(NOON + 46 * MINUTE);
        assert_eq!(f.states(), ["open"]);
        f.history.db().unwrap().execute("UPDATE bot_outbox SET state='typed',task=-1", []).unwrap();
        testing::at(&f.history, NOON + 47 * MINUTE, &f.set, super::super::card_defaults::delivered);
        f.evaluate(NOON + 48 * MINUTE);
        assert_eq!(f.states(), ["answered"]);
    }

    #[test]
    fn an_old_open_card_closes_as_out_of_date_on_the_first_evaluation_without_telling_the_bot() {
        // The migration copies the defaults still waiting; the first look closes those older than a day.
        let f = Fixture::new();
        let db = f.history.db().unwrap();
        db.execute("DELETE FROM bot_cards", []).unwrap();
        // One whose deadline passed while the server was down, one whose default is still days away.
        for (reply, minutes) in [(1, 45), (2, 5000)] {
            db.execute("INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
                VALUES ('jarvis-id',?1,?2,0,'Merge?','Hold',?3,?4,?5,'waiting',?4)", params![f.key, reply, minutes, NOON, NOON + minutes * MINUTE]).unwrap();
        }
        let script = crate::history::migrations().iter().find(|script| script.contains("CREATE TABLE IF NOT EXISTS bot_cards")).unwrap();
        db.execute_batch(&script.replace("BEGIN IMMEDIATE;", "").replace("COMMIT;", "")).unwrap();
        let outbox = |db: &rusqlite::Connection| db.query_row("SELECT count(*) FROM bot_outbox", [], |r| r.get::<_, i64>(0)).unwrap();
        let before = outbox(&db);
        drop(db);
        assert_eq!(f.states(), ["open", "open"]);
        assert_eq!(f.evaluate(NOON + 30 * HOUR), 1);
        assert_eq!(f.states(), ["out_of_date", "open"]);
        assert_eq!(outbox(&f.history.db().unwrap()), before, "no bot is told");
    }

    #[test]
    fn a_click_is_told_from_a_written_message() {
        assert!(clicked("In reply to “Jarvis: Keep the old lease?”\nKeep it", "Keep the old lease?"));
        assert!(clicked("In reply to “Jarvis: keep the  old lease”\nKeep it", "Keep the old lease?"));
        assert!(!clicked("In reply to “Jarvis: Which van?”\nBig", "Keep the old lease?"));
        assert!(!clicked("Keep the old lease? Keep it", "Keep the old lease?"));
        // Exactly its question: one ending like another is another question.
        assert!(!clicked("In reply to “Jarvis: Should I proceed?”\nYes", "Proceed?"));
        assert!(!clicked("In reply to “Jarvis: Proceed?”\nYes", "Should I proceed?"));
        assert!(!clicked("In reply to “Jarvis: …the old lease?”\nKeep it", "Keep the old lease?"));
        // A question longer than the app quotes is quoted by its last 1,200 characters.
        let long = format!("{}Keep the old lease?", "Some context first. ".repeat(80));
        let end: String = long.chars().skip(long.chars().count() - 1200).collect();
        assert!(clicked(&format!("In reply to “Jarvis: …{end}”\nKeep it"), &long));
        // A card with no question of its own is named by its options; the app counts every block, the server cards.
        assert!(clicked("In reply to “Jarvis: Choice 3 (Big / Small)”\nBig", "Choice 1 (Big / Small)"));
        assert!(!clicked("In reply to “Jarvis: Choice 3 (Big / Small)”\nBig", "Choice 1 (Big / Medium)"));
        // "Ask again" asks; it answers nothing.
        assert!(!clicked("In reply to “Jarvis: Proceed?”\nIs this still relevant? Proceed?", "Proceed?"));
    }

    #[test]
    fn a_click_closes_only_the_card_that_asks_exactly_its_question() {
        let both = "```choices\nProceed?\n- Yes\n- No\n```\n\n```choices\nShould I proceed?\n- Yes\n- No\n```";
        let f = Fixture::new();
        f.reply(both, NOON);
        f.person("In reply to “Jarvis: Should I proceed?”\nYes");
        f.reply("Proceeding.", NOON + 2 * MINUTE);
        f.evaluate(NOON + 3 * MINUTE);
        assert_eq!(f.states(), ["open", "answered"]);
        // "Ask again" on one card closes neither it nor the other.
        let f = Fixture::new();
        f.reply("```choices\nProceed?\n- Yes\n- No\n```", NOON);
        f.reply("```choices\nShould I proceed?\n- Yes\n- No\n```", NOON + MINUTE);
        f.person("In reply to “Jarvis: Proceed?”\nIs this still relevant? Proceed?");
        f.reply("Yes, still relevant.", NOON + 3 * MINUTE);
        assert_eq!(f.evaluate(NOON + 4 * MINUTE), 0);
        assert_eq!(f.states(), ["open", "open"]);
    }

    #[test]
    fn only_a_typed_message_is_the_person_writing_never_a_card_or_action_click() {
        // An email draft and a choice in one reply: the person clicks Send and the bot reports it sent; the choice
        // still waits. The same for every other card's button.
        let reply = "Here is the email.\n\n```draft\nTo: ana@example.com\nSubject: Lease\n\nHi Ana, the lease is ready.\n```\n\n```choices\nAlso archive the thread?\n- Yes\n- No\n```";
        for action in [
            "Send it",
            "In reply to “{\n  \"body\" : \"Hi Ana, the lease is ready.\"\n}”\nSend it",
            "Send this edited draft:\n{\n  \"body\" : \"Hi Ana, the lease is signed.\"\n}",
            "In reply to “{\"markdown\":\"# Notes\",\"title\":\"Notes\"}”\nI approve the wording of this Page draft.",
            "In reply to “{\"markdown\":\"# Notes\",\"title\":\"Notes\"}”\nMake this Page draft shorter and return a revised draft for review.",
            "In reply to “Jarvis: Want me to book the van as well? Yes or no.”\nYes",
            "In reply to “Jarvis: Which extras?”\nWi-Fi, Parking",
            "In reply to “SwarmHub: Push or revert?”\nRevert #382",
        ] {
            let f = Fixture::new();
            f.reply(reply, NOON);
            f.person(action);
            f.reply("Sent.", NOON + 2 * MINUTE);
            assert_eq!(f.evaluate(NOON + 3 * MINUTE), 0, "{action}");
            assert_eq!(f.states(), ["open"], "{action}");
        }
        // Unquoted "Is this still relevant?" is also ignored.
        assert!(!typed("Is this still relevant? Keep the old lease?"));
        assert!(typed("Thanks, archive it too."));
        assert!(typed("In reply to “Here is the email.”\nArchive it too."));
        assert!(!typed("In reply to “Jarvis: Also archive the thread?”\nYes"));
        assert!(!typed("Send it"));
    }
}
