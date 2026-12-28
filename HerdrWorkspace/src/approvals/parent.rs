//! What a parent bot may approve for its own helper without the person.
//!
//! Only what is recognized here passes: calls that only read, edits and plain deletions inside the helper's own
//! worktree, and plain local build or test commands. Everything else stays with the person: other deletions,
//! deployments, pushes, messages, spending, secrets, and whatever this does not know. Refusing is always allowed.

use super::{
    helper_auto_decision, is_sensitive_path, is_verified_antigravity_shell_tool, normalize_antigravity_command,
    path_within_cwd,
};
use crate::helpers::worktree::{FOLDER, Plan};
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(super) const UNKNOWN: &str = "Only the person can approve this. A parent bot may approve calls that only read, edits inside the helper's own worktree, and plain local build or test commands. Pushes, deployments, messages, spending and anything unrecognized stay with the person.";
pub(super) const DELETION: &str = "Only the person can approve this deletion. A parent bot may approve one plain `rm` with literal paths inside the helper's own worktree.";
pub(super) const SECRET: &str = "Only the person can approve this: it names a place for passwords, keys, tokens or other secrets.";

/// A helper's request as the approval desk holds it.
#[derive(Clone, Copy)]
pub(super) struct Request<'a> {
    pub tool: &'a str,
    pub provider: &'a str,
    pub cwd: &'a str,
    pub arguments: &'a str,
    /// The worktree the helper was told to make, when it was given one.
    pub worktree: Option<&'a Plan>,
}

