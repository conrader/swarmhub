//! A durable reservation fences provider submission. Recovery never submits.
use super::{Payload, Version, comms, gmail, is_latest};
use crate::{
    fleet_policy::{Authority, Evidence, principals::Purpose},
    history,
    parks::{self, Blocker, Error, ParkRef, State},
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct Executor {
    backend: Backend,
}

#[derive(Clone)]
enum Backend {
    #[cfg(test)]
    Gmail(gmail::Account, Arc<dyn Adapter>),
    Comms(Arc<dyn comms::Adapter>),
}

#[cfg(test)]
pub(crate) trait Adapter: Send + Sync {
    fn submit(&self, email: &super::Email, message_id: &str, reserved_ms: i64) -> gmail::SendReply;
    fn lookup(&self, email: &super::Email, message_id: &str, reserved_ms: i64) -> Option<String>;
}

impl Executor {
    #[cfg(test)]
    pub(crate) fn fixture(account: gmail::Account, adapter: Arc<dyn Adapter>) -> Self {
        Self { backend: Backend::Gmail(account, adapter) }
    }

    /// The production service has no enrolled Comms bridge yet.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn for_comms(adapter: Arc<dyn comms::Adapter>) -> Self {
        Self { backend: Backend::Comms(adapter) }
    }

    pub(crate) fn is_comms(&self) -> bool {
        matches!(&self.backend, Backend::Comms(_))
    }

    pub(crate) fn resolve_sender(&self, requested: Option<&str>) -> Option<String> {
        match &self.backend {
            Backend::Comms(adapter) => adapter.verified_sender(requested).filter(|sender| {
                crate::email_drafts::mailbox(sender) && requested.is_none_or(|value| value == sender)
            }),
            #[cfg(test)]
            Backend::Gmail(..) => None,
        }
    }

    pub(crate) fn comms_from(&self, version: &Version) -> Option<String> {
        if !self.is_comms() {
            return None;
        }
        self.approved_email(version).ok().map(|email| email.sender.clone())
    }

    pub(crate) fn validate_stage(&self, email: &super::Email) -> Result<(), Error> {
        if self.is_comms() {
            if self.resolve_sender(Some(&email.sender)).is_none() {
                return Err(Error::Blocked(Blocker::OutboundSender));
            }
            if comms::Dispatch::new("", email).is_none() {
                return Err(Error::InvalidManifest);
            }
        }
        Ok(())
    }

    fn approved_email<'a>(&self, version: &'a Version) -> Result<&'a super::Email, Error> {
        let Payload::Email(email) = &version.payload else {
            return Err(Error::Blocked(Blocker::OutboundDisabled));
        };
        match &self.backend {
            #[cfg(test)]
            Backend::Gmail(account, _) if !account.permits(email) =>
                return Err(Error::Blocked(Blocker::OutboundSender)),
            Backend::Comms(_) => self.validate_stage(email)?,
            #[cfg(test)]
            Backend::Gmail(..) => {}
        }
        Ok(email)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SendStatus {
    Submitting,
    Reconciliation,
    NotSubmitted,
    Accepted,
}

impl rusqlite::types::FromSql for SendStatus {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        match value.as_str()? {
            "submitting" => Ok(Self::Submitting),
            "reconciliation" => Ok(Self::Reconciliation),
            "not_submitted" => Ok(Self::NotSubmitted),
            "accepted" => Ok(Self::Accepted),
            _ => Err(rusqlite::types::FromSqlError::InvalidType),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Receipt {
    draft_id: String,
    version: i64,
    park_id: String,
    attempt: String,
    payload_digest: String,
    message_id: String,
    provider_account: String,
    provider_id: Option<String>,
    status: SendStatus,
    #[serde(skip)]
    approval_id: i64,
    reserved_ms: i64,
    updated_ms: i64,
    accepted_ms: Option<i64>,
}

pub(super) fn receipt_for(db: &Connection, park: &str) -> rusqlite::Result<Option<Receipt>> {
    db.query_row(
        "SELECT draft_id,version,park_id,attempt,payload_digest,message_id,
                provider_account,provider_id,status,reserved_ms,updated_ms,accepted_ms,approval_id
         FROM outbound_receipts WHERE park_id=?1",
        [park], |row| Ok(Receipt {
            draft_id: row.get(0)?, version: row.get(1)?, park_id: row.get(2)?, attempt: row.get(3)?,
            payload_digest: row.get(4)?, message_id: row.get(5)?, provider_account: row.get(6)?,
            provider_id: row.get(7)?, status: row.get(8)?, reserved_ms: row.get(9)?,
            updated_ms: row.get(10)?, accepted_ms: row.get(11)?, approval_id: row.get(12)?,
        }),
    ).optional()
}

pub(super) fn claimable(db: &Connection, version: &Version) -> Result<bool, Error> {
    Ok(match (&version.receipt, version.state) {
        (None, State::Pending) => !parks::has_execution(db, &version.park)?,
        (Some(receipt), State::Failed) if receipt.status == SendStatus::NotSubmitted => {
            check_binding(db, version, receipt)?;
            true
        }
        _ => false,
    })
}

fn check_binding(db: &Connection, version: &Version, receipt: &Receipt) -> Result<(), Error> {
    let bound: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM park_executions WHERE park_id=?1 AND attempt=?2)",
        params![version.park.id, receipt.attempt], |row| row.get(0),
    )?;
    if !bound || receipt.draft_id != version.draft_id || receipt.version != version.version
        || receipt.payload_digest != version.payload_digest
        || receipt.message_id != message_id(&receipt.attempt)
    {
        return Err(Error::Conflict);
    }
    Ok(())
}

