//! Payment cards. A card is sealed like a secret but is a different kind of entry: no path that hands out a value as
//! text (command, page fill, reveal, copy, connector, proposal) opens one. `Vault::open` refuses it, and `open_card`
//! is the only way in. Neither the number nor the security code leaves this server; apps get brand, last four and expiry.
use super::{
    ApiError, CHANGED, DISABLED, Entry, Failure, Sealed, StoreError, Stored, Vault, Workspace, checked_name, grants, now,
    secret_body, version, workload,
};
use crate::browser_box::card_guard::CardValues;
use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    routing::post,
};
use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};

pub(super) const REFUSED: ApiError =
    ApiError::Conflict("This Vault entry is a payment card. Its details cannot be shown, copied or passed to a command.");
const NOT_A_CARD: ApiError = ApiError::Conflict("This Vault entry is not a payment card.");
/// A card stays valid through its last month everywhere, so count from the time zone where that month ends last.
const LAST_ZONE_MS: i64 = 12 * 60 * 60 * 1000;
const LONGEST_YEARS: i32 = 20;

/// Deliberately without `Debug`, `Display` and `Clone`: nothing can print a card or keep a copy by accident.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Card {
    number: String,
    exp_month: u8,
    exp_year: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cvc: Option<String>,
    /// As printed on the card.
    name: String,
}

/// All that a listing says about a card.
#[derive(Serialize)]
pub(super) struct Summary {
    brand: &'static str,
    last4: String,
    exp_month: u8,
    exp_year: u16,
}

fn luhn(number: &str) -> bool {
    let sum: u32 = number
        .bytes()
        .rev()
        .enumerate()
        .map(|(place, digit)| {
            let digit = u32::from(digit - b'0');
            match (place % 2, digit * 2) {
                (0, _) => digit,
                (_, twice) if twice > 9 => twice - 9,
                (_, twice) => twice,
            }
        })
        .sum();
    sum % 10 == 0
}

/// By the issuer ranges at the start of the number, which holds 12 to 19 digits.
fn brand(number: &str) -> &'static str {
    let start = |digits: usize| number[..digits].parse::<u32>().unwrap_or(0);
    match (start(2), start(3), start(4)) {
        (40..=49, _, _) => "visa",
        (51..=55, _, _) | (_, _, 2221..=2720) => "mastercard",
        (34 | 37, _, _) => "amex",
        (65, _, _) | (_, 644..=649, _) | (_, _, 6011) => "discover",
        (36 | 38 | 39, _, _) | (_, 300..=305, _) | (_, _, 3095) => "diners",
        (_, _, 3528..=3589) => "jcb",
        (62, _, _) => "unionpay",
        (50 | 56..=69, _, _) => "maestro",
        _ => "other",
    }
}

/// The name of an entry is shown to bots and written to the journal, so it must not carry the number.
pub(super) fn label(name: &str) -> Result<&str, ApiError> {
    let name = checked_name(name)?;
    if workload::reserved_name(name) {
        return Err(Failure::Input("That Vault name is reserved. Choose another name for this card.").into());
    }
    if name.bytes().filter(u8::is_ascii_digit).count() >= 12 {
        return Err(Failure::Input("Do not put the card number in the name.").into());
    }
    Ok(name)
}

impl Card {
    /// The card as it is stored, or what is wrong with it. No message repeats anything that was entered.
    fn checked(self, at: i64) -> Result<Self, Failure> {
        let number: String = self.number.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
        if !(12..=19).contains(&number.len()) || !number.bytes().all(|c| c.is_ascii_digit()) || number.starts_with('0') {
            return Err(Failure::Input("Enter the card number, 12–19 digits."));
        }
        let brand = brand(&number);
        let whole = match brand {
            "visa" => matches!(number.len(), 13 | 16 | 19),
            "mastercard" => number.len() == 16,
            "amex" => number.len() == 15,
            _ => true,
        };
        if !whole || !luhn(&number) {
            return Err(Failure::Input("That card number is not valid. Check the digits."));
        }

        let exp_year = if self.exp_year < 100 { self.exp_year + 2000 } else { self.exp_year };
        if !(1..=12).contains(&self.exp_month) {
            return Err(Failure::Input("Enter the expiry month as 1–12."));
        }
        let today = chrono::DateTime::from_timestamp_millis(at - LAST_ZONE_MS)
            .ok_or(Failure::Input("The clock of the workspace host is wrong."))?
            .date_naive();
        let (year, month) = (chrono::Datelike::year(&today), chrono::Datelike::month(&today));
        if (i32::from(exp_year), u32::from(self.exp_month)) < (year, month) {
            return Err(Failure::Input("That card has expired."));
        }
        if i32::from(exp_year) > year + LONGEST_YEARS {
            return Err(Failure::Input("Check the expiry year."));
        }

        let cvc = self.cvc.map(|cvc| cvc.trim().to_owned()).filter(|cvc| !cvc.is_empty());
        if let Some(cvc) = &cvc {
            let length = match brand {
                "amex" => cvc.len() == 4,
                "other" | "maestro" => matches!(cvc.len(), 3 | 4),
                _ => cvc.len() == 3,
            };
            if !length || !cvc.bytes().all(|c| c.is_ascii_digit()) {
                return Err(Failure::Input("Enter the security code: 4 digits for American Express, 3 for other cards."));
            }
        }

        let name = self.name.trim().to_owned();
        if name.is_empty() || name.len() > 100 || name.chars().any(char::is_control)
            || name.bytes().filter(u8::is_ascii_digit).count() >= 12
        {
            return Err(Failure::Input("Enter the name on the card."));
        }
        Ok(Self { number, exp_month: self.exp_month, exp_year, cvc, name })
    }

