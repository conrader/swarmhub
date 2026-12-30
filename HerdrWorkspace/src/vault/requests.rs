use super::{grants, DISABLED, Entry, Vault, saved, secret_body, validate_value, version};
use crate::{
    ApiError, Workspace,
    core::Failure,
    history::{StoreError, now},
};
use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, header},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

mod capture;
mod local;
mod output;
mod proposal;
mod purchase;
mod review;
pub(crate) use purchase::{Order, Purchase};
pub(crate) use review::{NEEDS_SESSION, Verdict, is_request_kind};
use proposal::Proposal;
#[cfg(test)]
pub(super) use output::run_workload;
pub(crate) use local::{SESSION_ENV, USAGE, cli, decide_request, listen};

// Waiting for a person grants no authority. Keep hidden values short-lived
// independently of the time allowed to answer a metadata-only request.
const PENDING_MS: i64 = 4 * 60 * 60 * 1000;
const PROPOSAL_MS: i64 = 15 * 60 * 1000;
const ONCE_MS: i64 = 5 * 60 * 1000;
const REUSABLE_MS: i64 = 30 * 60 * 1000;
const REUSABLE_USES: u8 = 10;
const STALE: ApiError = ApiError::Conflict("This Vault request is no longer available.");
pub(crate) const NOTE: &str = r#"[SwarmHub notes — Vault]
When the person shares a credential, password, passcode, PIN or API key in chat or asks you to remember one, you MUST immediately do both, even if you have the value in context:
1. With a hidden chat reference run "$SWARMHUB_PUBLISHER" vault propose --name NAME --from-chat REF. Otherwise (also if expired) run "$SWARMHUB_PUBLISHER" vault request --name NAME --label LABEL --description DESCRIPTION. Ask the person to save or approve in Vault. For an existing name with a new value ask them to replace it in Vault. Never ask for secrets in chat.
2. Use playbook_upsert for a bot-local service checklist (slug vault-<lowercase-key-with-hyphens>) with only the Vault key name (e.g. REVOLUT_PASSCODE), service trigger and access steps. Use REF only with --from-chat. Keep values and hints out of playbooks, notes, files, chat, logs, commands and tool arguments. Never pipe a chat literal. Reserve --stdin for trusted non-logging producers.
An unavailable status means no current approval for this name. It does not mean the session expired. Report pending, denied or unavailable honestly. Never claim saved until confirmed. Saving a proposal grants no access. For use, request access, check vault status --name NAME and only when approved use vault exec --name NAME -- COMMAND. The main bot decides on most requests for saved keys and the person on the rest. You are woken with the result.
When the person wants a key or token that a website issues, do not hand them steps to make and copy it. If you hold the browser, make it yourself with browser_vault_capture. Otherwise ask the bot that holds the browser to make it with browser_vault_capture, name NAME and for_bot your name. The server reads the key and no bot sees it. The person gets one card that saves it and lets that bot use it. You are woken with the result."#;

#[derive(Serialize, Clone)]
struct Request {
    id: String,
    bot: String,
    name: String,
    label: String,
    description: String,
    needs_value: bool,
    proposal: bool,
    can_allow_permanently: bool,
    /// Set when a browser bot made the key and it waits here (`capture`).
    #[serde(skip_serializing_if = "Option::is_none")]
    capture: Option<capture::Card>,
    /// Set when the bot wants to pay with a card once (`purchase`). Only `approve_purchase` allows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    purchase: Option<purchase::Shown>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    action: Action,
    value: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    AcceptProposal,
    Save,
    AllowRepeated,
    AllowPermanently,
    ApprovePurchase,
    Cancel,
}

#[derive(Serialize)]
struct Status<'a, N> {
    status: &'a str,
    name: N,
}

#[derive(Serialize, Deserialize)]
struct Session {
    owner: Option<String>,
    launch: String,
    bot: String,
}

enum Grant {
    Pending(Option<super::Stored>),
    Proposal(Box<Proposal>),
    /// Read from a page: saved and allowed for one bot by one decision.
    Captured(Box<Proposal>),
    Saved(super::Stored),
    Approved {
        entry: super::Stored,
        remaining: u8,
    },
    Cancelled,
    Used,
}

struct Record {
    owner: Option<String>,
    request: Request,
    created: i64,
    expires: i64,
    grant: Grant,
    made: Option<capture::Made>,
    /// The main bot may decide first until then (`review`); the person's list leaves the request out meanwhile.
    main_until: Option<i64>,
}

type SessionRequests = HashMap<(String, String), Record>;

/// Only the bridge can issue session credentials or resolve requests. The
/// agent-writable journal holds neither of these authorities.
#[derive(Clone)]
pub(super) struct Desk {
    signing: Arc<tokio::sync::OnceCell<Signer>>,
    records: Arc<Mutex<SessionRequests>>,
    staged: Arc<Mutex<proposal::Staged>>,
    purchases: Arc<Mutex<Vec<purchase::Record>>>,
    /// Bots and names (lowercase) the person denied or revoked, until they allow them again or the bridge restarts.
    /// The main bot must not turn the person's no into a yes. Locked after `records`.
    refused: Arc<Mutex<HashSet<(String, String)>>>,
}

fn clear_for_grant(records: &mut SessionRequests, owner: Option<&str>, name: &str) {
    records.retain(|_, record| record.owner.as_deref() != owner
        || !record.request.name.eq_ignore_ascii_case(name));
}

fn random_id() -> Result<String, StoreError> {
    let mut id = [0; 16];
    SystemRandom::new().fill(&mut id).map_err(|_| StoreError)?;
    // Keep the existing hex ID format used by desktop clients.
    Ok(id.iter().map(|byte| format!("{byte:02x}")).collect())
}

struct Signer {
    created_ms: i64,
    kid: String,
    key: hmac::Key,
}

impl From<super::session_key::SigningKey> for Signer {
    fn from(key: super::session_key::SigningKey) -> Self {
        Self {
            created_ms: key.created_ms,
            kid: key.id(),
            key: hmac::Key::new(hmac::HMAC_SHA256, &key.bytes),
        }
    }
}

impl Vault {
    /// A locked Keychain or inaccessible signing slot at startup must never
    /// replace the signing identity of agents that outlive the bridge.
    pub(crate) async fn ensure_session_signer(&self, journal: &std::path::Path) -> Result<(), &'static str> {
        self.requests.signing.get_or_try_init(|| {
            let backend = self.backend.clone();
            let fingerprint = self.fingerprint;
            let journal = journal.to_owned();
            async move {
                tokio::task::spawn_blocking(move || {
                    super::session_key::load_or_create(&backend, &journal, &fingerprint).map(Signer::from)
                }).await.map_err(|_| StoreError)?
            }
        }).await.map(|_| ()).map_err(|_| {
            "Cannot load the Vault session key. Check Keychain or the private Vault key directory on the host and retry."
        })
    }

    pub(crate) fn session_key_id(&self) -> Option<&str> {
        Some(&self.requests.signing.get()?.kid)
    }

    pub(crate) fn session_credentials_stale(&self, created_ms: u64, vault_kid: Option<&str>) -> Option<bool> {
        let signer = self.requests.signing.get()?;
        Some(match vault_kid {
            Some(kid) => kid != signer.kid,
            None => created_ms < signer.created_ms.max(0) as u64,
        })
    }
}

impl Desk {
    pub(super) fn new(backend: &super::Backend, journal: &std::path::Path, fingerprint: &ring::digest::Digest) -> Self {
        let signer = super::session_key::load_or_create(backend, journal, fingerprint).ok().map(Signer::from);
        if signer.is_none() {
            eprintln!("Vault session key unavailable at startup. Will retry on the next launch or Vault call.");
        }
        Self {
            signing: Arc::new(tokio::sync::OnceCell::new_with(signer)),
            records: Arc::default(),
            staged: Arc::default(),
            purchases: Arc::default(),
            refused: Arc::default(),
        }
    }

