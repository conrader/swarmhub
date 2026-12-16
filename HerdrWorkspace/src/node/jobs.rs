//! Node-only ledger. Workspace worker manifests and provider credentials never enter this store.
use super::{
    api::{Envelope, conflict},
    auth::Node,
    projects::Project,
    *,
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    os::unix::{
        net::UnixStream,
        process::{CommandExt, ExitStatusExt},
    },
    process::{Child, Command, Stdio},
    thread,
    time::Instant,
};

const CAP: usize = 256 * 1024;
const POLL: Duration = Duration::from_millis(20);
const GRACE: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(5)
};

pub(super) fn token() -> Result<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "random unavailable")?;
    Ok(digest(&bytes))
}

fn path(dir: &Path) -> PathBuf {
    dir.join("jobs/ledger.sqlite3")
}

fn file_id(path: &Path) -> Result<(u64, u64)> {
    let m = path.symlink_metadata()?;
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || m.nlink() != 1
    {
        return Err("unsafe ledger".into());
    }
    Ok((m.dev(), m.ino()))
}

pub(super) fn db(dir: &Path) -> Result<Connection> {
    private(&dir.join("jobs"))?;
    file_id(&path(dir))?;
    let db = Connection::open_with_flags(
        path(dir),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("PRAGMA synchronous=FULL;")?;
    Ok(db)
}

// Reuse the writer to avoid first-write directory syncs and last-close WAL
// checkpoints. Never queue behind a long cancellation wait or file operation.
pub(super) struct Ledger {
    writer: std::sync::Mutex<Connection>,
    files: [(u64, u64); 3],
}

fn ledger_files(dir: &Path) -> Result<[(u64, u64); 3]> {
    let jobs = dir.join("jobs");
    private(&jobs)?;
    Ok([
        file_id(&path(dir))?,
        file_id(&jobs.join("ledger.sqlite3-wal"))?,
        file_id(&jobs.join("ledger.sqlite3-shm"))?,
    ])
}

impl Ledger {
    pub fn writer(&self, dir: &Path) -> Result<Option<std::sync::MutexGuard<'_, Connection>>> {
        if ledger_files(dir)? != self.files {
            return Err("ledger replaced".into());
        }
        match self.writer.try_lock() {
            Ok(db) if db.is_autocommit() => Ok(Some(db)),
            Err(std::sync::TryLockError::WouldBlock) => Ok(None),
            _ => Err("ledger unavailable".into()),
        }
    }
}

