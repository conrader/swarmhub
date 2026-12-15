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

#[cfg(target_os = "linux")]
pub(super) fn boot_id() -> Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}
#[cfg(not(target_os = "linux"))]
pub(super) fn boot_id() -> Result<String> {
    let out = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .output()?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err("no boot identity".into());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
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
            let out = std::process::Command::new(cmd).args(args).output().ok()?;
            if !out.status.success() {
                return None;
            }
            std::str::from_utf8(&out.stdout).ok()?.trim().parse().ok()
        };
        let rss = number(
            "/bin/ps",
            &["-o", "rss=", "-p", &std::process::id().to_string()],
        );
        json!({"total_bytes":number("/usr/sbin/sysctl",&["-n","hw.memsize"]),"available_bytes":null,
            "swap_used_bytes":null,"node_rss_bytes":rss.and_then(|n|n.checked_mul(1024))})
    }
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
    let last = if path.try_exists()? {
        std::str::from_utf8(&read(&path)?)?.parse::<u64>()?
    } else {
        0
    };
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
            "capabilities":["hello","health","telemetry"],"ready":true})
    }
    pub fn sample(&self) -> Result<Value> {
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
