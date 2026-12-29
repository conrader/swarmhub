//! Installed/latest AI CLI version detection, caching, and safe in-place updates.
//!
//! Only the three allowlisted CLIs (`antigravity`, `codex`, `claude`) support latest-version checks
//! and in-app updates. Subprocesses run with fixed argv (no shell), bounded timeouts,
//! `BROWSER=/usr/bin/true`, `AGY_RAW=1`, and without the workspace access token or paid API keys.

use super::{Places, Program, Stop, ai_path, ai_program, joined, lock_ai, words};
use crate::skillshare::{Trouble, run_program};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cmp::Ordering,
    collections::HashMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::Mutex as AsyncMutex;

/// Strict allowlist of AI CLIs that support in-app version checks and updates.
pub(super) const UPDATABLE_AIS: [&str; 3] = ["antigravity", "codex", "claude"];

const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const LATEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const LATEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_LATEST_BODY_BYTES: usize = 256 * 1024;
const INSTALLED_CACHE_TTL: Duration = Duration::from_secs(60);
const LATEST_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const LATEST_OFFLINE_TTL: Duration = Duration::from_secs(2 * 60);

const CLAUDE_LATEST_URL: &str = "https://downloads.claude.ai/claude-code-releases/latest";
const CODEX_LATEST_URL: &str = "https://registry.npmjs.org/@openai/codex/latest";
const ANTIGRAVITY_MANIFEST_BASE: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";

/// Environment variables passed to every AI CLI probe/update invocation.
/// Preserves all `fix-p0-agy-oauth` guards (`BROWSER=/usr/bin/true`, `AGY_RAW=1`).
pub(super) fn cli_env<'a>(path: &'a str) -> [(&'static str, &'a str); 3] {
    [
        ("PATH", path),
        ("AGY_RAW", "1"),
        ("BROWSER", "/usr/bin/true"),
    ]
}

pub(super) fn is_updatable_ai(id: &str) -> bool {
    UPDATABLE_AIS.contains(&id)
}

pub(super) fn reject_non_updatable(id: &str) -> Result<(), Stop> {
    if is_updatable_ai(id) {
        Ok(())
    } else {
        Err(Stop::new(
            "unsupported_update",
            "Automatic CLI updates are only supported for Antigravity CLI, Codex, and Claude Code.",
        ))
    }
}

// MARK: SemVer parsing & comparison

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SemVer {
    pub(super) major: u64,
    pub(super) minor: u64,
    pub(super) patch: u64,
    pub(super) pre: Option<String>,
}

impl SemVer {
    pub(super) fn display_string(&self) -> String {
        match &self.pre {
            Some(pre) => format!("{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => format!("{}.{}.{}", self.major, self.minor, self.patch),
        }
    }

    pub(super) fn parse(token: &str, id: &str) -> Option<Self> {
        let trimmed = token
            .trim()
            .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '"' | '\''))
            .trim_start_matches(['v', 'V']);
        if trimmed.is_empty() {
            return None;
        }
        // Strip `+build` metadata.
        let without_build = trimmed.split('+').next()?;
        // OpenCode requires stable 2.3+ (matching legacy `supported_ai_version`, which did not
        // split `-` suffixes for OpenCode so prereleases like `2.3.0-alpha.1` are rejected).
        if id == "opencode" && without_build.contains('-') {
            return None;
        }
        let (core, raw_pre) = match without_build.split_once('-') {
            Some((core, pre)) if !pre.is_empty() => (core, Some(pre)),
            Some((core, _)) => (core, None),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        // Antigravity CLI appends a purely numeric build stamp (e.g. `1.5.25-4542227695927296`),
        // which is build metadata rather than a prerelease.
        let pre = match raw_pre {
            Some(pre) if id == "antigravity" && pre.bytes().all(|b| b.is_ascii_digit()) => None,
            Some(pre) => Some(pre.to_owned()),
            None => None,
        };
        let parsed = Self {
            major,
            minor,
            patch,
            pre,
        };
        if id == "opencode"
            && parsed
                < (Self {
                    major: 2,
                    minor: 3,
                    patch: 0,
                    pre: None,
                })
        {
            return None;
        }
        Some(parsed)
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => compare_prerelease(a, b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut a_parts = a.split('.');
    let mut b_parts = b.split('.');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ap), Some(bp)) => {
                let ord = match (ap.parse::<u64>(), bp.parse::<u64>()) {
                    (Ok(an), Ok(bn)) => an.cmp(&bn),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => ap.cmp(bp),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// Extract the first supported semantic version from `--version` output for `id`.
pub(super) fn parse_version_output(output: &str, id: &str) -> Option<String> {
    let cleaned = strip_ansi(output);
    cleaned
        .split_whitespace()
        .find_map(|word| SemVer::parse(word, id).map(|v| v.display_string()))
}

/// Returns `true` iff both versions parse cleanly and `latest` is strictly newer than `installed`.
pub(super) fn is_update_available(
    installed: Option<&str>,
    latest: Option<&str>,
    id: &str,
) -> bool {
    let (Some(inst), Some(lat)) = (installed, latest) else {
        return false;
    };
    match (SemVer::parse(inst, id), SemVer::parse(lat, id)) {
        (Some(i), Some(l)) => l > i,
        _ => false,
    }
}

// MARK: Installed version probing & TTL cache

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    ino: u64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            ino: meta.ino(),
        })
    }
}

