//! The bridge checks consent and opens values. Only the local CLI starts the
//! command, so it retains the calling agent's sandbox.
use super::{Proposal, Session, Status, review};
use crate::{Workspace, history::now};
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::UnixStream as BlockingStream,
    },
    path::{Path, PathBuf},
    process,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    time::timeout,
};

pub(crate) const SESSION_ENV: &str = "SWARMHUB_VAULT_SESSION";
const DENIED: &str = "An approved Vault request for this agent and name is required.";
const UNAVAILABLE: &str = "Cannot reach Vault. Check the workspace connection and local socket access, then retry.";
const NO_SESSION: &str = "Run Vault from a SwarmHub agent with Vault credentials.";
const INVALID_SESSION: &str = "Vault could not verify this credential. Check the bot’s Vault session status in Details.";
const INACTIVE: &str = "Vault could not confirm a live agent. Check the workspace connection and retry.";
pub(crate) const USAGE: &str = "Vault: swarmhub-herdr vault request --name NAME --label LABEL --description DESCRIPTION\n       swarmhub-herdr vault propose --name NAME (--from-chat REF | --stdin)\n       swarmhub-herdr vault status --name NAME\n       swarmhub-herdr vault exec --name NAME [--name NAME ...] -- COMMAND [ARG ...]";
const IO_TIME: Duration = Duration::from_secs(5);
// A 4096-byte single line may double in size through JSON escaping.
const REQUEST_LIMIT: u64 = 16 * 1024;
const RESPONSE_LIMIT: u64 = 128 * 1024;
const REASON_LIMIT: usize = 2000;

#[derive(Deserialize, Serialize)]
struct Call {
    session: String,
    action: Action,
}

#[derive(Deserialize, Serialize)]
enum Action {
    Request {
        name: String,
        label: String,
        description: String,
    },
    Propose {
        name: String,
        source: Source,
    },
    Status {
        name: String,
    },
    Exec {
        names: Vec<String>,
    },
    /// The main bot decides on a request of another bot (`review`).
    Review {
        verdict: review::Verdict,
        kind: String,
        id: i64,
        reason: Option<String>,
    },
}

#[derive(Deserialize, Serialize)]
enum Source {
    Chat(String),
    Stdin(String),
}

#[derive(Deserialize, Serialize)]
enum Reply {
    Status(String),
    Values(Vec<(String, String)>),
    /// What a decision did, without any value.
    Reviewed(String),
    Refused(String),
    Denied,
    InvalidSession,
    Inactive,
    Unavailable,
}

fn socket_path(journal: &Path) -> PathBuf {
    let path = journal.with_file_name("vault.sock");
    // A managed account may reach the same journal via a long HOME symlink.
    // Shorten the parent only, never follow a symlink at the socket itself.
    if path.as_os_str().len() > 103
        && let Some(parent) = journal.parent().and_then(|dir| dir.canonicalize().ok())
    {
        let candidate = parent.join("vault.sock");
        if candidate.as_os_str().len() < path.as_os_str().len() {
            return candidate;
        }
    }
    path
}

pub(crate) fn listen(w: Workspace) -> io::Result<()> {
    if w.vault.is_none() {
        return Ok(());
    }
    let path = socket_path(w.history.file());
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
        Ok(_) => return Err(io::Error::other("Vault socket path is not a socket")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let slots = Arc::new(Semaphore::new(16));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let w = w.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let _ = serve(w, stream).await;
            });
        }
    });
    Ok(())
}

async fn serve(w: Workspace, mut stream: UnixStream) -> io::Result<()> {
    let mut line = Vec::new();
    timeout(
        IO_TIME,
        tokio::io::BufReader::new(&mut stream)
            .take(REQUEST_LIMIT)
            .read_until(b'\n', &mut line),
    ).await??;
    let call: Call = decode(&line)?;
    let reply = dispatch(w, call).await;
    let bytes = encode(&reply)?;
    timeout(IO_TIME, stream.write_all(&bytes)).await??;
    Ok(())
}

