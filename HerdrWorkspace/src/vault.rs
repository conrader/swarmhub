use crate::{
    ApiError, Workspace,
    core::Failure,
    history::{History, StoreError, now},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{StatusCode, header},
    routing::{get, post},
};
use ring::{
    aead, digest,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path as FilePath,
    sync::Arc,
};

#[cfg(any(target_os = "macos", test))]
mod keychain;
mod requests;
mod cards;
mod grants;
mod grant_keys;
mod session_key;
pub(crate) mod workload;
pub(crate) use requests::{
    NEEDS_SESSION, NOTE, Order, Purchase, SESSION_ENV, USAGE, Verdict, cli, decide_request, is_request_kind, listen,
};

pub(crate) const KEY_FILE: &str = "SWARMHUB_VAULT_KEY_FILE";

#[derive(Clone)]
enum Backend {
    File(Arc<aead::LessSafeKey>, grant_keys::Directory),
    #[cfg(any(target_os = "macos", test))]
    Keychain(keychain::Keychain),
}

#[derive(Clone)]
pub struct Vault {
    backend: Backend,
    fingerprint: digest::Digest,
    requests: requests::Desk,
}

const LOCKED: ApiError = ApiError::Conflict("The vault key does not match the saved vault.");
const DISABLED: ApiError = ApiError::Conflict("Configure a vault key on the workspace host first.");
const CHANGED: ApiError = ApiError::Conflict("This entry changed. Reopen it before trying again.");
const MASTER_HINT: &str = "The vault key file must contain 64 hexadecimal characters.";
const SECRET_LIMIT: usize = 4096;

fn read_key(path: &FilePath) -> Result<[u8; 32], &'static str> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| "Could not read the vault key file.")?;
    let metadata = file
        .metadata()
        .map_err(|_| "Could not inspect the vault key file.")?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err("Use a private regular file for the vault key (mode 0600).");
    }
    let mut input = String::new();
    file.take(67)
        .read_to_string(&mut input)
        .map_err(|_| MASTER_HINT)?;
    if input.len() > 66 {
        return Err(MASTER_HINT);
    }
    let input = input.trim_end_matches(['\r', '\n']);
    if input.len() != 64 || !input.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(MASTER_HINT);
    }
    let mut raw = [0; 32];
    for (i, byte) in raw.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&input[i * 2..i * 2 + 2], 16).map_err(|_| MASTER_HINT)?;
    }
    Ok(raw)
}

/// Makes the key file at `path` when there is none, and checks the one that is there; true when it was made now. A
/// key file is never replaced, and none is made for a vault that was saved with a key that is missing here: a new
/// key could not open it.
pub(crate) fn ensure_key(path: &FilePath, journal: &FilePath) -> Result<bool, String> {
    let kept = || read_key(path).map(|_| false).map_err(str::to_owned);
    match std::fs::symlink_metadata(path) {
        Ok(_) => return kept(),
        Err(why) if why.kind() == ErrorKind::NotFound => {}
        Err(why) => return Err(format!("Could not inspect the vault key file: {why}.")),
    }
    let unreadable = |why: &dyn std::fmt::Display| format!("Could not read the saved vault: {why}.");
    if journal.try_exists().map_err(|why| unreadable(&why))? && saved_with_a_key(journal).map_err(|why| unreadable(&why))? {
        return Err(format!("The saved vault needs the key it was made with. Set {KEY_FILE} to that key file."));
    }
    let unwritable = |why: std::io::Error| format!("Could not save the vault key file: {why}.");
    let folder = path.parent().ok_or("The vault key file needs a folder.")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder).map_err(unwritable)?;
    let mut raw = [0u8; 32];
    SystemRandom::new().fill(&mut raw).map_err(|_| "This computer gave no random numbers for the vault key.")?;
    let hex: String = raw.iter().map(|byte| format!("{byte:02x}")).collect();
    // The file is complete and private before it has its name, and takes the name only while nothing else has it.
    let mut draft = tempfile::NamedTempFile::new_in(folder).map_err(unwritable)?;
    draft.as_file().set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(unwritable)?;
    writeln!(draft, "{hex}").and_then(|()| draft.as_file().sync_all()).map_err(unwritable)?;
    match draft.persist_noclobber(path) {
        Ok(_) => {}
        Err(lost) if lost.error.kind() == ErrorKind::AlreadyExists => return kept(),
        Err(lost) => return Err(unwritable(lost.error)),
    }
    std::fs::File::open(folder).and_then(|folder| folder.sync_all()).map_err(unwritable)?;
    Ok(true)
}

