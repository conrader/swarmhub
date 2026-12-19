//! Lightweight, read-only server load telemetry (<10ms, zero subprocesses).
//!
//! Exposed on `GET /api/server-load` and embedded as optional `server_load` in `GET /api/workspace`
//! so the macOS composer quota popover can render host CPU, memory/RSS, and active bot/helper counts.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ServerLoad {
    pub one_minute_load_average: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_minute_load_average: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fifteen_minute_load_average: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_rss_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_bots: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_helpers: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
}

pub(crate) fn snapshot(activity: Option<(usize, usize)>) -> ServerLoad {
    let loads = load_averages();
    let (memory_total_bytes, memory_used_bytes, core_rss_bytes) = memory_and_rss();
    ServerLoad {
        one_minute_load_average: loads.map(|l| l[0]),
        five_minute_load_average: loads.map(|l| l[1]),
        fifteen_minute_load_average: loads.map(|l| l[2]),
        cpu_cores: std::thread::available_parallelism()
            .ok()
            .map(std::num::NonZeroUsize::get),
        memory_total_bytes,
        memory_used_bytes,
        core_rss_bytes,
        active_bots: activity.map(|(bots, _)| bots),
        active_helpers: activity.map(|(_, helpers)| helpers),
        hostname: host_name(),
    }
}

pub(crate) fn one_minute_load() -> Option<f64> {
    load_averages().map(|l| l[0])
}

fn load_averages() -> Option<[f64; 3]> {
    let mut load = [0.0_f64; 3];
    // SAFETY: getloadavg writes at most 3 doubles into this writable array.
    let count = unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
    (count == 3 && load.iter().all(|v| v.is_finite() && *v >= 0.0)).then_some(load)
}

