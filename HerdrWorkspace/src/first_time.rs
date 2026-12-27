//! The questions an agent program asks a person the first time it works for this server, answered ahead.
//!
//! Claude Code asks once per folder whether the folder is trusted, in its terminal, where no chat shows the
//! question; a bot's first message would wait there forever. A person who sets a computer up through the app
//! agrees, in one step that says so in plain words, that SwarmHub tells Claude Code to trust the one folder the
//! bots work in. This module makes exactly that entry, the way Claude Code's own documentation names for doing
//! it by hand (`projects["<folder>"].hasTrustDialogAccepted` in `~/.claude.json`), and takes it out again.
//!
//! The rules it keeps:
//! - It changes one member of one object. Everything else in the file keeps its text and its order (`json_edit`).
//! - The file is replaced in one step, with its permissions, and only if nobody changed it meanwhile. The file as
//!   it was before the first change is kept beside it (`….before-swarmhub`).
//! - A file that is missing (the program was never started here), unreadable, or not of the expected shape is
//!   left alone, and the answer says so: the app then shows the question to the person instead.
//! - What was changed is written down in the server's data folder (`first-time.json`), so that `undo` removes
//!   exactly that and nothing a person did themselves.
//! - Nothing here allows a tool, skips a permission prompt, or changes a sandbox or approval setting.
//!
//! Claude Code also shows one-time notices about its own settings, in the terminal, before it reads a task: a helper
//! started in that moment waits at a dialog nobody sees. With the same agreement (`claude_notices`), `run-claude`
//! answers the ones listed in `NOTICES` the way the notice's own "keep" choice does, just before each start, by
//! writing what Claude Code writes when a person picks it. Only notices about Claude Code's own settings are listed;
//! a question about trust, a permission, a sign-in or anything not listed is left for the person.
//!
//! Before all of that, a Claude Code that was never opened by hand shows its welcome screens: a colour theme, how to
//! sign in, a note on safety. `claude auth login`, which is how the app signs it in, does not count as having seen
//! them, so the first bot of a new account would wait there. With the same agreement they are marked as seen, and
//! only for an account that is signed in: without one, the sign-in they lead to is the person's to do.
//!
//! Codex asks about the hooks `run-codex` gives it. Nothing is written for that: with the person's agreement,
//! which is written down here, `run-codex` tells Codex at each start that exactly those hooks are trusted
//! (`codex_agent::trust`). `undo` withdraws the agreement, and Codex asks again.

mod json_edit;

use json_edit::Node;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const RECORD: &str = "first-time.json";
const TRUST: &str = "hasTrustDialogAccepted";
const MAX_FILE: u64 = 64 * 1024 * 1024;

/// What was changed in an agent program's own settings, for `undo`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude: Option<Trusted>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    workspaces: Vec<Trusted>,
    /// The person agreed that `run-codex` tells Codex to trust the hooks it passes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    codex_hooks: bool,
    /// The person agreed that `run-claude` answers Claude Code's one-time settings notices (`NOTICES`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    claude_notices: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct Trusted {
    file: PathBuf,
    folder: String,
    /// The folder had no entry in the file before: `undo` removes the entry when it is empty again.
    made_entry: bool,
    /// The member was there and said something else (its text): `undo` puts that back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    was: Option<String>,
}

fn lock_record(data: &Path) -> std::io::Result<fs::File> {
    let lock = fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600)
        .open(data.join("first-time.lock"))?;
    lock.lock()?;
    Ok(lock)
}

