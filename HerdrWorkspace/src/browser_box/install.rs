//! Turning Browser Box on together with what it needs: SwarmHub's own Docker on a Mac without one (`own_docker`),
//! or the installed Docker app opened, then the browser image, then the switch. One job at a time, whose progress
//! every app sees in `install_job`; it does not depend on the request that began it.

use super::{
    own_docker::{self, Host},
    read_settings,
    runtime::{self, DockerSelection, DockerTarget, Kind, ProbeIssue, Runtime},
    setup::{self, RootfulApproval},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

// MARK: The job

#[derive(Clone, Default)]
struct Job {
    state: &'static str,
    step: &'static str,
    done: u64,
    total: u64,
    error: Option<String>,
    /// It has something to show. Turning on a box whose image is here is over in a moment and shows nothing.
    shown: bool,
    /// A person is turning Browser Box on, and not a box fetching a newer image.
    setup: bool,
}

/// This server's one job, running or last.
#[derive(Default)]
pub(crate) struct Progress(Mutex<Option<Job>>);

const RUNNING: &str = "running";
pub(super) const BUSY: &str = "Browser Box is being set up on this server. Wait until that finishes, then try again.";

impl Progress {
    /// Nothing when a job is running already: there is never a second one.
    pub(crate) fn begin(self: &Arc<Self>, setup: bool) -> Option<Run> {
        let mut job = self.0.lock().unwrap();
        if job.as_ref().is_some_and(|job| job.state == RUNNING) {
            return None;
        }
        *job = Some(Job { state: RUNNING, step: "download", setup, ..Job::default() });
        Some(Run(self.clone()))
    }

    pub(super) fn setting_up(&self) -> bool {
        self.0.lock().unwrap().as_ref().is_some_and(|job| job.state == RUNNING && job.setup)
    }

    /// Browser Box was turned off: the end of the last job says nothing any more.
    pub(super) fn forget(&self) {
        self.0.lock().unwrap().take_if(|job| job.state != RUNNING);
    }

    fn done(&self, done: u64) {
        if let Some(job) = &mut *self.0.lock().unwrap() {
            job.done = done.max(job.done).min(job.total);
        }
    }

    fn value(&self) -> Value {
        match &*self.0.lock().unwrap() {
            Some(job) if job.shown => json!({
                "state": job.state, "step": job.step, "done_bytes": job.done, "total_bytes": job.total, "error": job.error,
            }),
            _ => Value::Null,
        }
    }
}

/// The running job. Dropped without `finish`, it counts as interrupted.
pub(crate) struct Run(Arc<Progress>);

impl Run {
    fn change(&self, change: impl FnOnce(&mut Job)) {
        if let Some(job) = &mut *self.0.0.lock().unwrap() {
            change(job);
        }
    }

    pub(super) fn step(&self, step: &'static str) {
        self.change(|job| (job.step, job.shown) = (step, true));
    }

    /// Everything is here; the switch is next.
    pub(super) fn enabling(&self) {
        self.change(|job| (job.step, job.done) = ("enable", job.total));
    }

    fn total(&self, total: u64) {
        self.change(|job| job.total = total);
    }

    fn done(&self, done: u64) {
        self.0.done(done);
    }

    /// The image has to be fetched: what it adds is counted, and the returned reader of Docker's answers moves the
    /// job on as they arrive.
    pub(super) fn pull(&self, image: &str) -> runtime::Seen {
        let layers = Layers::of(image);
        let mut before = 0;
        self.change(|job| {
            before = job.done;
            job.total = job.total.max(before + layers.sizes.values().sum::<u64>());
        });
        self.step("download");
        let (progress, layers) = (self.0.clone(), Mutex::new(layers));
        Arc::new(move |bytes: &[u8]| {
            if let Some(done) = layers.lock().unwrap().read(bytes) {
                progress.done(before + done);
            }
        })
    }

    pub(super) fn finish(self, error: Option<&str>) {
        self.change(|job| {
            job.state = if error.is_some() { "failed" } else { "done" };
            job.error = error.map(str::to_owned);
            if error.is_none() {
                job.done = job.total;
            }
        });
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.change(|job| {
            if job.state == RUNNING {
                job.state = "failed";
                job.error = Some("Setting up Browser Box was interrupted. Try again.".into());
            }
        });
    }
}

// MARK: The image's size

/// Written by `browser-box/publish.sh`: the image's pin, then `ARCH DIGEST BYTES` for each of its layers.
const LAYERS: &str = include_str!("../../browser-box/IMAGE.layers");

/// How much of an image has arrived, from the messages of Docker's pull (`POST /images/create`).
#[derive(Default)]
struct Layers {
    /// By the first 12 characters of the digest, as Docker names them.
    sizes: HashMap<&'static str, u64>,
    have: HashMap<&'static str, u64>,
    line: Vec<u8>,
}

impl Layers {
    fn of(image: &str) -> Self {
        let mut lines = LAYERS.lines();
        let sizes = if lines.next() == Some(image) {
            lines
                .filter_map(|line| {
                    let mut words = line.split(' ');
                    let arch = words.next()?;
                    let id = words.next()?.strip_prefix("sha256:")?.get(..12)?;
                    (arch == own_docker::image_arch()).then_some((id, words.next()?.parse().ok()?))
                })
                .collect()
        } else {
            HashMap::new()
        };
        Layers { sizes, ..Layers::default() }
    }

    /// The bytes that are here, when these changed it. The answer's lines are JSON messages, between the lengths
    /// of HTTP chunks.
    fn read(&mut self, bytes: &[u8]) -> Option<u64> {
        const LONGEST: usize = 16 * 1024;
        let mut changed = false;
        for &byte in bytes {
            if byte != b'\n' {
                if self.line.len() < LONGEST {
                    self.line.push(byte);
                }
                continue;
            }
            let line = std::mem::take(&mut self.line);
            if line.first() != Some(&b'{') {
                continue;
            }
            let Ok(message) = serde_json::from_slice::<Value>(&line) else { continue };
            let Some((&id, &size)) = message["id"].as_str().and_then(|id| self.sizes.get_key_value(id)) else { continue };
            let have = match message["status"].as_str() {
                Some("Downloading") => message["progressDetail"]["current"].as_u64().unwrap_or(0).min(size),
                Some("Download complete" | "Verifying Checksum" | "Extracting" | "Pull complete" | "Already exists") => size,
                _ => continue,
            };
            self.have.insert(id, have);
            changed = true;
        }
        changed.then(|| self.have.values().sum())
    }
}

fn image_bytes(image: &str) -> u64 {
    Layers::of(image).sizes.values().sum()
}

// MARK: What this server needs

enum Need {
    /// Docker answers, or this server's Docker is not SwarmHub's to install or open.
    Nothing,
    /// This Docker app is installed and not running.
    Open(PathBuf),
    /// SwarmHub's own Docker, to install or only to start.
    Own(DockerSelection),
    Refused(String),
}

/// An installed Docker always wins: SwarmHub's own is for a Mac that has none, or whose workspace uses it already.
async fn need(host: &Host, data: &Path, folders: &[PathBuf], set: &super::Settings) -> Need {
    if let Some(own) = set.docker.as_ref().filter(|own| own_docker::is_own(Some(own), data)) {
        return if own_docker::awake(own) { Need::Nothing } else { Need::Own(own.clone()) };
    }
    if !host.mac || setup::needs_legacy_recovery(set) {
        return Need::Nothing;
    }
    let own = || match own_docker::selection(host, data) {
        _ if set.docker.is_some() => Need::Nothing,
        Ok(own) => host.can_own(data).map_or_else(Need::Refused, |()| Need::Own(own)),
        Err(why) => Need::Refused(host.can_own(data).err().unwrap_or(why)),
    };
    match runtime::find_kind(folders, None, set.docker.as_ref(), None).await {
        Some(Runtime { kind: Kind::Docker, known: false, probe_issue: Some(ProbeIssue::DaemonNotRunning { host: at }), .. }) => {
            match host.app_for(&at) {
                Some(app) => Need::Open(app.into()),
                // The command line alone, with no engine behind it.
                None if own_docker::standard(&at) => own(),
                None => Need::Refused(format!(
                    "Docker is installed on this Mac, but it is not running at {at}. Start the program that provides it, then try again."
                )),
            }
        }
        Some(Runtime { kind: Kind::Docker, .. }) => Need::Nothing,
        _ => match host.app_for("unix:///var/run/docker.sock") {
            Some(app) => Need::Open(app.into()),
            None => own(),
        },
    }
}

/// Adds `can_install`, `install_bytes` and `install_job` to a status.
pub(crate) async fn with_install(
    host: &Host,
    job: &Progress,
    data: &Path,
    folders: &[PathBuf],
    image: &str,
    mut status: Value,
) -> Value {
    let set = read_settings(data).ok();
    let need = match &set {
        Some(set) => need(host, data, folders, set).await,
        None => Need::Nothing,
    };
    // Once a Docker was used for Browser Box, the programs are here and the image is most likely in it.
    let set_up = set.is_some_and(|set| set.docker.is_some());
    let image = if set_up { 0 } else { image_bytes(image) };
    let bytes = match &need {
        Need::Own(_) => Some(if set_up { 0 } else { host.missing(data) + image }),
        Need::Open(_) => Some(image),
        Need::Nothing | Need::Refused(_) => None,
    };
    status["can_install"] = bytes.is_some().into();
    status["install_bytes"] = json!(bytes.filter(|bytes| *bytes != 0));
    status["install_job"] = job.value();
    status
}

/// Why `POST /api/browser-box/install` can do nothing here, before a job begins.
pub(super) async fn refusal(host: &Host, data: &Path, folders: &[PathBuf]) -> Option<String> {
    if !host.mac {
        return Some(format!("SwarmHub does not install Docker on this kind of server. {}", setup::install_hint(host, data)));
    }
    let set = read_settings(data).ok()?;
    match need(host, data, folders, &set).await {
        Need::Refused(why) => Some(why),
        _ => None,
    }
}

/// How Browser Box is turned on.
pub(crate) struct Order<'a> {
    pub approval: RootfulApproval<'a>,
    pub requested: Option<&'a DockerTarget>,
    /// The person agreed to the download, and on a Mac to the Docker that is there.
    pub install: bool,
}