async fn dispatch(w: Workspace, call: Call) -> Reply {
    let Some(vault) = &w.vault else { return Reply::Unavailable };
    if !call.action.valid() || vault.ensure_session_signer(w.history.file()).await.is_err() {
        return Reply::Unavailable;
    }
    let Some(session) = vault.requests.authenticate(&call.session) else {
        return Reply::InvalidSession;
    };
    if !active(&w, &session, vault).await {
        return Reply::Inactive;
    }
    tokio::task::spawn_blocking(move || handle(w, session, call.action))
        .await
        .unwrap_or(Reply::Unavailable)
}

async fn active(w: &Workspace, session: &Session, vault: &super::Vault) -> bool {
    w.launched_session(&session.launch).await.ok().flatten().is_some_and(|agent| {
        match agent.vault_kid() {
            Some(kid) => Some(kid) == vault.session_key_id(),
            // A Core session from before the label. A holder session always names its key.
            None => !agent.is_holder(),
        }
    })
}

fn handle(w: Workspace, session: Session, action: Action) -> Reply {
    let Some(vault) = w.vault else {
        return Reply::Unavailable;
    };
    let Ok(mut db) = w.history.db() else {
        return Reply::Unavailable;
    };
    let at = now();
    match action {
        Action::Request { name, label, description } => vault
            .check(&db)
            .ok()
            .and_then(|_| vault.requests.submit(&db, &vault, &session, &name, &label, &description, None, true, at).ok())
            .map_or(Reply::Unavailable, submitted),
        Action::Propose { name, source } => {
            if vault.check(&db).is_err() {
                return Reply::Unavailable;
            }
            let (proposal, label) = match source {
                Source::Chat(id) => (vault.requests.claim(&session, &id, at), "Value from your chat"),
                Source::Stdin(value) => (Proposal::seal(&value).ok(), "Value supplied by the agent"),
            };
            let Some(proposal) = proposal else {
                return Reply::Status("unavailable".into());
            };
            vault.requests.submit(
                &db, &vault, &session, &name, label,
                "Save this hidden value only if you recognize the source and key. Saving gives the agent no access.",
                Some(proposal), true, at,
            ).map_or(Reply::Unavailable, submitted)
        }
        Action::Status { name } => vault.requests
            .status(&db, &vault, &session, &name, at)
            .map_or(Reply::Unavailable, |state| Reply::Status(state.into())),
        Action::Exec { names } => vault.requests
            .take(&mut db, &vault, &session, &names, at)
            .map_or(Reply::Denied, Reply::Values),
        Action::Review { verdict, kind, id, reason } => {
            let done = vault.requests.review(&mut db, &vault, &session, verdict, &kind, id, reason.as_deref(), at);
            match done {
                Ok(done) => {
                    w.history.notify_changed();
                    // The decision and its message to the requesting bot are now visible to the delivery loop.
                    crate::bots::desk::kick();
                    Reply::Reviewed(serde_json::to_string_pretty(&done).unwrap_or_default())
                }
                Err(why) => Reply::Refused(why),
            }
        }
    }
}

/// A request that waits may have put a note before the main bot.
fn submitted(state: &'static str) -> Reply {
    if state == "pending" {
        crate::bots::desk::kick();
    }
    Reply::Status(state.into())
}

pub(super) fn env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name.as_bytes().first().is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !super::super::workload::reserved_name(name)
        && !["SWARMHUB_", "LD_", "DYLD_"].iter().any(|prefix| name.starts_with(prefix))
        && !matches!(name, "PATH" | "BASH_ENV" | "ENV")
}

fn metadata(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.len() <= max && !text.chars().any(char::is_control)
        && crate::secret_mask::mask(text) == text
}

