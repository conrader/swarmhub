use super::super::{
    Backend, Create as CreateSecret, Kind, Rename, Replace as ReplaceSecret, keychain, list, rename, reveal, saved,
};
use super::*;
use crate::history::History;

// Numbers the networks publish for testing.
const VISA: &str = "4242424242424242";
const MASTERCARD: &str = "5555555555554444";
const AMEX: &str = "378282246310005";
const CVC: &str = "739";
const HOLDER: &str = "Ada Example";
const NAME: &str = "COMPANY_VISA";
/// 2026-06-15.
const AT: i64 = 1_781_481_600_000;

fn card(number: &str, cvc: Option<&str>) -> Card {
    Card { number: number.into(), exp_month: 12, exp_year: 2045, cvc: cvc.map(Into::into), name: HOLDER.into() }
}

/// Saves a card through the route the apps use.
pub(in crate::vault) async fn add(w: &Workspace, name: &str) -> Entry {
    let body = Create { name: name.into(), card: card(VISA, Some(CVC)) };
    let (status, Json(entry)) = create(State(w.clone()), Ok(Json(body))).await.ok().expect("card saved");
    assert_eq!(status, StatusCode::CREATED);
    entry
}

fn workspace(bots: &[&str]) -> (tempfile::TempDir, History, Vault, Workspace) {
    let (dir, history) = crate::bots::testing::journal(bots);
    let vault = Vault::fixture();
    let mut w = crate::steer_turn_tests::test_workspace(dir.path().join("unused.sock"), history.clone());
    w.vault = Some(vault.clone());
    (dir, history, vault, w)
}

async fn allow(w: &Workspace, entry: &Entry, bot: &str, allowed: bool) -> bool {
    let body = MayAsk { revision: entry.revision, bot: bot.into(), allowed };
    may_ask(State(w.clone()), Path(entry.id.clone()), Ok(Json(body))).await.is_ok()
}

async fn listing(w: &Workspace) -> serde_json::Value {
    list(State(w.clone())).await.ok().expect("listing").0
}

fn refused<T>(result: Result<T, ApiError>) -> bool {
    matches!((result.err(), REFUSED), (Some(ApiError::Conflict(is)), ApiError::Conflict(want)) if is == want)
}

#[tokio::test]
async fn a_card_is_never_shown_filled_looked_up_or_overwritten_even_with_a_valid_grant() {
    let (_dir, history, vault, w) = workspace(&["Research"]);
    let entry = add(&w, NAME).await;
    assert!(allow(&w, &entry, "research-id", true).await);
    let grants = listing(&w).await["grants"].clone();
    assert_eq!((grants[0]["kind"].as_str(), grants[0]["bot_id"].as_str()), (Some("card"), Some("research-id")));

    assert!(refused(reveal(State(w.clone()), Path(NAME.into())).await));
    let filled = vault.lookup_authorized_for_browser(&history, "research-id", "launch", NAME).unwrap_err();
    assert!(filled.contains("not authorized") && !filled.contains(VISA));
    assert!(refused(vault.lookup(&history, NAME)));
    assert!(refused(vault.lookup_versioned(&history, NAME)));
    assert!(refused(vault.put_connector(&history, NAME, "other-value".into())));
    assert!(refused(vault.remove_connector(&history, NAME)));
    assert!(vault.create_blind(&history, NAME, "generated".into()).is_err());
    vault.rollback_blind(&history, &entry.id, entry.revision);
    let body = ReplaceSecret { value: "other-value".into(), revision: entry.revision };
    assert!(refused(super::super::replace(State(w.clone()), Path(entry.id.clone()), Ok(Json(body))).await));

    // Nothing above changed the card, and only its own module opens it.
    let stored = saved(&history.db().unwrap(), NAME).unwrap().unwrap();
    assert_eq!((stored.revision, stored.kind), (entry.revision, Kind::Card));
    assert!(vault.open(&stored).is_err());
    assert_eq!(vault.open_card(&stored).ok().unwrap().number, VISA);

    // The switch goes off again, more than once without harm.
    assert!(allow(&w, &entry, "research-id", false).await && allow(&w, &entry, "research-id", false).await);
    assert_eq!(listing(&w).await["grants"], serde_json::json!([]));
}