/// Whether the journal holds a vault that was sealed with some key.
fn saved_with_a_key(journal: &FilePath) -> rusqlite::Result<bool> {
    let db = Connection::open_with_flags(journal, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let has = |query| db.query_row(query, [], |row| row.get::<_, bool>(0));
    Ok(has("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='vault_key')")?
        && has("SELECT EXISTS(SELECT 1 FROM vault_key)")?)
}

impl Vault {
    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self::fixture_with_key([1u8; 32])
    }

    #[cfg(test)]
    fn fixture_with_key(raw: [u8; 32]) -> Self {
        let key = aead::UnboundKey::new(&aead::AES_256_GCM, &raw).expect("fixture key");
        let backend = Backend::File(Arc::new(aead::LessSafeKey::new(key)), grant_keys::Directory::fixture());
        let dir = tempfile::tempdir().unwrap();
        Self::new(backend, digest::digest(&digest::SHA256, &raw), &dir.path().join("workspace.sqlite3"))
    }

    fn new(backend: Backend, fingerprint: digest::Digest, journal: &FilePath) -> Self {
        let requests = requests::Desk::new(&backend, journal, &fingerprint);
        Self { backend, fingerprint, requests }
    }

    #[cfg(any(target_os = "macos", test))]
    fn from_keychain(chain: keychain::Keychain, journal: &FilePath) -> Self {
        let fingerprint = digest::digest(&digest::SHA256, chain.service().as_bytes());
        Self::new(Backend::Keychain(chain), fingerprint, journal)
    }

    pub fn configured(journal: &FilePath) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Some(path) = std::env::var_os(KEY_FILE).filter(|path| !path.is_empty()) else {
            #[cfg(target_os = "macos")]
            {
                let keychain = keychain::Keychain::for_workspace(journal);
                return Ok(Some(Self::from_keychain(keychain, journal)));
            }
            #[cfg(not(target_os = "macos"))]
            return Ok(None);
        };
        Self::from_file(FilePath::new(&path), journal).map(Some)
    }

    pub(crate) fn from_file(path: &FilePath, journal: &FilePath) -> Result<Self, Box<dyn std::error::Error>> {
        let raw = read_key(path)?;
        let fingerprint = digest::digest(&digest::SHA256, &raw);
        let key = aead::UnboundKey::new(&aead::AES_256_GCM, &raw).map_err(|_| MASTER_HINT)?;
        let backend = Backend::File(Arc::new(aead::LessSafeKey::new(key)), grant_keys::Directory::beside(path));
        Ok(Self::new(backend, fingerprint, journal))
    }

    pub(crate) fn session(&self, launch: &str, bot: &str) -> Option<String> {
        self.bot_session(launch, bot, None)
    }

    pub(crate) fn bot_session(&self, launch: &str, bot: &str, owner: Option<&str>) -> Option<String> {
        self.requests.issue(launch, bot, owner)
    }

    fn fingerprint_matches(db: &Connection, fingerprint: &digest::Digest) -> rusqlite::Result<bool> {
        let saved = db
            .query_row(
                "SELECT fingerprint FROM vault_key WHERE singleton=1",
                [],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        Ok(saved.as_deref().is_none_or(|saved| saved == fingerprint.as_ref()))
    }

    fn check(&self, db: &Connection) -> Result<(), ApiError> {
        if !Self::fingerprint_matches(db, &self.fingerprint).map_err(StoreError::from)? {
            return Err(LOCKED);
        }
        Ok(())
    }

    fn seal(
        &self,
        id: &str,
        revision: i64,
        name: &str,
        value: String,
    ) -> Result<Sealed, StoreError> {
        self.seal_kind(Kind::Secret, id, revision, name, value)
    }

    fn seal_kind(
        &self,
        kind: Kind,
        id: &str,
        revision: i64,
        name: &str,
        value: String,
    ) -> Result<Sealed, StoreError> {
        let mut nonce = [0; 12];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| StoreError)?;
        match &self.backend {
            Backend::File(key, _) => {
                let mut bytes = value.into_bytes();
                key.seal_in_place_append_tag(
                    aead::Nonce::assume_unique_for_key(nonce),
                    aead::Aad::from(scope(kind, id, revision, name)),
                    &mut bytes,
                )
                .map_err(|_| StoreError)?;
                Ok(Sealed::encrypted(nonce, bytes))
            }
            #[cfg(any(target_os = "macos", test))]
            Backend::Keychain(keychain) => {
                let payload = format!("{}\0{value}", scope(kind, id, revision, name));
                let account = keychain.add(id, &nonce, &payload)?;
                Ok(Sealed {
                    nonce,
                    bytes: keychain::MARKER.to_vec(),
                    pending: Some((keychain.clone(), account)),
                })
            }
        }
    }

    /// The value of a secret. Everything that hands a value out as text goes through here, so a payment card is
    /// refused here whatever approval the caller found.
    fn open(&self, stored: &Stored) -> Result<String, StoreError> {
        if stored.kind != Kind::Secret {
            return Err(StoreError);
        }
        self.unseal(stored)
    }

    /// Decrypts an entry of any kind. Only for `open`, `cards` and sealing the same content again under a new name.
    fn unseal(&self, stored: &Stored) -> Result<String, StoreError> {
        match &self.backend {
            Backend::File(key, _) => {
                let mut bytes = stored.bytes.clone();
                let nonce = aead::Nonce::try_assume_unique_for_key(&stored.nonce)
                    .map_err(|_| StoreError)?;
                let data = key
                    .open_in_place(
                        nonce,
                        aead::Aad::from(scope(stored.kind, &stored.id, stored.revision, &stored.name)),
                        &mut bytes,
                    )
                    .map_err(|_| StoreError)?;
                Ok(std::str::from_utf8(data)
                    .map_err(|_| StoreError)?
                    .to_owned())
            }
            #[cfg(any(target_os = "macos", test))]
            Backend::Keychain(keychain) if stored.bytes == keychain::MARKER => {
                let payload = keychain.read(&stored.id, &stored.nonce)?;
                let (bound, value) = payload.split_once('\0').ok_or(StoreError)?;
                if bound != scope(stored.kind, &stored.id, stored.revision, &stored.name) {
                    return Err(StoreError);
                }
                Ok(value.to_owned())
            }
            #[cfg(any(target_os = "macos", test))]
            Backend::Keychain(keychain) if stored.bytes == keychain::LEGACY_MARKER => {
                // An old value was never bound to its entry and holds no control character. One that does is a newer,
                // bound value (maybe a card) whose marker was changed to skip the check above.
                let value = keychain.read(&stored.id, &stored.nonce)?;
                if stored.kind != Kind::Secret || value.contains('\0') {
                    return Err(StoreError);
                }
                Ok(value)
            }
            #[cfg(any(target_os = "macos", test))]
            Backend::Keychain(_) => Err(StoreError),
        }
    }

    fn check_exec_entry(&self, stored: &Stored) -> Result<(), ApiError> {
        stored.require_secret()?;
        #[cfg(any(target_os = "macos", test))]
        if matches!(&self.backend, Backend::Keychain(_)) && stored.bytes == keychain::LEGACY_MARKER {
            return Err(ApiError::Conflict("Replace the value in Vault settings before allowing agent access to this entry."));
        }
        self.open(stored).map(drop).map_err(ApiError::from)
    }

    fn schedule_retirement(&self, db: &Connection, stored: &Stored) -> Result<(), StoreError> {
        self.retire_account(db, &stored.id, &stored.nonce)
    }

    fn retire_account(&self, _db: &Connection, _id: &str, _nonce: &[u8]) -> Result<(), StoreError> {
        #[cfg(any(target_os = "macos", test))]
        if matches!(&self.backend, Backend::Keychain(_)) {
            _db.execute(
                "INSERT OR IGNORE INTO vault_keychain_retirements (account) VALUES (?1)",
                [keychain::account(_id, _nonce)],
            )?;
        }
        Ok(())
    }

    pub(crate) fn finish_retirements(&self, _db: &Connection) {
        #[cfg(any(target_os = "macos", test))]
        if let Backend::Keychain(keychain) = &self.backend {
            let remove = || -> Result<(), ApiError> {
                self.check(_db)?;
                let mut statement = _db
                    .prepare("SELECT account FROM vault_keychain_retirements")
                    .map_err(StoreError::from)?;
                let accounts = statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
                    .map_err(StoreError::from)?;
                for account in accounts {
                    if keychain.remove(&account).is_ok() {
                        _db.execute(
                            "DELETE FROM vault_keychain_retirements WHERE account=?1",
                            [account],
                        )
                        .map_err(StoreError::from)?;
                    }
                }
                Ok(())
            };
            // Failed retirements remain queued for a later retry.
            let _ = remove();
        }
    }

    fn register(&self, db: &Connection) -> Result<(), ApiError> {
        self.check(db)?;
        db.execute(
            "INSERT INTO vault_key VALUES (1,?1) ON CONFLICT(singleton) DO NOTHING",
            [self.fingerprint.as_ref()],
        )
        .map_err(StoreError::from)?;
        Ok(())
    }

    pub fn lookup(&self, history: &History, name: &str) -> Result<Option<String>, ApiError> {
        Ok(self
            .lookup_versioned(history, name)?
            .map(|(secret, _, _)| secret))
    }

    pub(crate) fn lookup_versioned(
        &self,
        history: &History,
        name: &str,
    ) -> Result<Option<(String, String, i64)>, ApiError> {
        let db = history.db()?;
        self.check(&db)?;
        saved(&db, name)?
            .map(|stored| {
                stored.require_secret()?;
                Ok((self.open(&stored)?, stored.id, stored.revision))
            })
            .transpose()
    }

    pub(crate) fn put_connector(
        &self,
        history: &History,
        name: &str,
        value: String,
    ) -> Result<(), ApiError> {
        validate_value(&value)?;
        let mut db = history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let old = saved(&tx, name)?;
        if let Some(old) = &old {
            old.require_secret()?;
        }
        let (_, sealed) = match &old {
            Some(old) => self.update(&tx, old, &old.name, value)?,
            None => self.create(&tx, name, value)?,
        };
        if let Some(old) = &old {
            self.schedule_retirement(&tx, old)?;
        }
        tx.commit().map_err(StoreError::from)?;
        sealed.commit();
        if let Some(old) = &old {
            self.requests.invalidate(old);
        }
        self.finish_retirements(&db);
        Ok(())
    }

    pub(crate) fn remove_connector(&self, history: &History, name: &str) -> Result<(), ApiError> {
        let mut db = history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        self.check(&tx)?;
        let old = saved(&tx, name)?;
        if let Some(old) = &old {
            old.require_secret()?;
            grants::invalidate(&tx, self, &old.id)?;
            tx.execute("DELETE FROM vault_secrets WHERE id=?1", [&old.id])
                .map_err(StoreError::from)?;
            self.schedule_retirement(&tx, old)?;
        }
        tx.commit().map_err(StoreError::from)?;
        if let Some(old) = &old {
            self.requests.invalidate(old);
        }
        self.finish_retirements(&db);
        Ok(())
    }

    /// Pre-flight check for blind browser password generation: validates the secret name, verifies
    /// the Vault key is unlocked, and refuses if an entry with `name` already exists.
    pub(crate) fn check_can_create_blind(&self, history: &History, name: &str) -> Result<(), String> {
        let name = checked_name(name).map_err(|_| {
            "Invalid vault_name: use 1–80 ASCII letters, numbers, spaces, dots, dashes, or underscores."
                .to_string()
        })?;
        if workload::reserved_name(name) {
            return Err("That Vault name is reserved and cannot be used by a bot.".into());
        }
        let db = history
            .db()
            .map_err(|_| "Vault database is unavailable.".to_string())?;
        self.check(&db).map_err(|_| {
            "Vault is locked or its key does not match the saved vault. Unlock Vault before generating a password."
                .to_string()
        })?;
        if saved(&db, name)
            .map_err(|_| "Could not inspect Vault entries.".to_string())?
            .is_some()
        {
            return Err(format!(
                "A Vault entry named '{name}' already exists. Choose a different vault_name to avoid overwriting existing credentials."
            ));
        }
        Ok(())
    }

    /// Stores a newly generated secret directly into Vault without granting bot read access.
    /// Fails closed if Vault is locked, the name is invalid/reserved, or `name` already exists.
    /// Returns `(entry_id, revision)` on success.
    pub(crate) fn create_blind(
        &self,
        history: &History,
        name: &str,
        value: String,
    ) -> Result<(String, i64), String> {
        let name = checked_name(name).map_err(|_| {
            "Invalid vault_name: use 1–80 ASCII letters, numbers, spaces, dots, dashes, or underscores."
                .to_string()
        })?;
        if workload::reserved_name(name) {
            return Err("That Vault name is reserved and cannot be used by a bot.".into());
        }
        validate_value(&value).map_err(|_| {
            "Generated password did not satisfy Vault value constraints.".to_string()
        })?;
        let mut db = history
            .db()
            .map_err(|_| "Vault database is unavailable.".to_string())?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| "Could not open Vault transaction.".to_string())?;
        let (entry, sealed) = self.create(&tx, name, value).map_err(|err| match err {
            ApiError::Conflict(msg) if msg.contains("already in the vault") => format!(
                "A Vault entry named '{name}' already exists. Choose a different vault_name to avoid overwriting existing credentials."
            ),
            ApiError::Conflict(msg) => msg.to_string(),
            _ => "Could not save generated secret to Vault.".to_string(),
        })?;
        tx.commit()
            .map_err(|_| "Could not commit generated secret to Vault.".to_string())?;
        sealed.commit();
        Ok((entry.id, entry.revision))
    }

    /// Best-effort rollback of a freshly created blind entry when zero fields were filled.
    /// Deletes only if the row still matches the exact `(id, revision)`.
    pub(crate) fn rollback_blind(&self, history: &History, id: &str, revision: i64) {
        let Ok(mut db) = history.db() else { return };
        let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) else {
            return;
        };
        if self.check(&tx).is_err() {
            return;
        }
        let Ok(old) = version(&tx, id, revision) else {
            return;
        };
        if old.kind != Kind::Secret {
            return;
        }
        if tx
            .execute(
                "DELETE FROM vault_secrets WHERE id=?1 AND revision=?2",
                params![id, revision],
            )
            .is_err()
        {
            return;
        }
        let _ = self.schedule_retirement(&tx, &old);
        if tx.commit().is_ok() {
            self.finish_retirements(&db);
        }
    }

    /// Opens a Vault secret for blind browser filling ONLY if `bot` has a verified permanent Vault
    /// grant (`vault_bot_grants`) or `launch` has an active approved Vault request for `name`.
    /// Fails closed without leaking whether `name` exists when unauthorized.
    pub(crate) fn lookup_authorized_for_browser(
        &self,
        history: &History,
        bot: &str,
        launch: &str,
        name: &str,
    ) -> Result<String, String> {
        let name = checked_name(name).map_err(|_| {
            "Invalid vault_name: use 1–80 ASCII letters, numbers, spaces, dots, dashes, or underscores."
                .to_string()
        })?;
        if workload::reserved_name(name) {
            return Err(format!(
                "Bot is not authorized to access Vault secret '{name}'."
            ));
        }
        let db = history
            .db()
            .map_err(|_| "Vault database is unavailable.".to_string())?;
        self.check(&db).map_err(|_| {
            "Vault is locked or its key does not match the saved vault.".to_string()
        })?;
        if let Some(stored) = grants::authorized(&db, self, Some(bot), name)
            .map_err(|_| "Could not verify Vault grant.".to_string())?
        {
            self.check_exec_entry(&stored).map_err(|err| match err {
                ApiError::Conflict(msg) => msg.to_string(),
                _ => "Could not open Vault secret.".to_string(),
            })?;
            return self
                .open(&stored)
                .map_err(|_| "Could not decrypt Vault secret.".to_string());
        }
        if let Some(secret) = self
            .requests
            .take_approved_for_launch(&db, self, bot, launch, name, now())
            .map_err(|_| "Could not verify Vault approval.".to_string())?
        {
            return Ok(secret);
        }
        Err(format!(
            "Bot is not authorized to fill Vault secret '{name}'. Request Vault access first or ask the person to grant access in Settings → Vault."
        ))
    }

    #[cfg(test)]
    pub(crate) fn grant_for_test(
        &self,
        history: &History,
        bot: &str,
        bot_label: &str,
        name: &str,
    ) -> Result<(), String> {
        let mut db = history.db().map_err(|_| "db open failed".to_string())?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        self.check(&tx).map_err(|_| "locked".to_string())?;
        let entry = saved(&tx, name)
            .map_err(|_| "saved lookup failed".to_string())?
            .ok_or_else(|| "missing vault entry".to_string())?;
        let pending = grants::create(&tx, self, bot, bot_label, &entry)
            .map_err(|_| "grant create failed".to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        pending.commit();
        Ok(())
    }

    fn create(
        &self,
        db: &Connection,
        name: &str,
        value: String,
    ) -> Result<(Entry, Sealed), ApiError> {
        self.create_kind(db, Kind::Secret, name, value)
    }

    fn create_kind(
        &self,
        db: &Connection,
        kind: Kind,
        name: &str,
        value: String,
    ) -> Result<(Entry, Sealed), ApiError> {
        self.register(db)?;
        if saved(db, name)?.is_some() {
            return Err(ApiError::Conflict("That name is already in the vault."));
        }
        let id: String = db
            .query_row("SELECT lower(hex(randomblob(16)))", [], |row| row.get(0))
            .map_err(StoreError::from)?;
        let sealed = self.seal_kind(kind, &id, 1, name, value)?;
        let row = db.query_row(
            "INSERT INTO vault_secrets (id,name,revision,updated_ms,nonce,ciphertext,kind) VALUES (?1,?2,1,?3,?4,?5,?6)
             RETURNING id,name,revision,updated_ms,kind",
            params![id,name,now(),sealed.nonce.as_slice(),sealed.bytes,kind.column()],entry,
        ).map_err(StoreError::from)?;
        Ok((row, sealed))
    }

    /// Seals new content for an entry, which keeps its kind, and revokes every grant for it.
    fn update(
        &self,
        db: &Connection,
        old: &Stored,
        name: &str,
        value: String,
    ) -> Result<(Entry, Sealed), ApiError> {
        self.check(db)?;
        if saved(db, name)?.is_some_and(|existing| existing.id != old.id) {
            return Err(ApiError::Conflict("That name is already in the vault."));
        }
        grants::invalidate(db, self, &old.id)?;
        let revision = old.revision.checked_add(1).ok_or(StoreError)?;
        let sealed = self.seal_kind(old.kind, &old.id, revision, name, value)?;
        let row = db.query_row(
            "UPDATE vault_secrets SET name=?2,revision=?3,updated_ms=?4,nonce=?5,ciphertext=?6 WHERE id=?1
             RETURNING id,name,revision,updated_ms,kind",
            params![old.id,name,revision,now(),sealed.nonce.as_slice(),sealed.bytes],entry,
        ).map_err(StoreError::from)?;
        Ok((row, sealed))
    }
}

