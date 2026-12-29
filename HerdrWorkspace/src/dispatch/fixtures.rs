//! Test-only providers. No process, filesystem, network or live workspace.
use super::*;
use crate::{
    core::{FileLines, LaunchEnv, LaunchSource, Output, Program, Ran, StagedFile, Written},
    history,
    machines::transport::ProjectTransport,
    sessions::{Launch, SessionBackend},
};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::BTreeMap};

#[derive(Default)]
struct Fake {
    terminals: RefCell<BTreeMap<String, Value>>,
    inputs: RefCell<Vec<(String, String)>>,
    staged: RefCell<BTreeMap<(String, String), Vec<u8>>>,
}

impl Fake {
    async fn live(&self, agent: &Terminal) -> Result<Terminal, Failure> {
        let current = self.reconcile(agent).await?;
        current.require_live()?;
        Ok(current)
    }
    async fn launch(&self, provider: &str) -> Terminal {
        self.launch_session(
            "test".into(),
            LaunchSource::Warm(provider.into()),
            LaunchEnv {
                auto_mode: false,
                review_every_tool: false,
                key: provider,
                journal: "",
                approval_socket: "",
                vault_session: None,
                model: None,
                effort: None,
                results: None,
                opencode_first_task: None,
                helper: None,
                workspace: None,
            },
        )
        .await
        .unwrap()
    }
}

impl SessionBackend for Fake {
    type Attachment = (String, u16, u16, bool);
    async fn list(&self) -> Result<Vec<Terminal>, Failure> {
        Ok(self
            .terminals
            .borrow()
            .values()
            .map(|v| serde_json::from_value(v.clone()).unwrap())
            .collect())
    }
    async fn get(&self, id: &str, created: u64) -> Result<Terminal, Failure> {
        self.list()
            .await?
            .into_iter()
            .find(|t| t.address == id && t.created_ms == created)
            .ok_or(Failure::Missing)
    }
    async fn launch_session(
        &self,
        name: String,
        source: LaunchSource,
        env: LaunchEnv<'_>,
    ) -> Result<Terminal, Failure> {
        let LaunchSource::Warm(template) = source else {
            return Err(Failure::Input("Warm fixture only"));
        };
        let n = self.terminals.borrow().len() as u64 + 1;
        let id = format!("fake-{n}");
        self.terminals.borrow_mut().insert(
            id.clone(),
            json!({"address":id,"created_ms":n,"state":"live","name":name,
            "template":template,"labels":{"swarmhub.launch":env.key},"status":{"state":"idle"}}),
        );
        self.get(&id, n).await
    }
    async fn attach(
        &self,
        id: &str,
        created: u64,
        cols: u16,
        rows: u16,
        observe: bool,
    ) -> std::io::Result<Self::Attachment> {
        self.get(id, created)
            .await
            .and_then(|t| t.require_live())
            .map_err(|_| std::io::Error::other("stale"))?;
        Ok((id.into(), cols, rows, observe))
    }
    async fn stage(&self, t: &Terminal, name: &str, bytes: &[u8]) -> Result<StagedFile, Failure> {
        self.live(t).await?;
        self.staged
            .borrow_mut()
            .insert((t.address.clone(), name.into()), bytes.to_vec());
        Ok(StagedFile {
            path: format!("{}/{name}", t.address),
            bytes: bytes.len(),
        })
    }
    async fn observe(&self, t: &Terminal) -> Result<Output, Failure> {
        self.reconcile(t).await?;
        let text = self
            .inputs
            .borrow()
            .iter()
            .filter(|(id, _)| id == &t.address)
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        Ok(serde_json::from_value(json!({"text":text})).unwrap())
    }
    async fn end_session(&self, t: &Terminal) -> Result<Terminal, Failure> {
        self.live(t).await?;
        self.terminals.borrow_mut().get_mut(&t.address).unwrap()["state"] = json!("ended");
        self.reconcile(t).await
    }
}

impl TurnTransport for Fake {
    async fn submit(
        &self,
        t: &Terminal,
        text: &str,
        guard: Option<&str>,
    ) -> Result<TerminalSend, Failure> {
        let current = self.live(t).await?;
        if guard.is_some_and(|s| current.status.unwrap().state != s) {
            return Err(Failure::Rejected("status_mismatch".into(), String::new()));
        }
        self.inputs
            .borrow_mut()
            .push((t.address.clone(), text.into()));
        self.terminals.borrow_mut().get_mut(&t.address).unwrap()["status"]["state"] =
            json!("working");
        Ok(serde_json::from_value(json!({"started":true})).unwrap())
    }
    async fn steer(&self, t: &Terminal, text: &str) -> Result<TerminalSend, Failure> {
        self.submit(t, text, Some("working")).await
    }
    async fn interrupt_turn(&self, t: &Terminal) -> Result<String, Failure> {
        self.live(t).await?;
        self.terminals.borrow_mut().get_mut(&t.address).unwrap()["status"]["state"] = json!("idle");
        Ok("stopped".into())
    }
    async fn reconcile(&self, t: &Terminal) -> Result<Terminal, Failure> {
        let current = self.get(&t.address, t.created_ms).await?;
        if current.launch_key() != t.launch_key() {
            return Err(Failure::Missing);
        }
        Ok(current)
    }
}

#[derive(Default)]
struct Projects(RefCell<BTreeMap<(Option<String>, String, String), String>>);

impl ProjectTransport for Projects {
    async fn project_run(
        &self,
        _on: Option<&str>,
        _cwd: &str,
        program: Program<'_>,
        seconds: u64,
    ) -> Result<Ran, Failure> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let command = match program {
            Program::Line(s) => s.to_owned(),
            Program::Argv(args) => args.join(" "),
        };
        Ok(Ran {
            code: Some(0),
            signal: None,
            stdout: STANDARD.encode(command),
            stderr: String::new(),
            ms: 0,
            truncated: false,
            timed_out: seconds == 0,
        })
    }
    async fn project_read(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<FileLines, Failure> {
        let files = self.0.borrow();
        let data = files
            .get(&(on.map(String::from), cwd.into(), path.into()))
            .ok_or(Failure::Missing)?;
        let first = offset.unwrap_or(1).max(1);
        let text: String = data
            .split_inclusive('\n')
            .skip(first - 1)
            .take(limit.unwrap_or(usize::MAX))
            .collect();
        Ok(FileLines {
            first,
            last: first - 1 + text.lines().count(),
            lines: data.lines().count(),
            text,
        })
    }
    async fn project_write(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        text: &str,
    ) -> Result<Written, Failure> {
        self.0
            .borrow_mut()
            .insert((on.map(String::from), cwd.into(), path.into()), text.into());
        Ok(Written {
            path: path.into(),
            bytes: text.len(),
        })
    }
    async fn project_edit(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        edits: &[(String, String)],
    ) -> Result<Written, Failure> {
        let mut data = self.project_read(on, cwd, path, None, None).await?.text;
        for (old, new) in edits {
            if old.is_empty() || data.matches(old).count() != 1 {
                return Err(Failure::Input("Expected a unique match"));
            }
            data = data.replacen(old, new, 1);
        }
        self.project_write(on, cwd, path, &data).await
    }
}

#[tokio::test]
async fn session_and_turn_contract() {
    let fake = Fake::default();
    let t = fake.launch("codex").await;
    assert_eq!(fake.list().await.unwrap().len(), 1);
    assert!(fake.attach(&t.address, 2, 80, 24, true).await.is_err());
    assert!(fake.attach(&t.address, 1, 80, 24, true).await.unwrap().3);
    assert_eq!(fake.stage(&t, "x", b"123").await.unwrap().bytes, 3);
    assert!(fake.steer(&t, "early").await.is_err());
    fake.submit(&t, "one", Some("idle")).await.unwrap();
    fake.steer(&t, "two").await.unwrap();
    assert_eq!(fake.observe(&t).await.unwrap().text, "one\ntwo");
    fake.interrupt_turn(&t).await.unwrap();
    assert_eq!(
        fake.reconcile(&t).await.unwrap().status.unwrap().state,
        "idle"
    );
    fake.end_session(&t).await.unwrap();
    assert!(fake.submit(&t, "late", None).await.is_err());
    assert_eq!(fake.inputs.borrow().len(), 2);
}

