//! Process & PTY session lifecycle management with bounded output draining and
//! guaranteed zombie-free child reaping.

use super::{
    auth::generate_token,
    protocol::{
        DEFAULT_PTY_RING_BYTES, DEFAULT_SPOOL_BYTES, DEFAULT_SPOOL_EVENTS, EventKind,
        MAX_PTY_RING_BYTES, MAX_SPOOL_BYTES, MAX_SPOOL_EVENTS, MIN_PTY_RING_BYTES,
        MIN_SPOOL_BYTES, MIN_SPOOL_EVENTS, RpcError, SessionInfo, SessionMode, SessionState,
        SpawnRequest,
    },
    ring::{EventSpool, PtyRing, PtySlice, SpoolReplay},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    collections::BTreeMap,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::ExitStatusExt,
    },
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{Notify, mpsc, oneshot, watch},
};

const READER_DRAIN_TIMEOUT: Duration = Duration::from_millis(300);
const INPUT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const PIPE_READ_CHUNK: usize = 16 * 1024;
const PTY_READ_CHUNK: usize = 8 * 1024;

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Map a signal name (`SIGTERM`, `TERM`, `SIGINT`, etc.) to a POSIX signal number.
pub(crate) fn parse_signal(name: &str) -> Option<(libc::c_int, &'static str)> {
    match name.trim().to_ascii_uppercase().as_str() {
        "SIGINT" | "INT" => Some((libc::SIGINT, "SIGINT")),
        "SIGTERM" | "TERM" => Some((libc::SIGTERM, "SIGTERM")),
        "SIGKILL" | "KILL" => Some((libc::SIGKILL, "SIGKILL")),
        "SIGHUP" | "HUP" => Some((libc::SIGHUP, "SIGHUP")),
        "SIGQUIT" | "QUIT" => Some((libc::SIGQUIT, "SIGQUIT")),
        "SIGUSR1" | "USR1" => Some((libc::SIGUSR1, "SIGUSR1")),
        "SIGUSR2" | "USR2" => Some((libc::SIGUSR2, "SIGUSR2")),
        "SIGCONT" | "CONT" => Some((libc::SIGCONT, "SIGCONT")),
        "SIGSTOP" | "STOP" => Some((libc::SIGSTOP, "SIGSTOP")),
        _ => None,
    }
}

struct SignalCommand {
    sig: libc::c_int,
    name: &'static str,
    process_group: bool,
    reply: oneshot::Sender<Result<i32, RpcError>>,
}

struct SessionRuntime {
    state: SessionState,
    exited_ms: Option<u64>,
    exit_code: Option<i32>,
    exit_signal: Option<i32>,
    cols: Option<u16>,
    rows: Option<u16>,
    pty_ring: Option<PtyRing>,
    event_spool: EventSpool,
}

enum SessionIo {
    Pty {
        master: Arc<OwnedFd>,
        wakeup_tx: OwnedFd,
    },
    Pipe {
        stdin: tokio::sync::Mutex<Option<tokio::process::ChildStdin>>,
    },
}

/// A live or exited-unreaped child process owned by the holder.
pub(crate) struct ManagedSession {
    pub session_id: String,
    pub launch_key: String,
    pub mode: SessionMode,
    pub pid: u32,
    pub pgid: u32,
    pub created_ms: u64,
    pub capability: String,
    pub labels: BTreeMap<String, String>,
    runtime: Arc<Mutex<SessionRuntime>>,
    pty_watch_tx: watch::Sender<u64>,
    event_watch_tx: watch::Sender<u64>,
    signal_tx: mpsc::Sender<SignalCommand>,
    exit_notify: Arc<Notify>,
    pgrp_cleared: Arc<AtomicBool>,
    io: SessionIo,
}

