//! Additive receipts. Callers own the turn lock and scheduling checks. Each
//! mutation belongs in the same short transaction as its future journal
//! projection. Only a committed, successful Intent CAS may authorize IO.
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

#[derive(Debug, PartialEq, Clone, Copy)]
pub(crate) struct Section {
    pub task: i64,
    pub outbox: Option<i64>,
}

pub(crate) struct Request<'a> {
    pub logical: &'a str,
    pub client_id: Option<&'a str>,
    pub launch: &'a str,
    pub address: &'a str,
    pub created_ms: u64,
    pub backend: &'a str,
    pub epoch: i64,
    pub session: &'a str,
    pub payload: &'a [u8],
    pub sections: &'a [Section],
    pub deadline_ms: i64,
}

#[derive(Debug)]
pub(crate) struct Receipt {
    pub logical: String,
    pub attempt: i64,
    pub epoch: i64,
    pub phase: String,
    pub launch: String,
    pub session: String,
    pub turn: Option<String>,
    pub cursor: i64,
    revision: i64,
    digest: Vec<u8>,
    deadline: i64,
    updated: i64,
}

pub(crate) fn latest(db: &Connection, logical: &str) -> rusqlite::Result<Option<Receipt>> {
    db.query_row(
        "SELECT attempt,writer_epoch,phase,launch_key,provider_session,provider_turn,
        evidence_cursor,revision,payload_digest,deadline_ms,updated_ms FROM dispatch_attempts
        WHERE logical_delivery=?1 ORDER BY attempt DESC LIMIT 1",
        [logical],
        |r| {
            Ok(Receipt {
                logical: logical.into(),
                attempt: r.get(0)?,
                epoch: r.get(1)?,
                phase: r.get(2)?,
                launch: r.get(3)?,
                session: r.get(4)?,
                turn: r.get(5)?,
                cursor: r.get(6)?,
                revision: r.get(7)?,
                digest: r.get(8)?,
                deadline: r.get(9)?,
                updated: r.get(10)?,
            })
        },
    )
    .optional()
}

pub(crate) fn sections(db: &Connection, logical: &str) -> rusqlite::Result<Vec<Section>> {
    db.prepare(
        "SELECT task,outbox FROM dispatch_sections WHERE logical_delivery=?1 ORDER BY position",
    )?
    .query_map([logical], |r| {
        Ok(Section {
            task: r.get(0)?,
            outbox: r.get(1)?,
        })
    })?
    .collect()
}