pub(super) fn initialize(node: &Node) -> Result<Ledger> {
    let dir = &node.dir;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir.join("jobs"))?;
    private(&dir.join("jobs"))?;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path(dir))?;
    let mut db = db(dir)?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
        CREATE TABLE IF NOT EXISTS requests(id TEXT PRIMARY KEY,binding TEXT,response TEXT);
        CREATE TABLE IF NOT EXISTS mutations(
            request_id TEXT PRIMARY KEY REFERENCES requests(id), body_sha256 TEXT NOT NULL,
            project_id TEXT NOT NULL, rel_path TEXT NOT NULL, before_sha256 TEXT,
            target_sha256 TEXT NOT NULL, planned_response TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('pending','committed'))
        );
        CREATE TABLE IF NOT EXISTS jobs(
            id TEXT PRIMARY KEY,owner TEXT,boot TEXT,state TEXT,cancel INTEGER DEFAULT 0,
            supervisor INTEGER, birth TEXT,pid INTEGER,pgid INTEGER,start_time TEXT,
            exit_code INTEGER,signal INTEGER,stdout TEXT,stderr TEXT,truncated INTEGER DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY AUTOINCREMENT,job TEXT,
            stream TEXT,offset INTEGER,ts INTEGER,data BLOB,checksum TEXT);
        CREATE INDEX IF NOT EXISTS by_job ON events(job,seq);",
    )?;
    db.execute_batch(leases::SCHEMA)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE leases SET job=NULL WHERE job IN (SELECT id FROM jobs WHERE boot<>?)",
        [&node.boot],
    )?;
    tx.execute("UPDATE jobs SET state='unknown' WHERE boot<>? AND state IN ('accepted','starting','running')",[&node.boot])?;
    // Retain same-boot occupancy if a supervisor disappeared without a cleanup receipt.
    let pending = tx
        .prepare(
            "SELECT id,supervisor,birth FROM jobs WHERE state IN ('accepted','starting','running')",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<i32>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, pid, birth) in pending {
        if pid.is_none_or(|p| identity(p).ok().is_none_or(|(b, z)| z || Some(b) != birth)) {
            tx.execute("UPDATE jobs SET state='unknown' WHERE id=?", [id])?;
        }
    }
    tx.commit()?;
    Ok(Ledger {
        files: ledger_files(dir)?,
        writer: std::sync::Mutex::new(db),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    argv: Option<Vec<String>>,
    shell: Option<String>,
    seconds: Option<u64>,
    lease: leases::Token,
}
#[derive(Serialize, Deserialize)]
pub(super) struct Launch {
    pub id: String,
    dir: PathBuf,
    boot: String,
    argv: Vec<String>,
    deadline: u64,
    seconds: u64,
    #[serde(skip)]
    root: Option<fs::File>,
    #[cfg(test)]
    pub fail_setup: bool,
}

pub(super) fn require_idle(tx: &rusqlite::Transaction<'_>, project_id: &str) -> Result<()> {
    // Owner is [workspace, principal, project_id]. Include uncertain jobs
    // while their leases remain occupied, even after expiry.
    let busy: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs j LEFT JOIN leases l ON l.job=j.id
            WHERE json_extract(j.owner,'$[2]')=? AND
            (j.state IN ('accepted','starting','running') OR l.job IS NOT NULL))",
        [project_id],
        |r| r.get(0),
    )?;
    if busy {
        return Err(conflict("project_busy"));
    }
    Ok(())
}

pub(super) fn reserve(
    tx: &rusqlite::Transaction<'_>,
    node: &Node,
    env: &Envelope,
    project: &Project,
) -> Result<Launch> {
    let run: Run = serde_json::from_value(env.payload.clone())?;
    let argv = project.command(run.argv, run.shell)?;
    require_idle(tx, &env.project_id)?;
    leases::check_capacity(tx, node, project.class(), 0, now())?;
    if !cfg!(target_os = "linux")
        || !Path::new("/usr/bin/bwrap").is_file()
        || (!cfg!(test) && unsafe { libc::geteuid() } == 0)
    {
        return Err("isolation unavailable".into());
    }
    let id = token()?;
    let owner = env.owner();
    if tx.execute("UPDATE leases SET job=? WHERE id=? AND epoch=? AND owner=? AND expires>? AND job IS NULL AND class=?",
        params![id,run.lease.lease_id,run.lease.fencing_epoch,owner,now(),project.class()])?!=1{
        return Err(conflict("invalid_lease"))
    }
    tx.execute(
        "INSERT INTO jobs(id,owner,boot,state) VALUES(?,?,?,'accepted')",
        params![id, owner, node.boot],
    )?;
    Ok(Launch {
        id,
        dir: node.dir.clone(),
        boot: node.boot.clone(),
        argv,
        deadline: env.deadline,
        seconds: run.seconds.unwrap_or(120).clamp(1, 600),
        root: Some(project.root()?),
        #[cfg(test)]
        fail_setup: false,
    })
}

// The session leader must match its recorded group and start ticks. A waitable
// zombie still pins the group until this supervisor reaps it.
fn identity(pid: i32) -> Result<(String, bool)> {
    if pid <= 1 {
        return Err("invalid pid".into());
    }
    let stat = fs::read(format!("/proc/{pid}/stat"))?;
    let end = stat
        .iter()
        .rposition(|b| *b == b')')
        .ok_or("missing comm")?;
    let fields: Vec<_> = std::str::from_utf8(&stat[end + 1..])?
        .split_ascii_whitespace()
        .collect();
    if fields.len() < 20 || fields[2].parse::<i32>()? != pid {
        return Err("wrong group".into());
    }
    Ok((fields[19].to_owned(), matches!(fields[0], "Z" | "X" | "x")))
}

