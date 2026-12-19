//! Docker object identity and inspection. The workspace ID travels with its data.
//! Development volumes without these labels and IDs require explicit operator migration.
use super::{NAME, Runtime, os, valid_bot};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    time::Duration,
};

const WORKSPACE: &str = "io.swarmhub.browser.workspace";
const BOT: &str = "io.swarmhub.browser.bot";
pub(in crate::browser_box) const CHROME_SESSION: &str = "io.swarmhub.browser.chrome-session";
const ROLE: &str = "io.swarmhub.browser.role";
pub(in crate::browser_box) const ID_FILE: &str = ".browser-box-workspace-id";
pub(in crate::browser_box) const FIRST_ENABLE: &str = ".browser-box-first-enable";

fn read_workspace_id(path: &Path, private: bool) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    // SAFETY: geteuid has no memory preconditions.
    if private && (metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0) {
        return Err(io::Error::other("expected an owner-only first-enable intent"));
    }
    if metadata.permissions().mode() & 0o444 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "workspace ID read permission is disabled",
        ));
    }
    if !metadata.is_file() {
        return Err(io::Error::other("expected a regular workspace ID file"));
    }
    let mut bytes = Vec::new();
    file.take(65).read_to_end(&mut bytes)?;
    if bytes.len() != 64
        || !bytes
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
    {
        return Err(io::Error::other(
            "expected exactly 64 lowercase hex characters",
        ));
    }
    String::from_utf8(bytes).map_err(io::Error::other)
}

fn marker_error(path: &Path, why: io::Error) -> String {
    format!("Could not use browser workspace ID {}: {why}", path.display())
}

/// Only ENOENT is absence. A dangling symlink or an unreadable or malformed
/// marker is evidence that ownership cannot be established.
pub(in crate::browser_box) fn workspace_marker(data: &Path) -> Result<Option<String>, String> {
    read_marker(&data.join(ID_FILE), false)
}

pub(in crate::browser_box) fn first_enable_intent(data: &Path) -> Result<Option<String>, String> {
    read_marker(&data.join(FIRST_ENABLE), true)
}

fn read_marker(path: &Path, private: bool) -> Result<Option<String>, String> {
    match read_workspace_id(path, private) {
        Ok(id) => Ok(Some(id)),
        Err(why) if why.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(why) => Err(marker_error(path, why)),
    }
}

fn existing_workspace(data: &Path) -> Result<String, String> {
    workspace_marker(data)?.ok_or_else(|| {
        format!("The original browser workspace ID is missing. Restore the original {ID_FILE} from backup before continuing.")
    })
}

#[cfg(test)]
pub(in crate::browser_box) fn initialize_workspace(data: &Path) -> Result<String, String> {
    if let Some(id) = workspace_marker(data)? {
        return Ok(id);
    }
    if !super::super::cleanup::daemons(data)?.is_empty() {
        return existing_workspace(data);
    }
    publish_id(&data.join(ID_FILE))
}

/// Called under the exclusive lifecycle guard after checking settings and the cleanup journal.
pub(in crate::browser_box) fn prepare_first_enable(data: &Path) -> Result<(), String> {
    let intent = data.join(FIRST_ENABLE);
    let marker = data.join(ID_FILE);
    let id = match first_enable_intent(data)? {
        Some(id) => id,
        None if workspace_marker(data)?.is_none() => publish_id(&intent)?,
        None => return Err(super::super::setup::LEGACY_MIGRATION.into()),
    };
    // Persist the intent before publishing the marker, and the marker before enabling.
    let sync = |path: &Path| File::open(data).and_then(|dir| dir.sync_all())
        .map_err(|why| marker_error(path, why));
    sync(&intent)?;
    match std::fs::hard_link(&intent, &marker) {
        Ok(()) => {}
        Err(why) if why.kind() == io::ErrorKind::AlreadyExists => {
            if workspace_marker(data)?.as_deref() != Some(id.as_str()) {
                return Err(super::super::setup::LEGACY_MIGRATION.into());
            }
        }
        Err(why) => return Err(marker_error(&marker, why)),
    }
    sync(&marker)
}

