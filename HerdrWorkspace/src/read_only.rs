//! Commands and tools that provably only read. A bot in auto mode runs them without a question.
//!
//! A command goes through a strict parser for a small part of the shell language. Whatever it does not know (a
//! program, a flag, an expansion, a redirection, a file it cannot judge) is no answer: the request goes on as it
//! always did. A known program name alone is never enough.
//!
//! This only answers a question an agent already asked. The agent checks its deny rules before it asks, and its
//! sandbox and its own auto mode check are never touched. Files with passwords, keys, tokens, sign-ins, browser
//! profiles or private messages, and paths the person's settings deny or ask about, stay a question.
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs, io,
    io::Read,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::LazyLock,
    time::{Duration, Instant},
};

const MAX_COMMAND: usize = 8192;
/// How many files a search through a folder may be checked against, and for how long.
const MAX_FILES: usize = 20_000;
const MAX_WALK: Duration = Duration::from_millis(700);
const MAX_GIT_OUTPUT: u64 = 4 * 1024 * 1024;

/// Whether this exact call only reads. It looks at files and settings, so it belongs on a blocking thread.
pub(crate) fn only_reads(tool: &str, cwd: &str, input: &str) -> bool {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from).filter(|home| home.is_absolute()) else {
        return false;
    };
    Guard::load(&home, &crate::agent::claude_config_dir(), Path::new(cwd))
        .is_some_and(|guard| judge(tool, cwd, input, &guard).is_some())
}

fn judge(tool: &str, cwd: &str, input: &str, guard: &Guard) -> Option<()> {
    if !Path::new(cwd).is_absolute() {
        return None;
    }
    let folder = guard.open(Path::new("/"), cwd)?;
    if !folder.is_dir() {
        return None;
    }
    match tool {
        "Bash" => {
            // An unknown field, such as a request to leave the sandbox, is no answer.
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Bash {
                command: String,
                #[serde(rename = "description")]
                _description: Option<String>,
                #[serde(rename = "timeout")]
                _timeout: Option<u64>,
                #[serde(alias = "workdir")]
                cwd: Option<String>,
                #[serde(default)]
                run_in_background: bool,
            }
            let call: Bash = serde_json::from_str(input).ok()?;
            if call.run_in_background || call.cwd.is_some_and(|dir| dir != cwd) {
                return None;
            }
            command(&call.command, &folder, guard)
        }
        "Read" | "Glob" | "Grep" => file_tool(tool, &folder, input, guard),
        _ => None,
    }
}

fn file_tool(tool: &str, folder: &Path, input: &str, guard: &Guard) -> Option<()> {
    let call: Value = serde_json::from_str(input).ok()?;
    let call = call.as_object()?;
    let known: &[&str] = match tool {
        "Read" => &["file_path", "offset", "limit", "pages"],
        "Glob" => &["pattern", "path"],
        _ => &[
            "pattern", "path", "glob", "type", "output_mode", "-A", "-B", "-C", "-n", "-i", "-o", "context", "head_limit",
            "offset", "multiline",
        ],
    };
    if guard.reads_closed || call.keys().any(|key| !known.contains(&key.as_str())) {
        return None;
    }
    let text = |field: &str| match call.get(field) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(text)) if !text.starts_with('~') && !text.contains('$') => Some(Some(text.as_str())),
        Some(_) => None,
    };
    if tool == "Read" {
        return guard.open(folder, text("file_path")??).map(drop);
    }
    let root = guard.open(folder, text("path")?.unwrap_or("."))?;
    // What a pattern may name: every file it could reach is checked, by its written name too.
    let names = if tool == "Glob" { text("pattern")?? } else { text("glob")?.unwrap_or("*") };
    if names.contains("..") || Path::new(names).is_absolute() || guard.blocks(&root.join(names)) {
        return None;
    }
    if tool == "Grep" {
        // The search text itself is no file, and may hold a `$` or a `~`.
        call.get("pattern")?.as_str()?;
        return (root.is_file() || guard.open_tree(&root)).then_some(());
    }
    Some(())
}

/// What stays closed: sensitive files, and what the person's own settings deny or ask about.
#[derive(Default)]
struct Guard {
    home: PathBuf,
    paths: Vec<Regex>,
    /// The words of each rule about shell commands. A rule without words is about all of them.
    commands: Vec<Vec<String>>,
    reads_closed: bool,
}