pub(crate) fn phase_counts(db: &Connection) -> rusqlite::Result<Vec<(String, i64)>> {
    db.prepare("SELECT phase,count(*) FROM dispatch_attempts GROUP BY phase ORDER BY phase")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

#[derive(Debug, PartialEq)]
pub(crate) enum Admission {
    Created,
    Existing(String),
    Conflict,
}

/// Return the canonical key on replay, never a new authorization to send.
pub(crate) fn enqueue(
    tx: &mut Transaction<'_>,
    req: &Request<'_>,
    now: i64,
) -> rusqlite::Result<Admission> {
    let Some(lead) = req.sections.first() else {
        return Ok(Admission::Conflict);
    };
    let digest = Sha256::digest(req.payload);
    let id = tx
        .query_row(
            "SELECT logical_delivery FROM dispatch_attempts WHERE attempt=1 AND
        (logical_delivery=?1 OR client_request_id=?2)",
            params![req.logical, req.client_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    if let Some(id) = id {
        if id != req.logical {
            return Ok(Admission::Conflict);
        }
        let same: bool = tx.query_row(
            "SELECT payload_digest=?2 AND launch_key=?3 AND client_request_id IS ?4
            AND address=?5 AND created_ms=?6 AND backend=?7 AND provider_session=?8
            FROM dispatch_attempts WHERE logical_delivery=?1 AND attempt=1",
            params![
                id,
                &digest[..],
                req.launch,
                req.client_id,
                req.address,
                req.created_ms,
                req.backend,
                req.session
            ],
            |r| r.get(0),
        )?;
        return Ok(if same && sections(tx, &id)? == req.sections {
            Admission::Existing(id)
        } else {
            Admission::Conflict
        });
    }
    if now >= req.deadline_ms {
        return Ok(Admission::Conflict);
    }
    let sp = tx.savepoint()?;
    sp.execute("INSERT INTO dispatch_attempts(logical_delivery,attempt,task,outbox,client_request_id,
        launch_key,backend,address,created_ms,writer_epoch,payload_digest,provider_session,phase,queued_ms,updated_ms,deadline_ms)
        VALUES(?1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,'queued',?12,?12,?13)",
        params![req.logical,lead.task,lead.outbox,req.client_id,req.launch,req.backend,req.address,req.created_ms,
            req.epoch,&digest[..],req.session,now,req.deadline_ms])?;
    for (pos, s) in req.sections.iter().enumerate() {
        if sp.execute(
            "INSERT INTO dispatch_sections VALUES(?1,?2,?3,?4) ON CONFLICT DO NOTHING",
            params![req.logical, pos, s.task, s.outbox],
        )? == 0
        {
            return Ok(Admission::Conflict);
        }
    }
    sp.commit()?;
    Ok(Admission::Created)
}

#[derive(Clone, Copy)]
pub(crate) enum EvidenceKind {
    Acceptance,
    Consumed,
    TurnStarted,
    Reply(i64),
}
pub(crate) struct Evidence<'a> {
    pub logical: &'a str,
    pub launch: &'a str,
    pub session: &'a str,
    pub turn: &'a str,
    pub attempt: i64,
    pub epoch: i64,
    pub digest: &'a [u8],
    pub event: &'a str,
    /// Contiguous sequence within this attempt.
    pub cursor: i64,
    pub kind: EvidenceKind,
}

pub(crate) enum Change<'a> {
    Reserve,
    Release,
    Intent,
    ZeroWrite,
    Refused,
    Lost,
    Cutoff,
    Stop,
    Evidence(Evidence<'a>),
    Retry { epoch: i64 },
    Fence { epoch: i64 },
}

/// False means no change, including replay, stale snapshots and evidence gaps.
pub(crate) fn advance(
    tx: &mut Transaction<'_>,
    r: &Receipt,
    change: Change<'_>,
    now: i64,
) -> rusqlite::Result<bool> {
    use Change::*;
    let mut epoch = r.epoch;
    let mut updated = now;
    let mut evidence = None;
    let (phase, reason) = match (r.phase.as_str(), change) {
        ("queued", Reserve) if now < r.deadline => ("reserved", None),
        ("reserved", Release) => ("queued", Some("unissued")),
        ("reserved", Intent) if now < r.deadline => ("submitting", None),
        ("submitting" | "uncertain", ZeroWrite) if r.turn.is_none() => {
            ("not_sent", Some("zero_write"))
        }
        ("submitting" | "uncertain", Refused) if r.turn.is_none() => ("not_sent", Some("refused")),
        ("submitting" | "accepted", Lost) => ("uncertain", Some("lost")),
        ("queued" | "reserved" | "not_sent", Cutoff) if now >= r.deadline => {
            ("stopped", Some("expired"))
        }
        ("submitting" | "accepted" | "uncertain", Cutoff) if now >= r.deadline => {
            ("unconfirmed", Some("cutoff"))
        }
        ("queued" | "reserved" | "not_sent", Stop) => ("stopped", Some("stop")),
        ("submitting" | "accepted" | "uncertain", Stop) => ("unconfirmed", Some("stop")),
        (
            "queued" | "reserved" | "submitting" | "accepted" | "uncertain" | "unconfirmed"
            | "not_sent",
            Fence { epoch: new },
        ) if new > epoch => {
            epoch = new;
            // Retry backoff starts at refusal or zero write, even across takeover.
            if r.phase == "not_sent" {
                updated = r.updated;
            }
            (
                match r.phase.as_str() {
                    "reserved" => "queued",
                    "submitting" | "accepted" => "uncertain",
                    phase => phase,
                },
                Some("fenced"),
            )
        }
        ("not_sent", Retry { epoch: new })
            if new >= epoch && now < r.deadline && now >= r.updated.saturating_add(5000) =>
        {
            return Ok(tx.execute("INSERT INTO dispatch_attempts(logical_delivery,attempt,task,outbox,client_request_id,
                launch_key,backend,address,created_ms,writer_epoch,payload_digest,provider_session,phase,queued_ms,updated_ms,deadline_ms)
                SELECT logical_delivery,attempt+1,task,outbox,client_request_id,launch_key,backend,address,created_ms,
                    ?5,payload_digest,provider_session,'queued',?6,?6,deadline_ms FROM dispatch_attempts
                WHERE logical_delivery=?1 AND attempt=?2 AND writer_epoch=?3 AND revision=?4 AND phase='not_sent' AND payload_digest=?7
                AND NOT EXISTS(SELECT 1 FROM dispatch_attempts WHERE logical_delivery=?1 AND attempt>?2)",
                params![r.logical,r.attempt,r.epoch,r.revision,new,now,r.digest])?==1);
        }
        ("submitting" | "accepted" | "uncertain" | "unconfirmed", Evidence(e)) => {
            if e.logical != r.logical
                || e.launch != r.launch
                || e.session != r.session
                || e.attempt != r.attempt
                || e.epoch != r.epoch
                || e.digest != r.digest
                || e.turn.is_empty()
                || r.turn.as_deref().is_some_and(|t| t != e.turn)
                || e.cursor != r.cursor + 1
                || e.event.is_empty()
            {
                return Ok(false);
            }
            let (phase, kind) = match e.kind {
                // A late acceptance advances the cursor without reopening a
                // closed claim. Its following ACK must still be consumable.
                EvidenceKind::Acceptance
                    if r.turn.is_none() && (r.phase == "unconfirmed" || now >= r.deadline) =>
                {
                    ("unconfirmed", "acceptance")
                }
                EvidenceKind::Acceptance if r.turn.is_none() => ("accepted", "acceptance"),
                EvidenceKind::Acceptance => return Ok(false),
                EvidenceKind::Reply(task) => {
                    if !sections(tx, &r.logical)?.iter().any(|s| s.task == task) {
                        return Ok(false);
                    }
                    ("acknowledged", "reply")
                }
                EvidenceKind::Consumed => ("acknowledged", "consumed"),
                EvidenceKind::TurnStarted => ("acknowledged", "turn_started"),
            };
            evidence = Some((e, kind));
            (phase, None)
        }
        _ => return Ok(false),
    };
    let sp = tx.savepoint()?;
    let turn = evidence.as_ref().map(|(e, _)| e.turn);
    if sp.execute("UPDATE dispatch_attempts SET phase=?6,reason=?7,updated_ms=?8,revision=revision+1,
        writer_epoch=?9,provider_turn=COALESCE(?10,provider_turn),evidence_cursor=evidence_cursor+(?10 IS NOT NULL)
        WHERE logical_delivery=?1 AND attempt=?2 AND writer_epoch=?3 AND revision=?4 AND phase=?5
        AND launch_key=?11 AND provider_session=?12 AND provider_turn IS ?13 AND evidence_cursor=?14 AND payload_digest=?15
        AND (?10 IS NULL OR ?13 IS NOT NULL OR NOT EXISTS(
            SELECT 1 FROM dispatch_attempts WHERE launch_key=?11 AND provider_session=?12 AND provider_turn=?10
        ))
        AND NOT EXISTS(SELECT 1 FROM dispatch_attempts WHERE logical_delivery=?1 AND attempt>?2)",
        params![r.logical, r.attempt, r.epoch, r.revision, r.phase, phase, reason, updated, epoch,
            turn, r.launch, r.session, r.turn, r.cursor, r.digest],
    )? == 0 {
        return Ok(false);
    }
    if let Some((e, kind)) = evidence {
        if sp.execute("INSERT INTO dispatch_evidence VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT DO NOTHING",
            params![r.launch, r.session, e.turn, e.event, r.logical, r.attempt, e.cursor, kind, now],
        )? == 0 {
            return Ok(false);
        }
    }
    sp.commit()?;
    Ok(true)
}