struct Sealed {
    nonce: [u8; 12],
    bytes: Vec<u8>,
    #[cfg(any(target_os = "macos", test))]
    pending: Option<(keychain::Keychain, String)>,
}

impl Sealed {
    fn encrypted(nonce: [u8; 12], bytes: Vec<u8>) -> Self {
        Self {
            nonce,
            bytes,
            #[cfg(any(target_os = "macos", test))]
            pending: None,
        }
    }

    #[cfg(not(any(target_os = "macos", test)))]
    fn commit(self) {}

    #[cfg(any(target_os = "macos", test))]
    fn commit(mut self) {
        self.pending = None;
    }
}

#[cfg(any(target_os = "macos", test))]
impl Drop for Sealed {
    fn drop(&mut self) {
        if let Some((keychain, account)) = self.pending.take() {
            let _ = keychain.remove(&account);
        }
    }
}

/// What an entry holds. SQLite is agent-writable, so the column only says how to try to open the entry: the kind is
/// also part of what its encryption is bound to (`scope`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Secret,
    Card,
}

impl Kind {
    /// Anything unknown counts as a card, the kind that no text path opens.
    fn read(column: &str) -> Self {
        if column == "secret" { Self::Secret } else { Self::Card }
    }

    fn column(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::Card => "card",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Stored {
    id: String,
    name: String,
    revision: i64,
    nonce: Vec<u8>,
    bytes: Vec<u8>,
    kind: Kind,
}

impl Stored {
    /// Says why, where `Vault::open` would only fail.
    fn require_secret(&self) -> Result<(), ApiError> {
        match self.kind {
            Kind::Secret => Ok(()),
            Kind::Card => Err(cards::REFUSED),
        }
    }
}

fn stored(row: &rusqlite::Row<'_>) -> rusqlite::Result<Stored> {
    Ok(Stored {
        id: row.get(0)?,
        name: row.get(1)?,
        revision: row.get(2)?,
        nonce: row.get(3)?,
        bytes: row.get(4)?,
        kind: Kind::read(&row.get::<_, String>(5)?),
    })
}

fn saved(db: &Connection, name: &str) -> Result<Option<Stored>, StoreError> {
    Ok(db
        .query_row(
            "SELECT id,name,revision,nonce,ciphertext,kind FROM vault_secrets WHERE name=?1",
            [name],
            stored,
        )
        .optional()?)
}

fn version(db: &Connection, id: &str, revision: i64) -> Result<Stored, ApiError> {
    db.query_row(
        "SELECT id,name,revision,nonce,ciphertext,kind FROM vault_secrets WHERE id=?1 AND revision=?2",
        params![id, revision],
        stored,
    )
    .optional()
    .map_err(StoreError::from)?
    .ok_or(CHANGED)
}

/// What the encryption of an entry is bound to. Secrets keep the form they were always sealed with.
fn scope(kind: Kind, id: &str, revision: i64, name: &str) -> String {
    match kind {
        Kind::Secret => format!("swarmhub-vault/v1:{id}:{revision}:{name}"),
        Kind::Card => format!("swarmhub-vault/v2:card:{id}:{revision}:{name}"),
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name.trim() == name
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b" ._-".contains(&c))
}

fn validate_value(value: &str) -> Result<(), Failure> {
    if value.is_empty() || value.len() > SECRET_LIMIT || value.chars().any(char::is_control) {
        return Err(Failure::Input("Enter a value of 1–4096 bytes on one line."));
    }
    Ok(())
}

#[derive(Serialize)]
struct Entry {
    id: String,
    name: String,
    revision: i64,
    updated_ms: i64,
    kind: Kind,
    #[serde(flatten)]
    card: Option<cards::Summary>,
}

#[derive(Serialize)]
struct Binding {
    name: String,
    used_by: Vec<&'static str>,
    present: bool,
}

fn entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: row.get(0)?,
        name: row.get(1)?,
        revision: row.get(2)?,
        updated_ms: row.get(3)?,
        kind: Kind::read(&row.get::<_, String>(4)?),
        card: None,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replace {
    value: String,
    revision: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Remove {
    revision: i64,
}

#[derive(Serialize)]
struct RevealedSecret {
    name: String,
    value: String,
}

pub fn routes() -> Router<Workspace> {
    Router::new()
        .route(
            "/vault.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/vault.js"),
                )
            }),
        )
        .route("/api/vault", get(list).post(create))
        .route("/api/vault/recover-session", post(recover_session))
        .route("/api/vault/secrets/{name}/reveal", post(reveal))
        .route("/api/vault/{id}/replace", post(replace))
        .route("/api/vault/{id}/rename", post(rename))
        .route("/api/vault/{id}/remove", post(remove))
        .merge(requests::routes())
        .merge(cards::routes())
        .merge(grants::routes())
        .layer(DefaultBodyLimit::max(32 * 1024))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recovery {
    core: String,
    bot: String,
    target: crate::groups::Target,
}

