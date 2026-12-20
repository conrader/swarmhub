//! A staged chat value can only become a save proposal, never a read capability.
//! Keep it out of SQLite (including person_pending.prompt), the model and tool calls.
use super::{Desk, PROPOSAL_MS, Session, StoreError, Vault, now, validate_value};
use ring::{aead, rand::{SecureRandom, SystemRandom}};
use std::collections::HashMap;

pub(super) struct Proposal {
    key: aead::LessSafeKey,
    ciphertext: Vec<u8>,
}

impl Proposal {
    pub(super) fn seal(value: &str) -> Result<Self, StoreError> {
        validate_value(value).map_err(|_| StoreError)?;
        // A fresh in-memory key for exactly one encryption. No Keychain item
        // or Vault entry exists before the person explicitly accepts.
        let mut raw = [0; 32];
        SystemRandom::new().fill(&mut raw).map_err(|_| StoreError)?;
        let key = aead::LessSafeKey::new(
            aead::UnboundKey::new(&aead::AES_256_GCM, &raw).map_err(|_| StoreError)?
        );
        let mut ciphertext = value.as_bytes().to_vec();
        key.seal_in_place_append_tag(
            aead::Nonce::assume_unique_for_key([0; 12]), aead::Aad::empty(), &mut ciphertext,
        ).map_err(|_| StoreError)?;
        Ok(Self { key, ciphertext })
    }

    pub(super) fn open(&self) -> Result<String, StoreError> {
        let mut bytes = self.ciphertext.clone();
        let data = self.key.open_in_place(
            aead::Nonce::assume_unique_for_key([0; 12]), aead::Aad::empty(), &mut bytes,
        ).map_err(|_| StoreError)?;
        Ok(std::str::from_utf8(data).map_err(|_| StoreError)?.to_owned())
    }
}

pub(super) type Staged = HashMap<String, (String, i64, Proposal)>;

impl Desk {
    fn stage(&self, bot: &str, value: &str, at: i64) -> Result<String, StoreError> {
        let mut staged = self.staged.lock().map_err(|_| StoreError)?;
        staged.retain(|_, (_, expiry, _)| *expiry > at);
        if staged.len() >= 64 {
            return Err(StoreError);
        }
        let id = super::random_id()?;
        staged.insert(id.clone(), (bot.into(), at + PROPOSAL_MS, Proposal::seal(value)?));
        Ok(id)
    }

    pub(super) fn claim(&self, session: &Session, id: &str, at: i64) -> Option<Proposal> {
        let mut staged = self.staged.lock().ok()?;
        let (bot, expiry, _) = staged.get(id)?;
        if Some(bot) != session.owner.as_ref() || *expiry <= at {
            return None;
        }
        staged.remove(id).map(|(_, _, proposal)| proposal)
    }
}

impl Vault {
    pub(crate) fn chat_prompt(&self, bot: &str, text: &str) -> String {
        let at = now();
        crate::secret_mask::replace(text, |value, label, _| {
            match self.requests.stage(bot, value, at) {
                Ok(id) => format!("[{label} hidden. Run vault propose --name NAME --from-chat {id} and playbook_upsert now]"),
                Err(_) => format!("[{label} hidden. Run vault request and playbook_upsert now]"),
            }
        })
    }
}
