//! One external key set per secret. The SQLite IMMEDIATE transaction serializes
//! writers, but only the Vault determines which keys exist. Destroying the set
//! invalidates every revision even if the journal hides all its grant rows.
use super::{Backend, StoreError, Vault};
use std::collections::BTreeMap;
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub(super) struct Directory {
    path: PathBuf,
    #[cfg(test)]
    _temp: Option<std::sync::Arc<tempfile::TempDir>>,
}

impl Directory {
    pub(super) fn beside(key: &Path) -> Self {
        let mut path = key.as_os_str().to_owned();
        path.push(".grants");
        Self {
            path: path.into(),
            #[cfg(test)]
            _temp: None,
        }
    }

    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        let temp = tempfile::tempdir().unwrap();
        Self {
            path: temp.path().join("grants"),
            _temp: Some(temp.into()),
        }
    }

    fn checked(&self) -> Result<&Path, StoreError> {
        let meta = fs::symlink_metadata(&self.path).map_err(|_| StoreError)?;
        if !meta.is_dir() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(StoreError);
        }
        Ok(&self.path)
    }

    fn sync(&self) -> Result<(), StoreError> {
        File::open(self.checked()?)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| StoreError)
    }

    fn stage(&self, key: &[u8]) -> Result<tempfile::NamedTempFile, StoreError> {
        match DirBuilder::new().mode(0o700).create(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err(StoreError),
        }
        let dir = self.checked()?;
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|_| StoreError)?;
        file.write_all(key)
            .and_then(|_| file.as_file().sync_all())
            .map_err(|_| StoreError)?;
        Ok(file)
    }

    fn write(&self, id: &str, key: &[u8]) -> Result<(), StoreError> {
        self.stage(key)?.persist(self.checked()?.join(id)).map_err(|_| StoreError)?;
        self.sync()
    }

    pub(super) fn create(&self, id: &str, key: &[u8]) -> Result<(), StoreError> {
        self.stage(key)?.persist_noclobber(self.checked()?.join(id)).map_err(|_| StoreError)?;
        self.sync()
    }

    pub(super) fn read(&self, id: &str) -> Result<Option<Vec<u8>>, StoreError> {
        if matches!(fs::symlink_metadata(&self.path), Err(e) if e.kind() == ErrorKind::NotFound) {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.checked()?.join(id))
        {
            Ok(f) => {
                let meta = f.metadata().map_err(|_| StoreError)?;
                if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
                    return Err(StoreError);
                }
                f.take(1024 * 1024 + 1).read_to_end(&mut bytes).map_err(|_| StoreError)?;
                if bytes.len() > 1024 * 1024 {
                    return Err(StoreError);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(StoreError),
        };
        Ok(Some(bytes))
    }

    fn delete(&self, id: &str) -> Result<(), StoreError> {
        if matches!(fs::symlink_metadata(&self.path), Err(e) if e.kind() == ErrorKind::NotFound) {
            return Ok(());
        }
        match fs::remove_file(self.checked()?.join(id)) {
            Ok(()) => self.sync(),
            Err(e) if e.kind() == ErrorKind::NotFound => self.sync(),
            Err(_) => Err(StoreError),
        }
    }
}

// One current approval per bot. Re-approval also retires a hidden older key.
#[derive(serde::Serialize, serde::Deserialize)]
struct SigningKey {
    id: String,
    bytes: [u8; 32],
}

type Keys = BTreeMap<String, SigningKey>;

fn slot(entry: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let hash = ring::digest::digest(&ring::digest::SHA256, entry.as_bytes());
    format!("entry-{}", URL_SAFE_NO_PAD.encode(hash))
}