impl Action {
    fn valid(&self) -> bool {
        match self {
            Self::Request { name, label, description } => env_name(name) && metadata(name, 80)
                && metadata(label, 120) && metadata(description, 500),
            Self::Propose { name, source } => env_name(name) && metadata(name, 80) && match source {
                Source::Chat(id) => id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                Source::Stdin(value) => super::validate_value(value).is_ok()
                    && (value.len() < 4 || !name.to_ascii_lowercase().contains(&value.to_ascii_lowercase())),
            },
            Self::Status { name } => env_name(name),
            Self::Exec { names } => {
                (1..=8).contains(&names.len()) && names.iter().enumerate().all(|(index, name)| {
                    env_name(name) && !names[..index].iter().any(|other| other.eq_ignore_ascii_case(name))
                })
            }
            Self::Review { kind, id, reason, .. } => review::is_request_kind(kind) && *id > 0
                && reason.as_ref().is_none_or(|reason| reason.len() <= REASON_LIMIT),
        }
    }
}

fn encode(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value).map_err(|_| io::Error::other(UNAVAILABLE))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn decode<T: serde::de::DeserializeOwned>(line: &[u8]) -> io::Result<T> {
    if !line.ends_with(b"\n") {
        return Err(io::Error::other(UNAVAILABLE));
    }
    serde_json::from_slice(line).map_err(|_| io::Error::other(UNAVAILABLE))
}

// A bridge upgrade can briefly leave a missing or unbound socket. Retry
// connection only. A written request may already have consumed an approval.
fn connect(path: &Path) -> io::Result<BlockingStream> {
    let mut result = BlockingStream::connect(path);
    for delay in [100, 250, 500, 1000, 2000] {
        match &result {
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {}
            _ => break,
        }
        std::thread::sleep(Duration::from_millis(delay));
        result = BlockingStream::connect(path);
    }
    result
}

fn exchange(action: Action) -> Result<Reply, &'static str> {
    let journal = env::var_os("SWARMHUB_JOURNAL")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(NO_SESSION)?;
    let session = env::var(SESSION_ENV).ok().filter(|s| !s.is_empty()).ok_or(NO_SESSION)?;
    let message = encode(&Call { session, action }).map_err(|_| UNAVAILABLE)?;
    let mut stream = connect(&socket_path(&journal)).map_err(|_| UNAVAILABLE)?;
    stream.set_read_timeout(Some(Duration::from_secs(30))).map_err(|_| UNAVAILABLE)?;
    stream.set_write_timeout(Some(IO_TIME)).map_err(|_| UNAVAILABLE)?;
    stream.write_all(&message).map_err(|_| UNAVAILABLE)?;
    let mut line = Vec::new();
    BufReader::new(stream).take(RESPONSE_LIMIT).read_until(b'\n', &mut line).map_err(|_| UNAVAILABLE)?;
    decode(&line).map_err(|_| UNAVAILABLE)
}

/// `bot inbox approve|dismiss|escalate` and the same MCP tools, for a Vault request. The road of the other Inbox items
/// knows its caller by the launch key, which every agent can read in the journal. This one carries the signed session.
pub(crate) fn decide_request(verdict: review::Verdict, kind: &str, id: i64, reason: Option<&str>) -> Result<String, String> {
    if env::var_os(SESSION_ENV).is_none_or(|session| session.is_empty()) {
        return Err(review::NEEDS_SESSION.into());
    }
    let action = Action::Review { verdict, kind: kind.into(), id, reason: reason.map(str::to_owned) };
    if !action.valid() {
        return Err(format!("Use a positive id and a reason of up to {REASON_LIMIT} bytes."));
    }
    match exchange(action)? {
        Reply::Reviewed(done) => Ok(done),
        Reply::Refused(why) => Err(why),
        Reply::InvalidSession => Err(INVALID_SESSION.into()),
        Reply::Inactive => Err(INACTIVE.into()),
        _ => Err(UNAVAILABLE.into()),
    }
}

