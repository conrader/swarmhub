//! `helper start --worktree [BRANCH]`: the helper works in its own git worktree, so helpers started together never
//! share a checkout.
//!
//! The repository belongs to an agent, which may run in a sandbox; the workspace's own process runs outside it. So
//! the workspace never runs git and never deletes anything in that repository: git can run commands the repository's
//! config names (filters, drivers, includes), and an agent can swap folders for symbolic links. The workspace only
//! picks the folder and the branch, and reads plain file metadata without following links. The helper itself, in
//! its own sandbox and under its own approvals:
//! - makes the worktree as its first step: `git worktree add .swarmhub-worktrees/<dir> -b <branch>`;
//! - works and commits there;
//! - removes it before its final answer when it committed nothing and changed nothing, or else keeps it and names
//!   the branch and folder in its answer.
//!
//! `helper_worktrees` remembers each one, so the parent bot is told about a worktree that is still there when the
//! helper has ended (`left_behind`).

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The folder, at the top of the repository, that holds the helpers' worktrees.
pub(crate) const FOLDER: &str = ".swarmhub-worktrees";
const BRANCH_LIMIT: usize = 100;

/// What `--worktree` asked for. Without a branch, the workspace names one after the helper.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Wanted {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) branch: Option<String>,
}

/// Static worktree rules placed in the shared helper prompt prefix before `Task: {task}` so
/// per-helper worktree hashes do not invalidate cross-helper prompt caching.
pub(crate) const RULES: &str = "You work in your own git worktree, so other helpers working at the same time never touch your files. You start in the repository's top folder. Create your assigned worktree folder and branch first (details at the end of this prompt), then work only inside that worktree; if git refuses, say so in your final answer and stop. To keep the folder out of `git status`, add the line `/.swarmhub-worktrees/` to the file `$(git rev-parse --git-common-dir)/info/exclude` if it is not there. Commit your work on your assigned branch; do not switch branches, push or merge, and never use `git stash` (every worktree shares it). Run at most 2 release builds at once on this machine. Before your final answer: if you committed nothing and `git status --porcelain` in your worktree shows nothing, go back to the top folder and remove your worktree and branch; otherwise keep both and name the branch and the folder in your answer.";

/// The worktree a helper is to make for itself.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Plan {
    /// The top of the repository: the folder the helper starts in.
    pub(crate) repo: PathBuf,
    /// The worktree's folder under `.swarmhub-worktrees`.
    pub(crate) dir: String,
    pub(crate) branch: String,
}

impl Plan {
    pub(crate) fn path(&self) -> PathBuf {
        self.repo.join(FOLDER).join(&self.dir)
    }

    /// The `.swarmhub-worktrees/<dir>` path, relative to the repository's top.
    fn relative(&self) -> String {
        format!("{FOLDER}/{}", self.dir)
    }

    /// Per-helper dynamic worktree dir/branch commands appended AFTER `Task: {task}` so unique
    /// worktree hashes do not break the helper prompt prefix. Branch and folder hold only
    /// `[A-Za-z0-9._/-]`, so the commands need no quoting.
    pub(crate) fn assignment(&self) -> String {
        let (dir, branch) = (self.relative(), &self.branch);
        format!(
            "Worktree assignment: First run `git worktree add {dir} -b {branch}`, then work only in {dir}. Commit your work on {branch}. Before your final answer: if you committed nothing and `git status --porcelain` in {dir} shows nothing, go back to the top folder and run `git worktree remove {dir} && git branch -D {branch}`; otherwise keep both and name the branch and the folder in your answer."
        )
    }

    /// Combined static rules + dynamic assignment (kept for tests/callers needing the full text).
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn brief(&self) -> String {
        format!("{RULES} {}", self.assignment())
    }
}

fn has_git(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".git"))
        .is_ok_and(|meta| meta.is_dir() || meta.is_file())
}

fn is_workspace_boundary(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".swarmhub-workspace"))
        .is_ok_and(|meta| meta.is_file() || meta.is_dir())
}