#[tokio::test]
async fn card_routes_refuse_secrets_unknown_bots_and_old_revisions() {
    let (_dir, _history, vault, w) = workspace(&["Research"]);
    let body = CreateSecret { name: "API_KEY".into(), value: "synthetic".into() };
    let (_, Json(secret)) = super::super::create(State(w.clone()), Ok(Json(body))).await.ok().unwrap();
    assert!(!allow(&w, &secret, "research-id", true).await);
    let body = Replace { revision: secret.revision, card: card(VISA, None) };
    assert!(replace(State(w.clone()), Path(secret.id.clone()), Ok(Json(body))).await.is_err());

    let mut entry = add(&w, NAME).await;
    assert!(!allow(&w, &entry, "nobody", true).await);
    entry.revision += 1;
    assert!(!allow(&w, &entry, "research-id", true).await);
    // Names are shown to bots and collide with connectors.
    for name in [VISA, "4242 4242 4242 4242", "gmail card", "watch example.com"] {
        let body = Create { name: name.into(), card: card(VISA, None) };
        assert!(create(State(w.clone()), Ok(Json(body))).await.is_err());
    }
    assert_eq!(vault.lookup(&w.history, "API_KEY").ok().flatten().as_deref(), Some("synthetic"));
}

#[tokio::test]
async fn changing_the_kind_in_the_database_breaks_decryption_on_both_backends() {
    for on_keychain in [false, true] {
        let (_dir, history, mut vault, mut w) = workspace(&["Research"]);
        if on_keychain {
            vault.backend = Backend::Keychain(keychain::Keychain::fixture(history.file()));
            w.vault = Some(vault.clone());
        }
        let entry = add(&w, NAME).await;
        assert!(allow(&w, &entry, "research-id", true).await);
        vault.put_connector(&history, "API_KEY", "synthetic".into()).ok().unwrap();
        let flip = |name: &str, kind: &str| {
            history.db().unwrap().execute("UPDATE vault_secrets SET kind=?2 WHERE name=?1", [name, kind]).unwrap();
        };
        let stored = |name: &str| saved(&history.db().unwrap(), name).unwrap().unwrap();

        flip(NAME, "secret");
        assert!(vault.unseal(&stored(NAME)).is_err());
        assert!(vault.lookup(&history, NAME).is_err());
        assert!(reveal(State(w.clone()), Path(NAME.into())).await.is_err());
        assert!(vault.lookup_authorized_for_browser(&history, "research-id", "launch", NAME).is_err());
        assert_eq!(listing(&w).await["grants"], serde_json::json!([]), "the grant was for a card");
        if on_keychain {
            // Nor does the marker of values saved before entries were bound.
            let mut forged = stored(NAME);
            forged.bytes = keychain::LEGACY_MARKER.to_vec();
            assert!(vault.open(&forged).is_err());
        }

        flip("API_KEY", "card");
        assert!(vault.unseal(&stored("API_KEY")).is_err());
        assert!(vault.open_card(&stored("API_KEY")).is_err());
        let entries = listing(&w).await["entries"].clone();
        assert!(entries[0]["kind"] == "card" && entries[0].get("last4").is_none(), "still listed, so it can be removed");

        flip(NAME, "card");
        flip("API_KEY", "secret");
        assert!(vault.open_card(&stored(NAME)).is_ok());
        assert_eq!(vault.lookup(&history, "API_KEY").ok().flatten().as_deref(), Some("synthetic"));
    }
}

#[tokio::test]
async fn replacing_or_renaming_a_card_revokes_its_grants() {
    let (_dir, history, vault, w) = workspace(&["Research", "Other"]);
    let mut entry = add(&w, NAME).await;
    for bot in ["research-id", "other-id"] {
        assert!(allow(&w, &entry, bot, true).await);
    }
    assert_eq!(listing(&w).await["grants"].as_array().unwrap().len(), 2);
    history.db().unwrap().execute_batch("CREATE TABLE old_grants AS SELECT * FROM vault_bot_grants").unwrap();

    let body = Replace { revision: entry.revision, card: card(MASTERCARD, None) };
    entry = replace(State(w.clone()), Path(entry.id.clone()), Ok(Json(body))).await.ok().unwrap().0;
    let now = listing(&w).await;
    assert_eq!((now["grants"].clone(), now["entries"][0]["last4"].as_str()), (serde_json::json!([]), Some("4444")));
    // Rows put back by hand do not bring them back, not even for the new revision.
    history.db().unwrap().execute_batch(
        "INSERT INTO vault_bot_grants SELECT * FROM old_grants; UPDATE vault_bot_grants SET revision=revision+1",
    ).unwrap();
    assert_eq!(listing(&w).await["grants"], serde_json::json!([]));

    assert!(allow(&w, &entry, "research-id", true).await);
    let body = Rename { name: "TRAVEL_CARD".into(), revision: entry.revision };
    let renamed = rename(State(w.clone()), Path(entry.id.clone()), Ok(Json(body))).await.ok().unwrap().0;
    assert_eq!(renamed.card.as_ref().map(|card| card.last4.as_str()), Some("4444"));
    assert_eq!(listing(&w).await["grants"], serde_json::json!([]));
    let body = Rename { name: MASTERCARD.into(), revision: renamed.revision };
    assert!(rename(State(w.clone()), Path(entry.id.clone()), Ok(Json(body))).await.is_err());
    let stored = saved(&history.db().unwrap(), "TRAVEL_CARD").unwrap().unwrap();
    assert_eq!(vault.open_card(&stored).ok().unwrap().number, MASTERCARD);
}

