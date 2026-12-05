//! Pairing: one-time codes live in memory; only the SHA-256 of the token is stored.

use ring::{
    constant_time::verify_slices_are_equal,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Mutex;

const KEY: &str = "browser_chrome_pairing";
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const LIFETIME_MS: i64 = 600_000;

#[derive(Default)]
pub(crate) struct Codes(Mutex<Option<(String, i64)>>);

fn normal(code: &str) -> String {
    code.chars()
        .filter(|c| *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

impl Codes {
    /// A new code `XXXX-XXXX` and its expiry; it replaces any earlier unused code.
    pub(crate) fn issue(&self, now_ms: i64) -> (String, i64) {
        let mut raw = [0u8; 8];
        SystemRandom::new()
            .fill(&mut raw)
            .expect("system randomness");
        let chars: String = raw
            .iter()
            .map(|b| ALPHABET[(*b & 31) as usize] as char)
            .collect();
        let code = format!("{}-{}", &chars[..4], &chars[4..]);
        let expiry = now_ms + LIFETIME_MS;
        *self.0.lock().unwrap() = Some((normal(&code), expiry));
        (code, expiry)
    }

    /// True once for the live code; case and dash do not matter.
    #[cfg(test)]
    pub(crate) fn take(&self, code: &str, now_ms: i64) -> bool {
        self.take_expiry(code, now_ms).is_some()
    }

    /// As `take`, with the code's expiry: a pairing waits for the person until then.
    pub(crate) fn take_expiry(&self, code: &str, now_ms: i64) -> Option<i64> {
        let mut slot = self.0.lock().unwrap();
        let (live, expiry) = slot.as_ref()?;
        let expiry = *expiry;
        let ok = now_ms < expiry
            && verify_slices_are_equal(live.as_bytes(), normal(code).as_bytes()).is_ok();
        if ok {
            *slot = None;
        }
        ok.then_some(expiry)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Paired {
    pub mac: String,
    pub bot: String,
    pub paired_ms: i64,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    token_sha256: String,
    mac: String,
    bot: String,
    paired_ms: i64,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn stored(db: &Connection) -> rusqlite::Result<Option<Stored>> {
    let value: Option<String> = db
        .query_row("SELECT value FROM bot_state WHERE key=?1", [KEY], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(value.and_then(|v| serde_json::from_str(&v).ok()))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Pairs this Mac with the bot, replacing any earlier pairing; returns the 64-hex token.
pub(crate) fn pair(db: &Connection, mac: &str, bot: &str) -> rusqlite::Result<String> {
    let mut raw = [0u8; 32];
    SystemRandom::new()
        .fill(&mut raw)
        .expect("system randomness");
    let token = hex(&raw);
    let value = serde_json::to_string(&Stored {
        token_sha256: digest(&token),
        mac: mac.to_owned(),
        bot: bot.to_owned(),
        paired_ms: now_ms(),
    })
    .expect("pairing serializes");
    db.execute(
        "INSERT INTO bot_state (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![KEY, value],
    )?;
    Ok(token)
}

pub(crate) fn check(db: &Connection, token: &str) -> rusqlite::Result<Option<Paired>> {
    Ok(stored(db)?
        .filter(|s| {
            verify_slices_are_equal(s.token_sha256.as_bytes(), digest(token).as_bytes()).is_ok()
        })
        .map(|s| Paired {
            mac: s.mac,
            bot: s.bot,
            paired_ms: s.paired_ms,
        }))
}

pub(crate) fn paired(db: &Connection) -> rusqlite::Result<Option<Paired>> {
    Ok(stored(db)?.map(|s| Paired {
        mac: s.mac,
        bot: s.bot,
        paired_ms: s.paired_ms,
    }))
}

pub(crate) fn unpair(db: &Connection) -> rusqlite::Result<()> {
    db.execute("DELETE FROM bot_state WHERE key=?1", [KEY])?;
    Ok(())
}
