use super::{
    api::{Envelope, conflict},
    auth::Node,
    *,
};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Acquire {
    class: String,
    slots: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Token {
    pub lease_id: String,
    pub fencing_epoch: i64,
}

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS leases(
 epoch INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL, owner TEXT NOT NULL,
 class TEXT NOT NULL, slots INTEGER NOT NULL, expires INTEGER NOT NULL, job TEXT UNIQUE
);";

// All decisions and the request receipt share the caller's IMMEDIATE transaction.
pub(super) fn apply(db: &Connection, node: &Node, env: &Envelope, op: &str) -> Result<Value> {
    let owner = env.owner();
    let now = now();
    let expires = now + 60;
    db.execute("DELETE FROM leases WHERE expires<=? AND job IS NULL", [now])?;
    let (id, epoch) = if op == "acquire" {
        let req: Acquire = serde_json::from_value(env.payload.clone())?;
        let slots = req.slots.unwrap_or(1);
        if slots == 0 {
            return Err(conflict("capacity_exhausted"));
        }
        check_capacity(db, node, &req.class, slots, now)?;
        let id = jobs::token()?;
        db.execute(
            "INSERT INTO leases(id,owner,class,slots,expires) VALUES(?,?,?,?,?)",
            params![id, owner, req.class, slots, expires],
        )?;
        (id, db.last_insert_rowid())
    } else {
        let Token {
            lease_id: id,
            fencing_epoch: epoch,
        } = serde_json::from_value(env.payload.clone())?;
        let changed = match op {
            "renew" => db.execute(
                "UPDATE leases SET expires=? WHERE id=? AND epoch=? AND owner=? AND expires>?",
                params![expires, id, epoch, owner, now],
            )?,
            "release" => db.execute(
                "DELETE FROM leases WHERE id=? AND epoch=? AND owner=? AND job IS NULL",
                params![id, epoch, owner],
            )?,
            _ => return Err("invalid action".into()),
        };
        if changed != 1 {
            return Err(conflict("stale_or_occupied"));
        }
        if op == "release" {
            return Ok(json!({"released":true}));
        }
        (id, epoch)
    };
    let (class, slots): (String, u32) = db.query_row(
        "SELECT class,slots FROM leases WHERE epoch=?",
        [epoch],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if op == "renew" {
        check_capacity(db, node, &class, 0, now)?;
    }
    Ok(
        json!({"lease_id":id,"fencing_epoch":epoch,"host":node.policy.node_id,"class":class,"slots":slots,"expires_at":expires}),
    )
}

// Renewal and admission already own their slots. Count occupied leases
// even after expiration until the supervisor confirms cleanup.
pub(super) fn check_capacity(
    db: &Connection,
    node: &Node,
    class: &str,
    additional: u32,
    at: u64,
) -> Result<()> {
    let limit = node.policy.lease_limits.get(class).copied().unwrap_or(0);
    let used: u64 = db.query_row(
        "SELECT coalesce(sum(slots),0) FROM leases
         WHERE class=? AND (expires>? OR job IS NOT NULL)",
        params![class, at],
        |r| r.get(0),
    )?;
    if used + u64::from(additional) > u64::from(limit) {
        return Err(conflict("capacity_exhausted"));
    }
    Ok(())
}