#[derive(Clone, Debug)]
struct InstalledEntry {
    stamp: FileStamp,
    version: Option<String>,
    checked_at: Instant,
}

#[derive(Default)]
struct InstalledVersionCache {
    entries: HashMap<(String, PathBuf), InstalledEntry>,
    generations: HashMap<String, u64>,
}

impl InstalledVersionCache {
    fn generation(&self, id: &str) -> u64 {
        self.generations.get(id).copied().unwrap_or(0)
    }

    fn fresh_value(
        &self,
        id: &str,
        executable: &Path,
        stamp: FileStamp,
        now: Instant,
        ttl: Duration,
    ) -> Option<Option<String>> {
        let key = (id.to_owned(), executable.to_path_buf());
        let entry = self.entries.get(&key)?;
        if entry.stamp == stamp && now.saturating_duration_since(entry.checked_at) < ttl {
            Some(entry.version.clone())
        } else {
            None
        }
    }

    fn store(
        &mut self,
        id: &str,
        executable: &Path,
        stamp: FileStamp,
        version: Option<String>,
        checked_at: Instant,
    ) {
        let key = (id.to_owned(), executable.to_path_buf());
        self.entries.insert(
            key,
            InstalledEntry {
                stamp,
                version,
                checked_at,
            },
        );
    }

    fn invalidate(&mut self, id: &str) {
        self.entries.retain(|(entry_id, _), _| entry_id != id);
        let entry = self.generations.entry(id.to_owned()).or_insert(0);
        *entry = entry.wrapping_add(1);
    }
}

fn probe_with_cache<F>(
    cache: &Mutex<InstalledVersionCache>,
    id: &str,
    executable: &Path,
    use_cache: bool,
    now: Instant,
    ttl: Duration,
    probe: F,
) -> Option<String>
where
    F: FnOnce() -> Option<String>,
{
    let stamp = FileStamp::of(executable)?;
    let generation_before = {
        let guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if use_cache
            && let Some(cached) = guard.fresh_value(id, executable, stamp, now, ttl)
        {
            return cached;
        }
        guard.generation(id)
    };
    // Mutex guard is dropped before running the blocking subprocess probe.
    let version = probe();
    if FileStamp::of(executable) == Some(stamp) {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.generation(id) == generation_before {
            guard.store(id, executable, stamp, version.clone(), now);
        }
    }
    version
}

static INSTALLED_CACHE: LazyLock<Mutex<InstalledVersionCache>> =
    LazyLock::new(|| Mutex::new(InstalledVersionCache::default()));

/// Probe `<executable> --version` directly without using or mutating the cache.
pub(super) fn probe_version_direct(
    id: &str,
    executable: &Path,
    folders: &[PathBuf],
) -> Option<String> {
    let path = joined(folders);
    let env = cli_env(&path);
    let ran = run_program(executable, &words(&["--version"]), &env, VERSION_PROBE_TIMEOUT).ok()?;
    if !ran.ok {
        return None;
    }
    parse_version_output(&ran.out, id).or_else(|| parse_version_output(&ran.err, id))
}

/// Probe installed CLI version, reusing the TTL + binary-metadata cache when `use_cache` is true
/// and refreshing the cache entry when `use_cache` is false.
pub(super) fn probe_installed_version(
    program: &Program,
    executable: &Path,
    folders: &[PathBuf],
    use_cache: bool,
) -> Option<String> {
    probe_with_cache(
        &INSTALLED_CACHE,
        program.id,
        executable,
        use_cache,
        Instant::now(),
        INSTALLED_CACHE_TTL,
        || probe_version_direct(program.id, executable, folders),
    )
}

pub(super) fn invalidate_installed_cache(id: &str) {
    let mut cache = INSTALLED_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.invalidate(id);
}

// MARK: Latest version check & TTL cache

#[derive(Clone, Debug)]
struct LatestEntry {
    version: Option<String>,
    checked_at: Instant,
    succeeded: bool,
}

#[derive(Default)]
struct LatestVersionCache {
    entries: HashMap<String, LatestEntry>,
}

impl LatestVersionCache {
    fn fresh_value(&self, id: &str, now: Instant) -> Option<Option<String>> {
        let entry = self.entries.get(id)?;
        let ttl = if entry.succeeded {
            LATEST_CACHE_TTL
        } else {
            LATEST_OFFLINE_TTL
        };
        if now.saturating_duration_since(entry.checked_at) < ttl {
            Some(entry.version.clone())
        } else {
            None
        }
    }

    fn record(&mut self, id: &str, version: Option<String>, now: Instant) {
        let succeeded = version.is_some();
        self.entries.insert(
            id.to_owned(),
            LatestEntry {
                version,
                checked_at: now,
                succeeded,
            },
        );
    }

    fn invalidate(&mut self, id: &str) {
        self.entries.remove(id);
    }
}

