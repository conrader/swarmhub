use crate::runtimes::{CodexEffort, EffortOptions, ModelAgent};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(25);
const MAX_FRAME: usize = 256 * 1024;
const MAX_OUTPUT: usize = 2 * 1024 * 1024;
const MAX_FRAMES: usize = 256;
const PAGE_SIZE: usize = 64;
const MAX_PAGES: usize = 8;

#[derive(Deserialize, Serialize)]
pub(crate) struct Catalog {
    pub ids: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub efforts: BTreeMap<String, EffortOptions>,
    pub truncated: bool,
}

#[derive(Deserialize)]
struct Page {
    data: Vec<Row>,
    #[serde(rename = "nextCursor")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct Row {
    // `model` is the CLI selection value; `id` and displayName may be aliases.
    model: String,
    hidden: bool,
    #[serde(rename = "isDefault", default)]
    is_default: Value,
    #[serde(rename = "supportedReasoningEfforts", default)]
    supported: Value,
    #[serde(rename = "defaultReasoningEffort", default)]
    default_effort: Value,
}

impl Row {
    fn effort_options(&self) -> EffortOptions {
        // Ignore malformed optional metadata without losing the model list from an older CLI.
        let token = |value: &Value| CodexEffort::try_from(value.as_str()?.to_owned()).ok();
        let mut supported_efforts = Vec::new();
        for entry in self.supported.as_array().into_iter().flatten() {
            if let Some(level) = token(entry.get("reasoningEffort").unwrap_or(entry))
                && !supported_efforts.contains(&level)
            {
                supported_efforts.push(level);
            }
        }
        let default_effort = token(&self.default_effort)
            .filter(|level| supported_efforts.is_empty() || supported_efforts.contains(level));
        EffortOptions { supported_efforts, default_effort }
    }
}

pub(super) struct AppServer {
    process: Child,
    input: Option<ChildStdin>,
    output: ChildStdout,
    pending: Vec<u8>,
    frame_limit: usize,
    output_limit: usize,
    total: usize,
    frames: usize,
    deadline: Instant,
}

fn protocol() -> io::Error {
    io::Error::other("Codex's app server did not return its model catalog.")
}

impl AppServer {
    pub(super) fn start(command: Command) -> io::Result<Self> {
        Self::start_with_timeout(command, TIMEOUT)
    }