impl Guard {
    /// `None` when a settings file cannot be read or understood: its rules are then unknown.
    fn load(home: &Path, config: &Path, cwd: &Path) -> Option<Self> {
        let mut guard = Self { home: home.to_path_buf(), ..Self::default() };
        let mut files = Vec::new();
        for dir in ["/Library/Application Support/ClaudeCode", "/etc/claude-code"].map(Path::new) {
            files.push((dir.join("managed-settings.json"), dir.to_path_buf()));
            match fs::read_dir(dir.join("managed-settings.d")) {
                Ok(parts) => {
                    for part in parts {
                        files.push((part.ok()?.path(), dir.to_path_buf()));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        files.push((config.join("settings.json"), config.to_path_buf()));
        for dir in cwd.ancestors() {
            for name in ["settings.json", "settings.local.json"] {
                files.push((dir.join(".claude").join(name), dir.to_path_buf()));
            }
        }
        for (file, root) in files {
            match fs::read(&file) {
                Ok(body) => guard.add_rules(&serde_json::from_slice(&body).ok()?, &root)?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        Some(guard)
    }

    fn add_rules(&mut self, settings: &Value, root: &Path) -> Option<()> {
        for list in ["deny", "ask"] {
            for rule in settings["permissions"][list].as_array().into_iter().flatten() {
                let rule = rule.as_str()?.trim();
                let (tool, about) = match rule.split_once('(') {
                    Some((tool, rest)) => (tool, rest.strip_suffix(')')?),
                    None => (rule, ""),
                };
                match tool {
                    "Bash" => {
                        let about = about.split(['*', ':']).next().unwrap_or_default();
                        self.commands.push(about.split_whitespace().map(str::to_owned).collect());
                    }
                    "Read" | "Glob" | "Grep" | "LS" if about.is_empty() => self.reads_closed = true,
                    "Read" | "Glob" | "Grep" | "LS" => self.close(about, root)?,
                    _ if tool.contains('*') && !tool.starts_with("mcp__") => return None,
                    _ => {}
                }
            }
        }
        for path in settings["sandbox"]["filesystem"]["denyRead"].as_array().into_iter().flatten() {
            self.close(path.as_str()?, root)?;
        }
        Some(())
    }

    /// Closes what a path rule names, and everything below it. A form this does not know closes everything.
    fn close(&mut self, rule: &str, root: &Path) -> Option<()> {
        if rule.contains(['!', '[', ']', '{', '}', '\\']) || rule.contains("..") {
            return None;
        }
        let (bases, rest) = if let Some(rest) = rule.strip_prefix("//") {
            (vec![PathBuf::from("/")], rest)
        } else if let Some(rest) = rule.strip_prefix("~/") {
            (vec![self.home.clone()], rest)
        } else if let Some(rest) = rule.strip_prefix('/') {
            // In a rule this starts at the settings' folder, in a sandbox path at the top. Both are closed.
            (vec![root.to_path_buf(), PathBuf::from("/")], rest)
        } else {
            // At any depth, which includes the folder it was meant for.
            (Vec::new(), rule.trim_start_matches("./"))
        };
        let mut below = String::new();
        let mut rest = rest.trim_end_matches('/');
        while let Some(c) = rest.chars().next() {
            let (used, pattern) = if rest.starts_with("**/") {
                (3, "(?:.*/)?".to_owned())
            } else if rest.starts_with("**") {
                (2, ".*".to_owned())
            } else if c == '*' {
                (1, "[^/]*".to_owned())
            } else if c == '?' {
                (1, "[^/]".to_owned())
            } else {
                (c.len_utf8(), regex::escape(&c.to_string()))
            };
            below.push_str(&pattern);
            rest = &rest[used..];
        }
        let mut starts = Vec::new();
        for base in &bases {
            for base in [Some(base.clone()), fs::canonicalize(base).ok()].into_iter().flatten() {
                starts.push(regex::escape(base.to_str()?.trim_end_matches('/')));
            }
        }
        if bases.is_empty() {
            starts.push(".*".to_owned());
        }
        for start in starts {
            self.paths.push(Regex::new(&format!("(?is)^{start}/{below}(?:/.*)?$")).ok()?);
        }
        Some(())
    }

    /// Whether a rule of the person is about this command. Its words count in any order.
    fn asks_about(&self, words: &[Word]) -> bool {
        self.commands.iter().any(|rule| {
            rule.iter().all(|wanted| words.iter().any(|word| word.text.rsplit('/').next().unwrap_or_default().starts_with(wanted.as_str()) || word.text.starts_with(wanted.as_str())))
        })
    }

    fn blocks(&self, path: &Path) -> bool {
        path.to_str().is_none_or(|text| sensitive(text) || self.paths.iter().any(|rule| rule.is_match(text)))
    }

    /// The real place of a file or folder that may be read. Its written and its real path are both checked.
    fn open(&self, folder: &Path, raw: &str) -> Option<PathBuf> {
        if raw.is_empty() || raw.contains(char::is_control) {
            return None;
        }
        let written = folder.join(raw);
        if self.blocks(&written) {
            return None;
        }
        // What is not there yet is judged by the folder it would be in.
        let mut there = written.as_path();
        let real = loop {
            if let Ok(real) = fs::canonicalize(there) {
                let rest = written.strip_prefix(there).ok()?;
                if rest.components().any(|part| part == Component::ParentDir) {
                    return None;
                }
                break if rest.as_os_str().is_empty() { real } else { real.join(rest) };
            }
            there = there.parent()?;
        };
        if self.blocks(&real) {
            return None;
        }
        // Reading a pipe, a socket or a device can do something.
        if let Ok(meta) = fs::metadata(&real)
            && !meta.is_file()
            && !meta.is_dir()
        {
            return None;
        }
        Some(real)
    }

    /// Whether everything below a folder may be read. Too much to look at is a no.
    fn open_tree(&self, root: &Path) -> bool {
        let until = Instant::now() + MAX_WALK;
        let mut left = MAX_FILES;
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            let Ok(entries) = fs::read_dir(&folder) else { return false };
            for entry in entries {
                let Ok(entry) = entry else { return false };
                let Ok(kind) = entry.file_type() else { return false };
                let path = entry.path();
                if left == 0 || Instant::now() > until || self.blocks(&path) {
                    return false;
                }
                left -= 1;
                if kind.is_symlink() {
                    // Inside the folder its target is looked at anyway. A link to nothing reads nothing.
                    if fs::canonicalize(&path).is_ok_and(|real| !real.starts_with(root)) {
                        return false;
                    }
                } else if kind.is_dir() {
                    folders.push(path);
                } else if !kind.is_file() {
                    return false;
                }
            }
        }
        true
    }

    /// An operand that names files. A pattern stands for everything in the folder it starts from.
    fn operand(&self, folder: &Path, word: &Word, deep: bool) -> Option<()> {
        if !word.glob {
            let real = self.open(folder, &word.text)?;
            return (!deep || !real.is_dir() || self.open_tree(&real)).then_some(());
        }
        let fixed = &word.text[..word.text.find(['*', '?', '['])?];
        let parent = fixed.rfind('/').map_or(".", |at| &fixed[..=at]);
        let real = self.open(folder, parent)?;
        self.open_tree(&real).then_some(())
    }
}

/// Files that stay a question, by any part of their path: secrets, sign-ins, browser data, private messages.
fn sensitive(path: &str) -> bool {
    const PARTS: &[&str] = &[
        "password", "passwd", "passphrase", "passcode", "htpasswd", "apikey", "api_key", "api-key", "private_key",
        "privatekey", "private-key", "authorized_keys", "id_ecdsa", "id_dsa", "id_ed448", "cookie", "login data", "wallet",
        "1password", "bitwarden", "lastpass", "keepass", "keyring", "google/chrome", "google-chrome", "chromium",
        "bravesoftware", "microsoft edge", "microsoft-edge", "firefox", "mozilla", "library/safari", "library/arc",
        "library/messages", "library/mail", "library/containers", "library/group containers",
        "library/application support", "/swarmhub-herdr/", "/herdr-core/", "/.config/gh/", "/.config/gcloud", "/.config/op/", "/.azure",
        "/.kube", "/.docker/config", "/.claude.json", "/.codex/", "/.gemini/", "/.pgpass", "/.my.cnf", "_history", "/.boto",
        "/.s3cfg", "/.terraform", "/.oci/", "/.password-store", "/etc/shadow", "/etc/sudoers", "/etc/master", "auth.json",
        "/auth.", "oauth", "service-account", "service_account", "/.git/config", "sign-in", "sign_in", "signin",
    ];
    const ENDS: &[&str] = &[
        ".p8", ".pfx", ".jks", ".keystore", ".kdbx", ".ppk", ".asc", ".gpg", ".pgp", ".ovpn", ".mobileconfig", ".tfstate",
        ".tfvars",
    ];
    let lower = path.to_lowercase();
    crate::approvals::is_sensitive_path(path)
        || ["/dev/", "/proc/", "/sys/", "/private/var/db/"].iter().any(|top| lower.starts_with(*top))
        || PARTS.iter().any(|part| lower.contains(*part))
        || lower.split('/').any(|name| ENDS.iter().any(|end| name.ends_with(*end)))
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Word {
    text: String,
    /// It holds an unquoted `*`, `?` or `[`, so the shell may put file names in its place.
    glob: bool,
    /// Some of it was quoted or escaped.
    quoted: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Word(Word),
    Pipe,
    And,
    /// `;`, a new line or `||`.
    Then,
}

/// Splits a command the way sh, bash and zsh all do. Whatever they could read differently is no answer.
fn tokens(command: &str, home: &str) -> Option<Vec<Token>> {
    let mut out: Vec<Token> = Vec::new();
    let mut word: Option<Word> = None;
    let mut rest = command;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            ' ' | '\t' => out.extend(word.take().map(Token::Word)),
            '\n' => {
                out.extend(word.take().map(Token::Word));
                if matches!(out.last(), Some(Token::Word(_))) {
                    out.push(Token::Then);
                }
            }
            ';' => {
                out.extend(word.take().map(Token::Word));
                out.push(Token::Then);
            }
            '|' | '&' => {
                out.extend(word.take().map(Token::Word));
                if rest.starts_with(c) {
                    rest = &rest[1..];
                    out.push(if c == '&' { Token::And } else { Token::Then });
                } else if c == '|' && !rest.starts_with('&') {
                    out.push(Token::Pipe);
                } else {
                    return None;
                }
            }
            '>' => {
                // Only output that is thrown away, or one of the two outputs joined to the other.
                if let Some(word) = word.take() {
                    if word.quoted || !word.text.bytes().all(|b| b.is_ascii_digit()) {
                        out.push(Token::Word(word));
                    } else if !matches!(word.text.as_str(), "1" | "2") {
                        return None;
                    }
                }
                rest = rest
                    .strip_prefix("&1")
                    .or_else(|| rest.strip_prefix("&2"))
                    .or_else(|| rest.trim_start_matches(' ').strip_prefix("/dev/null"))?;
                if !rest.is_empty() && !rest.starts_with([' ', '\t', '\n', ';', '|', '&']) {
                    return None;
                }
            }
            '\'' => {
                let end = rest.find('\'')?;
                let word = word.get_or_insert_default();
                word.text.push_str(&rest[..end]);
                word.quoted = true;
                rest = &rest[end + 1..];
            }
            '"' => {
                let word = word.get_or_insert_default();
                word.quoted = true;
                loop {
                    let c = rest.chars().next()?;
                    rest = &rest[c.len_utf8()..];
                    match c {
                        '"' => break,
                        '$' | '`' => return None,
                        '\\' => match rest.chars().next()? {
                            next @ ('$' | '`' | '"' | '\\') => {
                                word.text.push(next);
                                rest = &rest[1..];
                            }
                            '\n' => return None,
                            _ => word.text.push('\\'),
                        },
                        c => word.text.push(c),
                    }
                }
            }
            '\\' => {
                let next = rest.chars().next().filter(|next| !next.is_control())?;
                let word = word.get_or_insert_default();
                word.text.push(next);
                word.quoted = true;
                rest = &rest[next.len_utf8()..];
            }
            '$' | '`' | '(' | ')' | '{' | '}' | '<' | '#' => return None,
            '*' | '?' | '[' => {
                // At the start of a word a file name could come in that reads as a flag.
                let word = word.as_mut().filter(|word| !word.text.is_empty())?;
                word.text.push(c);
                word.glob = true;
            }
            '~' if word.is_none() => {
                if !rest.is_empty() && !rest.starts_with(['/', ' ', '\t', '\n', ';', '|', '&']) {
                    return None;
                }
                word = Some(Word { text: home.to_owned(), glob: false, quoted: true });
            }
            // zsh puts a program's path in place of `=name`.
            '=' if word.is_none() => return None,
            c if c.is_control() => return None,
            c => word.get_or_insert_default().text.push(c),
        }
    }
    out.extend(word.map(Token::Word));
    Some(out)
}

fn command(text: &str, cwd: &Path, guard: &Guard) -> Option<()> {
    if text.len() > MAX_COMMAND || guard.reads_closed {
        return None;
    }
    let mut folder = cwd.to_path_buf();
    let mut words: Vec<Word> = Vec::new();
    let mut before = Token::Then;
    let mut first = true;
    let mut tokens = tokens(text.trim_matches([' ', '\t', '\n']), guard.home.to_str()?)?;
    if tokens.last() != Some(&Token::Then) {
        tokens.push(Token::Then);
    }
    for token in tokens {
        if let Token::Word(word) = token {
            words.push(word);
            continue;
        }
        if words.first()?.text == "cd" {
            // Only where it is sure to run, and to a folder that `CDPATH` cannot change.
            let [_, to] = words.as_slice() else { return None };
            let sure = !to.glob
                && (matches!(to.text.as_str(), "." | "..") || ["/", "./", "../"].iter().any(|start| to.text.starts_with(*start)));
            if !first || token != Token::And || !sure || guard.asks_about(&words) {
                return None;
            }
            folder = guard.open(&folder, &to.text).filter(|to| to.is_dir())?;
        } else {
            reads(&words, &folder, guard)?;
        }
        first = false;
        words.clear();
        before = token;
    }
    (before == Token::Then && !first).then_some(())
}

/// One command in literal words, for a caller that judges the program itself (`approvals::parent`).
#[derive(Debug, PartialEq)]
pub(crate) struct Plain {
    /// The folder of a `cd FOLDER &&` before it.
    pub(crate) folder: Option<String>,
    pub(crate) words: Vec<String>,
}

/// The one command of a shell line that the shell runs word for word: no variable, pattern, second command or
/// output file. What it prints may be shortened with `head` or `tail`. A `~` stays a `~`.
pub(crate) fn plain_command(text: &str) -> Option<Plain> {
    if text.len() > MAX_COMMAND {
        return None;
    }
    let mut steps = vec![Vec::new()];
    let mut joints = Vec::new();
    for token in tokens(text.trim_matches([' ', '\t', '\n']), "~")? {
        match token {
            Token::Word(word) if word.glob => return None,
            Token::Word(word) => steps.last_mut()?.push(word.text),
            joint => {
                joints.push(joint);
                steps.push(Vec::new());
            }
        }
    }
    let mut folder = None;
    if steps[0].first().is_some_and(|name| name == "cd") {
        // As in `command`: only to a folder that `CDPATH` cannot change.
        let [_, to] = steps[0].as_slice() else { return None };
        let sure = matches!(to.as_str(), "." | "..") || ["/", "./", "../"].iter().any(|start| to.starts_with(*start));
        if !sure || joints.first() != Some(&Token::And) {
            return None;
        }
        folder = Some(to.clone());
        steps.remove(0);
        joints.remove(0);
    }
    let shortens = |step: &Vec<String>| {
        step.split_first().is_some_and(|(name, args)| {
            matches!(name.as_str(), "head" | "tail")
                && args.iter().all(|arg| arg.trim_start_matches('-').trim_start_matches('n').bytes().all(|b| b.is_ascii_digit()))
        })
    };
    let words = steps.remove(0);
    (!words.is_empty() && joints.iter().all(|joint| *joint == Token::Pipe) && steps.iter().all(shortens))
        .then_some(Plain { folder, words })
}

#[derive(Clone, Copy, PartialEq)]
enum Takes {
    Nothing,
    /// Words that are only shown.
    Text,
    Files,
    /// A second file would be written.
    OneFile,
    /// The text to look for, then files.
    Grep,
    /// A program for sed, awk or jq, then files.
    Sed,
    Awk,
    Jq,
}

/// One program with every flag it may have here. Flags that mean something else elsewhere are left out.
struct Program {
    names: &'static [&'static str],
    takes: Takes,
    flags: &'static str,
    /// Letters with a value: `-n 5` or `-n5`.
    valued: &'static str,
    long: &'static [&'static str],
    long_valued: &'static [&'static str],
}

const fn program(
    names: &'static [&'static str],
    takes: Takes,
    flags: &'static str,
    valued: &'static str,
    long: &'static [&'static str],
    long_valued: &'static [&'static str],
) -> Program {
    Program { names, takes, flags, valued, long, long_valued }
}

