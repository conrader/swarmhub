//! SQLite is agent-writable. A standing grant needs a Vault-authenticated
//! proof bound to the owner and the exact sealed entry, including its nonce.
use super::{ApiError, DISABLED, Kind, StoreError, Stored, Vault, Workspace, grant_keys};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Grant {
    pub(super) id: String,
    bot: String,
    name: String,
    bot_id: String,
    /// For a card a grant only lets the bot ask the person to use it.
    kind: Kind,
}

// Every consumer verifies the exact same row, including the labels shown
// to the operator. Require the exact stored spelling even for NOCASE lookups.
const SELECT: &str = "SELECT g.id,g.bot,b.name,g.nonce,g.proof,
       s.id,s.name,s.revision,s.nonce,s.ciphertext,s.kind
    FROM vault_bot_grants g JOIN bots b ON b.id=g.bot
    JOIN vault_secrets s ON s.id=g.entry_id AND s.revision=g.revision
        AND s.name=g.name COLLATE BINARY
    WHERE b.removed_ms IS NULL";

struct Candidate {
    id: String,
    bot: String,
    label: String,
    nonce: Vec<u8>,
    proof: Vec<u8>,
    entry: Stored,
}

fn candidate(r: &rusqlite::Row<'_>) -> rusqlite::Result<Candidate> {
    Ok(Candidate {
        id: r.get(0)?,
        bot: r.get(1)?,
        label: r.get(2)?,
        nonce: r.get(3)?,
        proof: r.get(4)?,
        entry: Stored {
            id: r.get(5)?,
            name: r.get(6)?,
            revision: r.get(7)?,
            nonce: r.get(8)?,
            bytes: r.get(9)?,
            kind: Kind::read(&r.get::<_, String>(10)?),
        },
    })
}

impl Candidate {
    // Stale or forged rows are ordinary misses. A failed key lookup must
    // surface to the operator because we cannot tell which grants are valid.
    fn verify(&self, vault: &Vault) -> Result<bool, StoreError> {
        if super::workload::reserved_name(&self.entry.name) {
            return Ok(false);
        }
        let Some(key) = grant_keys::read(vault, &self.entry.id, &self.bot, &self.id)? else {
            return Ok(false);
        };
        let data = binding(&self.id, &self.nonce, &self.bot, &self.label, &self.entry)?;
        Ok(hmac::verify(&key, &data, &self.proof).is_ok())
    }
}

pub(super) fn list(db: &Connection, vault: &Vault) -> Result<Vec<Grant>, StoreError> {
    let mut statement = db.prepare(&format!("{SELECT} ORDER BY b.name COLLATE NOCASE,g.name"))?;
    let mut rows = statement.query([])?;
    let mut grants = Vec::new();
    while let Some(row) = rows.next()? {
        // A forged or malformed row must not hide unrelated valid grants.
        let Ok(item) = candidate(row) else { continue };
        if item.verify(vault)? {
            grants.push(Grant {
                id: item.id,
                bot: item.label,
                name: item.entry.name,
                bot_id: item.bot,
                kind: item.entry.kind,
            });
        }
    }
    Ok(grants)
}

fn binding(
    id: &str,
    nonce: &[u8],
    bot: &str,
    label: &str,
    entry: &Stored,
) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec(&(
        match entry.kind {
            Kind::Secret => "swarmhub-grant/v3",
            Kind::Card => "swarmhub-grant/v4:card",
        },
        id,
        nonce,
        bot,
        label,
        &entry.id,
        entry.revision,
        &entry.name,
        &entry.nonce,
        ring::digest::digest(&ring::digest::SHA256, &entry.bytes).as_ref(),
    ))
    .map_err(|_| StoreError)
}

