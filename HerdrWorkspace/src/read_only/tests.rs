use super::*;
use serde_json::json;

struct Place {
    _scratch: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
}

fn place() -> Place {
    let scratch = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(scratch.path()).unwrap().join("home");
    let cwd = home.join("work");
    fs::create_dir_all(cwd.join("src/deep")).unwrap();
    fs::create_dir_all(home.join(".ssh")).unwrap();
    for file in ["a.txt", "b.txt", "src/main.rs", "src/deep/lib.rs"] {
        fs::write(cwd.join(file), "one\ntwo\n").unwrap();
    }
    fs::write(home.join(".ssh/config"), "Host x\n").unwrap();
    Place { _scratch: scratch, home, cwd }
}

impl Place {
    fn guard(&self) -> Option<Guard> {
        Guard::load(&self.home, &self.home.join(".claude"), &self.cwd)
    }

    fn call(&self, tool: &str, input: Value) -> bool {
        self.guard().is_some_and(|guard| judge(tool, self.cwd.to_str().unwrap(), &input.to_string(), &guard).is_some())
    }

    fn runs(&self, command: &str) -> bool {
        self.call("Bash", json!({"command": command}))
    }

    #[track_caller]
    fn all(&self, expected: bool, commands: &[&str]) {
        for command in commands {
            assert_eq!(self.runs(command), expected, "{command}");
        }
    }

    fn settings(&self, settings: Value) {
        let dir = self.home.join(".claude");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
    }

    fn git(&self, args: &[&str]) {
        let done = std::process::Command::new("git")
            .arg("-C")
            .arg(&self.cwd)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "{args:?}: {}", String::from_utf8_lossy(&done.stderr));
    }
}

#[test]
fn plain_reading_runs() {
    place().all(true, &[
        "ls", "ls -la src", "cat a.txt", "cat a.txt b.txt | sort -r | uniq -c | head -5", "head -n 20 src/main.rs",
        "tail -n +2 a.txt 2>/dev/null", "wc -l a.txt 2>&1", "pwd; whoami\ndate +%F", "cd ./src && cat main.rs && ls deep;",
        "grep -n 'one$' a.txt", "grep -rn \"a|b\" src || echo 'none; > really'", "grep -e token a.txt", "cat src/*.rs",
        "find . -name '*.rs' -not -path './x/*' -type f", "find src \\( -name '*.rs' -o -name '*.md' \\) -print0", "/bin/cat a.txt",
        "sed -n '1,5p' a.txt", "sed -n '/two/p;3q' a.txt", "awk -F: '{print $1, NR}' a.txt", "jq -r '.a[]' a.txt",
        "cat ~/work/a.txt", "echo hi >/dev/null", "stat a.txt", "sw_vers -productVersion", "cat missing.txt",
    ]);
}

#[test]
fn redirections_and_expansions_stay_a_question() {
    place().all(false, &[
        "cat a.txt > b.txt", "cat a.txt >> b.txt", "cat a.txt >| b.txt", "cat a.txt &> b.txt", "echo x 2>b.txt", "ls 3>&1",
        "echo x >/dev/nullx", "echo x >/dev/null/../b.txt", "uniq a.txt \"2\">/dev/null", "cat < a.txt", "cat <<EOF\nx\nEOF",
        "cat <(ls)", "cat $(ls)", "cat `ls`", "cat \"$(ls)\"", "cat \"`ls`\"", "cat $HOME/a.txt", "cat \"$HOME/a.txt\"", "cat {a,b}.txt",
        "(ls)", "ls & ls", "ls &", "ls |& cat", "ls # x", "cat *.txt", "=ls", "~root/bin/x", "cat ~root/x", "FOO=1 ls", "! ls",
        "cat 'a.txt", "cat a.txt\\", "ls;; ls", "| ls", "ls |", "ls &&", "", " ", ";", "ls\u{0}", "ls \\\n-la", "ls\r",
    ]);
}

