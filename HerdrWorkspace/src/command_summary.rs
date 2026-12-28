//! What a shell command does, in a few words, when the program that runs it gave none of its own (#todo-7026):
//! "Running release-preflight.sh on mini-m4" for `ssh -o BatchMode=yes mini-m4 'cd ~/app && ./release-preflight.sh'`.
//!
//! It reads the command only roughly: what stands before the work (`cd`, `export`, `set -e`, `nohup`, `ssh` with its
//! options) goes, and the program stays with its first plain words. `CommandSummary` in SwarmHubCore says the same in
//! the apps for an older server. Keep the two and their tests alike.
use std::{iter::Peekable, str::Chars};

/// A longer command is read up to here.
const READ_CHARS: usize = 4_000;
const WORD_CHARS: usize = 60;
const PROGRAM_CHARS: usize = 70;
/// Scripts inside scripts: `ssh host "bash -c '…'"`.
const DEPTH: usize = 4;

/// Options of ssh that take a value.
const SSH_VALUED: &str = "BbcDEeFIiJLlmOoPpQRSWw";
const LONG_VALUED: [&str; 9] =
    ["--prefix", "--cwd", "--dir", "--filter", "--manifest-path", "--project-directory", "--repo", "--sdk", "--with"];
/// Nobody waits for these: they prepare, print or close a block.
const ASIDE: [&str; 38] = [
    "echo", "printf", "sleep", "true", "false", ":", "mkdir", "trap", "umask", "ulimit", "unset", "wait", "exit", "return",
    "break", "continue", "done", "fi", "esac", "}", "[", "[[", "test", "shopt", "popd", "read", "for", "case", "select",
    "function", "kill", "date", "disown", "type", "which", "hash", "clear", "alias",
];

#[derive(Debug, PartialEq)]
struct Action {
    what: String,
    host: Option<String>,
}

/// `None` when the command is empty or only a comment.
pub(crate) fn summary(command: &str) -> Option<String> {
    let command: String = command.chars().take(READ_CHARS).collect();
    let mut actions = Vec::new();
    if !collect(&command, None, 0, &mut actions) {
        // Nothing but preparations, such as `sleep 600`.
        let first = commands(&command).into_iter().next()?;
        let (program, rest) = first.words.split_first()?;
        actions.push(Action { what: describe(base(program), rest), host: None });
    }
    let host = &actions.first()?.host;
    let shared = actions.iter().all(|action| action.host == *host);
    let shown: Vec<String> = actions
        .iter()
        .take(2)
        .map(|action| match &action.host {
            Some(host) if !shared => format!("{} on {host}", action.what),
            _ => action.what.clone(),
        })
        .collect();
    let mut text = match actions.len() - shown.len() {
        0 => format!("Running {}", shown.join(" and ")),
        more => format!("Running {} and {more} more", shown.join(", ")),
    };
    if let Some(host) = host.as_ref().filter(|_| shared) {
        text.push_str(&format!(" on {host}"));
    }
    Some(text)
}

/// Adds what `script` does. `false` when it does nothing worth a word.
fn collect(script: &str, host: Option<&str>, depth: usize, out: &mut Vec<Action>) -> bool {
    if depth > DEPTH {
        return false;
    }
    let (mut any, mut told) = (false, false);
    for command in commands(script) {
        // The start of a pipeline says what it does, unless that only prints something.
        if command.piped && told {
            continue;
        }
        told = act(&command.words, host, depth, out);
        any |= told;
    }
    any
}

fn push(out: &mut Vec<Action>, what: String, host: Option<&str>) -> bool {
    let action = Action { what, host: host.map(str::to_owned) };
    if !out.contains(&action) {
        out.push(action);
    }
    true
}

