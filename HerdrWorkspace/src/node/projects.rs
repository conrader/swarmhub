use super::*;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, renameat, statat, unlinkat};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{fs::File, os::fd::AsFd, sync::Mutex};

const WRITE: usize = 128 * 1024;
const READ: usize = 100 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Project {
    root: PathBuf,
    #[serde(default)]
    lease_class: Option<String>,
    #[serde(default)]
    reviewed_shell_sha256: Option<String>,
    #[serde(skip)]
    pinned: Option<File>,
    #[serde(skip)]
    pub lock: Mutex<()>,
}

fn directory(parent: impl AsFd, name: &str) -> Result<File> {
    Ok(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY,
        Mode::empty(),
    )?
    .into())
}

impl Project {
    pub fn class(&self) -> &str {
        self.lease_class.as_deref().unwrap_or("heavy_build")
    }
    fn open(&self) -> Result<File> {
        let mut dir = File::open("/")?;
        for part in self.root.iter().skip(1) {
            dir = directory(&dir, part.to_str().ok_or("invalid path")?)?;
        }
        Ok(dir)
    }

    pub fn pin(&mut self, state: &Path) -> Result<&Path> {
        let state = state.canonicalize()?;
        if !self.root.is_absolute()
            || self.root == Path::new("/")
            || self.root.canonicalize()?.as_os_str() != self.root.as_os_str()
            || state.starts_with(&self.root)
            || self.root.starts_with(state)
        {
            return Err("expected canonical project separate from state".into());
        }
        self.pinned = Some(self.open()?);
        Ok(&self.root)
    }

    pub fn root(&self) -> Result<File> {
        let pin = self.pinned.as_ref().ok_or("not pinned")?;
        let a = pin.metadata()?;
        let b = self.open()?.metadata()?;
        if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
            return Err("project changed".into());
        }
        Ok(pin.try_clone()?)
    }

    pub fn command(&self, argv: Option<Vec<String>>, shell: Option<String>) -> Result<Vec<String>> {
        let args = match (argv, shell) {
            (Some(args), None)
                if args.first().is_some_and(|s| {
                    !s.trim().is_empty()
                        && !matches!(
                            s.rsplit('/').next(),
                            Some("sh" | "bash" | "dash" | "zsh" | "ksh" | "fish")
                        )
                }) =>
            {
                args
            }
            (None, Some(line))
                if !line.trim().is_empty()
                    && self.reviewed_shell_sha256.as_ref() == Some(&digest(line.as_bytes())) =>
            {
                vec!["/bin/sh".into(), "-c".into(), line]
            }
            _ => return Err("command denied".into()),
        };
        if args.iter().map(String::len).sum::<usize>() > 32768
            || args.iter().any(|a| a.contains('\0'))
        {
            return Err("invalid argv".into());
        }
        Ok(args)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRequest {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
    expected_sha256: Option<String>,
    text: Option<String>,
    edits: Option<Vec<(String, String)>>,
}

fn target(dir: &File, name: &str, mutation: bool) -> Result<Option<File>> {
    let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err("not regular".into());
    }
    let file: File = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    )?
    .into();
    let m = file.metadata()?;
    if !m.is_file() || m.dev() != dir.metadata()?.dev() || (mutation && m.nlink() != 1) {
        return Err("unsafe file".into());
    }
    Ok(Some(file))
}