const PROGRAMS: &[Program] = &[
    program(&["pwd", "whoami", "true", "false", "uptime", "arch", "nproc", "hostname", "date"], Takes::Nothing, "", "", &[], &[]),
    program(&["uname"], Takes::Nothing, "amnprsv", "", &[], &[]),
    program(&["df"], Takes::Nothing, "ahHikP", "", &[], &[]),
    program(&["id", "echo", "sleep", "basename", "dirname"], Takes::Text, "nu", "", &[], &[]),
    program(&["which"], Takes::Text, "a", "", &[], &[]),
    program(&["tr"], Takes::Text, "cCds", "", &[], &[]),
    program(&["cat"], Takes::Files, "benstuv", "", &["number"], &[]),
    program(&["head"], Takes::Files, "q0123456789", "nc", &[], &["lines", "bytes"]),
    program(&["tail"], Takes::Files, "qr0123456789", "nc", &[], &["lines", "bytes"]),
    program(&["wc"], Takes::Files, "clmwL", "", &["lines", "words", "bytes", "chars"], &[]),
    program(
        &["ls"], Takes::Files, "aAcdFghiklLmnopqrRsStuUx1", "",
        &["all", "almost-all", "human-readable", "reverse", "size", "color", "directory"], &["color", "sort", "time"],
    ),
    program(&["stat"], Takes::Files, "Lx", "", &[], &[]),
    program(&["file"], Takes::Files, "bhI", "", &["brief", "mime-type"], &[]),
    program(&["du"], Takes::Files, "achkLmsxH", "d", &["human-readable", "summarize"], &["max-depth"]),
    program(&["realpath", "readlink"], Takes::Files, "fnq", "", &[], &[]),
    program(&["cut"], Takes::Files, "ns", "bcdf", &[], &["delimiter", "fields"]),
    program(&["sort"], Takes::Files, "bdfghiMnrRuVcCms", "kt", &["reverse", "unique", "numeric-sort"], &["key", "field-separator"]),
    program(&["uniq"], Takes::OneFile, "cdiu", "fsw", &["count", "repeated", "unique"], &[]),
    program(&["nl"], Takes::Files, "p", "bnsvw", &[], &[]),
    program(&["tac", "rev"], Takes::Files, "", "", &[], &[]),
    program(&["column"], Takes::Files, "t", "sc", &[], &[]),
    program(&["comm"], Takes::Files, "123i", "", &[], &[]),
    program(&["paste"], Takes::Files, "s", "d", &[], &[]),
    program(&["fold"], Takes::Files, "bs", "w", &[], &[]),
    program(&["od"], Takes::Files, "bcdox", "AjNt", &[], &[]),
    program(&["md5", "md5sum", "sha1sum", "sha256sum", "cksum"], Takes::Files, "bqr", "", &[], &[]),
    program(&["shasum"], Takes::Files, "b", "a", &[], &[]),
    program(&["cmp"], Takes::Files, "bls", "", &["silent", "quiet"], &[]),
    program(
        &["diff"], Takes::Files, "abBdeiqrstTuwyN", "UC",
        &["brief", "unified", "recursive", "ignore-all-space", "side-by-side"], &["unified", "exclude", "color"],
    ),
    program(
        &["grep", "egrep", "fgrep"], Takes::Grep, "EFGPabcHhiILlnoqsvwxr", "ABCem",
        &[
            "ignore-case", "line-number", "recursive", "files-with-matches", "files-without-match", "count", "only-matching",
            "word-regexp", "line-regexp", "invert-match", "extended-regexp", "fixed-strings", "perl-regexp", "no-messages",
            "with-filename", "no-filename", "text", "quiet", "color",
        ],
        &["include", "exclude", "exclude-dir", "color", "max-count", "context", "after-context", "before-context", "regexp"],
    ),
    program(&["sed"], Takes::Sed, "nEr", "", &["quiet", "silent", "regexp-extended"], &[]),
    program(&["awk", "gawk", "mawk"], Takes::Awk, "", "F", &[], &[]),
    program(&["jq"], Takes::Jq, "rcMSesnCja", "", &["raw-output", "compact-output", "sort-keys", "slurp", "exit-status"], &[]),
];

