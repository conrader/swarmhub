use super::*;

struct FakeWorkspace {
    scratch: tempfile::TempDir,
    history: History,
}

impl FakeWorkspace {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("journal")).unwrap();
        Self { scratch, history }
    }

    fn queue(&self) -> Queue<'_> {
        Queue(&self.history)
    }
}

fn idle(agent: &str) -> IdleCodex {
    IdleCodex {
        agent_id: agent.into(),
        core_id: "fixture-core".into(),
        address: format!("fixture-terminal-{agent}"),
        created_ms: 10,
        launch_key: format!("fixture-launch-{agent}"),
        turn: 4,
    }
}

#[test]
fn off_by_default_and_duplicate_submission_preserves_original_status() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    assert!(matches!(queue.submit_codex_direct("key", "a", "task"), Err(Error::Disabled)));
    queue.set_cap(1).unwrap();
    let first = queue.submit_codex_direct("key", "a", "task").unwrap();
    assert_eq!(queue.submit_codex_direct("key", "a", "task").unwrap(), first);
    assert!(matches!(queue.submit_codex_direct("key", "a", "other"), Err(Error::Conflict)));

    let cancelled = queue.cancel(first.id).unwrap().unwrap();
    assert_eq!(cancelled.state, State::Cancelled);
    assert_eq!(queue.cancel(first.id).unwrap(), Some(cancelled));
    queue.set_cap(0).unwrap();
    assert_eq!(queue.submit_codex_direct("key", "a", "task").unwrap().state, State::Cancelled);
    assert!(queue.claim(&[idle("a")]).unwrap().is_none());
}

#[test]
fn unavailable_head_keeps_its_place_and_eligible_jobs_start_in_sequence() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    queue.set_cap(1).unwrap();
    let first = queue.submit_codex_direct("first", "a", "task").unwrap();
    let second = queue.submit_codex_direct("second", "b", "task").unwrap();
    let third = queue.submit_codex_direct("third", "c", "task").unwrap();
    let a = idle("a");
    let b = idle("b");
    let c = idle("c");

    let dispatch = queue.claim(&[c.clone(), b.clone()]).unwrap().unwrap();
    assert_eq!(dispatch.id, second.id);
    assert_eq!(queue.status(first.id).unwrap(), Some(Status { id: first.id, state: State::Queued }));
    assert!(queue.claim(std::slice::from_ref(&a)).unwrap().is_none());
    assert!(queue.reconcile(second.id, &b, Evidence::Completed).unwrap());
    assert_eq!(queue.claim(&[c.clone(), a.clone()]).unwrap().unwrap().id, first.id);
    assert!(queue.reconcile(first.id, &a, Evidence::Completed).unwrap());
    assert_eq!(queue.claim(&[c]).unwrap().unwrap().id, third.id);
}

#[test]
fn address_alias_is_skipped_until_its_lease_is_released() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    queue.set_cap(3).unwrap();
    let a = idle("a");
    let mut alias = idle("alias");
    alias.address.clone_from(&a.address);
    let b = idle("b");
    let first = queue.submit_codex_direct("first", "a", "task").unwrap();
    let second = queue.submit_codex_direct("second", "alias", "task").unwrap();
    let third = queue.submit_codex_direct("third", "b", "task").unwrap();

    assert_eq!(queue.claim(std::slice::from_ref(&a)).unwrap().unwrap().id, first.id);
    assert_eq!(queue.claim(&[alias.clone(), b]).unwrap().unwrap().id, third.id);
    assert_eq!(queue.status(second.id).unwrap(), Some(Status { id: second.id, state: State::Queued }));
    assert!(queue.reconcile(first.id, &a, Evidence::Completed).unwrap());
    assert_eq!(queue.claim(&[alias]).unwrap().unwrap().id, second.id);
}

#[test]
fn cap_and_per_agent_lease_apply_across_journal_connections() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    let mut other = crate::history::connection(workspace.history.file()).unwrap();
    queue.set_cap(2).unwrap();
    let a = idle("a");
    let b = idle("b");
    let first = queue.submit_codex_direct("first", "a", "task").unwrap();
    let second = queue.submit_codex_direct("second", "a", "task").unwrap();
    queue.submit_codex_direct("third", "b", "task").unwrap();

    std::thread::scope(|scope| {
        let worker = scope.spawn(|| claim_next(&mut other, std::slice::from_ref(&a)).unwrap());
        let local = queue.claim(std::slice::from_ref(&a)).unwrap();
        let remote = worker.join().unwrap();
        assert_ne!(local.is_some(), remote.is_some());
        assert_eq!(local.or(remote).unwrap().id, first.id);
    });
    let mut replacement = a.clone();
    replacement.address.push_str("-replacement");
    replacement.created_ms += 1;
    assert!(claim_next(&mut other, std::slice::from_ref(&replacement)).unwrap().is_none());
    assert_eq!(queue.cancel(second.id).unwrap().unwrap().state, State::Cancelled);
    assert!(claim_next(&mut other, std::slice::from_ref(&b)).unwrap().is_some());
}