impl Record {
    fn load(data: &Path) -> Self {
        fs::read(data.join(RECORD))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save(&self, data: &Path) -> std::io::Result<()> {
        if *self == Self::default() {
            return match fs::remove_file(data.join(RECORD)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        replace(
            &data.join(RECORD),
            serde_json::to_string_pretty(self)
                .map_err(std::io::Error::other)?
                .as_bytes(),
            0o600,
        )
    }
}

/// Writes `bytes` beside `path` and puts them in its place in one step.
fn replace(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("/"));
    let mut draft = tempfile::Builder::new()
        .prefix(".swarmhub-")
        .tempfile_in(folder)?;
    draft.write_all(bytes)?;
    draft.as_file().sync_all()?;
    fs::set_permissions(draft.path(), fs::Permissions::from_mode(mode))?;
    draft.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// Where Claude Code keeps what it remembers per folder: `.claude.json` in `CLAUDE_CONFIG_DIR`, else in the home folder.
pub(crate) fn claude_file(home: &Path) -> PathBuf {
    env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|folder| !folder.is_empty())
        .map(PathBuf::from)
        .filter(|folder| folder.is_absolute())
        .unwrap_or_else(|| home.to_path_buf())
        .join(".claude.json")
}

/// Why a file was left alone.
#[derive(Debug, PartialEq)]
enum Left {
    /// The program has never been started for this account: there is nothing to add to.
    Missing,
    /// The file is not what this code knows how to change.
    Unrecognised(&'static str),
    /// It could not be read or replaced.
    NotWritten(String),
}

impl Left {
    fn sentence(&self, file: &Path) -> String {
        match self {
            Self::Missing => format!(
                "Claude Code has not been started on this computer yet ({} is not there), so there was nothing to tell it. Sign in to Claude Code from Your AIs in setup.",
                file.display()
            ),
            Self::Unrecognised(what) => format!(
                "Claude Code's settings file ({}) is not in a form SwarmHub knows ({what}), so it was left as it is.",
                file.display()
            ),
            Self::NotWritten(why) => format!(
                "Claude Code's settings file ({}) could not be changed ({why}), so it was left as it is.",
                file.display()
            ),
        }
    }
}

fn read(file: &Path) -> Result<(String, fs::Metadata), Left> {
    let meta = match fs::symlink_metadata(file) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Left::Missing),
        Err(error) => return Err(Left::NotWritten(error.to_string())),
    };
    if !meta.is_file() {
        return Err(Left::Unrecognised("it is not an ordinary file"));
    }
    if meta.len() > MAX_FILE {
        return Err(Left::Unrecognised("it is larger than expected"));
    }
    let text = fs::read_to_string(file).map_err(|error| Left::NotWritten(error.to_string()))?;
    Ok((text, meta))
}

/// Applies `change` to the file's JSON and replaces the file, unless the change says there is nothing to do
/// (`Ok(None)`). The file must not have changed between the read and the replace; it is tried a few times, since
/// a running Claude Code rewrites this file often.
fn edit<T>(
    file: &Path,
    backup: bool,
    change: impl Fn(&mut Node) -> Result<Option<T>, Left>,
) -> Result<Option<T>, Left> {
    for _ in 0..5 {
        let (text, meta) = read(file)?;
        let mut tree = Node::read(&text).ok_or(Left::Unrecognised("it is not a JSON object"))?;
        let Some(done) = change(&mut tree)? else {
            return Ok(None);
        };
        let written = tree
            .write(&text)
            .ok_or(Left::Unrecognised("it could not be written again"))?;
        // What comes out must still be the file, with only this change: read it back before anything is replaced.
        if Node::read(&written).is_none() {
            return Err(Left::Unrecognised("it could not be written again"));
        }
        if backup {
            let mut name = file.file_name().unwrap_or_default().to_os_string();
            name.push(".before-swarmhub");
            let copy = file.with_file_name(name);
            if !copy.exists() {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&copy)
                    .and_then(|mut copy| copy.write_all(text.as_bytes()))
                    .map_err(|error| Left::NotWritten(error.to_string()))?;
            }
        }
        // Someone wrote the file meanwhile: start again from what is there now.
        if fs::read_to_string(file).ok().as_deref() != Some(text.as_str()) {
            std::thread::sleep(std::time::Duration::from_millis(150));
            continue;
        }
        replace(file, written.as_bytes(), meta.permissions().mode() & 0o777)
            .map_err(|error| Left::NotWritten(error.to_string()))?;
        return Ok(Some(done));
    }
    Err(Left::NotWritten(
        "it kept changing while SwarmHub tried".into(),
    ))
}

/// Has Claude Code trust `folder`. `Ok(None)`: it does already, and nothing was written.
fn trust(file: &Path, folder: &str) -> Result<Option<Trusted>, Left> {
    mark_trusted(file, folder, true)
}

fn mark_trusted(file: &Path, folder: &str, backup: bool) -> Result<Option<Trusted>, Left> {
    edit(file, backup, |tree| {
        let odd = Left::Unrecognised("its list of folders is not where it is expected");
        let (projects, _) = tree.object("projects").ok_or(odd)?;
        let odd = Left::Unrecognised("the folder's entry is not what is expected");
        let (entry, made_entry) = projects.object(folder).ok_or(odd)?;
        let was = entry.text_of(TRUST);
        if was.as_deref() == Some("true") {
            return Ok(None);
        }
        entry.set(TRUST, "true").ok_or(Left::Unrecognised(
            "the folder's entry is not what is expected",
        ))?;
        Ok(Some(Trusted {
            file: file.into(),
            folder: folder.into(),
            made_entry,
            was,
        }))
    })
}

/// Takes back what `trust` wrote: the member (or its earlier value), and the folder's entry when `trust` made it
/// and nothing else is in it. True when the file was changed.
fn untrust(trusted: &Trusted) -> Result<bool, Left> {
    let done = edit(&trusted.file, false, |tree| {
        let Some((projects, _)) = tree.object("projects") else {
            return Ok(None);
        };
        let Some((entry, made)) = projects.object(&trusted.folder) else {
            return Ok(None);
        };
        if made || entry.text_of(TRUST).as_deref() != Some("true") {
            // The entry is gone, or someone changed the answer since: it is theirs now.
            return Ok(None);
        }
        match &trusted.was {
            Some(was) => {
                entry.set(TRUST, was);
            }
            None => {
                entry.remove(TRUST);
            }
        }
        if trusted.made_entry && entry.is_empty_object() {
            projects.remove(&trusted.folder);
        }
        Ok(Some(()))
    })?;
    Ok(done.is_some())
}

/// A one-time notice Claude Code shows about its own settings, and how it remembers that it was answered.
struct Notice {
    /// What the notice says, for the person.
    about: &'static str,
    /// The top-level member of `.claude.json`: a list of the accounts it was shown to.
    asked_of: &'static str,
}

/// The notices `run-claude` answers. Each is answered "keep the current setting": the member is the one Claude Code
/// adds the account to when a person picks that (or presses Esc), so nothing about how it works changes.
const NOTICES: &[Notice] = &[Notice {
    about: "“Autocompact now defaults to …” (kept as it is)",
    asked_of: "lowerAutoWindowAskedOf",
}];

/// The top-level member of `.claude.json` that says the welcome screens were seen.
const WELCOMED: &str = "hasCompletedOnboarding";