/// Turns Browser Box on with everything it needs. Holds no lock while it downloads.
pub(crate) async fn turn_on(
    host: &Host,
    run: &Run,
    (data, folders, image): (&Path, &[PathBuf], &str),
    order: Order<'_>,
    say: &mut (dyn FnMut(&str) + Send),
) -> Result<Value, String> {
    let set = read_settings(data).map_err(|why| format!("Could not read the browser settings: {why}"))?;
    let need = match order.requested {
        Some(_) => Need::Nothing,
        None => need(host, data, folders, &set).await,
    };
    let mut approval = if order.install && host.mac { RootfulApproval::LocalCli } else { order.approval };
    let mut own = set.docker.clone().filter(|saved| order.requested.is_none() && own_docker::is_own(Some(saved), data));
    match need {
        Need::Refused(why) => return Err(why),
        Need::Nothing => {}
        Need::Open(app) => {
            let name = app.file_stem().unwrap_or_default().to_string_lossy().replace("Docker", "Docker Desktop");
            run.step("start");
            say(&format!("Opening {name}."));
            open(host, &app).await?;
            answering(host, folders, set.docker.as_ref()).await.map_err(|()| {
                format!("SwarmHub opened {name}, but Docker does not answer yet. If {name} shows a window, finish its first setup there, then try again.")
            })?;
        }
        Need::Own(selection) => {
            if set.docker.is_none() {
                if !order.install {
                    return Err(setup::install_hint(host, data));
                }
                let missing = host.missing(data);
                run.total(missing + image_bytes(image));
                run.step("download");
                if missing != 0 {
                    say(&format!("Downloading what Browser Box needs ({} MB).", missing / 1_000_000));
                }
                let mut said = 0;
                let mut seen = |bytes: u64| {
                    run.done(bytes);
                    let tenth = bytes * 10 / missing.max(1);
                    if tenth > said {
                        said = tenth;
                        say(&format!("Downloaded {} of {} MB.", bytes / 1_000_000, missing / 1_000_000));
                    }
                };
                own_docker::install(host, data, &mut seen, &mut || run.step("unpack")).await?;
            }
            own = Some(selection);
        }
    }
    let Some(own) = own else {
        return setup::enable_selected(data, folders, image, approval, order.requested, None, Some(run), say).await;
    };
    if !own_docker::awake(&own) {
        run.step("start");
        say("Starting SwarmHub's own Docker. The first time takes a few minutes.");
        let _setup = setup::lifecycle_guard(data, true).await?;
        own_docker::start(&own, data, host.patience).await?;
    }
    // Nothing but Browser Box uses this Docker, so there is no daemon of the person's to ask about.
    approval = match approval {
        RootfulApproval::Status(_) | RootfulApproval::None => RootfulApproval::LocalCli,
        local => local,
    };
    let on = setup::enable_selected(data, folders, image, approval, None, Some(&own), Some(run), say).await;
    if on.is_err() && let Ok(_setup) = setup::lifecycle_guard(data, true).await && !super::enabled(data) {
        // It must not keep its memory for a Browser Box that is off.
        let _ = own_docker::stop(&own, data).await;
    }
    on
}

/// Opens a Docker app in the background. It does not wait for Docker.
async fn open(host: &Host, app: &Path) -> Result<(), String> {
    let opened = tokio::process::Command::new(&host.open)
        .args(["-g", "-a"])
        .arg(app)
        .env_remove(crate::TOKEN_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    match opened {
        Ok(status) if status.success() => Ok(()),
        _ => Err(format!("SwarmHub could not open {}. Open it yourself, then try again.", app.display())),
    }
}

async fn answering(host: &Host, folders: &[PathBuf], saved: Option<&DockerSelection>) -> Result<(), ()> {
    let deadline = tokio::time::Instant::now() + host.patience;
    loop {
        if runtime::find_kind(folders, None, saved, None).await.is_some_and(|r| r.kind == Kind::Docker && r.known) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(());
        }
        tokio::time::sleep(Duration::from_secs(1).min(host.patience)).await;
    }
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