#[test]
fn distinct_agents_contend_for_the_final_slot() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    queue.set_cap(2).unwrap();
    let occupied = idle("occupied");
    let running = queue.submit_codex_direct("running", "occupied", "fixture").unwrap();
    assert_eq!(queue.claim(std::slice::from_ref(&occupied)).unwrap().unwrap().id, running.id);
    assert!(queue.reconcile(running.id, &occupied, Evidence::Accepted).unwrap());

    let a = idle("a");
    let b = idle("b");
    let first = queue.submit_codex_direct("first", "a", "fixture").unwrap();
    let second = queue.submit_codex_direct("second", "b", "fixture").unwrap();
    let mut other = crate::history::connection(workspace.history.file()).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let (local, remote) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            barrier.wait();
            claim_next(&mut other, std::slice::from_ref(&b)).unwrap()
        });
        barrier.wait();
        let local = queue.claim(std::slice::from_ref(&a)).unwrap();
        (local, worker.join().unwrap())
    });

    assert_ne!(local.is_some(), remote.is_some());
    let (winner, waiting, waiting_runtime) = match local {
        Some(winner) => {
            assert_eq!(winner.id, first.id);
            (winner, second, b)
        }
        None => {
            let winner = remote.unwrap();
            assert_eq!(winner.id, second.id);
            (winner, first, a)
        }
    };
    let waiting_id = waiting.id;
    assert_eq!(queue.outstanding().unwrap().len(), 2);
    assert_eq!(queue.status(waiting_id).unwrap(), Some(waiting));
    assert!(queue.reconcile(winner.id, &winner.runtime, Evidence::Completed).unwrap());
    assert_eq!(queue.claim(&[waiting_runtime]).unwrap().unwrap().id, waiting_id);
}

#[test]
fn concurrent_address_aliases_share_one_lease_with_capacity_to_spare() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    queue.set_cap(2).unwrap();
    let a = idle("a");
    let mut alias = idle("alias");
    alias.address.clone_from(&a.address);
    let first = queue.submit_codex_direct("first", "a", "fixture").unwrap();
    let second = queue.submit_codex_direct("second", "alias", "fixture").unwrap();
    let snapshot = [alias, a];
    let mut other = crate::history::connection(workspace.history.file()).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let (local, remote) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            barrier.wait();
            claim_next(&mut other, &snapshot).unwrap()
        });
        barrier.wait();
        let local = queue.claim(&snapshot).unwrap();
        (local, worker.join().unwrap())
    });

    assert_ne!(local.is_some(), remote.is_some());
    let winner = local.or(remote).unwrap();
    assert_eq!(winner.id, first.id);
    assert_eq!(queue.outstanding().unwrap(), vec![(first.id, snapshot[1].clone())]);
    let second_id = second.id;
    assert_eq!(queue.status(second_id).unwrap(), Some(second));
    assert!(queue.reconcile(winner.id, &winner.runtime, Evidence::Completed).unwrap());
    assert_eq!(queue.claim(&snapshot).unwrap().unwrap().id, second_id);
}

#[test]
fn restart_holds_ambiguous_dispatches_and_only_matching_evidence_can_release_them() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    let runtime = idle("a");
    queue.set_cap(1).unwrap();
    let first = queue.submit_codex_direct("first", "a", "task").unwrap();
    let next = queue.submit_codex_direct("next", "a", "task").unwrap();
    queue.claim(std::slice::from_ref(&runtime)).unwrap().unwrap();

    let FakeWorkspace { scratch, history } = workspace;
    drop(history);
    let reopened = History::open_at(&scratch.path().join("journal")).unwrap();
    let queue = Queue(&reopened);
    assert_eq!(queue.outstanding().unwrap(), vec![(first.id, runtime.clone())]);
    assert!(queue.claim(std::slice::from_ref(&runtime)).unwrap().is_none());
    let mut replacement = runtime.clone();
    replacement.launch_key.push_str("-replacement");
    replacement.created_ms += 1;
    assert!(!queue.reconcile(first.id, &replacement, Evidence::Completed).unwrap());
    assert!(queue.reconcile(first.id, &runtime, Evidence::Completed).unwrap());
    let dispatch = queue.claim(std::slice::from_ref(&replacement)).unwrap().unwrap();
    assert_eq!(dispatch.id, next.id);
    assert!(!queue.reconcile(first.id, &runtime, Evidence::RuntimeExited).unwrap());
    assert!(!queue.reconcile(next.id, &runtime, Evidence::RuntimeExited).unwrap());
    assert!(queue.reconcile(next.id, &replacement, Evidence::RejectedBeforeWrite).unwrap());
    assert_eq!(queue.status(next.id).unwrap().unwrap().state, State::Failed);
}

