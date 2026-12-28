//! WhatsApp numbers that belong to one bot: who owns them, whom they talk to, when and how much they may send.
//!
//! `whatsapp_accounts.purpose = 'bot'` with `owner_bot_id` makes a number a bot's own. Its contacts
//! (`whatsapp_account_contacts`) are the one list behind both directions: who may wake the owner, and to whom the
//! owner may write. Every other account ('personal', 'shared') behaves as it did before these existed.

use crate::{Workspace, bots, triggers, whatsapp_bridge::{IngestMessage, manager_for, random_hex_id}, history::now};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use chrono::{Datelike, Timelike};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The phone unlinked a bot's number. The row, history, contacts and grants stay; it only has to be linked again.
pub(crate) const RELINK_REQUIRED: &str = "relink_required";
pub(crate) const RELINK_MESSAGE: &str =
    "WhatsApp unlinked this number. Its history, contacts and settings are kept. Link it again to go on.";

const TEN_MINUTES_MS: i64 = 10 * 60 * 1_000;
const HOUR_MS: i64 = 60 * 60 * 1_000;
/// Default send limits of a bot's own number, per 10 minutes.
const BOT_ACCOUNT_PER_10M: i64 = 40;
const BOT_CHAT_PER_10M: i64 = 10;
/// Default send limits of a personal or shared number, per hour.
const SHARED_ACCOUNT_PER_HOUR: i64 = 10;
const SHARED_CHAT_PER_HOUR: i64 = 3;
const MAX_RATE_LIMIT: i64 = 500;
/// Unknown senders kept as requests per account: past it, further ones are not listed (their messages are kept).
const MAX_REQUESTS: i64 = 500;

/// At most `count` messages in the last `window_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SendLimit {
    pub count: i64,
    pub window_ms: i64,
}

impl SendLimit {
    pub(crate) fn per(self) -> &'static str {
        if self.window_ms == HOUR_MS { "hour" } else { "10 minutes" }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AccountPolicy {
    pub purpose: String,
    pub owner_bot_id: Option<String>,
    pub contact_policy: String,
    pub inbound_wake_enabled: bool,
    pub rate_limit_account_10m: Option<i64>,
    pub rate_limit_chat_10m: Option<i64>,
    pub active_hours: Option<ActiveHours>,
    #[serde(skip)]
    pub linked_ms: Option<i64>,
}

impl AccountPolicy {
    pub(crate) fn load(db: &Connection, account_id: &str) -> rusqlite::Result<Option<Self>> {
        db.query_row(
            "SELECT purpose,owner_bot_id,contact_policy,inbound_wake_enabled,rate_limit_account_10m,
                    rate_limit_chat_10m,active_hours_json,linked_ms
             FROM whatsapp_accounts WHERE id=?1",
            [account_id],
            |row| {
                Ok(Self {
                    purpose: row.get(0)?,
                    owner_bot_id: row.get(1)?,
                    contact_policy: row.get(2)?,
                    inbound_wake_enabled: row.get::<_, i64>(3)? != 0,
                    rate_limit_account_10m: row.get(4)?,
                    rate_limit_chat_10m: row.get(5)?,
                    active_hours: stored_hours(row.get(6)?),
                    linked_ms: row.get(7)?,
                })
            },
        )
        .optional()
    }

    pub(crate) fn is_bot(&self) -> bool {
        self.purpose == "bot"
    }

    /// The bot this number belongs to.
    pub(crate) fn owner(&self) -> Option<&str> {
        self.owner_bot_id.as_deref().filter(|_| self.is_bot())
    }

    fn approved_only(&self) -> bool {
        self.contact_policy == "approved_only"
    }