/// Whether a parent bot may approve this, or why only the person can. It looks at files, so it belongs on a
/// blocking thread.
pub(super) fn may_approve(request: &Request<'_>) -> Result<(), &'static str> {
    let Request { tool, provider, cwd, arguments, .. } = *request;
    if helper_auto_decision(tool, cwd, arguments).is_some() || crate::read_only::only_reads(tool, cwd, arguments) {
        return Ok(());
    }
    if is_sensitive_path(cwd) {
        return Err(SECRET);
    }
    match tool {
        "Write" | "Edit" | "MultiEdit" => edit(request, "file_path"),
        "write_to_file" | "replace_file_content" | "multi_replace_file_content" => edit(request, "TargetFile"),
        "Bash" => shell(request, arguments),
        _ if provider == "Antigravity CLI" && is_verified_antigravity_shell_tool(tool) => {
            shell(request, &normalize_antigravity_command(arguments).ok_or(UNKNOWN)?)
        }
        _ => Err(if is_sensitive_path(arguments) { SECRET } else { UNKNOWN }),
    }
}

/// The helper's worktree, when it is there and is the very folder it was told to make: a link in its place could
/// lead anywhere.
fn own_worktree(plan: &Plan) -> Option<PathBuf> {
    let real = fs::canonicalize(plan.path()).ok()?;
    let expected = fs::canonicalize(&plan.repo).ok()?.join(FOLDER).join(&plan.dir);
    (real == expected && real.is_dir()).then_some(real)
}

fn edit(request: &Request<'_>, field: &str) -> Result<(), &'static str> {
    let input: Value = serde_json::from_str(request.arguments).map_err(|_| UNKNOWN)?;
    // A second path could be the one that is really written.
    let paths = ["file_path", "TargetFile", "path", "AbsolutePath", "notebook_path"];
    if paths.iter().any(|other| *other != field && input.get(*other).is_some()) {
        return Err(UNKNOWN);
    }
    let path = input.get(field).and_then(Value::as_str).ok_or(UNKNOWN)?;
    let folder = fs::canonicalize(request.cwd).map_err(|_| UNKNOWN)?;
    inside_worktree(request, &folder, path)
}

/// Whether `raw`, seen from `folder`, is something inside the helper's worktree that is its to change.
fn inside_worktree(request: &Request<'_>, folder: &Path, raw: &str) -> Result<(), &'static str> {
    if is_sensitive_path(raw) {
        return Err(SECRET);
    }
    // Joined to a folder, these would no longer be seen at the start.
    if raw.is_empty() || raw.starts_with('~') {
        return Err(UNKNOWN);
    }
    let root = request.worktree.and_then(own_worktree).ok_or(UNKNOWN)?;
    let full = folder.join(raw);
    let (Some(root_text), Some(full)) = (root.to_str(), full.to_str()) else {
        return Err(UNKNOWN);
    };
    let real = path_within_cwd(root_text, full).ok_or(UNKNOWN)?;
    let below = real.strip_prefix(&root).map_err(|_| UNKNOWN)?;
    // What git and the agents read as their own settings could run or allow other things.
    let settings = |part: &str| {
        matches!(
            part,
            ".git" | ".claude" | ".codex" | ".gemini" | ".agents" | ".mcp.json" | ".swarmhub-workspace" | ".swarmhub-worktrees"
        )
    };
    let own = !below.as_os_str().is_empty()
        && !below.components().any(|part| settings(&part.as_os_str().to_string_lossy().to_ascii_lowercase()));
    own.then_some(()).ok_or(UNKNOWN)
}

fn shell(request: &Request<'_>, input: &str) -> Result<(), &'static str> {
    // An unknown field, such as a request to leave the sandbox, is the person's to judge.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Shell {
        command: String,
        #[serde(rename = "description")]
        _description: Option<String>,
        #[serde(rename = "timeout")]
        _timeout: Option<u64>,
        #[serde(alias = "cwd")]
        workdir: Option<String>,
        #[serde(default, rename = "run_in_background")]
        _background: bool,
    }
    let call: Shell = serde_json::from_str(input).map_err(|_| UNKNOWN)?;
    if is_sensitive_path(&call.command) {
        return Err(SECRET);
    }
    let removes = call
        .command
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|word| matches!(word, "rm" | "rmdir" | "unlink" | "-delete"));
    let unknown = if removes { DELETION } else { UNKNOWN };
    if call.workdir.is_some_and(|dir| dir != request.cwd) {
        return Err(unknown);
    }
    let plain = crate::read_only::plain_command(&call.command).ok_or(unknown)?;
    let folder = Path::new(request.cwd).join(plain.folder.as_deref().unwrap_or("."));
    let folder = fs::canonicalize(folder).ok().filter(|folder| folder.is_dir()).ok_or(unknown)?;
    if folder.to_str().is_none_or(is_sensitive_path) {
        return Err(SECRET);
    }
    let words: Vec<&str> = plain.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["rm" | "/bin/rm", args @ ..] => deletion(request, &folder, args, "dfrRv"),
        ["rmdir" | "/bin/rmdir", args @ ..] => deletion(request, &folder, args, "v"),
        [program, args @ ..] if builds_or_tests(program, args) && builds_here(request, &folder) => Ok(()),
        _ => Err(unknown),
    }
}

fn deletion(request: &Request<'_>, folder: &Path, args: &[&str], flags: &str) -> Result<(), &'static str> {
    let mut targets = 0;
    let mut options = true;
    for arg in args {
        if options && *arg == "--" {
            options = false;
        } else if options && arg.len() > 1 && arg.starts_with('-') {
            if !arg[1..].chars().all(|flag| flags.contains(flag)) {
                return Err(DELETION);
            }
        } else {
            inside_worktree(request, folder, arg).map_err(|why| if why == SECRET { SECRET } else { DELETION })?;
            targets += 1;
        }
    }
    if targets == 0 { Err(DELETION) } else { Ok(()) }
}

/// A build runs what is in its folder. That is the helper's own worktree, or without one some repository.
fn builds_here(request: &Request<'_>, folder: &Path) -> bool {
    match request.worktree {
        Some(plan) => own_worktree(plan).is_some_and(|root| folder.starts_with(root)),
        None => {
            let temp = fs::canonicalize(std::env::temp_dir()).ok();
            folder.ancestors().any(|dir| {
                dir.parent().is_some()
                    && temp.as_deref() != Some(dir)
                    && dir != std::env::temp_dir()
                    && (dir.join(".git/HEAD").is_file() || dir.join(".git").is_file())
            })
        }
    }
}

/// The forms of a few programs that only build or test. A flag that is not listed makes the command unknown: it
/// could name another project, another program to run, or a place to write to.
fn builds_or_tests(program: &str, args: &[&str]) -> bool {
    const SCRIPTS: &[&str] = &["build", "check", "lint", "test", "type-check", "typecheck"];
    match (program, args) {
        ("cargo", [command, args @ ..]) => {
            let end = args.iter().position(|arg| *arg == "--").unwrap_or(args.len());
            let (own, rest) = (&args[..end], args.get(end + 1..).unwrap_or_default());
            let test = matches!(*command, "test" | "t");
            (test || matches!(*command, "build" | "b" | "check" | "c" | "clippy" | "fmt"))
                && known(
                    own,
                    &[
                        "--all", "--all-features", "--all-targets", "--benches", "--bins", "--check", "--examples", "--frozen",
                        "--lib", "--locked", "--no-default-features", "--no-fail-fast", "--no-run", "--offline", "--quiet",
                        "--release", "--tests", "--verbose", "--workspace", "-q", "-v", "-vv",
                    ],
                    &[
                        "--bench", "--bin", "--example", "--exclude", "--features", "--jobs", "--message-format", "--package",
                        "--profile", "--test", "-F", "-j", "-p",
                    ],
                    test,
                )
                && known(
                    rest,
                    &["--check", "--exact", "--ignored", "--include-ignored", "--list", "--nocapture", "--quiet", "-q"],
                    &["--skip", "--test-threads", "-A", "-D", "-W"],
                    test,
                )
        }
        ("swift", ["build" | "test", args @ ..]) => known(
            args,
            &["--build-tests", "--parallel", "--quiet", "--skip-build", "--verbose", "-q", "-v"],
            &["--configuration", "--filter", "--jobs", "--product", "--skip", "--target", "-c", "-j"],
            false,
        ),
        ("go", ["build" | "test" | "vet", args @ ..]) => {
            known(args, &["-race", "-short", "-v"], &["-count", "-p", "-run", "-timeout"], true)
        }
        ("npm" | "pnpm" | "yarn" | "bun", ["test"]) => true,
        ("npm" | "pnpm" | "yarn" | "bun", ["run", script]) => SCRIPTS.contains(script),
        ("make", targets) => !targets.is_empty() && targets.iter().all(|target| SCRIPTS.contains(target)),
        ("tsc", ["--noEmit"]) => true,
        ("node", ["--test", files @ ..]) => known(files, &[], &[], true),
        ("python" | "python3", ["-m", "pytest", args @ ..]) => builds_or_tests("pytest", args),
        ("pytest", args) => {
            known(args, &["--ff", "--lf", "-q", "-s", "-v", "-vv", "-x"], &["--maxfail", "--tb", "-k", "-m", "-n"], true)
        }
        ("python" | "python3", ["-m", "unittest", args @ ..]) => known(args, &["-f", "-q", "-v"], &["-k"], true),
        _ => false,
    }
}

/// Whether every argument is a listed flag, a listed flag with a plain value, or (with `names`) a plain name.
fn known(args: &[&str], flags: &[&str], valued: &[&str], names: bool) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let fine = if !arg.starts_with('-') {
            names && plain(arg)
        } else if let Some((flag, value)) = arg.split_once('=') {
            valued.contains(&flag) && plain(value)
        } else {
            flags.contains(arg) || (valued.contains(arg) && args.next().is_some_and(|value| plain(value)))
        };
        if !fine {
            return false;
        }
    }
    true
}