#[tokio::test]
async fn project_contract() {
    let p = Projects::default();
    p.project_write(None, "/", "a", "one\ntwo\n").await.unwrap();
    assert!(
        p.project_read(Some("remote"), "/", "a", None, None)
            .await
            .is_err()
    );
    let edit = ("two".into(), "three".into());
    assert!(
        p.project_edit(None, "/", "a", &[edit.clone(), edit.clone()])
            .await
            .is_err()
    );
    assert_eq!(
        p.project_read(None, "/", "a", Some(2), Some(1))
            .await
            .unwrap()
            .text,
        "two\n"
    );
    assert_eq!(
        p.project_edit(None, "/", "a", &[edit]).await.unwrap().bytes,
        10
    );
    assert_eq!(
        p.project_run(None, "/", Program::Line("echo"), 1)
            .await
            .unwrap()
            .stdout,
        "ZWNobw=="
    );
}

use attempts::{
    Admission, Change, Evidence, EvidenceKind, Receipt, Request, Section, advance, enqueue, latest,
    sections,
};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

fn database() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("../migrate-dispatch-attempts.sql"))
        .unwrap();
    db
}

fn request() -> Request<'static> {
    Request {
        logical: "first",
        client_id: Some("client"),
        launch: "launch",
        address: "t1",
        created_ms: 5,
        backend: "core",
        epoch: 2,
        session: "session",
        payload: b"test",
        deadline_ms: 10000,
        sections: &[
            Section {
                task: 1,
                outbox: Some(10),
            },
            Section {
                task: 1,
                outbox: Some(11),
            },
        ],
    }
}

fn queued() -> Connection {
    let mut db = database();
    let mut tx = db.transaction().unwrap();
    assert_eq!(enqueue(&mut tx, &request(), 0).unwrap(), Admission::Created);
    tx.commit().unwrap();
    db
}

fn read(db: &Connection) -> Receipt {
    latest(db, "first").unwrap().unwrap()
}

fn apply(db: &mut Connection, r: &Receipt, c: Change<'_>, now: i64) -> bool {
    let mut tx = db.transaction().unwrap();
    let won = advance(&mut tx, r, c, now).unwrap();
    tx.commit().unwrap();
    won
}

fn step(db: &mut Connection, c: Change<'_>, now: i64) -> Receipt {
    let r = read(db);
    assert!(apply(db, &r, c, now));
    read(db)
}

fn event<'a>(digest: &'a [u8], kind: EvidenceKind) -> Evidence<'a> {
    Evidence {
        logical: "first",
        launch: "launch",
        session: "session",
        turn: "turn",
        attempt: 1,
        epoch: 2,
        digest,
        event: "e1",
        cursor: 1,
        kind,
    }
}

#[test]
fn client_replay_conflict_and_atomic_rider_membership() {
    let mut db = queued();
    db.execute_batch(include_str!("../migrate-dispatch-attempts.sql"))
        .unwrap();
    let mut tx = db.transaction().unwrap();
    let mut req = request();
    assert_eq!(
        enqueue(&mut tx, &req, 1).unwrap(),
        Admission::Existing("first".into())
    );
    req.payload = b"different";
    assert_eq!(enqueue(&mut tx, &req, 1).unwrap(), Admission::Conflict);
    req.payload = request().payload;
    req.client_id = None;
    assert_eq!(enqueue(&mut tx, &req, 1).unwrap(), Admission::Conflict);
    req.logical = "second";
    req.client_id = Some("client");
    assert_eq!(enqueue(&mut tx, &req, 1).unwrap(), Admission::Conflict);
    req.client_id = None;
    req.sections = &[
        Section {
            task: 2,
            outbox: Some(20),
        },
        Section {
            task: 2,
            outbox: Some(11),
        },
    ];
    assert_eq!(enqueue(&mut tx, &req, 1).unwrap(), Admission::Conflict);
    assert!(latest(&tx, "second").unwrap().is_none());
    assert!(sections(&tx, "second").unwrap().is_empty());
    assert_eq!(sections(&tx, "first").unwrap(), request().sections);
}

#[test]
fn crossed_identifiers_cannot_replay_or_reassign_a_request() {
    let mut db = queued();
    let mut tx = db.transaction().unwrap();
    let mut second = Request {
        logical: "second",
        client_id: Some("other"),
        sections: &[Section {
            task: 3,
            outbox: None,
        }],
        ..request()
    };
    assert_eq!(enqueue(&mut tx, &second, 0).unwrap(), Admission::Created);
    second.client_id = Some("client");
    assert_eq!(enqueue(&mut tx, &second, 1).unwrap(), Admission::Conflict);
    second.logical = "third";
    second.launch = "other-launch";
    second.payload = b"changed";
    assert_eq!(enqueue(&mut tx, &second, 1).unwrap(), Admission::Conflict);
    assert!(latest(&tx, "third").unwrap().is_none());
}

#[test]
fn active_and_closed_claims_block_fallback_even_at_the_schema_boundary() {
    let mut db = queued();
    let fallback = |db: &Connection| {
        let err = db
            .execute(
                "INSERT INTO dispatch_attempts(logical_delivery,attempt,task,outbox,launch_key,
                backend,address,created_ms,writer_epoch,payload_digest,provider_session,
                phase,queued_ms,updated_ms,deadline_ms)
             SELECT logical_delivery,2,task,outbox,launch_key,'fallback',address,created_ms,
                writer_epoch,payload_digest,provider_session,'queued',0,0,deadline_ms
             FROM dispatch_attempts WHERE attempt=1",
                [],
            )
            .unwrap_err();
        assert_eq!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        );
    };
    fallback(&db);
    step(&mut db, Change::Reserve, 1);
    step(&mut db, Change::Intent, 2);
    step(&mut db, Change::Lost, 3);
    fallback(&db);
    step(&mut db, Change::Cutoff, 10000);
    fallback(&db);
}

#[test]
fn reservation_release_fencing_and_stop() {
    let mut db = queued();
    let first = step(&mut db, Change::Reserve, 1);
    step(&mut db, Change::Release, 2);
    let stale = step(&mut db, Change::Reserve, 3);
    assert!(!apply(&mut db, &first, Change::Intent, 4));
    let fenced = step(&mut db, Change::Fence { epoch: 3 }, 5);
    assert_eq!(fenced.phase, "queued");
    assert!(!apply(&mut db, &stale, Change::Intent, 6));
    let stopped = step(&mut db, Change::Stop, 7);
    assert!(!apply(&mut db, &stopped, Change::Reserve, 8));
}

#[test]
fn refusal_delay_and_original_deadline() {
    let mut db = queued();
    step(&mut db, Change::Reserve, 1);
    step(&mut db, Change::Intent, 2);
    let refused = step(&mut db, Change::Refused, 3);
    assert!(!apply(&mut db, &refused, Change::Retry { epoch: 3 }, 5002));
    assert!(!apply(&mut db, &refused, Change::Retry { epoch: 1 }, 5003));
    let next = step(&mut db, Change::Retry { epoch: 3 }, 5003);
    assert_eq!((next.attempt, next.epoch), (2, 3));
    assert!(!apply(&mut db, &refused, Change::Retry { epoch: 3 }, 5004));
    step(&mut db, Change::Reserve, 5004);
    step(&mut db, Change::Intent, 5005);
    let refused = step(&mut db, Change::ZeroWrite, 5006);
    assert!(!apply(&mut db, &refused, Change::Retry { epoch: 3 }, 10006));
    assert_eq!(step(&mut db, Change::Cutoff, 10006).phase, "stopped");
}

#[test]
fn writer_takeover_during_backoff_invalidates_stale_retry() {
    let mut db = queued();
    step(&mut db, Change::Reserve, 1);
    step(&mut db, Change::Intent, 2);
    let stale = step(&mut db, Change::ZeroWrite, 3);
    let fenced = step(&mut db, Change::Fence { epoch: 3 }, 4000);
    assert_eq!(fenced.phase, "not_sent");
    assert!(!apply(&mut db, &fenced, Change::Retry { epoch: 3 }, 5002));
    assert!(!apply(&mut db, &stale, Change::Retry { epoch: 2 }, 5003));
    assert!(!apply(&mut db, &fenced, Change::Retry { epoch: 2 }, 5003));
    let next = step(&mut db, Change::Retry { epoch: 3 }, 5003);
    assert_eq!((next.attempt, next.epoch), (2, 3));
}

