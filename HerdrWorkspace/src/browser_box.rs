//! The per-bot browser box: a sealed container with a real browser, reached only through a door.
//! This file holds the per-server setting and the shared secrets; `runtime` talks to the container CLI.
#![allow(dead_code)] // Used by the bridge and the tool in the next tasks.

pub(crate) mod runtime;

use runtime::Kind;
use serde::{Deserialize, Serialize};
use std::{fs, io, io::Write, path::Path};

/// The image the box and door run, pinned by digest in release builds (see build.rs).
pub(crate) const IMAGE: &str = env!("SWARMHUB_BROWSER_IMAGE");

const SETTINGS_FILE: &str = "browser-box.json";

/// The three secrets shared by the door and the box. Generation arrives with the bridge.
pub(crate) struct Secrets {
    pub view: String,
    pub control: String,
    pub tool: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub(crate) struct Settings {
    pub enabled: bool,
    pub runtime: Option<Kind>,
    pub rootful_ok: bool,
}

pub(crate) fn settings(data: &Path) -> Settings {
    fs::read(data.join(SETTINGS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(crate) fn save(data: &Path, settings: &Settings) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
    // A temporary file is created 0600; renaming it keeps the mode and the swap is atomic.
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    file.persist(data.join(SETTINGS_FILE)).map_err(|e| e.error)?;
    Ok(())
}

pub(crate) fn enabled(data: &Path) -> bool {
    settings(data).enabled
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn settings_default_off_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!enabled(dir.path()));
        assert_eq!(settings(dir.path()), Settings::default());
        let saved = Settings { enabled: true, runtime: Some(Kind::Podman), rootful_ok: true };
        save(dir.path(), &saved).unwrap();
        assert!(enabled(dir.path()));
        assert_eq!(settings(dir.path()), saved);
        let mode = fs::metadata(dir.path().join(SETTINGS_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn unreadable_settings_fall_back_to_off() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(SETTINGS_FILE), "not json").unwrap();
        assert!(!enabled(dir.path()));
    }

    #[test]
    fn image_constant_is_set() {
        assert!(!IMAGE.is_empty());
    }
}
