//! One purchase with a payment card. The standing "may ask" grant lets a bot ask; every purchase needs a fresh yes
//! from the person for this merchant, amount, tab and these sites, and that yes fills the card once.
use super::{Action, Desk, PENDING_MS, Request, STALE, post_wake, random_id};
use super::super::{ApiError, CHANGED, StoreError, Stored, Vault, checked_name, grants, saved, version};
use crate::{browser_box::card_guard::CardValues, history::{History, now}};
use rusqlite::{Connection, TransactionBehavior};
use serde::Serialize;

pub(super) const APPROVED_MS: i64 = 10 * 60 * 1000;
const DENIED_MS: i64 = 10 * 60 * 1000;
const NO_CARD: &str = "This bot may not ask to use that card. The person can allow it for a card in Settings → Vault.";
const GONE: &str = "The approval no longer fits this purchase, card or page. Nothing was filled. Call the tool again to ask the person.";

/// What the bot reported, and what the server itself read from the browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Order {
    merchant: String,
    amount: String,
    currency: String,
    description: String,
    tab_index: u64,
    tab: String,
    page_origin: String,
    frame_origins: Vec<String>,
    targets: std::collections::BTreeMap<String, String>,
}

fn plain(what: &str, text: &str, most: usize) -> Result<String, String> {
    // Invisible and direction-changing characters could show the person something else than what is meant.
    let hidden = |c: char| c.is_control()
        || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}');
    let digits = text.chars().filter(char::is_ascii_digit).count();
    if text.is_empty() || text.chars().count() > most || text.chars().any(hidden) || digits >= 12 {
        return Err(format!("Cannot fill the card: '{what}' must be 1–{most} plain characters without a card number."));
    }
    Ok(text.to_owned())
}

impl Order {
    pub(crate) fn reported(merchant: &str, amount: &str, currency: &str, description: &str) -> Result<Self, String> {
        let amount = amount.replace(',', ".");
        let (whole, part) = amount.split_once('.').unwrap_or((amount.as_str(), ""));
        let digits = |text: &str| text.bytes().all(|c| c.is_ascii_digit());
        if whole.is_empty() || whole.len() > 9 || part.len() > 3 || amount.ends_with('.') || !digits(whole) || !digits(part)
            || amount.bytes().all(|c| matches!(c, b'0' | b'.'))
        {
            return Err("Cannot fill the card: 'amount' must be the total to pay, such as 129.90, without a currency or thousands separators.".into());
        }
        let currency = currency.to_ascii_uppercase();
        if currency.len() != 3 || !currency.bytes().all(|c| c.is_ascii_uppercase()) {
            return Err("Cannot fill the card: 'currency' must be a three-letter code such as PLN.".into());
        }
        let whole = whole.trim_start_matches('0');
        let whole = if whole.is_empty() { "0" } else { whole };
        let amount = if part.is_empty() { format!("{whole}.00") } else { format!("{whole}.{part:0<2}") };
        Ok(Self {
            merchant: plain("merchant", merchant, 80)?,
            amount,
            currency,
            description: plain("description", description, 200)?,
            tab_index: 0,
            tab: String::new(),
            page_origin: String::new(),
            frame_origins: Vec::new(),
            targets: std::collections::BTreeMap::new(),
        })
    }

    pub(crate) fn with_targets(mut self, targets: std::collections::BTreeMap<String, String>) -> Self {
        self.targets = targets;
        self
    }

    pub(crate) fn seen(mut self, tab_index: u64, tab: &str, page_origin: &str, frame_origins: Vec<String>) -> Self {
        self.tab_index = tab_index;
        self.tab = tab.to_owned();
        self.page_origin = page_origin.to_owned();
        self.frame_origins = frame_origins;
        self
    }
}

/// What the person is shown.
#[derive(Clone, Serialize)]
pub(super) struct Shown {
    merchant: String,
    amount: String,
    currency: String,
    description: String,
    brand: &'static str,
    last4: String,
    page_origin: String,
    frame_origins: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Pending,
    Approved,
    /// The card is open for this fill; no second one can start.
    Filling,
    Denied,
    Used,
}