/// Whether the welcome screens are still ahead for an account that is signed in already. A value this code does not
/// know is left to the person.
fn welcome_ahead(tree: &mut Node) -> bool {
    let signed_in = tree
        .text_of("oauthAccount")
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|account| account["accountUuid"].as_str().is_some_and(|id| !id.is_empty()));
    signed_in && matches!(tree.text_of(WELCOMED).as_deref(), None | Some("false"))
}

/// The ids Claude Code may file an answer under: the signed-in account, and this computer's id for an API key.
fn claude_ids(tree: &mut Node) -> Vec<String> {
    let account = tree
        .text_of("oauthAccount")
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|account| account["accountUuid"].as_str().map(str::to_owned));
    let device = tree
        .text_of("userID")
        .and_then(|text| serde_json::from_str::<String>(&text).ok());
    account
        .into_iter()
        .chain(device)
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .collect()
}

/// Marks each notice in `NOTICES` answered for this account, and the welcome screens as seen. `Ok(n)`: how many
/// were newly marked.
fn answer_notices_in(file: &Path) -> Result<usize, Left> {
    let done = edit(file, false, |tree| {
        let ids = claude_ids(tree);
        if ids.is_empty() {
            return Ok(None);
        }
        let mut marked = 0;
        if welcome_ahead(tree) {
            tree.set(WELCOMED, "true").ok_or(Left::Unrecognised("it is not a JSON object"))?;
            marked += 1;
        }
        for notice in NOTICES {
            let mut asked: Vec<String> = match tree.text_of(notice.asked_of) {
                None => Vec::new(),
                Some(text) => match serde_json::from_str(&text) {
                    Ok(list) => list,
                    // Not a list of ids: Claude Code keeps it some other way now. Leave it to the person.
                    Err(_) => continue,
                },
            };
            let before = asked.len();
            for id in &ids {
                if !asked.contains(id) {
                    asked.push(id.clone());
                }
            }
            if asked.len() == before {
                continue;
            }
            let text = serde_json::to_string(&asked).map_err(|_| Left::Unrecognised("it could not be written again"))?;
            tree.set(notice.asked_of, &text)
                .ok_or(Left::Unrecognised("it is not a JSON object"))?;
            marked += 1;
        }
        Ok((marked > 0).then_some(marked))
    })?;
    Ok(done.unwrap_or(0))
}

/// Whether the person agreed that `run-claude` answers Claude Code's one-time settings notices.
pub(crate) fn claude_notices_agreed(data: &Path) -> bool {
    Record::load(data).claude_notices
}

pub(crate) fn agree_claude_notices(data: &Path, agreed: bool) -> std::io::Result<()> {
    let _record_lock = lock_record(data)?;
    let mut record = Record::load(data);
    record.claude_notices = agreed;
    record.save(data)
}

/// What `prepare` says about the notices, in a sentence.
pub(crate) fn claude_notices_sentence() -> String {
    let list: Vec<_> = NOTICES.iter().map(|notice| notice.about).collect();
    format!(
        "Claude Code's one-time notices about its own settings are answered “keep the current setting” before each start, so helpers do not wait at them: {}. Its welcome screens are skipped once you are signed in.",
        list.join(", ")
    )
}

/// Called by `run-claude` just before Claude Code starts. Does nothing unless the person agreed; a file it does not
/// recognise is left alone, and Claude Code then shows the notice as it would anyway.
pub(crate) fn answer_claude_notices(journal: &Path) {
    let Some(data) = journal.parent() else { return };
    let Some(home) = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    else {
        return;
    };
    let _ = answer_claude_notices_at(data, &claude_file(&home));
}

/// `Ok(n)`: how many notices were newly marked answered (none without the person's agreement).
fn answer_claude_notices_at(data: &Path, file: &Path) -> Result<usize, Left> {
    if !claude_notices_agreed(data) {
        return Ok(0);
    }
    let Ok(lock) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data.join("claude-trust.lock"))
    else {
        return Err(Left::NotWritten("its lock could not be opened".into()));
    };
    lock.lock().map_err(|error| Left::NotWritten(error.to_string()))?;
    answer_notices_in(file)
}

/// Whether the person agreed that Codex is told to trust the hooks `run-codex` passes.
pub(crate) fn codex_hooks_agreed(data: &Path) -> bool {
    Record::load(data).codex_hooks
}

#[cfg(test)]
pub(crate) fn agree_codex_hooks(data: &Path, agreed: bool) -> std::io::Result<()> {
    let _record_lock = lock_record(data)?;
    let mut record = Record::load(data);
    record.codex_hooks = agreed;
    record.save(data)
}