/// The flag letters that are set and the operands, when every flag is one the program may have here.
fn flags<'a>(program: &Program, args: &'a [Word]) -> Option<(String, Vec<&'a Word>)> {
    let mut set = String::new();
    let mut operands = Vec::new();
    let mut args = args.iter();
    while let Some(word) = args.next() {
        if word.text == "-" || !word.text.starts_with('-') {
            operands.push(word);
            continue;
        }
        if word.text == "--" {
            operands.extend(args.by_ref());
            break;
        }
        if let Some(long) = word.text.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            match name {
                "recursive" => set.push('r'),
                "regexp" => set.push('e'),
                _ => {}
            }
            if long.contains('=') {
                program.long_valued.contains(&name).then_some(())?;
            } else if !program.long.contains(&name) {
                program.long_valued.contains(&name).then_some(())?;
                args.next().filter(|value| !value.glob)?;
            }
            continue;
        }
        if word.glob {
            return None;
        }
        let letters = &word.text[1..];
        for (at, letter) in letters.char_indices() {
            set.push(letter);
            if program.valued.contains(letter) {
                if at + letter.len_utf8() == letters.len() {
                    args.next().filter(|value| !value.glob)?;
                }
                break;
            }
            if !program.flags.contains(letter) {
                return None;
            }
        }
    }
    Some((set, operands))
}

