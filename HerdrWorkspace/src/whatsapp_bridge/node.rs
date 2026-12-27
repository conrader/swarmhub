//! The Node.js the bridge runs on: the server's own when it is new enough and has npm, else a pinned copy that
//! SwarmHub downloads from nodejs.org into its state folder. The copy is on no PATH and changes nothing else on the
//! machine. Looking for Node.js never downloads anything; only a connect does (`obtain`).
use super::ensure_private_dir;
use crate::{git_tools, service::ai_installer};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// What the bridge's packages need (`engines` of @whiskeysockets/baileys).
pub(super) const CHECK: &str =
    "process.exit(Number(process.versions.node.split('.')[0]) >= 20 ? 0 : 1)";
pub(super) const HINT: &str =
    "Install Node.js 20 or newer with npm on the server, then reconnect.";

/// An LTS release. Update the version and the four checksums together.
const VERSION: &str = "v24.24.0";
const PREFIX: &str = "node-v";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Node {
    pub(super) node: PathBuf,
    pub(super) npm: PathBuf,
}

/// What a connect would run on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Found {
    Ready(Node),
    /// Nothing yet, but SwarmHub can download it.
    Downloadable,
    Missing,
}

impl Node {
    fn in_folder(folder: &Path) -> Self {
        Self { node: folder.join("bin/node"), npm: folder.join("bin/npm") }
    }

    fn runs(&self) -> bool {
        Command::new(&self.node)
            .args(["-e", CHECK])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

/// The platform's name in nodejs.org's files and the archive's checksum there.
fn archive(os: &str, arch: &str) -> Option<(&'static str, &'static str)> {
    // nodejs.org/dist/v24.24.0/SHASUMS256.txt
    Some(match (os, arch) {
        ("macos", "aarch64") => ("darwin-arm64", "a729e07b7a04780eaf657544ab0a6d6c25a64a06f835cbc4caf50d9fe4126e14"),
        ("macos", "x86_64") => ("darwin-x64", "584e8ea7a28ae61bd74d550c23883026b6febf7c0def35588a0ff62128875272"),
        ("linux", "aarch64") => ("linux-arm64", "b6f6681e3560e4d61ffbcd6686e25640624276f4b6b28015647bbeee0fb9a5a8"),
        ("linux", "x86_64") => ("linux-x64", "dde10a3a9dc4b3a942ecd0aef322dd9ed3ad869eebe7988cfba8101efd6ea937"),
        _ => return None,
    })
}

/// The program loader nodejs.org's Linux builds name. The server's own build is static and says nothing about the
/// system it runs on, and a system without this file (Alpine) cannot start them.
fn loader(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "aarch64") => Some("/lib/ld-linux-aarch64.so.1"),
        ("linux", "x86_64") => Some("/lib64/ld-linux-x86-64.so.2"),
        _ => None,
    }
}

fn archive_here() -> Option<(&'static str, &'static str)> {
    let (os, arch) = (env::consts::OS, env::consts::ARCH);
    let starts = loader(os, arch).is_none_or(|loader| Path::new(loader).exists());
    archive(os, arch).filter(|_| starts && ai_installer::can_fetch_archives())
}

fn tools(state_dir: &Path) -> PathBuf {
    state_dir.join("tools")
}

fn folder_name(platform: &str) -> String {
    format!("node-{VERSION}-{platform}")
}

/// Blocking: it starts Node.js to ask for its version.
pub(super) fn find(state_dir: &Path) -> Found {
    // Some Linux packages bring node without npm, which cannot set the bridge up.
    let own = Node { node: "node".into(), npm: "npm".into() };
    if git_tools::on_path("npm").is_some() && own.runs() {
        return Found::Ready(own);
    }
    let Some((platform, _)) = archive_here() else { return Found::Missing };
    let copy = Node::in_folder(&tools(state_dir).join(folder_name(platform)));
    if copy.runs() { Found::Ready(copy) } else { Found::Downloadable }
}

/// The Node.js to run on, downloaded first when the server has none that will do.
pub(super) async fn obtain(state_dir: PathBuf) -> Result<Node, String> {
    tokio::task::spawn_blocking(move || match find(&state_dir) {
        Found::Ready(node) => Ok(node),
        Found::Downloadable => install(&tools(&state_dir)),
        Found::Missing => Err(HINT.into()),
    })
    .await
    .unwrap_or_else(|error| Err(format!("Setup task failed ({error}).")))
}

fn failed(why: &str) -> String {
    format!("SwarmHub could not install Node.js: {why}. You can also do it yourself: {HINT}")
}

fn install(tools: &Path) -> Result<Node, String> {
    let (platform, sha256) = archive_here().ok_or(HINT)?;
    let name = folder_name(platform);
    ensure_private_dir(tools).map_err(|_| failed("its folder could not be created"))?;
    let staging = tempfile::Builder::new()
        .prefix(".node-")
        .tempdir_in(tools)
        .map_err(|_| failed("a private staging folder could not be created"))?;
    let url = format!("https://nodejs.org/dist/{VERSION}/{name}.tar.gz");
    let archive = ai_installer::fetch_archive("node", &url, sha256, tools, staging.path())
        .map_err(|why| failed(&why))?;
    publish(tools, &name, &archive, staging.path())
}

