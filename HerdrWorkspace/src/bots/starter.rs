//! The starter team the main bot may suggest, each bot at most once and never created without the person's yes:
//! an **Operator** for the Browser Box while the main bot still holds it itself, and, only once a mail or chat
//! account is connected, a **Comms** bot that puts incoming messages on the Message Board and routes them.
//!
//! The offers ride in the main bot's volatile notes (`launch_dynamic_note`), so its cached standing prefix stays the
//! same. What was already asked is read from the recorded `choices` cards (`card_life`): the offer has the main bot
//! keep two product names in its card, in whatever language it writes, and such a card ends the offer for good,
//! however it was answered (yes, no, or not at all). Nothing is tied to the setup window.

use super::{Bot, Ctx, notes, rules};
use rusqlite::{Connection, params};

/// How every offer starts. `without_offers` finds them by it.
const LEAD: &str = "- Starter offer, once:";
/// `bot_state` key: a running main bot was told that a channel is connected.
const COMMS_TOLD: &str = "starter_comms_told";

/// Words in a bot's name that say it already does the job.
const OPERATOR_NAMES: &[&str] = &["operator", "browser"];
const COMMS_NAMES: &[&str] = &["comms", "communication", "communications", "inbox", "mail", "email", "messages", "messaging"];

/// The names a card must hold to count as the offer. They are product names, so they are not translated.
const OPERATOR_CARD: [&str; 2] = ["Operator", "Browser Box"];
const COMMS_CARD: [&str; 2] = ["Comms", "Message Board"];

fn operator_offer(cmd: &str) -> String {
    format!(
        "{LEAD} no bot but you uses the Browser Box. Early in this chat, after answering the person, say briefly that a dedicated Operator bot can take browser tasks, logins and web workflows out of this chat, and ask with one `choices` card in their language: create it, give the Browser Box to another bot, or skip. Keep the words \"Operator\" and \"Browser Box\" in its question. Create nothing without a yes; on a yes `bot_create`, then `{cmd} bot browser give \"Operator\"`. If they said no or did not answer, drop it for good."
    )
}

fn comms_offer() -> String {
    format!(
        "{LEAD} a mail or chat account is connected and no bot looks after incoming messages. After answering the person, say briefly that a dedicated Comms bot can receive them, post them to the Message Board and route each to the right bot, and ask with one `choices` card in their language: create it, or skip. Keep the words \"Comms\" and \"Message Board\" in its question. Create nothing without a yes; on a yes `bot_create`, then `bot_rights_set`, `board_mode` and `board_route_add`. If they said no or did not answer, drop it for good."
    )
}

fn named(bot: &Bot, words: &[&str]) -> bool {
    bot.name.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|word| words.contains(&word))
}

/// Whether a `choices` card with both names was ever put to the person, by any bot and with any answer.
fn asked(db: &Connection, names: [&str; 2]) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_cards WHERE kind='choice'
             AND question||' '||coalesce(options,'') LIKE '%'||?1||'%'
             AND question||' '||coalesce(options,'') LIKE '%'||?2||'%')",
        params![names[0], names[1]],
        |row| row.get(0),
    )
}

/// Whether a mail or chat account is connected and switched on.
fn channel_connected(db: &Connection) -> rusqlite::Result<bool> {
    if crate::gmail_integration::has_enabled_gmail_accounts(db)? {
        return Ok(true);
    }
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE enabled=1 AND status='connected')
             OR EXISTS(SELECT 1 FROM telegram_accounts WHERE enabled=1 AND status='connected')
             OR EXISTS(SELECT 1 FROM line_accounts WHERE enabled=1 AND status='connected')
             OR EXISTS(SELECT 1 FROM wechat_accounts WHERE enabled=1 AND status='connected')
             OR EXISTS(SELECT 1 FROM messenger_accounts WHERE enabled=1 AND status='connected')",
        [],
        |row| row.get(0),
    )
}

/// Whether incoming messages are already looked after: the board takes them in, a route is confirmed, or a bot
/// other than the main bot posts them there itself.
fn board_in_use(db: &Connection) -> rusqlite::Result<bool> {
    use super::board::inbound::{Mode, mode, routes};
    if mode(db)? != Mode::Off || !routes(db)?.is_empty() {
        return Ok(true);
    }
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_board_entries e JOIN bots b ON b.id=e.posted_by
             WHERE b.main=0 AND b.removed_ms IS NULL
               AND NOT EXISTS(SELECT 1 FROM bot_board_meta m WHERE m.entry=e.id AND m.origin='server'))",
        [],
        |row| row.get(0),
    )
}