fn reads(words: &[Word], folder: &Path, guard: &Guard) -> Option<()> {
    let (name, args) = words.split_first()?;
    if name.glob || guard.asks_about(words) {
        return None;
    }
    let name = name.text.strip_prefix("/usr/bin/").or_else(|| name.text.strip_prefix("/bin/")).unwrap_or(&name.text);
    match name {
        "git" => return git(args, folder, guard),
        "find" => return find(args, folder, guard),
        "date" if args.len() == 1 && args[0].text.starts_with('+') && !args[0].glob => return Some(()),
        // `echo` shows a flag it does not know, so every word is only text.
        "sw_vers" => {
            let known = ["productName", "productVersion", "buildVersion"];
            return args.iter().all(|word| known.contains(&word.text.trim_start_matches('-'))).then_some(());
        }
        "echo" => return args.iter().all(|word| !word.glob).then_some(()),
        _ => {}
    }
    let program = PROGRAMS.iter().find(|program| program.names.contains(&name))?;
    let (set, mut operands) = flags(program, args)?;
    let deep = match name {
        "grep" | "egrep" | "fgrep" | "diff" => set.contains('r'),
        "ls" => set.contains('R'),
        _ => false,
    };
    match program.takes {
        Takes::Nothing => return operands.is_empty().then_some(()),
        Takes::Text => return operands.iter().all(|word| !word.glob).then_some(()),
        Takes::Files => {}
        Takes::OneFile => {
            if operands.len() > 1 || operands.iter().any(|word| word.glob) {
                return None;
            }
        }
        Takes::Grep if set.contains('e') => {}
        Takes::Grep | Takes::Sed | Takes::Awk | Takes::Jq => {
            if operands.is_empty() {
                return None;
            }
            let script = operands.remove(0);
            let fine = !script.glob
                && match program.takes {
                    Takes::Sed => sed_prints(&script.text),
                    Takes::Awk => awk_prints(&script.text),
                    Takes::Jq => jq_prints(&script.text),
                    _ => true,
                };
            if !fine {
                return None;
            }
        }
    }
    if deep && operands.is_empty() {
        // Without a folder grep and ls look through the one they run in.
        return guard.open_tree(folder).then_some(());
    }
    for word in operands {
        // awk reads `name=value` as a setting. A plain `-` is the input.
        if program.takes == Takes::Awk && word.text.contains('=') {
            return None;
        }
        if word.text != "-" {
            guard.operand(folder, word, deep)?;
        }
    }
    Some(())
}