/// One simple command. Words that only stand before another command go first. A list saved on one line has lost its
/// line breaks (`set -e cd app npm test`), so `cd` and the like take just their own words with them.
fn act(words: &[String], host: Option<&str>, depth: usize, out: &mut Vec<Action>) -> bool {
    let mut words = words;
    while let Some((first, rest)) = words.split_first() {
        if assignment(first) {
            words = rest;
            continue;
        }
        let name = base(first);
        if let Some(valued) = wrapper(name) {
            words = after_options(rest, valued);
            continue;
        }
        words = match name {
            "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "{" | "!" => rest,
            "cd" | "pushd" | "source" | "." => rest.get(1..).unwrap_or_default(),
            "timeout" | "gtimeout" => after_options(rest, "ks").get(1..).unwrap_or_default(),
            "set" => skip(rest, |word| word.starts_with(['-', '+']) || word == "pipefail"),
            "export" | "local" | "declare" | "readonly" => skip(rest, |word| {
                word.starts_with('-')
                    || assignment(word)
                    || word.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            }),
            "command" if rest.first().is_some_and(|word| word == "-v" || word == "-V") => return false,
            "command" => rest,
            "uv" | "poetry" | "pipenv" if rest.first().is_some_and(|word| word == "run") => after_options(&rest[1..], "p"),
            "ssh" => return remote(rest, depth, out),
            "bash" | "sh" | "zsh" | "dash" | "ksh" | "fish" => {
                let script = after_options(rest, "oO");
                let inline = rest[..rest.len() - script.len()]
                    .iter()
                    .any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains('c'));
                match script.first() {
                    Some(text) if inline => return collect(text, host, depth + 1, out),
                    Some(_) => script,
                    None => return push(out, "a shell script".into(), host),
                }
            }
            _ if interpreter(name) => {
                let script = after_options(rest, "WXrI");
                let options = &rest[..rest.len() - script.len()];
                let module = options.last().is_some_and(|word| word == "-m");
                let inline = options.iter().any(|word| !word.starts_with("--") && word.ends_with(['c', 'e']));
                if script.is_empty() || script[0] == "-" || (inline && !module) {
                    return push(out, format!("a {name} script"), host);
                }
                // `python3 -m http.server`: the module is the program.
                script
            }
            _ if ASIDE.contains(&name) => return false,
            _ => return push(out, describe(name, rest), host),
        };
    }
    false
}

/// `ssh [options] [user@]host [command]`. The command goes to a shell there, so it is read once more.
fn remote(rest: &[String], depth: usize, out: &mut Vec<Action>) -> bool {
    let target = after_options(rest, SSH_VALUED);
    let options = &rest[..rest.len() - target.len()];
    let Some((host, script)) = target.split_first() else { return push(out, "ssh".into(), None) };
    let host = host.rsplit('@').next().unwrap_or(host);
    let script = after_options(script, SSH_VALUED).join(" ");
    let forwards = options.iter().any(|word| word.starts_with('-') && word.len() < 6 && word.contains('N'));
    if forwards && script.is_empty() {
        return push(out, format!("an SSH tunnel to {host}"), None);
    }
    collect(&script, Some(host), depth + 1, out) || push(out, "a command".into(), Some(host))
}

/// The program and the plain words up to its next option: "cargo test", "npm run build", "deploy.sh staging".
fn describe(name: &str, rest: &[String]) -> String {
    let Some(mut what) = plain(name) else { return "a script".into() };
    let valued = match name {
        "tail" | "head" => "nc",
        "git" => "Cc",
        "make" | "gmake" => "Cfj",
        "gh" => "R",
        "docker" => "Hc",
        "kubectl" | "helm" => "n",
        "curl" => "HXdomuAbeTw",
        _ => "",
    };
    let words = after_options(rest, valued).iter().take_while(|word| !word.starts_with('-'));
    // `cargo +nightly test`
    for word in words.filter(|word| !word.starts_with('+')).filter_map(|word| plain(word)).take(3) {
        if what.chars().count() + word.chars().count() >= PROGRAM_CHARS {
            break;
        }
        what.push(' ');
        what.push_str(&word);
    }
    what
}

/// Programs that only start another one, with their options that take a value.
fn wrapper(name: &str) -> Option<&'static str> {
    Some(match name {
        "nohup" | "setsid" | "time" | "builtin" | "xcrun" => "",
        "exec" => "a",
        "sudo" => "CTghpu",
        "env" => "CSu",
        "nice" | "ionice" => "n",
        "caffeinate" => "tw",
        "stdbuf" => "eio",
        // Its value is a password.
        "sshpass" => "dfp",
        "npx" | "bunx" | "uvx" => "p",
        _ => return None,
    })
}

fn interpreter(name: &str) -> bool {
    name.starts_with("python") || matches!(name, "node" | "ruby" | "perl" | "osascript" | "tsx" | "ts-node")
}

fn skip(words: &[String], also: impl Fn(&str) -> bool) -> &[String] {
    &words[words.iter().take_while(|word| also(word)).count()..]
}

/// What follows the options. As getopt reads them: a letter of `valued` takes the rest of its word for a value, or
/// the next word when nothing is left.
fn after_options<'a>(words: &'a [String], valued: &str) -> &'a [String] {
    let mut at = 0;
    while let Some(word) = words.get(at).filter(|word| word.len() > 1 && word.starts_with('-')) {
        at += 1;
        if word == "--" {
            break;
        }
        let letters = &word[1..];
        if LONG_VALUED.contains(&word.as_str())
            || (!letters.starts_with('-') && letters.find(|c: char| valued.contains(c)).is_some_and(|i| i + 1 == letters.len()))
        {
            at += 1;
        }
    }
    &words[at.min(words.len())..]
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The last part of a path.
fn base(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().filter(|name| !name.is_empty()).unwrap_or(path)
}

