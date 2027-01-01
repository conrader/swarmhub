//! The messages between bots, as rows. Every function here runs inside one transaction (`Ctx`), checks a rule of
//! `docs/bot-communication.md`, and writes what follows from it: the message, a line in each bot's history, and
//! what is to be typed into an agent (`bot_outbox`, which `desk` empties). Nothing here waits or talks to Core.
//!
//! - Three kinds: an ask is open until it is answered, declined or not answered in time; a tell is sent and
//!   done; a hand-off is open until it is accepted, declined or not accepted in time, and accepted until its
//!   result is reported.
//! - One owner: a piece of work (`bot_work`) belongs to the bot that started it until another bot accepts a
//!   hand-off of it. Only the owner hands it off, and to one bot at a time.
//! - The limits: so many messages between the same two bots about one piece of work and so many new messages per bot in a while. A reply, an acceptance or a refusal of
//!   something that is still open always goes through, so nothing is left hanging because of a limit.
//! - When the person ends a bot's exchanges, every exchange it is part of ends, and the bots that waited are
//!   told. When only its session ends (a stop or a restart), its asks end but its hand-offs stay open: one it
//!   received is given back to it on its next turn, and its sender is told once. The person may cancel one.

use super::{Bot, Ctx, blocks, goals, missions, notes, plans};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Ask,
    Tell,
    Handoff,
}

impl Kind {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "ask" => Some(Self::Ask),
            "tell" => Some(Self::Tell),
            "handoff" => Some(Self::Handoff),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Tell => "tell",
            Self::Handoff => "handoff",
        }
    }
}

/// A kind as a sentence says it.
fn word(kind: &str) -> &str {
    if kind == "handoff" { "hand-off" } else { kind }
}

pub(crate) enum Closing<'a> {
    Reply(&'a str),
    Accept,
    Decline(&'a str),
}

/// Why a bot was taken out of its exchanges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    /// The person ended the bot's exchanges.
    Person,
    /// The bot's session was ended only to start a fresh one (the app's Restart, or a sign-in):
    /// its asks end, its open hand-offs stay open and one it received is given back on its next turn.
    Session,
    /// SwarmHub ended the bot's agent because it waited at a prompt nobody could answer. Like `Session` for its
    /// asks and hand-offs, with its own wording.
    Prompt,
    Switch,
    Removed,
}

impl Why {
    fn clause(self) -> &'static str {
        match self {
            Self::Person => "was stopped by the person",
            Self::Session => "had its session restarted",
            Self::Prompt => "was ended by SwarmHub while it waited at a prompt nobody could answer",
            Self::Switch => "may no longer message other bots (the person turned that off)",
            Self::Removed => "was removed by the person",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Message {
    pub id: i64,
    pub work: i64,
    pub kind: String,
    pub sender: String,
    pub receiver: String,
    pub text: String,
    pub about: Option<i64>,
    pub state: String,
    pub via: String,
    pub sent_ms: i64,
    pub delivered_ms: Option<i64>,
    pub deadline_ms: Option<i64>,
    pub ended_ms: Option<i64>,
}

const MESSAGE: &str =
    "id,work,kind,sender,receiver,text,about,state,via,sent_ms,delivered_ms,
     max(deadline_ms,coalesce((SELECT until_ms FROM bot_handoff_busy WHERE message=bot_messages.id),0)),ended_ms";

fn read_message(row: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        work: row.get(1)?,
        kind: row.get(2)?,
        sender: row.get(3)?,
        receiver: row.get(4)?,
        text: row.get(5)?,
        about: row.get(6)?,
        state: row.get(7)?,
        via: row.get(8)?,
        sent_ms: row.get(9)?,
        delivered_ms: row.get(10)?,
        deadline_ms: row.get(11)?,
        ended_ms: row.get(12)?,
    })
}

pub(crate) fn message(db: &Connection, id: i64) -> rusqlite::Result<Option<Message>> {
    db.prepare_cached(&format!("SELECT {MESSAGE} FROM bot_messages WHERE id=?1"))?
        .query_row([id], read_message)
        .optional()
}

struct Work {
    id: i64,
    owner: String,
    origin: String,
    chain: Vec<String>,
    state: String,
    ended_why: Option<String>,
}

fn work(db: &Connection, id: i64) -> rusqlite::Result<Work> {
    db.query_row(
        "SELECT id,owner,origin,chain,state,ended_why FROM bot_work WHERE id=?1",
        [id],
        |row| {
            Ok(Work {
                id: row.get(0)?,
                owner: row.get(1)?,
                origin: row.get(2)?,
                chain: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or_default(),
                state: row.get(4)?,
                ended_why: row.get(5)?,
            })
        },
    )
}

/// What a line in a bot's history is about, beside its text.
#[derive(Default)]
pub(crate) struct About<'a> {
    pub code: Option<&'a str>,
    pub message: Option<i64>,
    pub journal: Option<i64>,
    pub checkin: Option<i64>,
    pub promise: Option<i64>,
}

/// Adds a line to a bot's history. `unread` raises the bot's unread mark; `notify` a notification as well,
/// unless the bot's Notifications switch is off.
pub(crate) fn entry(
    ctx: &Ctx<'_>,
    bot: &str,
    kind: &str,
    text: &str,
    about: About<'_>,
    unread: bool,
    notify: bool,
) -> rusqlite::Result<i64> {
    ctx.db.query_row(
        "INSERT INTO bot_history (bot,kind,text,at_ms,unread,notify,code,message,journal,checkin,promise)
         VALUES (?1,?2,?3,?4,?5,
                 ?6 AND coalesce((SELECT notifications FROM bots WHERE id=?1),1),
                 ?7,?8,?9,?10,?11) RETURNING id",
        params![
            bot,
            kind,
            text,
            ctx.now,
            unread,
            notify,
            about.code,
            about.message,
            about.journal,
            about.checkin,
            about.promise
        ],
        |row| row.get(0),
    )
}

/// Something to type into a bot's agent.
#[derive(Default)]
pub(crate) struct Post<'a> {
    pub bot: &'a str,
    pub text: &'a str,
    pub cause: &'a str,
    pub message: Option<i64>,
    pub work: Option<i64>,
    pub checkin: Option<i64>,
    pub promise: Option<i64>,
    pub quiet: bool,
    /// The goal this is a step of (`goals`).
    pub goal: Option<i64>,
    /// The mission this is a cycle of (`missions`).
    pub mission: Option<i64>,
    /// It does not wake the bot: it rides with the bot's next task, or goes alone once it is six hours old.
    pub deferred: bool,
}

fn is_non_urgent_sleeping_cause(cause: &str, goal: Option<i64>, mission: Option<i64>) -> bool {
    goal.is_none()
        && mission.is_none()
        && matches!(cause, "note" | "tell" | "checkin" | "notice")
}

pub(crate) fn post(ctx: &Ctx<'_>, post: Post<'_>) -> rusqlite::Result<i64> {
    let skip_sleeping = is_non_urgent_sleeping_cause(post.cause, post.goal, post.mission)
        && ctx
            .db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM bots WHERE id=?1 AND sleeping=1)",
                [post.bot],
                |row| row.get::<_, bool>(0),
            )?;
    let (state, detail) = if skip_sleeping {
        ("dropped", Some("Skipped while bot is sleeping."))
    } else if post.deferred {
        ("deferred", None)
    } else {
        ("pending", None)
    };
    ctx.db.query_row(
        "INSERT INTO bot_outbox (bot,text,cause,message,work,checkin,promise,quiet,created_ms,give_up_ms,delivery_receipt,goal,mission,state,detail)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,CASE WHEN ?3 IN ('message','outcome','checkin') THEN 'unsent' END,?11,?12,?13,?14) RETURNING id",
        params![
            post.bot,
            post.text,
            post.cause,
            post.message,
            post.work,
            post.checkin,
            post.promise,
            post.quiet,
            ctx.now,
            ctx.now + seconds(ctx.set.deliver_seconds),
            post.goal,
            post.mission,
            state,
            detail
        ],
        |row| row.get(0),
    )
}

pub(crate) fn seconds(count: u64) -> i64 {
    i64::try_from(count.saturating_mul(1_000)).unwrap_or(i64::MAX)
}

/// Plain text of at most `limit` characters, or `None` when nothing is left.
pub(crate) fn clean(text: &str, limit: usize) -> Option<String> {
    let text: String = text
        .trim()
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(limit)
        .collect();
    (!text.trim().is_empty()).then_some(text)
}

fn same_name(one: &str, other: &str) -> bool {
    notes::line(one).to_lowercase() == notes::line(other).to_lowercase()
}

/// The bot `to` names for `sender`: by its name, whatever the case, or by its agent's name.
fn named(db: &Connection, sender: &Bot, to: &str) -> rusqlite::Result<Result<Bot, String>> {
    let others: Vec<Bot> = super::all(db)?
        .into_iter()
        .filter(|bot| bot.id != sender.id)
        .collect();
    let mut matches: Vec<&Bot> = others
        .iter()
        .filter(|bot| same_name(&bot.name, to))
        .collect();
    if matches.is_empty() {
        matches = others
            .iter()
            .filter(|bot| bot.agent_name == to || bot.id == to)
            .collect();
    }
    let open: Vec<String> = others
        .iter()
        .filter(|bot| bot.takes_messages && !bot.sleeping)
        .map(|bot| format!("\"{}\"", notes::line(&bot.name)))
        .collect();
    let roster = if open.is_empty() {
        "No bot here takes messages right now.".to_owned()
    } else {
        format!("Bots you can write to: {}.", open.join(", "))
    };
    let to = notes::line(to).chars().take(40).collect::<String>();
    Ok(match matches.as_slice() {
        [] => Err(format!(
            "No bot named \"{to}\" can be written to here, so nothing was sent. {roster}"
        )),
        [one] => Ok((*one).clone()),
        _ => Err(format!(
            "More than one bot here is named \"{to}\", so nothing was sent. Tell the person: they have to rename one."
        )),
    })
}

/// The launch's own row by its key, the later tasks by the session index. As one join with an OR, SQLite walked every
/// task in the journal through `by_kind`, for seconds and under the writer's mutex, when the session had no task yet.
pub(crate) const NEWEST_TASK: &str =
    "SELECT max(id) FROM (
        SELECT t.id FROM journal t
         WHERE t.launch_key=?1 AND t.kind='task' AND t.state!='not_sent' AND t.detail IS NOT 'fast_desk_direct'
           AND t.detail IS NOT 'fast_desk_action' AND t.detail IS NOT 'quota_choice' AND t.text!='' AND t.id<?2
        UNION ALL
        SELECT max(t.id) FROM journal l CROSS JOIN journal t
            ON t.core_id=l.core_id AND t.address=l.address AND t.created_ms=l.created_ms
         WHERE l.launch_key=?1 AND +t.kind='task' AND t.state!='not_sent' AND t.detail IS NOT 'fast_desk_direct'
           AND t.detail IS NOT 'fast_desk_action' AND t.detail IS NOT 'quota_choice' AND t.text!='' AND t.id<?2
     )";

/// The newest task typed into the session of this launch, before the row `before` when one is given.
pub(crate) fn newest_task(
    db: &Connection,
    key: &str,
    before: Option<i64>,
) -> rusqlite::Result<Option<i64>> {
    db.prepare_cached(NEWEST_TASK)?
        .query_row(params![key, before.unwrap_or(i64::MAX)], |row| row.get(0))
}

/// Marks the session's newest task as having been steered by a direct message from the person,
/// so subsequent bot commands during that turn start fresh person-owned work instead of inheriting
/// a prior bot-to-bot exchange.
pub(crate) fn note_person_steer(db: &Connection, key: &str) -> rusqlite::Result<()> {
    if let Some(task) = newest_task(db, key, None)? {
        db.execute(
            "INSERT OR REPLACE INTO bot_state(key,value) VALUES(?1,'1')",
            [format!("person_steered:{task}")],
        )?;
    }
    if let super::Who::Bot(bot) = super::of_launch(db, key)? {
        let _ = super::missions::reset_backoff(db, &bot.id, crate::history::now());
    }
    Ok(())
}

/// The piece of work a new message of `sender` belongs to. A message sent while answering something another
/// bot or the workspace sent about a piece of work belongs to that work — unless the person steered the
/// turn directly, or the delivered foreign message (e.g. an ask from another bot) was already answered or
/// closed. Anything else (a turn the person started, a steered direct message, a check-in) starts a new
/// piece of work owned by `sender`, which further messages of the same turn join.
fn work_for(ctx: &Ctx<'_>, sender: &Bot, task: Option<i64>) -> rusqlite::Result<Work> {
    let steered = match task {
        Some(task) => ctx.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key=?1)",
            [format!("person_steered:{task}")],
            |row| row.get::<_, bool>(0),
        )?,
        None => false,
    };
    let caused: Option<(String, Option<i64>, Option<i64>)> = match task {
        Some(task) if !steered => ctx
            .db
            .query_row(
                "SELECT cause,work,message FROM bot_outbox WHERE task=?1",
                [task],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?,
        _ => None,
    };
    let mut stale_foreign_message = false;
    if let Some((cause, Some(id), msg_id)) = &caused {
        let existing = work(ctx.db, *id)?;
        stale_foreign_message = cause == "message"
            && existing.owner != sender.id
            && match msg_id {
                Some(mid) => {
                    let state: Option<String> = ctx
                        .db
                        .query_row("SELECT state FROM bot_messages WHERE id=?1", [mid], |row| {
                            row.get(0)
                        })
                        .optional()?;
                    !matches!(state.as_deref(), Some("open" | "accepted" | "stopped"))
                }
                None => false,
            };
        if !stale_foreign_message {
            return Ok(existing);
        }
    }
    let known: Option<i64> = ctx
        .db
        .query_row(
            // Without a task to go by, a piece of work that was ended is not taken up again.
            "SELECT id FROM bot_work WHERE started_by=?1 AND anchor IS ?2 AND (state='open' OR ?2 IS NOT NULL)
               AND (NOT ?3 OR (owner=?1 AND state='open'))
             ORDER BY id DESC LIMIT 1",
            params![sender.id, task, steered],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = known {
        return work(ctx.db, id);
    }
    let origin = if steered || stale_foreign_message {
        "person"
    } else {
        match (&caused, task) {
            (Some((cause, _, _)), _) => cause.as_str(),
            (None, Some(_)) => "person",
            (None, None) => "none",
        }
    };
    let id: i64 = ctx.db.query_row(
        "INSERT INTO bot_work (started_by,owner,origin,anchor,chain,started_ms) VALUES (?1,?1,?2,?3,?4,?5) RETURNING id",
        params![
            sender.id,
            origin,
            task,
            serde_json::to_string(&[&sender.id]).unwrap_or_default(),
            ctx.now
        ],
        |row| row.get(0),
    )?;
    work(ctx.db, id)
}

enum Limit {
    Pair { first_message: i64 },
    Rate { work: i64 },
}

/// A pair notice belongs to one exchange. Rate notices expire with the sender's window.
fn limit_line(ctx: &Ctx<'_>, bot: &str, limit: Limit, text: &str) -> rusqlite::Result<()> {
    let (code, message) = match limit {
        Limit::Pair { first_message } => {
            let said: bool = ctx.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_history WHERE bot=?1 AND code='limit_pair' AND message=?2)",
                params![bot, first_message], |row| row.get(0),
            )?;
            if said {
                return Ok(());
            }
            ("limit_pair", Some(first_message))
        }
        Limit::Rate { work } => {
            let said: bool = ctx.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_history WHERE bot=?1 AND code='limit_rate' AND at_ms>?3
                   AND (message IS NULL OR message IN (SELECT id FROM bot_messages WHERE work=?2)))",
                params![bot, work, ctx.now - seconds(ctx.set.window_seconds)], |row| row.get(0),
            )?;
            if said {
                return Ok(());
            }
            let last = ctx.db.query_row(
                "SELECT max(id) FROM bot_messages WHERE work=?1", [work], |row| row.get(0),
            )?;
            ("limit_rate", last)
        }
    };
    entry(
        ctx, bot, "notice", text,
        About { code: Some(code), message, ..About::default() },
        true, true,
    )?;
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Sent {
    /// The message's number, which `text` also says.
    pub id: i64,
    /// What the sending agent reads.
    pub text: String,
    /// False when an event ID replay returned a message that was already sent.
    created: bool,
}

#[derive(Debug)]
pub(crate) enum SendRefusal {
    PairLimit { reason: String, work: i64, peer: String },
    /// The sender is at its message limit.
    Rate(String),
    Other(String),
}

impl SendRefusal {
    pub(crate) fn text(self) -> String {
        match self {
            Self::PairLimit { reason, .. } | Self::Rate(reason) | Self::Other(reason) => reason,
        }
    }
}

/// Count both directions on just this work. The first message is a stable reference for the pair.
fn pair_traffic(db: &Connection, work: i64, a: &str, b: &str) -> rusqlite::Result<(u32, i64)> {
    db.query_row(
        "SELECT count(*),coalesce(min(id),0) FROM bot_messages WHERE work=?1
           AND ((sender=?2 AND receiver=?3) OR (sender=?3 AND receiver=?2))",
        params![work, a, b],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

/// Sends an ask, a tell or a hand-off from `sender` to the bot named `to`. `task` is the newest task of the
/// sender's session (`newest_task`), which says what piece of work this is about. An `Err` is a refusal in
/// words for the sender; nothing was sent then.
pub(crate) fn send(
    ctx: &Ctx<'_>,
    sender: &Bot,
    task: Option<i64>,
    kind: Kind,
    to: &str,
    text: &str,
    via: &str,
) -> rusqlite::Result<Result<Sent, SendRefusal>> {
    send_with_options(ctx, sender, task, kind, to, text, via, &Default::default())
}

pub(crate) fn send_with_options(
    ctx: &Ctx<'_>,
    sender: &Bot,
    task: Option<i64>,
    kind: Kind,
    to: &str,
    text: &str,
    via: &str,
    options: &super::cli::TellOptions,
) -> rusqlite::Result<Result<Sent, SendRefusal>> {
    if let Err(why) = options.validate() {
        return Ok(Err(SendRefusal::Other(why)));
    }
    if kind != Kind::Tell && (options.informational || options.alert) {
        return Ok(Err(SendRefusal::Other("Delivery options apply only to tells.".into())));
    }
    if to.trim() == "*" && kind != Kind::Tell {
        return Ok(Err(SendRefusal::Other("Only a tell can go to every bot.".into())));
    }
    if !sender.may_message {
        return Ok(Err(SendRefusal::Other("The person turned off messages to other bots for you, so nothing was sent. Ask the person instead.".into())));
    }
    if options.informational && text.trim().chars().count() > blocks::MESSAGE_CHARS {
        return Ok(Err(SendRefusal::Other("An informational tell accepts up to 4000 characters.".into())));
    }
    let Some(text) = clean(text, blocks::MESSAGE_CHARS) else {
        return Ok(Err(SendRefusal::Other(
            "Write what to send: plain text, up to 4000 characters.".into(),
        )));
    };
    if to.trim() == "*" {
        return everyone(ctx, sender, task, &text, via, options);
    }
    let receiver = match named(ctx.db, sender, to)? {
        Ok(receiver) => receiver,
        Err(refusal) => return Ok(Err(SendRefusal::Other(refusal))),
    };
    deliver(ctx, sender, task, kind, &receiver, &text, via, options, Group::Alone)
}

/// How a message relates to the others of one tell-everyone.
#[derive(Clone, Copy)]
enum Group {
    /// An ordinary message: it counts against the rate limit.
    Alone,
    /// A tell-everyone that has not created a row yet: the first row counts, the rest are free.
    Opening,
    /// The rows after the first one, which share its group and are not counted again.
    Following(i64),
    /// A new bot's first brief (`brief`): it counts like an ordinary message, but is a piece of work of its own.
    Brief { by_person: bool },
}

/// Hands `receiver`, a bot that was just created, its first brief from the bot that created or proposed it.
/// A hand-off, because a tell does not wake its receiver. Each brief is its own piece of work: two bots
/// created together would otherwise share one, which can be handed to a single bot at a time.
/// `by_person`: the person approved the bot together with this brief.
pub(crate) fn brief(
    ctx: &Ctx<'_>,
    sender: &Bot,
    receiver: &Bot,
    text: &str,
    by_person: bool,
) -> rusqlite::Result<Result<Sent, SendRefusal>> {
    if !sender.may_message {
        return Ok(Err(SendRefusal::Other(
            "the person turned off messages to other bots for you.".into(),
        )));
    }
    // `clean` would cut a longer text off without a word.
    let text = match clean(text, blocks::MESSAGE_CHARS) {
        Some(cleaned) if text.trim().chars().count() <= blocks::MESSAGE_CHARS => cleaned,
        _ => {
            return Ok(Err(SendRefusal::Other(
                "a brief is plain text of up to 4000 characters.".into(),
            )));
        }
    };
    deliver(
        ctx,
        sender,
        None,
        Kind::Handoff,
        receiver,
        &text,
        "command",
        &Default::default(),
        Group::Brief { by_person },
    )
}

/// A piece of work for one brief. No journal row has the id 0, so neither a later message sent without a task
/// nor one sent in a turn takes this work up again.
fn brief_work(ctx: &Ctx<'_>, sender: &Bot, by_person: bool) -> rusqlite::Result<Work> {
    let id: i64 = ctx.db.query_row(
        "INSERT INTO bot_work (started_by,owner,origin,anchor,chain,started_ms) VALUES (?1,?1,?2,0,?3,?4) RETURNING id",
        params![
            sender.id,
            if by_person { "person" } else { "none" },
            serde_json::to_string(&[&sender.id]).unwrap_or_default(),
            ctx.now
        ],
        |row| row.get(0),
    )?;
    work(ctx.db, id)
}

/// A tell to every other bot that takes messages and is awake. Each recipient gets exactly what a single tell
/// would give it; the whole counts once against the rate limit. A recipient that cannot be written to (its pair
/// limit, an event ID clash) is skipped and named in the answer; if no one could be written to, the first reason
/// is the refusal.
fn everyone(
    ctx: &Ctx<'_>,
    sender: &Bot,
    task: Option<i64>,
    text: &str,
    via: &str,
    options: &super::cli::TellOptions,
) -> rusqlite::Result<Result<Sent, SendRefusal>> {
    let receivers: Vec<Bot> = super::all(ctx.db)?
        .into_iter()
        .filter(|bot| bot.id != sender.id && bot.takes_messages && !bot.sleeping)
        .collect();
    if receivers.is_empty() {
        return Ok(Err(SendRefusal::Other("No other bot takes messages right now, so nothing was sent.".into())));
    }
    let mut group = Group::Opening;
    let (mut first, mut reached) = (None, 0);
    let (mut skipped, mut why): (Vec<String>, Option<SendRefusal>) = (Vec::new(), None);
    for receiver in &receivers {
        match deliver(ctx, sender, task, Kind::Tell, receiver, text, via, options, group)? {
            Ok(sent) => {
                first.get_or_insert(sent.id);
                reached += 1;
                if let (Group::Opening, true) = (group, sent.created) {
                    group = Group::Following(sent.id);
                }
            }
            Err(refusal) => {
                if matches!(group, Group::Opening) && reached == 0 && matches!(refusal, SendRefusal::Rate(_)) {
                    return Ok(Err(refusal));
                }
                skipped.push(format!("\"{}\"", notes::line(&receiver.name)));
                why.get_or_insert(refusal);
            }
        }
    }
    let Some(first) = first else {
        return Ok(Err(why.unwrap_or_else(|| SendRefusal::Other("Nothing was sent.".into()))));
    };
    let mut text = format!("Sent tell #{first} to {reached} bots. No answer will come.");
    if !skipped.is_empty() {
        text.push_str(&format!(" Not sent to {}.", skipped.join(", ")));
    }
    Ok(Ok(Sent { id: first, text, created: true }))
}

/// Identical tells (same sender, receiver, normalized text) within this window are suppressed cleanly.
pub(crate) const TELL_DEDUPE_WINDOW_MS: i64 = 5 * 60 * 1_000;

fn normalize_tell_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) const RECENT_TELLS: &str =
    "SELECT m.id, m.text
             FROM bot_messages m
             CROSS JOIN bot_outbox o ON o.message=m.id AND o.cause='message'
             WHERE m.kind='tell' AND m.sender=?1 AND m.receiver=?2 AND m.sent_ms>=?3
               AND o.state NOT IN ('dropped','failed')
               AND NOT EXISTS (SELECT 1 FROM bot_history h WHERE h.message=m.id AND h.bot=m.receiver
                               AND h.kind='message' AND h.notify=1)
               AND NOT EXISTS (SELECT 1 FROM bot_fyi_events e WHERE e.sender=?1 AND e.receiver=?2 AND e.message=m.id)
             ORDER BY m.id DESC LIMIT 32";

pub(crate) const SENT_IN_WINDOW: &str =
    "SELECT count(DISTINCT coalesce((SELECT group_id FROM bot_message_groups WHERE message=bot_messages.id),id)) FROM bot_messages WHERE sender=?1 AND kind IN ('ask','tell','handoff') AND sent_ms>?2";

#[allow(clippy::too_many_arguments)]
fn deliver(
    ctx: &Ctx<'_>,
    sender: &Bot,
    task: Option<i64>,
    kind: Kind,
    receiver: &Bot,
    text: &str,
    via: &str,
    options: &super::cli::TellOptions,
    group: Group,
) -> rusqlite::Result<Result<Sent, SendRefusal>> {
    let text = text.to_owned();
    // Check before allocating work or charging a new message against either limit.
    let event = if let Some(key) = &options.event_id {
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
        let saved: Option<(i64, String)> = ctx.db.query_row(
            "SELECT message,body_sha256 FROM bot_fyi_events WHERE sender=? AND receiver=? AND event_id=?",
            params![sender.id, receiver.id, key], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        if let Some((id, original)) = saved {
            return Ok(if digest == original {
                Ok(Sent { id, text: format!("Sent tell #{id} to \"{}\". No answer will come.", notes::line(&receiver.name)), created: false })
            } else {
                Err(SendRefusal::Other("Event ID conflict: the previous tell had different text.".into()))
            });
        }
        Some((key, digest))
    } else {
        None
    };
    // A replay of an already committed event sends nothing, even if the recipient has since paused.
    if receiver.sleeping || !receiver.takes_messages {
        let name = notes::line(&receiver.name);
        let reason = if receiver.sleeping {
            format!("\"{name}\" is sleeping. Wait until the person wakes it before sending a message.")
        } else {
            format!("\"{name}\" does not take messages from other bots, so nothing was sent. Tell the person if you need it: they can allow it in that bot's settings.")
        };
        return Ok(Err(SendRefusal::Other(reason)));
    }
    // Keyed tells use the durable event lookup above. The short text window is only for unkeyed quiet tells.
    // An alert is intentionally independent of quiet traffic in either direction.
    if kind == Kind::Tell && !options.alert && event.is_none() {
        let normalized = normalize_tell_text(&text);
        let mut stmt = ctx.db.prepare_cached(
            RECENT_TELLS,
        )?;
        let rows = stmt.query_map(params![sender.id, receiver.id, ctx.now - TELL_DEDUPE_WINDOW_MS], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut duplicate = None;
        for row in rows {
            let (id, prev) = row?;
            if normalize_tell_text(&prev) == normalized {
                duplicate = Some(id);
                break;
            }
        }
        if let Some(existing_id) = duplicate {
            return Ok(Ok(Sent {
                id: existing_id,
                text: format!(
                    "Duplicate tell suppressed: identical message already sent to \"{}\" as tell #{existing_id} within the last 5 minutes.",
                    notes::line(&receiver.name)
                ),
                created: false,
            }));
        }
    }
    let work = match group {
        Group::Brief { by_person } => brief_work(ctx, sender, by_person)?,
        _ => work_for(ctx, sender, task)?,
    };
    let (from, name) = (notes::line(&sender.name), notes::line(&receiver.name));
    if work.state != "open" {
        return Ok(Err(SendRefusal::Other(format!(
            "This exchange was ended ({}), so nothing was sent. Tell the person where things stand; only they can start it again.",
            work.ended_why.as_deref().unwrap_or("it was stopped")
        ))));
    }
    if kind == Kind::Handoff {
        if work.owner != sender.id {
            return Ok(Err(SendRefusal::Other(format!(
                "This piece of work is not yours to hand off: {} owns it. Ask \"{name}\" for what you need with `{} bot ask`, or leave the hand-off to its owner.",
                super::name_of(ctx.db, &work.owner),
                ctx.cmd
            ))));
        }
        let pending: Option<(i64, String)> = ctx
            .db
            .query_row(
                "SELECT id,receiver FROM bot_messages WHERE work=?1 AND kind='handoff' AND state='open' LIMIT 1",
                [work.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((id, other)) = pending {
            return Ok(Err(SendRefusal::Other(format!(
                "You already handed this work to {} (hand-off #{id}), which has not accepted or declined yet. A piece of work goes to one bot at a time: wait for it.",
                super::name_of(ctx.db, &other)
            ))));
        }
    }
    let (between, first_message) = pair_traffic(ctx.db, work.id, &sender.id, &receiver.id)?;
    if between >= ctx.set.pair_messages {
        let saved = saved_final_status(ctx.db, work.id)?;
        let guidance = match saved {
            Some(entry) => format!("The final status for work #{} is in history entry #{entry}.", work.id),
            None => format!(
                "An authorized launch of either bot can record the outcome and anything still open with `{} bot final-status {first_message} \"SUMMARY\"`. Bring the matter to the person if this launch cannot file.",
                ctx.cmd
            ),
        };
        let reason = format!(
            "{from}'s message to {name} was not sent. {from} and {name} have exchanged {between} messages about this, which is the limit. {guidance} An open ask still takes `bot reply ID TEXT`."
        );
        let chat_notice = match saved {
            Some(entry) => format!(
                "{from}'s message to {name} was not sent: {from} and {name} have exchanged {between} messages about this, which is the limit. The final status is in history entry #{entry}."
            ),
            None => format!(
                "{from}'s message to {name} was not sent: {from} and {name} have exchanged {between} messages about this, which is the limit. {from} was told to bring it to you."
            ),
        };
        limit_line(ctx, &sender.id, Limit::Pair { first_message }, &chat_notice)?;
        limit_line(ctx, &receiver.id, Limit::Pair { first_message }, &chat_notice)?;
        return Ok(Err(SendRefusal::PairLimit {
            reason,
            work: work.id,
            peer: receiver.id.clone(),
        }));
    }
    // A tell-everyone is one message to the limit: every row of it has its first row's id as group in bot_message_groups.
    let recent: u32 = ctx.db.query_row(
        SENT_IN_WINDOW,
        params![sender.id, ctx.now - seconds(ctx.set.window_seconds)],
        |row| row.get(0),
    )?;
    if !matches!(group, Group::Following(_)) && recent >= ctx.set.messages_per_window {
        let window = notes::span(ctx.set.window_seconds);
        limit_line(
            ctx,
            &sender.id,
            Limit::Rate { work: work.id },
            &format!(
                "{from}'s message to {name} was not sent: it has written to other bots {recent} times in the last {window}, which is the limit. {from} was told to bring it to you."
            ),
        )?;
        return Ok(Err(SendRefusal::Rate(format!(
            "You have sent {recent} messages to other bots in the last {window}, which is the limit, so nothing was sent. Tell the person what you wanted to send."
        ))));
    }

    let state = if kind == Kind::Tell { "sent" } else { "open" };
    let id: i64 = ctx.db.query_row(
        "INSERT INTO bot_messages (work,kind,sender,receiver,text,state,via,sent_ms) VALUES (?1,?2,?3,?4,?5,?6,?7,?8) RETURNING id",
        params![work.id, kind.name(), sender.id, receiver.id, text, state, via, ctx.now],
        |row| row.get(0),
    )?;
    match group {
        Group::Alone | Group::Brief { .. } => {}
        Group::Opening => { ctx.db.execute("INSERT INTO bot_message_groups(message,group_id) VALUES(?1,?1)", [id])?; }
        Group::Following(first) => { ctx.db.execute("INSERT INTO bot_message_groups(message,group_id) VALUES(?1,?2)", params![id, first])?; }
    }
    if !work.chain.contains(&receiver.id) {
        let mut chain = work.chain.clone();
        chain.push(receiver.id.clone());
        ctx.db.execute(
            "UPDATE bot_work SET chain=?2 WHERE id=?1",
            params![work.id, serde_json::to_string(&chain).unwrap_or_default()],
        )?;
    }
    for bot in [&sender.id, &receiver.id] {
        let about = About {
            code: Some(kind.name()),
            message: Some(id),
            ..About::default()
        };
        let notify = options.alert && bot == &receiver.id;
        entry(ctx, bot, "message", &text, about, notify, notify)?;
    }
    if let Some((key, digest)) = event {
        ctx.db.execute(
            "INSERT INTO bot_fyi_events(sender,receiver,event_id,message,body_sha256,created_ms) VALUES(?,?,?,?,?,?)",
            params![sender.id, receiver.id, key, id, digest, ctx.now],
        )?;
    }
    let from_person = work.origin == "person";
    let typed = match kind {
        Kind::Ask => notes::ask(ctx.cmd, &sender.name, id, &text, ctx.set),
        Kind::Tell => notes::tell(&sender.name, id, &text),
        Kind::Handoff => notes::handoff(ctx.cmd, &sender.name, id, &text, ctx.set, from_person),
    };
    // A tell wakes its receiver only with `alert`; otherwise it rides with the receiver's next task.
    post(
        ctx,
        Post {
            bot: &receiver.id,
            text: &typed,
            cause: "message",
            message: Some(id),
            work: Some(work.id),
            deferred: kind == Kind::Tell && !options.alert,
            ..Post::default()
        },
    )?;
    if matches!(kind, Kind::Ask | Kind::Handoff) {
        super::circuit_breaker::sent(ctx.db, work.id, ctx.now, &sender.id, &receiver.id);
    }
    let text = match kind {
        Kind::Ask => format!(
            "Sent ask #{id} to \"{name}\". Its answer comes to you later as a message, also when you are not working: do not wait or poll for it. Finish your reply now and say that you asked."
        ),
        Kind::Tell => format!("Sent tell #{id} to \"{name}\". No answer will come."),
        Kind::Handoff => format!(
            "Sent hand-off #{id} to \"{name}\". It has {} to accept or decline, and you are told which. The work stays yours until it accepts; its result comes to you later as a message. Finish your reply now and say that you handed it over.",
            notes::span(ctx.set.handoff_accept_seconds)
        ),
    };
    Ok(Ok(Sent { id, text, created: true }))
}

fn saved_final_status(db: &Connection, work: i64) -> rusqlite::Result<Option<i64>> {
    db.query_row("SELECT id FROM bot_history WHERE final_status_work=?1", [work], |row| row.get(0))
        .optional()
}

/// The message fixes both the work and the pair, even if a new task arrives before a retry.
pub(crate) fn final_status(
    ctx: &Ctx<'_>,
    core: &str,
    key: &str,
    id: i64,
    summary: &str,
) -> rusqlite::Result<Result<String, String>> {
    // Older launches without a pinned owner need an exact registration receipt in
    // addition to the ordinary bot/helper check.
    let super::Who::Bot(bot) = super::of_launch(ctx.db, key)? else {
        return Ok(Err("Only a registered bot in the exchange can file its final status.".into()));
    };
    let authorized: bool = ctx.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM journal j WHERE launch_key=?1 AND core_id=?2
           AND document_read_only=0
           AND (parent_bot_id=?3 OR (parent_bot_id IS NULL AND agent=?4 AND ?5=launch_key)))",
        params![key, core, bot.id, bot.agent_name, bot.noted_launch],
        |row| row.get(0),
    )?;
    if !authorized || !bot.may_message {
        return Ok(Err("This launch cannot file a final status. Report where things stand to the person.".into()));
    }
    let Some(anchor) = message(ctx.db, id)?.filter(|m| m.sender == bot.id || m.receiver == bot.id)
    else {
        return Ok(Err("Use a message number from your own capped exchange.".into()));
    };
    let work = work(ctx.db, anchor.work)?;
    if work.state != "open" {
        return Ok(Err("This work was stopped. Report where things stand to the person.".into()));
    }
    let (between, _) = pair_traffic(ctx.db, work.id, &anchor.sender, &anchor.receiver)?;
    if between < ctx.set.pair_messages {
        return Ok(Err("This pair is below the message limit for this work. Use the normal exchange commands.".into()));
    }
    if let Some(saved) = saved_final_status(ctx.db, work.id)? {
        return Ok(Ok(format!(
            "Work #{} already has a final status in history entry #{saved}. The first summary was kept.",
            work.id
        )));
    }
    let Some(summary) = clean(summary, blocks::MESSAGE_CHARS)
        .filter(|_| summary.trim().chars().count() <= blocks::MESSAGE_CHARS)
    else {
        return Ok(Err("Summarize the outcome and anything still open in 1 to 4000 characters.".into()));
    };
    let history_bot = super::main_bot(ctx.db)?.map_or_else(|| bot.id.clone(), |main| main.id);
    let line = format!("Final status for work #{} from {}: {summary}", work.id, notes::line(&bot.name));
    let saved: i64 = ctx.db.query_row(
        "INSERT INTO bot_history (bot,kind,code,text,at_ms,unread,final_status_work,final_status_by)
         VALUES (?1,'notice','final_status',?2,?3,1,?4,?5) RETURNING id",
        params![history_bot, line, ctx.now, work.id, bot.id],
        |row| row.get(0),
    )?;
    if let Some(outcome) = WorkOutcome::classify_for_work(ctx.db, Some(work.id), &summary, false)? {
        outcome.record_work(ctx, work.id)?;
    }
    Ok(Ok(format!("Recorded the final status for work #{} in history entry #{saved}.", work.id)))
}

/// Hard ceiling on pausing/extending open ask and hand-off expiry while the receiver is actively
/// working on a turn (60 minutes) so genuinely hung/dead bots still expire.
pub(crate) const BUSY_WORKING_CAP_MS: i64 = 60 * 60 * 1_000;
/// Minimum fresh grace window granted once a receiver finishes a prior working turn during which
/// an ask or hand-off was queued into its terminal (5 minutes; uses full `handoff_accept_seconds`
/// or `ask_seconds` when longer).
pub(crate) const POST_BUSY_GRACE_MIN_MS: i64 = 5 * 60 * 1_000;

fn busy_queued_key(message_id: i64) -> String {
    format!("busy_queued_msg:{message_id}")
}

/// Marks an open ask or hand-off delivered into an already-working terminal (queued behind an
/// active prior turn), so once that prior turn finishes the receiver gets a fresh grace window
/// instead of expiring immediately.
pub(crate) fn mark_delivered_while_working(ctx: &Ctx<'_>, message_id: i64) -> rusqlite::Result<()> {
    let open: bool = ctx.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_messages
         WHERE id=?1 AND kind IN ('ask','handoff') AND state='open' AND delivered_ms IS NOT NULL)",
        [message_id],
        |row| row.get(0),
    )?;
    if open {
        ctx.db.execute(
            "INSERT OR REPLACE INTO bot_state(key,value) VALUES(?1,'1')",
            [busy_queued_key(message_id)],
        )?;
    }
    Ok(())
}

/// Marks the open ask or hand-off associated with `outbox_id` (if any) as delivered into an
/// already-working terminal.
pub(crate) fn mark_outbox_delivered_while_working(ctx: &Ctx<'_>, outbox_id: i64) -> rusqlite::Result<()> {
    let message_id: Option<i64> = ctx
        .db
        .query_row(
            "SELECT message FROM bot_outbox WHERE id=?1 AND cause='message'",
            [outbox_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if let Some(id) = message_id {
        mark_delivered_while_working(ctx, id)?;
    }
    Ok(())
}

/// Consumes the `busy_queued_msg:<id>` marker for one open ask/handoff (if present) and extends
/// `deadline_ms` to grant a fresh post-busy grace window (at least 5m, or the full configured
/// `handoff_accept_seconds` / `ask_seconds`), capped at `delivered_ms + BUSY_WORKING_CAP_MS`.
/// Returns `true` when a marker was consumed.
pub(crate) fn grant_post_busy_grace(ctx: &Ctx<'_>, message_id: i64) -> rusqlite::Result<bool> {
    let key = busy_queued_key(message_id);
    if ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [&key])? == 0 {
        return Ok(false);
    }
    let row: Option<(String, Option<i64>, Option<i64>)> = ctx
        .db
        .query_row(
            "SELECT kind, delivered_ms, deadline_ms FROM bot_messages WHERE id=?1 AND state='open'",
            [message_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((kind, Some(delivered_ms), Some(deadline_ms))) = row else {
        return Ok(true);
    };
    let configured = if kind == "ask" {
        seconds(ctx.set.ask_seconds)
    } else {
        seconds(ctx.set.handoff_accept_seconds)
    };
    let fresh_grace = configured.max(POST_BUSY_GRACE_MIN_MS);
    let hard_ceiling = deadline_ms.max(delivered_ms.saturating_add(BUSY_WORKING_CAP_MS));
    let new_deadline = ctx.now.saturating_add(fresh_grace).min(hard_ceiling);
    if new_deadline > deadline_ms {
        ctx.db.execute(
            "UPDATE bot_messages SET deadline_ms=?2 WHERE id=?1 AND state='open'",
            params![message_id, new_deadline],
        )?;
    }
    Ok(true)
}

const GRANT_POST_BUSY_GRACE_LAUNCH_SQL: &str =
    "SELECT m.id FROM bot_messages m
     CROSS JOIN bot_state s ON s.key = 'busy_queued_msg:' || m.id
     CROSS JOIN bot_outbox o ON o.message = m.id AND o.cause = 'message' AND o.state = 'typed'
     CROSS JOIN journal t ON t.id = o.task
     CROSS JOIN journal l ON l.launch_key = ?2
     WHERE m.receiver = ?1 AND m.kind IN ('ask','handoff') AND m.state = 'open'
       AND t.core_id = l.core_id AND t.address = l.address AND t.created_ms = l.created_ms
     ORDER BY m.id";

const GRANT_POST_BUSY_GRACE_ALL_SQL: &str =
    "SELECT m.id FROM bot_messages m
     CROSS JOIN bot_state s ON s.key = 'busy_queued_msg:' || m.id
     WHERE m.receiver = ?1 AND m.kind IN ('ask','handoff') AND m.state = 'open'
     ORDER BY m.id";

/// Grants post-busy grace for every open ask/handoff queued into `bot`'s terminal while `bot` was
/// working on a prior turn, once `bot` transitions to idle (`Turn::Ready`).
pub(crate) fn grant_post_busy_grace_for_bot(
    ctx: &Ctx<'_>,
    bot: &str,
    launch_key: Option<&str>,
) -> rusqlite::Result<usize> {
    let ids: Vec<i64> = if let Some(key) = launch_key {
        ctx.db
            .prepare_cached(GRANT_POST_BUSY_GRACE_LAUNCH_SQL)?
            .query_map(params![bot, key], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        ctx.db
            .prepare_cached(GRANT_POST_BUSY_GRACE_ALL_SQL)?
            .query_map([bot], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut granted = 0;
    for id in ids {
        if grant_post_busy_grace(ctx, id)? {
            granted += 1;
        }
    }
    Ok(granted)
}

pub(super) fn close_message(ctx: &Ctx<'_>, id: i64, state: &str) -> rusqlite::Result<()> {
    ctx.db.execute(
        "UPDATE bot_messages SET state=?2,ended_ms=?3,deadline_ms=NULL WHERE id=?1",
        params![id, state, ctx.now],
    )?;
    ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [busy_queued_key(id)])?;
    drop_settled_resume(ctx, id, true)
}

const RESUME_SETTLED: &str = "The hand-off was settled before it was given back.";

/// The receiver dealt with hand-off `id` while the copy given back after its session ended still waited for its
/// next turn (it knew of the work from its Todos or its notes). That copy is not typed any more: it would say that
/// the session ended before the report. When the hand-off is closed (`closed`), its sender's quiet note that it is
/// still open goes too.
fn drop_settled_resume(ctx: &Ctx<'_>, id: i64, closed: bool) -> rusqlite::Result<()> {
    ctx.db.execute(
        "UPDATE bot_outbox SET state='dropped',detail=?2
         WHERE id IN (SELECT outbox FROM bot_handoff_resume WHERE message=?1) AND state IN ('pending','deferred')",
        params![id, RESUME_SETTLED],
    )?;
    if !closed {
        return Ok(());
    }
    if let Some(about) = message(ctx.db, id)? {
        ctx.db.execute(
            "UPDATE bot_outbox SET state='dropped',detail=?3
             WHERE bot=?1 AND cause='note' AND state='deferred' AND text=?2",
            params![
                about.sender,
                notes::handoff_given_back(&super::name_of(ctx.db, &about.receiver), id),
                RESUME_SETTLED
            ],
        )?;
    }
    Ok(())
}

/// Drops the hand-offs given back to `bot` that are closed by now, whatever closed them, before its next turn takes
/// the waiting rows along. Older versions left such rows behind.
pub(super) fn drop_settled_resumes(db: &Connection, bot: &str) -> rusqlite::Result<usize> {
    db.prepare_cached(
        "UPDATE bot_outbox SET state='dropped',detail=?2
         WHERE bot=?1 AND state='deferred' AND EXISTS (
             SELECT 1 FROM bot_handoff_resume r JOIN bot_messages m ON m.id=r.message
             JOIN bot_work w ON w.id=m.work
             WHERE r.outbox=bot_outbox.id AND (m.state NOT IN ('open','accepted') OR w.state!='open'))",
    )?
    .execute(params![bot, RESUME_SETTLED])
}

/// When a hand-off ends while its `bot_work` remains open and is still owned by that
/// hand-off's receiver, restores `bot_work.owner` to the receiver of the nearest
/// still-accepted parent hand-off (`id < about.id`) in the same work.
///
/// Does nothing if `about` is not a hand-off, `bot_work` is not `open`, ownership was
/// already moved elsewhere (`bot_work.owner != about.receiver`), or no earlier hand-off
/// in the same work is still `accepted`.
fn restore_parent_handoff_owner(ctx: &Ctx<'_>, about: &Message) -> rusqlite::Result<Option<String>> {
    if about.kind != "handoff" {
        return Ok(None);
    }
    let parent_owner: Option<String> = ctx
        .db
        .query_row(
            "SELECT receiver FROM bot_messages
             WHERE work=?1 AND kind='handoff' AND state='accepted' AND id<?2
             ORDER BY id DESC LIMIT 1",
            params![about.work, about.id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(parent_owner) = parent_owner else {
        return Ok(None);
    };
    let updated = ctx.db.execute(
        "UPDATE bot_work SET owner=?2 WHERE id=?1 AND state='open' AND owner=?3",
        params![about.work, parent_owner, about.receiver],
    )?;
    Ok((updated > 0).then_some(parent_owner))
}

/// Records what `bot` sends back about message `about`: a row, and a line in both histories.
pub(super) fn back(
    ctx: &Ctx<'_>,
    about: &Message,
    kind: &str,
    text: &str,
    via: &str,
) -> rusqlite::Result<i64> {
    if let Some(outbox) = ctx.db.query_row(
        "SELECT id FROM bot_outbox WHERE cause='message' AND message=?1 AND bot=?2
         AND (state IN ('pending','typing') OR (state='typed' AND delivery_receipt='uncertain'))",
        params![about.id, about.receiver],
        |row| row.get(0),
    ).optional()? {
        typed(ctx, outbox)?;
        ctx.db.execute("UPDATE bot_outbox SET outcome='replied' WHERE id=?", [outbox])?;
    }
    let id: i64 = ctx.db.query_row(
        "INSERT INTO bot_messages (work,kind,sender,receiver,text,about,state,via,sent_ms)
         VALUES (?1,?2,?3,?4,?5,?6,'sent',?7,?8) RETURNING id",
        params![
            about.work,
            kind,
            about.receiver,
            about.sender,
            text,
            about.id,
            via,
            ctx.now
        ],
        |row| row.get(0),
    )?;
    for bot in [&about.receiver, &about.sender] {
        let line = About {
            code: Some(kind),
            message: Some(id),
            ..About::default()
        };
        entry(ctx, bot, "message", text, line, false, false)?;
    }
    Ok(id)
}

/// `bot` answers, accepts or declines the ask or hand-off `id` that was sent to it. `Ok` is what its agent
/// reads. A late response expires the open message before returning a refusal.
pub(crate) fn close(
    ctx: &Ctx<'_>,
    bot: &Bot,
    id: i64,
    closing: Closing<'_>,
    via: &str,
) -> rusqlite::Result<Result<String, String>> {
    let cmd = ctx.cmd;
    if let Some(outbox) = ctx.db.query_row(
        "SELECT id FROM bot_outbox WHERE cause='message' AND message=?1 AND bot=?2
         AND state IN ('pending','typing') AND give_up_ms<=?3",
        params![id, bot.id, ctx.now], |r| r.get(0),
    ).optional()? {
        if !reconcile_pending(ctx, outbox)? { reconcile_delivery(ctx, outbox)?; }
    }
    let Some(about) = message(ctx.db, id)?
        .filter(|m| m.receiver == bot.id && matches!(m.kind.as_str(), "ask" | "handoff"))
    else {
        return Ok(Err(format!(
            "No ask or hand-off #{id} was sent to you. `{cmd} bot list` shows what is open."
        )));
    };
    // A card the server put to the main bot: the person's own answer comes first (`card_fallback`).
    if let Some(card) = super::card_fallback::card_of(ctx.db, id)? {
        return super::card_fallback::close(ctx, bot, &about, card, closing, via);
    }
    // So does it for a question a bot asked in plain words (`text_question`).
    if let Some(done) = super::text_question::close(ctx, bot, &about, &closing, via)? {
        return Ok(done);
    }
    let asker = notes::line(&super::name_of(ctx.db, &about.sender));
    let kind = word(&about.kind).to_owned();
    let mut work = work(ctx.db, about.work)?;
    // An ended sub-hand-off may have left the work with its receiver. Its parent can then be closed now.
    if repair_stranded_accepted_handoff(ctx, &about, &work)?.is_some() {
        work.owner = about.receiver.clone();
    }
    let ended = |how: &str| Ok(Err(format!("The {kind} #{id} {how}, so nothing was sent.")));
    match about.state.as_str() {
        "open" | "accepted" if work.state == "open" => {}
        "open" | "accepted" | "stopped" => {
            return ended(&format!(
                "was ended ({})",
                work.ended_why.as_deref().unwrap_or("it was stopped")
            ));
        }
        "answered" => return ended("is already answered"),
        "declined" => return ended("was already declined"),
        _ => {
            let ago =
                u64::try_from((ctx.now - about.ended_ms.unwrap_or(ctx.now)) / 1_000).unwrap_or(0);
            let ago = notes::span(if ago >= 60 { ago / 60 * 60 } else { ago });
            return Ok(Err(format!(
                "The {kind} #{id} ended {ago} ago because it was not {} in time, and {asker} was told. If it still matters, send a new message: {cmd} bot tell \"{asker}\" \"TEXT\".",
                if about.kind == "ask" {
                    "answered"
                } else {
                    "accepted"
                }
            )));
        }
    }
    if about.kind == "handoff" {
        let owner = if about.state == "open" { &about.sender } else { &about.receiver };
        if &work.owner != owner {
            return ended("was reassigned");
        }
    }
    // A delayed acknowledgement can arrive between the delivery deadline and the next clock tick.
    if about.state == "open" && about.delivered_ms.is_none() {
        let overdue = ctx.db.query_row(
            "SELECT id,state FROM bot_outbox WHERE cause='message' AND message=?1
             AND state IN ('pending','typing') AND give_up_ms<=?2",
            params![id, ctx.now],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        ).optional()?;
        if let Some((outbox, state)) = overdue {
            if state == "pending" {
                untyped(ctx, outbox, "its delivery deadline passed.")?;
            } else {
                // The attempt may have reached the recipient. Leave its receipt uncertain.
                end_unanswered(ctx, &about, None)?;
            }
            return ended("passed its delivery deadline");
        }
    }
    if about.state == "open" && about.deadline_ms.is_some_and(|deadline| ctx.now >= deadline) {
        end_unanswered(ctx, &about, None)?;
        return ended("passed its deadline");
    }
    let from_person = work.origin == "person";
    // What comes back is typed into the agent of the bot that asked.
    let outcome = |text: String, message: i64| {
        post(
            ctx,
            Post {
                bot: &about.sender,
                text: &text,
                cause: "outcome",
                message: Some(message),
                work: Some(about.work),
                ..Post::default()
            },
        )
    };
    match (about.kind.as_str(), about.state.as_str(), closing) {
        ("ask", _, Closing::Accept) => Ok(Err(format!(
            "An ask needs an answer, not an acceptance: {cmd} bot reply {id} \"YOUR ANSWER\"."
        ))),
        ("handoff", "accepted", Closing::Accept) => Ok(Err(format!(
            "You already accepted hand-off #{id}. Report its result with: {cmd} bot reply {id} \"RESULT\"."
        ))),
        (_, _, Closing::Reply(text)) => {
            let Some(text) = clean(text, blocks::ANSWER_CHARS) else {
                return Ok(Err(
                    "Write the answer: plain text, up to 6000 characters.".into()
                ));
            };
            let handoff = about.kind == "handoff";
            if handoff && about.state == "open" {
                // A result without an acceptance: the work was taken over all the same.
                back(ctx, &about, "accept", "Accepted.", via)?;
                ctx.db.execute(
                    "UPDATE bot_work SET owner=?2 WHERE id=?1",
                    params![about.work, bot.id],
                )?;
            }
            let reply = back(ctx, &about, "reply", &text, via)?;
            close_message(ctx, id, "answered")?;
            record_exchange_outcome(ctx, &about, reply, &text, false)?;
            if handoff {
                // A delegated hand-off answered back: if an earlier parent hand-off in this work
                // is still accepted and this receiver still owns the work, restore ownership to
                // the nearest still-accepted parent's receiver so it is not stranded as reassigned.
                restore_parent_handoff_owner(ctx, &about)?;
            }
            super::todo_autotrack::on_exchange_answered(
                ctx.db,
                &bot.id,
                about.work,
                id,
                &about.kind,
                &text,
                ctx.now,
            )?;
            let typed = if handoff {
                notes::report(&bot.name, id, &text, from_person)
            } else {
                notes::answer(&bot.name, id, &text)
            };
            let outbox = outcome(typed, reply)?;
            let urgent = super::coalesce::is_urgent_outcome_text(&text);
            super::coalesce::apply_for_outcomes(
                ctx,
                &about.sender,
                &[outbox],
                urgent,
                None,
                super::coalesce::window_ms(),
            )?;
            super::circuit_breaker::replied(ctx.db, about.work, ctx.now, reply, &text, false);
            Ok(Ok(if handoff {
                format!("Reported the result of hand-off #{id} to {asker}.")
            } else {
                format!("Answered ask #{id}: {asker} gets it as its next message.")
            }))
        }
        (_, _, Closing::Decline(reason)) => {
            let Some(reason) = clean(reason, 600) else {
                return Ok(Err(format!(
                    "Say why: {cmd} bot decline {id} \"WHY\". {asker} is told your reason."
                )));
            };
            let decline = back(ctx, &about, "decline", &reason, via)?;
            close_message(ctx, id, "declined")?;
            record_exchange_outcome(ctx, &about, decline, &reason, true)?;
            if about.kind == "handoff" {
                // Restore ownership to the nearest still-accepted parent hand-off if one exists.
                // Otherwise, only return ownership to the sender for a root hand-off (when the
                // sender never held an earlier hand-off in this work that has since ended).
                if restore_parent_handoff_owner(ctx, &about)?.is_none() {
                    ctx.db.execute(
                        "UPDATE bot_work SET owner=?2 WHERE id=?1 AND state='open' AND owner=?3
                         AND NOT EXISTS (
                             SELECT 1 FROM bot_messages
                             WHERE work=?1 AND kind='handoff' AND receiver=?2 AND id<?4
                         )",
                        params![about.work, about.sender, bot.id, about.id],
                    )?;
                }
            }
            super::todo_autotrack::on_exchange_dismissed(
                ctx.db,
                &bot.id,
                id,
                &about.kind,
                &format!("Declined: {reason}"),
                ctx.now,
            )?;
            let outbox = outcome(notes::declined(&bot.name, id, &kind, &reason), decline)?;
            super::coalesce::apply_for_outcomes(
                ctx,
                &about.sender,
                &[outbox],
                true,
                None,
                super::coalesce::window_ms(),
            )?;
            super::circuit_breaker::replied(ctx.db, about.work, ctx.now, decline, &reason, true);
            Ok(Ok(format!(
                "Declined {kind} #{id}: {asker} is told your reason."
            )))
        }
        (_, _, Closing::Accept) => {
            back(ctx, &about, "accept", "Accepted.", via)?;
            ctx.db.execute(
                "UPDATE bot_messages SET state='accepted',deadline_ms=NULL WHERE id=?1",
                [id],
            )?;
            // Given back as not accepted yet, and accepted before that copy was typed.
            drop_settled_resume(ctx, id, false)?;
            ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [busy_queued_key(id)])?;
            ctx.db.execute(
                "UPDATE bot_work SET owner=?2 WHERE id=?1",
                params![about.work, bot.id],
            )?;
            super::todo_autotrack::ensure_handoff_todo(
                ctx.db,
                &bot.id,
                id,
                &asker,
                &about.text,
                ctx.now,
            )?;
            Ok(Ok(format!(
                "Accepted hand-off #{id}: the work is yours now. Continue within the current user authorization and report the result or blocker to {asker} with: {cmd} bot reply {id} \"RESULT\".{}",
                if from_person {
                    " It started with the person: say the result in your reply too."
                } else {
                    ""
                }
            )))
        }
    }
}

/// A verification receipt names the check and result. Untyped prose remains unclassified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkOutcome {
    CompletedVerified,
    BlockedAccess,
    BlockedPolicy,
    EscalatedHuman,
    RescuedCompleted,
}

impl WorkOutcome {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::CompletedVerified => "completed_verified",
            Self::BlockedAccess => "blocked_access",
            Self::BlockedPolicy => "blocked_policy",
            Self::EscalatedHuman => "escalated_human",
            Self::RescuedCompleted => "rescued_completed",
        }
    }

    pub(crate) fn classify(text: &str, declined: bool, rescued: bool) -> Option<Self> {
        let lower = text.to_ascii_lowercase();
        let has = |phrases: &[&str]| phrases.iter().any(|phrase| lower.contains(phrase));
        let verified = !declined
            && !has(&["blocked:", "not verified", "verification failed"])
            && lower.lines().any(|line| {
                line.trim_start().strip_prefix("verified:").is_some_and(Self::positive_receipt)
            });
        let status = lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| matches!(part, "401" | "403"));
        if (status && !verified) || has(&["authentication_required", "no access", "cannot retrieve", "please log in", "access denied"]) {
            Some(Self::BlockedAccess)
        } else if has(&["blocked_policy", "policy prevents", "waiting for approval", "approval required", "spend cap exceeded"]) {
            Some(Self::BlockedPolicy)
        } else if notes::blocks_work(text) || has(&["escalated_human", "escalated to the person", "needs your decision"]) {
            Some(Self::EscalatedHuman)
        } else if verified {
            Some(if rescued { Self::RescuedCompleted } else { Self::CompletedVerified })
        } else {
            None
        }
    }

    fn positive_receipt(evidence: &str) -> bool {
        let words: Vec<_> = evidence.split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty()).collect();
        let mut positive = false;
        for (index, &word) in words.iter().enumerate() {
            let previous = index.checked_sub(1).map(|i| words[i]);
            match word {
                "fail" | "failed" | "failing" | "failure" | "failures" | "error" | "errors" => {
                    if !matches!(previous, Some("0" | "no" | "zero")) {
                        return false;
                    }
                }
                "unable" | "cannot" | "couldn" | "not" | "unsuccessful" => return false,
                "pass" | "passed" => {
                    if matches!(previous, Some("0" | "no" | "zero"))
                        || (matches!(previous, Some("test" | "tests" | "checks"))
                            && index >= 2 && matches!(words[index - 2], "0" | "no" | "zero"))
                    {
                        return false;
                    }
                    positive = true;
                }
                "ok" | "success" | "successful" | "successfully" | "matches" | "matched" => {
                    positive = true;
                }
                "reports" | "reported" | "shows" | "showed" | "confirmed" => {
                    positive |= index + 1 < words.len();
                }
                _ => {}
            }
        }
        let expected_rejection = words.contains(&"expected") || words.contains(&"enforced");
        let rejected = words.windows(2).any(|pair| matches!(pair, ["http" | "returned", "401" | "403"]));
        if rejected && !expected_rejection {
            return false;
        }
        positive || evidence.contains("as expected") || words.iter().enumerate().any(|(index, &word)| {
            if word != "returned" {
                return false;
            }
            match &words[index + 1..] {
                ["http", "401" | "403", ..] | ["401" | "403", ..] => expected_rejection,
                ["http", status, ..] | [status, ..] => matches!(status.parse::<u16>(), Ok(200..=299)),
                [] => false,
            }
        })
    }

    fn classify_for_work(
        db: &Connection, work: Option<i64>, text: &str, declined: bool,
    ) -> rusqlite::Result<Option<Self>> {
        let outcome = Self::classify(text, declined, false);
        if outcome == Some(Self::CompletedVerified)
            && let Some(work) = work
            && work_is_rescued(db, work)?
        {
            return Ok(Some(Self::RescuedCompleted));
        }
        Ok(outcome)
    }

    pub(crate) fn record_work(self, ctx: &Ctx<'_>, work: i64) -> rusqlite::Result<()> {
        ctx.db.execute(
            "UPDATE bot_work SET work_outcome=?2,work_outcome_at_ms=?3 WHERE id=?1
             AND (work_outcome IS NULL OR work_outcome NOT IN ('completed_verified','rescued_completed'))",
            params![work, self.name(), ctx.now],
        )?;
        Ok(())
    }
}

fn work_is_rescued(db: &Connection, work: i64) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_work_breaker WHERE work_id=?1 AND breaker_state='open_rescued')",
        [work], |row| row.get(0),
    )
}

fn record_exchange_outcome(ctx: &Ctx<'_>, about: &Message, message: i64, text: &str, declined: bool) -> rusqlite::Result<()> {
    if let Some(outcome) = WorkOutcome::classify_for_work(ctx.db, Some(about.work), text, declined)? {
        ctx.db.execute("UPDATE bot_messages SET work_outcome=?2 WHERE id=?1", params![message, outcome.name()])?;
        // A probe may finish while its parent work is ongoing. Only a settled hand-off can settle work here.
        if about.kind == "handoff" {
            let pending: bool = ctx.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_messages WHERE work=?1 AND kind='handoff' AND state IN ('open','accepted'))",
                [about.work], |row| row.get(0),
            )?;
            if !pending { outcome.record_work(ctx, about.work)?; }
        }
    }
    Ok(())
}

/// Ends an ask or a hand-off that got no answer: in time (`why` is `None`), or because it never reached the
/// other bot's agent. Both histories say so, the sender's agent is told, and a hand-off is flagged for the
/// main bot.
fn end_unanswered(ctx: &Ctx<'_>, about: &Message, why: Option<&str>) -> rusqlite::Result<()> {
    close_message(ctx, about.id, "expired")?;
    super::todo_autotrack::on_exchange_dismissed(
        ctx.db,
        &about.receiver,
        about.id,
        &about.kind,
        why.unwrap_or("Expired without answer"),
        ctx.now,
    )?;
    // Its sender never asked: the server put its card to the main bot. The card just stays open for the person.
    if super::card_fallback::card_of(ctx.db, about.id)?.is_some() {
        return Ok(());
    }
    // Or its question in plain words, which the person gets now.
    if super::text_question::ended(ctx, about.id, false)? {
        return Ok(());
    }
    let (from, to) = (
        notes::line(&super::name_of(ctx.db, &about.sender)),
        notes::line(&super::name_of(ctx.db, &about.receiver)),
    );
    let kind = word(&about.kind);
    let limit = if about.kind == "ask" {
        about
            .deadline_ms
            .zip(about.delivered_ms)
            .filter(|&(end, start)| end > start)
            .map_or(ctx.set.ask_seconds, |(end, start)| ((end - start) as u64 / 1000).max(1))
    } else {
        about
            .deadline_ms
            .zip(about.delivered_ms)
            .filter(|&(end, start)| end > start)
            .map_or(ctx.set.handoff_accept_seconds, |(end, start)| ((end - start) as u64 / 1000).max(1))
    };
    let line = match (why, about.kind.as_str()) {
        (Some(why), _) => format!("{from}'s {kind} #{} did not reach {to}: {why}", about.id),
        (None, "ask") => format!(
            "{to} did not answer {from}'s ask #{} within {}. {from} was told.",
            about.id,
            notes::span(limit)
        ),
        (None, _) => format!(
            "{to} did not accept {from}'s hand-off #{} within {}. The work is still {from}'s, and {from} was told.",
            about.id,
            notes::span(limit)
        ),
    };
    for bot in [&about.sender, &about.receiver] {
        let about = About {
            code: Some("expired"),
            message: Some(about.id),
            ..About::default()
        };
        entry(ctx, bot, "notice", &line, about, false, false)?;
    }
    let outbox = post(
        ctx,
        Post {
            bot: &about.sender,
            text: &notes::expired(&to, about.id, kind, limit, why),
            cause: "outcome",
            message: Some(about.id),
            work: Some(about.work),
            ..Post::default()
        },
    )?;
    super::coalesce::apply_for_outcomes(
        ctx,
        &about.sender,
        &[outbox],
        true,
        None,
        super::coalesce::window_ms(),
    )?;
    if about.kind == "handoff" {
        plans::flag(
            ctx,
            "handoff",
            &format!("handoff:{}", about.id),
            &format!(
                "Nobody accepted the hand-off #{} from {from} to {to}: \"{}\". The work is still {from}'s.",
                about.id,
                plans::one_line(&about.text, 240)
            ),
        )?;
    }
    Ok(())
}

/// Ends every ask and hand-off whose time is up. Returns how many.
pub(crate) fn expire(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    let due: Vec<Message> = ctx
        .db
        .prepare_cached(&format!(
            "SELECT {MESSAGE} FROM bot_messages WHERE state='open' AND deadline_ms IS NOT NULL AND deadline_ms<=?1
             AND NOT EXISTS (SELECT 1 FROM bot_handoff_busy WHERE message=bot_messages.id AND until_ms>?1) ORDER BY id"
        ))?
        .query_map([ctx.now], read_message)?
        .collect::<Result<_, _>>()?;
    for message in &due {
        end_unanswered(ctx, message, None)?;
    }
    Ok(due.len())
}

const RETRY_BASE_MS: i64 = 5_000;
const RETRY_MAX_MS: i64 = 300_000;

/// Exponential retry backoff for repeated delivery failures of the same outbox item:
/// 5s -> 10s -> 20s -> 40s -> 80s -> 160s -> 300s cap.
fn next_retry_delay_ms(db: &rusqlite::Connection, id: i64) -> rusqlite::Result<i64> {
    let prev: u32 = db
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='retry_count:'||?1",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let next = prev.saturating_add(1);
    db.execute(
        "INSERT OR REPLACE INTO bot_state(key,value) VALUES('retry_count:'||?1,?2)",
        params![id, next.to_string()],
    )?;
    let shift = prev.min(6);
    Ok(RETRY_BASE_MS.saturating_mul(1i64 << shift).min(RETRY_MAX_MS))
}

/// A transient transport failure retains its own retry clock without clobbering
/// an active busy extension (`bot_outbox_busy`) or snapping `give_up_ms` into the past.
/// Uses exponential backoff across retries and stops immediately once `give_up_ms` is reached.
pub(super) fn retry_unavailable(ctx: &Ctx<'_>, id: i64) -> rusqlite::Result<()> {
    let overdue: Option<bool> = ctx
        .db
        .query_row(
            "SELECT give_up_ms<=?2 FROM bot_outbox WHERE id=?1 AND state='pending'",
            params![id, ctx.now],
            |r| r.get(0),
        )
        .optional()?;
    match overdue {
        Some(true) => {
            let _ = expire_pending(ctx, id)?;
        }
        Some(false) => {
            let delay = next_retry_delay_ms(ctx.db, id)?;
            ctx.db.execute(
                "UPDATE bot_outbox SET retry_after_ms=?2+?3 WHERE id=?1 AND state='pending'",
                params![id, ctx.now, delay],
            )?;
        }
        None => {}
    }
    Ok(())
}

// A dispatch gets its own receipt budget, even if it spent almost the whole
// delivery window waiting for a terminal. A refusal restores the original
// cutoff so repeated attempts cannot renew the dispatch budget.
const CONFIRM_MS: i64 = 10 * 60 * 1_000;

pub(super) fn begin_confirmation(ctx: &Ctx<'_>, id: i64) -> rusqlite::Result<()> {
    ctx.db.execute(
        "INSERT OR REPLACE INTO bot_state(key,value)
         SELECT 'dispatch_until:'||id,give_up_ms FROM bot_outbox WHERE id=?1 AND state='typing'",
        [id],
    )?;
    ctx.db.execute(
        "UPDATE bot_outbox SET give_up_ms=?2,detail=NULL WHERE id=?1 AND state='typing'",
        params![id, ctx.now.saturating_add(CONFIRM_MS)],
    )?;
    Ok(())
}

// The retry slot keeps the previous task even after the outbox releases its
// unique task column. Recheck under the same writer lock as claim or expiry.
// Only an exact task reference counts. A later reply in the same session does not.
pub(super) fn reconcile_pending(ctx: &Ctx<'_>, id: i64) -> rusqlite::Result<bool> {
    if ctx.db.query_row("SELECT EXISTS(SELECT 1 FROM bot_state WHERE key='section:'||?1)",
        [id], |r| r.get(0))?
    {
        settle_matching_sections(ctx, &format!("section:{id}"))?;
        return ctx.db.query_row("SELECT state NOT IN ('pending','deferred') FROM bot_outbox WHERE id=?1",
            [id], |r| r.get(0));
    }
    let found = ctx.db.execute(
        "UPDATE bot_outbox AS o SET state='typing',task=j.id,delivery_receipt='uncertain'
         FROM journal j WHERE o.id=?1 AND o.state='pending' AND o.cause IN ('message','outcome','checkin')
           AND j.id=coalesce(o.task,(SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='retry_task:'||o.id))
           AND (j.state!='not_sent' OR EXISTS(SELECT 1 FROM task_reply_receipts WHERE task=j.id)
                OR EXISTS(SELECT 1 FROM journal_reply_links WHERE task_id=j.id)
                OR EXISTS(SELECT 1 FROM journal WHERE answers_task=j.id))",
        [id],
    )?;
    if found == 0 { return Ok(false); }
    reconcile_delivery(ctx, id)?;
    Ok(true)
}

/// Resolve the same durable outbox ID from its exact journal attempt. Only proof of
/// non-delivery allows a new attempt. A crash with no result is ambiguous.
pub(crate) fn reconcile_delivery(ctx: &Ctx<'_>, id: i64) -> rusqlite::Result<bool> {
    let result: Option<(Option<String>, i64, bool, Option<i64>, bool)> = ctx.db.query_row(
        "SELECT j.state,o.give_up_ms,
                EXISTS(SELECT 1 FROM task_reply_receipts r WHERE r.task=o.task)
                OR EXISTS(SELECT 1 FROM journal_reply_links WHERE task_id=o.task)
                OR EXISTS(SELECT 1 FROM journal WHERE answers_task=o.task),
                o.task,o.state='typing'
         FROM bot_outbox o LEFT JOIN journal j ON j.id=o.task
         WHERE o.id=? AND o.cause IN ('message','outcome','checkin')
           AND (o.state='typing' OR (o.state IN ('typed','failed') AND o.delivery_receipt='uncertain'))",
        [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).optional()?;
    let Some((state, deadline, has_receipt, task_id, typing)) = result else { return Ok(false); };
    if !typing && !has_receipt && state.as_deref() != Some("sent") { return Ok(false); }
    if has_receipt && state.as_deref() != Some("sent")
        && let Some(task_id) = task_id
    {
        ctx.db.execute(
            "UPDATE journal SET state='sent' WHERE id=?1 AND state IN ('pending','start_not_observed','unconfirmed','not_sent')",
            [task_id],
        )?;
    }
    match if has_receipt { Some("sent") } else { state.as_deref() } {
        Some("not_sent") => {
            ctx.db.execute(
                "INSERT OR REPLACE INTO bot_state(key,value) VALUES('retry_task:'||?1,?2)",
                params![id, task_id],
            )?;
            let delay = next_retry_delay_ms(ctx.db, id)?;
            ctx.db.execute("UPDATE bot_outbox SET state='pending',task=NULL,delivery_receipt='unsent',
                give_up_ms=coalesce((SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='dispatch_until:'||?1),give_up_ms),
                retry_after_ms=?2+?3,detail=NULL WHERE id=?1", params![id, ctx.now, delay])?;
            ctx.db.execute("UPDATE bot_messages SET deadline_ms=NULL WHERE delivered_ms IS NULL AND state='open'
                AND id=(SELECT message FROM bot_outbox WHERE id=?1 AND cause='message')", [id])?;
            if ctx.db.query_row("SELECT give_up_ms<=?2 FROM bot_outbox WHERE id=?1", params![id,ctx.now], |r| r.get(0))?
                && expire_pending(ctx, id)?
            {
                return Ok(false);
            }
            return Ok(true);
        }
        Some("sent") => typed(ctx,id)?,
        _ => {
            ctx.db.execute("UPDATE bot_outbox SET delivery_receipt='uncertain',detail='Delivery unconfirmed; waiting for acknowledgement.' WHERE id=?",[id])?;
            ctx.db.execute("UPDATE bot_messages SET deadline_ms=coalesce(deadline_ms,?2)
                WHERE state='open' AND id=(SELECT message FROM bot_outbox WHERE id=?1 AND cause='message')",params![id,deadline])?;
        }
    }
    Ok(false)
}

/// The text of an outbox row went into the agent: an ask's or a hand-off's time starts now.
pub(crate) fn typed(ctx: &Ctx<'_>, outbox: i64) -> rusqlite::Result<()> {
    super::coalesce::finalize_row(ctx.db, outbox, ctx.now)?;
    ctx.db.execute(
        "UPDATE bot_outbox SET state='typed',typed_ms=coalesce(typed_ms,?2),detail=NULL,delivery_receipt=CASE WHEN cause IN ('message','outcome','checkin') THEN 'acknowledged' END WHERE id=?1",
        params![outbox, ctx.now],
    )?;
    ctx.db.execute(
        "UPDATE bot_messages SET delivered_ms=?2,
            deadline_ms=CASE WHEN state='open' AND kind='ask' THEN ?2+?3
                             WHEN state='open' AND kind='handoff' THEN ?2+?4 ELSE deadline_ms END
         WHERE id=(SELECT message FROM bot_outbox WHERE id=?1 AND cause='message') AND delivered_ms IS NULL",
        params![
            outbox,
            ctx.now,
            seconds(ctx.set.ask_seconds),
            seconds(ctx.set.handoff_accept_seconds)
        ],
    )?;
    ctx.db.execute(
        "DELETE FROM bot_state WHERE key IN ('retry_count:'||?1, 'retry_task:'||?1, 'dispatch_until:'||?1)",
        [outbox],
    )?;
    super::todos::delivered(ctx.db, outbox)?;
    crate::triggers::batch_typed(ctx, outbox)?;
    Ok(())
}

/// Deferred rows that went into the agent in front of `carrier`'s task are typed with that task, once the
/// journal confirms the task was sent. Anything less leaves them deferred, to ride again: a repeat is better
/// than a tell that is lost. A task the person wrote has no outbox row: each rider is then its own carrier.
pub(crate) fn rode(ctx: &Ctx<'_>, rows: &[i64], carrier: Option<i64>, task: i64) -> rusqlite::Result<()> {
    if !task_sent(ctx, task)? {
        return Ok(());
    }
    for row in rows {
        if ctx.db.execute(
            "INSERT INTO bot_outbox_rides(outbox,carrier,task)
             SELECT id,coalesce(?2,id),?3 FROM bot_outbox WHERE id=?1 AND state='deferred'",
            params![row, carrier, task],
        )? == 1 {
            typed(ctx, *row)?;
        }
        ctx.db.execute("DELETE FROM bot_state WHERE key='riding:'||?1", [row])?;
    }
    Ok(())
}

/// A merged notice or deferred tell has no task column of its own. Fence
/// its outbox ID in the carrier claim transaction, before crossing the
/// transport boundary. Only a proven refusal releases it for another turn.
pub(super) fn reserve_section(
    ctx: &Ctx<'_>, id: i64, carrier: i64, task: i64, text: Option<&str>,
) -> rusqlite::Result<()> {
    reserve_section_on(ctx.db, ctx.now, id, carrier, task, text)
}

pub(crate) fn reserve_section_on(
    db: &Connection, now: i64, id: i64, carrier: i64, task: i64, text: Option<&str>,
) -> rusqlite::Result<()> {
    let saved = db.execute(
        "INSERT OR REPLACE INTO bot_state(key,value)
         SELECT 'section:'||id,json_array(?2,?3,state,give_up_ms) FROM bot_outbox
         WHERE id=?1 AND task IS NULL AND
           ((?4 IS NULL AND state='deferred') OR
            (?4=text AND state='pending' AND give_up_ms>?5 AND retry_after_ms<=?5))",
        params![id, carrier, task, text, now],
    )?;
    if saved != 1 { return Err(rusqlite::Error::QueryReturnedNoRows); }
    super::coalesce::finalize_row(db, id, now)?;
    db.execute(
        "UPDATE bot_outbox SET state='typing',delivery_receipt='uncertain',give_up_ms=?2 WHERE id=?1",
        params![id, now.saturating_add(CONFIRM_MS)],
    )?;
    Ok(())
}

pub(super) fn settle_sections(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    settle_matching_sections(ctx, "section:*")
}

const SETTLE_SECTIONS_SQL: &str =
    "SELECT o.id,s.value,
            EXISTS(SELECT 1 FROM journal j INDEXED BY journal_task_states
                   WHERE j.id=json_extract(s.value,'$[1]') AND j.state IN ('sent','not_sent') AND j.state='sent')
              OR EXISTS(SELECT 1 FROM task_reply_receipts WHERE task=json_extract(s.value,'$[1]'))
              OR EXISTS(SELECT 1 FROM journal_reply_links WHERE task_id=json_extract(s.value,'$[1]'))
              OR EXISTS(SELECT 1 FROM journal WHERE answers_task=json_extract(s.value,'$[1]')),
            EXISTS(SELECT 1 FROM journal j INDEXED BY journal_task_states
                   WHERE j.id=json_extract(s.value,'$[1]') AND j.state IN ('sent','not_sent') AND j.state='not_sent'),
            o.state,
            json_array_length(s.value)>4
     FROM bot_state s CROSS JOIN bot_outbox o ON o.id=CAST(substr(s.key,9) AS INTEGER)
     WHERE s.key GLOB ?1";

fn settle_matching_sections(ctx: &Ctx<'_>, pattern: &str) -> rusqlite::Result<()> {
    let rows = ctx.db.prepare_cached(SETTLE_SECTIONS_SQL)?.query_map([pattern], |r| Ok((
        r.get::<_,i64>(0)?, r.get::<_,String>(1)?, r.get::<_,Option<bool>>(2)?,
        r.get::<_,Option<bool>>(3)?, r.get::<_,String>(4)?, r.get::<_,bool>(5)?,
    )))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, value, sent, refused, state, restored) in rows {
        if matches!(state.as_str(), "typing" | "failed" | "pending" | "deferred") {
            if sent == Some(true) {
                ctx.db.execute(
                    "INSERT INTO bot_outbox_rides(outbox,carrier,task)
                     VALUES(?1,json_extract(?2,'$[0]'),json_extract(?2,'$[1]'))", params![id, value],
                )?;
                typed(ctx, id)?;
            } else if restored {
                // A later expiry must not restore the same refusal again.
                if state != "failed" { continue; }
            } else if refused == Some(true) {
                ctx.db.execute(
                    "UPDATE bot_outbox SET state=json_extract(?2,'$[2]'),give_up_ms=json_extract(?2,'$[3]'),
                     delivery_receipt=CASE WHEN cause IN ('message','outcome') THEN 'unsent' END,
                     detail=NULL WHERE id=?1", params![id, value],
                )?;
                // Keep the exact carrier and task until a new claim replaces them.
                ctx.db.execute("UPDATE bot_state SET value=json_insert(value,'$[4]',1)
                    WHERE key='section:'||?1", [id])?;
                ctx.db.execute("DELETE FROM bot_state WHERE key='riding:'||?1", [id])?;
                continue;
            } else {
                continue;
            }
        }
        ctx.db.execute("DELETE FROM bot_state WHERE key IN ('section:'||?1,'riding:'||?1)", [id])?;
    }
    Ok(())
}

fn task_sent(ctx: &Ctx<'_>, task: i64) -> rusqlite::Result<bool> {
    ctx.db.query_row("SELECT EXISTS(SELECT 1 FROM journal WHERE id=?1 AND state='sent')", [task], |row| row.get(0))
}

/// Shared hook run immediately after an outbox row transitions into `state = 'failed'`.
/// Only newly failed rows pass through here, so pre-existing failed rows are never retried on upgrade.
fn on_outbox_failed(ctx: &Ctx<'_>, outbox: i64) -> rusqlite::Result<bool> {
    super::todo_autotrack::recover_failed_helper_followup(ctx, outbox)
}

/// The text of an outbox row could not be typed. An ask or a hand-off ends as not answered, and its sender is
/// told why; anything else leaves a line for the person, so nothing is lost without a word.
pub(crate) fn untyped(ctx: &Ctx<'_>, outbox: i64, why: &str) -> rusqlite::Result<()> {
    let row: Option<(String, String, Option<i64>, String)> = ctx
        .db
        .query_row(
            "UPDATE bot_outbox
             SET state='failed',
                 detail=?2,
                 delivery_receipt=CASE
                     WHEN delivery_receipt IN ('uncertain','acknowledged') THEN delivery_receipt
                     WHEN cause IN ('message','outcome','checkin') THEN
                         CASE WHEN give_up_ms<=?3 THEN 'expired' ELSE 'unsent' END
                 END
             WHERE id=?1 AND state IN ('pending','typing')
               AND NOT EXISTS (SELECT 1 FROM job_deliveries WHERE outbox=bot_outbox.id)
             RETURNING bot,cause,message,text",
            params![outbox, why, ctx.now],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((bot, cause, about, _)) = row else {
        return Ok(());
    };
    if on_outbox_failed(ctx, outbox)? {
        return Ok(());
    }
    let name = notes::line(&super::name_of(ctx.db, &bot));
    match (
        cause.as_str(),
        about.map(|id| message(ctx.db, id)).transpose()?.flatten(),
    ) {
        ("message", Some(about)) if about.state == "open" => {
            end_unanswered(ctx, &about, Some(why))?;
        }
        ("message", Some(about)) => {
            let line = format!(
                "{}'s {} #{} did not reach {name}: {why}",
                notes::line(&super::name_of(ctx.db, &about.sender)),
                word(&about.kind),
                about.id
            );
            for bot in [&about.sender, &about.receiver] {
                let about = About {
                    code: Some("undelivered"),
                    message: Some(about.id),
                    ..About::default()
                };
                entry(ctx, bot, "notice", &line, about, true, true)?;
            }
        }
        ("outcome", None) if crate::triggers::is_batch(ctx.db, outbox)? => {
            let line = format!(
                "A batch of trigger events could not be typed into {name}'s agent: {why} The events still wait and go with its next batch."
            );
            let about = About { code: Some("undelivered"), ..About::default() };
            entry(ctx, &bot, "notice", &line, about, true, true)?;
        }
        ("outcome", Some(about)) => {
            let line = format!(
                "What came back for {name} could not be typed into its agent: {why} It is in this chat above."
            );
            let about = About {
                code: Some("undelivered"),
                message: Some(about.id),
                ..About::default()
            };
            entry(ctx, &bot, "notice", &line, about, true, true)?;
        }
        // Background helper/outcome deliveries (`cause='outcome' AND message IS NULL`) keep their
        // `bot_outbox` audit trail (`state='failed'`, `detail`, `delivery_receipt`) without flooding
        // the person's chat with one visible notice per expired row.
        ("outcome", None) => {}
        // A check-in, a promise that is due and a note have their own clocks, which notice the silence.
        _ => {}
    }
    Ok(())
}

// Avoid reading every completed message or touching the journal table heap for
// historical uncertain attempts under the history write lock on each tick.
const SETTLED_ATTEMPTS: &str =
    "SELECT o.id FROM bot_outbox o
         WHERE o.id IN (SELECT id FROM bot_outbox WHERE state='typing'
                        UNION ALL SELECT id FROM bot_outbox WHERE state IN ('typed','failed') AND delivery_receipt='uncertain')
           AND o.task IS NOT NULL
           AND o.cause IN ('message','outcome','checkin')
           AND NOT EXISTS (SELECT 1 FROM job_deliveries WHERE outbox=o.id)
           AND (EXISTS (SELECT 1 FROM journal j INDEXED BY journal_task_states
                        WHERE j.id=o.task AND j.state IN ('sent','not_sent')
                          AND (j.state='sent' OR o.state='typing'))
                OR EXISTS (SELECT 1 FROM task_reply_receipts r WHERE r.task=o.task)
                OR EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id=o.task)
                OR EXISTS (SELECT 1 FROM journal WHERE answers_task=o.task))";

// A message between bots that only waits for its turn is routine: it goes to the log once, never to the person's
// chat. `not_typed` tells the person when one is given up. The mark belongs to the outbox row, independent of
// how often the desk restarts or retries.
fn warn_waiting(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    use std::io::Write;
    let rows = ctx.db.prepare_cached(
        "SELECT o.id,o.bot,m.id,o.created_ms,o.state,
                EXISTS(SELECT 1 FROM person_pending p JOIN journal j ON j.id=p.task
                       WHERE p.bot=o.bot AND p.state IN ('pending','delivering')
                         AND j.detail LIKE 'Model switch%'),
                o.retry_after_ms>0 OR EXISTS(SELECT 1 FROM person_pending p
                       WHERE p.bot=o.bot AND p.state IN ('pending','delivering'))
         FROM bot_outbox o JOIN bot_messages m ON m.id=o.message
         WHERE o.state IN ('pending','typing') AND o.cause IN ('message','outcome') AND o.message IS NOT NULL
           AND o.created_ms+min(90000,(o.give_up_ms-o.created_ms)/2)<=?1 AND o.give_up_ms>?1
           AND NOT EXISTS(SELECT 1 FROM bot_state WHERE key IN ('delivery_warned:'||o.id,'section:'||o.id))
           AND NOT EXISTS(SELECT 1 FROM bots WHERE id=o.bot AND sleeping)
         ORDER BY o.id LIMIT 50",
    )?.query_map([ctx.now], |r| Ok((
        r.get::<_,i64>(0)?, r.get::<_,String>(1)?, r.get::<_,i64>(2)?, r.get::<_,i64>(3)?,
        r.get::<_,String>(4)?, r.get::<_,bool>(5)?, r.get::<_,bool>(6)?,
    )))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, bot, message, created, state, switching, blocked) in rows {
        if reconcile_pending(ctx, id)? { continue; }
        let age = notes::span(ctx.now.saturating_sub(created).max(0) as u64 / 1000);
        let name = notes::line(&super::name_of(ctx.db, &bot));
        let reason = if state == "typing" { "waiting for delivery confirmation" }
            else if switching { "waiting for a model switch" }
            else { "waiting for the agent to be available" };
        let _ = writeln!(std::io::stderr(), "Message #{message} to {name} has been queued for {age}, {reason}.");
        ctx.db.execute("INSERT INTO bot_state(key,value) VALUES('delivery_warned:'||?1,?2)",
            params![id, ctx.now])?;
        // Allow one more dispatch window for an actively blocked peer. Do
        // not extend an in-flight receipt or the answer deadline.
        if blocked && state == "pending" {
            ctx.db.execute(
                "UPDATE bot_outbox SET give_up_ms=max(give_up_ms,min(created_ms+?2,give_up_ms+?3))
                 WHERE id=?1 AND state='pending'",
                params![id, SESSION_REPLACE_CAP_MS, seconds(ctx.set.deliver_seconds)],
            )?;
        }
    }
    Ok(())
}

fn defer_sleeping_outcomes(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    // A reply may be actionable, so keep its original ID and standalone
    // delivery semantics. Do not mix it into an unrelated person's turn.
    ctx.db.execute(
        "UPDATE bot_outbox SET state='deferred',detail='Waiting for the bot to wake.',retry_after_ms=0
         WHERE state='pending' AND cause='outcome' AND (give_up_ms<=?1 OR created_ms<=?1-3600000) AND task IS NULL
           AND goal IS NULL AND mission IS NULL
           AND EXISTS(SELECT 1 FROM bots WHERE id=bot_outbox.bot AND sleeping)
           AND NOT EXISTS(SELECT 1 FROM job_deliveries WHERE outbox=bot_outbox.id)
           AND NOT EXISTS(SELECT 1 FROM bot_handoff_resume WHERE outbox=bot_outbox.id)
           AND NOT EXISTS(SELECT 1 FROM bot_state WHERE key='held_outcome:'||bot_outbox.id)",
        [ctx.now],
    )?;
    ctx.db.execute(
        "UPDATE bot_outbox SET state='pending',detail=NULL,give_up_ms=?1
         WHERE state='deferred' AND cause='outcome' AND detail='Waiting for the bot to wake.'
           AND EXISTS(SELECT 1 FROM bots WHERE id=bot_outbox.bot AND NOT sleeping)",
        [ctx.now.saturating_add(seconds(ctx.set.deliver_seconds).max(MIN_WAKE_GRACE_MS))],
    )?;
    Ok(())
}

/// Gives up what has waited too long to be typed.
pub(crate) fn give_up(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    // A job remains in the completion inbox until acknowledged and can be
    // offered to a later launch. Bound its FIFO slot independently of that
    // durable lifecycle. Never retire an offer while its send is in flight.
    let failed_jobs: Vec<i64> = ctx.db.prepare_cached(
        "UPDATE bot_outbox AS o SET state='failed',
            detail='The delivery window ended. The job remains in the completion inbox.'
         FROM job_deliveries d WHERE d.outbox=o.id AND d.state IN ('pending','uncertain')
           AND o.state IN ('pending','typing') AND o.give_up_ms<=?1
           AND NOT EXISTS (SELECT 1 FROM bots WHERE id=o.bot AND sleeping)
         RETURNING bot_outbox.id",
    )?.query_map([ctx.now], |row| row.get(0))?.collect::<Result<_, _>>()?;
    for id in &failed_jobs {
        on_outbox_failed(ctx, *id)?;
    }
    let jobs = failed_jobs.len();
    // The journal can settle after the transport returns or the workspace restarts.
    // Read it before expiring an attempt or running the check-in's answer timer.
    let settled = ctx.db.prepare_cached(
        SETTLED_ATTEMPTS,
    )?.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
    for id in settled { reconcile_delivery(ctx, id)?; }
    settle_sections(ctx)?;
    defer_sleeping_outcomes(ctx)?;
    warn_waiting(ctx)?;
    // A transport call may still be returning when its cutoff arrives. Arm the associated
    // answer timer even if reconcile_delivery has not yet observed the ambiguous journal row.
    ctx.db.execute("UPDATE bot_messages AS m SET deadline_ms=o.give_up_ms FROM bot_outbox AS o
        WHERE o.cause='message' AND o.state='typing' AND o.delivery_receipt='uncertain'
          AND o.give_up_ms<=? AND m.id=o.message AND m.state='open' AND m.deadline_ms IS NULL",
        [ctx.now])?;
    // Close ambiguous attempts at their cutoff without replaying or claiming delivery.
    let failed_uncertain: Vec<i64> = ctx.db.prepare_cached(
        "UPDATE bot_outbox SET state='failed',detail='The delivery deadline passed without confirmation.'
         WHERE state='typing' AND delivery_receipt='uncertain' AND give_up_ms<=?1
           AND NOT EXISTS(SELECT 1 FROM job_deliveries WHERE outbox=bot_outbox.id)
         RETURNING id",
    )?.query_map([ctx.now], |row| row.get(0))?.collect::<Result<_, _>>()?;
    for id in &failed_uncertain {
        on_outbox_failed(ctx, *id)?;
    }
    let uncertain = failed_uncertain.len();
    let late: Vec<i64> = ctx
        .db
        .prepare_cached(
            &format!("SELECT id FROM bot_outbox WHERE state='pending' AND give_up_ms<=?1 AND NOT EXISTS (SELECT 1 FROM bots WHERE id=bot_outbox.bot AND sleeping)
               AND NOT EXISTS (SELECT 1 FROM job_deliveries WHERE outbox=bot_outbox.id)
               AND NOT EXISTS (SELECT 1 FROM bot_state WHERE key='blocked_window_bot:'||bot_outbox.bot)
               AND NOT {} ORDER BY id", super::quota_fallback::held_row()),
        )?
        .query_map([ctx.now], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut expired_late = 0;
    for id in &late {
        if expire_pending(ctx, *id)? {
            expired_late += 1;
        }
    }
    // Sleeping bots never accumulate non-urgent pending/deferred notice, tell, or check-in backlogs.
    let sleeping_dropped = ctx.db.execute(
        "UPDATE bot_outbox
         SET state='dropped', detail='Skipped while bot is sleeping.'
         WHERE state IN ('pending','deferred')
           AND EXISTS (SELECT 1 FROM bots WHERE id=bot_outbox.bot AND sleeping=1)
           AND goal IS NULL AND mission IS NULL
           AND NOT EXISTS (SELECT 1 FROM job_deliveries WHERE outbox=bot_outbox.id)
           AND NOT EXISTS (SELECT 1 FROM bot_handoff_resume WHERE outbox=bot_outbox.id)
           AND (
               cause IN ('note','tell','checkin','notice')
               OR (cause='message' AND EXISTS (
                   SELECT 1 FROM bot_messages m WHERE m.id=bot_outbox.message AND m.kind='tell'
               ))
           )",
        [],
    )?;
    // A held result whose week is over is given up, whether it still waits for a turn to ride with or was
    // released to go alone at an idle moment.
    let spent: Vec<i64> = ctx.db.prepare_cached(
        "SELECT o.id FROM bot_outbox o JOIN bot_state s ON s.key='held_outcome:'||o.id
         WHERE o.state IN ('deferred','pending') AND CAST(s.value AS INTEGER)<=?1 ORDER BY o.id",
    )?.query_map([ctx.now], |row| row.get(0))?.collect::<Result<_, _>>()?;
    for id in &spent {
        ctx.db.execute("UPDATE bot_outbox SET state='pending' WHERE id=?1", [id])?;
        untyped(ctx, *id, HELD_EXPIRED)?;
    }
    ctx.db.execute(CLEANUP_RIDING_STATE_SQL, [ctx.now])?;
    ctx.db.execute(CLEANUP_HELD_OUTCOME_STATE_SQL, [])?;
    ctx.db.execute(
        "DELETE FROM bot_state WHERE (key GLOB 'dispatch_until:*' OR key GLOB 'retry_task:*'
             OR key GLOB 'retry_count:*' OR key GLOB 'delivery_warned:*') AND NOT EXISTS (
             SELECT 1 FROM bot_outbox WHERE id=CAST(substr(bot_state.key,instr(bot_state.key,':')+1) AS INTEGER)
               AND state IN ('pending','typing','deferred'))",
        [],
    )?;
    ctx.db.execute(
        "DELETE FROM bot_state WHERE key GLOB 'person_starts:*' AND NOT EXISTS (
             SELECT 1 FROM person_pending WHERE task=CAST(substr(bot_state.key,15) AS INTEGER)
               AND state IN ('pending','delivering'))",
        [],
    )?;
    Ok(jobs + uncertain + expired_late + spent.len() + sleeping_dropped)
}

const CLEANUP_RIDING_STATE_SQL: &str =
    "DELETE FROM bot_state WHERE key GLOB 'riding:*' AND (CAST(value AS INTEGER)<=?1-3600000
       OR NOT EXISTS (SELECT 1 FROM bot_outbox WHERE id=CAST(substr(bot_state.key,8) AS INTEGER)
                      AND state='deferred'))";

const CLEANUP_HELD_OUTCOME_STATE_SQL: &str =
    "DELETE FROM bot_state WHERE key GLOB 'held_outcome:*' AND NOT EXISTS (SELECT 1 FROM bot_outbox
     WHERE id=CAST(substr(bot_state.key,14) AS INTEGER) AND state IN ('pending','typing','deferred'))";

/// Minimum positive grace window enforced after wake so an outbox row never expires with "0 seconds after wake".
pub(crate) const MIN_WAKE_GRACE_MS: i64 = 120 * 1_000;

/// How long a result whose agent stays busy is kept for it before it is given up.
pub(crate) const HOLD_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const HELD_EXPIRED: &str = "its agent was busy every time for 7 days.";

/// A result (an outcome that answers no message) whose agent was busy through its delivery window is never
/// dropped for that: it waits as a quiet note that rides with the bot's next turn, or goes on its own at the
/// agent's next idle moment (`desk::update_turn`). A week after it was queued it is given up.
fn hold_result(ctx: &Ctx<'_>, id: i64, created_ms: i64) -> rusqlite::Result<bool> {
    if ctx.now >= created_ms.saturating_add(HOLD_MS) {
        return Ok(false);
    }
    ctx.db.execute(
        "UPDATE bot_outbox SET state='deferred',retry_after_ms=0 WHERE id=?1 AND state='pending'",
        [id],
    )?;
    ctx.db.execute("DELETE FROM bot_outbox_busy WHERE outbox=?1", [id])?;
    ctx.db.execute(
        "INSERT OR IGNORE INTO bot_state(key,value) VALUES('held_outcome:'||?1,?2)",
        params![id, (created_ms + HOLD_MS).to_string()],
    )?;
    Ok(true)
}

fn expire_pending(ctx: &Ctx<'_>, id: i64) -> rusqlite::Result<bool> {
    let (state, window_ms, wake_ms, reason, result, created_ms, held, retried): (
        String,
        i64,
        Option<i64>,
        Option<String>,
        bool,
        i64,
        bool,
        bool,
    ) = ctx.db.query_row(
        "SELECT o.state, o.give_up_ms-coalesce(w.wake_ms,o.created_ms), w.wake_ms, b.reason,
                o.cause='outcome' AND o.message IS NULL, o.created_ms,
                EXISTS (SELECT 1 FROM bot_state WHERE key='held_outcome:'||o.id),
                EXISTS (SELECT 1 FROM bot_state WHERE key IN ('retry_count:'||o.id, 'retry_task:'||o.id))
         FROM bot_outbox o LEFT JOIN bot_outbox_wake w ON w.outbox=o.id
         LEFT JOIN bot_outbox_busy b ON b.outbox=o.id WHERE o.id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
    )?;
    if state != "pending" || reconcile_pending(ctx, id)? {
        return Ok(false);
    }
    // The person queue owns this terminal until the model switch can
    // safely finish. Recheck at most once per wake window, up to the
    // same hard lifetime used for other session replacements.
    if ctx.now < created_ms.saturating_add(SESSION_REPLACE_CAP_MS)
        && ctx.db.execute(
            "UPDATE bot_outbox SET give_up_ms=min(created_ms+?2,?3)
             WHERE id=?1 AND cause IN ('message','outcome') AND message IS NOT NULL
               AND EXISTS(SELECT 1 FROM person_pending p JOIN journal j ON j.id=p.task
                 WHERE p.bot=bot_outbox.bot AND p.state IN ('pending','delivering')
                   AND j.detail LIKE 'Model switch%')",
            params![id, SESSION_REPLACE_CAP_MS, ctx.now.saturating_add(MIN_WAKE_GRACE_MS)],
        )? == 1
    {
        return Ok(false);
    }
    // Re-defer only while the agent is genuinely busy or for a held result that has not hit
    // transport/admission retry failures. Otherwise a held outcome with repeated retry failures
    // would bounce between `deferred` and `pending` for 7 days.
    let busy = matches!(reason.as_deref(), Some("working" | "ready" | "prompt"));
    if result && (busy || (held && !retried)) {
        if hold_result(ctx, id, created_ms)? {
            return Ok(true);
        }
        ctx.db.execute("DELETE FROM bot_state WHERE key='held_outcome:'||?1", [id])?;
        untyped(ctx, id, HELD_EXPIRED)?;
        return Ok(true);
    }
    // Enforce a positive minimum wake-grace window (>= 120s) when `give_up_ms` is already near or at `now`
    // right after wake, rather than clamping to `0 seconds after wake` and expiring immediately.
    if let Some(wake_ms) = wake_ms
        && window_ms < MIN_WAKE_GRACE_MS
    {
        let effective_wake = if wake_ms.saturating_add(MIN_WAKE_GRACE_MS) <= ctx.now {
            ctx.now
        } else {
            wake_ms
        };
        let grace_until = effective_wake.saturating_add(MIN_WAKE_GRACE_MS);
        ctx.db.execute(
            "INSERT INTO bot_outbox_wake(outbox,wake_ms) VALUES(?1,?2)
             ON CONFLICT(outbox) DO UPDATE SET wake_ms=excluded.wake_ms",
            params![id, effective_wake],
        )?;
        ctx.db.execute(
            "UPDATE bot_outbox SET give_up_ms=max(give_up_ms,?2), retry_after_ms=0
             WHERE id=?1 AND state='pending'",
            params![id, grace_until],
        )?;
        return Ok(false);
    }
    let mut window = notes::span(window_ms.max(0) as u64 / 1000);
    if wake_ms.is_some() { window.push_str(" after wake"); }
    let why = match reason.as_deref() {
        Some("working") => format!("its agent was busy when the delivery window ended ({window})."),
        Some("prompt") => format!("its agent was waiting at a prompt when the delivery window ended ({window})."),
        Some("ready") => format!("the delivery window ended ({window}) while it was queued after a busy turn."),
        _ => format!("its agent could not be reached within {window}."),
    };
    if held {
        ctx.db.execute("DELETE FROM bot_state WHERE key='held_outcome:'||?1", [id])?;
    }
    untyped(ctx, id, &why)?;
    Ok(true)
}

/// Takes `bot` out of every exchange it is part of: the person stopped it, turned its messages off, or removed
/// it. Each piece of work it has something open in is ended as a whole, what was waiting to be typed for it is
/// not typed, and every bot that waited for an answer is told. Returns how many asks and hand-offs ended.
pub(crate) fn stop(ctx: &Ctx<'_>, bot: &Bot, why: Why) -> rusqlite::Result<usize> {
    if matches!(why, Why::Person | Why::Session | Why::Prompt | Why::Removed) {
        ctx.db.execute(
            "UPDATE helper_followups SET cancelled=1 WHERE bot=?1 AND (outbox IS NULL OR outbox IN
             (SELECT id FROM bot_outbox WHERE bot=?1 AND state IN ('pending','typing')))",
            [&bot.id],
        )?;
        ctx.db.execute(
            "UPDATE helper_review_chains SET state='skipped' WHERE bot=?1 AND state IN ('pending','running')",
            [&bot.id],
        )?;
        ctx.db.execute(
            "UPDATE bot_outbox SET state='dropped', detail='The bot was stopped.'
             WHERE state='pending' AND id IN (SELECT outbox FROM helper_followups WHERE bot=?1 AND cancelled=1)",
            [&bot.id],
        )?;
    }
    let works: Vec<i64> = ctx
        .db
        .prepare_cached(
            "SELECT DISTINCT m.work FROM bot_messages m JOIN bot_work w ON w.id=m.work
             WHERE w.state='open' AND (m.sender=?1 OR m.receiver=?1)
               AND (m.state IN ('open','accepted')
                    OR EXISTS (SELECT 1 FROM bot_outbox o
                               WHERE o.work=m.work AND o.bot=?1 AND o.cause='message' AND o.state IN ('pending','deferred')))
             ORDER BY m.work",
        )?
        .query_map([&bot.id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let name = notes::line(&bot.name);
    let ended_why = format!("{name} {}", why.clause());
    let mut ended = 0;
    for work in works {
        // A session SwarmHub ended on its own does not end the hand-offs it is part of: they stay open, and one
        // it received is given back to it on its next turn. Only its asks end. The person's Stop ends them all.
        if matches!(why, Why::Session | Why::Prompt)
            && ctx.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_messages WHERE work=?1 AND kind='handoff' AND state IN ('open','accepted'))",
                [work],
                |row| row.get::<_, bool>(0),
            )?
        {
            let asks: Vec<Message> = ctx
                .db
                .prepare_cached(&format!(
                    "SELECT {MESSAGE} FROM bot_messages WHERE work=?1 AND kind='ask' AND state IN ('open','accepted')
                     AND (sender=?2 OR receiver=?2) ORDER BY id"
                ))?
                .query_map(params![work, bot.id], read_message)?
                .collect::<Result<_, _>>()?;
            for about in asks {
                ctx.db.execute(
                    "UPDATE bot_outbox SET state='dropped',detail=?2 WHERE message=?1 AND cause='message' AND state IN ('pending','deferred')",
                    params![about.id, ended_why],
                )?;
                end_stopped(ctx, bot, &about, &name, &ended_why, why)?;
                ended += 1;
            }
            give_back(ctx, bot, work)?;
            continue;
        }
        ctx.db.execute(
            "UPDATE bot_work SET state='stopped',ended_ms=?2,ended_why=?3 WHERE id=?1",
            params![work, ctx.now, ended_why],
        )?;
        ctx.db.execute(
            // A message that was not typed yet is not typed. An answer that was already given still arrives.
            "UPDATE bot_outbox SET state='dropped',detail=?2 WHERE work=?1 AND cause IN ('message','notice') AND state IN ('pending','deferred')",
            params![work, ended_why],
        )?;
        let open: Vec<Message> = ctx
            .db
            .prepare_cached(&format!(
                "SELECT {MESSAGE} FROM bot_messages WHERE work=?1 AND state IN ('open','accepted') ORDER BY id"
            ))?
            .query_map([work], read_message)?
            .collect::<Result<_, _>>()?;
        for about in open {
            end_stopped(ctx, bot, &about, &name, &ended_why, why)?;
            ended += 1;
        }
    }
    Ok(ended)
}

/// Ends one ask or hand-off because `bot` was stopped: both histories say so, and the bot that waited is told.
fn end_stopped(ctx: &Ctx<'_>, bot: &Bot, about: &Message, name: &str, ended_why: &str, why: Why) -> rusqlite::Result<()> {
    close_message(ctx, about.id, "stopped")?;
    // As in `end_unanswered`: the server asked for the card's bot, and the card stays open for the person.
    if super::card_fallback::card_of(ctx.db, about.id)?.is_some() {
        return Ok(());
    }
    if super::text_question::ended(ctx, about.id, about.sender == bot.id)? {
        return Ok(());
    }
    let (from, to) = (
        notes::line(&super::name_of(ctx.db, &about.sender)),
        notes::line(&super::name_of(ctx.db, &about.receiver)),
    );
    let kind = word(&about.kind);
    let line = format!(
        "{ended_why}, so {from}'s {kind} #{} to {to} ended without an answer.",
        about.id
    );
    for party in [&about.sender, &about.receiver] {
        let line_about = About {
            code: Some("stopped"),
            message: Some(about.id),
            ..About::default()
        };
        entry(ctx, party, "notice", &line, line_about, false, false)?;
    }
    // The bot that waited for the answer must act on this: its agent is told. Nobody else's is.
    if about.sender != bot.id {
        let outbox = post(
            ctx,
            Post {
                bot: &about.sender,
                text: &notes::stopped(name, about.id, kind, why.clause()),
                cause: "outcome",
                message: Some(about.id),
                work: Some(about.work),
                ..Post::default()
            },
        )?;
        super::coalesce::apply_for_outcomes(
            ctx,
            &about.sender,
            &[outbox],
            true,
            None,
            super::coalesce::window_ms(),
        )?;
    } else {
        super::coalesce::on_sibling_closed(ctx, &about.sender, None)?;
    }
    Ok(())
}

/// Every open hand-off `bot` received that already reached its agent is given back to it on its next turn: its
/// session ended without the person stopping it (a context rotation, a quota switch, a crash, a Browser Box
/// restart). Its asks are left as they are.
pub(crate) fn give_back_all(ctx: &Ctx<'_>, bot: &Bot) -> rusqlite::Result<()> {
    let works: Vec<i64> = ctx
        .db
        .prepare_cached(
            "SELECT DISTINCT m.work FROM bot_messages m JOIN bot_work w ON w.id=m.work
             WHERE w.state='open' AND m.kind='handoff' AND m.receiver=?1 AND m.state IN ('open','accepted') ORDER BY m.work",
        )?
        .query_map([&bot.id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for work in works {
        give_back(ctx, bot, work)?;
    }
    Ok(())
}

/// Maximum total lifetime a non-held outbox row may be extended across repeated session replacements.
const SESSION_REPLACE_CAP_MS: i64 = 2 * 60 * 60 * 1_000;

/// Grants pending outbox rows a fresh delivery window when SwarmHub intentionally ends or replaces
/// `bot`'s session (context rotation, idle reaper, quota switch), and clears stale `bot_outbox_busy`
/// rows afterwards so a `Turn::Offline` observation on the next tick cannot revert `give_up_ms` into
/// the past. Caps total lifetime so repeated session rotations cannot keep a row pending indefinitely
/// (2 hours for non-held rows, or `HOLD_MS` if already held).
pub(crate) fn refresh_pending_on_session_replace(ctx: &Ctx<'_>, bot: &str) -> rusqlite::Result<()> {
    let window = seconds(ctx.set.deliver_seconds).max(MIN_WAKE_GRACE_MS);
    ctx.db.execute(
        "UPDATE bot_outbox
         SET give_up_ms=max(
             give_up_ms,
             min(
                 CASE
                     WHEN EXISTS (SELECT 1 FROM bot_state WHERE key='held_outcome:'||bot_outbox.id)
                     THEN created_ms + ?3
                     ELSE created_ms + ?4
                 END,
                 max(coalesce(
                     (SELECT original_deadline_ms FROM bot_outbox_busy WHERE outbox=bot_outbox.id),
                     give_up_ms), ?2))),
             retry_after_ms=0
         WHERE bot=?1 AND state='pending'
           AND NOT EXISTS (SELECT 1 FROM bot_state WHERE key IN ('retry_count:'||bot_outbox.id, 'retry_task:'||bot_outbox.id))",
        params![bot, ctx.now.saturating_add(window), HOLD_MS, SESSION_REPLACE_CAP_MS],
    )?;
    // Only stamp a fresh wake marker on rows that actually have at least `MIN_WAKE_GRACE_MS` left;
    // never stamp `wake_ms = now` onto an already-capped/expired or failed-retrying row.
    ctx.db.execute(
        "INSERT INTO bot_outbox_wake(outbox,wake_ms)
         SELECT id,?2 FROM bot_outbox
         WHERE bot=?1 AND state='pending' AND give_up_ms>=?2+?3
           AND NOT EXISTS (SELECT 1 FROM bot_state WHERE key IN ('retry_count:'||bot_outbox.id, 'retry_task:'||bot_outbox.id))
         ON CONFLICT(outbox) DO UPDATE SET wake_ms=excluded.wake_ms",
        params![bot, ctx.now, MIN_WAKE_GRACE_MS],
    )?;
    ctx.db.execute(
        "DELETE FROM bot_outbox_busy WHERE outbox IN
         (SELECT id FROM bot_outbox WHERE bot=?1 AND state='pending')",
        [bot],
    )?;
    // Clear stale terminal bindings on bot-owned person_pending rows so automatic session
    // replacements retarget to the bot's new terminal instead of failing with NotSent.
    ctx.db.execute(
        "UPDATE person_pending SET address='', created_ms=0
         WHERE bot=?1 AND state IN ('pending', 'delivering')",
        [bot],
    )?;
    Ok(())
}

/// Checks whether an `accepted` hand-off whose `bot_work.owner != about.receiver` is provably
/// stranded by an ended descendant hand-off (e.g. legacy nested hand-offs completed before owner
/// restoration existed). If proven, restores `bot_work.owner` back to `about.receiver`, logs the
/// repair, and returns `Ok(Some(ended_child_id))`.
fn repair_stranded_accepted_handoff(
    ctx: &Ctx<'_>,
    about: &Message,
    current_work: &Work,
) -> rusqlite::Result<Option<i64>> {
    if about.kind != "handoff"
        || about.state != "accepted"
        || current_work.state != "open"
        || current_work.owner == about.receiver
    {
        return Ok(None);
    }
    let has_later_live_handoff: bool = ctx.db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM bot_messages
             WHERE work=?1 AND kind='handoff' AND state IN ('open','accepted') AND id>?2
         )",
        params![about.work, about.id],
        |row| row.get(0),
    )?;
    if has_later_live_handoff {
        return Ok(None);
    }
    let latest_accepted_child: Option<(i64, String, String)> = ctx
        .db
        .query_row(
            "SELECT m.id, m.receiver, m.state FROM bot_messages m
             WHERE m.work=?1 AND m.kind='handoff' AND m.id>?2
               AND EXISTS (
                   SELECT 1 FROM bot_messages a
                   WHERE a.work=?1 AND a.kind='accept' AND a.about=m.id
               )
             ORDER BY m.id DESC LIMIT 1",
            params![about.work, about.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((child_id, child_receiver, child_state)) = latest_accepted_child else {
        return Ok(None);
    };
    if child_receiver != current_work.owner
        || !matches!(child_state.as_str(), "answered" | "declined" | "stopped")
    {
        return Ok(None);
    }
    let updated = ctx.db.execute(
        "UPDATE bot_work SET owner=?2 WHERE id=?1 AND state='open' AND owner=?3",
        params![about.work, about.receiver, current_work.owner],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    let owner_name = notes::line(&super::name_of(ctx.db, &current_work.owner));
    let receiver_name = notes::line(&super::name_of(ctx.db, &about.receiver));
    let note = format!(
        "Repaired stranded owner on work #{} for accepted hand-off #{} from {} back to {} after ended sub-handoff #{} ({}).",
        about.work, about.id, owner_name, receiver_name, child_id, child_state
    );
    eprintln!("SwarmHub: {note}");
    entry(
        ctx,
        &about.receiver,
        "notice",
        &note,
        About {
            code: Some("handoff_owner_repaired"),
            message: Some(about.id),
            ..About::default()
        },
        false,
        false,
    )?;
    Ok(Some(child_id))
}

fn drop_stale_handoff_resume(ctx: &Ctx<'_>, message_id: i64) -> rusqlite::Result<()> {
    ctx.db.execute(
        "UPDATE bot_outbox SET state='dropped',detail='Hand-off owner mismatch; skipped resume.'
         WHERE id IN (SELECT outbox FROM bot_handoff_resume WHERE message=?1)
           AND state IN ('pending','deferred')",
        [message_id],
    )?;
    Ok(())
}

fn log_skipped_handoff_resume(
    ctx: &Ctx<'_>,
    about: &Message,
    current_owner: &str,
) -> rusqlite::Result<()> {
    let owner_name = notes::line(&super::name_of(ctx.db, current_owner));
    let receiver_name = notes::line(&super::name_of(ctx.db, &about.receiver));
    let note = format!(
        "Skipped bot_handoff_resume for {} hand-off #{} on work #{}: bot_work.owner is {} (not {}).",
        about.state, about.id, about.work, owner_name, receiver_name
    );
    eprintln!("SwarmHub: {note}");
    let already_logged: bool = ctx.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_history WHERE bot=?1 AND code='handoff_resume_skipped' AND message=?2)",
        params![about.receiver, about.id],
        |row| row.get(0),
    )?;
    if !already_logged {
        entry(
            ctx,
            &about.receiver,
            "notice",
            &note,
            About {
                code: Some("handoff_resume_skipped"),
                message: Some(about.id),
                ..About::default()
            },
            false,
            false,
        )?;
    }
    Ok(())
}

/// The hand-offs `bot` received in `work` that are still open and reached its agent go back to it on its next
/// turn, once: the row is deferred, so it rides with the bot's next task and does not start a session by
/// itself. One it had not accepted yet gets a new accept clock when it is given back. Its sender is told now,
/// quietly. One that never reached the agent is still on its way, and is left as it is.
fn give_back(ctx: &Ctx<'_>, bot: &Bot, work_id: i64) -> rusqlite::Result<()> {
    let mut current_work = work(ctx.db, work_id)?;
    if current_work.state != "open" {
        return Ok(());
    }
    let open: Vec<Message> = ctx
        .db
        .prepare_cached(&format!(
            "SELECT {MESSAGE} FROM bot_messages WHERE work=?1 AND kind='handoff' AND receiver=?2
             AND (state='accepted' OR (state='open' AND delivered_ms IS NOT NULL)) ORDER BY id"
        ))?
        .query_map(params![work_id, bot.id], read_message)?
        .collect::<Result<_, _>>()?;
    for about in open {
        let accepted = about.state == "accepted";
        if accepted && current_work.owner != about.receiver {
            if repair_stranded_accepted_handoff(ctx, &about, &current_work)?.is_some() {
                current_work.owner = about.receiver.clone();
            } else {
                drop_stale_handoff_resume(ctx, about.id)?;
                let active_child_delegation: bool = ctx.db.query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM bot_messages
                         WHERE work=?1 AND kind='handoff' AND state='accepted' AND id>?2 AND receiver=?3
                     )",
                    params![work_id, about.id, current_work.owner],
                    |row| row.get(0),
                )?;
                if !active_child_delegation {
                    log_skipped_handoff_resume(ctx, &about, &current_work.owner)?;
                }
                continue;
            }
        } else if !accepted && current_work.owner != about.sender {
            drop_stale_handoff_resume(ctx, about.id)?;
            log_skipped_handoff_resume(ctx, &about, &current_work.owner)?;
            continue;
        }
        let waiting: bool = ctx.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_handoff_resume r JOIN bot_outbox o ON o.id=r.outbox
             WHERE r.message=?1 AND o.state IN ('pending','deferred'))",
            [about.id],
            |row| row.get(0),
        )?;
        if waiting {
            continue;
        }
        ctx.db.execute(
            "UPDATE bot_outbox SET state='dropped',detail='It is given back on the next turn.'
             WHERE message=?1 AND bot=?2 AND cause='message' AND state IN ('pending','deferred')",
            params![about.id, bot.id],
        )?;
        if !accepted {
            ctx.db.execute("UPDATE bot_messages SET delivered_ms=NULL,deadline_ms=NULL WHERE id=?1", [about.id])?;
            ctx.db.execute("DELETE FROM bot_handoff_busy WHERE message=?1", [about.id])?;
            ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [busy_queued_key(about.id)])?;
        }
        let from = super::name_of(ctx.db, &about.sender);
        let text = notes::given_back(ctx.cmd, &from, about.id, &about.text, accepted, ctx.set);
        let row = post(
            ctx,
            Post {
                bot: &bot.id,
                text: &text,
                cause: "message",
                message: Some(about.id),
                work: Some(work_id),
                deferred: true,
                ..Post::default()
            },
        )?;
        ctx.db.execute(
            "INSERT INTO bot_handoff_resume(outbox,message,sender_told) VALUES (?1,?2,1)",
            params![row, about.id],
        )?;
        post(
            ctx,
            Post {
                bot: &about.sender,
                text: &notes::handoff_given_back(&bot.name, about.id),
                cause: "note",
                deferred: true,
                ..Post::default()
            },
        )?;
    }
    Ok(())
}

/// How long a given-back hand-off waits for its receiver's next turn before its sender hears it still waits.
const GIVEN_BACK_WAIT_MS: i64 = 24 * 60 * 60 * 1_000;

/// Clock step: a hand-off given back a day ago whose receiver has had no turn since is still open. Its sender is
/// told once, quietly, with how the person can cancel it. Returns how many senders were told.
pub(crate) fn given_back_waiting(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    let late: Vec<(i64, i64)> = ctx
        .db
        .prepare_cached(
            "SELECT r.outbox,r.message FROM bot_handoff_resume r JOIN bot_outbox o ON o.id=r.outbox
             JOIN bot_messages m ON m.id=r.message
             JOIN bot_work w ON w.id=m.work
             WHERE r.still_open_told=0 AND o.state IN ('pending','deferred') AND o.created_ms<=?1
               AND w.state='open'
               AND ((m.state='accepted' AND w.owner=m.receiver)
                    OR (m.state='open' AND w.owner=m.sender))",
        )?
        .query_map([ctx.now - GIVEN_BACK_WAIT_MS], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (outbox, id) in &late {
        ctx.db.execute("UPDATE bot_handoff_resume SET still_open_told=1 WHERE outbox=?1", [outbox])?;
        let Some(about) = message(ctx.db, *id)? else { continue };
        let to = super::name_of(ctx.db, &about.receiver);
        post(
            ctx,
            Post {
                bot: &about.sender,
                text: &notes::given_back_still_open(&to, &about.receiver, *id),
                cause: "note",
                deferred: true,
                ..Post::default()
            },
        )?;
    }
    Ok(late.len())
}

/// The person cancels an open ask or hand-off: it closes, nothing of it is typed any more, the bot that
/// sent it is told, and the bot that had it is told quietly to stop. Its work ends when nothing else in it
/// is open.
pub(crate) fn cancel(ctx: &Ctx<'_>, id: i64) -> rusqlite::Result<Result<String, String>> {
    let Some(about) = message(ctx.db, id)?.filter(|m| matches!(m.kind.as_str(), "ask" | "handoff")) else {
        return Ok(Err(format!("There is no ask or hand-off #{id}.")));
    };
    let kind = word(&about.kind).to_owned();
    if !matches!(about.state.as_str(), "open" | "accepted") {
        return Ok(Err(format!("The {kind} #{id} is no longer open, so there is nothing to cancel.")));
    }
    close_message(ctx, id, "stopped")?;
    ctx.db.execute(
        "UPDATE bot_outbox SET state='dropped',detail='The person cancelled it.'
         WHERE message=?1 AND state IN ('pending','deferred')",
        [id],
    )?;
    let ended_why = format!("The person cancelled {kind} #{id}");
    ctx.db.execute(
        "UPDATE bot_work SET state='stopped',ended_ms=?2,ended_why=?3 WHERE id=?1 AND state='open'
         AND NOT EXISTS (SELECT 1 FROM bot_messages WHERE work=?1 AND state IN ('open','accepted'))",
        params![about.work, ctx.now, ended_why],
    )?;
    restore_parent_handoff_owner(ctx, &about)?;
    let (from, to) = (
        notes::line(&super::name_of(ctx.db, &about.sender)),
        notes::line(&super::name_of(ctx.db, &about.receiver)),
    );
    let line = format!("The person cancelled {from}'s {kind} #{id} to {to}.");
    for party in [&about.sender, &about.receiver] {
        let line_about = About {
            code: Some("stopped"),
            message: Some(id),
            ..About::default()
        };
        entry(ctx, party, "notice", &line, line_about, false, false)?;
    }
    let outbox = post(
        ctx,
        Post {
            bot: &about.sender,
            text: &notes::cancelled_for_sender(&to, id, &kind),
            cause: "outcome",
            message: Some(id),
            work: Some(about.work),
            ..Post::default()
        },
    )?;
    super::coalesce::apply_for_outcomes(
        ctx,
        &about.sender,
        &[outbox],
        true,
        None,
        super::coalesce::window_ms(),
    )?;
    post(
        ctx,
        Post {
            bot: &about.receiver,
            text: &notes::cancelled_for_receiver(&from, id, &kind),
            cause: "note",
            deferred: true,
            ..Post::default()
        },
    )?;
    Ok(Ok(format!("Cancelled {kind} #{id} from {from} to {to}.")))
}

/// The person stopped the agent of this launch: whatever was typed into it so far got its answer or never will,
/// so a later reply is not read as an answer to it.
pub(crate) fn floor(ctx: &Ctx<'_>, key: &str) -> rusqlite::Result<()> {
    ctx.db.execute(
        "INSERT INTO bot_state (key,value) SELECT 'floor:'||?1, coalesce(max(id),0) FROM journal WHERE true
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [key],
    )?;
    Ok(())
}

/// What the workspace typed as the task with this journal row.
pub(super) struct Typed {
    pub(super) task: i64,
    uncertain: bool,
    pub(super) outbox: i64,
    cause: String,
    message: Option<i64>,
    checkin: Option<i64>,
    promise: Option<i64>,
    quiet: bool,
    goal: Option<i64>,
    mission: Option<i64>,
}

/// What was typed into the turn that a reply ends.
pub(super) struct Turn {
    /// The journal rows of its tasks, oldest first.
    tasks: Vec<i64>,
    /// Those of them the workspace typed.
    pub(super) typed: Vec<Typed>,
    newest_person_task: bool,
}

impl Turn {
    /// The newest thing typed before the reply came from the workspace, so the reply is the bot speaking by itself.
    fn ours(&self) -> bool {
        self.typed.last().is_some_and(|item| Some(&item.task) == self.tasks.last())
    }

    /// Nothing the person wrote is part of the turn at all.
    pub(super) fn only_ours(&self) -> bool {
        self.ours() && self.typed.len() == self.tasks.len()
    }
}

const TURN_TASKS_SQL: &str =
    "SELECT t.id FROM journal l JOIN journal t ON t.id=l.id
     WHERE l.launch_key=?1 AND t.kind='task' AND t.state!='not_sent' AND t.text!=''
       AND t.id>?2 AND t.id<?3
     UNION
     SELECT t.id FROM journal l JOIN journal t
       ON t.core_id=l.core_id AND t.address=l.address AND t.created_ms=l.created_ms
     WHERE l.launch_key=?1 AND t.kind='task' AND t.state!='not_sent' AND t.text!=''
       AND t.id>?2 AND t.id<?3
     ORDER BY 1";

/// The turn that ends with the reply `reply` of the launch `key`. `past`: the reply is an old one, and a Stop
/// after it has no say in where its turn began.
pub(super) fn turn(db: &Connection, key: &str, reply: i64, past: bool) -> rusqlite::Result<Turn> {
    // The turn that ends with this reply began after the reply before it, or after the person's last Stop.
    let previous: i64 = db.query_row(
        "SELECT max(coalesce((SELECT max(id) FROM journal WHERE reply_for=?1 AND kind='reply' AND id<?2
                                AND answers_task IS NULL AND detail IS NOT 'fast_desk' AND detail IS NOT 'quota_choice' AND detail IS NOT 'whatsapp_draft' AND detail IS NOT 'telegram_draft' AND detail IS NOT 'line_draft' AND detail IS NOT 'wechat_draft' AND detail IS NOT 'messenger_draft' AND detail IS NOT 'github_draft'),0),
                    coalesce((SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='floor:'||?1
                                AND (NOT ?3 OR CAST(value AS INTEGER)<?2)),0))",
        params![key, reply, past],
        |row| row.get(0),
    )?;
    let tasks: Vec<i64> = db
        .prepare_cached(TURN_TASKS_SQL)?
        .query_map(params![key, previous, reply], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut typed = Vec::new();
    let mut newest_person_task = false;
    for task in &tasks {
        let found = db
            .query_row(
                "SELECT id,cause,message,checkin,promise,quiet,goal,mission,delivery_receipt IS 'uncertain' FROM bot_outbox
                 WHERE task=?1",
                [task],
                |row| {
                    Ok(Typed {
                        task: *task,
                        uncertain: row.get(8)?,
                        outbox: row.get(0)?,
                        cause: row.get(1)?,
                        message: row.get(2)?,
                        checkin: row.get(3)?,
                        promise: row.get(4)?,
                        quiet: row.get(5)?,
                        goal: row.get(6)?,
                        mission: row.get(7)?,
                    })
                },
            )
            .optional()?;
        newest_person_task = found.is_none();
        if let Some(item) = found {
            // A chat reply can be a follow-up to earlier work even when only one peer task
            // was attempted. Require the exact message response or a settled journal receipt.
            if item.uncertain && item.checkin.is_none() {
                let sent: bool = db.query_row("SELECT state='sent' FROM journal WHERE id=?", [task], |r| r.get(0))?;
                if !sent { continue; }
            }
            typed.push(item);
        }
    }
    Ok(Turn { tasks, typed, newest_person_task })
}

/// A reply the agent of `bot` saved (journal row `reply`, for the launch `key`). This is where a turn the
/// workspace started ends:
/// - blocks in the reply that address another bot are passed on as messages;
/// - a turn that another bot's ask or hand-off started and that ended with it still open gets one reminder;
/// - a recurring check-in or a trigger wake that reports nothing leaves nothing (`quiet_turns`);
/// - anything else the bot wrote after something the workspace typed is put into its history as what it said.
///   The row carries the reply's journal id, so an app that followed the same turn shows it once.
pub(crate) fn on_reply(
    ctx: &Ctx<'_>,
    bot: &Bot,
    key: &str,
    reply: i64,
    text: &str,
) -> rusqlite::Result<()> {
    let db = ctx.db;
    // Automatic choice defaults are disabled (no-op).
    super::card_defaults::record_isolated(ctx, bot, key, reply, text);
    // Every card of the reply is open until it is answered, replaced, out of date or withdrawn (`card_life`).
    super::card_life::record_isolated(ctx, bot, key, reply, text);
    // Cards the main bot decides first are no news for the person yet: what it leaves to them notifies then.
    let hidden_cards = super::card_fallback::hides_all(db, ctx.now, reply)?;
    let turn = turn(db, key, reply, false)?;
    let (ours, only_ours) = (turn.ours(), turn.only_ours());
    let Turn { tasks, typed, newest_person_task } = turn;
    let newest = typed.last();
    let visible = blocks::visible(text);
    if let Some(task) = tasks.last() {
        // Only the owner who started this turn's work can settle its root by replying in chat.
        let work: Option<i64> = db.query_row(
            "SELECT id FROM bot_work WHERE anchor=?1 AND started_by=?2 AND owner=?2 ORDER BY id DESC LIMIT 1",
            params![task, bot.id], |row| row.get(0),
        ).optional()?;
        if let Some(outcome) = WorkOutcome::classify_for_work(db, work, text, false)? {
            db.execute(
                "UPDATE journal SET work_outcome=?2,work_outcome_bot=?3 WHERE id=?1 AND work_outcome IS NULL",
                params![reply, outcome.name(), bot.id],
            )?;
            if let Some(work) = work { outcome.record_work(ctx, work)?; }
        }
    }
    // A step of a goal that was typed into this turn: its report line says how the goal goes on.
    let step = match typed.iter().rev().find_map(|typed| typed.goal.map(|goal| (goal, typed.outbox))) {
        Some((goal, outbox)) => goals::settle(ctx, bot, goal, outbox, text)?,
        None => None,
    };
    // A cycle of a mission that was typed into this turn: its report line goes into the mission's journal.
    let cycle = match typed.iter().rev().find_map(|typed| typed.mission.map(|mission| (mission, typed.outbox))) {
        Some((mission, outbox)) => missions::settle(ctx, bot, mission, outbox, text, !only_ours)?,
        None => None,
    };
    // The person wrote to the bot and got its answer: a goal that waited for their decision goes on.
    if step.is_none() && newest_person_task {
        goals::person_answered(ctx, &bot.id)?;
    }
    let goal_news = |ctx: &Ctx<'_>| -> rusqlite::Result<()> {
        if let Some(line) = step.as_ref().and_then(|step| step.after.as_deref()) {
            let about = About { code: Some("goal"), ..About::default() };
            entry(ctx, &bot.id, "notice", line, about, true, true)?;
        }
        if let Some((line, notify)) = cycle.as_ref().and_then(|cycle| cycle.after.as_ref()) {
            let about = About { code: Some("mission"), ..About::default() };
            entry(ctx, &bot.id, "notice", line, about, true, *notify)?;
        }
        Ok(())
    };

    let read_only: bool = db.query_row(
        "SELECT document_read_only FROM journal WHERE launch_key=?1", [key], |r| r.get(0),
    )?;
    let commands = if read_only { Vec::new() } else { blocks::blocks(text) };
    let mut capped_pairs = Vec::new();
    for block in commands {
        let (to, sent) = match block {
            blocks::Block::Message { to, kind, text } => {
                let kind = Kind::parse(&kind).unwrap_or(Kind::Ask);
                let sent = send(ctx, bot, tasks.last().copied(), kind, &to, &text, "block")?;
                (to, sent)
            }
            blocks::Block::Request { name, purpose } => {
                let main = super::main_bot(db)?.filter(|main| main.id != bot.id);
                let sent = match main {
                    Some(main) => {
                        let ask = format!(
                            "{} asks for a new bot named \"{name}\". Purpose: {}\nYou decide: answer with a create_bot block for \"{name}\", or say why not.",
                            notes::line(&bot.name),
                            if purpose.is_empty() { "(none given)" } else { &purpose }
                        );
                        send(ctx, bot, tasks.last().copied(), Kind::Ask, &main.name, &ask, "block")?
                    }
                    None => Err(SendRefusal::Other("This server has no main bot that could create it. Tell the person: they can make one bot the main bot in its settings.".into())),
                };
                (name, sent)
            }
        };
        match sent {
            Ok(_) => {}
            Err(SendRefusal::PairLimit { reason, work, peer }) => {
                let about = About { code: Some("not_sent"), ..About::default() };
                entry(ctx, &bot.id, "notice", &reason, about, false, false)?;
                capped_pairs.push((work, peer));
            }
            Err(SendRefusal::Rate(why) | SendRefusal::Other(why)) => {
                let line = format!(
                    "{}'s message to {} was not sent. {why}",
                    notes::line(&bot.name),
                    notes::line(&to)
                );
                let about = About {
                    code: Some("not_sent"),
                    ..About::default()
                };
                entry(ctx, &bot.id, "notice", &line, about, false, false)?;
                // Told once. A bot that answers that with another message that cannot be sent is not told again.
                if newest.is_none_or(|typed| typed.cause != "notice") {
                    post(
                        ctx,
                        Post {
                            bot: &bot.id,
                            text: &notes::not_sent(&to, &why),
                            cause: "notice",
                            deferred: true,
                            ..Post::default()
                        },
                    )?;
                }
            }
        }
    }

    super::circuit_breaker::turn(db, &bot.id, tasks.last().copied(), ctx.now, reply, text);

    // A turn that was started by another bot's ask or hand-off and ended with it still open, without a word to
    // any bot: the bot is reminded, once, that its words in its own chat do not reach the bot that asked. They are
    // never taken for the answer: "I will look into it" is not one.
    let asked: Vec<i64> = typed
        .iter()
        .filter(|typed| typed.cause == "message")
        .filter_map(|typed| typed.message)
        .collect();
    for id in asked.into_iter().filter(|_| only_ours) {
        let Some(about) = message(db, id)?.filter(|about| {
            about.state == "open" && about.receiver == bot.id && about.kind != "tell"
        }) else {
            continue;
        };
        if read_only {
            // Only an explicit answer to this single incoming request can leave the
            // chat. Never forward prose from an unrelated or mixed turn.
            if typed.len() == 1 && about.kind == "ask" {
                let requester = super::name_of(db, &about.sender);
                for block in blocks::blocks(text) {
                    if let blocks::Block::Message { to, kind, text } = block
                        && kind == "tell" && to.eq_ignore_ascii_case(&requester) {
                        let _ = close(ctx, bot, id, Closing::Reply(&text), "block")?;
                        break;
                    }
                }
            }
            continue;
        }
        if capped_pairs.iter().any(|(work, peer)| *work == about.work && peer == &about.sender) {
            continue;
        }
        if grant_post_busy_grace(ctx, id)? {
            // This reply finished the prior turn during which `id` was queued; `id` now has a fresh
            // grace window and the receiver is about to process it, so skip a premature reminder.
            continue;
        }
        let wrote: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_messages WHERE sender=?1 AND id>?2)",
            params![bot.id, id],
            |row| row.get(0),
        )?;
        let reminded: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?1 AND cause='notice' AND message=?2)",
            params![bot.id, id],
            |row| row.get(0),
        )?;
        if wrote || reminded {
            continue;
        }
        let left = about
            .deadline_ms
            .map(|until| u64::try_from((until - ctx.now).max(0) / 1_000).unwrap_or(0));
        post(
            ctx,
            Post {
                bot: &bot.id,
                text: &notes::reminder(
                    ctx.cmd,
                    &super::name_of(db, &about.sender),
                    id,
                    word(&about.kind),
                    left,
                ),
                cause: "notice",
                message: Some(id),
                work: Some(about.work),
                // It concerns an ask, and asks wake: deferred, it would arrive after the ask lapsed.
                ..Post::default()
            },
        )?;
    }
    for item in &typed {
        if item.uncertain || item.checkin.is_some() {
            self::typed(ctx, item.outbox)?;
        }
        db.execute(
            "UPDATE bot_outbox SET outcome=CASE WHEN ?2 THEN 'replied' ELSE coalesce(outcome,'replied') END WHERE id=?1",
            params![item.outbox, item.uncertain || item.checkin.is_some()],
        )?;
        let _ = super::todos::on_helper_followup_replied(db, item.outbox, ctx.now)?;
    }
    // Marked when the reply was saved. Asked again, because what rode with the task may be known only now.
    let hidden = super::quiet_turns::settle(db, key, reply, text)?;
    let mut quiet = false;
    if let Some(checkin) = typed.iter().rev().find_map(|typed| typed.checkin) {
        quiet = only_ours && newest.is_some_and(|typed| typed.quiet) && notes::is_quiet(&visible);
        db.execute(
            "UPDATE bot_checkins SET last_outcome=?2 WHERE id=?1",
            params![checkin, if quiet { "quiet" } else { "reported" }],
        )?;
        // The answer to a first try can arrive after its second try was queued. A second try is posted
        // later than the firing it belongs to, which tells it from the next firing of a recurring check-in.
        db.execute(
            "UPDATE bot_outbox SET state='dropped',outcome='replied'
             WHERE cause='checkin' AND checkin=?1 AND state='pending'
               AND created_ms>(SELECT coalesce(last_fired_ms,0) FROM bot_checkins WHERE id=?1)",
            [checkin],
        )?;
    }
    if !only_ours && typed.iter().any(|typed| typed.mission.is_some()) && !visible.is_empty() {
        // The journal id lets the app match the person's reply even when the cycle was typed last.
        let prose = cycle.as_ref().map_or(text, |cycle| cycle.text.as_str());
        entry(ctx, &bot.id, "said", prose, About { journal: Some(reply), ..About::default() }, true, !hidden_cards)?;
        return goal_news(ctx);
    }
    if quiet || hidden || (visible.is_empty() && blocks::blocks(text).is_empty()) {
        return goal_news(ctx);
    }
    if !ours {
        // Mirror direct replies to tracked person messages (e.g. mobile / cross-device sends via
        // POST /api/bots/{id}/messages or recorded person messages) into `bot_history` with the
        // reply's `journal` id so desktop clients that did not stream the turn receive them, while
        // the sending Mac deduplicates cleanly by `herdrJournal`.
        if is_tracked_person_reply(db, &bot.id, key, reply, &tasks)? {
            let reply_at: i64 = db
                .query_row("SELECT at_ms FROM journal WHERE id=?1", [reply], |r| r.get(0))
                .optional()?
                .unwrap_or(ctx.now);
            let blocking = notes::blocks_work(text) && !hidden_cards;
            db.execute(
                "INSERT INTO bot_history (bot,kind,text,at_ms,unread,notify,code,journal)
                 SELECT ?1,'said',?2,?3,1,
                        ?4 AND coalesce((SELECT notifications FROM bots WHERE id=?1),1),
                        ?5,?6
                 WHERE EXISTS (SELECT 1 FROM bots WHERE id=?1 AND removed_ms IS NULL)
                   AND NOT EXISTS (SELECT 1 FROM bot_history WHERE journal=?6 AND kind='said')",
                params![bot.id, text, reply_at, blocking, PERSON_REPLY_CODE, reply],
            )?;
        }
        return goal_news(ctx);
    }
    let newest = newest.expect("a turn of ours has a typed task");
    let about = newest
        .message
        .map(|id| message(db, id))
        .transpose()?
        .flatten();
    // A check-in that fired into this turn is what the reply is the outcome of, whatever else was typed after it.
    let checkin = typed.iter().rev().find_map(|typed| typed.checkin);
    let code = match (newest.cause.as_str(), &about) {
        _ if checkin.is_some() => "checkin".to_owned(),
        ("message", Some(about)) => about.kind.clone(),
        (cause, _) => cause.to_owned(),
    };
    // What a bot says after a plain ask or tell is in its chat without an alert; the rest is news for the person.
    // A goal step is shown without its report line and without an alert: the goal's end is the news.
    // A mission cycle is shown the same way, unmarked: cycles come around the clock. Its weekly report is news.
    // A question that blocks work (a card with a default and a deadline) alerts the person whatever the turn was.
    let blocking = notes::blocks_work(text);
    let notify = !hidden_cards
        && (blocking
            || match &cycle {
                Some(cycle) if step.is_none() => cycle.notify,
                _ => step.is_none() && !matches!(code.as_str(), "ask" | "tell" | "notice"),
            });
    let unread = blocking || step.is_some() || cycle.as_ref().is_none_or(|cycle| cycle.unread);
    let code = match (&step, &cycle) {
        (Some(_), _) => "goal".to_owned(),
        (None, Some(_)) => "mission".to_owned(),
        (None, None) => code,
    };
    let text = match (&step, &cycle) {
        (Some(step), _) => step.text.as_str(),
        (None, Some(cycle)) => cycle.text.as_str(),
        (None, None) => text,
    };
    entry(
        ctx,
        &bot.id,
        "said",
        text,
        About {
            code: Some(&code),
            message: newest.message,
            journal: Some(reply),
            checkin,
            promise: newest.promise,
        },
        unread,
        notify,
    )?;
    goal_news(ctx)
}

// ---- For the app and for `bot list`.

#[derive(Serialize)]
pub(crate) struct Party {
    id: String,
    name: String,
}

#[derive(Serialize)]
pub(crate) struct MessageView {
    id: i64,
    work: i64,
    kind: String,
    from: Party,
    to: Party,
    text: String,
    about: Option<i64>,
    state: String,
    via: String,
    sent_ms: i64,
    delivered_ms: Option<i64>,
    deadline_ms: Option<i64>,
    ended_ms: Option<i64>,
    wakes: bool,
}

fn wakes_receiver(db: &Connection, message: &Message) -> bool {
    if message.kind == "accept" {
        return false;
    }
    let outbox: Option<(String, bool)> = db
        .prepare_cached(
            "SELECT o.state, EXISTS(SELECT 1 FROM bot_outbox_rides r WHERE r.outbox = o.id)
             FROM bot_outbox o
             WHERE o.message = ?1 AND o.cause IN ('message', 'outcome') AND o.state != 'dropped'
             ORDER BY o.id ASC LIMIT 1",
        )
        .and_then(|mut stmt| {
            stmt.query_row([message.id], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()
        })
        .ok()
        .flatten();
    if let Some((state, rode)) = outbox {
        return state != "deferred" && !rode;
    }
    match message.kind.as_str() {
        "ask" | "handoff" | "reply" | "decline" => true,
        "tell" => db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM bot_history WHERE message=?1 AND bot=?2 AND kind='message' AND notify=1)",
            )
            .and_then(|mut stmt| {
                stmt.query_row(params![message.id, message.receiver], |row| row.get(0))
            })
            .unwrap_or(false),
        _ => false,
    }
}

fn view(db: &Connection, message: Message) -> MessageView {
    let wakes = wakes_receiver(db, &message);
    MessageView {
        from: Party {
            name: super::name_of(db, &message.sender),
            id: message.sender,
        },
        to: Party {
            name: super::name_of(db, &message.receiver),
            id: message.receiver,
        },
        id: message.id,
        work: message.work,
        kind: message.kind,
        text: message.text,
        about: message.about,
        state: message.state,
        via: message.via,
        sent_ms: message.sent_ms,
        delivered_ms: message.delivered_ms,
        deadline_ms: message.deadline_ms,
        ended_ms: message.ended_ms,
        wakes,
    }
}

/// `bot_history.code` for genuine person-authored messages mirrored into the cross-device feed.
/// Stored under `kind = 'notice'` so SQLite schema 151's CHECK constraint stays untouched, and
/// projected as JSON `kind = "person"` when clients opt in via `include_person=1`.
pub(crate) const PERSON_MESSAGE_CODE: &str = "person_message";

/// `bot_history.code` for direct bot replies to tracked person messages (e.g. mobile sends via
/// `POST /api/bots/{id}/messages`), mirrored into `bot_history` so all devices stay in sync.
pub(crate) const PERSON_REPLY_CODE: &str = "person_reply";

/// True when `reply` on non-group launch `key` answers a tracked person message (present in
/// `person_pending` or mirrored as `person_message` in `bot_history`) and is not yet in `bot_history`.
fn is_tracked_person_reply(
    db: &Connection,
    bot_id: &str,
    launch_key: &str,
    reply: i64,
    tasks: &[i64],
) -> rusqlite::Result<bool> {
    let in_group: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM group_members WHERE launch_key=?1)",
        [launch_key],
        |row| row.get(0),
    )?;
    if in_group {
        return Ok(false);
    }
    let eligible_reply: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM journal
             WHERE id=?1 AND kind='reply' AND answers_task IS NULL AND in_reply_to IS NULL
               AND coalesce(detail, '') NOT IN (
                   'fast_desk', 'quota_choice',
                   'whatsapp_draft', 'telegram_draft', 'line_draft', 'wechat_draft', 'messenger_draft', 'github_draft'
               )
         ) AND NOT EXISTS(
             SELECT 1 FROM bot_history WHERE journal=?1 AND kind='said'
         )",
        [reply],
        |row| row.get(0),
    )?;
    if !eligible_reply {
        return Ok(false);
    }
    let linked_tracked: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM journal r
             WHERE r.id=?1 AND r.reply_to_id IS NOT NULL
               AND (EXISTS(SELECT 1 FROM person_pending p WHERE p.bot=?2 AND p.task=r.reply_to_id)
                 OR EXISTS(SELECT 1 FROM bot_history h WHERE h.bot=?2 AND h.code=?3 AND h.journal=r.reply_to_id))
         ) OR EXISTS(
             SELECT 1 FROM journal_reply_links l
             WHERE l.reply_id=?1
               AND (EXISTS(SELECT 1 FROM person_pending p WHERE p.bot=?2 AND p.task=l.task_id)
                 OR EXISTS(SELECT 1 FROM bot_history h WHERE h.bot=?2 AND h.code=?3 AND h.journal=l.task_id))
         )",
        params![reply, bot_id, PERSON_MESSAGE_CODE],
        |row| row.get(0),
    )?;
    if linked_tracked {
        return Ok(true);
    }
    let mut check_task = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM person_pending p WHERE p.bot=?1 AND p.task=?2)
             OR EXISTS(SELECT 1 FROM bot_history h WHERE h.bot=?1 AND h.code=?3 AND h.journal=?2)",
    )?;
    for task in tasks.iter().rev() {
        if check_task.query_row(params![bot_id, task, PERSON_MESSAGE_CODE], |row| {
            row.get::<_, bool>(0)
        })? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_internal_task_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    if super::rotation::background_marker(trimmed).is_some() {
        return true;
    }
    if trimmed.starts_with(notes::SERVER_LEAD)
        || trimmed.starts_with(notes::GIVEN_BACK_LEAD)
        || trimmed.starts_with(notes::MAIN_LEAD)
        || trimmed.starts_with("[SwarmHub] Unanswered user message(s):")
        || trimmed.starts_with("[SwarmHub] Vault request ")
    {
        return true;
    }
    let first_line = trimmed.lines().next().unwrap_or("");
    if let Some(rest) = first_line.strip_prefix('[')
        && let Some(close) = rest.find(']')
    {
        let header = &rest[..close];
        if header.ends_with(", from SwarmHub")
            || header.ends_with("passed on by SwarmHub")
            || header.starts_with("Message from the bot")
            || header.starts_with("Answer from the bot")
            || header.starts_with("Report from the bot")
        {
            return true;
        }
    }
    false
}

fn strip_message_tag(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("[SwarmHub message #")
        && let Some((_, after)) = rest.split_once("]\n")
    {
        return after.trim();
    }
    s
}

fn strip_attached_files(s: &str) -> &str {
    const HEADER: &str = "Attached files (name and terminal path):\n";
    let candidate = if let Some(rest) = s.strip_prefix(HEADER) {
        Some(("", rest))
    } else if let Some(at) = s.rfind(&format!("\n\n{HEADER}")) {
        Some((&s[..at], &s[at + 2 + HEADER.len()..]))
    } else if let Some(at) = s.rfind(&format!("\n{HEADER}")) {
        Some((&s[..at], &s[at + 1 + HEADER.len()..]))
    } else {
        None
    };
    if let Some((before, json_part)) = candidate
        && serde_json::from_str::<Vec<serde_json::Value>>(json_part.trim()).is_ok()
    {
        return before.trim();
    }
    s
}

/// Strips workspace envelopes (message tags, standing instructions, person profile, workspace
/// notes, dynamic context, attached-file JSON) down to the clean user-authored text while
/// preserving `"In reply to “...”\n..."` choice-answer quotes and masking secret-shaped tokens.
pub(crate) fn clean_person_message(raw: &str) -> String {
    let s = strip_message_tag(raw.trim());
    let s = strip_attached_files(s);
    let cleaned = super::rotation::sanitize_task(s, "");
    let cleaned = strip_message_tag(cleaned.trim());
    let cleaned = strip_attached_files(cleaned);
    crate::secret_mask::mask(cleaned.trim())
}

/// Mirrors a genuine person-authored message for `bot_id` into `bot_history` so other devices
/// (e.g., Mac desktop syncing mobile iOS sends) see it alongside bot replies. Never increments
/// `unread` or `notify`, and ignores internal/background/bot-to-bot tasks.
pub(crate) fn record_person_message(
    db: &Connection,
    bot_id: &str,
    task_id: i64,
    raw_text: &str,
    at_ms: i64,
    has_files: bool,
) -> rusqlite::Result<Option<i64>> {
    if super::rotation::background_marker(raw_text).is_some() {
        return Ok(None);
    }
    let cleaned = clean_person_message(raw_text);
    if is_internal_task_text(&cleaned) || (cleaned.is_empty() && !has_files) {
        return Ok(None);
    }
    db.query_row(
        "INSERT INTO bot_history (bot,kind,text,at_ms,unread,notify,code,journal)
         SELECT ?1,'notice',?2,?3,0,0,?4,?5
         WHERE EXISTS (SELECT 1 FROM bots WHERE id=?1 AND removed_ms IS NULL)
           AND NOT EXISTS (SELECT 1 FROM bot_history WHERE journal=?5 AND code=?4)
         RETURNING id",
        params![bot_id, cleaned, at_ms, PERSON_MESSAGE_CODE, task_id],
        |row| row.get(0),
    )
    .optional()
}

/// Mirrors a person-authored message sent to a running session identified by `launch_key`.
/// Skips helpers, unregistered agents, and group-chat member sessions.
pub(crate) fn record_person_message_for_launch(
    db: &Connection,
    launch_key: &str,
    task_id: i64,
    raw_text: &str,
    at_ms: i64,
    has_files: bool,
) -> rusqlite::Result<Option<i64>> {
    let in_group: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM group_members WHERE launch_key=?1)",
        [launch_key],
        |row| row.get(0),
    )?;
    if in_group {
        return Ok(None);
    }
    let super::Who::Bot(bot) = super::of_launch(db, launch_key)? else {
        return Ok(None);
    };
    record_person_message(db, &bot.id, task_id, raw_text, at_ms, has_files)
}

/// Removes a mirrored person message if its task was cancelled or failed before delivery.
pub(crate) fn delete_person_message(db: &Connection, task_id: i64) -> rusqlite::Result<usize> {
    db.execute(
        "DELETE FROM bot_history WHERE journal=?1 AND code=?2",
        params![task_id, PERSON_MESSAGE_CODE],
    )
}

/// A published file or workspace page artifact produced in the same turn as a `said` reply.
#[derive(Clone, Serialize)]
pub(crate) struct Publication {
    pub id: i64,
    pub kind: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
}

fn publications_for_reply(db: &Connection, journal_id: i64) -> rusqlite::Result<Vec<Publication>> {
    let Some((reply_for, core_id, address, created_ms)) = db
        .prepare_cached(
            "SELECT reply_for, core_id, address, created_ms FROM journal WHERE id=?1 AND kind='reply'",
        )?
        .query_row([journal_id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })
        .optional()?
    else {
        return Ok(Vec::new());
    };
    let map_publication = |row: &rusqlite::Row<'_>| {
        Ok(Publication {
            id: row.get(0)?,
            kind: row.get(1)?,
            title: row.get(2)?,
            page_id: row.get(3)?,
            revision: row.get(4)?,
        })
    };
    if !core_id.is_empty()
        && let (Some(addr), Some(created)) = (address.as_deref(), created_ms)
    {
        // Scope directly via composite `by_session (core_id, address, created_ms, id)` index
        // so both the prior-turn boundary and artifact range avoid `OR` table scans.
        let mut after_id: i64 = db
            .prepare_cached(
                "SELECT p.id
                 FROM journal p
                 WHERE p.core_id = ?1 AND p.address = ?2 AND p.created_ms = ?3 AND p.id < ?4
                   AND ((p.kind = 'task' AND p.state != 'not_sent'
                         AND coalesce(p.detail, '') NOT IN ('fast_desk_direct', 'fast_desk_action'))
                        OR (p.kind = 'reply' AND p.answers_task IS NULL
                            AND coalesce(p.detail, '') NOT IN (
                                'fast_desk', 'quota_choice',
                                'whatsapp_draft', 'telegram_draft', 'line_draft', 'wechat_draft', 'messenger_draft', 'github_draft'
                            )
                            AND trim(p.text) != ''))
                 ORDER BY p.id DESC
                 LIMIT 1",
            )?
            .query_row(params![core_id, addr, created, journal_id], |row| row.get(0))
            .optional()?
            .unwrap_or(0);
        if let Some(ref rf) = reply_for
            && let Some(launch_id) = db
                .prepare_cached(
                    "SELECT id FROM journal
                     WHERE launch_key = ?1 AND id < ?2 AND kind = 'task' AND state != 'not_sent'
                       AND coalesce(detail, '') NOT IN ('fast_desk_direct', 'fast_desk_action')",
                )?
                .query_row(params![rf, journal_id], |row| row.get::<_, i64>(0))
                .optional()?
        {
            after_id = after_id.max(launch_id);
        }
        let mut stmt = db.prepare_cached(
            "SELECT a.id,
                    CASE WHEN a.kind = 'page' OR a.page_id IS NOT NULL THEN 'page' ELSE 'file' END,
                    CASE WHEN a.kind = 'page' OR a.page_id IS NOT NULL
                         THEN coalesce(wp.title, NULLIF(a.detail, ''), 'Published Page')
                         ELSE coalesce(NULLIF(a.detail, ''), 'Published file') END,
                    a.page_id,
                    CASE WHEN a.kind = 'page' OR a.page_id IS NOT NULL
                         THEN coalesce(wp.revision, a.page_revision)
                         ELSE a.page_revision END
             FROM journal a
             LEFT JOIN workspace_pages wp ON wp.id = a.page_id
             WHERE a.core_id = ?1 AND a.address = ?2 AND a.created_ms = ?3
               AND a.id > ?4 AND a.id < ?5
               AND a.kind IN ('artifact', 'page')
             ORDER BY a.id ASC",
        )?;
        let rows = stmt
            .query_map(
                params![core_id, addr, created, after_id, journal_id],
                map_publication,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        return Ok(rows);
    }
    let Some(ref rf) = reply_for else {
        return Ok(Vec::new());
    };
    let launch_after: i64 = db
        .prepare_cached(
            "SELECT id FROM journal
             WHERE launch_key = ?1 AND id < ?2 AND kind = 'task' AND state != 'not_sent'
               AND coalesce(detail, '') NOT IN ('fast_desk_direct', 'fast_desk_action')",
        )?
        .query_row(params![rf, journal_id], |row| row.get(0))
        .optional()?
        .unwrap_or(0);
    let reply_after: i64 = db
        .prepare_cached(
            "SELECT coalesce(max(p.id), 0)
             FROM journal p
             WHERE p.reply_for = ?1 AND p.id < ?2
               AND ((p.kind = 'task' AND p.state != 'not_sent'
                     AND coalesce(p.detail, '') NOT IN ('fast_desk_direct', 'fast_desk_action'))
                    OR (p.kind = 'reply' AND p.answers_task IS NULL
                        AND coalesce(p.detail, '') NOT IN (
                            'fast_desk', 'quota_choice',
                            'whatsapp_draft', 'telegram_draft', 'line_draft', 'wechat_draft', 'messenger_draft', 'github_draft'
                        )
                        AND trim(p.text) != ''))",
        )?
        .query_row(params![rf, journal_id], |row| row.get(0))?;
    let after_id = launch_after.max(reply_after);
    let mut stmt = db.prepare_cached(
        "SELECT a.id,
                CASE WHEN a.kind = 'page' OR a.page_id IS NOT NULL THEN 'page' ELSE 'file' END,
                CASE WHEN a.kind = 'page' OR a.page_id IS NOT NULL
                     THEN coalesce(wp.title, NULLIF(a.detail, ''), 'Published Page')
                     ELSE coalesce(NULLIF(a.detail, ''), 'Published file') END,
                a.page_id,
                CASE WHEN a.kind = 'page' OR a.page_id IS NOT NULL
                     THEN coalesce(wp.revision, a.page_revision)
                     ELSE a.page_revision END
         FROM journal a
         LEFT JOIN workspace_pages wp ON wp.id = a.page_id
         WHERE a.reply_for = ?1 AND a.id > ?2 AND a.id < ?3
           AND a.kind IN ('artifact', 'page')
         ORDER BY a.id ASC",
    )?;
    let rows = stmt
        .query_map(params![rf, after_id, journal_id], map_publication)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// One line of a bot's history.
#[derive(Serialize)]
pub(crate) struct Entry {
    pub id: i64,
    pub bot: String,
    pub kind: String,
    pub text: String,
    pub at_ms: i64,
    pub unread: bool,
    pub notify: bool,
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_status_work: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_status_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<crate::routines::ResultPage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publications: Option<Vec<Publication>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkin: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promise: Option<i64>,
    /// For a message between bots: `out` in the history of the bot that wrote it, `in` in the other's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<MessageView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to_excerpt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
}

/// Which lines of the histories to read.
#[derive(Default)]
pub(crate) struct Lines<'a> {
    pub bot: Option<&'a str>,
    pub kind: Option<&'a str>,
    /// Lines after this id, oldest first. Without it: the newest lines.
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub limit: usize,
    /// Opt-in flag to include mirrored `person` messages (`code='person_message'`).
    /// Legacy clients omit it so they never receive `kind='person'` rows.
    pub include_person: bool,
}

fn sql_placeholders(n: usize) -> String {
    let mut s = String::with_capacity(n.saturating_mul(2));
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push('?');
    }
    s
}

struct JournalReplyMeta {
    kind: String,
    reply_for: Option<String>,
    core_id: String,
    address: Option<String>,
    created_ms: Option<i64>,
}

/// Bulk-resolves same-turn published file/page artifacts for a page of `said` replies.
/// Uses the partial index `journal_session_artifacts(core_id, address, created_ms, id)` so sessions
/// without any artifacts skip all per-reply boundary queries, and sessions with artifacts issue at
/// most one boundary lookup per distinct artifact turn rather than one per reply.
fn publications_for_replies(
    db: &Connection,
    said_replies: &[(i64, &JournalReplyMeta)],
) -> rusqlite::Result<std::collections::HashMap<i64, Vec<Publication>>> {
    use std::collections::{HashMap, HashSet};

    let mut out: HashMap<i64, Vec<Publication>> = HashMap::new();
    if said_replies.is_empty() {
        return Ok(out);
    }

    let mut by_session: HashMap<(String, String, i64), Vec<(i64, Option<String>)>> = HashMap::new();
    let mut by_reply_for: HashMap<String, Vec<i64>> = HashMap::new();
    for &(reply_id, meta) in said_replies {
        if meta.kind != "reply" {
            continue;
        }
        if !meta.core_id.is_empty()
            && let (Some(addr), Some(created)) = (meta.address.as_deref(), meta.created_ms)
        {
            by_session
                .entry((meta.core_id.clone(), addr.to_owned(), created))
                .or_default()
                .push((reply_id, meta.reply_for.clone()));
        } else if let Some(ref rf) = meta.reply_for {
            by_reply_for.entry(rf.clone()).or_default().push(reply_id);
        }
    }

    let map_publication = |row: &rusqlite::Row<'_>| {
        Ok(Publication {
            id: row.get(0)?,
            kind: row.get(1)?,
            title: row.get(2)?,
            page_id: row.get(3)?,
            revision: row.get(4)?,
        })
    };

    // Pending (reply_id, reply_for, publication) pairs that still need launch_id lower-bound check.
    let mut candidates: Vec<(i64, Option<String>, Publication)> = Vec::new();
    let mut launch_keys_needed: HashSet<String> = HashSet::new();

    if !by_session.is_empty() {
        let mut artifacts_stmt = db.prepare_cached(
            "SELECT a.id,
                    CASE WHEN a.kind = 'page' OR a.page_id IS NOT NULL THEN 'page' ELSE 'file' END,
                    CASE WHEN a.kind = 'page' OR a.page_id IS NOT NULL
                         THEN coalesce(wp.title, NULLIF(a.detail, ''), 'Published Page')
                         ELSE coalesce(NULLIF(a.detail, ''), 'Published file') END,
                    a.page_id,
                    CASE WHEN a.kind = 'page' OR a.page_id IS NOT NULL
                         THEN coalesce(wp.revision, a.page_revision)
                         ELSE a.page_revision END
             FROM journal a
             LEFT JOIN workspace_pages wp ON wp.id = a.page_id
             WHERE a.core_id = ?1 AND a.address = ?2 AND a.created_ms = ?3
               AND a.id < ?4
               AND a.kind IN ('artifact', 'page')
             ORDER BY a.id ASC",
        )?;
        let mut next_boundary_stmt = db.prepare_cached(
            "SELECT p.id
             FROM journal p
             WHERE p.core_id = ?1 AND p.address = ?2 AND p.created_ms = ?3 AND p.id > ?4
               AND ((p.kind = 'task' AND p.state != 'not_sent'
                     AND coalesce(p.detail, '') NOT IN ('fast_desk_direct', 'fast_desk_action'))
                    OR (p.kind = 'reply' AND p.answers_task IS NULL
                        AND coalesce(p.detail, '') NOT IN (
                            'fast_desk', 'quota_choice',
                            'whatsapp_draft', 'telegram_draft', 'line_draft', 'wechat_draft', 'messenger_draft', 'github_draft'
                        )
                        AND trim(p.text) != ''))
             ORDER BY p.id ASC
             LIMIT 1",
        )?;

        for ((core_id, addr, created), mut replies) in by_session {
            replies.sort_unstable_by_key(|(rid, _)| *rid);
            replies.dedup_by_key(|(rid, _)| *rid);
            let Some(&(max_reply_id, _)) = replies.last() else {
                continue;
            };
            let artifacts: Vec<Publication> = artifacts_stmt
                .query_map(params![&core_id, &addr, created, max_reply_id], map_publication)?
                .collect::<rusqlite::Result<_>>()?;
            if artifacts.is_empty() {
                continue;
            }
            let mut cached_next_boundary: Option<i64> = None;
            for artifact in artifacts {
                let nb = match cached_next_boundary {
                    Some(nb) if artifact.id < nb => nb,
                    _ => {
                        let nb = next_boundary_stmt
                            .query_row(params![&core_id, &addr, created, artifact.id], |row| {
                                row.get::<_, i64>(0)
                            })
                            .optional()?
                            .unwrap_or(i64::MAX);
                        cached_next_boundary = Some(nb);
                        nb
                    }
                };
                // Artifact `a` belongs to reply `r` iff `a < r <= nb` (no turn boundary in `(a, r)`),
                // subject to the optional `launch_id` lower bound checked below.
                let start = replies.partition_point(|(rid, _)| *rid <= artifact.id);
                for (rid, rf) in &replies[start..] {
                    if *rid > nb {
                        break;
                    }
                    if let Some(ref key) = *rf {
                        launch_keys_needed.insert(key.clone());
                    }
                    candidates.push((*rid, rf.clone(), artifact.clone()));
                }
            }
        }
    }

    if !candidates.is_empty() {
        let mut launch_ids: HashMap<String, i64> = HashMap::new();
        if !launch_keys_needed.is_empty() {
            let keys: Vec<String> = launch_keys_needed.into_iter().collect();
            let sql = format!(
                "SELECT launch_key, id FROM journal
                 WHERE launch_key IN ({}) AND kind = 'task' AND state != 'not_sent'
                   AND coalesce(detail, '') NOT IN ('fast_desk_direct', 'fast_desk_action')",
                sql_placeholders(keys.len())
            );
            let mut stmt = db.prepare(&sql)?;
            for row in stmt.query_map(rusqlite::params_from_iter(keys.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })? {
                let (key, id) = row?;
                launch_ids.insert(key, id);
            }
        }
        for (rid, rf, pub_item) in candidates {
            if let Some(key) = rf.as_deref()
                && let Some(&launch_id) = launch_ids.get(key)
                && launch_id < rid
                && pub_item.id <= launch_id
            {
                continue;
            }
            out.entry(rid).or_default().push(pub_item);
        }
        for pubs in out.values_mut() {
            pubs.sort_unstable_by_key(|p| p.id);
        }
    }

    // Rare fallback for replies missing session tuple `(core_id, address, created_ms)`.
    if !by_reply_for.is_empty() {
        let mut has_artifact_stmt = db.prepare_cached(
            "SELECT 1 FROM journal
             WHERE reply_for = ?1 AND id < ?2 AND kind IN ('artifact', 'page')
             LIMIT 1",
        )?;
        for (rf, mut reply_ids) in by_reply_for {
            reply_ids.sort_unstable();
            reply_ids.dedup();
            let Some(&max_reply_id) = reply_ids.last() else {
                continue;
            };
            if !has_artifact_stmt.exists(params![&rf, max_reply_id])? {
                continue;
            }
            for rid in reply_ids {
                let pubs = publications_for_reply(db, rid)?;
                if !pubs.is_empty() {
                    out.insert(rid, pubs);
                }
            }
        }
    }

    Ok(out)
}

/// History lines, oldest first: with `after` the first `limit` after it, otherwise the last `limit` (before
/// `before`, when that is given).
pub(crate) fn entries(db: &Connection, lines: &Lines<'_>) -> rusqlite::Result<Vec<Entry>> {
    use std::collections::{HashMap, HashSet};

    let newest_first = lines.after.is_none() || lines.before.is_some();
    // Avoid scanning the entire workspace history to fill a quiet bot's page.
    let scope = if lines.bot.is_some() { "bot=?3" } else { "?3 IS NULL" };
    let kind_filter = if lines.include_person {
        match lines.kind {
            Some("person") => "code='person_message'",
            Some("notice") => "kind='notice' AND coalesce(code,'')!='person_message'",
            Some(_) => "kind=?4",
            None => "1=1",
        }
    } else {
        match lines.kind {
            Some("person") => "0=1",
            Some(_) => "kind=?4 AND coalesce(code,'')!='person_message'",
            None => "coalesce(code,'')!='person_message'",
        }
    };
    let raw_rows: Vec<(Entry, Option<i64>)> = db
        .prepare_cached(&format!(
            "SELECT id,bot,kind,text,at_ms,unread,notify,code,journal,checkin,promise,message,final_status_work,final_status_by FROM bot_history
             WHERE id>?1 AND id<?2 AND {scope} AND {kind_filter}
               AND (journal IS NULL OR journal NOT IN (SELECT id FROM quiet_turns))
             ORDER BY id {} LIMIT ?5",
            if newest_first { "DESC" } else { "ASC" }
        ))?
        .query_map(
            params![
                lines.after.unwrap_or(0),
                lines.before.unwrap_or(i64::MAX),
                lines.bot,
                lines.kind,
                lines.limit.clamp(1, 500) as i64
            ],
            |row| {
                Ok((
                    Entry {
                        id: row.get(0)?,
                        bot: row.get(1)?,
                        kind: row.get(2)?,
                        text: row.get(3)?,
                        at_ms: row.get(4)?,
                        unread: row.get(5)?,
                        notify: row.get(6)?,
                        code: row.get(7)?,
                        journal: row.get(8)?,
                        page: None,
                        publications: None,
                        final_status_work: row.get(12)?,
                        final_status_by: row.get(13)?,
                        checkin: row.get(9)?,
                        promise: row.get(10)?,
                        direction: None,
                        message: None,
                        reply_to_id: None,
                        reply_to_excerpt: None,
                        client_message_id: None,
                        files: None,
                    },
                    row.get::<_, Option<i64>>(11)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    if raw_rows.is_empty() {
        return Ok(Vec::new());
    }

    // Collect distinct IDs across the page to eliminate per-row N+1 queries.
    let mut person_journal_ids: Vec<i64> = Vec::new();
    let mut about_ids: Vec<i64> = Vec::new();
    let mut non_person_journal_ids: Vec<i64> = Vec::new();
    let mut routine_result_ids: Vec<i64> = Vec::new();
    for (entry, about) in &raw_rows {
        if entry.code.as_deref() == Some(PERSON_MESSAGE_CODE) {
            if let Some(jid) = entry.journal {
                person_journal_ids.push(jid);
            }
            continue;
        }
        if entry.code.as_deref() == Some("routine_result")
            && let Some(result) = entry.journal
        {
            routine_result_ids.push(result);
        }
        if let Some(id) = *about {
            about_ids.push(id);
        }
        if let Some(jid) = entry.journal {
            non_person_journal_ids.push(jid);
        }
    }
    person_journal_ids.sort_unstable();
    person_journal_ids.dedup();
    about_ids.sort_unstable();
    about_ids.dedup();
    non_person_journal_ids.sort_unstable();
    non_person_journal_ids.dedup();
    routine_result_ids.sort_unstable();
    routine_result_ids.dedup();

    // 1. Bulk-load person message client IDs and attached filenames.
    let mut person_client_ids: HashMap<i64, String> = HashMap::new();
    let mut person_files: HashMap<i64, Vec<String>> = HashMap::new();
    if !person_journal_ids.is_empty() {
        let ph = sql_placeholders(person_journal_ids.len());
        let sql = format!(
            "SELECT j.id, coalesce(
                NULLIF(j.client_message_id, ''),
                (SELECT NULLIF(p.client_id, '') FROM person_pending p WHERE p.task = j.id LIMIT 1),
                (SELECT NULLIF(ts.client_id, '') FROM task_status ts WHERE ts.task = j.id LIMIT 1),
                (SELECT NULLIF(l.client_id, '') FROM legacy_message_keys l WHERE l.task = j.id LIMIT 1)
             )
             FROM journal j WHERE j.id IN ({ph})"
        );
        let mut stmt = db.prepare(&sql)?;
        for row in stmt.query_map(rusqlite::params_from_iter(person_journal_ids.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        })? {
            let (jid, cid) = row?;
            if let Some(cid) = cid {
                person_client_ids.insert(jid, cid);
            }
        }

        let files_sql = format!(
            "SELECT task_id, name FROM direct_task_files WHERE task_id IN ({ph}) ORDER BY task_id ASC, id ASC"
        );
        let mut files_stmt = db.prepare(&files_sql)?;
        for row in files_stmt.query_map(
            rusqlite::params_from_iter(person_journal_ids.iter()),
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )? {
            let (task_id, name) = row?;
            person_files.entry(task_id).or_default().push(name);
        }
    }

    // 2. Bulk-load routine result pages if any.
    let mut routine_pages: HashMap<i64, crate::routines::ResultPage> = HashMap::new();
    for result_id in routine_result_ids {
        if let Some(page) = crate::routines::result_page(db, result_id)? {
            routine_pages.insert(result_id, page);
        }
    }

    // 3. Bulk-load `bot_messages`, `wakes_receiver` state (`bot_outbox` + `tell` fallback), and bot names.
    let mut messages_map: HashMap<i64, Message> = HashMap::new();
    let mut outbox_wakes: HashMap<i64, bool> = HashMap::new();
    let mut tell_notified: HashSet<(i64, String)> = HashSet::new();
    let mut bot_names: HashMap<String, String> = HashMap::new();
    if !about_ids.is_empty() {
        let ph = sql_placeholders(about_ids.len());
        let msg_sql = format!("SELECT {MESSAGE} FROM bot_messages WHERE id IN ({ph})");
        let mut msg_stmt = db.prepare(&msg_sql)?;
        for row in msg_stmt.query_map(rusqlite::params_from_iter(about_ids.iter()), read_message)? {
            let msg = row?;
            messages_map.insert(msg.id, msg);
        }
        if !messages_map.is_empty() {
            let mut wake_check_ids: Vec<i64> = Vec::new();
            let mut party_ids: Vec<String> = Vec::new();
            for msg in messages_map.values() {
                if msg.kind != "accept" {
                    wake_check_ids.push(msg.id);
                }
                party_ids.push(msg.sender.clone());
                party_ids.push(msg.receiver.clone());
            }
            wake_check_ids.sort_unstable();
            wake_check_ids.dedup();
            party_ids.sort_unstable();
            party_ids.dedup();

            if !wake_check_ids.is_empty() {
                let wph = sql_placeholders(wake_check_ids.len());
                let outbox_sql = format!(
                    "SELECT o.message, o.state, EXISTS(SELECT 1 FROM bot_outbox_rides r WHERE r.outbox = o.id)
                     FROM bot_outbox o
                     WHERE o.message IN ({wph}) AND o.cause IN ('message', 'outcome') AND o.state != 'dropped'
                     ORDER BY o.message ASC, o.id ASC"
                );
                if let Ok(mut stmt) = db.prepare(&outbox_sql)
                    && let Ok(rows) = stmt.query_map(
                        rusqlite::params_from_iter(wake_check_ids.iter()),
                        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, bool>(2)?)),
                    )
                {
                    for row in rows.flatten() {
                        let (msg_id, state, rode) = row;
                        outbox_wakes
                            .entry(msg_id)
                            .or_insert_with(|| state != "deferred" && !rode);
                    }
                }
                let tell_fallback_ids: Vec<i64> = wake_check_ids
                    .iter()
                    .copied()
                    .filter(|id| {
                        !outbox_wakes.contains_key(id)
                            && messages_map.get(id).is_some_and(|m| m.kind == "tell")
                    })
                    .collect();
                if !tell_fallback_ids.is_empty() {
                    let tph = sql_placeholders(tell_fallback_ids.len());
                    let tell_sql = format!(
                        "SELECT DISTINCT message, bot FROM bot_history
                         WHERE message IN ({tph}) AND kind = 'message' AND notify = 1"
                    );
                    if let Ok(mut stmt) = db.prepare(&tell_sql)
                        && let Ok(rows) = stmt.query_map(
                            rusqlite::params_from_iter(tell_fallback_ids.iter()),
                            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                        )
                    {
                        for row in rows.flatten() {
                            tell_notified.insert(row);
                        }
                    }
                }
            }

            if !party_ids.is_empty() {
                let pph = sql_placeholders(party_ids.len());
                let names_sql = format!("SELECT id, name FROM bots WHERE id IN ({pph})");
                if let Ok(mut stmt) = db.prepare(&names_sql)
                    && let Ok(rows) = stmt.query_map(
                        rusqlite::params_from_iter(party_ids.iter()),
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                {
                    for row in rows.flatten() {
                        bot_names.insert(row.0, row.1);
                    }
                }
            }
        }
    }

    // 4. Bulk-load journal metadata, reply_to links, and same-turn publications.
    let mut journal_meta: HashMap<i64, JournalReplyMeta> = HashMap::new();
    let mut reply_links: HashMap<i64, (i64, String)> = HashMap::new();
    if !non_person_journal_ids.is_empty() {
        let ph = sql_placeholders(non_person_journal_ids.len());
        let j_sql = format!(
            "SELECT j.id, j.kind, j.reply_for, j.core_id, j.address, j.created_ms, j.reply_to_id, t.text
             FROM journal j
             LEFT JOIN journal t ON t.id = j.reply_to_id
             WHERE j.id IN ({ph})"
        );
        let mut j_stmt = db.prepare(&j_sql)?;
        for row in j_stmt.query_map(
            rusqlite::params_from_iter(non_person_journal_ids.iter()),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    JournalReplyMeta {
                        kind: row.get(1)?,
                        reply_for: row.get(2)?,
                        core_id: row.get(3)?,
                        address: row.get(4)?,
                        created_ms: row.get(5)?,
                    },
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )? {
            let (jid, meta, reply_to_id, task_text) = row?;
            journal_meta.insert(jid, meta);
            if let (Some(rid), Some(text)) = (reply_to_id, task_text) {
                reply_links.insert(jid, (rid, text));
            }
        }

        let fallback_link_ids: Vec<i64> = non_person_journal_ids
            .iter()
            .copied()
            .filter(|jid| !reply_links.contains_key(jid))
            .collect();
        if !fallback_link_ids.is_empty() {
            let lph = sql_placeholders(fallback_link_ids.len());
            let links_sql = format!(
                "SELECT l.reply_id, l.task_id, t.text
                 FROM journal_reply_links l
                 JOIN journal t ON t.id = l.task_id
                 WHERE l.reply_id IN ({lph})
                 ORDER BY l.reply_id ASC, l.task_id ASC"
            );
            let mut links_stmt = db.prepare(&links_sql)?;
            for row in links_stmt.query_map(
                rusqlite::params_from_iter(fallback_link_ids.iter()),
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?)),
            )? {
                let (reply_id, task_id, task_text) = row?;
                reply_links.entry(reply_id).or_insert((task_id, task_text));
            }
        }
    }

    let said_replies: Vec<(i64, &JournalReplyMeta)> = raw_rows
        .iter()
        .filter(|(entry, _)| {
            entry.code.as_deref() != Some(PERSON_MESSAGE_CODE) && entry.kind == "said"
        })
        .filter_map(|(entry, _)| {
            let jid = entry.journal?;
            let meta = journal_meta.get(&jid)?;
            Some((jid, meta))
        })
        .collect();
    let publications_map = publications_for_replies(db, &said_replies)?;

    // Assemble final entries in order with exact parity to the per-row implementation.
    let mut rows: Vec<Entry> = Vec::with_capacity(raw_rows.len());
    for (mut entry, about) in raw_rows {
        if entry.code.as_deref() == Some(PERSON_MESSAGE_CODE) {
            entry.kind = "person".to_owned();
            if let Some(journal_id) = entry.journal {
                entry.client_message_id = person_client_ids.get(&journal_id).cloned();
                if let Some(names) = person_files.get(&journal_id)
                    && !names.is_empty()
                {
                    entry.files = Some(names.clone());
                }
            }
            rows.push(entry);
            continue;
        }
        if entry.code.as_deref() == Some("routine_result")
            && let Some(result) = entry.journal
        {
            entry.page = routine_pages.remove(&result);
        }
        if let Some(msg) = about.and_then(|id| messages_map.get(&id)) {
            if entry.kind == "message" {
                entry.direction = Some(if msg.sender == entry.bot { "out" } else { "in" });
            }
            let wakes = if msg.kind == "accept" {
                false
            } else if let Some(&w) = outbox_wakes.get(&msg.id) {
                w
            } else {
                match msg.kind.as_str() {
                    "ask" | "handoff" | "reply" | "decline" => true,
                    "tell" => tell_notified.contains(&(msg.id, msg.receiver.clone())),
                    _ => false,
                }
            };
            entry.message = Some(MessageView {
                from: Party {
                    name: bot_names
                        .get(&msg.sender)
                        .cloned()
                        .unwrap_or_else(|| "a bot that was removed".to_owned()),
                    id: msg.sender.clone(),
                },
                to: Party {
                    name: bot_names
                        .get(&msg.receiver)
                        .cloned()
                        .unwrap_or_else(|| "a bot that was removed".to_owned()),
                    id: msg.receiver.clone(),
                },
                id: msg.id,
                work: msg.work,
                kind: msg.kind.clone(),
                text: msg.text.clone(),
                about: msg.about,
                state: msg.state.clone(),
                via: msg.via.clone(),
                sent_ms: msg.sent_ms,
                delivered_ms: msg.delivered_ms,
                deadline_ms: msg.deadline_ms,
                ended_ms: msg.ended_ms,
                wakes,
            });
        }
        if let Some(journal_id) = entry.journal {
            if let Some((reply_to_id, task_text)) = reply_links.get(&journal_id) {
                entry.reply_to_id = Some(*reply_to_id);
                entry.reply_to_excerpt = Some(crate::history::preview_excerpt(task_text, 180));
            }
            if entry.kind == "said"
                && let Some(pubs) = publications_map.get(&journal_id)
                && !pubs.is_empty()
            {
                entry.publications = Some(pubs.clone());
            }
        }
        rows.push(entry);
    }
    if newest_first {
        rows.reverse();
    }
    Ok(rows)
}

// Few messages are open at any time, so those are found by their state and not by going through a bot's messages.
pub(crate) fn exchanges_sql(open: bool) -> String {
    let which = if open {
        "(+sender=?1 OR +receiver=?1) AND state IN ('open','accepted')"
    } else {
        "(sender=?1 OR receiver=?1)"
    };
    format!(
        "SELECT {MESSAGE} FROM bot_messages WHERE {which} AND kind IN ('ask','tell','handoff')
         ORDER BY id DESC LIMIT 100"
    )
}

/// The asks, tells and hand-offs a bot sent or was sent, newest first; with `open`, only those not yet ended.
pub(crate) fn exchanges(
    db: &Connection,
    bot: &str,
    open: bool,
) -> rusqlite::Result<Vec<MessageView>> {
    let found: Vec<Message> = db
        .prepare_cached(&exchanges_sql(open))?
        .query_map([bot], read_message)?
        .collect::<Result<_, _>>()?;
    Ok(found.into_iter().map(|message| view(db, message)).collect())
}

/// `bot list` for an agent: who it can write to and what is open.
pub(crate) fn list_text(ctx: &Ctx<'_>, bot: &Bot) -> rusqlite::Result<String> {
    let cmd = ctx.cmd;
    let others: Vec<Bot> = super::all(ctx.db)?
        .into_iter()
        .filter(|other| other.id != bot.id)
        .collect();
    let mut text = if !bot.may_message && !bot.main {
        "The person turned off messages to other bots for you. Ask the person instead.".to_owned()
    } else if others.is_empty() {
        "There is no other bot on this server.".to_owned()
    } else {
        let mut text = "Bots on this server:".to_owned();
        for other in &others {
            text.push_str(&format!(
                "\n  \"{}\"{}{}",
                notes::line(&other.name),
                if other.main { " (the main bot)" } else { "" },
                if other.sleeping {
                    " (sleeping)"
                } else if other.takes_messages {
                    ""
                } else {
                    " (takes no messages from bots)"
                }
            ));
        }
        if bot.may_message {
            text.push_str(&format!("\nWrite to one: {cmd} bot ask|tell|handoff NAME \"TEXT\""));
        } else {
            text.push_str("\nThe person turned off messages to other bots for you.");
        }
        text
    };
    let minutes = |until: Option<i64>| {
        until.map_or_else(String::new, |until| {
            format!(
                ", {} left",
                notes::span(u64::try_from((until - ctx.now).max(0) / 1_000).unwrap_or(0))
            )
        })
    };
    for about in exchanges(ctx.db, &bot.id, true)?.into_iter().rev() {
        let kind = word(&about.kind).to_owned();
        let line = if about.to.id == bot.id {
            match (about.kind.as_str(), about.state.as_str()) {
                ("ask", _) => format!(
                    "Waiting for you: ask #{} from {}{}. Answer: {cmd} bot reply {} \"TEXT\"",
                    about.id,
                    about.from.name,
                    minutes(about.deadline_ms),
                    about.id
                ),
                (_, "accepted") => format!(
                    "Yours: the work of hand-off #{} from {}. Report its result: {cmd} bot reply {} \"RESULT\"",
                    about.id, about.from.name, about.id
                ),
                _ => format!(
                    "Waiting for you: hand-off #{} from {}{}. {cmd} bot accept {} or {cmd} bot decline {} \"WHY\"",
                    about.id,
                    about.from.name,
                    minutes(about.deadline_ms),
                    about.id,
                    about.id
                ),
            }
        } else {
            format!(
                "You wait for {}: {kind} #{} ({}{})",
                about.to.name,
                about.id,
                about.state,
                minutes(about.deadline_ms)
            )
        };
        text.push('\n');
        text.push_str(&line);
        text.push_str(&format!(" — \"{}\"", plans::one_line(&about.text, 100)));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{Settings, testing};
    use crate::history::History;

    const T0: i64 = 1_000_000;

    #[test]
    fn settlement_queries_only_typing_and_uncertain_attempts() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let db = history.db().unwrap();
        let mut plan = db.prepare(&format!("EXPLAIN QUERY PLAN {SETTLED_ATTEMPTS}")).unwrap();
        let steps = plan.query_map([], |row| row.get::<_, String>(3)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        // Depending on SQLite's estimates the outer lookup is either by rowid
        // or two indexed OR branches (typing and the partial uncertain index).
        let by_id = steps.iter().any(|s| s.contains("SEARCH o USING INTEGER PRIMARY KEY"));
        let by_state = steps.iter().any(|s| s.contains("SEARCH o USING INDEX bot_outbox_by_state"))
            && steps.iter().any(|s| s.contains("SEARCH o USING INDEX bot_outbox_uncertain"));
        assert!(by_id || by_state, "{steps:?}");
        assert!(steps.iter().any(|s| s.contains("bot_outbox_uncertain")), "{steps:?}");
        assert!(
            steps.iter().any(|s| s.contains("COVERING INDEX journal_task_states")),
            "SETTLED_ATTEMPTS must check journal task state via covering index journal_task_states: {steps:?}"
        );
        assert!(!steps.iter().any(|s| s.starts_with("SCAN o ") || s.starts_with("SCAN bot_outbox ")), "{steps:?}");

        let section_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {SETTLE_SECTIONS_SQL}"))
            .unwrap()
            .query_map(["section:*"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            section_steps.iter().any(|s| s.contains("COVERING INDEX journal_task_states")),
            "settle_matching_sections must check journal task state via covering index journal_task_states: {section_steps:?}"
        );
    }

    #[test]
    fn post_busy_grace_and_state_cleanup_use_indexed_plans() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let db = history.db().unwrap();

        let launch_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {GRANT_POST_BUSY_GRACE_LAUNCH_SQL}"))
            .unwrap()
            .query_map(params!["bot-id", "launch-key"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            launch_steps
                .first()
                .is_some_and(|s| s.contains("bot_messages_open_by_receiver")),
            "grant_post_busy_grace_for_bot must drive from bot_messages_open_by_receiver: {launch_steps:?}"
        );

        let all_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {GRANT_POST_BUSY_GRACE_ALL_SQL}"))
            .unwrap()
            .query_map(["bot-id"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            all_steps
                .first()
                .is_some_and(|s| s.contains("bot_messages_open_by_receiver")),
            "grant_post_busy_grace_for_bot (no launch) must drive from bot_messages_open_by_receiver: {all_steps:?}"
        );

        let riding_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {CLEANUP_RIDING_STATE_SQL}"))
            .unwrap()
            .query_map([1_000_i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            riding_steps.iter().any(|s| s.contains("SEARCH bot_state USING PRIMARY KEY")),
            "riding cleanup must range-scan bot_state PK via GLOB: {riding_steps:?}"
        );

        let held_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {CLEANUP_HELD_OUTCOME_STATE_SQL}"))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            held_steps.iter().any(|s| s.contains("SEARCH bot_state USING PRIMARY KEY")),
            "held_outcome cleanup must range-scan bot_state PK via GLOB: {held_steps:?}"
        );
    }

    fn count(history: &History, sql: &str) -> i64 {
        history
            .db()
            .unwrap()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    /// Everything waiting to be typed, as (bot id, cause, text), and marks it typed at `now`.
    /// Types everything waiting, including what would ride with a bot's next task.
    fn deliver(history: &History, now: i64, set: &Settings) -> Vec<(String, String, String)> {
        let pending: Vec<(i64, String, String, String)> = history
            .db()
            .unwrap()
            .prepare("SELECT id,bot,cause,text FROM bot_outbox WHERE state IN ('pending','deferred') ORDER BY id")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        testing::at(history, now, set, |ctx| {
            for (id, ..) in &pending {
                typed(ctx, *id)?;
            }
            Ok(())
        });
        pending
            .into_iter()
            .map(|(_, bot, cause, text)| (bot, cause, text))
            .collect()
    }

    fn lines(history: &History, bot: &str) -> Vec<(String, Option<String>, String)> {
        entries(
            &history.db().unwrap(),
            &Lines {
                bot: Some(&testing::id_of(bot)),
                after: Some(0),
                limit: 500,
                ..Lines::default()
            },
        )
        .unwrap()
        .into_iter()
        .map(|entry| (entry.kind, entry.code, entry.text))
        .collect()
    }

    fn state(history: &History, id: i64) -> String {
        message(&history.db().unwrap(), id).unwrap().unwrap().state
    }

    fn sent(
        history: &History,
        now: i64,
        set: &Settings,
        from: &str,
        kind: Kind,
        to: &str,
        text: &str,
    ) -> Result<i64, String> {
        let sender = testing::bot(history, from);
        testing::at(history, now, set, |ctx| {
            send(ctx, &sender, None, kind, to, text, "command")
        })
        .map(|sent| sent.id)
        .map_err(SendRefusal::text)
    }

    fn closed(
        history: &History,
        now: i64,
        set: &Settings,
        by: &str,
        id: i64,
        closing: Closing<'_>,
    ) -> Result<String, String> {
        let bot = testing::bot(history, by);
        testing::at(history, now, set, |ctx| {
            close(ctx, &bot, id, closing, "command")
        })
    }

    #[test]
    fn circuit_breaker_replays_three_bot_bounce_without_altering_delivery() {
        for with_artifact in [false, true] {
            let (_scratch, history) = testing::journal(&["RunStage", "Operator", "Comms"]);
            let set = Settings::default();
            let origin = sent(&history, T0, &set, "RunStage", Kind::Ask, "Operator", "Check status").unwrap();
            let operator = testing::bot(&history, "Operator");
            let operator_key = testing::session(&history, "Operator", "operator-terminal");
            let task = type_into(&history, "Operator", &operator_key, "operator-terminal", T0 + 1, &set);
            let echo = testing::at(&history, T0 + 2, &set, |ctx| {
                send(ctx, &operator, Some(task), Kind::Ask, "RunStage", "Can you check?", "command")
            }).unwrap().id;
            if with_artifact {
                assert!(crate::history::publish_artifact(history.file(), &operator_key, "report.txt", b"evidence")
                    .unwrap().is_some());
                assert_eq!(count(&history, "SELECT artifact_count FROM bot_work_breaker"), 1);
            }
            assert_eq!(count(&history, "SELECT count(*) FROM bot_circuit_breaker_shadow_log"), 0);
            let bot_settings = || history.db().unwrap().query_row(
                "SELECT json_group_object(id,json_array(template,model,
                    (SELECT value FROM bot_state WHERE key='quota_fallback:'||bots.id))) FROM bots",
                [], |r| r.get::<_, String>(0),
            ).unwrap();
            let before = bot_settings();
            let handoff = sent(&history, T0 + 3, &set, "RunStage", Kind::Handoff, "Comms", "Follow up").unwrap();
            assert_eq!(bot_settings(), before);
            let db = history.db().unwrap();
            let work = message(&db, origin).unwrap().unwrap().work;
            for id in [echo, handoff] {
                assert_eq!(message(&db, id).unwrap().unwrap().work, work);
            }
            let state: (i64, String, i64) = db.query_row(
                "SELECT hop_count,distinct_bots_json,artifact_count FROM bot_work_breaker WHERE work_id=?1",
                [work], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).unwrap();
            assert_eq!(state, (3, r#"["comms-id","operator-id","runstage-id"]"#.into(), i64::from(with_artifact)));
            let alert: Option<(String, i64)> = db.query_row(
                "SELECT reason,hop_count FROM bot_circuit_breaker_shadow_log WHERE work_id=?1",
                [work], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional().unwrap();
            assert_eq!(alert, (!with_artifact).then(|| ("distinct_bots_limit".into(), 3)));
            drop(db);
            assert!(deliver(&history, T0 + 4, &set).iter().any(|(bot, cause, _)| bot == "comms-id" && cause == "message"));
            assert!(closed(&history, T0 + 5, &set, "Comms", handoff, Closing::Reply("Done.")).is_ok());
            assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE cause='outcome'"), 1);
        }
    }

    #[test]
    fn circuit_breaker_audits_a_rejection_once_and_preserves_reply() {
        let (_scratch, history) = testing::journal(&["RunStage", "Operator"]);
        let set = Settings::default();
        let id = sent(&history, T0, &set, "RunStage", Kind::Ask, "Operator", "Check status").unwrap();
        let text = "This action was rejected due to unacceptable risk.";
        assert!(closed(&history, T0 + 1, &set, "Operator", id, Closing::Reply(text)).is_ok());
        assert!(closed(&history, T0 + 2, &set, "Operator", id, Closing::Reply(text)).is_err());
        assert_eq!(count(&history, "SELECT count(*) FROM bot_circuit_breaker_shadow_log WHERE reason='codex_auto_review_reject'"), 1);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_work_breaker WHERE breaker_state='closed'"), 1);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox"), 2);
        assert_eq!(state(&history, id), "answered");
    }

    #[test]
    fn circuit_breaker_storage_failure_does_not_change_live_delivery() {
        let (_scratch, history) = testing::journal(&["RunStage", "Operator"]);
        let set = Settings::default();
        history.db().unwrap().execute("DROP TABLE bot_work_breaker", []).unwrap();
        let id = sent(&history, T0, &set, "RunStage", Kind::Handoff, "Operator", "Check status").unwrap();
        assert_eq!(deliver(&history, T0 + 1, &set).len(), 1);
        assert!(closed(&history, T0 + 2, &set, "Operator", id, Closing::Reply("Done.")).is_ok());
        assert_eq!(state(&history, id), "answered");
    }

    #[test]
    fn guidance_outcome_classification() {
        use WorkOutcome::*;
        assert_eq!(WorkOutcome::classify("HTTP 401: authentication_required", false, false), Some(BlockedAccess));
        assert_eq!(WorkOutcome::classify("waiting for approval", false, false), Some(BlockedPolicy));
        assert_eq!(WorkOutcome::classify("escalated to the person", false, false), Some(EscalatedHuman));
        assert_eq!(WorkOutcome::classify("Verified: ffprobe reports H.264 and 10 seconds", false, false), Some(CompletedVerified));
        assert_eq!(WorkOutcome::classify("Verified: API returned 200", false, true), Some(RescuedCompleted));
        assert_eq!(WorkOutcome::classify("I ran the task.", false, false), None);
        assert_eq!(WorkOutcome::classify("Verified: returned HTTP 401", false, false), Some(BlockedAccess));
    }

    #[test]
    fn verification_receipt_takes_precedence_over_bare_http_status() {
        use WorkOutcome::*;
        assert_eq!(
            WorkOutcome::classify("Verified: unauthorized request returned 403 as expected", false, false),
            Some(CompletedVerified),
        );
        assert_eq!(
            WorkOutcome::classify("Verified: returned HTTP 401 (expected)", false, false),
            Some(CompletedVerified),
        );
        for blocked in ["Request returned 401", "Request returned 403", "Verified: verification failed with 403"] {
            assert_eq!(WorkOutcome::classify(blocked, false, false), Some(BlockedAccess));
        }
    }

    #[test]
    fn failed_verification_receipts_do_not_complete_work() {
        for receipt in [
            "Verified: 3 tests failed",
            "Verified: 5 passed, 1 error",
            "Verified: unable to check",
            "Verified: tests not verified",
            "Verified: 0 passed",
            "Verified: 0 tests passed",
            "Verified: failed tests",
            "Verified: ran the tests",
        ] {
            assert_eq!(WorkOutcome::classify(receipt, false, false), None, "{receipt}");
        }
        assert_eq!(
            WorkOutcome::classify("Verified: 3 passed, 0 failed", false, false),
            Some(WorkOutcome::CompletedVerified),
        );
    }

    #[test]
    fn guidance_records_exchange_outcomes_with_work_receipt() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let handoff = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Check API access.").unwrap();
        deliver(&history, T0 + 1, &set);
        closed(&history, T0 + 2, &set, "Infra", handoff, Closing::Reply("HTTP 401: no access")).unwrap();
        let db = history.db().unwrap();
        let saved: (String, String, i64) = db.query_row(
            "SELECT m.work_outcome,w.work_outcome,w.work_outcome_at_ms FROM bot_messages m
             JOIN bot_work w ON w.id=m.work WHERE m.about=?1 AND m.kind='reply'",
            [handoff], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(saved, ("blocked_access".into(), "blocked_access".into(), T0 + 2));
    }

    #[test]
    fn rescued_work_records_verified_terminal_outcomes() {
        let receipt = "Verified: API returned 200";
        let set = Settings { pair_messages: 1, ..Settings::default() };
        for completion in ["handoff", "final status", "chat reply"] {
            let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
            let db = crate::history::connection(history.file()).unwrap();
            let key = testing::session(&history, "Infra", "t1");
            super::super::noted(&history, "infra-id", &key).unwrap();
            let handoff = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Check API access.").unwrap();
            let work = message(&db, handoff).unwrap().unwrap().work;
            if completion == "chat reply" {
                let task = type_into(&history, "Infra", &key, "t1", T0 + 1, &set);
                db.execute(
                    "UPDATE bot_work SET anchor=?2,started_by=?3,owner=?3 WHERE id=?1",
                    params![work, task, "infra-id"],
                ).unwrap();
            }
            assert_eq!(db.execute(
                "UPDATE bot_work_breaker SET breaker_state='open_rescued' WHERE work_id=?1", [work],
            ).unwrap(), 1);
            match completion {
                "handoff" => {
                    deliver(&history, T0 + 1, &set);
                    closed(&history, T0 + 2, &set, "Infra", handoff, Closing::Reply(receipt)).unwrap();
                }
                "final status" => {
                    testing::at(&history, T0 + 2, &set, |ctx| final_status(ctx, "core", &key, handoff, receipt)).unwrap();
                }
                _ => { replied(&history, "Infra", &key, receipt, T0 + 2, &set); }
            }
            let saved: (String, i64) = db.query_row(
                "SELECT work_outcome,work_outcome_at_ms FROM bot_work WHERE id=?1",
                [work], |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap();
            assert_eq!(saved, ("rescued_completed".into(), T0 + 2), "{completion}");
        }
    }

    #[test]
    fn fyi_event_ids_deduplicate_quiet_tells() {
        use crate::bots::cli::TellOptions;
        let (_dir, history) = testing::journal(&["A", "B", "C"]);
        let sender = testing::bot(&history, "A");
        let set = Settings::default();
        let db = crate::history::connection(history.file()).unwrap();
        let send = |to: &str, body: &str, opts: &TellOptions| {
            testing::at(&history, T0, &set, |ctx|
                send_with_options(ctx, &sender, None, Kind::Tell, to, body, "command", opts))
                .map(|s| s.id).map_err(SendRefusal::text)
        };
        let fyi = TellOptions { informational: true, event_id: Some("build:1".into()), ..Default::default() };
        let id = send("B", "status", &fyi).unwrap();
        assert_eq!(send("B", " status ", &fyi), Ok(id));
        assert!(send("B", "different", &fyi).unwrap_err().contains("conflict"));
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages WHERE state='sent'"), 1);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_fyi_events"), 1);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='deferred'"), 1);
        let rows = entries(&db, &Lines {limit: 5, ..Default::default()}).unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.code.as_deref(), Some("tell"));
            assert!(!row.notify && row.kind == "message");
            assert_eq!(row.direction, Some(if row.bot == sender.id { "out" } else { "in" }));
            let message = row.message.unwrap();
            assert_eq!((message.id, message.from.name.as_str(), message.to.name.as_str()), (id, "A", "B"));
        }
        db.execute("UPDATE bots SET sleeping=1 WHERE id='b-id'", []).unwrap();
        assert_eq!(send("B", "status", &fyi), Ok(id));
        db.execute("UPDATE bots SET sleeping=0 WHERE id='b-id'", []).unwrap();
        let no_key = TellOptions { informational: true, ..Default::default() };
        let unkeyed = send("B", "status", &no_key).unwrap();
        assert_ne!(unkeyed, id);
        assert_eq!(send("B", "status", &no_key), Ok(unkeyed));
        assert_eq!(send("B", "status", &fyi), Ok(id));
        assert_ne!(send("B", "status update 2", &no_key).unwrap(), send("B", "status update 3", &no_key).unwrap());
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='deferred'"), 4);
        // The same event ID is a different event for another recipient.
        let other = send("C", "status", &fyi).unwrap();
        assert_ne!(other, id);
        assert_eq!(send("C", "status", &fyi), Ok(other));
        let alert = TellOptions { alert: true, ..Default::default() };
        send("B", "decision", &alert).unwrap();
        send("B", "plain", &Default::default()).unwrap();
        assert_eq!(count(&history, "SELECT count(*) FROM bot_history WHERE notify=1 AND bot='b-id'"), 1);
        // Only the alert, the ask and the hand-off wake B.
        for kind in [Kind::Ask, Kind::Handoff] {
            sent(&history, T0+1, &set, "A", kind, "B", "action").unwrap();
        }
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE bot='b-id' AND state='pending'"), 3);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='deferred'"), 6);
    }

    #[test]
    fn tell_everyone_reaches_every_awake_bot_once() {
        let (_dir, history) = testing::journal(&["A", "B", "C", "D", "E"]);
        let db = crate::history::connection(history.file()).unwrap();
        db.execute("UPDATE bots SET sleeping=1 WHERE id='d-id'", []).unwrap();
        db.execute("UPDATE bots SET takes_messages=0 WHERE id='e-id'", []).unwrap();
        let set = Settings::default();
        let said = sent(&history, T0, &set, "A", Kind::Tell, "*", "standup moved").unwrap();
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages WHERE kind='tell'"), 2);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages WHERE kind='tell' AND receiver IN ('b-id','c-id')"), 2);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='deferred' AND bot IN ('b-id','c-id')"), 2);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='pending'"), 0);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox"), 2);
        let first: i64 = db.query_row("SELECT min(id) FROM bot_messages", [], |r| r.get(0)).unwrap();
        assert_eq!(said, first);
    }

    #[test]
    fn tell_everyone_counts_once_against_the_limit() {
        let (_dir, history) = testing::journal(&["A", "B", "C", "D"]);
        let set = Settings { messages_per_window: 2, pair_messages: 8, ..Settings::default() };
        sent(&history, T0, &set, "A", Kind::Tell, "*", "all hands").unwrap();
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages"), 3);
        sent(&history, T0 + 1, &set, "A", Kind::Tell, "B", "one more").unwrap();
        assert!(sent(&history, T0 + 2, &set, "A", Kind::Tell, "*", "again").unwrap_err().contains("limit"));
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages"), 4);
    }

    #[test]
    fn ask_everyone_is_refused() {
        let (_dir, history) = testing::journal(&["A", "B", "C"]);
        let set = Settings::default();
        for kind in [Kind::Ask, Kind::Handoff] {
            assert_eq!(sent(&history, T0, &set, "A", kind, "*", "x").unwrap_err(), "Only a tell can go to every bot.");
        }
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages"), 0);
    }

    #[test]
    fn tell_everyone_names_the_bots_it_skipped() {
        let (_dir, history) = testing::journal(&["A", "B", "C"]);
        let set = Settings { pair_messages: 1, messages_per_window: 8, ..Settings::default() };
        sent(&history, T0, &set, "A", Kind::Tell, "B", "private").unwrap();
        let sender = testing::bot(&history, "A");
        let said = testing::at(&history, T0 + 1, &set, |ctx|
            send(ctx, &sender, None, Kind::Tell, "*", "all hands", "command"))
            .map(|s| s.text).map_err(SendRefusal::text).unwrap();
        assert!(said.contains("to 1 bots") && said.contains("Not sent to \"B\"."), "{said}");
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages WHERE receiver='c-id'"), 1);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages WHERE receiver='b-id'"), 1);
    }

    #[test]
    fn tell_everyone_with_an_event_id_replays_without_a_second_rate_unit() {
        use crate::bots::cli::TellOptions;
        let (_dir, history) = testing::journal(&["A", "B", "C"]);
        let sender = testing::bot(&history, "A");
        let set = Settings { messages_per_window: 1, pair_messages: 8, ..Settings::default() };
        let fyi = TellOptions { informational: true, event_id: Some("build:1".into()), ..Default::default() };
        let all = |at: i64| testing::at(&history, at, &set, |ctx|
            send_with_options(ctx, &sender, None, Kind::Tell, "*", "ready", "command", &fyi));
        let first = all(T0).map(|s| s.text).unwrap();
        assert!(first.contains("to 2 bots"));
        assert_eq!(all(T0 + 1).map(|s| s.text).unwrap(), first);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages"), 2);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_fyi_events"), 2);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='deferred'"), 2);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages WHERE about IS NOT NULL"), 0);
        assert_eq!(count(&history, "SELECT count(DISTINCT group_id) FROM bot_message_groups"), 1);
    }

    #[test]
    fn quiet_tells_respect_delivery_controls() {
        let (_dir, history) = testing::journal(&["A", "B"]);
        let sender = testing::bot(&history, "A");
        let set = Settings { messages_per_window: 1, ..Settings::default() };
        let db = crate::history::connection(history.file()).unwrap();
        let fyi = super::super::cli::TellOptions { informational: true, ..Default::default() };
        let send = |body: &str| testing::at(&history, T0, &set, |ctx|
            send_with_options(ctx, &sender, None, Kind::Tell, "B", body, "command", &fyi)).map_err(SendRefusal::text);
        db.execute("UPDATE bots SET sleeping=1 WHERE id='b-id'", []).unwrap();
        assert!(send("news").unwrap_err().contains("sleeping"));
        db.execute("UPDATE bots SET sleeping=0,takes_messages=0 WHERE id='b-id'", []).unwrap();
        assert!(send("news").unwrap_err().contains("does not take"));
        db.execute("UPDATE bots SET takes_messages=1 WHERE id='b-id'", []).unwrap();
        assert!(send("news").is_ok());
        assert!(send("news 2").unwrap_err().contains("limit"));
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages"), 1);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='deferred'"), 1);
    }

    #[test]
    fn historical_uncertain_receipt() {
        let (_dir, history) = testing::journal(&["A", "B"]);
        let db = crate::history::connection(history.file()).unwrap();
        db.execute_batch("INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
            VALUES('fixture','b','task','start_not_observed','delivery',1);
            INSERT INTO bot_outbox(bot,cause,text,state,outcome,delivery_receipt,created_ms,give_up_ms,task)
            VALUES('b-id','message','ambiguous','typing','replied','uncertain',1,2,last_insert_rowid()),
                  ('b-id','message','confirmed','typed','replied','acknowledged',1,2,NULL),
                  ('b-id','checkin','historical','typing','replied','uncertain',1,2,NULL)").unwrap();
        db.execute_batch(include_str!("../migrate-bot-fyi-events.sql")).unwrap();
        testing::at(&history, T0, &Settings::default(), give_up);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='failed' AND outcome IS NULL
            AND delivery_receipt='uncertain' AND typed_ms IS NULL"), 1);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='typed' AND outcome='replied'"), 1);
    }

    #[test]
    fn refused_sections_recheck_the_carrier_before_reclaim() {
        let (_dir, history) = testing::journal(&["A", "B"]);
        testing::at(&history, T0, &Settings::default(), |ctx| {
            let wake = |deferred| post(ctx, Post {
                bot: "b-id", cause: "outcome", text: "wake", deferred, ..Default::default()
            });
            let carrier = wake(false)?;
            let merged = wake(false)?;
            let rider = wake(true)?;
            ctx.db.execute("INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                VALUES('fixture','b','task','not_sent','delivery',1)", [])?;
            let task = ctx.db.last_insert_rowid();
            ctx.db.execute("UPDATE bot_outbox SET task=?2,state='typing' WHERE id=?1", params![carrier,task])?;
            reserve_section(ctx, merged, carrier, task, Some("wake"))?;
            reserve_section(ctx, rider, carrier, task, None)?;
            assert!(reconcile_delivery(ctx, carrier)?);
            settle_sections(ctx)?;
            for (id, state) in [(merged, "pending"), (rider, "deferred")] {
                assert!(!reconcile_pending(ctx, id)?);
                assert_eq!(ctx.db.query_row("SELECT state FROM bot_outbox WHERE id=?", [id],
                    |r| r.get::<_,String>(0))?, state);
            }
            ctx.db.execute("INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                VALUES('fixture','b','reply','received','ok',2)", [])?;
            ctx.db.execute("INSERT INTO task_reply_receipts VALUES(?1,last_insert_rowid())", [task])?;
            for id in [merged, rider, carrier] { assert!(reconcile_pending(ctx, id)?); }
            settle_sections(ctx)?;
            assert_eq!(ctx.db.query_row("SELECT count(*) FROM bot_outbox_rides r JOIN bot_outbox o
                ON o.id=r.outbox WHERE o.state='typed' AND r.carrier=?1 AND r.task=?2",
                params![carrier,task], |r| r.get::<_,i64>(0))?, 2);
            Ok(())
        });
    }

    #[test]
    fn ambiguous_sections_wait_for_the_carrier_receipt_across_recovery() {
        let (_dir, history) = testing::journal(&["A", "B"]);
        let set = Settings::default();
        let db = crate::history::connection(history.file()).unwrap();
        let (task, section) = testing::at(&history, T0, &set, |ctx| {
            let post_wake = || post(ctx, Post { bot: "b-id", cause: "outcome", text: "wake", ..Default::default() });
            let carrier = post_wake()?;
            let other = post_wake()?;
            ctx.db.execute("INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                VALUES('fixture','b','task','unconfirmed','delivery',1)", [])?;
            let task = ctx.db.last_insert_rowid();
            ctx.db.execute("UPDATE bot_outbox SET task=?2,state='typing',delivery_receipt='uncertain'
                WHERE id=?1", params![carrier,task])?;
            reserve_section(ctx, other, carrier, task, Some("wake"))?;
            Ok((task,other))
        });
        crate::bots::desk::recover_outbox(&history);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='typing'"), 2);
        db.execute("UPDATE journal SET state='sent' WHERE id=?1", [task]).unwrap();
        for at in [T0+1,T0+2] { testing::at(&history, at, &set, give_up); }
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='typed'"), 2);
        assert_eq!(count(&history, "SELECT outbox FROM bot_outbox_rides"), section);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_state WHERE key GLOB 'section:*'"), 0);
    }

    #[test]
    fn late_dispatch_has_a_separate_confirmation_clock_and_no_replay() {
        let (_dir, history) = testing::journal(&["A", "B"]);
        let set = Settings::default();
        let ask = sent(&history, T0, &set, "A", Kind::Handoff, "B", "status").unwrap();
        let cutoff = T0 + seconds(set.deliver_seconds);
        let id = count(&history, "SELECT id FROM bot_outbox");
        let db = crate::history::connection(history.file()).unwrap();
        let task: i64 = db.query_row("INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
            VALUES('fixture','b','task','unconfirmed','delivery',?1) RETURNING id",
            [cutoff-1], |r| r.get(0)).unwrap();
        testing::at(&history, cutoff-1, &set, |ctx| {
            ctx.db.execute("UPDATE bot_outbox SET task=?1,state='typing',delivery_receipt='uncertain'", [task])?;
            begin_confirmation(ctx, id)?;
            reconcile_delivery(ctx, id)
        });
        testing::at(&history, cutoff, &set, |ctx| { give_up(ctx)?; expire(ctx) });
        assert_eq!(state(&history, ask), "open");
        assert_eq!(count(&history, "SELECT give_up_ms FROM bot_outbox"), cutoff-1+CONFIRM_MS);
        db.execute("INSERT INTO journal(core_id,agent,kind,state,text,at_ms,reply_to_id)
            VALUES('fixture','b','reply','received','ok',?1,?2)", params![cutoff+1,task]).unwrap();
        db.execute("INSERT INTO journal_reply_links VALUES(last_insert_rowid(),?1)", [task]).unwrap();
        for at in [cutoff+2, cutoff+3] { testing::at(&history, at, &set, give_up); }
        assert_eq!(count(&history, "SELECT typed_ms FROM bot_outbox WHERE delivery_receipt='acknowledged'"), cutoff+2);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox_undelivered"), 0);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox"), 1);
    }

    #[test]
    fn late_receipt_cancels_retry_before_claim_or_expiry() {
        for expire in [false, true] {
            let (_dir, history) = testing::journal(&["A", "B"]);
            let set = Settings::default();
            let ask = sent(&history, T0, &set, "A", Kind::Ask, "B", "status").unwrap();
            let id = count(&history, "SELECT id FROM bot_outbox");
            let cutoff = T0 + seconds(set.deliver_seconds);
            testing::at(&history, T0+10, &set, |ctx| {
                ctx.db.execute("INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                    VALUES('fixture','b','task','not_sent','delivery',1)", [])?;
                let task = ctx.db.last_insert_rowid();
                ctx.db.execute("UPDATE bot_outbox SET task=?1,state='typing',delivery_receipt='uncertain'", [task])?;
                begin_confirmation(ctx, id)?;
                assert!(reconcile_delivery(ctx, id)?);
                ctx.db.execute("INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                    VALUES('fixture','b','reply','received','ok',2)", [])?;
                ctx.db.execute("INSERT INTO task_reply_receipts VALUES(?1,last_insert_rowid())", [task])?;
                Ok(())
            });
            assert_eq!(count(&history, "SELECT give_up_ms FROM bot_outbox"), cutoff);
            if expire {
                testing::at(&history, cutoff, &set, give_up);
            } else {
                assert!(testing::at(&history, T0+6000, &set, |ctx| reconcile_pending(ctx,id)));
            }
            assert_eq!(state(&history, ask), "open");
            assert_eq!(count(&history, "SELECT id FROM bot_outbox WHERE state='typed'"), id);
            assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox_undelivered"), 0);
        }
    }

    #[test]
    fn a_waiting_bot_message_stays_out_of_the_chat_and_gets_one_more_window() {
        let (_dir, history) = testing::journal(&["A", "B"]);
        let set = Settings::default();
        sent(&history, T0, &set, "A", Kind::Ask, "B", "status").unwrap();
        let id = count(&history, "SELECT id FROM bot_outbox");
        for at in [T0+90001, T0+180000] {
            testing::at(&history, at, &set, |ctx| {
                retry_unavailable(ctx,id)?;
                give_up(ctx)
            });
        }
        assert_eq!(count(&history, "SELECT count(*) FROM bot_history WHERE code='delivery_wait' OR text LIKE '%has been queued for%'"), 0);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_state WHERE key LIKE 'delivery_warned:%'"), 1);
        assert_eq!(count(&history, "SELECT give_up_ms FROM bot_outbox"), T0+2*seconds(set.deliver_seconds));
    }

    #[test]
    fn sent_after_cutoff() {
        let (_dir, history) = testing::journal(&["A", "B"]);
        let set = Settings::default();
        let ask = sent(&history, T0, &set, "A", Kind::Ask, "B", "status").unwrap();
        let db = crate::history::connection(history.file()).unwrap();
        let task: i64 = db.query_row("INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
            VALUES('fixture','b','task','pending','delivery',?1) RETURNING id", [T0], |r| r.get(0)).unwrap();
        db.execute("UPDATE bot_outbox SET task=?1,state='typing',delivery_receipt='uncertain',give_up_ms=?2
            WHERE message=?3", params![task,T0+1,ask]).unwrap();
        testing::at(&history, T0+1, &set, |ctx| { give_up(ctx)?; expire(ctx) });
        assert_eq!(state(&history, ask), "expired");
        db.execute("UPDATE journal SET state='sent' WHERE id=?1", [task]).unwrap();
        for at in [T0+2,T0+3] { testing::at(&history, at, &set, give_up); }
        assert_eq!(count(&history, "SELECT typed_ms FROM bot_outbox WHERE cause='message'
            AND state='typed' AND delivery_receipt='acknowledged' AND detail IS NULL"), T0+2);
        assert_eq!(state(&history, ask), "expired");
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE cause='outcome'"), 1);
    }

    #[test]
    fn uncertain_turn_and_cutoff() {
        for mixed in [false, true] {
            let (_dir, history) = testing::journal(&["A", "B"]);
            let set = Settings::default();
            let key = testing::session(&history, "B", "t1");
            replied(&history, "B", &key, "Initial reply", T0, &set);
            let kind = if mixed { Kind::Tell } else { Kind::Ask };
            let id = sent(&history, T0, &set, "A", kind, "B", "status").unwrap();
            let db = crate::history::connection(history.file()).unwrap();
            let insert = |state: &str| db.query_row(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                 SELECT core_id,address,created_ms,agent,'task',?2,'request',?3 FROM journal WHERE launch_key=?1 RETURNING id",
                params![key, state, T0], |r| r.get::<_, i64>(0)).unwrap();
            let task = insert("start_not_observed");
            db.execute("UPDATE bot_outbox SET task=?2,state='typing',give_up_ms=?3 WHERE message=?1",
                params![id, task, T0+10]).unwrap();
            let outbox = count(&history, "SELECT id FROM bot_outbox");
            testing::at(&history, T0+1, &set, |ctx| reconcile_delivery(ctx, outbox));
            if mixed { insert("sent"); }
            replied(&history, "B", &key, "Finished", T0+2, &set);
            assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE outcome IS NULL AND state='typing'"), 1);
            if mixed {
                testing::at(&history, T0+10, &set, give_up);
                assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='failed' AND delivery_receipt='uncertain'
                    AND typed_ms IS NULL AND outcome IS NULL"), 1);
            } else {
                closed(&history, T0+3, &set, "B", id, Closing::Reply("Result")).unwrap();
                assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE state='typed' AND delivery_receipt='acknowledged'
                    AND typed_ms IS NOT NULL AND detail IS NULL AND outcome='replied'"), 1);
            }
            assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE cause='message'"), 1);
        }
    }

    #[test]
    fn a_response_at_the_deadline_expires_once_even_before_the_clock_ticks() {
        let set = Settings::default();
        for (kind, seconds_to_close, closing) in [
            (Kind::Ask, set.ask_seconds, Closing::Reply("answer")),
            (Kind::Ask, set.ask_seconds, Closing::Decline("reason")),
            (Kind::Handoff, set.handoff_accept_seconds, Closing::Accept),
            (Kind::Handoff, set.handoff_accept_seconds, Closing::Decline("reason")),
            (Kind::Handoff, set.handoff_accept_seconds, Closing::Reply("result")),
        ] {
            let (_dir, history) = testing::journal(&["Jarvis", "Infra"]);
            let id = sent(&history, T0, &set, "Jarvis", kind, "Infra", "fixture").unwrap();
            let delivered = T0 + 1_000;
            deliver(&history, delivered, &set);
            let deadline = delivered + seconds(seconds_to_close);
            assert!(closed(&history, deadline, &set, "Infra", id, closing).is_err());
            assert!(closed(&history, deadline + 1, &set, "Infra", id, Closing::Reply("retry")).is_err());
            assert_eq!(testing::at(&history, deadline + 1, &set, expire), 0);
            assert_eq!(state(&history, id), "expired");
            assert_eq!(count(&history, "SELECT count(*) FROM bot_messages WHERE about IS NOT NULL"), 0);
            assert_eq!(count(&history, "SELECT count(*) FROM bot_work WHERE owner='jarvis-id'"), 1);
            assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE cause='outcome'"), 1);
            assert_eq!(
                count(&history, "SELECT typed_ms FROM bot_outbox WHERE delivery_receipt='acknowledged'"),
                delivered
            );
        }
    }

    #[test]
    fn a_late_response_to_a_pending_delivery_settles_the_outbox_once() {
        let (_dir, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let id = sent(&history, T0, &set, "Jarvis", Kind::Ask, "Infra", "fixture").unwrap();
        let deadline = T0 + seconds(set.deliver_seconds);
        for now in [deadline, deadline + 1] {
            assert!(closed(&history, now, &set, "Infra", id, Closing::Reply("late")).is_err());
        }
        assert_eq!(testing::at(&history, deadline + 1, &set, give_up), 0);
        assert_eq!(state(&history, id), "expired");
        assert_eq!(
            count(&history, "SELECT count(*) FROM bot_outbox WHERE state='failed'
                             AND delivery_receipt='expired' AND typed_ms IS NULL"),
            1
        );
        assert_eq!(count(&history, "SELECT count(*) FROM bot_history WHERE kind='notice'"), 2);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE cause='outcome'"), 1);
    }

    #[test]
    fn a_restart_preserves_the_cutoff_for_older_unconfirmed_deliveries() {
        let (_dir, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let handoff = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "first").unwrap();
        let ask = sent(&history, T0, &set, "Jarvis", Kind::Ask, "Infra", "second").unwrap();
        let deadline = T0 + seconds(set.deliver_seconds);
        history.db().unwrap().execute(
            "UPDATE bot_outbox SET state='typed', typed_ms=?1, delivery_receipt='uncertain'",
            [T0 + 1],
        ).unwrap();
        crate::bots::desk::recover_outbox(&history);
        closed(&history, deadline - 1, &set, "Infra", handoff, Closing::Accept).unwrap();
        assert!(closed(&history, deadline, &set, "Infra", handoff, Closing::Accept).is_err());
        assert!(closed(&history, deadline, &set, "Infra", ask, Closing::Reply("late")).is_err());
        closed(&history, deadline + 1, &set, "Infra", handoff, Closing::Reply("done")).unwrap();
        assert_eq!(state(&history, handoff), "answered");
        assert_eq!(state(&history, ask), "expired");
        for (id, receipt) in [(handoff, "acknowledged"), (ask, "uncertain")] {
            let saved: String = history.db().unwrap().query_row(
                "SELECT delivery_receipt FROM bot_outbox WHERE cause='message' AND message=?",
                [id], |row| row.get(0),
            ).unwrap();
            assert_eq!(saved, receipt);
        }
    }

    #[test]
    fn uncertain_outcome_closes_at_its_cutoff_without_resending() {
        let (_dir, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let ask = sent(&history, T0, &set, "Jarvis", Kind::Ask, "Infra", "fixture").unwrap();
        closed(&history, T0 + 1, &set, "Infra", ask, Closing::Reply("answer")).unwrap();
        let deadline = T0 + 100;
        let id: i64 = history.db().unwrap().query_row("UPDATE bot_outbox SET state='typing',give_up_ms=?1
            WHERE cause='outcome' RETURNING id", [deadline], |r| r.get(0)).unwrap();
        testing::at(&history, deadline - 1, &set, |ctx| reconcile_delivery(ctx, id));
        testing::at(&history, deadline - 1, &set, give_up);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE cause='outcome' AND state='typing'"), 1);
        testing::at(&history, deadline, &set, give_up);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE cause='outcome' AND state='failed' AND delivery_receipt='uncertain'"), 1);
    }

    #[test]
    fn delayed_ack_settles_an_uncertain_attempt_once() {
        let (_dir, history) = testing::journal(&["Jarvis","Infra"]);
        let set = Settings::default();
        let ask = sent(&history,T0,&set,"Jarvis",Kind::Ask,"Infra","fixture").unwrap();
        let outbox: i64 = history.db().unwrap().query_row("SELECT id FROM bot_outbox WHERE message=?",[ask],|r|r.get(0)).unwrap();
        history.db().unwrap().execute("UPDATE bot_outbox SET state='typing' WHERE id=?",[outbox]).unwrap();
        testing::at(&history,T0+1,&set,|ctx| reconcile_delivery(ctx,outbox));
        assert!(deliver(&history,T0+2,&set).is_empty());
        closed(&history,T0+3,&set,"Infra",ask,Closing::Reply("fixture ack")).unwrap();
        assert!(closed(&history,T0+4,&set,"Infra",ask,Closing::Reply("late duplicate")).is_err());
        assert_eq!(history.db().unwrap().query_row("SELECT delivery_receipt FROM bot_outbox WHERE id=?",[outbox],|r|r.get::<_,String>(0)).unwrap(),"acknowledged");
    }

    #[test]
    fn unconfirmed_task_with_reply_receipt_reconciles_to_acknowledged() {
        let (_dir, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let ask = sent(&history, T0, &set, "Jarvis", Kind::Ask, "Infra", "fixture").unwrap();
        let db = crate::history::connection(history.file()).unwrap();
        let outbox: i64 = db
            .query_row("SELECT id FROM bot_outbox WHERE message=?", [ask], |r| r.get(0))
            .unwrap();
        let task: i64 = db
            .query_row(
                "INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                 VALUES('fixture','infra','task','unconfirmed','fixture',?1) RETURNING id",
                [T0],
                |r| r.get(0),
            )
            .unwrap();
        let reply: i64 = db
            .query_row(
                "INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                 VALUES('fixture','infra','reply','received','done',?1) RETURNING id",
                [T0 + 5],
                |r| r.get(0),
            )
            .unwrap();
        db.execute(
            "UPDATE bot_outbox SET state='typing',task=?2,delivery_receipt='uncertain' WHERE id=?1",
            params![outbox, task],
        )
        .unwrap();
        db.execute(
            "INSERT INTO task_reply_receipts(task,reply) VALUES(?1,?2)",
            params![task, reply],
        )
        .unwrap();
        testing::at(&history, T0 + 10, &set, give_up);
        let (o_state, receipt, j_state): (String, String, String) = db
            .query_row(
                "SELECT o.state, o.delivery_receipt, j.state
                 FROM bot_outbox o JOIN journal j ON j.id=o.task WHERE o.id=?1",
                [outbox],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((o_state.as_str(), receipt.as_str(), j_state.as_str()), ("typed", "acknowledged", "sent"));
    }

    #[test]
    fn a_proven_unsent_attempt_keeps_its_identity_when_the_recipient_returns() {
        let (_root, history) = testing::journal(&["Jarvis", "Infra"]);
        let settings = Settings::default();
        let ask = sent(&history, T0, &settings, "Jarvis", Kind::Ask, "Infra", "fixture").unwrap();
        let outbox: i64 = history.db().unwrap().query_row(
            "SELECT id FROM bot_outbox WHERE message=?", [ask], |row| row.get(0)).unwrap();
        let task = history.db().unwrap().query_row(
            "INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
             VALUES('fixture','fixture','task','not_sent','fixture',?) RETURNING id",
            [T0], |row| row.get::<_,i64>(0)).unwrap();
        history.db().unwrap().execute("UPDATE bot_outbox SET state='typing',task=? WHERE id=?",
            params![task,outbox]).unwrap();
        assert!(testing::at(&history, T0 + 1, &settings, |ctx| reconcile_delivery(ctx, outbox)));
        assert_eq!(count(&history, "SELECT retry_after_ms FROM bot_outbox
            WHERE state='pending' AND task IS NULL AND delivery_receipt='unsent'"), T0 + 5_001);
        let retry_at = T0 + 6_000;
        testing::at(&history, retry_at, &settings, |ctx| {
            let retry: i64 = ctx.db.query_row(
                "INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                 VALUES('fixture','fixture','task','sent','retry',?) RETURNING id",
                [retry_at], |row| row.get(0),
            )?;
            ctx.db.execute("UPDATE bot_outbox SET state='typing', task=?2 WHERE id=?1",
                params![outbox, retry])?;
            reconcile_delivery(ctx, outbox)
        });
        assert!(!testing::at(&history, retry_at + 1, &settings, |ctx| reconcile_delivery(ctx, outbox)));
        let asked = message(&history.db().unwrap(), ask).unwrap().unwrap();
        assert_eq!(asked.delivered_ms, Some(retry_at));
        assert_eq!(asked.deadline_ms, Some(retry_at + seconds(settings.ask_seconds)));
        assert_eq!(count(&history, "SELECT id FROM bot_outbox WHERE state='typed' AND delivery_receipt='acknowledged'"), outbox);
        assert!(deliver(&history, retry_at + 1, &settings).is_empty());
    }

    #[test]
    fn offline_recipient_expires_without_delivery() {
        let (_dir, history) = testing::journal(&["Jarvis","Infra"]);
        let set = Settings::default();
        let ask = sent(&history,T0,&set,"Jarvis",Kind::Ask,"Infra","fixture").unwrap();
        let deadline = T0+seconds(set.deliver_seconds);
        testing::at(&history,deadline,&set,give_up);
        assert_eq!(state(&history,ask),"expired");
        assert_eq!(history.db().unwrap().query_row("SELECT delivery_receipt FROM bot_outbox WHERE cause='message' AND message=?",[ask],|r|r.get::<_,String>(0)).unwrap(),"expired");
    }

    #[test]
    fn an_ask_is_shown_in_both_histories_typed_for_the_other_bot_and_its_answer_comes_back() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let ask = sent(
            &history,
            T0,
            &set,
            "Jarvis",
            Kind::Ask,
            "infra",
            "Which port?",
        )
        .unwrap();
        assert_eq!(state(&history, ask), "open");
        // Asynchronous: the sender got its answer at once, and the ask waits to be typed for Infra's agent.
        let typed = deliver(&history, T0 + 5_000, &set);
        assert_eq!(typed.len(), 1);
        assert_eq!(
            (typed[0].0.as_str(), typed[0].1.as_str()),
            ("infra-id", "message")
        );
        assert!(typed[0].2.starts_with(
            "[Message from the bot Jarvis, passed on by SwarmHub] ask #1\nWhich port?"
        ));
        // The time to answer counts from when it was typed.
        let asked = message(&history.db().unwrap(), ask).unwrap().unwrap();
        assert_eq!(asked.deadline_ms, Some(T0 + 5_000 + 600_000));
        for bot in ["Jarvis", "Infra"] {
            assert_eq!(
                lines(&history, bot),
                [("message".into(), Some("ask".into()), "Which port?".into())]
            );
        }

        let said = closed(
            &history,
            T0 + 9_000,
            &set,
            "Infra",
            ask,
            Closing::Reply("5432"),
        )
        .unwrap();
        assert!(said.contains("Jarvis gets it as its next message"));
        assert_eq!(state(&history, ask), "answered");
        let typed = deliver(&history, T0 + 9_500, &set);
        assert_eq!(
            (typed[0].0.as_str(), typed[0].1.as_str()),
            ("jarvis-id", "outcome")
        );
        assert!(typed[0].2.starts_with(
            "[Answer from the bot Infra, passed on by SwarmHub] to your ask #1\n5432"
        ));
        for bot in ["Jarvis", "Infra"] {
            let shown = lines(&history, bot);
            assert_eq!(shown.len(), 2, "{bot}");
            assert_eq!(
                shown[1],
                ("message".into(), Some("reply".into()), "5432".into())
            );
        }
        // Who sent what is part of every line.
        let db = history.db().unwrap();
        let seen = entries(
            &db,
            &Lines {
                bot: Some("jarvis-id"),
                after: Some(0),
                limit: 10,
                ..Lines::default()
            },
        )
        .unwrap();
        assert_eq!(seen[0].direction, Some("out"));
        assert_eq!(seen[1].direction, Some("in"));
        let reply = serde_json::to_value(&seen[1]).unwrap();
        assert_eq!(reply["message"]["from"]["name"], "Infra");
        assert_eq!(reply["message"]["to"]["name"], "Jarvis");
        assert_eq!(reply["message"]["about"], ask);
        drop(db);
        // Answered is an ending: it cannot be answered or declined again, and it does not lapse.
        assert!(
            closed(
                &history,
                T0 + 10_000,
                &set,
                "Infra",
                ask,
                Closing::Reply("again")
            )
            .unwrap_err()
            .contains("already answered")
        );
        assert_eq!(testing::at(&history, T0 + 9_000_000, &set, expire), 0);
        // Only the bot that was asked can answer, and an ask is not accepted.
        assert!(
            closed(&history, T0, &set, "Jarvis", ask, Closing::Reply("me"))
                .unwrap_err()
                .contains("No ask or hand-off #1 was sent to you")
        );
        let other = sent(
            &history,
            T0 + 20_000,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "And the host?",
        )
        .unwrap();
        assert!(
            closed(&history, T0 + 21_000, &set, "Infra", other, Closing::Accept)
                .unwrap_err()
                .contains("needs an answer")
        );
    }

    #[test]
    fn a_tell_expects_no_answer_and_cannot_be_answered() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let tell = sent(
            &history,
            T0,
            &set,
            "Jarvis",
            Kind::Tell,
            "Infra",
            "Standup moved to 10:30.",
        )
        .unwrap();
        assert_eq!(state(&history, tell), "sent");
        let typed = deliver(&history, T0 + 1_000, &set);
        assert!(typed[0].2.contains("tell #1") && typed[0].2.contains("expects no answer"));
        assert!(
            message(&history.db().unwrap(), tell)
                .unwrap()
                .unwrap()
                .deadline_ms
                .is_none()
        );
        assert!(
            closed(
                &history,
                T0 + 2_000,
                &set,
                "Infra",
                tell,
                Closing::Reply("ok")
            )
            .is_err()
        );
        assert_eq!(testing::at(&history, T0 + 9_000_000, &set, expire), 0);
        assert_eq!(state(&history, tell), "sent");
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox"), 1);
    }

    #[test]
    fn an_ask_ends_declined_or_unanswered_and_the_sender_is_told_which() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let first = sent(
            &history,
            T0,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "Deploy it?",
        )
        .unwrap();
        deliver(&history, T0, &set);
        assert!(
            closed(
                &history,
                T0 + 1_000,
                &set,
                "Infra",
                first,
                Closing::Decline(" ")
            )
            .unwrap_err()
            .contains("Say why")
        );
        closed(
            &history,
            T0 + 1_000,
            &set,
            "Infra",
            first,
            Closing::Decline("Not my area."),
        )
        .unwrap();
        assert_eq!(state(&history, first), "declined");
        let typed = deliver(&history, T0 + 1_000, &set);
        assert!(
            typed[0].0 == "jarvis-id"
                && typed[0]
                    .2
                    .contains("Infra declined your ask #1. Its reason: Not my area.")
        );
        assert!(typed[0].2.contains("Bring it to the person"));

        // Not answered in time: ten minutes after it was typed, not after it was sent.
        let second = sent(
            &history,
            T0 + 2_000,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "Still there?",
        )
        .unwrap();
        assert_eq!(
            testing::at(&history, T0 + 9_000_000, &set, expire),
            0,
            "not typed yet: no clock runs"
        );
        deliver(&history, T0 + 60_000, &set);
        assert_eq!(
            testing::at(&history, T0 + 60_000 + 599_000, &set, expire),
            0
        );
        assert_eq!(
            testing::at(&history, T0 + 60_000 + 600_000, &set, expire),
            1
        );
        assert_eq!(state(&history, second), "expired");
        let typed = deliver(&history, T0 + 700_000, &set);
        assert_eq!(typed.len(), 1);
        assert!(
            typed[0].0 == "jarvis-id"
                && typed[0]
                    .2
                    .contains("did not answer your ask #3 within 10 minutes")
        );
        for bot in ["Jarvis", "Infra"] {
            let last = lines(&history, bot).pop().unwrap();
            assert_eq!(last.1.as_deref(), Some("expired"), "{bot}");
            assert!(
                last.2
                    .contains("did not answer Jarvis's ask #3 within 10 minutes")
            );
        }
        // Too late: the answer is refused with what happened, and the ask stays ended.
        let late = closed(
            &history,
            T0 + 760_000,
            &set,
            "Infra",
            second,
            Closing::Reply("Yes"),
        )
        .unwrap_err();
        assert!(
            late.contains("ended 1 minute ago because it was not answered in time")
                && late.contains("bot tell \"Jarvis\"")
        );
        assert_eq!(
            testing::at(&history, T0 + 9_000_000, &set, expire),
            0,
            "an ending happens once"
        );
        // The limit is a setting.
        let short = Settings {
            ask_seconds: 30,
            ..Settings::default()
        };
        let third = sent(
            &history,
            T0 + 800_000,
            &short,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "Quick?",
        )
        .unwrap();
        deliver(&history, T0 + 800_000, &short);
        assert_eq!(testing::at(&history, T0 + 830_000, &short, expire), 1);
        assert_eq!(state(&history, third), "expired");
    }

    #[test]
    fn handoff_wrapper_starts_with_accept() {
        let (_dir, history) = testing::journal(&["A", "B"]);
        let set = Settings::default();
        let id = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Audit").unwrap();
        let text = &deliver(&history, T0, &set)[0].2;
        assert_eq!(
            text.lines().next(),
            Some(format!("FIRST run: swarmhub-herdr bot accept {id}").as_str())
        );
        let warm = crate::warm::first_outbox_message(text, "Standing instructions", &["Launch hint"]).unwrap();
        assert_eq!(warm.lines().next(), text.lines().next());
        assert!(warm.contains("Standing instructions") && warm.contains("Audit"));
        assert!(text.contains("bot decline") && text.contains("bot reply"));
    }

    #[test]
    fn handoff_grace_requires_current_work_and_ends_at_hard_cap() {
        for (observed, until) in [(true, BUSY_WORKING_CAP_MS), (false, 300_000)] {
            let (_dir, history) = testing::journal(&["A", "B", "C"]);
            let set = Settings::default();
            let key = testing::session(&history, "B", "t1");
            let id = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Audit").unwrap();
            type_into(&history, "B", &key, "t1", T0, &set);
            // A queued follow-up task and an earlier turn's reply do not cancel the hand-off's busy lease,
            // while the 60-minute hard cap (or going idle/offline) still expires it normally.
            let _behind = sent(&history, T0 + 30_000, &set, "C", Kind::Ask, "B", "Follow-up").unwrap();
            type_into(&history, "B", &key, "t1", T0 + 30_000, &set);
            replied(&history, "B", &key, "Earlier turn done", T0 + 60_000, &set);
            for age in [299_999, 300_000, 600_000, 1_800_000, 3_599_999, 3_600_000] {
                testing::at(&history, T0 + age, &set, |ctx| {
                    super::super::desk::observe_handoff(ctx, "b-id", observed.then_some(key.as_str()))?;
                    expire(ctx)
                });
                assert_eq!(
                    state(&history, id),
                    if age < until { "open" } else { "expired" }
                );
            }
        }
    }

    #[test]
    fn ask_busy_grace_survives_ten_minutes_queued_tasks_and_earlier_replies_and_caps_at_sixty() {
        // Working bot keeps open ask alive past 10m even when newer tasks arrive behind it
        // and an earlier turn replies, up to the 60m hard cap.
        for (observed, until) in [(true, BUSY_WORKING_CAP_MS), (false, 600_000)] {
            let (_dir, history) = testing::journal(&["A", "B", "C"]);
            let set = Settings::default();
            let key = testing::session(&history, "B", "t1");
            let id = sent(&history, T0, &set, "A", Kind::Ask, "B", "Diagnose issue").unwrap();
            type_into(&history, "B", &key, "t1", T0, &set);
            // Another task arrives behind the ask on the same launch, and an earlier turn finishes.
            let _behind = sent(&history, T0 + 60_000, &set, "C", Kind::Ask, "B", "Follow-up task").unwrap();
            type_into(&history, "B", &key, "t1", T0 + 60_000, &set);
            replied(&history, "B", &key, "Finished earlier handoff", T0 + 120_000, &set);
            for age in [599_999, 600_000, 1_200_000, 3_599_999, 3_600_000] {
                testing::at(&history, T0 + age, &set, |ctx| {
                    super::super::desk::observe_handoff(ctx, "b-id", observed.then_some(key.as_str()))?;
                    expire(ctx)
                });
                assert_eq!(
                    state(&history, id),
                    if age < until { "open" } else { "expired" },
                    "observed={observed} age={age}"
                );
            }
        }

        // Going idle past the 10m deadline immediately expires the open ask.
        {
            let (_dir, history) = testing::journal(&["A", "B"]);
            let set = Settings::default();
            let key = testing::session(&history, "B", "t1");
            let id = sent(&history, T0, &set, "A", Kind::Ask, "B", "Diagnose issue").unwrap();
            type_into(&history, "B", &key, "t1", T0, &set);
            testing::at(&history, T0 + 600_000, &set, |ctx| {
                super::super::desk::observe_handoff(ctx, "b-id", Some(key.as_str()))?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "open");
            testing::at(&history, T0 + 600_001, &set, |ctx| {
                super::super::desk::observe_handoff(ctx, "b-id", None)?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "expired");
        }

        // Replying past 10m while still actively working succeeds.
        {
            let (_dir, history) = testing::journal(&["A", "B"]);
            let set = Settings::default();
            let key = testing::session(&history, "B", "t1");
            let id = sent(&history, T0, &set, "A", Kind::Ask, "B", "Diagnose issue").unwrap();
            type_into(&history, "B", &key, "t1", T0, &set);
            testing::at(&history, T0 + 700_000, &set, |ctx| {
                super::super::desk::observe_handoff(ctx, "b-id", Some(key.as_str()))?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "open");
            assert!(closed(&history, T0 + 700_001, &set, "B", id, Closing::Reply("Root cause found")).is_ok());
            assert_eq!(state(&history, id), "answered");
        }

        // A sleeping bot receives no busy grace.
        {
            let (_dir, history) = testing::journal(&["A", "B"]);
            let set = Settings::default();
            let key = testing::session(&history, "B", "t1");
            let id = sent(&history, T0, &set, "A", Kind::Ask, "B", "Diagnose issue").unwrap();
            type_into(&history, "B", &key, "t1", T0, &set);
            let bot = testing::bot(&history, "B");
            testing::set_sleeping(&history.db().unwrap(), &bot, true, T0 + 1000).unwrap();
            testing::at(&history, T0 + 600_000, &set, |ctx| {
                super::super::desk::observe_handoff(ctx, "b-id", Some(key.as_str()))?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "expired");
        }
    }

    #[test]
    fn handoff_reply_accepts_once_and_rejects_stale_owners() {
        for scenario in [
            "pending",
            "delivered",
            "busy",
            "declined",
            "stopped",
            "expired",
            "reassigned",
            "delegated",
        ] {
            let (_dir, history) = testing::journal(&["A", "B", "C"]);
            let set = Settings::default();
            let key = testing::session(&history, "B", "t1");
            let id = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Audit").unwrap();
            if scenario != "pending" {
                type_into(&history, "B", &key, "t1", T0, &set);
            }
            match scenario {
                "busy" => {
                    testing::at(&history, T0 + 300_000, &set, |ctx| {
                        super::super::desk::observe_handoff(ctx, "b-id", Some(&key))
                    });
                }
                "declined" => {
                    closed(
                        &history,
                        T0 + 1,
                        &set,
                        "B",
                        id,
                        Closing::Decline("Unavailable"),
                    )
                    .unwrap();
                }
                "stopped" => {
                    let bot = testing::bot(&history, "B");
                    testing::at(&history, T0 + 1, &set, |ctx| stop(ctx, &bot, Why::Person));
                }
                "expired" => {
                    testing::at(&history, T0 + 300_000, &set, expire);
                }
                "reassigned" | "delegated" => {
                    if scenario == "delegated" {
                        closed(&history, T0 + 1, &set, "B", id, Closing::Accept).unwrap();
                    }
                    history
                        .db()
                        .unwrap()
                        .execute("UPDATE bot_work SET owner='c-id'", [])
                        .unwrap();
                }
                _ => {}
            }
            let at = if scenario == "busy" {
                T0 + 300_001
            } else {
                T0 + 3000
            };
            let live = matches!(scenario, "pending" | "delivered" | "busy");
            assert_eq!(
                closed(&history, at, &set, "B", id, Closing::Reply("Done")).is_ok(),
                live,
                "{scenario}"
            );
            assert!(closed(&history, at + 1, &set, "B", id, Closing::Reply("Again")).is_err());
            assert_eq!(
                count(
                    &history,
                    "SELECT count(*) FROM bot_messages WHERE kind='reply'"
                ),
                i64::from(live)
            );
            if live {
                assert_eq!(state(&history, id), "answered");
                assert_eq!(
                    count(
                        &history,
                        "SELECT count(*) FROM bot_messages WHERE kind='accept'"
                    ),
                    1
                );
                assert_eq!(
                    count(&history, "SELECT count(*) FROM bot_work WHERE owner='b-id'"),
                    1
                );
                assert_eq!(
                    count(
                        &history,
                        "SELECT count(*) FROM bot_outbox WHERE cause='outcome'"
                    ),
                    1
                );
            }
        }
    }

    #[test]
    fn delegated_handoff_reply_restores_parent_owner_and_closes_cleanly() {
        for accept_child in [true, false] {
            let (_dir, history) = testing::journal(&["A", "B", "C"]);
            let set = Settings::default();
            let owner = |work: i64| -> String {
                history
                    .db()
                    .unwrap()
                    .query_row("SELECT owner FROM bot_work WHERE id=?1", [work], |row| {
                        row.get(0)
                    })
                    .unwrap()
            };
            let parent = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Audit").unwrap();
            let work_id = message(&history.db().unwrap(), parent).unwrap().unwrap().work;
            let b_key = testing::session(&history, "B", "t1");
            let b_task = type_into(&history, "B", &b_key, "t1", T0 + 1_000, &set);
            closed(&history, T0 + 2_000, &set, "B", parent, Closing::Accept).unwrap();
            assert_eq!(owner(work_id), "b-id");

            let b = testing::bot(&history, "B");
            let child = testing::at(&history, T0 + 3_000, &set, |ctx| {
                send(ctx, &b, Some(b_task), Kind::Handoff, "C", "Check logs", "command")
            })
            .unwrap()
            .id;
            assert_eq!(
                message(&history.db().unwrap(), child).unwrap().unwrap().work,
                work_id
            );
            let c_key = testing::session(&history, "C", "t2");
            type_into(&history, "C", &c_key, "t2", T0 + 4_000, &set);
            if accept_child {
                closed(&history, T0 + 5_000, &set, "C", child, Closing::Accept).unwrap();
                assert_eq!(owner(work_id), "c-id");
            }

            closed(
                &history,
                T0 + 6_000,
                &set,
                "C",
                child,
                Closing::Reply("Logs are clean."),
            )
            .unwrap();
            assert_eq!(state(&history, child), "answered");
            assert_eq!(state(&history, parent), "accepted");
            assert_eq!(
                owner(work_id),
                "b-id",
                "answering a delegated child hand-off restores ownership to its sender (accept_child={accept_child})"
            );

            closed(
                &history,
                T0 + 7_000,
                &set,
                "B",
                parent,
                Closing::Reply("Audit complete."),
            )
            .unwrap();
            assert_eq!(state(&history, parent), "answered");
            assert_eq!(owner(work_id), "b-id");
            for bot_id in ["a-id", "b-id", "c-id"] {
                assert!(
                    exchanges(&history.db().unwrap(), bot_id, true)
                        .unwrap()
                        .is_empty(),
                    "no zombie hand-offs remain open for {bot_id}"
                );
            }
            testing::at(&history, T0 + 8_000, &set, |ctx| give_back_all(ctx, &b));
            assert_eq!(count(&history, "SELECT count(*) FROM bot_handoff_resume"), 0);
        }
    }

    #[test]
    fn nested_handoff_chain_unwinds_and_allows_redelegation() {
        let (_dir, history) = testing::journal(&["A", "B", "C", "D"]);
        let set = Settings::default();
        let owner = |work: i64| -> String {
            history
                .db()
                .unwrap()
                .query_row("SELECT owner FROM bot_work WHERE id=?1", [work], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        let ab = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Ship release").unwrap();
        let work_id = message(&history.db().unwrap(), ab).unwrap().unwrap().work;
        let b_key = testing::session(&history, "B", "t1");
        let b_task = type_into(&history, "B", &b_key, "t1", T0 + 1_000, &set);
        closed(&history, T0 + 2_000, &set, "B", ab, Closing::Accept).unwrap();

        let b = testing::bot(&history, "B");
        let bc = testing::at(&history, T0 + 3_000, &set, |ctx| {
            send(ctx, &b, Some(b_task), Kind::Handoff, "C", "Run checks", "command")
        })
        .unwrap()
        .id;
        let c_key = testing::session(&history, "C", "t2");
        let c_task = type_into(&history, "C", &c_key, "t2", T0 + 4_000, &set);
        closed(&history, T0 + 5_000, &set, "C", bc, Closing::Accept).unwrap();
        assert_eq!(owner(work_id), "c-id");

        let c = testing::bot(&history, "C");
        let cd = testing::at(&history, T0 + 6_000, &set, |ctx| {
            send(ctx, &c, Some(c_task), Kind::Handoff, "D", "Verify build", "command")
        })
        .unwrap()
        .id;
        let d_key = testing::session(&history, "D", "t3");
        type_into(&history, "D", &d_key, "t3", T0 + 7_000, &set);
        closed(&history, T0 + 8_000, &set, "D", cd, Closing::Accept).unwrap();
        assert_eq!(owner(work_id), "d-id");

        // Unwind D -> C -> B.
        closed(&history, T0 + 9_000, &set, "D", cd, Closing::Reply("Build green")).unwrap();
        assert_eq!(owner(work_id), "c-id");
        closed(&history, T0 + 10_000, &set, "C", bc, Closing::Reply("Checks passed")).unwrap();
        assert_eq!(owner(work_id), "b-id");

        // B owns the work again and can re-delegate before closing ab.
        let bd = testing::at(&history, T0 + 11_000, &set, |ctx| {
            send(ctx, &b, Some(b_task), Kind::Handoff, "D", "Tag release", "command")
        })
        .unwrap()
        .id;
        type_into(&history, "D", &d_key, "t3", T0 + 12_000, &set);
        closed(&history, T0 + 13_000, &set, "D", bd, Closing::Reply("Tagged")).unwrap();
        assert_eq!(owner(work_id), "b-id");

        closed(&history, T0 + 14_000, &set, "B", ab, Closing::Reply("Release shipped")).unwrap();
        assert_eq!(state(&history, ab), "answered");
        for bot_id in ["a-id", "b-id", "c-id", "d-id"] {
            assert!(exchanges(&history.db().unwrap(), bot_id, true).unwrap().is_empty());
        }
    }

    #[test]
    fn a_hand_off_moves_the_work_when_it_is_accepted_and_ends_reported_declined_or_unaccepted() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Shop"]);
        let set = Settings::default();
        let owner = |work: i64| -> String {
            history
                .db()
                .unwrap()
                .query_row("SELECT owner FROM bot_work WHERE id=?1", [work], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        let handoff = sent(
            &history,
            T0,
            &set,
            "Jarvis",
            Kind::Handoff,
            "Infra",
            "Rotate the keys.",
        )
        .unwrap();
        let typed = deliver(&history, T0, &set);
        let (_, _, prompt) = &typed[0];
        assert!(prompt.contains("hand-off #1") && prompt.contains("bot accept 1"));
        for instruction in [
            "recover the original user decision and check its exact scope and current status",
            "continue without asking again even if an old choice card is open",
            "a complaint about repeated questions, and accepting this hand-off do not confer consent",
            "If evidence is missing, leave the card open and pause the affected action",
            "New effects need their own approval",
            "Respect any later revocation or hold",
        ] {
            assert!(prompt.contains(instruction), "Missing instruction: {instruction}");
        }
        assert_eq!(
            message(&history.db().unwrap(), handoff)
                .unwrap()
                .unwrap()
                .deadline_ms,
            Some(T0 + 300_000)
        );
        assert_eq!(
            owner(1),
            "jarvis-id",
            "the work stays with its owner until it is accepted"
        );
        // One owner, one bot at a time: no second hand-off while the first is open.
        assert!(
            sent(
                &history,
                T0 + 1_000,
                &set,
                "Jarvis",
                Kind::Handoff,
                "Shop",
                "Rotate the keys."
            )
            .unwrap_err()
            .contains("one bot at a time")
        );

        let said = closed(
            &history,
            T0 + 2_000,
            &set,
            "Infra",
            handoff,
            Closing::Accept,
        )
        .unwrap();
        assert!(said.contains("the work is yours now") && said.contains("bot reply 1"));
        assert!(said.contains("within the current user authorization"));
        assert_eq!(
            (state(&history, handoff), owner(1)),
            ("accepted".to_owned(), "infra-id".to_owned())
        );
        assert!(
            deliver(&history, T0 + 2_000, &set).is_empty(),
            "accepting wakes nobody"
        );
        assert_eq!(
            testing::at(&history, T0 + 9_000_000, &set, expire),
            0,
            "accepted work does not lapse"
        );
        assert!(
            closed(
                &history,
                T0 + 3_000,
                &set,
                "Infra",
                handoff,
                Closing::Accept
            )
            .unwrap_err()
            .contains("already accepted")
        );
        // The work is Infra's now, so Jarvis cannot hand it to someone else.
        assert!(
            sent(
                &history,
                T0 + 3_000,
                &set,
                "Jarvis",
                Kind::Handoff,
                "Shop",
                "Rotate the keys."
            )
            .unwrap_err()
            .contains("Infra owns it")
        );

        closed(
            &history,
            T0 + 60_000,
            &set,
            "Infra",
            handoff,
            Closing::Reply("Keys rotated."),
        )
        .unwrap();
        assert_eq!(state(&history, handoff), "answered");
        let typed = deliver(&history, T0 + 60_000, &set);
        assert!(typed[0].0 == "jarvis-id" && typed[0].2.starts_with("[Report from the bot Infra, passed on by SwarmHub] on your hand-off #1\nKeys rotated."));
        let codes: Vec<_> = lines(&history, "Jarvis")
            .into_iter()
            .map(|line| line.1.unwrap())
            .collect();
        assert_eq!(codes, ["handoff", "accept", "reply"]);
        assert_eq!(lines(&history, "Infra").len(), 3);

        // Declined with a reason: the work stays where it was, and the sender is told why.
        let key = testing::session(&history, "Shop", "t9");
        let task = newest_task(&history.db().unwrap(), &key, None).unwrap();
        let shop = testing::bot(&history, "Shop");
        let second = testing::at(&history, T0 + 100_000, &set, |ctx| {
            send(
                ctx,
                &shop,
                task,
                Kind::Handoff,
                "Infra",
                "Refund order 7.",
                "command",
            )
        })
        .unwrap()
        .id;
        let typed = deliver(&history, T0 + 100_000, &set);
        assert!(
            typed[0].2.contains("started with the person"),
            "its first message was sent in a turn of the person"
        );
        closed(
            &history,
            T0 + 101_000,
            &set,
            "Infra",
            second,
            Closing::Decline("Refunds are not mine."),
        )
        .unwrap();
        assert_eq!(state(&history, second), "declined");
        assert_eq!(owner(2), "shop-id");
        let typed = deliver(&history, T0 + 101_000, &set);
        assert!(
            typed[0].0 == "shop-id"
                && typed[0].2.contains("declined your hand-off")
                && typed[0].2.contains("Refunds are not mine.")
        );
        // After a refusal the owner may hand it to another bot.
        let third = testing::at(&history, T0 + 102_000, &set, |ctx| {
            send(
                ctx,
                &shop,
                task,
                Kind::Handoff,
                "Jarvis",
                "Refund order 7.",
                "command",
            )
        })
        .unwrap()
        .id;
        deliver(&history, T0 + 102_000, &set);
        // Nobody accepts within five minutes: it ends, the sender is told, and the main bot will hear of it.
        assert_eq!(
            testing::at(&history, T0 + 102_000 + 299_000, &set, expire),
            0
        );
        assert_eq!(
            testing::at(&history, T0 + 102_000 + 300_000, &set, expire),
            1
        );
        assert_eq!(
            (state(&history, third), owner(2)),
            ("expired".to_owned(), "shop-id".to_owned())
        );
        let typed = deliver(&history, T0 + 500_000, &set);
        assert!(
            typed[0].0 == "shop-id"
                && typed[0]
                    .2
                    .contains("did not accept your hand-off #6 within 5 minutes")
                && typed[0].2.contains("still yours")
        );
        assert_eq!(
            count(
                &history,
                "SELECT count(*) FROM bot_flags WHERE kind='handoff' AND key='handoff:6'"
            ),
            1
        );
        assert!(
            closed(
                &history,
                T0 + 600_000,
                &set,
                "Jarvis",
                third,
                Closing::Accept
            )
            .unwrap_err()
            .contains("not accepted in time")
        );

        // A result without an acceptance takes the work over all the same.
        let fourth = testing::at(&history, T0 + 700_000, &set, |ctx| {
            send(
                ctx,
                &shop,
                task,
                Kind::Handoff,
                "Infra",
                "Count the stock.",
                "command",
            )
        })
        .unwrap()
        .id;
        closed(
            &history,
            T0 + 701_000,
            &set,
            "Infra",
            fourth,
            Closing::Reply("42 items."),
        )
        .unwrap();
        assert_eq!(
            (state(&history, fourth), owner(2)),
            ("answered".to_owned(), "infra-id".to_owned())
        );
    }

    #[test]
    fn final_status_racing_capped_pairs_keep_one_history_entry_after_reopen() {
        let (scratch, history) = testing::journal(&["Main", "A", "B", "C"]);
        let set = Settings { pair_messages: 2, ..Settings::default() };
        let mut attempts = Vec::new();
        for (name, address) in [("B", "t1"), ("C", "t2")] {
            let key = testing::session(&history, name, address);
            let bot = testing::id_of(name);
            super::super::noted(&history, &bot, &key).unwrap();
            let id = sent(&history, T0, &set, "A", Kind::Tell, name, "One").unwrap();
            sent(&history, T0, &set, "A", Kind::Tell, name, "Two").unwrap();
            attempts.push((key, id, name));
        }
        let start = std::sync::Barrier::new(attempts.len());
        std::thread::scope(|scope| {
            let mut writers = Vec::new();
            for (key, id, name) in attempts {
                let mut db = crate::history::connection(history.file()).unwrap();
                let (set, start) = (&set, &start);
                writers.push(scope.spawn(move || {
                    start.wait();
                    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
                    let ctx = Ctx { db: &tx, set, now: T0, zone: chrono_tz::UTC, cmd: "swarmhub-herdr" };
                    let receipt = final_status(&ctx, "core", &key, id, name).unwrap().unwrap();
                    tx.commit().unwrap();
                    receipt
                }));
            }
            let receipts: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
            assert_eq!(receipts.iter().filter(|r| r.starts_with("Recorded")).count(), 1);
            assert_eq!(receipts.iter().filter(|r| r.contains("already has a final status")).count(), 1);
        });
        drop(history);
        let reopened = History::open_at(&scratch.path().join("workspace")).unwrap();
        assert_eq!(count(&reopened, "SELECT count(*) FROM bot_work"), 1);
        assert_eq!(count(&reopened, "SELECT count(*) FROM bot_messages"), 4);
        assert_eq!(count(&reopened, "SELECT count(*) FROM bot_outbox"), 4);
        let db = reopened.db().unwrap();
        let statuses = entries(&db, &Lines { bot: Some("main-id"), limit: 10, ..Lines::default() }).unwrap();
        assert_eq!(statuses.len(), 1);
        let row = &statuses[0];
        assert_eq!(row.final_status_work, Some(1));
        let author = row.final_status_by.as_deref().unwrap();
        assert!(matches!(author, "b-id" | "c-id"));
        let name = super::super::name_of(&db, author);
        assert_eq!(row.text, format!("Final status for work #1 from {name}: {name}"));
    }

    #[test]
    fn final_status_checks_launch_authority_pair_scope_and_stop_before_writing() {
        let (_dir, history) = testing::journal(&["A", "B", "C"]);
        let set = Settings { pair_messages: 2, ..Settings::default() };
        let a = testing::session(&history, "A", "t1");
        let c = testing::session(&history, "C", "t2");
        super::super::noted(&history, "a-id", &a).unwrap();
        super::super::noted(&history, "c-id", &c).unwrap();
        let id = sent(&history, T0, &set, "A", Kind::Ask, "B", "One").unwrap();
        let file = |key: &str, id, text: &str| testing::at(&history, T0, &set, |ctx| {
            final_status(ctx, "core", key, id, text)
        });
        assert!(file(&a, id, "Early").unwrap_err().contains("below the message limit"));
        sent(&history, T0, &set, "A", Kind::Tell, "B", "Two").unwrap();
        let other_pair = sent(&history, T0, &set, "A", Kind::Tell, "C", "Same work").unwrap();
        assert!(file(&a, other_pair, "Wrong pair").is_err());
        assert!(file(&c, id, "Another pair's work").is_err());
        assert!(file(&a, 99, "Missing").is_err());
        assert!(file(&a, id, "   ").is_err());
        assert!(file(&a, id, &"x".repeat(4001)).is_err());
        let change_launch = |sql: &str| history.db().unwrap().execute(sql, [&a]).unwrap();
        change_launch("UPDATE journal SET parent_bot_id='c-id' WHERE launch_key=?1");
        assert!(file(&a, id, "Mismatched owner despite matching name and receipt").is_err());
        change_launch("UPDATE journal SET parent_bot_id='a-id', document_read_only=1 WHERE launch_key=?1");
        assert!(file(&a, id, "Read-only").is_err());
        change_launch("UPDATE journal SET document_read_only=0 WHERE launch_key=?1");
        let helper = testing::session(&history, "A", "helper");
        history.db().unwrap().execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
             SELECT id,?1,'helper','easy','fixture','small' FROM journal WHERE launch_key=?2",
            params![a, helper],
        ).unwrap();
        super::super::noted(&history, "a-id", &helper).unwrap();
        assert!(file(&helper, id, "Helper").is_err());
        assert!(testing::at(&history, T0, &set, |ctx| final_status(ctx, "other-core", &a, id, "Wrong core")).is_err());
        let b = testing::bot(&history, "B");
        testing::at(&history, T0, &set, |ctx| stop(ctx, &b, Why::Person));
        assert!(file(&a, id, "After stop").is_err());
        assert_eq!(count(&history, "SELECT count(*) FROM bot_history WHERE code='final_status'"), 0);
    }

    #[test]
    fn final_status_cap_block_records_refusal_without_a_ninth_message_or_wake() {
        let (_dir, history) = testing::journal(&["A", "B"]);
        history.db().unwrap().execute("UPDATE bots SET main=0 WHERE main=1", []).unwrap();
        let set = Settings { pair_messages: 8, messages_per_window: 8, ..Settings::default() };
        let b = testing::session(&history, "B", "t1");
        super::super::noted(&history, "b-id", &b).unwrap();
        replied(&history, "B", &b, "Ready.", T0, &set);
        for i in 0..7 {
            sent(&history, T0, &set, "A", Kind::Tell, "B", &format!("Context {i}")).unwrap();
        }
        deliver(&history, T0, &set);
        let ask = sent(&history, T0, &set, "A", Kind::Ask, "B", "Which version?").unwrap();
        type_into(&history, "B", &b, "t1", T0, &set);
        let block = "Checked.\n```swarmhub\n{\"op\":\"message_bot\",\"kind\":\"tell\",\"to\":\"A\",\"message\":\"Try again?\"}\n```";
        replied(&history, "B", &b, block, T0 + 1, &set);
        let history_lines = lines(&history, "B");
        let refusals: Vec<_> = history_lines.iter().filter(|line| line.1.as_deref() == Some("not_sent")).collect();
        assert_eq!(refusals.len(), 1);
        let reason = &refusals[0].2;
        assert!(reason.contains("B's message to A was not sent"));
        assert!(reason.contains("bot final-status 1 \"SUMMARY\""));
        assert!(reason.contains("if this launch cannot file"));
        assert!(reason.contains("bot reply ID TEXT"));
        assert_eq!(count(&history, "SELECT count(*) FROM bot_history WHERE code='final_status'"), 0);
        testing::at(&history, T0 + 2, &set, |ctx| final_status(ctx, "core", &b, ask, "Review complete")).unwrap();
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages"), 8);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox"), 8);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_history WHERE bot='b-id' AND code='final_status'"), 1);
        assert_eq!(state(&history, ask), "open");
        assert!(deliver(&history, T0 + 2, &set).is_empty());
        closed(&history, T0 + 3, &set, "B", ask, Closing::Reply("Version 2")).unwrap();
        assert_eq!(state(&history, ask), "answered");
        assert_eq!(deliver(&history, T0 + 3, &set).len(), 1);
    }

    #[test]
    fn final_status_refusals_on_another_pair_refer_to_the_saved_entry() {
        let (_dir, history) = testing::journal(&["A", "B", "C"]);
        let set = Settings { pair_messages: 1, ..Settings::default() };
        let b = testing::session(&history, "B", "t1");
        super::super::noted(&history, "b-id", &b).unwrap();
        let id = sent(&history, T0, &set, "A", Kind::Tell, "B", "First pair").unwrap();
        sent(&history, T0, &set, "A", Kind::Tell, "C", "Second pair").unwrap();
        testing::at(&history, T0, &set, |ctx| final_status(ctx, "core", &b, id, "Finished")).unwrap();
        let entry = count(&history, "SELECT id FROM bot_history WHERE code='final_status'");
        let reference = format!("history entry #{entry}.");
        for _ in 0..2 {
            let reason = sent(&history, T0, &set, "A", Kind::Tell, "C", "Again").unwrap_err();
            assert!(reason.contains(&reference));
            assert!(!reason.contains("bot final-status"));
        }
        for bot in ["A", "C"] {
            let notices: Vec<_> = lines(&history, bot).into_iter()
                .filter(|line| line.1.as_deref() == Some("limit_pair")).collect();
            assert_eq!(notices.len(), 1);
            assert!(notices[0].2.contains(&reference));
            assert!(!notices[0].2.contains("bot final-status"));
        }
        assert_eq!(count(&history, "SELECT count(*) FROM bot_history WHERE code='final_status'"), 1);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages"), 2);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox"), 2);
    }

    #[test]
    fn the_same_two_bots_exchange_at_most_twenty_messages_about_one_piece_of_work() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings {
            messages_per_window: 100,
            ..Settings::default()
        };
        // Ten asks and their ten answers are twenty messages.
        for round in 0..10 {
            let now = T0 + round * 10_000;
            let ask = sent(&history, now, &set, "Jarvis", Kind::Ask, "Infra", "Next?").unwrap();
            deliver(&history, now, &set);
            closed(
                &history,
                now + 1_000,
                &set,
                "Infra",
                ask,
                Closing::Reply("Next."),
            )
            .unwrap();
            deliver(&history, now + 1_000, &set);
        }
        let refused = sent(
            &history,
            T0 + 110_000,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "Next?",
        )
        .unwrap_err();
        assert!(
            refused.contains("exchanged 20 messages")
                && refused.contains("Bring the matter to the person")
                && refused.contains("swarmhub-herdr bot final-status 1 \"SUMMARY\"")
        );
        // The other direction is the same pair.
        assert!(
            sent(
                &history,
                T0 + 111_000,
                &set,
                "Jarvis",
                Kind::Tell,
                "Infra",
                "Bye."
            )
            .is_err()
        );
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages"), 20);
        assert!(
            deliver(&history, T0 + 112_000, &set).is_empty(),
            "the other bot's agent is not woken at a limit"
        );
        // Both chats get one clean plain-English line about it (without CLI jargon), however often the sender tries.
        for bot in ["Jarvis", "Infra"] {
            let limits: Vec<_> = lines(&history, bot)
                .into_iter()
                .filter(|line| line.1.as_deref() == Some("limit_pair"))
                .collect();
            assert_eq!(limits.len(), 1, "{bot}");
            assert!(limits[0].2.contains("exchanged 20 messages") && limits[0].2.contains("bring it to you"));
            assert!(!limits[0].2.contains("bot final-status") && !limits[0].2.contains("bot reply ID TEXT"));
        }
        let db = history.db().unwrap();
        let line = entries(
            &db,
            &Lines {
                bot: Some("infra-id"),
                kind: Some("notice"),
                after: Some(0),
                limit: 5,
                ..Lines::default()
            },
        )
        .unwrap();
        assert!(line[0].unread && line[0].notify);
        drop(db);

        // What is still open may always be closed: a limit leaves nothing hanging.
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let last = sent(&history, T0, &set, "Jarvis", Kind::Ask, "Infra", "One").unwrap();
        for i in 0..19 {
            sent(&history, T0, &set, "Jarvis", Kind::Tell, "Infra", &format!("More {i}")).unwrap();
        }
        assert!(
            sent(
                &history,
                T0,
                &set,
                "Jarvis",
                Kind::Tell,
                "Infra",
                "Too many"
            )
            .is_err()
        );
        assert!(
            closed(
                &history,
                T0 + 1_000,
                &set,
                "Infra",
                last,
                Closing::Reply("Answer")
            )
            .is_ok()
        );
        // A new message of the person is a new piece of work, with its own count.
        let key = testing::session(&history, "Jarvis", "t7");
        let jarvis = testing::bot(&history, "Jarvis");
        let task = newest_task(&history.db().unwrap(), &key, None).unwrap();
        assert!(task.is_some());
        assert!(
            testing::at(&history, T0 + 2_000, &set, |ctx| send(
                ctx,
                &jarvis,
                task,
                Kind::Ask,
                "Infra",
                "Fresh",
                "command"
            ))
            .is_ok()
        );
        // The limit is a setting.
        let tight = Settings {
            pair_messages: 2,
            ..set.clone()
        };
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        sent(&history, T0, &tight, "Jarvis", Kind::Tell, "Infra", "1").unwrap();
        sent(&history, T0, &tight, "Infra", Kind::Tell, "Jarvis", "2").unwrap();
        // Each bot's own first message started its own piece of work here, so each has room for one more.
        assert!(sent(&history, T0, &tight, "Jarvis", Kind::Tell, "Infra", "3").is_ok());
        assert!(sent(&history, T0, &tight, "Jarvis", Kind::Tell, "Infra", "4").is_err());
    }

    #[test]
    fn fifth_and_later_recipients_join_the_same_work_with_legacy_settings() {
        let (_scratch, history) = testing::journal(&["A", "B", "C", "Boppy", "Jarvis", "F"]);
        let set = {
            let db = history.db().unwrap();
            db.execute(
                "INSERT OR REPLACE INTO bot_state(key,value) VALUES('settings',?1)",
                [r#"{"chain_bots":4,"messages_per_window":2,"pair_messages":2}"#],
            )
            .unwrap();
            Settings::load(&db).unwrap()
        };
        assert_eq!((set.pair_messages, set.messages_per_window), (2, 2));
        assert!(
            serde_json::to_value(&set)
                .unwrap()
                .get("chain_bots")
                .is_none()
        );
        let keys: Vec<String> = ["A", "B", "C", "Boppy"]
            .iter()
            .enumerate()
            .map(|(i, name)| testing::session(&history, name, &format!("t{}", i + 1)))
            .collect();
        // The person writes to A. A asks B; B, while answering, asks C; C asks Boppy.
        let mut work = None;
        for (index, pair) in [("A", "B"), ("B", "C"), ("C", "Boppy")].iter().enumerate() {
            let sender = testing::bot(&history, pair.0);
            let task = newest_task(&history.db().unwrap(), &keys[index], None).unwrap();
            let ask = testing::at(&history, T0 + index as i64, &set, |ctx| {
                send(ctx, &sender, task, Kind::Ask, pair.1, "Help?", "command")
            })
            .unwrap()
            .id;
            let asked = message(&history.db().unwrap(), ask).unwrap().unwrap();
            assert_eq!(
                *work.get_or_insert(asked.work),
                asked.work,
                "one piece of work"
            );
            // The ask is typed into the next bot's session: that task is what ties its turn to this work.
            let receiver = testing::bot(&history, pair.1);
            let terminal: crate::core::Terminal = serde_json::from_value(serde_json::json!({
                "address":format!("t{}", index + 2),"name":receiver.agent_name,"state":"live","status":null,"template":"fixture",
                "created_ms":42,"exit_code":null,"reason":null,"first_message":null,
                "labels":{"swarmhub.workspace":"agent","swarmhub.launch":keys[index + 1]}
            })).unwrap();
            let (task, _) = history
                .start_task("core", &terminal, "typed", None, false, &[])
                .unwrap();
            history
                .db()
                .unwrap()
                .execute(
                    "UPDATE bot_outbox SET task=?1,state='typed' WHERE message=?2",
                    params![task, ask],
                )
                .unwrap();
        }
        let chain: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT chain FROM bot_work WHERE id=?1",
                [work.unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(chain, r#"["a-id","b-id","c-id","boppy-id"]"#);
        let boppy = testing::bot(&history, "Boppy");
        let task = newest_task(&history.db().unwrap(), &keys[3], None).unwrap();
        let fifth = testing::at(&history, T0 + 10, &set, |ctx| {
            send(ctx, &boppy, task, Kind::Ask, "Jarvis", "Help?", "command")
        })
        .unwrap();
        let owner = testing::bot(&history, "A");
        let origin = newest_task(&history.db().unwrap(), &keys[0], None).unwrap();
        let sixth = testing::at(&history, T0 + 10, &set, |ctx| {
            send(
                ctx,
                &owner,
                origin,
                Kind::Handoff,
                "F",
                "Take it.",
                "command",
            )
        })
        .unwrap();
        {
            let db = history.db().unwrap();
            for id in [fifth.id, sixth.id] {
                assert_eq!(message(&db, id).unwrap().unwrap().work, work.unwrap());
            }
            let saved = super::work(&db, work.unwrap()).unwrap();
            assert_eq!(
                saved.chain,
                ["a-id", "b-id", "c-id", "boppy-id", "jarvis-id", "f-id"]
            );
            assert_eq!(saved.owner, owner.id);
        }
        // A bot that is already part of it can be written to again.
        assert!(
            testing::at(&history, T0 + 11, &set, |ctx| send(
                ctx,
                &boppy,
                task,
                Kind::Ask,
                "A",
                "Back to you?",
                "command"
            ))
            .is_ok()
        );
        // Only the owner hands the work off: Boppy was asked, it does not own it.
        assert!(
            testing::at(&history, T0 + 12, &set, |ctx| send(
                ctx,
                &boppy,
                task,
                Kind::Handoff,
                "B",
                "Take it.",
                "command"
            ))
            .unwrap_err().text()
            .contains("A owns it")
        );
        closed(&history, T0 + 13, &set, "F", sixth.id, Closing::Accept).unwrap();
        assert_eq!(
            super::work(&history.db().unwrap(), work.unwrap())
                .unwrap()
                .owner,
            "f-id"
        );
        let too_fast = testing::at(&history, T0 + 14, &set, |ctx| {
            send(ctx, &boppy, task, Kind::Tell, "F", "Again", "command")
        })
        .unwrap_err();
        assert!(too_fast.text().contains("in the last"));
        let later = T0 + seconds(set.window_seconds) + 20;
        testing::at(&history, later, &set, |ctx| {
            send(ctx, &boppy, task, Kind::Tell, "Jarvis", "Again", "command")
        })
        .unwrap();
        let too_many = testing::at(&history, later, &set, |ctx| {
            send(ctx, &boppy, task, Kind::Tell, "Jarvis", "Again 2", "command")
        })
        .unwrap_err();
        assert!(too_many.text().contains("exchanged"));
    }

    #[test]
    fn a_bot_sends_at_most_twenty_new_messages_in_ten_minutes_and_may_still_answer() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Shop"]);
        let set = Settings {
            pair_messages: 64,
            ..Settings::default()
        };
        let waiting = sent(&history, T0, &set, "Infra", Kind::Ask, "Jarvis", "Status?").unwrap();
        for index in 0..20 {
            let to = if index % 2 == 0 { "Infra" } else { "Shop" };
            sent(
                &history,
                T0 + index * 1_000,
                &set,
                "Jarvis",
                Kind::Tell,
                to,
                &format!("FYI {index}"),
            )
            .unwrap();
        }
        let refused = sent(
            &history,
            T0 + 21_000,
            &set,
            "Jarvis",
            Kind::Tell,
            "Shop",
            "FYI 20",
        )
        .unwrap_err();
        assert!(refused.contains("sent 20 messages to other bots in the last 10 minutes"));
        assert_eq!(
            lines(&history, "Jarvis")
                .iter()
                .filter(|line| line.1.as_deref() == Some("limit_rate"))
                .count(),
            1
        );
        assert!(
            !lines(&history, "Shop")
                .iter()
                .any(|line| line.1.as_deref() == Some("limit_rate"))
        );
        // An answer is not a new message.
        assert!(
            closed(
                &history,
                T0 + 22_000,
                &set,
                "Jarvis",
                waiting,
                Closing::Reply("Fine.")
            )
            .is_ok()
        );
        // Ten minutes after the first, there is room again.
        assert!(
            sent(
                &history,
                T0 + 600_000,
                &set,
                "Jarvis",
                Kind::Tell,
                "Shop",
                "FYI"
            )
            .is_ok()
        );
    }

    #[test]
    fn sleeping_refuses_all_peer_messages_until_woken() {
        let (_scratch, history) = testing::journal(&["Sender", "Receiver"]);
        let receiver = testing::bot(&history, "Receiver");
        let set = Settings::default();
        testing::set_sleeping(&history.db().unwrap(), &receiver, true, T0).unwrap();
        for kind in [Kind::Ask, Kind::Tell, Kind::Handoff] {
            let why = sent(&history, T0, &set, "Sender", kind, "Receiver", "Check").unwrap_err();
            assert!(why.contains("sleeping") && why.contains("wakes"));
        }
        let count: i64 = history.db().unwrap().query_row("SELECT count(*) FROM bot_outbox", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0);
        let awake = testing::set_sleeping(&history.db().unwrap(), &receiver, false, T0 + 1).unwrap();
        assert!(awake.takes_messages && awake.takes_initiative);
        assert!(sent(&history, T0 + 1, &set, "Sender", Kind::Ask, "Receiver", "Check").is_ok());
    }

    #[test]
    fn a_message_goes_only_to_a_bot_that_can_be_named_and_takes_messages() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Shop"]);
        let set = Settings::default();
        let unknown = sent(&history, T0, &set, "Jarvis", Kind::Ask, "Nobody", "Hi").unwrap_err();
        assert!(
            unknown.contains("No bot named \"Nobody\"") && unknown.contains("\"Infra\", \"Shop\"")
        );
        assert!(
            sent(&history, T0, &set, "Jarvis", Kind::Ask, "Jarvis", "Hi").is_err(),
            "not to itself"
        );
        assert!(
            sent(&history, T0, &set, "Jarvis", Kind::Ask, "Infra", "  ")
                .unwrap_err()
                .contains("Write what to send")
        );
        // By the agent's name too, and whatever the case.
        assert!(sent(&history, T0, &set, "Jarvis", Kind::Tell, "INFRA", "Hi").is_ok());
        assert!(
            sent(
                &history,
                T0,
                &set,
                "Jarvis",
                Kind::Tell,
                "shop-shopid",
                "Hi"
            )
            .is_ok()
        );
        let register = |wanted: crate::bots::Registration| {
            crate::bots::register(&history.db().unwrap(), &wanted, T0)
                .unwrap()
                .unwrap();
        };
        register(crate::bots::Registration {
            id: "shop-id".into(),
            takes_messages: Some(false),
            ..Default::default()
        });
        assert!(
            sent(&history, T0, &set, "Jarvis", Kind::Ask, "Shop", "Hi")
                .unwrap_err()
                .contains("does not take messages from other bots")
        );
        register(crate::bots::Registration {
            id: "twin".into(),
            name: Some("infra".into()),
            ..Default::default()
        });
        assert!(
            sent(&history, T0, &set, "Jarvis", Kind::Ask, "Infra", "Hi")
                .unwrap_err()
                .contains("More than one bot")
        );
        // The bot's own switch: it is told to ask the person, and nothing is written anywhere.
        register(crate::bots::Registration {
            id: "jarvis-id".into(),
            may_message: Some(false),
            ..Default::default()
        });
        let before = count(&history, "SELECT count(*) FROM bot_messages");
        let off = sent(&history, T0, &set, "Jarvis", Kind::Ask, "twin", "Hi").unwrap_err();
        assert!(
            off.contains("turned off messages to other bots for you")
                && off.contains("Ask the person instead")
        );
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages"), before);
    }

    #[test]
    fn a_stop_ends_the_exchanges_a_bot_is_part_of_and_tells_the_bots_that_waited() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Shop"]);
        let set = Settings::default();
        let key = testing::session(&history, "Jarvis", "t7");
        let jarvis = testing::bot(&history, "Jarvis");
        let task = newest_task(&history.db().unwrap(), &key, None).unwrap();
        let send_as_jarvis = |now: i64, to: &str, text: &str| {
            testing::at(&history, now, &set, |ctx| {
                send(ctx, &jarvis, task, Kind::Ask, to, text, "command")
            })
        };
        let to_infra = send_as_jarvis(T0, "Infra", "Which port?").unwrap().id;
        deliver(&history, T0, &set);
        let to_shop = send_as_jarvis(T0 + 1_000, "Shop", "Which price?")
            .unwrap()
            .id;
        // Shop's ask has not been typed yet when the person stops Infra.
        let infra = testing::bot(&history, "Infra");
        assert_eq!(
            testing::at(&history, T0 + 2_000, &set, |ctx| stop(
                ctx,
                &infra,
                Why::Person
            )),
            2
        );
        assert_eq!(
            (state(&history, to_infra), state(&history, to_shop)),
            ("stopped".to_owned(), "stopped".to_owned())
        );
        // Jarvis waited: its agent is told, once for each ask. What waited to be typed for Shop is not typed.
        let typed = deliver(&history, T0 + 3_000, &set);
        assert_eq!(typed.len(), 2);
        assert!(
            typed
                .iter()
                .all(|(bot, cause, _)| bot == "jarvis-id" && cause == "outcome")
        );
        assert!(
            typed[0].2.contains(
                "Infra was stopped by the person, so your ask #1 ended without an answer"
            )
        );
        assert!(
            typed[0]
                .2
                .contains("Do not write to Infra about this again")
        );
        assert_eq!(
            count(
                &history,
                "SELECT count(*) FROM bot_outbox WHERE state='dropped' AND bot='shop-id'"
            ),
            1
        );
        for bot in ["Jarvis", "Infra"] {
            assert!(
                lines(&history, bot)
                    .iter()
                    .any(|line| line.1.as_deref() == Some("stopped")
                        && line.2.contains(
                            "Infra was stopped by the person, so Jarvis's ask #1 to Infra ended"
                        ))
            );
        }
        // Nothing further is sent in that exchange: not an answer, and not a new message.
        assert!(
            closed(
                &history,
                T0 + 4_000,
                &set,
                "Infra",
                to_infra,
                Closing::Reply("5432")
            )
            .unwrap_err()
            .contains("was ended (Infra was stopped by the person)")
        );
        assert!(
            closed(
                &history,
                T0 + 4_000,
                &set,
                "Shop",
                to_shop,
                Closing::Reply("9.99")
            )
            .is_err()
        );
        assert!(
            send_as_jarvis(T0 + 5_000, "Infra", "Again?")
                .unwrap_err().text()
                .contains("This exchange was ended (Infra was stopped by the person)")
        );
        assert_eq!(testing::at(&history, T0 + 9_000_000, &set, expire), 0);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages"), 2);
        // A stop with nothing open ends nothing, and the next message of the person starts afresh.
        assert_eq!(
            testing::at(&history, T0 + 6_000, &set, |ctx| stop(
                ctx,
                &infra,
                Why::Person
            )),
            0
        );
        assert!(
            sent(
                &history,
                T0 + 7_000,
                &set,
                "Jarvis",
                Kind::Ask,
                "Infra",
                "New matter"
            )
            .is_ok()
        );

        // The switch ends them the same way, and says why.
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let ask = sent(
            &history,
            T0,
            &set,
            "Infra",
            Kind::Handoff,
            "Jarvis",
            "Take the release.",
        )
        .unwrap();
        closed(&history, T0 + 1_000, &set, "Jarvis", ask, Closing::Accept).unwrap();
        let jarvis = testing::bot(&history, "Jarvis");
        assert_eq!(
            testing::at(&history, T0 + 2_000, &set, |ctx| stop(
                ctx,
                &jarvis,
                Why::Switch
            )),
            1
        );
        let typed = deliver(&history, T0 + 2_000, &set);
        assert!(typed.iter().any(|(bot, _, text)| bot == "infra-id" && text.contains("Jarvis may no longer message other bots (the person turned that off), so your hand-off #1 ended")));
        // The stopped bot's own agent is not typed to about its own stop.
        let infra = testing::bot(&history, "Infra");
        let own = sent(
            &history,
            T0 + 3_000,
            &set,
            "Infra",
            Kind::Ask,
            "Jarvis",
            "And now?",
        )
        .unwrap();
        deliver(&history, T0 + 3_000, &set);
        testing::at(&history, T0 + 4_000, &set, |ctx| {
            stop(ctx, &infra, Why::Removed)
        });
        assert_eq!(state(&history, own), "stopped");
        assert!(deliver(&history, T0 + 4_000, &set).is_empty());
    }

    #[test]
    fn an_open_hand_off_survives_a_session_end_and_is_given_back_once() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let handoff = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Connect the WhatsApp feed.").unwrap();
        deliver(&history, T0, &set);
        closed(&history, T0 + 1_000, &set, "Infra", handoff, Closing::Accept).unwrap();
        let ask = sent(&history, T0 + 1_500, &set, "Jarvis", Kind::Ask, "Infra", "Which port?").unwrap();
        deliver(&history, T0 + 1_500, &set);
        let infra = testing::bot(&history, "Infra");
        // SwarmHub ends Infra's session twice in a row: the ask ends, the hand-off does not.
        assert_eq!(testing::at(&history, T0 + 2_000, &set, |ctx| stop(ctx, &infra, Why::Session)), 1);
        assert_eq!(testing::at(&history, T0 + 3_000, &set, |ctx| stop(ctx, &infra, Why::Session)), 0);
        // Jarvis is told right away, quietly, and once.
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE bot='jarvis-id' AND state='deferred' AND text LIKE '%gives hand-off #1 back to Infra%'"), 1);
        let ended: String = history.db().unwrap().query_row(
            "SELECT text FROM bot_outbox WHERE bot='jarvis-id' AND cause='outcome' AND message=?1", [ask], |r| r.get(0)).unwrap();
        assert!(ended.contains("Infra had its session restarted") && !ended.contains("stopped by the person"), "{ended}");
        assert_eq!((state(&history, handoff), state(&history, ask)), ("accepted".to_owned(), "stopped".to_owned()));
        assert_eq!(count(&history, &format!("SELECT count(*) FROM bot_work w JOIN bot_messages m ON m.work=w.id WHERE m.id={handoff} AND w.state='open'")), 1);
        // It is given back once, on Infra's next turn: it waits deferred, so it starts no session by itself.
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND state='deferred'"), 1);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND state='pending'"), 0);
        let typed = deliver(&history, T0 + 4_000, &set);
        let given_back: Vec<_> = typed.iter().filter(|(bot, ..)| bot == "infra-id").collect();
        assert_eq!(given_back.len(), 1);
        assert!(given_back[0].2.contains("You were working on hand-off #1 from Jarvis: Connect the WhatsApp feed."), "{}", given_back[0].2);
        assert!(given_back[0].2.contains("Continue, or report back") && given_back[0].2.contains("bot reply 1"), "{}", given_back[0].2);
        // Jarvis's quiet note went with this round too, once.
        assert!(typed.iter().any(|(bot, _, text)| bot == "jarvis-id" && text.contains("gives hand-off #1 back to Infra")), "{typed:?}");
        deliver(&history, T0 + 5_000, &set);
        assert!(deliver(&history, T0 + 6_000, &set).is_empty(), "given back and told once");
        // Infra reports as usual.
        closed(&history, T0 + 7_000, &set, "Infra", handoff, Closing::Reply("Connected.")).unwrap();
        assert_eq!(state(&history, handoff), "answered");
    }

    #[test]
    fn a_hand_off_reported_before_its_give_back_is_typed_is_never_given_back() {
        let resumes = |history: &History, state: &str| {
            count(history, &format!("SELECT count(*) FROM bot_outbox o JOIN bot_handoff_resume r ON r.outbox=o.id WHERE o.state='{state}'"))
        };
        let set = Settings::default();
        for closing in ["reply", "decline"] {
            let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
            let handoff = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Connect the WhatsApp feed.").unwrap();
            deliver(&history, T0, &set);
            closed(&history, T0 + 1_000, &set, "Infra", handoff, Closing::Accept).unwrap();
            let infra = testing::bot(&history, "Infra");
            // A context rotation: the hand-off waits for Infra's next turn, and Jarvis's note for its own.
            testing::at(&history, T0 + 2_000, &set, |ctx| give_back_all(ctx, &infra));
            assert_eq!(resumes(&history, "deferred"), 1);
            // The new session knows the work from its Todos and settles it before that row is typed.
            let how = if closing == "reply" { Closing::Reply("Connected.") } else { Closing::Decline("No access.") };
            closed(&history, T0 + 3_000, &set, "Infra", handoff, how).unwrap();
            assert_eq!((resumes(&history, "deferred"), resumes(&history, "dropped")), (0, 1), "{closing}");
            let typed = deliver(&history, T0 + 4_000, &set);
            assert!(!typed.iter().any(|(_, _, text)| text.starts_with(notes::GIVEN_BACK_LEAD)), "{typed:?}");
            assert!(!typed.iter().any(|(_, _, text)| text.contains("It is still open")), "{typed:?}");
            // The report itself still arrives, and a rotation after it gives nothing back.
            assert!(typed.iter().any(|(bot, ..)| bot == "jarvis-id"), "{typed:?}");
            testing::at(&history, T0 + 5_000, &set, |ctx| give_back_all(ctx, &infra));
            testing::at(&history, T0 + 6_000, &set, |ctx| stop(ctx, &infra, Why::Session));
            assert_eq!(resumes(&history, "deferred"), 0, "{closing}");
        }
    }

    #[test]
    fn a_hand_off_accepted_before_its_give_back_is_typed_is_given_back_only_by_the_next_session_end() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let handoff = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Rotate the keys.").unwrap();
        deliver(&history, T0, &set);
        let infra = testing::bot(&history, "Infra");
        let waiting = || count(&history, "SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND state='deferred'");
        testing::at(&history, T0 + 1_000, &set, |ctx| give_back_all(ctx, &infra));
        assert_eq!(waiting(), 1);
        closed(&history, T0 + 2_000, &set, "Infra", handoff, Closing::Accept).unwrap();
        assert_eq!(waiting(), 0, "it is not told that its session ended before it accepted");
        // Work that is really open when a session ends is still given back.
        testing::at(&history, T0 + 3_000, &set, |ctx| give_back_all(ctx, &infra));
        assert_eq!(waiting(), 1);
    }

    #[test]
    fn a_stale_give_back_of_an_older_version_does_not_ride_with_the_next_turn() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Ops"]);
        let set = Settings::default();
        let (done, open) = (
            sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Connect the WhatsApp feed.").unwrap(),
            sent(&history, T0 + 10, &set, "Ops", Kind::Handoff, "Infra", "Rotate the keys.").unwrap(),
        );
        deliver(&history, T0 + 20, &set);
        for id in [done, open] {
            closed(&history, T0 + 1_000, &set, "Infra", id, Closing::Accept).unwrap();
        }
        let infra = testing::bot(&history, "Infra");
        testing::at(&history, T0 + 2_000, &set, |ctx| give_back_all(ctx, &infra));
        // The answer as an older version saved it: the waiting row stayed.
        history.db().unwrap().execute("UPDATE bot_messages SET state='answered' WHERE id=?1", [done]).unwrap();
        let riders = super::super::desk::take_deferred(&history.db().unwrap(), "infra-id").unwrap();
        let given_back: Vec<_> = riders.iter().filter(|(_, text)| text.starts_with(notes::GIVEN_BACK_LEAD)).collect();
        assert_eq!(given_back.len(), 1, "{riders:?}");
        assert!(given_back[0].1.contains(&format!("hand-off #{open} ")), "{riders:?}");
    }

    #[test]
    fn an_agent_ended_at_a_prompt_says_so_and_keeps_its_hand_offs() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let handoff = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Connect the WhatsApp feed.").unwrap();
        deliver(&history, T0, &set);
        closed(&history, T0 + 1_000, &set, "Infra", handoff, Closing::Accept).unwrap();
        let ask = sent(&history, T0 + 1_500, &set, "Jarvis", Kind::Ask, "Infra", "Which port?").unwrap();
        deliver(&history, T0 + 1_500, &set);
        let infra = testing::bot(&history, "Infra");
        assert_eq!(testing::at(&history, T0 + 2_000, &set, |ctx| stop(ctx, &infra, Why::Prompt)), 1);
        assert_eq!((state(&history, handoff), state(&history, ask)), ("accepted".to_owned(), "stopped".to_owned()));
        assert_eq!(count(&history, &format!("SELECT count(*) FROM bot_handoff_resume WHERE message={handoff}")), 1);
        let ended: String = history.db().unwrap().query_row(
            "SELECT text FROM bot_outbox WHERE bot='jarvis-id' AND cause='outcome' AND message=?1", [ask], |r| r.get(0)).unwrap();
        assert!(ended.contains("Infra was ended by SwarmHub while it waited at a prompt nobody could answer"), "{ended}");
        assert!(!ended.contains("restarted") && !ended.contains("stopped by the person"), "{ended}");
    }

    #[test]
    fn the_persons_stop_ends_the_hand_offs_a_bot_sent_and_received() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let received = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Connect the WhatsApp feed.").unwrap();
        deliver(&history, T0, &set);
        closed(&history, T0 + 1_000, &set, "Infra", received, Closing::Accept).unwrap();
        let sent_by_infra = sent(&history, T0 + 1_500, &set, "Infra", Kind::Handoff, "Jarvis", "Check the mail feed.").unwrap();
        deliver(&history, T0 + 1_500, &set);
        let infra = testing::bot(&history, "Infra");
        assert_eq!(testing::at(&history, T0 + 2_000, &set, |ctx| stop(ctx, &infra, Why::Person)), 2);
        assert_eq!((state(&history, received), state(&history, sent_by_infra)), ("stopped".to_owned(), "stopped".to_owned()));
        assert_eq!(count(&history, "SELECT count(*) FROM bot_work WHERE state='open'"), 0);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_handoff_resume"), 0, "nothing is given back");
        let typed = deliver(&history, T0 + 3_000, &set);
        assert!(typed.iter().any(|(bot, _, text)| bot == "jarvis-id" && text.contains("Infra was stopped by the person")), "{typed:?}");
    }

    #[test]
    fn an_automatic_restart_gives_open_hand_offs_back_once_and_leaves_asks_alone() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Ops"]);
        let set = Settings::default();
        let handoff = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Connect the WhatsApp feed.").unwrap();
        deliver(&history, T0, &set);
        closed(&history, T0 + 1_000, &set, "Infra", handoff, Closing::Accept).unwrap();
        let ask = sent(&history, T0 + 1_500, &set, "Jarvis", Kind::Ask, "Infra", "Which port?").unwrap();
        deliver(&history, T0 + 1_500, &set);
        // Sent while Infra's agent is gone: it is still on its way, so it is not given back.
        let later = sent(&history, T0 + 1_800, &set, "Ops", Kind::Handoff, "Infra", "Rotate the keys.").unwrap();
        let infra = testing::bot(&history, "Infra");
        // A context rotation, then the new session's start after a crash: given back once.
        testing::at(&history, T0 + 2_000, &set, |ctx| give_back_all(ctx, &infra));
        testing::at(&history, T0 + 2_500, &set, |ctx| give_back_all(ctx, &infra));
        assert_eq!((state(&history, handoff), state(&history, ask)), ("accepted".to_owned(), "open".to_owned()));
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND state='deferred' AND text LIKE '%You were working on hand-off #1 %'"), 1);
        assert_eq!(count(&history, &format!("SELECT count(*) FROM bot_handoff_resume WHERE message={later}")), 0);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE bot='jarvis-id' AND state='deferred' AND text LIKE '%gives hand-off #1 back to Infra%'"), 1, "Jarvis is told right away, once");
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE bot='jarvis-id' AND text LIKE '%stopped by the person%'"), 0);
        // Infra gets no turn for a day: Jarvis hears it is still open, and how the person can cancel it. Once.
        assert_eq!(testing::at(&history, T0 + 2_000 + GIVEN_BACK_WAIT_MS - 1, &set, given_back_waiting), 0);
        assert_eq!(testing::at(&history, T0 + 2_000 + GIVEN_BACK_WAIT_MS, &set, given_back_waiting), 1);
        assert_eq!(testing::at(&history, T0 + 3_000 + GIVEN_BACK_WAIT_MS, &set, given_back_waiting), 0);
        let still: String = history.db().unwrap().query_row(
            "SELECT text FROM bot_outbox WHERE bot='jarvis-id' AND text LIKE '%no turn in the day%'", [], |r| r.get(0)).unwrap();
        assert!(still.contains("hand-off #1 to Infra") && still.contains("/api/bots/infra-id/exchanges/1/cancel"), "{still}");
    }

    #[test]
    fn a_hand_off_not_yet_accepted_restarts_its_clock_when_given_back() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let handoff = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Rotate the keys.").unwrap();
        deliver(&history, T0, &set);
        let infra = testing::bot(&history, "Infra");
        assert_eq!(testing::at(&history, T0 + 1_000, &set, |ctx| stop(ctx, &infra, Why::Session)), 0);
        let open = message(&history.db().unwrap(), handoff).unwrap().unwrap();
        assert_eq!((open.state.as_str(), open.deadline_ms), ("open", None), "no accept clock runs while it waits");
        assert_eq!(testing::at(&history, T0 + 9_000_000, &set, expire), 0);
        let typed: Vec<_> = deliver(&history, T0 + 10_000_000, &set).into_iter().filter(|(bot, ..)| bot == "infra-id").collect();
        assert_eq!(typed.len(), 1);
        assert!(typed[0].2.contains("hand-off #1 from Jarvis") && typed[0].2.contains("bot accept 1"), "{}", typed[0].2);
        assert_eq!(message(&history.db().unwrap(), handoff).unwrap().unwrap().deadline_ms, Some(T0 + 10_000_000 + 300_000));
    }

    #[test]
    fn the_person_cancelling_a_hand_off_closes_it() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let handoff = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Connect the mail feed.").unwrap();
        deliver(&history, T0, &set);
        closed(&history, T0 + 1_000, &set, "Infra", handoff, Closing::Accept).unwrap();
        let infra = testing::bot(&history, "Infra");
        testing::at(&history, T0 + 2_000, &set, |ctx| stop(ctx, &infra, Why::Session));
        let said = testing::at(&history, T0 + 3_000, &set, |ctx| cancel(ctx, handoff)).unwrap();
        assert!(said.contains("Cancelled hand-off #1"), "{said}");
        assert_eq!(state(&history, handoff), "stopped");
        assert_eq!(count(&history, "SELECT count(*) FROM bot_work WHERE state='open'"), 0);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND state='deferred' AND text LIKE '%You were working%'"), 0, "it is not given back");
        let typed = deliver(&history, T0 + 4_000, &set);
        assert!(typed.iter().any(|(bot, cause, text)| bot == "jarvis-id" && cause == "outcome" && text.contains("The person cancelled hand-off #1")), "{typed:?}");
        assert!(typed.iter().any(|(bot, _, text)| bot == "infra-id" && text.contains("The person cancelled hand-off #1")), "{typed:?}");
        assert!(testing::at(&history, T0 + 5_000, &set, |ctx| cancel(ctx, handoff)).is_err());
        // An explicit end by the person (the bot's Stop exchanges) still ends everything at once.
        let again = sent(&history, T0 + 6_000, &set, "Jarvis", Kind::Handoff, "Infra", "Try again.").unwrap();
        deliver(&history, T0 + 6_000, &set);
        assert_eq!(testing::at(&history, T0 + 7_000, &set, |ctx| stop(ctx, &infra, Why::Person)), 1);
        assert_eq!(state(&history, again), "stopped");
    }

    #[test]
    fn a_message_that_cannot_be_typed_ends_as_not_answered_with_the_reason() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let ask = sent(
            &history,
            T0,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "Which port?",
        )
        .unwrap();
        // Its agent never came up: after the time a message may wait, it is given up.
        assert_eq!(testing::at(&history, T0 + 599_000, &set, give_up), 0);
        assert_eq!(testing::at(&history, T0 + 600_000, &set, give_up), 1);
        assert_eq!(state(&history, ask), "expired");
        let typed = deliver(&history, T0 + 601_000, &set);
        assert!(typed[0].0 == "jarvis-id" && typed[0].2.contains("Your ask #1 did not reach Infra: its agent could not be reached within 10 minutes."));
        // A tell that cannot be typed leaves a line for the person in both chats.
        let tell = sent(
            &history,
            T0 + 700_000,
            &set,
            "Jarvis",
            Kind::Tell,
            "Infra",
            "FYI",
        )
        .unwrap();
        // Once six hours old, a tell goes on its own.
        let outbox: i64 = history
            .db()
            .unwrap()
            .query_row(
                "UPDATE bot_outbox SET state='pending' WHERE message=?1 RETURNING id",
                [tell],
                |row| row.get(0),
            )
            .unwrap();
        testing::at(&history, T0 + 701_000, &set, |ctx| {
            untyped(ctx, outbox, "its agent could not be started.")
        });
        for bot in ["Jarvis", "Infra"] {
            let last = lines(&history, bot).pop().unwrap();
            assert_eq!(last.1.as_deref(), Some("undelivered"));
            assert!(
                last.2.contains(
                    "Jarvis's tell #2 did not reach Infra: its agent could not be started."
                )
            );
        }
        // Failing once is final: the same row is not failed twice.
        testing::at(&history, T0 + 702_000, &set, |ctx| {
            untyped(ctx, outbox, "again")
        });
        assert_eq!(
            lines(&history, "Infra")
                .iter()
                .filter(|line| line.1.as_deref() == Some("undelivered"))
                .count(),
            1
        );
    }

    /// Types what waits for `bot` as a task of its session, and gives the journal row. A deferred row is typed
    /// as if it went alone, after anything pending.
    fn type_into(
        history: &History,
        name: &str,
        key: &str,
        address: &str,
        now: i64,
        set: &Settings,
    ) -> i64 {
        let bot = testing::bot(history, name);
        let terminal: crate::core::Terminal = serde_json::from_value(serde_json::json!({
            "address":address,"name":bot.agent_name,"state":"live","status":null,"template":"fixture",
            "created_ms":42,"exit_code":null,"reason":null,"first_message":null,
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        })).unwrap();
        let (outbox, text): (i64, String) = history.db().unwrap().query_row(
            "SELECT id,text FROM bot_outbox WHERE bot=?1 AND state IN ('pending','deferred') ORDER BY state='deferred',id LIMIT 1", [&bot.id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        let (task, _) = history
            .start_task("core", &terminal, &text, None, false, &[])
            .unwrap();
        history
            .finish(task, crate::history::State::Sent, None, None)
            .unwrap();
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE bot_outbox SET task=?1 WHERE id=?2",
                params![task, outbox],
            )
            .unwrap();
        testing::at(history, now, set, |ctx| typed(ctx, outbox));
        task
    }

    fn replied(
        history: &History,
        name: &str,
        key: &str,
        text: &str,
        now: i64,
        set: &Settings,
    ) -> i64 {
        assert!(crate::history::publish_reply(history.file(), key, "Agent", text, None).unwrap());
        let reply: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT max(id) FROM journal WHERE kind='reply'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let bot = testing::bot(history, name);
        testing::at(history, now, set, |ctx| {
            on_reply(ctx, &bot, key, reply, text)
        });
        reply
    }

    #[test]
    fn a_document_review_reply_cannot_delegate_a_file_change() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Legal", "Infra"]);
        let key = testing::session(&history, "Legal", "t7");
        history.db().unwrap().execute("UPDATE journal SET document_read_only=1 WHERE launch_key=?1", [&key]).unwrap();
        let text = "Reviewed.\n```swarmhub\n{\"op\":\"message_bot\",\"kind\":\"handoff\",\"to\":\"Infra\",\"message\":\"Update the contract file.\"}\n```";
        assert_eq!(blocks::blocks(text).len(), 1);
        replied(&history, "Legal", &key, text, T0, &Settings::default());
        let count: i64 = history.db().unwrap().query_row("SELECT COUNT(*) FROM bot_messages", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn a_turn_the_workspace_started_ends_in_the_bots_history_and_a_turn_of_the_person_does_not() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let (jarvis, infra) = (
            testing::session(&history, "Jarvis", "t7"),
            testing::session(&history, "Infra", "t8"),
        );
        // The person's own turn: the app follows it, so nothing is added.
        replied(&history, "Jarvis", &jarvis, "Hello, person.", T0, &set);
        replied(&history, "Infra", &infra, "Hello, person.", T0, &set);
        assert!(lines(&history, "Jarvis").is_empty() && lines(&history, "Infra").is_empty());

        // A tell is typed into Infra; what Infra says then is in its chat, unread, without an alert.
        sent(
            &history,
            T0,
            &set,
            "Jarvis",
            Kind::Tell,
            "Infra",
            "Standup moved.",
        )
        .unwrap();
        type_into(&history, "Infra", &infra, "t8", T0 + 1_000, &set);
        let reply = replied(
            &history,
            "Infra",
            &infra,
            "Noted: standup moved.",
            T0 + 2_000,
            &set,
        );
        let db = history.db().unwrap();
        let said = entries(
            &db,
            &Lines {
                bot: Some("infra-id"),
                kind: Some("said"),
                after: Some(0),
                limit: 5,
                ..Lines::default()
            },
        )
        .unwrap();
        assert_eq!(said.len(), 1);
        assert_eq!(
            (
                said[0].text.as_str(),
                said[0].code.as_deref(),
                said[0].journal
            ),
            ("Noted: standup moved.", Some("tell"), Some(reply))
        );
        assert!(said[0].unread && !said[0].notify);
        drop(db);
        assert_eq!(
            count(&history, "SELECT count(*) FROM bot_messages"),
            1,
            "a tell is not answered by a reply"
        );
        assert_eq!(
            count(
                &history,
                "SELECT count(*) FROM bot_outbox WHERE outcome='replied'"
            ),
            1
        );

        // An ask that the bot answers in its own chat, without the command: the words are not taken for the
        // answer (they could as well be "I will look into it"). The bot is reminded, once.
        let ask = sent(
            &history,
            T0 + 10_000,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "Which port?",
        )
        .unwrap();
        type_into(&history, "Infra", &infra, "t8", T0 + 11_000, &set);
        replied(&history, "Infra", &infra, "It is 5432.", T0 + 12_000, &set);
        assert_eq!(state(&history, ask), "open");
        assert_eq!(
            lines(&history, "Infra")
                .iter()
                .filter(|line| line.0 == "said")
                .count(),
            2
        );
        let reminder: (String, String) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT cause,text FROM bot_outbox WHERE bot='infra-id' AND state='pending'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(reminder.0, "notice");
        assert!(
            reminder.1.starts_with(
                "[From SwarmHub] Your turn ended, and the ask #2 from Jarvis is still open"
            ),
            "{}",
            reminder.1
        );
        assert!(
            reminder.1.contains("swarmhub-herdr bot reply 2") && reminder.1.contains("9 minutes")
        );
        // In the reminder's turn it only talks again: it is not reminded a second time. Then it sends the answer.
        type_into(&history, "Infra", &infra, "t8", T0 + 13_000, &set);
        replied(
            &history,
            "Infra",
            &infra,
            "Right, one moment.",
            T0 + 13_500,
            &set,
        );
        assert_eq!(
            count(
                &history,
                "SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND cause='notice'"
            ),
            1
        );
        closed(
            &history,
            T0 + 14_000,
            &set,
            "Infra",
            ask,
            Closing::Reply("It is 5432."),
        )
        .unwrap();
        assert_eq!(state(&history, ask), "answered");
        // The answer reaches Jarvis; what Jarvis then says is news for the person.
        type_into(&history, "Jarvis", &jarvis, "t7", T0 + 13_000, &set);
        replied(
            &history,
            "Jarvis",
            &jarvis,
            "Infra says the port is 5432.",
            T0 + 14_000,
            &set,
        );
        let db = history.db().unwrap();
        let said = entries(
            &db,
            &Lines {
                bot: Some("jarvis-id"),
                kind: Some("said"),
                after: Some(0),
                limit: 5,
                ..Lines::default()
            },
        )
        .unwrap();
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].code.as_deref(), Some("outcome"));
        assert!(said[0].unread && said[0].notify);
        drop(db);

        // An ask that was answered with the command: the reply of that turn is what the bot said, not an answer.
        let ask = sent(
            &history,
            T0 + 20_000,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "And the host?",
        )
        .unwrap();
        type_into(&history, "Infra", &infra, "t8", T0 + 21_000, &set);
        closed(
            &history,
            T0 + 22_000,
            &set,
            "Infra",
            ask,
            Closing::Reply("db.internal"),
        )
        .unwrap();
        replied(
            &history,
            "Infra",
            &infra,
            "I answered Jarvis.",
            T0 + 23_000,
            &set,
        );
        assert_eq!(
            count(
                &history,
                &format!("SELECT count(*) FROM bot_messages WHERE about={ask}")
            ),
            1
        );
        assert_eq!(
            lines(&history, "Infra")
                .iter()
                .filter(|line| line.0 == "said")
                .count(),
            4
        );
        assert_eq!(
            count(
                &history,
                "SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND cause='notice'"
            ),
            1,
            "answered with the command: no reminder"
        );

        // A bot that asks back first has not answered, and needs no reminder: it wrote to a bot.
        type_into(&history, "Jarvis", &jarvis, "t7", T0 + 24_000, &set);
        replied(
            &history,
            "Jarvis",
            &jarvis,
            "Got the host.",
            T0 + 24_500,
            &set,
        );
        let ask = sent(
            &history,
            T0 + 30_000,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "Deploy now?",
        )
        .unwrap();
        let task = type_into(&history, "Infra", &infra, "t8", T0 + 31_000, &set);
        let infra_bot = testing::bot(&history, "Infra");
        testing::at(&history, T0 + 32_000, &set, |ctx| {
            send(
                ctx,
                &infra_bot,
                Some(task),
                Kind::Ask,
                "Jarvis",
                "Which version?",
                "command",
            )
        })
        .unwrap();
        replied(
            &history,
            "Infra",
            &infra,
            "I asked Jarvis which version.",
            T0 + 33_000,
            &set,
        );
        assert_eq!(state(&history, ask), "open");
        // Its question belongs to the same piece of work.
        assert_eq!(
            count(
                &history,
                &format!("SELECT count(DISTINCT work) FROM bot_messages WHERE id>={ask}")
            ),
            1
        );

        // A turn the person wrote into is theirs: nothing is taken from it.
        let ask = sent(
            &history,
            T0 + 40_000,
            &set,
            "Infra",
            Kind::Ask,
            "Jarvis",
            "Are you there?",
        )
        .unwrap();
        type_into(&history, "Jarvis", &jarvis, "t7", T0 + 41_000, &set);
        let terminal: crate::core::Terminal = serde_json::from_value(serde_json::json!({
            "address":"t7","name":"jarvis-jarvis","state":"live","status":null,"template":"fixture","created_ms":42,
            "exit_code":null,"reason":null,"first_message":null,"labels":{"swarmhub.workspace":"agent","swarmhub.launch":jarvis}
        })).unwrap();
        let (own, _) = history
            .start_task("core", &terminal, "The person steers.", None, false, &[])
            .unwrap();
        history
            .finish(own, crate::history::State::Sent, None, None)
            .unwrap();
        let before = lines(&history, "Jarvis").len();
        replied(
            &history,
            "Jarvis",
            &jarvis,
            "Answering you both.",
            T0 + 42_000,
            &set,
        );
        assert_eq!(state(&history, ask), "open");
        assert_eq!(lines(&history, "Jarvis").len(), before);
    }

    #[test]
    fn a_reply_after_something_the_workspace_typed_is_the_bot_speaking_and_a_stop_closes_what_came_before()
     {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let (jarvis, infra) = (
            testing::session(&history, "Jarvis", "t7"),
            testing::session(&history, "Infra", "t8"),
        );
        // The person's message to Jarvis has no reply yet when Infra's ask is typed into the same turn.
        let ask = sent(
            &history,
            T0,
            &set,
            "Infra",
            Kind::Ask,
            "Jarvis",
            "Which port?",
        )
        .unwrap();
        type_into(&history, "Jarvis", &jarvis, "t7", T0 + 1_000, &set);
        let reply = replied(
            &history,
            "Jarvis",
            &jarvis,
            "Hello, and the port is 5432.",
            T0 + 2_000,
            &set,
        );
        // The workspace typed last, so the words are in the bot's history, with the reply's row: an app that
        // followed the person's turn has the same row and shows it once. They are not taken for the answer.
        let db = history.db().unwrap();
        let said = entries(
            &db,
            &Lines {
                bot: Some("jarvis-id"),
                kind: Some("said"),
                after: Some(0),
                limit: 5,
                ..Lines::default()
            },
        )
        .unwrap();
        assert_eq!(said.len(), 1);
        assert_eq!(
            (said[0].journal, said[0].code.as_deref()),
            (Some(reply), Some("ask"))
        );
        drop(db);
        assert_eq!(state(&history, ask), "open");

        // Infra's first message of the person was never answered: the person stopped it. What is typed after
        // the stop starts a turn of its own, in which an ask left open is noticed again.
        let infra_bot = testing::bot(&history, "Infra");
        let ask = sent(
            &history,
            T0 + 10_000,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "Which host?",
        )
        .unwrap();
        type_into(&history, "Infra", &infra, "t8", T0 + 11_000, &set);
        testing::at(&history, T0 + 12_000, &set, |ctx| floor(ctx, &infra));
        assert_eq!(
            testing::at(&history, T0 + 12_000, &set, |ctx| stop(
                ctx,
                &infra_bot,
                Why::Person
            )),
            2
        );
        assert_eq!(state(&history, ask), "stopped");
        let ask = sent(
            &history,
            T0 + 20_000,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "Which host, again?",
        )
        .unwrap();
        // The stop notes for Jarvis come first in its outbox; Infra's is the new ask.
        type_into(&history, "Infra", &infra, "t8", T0 + 21_000, &set);
        replied(&history, "Infra", &infra, "db.internal", T0 + 22_000, &set);
        assert_eq!(state(&history, ask), "open");
        assert_eq!(
            count(
                &history,
                &format!(
                    "SELECT count(*) FROM bot_outbox WHERE bot='infra-id' AND cause='notice' AND message={ask}"
                )
            ),
            1
        );
    }

    #[test]
    fn blocks_in_a_reply_are_passed_on_as_messages_and_a_refusal_is_told_once() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let set = Settings::default();
        let (jarvis, infra) = (
            testing::session(&history, "Jarvis", "t7"),
            testing::session(&history, "Infra", "t8"),
        );
        replied(&history, "Infra", &infra, "Hello, person.", T0, &set);
        // An agent that still writes the block the app taught it, in a turn of the person.
        let reply = "I will ask Infra.\n```swarmhub\n{\"op\":\"message_bot\",\"to\":\"Infra\",\"message\":\"Which port?\"}\n```";
        replied(&history, "Jarvis", &jarvis, reply, T0, &set);
        let ask: (i64, String, String, String) = history
            .db()
            .unwrap()
            .query_row("SELECT id,kind,via,text FROM bot_messages", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap();
        assert_eq!(
            (ask.1.as_str(), ask.2.as_str(), ask.3.as_str()),
            ("ask", "block", "Which port?")
        );
        assert_eq!(
            lines(&history, "Jarvis").len(),
            1,
            "the person's turn itself is not copied"
        );
        // Infra answers in words and writes to Jarvis with a block of its own.
        type_into(&history, "Infra", &infra, "t8", T0 + 1_000, &set);
        replied(
            &history,
            "Infra",
            &infra,
            "5432.\n```swarmhub\n{\"op\":\"message_bot\",\"to\":\"Jarvis\",\"kind\":\"tell\",\"message\":\"Also: TLS only.\"}\n```",
            T0 + 2_000,
            &set,
        );
        // The ask stays open, and since Infra wrote to a bot in that turn it needs no reminder.
        assert_eq!(state(&history, ask.0), "open");
        assert_eq!(
            count(
                &history,
                "SELECT count(*) FROM bot_outbox WHERE cause='notice'"
            ),
            0
        );
        assert_eq!(
            count(
                &history,
                "SELECT count(*) FROM bot_messages WHERE kind='tell' AND via='block'"
            ),
            1
        );

        // A block that cannot be sent: the bot is told once, and a second failure only leaves a line.
        type_into(&history, "Jarvis", &jarvis, "t7", T0 + 3_000, &set);
        let nobody =
            "```swarmhub\n{\"op\":\"message_bot\",\"to\":\"Nobody\",\"message\":\"Hi\"}\n```";
        replied(&history, "Jarvis", &jarvis, nobody, T0 + 4_000, &set);
        let told: (i64, String, String) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT id,cause,text FROM bot_outbox WHERE bot='jarvis-id' AND state='deferred'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(told.1, "notice");
        assert!(told.2.starts_with(
            "[From SwarmHub] Your message to \"Nobody\" was not sent. No bot named \"Nobody\""
        ));
        type_into(&history, "Jarvis", &jarvis, "t7", T0 + 5_000, &set);
        replied(&history, "Jarvis", &jarvis, nobody, T0 + 6_000, &set);
        assert_eq!(
            count(
                &history,
                "SELECT count(*) FROM bot_outbox WHERE bot='jarvis-id' AND state IN ('pending','deferred')"
            ),
            0
        );
        assert_eq!(
            lines(&history, "Jarvis")
                .iter()
                .filter(|line| line.1.as_deref() == Some("not_sent"))
                .count(),
            2
        );

        // A request for a new bot goes to the main bot as an ask.
        replied(
            &history,
            "Infra",
            &infra,
            "```swarmhub\n{\"op\":\"request_bot\",\"name\":\"Research\",\"purpose\":\"Reads papers.\"}\n```",
            T0 + 7_000,
            &set,
        );
        let asked: String = history.db().unwrap().query_row(
            "SELECT text FROM bot_messages WHERE receiver='jarvis-id' AND kind='ask' ORDER BY id DESC LIMIT 1", [], |row| row.get(0)).unwrap();
        assert!(
            asked
                .starts_with("Infra asks for a new bot named \"Research\". Purpose: Reads papers.")
        );
    }

    #[test]
    fn bot_list_names_the_others_and_what_is_open() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Shop"]);
        let set = Settings::default();
        let ask = sent(
            &history,
            T0,
            &set,
            "Jarvis",
            Kind::Ask,
            "Infra",
            "Which port?",
        )
        .unwrap();
        deliver(&history, T0, &set);
        let handoff = sent(
            &history,
            T0,
            &set,
            "Shop",
            Kind::Handoff,
            "Infra",
            "Refund order 7.",
        )
        .unwrap();
        closed(&history, T0, &set, "Infra", handoff, Closing::Accept).unwrap();
        let infra = testing::bot(&history, "Infra");
        let text = testing::at(&history, T0 + 60_000, &set, |ctx| list_text(ctx, &infra));
        assert!(text.contains("\"Jarvis\" (the main bot)") && text.contains("\"Shop\""));
        assert!(text.contains(&format!("Waiting for you: ask #{ask} from Jarvis, 9 minutes left. Answer: swarmhub-herdr bot reply {ask}")));
        assert!(text.contains(&format!("Yours: the work of hand-off #{handoff} from Shop")));
        let jarvis = testing::bot(&history, "Jarvis");
        let text = testing::at(&history, T0 + 60_000, &set, |ctx| list_text(ctx, &jarvis));
        assert!(text.contains(&format!(
            "You wait for Infra: ask #{ask} (open, 9 minutes left)"
        )));
        assert_eq!(
            exchanges(&history.db().unwrap(), "infra-id", true)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            exchanges(&history.db().unwrap(), "jarvis-id", false)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn message_view_marks_whether_each_exchange_wakes_the_bot() {
        use crate::bots::cli::TellOptions;

        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Shop"]);
        let set = Settings::default();

        // 1. Ask + reply: both wake their receiver.
        let ask = sent(&history, T0, &set, "Jarvis", Kind::Ask, "Infra", "Which port?").unwrap();
        closed(&history, T0 + 1_000, &set, "Infra", ask, Closing::Reply("8080.")).unwrap();

        // 2. Hand-off + accept: hand-off wakes Infra, accept does NOT wake Jarvis.
        let handoff_accept = sent(&history, T0 + 2_000, &set, "Jarvis", Kind::Handoff, "Infra", "Restart nginx.").unwrap();
        closed(&history, T0 + 3_000, &set, "Infra", handoff_accept, Closing::Accept).unwrap();

        // 3. Hand-off + decline (from Shop to Infra): hand-off wakes Infra, decline wakes Shop.
        let handoff_decline = sent(&history, T0 + 4_000, &set, "Shop", Kind::Handoff, "Infra", "Refund order 9.").unwrap();
        closed(&history, T0 + 5_000, &set, "Infra", handoff_decline, Closing::Decline("Order already shipped.")).unwrap();

        // 4. Quiet tell (default): deferred, does NOT wake Infra.
        let quiet_tell = sent(&history, T0 + 6_000, &set, "Jarvis", Kind::Tell, "Infra", "Deploy finished.").unwrap();

        // 5. Alert tell: immediate, wakes Infra.
        let jarvis = testing::bot(&history, "Jarvis");
        let alert_tell = testing::at(&history, T0 + 7_000, &set, |ctx| {
            send_with_options(
                ctx,
                &jarvis,
                None,
                Kind::Tell,
                "Infra",
                "Disk at 99%.",
                "cli",
                &TellOptions { alert: true, ..Default::default() },
            )
        })
        .unwrap()
        .id;

        let infra_id = testing::bot(&history, "Infra").id;
        let db = history.db().unwrap();
        let all_entries = entries(&db, &Lines { limit: 100, ..Lines::default() }).unwrap();
        let wakes_in_history = |msg_id: i64| -> bool {
            let view = all_entries
                .iter()
                .filter_map(|e| e.message.as_ref())
                .find(|m| m.id == msg_id)
                .expect("message should appear in history");
            let json = serde_json::to_value(view).unwrap();
            assert_eq!(json["wakes"].as_bool(), Some(view.wakes));
            view.wakes
        };

        let reply_id: i64 = db
            .query_row("SELECT id FROM bot_messages WHERE about=?1 AND kind='reply'", [ask], |r| r.get(0))
            .unwrap();
        let accept_id: i64 = db
            .query_row("SELECT id FROM bot_messages WHERE about=?1 AND kind='accept'", [handoff_accept], |r| r.get(0))
            .unwrap();
        let decline_id: i64 = db
            .query_row("SELECT id FROM bot_messages WHERE about=?1 AND kind='decline'", [handoff_decline], |r| r.get(0))
            .unwrap();

        assert!(wakes_in_history(ask), "ask should wake receiver");
        assert!(wakes_in_history(reply_id), "reply should wake receiver");
        assert!(wakes_in_history(handoff_accept), "handoff should wake receiver");
        assert!(!wakes_in_history(accept_id), "accept should not wake receiver");
        assert!(wakes_in_history(handoff_decline), "handoff should wake receiver");
        assert!(wakes_in_history(decline_id), "decline should wake receiver");
        assert!(!wakes_in_history(quiet_tell), "quiet tell should not wake receiver");
        assert!(wakes_in_history(alert_tell), "alert tell should wake receiver");

        // Also check /exchanges view for Infra: ask, handoff, alert tell wake; quiet tell does not.
        let infra_exchanges = exchanges(&db, &infra_id, false).unwrap();
        let exchange_wakes = |msg_id: i64| -> bool {
            infra_exchanges.iter().find(|m| m.id == msg_id).expect("exchange present").wakes
        };
        assert!(exchange_wakes(ask));
        assert!(exchange_wakes(handoff_accept));
        assert!(!exchange_wakes(quiet_tell));
        assert!(exchange_wakes(alert_tell));

        // Even after a quiet tell rides with another task, it still did not wake the bot.
        let quiet_outbox: i64 = db
            .query_row("SELECT id FROM bot_outbox WHERE message=?1", [quiet_tell], |r| r.get(0))
            .unwrap();
        let task: i64 = db
            .query_row(
                "INSERT INTO journal (core_id,agent,address,created_ms,kind,state,text,at_ms) VALUES ('c','Infra','a',1,'task','sent','hi',1) RETURNING id",
                [],
                |r| r.get(0),
            )
            .unwrap();
        drop(db);
        testing::at(&history, T0 + 8_000, &set, |ctx| rode(ctx, &[quiet_outbox], None, task));
        let db = history.db().unwrap();
        let rode_view = exchanges(&db, &infra_id, false)
            .unwrap()
            .into_iter()
            .find(|m| m.id == quiet_tell)
            .unwrap();
        assert!(!rode_view.wakes, "quiet tell that rode on another task still does not wake");
    }

    /// Regression for Comms #3399: after Comms answers Accounter's ask (#3390) or receives a steered
    /// direct message from the person, a new hand-off by Comms must start fresh Comms-owned work rather
    /// than inheriting Accounter's stale `bot_work` and failing with "Accounter owns it".
    #[test]
    fn answered_foreign_ask_or_person_steer_never_inherits_stale_work_ownership() {
        let (_scratch, history) = testing::journal(&["Accounter", "Comms", "Infra"]);
        let set = Settings::default();
        let accounter_key = testing::session(&history, "Accounter", "t1");
        let comms_key = testing::session(&history, "Comms", "t2");
        let accounter = testing::bot(&history, "Accounter");
        let comms = testing::bot(&history, "Comms");

        // 1. Accounter sends an ask to Comms (like #3390), delivered as a task in Comms's session.
        let accounter_task = newest_task(&history.db().unwrap(), &accounter_key, None).unwrap();
        let ask = testing::at(&history, T0, &set, |ctx| {
            send(ctx, &accounter, accounter_task, Kind::Ask, "Comms", "Check invoice status?", "command")
        })
        .unwrap()
        .id;
        let ask_work = message(&history.db().unwrap(), ask).unwrap().unwrap().work;
        let comms_terminal: crate::core::Terminal = serde_json::from_value(serde_json::json!({
            "address": "t2",
            "name": comms.agent_name,
            "state": "live",
            "status": null,
            "template": "fixture",
            "created_ms": 42,
            "exit_code": null,
            "reason": null,
            "first_message": null,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": comms_key}
        }))
        .unwrap();
        let (ask_task, _) = history
            .start_task("core", &comms_terminal, "Accounter's ask", None, false, &[])
            .unwrap();
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE bot_outbox SET task=?1,state='typed' WHERE message=?2",
                params![ask_task, ask],
            )
            .unwrap();

        // While the ask is still open and unsteered, a sub-ask by Comms still joins Accounter's work.
        let sub_ask = testing::at(&history, T0 + 1_000, &set, |ctx| {
            send(ctx, &comms, Some(ask_task), Kind::Ask, "Infra", "Need logs for invoice?", "command")
        })
        .unwrap()
        .id;
        assert_eq!(message(&history.db().unwrap(), sub_ask).unwrap().unwrap().work, ask_work);

        // 2. Comms answers Accounter's ask (#3390).
        closed(&history, T0 + 2_000, &set, "Comms", ask, Closing::Reply("All settled.")).unwrap();
        assert_eq!(state(&history, ask), "answered");

        // 3. Even before a new journal task row exists (e.g., steered direct message), Comms hands off
        //    fresh work to Infra. Must NOT fail with "Accounter owns it" and must create Comms-owned work.
        let task_now = newest_task(&history.db().unwrap(), &comms_key, None).unwrap();
        assert_eq!(task_now, Some(ask_task));
        let handoff = testing::at(&history, T0 + 3_000, &set, |ctx| {
            send(ctx, &comms, task_now, Kind::Handoff, "Infra", "Deploy hotfix.", "command")
        })
        .expect("fresh hand-off after answered foreign ask must succeed")
        .id;
        let handoff_msg = message(&history.db().unwrap(), handoff).unwrap().unwrap();
        assert_ne!(handoff_msg.work, ask_work, "must not inherit Accounter's stale work");
        let (owner, origin): (String, String) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT owner, origin FROM bot_work WHERE id=?1",
                [handoff_msg.work],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(owner, comms.id);
        assert_eq!(origin, "person");

        // 4. Even while a second foreign ask is STILL OPEN, a person steer breaks inheritance so Comms
        //    starts fresh person-owned work instead of inheriting Accounter's open work.
        let ask2 = testing::at(&history, T0 + 4_000, &set, |ctx| {
            send(ctx, &accounter, accounter_task, Kind::Ask, "Comms", "Another question?", "command")
        })
        .unwrap()
        .id;
        let ask2_work = message(&history.db().unwrap(), ask2).unwrap().unwrap().work;
        let (ask2_task, _) = history
            .start_task("core", &comms_terminal, "Accounter's second ask", None, false, &[])
            .unwrap();
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE bot_outbox SET task=?1,state='typed' WHERE message=?2",
                params![ask2_task, ask2],
            )
            .unwrap();
        note_person_steer(&history.db().unwrap(), &comms_key).unwrap();
        let steered_handoff = testing::at(&history, T0 + 5_000, &set, |ctx| {
            send(ctx, &comms, Some(ask2_task), Kind::Handoff, "Infra", "Person steered task.", "command")
        })
        .expect("steered direct message must start fresh person-owned work")
        .id;
        let steered_work = message(&history.db().unwrap(), steered_handoff).unwrap().unwrap().work;
        assert_ne!(steered_work, ask2_work);
        let steered_owner: String = history
            .db()
            .unwrap()
            .query_row("SELECT owner FROM bot_work WHERE id=?1", [steered_work], |r| r.get(0))
            .unwrap();
        assert_eq!(steered_owner, comms.id);
    }

    #[test]
    fn refresh_pending_caps_repeated_session_rotations() {
        let (_scratch, history) = testing::journal(&["Alpha", "Beta"]);
        let set = Settings::default();
        let alpha_key = testing::session(&history, "Alpha", "t1");
        let alpha = testing::bot(&history, "Alpha");
        let beta = testing::bot(&history, "Beta");
        let alpha_task = newest_task(&history.db().unwrap(), &alpha_key, None).unwrap();

        // Non-held pending outbox row (an ask to Beta).
        let ask = testing::at(&history, T0, &set, |ctx| {
            send(ctx, &alpha, alpha_task, Kind::Ask, "Beta", "Please check", "command")
        })
        .unwrap()
        .id;
        let outbox_id: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT id FROM bot_outbox WHERE message=?1", [ask], |r| r.get(0))
            .unwrap();

        // Within the 2-hour cap, session replacement extends give_up_ms cleanly.
        let t_mid = T0 + 30 * 60 * 1_000;
        testing::at(&history, t_mid, &set, |ctx| {
            refresh_pending_on_session_replace(ctx, &beta.id)
        });
        let mid_give_up: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?1", [outbox_id], |r| r.get(0))
            .unwrap();
        assert_eq!(mid_give_up, t_mid + seconds(set.deliver_seconds));

        // Repeated session replacements past 2 hours cannot extend non-held rows beyond created_ms + 2h.
        let t_late = T0 + SESSION_REPLACE_CAP_MS + 60 * 60 * 1_000;
        testing::at(&history, t_late, &set, |ctx| {
            refresh_pending_on_session_replace(ctx, &beta.id)
        });
        let capped_give_up: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?1", [outbox_id], |r| r.get(0))
            .unwrap();
        assert_eq!(capped_give_up, T0 + SESSION_REPLACE_CAP_MS);

        // A held outcome row uses HOLD_MS as its cap instead of 2 hours, and is still bounded by HOLD_MS.
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO bot_state(key,value) VALUES('held_outcome:'||?1,?2)",
                params![outbox_id, (T0 + HOLD_MS).to_string()],
            )
            .unwrap();
        testing::at(&history, t_late, &set, |ctx| {
            refresh_pending_on_session_replace(ctx, &beta.id)
        });
        let held_give_up: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?1", [outbox_id], |r| r.get(0))
            .unwrap();
        assert_eq!(held_give_up, t_late + seconds(set.deliver_seconds));

        let t_way_late = T0 + HOLD_MS + 60 * 60 * 1_000;
        testing::at(&history, t_way_late, &set, |ctx| {
            refresh_pending_on_session_replace(ctx, &beta.id)
        });
        let held_capped: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?1", [outbox_id], |r| r.get(0))
            .unwrap();
        assert_eq!(held_capped, T0 + HOLD_MS);
    }

    #[test]
    fn wake_grace_enforces_positive_minimum_and_never_expires_at_zero_seconds() {
        let (_scratch, history) = testing::journal(&["Alpha", "Admin"]);
        let set = Settings::default();
        let ask = sent(&history, T0, &set, "Alpha", Kind::Ask, "Admin", "Check billing").unwrap();
        let outbox_id: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT id FROM bot_outbox WHERE message=?1", [ask], |r| r.get(0))
            .unwrap();

        // Simulate a wake where give_up_ms is already at wake_ms (0 seconds left).
        let wake_at = T0 + 3 * 60 * 60 * 1_000;
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT OR REPLACE INTO bot_outbox_wake(outbox, wake_ms) VALUES(?1, ?2)",
                params![outbox_id, wake_at],
            )
            .unwrap();
            db.execute(
                "UPDATE bot_outbox SET give_up_ms=?2 WHERE id=?1",
                params![outbox_id, wake_at],
            )
            .unwrap();
        }
        // give_up right after wake must NOT expire with "0 seconds after wake": it grants >= 120s grace.
        assert_eq!(testing::at(&history, wake_at, &set, give_up), 0);
        let (state, give_up_ms): (String, i64) = history
            .db()
            .unwrap()
            .query_row("SELECT state, give_up_ms FROM bot_outbox WHERE id=?1", [outbox_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(state, "pending");
        assert_eq!(give_up_ms, wake_at + MIN_WAKE_GRACE_MS);

        // Still pending just before 120s grace elapses.
        assert_eq!(testing::at(&history, wake_at + MIN_WAKE_GRACE_MS - 1, &set, give_up), 0);
        // Once the full 120s grace elapses, it expires cleanly with "2 minutes after wake" (never 0 seconds).
        assert_eq!(testing::at(&history, wake_at + MIN_WAKE_GRACE_MS, &set, give_up), 1);
        let (final_state, detail): (String, String) = history
            .db()
            .unwrap()
            .query_row("SELECT state, detail FROM bot_outbox WHERE id=?1", [outbox_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(final_state, "failed");
        assert_eq!(detail, "its agent could not be reached within 2 minutes after wake.");

        // Clear Alpha's outcome notice from ask1 before testing sleep-wake + session replacement on ask2.
        deliver(&history, wake_at + MIN_WAKE_GRACE_MS + 1_000, &set);

        // Also verify sleep-wake followed by session replacement after >2h never shrinks give_up_ms into the past.
        let ask2 = sent(&history, T0, &set, "Alpha", Kind::Ask, "Admin", "Second check").unwrap();
        let outbox2: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT id FROM bot_outbox WHERE message=?1", [ask2], |r| r.get(0))
            .unwrap();
        let admin = testing::bot(&history, "Admin");
        testing::set_sleeping(&history.db().unwrap(), &admin, true, T0 + 1_000).unwrap();
        let woke_late = T0 + 5 * 60 * 60 * 1_000;
        testing::set_sleeping(&history.db().unwrap(), &admin, false, woke_late).unwrap();
        testing::at(&history, woke_late + 1_000, &set, |ctx| {
            refresh_pending_on_session_replace(ctx, &admin.id)
        });
        let preserved_give_up: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?1", [outbox2], |r| r.get(0))
            .unwrap();
        assert!(preserved_give_up >= woke_late + seconds(set.deliver_seconds));
        assert_eq!(testing::at(&history, woke_late + 2_000, &set, give_up), 0);
        let state2: String = history
            .db()
            .unwrap()
            .query_row("SELECT state FROM bot_outbox WHERE id=?1", [outbox2], |r| r.get(0))
            .unwrap();
        assert_eq!(state2, "pending");
    }

    #[test]
    fn sleeping_bot_skips_and_auto_drops_non_urgent_notices_without_dropping_outcomes() {
        let (_scratch, history) = testing::journal(&["Sender", "Sleeper"]);
        let set = Settings::default();
        let sleeper = testing::bot(&history, "Sleeper");

        // Pre-existing note, checkin, tell, and outcome before going to sleep.
        let tell_msg = sent(&history, T0, &set, "Sender", Kind::Tell, "Sleeper", "Routine FYI").unwrap();
        let (note_id, checkin_id, outcome_id) = testing::at(&history, T0, &set, |ctx| -> rusqlite::Result<(i64, i64, i64)> {
            let n = post(ctx, Post { bot: &sleeper.id, text: "Background note", cause: "note", ..Default::default() })?;
            let c = post(ctx, Post { bot: &sleeper.id, text: "Check-in", cause: "checkin", ..Default::default() })?;
            let o = post(ctx, Post { bot: &sleeper.id, text: "Helper finished", cause: "outcome", ..Default::default() })?;
            Ok((n, c, o))
        });

        // Bot goes to sleep; give_up auto-drops non-urgent note/checkin/tell rows while preserving outcome.
        testing::set_sleeping(&history.db().unwrap(), &sleeper, true, T0 + 1_000).unwrap();
        let dropped = testing::at(&history, T0 + 2_000, &set, give_up);
        assert!(dropped >= 3, "expected note, checkin, tell to be dropped, got {dropped}");

        let state_of = |id: i64| -> String {
            history
                .db()
                .unwrap()
                .query_row("SELECT state FROM bot_outbox WHERE id=?1", [id], |r| r.get(0))
                .unwrap()
        };
        let tell_outbox: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT id FROM bot_outbox WHERE message=?1", [tell_msg], |r| r.get(0))
            .unwrap();
        assert_eq!(state_of(note_id), "dropped");
        assert_eq!(state_of(checkin_id), "dropped");
        assert_eq!(state_of(tell_outbox), "dropped");
        assert_eq!(state_of(outcome_id), "pending");

        // Posting a new non-urgent notice while sleeping is immediately skipped as dropped.
        let skipped_note = testing::at(&history, T0 + 3_000, &set, |ctx| {
            post(ctx, Post { bot: &sleeper.id, text: "Another note while sleeping", cause: "note", ..Default::default() })
        });
        assert_eq!(state_of(skipped_note), "dropped");
        let later = T0 + 17 * 3600_000;
        testing::at(&history, later, &set, give_up);
        assert_eq!(state_of(outcome_id), "deferred");
        assert_eq!(count(&history, "SELECT count(*) FROM bot_outbox_undelivered"), 0);
        testing::set_sleeping(&history.db().unwrap(), &sleeper, false, later+1).unwrap();
        assert_eq!(state_of(outcome_id), "pending");
        assert_eq!(count(&history, "SELECT wake_ms FROM bot_outbox_wake"), later + 1);
        testing::at(&history, later+2, &set, give_up);
        assert_eq!(state_of(outcome_id), "pending");
        assert_eq!(count(&history, "SELECT id FROM bot_outbox_undelivered"), outcome_id);
    }

    #[test]
    fn identical_tells_within_5m_are_deduplicated_and_ride_only_by_default() {
        use crate::bots::cli::TellOptions;
        let (_scratch, history) = testing::journal(&["Comms", "Reactor"]);
        let set = Settings::default();
        let comms = testing::bot(&history, "Comms");

        // Default tell is ride-only (deferred: true, zero wake) and still recorded in chat history.
        let first = testing::at(&history, T0, &set, |ctx| {
            send_with_options(ctx, &comms, None, Kind::Tell, "Reactor", "Build  green\nnow", "command", &TellOptions::default())
        })
        .unwrap();
        assert!(first.created);
        let first_state: String = history
            .db()
            .unwrap()
            .query_row("SELECT state FROM bot_outbox WHERE message=?1", [first.id], |r| r.get(0))
            .unwrap();
        assert_eq!(first_state, "deferred");

        // Rapid duplicate (whitespace-normalized identical text) within 5m is suppressed cleanly.
        let dup = testing::at(&history, T0 + 60_000, &set, |ctx| {
            send_with_options(ctx, &comms, None, Kind::Tell, "Reactor", "  Build green now  ", "command", &TellOptions::default())
        })
        .unwrap();
        assert!(!dup.created);
        assert_eq!(dup.id, first.id);
        assert!(dup.text.contains("Duplicate tell suppressed"), "{}", dup.text);
        assert_eq!(count(&history, "SELECT count(*) FROM bot_messages WHERE kind='tell'"), 1);

        // Explicit --wake / --urgent (alert: true) bypasses dedupe even with identical text.
        let waking = testing::at(&history, T0 + 61_000, &set, |ctx| {
            send_with_options(
                ctx,
                &comms,
                None,
                Kind::Tell,
                "Reactor",
                "Build green now",
                "command",
                &TellOptions { alert: true, ..Default::default() },
            )
        })
        .unwrap();
        assert!(waking.created);
        assert_ne!(waking.id, first.id);
        let waking_state: String = history
            .db()
            .unwrap()
            .query_row("SELECT state FROM bot_outbox WHERE message=?1", [waking.id], |r| r.get(0))
            .unwrap();
        assert_eq!(waking_state, "pending");

        let quiet_again = testing::at(&history, T0 + 61_001, &set, |ctx| {
            send_with_options(ctx, &comms, None, Kind::Tell, "Reactor", "Build green now", "command", &TellOptions::default())
        }).unwrap();
        assert_eq!(quiet_again.id, first.id, "an alert is not a quiet dedupe match");

        // Dropped or failed tells do not suppress a subsequent identical tell.
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE bot_outbox SET state='dropped' WHERE message IN (?1, ?2)",
                params![first.id, waking.id],
            )
            .unwrap();
        let after_drop = testing::at(&history, T0 + 62_000, &set, |ctx| {
            send_with_options(ctx, &comms, None, Kind::Tell, "Reactor", "Build green now", "command", &TellOptions::default())
        })
        .unwrap();
        assert!(after_drop.created);
        assert_ne!(after_drop.id, first.id);
        assert_ne!(after_drop.id, waking.id);

        // Sleeping refusal takes precedence over tell deduplication.
        history
            .db()
            .unwrap()
            .execute("UPDATE bots SET sleeping=1 WHERE name='Reactor'", [])
            .unwrap();
        let sleeping_err = testing::at(&history, T0 + 63_000, &set, |ctx| {
            send_with_options(ctx, &comms, None, Kind::Tell, "Reactor", "Build green now", "command", &TellOptions::default())
        })
        .unwrap_err();
        assert!(matches!(sleeping_err, SendRefusal::Other(ref msg) if msg.contains("sleeping")), "{sleeping_err:?}");
        history
            .db()
            .unwrap()
            .execute("UPDATE bots SET sleeping=0 WHERE name='Reactor'", [])
            .unwrap();

        // After the 5-minute window elapses since `after_drop`, the identical tell text is allowed again.
        let after_window = testing::at(&history, T0 + 62_000 + TELL_DEDUPE_WINDOW_MS + 1, &set, |ctx| {
            send_with_options(ctx, &comms, None, Kind::Tell, "Reactor", "Build green now", "command", &TellOptions::default())
        })
        .unwrap();
        assert!(after_window.created);
        assert_ne!(after_window.id, after_drop.id);
    }

    #[test]
    fn expire_pending_ignores_non_pending_rows() {
        let (_scratch, history) = testing::journal(&["Comms"]);
        let set = Settings::default();
        let expired = testing::at(&history, T0, &set, |ctx| {
            let id = post(
                ctx,
                Post {
                    bot: "comms-id",
                    text: "quiet note",
                    cause: "note",
                    deferred: true,
                    ..Post::default()
                },
            )?;
            ctx.db.execute(
                "INSERT INTO bot_outbox_wake(outbox,wake_ms) VALUES(?1,?2)",
                params![id, T0],
            )?;
            ctx.db.execute(
                "UPDATE bot_outbox SET give_up_ms=?2 WHERE id=?1",
                params![id, T0 + 1_000],
            )?;
            expire_pending(ctx, id)
        });
        assert!(!expired);
        let state: String = history
            .db()
            .unwrap()
            .query_row("SELECT state FROM bot_outbox LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "deferred");
    }

    #[test]
    fn handoff_and_ask_delivered_during_17m_working_turn_survive_and_get_fresh_grace_when_idle() {
        use super::super::desk::{Turn, observe_handoff_turn};

        // Reproduces live Operator incident (#3874):
        // Operator starts a 17m turn at T0; at T0+4m37s Admin sends hand-off into the working terminal;
        // it must NOT expire at +5m or +10m while Operator is still working, and when the 17m turn
        // finishes at T0+17m04s it receives a fresh grace window and is accepted cleanly.
        {
            let (_dir, history) = testing::journal(&["Admin", "Operator"]);
            let set = Settings { handoff_accept_seconds: 600, ..Settings::default() };
            let key = testing::session(&history, "Operator", "t1");
            let delivered_at = T0 + 277_000; // +4m37s into the 17m turn
            let id = sent(&history, delivered_at, &set, "Admin", Kind::Handoff, "Operator", "Handle Stripe check").unwrap();
            type_into(&history, "Operator", &key, "t1", delivered_at, &set);
            testing::at(&history, delivered_at, &set, |ctx| {
                mark_delivered_while_working(ctx, id)?;
                observe_handoff_turn(ctx, "operator-id", Turn::Working, Some(key.as_str()))
            });

            // Past +5m, +10m02s (where #3874 previously expired), and +12m20s while still working: stays open.
            for offset in [300_000, 602_000, 740_000] {
                let at = delivered_at + offset;
                testing::at(&history, at, &set, |ctx| {
                    observe_handoff_turn(ctx, "operator-id", Turn::Working, Some(key.as_str()))?;
                    expire(ctx)
                });
                assert_eq!(state(&history, id), "open", "handoff must stay open while working at +{offset}ms");
            }

            // At T0+17m04s (+12m27s after delivery), Operator finishes its prior turn and transitions to idle.
            let turn_done = T0 + 1_024_000;
            testing::at(&history, turn_done, &set, |ctx| {
                observe_handoff_turn(ctx, "operator-id", Turn::Ready, Some(key.as_str()))?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "open", "handoff must get fresh grace when prior turn finishes");

            // Operator accepts 15s later -> succeeds cleanly.
            closed(&history, turn_done + 15_000, &set, "Operator", id, Closing::Accept).unwrap();
            assert_eq!(state(&history, id), "accepted");
        }

        // If Operator finishes the 17m turn and stays IDLE without accepting, it stays open during
        // the fresh grace window (>=5m, full 10m when configured) and then expires cleanly.
        {
            let (_dir, history) = testing::journal(&["Admin", "Operator"]);
            let set = Settings::default(); // handoff_accept_seconds = 300s (5m)
            let key = testing::session(&history, "Operator", "t1");
            let delivered_at = T0 + 277_000;
            let id = sent(&history, delivered_at, &set, "Admin", Kind::Handoff, "Operator", "Handle Stripe check").unwrap();
            type_into(&history, "Operator", &key, "t1", delivered_at, &set);
            testing::at(&history, delivered_at, &set, |ctx| {
                mark_delivered_while_working(ctx, id)?;
                observe_handoff_turn(ctx, "operator-id", Turn::Working, Some(key.as_str()))
            });
            let turn_done = T0 + 1_024_000;
            testing::at(&history, turn_done - 1_000, &set, |ctx| {
                observe_handoff_turn(ctx, "operator-id", Turn::Working, Some(key.as_str()))?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "open");

            // Prior turn finishes -> fresh 5m grace window granted (until turn_done + 300_000).
            testing::at(&history, turn_done, &set, |ctx| {
                observe_handoff_turn(ctx, "operator-id", Turn::Ready, Some(key.as_str()))?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "open");
            testing::at(&history, turn_done + POST_BUSY_GRACE_MIN_MS - 1, &set, |ctx| {
                observe_handoff_turn(ctx, "operator-id", Turn::Ready, Some(key.as_str()))?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "open");
            // Once the fresh grace window elapses while idle, it expires cleanly.
            testing::at(&history, turn_done + POST_BUSY_GRACE_MIN_MS, &set, |ctx| {
                observe_handoff_turn(ctx, "operator-id", Turn::Ready, Some(key.as_str()))?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "expired");
        }

        // Same protection for an open ask delivered while working + hard 60m ceiling still expires hung bots.
        {
            let (_dir, history) = testing::journal(&["Admin", "Operator"]);
            let set = Settings::default();
            let key = testing::session(&history, "Operator", "t1");
            let id = sent(&history, T0, &set, "Admin", Kind::Ask, "Operator", "Confirm DNS record").unwrap();
            type_into(&history, "Operator", &key, "t1", T0, &set);
            testing::at(&history, T0, &set, |ctx| {
                mark_delivered_while_working(ctx, id)?;
                observe_handoff_turn(ctx, "operator-id", Turn::Working, Some(key.as_str()))
            });
            // Survives past 10m and 17m while working.
            testing::at(&history, T0 + 17 * 60_000, &set, |ctx| {
                observe_handoff_turn(ctx, "operator-id", Turn::Working, Some(key.as_str()))?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "open");
            // Still expires cleanly at the 60m hard ceiling even if stuck working.
            testing::at(&history, T0 + BUSY_WORKING_CAP_MS, &set, |ctx| {
                observe_handoff_turn(ctx, "operator-id", Turn::Working, Some(key.as_str()))?;
                expire(ctx)
            });
            assert_eq!(state(&history, id), "expired");
        }
    }

    #[test]
    fn batched_entries_matches_reply_excerpts_publications_messages_and_person_fields() {
        let (_dir, history) = testing::journal(&["Alpha", "Beta"]);
        let db = history.db().unwrap();
        let alpha = testing::id_of("Alpha");
        let beta = testing::id_of("Beta");

        // Turn 1: person task + file + page publication + said reply with direct reply_to_id.
        let t1: i64 = db
            .query_row(
                "INSERT INTO journal (launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,client_message_id)
                 VALUES ('lk-alpha','c','t1',100,'alpha-agent','task','sent','First question about latency',1000,'cid-1') RETURNING id",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let page_id: i64 = db
            .query_row(
                "INSERT INTO workspace_pages (owner_launch, title, markdown, revision, updated_ms)
                 VALUES ('lk-alpha', 'Perf Report', '# Metrics', 3, 1000) RETURNING id",
                [],
                |row| row.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO direct_task_files (task_id,name,data) VALUES (?1,'trace.json',X'7B7D')",
            [t1],
        )
        .unwrap();
        let art1: i64 = db
            .query_row(
                "INSERT INTO journal (reply_for,core_id,address,created_ms,agent,kind,state,text,detail,at_ms,page_id,page_revision)
                 VALUES ('lk-alpha','c','t1',100,'alpha-agent','artifact','received','','Perf Report',1100,?1,3) RETURNING id",
                [page_id],
                |row| row.get(0),
            )
            .unwrap();
        let r1: i64 = db
            .query_row(
                "INSERT INTO journal (reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms,reply_to_id)
                 VALUES ('lk-alpha','c','t1',100,'alpha-agent','reply','received','See report',1200,?1) RETURNING id",
                [t1],
                |row| row.get(0),
            )
            .unwrap();

        // Turn 2: task + reply linked ONLY via journal_reply_links (no artifacts in turn 2).
        let t2: i64 = db
            .query_row(
                "INSERT INTO journal (core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES ('c','t1',100,'alpha-agent','task','sent','Follow-up check',2000) RETURNING id",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let r2: i64 = db
            .query_row(
                "INSERT INTO journal (reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES ('lk-alpha','c','t1',100,'alpha-agent','reply','received','All clean',2100) RETURNING id",
                [],
                |row| row.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO journal_reply_links (reply_id, task_id) VALUES (?1, ?2)",
            params![r2, t2],
        )
        .unwrap();

        // Inter-bot message row + outbox wake state.
        let work_id: i64 = db
            .query_row(
                "INSERT INTO bot_work (started_by,owner,origin,chain,state,started_ms)
                 VALUES (?1,?1,'bot','[]','open',3000) RETURNING id",
                [&alpha],
                |row| row.get(0),
            )
            .unwrap();
        let msg_id: i64 = db
            .query_row(
                "INSERT INTO bot_messages (work,kind,sender,receiver,text,state,sent_ms)
                 VALUES (?1,'ask',?2,?3,'Need review','open',3000) RETURNING id",
                params![work_id, &alpha, &beta],
                |row| row.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO bot_outbox (bot,text,cause,message,state,created_ms,give_up_ms)
             VALUES (?1,'Need review','message',?2,'deferred',3000,9999)",
            params![&beta, msg_id],
        )
        .unwrap();

        // Mirror entries into bot_history.
        db.execute(
            "INSERT INTO bot_history (bot,kind,text,at_ms,unread,notify,code,journal)
             VALUES (?1,'notice','First question about latency',1000,0,0,?2,?3)",
            params![&alpha, PERSON_MESSAGE_CODE, t1],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_history (bot,kind,text,at_ms,unread,notify,code,journal)
             VALUES (?1,'said','See report',1200,1,1,?2,?3)",
            params![&alpha, PERSON_REPLY_CODE, r1],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_history (bot,kind,text,at_ms,unread,notify,code,journal)
             VALUES (?1,'said','All clean',2100,1,1,?2,?3)",
            params![&alpha, PERSON_REPLY_CODE, r2],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_history (bot,kind,text,at_ms,unread,notify,message)
             VALUES (?1,'message','Need review',3000,0,0,?2)",
            params![&alpha, msg_id],
        )
        .unwrap();

        let with_person = entries(
            &db,
            &Lines {
                bot: Some(&alpha),
                limit: 50,
                include_person: true,
                ..Lines::default()
            },
        )
        .unwrap();
        assert_eq!(with_person.len(), 4);

        // 0: mirrored person message
        assert_eq!(with_person[0].kind, "person");
        assert_eq!(with_person[0].client_message_id.as_deref(), Some("cid-1"));
        assert_eq!(with_person[0].files.as_deref(), Some(&["trace.json".to_owned()][..]));

        // 1: first reply has reply_to_excerpt AND turn-1 page publication matching single-row helper
        assert_eq!(with_person[1].reply_to_id, Some(t1));
        assert_eq!(
            with_person[1].reply_to_excerpt.as_deref(),
            Some("First question about latency")
        );
        let pubs1 = with_person[1].publications.as_ref().unwrap();
        assert_eq!(pubs1.len(), 1);
        assert_eq!(pubs1[0].id, art1);
        assert_eq!(pubs1[0].kind, "page");
        assert_eq!(pubs1[0].title, "Perf Report");
        assert_eq!(pubs1[0].page_id, Some(page_id));
        assert_eq!(pubs1[0].revision, Some(3));
        assert_eq!(
            serde_json::to_value(pubs1).unwrap(),
            serde_json::to_value(publications_for_reply(&db, r1).unwrap()).unwrap()
        );

        // 2: second reply uses journal_reply_links fallback and must NOT inherit turn-1 artifact
        assert_eq!(with_person[2].reply_to_id, Some(t2));
        assert_eq!(with_person[2].reply_to_excerpt.as_deref(), Some("Follow-up check"));
        assert!(with_person[2].publications.is_none());
        assert!(publications_for_reply(&db, r2).unwrap().is_empty());

        // 3: inter-bot message matches view() including deferred outbox -> wakes=false
        assert_eq!(with_person[3].direction, Some("out"));
        let mv = with_person[3].message.as_ref().unwrap();
        assert_eq!(mv.from.name, "Alpha");
        assert_eq!(mv.to.name, "Beta");
        assert!(!mv.wakes, "deferred outbox must yield wakes=false");
        assert_eq!(
            serde_json::to_value(mv).unwrap(),
            serde_json::to_value(view(&db, message(&db, msg_id).unwrap().unwrap())).unwrap()
        );

        // Without include_person, person_message is excluded while all other rows stay identical.
        let without_person = entries(
            &db,
            &Lines {
                bot: Some(&alpha),
                limit: 50,
                include_person: false,
                ..Lines::default()
            },
        )
        .unwrap();
        assert_eq!(without_person.len(), 3);
        assert_eq!(without_person[0].journal, Some(r1));
        assert_eq!(without_person[1].journal, Some(r2));
        assert_eq!(without_person[2].kind, "message");
    }

    #[test]
    fn nested_handoff_roundtrip_reply_decline_and_cancel_restore_parent_owner() {
        for mode in ["reply", "decline", "cancel"] {
            let (_dir, history) = testing::journal(&["A", "B"]);
            let set = Settings::default();
            let owner = |work_id: i64| -> String {
                history
                    .db()
                    .unwrap()
                    .query_row("SELECT owner FROM bot_work WHERE id=?1", [work_id], |r| r.get(0))
                    .unwrap()
            };
            let parent = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Handle task").unwrap();
            let work_id = message(&history.db().unwrap(), parent).unwrap().unwrap().work;
            let b_key = testing::session(&history, "B", "t1");
            let b_task = type_into(&history, "B", &b_key, "t1", T0 + 1_000, &set);
            closed(&history, T0 + 2_000, &set, "B", parent, Closing::Accept).unwrap();
            assert_eq!(owner(work_id), "b-id");

            let b = testing::bot(&history, "B");
            let child = testing::at(&history, T0 + 3_000, &set, |ctx| {
                send(ctx, &b, Some(b_task), Kind::Handoff, "A", "Send ACK", "command")
            })
            .unwrap()
            .id;
            assert_eq!(
                message(&history.db().unwrap(), child).unwrap().unwrap().work,
                work_id
            );
            let a_key = testing::session(&history, "A", "t2");
            type_into(&history, "A", &a_key, "t2", T0 + 4_000, &set);
            closed(&history, T0 + 5_000, &set, "A", child, Closing::Accept).unwrap();
            assert_eq!(owner(work_id), "a-id");

            match mode {
                "reply" => {
                    closed(&history, T0 + 6_000, &set, "A", child, Closing::Reply("ACK sent"))
                        .unwrap();
                    assert_eq!(state(&history, child), "answered");
                }
                "decline" => {
                    closed(&history, T0 + 6_000, &set, "A", child, Closing::Decline("Cannot ACK"))
                        .unwrap();
                    assert_eq!(state(&history, child), "declined");
                }
                "cancel" => {
                    testing::at(&history, T0 + 6_000, &set, |ctx| cancel(ctx, child)).unwrap();
                    assert_eq!(state(&history, child), "stopped");
                }
                _ => unreachable!(),
            }

            assert_eq!(state(&history, parent), "accepted", "{mode}");
            assert_eq!(
                owner(work_id),
                "b-id",
                "ending nested sub-handoff via {mode} must restore parent owner to B"
            );

            closed(&history, T0 + 7_000, &set, "B", parent, Closing::Reply("Parent done"))
                .unwrap_or_else(|e| panic!("B must be able to reply to parent after {mode}: {e}"));
            assert_eq!(state(&history, parent), "answered", "{mode}");
        }
    }

    #[test]
    fn nested_handoff_restores_nearest_accepted_parent_and_guards_ended_or_ask() {
        // 1. Multi-hop where intermediate parent B->C ended (cancelled), leaving A->B accepted.
        for mode in ["reply", "decline"] {
            let (_dir, history) = testing::journal(&["A", "B", "C", "D"]);
            let set = Settings::default();
            let owner = |work_id: i64| -> String {
                history
                    .db()
                    .unwrap()
                    .query_row("SELECT owner FROM bot_work WHERE id=?1", [work_id], |r| r.get(0))
                    .unwrap()
            };
            let ab = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Root").unwrap();
            let work_id = message(&history.db().unwrap(), ab).unwrap().unwrap().work;
            let b_key = testing::session(&history, "B", "t1");
            let b_task = type_into(&history, "B", &b_key, "t1", T0 + 1_000, &set);
            closed(&history, T0 + 2_000, &set, "B", ab, Closing::Accept).unwrap();

            let b = testing::bot(&history, "B");
            let bc = testing::at(&history, T0 + 3_000, &set, |ctx| {
                send(ctx, &b, Some(b_task), Kind::Handoff, "C", "Mid", "command")
            })
            .unwrap()
            .id;
            let c_key = testing::session(&history, "C", "t2");
            let c_task = type_into(&history, "C", &c_key, "t2", T0 + 4_000, &set);
            closed(&history, T0 + 5_000, &set, "C", bc, Closing::Accept).unwrap();

            let c = testing::bot(&history, "C");
            let cd = testing::at(&history, T0 + 6_000, &set, |ctx| {
                send(ctx, &c, Some(c_task), Kind::Handoff, "D", "Leaf", "command")
            })
            .unwrap()
            .id;
            let d_key = testing::session(&history, "D", "t3");
            type_into(&history, "D", &d_key, "t3", T0 + 7_000, &set);
            closed(&history, T0 + 8_000, &set, "D", cd, Closing::Accept).unwrap();
            assert_eq!(owner(work_id), "d-id");

            // Cancel intermediate B->C while D owns the work. Ownership must stay with D.
            testing::at(&history, T0 + 9_000, &set, |ctx| cancel(ctx, bc)).unwrap();
            assert_eq!(state(&history, bc), "stopped");
            assert_eq!(owner(work_id), "d-id");

            match mode {
                "reply" => {
                    closed(&history, T0 + 10_000, &set, "D", cd, Closing::Reply("Leaf done"))
                        .unwrap();
                }
                "decline" => {
                    closed(&history, T0 + 10_000, &set, "D", cd, Closing::Decline("Leaf blocked"))
                        .unwrap();
                }
                _ => unreachable!(),
            }
            assert_eq!(
                owner(work_id),
                "b-id",
                "nearest still-accepted parent receiver is B after {mode}"
            );
            closed(&history, T0 + 11_000, &set, "B", ab, Closing::Reply("Root done"))
                .unwrap_or_else(|e| panic!("B must close root after {mode}: {e}"));
        }

        // 2. If parent A->B has already ended, ending child B->C must NOT restore owner to B.
        for mode in ["reply", "decline"] {
            let (_dir, history) = testing::journal(&["A", "B", "C"]);
            let set = Settings::default();
            let owner = |work_id: i64| -> String {
                history
                    .db()
                    .unwrap()
                    .query_row("SELECT owner FROM bot_work WHERE id=?1", [work_id], |r| r.get(0))
                    .unwrap()
            };
            let ab = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Parent").unwrap();
            let work_id = message(&history.db().unwrap(), ab).unwrap().unwrap().work;
            let b_key = testing::session(&history, "B", "t1");
            let b_task = type_into(&history, "B", &b_key, "t1", T0 + 1_000, &set);
            closed(&history, T0 + 2_000, &set, "B", ab, Closing::Accept).unwrap();

            let b = testing::bot(&history, "B");
            let bc = testing::at(&history, T0 + 3_000, &set, |ctx| {
                send(ctx, &b, Some(b_task), Kind::Handoff, "C", "Child", "command")
            })
            .unwrap()
            .id;
            let c_key = testing::session(&history, "C", "t2");
            type_into(&history, "C", &c_key, "t2", T0 + 4_000, &set);
            closed(&history, T0 + 5_000, &set, "C", bc, Closing::Accept).unwrap();

            // Cancel parent A->B; work remains open because B->C is accepted.
            testing::at(&history, T0 + 6_000, &set, |ctx| cancel(ctx, ab)).unwrap();
            assert_eq!(state(&history, ab), "stopped");
            assert_eq!(owner(work_id), "c-id");

            match mode {
                "reply" => {
                    closed(&history, T0 + 7_000, &set, "C", bc, Closing::Reply("Done")).unwrap();
                }
                "decline" => {
                    closed(&history, T0 + 7_000, &set, "C", bc, Closing::Decline("Nope")).unwrap();
                }
                _ => unreachable!(),
            }
            assert_eq!(
                owner(work_id),
                "c-id",
                "ended parent must not receive ownership back on child {mode}"
            );
        }

        // 3. Declining an ask in the same work must NOT steal bot_work.owner from the hand-off owner.
        {
            let (_dir, history) = testing::journal(&["A", "B", "C"]);
            let set = Settings::default();
            let owner = |work_id: i64| -> String {
                history
                    .db()
                    .unwrap()
                    .query_row("SELECT owner FROM bot_work WHERE id=?1", [work_id], |r| r.get(0))
                    .unwrap()
            };
            let ab = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Own this").unwrap();
            let work_id = message(&history.db().unwrap(), ab).unwrap().unwrap().work;
            let b_key = testing::session(&history, "B", "t1");
            type_into(&history, "B", &b_key, "t1", T0 + 1_000, &set);
            closed(&history, T0 + 2_000, &set, "B", ab, Closing::Accept).unwrap();
            assert_eq!(owner(work_id), "b-id");

            let a = testing::bot(&history, "A");
            let ask_id = testing::at(&history, T0 + 3_000, &set, |ctx| {
                send(ctx, &a, None, Kind::Ask, "B", "Quick check?", "command")
            })
            .unwrap()
            .id;
            assert_eq!(
                message(&history.db().unwrap(), ask_id).unwrap().unwrap().work,
                work_id
            );
            closed(&history, T0 + 4_000, &set, "B", ask_id, Closing::Decline("Busy")).unwrap();
            assert_eq!(owner(work_id), "b-id", "declining an ask must not steal handoff owner");
            closed(&history, T0 + 5_000, &set, "B", ab, Closing::Reply("Finished")).unwrap();
        }
    }

    #[test]
    fn genuine_reassignment_stays_reassigned_and_never_requeues_resume() {
        // 1. Manual reassignment of bot_work.owner to C: stays C, give_back never queues resume.
        {
            let (_dir, history) = testing::journal(&["A", "B", "C"]);
            let set = Settings::default();
            let handoff = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Audit").unwrap();
            let work_id = message(&history.db().unwrap(), handoff).unwrap().unwrap().work;
            let b_key = testing::session(&history, "B", "t1");
            type_into(&history, "B", &b_key, "t1", T0 + 1_000, &set);
            closed(&history, T0 + 2_000, &set, "B", handoff, Closing::Accept).unwrap();

            history
                .db()
                .unwrap()
                .execute("UPDATE bot_work SET owner='c-id' WHERE id=?1", [work_id])
                .unwrap();

            let b = testing::bot(&history, "B");
            testing::at(&history, T0 + 3_000, &set, |ctx| give_back_all(ctx, &b));
            testing::at(&history, T0 + 4_000, &set, |ctx| give_back_all(ctx, &b));

            let current_owner: String = history
                .db()
                .unwrap()
                .query_row("SELECT owner FROM bot_work WHERE id=?1", [work_id], |r| r.get(0))
                .unwrap();
            assert_eq!(current_owner, "c-id", "genuine reassignment must stay reassigned");
            assert_eq!(
                count(&history, "SELECT count(*) FROM bot_handoff_resume"),
                0,
                "reassigned accepted hand-off must never be queued in bot_handoff_resume"
            );
            assert!(
                closed(&history, T0 + 5_000, &set, "B", handoff, Closing::Reply("Done"))
                    .unwrap_err()
                    .contains("reassigned")
            );
            assert_eq!(
                count(
                    &history,
                    "SELECT count(*) FROM bot_history WHERE bot='b-id' AND code='handoff_resume_skipped'"
                ),
                1,
                "skip should be logged once in history, not spammed per rotation"
            );
        }

        // 2. Active child delegation B->C in flight: rotating B must neither steal owner from C nor resume A->B.
        {
            let (_dir, history) = testing::journal(&["A", "B", "C"]);
            let set = Settings::default();
            let parent = sent(&history, T0, &set, "A", Kind::Handoff, "B", "Audit").unwrap();
            let work_id = message(&history.db().unwrap(), parent).unwrap().unwrap().work;
            let b_key = testing::session(&history, "B", "t1");
            let b_task = type_into(&history, "B", &b_key, "t1", T0 + 1_000, &set);
            closed(&history, T0 + 2_000, &set, "B", parent, Closing::Accept).unwrap();

            let b = testing::bot(&history, "B");
            let child = testing::at(&history, T0 + 3_000, &set, |ctx| {
                send(ctx, &b, Some(b_task), Kind::Handoff, "C", "Subtask", "command")
            })
            .unwrap()
            .id;
            let c_key = testing::session(&history, "C", "t2");
            type_into(&history, "C", &c_key, "t2", T0 + 4_000, &set);
            closed(&history, T0 + 5_000, &set, "C", child, Closing::Accept).unwrap();

            testing::at(&history, T0 + 6_000, &set, |ctx| give_back_all(ctx, &b));
            let current_owner: String = history
                .db()
                .unwrap()
                .query_row("SELECT owner FROM bot_work WHERE id=?1", [work_id], |r| r.get(0))
                .unwrap();
            assert_eq!(current_owner, "c-id");
            assert_eq!(
                count(
                    &history,
                    &format!("SELECT count(*) FROM bot_handoff_resume WHERE message={parent}")
                ),
                0,
                "parent must not be resumed while active child delegation holds ownership"
            );
        }
    }

    #[test]
    fn handoff_resume_guard_repairs_provably_stranded_row_and_allows_closing() {
        let (_dir, history) = testing::journal(&["Comms", "Oskar"]);
        let set = Settings::default();
        let owner = |work_id: i64| -> String {
            history
                .db()
                .unwrap()
                .query_row("SELECT owner FROM bot_work WHERE id=?1", [work_id], |r| r.get(0))
                .unwrap()
        };
        let parent = sent(&history, T0, &set, "Comms", Kind::Handoff, "Oskar", "Reactor bike").unwrap();
        let work_id = message(&history.db().unwrap(), parent).unwrap().unwrap().work;
        let oskar_key = testing::session(&history, "Oskar", "t1");
        let oskar_task = type_into(&history, "Oskar", &oskar_key, "t1", T0 + 1_000, &set);
        closed(&history, T0 + 2_000, &set, "Oskar", parent, Closing::Accept).unwrap();

        let oskar = testing::bot(&history, "Oskar");
        let child = testing::at(&history, T0 + 3_000, &set, |ctx| {
            send(ctx, &oskar, Some(oskar_task), Kind::Handoff, "Comms", "Send WA ACK", "command")
        })
        .unwrap()
        .id;
        let comms_key = testing::session(&history, "Comms", "t2");
        type_into(&history, "Comms", &comms_key, "t2", T0 + 4_000, &set);
        closed(&history, T0 + 5_000, &set, "Comms", child, Closing::Accept).unwrap();
        closed(&history, T0 + 6_000, &set, "Comms", child, Closing::Reply("ACK sent")).unwrap();

        // Simulate legacy pre-fix stranding (exact #4291 / work 1347 DB state):
        // child is accepted+answered, parent is accepted, but bot_work.owner stayed on Comms.
        history
            .db()
            .unwrap()
            .execute("UPDATE bot_work SET owner='comms-id' WHERE id=?1", [work_id])
            .unwrap();
        // Next session rotation triggers give_back_all: repairs owner back to Oskar, logs it,
        // and queues a single resume so Oskar can now close the parent hand-off.
        testing::at(&history, T0 + 8_000, &set, |ctx| give_back_all(ctx, &oskar));
        assert_eq!(owner(work_id), "oskar-id", "provable stranding must be repaired to Oskar");
        assert_eq!(
            count(
                &history,
                &format!("SELECT count(*) FROM bot_handoff_resume WHERE message={parent}")
            ),
            1
        );
        assert_eq!(
            count(
                &history,
                "SELECT count(*) FROM bot_history WHERE bot='oskar-id' AND code='handoff_owner_repaired'"
            ),
            1
        );
        // Repeated rotation while waiting does not duplicate the resume row.
        testing::at(&history, T0 + 9_000, &set, |ctx| give_back_all(ctx, &oskar));
        assert_eq!(
            count(
                &history,
                &format!("SELECT count(*) FROM bot_handoff_resume WHERE message={parent}")
            ),
            1
        );

        // Oskar can now close parent #4291 cleanly instead of hitting reassigned forever.
        closed(&history, T0 + 10_000, &set, "Oskar", parent, Closing::Reply("Reactor bike done"))
            .unwrap();
        assert_eq!(state(&history, parent), "answered");

        // The receiver's own answer repairs the same stranding without waiting for a new session.
        history
            .db()
            .unwrap()
            .execute_batch(&format!(
                "UPDATE bot_work SET owner='comms-id',state='open',ended_why=NULL WHERE id={work_id};
                 UPDATE bot_messages SET state='accepted',ended_ms=NULL WHERE id={parent};"
            ))
            .unwrap();
        closed(&history, T0 + 10_500, &set, "Oskar", parent, Closing::Reply("Done")).unwrap();
        assert_eq!(state(&history, parent), "answered");
        assert_eq!(owner(work_id), "oskar-id");

        // Subsequent rotations queue nothing further.
        testing::at(&history, T0 + 11_000, &set, |ctx| give_back_all(ctx, &oskar));
        assert_eq!(
            count(
                &history,
                &format!("SELECT count(*) FROM bot_handoff_resume WHERE message={parent}")
            ),
            1
        );
    }

    #[test]
    fn normal_handoff_resumes_still_work_after_owner_guard() {
        let (_dir, history) = testing::journal(&["Jarvis", "Infra", "Ops"]);
        let set = Settings::default();
        let accepted = sent(&history, T0, &set, "Jarvis", Kind::Handoff, "Infra", "Sync DB").unwrap();
        deliver(&history, T0, &set);
        closed(&history, T0 + 1_000, &set, "Infra", accepted, Closing::Accept).unwrap();

        let unaccepted = sent(&history, T0 + 2_000, &set, "Ops", Kind::Handoff, "Infra", "Check DNS").unwrap();
        deliver(&history, T0 + 2_000, &set);

        let infra = testing::bot(&history, "Infra");
        testing::at(&history, T0 + 3_000, &set, |ctx| give_back_all(ctx, &infra));
        assert_eq!(
            count(&history, &format!("SELECT count(*) FROM bot_handoff_resume WHERE message={accepted}")),
            1
        );
        assert_eq!(
            count(&history, &format!("SELECT count(*) FROM bot_handoff_resume WHERE message={unaccepted}")),
            1
        );

        let typed = deliver(&history, T0 + 4_000, &set);
        assert!(typed.iter().any(|(bot, _, text)| bot == "infra-id" && text.contains("hand-off #1")));
        assert!(typed.iter().any(|(bot, _, text)| bot == "infra-id" && text.contains("hand-off #3")));

        closed(&history, T0 + 5_000, &set, "Infra", accepted, Closing::Reply("DB synced")).unwrap();
        closed(&history, T0 + 6_000, &set, "Infra", unaccepted, Closing::Accept).unwrap();
        closed(&history, T0 + 7_000, &set, "Infra", unaccepted, Closing::Reply("DNS green")).unwrap();
        assert_eq!(state(&history, accepted), "answered");
        assert_eq!(state(&history, unaccepted), "answered");
    }

    #[test]
    fn outbox_past_give_up_ms_expires_and_is_not_retried_even_after_session_replacement() {
        let (_dir, history) = testing::journal(&["BotA", "BotB"]);
        let set = Settings::default();
        let bot_a = testing::bot(&history, "BotA");

        // Case 1: retrying item reaches give_up_ms -> session replacement does not extend it,
        // retry_unavailable expires it immediately, and later session replacement does not revive it.
        let ask1 = sent(&history, T0, &set, "BotB", Kind::Ask, "BotA", "Status check").unwrap();
        let (outbox1, give_up1): (i64, i64) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT id, give_up_ms FROM bot_outbox WHERE message=?1",
                [ask1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        testing::at(&history, T0 + 1_000, &set, |ctx| retry_unavailable(ctx, outbox1));
        testing::at(&history, give_up1 + 1_000, &set, |ctx| {
            refresh_pending_on_session_replace(ctx, &bot_a.id)
        });
        let after_replace_give_up: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?1", [outbox1], |r| r.get(0))
            .unwrap();
        assert_eq!(after_replace_give_up, give_up1, "session replace must not extend overdue/retrying row");

        testing::at(&history, give_up1 + 1_000, &set, |ctx| retry_unavailable(ctx, outbox1));
        let state1: String = history
            .db()
            .unwrap()
            .query_row("SELECT state FROM bot_outbox WHERE id=?1", [outbox1], |r| r.get(0))
            .unwrap();
        assert_eq!(state1, "failed");

        testing::at(&history, give_up1 + 2_000, &set, |ctx| {
            refresh_pending_on_session_replace(ctx, &bot_a.id)
        });
        let still_pending: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM bot_outbox WHERE id=?1 AND state='pending'",
                [outbox1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still_pending, 0, "expired item must never be retried after session replacement");

        // Case 2: pending item past give_up_ms expires via give_up() and stays failed even
        // after a subsequent session replacement.
        let ask2 = sent(&history, give_up1 + 5_000, &set, "BotB", Kind::Ask, "BotA", "Second check").unwrap();
        let (outbox2, give_up2): (i64, i64) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT id, give_up_ms FROM bot_outbox WHERE message=?1",
                [ask2],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        testing::at(&history, give_up2 + 1_000, &set, |ctx| give_up(ctx));
        let state2: String = history
            .db()
            .unwrap()
            .query_row("SELECT state FROM bot_outbox WHERE id=?1", [outbox2], |r| r.get(0))
            .unwrap();
        assert_eq!(state2, "failed");
        testing::at(&history, give_up2 + 2_000, &set, |ctx| {
            refresh_pending_on_session_replace(ctx, &bot_a.id)
        });
        let state2_after: String = history
            .db()
            .unwrap()
            .query_row("SELECT state FROM bot_outbox WHERE id=?1", [outbox2], |r| r.get(0))
            .unwrap();
        assert_eq!(state2_after, "failed", "expired item must not be revived by session replace");
    }

    #[test]
    fn expire_pending_stops_held_outcome_resurrection_on_retry_failure_unless_busy() {
        let (_scratch, history) = testing::journal(&["BotA"]);
        let set = Settings::default();
        let bot_a = testing::bot(&history, "BotA");

        let (retrying_id, busy_id, clean_held_id) = testing::at(&history, T0, &set, |ctx| {
            let a = post(
                ctx,
                Post {
                    bot: &bot_a.id,
                    text: "Held retrying outcome",
                    cause: "outcome",
                    ..Default::default()
                },
            )?;
            let b = post(
                ctx,
                Post {
                    bot: &bot_a.id,
                    text: "Held busy outcome",
                    cause: "outcome",
                    ..Default::default()
                },
            )?;
            let c = post(
                ctx,
                Post {
                    bot: &bot_a.id,
                    text: "Held clean outcome",
                    cause: "outcome",
                    ..Default::default()
                },
            )?;
            Ok((a, b, c))
        });

        let expire_at = T0 + seconds(set.deliver_seconds) + 1_000;
        {
            let db = history.db().unwrap();
            for id in [retrying_id, busy_id, clean_held_id] {
                db.execute(
                    "INSERT INTO bot_state(key,value) VALUES('held_outcome:'||?1,?2)",
                    params![id, (T0 + HOLD_MS).to_string()],
                )
                .unwrap();
            }
            // Case 1: held outcome with retry_count and NO active bot_outbox_busy.
            db.execute(
                "INSERT INTO bot_state(key,value) VALUES('retry_count:'||?1,'3')",
                [retrying_id],
            )
            .unwrap();
            // Case 2: held outcome with retry_count AND active bot_outbox_busy ('working').
            db.execute(
                "INSERT INTO bot_state(key,value) VALUES('retry_count:'||?1,'2')",
                [busy_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_outbox_busy(outbox,original_deadline_ms,last_live_ms,reason)
                 VALUES(?1,?2,?3,'working')",
                params![busy_id, expire_at, expire_at - 1_000],
            )
            .unwrap();
            // Case 3: held outcome without retry markers and without bot_outbox_busy.
        }

        assert!(testing::at(&history, expire_at, &set, |ctx| expire_pending(ctx, retrying_id)));
        assert!(testing::at(&history, expire_at, &set, |ctx| expire_pending(ctx, busy_id)));
        assert!(testing::at(&history, expire_at, &set, |ctx| expire_pending(ctx, clean_held_id)));

        let db = history.db().unwrap();
        let (state1, receipt1, held1): (String, Option<String>, bool) = db
            .query_row(
                "SELECT state, delivery_receipt,
                        EXISTS(SELECT 1 FROM bot_state WHERE key='held_outcome:'||id)
                 FROM bot_outbox WHERE id=?1",
                [retrying_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(state1, "failed");
        assert_eq!(receipt1.as_deref(), Some("expired"));
        assert!(!held1, "held_outcome marker must be cleaned up when retrying outcome expires");

        let (state2, held2): (String, bool) = db
            .query_row(
                "SELECT state, EXISTS(SELECT 1 FROM bot_state WHERE key='held_outcome:'||id)
                 FROM bot_outbox WHERE id=?1",
                [busy_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state2, "deferred");
        assert!(held2, "actively busy held outcome must remain deferred via hold_result");

        let (state3, held3): (String, bool) = db
            .query_row(
                "SELECT state, EXISTS(SELECT 1 FROM bot_state WHERE key='held_outcome:'||id)
                 FROM bot_outbox WHERE id=?1",
                [clean_held_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state3, "deferred");
        assert!(held3, "held outcome without retry failures must preserve hold_result");
    }

    #[test]
    fn turn_tasks_query_uses_session_and_pk_indexes_never_by_kind_scan() {
        let (_dir, history) = testing::journal(&["Alpha"]);
        let db = history.db().unwrap();
        let steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {TURN_TASKS_SQL}"))
            .unwrap()
            .query_map(params!["launch-1", 0_i64, 999_999_i64], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            steps.iter().any(|s| s.contains("by_session")),
            "turn() must resolve session tasks via by_session: {steps:?}"
        );
        assert!(
            !steps.iter().any(|s| s.contains("by_kind")),
            "turn() must never scan journal by_kind: {steps:?}"
        );

        // Verify both launch task and same-session follow-up task are returned in ascending id order.
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                (10,'launch-1','core','a1',100,'Alpha','task','sent','first',100),
                (11,NULL,'core','a1',100,'Alpha','task','sent','second',101),
                (12,NULL,'core','other',200,'Alpha','task','sent','unrelated',102),
                (13,NULL,'core','a1',100,'Alpha','reply','received','done',103);",
        )
        .unwrap();
        let found = turn(&db, "launch-1", 13, false).unwrap();
        assert_eq!(found.tasks, vec![10, 11]);
    }
}
