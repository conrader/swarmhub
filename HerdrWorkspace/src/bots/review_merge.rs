//! Whether the findings of a review were dealt with before its work reached the main branch, so that no Todo is made
//! for something that shipped already.
//!
//! A review keeps the commit it looked at (`helpers::reviewed_commit`), so this works after the branch and its
//! worktree are gone. The findings count as settled only when the commit is in main **and** later work covers them: a
//! commit the branch got after the review, or a later review of it with `PASS`. A branch merged exactly as it was
//! reviewed may still have the bug. Every doubt leaves the findings open: no repository on this machine, changes that
//! were not committed, a squash merge.

use super::todos::{self, IdleFindings, ReviewVerdict};
use crate::history::{History, StoreError};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const MAIN: [&str; 4] =
    ["refs/heads/main", "refs/remotes/origin/main", "refs/heads/master", "refs/remotes/origin/master"];
/// One git command, and all of them in one round. The desk waits for them.
const GIT_LIMIT: Duration = Duration::from_secs(5);
const ROUND_LIMIT: Duration = Duration::from_secs(20);
/// How far back on main the merge is looked for.
const MAX_MERGES: usize = 5_000;

struct Reviewed {
    todo: i64,
    updated_ms: i64,
    commit: String,
    folder: PathBuf,
    /// The commits of later reviews of the same branch that passed.
    passed: Vec<String>,
}

/// Closes the helper Todos whose findings are settled, just before the sweep would make Todos of them. Git runs
/// between the read and the write, never inside a transaction.
pub(super) fn close_settled(history: &History, now_ms: i64) -> Result<usize, StoreError> {
    let reviewed = {
        let db = history.reader()?;
        if !todos::helper_sweep_due(&db, now_ms)? {
            return Ok(0);
        }
        let mut reviewed = Vec::new();
        for findings in todos::idle_review_findings(&db, now_ms)? {
            reviewed.extend(look_up(&db, &findings)?);
        }
        reviewed
    };
    let until = Instant::now() + ROUND_LIMIT;
    let settled: Vec<(i64, i64, String)> = reviewed
        .iter()
        .take_while(|_| Instant::now() < until)
        .filter_map(|review| Some((review.todo, review.updated_ms, evidence(review)?)))
        .collect();
    if settled.is_empty() {
        return Ok(0);
    }
    super::write(history, |ctx| todos::close_settled_findings(ctx.db, &settled, now_ms))
}