    pub(super) fn start_with_timeout(mut command: Command, timeout: Duration) -> io::Result<Self> {
        let deadline = Instant::now() + timeout;
        let mut process = command
            .args([
                "app-server",
                "--listen",
                "stdio://",
                "-c",
                "analytics.enabled=false",
                "-c",
                "check_for_update_on_startup=false",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| protocol())?;
        let mut server = Self {
            input: process.stdin.take(),
            output: process.stdout.take().ok_or_else(protocol)?,
            process,
            pending: Vec::new(),
            frame_limit: MAX_FRAME,
            output_limit: MAX_OUTPUT,
            total: 0,
            frames: 0,
            deadline,
        };
        nonblocking(server.input.as_mut().ok_or_else(protocol)?.as_raw_fd())?;
        Ok(server)
    }

    pub(super) fn send(&mut self, message: Value) -> io::Result<()> {
        let mut wire = serde_json::to_vec(&message).map_err(|_| protocol())?;
        wire.push(b'\n');
        let input = self.input.as_mut().ok_or_else(protocol)?;
        let mut remaining = wire.as_slice();
        while !remaining.is_empty() {
            wait(input.as_raw_fd(), libc::POLLOUT, self.deadline)?;
            match input.write(remaining) {
                Ok(count) if count > 0 => remaining = &remaining[count..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                _ => return Err(protocol()),
            }
        }
        Ok(())
    }

    fn read(&mut self) -> io::Result<Value> {
        let mut scanned = 0;
        loop {
            if let Some(offset) = self.pending[scanned..].iter().position(|byte| *byte == b'\n') {
                let end = scanned + offset;
                self.frames += 1;
                if end >= self.frame_limit || self.frames > MAX_FRAMES {
                    return Err(protocol());
                }
                let value = serde_json::from_slice(&self.pending[..end]).map_err(|_| protocol())?;
                self.pending.drain(..=end);
                return Ok(value);
            }
            scanned = self.pending.len();
            if scanned >= self.frame_limit {
                return Err(protocol());
            }
            wait(self.output.as_raw_fd(), libc::POLLIN, self.deadline)?;
            let mut buffer = [0; 8192];
            let count = self.output.read(&mut buffer).map_err(|_| protocol())?;
            self.total += count;
            if count == 0 || self.total > self.output_limit {
                return Err(protocol());
            }
            self.pending.extend_from_slice(&buffer[..count]);
        }
    }

    pub(super) fn saved_thread(&mut self, id: &str) -> io::Result<Value> {
        // A saved turn can include megabytes of tool output. Bound each read independently.
        self.frame_limit = 32 * 1024 * 1024;
        self.output_limit = self.frame_limit + MAX_FRAME;
        self.frames = 0;
        self.total = 0;
        self.deadline = Instant::now() + TIMEOUT;
        self.send(json!({"id":2,"method":"thread/read","params":{"threadId":id,"includeTurns":true}}))?;
        let mut reply: Value = self.result(2)?;
        Ok(reply["thread"].take())
    }

    pub(super) fn result<T: DeserializeOwned>(&mut self, id: u64) -> io::Result<T> {
        loop {
            let mut frame = self.read()?;
            if frame.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if frame.get("error").is_some() || frame.get("result").is_none() {
                return Err(protocol());
            }
            return serde_json::from_value(frame["result"].take()).map_err(|_| protocol());
        }
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        drop(self.input.take());
        // Stdio EOF is the normal shutdown; SIGTERM also lets the packaged
        // Node launcher forward shutdown to its native child.
        if self.process.try_wait().ok().flatten().is_none() {
            if let Ok(pid) = libc::pid_t::try_from(self.process.id()) {
                // The unreaped child cannot have had its PID reused.
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
            for _ in 0..10 {
                if self.process.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = self.process.kill();
        }
        let _ = self.process.wait();
    }
}

fn wait(fd: libc::c_int, events: libc::c_short, deadline: Instant) -> io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(protocol());
        }
        let mut descriptor = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // poll borrows the one live pipe descriptor. Its timeout is bounded.
        let outcome = unsafe {
            libc::poll(
                &mut descriptor,
                1,
                remaining.as_millis().max(1) as libc::c_int,
            )
        };
        if outcome > 0 {
            if descriptor.revents & events != 0 {
                return Ok(());
            }
            return Err(protocol());
        }
        if outcome < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(protocol());
    }
}

fn nonblocking(fd: libc::c_int) -> io::Result<()> {
    // The child pipe is owned by the caller for the duration of both calls.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(protocol());
    }
    Ok(())
}

pub(super) fn initialized(command: Command) -> io::Result<AppServer> {
    initialized_with_timeout(command, TIMEOUT)
}

pub(super) fn initialized_with_timeout(command: Command, timeout: Duration) -> io::Result<AppServer> {
    let mut server = AppServer::start_with_timeout(command, timeout)?;
    server.send(json!({"id":1,"method":"initialize","params":{"clientInfo":{
        "name":"swarmhub-herdr","version":env!("CARGO_PKG_VERSION")
    }}}))?;
    let _: serde::de::IgnoredAny = server.result(1)?;
    server.send(json!({"method":"initialized"}))?;
    Ok(server)
}

pub(super) fn account(command: Command) -> io::Result<crate::runtime_account::Account> {
    let mut server = initialized(command)?;
    server.send(json!({"id":2,"method":"account/read","params":{"refreshToken":false}}))?;
    let result: Value = server.result(2)?;
    Ok(crate::runtime_account::Account::codex(&result))
}

/// Read only model preferences in the probe's account. Never report TOML errors
/// (they may include credentials) or add a configured ID to the public list.
fn configured_model(home: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Config {
        model: Option<String>,
        profile: Option<String>,
        #[serde(default)]
        profiles: BTreeMap<String, Profile>,
    }
    #[derive(Deserialize)]
    struct Profile {
        model: Option<String>,
    }

    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(home.join("config.toml"))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_OUTPUT as u64 + 1).read_to_string(&mut text).ok()?;
    if text.len() > MAX_OUTPUT {
        return None;
    }
    let mut config: Config = toml::from_str(&text).ok()?;
    config.profile
        .and_then(|name| config.profiles.remove(&name)?.model)
        .or(config.model)
}