fn recovery_owner(db: &Connection, key: &str, body: &Recovery) -> rusqlite::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM journal j WHERE j.launch_key=?1 AND j.core_id=?2
        AND j.address=?3 AND j.created_ms=?4 AND j.parent_bot_id=?5
        AND NOT EXISTS(SELECT 1 FROM helpers WHERE launch=j.id)
        AND NOT EXISTS(SELECT 1 FROM helpers h JOIN journal child ON child.id=h.launch
            WHERE h.parent_key=j.launch_key AND child.state='pending')
        AND NOT EXISTS(SELECT 1 FROM journal task WHERE task.core_id=j.core_id AND task.address=j.address
            AND task.created_ms=j.created_ms AND task.kind='task' AND task.state='pending'))",
        params![key,body.core,body.target.address,body.target.created_ms,body.bot], |r|r.get(0))
}

fn has_live_helper_for_parent(
    db: &Connection,
    core_id: &str,
    address: &str,
    created_ms: u64,
    agents: &[crate::core::Terminal],
) -> rusqlite::Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT 1 FROM helpers h
         JOIN journal child ON child.id=h.launch
         JOIN journal p ON p.launch_key=h.parent_key
         WHERE child.launch_key=?1 AND p.core_id=?2 AND p.address=?3 AND p.created_ms=?4
         LIMIT 1",
    )?;
    for key in agents.iter().filter(|a| a.state == "live").filter_map(crate::core::Terminal::launch_key) {
        if stmt.exists(params![key, core_id, address, created_ms])? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn recover_session(State(w): State<Workspace>, body: Result<Json<Recovery>, JsonRejection>)
    -> Result<Json<serde_json::Value>,ApiError>
{
    let body = secret_body(body)?;
    let vault = w.vault.as_ref().ok_or(DISABLED)?;
    let conflict = || ApiError::Conflict("The Vault session changed or is busy. Refresh the bot’s Details and try again when its helpers finish.");
    let _turn = crate::task_turn(&w,&body.target.address,body.target.created_ms).await;
    let (agents, holder_listed) = w.listed_agents().await?;
    // A helper that the holder did not list can still be working for this session.
    if !holder_listed { return Err(conflict()); }
    {
        let db = w.history.reader().map_err(StoreError::from)?;
        if has_live_helper_for_parent(&db, &body.core, &body.target.address, body.target.created_ms, &agents)
            .map_err(StoreError::from)?
        {
            return Err(conflict());
        }
    }
    let agent = w.session_under(&body.core,&body.target.address,body.target.created_ms).await?.ok_or_else(conflict)?;
    agent.require_live()?;
    vault.ensure_session_signer(w.history.file()).await.map_err(ApiError::Conflict)?;
    if vault.session_credentials_stale(agent.created_ms, agent.vault_kid()) != Some(true)
        || !agent.status.as_ref().is_some_and(|s| matches!(s.state.as_str(),"idle"|"done"))
        || agent.first_message.as_ref().is_some_and(|f| !f.sent) { return Err(conflict()); }
    {
        let db = w.history.db()?;
        vault.check(&db)?;
        if !recovery_owner(&db,agent.launch_key().ok_or_else(conflict)?,&body).map_err(StoreError::from)? {
            return Err(conflict());
        }
    }
    w.end_agent(&agent).await?;
    Ok(Json(serde_json::json!({"ended":true})))
}

async fn list(State(w): State<Workspace>) -> Result<Json<serde_json::Value>, ApiError> {
    let Some(vault) = w.vault else {
        return Ok(Json(serde_json::json!({"configured":false,"entries":[]})));
    };
    let db = w.history.db()?;
    vault.check(&db)?;
    vault.finish_retirements(&db);
    let mut rows = db
        .prepare(
            "SELECT id,name,revision,updated_ms,kind FROM vault_secrets ORDER BY name COLLATE NOCASE",
        )
        .map_err(StoreError::from)?;
    let mut values = rows
        .query_map([], entry)
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(StoreError::from)?;
    for entry in &mut values {
        vault.describe_card(&db, entry);
    }
    let mut bindings: Vec<Binding> = Vec::new();
    for (name, consumer) in [
        (
            w.drive_files
                .as_ref()
                .and_then(crate::drive_files::Drive::vault_entry),
            "Google Drive",
        ),
        (
            w.connected_files
                .as_ref()
                .and_then(crate::webdav::Folder::vault_entry),
            "Connected files",
        ),
        (
            w.slack
                .as_ref()
                .and_then(crate::slack_events::Signing::vault_entry),
            "Slack events",
        ),
    ] {
        let Some(name) = name else {
            continue;
        };
        if let Some(entry) = bindings
            .iter_mut()
            .find(|entry| entry.name.eq_ignore_ascii_case(name))
        {
            entry.used_by.push(consumer);
        } else {
            bindings.push(Binding {
                name: name.to_owned(),
                used_by: vec![consumer],
                present: values
                    .iter()
                    .any(|entry| entry.name.eq_ignore_ascii_case(name)),
            });
        }
    }
    Ok(Json(
        serde_json::json!({"configured":true,"entries":values,"bindings":bindings,"grants":grants::list(&db, &vault)?}),
    ))
}

fn secret_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    body.map(|Json(body)| body)
        .map_err(|_| Failure::Input("The vault request is invalid.").into())
}