#[test]
fn cutoff_closes_submitting_and_accepted_but_allows_late_ack() {
    let digest = Sha256::digest(request().payload);
    for accepted in [false, true] {
        let mut db = queued();
        step(&mut db, Change::Reserve, 1);
        step(&mut db, Change::Intent, 2);
        let acceptance = || Change::Evidence(event(&digest, EvidenceKind::Acceptance));
        if accepted {
            step(&mut db, acceptance(), 3);
        }
        let pending = read(&db);
        assert!(!apply(&mut db, &pending, Change::Cutoff, 9999));
        assert_eq!(step(&mut db, Change::Cutoff, 10000).phase, "unconfirmed");
        if !accepted {
            assert_eq!(step(&mut db, acceptance(), 10001).phase, "unconfirmed");
        }
        let ack = Evidence {
            cursor: 2,
            event: "e2",
            ..event(&digest, EvidenceKind::Consumed)
        };
        assert_eq!(
            step(&mut db, Change::Evidence(ack), 10002).phase,
            "acknowledged"
        );
    }
}

#[test]
fn acceptance_after_deadline_before_cutoff_cannot_reopen_uncertain() {
    let mut db = queued();
    step(&mut db, Change::Reserve, 1);
    step(&mut db, Change::Intent, 2);
    step(&mut db, Change::Lost, 3);
    let digest = Sha256::digest(request().payload);
    let acceptance = event(&digest, EvidenceKind::Acceptance);
    let closed = step(&mut db, Change::Evidence(acceptance), 10000);
    assert_eq!(closed.phase, "unconfirmed");
    assert_eq!(closed.cursor, 1);
    let ack = Evidence {
        cursor: 2,
        event: "e2",
        ..event(&digest, EvidenceKind::TurnStarted)
    };
    assert_eq!(
        step(&mut db, Change::Evidence(ack), 10001).phase,
        "acknowledged"
    );
}

#[test]
fn first_evidence_distinguishes_identical_payload_deliveries() {
    let mut db = queued();
    let second = Request {
        logical: "second",
        client_id: None,
        sections: &[Section {
            task: 2,
            outbox: None,
        }],
        ..request()
    };
    let mut tx = db.transaction().unwrap();
    assert_eq!(enqueue(&mut tx, &second, 0).unwrap(), Admission::Created);
    tx.commit().unwrap();
    for logical in ["first", "second"] {
        let queued = latest(&db, logical).unwrap().unwrap();
        assert!(apply(&mut db, &queued, Change::Reserve, 1));
        let reserved = latest(&db, logical).unwrap().unwrap();
        assert!(apply(&mut db, &reserved, Change::Intent, 2));
    }
    let first = read(&db);
    let second = latest(&db, "second").unwrap().unwrap();
    let digest = Sha256::digest(request().payload);
    let consumed = || Change::Evidence(event(&digest, EvidenceKind::Consumed));
    let started = || {
        Change::Evidence(Evidence {
            logical: "second",
            turn: "other",
            ..event(&digest, EvidenceKind::TurnStarted)
        })
    };
    assert!(!apply(&mut db, &second, consumed(), 3));
    assert!(!apply(&mut db, &first, started(), 3));
    assert!(apply(&mut db, &first, consumed(), 4));
    assert!(apply(&mut db, &second, started(), 4));
}

#[test]
fn lost_response_late_ack_repairs_once() {
    let mut db = queued();
    step(&mut db, Change::Reserve, 1);
    let intent = step(&mut db, Change::Intent, 2);
    assert!(!apply(&mut db, &intent, Change::Release, 3));
    let lost = step(&mut db, Change::Lost, 4);
    assert!(!apply(&mut db, &lost, Change::Retry { epoch: 3 }, 6000));
    let closed = step(&mut db, Change::Cutoff, 10000);
    let digest = Sha256::digest(request().payload);
    let ack = || Change::Evidence(event(&digest, EvidenceKind::Reply(1)));
    assert!(!apply(
        &mut db,
        &closed,
        Change::Evidence(event(&digest, EvidenceKind::Reply(2))),
        10001
    ));
    assert_eq!(step(&mut db, ack(), 10002).phase, "acknowledged");
    assert!(!apply(&mut db, &closed, ack(), 10003));
    let repaired = read(&db);
    assert!(!apply(&mut db, &repaired, ack(), 10004));
}

#[test]
fn evidence_must_match_and_be_contiguous() {
    let mut db = queued();
    step(&mut db, Change::Reserve, 1);
    step(&mut db, Change::Intent, 2);
    let digest = Sha256::digest(request().payload);
    let r = step(
        &mut db,
        Change::Evidence(event(&digest, EvidenceKind::Acceptance)),
        3,
    );
    assert_eq!(r.phase, "accepted");
    let ack = || Evidence {
        cursor: 2,
        event: "e2",
        ..event(&digest, EvidenceKind::Consumed)
    };
    for bad in [
        Evidence { cursor: 3, ..ack() },
        Evidence {
            event: "e1",
            ..ack()
        },
        Evidence {
            launch: "other",
            ..ack()
        },
        Evidence {
            session: "other",
            ..ack()
        },
        Evidence {
            turn: "other",
            ..ack()
        },
        Evidence {
            attempt: 2,
            ..ack()
        },
        Evidence { epoch: 1, ..ack() },
        Evidence {
            digest: b"changed",
            ..ack()
        },
    ] {
        assert!(!apply(&mut db, &r, Change::Evidence(bad), 4));
    }
    assert_eq!(read(&db).cursor, 1);
    let lost = step(&mut db, Change::Lost, 5);
    assert!(!apply(&mut db, &lost, Change::ZeroWrite, 6));
    assert!(!apply(&mut db, &lost, Change::Refused, 6));
    assert_eq!(
        step(&mut db, Change::Evidence(ack()), 7).phase,
        "acknowledged"
    );
}

#[tokio::test]
async fn one_committed_intent_per_fixture_turn() {
    for provider in ["codex", "antigravity"] {
        let fake = Fake::default();
        let t = fake.launch(provider).await;
        let mut db = database();
        for n in 1..=1000 {
            let id = n.to_string();
            let members = [Section {
                task: n,
                outbox: None,
            }];
            let req = Request {
                logical: &id,
                client_id: Some(&id),
                sections: &members,
                launch: provider,
                backend: "fake",
                address: &t.address,
                created_ms: t.created_ms,
                payload: id.as_bytes(),
                ..request()
            };
            let mut tx = db.transaction().unwrap();
            assert_eq!(enqueue(&mut tx, &req, 0).unwrap(), Admission::Created);
            let queued = latest(&tx, &id).unwrap().unwrap();
            assert!(advance(&mut tx, &queued, Change::Reserve, 1).unwrap());
            tx.commit().unwrap();
            let reserved = latest(&db, &id).unwrap().unwrap();
            let start = std::time::Instant::now();
            for _ in 0..2 {
                if apply(&mut db, &reserved, Change::Intent, 2) {
                    let result = fake.submit(&t, &id, None).await.map(|s| s.delivery);
                    assert_eq!(shadow_decision(&result), "start_observed");
                }
            }
            let intent = latest(&db, &id).unwrap().unwrap();
            let digest = Sha256::digest(id.as_bytes());
            let e = Evidence {
                logical: &id,
                launch: provider,
                turn: &id,
                ..event(&digest, EvidenceKind::TurnStarted)
            };
            assert!(apply(&mut db, &intent, Change::Evidence(e), 3));
            assert!(start.elapsed() < Duration::from_secs(10));
            assert_eq!(latest(&db, &id).unwrap().unwrap().phase, "acknowledged");
        }
        assert_eq!(fake.inputs.borrow().len(), 1000);
        assert!(
            fake.inputs
                .borrow()
                .iter()
                .enumerate()
                .all(|(i, (_, input))| input == &(i + 1).to_string())
        );
    }
}

#[test]
fn crash_on_either_side_of_intent_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("receipts.db");
    let open = || Connection::open(&path).unwrap();
    {
        let mut db = open();
        db.execute_batch(include_str!("../migrate-dispatch-attempts.sql"))
            .unwrap();
        let mut tx = db.transaction().unwrap();
        enqueue(&mut tx, &request(), 0).unwrap();
        tx.commit().unwrap();
        let reserved = step(&mut db, Change::Reserve, 1);
        let mut tx = db.transaction().unwrap();
        assert!(advance(&mut tx, &reserved, Change::Intent, 2).unwrap());
        // Dropping the uncommitted transaction simulates an interrupted claim.
    }
    {
        let mut db = open();
        step(&mut db, Change::Release, 3);
        let reserved = step(&mut db, Change::Reserve, 4);
        let mut competitor = open();
        step(&mut db, Change::Intent, 5);
        assert!(!apply(&mut competitor, &reserved, Change::Intent, 6));
    }
    let mut db = open();
    let fenced = step(&mut db, Change::Fence { epoch: 3 }, 7);
    assert_eq!(fenced.phase, "uncertain");
    assert!(!apply(&mut db, &fenced, Change::Release, 8));
    let closed = step(&mut db, Change::Stop, 9);
    let digest = Sha256::digest(request().payload);
    let acceptance = || event(&digest, EvidenceKind::Acceptance);
    assert!(!apply(&mut db, &closed, Change::Evidence(acceptance()), 10));
    let accepted = step(
        &mut db,
        Change::Evidence(Evidence {
            epoch: 3,
            ..acceptance()
        }),
        11,
    );
    assert_eq!(accepted.phase, "unconfirmed");
    let consumed = Evidence {
        epoch: 3,
        cursor: 2,
        event: "e2",
        ..event(&digest, EvidenceKind::Consumed)
    };
    assert_eq!(
        step(&mut db, Change::Evidence(consumed), 12).phase,
        "acknowledged"
    );
}