static LATEST_CACHE: LazyLock<AsyncMutex<LatestVersionCache>> =
    LazyLock::new(|| AsyncMutex::new(LatestVersionCache::default()));

pub(super) async fn invalidate_latest_cache(id: &str) {
    LATEST_CACHE.lock().await.invalidate(id);
}

fn offline_mode() -> bool {
    std::env::var_os("SWARMHUB_AI_VERSION_CHECK_OFFLINE")
        .and_then(|v| v.into_string().ok())
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
}

pub(super) fn antigravity_manifest_platform(os: &str, arch: &str, musl: bool) -> Option<&'static str> {
    match (os, arch, musl) {
        ("macos", "aarch64", _) => Some("darwin_arm64"),
        ("macos", "x86_64", _) => Some("darwin_amd64"),
        ("linux", "aarch64", false) => Some("linux_arm64"),
        ("linux", "x86_64", false) => Some("linux_amd64"),
        ("linux", "aarch64", true) => Some("linux_arm64_musl"),
        ("linux", "x86_64", true) => Some("linux_amd64_musl"),
        _ => None,
    }
}

fn latest_http_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(LATEST_CONNECT_TIMEOUT)
        .timeout(LATEST_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent(format!("SwarmHub/{}", crate::update::VERSION))
        .build()
        .ok()
}

async fn read_capped_text(mut response: reqwest::Response) -> Option<String> {
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if bytes.len().saturating_add(chunk.len()) > MAX_LATEST_BODY_BYTES {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return None,
        }
    }
    String::from_utf8(bytes).ok()
}

#[derive(Deserialize)]
struct VersionField {
    version: String,
}

pub(super) fn parse_latest_payload(id: &str, body: &str) -> Option<String> {
    match id {
        "claude" => parse_version_output(body, "claude"),
        "codex" => {
            let parsed: VersionField = serde_json::from_str(body).ok()?;
            parse_version_output(&parsed.version, "codex")
        }
        "antigravity" => {
            let parsed: VersionField = serde_json::from_str(body).ok()?;
            parse_version_output(&parsed.version, "antigravity")
        }
        _ => None,
    }
}

async fn fetch_latest_remote(client: &reqwest::Client, id: &str) -> Option<String> {
    if offline_mode() {
        return None;
    }
    let url = match id {
        "claude" => CLAUDE_LATEST_URL.to_owned(),
        "codex" => CODEX_LATEST_URL.to_owned(),
        "antigravity" => {
            let platform = antigravity_manifest_platform(
                std::env::consts::OS,
                std::env::consts::ARCH,
                cfg!(target_env = "musl"),
            )?;
            format!("{ANTIGRAVITY_MANIFEST_BASE}/{platform}.json")
        }
        _ => return None,
    };
    let response = client.get(&url).send().await.ok()?;
    let body = read_capped_text(response).await?;
    parse_latest_payload(id, &body)
}

async fn get_latest_versions_with<F, Fut>(
    cache: &AsyncMutex<LatestVersionCache>,
    ids: &[&str],
    refresh: bool,
    now: Instant,
    fetcher: F,
) -> HashMap<String, Option<String>>
where
    F: Fn(&'static str) -> Fut + Sync,
    Fut: std::future::Future<Output = Option<String>>,
{
    let mut resolved: HashMap<String, Option<String>> = HashMap::new();
    let mut missing: Vec<&'static str> = Vec::new();
    {
        let guard = cache.lock().await;
        for id in ids {
            let Some(&static_id) = UPDATABLE_AIS.iter().find(|&&allowed| allowed == *id) else {
                continue;
            };
            if !refresh && let Some(cached) = guard.fresh_value(static_id, now) {
                resolved.insert(static_id.to_owned(), cached);
            } else {
                missing.push(static_id);
            }
        }
    }
    if missing.is_empty() {
        return resolved;
    }
    // Run fetches concurrently for the (at most 3) allowlisted CLIs.
    let f_antigravity = async {
        if missing.contains(&"antigravity") {
            Some(("antigravity", fetcher("antigravity").await))
        } else {
            None
        }
    };
    let f_codex = async {
        if missing.contains(&"codex") {
            Some(("codex", fetcher("codex").await))
        } else {
            None
        }
    };
    let f_claude = async {
        if missing.contains(&"claude") {
            Some(("claude", fetcher("claude").await))
        } else {
            None
        }
    };
    let (r_agy, r_codex, r_claude) = tokio::join!(f_antigravity, f_codex, f_claude);
    let fetched_at = Instant::now();
    let mut guard = cache.lock().await;
    for item in [r_agy, r_codex, r_claude].into_iter().flatten() {
        let (id, version) = item;
        guard.record(id, version.clone(), fetched_at);
        resolved.insert(id.to_owned(), version);
    }
    resolved
}

/// Enrich a `/api/ais` inventory JSON payload with `latest_version` and `update_available`.
/// Runs non-blocking with bounded timeout and degrades gracefully when offline.
pub(super) async fn enrich_inventory(inventory: &mut Value, refresh: bool) {
    let installed_updatable: Vec<&'static str> = inventory["programs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|program| {
            if program["installed"].as_bool() != Some(true) {
                return None;
            }
            let id = program["id"].as_str()?;
            UPDATABLE_AIS.iter().copied().find(|&allowed| allowed == id)
        })
        .collect();

    if installed_updatable.is_empty() {
        return;
    }

    let client = latest_http_client();
    let latest_map = get_latest_versions_with(
        &LATEST_CACHE,
        &installed_updatable,
        refresh,
        Instant::now(),
        |id| {
            let client = client.clone();
            async move {
                let client = client?;
                fetch_latest_remote(&client, id).await
            }
        },
    )
    .await;

    if let Some(programs) = inventory["programs"].as_array_mut() {
        for program in programs {
            let Some(id) = program["id"].as_str().map(str::to_owned) else {
                continue;
            };
            if !is_updatable_ai(&id) || program["installed"].as_bool() != Some(true) {
                continue;
            }
            let latest = latest_map.get(&id).and_then(|v| v.clone());
            let installed = program["installed_version"].as_str();
            let update_available = is_update_available(installed, latest.as_deref(), &id);
            program["latest_version"] = match latest {
                Some(ref v) => Value::String(v.clone()),
                None => Value::Null,
            };
            program["update_available"] = Value::Bool(update_available);
        }
    }
}

