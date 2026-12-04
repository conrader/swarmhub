//! A `choices` card's default. A bot that asks the person something that blocks work puts a safe option in the
//! card as its default, with a deadline:
//!
//! ```text
//! ```choices
//! Push the image, or release without the Browser Box?
//! - Push the image (needs your OK)
//! - Revert #382
//! default: Revert #382
//! deadline: 45m
//! ```
//! ```
//!
//! The server, not the app, keeps that promise: it works while every Mac is asleep, and one record per card means
//! one answer, whatever number of Macs are open. When a bot's reply ends, each such card is recorded, counting the
//! deadline from the reply's end. When the deadline comes, the default is sent to the bot exactly as the person's
//! click would send it, unless the person wrote to the bot after the card (a click or any message, from any app)
//! or the bot spoke again after the deadline (it has moved on). The app shows it as the person's answer, marked
//! "Chosen automatically after 45 min" (`choice_default` in the bot's history).
//!
//! The app parses the same lines (`ChoiceFallback` in `ChatCards.swift`); both accept the default as an option's
//! text (any case) or its number, and a deadline of 1 minute to 7 days.
//!
//! Every card names the option its bot recommends in a `recommended:` line (an option's text or number), which the
//! app marks. A card with a deadline and no `default:` line takes its recommended option as the default, but only
//! one that `safe_default` accepts: otherwise the card simply stays open, as silence is not consent.

use super::rules::{self, About, Post};
use super::{Bot, Ctx};
use rusqlite::{OptionalExtension, params};

/// The history code the app turns into the person's answer row.
pub(crate) const CODE: &str = "choice_default";
const MAX_MINUTES: i64 = 7 * 24 * 60;

/// One card of a reply that has a valid default and deadline. `ordinal`: its place among the reply's `choices`
/// fences; `question`: what the app quotes in the answer.
#[derive(Debug, PartialEq)]
pub(crate) struct Card {
    pub ordinal: i64,
    pub question: String,
    pub option: String,
    pub minutes: i64,
}

/// "45", "45m", "45 min", "2h", "2 hours", "1h30m" → minutes.
pub(crate) fn duration(text: &str) -> Option<i64> {
    let text: String = text.to_lowercase().chars().filter(|c| *c != ' ').collect();
    if text.len() <= 6 {
        if let Ok(plain) = text.parse::<i64>() {
            return Some(plain);
        }
    }
    let units: [(&str, i64); 10] = [
        ("hours", 60), ("hour", 60), ("hrs", 60), ("hr", 60), ("h", 60),
        ("minutes", 1), ("minute", 1), ("mins", 1), ("min", 1), ("m", 1),
    ];
    let (mut total, mut number, mut rest, mut matched) = (0i64, String::new(), text.as_str(), false);
    while let Some(first) = rest.chars().next() {
        if first.is_ascii_digit() {
            number.push(first);
            rest = &rest[1..];
            continue;
        }
        if number.len() > 6 {
            return None;
        }
        let value: i64 = number.parse().ok()?;
        let (unit, scale) = units.iter().find(|(unit, _)| rest.starts_with(unit))?;
        total = value.checked_mul(*scale).and_then(|part| total.checked_add(part))?;
        if total > 7 * 24 * 60 {
            return None;
        }
        number.clear();
        matched = true;
        rest = &rest[unit.len()..];
    }
    (matched && number.is_empty()).then_some(total)
}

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

/// The option a `default:` or `recommended:` value names: its text (any case, quotes dropped) or its number.
fn named<'a>(options: &[&'a str], value: &str) -> Option<&'a str> {
    let wanted = value.trim_matches(|c| matches!(c, '"' | '“' | '”' | '\''));
    match wanted.parse::<usize>() {
        Ok(number) if (1..=options.len()).contains(&number) => Some(options[number - 1]),
        _ => options.iter().copied().find(|option| option.to_lowercase() == wanted.to_lowercase()),
    }
}

/// The reply's cards that carry a valid default, read as the app reads them: closed ```` ```choices ```` fences of
/// two or more options, whose `default:` names an option and whose `deadline:` is 1 minute to 7 days.
pub(crate) fn cards(text: &str) -> Vec<Card> {
    asked(text)
        .into_iter()
        .filter_map(|asked| {
            asked.default.map(|(option, minutes)| Card { ordinal: asked.ordinal, question: asked.question, option, minutes })
        })
        .collect()
}

/// One `choices` card of a reply, with or without a default (`card_life` keeps every card's lifecycle).
#[derive(Debug, PartialEq)]
pub(crate) struct Asked {
    /// Its place among the reply's `choices` fences.
    pub ordinal: i64,
    pub question: String,
    pub options: Vec<String>,
    /// The option its `recommended:` line names, if any.
    pub recommended: Option<String>,
    /// Its valid default and deadline in minutes, if any.
    pub default: Option<(String, i64)>,
}