async fn create(
    State(w): State<Workspace>,
    body: Result<Json<Create>, JsonRejection>,
) -> Result<(StatusCode, Json<Entry>), ApiError> {
    let body = secret_body(body)?;
    let vault = w.vault.ok_or(DISABLED)?;
    let name = checked_name(&body.name)?;
    validate_value(&body.value)?;
    let mut db = w.history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    let (row, sealed) = vault.create(&tx, name, body.value)?;
    tx.commit().map_err(StoreError::from)?;
    sealed.commit();
    Ok((StatusCode::CREATED, Json(row)))
}

fn checked_name(name: &str) -> Result<&str, Failure> {
    let name = name.trim();
    if !valid_name(name) {
        return Err(Failure::Input(
            "Use a name of 1–80 letters, numbers, spaces, dots, dashes, or underscores.",
        ));
    }
    Ok(name)
}

async fn replace(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Result<Json<Replace>, JsonRejection>,
) -> Result<Json<Entry>, ApiError> {
    let body = secret_body(body)?;
    validate_value(&body.value)?;
    change(&w, &id, body.revision, None, Some(body.value)).map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    name: String,
    revision: i64,
}

async fn rename(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Result<Json<Rename>, JsonRejection>,
) -> Result<Json<Entry>, ApiError> {
    let body = secret_body(body)?;
    change(
        &w,
        &id,
        body.revision,
        Some(checked_name(&body.name)?),
        None,
    )
    .map(Json)
}