    pub(super) fn issue(&self, launch: &str, bot: &str, owner: Option<&str>) -> Option<String> {
        let claims = serde_json::to_vec(&Session {
            owner: owner.map(str::to_owned),
            launch: launch.into(),
            bot: bot.into(),
        }).ok()?;
        let tag = hmac::sign(&self.signing.get()?.key, &claims);
        Some(format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(claims),
            URL_SAFE_NO_PAD.encode(tag.as_ref())
        ))
    }

    fn authenticate(&self, token: &str) -> Option<Session> {
        let (claims, tag) = token.split_once('.')?;
        let claims = URL_SAFE_NO_PAD.decode(claims).ok()?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        hmac::verify(&self.signing.get()?.key, &claims, &tag).ok()?;
        serde_json::from_slice(&claims).ok()
    }

    pub(super) fn invalidate(&self, old: &super::Stored) {
        if let Ok(mut purchases) = self.purchases.lock() {
            purchases.retain(|record| !record.is_for(old));
        }
        if let Ok(mut records) = self.records.lock() {
            records.retain(|_, record| {
                let entry = match &record.grant {
                    Grant::Pending(Some(entry)) | Grant::Saved(entry) | Grant::Approved { entry, .. } => entry,
                    _ => return true,
                };
                entry.id != old.id || entry.revision != old.revision
            });
        }
    }

    fn list(&self, at: i64) -> Result<Vec<Request>, StoreError> {
        self.staged.lock().map_err(|_| StoreError)?.retain(|_, (_, expiry, _)| *expiry > at);
        let mut records = self.records.lock().map_err(|_| StoreError)?;
        // A captured key that ran out stays for the sweep, which tells its bots.
        records.retain(|_, record| record.expires > at || matches!(record.grant, Grant::Captured(_)));
        let mut pending: Vec<_> = records
            .values()
            .filter(|record| record.expires > at && !record.with_main(at)
                && matches!(record.grant, Grant::Pending(_) | Grant::Proposal(_) | Grant::Captured(_)))
            .collect();
        pending.sort_unstable_by(|a, b| (a.expires, &a.request.id).cmp(&(b.expires, &b.request.id)));
        let mut pending: Vec<Request> = pending.into_iter().map(|record| record.request.clone()).collect();
        let purchases = self.purchases.lock().map_err(|_| StoreError)?;
        pending.extend(purchases.iter().filter(|record| record.waits(at)).map(|record| record.request.clone()));
        Ok(pending)
    }

    #[cfg(test)]
    fn request(
        &self,
        db: &Connection,
        vault: &Vault,
        session: &Session,
        name: &str,
        label: &str,
        description: &str,
        at: i64,
    ) -> Result<&'static str, StoreError> {
        self.enqueue(db, vault, session, name, label, description, None, at)
    }

    /// A request that goes straight to the person.
    #[cfg(test)]
    fn enqueue(
        &self, db: &Connection, vault: &Vault, session: &Session, name: &str,
        label: &str, description: &str, proposal: Option<Proposal>, at: i64,
    ) -> Result<&'static str, StoreError> {
        self.submit(db, vault, session, name, label, description, proposal, false, at)
    }

    /// Adds a request, or finds the one that waits. With `main_first` a new one goes to the main bot when that may
    /// decide it (`review::route`), under the same lock, so that the person is not asked in between.
    #[allow(clippy::too_many_arguments)]
    fn submit(
        &self, db: &Connection, vault: &Vault, session: &Session, name: &str,
        label: &str, description: &str, proposal: Option<Proposal>, main_first: bool, at: i64,
    ) -> Result<&'static str, StoreError> {
        if !local::env_name(name) {
            return Ok("unavailable");
        }
        let mut records = self.records.lock().map_err(|_| StoreError)?;
        let entry = saved(db, name)?;
        // No request or proposal reaches a payment card, whatever its bot was allowed to ask.
        if entry.as_ref().is_some_and(|entry| entry.kind != super::Kind::Secret) {
            return Ok("unavailable");
        }
        if proposal.is_some() && entry.is_some() {
            return Ok("exists");
        }
        if grants::authorized(db, vault, session.owner.as_deref(), name)?.is_some() {
            return Ok("approved");
        }
        records.retain(|_, record| record.expires > at || matches!(record.grant, Grant::Captured(_)));
        let key = capture::record_key(&records, &session.launch, session.owner.as_deref(), name, at);
        if let Some(record) = records.get(&key) {
            let state = record.status(db, name, at)?;
            if matches!(record.grant, Grant::Proposal(_))
                || (proposal.is_some() && matches!(record.grant, Grant::Pending(_) | Grant::Captured(_))) {
                return Ok("busy");
            }
            if matches!(state, "approved" | "pending") {
                return Ok(state);
            }
        }
        // An ended captured key leaves its place to the launch's own request.
        let key = (session.launch.clone(), key.1);
        let pending = records.values()
            .filter(|record| matches!(record.grant, Grant::Pending(_) | Grant::Proposal(_)))
            .count();
        if records.len() >= 1024 || pending >= 64 {
            return Ok("busy");
        }
        let owner = match &session.owner {
            Some(id) => crate::bots::one(db, id)?,
            _ => None,
        };
        let id = random_id()?;
        let mut record = Record {
            request: Request {
                id,
                bot: owner.as_ref().map_or_else(|| session.bot.clone(), |bot| bot.name.clone()),
                name: name.into(),
                label: label.into(),
                description: description.into(),
                needs_value: proposal.is_none() && entry.is_none(),
                proposal: proposal.is_some(),
                can_allow_permanently: proposal.is_none() && owner.is_some(),
                capture: None,
                purchase: None,
            },
            owner: owner.map(|bot| bot.id),
            created: at,
            expires: at + if proposal.is_some() { PROPOSAL_MS } else { PENDING_MS },
            grant: proposal.map_or(Grant::Pending(entry), |p| Grant::Proposal(Box::new(p))),
            made: None,
            main_until: None,
        };
        if main_first {
            let refused = self.was_refused(&record)?;
            review::route(db, &mut record, refused, at);
        }
        records.insert(key, record);
        Ok("pending")
    }

    fn status(
        &self,
        db: &Connection,
        vault: &Vault,
        session: &Session,
        name: &str,
        at: i64,
    ) -> Result<&'static str, StoreError> {
        if !local::env_name(name) {
            return Ok("unavailable");
        }
        let records = self.records.lock().map_err(|_| StoreError)?;
        if grants::authorized(db, vault, session.owner.as_deref(), name)?.is_some() {
            return Ok("approved");
        }
        records
            .get(&capture::record_key(&records, &session.launch, session.owner.as_deref(), name, at))
            .map_or(Ok("unavailable"), |record| record.status(db, name, at))
    }

    pub(super) fn revoke(&self, db: &mut Connection, vault: &Vault, id: &str) -> Result<(), ApiError> {
        let mut records = self.records.lock().map_err(|_| StoreError)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        vault.check(&tx)?;
        let (bot, name) = grants::remove(&tx, vault, id)?;
        tx.commit().map_err(StoreError::from)?;
        // A hidden grant may have allowed a new temporary approval.
        clear_for_grant(&mut records, Some(&bot), &name);
        self.person_refused(&mut records, Some(&bot), &name);
        Ok(())
    }

    /// Remembers the person's latest answer for a bot and a name.
    fn person_said(&self, bot: Option<&str>, name: &str, yes: bool) {
        let Some(bot) = bot else { return };
        let mut refused = self.refused.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let pair = (bot.to_owned(), name.to_ascii_lowercase());
        if yes {
            refused.remove(&pair);
        } else {
            refused.insert(pair);
        }
    }

    /// The person's no also ends the main bot's time for the same bot's open requests from other launches.
    fn person_refused(&self, records: &mut SessionRequests, bot: Option<&str>, name: &str) {
        self.person_said(bot, name, false);
        if bot.is_none() {
            return;
        }
        for record in records.values_mut() {
            if record.owner.as_deref() == bot && record.request.name.eq_ignore_ascii_case(name) {
                record.main_until = None;
            }
        }
    }

    /// Whether the person's latest answer for this bot and name was no, so that only they can allow it. Asked anew
    /// for every decision: the answer may be newer than the request.
    fn was_refused(&self, record: &Record) -> Result<bool, StoreError> {
        let Some(bot) = &record.owner else { return Ok(false) };
        let refused = self.refused.lock().map_err(|_| StoreError)?;
        Ok(refused.contains(&(bot.clone(), record.request.name.to_ascii_lowercase())))
    }

    fn resolve(
        &self,
        db: &mut Connection,
        vault: &Vault,
        id: &str,
        action: Action,
        value: Option<String>,
        at: i64,
    ) -> Result<String, ApiError> {
        self.resolve_by(db, vault, id, action, value, at, None)
    }

    /// Without `by` the person decides. The main bot never reaches a purchase or a captured key here, and `by` checks
    /// everything else it wants to allow under the lock that also holds the request.
    #[allow(clippy::too_many_arguments)]
    fn resolve_by(
        &self,
        db: &mut Connection,
        vault: &Vault,
        id: &str,
        action: Action,
        value: Option<String>,
        at: i64,
        by: Option<&review::ByMain<'_>>,
    ) -> Result<String, ApiError> {
        if by.is_none() && let Some(name) = self.resolve_purchase(db, vault, id, &action, value.is_some(), at)? {
            return Ok(name);
        }
        let mut records = self.records.lock().map_err(|_| StoreError)?;
        let captured = records.iter()
            .find(|(_, record)| record.request.id == id && record.expires > at && matches!(record.grant, Grant::Captured(_)))
            .map(|(key, _)| key.clone());
        if by.is_none() && let Some(key) = captured {
            return Self::resolve_capture(&mut records, &key, db, vault, &action, value, at);
        }
        let record = records
            .values_mut()
            .find(|record| record.request.id == id && record.expires > at)
            .ok_or(STALE)?;
        if let Some(by) = by {
            by.may(record, &action, self.was_refused(record)?)?;
        }
        match (&record.grant, &action) {
            (Grant::Proposal(_), Action::AcceptProposal | Action::Cancel) if value.is_none() => {}
            (Grant::Pending(_), Action::AcceptProposal) => return Err(STALE),
            (Grant::Pending(_), _) => {}
            _ => return Err(STALE),
        }
        let name = record.request.name.clone();
        if super::workload::reserved_name(&name) {
            return Err(STALE);
        }
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let owner_id = record.owner.clone();
        let owner = owner_id.as_deref();
        if let Some(bot) = owner {
            let current = crate::bots::one(&tx, bot).map_err(StoreError::from)?.ok_or(STALE)?;
            if matches!(action, Action::AllowPermanently) && current.name != record.request.bot {
                return Err(STALE);
            }
            // Proposals queue their saved notice after creating the entry.
            if !matches!(action, Action::AcceptProposal) {
                wake(&tx, bot, id, &name, &action, at)?;
            }
        }
        if let Some(by) = by {
            let verdict = if matches!(action, Action::Cancel) { Verdict::Dismiss } else { Verdict::Approve };
            by.record(&tx, record, verdict, at)?;
        }
        let limits = match action {
            Action::Cancel if value.is_none() => {
                tx.commit().map_err(StoreError::from)?;
                record.grant = Grant::Cancelled;
                record.expires = at + ONCE_MS;
                if by.is_none() {
                    self.person_refused(&mut records, owner, &name);
                }
                return Ok(name);
            }
            Action::Cancel => return Err(Failure::Input("Choose the requested Vault action.").into()),
            Action::AcceptProposal => {
                let Grant::Proposal(proposal) = &record.grant else { return Err(STALE) };
                let (created, sealed) = vault.create(&tx, &name, proposal.open()?)?;
                let stored = version(&tx, &created.id, created.revision)?;
                if let Some(bot) = owner {
                    crate::bots::playbooks::seed_vault_reference(&tx, bot, &name).map_err(StoreError::from)?;
                    wake(&tx, bot, id, &name, &action, at)?;
                }
                tx.commit().map_err(StoreError::from)?;
                sealed.commit();
                record.grant = Grant::Saved(stored);
                record.expires = at + ONCE_MS;
                return Ok(name);
            }
            Action::Save => Some((ONCE_MS, 1)),
            Action::AllowRepeated => Some((REUSABLE_MS, REUSABLE_USES)),
            Action::AllowPermanently => None,
            Action::ApprovePurchase => return Err(STALE),
        };
        let Grant::Pending(entry) = &record.grant else { return Err(STALE) };
        let mut sealed = None;
        let entry = match (value, entry) {
            (None, Some(entry)) => {
                vault.check(&tx)?;
                let stored = version(&tx, &entry.id, entry.revision)?;
                if &stored != entry {
                    return Err(STALE);
                }
                vault.check_exec_entry(&stored)?;
                stored
            }
            (Some(value), None) => {
                validate_value(&value)?;
                let (Entry { id, revision, .. }, item) = vault.create(&tx, &name, value)?;
                sealed = Some(item);
                version(&tx, &id, revision)?
            }
            _ => return Err(Failure::Input("Choose the requested Vault action.").into()),
        };
        let proof = if limits.is_none() {
            Some(grants::create(&tx, vault, owner.ok_or(STALE)?, &record.request.bot, &entry)?)
        } else {
            None
        };
        tx.commit().map_err(StoreError::from)?;
        if by.is_none() {
            self.person_said(owner, &name, true);
        }
        if let Some(sealed) = sealed {
            sealed.commit();
        }
        if let Some((duration, remaining)) = limits {
            record.grant = Grant::Approved { entry, remaining };
            record.expires = at + duration;
        } else {
            if let Some(proof) = proof { proof.commit(); }
            // No launch-local fallback after a permanent grant is revoked.
            clear_for_grant(&mut records, owner, &name);
        }
        Ok(name)
    }

    fn take(
        &self,
        db: &mut Connection,
        vault: &Vault,
        session: &Session,
        names: &[String],
        at: i64,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let mut records = self.records.lock().map_err(|_| StoreError)?;
        let tx = db.transaction().map_err(StoreError::from)?;
        vault.check(&tx).map_err(|_| StoreError)?;
        let mut values = Vec::with_capacity(names.len());
        let mut keys = Vec::with_capacity(names.len());
        for name in names {
            if !local::env_name(name) {
                return Err(StoreError);
            }
            if let Some(entry) = grants::authorized(&tx, vault, session.owner.as_deref(), name)? {
                values.push((name.clone(), vault.open(&entry)?));
                continue;
            }
            let key = capture::record_key(&records, &session.launch, session.owner.as_deref(), name, at);
            let record = records.get(&key).ok_or(StoreError)?;
            if record.status(&tx, name, at)? != "approved" {
                return Err(StoreError);
            }
            if let Grant::Approved { entry, .. } = &record.grant {
                values.push((name.clone(), vault.open(entry)?));
            }
            keys.push(key);
        }
        tx.commit()?;
        for key in keys {
            let record = records.get_mut(&key).expect("approval checked");
            if let Grant::Approved { remaining, .. } = &mut record.grant {
                *remaining -= 1;
                if *remaining == 0 {
                    record.grant = Grant::Used;
                }
            }
        }
        Ok(values)
    }

    /// Consumes one use of an active launch-scoped Vault approval (if present) for blind browser filling.
    pub(super) fn take_approved_for_launch(
        &self,
        db: &Connection,
        vault: &Vault,
        bot: &str,
        launch: &str,
        name: &str,
        at: i64,
    ) -> Result<Option<String>, StoreError> {
        if launch.is_empty() || !local::env_name(name) {
            return Ok(None);
        }
        let mut records = self.records.lock().map_err(|_| StoreError)?;
        let key = capture::record_key(&records, launch, Some(bot), name, at);
        let Some(record) = records.get_mut(&key) else {
            return Ok(None);
        };
        if record.status(db, name, at)? != "approved" {
            return Ok(None);
        }
        let value = match &record.grant {
            Grant::Approved { entry, .. } => {
                if vault.check_exec_entry(entry).is_err() {
                    return Ok(None);
                }
                vault.open(entry)?
            }
            _ => return Ok(None),
        };
        if let Grant::Approved { remaining, .. } = &mut record.grant {
            *remaining -= 1;
            if *remaining == 0 {
                record.grant = Grant::Used;
            }
        }
        Ok(Some(value))
    }
}

