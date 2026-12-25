//! Compares the board with the present delivery for a period. Read only; it says counts and ids, never contents.

use super::classify::Message;
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Spread {
    pub count: usize,
    pub median_ms: Option<i64>,
    pub p95_ms: Option<i64>,
    pub max_ms: Option<i64>,
}

impl Spread {
    fn of(mut times: Vec<i64>) -> Self {
        times.sort_unstable();
        let at = |part: usize| times.get((times.len() * part).div_ceil(100).max(1) - 1).copied();
        Self { count: times.len(), median_ms: at(50), p95_ms: at(95), max_ms: times.last().copied() }
    }
}

/// How often a rule's bot was the one that really got the message.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Rule {
    pub reserved: usize,
    pub equal: usize,
    pub different: usize,
    /// Not delivered yet, or the turn carried several messages and its notes do not say which.
    pub unknown: usize,
    pub released: usize,
    pub different_entries: Vec<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Report {
    pub from_ms: i64,
    pub to_ms: i64,
    pub mode: String,
    pub inbound_events: usize,
    pub inbound_messages: usize,
    pub entries: usize,
    pub missing: usize,
    pub missing_events: Vec<i64>,
    pub doubles: usize,
    pub double_entries: Vec<i64>,
    /// Kept on the direct route because they may carry a one-time code.
    pub codes_direct: usize,
    pub failed: usize,
    /// Webhook events the board does not know as inbound messages, by trigger id. Not part of `missing`.
    pub other_webhook_events: BTreeMap<i64, usize>,
    pub by_rule: BTreeMap<String, Rule>,
    pub ambiguous: usize,
    pub no_action: usize,
    pub unmatched: usize,
    pub event_to_entry: Spread,
    /// Until the event was typed into the trigger's owner.
    pub event_to_delivery: Spread,
    /// Until the bot that really got the message had it.
    pub event_to_receiver: Spread,
    pub private_entries: usize,
    /// Must be 0.
    pub private_visible_to_others: usize,
    pub private_visible_entries: Vec<i64>,
}

const IDS: usize = 50;

pub(crate) fn report(db: &Connection, from_ms: i64, to_ms: i64) -> rusqlite::Result<Report> {
    let mut out = Report { from_ms, to_ms, mode: inbound::mode(db)?.name().to_owned(), ..Report::default() };
    let events: Vec<(i64, i64, String, i64, Option<i64>)> = db
        .prepare(
            "SELECT e.id,e.trigger_id,t.source_kind,e.created_ms,b.delivered_ms FROM trigger_events e
             JOIN triggers t ON t.id=e.trigger_id LEFT JOIN trigger_event_batches b ON b.event=e.id
             WHERE t.source_kind IN ('email','webhook') AND e.state NOT IN ('suppressed','ignored')
               AND e.created_ms>=?1 AND e.created_ms<?2 ORDER BY e.id",
        )?
        .query_map(params![from_ms, to_ms], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut entries: BTreeSet<i64> = BTreeSet::new();
    let mut by_message: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    let (mut to_entry, mut to_delivery, mut to_receiver) = (Vec::new(), Vec::new(), Vec::new());
    for (event, trigger, kind, created_ms, delivered_ms) in events {
        let messages = inbound::event_messages(db, event)?;
        if messages.is_empty() {
            if kind == "webhook" {
                *out.other_webhook_events.entry(trigger).or_default() += 1;
            }
            continue;
        }
        out.inbound_events += 1;
        to_delivery.extend(delivered_ms.map(|at| at - created_ms));
        for (item, message) in messages.iter().enumerate() {
            out.inbound_messages += 1;
            let row: Option<(Option<i64>, String, Option<String>, Option<i64>, bool)> = db
                .prepare_cached(
                    "SELECT entry,disposition,receivers_json,received_ms,resolved_ms IS NOT NULL FROM bot_board_inbound
                     WHERE event=?1 AND item=?2",
                )?
                .query_row(params![event, item as i64], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
                })
                .optional()?;
            let (entry, disposition, receivers, received_ms, resolved) =
                row.unwrap_or((None, String::new(), None, None, false));
            match (disposition.as_str(), entry) {
                ("code", _) => {
                    out.codes_direct += 1;
                    continue;
                }
                (_, Some(_)) => {}
                (disposition, None) => {
                    out.failed += usize::from(disposition == "failed");
                    out.missing += 1;
                    out.missing_events.push(event);
                    continue;
                }
            }
            let Some(found) = entry.map(|id| get_entry(db, id)).transpose()?.flatten() else { continue };
            for id in same_message(db, message)? {
                by_message.entry(inbound::source_key(message)).or_default().insert(id);
            }
            if disposition == "posted" {
                to_entry.push(found.created_ms - created_ms);
            }
            let (receivers, received_ms) = if resolved {
                (receivers.and_then(|text| serde_json::from_str::<Vec<String>>(&text).ok()), received_ms)
            } else {
                inbound::receivers(db, event, Some(message))?.map_or((None, None), |got| (got.bots, got.at_ms))
            };
            to_receiver.extend(received_ms.map(|at| at - created_ms));
            if !entries.insert(found.id) {
                continue;
            }
            match (found.match_state.as_str(), &found.matched_rule, &found.matched_bot) {
                ("reserved", Some(rule), Some(bot)) => {
                    let rule = out.by_rule.entry(rule.clone()).or_default();
                    rule.reserved += 1;
                    match &receivers {
                        Some(got) if got.contains(bot) => rule.equal += 1,
                        Some(_) => {
                            rule.different += 1;
                            rule.different_entries.push(found.id);
                        }
                        None => rule.unknown += 1,
                    }
                    rule.released += usize::from(db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM bot_board_history WHERE entry_id=?1 AND action='released')",
                        [found.id],
                        |row| row.get::<_, bool>(0),
                    )?);
                    rule.different_entries.truncate(IDS);
                }
                ("ambiguous", ..) => out.ambiguous += 1,
                ("no_action", ..) => out.no_action += 1,
                _ => out.unmatched += 1,
            }
        }
    }
    out.entries = entries.len();
    for ids in by_message.values().filter(|ids| ids.len() > 1) {
        out.doubles += ids.len() - 1;
        out.double_entries.extend(ids);
    }
    out.event_to_entry = Spread::of(to_entry);
    out.event_to_delivery = Spread::of(to_delivery);
    out.event_to_receiver = Spread::of(to_receiver);
    let private: Vec<i64> = db
        .prepare(
            "SELECT e.id FROM bot_board_entries e JOIN bot_board_meta m ON m.entry=e.id
             WHERE m.private=1 AND e.created_ms>=?1 AND e.created_ms<?2 ORDER BY e.id",
        )?
        .query_map(params![from_ms, to_ms], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    out.private_entries = private.len();
    let bots = crate::bots::all(db)?;
    for id in private {
        if visible_to_others(db, id, &bots)? {
            out.private_visible_entries.push(id);
        }
    }
    out.private_visible_to_others = out.private_visible_entries.len();
    out.private_visible_entries.truncate(IDS);
    out.missing_events.truncate(IDS);
    out.double_entries.truncate(IDS);
    Ok(out)
}