fn message_id(attempt: &str) -> String {
    format!("<{attempt}@outbound.swarmhub.invalid>")
}

pub(crate) enum Reservation {
    Claimed,
    Existing(Receipt),
}

pub(crate) fn reserve(
    tx: &Transaction<'_>, park: &ParkRef, authority: &Authority, executor: &Executor,
    claim: impl FnOnce(bool) -> Result<String, Error>,
) -> Result<Reservation, Error> {
    let version = super::for_park(tx, &park.id)?.ok_or(Error::Missing)?;
    if version.park != *park {
        return Err(Error::Conflict);
    }
    let comms = executor.is_comms();
    if comms {
        let mut prior = version.in_flight.iter().filter(|entry| entry.receipt.is_some());
        if let Some(entry) = prior.next() {
            if prior.next().is_some() || version.receipt.is_some() {
                return Err(Error::Conflict);
            }
            let claimed = super::for_park(tx, &entry.park)?.ok_or(Error::Conflict)?;
            let receipt = claimed.receipt.as_ref().ok_or(Error::Conflict)?;
            check_binding(tx, &claimed, receipt)?;
            if claimed.draft_id != version.draft_id || claimed.payload_digest != version.payload_digest {
                return Err(Error::Conflict);
            }
            return Ok(Reservation::Existing(receipt.clone()));
        }
    }
    let claimable = !(comms && version.receipt.is_some()) && claimable(tx, &version)?;
    if !claimable {
        if let Some(receipt) = &version.receipt {
            check_binding(tx, &version, receipt)?;
            return Ok(Reservation::Existing(version.receipt.unwrap()));
        }
        return Err(Error::Conflict);
    }
    if !is_latest(tx, &version)? {
        return Err(Error::Conflict);
    }
    let approval = version.approval.as_ref().filter(|_| !version.approval_revoked)
        .ok_or(Error::Blocked(Blocker::OutboundApproval))?;
    let email = executor.approved_email(&version)?;
    authority.with_park_decision(&**tx, park, Purpose::AuthorizeOutbound,
        Evidence::OperatorSignature(approval), None, |_, _| {
            let approval_id = version.approval_id.ok_or(Error::Conflict)?;
            let attempt = claim(version.receipt.is_some())?;
            let now = history::now();
            if let Some(receipt) = &version.receipt {
                if receipt.attempt != attempt || receipt.provider_account != email.sender
                    || tx.execute(
                        "UPDATE outbound_receipts SET status='submitting',approval_id=?2,updated_ms=?3
                         WHERE park_id=?1 AND status='not_submitted'",
                        params![park.id, approval_id, now],
                    )? != 1
                {
                    return Err(Error::Conflict);
                }
            } else {
                tx.execute(
                    "INSERT INTO outbound_receipts(park_id,draft_id,version,attempt,payload_digest,
                         message_id,provider_account,approval_id,status,reserved_ms,updated_ms)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,'submitting',?9,?9)",
                    params![park.id, version.draft_id, version.version, attempt, version.payload_digest,
                        message_id(&attempt), email.sender, approval_id, now],
                )?;
            }
            Ok(Reservation::Claimed)
        })?
}

