//! A key the browser bot made at a site and the server read there (`browser_box::vault_capture`).
//! One decision of the person saves it and lets exactly one named bot use it; before that nobody can.
//!
//! The value waits encrypted under a key of its own in this process's memory, like a chat proposal, and is never
//! written anywhere for the Vault. It waits as long as an ordinary request instead of 15 minutes: a site shows such
//! a key once, so a card that runs out leaves a live key at the site that nobody holds. A restart loses the value.
//! Only names and hosts are noted on disk, so that the bots can then be told to make the key again.
use super::{
    Action, Desk, Failure, Grant, ONCE_MS, PENDING_MS, REUSABLE_MS, REUSABLE_USES, Record, Request, STALE,
    SessionRequests, Vault, grants, local, now, post_wake, proposal::Proposal, random_id, saved, version,
};
use crate::{
    ApiError,
    bots::Bot,
    history::{History, StoreError},
};
use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const CAPTURE_MS: i64 = PENDING_MS;

/// What newer apps can show beside the ordinary request fields.
#[derive(Serialize, Clone)]
pub(super) struct Card {
    made_by: String,
    host: String,
}

/// Who made the key and where, kept with the request.
pub(super) struct Made {
    by: String,
    host: String,
}

/// Checked before the button is pressed: who makes the key, for whom, under which name.
pub(crate) struct Order {
    maker: Bot,
    user: Bot,
    name: String,
}

impl Order {
    pub(crate) fn for_bot(&self) -> &str {
        &self.user.name
    }
}

/// Without any value: enough to tell the bots that a waiting key was lost.
#[derive(Serialize, Deserialize)]
struct Note {
    name: String,
    host: String,
    maker: String,
    user: String,
}

/// One line without control characters, for the card.
fn plain(text: &str, most: usize) -> String {
    let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(most).collect()
}

/// Requests of a bot's launch are kept by launch; a captured key belongs to the bot, whichever launch it runs in.
fn own_key(bot: &str, name: &str) -> (String, String) {
    (format!("bot:{bot}"), name.to_ascii_lowercase())
}

/// Where this bot's request for `name` is: a live captured key first, then the launch's own request.
pub(super) fn record_key(records: &SessionRequests, launch: &str, owner: Option<&str>, name: &str, at: i64) -> (String, String) {
    let launch = (launch.to_owned(), name.to_ascii_lowercase());
    let Some(owner) = owner else { return launch };
    let captured = own_key(owner, name);
    let live = records.get(&captured).is_some_and(|record| {
        record.expires > at && matches!(record.grant, Grant::Captured(_) | Grant::Approved { .. })
    });
    if live || (records.contains_key(&captured) && !records.contains_key(&launch)) { captured } else { launch }
}

impl Desk {
    fn stage_capture(
        &self, order: &Order, host: &str, label: &str, description: &str, value: &str, at: i64,
    ) -> Result<bool, StoreError> {
        let proposal = Box::new(Proposal::seal(value)?);
        let mut records = self.records.lock().map_err(|_| StoreError)?;
        let key = own_key(&order.user.id, &order.name);
        if records.get(&key).is_some_and(|r| r.expires > at && matches!(r.grant, Grant::Captured(_))) || records.len() >= 1024 {
            return Ok(false);
        }
        // The same bot's own request for this name had no value yet: this one card answers it too.
        records.retain(|_, r| !(r.owner.as_deref() == Some(order.user.id.as_str())
            && r.request.name.eq_ignore_ascii_case(&order.name)
            && matches!(r.grant, Grant::Pending(_))));
        let (maker, user) = (plain(&order.maker.name, 60), plain(&order.user.name, 60));
        let mut text = format!(
            "{maker} made a key for {user} at {host}. Save it and let {user} use it? Allow permanently is recommended. Cancel does not save it."
        );
        let why = plain(description, 300);
        if !why.is_empty() {
            text.push_str(&format!(" {maker} says: {why}"));
        }
        let label = plain(label, 80);
        records.insert(key, Record {
            request: Request {
                id: random_id()?,
                bot: order.user.name.clone(),
                name: order.name.clone(),
                label: if label.is_empty() { format!("New key from {host}") } else { label },
                description: text,
                needs_value: false,
                // Installed apps then offer the allow choices; "accept proposal" would save it without access.
                proposal: false,
                can_allow_permanently: true,
                capture: Some(Card { made_by: order.maker.name.clone(), host: host.into() }),
                purchase: None,
            },
            owner: Some(order.user.id.clone()),
            expires: at + CAPTURE_MS,
            grant: Grant::Captured(proposal),
            made: Some(Made { by: order.maker.id.clone(), host: host.into() }),
            main_until: None,
            refused_before: false,
        });
        Ok(true)
    }

