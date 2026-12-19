//! Local Unix socket security: 0700 directory enforcement, 0600 socket creation
//! and verification, peer UID authentication (SO_PEERCRED / getpeereid), and
//! per-launch capability tokens.

use ring::rand::{SecureRandom, SystemRandom};
use std::{
    fs, io,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    },
    path::Path,
};
use tokio::net::{UnixListener, UnixStream};

/// Effective UID of the current process.
pub(crate) fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

/// Ensure `dir` exists as a real directory (not a symlink) owned by `expected_uid`
/// with no group or world permission bits (`0700` or stricter).
pub(crate) fn ensure_private_dir(dir: &Path, expected_uid: u32) -> io::Result<()> {
    if dir.symlink_metadata().is_err() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    verify_private_dir(dir, expected_uid)
}

/// Verify an existing directory is not a symlink, is owned by `expected_uid`,
/// and has no group or world permission bits (`mode & 0o077 == 0`).
pub(crate) fn verify_private_dir(dir: &Path, expected_uid: u32) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("holder state path '{}' is not a real directory", dir.display()),
        ));
    }
    if meta.uid() != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "holder state dir '{}' owner uid {} != expected {}",
                dir.display(),
                meta.uid(),
                expected_uid
            ),
        ));
    }
    let perms = meta.mode() & 0o777;
    if perms & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "holder state dir '{}' has unsafe permissions {:04o}; expected 0700",
                dir.display(),
                perms
            ),
        ));
    }
    Ok(())
}

/// Verify that `socket_path` is a real Unix socket (not a symlink) inside a
/// private 0700 directory, owned by `expected_uid`, with exact mode `0600`.
pub(crate) fn verify_socket_permissions(socket_path: &Path, expected_uid: u32) -> io::Result<()> {
    // Stat the socket path first without following symlinks so a genuinely missing socket
    // surfaces `NotFound` (unreachable) instead of being misreported as a parent-dir
    // permission error, while any existing socket/file/symlink enforces full 0700+0600 checks.
    let meta = fs::symlink_metadata(socket_path)?;
    let parent = socket_path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "socket path must have a parent directory")
    })?;
    verify_private_dir(parent, expected_uid)?;

    if !meta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("'{}' is not a Unix domain socket", socket_path.display()),
        ));
    }
    if meta.uid() != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "holder socket '{}' owner uid {} != expected {}",
                socket_path.display(),
                meta.uid(),
                expected_uid
            ),
        ));
    }
    let perms = meta.mode() & 0o777;
    if perms != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "holder socket '{}' has mode {:04o}; expected 0600",
                socket_path.display(),
                perms
            ),
        ));
    }
    Ok(())
}

/// Bind a Unix domain socket at `socket_path` inside an owned `0700` parent directory
/// with strict `0600` socket permissions. Refuses to clobber a live listener or a
/// non-socket file; unlinks stale sockets cleanly.
pub(crate) fn bind_private_socket(socket_path: &Path) -> io::Result<UnixListener> {
    let uid = current_uid();
    let parent = socket_path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "socket path must have a parent directory")
    })?;
    ensure_private_dir(parent, uid)?;

    match fs::symlink_metadata(socket_path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "refusing to replace non-socket path '{}'",
                        socket_path.display()
                    ),
                ));
            }
            if meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to replace socket '{}' owned by uid {}",
                        socket_path.display(),
                        meta.uid()
                    ),
                ));
            }
            match std::os::unix::net::UnixStream::connect(socket_path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!(
                            "holder socket '{}' is already served by a live process",
                            socket_path.display()
                        ),
                    ));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) =>
                {
                    fs::remove_file(socket_path)?;
                }
                Err(err) => return Err(err),
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let listener = UnixListener::bind(socket_path)?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
    verify_socket_permissions(socket_path, uid)?;
    Ok(listener)
}

/// Query the authenticated effective UID of the connected Unix domain socket peer.
/// Uses `SO_PEERCRED` on Linux and `getpeereid` on macOS/BSD.
#[cfg(target_os = "linux")]
pub(crate) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
    // SAFETY: `stream` borrows a valid socket fd and `cred`/`len` are valid out pointers.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut cred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of_val(&cred) {
        return Err(io::Error::other("incomplete SO_PEERCRED payload"));
    }
    Ok(cred.uid)
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
pub(crate) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: `stream` borrows a valid socket fd and `uid`/`gid` are valid out pointers.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

/// Verify that the connected peer's kernel-authenticated UID equals `expected_uid`.
pub(crate) fn verify_peer_uid(stream: &UnixStream, expected_uid: u32) -> io::Result<u32> {
    let actual = peer_uid(stream)?;
    if actual != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("rejected peer uid {actual} (expected {expected_uid})"),
        ));
    }
    Ok(actual)
}

/// Generate a 256-bit cryptographically random hex capability token.
pub(crate) fn generate_token() -> io::Result<String> {
    let mut raw = [0u8; 32];
    SystemRandom::new()
        .fill(&mut raw)
        .map_err(|_| io::Error::other("failed to generate random capability token"))?;
    let mut hex = String::with_capacity(64);
    for byte in raw {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Constant-time string equality check for capability tokens.
pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}