/// What the review behind these findings looked at, if it kept a commit that says all of it.
fn look_up(db: &Connection, findings: &IdleFindings) -> rusqlite::Result<Option<Reviewed>> {
    // The chained review whose verdict counts (`stored_helper_review_verdict`), or the helper is the review itself.
    let chained: Option<(i64, String)> = db
        .prepare_cached(
            "SELECT j.id, j.launch_key
             FROM helper_review_chains c
             JOIN journal j ON j.id = c.review_launch
             JOIN helper_replies r ON r.reply_for = j.launch_key
             WHERE c.source_launch = ?1
             ORDER BY r.id DESC LIMIT 1",
        )?
        .query_row([findings.launch], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let review = match chained {
        Some(review) => Some(review),
        None => db
            .prepare_cached("SELECT id, launch_key FROM journal WHERE id = ?1 AND launch_key IS NOT NULL")?
            .query_row([findings.launch], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?,
    };
    let Some((launch, key)) = review else {
        return Ok(None);
    };
    let Some((commit, branch, folder)) = crate::helpers::reviewed_commit(db, &key) else {
        return Ok(None);
    };
    let mut passed = Vec::new();
    if !branch.is_empty() && !MAIN.contains(&branch.as_str()) {
        let mut later = db.prepare_cached(
            "SELECT j.launch_key, r.text
             FROM bot_state s
             JOIN journal j ON j.launch_key = substr(s.key, length('review_check:') + 1)
             JOIN helper_replies r ON r.reply_for = j.launch_key
             WHERE s.key GLOB 'review_check:*'
               AND instr(s.value, ' ref=' || ?2 || ' ') > 0
               AND j.id > ?1
               AND r.id = (SELECT max(id) FROM helper_replies WHERE reply_for = j.launch_key)
             ORDER BY r.id",
        )?;
        let mut rows = later.query(params![launch, branch])?;
        while let Some(row) = rows.next()? {
            let (key, text): (String, String) = (row.get(0)?, row.get(1)?);
            if todos::parse_review_verdict(&text) == Some(ReviewVerdict::Pass)
                && let Some((commit, _, _)) = crate::helpers::reviewed_commit(db, &key)
            {
                passed.push(commit);
            }
        }
    }
    Ok(Some(Reviewed { todo: findings.id, updated_ms: findings.updated_ms, commit, folder: folder.into(), passed }))
}

/// Why the findings are settled, in words for the closed Todo.
fn evidence(review: &Reviewed) -> Option<String> {
    crate::git_tools::here().ok()?;
    // The worktree of a helper is often removed by now; the repository it was in is above it.
    let git = Git(review.folder.ancestors().find(|folder| folder.is_dir())?);
    MAIN.iter().find_map(|main| settled_in(&git, main, review))
}

fn settled_in(git: &Git<'_>, main: &str, review: &Reviewed) -> Option<String> {
    let commit = review.commit.as_str();
    let tip = git.commit(main)?;
    if !git.has(&tip, commit) {
        return None;
    }
    let name = main.trim_start_matches("refs/heads/").trim_start_matches("refs/remotes/");
    if let Some(passed) = review.passed.iter().find(|passed| git.has(passed, commit) && git.has(&tip, passed)) {
        return Some(format!("a later review of {} passed, and it is in {name}", short(passed)));
    }
    let count = format!("--max-count={MAX_MERGES}");
    let listed = git.says(&["rev-list", "--first-parent", &count, &format!("{commit}..{tip}")])?;
    let line: Vec<&str> = listed.lines().collect();
    // Main's own line, newest first: those with the reviewed commit come first, and the last of them brought it in.
    let with = line.partition_point(|at| git.has(at, commit));
    if with == 0 || with == MAX_MERGES {
        return None;
    }
    let merge = line[with - 1];
    let (before, branch) = (git.commit(&format!("{merge}^1"))?, git.commit(&format!("{merge}^2"))?);
    if git.has(&before, commit) || !git.has(&branch, commit) {
        return None;
    }
    // Commits of the branch itself: bringing it up to date with main fixes nothing.
    let later: u64 = git
        .says(&["rev-list", "--count", "--no-merges", &branch, &format!("^{commit}"), &format!("^{before}")])?
        .parse()
        .ok()?;
    (later > 0).then(|| {
        format!("{} was reviewed, and {name} got it in {} with {later} later commit(s)", short(commit), short(merge))
    })
}

fn short(commit: &str) -> &str {
    commit.get(..8).unwrap_or(commit)
}

/// Reads history and refs of the repository around a folder. No command here looks at files of the checkout, runs a
/// hook or asks a remote.
struct Git<'a>(&'a Path);

impl Git<'_> {
    fn run(&self, args: &[&str]) -> Option<(bool, String)> {
        let mut child = Command::new("git")
            .args(["--no-pager", "--no-optional-locks"])
            .arg("-C")
            .arg(self.0)
            .args(args)
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut out = child.stdout.take()?;
        // Read beside the wait, so a long answer cannot fill the pipe and hold git up.
        let reader = std::thread::spawn(move || {
            let mut said = String::new();
            out.read_to_string(&mut said).map(|_| said)
        });
        let until = Instant::now() + GIT_LIMIT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        };
        let said = reader.join().ok()?.ok()?;
        Some((status.success(), said.trim().to_owned()))
    }

    fn says(&self, args: &[&str]) -> Option<String> {
        self.run(args).filter(|(good, _)| *good).map(|(_, said)| said)
    }

    fn commit(&self, name: &str) -> Option<String> {
        self.says(&["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")])
    }

    /// Whether `commit` is `tip` or in its history. A commit this repository does not know is not.
    fn has(&self, tip: &str, commit: &str) -> bool {
        self.run(&["merge-base", "--is-ancestor", commit, tip]).is_some_and(|(yes, _)| yes)
    }
}

/// A repository with a `main` branch and a reviewed branch `work`, for tests here and in `todos`.
#[cfg(test)]
pub(super) mod fixture {
    use super::*;

    pub(crate) struct Repo(pub tempfile::TempDir);

    impl Repo {
        pub(crate) fn new() -> Self {
            let repo = Self(tempfile::tempdir().unwrap());
            // `init --initial-branch` needs git 2.28.
            repo.git(&["init", "--quiet"]);
            repo.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
            repo.commit("start");
            repo
        }