/// Only the main bot creates bots, and only while the person lets it take initiative.
fn may_offer(bot: &Bot) -> bool {
    bot.main && bot.takes_initiative
}

fn operator_open(db: &Connection, bot: &Bot, all: &[Bot], holder: Option<&Bot>) -> rusqlite::Result<bool> {
    Ok(may_offer(bot)
        && holder.is_some_and(|holder| holder.id == bot.id)
        && !all.iter().any(|other| other.id != bot.id && named(other, OPERATOR_NAMES))
        && !asked(db, OPERATOR_CARD)?)
}

fn comms_open(db: &Connection, bot: &Bot, all: &[Bot]) -> rusqlite::Result<bool> {
    Ok(may_offer(bot)
        && !all.iter().any(|other| other.id != bot.id && named(other, COMMS_NAMES))
        && channel_connected(db)?
        && !board_in_use(db)?
        && !asked(db, COMMS_CARD)?)
}

/// The offers that are still open for `bot`, one line each; empty for every bot but the main bot.
pub(crate) fn offers(
    db: &Connection,
    bot: &Bot,
    all: &[Bot],
    holder: Option<&Bot>,
    cmd: &str,
) -> rusqlite::Result<String> {
    let mut lines = Vec::new();
    if operator_open(db, bot, all, holder)? {
        lines.push(operator_offer(cmd));
    }
    if comms_open(db, bot, all)? {
        lines.push(comms_offer());
    }
    Ok(lines.join("\n"))
}

/// `dynamic` without the offers, or `None` when it holds none: in a first task that is too full they go before
/// the rest of the current state does, and come back with the next session.
pub(crate) fn without_offers(dynamic: &str) -> Option<String> {
    if !dynamic.lines().any(|line| line.starts_with(LEAD)) {
        return None;
    }
    let kept: Vec<&str> = dynamic.lines().filter(|line| !line.starts_with(LEAD)).collect();
    if kept.iter().all(|line| line.trim().is_empty() || *line == notes::DYNAMIC_LEAD) {
        Some(String::new())
    } else {
        Some(kept.join("\n"))
    }
}

/// Record that the current launch already received the Comms offer in its launch notes so `tick`
/// does not enqueue a duplicate deferred notice while Turn 1 is still running.
pub(crate) fn note_launch_offers(db: &Connection, bot_id: &str, launch_key: &str) -> rusqlite::Result<()> {
    let Some(bot) = super::one(db, bot_id)? else {
        return Ok(());
    };
    if !bot.main {
        return Ok(());
    }
    if comms_open(db, &bot, &super::all(db)?)? {
        db.execute(
            "INSERT OR REPLACE INTO bot_state(key,value) VALUES(?1,?2)",
            params![COMMS_TOLD, launch_key],
        )?;
    }
    Ok(())
}