fn publish_id(path: &Path) -> Result<String, String> {
    let error = |why| marker_error(path, why);
    let data = path.parent().expect("workspace ID has a directory");
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Could not generate a browser workspace ID.")?;
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut draft = tempfile::NamedTempFile::new_in(data).map_err(error)?;
    draft.write_all(id.as_bytes()).map_err(error)?;
    draft.as_file().sync_all().map_err(error)?;
    // Publish a complete, private file in one operation. All racing processes read the winner.
    match draft.persist_noclobber(path) {
        Ok(_) => {
            File::open(data)
                .and_then(|dir| dir.sync_all())
                .map_err(error)?;
            Ok(id)
        }
        Err(why) if why.error.kind() == io::ErrorKind::AlreadyExists => {
            read_workspace_id(path, path.ends_with(FIRST_ENABLE)).map_err(error)
        }
        Err(why) => Err(error(why.error)),
    }
}

pub(crate) struct Owner {
    workspace: String,
    bot: String,
}

impl Owner {
    #[cfg(test)]
    pub(crate) fn new(data: &Path, bot: &str) -> Result<Self, String> {
        valid_bot(bot)?;
        Ok(Self {
            workspace: initialize_workspace(data)?,
            bot: bot.to_owned(),
        })
    }

    pub(in crate::browser_box) fn existing(data: &Path, bot: &str) -> Result<Self, String> {
        valid_bot(bot)?;
        Ok(Self {
            workspace: existing_workspace(data)?,
            bot: bot.to_owned(),
        })
    }

    fn name(&self, role: &str) -> String {
        format!("{NAME}-{role}-{}-{}", self.workspace, self.bot)
    }

    pub(crate) fn box_name(&self) -> String {
        self.name("box")
    }
    pub(crate) fn door_name(&self) -> String {
        self.name("door")
    }
    /// The per-session Playwright MCP container of Konrad's Chrome mode (`Runtime::run_chrome_tool`).
    pub(crate) fn chrome_name(&self) -> String {
        self.name("chrome")
    }
    pub(crate) fn network_name(&self) -> String {
        self.name("net")
    }
    pub(crate) fn volume_name(&self) -> String {
        self.name("profile")
    }
    pub(crate) fn files_volume_name(&self) -> String {
        self.name("files")
    }

    pub(super) fn labels(&self, role: &str) -> Vec<OsString> {
        os(&[
            "--label",
            &format!("{WORKSPACE}={}", self.workspace),
            "--label",
            &format!("{BOT}={}", self.bot),
            "--label",
            &format!("{ROLE}={role}"),
        ])
    }

    /// Check the exact name as well as all three labels. Never derive an owner from a prefix.
    fn checked_id(&self, object: &Value, role: &str) -> Result<String, String> {
        let kind = kind_for(role);
        let name = self.name(role);
        let labels = if kind == "container" {
            &object["Config"]["Labels"]
        } else {
            &object["Labels"]
        };
        if object["Name"].as_str().map(|n| n.trim_start_matches('/')) != Some(name.as_str())
            || labels[WORKSPACE] != self.workspace
            || labels[BOT] != self.bot
            || labels[ROLE] != role
        {
            return Err(format!(
                "Browser {kind} {name} has a different owner or role; refusing to use or remove it."
            ));
        }
        if kind == "volume" {
            // Docker has no separate immutable volume ID.
            return Ok(name);
        }
        object["Id"]
            .as_str()
            .filter(|id| {
                id.len() == 64
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            })
            .map(str::to_owned)
            .ok_or_else(|| format!("Docker returned an invalid {kind} ID for {name}."))
    }
}

fn kind_for(role: &str) -> &'static str {
    match role {
        "net" => "network",
        "profile" | "files" => "volume",
        "door" | "box" | "chrome" => "container",
        _ => unreachable!("unsupported Browser Box role"),
    }
}

// Docker inspect and the API have returned several versions of these messages.
// A failed daemon call or a missing socket never establishes an object's absence.
fn missing(error: &str, kind: &str, name: &str) -> bool {
    let message = error
        .strip_prefix("Error response from daemon: ")
        .or_else(|| error.strip_prefix("Error: "))
        .unwrap_or(error);
    let message = message.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    message == format!("no such {kind}: {name}")
        || message == format!("{kind} {name} not found")
        || (kind == "volume" && message == format!("get {name}: no such volume"))
}

