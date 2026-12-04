//! Konrad's own Chrome as the holder bot's browser: the per-bot mode and the pairing store.

pub(crate) mod pairing;
#[cfg(test)]
mod pairing_tests;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Box,
    Chrome,
}

/// The mode of a bot, looked up by id.
#[allow(dead_code)]
pub(crate) type ModeOf = Arc<dyn Fn(&str) -> Mode + Send + Sync>;

#[allow(dead_code)]
pub(crate) const NOT_CONNECTED: &str = "Konrad's Chrome isn't connected (open Chrome on the Mac).";
#[allow(dead_code)]
pub(crate) const DISCONNECTED: &str = "Konrad's Chrome disconnected during this call; try again.";
#[allow(dead_code)]
pub(crate) const NO_UPLOAD: &str = "browser_file_upload is not available in Konrad's Chrome yet.";
#[allow(dead_code)]
pub(crate) const CHROME_PAUSED: &str = "Konrad paused you in his Chrome. Wait, or ask him to switch Pause off.";
#[allow(dead_code)]
pub(crate) const UNPAUSE_ASKED: &str =
    "Konrad was asked in the SwarmHub app to switch Pause off in Chrome. Wait for him.";
#[allow(dead_code)]
pub(crate) const CODE_INVALID: &str = "This pairing code is not valid any more. Ask for a new one in the SwarmHub app.";

fn key(bot: &str) -> String {
    format!("browser_mode:{bot}")
}

/// The bot's browser mode; missing or any other value reads as the box.
#[allow(dead_code)]
pub(crate) fn mode(db: &Connection, bot: &str) -> rusqlite::Result<Mode> {
    let value: Option<String> = db
        .query_row("SELECT value FROM bot_state WHERE key=?1", [key(bot)], |row| row.get(0))
        .optional()?;
    Ok(if value.as_deref() == Some("chrome") { Mode::Chrome } else { Mode::Box })
}

#[allow(dead_code)]
pub(crate) fn set_mode(db: &Connection, bot: &str, mode: Mode) -> rusqlite::Result<()> {
    let value = match mode {
        Mode::Box => "box",
        Mode::Chrome => "chrome",
    };
    db.execute(
        "INSERT INTO bot_state (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key(bot), value],
    )?;
    Ok(())
}