pub(super) fn create<'a>(
    db: &Connection,
    vault: &'a Vault,
    bot: &str,
    label: &str,
    entry: &Stored,
) -> Result<grant_keys::Pending<'a>, ApiError> {
    let mut random = [0; 28];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| StoreError)?;
    let (id, nonce) = random.split_at(16);
    let id = id.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let (pending, key) = grant_keys::Pending::create(vault, &entry.id, bot, id.clone())?;
    let proof = hmac::sign(&key, &binding(&id, nonce, bot, label, entry)?);
    db.execute(
        "INSERT INTO vault_bot_grants(id,bot,name,entry_id,revision,nonce,proof)
         VALUES (?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(bot,name) DO UPDATE SET id=excluded.id,name=excluded.name,
            entry_id=excluded.entry_id,revision=excluded.revision,nonce=excluded.nonce,proof=excluded.proof",
        params![
            id,
            bot,
            entry.name,
            entry.id,
            entry.revision,
            nonce,
            proof.as_ref()
        ],
    )
    .map_err(StoreError::from)?;
    Ok(pending)
}

/// The secret a bot may read without asking. A valid grant for a payment card is not one: it only lets the bot ask.
pub(super) fn authorized(
    db: &Connection,
    vault: &Vault,
    owner: Option<&str>,
    name: &str,
) -> Result<Option<Stored>, StoreError> {
    let Some(bot) = owner else { return Ok(None) };
    if super::workload::reserved_name(name) {
        return Ok(None);
    }
    let Some(item) = db.query_row(
        &format!("{SELECT} AND g.bot=?1 AND g.name=?2"),
        [bot, name],
        candidate,
    ).optional()? else {
        return Ok(None);
    };
    if item.entry.kind != Kind::Secret {
        return Ok(None);
    }
    if item.bot != bot || !item.entry.name.eq_ignore_ascii_case(name) {
        return Ok(None);
    }
    // Stale or pre-v3 approvals need a fresh operator decision.
    Ok(item.verify(vault)?.then_some(item.entry))
}

/// The card a bot may ask the person to use for a purchase. It is never a yes to one.
pub(super) fn may_ask(db: &Connection, vault: &Vault, bot: &str, name: &str) -> Result<Option<Stored>, StoreError> {
    let item = db
        .query_row(&format!("{SELECT} AND g.bot=?1 AND g.name=?2"), [bot, name], candidate)
        .optional()?;
    let Some(item) = item.filter(|item| item.entry.kind == Kind::Card && item.bot == bot) else {
        return Ok(None);
    };
    Ok(item.verify(vault)?.then_some(item.entry))
}

pub(super) fn remove(db: &Connection, vault: &Vault, id: &str) -> Result<(String, String), StoreError> {
    let item = db.query_row(&format!("{SELECT} AND g.id=?1"), [id], candidate)?;
    if !item.verify(vault)? {
        return Err(StoreError);
    }
    grant_keys::delete(vault, &item.entry.id, &item.bot, id)?;
    db.execute("DELETE FROM vault_bot_grants WHERE id=?1", [id])?;
    Ok((item.bot, item.entry.name))
}

/// Ends one bot's grant for an entry, also one whose row was hidden or changed.
pub(super) fn forget(db: &Connection, vault: &Vault, entry: &str, bot: &str) -> Result<(), StoreError> {
    grant_keys::forget(vault, entry, bot)?;
    db.execute("DELETE FROM vault_bot_grants WHERE entry_id=?1 AND bot=?2", [entry, bot])?;
    Ok(())
}

pub(super) fn invalidate(db: &Connection, vault: &Vault, entry: &str) -> Result<(), StoreError> {
    grant_keys::invalidate(vault, entry)?;
    db.execute("DELETE FROM vault_bot_grants WHERE entry_id=?1", [entry])?;
    Ok(())
}

pub(super) fn routes() -> Router<Workspace> {
    Router::new().route("/api/vault/grants/{id}/revoke", post(revoke))
}

async fn revoke(
    State(w): State<Workspace>,
    Path(id): Path<String>,
) -> Result<Json<bool>, ApiError> {
    let vault = w.vault.ok_or(DISABLED)?;
    let mut db = w.history.db()?;
    vault.requests.revoke(&mut db, &vault, &id)?;
    Ok(Json(true))
}