fn no_options(value: Option<&Value>) -> bool {
    value.is_some_and(|v| v.is_null() || v.as_object().is_some_and(|o| o.is_empty()))
}

fn check_network(network: &Value) -> Result<(), String> {
    // At this point any previous owned pair has already been removed. Even one
    // extra member makes the network unsuitable for the next pair.
    if network["Driver"] == "bridge"
        && network["Scope"] == "local"
        && network["Internal"] == true
        && network["EnableIPv6"] == false
        && network.get("EnableIPv4").is_none_or(|value| value == true)
        && network["Ingress"] == false
        && network["ConfigOnly"] == false
        && network["Attachable"] == false
        && network["ConfigFrom"]["Network"] == ""
        && network["IPAM"]["Driver"] == "default"
        && no_options(network["IPAM"].get("Options"))
        && network["Options"] == json!({"com.docker.network.bridge.inhibit_ipv4": "true"})
        && network["Containers"]
            .as_object()
            .is_some_and(|m| m.is_empty())
    {
        Ok(())
    } else {
        Err("The browser network has unexpected membership, driver, IP configuration or bridge isolation options.".into())
    }
}

fn check_volume(volume: &Value) -> Result<(), String> {
    if volume["Driver"] == "local"
        && volume["Scope"] == "local"
        && no_options(volume.get("Options"))
    {
        Ok(())
    } else {
        Err("The browser profile volume requires the local driver with no options.".into())
    }
}

impl Runtime {
    async fn inspect_owned(
        &self,
        owner: &Owner,
        role: &str,
    ) -> Result<Option<(String, Value)>, String> {
        let kind = kind_for(role);
        let name = owner.name(role);
        let output = match self.exec(os(&[kind, "inspect", &name])).await {
            Err(why) if missing(&why, kind, &name) => return Ok(None),
            Err(why) => return Err(format!("Could not inspect browser {kind} {name}: {why}")),
            Ok(output) => output,
        };
        let [object]: [Value; 1] = serde_json::from_str(&output).map_err(|_| {
            format!("Docker returned incomplete {kind} inspection data for {name}.")
        })?;
        let id = owner.checked_id(&object, role)?;
        Ok(Some((id, object)))
    }

