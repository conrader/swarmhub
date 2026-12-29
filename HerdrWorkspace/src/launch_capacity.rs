use crate::{
    core::{Core, Failure, Terminal},
    sessions::{SessionBackend, holder::HolderBackend},
};
use std::num::NonZeroUsize;
use std::sync::OnceLock;
use tokio::sync::{Mutex, MutexGuard};

const SETTING: &str = "SWARMHUB_MAX_LIVE_AGENTS";
pub(crate) const REFUSAL: &str = "launch_capacity";

static LIMIT: OnceLock<Option<NonZeroUsize>> = OnceLock::new();
static STARTING: Mutex<()> = Mutex::const_new(());

/// `reserve` for a start in the session holder. It counts the holder's sessions alone, so that such a start needs no
/// Core. A holder that is not there gives `Unreachable`, as the start itself would.
pub(crate) async fn reserve_in_holder(holder: &HolderBackend) -> Result<Option<MutexGuard<'static, ()>>, Failure> {
    admit(
        holder.list(),
        "The workspace could not count its live agents. Try again when the session holder responds.",
    )
    .await
}

pub(crate) async fn reserve(core: &Core) -> Result<Option<MutexGuard<'static, ()>>, Failure> {
    admit(
        core.agents(),
        "The workspace could not count its live agents. Try again when Herdr Core responds.",
    )
    .await
    .map_err(|error| match error {
        Failure::Unreachable => {
            refused("The workspace could not count its live agents. Try again when Herdr Core responds.")
        }
        other => other,
    })
}

/// Keep the live count and terminal.run together. Core may still be starting the last terminal, so asking it for
/// the count while that launch is in flight can let two launches claim one remaining slot.
async fn admit(
    sessions: impl Future<Output = Result<Vec<Terminal>, Failure>>,
    unavailable: &'static str,
) -> Result<Option<MutexGuard<'static, ()>>, Failure> {
    let Some(limit) = *LIMIT.get_or_init(|| {
        let value = std::env::var_os(SETTING)?;
        let limit = value.to_str().and_then(|value| value.parse().ok());
        if limit.is_none() {
            eprintln!("SwarmHub {SETTING} must be a positive whole number.");
        }
        limit
    }) else {
        return Ok(None);
    };
    let guard = STARTING
        .try_lock()
        .map_err(|_| refused("An agent is already starting. Try again when it is ready."))?;
    if linux_memory_low() {
        return Err(refused(
            "The workspace is low on memory. End an idle agent session or wait for memory to free up, then retry.",
        ));
    }
    let agents = sessions.await.map_err(|error| match error {
        Failure::Unreachable => error,
        _ => refused(unavailable),
    })?;
    within(limit, &agents)?;
    Ok(Some(guard))
}

fn within(limit: NonZeroUsize, agents: &[Terminal]) -> Result<(), Failure> {
    let live = agents.iter().filter(|agent| agent.state == "live").count();
    if live >= limit.get() {
        return Err(refused(&format!(
            "The workspace limit of {limit} live agents was reached. End an idle agent session, then retry."
        )));
    }
    Ok(())
}

fn refused(message: &str) -> Failure {
    Failure::Rejected(REFUSAL.into(), message.into())
}

#[cfg(not(target_os = "linux"))]
fn linux_memory_low() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn linux_memory_low() -> bool {
    use std::{fs, path::Path};

    if memory_stalled(Path::new("/proc/pressure/memory")) {
        return true;
    }
    if let Ok(info) = fs::read_to_string("/proc/meminfo")
        && field(&info, "MemAvailable:").is_some_and(|available| available < 256 * 1024)
    {
        return true;
    }
    let Ok(cgroups) = fs::read_to_string("/proc/self/cgroup") else {
        return false;
    };
    let root = Path::new("/sys/fs/cgroup");
    cgroups.lines().find_map(|line| line.strip_prefix("0::/")).is_some_and(|path| {
        cgroup_memory_low(root, Path::new(path))
    })
}

#[cfg(any(target_os = "linux", test))]
fn cgroup_memory_low(root: &std::path::Path, path: &std::path::Path) -> bool {
    use std::fs;

    path.ancestors().any(|level| {
        let dir = root.join(level);
        if memory_stalled(&dir.join("memory.pressure")) {
            return true;
        }
        let number = |name| fs::read_to_string(dir.join(name)).ok()?.trim().parse::<u64>().ok();
        let limit = [number("memory.high"), number("memory.max")].into_iter().flatten().min();
        let Some((limit, current)) = limit.zip(number("memory.current")) else {
            return false;
        };
        // Inactive file cache can be reclaimed for a new process. Keep headroom below either limit for active pages.
        let cache = fs::read_to_string(dir.join("memory.stat"))
            .ok()
            .and_then(|stats| field(&stats, "inactive_file"))
            .unwrap_or(0);
        let reserve = (limit / 8).min(256 * 1024 * 1024);
        limit.saturating_sub(current.saturating_sub(cache)) < reserve
    })
}

#[cfg(any(target_os = "linux", test))]
fn memory_stalled(path: &std::path::Path) -> bool {
    let Ok(pressure) = std::fs::read_to_string(path) else {
        return false;
    };
    let Some(some) = pressure.lines().find_map(|line| line.strip_prefix("some ")) else {
        return false;
    };
    some.split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))
        .and_then(|average| average.parse::<f64>().ok())
        .is_some_and(|average| average >= 10.0)
}

#[cfg(any(target_os = "linux", test))]
fn field(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != key {
            return None;
        }
        fields.next()?.parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    #[tokio::test]
    async fn the_sessions_of_the_holder_count_toward_the_limit_without_core() {
        use crate::sessions::bound::testing::{core_calls, recorded};
        let desk = crate::staging_tests::desk().await;
        let holder = crate::sessions::holder_for(&desk.w.history);
        let agent = recorded(&desk, "core").await;
        // The desk has one more session in its holder.
        let listed = holder.list().await.unwrap();
        assert!(within(NonZeroUsize::new(3).unwrap(), &listed).is_ok());
        assert!(matches!(
            within(NonZeroUsize::new(2).unwrap(), &listed),
            Err(Failure::Rejected(kind, _)) if kind == REFUSAL
        ));
        assert!(core_calls(&desk).is_empty());
        desk.w.end_agent(&agent).await.unwrap();
        desk.close().await;
    }

    #[test]
    fn checks_the_accounts_soft_limit_with_reclaimable_cache_excluded() {
        let root = tempfile::tempdir().unwrap();
        let account = root.path().join("user.slice/user-1000.slice");
        let service = Path::new("user.slice/user-1000.slice/app/bridge.service");
        fs::create_dir_all(root.path().join(service)).unwrap();
        fs::write(root.path().join(service).join("memory.high"), "max\n").unwrap();
        fs::write(account.join("memory.high"), "1600\n").unwrap();
        fs::write(account.join("memory.max"), "2100\n").unwrap();
        fs::write(account.join("memory.current"), "1510\n").unwrap();
        fs::write(account.join("memory.stat"), "inactive_file 50\n").unwrap();
        assert!(cgroup_memory_low(root.path(), service));

        fs::write(account.join("memory.stat"), "inactive_file 250\n").unwrap();
        assert!(!cgroup_memory_low(root.path(), service));

        fs::write(account.join("memory.pressure"), "some avg10=15.00 avg60=3.00 avg300=0.00 total=1000\n").unwrap();
        assert!(cgroup_memory_low(root.path(), service));
    }
}