// MARK: Safe CLI update execution

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UpdateReceipt {
    pub(super) id: String,
    pub(super) previous_version: Option<String>,
    pub(super) installed_version: Option<String>,
    pub(super) updated: bool,
    pub(super) message: String,
}

impl UpdateReceipt {
    pub(super) fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "previous_version": self.previous_version,
            "installed_version": self.installed_version,
            "updated": self.updated,
            "message": self.message,
        })
    }
}

/// Exact non-interactive update command (`program`, `args`) for an allowlisted AI CLI.
///
/// Verified against the real installed CLIs (`--help` / `update --help`):
/// - `antigravity` (`agy`): `agy update` (`agy update --help` -> `Usage of update:`).
/// - `codex` (`codex`): `codex update` (`codex update --help` -> `Update Codex to the latest version`;
///   the `codex` entrypoint sets `CODEX_MANAGED_BY_*` and natively dispatches to npm, bun, pnpm,
///   vite+, Homebrew, or the standalone updater as appropriate).
/// - `claude` (`claude`): `claude update` (`claude update --help` -> `Check for updates and install
///   if available`, updating both native and package-manager installs).
///
/// All commands run via `run_program` with zero shell and `stdin` bound to `/dev/null`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UpdateCommand {
    pub(super) program: PathBuf,
    pub(super) args: Vec<String>,
}

impl UpdateCommand {
    fn display_command(&self, fallback_bin: &str) -> String {
        let bin = self
            .program
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(fallback_bin);
        if self.args.is_empty() {
            bin.to_owned()
        } else {
            format!("{bin} {}", self.args.join(" "))
        }
    }
}

pub(super) fn update_command_for(id: &str, executable: &Path) -> Option<UpdateCommand> {
    match id {
        "antigravity" | "codex" | "claude" => Some(UpdateCommand {
            program: executable.to_path_buf(),
            args: words(&["update"]),
        }),
        _ => None,
    }
}

struct InstalledCacheInvalidator<'a>(&'a str);

impl Drop for InstalledCacheInvalidator<'_> {
    fn drop(&mut self) {
        invalidate_installed_cache(self.0);
    }
}

/// Update one allowlisted AI CLI (`antigravity`, `codex`, `claude`) in-place via its verified
/// non-interactive update command. Never invokes a shell, never injects paid API keys, preserves
/// `BROWSER=/usr/bin/true` and `AGY_RAW=1`, and never kills or restarts active bot sessions.
pub(super) fn update_cli_at(
    places: &Places,
    id: &str,
    folders: &[PathBuf],
) -> Result<UpdateReceipt, Stop> {
    reject_non_updatable(id)?;
    let program = ai_program(id)?;
    let _operation = lock_ai(places, program)?;
    update_cli_locked(places, program, folders, UPDATE_TIMEOUT)
}