/// Only whole lines by number or by a plain pattern: `10,20p`, `$p`, `/text/p`, `5q`.
fn sed_prints(script: &str) -> bool {
    static STEP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*(?:(?:\d+|\$)(?:,(?:\d+|\$))?|/[^/\\{};\n]*/)?\s*[pdq=]\s*$").expect("the pattern is fixed")
    });
    script.split(';').all(|step| STEP.is_match(step))
}

/// awk can write, run programs and open files of its own. A program passes only when none of its words could.
fn awk_prints(script: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([A-Za-z_]\w*)(\s*\()?").expect("the pattern is fixed"));
    const CALLS: &[&str] = &[
        "print", "printf", "length", "substr", "index", "split", "toupper", "tolower", "int", "sprintf", "gsub", "sub", "match",
        "if", "for", "while", "in", "return",
    ];
    const NAMES: &[&str] = &["NR", "NF", "FNR", "FS", "OFS", "RS", "ORS", "FILENAME", "BEGIN", "END"];
    if script.contains(['>', '@', '`']) || script.contains("\\\n") || script.replace("||", "").contains('|') {
        return false;
    }
    NAME.captures_iter(script).all(|found| {
        let name = &found[1];
        !matches!(name, "getline" | "system" | "close" | "fflush")
            && (found.get(2).is_none() || CALLS.contains(&name))
            && (!name.contains(|c: char| c.is_ascii_uppercase()) || NAMES.contains(&name))
    })
}

/// jq writes nothing, but it can show the environment and load modules.
fn jq_prints(script: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z_]\w*").expect("the pattern is fixed"));
    NAME.find_iter(script).all(|name| !matches!(name.as_str(), "env" | "ENV" | "import" | "include" | "modulemeta"))
}