fn replace(
    dir: &File,
    name: &str,
    text: &str,
    old: Option<&File>,
    before: Option<&str>,
) -> Result<()> {
    let tmp = format!(".node-{}", jobs::token()?);
    let mut f: File = openat(
        dir,
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::from_raw_mode(0o600),
    )?
    .into();
    let result = (|| -> Result<()> {
        f.write_all(text.as_bytes())?;
        if let Some(old) = old {
            rustix::fs::fchmod(
                &f,
                Mode::from_raw_mode((old.metadata()?.mode() & 0o777) as _),
            )?;
        }
        f.sync_all()?;
        let inode = |f: &File| f.metadata().map(|m| m.ino());
        let current = target(dir, name, true)?;
        if current.as_ref().map(inode).transpose()? != old.map(inode).transpose()?
            || current.as_ref().map(file_digest).transpose()?.as_deref() != before
        {
            return Err(api::conflict("target_changed"));
        }
        renameat(dir, tmp.as_str(), dir, name)?;
        dir.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = unlinkat(dir, tmp.as_str(), AtFlags::empty());
    }
    result
}

fn file_digest(f: &File) -> Result<String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut f.take(8 * 1024 * 1024 + 1), &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn resolve(root: File, path: &str) -> Result<(File, &str)> {
    let dev = root.metadata()?.dev();
    let mut dir = root;
    let mut parts = path.split('/').peekable();
    let name = loop {
        let part = parts.next().ok_or("invalid path")?;
        if matches!(part, "" | "." | "..") {
            return Err("invalid path".into());
        }
        if parts.peek().is_none() {
            break part;
        }
        dir = directory(&dir, part)?;
        if dir.metadata()?.dev() != dev {
            return Err("cross-device".into());
        }
    };
    Ok((dir, name))
}

pub(super) fn verify_target(root: File, path: &str, sha: &str) -> Result<()> {
    let (dir, name) = resolve(root, path)?;
    let f = target(&dir, name, true)?.ok_or("missing target")?;
    if file_digest(&f)? != sha {
        return Err("target changed".into());
    }
    dir.sync_all()?;
    Ok(())
}

pub(super) fn file(
    root: File,
    op: &str,
    body: Value,
    persist: impl FnOnce(&str, Option<&str>, &Value) -> Result<()>,
) -> Result<Value> {
    if op == "check" && body == json!({}) {
        return Ok(json!({"ok":true}));
    }
    let req: FileRequest = serde_json::from_value(body)?;
    let (dir, name) = resolve(root, &req.path)?;
    let old = target(&dir, name, op != "read")?;
    let mut text = String::new();
    if let Some(f) = &old {
        f.take(8 * 1024 * 1024 + 1).read_to_string(&mut text)?;
        if text.len() > 8 * 1024 * 1024 || text.contains('\0') {
            return Err("not bounded text".into());
        }
    } else if op != "write" {
        return Err("missing file".into());
    }
    let sha = digest(text.as_bytes());
    if req
        .expected_sha256
        .is_some_and(|s| old.is_none() || s != sha)
    {
        return Err(api::conflict("stale_sha256"));
    }
    match op {
        "read" => {
            let first = req.offset.unwrap_or(1).max(1);
            let mut out = String::new();
            for line in text
                .split_inclusive('\n')
                .skip(first - 1)
                .take(req.limit.unwrap_or(2000).clamp(1, 2000))
            {
                if out.len() + line.len() > READ {
                    if out.is_empty() {
                        return Err("line too long".into());
                    }
                    break;
                }
                out.push_str(line)
            }
            return Ok(
                json!({"first":first,"last":first-1+out.lines().count(),"lines":text.lines().count(),"text":out,"sha256":sha}),
            );
        }
        "write" => text = req.text.ok_or("missing text")?,
        "edit" => {
            let edits = req.edits.ok_or("missing edits")?;
            if !(1..=32).contains(&edits.len()) {
                return Err("invalid edits".into());
            }
            for (from, to) in edits {
                let at = text.find(&from).ok_or_else(|| api::conflict("no_match"))?;
                if from.is_empty() || Some(at) != text.rfind(&from) {
                    return Err(api::conflict("ambiguous_match"));
                }
                text.replace_range(at..at + from.len(), &to);
            }
        }
        _ => return Err("invalid operation".into()),
    }
    if text.len() > WRITE || text.contains('\0') {
        return Err("invalid text".into());
    }
    let response = json!({"bytes":text.len(),"sha256":digest(text.as_bytes())});
    let before = old.as_ref().map(|_| sha.as_str());
    persist(&req.path, before, &response)?;
    replace(&dir, name, &text, old.as_ref(), before)?;
    Ok(response)
}
