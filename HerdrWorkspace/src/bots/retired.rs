//! Gemini CLI is retired (`runtimes::GEMINI`). `migrate-retire-gemini.sql` moved the bots that ran it to Antigravity,
//! keeping their name, chat, notes and goals, and left two marks in `bot_state`:
//! - `gemini_retired:<bot>`: `pending` until this server is seen to have Antigravity CLI; `told` once the bot's chat
//!   says, in one line, that it can't start without it. Gone once Antigravity is there or the bot runs something else.
//! - `program_carry:<bot>`: the bot's first Antigravity agent reads the chat so far before its first task
//!   (`quota_fallback::carry_for`), the way a bot does after a switch for a quota. Gone once that agent had a task.
use super::{Ctx, notes, rules};
use rusqlite::{Connection, OptionalExtension, params};

/// Why a moved bot's agent cannot start: the template it moved to is not on this server.
pub(crate) const UNAVAILABLE: &str =
    "Gemini CLI is retired and Antigravity CLI is not set up on this server. Install it or sign in from Settings → Your AIs.";

fn retired_key(bot: &str) -> String {
    format!("gemini_retired:{bot}")
}

fn carry_key(bot: &str) -> String {
    format!("program_carry:{bot}")
}

/// The bot moved off Gemini CLI and its first Antigravity agent has not read its chat yet.
pub(crate) fn carry_pending(db: &Connection, bot: &str) -> bool {
    db.query_row("SELECT 1 FROM bot_state WHERE key=?1", [carry_key(bot)], |_| Ok(()))
        .optional()
        .ok()
        .flatten()
        .is_some()
}

/// The chat was carried over.
pub(crate) fn carried(db: &Connection, bot: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM bot_state WHERE key=?1", [carry_key(bot)])?;
    Ok(())
}

/// The one line a moved bot's chat shows while this server has no Antigravity CLI.
pub(crate) fn line(name: &str) -> String {
    format!(
        "{} moved from Gemini CLI, which Google retired, to Antigravity, but Antigravity CLI is not set up on this server. Install it or sign in from Settings → Your AIs.",
        notes::line(name)
    )
}

/// Whether any bot still waits on its move.
pub(crate) fn any(db: &Connection) -> bool {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key LIKE 'gemini\\_retired:%' ESCAPE '\\'
                       OR key LIKE 'program\\_carry:%' ESCAPE '\\')",
        [],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

/// One look at the moved bots. `available`: this server lists a usable Antigravity template. `fresh`: bots whose
/// running agent is not a retired one and has had its first task, so their chat reached it. Gives the bots whose
/// chat was told now that Antigravity is missing.
pub(crate) fn sweep(ctx: &Ctx<'_>, available: bool, fresh: &[String]) -> rusqlite::Result<Vec<String>> {
    for bot in fresh {
        carried(ctx.db, bot)?;
    }
    let marks = ctx
        .db
        .prepare("SELECT substr(key,16),value FROM bot_state WHERE key LIKE 'gemini\\_retired:%' ESCAPE '\\'")?
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut told = Vec::new();
    for (id, state) in marks {
        let bot = super::one(ctx.db, &id)?;
        let moved = bot.as_ref().is_some_and(|bot| bot.template == crate::runtimes::ANTIGRAVITY_TEMPLATE);
        if available || !moved {
            ctx.db.execute("DELETE FROM bot_state WHERE key=?1", [retired_key(&id)])?;
            continue;
        }
        if state != "pending" {
            continue;
        }
        let Some(bot) = bot else { continue };
        // A line in the bot's chat with its unread mark; no notification.
        rules::entry(
            ctx,
            &bot.id,
            "notice",
            &line(&bot.name),
            rules::About { code: Some("gemini_retired"), ..rules::About::default() },
            true,
            false,
        )?;
        ctx.db.execute("UPDATE bot_state SET value='told' WHERE key=?1", params![retired_key(&id)])?;
        told.push(bot.id);
    }
    Ok(told)
}

#[cfg(test)]
mod tests {
    use super::super::{Registration, Settings, register, testing};
    use super::*;

