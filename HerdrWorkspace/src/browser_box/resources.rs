//! Docker object identity and inspection. Only a workspace's labeled objects can be
//! reused or removed. Unlabeled development profiles stay under their original names.
use super::{NAME, Runtime, os, valid_bot};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet, ffi::OsString, os::unix::ffi::OsStrExt, path::Path, time::Duration,
};

const WORKSPACE: &str = "io.swarmhub.browser.workspace";
const BOT: &str = "io.swarmhub.browser.bot";
const ROLE: &str = "io.swarmhub.browser.role";

fn workspace(data: &Path) -> Result<String, String> {
    let path = data
        .canonicalize()
        .map_err(|why| format!("Could not identify the browser workspace: {why}"))?;
    Ok(format!("{:x}", Sha256::digest(path.as_os_str().as_bytes())))
}

pub(crate) struct Owner {
    workspace: String,
    bot: String,
}

impl Owner {
    pub(crate) fn new(data: &Path, bot: &str) -> Result<Self, String> {
        valid_bot(bot)?;
        Ok(Self {
            workspace: workspace(data)?,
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
    pub(crate) fn network_name(&self) -> String {
        self.name("net")
    }
    pub(crate) fn volume_name(&self) -> String {
        self.name("profile")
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
        "profile" => "volume",
        "door" | "box" => "container",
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

    pub(crate) async fn volume_exists(&self, owner: &Owner) -> Result<bool, String> {
        let Some((_, volume)) = self.inspect_owned(owner, "profile").await? else {
            return Ok(false);
        };
        check_volume(&volume)?;
        Ok(true)
    }

    pub(crate) async fn prepare_resources(&self, owner: &Owner) -> Result<(), String> {
        for role in ["net", "profile"] {
            let resource = match self.inspect_owned(owner, role).await? {
                Some((_, object)) => object,
                None => {
                    let args = if role == "net" {
                        self.network_create(owner)
                    } else {
                        self.volume_create(owner)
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
        let filter = format!("label={WORKSPACE}={}", workspace(data)?);
        let format = format!("{{{{.Label \"{BOT}\"}}}}");
        let listed = self
            .exec(os(&["ps", "-a", "--filter", &filter, "--format", &format]))
            .await?;
        let mut bots = BTreeSet::new();
        for bot in listed.lines().filter(|s| !s.is_empty()) {
            valid_bot(bot)?;
            bots.insert(bot.to_owned());
        }
        Ok(bots.into_iter().collect())
    }

    /// Use the inspected immutable ID whenever Docker supplies one. Always re-inspect after
    /// mutation, including on error (e.g. concurrent auto-removal). An unavailable daemon is
    /// never mistaken for a stopped container.
    async fn remove_owned(&self, owner: &Owner, role: &str, force: bool) -> Result<bool, String> {
        let Some((id, object)) = self.inspect_owned(owner, role).await? else {
            return Ok(false);
        };
        let args = match role {
            "net" => {
                check_network(&object)?;
                os(&["network", "rm", &id])
            }
            "profile" => {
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
            removed += usize::from(self.remove_owned(owner, role, force).await?);
        }
        if remove_network {
            self.remove_owned(owner, "net", true).await?;
        }
        if remove_volume {
            self.remove_owned(owner, "profile", true).await?;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    fn fake_object(dir: &Path, kind: &str, name: &str) -> PathBuf {
        dir.join("fake-docker").join(format!("{kind}-{name}.json"))
    }

    async fn pair(rt: &Runtime, owner: &Owner) {
        rt.prepare_resources(owner).await.unwrap();
        rt.exec(rt.create_door(owner, "image", &[])).await.unwrap();
        rt.exec(rt.create_box(owner, "image")).await.unwrap();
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
        for role in ["box", "door", "net", "profile"] {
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
                rt.remove_owned(&owner, role, true)
                    .await
                    .unwrap_err()
                    .contains("owner")
            );
            assert!(path.exists());
            if matches!(role, "net" | "profile") {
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
}