#[test]
fn shadow_does_not_infer_consumption_from_ambiguous_results() {
    assert_eq!(shadow_decision(&Err(Failure::Uncertain)), "reconcile");
    assert_eq!(shadow_decision(&Err(Failure::Missing)), "not_sent");
    for started in [None, Some(false)] {
        assert_eq!(
            shadow_decision(&Ok(Delivery {
                status: None,
                started,
                ..Delivery::default()
            })),
            "reconcile"
        );
    }
}

#[test]
fn legacy_layout_reopens_with_both_writers_and_no_journal_projection() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let mut db = Connection::open(&path).unwrap();
    for sql in history::migrations() {
        db.execute_batch(sql).unwrap();
    }
    db.execute_batch(
        "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
         VALUES(1,'launch','core','t1',1,'bot','task','sent','first',1)",
    )
    .unwrap();
    let schema = |db: &Connection| {
        db.query_row(
            "SELECT sql FROM sqlite_schema WHERE name='journal'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    let original = schema(&db);
    history::migrate(&db, None).unwrap();
    assert!(attempts::phase_counts(&db).unwrap().is_empty());
    let direct = Request {
        sections: &[Section {
            task: 1,
            outbox: None,
        }],
        ..request()
    };
    let mut tx = db.transaction().unwrap();
    assert_eq!(enqueue(&mut tx, &direct, 0).unwrap(), Admission::Created);
    tx.commit().unwrap();
    step(&mut db, Change::Reserve, 1);
    step(&mut db, Change::Intent, 2);
    drop(db);
    let mut db = Connection::open(path).unwrap();
    history::migrate(&db, None).unwrap();
    assert_eq!(schema(&db), original);
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, usize>(0))
            .unwrap(),
        history::latest_version()
    );
    assert_eq!(sections(&db, "first").unwrap(), direct.sections);
    assert_eq!(read(&db).phase, "submitting");
    step(&mut db, Change::Lost, 3);
    assert_eq!(
        db.query_row("SELECT state FROM journal WHERE id=1", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "sent"
    );
    assert_eq!(
        db.execute("UPDATE journal SET text='legacy' WHERE id=1", [])
            .unwrap(),
        1
    );
    assert_eq!(
        attempts::phase_counts(&db).unwrap(),
        vec![("uncertain".into(), 1)]
    );
}

#[test]
fn launch_identity_never_falls_back_from_a_new_namespace() {
    let db = database();
    let legacy = Launch::resolve(&db, "w", "t1", 5).unwrap().unwrap();
    assert_eq!(legacy.session_id().as_deref(), Some("t1"));
    assert_eq!(legacy.launch_key, None);
    let mut core = Launch {
        launch_key: Some("old".into()),
        ..legacy
    };
    assert!(core.record(&db, "w").unwrap());
    core.provider_session = Some("session".into());
    assert!(core.record(&db, "w").unwrap());
    let replacement = Launch {
        provider_session: Some("other-session".into()),
        ..core.clone()
    };
    assert!(!replacement.record(&db, "w").unwrap());
    assert_eq!(Launch::resolve(&db, "w", "t1", 5).unwrap(), Some(core));
    let mut other = Launch {
        backend: "core".into(),
        launch_key: Some("new".into()),
        address: "t1".into(),
        created_ms: 5,
        provider_session: None,
    };
    assert!(!other.record(&db, "w").unwrap());
    other.backend = "holder".into();
    assert!(other.record(&db, "w").unwrap());
    let id = other.session_id().unwrap();
    assert_eq!(id, "holder:new");
    assert!(Launch::resolve(&db, "w", &id, 6).unwrap().is_none());
    assert!(Launch::resolve(&db, "other", &id, 5).unwrap().is_none());
    assert_eq!(Launch::resolve(&db, "w", &id, 5).unwrap(), Some(other));
}

#[test]
fn provider_turn_cannot_be_claimed_by_another_delivery() {
    let mut db = queued();
    let mut tx = db.transaction().unwrap();
    let second = Request {
        logical: "second",
        client_id: None,
        sections: &[Section {
            task: 2,
            outbox: Some(20),
        }],
        ..request()
    };
    assert_eq!(enqueue(&mut tx, &second, 0).unwrap(), Admission::Created);
    for logical in ["first", "second"] {
        let queued = latest(&tx, logical).unwrap().unwrap();
        assert!(advance(&mut tx, &queued, Change::Reserve, 1).unwrap());
        let reserved = latest(&tx, logical).unwrap().unwrap();
        assert!(advance(&mut tx, &reserved, Change::Intent, 2).unwrap());
    }
    let digest = Sha256::digest(request().payload);
    let first = read(&tx);
    let acceptance = event(&digest, EvidenceKind::Acceptance);
    assert!(advance(&mut tx, &first, Change::Evidence(acceptance), 3).unwrap());

    let pending = latest(&tx, "second").unwrap().unwrap();
    let claim = |turn| {
        Change::Evidence(Evidence {
            logical: "second",
            event: "e2",
            turn,
            ..event(&digest, EvidenceKind::Acceptance)
        })
    };
    assert!(!advance(&mut tx, &pending, claim("turn"), 4).unwrap());
    assert!(advance(&mut tx, &pending, claim("other"), 5).unwrap());
    tx.commit().unwrap();
    assert_eq!(read(&db).turn.as_deref(), Some("turn"));
    let accepted = latest(&db, "second").unwrap().unwrap();
    assert_eq!(accepted.turn.as_deref(), Some("other"));
    assert_eq!(accepted.cursor, 1);
}

#[test]
fn sessions_reject_launch_key_reuse_across_identities() {
    let db = database();
    let original = Launch {
        backend: "core".into(),
        launch_key: Some("key".into()),
        address: "t1".into(),
        created_ms: 5,
        provider_session: Some("session".into()),
    };
    assert!(original.record(&db, "w").unwrap());
    for (address, created_ms) in [("t2", 5), ("t1", 6), ("t2", 6)] {
        let replacement = Launch {
            address: address.into(),
            created_ms,
            ..original.clone()
        };
        assert!(!replacement.record(&db, "w").unwrap());
    }
    assert!(original.record(&db, "w").unwrap());
    assert_eq!(Launch::resolve(&db, "w", "t1", 5).unwrap(), Some(original));
}

#[test]
fn structured_intent_is_single_use_and_stale_writer_cannot_ack() {
    use super::attempts::*;
    use super::structured::intent;
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("../migrate-dispatch-attempts.sql"))
        .unwrap();
    let req = Request {
        logical: "request",
        client_id: Some("id"),
        launch: "launch",
        address: "addr",
        created_ms: 1,
        backend: "agy_acp",
        epoch: 1,
        session: "s",
        payload: b"task",
        sections: &[Section {
            task: 1,
            outbox: None,
        }],
        deadline_ms: 500,
    };
    let mut tx = db.transaction().unwrap();
    let r = intent(&mut tx, &req, 10).unwrap();
    assert_eq!(r.phase, "submitting");
    assert!(intent(&mut tx, &req, 11).is_err());
    assert!(advance(&mut tx, &r, Change::Fence { epoch: 2 }, 12).unwrap());
    assert!(!advance(&mut tx, &r, Change::Lost, 13).unwrap());
    assert_eq!(latest(&tx, "request").unwrap().unwrap().phase, "uncertain");
}