pub(super) struct PendingStart {
    id: String,
    gate: std::process::ChildStdin,
    message: Vec<u8>,
}

impl PendingStart {
    pub fn release(mut self, db: &Connection) -> Result<()> {
        // Only a complete JSON object followed by EOF can open this gate.
        if let Err(e) = self.gate.write_all(&self.message) {
            failed_before_start(db, &self.id)?;
            return Err(e.into());
        }
        Ok(())
    }
}

pub(super) fn start(tx: rusqlite::Transaction<'_>, launch: Launch) -> Result<PendingStart> {
    start_with(tx, launch, env::current_exe())
}

fn spawn_reaper(launch: &Launch) -> io::Result<std::sync::mpsc::Sender<Child>> {
    let state = launch.dir.clone();
    let id = launch.id.clone();
    let (sender, receiver) = std::sync::mpsc::channel::<Child>();
    #[cfg(test)]
    if state.join("fail-reaper").exists() {
        return Err(io::Error::from_raw_os_error(libc::EAGAIN));
    }
    thread::Builder::new()
        .name("node-reaper".into())
        .spawn(move || {
            let Ok(mut child) = receiver.recv() else {
                return; // Launch failed before handoff.
            };
            let _status = child.wait();
            #[cfg(test)]
            if _status.is_ok_and(|status| status.success()) {
                let _ = fs::write(state.join("supervisor-reaped"), []);
            }
            // The supervisor normally commits before exit. A crash leaves
            // uncertain evidence and must never return the slot to the pool.
            if let Ok(db) = self::db(&state) {
                let _ = unknown(&db, &id);
            }
        })?;
    Ok(sender)
}

fn start_with(
    tx: rusqlite::Transaction<'_>,
    mut launch: Launch,
    executable: io::Result<PathBuf>,
) -> Result<PendingStart> {
    // Reserve the reaper first. Thread exhaustion rolls back the transaction
    // before there is a supervisor to kill or a gate to close.
    let reaper = spawn_reaper(&launch)?;
    let id = launch.id.clone();
    let pending = (|| -> Result<PendingStart> {
        let mut command = Command::new(executable?);
        command
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(not(test))]
        command.args(["node", "_supervise"]);
        #[cfg(test)]
        command
            .args(["--exact", "node::jobs::supervisor_entry", "--nocapture"])
            .env("NODE_TEST_CHILD", "1");
        let root = launch.root.take().ok_or("missing root")?;
        // SAFETY: only async-signal-safe operations in the forked child.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 || libc::fchdir(root.as_raw_fd()) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let message = serde_json::to_vec(&launch)?;
        let mut child = command.spawn()?;
        let pid = child.id() as i32;
        let gate = child.stdin.take();
        if let Err(std::sync::mpsc::SendError(mut child)) = reaper.send(child) {
            drop(gate);
            let _ = child.kill();
            child.wait()?;
            return Err("supervisor reaper unavailable".into());
        }
        let gate = gate.ok_or("missing gate")?;
        let birth = identity(pid)?.0;
        if tx.execute(
            "UPDATE jobs SET state='starting',supervisor=?,birth=? WHERE id=? AND state='accepted'",
            params![pid, birth, id],
        )? != 1
        {
            return Err("lost reservation".into());
        }
        Ok(PendingStart {
            id: launch.id,
            gate,
            message,
        })
    })();
    if pending.is_err() {
        record_failure(&tx, &id)?;
    }
    // One durable commit for the receipt, lease and supervisor identity.
    // On rollback the pipe closes empty, so the child cannot execute the job.
    tx.commit()?;
    pending
}

fn failed_before_start(db: &Connection, id: &str) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    record_failure(&tx, id)?;
    tx.commit()?;
    Ok(())
}

