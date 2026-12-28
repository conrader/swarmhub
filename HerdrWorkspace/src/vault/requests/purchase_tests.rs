use super::*;
use rusqlite::params;

const AT: i64 = 1_781_481_600_000;
const NAME: &str = "COMPANY_VISA";
const CARD: &str = r#"{"number":"4242424242424242","exp_month":12,"exp_year":2045,"cvc":"739","name":"Ada Example"}"#;

/// A bot with a launch of its own that may ask for one card.
fn setup() -> (tempfile::TempDir, History, Vault, String, Stored) {
    let (dir, history) = crate::bots::testing::journal(&["Ana"]);
    let vault = Vault::fixture();
    let mut db = history.db().unwrap();
    let bot: String = db.query_row("SELECT id FROM bots WHERE name='Ana'", [], |r| r.get(0)).unwrap();
    db.execute("UPDATE bots SET noted_launch='own' WHERE id=?1", [&bot]).unwrap();
    for (launch, agent) in [("own", "Ana"), ("helper", "Helper")] {
        db.execute(
            "INSERT INTO journal (launch_key,core_id,agent,address,created_ms,kind,state,text,at_ms)
             VALUES (?1,'test-core',?2,'fixture',1,'task','sent','fixture',1)",
            params![launch, agent],
        ).unwrap();
    }
    let tx = db.transaction().unwrap();
    let (row, sealed) = vault.create_kind(&tx, super::super::super::Kind::Card, NAME, CARD.into()).ok().unwrap();
    let entry = version(&tx, &row.id, row.revision).ok().unwrap();
    let grant = grants::create(&tx, &vault, &bot, "Ana", &entry).ok().unwrap();
    tx.commit().unwrap();
    sealed.commit();
    grant.commit();
    drop(db);
    (dir, history, vault, bot, entry)
}

fn order(amount: &str, page: &str, frame: &str) -> Order {
    Order::reported("Shop", amount, "pln", "Two books").unwrap().seen(0, "tab-1", page, vec![frame.into()])
}

fn usual() -> Order {
    order("129,9", "https://shop.example", "https://pay.example")
}

#[test]
fn one_approval_fills_once_and_only_what_was_approved() {
    let (_dir, history, vault, bot, entry) = setup();
    let mut db = history.db().unwrap();
    let desk = &vault.requests;
    assert_eq!(desk.purchase(&db, &vault, &bot, "own", &entry, &usual(), AT).unwrap(), Purchase::Waiting);
    assert_eq!(desk.purchase(&db, &vault, &bot, "own", &entry, &usual(), AT).unwrap(), Purchase::Waiting);
    let asked = desk.list(AT).ok().unwrap();
    assert_eq!(asked.len(), 1, "one question");
    let shown = serde_json::to_value(&asked[0]).unwrap();
    assert_eq!(shown["purchase"], serde_json::json!({"merchant":"Shop","amount":"129.90","currency":"PLN",
        "description":"Two books","brand":"visa","last4":"4242","page_origin":"https://shop.example",
        "frame_origins":["https://pay.example"]}));
    assert!(!shown.to_string().contains("424242") && !shown.to_string().contains("739"));
    let id = asked[0].id.clone();
    assert!(desk.open_purchase(&vault, &bot, "own", &entry, &usual(), &id, AT).is_err(), "not approved yet");
    for legacy in [Action::Save, Action::AllowRepeated, Action::AllowPermanently, Action::AcceptProposal] {
        assert!(desk.resolve(&mut db, &vault, &id, legacy, None, AT).is_err());
    }
    desk.resolve(&mut db, &vault, &id, Action::ApprovePurchase, None, AT).ok().unwrap();
    for other in [
        order("130", "https://shop.example", "https://pay.example"),
        order("129.90", "https://evil.example", "https://pay.example"),
        order("129.90", "https://shop.example", "https://evil.example"),
        usual().seen(1, "tab-2", "https://shop.example", vec!["https://pay.example".into()]),
    ] {
        assert!(desk.open_purchase(&vault, &bot, "own", &entry, &other, &id, AT).is_err());
    }
    assert!(desk.open_purchase(&vault, &bot, "other", &entry, &usual(), &id, AT).is_err());
    assert!(desk.open_purchase(&vault, &bot, "own", &entry, &usual(), &id, AT + APPROVED_MS).is_err());
    let opened = desk.open_purchase(&vault, &bot, "own", &entry, &usual(), &id, AT).ok().unwrap();
    assert_eq!(opened.card.number, "4242424242424242");
    assert!(desk.open_purchase(&vault, &bot, "own", &entry, &usual(), &id, AT).is_err(), "no second fill at once");
    vault.finish_purchase(&id, false);
    assert!(desk.open_purchase(&vault, &bot, "own", &entry, &usual(), &id, AT).is_ok(), "a failed fill uses nothing up");
    vault.finish_purchase(&id, true);
    assert!(desk.open_purchase(&vault, &bot, "own", &entry, &usual(), &id, AT).is_err());
    assert_eq!(desk.purchase(&db, &vault, &bot, "own", &entry, &usual(), AT).unwrap(), Purchase::Waiting, "asked again");
}

#[test]
fn helpers_and_bots_without_the_grant_are_refused() {
    let (_dir, history, vault, bot, entry) = setup();
    vault.may_purchase(&history, &bot, "own", NAME).unwrap();
    assert!(vault.may_purchase(&history, &bot, "helper", NAME).is_err());
    assert!(vault.may_purchase(&history, &bot, "unknown", NAME).is_err());
    assert!(vault.may_purchase(&history, &bot, "own", "OTHER").is_err());
    grants::forget(&history.db().unwrap(), &vault, &entry.id, &bot).ok().unwrap();
    assert!(vault.may_purchase(&history, &bot, "own", NAME).is_err());
}

#[test]
fn only_the_workspace_token_approves() {
    use axum::http::{HeaderMap, header::AUTHORIZATION};
    let vault = Vault::fixture();
    let with = |token: &str| HeaderMap::from_iter([(AUTHORIZATION, format!("Bearer {token}").parse().unwrap())]);
    assert!(super::super::by_person(&with("person"), "person"));
    assert!(!super::super::by_person(&with(&vault.session("own", "Ana").unwrap()), "person"));
    assert!(!super::super::by_person(&HeaderMap::new(), "person") && !super::super::by_person(&with(""), ""));
}

#[test]
fn reported_text_must_be_plain() {
    for (merchant, amount, currency) in [("Shop", "0.00", "PLN"), ("Shop", "1,299.00", "PLN"), ("Shop", "12", "zł"),
        ("Sh\u{202e}op", "12", "PLN"), ("4242 4242 4242 4242", "12", "PLN"), ("Shop", "-5", "PLN")] {
        assert!(Order::reported(merchant, amount, currency, "Books").is_err(), "{merchant} {amount} {currency}");
    }
}
