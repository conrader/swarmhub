//! Whether git can run on this machine, read from file metadata alone: nothing is started here.
//!
//! On a Mac without Xcode and without Apple's Command Line Tools, `/usr/bin/git` is only a stand-in. Starting it opens
//! a system dialog that offers to install them, on a screen nobody may be looking at, and the command ends with an
//! `xcrun: error` that names neither git nor the way out. So whoever is about to use git asks here first.

use crate::service::{agent_folders, executable};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

const STAND_IN: &str = "/usr/bin/git";
const SELECTED: &str = "/var/db/xcode_select_link";
const DEVELOPER_FOLDERS: [&str; 2] =
    ["/Applications/Xcode.app/Contents/Developer", "/Library/Developer/CommandLineTools"];

const NOT_READY: &str = "Git is not ready on this Mac: Apple's Command Line Tools are missing. Run `xcode-select --install` in Terminal on this Mac, finish the installation, then try again. If they are already installed, run `sudo xcode-select --reset`.";
#[cfg(target_os = "macos")]
const NOT_INSTALLED: &str = "Git is not installed on this Mac. Run `xcode-select --install` in Terminal on this Mac, finish the installation, then try again.";
#[cfg(not(target_os = "macos"))]
const NOT_INSTALLED: &str = "Git is not installed on this server. Install it with the system's package manager (for example `sudo apt install git`), then try again.";

/// The program `name` that a command started from this process would get.
pub(crate) fn on_path(name: &str) -> Option<PathBuf> {
    first(name, &own_folders())
}

/// Whether git runs for a command started from this process. The error says what to do.
pub(crate) fn here() -> Result<(), String> {
    judge(&own_folders(), stand_in(), developer_tools_here)
}

/// Whether git runs for the bots' own commands, as far as the server knows where those look.
pub(crate) fn for_agents() -> Result<(), String> {
    judge(&agent_folders(), stand_in(), developer_tools_here)
}

fn own_folders() -> Vec<PathBuf> {
    env::var_os("PATH").map(|path| env::split_paths(&path).collect()).unwrap_or_default()
}

fn stand_in() -> Option<&'static Path> {
    cfg!(target_os = "macos").then(|| Path::new(STAND_IN))
}

fn first(name: &str, folders: &[PathBuf]) -> Option<PathBuf> {
    folders.iter().map(|folder| folder.join(name)).find(|path| executable(path))
}

/// The first git on the path is the one that runs, also when a working one comes after a stand-in.
fn judge(folders: &[PathBuf], stand_in: Option<&Path>, developer_tools: impl Fn() -> bool) -> Result<(), String> {
    let Some(git) = first("git", folders) else { return Err(NOT_INSTALLED.into()) };
    let resolved = git.canonicalize().unwrap_or(git);
    if stand_in.is_some_and(|stand_in| resolved == stand_in) && !developer_tools() {
        return Err(NOT_READY.into());
    }
    Ok(())
}

fn developer_tools_here() -> bool {
    let chosen = env::var_os("DEVELOPER_DIR").filter(|folder| !folder.is_empty()).map(PathBuf::from);
    developer_tools(chosen, Path::new(SELECTED), &DEVELOPER_FOLDERS.map(Path::new))
}

/// Whether the stand-in finds a git behind it. It follows a folder someone chose, and looks nowhere else when that
/// one is gone: a removed Xcode, or tools a macOS update took away.
fn developer_tools(chosen: Option<PathBuf>, selected: &Path, usual: &[&Path]) -> bool {
    let has_git = |folder: &Path| {
        executable(&folder.join("usr/bin/git")) || executable(&folder.join("Contents/Developer/usr/bin/git"))
    };
    match chosen.or_else(|| fs::read_link(selected).ok()) {
        Some(folder) => has_git(&folder),
        None => usual.iter().any(|folder| has_git(folder)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn program(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_stand_in_without_developer_tools_is_named_before_it_can_open_a_dialog() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let (system, brew, linked) = (root.join("usr"), root.join("brew"), root.join("linked"));
        let git = system.join("git");
        program(&git);
        program(&brew.join("git"));
        fs::create_dir(&linked).unwrap();
        symlink(&git, linked.join("git")).unwrap();

        for folders in [vec![system.clone()], vec![linked], vec![system.clone(), brew.clone()]] {
            let error = judge(&folders, Some(&git), || false).unwrap_err();
            assert!(error.contains("xcode-select --install") && error.contains("Command Line Tools"), "{error}");
            assert_eq!(judge(&folders, Some(&git), || true), Ok(()));
            // Linux has no stand-in, so the same file is a git like any other.
            assert_eq!(judge(&folders, None, || unreachable!()), Ok(()));
        }
        // Another git that comes first is the one that runs.
        assert_eq!(judge(&[brew, system], Some(&git), || false), Ok(()));
    }

    #[test]
    fn a_machine_without_git_says_how_to_get_it() {
        let scratch = tempfile::tempdir().unwrap();
        // A file that cannot be run is no git.
        fs::write(scratch.path().join("git"), "").unwrap();
        for folders in [vec![], vec![scratch.path().to_path_buf()]] {
            let error = judge(&folders, None, || true).unwrap_err();
            assert!(error.starts_with("Git is not installed") && error.contains("try again"), "{error}");
        }
    }

    #[test]
    fn a_chosen_developer_folder_that_is_gone_is_not_replaced_by_another() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let (tools, xcode, link) = (root.join("CommandLineTools"), root.join("Xcode.app"), root.join("link"));
        program(&tools.join("usr/bin/git"));
        program(&xcode.join("Contents/Developer/usr/bin/git"));
        let gone = root.join("Old-Xcode.app/Contents/Developer");

        assert!(developer_tools(None, &link, &[&gone, &tools]), "the usual folders, when none was chosen");
        assert!(!developer_tools(None, &link, &[&gone]));
        symlink(&gone, &link).unwrap();
        assert!(!developer_tools(None, &link, &[&tools]));
        // DEVELOPER_DIR comes before the link, and may name the Xcode app itself.
        assert!(developer_tools(Some(xcode), &link, &[]));
        assert!(!developer_tools(Some(gone), &link, &[&tools]));
    }
}