fn load(vault: &Vault, entry: &str) -> Result<Keys, StoreError> {
    let id = slot(entry);
    let encoded = match &vault.backend {
        Backend::File(_, dir) => {
            let Some(sealed) = dir.read(&id)? else { return Ok(Keys::new()) };
            let (nonce, bytes) = sealed.split_at_checked(12).ok_or(StoreError)?;
            vault.open(&super::Stored {
                id,
                name: "signing".into(),
                revision: 1,
                nonce: nonce.to_vec(),
                bytes: bytes.to_vec(),
                kind: super::Kind::Secret,
            })?
        }
        #[cfg(any(target_os = "macos", test))]
        Backend::Keychain(chain) => {
            let Some(data) = chain.grants().find(&id, &[])? else { return Ok(Keys::new()) };
            data
        }
    };
    serde_json::from_str(&encoded).map_err(|_| StoreError)
}

fn save(vault: &Vault, entry: &str, keys: &Keys, _new: bool) -> Result<(), StoreError> {
    if keys.is_empty() {
        return invalidate(vault, entry);
    }
    let id = slot(entry);
    let encoded = serde_json::to_string(keys).map_err(|_| StoreError)?;
    if encoded.len() + 28 > 1024 * 1024 {
        return Err(StoreError);
    }
    match &vault.backend {
        Backend::File(_, dir) => {
            let sealed = vault.seal(&id, 1, "signing", encoded)?;
            dir.write(&id, &[sealed.nonce.as_slice(), &sealed.bytes].concat())
        }
        #[cfg(any(target_os = "macos", test))]
        Backend::Keychain(chain) if _new => chain.grants().add(&id, &[], &encoded).map(drop),
        #[cfg(any(target_os = "macos", test))]
        Backend::Keychain(chain) => chain.grants().replace(&super::keychain::account(&id, &[]), &encoded),
    }
}

pub(super) fn invalidate(vault: &Vault, entry: &str) -> Result<(), StoreError> {
    let id = slot(entry);
    match &vault.backend {
        Backend::File(_, dir) => dir.delete(&id),
        #[cfg(any(target_os = "macos", test))]
        Backend::Keychain(chain) => chain.grants().remove(&super::keychain::account(&id, &[])),
    }
}

pub(super) fn read(vault: &Vault, entry: &str, bot: &str, id: &str) -> Result<Option<hmac::Key>, StoreError> {
    let keys = load(vault, entry)?;
    Ok(keys.get(bot)
        .filter(|key| key.id == id)
        .map(|key| hmac::Key::new(hmac::HMAC_SHA256, &key.bytes)))
}

pub(super) fn delete(vault: &Vault, entry: &str, bot: &str, id: &str) -> Result<(), StoreError> {
    let mut keys = load(vault, entry)?;
    keys.remove(bot).filter(|key| key.id == id).ok_or(StoreError)?;
    save(vault, entry, &keys, false)
}

/// Like `delete`, for a bot whose key may already be gone.
pub(super) fn forget(vault: &Vault, entry: &str, bot: &str) -> Result<(), StoreError> {
    let mut keys = load(vault, entry)?;
    if keys.remove(bot).is_some() {
        save(vault, entry, &keys, false)?;
    }
    Ok(())
}

pub(super) struct Pending<'a> {
    vault: &'a Vault,
    entry: String,
    bot: String,
    id: Option<String>,
}

impl<'a> Pending<'a> {
    pub(super) fn create(vault: &'a Vault, entry: &str, bot: &str, id: String) -> Result<(Self, hmac::Key), StoreError> {
        let mut keys = load(vault, entry)?;
        let new = keys.is_empty();
        let mut bytes = [0; 32];
        SystemRandom::new().fill(&mut bytes).map_err(|_| StoreError)?;
        keys.insert(bot.into(), SigningKey { id: id.clone(), bytes });
        save(vault, entry, &keys, new)?;
        Ok((
            Self {
                vault,
                entry: entry.into(),
                bot: bot.into(),
                id: Some(id),
            },
            hmac::Key::new(hmac::HMAC_SHA256, &bytes),
        ))
    }

    pub(super) fn commit(mut self) {
        self.id = None;
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            let _ = delete(self.vault, &self.entry, &self.bot, id);
        }
    }
}