#[tokio::test]
async fn structured_thousand_turn_fixture_confirms_999_per_mille_within_cutoff() {
    use super::structured::{Protocol, Wire, bind, route, serve};
    use std::io;
    use tokio::{
        sync::mpsc::{self, Receiver, Sender},
        time::{Duration, timeout},
    };

    struct ChannelWire(Sender<Value>, Receiver<Value>);
    impl Wire for ChannelWire {
        async fn send(&mut self, v: Value) -> io::Result<()> {
            self.0.send(v).await.map_err(io::Error::other)
        }
        async fn recv(&mut self) -> io::Result<Value> {
            self.1
                .recv()
                .await
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
        }
    }

    const TURNS: usize = 1_000;
    for p in [Protocol::Codex, Protocol::Acp] {
        let dir = tempfile::tempdir().unwrap();
        let history = history::History::open_at(&dir.path().join("workspace")).unwrap();
        let (launch_task, key) = history
            .start_launch("core", "bot", "bootstrap", None, "{}", "")
            .unwrap()
            .unwrap();
        let template = match p {
            Protocol::Codex => "codex",
            Protocol::Claude => unreachable!("not in this fixture"),
            Protocol::Acp => "antigravity",
        };
        let a: Terminal = serde_json::from_value(json!({
            "address": "t1",
            "created_ms": 12,
            "state": "live",
            "name": "bot",
            "template": template,
            "labels": { "swarmhub.launch": key }
        }))
        .unwrap();
        history
            .finish(launch_task, history::State::Sent, None, Some(&a))
            .unwrap();
        p.pin(&history.db().unwrap(), &key).unwrap();

        let (out, mut frames) = mpsc::channel(16);
        let (replies, input) = mpsc::channel(16);
        let server = serve(ChannelWire(out, input), p, history.file(), &key, "root");
        let client = async {
            bind(&history, &a, &key).await.unwrap();
            let mut confirmed = 0usize;
            for i in 0..TURNS {
                let prompt = format!("turn-{i}");
                let (task, _) = history
                    .start_task("core", &a, &prompt, None, false, &[])
                    .unwrap();
                let direct = route(&history, &a, Some(task)).unwrap().unwrap();
                let turn_name = format!("t-{i}");
                let out_of_order = i % 10 == 0;
                let respond = async {
                    let frame = frames.recv().await.unwrap();
                    let id = frame["id"].as_u64().unwrap();
                    match p {
                        Protocol::Codex => {
                            if out_of_order {
                                replies
                                    .send(json!({
                                        "method": "turn/started",
                                        "params": {"threadId": "root", "turn": {"id": turn_name}}
                                    }))
                                    .await
                                    .unwrap();
                                replies
                                    .send(json!({
                                        "method": "turn/completed",
                                        "params": {"threadId": "root", "turn": {"id": turn_name, "status": "completed"}}
                                    }))
                                    .await
                                    .unwrap();
                                replies
                                    .send(json!({"id": id, "result": {"turn": {"id": turn_name}}}))
                                    .await
                                    .unwrap();
                            } else {
                                replies
                                    .send(json!({"id": id, "result": {"turn": {"id": turn_name}}}))
                                    .await
                                    .unwrap();
                                replies
                                    .send(json!({
                                        "method": "turn/started",
                                        "params": {"threadId": "root", "turn": {"id": turn_name}}
                                    }))
                                    .await
                                    .unwrap();
                                if i % 25 == 0 {
                                    replies
                                        .send(json!({
                                            "method": "item/agentMessage/delta",
                                            "params": {"threadId": "root", "turnId": turn_name, "delta": "ok"}
                                        }))
                                        .await
                                        .unwrap();
                                }
                                replies
                                    .send(json!({
                                        "method": "turn/completed",
                                        "params": {"threadId": "root", "turn": {"id": turn_name, "status": "completed"}}
                                    }))
                                    .await
                                    .unwrap();
                            }
                        }
                        Protocol::Claude => unreachable!("not in this fixture"),
                        Protocol::Acp => {
                            if out_of_order {
                                replies
                                    .send(json!({
                                        "jsonrpc": "2.0",
                                        "method": "session/update",
                                        "params": {"sessionId": "root", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok"}}}
                                    }))
                                    .await
                                    .unwrap();
                            }
                            replies
                                .send(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {"stopReason": "end_turn"}
                                }))
                                .await
                                .unwrap();
                        }
                    }
                };
                let (res, ()) = tokio::join!(direct.submit(&a, &prompt, Some("idle")), respond);
                if res.is_ok_and(|sent| sent.delivery.started == Some(true)) {
                    confirmed += 1;
                }
                // Synchronize idle state on turns whose submit returned on Started before Completed.
                if (p == Protocol::Codex && !out_of_order) || (p == Protocol::Acp && out_of_order) {
                    let probe = json!({"jsonrpc": "2.0", "id": 900_000 + i, "method": "probe"});
                    replies.send(probe.clone()).await.unwrap();
                    assert_eq!(frames.recv().await.unwrap(), p.deny(&probe));
                }
            }
            assert!(
                confirmed * 1000 >= TURNS * 999,
                "provider {} confirmed {confirmed}/{TURNS} (<99.9%)",
                p.name()
            );
            assert_eq!(confirmed, TURNS);
            drop(replies);
        };
        let (exit, ()) = timeout(Duration::from_secs(300), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
        assert!(exit.is_err());

        let db = history.db().unwrap();
        assert!(attempts::unresolved(&db, 100).unwrap().is_empty());
        let counts: BTreeMap<String, i64> = attempts::phase_counts(&db).unwrap().into_iter().collect();
        assert_eq!(counts.get("acknowledged").copied(), Some(TURNS as i64));
        let telemetry = attempts::telemetry_report(&db, TURNS + 100).unwrap();
        assert_eq!(telemetry.by_backend[p.name()].samples, TURNS);
    }
}