fn update_cli_locked(
    places: &Places,
    program: &Program,
    folders: &[PathBuf],
    timeout: Duration,
) -> Result<UpdateReceipt, Stop> {
    let executable = ai_path(places, program, folders).ok_or_else(|| {
        Stop::new(
            "not_installed",
            format!("{} is not installed yet. {}", program.full, program.how),
        )
    })?;
    let command = update_command_for(program.id, &executable).ok_or_else(|| {
        Stop::new(
            "unsupported_update",
            "Automatic CLI updates are only supported for Antigravity CLI, Codex, and Claude Code.",
        )
    })?;
    let previous_version = probe_version_direct(program.id, &executable, folders).ok_or_else(|| {
        Stop::new(
            "unusable_ai",
            format!(
                "{} could not report a supported version before updating. {}",
                program.full, program.how
            ),
        )
    })?;

    // Unconditionally invalidate the installed-version cache on every exit path (success,
    // non-zero exit, spawn failure, timeout, or post-update probe failure) so partially modified
    // binaries never remain stale in cache.
    let _invalidate = InstalledCacheInvalidator(program.id);

    let path = joined(folders);
    let env = cli_env(&path);
    let manual_cmd = command.display_command(program.bin);
    let ran = match run_program(&command.program, &command.args, &env, timeout) {
        Ok(ran) => ran,
        Err(Trouble::Slow(_)) => {
            return Err(Stop::new(
                "ai_update_timeout",
                format!(
                    "Updating {} timed out. Active bot sessions were not affected. Try again later or run `{manual_cmd}` on the host.",
                    program.full
                ),
            ));
        }
        Err(_) => {
            return Err(Stop::new(
                "ai_update",
                format!(
                    "Could not start `{}` to update {}. Active bot sessions were not affected.",
                    program.bin, program.full
                ),
            ));
        }
    };

    if !ran.ok {
        let detail = summarize_command_error(&ran.err, &ran.out);
        let suffix = if detail.is_empty() {
            format!("Try running `{manual_cmd}` on the host.")
        } else {
            detail
        };
        return Err(Stop::new(
            "ai_update",
            format!(
                "Could not update {}: {suffix} Active bot sessions were not affected.",
                program.full
            ),
        ));
    }

    let updated_executable = ai_path(places, program, folders).unwrap_or(executable);
    let installed_version = probe_version_direct(program.id, &updated_executable, folders)
        .ok_or_else(|| {
            Stop::new(
                "ai_update",
                format!(
                    "{} finished updating, but could not report a supported version afterward.",
                    program.full
                ),
            )
        })?;

    let updated = installed_version != previous_version;
    let message = if updated {
        format!(
            "Updated {} from {} to {}. Active bot sessions were not interrupted.",
            program.full, previous_version, installed_version
        )
    } else {
        format!("{} is already up to date ({}).", program.full, installed_version)
    };

    Ok(UpdateReceipt {
        id: program.id.to_owned(),
        previous_version: Some(previous_version),
        installed_version: Some(installed_version),
        updated,
        message,
    })
}