/// find with tests and printing only: everything that runs, writes or deletes is not in the lists.
fn find(args: &[Word], folder: &Path, guard: &Guard) -> Option<()> {
    const ALONE: &[&str] = &[
        "-print", "-print0", "-ls", "-empty", "-prune", "-depth", "-xdev", "-mount", "-not", "!", "-and", "-a", "-or", "-o",
        "(", ")",
    ];
    const VALUED: &[&str] = &[
        "-name", "-iname", "-path", "-ipath", "-regex", "-iregex", "-type", "-size", "-mtime", "-mmin", "-atime", "-amin",
        "-ctime", "-cmin", "-maxdepth", "-mindepth", "-user", "-group", "-perm", "-links", "-inum",
    ];
    let starts = args.iter().take_while(|word| !word.text.starts_with(['-', '(', '!'])).count();
    for start in &args[..starts] {
        guard.operand(folder, start, false)?;
    }
    let mut tests = args[starts..].iter();
    while let Some(test) = tests.next() {
        if test.glob {
            return None;
        }
        if VALUED.contains(&test.text.as_str()) {
            // Looking for the places of keys and passwords stays a question.
            tests.next().filter(|value| !value.glob && !sensitive(&value.text))?;
        } else if !ALONE.contains(&test.text.as_str()) {
            return None;
        }
    }
    Some(())
}

const GIT_LONG: &[&str] = &[
    "oneline", "stat", "shortstat", "numstat", "name-only", "name-status", "graph", "decorate", "all", "no-merges", "merges",
    "first-parent", "reverse", "patch", "no-patch", "color", "no-color", "cached", "staged", "ignore-all-space",
    "ignore-space-change", "summary", "quiet", "exit-code", "no-renames", "full-index", "no-ext-diff", "no-textconv",
    "topo-order", "date-order", "minimal", "short", "branch", "porcelain", "long", "show-current", "remotes", "verbose", "list",
    "show-toplevel", "abbrev-ref", "is-inside-work-tree", "git-common-dir", "git-dir", "verify", "count", "tags", "always",
    "others", "modified", "deleted", "exclude-standard", "is-ancestor", "left-right", "relative", "abbrev-commit",
];
const GIT_LONG_VALUED: &[&str] = &[
    "format", "pretty", "since", "until", "after", "before", "author", "grep", "max-count", "date", "unified", "color",
    "diff-filter", "abbrev", "stat", "short", "porcelain", "untracked-files", "decorate", "merged", "no-merged", "contains",
    "sort", "match", "points-at", "skip",
];