    /// The limits for the whole account and for one chat.
    pub(crate) fn send_limits(&self) -> (SendLimit, SendLimit) {
        let limit = |own: Option<i64>, bot: i64, shared: i64| match own {
            Some(count) => SendLimit { count, window_ms: TEN_MINUTES_MS },
            None if self.is_bot() => SendLimit { count: bot, window_ms: TEN_MINUTES_MS },
            None => SendLimit { count: shared, window_ms: HOUR_MS },
        };
        (
            limit(self.rate_limit_account_10m, BOT_ACCOUNT_PER_10M, SHARED_ACCOUNT_PER_HOUR),
            limit(self.rate_limit_chat_10m, BOT_CHAT_PER_10M, SHARED_CHAT_PER_HOUR),
        )
    }
}

/// Whether a message is new, and not one from before the number was linked. `linked_ms` is unknown for accounts
/// linked by an older server: for those only the bridge's own history mark counts. WhatsApp's times are whole seconds.
pub(crate) fn is_live(linked_ms: Option<i64>, msg: &IngestMessage) -> bool {
    !msg.history && linked_ms.is_none_or(|linked| msg.timestamp_ms >= linked.div_euclid(1_000) * 1_000)
}

/// When messages may wake the owner: `{"start":"08:00","end":"18:00","days":[1,2,3,4,5],"timezone":"Europe/Warsaw"}`.
/// Days count from Monday (1); none means every day. An `end` before `start` runs past midnight. Without a time zone
/// the workspace's counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActiveHours {
    pub start: String,
    pub end: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub days: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
}

fn stored_hours(raw: Option<String>) -> Option<ActiveHours> {
    raw.and_then(|raw| serde_json::from_str(&raw).ok())
}

fn minute_of_day(raw: &str) -> Option<u32> {
    let (hours, minutes) = raw.split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let (hours, minutes): (u32, u32) = (hours.parse().ok()?, minutes.parse().ok()?);
    (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
}

impl ActiveHours {
    fn validate(&self) -> Result<(), String> {
        let (Some(start), Some(end)) = (minute_of_day(&self.start), minute_of_day(&self.end)) else {
            return Err("Active hours need `start` and `end` as HH:MM.".into());
        };
        if start == end {
            return Err("Active hours need a `start` that differs from `end`. Leave them out for the whole day.".into());
        }
        if self.days.len() > 7 || self.days.iter().any(|day| !(1..=7).contains(day)) {
            return Err("Active hours take `days` from 1 (Monday) to 7 (Sunday).".into());
        }
        if self.timezone.as_deref().is_some_and(|zone| zone.parse::<chrono_tz::Tz>().is_err()) {
            return Err("Unknown time zone in the active hours.".into());
        }
        Ok(())
    }

    fn open_at(&self, at_ms: i64, zone: chrono_tz::Tz) -> bool {
        let (Some(start), Some(end)) = (minute_of_day(&self.start), minute_of_day(&self.end)) else { return true };
        let zone = self.timezone.as_deref().and_then(|name| name.parse().ok()).unwrap_or(zone);
        let Some(at) = chrono::DateTime::from_timestamp_millis(at_ms) else { return true };
        let at = at.with_timezone(&zone);
        let minute = at.hour() * 60 + at.minute();
        let today = at.weekday().number_from_monday();
        let yesterday = if today == 1 { 7 } else { today - 1 };
        let on = |day: u32| self.days.is_empty() || self.days.contains(&day);
        if start < end {
            on(today) && (start..end).contains(&minute)
        } else {
            (minute >= start && on(today)) || (minute < end && on(yesterday))
        }
    }

    /// `None` while the hours are open, otherwise when they open next.
    pub(crate) fn opens_at(&self, now_ms: i64, zone: chrono_tz::Tz) -> Option<i64> {
        const MINUTE: i64 = 60_000;
        if self.open_at(now_ms, zone) {
            return None;
        }
        let first = (now_ms.div_euclid(MINUTE) + 1) * MINUTE;
        (0..8 * 24 * 60).map(|n| first + n * MINUTE).find(|at| self.open_at(*at, zone))
    }
}

/// The phone number and the WhatsApp id (`…@lid`) behind some JIDs of one person.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Identity {
    phone: Option<String>,
    lid: Option<String>,
}

