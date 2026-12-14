//! The journal cannot select the signing account or supply ciphertext for it.
use super::{Backend, StoreError, now};
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};

const SLOT: &str = "session-signing-v1";
// Disjoint from every journal entry and grant key, even with forged entry metadata.
const AAD: &[u8] = b"swarmhub-vault/session-signing/v1";

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct SigningKey {
    pub(super) bytes: [u8; 32],
    pub(super) created_ms: i64,
}

impl SigningKey {
    pub(super) fn generate() -> Result<Self, StoreError> {
        let mut bytes = [0; 32];
        SystemRandom::new().fill(&mut bytes).map_err(|_| StoreError)?;
        Ok(Self { bytes, created_ms: now() })
    }
}

fn load(backend: &Backend) -> Result<Option<SigningKey>, StoreError> {
    let encoded = match backend {
        Backend::File(master, dir) => {
            let Some(mut sealed) = dir.read(SLOT)? else { return Ok(None) };
            let (nonce, ciphertext) = sealed.split_at_mut_checked(12).ok_or(StoreError)?;
            let nonce = aead::Nonce::try_assume_unique_for_key(nonce).map_err(|_| StoreError)?;
            master.open_in_place(nonce, aead::Aad::from(AAD), ciphertext)
                .map_err(|_| StoreError)?.to_vec()
        }
        #[cfg(any(target_os = "macos", test))]
        Backend::Keychain(chain) => {
            let Some(value) = chain.sessions().find(SLOT, &[])? else { return Ok(None) };
            value.into_bytes()
        }
    };
    serde_json::from_slice(&encoded).map(Some).map_err(|_| StoreError)
}

pub(super) fn load_or_create(backend: &Backend) -> Result<SigningKey, StoreError> {
    // Never overwrite an unreadable key. The master may be wrong and Vault::check
    // has not yet compared its fingerprint with the journal.
    if let Some(key) = load(backend)? {
        return Ok(key);
    }
    let key = SigningKey::generate()?;
    let encoded = serde_json::to_string(&key).map_err(|_| StoreError)?;
    let result = match backend {
        Backend::File(master, dir) => {
            let mut nonce = [0; 12];
            SystemRandom::new().fill(&mut nonce).map_err(|_| StoreError)?;
            let mut bytes = encoded.into_bytes();
            master.seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(AAD),
                &mut bytes,
            ).map_err(|_| StoreError)?;
            dir.create(SLOT, &[nonce.as_slice(), &bytes].concat())
        }
        #[cfg(any(target_os = "macos", test))]
        Backend::Keychain(chain) => chain.sessions().add(SLOT, &[], &encoded).map(drop),
    };
    // Another bridge may have won the create-only race.
    result.map(|_| key).or_else(|_| load(backend)?.ok_or(StoreError))
}
