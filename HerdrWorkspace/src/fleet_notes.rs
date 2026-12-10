//! Fleet notes: short facts every bot sees on its next turn, once per change.

use crate::runtimes::ModelAgent;
use rusqlite::{Connection, OptionalExtension, params};

const RENDER_LIMIT: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Note {
    pub(crate) key: String,
    pub(crate) text: String,
    pub(crate) author: String,
    pub(crate) updated_ms: i64,
}

/// Keys of the notes the workspace writes itself. Nobody can set or clear them, and they do not count toward
/// the cap on stored notes.
const SYNTHETIC: [&str; 3] = ["browser", "models", "quota"];

/// The notes the workspace derives from its own state, to be merged with the stored ones.
fn synthetic(db: &Connection) -> rusqlite::Result<Vec<Note>> {
    let mut notes = Vec::new();
    let defaults = crate::bots::Settings::load(db)?.default_models;
    let changed: Option<i64> = db
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='default_models_ms'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    // Defaults with no recorded change time get one now, once, so the note is not "new" on every turn.
    let changed = match changed {
        Some(ms) => Some(ms),
        None if !defaults.is_empty() => {
            let ms = crate::history::now();
            db.execute(
                "INSERT OR IGNORE INTO bot_state(key,value) VALUES('default_models_ms',?1)",
                [ms],
            )?;
            Some(ms)
        }
        None => None,
    };
    if let Some(updated_ms) = changed {
        let body = if defaults.is_empty() {
            "none set".to_owned()
        } else {
            defaults
                .iter()
                .map(|(kind, model)| {
                    let name = ModelAgent::from_tag(kind)
                        .map_or_else(|| kind.clone(), |agent| agent.name().to_owned());
                    format!("{name} {model}")
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        notes.push(Note {
            key: "models".into(),
            text: format!("Default models: {body}"),
            author: "workspace".into(),
            updated_ms,
        });
    }
    notes.extend(quota(db)?);
    notes.extend(browser(db)?);
    Ok(notes)
}

/// While the Browser Box is on: guidance on public website reads and which bot handles interactive Browser Box actions.
/// Its timestamp tracks changes to the generated note.
fn browser(db: &Connection) -> rusqlite::Result<Option<Note>> {
    let Some(holder) = browser_holder(db)? else { return Ok(None) };
    let text = format!(
        "{} {}.",
        crate::bots::browser::PUBLIC_WEB_READS,
        crate::bots::browser::holds(&holder.name)
    );
    let updated_ms = stamped(db, "browser_note", &text)?;
    Ok(Some(Note { key: "browser".into(), text, author: "workspace".into(), updated_ms }))
}

/// The bot that holds the Browser Box while the box is on.
fn browser_holder(db: &Connection) -> rusqlite::Result<Option<crate::bots::Bot>> {
    let data = db.path().map(std::path::Path::new).and_then(std::path::Path::parent).unwrap_or(std::path::Path::new("."));
    if !crate::browser_box::enabled(data) {
        return Ok(None);
    }
    crate::browser_box::holder(db, data)
}

/// When a synthetic note's text last changed, kept under `key` in `bot_state`: later than any earlier change.
fn stamped(db: &Connection, key: &str, text: &str) -> rusqlite::Result<i64> {
    let stored: Option<(String, i64)> = db
        .query_row("SELECT value FROM bot_state WHERE key=?1", [key], |row| row.get::<_, String>(0))
        .optional()?
        .and_then(|json| serde_json::from_str(&json).ok());
    Ok(match stored {
        Some((seen, ms)) if seen == text => ms,
        earlier => {
            let ms = earlier.map_or(crate::history::now(), |(_, ms)| crate::history::now().max(ms + 1));
            db.execute(
                "INSERT INTO bot_state(key,value) VALUES(?1,?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [key, &serde_json::to_string(&(text, ms)).unwrap_or_default()],
            )?;
            ms
        }
    })
}

/// The providers out of quota and until when, so the main bot does not give work to bots on them. Its time
/// changes only when its text does; once none is out it says so.
fn quota(db: &Connection) -> rusqlite::Result<Option<Note>> {
    let now = crate::history::now();
    let out = crate::bots::quota_fallback::out_of_quota(db, now)?;
    let stored: Option<(String, i64)> = db
        .query_row("SELECT value FROM bot_state WHERE key='quota_note'", [], |row| row.get::<_, String>(0))
        .optional()?
        .and_then(|json| serde_json::from_str(&json).ok());
    let text = if out.is_empty() {
        if stored.is_none() {
            return Ok(None);
        }
        "No provider is out of quota.".to_owned()
    } else {
        let zone = crate::person_profile::zone(db, crate::bots::Settings::load(db)?.zone())?;
        let list = out
            .iter()
            .map(|(provider, until)| format!("{provider} until {}", crate::bots::notes::clock(*until, zone)))
            .collect::<Vec<_>>()
            .join(", ");
        format!("Out of quota: {list}. Bots on these providers work on a fallback model or wait; don't give them work that needs their own model until then.")
    };
    let updated_ms = match stored {
        Some((seen, ms)) if seen == text => ms,
        // A change is always later than what a session saw before it.
        earlier => {
            let ms = earlier.map_or(now, |(_, ms)| now.max(ms + 1));
            db.execute(
                "INSERT INTO bot_state(key,value) VALUES('quota_note',?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [serde_json::to_string(&(&text, ms)).unwrap_or_default()],
            )?;
            ms
        }
    };
    Ok(Some(Note { key: "quota".into(), text, author: "workspace".into(), updated_ms }))
}

/// The stored notes and the synthetic ones, by key.
pub(crate) fn list(db: &Connection) -> rusqlite::Result<Vec<Note>> {
    let mut statement =
        db.prepare("SELECT key,text,author,updated_ms FROM fleet_notes ORDER BY key")?;
    let mut notes = statement
        .query_map([], |row| {
            Ok(Note {
                key: row.get(0)?,
                text: row.get(1)?,
                author: row.get(2)?,
                updated_ms: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    notes.retain(|note| !SYNTHETIC.contains(&note.key.as_str()));
    notes.extend(synthetic(db)?);
    notes.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(notes)
}

/// Why a note was not saved: the sentence the person or the bot reads.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal(pub(crate) String);

const BAD_KEY: &str = "A fleet note key is 1 to 32 lowercase letters, digits or dashes.";
const BAD_TEXT: &str = "A fleet note is one line of at most 300 characters.";
const FULL: &str = "There are already 20 fleet notes; clear one first.";
const STORAGE: &str = "The workspace could not save the fleet note. Check the workspace server.";
const RESERVED: &str = "That fleet note key belongs to the workspace and cannot be set.";
const LIMIT: i64 = 20;

fn refuse<T>(_: T) -> Refusal {
    Refusal(STORAGE.into())
}

/// Sets or changes a note. Saving the text a note already has changes nothing, so no bot sees it again.
pub(crate) fn set(
    db: &Connection,
    key: &str,
    text: &str,
    author: &str,
    now: i64,
) -> Result<(), Refusal> {
    let key_ok = (1..=32).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if !key_ok {
        return Err(Refusal(BAD_KEY.into()));
    }
    if text.trim().is_empty()
        || text.chars().count() > 300
        // One line: no control characters (U+0085 is one), and no Unicode line or paragraph separator.
        || text.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        || text.contains("[SwarmHub")
        || text.contains("[/SwarmHub")
    {
        return Err(Refusal(BAD_TEXT.into()));
    }
    if SYNTHETIC.contains(&key) {
        return Err(Refusal(RESERVED.into()));
    }
    let current: Option<String> = db
        .query_row("SELECT text FROM fleet_notes WHERE key=?1", [key], |row| row.get(0))
        .optional()
        .map_err(refuse)?;
    match current {
        Some(current) if current == text => return Ok(()),
        Some(_) => {}
        None => {
            let count: i64 = db
                .query_row("SELECT count(*) FROM fleet_notes", [], |row| row.get(0))
                .map_err(refuse)?;
            if count >= LIMIT {
                return Err(Refusal(FULL.into()));
            }
        }
    }
    db.execute(
        "INSERT INTO fleet_notes(key,text,author,updated_ms) VALUES(?1,?2,?3,?4)
         ON CONFLICT(key) DO UPDATE SET text=excluded.text,author=excluded.author,updated_ms=excluded.updated_ms",
        params![key, text, author, now],
    )
    .map_err(refuse)?;
    Ok(())
}

/// Removes a note; whether there was one.
pub(crate) fn clear(db: &Connection, key: &str) -> rusqlite::Result<bool> {
    Ok(db.execute("DELETE FROM fleet_notes WHERE key=?1", [key])? > 0)
}

/// The notes as a bot reads them.
pub(crate) fn list_text(db: &Connection) -> rusqlite::Result<String> {
    let notes = list(db)?;
    if notes.is_empty() {
        return Ok("There are no fleet notes.".into());
    }
    Ok(notes
        .iter()
        .map(|note| format!("{}: {} ({})", note.key, note.text, note.author))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Where a launch has read up to, in (updated_ms, key) order. Recorded only once the turn that showed the
/// notes was sent (`mark_seen`), so a failed send shows them again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    launch: String,
    ms: i64,
    key: String,
}

/// The notes this launch has not seen since they last changed, as one line, and the position to record once
/// that line reached the agent. Records nothing. Only the main bot reads the `quota` note: it is the one that
/// hands out work.
pub(crate) fn unseen(db: &Connection, launch: &str, main: bool) -> rusqlite::Result<Option<(String, Seen)>> {
    let seen: Option<(i64, String)> = db
        .query_row(
            "SELECT seen_ms,seen_key FROM fleet_note_seen WHERE launch=?1",
            [launch],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let mut notes = list(db)?;
    notes.retain(|note| main || note.key != "quota");
    // The holder is not told to hand off interactive Browser Box actions to itself.
    if notes.iter().any(|note| note.key == "browser")
        && let crate::bots::Who::Bot(bot) = crate::bots::of_launch(db, launch)?
        && browser_holder(db)?.is_some_and(|holder| holder.id == bot.id)
    {
        notes.retain(|note| note.key != "browser");
    }
    notes.sort_by(|a, b| (a.updated_ms, &a.key).cmp(&(b.updated_ms, &b.key)));
    let (changed, unchanged): (Vec<_>, Vec<_>) = notes
        .into_iter()
        .partition(|note| {
            seen.as_ref()
                .is_none_or(|(ms, key)| (note.updated_ms, note.key.as_str()) > (*ms, key.as_str()))
        });
    if changed.is_empty() {
        return Ok(None);
    }
    let (line, shown) = render(&changed, unchanged.len());
    // Seen position is the last note shown in (updated_ms, key) order, so what
    // the cap omitted stays changed for the next turn.
    let last = &changed[shown - 1];
    Ok(Some((line, Seen { launch: launch.to_owned(), ms: last.updated_ms, key: last.key.clone() })))
}

/// Records that the launch has read the notes up to `seen`. Never moves a launch's position back.
pub(crate) fn mark_seen(db: &Connection, seen: &Seen) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO fleet_note_seen(launch,seen_ms,seen_key) VALUES(?1,?2,?3)
         ON CONFLICT(launch) DO UPDATE SET seen_ms=excluded.seen_ms,seen_key=excluded.seen_key
         WHERE (excluded.seen_ms,excluded.seen_key)>(fleet_note_seen.seen_ms,fleet_note_seen.seen_key)",
        params![seen.launch, seen.ms, seen.key],
    )?;
    Ok(())
}

/// `unseen`, recorded as seen at once: for tests that look at what a launch reads turn by turn.
#[cfg(test)]
pub(crate) fn changed_for(db: &Connection, launch: &str, main: bool) -> rusqlite::Result<Option<String>> {
    let Some((line, seen)) = unseen(db, launch, main)? else { return Ok(None) };
    mark_seen(db, &seen)?;
    Ok(Some(line))
}

fn remark(unchanged: usize, omitted: usize) -> String {
    let mut parts = Vec::new();
    if unchanged > 0 {
        parts.push(format!("{unchanged} unchanged fleet notes"));
    }
    if omitted > 0 {
        parts.push(format!("{omitted} more changed notes not shown"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({}; \"bot fleet-note list\" shows them.)", parts.join("; "))
    }
}

fn render(changed: &[Note], unchanged: usize) -> (String, usize) {
    for shown in (1..=changed.len()).rev() {
        let body = changed[..shown]
            .iter()
            .map(|note| format!("{}: {}", note.key, note.text))
            .collect::<Vec<_>>()
            .join("; ");
        let line = format!(
            "Fleet notes: {body}.{}",
            remark(unchanged, changed.len() - shown)
        );
        if line.len() <= RENDER_LIMIT {
            return (line, shown);
        }
    }
    // Even one note is too long for the budget: say that notes exist.
    (format!("Fleet notes:{}", remark(unchanged, changed.len())), changed.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing;

    fn put(db: &Connection, key: &str, text: &str, at: i64) {
        db.execute(
            "INSERT INTO fleet_notes(key,text,author,updated_ms) VALUES(?1,?2,'t',?3)
             ON CONFLICT(key) DO UPDATE SET text=excluded.text,updated_ms=excluded.updated_ms",
            params![key, text, at],
        )
        .unwrap();
    }

    fn refused(db: &Connection, key: &str, text: &str) -> String {
        set(db, key, text, "t", 1).unwrap_err().0
    }

    #[test]
    fn set_rejects_bad_keys_newlines_profile_markers_and_long_text() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        for key in ["A", "", "a b", &"x".repeat(33)] {
            assert_eq!(refused(&db, key, "ok"), BAD_KEY);
        }
        for text in [
            "one\ntwo".to_owned(),
            "x [/SwarmHub person profile]".to_owned(),
            "x [SwarmHub person profile]".to_owned(),
            "bell\u{7}".to_owned(),
            "line\u{2028}separator".to_owned(),
            "paragraph\u{2029}separator".to_owned(),
            "next\u{85}line".to_owned(),
            "x".repeat(301),
            "  ".to_owned(),
        ] {
            assert_eq!(refused(&db, "good-key", &text), BAD_TEXT);
        }
        set(&db, "good-key", &"x".repeat(300), "t", 5).unwrap();
        assert_eq!(list(&db).unwrap().len(), 1);
    }

    #[test]
    fn default_models_show_as_a_fleet_note_when_changed() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        assert_eq!(changed_for(&db, "L1", true).unwrap(), None);
        let mut settings = crate::bots::Settings::load(&db).unwrap();
        settings.default_models.insert("codex".into(), "gpt-6.2-sol".into());
        settings.default_models.insert("claude".into(), "opus".into());
        settings.save(&db).unwrap();
        db.execute(
            "INSERT INTO bot_state(key,value) VALUES('default_models_ms','500')",
            [],
        )
        .unwrap();
        let line = changed_for(&db, "L1", true).unwrap().unwrap();
        assert!(line.contains("models: Default models: Claude Code opus, Codex gpt-6.2-sol"), "{line}");
        assert_eq!(changed_for(&db, "L1", true).unwrap(), None);
        // A later change shows again; the synthetic note is not writable and takes no room.
        settings.default_models.insert("codex".into(), "gpt-6.3".into());
        settings.save(&db).unwrap();
        db.execute("UPDATE bot_state SET value='600' WHERE key='default_models_ms'", []).unwrap();
        assert!(changed_for(&db, "L1", true).unwrap().unwrap().contains("Codex gpt-6.3"));
        assert_eq!(refused(&db, "models", "mine"), RESERVED);
        for index in 0..20 {
            set(&db, &format!("k{index}"), "a", "t", 5).unwrap();
        }
    }

    #[test]
    fn every_bot_reads_who_holds_the_browser_box_while_it_is_on() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let (shop, jarvis) = (testing::session(&history, "Shop", "s1"), testing::session(&history, "Jarvis", "j1"));
        let db = history.db().unwrap();
        let data = history.file().parent().unwrap();
        let line = |db: &Connection| changed_for(db, "L1", false).unwrap();
        assert!(line(&db).is_none_or(|line| !line.contains("browser")), "off: no note");
        crate::browser_box::save(data, &crate::browser_box::Settings { enabled: true, ..Default::default() }).unwrap();
        let seen = line(&db).unwrap();
        assert!(seen.contains("browser: Use native read-only tools for public website reads when available. Jarvis holds the Browser Box. Hand off interactive Browser Box actions to Jarvis"), "{seen}");
        assert!(line(&db).is_none(), "shown once while it does not change");
        crate::browser_box::set_holder(data, Some(&testing::id_of("Shop")), "test").unwrap();
        let moved = line(&db).unwrap();
        assert!(moved.contains("browser: Use native read-only tools for public website reads when available. Shop holds the Browser Box. Hand off interactive Browser Box actions to Shop"), "{moved}");
        // The workspace's own: nobody sets it.
        assert_eq!(refused(&db, "browser", "mine"), RESERVED);
        // The holder itself is not told to hand off interactive Browser Box actions to itself; every other bot is.
        assert!(changed_for(&db, &shop, false).unwrap().is_none_or(|line| !line.contains("browser:")));
        assert!(changed_for(&db, &jarvis, true).unwrap().unwrap().contains("browser: Use native read-only tools for public website reads when available. Shop holds the Browser Box"));
    }

    #[test]
    fn cleared_defaults_are_announced_and_a_stored_models_note_is_hidden() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        put(&db, "models", "stored", 1);
        assert!(list(&db).unwrap().is_empty());
        let mut settings = crate::bots::Settings::load(&db).unwrap();
        settings.default_models.insert("codex".into(), "gpt-6.2-sol".into());
        settings.save(&db).unwrap();
        db.execute("INSERT INTO bot_state(key,value) VALUES('default_models_ms','500')", []).unwrap();
        assert!(changed_for(&db, "L1", true).unwrap().unwrap().contains("Codex gpt-6.2-sol"));
        settings.default_models.clear();
        settings.save(&db).unwrap();
        db.execute("UPDATE bot_state SET value='600' WHERE key='default_models_ms'", []).unwrap();
        let line = changed_for(&db, "L1", true).unwrap().unwrap();
        assert!(line.contains("models: Default models: none set"), "{line}");
        assert_eq!(list(&db).unwrap().len(), 1);
    }

    #[test]
    fn defaults_without_a_recorded_time_get_one_once() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        let mut settings = crate::bots::Settings::load(&db).unwrap();
        settings.default_models.insert("codex".into(), "gpt-6.2-sol".into());
        settings.save(&db).unwrap();
        assert!(changed_for(&db, "L1", true).unwrap().is_some());
        assert_eq!(changed_for(&db, "L1", true).unwrap(), None);
    }

    #[test]
    fn the_main_bot_sees_a_quota_fleet_note() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let launch = testing::session(&history, "Main", "t1");
        let db = history.db().unwrap();
        let line = |db: &Connection| changed_for(db, &launch, true).unwrap();
        assert!(line(&db).is_none_or(|line| !line.contains("quota")), "nothing is out of quota");
        let until = crate::history::now() + 3_600_000;
        db.execute(
            "INSERT INTO bot_state(key,value) VALUES('quota_out:Antigravity',?1)",
            [until.to_string()],
        )
        .unwrap();
        let seen = line(&db).unwrap();
        assert!(seen.contains("quota: Out of quota: Antigravity until "), "{seen}");
        assert!(line(&db).is_none(), "shown once while it does not change");
        db.execute("UPDATE bot_state SET value='1' WHERE key='quota_out:Antigravity'", []).unwrap();
        assert!(line(&db).unwrap().contains("quota: No provider is out of quota."));
        assert!(set(&db, "quota", "mine", "t", 1).is_err(), "the key belongs to the workspace");
    }

    #[test]
    fn twenty_notes_is_the_limit() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        for index in 0..20 {
            set(&db, &format!("k{index}"), "a", "t", 5).unwrap();
        }
        assert_eq!(refused(&db, "extra", "a"), FULL);
        set(&db, "k3", "changed", "t", 6).unwrap();
        assert!(clear(&db, "k3").unwrap() && !clear(&db, "k3").unwrap());
        set(&db, "extra", "a", "t", 7).unwrap();
    }

    #[test]
    fn an_edit_is_seen_again_and_the_same_text_is_not() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        set(&db, "alpha", "one", "t", crate::history::now()).unwrap();
        assert!(changed_for(&db, "L1", true).unwrap().is_some());
        set(&db, "alpha", "one", "t", crate::history::now() + 5).unwrap();
        assert_eq!(changed_for(&db, "L1", true).unwrap(), None);
        set(&db, "alpha", "two", "t", crate::history::now() + 10).unwrap();
        assert!(changed_for(&db, "L1", true).unwrap().unwrap().contains("alpha: two"));
    }

    #[test]
    fn a_new_launch_sees_every_note_once() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        put(&db, "alpha", "one", 10);
        put(&db, "beta", "two", 11);
        let first = changed_for(&db, "L1", true).unwrap().unwrap();
        assert!(first.contains("alpha: one") && first.contains("beta: two"));
        assert_eq!(changed_for(&db, "L1", true).unwrap(), None);
    }

    #[test]
    fn only_changed_notes_are_shown_again() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        put(&db, "alpha", "one", 10);
        put(&db, "beta", "two", 11);
        changed_for(&db, "L1", true).unwrap();
        put(&db, "beta", "three", 200);
        let again = changed_for(&db, "L1", true).unwrap().unwrap();
        assert!(again.contains("beta: three") && !again.contains("alpha"));
        assert!(again.contains("(1 unchanged fleet notes"));
    }

    #[test]
    fn rendering_is_capped_on_a_note_boundary() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        for index in 0..20 {
            put(&db, &format!("k{index:02}"), &"x".repeat(300), 10);
        }
        let line = changed_for(&db, "L1", true).unwrap().unwrap();
        assert!(line.len() <= 2048, "{}", line.len());
        let end = line.rfind(&"x".repeat(300)).unwrap() + 300;
        let (body, rest) = line.split_at(end);
        assert!(body.starts_with("Fleet notes: k00: "));
        assert!(rest.starts_with(". (") && rest.contains("more changed notes not shown"));
    }

    #[test]
    fn omitted_notes_come_on_the_next_turn() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        for index in 0..20 {
            put(&db, &format!("k{index:02}"), &"x".repeat(300), 10 + index);
        }
        let first = changed_for(&db, "L1", true).unwrap().unwrap();
        assert!(first.contains("k00: ") && !first.contains("k19: "));
        let mut shown = first.matches("xxx").count() / 100;
        let mut turns = 1;
        while let Some(next) = changed_for(&db, "L1", true).unwrap() {
            shown += next.matches("xxx").count() / 100;
            turns += 1;
            assert!(turns < 10);
        }
        assert_eq!(shown, 20);
        assert!(turns >= 3);
        assert_eq!(changed_for(&db, "L1", true).unwrap(), None);
    }

    #[test]
    fn notes_sharing_one_millisecond_are_each_shown_exactly_once() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        for index in 0..20 {
            put(&db, &format!("k{index:02}"), &"x".repeat(300), 10);
        }
        let mut keys = Vec::new();
        while let Some(line) = changed_for(&db, "L1", true).unwrap() {
            for index in 0..20 {
                if line.contains(&format!("k{index:02}: ")) {
                    keys.push(index);
                }
            }
            assert!(keys.len() <= 20);
        }
        assert_eq!(keys, (0..20).collect::<Vec<_>>());
        assert_eq!(changed_for(&db, "L1", true).unwrap(), None);
    }
}