/// The top of the git repository `folder` is in:
/// 1. Walk `folder.ancestors()` for a `.git` entry, stopping at any `.swarmhub-workspace` boundary
///    so a workspace never climbs out into an unrelated parent repository.
/// 2. If no ancestor repository is found within the boundary, check immediate non-hidden,
///    non-symlink child directories for `.git`: auto-select if exactly one exists, or error with
///    `--dir <path>` suggestions if multiple exist.
/// Found from file metadata alone, without following links; git is not run.
pub(crate) fn repo(folder: &Path) -> Result<PathBuf, String> {
    let refused = "This folder is not in a git repository, so a helper cannot get its own worktree here. Leave out --worktree, pass --dir <path>, or run the command in the repository's folder.";
    if !folder.is_absolute() {
        return Err(refused.into());
    }
    for candidate in folder.ancestors() {
        if has_git(candidate) {
            return Ok(candidate.to_path_buf());
        }
        if is_workspace_boundary(candidate) {
            break;
        }
    }
    let mut child_repos = Vec::new();
    if let Ok(entries) = std::fs::read_dir(folder) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            if has_git(&path) {
                child_repos.push(path);
            }
        }
    }
    child_repos.sort();
    match child_repos.len() {
        1 => Ok(child_repos.remove(0)),
        n if n > 1 => {
            let choices = child_repos
                .iter()
                .map(|path| format!("  --dir {}", path.display()))
                .collect::<Vec<_>>()
                .join("\n");
            Err(format!(
                "Multiple git repositories found in {}. Choose one with `--dir <path>`:\n{choices}",
                folder.display()
            ))
        }
        _ => Err(refused.into()),
    }
}

/// Whether git would take `branch` as a new branch name, kept to characters that need no shell quoting.
pub(crate) fn check_branch(branch: &str) -> Result<(), String> {
    let plain = branch
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'));
    let valid = plain
        && !branch.is_empty()
        && branch.len() <= BRANCH_LIMIT
        && !branch.starts_with(['-', '/'])
        && !branch.ends_with(['/', '.'])
        && !branch.ends_with(".lock")
        && !branch.contains("..")
        && !branch.contains("//")
        && branch.split('/').all(|part| !part.starts_with('.'));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "{:?} cannot be the worktree's branch. Use up to {BRANCH_LIMIT} letters, digits and . _ / -, like fix/parser.",
            branch.chars().take(40).collect::<String>()
        ))
    }
}

/// The worktree's folder under `.swarmhub-worktrees`: the helper's name and a piece of its launch key, so a kept
/// worktree of an earlier helper with the same name is never in the way.
pub(crate) fn folder_name(name: &str, key: &str) -> String {
    format!("{name}-{}", key.get(..6).unwrap_or(key))
}

/// The branch a helper gets when `--worktree` names none.
pub(crate) fn default_branch(name: &str, key: &str) -> String {
    format!("helper/{}", folder_name(name, key))
}

/// The worktree a helper named `name`, launch key `key`, is to make in `repo`.
pub(crate) fn plan(repo: PathBuf, name: &str, key: &str, branch: Option<String>) -> Plan {
    Plan {
        repo,
        dir: folder_name(name, key),
        branch: branch.unwrap_or_else(|| default_branch(name, key)),
    }
}

/// Remembers the worktree the helper launch `launch` was told to make.
pub(crate) fn remember(db: &Connection, launch: i64, plan: &Plan) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO helper_worktrees (launch,repo,dir,branch,created_ms) VALUES (?1,?2,?3,?4,?5)",
        params![launch, plan.repo.to_string_lossy(), plan.dir, plan.branch, crate::history::now()],
    )?;
    Ok(())
}

pub(crate) fn remembered(db: &Connection, launch: i64) -> rusqlite::Result<Option<Plan>> {
    db.query_row(
        "SELECT repo,dir,branch FROM helper_worktrees WHERE launch=?1",
        [launch],
        |row| {
            Ok(Plan {
                repo: PathBuf::from(row.get::<_, String>(0)?),
                dir: row.get(1)?,
                branch: row.get(2)?,
            })
        },
    )
    .optional()
}

