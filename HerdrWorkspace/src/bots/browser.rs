//! Which bot has the server's one browser (`browser_box::holder`): the main bot, unless the person chose another
//! bot in the app (Settings → Browser Box, `POST /api/browser-box/bot`) or the main bot moved it on the person's
//! demand (`bot browser give NAME` / `bot browser take`).

use super::{Bot, Ctx, notes, rules};
use std::path::{Path, PathBuf};

/// What a non-main bot is told when it tries to move the browser (`bot browser …`).
pub(crate) const MAIN_ONLY: &str = "Only the main bot (on the person's demand) or the person (Settings → Browser Box) can choose which bot holds the Browser Box.";

/// Who changed the holder, as `browser-box.json` and the log record it.
pub(crate) const BY_PERSON: &str = "the person (POST /api/browser-box/bot)";
const BY_REMOVAL: &str = "the workspace (the browser bot was removed)";

pub(crate) const PUBLIC_WEB_READS: &str = "Use native read-only tools for public website reads when available.";

/// The holder and handoff guidance shared by standing notes, fleet notes, and refused calls.
pub(crate) fn holds(name: &str) -> String {
    let name = notes::line(name);
    format!("{name} holds the Browser Box. Hand off interactive Browser Box actions to {name}")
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
        "{} You no longer hold this server's Browser Box. {PUBLIC_WEB_READS} {}. (The person did not write this now. Answer with one short sentence.)",
        notes::SERVER_LEAD,
        holds(&holder.name)
    )
}

/// After anything that can move the browser (the person's choice, the main bot on the person's demand, a new main bot):
/// tells the new holder it has it and the previous one that it no longer does. The previous holder's calls are refused
/// from now on, and its box stops at the next sweep (`Boxes::sweep`), keeping its profile.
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
    if let Err(why) = crate::browser_box::clear_removed_holder(&data(ctx), bot, BY_REMOVAL) {
        // `holder` skips a removed bot anyway: the main bot has the browser either way.
        eprintln!("Browser Box: could not clear the removed browser bot: {why}");
    }
    moved(ctx, held)
}