/// A word that reads well in a sentence. An address keeps neither its sign-in nor its query.
fn plain(word: &str) -> Option<String> {
    let word = match word.split_once("://") {
        Some((_, rest)) => {
            let rest = rest.split(['?', '#']).next().unwrap_or(rest);
            rest.rsplit('@').next().unwrap_or(rest).trim_end_matches('/')
        }
        None => base(word),
    };
    let odd = |c: char| c.is_whitespace() || c.is_control() || "$`=(){}<>\"'*\\".contains(c);
    (word.chars().any(char::is_alphanumeric) && word.chars().count() <= WORD_CHARS && !word.contains(odd))
        .then(|| word.to_owned())
}

#[derive(Debug, PartialEq)]
struct Simple {
    words: Vec<String>,
    /// It reads what the command before it prints.
    piped: bool,
}

/// The simple commands of a script, without comments, redirections and here-documents.
fn commands(script: &str) -> Vec<Simple> {
    let mut lexer = Lexer::default();
    lexer.read(script);
    lexer.commands
}

#[derive(Default)]
struct Lexer {
    commands: Vec<Simple>,
    words: Vec<String>,
    /// The word being read. `Some("")` is an empty one in quotes.
    word: Option<String>,
    piped: bool,
    /// The next word belongs to a redirection.
    target: bool,
    heredoc: bool,
    /// The word that ends the here-document which starts on the next line.
    body: Option<String>,
}