pub(crate) fn submit(
    db: &mut Connection, park: &ParkRef, authority: &Authority, evidence: Evidence<'_>,
    executor: &Executor,
) -> Result<Receipt, Error> {
    let version = super::for_park(db, &park.id)?.ok_or(Error::Missing)?;
    let receipt = version.receipt.as_ref().ok_or(Error::Conflict)?;
    let email = executor.approved_email(&version)?;
    if version.park != *park || receipt.provider_account != email.sender
        || !matches!(version.state, State::Executing | State::Reconciliation)
        || !matches!(receipt.status, SendStatus::Submitting | SendStatus::Reconciliation)
        || version.approval_id != Some(receipt.approval_id)
    {
        return Err(Error::Conflict);
    }
    check_binding(db, &version, receipt)?;
    let approval = version.approval.as_ref().filter(|_| !version.approval_revoked)
        .ok_or(Error::Blocked(Blocker::OutboundApproval))?;
    // Both signatures and the protected policy are checked again at the effect boundary.
    // If authorization fails here, the provider was never called.
    let outcome = authority.with_park_decision(&*db, park, Purpose::Execute, evidence, None, |db, _| {
        authority.with_park_decision(db, park, Purpose::AuthorizeOutbound,
            Evidence::OperatorSignature(approval), None, |_, _| {
                match &executor.backend {
                    #[cfg(test)]
                    Backend::Gmail(_, adapter) => adapter.submit(email, &receipt.message_id, receipt.reserved_ms).into(),
                    Backend::Comms(adapter) => {
                        let Some(request) = comms::Dispatch::new(&version.draft_id, email) else {
                            return gmail::Submission::NotSubmitted;
                        };
                        request.outcome(adapter.dispatch(&request))
                    }
                }
            })
    }).and_then(|result| result).unwrap_or(gmail::Submission::NotSubmitted);
    let result = match settle(db, receipt, outcome) {
        Ok(result) => result,
        Err(_) if executor.is_comms() => {
            // The committed claim survives a failed receipt write. Only try to persist uncertainty.
            return Ok(settle(db, receipt, gmail::Submission::Reconciliation).unwrap_or_else(|_| Receipt {
                status: SendStatus::Reconciliation,
                ..receipt.clone()
            }));
        }
        Err(error) => return Err(error),
    };
    if result.status == SendStatus::Reconciliation && !executor.is_comms() {
        return reconcile(db, park, executor);
    }
    Ok(result)
}

pub(super) fn reconcile(db: &mut Connection, park: &ParkRef, executor: &Executor) -> Result<Receipt, Error> {
    let version = super::for_park(db, &park.id)?.ok_or(Error::Missing)?;
    if version.park != *park {
        return Err(Error::Conflict);
    }
    let receipt = version.receipt.as_ref().ok_or(Error::Missing)?;
    check_binding(db, &version, receipt)?;
    if matches!(receipt.status, SendStatus::Accepted | SendStatus::NotSubmitted) {
        return Ok(version.receipt.unwrap());
    }
    // The Comms send log cannot attest to the complete approved payload.
    if executor.is_comms() {
        return settle(db, receipt, gmail::Submission::Reconciliation);
    }
    let email = executor.approved_email(&version)?;
    if receipt.provider_account != email.sender {
        return Err(Error::Blocked(Blocker::OutboundSender));
    }
    let outcome = match &executor.backend {
        #[cfg(test)]
        Backend::Gmail(_, adapter) => adapter.lookup(email, &receipt.message_id, receipt.reserved_ms)
            .filter(|id| gmail::provider_id(id))
            .map_or(gmail::Submission::Reconciliation, gmail::Submission::Accepted),
        Backend::Comms(_) => gmail::Submission::Reconciliation,
    };
    settle(db, receipt, outcome)
}

fn settle(
    db: &mut Connection, receipt: &Receipt, outcome: gmail::Submission,
) -> Result<Receipt, Error> {
    let (status, park_state, provider_id) = match outcome {
        gmail::Submission::Accepted(id) => ("accepted", "verified", Some(id)),
        gmail::Submission::NotSubmitted => ("not_submitted", "failed", None),
        gmail::Submission::Reconciliation => ("reconciliation", "reconciliation", None),
    };
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx.execute(
        "UPDATE outbound_receipts SET status=?3,provider_id=?4,updated_ms=?5,
             accepted_ms=CASE WHEN ?4 IS NULL THEN NULL ELSE ?5 END
         WHERE park_id=?1 AND attempt=?2 AND status IN ('submitting','reconciliation')",
        params![receipt.park_id, receipt.attempt, status, provider_id, history::now()],
    )? == 1 && tx.execute(
        "UPDATE parks SET state=?2 WHERE id=?1 AND state IN ('executing','reconciliation')",
        params![receipt.park_id, park_state],
    )? != 1 {
        return Err(Error::Conflict);
    }
    let current = receipt_for(&tx, &receipt.park_id)?.ok_or(Error::Conflict)?;
    tx.commit()?;
    Ok(current)
}