impl Identity {
    pub(crate) fn of<'a>(jids: impl IntoIterator<Item = &'a str>) -> Self {
        let mut found = Self::default();
        for jid in jids {
            let Some((user, server)) = jid.trim().split_once('@') else { continue };
            let digits = user.split(':').next().unwrap_or_default();
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            match server {
                "s.whatsapp.net" | "c.us" => found.phone.get_or_insert_with(|| digits.to_owned()),
                "lid" => found.lid.get_or_insert_with(|| digits.to_owned()),
                _ => continue,
            };
        }
        found
    }

    fn known(&self) -> bool {
        self.phone.is_some() || self.lid.is_some()
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Contact {
    pub id: String,
    pub account_id: String,
    pub phone: Option<String>,
    pub lid: Option<String>,
    pub label: String,
    pub may_wake: bool,
    pub may_send: bool,
    pub active_hours: Option<ActiveHours>,
    pub status: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

const CONTACT_COLS: &str =
    "id,account_id,phone,lid,label,may_wake,may_send,active_hours_json,status,created_ms,updated_ms";

fn read_contact(row: &Row<'_>) -> rusqlite::Result<Contact> {
    Ok(Contact {
        id: row.get(0)?,
        account_id: row.get(1)?,
        phone: row.get(2)?,
        lid: row.get(3)?,
        label: row.get(4)?,
        may_wake: row.get::<_, i64>(5)? != 0,
        may_send: row.get::<_, i64>(6)? != 0,
        active_hours: stored_hours(row.get(7)?),
        status: row.get(8)?,
        created_ms: row.get(9)?,
        updated_ms: row.get(10)?,
    })
}

/// The contact behind `who`. When the phone and the id have a row each, the stricter one counts.
fn find_contact(db: &Connection, account_id: &str, who: &Identity) -> rusqlite::Result<Option<Contact>> {
    db.query_row(
        &format!(
            "SELECT {CONTACT_COLS} FROM whatsapp_account_contacts
             WHERE account_id=?1 AND ((?2 IS NOT NULL AND phone=?2) OR (?3 IS NOT NULL AND lid=?3))
             ORDER BY CASE status WHEN 'blocked' THEN 0 WHEN 'approved' THEN 1 ELSE 2 END, created_ms, id LIMIT 1"
        ),
        params![account_id, who.phone, who.lid],
        read_contact,
    )
    .optional()
}

pub(crate) fn contacts(db: &Connection, account_id: &str) -> rusqlite::Result<Vec<Contact>> {
    db.prepare(&format!(
        "SELECT {CONTACT_COLS} FROM whatsapp_account_contacts WHERE account_id=?1
         ORDER BY CASE status WHEN 'request' THEN 0 WHEN 'approved' THEN 1 ELSE 2 END, lower(label), created_ms, id"
    ))?
    .query_map([account_id], read_contact)?
    .collect()
}

/// An inbound message that may wake bots.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Admitted {
    /// The bot the number belongs to: only the number's own trigger wakes it.
    pub owner: Option<String>,
    /// Outside active hours: when they open next.
    pub hold_until_ms: Option<i64>,
}

/// Whether an inbound live message may wake anyone. On a bot's own number that is up to its contacts; an unknown
/// sender under `approved_only` is noted as a request and wakes nobody.
pub(crate) fn admit(
    db: &Connection,
    account_id: &str,
    msg: &IngestMessage,
    is_group: bool,
    at_ms: i64,
    zone: chrono_tz::Tz,
) -> rusqlite::Result<Option<Admitted>> {
    let Some(policy) = AccountPolicy::load(db, account_id)? else { return Ok(None) };
    if !policy.is_bot() {
        return Ok(Some(Admitted::default()));
    }
    if !policy.inbound_wake_enabled {
        return Ok(None);
    }
    let sender = if is_group { msg.sender_jid.as_str() } else { msg.chat_jid.as_str() };
    let who = Identity::of([sender].into_iter().chain(msg.sender_alt_jid.as_deref()));
    let contact = if who.known() { find_contact(db, account_id, &who)? } else { None };
    let allowed = match &contact {
        Some(contact) => {
            // Learn the other name of someone known by one: WhatsApp moves chats from the phone number to the id.
            // Remove any lower-precedence duplicate row holding the learned alias so the winning row keeps both.
            let rank = |s: &str| match s {
                "blocked" => 3,
                "approved" => 2,
                _ => 1,
            };
            if (contact.phone.is_none() && who.phone.is_some()) || (contact.lid.is_none() && who.lid.is_some()) {
                let winner_rank = rank(&contact.status);
                let _ = db.execute(
                    "DELETE FROM whatsapp_account_contacts
                     WHERE account_id=?1 AND id!=?2
                       AND ((?3 IS NOT NULL AND phone=?3) OR (?4 IS NOT NULL AND lid=?4))
                       AND (CASE status WHEN 'blocked' THEN 3 WHEN 'approved' THEN 2 ELSE 1 END) <= ?5",
                    params![account_id, contact.id, who.phone, who.lid, winner_rank],
                );
            }
            db.execute(
                "UPDATE OR IGNORE whatsapp_account_contacts SET phone=coalesce(phone,?2), lid=coalesce(lid,?3)
                 WHERE id=?1 AND ((phone IS NULL AND ?2 IS NOT NULL) OR (lid IS NULL AND ?3 IS NOT NULL))",
                params![contact.id, who.phone, who.lid],
            )?;
            match contact.status.as_str() {
                "approved" => contact.may_wake,
                "request" => !policy.approved_only(),
                _ => false,
            }
        }
        None => {
            if policy.approved_only() && !is_group && who.known() {
                let label: String = msg.sender_name.trim().chars().take(80).collect();
                db.execute(
                    "INSERT OR IGNORE INTO whatsapp_account_contacts
                        (id,account_id,phone,lid,label,may_wake,may_send,status,created_ms,updated_ms)
                     SELECT ?1,?2,?3,?4,?5,1,1,'request',?6,?6
                     WHERE (SELECT count(*) FROM whatsapp_account_contacts WHERE account_id=?2 AND status='request')<?7",
                    params![random_hex_id(), account_id, who.phone, who.lid, label, at_ms, MAX_REQUESTS],
                )?;
            }
            !policy.approved_only()
        }
    };
    if !allowed {
        return Ok(None);
    }
    let hours = contact.and_then(|contact| contact.active_hours).or_else(|| policy.active_hours.clone());
    Ok(Some(Admitted {
        owner: policy.owner().map(str::to_owned),
        hold_until_ms: hours.and_then(|hours| hours.opens_at(at_ms, zone)),
    }))
}

/// Why a message from `account_id` to `chat_jid` must not go out, if so. Only a bot's own number has this list.
/// `reviewed`: a person approved this very message, which stands in for the approved contact, but not for a block.
/// Groups are up to the grant's `allow_groups`.
pub(crate) fn outbound_refusal(
    db: &Connection,
    account_id: &str,
    chat_jid: &str,
    reviewed: bool,
) -> rusqlite::Result<Option<String>> {
    let Some(policy) = AccountPolicy::load(db, account_id)?.filter(AccountPolicy::is_bot) else { return Ok(None) };
    if chat_jid.trim().ends_with("@g.us") {
        return Ok(None);
    }
    let contact = find_contact(db, account_id, &Identity::of([chat_jid]))?;
    Ok(match contact.as_ref().map(|contact| (contact.status.as_str(), contact.may_send)) {
        Some(("blocked", _)) => Some("This contact is blocked for this WhatsApp number.".into()),
        _ if reviewed => None,
        Some(("approved", true)) => None,
        Some(("approved", false)) => Some("Sending to this contact is turned off for this WhatsApp number.".into()),
        _ if policy.approved_only() => Some(
            "This WhatsApp number may only write to approved contacts, and this chat is not one. Ask the person to approve the contact in Integrations, or use whatsapp_draft."
                .into(),
        ),
        _ => None,
    })
}

/// Gives the owner of a bot's number its rights and its trigger, in the caller's transaction. `fresh`: the number was
/// just given to this bot or linked for the first time. Otherwise what the person changed since then stays.
pub(crate) fn settle_owner(db: &Connection, account_id: &str, fresh: bool, at_ms: i64) -> rusqlite::Result<()> {
    let Some(policy) = AccountPolicy::load(db, account_id)? else { return Ok(()) };
    let owner: Option<(String, String)> = match policy.owner() {
        Some(owner) => db
            .query_row("SELECT id,name FROM bots WHERE id=?1", [owner], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?,
        None => None,
    };
    let Some((owner, name)) = owner else {
        return triggers::remove_direct_whatsapp(db, account_id);
    };
    // Grants go by name; `bots` moves them along when the bot is renamed.
    if fresh {
        db.execute(
            "INSERT INTO whatsapp_bot_grants(account_id,bot_name,access,allow_groups,updated_ms)
             VALUES(?1,?2,'read_send',0,?3)
             ON CONFLICT(account_id,bot_name) DO UPDATE SET access='read_send',updated_ms=excluded.updated_ms",
            params![account_id, name, at_ms],
        )?;
    } else {
        db.execute(
            "INSERT INTO whatsapp_bot_grants(account_id,bot_name,access,allow_groups,updated_ms)
             SELECT ?1,?2,'read_send',0,?3 WHERE NOT EXISTS (
                 SELECT 1 FROM whatsapp_bot_grants WHERE account_id=?1 AND lower(bot_name) IN (lower(?2),lower(?4)))",
            params![account_id, name, at_ms, owner],
        )?;
    }
    triggers::ensure_direct_whatsapp(
        db,
        account_id,
        &owner,
        (fresh || !policy.inbound_wake_enabled).then_some(policy.inbound_wake_enabled),
        at_ms,
    )?;
    Ok(())
}

/// The person's settings for one number, from the create and update requests. A field left out stays as it is.
#[derive(Clone, Debug, Default)]
pub(crate) struct OwnershipChange {
    pub purpose: Option<String>,
    /// A bot's id or name.
    pub owner_bot: Option<String>,
    pub contact_policy: Option<String>,
    pub inbound_wake_enabled: Option<bool>,
    /// `Some(None)` goes back to the default.
    pub rate_limit_account_10m: Option<Option<i64>>,
    pub rate_limit_chat_10m: Option<Option<i64>>,
    pub active_hours: Option<Option<ActiveHours>>,
}

impl OwnershipChange {
    pub(crate) fn is_empty(&self) -> bool {
        self.purpose.is_none()
            && self.owner_bot.is_none()
            && self.contact_policy.is_none()
            && self.inbound_wake_enabled.is_none()
            && self.rate_limit_account_10m.is_none()
            && self.rate_limit_chat_10m.is_none()
            && self.active_hours.is_none()
    }
}

pub(crate) type Refusal = (StatusCode, String);

fn broken(_: rusqlite::Error) -> Refusal {
    (StatusCode::INTERNAL_SERVER_ERROR, "Could not save the WhatsApp account.".into())
}

fn bad(message: &str) -> Refusal {
    (StatusCode::BAD_REQUEST, message.to_owned())
}

/// Saves `change` for `account_id` in the caller's transaction, with the owner's grant and trigger once it is linked.
pub(crate) fn apply_ownership(
    db: &Connection,
    account_id: &str,
    change: &OwnershipChange,
    at_ms: i64,
) -> Result<(), Refusal> {
    let before = AccountPolicy::load(db, account_id)
        .map_err(broken)?
        .ok_or((StatusCode::NOT_FOUND, "WhatsApp account not found.".to_owned()))?;
    let purpose = match change.purpose.as_deref() {
        Some(purpose @ ("personal" | "shared" | "bot")) => purpose.to_owned(),
        Some(_) => return Err(bad("purpose must be 'personal', 'shared' or 'bot'.")),
        // Naming an owner says it all.
        None if change.owner_bot.is_some() => "bot".to_owned(),
        None => before.purpose.clone(),
    };
    let owner = if purpose == "bot" {
        match change.owner_bot.as_deref().map(str::trim) {
            Some(wanted) => Some(
                db.query_row(
                    "SELECT id FROM bots WHERE id=?1 OR lower(name)=lower(?1) ORDER BY id=?1 DESC LIMIT 1",
                    [wanted],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(broken)?
                .ok_or((StatusCode::NOT_FOUND, "No bot has this id or name.".to_owned()))?,
            ),
            None => before.owner_bot_id.clone(),
        }
    } else if change.owner_bot.is_some() {
        return Err(bad("owner_bot_id needs purpose 'bot'."));
    } else {
        None
    };
    if purpose == "bot" && owner.is_none() {
        return Err(bad("A bot's number needs owner_bot_id."));
    }
    if let Some(owner) = &owner {
        let other: Option<String> = db
            .query_row(
                "SELECT id FROM whatsapp_accounts WHERE owner_bot_id=?1 AND id!=?2",
                params![owner, account_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(broken)?;
        if let Some(other) = other {
            return Err((StatusCode::CONFLICT, format!("This bot already has a WhatsApp number (account {other}).")));
        }
    }
    let becomes_bot = purpose == "bot" && before.purpose != "bot";
    let policy = match change.contact_policy.as_deref() {
        Some(policy @ ("approved_only" | "anyone")) => policy.to_owned(),
        Some(_) => return Err(bad("contact_policy must be 'approved_only' or 'anyone'.")),
        None if becomes_bot => "approved_only".to_owned(),
        None => before.contact_policy.clone(),
    };
    for limit in [change.rate_limit_account_10m, change.rate_limit_chat_10m].into_iter().flatten().flatten() {
        if !(1..=MAX_RATE_LIMIT).contains(&limit) {
            return Err(bad("A send limit must be from 1 to 500 messages per 10 minutes."));
        }
    }
    let hours = change.active_hours.clone().unwrap_or_else(|| before.active_hours.clone());
    if let Some(hours) = &hours {
        hours.validate().map_err(|why| (StatusCode::BAD_REQUEST, why))?;
    }
    db.execute(
        "UPDATE whatsapp_accounts SET purpose=?2,owner_bot_id=?3,contact_policy=?4,inbound_wake_enabled=?5,
             rate_limit_account_10m=?6,rate_limit_chat_10m=?7,active_hours_json=?8,updated_ms=?9 WHERE id=?1",
        params![
            account_id,
            purpose,
            owner,
            policy,
            i64::from(change.inbound_wake_enabled.unwrap_or(before.inbound_wake_enabled)),
            change.rate_limit_account_10m.unwrap_or(before.rate_limit_account_10m),
            change.rate_limit_chat_10m.unwrap_or(before.rate_limit_chat_10m),
            hours_json(hours.as_ref()),
            at_ms,
        ],
    )
    .map_err(broken)?;
    let linked: bool = db
        .query_row("SELECT jid IS NOT NULL FROM whatsapp_accounts WHERE id=?1", [account_id], |row| row.get(0))
        .map_err(broken)?;
    if let Some(previous) = before.owner_bot_id.as_deref().filter(|previous| owner.as_deref() != Some(*previous)) {
        // The rights came with the number, so they go with it.
        db.execute(
            "DELETE FROM whatsapp_bot_grants WHERE account_id=?1 AND (lower(bot_name)=lower(?2)
                 OR lower(bot_name) IN (SELECT lower(name) FROM bots WHERE id=?2))",
            params![account_id, previous],
        )
        .map_err(broken)?;
    }
    if purpose != "bot" {
        triggers::remove_direct_whatsapp(db, account_id).map_err(broken)?;
    } else if linked {
        settle_owner(db, account_id, owner != before.owner_bot_id || becomes_bot, at_ms).map_err(broken)?;
        if change.inbound_wake_enabled == Some(true)
            && let Some(owner) = &owner
        {
            triggers::ensure_direct_whatsapp(db, account_id, owner, Some(true), at_ms).map_err(broken)?;
        }
    }
    Ok(())
}

fn hours_json(hours: Option<&ActiveHours>) -> Option<String> {
    hours.and_then(|hours| serde_json::to_string(hours).ok())
}

/// Digits of an international phone number without `+`, or why it is not one.
pub(crate) fn e164_digits(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let body = trimmed.strip_prefix('+').unwrap_or(trimmed);
    let digits: String = body.chars().filter(|c| !matches!(c, ' ' | '-' | '(' | ')' | '.')).collect();
    if !(8..=15).contains(&digits.len()) || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Enter the phone number in international form with the country code, such as +48123456789.".into());
    }
    Ok(digits)
}

/// Tells a present field with the value null from a field that was left out.
pub(crate) fn present<'de, T, D>(from: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(from).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkBody {
    #[serde(default)]
    phone_number: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContactBody {
    #[serde(default)]
    phone: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    may_wake: Option<bool>,
    #[serde(default)]
    may_send: Option<bool>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default, deserialize_with = "present")]
    active_hours: Option<Option<ActiveHours>>,
}

impl ContactBody {
    fn validate(&self) -> Result<(), Refusal> {
        if self.label.as_deref().is_some_and(|label| label.chars().count() > 80 || label.chars().any(char::is_control)) {
            return Err(bad("A contact's label is up to 80 plain characters."));
        }
        if self.status.as_deref().is_some_and(|status| !matches!(status, "approved" | "request" | "blocked")) {
            return Err(bad("status must be 'approved', 'request' or 'blocked'."));
        }
        if let Some(Some(hours)) = &self.active_hours {
            hours.validate().map_err(|why| (StatusCode::BAD_REQUEST, why))?;
        }
        Ok(())
    }
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/integrations/whatsapp/accounts/{id}/pairing-code", post(pairing_code_http))
        .route("/api/integrations/whatsapp/accounts/{id}/relink", post(relink_http))
        .route("/api/integrations/whatsapp/accounts/{id}/contacts", get(contacts_http).post(add_contact_http))
        .route(
            "/api/integrations/whatsapp/accounts/{id}/contacts/{contact}",
            patch(edit_contact_http).delete(remove_contact_http),
        )
}

fn refuse((status, message): Refusal) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn no_history() -> Refusal {
    (StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.".into())
}

fn known_account(w: &Workspace, id: &str) -> Result<(), Refusal> {
    let db = w.history.db().map_err(|_| no_history())?;
    AccountPolicy::load(&db, id)
        .map_err(broken)?
        .map(|_| ())
        .ok_or((StatusCode::NOT_FOUND, "WhatsApp account not found.".into()))
}

/// Asks WhatsApp for a code to type on the phone. The code shows up in `GET …/{id}/qr`, beside the QR.
fn start_pairing_code(w: &Workspace, id: &str, phone: Option<&str>) -> Result<Value, Refusal> {
    known_account(w, id)?;
    let digits = e164_digits(phone.unwrap_or_default()).map_err(|why| (StatusCode::BAD_REQUEST, why))?;
    manager_for(&w.history).request_pairing_code(id, &digits).map_err(|why| (StatusCode::CONFLICT, why))?;
    Ok(json!({ "account_id": id, "status": "pairing", "pairing_phone": digits }))
}

async fn pairing_code_http(State(w): State<Workspace>, Path(id): Path<String>, Json(body): Json<LinkBody>) -> Response {
    match start_pairing_code(&w, &id, body.phone_number.as_deref()) {
        Ok(value) => (StatusCode::ACCEPTED, Json(value)).into_response(),
        Err(why) => refuse(why),
    }
}

/// Links a number again that the phone unlinked: with a phone number by code, otherwise by QR.
async fn relink_http(State(w): State<Workspace>, Path(id): Path<String>, body: Option<Json<LinkBody>>) -> Response {
    let phone = body.and_then(|Json(body)| body.phone_number);
    let started = match phone.as_deref() {
        Some(phone) => start_pairing_code(&w, &id, Some(phone)),
        None => known_account(&w, &id).and_then(|()| {
            let mgr = manager_for(&w.history);
            let status: Option<String> = w.history.db().map_err(|_| no_history())?
                .query_row("SELECT status FROM whatsapp_accounts WHERE id=?1", [&id], |r| r.get(0))
                .optional()
                .map_err(broken)?;
            if status.as_deref() != Some(RELINK_REQUIRED) && mgr.has_linked_creds(&id) {
                return Err((StatusCode::CONFLICT, "This WhatsApp account is already linked.".to_owned()));
            }
            mgr.connect(&id).map_err(|why| (StatusCode::CONFLICT, why))?;
            Ok(json!({ "account_id": id, "status": "pairing" }))
        }),
    };
    match started {
        Ok(value) => (StatusCode::ACCEPTED, Json(value)).into_response(),
        Err(why) => refuse(why),
    }
}

async fn contacts_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let list = known_account(&w, &id).and_then(|()| {
        let db = w.history.db().map_err(|_| no_history())?;
        contacts(&db, &id).map_err(broken)
    });
    match list {
        Ok(list) => Json(json!({ "contacts": list })).into_response(),
        Err(why) => refuse(why),
    }
}

/// Adds a contact, or saves the given fields for the one that has this phone number already.
fn save_contact(
    db: &mut Connection,
    account_id: &str,
    contact_id: Option<&str>,
    body: &ContactBody,
    at_ms: i64,
) -> Result<Contact, Refusal> {
    body.validate()?;
    let phone = match body.phone.as_deref() {
        Some(raw) => Some(e164_digits(raw).map_err(|why| (StatusCode::BAD_REQUEST, why))?),
        None if contact_id.is_none() => return Err(bad("A contact needs a phone number.")),
        None => None,
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(broken)?;
    let id: Option<String> = match contact_id {
        Some(contact) => Some(
            tx.query_row(
                "SELECT id FROM whatsapp_account_contacts WHERE id=?1 AND account_id=?2",
                [contact, account_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(broken)?
            .ok_or((StatusCode::NOT_FOUND, "Contact not found.".to_owned()))?,
        ),
        None => tx
            .query_row(
                "SELECT id FROM whatsapp_account_contacts WHERE account_id=?1 AND phone=?2",
                params![account_id, phone],
                |row| row.get(0),
            )
            .optional()
            .map_err(broken)?,
    };
    let id = match id {
        Some(id) => id,
        None => {
            let id = random_hex_id();
            tx.execute(
                "INSERT INTO whatsapp_account_contacts(id,account_id,phone,status,created_ms,updated_ms)
                 VALUES(?1,?2,?3,'approved',?4,?4)",
                params![id, account_id, phone, at_ms],
            )
            .map_err(broken)?;
            id
        }
    };
    // Adding someone who had only asked approves them.
    let status = body.status.clone().or_else(|| contact_id.is_none().then(|| "approved".to_owned()));
    tx.execute(
        "UPDATE whatsapp_account_contacts SET phone=coalesce(?2,phone),label=coalesce(?3,label),
             may_wake=coalesce(?4,may_wake),may_send=coalesce(?5,may_send),status=coalesce(?6,status),
             active_hours_json=CASE WHEN ?7 THEN ?8 ELSE active_hours_json END,updated_ms=?9 WHERE id=?1",
        params![
            id,
            phone,
            body.label.as_deref().map(str::trim),
            body.may_wake.map(i64::from),
            body.may_send.map(i64::from),
            status,
            body.active_hours.is_some(),
            hours_json(body.active_hours.as_ref().and_then(Option::as_ref)),
            at_ms,
        ],
    )
    .map_err(|e| match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::ConstraintViolation) => {
            (StatusCode::CONFLICT, "Another contact of this account has this phone number.".to_owned())
        }
        _ => broken(e),
    })?;
    let saved = tx
        .query_row(&format!("SELECT {CONTACT_COLS} FROM whatsapp_account_contacts WHERE id=?1"), [&id], read_contact)
        .map_err(broken)?;
    tx.commit().map_err(broken)?;
    Ok(saved)
}

fn save_contact_http(w: &Workspace, id: &str, contact: Option<&str>, body: &ContactBody) -> Response {
    let saved = known_account(w, id).and_then(|()| {
        let mut db = w.history.db().map_err(|_| no_history())?;
        save_contact(&mut db, id, contact, body, now())
    });
    match saved {
        Ok(saved) => {
            w.history.notify_changed();
            Json(saved).into_response()
        }
        Err(why) => refuse(why),
    }
}

async fn add_contact_http(State(w): State<Workspace>, Path(id): Path<String>, Json(body): Json<ContactBody>) -> Response {
    save_contact_http(&w, &id, None, &body)
}

async fn edit_contact_http(
    State(w): State<Workspace>,
    Path((id, contact)): Path<(String, String)>,
    Json(body): Json<ContactBody>,
) -> Response {
    save_contact_http(&w, &id, Some(&contact), &body)
}

async fn remove_contact_http(State(w): State<Workspace>, Path((id, contact)): Path<(String, String)>) -> Response {
    let removed = w.history.db().map_err(|_| no_history()).and_then(|db| {
        db.execute("DELETE FROM whatsapp_account_contacts WHERE id=?1 AND account_id=?2", [&contact, &id])
            .map_err(broken)
    });
    match removed {
        Ok(0) => refuse((StatusCode::NOT_FOUND, "Contact not found.".into())),
        Ok(_) => {
            w.history.notify_changed();
            Json(json!({ "id": contact, "deleted": true })).into_response()
        }
        Err(why) => refuse(why),
    }
}

/// Tells the person, in the owner's chat, that its number has to be linked again.
pub(crate) fn tell_unlinked(ctx: &bots::Ctx<'_>, account_id: &str) -> rusqlite::Result<()> {
    let found: Option<(String, String, Option<String>)> = ctx
        .db
        .query_row(
            "SELECT b.id,a.label,a.phone_number FROM whatsapp_accounts a JOIN bots b ON b.id=a.owner_bot_id
             WHERE a.id=?1 AND a.purpose='bot'",
            [account_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((bot, label, phone)) = found {
        let line = format!(
            "WhatsApp unlinked this bot's number {} ({label}). Nothing was deleted. Link it again in Integrations.",
            phone.as_deref().unwrap_or("")
        );
        bots::rules::entry(ctx, &bot, "notice", &line, bots::rules::About::default(), true, true)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
