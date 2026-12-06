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
    assert!(queue.claim(&idle("a")).unwrap().is_none());
}

#[test]
fn fifo_blocks_barging_and_releases_capacity_after_completion_or_cancellation() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    queue.set_cap(1).unwrap();
    let a = idle("a");
    let b = idle("b");
    let first = queue.submit_codex_direct("first", "a", "task").unwrap();
    let second = queue.submit_codex_direct("second", "a", "task").unwrap();
    let third = queue.submit_codex_direct("third", "b", "task").unwrap();

    assert!(queue.claim(&b).unwrap().is_none());
    assert_eq!(queue.claim(&a).unwrap().unwrap().id, first.id);
    assert_eq!(queue.cancel(first.id).unwrap().unwrap().state, State::Dispatching);
    assert!(queue.claim(&a).unwrap().is_none());
    assert_eq!(queue.cancel(second.id).unwrap().unwrap().state, State::Cancelled);
    assert!(queue.claim(&b).unwrap().is_none());
    assert!(queue.reconcile(first.id, &a, Evidence::Accepted).unwrap());
    assert!(queue.reconcile(first.id, &a, Evidence::Completed).unwrap());
    assert!(!queue.reconcile(first.id, &a, Evidence::Completed).unwrap());
    assert_eq!(queue.claim(&b).unwrap().unwrap().id, third.id);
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
        let worker = scope.spawn(|| claim_next(&mut other, &a).unwrap());
        let local = queue.claim(&a).unwrap();
        let remote = worker.join().unwrap();
        assert_ne!(local.is_some(), remote.is_some());
        assert_eq!(local.or(remote).unwrap().id, first.id);
    });
    let mut replacement = a.clone();
    replacement.address.push_str("-replacement");
    replacement.created_ms += 1;
    assert!(claim_next(&mut other, &replacement).unwrap().is_none());
    assert_eq!(queue.cancel(second.id).unwrap().unwrap().state, State::Cancelled);
    assert!(claim_next(&mut other, &b).unwrap().is_some());
}

#[test]
fn restart_holds_ambiguous_dispatches_and_only_matching_evidence_can_release_them() {
    let workspace = FakeWorkspace::new();
    let queue = workspace.queue();
    let runtime = idle("a");
    queue.set_cap(1).unwrap();
    let first = queue.submit_codex_direct("first", "a", "task").unwrap();
    let next = queue.submit_codex_direct("next", "a", "task").unwrap();
    queue.claim(&runtime).unwrap().unwrap();

    let FakeWorkspace { scratch, history } = workspace;
    drop(history);
    let reopened = History::open_at(&scratch.path().join("journal")).unwrap();
    let queue = Queue(&reopened);
    assert_eq!(queue.outstanding().unwrap(), vec![(first.id, runtime.clone())]);
    assert!(queue.claim(&runtime).unwrap().is_none());
    let mut replacement = runtime.clone();
    replacement.launch_key.push_str("-replacement");
    replacement.created_ms += 1;
    assert!(!queue.reconcile(first.id, &replacement, Evidence::Completed).unwrap());
    assert!(queue.reconcile(first.id, &runtime, Evidence::Completed).unwrap());
    let dispatch = queue.claim(&replacement).unwrap().unwrap();
    assert_eq!(dispatch.id, next.id);
    assert!(!queue.reconcile(first.id, &runtime, Evidence::RuntimeExited).unwrap());
    assert!(!queue.reconcile(next.id, &runtime, Evidence::RuntimeExited).unwrap());
    assert!(queue.reconcile(next.id, &replacement, Evidence::RejectedBeforeWrite).unwrap());
    assert_eq!(queue.status(next.id).unwrap().unwrap().state, State::Failed);
}