/// Strip ANSI escape sequences and pick a concise, readable error summary.
fn summarize_command_error(stderr: &str, stdout: &str) -> String {
    let pick = |raw: &str| -> Option<String> {
        let cleaned = strip_ansi(raw);
        let lines: Vec<&str> = cleaned
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        if lines.is_empty() {
            return None;
        }
        let joined = lines
            .into_iter()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" ");
        let truncated: String = joined.chars().take(280).collect();
        Some(truncated)
    };
    pick(stderr).or_else(|| pick(stdout)).unwrap_or_default()
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    #[test]
    fn parses_cli_version_outputs_for_agy_codex_claude_and_opencode() {
        assert_eq!(parse_version_output("1.6.1\n", "antigravity").as_deref(), Some("1.6.1"));
        assert_eq!(
            parse_version_output("1.5.25-4542227695927296\n", "antigravity").as_deref(),
            Some("1.5.25")
        );
        assert_eq!(
            parse_version_output("antigravity v1.6.2\n", "antigravity").as_deref(),
            Some("1.6.2")
        );
        assert_eq!(
            parse_version_output("codex-cli 0.177.3\n", "codex").as_deref(),
            Some("0.177.3")
        );
        assert_eq!(
            parse_version_output("codex 0.179.0-beta.1\n", "codex").as_deref(),
            Some("0.179.0-beta.1")
        );
        assert_eq!(
            parse_version_output("2.1.239 (Claude Code)\n", "claude").as_deref(),
            Some("2.1.239")
        );
        assert_eq!(
            parse_version_output("\u{1b}[32m2.1.353\u{1b}[0m (Claude Code)\n", "claude").as_deref(),
            Some("2.1.353")
        );
        assert_eq!(parse_version_output("opencode 2.3.0\n", "opencode").as_deref(), Some("2.3.0"));
        assert_eq!(
            parse_version_output("opencode 2.3.0+build.1\n", "opencode").as_deref(),
            Some("2.3.0")
        );
        assert_eq!(parse_version_output("opencode 2.3.0-alpha.1\n", "opencode"), None);
        assert_eq!(parse_version_output("opencode 2.2.9\n", "opencode"), None);
        assert_eq!(
            parse_version_output("1.2.3-dev_1\n", "antigravity").as_deref(),
            Some("1.2.3-dev_1")
        );
        assert_eq!(
            parse_version_output("codex-cli 1.2.3-dev_1\n", "codex").as_deref(),
            Some("1.2.3-dev_1")
        );
        assert_eq!(
            parse_version_output("1.2.3-dev_1 (Claude Code)\n", "claude").as_deref(),
            Some("1.2.3-dev_1")
        );
        assert!(is_update_available(
            Some("1.2.3-dev_1"),
            Some("1.2.3"),
            "codex"
        ));
        assert!(is_update_available(
            Some("1.2.3-dev_1"),
            Some("1.2.3"),
            "antigravity"
        ));
        assert_eq!(parse_version_output("not a version", "claude"), None);
        assert_eq!(parse_version_output("", "codex"), None);
    }

    #[test]
    fn update_command_resolves_verified_argv_for_each_allowlisted_cli() {
        let agy = Path::new("/Users/example/.local/bin/agy");
        let codex = Path::new("/Users/example/.local/bin/codex");
        let claude = Path::new("/Users/example/.local/bin/claude");

        assert_eq!(
            update_command_for("antigravity", agy),
            Some(UpdateCommand {
                program: agy.to_path_buf(),
                args: words(&["update"]),
            })
        );
        assert_eq!(
            update_command_for("codex", codex),
            Some(UpdateCommand {
                program: codex.to_path_buf(),
                args: words(&["update"]),
            })
        );
        assert_eq!(
            update_command_for("claude", claude),
            Some(UpdateCommand {
                program: claude.to_path_buf(),
                args: words(&["update"]),
            })
        );
        for rejected in ["opencode", "gemini", "", "bash"] {
            assert_eq!(update_command_for(rejected, Path::new("/bin/true")), None);
        }
    }

    #[test]
    fn parses_latest_payloads_for_each_provider() {
        assert_eq!(
            parse_latest_payload("claude", "2.1.353\n").as_deref(),
            Some("2.1.353")
        );
        assert_eq!(
            parse_latest_payload("codex", r#"{"name":"@openai/codex","version":"0.179.0"}"#)
                .as_deref(),
            Some("0.179.0")
        );
        assert_eq!(
            parse_latest_payload(
                "antigravity",
                r#"{"version":"1.6.1","url":"https://example.com/a.tar.gz","sha512":"abc"}"#
            )
            .as_deref(),
            Some("1.6.1")
        );
        assert_eq!(parse_latest_payload("codex", "not json"), None);
        assert_eq!(parse_latest_payload("opencode", r#"{"version":"2.3.2"}"#), None);
    }

    #[test]
    fn compares_semvers_accurately_for_update_available() {
        assert!(is_update_available(Some("1.5.25"), Some("1.6.1"), "antigravity"));
        assert!(!is_update_available(Some("1.6.1"), Some("1.6.1"), "antigravity"));
        assert!(!is_update_available(
            Some("1.6.1-5833254750781440"),
            Some("1.6.1"),
            "antigravity"
        ));
        assert!(!is_update_available(Some("1.7.0"), Some("1.6.1"), "antigravity"));

        assert!(is_update_available(Some("0.9.0"), Some("0.10.0"), "codex"));
        assert!(is_update_available(Some("0.177.3"), Some("0.179.0"), "codex"));
        assert!(is_update_available(Some("0.179.0-beta.1"), Some("0.179.0"), "codex"));
        assert!(is_update_available(
            Some("0.179.0-beta.2"),
            Some("0.179.0-beta.10"),
            "codex"
        ));
        assert!(!is_update_available(Some("0.179.0"), Some("0.179.0-beta.1"), "codex"));

        assert!(is_update_available(Some("2.1.239"), Some("2.1.353"), "claude"));
        assert!(!is_update_available(Some("2.1.353"), Some("2.1.239"), "claude"));
        assert!(!is_update_available(Some("2.1.239"), None, "claude"));
        assert!(!is_update_available(None, Some("2.1.353"), "claude"));
    }

    #[test]
    fn strict_allowlist_rejects_non_updatable_and_malicious_ids() {
        for allowed in ["antigravity", "codex", "claude"] {
            assert!(is_updatable_ai(allowed));
            assert!(reject_non_updatable(allowed).is_ok());
        }
        for rejected in [
            "opencode",
            "gemini",
            "",
            "agy",
            "claude; rm -rf /",
            "../codex",
            "CLAUDE",
            "bash",
        ] {
            assert!(!is_updatable_ai(rejected));
            assert_eq!(reject_non_updatable(rejected).unwrap_err().kind, "unsupported_update");
        }
    }

    #[test]
    fn installed_version_cache_avoids_spawning_on_poll_and_honors_refresh_and_file_change() {
        let scratch = tempfile::tempdir().unwrap();
        let bin = scratch.path().join("codex");
        fs::write(&bin, "#!/bin/sh\necho codex-cli 0.177.3\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

        let cache = Mutex::new(InstalledVersionCache::default());
        let calls = AtomicUsize::new(0);
        let now = Instant::now();

        assert_eq!(
            probe_with_cache(&cache, "codex", &bin, true, now, Duration::from_secs(60), || {
                // Mutex must be dropped before running the blocking subprocess probe.
                assert!(cache.try_lock().is_ok());
                calls.fetch_add(1, AtomicOrdering::SeqCst);
                Some("0.177.3".to_owned())
            })
            .as_deref(),
            Some("0.177.3")
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);

        // Second poll within TTL hits cache without calling probe.
        assert_eq!(
            probe_with_cache(
                &cache,
                "codex",
                &bin,
                true,
                now + Duration::from_secs(10),
                Duration::from_secs(60),
                || {
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    Some("0.999.0".to_owned())
                }
            )
            .as_deref(),
            Some("0.177.3")
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);

        // Explicit refresh bypasses cache and updates the cached value cleanly.
        assert_eq!(
            probe_with_cache(
                &cache,
                "codex",
                &bin,
                false,
                now + Duration::from_secs(15),
                Duration::from_secs(60),
                || {
                    assert!(cache.try_lock().is_ok());
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    Some("0.178.0".to_owned())
                }
            )
            .as_deref(),
            Some("0.178.0")
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);

        // Subsequent cached poll keeps the refreshed value (no stale revert on shim executables).
        assert_eq!(
            probe_with_cache(
                &cache,
                "codex",
                &bin,
                true,
                now + Duration::from_secs(16),
                Duration::from_secs(60),
                || {
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    Some("0.999.0".to_owned())
                }
            )
            .as_deref(),
            Some("0.178.0")
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);

        // Invalidation occurring while a probe is in flight prevents storing the stale result.
        assert_eq!(
            probe_with_cache(
                &cache,
                "codex",
                &bin,
                false,
                now + Duration::from_secs(17),
                Duration::from_secs(60),
                || {
                    cache.lock().unwrap().invalidate("codex");
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    Some("0.178.0".to_owned())
                }
            )
            .as_deref(),
            Some("0.178.0")
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(
            probe_with_cache(
                &cache,
                "codex",
                &bin,
                true,
                now + Duration::from_secs(18),
                Duration::from_secs(60),
                || {
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    Some("0.178.5".to_owned())
                }
            )
            .as_deref(),
            Some("0.178.5")
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 4);

        // Changing the binary file invalidates the cached stamp even within TTL.
        fs::write(&bin, "#!/bin/sh\n# updated binary\necho codex-cli 0.179.0\n").unwrap();
        assert_eq!(
            probe_with_cache(
                &cache,
                "codex",
                &bin,
                true,
                now + Duration::from_secs(20),
                Duration::from_secs(60),
                || {
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    Some("0.179.0".to_owned())
                }
            )
            .as_deref(),
            Some("0.179.0")
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 5);

        // TTL expiry re-probes.
        assert_eq!(
            probe_with_cache(
                &cache,
                "codex",
                &bin,
                true,
                now + Duration::from_secs(120),
                Duration::from_secs(60),
                || {
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    Some("0.180.0".to_owned())
                }
            )
            .as_deref(),
            Some("0.180.0")
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 6);
    }

    #[tokio::test]
    async fn latest_version_cache_handles_hits_refresh_and_offline_degradation() {
        let cache = AsyncMutex::new(LatestVersionCache::default());
        let calls = AtomicUsize::new(0);
        let t0 = Instant::now();

        let first = get_latest_versions_with(&cache, &["antigravity", "codex", "claude"], false, t0, |id| {
            calls.fetch_add(1, AtomicOrdering::SeqCst);
            async move {
                match id {
                    "antigravity" => Some("1.6.1".to_owned()),
                    "codex" => Some("0.179.0".to_owned()),
                    // Simulate claude endpoint offline.
                    "claude" => None,
                    _ => None,
                }
            }
        })
        .await;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(first.get("antigravity").and_then(|v| v.as_deref()), Some("1.6.1"));
        assert_eq!(first.get("codex").and_then(|v| v.as_deref()), Some("0.179.0"));
        assert_eq!(first.get("claude").and_then(|v| v.as_deref()), None);

        // Subsequent poll within offline backoff TTL should not hit network at all.
        let second = get_latest_versions_with(
            &cache,
            &["antigravity", "codex", "claude"],
            false,
            t0 + Duration::from_secs(30),
            |_| {
                calls.fetch_add(1, AtomicOrdering::SeqCst);
                async { Some("9.9.9".to_owned()) }
            },
        )
        .await;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(second.get("claude").and_then(|v| v.as_deref()), None);

        // Explicit refresh bypasses cache and picks up newly online claude version.
        let refreshed = get_latest_versions_with(
            &cache,
            &["claude"],
            true,
            t0 + Duration::from_secs(40),
            |_| {
                calls.fetch_add(1, AtomicOrdering::SeqCst);
                async { Some("2.1.353".to_owned()) }
            },
        )
        .await;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 4);
        assert_eq!(refreshed.get("claude").and_then(|v| v.as_deref()), Some("2.1.353"));
    }

    #[test]
    fn update_cli_runs_with_oauth_guards_and_refreshes_version_without_shell() {
        let scratch = tempfile::tempdir().unwrap();
        let places = Places {
            home: scratch.path().join("home"),
            exe: scratch.path().join("swarmhub-herdr"),
            token: scratch.path().join("token"),
            templates: scratch.path().join("templates"),
            data: scratch.path().join("data"),
            agents: scratch.path().join("agents"),
        };
        let bin_dir = places.home.join(".local/bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let state_file = scratch.path().join("agy-version");
        let env_log = scratch.path().join("agy-env");
        fs::write(&state_file, "1.5.25\n").unwrap();

        let agy = bin_dir.join("agy");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then\n\
               /bin/cat \"{}\"\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"update\" ]; then\n\
               printf 'BROWSER=%s\\nAGY_RAW=%s\\nTOKEN=%s\\n' \"$BROWSER\" \"$AGY_RAW\" \"${{SWARMHUB_ACCESS_TOKEN:-}}\" > \"{}\"\n\
               printf '1.6.1\\n' > \"{}\"\n\
               exit 0\n\
             fi\n\
             exit 1\n",
            state_file.display(),
            env_log.display(),
            state_file.display(),
        );
        fs::write(&agy, script).unwrap();
        fs::set_permissions(&agy, fs::Permissions::from_mode(0o755)).unwrap();

        let folders = [bin_dir];
        let receipt = update_cli_at(&places, "antigravity", &folders).unwrap();
        assert_eq!(receipt.id, "antigravity");
        assert_eq!(receipt.previous_version.as_deref(), Some("1.5.25"));
        assert_eq!(receipt.installed_version.as_deref(), Some("1.6.1"));
        assert!(receipt.updated);
        assert!(receipt.message.contains("1.5.25"));
        assert!(receipt.message.contains("1.6.1"));
        assert!(receipt.message.contains("Active bot sessions were not interrupted"));

        let recorded_env = fs::read_to_string(&env_log).unwrap();
        assert!(recorded_env.contains("BROWSER=/usr/bin/true"), "{recorded_env}");
        assert!(recorded_env.contains("AGY_RAW=1"), "{recorded_env}");
        assert!(recorded_env.contains("TOKEN=\n"), "{recorded_env}");

        // Second update when already up to date reports updated=false cleanly.
        let second = update_cli_at(&places, "antigravity", &folders).unwrap();
        assert!(!second.updated);
        assert!(second.message.contains("already up to date"));
    }

    #[test]
    fn update_cli_reports_actionable_error_and_rejects_disallowed_tools() {
        let scratch = tempfile::tempdir().unwrap();
        let places = Places {
            home: scratch.path().join("home"),
            exe: scratch.path().join("swarmhub-herdr"),
            token: scratch.path().join("token"),
            templates: scratch.path().join("templates"),
            data: scratch.path().join("data"),
            agents: scratch.path().join("agents"),
        };
        let bin_dir = scratch.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let codex = bin_dir.join("codex");
        fs::write(
            &codex,
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then echo 'codex-cli 0.177.3'; exit 0; fi\n\
             echo 'permission denied updating /usr/local/bin/codex' >&2\n\
             exit 1\n",
        )
        .unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();

        let err = update_cli_at(&places, "codex", &[bin_dir.clone()]).unwrap_err();
        assert_eq!(err.kind, "ai_update");
        assert!(err.message.contains("permission denied"));
        assert!(err.message.contains("Active bot sessions were not affected"));

        let rejected = update_cli_at(&places, "opencode", &[bin_dir]).unwrap_err();
        assert_eq!(rejected.kind, "unsupported_update");
    }

    #[test]
    fn update_cli_invalidates_installed_cache_on_error_and_timeout() {
        let scratch = tempfile::tempdir().unwrap();
        let places = Places {
            home: scratch.path().join("home"),
            exe: scratch.path().join("swarmhub-herdr"),
            token: scratch.path().join("token"),
            templates: scratch.path().join("templates"),
            data: scratch.path().join("data"),
            agents: scratch.path().join("agents"),
        };
        let bin_dir = scratch.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let version_file = scratch.path().join("codex-version");
        let mode_file = scratch.path().join("codex-mode");
        fs::write(&version_file, "codex-cli 0.177.3\n").unwrap();
        fs::write(&mode_file, "fail\n").unwrap();

        let codex = bin_dir.join("codex");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then /bin/cat \"{}\"; exit 0; fi\n\
             mode=$(/bin/cat \"{}\")\n\
             if [ \"$mode\" = \"fail\" ]; then\n\
               printf 'codex-cli 0.178.0\\n' > \"{}\"\n\
               echo 'partial update failed' >&2\n\
               exit 1\n\
             fi\n\
             printf 'codex-cli 0.179.0\\n' > \"{}\"\n\
             /bin/sleep 5\n",
            version_file.display(),
            mode_file.display(),
            version_file.display(),
            version_file.display(),
        );
        fs::write(&codex, script).unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();

        let program = ai_program("codex").unwrap();
        let folders = [bin_dir];

        // Prime cache with 0.177.3.
        assert_eq!(
            probe_installed_version(program, &codex, &folders, true).as_deref(),
            Some("0.177.3")
        );

        // Failing update mutates reported version without changing shim FileStamp;
        // cache must be invalidated so the next cached probe sees 0.178.0.
        let err = update_cli_locked(&places, program, &folders, Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.kind, "ai_update");
        assert_eq!(
            probe_installed_version(program, &codex, &folders, true).as_deref(),
            Some("0.178.0")
        );

        // Timing-out update also invalidates the cache.
        fs::write(&mode_file, "timeout\n").unwrap();
        let timeout_err =
            update_cli_locked(&places, program, &folders, Duration::from_millis(150)).unwrap_err();
        assert_eq!(timeout_err.kind, "ai_update_timeout");
        assert_eq!(
            probe_installed_version(program, &codex, &folders, true).as_deref(),
            Some("0.179.0")
        );
    }

    #[test]
    fn cli_env_does_not_disable_explicit_claude_updater() {
        let env = cli_env("/usr/bin:/bin");
        assert!(!env.iter().any(|(k, _)| *k == "DISABLE_AUTOUPDATER"));
        assert!(env.iter().any(|(k, v)| *k == "AGY_RAW" && *v == "1"));
        assert!(
            env.iter()
                .any(|(k, v)| *k == "BROWSER" && *v == "/usr/bin/true")
        );
    }
}
