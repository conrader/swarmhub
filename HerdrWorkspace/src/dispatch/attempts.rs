//! Additive receipts. Callers own the turn lock and scheduling checks. Each
//! mutation belongs in the same short transaction as its future journal
//! projection. Only a committed, successful Intent CAS may authorize IO.
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Return the persisted writer epoch for this database (at least 1).
pub(crate) fn current_epoch(db: &Connection) -> rusqlite::Result<i64> {
    let meta_epoch: i64 = db
        .query_row(
            "SELECT writer_epoch FROM dispatch_meta WHERE id=1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let attempt_epoch: i64 = db.query_row(
        "SELECT COALESCE(MAX(writer_epoch), 0) FROM dispatch_attempts",
        [],
        |r| r.get(0),
    )?;
    Ok(meta_epoch.max(attempt_epoch).max(1))
}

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
    pub revision: i64,
    pub digest: Vec<u8>,
    pub deadline: i64,
    pub updated: i64,
    pub queued: i64,
}

pub(crate) fn latest(db: &Connection, logical: &str) -> rusqlite::Result<Option<Receipt>> {
    db.query_row(
        "SELECT attempt,writer_epoch,phase,launch_key,provider_session,provider_turn,
        evidence_cursor,revision,payload_digest,deadline_ms,updated_ms,queued_ms FROM dispatch_attempts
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
                queued: r.get(11)?,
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
        // A row whose last attempt was never sent (`not_sent` or zero-write `stopped`) can move
        // to a new task, for example in the session that replaced the old one. Any other attempt
        // keeps the row, so it is never sent twice.
        sp.execute(
            "DELETE FROM dispatch_sections AS d WHERE d.outbox=?1 AND d.logical_delivery<>?2
             AND (SELECT a.phase FROM dispatch_attempts a WHERE a.logical_delivery=d.logical_delivery
                  ORDER BY a.attempt DESC LIMIT 1) IN ('not_sent','stopped')",
            params![s.outbox, req.logical],
        )?;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Unresolved {
    pub logical_delivery: String,
    pub attempt: i64,
    pub task: i64,
    pub outbox: Option<i64>,
    pub launch_key: String,
    pub backend: String,
    pub writer_epoch: i64,
    pub provider_session: String,
    pub provider_turn: Option<String>,
    pub evidence_cursor: i64,
    pub phase: String,
    pub reason: Option<String>,
    pub queued_ms: i64,
    pub updated_ms: i64,
    pub deadline_ms: i64,
}

pub(crate) fn unresolved(db: &Connection, limit: usize) -> rusqlite::Result<Vec<Unresolved>> {
    let mut stmt = db.prepare(
        "SELECT a.logical_delivery,a.attempt,a.task,a.outbox,a.launch_key,a.backend,
                a.writer_epoch,a.provider_session,a.provider_turn,a.evidence_cursor,
                a.phase,a.reason,a.queued_ms,a.updated_ms,a.deadline_ms
         FROM dispatch_attempts a
         WHERE a.phase IN ('uncertain','unconfirmed')
           AND NOT EXISTS(
               SELECT 1 FROM dispatch_attempts b
               WHERE b.logical_delivery=a.logical_delivery AND b.attempt>a.attempt
           )
         ORDER BY a.updated_ms DESC, a.logical_delivery ASC
         LIMIT ?1",
    )?;
    stmt.query_map([limit as i64], |r| {
        Ok(Unresolved {
            logical_delivery: r.get(0)?,
            attempt: r.get(1)?,
            task: r.get(2)?,
            outbox: r.get(3)?,
            launch_key: r.get(4)?,
            backend: r.get(5)?,
            writer_epoch: r.get(6)?,
            provider_session: r.get(7)?,
            provider_turn: r.get(8)?,
            evidence_cursor: r.get(9)?,
            phase: r.get(10)?,
            reason: r.get(11)?,
            queued_ms: r.get(12)?,
            updated_ms: r.get(13)?,
            deadline_ms: r.get(14)?,
        })
    })?
    .collect()
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ReconcileReport {
    pub fenced: usize,
    pub cutoffs: usize,
    pub late_acks: usize,
    /// Messages whose journal row now says `sent`, because their attempt was acknowledged late.
    pub settled: usize,
}

/// Advance this database's writer epoch on startup and fence any prior-epoch
/// attempts atomically so a crashed writer cannot reuse stale reservations or intents.
pub(crate) fn init_epoch(db: &mut Connection, now: i64) -> rusqlite::Result<(i64, usize)> {
    let mut tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let meta_epoch: i64 = tx
        .query_row(
            "SELECT writer_epoch FROM dispatch_meta WHERE id=1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let max_attempt: i64 = tx.query_row(
        "SELECT COALESCE(MAX(writer_epoch), 0) FROM dispatch_attempts",
        [],
        |r| r.get(0),
    )?;
    let prev = meta_epoch.max(max_attempt);
    let next = if prev <= 0 {
        1
    } else {
        prev.saturating_add(1)
    };
    tx.execute(
        "INSERT INTO dispatch_meta(id, writer_epoch, updated_ms) VALUES(1, ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET writer_epoch=excluded.writer_epoch, updated_ms=excluded.updated_ms",
        params![next, now],
    )?;
    let fenced = if prev > 0 {
        fence_all_on(&mut tx, next, now)?
    } else {
        0
    };
    tx.commit()?;
    Ok((next, fenced))
}

fn fence_all_on(tx: &mut Transaction<'_>, new_epoch: i64, now: i64) -> rusqlite::Result<usize> {
    let targets: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT a.logical_delivery
             FROM dispatch_attempts a
             WHERE a.phase IN ('queued','reserved','submitting','accepted','uncertain','unconfirmed','not_sent')
               AND a.writer_epoch < ?1
               AND NOT EXISTS(
                   SELECT 1 FROM dispatch_attempts b
                   WHERE b.logical_delivery=a.logical_delivery AND b.attempt>a.attempt
               )",
        )?;
        let rows = stmt
            .query_map([new_epoch], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        rows
    };
    let mut fenced = 0;
    for logical in targets {
        if let Some(r) = latest(tx, &logical)?
            && advance(tx, &r, Change::Fence { epoch: new_epoch }, now)?
        {
            fenced += 1;
        }
    }
    Ok(fenced)
}

pub(crate) fn fence_all(db: &mut Connection, new_epoch: i64, now: i64) -> rusqlite::Result<usize> {
    let mut tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let fenced = fence_all_on(&mut tx, new_epoch, now)?;
    tx.commit()?;
    Ok(fenced)
}

/// Periodic reconciler: repairs late matching reply receipts on non-active
/// (`uncertain`/`unconfirmed`) attempts and closes expired attempts past deadline.
pub(crate) fn reconcile(db: &mut Connection, now: i64) -> rusqlite::Result<ReconcileReport> {
    let mut report = ReconcileReport::default();

    // 1. Late-ACK repair from matching `task_reply_receipts` rows.
    // Repairs `uncertain`/`unconfirmed` rows AND any orphaned `submitting`/`accepted` rows
    // that already have a published reply receipt and are no longer `active_logical` in
    // `structured_launches` (so periodic reconcile never races with an active `serve::run`).
    let has_receipts: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='task_reply_receipts')",
        [],
        |r| r.get(0),
    )?;
    let has_structured_launches: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='structured_launches')",
        [],
        |r| r.get(0),
    )?;
    if has_receipts {
        let query = if has_structured_launches {
            "SELECT a.logical_delivery, r.task, r.reply
             FROM dispatch_attempts a
             JOIN dispatch_sections s ON s.logical_delivery = a.logical_delivery
             JOIN task_reply_receipts r ON r.task = s.task
             WHERE (
                 a.phase IN ('uncertain','unconfirmed')
                 OR (
                     a.phase IN ('submitting','accepted')
                     AND EXISTS(
                         SELECT 1 FROM structured_launches sl
                         WHERE sl.launch_key = a.launch_key
                           AND (sl.active_logical IS NULL OR sl.active_logical != a.logical_delivery)
                     )
                 )
             )
               AND NOT EXISTS(
                   SELECT 1 FROM dispatch_attempts b
                   WHERE b.logical_delivery=a.logical_delivery AND b.attempt>a.attempt
               )
             ORDER BY a.logical_delivery ASC, r.reply ASC"
        } else {
            "SELECT a.logical_delivery, r.task, r.reply
             FROM dispatch_attempts a
             JOIN dispatch_sections s ON s.logical_delivery = a.logical_delivery
             JOIN task_reply_receipts r ON r.task = s.task
             WHERE a.phase IN ('uncertain','unconfirmed')
               AND NOT EXISTS(
                   SELECT 1 FROM dispatch_attempts b
                   WHERE b.logical_delivery=a.logical_delivery AND b.attempt>a.attempt
               )
             ORDER BY a.logical_delivery ASC, r.reply ASC"
        };
        let matches: Vec<(String, i64, i64)> = {
            let mut stmt = db.prepare(query)?;
            let mut seen = std::collections::HashSet::new();
            let mut rows = Vec::new();
            for row in stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })? {
                let item = row?;
                if seen.insert(item.0.clone()) {
                    rows.push(item);
                }
            }
            rows
        };
        for (logical, task, reply_id) in matches {
            let mut tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if let Some(r) = latest(&tx, &logical)? {
                let eligible = matches!(r.phase.as_str(), "uncertain" | "unconfirmed")
                    || (has_structured_launches
                        && matches!(r.phase.as_str(), "submitting" | "accepted")
                        && tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM structured_launches
                             WHERE launch_key=?1 AND (active_logical IS NULL OR active_logical != ?2))",
                            params![r.launch, r.logical],
                            |row| row.get::<_, bool>(0),
                        )?);
                if eligible {
                    let fallback_turn = format!("reply:{reply_id}");
                    let turn = r.turn.as_deref().unwrap_or(&fallback_turn);
                    let event = format!("reply:{reply_id}");
                    let ev = Evidence {
                        logical: &r.logical,
                        launch: &r.launch,
                        session: &r.session,
                        turn,
                        attempt: r.attempt,
                        epoch: r.epoch,
                        digest: &r.digest,
                        event: &event,
                        cursor: r.cursor + 1,
                        kind: EvidenceKind::Reply(task),
                    };
                    if advance(&mut tx, &r, Change::Evidence(ev), now)? {
                        tx.commit()?;
                        report.late_acks += 1;
                    }
                }
            }
        }
    }

    // 2. Cutoff closure for expired non-active or prior-epoch attempts.
    // Never mutate active current-epoch `submitting`/`accepted` rows out from under `serve::run`.
    let epoch = current_epoch(db)?;
    let expired: Vec<String> = {
        let mut stmt = db.prepare(
            "SELECT a.logical_delivery
             FROM dispatch_attempts a
             WHERE (
                 a.phase IN ('queued','reserved','not_sent','uncertain')
                 OR (a.phase IN ('submitting','accepted') AND a.writer_epoch < ?2)
             )
               AND a.deadline_ms <= ?1
               AND NOT EXISTS(
                   SELECT 1 FROM dispatch_attempts b
                   WHERE b.logical_delivery=a.logical_delivery AND b.attempt>a.attempt
               )",
        )?;
        let rows = stmt
            .query_map(params![now, epoch], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        rows
    };
    for logical in expired {
        let mut tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let cur_epoch = current_epoch(&tx)?;
        if let Some(r) = latest(&tx, &logical)?
            && (matches!(
                r.phase.as_str(),
                "queued" | "reserved" | "not_sent" | "uncertain"
            ) || (matches!(r.phase.as_str(), "submitting" | "accepted")
                && r.epoch < cur_epoch))
            && advance(&mut tx, &r, Change::Cutoff, now)?
        {
            tx.commit()?;
            report.cutoffs += 1;
        }
    }

    Ok(report)
}