pub(super) struct Record {
    pub(super) request: Request,
    bot: String,
    launch: String,
    order: Order,
    entry: Stored,
    pub(super) expires: i64,
    state: State,
}

impl Record {
    pub(super) fn waits(&self, at: i64) -> bool {
        self.state == State::Pending && self.expires > at
    }

    pub(super) fn is_for(&self, entry: &Stored) -> bool {
        self.entry.id == entry.id && self.entry.revision == entry.revision
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Purchase {
    Approved(String),
    Waiting,
    Denied,
}

pub(crate) struct Opened {
    pub(crate) card: CardValues,
    pub(crate) entry: String,
    pub(crate) revision: i64,
}

/// The card, only for the bot's own launch: a helper works in its bot's browser, but never pays there.
fn allowed(db: &Connection, vault: &Vault, bot: &str, launch: &str, name: &str) -> Result<Stored, String> {
    let own = match crate::bots::of_launch(db, launch) {
        Ok(crate::bots::Who::Bot(who)) => who.id == bot,
        _ => false,
    };
    if !own {
        return Err("Only the bot itself can use a payment card, never a helper. Report to the bot that started you.".into());
    }
    let name = checked_name(name).map_err(|_| NO_CARD)?;
    vault.check(db).map_err(|_| "Vault is locked or its key does not match the saved vault.")?;
    grants::may_ask(db, vault, bot, name).ok().flatten().ok_or_else(|| NO_CARD.to_string())
}

impl Vault {
    pub(crate) fn may_purchase(&self, history: &History, bot: &str, launch: &str, name: &str) -> Result<(), String> {
        let db = history.db().map_err(|_| "Vault database is unavailable.")?;
        allowed(&db, self, bot, launch, name).map(drop)
    }

    /// The person's answer for exactly this order, or one new question.
    pub(crate) fn purchase(&self, history: &History, bot: &str, launch: &str, name: &str, order: &Order) -> Result<Purchase, String> {
        let db = history.db().map_err(|_| "Vault database is unavailable.")?;
        let entry = allowed(&db, self, bot, launch, name)?;
        self.requests.purchase(&db, self, bot, launch, &entry, order, now())
    }

    pub(crate) fn open_purchase(&self, history: &History, bot: &str, launch: &str, name: &str, order: &Order, id: &str) -> Result<Opened, String> {
        let db = history.db().map_err(|_| "Vault database is unavailable.")?;
        let entry = allowed(&db, self, bot, launch, name)?;
        self.requests.open_purchase(self, bot, launch, &entry, order, id, now())
    }

    /// A fill that worked uses the approval up. One that did not leaves it for the rest of its time.
    pub(crate) fn finish_purchase(&self, id: &str, filled: bool) {
        let mut records = self.requests.purchases.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(record) = records.iter_mut().find(|r| r.request.id == id && r.state == State::Filling) {
            record.state = if filled { State::Used } else { State::Approved };
        }
    }

    /// Only for hiding a card that was filled before a restart. Approves nothing.
    pub(crate) fn card_to_hide(&self, history: &History, entry: &str, revision: i64) -> Result<CardValues, StoreError> {
        let db = history.db()?;
        self.check(&db).map_err(|_| StoreError)?;
        self.card_values(&version(&db, entry, revision).map_err(|_| StoreError)?)
    }
}

impl Desk {
    fn purchase(
        &self, db: &Connection, vault: &Vault, bot: &str, launch: &str, entry: &Stored, order: &Order, at: i64,
    ) -> Result<Purchase, String> {
        let mut records = self.purchases.lock().map_err(|_| GONE)?;
        records.retain(|r| r.expires > at);
        let same = |r: &&mut Record| r.bot == bot && r.launch == launch && r.entry == *entry && r.order == *order;
        if let Some(record) = records.iter_mut().filter(same).find(|r| r.state != State::Used) {
            return match record.state {
                State::Pending => Ok(Purchase::Waiting),
                State::Approved => Ok(Purchase::Approved(record.request.id.clone())),
                State::Denied => Ok(Purchase::Denied),
                State::Filling | State::Used => Err("This card is being filled right now. Wait for that call's answer.".into()),
            };
        }
        // One open question per bot and card: the person must not find an older amount next to the new one.
        records.retain(|r| r.bot != bot || r.entry.id != entry.id || !matches!(r.state, State::Pending | State::Approved));
        if records.len() >= 64 {
            return Err("Too many purchases are waiting for the person. Nothing was filled.".into());
        }
        let label = crate::bots::one(db, bot).ok().flatten().ok_or(NO_CARD)?.name;
        let (brand, last4) = vault.card_label(entry).map_err(|_| "Vault could not open that card.")?;
        records.push(Record {
            request: Request {
                id: random_id().map_err(|_| "Could not create the approval request.")?,
                bot: label,
                name: entry.name.clone(),
                label: order.merchant.clone(),
                description: order.description.clone(),
                needs_value: false,
                proposal: false,
                can_allow_permanently: false,
                capture: None,
                purchase: Some(Shown {
                    merchant: order.merchant.clone(),
                    amount: order.amount.clone(),
                    currency: order.currency.clone(),
                    description: order.description.clone(),
                    brand,
                    last4,
                    page_origin: order.page_origin.clone(),
                    frame_origins: order.frame_origins.clone(),
                }),
            },
            bot: bot.into(),
            launch: launch.into(),
            order: order.clone(),
            entry: entry.clone(),
            expires: at + PENDING_MS,
            state: State::Pending,
        });
        Ok(Purchase::Waiting)
    }

    fn open_purchase(
        &self, vault: &Vault, bot: &str, launch: &str, entry: &Stored, order: &Order, id: &str, at: i64,
    ) -> Result<Opened, String> {
        let mut records = self.purchases.lock().map_err(|_| GONE)?;
        let record = records
            .iter_mut()
            .find(|r| r.request.id == id && r.state == State::Approved && r.expires > at)
            .filter(|r| r.bot == bot && r.launch == launch && r.entry == *entry && r.order == *order)
            .ok_or(GONE)?;
        let card = vault.card_values(entry).map_err(|_| "Vault could not open that card. Nothing was filled.")?;
        record.state = State::Filling;
        Ok(Opened { card, entry: entry.id.clone(), revision: entry.revision })
    }

    /// `None`: this is not a purchase. A purchase accepts its own approval and a refusal, never the action that
    /// allows a secret, so an app that does not know purchases cannot approve one by mistake.
    pub(super) fn resolve_purchase(
        &self, db: &mut Connection, vault: &Vault, id: &str, action: &Action, value: bool, at: i64,
    ) -> Result<Option<String>, ApiError> {
        let mut records = self.purchases.lock().map_err(|_| StoreError)?;
        let Some(record) = records.iter_mut().find(|r| r.request.id == id) else {
            return if matches!(action, Action::ApprovePurchase) { Err(STALE) } else { Ok(None) };
        };
        if !record.waits(at) || value || !matches!(action, Action::ApprovePurchase | Action::Cancel) {
            return Err(STALE);
        }
        let approve = matches!(action, Action::ApprovePurchase);
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(StoreError::from)?;
        crate::bots::one(&tx, &record.bot).map_err(StoreError::from)?.ok_or(STALE)?;
        if approve {
            vault.check(&tx)?;
            // The card the person saw on the question, still allowed for this bot.
            if saved(&tx, &record.entry.name)?.as_ref() != Some(&record.entry)
                || grants::may_ask(&tx, vault, &record.bot, &record.entry.name)?.as_ref() != Some(&record.entry)
            {
                return Err(CHANGED);
            }
        }
        // Only the generated ID and the checked card name enter the journal.
        let outcome = if approve {
            "approved for one fill within 10 minutes. Call browser_fill_vault_card again now with exactly the same arguments, check the total once more, then press Pay once."
        } else {
            "denied. Do not pay and do not ask again. Tell the person where you stopped."
        };
        post_wake(&tx, &record.bot, &format!("[SwarmHub] Vault purchase request {id} for the card {} was {outcome}", record.entry.name), at)?;
        tx.commit().map_err(StoreError::from)?;
        record.state = if approve { State::Approved } else { State::Denied };
        record.expires = at + if approve { APPROVED_MS } else { DENIED_MS };
        Ok(Some(record.entry.name.clone()))
    }
}

#[cfg(test)]
#[path = "purchase_tests.rs"]
mod tests;
