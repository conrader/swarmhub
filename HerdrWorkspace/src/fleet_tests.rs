use crate::{
    history::{self, History},
    jobs::{self, tests as jobs_fixture},
    parks::{
        self, Adapter, Marker, Outcome, ParkRef, Reason, Source, State, Step, View,
        tests::{decision, manifest, marker, receipt},
    },
};
use rusqlite::Connection;
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        process::ExitStatusExt,
    },
    path::Path,
    process::{Command, Stdio},
    sync::{Barrier, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(10);
const CRASH_ROOT: &str = "SWARMHUB_GAPPLAN_01_CRASH_FIXTURE_ROOT";

struct MarkerFile<'a, F> {
    project: &'a Path,
    after_apply: F,
}

fn write_marker(project: &Path, marker: &Marker) -> io::Result<()> {
    let mut next = tempfile::NamedTempFile::new_in(project)?;
    serde_json::to_writer(&mut next, marker)?;
    next.as_file().sync_all()?;
    next.persist(project.join("revision"))?;
    Ok(())
}

impl<F> MarkerFile<'_, F> {
    fn replace(&self, expected: &Marker, replacement: &Marker, apply: bool) -> io::Result<Step> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.project.join("marker.lock"))?;
        lock.lock()?;
        let observed: Marker = serde_json::from_slice(&fs::read(self.project.join("revision"))?)?;
        if observed != *expected {
            return Ok(Step::Drift);
        }
        if apply {
            let mut log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.project.join("applies"))?;
            writeln!(log, "apply")?;
            log.sync_all()?;
        }
        write_marker(self.project, replacement)?;
        Ok(Step::Exit(0))
    }

    fn apply_count(&self) -> usize {
        fs::read_to_string(self.project.join("applies"))
            .unwrap()
            .lines()
            .count()
    }
}

impl<F: Fn()> Adapter for MarkerFile<'_, F> {
    fn observe(&self) -> io::Result<Marker> {
        Ok(serde_json::from_slice(&fs::read(self.project.join("revision"))?)?)
    }

    fn apply(&self, expected: &Marker, replacement: &Marker) -> Step {
        let step = self
            .replace(expected, replacement, true)
            .unwrap_or(Step::Unavailable);
        if step == Step::Exit(0) {
            (self.after_apply)();
        }
        step
    }

    fn rollback(&self, expected: &Marker, replacement: &Marker) -> Step {
        self.replace(expected, replacement, false)
            .unwrap_or(Step::Unavailable)
    }
}

fn setup(root: &Path) -> (History, ParkRef) {
    let project = root.join("project");
    fs::create_dir(&project).unwrap();
    write_marker(&project, &marker("old")).unwrap();
    let history = reopen_journal(&root.join("journal"));
    let park = parks::file(&history.db().unwrap(), "park", &manifest()).unwrap();
    (history, park)
}