pub(crate) fn record_telemetry(
    db: &Connection,
    logical: &str,
    attempt: i64,
    backend: &str,
    launch: &str,
    queue_delay_ms: Option<i64>,
    claim_to_accept_ms: Option<i64>,
    time_to_first_delta_ms: Option<i64>,
    now: i64,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO dispatch_telemetry(
            logical_delivery,attempt,backend,launch_key,
            queue_delay_ms,claim_to_accept_ms,time_to_first_delta_ms,recorded_ms
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(logical_delivery,attempt) DO UPDATE SET
            queue_delay_ms=COALESCE(dispatch_telemetry.queue_delay_ms, excluded.queue_delay_ms),
            claim_to_accept_ms=COALESCE(dispatch_telemetry.claim_to_accept_ms, excluded.claim_to_accept_ms),
            time_to_first_delta_ms=COALESCE(dispatch_telemetry.time_to_first_delta_ms, excluded.time_to_first_delta_ms),
            recorded_ms=excluded.recorded_ms",
        params![
            logical,
            attempt,
            backend,
            launch,
            queue_delay_ms,
            claim_to_accept_ms,
            time_to_first_delta_ms,
            now
        ],
    )?;
    Ok(())
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Percentiles {
    pub count: usize,
    pub p50: Option<i64>,
    pub p95: Option<i64>,
    pub p99: Option<i64>,
    pub max: Option<i64>,
}

impl Percentiles {
    fn from_samples(mut values: Vec<i64>) -> Self {
        if values.is_empty() {
            return Self::default();
        }
        values.sort_unstable();
        let n = values.len();
        let at = |num: usize, den: usize| -> i64 {
            let idx = (n.saturating_mul(num)).div_ceil(den).saturating_sub(1).min(n - 1);
            values[idx]
        };
        Self {
            count: n,
            p50: Some(at(50, 100)),
            p95: Some(at(95, 100)),
            p99: Some(at(99, 100)),
            max: values.last().copied(),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LatencySummary {
    pub samples: usize,
    pub queue_delay: Percentiles,
    pub claim_to_accept: Percentiles,
    pub time_to_first_delta: Percentiles,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct TelemetryReport {
    pub overall: LatencySummary,
    pub by_backend: BTreeMap<String, LatencySummary>,
}

pub(crate) fn telemetry_report(db: &Connection, limit: usize) -> rusqlite::Result<TelemetryReport> {
    let has_table: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='dispatch_telemetry')",
        [],
        |r| r.get(0),
    )?;
    if !has_table {
        return Ok(TelemetryReport::default());
    }
    let mut stmt = db.prepare(
        "SELECT backend,queue_delay_ms,claim_to_accept_ms,time_to_first_delta_ms
         FROM dispatch_telemetry
         ORDER BY recorded_ms DESC
         LIMIT ?1",
    )?;
    let rows = stmt
        .query_map([limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut all_q = Vec::new();
    let mut all_a = Vec::new();
    let mut all_d = Vec::new();
    let mut grouped: BTreeMap<String, (usize, Vec<i64>, Vec<i64>, Vec<i64>)> = BTreeMap::new();
    for (backend, q, a, d) in &rows {
        if let Some(v) = *q {
            all_q.push(v);
        }
        if let Some(v) = *a {
            all_a.push(v);
        }
        if let Some(v) = *d {
            all_d.push(v);
        }
        let entry = grouped.entry(backend.clone()).or_default();
        entry.0 += 1;
        if let Some(v) = *q {
            entry.1.push(v);
        }
        if let Some(v) = *a {
            entry.2.push(v);
        }
        if let Some(v) = *d {
            entry.3.push(v);
        }
    }
    let by_backend = grouped
        .into_iter()
        .map(|(backend, (samples, q, a, d))| {
            (
                backend,
                LatencySummary {
                    samples,
                    queue_delay: Percentiles::from_samples(q),
                    claim_to_accept: Percentiles::from_samples(a),
                    time_to_first_delta: Percentiles::from_samples(d),
                },
            )
        })
        .collect();
    Ok(TelemetryReport {
        overall: LatencySummary {
            samples: rows.len(),
            queue_delay: Percentiles::from_samples(all_q),
            claim_to_accept: Percentiles::from_samples(all_a),
            time_to_first_delta: Percentiles::from_samples(all_d),
        },
        by_backend,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../migrate-dispatch-attempts.sql"))
            .unwrap();
        db.execute_batch(include_str!("../migrate-dispatch-telemetry.sql"))
            .unwrap();
        db
    }

    fn req<'a>(logical: &'a str, sections: &'a [Section], epoch: i64, deadline_ms: i64) -> Request<'a> {
        Request {
            logical,
            client_id: None,
            launch: "launch-1",
            address: "t1",
            created_ms: 10,
            backend: "codex_rpc",
            epoch,
            session: "sess-1",
            payload: b"hello",
            sections,
            deadline_ms,
        }
    }

    #[test]
    fn reconciler_fences_closes_cutoffs_and_repairs_late_reply_receipts() {
        let mut db = test_db();
        db.execute_batch(
            "CREATE TABLE task_reply_receipts (task INTEGER NOT NULL, reply INTEGER NOT NULL, PRIMARY KEY(task, reply));",
        )
        .unwrap();

        // 1. In-flight submitting attempt that will be fenced on restart -> uncertain -> cutoff -> unconfirmed -> late-ACK -> acknowledged.
        {
            let mut tx = db.transaction().unwrap();
            let sections = [Section { task: 101, outbox: None }];
            let r = req("task:101", &sections, 1, 5000);
            assert_eq!(enqueue(&mut tx, &r, 100).unwrap(), Admission::Created);
            let cur = latest(&tx, "task:101").unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Reserve, 101).unwrap());
            let cur = latest(&tx, "task:101").unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Intent, 102).unwrap());
            tx.commit().unwrap();
        }
        // 2. Refused (not_sent) attempt past deadline -> cutoff -> stopped.
        {
            let mut tx = db.transaction().unwrap();
            let sections = [Section { task: 102, outbox: None }];
            let r = req("task:102", &sections, 1, 4000);
            assert_eq!(enqueue(&mut tx, &r, 100).unwrap(), Admission::Created);
            let cur = latest(&tx, "task:102").unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Reserve, 101).unwrap());
            let cur = latest(&tx, "task:102").unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Intent, 102).unwrap());
            let cur = latest(&tx, "task:102").unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Refused, 103).unwrap());
            tx.commit().unwrap();
        }

        // Restart fences all epoch 1 attempts to epoch 2.
        let (epoch, fenced) = init_epoch(&mut db, 1000).unwrap();
        assert_eq!(epoch, 2);
        assert_eq!(fenced, 2);
        assert_eq!(latest(&db, "task:101").unwrap().unwrap().phase, "uncertain");
        assert_eq!(latest(&db, "task:101").unwrap().unwrap().epoch, 2);
        assert_eq!(latest(&db, "task:102").unwrap().unwrap().phase, "not_sent");
        assert_eq!(latest(&db, "task:102").unwrap().unwrap().epoch, 2);
        assert_eq!(unresolved(&db, 10).unwrap().len(), 1);

        // Cutoff at 5000 closes task:101 -> unconfirmed and task:102 -> stopped.
        let rep = reconcile(&mut db, 5000).unwrap();
        assert_eq!(rep.cutoffs, 2);
        assert_eq!(rep.late_acks, 0);
        assert_eq!(latest(&db, "task:101").unwrap().unwrap().phase, "unconfirmed");
        assert_eq!(latest(&db, "task:102").unwrap().unwrap().phase, "stopped");
        assert_eq!(unresolved(&db, 10).unwrap().len(), 1);
        assert_eq!(unresolved(&db, 10).unwrap()[0].phase, "unconfirmed");

        // Late matching reply receipt arrives after cutoff -> repaired once to acknowledged.
        db.execute("INSERT INTO task_reply_receipts(task, reply) VALUES(101, 9001)", [])
            .unwrap();
        let rep = reconcile(&mut db, 6000).unwrap();
        assert_eq!(rep.late_acks, 1);
        assert_eq!(rep.cutoffs, 0);
        assert_eq!(latest(&db, "task:101").unwrap().unwrap().phase, "acknowledged");
        assert!(unresolved(&db, 10).unwrap().is_empty());

        // Re-running reconcile is idempotent.
        let rep2 = reconcile(&mut db, 7000).unwrap();
        assert_eq!(rep2, ReconcileReport::default());
    }

    #[test]
    fn telemetry_percentiles_group_by_backend_and_overall() {
        let db = test_db();
        for i in 1..=100_i64 {
            let backend = if i <= 50 { "codex_rpc" } else { "agy_acp" };
            record_telemetry(
                &db,
                &format!("task:{i}"),
                1,
                backend,
                "launch-1",
                Some(i * 2),
                Some(i * 10),
                Some(i * 20),
                1000 + i,
            )
            .unwrap();
        }
        let report = telemetry_report(&db, 500).unwrap();
        assert_eq!(report.overall.samples, 100);
        assert_eq!(report.overall.claim_to_accept.p50, Some(500));
        assert_eq!(report.overall.claim_to_accept.p95, Some(950));
        assert_eq!(report.overall.claim_to_accept.p99, Some(990));
        assert_eq!(report.overall.claim_to_accept.max, Some(1000));
        assert_eq!(report.by_backend["codex_rpc"].samples, 50);
        assert_eq!(report.by_backend["agy_acp"].samples, 50);
        assert_eq!(report.by_backend["codex_rpc"].claim_to_accept.max, Some(500));
        assert_eq!(report.by_backend["agy_acp"].claim_to_accept.max, Some(1000));
    }

    #[test]
    fn writer_epoch_is_persisted_per_database_without_cross_db_interference() {
        let mut db_a = test_db();
        let mut db_b = test_db();

        assert_eq!(current_epoch(&db_a).unwrap(), 1);
        assert_eq!(current_epoch(&db_b).unwrap(), 1);

        // Advance db_a across multiple restarts.
        assert_eq!(init_epoch(&mut db_a, 100).unwrap(), (1, 0));
        assert_eq!(init_epoch(&mut db_a, 200).unwrap(), (2, 0));
        assert_eq!(init_epoch(&mut db_a, 300).unwrap(), (3, 0));
        assert_eq!(current_epoch(&db_a).unwrap(), 3);

        // db_b remains completely independent at epoch 1.
        assert_eq!(current_epoch(&db_b).unwrap(), 1);
        assert_eq!(init_epoch(&mut db_b, 400).unwrap(), (1, 0));
        assert_eq!(current_epoch(&db_b).unwrap(), 1);
        assert_eq!(current_epoch(&db_a).unwrap(), 3);
    }

    #[test]
    fn reconcile_leaves_active_submitting_and_accepted_attempts_untouched() {
        let mut db = test_db();
        db.execute_batch(
            "CREATE TABLE task_reply_receipts (task INTEGER NOT NULL, reply INTEGER NOT NULL, PRIMARY KEY(task, reply));",
        )
        .unwrap();

        // Active submitting (task 201), active accepted (task 202), and non-active uncertain (task 203).
        {
            let mut tx = db.transaction().unwrap();
            for (task, logical) in [(201, "task:201"), (202, "task:202"), (203, "task:203")] {
                let sections = [Section { task, outbox: None }];
                let r = req(logical, &sections, 1, 9000);
                assert_eq!(enqueue(&mut tx, &r, 100).unwrap(), Admission::Created);
                let cur = latest(&tx, logical).unwrap().unwrap();
                assert!(advance(&mut tx, &cur, Change::Reserve, 101).unwrap());
                let cur = latest(&tx, logical).unwrap().unwrap();
                assert!(advance(&mut tx, &cur, Change::Intent, 102).unwrap());
            }
            let cur202 = latest(&tx, "task:202").unwrap().unwrap();
            let ev202 = Evidence {
                logical: &cur202.logical,
                launch: &cur202.launch,
                session: &cur202.session,
                turn: "turn-202",
                attempt: cur202.attempt,
                epoch: cur202.epoch,
                digest: &cur202.digest,
                event: "accepted",
                cursor: 1,
                kind: EvidenceKind::Acceptance,
            };
            assert!(advance(&mut tx, &cur202, Change::Evidence(ev202), 103).unwrap());
            let cur203 = latest(&tx, "task:203").unwrap().unwrap();
            assert!(advance(&mut tx, &cur203, Change::Lost, 104).unwrap());
            tx.commit().unwrap();
        }

        // Insert matching reply receipts for all three tasks while 201/202 are still active.
        db.execute_batch(
            "INSERT INTO task_reply_receipts(task, reply) VALUES(201, 501), (202, 502), (203, 503);",
        )
        .unwrap();

        let snap201 = latest(&db, "task:201").unwrap().unwrap();
        let snap202 = latest(&db, "task:202").unwrap().unwrap();

        let rep = reconcile(&mut db, 500).unwrap();
        // Only uncertain task:203 is repaired; active 201/202 must not have revision/phase mutated.
        assert_eq!(rep.late_acks, 1);
        assert_eq!(rep.cutoffs, 0);

        let after201 = latest(&db, "task:201").unwrap().unwrap();
        let after202 = latest(&db, "task:202").unwrap().unwrap();
        let after203 = latest(&db, "task:203").unwrap().unwrap();
        assert_eq!(after201.phase, "submitting");
        assert_eq!(after201.revision, snap201.revision);
        assert_eq!(after202.phase, "accepted");
        assert_eq!(after202.revision, snap202.revision);
        assert_eq!(after203.phase, "acknowledged");

        // Even past deadline, periodic reconcile must leave active current-epoch
        // submitting/accepted attempts untouched so single-writer CAS never breaks.
        let rep_past_deadline = reconcile(&mut db, 10_000).unwrap();
        assert_eq!(rep_past_deadline, ReconcileReport::default());
        assert_eq!(latest(&db, "task:201").unwrap().unwrap().revision, snap201.revision);
        assert_eq!(latest(&db, "task:202").unwrap().unwrap().revision, snap202.revision);

        // Single-writer CAS using original pre-reconcile snapshots still succeeds cleanly.
        let mut tx = db.transaction().unwrap();
        let ack202 = Evidence {
            logical: &snap202.logical,
            launch: &snap202.launch,
            session: &snap202.session,
            turn: "turn-202",
            attempt: snap202.attempt,
            epoch: snap202.epoch,
            digest: &snap202.digest,
            event: "started",
            cursor: snap202.cursor + 1,
            kind: EvidenceKind::TurnStarted,
        };
        assert!(advance(&mut tx, &snap202, Change::Evidence(ack202), 505).unwrap());
        tx.commit().unwrap();

        // A prior-epoch expired submitting attempt (epoch < current_epoch) IS closed on cutoff.
        db.execute(
            "INSERT INTO dispatch_meta(id, writer_epoch, updated_ms) VALUES(1, 2, 10000)
             ON CONFLICT(id) DO UPDATE SET writer_epoch=excluded.writer_epoch, updated_ms=excluded.updated_ms",
            [],
        )
        .unwrap();
        let rep_prior = reconcile(&mut db, 10_001).unwrap();
        assert_eq!(rep_prior.cutoffs, 1);
        assert_eq!(latest(&db, "task:201").unwrap().unwrap().phase, "unconfirmed");
    }

    #[test]
    fn reconcile_repairs_orphaned_accepted_attempt_while_leaving_active_logical_alone() {
        let mut db = test_db();
        db.execute_batch(
            "CREATE TABLE task_reply_receipts(task INTEGER PRIMARY KEY, reply INTEGER NOT NULL);",
        )
        .unwrap();

        for (task, logical, turn) in [
            (301_i64, "task:301", "t-active"),
            (302_i64, "task:302", "t-orphan"),
        ] {
            let mut tx = db.transaction().unwrap();
            let sections = [Section { task, outbox: None }];
            let r = req(logical, &sections, 1, 5_000);
            assert_eq!(enqueue(&mut tx, &r, 100).unwrap(), Admission::Created);
            let cur = latest(&tx, logical).unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Reserve, 101).unwrap());
            let cur = latest(&tx, logical).unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Intent, 102).unwrap());
            let cur = latest(&tx, logical).unwrap().unwrap();
            let acc = Evidence {
                logical: &cur.logical,
                launch: &cur.launch,
                session: &cur.session,
                turn,
                attempt: cur.attempt,
                epoch: cur.epoch,
                digest: &cur.digest,
                event: "accepted",
                cursor: cur.cursor + 1,
                kind: EvidenceKind::Acceptance,
            };
            assert!(advance(&mut tx, &cur, Change::Evidence(acc), 103).unwrap());
            tx.commit().unwrap();
        }

        // task:301 is still active on launch `l`; give task:302 a distinct orphaned launch.
        db.execute(
            "UPDATE dispatch_attempts SET launch_key='l-orphan' WHERE logical_delivery='task:302'",
            [],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO structured_launches(launch_key, turn_transport, endpoint, provider_session, active_logical)
             VALUES ('l', 'codex_rpc', '/tmp/a.sock', 's', 'task:301'),
                    ('l-orphan', 'codex_rpc', '/tmp/o.sock', 's', NULL);
             INSERT INTO task_reply_receipts(task, reply) VALUES (301, 601), (302, 602);",
        )
        .unwrap();

        let rep = reconcile(&mut db, 500).unwrap();
        assert_eq!(rep.late_acks, 1);
        assert_eq!(latest(&db, "task:301").unwrap().unwrap().phase, "accepted");
        assert_eq!(latest(&db, "task:302").unwrap().unwrap().phase, "acknowledged");
    }

    #[test]
    fn stopped_zero_write_delivery_releases_outbox_for_readmission_while_acknowledged_conflicts() {
        let mut db = test_db();

        // 1. Enqueue task:401 with outbox 701, fail with ZeroWrite, then expire past deadline -> `stopped`.
        {
            let mut tx = db.transaction().unwrap();
            let secs = [Section { task: 401, outbox: Some(701) }];
            let r = req("task:401", &secs, 1, 5_000);
            assert_eq!(enqueue(&mut tx, &r, 100).unwrap(), Admission::Created);
            let cur = latest(&tx, "task:401").unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Reserve, 101).unwrap());
            let cur = latest(&tx, "task:401").unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Intent, 102).unwrap());
            let cur = latest(&tx, "task:401").unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::ZeroWrite, 103).unwrap());
            tx.commit().unwrap();
        }
        let rep = reconcile(&mut db, 5_000).unwrap();
        assert_eq!(rep.cutoffs, 1);
        assert_eq!(latest(&db, "task:401").unwrap().unwrap().phase, "stopped");

        // 2. Re-admitting the same outbox under a new logical delivery succeeds cleanly.
        {
            let mut tx = db.transaction().unwrap();
            let secs = [Section { task: 402, outbox: Some(701) }];
            let r = req("task:402", &secs, 1, 10_000);
            assert_eq!(enqueue(&mut tx, &r, 5_100).unwrap(), Admission::Created);
            assert_eq!(sections(&tx, "task:402").unwrap(), secs);
            assert!(sections(&tx, "task:401").unwrap().is_empty());

            // Advance task:402 to `acknowledged`.
            let cur = latest(&tx, "task:402").unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Reserve, 5_101).unwrap());
            let cur = latest(&tx, "task:402").unwrap().unwrap();
            assert!(advance(&mut tx, &cur, Change::Intent, 5_102).unwrap());
            let cur = latest(&tx, "task:402").unwrap().unwrap();
            let ack = Evidence {
                logical: &cur.logical,
                launch: &cur.launch,
                session: &cur.session,
                turn: "turn-402",
                attempt: cur.attempt,
                epoch: cur.epoch,
                digest: &cur.digest,
                event: "consumed-402",
                cursor: cur.cursor + 1,
                kind: EvidenceKind::Consumed,
            };
            assert!(advance(&mut tx, &cur, Change::Evidence(ack), 5_103).unwrap());
            tx.commit().unwrap();
        }
        assert_eq!(latest(&db, "task:402").unwrap().unwrap().phase, "acknowledged");

        // 3. An acknowledged delivery still retains its outbox section and blocks re-admission.
        {
            let mut tx = db.transaction().unwrap();
            let secs = [Section { task: 403, outbox: Some(701) }];
            let r = req("task:403", &secs, 1, 15_000);
            assert_eq!(enqueue(&mut tx, &r, 5_200).unwrap(), Admission::Conflict);
            assert!(latest(&tx, "task:403").unwrap().is_none());
            assert_eq!(
                sections(&tx, "task:402").unwrap(),
                vec![Section { task: 402, outbox: Some(701) }]
            );
        }
    }
}