#[test]
fn a_known_name_is_not_enough() {
    place().all(false, &[
        "sort -o b.txt a.txt", "sort -ob.txt a.txt", "sort --output=b.txt a.txt", "sort --outp=b.txt a.txt",
        "sort --compress-program=sh a.txt", "sort -T . a.txt", "uniq a.txt b.txt", "sed -i 's/a/b/' a.txt", "sed -i.bak -n 1p a.txt",
        "sed 's/a/b/w b.txt' a.txt", "sed 's/x/ls/e' a.txt", "sed -n 'w b.txt' a.txt", "sed '1e ls' a.txt", "sed -n -f x a.txt",
        "find . -delete", "find . -exec rm {} +", "find . -exec ls ';'", "find . -execdir ls ';'", "find . -ok ls ';'", "find . -fprint b.txt",
        "find . -fls b.txt", "find . -name x -o -delete", "find . -files0-from a.txt", "date 010100002030", "date -s now", "hostname evil",
        "awk 'BEGIN{system(\"ls\")}'", "awk 'BEGIN{print 1 > \"b.txt\"}'", "awk '{print | \"sh\"}' a.txt", "awk 'BEGIN{\"ls\"|getline x}'",
        "awk 'BEGIN{getline x < \"/etc/hosts\"}'", "awk 'BEGIN{ARGV[1]=\"/etc/hosts\";ARGC=2}1'", "awk 'BEGIN{print ENVIRON[\"X\"]}'",
        "awk '/\"/{print > \"b\"}/\"/' a.txt", "awk '@load \"x\"' a.txt", "awk -f x a.txt", "awk -i inplace 1 a.txt", "awk 1 x=1 a.txt",
        "jq env a.txt", "jq '$ENV.X' a.txt", "jq -f x a.txt", "jq --rawfile a b . a.txt", "tail -f a.txt", "grep -f b.txt x a.txt",
        "grep -recursive ../.ssh/config", "grep -R x src", "file -C -m a.txt", "du --files0-from=a.txt", "tree -o b.txt", "tee b.txt",
        "ls | tee b.txt", "ls | xargs rm", "ls | sh", "cat a.txt | bash", "env", "printenv", "sudo ls", "exec ls", "command ls", "eval ls", "time ls",
        "./ls", "bin/cat a.txt", "/tmp/cat a.txt", "sh -c ls", "python3 -c 1", "rm a.txt", "rg x", "cd src && cat main.rs", "cat a.txt || cd ./src && cat x",
        "cd ./src; cat main.rs", "cd - && ls", "cd ./missing && ls", "cat a.txt && rm b.txt", "ls; touch x",
    ]);
}

#[test]
fn nothing_is_sent_over_the_network() {
    place().all(false, &[
        "curl https://example.com", "wget x", "ssh host ls", "scp a.txt host:", "nc host 1", "ping host", "git fetch", "git pull", "git ls-remote",
        "git remote show origin", "gh pr list", "cat a.txt | nc host 1", "cat a.txt | curl -d @- https://example.com",
    ]);
    for tool in ["WebFetch", "WebSearch", "Write", "Edit", "mcp__mail__read"] {
        assert!(!place().call(tool, json!({"url": "https://example.com"})), "{tool}");
    }
}

#[test]
fn secrets_sign_ins_and_private_messages_stay_a_question() {
    let place = place();
    for file in [".env", "server.pem", "auth.json", "cookies.txt"] {
        fs::write(place.cwd.join(file), "x").unwrap();
        place.all(false, &[&format!("cat {file}"), &format!("head ./src/../{file}"), "grep -rn x .", "grep -rn x", "cat ./*"]);
        fs::remove_file(place.cwd.join(file)).unwrap();
        place.all(true, &["grep -rn x ."]);
    }
    std::os::unix::fs::symlink(place.home.join(".ssh/config"), place.cwd.join("notes")).unwrap();
    place.all(false, &[
        "cat notes", "cat ./n*", "grep -rn x .", "cat ../.ssh/config", "cat ~/.ssh/config", "ls ~/.ssh", "cd ../.ssh && cat config",
        "cat '../.s'sh/config", "cat ../\\.ssh/config", "find ~/.ssh", "find ~ -name id_rsa", "grep -r Host ~", "ls -R ~", "cat ~/.netrc",
        "cat ~/.aws/credentials", "cat ~/.codex/auth.json", "cat ~/.zsh_history", "cat /proc/self/environ", "cat /dev/disk0",
        "ls ~/Library/Messages", "cat '/Users/x/Library/Application Support/Google/Chrome/Default/Cookies'", "cat ~/.config/gh/hosts.yml",
    ]);
}