fn is_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Reads a plain non-symlink file capped at `max_bytes`, returning `None` if missing, symlinked, or too large.
fn read_plain_file(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Joins `rel` onto `base`, verifying none of the intermediate or final segments is a symlink or traversal.
fn safe_join_under(base: &Path, rel: &str) -> Option<PathBuf> {
    let mut cur = base.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        cur.push(part);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
    }
    Some(cur)
}

/// Resolves `(repo_git_dir, common_git_dir)` for `repo` using plain file metadata only (no symlinks, no subprocesses).
fn git_dirs(repo: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = repo.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some((dot_git.clone(), dot_git));
    }
    if !meta.is_file() {
        return None;
    }
    let content = read_plain_file(&dot_git, 4096)?;
    let raw = content.trim().strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    let repo_dir = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        repo.join(raw)
    };
    let repo_meta = std::fs::symlink_metadata(&repo_dir).ok()?;
    if !repo_meta.is_dir() {
        return None;
    }
    let common_dir = if let Some(commondir) = read_plain_file(&repo_dir.join("commondir"), 4096) {
        let rel = commondir.trim();
        let candidate = if Path::new(rel).is_absolute() {
            PathBuf::from(rel)
        } else {
            repo_dir.join(rel)
        };
        if std::fs::symlink_metadata(&candidate)
            .ok()
            .is_some_and(|m| m.is_dir())
        {
            candidate
        } else {
            return None;
        }
    } else {
        repo_dir.clone()
    };
    Some((repo_dir, common_dir))
}

fn resolve_full_ref(common_dir: &Path, full_ref: &str, depth: usize) -> Option<String> {
    if depth > 5 {
        return None;
    }
    if let Some(path) = safe_join_under(common_dir, full_ref)
        && let Some(contents) = read_plain_file(&path, 4096)
    {
        let trimmed = contents.trim();
        if let Some(target) = trimmed.strip_prefix("ref:") {
            return resolve_full_ref(common_dir, target.trim(), depth + 1);
        }
        if is_hex_oid(trimmed) {
            return Some(trimmed.to_ascii_lowercase());
        }
    }
    let packed = read_plain_file(&common_dir.join("packed-refs"), 4 * 1024 * 1024)?;
    for line in packed.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(oid), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if name == full_ref && is_hex_oid(oid) {
            return Some(oid.to_ascii_lowercase());
        }
    }
    None
}