    /// Reattach only to an owned, running pair. Never log the inspected environment.
    pub(in crate::browser_box) async fn held_secrets(&self, owner: &Owner) -> Result<super::Secrets, String> {
        let missing = || crate::browser_box::HELD_UNAVAILABLE.to_string();
        let (_, door) = self.inspect_owned(owner, "door").await?.ok_or_else(missing)?;
        let (_, browser) = self.inspect_owned(owner, "box").await?.ok_or_else(missing)?;
        if door["State"]["Running"] != true || browser["State"]["Running"] != true {
            return Err(missing());
        }
        let env = door["Config"]["Env"].as_array().ok_or_else(missing)?;
        let read_opt = |key: &str| {
            env.iter()
                .filter_map(Value::as_str)
                .find_map(|s| s.strip_prefix(key))
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_owned)
        };
        let read = |key: &str| read_opt(key).ok_or_else(missing);
        Ok(super::Secrets {
            view: read("SWARMHUB_SECRET_VIEW=")?,
            control: read("SWARMHUB_SECRET_CONTROL=")?,
            tool: read("SWARMHUB_SECRET_TOOL=")?,
            view_h264: read_opt("SWARMHUB_SECRET_VIEW_H264="),
            control_h264: read_opt("SWARMHUB_SECRET_CONTROL_H264="),
        })
    }

    pub(crate) async fn volume_exists(&self, owner: &Owner) -> Result<bool, String> {
        let Some((_, volume)) = self.inspect_owned(owner, "profile").await? else {
            return Ok(false);
        };
        check_volume(&volume)?;
        Ok(true)
    }

    pub(crate) async fn files_volume_exists(&self, owner: &Owner) -> Result<bool, String> {
        let Some((_, volume)) = self.inspect_owned(owner, "files").await? else {
            return Ok(false);
        };
        check_volume(&volume)?;
        Ok(true)
    }

    pub(crate) async fn ensure_files_volume(&self, owner: &Owner) -> Result<(), String> {
        let resource = match self.inspect_owned(owner, "files").await? {
            Some((_, object)) => object,
            None => {
                if let Err(why) = self.exec(self.files_volume_create(owner)).await
                    && !why.to_ascii_lowercase().contains("already exists")
                {
                    return Err(format!("Could not create browser files volume: {why}"));
                }
                self.inspect_owned(owner, "files")
                    .await?
                    .ok_or_else(|| "Created browser files volume disappeared.".to_string())?
                    .1
            }
        };
        check_volume(&resource)
    }

    pub(crate) async fn prepare_resources(&self, owner: &Owner) -> Result<(), String> {
        for role in ["net", "profile", "files"] {
            let resource = match self.inspect_owned(owner, role).await? {
                Some((_, object)) => object,
                None => {
                    let args = match role {
                        "net" => self.network_create(owner),
                        "profile" => self.volume_create(owner),
                        "files" => self.files_volume_create(owner),
                        _ => unreachable!(),
                    };
                    if let Err(why) = self.exec(args).await
                        && !why.to_ascii_lowercase().contains("already exists")
                    {
                        return Err(format!(
                            "Could not create browser {}: {why}",
                            kind_for(role)
                        ));
                    }
                    // volume create may succeed on a pre-existing, differently configured volume.
                    self.inspect_owned(owner, role)
                        .await?
                        .ok_or_else(|| format!("Created browser {} disappeared.", kind_for(role)))?
                        .1
                }
            };
            if role == "net" {
                check_network(&resource)?
            } else {
                check_volume(&resource)?
            }
        }
        Ok(())
    }

    pub(crate) async fn owned_bots(&self, data: &Path) -> Result<Vec<String>, String> {
        self.owned_container_bots(data, None).await
    }

    pub(in crate::browser_box) async fn owned_chrome_bots(&self, data: &Path) -> Result<Vec<String>, String> {
        self.owned_container_bots(data, Some("chrome")).await
    }

    async fn owned_container_bots(&self, data: &Path, role: Option<&str>) -> Result<Vec<String>, String> {
        let filter = format!("label={WORKSPACE}={}", existing_workspace(data)?);
        let format = format!("{{{{.Label \"{BOT}\"}}}}");
        let mut args = os(&["ps", "-a", "--filter", &filter, "--format", &format]);
        if let Some(role) = role {
            args.extend(os(&["--filter", &format!("label={ROLE}={role}")]));
        }
        let listed = self.exec(args).await?;
        let mut bots = BTreeSet::new();
        for bot in listed.lines().filter(|s| !s.is_empty()) {
            valid_bot(bot)?;
            bots.insert(bot.to_owned());
        }
        Ok(bots.into_iter().collect())
    }

    pub(in crate::browser_box) async fn has_workspace_resources(&self, data: &Path) -> Result<bool, String> {
        let filter = format!("label={WORKSPACE}={}", existing_workspace(data)?);
        for args in [
            &["ps", "-aq", "--filter", &filter][..],
            &["network", "ls", "-q", "--filter", &filter],
            &["volume", "ls", "-q", "--filter", &filter],
        ] {
            let args = os(args);
            if !self.exec(args).await?.trim().is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Use the inspected immutable ID whenever Docker supplies one. Always re-inspect after
    /// mutation, including on error (e.g. concurrent auto-removal). An unavailable daemon is
    /// never mistaken for a stopped container.
    async fn remove_owned(&self, owner: &Owner, role: &str, force: bool, session: Option<&str>) -> Result<bool, String> {
        let Some((id, object)) = self.inspect_owned(owner, role).await? else {
            return Ok(false);
        };
        if let Some(expected) = session
            && object["Config"]["Labels"][CHROME_SESSION].as_str().unwrap_or("") != expected
        {
            return Ok(false);
        }
        let args = match role {
            "net" => {
                check_network(&object)?;
                os(&["network", "rm", &id])
            }
            "profile" | "files" => {
                check_volume(&object)?;
                os(&["volume", "rm", &id])
            }
            _ if force => os(&["rm", "-f", &id]),
            _ => os(&["stop", &id]),
        };
        let command = self.exec(args).await;
        let mut current = self.inspect_owned(owner, role).await?;
        if current.is_none() {
            return Ok(true);
        }
        if let Err(why) = &command
            && !why.to_ascii_lowercase().contains("removal of container")
        {
            return Err(format!("Could not remove browser {role}: {why}"));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        while let Some((current_id, object)) = current {
            if current_id != id || kind_for(role) != "container" {
                return Err(format!(
                    "Browser {role} still exists after cleanup; retry cleanup."
                ));
            }
            if object["State"]["Running"] == false {
                // A never-started container with --rm can survive a successful stop.
                let _ = self.exec(os(&["rm", &id])).await;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "Browser {role} is still being removed; retry cleanup."
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            current = self.inspect_owned(owner, role).await?;
        }
        Ok(true)
    }

    pub(in crate::browser_box) async fn chrome_session(&self, owner: &Owner) -> Result<Option<Option<String>>, String> {
        Ok(self.inspect_owned(owner, "chrome").await?.map(|(_, object)| {
            object["Config"]["Labels"][CHROME_SESSION].as_str().map(str::to_owned)
        }))
    }

    /// Removes the bot's Chrome-mode tool container, if any. Not part of `cleanup`: the box's own stops (idle,
    /// a new start) leave a Chrome session alone.
    pub(crate) async fn remove_chrome_tool(&self, owner: &Owner) -> Result<bool, String> {
        self.remove_owned(owner, "chrome", true, Some("")).await
    }

    pub(in crate::browser_box) async fn remove_chrome_session(&self, owner: &Owner, session: &str) -> Result<bool, String> {
        self.remove_owned(owner, "chrome", true, Some(session)).await
    }

    pub(crate) async fn cleanup(
        &self,
        owner: &Owner,
        force: bool,
        remove_network: bool,
        remove_volume: bool,
    ) -> Result<usize, String> {
        // Stop the browser first so it can flush the profile before its door goes away.
        let mut removed = 0;
        for role in ["box", "door"] {
            removed += usize::from(self.remove_owned(owner, role, force, None).await?);
        }
        if remove_network {
            self.remove_owned(owner, "net", true, None).await?;
        }
        if remove_volume {
            self.remove_owned(owner, "profile", true, None).await?;
            self.remove_owned(owner, "files", true, None).await?;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    #[test]
    fn concurrent_initialization_publishes_one_complete_private_id() {
        use std::{os::unix::fs::PermissionsExt, sync::Barrier, thread};
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let gate = Barrier::new(8);
        let ids = thread::scope(|scope| {
            let callers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        gate.wait();
                        initialize_workspace(data).unwrap()
                    })
                })
                .collect();
            callers
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        let file = data.join(ID_FILE);
        let stored = fs::read_to_string(&file).unwrap();
        assert!(ids.iter().all(|id| id == &stored));
        assert_eq!(stored.len(), 64);
        assert!(
            stored
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        );
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn moved_workspaces_keep_their_identity_and_reinitialized_paths_get_a_fresh_one() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("workspace");
        let moved = root.path().join("archived");
        fs::create_dir(&original).unwrap();
        let first = Owner::new(&original, "ana").unwrap();
        fs::rename(&original, &moved).unwrap();
        assert_eq!(
            first.box_name(),
            Owner::new(&moved, "ana").unwrap().box_name()
        );
        fs::create_dir(&original).unwrap();
        assert_ne!(
            first.box_name(),
            Owner::new(&original, "ana").unwrap().box_name()
        );
    }

    #[test]
    fn a_missing_identity_with_recorded_resources_requires_restoring_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let db = rusqlite::Connection::open(data.join("workspace.sqlite3")).unwrap();
        // A pre-feature workspace database has no cleanup table.
        let id = initialize_workspace(data).unwrap();
        db.execute_batch(include_str!("../migrate-browser-box-cleanup.sql"))
            .unwrap();
        db.execute(
            "INSERT INTO browser_box_cleanup(bot, daemon) VALUES('ana','fixture')",
            [],
        )
        .unwrap();
        let file = data.join(ID_FILE);
        fs::remove_file(&file).unwrap();
        assert!(
            initialize_workspace(data)
                .unwrap_err()
                .contains("Restore the original")
        );
        assert!(!file.exists());
        fs::write(file, &id).unwrap();
        assert_eq!(initialize_workspace(data).unwrap(), id);
    }

    #[test]
    fn malformed_or_inaccessible_existing_identity_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(ID_FILE);
        for bad in [
            vec![],
            vec![b'a'; 63],
            vec![b'A'; 64],
            vec![b'a'; 65],
            vec![0xff; 64],
        ] {
            fs::write(&file, &bad).unwrap();
            assert!(initialize_workspace(dir.path()).is_err());
            assert_eq!(fs::read(&file).unwrap(), bad);
        }
        fs::write(&file, "a".repeat(64)).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(initialize_workspace(dir.path()).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "a".repeat(64));
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(dir.path().join("missing"), &file).unwrap();
        assert!(initialize_workspace(dir.path()).is_err());
        assert!(file.is_symlink());
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert!(initialize_workspace(dir.path()).is_err());
        assert!(file.is_dir());
    }

    fn fake_object(dir: &Path, kind: &str, name: &str) -> PathBuf {
        dir.join("fake-docker").join(format!("{kind}-{name}.json"))
    }

    async fn pair(rt: &Runtime, owner: &Owner) {
        rt.prepare_resources(owner).await.unwrap();
        rt.exec(rt.create_door(owner, "image", &[], "")).await.unwrap();
        rt.exec(rt.create_box(owner, "image", &crate::browser_box::runtime::Locale::default())).await.unwrap();
    }

    #[tokio::test]
    async fn shared_daemon_keeps_overlapping_bot_ids_and_workspaces_disjoint() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let bin = crate::browser_box::lifecycle_tests::fake_cli(dir.path(), 1234, "");
        let rt = super::super::find(&[bin]).await.unwrap();
        let other_data = dir.path().join("second");
        fs::create_dir(&other_data).unwrap();
        let a = Owner::new(&data, "ana").unwrap();
        let b = Owner::new(&data, "door-ana").unwrap();
        let c = Owner::new(&other_data, "ana").unwrap();
        for owner in [&a, &b, &c] {
            pair(&rt, owner).await;
        }
        assert_eq!(rt.owned_bots(&data).await.unwrap(), ["ana", "door-ana"]);
        assert_eq!(rt.owned_bots(&other_data).await.unwrap(), ["ana"]);
        assert_eq!(rt.cleanup(&a, true, true, true).await.unwrap(), 2);
        for owner in [&b, &c] {
            assert!(rt.inspect_owned(owner, "box").await.unwrap().is_some());
            assert!(rt.inspect_owned(owner, "door").await.unwrap().is_some());
            assert!(rt.volume_exists(owner).await.unwrap());
            assert!(rt.inspect_owned(owner, "net").await.unwrap().is_some());
        }
        assert_eq!(rt.owned_bots(&data).await.unwrap(), ["door-ana"]);
        assert_eq!(rt.cleanup(&c, false, false, false).await.unwrap(), 2);
        assert!(rt.volume_exists(&c).await.unwrap());
        rt.prepare_resources(&c).await.unwrap();
    }

    #[tokio::test]
    async fn a_foreign_object_at_an_expected_name_survives_startup_and_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let bin = crate::browser_box::lifecycle_tests::fake_cli(dir.path(), 1234, "");
        let rt = super::super::find(&[bin]).await.unwrap();
        let owner = Owner::new(&dir.path().join("data"), "ana").unwrap();
        pair(&rt, &owner).await;
        for role in ["box", "door", "net", "profile", "files"] {
            let path = fake_object(dir.path(), kind_for(role), &owner.name(role));
            let original = fs::read(&path).unwrap();
            let mut foreign: Value = serde_json::from_slice(&original).unwrap();
            let labels = if kind_for(role) == "container" {
                &mut foreign["Config"]["Labels"]
            } else {
                &mut foreign["Labels"]
            };
            labels[BOT] = json!("foreign");
            fs::write(&path, foreign.to_string()).unwrap();
            assert!(
                rt.remove_owned(&owner, role, true, None)
                    .await
                    .unwrap_err()
                    .contains("owner")
            );
            assert!(path.exists());
            if matches!(role, "net" | "profile" | "files") {
                assert!(
                    rt.prepare_resources(&owner)
                        .await
                        .unwrap_err()
                        .contains("owner")
                );
            }
            fs::write(path, original).unwrap();
        }
    }

    #[tokio::test]
    async fn reused_network_and_profile_are_checked_before_each_launch() {
        let dir = tempfile::tempdir().unwrap();
        let bin = crate::browser_box::lifecycle_tests::fake_cli(dir.path(), 1234, "");
        let rt = super::super::find(&[bin]).await.unwrap();
        let owner = Owner::new(&dir.path().join("data"), "ana").unwrap();
        rt.prepare_resources(&owner).await.unwrap();
        for (role, invalid) in [
            ("net", json!({"Driver":"other"})),
            ("net", json!({"Internal":false})),
            ("net", json!({"Options":{}})),
            ("net", json!({"EnableIPv6":true})),
            ("net", json!({"Containers":{"id":{"Name":"peer"}}})),
            (
                "net",
                json!({"Options":{"com.docker.network.bridge.inhibit_ipv4":"true","other":"yes"}}),
            ),
            ("profile", json!({"Driver":"remote"})),
            ("profile", json!({"Options":{"type":"custom"}})),
            ("files", json!({"Driver":"remote"})),
            ("files", json!({"Options":{"type":"custom"}})),
        ] {
            let path = fake_object(dir.path(), kind_for(role), &owner.name(role));
            let original = fs::read(&path).unwrap();
            let mut object: Value = serde_json::from_slice(&original).unwrap();
            object
                .as_object_mut()
                .unwrap()
                .extend(invalid.as_object().unwrap().clone());
            fs::write(&path, object.to_string()).unwrap();
            assert!(rt.prepare_resources(&owner).await.is_err(), "{invalid}");
            fs::write(path, original).unwrap();
        }
    }

    #[tokio::test]
    async fn held_secrets_accepts_older_doors_without_h264_secrets_and_new_doors_with_them() {
        let dir = tempfile::tempdir().unwrap();
        let bin = crate::browser_box::lifecycle_tests::fake_cli(dir.path(), 1234, "");
        let rt = super::super::find(&[bin]).await.unwrap();
        let owner = Owner::new(&dir.path().join("data"), "ana").unwrap();
        rt.prepare_resources(&owner).await.unwrap();

        let full = crate::browser_box::Secrets::generate().unwrap();
        let door_id = rt
            .exec_with_env(rt.create_door(&owner, "image", &[], ""), Runtime::door_env(&full))
            .await
            .unwrap();
        rt.exec(os(&["start", door_id.trim()])).await.unwrap();
        let box_id = rt
            .exec(rt.create_box(&owner, "image", &crate::browser_box::runtime::Locale::default()))
            .await
            .unwrap();
        rt.exec(os(&["start", box_id.trim()])).await.unwrap();

        // New door has all 5 secrets.
        let got = rt.held_secrets(&owner).await.unwrap();
        assert_eq!(got.view, full.view);
        assert_eq!(got.control, full.control);
        assert_eq!(got.tool, full.tool);
        assert_eq!(got.view_h264, full.view_h264);
        assert_eq!(got.control_h264, full.control_h264);

        // Simulate an older running door whose Config.Env only has VIEW/CONTROL/TOOL.
        let door_path = fake_object(dir.path(), "container", &owner.door_name());
        let mut obj: Value = serde_json::from_slice(&fs::read(&door_path).unwrap()).unwrap();
        obj["Config"]["Env"] = json!([
            format!("SWARMHUB_SECRET_VIEW={}", full.view),
            format!("SWARMHUB_SECRET_CONTROL={}", full.control),
            format!("SWARMHUB_SECRET_TOOL={}", full.tool),
        ]);
        fs::write(&door_path, obj.to_string()).unwrap();

        let legacy = rt.held_secrets(&owner).await.unwrap();
        assert_eq!(legacy.view, full.view);
        assert_eq!(legacy.control, full.control);
        assert_eq!(legacy.tool, full.tool);
        assert_eq!(legacy.view_h264, None);
        assert_eq!(legacy.control_h264, None);
        assert_eq!(legacy.of(crate::browser_box::Service::ViewH264), None);
        assert_eq!(legacy.of(crate::browser_box::Service::ControlH264), None);
        assert_eq!(legacy.of(crate::browser_box::Service::View), Some(full.view.as_str()));
    }
}
