//! Which bot has the server's one browser (`browser_box::holder`): the main bot, unless the person chose another
//! bot in the app (Settings → Browser Box, the route `POST /api/browser-box/bot`). No bot can move it: the
//! holder changes only when the person changes it, so it is always in one place.

use super::{Bot, Ctx, notes, rules};
use std::path::{Path, PathBuf};

/// What a bot is told when it tries to move the browser (`bot browser …`): only the person chooses the browser bot.
pub(crate) const PERSON_ONLY: &str = "Only the person can choose which bot holds the Browser Box (Settings → Browser Box).";

/// Who changed the holder, as `browser-box.json` and the log record it.
pub(crate) const BY_PERSON: &str = "the person (POST /api/browser-box/bot)";
const BY_REMOVAL: &str = "the workspace (the browser bot was removed)";

/// The one line every bot reads about the browser: in its standing note, the fleet note and a refused call.
pub(crate) fn holds(name: &str) -> String {
    let name = notes::line(name);
    format!("{name} holds the Browser Box; hand browser work to {name}")
}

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
        "{} You no longer have this server's browser. {}. (The person did not write this now. Answer with one short sentence.)",
        notes::SERVER_LEAD,
        holds(&holder.name)
    )
}

/// After anything that can move the browser (the person's choice, a new main bot): tells the new holder it has it
/// and the previous one that it no longer does. The previous holder's calls are refused from now on, and its
/// box stops at the next sweep (`Boxes::sweep`), keeping its profile.
pub(crate) fn moved(ctx: &Ctx<'_>, before: Option<&str>) -> rusqlite::Result<()> {
    let now = crate::browser_box::holder(ctx.db, &data(ctx))?;
    if before == now.as_ref().map(|bot| bot.id.as_str()) {
        return Ok(());
    }
    crate::browser_box::chrome::holder_changed(ctx.db)?;
    let Some(now) = now else { return Ok(()) };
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
        && let Err(why) = crate::browser_box::set_holder(&data(ctx), None, BY_REMOVAL)
    {
        // `holder` skips a removed bot anyway: the main bot has the browser either way.
        eprintln!("Browser Box: could not clear the removed browser bot: {why}");
    }
    moved(ctx, held)
}

/// Gives the browser to `to` (`None`: back to the main bot). The person's choice only: the app's route, behind the
/// workspace access token (`main::local_browser`), is its one caller; a bot's `bot browser …` is refused (`desk`).
pub(crate) fn give_to(ctx: &Ctx<'_>, to: Option<&Bot>) -> rusqlite::Result<Result<String, String>> {
    let before = holder_id(ctx)?;
    let main = super::main_bot(ctx.db)?;
    // The main bot is the default: naming it stores nothing, so a later main bot has it by itself.
    let stored = to.filter(|bot| main.as_ref().is_none_or(|main| main.id != bot.id)).map(|bot| bot.id.as_str());
    if let Err(why) = crate::browser_box::set_holder(&data(ctx), stored, BY_PERSON) {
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

/// The lines about the browser in a bot's standing note: how to use it for the bot that has it, and whom to
/// hand browser work to for every other bot. Nothing while no bot has it.
pub(crate) fn standing(bot: &Bot, holder: Option<&Bot>, cmd: &str) -> String {
    match holder {
        Some(holder) if holder.id == bot.id => "\n- You have a browser: the swarmhub_browser tools (navigate, click, type, screenshot…). It is your own Browser Box; it starts by itself the first time you use it (allow ~30 s). The person can watch or take over from the Desktop tab. If a tool says Browser Box is off, tell them to turn it on in Settings → Servers. If something is off-screen, scroll it into view (or scroll the panel it's in: browser_mouse_move_xy over it, then browser_mouse_wheel); if that's not enough, resize the browser with browser_resize (up to 2560×1600). While the person has taken over, only looking works; when they ask you to go on, browser_take_back ends their take-over.".into(),
        Some(holder) => {
            let name = notes::line(&holder.name);
            format!("\n- You have no browser. {}: `{cmd} bot handoff \"{name}\" \"TEXT\"`. Only the person chooses which bot holds it.", holds(&holder.name))
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{testing, write};

    fn choose(history: &crate::history::History, to: Option<&str>) -> Result<String, String> {
        let to = to.map(|name| testing::bot(history, name));
        write(history, |ctx| give_to(ctx, to.as_ref())).unwrap()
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
    fn the_main_bot_holds_the_browser_by_default() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop", "Infra"]);
        assert_eq!(holder(&history).as_deref(), Some("Jarvis"));
        assert_eq!(crate::browser_box::settings(history.file().parent().unwrap()).bot, None);
    }

    #[test]
    fn the_person_moves_the_browser_and_the_bots_are_told() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop", "Infra"]);
        let said = choose(&history, Some("Shop")).unwrap();
        assert!(said.starts_with("\"Shop\" has the browser now."), "{said}");
        assert_eq!(holder(&history).as_deref(), Some("Shop"));
        assert_eq!(notices(&history, "Shop"), vec![given_note()]);
        let taken = &notices(&history, "Jarvis")[0];
        assert!(taken.contains("You no longer have this server's browser. Shop holds the Browser Box; hand browser work to Shop."), "{taken}");
        // Choosing the bot that has it tells nobody again.
        choose(&history, Some("Shop")).unwrap();
        assert_eq!(notices(&history, "Shop").len(), 1);

        choose(&history, None).unwrap();
        assert_eq!(holder(&history).as_deref(), Some("Jarvis"));
        assert_eq!(notices(&history, "Jarvis").last(), Some(&given_note()));
        // Back to the main bot stores nothing: a later main bot has it by itself. Who changed it, and when, is kept.
        let set = crate::browser_box::settings(history.file().parent().unwrap());
        assert_eq!((set.bot, set.bot_by.as_deref()), (None, Some(BY_PERSON)));
        assert!(set.bot_at_ms.is_some_and(|ms| ms > 0));
        assert!(notices(&history, "Infra").is_empty());
    }

    #[test]
    fn the_holder_line_is_the_same_everywhere() {
        assert_eq!(holds("Jarvis"), "Jarvis holds the Browser Box; hand browser work to Jarvis");
        assert_eq!(PERSON_ONLY, "Only the person can choose which bot holds the Browser Box (Settings → Browser Box).");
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
            "\n- You have no browser. Jarvis holds the Browser Box; hand browser work to Jarvis: `swarmhub-herdr bot handoff \"Jarvis\" \"TEXT\"`. Only the person chooses which bot holds it."
        );
        assert_eq!(standing(&shop, None, "swarmhub-herdr"), "");
    }
}