/// A name, a number, or a path that stays below its folder.
fn plain(value: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        && value.chars().all(|c| c.is_ascii_alphanumeric() || "_-.,:/ ".contains(c))
        && !value.split('/').any(|part| part == "..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Place {
        _scratch: tempfile::TempDir,
        plan: Plan,
        /// The helper's worktree.
        own: PathBuf,
    }

    fn place() -> Place {
        let scratch = tempfile::tempdir().unwrap();
        let repo = fs::canonicalize(scratch.path()).unwrap().join("repo");
        let plan = Plan { repo: repo.clone(), dir: "sub-abc123".into(), branch: "helper/sub".into() };
        let own = plan.path();
        for dir in [repo.join(".git"), repo.join("src"), own.join("src"), own.join(".claude"), own.join("target/debug")] {
            fs::create_dir_all(dir).unwrap();
        }
        for file in [repo.join(".git/HEAD"), repo.join("src/main.rs"), own.join("src/main.rs"), own.join(".git"), own.join("a b.txt")] {
            fs::write(file, "x\n").unwrap();
        }
        std::os::unix::fs::symlink(repo.join("src"), own.join("link")).unwrap();
        Place { _scratch: scratch, plan, own }
    }

    impl Place {
        fn ask(&self, tool: &str, input: Value) -> Result<(), &'static str> {
            self.ask_from(&self.own, Some(&self.plan), tool, input)
        }

        fn ask_from(&self, cwd: &Path, worktree: Option<&Plan>, tool: &str, input: Value) -> Result<(), &'static str> {
            let arguments = input.to_string();
            let provider = "Claude Code";
            may_approve(&Request { tool, provider, cwd: cwd.to_str().unwrap(), arguments: &arguments, worktree })
        }

        fn run(&self, command: &str) -> Result<(), &'static str> {
            self.ask("Bash", json!({"command": command, "description": "Do it", "timeout": 60_000}))
        }
    }

    #[test]
    fn a_parent_may_approve_edits_only_inside_the_helpers_own_worktree() {
        let place = place();
        let edit = |path: &Path| place.ask("Edit", json!({"file_path": path, "old_string": "x", "new_string": "y"}));
        assert_eq!(edit(&place.own.join("src/main.rs")), Ok(()));
        assert_eq!(edit(&place.own.join("src/new/file.rs")), Ok(()));
        assert_eq!(edit(Path::new("src/main.rs")), Ok(()));
        assert_eq!(place.ask("Write", json!({"file_path": place.own.join("new.rs"), "content": "x"})), Ok(()));
        assert_eq!(place.ask("write_to_file", json!({"TargetFile": place.own.join("new.rs")})), Ok(()));
        for outside in [
            place.plan.repo.join("src/main.rs"),
            place.own.join("../other/a.rs"),
            place.own.join("link/main.rs"),
            place.own.clone(),
            place.own.join(".git"),
            place.own.join(".claude/settings.json"),
            place.own.join(".CLAUDE/settings.json"),
            place.own.join(".mcp.json"),
            PathBuf::from("/etc/hosts"),
            PathBuf::from("~/a.rs"),
        ] {
            assert_eq!(edit(&outside), Err(UNKNOWN), "{outside:?}");
        }
        assert_eq!(edit(&place.own.join(".env")), Err(SECRET));
        assert_eq!(edit(&place.own.join("id_ed25519")), Err(SECRET));
        let two = json!({"file_path": place.own.join("a.rs"), "path": "/etc/hosts"});
        assert_eq!(place.ask("Write", two), Err(UNKNOWN));
        assert_eq!(place.ask("Write", json!({"content": "x"})), Err(UNKNOWN));
        assert_eq!(place.ask("NotebookEdit", json!({"notebook_path": place.own.join("a.ipynb")})), Err(UNKNOWN));

        // Without a worktree of its own there is nothing the helper alone may change.
        let file = json!({"file_path": place.own.join("src/main.rs")});
        assert_eq!(place.ask_from(&place.own, None, "Edit", file), Err(UNKNOWN));
    }

    #[test]
    fn a_link_in_place_of_the_worktree_is_not_the_worktree() {
        let place = place();
        let mut plan = place.plan.clone();
        plan.dir = "linked".into();
        std::os::unix::fs::symlink(&place.plan.repo, plan.path()).unwrap();
        let file = json!({"file_path": place.plan.repo.join("src/main.rs")});
        assert_eq!(place.ask_from(&place.plan.repo, Some(&plan), "Edit", file), Err(UNKNOWN));
        let test = json!({"command": "cargo test"});
        assert_eq!(place.ask_from(&place.plan.repo, Some(&plan), "Bash", test), Err(UNKNOWN));
    }

    #[test]
    fn a_parent_may_approve_only_literal_deletions_inside_the_helpers_worktree() {
        let place = place();
        let own = place.own.to_str().unwrap();
        for command in [
            "rm src/main.rs".to_owned(),
            "rm -f 'a b.txt' src/main.rs".to_owned(),
            "rm -rf -- target/debug".to_owned(),
            "rmdir target/debug".to_owned(),
            format!("rm -rf {own}/target"),
            format!("cd {own}/target && rm -rf debug 2>/dev/null"),
        ] {
            assert_eq!(place.run(&command), Ok(()), "{command}");
        }
        let repo = place.plan.repo.to_str().unwrap();
        for command in [
            format!("rm {repo}/src/main.rs"),
            format!("rm -rf {own}"),
            format!("cd {repo} && rm src/main.rs"),
            "rm -rf .".to_owned(),
            "rm -rf ../other".to_owned(),
            "rm link/main.rs".to_owned(),
            "rm .git".to_owned(),
            "rm -rf .claude".to_owned(),
            "rm -rf /".to_owned(),
            "rm -rf ~/work".to_owned(),
            "rm -rf $DIR".to_owned(),
            "rm src/*".to_owned(),
            "rm --no-preserve-root src/main.rs".to_owned(),
            "rm -f".to_owned(),
            "rmdir -p target/debug".to_owned(),
            "rm src/main.rs && git push".to_owned(),
            "sudo rm src/main.rs".to_owned(),
            "find . -name x -delete".to_owned(),
            "find . -name x -exec rm {} +".to_owned(),
        ] {
            assert_eq!(place.run(&command), Err(DELETION), "{command}");
        }
        assert_eq!(place.run("rm .env"), Err(SECRET));
    }

    #[test]
    fn a_parent_may_approve_plain_local_builds_and_tests() {
        let place = place();
        let own = place.own.to_str().unwrap();
        for command in [
            "cargo test".to_owned(),
            "cargo test --locked -p herdr approvals::parent -- --nocapture --test-threads=1".to_owned(),
            "cargo clippy --all-targets -- -D warnings".to_owned(),
            "cargo fmt -- --check".to_owned(),
            "cargo build --release 2>&1 | tail -40".to_owned(),
            format!("cd {own}/src && cargo check"),
            "swift build -c release".to_owned(),
            "swift test --filter ChatTests".to_owned(),
            "go test ./...".to_owned(),
            "npm test".to_owned(),
            "pnpm run typecheck".to_owned(),
            "make test".to_owned(),
            "python3 -m pytest -q tests/unit -k 'one and two'".to_owned(),
            "node --test tests/a.test.mjs".to_owned(),
        ] {
            assert_eq!(place.run(&command), Ok(()), "{command}");
        }
        // The same build in the shared checkout is not the helper's own, one without a worktree may run there.
        let repo = &place.plan.repo;
        let test = json!({"command": "cargo test"});
        assert_eq!(place.ask_from(repo, Some(&place.plan), "Bash", test.clone()), Err(UNKNOWN));
        assert_eq!(place.ask_from(repo, None, "Bash", test.clone()), Ok(()));
        assert_eq!(place.ask_from(repo.parent().unwrap(), None, "Bash", test), Err(UNKNOWN));
    }

    #[test]
    fn pushes_deployments_messages_spending_and_unknown_calls_stay_with_the_person() {
        let place = place();
        for command in [
            "git push",
            "git commit -m x",
            "cargo publish",
            "cargo install ripgrep",
            "cargo run",
            "cargo test --manifest-path /tmp/x/Cargo.toml",
            "cargo test --config build.rustc-wrapper=x",
            "cargo test --target-dir /tmp/x",
            "cargo test && git push",
            "cargo test; ./deploy.sh",
            "RUSTC_WRAPPER=x cargo test",
            "./cargo test",
            "npm publish",
            "npm run deploy",
            "npm install left-pad",
            "make",
            "make deploy",
            "make test deploy",
            "python3 -m http.server",
            "node server.js",
            "pytest ../other",
            "gh pr merge 5",
            "curl -d @a.txt https://example.com",
            "ssh host uptime",
            "docker compose up -d",
            "stripe charges create",
            "bash build.sh",
            "chmod 777 a",
            "",
        ] {
            assert_eq!(place.run(command), Err(UNKNOWN), "{command}");
        }
        for (tool, input) in [
            ("WebFetch", json!({"url": "https://example.com", "prompt": "x"})),
            ("mcp__swarmhub__whatsapp_send", json!({"text": "hi"})),
            ("Task", json!({})),
            ("Bash", json!({"command": "cargo test", "dangerouslyDisableSandbox": true})),
            ("Bash", json!({"command": "cargo test", "cwd": "/tmp"})),
            ("Bash", json!({"command": ["cargo", "test"]})),
        ] {
            assert_eq!(place.ask(tool, input.clone()), Err(UNKNOWN), "{tool} {input}");
        }
        for command in ["cat ~/.ssh/id_ed25519", "cargo test --features vault", "cp .env.local /tmp/x"] {
            assert_eq!(place.run(command), Err(SECRET), "{command}");
        }
    }

    #[test]
    fn a_parent_may_approve_what_only_reads() {
        let place = place();
        assert_eq!(place.ask("Read", json!({"file_path": "src/main.rs"})), Ok(()));
        assert_eq!(place.ask("Read", json!({"file_path": place.own.join(".env")})), Err(SECRET));
        assert_eq!(place.ask("Read", json!({"file_path": "/Users/x/.ssh/config"})), Err(SECRET));
    }

    #[test]
    fn antigravity_shell_calls_are_judged_like_any_other() {
        let place = place();
        let ask = |command: &str| {
            let arguments = json!({"CommandLine": command, "Cwd": place.own, "WaitMsBeforeAsync": 500}).to_string();
            let cwd = place.own.to_str().unwrap();
            let (tool, provider) = ("run_command", "Antigravity CLI");
            may_approve(&Request { tool, provider, cwd, arguments: &arguments, worktree: Some(&place.plan) })
        };
        assert_eq!(ask("cargo test"), Ok(()));
        assert_eq!(ask("git push"), Err(UNKNOWN));
        assert_eq!(ask("rm -rf /tmp/x"), Err(DELETION));
    }
}