/// Codex's part of `prepare`. `codex`: Codex as an agent would start it, in the bots' folder, or `None` when it
/// is not on this computer. It is asked, read-only, whether it reports the hooks in the form this code knows.
pub(crate) fn prepare_codex(
    data: &Path,
    exe: &Path,
    codex: impl Fn() -> Option<std::process::Command>,
) -> Option<Value> {
    let exe = exe.to_str()?;
    let standard = codex()?;
    let Ok(_record_lock) = lock_record(data) else {
        return Some(json!({"id": "codex", "done": false, "why": "SwarmHub could not lock the first-time settings."}));
    };
    let failed = |why: String| json!({"id": "codex", "done": false, "changed": false, "why": why});
    use crate::codex_agent::trust::{cached_flag, probe_and_cache};
    let Some(review) = codex() else {
        return Some(failed("Codex could not be found. Check its installation and retry preparation.".into()));
    };
    for (approvals, mode, command) in [
        (false, "standard hooks", standard),
        (true, "workspace approval hooks", review),
    ] {
        let (hooks, commands) = crate::codex_agent::hook_values(exe, approvals);
        if cached_flag(data, &command, &hooks).is_some() {
            continue;
        }
        let why = match probe_and_cache(data, command, &hooks, &commands) {
            Some((_, true)) => continue,
            Some(_) => format!("SwarmHub could not save usable preparation for Codex’s {mode}. Review the hooks when Codex starts, or retry preparation."),
            None => format!("Codex did not list its {mode} in a form SwarmHub knows. Review the hooks when Codex starts, or retry preparation."),
        };
        let mut receipt = failed(why);
        if approvals {
            receipt["what"] = json!("SwarmHub prepared Codex’s standard hooks.");
        }
        return Some(receipt);
    }
    if !codex().is_some_and(|command| codex_hook_caches_ready(data, exe, &command)) {
        return Some(failed("SwarmHub could not read usable preparation for both Codex hook modes. Check its installation and retry preparation.".into()));
    }
    let mut record = Record::load(data);
    record.codex_hooks = true;
    Some(match record.save(data) {
        Ok(()) => json!({"id": "codex", "done": true, "changed": false,
            "what": "Codex is told at launch to trust SwarmHub’s standard and workspace approval hooks. Its settings file was left intact."}),
        Err(error) => {
            let mut receipt = failed(format!("SwarmHub could not save Codex’s hook agreement ({error}). Review its hooks when Codex starts, or retry preparation."));
            receipt["what"] = json!("SwarmHub prepared Codex’s standard and workspace approval hooks.");
            receipt
        }
    })
}

pub(crate) fn codex_hook_caches_ready(data: &Path, exe: &str, codex: &std::process::Command) -> bool {
    [false, true].into_iter().all(|approvals| {
        let (hooks, _) = crate::codex_agent::hook_values(exe, approvals);
        crate::codex_agent::trust::cached_flag(data, codex, &hooks).is_some()
    })
}

/// Answers ahead what the agent programs would ask the first time they work in `folder`, the folder the bots
/// work in. Returns one entry per program for the app: `done` (nothing will be asked), and when not, `why` in a
/// sentence. `exe`: this server's program, as the starter templates name it. `claude`: Claude Code is here.
pub(crate) fn prepare(
    home: &Path,
    data: &Path,
    folder: &Path,
    exe: &Path,
    claude: bool,
    codex: impl Fn() -> Option<std::process::Command>,
) -> Value {
    // Only for the programs that are on this computer: nothing is told to a program nobody uses here.
    let mut answers = Vec::new();
    if claude {
        answers.push(prepare_claude(home, data, folder));
    }
    answers.extend(prepare_codex(data, exe, codex));
    Value::Array(answers)
}

fn prepare_claude(home: &Path, data: &Path, folder: &Path) -> Value {
    let Ok(_record_lock) = lock_record(data) else {
        return json!({"id": "claude", "done": false, "why": "SwarmHub could not lock the first-time settings."});
    };
    let mut record = Record::load(data);
    let file = claude_file(home);
    // The folder as Claude Code names it: the path it is started in, with links resolved.
    let named = folder
        .canonicalize()
        .unwrap_or_else(|_| folder.to_path_buf());
    match named.to_str() {
        None => json!({"id": "claude", "done": false, "changed": false,
                       "why": "The bots' folder has a name SwarmHub cannot write down for Claude Code."}),
        Some(named) => match trust(&file, named) {
            Ok(Some(trusted)) => {
                // The bots' folder is another than last time: what was written for the old one is taken back.
                if let Some(old) = record.claude.take().filter(|old| old.folder != named) {
                    let _ = untrust(&old);
                }
                record.claude = Some(trusted);
                let saved = record.save(data).is_ok();
                json!({"id": "claude", "done": true, "changed": true, "file": file, "folder": named, "recorded": saved,
                       "what": format!("Told Claude Code to trust the bots' folder ({named}).")})
            }
            Ok(None) => {
                json!({"id": "claude", "done": true, "changed": false, "file": file, "folder": named,
                               "what": format!("Claude Code already trusts the bots' folder ({named}).")})
            }
            Err(left) => json!({"id": "claude", "done": false, "changed": false, "file": file,
                                "why": left.sentence(&file)}),
        },
    }
}

/// Only trust folders created by this installation. Serialize edits and keep the existing Claude preferences.
pub(crate) fn trust_workspace(journal: &Path, folder: &Path) -> Result<(), ()> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(())?;
    let file = claude_file(&home);
    trust_workspace_at(journal.parent().ok_or(())?, &file, folder)
}

/// Pre-trusts a SwarmHub-managed working directory (the bots root, a bot workspace, any repo or git
/// worktree inside it, or an isolated review directory) in `~/.claude.json` so Claude Code helpers
/// and bots never block at the interactive folder-trust dialog. Non-managed folders are left untouched.
pub(crate) fn trust_claude_folder(journal: &Path, folder: &Path) -> Result<(), ()> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(())?;
    let file = claude_file(&home);
    let workspace_root = crate::core::bot_workspace_root().ok().flatten();
    trust_claude_folder_at(
        journal.parent().ok_or(())?,
        &file,
        folder,
        workspace_root.as_deref(),
    )
}

fn has_workspace_marker(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join(".swarmhub-workspace"))
        .is_ok_and(|meta| meta.is_file() && meta.len() == 0)
}