fn host_name() -> Option<String> {
    let mut buf = [0_u8; 256];
    // SAFETY: buf is writable for buf.len() bytes.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

#[cfg(any(test, target_os = "linux"))]
fn parse_kib_field(text: &str, prefix: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

#[cfg(any(test, target_os = "linux"))]
fn parse_linux_meminfo(info: &str) -> (Option<u64>, Option<u64>) {
    let total = parse_kib_field(info, "MemTotal:");
    let available = parse_kib_field(info, "MemAvailable:").or_else(|| {
        let free = parse_kib_field(info, "MemFree:")?;
        let buffers = parse_kib_field(info, "Buffers:").unwrap_or(0);
        let cached = parse_kib_field(info, "Cached:").unwrap_or(0);
        Some(free.saturating_add(buffers).saturating_add(cached))
    });
    let used = total.zip(available).map(|(t, a)| t.saturating_sub(a));
    (total, used)
}

#[cfg(any(test, target_os = "linux"))]
fn parse_linux_vm_rss(status: &str) -> Option<u64> {
    parse_kib_field(status, "VmRSS:")
}

#[cfg(target_os = "linux")]
fn memory_and_rss() -> (Option<u64>, Option<u64>, Option<u64>) {
    let info = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let (total, used) = parse_linux_meminfo(&info);
    let rss = parse_linux_vm_rss(&status);
    (total, used, rss)
}

#[cfg(target_os = "macos")]
fn memory_and_rss() -> (Option<u64>, Option<u64>, Option<u64>) {
    let total = macos_memsize();
    let used = macos_used_memory(total);
    let rss = macos_self_rss();
    (total, used, rss)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn memory_and_rss() -> (Option<u64>, Option<u64>, Option<u64>) {
    (None, None, None)
}

#[cfg(target_os = "macos")]
fn macos_memsize() -> Option<u64> {
    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    let mut memsize: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    // SAFETY: sysctl writes at most `size` bytes into `memsize`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut memsize as *mut u64).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && memsize > 0).then_some(memsize)
}

#[cfg(target_os = "macos")]
fn macos_used_memory(total: Option<u64>) -> Option<u64> {
    unsafe extern "C" {
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }
    // SAFETY: sysconf(_SC_PAGESIZE) is a pure read-only query.
    let page_size = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    if page_size == 0 {
        return None;
    }
    let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: host_statistics64 fills `vm` up to `count` natural_t words.
    #[allow(deprecated)]
    let kr = unsafe {
        let host = libc::mach_host_self();
        let kr = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&mut vm as *mut libc::vm_statistics64).cast(),
            &mut count,
        );
        mach_port_deallocate(libc::mach_task_self(), host);
        kr
    };
    if kr != libc::KERN_SUCCESS {
        return None;
    }
    // Activity Monitor "Memory Used": App (internal - purgeable) + Wired + Compressed.
    let app_pages = u64::from(vm.internal_page_count).saturating_sub(u64::from(vm.purgeable_count));
    let used_pages = app_pages
        .saturating_add(u64::from(vm.wire_count))
        .saturating_add(u64::from(vm.compressor_page_count));
    let used = used_pages.saturating_mul(page_size);
    Some(match total {
        Some(limit) => used.min(limit),
        None => used,
    })
}

#[cfg(target_os = "macos")]
fn macos_self_rss() -> Option<u64> {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes up to `size` bytes into `info` for the current process.
    let written = unsafe {
        libc::proc_pidinfo(
            std::process::id() as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast(),
            size,
        )
    };
    (written == size && info.pti_resident_size > 0).then_some(info.pti_resident_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_reports_live_host_telemetry_fast_and_backwards_compatibly() {
        let started = std::time::Instant::now();
        let snap = snapshot(Some((2, 3)));
        let elapsed = started.elapsed();
        assert!(elapsed < std::time::Duration::from_millis(200), "snapshot took {elapsed:?}");
        assert!(snap.one_minute_load_average.is_some());
        assert!(snap.five_minute_load_average.is_some());
        assert!(snap.fifteen_minute_load_average.is_some());
        assert!(snap.cpu_cores.is_some_and(|n| n >= 1));
        assert!(snap.memory_total_bytes.is_some_and(|b| b > 0));
        assert!(snap.memory_used_bytes.is_some_and(|u| u <= snap.memory_total_bytes.unwrap()));
        assert!(snap.core_rss_bytes.is_some_and(|r| r > 0));
        assert_eq!(snap.active_bots, Some(2));
        assert_eq!(snap.active_helpers, Some(3));
        assert!(snap.hostname.as_deref().is_some_and(|h| !h.is_empty()));

        let value = serde_json::to_value(&snap).unwrap();
        assert!(value.get("one_minute_load_average").is_some());
        assert_eq!(value["active_bots"], 2);
        assert_eq!(value["active_helpers"], 3);

        let without_activity = serde_json::to_value(snapshot(None)).unwrap();
        assert!(without_activity.get("one_minute_load_average").is_some());
        assert!(without_activity.get("active_bots").is_none());
        assert!(without_activity.get("active_helpers").is_none());
    }

    #[test]
    fn linux_proc_parsers_handle_standard_and_fallback_meminfo() {
        let meminfo = "MemTotal:       16384000 kB\nMemFree:         2000000 kB\nMemAvailable:    6384000 kB\n";
        let (total, used) = parse_linux_meminfo(meminfo);
        assert_eq!(total, Some(16_384_000 * 1024));
        assert_eq!(used, Some(10_000_000 * 1024));

        let legacy = "MemTotal:       8000000 kB\nMemFree:        1000000 kB\nBuffers:         500000 kB\nCached:         1500000 kB\n";
        let (total, used) = parse_linux_meminfo(legacy);
        assert_eq!(total, Some(8_000_000 * 1024));
        assert_eq!(used, Some(5_000_000 * 1024));

        let status = "Name:\tswarmhub-herdr\nVmPeak:\t  100000 kB\nVmRSS:\t   49152 kB\n";
        assert_eq!(parse_linux_vm_rss(status), Some(49_152 * 1024));
        assert_eq!(parse_linux_vm_rss("Name:\tother\n"), None);
    }
}