impl Lexer {
    fn read(&mut self, script: &str) {
        let one_line = !script.contains('\n');
        let mut chars = script.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if let Some(next) = chars.next().filter(|next| *next != '\n') {
                        self.add(next);
                    }
                }
                '\'' => {
                    let word = self.word.get_or_insert_default();
                    word.extend(chars.by_ref().take_while(|c| *c != '\''));
                }
                '"' => self.quoted(&mut chars),
                '`' => {
                    self.add('`');
                    let word = self.word.get_or_insert_default();
                    word.extend(chars.by_ref().take_while(|c| *c != '`'));
                    self.add('`');
                }
                '$' if chars.peek() == Some(&'(') => {
                    self.add('$');
                    self.nested(&mut chars);
                }
                '#' if self.word.is_none() => while chars.next_if(|c| *c != '\n').is_some() {},
                '<' | '>' => self.redirect(c, &mut chars),
                '&' if chars.peek() == Some(&'>') => {
                    chars.next();
                    self.redirect('>', &mut chars);
                }
                '&' => {
                    chars.next_if_eq(&'&');
                    self.end_command(false);
                }
                '|' => {
                    let pipe = chars.next_if_eq(&'|').is_none();
                    chars.next_if_eq(&'&');
                    self.end_command(pipe);
                }
                '(' if self.word.as_ref().is_some_and(|word| word.ends_with('=')) => {
                    // `names=(a b)`
                    self.add('(');
                    let word = self.word.get_or_insert_default();
                    word.extend(chars.by_ref().take_while(|c| *c != ')'));
                    self.add(')');
                }
                ';' | '(' | ')' => self.end_command(false),
                '\n' => {
                    self.end_command(false);
                    if let Some(end) = self.body.take() {
                        while chars.peek().is_some() {
                            let line: String = chars.by_ref().take_while(|c| *c != '\n').collect();
                            if line.trim() == end {
                                break;
                            }
                        }
                    }
                }
                c if c.is_whitespace() => self.end_word(),
                c => self.add(c),
            }
            // Its line breaks are lost: what follows is the document.
            if one_line && self.body.is_some() {
                break;
            }
        }
        self.end_command(false);
    }

    fn add(&mut self, c: char) {
        self.word.get_or_insert_default().push(c);
    }

    fn end_word(&mut self) {
        let Some(word) = self.word.take() else { return };
        if !std::mem::take(&mut self.target) {
            self.words.push(word);
        } else if std::mem::take(&mut self.heredoc) {
            self.body = Some(word);
        }
    }

    fn end_command(&mut self, pipe: bool) {
        self.end_word();
        self.target = false;
        self.heredoc = false;
        if !self.words.is_empty() {
            self.commands.push(Simple { words: std::mem::take(&mut self.words), piped: self.piped });
            self.piped = pipe;
        }
    }

    fn quoted(&mut self, chars: &mut Peekable<Chars<'_>>) {
        self.word.get_or_insert_default();
        while let Some(c) = chars.next() {
            match c {
                '"' => return,
                '\\' => match chars.next() {
                    Some('\n') | None => {}
                    Some(next) => {
                        if !matches!(next, '"' | '\\' | '$' | '`') {
                            self.add('\\');
                        }
                        self.add(next);
                    }
                },
                '$' if chars.peek() == Some(&'(') => {
                    self.add('$');
                    self.nested(chars);
                }
                c => self.add(c),
            }
        }
    }

    /// `$(…)`, kept as it stands.
    fn nested(&mut self, chars: &mut Peekable<Chars<'_>>) {
        let mut depth = 0;
        for c in chars.by_ref() {
            self.add(c);
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return;
                    }
                }
                _ => {}
            }
        }
    }

    fn redirect(&mut self, first: char, chars: &mut Peekable<Chars<'_>>) {
        // `2>`: the number is no argument.
        if self.word.as_ref().is_some_and(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit())) {
            self.word = None;
        }
        self.end_word();
        let mut sign = String::from(first);
        while let Some(c) = chars.next_if(|c| matches!(c, '<' | '>' | '&' | '|')) {
            sign.push(c);
        }
        if sign == "<<" {
            self.heredoc = true;
            chars.next_if_eq(&'-');
        }
        self.target = true;
        if chars.peek() == Some(&'(') {
            // `<(…)`
            self.nested(chars);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `CommandSummaryTests` in SwarmHubCore reads the same commands.
    #[test]
    fn a_command_is_told_by_what_it_does() {
        for (command, told) in [
            ("cargo test", "Running cargo test"),
            ("cd HerdrWorkspace && cargo test --workspace -p herdr 2>&1 | tail -50", "Running cargo test"),
            ("npm --prefix web run dev", "Running npm run dev"),
            ("ssh -o BatchMode=yes mini-m4 'cd ~/app && ./scripts/release-preflight.sh --fast'",
             "Running release-preflight.sh on mini-m4"),
            ("ssh -o BatchMode=yes -p 2222 deploy@serwerdmt \"set -euo pipefail; export CI=1; cargo test --all\"",
             "Running cargo test on serwerdmt"),
            ("ssh -oBatchMode=yes mini-m4 bash -lc '\"cd /srv && make -C app release\"'", "Running make release on mini-m4"),
            ("ssh -o BatchMode=yes mini-m4", "Running a command on mini-m4"),
            ("ssh mini-m4 very-long-comm…", "Running very-long-comm… on mini-m4"),
            ("ssh -NL 8080:localhost:80 mini-m4", "Running an SSH tunnel to mini-m4"),
            ("nohup bash scripts/watch-ci.sh 42 > /tmp/ci.log 2>&1 &", "Running watch-ci.sh 42"),
            ("caffeinate -i timeout -k 5 600 ./deploy.sh staging", "Running deploy.sh staging"),
            ("python3 -m http.server 8000", "Running http.server 8000"),
            ("python3 -u tools/report.py --all", "Running report.py"),
            ("tail -n 50 -f logs/app.log", "Running tail app.log"),
            ("(cd web && npm run dev) &", "Running npm run dev"),
            ("cargo build --release && cargo test", "Running cargo build and cargo test"),
            ("cargo build; cargo test; ./pack.sh", "Running cargo build, cargo test and 1 more"),
            ("ssh a make && ssh b make", "Running make on a and make on b"),
            ("while ! curl -sf 'http://me:secret@localhost:3000/health?key=1'; do sleep 2; done",
             "Running curl localhost:3000/health"),
            ("sleep 300; gh run view 123 --log", "Running gh run view 123"),
            ("echo '{}' | node scripts/import.js", "Running import.js"),
            ("sleep 600", "Running sleep 600"),
            ("$RUNNER --all", "Running a script"),
        ] {
            assert_eq!(summary(command).as_deref(), Some(told), "{command}");
        }
        assert_eq!(summary("  \n"), None);
        assert_eq!(summary("# only a note"), None);
    }

    #[test]
    fn lines_before_the_work_and_here_documents_are_left_out() {
        let script = "set -euo pipefail\nexport TOKEN=s3cret PATH\n# build it\ncd ~/app\nOUT=$(mktemp -d) cargo build \\\n  --release\n";
        assert_eq!(summary(script).as_deref(), Some("Running cargo build"));
        // As a list saved on one line has it.
        assert_eq!(summary("set -e export A=1 cd app npm run dev").as_deref(), Some("Running npm run dev"));
        let document = "python3 - <<'EOF'\nimport os; os.system('make')\nEOF\ncargo test";
        assert_eq!(summary(document).as_deref(), Some("Running a python3 script and cargo test"));
        assert_eq!(summary("python3 - <<'EOF' import os; os.system('make') EOF").as_deref(), Some("Running a python3 script"));
        assert_eq!(summary("ssh mini-m4 'bash -s' <<EOF\nmake\nEOF").as_deref(), Some("Running a shell script on mini-m4"));
    }

    #[test]
    fn unfinished_text_is_read_without_a_panic() {
        for command in ["ssh", "ssh -o", "cd", "bash -c", "timeout", "'", "\"$(", "a <<", "x=(", "`", "\\", "é -é", "python3 -m", "| |", "-"] {
            let _ = summary(command);
        }
    }
}