pub(super) fn discover(command: Command, home: Option<&Path>) -> io::Result<Catalog> {
    let mut server = initialized(command)?;
    let mut ids = Vec::new();
    let mut default_index = None;
    let mut truncated = true;
    let mut efforts = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut cursors = BTreeSet::new();
    let mut cursor: Option<String> = None;
    for page in 0..MAX_PAGES {
        let id = page as u64 + 2;
        server.send(json!({"id":id,"method":"model/list","params":{
            "includeHidden":false,"limit":PAGE_SIZE,"cursor":cursor
        }}))?;
        let page: Page = server.result(id)?;
        if page.data.len() > PAGE_SIZE {
            return Err(protocol());
        }
        for row in page.data {
            if !row.hidden
                && ModelAgent::Codex.accepts(&row.model)
                && seen.insert(row.model.clone())
            {
                let options = row.effort_options();
                if options != EffortOptions::default() {
                    efforts.insert(row.model.clone(), options);
                }
                if row.is_default == true {
                    default_index.get_or_insert(ids.len());
                }
                ids.push(row.model);
            }
        }
        match page.next {
            None => {
                truncated = false;
                break;
            }
            Some(next)
                if !next.is_empty() && next.len() <= 1024 && cursors.insert(next.clone()) =>
            {
                cursor = Some(next)
            }
            Some(_) => return Err(protocol()),
        }
    }
    // Clients use the first discovered ID as the default. Wait for all pages,
    // then move just the selected visible row, retaining all other CLI ordering.
    let configured = home
        .and_then(configured_model)
        .and_then(|model| ids.iter().position(|id| id == &model));
    if let Some(index) = configured.or(default_index) {
        ids[..=index].rotate_right(1);
    }
    Ok(Catalog { ids, efforts, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;

    // A local stand-in for the paginated app server. Never start an installed Codex.
    fn list(home: &Path, marked: bool) -> Catalog {
        let first = json!({"id":2,"result":{"nextCursor":"more","data":[
            {"model":"hidden","hidden":true,"isDefault":true},
            {"model":"-invalid","hidden":false,"isDefault":true},
            {"model":"gpt-6.2-sol","hidden":false},
            {"model":"other","hidden":false}
        ]}});
        let second = json!({"id":3,"result":{"data":[
            {"model":"gpt-6.3-astra","hidden":false,"isDefault":marked,"defaultReasoningEffort":"high"},
            {"model":"gpt-6.2-sol","hidden":false}
        ]}});
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(format!(r#"
            read -r init
            echo '{{"id":1,"result":{{}}}}'
            read -r ready
            read -r page
            echo '{first}'
            read -r page
            echo '{second}'
        "#));
        discover(command, Some(home)).unwrap()
    }

    #[test]
    fn visible_account_preference_precedes_the_live_default_and_preserves_other_rows() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("config.toml");
        std::fs::write(&config, "model = 'gpt-6.3-astra'").unwrap();
        let catalog = list(home.path(), false);
        assert_eq!(catalog.ids, ["gpt-6.3-astra", "gpt-6.2-sol", "other"]);
        assert_eq!(catalog.efforts["gpt-6.3-astra"].default_effort.as_ref().unwrap().as_str(), "high");
        assert!(!catalog.truncated);

        std::fs::write(config, "model='gpt-6.3-astra'\nprofile='work'\n[profiles.work]\nmodel='other'").unwrap();
        assert_eq!(list(home.path(), true).ids, ["other", "gpt-6.2-sol", "gpt-6.3-astra"]);
    }

    #[test]
    fn discovery_uses_only_visible_defaults_and_keeps_legacy_order_without_one() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(list(home.path(), false).ids, ["gpt-6.2-sol", "other", "gpt-6.3-astra"]);
        for config in ["model='unlisted'", "model='hidden'", "model = ["] {
            std::fs::write(home.path().join("config.toml"), config).unwrap();
            assert_eq!(list(home.path(), true).ids, ["gpt-6.3-astra", "gpt-6.2-sol", "other"]);
        }
    }

    #[test]
    fn codex_effort_options_keep_model_order_and_safe_future_values() {
        let page: Page = serde_json::from_value(json!({"data":[
            {"model":"a","hidden":false,"defaultReasoningEffort":"medium","supportedReasoningEfforts":[
                {"reasoningEffort":"medium","description":"Balanced"},
                {"reasoningEffort":"persistent"},{"reasoningEffort":"future-v2"},
                {"reasoningEffort":"medium"},{"reasoningEffort":"bad value"}]},
            {"model":"b","hidden":false}
        ]})).unwrap();
        assert_eq!(serde_json::to_value(page.data[0].effort_options()).unwrap(), json!({
            "supported_efforts":["medium","persistent","future-v2"], "default_effort":"medium"
        }));
        assert_eq!(page.data[1].effort_options(), EffortOptions::default());
    }
}
