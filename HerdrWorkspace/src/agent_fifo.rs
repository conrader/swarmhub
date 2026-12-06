//! Journal for managed Codex direct sends. The live transport is gated on Core support.
#![allow(dead_code, reason = "The production Core transport is not wired yet")]

use crate::history::{History, StoreError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

#[derive(Debug)]
pub(crate) enum Error {
    Storage(StoreError),
    InvalidInput,
    Disabled,
    Conflict,
}

impl From<StoreError> for Error {
    fn from(error: StoreError) -> Self {
        Self::Storage(error)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error.into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Queued,
    Dispatching,
    Running,
    Cancelled,
    Completed,
    Failed,
}

impl State {
    fn read(value: &str) -> rusqlite::Result<Self> {
        match value {
            "queued" => Ok(Self::Queued),
            "dispatching" => Ok(Self::Dispatching),
            "running" => Ok(Self::Running),
            "cancelled" => Ok(Self::Cancelled),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Status {
    pub id: i64,
    pub state: State,
}

/// Construct only from a server-observed, managed Codex runtime with a live idle composer.
/// These fields must all be compared by Core in the guarded write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdleCodex {
    pub agent_id: String,
    pub core_id: String,
    pub address: String,
    pub created_ms: i64,
    pub launch_key: String,
    pub turn: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Dispatch {
    pub id: i64,
    pub runtime: IdleCodex,
}

/// Authoritative Core evidence scoped to the dispatch ID and the exact runtime and baseline turn.
/// A timeout, disconnected Core, or idle observation alone provides no evidence.
#[derive(Clone, Copy)]
pub(crate) enum Evidence {
    Accepted,
    Completed,
    RejectedBeforeWrite,
    RuntimeExited,
}

pub(crate) struct Queue<'a>(pub &'a History);

impl Queue<'_> {
    /// Zero disables new work. Existing leases can still be reconciled.
    pub(crate) fn set_cap(&self, cap: u32) -> Result<(), Error> {
        let mut db = self.0.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !initialized(&tx)? {
            if cap == 0 {
                return Ok(());
            }
            tx.execute_batch(include_str!("agent_fifo/schema.sql"))?;
        }
        tx.execute(
            "UPDATE agent_fifo_config SET active_cap=?1 WHERE singleton=1",
            [cap],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn submit_codex_direct(
        &self,
        key: &str,
        agent_id: &str,
        prompt: &str,
    ) -> Result<Status, Error> {
        if key.is_empty() || key.len() > 128 || agent_id.is_empty() || agent_id.len() > 256
            || crate::core::validate_task(prompt).is_err()
        {
            return Err(Error::InvalidInput);
        }
        let mut db = self.0.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !initialized(&tx)? {
            return Err(Error::Disabled);
        }
        let digest: [u8; 32] = Sha256::digest(prompt.as_bytes()).into();
        let prior = tx.query_row(
            "SELECT id, state, agent_id, prompt_digest FROM agent_fifo WHERE submission_key=?1",
            [key],
            |row| Ok((read_status(row)?, row.get::<_, String>(2)?, row.get::<_, Vec<u8>>(3)?)),
        ).optional()?;
        if let Some((status, prior_agent, prior_digest)) = prior {
            return if prior_agent == agent_id && prior_digest.as_slice() == digest.as_slice() {
                Ok(status)
            } else {
                Err(Error::Conflict)
            };
        }
        if active_cap(&tx)? == 0 {
            return Err(Error::Disabled);
        }
        tx.execute(
            "INSERT INTO agent_fifo(submission_key, agent_id, prompt_digest) VALUES (?1, ?2, ?3)",
            params![key, agent_id, digest.as_slice()],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Status { id, state: State::Queued })
    }

    pub(crate) fn status(&self, id: i64) -> Result<Option<Status>, Error> {
        let db = self.0.db()?;
        if !initialized(&db)? {
            return Ok(None);
        }
        lookup(&db, id)
    }

    /// Only pending work can be cancelled. A committed lease may already have reached Core.
    pub(crate) fn cancel(&self, id: i64) -> Result<Option<Status>, Error> {
        let mut db = self.0.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !initialized(&tx)? {
            return Ok(None);
        }
        tx.execute("UPDATE agent_fifo SET state='cancelled' WHERE id=?1 AND state='queued'", [id])?;
        let status = lookup(&tx, id)?;
        tx.commit()?;
        Ok(status)
    }

    /// Reserve the oldest job among a workspace-wide snapshot of eligible idle runtimes.
    /// A future coordinator must serialize each claim and guarded write attempt.
    pub(crate) fn claim(&self, idle: &[IdleCodex]) -> Result<Option<Dispatch>, Error> {
        let mut agents = HashSet::new();
        for runtime in idle {
            if runtime.agent_id.is_empty() || runtime.core_id.is_empty()
                || runtime.address.is_empty() || runtime.launch_key.is_empty()
                || runtime.created_ms <= 0 || runtime.turn < 0
                || !agents.insert(runtime.agent_id.as_str())
            {
                return Err(Error::InvalidInput);
            }
        }
        let mut db = self.0.db()?;
        claim_next(&mut db, idle)
    }

    /// After restart, recover leases for evidence lookup only.
    pub(crate) fn outstanding(&self) -> Result<Vec<(i64, IdleCodex)>, Error> {
        let db = self.0.db()?;
        if !initialized(&db)? {
            return Ok(Vec::new());
        }
        let mut query = db.prepare(
            "SELECT id, agent_id, core_id, address, created_ms, launch_key, idle_turn
             FROM agent_fifo WHERE state IN ('dispatching','running') ORDER BY id",
        )?;
        let leases = query.query_map([], |row| {
            Ok((row.get(0)?, IdleCodex {
                agent_id: row.get(1)?, core_id: row.get(2)?, address: row.get(3)?,
                created_ms: row.get(4)?, launch_key: row.get(5)?, turn: row.get(6)?,
            }))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(leases)
    }

    /// Late, repeated and mismatched observations cannot release a subsequent lease.
    pub(crate) fn reconcile(&self, id: i64, runtime: &IdleCodex, evidence: Evidence) -> Result<bool, Error> {
        let (next, allow_running) = match evidence {
            Evidence::Accepted => ("running", false),
            Evidence::Completed => ("completed", true),
            Evidence::RejectedBeforeWrite => ("failed", false),
            Evidence::RuntimeExited => ("failed", true),
        };
        let db = self.0.db()?;
        if !initialized(&db)? {
            return Ok(false);
        }
        let changed = db.execute(
            "UPDATE agent_fifo SET state=?8
             WHERE id=?1 AND agent_id=?2 AND core_id=?3 AND address=?4
               AND created_ms=?5 AND launch_key=?6 AND idle_turn=?7
               AND (state='dispatching' OR (?9 AND state='running'))",
            params![id, runtime.agent_id, runtime.core_id, runtime.address, runtime.created_ms,
                    runtime.launch_key, runtime.turn, next, allow_running],
        )?;
        Ok(changed != 0)
    }
}

fn claim_next(db: &mut Connection, idle: &[IdleCodex]) -> Result<Option<Dispatch>, Error> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if idle.is_empty() || !initialized(&tx)? {
        return Ok(None);
    }
    let cap = active_cap(&tx)?;
    let active: u32 = tx.query_row(
        "SELECT count(*) FROM agent_fifo WHERE state IN ('dispatching','running')",
        [],
        |row| row.get(0),
    )?;
    if active >= cap {
        return Ok(None);
    }

    let mut oldest: Option<Dispatch> = None;
    {
        let mut eligible = tx.prepare(
            "SELECT id FROM agent_fifo WHERE state='queued' AND agent_id=?1
             AND NOT EXISTS (
                 SELECT 1 FROM agent_fifo WHERE state IN ('dispatching','running')
                 AND (agent_id=?1 OR (core_id=?2 AND address=?3))
             )
             ORDER BY id LIMIT 1",
        )?;
        for runtime in idle {
            let id: Option<i64> = eligible.query_row(
                params![runtime.agent_id, runtime.core_id, runtime.address],
                |row| row.get(0),
            ).optional()?;
            if let Some(id) = id {
                if oldest.as_ref().is_none_or(|job| id < job.id) {
                    oldest = Some(Dispatch { id, runtime: runtime.clone() });
                }
            }
        }
    }

    let Some(job) = oldest else {
        return Ok(None);
    };
    let runtime = &job.runtime;
    tx.execute(
        "UPDATE agent_fifo
         SET state='dispatching', core_id=?2, address=?3, created_ms=?4, launch_key=?5, idle_turn=?6
         WHERE id=?1",
        params![job.id, runtime.core_id, runtime.address, runtime.created_ms,
                runtime.launch_key, runtime.turn],
    )?;
    tx.commit()?;
    Ok(Some(job))
}

fn initialized(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='agent_fifo_config')",
        [],
        |row| row.get(0),
    )
}

fn active_cap(db: &Connection) -> rusqlite::Result<u32> {
    db.query_row("SELECT active_cap FROM agent_fifo_config WHERE singleton=1", [], |row| row.get(0))
}

fn read_status(row: &rusqlite::Row<'_>) -> rusqlite::Result<Status> {
    Ok(Status { id: row.get(0)?, state: State::read(row.get_ref(1)?.as_str()?)? })
}

fn lookup(db: &Connection, id: i64) -> Result<Option<Status>, Error> {
    Ok(db.query_row("SELECT id, state FROM agent_fifo WHERE id=?1", [id], read_status).optional()?)
}

#[cfg(test)]
mod tests;