#[test]
fn gapplan_01_int_judge_and_human_race_one_durable_claim() {
    let scratch = tempfile::tempdir().unwrap();
    let (history, park) = setup(scratch.path());
    let project = scratch.path().join("project");
    let start = Barrier::new(3);
    let (resume_tx, resume_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();
    let resume_rx = Mutex::new(resume_rx);
    let adapter = MarkerFile {
        project: &project,
        after_apply: || resume_rx.lock().unwrap().recv_timeout(WAIT).unwrap(),
    };
    let mut backstop = history::connection(history.file()).unwrap();
    thread::scope(|scope| {
        for source in [Source::Judge, Source::Human] {
            let mut db = history::connection(history.file()).unwrap();
            let result_tx = result_tx.clone();
            let (start, park, adapter) = (&start, &park, &adapter);
            scope.spawn(move || {
                start.wait();
                result_tx
                    .send(parks::execute(&mut db, park, decision(source), adapter).unwrap())
                    .unwrap();
            });
        }
        start.wait();
        assert_eq!(
            result_rx.recv_timeout(WAIT).unwrap(),
            View::Status(State::Executing)
        );
        let counts = |db: &Connection| {
            db.query_row(
                "SELECT (SELECT count(*) FROM park_executions),
                        (SELECT count(*) FROM park_decisions WHERE action='claim')",
                [],
                |r| Ok((r.get::<_, i32>(0)?, r.get::<_, i32>(1)?)),
            )
            .unwrap()
        };
        assert_eq!(counts(&backstop), (1, 1));
        assert_eq!(
            parks::execute(&mut backstop, &park, decision(Source::Backstop), &adapter).unwrap(),
            View::Status(State::Executing)
        );
        resume_tx.send(()).unwrap();
        let observed = receipt(result_rx.recv_timeout(WAIT).unwrap(), State::Verified);
        let readback = adapter.observe().unwrap();
        assert_eq!(observed.before, Some(marker("old")));
        assert_eq!(observed.apply, Some(Step::Exit(0)));
        assert_eq!(observed.after_apply.as_ref(), Some(&readback));
        assert_eq!(readback.revision, "new");
        assert_eq!(readback.attempt.as_ref(), Some(&observed.attempt));
        assert_eq!(
            parks::execute(&mut backstop, &park, decision(Source::Backstop), &adapter).unwrap(),
            View::Receipt(State::Verified, observed)
        );
        assert_eq!(counts(&backstop), (1, 1));
        assert_eq!(adapter.apply_count(), 1);
    });
}

#[test]
fn gapplan_01_int_killed_executor_recovers_without_replay() {
    if let Some(root) = std::env::var_os(CRASH_ROOT) {
        let root = Path::new(&root);
        let history = reopen_journal(&root.join("journal"));
        let mut db = history::connection(history.file()).unwrap();
        let park = ParkRef {
            id: "park".into(),
            manifest_digest: db
                .query_row("SELECT manifest_digest FROM parks WHERE id='park'", [], |r| {
                    r.get(0)
                })
                .unwrap(),
        };
        let project = root.join("project");
        let adapter = MarkerFile {
            project: &project,
            after_apply: || {
                let _ = io::stdin().read_exact(&mut [0]);
                panic!("the fixture executor should have been killed while waiting");
            },
        };
        parks::execute(&mut db, &park, decision(Source::Human), &adapter).unwrap();
        panic!("the fixture executor returned before the parent killed it");
    }

    for owned in [true, false] {
        let scratch = tempfile::tempdir().unwrap();
        let (history, park) = setup(scratch.path());
        let journal_dir = scratch.path().join("journal");
        let project = scratch.path().join("project");
        let adapter = MarkerFile {
            project: &project,
            after_apply: || {},
        };
        let reader = history::connection(history.file()).unwrap();
        drop(history);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fleet_tests::gapplan_01_int_killed_executor_recovers_without_replay",
            ])
            .env(CRASH_ROOT, scratch.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + WAIT;
        let observed = loop {
            let current = adapter.observe().unwrap();
            if current.revision == "new" {
                break Some(current);
            }
            if child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let killed = child.kill();
        let exit = child.wait().unwrap();
        killed.unwrap();
        assert!(!exit.success());
        let observed = observed.expect("executor never changed the fixture marker");
        assert_eq!(
            parks::status(&reader, &park).unwrap(),
            View::Status(State::Executing)
        );
        drop(reader);
        assert_eq!(adapter.apply_count(), 1);
        if !owned {
            write_marker(&project, &marker("new")).unwrap();
        }
        // This test-only reconciler reads the fixture's marker after SIGKILL.
        // Normal bridge startup instead quarantines partial execution evidence.
        let mut db = history::connection(&journal_dir.join("workspace.sqlite3")).unwrap();
        assert_eq!(
            parks::execute(&mut db, &park, decision(Source::Backstop), &adapter).unwrap(),
            View::Status(State::Executing)
        );
        let (state, outcome, expected_marker) = if owned {
            (State::Verified, Outcome::Verified, observed)
        } else {
            (State::Reconciliation, Outcome::Reconciliation, marker("new"))
        };
        let recovered = receipt(
            parks::reconcile_after_restart(&mut db, &park, &adapter).unwrap(),
            state,
        );
        assert_eq!(recovered.outcome, outcome);
        assert_eq!(recovered.reason, Some(Reason::Interrupted));
        assert_eq!(recovered.before, Some(marker("old")));
        assert_eq!(recovered.apply, None);
        assert_eq!(recovered.restart_observation, Some(expected_marker));
        if owned {
            assert_eq!(
                recovered.restart_observation.as_ref().unwrap().attempt.as_ref(),
                Some(&recovered.attempt)
            );
        }
        assert_eq!(
            parks::execute(&mut db, &park, decision(Source::Backstop), &adapter).unwrap(),
            View::Receipt(state, recovered)
        );
        assert_eq!(adapter.apply_count(), 1);
    }
}

#[test]
fn gapplan_01_int_journal_v52_fresh_upgrade_and_reopen() {
    let scratch = tempfile::tempdir().unwrap();
    let fresh = History::open_at(&scratch.path().join("fresh")).unwrap();
    let current_version = history::latest_version();
    assert_eq!(schema(&fresh.db().unwrap()), current_version);

    let data = scratch.path().join("upgrade");
    fs::DirBuilder::new().mode(0o700).create(&data).unwrap();
    let seed = scratch.path().join("v51.sqlite3");
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&seed)
        .unwrap();
    let old = Connection::open(&seed).unwrap();
    for migration in &history::migrations()[..51] {
        old.execute_batch(migration).unwrap();
    }
    assert_eq!(schema(&old), 51);
    old.execute(
        "INSERT INTO vault_keychain_retirements(account) VALUES ('fixture-entry')",
        [],
    )
    .unwrap();
    drop(old);
    fs::copy(seed, data.join("workspace.sqlite3")).unwrap();
    for _ in 0..3 {
        let reopened = reopen_journal(&data);
        let db = reopened.db().unwrap();
        assert_eq!(schema(&db), current_version);
        let existing: String = db
            .query_row("SELECT account FROM vault_keychain_retirements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(existing, "fixture-entry");
        for table in ["parks", "park_decisions", "park_executions"] {
            let count: i64 = db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
        }
    }
}

fn schema(db: &Connection) -> usize {
    db.pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap()
}

fn job_writes(db: &Connection, id: &str) -> (i64, i64) {
    db.query_row(
        "SELECT (SELECT count(*) FROM job_completions WHERE job_id=?1),
                (SELECT count(*) FROM job_attempts WHERE job_id=?1
                   AND (result_ref IS NOT NULL OR result_digest IS NOT NULL OR log_ref IS NOT NULL))",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

fn reopen_journal(directory: &Path) -> History {
    const LOCK_BUSY: &str = "Another workspace server may already be using this data directory.";
    // A concurrently spawned child can briefly inherit the lock before exec.
    let deadline = Instant::now() + WAIT;
    loop {
        match History::open_at(directory) {
            Ok(history) => return history,
            Err(error) => {
                if error.to_string() != LOCK_BUSY || Instant::now() >= deadline {
                    panic!(
                        "could not reopen journal at {}: {error}",
                        directory.display()
                    );
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

#[test]
fn gapplan_02_int_exit_and_replay_in_either_order_commit_one_event() {
    use jobs_fixture::{ATTEMPT, OWNER};

    let scratch = tempfile::tempdir().unwrap();
    let h = jobs_fixture::journal(&scratch.path().join("journal"));
    let mut callback = history::connection(h.file()).unwrap();
    let mut poller = history::connection(h.file()).unwrap();
    for callback_first in [true, false] {
        let job = jobs_fixture::submit_fixture(&mut callback, &format!("job-{callback_first}"));
        assert_eq!(jobs_fixture::dispatch(&mut callback, &job), jobs::Dispatch::Recorded);
        assert_eq!(jobs::status(&poller, &job.id).unwrap().unwrap().status, "dispatching");
        assert_eq!(jobs_fixture::dispatch(&mut poller, &job), jobs::Dispatch::AlreadyRecorded);
        assert!(matches!(
            jobs::record_dispatch(&mut poller, &job.id, ATTEMPT, "different-host", "different-lease"),
            Err(jobs::Error::Conflict)
        ));

        let (first, second) = if callback_first {
            (&mut callback, &mut poller)
        } else {
            (&mut poller, &mut callback)
        };
        let report = jobs_fixture::success();
        let event = jobs::finish(first, &job.id, ATTEMPT, &report).unwrap();
        let observed = jobs::status(second, &job.id).unwrap().unwrap();
        assert_eq!(observed.completion.as_ref(), Some(&event));
        assert_eq!(event.owner_bot_id, OWNER);
        assert_eq!(event.exit.verdict, "succeeded");
        assert_eq!(event.exit.result, report.result);
        assert_eq!(event.exit.log_ref, report.log_ref);
        assert_eq!(event.expected_next_action, "review_result");
        assert_eq!(observed.requested_runtime, jobs_fixture::submission().runtime);
        assert_eq!(observed.observed_runtime, report.observed_runtime);
        assert_eq!(observed.observed_cli_version, report.observed_cli_version);
        assert_eq!(jobs::finish(second, &job.id, ATTEMPT, &jobs_fixture::success()).unwrap(), event);
        assert!(matches!(
            jobs::finish(second, &job.id, ATTEMPT, &jobs_fixture::report(jobs::Exit::Exited(1))),
            Err(jobs::Error::Conflict)
        ));
        assert!(!jobs::record_running(second, &job.id, ATTEMPT).unwrap());
        assert_eq!(job_writes(second, &job.id), (1, 1));
        assert_eq!(jobs::status(second, &job.id).unwrap().unwrap().completion, Some(event));
    }
}

#[test]
fn gapplan_02_int_concurrent_finish_callbacks_commit_one_event() {
    use jobs_fixture::ATTEMPT;

    let scratch = tempfile::tempdir().unwrap();
    let h = jobs_fixture::journal(&scratch.path().join("journal"));
    let job = {
        let mut db = h.db().unwrap();
        let job = jobs_fixture::submit_fixture(&mut db, "concurrent-finish");
        assert_eq!(
            jobs_fixture::dispatch(&mut db, &job),
            jobs::Dispatch::Recorded
        );
        job
    };
    let writers = [
        history::connection(h.file()).unwrap(),
        history::connection(h.file()).unwrap(),
    ];
    let start = Barrier::new(writers.len());
    let report = jobs_fixture::success();
    let (first, second) = thread::scope(|scope| {
        let [first, second] = writers.map(|mut db| {
            let (start, id, report) = (&start, &job.id, &report);
            scope.spawn(move || {
                start.wait();
                jobs::finish(&mut db, id, ATTEMPT, report).unwrap()
            })
        });
        (first.join().unwrap(), second.join().unwrap())
    });

    assert_eq!(first, second);
    let db = h.db().unwrap();
    assert_eq!(job_writes(&db, &job.id), (1, 1));
    let status = jobs::status(&db, &job.id).unwrap().unwrap();
    assert_eq!(status.status, "exited");
    assert_eq!(status.completion, Some(first));
}

#[tokio::test]
async fn gapplan_02_int_http_job_status_returns_completion_or_not_found() {
    use axum::http::StatusCode;
    use jobs_fixture::ATTEMPT;

    let scratch = tempfile::tempdir().unwrap();
    let history = jobs_fixture::journal(&scratch.path().join("journal"));
    let (job, event) = {
        let mut db = history.db().unwrap();
        let job = jobs_fixture::submit_fixture(&mut db, "http-status");
        assert_eq!(
            jobs_fixture::dispatch(&mut db, &job),
            jobs::Dispatch::Recorded
        );
        let event = jobs::finish(&mut db, &job.id, ATTEMPT, &jobs_fixture::success()).unwrap();
        (job, event)
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = "a".repeat(64);
    let app = crate::workspace_router(crate::Workspace {
        core: crate::Core(scratch.path().join("core.sock")),
        history,
        worker_core: None,
        fleet_policy: Ok(None),
        parks: crate::parks::Service::default(),
        approvals: Default::default(),
        drafts: Default::default(),
        connected_files: None,
        drive_access: Default::default(),
        drive_files: None,
        github_project: None,
        vault: None,
        slack: None,
        browser_boxes: Default::default(),
        port,
        token: token.clone(),
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let get = |id: &str| {
        client
            .get(format!("http://127.0.0.1:{port}/api/jobs/{id}"))
            .bearer_auth(&token)
            .send()
    };

    let known = get(&job.id).await.unwrap();
    assert_eq!(known.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(&known.bytes().await.unwrap()).unwrap();
    assert_eq!(body["id"], job.id);
    assert_eq!(body["status"], "exited");
    assert_eq!(body["completion"], serde_json::to_value(event).unwrap());
    assert_eq!(
        get("unknown-job").await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    server.abort();
}

#[test]
fn gapplan_02_int_event_insert_failure_rolls_back_terminal_write_and_can_retry() {
    use jobs_fixture::ATTEMPT;

    let scratch = tempfile::tempdir().unwrap();
    let h = jobs_fixture::journal(&scratch.path().join("journal"));
    let mut writer = history::connection(h.file()).unwrap();
    let observer = history::connection(h.file()).unwrap();
    let job = jobs_fixture::submit_fixture(&mut writer, "injected");
    jobs_fixture::dispatch(&mut writer, &job);
    assert!(jobs::record_running(&writer, &job.id, ATTEMPT).unwrap());
    writer.execute_batch(
        "CREATE TEMP TRIGGER fail_job_completion BEFORE INSERT ON job_completions
         BEGIN SELECT RAISE(ABORT, 'injected completion insert failure'); END;",
    ).unwrap();

    assert!(matches!(
        jobs::finish(&mut writer, &job.id, ATTEMPT, &jobs_fixture::success()),
        Err(jobs::Error::Storage(_))
    ));
    let observed = jobs::status(&observer, &job.id).unwrap().unwrap();
    assert_eq!(observed.status, "running");
    assert!(observed.observed_runtime.is_none());
    assert!(observed.observed_cli_version.is_none());
    assert!(observed.completion.is_none());
    assert_eq!(job_writes(&observer, &job.id), (0, 0));

    writer.execute_batch("DROP TRIGGER fail_job_completion").unwrap();
    let event = jobs::finish(&mut writer, &job.id, ATTEMPT, &jobs_fixture::success()).unwrap();
    assert_eq!(jobs::status(&observer, &job.id).unwrap().unwrap().completion, Some(event));
    assert_eq!(job_writes(&observer, &job.id), (1, 1));
}

#[test]
fn gapplan_02_int_killed_between_writes_leaves_no_exit_event_or_result() {
    const JOB_CRASH_ROOT: &str = "SWARMHUB_GAPPLAN_02_CRASH_FIXTURE_ROOT";
    use jobs_fixture::ATTEMPT;

    if let Some(root) = std::env::var_os(JOB_CRASH_ROOT) {
        let root = Path::new(&root);
        let h = reopen_journal(&root.join("journal"));
        let mut db = history::connection(h.file()).unwrap();
        let id: String = db.query_row("SELECT id FROM jobs", [], |r| r.get(0)).unwrap();
        jobs_fixture::finish_after_update(&mut db, &id, || {
            fs::write(root.join("after-update"), b"ready").unwrap();
            let _ = io::stdin().read_exact(&mut [0]);
            panic!("fixture writer must be killed between the two writes");
        }).unwrap();
        panic!("fixture writer returned before it was killed");
    }

    let scratch = tempfile::tempdir().unwrap();
    let directory = scratch.path().join("journal");
    let h = jobs_fixture::journal(&directory);
    let job = jobs_fixture::submit_fixture(&mut h.db().unwrap(), "killed");
    jobs_fixture::dispatch(&mut h.db().unwrap(), &job);
    let reader = history::connection(h.file()).unwrap();
    drop(h);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "fleet_tests::gapplan_02_int_killed_between_writes_leaves_no_exit_event_or_result",
        ])
        .env(JOB_CRASH_ROOT, scratch.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + WAIT;
    let ready = loop {
        if scratch.path().join("after-update").is_file() {
            break true;
        }
        if child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            break false;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let during = jobs::status(&reader, &job.id);
    let during_writes = job_writes(&reader, &job.id);
    let killed = child.kill();
    let exit = child.wait().unwrap();
    assert!(ready, "fixture never reached the point between the two writes");
    killed.unwrap();
    assert_eq!(exit.signal(), Some(libc::SIGKILL));
    let during = during.unwrap().unwrap();
    assert_eq!(during.status, "dispatching");
    assert!(during.completion.is_none());
    assert_eq!(during_writes, (0, 0));
    drop(reader);

    let reopened = reopen_journal(&directory);
    let mut db = reopened.db().unwrap();
    assert_eq!(jobs::status(&db, &job.id).unwrap().unwrap(), during);
    assert_eq!(job_writes(&db, &job.id), (0, 0));
    let event = jobs::finish(&mut db, &job.id, ATTEMPT, &jobs_fixture::success()).unwrap();
    assert_eq!(jobs::status(&db, &job.id).unwrap().unwrap().completion, Some(event));
    assert_eq!(job_writes(&db, &job.id), (1, 1));
}

#[test]
fn gapplan_02_int_unresolved_status_survives_restarts_until_reconciled() {
    use jobs_fixture::{ATTEMPT, OWNER};

    let scratch = tempfile::tempdir().unwrap();
    let directory = scratch.path().join("journal");
    let h = jobs_fixture::journal(&directory);
    let (start, exit) = {
        let mut db = h.db().unwrap();
        let start = jobs_fixture::submit_fixture(&mut db, "lost-start");
        let exit = jobs_fixture::submit_fixture(&mut db, "lost-exit");
        let queued = jobs::status(&db, &start.id).unwrap().unwrap();
        assert_eq!(queued.status, "queued");
        assert!(queued.completion.is_none());
        assert!(matches!(
            jobs::finish(&mut db, &start.id, ATTEMPT, &jobs_fixture::success()),
            Err(jobs::Error::Conflict)
        ));
        jobs_fixture::dispatch(&mut db, &start);
        jobs_fixture::dispatch(&mut db, &exit);
        assert!(jobs::record_running(&db, &exit.id, ATTEMPT).unwrap());
        assert!(jobs::record_unknown(&db, &start.id, ATTEMPT).unwrap());
        assert!(jobs::record_unknown(&db, &exit.id, ATTEMPT).unwrap());
        db.execute("UPDATE bots SET removed_ms=2 WHERE id=?1", [OWNER]).unwrap();
        (start, exit)
    };
    drop(h);

    let reopened = reopen_journal(&directory);
    let event = {
        let mut db = reopened.db().unwrap();
        for (job, reason) in [(&start, "start_unconfirmed"), (&exit, "exit_unconfirmed")] {
            let unresolved = jobs::status(&db, &job.id).unwrap().unwrap();
            assert_eq!(unresolved.status, "unknown");
            assert_eq!(unresolved.exit_reason.as_deref(), Some(reason));
            assert_eq!(unresolved.owner_bot_id, OWNER);
            assert!(unresolved.completion.is_none());
            assert_eq!(job_writes(&db, &job.id), (0, 0));
            assert_eq!(jobs_fixture::dispatch(&mut db, job), jobs::Dispatch::AlreadyRecorded);
        }
        jobs::finish(&mut db, &exit.id, ATTEMPT, &jobs_fixture::success()).unwrap()
    };
    drop(reopened);

    let reopened = reopen_journal(&directory);
    let db = reopened.db().unwrap();
    assert_eq!(jobs::status(&db, &exit.id).unwrap().unwrap().completion, Some(event));
    assert_eq!(job_writes(&db, &exit.id), (1, 1));
    assert_eq!(jobs::status(&db, &start.id).unwrap().unwrap().status, "unknown");
    assert_eq!(job_writes(&db, &start.id), (0, 0));
}

#[test]
fn gapplan_02_int_journal_v53_fresh_upgrade_and_reopen() {
    fn assert_v53_tables(db: &Connection) {
        for table in ["jobs", "job_attempts", "job_completions"] {
            let count: i64 = db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
        }
    }

    let scratch = tempfile::tempdir().unwrap();
    let fresh = History::open_at(&scratch.path().join("fresh")).unwrap();
    assert_eq!(schema(&fresh.db().unwrap()), history::latest_version());
    assert_v53_tables(&fresh.db().unwrap());

    let seed = scratch.path().join("v52.sqlite3");
    let old = Connection::open(&seed).unwrap();
    for migration in &history::migrations()[..52] {
        old.execute_batch(migration).unwrap();
    }
    assert_eq!(schema(&old), 52);
    let park = parks::file(&old, "preexisting-park", &manifest()).unwrap();
    old.execute(
        "INSERT INTO bots (id,name,agent_name,created_ms,updated_ms)
         VALUES ('preexisting-bot','Fixture Bot','fixture-bot',1,1)",
        [],
    ).unwrap();
    drop(old);

    let directory = scratch.path().join("upgrade");
    fs::DirBuilder::new().mode(0o700).create(&directory).unwrap();
    fs::copy(seed, directory.join("workspace.sqlite3")).unwrap();
    fs::set_permissions(
        directory.join("workspace.sqlite3"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    ).unwrap();
    for _ in 0..3 {
        let reopened = reopen_journal(&directory);
        let db = reopened.db().unwrap();
        assert_eq!(schema(&db), history::latest_version());
        assert_v53_tables(&db);
        assert_eq!(parks::status(&db, &park).unwrap(), View::Status(State::Pending));
        let name: String = db.query_row(
            "SELECT name FROM bots WHERE id='preexisting-bot'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(name, "Fixture Bot");
    }
}

mod job_delivery {
    use super::*;
    use crate::{Core, Workspace, bots::{self, Ask, desk}, core::{COMPLETION_SEND, COMPLETION_START}};
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
        sync::Notify,
        task::JoinHandle,
        time::timeout,
    };

    const OWNER: &str = jobs_fixture::OWNER;
    const CRASH_JOURNAL: &str = "SWARMHUB_GAPPLAN_03_CRASH_JOURNAL";
    const CRASH_ACK: &str = "SWARMHUB_GAPPLAN_03_CRASH_ACK";
    const CRASH_TEST: &str =
        "fleet_tests::job_delivery::gapplan_03_int_killed_during_transport_reconciles_and_ack_retry_resumes";
    pub(super) const AUTH: &str = "fixture-workspace-token";
    pub(super) const ORIGIN: &str = "http://localhost:41053";

    #[derive(Default)]
    struct CoreState {
        agents: Vec<Value>,
        machines: Vec<Value>,
        writes: Vec<Value>,
        launches: usize,
        screen: String,
        status_pty: Option<std::fs::File>,
        hold_reply: Option<Arc<Notify>>,
        before_guarded_write: Option<Value>,
        reject_next_send: Option<&'static str>,
        reject_next_kill: Option<&'static str>,
        /// Accept the first paste without observing a start, then change status and refuse the guarded retry.
        unobserved_send: Option<(&'static str, &'static str)>,
        unsupported: bool,
        /// Core can stage files into a terminal (`terminal.put`).
        stages_files: bool,
        reject_next_put: bool,
    }

    pub(super) struct FakeCore {
        state: Arc<Mutex<CoreState>>,
        wrote: Arc<Notify>,
        task: JoinHandle<()>,
    }

    impl Drop for FakeCore {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl FakeCore {
        pub(super) fn start(path: &Path) -> Self {
            let listener = UnixListener::bind(path).unwrap();
            let state = Arc::new(Mutex::new(CoreState { screen: ">".into(), ..Default::default() }));
            let wrote = Arc::new(Notify::new());
            let fake = state.clone();
            let signal = wrote.clone();
            let task = tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let fake = fake.clone();
                    let signal = signal.clone();
                    tokio::spawn(async move {
                        let mut socket = BufReader::new(socket);
                        let mut line = String::new();
                        socket.read_line(&mut line).await.unwrap();
                        let q: Value = serde_json::from_str(&line).unwrap();
                        let (outcome, hold) = fake.lock().unwrap().reply(&q, &signal);
                        if let Some(hold) = hold {
                            hold.notified().await;
                        }
                        let reply = match outcome {
                            Ok(data) => json!({"jsonrpc":"2.0","id":q["id"],"result":data}),
                            Err(kind) => json!({"jsonrpc":"2.0","id":q["id"],"error":{
                                "message":"Fixture rejected the write.","data":{"kind":kind}
                            }}),
                        };
                        let _ = socket.get_mut().write_all(format!("{reply}\n").as_bytes()).await;
                    });
                }
            });
            Self { state, wrote, task }
        }

        pub(super) fn artifact_terminal(&self, screen: &str, pty: std::fs::File) {
            let mut state = self.state.lock().unwrap();
            state.screen = screen.to_owned();
            state.status_pty = Some(pty);
        }

        pub(super) fn screen(&self, screen: &str) {
            self.state.lock().unwrap().screen = screen.to_owned();
        }

        pub(super) fn agents(&self, agents: Vec<Value>) {
            self.state.lock().unwrap().agents = agents;
        }

        pub(super) fn machines(&self, machines: Vec<Value>) {
            self.state.lock().unwrap().machines = machines;
        }

        pub(super) fn writes(&self) -> Vec<Value> {
            self.state.lock().unwrap().writes.clone()
        }

        pub(super) fn reject_next_send(&self, kind: &'static str) {
            self.state.lock().unwrap().reject_next_send = Some(kind);
        }

        pub(super) fn hold_next_send(&self) -> Arc<Notify> {
            let hold = Arc::new(Notify::new());
            self.state.lock().unwrap().hold_reply = Some(hold.clone());
            hold
        }

        pub(super) async fn wait_for_send(&self) {
            self.wrote.notified().await;
        }

        pub(super) fn reject_next_kill(&self, kind: &'static str) {
            self.state.lock().unwrap().reject_next_kill = Some(kind);
        }

        pub(super) fn reject_next_put(&self) {
            self.state.lock().unwrap().reject_next_put = true;
        }

        pub(super) fn stages_files(&self) {
            self.state.lock().unwrap().stages_files = true;
        }
    }

    impl CoreState {
        fn reply(&mut self, q: &Value, wrote: &Notify) -> (Result<Value, &'static str>, Option<Arc<Notify>>) {
            let p = &q["params"];
            let method = q["method"].as_str().unwrap();
            let data = match method {
                "hello" => {
                    let mut methods = vec!["templates.list", "terminal.get", "terminal.list", "terminal.run",
                        "terminal.read", "terminal.send", "terminal.interrupt", "terminal.kill"];
                    if !self.unsupported {
                        methods.extend([COMPLETION_SEND, COMPLETION_START]);
                    }
                    if self.stages_files { methods.push("terminal.put"); }
                    json!({"generation":1,"version":"fixture","core":{"id":"core"},"methods":methods})
                }
                "machine.list" => json!({"machines":self.machines}),
                "terminal.list" => json!({"terminals":self.agents}),
                "terminal.read" => json!({"text":self.screen, "complete":true}),
                "terminal.kill" => {
                    if let Some(kind) = self.reject_next_kill.take() {
                        return (Err(kind), None);
                    }
                    let agent = self.agents.iter_mut().find(|a| a["address"] == p["terminal"]).unwrap();
                    assert!(matches!(agent["status"]["state"].as_str(), Some("idle" | "done")));
                    agent["state"] = json!("finished");
                    self.writes.push(q.clone());
                    agent.clone()
                }
                "terminal.get" => {
                    if let Some(pty) = &mut self.status_pty {
                        let mut bytes = [0; 128];
                        if let Ok(n) = pty.read(&mut bytes) {
                            assert_eq!(&bytes[..n], b"\x1b]7501;state=done\x1b\\");
                            self.agents[0]["status"] = json!({"state":"done"});
                        }
                    }
                    let Some(agent) = self.agents.iter().find(|agent| agent["address"] == p["terminal"]) else {
                        return (Err("not_found"), None);
                    };
                    agent.clone()
                }
                "templates.list" => json!({"templates":[{"name":"fixture","description":"Offline fixture"}]}),
                "terminal.put" => {
                    assert!(self.stages_files);
                    if std::mem::take(&mut self.reject_next_put) {
                        return (Err("blocked"), None);
                    }
                    self.writes.push(p.clone());
                    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, p["data"].as_str().unwrap()).unwrap().len();
                    json!({"path":format!("/staged/{}", p["name"].as_str().unwrap()),"bytes":bytes})
                }
                COMPLETION_START => {
                    assert_eq!(p["core"], "core");
                    assert_eq!(p["argv"], json!(["fixture"]));
                    assert!(p["env"]["SWARMHUB_VAULT_SESSION"].is_null());
                    self.launches += 1;
                    let agent = terminal(
                        p["name"].as_str().unwrap(),
                        p["labels"]["swarmhub.launch"].as_str().unwrap(),
                        "t9", 100 + self.launches as u64, "idle",
                    );
                    self.agents.push(agent.clone());
                    agent
                }
                COMPLETION_SEND | "terminal.send" => {
                    if let Some(kind) = self.reject_next_send.take() {
                        wrote.notify_one();
                        return (Err(kind), self.hold_reply.take());
                    }
                    if method == COMPLETION_SEND && let Some(status) = self.before_guarded_write.take() {
                        self.agents[0]["status"] = status;
                    }
                    let Some(agent) = self.agents.iter_mut().find(|agent| agent["address"] == p["terminal"]) else {
                        return (Err("status_mismatch"), None);
                    };
                    if method == "terminal.send" && let Some((state, refusal)) = self.unobserved_send {
                        if p["if"] == "idle" {
                            self.unobserved_send = None;
                            agent["status"]["state"] = json!(state);
                            return (Err(refusal), None);
                        }
                        assert!(p["if"].is_null());
                        self.writes.push(p.clone());
                        return (Ok(json!({"status":"idle","started":false,"turn":agent["turn"]})), None);
                    }
                    if method == COMPLETION_SEND && (p["core"] != "core"
                        || p["created_ms"] != agent["created_ms"]
                        || p["launch"] != agent["labels"]["swarmhub.launch"]
                        || p["turn"] != agent["turn"]
                        || !matches!(agent["status"]["state"].as_str(), Some("idle" | "done")))
                    {
                        return (Err("status_mismatch"), None);
                    }
                    if agent["status"]["state"] == "blocked" { return (Err("blocked"), None); }
                    agent["status"] = json!({"state":"working"});
                    self.writes.push(p.clone());
                    wrote.notify_one();
                    return (Ok(json!({"status":"working","started":true})), self.hold_reply.take());
                }
                // A program start the fixture does not run (`POST /api/agents`).
                "terminal.run" => return (Err("unsupported"), None),
                _ => panic!("unexpected fixture Core method {method}"),
            };
            (Ok(data), None)
        }
    }

    pub(super) fn workspace(root: &Path, history: History) -> Workspace {
        Workspace {
            core: Core(root.join("core.sock")),
            history,
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 41053,
            token: AUTH.into(),
        }
    }

    pub(super) struct TestApi {
        pub(super) client: reqwest::Client,
        task: JoinHandle<()>,
    }

    impl Drop for TestApi {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl TestApi {
        pub(super) fn start(root: &Path, w: &Workspace) -> Self {
            let path = root.join("api.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let app = crate::workspace_router(w.clone());
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = reqwest::Client::builder().unix_socket(path).timeout(WAIT).build().unwrap();
            Self { client, task }
        }

        pub(super) async fn status(&self, path: &str) -> Value {
            let response = self.client.get(format!("{ORIGIN}{path}")).bearer_auth(AUTH)
                .send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
        }

        async fn webhook(&self, routine: i64, sentinel: &str, key: &str, body: &Value) -> u64 {
            let response = self.client.post(format!("{ORIGIN}/hooks/routines/{routine}"))
                .bearer_auth(sentinel).header("Idempotency-Key", key)
                .header("content-type", "application/json").body(body.to_string()).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let value: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            value["id"].as_u64().unwrap()
        }
    }

    pub(super) fn terminal(name: &str, key: &str, address: &str, created: u64, status: &str) -> Value {
        json!({
            "address":address,"created_ms":created,"name":name,"state":"live","template":"fixture",
            "status":{"state":status},"turn":0,
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        })
    }

    pub(super) fn session(history: &History, bot: &str, address: &str, created: u64, status: &str) -> Value {
        let name = bots::one(&history.db().unwrap(), bot).unwrap().unwrap().agent_name;
        let (launch, key) = history.start_launch("core", &name, "Fixture first task", None, "{}", "")
            .unwrap().unwrap();
        let agent = terminal(&name, &key, address, created, status);
        history.finish(launch, history::State::Sent, None,
            Some(&serde_json::from_value(agent.clone()).unwrap())).unwrap();
        agent
    }

    fn new_job(db: &mut Connection, key: &str, report: &jobs::Report) -> String {
        let job = jobs_fixture::submit_fixture(db, key);
        assert_eq!(jobs_fixture::dispatch(db, &job), jobs::Dispatch::Recorded);
        jobs::finish(db, &job.id, jobs_fixture::ATTEMPT, report).unwrap();
        job.id
    }

    fn event_id(job: &str) -> String {
        format!("{job}:{}", jobs_fixture::ATTEMPT)
    }

    fn new_fixture() -> (tempfile::TempDir, Workspace, FakeCore) {
        let temp = tempfile::tempdir().unwrap();
        let history = jobs_fixture::journal(&temp.path().join("journal"));
        let w = workspace(temp.path(), history);
        let core = FakeCore::start(&w.core.0);
        (temp, w, core)
    }

    fn state(history: &History, job: &str) -> (String, Option<String>) {
        history.db().unwrap().query_row(
            "SELECT state,blocker FROM job_deliveries WHERE job_id=?1", [job],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap()
    }

    fn ready(history: &History) {
        history.db().unwrap().execute(
            "UPDATE job_deliveries SET retry_ms=0 WHERE state!='acknowledged'", [],
        ).unwrap();
    }

    async fn finish_drain(tasks: Vec<JoinHandle<()>>) {
        for task in tasks {
            timeout(WAIT, task).await.unwrap().unwrap();
        }
    }

    pub(super) async fn drain(w: &Workspace) {
        finish_drain(desk::drain(w)).await;
    }

    async fn command(w: &Workspace, agent: &Value, ask: Ask) -> Result<String, String> {
        let key = agent["labels"]["swarmhub.launch"].as_str().unwrap();
        bots::answer(w, Ok("core".into()), key, ask).await
    }

    fn queue_outcome(db: &Connection, bot: &str, text: &str, created: i64) -> i64 {
        db.query_row("INSERT INTO bot_outbox(bot,cause,text,created_ms,give_up_ms)
            VALUES(?1,'outcome',?2,?3,?3+600000) RETURNING id",
            rusqlite::params![bot,text,created], |r| r.get(0)).unwrap()
    }

    /// A background outcome tied to a piece of work: it waits like any other, but is never merged into the turn
    /// of the outcome ahead of it, so it keeps a delivery window of its own.
    fn queue_unmerged(db: &Connection, bot: &str, text: &str, created: i64) -> i64 {
        db.query_row("INSERT INTO bot_outbox(bot,cause,text,work,created_ms,give_up_ms)
            VALUES(?1,'outcome',?2,1,?3,?3+600000) RETURNING id",
            rusqlite::params![bot,text,created], |r| r.get(0)).unwrap()
    }

    async fn observe(w: &Workspace) {
        desk::observe_turns(w, &mut Default::default()).await.unwrap();
    }

    #[tokio::test]
    async fn busy_fifo_head_wakes_first_and_other_targets_drain() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let other = "other-bot";
        bots::register(&db, &bots::Registration {
            id: other.into(), name: Some(other.into()), ..Default::default()
        }, 1).unwrap().unwrap();
        let mut agent = session(&w.history, OWNER, "t1", 1, "working");
        let independent = session(&w.history, other, "t2", 2, "idle");
        core.agents(vec![agent.clone(), independent.clone()]);
        let created = history::now();
        let head = queue_outcome(&db, OWNER, "older outcome", created);
        observe(&w).await;
        assert!(db.query_row("SELECT retry_after_ms FROM bot_outbox WHERE id=?", [head],
            |r| r.get::<_, i64>(0)).unwrap() > history::now());
        queue_outcome(&db, OWNER, "newer outcome", created + 1);
        queue_outcome(&db, other, "independent outcome", created + 1);
        // Even a ready agent cannot take the newer row while its head is backing off.
        agent["status"]["state"] = json!("done");
        core.agents(vec![agent, independent]);
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);
        assert!(core.writes()[0]["text"].as_str().unwrap().contains("independent outcome"));
        observe(&w).await;
        assert_eq!(db.query_row("SELECT retry_after_ms FROM bot_outbox WHERE id=?", [head],
            |r| r.get::<_,i64>(0)).unwrap(), 0);
        drain(&w).await;
        assert_eq!(core.writes().len(), 2);
        // Both outcomes waited for the same agent: they are one turn, the head first.
        let text = core.writes()[1]["text"].as_str().unwrap().to_owned();
        assert!(text.find("older outcome").unwrap() < text.find("newer outcome").unwrap(), "{text}");
        let mut agents = core.state.lock().unwrap().agents.clone();
        agents[0]["status"]["state"] = json!("idle");
        core.agents(agents);
        drain(&w).await;
        assert_eq!(core.writes().len(), 2, "nothing is typed twice");
    }

    #[tokio::test]
    async fn busy_outcome_delivers_after_ten_minutes_and_expires_at_thirty() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let mut agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent.clone()]);
        let created = history::now();
        let head = queue_outcome(&db, OWNER, "long turn", created);
        let tail = queue_unmerged(&db, OWNER, "next turn", created + 1);
        observe(&w).await;
        // Move the persisted timestamps back together to simulate a 19-minute turn.
        db.execute("UPDATE bot_outbox SET created_ms=created_ms-1140000,give_up_ms=give_up_ms-1140000", []).unwrap();
        db.execute("UPDATE bot_outbox_busy SET original_deadline_ms=original_deadline_ms-1140000", []).unwrap();
        let unavailable = w.core.0.with_extension("unavailable");
        fs::rename(&w.core.0, &unavailable).unwrap();
        observe(&w).await; // One inconclusive poll after a live observation.
        fs::rename(unavailable, &w.core.0).unwrap();
        assert_eq!(bots::write(&w.history, bots::rules::give_up).unwrap(), 0);
        agent["status"]["state"] = json!("blocked");
        core.agents(vec![agent.clone()]);
        observe(&w).await; // A reachable prompt retains the previously earned window.
        assert_eq!(bots::write(&w.history, bots::rules::give_up).unwrap(), 0);
        agent["status"]["state"] = json!("idle");
        core.agents(vec![agent]);
        observe(&w).await;
        for refusal in ["status_mismatch", "blocked"] {
            core.state.lock().unwrap().reject_next_send = Some(refusal);
            drain(&w).await;
            assert!(core.writes().is_empty());
            assert_eq!(bots::write(&w.history, bots::rules::give_up).unwrap(), 0);
            observe(&w).await; // An unchanged idle snapshot does not cancel the retry.
            let retry: i64 = db.query_row("SELECT retry_after_ms FROM bot_outbox WHERE id=?",
                [head], |r| r.get(0)).unwrap();
            assert!(retry > history::now());
            db.execute("UPDATE bot_outbox SET retry_after_ms=0 WHERE id=?", [head]).unwrap();
        }
        drain(&w).await;
        assert_eq!(db.query_row("SELECT state FROM bot_outbox WHERE id=?", [head], |r| r.get::<_, String>(0)).unwrap(), "typed");
        observe(&w).await; // Core began the next turn when it accepted the head.
        let deadline: i64 = db.query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?", [tail], |r| r.get(0)).unwrap();
        assert_eq!(deadline, created + 1 - 1140000 + 30 * 60 * 1000);
        let settings = bots::Settings::default();
        assert_eq!(bots::testing::at(&w.history, deadline - 1, &settings, bots::rules::give_up), 0);
        assert_eq!(bots::testing::at(&w.history, deadline, &settings, bots::rules::give_up), 1);
        // A result is not dropped when its window ends busy: it waits for the next turn or idle moment.
        let state: String = db.query_row("SELECT state FROM bot_outbox WHERE id=?", [tail], |r| r.get(0)).unwrap();
        assert_eq!(state, "deferred");
        let notices: i64 = db.query_row("SELECT count(*) FROM bot_history WHERE code='undelivered'", [], |r| r.get(0)).unwrap();
        assert_eq!(notices, 0);
    }

    /// A one-off check-in of `OWNER` that came due now, 20 minutes into its agent's turn: its outbox row.
    fn checkin_due(w: &Workspace, db: &Connection) -> i64 {
        checkin_due_in_turn(w, db, 1_200_000)
    }

    /// The same, `turn_ms` into its agent's turn.
    fn checkin_due_in_turn(w: &Workspace, db: &Connection, turn_ms: i64) -> i64 {
        db.execute("UPDATE journal SET at_ms=at_ms-?1", [turn_ms]).unwrap();
        let (set, now) = (bots::Settings::default(), history::now());
        let bot = bots::one(db, OWNER).unwrap().unwrap();
        bots::testing::at(&w.history, now - 120_000, &set, |ctx| {
            bots::plans::plan(ctx, &bot, &bots::plans::When::In { seconds: 60 }, "Check the deploy.", "bot")
        })
        .unwrap();
        assert_eq!(bots::testing::at(&w.history, now, &set, bots::plans::fire_due), 1);
        db.query_row("SELECT id FROM bot_outbox WHERE cause='checkin'", [], |r| r.get(0)).unwrap()
    }

    /// Moves the check-in and its deliveries back in time, as if `minutes` went by.
    fn minutes_pass(db: &Connection, minutes: i64) {
        let ms = minutes * 60_000;
        db.execute("UPDATE bot_outbox SET created_ms=created_ms-?1,give_up_ms=give_up_ms-?1", [ms]).unwrap();
        db.execute("UPDATE bot_checkins SET last_fired_ms=last_fired_ms-?1", [ms]).unwrap();
    }

    /// Runs the clocks that end a check-in: how many deliveries were given up and how many got no answer.
    fn checkin_clocks(w: &Workspace) -> (usize, usize) {
        (
            bots::write(&w.history, bots::rules::give_up).unwrap(),
            bots::write(&w.history, bots::plans::unanswered).unwrap(),
        )
    }

    /// What the person and the main bot were told about check-ins that got no answer.
    fn checkin_alarms(db: &Connection) -> (i64, i64) {
        db.query_row(
            "SELECT (SELECT count(*) FROM bot_history WHERE code='checkin_unanswered'),
                    (SELECT count(*) FROM bot_flags WHERE kind='checkin')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    /// Two check-ins of a bot in the middle of a long turn were reported after 20 minutes as "got no answer, also
    /// on a second try", while the bot worked and replied all along. They wait for the end of the turn.
    #[tokio::test]
    async fn a_checkin_waits_out_a_long_turn_that_gets_on_and_is_typed_when_it_ends() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let mut agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent.clone()]);
        let row = checkin_due(&w, &db);
        for doing in ["Reading the queue", "Running the tests", "Editing the parser", "Writing the summary"] {
            core.screen(doing);
            observe(&w).await;
            drain(&w).await;
            minutes_pass(&db, 9);
            assert_eq!(checkin_clocks(&w), (0, 0), "{doing}");
        }
        assert!(core.writes().is_empty(), "nothing is typed into the running turn");

        core.screen(">");
        agent["status"]["state"] = json!("idle");
        core.agents(vec![agent]);
        observe(&w).await;
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);
        let text = core.writes()[0]["text"].as_str().unwrap().to_owned();
        assert!(text.contains("Check the deploy.") && !text.contains("Second try"), "{text}");
        let state: String = db.query_row("SELECT state FROM bot_outbox WHERE id=?", [row], |r| r.get(0)).unwrap();
        assert_eq!(state, "typed");
        assert_eq!(checkin_clocks(&w), (0, 0));
        assert_eq!(checkin_alarms(&db), (0, 0));
    }

    /// #todo-7970: a check-in that came due 19 seconds into a turn moved back by minutes, while the turn ended soon
    /// after and the bot sat idle. It is typed at the first look at the idle agent.
    #[tokio::test]
    async fn a_one_off_checkin_due_early_in_a_turn_is_typed_as_soon_as_it_ends() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let mut agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent.clone()]);
        let row = checkin_due_in_turn(&w, &db, 19_000);
        core.screen("Answering the question");
        observe(&w).await;
        drain(&w).await;
        assert!(core.writes().is_empty(), "nothing is typed into the running turn");

        core.screen(">");
        agent["status"]["state"] = json!("idle");
        core.agents(vec![agent]);
        observe(&w).await;
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);
        assert!(core.writes()[0]["text"].as_str().unwrap().contains("Check the deploy."));
        let state: String = db.query_row("SELECT state FROM bot_outbox WHERE id=?", [row], |r| r.get(0)).unwrap();
        assert_eq!(state, "typed");
    }

    /// An agent that says it works while only its spinner and timer move is stuck: two delivery windows after the
    /// check-in came due, the person and the main bot are told, as for one that cannot be reached.
    #[tokio::test]
    async fn a_checkin_of_an_agent_that_hangs_in_its_turn_is_still_reported_as_not_delivered() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        core.agents(vec![session(&w.history, OWNER, "t1", 1, "working")]);
        core.screen("⠋ Thinking (1200s · 3.1k tokens)");
        checkin_due(&w, &db);
        for (told, screen) in [(0, "⠙ Thinking (1740s · 3.1k tokens)"), (1, "⠹ Thinking (2340s · 3.1k tokens)")] {
            observe(&w).await;
            drain(&w).await;
            minutes_pass(&db, 9);
            assert_eq!(checkin_clocks(&w), (0, 0));
            core.screen(screen);
            observe(&w).await;
            minutes_pass(&db, 1);
            assert_eq!(checkin_clocks(&w), (1, 1));
            assert_eq!(checkin_alarms(&db), (told, told), "the first miss is tried once more");
        }
        assert!(core.writes().is_empty());
        let outcome: String = db.query_row("SELECT last_outcome FROM bot_checkins", [], |r| r.get(0)).unwrap();
        assert_eq!(outcome, "not_delivered");
        let line: String = db
            .query_row("SELECT text FROM bot_history WHERE code='checkin_unanswered'", [], |r| r.get(0))
            .unwrap();
        assert!(line.contains("did not reach") && line.contains("also on a second try"), "{line}");
    }

    /// A turn that SwarmHub started takes other bots' messages while it runs, but not a check-in: its time to answer
    /// would run while the bot is still busy with something else.
    #[tokio::test]
    async fn a_checkin_is_not_typed_into_a_running_background_turn() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let mut agent = session(&w.history, OWNER, "t1", 1, "idle");
        core.agents(vec![agent.clone()]);
        queue_outcome(&db, OWNER, "helper result", history::now());
        drain(&w).await;
        assert_eq!(core.writes().len(), 1, "the helper's result starts a turn");
        checkin_due(&w, &db);
        observe(&w).await;
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);
        agent["status"]["state"] = json!("done");
        core.agents(vec![agent]);
        observe(&w).await;
        drain(&w).await;
        assert_eq!(core.writes().len(), 2);
        assert!(core.writes()[1]["text"].as_str().unwrap().contains("Check the deploy."));
    }

    /// RunStage, 4 Dec: two helper results "could not be typed into its agent" because it stayed busy for the
    /// whole 30-minute window. A result is never dropped for that: it waits as a quiet note for the bot's next turn
    /// or its next idle moment, and only a week later is it given up, with a note in the bot's chat.
    #[tokio::test]
    async fn busy_result_waits_for_the_next_turn_or_idle_moment_and_expires_after_seven_days() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let settings = bots::Settings::default();
        let mut agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent.clone()]);
        let created = history::now();
        let result = queue_outcome(&db, OWNER, "helper result", created);
        observe(&w).await;
        let deadline: i64 = db.query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?", [result], |r| r.get(0)).unwrap();
        assert_eq!(deadline, created + 30 * 60_000);
        bots::testing::at(&w.history, deadline, &settings, bots::rules::give_up);
        let state = |id: i64| -> String {
            db.query_row("SELECT state FROM bot_outbox WHERE id=?", [id], |r| r.get(0)).unwrap()
        };
        assert_eq!(state(result), "deferred");
        let notices: i64 = db.query_row("SELECT count(*) FROM bot_history WHERE code='undelivered'", [], |r| r.get(0)).unwrap();
        assert_eq!(notices, 0);
        // It rides with the bot's next turn, like a quiet tell. While that turn is being typed, the agent going
        // idle does not also release it to go alone: it would be typed twice.
        let riding = desk::take_deferred(&db, OWNER).unwrap();
        assert_eq!(riding.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [result]);
        agent["status"]["state"] = json!("done");
        core.agents(vec![agent.clone()]);
        observe(&w).await;
        assert_eq!(state(result), "deferred");
        // That turn never went out (its claim is stale): at the agent's next idle moment the result is typed on
        // its own, with one busy window of its own.
        db.execute("UPDATE bot_state SET value='0' WHERE key='riding:'||?1", [result]).unwrap();
        let released = history::now();
        observe(&w).await;
        assert_eq!(state(result), "pending");
        let window: i64 = db.query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?", [result], |r| r.get(0)).unwrap();
        assert!((released + 30 * 60_000..=history::now() + 30 * 60_000).contains(&window), "{window}");
        drain(&w).await;
        assert_eq!(state(result), "typed");
        assert!(core.writes()[0]["text"].as_str().unwrap().contains("helper result"));

        // A result whose agent is busy every time it could be typed is given up after seven days, and the bot's
        // chat says so.
        let later = history::now();
        let stuck = queue_outcome(&db, OWNER, "second result", later);
        agent["status"]["state"] = json!("working");
        core.agents(vec![agent.clone()]);
        observe(&w).await;
        bots::testing::at(&w.history, later + 30 * 60_000, &settings, bots::rules::give_up);
        assert_eq!(state(stuck), "deferred");
        // A held result does not go alone after the 6 hours a quiet tell waits: it waits for a turn or an idle
        // moment, and never holds a busy row in front of the bot's newer messages.
        db.execute("UPDATE bot_outbox SET created_ms=created_ms-7*3600000 WHERE id=?", [stuck]).unwrap();
        drain(&w).await;
        assert_eq!(state(stuck), "deferred");
        db.execute("UPDATE bot_outbox SET created_ms=created_ms+7*3600000 WHERE id=?", [stuck]).unwrap();
        let busy: i64 = db.query_row("SELECT count(*) FROM bot_outbox_busy WHERE outbox=?", [stuck], |r| r.get(0)).unwrap();
        assert_eq!(busy, 0);
        // Released at an idle moment, it goes back to waiting as soon as the agent is busy again.
        agent["status"]["state"] = json!("done");
        core.agents(vec![agent.clone()]);
        observe(&w).await;
        assert_eq!(state(stuck), "pending");
        agent["status"]["state"] = json!("working");
        core.agents(vec![agent.clone()]);
        observe(&w).await;
        assert_eq!(state(stuck), "deferred");
        bots::testing::at(&w.history, later + 7 * 24 * 3_600_000 - 1, &settings, bots::rules::give_up);
        assert_eq!(state(stuck), "deferred");
        // Released again, it still ends with its week: its delivery window never runs past it.
        agent["status"]["state"] = json!("done");
        core.agents(vec![agent.clone()]);
        observe(&w).await;
        assert_eq!(state(stuck), "pending");
        let window: i64 = db.query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?", [stuck], |r| r.get(0)).unwrap();
        assert!(window <= later + 7 * 24 * 3_600_000, "{window}");
        bots::testing::at(&w.history, later + 7 * 24 * 3_600_000, &settings, bots::rules::give_up);
        assert_eq!(state(stuck), "failed");
        let detail: String = db.query_row("SELECT detail FROM bot_outbox WHERE id=?", [stuck], |r| r.get(0)).unwrap();
        assert!(detail.contains("its agent was busy every time for 7 days"), "{detail}");
        let notices: i64 = db.query_row("SELECT count(*) FROM bot_history WHERE code='undelivered'", [], |r| r.get(0)).unwrap();
        assert_eq!(notices, 0, "background outcome expiry should not flood chat");
    }

    /// Swarm Efficiency, 3 Dec (t181, turns 29 and 30): Antigravity CLI left its "Approve plan" status after a turn
    /// that edited a plan artifact, while it sat idle at its prompt. Every result for the bot waited behind a prompt
    /// nobody could answer, and the person's "unblock" could not reach it. Since 0.8.151 (6bccc83e) the workspace
    /// clears that stale status itself; this keeps the bot's own deliveries on that path.
    #[tokio::test]
    async fn a_result_reaches_an_antigravity_agent_left_at_an_approve_plan_footer() {
        use std::{ffi::CStr, fs::File, os::fd::FromRawFd};
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let mut agent = session(&w.history, OWNER, "t1", 1, "blocked");
        agent["status"] = json!({"state":"blocked","app":"antigravity","kind":"permission","msg":"Approve plan"});
        core.agents(vec![agent.clone()]);
        let (mut master, mut slave) = (-1, -1);
        let mut name = [0 as libc::c_char; 256];
        assert_eq!(
            unsafe { libc::openpty(&mut master, &mut slave, name.as_mut_ptr(), std::ptr::null_mut(), std::ptr::null_mut()) },
            0
        );
        let master_file = unsafe { File::from_raw_fd(master) };
        let _slave_file = unsafe { File::from_raw_fd(slave) };
        assert_eq!(unsafe { libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK) }, 0);
        let path = unsafe { CStr::from_ptr(name.as_ptr()) }.to_str().unwrap();
        let key = agent["labels"]["swarmhub.launch"].as_str().unwrap();
        db.execute(
            "INSERT INTO antigravity_terminals SELECT id,? FROM journal WHERE launch_key=?",
            rusqlite::params![path, key],
        )
        .unwrap();
        core.artifact_terminal("Updated learning_proposal.md\n1 artifact · /artifact to review\n> ", master_file);
        let result = queue_outcome(&db, OWNER, "Layer 1 approved", history::now());
        drain(&w).await;
        assert_eq!(core.writes().len(), 1, "the result is typed once the stale prompt is cleared");
        assert!(core.writes()[0]["text"].as_str().unwrap().contains("Layer 1 approved"));
        let state: String = db.query_row("SELECT state FROM bot_outbox WHERE id=?", [result], |r| r.get(0)).unwrap();
        assert_eq!(state, "typed");
    }

    #[tokio::test]
    async fn busy_after_long_sleep_keeps_wake_window() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let bot = bots::one(&db, OWNER).unwrap().unwrap();
        let wake = history::now();
        let created = wake - 45 * 60_000;
        let settings = bots::Settings::default();
        bots::testing::set_sleeping(&db, &bot, true, created).unwrap();
        let head = queue_outcome(&db, OWNER, "older sleeping outcome", created);
        let tail = queue_unmerged(&db, OWNER, "newer sleeping outcome", created + 1);
        assert_eq!(bots::testing::at(&w.history, wake - 1, &settings, bots::rules::give_up), 0);

        let mut agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent.clone()]);
        bots::testing::set_sleeping(&db, &bot, false, wake).unwrap();
        observe(&w).await;
        let deadline = wake + 10 * 60_000;
        for id in [head, tail] {
            let held: i64 = db.query_row("SELECT give_up_ms FROM bot_outbox o
                JOIN bot_outbox_busy b ON b.outbox=o.id WHERE o.id=? AND b.reason='working'",
                [id], |r| r.get(0)).unwrap();
            assert_eq!(held, deadline);
        }
        assert_eq!(bots::write(&w.history, bots::rules::give_up).unwrap(), 0);
        agent["status"]["state"] = json!("done");
        core.agents(vec![agent]);
        observe(&w).await;
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);
        assert!(core.writes()[0]["text"].as_str().unwrap().contains("older sleeping outcome"));

        observe(&w).await; // The head started a new turn, so the tail waits again.
        assert_eq!(bots::testing::at(&w.history, deadline - 1, &settings, bots::rules::give_up), 0);
        assert_eq!(bots::testing::at(&w.history, deadline, &settings, bots::rules::give_up), 1);
        let state: String = db.query_row("SELECT state FROM bot_outbox WHERE id=?", [tail], |r| r.get(0)).unwrap();
        assert_eq!(state, "deferred", "a busy result waits for the next turn instead of being dropped");
    }

    #[tokio::test]
    async fn busy_at_minute_35_keeps_custom_hour_deadline() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let settings = bots::Settings { deliver_seconds: 3600, ..Default::default() };
        let created = history::now() - 35 * 60_000;
        let id = bots::testing::at(&w.history, created, &settings, |ctx| {
            bots::rules::post(ctx, bots::rules::Post {
                bot: OWNER, cause: "outcome", text: "custom window", ..Default::default()
            })
        });
        observe(&w).await; // Offline before the first busy observation.
        core.agents(vec![session(&w.history, OWNER, "t1", 1, "working")]);
        observe(&w).await;
        let held: i64 = db.query_row("SELECT give_up_ms FROM bot_outbox o
            JOIN bot_outbox_busy b ON b.outbox=o.id WHERE o.id=? AND b.reason='working'",
            [id], |r| r.get(0)).unwrap();
        let deadline = created + 60 * 60_000;
        assert_eq!(held, deadline);
        assert_eq!(bots::testing::at(&w.history, deadline - 1, &settings, bots::rules::give_up), 0);
        assert_eq!(bots::testing::at(&w.history, deadline, &settings, bots::rules::give_up), 1);
        let state: String = db.query_row("SELECT state FROM bot_outbox WHERE id=?", [id], |r| r.get(0)).unwrap();
        assert_eq!(state, "deferred", "a busy result waits for the next turn instead of being dropped");
    }

    #[tokio::test]
    async fn offline_outcome_keeps_transport_backoff_and_ten_minute_notice() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent.clone()]);
        let created = history::now();
        let head = queue_outcome(&db, OWNER, "previously busy", created);
        observe(&w).await;
        core.agents(vec![]); // Lost the live launch. Its old busy observation is stale.
        observe(&w).await;
        let fresh = queue_outcome(&db, OWNER, "always offline", created + 1);
        drop(core);
        db.execute("UPDATE bot_outbox SET retry_after_ms=0 WHERE id=?", [head]).unwrap();
        drain(&w).await;
        let retry = || db.query_row("SELECT retry_after_ms FROM bot_outbox WHERE id=?", [head], |r| r.get::<_, i64>(0)).unwrap();
        let backoff = retry();
        assert!(backoff > history::now());
        fs::remove_file(&w.core.0).unwrap();
        let core = FakeCore::start(&w.core.0);
        let mut idle = agent;
        idle["status"]["state"] = json!("idle");
        core.agents(vec![idle]);
        observe(&w).await;
        drain(&w).await;
        assert_eq!(retry(), backoff);
        assert!(core.writes().is_empty());
        let settings = bots::Settings::default();
        assert_eq!(bots::testing::at(&w.history, created + 599_999, &settings, bots::rules::give_up), 0);
        assert_eq!(bots::testing::at(&w.history, created + 600_000, &settings, bots::rules::give_up), 1);
        assert_eq!(bots::testing::at(&w.history, created + 600_001, &settings, bots::rules::give_up), 1);
        for id in [head, fresh] {
            let why: String = db.query_row("SELECT detail FROM bot_outbox WHERE id=?", [id], |r| r.get(0)).unwrap();
            assert_eq!(why, "its agent could not be reached within 10 minutes.");
        }
        let count: i64 = db.query_row("SELECT count(*) FROM bot_history WHERE code='undelivered'
            AND text LIKE '%its agent could not be reached within 10 minutes.%'", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0, "background outcome expiry should not flood chat with undelivered notices");
    }

    #[tokio::test]
    async fn busy_outcomes_survive_replaced_session_and_offline_tick() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let bot = bots::one(&db, OWNER).unwrap().unwrap();
        let agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent]);
        let created = history::now();
        let first = queue_outcome(&db, OWNER, "helper follow-up 1", created);
        let second = queue_outcome(&db, OWNER, "helper follow-up 2", created + 1);
        observe(&w).await;
        // Simulate a 20-minute busy turn so original_deadline_ms (+10m) is already in the past.
        db.execute("UPDATE bot_outbox SET created_ms=created_ms-1200000,give_up_ms=give_up_ms-1200000", []).unwrap();
        db.execute("UPDATE bot_outbox_busy SET original_deadline_ms=original_deadline_ms-1200000", []).unwrap();

        // Context rotation / idle reaper ends the old session and calls replaced_session.
        let replaced_at = history::now();
        desk::replaced_session(&w, &bot);
        for id in [first, second] {
            let (state, give_up, retry): (String, i64, i64) = db.query_row(
                "SELECT state, give_up_ms, retry_after_ms FROM bot_outbox WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).unwrap();
            assert_eq!(state, "pending");
            assert_eq!(retry, 0);
            assert!(give_up >= replaced_at + 10 * 60_000, "expected fresh window, got {give_up}");
            let busy: i64 = db.query_row("SELECT count(*) FROM bot_outbox_busy WHERE outbox=?", [id], |r| r.get(0)).unwrap();
            assert_eq!(busy, 0);
        }

        // Next tick sees the ended session as Turn::Offline, followed by rules::give_up.
        core.agents(vec![]);
        observe(&w).await;
        assert_eq!(bots::write(&w.history, bots::rules::give_up).unwrap(), 0);
        for id in [first, second] {
            let (state, give_up): (String, i64) = db.query_row(
                "SELECT state, give_up_ms FROM bot_outbox WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap();
            assert_eq!(state, "pending");
            assert!(give_up >= replaced_at + 10 * 60_000);
        }
        let notices: i64 = db.query_row("SELECT count(*) FROM bot_history WHERE code='undelivered'", [], |r| r.get(0)).unwrap();
        assert_eq!(notices, 0);
    }

    #[tokio::test]
    async fn offline_after_long_busy_turn_preserves_fresh_window_for_outcomes() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent]);
        let created = history::now();
        let outcome = queue_outcome(&db, OWNER, "helper result after long turn", created);
        observe(&w).await;
        // Shift timestamps back 20 minutes so original_deadline_ms is already in the past.
        db.execute("UPDATE bot_outbox SET created_ms=created_ms-1200000,give_up_ms=give_up_ms-1200000", []).unwrap();
        db.execute("UPDATE bot_outbox_busy SET original_deadline_ms=original_deadline_ms-1200000", []).unwrap();

        // Session disappears (Turn::Offline) without replaced_session.
        let offline_at = history::now();
        core.agents(vec![]);
        observe(&w).await;
        assert_eq!(bots::write(&w.history, bots::rules::give_up).unwrap(), 0);
        let (state, give_up): (String, i64) = db.query_row(
            "SELECT state, give_up_ms FROM bot_outbox WHERE id=?",
            [outcome],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(state, "pending");
        assert!(give_up >= offline_at + 10 * 60_000, "expected fresh wake window, got {give_up}");
        let busy: i64 = db.query_row("SELECT count(*) FROM bot_outbox_busy WHERE outbox=?", [outcome], |r| r.get(0)).unwrap();
        assert_eq!(busy, 0);
        let notices: i64 = db.query_row("SELECT count(*) FROM bot_history WHERE code='undelivered'", [], |r| r.get(0)).unwrap();
        assert_eq!(notices, 0);
    }

    #[tokio::test]
    async fn multiple_untyped_background_outcomes_do_not_flood_chat() {
        let (_temp, w, _core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let created = history::now();
        let ids: Vec<i64> = (0..5)
            .map(|i| queue_outcome(&db, OWNER, &format!("helper outcome #{i}"), created + i))
            .collect();
        bots::write(&w.history, |ctx| {
            for &id in &ids {
                bots::rules::untyped(ctx, id, "its agent could not be reached within 10 minutes.")?;
            }
            Ok(())
        })
        .unwrap();
        for id in ids {
            let (state, detail, receipt): (String, String, Option<String>) = db.query_row(
                "SELECT state, detail, delivery_receipt FROM bot_outbox WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).unwrap();
            assert_eq!(state, "failed");
            assert_eq!(detail, "its agent could not be reached within 10 minutes.");
            assert!(matches!(receipt.as_deref(), Some("unsent" | "expired")), "{receipt:?}");
        }
        let notices: i64 = db.query_row(
            "SELECT count(*) FROM bot_history WHERE code='undelivered' AND text LIKE '%could not be typed into its agent%'",
            [],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(notices, 0);

        // An outcome linked to an ask/handoff (`message IS NOT NULL`) still leaves its notice.
        let ask = queue_ask(&w);
        let answer_outbox = bots::write(&w.history, |ctx| {
            bots::rules::post(ctx, bots::rules::Post {
                bot: OWNER,
                cause: "outcome",
                message: Some(ask),
                text: "Answer to ask",
                ..Default::default()
            })
        }).unwrap();
        bots::write(&w.history, |ctx| {
            bots::rules::untyped(ctx, answer_outbox, "its agent could not be reached within 10 minutes.")
        }).unwrap();
        let ask_notices: i64 = db.query_row(
            "SELECT count(*) FROM bot_history WHERE code='undelivered' AND message=?",
            [ask],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(ask_notices, 1);
    }

    fn queue_ask(w: &Workspace) -> i64 {
        let db = history::connection(w.history.file()).unwrap();
        let (sender, _) = bots::register(&db, &bots::Registration {
            id: "sender".into(), name: Some("Sender".into()), ..Default::default()
        }, 1).unwrap().unwrap();
        bots::write(&w.history, |ctx| bots::rules::send(ctx, &sender, None,
            bots::rules::Kind::Ask, OWNER, "Does this ask reach you?", "test")).unwrap().unwrap().id
    }

    #[tokio::test]
    async fn ending_a_session_to_relaunch_keeps_its_hand_offs_and_a_plain_end_ends_them() {
        for relaunch in [true, false] {
            let (temp, w, core) = new_fixture();
            let db = history::connection(w.history.file()).unwrap();
            let agent = session(&w.history, OWNER, "t1", 1, "idle");
            core.agents(vec![agent.clone()]);
            let (sender, _) = bots::register(&db, &bots::Registration {
                id: "sender".into(), name: Some("Sender".into()), ..Default::default()
            }, 1).unwrap().unwrap();
            let id = bots::write(&w.history, |ctx| bots::rules::send(ctx, &sender, None,
                bots::rules::Kind::Handoff, OWNER, "Connect the mail feed.", "test")).unwrap().unwrap().id;
            let outbox: i64 = db.query_row("SELECT id FROM bot_outbox WHERE message=?1", [id], |r| r.get(0)).unwrap();
            bots::write(&w.history, |ctx| bots::rules::typed(ctx, outbox)).unwrap();
            let api = TestApi::start(temp.path(), &w);
            for _ in 0..2 {
                core.agents(vec![agent.clone()]);
                let request = api.client.post(format!("{ORIGIN}/api/agents/t1/1/end")).bearer_auth(AUTH)
                    .header("origin", ORIGIN);
                let request = if relaunch {
                    request.header("content-type", "application/json").body(r#"{"relaunch":true}"#)
                } else {
                    // What older apps send.
                    request.header("content-type", "application/json").body("{}")
                };
                assert_eq!(request.send().await.unwrap().status(), StatusCode::OK);
            }
            let state: String = db.query_row("SELECT state FROM bot_messages WHERE id=?1", [id], |r| r.get(0)).unwrap();
            let given_back: i64 = db.query_row("SELECT count(*) FROM bot_handoff_resume WHERE message=?1", [id], |r| r.get(0)).unwrap();
            if relaunch {
                // The app's Restart: the hand-off stays open and is given back to the next session, once.
                assert_eq!((state.as_str(), given_back), ("open", 1));
            } else {
                // The person's End session ends it.
                assert_eq!((state.as_str(), given_back), ("stopped", 0));
            }
        }
    }

    #[tokio::test]
    async fn delivered_handoff_loses_grace_when_idle_or_offline() {
        for offline in [false, true] {
            let (_temp, w, core) = new_fixture();
            let db = history::connection(w.history.file()).unwrap();
            let mut agent = session(&w.history, OWNER, "t1", 1, "idle");
            core.agents(vec![agent.clone()]);
            let (sender, _) = bots::register(
                &db,
                &bots::Registration {
                    id: "sender".into(),
                    name: Some("Sender".into()),
                    ..Default::default()
                },
                1,
            )
            .unwrap()
            .unwrap();
            let id = bots::write(&w.history, |ctx| {
                bots::rules::send(
                    ctx,
                    &sender,
                    None,
                    bots::rules::Kind::Handoff,
                    OWNER,
                    "Audit",
                    "test",
                )
            })
            .unwrap()
            .unwrap()
            .id;
            drain(&w).await;
            let writes = core.writes();
            assert!(
                writes[0]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("FIRST run: ")
            );
            let now = history::now();
            db.execute(
                "UPDATE bot_messages SET delivered_ms=?2-300000,deadline_ms=?2 WHERE id=?1",
                rusqlite::params![id, now],
            )
            .unwrap();
            agent["status"]["state"] = json!("running");
            core.agents(vec![agent.clone()]);
            observe(&w).await;
            assert_eq!(bots::write(&w.history, bots::rules::expire).unwrap(), 0);
            agent["status"]["state"] = json!("idle");
            core.agents(if offline { vec![] } else { vec![agent] });
            observe(&w).await;
            assert_eq!(bots::write(&w.history, bots::rules::expire).unwrap(), 1);
        }
    }

    // Urgent bot messages can join background work. The generic launch has no
    // background marker, so the turn guard protects it like a human turn.
    fn working_background_session(history: &History) -> Value {
        let agent = session(history, OWNER, "t1", 1, "working");
        let terminal = serde_json::from_value(agent.clone()).unwrap();
        let (task, _) = history
            .start_task("core", &terminal, "Background work", None, false, &[])
            .unwrap();
        history.finish(task, history::State::Sent, None, Some(&terminal)).unwrap();
        agent
    }

    #[tokio::test]
    async fn handoff_delivered_while_working_survives_17m_turn_and_gets_fresh_grace_on_idle() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        // Receiver is ALREADY actively working on a prior turn when the hand-off arrives.
        let mut agent = working_background_session(&w.history);
        core.agents(vec![agent.clone()]);
        let (sender, _) = bots::register(
            &db,
            &bots::Registration {
                id: "sender".into(),
                name: Some("Admin".into()),
                ..Default::default()
            },
            1,
        )
        .unwrap()
        .unwrap();
        let id = bots::write(&w.history, |ctx| {
            bots::rules::send(
                ctx,
                &sender,
                None,
                bots::rules::Kind::Handoff,
                OWNER,
                "Queued while working",
                "test",
            )
        })
        .unwrap()
        .unwrap()
        .id;
        // Handoff is typed into the working terminal and marked as queued behind the prior turn.
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);

        // Simulate 12.5 minutes elapsed while the prior 17-minute turn is still running (past 5m & 10m).
        let now = history::now();
        db.execute(
            "UPDATE bot_messages SET delivered_ms=?2-750000,deadline_ms=?2-450000 WHERE id=?1",
            rusqlite::params![id, now],
        )
        .unwrap();
        observe(&w).await;
        assert_eq!(bots::write(&w.history, bots::rules::expire).unwrap(), 0);

        // Prior turn finishes and receiver becomes idle -> fresh grace window is granted (does NOT expire!).
        agent["status"]["state"] = json!("idle");
        core.agents(vec![agent]);
        observe(&w).await;
        assert_eq!(bots::write(&w.history, bots::rules::expire).unwrap(), 0);
        let new_deadline: i64 = db
            .query_row("SELECT deadline_ms FROM bot_messages WHERE id=?1", [id], |r| r.get(0))
            .unwrap();
        assert!(new_deadline >= now + bots::rules::POST_BUSY_GRACE_MIN_MS - 5_000, "deadline={new_deadline} now={now}");
    }

    #[tokio::test]
    async fn ask_behind_busy_outcome_keeps_its_place_and_answer_window() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let mut agent = working_background_session(&w.history);
        core.agents(vec![agent.clone()]);
        queue_outcome(&db, OWNER, "helper outcome", history::now());
        let ask = queue_ask(&w);
        observe(&w).await;
        // Priority lanes: an urgent ask is NOT head-of-line blocked behind a busy background outcome.
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);
        assert!(core.writes()[0]["text"].as_str().unwrap().contains("Does this ask reach you?"));
        let window: i64 = db.query_row("SELECT deadline_ms-delivered_ms FROM bot_messages WHERE id=?",
            [ask], |r| r.get(0)).unwrap();
        assert_eq!(window, 600_000);
        // The background outcome stays protected in bot_outbox_busy across a 19-minute turn and delivers when idle.
        db.execute("UPDATE bot_outbox SET created_ms=created_ms-1140000,give_up_ms=give_up_ms-1140000 WHERE cause='outcome'", []).unwrap();
        db.execute("UPDATE bot_outbox_busy SET original_deadline_ms=original_deadline_ms-1140000", []).unwrap();
        assert_eq!(bots::write(&w.history, bots::rules::give_up).unwrap(), 0);
        agent["status"]["state"] = json!("done");
        core.agents(vec![agent]);
        observe(&w).await;
        drain(&w).await;
        assert_eq!(core.writes().len(), 2);
        assert!(core.writes()[1]["text"].as_str().unwrap().contains("helper outcome"));
    }

    #[tokio::test]
    async fn open_ask_observes_working_bot_past_ten_minutes_and_expires_when_idle() {
        for offline in [false, true] {
            let (_temp, w, core) = new_fixture();
            let db = history::connection(w.history.file()).unwrap();
            let mut agent = session(&w.history, OWNER, "t1", 1, "idle");
            core.agents(vec![agent.clone()]);
            let (sender, _) = bots::register(
                &db,
                &bots::Registration {
                    id: "sender".into(),
                    name: Some("Sender".into()),
                    ..Default::default()
                },
                1,
            )
            .unwrap()
            .unwrap();
            let ask = bots::write(&w.history, |ctx| {
                bots::rules::send(
                    ctx,
                    &sender,
                    None,
                    bots::rules::Kind::Ask,
                    OWNER,
                    "Diagnose timeout",
                    "test",
                )
            })
            .unwrap()
            .unwrap()
            .id;
            drain(&w).await;
            let second = bots::write(&w.history, |ctx| {
                bots::rules::send(
                    ctx,
                    &sender,
                    None,
                    bots::rules::Kind::Ask,
                    OWNER,
                    "Queued follow-up ask",
                    "test",
                )
            })
            .unwrap()
            .unwrap()
            .id;
            drain(&w).await;
            assert_eq!(core.writes().len(), 2);
            let now = history::now();
            db.execute(
                "UPDATE bot_messages SET delivered_ms=?2-600000,deadline_ms=?2 WHERE id=?1",
                rusqlite::params![ask, now],
            )
            .unwrap();
            for busy_state in ["working", "running"] {
                agent["status"]["state"] = json!(busy_state);
                core.agents(vec![agent.clone()]);
                observe(&w).await;
                assert_eq!(bots::write(&w.history, bots::rules::expire).unwrap(), 0);
            }
            agent["status"]["state"] = json!("idle");
            core.agents(if offline { vec![] } else { vec![agent] });
            observe(&w).await;
            assert_eq!(bots::write(&w.history, bots::rules::expire).unwrap(), 1);
            let ask_state: String = db
                .query_row("SELECT state FROM bot_messages WHERE id=?", [ask], |r| r.get(0))
                .unwrap();
            let second_state: String = db
                .query_row("SELECT state FROM bot_messages WHERE id=?", [second], |r| r.get(0))
                .unwrap();
            assert_eq!(ask_state, "expired");
            assert_eq!(second_state, "open");
        }
    }

    #[tokio::test]
    async fn running_agent_defers_background_outcome_to_busy_hold() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let agent = session(&w.history, OWNER, "t1", 1, "running");
        core.agents(vec![agent]);
        let outcome = queue_outcome(&db, OWNER, "helper result while running", history::now());
        drain(&w).await;
        assert!(core.writes().is_empty());
        let reason: String = db
            .query_row(
                "SELECT reason FROM bot_outbox_busy WHERE outbox=?",
                [outcome],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reason, "working");
    }

    #[tokio::test]
    async fn stalled_completion_releases_fifo_at_cutoff_and_remains_recoverable() {
        let (_temp, w, core) = new_fixture();
        let mut db = history::connection(w.history.file()).unwrap();
        let agent = session(&w.history, OWNER, "t1", 1, "idle");
        core.agents(vec![agent.clone()]);
        core.state.lock().unwrap().unsupported = true;
        let job = new_job(&mut db, "old-core", &jobs_fixture::success());
        drain(&w).await;
        assert_eq!(state(&w.history, &job).0, "pending");
        // An urgent ask (lane 2) is NOT HOL-blocked behind a stalled completion (lane 5).
        queue_ask(&w);
        // A second background outcome (same lane 5) stays FIFO-ordered behind the stalled completion.
        queue_outcome(&db, OWNER, "same-lane background outcome", history::now());
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);
        assert!(core.writes()[0]["text"].as_str().unwrap().contains("Does this ask reach you?"));
        // Finish the ask turn so the agent is idle again; lane-5 FIFO must still hold the
        // second background outcome behind the stalled completion even while idle.
        core.agents(vec![agent.clone()]);
        drain(&w).await;
        assert_eq!(core.writes().len(), 1, "same-lane outcome waits behind stalled completion");
        db.execute("UPDATE bot_outbox SET give_up_ms=? WHERE id IN (SELECT outbox FROM job_deliveries)",
            [history::now()]).unwrap();
        bots::write(&w.history, bots::rules::give_up).unwrap();
        drain(&w).await;
        assert_eq!(core.writes().len(), 2);
        assert!(core.writes()[1]["text"].as_str().unwrap().contains("same-lane background outcome"));
        let inbox = command(&w, &agent, Ask::CompletionInbox { id: Some(event_id(&job)) }).await.unwrap();
        assert!(inbox.contains(&job));
        core.state.lock().unwrap().unsupported = false;
        core.agents(vec![agent]);
        ready(&w.history);
        drain(&w).await;
        assert_eq!(state(&w.history, &job).0, "offered");
        assert!(core.writes()[2]["text"].as_str().unwrap().contains(&event_id(&job)));
    }

    #[tokio::test]
    async fn transient_later_preserves_busy_outcome_and_holds_at_cutoff() {
        let (_temp, w, core) = new_fixture();
        let db = history::connection(w.history.file()).unwrap();
        let mut agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent.clone()]);
        let created = history::now();
        let outcome = queue_outcome(&db, OWNER, "helper completion", created);
        observe(&w).await;
        // Simulate 15 minutes into a busy turn: original_deadline_ms (+10m) is already in the past,
        // while give_up_ms (+30m) is still 15 minutes in the future.
        db.execute("UPDATE bot_outbox SET created_ms=created_ms-900000,give_up_ms=give_up_ms-900000 WHERE id=?", [outcome]).unwrap();
        db.execute("UPDATE bot_outbox_busy SET original_deadline_ms=original_deadline_ms-900000 WHERE outbox=?", [outcome]).unwrap();
        let extended_deadline: i64 = db.query_row("SELECT give_up_ms FROM bot_outbox WHERE id=?", [outcome], |r| r.get(0)).unwrap();

        // Agent becomes idle, then a single transient Outcome::Later hits deliver() (Core briefly unavailable).
        agent["status"]["state"] = json!("idle");
        core.agents(vec![agent]);
        observe(&w).await;
        let unavailable = w.core.0.with_extension("unavailable");
        fs::rename(&w.core.0, &unavailable).unwrap();
        drain(&w).await;
        fs::rename(&unavailable, &w.core.0).unwrap();

        // retry_unavailable must NOT snap give_up_ms back to original_deadline_ms or delete bot_outbox_busy.
        let (state, give_up_ms, busy_count): (String, i64, i64) = db.query_row(
            "SELECT o.state, o.give_up_ms, (SELECT count(*) FROM bot_outbox_busy b WHERE b.outbox=o.id)
             FROM bot_outbox o WHERE o.id=?",
            [outcome],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(state, "pending");
        assert_eq!(give_up_ms, extended_deadline);
        assert_eq!(busy_count, 1);
        assert_eq!(bots::write(&w.history, bots::rules::give_up).unwrap(), 0);

        // When the 30m busy cutoff finally arrives, expire_pending transitions cleanly to hold_result() (deferred).
        let settings = bots::Settings::default();
        assert_eq!(bots::testing::at(&w.history, extended_deadline, &settings, bots::rules::give_up), 1);
        let held_state: String = db.query_row("SELECT state FROM bot_outbox WHERE id=?", [outcome], |r| r.get(0)).unwrap();
        assert_eq!(held_state, "deferred");
        let held_key: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key='held_outcome:'||?1)",
            [outcome],
            |r| r.get(0),
        ).unwrap();
        assert!(held_key);
        let notices: i64 = db.query_row("SELECT count(*) FROM bot_history WHERE code='undelivered'", [], |r| r.get(0)).unwrap();
        assert_eq!(notices, 0);
    }

    #[tokio::test]
    async fn stop_hook_reply_wakes_desk_immediately_over_replies_sock() {
        let (_temp, w, _core) = new_fixture();
        crate::live_reply::listen(w.clone()).unwrap();
        let agent = session(&w.history, OWNER, "t1", 1, "working");
        let key = agent["labels"]["swarmhub.launch"].as_str().unwrap();
        let before = desk::kick_count();
        assert!(
            history::publish_reply(w.history.file(), key, "Antigravity CLI", "Turn finished.", Some("agy:wake:1"))
                .unwrap()
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        while desk::kick_count() == before && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            desk::kick_count() > before,
            "Stop/reply hook should wake bots::desk::kick() immediately over replies.sock"
        );
    }

    #[test]
    fn fifo_migration_preserves_backoff_and_fleet_schema() {
        let temp = tempfile::tempdir().unwrap();
        let migrations = history::migrations();
        for version in [97, 98, 99] {
            let file = temp.path().join(format!("v{version}.sqlite3"));
            let db = Connection::open(&file).unwrap();
            for script in &migrations[..version] { db.execute_batch(script).unwrap(); }
            assert_eq!(schema(&db), version);
            let id = queue_outcome(&db, OWNER, "existing", 123);
            db.execute("UPDATE bot_outbox SET retry_after_ms=567 WHERE id=?", [id]).unwrap();
            drop(db);
            for _ in 0..2 {
                let db = Connection::open(&file).unwrap();
                history::migrate(&db, None).unwrap();
                assert_eq!(schema(&db), history::latest_version());
                db.prepare("SELECT t.log_cursor,g.format_retried,m.format_retried
                    FROM triggers t,bot_goals g,bot_missions m").unwrap();
                db.execute_batch(migrations[99]).unwrap(); // v100 is safe to reapply.
                // Reapplying v100 does not remove any later schema changes.
                db.pragma_update(None, "user_version", history::latest_version()).unwrap();
                let delivery = db.query_row("SELECT give_up_ms,retry_after_ms FROM bot_outbox
                    JOIN bot_outbox_undelivered USING(id) WHERE id=?", [id],
                    |r| Ok((r.get::<_,i64>(0)?, r.get::<_,i64>(1)?))).unwrap();
                assert_eq!(delivery, (600123, 567));
            }
        }
    }

    #[test]
    fn browser_box_migration_recovers_draft_cleanup_and_keeps_fleet_waits() {
        let migrations = history::migrations();
        for (initial_version, draft) in [
            (100, false),
            (101, false),
            (102, false),
            (102, true),
            (103, true),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.pragma_update(None, "foreign_keys", true).unwrap();
            let shared_version = if draft { 101 } else { initial_version };
            for script in &migrations[..shared_version] {
                db.execute_batch(script).unwrap();
            }
            if draft {
                db.execute_batch(migrations[102]).unwrap();
                db.pragma_update(None, "user_version", initial_version)
                    .unwrap();
                db.execute(
                    "INSERT INTO browser_box_cleanup(bot,daemon,pending,remove_profile)
                            VALUES ('fixture','fixture-daemon',1,1)",
                    [],
                )
                .unwrap();
            }
            db.execute_batch(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms,sleeping)
                 VALUES ('fixture','Fixture','fixture',10,11,1);
                 INSERT INTO bot_goals(id,bot,objective,state,step_limit,created_ms,updated_ms)
                 VALUES (91,'fixture','goal','waiting',3,10,20);",
            )
            .unwrap();
            let existing_fleet = initial_version == 102 && !draft;
            if existing_fleet {
                db.execute_batch(
                    "UPDATE bot_goal_waits SET since_ms=13 WHERE goal=91;
                     INSERT INTO bot_warning_notices VALUES ('stuck_waiting_goal',91,'fixture');",
                )
                .unwrap();
            }
            for _ in 0..2 {
                history::migrate(&db, None).unwrap();
                assert_eq!(schema(&db), history::latest_version());
                let wait: i64 = db
                    .query_row(
                        "SELECT waiting_since_ms FROM bot_stall_conditions WHERE item=91",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(wait, if existing_fleet { 13 } else { 20 });
                let notices: usize = db
                    .query_row("SELECT count(*) FROM bot_warning_notices", [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(notices, usize::from(existing_fleet));
                let cleanup: usize = db.query_row("SELECT count(*) FROM browser_box_cleanup
                    WHERE bot='fixture' AND daemon='fixture-daemon' AND pending=1 AND remove_profile=1",
                    [], |row| row.get(0),
                ).unwrap();
                assert_eq!(cleanup, usize::from(draft));
            }
        }
    }

    #[tokio::test]
    async fn gapplan_03_int_busy_owner_and_provider_prompt_defer_until_idle() {
        let (_temp, w, core) = new_fixture();
        let mut db = w.history.db().unwrap();
        let job = new_job(&mut db, "busy-owner", &jobs_fixture::success());
        drop(db);
        let mut agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent.clone()]);
        drain(&w).await;
        assert_eq!(state(&w.history, &job), ("pending".into(), Some("Owner has an active turn.".into())));
        assert!(core.writes().is_empty());

        agent["status"] = json!({"state":"blocked","kind":"permission"});
        core.agents(vec![agent.clone()]);
        ready(&w.history);
        drain(&w).await;
        assert_eq!(state(&w.history, &job).1.as_deref(), Some("Owner is waiting at a provider prompt."));
        assert!(core.writes().is_empty());

        agent["status"] = json!({"state":"idle"});
        core.agents(vec![agent.clone()]);
        core.state.lock().unwrap().before_guarded_write = Some(json!({"state":"blocked","kind":"auth"}));
        ready(&w.history);
        drain(&w).await;
        assert!(core.writes().is_empty(), "a prompt appeared just before Core accepted the write");
        assert_eq!(state(&w.history, &job).0, "pending");

        core.agents(vec![agent]);
        ready(&w.history);
        drain(&w).await;
        assert_eq!(state(&w.history, &job), ("offered".into(), None));
        assert_eq!(core.writes().len(), 1);
        assert!(core.writes()[0]["text"].as_str().unwrap().contains(&event_id(&job)));
    }

    #[tokio::test]
    async fn sleeping_holds_completion_until_wake() {
        let (_temp, w, core) = new_fixture();
        let bot = bots::one(&w.history.db().unwrap(), OWNER).unwrap().unwrap();
        core.agents(vec![session(&w.history, OWNER, "t1", 1, "idle")]);
        let job = new_job(&mut w.history.db().unwrap(), "sleep", &jobs_fixture::success());
        bots::testing::set_sleeping(&w.history.db().unwrap(), &bot, true, 1).unwrap();
        drain(&w).await;
        assert!(core.writes().is_empty());
        assert_eq!(core.state.lock().unwrap().launches, 0);
        bots::testing::set_sleeping(&w.history.db().unwrap(), &bot, false, 2).unwrap();
        drain(&w).await;
        assert_eq!(state(&w.history, &job).0, "offered");
        assert_eq!(core.writes().len(), 1);
    }

    #[tokio::test]
    async fn phone_message_route_keeps_recovery_refusals_unconfirmed() {
        let (temp, w, core) = new_fixture();
        let agent = session(&w.history, OWNER, "t1", 1, "idle");
        let api = TestApi::start(temp.path(), &w);
        let post = || api.client.post(format!("{ORIGIN}/api/agents/t1/1/messages"))
            .bearer_auth(AUTH).header("origin", ORIGIN).header("content-type", "application/json")
            .body(r#"{"text":"Keep this draft.","expected_core":"core"}"#).send();
        let task_state = |body: &Value| {
            w.history.db().unwrap().query_row("SELECT state FROM journal WHERE id=?1", [body["task_id"].as_i64().unwrap()],
                |row| row.get::<_, String>(0)).unwrap()
        };
        core.screen(">");

        for (state, refusal) in [("blocked", "blocked"), ("error", "status_mismatch")] {
            core.agents(vec![agent.clone()]);
            let before = core.writes().len();
            core.state.lock().unwrap().unobserved_send = Some((state, refusal));
            let response = post().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            let id = body["task_id"].as_i64().unwrap();
            assert_eq!(body, json!({"task_id":id,"started":false,"status":"idle"}));
            assert_eq!(task_state(&body), "start_not_observed");
            assert!(core.state.lock().unwrap().unobserved_send.is_none(), "Core refused the guarded second paste");
            assert_eq!(core.writes().len(), before + 1);

            core.agents(vec![agent.clone()]);
            core.reject_next_send(refusal);
            let response = post().await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            assert_eq!(body["outcome"], "not_sent");
            assert_eq!(task_state(&body), "not_sent");
            assert_eq!(core.writes().len(), before + 1);
        }
    }

    #[tokio::test]
    async fn prerelease_second_send_is_saved_during_a_busy_terminal_turn() {
        let (_temp, w, core) = new_fixture();
        core.agents(vec![session(&w.history, OWNER, "t1", 1, "idle")]);
        let hold = Arc::new(Notify::new());
        core.state.lock().unwrap().hold_reply = Some(hold.clone());
        let send = |text| tokio::spawn(crate::send_message(
            w.clone(), "t1".into(), 1,
            serde_json::from_value(json!({"text":text})).unwrap(), vec![],
        ));
        let first = send("First task, still sending.");
        timeout(WAIT, core.wrote.notified()).await.unwrap();
        let second = send("Second task, waiting for the turn.");
        timeout(WAIT, async {
            loop {
                let saved = w.history.db().unwrap().query_row(
                    "SELECT EXISTS (SELECT 1 FROM journal WHERE kind='task' AND state='pending' AND text=?1)",
                    ["Second task, waiting for the turn."], |row| row.get::<_, bool>(0),
                ).unwrap();
                if saved {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("the second task must be saved before the first send finishes");
        assert_eq!(core.writes().len(), 1);
        hold.notify_one();
        assert!(timeout(WAIT, first).await.unwrap().unwrap().is_ok());
        assert!(timeout(WAIT, second).await.unwrap().unwrap().is_ok());
        assert_eq!(core.writes().len(), 2);
    }

    #[tokio::test]
    async fn gapplan_03_int_two_drainers_serialize_with_a_foreground_task() {
        let (_temp, w, core) = new_fixture();
        let agent = session(&w.history, OWNER, "t1", 1, "idle");
        core.agents(vec![agent.clone()]);
        let job = new_job(&mut *w.history.db().unwrap(), "two-drainers", &jobs_fixture::success());
        let hold = Arc::new(Notify::new());
        core.state.lock().unwrap().hold_reply = Some(hold.clone());
        let foreground = tokio::spawn(crate::send_message(
            w.clone(), "t1".into(), 1,
            serde_json::from_value(json!({"text":"A foreground task."})).unwrap(), vec![],
        ));
        timeout(WAIT, core.wrote.notified()).await.unwrap();
        let first = desk::drain(&w);
        assert_eq!(first.len(), 1);
        assert!(desk::drain(&w).is_empty());
        assert_eq!(core.writes().len(), 1);
        hold.notify_one();
        assert!(timeout(WAIT, foreground).await.unwrap().unwrap().is_ok());
        finish_drain(first).await;
        assert_eq!(state(&w.history, &job).1.as_deref(), Some("Owner has an active turn."));

        core.agents(vec![agent]);
        ready(&w.history);
        let hold = Arc::new(Notify::new());
        core.state.lock().unwrap().hold_reply = Some(hold.clone());
        let first = desk::drain(&w);
        timeout(WAIT, core.wrote.notified()).await.unwrap();
        let evidence = Connection::open(w.history.file()).unwrap().query_row(
            "SELECT o.state,j.state,launch.launch_key
             FROM job_deliveries d JOIN bot_outbox o ON o.id=d.outbox
             JOIN job_delivery_offers f ON f.task=o.task AND f.outbox=o.id
             JOIN journal j ON j.id=f.task JOIN journal launch ON launch.id=f.launch
             WHERE d.job_id=?1", [&job],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
        ).unwrap();
        assert_eq!(evidence.0, "typing");
        assert_eq!(evidence.1, "pending");
        assert_eq!(evidence.2, core.writes()[1]["launch"]);
        assert!(desk::drain(&w).is_empty());
        hold.notify_one();
        finish_drain(first).await;
        assert_eq!(state(&w.history, &job).0, "offered");
        assert_eq!(core.writes().len(), 2);
    }

    #[tokio::test]
    async fn gapplan_03_int_closed_client_starts_owner_and_replacement_recovers_safe_result() {
        use sha2::{Digest, Sha256};

        let (temp, w, core) = new_fixture();
        let result = b"deterministic fixture result\n";
        let path = temp.path().join("fixture-result");
        fs::write(&path, result).unwrap();
        let report = jobs::Report {
            result: Some(jobs::Artifact {
                reference: "fixture-result".into(), digest: format!("{:x}", Sha256::digest(result)),
            }),
            ..jobs_fixture::success()
        };
        let job = new_job(&mut *w.history.db().unwrap(), "closed-client", &report);
        // No API or GUI client is running. The desk starts the registered bot.
        drain(&w).await;
        assert_eq!(core.state.lock().unwrap().launches, 1);
        let previous = core.state.lock().unwrap().agents[0].clone();
        let owner_name = previous["name"].as_str().unwrap().to_owned();
        let routine = w.history.db().unwrap().query_row(
            "INSERT INTO routines(core,address,created_ms,agent,name,task,schedule,state)
             VALUES ('core',?1,?2,?3,'Fixture webhook','Process fixture event','{\"kind\":\"webhook\"}','active')
             RETURNING id",
            rusqlite::params![previous["address"].as_str(), previous["created_ms"].as_u64(), owner_name],
            |r| r.get::<_, i64>(0),
        ).unwrap();
        let (sentinel, _) = w.history.rotate_webhook(routine, "fixture-master").unwrap().unwrap();
        let api = TestApi::start(temp.path(), &w);
        let mut idle = previous.clone();
        idle["status"] = json!({"state":"idle"});
        core.agents(vec![idle]);
        let run = api.webhook(routine, &sentinel, "old-webhook", &json!({"fixture_credential":sentinel})).await;
        timeout(WAIT, async {
            // The completion also signals, so wait until the ordinary webhook has actually typed.
            while core.writes().len() < 2 {
                core.wrote.notified().await;
            }
        }).await.unwrap();
        assert!(core.writes()[1]["text"].as_str().unwrap().contains(&sentinel));
        assert!(run > 0);
        let replacement = session(&w.history, OWNER, "t2", 200, "idle");
        core.agents(vec![replacement.clone()]);
        let id = event_id(&job);
        assert!(command(&w, &previous, Ask::CompletionAck { id: id.clone() }).await.is_err());
        let inbox = command(&w, &replacement, Ask::CompletionInbox { id: None }).await.unwrap();
        let inbox_items: Value = serde_json::from_str(&inbox).unwrap();
        assert_eq!(inbox_items[0]["id"], id);
        assert_eq!(inbox_items[0]["result_ref"], "fixture-result");

        ready(&w.history);
        drain(&w).await;
        let writes = core.writes();
        assert_eq!(writes.len(), 3);
        let replacement_payload = writes[2]["text"].as_str().unwrap();
        assert_eq!(writes[2]["launch"], replacement["labels"]["swarmhub.launch"]);
        assert!(replacement_payload.contains(&id));
        assert!(replacement_payload.contains("fixture-result"));
        let status = api.status(&format!("/api/jobs/{job}")).await;
        assert_eq!(status["completion_delivery"]["id"], id);
        let reference = status["completion"]["exit"]["result"]["reference"].as_str().unwrap();
        assert_eq!(reference, "fixture-result");
        let delivered_result = fs::read_to_string(temp.path().join(reference)).unwrap();
        assert_eq!(delivered_result.as_bytes(), result);
        assert_eq!(status["completion"]["exit"]["result"]["digest"], format!("{:x}", Sha256::digest(&delivered_result)));
        for surface in [&inbox, replacement_payload, &status.to_string(), &delivered_result] {
            assert!(!surface.contains(&sentinel));
        }
        let token = command(&w, &replacement, Ask::CompletionAck { id: id.clone() }).await.unwrap();
        assert_eq!(command(&w, &replacement, Ask::CompletionAck { id }).await.unwrap(), token);
        assert_eq!(api.status("/api/attention").await["completions"], json!([]));
    }

    fn crash_child(journal: &Path) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", CRASH_TEST]).env(CRASH_JOURNAL, journal)
            .stdout(Stdio::null()).stderr(Stdio::null());
        command
    }

    fn kill_fixture(child: &mut std::process::Child) {
        let killed = child.kill();
        let exit = child.wait().unwrap();
        killed.unwrap();
        assert_eq!(exit.signal(), Some(libc::SIGKILL));
    }

    #[tokio::test]
    async fn gapplan_03_int_offer_link_failure_rolls_back_the_task_before_any_send() {
        let (_temp, w, core) = new_fixture();
        core.agents(vec![session(&w.history, OWNER, "t1", 1, "idle")]);
        let mut db = w.history.db().unwrap();
        let job = new_job(&mut db, "offer-rollback", &jobs_fixture::success());
        db.execute_batch(
            "CREATE TRIGGER fault BEFORE INSERT ON job_delivery_offers
             BEGIN SELECT RAISE(ABORT, 'fixture failed to link the offer'); END;",
        ).unwrap();
        drop(db);

        drain(&w).await;
        assert!(core.writes().is_empty());
        assert_eq!(state(&w.history, &job), ("pending".into(), None));
        let db = w.history.db().unwrap();
        let evidence: (i64, Option<i64>) = db.query_row(
            "SELECT (SELECT COUNT(*) FROM journal WHERE kind='task' AND state='pending'), task
             FROM bot_outbox", [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(evidence, (0, None));
        db.execute_batch("DROP TRIGGER fault;").unwrap();
        drop(db);
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);
        assert_eq!(state(&w.history, &job).0, "offered");
    }

    #[tokio::test]
    async fn gapplan_03_int_killed_during_transport_reconciles_and_ack_retry_resumes() {
        if let Some(directory) = std::env::var_os(CRASH_JOURNAL) {
            let directory = std::path::PathBuf::from(directory);
            let root = directory.parent().unwrap();
            let w = workspace(root, reopen_journal(&directory));
            if let Ok(id) = std::env::var(CRASH_ACK) {
                let agents = w.core.agents().await.unwrap();
                let key = agents[0].launch_key().unwrap();
                bots::answer(&w, Ok("core".into()), key, Ask::CompletionAck { id }).await.unwrap();
                // Simulate a process that lost its response after the ACK committed.
                std::future::pending::<()>().await;
            } else {
                drain(&w).await;
            }
            panic!("fixture should be killed before replying");
        }

        let (temp, w, core) = new_fixture();
        let agent = session(&w.history, OWNER, "t1", 10, "idle");
        core.agents(vec![agent.clone()]);
        let job = new_job(&mut *w.history.db().unwrap(), "crash-delivery", &jobs_fixture::success());
        let journal = temp.path().join("journal");
        drop(w);
        let hold = Arc::new(Notify::new());
        core.state.lock().unwrap().hold_reply = Some(hold.clone());
        let mut child = crash_child(&journal).spawn().unwrap();
        let received = timeout(WAIT, core.wrote.notified()).await;
        kill_fixture(&mut child);
        received.expect("fixture reached Core before the crash");
        hold.notify_one();

        let w = workspace(temp.path(), reopen_journal(&journal));
        desk::recover_outbox(&w.history);
        let evidence: (String, String) = w.history.db().unwrap().query_row(
            "SELECT o.state,j.state FROM bot_outbox o JOIN journal j ON j.id=o.task", [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(evidence, ("typing".into(), "unconfirmed".into()));
        core.agents(vec![agent.clone()]);
        drain(&w).await;
        let (status, blocker) = state(&w.history, &job);
        assert_eq!(status, "uncertain");
        assert!(blocker.unwrap().contains("recover by ID"));
        ready(&w.history);
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);

        let id = event_id(&job);
        let recovered = command(&w, &agent, Ask::CompletionInbox { id: Some(id.clone()) }).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&recovered).unwrap()["id"], id);
        drop(w);

        let mut child = crash_child(&journal).env(CRASH_ACK, &id).spawn().unwrap();
        let db = history::connection(&journal.join("workspace.sqlite3")).unwrap();
        let committed = timeout(WAIT, async {
            loop {
                let token: Option<String> = db.query_row(
                    "SELECT next_step_token FROM job_deliveries WHERE job_id=?1", [&job],
                    |r| r.get(0),
                ).unwrap();
                if let Some(token) = token {
                    break token;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await;
        kill_fixture(&mut child);
        let token = committed.expect("fixture committed ACK before the crash");
        drop(db);

        // The durable ACK was committed before the owner could submit the managed next step.
        let w = workspace(temp.path(), reopen_journal(&journal));
        let replacement = session(&w.history, OWNER, "t2", 11, "idle");
        core.agents(vec![replacement.clone()]);
        let resumed = command(&w, &replacement, Ask::CompletionAck { id }).await.unwrap();
        assert_eq!(resumed, token);
        let mut db = w.history.db().unwrap();
        let next = jobs_fixture::submit_fixture(&mut db, &resumed);
        let retry = jobs_fixture::submit_fixture(&mut db, &token);
        assert_eq!(retry.id, next.id);
        let counts: (i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM job_deliveries WHERE job_id=?1 AND next_step_token=?2),
                    (SELECT count(*) FROM jobs WHERE owner_bot_id=?3 AND submit_key=?2)",
            rusqlite::params![job, token, OWNER], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(counts, (1, 1));
        drop(db);
        drain(&w).await;
        assert_eq!(core.writes().len(), 1);
    }

    #[tokio::test]
    async fn gapplan_03_int_removed_owner_keeps_completion_and_existing_webhook_skips_busy() {
        let (temp, w, core) = new_fixture();
        let agent = session(&w.history, OWNER, "t1", 1, "working");
        core.agents(vec![agent]);
        let job = new_job(&mut *w.history.db().unwrap(), "removed-owner", &jobs_fixture::success());
        drain(&w).await;
        let routine = w.history.db().unwrap().query_row(
            "INSERT INTO routines(core,address,created_ms,agent,name,task,schedule,state)
             VALUES ('core','t1',1,'Owner','Fixture webhook','Process event','{\"kind\":\"webhook\"}','active')
             RETURNING id", [], |r| r.get::<_, i64>(0),
        ).unwrap();
        let (sentinel, _) = w.history.rotate_webhook(routine, "fixture-master").unwrap().unwrap();
        let api = TestApi::start(temp.path(), &w);
        let run = api.webhook(routine, &sentinel, "busy-webhook", &json!({"event":"fixture"})).await;
        timeout(WAIT, async {
            loop {
                let (state, task): (String, Option<i64>) = w.history.db().unwrap().query_row(
                    "SELECT state,task_id FROM routine_runs WHERE id=?1", [run], |r| Ok((r.get(0)?, r.get(1)?)),
                ).unwrap();
                if state != "pending" {
                    assert_eq!(state, "skipped");
                    assert!(task.is_none());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();

        let removed = api.client.post(format!("{ORIGIN}/api/bots/{OWNER}/remove"))
            .bearer_auth(AUTH).header("origin", ORIGIN).send().await.unwrap();
        assert_eq!(removed.status(), StatusCode::OK);
        ready(&w.history);
        drain(&w).await;
        let attention = api.status("/api/attention").await;
        assert_eq!(attention["completions"][0]["id"], event_id(&job));
        assert_eq!(attention["completions"][0]["owner_bot_id"], OWNER);
        assert_eq!(attention["completions"][0]["blocker"], "Owner was removed.");
        let outbox: (String, String) = w.history.db().unwrap().query_row(
            "SELECT o.cause,o.state FROM bot_outbox o JOIN job_deliveries d ON d.outbox=o.id WHERE d.job_id=?1",
            [&job], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(outbox, ("outcome".into(), "pending".into()));
        assert!(core.writes().is_empty());
    }

    #[tokio::test]
    async fn gapplan_03_int_core_unavailable_and_unmapped_owner_stay_recoverable() {
        let (temp, w, core) = new_fixture();
        let job = new_job(&mut *w.history.db().unwrap(), "core-unavailable", &jobs_fixture::success());
        let mut offline = w.clone();
        offline.core = Core(temp.path().join("offline.sock"));
        drain(&offline).await;
        assert_eq!(state(&w.history, &job).1.as_deref(), Some("Herdr Core is unavailable."));
        ready(&w.history);
        core.state.lock().unwrap().unsupported = true;
        drain(&w).await;
        assert_eq!(state(&w.history, &job).1.as_deref(), Some("Herdr Core has no guarded completion delivery."));
        ready(&w.history);
        core.state.lock().unwrap().unsupported = false;
        let name = bots::one(&w.history.db().unwrap(), OWNER).unwrap().unwrap().agent_name;
        core.agents(vec![terminal(&name, "unregistered", "t1", 1, "idle")]);
        drain(&w).await;
        assert_eq!(state(&w.history, &job).1.as_deref(), Some("Owner has no eligible session mapping."));
        assert!(core.writes().is_empty());
        assert_eq!(core.state.lock().unwrap().launches, 0);
    }

    #[test]
    fn gapplan_03_int_journal_v54_fresh_upgrade_and_reopen() {
        fn assert_delivery_schema(db: &Connection) {
            assert_eq!(schema(db), history::latest_version());
            for table in ["job_deliveries", "job_delivery_offers"] {
                let count: i64 = db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap();
                assert_eq!(count, 0);
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let fresh = History::open_at(&temp.path().join("fresh")).unwrap();
        assert_delivery_schema(&fresh.db().unwrap());

        let dir = temp.path().join("upgrade");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let seed = dir.join("workspace.sqlite3");
        OpenOptions::new().create_new(true).write(true).mode(0o600).open(&seed).unwrap();
        let mut old = Connection::open(&seed).unwrap();
        for migration in &history::migrations()[..53] {
            old.execute_batch(migration).unwrap();
        }
        old.execute(
            "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES (?1,'Owner','fixture-owner',1,1)",
            [OWNER],
        ).unwrap();
        let job = new_job(&mut old, "v53-existing", &jobs_fixture::success());
        assert_eq!(schema(&old), 53);
        drop(old);
        for _ in 0..3 {
            let reopened = reopen_journal(&dir);
            let db = reopened.db().unwrap();
            assert_delivery_schema(&db);
            let event = jobs::status(&db, &job).unwrap().unwrap().completion.unwrap();
            assert_eq!(event.owner_bot_id, OWNER);
            assert_eq!(event.exit.result.unwrap().reference, "fixture-result");
        }
    }
}

mod fleet_authority {
    use super::*;
    use crate::{
        bots,
        fleet_policy::{
            Error, Evidence, Inspection, PolicyRef,
            principals::{Actor, ParkPin, Principal, Purpose, Signed, Target},
            tests::{Fixture, JARVIS, WORKSPACE, envelope, grant, policy},
        },
    };
    use reqwest::StatusCode;
    use rusqlite::params;

    fn sign(
        fixture: &Fixture,
        park: &ParkRef,
        reference: &PolicyRef,
        principal: Principal,
        purpose: Purpose,
        nonce: &str,
    ) -> Signed {
        fixture.sign_decision(envelope(
            WORKSPACE,
            principal,
            purpose,
            Target::Park {
                park: ParkPin {
                    id: park.id.clone(),
                    revision: manifest().revision,
                    manifest_digest: park.manifest_digest.clone(),
                },
                policy: reference.clone(),
            },
            nonce,
        ))
    }

    pub(super) fn registered_launch(history: &History, id: &str, name: &str) -> (i64, String) {
        let (bot, _) = bots::register(
            &history.db().unwrap(),
            &bots::Registration {
                id: id.into(),
                name: Some(name.into()),
                main: Some(true),
                ..Default::default()
            },
            history::now(),
        ).unwrap().unwrap();
        let (launch, key) = history.start_launch("fixture-core", &bot.agent_name, "fixture", None, "{}", "")
            .unwrap().unwrap();
        bots::noted(history, id, &key).unwrap();
        (launch, key)
    }

    #[test]
    fn gapplan_04_int_import_restart_and_revoke_use_protected_generation() {
        let scratch = tempfile::tempdir().unwrap();
        let (h, park) = setup(scratch.path());
        let fixture = Fixture::new(scratch.path(), WORKSPACE, true);
        let first = fixture.publish(fixture.publication(policy(1, vec![grant()]), WORKSPACE)).unwrap();
        let (_, launch) = registered_launch(&h, JARVIS, "Jarvis");
        let principal = Principal::Bot { id: JARVIS.into(), launch: launch.clone() };
        let signed = sign(&fixture, &park, &first, principal.clone(), Purpose::Execute, "delegate-1");
        let evidence = || Evidence::Bot { launch: &launch, signed: &signed };

        let mut revoked = policy(2, vec![grant()]);
        revoked.revoked.insert("fixture-grant".into());
        {
            let mut db = h.db().unwrap();
            fixture.authority.audit(&mut db).unwrap();
            fixture.authority.at_effect(&mut db, &park, Purpose::Execute, evidence(), |_, verified| {
                assert_eq!(verified.actor, Actor::Bot { id: JARVIS.into() });
                assert_eq!(verified.policy, first);
                assert_eq!(verified.rule_id.as_deref(), Some("fixture-grant"));
                assert_eq!(verified.decision_ref.as_deref(), Some("fixture-decision-ref"));
                assert_eq!(verified.nonce, "delegate-1");
                assert_eq!(fixture.publish(fixture.publication(revoked.clone(), WORKSPACE)), Err(Error::Busy));
            }).unwrap();
        }

        let second = fixture.publish(fixture.publication(revoked, WORKSPACE)).unwrap();
        assert_eq!(fixture.publish(fixture.publication(policy(1, vec![]), WORKSPACE)), Err(Error::StalePolicy));
        assert_eq!(fixture.publish(fixture.publication(policy(3, vec![grant()]), WORKSPACE)), Err(Error::Invalid));
        drop(h);

        // The bridge was offline when the operator revoked the grant. The copy it
        // reopens still has the old generation and has acquired a bogus higher row.
        let h = reopen_journal(&scratch.path().join("journal"));
        let trusted = fixture.restart(WORKSPACE);
        let mut db = h.db().unwrap();
        db.execute(
            "INSERT INTO fleet_policy_versions SELECT workspace,99,?1,published_ms,signed_policy
             FROM fleet_policy_versions WHERE generation=1",
            ["0".repeat(64)],
        ).unwrap();
        assert!(matches!(trusted.inspect(), Inspection::Current { reference, .. } if reference == second));
        assert_eq!(trusted.at_effect(&mut db, &park, Purpose::Execute, evidence(), |_, _| {
            panic!("revoked evidence reached the effect")
        }), Err(Error::StalePolicy));
        let renewed = sign(&fixture, &park, &second, principal, Purpose::Execute, "delegate-2");
        assert_eq!(trusted.at_effect(&mut db, &park, Purpose::Execute,
            Evidence::Bot { launch: &launch, signed: &renewed }, |_, _| {
                panic!("revoked rule granted execution")
            }), Err(Error::NoGrant));
        trusted.audit(&mut db).unwrap();
        trusted.audit(&mut db).unwrap();
        let digest: String = db.query_row(
            "SELECT digest FROM fleet_policy_versions WHERE generation=2", [], |row| row.get(0),
        ).unwrap();
        assert_eq!(digest, second.digest);
        assert!(db.execute("DELETE FROM fleet_policy_versions WHERE generation=1", []).is_err());
        assert!(db.execute("UPDATE fleet_policy_versions SET published_ms=0", []).is_err());
        assert!(db.execute("INSERT OR REPLACE INTO fleet_policy_versions SELECT * FROM fleet_policy_versions", []).is_err());
        assert!(matches!(parks::status(&db, &park).unwrap(), View::Status(State::Pending)));
    }

    #[test]
    fn gapplan_04_int_operator_decision_cannot_replay_on_another_park_workspace_or_purpose() {
        let scratch = tempfile::tempdir().unwrap();
        let (h, park) = setup(scratch.path());
        let fixture = Fixture::new(scratch.path(), WORKSPACE, false);
        let current = fixture.publish(fixture.publication(policy(1, vec![]), WORKSPACE)).unwrap();
        let signed = sign(&fixture, &park, &current, Principal::Operator, Purpose::Execute, "human-1");
        let mut wrong_workspace = signed.envelope.clone();
        wrong_workspace.workspace = "other-workspace".into();
        let wrong_workspace = fixture.sign_decision(wrong_workspace);
        assert_eq!(fixture.import_decision(wrong_workspace), Err(Error::Binding));
        let nonce = fixture.import_decision(signed.clone()).unwrap();
        assert_eq!(fixture.import_decision(signed), Ok(nonce.clone()));

        let mut db = h.db().unwrap();
        let other = parks::file(&db, "other-park", &manifest()).unwrap();
        assert_eq!(other.manifest_digest, park.manifest_digest);
        assert_eq!(fixture.import_decision(sign(&fixture, &other, &current, Principal::Operator,
            Purpose::Execute, &nonce)), Err(Error::Binding));
        for (target, purpose) in [(&other, Purpose::Execute), (&park, Purpose::Release)] {
            assert_eq!(fixture.authority.at_effect(&mut db, target, purpose, Evidence::Operator(&nonce), |_, _| {
                panic!("replayed decision reached the effect")
            }), Err(Error::Binding));
        }
        let peer_workspace = "other-workspace";
        let peer = fixture.peer(scratch.path(), peer_workspace);
        fs::copy(
            scratch.path().join(WORKSPACE).join("decision-human-1.json"),
            scratch.path().join(peer_workspace).join("decision-human-1.json"),
        ).unwrap();
        assert!(matches!(peer.inspect(), Inspection::Current { reference, .. } if reference == current));
        assert_eq!(peer.at_effect(&mut db, &park, Purpose::Execute, Evidence::Operator(&nonce), |_, _| {
            panic!("cross-workspace replay reached the effect even with the same operator key")
        }), Err(Error::Binding));
        let project = scratch.path().join("project");
        let adapter = MarkerFile { project: &project, after_apply: || () };
        assert_eq!(adapter.observe().unwrap(), marker("old"));
        assert!(!project.join("applies").exists());
        let result = fixture.authority.at_effect(&mut db, &park, Purpose::Execute, Evidence::Operator(&nonce),
            |db, verified| {
                assert_eq!(verified.actor, Actor::Operator);
                parks::execute(db, &park, parks::Decision {
                    actor: "operator", source: Source::Human, basis: &verified.nonce,
                }, &adapter).unwrap()
            },
        ).unwrap();
        assert_eq!(receipt(result, State::Verified).outcome, Outcome::Verified);
        assert_eq!(adapter.apply_count(), 1);
    }

    #[test]
    fn gapplan_04_int_jarvis_name_main_flag_and_helper_cannot_supply_delegation() {
        let scratch = tempfile::tempdir().unwrap();
        let (h, park) = setup(scratch.path());
        let fixture = Fixture::new(scratch.path(), WORKSPACE, true);
        let current = fixture.publish(fixture.publication(policy(1, vec![grant()]), WORKSPACE)).unwrap();
        let (helper_row, helper) = registered_launch(&h, JARVIS, "Jarvis");
        let (_, launch) = registered_launch(&h, JARVIS, "Jarvis");
        let (_, impostor) = registered_launch(&h, "other-bot", "Jarvis");
        let mut db = h.db().unwrap();
        db.execute(
            "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
             VALUES (?1,?2,'helper','easy','fixture','fixture')",
            params![helper_row, launch],
        ).unwrap();
        assert!(bots::one(&db, "other-bot").unwrap().unwrap().main);
        let signed = |id: &str, launch: &str| sign(&fixture, &park, &current, Principal::Bot {
            id: id.into(), launch: launch.into(),
        }, Purpose::Execute, "delegated-park");
        let valid = signed(JARVIS, &launch);
        for (key, document, error) in [
            (&helper, signed(JARVIS, &helper), Error::Principal),
            (&impostor, signed("other-bot", &impostor), Error::Principal),
            (&impostor, valid.clone(), Error::Principal),
            (&launch, Signed { signature: "forged".into(), ..valid.clone() }, Error::Signature),
        ] {
            assert_eq!(fixture.authority.at_effect(&mut db, &park, Purpose::Execute, Evidence::Bot {
                launch: key, signed: &document,
            }, |_, _| panic!("unverified bot reached the effect")), Err(error));
        }
        // Even when recorded under the delegated bot's exact current launch key,
        // the helper row must be excluded.
        drop(db);
        bots::noted(&h, JARVIS, &helper).unwrap();
        let mut db = h.db().unwrap();
        assert_eq!(fixture.authority.at_effect(&mut db, &park, Purpose::Execute, Evidence::Bot {
            launch: &helper, signed: &signed(JARVIS, &helper),
        }, |_, _| panic!("helper inherited the parent's scope")), Err(Error::Principal));
        assert_eq!(fixture.authority.at_effect(&mut db, &park, Purpose::Execute, Evidence::Bot {
            launch: &launch, signed: &valid,
        }, |_, _| panic!("obsolete launch reached the effect")), Err(Error::Principal));
    }

    #[tokio::test]
    async fn gapplan_04_int_shared_bearer_can_inspect_but_cannot_claim_human_consent() {
        use super::job_delivery::{AUTH, ORIGIN, TestApi, workspace};
        let scratch = tempfile::tempdir().unwrap();
        let (h, park) = setup(scratch.path());
        let fixture = Fixture::new(scratch.path(), WORKSPACE, false);
        let current = fixture.publish(fixture.publication(policy(1, vec![]), WORKSPACE)).unwrap();
        let mut w = workspace(scratch.path(), h);
        w.fleet_policy = Ok(Some(fixture.authority.clone()));
        let api = TestApi::start(scratch.path(), &w);
        const PATH: &str = "/api/bots/fleet-policy";
        let read = api.client.get(format!("{ORIGIN}{PATH}")).send().await.unwrap();
        assert_eq!(read.status(), StatusCode::UNAUTHORIZED);
        let view = api.status(PATH).await;
        assert_eq!(view["status"], "current");
        assert_eq!(view["reference"]["digest"], current.digest);
        assert!(view.get("operator_key").is_none());
        let write = api.client.post(format!("{ORIGIN}{PATH}"))
            .bearer_auth(AUTH).header("Origin", ORIGIN)
            .body(r#"{"principal":"operator","purpose":"execute"}"#).send().await.unwrap();
        assert_eq!(write.status(), StatusCode::METHOD_NOT_ALLOWED);
        let mut db = w.history.db().unwrap();
        assert_eq!(fixture.authority.at_effect(&mut db, &park, Purpose::Execute, Evidence::Unverified, |_, _| {
            panic!("shared bearer reached the effect")
        }), Err(Error::Principal));
        assert!(matches!(parks::status(&db, &park).unwrap(), View::Status(State::Pending)));
    }

    #[test]
    fn gapplan_04_int_missing_signer_and_writable_trust_hold_the_effect() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = tempfile::tempdir().unwrap();
        let (h, park) = setup(scratch.path());
        let fixture = Fixture::new(scratch.path(), WORKSPACE, false);
        let current = fixture.publish(fixture.publication(policy(1, vec![grant()]), WORKSPACE)).unwrap();
        let (_, launch) = registered_launch(&h, JARVIS, "Jarvis");
        let signed = sign(&fixture, &park, &current, Principal::Bot { id: JARVIS.into(), launch: launch.clone() },
            Purpose::Execute, "no-enrollment");
        let mut db = h.db().unwrap();
        assert_eq!(fixture.authority.at_effect(&mut db, &park, Purpose::Execute, Evidence::Bot {
            launch: &launch, signed: &signed,
        }, |_, _| panic!("unenrolled delegate reached the effect")), Err(Error::Principal));
        let trust = scratch.path().join(WORKSPACE).join("trust.json");
        fs::set_permissions(trust, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(matches!(fixture.authority.inspect(), Inspection::Held { reason: Error::Unavailable }));
    }

    #[test]
    fn gapplan_04_int_journal_v55_fresh_upgrade_and_reopen() {
        fn assert_v55(db: &Connection) {
            assert_eq!(schema(db), history::latest_version());
            let versions: i64 = db.query_row("SELECT count(*) FROM fleet_policy_versions", [], |r| r.get(0)).unwrap();
            assert_eq!(versions, 0);
        }
        let scratch = tempfile::tempdir().unwrap();
        let fresh = History::open_at(&scratch.path().join("fresh")).unwrap();
        assert_v55(&fresh.db().unwrap());

        let data = scratch.path().join("upgrade");
        fs::DirBuilder::new().mode(0o700).create(&data).unwrap();
        let file = data.join("workspace.sqlite3");
        OpenOptions::new().create_new(true).write(true).mode(0o600).open(&file).unwrap();
        let mut old = history::connection(&file).unwrap();
        for migration in &history::migrations()[..54] {
            old.execute_batch(migration).unwrap();
        }
        assert_eq!(schema(&old), 54);
        let park = parks::file(&old, "seed-park", &manifest()).unwrap();
        jobs_fixture::seed_legacy_owner(&old);
        let job = jobs_fixture::submit_fixture(&mut old, "seed-v54");
        assert_eq!(jobs_fixture::dispatch(&mut old, &job), jobs::Dispatch::Recorded);
        let event = jobs::finish(&mut old, &job.id, jobs_fixture::ATTEMPT, &jobs_fixture::success()).unwrap();
        let outbox: i64 = old.query_row(
            "INSERT INTO bot_outbox(bot,text,cause,created_ms,give_up_ms)
             VALUES (?1,'Fixture completion','outcome',1,2) RETURNING id",
            [jobs_fixture::OWNER],
            |row| row.get(0),
        ).unwrap();
        old.execute(
            "INSERT INTO job_deliveries(job_id,attempt,outbox,state,blocker)
             VALUES (?1,?2,?3,'uncertain','fixture blocker')",
            params![job.id, jobs_fixture::ATTEMPT, outbox],
        ).unwrap();
        drop(old);

        // Exercise the same bounded lock-contention retry used by the crash fixtures.
        let lock = OpenOptions::new().create_new(true).write(true).mode(0o600)
            .open(data.join("workspace.lock")).unwrap();
        lock.lock().unwrap();
        assert!(History::open_at(&data).is_err());
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            drop(lock);
        });
        for _ in 0..3 {
            let reopened = reopen_journal(&data);
            let db = reopened.db().unwrap();
            assert_v55(&db);
            assert!(matches!(parks::status(&db, &park).unwrap(), View::Status(State::Pending)));
            let existing = jobs::status(&db, &job.id).unwrap().unwrap().completion.unwrap();
            assert_eq!(existing.owner_bot_id, event.owner_bot_id);
            assert_eq!(existing.exit.result.unwrap().reference, "fixture-result");
            let delivery: (i64, String) = db.query_row(
                "SELECT outbox,blocker FROM job_deliveries WHERE job_id=?1 AND state='uncertain'",
                [&job.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap();
            assert_eq!(delivery, (outbox, "fixture blocker".into()));
        }
        release.join().unwrap();
    }
}

mod park_decisions;

mod worker_hosts;

mod detached_attempts;

mod managed_jobs;

#[test]
fn gapplan_11_int_v57_fresh_and_seeded_v56_reopen_preserve_rows() {
    let scratch = tempfile::tempdir().unwrap();
    let directory = scratch.path().join("upgrade");
    fs::DirBuilder::new().mode(0o700).create(&directory).unwrap();
    let db_file = directory.join("workspace.sqlite3");
    OpenOptions::new().create_new(true).write(true).mode(0o600).open(&db_file).unwrap();
    let mut old = history::connection(&db_file).unwrap();
    for migration in &history::migrations()[..56] {
        old.execute_batch(migration).unwrap();
    }
    assert_eq!(schema(&old), 56);
    jobs_fixture::seed_legacy_owner(&old);
    let job = jobs_fixture::submit_fixture(&mut old, "existing-v56-job");
    let park = parks::file(&old, "existing-v56-park", &manifest()).unwrap();
    parks::decide(&mut old, &park, decision(Source::Human), parks::Change::Hold).unwrap();
    drop(old);
    for (path, seeded) in [(scratch.path().join("fresh"), false), (directory, true)] {
        for _ in 0..3 {
            let history = reopen_journal(&path);
            let db = history.db().unwrap();
            assert_eq!(schema(&db), history::latest_version());
            for table in ["job_review_lineages", "job_review_rounds", "job_review_evidence"] {
                assert_eq!(db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get::<_, i64>(0)).unwrap(), 0);
            }
            if seeded {
                assert_eq!(jobs::status(&db, &job.id).unwrap().unwrap().status, "queued");
                assert_eq!(parks::status(&db, &park).unwrap(), View::Status(State::Held));
                assert!(db.execute("DELETE FROM parks WHERE id=?1", [&park.id]).is_err());
                assert!(db.execute("DELETE FROM park_decisions WHERE park_id=?1", [&park.id]).is_err());
                assert!(db.execute(
                    "INSERT OR REPLACE INTO park_decisions SELECT * FROM park_decisions WHERE park_id=?1",
                    [&park.id],
                ).is_err());
            }
        }
    }
}

#[test]
fn gapplan_11_int_killed_during_rollback_preserves_intent_without_replay() {
    const ROLLBACK_FIXTURE: &str = "SWARMHUB_GAPPLAN_11_ROLLBACK_FIXTURE_ROOT";
    if let Some(root) = std::env::var_os(ROLLBACK_FIXTURE) {
        let root = Path::new(&root);
        let history = reopen_journal(&root.join("journal"));
        let mut db = history::connection(history.file()).unwrap();
        let park = ParkRef {
            id: "park".into(),
            manifest_digest: db.query_row("SELECT manifest_digest FROM parks WHERE id='park'", [], |row| row.get(0)).unwrap(),
        };
        struct CrashRollback<'a> {
            marker: MarkerFile<'a, fn()>,
            applied: std::cell::Cell<bool>,
        }
        impl Adapter for CrashRollback<'_> {
            fn observe(&self) -> io::Result<Marker> {
                if self.applied.get() {
                    return Err(io::Error::other("fixture lost readback"));
                }
                self.marker.observe()
            }

            fn apply(&self, expected: &Marker, replacement: &Marker) -> Step {
                let step = self.marker.apply(expected, replacement);
                self.applied.set(true);
                step
            }

            fn rollback(&self, expected: &Marker, replacement: &Marker) -> Step {
                assert_eq!(self.marker.rollback(expected, replacement), Step::Exit(0));
                fs::write(self.marker.project.join("rolling-back"), []).unwrap();
                let _ = io::stdin().read_exact(&mut [0]);
                panic!("the executor should have been killed");
            }
        }
        let adapter = CrashRollback {
            marker: MarkerFile { project: &root.join("project"), after_apply: || {} },
            applied: std::cell::Cell::new(false),
        };
        parks::execute(&mut db, &park, decision(Source::Human), &adapter).unwrap();
        panic!("the executor returned before it was killed");
    }

    let scratch = tempfile::tempdir().unwrap();
    let (history, park) = setup(scratch.path());
    drop(history);
    let project = scratch.path().join("project");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "fleet_tests::gapplan_11_int_killed_during_rollback_preserves_intent_without_replay"])
        .env(ROLLBACK_FIXTURE, scratch.path())
        .stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + WAIT;
    while !project.join("rolling-back").exists()
        && Instant::now() < deadline && child.try_wait().unwrap().is_none()
    {
        thread::sleep(Duration::from_millis(10));
    }
    let killed = child.kill();
    let exit = child.wait().unwrap();
    killed.unwrap();
    assert_eq!(exit.signal(), Some(libc::SIGKILL));
    assert!(project.join("rolling-back").exists());
    let history = reopen_journal(&scratch.path().join("journal"));
    let mut db = history.db().unwrap();
    let (apply, intent, receipt): (String, String, Option<String>) = db.query_row(
        "SELECT apply_step,rollback_intent,receipt FROM park_executions WHERE park_id=?1",
        [&park.id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(apply, r#"{"Exit":0}"#);
    assert_eq!(intent, r#"{"after_apply":null}"#);
    assert_eq!(receipt, None);
    let adapter = MarkerFile { project: &project, after_apply: || {} };
    assert_eq!(adapter.observe().unwrap(), marker("old"));
    assert_eq!(parks::execute(&mut db, &park, decision(Source::Backstop), &adapter).unwrap(),
        View::Status(State::Reconciliation));
    assert_eq!(adapter.apply_count(), 1);
}

mod outbound_drafts;
mod project_notes;
#[path = "fleet_tests/outbound_delivery.rs"]
mod outbound_delivery;

mod team_registration;
mod bot_final_status;
mod current_turn_files;
mod history_contention;
mod acknowledge;
mod fleet_stalls;
mod helper_results;
mod helper_worktrees;
mod secret_messages;
mod session_metrics;
mod quiet_tells;
mod merged_notices;
mod sibling_coalescing;
mod quota_replies;