/// git without helpers. Its settings can name programs it runs even for `status`, so they are looked at first.
fn git(args: &[Word], folder: &Path, guard: &Guard) -> Option<()> {
    let mut folder = folder.to_path_buf();
    let mut args = args;
    loop {
        match args.first()?.text.as_str() {
            "--no-pager" | "--no-optional-locks" => args = &args[1..],
            "-C" => {
                let to = args.get(1).filter(|to| !to.glob)?;
                folder = guard.open(&folder, &to.text).filter(|to| to.is_dir())?;
                args = &args[2..];
            }
            _ => break,
        }
    }
    let (name, args) = args.split_first()?;
    let shown = args.iter().map(|word| word.text.as_str()).collect::<Vec<_>>();
    // `%G` checks signatures with another program.
    // The other five take a value only after `=`: the next word would be a path or a new branch.
    let alone = ["--abbrev", "--format", "--pretty", "--unified", "--untracked-files"];
    if shown.iter().any(|word| alone.contains(word)) || args.iter().any(|word| word.glob || word.text.contains("%G") || word.text.contains(char::is_control)) {
        return None;
    }
    let (short, valued, operands_fine) = match name.text.as_str() {
        "status" => ("sbuv", "", true),
        "log" => ("psuiEFwbU0123456789", "nSG", true),
        "show" | "diff" => ("psuwbRU0123456789", "", true),
        "rev-parse" => ("q", "", true),
        "merge-base" => ("a", "", true),
        "rev-list" => ("0123456789", "n", true),
        "describe" => ("", "", true),
        "ls-files" => ("cdmoszt", "", true),
        "ls-tree" => ("rtlzd", "", true),
        // With a name these two make a branch or a tag.
        "branch" => ("arv", "", false),
        "tag" => ("n", "", shown.first().is_some_and(|flag| matches!(*flag, "-l" | "--list"))),
        "worktree" | "stash" if shown.first() == Some(&"list") => ("", "", true),
        _ => return None,
    };
    let own = Program {
        names: &["git"],
        takes: Takes::Files,
        flags: short,
        valued,
        long: GIT_LONG,
        long_valued: GIT_LONG_VALUED,
    };
    let skip = usize::from(name.text == "tag" && operands_fine);
    let (set, operands) = flags(&own, args.get(skip..)?)?;
    if !operands.is_empty() && !operands_fine {
        return None;
    }
    // The value of a flag is looked at too, in case this git takes it for a path.
    let named = args.iter().filter(|word| !word.text.starts_with('-')).collect::<Vec<_>>();
    for word in &named {
        // `HEAD:config/file` names a file too.
        let path = word.text.rsplit(':').next().unwrap_or_default();
        if guard.blocks(&folder.join(path)) {
            return None;
        }
        // A path outside the repository makes `diff` compare any two files.
        if path.starts_with('/') || path.split('/').any(|part| part == "..") && !path.contains("...") {
            return None;
        }
    }
    no_git_helpers(&folder, matches!(name.text.as_str(), "status" | "diff"))?;
    let patch = set.contains(['p', 'u', 'U']) || shown.iter().any(|flag| *flag == "--patch" || flag.starts_with("--unified"));
    let brief = ["--stat", "--shortstat", "--numstat", "--name-only", "--name-status", "--no-patch", "--summary"];
    let brief = shown.iter().any(|flag| brief.contains(flag)) || set.contains('s');
    let content = match name.text.as_str() {
        // `show` prints a file of a version whole, whatever else it is told.
        "show" => true,
        "diff" => patch || !brief,
        "log" => patch,
        // `stash list --patch` shows files nobody named.
        _ if shown.contains(&"--patch") => return None,
        _ => false,
    };
    if !content {
        return Some(());
    }
    if named.iter().any(|word| word.text.contains(':')) {
        // One file of one version. git counts it from the top of the repository, or with `./` from this folder.
        let top = PathBuf::from(git_says(&folder, &["rev-parse", "--show-toplevel"])?.trim_end());
        let open = |word: &&Word| {
            let Some((_, path)) = word.text.rsplit_once(':') else { return false };
            let from = if path == "." || path.starts_with("./") { &folder } else { &top };
            let parts = Path::new(path).components().filter(|part| *part != Component::CurDir);
            !path.is_empty() && !path.ends_with('/') && !guard.blocks(&from.join(parts.collect::<PathBuf>()))
        };
        return named.iter().all(open).then_some(());
    }
    // A file's contents by their own number: nobody can say whose they are.
    for part in named.iter().flat_map(|word| word.text.split("..")).map(|part| part.trim_start_matches('.')) {
        if !part.is_empty() && git_says(&folder, &["rev-parse", "--verify", "--quiet", &format!("{part}^{{blob}}")]).is_some() {
            return None;
        }
    }
    // The changes of every file are shown, so git itself first says which files those are.
    let mut ask = vec![name.text.as_str(), "--name-only", "--no-renames"];
    if name.text != "diff" {
        ask.push("--format=");
    }
    let looks = ["--patch", "-p", "-u", "--oneline", "--graph", "--stat", "--shortstat", "--numstat", "--summary"];
    let looks = |word: &str| {
        looks.contains(&word) || ["--format", "--pretty", "--unified", "-U", "--color"].iter().any(|start| word.starts_with(*start))
    };
    ask.extend(shown.iter().copied().filter(|word| !looks(word)));
    let top = PathBuf::from(git_says(&folder, &["rev-parse", "--show-toplevel"])?.trim_end());
    git_says(&folder, &ask)?.lines().all(|file| !guard.blocks(&top.join(file))).then_some(())
}

/// No setting, hook or nested repository that makes git run another program, or fetch over the network.
fn no_git_helpers(folder: &Path, looks_at_files: bool) -> Option<()> {
    for entry in git_says(folder, &["config", "--null", "--list"])?.split('\0').filter(|entry| !entry.is_empty()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        // Only the part between the first and the last dot can have capitals.
        let key = key.to_ascii_lowercase();
        let last = key.rsplit('.').next().unwrap_or_default();
        let runs = match key.split('.').next().unwrap_or_default() {
            "core" => {
                matches!(last, "hookspath" | "pager" | "alternaterefscommand") || last == "fsmonitor" && value != "false"
            }
            "pager" | "submodule" | "trace2" => true,
            "format" | "pretty" => value.contains("%G"),
            "diff" => matches!(last, "external" | "command" | "textconv"),
            // git-lfs and the like turn files into other files while git compares them.
            "filter" => looks_at_files && matches!(last, "clean" | "smudge" | "process"),
            "log" => last == "showsignature" && value != "false",
            "extensions" => last == "partialclone",
            "remote" => matches!(last, "promisor" | "partialclonefilter"),
            _ => false,
        };
        if runs {
            return None;
        }
    }
    if looks_at_files {
        let hook = git_says(folder, &["rev-parse", "--git-path", "hooks/post-index-change"])?;
        // A repository inside this one brings settings of its own.
        let nested = git_says(folder, &["ls-files", "--stage"])?.lines().any(|line| line.starts_with("160000 "));
        if nested || fs::symlink_metadata(folder.join(hook.trim_end())).is_ok() {
            return None;
        }
    }
    Some(())
}

/// What git answers, when it answers well and briefly. It runs without optional writes and without input.
fn git_says(folder: &Path, args: &[&str]) -> Option<String> {
    crate::git_tools::here().ok()?;
    let mut child = std::process::Command::new("git")
        .args(["--no-pager", "--no-optional-locks"])
        .arg("-C")
        .arg(folder)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut said = Vec::new();
    let read = child.stdout.take()?.take(MAX_GIT_OUTPUT + 1).read_to_end(&mut said);
    if read.is_err() || said.len() as u64 > MAX_GIT_OUTPUT {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    child.wait().ok()?.success().then(|| String::from_utf8(said).ok()).flatten()
}

#[cfg(test)]
mod tests;
