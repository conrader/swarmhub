//! Which bot has the server's one browser (`browser_box::holder`): the main bot, unless the main bot or the
//! person gave it to another bot. `bot browser give NAME` / `bot browser take`, and the app's route.

use super::{Bot, Ctx, notes, rules};
use std::path::{Path, PathBuf};

const MAIN_ONLY: &str = "Only the main bot can give the browser to another bot. Ask the main bot or the person.";

/// The workspace's data folder: the journal's.
fn data(ctx: &Ctx<'_>) -> PathBuf {
    ctx.db.path().map(Path::new).and_then(Path::parent).unwrap_or(Path::new(".")).to_path_buf()
}

/// The id of the bot that has the browser now.
pub(crate) fn holder_id(ctx: &Ctx<'_>) -> rusqlite::Result<Option<String>> {
    Ok(crate::browser_box::holder(ctx.db, &data(ctx))?.map(|bot| bot.id))
}

/// What the bot that now has the browser is told; a session started before has no browser tool yet.
pub(crate) fn given_note() -> String {
    format!(
        "{} You now have this server's browser: the swarmhub_browser tools. A session started before now does not have them yet; they come with your next session (the person can choose Start fresh). (The person did not write this now. Answer with one short sentence.)",
        notes::SERVER_LEAD
    )
}

fn taken_note(holder: &Bot) -> String {
    format!(
        "{} You no longer have this server's browser. For anything in a browser, hand it to \"{}\". (The person did not write this now. Answer with one short sentence.)",
        notes::SERVER_LEAD,
        notes::line(&holder.name)
    )
}

/// After anything that can move the browser (a give, a take, a new main bot): tells the new holder it has it
/// and the previous one that it no longer does. The previous holder's calls are refused from now on, and its
/// box stops at the next sweep (`Boxes::sweep`), keeping its profile.
pub(crate) fn moved(ctx: &Ctx<'_>, before: Option<&str>) -> rusqlite::Result<()> {
    let Some(now) = crate::browser_box::holder(ctx.db, &data(ctx))? else { return Ok(()) };
    if before == Some(now.id.as_str()) {
        return Ok(());
    }
    rules::post(ctx, rules::Post { bot: &now.id, text: &given_note(), cause: "notice", ..rules::Post::default() })?;
    if let Some(before) = before
        && super::one(ctx.db, before)?.is_some()
    {
        rules::post(ctx, rules::Post { bot: before, text: &taken_note(&now), cause: "notice", ..rules::Post::default() })?;
    }
    Ok(())
}

/// A removed bot that had the browser: the stored choice goes, and the bot that has it now (the main bot)
/// is told. `held` is who had it before the removal.
pub(crate) fn removed(ctx: &Ctx<'_>, bot: &str, held: Option<&str>) -> rusqlite::Result<()> {
    if held != Some(bot) {
        return Ok(());
    }
    if crate::browser_box::settings(&data(ctx)).bot.as_deref() == Some(bot)
        && let Err(why) = crate::browser_box::set_holder(&data(ctx), None)
    {
        // `holder` skips a removed bot anyway: the main bot has the browser either way.
        eprintln!("Browser Box: could not clear the removed browser bot: {why}");
    }
    moved(ctx, held)
}

/// Gives the browser to `to` (`None`: back to the main bot), from the person or the main bot.
pub(crate) fn give_to(ctx: &Ctx<'_>, to: Option<&Bot>) -> rusqlite::Result<Result<String, String>> {
    let before = holder_id(ctx)?;
    let main = super::main_bot(ctx.db)?;
    // The main bot is the default: naming it stores nothing, so a later main bot has it by itself.
    let stored = to.filter(|bot| main.as_ref().is_none_or(|main| main.id != bot.id)).map(|bot| bot.id.as_str());
    if let Err(why) = crate::browser_box::set_holder(&data(ctx), stored) {
        return Ok(Err(format!("SwarmHub could not save who has the browser: {why}")));
    }
    moved(ctx, before.as_deref())?;
    Ok(Ok(match crate::browser_box::holder(ctx.db, &data(ctx))? {
        Some(bot) => format!(
            "\"{}\" has the browser now. Its box starts the first time it uses it; a session it started before gets the tool with its next session.",
            notes::line(&bot.name)
        ),
        None => "No bot has the browser: there is no main bot.".into(),
    }))
}

/// `bot browser give NAME` / `bot browser take`, which only the main bot may run.
pub(super) fn give(ctx: &Ctx<'_>, caller: &Bot, to: Option<&str>) -> rusqlite::Result<Result<String, String>> {
    if !caller.main {
        return Ok(Err(MAIN_ONLY.into()));
    }
    let Some(to) = to else { return give_to(ctx, None) };
    let wanted = notes::line(to).to_lowercase();
    let bots = super::all(ctx.db)?;
    let found = bots
        .iter()
        .find(|bot| notes::line(&bot.name).to_lowercase() == wanted)
        .or_else(|| bots.iter().find(|bot| bot.agent_name == to || bot.id == to));
    match found {
        Some(bot) => give_to(ctx, Some(bot)),
        None => Ok(Err(format!(
            "No bot named \"{}\" here. `bot list` shows the bots.",
            notes::line(to).chars().take(40).collect::<String>()
        ))),
    }
}