    /// The person's one decision: nothing is saved without access, and no access is given without saving.
    pub(super) fn resolve_capture(
        records: &mut SessionRequests, key: &(String, String), db: &mut Connection, vault: &Vault,
        action: &Action, value: Option<String>, at: i64,
    ) -> Result<String, ApiError> {
        if value.is_some() {
            return Err(Failure::Input("Choose the requested Vault action.").into());
        }
        let record = records.get(key).ok_or(STALE)?;
        let (Grant::Captured(proposal), Some(made), Some(owner)) = (&record.grant, &record.made, record.owner.clone()) else {
            return Err(STALE);
        };
        let (name, id, host) = (record.request.name.clone(), record.request.id.clone(), made.host.clone());
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(StoreError::from)?;
        let (scope, limits) = match action {
            Action::Cancel => {
                let end = format!("Vault request {id} for {name} was denied, and the key was not saved.");
                let clean = format!("{end} Delete the unused key at {host} if you can, and do not make another unless asked.");
                tell(&tx, &owner, &made.by, &format!("{end} Continue without it."), &clean, &clean, at)?;
                tx.commit().map_err(StoreError::from)?;
                let record = records.get_mut(key).ok_or(STALE)?;
                record.grant = Grant::Cancelled;
                record.expires = at + ONCE_MS;
                return Ok(name);
            }
            Action::AcceptProposal | Action::ApprovePurchase => return Err(STALE),
            Action::Save => (format!("one command within {} minutes", ONCE_MS / 60_000), Some((ONCE_MS, 1))),
            Action::AllowRepeated => (
                format!("up to {REUSABLE_USES} commands within {} minutes", REUSABLE_MS / 60_000),
                Some((REUSABLE_MS, REUSABLE_USES)),
            ),
            Action::AllowPermanently => ("permanent access until revoked".into(), None),
        };
        // The card named this bot; a removed or renamed one is not what the person agreed to.
        let user = crate::bots::one(&tx, &owner).map_err(StoreError::from)?.ok_or(STALE)?;
        if user.name != record.request.bot {
            return Err(STALE);
        }
        // Refuses a name that was taken meanwhile; the card then stays, so the person can rename the other entry.
        let (created, sealed) = vault.create(&tx, &name, proposal.open()?)?;
        let entry = version(&tx, &created.id, created.revision)?;
        crate::bots::playbooks::seed_vault_reference(&tx, &owner, &name).map_err(StoreError::from)?;
        let proof = match limits {
            None => Some(grants::create(&tx, vault, &owner, &user.name, &entry)?),
            Some(_) => None,
        };
        let go = format!("Vault request {id} for {name} was approved ({scope}). The key from {host} is saved. Resume the blocked task now with vault exec --name {name} -- COMMAND.");
        tell(&tx, &owner, &made.by, &go,
            &format!("Vault request {id} for {name} was approved: the key from {host} is saved and its bot was told. You have no access to it."), &go, at)?;
        tx.commit().map_err(StoreError::from)?;
        sealed.commit();
        if let Some(proof) = proof {
            proof.commit();
        }
        let same = |record: &Record| record.owner.as_deref() == Some(owner.as_str()) && record.request.name.eq_ignore_ascii_case(&name);
        match limits {
            // No temporary fallback after a permanent grant is revoked.
            None => records.retain(|_, record| !same(record)),
            Some((duration, remaining)) => {
                records.retain(|other, record| other == key || !same(record));
                let record = records.get_mut(key).ok_or(STALE)?;
                record.grant = Grant::Approved { entry, remaining };
                record.expires = at + duration;
            }
        }
        Ok(name)
    }

    /// Drops captured keys nobody decided on and tells their bots.
    fn expire_captures(&self, db: &mut Connection, at: i64) -> Result<bool, StoreError> {
        let mut records = self.records.lock().map_err(|_| StoreError)?;
        let gone = |record: &Record| record.expires <= at && matches!(record.grant, Grant::Captured(_));
        if !records.values().any(gone) {
            return Ok(false);
        }
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for record in records.values().filter(|record| gone(record)) {
            if let (Some(owner), Some(made)) = (&record.owner, &record.made) {
                lost(&tx, owner, &made.by, &record.request.name, &made.host, "nobody decided on it in time", at)?;
            }
        }
        tx.commit()?;
        records.retain(|_, record| !gone(record));
        Ok(true)
    }

    fn notes(&self) -> Vec<Note> {
        let Ok(records) = self.records.lock() else { return Vec::new() };
        records.values()
            .filter(|record| matches!(record.grant, Grant::Captured(_)))
            .filter_map(|record| Some(Note {
                name: record.request.name.clone(),
                host: record.made.as_ref()?.host.clone(),
                maker: record.made.as_ref()?.by.clone(),
                user: record.owner.clone()?,
            }))
            .collect()
    }
}

/// Wakes the bot the key is for and the bot that made it; one that is both gets `to_both`.
fn tell(db: &Connection, user: &str, maker: &str, to_user: &str, to_maker: &str, to_both: &str, at: i64) -> Result<(), StoreError> {
    let texts = if user == maker { vec![(user, to_both)] } else { vec![(user, to_user), (maker, to_maker)] };
    for (bot, text) in texts {
        if crate::bots::one(db, bot)?.is_some() {
            post_wake(db, bot, &format!("[SwarmHub] {text}"), at)?;
        }
    }
    Ok(())
}