/// Gives the browser to `to` (`None`: back to the main bot), recording `by` in `browser-box.json`.
pub(crate) fn give_to_by(ctx: &Ctx<'_>, to: Option<&Bot>, by: &str) -> rusqlite::Result<Result<String, String>> {
    let before = holder_id(ctx)?;
    let main = super::main_bot(ctx.db)?;
    // The main bot is the default: naming it stores nothing, so a later main bot has it by itself.
    let stored = to.filter(|bot| main.as_ref().is_none_or(|main| main.id != bot.id)).map(|bot| bot.id.as_str());
    if let Err(why) = crate::browser_box::set_holder(&data(ctx), stored, by) {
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

/// Gives the browser to `to` (`None`: back to the main bot) from the person's route (`POST /api/browser-box/bot`).
pub(crate) fn give_to(ctx: &Ctx<'_>, to: Option<&Bot>) -> rusqlite::Result<Result<String, String>> {
    give_to_by(ctx, to, BY_PERSON)
}

/// `bot browser give NAME` / `bot browser take`, which only the main bot may run (on the person's demand).
pub(super) fn give(ctx: &Ctx<'_>, caller: &Bot, to: Option<&str>) -> rusqlite::Result<Result<String, String>> {
    if !caller.main {
        return Ok(Err(MAIN_ONLY.into()));
    }
    let by_main = format!("the main bot ({}) on the person's demand", notes::line(&caller.name));
    let Some(to) = to else { return give_to_by(ctx, None, &by_main) };
    let wanted = notes::line(to).to_lowercase();
    let bots = super::all(ctx.db)?;
    let by_name: Vec<&Bot> = bots
        .iter()
        .filter(|bot| notes::line(&bot.name).to_lowercase() == wanted)
        .collect();
    let matches = if !by_name.is_empty() {
        by_name
    } else {
        bots.iter()
            .filter(|bot| bot.id.eq_ignore_ascii_case(to) || bot.agent_name == to)
            .collect()
    };
    let label: String = notes::line(to).chars().take(40).collect();
    match matches.as_slice() {
        [bot] => give_to_by(ctx, Some(bot), &by_main),
        [] => Ok(Err(format!("No bot named \"{label}\" here. `bot list` shows the bots."))),
        _ => Ok(Err(format!(
            "More than one bot matches \"{label}\". Use an exact bot name or id from `bot list`."
        ))),
    }
}

/// The lines about the browser in a bot's standing note: how to use it for the bot that has it, and whom to
/// hand interactive Browser Box actions to for every other bot. Nothing while no bot has it.
pub(crate) fn standing(bot: &Bot, holder: Option<&Bot>, cmd: &str) -> String {
    let main_move = format!(
        " On the person's demand (and only when the person asks), you can move the Browser Box to another bot with `{cmd} bot browser give \"NAME\"` or take it back with `{cmd} bot browser take`."
    );
    match holder {
        Some(holder) if holder.id == bot.id => {
            let mut line = "\n- You have a browser: the swarmhub_browser tools (navigate, click, type, screenshot…). It is your own Browser Box; it starts by itself the first time you use it (allow ~30 s). The person can watch or take over from the Desktop tab. If a tool says Browser Box is off, tell them to turn it on in Settings → Servers. If something is off-screen, scroll it into view (or scroll the panel it's in: browser_mouse_move_xy over it, then browser_mouse_wheel); if that's not enough, resize the browser with browser_resize (up to 2560×1600). While the person has taken over, only looking works; when they ask you to go on, browser_take_back ends their take-over. Browser Box automatically attaches a persistent CTAP2 virtual WebAuthn passkey authenticator to every tab (passkeys registered on sites are saved encrypted and replayed automatically; use browser_passkeys_list to inspect stored passkeys and browser_totp_code for configured 2FA codes). For new web signups or password creation, ALWAYS use browser_generate_password (with a descriptive unique vault_name and any site password rules) so a strong password is generated server-side, saved directly into SwarmHub Vault, and blindly filled into the Password + Confirm Password fields without ever entering chat, tool arguments, or logs; for Vault-backed logins where you have an approved Vault grant, use browser_fill_vault_secret instead of typing literal passwords. When the person (or another bot) wants an API key or token that a website issues, make it yourself with browser_vault_capture instead of giving the person steps: fill in the form, but let the tool press the button that creates the key; set for_bot to the bot that needs it; nobody sees the key, and the person decides on one card. When signing up or changing/entering a new password in Browser Box, if Chrome displays a \"Save password?\" or \"Update password\" bubble, save it (via browser_screen_snapshot + browser_chrome_ui_action) rather than dismissing it so the login persists in Chrome's Login Data. Complete standard signup and web forms yourself rather than handing them to the person; hand over the browser only for genuine last-resort blockers (CAPTCHA, phone 2FA/passkey or a binding contract). To pay by card: go to the card form, check the merchant and the total, then call browser_fill_vault_card. Never type, ask for or read card details, and never run browser_evaluate on a payment page. The first call asks the person to approve this purchase; end your turn and call it again when you are woken. After the fill check the total again and press Pay once. Hand over with browser_hand_to_person for 3DS. Never save the card on a site, and never press Pay again when the result is unclear: ask the person. A routine popup (welcome, cookie or consent banner, AI notice with its terms) on a page you only read or test is yours to get past, never a `choices` card: take the option that connects, shares and pays nothing. Stop only where going on would link an account or app, cost money, or bind the person or a company to a contract. Before asking the person to approve a phone 2FA / push notification / 3DS / passkey prompt, call browser_hand_to_person (or browser_watch_page) with the next-step context in `reason`, tell the person you will continue automatically once they approve, and end your turn — on a settled page/SPA/iframe transition Browser Box automatically releases the waiting hold and wakes you, and you should immediately inspect with browser_snapshot and resume without waiting for a reply. Do the browser steps of an order yourself in one continuous turn: click Next, fill the fields and go on, page after page, up to the real boundary (purchase approval, 2FA or CAPTCHA). For these steps this replaces the reply <20s and helper-first rules: never schedule a check-in between pages and never pass a half-done form to a helper. Stop early only when SwarmHub says a new message from the person is waiting: then say at once where the form stands, answer, and go on from the open tab. A helper (`helper start --after \"NEXT STEP\"`) is only for long browser work nobody waits for and you have not begun, at most one browser helper at a time.".to_owned();
            if bot.main {
                line.push_str(&main_move);
            }
            line
        }
        Some(holder) => {
            let name = notes::line(&holder.name);
            let mut line = format!("\n- {PUBLIC_WEB_READS} {}. Use `{cmd} bot handoff \"{name}\" \"TEXT\"`.", holds(&holder.name));
            if bot.main {
                line.push_str(&main_move);
            } else {
                line.push_str(" Only the person or the main bot on the person's demand can move it.");
            }
            line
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
        assert!(taken.contains("You no longer hold this server's Browser Box. Use native read-only tools for public website reads when available. Shop holds the Browser Box. Hand off interactive Browser Box actions to Shop."), "{taken}");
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
        assert_eq!(holds("Jarvis"), "Jarvis holds the Browser Box. Hand off interactive Browser Box actions to Jarvis");
        assert!(MAIN_ONLY.contains("Only the main bot"));
    }

    #[test]
    fn the_main_bot_moves_the_browser_on_demand_and_non_main_is_refused() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop", "Infra"]);
        let run = |caller: &str, to: Option<&str>| {
            let caller = testing::bot(&history, caller);
            write(&history, |ctx| give(ctx, &caller, to)).unwrap()
        };
        assert_eq!(run("Shop", Some("Shop")), Err(MAIN_ONLY.into()));
        assert_eq!(run("Shop", None), Err(MAIN_ONLY.into()));
        assert_eq!(holder(&history).as_deref(), Some("Jarvis"));
        assert!(run("Jarvis", Some("Nobody")).unwrap_err().starts_with("No bot named \"Nobody\""));
        assert_eq!(holder(&history).as_deref(), Some("Jarvis"));

        let said = run("Jarvis", Some("shop")).unwrap();
        assert!(said.starts_with("\"Shop\" has the browser now."), "{said}");
        assert_eq!(holder(&history).as_deref(), Some("Shop"));
        let set = crate::browser_box::settings(history.file().parent().unwrap());
        assert_eq!(set.bot.as_deref(), Some(testing::id_of("Shop").as_str()));
        assert_eq!(set.bot_by.as_deref(), Some("the main bot (Jarvis) on the person's demand"));
        assert_eq!(notices(&history, "Shop"), vec![given_note()]);
        assert!(notices(&history, "Jarvis")[0].contains("Shop holds the Browser Box. Hand off interactive Browser Box actions to Shop."));

        run("Jarvis", None).unwrap();
        assert_eq!(holder(&history).as_deref(), Some("Jarvis"));
        let set = crate::browser_box::settings(history.file().parent().unwrap());
        assert_eq!((set.bot, set.bot_by.as_deref()), (None, Some("the main bot (Jarvis) on the person's demand")));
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
        assert!(own.contains("virtual WebAuthn passkey authenticator") && own.contains("browser_passkeys_list") && own.contains("browser_totp_code"));
        assert!(own.contains("browser_generate_password") && own.contains("browser_vault_capture") && own.contains("browser_fill_vault_secret"));
        assert!(own.contains("\"Save password?\"") && own.contains("\"Update password\"") && own.contains("browser_screen_snapshot") && own.contains("browser_chrome_ui_action") && own.contains("Login Data"));
        assert!(own.contains("Complete standard signup and web forms yourself") && own.contains("genuine last-resort blockers"));
        assert!(own.contains("is yours to get past, never a `choices` card: take the option that connects, shares and pays nothing"));
        assert!(own.contains("Stop only where going on would link an account or app, cost money, or bind the person or a company to a contract."));
        assert!(own.contains("browser_hand_to_person") && own.contains("browser_watch_page"));
        assert!(own.contains("Do the browser steps of an order yourself in one continuous turn") && own.contains("up to the real boundary (purchase approval, 2FA or CAPTCHA)"));
        assert!(own.contains("browser_fill_vault_card") && own.contains("press Pay once") && !own.contains("or payment checkout"));
        assert!(own.contains("this replaces the reply <20s and helper-first rules: never schedule a check-in between pages and never pass a half-done form to a helper"));
        assert!(own.contains("Stop early only when SwarmHub says a new message from the person is waiting"));
        assert!(own.contains("at most one browser helper at a time") && !own.contains("Offload multi-step browser tasks"));
        assert!(own.contains("swarmhub-herdr bot browser give \"NAME\"") && own.contains("swarmhub-herdr bot browser take"));
        // Non-main holder does not get move instructions.
        let shop_own = standing(&shop, Some(&shop), "swarmhub-herdr");
        assert!(shop_own.contains("You have a browser: the swarmhub_browser tools"));
        assert!(shop_own.contains("Do the browser steps of an order yourself in one continuous turn"));
        assert!(!shop_own.contains("bot browser give"));
        // Main bot when another bot holds it gets both handoff and move instructions.
        let main_other = standing(&jarvis, Some(&shop), "swarmhub-herdr");
        assert!(main_other.contains("Shop holds the Browser Box. Hand off interactive Browser Box actions to Shop"));
        assert!(main_other.contains("swarmhub-herdr bot browser give \"NAME\"") && main_other.contains("swarmhub-herdr bot browser take"));
        let other = standing(&shop, Some(&jarvis), "swarmhub-herdr");
        assert_eq!(
            other,
            "\n- Use native read-only tools for public website reads when available. Jarvis holds the Browser Box. Hand off interactive Browser Box actions to Jarvis. Use `swarmhub-herdr bot handoff \"Jarvis\" \"TEXT\"`. Only the person or the main bot on the person's demand can move it."
        );
        assert_eq!(standing(&shop, None, "swarmhub-herdr"), "");
    }
}