/// The lines about the browser in a bot's standing note: how to use it for the bot that has it, and whom to
/// hand browser work to for every other bot. Nothing while no bot has it.
pub(crate) fn standing(bot: &Bot, holder: Option<&Bot>, cmd: &str) -> String {
    match holder {
        Some(holder) if holder.id == bot.id => "\n- You have a browser: the swarmhub_browser tools (navigate, click, type, screenshot…). It is your own Browser Box; it starts by itself the first time you use it (allow ~30 s). The person can watch or take over from the Desktop tab. If a tool says Browser Box is off, tell them to turn it on in Settings → Servers. If something is off-screen, scroll it into view (or scroll the panel it's in: browser_mouse_move_xy over it, then browser_mouse_wheel); if that's not enough, resize the browser with browser_resize (up to 2560×1600). While the person has taken over, only looking works; when they ask you to go on, browser_take_back ends their take-over.".into(),
        Some(holder) => {
            let name = notes::line(&holder.name);
            format!("\n- You have no browser. For anything in a browser, hand it to \"{name}\" with `{cmd} bot handoff \"{name}\" \"TEXT\"` (or ask the person).")
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{testing, write};

    fn run(history: &crate::history::History, caller: &str, to: Option<&str>) -> Result<String, String> {
        let caller = testing::bot(history, caller);
        write(history, |ctx| give(ctx, &caller, to)).unwrap()
    }

    fn notices(history: &crate::history::History, name: &str) -> Vec<String> {
        let db = history.db().unwrap();
        let mut statement = db.prepare("SELECT text FROM bot_outbox WHERE bot=?1 AND cause='notice' ORDER BY id").unwrap();
        statement.query_map([testing::id_of(name)], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
    }

    fn holder(history: &crate::history::History) -> Option<String> {
        let data = history.file().parent().unwrap();
        crate::browser_box::holder(&history.db().unwrap(), data).unwrap().map(|bot| bot.name)
    }

    #[test]
    fn the_main_bot_gives_the_browser_away_and_takes_it_back() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop", "Infra"]);
        assert_eq!(holder(&history).as_deref(), Some("Jarvis"));
        // Only the main bot may give it.
        assert_eq!(run(&history, "Shop", Some("Shop")), Err(MAIN_ONLY.into()));
        assert_eq!(run(&history, "Shop", None), Err(MAIN_ONLY.into()));
        assert_eq!(holder(&history).as_deref(), Some("Jarvis"));
        assert!(run(&history, "Jarvis", Some("Nobody")).unwrap_err().starts_with("No bot named \"Nobody\""));

        let said = run(&history, "Jarvis", Some("shop")).unwrap();
        assert!(said.starts_with("\"Shop\" has the browser now."), "{said}");
        assert_eq!(holder(&history).as_deref(), Some("Shop"));
        assert_eq!(notices(&history, "Shop"), vec![given_note()]);
        assert!(notices(&history, "Jarvis")[0].contains("You no longer have this server's browser. For anything in a browser, hand it to \"Shop\""));
        // Giving it to the bot that has it tells nobody again.
        run(&history, "Jarvis", Some("Shop")).unwrap();
        assert_eq!(notices(&history, "Shop").len(), 1);

        run(&history, "Jarvis", None).unwrap();
        assert_eq!(holder(&history).as_deref(), Some("Jarvis"));
        assert_eq!(notices(&history, "Jarvis").last(), Some(&given_note()));
        // Back to the main bot stores nothing: a later main bot has it by itself.
        assert_eq!(crate::browser_box::settings(history.file().parent().unwrap()).bot, None);
        assert!(notices(&history, "Infra").is_empty());
    }

    #[test]
    fn a_new_main_bot_has_the_browser_and_is_told() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let before = write(&history, holder_id).unwrap();
        history.db().unwrap().execute("UPDATE bots SET main=(name='Shop'),updated_ms=updated_ms+1", []).unwrap();
        write(&history, |ctx| moved(ctx, before.as_deref())).unwrap();
        assert_eq!(holder(&history).as_deref(), Some("Shop"));
        assert_eq!(notices(&history, "Shop"), vec![given_note()]);
        assert_eq!(notices(&history, "Jarvis").len(), 1);
    }

    #[test]
    fn the_standing_note_names_the_browser_bot() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let (jarvis, shop) = (testing::bot(&history, "Jarvis"), testing::bot(&history, "Shop"));
        let own = standing(&jarvis, Some(&jarvis), "swarmhub-herdr");
        assert!(own.contains("You have a browser: the swarmhub_browser tools"));
        assert!(own.contains("it starts by itself the first time you use it (allow ~30 s)"));
        assert!(own.contains("Desktop tab") && own.contains("Settings → Servers"));
        assert!(own.contains("scroll it into view (or scroll the panel it's in") && own.contains("resize the browser with browser_resize (up to 2560×1600)") && own.contains("browser_take_back"));
        let other = standing(&shop, Some(&jarvis), "swarmhub-herdr");
        assert_eq!(
            other,
            "\n- You have no browser. For anything in a browser, hand it to \"Jarvis\" with `swarmhub-herdr bot handoff \"Jarvis\" \"TEXT\"` (or ask the person)."
        );
        assert_eq!(standing(&shop, None, "swarmhub-herdr"), "");
    }
}