fn is_managed_claude_folder(
    data: &Path,
    canonical_folder: &Path,
    workspace_root: Option<&Path>,
) -> bool {
    if canonical_folder.ancestors().any(has_workspace_marker) {
        return true;
    }
    if let Some(root) = workspace_root
        && let Ok(root_canon) = root.canonicalize()
        && canonical_folder.starts_with(&root_canon)
    {
        return true;
    }
    let reviews = data.join("reviews");
    if let Ok(reviews_canon) = reviews.canonicalize()
        && canonical_folder.starts_with(&reviews_canon)
    {
        return true;
    }
    false
}

fn trust_workspace_at(data: &Path, file: &Path, folder: &Path) -> Result<(), ()> {
    if !has_workspace_marker(folder) {
        return Ok(());
    }
    let named = folder.to_str().ok_or(())?;
    write_trusted_workspace(data, file, named)
}

fn trust_claude_folder_at(
    data: &Path,
    file: &Path,
    folder: &Path,
    workspace_root: Option<&Path>,
) -> Result<(), ()> {
    let Ok(canonical) = folder.canonicalize() else {
        return Ok(());
    };
    if !is_managed_claude_folder(data, &canonical, workspace_root) {
        return Ok(());
    }
    let named = canonical.to_str().ok_or(())?;
    write_trusted_workspace(data, file, named)
}

fn write_trusted_workspace(data: &Path, file: &Path, named: &str) -> Result<(), ()> {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data.join("claude-trust.lock"))
        .map_err(|_| ())?;
    lock.lock().map_err(|_| ())?;
    let _record_lock = lock_record(data).map_err(|_| ())?;
    if matches!(fs::symlink_metadata(file), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        // Persist without replacing settings Claude may just have created in another process.
        let mut draft =
            tempfile::NamedTempFile::new_in(file.parent().ok_or(())?).map_err(|_| ())?;
        draft.write_all(b"{}").map_err(|_| ())?;
        draft.as_file().sync_all().map_err(|_| ())?;
        if let Err(error) = draft.persist_noclobber(file)
            && error.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(());
        }
    }
    let mut record = Record::load(data);
    if let Some(trusted) = mark_trusted(file, named, false).map_err(|_| ())? {
        if record
            .workspaces
            .iter()
            .all(|known| known.folder != named || known.file != file)
        {
            record.workspaces.push(trusted);
            record.save(data).map_err(|_| ())?;
        }
    }
    Ok(())
}