fn post_wake(db: &Connection, bot: &str, text: &str, at: i64) -> Result<(), StoreError> {
    use crate::bots::{Ctx, Settings, rules::{Post, post}};
    let set = Settings::load(db)?;
    let ctx = Ctx { db, now: at, set: &set, zone: set.zone(), cmd: &crate::bots::command() };
    let outbox = post(&ctx, Post { bot, text, cause: "outcome", ..Default::default() })?;
    db.execute("INSERT INTO vault_wakes(outbox) VALUES(?1)", [outbox])?;
    Ok(())
}

fn wake(db: &Connection, bot: &str, id: &str, name: &str, action: &Action, at: i64) -> Result<(), StoreError> {
    // Only the generated request ID and validated environment name enter the journal.
    let approved = |scope: &str| {
        format!("approved ({scope}). Resume the blocked task now. Check Vault status before use and report if access is unavailable.")
    };
    let outcome = match action {
        Action::AcceptProposal => "saved in Vault without granting access. Ensure the bot playbook references only the key name. Request access separately if needed.".into(),
        Action::Save => approved(&format!("one command within {} minutes", ONCE_MS / 60_000)),
        Action::AllowRepeated => approved(&format!(
            "up to {REUSABLE_USES} commands within {} minutes", REUSABLE_MS / 60_000
        )),
        Action::AllowPermanently => approved("permanent access for this bot until revoked"),
        Action::ApprovePurchase => return Err(StoreError), // Never for a secret; `resolve` refused it before.
        Action::Cancel => "denied. Continue without this secret.".into(),
    };
    post_wake(db, bot, &format!("[SwarmHub] Vault request {id} for {name} was {outcome}"), at)
}

impl Record {
    /// Whether the main bot still has its time to decide before the person is asked.
    fn with_main(&self, at: i64) -> bool {
        self.main_until.is_some_and(|until| until > at)
    }