    fn sealed_text(&self) -> Result<String, StoreError> {
        serde_json::to_string(self).map_err(|_| StoreError)
    }

    pub(super) fn summary(&self) -> Summary {
        Summary {
            brand: brand(&self.number),
            last4: self.number[self.number.len() - 4..].to_owned(),
            exp_month: self.exp_month,
            exp_year: self.exp_year,
        }
    }
}

impl Vault {
    /// The only way to a card's details. Its callers are in this module.
    fn open_card(&self, stored: &Stored) -> Result<Card, StoreError> {
        if stored.kind != super::Kind::Card {
            return Err(StoreError);
        }
        let card: Card = serde_json::from_str(&self.unseal(stored)?).map_err(|_| StoreError)?;
        // `brand` and `summary` index into the number.
        if card.number.len() < 12 || !card.number.is_ascii() {
            return Err(StoreError);
        }
        Ok(card)
    }

    /// The card for the page or for the guard that hides it. The callers are in `requests::purchase`.
    pub(super) fn card_values(&self, stored: &Stored) -> Result<CardValues, StoreError> {
        let Card { number, exp_month, exp_year, cvc, name } = self.open_card(stored)?;
        Ok(CardValues { number, exp_month, exp_year, cvc, name })
    }

    /// Brand and last four, for the person's question.
    pub(super) fn card_label(&self, stored: &Stored) -> Result<(&'static str, String), StoreError> {
        let Summary { brand, last4, .. } = self.open_card(stored)?.summary();
        Ok((brand, last4))
    }

    /// Adds what an app may show. A card that cannot be opened is listed without it, so that it can be removed.
    pub(super) fn describe_card(&self, db: &Connection, entry: &mut Entry) {
        if entry.kind == super::Kind::Card {
            entry.card = version(db, &entry.id, entry.revision)
                .ok()
                .and_then(|stored| self.open_card(&stored).ok())
                .map(|card| card.summary());
        }
    }
}

fn card_version(db: &Connection, id: &str, revision: i64) -> Result<Stored, ApiError> {
    let stored = version(db, id, revision)?;
    if stored.kind != super::Kind::Card {
        return Err(NOT_A_CARD);
    }
    Ok(stored)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Create {
    /// What the person calls this card in Vault.
    name: String,
    card: Card,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Replace {
    revision: i64,
    card: Card,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MayAsk {
    revision: i64,
    /// The bot's ID.
    bot: String,
    allowed: bool,
}

pub(super) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/vault/cards", post(create))
        .route("/api/vault/cards/{id}/replace", post(replace))
        .route("/api/vault/cards/{id}/grant", post(may_ask))
}

pub(super) async fn create(
    State(w): State<Workspace>,
    body: Result<Json<Create>, JsonRejection>,
) -> Result<(StatusCode, Json<Entry>), ApiError> {
    let body = secret_body(body)?;
    let vault = w.vault.ok_or(DISABLED)?;
    let name = label(&body.name)?;
    let card = body.card.checked(now())?;
    let mut db = w.history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(StoreError::from)?;
    let (mut row, sealed): (Entry, Sealed) = vault.create_kind(&tx, super::Kind::Card, name, card.sealed_text()?)?;
    tx.commit().map_err(StoreError::from)?;
    sealed.commit();
    row.card = Some(card.summary());
    Ok((StatusCode::CREATED, Json(row)))
}

/// A replaced card is another card: every bot that was allowed to ask for the old one must be allowed again.
pub(super) async fn replace(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Result<Json<Replace>, JsonRejection>,
) -> Result<Json<Entry>, ApiError> {
    let body = secret_body(body)?;
    let vault = w.vault.ok_or(DISABLED)?;
    let card = body.card.checked(now())?;
    let mut db = w.history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(StoreError::from)?;
    vault.check(&tx)?;
    let old = card_version(&tx, &id, body.revision)?;
    let (mut row, sealed) = vault.update(&tx, &old, &old.name, card.sealed_text()?)?;
    vault.schedule_retirement(&tx, &old)?;
    tx.commit().map_err(StoreError::from)?;
    sealed.commit();
    vault.requests.invalidate(&old);
    vault.finish_retirements(&db);
    row.card = Some(card.summary());
    Ok(Json(row))
}

/// "This bot may ask to use this card." It allows a question to the person and nothing else: `grants::authorized`,
/// which commands and page fills go through, never accepts a card.
pub(super) async fn may_ask(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Result<Json<MayAsk>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let body = secret_body(body)?;
    let vault = w.vault.ok_or(DISABLED)?;
    let mut db = w.history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(StoreError::from)?;
    vault.check(&tx)?;
    let card = card_version(&tx, &id, body.revision)?;
    if body.allowed {
        // A row that does not open is not the card the person saw.
        vault.open_card(&card).map_err(|_| CHANGED)?;
        let bot = crate::bots::one(&tx, &body.bot).map_err(StoreError::from)?.ok_or(ApiError::NotFound)?;
        let pending = grants::create(&tx, &vault, &bot.id, &bot.name, &card)?;
        tx.commit().map_err(StoreError::from)?;
        pending.commit();
    } else {
        grants::forget(&tx, &vault, &card.id, &body.bot)?;
        tx.commit().map_err(StoreError::from)?;
    }
    Ok(Json(serde_json::json!({"allowed": body.allowed})))
}

#[cfg(test)]
#[path = "cards_tests.rs"]
pub(super) mod tests;