/// Removes what `prepare` wrote. Returns what it did, one sentence each.
pub(crate) fn undo(data: &Path) -> Vec<String> {
    if !data.is_dir() {
        return Vec::new();
    }
    let Ok(_record_lock) = lock_record(data) else {
        return vec!["SwarmHub could not lock the first-time settings.".into()];
    };
    let mut record = Record::load(data);
    let mut did = Vec::new();
    for trusted in record
        .claude
        .take()
        .into_iter()
        .chain(std::mem::take(&mut record.workspaces))
    {
        match untrust(&trusted) {
            Ok(true) => did.push(format!(
                "Claude Code no longer trusts the bots' folder ({}) on SwarmHub's word.",
                trusted.folder
            )),
            Ok(false) => {}
            Err(left) => {
                did.push(left.sentence(&trusted.file));
                record.workspaces.push(trusted);
            }
        }
    }
    if record.claude_notices {
        record.claude_notices = false;
        did.push("Claude Code's one-time notices are no longer answered on SwarmHub's word; it shows them again from now on.".into());
    }
    if record.codex_hooks {
        record.codex_hooks = false;
        did.push("Codex is no longer told to trust the commands SwarmHub gives it.".into());
    }
    let _ = record.save(data);
    crate::codex_agent::trust::forget(data);
    did
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_preparation_requires_usable_caches_for_both_hook_modes() {
        let data = tempfile::tempdir().unwrap();
        let exe = Path::new("/fixture/workspace");
        let binary = data.path().join("codex");
        fs::write(&binary, r#"#!/bin/sh
read -r initialize
printf '%s\n' '{"id":1,"result":{}}'
read -r initialized
read -r request
for arg do
    case "$arg" in
        hooks.PermissionRequest=*) printf '%s\n' "$REVIEW_REPLY"; exit ;;
    esac
done
printf '%s\n' "$STANDARD_REPLY"
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let reply = |approvals| {
            let (_, commands) = crate::codex_agent::hook_values(exe.to_str().unwrap(), approvals);
            let mut selected = vec![&commands[0], &commands[1], &commands[1]];
            if approvals {
                selected.push(&commands[2]);
            }
            let hooks = selected.into_iter().enumerate().map(|(index, command)| json!({
                "key": format!("fixture:{index}"),
                "command": command,
                "source": "sessionFlags",
                "currentHash": format!("sha256:{:064x}", index + 1),
            })).collect::<Vec<_>>();
            json!({"id": 2, "result": {"data": [{"hooks": hooks}]}}).to_string()
        };
        let codex = || {
            let mut command = std::process::Command::new(&binary);
            command.env("STANDARD_REPLY", reply(false)).env("REVIEW_REPLY", reply(true));
            Some(command)
        };
        let review_cache = data.path().join("codex-hook-review-trust.json");
        fs::create_dir(&review_cache).unwrap();
        let failed = prepare_codex(data.path(), exe, codex).unwrap();
        assert_eq!(failed["done"], false);
        assert!(failed["what"].as_str().unwrap().contains("standard hooks"));
        assert!(failed["why"].as_str().unwrap().contains("workspace approval hooks"));
        assert!(!codex_hooks_agreed(data.path()));
        let (standard, _) = crate::codex_agent::hook_values(exe.to_str().unwrap(), false);
        assert!(crate::codex_agent::trust::cached_flag(data.path(), &codex().unwrap(), &standard).is_some());
        assert!(!codex_hook_caches_ready(data.path(), exe.to_str().unwrap(), &codex().unwrap()));

        fs::remove_dir(&review_cache).unwrap();
        let prepared = prepare_codex(data.path(), exe, codex).unwrap();
        assert_eq!(prepared["done"], true);
        assert!(codex_hooks_agreed(data.path()));
        assert!(codex_hook_caches_ready(data.path(), exe.to_str().unwrap(), &codex().unwrap()));
        fs::remove_file(review_cache).unwrap();
        assert!(!codex_hook_caches_ready(data.path(), exe.to_str().unwrap(), &codex().unwrap()));
    }

    #[test]
    fn workspace_trust_is_scoped_and_preserves_other_preferences() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join(".claude.json");
        fs::write(
            &config,
            br#"{"numStartups":7,"projects":{"/unrelated":{"allowedTools":["Read"]}}}"#,
        )
        .unwrap();
        let ada = root.path().join("ada");
        let bea = root.path().join("bea");
        let existing = root.path().join("existing");
        for path in [&ada, &bea, &existing] {
            fs::create_dir(path).unwrap();
        }
        for path in [&ada, &bea] {
            fs::write(path.join(".swarmhub-workspace"), b"").unwrap();
        }
        for path in [&ada, &bea, &existing] {
            trust_workspace_at(root.path(), &config, path).unwrap();
        }
        let value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(value["numStartups"], 7);
        assert_eq!(
            value["projects"]["/unrelated"]["allowedTools"],
            json!(["Read"])
        );
        for path in [&ada, &bea] {
            assert_eq!(value["projects"][path.to_str().unwrap()][TRUST], true);
        }
        assert!(value["projects"][existing.to_str().unwrap()].is_null());
        assert_eq!(Record::load(root.path()).workspaces.len(), 2);
        undo(root.path());
        let value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(value["projects"], json!({"/unrelated": {"allowedTools": ["Read"]}}));
    }

    #[test]
    fn claude_helper_trust_covers_root_repos_worktrees_reviews_and_blocks_escapes() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let reviews = data.join("reviews").join("review-abc");
        let agents_root = root.path().join("swarmhub-agents");
        let bot_ws = agents_root.join("bot-uuid");
        let repo = bot_ws.join("swarmhub");
        let worktree = repo.join(".swarmhub-worktrees").join("fix-claude-trust");
        let unrelated = root.path().join("unrelated");
        let escape_link = bot_ws.join("escape");
        for dir in [&reviews, &worktree, &unrelated] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(bot_ws.join(".swarmhub-workspace"), b"").unwrap();
        std::os::unix::fs::symlink(&unrelated, &escape_link).unwrap();

        let config = root.path().join(".claude.json");
        fs::write(&config, r#"{"projects":{}}"#).unwrap();

        // Managed folders: bots root, bot workspace, nested repo, nested git worktree, isolated review dir.
        for managed in [&agents_root, &bot_ws, &repo, &worktree, &reviews] {
            trust_claude_folder_at(&data, &config, managed, Some(&agents_root)).unwrap();
        }
        // Unmanaged folders (direct or via symlink escape) must NOT be trusted.
        for blocked in [&unrelated, &escape_link] {
            trust_claude_folder_at(&data, &config, blocked, Some(&agents_root)).unwrap();
        }

        let value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        for managed in [&agents_root, &bot_ws, &repo, &worktree, &reviews] {
            let key = managed.canonicalize().unwrap();
            assert_eq!(
                value["projects"][key.to_str().unwrap()][TRUST],
                true,
                "expected {} to be pre-trusted",
                key.display()
            );
        }
        let unrelated_key = unrelated.canonicalize().unwrap();
        assert!(
            value["projects"][unrelated_key.to_str().unwrap()].is_null(),
            "unrelated folder must not be trusted"
        );
        assert!(
            value["projects"][escape_link.to_str().unwrap()].is_null(),
            "symlink escape must not be trusted"
        );
        assert_eq!(Record::load(&data).workspaces.len(), 5);

        // Second call is idempotent.
        trust_claude_folder_at(&data, &config, &worktree, Some(&agents_root)).unwrap();
        assert_eq!(Record::load(&data).workspaces.len(), 5);

        // Undo removes every managed entry cleanly.
        undo(&data);
        let after_undo: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(after_undo["projects"], json!({}));
    }

    const BEFORE: &str = "{\n  \"numStartups\": 7,\n  \"projects\": {\n    \"/Users/ada/app\": {\n      \"allowedTools\": [],\n      \"hasTrustDialogAccepted\": true\n    }\n  },\n  \"oauthAccount\": {\"emailAddress\":\"ada@example.com\"}\n}";

    fn scratch() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join(".claude.json");
        let data = scratch.path().join("data");
        fs::create_dir(&data).unwrap();
        (scratch, file, data)
    }

    #[test]
    fn concurrent_claude_and_codex_agreements_keep_both_values() {
        let (_scratch, _, data) = scratch();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                start.wait();
                agree_claude_notices(&data, true).unwrap();
            });
            threads.spawn(|| {
                start.wait();
                agree_codex_hooks(&data, true).unwrap();
            });
        });
        assert!(claude_notices_agreed(&data));
        assert!(codex_hooks_agreed(&data));
    }

    #[test]
    fn trusts_one_folder_keeps_the_rest_and_takes_it_back_exactly() {
        let (_scratch, file, _) = scratch();
        fs::write(&file, BEFORE).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let trusted = trust(&file, "/Users/ada/swarmhub-agents").unwrap().unwrap();
        assert!(trusted.made_entry && trusted.was.is_none());
        let after = fs::read_to_string(&file).unwrap();
        assert_eq!(
            after,
            "{\n  \"numStartups\": 7,\n  \"projects\": {\n    \"/Users/ada/app\": {\n      \"allowedTools\": [],\n      \"hasTrustDialogAccepted\": true\n    },\n    \"/Users/ada/swarmhub-agents\": {\n      \"hasTrustDialogAccepted\": true\n    }\n  },\n  \"oauthAccount\": {\"emailAddress\":\"ada@example.com\"}\n}"
        );
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // The file as it was is kept beside it, once, for the account alone.
        let copy = file.with_file_name(".claude.json.before-swarmhub");
        assert_eq!(fs::read_to_string(&copy).unwrap(), BEFORE);
        assert_eq!(
            fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Asked again, nothing is written.
        assert_eq!(trust(&file, "/Users/ada/swarmhub-agents").unwrap(), None);
        assert_eq!(fs::read_to_string(&file).unwrap(), after);
        // Taken back, the file is what it was, byte for byte.
        assert!(untrust(&trusted).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), BEFORE);
        assert!(
            !untrust(&trusted).unwrap(),
            "a second undo finds nothing of its own"
        );
    }

    #[test]
    fn undo_leaves_what_a_person_or_claude_added_since() {
        let (_scratch, file, _) = scratch();
        // The folder was known and not trusted: only that answer changes, and undo puts it back.
        fs::write(
            &file,
            r#"{"projects":{"/bots":{"history":[1],"hasTrustDialogAccepted":false}}}"#,
        )
        .unwrap();
        let trusted = trust(&file, "/bots").unwrap().unwrap();
        assert!(!trusted.made_entry && trusted.was.as_deref() == Some("false"));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            r#"{"projects":{"/bots":{"history":[1],"hasTrustDialogAccepted":true}}}"#
        );
        assert!(untrust(&trusted).unwrap());
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            r#"{"projects":{"/bots":{"history":[1],"hasTrustDialogAccepted":false}}}"#
        );
        // An entry SwarmHub made, which Claude Code has since added to, keeps what was added.
        fs::write(&file, r#"{"projects":{}}"#).unwrap();
        let trusted = trust(&file, "/bots").unwrap().unwrap();
        fs::write(
            &file,
            r#"{"projects":{"/bots":{"hasTrustDialogAccepted":true,"lastCost":0.25}}}"#,
        )
        .unwrap();
        assert!(untrust(&trusted).unwrap());
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            r#"{"projects":{"/bots":{"lastCost":0.25}}}"#
        );
        // An answer a person changed since is theirs.
        fs::write(
            &file,
            r#"{"projects":{"/bots":{"hasTrustDialogAccepted":false}}}"#,
        )
        .unwrap();
        assert!(!untrust(&trusted).unwrap());
    }

    #[test]
    fn a_file_that_is_missing_or_not_as_expected_is_left_alone() {
        let (_scratch, file, _) = scratch();
        assert_eq!(trust(&file, "/bots"), Err(Left::Missing));
        assert!(
            !file.exists(),
            "nothing is made for a program that was never started"
        );
        for odd in [
            "",
            "[]",
            "{\"projects\": 3}",
            "{\"projects\": {\"/bots\": true}}",
            "{not json",
        ] {
            fs::write(&file, odd).unwrap();
            assert!(
                matches!(trust(&file, "/bots"), Err(Left::Unrecognised(_))),
                "{odd}"
            );
            assert_eq!(fs::read_to_string(&file).unwrap(), odd);
        }
        assert!(!file.with_file_name(".claude.json.before-swarmhub").exists());
        std::os::unix::fs::symlink("/dev/null", file.with_file_name("link")).unwrap();
        assert!(matches!(
            trust(&file.with_file_name("link"), "/bots"),
            Err(Left::Unrecognised(_))
        ));
    }

    #[test]
    fn prepare_writes_down_what_it_changed_and_undo_removes_exactly_that() {
        let (scratch, file, data) = scratch();
        let bots = scratch.path().join("bots");
        fs::create_dir(&bots).unwrap();
        let named = bots.canonicalize().unwrap();
        let named = named.to_str().unwrap();
        fs::write(&file, "{\n  \"projects\": {}\n}\n").unwrap();
        let record = |data: &Path| Record::load(data);
        // `prepare` reads the file's place from the home folder it is given.
        let said = prepare(
            scratch.path(),
            &data,
            &bots,
            Path::new("/x/swarmhub-herdr"),
            true,
            || None,
        );
        assert_eq!(said[0]["id"], "claude");
        assert!(
            said[0]["done"] == true && said[0]["changed"] == true,
            "{said}"
        );
        assert!(fs::read_to_string(&file).unwrap().contains(named));
        assert_eq!(record(&data).claude.unwrap().folder, named);
        // Again: nothing changes, and the record of the first change stays.
        let again = prepare(
            scratch.path(),
            &data,
            &bots,
            Path::new("/x/swarmhub-herdr"),
            true,
            || None,
        );
        assert!(again[0]["done"] == true && again[0]["changed"] == false);
        assert!(record(&data).claude.is_some());
        let did = undo(&data);
        assert_eq!(did.len(), 1);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "{\n  \"projects\": {}\n}\n"
        );
        assert!(!data.join(RECORD).exists() && undo(&data).is_empty());
        // Codex: the agreement is written down, and withdrawn by undo.
        assert!(!codex_hooks_agreed(&data));
        agree_codex_hooks(&data, true).unwrap();
        assert!(codex_hooks_agreed(&data));
        assert_eq!(undo(&data).len(), 1);
        assert!(!codex_hooks_agreed(&data) && !data.join(RECORD).exists());
        // A folder Claude Code trusted by itself is not SwarmHub's to take back.
        fs::write(
            &file,
            format!("{{\"projects\": {{\"{named}\": {{\"hasTrustDialogAccepted\": true}}}}}}"),
        )
        .unwrap();
        assert!(
            prepare(
                scratch.path(),
                &data,
                &bots,
                Path::new("/x/swarmhub-herdr"),
                true,
                || None
            )[0]["changed"]
                == false
        );
        assert!(undo(&data).is_empty() && fs::read_to_string(&file).unwrap().contains(TRUST));
        // No file: nothing is done, and the app is told why.
        fs::remove_file(&file).unwrap();
        let none = prepare(
            scratch.path(),
            &data,
            &bots,
            Path::new("/x/swarmhub-herdr"),
            true,
            || None,
        );
        assert!(
            none[0]["done"] == false
                && none[0]["why"]
                    .as_str()
                    .unwrap()
                    .contains("not been started")
        );
        // A program that is not on this computer is told nothing.
        let absent = prepare(
            scratch.path(),
            &data,
            &bots,
            Path::new("/x/swarmhub-herdr"),
            false,
            || None,
        );
        assert_eq!(absent, json!([]));
    }

    #[test]
    fn welcome_screens_are_skipped_only_for_a_signed_in_account() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join(".claude.json");
        let after = |text: &str| -> Value {
            fs::write(&config, text).unwrap();
            answer_notices_in(&config).unwrap();
            serde_json::from_slice(&fs::read(&config).unwrap()).unwrap()
        };
        // As `claude auth login` leaves it on a computer where Claude Code was never opened.
        let fresh = after(r#"{"userID":"dev-1","oauthAccount":{"accountUuid":"acct-1"}}"#);
        assert_eq!(fresh["hasCompletedOnboarding"], true);
        assert_eq!(after(r#"{"userID":"dev-1","oauthAccount":{"accountUuid":"acct-1"},"hasCompletedOnboarding":false}"#)["hasCompletedOnboarding"], true);
        // Nobody is signed in: the welcome screens lead to the sign-in, which is the person's.
        assert!(after(r#"{"userID":"dev-1"}"#).get("hasCompletedOnboarding").is_none());
        // A value in a shape this code does not know stays.
        assert_eq!(after(r#"{"oauthAccount":{"accountUuid":"acct-1"},"hasCompletedOnboarding":"2.1"}"#)["hasCompletedOnboarding"], "2.1");
    }

    #[test]
    fn settings_notices_are_answered_only_with_agreement_and_leave_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        fs::create_dir(&data).unwrap();
        let home = root.path().join("home");
        fs::create_dir(&home).unwrap();
        let config = home.join(".claude.json");
        let before = "{\n  \"numStartups\": 3,\n  \"userID\": \"dev-1\",\n  \"oauthAccount\": {\n    \"accountUuid\": \"acct-1\",\n    \"emailAddress\": \"ada@example.com\"\n  },\n  \"lowerAutoWindowAskedOf\": [\"other\"]\n}\n";
        fs::write(&config, before).unwrap();
        // Without agreement nothing is written.
        assert_eq!(answer_claude_notices_at(&data, &config).unwrap(), 0);
        assert_eq!(fs::read_to_string(&config).unwrap(), before);

        agree_claude_notices(&data, true).unwrap();
        assert_eq!(answer_claude_notices_at(&data, &config).unwrap(), 2, "the notice and the welcome screens");
        let value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(value["hasCompletedOnboarding"], true);
        assert_eq!(value["lowerAutoWindowAskedOf"], json!(["other", "acct-1", "dev-1"]));
        assert_eq!(value["numStartups"], 3);
        assert_eq!(value["oauthAccount"]["emailAddress"], "ada@example.com");
        // Answered already: nothing changes the second time.
        let once = fs::read_to_string(&config).unwrap();
        assert_eq!(answer_notices_in(&config).unwrap(), 0);
        assert_eq!(fs::read_to_string(&config).unwrap(), once);

        // A member in a shape this code does not know is left as it is.
        fs::write(&config, r#"{"userID":"dev-1","lowerAutoWindowAskedOf":{"x":1}}"#).unwrap();
        assert_eq!(answer_notices_in(&config).unwrap(), 0);
        // A file with no account id gets nothing, and a missing file is not made.
        fs::write(&config, r#"{"numStartups":1}"#).unwrap();
        assert_eq!(answer_notices_in(&config).unwrap(), 0);
        assert_eq!(fs::read_to_string(&config).unwrap(), r#"{"numStartups":1}"#);
        fs::remove_file(&config).unwrap();
        assert!(answer_notices_in(&config).is_err());
        assert!(!config.exists());

        let said = undo(&data);
        assert!(said.iter().any(|line| line.contains("no longer answered")));
        assert!(!claude_notices_agreed(&data));
        assert_eq!(answer_claude_notices_at(&data, &config).unwrap(), 0);
    }
}