fn change(
    w: &Workspace,
    id: &str,
    revision: i64,
    name: Option<&str>,
    value: Option<String>,
) -> Result<Entry, ApiError> {
    let vault = w.vault.as_ref().ok_or(DISABLED)?;
    let mut db = w.history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    vault.check(&tx)?;
    let old = version(&tx, id, revision)?;
    let value = match value {
        Some(value) => {
            old.require_secret()?;
            value
        }
        None => {
            if old.kind == Kind::Card {
                cards::label(name.unwrap_or(&old.name))?;
            }
            vault.unseal(&old)?
        }
    };
    let (mut row, sealed) = vault.update(&tx, &old, name.unwrap_or(&old.name), value)?;
    vault.schedule_retirement(&tx, &old)?;
    tx.commit().map_err(StoreError::from)?;
    sealed.commit();
    vault.requests.invalidate(&old);
    vault.finish_retirements(&db);
    vault.describe_card(&db, &mut row);
    Ok(row)
}

async fn remove(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Result<Json<Remove>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let body = secret_body(body)?;
    let vault = w.vault.ok_or(DISABLED)?;
    let mut db = w.history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    vault.check(&tx)?;
    let old = version(&tx, &id, body.revision)?;
    grants::invalidate(&tx, &vault, &old.id)?;
    tx.execute("DELETE FROM vault_secrets WHERE id=?1", [&id])
        .map_err(StoreError::from)?;
    vault.schedule_retirement(&tx, &old)?;
    tx.commit().map_err(StoreError::from)?;
    vault.requests.invalidate(&old);
    vault.finish_retirements(&db);
    Ok(Json(serde_json::json!({"removed":true})))
}