    /// A journal where `Gem` ran Gemini CLI before this version: its chat, notes and goal are saved, and the
    /// workspace database is then opened by this version, which runs the migration.
    fn before_the_move() -> (tempfile::TempDir, crate::History, String) {
        let (scratch, history) = testing::journal(&["Main", "Gem"]);
        let gem = testing::bot(&history, "Gem");
        let key = testing::session(&history, "Gem", "t1");
        crate::history::publish_reply(history.file(), &key, "Gemini CLI", "The parser is half done.", None).unwrap();
        let db = history.db().unwrap();
        // As a version that still took Gemini CLI saved it.
        db.execute(
            "UPDATE bots SET template='swarmhub-gemini',model='gemini-2.5-pro',instructions='Keep the parser fast.' WHERE id=?1",
            [&gem.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_state(key,value) VALUES('settings',?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [r#"{"fallback_models":[{"template":"swarmhub-gemini","model":"pro"},{"template":"swarmhub-codex","model":"gpt-6.2-sol"}],"default_models":{"gemini":"pro","codex":"gpt-6.2-sol"}}"#],
        )
        .unwrap();
        drop(db);
        (scratch, history, key)
    }

    fn migrate(history: &crate::History) {
        let db = crate::history::connection(history.file()).unwrap();
        db.execute_batch(include_str!("../migrate-retire-gemini.sql")).unwrap();
    }

    #[test]
    fn the_migration_moves_gemini_bots_to_antigravity_and_keeps_what_they_had() {
        let (_scratch, history, key) = before_the_move();
        let before = testing::bot(&history, "Gem");
        let main_before = testing::bot(&history, "Main");
        migrate(&history);
        migrate(&history);
        let db = crate::history::connection(history.file()).unwrap();
        let gem = testing::bot(&history, "Gem");
        assert_eq!((gem.template.as_str(), gem.model.as_str()), ("swarmhub-antigravity", ""), "the program's default model");
        assert_eq!((gem.name.as_str(), gem.agent_name.as_str(), gem.instructions.as_str()),
                   (before.name.as_str(), before.agent_name.as_str(), "Keep the parser fast."));
        assert!(gem.revision > before.revision, "the app reads the move as a change made on the server");
        assert_eq!(testing::bot(&history, "Main").template, main_before.template, "other bots stay");
        // Its chat stays under the same agent name.
        let replies: i64 = db
            .query_row("SELECT count(*) FROM journal WHERE agent=?1 AND kind='reply'", [&gem.agent_name], |r| r.get(0))
            .unwrap();
        assert_eq!(replies, 1);
        assert!(carry_pending(&db, &gem.id) && !carry_pending(&db, &main_before.id));
        // The fleet's lists name Gemini CLI no more.
        let set = Settings::load(&db).unwrap();
        assert_eq!(set.fallback_models.iter().map(|m| m.template.as_str()).collect::<Vec<_>>(), ["swarmhub-codex"]);
        assert!(!set.default_models.contains_key("gemini") && set.default_models["codex"] == "gpt-6.2-sol");
        assert!(set.problem().is_none());

        // Its first Antigravity agent reads the chat so far first, once.
        let fresh = testing::session(&history, "Gem", "t2");
        assert_ne!(fresh, key);
        db.execute("UPDATE journal SET text='' WHERE launch_key=?1", [&fresh]).unwrap();
        let carry = super::super::quota_fallback::carry_for(&db, &gem, &fresh, 16_384).expect("a carry-over");
        assert!(carry.contains("You: The parser is half done."), "{carry}");
        carried(&db, &gem.id).unwrap();
        assert_eq!(super::super::quota_fallback::carry_for(&db, &gem, &fresh, 16_384), None);
    }

    #[test]
    fn a_moved_bot_says_once_in_its_chat_when_antigravity_is_missing() {
        let (_scratch, history, _key) = before_the_move();
        migrate(&history);
        let set = Settings { timezone: "UTC".into(), ..Settings::default() };
        let gem = testing::bot(&history, "Gem");
        let notices = || -> Vec<(String, bool, bool)> {
            crate::history::connection(history.file())
                .unwrap()
                .prepare("SELECT text,unread,notify FROM bot_history WHERE code='gemini_retired' ORDER BY id")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(testing::at(&history, 5_000, &set, |ctx| sweep(ctx, false, &[])), [gem.id.clone()]);
        assert!(testing::at(&history, 6_000, &set, |ctx| sweep(ctx, false, &[])).is_empty(), "said once");
        let said = notices();
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].0, "Gem moved from Gemini CLI, which Google retired, to Antigravity, but Antigravity CLI is not set up on this server. Install it or sign in from Settings → Your AIs.");
        assert!(!said[0].0.contains('\n'));
        assert!(said[0].1 && !said[0].2, "unread in the sidebar, no notification");
        // Once Antigravity is there, the mark goes; its first agent then had its first task.
        testing::at(&history, 7_000, &set, |ctx| sweep(ctx, true, &[gem.id.clone()]));
        let db = crate::history::connection(history.file()).unwrap();
        assert!(!any(&db));
    }

    #[test]
    fn no_bot_is_created_on_or_moved_to_gemini_cli() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let main = testing::bot(&history, "Main");
        let db = crate::history::connection(history.file()).unwrap();
        let refused = register(
            &db,
            &Registration { id: "new-gem".into(), name: Some("Gem".into()), template: Some("swarmhub-gemini".into()), ..Default::default() },
            1_000,
        )
        .unwrap();
        assert_eq!(refused.unwrap_err(), super::super::Refused::Invalid(crate::runtimes::GEMINI_RETIRED.into()));
        let moved = register(&db, &Registration { id: main.id.clone(), template: Some("gemini".into()), ..Default::default() }, 2_000).unwrap();
        assert!(moved.is_err(), "an existing bot is not moved to it either");
        assert!(crate::runtimes::GEMINI_RETIRED.contains("Antigravity"));
        let fleet = Settings {
            fallback_models: vec![super::super::FallbackModel { template: "swarmhub-gemini".into(), model: "pro".into() }],
            ..Settings::default()
        };
        assert!(fleet.problem().unwrap().contains("Antigravity"));
    }
}