/// Every entry for this message: the server's, and any a bot posted by hand with the same message id.
fn same_message(db: &Connection, message: &Message) -> rusqlite::Result<Vec<i64>> {
    db.prepare_cached(
        "SELECT id FROM bot_board_entries WHERE source_key=?1
         UNION SELECT e.id FROM bot_board_entries e LEFT JOIN bot_board_meta m ON m.entry=e.id
         WHERE ?2<>'' AND coalesce(m.origin,'bot')='bot' AND ?2 IN (e.message_ref,m.message_ref)",
    )?
    .query_map(params![inbound::source_key(message), message.message_ref], |row| row.get(0))?
    .collect()
}

/// Reads the entry the way every other bot can, and looks through what the board itself wrote to them.
fn visible_to_others(db: &Connection, id: i64, bots: &[Bot]) -> rusqlite::Result<bool> {
    let Some(whole) = view(db, id, Viewer::Person)? else { return Ok(false) };
    let secrets: Vec<&String> = [&whole.sender, &whole.subject, &whole.summary, &whole.link, &whole.message_ref, &whole.thread_id]
        .into_iter()
        .filter(|text| text.chars().count() >= 4)
        .collect();
    let leaks = |text: &str| secrets.iter().any(|secret| text.contains(secret.as_str()) || text.contains(&inbound::quoted(secret)));
    // The table every reader knows, and an older server reads.
    let stored = get_entry(db, id)?.map(|entry| serde_json::to_string(&entry).unwrap_or_default());
    if stored.is_some_and(|text| leaks(&text)) {
        return Ok(true);
    }
    for bot in bots {
        let has = match whole.state.as_str() {
            "open" => whole.reserved_by.as_deref() == Some(&bot.id),
            _ => whole.claimed_by.as_deref() == Some(&bot.id),
        };
        if has {
            continue;
        }
        let detail = get_entry_with_history(db, id, Viewer::Bot(&bot.id))?;
        if detail.is_some_and(|detail| !detail.entry.redacted || leaks(&serde_json::to_string(&detail).unwrap_or_default())) {
            return Ok(true);
        }
    }
    let written: Vec<String> = db
        .prepare_cached(
            "SELECT o.text FROM bot_board_notices n JOIN bot_outbox o ON o.id=n.outbox WHERE n.entry=?1 AND n.kind<>'reserved'
             UNION ALL SELECT text FROM bot_flags WHERE key='board_unclaimed:'||?1",
        )?
        .query_map([id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(written.iter().any(|text| leaks(text)))
}

/// `swarmhub-herdr board-compare --db PATH [--hours N | --from MS --to MS]`. Opens the journal read only.
pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "Usage:\n  swarmhub-herdr board-compare [--db PATH] [--hours N | --from MS [--to MS]]";
    let args: Vec<String> = std::env::args().skip(2).collect();
    let (mut path, mut hours, mut from, mut to) = (None, 24i64, None, crate::history::now());
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        if matches!(flag.as_str(), "--help" | "-h") {
            println!("{USAGE}");
            return Ok(());
        }
        let value = args.next().ok_or(USAGE)?;
        match flag.as_str() {
            "--db" => path = Some(PathBuf::from(value)),
            "--hours" => hours = value.parse::<i64>().ok().filter(|n| (1..=24 * 90).contains(n)).ok_or(USAGE)?,
            "--from" => from = Some(value.parse::<i64>().map_err(|_| USAGE)?),
            "--to" => to = value.parse::<i64>().map_err(|_| USAGE)?,
            _ => return Err(format!("Unknown argument: {flag}\n{USAGE}").into()),
        }
    }
    let path = path
        .or_else(|| std::env::var_os("SWARMHUB_JOURNAL").map(PathBuf::from))
        .ok_or("Provide --db PATH (or set SWARMHUB_JOURNAL).")?;
    let file = if path.is_dir() { path.join("workspace.sqlite3") } else { path };
    let mut db = Connection::open_with_flags(
        &file,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(10))?;
    let tx = db.transaction()?;
    let found = report(&tx, from.unwrap_or(to - hours * 3_600_000), to)?;
    println!("{}", serde_json::to_string_pretty(&found)?);
    Ok(())
}