/// Every `choices` card of a reply, read as the app reads them.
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
        let (mut chosen, mut minutes, mut recommended, mut defaulted) = (None, None, None, false);
        for line in &prompt {
            match field(line) {
                Some(("deadline", value)) => minutes = duration(value),
                Some(("recommended", value)) => recommended = named(&options, value),
                Some((_, value)) => (chosen, defaulted) = (named(&options, value), true),
                None => {}
            }
        }
        // With no `default:` line, the recommended option stands in, only when it may be sent without the person: a
        // recommendation that needs their OK leaves the card open, and is not a refused default.
        let chosen = if defaulted { chosen } else { recommended.filter(|option| safe_default(option)) };
        let default = match (chosen, minutes) {
            (Some(chosen), Some(minutes)) if (1..=MAX_MINUTES).contains(&minutes) => Some((chosen.to_owned(), minutes)),
            _ => None,
        };
        let asked: Vec<&str> = prompt.iter().copied().filter(|line| field(line).is_none()).collect();
        let question = if asked.is_empty() { prose.trim().to_owned() } else { asked.join(" ") };
        let question = if question.is_empty() { format!("Choice {} ({})", this + 1, options.join(" / ")) } else { question };
        let options = options.iter().map(|option| (*option).to_owned()).collect();
        found.push(Asked { ordinal: this, question, options, recommended: recommended.map(str::to_owned), default });
    }
    found
}

/// "45 min", "2 h", "1 h 30 min", as the app writes it.
pub(crate) fn span(minutes: i64) -> String {
    let (hours, rest) = (minutes / 60, minutes % 60);
    match (hours, rest) {
        (0, _) => format!("{minutes} min"),
        (_, 0) => format!("{hours} h"),
        _ => format!("{hours} h {rest} min"),
    }
}

/// The only defaults SwarmHub sends for the person, because silence is not consent: an option must be exactly one
/// of these, optionally followed by one reference (`#382`, `v0.8.153`), or a negation of one action ("Don't merge",
/// "Nie wydawaj"). Anything else is refused. The app mirrors these lists (`ChoiceFallback` in `ChatCards.swift`;
/// a test there reads this file).
/// Pure inaction: safe alone or with a reference.
pub(crate) const SAFE: [&str; 10] = [
    "hold", "wait", "do nothing", "not now", "postpone", "wstrzymaj", "poczekaj", "nic nie rób", "nie teraz", "odłóż",
];
/// Undoing something named: safe only with its reference ("Revert #382", "Cofnij v0.8.150").
pub(crate) const UNDO: [&str; 3] = ["revert", "roll back", "cofnij"];
pub(crate) const NEGATIONS: [&str; 2] = ["don't", "do not"];
pub(crate) const ACTIONS: [&str; 6] = ["merge", "release", "publish", "deploy", "push", "send"];
pub(crate) const PL_NEGATION: &str = "nie";
pub(crate) const PL_ACTIONS: [&str; 6] = ["merguj", "wydawaj", "publikuj", "wdrażaj", "wypychaj", "wysyłaj"];

/// `#382`, `382`-less forms excluded; `0.8.153`, `v0.8.153`, `v1.2`.
fn reference(token: &str) -> bool {
    if let Some(number) = token.strip_prefix('#') {
        return !number.is_empty() && number.chars().all(|c| c.is_ascii_digit());
    }
    let version = token.strip_prefix('v').unwrap_or(token);
    let parts: Vec<&str> = version.split('.').collect();
    (2..=4).contains(&parts.len()) && parts.iter().all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
}

/// Lowercase, one space between words, one trailing "." or "!" dropped.
fn normalise(option: &str) -> String {
    let joined = option.to_lowercase().replace(['’', '‘'], "'").split_whitespace().collect::<Vec<_>>().join(" ");
    joined.strip_suffix(['.', '!']).unwrap_or(&joined).trim_end().to_owned()
}

/// Whether an option may be sent as a default without the person: exactly `<safe> [<ref>]`, or
/// `don't|do not <action> [<ref>]`, or `nie <pl-action> [<ref>]`.
pub(crate) fn safe_default(option: &str) -> bool {
    let text = normalise(option);
    let rest_ok = |rest: &str| rest.is_empty() || rest.strip_prefix(' ').is_some_and(reference);
    let after = |lead: &str| text.strip_prefix(lead).filter(|rest| rest.is_empty() || rest.starts_with(' '));
    let with_reference = |rest: &str| rest.strip_prefix(' ').is_some_and(reference);
    if SAFE.iter().any(|safe| after(safe).is_some_and(rest_ok)) || UNDO.iter().any(|undo| after(undo).is_some_and(with_reference)) {
        return true;
    }
    let negated = |negations: &[&str], actions: &[&str]| {
        negations.iter().any(|negation| {
            after(negation).and_then(|rest| rest.strip_prefix(' ')).is_some_and(|rest| {
                match rest.split_once(' ') {
                    None => actions.contains(&rest),
                    Some((action, tail)) => actions.contains(&action) && reference(tail),
                }
            })
        })
    };
    negated(&NEGATIONS, &ACTIONS) || negated(&[PL_NEGATION], &PL_ACTIONS)
}