async fn run_provider_thousand_turn_fixture(p: structured::Protocol) {
    use super::structured::{Protocol, Wire, bind, route, serve_with_acp_probe};
    use std::io::{self, Write};
    use tokio::{
        sync::mpsc::{self, Receiver, Sender},
        time::{Duration, timeout},
    };

    struct ChannelWire(Sender<Value>, Receiver<Value>);
    impl Wire for ChannelWire {
        async fn send(&mut self, v: Value) -> io::Result<()> {
            self.0.send(v).await.map_err(io::Error::other)
        }
        async fn recv(&mut self) -> io::Result<Value> {
            self.1
                .recv()
                .await
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
        }
    }

    const TURNS: usize = 1_000;
    let dir = tempfile::tempdir().unwrap();
    let history = history::History::open_at(&dir.path().join("workspace")).unwrap();
    let (launch_task, key) = history
        .start_launch("core", "bot", "bootstrap", None, "{}", "")
        .unwrap()
        .unwrap();
    let (template, session_id) = match p {
        Protocol::Codex => ("codex", "cdx-1000-session"),
        Protocol::Claude => unreachable!("not in this fixture"),
        Protocol::Acp => ("antigravity", "22222222-3333-4444-5555-666666666666"),
    };
    let a: Terminal = serde_json::from_value(json!({
        "address": "t1",
        "created_ms": 12,
        "state": "live",
        "name": "bot",
        "template": template,
        "labels": { "swarmhub.launch": key }
    }))
    .unwrap();
    history
        .finish(launch_task, history::State::Sent, None, Some(&a))
        .unwrap();
    p.pin(&history.db().unwrap(), &key).unwrap();

    // For agy_acp, back the session with a real transcript file in a temp HOME so every
    // warm turn exercises the real AcpAcceptProbe USER_INPUT verification path.
    let acp_home = (p == Protocol::Acp).then(|| {
        let home = dir.path().join("acp-home");
        let logs = home
            .join(".gemini/antigravity-cli/brain")
            .join(session_id)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        home
    });
    let transcript_path = acp_home.as_ref().map(|home| {
        home.join(".gemini/antigravity-cli/brain")
            .join(session_id)
            .join(".system_generated/logs/transcript.jsonl")
    });
    let append_acp_user_input = |step: i64, text: &str| {
        let path = transcript_path.as_ref().unwrap();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        let ts = chrono::DateTime::from_timestamp_millis(history::now())
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let line = json!({
            "step_index": step,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": ts,
            "content": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>"),
        });
        writeln!(f, "{line}").unwrap();
        f.flush().unwrap();
    };

    let (out, mut frames) = mpsc::channel(32);
    let (replies, input) = mpsc::channel(32);
    let server = serve_with_acp_probe(
        ChannelWire(out, input),
        p,
        history.file(),
        &key,
        session_id,
        acp_home.clone(),
        Duration::from_millis(1),
        Duration::from_millis(1),
    );

    let mut fenced_tasks: Vec<i64> = Vec::new();
    let mut guard_rejected_tasks: Vec<i64> = Vec::new();
    let mut last_reconcile_ms: i64 = 0;
    let mut steer_tasks: usize = 0;
    let mut interrupt_turns: usize = 0;
    let mut guard_rejections: usize = 0;

    let client = async {
        bind(&history, &a, &key).await.unwrap();
        let mut confirmed = 0usize;
        let mut acp_step: i64 = 0;

        for i in 0..TURNS {
            let marker = format!("[SwarmHub turn turn-{i}]");
            let prompt = format!("{marker}\nwarm-turn-{i}");
            let (task, _) = history
                .start_task("core", &a, &prompt, None, false, &[])
                .unwrap();
            let direct = route(&history, &a, Some(task)).unwrap().unwrap();
            let turn_name = format!("t-{i}");
            let do_steer = i % 100 == 25;
            let do_interrupt = i % 100 == 50;
            let do_guard_reject = i % 200 == 75;
            let do_fence_recovery = i % 250 == 125;

            if do_guard_reject {
                // Verify guard mismatch fails closed as not_sent without touching the wire.
                let (bad_task, _) = history
                    .start_task("core", &a, &format!("guard-mismatch-{i}"), None, false, &[])
                    .unwrap();
                let bad_direct = route(&history, &a, Some(bad_task)).unwrap().unwrap();
                let Err(err) = bad_direct
                    .submit(&a, &format!("guard-mismatch-{i}"), Some("working"))
                    .await
                else {
                    panic!("expected status_mismatch rejection");
                };
                assert!(matches!(err, Failure::Rejected(ref kind, _) if kind == "status_mismatch"));
                assert_eq!(
                    attempts::latest(&history.db().unwrap(), &format!("task:{bad_task}"))
                        .unwrap()
                        .unwrap()
                        .phase,
                    "not_sent"
                );
                guard_rejected_tasks.push(bad_task);
                guard_rejections += 1;
            }

            if do_fence_recovery {
                // Inject a stale prior-epoch in-flight attempt, advance writer epoch via
                // init_startup (fencing it to uncertain), then confirm late-ACK reconciliation
                // repairs it to acknowledged while the live session continues seamlessly under
                // the new epoch.
                let (stale_task, _) = history
                    .start_task("core", &a, &format!("fenced-recovery-{i}"), None, false, &[])
                    .unwrap();
                let logical = format!("task:{stale_task}");
                let at = history::now();
                {
                    let mut db = history::connection(history.file()).unwrap();
                    let cur_epoch = attempts::current_epoch(&db).unwrap();
                    let mut tx = db.transaction().unwrap();
                    let sections = [attempts::Section {
                        task: stale_task,
                        outbox: None,
                    }];
                    let req = attempts::Request {
                        logical: &logical,
                        client_id: None,
                        launch: &key,
                        address: &a.address,
                        created_ms: a.created_ms,
                        backend: p.name(),
                        epoch: cur_epoch,
                        session: session_id,
                        payload: b"stale-inflight",
                        sections: &sections,
                        deadline_ms: at + 60_000,
                    };
                    assert_eq!(
                        attempts::enqueue(&mut tx, &req, at).unwrap(),
                        attempts::Admission::Created
                    );
                    let r = attempts::latest(&tx, &logical).unwrap().unwrap();
                    assert!(attempts::advance(&mut tx, &r, attempts::Change::Reserve, at).unwrap());
                    let r = attempts::latest(&tx, &logical).unwrap().unwrap();
                    assert!(attempts::advance(&mut tx, &r, attempts::Change::Intent, at).unwrap());
                    tx.commit().unwrap();
                }
                let (_new_epoch, start_rep) = init_startup(&history, at + 1).unwrap();
                assert!(start_rep.fenced >= 1);
                let fenced_row = attempts::latest(&history.db().unwrap(), &logical)
                    .unwrap()
                    .unwrap();
                assert_eq!(fenced_row.phase, "uncertain");
                assert_eq!(
                    history
                        .db()
                        .unwrap()
                        .query_row(
                            "SELECT reason FROM dispatch_attempts WHERE logical_delivery=?1 AND attempt=?2",
                            rusqlite::params![logical, fenced_row.attempt],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .unwrap()
                        .as_deref(),
                    Some("fenced")
                );
                // Late reply receipt repairs fenced attempt cleanly.
                {
                    let db = history.db().unwrap();
                    let reply_id: i64 = db
                        .query_row(
                            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                             VALUES('core','t1',12,'bot','reply','received','recovered',?1) RETURNING id",
                            [at + 2],
                            |r| r.get(0),
                        )
                        .unwrap();
                    db.execute(
                        "INSERT INTO task_reply_receipts(task, reply) VALUES(?1, ?2)",
                        rusqlite::params![stale_task, reply_id],
                    )
                    .unwrap();
                }
                let rec = reconcile_once(&history, at + 3).unwrap();
                last_reconcile_ms = at + 3;
                assert_eq!(rec.late_acks, 1);
                assert_eq!(
                    attempts::latest(&history.db().unwrap(), &logical)
                        .unwrap()
                        .unwrap()
                        .phase,
                    "acknowledged"
                );
                fenced_tasks.push(stale_task);
            }

            if do_steer {
                let (steer_task, _) = history
                    .start_task("core", &a, &format!("steer-{i}"), None, false, &[])
                    .unwrap();
                let mut steer_direct = route(&history, &a, Some(steer_task)).unwrap().unwrap();
                steer_direct.reference = Some(crate::CURRENT_TURN.into());

                let step_for_turn = acp_step;
                acp_step += 1;
                let prompt_clone = prompt.clone();
                let steer_flow = async {
                    let frame = frames.recv().await.unwrap();
                    let id = frame["id"].as_u64().unwrap();
                    match p {
                        Protocol::Codex => {
                            replies
                                .send(json!({"id": id, "result": {"turn": {"id": turn_name}}}))
                                .await
                                .unwrap();
                            replies
                                .send(json!({
                                    "method": "turn/started",
                                    "params": {"threadId": session_id, "turn": {"id": turn_name}}
                                }))
                                .await
                                .unwrap();
                            let steer_frame = frames.recv().await.unwrap();
                            assert_eq!(steer_frame["method"], "turn/steer");
                            replies
                                .send(json!({"id": steer_frame["id"], "result": {"turnId": turn_name}}))
                                .await
                                .unwrap();
                            replies
                                .send(json!({
                                    "method": "turn/completed",
                                    "params": {"threadId": session_id, "turn": {"id": turn_name, "status": "completed"}}
                                }))
                                .await
                                .unwrap();
                        }
                        Protocol::Claude => unreachable!("not in this fixture"),
                        Protocol::Acp => {
                            append_acp_user_input(step_for_turn, &prompt_clone);
                            // Wait for probe to accept, then emit delta + completion after steer check.
                            tokio::time::sleep(Duration::from_millis(5)).await;
                            replies
                                .send(json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {"sessionId": session_id, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok"}}}
                                }))
                                .await
                                .unwrap();
                            replies
                                .send(json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}))
                                .await
                                .unwrap();
                        }
                    }
                };
                let client_flow = async {
                    let res = direct.submit(&a, &prompt, Some("idle")).await.unwrap();
                    assert_eq!(res.delivery.started, Some(true));
                    match p {
                        Protocol::Codex => {
                            let sres = steer_direct.steer(&a, &format!("steer-{i}")).await.unwrap();
                            assert_eq!(sres.delivery.started, Some(true));
                        }
                        Protocol::Claude => unreachable!("not in this fixture"),
                        Protocol::Acp => {
                            let serr = steer_direct.steer(&a, &format!("steer-{i}")).await;
                            assert!(matches!(serr, Err(Failure::Input(_))));
                        }
                    }
                };
                tokio::join!(client_flow, steer_flow);
                confirmed += 1;
                if p == Protocol::Codex {
                    steer_tasks += 1;
                }
                let probe = json!({"jsonrpc": "2.0", "id": 910_000 + i, "method": "probe"});
                replies.send(probe.clone()).await.unwrap();
                assert_eq!(frames.recv().await.unwrap(), p.deny(&probe));
                assert!(!direct.busy(&a).unwrap());
                continue;
            }

            if do_interrupt {
                let step_for_turn = acp_step;
                acp_step += 1;
                let prompt_clone = prompt.clone();
                let interrupt_flow = async {
                    let frame = frames.recv().await.unwrap();
                    let id = frame["id"].as_u64().unwrap();
                    match p {
                        Protocol::Codex => {
                            replies
                                .send(json!({"id": id, "result": {"turn": {"id": turn_name}}}))
                                .await
                                .unwrap();
                            replies
                                .send(json!({
                                    "method": "turn/started",
                                    "params": {"threadId": session_id, "turn": {"id": turn_name}}
                                }))
                                .await
                                .unwrap();
                            let cancel_frame = frames.recv().await.unwrap();
                            assert_eq!(cancel_frame["method"], "turn/interrupt");
                            replies
                                .send(json!({"id": cancel_frame["id"], "result": {}}))
                                .await
                                .unwrap();
                            replies
                                .send(json!({
                                    "method": "turn/completed",
                                    "params": {"threadId": session_id, "turn": {"id": turn_name, "status": "interrupted"}}
                                }))
                                .await
                                .unwrap();
                        }
                        Protocol::Claude => unreachable!("not in this fixture"),
                        Protocol::Acp => {
                            append_acp_user_input(step_for_turn, &prompt_clone);
                            let cancel_frame = frames.recv().await.unwrap();
                            assert_eq!(cancel_frame["method"], "session/cancel");
                            replies
                                .send(json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "cancelled"}}))
                                .await
                                .unwrap();
                        }
                    }
                };
                let client_flow = async {
                    let res = direct.submit(&a, &prompt, Some("idle")).await.unwrap();
                    assert_eq!(res.delivery.started, Some(true));
                    let stopped = direct.interrupt_turn(&a).await.unwrap();
                    assert_eq!(stopped, "stopped");
                };
                tokio::join!(client_flow, interrupt_flow);
                confirmed += 1;
                interrupt_turns += 1;
                assert!(!direct.busy(&a).unwrap());
                continue;
            }

            // Standard warm turn / follow-up (including periodic out-of-order frames for Codex
            // and transcript-verified USER_INPUT acceptance for agy_acp).
            let out_of_order = i % 10 == 0;
            let step_for_turn = acp_step;
            acp_step += 1;
            let prompt_clone = prompt.clone();
            let respond = async {
                let frame = frames.recv().await.unwrap();
                let id = frame["id"].as_u64().unwrap();
                match p {
                    Protocol::Codex => {
                        if out_of_order {
                            replies
                                .send(json!({
                                    "method": "turn/started",
                                    "params": {"threadId": session_id, "turn": {"id": turn_name}}
                                }))
                                .await
                                .unwrap();
                            replies
                                .send(json!({
                                    "method": "turn/completed",
                                    "params": {"threadId": session_id, "turn": {"id": turn_name, "status": "completed"}}
                                }))
                                .await
                                .unwrap();
                            replies
                                .send(json!({"id": id, "result": {"turn": {"id": turn_name}}}))
                                .await
                                .unwrap();
                        } else {
                            replies
                                .send(json!({"id": id, "result": {"turn": {"id": turn_name}}}))
                                .await
                                .unwrap();
                            replies
                                .send(json!({
                                    "method": "turn/started",
                                    "params": {"threadId": session_id, "turn": {"id": turn_name}}
                                }))
                                .await
                                .unwrap();
                            if i % 25 == 0 {
                                replies
                                    .send(json!({
                                        "method": "item/agentMessage/delta",
                                        "params": {"threadId": session_id, "turnId": turn_name, "delta": "ok"}
                                    }))
                                    .await
                                    .unwrap();
                            }
                            replies
                                .send(json!({
                                    "method": "turn/completed",
                                    "params": {"threadId": session_id, "turn": {"id": turn_name, "status": "completed"}}
                                }))
                                .await
                                .unwrap();
                        }
                    }
                    Protocol::Claude => unreachable!("not in this fixture"),
                    Protocol::Acp => {
                        if !out_of_order {
                            append_acp_user_input(step_for_turn, &prompt_clone);
                        }
                        replies
                            .send(json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {"sessionId": session_id, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok"}}}
                            }))
                            .await
                            .unwrap();
                        replies
                            .send(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {"stopReason": "end_turn"}
                            }))
                            .await
                            .unwrap();
                    }
                }
            };
            let (res, ()) = tokio::join!(direct.submit(&a, &prompt, Some("idle")), respond);
            if res.is_ok_and(|sent| sent.delivery.started == Some(true)) {
                confirmed += 1;
            }
            if p == Protocol::Acp || !out_of_order {
                let probe = json!({"jsonrpc": "2.0", "id": 920_000 + i, "method": "probe"});
                replies.send(probe.clone()).await.unwrap();
                assert_eq!(frames.recv().await.unwrap(), p.deny(&probe));
            }
        }
        assert_eq!(confirmed, TURNS, "provider {} must confirm 1000/1000 turns", p.name());
        assert_eq!(interrupt_turns, 10);
        assert_eq!(guard_rejections, 5);
        assert_eq!(fenced_tasks.len(), 4);
        if p == Protocol::Codex {
            assert_eq!(steer_tasks, 10);
        }
        drop(replies);
    };

    let (exit, ()) = timeout(Duration::from_secs(300), async {
        tokio::join!(server, client)
    })
    .await
    .unwrap();
    assert!(exit.is_err());

    let db = history.db().unwrap();
    assert!(attempts::unresolved(&db, 100).unwrap().is_empty());
    let counts: BTreeMap<String, i64> = attempts::phase_counts(&db).unwrap().into_iter().collect();
    let expected_acked = (TURNS + steer_tasks + fenced_tasks.len()) as i64;
    assert_eq!(counts.get("acknowledged").copied(), Some(expected_acked));
    // Guard-rejected tasks stay in `not_sent` until their 60 s deadline passes; under heavy
    // full-suite load, a later `reconcile_once` cutoff may transition an older rejected row to
    // `stopped` (`reason = 'expired'`). Verify no guard-rejected attempt is ever lost.
    let not_sent_count = counts.get("not_sent").copied().unwrap_or(0);
    let stopped_count = counts.get("stopped").copied().unwrap_or(0);
    assert_eq!(not_sent_count + stopped_count, guard_rejections as i64);
    for bad_task in &guard_rejected_tasks {
        let logical = format!("task:{bad_task}");
        let (phase, reason, deadline_ms): (String, Option<String>, i64) = db
            .query_row(
                "SELECT phase, reason, deadline_ms FROM dispatch_attempts
                 WHERE logical_delivery=?1 ORDER BY attempt DESC LIMIT 1",
                [&logical],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert!(
            phase == "not_sent"
                || (phase == "stopped"
                    && reason.as_deref() == Some("expired")
                    && deadline_ms <= last_reconcile_ms),
            "unexpected guard-rejected attempt state for {logical}: phase={phase} reason={reason:?} deadline_ms={deadline_ms} last_reconcile_ms={last_reconcile_ms}"
        );
    }

    let telemetry = attempts::telemetry_report(&db, TURNS + 100).unwrap();
    let summary = &telemetry.by_backend[p.name()];
    assert!(summary.claim_to_accept.count >= TURNS);
    let p50 = summary.claim_to_accept.p50.unwrap();
    let p95 = summary.claim_to_accept.p95.unwrap();
    let p99 = summary.claim_to_accept.p99.unwrap();
    let max = summary.claim_to_accept.max.unwrap();
    eprintln!(
        "[P1.2 1000-turn fixture] provider={} completed={TURNS}/{TURNS} steers={steer_tasks} interrupts={interrupt_turns} guard_rejections={guard_rejections} fenced_recoveries={} claim_to_accept_ms: p50={p50} p95={p95} p99={p99} max={max}",
        p.name(),
        fenced_tasks.len(),
    );
    assert!(p95 <= 1_000, "{} p95 claim_to_accept_ms={p95}ms exceeded 1000ms gate", p.name());
    assert!(p99 <= 3_000, "{} p99 claim_to_accept_ms={p99}ms exceeded 3000ms gate", p.name());
}