/// Unpacks node and npm from the checked archive, tries them, and puts them in place in one move.
fn publish(tools: &Path, name: &str, archive: &Path, staging: &Path) -> Result<Node, String> {
    let members = ["bin/node", "bin/npm", "lib/node_modules/npm"].map(|member| format!("{name}/{member}"));
    let unpacked = staging.join(name);
    let staged = Node::in_folder(&unpacked);
    if !ai_installer::unpack(archive, &members.each_ref().map(String::as_str), staging) || !staged.npm.is_file() {
        return Err(failed("the official archive did not contain node and npm"));
    }
    if !staged.runs() {
        return Err(failed("the verified copy does not run on this system"));
    }
    let folder = tools.join(name);
    let node = Node::in_folder(&folder);
    if fs::rename(&unpacked, &folder).is_err() && !node.runs() {
        // What is there is no working copy, so it gives way.
        let _ = fs::remove_dir_all(&folder);
        fs::rename(&unpacked, &folder).map_err(|_| failed("it could not be put in place"))?;
    }
    drop_other_versions(tools, name);
    Ok(node)
}

/// A copy takes over 100 MB, so the one an earlier SwarmHub pinned does not stay beside the new one.
fn drop_other_versions(tools: &Path, keep: &str) {
    for entry in fs::read_dir(tools).into_iter().flatten().flatten() {
        let old = entry.file_name().to_str().is_some_and(|name| name.starts_with(PREFIX) && name != keep);
        if old && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn every_supported_platform_has_a_pinned_archive() {
        let mut sums = std::collections::HashSet::new();
        for (os, name) in [("macos", "darwin"), ("linux", "linux")] {
            for (arch, short) in [("aarch64", "arm64"), ("x86_64", "x64")] {
                let (platform, sha256) = archive(os, arch).unwrap();
                assert_eq!(platform, format!("{name}-{short}"));
                assert!(sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit()));
                assert!(sums.insert(sha256), "{platform} repeats a checksum");
                assert_eq!(loader(os, arch).is_some(), os == "linux");
            }
        }
        assert!(archive("linux", "powerpc").is_none() && archive("windows", "x86_64").is_none());
        assert!(folder_name("linux-x64").starts_with(PREFIX));
    }

    /// An archive laid out as nodejs.org's, with `node` as its program.
    fn fixture(root: &Path, name: &str, node: &str) -> PathBuf {
        let source = root.join("source");
        let tree = source.join(name);
        fs::create_dir_all(tree.join("bin")).unwrap();
        fs::create_dir_all(tree.join("lib/node_modules/npm/bin")).unwrap();
        fs::create_dir_all(tree.join("include")).unwrap();
        fs::write(tree.join("include/unwanted.h"), "").unwrap();
        fs::write(tree.join("lib/node_modules/npm/bin/npm-cli.js"), "#!/usr/bin/env node\n").unwrap();
        fs::write(tree.join("bin/node"), format!("#!/bin/sh\n{node}\n")).unwrap();
        fs::set_permissions(tree.join("bin/node"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("../lib/node_modules/npm/bin/npm-cli.js", tree.join("bin/npm")).unwrap();
        let archive = root.join("node.tar.gz");
        assert!(Command::new("/usr/bin/tar").env_remove("TAR_OPTIONS").current_dir(&source)
            .arg("-czf").arg(&archive).arg(name).status().unwrap().success());
        fs::remove_dir_all(&source).unwrap();
        archive
    }

    fn staging(tools: &Path) -> tempfile::TempDir {
        tempfile::Builder::new().prefix(".node-").tempdir_in(tools).unwrap()
    }

    #[test]
    fn a_checked_archive_becomes_a_private_node_with_npm() {
        let root = tempfile::tempdir().unwrap();
        let tools = root.path().join("tools");
        let old = tools.join("node-v1.0.0-linux-x64");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir(tools.join("other")).unwrap();
        let name = folder_name("linux-x64");
        // An unfinished copy in its place is replaced.
        fs::create_dir_all(tools.join(&name).join("bin")).unwrap();
        let archive = fixture(root.path(), &name, "exit 0");
        let stage = staging(&tools);
        let node = publish(&tools, &name, &archive, stage.path()).unwrap();
        drop(stage);
        assert_eq!(node, Node::in_folder(&tools.join(&name)));
        assert!(node.runs() && node.npm.is_file());
        assert!(!tools.join(&name).join("include").exists());
        assert!(!old.exists() && tools.join("other").exists());

        // A second server process that was slower keeps the working copy.
        let stage = staging(&tools);
        assert_eq!(publish(&tools, &name, &archive, stage.path()).unwrap(), node);
    }

    #[test]
    fn an_archive_that_does_not_run_or_lacks_npm_is_never_put_in_place() {
        for (inside, program, why) in [("same", "exit 1", "does not run"), ("other", "exit 0", "did not contain")] {
            let root = tempfile::tempdir().unwrap();
            let tools = root.path().join("tools");
            fs::create_dir(&tools).unwrap();
            let name = folder_name("linux-x64");
            let archive = fixture(root.path(), if inside == "same" { &name } else { "elsewhere" }, program);
            let stage = staging(&tools);
            let error = publish(&tools, &name, &archive, stage.path()).unwrap_err();
            assert!(error.contains(why) && error.contains(HINT), "{error}");
            assert!(!tools.join(&name).exists());
        }
    }
}