/// A question as written again later: same words, any case, spacing or end punctuation.
pub(crate) fn same_question(question: &str) -> String {
    let joined = question.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    joined.trim_end_matches(|c: char| "?.!:".contains(c) || c.is_whitespace()).to_owned()
}

/// What the bot is told, once, when its card's default was refused.
pub(crate) fn refused(option: &str) -> String {
    format!(
        "SwarmHub will not send the default of your last `choices` card, \"{option}\": a default is sent when the person does not answer, so it must be exactly one of: hold, wait, postpone, do nothing, not now (optionally with #N or vX.Y.Z); revert or roll back with #N or vX.Y.Z; or \"don't merge/release/publish/deploy/push/send\" (Polish: wstrzymaj, poczekaj, odłóż, nic nie rób, nie teraz, cofnij #N, \"nie wydawaj\" …). The card stays a normal question with no deadline. (The person did not write this.)"
    )
}

/// A bot's reply `reply` (journal id) of launch `key` ended: its cards with a default are recorded, their
/// deadline counted from the reply's end, and the bot's older cards still waiting are left (a card asked again is
/// defaulted once, as its newest form). A default that needs the person's OK is refused: recorded as `refused`,
/// and the bot is told once. Seeing the same reply again changes nothing.
pub(crate) fn record(ctx: &Ctx<'_>, bot: &Bot, key: &str, reply: i64, text: &str) -> rusqlite::Result<usize> {
    let cards = cards(&super::blocks::visible(text));
    if cards.is_empty() {
        return Ok(0);
    }
    let ended: i64 = ctx
        .db
        .query_row("SELECT at_ms FROM journal WHERE id=?1", [reply], |row| row.get(0))
        .optional()?
        .unwrap_or(ctx.now);
    let mut added = 0;
    for card in &cards {
        let refuse = !safe_default(&card.option);
        let inserted = ctx.db.execute(
            "INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?11,?10) ON CONFLICT(reply,card) DO NOTHING",
            params![bot.id, key, reply, card.ordinal, card.question, card.option, card.minutes, ended,
                    ended + card.minutes * 60_000, ctx.now, if refuse { "refused" } else { "waiting" }],
        )?;
        if inserted == 0 {
            continue;
        }
        // The same question asked again: only its newest card decides (a refused one leaves no default at all).
        let older: Vec<(i64, String)> = ctx
            .db
            .prepare_cached("SELECT id,question FROM bot_card_defaults WHERE bot=?1 AND state='waiting' AND reply<?2")?
            .query_map(params![bot.id, reply], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (old, question) in older {
            if same_question(&question) == same_question(&card.question) {
                ctx.db.execute(
                    "UPDATE bot_card_defaults SET state='superseded',settled_ms=?2 WHERE id=?1 AND state='waiting'",
                    params![old, ctx.now],
                )?;
            }
        }
        if refuse {
            rules::post(ctx, Post { bot: &bot.id, text: &refused(&card.option), cause: "note", ..Post::default() })?;
            continue;
        }
        added += 1;
    }
    Ok(added)
}

/// `record` for the reply reader: an error is logged and undone alone, and the reply is handled as if the card had
/// no default.
pub(crate) fn record_isolated(ctx: &Ctx<'_>, bot: &Bot, key: &str, reply: i64, text: &str) {
    if let Err(error) = ctx.db.execute_batch("SAVEPOINT card_record") {
        eprintln!("SwarmHub could not record a choice card's default ({error}); the card stays a plain question.");
        return;
    }
    let undo = match record(ctx, bot, key, reply, text) {
        Ok(_) => "RELEASE card_record",
        Err(error) => {
            eprintln!("SwarmHub could not record a choice card's default ({error}); the card stays a plain question.");
            "ROLLBACK TO card_record; RELEASE card_record"
        }
    };
    if let Err(error) = ctx.db.execute_batch(undo) {
        eprintln!("SwarmHub could not close the savepoint of a choice card's default ({error}).");
    }
}

/// What the bot's agent reads: the answer exactly as the app's click sends it (`modelText`: the quote, then the
/// option), and one line saying, as information, that nobody clicked it.
pub(crate) fn answer(bot_name: &str, question: &str, option: &str, minutes: i64) -> String {
    let quote: String = {
        let excerpt = question.trim();
        let count = excerpt.chars().count();
        if count > 1200 { format!("…{}", excerpt.chars().skip(count - 1200).collect::<String>()) } else { excerpt.to_owned() }
    };
    format!(
        "In reply to “{}: {quote}”\n{option}\n(The person didn't answer within {}. SwarmHub applied the card's safe default: {option}. This is not the person's consent: don't do anything that needs their OK because of it.)",
        bot_name,
        span(minutes)
    )
}

/// One tick's work, isolated: an error here is logged and undone alone, never the rest of the tick.
pub(crate) fn tick(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    if let Err(error) = ctx.db.execute_batch("SAVEPOINT card_defaults") {
        eprintln!("SwarmHub could not settle choice-card defaults ({error}); it will try again.");
        return Ok(());
    }
    match fire_due(ctx).and_then(|_| delivered(ctx)) {
        Ok(_) => ctx.db.execute_batch("RELEASE card_defaults"),
        Err(error) => {
            eprintln!("SwarmHub could not settle choice-card defaults ({error}); it will try again.");
            ctx.db.execute_batch("ROLLBACK TO card_defaults; RELEASE card_defaults")
        }
    }
}

/// Settles every card whose deadline has come, each once: the default is queued for the bot, or the card is left
/// because the person wrote to the bot after it, the bot spoke after the deadline, another default already went
/// to the bot after this card came, or the bot sleeps or is gone. Restart-safe: the state is in the table, and a
/// card is claimed by changing it from `waiting`. Returns how many defaults were queued.
pub(crate) fn fire_due(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    let due: Vec<(i64, String, i64, String, String, i64, i64, i64)> = ctx
        .db
        .prepare_cached(
            "SELECT id,bot,reply,question,option,minutes,due_ms,posted_ms FROM bot_card_defaults
             WHERE state='waiting' AND due_ms<=?1 ORDER BY due_ms,id LIMIT 64",
        )?
        .query_map([ctx.now], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut queued = 0;
    for (id, bot_id, reply, question, option, minutes, due_ms, posted_ms) in due {
        let settle = |state: &str, outbox: Option<i64>| {
            ctx.db.execute(
                "UPDATE bot_card_defaults SET state=?2,outbox=?3,settled_ms=?4 WHERE id=?1 AND state='waiting'",
                params![id, state, outbox, ctx.now],
            )
        };
        // Written before the rules changed, or by hand: an unsafe default is never sent.
        if !safe_default(&option) {
            ctx.db.execute(
                "UPDATE bot_card_defaults SET state='refused',settled_ms=?2 WHERE id=?1 AND state='waiting'",
                params![id, ctx.now],
            )?;
            continue;
        }
        let bot = super::one(ctx.db, &bot_id)?;
        let Some(bot) = bot.filter(|bot| !bot.sleeping) else {
            settle("gone", None)?;
            continue;
        };
        // A delivery being typed has its task in the journal a moment before the outbox row names it: wait for
        // the next tick rather than take it for the person writing.
        let in_flight: bool = ctx.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?1 AND task IS NULL AND state IN ('pending','typing'))",
            [&bot.id],
            |row| row.get(0),
        )?;
        if in_flight {
            continue;
        }
        // Anything the person typed into any session of this bot after the card (a click on it is one of them):
        // a task in the journal that the workspace did not type itself. A task the app types for a goal step
        // counts as the person too: that errs towards sending nothing.
        let answered: bool = ctx.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM journal l JOIN journal t
                ON t.id=l.id OR (t.core_id=l.core_id AND t.address=l.address AND t.created_ms=l.created_ms)
              WHERE l.launch_key IS NOT NULL AND l.agent=?1 AND t.kind='task' AND t.state!='not_sent' AND t.text!=''
                AND t.id>?2 AND NOT EXISTS(SELECT 1 FROM bot_outbox o WHERE o.task=t.id))",
            params![bot.agent_name, reply],
            |row| row.get(0),
        )?;
        if answered {
            settle("answered", None)?;
            continue;
        }
        // The bot spoke after the deadline (a check-in that already did the default, a new question): it moved on.
        // Or the same question's default already went to it after this card came.
        let spoke: bool = ctx.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM journal r JOIN journal l ON l.launch_key=r.reply_for
              WHERE l.agent=?1 AND r.kind='reply' AND r.id>?2 AND r.at_ms>=?3)",
            params![bot.agent_name, reply, due_ms],
            |row| row.get(0),
        )?;
        let answered_before: Vec<String> = ctx
            .db
            .prepare_cached(
                "SELECT question FROM bot_card_defaults WHERE bot=?1 AND id!=?2 AND state IN ('queued','sent') AND settled_ms>=?3",
            )?
            .query_map(params![bot.id, id, posted_ms], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let moved_on = spoke || answered_before.iter().any(|other| same_question(other) == same_question(&question));
        if moved_on {
            settle("superseded", None)?;
            continue;
        }
        let outbox = rules::post(
            ctx,
            Post { bot: &bot.id, text: &answer(&bot.name, &question, &option, minutes), cause: "note", ..Post::default() },
        )?;
        if settle("queued", Some(outbox))? == 1 {
            queued += 1;
        }
    }
    Ok(queued)
}