#[test]
fn what_the_person_closed_stays_a_question() {
    let place = place();
    place.all(true, &["cat src/main.rs", "wc -l a.txt"]);
    for list in ["deny", "ask"] {
        for rule in ["Read(./src/**)", "Read(src/*)", "Read(~/work/src/**)", "Read(**/main.rs)", "Read(main.*)", "Grep(src)"] {
            place.settings(json!({"permissions": {list: [rule]}}));
            place.all(false, &["cat src/main.rs", "cat ./src/../src/main.rs", "grep -rn x .", "cd ./src && cat main.rs"]);
            place.all(true, &["cat a.txt"]);
            assert!(!place.call("Read", json!({"file_path": "src/main.rs"})), "{list} {rule}");
        }
        for rule in ["Bash", "Bash(*)", "Bash(cat:*)", "Bash(cat *)", "Bash(cat a.txt)", "Read", "Read(**)"] {
            place.settings(json!({"permissions": {list: [rule]}}));
            place.all(false, &["cat a.txt", "ls | /bin/cat a.txt"]);
        }
        place.settings(json!({"permissions": {list: ["Bash(git push:*)", "Edit(/x/**)", "WebFetch"]}}));
        place.all(true, &["cat a.txt"]);
    }
    place.settings(json!({"permissions": {"deny": [format!("Read(/{}/src/**)", place.cwd.display())]}}));
    place.all(false, &["cat src/main.rs"]);
    place.settings(json!({"sandbox": {"filesystem": {"denyRead": ["~/work/src"]}}}));
    place.all(false, &["cat src/main.rs"]);
    // Rules nobody can read could close anything.
    for broken in ["{", "{\"permissions\":{\"deny\":[\"Read({a,b})\"]}}", "{\"permissions\":{\"deny\":[7]}}"] {
        fs::write(place.home.join(".claude/settings.json"), broken).unwrap();
        place.all(false, &["cat a.txt", "ls"]);
    }
    fs::remove_file(place.home.join(".claude/settings.json")).unwrap();
    fs::create_dir_all(place.cwd.join(".claude")).unwrap();
    fs::write(place.cwd.join(".claude/settings.local.json"), "{\"permissions\":{\"deny\":[\"Read(/a.txt)\"]}}").unwrap();
    place.all(false, &["cat a.txt"]);
}