async fn reveal(
    State(w): State<Workspace>,
    Path(name): Path<String>,
) -> Result<([(header::HeaderName, &'static str); 1], Json<RevealedSecret>), ApiError> {
    let vault = w.vault.ok_or(DISABLED)?;
    if !valid_name(&name) {
        return Err(Failure::Input(
            "Use a name of 1–80 letters, numbers, spaces, dots, dashes, or underscores.",
        )
        .into());
    }
    let db = w.history.db()?;
    vault.check(&db)?;
    let stored = saved(&db, &name)?.ok_or(ApiError::NotFound)?;
    stored.require_secret()?;
    let value = vault.open(&stored)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(RevealedSecret {
            name: stored.name,
            value,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_is_bound_to_an_idle_launch_of_the_same_bot_and_core() {
        let (_tmp,history) = crate::bots::testing::journal(&[]);
        let (id,key) = history.start_launch("workspace","fixture","test",None,"{}","").unwrap().unwrap();
        let db = history.db().unwrap();
        db.execute("UPDATE journal SET state='sent',address='a',created_ms=2,parent_bot_id='owner' WHERE id=?", [id]).unwrap();
        let mut body = Recovery { bot:"owner".into(), core:"workspace".into(), target:crate::groups::Target {address:"a".into(),created_ms:2} };
        assert!(recovery_owner(&db,&key,&body).unwrap());
        body.core = "different".into();
        assert!(!recovery_owner(&db,&key,&body).unwrap());
        body.core = "workspace".into();
        body.bot = "other".into();
        assert!(!recovery_owner(&db,&key,&body).unwrap());
        body.bot = "owner".into();
        db.execute("UPDATE journal SET state='pending' WHERE id=?",[id]).unwrap();
        assert!(!recovery_owner(&db,&key,&body).unwrap());
    }

    fn mode(path: &FilePath) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_missing_key_file_is_made_private_and_random() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("config/one/vault-key"), dir.path().join("config/two/vault-key"));
        let journal = dir.path().join("workspace.sqlite3");
        assert_eq!(ensure_key(&one, &journal), Ok(true));
        assert_eq!(ensure_key(&two, &journal), Ok(true));
        assert_eq!((mode(&one), mode(one.parent().unwrap())), (0o600, 0o700));
        assert_ne!(read_key(&one).unwrap(), read_key(&two).unwrap());
        assert_ne!(read_key(&one).unwrap(), [0; 32]);
        // Nothing but the key is left in its folder, and no journal was made by looking for one.
        assert_eq!(std::fs::read_dir(one.parent().unwrap()).unwrap().count(), 1);
        assert!(!journal.exists());
    }

    #[test]
    fn a_key_file_that_is_there_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (key, journal) = (dir.path().join("vault-key"), dir.path().join("workspace.sqlite3"));
        let write = |text: &str, mode: u32| {
            std::fs::write(&key, text).unwrap();
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let mine = "ab".repeat(32);
        write(&mine, 0o600);
        assert_eq!(ensure_key(&key, &journal), Ok(false));
        assert_eq!(std::fs::read_to_string(&key).unwrap(), mine);
        // Not even one that cannot be used: open to others, cut short, or empty.
        for (text, permissions) in [(mine.as_str(), 0o644), ("abcd", 0o600), ("", 0o600)] {
            write(text, permissions);
            assert!(ensure_key(&key, &journal).is_err());
            assert_eq!((std::fs::read_to_string(&key).unwrap().as_str(), mode(&key)), (text, permissions));
        }
        // Nor a link, even one that leads nowhere.
        std::fs::remove_file(&key).unwrap();
        std::os::unix::fs::symlink(dir.path().join("gone"), &key).unwrap();
        assert!(ensure_key(&key, &journal).is_err());
        assert!(std::fs::symlink_metadata(&key).unwrap().is_symlink() && !dir.path().join("gone").exists());
    }

    #[test]
    fn a_made_key_opens_the_vault_again_and_a_lost_one_is_not_made_anew() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let history = History::open_at(dir.path()).unwrap();
        let key = dir.path().join("config/vault-key");
        // The journal of a workspace that never used Vault does not stand in the way.
        assert_eq!(ensure_key(&key, history.file()), Ok(true));
        let vault = Vault::from_file(&key, history.file()).unwrap();
        vault.put_connector(&history, "Example", "synthetic-secret-fixture".into()).unwrap();
        assert_eq!(ensure_key(&key, history.file()), Ok(false));
        let again = Vault::from_file(&key, history.file()).unwrap();
        assert_eq!(again.lookup(&history, "Example").unwrap().as_deref(), Some("synthetic-secret-fixture"));
        std::fs::remove_file(&key).unwrap();
        assert!(ensure_key(&key, history.file()).unwrap_err().contains(KEY_FILE));
        assert!(!key.exists());
    }

    #[test]
    fn encrypted_entries_survive_reopen_and_rename_binds_ciphertext_to_new_revision() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let history = History::open_at(dir.path()).unwrap();
        let vault = Vault::fixture();
        let value = "synthetic-secret-fixture";
        vault
            .put_connector(&history, "Example", value.into())
            .unwrap();
        let db = history.db().unwrap();
        let old = saved(&db, "example").unwrap().unwrap();
        assert_eq!(old.bytes.len(), value.len() + 16);
        assert!(
            !old.bytes
                .windows(value.len())
                .any(|part| part == value.as_bytes())
        );
        let (new, sealed) = vault
            .update(&db, &old, "Renamed", vault.open(&old).unwrap())
            .unwrap();
        sealed.commit();
        assert_eq!(new.id, old.id);
        assert_eq!(new.revision, 2);
        assert!(version(&db, &old.id, old.revision).is_err());
        let mut tampered = saved(&db, "Renamed").unwrap().unwrap();
        tampered.bytes = old.bytes;
        tampered.nonce = old.nonce;
        assert!(vault.open(&tampered).is_err());
        drop(db);
        drop(history);
        let history = History::open_at(dir.path()).unwrap();
        assert!(vault.lookup(&history, "Example").unwrap().is_none());
        assert_eq!(
            vault.lookup(&history, "Renamed").unwrap().as_deref(),
            Some(value)
        );
        vault.remove_connector(&history, "Renamed").unwrap();
        assert!(vault.lookup(&history, "Renamed").unwrap().is_none());
    }

    #[test]
    fn keychain_backend_scopes_items_and_retires_revisions_with_a_fake_keychain() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let other = tempfile::tempdir().unwrap();
        let history = History::open_at(dir.path()).unwrap();
        let keychain = keychain::Keychain::fixture(history.file());
        assert_ne!(keychain.service(), keychain::Keychain::for_workspace(&other.path().join("workspace.sqlite3")).service());
        let vault = Vault::from_keychain(keychain.clone(), history.file());
        let value = "synthetic-keychain-value";
        vault.put_connector(&history, "Example", value.into()).unwrap();
        let mut old = saved(&history.db().unwrap(), "Example").unwrap().unwrap();
        assert_eq!(old.bytes, keychain::MARKER);
        assert_eq!(vault.open(&old).unwrap(), value);
        vault.check_exec_entry(&old).unwrap();
        old.name = "Forged".into();
        assert!(vault.check_exec_entry(&old).is_err());
        old.name = "Example".into();
        old.bytes = keychain::LEGACY_MARKER.to_vec();
        assert!(vault.check_exec_entry(&old).is_err());

        let staged = vault.seal("staged", 1, "Example", value.into()).unwrap();
        assert!(keychain.read("staged", &staged.nonce).is_ok());
        let nonce = staged.nonce;
        drop(staged);
        assert!(keychain.read("staged", &nonce).is_err());

        vault.put_connector(&history, "Example", "synthetic-replacement".into()).unwrap();
        assert!(keychain.read(&old.id, &old.nonce).is_err());
        let new = saved(&history.db().unwrap(), "Example").unwrap().unwrap();
        assert_eq!(vault.open(&new).unwrap(), "synthetic-replacement");
        vault.remove_connector(&history, "Example").unwrap();
        assert!(keychain.read(&new.id, &new.nonce).is_err());
    }

    #[test]
    fn key_file_rejects_public_modes_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("workspace.sqlite3");
        let path = dir.path().join("fixture-key");
        let key = "00".repeat(32);
        std::fs::write(&path, key).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Vault::from_file(&path, &journal).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(Vault::from_file(&path, &journal).is_ok());
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        assert!(Vault::from_file(&alias, &journal).is_err());
    }
}