/// Defaults whose outbox row has been typed into the bot are shown as the person's answer ("Chosen automatically
/// after 45 min", `choice_default`); one whose row failed or was dropped (the bot was stuck at a prompt until the
/// row expired) is `expired` and shows nothing. Returns how many were shown.
pub(crate) fn delivered(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    let settled: Vec<(i64, String, i64, String, i64, String)> = ctx
        .db
        .prepare_cached(
            "SELECT d.id,d.bot,d.reply,d.option,d.minutes,o.state FROM bot_card_defaults d JOIN bot_outbox o ON o.id=d.outbox
             WHERE d.state='queued' AND o.state IN ('typed','failed','dropped') ORDER BY d.id",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)))?
        .collect::<Result<_, _>>()?;
    let mut shown = 0;
    for (id, bot, reply, option, minutes, outbox) in settled {
        let typed = outbox == "typed";
        let changed = ctx.db.execute(
            "UPDATE bot_card_defaults SET state=?2,settled_ms=?3 WHERE id=?1 AND state='queued'",
            params![id, if typed { "sent" } else { "expired" }, ctx.now],
        )?;
        if changed == 1 && typed {
            let line = format!("Chosen automatically after {}: {option}", span(minutes));
            let about = About { code: Some(CODE), journal: Some(reply), ..About::default() };
            rules::entry(ctx, &bot, "notice", &line, about, true, false)?;
            shown += 1;
        }
    }
    Ok(shown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{Settings, testing};
    use crate::history::History;

    const NOON: i64 = 1_800_000_000_000;
    const MINUTE: i64 = 60_000;
    const CARD: &str = "The release is blocked on the image.\n\n```choices\nPush the image, or release without the Browser Box?\n- Push the image (needs your OK)\n- Revert #382\ndefault: Revert #382\ndeadline: 45m\n```";

    #[test]
    fn cards_with_a_valid_default_are_read_as_the_app_reads_them() {
        assert_eq!(cards(CARD), vec![Card {
            ordinal: 0,
            question: "Push the image, or release without the Browser Box?".into(),
            option: "Revert #382".into(),
            minutes: 45,
        }]);
        let numbered = "Pick one.\n```choices\n- Yes\n- No\nDefault: 2\nDeadline: 1h30m\n```";
        assert_eq!(cards(numbered), vec![Card { ordinal: 0, question: "Pick one.".into(), option: "No".into(), minutes: 90 }]);
        // No default, an unknown option, no deadline, a deadline out of range, an open fence, another fence.
        for text in [
            "```choices\nGo?\n- A\n- B\n```",
            "```choices\nGo?\n- A\n- B\ndefault: C\ndeadline: 5m\n```",
            "```choices\nGo?\n- A\n- B\ndefault: A\n```",
            "```choices\nGo?\n- A\n- B\ndefault: A\ndeadline: 0\n```",
            "```choices\nGo?\n- A\n- B\ndefault: A\ndeadline: 8 days\n```",
            "```choices\nGo?\n- A\n- B\ndefault: A\ndeadline: 5m",
            "```text\nGo?\n- A\n- B\ndefault: A\ndeadline: 5m\n```",
        ] {
            assert!(cards(text).is_empty(), "{text}");
        }
        // The second card of a reply keeps its place among the reply's choices fences.
        let two = format!("```choices\nFirst?\n- A\n- B\n```\n{CARD}");
        assert_eq!(cards(&two)[0].ordinal, 1);
        assert_eq!((duration("45"), duration("2 hours"), duration("soon"), duration("5x")), (Some(45), Some(120), None, None));
        assert_eq!((duration("99999999999999999h"), duration("99999999999999999999"), duration("9999999m"), duration("10081m")), (None, None, None, None));
        assert_eq!((span(45), span(120), span(150)), ("45 min".into(), "2 h".into(), "2 h 30 min".into()));
    }

    #[test]
    fn a_cards_recommended_option_is_read_and_is_its_default_only_when_safe() {
        // The recommendation names an option (its text, any case, or its number) and leaves the question.
        let card = "```choices\nMerge #412 now?\n- Merge #412\n- Hold #412\nRecommended: hold #412\ndeadline: 45m\n```";
        let read = &asked(card)[0];
        assert_eq!(read.question, "Merge #412 now?");
        assert_eq!(read.recommended.as_deref(), Some("Hold #412"));
        // With a deadline and no `default:`, a safe recommended option is the default.
        assert_eq!(read.default, Some(("Hold #412".into(), 45)));
        assert_eq!(cards(card), vec![Card { ordinal: 0, question: "Merge #412 now?".into(), option: "Hold #412".into(), minutes: 45 }]);
        // An explicit default wins over the recommendation.
        let both = "```choices\nGo?\n- Merge #412\n- Hold\nrecommended: 1\ndefault: Hold\ndeadline: 5m\n```";
        assert_eq!((asked(both)[0].recommended.as_deref(), cards(both)[0].option.as_str()), (Some("Merge #412"), "Hold"));
        // A recommendation that needs the person's OK, or one with no deadline, is no default: the card stays open.
        for open in [
            "```choices\nGo?\n- Merge #412\n- Hold\nrecommended: Merge #412\ndeadline: 45m\n```",
            "```choices\nGo?\n- Merge #412\n- Hold\nrecommended: Hold\n```",
            "```choices\nGo?\n- Merge #412\n- Hold\nrecommended: Maybe\ndeadline: 45m\n```",
            // A `default:` that names no option is not replaced by a safe recommendation: when unsure, it stays open.
            "```choices\nGo?\n- Merge #412\n- Hold\nrecommended: Hold\ndefault: Maybe\ndeadline: 45m\n```",
        ] {
            assert!(cards(open).is_empty(), "{open}");
            assert_eq!(asked(open)[0].question, "Go?", "{open}");
        }
        assert_eq!(asked("```choices\nGo?\n- A\n- B\nrecommended: Maybe\n```")[0].recommended, None);
        // An unsafe recommendation is not a refused default: the bot asked for none, so it is told nothing.
        let f = Fixture::new();
        f.reply("```choices\nMerge #412?\n- Merge #412\n- Hold\nrecommended: Merge #412\ndeadline: 30m\n```", NOON);
        assert!(f.states().is_empty() && f.outbox().is_empty());
        f.reply(card, NOON + MINUTE);
        assert_eq!(f.states(), ["waiting"]);
    }

    #[test]
    fn the_bot_reads_the_answer_a_click_sends_and_that_nobody_clicked() {
        let text = answer("SwarmHub", "Push or revert?", "Revert #382", 45);
        assert!(text.starts_with("In reply to “SwarmHub: Push or revert?”\nRevert #382\n"), "{text}");
        assert!(text.contains("The person didn't answer within 45 min. SwarmHub applied the card's safe default: Revert #382."));
        assert!(text.contains("This is not the person's consent: don't do anything that needs their OK because of it."));
    }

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

        /// The person types into the bot's session (a click on a card arrives the same way).
        fn person(&self, text: &str) {
            let (task, _) = self.history.start_task("core", &self.terminal, text, None, false, &[]).unwrap();
            self.history.finish(task, crate::history::State::Sent, None, None).unwrap();
        }

        fn fire(&self, at: i64) -> usize {
            testing::at(&self.history, at, &self.set, fire_due)
        }

        /// The outbox rows end as `state` (typed into the agent, or dropped), then the next tick looks.
        fn outbox_ends(&self, state: &str, at: i64) -> usize {
            self.history.db().unwrap().execute("UPDATE bot_outbox SET state=?1,task=coalesce(task,-1)", [state]).unwrap();
            testing::at(&self.history, at, &self.set, delivered)
        }

        fn states(&self) -> Vec<String> {
            let db = self.history.db().unwrap();
            let mut statement = db.prepare("SELECT state FROM bot_card_defaults ORDER BY id").unwrap();
            statement.query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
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
    fn the_default_goes_out_once_at_the_deadline_counted_from_the_replys_end() {
        let f = Fixture::new();
        // The turn ran 20 minutes: the 45 count from its end.
        let reply = f.reply(CARD, NOON + 20 * MINUTE);
        assert_eq!(f.states(), ["waiting"]);
        assert_eq!(f.fire(NOON + 64 * MINUTE), 0);
        assert_eq!(f.fire(NOON + 65 * MINUTE), 1);
        assert_eq!(f.states(), ["queued"]);
        let typed = f.outbox();
        assert_eq!(typed.len(), 1);
        assert!(typed[0].starts_with("In reply to “Jarvis: Push the image, or release without the Browser Box?”\nRevert #382\n"), "{}", typed[0]);
        // Shown as the person's answer only once it was typed into the bot.
        assert!(f.shown().is_empty());
        assert_eq!(f.outbox_ends("typed", NOON + 66 * MINUTE), 1);
        assert_eq!(f.states(), ["sent"]);
        assert_eq!(f.shown(), vec![(Some(CODE.into()), "Chosen automatically after 45 min: Revert #382".into(), Some(reply))]);
        // Never twice: not on the next tick, not for the same reply seen again, not after a restart.
        assert_eq!(f.fire(NOON + 66 * MINUTE), 0);
        let bot = testing::bot(&f.history, "Jarvis");
        assert_eq!(testing::at(&f.history, NOON + 67 * MINUTE, &f.set, |ctx| record(ctx, &bot, &f.key, reply, CARD)), 0);
        let Fixture { _scratch: scratch, history, set, .. } = f;
        drop(history);
        let reopened = History::open_at(&scratch.path().join("workspace")).unwrap();
        assert_eq!(testing::at(&reopened, NOON + 90 * MINUTE, &set, fire_due), 0);
        let outbox: i64 = reopened.db().unwrap().query_row("SELECT count(*) FROM bot_outbox", [], |row| row.get(0)).unwrap();
        assert_eq!(outbox, 1);
    }

    #[test]
    fn any_message_of_the_person_after_the_card_cancels_its_default() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        f.person("Not now, I'll look at it in the morning.");
        assert_eq!(f.fire(NOON + 50 * MINUTE), 0);
        assert_eq!(f.states(), ["answered"]);
        assert!(f.outbox().is_empty() && f.shown().is_empty());
    }

    #[test]
    fn a_bot_that_spoke_after_the_deadline_has_moved_on() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        // A reply before the deadline (a helper's news) keeps the card open; one after it settles the card.
        f.reply("The helper finished the tests.", NOON + 10 * MINUTE);
        f.reply("Reverted #382 as the check-in said.", NOON + 50 * MINUTE);
        assert_eq!(f.fire(NOON + 51 * MINUTE), 0);
        assert_eq!(f.states(), ["superseded"]);
        assert!(f.outbox().is_empty());
    }

    #[test]
    fn a_default_that_needs_the_persons_ok_is_refused_and_the_bot_told_once() {
        for option in ["Revert #382", "Hold", "Hold v0.8.153", "Don't merge", "Do not deploy #412", "Wstrzymaj", "Nie wydawaj",
                       "Not now", "Revert #382.", "  roll   back  #9", "Don’t release v0.8.153!", "Nic nie rób", "Cofnij v0.8.150",
                       "Don't merge .", "Nie wydawaj .", "Hold v0.8.153 !", "Don't merge #412 ."] {
            assert!(safe_default(option), "{option}");
        }
        for option in ["Don't stop the deploy", "Nie wstrzymuj", "Keep going", "Skip review", "Cancel the hold", "Stop waiting",
                       "Hold — merge", "Hold. Merge", "Hold\nmerge", "Hold (then merge)", "Hold or merge", "Skip tests/merge",
                       "Hold +merge", "Revert #382 and redeploy", "Yes", "Tak", "Go ahead", "Merge and release #412", "OK", "",
                       "Hold the release", "Skip the push", "Revert #382 #383", "Hold v0.8.1.2.3", "Hold 382", "Don't merge it",
                       "Holding", "Revert#382", "Hold..", "Don't", "Cancel", "Skip it", "Revert", "Anuluj", "Roll back", "Cofnij",
                       "Don't merge  #", "Nic nie ro\u{301}b"] {
            assert!(!safe_default(option), "{option}");
        }
        assert_eq!(same_question("Merge #412 ?"), same_question("merge  #412?"));
        assert_eq!(same_question("Merge ? ."), same_question("Merge"));
        let f = Fixture::new();
        let card = "```choices\nMerge #412?\n- Merge and release #412\n- Hold\ndefault: Merge and release #412\ndeadline: 30m\n```";
        let reply = f.reply(card, NOON);
        assert_eq!(f.states(), ["refused"]);
        let told = f.outbox();
        assert_eq!(told.len(), 1);
        assert!(told[0].contains("\"Merge and release #412\": a default is sent when the person does not answer"), "{}", told[0]);
        let bot = testing::bot(&f.history, "Jarvis");
        testing::at(&f.history, NOON + MINUTE, &f.set, |ctx| record(ctx, &bot, &f.key, reply, card));
        assert_eq!(f.outbox().len(), 1, "told once");
        f.outbox_ends("typed", NOON + 2 * MINUTE);
        assert_eq!(f.fire(NOON + 40 * MINUTE), 0);
        assert!(f.shown().is_empty());
    }

    #[test]
    fn a_card_asked_again_is_defaulted_once() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        f.reply(CARD, NOON + 10 * MINUTE);
        assert_eq!(f.states(), ["superseded", "waiting"]);
        // The newest one goes out at its own deadline (counted from its reply), once.
        assert_eq!(f.fire(NOON + 54 * MINUTE), 0);
        assert_eq!(f.fire(NOON + 55 * MINUTE), 1);
        assert_eq!(f.outbox().len(), 1);
        // A card posted before a default already sent to the bot is left, even if it was still waiting.
        let bot = testing::bot(&f.history, "Jarvis");
        testing::at(&f.history, NOON + 56 * MINUTE, &f.set, |ctx| {
            ctx.db.execute("INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
                VALUES (?1,?2,999999,0,'push the image,  or release without the browser box','Hold',5,?3,?4,'waiting',?3)", params![bot.id, f.key, NOON + 20 * MINUTE, NOON + 25 * MINUTE])
        });
        f.outbox_ends("typed", NOON + 57 * MINUTE);
        assert_eq!(f.fire(NOON + 58 * MINUTE), 0);
        assert_eq!(f.states(), ["superseded", "sent", "superseded"]);
    }

    #[test]
    fn only_the_same_question_asked_again_is_superseded() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        // Another question keeps its own default.
        f.reply("```choices\nRun the slow tests tonight?\n- Run them\n- Hold\ndefault: Hold\ndeadline: 2h\n```", NOON + MINUTE);
        assert_eq!(f.states(), ["waiting", "waiting"]);
        // The first question again, now with a default that needs the person: refused, and the older default goes too.
        f.reply(&CARD.replace("default: Revert #382", "default: Push the image (needs your OK)"), NOON + 2 * MINUTE);
        assert_eq!(f.states(), ["superseded", "waiting", "refused"]);
    }

    #[test]
    fn every_state_the_code_writes_is_allowed_by_the_table() {
        let f = Fixture::new();
        let db = f.history.db().unwrap();
        for (index, state) in ["waiting", "queued", "sent", "expired", "answered", "superseded", "gone", "refused"].iter().enumerate() {
            db.execute("INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
                VALUES ('jarvis-id','k',?1,0,'Q','Hold',5,0,0,?2,0)", params![index as i64 + 1, state]).unwrap();
        }
        assert!(db.execute("INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
            VALUES ('jarvis-id','k',99,0,'Q','Hold',5,0,0,'other',0)", []).is_err());
    }

    #[test]
    fn a_card_that_cannot_be_recorded_does_not_stop_the_reply() {
        let f = Fixture::new();
        f.history.db().unwrap().execute_batch("ALTER TABLE bot_card_defaults RENAME COLUMN question TO broken").unwrap();
        // The reply is still handled (on_reply returns, its other work stays); the card is only logged.
        let card = |f: &Fixture| {
            f.person("Can we release tonight?");
            f.reply(CARD, NOON);
            let db = f.history.db().unwrap();
            let count = |table: &str| db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get::<_, i64>(0)).unwrap();
            (count("bot_history"), count("bot_state"), count("bot_outbox"))
        };
        let broken = card(&f);
        let fine = Fixture::new();
        assert_eq!(broken, card(&fine));
        assert!(broken != (0, 0, 0), "the reply did some work: {broken:?}");
        f.history.db().unwrap().execute_batch("ALTER TABLE bot_card_defaults RENAME COLUMN broken TO question").unwrap();
        assert!(f.states().is_empty());
    }

    #[test]
    fn a_sleeping_bot_or_an_expired_delivery_shows_nothing() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        let bot = testing::bot(&f.history, "Jarvis");
        testing::set_sleeping(&f.history.db().unwrap(), &bot, true, NOON + MINUTE).unwrap();
        assert_eq!(f.fire(NOON + 50 * MINUTE), 0);
        assert_eq!(f.states(), ["gone"]);
        assert!(f.outbox().is_empty());

        let f = Fixture::new();
        f.reply(CARD, NOON);
        assert_eq!(f.fire(NOON + 45 * MINUTE), 1);
        // The bot sat at a prompt until the row gave up.
        assert_eq!(f.outbox_ends("dropped", NOON + 90 * MINUTE), 0);
        assert_eq!(f.states(), ["expired"]);
        assert!(f.shown().is_empty());
    }

    #[test]
    fn a_delivery_being_typed_is_not_the_person_writing() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        // A check-in is queued and its task is in the journal, but the outbox row does not name it yet.
        testing::at(&f.history, NOON + MINUTE, &f.set, |ctx| {
            rules::post(ctx, Post { bot: "jarvis-id", text: "Check-in.", cause: "note", ..Post::default() })
        });
        f.person("Check-in.");
        assert_eq!(f.fire(NOON + 50 * MINUTE), 0);
        assert_eq!(f.states(), ["waiting"]);
        // Once linked, it is the workspace's own task: the default goes out.
        let db = f.history.db().unwrap();
        let task: i64 = db.query_row("SELECT max(id) FROM journal WHERE kind='task'", [], |row| row.get(0)).unwrap();
        db.execute("UPDATE bot_outbox SET state='typed',task=?1", [task]).unwrap();
        drop(db);
        assert_eq!(f.fire(NOON + 51 * MINUTE), 1);
    }

    #[test]
    fn an_error_here_does_not_undo_the_rest_of_the_tick() {
        let f = Fixture::new();
        f.reply(CARD, NOON);
        let kept = testing::at(&f.history, NOON + 50 * MINUTE, &f.set, |ctx| {
            let id = rules::post(ctx, Post { bot: "jarvis-id", text: "Other work of the tick.", cause: "note", ..Post::default() })?;
            ctx.db.execute_batch("ALTER TABLE bot_outbox RENAME COLUMN text TO broken")?;
            tick(ctx)?;
            ctx.db.execute_batch("ALTER TABLE bot_outbox RENAME COLUMN broken TO text")?;
            Ok(id)
        });
        let db = f.history.db().unwrap();
        let text: String = db.query_row("SELECT text FROM bot_outbox WHERE id=?1", [kept], |row| row.get(0)).unwrap();
        assert_eq!(text, "Other work of the tick.");
        drop(db);
        assert_eq!(f.states(), ["waiting"]);
    }

    #[test]
    fn an_unsafe_default_written_into_the_table_is_never_sent() {
        let f = Fixture::new();
        let bot = testing::bot(&f.history, "Jarvis");
        testing::at(&f.history, NOON, &f.set, |ctx| {
            ctx.db.execute("INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,posted_ms,due_ms,state,created_ms)
                VALUES (?1,?2,1,0,'Ship it?','Merge and release #412',5,?3,?4,'waiting',?3)", params![bot.id, f.key, NOON, NOON + 5 * MINUTE])
        });
        assert_eq!(f.fire(NOON + 10 * MINUTE), 0);
        assert_eq!(f.states(), ["refused"]);
        assert!(f.outbox().is_empty());
    }
}