/// A main bot whose session already runs read its notes before the channel was connected: it is told once, with its
/// next task. A main bot without a session reads the offer in its launch notes. If workspace state changes before
/// a deferred notice is delivered (channel disconnected, Comms bot created, board enabled), withdraw it.
pub(crate) fn tick(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    let Some(main) = super::main_bot(ctx.db)? else {
        return Ok(());
    };
    let open = !main.sleeping && comms_open(ctx.db, &main, &super::all(ctx.db)?)?;
    if !open {
        let withdrawn = ctx.db.execute(
            "DELETE FROM bot_outbox WHERE bot=?1 AND state='deferred' AND cause='notice' AND text LIKE ?2",
            params![main.id, format!("%{LEAD}%{}%", COMMS_CARD[0])],
        )?;
        if withdrawn > 0 {
            ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [COMMS_TOLD])?;
        }
        return Ok(());
    }
    if main.noted_launch.is_none() {
        return Ok(());
    }
    let told: bool =
        ctx.db.query_row("SELECT EXISTS(SELECT 1 FROM bot_state WHERE key=?1)", [COMMS_TOLD], |row| row.get(0))?;
    if told {
        return Ok(());
    }
    let text = format!(
        "{} Unless you already made this offer:\n{}\n(The person did not write this now.)",
        notes::SERVER_LEAD,
        comms_offer()
    );
    rules::post(ctx, rules::Post { bot: &main.id, text: &text, cause: "notice", deferred: true, ..rules::Post::default() })?;
    ctx.db.execute("INSERT OR REPLACE INTO bot_state(key,value) VALUES(?1,?2)", params![COMMS_TOLD, ctx.now.to_string()])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{self, Settings, browser, testing};
    use crate::history::History;

    const NOW: i64 = 1_800_000_000_000;
    const OPERATOR: &str = "a dedicated Operator bot";
    const COMMS: &str = "a dedicated Comms bot";

    /// What the main bot of this workspace is offered now.
    fn hints(history: &History, name: &str) -> String {
        let db = history.db().unwrap();
        let holder = crate::browser_box::holder(&db, history.file().parent().unwrap()).unwrap();
        let bot = bots::one(&db, &testing::id_of(name)).unwrap().unwrap();
        offers(&db, &bot, &bots::all(&db).unwrap(), holder.as_ref(), "swarmhub-herdr").unwrap()
    }

    fn gmail(history: &History, enabled: bool) {
        history.db().unwrap().execute(
            "INSERT INTO gmail_accounts(id,email,label,scopes,enabled,vault_token_key,created_ms,updated_ms)
             VALUES('gm1','work@example.com','Work','modify',?1,'k_gm1',100,100)",
            [enabled],
        ).unwrap();
    }

    fn whatsapp(history: &History, status: &str) {
        history.db().unwrap().execute(
            "INSERT INTO whatsapp_accounts(id,label,status,enabled,created_ms,updated_ms) VALUES('wa1','Personal',?1,1,100,100)",
            [status],
        ).unwrap();
    }

    /// The main bot's reply holds this card.
    fn card(history: &History, key: &str, text: &str) {
        crate::history::publish_reply(history.file(), key, "Agent", text, None).unwrap();
        let reply: i64 = history.db().unwrap().query_row("SELECT max(id) FROM journal", [], |row| row.get(0)).unwrap();
        let main = testing::bot(history, "Main");
        let added = testing::at(history, NOW, &Settings::default(), |ctx| {
            crate::bots::card_life::record(ctx, &main, key, reply, text)
        });
        assert_eq!(added, 1);
    }

    #[test]
    fn a_fresh_workspace_is_offered_an_operator_and_no_comms_bot() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let said = hints(&history, "Main");
        assert!(said.contains(OPERATOR), "{said}");
        assert!(!said.contains("Comms") && !said.contains("Message Board"), "{said}");
        for rule in ["one `choices` card in their language", "give the Browser Box to another bot, or skip",
                     "Create nothing without a yes", "drop it for good", "swarmhub-herdr bot browser give \"Operator\""] {
            assert!(said.contains(rule), "{rule}: {said}");
        }
        // An account that is switched off, or was never paired, is not a connected channel.
        gmail(&history, false);
        whatsapp(&history, "disconnected");
        assert!(!hints(&history, "Main").contains(COMMS));
    }

    #[test]
    fn a_connected_channel_brings_the_comms_offer() {
        let (_scratch, history) = testing::journal(&["Main"]);
        gmail(&history, true);
        assert!(hints(&history, "Main").contains(COMMS));

        let (_scratch, history) = testing::journal(&["Main"]);
        whatsapp(&history, "connected");
        let said = hints(&history, "Main");
        assert!(said.contains(COMMS) && said.contains(OPERATOR), "{said}");

        for (table, extra) in [("telegram_accounts", "bot_api"), ("line_accounts", "messaging_api"),
                               ("wechat_accounts", "wecom"), ("messenger_accounts", "page_api")] {
            let (_scratch, history) = testing::journal(&["Main"]);
            history.db().unwrap().execute(
                &format!("INSERT INTO {table}(id,mode,status,enabled,created_ms,updated_ms) VALUES('a1',?1,'connected',1,100,100)"),
                [extra],
            ).unwrap();
            assert!(hints(&history, "Main").contains(COMMS), "{table}");
        }
    }

    #[test]
    fn a_bot_that_has_the_job_ends_the_offer() {
        let (_scratch, history) = testing::journal(&["Main", "Operator", "Comms"]);
        gmail(&history, true);
        assert_eq!(hints(&history, "Main"), "");

        // Any other bot that was given the Browser Box counts, whatever its name.
        let (_scratch, history) = testing::journal(&["Main", "Shop"]);
        assert!(hints(&history, "Main").contains(OPERATOR));
        let shop = testing::bot(&history, "Shop");
        bots::write(&history, |ctx| browser::give_to(ctx, Some(&shop))).unwrap().unwrap();
        assert_eq!(hints(&history, "Main"), "");
    }

    #[test]
    fn a_board_in_use_ends_the_comms_offer() {
        let (_scratch, history) = testing::journal(&["Main", "Shop"]);
        gmail(&history, true);
        assert!(hints(&history, "Main").contains(COMMS));
        history.db().unwrap().execute(
            "INSERT INTO bot_board_routes(channel,bot,created_by,created_ms) VALUES('gmail','shop-id','main-id',100)", [],
        ).unwrap();
        assert!(!hints(&history, "Main").contains(COMMS));
        history.db().unwrap().execute("UPDATE bot_board_routes SET removed_ms=200", []).unwrap();
        assert!(hints(&history, "Main").contains(COMMS));

        bots::write(&history, |ctx| crate::bots::board::inbound::save_mode(ctx, "main-id", crate::bots::board::inbound::Mode::Beside)).unwrap();
        assert!(!hints(&history, "Main").contains(COMMS));
        bots::write(&history, |ctx| crate::bots::board::inbound::save_mode(ctx, "main-id", crate::bots::board::inbound::Mode::Off)).unwrap();
        assert!(hints(&history, "Main").contains(COMMS));

        // Server-originated entries and posts by removed bots do not suppress the Comms offer.
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO bot_board_entries(id,channel,sender,subject,summary,posted_by,created_ms,updated_ms,state)
                 VALUES(1,'gmail','a@b.com','Hi','Body','shop-id',100,100,'open')",
                [],
            ).unwrap();
            db.execute(
                "INSERT INTO bot_board_meta(entry,origin,private,updated_ms) VALUES(1,'server',0,100)",
                [],
            ).unwrap();
        }
        assert!(hints(&history, "Main").contains(COMMS), "server-originated entry must not suppress offer");

        // A live non-main bot's own board post suppresses the Comms offer; removing that bot re-opens it.
        history.db().unwrap().execute(
            "INSERT INTO bot_board_entries(id,channel,sender,subject,summary,posted_by,created_ms,updated_ms,state)
             VALUES(2,'gmail','c@d.com','Hi2','Body2','shop-id',101,101,'open')",
            [],
        ).unwrap();
        assert!(!hints(&history, "Main").contains(COMMS), "non-main bot posting to board suppresses offer");
        history.db().unwrap().execute("UPDATE bots SET removed_ms=200 WHERE id='shop-id'", []).unwrap();
        assert!(hints(&history, "Main").contains(COMMS), "removed bot's post must not suppress offer");
    }

    #[test]
    fn each_offer_is_asked_once_in_any_language_and_never_after_a_no() {
        let (_scratch, history) = testing::journal(&["Main"]);
        gmail(&history, true);
        let key = testing::session(&history, "Main", "t1");
        // A card about something else changes nothing.
        card(&history, &key, "```choices\nWhich invoice first?\n- March\n- April\n```");
        assert!(hints(&history, "Main").contains(OPERATOR));

        card(&history, &key, "```choices\n¿Creo un bot Operator para el Browser Box?\n- Sí\n- Ahora no\nrecommended: Sí\n```");
        let said = hints(&history, "Main");
        assert!(!said.contains(OPERATOR) && said.contains(COMMS), "{said}");

        card(&history, &key, "```choices\nSoll ich einen Comms-Bot für das Message Board anlegen?\n- Ja\n- Nein\nrecommended: Ja\n```");
        assert_eq!(hints(&history, "Main"), "");
        // Whatever became of the cards, the person was asked.
        for state in ["answered", "answered_in_chat", "out_of_date", "withdrawn"] {
            history.db().unwrap().execute("UPDATE bot_cards SET state=?1", [state]).unwrap();
            assert_eq!(hints(&history, "Main"), "", "{state}");
        }
    }

    #[test]
    fn only_a_main_bot_with_initiative_offers() {
        let (_scratch, history) = testing::journal(&["Main", "Shop"]);
        gmail(&history, true);
        assert_eq!(hints(&history, "Shop"), "");
        history.db().unwrap().execute("UPDATE bots SET takes_initiative=0 WHERE id='main-id'", []).unwrap();
        assert_eq!(hints(&history, "Main"), "");
    }

    #[test]
    fn a_running_main_bot_is_told_once_when_a_channel_is_connected() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let step = |at: i64| testing::at(&history, at, &Settings::default(), tick);
        let told = || -> Vec<(String, String)> {
            let db = history.db().unwrap();
            let mut rows = db.prepare("SELECT state,text FROM bot_outbox WHERE bot='main-id' ORDER BY id").unwrap();
            rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().map(Result::unwrap).collect()
        };
        // Without a session the launch notes say it.
        gmail(&history, true);
        step(NOW);
        assert!(told().is_empty());

        // Start session t1 before any channel is connected so launch notes did not offer Comms yet.
        history.db().unwrap().execute("UPDATE gmail_accounts SET enabled=0", []).unwrap();
        let key = testing::session(&history, "Main", "t1");
        bots::noted(&history, "main-id", &key).unwrap();
        step(NOW + 1);
        assert!(told().is_empty(), "nothing before a channel is connected");

        history.db().unwrap().execute("UPDATE gmail_accounts SET enabled=1", []).unwrap();
        step(NOW + 2);
        step(NOW + 3);
        let rows = told();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "deferred", "it does not start a turn of its own");
        assert!(rows[0].1.starts_with(notes::SERVER_LEAD) && rows[0].1.contains(COMMS), "{}", rows[0].1);

        // If the channel is disconnected before delivery, withdraw the stale deferred notice.
        history.db().unwrap().execute("UPDATE gmail_accounts SET enabled=0", []).unwrap();
        step(NOW + 4);
        assert!(told().is_empty(), "stale deferred Comms notice must be withdrawn when channel disconnects");

        // If a channel is already connected when a session starts (noted), tick must not double-enqueue.
        history.db().unwrap().execute("UPDATE gmail_accounts SET enabled=1", []).unwrap();
        let key2 = testing::session(&history, "Main", "t2");
        bots::noted(&history, "main-id", &key2).unwrap();
        step(NOW + 5);
        assert!(told().is_empty(), "channel connected before launch must not trigger duplicate deferred notice");
    }

    #[tokio::test]
    async fn the_launch_notes_carry_the_offers_and_the_standing_notes_do_not() {
        // Fresh single-bot workspace: launch dynamic note includes DYNAMIC_LEAD header and strips cleanly.
        let (scratch_solo, solo) = testing::journal(&["Main"]);
        let w_solo = crate::bots::desk::tests::test_workspace(&solo, scratch_solo.path().join("no-core.sock"));
        let solo_main = bots::launch_dynamic_note(&w_solo, &testing::bot(&solo, "Main").agent_name).unwrap().unwrap();
        assert!(solo_main.starts_with(notes::DYNAMIC_LEAD), "{solo_main}");
        assert!(solo_main.contains(OPERATOR) && !solo_main.contains(COMMS), "{solo_main}");
        let solo_stripped = without_offers(&solo_main).expect("starter offer should strip");
        assert!(!solo_stripped.contains(OPERATOR) && !solo_stripped.contains(LEAD), "{solo_stripped}");
        let header_only = format!("{}\n{}", notes::DYNAMIC_LEAD, hints(&solo, "Main"));
        assert_eq!(without_offers(&header_only).as_deref(), Some(""), "header-only remainder strips to empty");

        let (scratch, history) = testing::journal(&["Main", "Shop"]);
        let w = crate::bots::desk::tests::test_workspace(&history, scratch.path().join("no-core.sock"));
        let agent = |name: &str| testing::bot(&history, name).agent_name;
        let main = bots::launch_dynamic_note(&w, &agent("Main")).unwrap().unwrap();
        assert!(main.contains(OPERATOR) && !main.contains(COMMS), "{main}");
        let standing = bots::launch_note(&w, &agent("Main")).unwrap().unwrap().1;
        assert!(!standing.contains(LEAD));
        gmail(&history, true);
        let main = bots::launch_dynamic_note(&w, &agent("Main")).unwrap().unwrap();
        assert!(main.contains(OPERATOR) && main.contains(COMMS), "{main}");
        assert_eq!(bots::launch_note(&w, &agent("Main")).unwrap().unwrap().1, standing);
        assert!(!bots::launch_dynamic_note(&w, &agent("Shop")).unwrap().unwrap_or_default().contains(LEAD));
    }

    #[test]
    fn a_full_first_task_loses_the_offers_before_the_current_state() {
        let state = format!("{}\n- Other bots here now: \"Shop\".", notes::DYNAMIC_LEAD);
        let dynamic = format!("{state}\n{}\n{}", operator_offer("swarmhub-herdr"), comms_offer());
        assert_eq!(without_offers(&dynamic).as_deref(), Some(state.as_str()));
        assert_eq!(without_offers(&state), None);

        for instructions in ["", "Be brief."] {
            let fits = crate::warm::first_message_with_dynamic("Hello", instructions, &[], Some(&dynamic), false).unwrap();
            assert!(fits.contains(OPERATOR) && fits.contains(COMMS));
            let task = "t".repeat(crate::core::MAX_TASK_BYTES - state.len() - 400);
            let full = crate::warm::first_message_with_dynamic(&task, instructions, &[], Some(&dynamic), false).unwrap();
            assert!(full.contains("Other bots here now") && !full.contains("Starter offer"), "{instructions:?}");
        }
        // They are read at every start until asked, beside the main bot's long Browser Box note.
        for offer in [operator_offer("swarmhub-herdr"), comms_offer()] {
            assert!(offer.len() <= 700, "{} bytes", offer.len());
            assert!(!offer.contains('\n'));
        }
    }
}