#[test]
fn reduced_cap_holds_existing_leases_and_waits_until_below_the_new_limit() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    queue.set_cap(2).unwrap();
    let a = idle("a");
    let b = idle("b");
    let c = idle("c");
    let first = queue.submit_codex_direct("first", "a", "fixture").unwrap();
    let second = queue.submit_codex_direct("second", "b", "fixture").unwrap();
    let third = queue.submit_codex_direct("third", "c", "fixture").unwrap();
    let mut other = crate::history::connection(workspace.history.file()).unwrap();
    assert_eq!(queue.claim(&[b.clone(), a.clone()]).unwrap().unwrap().id, first.id);
    assert_eq!(queue.claim(std::slice::from_ref(&b)).unwrap().unwrap().id, second.id);
    assert!(queue.reconcile(first.id, &a, Evidence::Accepted).unwrap());

    queue.set_cap(1).unwrap();
    assert_eq!(queue.outstanding().unwrap().len(), 2);
    assert!(claim_next(&mut other, std::slice::from_ref(&c)).unwrap().is_none());
    assert!(queue.reconcile(first.id, &a, Evidence::Completed).unwrap());
    assert!(claim_next(&mut other, std::slice::from_ref(&c)).unwrap().is_none());
    assert!(queue.reconcile(second.id, &b, Evidence::Completed).unwrap());
    assert_eq!(claim_next(&mut other, &[c]).unwrap().unwrap().id, third.id);
}

#[test]
fn rollback_keeps_the_previous_schema_version_and_existing_history() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    let (launch_id, _) = workspace.history
        .start_launch("core", "previous-agent", "previous task", None, "codex", "")
        .unwrap().unwrap();
    let previous = crate::history::connection(workspace.history.file()).unwrap();
    let version = |db: &Connection| {
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0)).unwrap()
    };
    let baseline = version(&previous);
    assert!(baseline >= 115);
    queue.set_cap(0).unwrap();
    assert_eq!(queue.status(1).unwrap(), None);
    assert!(queue.outstanding().unwrap().is_empty());
    assert!(!initialized(&previous).unwrap());

    queue.set_cap(2).unwrap();
    let job = queue.submit_codex_direct("first", "a", "fixture").unwrap();
    assert_eq!(version(&previous), baseline);
    crate::history::migrate(&previous, None).unwrap();
    assert!(initialized(&previous).unwrap());
    assert!(workspace.history.start_launch("core", "next-agent", "next task", None, "codex", "")
        .unwrap().unwrap().0 > launch_id);
    assert_eq!(queue.status(job.id).unwrap(), Some(job));
}

#[test]
fn history_refuses_synthetic_version_116_without_changing_the_database_file() {
    let FakeWorkspace { scratch, history } = FakeWorkspace::new();
    let file = history.file().to_path_buf();
    {
        let db = history.db().unwrap();
        let current: u32 = db.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        db.execute_batch(&format!("PRAGMA user_version={};", current + 1)).unwrap();
    }
    drop(history);

    let before = std::fs::read(&file).unwrap();
    let error = History::open_at(&scratch.path().join("journal")).err().unwrap();
    assert_eq!(error.to_string(), "This workspace database was created by a newer version.");
    assert_eq!(std::fs::read(&file).unwrap(), before);
}

#[test]
fn terminal_rows_retain_only_digest_and_ids_survive_row_removal() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    queue.set_cap(1).unwrap();
    let prompt = "fixture payload whose raw bytes must never be written";
    let cancelled = queue.submit_codex_direct("cancelled", "a", prompt).unwrap();
    queue.cancel(cancelled.id).unwrap();
    let completed = queue.submit_codex_direct("completed", "a", prompt).unwrap();
    let a = idle("a");
    queue.claim(std::slice::from_ref(&a)).unwrap().unwrap();
    assert!(queue.reconcile(completed.id, &a, Evidence::Completed).unwrap());
    let failed = queue.submit_codex_direct("failed", "a", prompt).unwrap();
    queue.claim(std::slice::from_ref(&a)).unwrap().unwrap();
    assert!(queue.reconcile(failed.id, &a, Evidence::RejectedBeforeWrite).unwrap());

    let db = workspace.history.db().unwrap();
    let mut query = db.prepare("SELECT prompt_digest FROM agent_fifo ORDER BY id").unwrap();
    let digests = query.query_map([], |row| row.get::<_, Vec<u8>>(0)).unwrap()
        .collect::<rusqlite::Result<Vec<_>>>().unwrap();
    let digest: [u8; 32] = Sha256::digest(prompt.as_bytes()).into();
    assert_eq!(digests, vec![digest.to_vec(); 3]);
    let raw_columns: u32 = db.query_row(
        "SELECT count(*) FROM pragma_table_info('agent_fifo') WHERE name LIKE '%prompt%' AND name != 'prompt_digest'",
        [],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(raw_columns, 0);
    drop(query);
    db.execute("DELETE FROM agent_fifo WHERE id=?1", [failed.id]).unwrap();
    drop(db);

    assert_eq!(queue.submit_codex_direct("completed", "a", prompt).unwrap().state, State::Completed);
    assert!(matches!(queue.submit_codex_direct("completed", "a", "different"), Err(Error::Conflict)));
    assert!(queue.submit_codex_direct("next", "a", prompt).unwrap().id > failed.id);
}