fn option(args: &mut impl Iterator<Item = OsString>, expected: &str) -> Result<String, &'static str> {
    if args.next().as_deref().is_some_and(|flag| flag == expected) {
        return args.next().and_then(|value| value.into_string().ok()).ok_or(USAGE);
    }
    Err(USAGE)
}

fn read_value(input: impl Read) -> Result<String, &'static str> {
    const INVALID: &str = "Pipe one secret line (1–4096 bytes) to Vault on stdin.";
    let mut value = String::new();
    input.take((super::super::SECRET_LIMIT + 3) as u64)
        .read_to_string(&mut value).map_err(|_| INVALID)?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') { value.pop(); }
    }
    super::validate_value(&value).map_err(|_| INVALID)?;
    Ok(value)
}

fn proposal_source(mut args: impl Iterator<Item = OsString>, input: impl Read, tty: bool) -> Result<Source, &'static str> {
    match args.next().as_deref().and_then(|s| s.to_str()) {
        Some("--stdin") if args.next().is_none() && !tty => read_value(input).map(Source::Stdin),
        Some("--from-chat") => {
            let id = args.next().and_then(|s| s.into_string().ok()).ok_or(USAGE)?;
            if args.next().is_some() { return Err(USAGE); }
            Ok(Source::Chat(id))
        }
        _ => Err(USAGE),
    }
}

pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(2).peekable();
    let command = args.next().ok_or(USAGE)?;
    let name = option(&mut args, "--name")?;
    if !env_name(&name) {
        return Err("Use a Vault name suitable for an environment variable.".into());
    }
    let mut exec = None;
    let action = match command.to_str() {
        Some("propose") => Action::Propose {
            name: name.clone(),
            source: proposal_source(&mut args, io::stdin().lock(), io::stdin().is_terminal())?,
        },
        Some("request") => {
            let label = option(&mut args, "--label")?;
            let description = option(&mut args, "--description")?;
            if args.next().is_some() {
                return Err(USAGE.into());
            }
            Action::Request { name: name.clone(), label, description }
        }
        Some("status") if args.next().is_none() => Action::Status { name: name.clone() },
        Some("exec") => {
            let mut names = vec![name.clone()];
            while args.peek().is_some_and(|flag| flag == "--name") {
                if names.len() >= 8 {
                    return Err(USAGE.into());
                }
                names.push(option(&mut args, "--name")?);
            }
            if args.next().as_deref().is_none_or(|separator| separator != "--") {
                return Err(USAGE.into());
            }
            exec = args.next().filter(|program| !program.is_empty());
            if exec.is_none() {
                return Err(USAGE.into());
            }
            Action::Exec { names }
        }
        _ => return Err(USAGE.into()),
    };
    if !action.valid() {
        return Err(USAGE.into());
    }
    match (exchange(action)?, exec) {
        (Reply::Status(status), None) => {
            let result = Status { status: &status, name };
            println!("{}", serde_json::to_string(&result)?);
        }
        (Reply::Values(values), Some(program)) => {
            let exit = super::output::run(program, args, &values)
                .map_err(|_| "Vault could not run the command or capture its output.")?;
            process::exit(exit);
        }
        (Reply::Denied, _) => return Err(DENIED.into()),
        (Reply::InvalidSession, _) => return Err(INVALID_SESSION.into()),
        (Reply::Inactive, _) => return Err(INACTIVE.into()),
        _ => return Err(UNAVAILABLE.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_never_lengthens_a_107_byte_linux_path() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let target = dir.path().join("t".repeat(110));
        fs::create_dir(&target).unwrap();
        let alias_len = 107 - dir.path().as_os_str().len() - "//vault.sock".len();
        let alias = dir.path().join("a".repeat(alias_len));
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let expected = alias.join("vault.sock");
        assert_eq!(expected.as_os_str().len(), 107);
        assert_eq!(socket_path(&alias.join("workspace.sqlite3")), expected);
    }

    #[test]
    fn managed_home_alias_uses_the_same_short_socket_across_rebinds() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let alias = dir.path().join("a".repeat(110));
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        let path = socket_path(&alias.join("workspace.sqlite3"));
        assert_eq!(path, dir.path().canonicalize().unwrap().join("vault.sock"));
        // Simulate the old process exiting before its replacement binds.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        std::thread::scope(|scope| {
            let client = scope.spawn(|| connect(&path));
            std::thread::sleep(Duration::from_millis(40));
            fs::remove_file(&path).unwrap();
            let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            client.join().unwrap().unwrap();
        });
    }

    #[tokio::test]
    async fn holder_survivor_authenticates_before_and_after_recovery_but_never_after_exit() {
        use crate::{
            holder::{auth::bind_private_socket, protocol::SessionMode, server::{HolderConfig, HolderServer}},
            sessions::{SessionBackend, holder::{HolderBackend, set_holder_for_test}},
        };
        let short = tempfile::tempdir_in("/tmp").unwrap();
        let socket = short.path().join("state/holder.sock");
        let listener = bind_private_socket(&socket).unwrap();
        let server = HolderServer::new(HolderConfig::default()).unwrap();
        let (shutdown, rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(server.serve(listener, rx));
        let (dir, history) = crate::bots::testing::journal(&["Research"]);
        let launch = "vault-holder";
        let vault = super::super::tests::file_vault(&dir);
        let token = vault.bot_session(launch, "Research", Some("research-id")).unwrap();
        let backend = HolderBackend::new(socket.clone(), 1, "holder", Some(history.clone()));
        let terminal = backend.spawn_direct(
            "Research".into(), launch.into(), "/bin/sleep".into(), vec!["30".into()], None,
            [(SESSION_ENV.into(), token.clone())].into(), SessionMode::Pipe,
            [("swarmhub.vault_kid".into(), vault.session_key_id().unwrap().into())].into(),
        ).await.unwrap();
        drop(backend);
        drop(vault);

        let recovered = HolderBackend::new(socket, 2, "holder", Some(history.clone()));
        set_holder_for_test(&history, recovered.clone());
        let mut w = crate::steer_turn_tests::test_workspace(short.path().join("no-core"), history);
        w.vault = Some(super::super::tests::reload_file(&dir).unwrap());
        let status = |session: String| Call { session, action: Action::Status { name: "REPORTS".into() } };
        assert!(matches!(dispatch(w.clone(), status(launch.into())).await, Reply::InvalidSession));
        assert!(matches!(dispatch(w.clone(), status(token.clone())).await, Reply::Status(s) if s == "unavailable"));
        assert_eq!(recovered.recover_startup().await.unwrap().running_sessions, 1);
        let request = Call { session: token.clone(), action: Action::Request {
            name: "REPORTS".into(), label: "Reports".into(), description: "Read".into(),
        }};
        assert!(matches!(dispatch(w.clone(), request).await, Reply::Status(s) if s == "pending"));
        let exec = Call { session: token.clone(), action: Action::Exec { names: vec!["REPORTS".into()] } };
        assert!(matches!(dispatch(w.clone(), exec).await, Reply::Denied));
        recovered.end_session(&terminal).await.unwrap();
        assert!(matches!(dispatch(w, status(token)).await, Reply::Inactive));
        shutdown.send(true).unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_request_goes_to_the_main_bot_and_only_its_signed_session_decides() {
        const SECRET: &str = "synthetic-credential-4f9aQ7zL";
        let (dir, history) = crate::bots::testing::journal(&["Jarvis", "Research"]);
        let vault = super::super::Vault::fixture();
        vault.put_connector(&history, "REPORTS", SECRET.into()).unwrap();
        let mut w = crate::steer_turn_tests::test_workspace(dir.path().join("unused.sock"), history);
        w.vault = Some(vault.clone());
        let session = |bot: &str, id: &str| {
            vault.requests.authenticate(&vault.bot_session(&format!("launch-{bot}"), bot, Some(id)).unwrap()).unwrap()
        };
        let status = || Action::Status { name: "REPORTS".into() };
        let request = Action::Request { name: "REPORTS".into(), label: "Reports".into(), description: "Read".into() };
        let before = crate::bots::desk::kick_count();
        assert!(matches!(handle(w.clone(), session("Research", "research-id"), request), Reply::Status(s) if s == "pending"));
        assert!(crate::bots::desk::kick_count() > before, "the main bot is woken now");
        assert!(vault.requests.list(now()).unwrap().is_empty(), "the person is not asked yet");

        let id = vault.inbox("jarvis-id", None, now()).unwrap().0[0]["id"].as_i64().unwrap();
        let approve = |kind: &str, id: i64| Action::Review {
            verdict: review::Verdict::Approve, kind: kind.into(), id, reason: Some("needed".into()),
        };
        assert!(approve("vault_request", id).valid());
        assert!(!approve("vault_request", 0).valid() && !approve("email_draft", id).valid());
        let Reply::Refused(why) = handle(w.clone(), session("Research", "research-id"), approve("vault_request", id)) else {
            panic!("another bot decided");
        };
        assert!(why.contains("403"), "{why}");
        let Reply::Reviewed(done) = handle(w.clone(), session("Jarvis", "jarvis-id"), approve("vault_request", id)) else {
            panic!("the main bot could not decide");
        };
        assert!(done.contains("REPORTS") && !done.contains(SECRET), "{done}");
        assert!(matches!(handle(w.clone(), session("Research", "research-id"), status()), Reply::Status(s) if s == "approved"));
        assert!(matches!(handle(w, session("Jarvis", "jarvis-id"), status()), Reply::Status(s) if s == "unavailable"));
    }

    #[test]
    fn stdin_proposals_allow_short_overlaps_but_reject_embedded_values_regardless_of_case() {
        let valid = |name: &str, value: &str| Action::Propose {
            name: name.into(),
            source: Source::Stdin(value.into()),
        }.valid();
        assert!(valid("PIN_1", "1"));
        assert!(valid("PIN_12", "12"));
        assert!(valid("API_KEY", "KEY"));
        assert!(!valid("PIN_AbCd", "aBcD"));
        assert!(!valid("TOKEN_ABC123", "abc123"));
        assert!(valid("TOKEN_ABC123", "abc124"));
    }

    #[test]
    fn proposals_never_take_a_value_argument_or_echo_invalid_input() {
        let parse = |args: &[&str], tty| proposal_source(
            args.iter().map(OsString::from), &b" 004912 \r\n"[..], tty,
        );
        assert!(matches!(parse(&["--stdin"], false), Ok(Source::Stdin(value)) if value == " 004912 "));
        assert!(parse(&["--stdin"], true).is_err());
        for args in [vec!["--value", "004912"], vec!["--stdin", "004912"], vec![], vec!["--from-chat"]] {
            assert!(matches!(parse(&args, false), Err(USAGE)));
        }
        let huge = "z".repeat(4097);
        for invalid in ["", "\n", "004912\n\n", "004912\r", "004912\nsecond", "004912\0", &huge] {
            assert!(!read_value(invalid.as_bytes()).unwrap_err().contains("004912"));
        }
        assert!(read_value(&[0xff][..]).is_err());
        assert_eq!(read_value("z".repeat(4096).as_bytes()).unwrap().len(), 4096);
        for (name, source) in [
            ("PATH", Source::Stdin("test".into())),
            ("OK", Source::Chat("bad".into())),
            ("OK", Source::Stdin("a\nb".into())),
            ("VALUE_004912", Source::Stdin("004912".into())),
        ] {
            assert!(!Action::Propose { name: name.into(), source }.valid());
        }
    }
}
