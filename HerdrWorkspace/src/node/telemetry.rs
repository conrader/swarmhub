use super::{auth::Node, *};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Default)]
pub(super) struct Counters {
    errors: AtomicU64,
    latency: [AtomicU64; 4],
}
impl Counters {
    pub fn record(&self, ms: u128) {
        self.latency[[10, 50, 150].partition_point(|limit| ms > *limit)].fetch_add(1, Relaxed);
    }
    pub fn transport_error(&self) {
        self.errors.fetch_add(1, Relaxed);
    }
}

// Called only from the blocking pool. Keep the child handle until it is reaped.
#[cfg(any(test, not(target_os = "linux")))]
fn probe_output(cmd: &str, args: &[&str], limit: Duration) -> Result<String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    tokio::runtime::Handle::current().block_on(async {
        let mut child = tokio::process::Command::new(cmd)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = child.stdout.take().unwrap();
        let mut output = String::new();
        let result = tokio::time::timeout(limit, async {
            stdout.read_to_string(&mut output).await?;
            child.wait().await
        })
        .await
        .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()));
        match result {
            Ok(status) if status.success() => Ok(output),
            Ok(_) => Err("telemetry probe failed".into()),
            Err(error) => {
                let _ = child.start_kill();
                child.wait().await?;
                Err(error.into())
            }
        }
    })
}

#[cfg(target_os = "linux")]
pub(super) fn boot_id() -> Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}
#[cfg(not(target_os = "linux"))]
pub(super) fn boot_id() -> Result<String> {
    let out = probe_output(
        "/usr/sbin/sysctl",
        &["-n", "kern.bootsessionuuid"],
        Duration::from_secs(2),
    )?;
    if out.trim().is_empty() {
        return Err("no boot identity".into());
    }
    Ok(out.trim().to_owned())
}

fn disk(dir: &Path) -> Option<u64> {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    (stat.f_bavail as u64).checked_mul(stat.f_frsize as u64)
}

fn memory() -> Value {
    #[cfg(target_os = "linux")]
    {
        let info = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
        let bytes = |s: &str, key: &str| -> Option<u64> {
            s.lines()
                .find_map(|line| line.strip_prefix(key))?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        };
        let swap = bytes(&info, "SwapTotal:")
            .zip(bytes(&info, "SwapFree:"))
            .and_then(|(a, b)| a.checked_sub(b));
        json!({"total_bytes":bytes(&info,"MemTotal:"),"available_bytes":bytes(&info,"MemAvailable:"),
            "swap_used_bytes":swap,"node_rss_bytes":bytes(&status,"VmRSS:")})
    }
    #[cfg(not(target_os = "linux"))]
    {
        let number = |cmd: &str, args: &[&str]| -> Option<u64> {
            probe_output(cmd, args, Duration::from_secs(2))
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        let rss = number(
            "/bin/ps",
            &["-o", "rss=", "-p", &std::process::id().to_string()],
        );
        json!({"total_bytes":number("/usr/sbin/sysctl",&["-n","hw.memsize"]),"available_bytes":null,
            "swap_used_bytes":null,"node_rss_bytes":rss.and_then(|n|n.checked_mul(1024))})
    }
}

pub(super) fn last_sequence(dir: &Path) -> Result<u64> {
    let bytes = read(&dir.join("sequence"))?;
    Ok(std::str::from_utf8(&bytes)?.parse()?)
}

// Commit before reporting. A failed sample may leave a gap, never a repeated sequence.
fn sequence(dir: &Path) -> Result<u64> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("sequence.lock"))?;
    lock.try_lock()?;
    let path = dir.join("sequence");
    let last = last_sequence(dir)?;
    let next = last.checked_add(1).ok_or("sequence exhausted")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    write!(file, "{next}")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    fs::File::open(dir)?.sync_all()?;
    Ok(next)
}

impl Node {
    pub fn hello(&self) -> Value {
        json!({"node_id":self.policy.node_id,"boot_id":self.boot,"platform":crate::update::target(),
            "release":crate::update::VERSION,"protocol_min":1,"protocol_max":1,"policy_sha256":self.revision,
            "capabilities":["hello","health","telemetry","projects_v1","jobs_v1","leases_v1"],"ready":true})
    }
    pub async fn sample(self: &std::sync::Arc<Self>) -> Result<Value> {
        let node = self.clone();
        tokio::task::spawn_blocking(move || node.sample_blocking()).await?
    }

    fn sample_blocking(&self) -> Result<Value> {
        let mut load = [0.0; 3];
        let load = if unsafe { libc::getloadavg(load.as_mut_ptr(), 3) } == 3 {
            Some(load.map(|n| (n * 1000.).round() as u64))
        } else {
            None
        };
        let sample = json!({"schema":1,"health":self.hello(),"sequence":sequence(&self.dir)?,
            "sampled_at":now(),"age_seconds":0,"stale_after_seconds":90,
            "capacity":{"heavy_slots":0,"disk_available_bytes":disk(&self.dir),"memory":memory(),"load_milli_1_5_15":load},
            "counters":{"transport_errors":self.counters.errors.load(Relaxed),
              "latency_ms_upper_bounds":[10,50,150,null],"latency_counts":self.counters.latency.each_ref().map(|n|n.load(Relaxed)),
              "leases":0,"job_exits":0,"cancellations":0,"stream_gaps":0,"queue_age_ms":null},
            "service_rss_bytes":null,"holder_rss_bytes":null});
        let bytes = serde_json::to_vec(&sample)?;
        Ok(json!({"sample":sample,"signature":STANDARD.encode(self.signing.sign(&bytes).as_ref())}))
    }
}

#[tokio::test]
async fn stalled_probe_times_out_and_reaps_child() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("pid");
    let path = pid_path.clone();
    let probe = tokio::task::spawn_blocking(move || {
        probe_output(
            "/bin/sh",
            &[
                "-c",
                r#"echo $$ > "$1"; exec sleep 10"#,
                "probe",
                path.to_str().unwrap(),
            ],
            Duration::from_millis(500),
        )
    });
    let err = tokio::time::timeout(Duration::from_secs(3), probe)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::TimedOut
    );
    let pid = fs::read_to_string(pid_path)
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