#[tokio::test]
async fn codex_rpc_thousand_turn_fixture_suite() {
    run_provider_thousand_turn_fixture(structured::Protocol::Codex).await;
}

#[tokio::test]
async fn agy_acp_thousand_turn_fixture_suite() {
    run_provider_thousand_turn_fixture(structured::Protocol::Acp).await;
}

/// Frames that Claude Code 2.1.358 wrote on a subscription login (2026-12-29), without what is not looked at.
#[test]
fn recorded_claude_stream_frames_start_end_and_stop_a_turn() {
    use super::structured::{Event, Protocol};
    let session = "695ac250-81d3-4d44-b106-925f0b54a6de";
    let p = Protocol::Claude;
    let prompt = p.prompt(3, session, "Reply with only OK");
    let id = prompt["uuid"].as_str().unwrap().to_owned();
    assert_eq!(
        prompt,
        json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"Reply with only OK"}]},
            "parent_tool_use_id":null,"session_id":session,"uuid":id})
    );
    let event = |frame: Value| p.event(&frame, session, 3);
    for ignored in [
        json!({"type":"command_lifecycle","command_uuid":id,"state":"started","session_id":session}),
        json!({"type":"system","subtype":"init","session_id":session,"model":"claude-haiku-5-5","apiKeySource":"none","user_message_uuids":[id]}),
        json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"OK"}]},"parent_tool_use_id":null,"session_id":session,"user_message_uuid":id}),
        json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed","overageStatus":"rejected","isUsingOverage":false},"session_id":session}),
        json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]},"parent_tool_use_id":null,"session_id":session,"uuid":"bbb90b98-5393-4ee9-87e7-ca7f536f0374"}),
        json!({"type":"control_response","response":{"subtype":"success","request_id":"int-1","response":{"still_queued":[]}}}),
    ] {
        assert_eq!(event(ignored.clone()), Event::Ignore, "{ignored}");
    }
    assert_eq!(
        event(json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"Reply with only OK"}]},"session_id":session,"parent_tool_use_id":null,"uuid":id,"isReplay":true})),
        Event::Started(id.clone())
    );
    assert_eq!(
        event(json!({"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","terminal_reason":"completed","result":"OK","session_id":session,"user_message_uuid":id,"user_message_uuids":[id]})),
        Event::Completed(id.clone())
    );
    let stopped = json!({"type":"result","subtype":"error_during_execution","is_error":true,"stop_reason":null,"terminal_reason":"aborted_streaming","session_id":session,"user_message_uuid":id,"user_message_uuids":[id]});
    assert!(crate::agent::claude_stream::aborted(&stopped));
    assert_eq!(event(stopped), Event::Completed(id));
}