        pub(crate) fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(self.0.path())
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        /// Commits a new file and gives the commit.
        pub(crate) fn commit(&self, name: &str) -> String {
            std::fs::write(self.0.path().join(name), name).unwrap();
            self.git(&["add", "--all"]);
            self.git(&["commit", "--quiet", "-m", name]);
            self.git(&["rev-parse", "HEAD"])
        }

        /// The reviewed commit of a new branch `work`, which stays checked out.
        pub(crate) fn reviewed(&self) -> String {
            self.git(&["checkout", "--quiet", "-b", "work"]);
            self.commit("work")
        }

        /// Merges `work` into main and deletes it.
        pub(crate) fn merge(&self) {
            self.git(&["checkout", "--quiet", "main"]);
            self.git(&["merge", "--quiet", "--no-ff", "-m", "Merge work", "work"]);
            self.git(&["branch", "--quiet", "-D", "work"]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fixture::Repo, *};

    fn settled(folder: PathBuf, commit: &str, passed: &[&str]) -> Option<String> {
        let passed = passed.iter().map(|commit| (*commit).to_owned()).collect();
        evidence(&Reviewed { todo: 1, updated_ms: 1, commit: commit.to_owned(), folder, passed })
    }

    #[test]
    fn a_merged_branch_with_a_later_commit_settles_the_findings_after_it_is_deleted() {
        let repo = Repo::new();
        let reviewed = repo.reviewed();
        repo.commit("fix");
        repo.merge();
        repo.commit("something else");
        // The helper's worktree is gone too: only its path is known.
        let folder = repo.0.path().join(".swarmhub-worktrees/gone");
        let why = settled(folder, &reviewed, &[]).unwrap();
        assert!(why.starts_with(&reviewed[..8]) && why.ends_with("with 1 later commit(s)"), "{why}");
    }

    #[test]
    fn a_branch_merged_exactly_as_reviewed_keeps_its_findings() {
        let repo = Repo::new();
        let reviewed = repo.reviewed();
        repo.merge();
        repo.commit("something else");
        assert_eq!(settled(repo.0.path().into(), &reviewed, &[]), None);
        // The same commit passed a later review: nothing was wrong with it after all.
        assert!(settled(repo.0.path().into(), &reviewed, &[&reviewed]).unwrap().contains("passed"));
    }

    #[test]
    fn bringing_the_branch_up_to_date_with_main_is_no_fix() {
        let repo = Repo::new();
        let reviewed = repo.reviewed();
        repo.git(&["checkout", "--quiet", "main"]);
        repo.commit("something else");
        repo.git(&["checkout", "--quiet", "work"]);
        repo.git(&["merge", "--quiet", "--no-ff", "-m", "Update", "main"]);
        repo.merge();
        assert_eq!(settled(repo.0.path().into(), &reviewed, &[]), None);
    }

    #[test]
    fn work_that_is_not_known_to_be_in_main_keeps_its_findings() {
        let repo = Repo::new();
        let reviewed = repo.reviewed();
        let fix = repo.commit("fix");
        assert_eq!(settled(repo.0.path().into(), &reviewed, &[&fix]), None, "not merged");

        // A squash merge has other commits.
        repo.git(&["checkout", "--quiet", "main"]);
        repo.git(&["merge", "--quiet", "--squash", "work"]);
        repo.git(&["commit", "--quiet", "-m", "Squashed"]);
        assert_eq!(settled(repo.0.path().into(), &reviewed, &[]), None, "squashed");

        assert_eq!(settled(repo.0.path().into(), &"a".repeat(40), &[]), None, "an unknown commit");
        let elsewhere = tempfile::tempdir().unwrap();
        assert_eq!(settled(elsewhere.path().join("gone"), &reviewed, &[]), None, "no repository");
    }

    #[test]
    fn a_fast_forward_needs_a_later_pass() {
        let repo = Repo::new();
        let reviewed = repo.reviewed();
        let fix = repo.commit("fix");
        repo.git(&["checkout", "--quiet", "main"]);
        repo.git(&["merge", "--quiet", "--ff-only", "work"]);
        assert_eq!(settled(repo.0.path().into(), &reviewed, &[]), None, "main's own commits say nothing about the findings");
        assert!(settled(repo.0.path().into(), &reviewed, &[&fix]).is_some());
    }
}