#[tokio::test]
async fn listings_and_the_database_hold_no_number_code_or_holder() {
    let (_dir, history, _vault, w) = workspace(&["Research"]);
    let entry = add(&w, NAME).await;
    let shown = serde_json::to_value(&entry).unwrap();
    let listed = listing(&w).await["entries"][0].clone();
    assert_eq!(shown, listed);
    let mut fields: Vec<_> = listed.as_object().unwrap().keys().map(String::as_str).collect();
    fields.sort_unstable();
    assert_eq!(fields, ["brand", "exp_month", "exp_year", "id", "kind", "last4", "name", "revision", "updated_ms"]);
    assert_eq!((listed["brand"].as_str(), listed["last4"].as_str()), (Some("visa"), Some("4242")));
    assert_eq!((listed["exp_month"].as_i64(), listed["exp_year"].as_i64()), (Some(12), Some(2045)));
    let text = listed.to_string();
    assert!(!text.contains(VISA) && !text.contains(HOLDER) && listed.get("cvc").is_none());

    let sealed = saved(&history.db().unwrap(), NAME).unwrap().unwrap().bytes;
    for part in [VISA, "4242", HOLDER] {
        assert!(!sealed.windows(part.len()).any(|bytes| bytes == part.as_bytes()));
    }
}

#[test]
fn numbers_are_checked_by_digits_length_and_luhn_and_name_their_brand() {
    for (number, brand, last4) in [
        (VISA, "visa", "4242"),
        ("4242 4242-4242 4242", "visa", "4242"),
        (MASTERCARD, "mastercard", "4444"),
        ("2223003122003222", "mastercard", "3222"),
        (AMEX, "amex", "0005"),
        ("6011111111111117", "discover", "1117"),
        ("3056930009020004", "diners", "0004"),
        ("36227206271667", "diners", "1667"),
        ("3566002020360505", "jcb", "0505"),
        ("6200000000000005", "unionpay", "0005"),
    ] {
        let summary = card(number, None).checked(AT).ok().expect("a valid test number").summary();
        assert_eq!((summary.brand, summary.last4.as_str()), (brand, last4));
    }
    for number in [
        "", "4242424242424241", "424242424242424", "42424242424", "42424242424242424242", "0000000000000000",
        "4242x424242424242", "４２４２４２４２４２４２４２４２", "4242\n424242424242",
    ] {
        let why = card(number, None).checked(AT).err().expect("not a card number");
        assert!(matches!(why, Failure::Input(text) if number.is_empty() || !text.contains(number)));
    }
}

#[test]
fn expiry_security_code_and_holder_are_checked() {
    let expires = |exp_month, exp_year, at| Card { exp_month, exp_year, ..card(VISA, None) }.checked(at).is_ok();
    // AT is in June 2026: that month still counts, the one before does not.
    assert!(expires(6, 2026, AT) && expires(6, 26, AT) && expires(1, 2027, AT));
    assert!(!expires(5, 2026, AT) && !expires(12, 2025, AT) && !expires(0, 2030, AT) && !expires(13, 2030, AT));
    assert!(expires(12, 2046, AT) && !expires(1, 2047, AT) && !expires(1, 9999, AT));
    // 2026-07-01 06:00 UTC is still June in the west; a day later it is not.
    assert!(expires(6, 2026, 1_782_885_600_000) && !expires(6, 2026, 1_782_972_000_000));

    let code = |number, cvc| card(number, Some(cvc)).checked(AT).is_ok();
    assert!(code(VISA, "123") && code(VISA, "012") && code(VISA, " 123 ") && code(AMEX, "1234"));
    assert!(!code(VISA, "1234") && !code(VISA, "12") && !code(AMEX, "123") && !code(VISA, "12a"));
    // It is optional, and an empty field means none.
    assert!(card(VISA, None).checked(AT).ok().unwrap().cvc.is_none());
    assert!(card(VISA, Some("")).checked(AT).ok().unwrap().cvc.is_none());

    let holder = |name: &str| Card { name: name.into(), ..card(VISA, None) }.checked(AT).is_ok();
    assert!(holder("Zoë Example") && holder(" Ada "));
    assert!(!holder(" ") && !holder("Ada\nExample") && !holder(VISA) && !holder(&"a".repeat(101)));
}