/// One turn as Claude Code 2.1.358 writes it with `--include-partial-messages` (shapes of 2026-12-29, short texts): a
/// message that starts a sub-agent, the sub-agent's own frames, the limits of the account, the last message and the
/// result, which names the message `id`.
pub(crate) fn claude_partial_turn(session: &str, id: &str) -> Vec<Value> {
    const MODEL: &str = "claude-opus-5-6";
    let stream = |parent: Value, event: Value| {
        json!({"type":"stream_event","event":event,"session_id":session,"parent_tool_use_id":parent,"uuid":"f0000000-0000-4000-8000-000000000001"})
    };
    let main = |event: Value| stream(Value::Null, event);
    let start = |message: &str, usage: &Value| {
        main(json!({"type":"message_start","message":{"id":message,"type":"message","role":"assistant","model":MODEL,"content":[],"usage":usage}}))
    };
    let block = |index: u64| main(json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}));
    let text = |text: &str| json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}});
    let assistant = |parent: Value, message: &str, content: Value, usage: &Value| {
        json!({"type":"assistant","message":{"id":message,"type":"message","role":"assistant","model":MODEL,"content":content,"usage":usage},
            "parent_tool_use_id":parent,"session_id":session})
    };
    let first = json!({"input_tokens":10,"cache_creation_input_tokens":1000,"cache_read_input_tokens":5000,"output_tokens":5});
    let agent = json!({"input_tokens":3,"cache_creation_input_tokens":90000,"cache_read_input_tokens":0,"output_tokens":7});
    let last = json!({"input_tokens":12,"cache_creation_input_tokens":200,"cache_read_input_tokens":6000,"output_tokens":20});
    let tool = json!([{"type":"tool_use","id":"toolu_1","name":"Agent","input":{}}]);
    vec![
        start("msg_1", &first),
        block(0),
        main(text("Let me")),
        main(text(" look.")),
        assistant(Value::Null, "msg_1", json!([{"type":"text","text":"Let me look."}]), &first),
        main(json!({"type":"content_block_stop","index":0})),
        main(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}})),
        // A second block of the same message repeats its usage.
        assistant(Value::Null, "msg_1", tool, &first),
        main(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":first})),
        main(json!({"type":"message_stop"})),
        stream(json!("toolu_1"), json!({"type":"message_start","message":{"id":"msg_agent","model":MODEL,"usage":agent}})),
        stream(json!("toolu_1"), text("SUB-AGENT")),
        assistant(json!("toolu_1"), "msg_agent", json!([{"type":"text","text":"SUB-AGENT"}]), &agent),
        json!({"type":"rate_limit_event","session_id":session,"rate_limit_info":{"status":"allowed","resetsAt":4_000_000_000_i64,
            "rateLimitType":"five_hour","overageStatus":"rejected","overageDisabledReason":"org_level_disabled","isUsingOverage":false,
            "unifiedWindows":{"five_hour":{"utilization":0.125,"resetsAt":4_000_000_000_i64},"seven_day":{"utilization":0.29,"resetsAt":4_000_500_000_i64}}}}),
        start("msg_2", &last),
        block(0),
        main(text("Do")),
        main(text("ne.")),
        assistant(Value::Null, "msg_2", json!([{"type":"text","text":"Done."}]), &last),
        main(json!({"type":"content_block_stop","index":0})),
        main(json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":last})),
        main(json!({"type":"message_stop"})),
        // `usage` adds up the calls of the turn.
        json!({"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","terminal_reason":"completed","result":"Done.",
            "session_id":session,"user_message_uuid":id,"user_message_uuids":[id],
            "usage":{"input_tokens":22,"cache_creation_input_tokens":1200,"cache_read_input_tokens":11000,"output_tokens":25},
            "modelUsage":{"claude-haiku-5-5":{"inputTokens":9,"outputTokens":1,"contextWindow":100_000},
                "claude-opus-5-6[1m]":{"inputTokens":22,"outputTokens":25,"contextWindow":1_000_000}}}),
    ]
}

#[test]
fn partial_frames_of_the_main_thread_give_the_text_and_no_other_frame_does() {
    use crate::agent::claude_stream::{Partial, partial};
    let turn = claude_partial_turn("root", "mine");
    let parts: Vec<_> = turn.iter().filter_map(|frame| partial(frame, "root")).collect();
    assert_eq!(
        parts,
        [
            Partial::Message(Some("msg_1")),
            Partial::Text("Let me"),
            Partial::Text(" look."),
            Partial::Message(Some("msg_2")),
            Partial::Text("Do"),
            Partial::Text("ne."),
        ]
    );
    assert!(turn.iter().all(|frame| partial(frame, "another").is_none()));
}

#[test]
fn the_context_is_that_of_the_last_call_on_the_main_thread_and_not_the_sum_of_the_result() {
    let mut meter = crate::agent::claude_stream::ContextMeter::default();
    let readings: Vec<_> = claude_partial_turn("root", "mine").iter().filter_map(|frame| meter.note(frame, "root")).collect();
    let seen: Vec<_> = readings.iter().map(|usage| (usage.context_tokens, usage.window_tokens, usage.total_tokens)).collect();
    assert_eq!(seen, [(Some(6_015), None, 6_015), (Some(6_232), None, 12_247), (Some(6_232), Some(1_000_000), 12_247)]);
    let last = readings.last().unwrap();
    assert_eq!(
        (last.input_tokens, last.uncached_input_tokens, last.cache_read_tokens, last.output_tokens, last.model.as_deref()),
        (Some(6_212), Some(212), Some(6_000), Some(20), Some("claude-opus-5-6"))
    );
    let assistant = |model: &str, input: u64| {
        json!({"type":"assistant","session_id":"root","parent_tool_use_id":null,
            "message":{"id":format!("{model}-{input}"),"model":model,"usage":{"input_tokens":input,"output_tokens":0}}})
    };
    // Claude Code's own messages count nothing. The known window stays, also when a result leaves it out.
    assert_eq!(meter.note(&assistant("<synthetic>", 0), "root"), None);
    assert_eq!(meter.note(&json!({"type":"result","session_id":"root"}), "root"), None);
    assert_eq!(meter.note(&assistant("claude-opus-5-6", 50), "root").unwrap().window_tokens, Some(1_000_000));
    // Another model has its own window: from its name, or none.
    assert_eq!(meter.note(&assistant("claude-haiku-5-5", 50), "root").unwrap().window_tokens, None);
    assert_eq!(meter.note(&assistant("claude-sonnet-5-6[1m]", 50), "root").unwrap().window_tokens, Some(1_000_000));
}
