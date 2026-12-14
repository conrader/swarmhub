//! SQLite is agent-writable. A standing grant needs a Vault-authenticated
//! proof bound to the owner and the exact sealed entry, including its nonce.
use super::{ApiError, DISABLED, StoreError, Stored, Vault, Workspace, grant_keys, saved};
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
}

pub(super) fn list(db: &Connection) -> Result<Vec<Grant>, StoreError> {
    let mut statement = db.prepare(
        "SELECT g.id,b.name,g.name FROM vault_bot_grants g JOIN bots b ON b.id=g.bot
         ORDER BY b.name COLLATE NOCASE,g.name",
    )?;
    Ok(statement
        .query_map([], |r| {
            Ok(Grant {
                id: r.get(0)?,
                bot: r.get(1)?,
                name: r.get(2)?,
            })
        })?
        .collect::<Result<_, _>>()?)
}

// SQLite NOCASE folds ASCII only. Authenticate the same logical name while
// retaining the exact stored name in the sealed entry's identity.
fn binding(
    id: &str,
    nonce: &[u8],
    bot: &str,
    name: &str,
    entry: &Stored,
) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec(&(
        "swarmhub-grant/v2",
        id,
        nonce,
        bot,
        name.to_ascii_lowercase(),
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
    name: &str,
    entry: &Stored,
) -> Result<grant_keys::Pending<'a>, ApiError> {
    let mut random = [0; 28];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| StoreError)?;
    let (id, nonce) = random.split_at(16);
    let id = id.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let (pending, key) = grant_keys::Pending::create(vault, id.clone())?;
    let proof = hmac::sign(&key, &binding(&id, nonce, bot, name, entry)?);
    db.execute(
        "INSERT INTO vault_bot_grants(id,bot,name,entry_id,revision,nonce,proof)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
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
    let Some((id, entry_id, revision, nonce, bytes)) = db
        .query_row(
            "SELECT g.id,g.entry_id,g.revision,g.nonce,g.proof FROM vault_bot_grants g
         JOIN bots b ON b.id=g.bot WHERE g.bot=?1 AND g.name=?2 AND b.removed_ms IS NULL",
            [bot, name],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                    r.get::<_, Vec<u8>>(4)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let Some(entry) = saved(db, name)? else {
        return Ok(None);
    };
    if !entry.name.eq_ignore_ascii_case(name)
        || entry.id != entry_id
        || entry.revision != revision
        || super::workload::reserved_name(&entry.name)
    {
        return Ok(None);
    }
    let key = grant_keys::read(vault, &id)?;
    hmac::verify(&key, &binding(&id, &nonce, bot, name, &entry)?, &bytes)
        .map_err(|_| StoreError)?;
    Ok(Some(entry))
}

pub(super) fn remove(db: &Connection, vault: &Vault, id: &str) -> Result<(), StoreError> {
    // Even if the journal row disappeared or was edited, revoke by the ID
    // selected in the UI. A failed SQL commit can only leave a dead grant.
    grant_keys::delete(vault, id)?;
    db.execute("DELETE FROM vault_bot_grants WHERE id=?1", [id])?;
    Ok(())
}

pub(super) fn invalidate(db: &Connection, vault: &Vault, entry: &str) -> Result<(), StoreError> {
    let ids = db
        .prepare("SELECT id FROM vault_bot_grants WHERE entry_id=?1")?
        .query_map([entry], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in ids {
        remove(db, vault, &id)?;
    }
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
