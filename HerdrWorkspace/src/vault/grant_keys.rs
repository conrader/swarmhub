//! One independent signing key per approval. Only its random ID crosses the
//! journal boundary. Deletion must succeed before revocation can commit.
use super::{Backend, StoreError, Vault};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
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

    fn write(&self, id: &str, key: &[u8]) -> Result<(), StoreError> {
        match DirBuilder::new().mode(0o700).create(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err(StoreError),
        }
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(self.checked()?.join(id))
            .map_err(|_| StoreError)?;
        file.write_all(key)
            .and_then(|_| file.sync_all())
            .map_err(|_| StoreError)?;
        self.sync()
    }

    fn read(&self, id: &str) -> Result<Vec<u8>, StoreError> {
        let mut bytes = Vec::new();
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.checked()?.join(id))
            .and_then(|f| f.take(128).read_to_end(&mut bytes))
            .map_err(|_| StoreError)?;
        Ok(bytes)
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

fn validate(id: &str) -> Result<(), StoreError> {
    if id.len() != 32
        || !id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err(StoreError);
    }
    Ok(())
}

pub(super) fn read(vault: &Vault, id: &str) -> Result<hmac::Key, StoreError> {
    validate(id)?;
    let encoded = match &vault.backend {
        Backend::File(_, dir) => {
            let sealed = dir.read(id)?;
            let (nonce, bytes) = sealed.split_at_checked(12).ok_or(StoreError)?;
            vault.open(&super::Stored {
                id: format!("grant-key-{id}"),
                name: "signing".into(),
                revision: 1,
                nonce: nonce.to_vec(),
                bytes: bytes.to_vec(),
            })?
        }
        #[cfg(any(target_os = "macos", test))]
        Backend::Keychain(chain) => chain.read("grant-key", id.as_bytes())?,
    };
    let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| StoreError)?;
    if bytes.len() != 32 {
        return Err(StoreError);
    }
    Ok(hmac::Key::new(hmac::HMAC_SHA256, &bytes))
}

pub(super) fn delete(vault: &Vault, id: &str) -> Result<(), StoreError> {
    validate(id)?;
    match &vault.backend {
        Backend::File(_, dir) => dir.delete(id),
        #[cfg(any(target_os = "macos", test))]
        Backend::Keychain(chain) => {
            chain.remove(&super::keychain::account("grant-key", id.as_bytes()))
        }
    }
}

pub(super) struct Pending<'a> {
    vault: &'a Vault,
    id: Option<String>,
}

impl<'a> Pending<'a> {
    pub(super) fn create(vault: &'a Vault, id: String) -> Result<(Self, hmac::Key), StoreError> {
        validate(&id)?;
        let mut bytes = [0; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| StoreError)?;
        match &vault.backend {
            Backend::File(_, dir) => {
                let sealed = vault.seal(
                    &format!("grant-key-{id}"),
                    1,
                    "signing",
                    URL_SAFE_NO_PAD.encode(bytes),
                )?;
                dir.write(&id, &[sealed.nonce.as_slice(), &sealed.bytes].concat())?;
            }
            #[cfg(any(target_os = "macos", test))]
            Backend::Keychain(chain) => {
                chain.add("grant-key", id.as_bytes(), &URL_SAFE_NO_PAD.encode(bytes))?;
            }
        }
        Ok((
            Self {
                vault,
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
            let _ = delete(self.vault, id);
        }
    }
}