fn resolve_head(repo_git_dir: &Path, common_dir: &Path) -> Option<String> {
    let head = read_plain_file(&repo_git_dir.join("HEAD"), 4096)?;
    let trimmed = head.trim();
    if let Some(target) = trimmed.strip_prefix("ref:") {
        resolve_full_ref(common_dir, target.trim(), 0)
    } else if is_hex_oid(trimmed) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn resolve_base(repo_git_dir: &Path, common_dir: &Path, base: &str) -> Option<String> {
    if is_hex_oid(base) {
        return Some(base.to_ascii_lowercase());
    }
    if base == "HEAD" {
        return resolve_head(repo_git_dir, common_dir);
    }
    resolve_full_ref(common_dir, &format!("refs/heads/{base}"), 0)
        .or_else(|| resolve_full_ref(common_dir, &format!("refs/remotes/origin/{base}"), 0))
        .or_else(|| resolve_full_ref(common_dir, &format!("refs/remotes/{base}"), 0))
        .or_else(|| resolve_full_ref(common_dir, &format!("refs/tags/{base}"), 0))
        .or_else(|| resolve_full_ref(common_dir, base, 0))
}

/// Strict identity for a review. Unlike the informational commit probe, never guess a
/// missing base, accept an ambiguous short name or follow a replaced worktree.
pub(crate) fn review_refs(plan: &Plan, base: &str) -> Option<(String, String)> {
    let path = safe_join_under(&plan.repo, &plan.relative())?;
    let (repo, common) = git_dirs(&plan.repo)?;
    let (wt, wt_common) = git_dirs(&path)?;
    if common.canonicalize().ok()? != wt_common.canonicalize().ok()?
        || wt
            .join(read_plain_file(&wt.join("gitdir"), 4096)?.trim())
            .canonicalize()
            .ok()?
            != path.join(".git").canonicalize().ok()?
        || read_plain_file(&wt.join("HEAD"), 4096)?.trim()
            != format!("ref: refs/heads/{}", plan.branch)
    {
        return None;
    }
    let head = resolve_head(&wt, &common)?;
    let base_oid = if base.starts_with("refs/") {
        resolve_full_ref(&common, base, 0)?
    } else if base == "HEAD" || is_hex_oid(base) {
        resolve_base(&repo, &common, base)?
    } else {
        let mut matches = ["refs/heads/", "refs/remotes/", "refs/tags/"]
            .into_iter()
            .filter_map(|prefix| resolve_full_ref(&common, &format!("{prefix}{base}"), 0));
        let oid = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        oid
    };
    (base_oid != head).then_some((base_oid, head))
}

/// Whether the remembered worktree for `launch` still exists (non-symlink directory) and its branch
/// ref points to a commit different from `base` (or the repository's HEAD when `base` is unresolved).
/// Uses plain symlink-safe file reads only — never spawns any subprocess.
pub(crate) fn has_commits_on_plan(plan: &Plan, base: &str) -> bool {
    let path = plan.path();
    if !std::fs::symlink_metadata(&path)
        .ok()
        .is_some_and(|meta| meta.is_dir())
    {
        return false;
    }
    let Some((repo_git_dir, common_dir)) = git_dirs(&plan.repo) else {
        return false;
    };
    let Some(branch_oid) =
        resolve_full_ref(&common_dir, &format!("refs/heads/{}", plan.branch), 0)
    else {
        return false;
    };
    let base_oid = resolve_base(&repo_git_dir, &common_dir, base)
        .or_else(|| resolve_head(&repo_git_dir, &common_dir));
    base_oid.is_some_and(|base_oid| branch_oid != base_oid)
}

/// Whether the `--worktree` helper `launch` still has its worktree directory and has commits on its
/// branch ahead of `base`.
pub(crate) fn has_commits(db: &Connection, launch: i64, base: &str) -> bool {
    let Some(plan) = remembered(db, launch).ok().flatten() else {
        return false;
    };
    has_commits_on_plan(&plan, base)
}

/// For the parent bot, once the helper launch `launch` has ended: a sentence about its worktree if the folder is
/// still there. Only the folder's own metadata is read; a link in its place does not count.
pub(crate) fn left_behind(db: &Connection, launch: i64) -> Option<String> {
    let plan = remembered(db, launch).ok()??;
    let path = plan.path();
    std::fs::symlink_metadata(&path).ok().filter(|meta| meta.is_dir())?;
    Some(format!(
        "Its git worktree {} on branch {} is still there: review and merge the branch, then remove both with `git worktree remove {}` and `git branch -D {}` from {}. The workspace never removes it: do it yourself once you have checked the branch, also when the helper was stopped or timed out.",
        path.display(),
        plan.branch,
        plan.relative(),
        plan.branch,
        plan.repo.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_outside_git_is_refused_cleanly() {
        let scratch = tempfile::tempdir().unwrap();
        // A shared temporary directory can itself contain a .git entry.
        std::fs::write(scratch.path().join(".swarmhub-workspace"), b"").unwrap();
        let refused = repo(scratch.path()).unwrap_err();
        assert!(refused.contains("not in a git repository") && refused.contains("Leave out --worktree"));
        assert!(repo(Path::new("relative/folder")).is_err());
        assert!(!scratch.path().join(FOLDER).exists());
        // A `.git` that is a link does not make a repository.
        let linked = scratch.path().join("linked");
        std::fs::create_dir(&linked).unwrap();
        std::os::unix::fs::symlink(scratch.path(), linked.join(".git")).unwrap();
        assert!(repo(&linked).is_err());
    }

    #[test]
    fn the_top_of_the_repository_is_found_from_a_folder_inside_it() {
        let scratch = tempfile::tempdir().unwrap();
        let top = scratch.path().join("project");
        std::fs::create_dir_all(top.join(".git")).unwrap();
        std::fs::create_dir_all(top.join("src/deep")).unwrap();
        assert_eq!(repo(&top.join("src/deep")).unwrap(), top);
        // A linked worktree has a `.git` file.
        let other = scratch.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(repo(&other).unwrap(), other);
    }

    #[test]
    fn workspace_boundary_stops_ancestor_climb_into_parent_git_repo() {
        let scratch = tempfile::tempdir().unwrap();
        let outer = scratch.path().join("swarmhub-agents");
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        let agent = outer.join("agent-123");
        std::fs::create_dir_all(agent.join("sub/deep")).unwrap();
        std::fs::write(agent.join(".swarmhub-workspace"), b"").unwrap();
        // Neither the workspace root nor a subdirectory climbs past `.swarmhub-workspace`.
        assert!(repo(&agent).is_err());
        assert!(repo(&agent.join("sub/deep")).is_err());
        // If the workspace root itself has a `.git`, it is still found before stopping.
        let self_repo = outer.join("agent-self");
        std::fs::create_dir_all(self_repo.join(".git")).unwrap();
        std::fs::write(self_repo.join(".swarmhub-workspace"), b"").unwrap();
        assert_eq!(repo(&self_repo).unwrap(), self_repo);
    }

    #[test]
    fn single_child_git_repo_is_auto_selected_ignoring_hidden_and_symlinks() {
        let scratch = tempfile::tempdir().unwrap();
        let outer = scratch.path().join("outer");
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        let workspace = outer.join("agent-ws");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
        // Non-git sibling, hidden git repo, and symlinked git repo are all ignored.
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        std::fs::create_dir_all(workspace.join(".hidden-repo/.git")).unwrap();
        let external = scratch.path().join("external-repo");
        std::fs::create_dir_all(external.join(".git")).unwrap();
        std::os::unix::fs::symlink(&external, workspace.join("linked-repo")).unwrap();
        // Still no valid child repo yet.
        assert!(repo(&workspace).is_err());
        // Add one real child git repo: auto-selected!
        let app = workspace.join("swarmhub");
        std::fs::create_dir_all(app.join(".git")).unwrap();
        assert_eq!(repo(&workspace).unwrap(), app);
    }

    #[test]
    fn multiple_child_git_repos_return_clear_error_with_dir_suggestions() {
        let scratch = tempfile::tempdir().unwrap();
        let workspace = scratch.path().join("agent-ws");
        std::fs::create_dir_all(workspace.join("alpha/.git")).unwrap();
        std::fs::create_dir_all(workspace.join("beta")).unwrap();
        std::fs::write(workspace.join("beta/.git"), "gitdir: /elsewhere\n").unwrap();
        std::fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
        let err = repo(&workspace).unwrap_err();
        assert!(err.contains("Multiple git repositories"), "{err}");
        assert!(err.contains("--dir <path>"), "{err}");
        assert!(err.contains(&format!("--dir {}", workspace.join("alpha").display())), "{err}");
        assert!(err.contains(&format!("--dir {}", workspace.join("beta").display())), "{err}");
    }

    #[test]
    fn a_branch_must_be_a_plain_valid_name() {
        for good in ["fix/parser", "helper/easy-1-001122", "v0.8.155_audit"] {
            assert!(check_branch(good).is_ok(), "{good}");
        }
        for bad in [
            "", "-x", "/x", "two words", "a..b", "x.lock", "end/", "end.", "a//b", ".hidden", "a/.b", "a;rm",
            "$(x)", "a`b`", "a'b", "ünï", &"b".repeat(101),
        ] {
            assert!(check_branch(bad).is_err(), "{bad:?}");
        }
        assert_eq!(default_branch("easy-1", "00112233445566778899aabbccddeeff"), "helper/easy-1-001122");
    }

    #[test]
    fn the_helper_is_told_to_make_and_remove_its_own_worktree() {
        let plan = plan("/repo".into(), "audit", "abcdef0123", None);
        assert_eq!(plan.path(), Path::new("/repo/.swarmhub-worktrees/audit-abcdef"));
        let brief = plan.brief();
        for said in [
            "First run `git worktree add .swarmhub-worktrees/audit-abcdef -b helper/audit-abcdef`",
            "never use `git stash`",
            "at most 2 release builds",
            "`git worktree remove .swarmhub-worktrees/audit-abcdef && git branch -D helper/audit-abcdef`",
            "otherwise keep both and name the branch and the folder in your answer",
        ] {
            assert!(brief.contains(said), "{said}");
        }
        let named = super::plan("/repo".into(), "audit", "abcdef0123", Some("fix/a".into()));
        assert!(named.brief().contains("-b fix/a`"));
    }

    #[test]
    fn a_worktree_still_there_is_reported_and_a_link_is_not() {
        let scratch = tempfile::tempdir().unwrap();
        let history = crate::history::History::open_at(&scratch.path().join("workspace")).unwrap();
        let (record, _) = history.start_launch("core", "audit-t7", "Fixture", None, "{}", "").unwrap().unwrap();
        let repo = scratch.path().join("repo");
        let plan = plan(repo.clone(), "audit", "abcdef0123", None);
        let db = history.db().unwrap();
        assert_eq!(left_behind(&db, record), None);
        remember(&db, record, &plan).unwrap();
        // The helper removed it, or never made it.
        assert_eq!(left_behind(&db, record), None);
        std::fs::create_dir_all(plan.path()).unwrap();
        let note = left_behind(&db, record).unwrap();
        assert!(note.contains("audit-abcdef") && note.contains("helper/audit-abcdef"), "{note}");
        assert!(note.contains("do it yourself once you have checked the branch"), "{note}");
        // A link in its place is not the helper's worktree.
        std::fs::remove_dir(plan.path()).unwrap();
        std::os::unix::fs::symlink(scratch.path(), plan.path()).unwrap();
        assert_eq!(left_behind(&db, record), None);
    }

    #[test]
    fn has_commits_detects_branch_commits_packed_refs_and_rejects_no_commits_or_symlinks() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        let sha_base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let sha_new = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        std::fs::create_dir_all(repo.join(".git/refs/heads/helper")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(repo.join(".git/refs/heads/main"), format!("{sha_base}\n")).unwrap();

        let plan = plan(repo.clone(), "coder", "1122334455", None);
        // 1. Worktree directory absent -> false even if branch ref exists.
        std::fs::write(
            repo.join(format!(".git/refs/heads/{}", plan.branch)),
            format!("{sha_new}\n"),
        )
        .unwrap();
        assert!(!has_commits_on_plan(&plan, "main"));

        // 2. Worktree directory exists and branch differs from main -> true.
        std::fs::create_dir_all(plan.path()).unwrap();
        assert!(has_commits_on_plan(&plan, "main"));

        // 3. Branch equals main (no commits made) -> false.
        std::fs::write(
            repo.join(format!(".git/refs/heads/{}", plan.branch)),
            format!("{sha_base}\n"),
        )
        .unwrap();
        assert!(!has_commits_on_plan(&plan, "main"));

        // 4. Packed-refs base resolution works when loose refs/heads/main is removed.
        std::fs::remove_file(repo.join(".git/refs/heads/main")).unwrap();
        std::fs::write(
            repo.join(".git/packed-refs"),
            format!("# pack-refs with: peeled fully-peeled\n{sha_base} refs/heads/main\n"),
        )
        .unwrap();
        std::fs::write(
            repo.join(format!(".git/refs/heads/{}", plan.branch)),
            format!("{sha_new}\n"),
        )
        .unwrap();
        assert!(has_commits_on_plan(&plan, "main"));

        // 5. Symlink in place of worktree directory is rejected.
        std::fs::remove_dir(plan.path()).unwrap();
        std::os::unix::fs::symlink(scratch.path(), plan.path()).unwrap();
        assert!(!has_commits_on_plan(&plan, "main"));
    }

    /// Code outside `#[cfg(test)] [pub(crate)] mod …` blocks.
    fn without_tests(source: &str) -> String {
        let mut code = String::new();
        let mut rest = source;
        while let Some(at) = ["#[cfg(test)]\nmod ", "#[cfg(test)]\npub(crate) mod "]
            .into_iter()
            .filter_map(|pat| rest.find(pat))
            .min()
        {
            code.push_str(&rest[..at]);
            let open = at + rest[at..].find('{').unwrap();
            let mut depth = 0;
            let mut end = rest.len();
            for (offset, c) in rest[open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + offset + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            rest = &rest[end..];
        }
        code.push_str(rest);
        code
    }

    /// The workspace never runs a program, git included, nor deletes anything for helpers, worktrees or their
    /// follow-ups. The deletes it does make are of its own files, allowed line by line. Only `bots/review_merge.rs`
    /// asks git about a finished review: it reads history and changes nothing.
    #[test]
    fn the_workspace_runs_no_git_and_deletes_nothing_for_worktrees() {
        let sources = [
            ("helpers/worktree.rs", include_str!("worktree.rs")),
            ("helpers.rs", include_str!("../helpers.rs")),
            ("bots/helper_followups.rs", include_str!("../bots/helper_followups.rs")),
            ("helpers/cli.rs", include_str!("cli.rs")),
            ("helpers/matrix.json", include_str!("matrix.json")),
            ("helpers/matrix.rs", include_str!("matrix.rs")),
            ("helpers/native_threads.rs", include_str!("native_threads.rs")),
            ("helpers/policy.rs", include_str!("policy.rs")),
            ("helpers/record.rs", include_str!("record.rs")),
            ("helpers/routes.rs", include_str!("routes.rs")),
            ("helpers/salvage.rs", include_str!("salvage.rs")),
            ("helpers/settings.rs", include_str!("settings.rs")),
            ("helpers/spool.rs", include_str!("spool.rs")),
            ("helpers/tmp.rs", include_str!("tmp.rs")),
        ];
        // Every file in helpers/ is scanned, also one added later.
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/helpers");
        for entry in std::fs::read_dir(folder).unwrap() {
            let name = format!("helpers/{}", entry.unwrap().file_name().to_string_lossy());
            assert!(sources.iter().any(|(known, _)| *known == name), "{name} is not scanned");
        }
        // The workspace's own files: the helper socket, the policy's temporary file, and the spool's request and
        // answer files.
        let allowed = [
            ("helpers.rs", "Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,"),
            ("helpers/policy.rs", "match fs::remove_file(&fresh) {"),
            ("helpers/spool.rs", "let _ = fs::remove_file(file(\"new\"));"),
            ("helpers/spool.rs", "match fs::remove_file(file(\"req\")) {"),
            ("helpers/spool.rs", "let _ = fs::remove_file(path);"),
            // `helper start --review` (cli.rs): `git diff` and the checkout fingerprint run in the agent's own
            // process, the CLI, never in the workspace's; the diff files it removes are its private review copies.
            ("helpers/cli.rs", "let out = std::process::Command::new(\"git\")"),
            ("helpers/cli.rs", "let mut child = std::process::Command::new(\"git\")"),
            ("helpers/cli.rs", "if name.starts_with(\"swarmhub-review-\") && name.ends_with(\".diff\") && std::fs::remove_file(entry.path()).is_ok() {"),
            ("helpers/cli.rs", "} else if name.starts_with(\"review-\") && meta.is_some_and(|m| m.is_dir()) && std::fs::remove_dir_all(entry.path()).is_ok() {"),
            ("helpers/cli.rs", "let _ = std::fs::remove_file(&self.path);"),
            ("helpers/cli.rs", "let _ = std::fs::remove_dir(&self.dir);"),
            // Per-helper validated `helper-tmp/<id>` directory cleanup inside the workspace state dir (`tmp.rs`).
            ("helpers/tmp.rs", "match fs::remove_dir_all(child) {"),
        ];
        let forbidden = [
            "Command::new",
            "Command::from(",
            "process::Command",
            "run_tool(",
            "agent_command(",
            "remove_dir",
            "remove_file",
            "\"git\"",
        ];
        for (name, source) in sources {
            for line in without_tests(source).lines().map(str::trim) {
                if allowed.contains(&(name, line)) {
                    continue;
                }
                for word in forbidden {
                    assert!(!line.contains(word), "{name} uses {word}: {line}");
                }
            }
        }
        // The guard sees what it looks for.
        assert!(without_tests("fn a() { Command::new(\"git\"); }\n#[cfg(test)]\nmod t { fn b() {} }\nfn c() {}")
            .contains("Command::new"));
        assert!(!without_tests("#[cfg(test)]\nmod t { fn b() { remove_dir(); } }\nfn c() {}").contains("remove_dir"));
    }
}
