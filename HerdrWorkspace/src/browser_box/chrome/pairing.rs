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
const LIFETIME_MS: i64 = 120_000;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Scope {
    pub(super) bot: String,
    pub(super) holder_revision: (Option<i64>, i64),
    pub(super) mode: super::Mode,
    pub(super) pairing_revision: u64,
}

struct Grant {
    digest: String,
    expires_ms: i64,
    scope: Scope,
    used: bool,
}

#[derive(Default)]
pub(super) struct Codes(Mutex<Option<Grant>>);

fn code_digest(code: &str) -> String {
    digest(&code.trim().to_ascii_lowercase())
}

impl Codes {
    /// A 256-bit invitation that replaces the previous invitation on this workspace server.
    pub(super) fn issue(&self, now_ms: i64, scope: Scope) -> (String, i64) {
        let mut raw = [0u8; 32];
        SystemRandom::new()
            .fill(&mut raw)
            .expect("system randomness");
        let code = hex(&raw);
        let expires_ms = now_ms + LIFETIME_MS;
        *self.0.lock().unwrap() = Some(Grant {
            digest: code_digest(&code),
            expires_ms,
            scope,
            used: false,
        });
        (code, expires_ms)
    }

    /// The socket receives one chance to ask for desktop approval.
    pub(super) fn take(&self, code: &str, now_ms: i64, scope: &Scope) -> Option<(String, i64)> {
        let mut slot = self.0.lock().unwrap();
        let grant = slot.as_mut()?;
        if &grant.scope != scope {
            *slot = None;
            return None;
        }
        if grant.used || grant.expires_ms <= now_ms
            || verify_slices_are_equal(grant.digest.as_bytes(), code_digest(code).as_bytes()).is_err()
        {
            return None;
        }
        grant.used = true;
        Some((grant.digest.clone(), grant.expires_ms))
    }

    /// Recheck expiry, scope and replacement at the point where approval is committed.
    pub(super) fn finish<T>(
        &self, receipt: &str, now_ms: i64, scope: &Scope, save: impl FnOnce() -> T,
    ) -> Option<T> {
        let mut slot = self.0.lock().unwrap();
        let grant = slot.as_ref()?;
        if !grant.used || grant.expires_ms <= now_ms || &grant.scope != scope
            || verify_slices_are_equal(grant.digest.as_bytes(), receipt.as_bytes()).is_err()
        {
            return None;
        }
        *slot = None;
        Some(save())
    }

    pub(super) fn invalidate(&self) {
        *self.0.lock().unwrap() = None;
    }
}

pub(super) fn scope(
    db: &Connection, data: &std::path::Path,
) -> rusqlite::Result<Option<(Scope, String)>> {
    let settings = crate::browser_box::settings(data);
    let Some(bot) = crate::browser_box::holder(db, data)? else {
        return Ok(None);
    };
    let revision = db.query_row(
        "SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='browser_chrome_holder_revision'",
        [],
        |row| row.get(0),
    ).optional()?.unwrap_or_default();
    let scope = Scope {
        mode: super::mode(db, &bot.id)?,
        holder_revision: (settings.bot_at_ms, revision),
        pairing_revision: settings.pairing_revision,
        bot: bot.id,
    };
    Ok(Some((scope, bot.name)))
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