fn record_failure(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<()> {
    // The reaper may already have observed EOF and marked the supervisor unknown.
    if tx.execute(
        "UPDATE jobs SET state='failed' WHERE id=?
         AND state IN ('accepted','starting','running','unknown')",
        [id],
    )? == 1
    {
        tx.execute("DELETE FROM leases WHERE job=?", [id])?;
    }
    Ok(())
}

fn unknown(db: &Connection, id: &str) -> Result<()> {
    db.execute(
        "UPDATE jobs SET state='unknown' WHERE id=? AND state IN ('accepted','starting','running')",
        [id],
    )?;
    Ok(())
}

#[test]
fn supervisor_entry() {
    if env::var_os("NODE_TEST_CHILD").is_some() {
        supervise().unwrap()
    }
}

pub(super) fn supervise() -> Result<()> {
    let mut gate = io::stdin().lock();
    if io::BufRead::fill_buf(&mut gate)?.is_empty() {
        return Ok(()); // Registration rolled back before the gate opened.
    }
    let launch: Launch = serde_json::from_reader(gate.take(1024 * 1024))?;
    let mut db = db(&launch.dir)?;
    let pid = std::process::id() as i32;
    if db.query_row("SELECT count(*) FROM jobs WHERE id=? AND state='starting' AND supervisor=? AND birth=? AND boot=?",
        params![launch.id,pid,identity(pid)?.0,launch.boot],|r|r.get::<_,i64>(0))?!=1{return Err("unregistered supervisor".into())}
    let mut started = false;
    let result = run(&mut db, &launch, &mut started);
    if result.is_err() {
        if started {
            unknown(&db, &launch.id)?;
        } else {
            failed_before_start(&db, &launch.id)?;
        }
    }
    result
}

struct Stream {
    name: &'static str,
    pipe: UnixStream,
    offset: usize,
    hash: Sha256,
    truncated: bool,
}

impl Stream {
    fn new(name: &'static str) -> Result<(Self, Stdio)> {
        let (pipe, writer) = UnixStream::pair()?;
        pipe.set_nonblocking(true)?;
        Ok((
            Self {
                name,
                pipe,
                offset: 0,
                hash: Sha256::new(),
                truncated: false,
            },
            OwnedFd::from(writer).into(),
        ))
    }
    fn drain(&mut self, db: &Connection, id: &str, left: &mut usize) -> Result<bool> {
        let mut buf = [0; 16384];
        // Commit a bounded burst together rather than syncing every pipe read.
        let mut batch = None;
        let mut eof = false;
        for _ in 0..16 {
            match self.pipe.read(&mut buf) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    self.hash.update(&buf[..n]);
                    let keep = n.min(*left);
                    if (keep > 0 || !self.truncated) && batch.is_none() {
                        batch = Some(db.unchecked_transaction()?);
                    }
                    if keep < n && !self.truncated {
                        db.execute("UPDATE jobs SET truncated=1 WHERE id=?", [id])?;
                        self.truncated = true;
                    }
                    if keep > 0 {
                        let bytes = &buf[..keep];
                        db.execute("INSERT INTO events(job,stream,offset,ts,data,checksum) VALUES(?,?,?,?,?,?)",
                            params![id,self.name,self.offset,now(),bytes,digest(bytes)])?;
                        *left -= keep;
                    }
                    self.offset += n;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        if let Some(tx) = batch {
            tx.commit()?;
        }
        Ok(eof)
    }
}

fn signal(child: &Child, start: &str, boot: &str, sig: i32) -> Result<()> {
    let pid = child.id() as i32;
    if identity(pid)?.0 != start || telemetry::boot_id()? != boot {
        return Err("identity mismatch".into());
    }
    // SAFETY: only the sole reaper signals its still-pinned group.
    if unsafe { libc::kill(-pid, sig) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub(super) fn sandbox_args(workdir: &str) -> Vec<&str> {
    vec![
        "/usr/bin/bwrap",
        "--unshare-all",
        "--die-with-parent",
        "--cap-drop",
        "ALL",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind",
        "/bin",
        "/bin",
        "--ro-bind",
        "/lib",
        "/lib",
        "--ro-bind-try",
        "/lib64",
        "/lib64",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        "--bind-fd",
        "3",
        "/project",
        "--chdir",
        workdir,
        "--unsetenv",
        "PWD",
        "--",
    ]
}

fn run(db: &mut Connection, job: &Launch, started: &mut bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    unsafe {
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0
            || libc::signal(libc::SIGCHLD, libc::SIG_DFL) == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    let (mut out, stdout) = Stream::new("stdout")?;
    let (mut err, stderr) = Stream::new("stderr")?;
    // Use stdin as a duplex gate until the in-sandbox shell replaces it
    // with /dev/null. Only that shell can acknowledge completed setup.
    let (gate, sandbox) = UnixStream::pair()?;
    let workdir = "/project";
    #[cfg(test)]
    let workdir = if job.fail_setup {
        "/missing-workdir"
    } else {
        workdir
    };
    // The fixed gate has no user interpolation. EOF before durable registration
    // must not run even a single instruction of the submitted command.
    let mut child = Command::new("/bin/sh")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args([
            "-c",
            r#"read -r go && [ "$go" = go ] || exit 125; exec "$@" 3<."#,
            "gate",
        ])
        .args(sandbox_args(workdir))
        .args([
            "/bin/sh",
            "-c",
            r#"printf R >&0 || exit 125; exec "$@" </dev/null"#,
            "ready",
        ])
        .args(&job.argv)
        .stdin(OwnedFd::from(sandbox))
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0)
        .spawn()?;
    let pid = child.id() as i32;
    let start = match identity(pid) {
        Ok((birth, _)) => birth,
        Err(e) => {
            drop(gate);
            child.wait()?;
            return Err(e);
        }
    };
    let result = monitor(db, job, &child, gate, &start, &mut out, &mut err, started);
    if result.is_err() {
        let _ = signal(&child, &start, &job.boot, libc::SIGKILL);
    }
    let exit = child.wait()?;
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        // Reap adopted descendants, including any that changed group inside the namespace.
        let reaped = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        if reaped < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
            break;
        }
        if Instant::now() > until {
            return Err("cleanup uncertain".into());
        }
        if reaped == 0 {
            thread::sleep(POLL)
        }
    }
    if unsafe { libc::kill(-pid, 0) } != -1
        || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    {
        return Err("group still alive".into());
    }
    let (state, mut left) = result?;
    while !out.drain(db, &job.id, &mut left)? || !err.drain(db, &job.id, &mut left)? {}
    if state == "failed" {
        return failed_before_start(db, &job.id);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("UPDATE jobs SET state=?,exit_code=?,signal=?,stdout=?,stderr=?,truncated=? WHERE id=? AND state IN ('starting','running')",
        params![state,exit.code(),exit.signal(),format!("{:x}",out.hash.finalize()),format!("{:x}",err.hash.finalize()),out.offset+err.offset>CAP,job.id])?;
    tx.execute("UPDATE leases SET job=NULL WHERE job=?", [&job.id])?;
    tx.commit()?;
    Ok(())
}

fn monitor(
    db: &Connection,
    job: &Launch,
    child: &Child,
    mut gate: UnixStream,
    start: &str,
    out: &mut Stream,
    err: &mut Stream,
    started: &mut bool,
) -> Result<(&'static str, usize)> {
    let pid = child.id() as i32;
    let mut left = CAP;
    if db.execute(
        "UPDATE jobs SET pid=?1,pgid=?1,start_time=?2 WHERE id=?3 AND state='starting' AND cancel=0
        AND EXISTS(SELECT 1 FROM leases WHERE job=?3 AND expires>?4)",
        params![pid, start, job.id, now()],
    )? != 1
    {
        drop(gate);
        return Ok(("cancelled", left));
    }
    if job.deadline <= now() {
        return Ok(("timed_out", left));
    }
    gate.write_all(b"go\n")?;
    *started = true;
    gate.set_nonblocking(true)?;
    let mut ready = false;
    let began = Instant::now();
    loop {
        out.drain(db, &job.id, &mut left)?;
        err.drain(db, &job.id, &mut left)?;
        let exited = identity(pid)?.1;
        if !ready {
            let mut byte = [0];
            match gate.read(&mut byte) {
                Ok(1) if byte == *b"R" => {
                    ready = true;
                    db.execute(
                        "UPDATE jobs SET state='running' WHERE id=? AND state='starting'",
                        [&job.id],
                    )?;
                }
                Ok(0) => (),
                Err(e) if !exited && e.kind() == io::ErrorKind::WouldBlock => (),
                Err(e) => return Err(e.into()),
                _ => return Err("invalid sandbox handshake".into()),
            }
        }
        if exited {
            return Ok((if ready { "exited" } else { "failed" }, left));
        }
        let cancel: bool = db.query_row("SELECT cancel FROM jobs WHERE id=?", [&job.id], |r| {
            r.get(0)
        })?;
        if cancel || began.elapsed() >= Duration::from_secs(job.seconds) || now() >= job.deadline {
            signal(child, start, &job.boot, libc::SIGTERM)?;
            let until = Instant::now() + GRACE;
            while Instant::now() < until {
                let ended =
                    out.drain(db, &job.id, &mut left)? && err.drain(db, &job.id, &mut left)?;
                if ended && identity(pid)?.1 {
                    break;
                }
                thread::sleep(POLL)
            }
            signal(child, start, &job.boot, libc::SIGKILL)?;
            return Ok((if cancel { "cancelled" } else { "timed_out" }, left));
        }
        thread::sleep(POLL)
    }
}

pub(super) fn wait_for_stop(db: &Connection, id: &str) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(9);
    while Instant::now() < until {
        let state: String =
            db.query_row("SELECT state FROM jobs WHERE id=?", [id], |r| r.get(0))?;
        match state.as_str() {
            "unknown" => return Err(conflict("cleanup_uncertain")),
            "accepted" | "starting" | "running" => thread::sleep(POLL),
            _ => return Ok(()),
        }
    }
    Err(conflict("cleanup_pending"))
}

pub(super) fn lookup(
    db: &Connection,
    id: &str,
    owner: &str,
    op: Option<&str>,
    after: u64,
) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let mut value=tx.query_row("SELECT state,boot,pid,pgid,start_time,exit_code,signal,stdout,stderr,truncated,
        (SELECT min(seq) FROM events WHERE job=?1),(SELECT max(seq) FROM events WHERE job=?1) FROM jobs WHERE id=?1 AND owner=?2",[id,owner],|r|{
        let num=|n:usize|r.get::<_,Option<i64>>(n);
        let text=|n:usize|r.get::<_,Option<String>>(n);
        Ok(json!({"job_id":id,"state":text(0)?,"boot_id":text(1)?,"pid":num(2)?,"pgid":num(3)?,"start_time":text(4)?,
            "exit_code":num(5)?,"signal":num(6)?,"stdout_sha256":text(7)?,"stderr_sha256":text(8)?,"truncated":r.get::<_,bool>(9)?,
            "first_seq":num(10)?,"last_seq":num(11)?,"max_bytes":CAP}))
    })?;
    if value["state"] == "failed" {
        value["error"] = json!("launch_failed_before_execution");
    }
    if op == Some("result")
        && matches!(
            value["state"].as_str(),
            Some("accepted" | "starting" | "running")
        )
    {
        return Err(conflict("not_terminal"));
    }
    if op == Some("events") {
        let events=tx.prepare("SELECT seq,stream,offset,ts,data,checksum FROM events WHERE job=? AND seq>? ORDER BY seq LIMIT 128")?
            .query_map(params![id,after],|r|Ok(json!({"seq":r.get::<_,i64>(0)?,"stream":r.get::<_,String>(1)?,
                "offset":r.get::<_,i64>(2)?,"timestamp":r.get::<_,i64>(3)?,"data":STANDARD.encode(r.get::<_,Vec<u8>>(4)?),
                "sha256":r.get::<_,String>(5)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        value["events"] = Value::Array(events);
    }
    Ok(value)
}

#[cfg(test)]
pub(super) fn simulate_spawn_failure(db: &Connection, node: &Node, id: String) -> Result<()> {
    let launch = Launch {
        fail_setup: false,
        id,
        dir: node.dir.clone(),
        boot: node.boot.clone(),
        argv: vec!["true".into()],
        deadline: now() + 60,
        seconds: 1,
        root: Some(node.policy.projects["p"].root()?),
    };
    start_with(
        db.unchecked_transaction()?,
        launch,
        Ok(node.dir.join("missing-supervisor")),
    )?
    .release(db)
}
