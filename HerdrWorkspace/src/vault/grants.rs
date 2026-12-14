//! SQLite is agent-writable. A standing grant needs a Vault-authenticated
//! proof bound to the owner and the exact sealed entry, including its nonce.
use super::{ApiError, DISABLED, Sealed, StoreError, Stored, Vault, Workspace, saved};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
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

// Separate namespace from hex secret IDs. The binding is authenticated
// associated data on disk and part of the checked payload in Keychain.
fn binding(bot: &str, name: &str, entry: &Stored) -> Result<String, StoreError> {
    serde_json::to_string(&(
        bot,
        name,
        &entry.id,
        &entry.name,
        &entry.nonce,
        ring::digest::digest(&ring::digest::SHA256, &entry.bytes).as_ref(),
    ))
    .map_err(|_| StoreError)
}

pub(super) fn create(
    db: &Connection,
    vault: &Vault,
    bot: &str,
    name: &str,
    entry: &Stored,
) -> Result<Sealed, ApiError> {
    let id: String = db
        .query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))
        .map_err(StoreError::from)?;
    let proof = vault.seal(
        &format!("grant-{id}"),
        entry.revision,
        &binding(bot, name, entry)?,
        "approved".into(),
    )?;
    db.execute(
        "INSERT INTO vault_bot_grants(id,bot,name,entry_id,revision,nonce,proof)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            id,
            bot,
            name,
            entry.id,
            entry.revision,
            proof.nonce.as_slice(),
            proof.bytes
        ],
    )
    .map_err(StoreError::from)?;
    Ok(proof)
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
    let Some((id, entry_id, revision, nonce, bytes)) = db.query_row(
        "SELECT g.id,g.entry_id,g.revision,g.nonce,g.proof FROM vault_bot_grants g
         JOIN bots b ON b.id=g.bot WHERE g.bot=?1 AND g.name=?2 COLLATE BINARY AND b.removed_ms IS NULL",
        [bot,name], |r| Ok((r.get::<_, String>(0)?,r.get::<_, String>(1)?,r.get::<_, i64>(2)?,
            r.get::<_, Vec<u8>>(3)?,r.get::<_, Vec<u8>>(4)?)),
    ).optional()? else { return Ok(None) };
    let Some(entry) = saved(db, name)? else {
        return Ok(None);
    };
    if entry.id != entry_id
        || entry.revision != revision
        || super::workload::reserved_name(&entry.name)
    {
        return Ok(None);
    }
    let proof = Stored {
        id: format!("grant-{id}"),
        name: binding(bot, name, &entry)?,
        revision,
        nonce,
        bytes,
    };
    vault.check_exec_entry(&proof).map_err(|_| StoreError)?;
    Ok(Some(entry))
}

pub(super) fn remove(db: &Connection, vault: &Vault, id: &str) -> Result<(), StoreError> {
    let nonce = db
        .query_row(
            "DELETE FROM vault_bot_grants WHERE id=?1 RETURNING nonce",
            [id],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    if let Some(nonce) = nonce {
        vault.retire_account(db, &format!("grant-{id}"), &nonce)?;
    }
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
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    vault.check(&tx)?;
    remove(&tx, &vault, &id)?;
    tx.commit().map_err(StoreError::from)?;
    vault.finish_retirements(&db);
    Ok(Json(true))
}