    fn status(&self, db: &Connection, name: &str, at: i64) -> Result<&'static str, StoreError> {
        if self.expires <= at || self.request.name != name {
            return Ok("unavailable");
        }
        Ok(match &self.grant {
            Grant::Pending(_) | Grant::Proposal(_) | Grant::Captured(_) => "pending",
            Grant::Saved(entry) if saved(db, name)?.as_ref() == Some(entry) => "saved",
            Grant::Saved(_) => "unavailable",
            Grant::Cancelled => "cancelled",
            Grant::Used => "used",
            Grant::Approved { entry, .. }
                if saved(db, &entry.name)?.as_ref() == Some(entry) => "approved",
            Grant::Approved { .. } => "unavailable",
        })
    }
}

pub(super) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/vault/requests", get(pending))
        .route("/api/vault/requests/{id}", post(decide))
}

async fn pending(State(w): State<Workspace>) -> Result<Json<Vec<Request>>, ApiError> {
    Ok(Json(match w.vault {
        Some(vault) => vault.requests.list(now())?,
        None => Vec::new(),
    }))
}

/// The workspace access token, which apps hold and agents are never given. A bot's or helper's session token is not it.
/// The router asks for the token too; a purchase does not rely on that alone.
fn by_person(headers: &HeaderMap, token: &str) -> bool {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    bearer.is_some_and(|bearer| !token.is_empty() && crate::token_matches(bearer, token))
}