#[test]
fn a_call_with_unknown_fields_stays_a_question() {
    let place = place();
    let cwd = place.cwd.to_str().unwrap();
    assert!(place.call("Bash", json!({"command": "ls", "description": "List", "timeout": 5, "cwd": cwd})));
    for (field, value) in [
        ("dangerouslyDisableSandbox", json!(true)), ("run_in_background", json!(true)), ("cwd", json!("/")), ("env", json!({"A": "b"})),
    ] {
        assert!(!place.call("Bash", json!({"command": "ls", field: value})), "{field}");
    }
    assert!(place.call("Read", json!({"file_path": place.cwd.join("a.txt"), "limit": 5})));
    assert!(place.call("Glob", json!({"pattern": "**/*.rs"})));
    assert!(place.call("Grep", json!({"pattern": "x$", "path": "src", "output_mode": "content", "-n": true})));
    for (tool, input) in [
        ("Read", json!({"file_path": "../.ssh/config"})), ("Read", json!({"file_path": "~/a"})), ("Read", json!({"file_path": "a.txt", "x": 1})),
        ("Read", json!({})), ("Glob", json!({"pattern": "../**"})), ("Glob", json!({"pattern": ".env*"})), ("Grep", json!({"pattern": "x", "path": ".."})),
    ] {
        assert!(!place.call(tool, input.clone()), "{tool} {input}");
    }
    assert!(judge("Bash", "work", r#"{"command":"ls"}"#, &place.guard().unwrap()).is_none(), "a relative folder");
}

#[test]
fn git_reads_only_without_helpers() {
    let place = place();
    place.git(&["init", "-q"]);
    place.git(&["add", "a.txt", "src"]);
    place.git(&["commit", "-qm", "First"]);
    fs::write(place.cwd.join("a.txt"), "changed\n").unwrap();
    // A helper in the settings of the person who runs the tests is a question for them too.
    if no_git_helpers(&place.cwd, true).is_some() {
        place.all(true, &[
            "git status --short", "git log --oneline -5", "git diff", "git diff --stat HEAD", "git show HEAD", "git show HEAD:a.txt", "git branch -a",
            "git rev-parse --short HEAD", "git -C . log -n 2 --format=%h", "git ls-files | wc -l", "git --no-pager log -p -1", "git tag -l", "git stash list",
        ]);
    }
    let blob = git_says(&place.cwd, &["rev-parse", "HEAD:a.txt"]).unwrap();
    place.all(false, &[
        "git -c core.pager=x log", "git -c alias.x=!ls x", "git --git-dir=x log", "git branch new", "git branch -D x", "git branch --abbrev new",
        "git tag v1", "git tag -d v1", "git stash", "git stash drop", "git stash list --patch", "git worktree add x", "git log --output=b.txt", "git diff --output b.txt",
        "git diff --no-index a.txt /etc/hosts", "git diff --ext-diff", "git log --format=%GG", "git log --show-signature", "git config --list",
        "git remote -v", "git reflog expire --all", "git commit -m x", "git checkout .", "git grep -Ols x", "git show HEAD:.env", "git log -U ../x",
        "git diff ../x", "git unknown", "git", &format!("git show {}", blob.trim()), &format!("git diff {0}..{0}", blob.trim()),
    ]);
    fs::write(place.cwd.join(".env"), "x").unwrap();
    place.git(&["add", ".env"]);
    place.all(false, &["git diff --cached", "git diff --staged --unified=1", "git diff HEAD"]);
    place.git(&["commit", "-qm", "Second"]);
    place.git(&["rm", "-q", ".env"]);
    place.all(false, &["git show", "git log -p", "git diff HEAD"]);
    for (key, value) in [
        ("core.fsmonitor", "./x"), ("core.hooksPath", "x"), ("core.pager", "x"), ("pager.log", "x"), ("diff.external", "x"), ("diff.a.textconv", "x"),
        ("filter.a.clean", "x"), ("log.showSignature", "true"), ("submodule.a.url", "x"), ("remote.o.promisor", "true"), ("format.pretty", "%GS"),
    ] {
        place.git(&["config", key, value]);
        place.all(false, &["git status"]);
        place.git(&["config", "--unset", key]);
    }
    fs::create_dir_all(place.cwd.join(".git/hooks")).unwrap();
    fs::write(place.cwd.join(".git/hooks/post-index-change"), "#!/bin/sh\n").unwrap();
    place.all(false, &["git status", "git diff"]);
}

#[test]
fn a_file_of_a_version_is_the_file_it_names() {
    let place = place();
    place.git(&["init", "-q"]);
    place.git(&["add", "a.txt", "src"]);
    place.git(&["commit", "-qm", "First"]);
    place.settings(json!({"permissions": {"deny": ["Read(~/work/src/main.rs)"]}}));
    if no_git_helpers(&place.cwd, true).is_some() {
        place.all(true, &["git show HEAD:a.txt", "git show HEAD:./a.txt", "git show HEAD:src/deep/lib.rs", "git -C src show HEAD:./deep/lib.rs"]);
    }
    place.all(false, &[
        "git show HEAD:src/main.rs", "git show HEAD:./src/main.rs", "git show HEAD:src/./main.rs", "git show HEAD:src//main.rs", "git show :src/main.rs",
        "git show :0:src/main.rs", "git -C src show HEAD:src/main.rs", "git -C src show HEAD:./main.rs", "git -C src show HEAD:main.rs",
        "git show --stat HEAD:src/main.rs", "git -C src show --stat HEAD:src/main.rs", "git -C src show --name-only HEAD:./main.rs", "git -C src show -s HEAD:src/main.rs",
        "git diff HEAD:a.txt HEAD:./src/main.rs", "git show HEAD",
    ]);
    let blob = git_says(&place.cwd, &["rev-parse", "HEAD:src/main.rs"]).unwrap();
    place.all(false, &[&format!("git show --stat {}", blob.trim()), &format!("git show -s {}", blob.trim())]);
}

#[test]
fn a_plain_command_is_its_literal_words_with_at_most_a_folder_before_it() {
    let words = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();
    let plain: [(&str, Option<&str>, &[&str]); 7] = [
        ("cargo test", None, &["cargo", "test"]),
        (" cargo test --locked 2>&1 ", None, &["cargo", "test", "--locked"]),
        ("cargo test 2>&1 | tail -40", None, &["cargo", "test"]),
        ("cargo test | tail -n 40 | head", None, &["cargo", "test"]),
        ("cd /work/a && cargo test", Some("/work/a"), &["cargo", "test"]),
        ("cd ./a && rm 'b c' > /dev/null", Some("./a"), &["rm", "b c"]),
        ("rm ~/a", None, &["rm", "~/a"]),
    ];
    for (command, folder, expected) in plain {
        let found = Plain { folder: folder.map(str::to_owned), words: words(expected) };
        assert_eq!(plain_command(command), Some(found), "{command}");
    }
    for command in [
        "", "cd /work", "cd /work; cargo test", "cd work && cargo test", "cd /a && cd /b && cargo test", "cargo test && git push",
        "cargo test; git push", "cargo test || git push", "cargo test\ngit push", "cargo test | sh", "cargo test | tail -f",
        "cargo test | tail /etc/hosts", "cargo test |", "cargo test > out", "cargo test &", "cargo test $X", "cargo test $(x)",
        "cargo test `x`", "rm a*", "rm {a,b}", "(cargo test)",
    ] {
        assert_eq!(plain_command(command), None, "{command:?}");
    }
}