pub(crate) fn pgrp_alive(pgid: u32) -> bool {
    if pgid <= 1 {
        return false;
    }
    // SAFETY: kill(-pgid, 0) only probes whether any process in process group `pgid` exists.
    let rc = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

impl Drop for ManagedSession {
    fn drop(&mut self) {
        if let SessionIo::Pty { wakeup_tx, .. } = &self.io {
            let byte = [1u8; 1];
            // SAFETY: best-effort non-blocking wakeup of the PTY reader thread.
            let _ = unsafe { libc::write(wakeup_tx.as_raw_fd(), byte.as_ptr().cast(), 1) };
        }
    }
}

fn set_cloexec(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: valid open fd.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: valid open fd.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblock(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: valid open fd.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: valid open fd.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn make_wakeup_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1i32; 2];
    // SAFETY: `fds` is a valid 2-element output array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were freshly created by `pipe`.
    let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_cloexec(r.as_raw_fd())?;
    set_cloexec(w.as_raw_fd())?;
    set_nonblock(r.as_raw_fd())?;
    set_nonblock(w.as_raw_fd())?;
    Ok((r, w))
}

fn open_pty(cols: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let mut ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: output pointers and winsize pointer are valid.
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were freshly created by `openpty`.
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    set_cloexec(master.as_raw_fd())?;
    set_cloexec(slave.as_raw_fd())?;
    set_nonblock(master.as_raw_fd())?;
    Ok((master, slave))
}

fn send_posix_signal(pid: u32, pgid: u32, sig: libc::c_int, process_group: bool) -> io::Result<i32> {
    let primary = if process_group {
        -(pgid as libc::pid_t)
    } else {
        pid as libc::pid_t
    };
    // SAFETY: called exclusively from the reaper task while child is unreaped (no PID reuse).
    let rc = unsafe { libc::kill(primary, sig) };
    if rc == 0 {
        return Ok(primary);
    }
    let err = io::Error::last_os_error();
    if process_group && err.raw_os_error() == Some(libc::ESRCH) {
        // Fallback to direct PID if child switched its own process group.
        let direct = pid as libc::pid_t;
        // SAFETY: child is still unreaped.
        if unsafe { libc::kill(direct, sig) } == 0 {
            return Ok(direct);
        }
        return Err(io::Error::last_os_error());
    }
    Err(err)
}

impl ManagedSession {
    /// Spawn a new PTY or Pipe session and start its background output reader(s)
    /// and exclusive child-reaping task.
    pub(crate) fn spawn(req: &SpawnRequest) -> Result<Arc<Self>, RpcError> {
        if req.program.trim().is_empty() || req.program.contains('\0') {
            return Err(RpcError::invalid_params("program must be a non-empty string"));
        }
        if req.args.iter().any(|a| a.contains('\0')) {
            return Err(RpcError::invalid_params("arguments must not contain NUL bytes"));
        }
        let pty_ring_bytes = req
            .pty_ring_bytes
            .unwrap_or(DEFAULT_PTY_RING_BYTES)
            .clamp(MIN_PTY_RING_BYTES, MAX_PTY_RING_BYTES);
        let spool_max_events = req
            .spool_max_events
            .unwrap_or(DEFAULT_SPOOL_EVENTS)
            .clamp(MIN_SPOOL_EVENTS, MAX_SPOOL_EVENTS);
        let spool_max_bytes = req
            .spool_max_bytes
            .unwrap_or(DEFAULT_SPOOL_BYTES)
            .clamp(MIN_SPOOL_BYTES, MAX_SPOOL_BYTES);

        let token = generate_token().map_err(|e| RpcError::internal(e.to_string()))?;
        let session_id = format!("h_{}", &token[..24]);
        let capability = generate_token().map_err(|e| RpcError::internal(e.to_string()))?;
        let created_ms = now_ms();

        let mut cmd = Command::new(&req.program);
        cmd.args(&req.args);
        if let Some(cwd) = &req.cwd {
            cmd.current_dir(cwd);
        }
        if req.clear_env {
            cmd.env_clear();
        }
        for (k, v) in &req.env {
            cmd.env(k, v);
        }
        // Children are never killed when handles drop; they survive workspace upgrades.
        cmd.kill_on_drop(false);

        match req.mode {
            SessionMode::Pty { cols, rows } => {
                if cols == 0 || rows == 0 {
                    return Err(RpcError::invalid_params("PTY cols and rows must be > 0"));
                }
                if !req.env.contains_key("TERM") {
                    cmd.env("TERM", "xterm-256color");
                }
                let (master, slave) = open_pty(cols, rows)
                    .map_err(|e| RpcError::spawn_failed(format!("openpty failed: {e}")))?;
                let (wakeup_rx, wakeup_tx) = make_wakeup_pipe()
                    .map_err(|e| RpcError::spawn_failed(format!("wakeup pipe failed: {e}")))?;
                let slave_fd = slave.as_raw_fd();
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                // SAFETY: only async-signal-safe syscalls execute between fork and exec.
                // `slave` stays open in parent until after `cmd.spawn()`.
                unsafe {
                    cmd.pre_exec(move || {
                        if libc::setsid() == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        for target_fd in 0..=2 {
                            if slave_fd != target_fd {
                                if libc::dup2(slave_fd, target_fd) == -1 {
                                    return Err(io::Error::last_os_error());
                                }
                            } else if libc::fcntl(target_fd, libc::F_SETFD, 0) == -1 {
                                return Err(io::Error::last_os_error());
                            }
                        }
                        if slave_fd > 2 {
                            libc::close(slave_fd);
                        }
                        Ok(())
                    });
                }
                let child = cmd
                    .spawn()
                    .map_err(|e| RpcError::spawn_failed(format!("failed to spawn '{}': {e}", req.program)))?;
                // Drop slave fd immediately in parent so master sees EOF/EIO when child exits.
                drop(slave);

                let pid = child
                    .id()
                    .ok_or_else(|| RpcError::spawn_failed("spawned child exited before pid read"))?;
                let pgid = pid;

                let mut spool = EventSpool::new(spool_max_events, spool_max_bytes);
                let spawned_ev = spool.push(
                    EventKind::Spawned {
                        launch_key: req.launch_key.clone(),
                        pid,
                        pgid,
                        mode: req.mode,
                    },
                    created_ms,
                );
                let (pty_watch_tx, _) = watch::channel(0u64);
                let (event_watch_tx, _) = watch::channel(spawned_ev.seq);
                let runtime = Arc::new(Mutex::new(SessionRuntime {
                    state: SessionState::Running,
                    exited_ms: None,
                    exit_code: None,
                    exit_signal: None,
                    cols: Some(cols),
                    rows: Some(rows),
                    pty_ring: Some(PtyRing::new(pty_ring_bytes)),
                    event_spool: spool,
                }));
                let master = Arc::new(master);
                let (reader_done_tx, reader_done_rx) = oneshot::channel();
                spawn_pty_reader(
                    Arc::clone(&master),
                    wakeup_rx,
                    Arc::clone(&runtime),
                    pty_watch_tx.clone(),
                    reader_done_tx,
                );

                let (signal_tx, signal_rx) = mpsc::channel(16);
                let exit_notify = Arc::new(Notify::new());
                let pgrp_cleared = Arc::new(AtomicBool::new(false));
                spawn_reaper(
                    child,
                    pid,
                    pgid,
                    signal_rx,
                    reader_done_rx,
                    Arc::clone(&runtime),
                    event_watch_tx.clone(),
                    Arc::clone(&exit_notify),
                    Arc::clone(&pgrp_cleared),
                );

                Ok(Arc::new(Self {
                    session_id,
                    launch_key: req.launch_key.clone(),
                    mode: req.mode,
                    pid,
                    pgid,
                    created_ms,
                    capability,
                    labels: req.labels.clone(),
                    runtime,
                    pty_watch_tx,
                    event_watch_tx,
                    signal_tx,
                    exit_notify,
                    pgrp_cleared,
                    io: SessionIo::Pty { master, wakeup_tx },
                }))
            }
            SessionMode::Pipe => {
                cmd.stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                // SAFETY: `setsid` is async-signal-safe and isolates child session/pgrp.
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                let mut child = cmd
                    .spawn()
                    .map_err(|e| RpcError::spawn_failed(format!("failed to spawn '{}': {e}", req.program)))?;
                let pid = child
                    .id()
                    .ok_or_else(|| RpcError::spawn_failed("spawned child exited before pid read"))?;
                let pgid = pid;
                let stdin = child.stdin.take();
                let stdout = child.stdout.take();
                let stderr = child.stderr.take();

                let mut spool = EventSpool::new(spool_max_events, spool_max_bytes);
                let spawned_ev = spool.push(
                    EventKind::Spawned {
                        launch_key: req.launch_key.clone(),
                        pid,
                        pgid,
                        mode: req.mode,
                    },
                    created_ms,
                );
                let (pty_watch_tx, _) = watch::channel(0u64);
                let (event_watch_tx, _) = watch::channel(spawned_ev.seq);
                let runtime = Arc::new(Mutex::new(SessionRuntime {
                    state: SessionState::Running,
                    exited_ms: None,
                    exit_code: None,
                    exit_signal: None,
                    cols: None,
                    rows: None,
                    pty_ring: None,
                    event_spool: spool,
                }));

                let (reader_done_tx, reader_done_rx) = oneshot::channel();
                spawn_pipe_readers(
                    stdout,
                    stderr,
                    Arc::clone(&runtime),
                    event_watch_tx.clone(),
                    reader_done_tx,
                );

                let (signal_tx, signal_rx) = mpsc::channel(16);
                let exit_notify = Arc::new(Notify::new());
                let pgrp_cleared = Arc::new(AtomicBool::new(false));
                spawn_reaper(
                    child,
                    pid,
                    pgid,
                    signal_rx,
                    reader_done_rx,
                    Arc::clone(&runtime),
                    event_watch_tx.clone(),
                    Arc::clone(&exit_notify),
                    Arc::clone(&pgrp_cleared),
                );

                Ok(Arc::new(Self {
                    session_id,
                    launch_key: req.launch_key.clone(),
                    mode: req.mode,
                    pid,
                    pgid,
                    created_ms,
                    capability,
                    labels: req.labels.clone(),
                    runtime,
                    pty_watch_tx,
                    event_watch_tx,
                    signal_tx,
                    exit_notify,
                    pgrp_cleared,
                    io: SessionIo::Pipe {
                        stdin: tokio::sync::Mutex::new(stdin),
                    },
                }))
            }
        }
    }

    pub(crate) fn info(&self, include_capability: bool) -> SessionInfo {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        SessionInfo {
            session_id: self.session_id.clone(),
            launch_key: self.launch_key.clone(),
            mode: self.mode,
            state: rt.state,
            pid: self.pid,
            pgid: self.pgid,
            created_ms: self.created_ms,
            exited_ms: rt.exited_ms,
            exit_code: rt.exit_code,
            exit_signal: rt.exit_signal,
            cols: rt.cols,
            rows: rt.rows,
            labels: self.labels.clone(),
            pty_cursor: rt.pty_ring.as_ref().map(PtyRing::cursor_info),
            event_cursor: rt.event_spool.cursor_info(),
            capability: include_capability.then(|| self.capability.clone()),
        }
    }

    pub(crate) fn state(&self) -> SessionState {
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
    }

    pub(crate) fn read_pty(&self, cursor: u64, max_bytes: usize) -> Result<PtySlice, RpcError> {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let ring = rt
            .pty_ring
            .as_ref()
            .ok_or_else(|| RpcError::unsupported_mode("session does not have a PTY ring"))?;
        Ok(ring.read_from(cursor, max_bytes))
    }

    pub(crate) fn replay_events(&self, after_seq: u64, limit: usize) -> SpoolReplay {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.event_spool.replay_from(after_seq, limit)
    }

    pub(crate) fn replay_events_budgeted(
        &self,
        after_seq: u64,
        limit: usize,
        max_bytes: usize,
    ) -> SpoolReplay {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.event_spool
            .replay_from_budgeted(after_seq, limit, max_bytes)
    }

    pub(crate) fn push_structured_event(&self, stream: String, payload: serde_json::Value) -> u64 {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let ev = rt
            .event_spool
            .push(EventKind::StructuredFrame { stream, payload }, now_ms());
        let _ = self.event_watch_tx.send(ev.seq);
        ev.seq
    }

    pub(crate) fn subscribe_pty(&self) -> watch::Receiver<u64> {
        self.pty_watch_tx.subscribe()
    }

    pub(crate) fn subscribe_events(&self) -> watch::Receiver<u64> {
        self.event_watch_tx.subscribe()
    }

    pub(crate) async fn send_input(&self, data: &[u8]) -> Result<usize, RpcError> {
        if self.state() != SessionState::Running {
            return Err(RpcError::session_exited(&self.session_id));
        }
        if data.is_empty() {
            return Ok(0);
        }
        match &self.io {
            SessionIo::Pty { master, .. } => {
                let fd = master.as_raw_fd();
                let deadline = Instant::now() + INPUT_WRITE_TIMEOUT;
                let mut written = 0usize;
                while written < data.len() {
                    let slice = &data[written..];
                    // SAFETY: `master` stays alive across this call; `slice` is valid.
                    let n = unsafe { libc::write(fd, slice.as_ptr().cast(), slice.len()) };
                    if n > 0 {
                        written += n as usize;
                    } else if n == 0 {
                        break;
                    } else {
                        let err = io::Error::last_os_error();
                        match err.kind() {
                            io::ErrorKind::Interrupted => continue,
                            io::ErrorKind::WouldBlock => {
                                if Instant::now() >= deadline {
                                    return Err(RpcError::io_error("PTY input write timed out"));
                                }
                                tokio::time::sleep(Duration::from_millis(1)).await;
                            }
                            _ => {
                                return Err(RpcError::io_error(format!(
                                    "PTY input write failed: {err}"
                                )));
                            }
                        }
                    }
                }
                Ok(written)
            }
            SessionIo::Pipe { stdin } => {
                let mut guard = stdin.lock().await;
                let pipe = guard
                    .as_mut()
                    .ok_or_else(|| RpcError::session_exited(&self.session_id))?;
                match tokio::time::timeout(INPUT_WRITE_TIMEOUT, async {
                    pipe.write_all(data).await?;
                    pipe.flush().await
                })
                .await
                {
                    Ok(Ok(())) => Ok(data.len()),
                    Ok(Err(e)) => Err(RpcError::io_error(format!("pipe write failed: {e}"))),
                    Err(_) => Err(RpcError::io_error("pipe input write timed out")),
                }
            }
        }
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> Result<(), RpcError> {
        if cols == 0 || rows == 0 {
            return Err(RpcError::invalid_params("cols and rows must be > 0"));
        }
        if self.state() != SessionState::Running {
            return Err(RpcError::session_exited(&self.session_id));
        }
        let master = match &self.io {
            SessionIo::Pty { master, .. } => master,
            SessionIo::Pipe { .. } => {
                return Err(RpcError::unsupported_mode(
                    "cannot resize a non-PTY pipe session",
                ));
            }
        };
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `master` is an open PTY master fd and `ws` is a valid winsize struct.
        if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) } != 0 {
            return Err(RpcError::io_error(format!(
                "TIOCSWINSZ failed: {}",
                io::Error::last_os_error()
            )));
        }
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.cols = Some(cols);
        rt.rows = Some(rows);
        let ev = rt
            .event_spool
            .push(EventKind::Resized { cols, rows }, now_ms());
        let _ = self.event_watch_tx.send(ev.seq);
        Ok(())
    }

    pub(crate) async fn signal(
        &self,
        signal_name: &str,
        process_group: bool,
    ) -> Result<(&'static str, i32), RpcError> {
        let (sig, canonical) = parse_signal(signal_name)
            .ok_or_else(|| RpcError::invalid_params(format!("unsupported signal '{signal_name}'")))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.signal_tx
            .send(SignalCommand {
                sig,
                name: canonical,
                process_group,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RpcError::session_exited(&self.session_id))?;
        let target_pid = reply_rx
            .await
            .map_err(|_| RpcError::session_exited(&self.session_id))??;
        Ok((canonical, target_pid))
    }

    /// Wait for the session to exit and finish draining output.
    pub(crate) async fn wait_exited(&self, timeout: Duration) -> bool {
        if self.state() == SessionState::Exited {
            return true;
        }
        let notified = self.exit_notify.notified();
        tokio::pin!(notified);
        // Register waiter BEFORE the second state check so a concurrent `notify_waiters()` cannot be missed.
        notified.as_mut().enable();
        if self.state() == SessionState::Exited {
            return true;
        }
        tokio::time::timeout(timeout, notified).await.is_ok()
    }

    pub(crate) fn exit_status(&self) -> (Option<i32>, Option<i32>) {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        (rt.exit_code, rt.exit_signal)
    }

    /// Returns `true` while either the session leader is running or any descendant
    /// remains alive in `self.pgid` since the leader exited.
    pub(crate) fn has_live_pgrp(&self) -> bool {
        if self.state() == SessionState::Running {
            return true;
        }
        if self.pgrp_cleared.load(Ordering::Acquire) {
            return false;
        }
        if pgrp_alive(self.pgid) {
            true
        } else {
            self.pgrp_cleared.store(true, Ordering::Release);
            false
        }
    }

    /// Force-kill the session leader (if still running) and every remaining process in
    /// `self.pgid`, waiting until the entire process group is confirmed gone (`ESRCH`) or
    /// `timeout` expires. Returns `true` only when the leader is reaped AND `-pgid` is gone.
    pub(crate) async fn kill_and_wait_pgrp(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        if self.state() == SessionState::Running {
            let _ = self.signal("SIGKILL", true).await;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !self.wait_exited(remaining).await {
                return false;
            }
        }
        if !self.has_live_pgrp() {
            return true;
        }
        let pgid = self.pgid;
        // SAFETY: `pgrp_cleared` remained false since leader exit and `pgrp_alive(pgid)` was true,
        // so POSIX guarantees `pgid` is still reserved by live descendants of this session.
        let _ = unsafe { libc::kill(-(pgid as libc::pid_t), libc::SIGKILL) };
        loop {
            if !pgrp_alive(pgid) {
                self.pgrp_cleared.store(true, Ordering::Release);
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            // Re-signal in case a descendant forked concurrently with the prior SIGKILL.
            let _ = unsafe { libc::kill(-(pgid as libc::pid_t), libc::SIGKILL) };
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

fn spawn_pty_reader(
    master: Arc<OwnedFd>,
    wakeup_rx: OwnedFd,
    runtime: Arc<Mutex<SessionRuntime>>,
    pty_watch_tx: watch::Sender<u64>,
    done_tx: oneshot::Sender<()>,
) {
    let builder = std::thread::Builder::new()
        .name("holder-pty-read".into())
        .stack_size(128 * 1024);
    let _ = builder.spawn(move || {
        let master_fd = master.as_raw_fd();
        let wake_fd = wakeup_rx.as_raw_fd();
        let mut buf = [0u8; PTY_READ_CHUNK];

        let drain_master = |buf: &mut [u8]| -> bool {
            loop {
                // SAFETY: `master` is open and `buf` is valid.
                let n = unsafe { libc::read(master_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    let end = {
                        let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
                        rt.pty_ring
                            .as_mut()
                            .map_or(0, |ring| ring.push(&buf[..n as usize]))
                    };
                    let _ = pty_watch_tx.send(end);
                } else if n == 0 {
                    return true; // EOF
                } else {
                    let err = io::Error::last_os_error();
                    match err.kind() {
                        io::ErrorKind::Interrupted => continue,
                        io::ErrorKind::WouldBlock => return false,
                        // Linux returns EIO when the last slave fd closes.
                        _ => return true,
                    }
                }
            }
        };

        loop {
            let mut fds = [
                libc::pollfd {
                    fd: master_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` is a valid 2-element pollfd array.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if fds[1].revents != 0 {
                // Explicit wakeup/shutdown requested.
                let _ = drain_master(&mut buf);
                break;
            }
            if fds[0].revents & libc::POLLIN != 0 {
                if drain_master(&mut buf) {
                    break;
                }
            }
            if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                // Drain any remaining kernel-buffered bytes after HUP before exiting.
                let _ = drain_master(&mut buf);
                break;
            }
        }
        let _ = done_tx.send(());
    });
}

fn spawn_pipe_readers(
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    runtime: Arc<Mutex<SessionRuntime>>,
    event_watch_tx: watch::Sender<u64>,
    done_tx: oneshot::Sender<()>,
) {
    tokio::spawn(async move {
        async fn pump<R: tokio::io::AsyncRead + Unpin>(
            stream_name: &'static str,
            mut reader: R,
            runtime: Arc<Mutex<SessionRuntime>>,
            event_watch_tx: watch::Sender<u64>,
        ) {
            let mut buf = vec![0u8; PIPE_READ_CHUNK];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        let data_b64 = STANDARD.encode(&buf[..n]);
                        let seq = {
                            let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
                            rt.event_spool
                                .push(
                                    EventKind::PipeOutput {
                                        stream: stream_name.into(),
                                        data_b64,
                                    },
                                    now_ms(),
                                )
                                .seq
                        };
                        let _ = event_watch_tx.send(seq);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }

        let out_fut = async {
            if let Some(out) = stdout {
                pump("stdout", out, Arc::clone(&runtime), event_watch_tx.clone()).await;
            }
        };
        let err_fut = async {
            if let Some(err) = stderr {
                pump("stderr", err, Arc::clone(&runtime), event_watch_tx.clone()).await;
            }
        };
        tokio::join!(out_fut, err_fut);
        let _ = done_tx.send(());
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_reaper(
    mut child: tokio::process::Child,
    pid: u32,
    pgid: u32,
    mut signal_rx: mpsc::Receiver<SignalCommand>,
    reader_done_rx: oneshot::Receiver<()>,
    runtime: Arc<Mutex<SessionRuntime>>,
    event_watch_tx: watch::Sender<u64>,
    exit_notify: Arc<Notify>,
    pgrp_cleared: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        let status = loop {
            tokio::select! {
                res = child.wait() => {
                    // Child is now immediately reaped by OS (zero zombies).
                    break res;
                }
                maybe_cmd = signal_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        // Signal channel closed; continue waiting until child exits.
                        break child.wait().await;
                    };
                    let result = send_posix_signal(pid, pgid, cmd.sig, cmd.process_group)
                        .map_err(|e| RpcError::io_error(format!("kill failed: {e}")));
                    if let Ok(target_pid) = result {
                        let seq = {
                            let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
                            rt.event_spool.push(
                                EventKind::Signaled {
                                    signal: cmd.name.into(),
                                    target_pid,
                                },
                                now_ms(),
                            ).seq
                        };
                        let _ = event_watch_tx.send(seq);
                    }
                    let _ = cmd.reply.send(result);
                }
            }
        };

        // Stop accepting further signals now that the PID has been reaped.
        signal_rx.close();

        // Check immediately whether the entire process group is already gone. If no
        // descendants remain, record `pgrp_cleared = true` so `-pgid` is never signaled
        // again (preventing any future PGID reuse collision).
        if !pgrp_alive(pgid) {
            pgrp_cleared.store(true, Ordering::Release);
        }

        // Allow reader(s) to flush any final bytes emitted just before exit.
        let _ = tokio::time::timeout(READER_DRAIN_TIMEOUT, reader_done_rx).await;

        let (exit_code, exit_signal) = match status {
            Ok(st) => (st.code(), st.signal()),
            Err(_) => (None, None),
        };
        let exited_at = now_ms();
        let seq = {
            let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.state = SessionState::Exited;
            rt.exited_ms = Some(exited_at);
            rt.exit_code = exit_code;
            rt.exit_signal = exit_signal;
            rt.event_spool
                .push(
                    EventKind::Exited {
                        exit_code,
                        exit_signal,
                    },
                    exited_at,
                )
                .seq
        };
        let _ = event_watch_tx.send(seq);
        exit_notify.notify_waiters();
    });
}