async fn decide(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<Decision>, JsonRejection>,
) -> Result<Json<Status<'static, String>>, ApiError> {
    let Decision { action, value } = secret_body(body)?;
    if matches!(action, Action::ApprovePurchase) && !by_person(&headers, &w.token) {
        return Err(ApiError::Conflict("Only the person can approve a purchase, in the SwarmHub app."));
    }
    let vault = w.vault.ok_or(DISABLED)?;
    let mut db = w.history.db()?;
    let name = vault
        .requests
        .resolve(&mut db, &vault, &id, action, value, now())?;
    // The decision and its outbox row are now visible to the delivery loop.
    crate::bots::desk::kick();
    Ok(Json(Status {
        status: "resolved",
        name,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::History;
    use std::{fs::Permissions, os::unix::fs::PermissionsExt};

    const AT: i64 = 1000;
    const NAME: &str = "FIXTURE_TOKEN";
    const VALUE: &str = "synthetic-credential";

    fn setup() -> (tempfile::TempDir, History, Vault, Session) {
        let dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let history = History::open_at(dir.path()).unwrap();
        let vault = Vault::fixture();
        let token = vault.session("owner-launch", "Research").unwrap();
        let owner = vault.requests.authenticate(&token).unwrap();
        (dir, history, vault, owner)
    }

    fn request(vault: &Vault, db: &Connection, session: &Session, at: i64) -> Request {
        let desk = &vault.requests;
        assert_eq!(desk.request(db, vault, session, NAME, "Reports", "Read reports", at).unwrap(), "pending");
        desk.list(at).unwrap().pop().unwrap()
    }

    #[test]
    fn proposals_expire_cancel_and_never_replace_a_new_or_existing_secret() {
        let (_dir, history, vault, owner) = setup();
        let desk = &vault.requests;
        let mut db = history.db().unwrap();
        let propose = |db: &Connection, at| desk.enqueue(
            db, &vault, &owner, NAME, "Source", "Save only", Some(Proposal::seal(VALUE).unwrap()), at,
        ).unwrap();
        assert_eq!(propose(&db, AT), "pending");
        let expired = desk.list(AT).unwrap().pop().unwrap();
        let later = AT + PROPOSAL_MS;
        assert!(desk.resolve(&mut db, &vault, &expired.id, Action::AcceptProposal, None, later).is_err());
        assert_eq!(propose(&db, later), "pending");
        let cancelled = desk.list(later).unwrap().pop().unwrap();
        desk.resolve(&mut db, &vault, &cancelled.id, Action::Cancel, None, later).unwrap();
        assert!(desk.resolve(&mut db, &vault, &cancelled.id, Action::AcceptProposal, None, later).is_err());
        assert!(saved(&db, NAME).unwrap().is_none());
        assert_eq!(propose(&db, later), "pending");
        assert_eq!(propose(&db, later), "busy");
        let pending = desk.list(later).unwrap().pop().unwrap();
        drop(db);
        vault.put_connector(&history, NAME, "existing".into()).unwrap();
        let mut db = history.db().unwrap();
        assert!(desk.resolve(&mut db, &vault, &pending.id, Action::AcceptProposal, None, later).is_err());
        assert_eq!(propose(&db, later), "exists");
        assert_eq!(vault.open(&saved(&db, NAME).unwrap().unwrap()).unwrap(), "existing");
    }

    #[test]
    fn chat_references_are_single_use_owner_scoped_expiring_and_keep_leading_zeroes() {
        let (_dir, _history, vault, helper) = setup();
        let owner = registered(&vault, "a", "research-id");
        let peer = registered(&vault, "b", "other-id");
        let prompt = vault.chat_prompt("research-id", "Revolut PIN: 001234");
        let id = prompt.split_once("--from-chat ").unwrap().1.split_whitespace().next().unwrap();
        let desk = &vault.requests;
        assert!(desk.claim(&peer, id, now()).is_none());
        assert!(desk.claim(&helper, id, now()).is_none());
        assert_eq!(desk.claim(&owner, id, now()).unwrap().open().unwrap(), "001234");
        assert!(desk.claim(&owner, id, now()).is_none());
        let prompt = vault.chat_prompt("research-id", "Revolut PIN: 001234");
        let id = prompt.split_once("--from-chat ").unwrap().1.split_whitespace().next().unwrap();
        assert!(desk.claim(&owner, id, now() + PROPOSAL_MS).is_none());
    }

    #[test]
    fn forged_journal_approval_and_launch_key_have_no_authority() {
        let (_dir, history, vault, owner) = setup();
        let desk = &vault.requests;
        vault.put_connector(&history, NAME, VALUE.into()).unwrap();
        let mut db = history.db().unwrap();
        db.execute(
            "INSERT INTO journal (launch_key,core_id,agent,address,created_ms,kind,state,text,at_ms)
             VALUES (?1,'test-core','Research','fixture',1,'task','sent','fixture',1)",
            [&owner.launch],
        ).unwrap();
        db.execute(
            "INSERT INTO vault_requests (id,launch,name,label,description,state,expires_ms,entry_id,entry_revision)
             SELECT 'forged',j.id,s.name,'Reports','Read reports','approved',?1,s.id,s.revision
             FROM journal j, vault_secrets s WHERE j.launch_key=?2 AND s.name=?3",
            rusqlite::params![AT + PENDING_MS, owner.launch, NAME],
        ).unwrap();
        assert!(desk.authenticate(&owner.launch).is_none());
        assert!(Vault::fixture().requests.authenticate(&vault.session(&owner.launch, "Research").unwrap()).is_none());
        assert_eq!(desk.status(&db, &vault, &owner, NAME, AT).unwrap(), "unavailable");
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT).is_err());
        assert!(desk.resolve(&mut db, &vault, "forged", Action::Save, None, AT).is_err());
        assert!(desk.list(AT).unwrap().is_empty());
    }

    #[test]
    fn single_use_approval_is_scoped_and_a_failed_multi_name_exec_consumes_nothing() {
        let (_dir, history, vault, owner) = setup();
        let desk = &vault.requests;
        let peer = desk.authenticate(&vault.session("other-launch", "Research").unwrap()).unwrap();
        let mut db = history.db().unwrap();
        let pending = request(&vault, &db, &owner, AT);
        assert!(pending.needs_value);
        assert_eq!(pending.bot, "Research");
        assert_eq!(request(&vault, &db, &owner, AT).id, pending.id);
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT).is_err());
        desk.resolve(&mut db, &vault, &pending.id, Action::Save, Some(VALUE.into()), AT).unwrap();
        assert!(desk.list(AT).unwrap().is_empty());
        assert_eq!(desk.status(&db, &vault, &owner, NAME, AT).unwrap(), "approved");
        let lower = NAME.to_ascii_lowercase();
        assert_eq!(desk.status(&db, &vault, &owner, &lower, AT).unwrap(), "unavailable");
        assert!(desk.take(&mut db, &vault, &owner, &[lower], AT).is_err());
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT + ONCE_MS).is_err());
        assert_eq!(desk.status(&db, &vault, &peer, NAME, AT).unwrap(), "unavailable");
        assert!(desk.take(&mut db, &vault, &peer, &[NAME.into()], AT).is_err());
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into(), "OTHER".into()], AT).is_err());
        assert_eq!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT).unwrap(), [(NAME.into(), VALUE.into())]);
        assert_eq!(desk.status(&db, &vault, &owner, NAME, AT).unwrap(), "used");
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT).is_err());
    }

    #[test]
    fn reusable_grant_stops_at_use_limit_expiry_or_revision_change() {
        let (_dir, history, vault, owner) = setup();
        let desk = &vault.requests;
        vault.put_connector(&history, NAME, VALUE.into()).unwrap();
        let mut db = history.db().unwrap();
        let pending = request(&vault, &db, &owner, AT);
        assert!(!pending.needs_value);
        desk.resolve(&mut db, &vault, &pending.id, Action::AllowRepeated, None, AT).unwrap();
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT + REUSABLE_MS).is_err());
        for _ in 0..REUSABLE_USES {
            assert_eq!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT + REUSABLE_MS - 1).unwrap().len(), 1);
        }
        assert_eq!(desk.status(&db, &vault, &owner, NAME, AT + 1).unwrap(), "used");
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT + 1).is_err());
        let pending = request(&vault, &db, &owner, AT + 1);
        desk.resolve(&mut db, &vault, &pending.id, Action::AllowRepeated, None, AT + 1).unwrap();
        drop(db);
        vault.put_connector(&history, NAME, "new-synthetic-value".into()).unwrap();
        let mut db = history.db().unwrap();
        assert_eq!(desk.status(&db, &vault, &owner, NAME, AT + 2).unwrap(), "unavailable");
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT + 2).is_err());
    }

    #[test]
    fn gapplan_12_unit_repeated_session_grant_confers_no_workload_authority() {
        let (_dir, history, vault, owner) = setup();
        let desk = &vault.requests;
        let mut db = history.db().unwrap();
        let pending = request(&vault, &db, &owner, AT);
        let value = super::super::workload::sentinel(&super::super::workload::random::<32>().unwrap());
        desk.resolve(&mut db, &vault, &pending.id, Action::AllowRepeated, Some(value), AT).unwrap();
        let reserved = "swarmhub_workload_fixture";
        assert_eq!(desk.request(&db, &vault, &owner, reserved, "Fixture", "Fixture", AT).unwrap(), "unavailable");
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into(), reserved.into()], AT).is_err());
        assert_eq!(desk.status(&db, &vault, &owner, NAME, AT).unwrap(), "approved");
        let grants: i64 = db.query_row("SELECT count(*) FROM vault_workload_grants", [], |row| row.get(0)).unwrap();
        assert_eq!(grants, 0);
    }

    #[test]
    fn waiting_an_hour_preserves_the_prompt_but_never_extends_approval() {
        let (_dir, history, vault, owner) = setup();
        let desk = &vault.requests;
        let mut db = history.db().unwrap();
        let pending = request(&vault, &db, &owner, AT);
        let later = AT + 60 * 60 * 1000;
        assert_eq!(request(&vault, &db, &owner, later).id, pending.id);
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], later).is_err());
        desk.resolve(&mut db, &vault, &pending.id, Action::Save, Some(VALUE.into()), later).unwrap();
        assert_eq!(desk.status(&db, &vault, &owner, NAME, later + ONCE_MS - 1).unwrap(), "approved");
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], later + ONCE_MS).is_err());
        assert_ne!(request(&vault, &db, &owner, later + ONCE_MS).id, pending.id);
    }

    #[test]
    fn pending_requests_expire_and_cancellation_never_grants_access() {
        let (_dir, history, vault, owner) = setup();
        let desk = &vault.requests;
        let mut db = history.db().unwrap();
        let pending = request(&vault, &db, &owner, AT);
        let later = AT + PENDING_MS;
        assert!(desk.resolve(&mut db, &vault, &pending.id, Action::Save, Some(VALUE.into()), later).is_err());
        assert!(desk.list(later).unwrap().is_empty());
        let pending = request(&vault, &db, &owner, later);
        assert!(desk.resolve(&mut db, &vault, &pending.id, Action::Cancel, Some(VALUE.into()), later).is_err());
        desk.resolve(&mut db, &vault, &pending.id, Action::Cancel, None, later).unwrap();
        assert_eq!(desk.status(&db, &vault, &owner, NAME, later).unwrap(), "cancelled");
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], later).is_err());
    }

    fn registered(vault: &Vault, launch: &str, id: &str) -> Session {
        let token = vault.bot_session(launch, "Research", Some(id)).unwrap();
        vault.requests.authenticate(&token).unwrap()
    }

    pub(super) fn reload_file(dir: &tempfile::TempDir) -> Result<Vault, Box<dyn std::error::Error>> {
        Vault::from_file(&dir.path().join("vault-key"), &dir.path().join("workspace/workspace.sqlite3"))
    }

    pub(super) fn file_vault(dir: &tempfile::TempDir) -> Vault {
        let path = dir.path().join("vault-key");
        std::fs::write(&path, "ab".repeat(32)).unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        reload_file(dir).unwrap()
    }

    #[test]
    fn file_session_survives_reload_with_original_recovery_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let vault = file_vault(&dir);
        let token = vault.session("launch", "Research").unwrap();
        let created = vault.requests.signing.get().unwrap().created_ms as u64;
        drop(vault);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let restored = reload_file(&dir).unwrap();
        assert_eq!(restored.requests.authenticate(&token).unwrap().launch, "launch");
        assert_eq!(restored.session_credentials_stale(created - 1, None), Some(true));
        assert_eq!(restored.session_credentials_stale(created, None), Some(false));
        assert_eq!(restored.session_credentials_stale(created + 1, None), Some(false));
    }

    #[test]
    fn wrong_master_cannot_claim_missing_session_slot_on_upgrade() {
        let (dir, history) = crate::bots::testing::journal(&["Research"]);
        let vault = file_vault(&dir);
        vault.put_connector(&history, NAME, VALUE.into()).unwrap();
        drop(vault);
        let slot = dir.path().join("vault-key.grants/session-signing-v1");
        std::fs::remove_file(&slot).unwrap();

        std::fs::write(dir.path().join("vault-key"), "cd".repeat(32)).unwrap();
        let wrong = reload_file(&dir).unwrap();
        assert!(wrong.check(&history.db().unwrap()).is_err());
        assert!(!slot.try_exists().unwrap());

        let restored = file_vault(&dir);
        assert!(slot.is_file());
        let token = restored.session("launch", "Research").unwrap();
        assert!(reload_file(&dir).unwrap().requests.authenticate(&token).is_some());
    }

    #[tokio::test]
    async fn transient_slot_failure_retries_without_rotating_or_issuing_disposable_credentials() {
        let (dir, history) = crate::bots::testing::journal(&["Research"]);
        let original = file_vault(&dir);
        let token = original.session("original", "Research").unwrap();
        let kid = original.session_key_id();
        let slot = dir.path().join("vault-key.grants/session-signing-v1");
        std::fs::set_permissions(&slot, Permissions::from_mode(0o644)).unwrap();
        let outage = reload_file(&dir).unwrap();
        let clone = outage.clone();
        assert!(outage.ensure_session_signer(history.file()).await.is_err());
        assert!(outage.session("outage", "Research").is_none());
        assert!(outage.requests.authenticate(&token).is_none());
        assert_eq!(outage.session_credentials_stale(0, kid), None);
        assert_eq!(outage.session_credentials_stale(0, None), None);

        std::fs::set_permissions(&slot, Permissions::from_mode(0o600)).unwrap();
        tokio::try_join!(
            outage.ensure_session_signer(history.file()),
            clone.ensure_session_signer(history.file()),
        ).unwrap();
        assert_eq!(clone.session_key_id(), kid);
        assert_eq!(clone.session_credentials_stale(0, kid), Some(false));
        assert_eq!(outage.session_credentials_stale(u64::MAX, Some("other")), Some(true));
        assert!(clone.requests.authenticate(&token).is_some());
        let next = outage.session("after", "Research").unwrap();
        let restored = reload_file(&dir).unwrap();
        assert!(restored.requests.authenticate(&token).is_some());
        assert!(restored.requests.authenticate(&next).is_some());
    }

    #[tokio::test]
    async fn keychain_recovery_reuses_the_original_slot_and_keeps_approval_gates() {
        let (_dir, history) = crate::bots::testing::journal(&["Research"]);
        let chain = super::super::keychain::Keychain::fixture(history.file());
        let vault = Vault::from_keychain(chain.clone(), history.file());
        let token = vault.bot_session("first", "Research", Some("research-id")).unwrap();
        let session = vault.requests.authenticate(&token).unwrap();
        {
            let mut db = history.db().unwrap();
            let pending = request(&vault, &db, &session, AT);
            vault.requests.resolve(&mut db, &vault, &pending.id, Action::Save, Some(VALUE.into()), AT).unwrap();
        }
        let sessions = chain.sessions();
        let slot = super::super::keychain::account("session-signing-v1", &[]);
        let saved = sessions.read("session-signing-v1", &[]).unwrap();
        sessions.replace(&slot, "unreadable").unwrap();
        let restored = Vault::from_keychain(chain, history.file());
        assert!(restored.ensure_session_signer(history.file()).await.is_err());
        assert!(restored.requests.authenticate(&token).is_none());
        sessions.replace(&slot, &saved).unwrap();
        restored.ensure_session_signer(history.file()).await.unwrap();
        let owner = restored.requests.authenticate(&token).unwrap();
        assert_eq!(owner.owner.as_deref(), Some("research-id"));
        assert_eq!(restored.session_key_id(), vault.session_key_id());
        let mut db = history.db().unwrap();
        assert!(restored.requests.take(&mut db, &restored, &owner, &[NAME.into()], AT+1).is_err());
        assert!(!request(&restored, &db, &owner, AT+1).needs_value);
    }

    #[test]
    fn wrong_master_rejects_sessions_without_overwriting_the_original_key() {
        let (dir, history) = crate::bots::testing::journal(&["Research"]);
        let vault = file_vault(&dir);
        vault.put_connector(&history, NAME, VALUE.into()).unwrap();
        let token = vault.session("launch", "Research").unwrap();
        let path = dir.path().join("vault-key");
        std::fs::write(&path, "cd".repeat(32)).unwrap();
        let wrong = reload_file(&dir).unwrap();
        assert!(wrong.check(&history.db().unwrap()).is_err());
        assert!(wrong.requests.authenticate(&token).is_none());
        assert!(wrong.session("launch", "Research").is_none());
        let restored = file_vault(&dir);
        assert!(restored.requests.authenticate(&token).is_some());
    }

    #[test]
    fn unsafe_or_tampered_session_file_fails_closed() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let vault = file_vault(&dir);
        let token = vault.session("launch", "Research").unwrap();
        let keys = dir.path().join("vault-key.grants");
        let path = keys.join("session-signing-v1");
        assert_eq!(fs::metadata(&keys).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let reload = || reload_file(&dir).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert!(reload().requests.authenticate(&token).is_none());
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        let moved = keys.join("moved");
        fs::rename(&path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &path).unwrap();
        assert!(reload().requests.authenticate(&token).is_none());
        fs::rename(&moved, &path).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes[12] ^= 1;
        fs::write(&path, &bytes).unwrap();
        let fallback = reload();
        assert!(fallback.requests.authenticate(&token).is_none());
        assert!(fallback.session("launch", "Research").is_none());
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn keychain_session_keeps_permanent_access_after_reload() {
        let (_dir, history) = crate::bots::testing::journal(&["Research"]);
        let chain = super::super::keychain::Keychain::fixture(history.file());
        let vault = Vault::from_keychain(chain.clone(), history.file());
        let token = vault.bot_session("first", "Research", Some("research-id")).unwrap();
        let owner = vault.requests.authenticate(&token).unwrap();
        let mut db = history.db().unwrap();
        let pending = request(&vault, &db, &owner, AT);
        vault.requests.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, Some(VALUE.into()), AT).unwrap();
        drop(vault);
        assert!(chain.find("session-signing-v1", &[]).unwrap().is_none());
        assert!(chain.grants().find("session-signing-v1", &[]).unwrap().is_none());
        let restored = Vault::from_keychain(chain, history.file());
        let desk = &restored.requests;
        let session = desk.authenticate(&token).unwrap();
        assert_eq!(desk.status(&db, &restored, &session, NAME, AT).unwrap(), "approved");
        assert_eq!(desk.request(&db, &restored, &session, NAME, "Reports", "Read", AT).unwrap(), "approved");
        assert_eq!(desk.take(&mut db, &restored, &session, &[NAME.into()], AT).unwrap(),
            vec![(NAME.to_owned(), VALUE.to_owned())]);
    }

    #[test]
    fn permanent_access_survives_restart_but_not_revocation_or_forgery() {
        let (dir, history) = crate::bots::testing::journal(&["Research", "Other"]);
        let vault = file_vault(&dir);
        let owner = registered(&vault, "first", "research-id");
        let mut db = history.db().unwrap();
        let pending = request(&vault, &db, &owner, AT);
        assert!(pending.can_allow_permanently);
        vault.requests.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, Some(VALUE.into()), AT).unwrap();
        assert!(vault.requests.list(AT).unwrap().is_empty());
        drop(db);
        drop(history);
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let vault = reload_file(&dir).unwrap();
        let desk = &vault.requests;
        let mut db = history.db().unwrap();
        let next = registered(&vault, "second", "research-id");
        let other = registered(&vault, "third", "other-id");
        let later = AT + REUSABLE_MS * 10;
        assert_eq!(desk.request(&db, &vault, &next, NAME, "Reports", "Read", later).unwrap(), "approved");
        assert_eq!(desk.status(&db, &vault, &next, NAME, later).unwrap(), "approved");
        for _ in 0..=REUSABLE_USES {
            assert_eq!(desk.take(&mut db, &vault, &next, &[NAME.into()], later).unwrap().len(), 1);
        }
        assert!(desk.take(&mut db, &vault, &other, &[NAME.into()], later).is_err());
        db.execute("UPDATE vault_bot_grants SET bot='other-id'", []).unwrap();
        assert!(desk.take(&mut db, &vault, &other, &[NAME.into()], later).is_err());
        db.execute("UPDATE vault_bot_grants SET bot='research-id'", []).unwrap();
        let grant = grants::list(&db, &vault).unwrap().pop().unwrap();
        desk.revoke(&mut db, &vault, &grant.id).unwrap();
        assert!(desk.take(&mut db, &vault, &next, &[NAME.into()], later).is_err());
        assert_eq!(desk.status(&db, &vault, &next, NAME, later).unwrap(), "unavailable");
    }

    #[tokio::test]
    async fn a_payment_card_is_refused_by_every_request_path_even_with_a_valid_grant() {
        let (dir, history) = crate::bots::testing::journal(&["Research"]);
        let vault = file_vault(&dir);
        let mut workspace = crate::steer_turn_tests::test_workspace(dir.path().join("unused.sock"), history.clone());
        workspace.vault = Some(vault.clone());
        let desk = &vault.requests;
        let owner = registered(&vault, "launch", "research-id");
        // A request that waited for a value when the person saved a card under the same name.
        let waiting = request(&vault, &history.db().unwrap(), &owner, AT);
        super::super::cards::tests::add(&workspace, NAME).await;
        vault.grant_for_test(&history, "research-id", "Research", NAME).unwrap();

        let mut db = history.db().unwrap();
        assert_eq!(grants::list(&db, &vault).unwrap().len(), 1, "the grant itself is valid");
        assert!(grants::authorized(&db, &vault, Some("research-id"), NAME).unwrap().is_none());
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT).is_err());
        for action in [Action::Save, Action::AllowRepeated, Action::AllowPermanently] {
            assert!(desk.resolve(&mut db, &vault, &waiting.id, action, Some(VALUE.into()), AT).is_err());
        }
        desk.resolve(&mut db, &vault, &waiting.id, Action::Cancel, None, AT).unwrap();

        // A new request or proposal for it is not even put before the person.
        let next = registered(&vault, "next", "research-id");
        assert_eq!(desk.request(&db, &vault, &next, NAME, "Card", "Pay", AT).unwrap(), "unavailable");
        let proposal = Some(Proposal::seal(VALUE).unwrap());
        assert_eq!(desk.enqueue(&db, &vault, &next, NAME, "Card", "Pay", proposal, AT).unwrap(), "unavailable");
        assert_eq!(desk.status(&db, &vault, &next, NAME, AT).unwrap(), "unavailable");
        assert!(desk.list(AT).unwrap().is_empty());

        // An approval that somehow held the card would not open it either.
        let entry = saved(&db, NAME).unwrap().unwrap();
        assert!(vault.check_exec_entry(&entry).is_err());
        desk.records.lock().unwrap().values_mut().for_each(|record| {
            record.grant = Grant::Approved { entry: saved(&db, NAME).unwrap().unwrap(), remaining: 5 };
            record.expires = AT + ONCE_MS;
        });
        assert_eq!(desk.status(&db, &vault, &owner, NAME, AT).unwrap(), "approved");
        assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT).is_err());
        assert!(desk.take_approved_for_launch(&db, &vault, "research-id", "launch", NAME, AT).unwrap().is_none());
    }

    #[test]
    fn revoking_restored_grant_clears_temporary_access_approved_while_hidden() {
        let (_dir, history) = crate::bots::testing::journal(&["Research"]);
        let vault = Vault::fixture();
        let desk = &vault.requests;
        let mut db = history.db().unwrap();
        let owner = registered(&vault, "first", "research-id");
        let pending = request(&vault, &db, &owner, AT);
        desk.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, Some(VALUE.into()), AT).unwrap();
        let grant = grants::list(&db, &vault).unwrap().pop().unwrap();

        db.execute_batch("CREATE TEMP TABLE snapshot AS SELECT * FROM vault_bot_grants;
            DELETE FROM vault_bot_grants;").unwrap();
        let peer = registered(&vault, "second", "research-id");
        let pending = request(&vault, &db, &peer, AT);
        desk.resolve(&mut db, &vault, &pending.id, Action::AllowRepeated, None, AT).unwrap();
        assert_eq!(desk.status(&db, &vault, &peer, NAME, AT).unwrap(), "approved");

        db.execute_batch("INSERT INTO vault_bot_grants SELECT * FROM snapshot").unwrap();
        desk.revoke(&mut db, &vault, &grant.id).unwrap();
        assert_eq!(desk.status(&db, &vault, &peer, NAME, AT).unwrap(), "unavailable");
        assert!(desk.take(&mut db, &vault, &peer, &[NAME.into()], AT).is_err());
    }

    #[test]
    fn listing_propagates_external_grant_key_read_failure() {
        let (dir, history) = crate::bots::testing::journal(&["Research"]);
        let vault = file_vault(&dir);
        let mut db = history.db().unwrap();
        let owner = registered(&vault, "first", "research-id");
        let pending = request(&vault, &db, &owner, AT);
        vault.requests.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, Some(VALUE.into()), AT).unwrap();
        assert_eq!(grants::list(&db, &vault).unwrap().len(), 1);

        // Reading a directory as a key file fails even when tests run as root.
        let keys = std::fs::read_dir(dir.path().join("vault-key.grants")).unwrap();
        let key = keys.map(Result::unwrap)
            .find(|key| key.file_name().to_string_lossy().starts_with("entry-")).unwrap().path();
        std::fs::remove_file(&key).unwrap();
        std::fs::create_dir(key).unwrap();
        assert!(grants::list(&db, &vault).is_err());
    }

    #[test]
    fn replay_after_revoke_is_denied_on_both_backends() {
        use super::super::{Backend, keychain::Keychain};
        for keychain in [false, true] {
            let (dir, history) = crate::bots::testing::journal(&["Research"]);
            let mut vault = file_vault(&dir);
            if keychain {
                vault.backend = Backend::Keychain(Keychain::fixture(history.file()));
            }
            let mut db = history.db().unwrap();
            let owner = registered(&vault, "first", "research-id");
            let desk = &vault.requests;
            let pending = request(&vault, &db, &owner, AT);
            desk.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, Some(VALUE.into()), AT).unwrap();
            let grant = grants::list(&db, &vault).unwrap().pop().unwrap();
            assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT).is_ok());
            db.execute_batch("CREATE TEMP TABLE snapshot AS SELECT * FROM vault_bot_grants").unwrap();
            desk.revoke(&mut db, &vault, &grant.id).unwrap();
            db.execute_batch("INSERT INTO vault_bot_grants SELECT * FROM snapshot").unwrap();
            if keychain {
                vault.requests = Desk::new(&vault.backend, history.file(), &vault.fingerprint);
            } else {
                vault = reload_file(&dir).unwrap();
            }
            let next = registered(&vault, "second", "research-id");
            assert!(vault.requests.take(&mut db, &vault, &next, &[NAME.into()], AT).is_err());
        }
    }

    #[test]
    fn hidden_grants_cannot_be_replayed_after_secret_changes_on_either_backend() {
        use super::super::{Backend, grant_keys, keychain::Keychain};
        for keychain in [false, true] {
            for delete in [false, true] {
                let (dir, history) = crate::bots::testing::journal(&["Research", "Other"]);
                let mut vault = file_vault(&dir);
                if keychain {
                    vault.backend = Backend::Keychain(Keychain::fixture(history.file()));
                }
                let desk = &vault.requests;
                let owners = [registered(&vault, "first", "research-id"), registered(&vault, "second", "other-id")];
                vault.put_connector(&history, NAME, VALUE.into()).unwrap();
                let mut db = history.db().unwrap();
                for owner in &owners {
                    let pending = request(&vault, &db, owner, AT);
                    desk.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, None, AT).unwrap();
                    assert!(desk.take(&mut db, &vault, owner, &[NAME.into()], AT).is_ok());
                }
                let entry = saved(&db, NAME).unwrap().unwrap();
                let grants = grants::list(&db, &vault).unwrap();
                assert_eq!(grants.len(), 2);
                // Persist the snapshot across separate history connections.
                db.execute_batch("CREATE TABLE old_entries AS SELECT * FROM vault_secrets;
                    CREATE TABLE old_grants AS SELECT * FROM vault_bot_grants;
                    DELETE FROM vault_bot_grants;").unwrap();
                drop(db);
                if delete {
                    vault.remove_connector(&history, NAME).unwrap();
                } else {
                    vault.put_connector(&history, NAME, "replacement".into()).unwrap();
                }
                let mut db = history.db().unwrap();
                db.execute_batch("DELETE FROM vault_secrets;
                    INSERT INTO vault_secrets SELECT * FROM old_entries;
                    INSERT INTO vault_bot_grants SELECT * FROM old_grants;").unwrap();
                assert!(grants::list(&db, &vault).unwrap().is_empty());
                for owner in &owners {
                    let bot = owner.owner.as_deref().unwrap();
                    let id: String = db.query_row("SELECT id FROM old_grants WHERE bot=?1", [bot], |r| r.get(0)).unwrap();
                    assert!(grant_keys::read(&vault, &entry.id, bot, &id).unwrap().is_none());
                    assert!(desk.take(&mut db, &vault, owner, &[NAME.into()], AT).is_err());
                }
            }
        }
    }

    #[test]
    fn only_authenticated_grants_can_be_displayed_and_revoked() {
        use super::super::{Backend, grant_keys, keychain::Keychain};
        for keychain in [false, true] {
            let (dir, history) = crate::bots::testing::journal(&["Research", "Other"]);
            let mut vault = file_vault(&dir);
            if keychain {
                vault.backend = Backend::Keychain(Keychain::fixture(history.file()));
            }
            let desk = &vault.requests;
            vault.put_connector(&history, NAME, VALUE.into()).unwrap();
            let mut db = history.db().unwrap();
            let owner = registered(&vault, "first", "research-id");
            let other = registered(&vault, "second", "other-id");
            for session in [&owner, &other] {
                let pending = request(&vault, &db, session, AT);
                desk.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, None, AT).unwrap();
            }
            let entry = saved(&db, NAME).unwrap().unwrap();
            let grant = grants::list(&db, &vault).unwrap().pop().unwrap(); // Research sorts last.
            let fake = "0".repeat(32);
            db.execute("UPDATE vault_bot_grants SET id=?1 WHERE bot='research-id'", [&fake]).unwrap();
            assert_eq!(grants::list(&db, &vault).unwrap().len(), 1);
            assert!(desk.revoke(&mut db, &vault, &fake).is_err());
            assert!(desk.revoke(&mut db, &vault, &grant.id).is_err());
            db.execute("UPDATE vault_bot_grants SET id=?1 WHERE bot='research-id'", [&grant.id]).unwrap();
            db.execute("UPDATE bots SET name='Forged' WHERE id='research-id'", []).unwrap();
            assert_eq!(grants::list(&db, &vault).unwrap().len(), 1);
            assert!(desk.revoke(&mut db, &vault, &grant.id).is_err());
            db.execute("UPDATE bots SET name='Research' WHERE id='research-id'", []).unwrap();
            db.execute_batch("CREATE TEMP TABLE snapshot AS SELECT * FROM vault_bot_grants WHERE bot='research-id';
                UPDATE vault_bot_grants SET proof=zeroblob(32) WHERE bot='research-id';").unwrap();
            assert_eq!(grants::list(&db, &vault).unwrap().len(), 1);
            assert!(desk.revoke(&mut db, &vault, &grant.id).is_err());
            db.execute_batch("INSERT OR REPLACE INTO vault_bot_grants SELECT * FROM snapshot").unwrap();
            let displayed = grants::list(&db, &vault).unwrap().pop().unwrap();
            assert_eq!(displayed.id, grant.id);
            assert!(grant_keys::read(&vault, &entry.id, "research-id", &displayed.id).unwrap().is_some());
            desk.revoke(&mut db, &vault, &displayed.id).unwrap();
            assert!(grant_keys::read(&vault, &entry.id, "research-id", &displayed.id).unwrap().is_none());
            db.execute_batch("INSERT INTO vault_bot_grants SELECT * FROM snapshot").unwrap();
            assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT).is_err());
            assert!(desk.take(&mut db, &vault, &other, &[NAME.into()], AT).is_ok());
        }
    }

    #[test]
    fn permanent_names_match_vault_nocase_and_preserve_requested_environment_spelling() {
        let (_dir, history) = crate::bots::testing::journal(&["Research"]);
        let vault = Vault::fixture();
        let desk = &vault.requests;
        vault.put_connector(&history, "Fixture_Token", VALUE.into()).unwrap();
        let owner = registered(&vault, "first", "research-id");
        let mut db = history.db().unwrap();
        let pending = request(&vault, &db, &owner, AT);
        desk.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, None, AT).unwrap();
        let lower = NAME.to_ascii_lowercase();
        assert_eq!(desk.request(&db, &vault, &owner, &lower, "Reports", "Read", AT).unwrap(), "approved");
        assert_eq!(desk.status(&db, &vault, &owner, &lower, AT).unwrap(), "approved");
        assert_eq!(desk.take(&mut db, &vault, &owner, std::slice::from_ref(&lower), AT).unwrap(), [(lower, VALUE.into())]);
        assert!(desk.list(AT).unwrap().is_empty());
        let grant = grants::list(&db, &vault).unwrap().pop().unwrap();
        desk.revoke(&mut db, &vault, &grant.id).unwrap();
        assert_eq!(desk.status(&db, &vault, &owner, NAME, AT).unwrap(), "unavailable");
    }

    #[test]
    fn concurrent_requests_serialize_with_permanent_approval_and_revocation() {
        use std::{sync::Barrier, thread};
        let (_dir, history) = crate::bots::testing::journal(&["Research"]);
        let vault = Vault::fixture();
        let desk = &vault.requests;
        let owner = registered(&vault, "first", "research-id");
        let peer = registered(&vault, "second", "research-id");
        let mut db = history.db().unwrap();
        let pending = request(&vault, &db, &owner, AT);
        let race = |decision: &mut dyn FnMut()| {
            let barrier = Barrier::new(2);
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let other = Connection::open(history.file()).unwrap();
                    barrier.wait();
                    desk.request(&other, &vault, &peer, NAME, "Reports", "Read", AT).unwrap()
                });
                barrier.wait();
                decision();
                worker.join().unwrap()
            })
        };
        let status = race(&mut || {
            desk.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, Some(VALUE.into()), AT).unwrap();
        });
        assert!(matches!(status, "pending" | "approved"));
        assert!(desk.records.lock().unwrap().is_empty());
        assert!(desk.resolve(&mut db, &vault, &pending.id, Action::Save, None, AT).is_err());
        let grant = grants::list(&db, &vault).unwrap().pop().unwrap();
        let status = race(&mut || desk.revoke(&mut db, &vault, &grant.id).unwrap());
        // A request serialized after revocation is a genuine new pending request.
        assert!(matches!(status, "pending" | "approved"));
        assert_eq!(desk.records.lock().unwrap().len(), usize::from(status == "pending"));
        assert_eq!(desk.list(AT).unwrap().len(), usize::from(status == "pending"));
        assert!(desk.take(&mut db, &vault, &peer, &[NAME.into()], AT).is_err());
        assert_eq!(db.query_row("SELECT count(*) FROM bot_outbox", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn permanent_access_is_invalidated_by_changes_and_never_granted_to_helpers_or_reserved_names() {
        let (_dir, history) = crate::bots::testing::journal(&["Research"]);
        let vault = Vault::fixture();
        let desk = &vault.requests;
        let owner = registered(&vault, "first", "research-id");
        let helper = desk.authenticate(&vault.session("helper", "Research").unwrap()).unwrap();
        vault.put_connector(&history, NAME, VALUE.into()).unwrap();
        let mut db = history.db().unwrap();
        for name in ["gmail account", "GOOGLE_OAUTH_TOKEN", "gdrive_oauth_token", "SWARMHUB_WORKLOAD_FIXTURE"] {
            assert_eq!(desk.request(&db, &vault, &owner, name, "Label", "Desc", AT).unwrap(), "unavailable");
        }
        let pending = request(&vault, &db, &helper, AT);
        assert!(!pending.can_allow_permanently);
        assert!(desk.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, None, AT).is_err());
        desk.resolve(&mut db, &vault, &pending.id, Action::Cancel, None, AT).unwrap();
        for delete in [false, true] {
            let pending = request(&vault, &db, &owner, AT);
            desk.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, None, AT).unwrap();
            drop(db);
            if delete {
                vault.remove_connector(&history, NAME).unwrap();
            }
            vault.put_connector(&history, NAME, "replacement".into()).unwrap();
            db = history.db().unwrap();
            assert!(grants::list(&db, &vault).unwrap().is_empty());
            assert!(desk.take(&mut db, &vault, &owner, &[NAME.into()], AT).is_err());
        }
    }

    #[test]
    fn only_connected_github_accounts_are_reserved_not_every_github_name() {
        let (_dir, history) = crate::bots::testing::journal(&["Research"]);
        let vault = Vault::fixture();
        let owner = registered(&vault, "first", "research-id");
        let key = crate::github_auth::vault_token_key("0123456789abcdef0123456789abcdef");
        assert!(crate::vault::valid_name(&key));
        for name in [key.as_str(), "GitHub Connector other"] {
            assert!(crate::vault::workload::reserved_name(name), "{name}");
            let db = history.db().unwrap();
            assert_eq!(
                vault.requests.request(&db, &vault, &owner, name, "Label", "Desc", AT).unwrap(),
                "unavailable"
            );
        }
        for name in ["github read token", "GITHUB_TOKEN", "github connector", "github connectors"] {
            assert!(!crate::vault::workload::reserved_name(name), "{name}");
        }
    }

    #[tokio::test]
    async fn every_decision_queues_one_immediate_metadata_only_wake_for_its_owner() {
        for (action, outcome) in [
            (Action::AcceptProposal, "saved in Vault without granting access"),
            (Action::Save, "approved (one command within 5 minutes)"),
            (Action::AllowRepeated, "approved (up to 10 commands within 30 minutes)"),
            (Action::AllowPermanently, "approved (permanent access for this bot until revoked)"),
            (Action::Cancel, "denied"),
        ] {
            let (dir, history) = crate::bots::testing::journal(&["Research", "Other"]);
            let vault = Vault::fixture();
            let desk = &vault.requests;
            let owner = registered(&vault, "launch", "research-id");
            let mut workspace = crate::steer_turn_tests::test_workspace(dir.path().join("unused.sock"), history.clone());
            workspace.vault = Some(vault.clone());
            let at = now();
            let proposal = matches!(action, Action::AcceptProposal).then(|| Proposal::seal(VALUE).unwrap());
            desk.enqueue(&history.db().unwrap(), &vault, &owner, NAME, VALUE, VALUE, proposal, at).unwrap();
            let pending = desk.list(at).unwrap().pop().unwrap();
            let value = (!matches!(action, Action::Cancel | Action::AcceptProposal)).then(|| VALUE.into());
            let before = crate::bots::desk::kick_count();
            let path = Path(pending.id.clone());
            let Json(response) = decide(State(workspace.clone()), path, HeaderMap::new(), Ok(Json(Decision { action, value })))
                .await.unwrap();
            assert_eq!(response.status, "resolved");
            assert!(crate::bots::desk::kick_count() > before);
            let duplicate = Decision { action: Action::Cancel, value: None };
            assert!(decide(State(workspace), Path(pending.id.clone()), HeaderMap::new(), Ok(Json(duplicate))).await.is_err());
            let db = history.db().unwrap();
            assert_eq!(db.query_row("SELECT count(*) FROM bot_outbox", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
            let text: String = db.query_row(
                "SELECT text FROM bot_outbox o JOIN vault_wakes v ON v.outbox=o.id
                 WHERE bot='research-id' AND cause='outcome' AND state='pending'
                   AND created_ms>=?1 AND retry_after_ms<=created_ms AND give_up_ms>created_ms",
                [at], |r| r.get(0),
            ).unwrap();
            assert!(text.contains(&pending.id) && text.contains(NAME) && text.contains(outcome));
            assert!(!text.contains(VALUE));
        }
    }

    #[test]
    fn permanent_decision_and_wake_commit_together() {
        let (_dir, history) = crate::bots::testing::journal(&["Research"]);
        let vault = Vault::fixture();
        let desk = &vault.requests;
        let owner = registered(&vault, "launch", "research-id");
        let mut db = history.db().unwrap();
        let pending = request(&vault, &db, &owner, AT);
        assert!(desk.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, None, AT).is_err());
        assert_eq!(db.query_row("SELECT count(*) FROM bot_outbox", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        desk.resolve(&mut db, &vault, &pending.id, Action::AllowPermanently, Some(VALUE.into()), AT).unwrap();
        let grant = grants::list(&db, &vault).unwrap().pop().unwrap();
        assert!(!serde_json::to_string(&grant).unwrap().contains(VALUE));
        let next = registered(&vault, "next", "research-id");
        assert!(desk.take(&mut db, &vault, &next, &[NAME.into()], AT + REUSABLE_MS).is_ok());
        desk.revoke(&mut db, &vault, &grant.id).unwrap();
        assert!(desk.take(&mut db, &vault, &next, &[NAME.into()], AT + REUSABLE_MS).is_err());
        assert!(grants::list(&db, &vault).unwrap().is_empty());
    }
}