fn lost(db: &Connection, user: &str, maker: &str, name: &str, host: &str, why: &str, at: i64) -> Result<(), StoreError> {
    let end = format!("The new key {name} from {host} was lost: {why}. It was not saved.");
    let again = format!("{end} Delete the unused key at {host}. If it is still needed, make a new one with browser_vault_capture.");
    tell(db, user, maker, &format!("{end} It must be made again if it is still needed."), &again, &again, at)
}

fn notes_file(data: &Path) -> PathBuf {
    data.join("vault-captures.json")
}

impl Vault {
    /// Every check that can fail is made before a key exists at the site.
    pub(crate) fn capture_order(&self, history: &History, maker: &str, for_bot: Option<&str>, name: &str) -> Result<Order, String> {
        if !local::env_name(name) {
            return Err("Invalid 'name': use an environment name such as SERVICE_API_KEY (letters, digits and underscores).".into());
        }
        self.check_can_create_blind(history, name)?;
        let unread = |_| "Could not read the list of bots.".to_string();
        let db = history.db().map_err(|_| "Vault database is unavailable.".to_string())?;
        let maker = crate::bots::one(&db, maker).map_err(unread)?.ok_or("This session does not belong to a SwarmHub bot.")?;
        let user = match for_bot.map(str::trim) {
            None => maker.clone(),
            Some(wanted) => {
                let bots = crate::bots::all(&db).map_err(unread)?;
                let mut named: Vec<&Bot> = bots.iter().filter(|bot| bot.name.to_lowercase() == wanted.to_lowercase()).collect();
                if named.is_empty() {
                    named = bots.iter().filter(|bot| bot.id == wanted || bot.agent_name == wanted).collect();
                }
                match named.as_slice() {
                    [one] => (*one).clone(),
                    [] => return Err("No bot has the name in 'for_bot'. Nothing was pressed.".into()),
                    _ => return Err("More than one bot has the name in 'for_bot'. Nothing was pressed.".into()),
                }
            }
        };
        let at = now();
        let records = self.requests.records.lock().map_err(|_| "Vault requests are unavailable.".to_string())?;
        let waiting = records.values().filter(|r| r.expires > at && matches!(r.grant, Grant::Captured(_)));
        if waiting.clone().any(|r| r.request.name.eq_ignore_ascii_case(name)) {
            return Err("A captured key with this name already waits for the person. Nothing was pressed.".into());
        }
        if waiting.count() >= 16 || records.len() >= 1000 {
            return Err("Too many Vault requests wait for the person. Nothing was pressed.".into());
        }
        drop(records);
        Ok(Order { maker, user, name: name.into() })
    }

    /// Puts the one card in front of the person. The error never holds the value.
    pub(crate) fn capture_waits(
        &self, data: &Path, order: &Order, host: &str, label: &str, description: &str, value: &str,
    ) -> Result<(), String> {
        let staged = self.requests.stage_capture(order, host, label, description, value, now());
        if !matches!(staged, Ok(true)) {
            return Err(format!("The key was made at {host}, but it could not be kept for the person. Delete it there, then try again."));
        }
        self.note_captures(data);
        Ok(())
    }

    fn note_captures(&self, data: &Path) {
        let notes = self.requests.notes();
        let file = notes_file(data);
        let kept = if notes.is_empty() {
            match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            serde_json::to_vec(&notes).map_err(std::io::Error::other).and_then(|bytes| std::fs::write(&file, bytes))
        };
        if kept.is_err() {
            eprintln!("Could not note which captured keys wait for the person.");
        }
    }

    /// Once at the start: keys that waited when the server stopped are gone, and their bots are told.
    pub(crate) fn captures_lost(&self, history: &History, data: &Path) -> Result<bool, StoreError> {
        let Ok(bytes) = std::fs::read(notes_file(data)) else { return Ok(false) };
        let notes: Vec<Note> = serde_json::from_slice(&bytes).unwrap_or_default();
        let mut db = history.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut told = false;
        for note in notes {
            // Decided just before the stop.
            if saved(&tx, &note.name)?.is_none() {
                lost(&tx, &note.user, &note.maker, &note.name, &note.host, "SwarmHub restarted before the person decided", now())?;
                told = true;
            }
        }
        tx.commit()?;
        self.note_captures(data);
        Ok(told)
    }

    /// Now and then: ends captured keys that ran out and keeps the note on disk current.
    pub(crate) fn sweep_captures(&self, history: &History, data: &Path) -> Result<bool, StoreError> {
        let ended = {
            let mut db = history.db()?;
            self.requests.expire_captures(&mut db, now())?
        };
        self.note_captures(data);
        Ok(ended)
    }
}

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;
