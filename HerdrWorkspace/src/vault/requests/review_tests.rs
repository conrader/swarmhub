use super::*;
use super::super::{ONCE_MS, Order, PENDING_MS, PROPOSAL_MS, Proposal, grants};
use crate::{
    bots::testing::{id_of, journal, set_sleeping},
    history::History,
};

const AT: i64 = 1_781_481_600_000;
const NAME: &str = "FIXTURE_TOKEN";
const VALUE: &str = "synthetic-credential-4f9aQ7zL";

/// Jarvis is the main bot; Shop and Other are ordinary ones. The secret is saved.
fn setup() -> (tempfile::TempDir, History, Vault) {
    let (dir, history) = journal(&["Jarvis", "Shop", "Other"]);
    let vault = Vault::fixture();
    vault.put_connector(&history, NAME, VALUE.into()).unwrap();
    (dir, history, vault)
}

fn session(vault: &Vault, bot: &str) -> Session {
    let token = vault.bot_session(&format!("launch-{bot}"), bot, Some(&id_of(bot))).unwrap();
    vault.requests.authenticate(&token).unwrap()
}

fn ask(vault: &Vault, db: &Connection, session: &Session, name: &str, at: i64) -> i64 {
    let state = vault.requests.submit(db, vault, session, name, "Reports", "Read the reports", None, true, at).unwrap();
    assert_eq!(state, "pending");
    newest(vault, session, name)
}

fn newest(vault: &Vault, session: &Session, name: &str) -> i64 {
    let records = vault.requests.records.lock().unwrap();
    number(&records.get(&(session.launch.clone(), name.to_ascii_lowercase())).unwrap().request.id).unwrap()
}

/// Every message waiting for this bot, oldest first.
fn told(db: &Connection, bot: &str) -> Vec<String> {
    let mut rows = db
        .prepare(
            "SELECT o.text FROM bot_outbox o JOIN vault_wakes v ON v.outbox=o.id
             WHERE o.bot=?1 AND o.state='pending' ORDER BY o.id",
        )
        .unwrap();
    rows.query_map([id_of(bot)], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
}

fn audits(db: &Connection, code: &str) -> Vec<String> {
    let mut rows = db.prepare("SELECT text FROM bot_history WHERE bot='jarvis-id' AND code=?1 ORDER BY id").unwrap();
    rows.query_map([code], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
}

fn decide(vault: &Vault, db: &mut Connection, by: &Session, verdict: Verdict, number: i64, at: i64) -> Result<Value, String> {
    vault.requests.review(db, vault, by, verdict, ACCESS, number, Some("its task needs it"), at)
}

#[test]
fn a_new_request_goes_to_the_main_bot_with_names_and_texts_only_and_later_to_the_person() {
    let (_dir, history, vault) = setup();
    let shop = session(&vault, "Shop");
    let db = history.db().unwrap();
    let number = ask(&vault, &db, &shop, NAME, AT);

    let notes = told(&db, "Jarvis");
    assert_eq!(notes.len(), 1);
    for said in [
        format!("[SwarmHub] Vault request {number} from Shop (shop-id)").as_str(), NAME, "Label: Reports", "Read the reports",
        "inbox_approve", "inbox_dismiss", "inbox_escalate", "after 10 minutes",
    ] {
        assert!(notes[0].contains(said), "{said}: {}", notes[0]);
    }
    assert!(told(&db, "Shop").is_empty() && told(&db, "Other").is_empty());

    // Asking again finds the same request and does not tell the main bot twice.
    assert_eq!(ask(&vault, &db, &shop, NAME, AT + 1), number);
    assert_eq!(told(&db, "Jarvis").len(), 1);

    // The list says the same, and nothing written anywhere holds the value.
    let (requests, proposals) = vault.inbox("jarvis-id", None, AT).unwrap();
    assert!(proposals.is_empty());
    assert_eq!(requests.len(), 1);
    assert_eq!((&requests[0]["id"], &requests[0]["bot_id"]), (&json!(number), &json!("shop-id")));
    assert_eq!((&requests[0]["can_approve"], &requests[0]["with_person"]), (&json!(true), &json!(false)));
    assert!(vault.inbox("jarvis-id", Some("other-id"), AT).unwrap().0.is_empty());
    let written: String = db.query_row(
        "SELECT coalesce((SELECT group_concat(text) FROM bot_outbox),'')||coalesce((SELECT group_concat(text) FROM bot_history),'')",
        [], |row| row.get(0),
    ).unwrap();
    assert!(!written.contains(VALUE) && !json!(requests).to_string().contains(VALUE));

    // The person is asked when the main bot's time is over, and can still decide for hours.
    assert!(vault.requests.list(AT + MAIN_MS - 1).unwrap().is_empty());
    assert_eq!(vault.requests.list(AT + MAIN_MS).unwrap().len(), 1);
    assert_eq!(vault.inbox("jarvis-id", None, AT + MAIN_MS).unwrap().0[0]["with_person"], json!(true));
    assert!(vault.requests.list(AT + PENDING_MS).unwrap().is_empty());
}

#[test]
fn the_main_bots_yes_is_temporary_settles_the_request_and_wakes_the_bot() {
    let (_dir, history, vault) = setup();
    let (jarvis, shop, other) = (session(&vault, "Jarvis"), session(&vault, "Shop"), session(&vault, "Other"));
    let desk = &vault.requests;
    let mut db = history.db().unwrap();
    let number = ask(&vault, &db, &shop, NAME, AT);

    let done = decide(&vault, &mut db, &jarvis, Verdict::Approve, number, AT).unwrap();
    assert_eq!((&done["action"], &done["result"]["name"]), (&json!("approve"), &json!(NAME)));
    assert!(!done.to_string().contains(VALUE));

    assert_eq!(desk.status(&db, &vault, &shop, NAME, AT).unwrap(), "approved");
    assert!(vault.inbox("jarvis-id", None, AT).unwrap().0.is_empty());
    assert!(desk.list(AT + MAIN_MS).unwrap().is_empty(), "the person is not asked any more");
    let wake = told(&db, "Shop");
    assert_eq!(wake.len(), 1);
    assert!(wake[0].contains(NAME) && wake[0].contains("approved (up to 10 commands within 30 minutes)"));
    let audit = audits(&db, "inbox_approve");
    assert_eq!(audit.len(), 1);
    assert!(audit[0].contains(&format!("approved vault_request {NAME} of Shop #{number}")) && audit[0].contains("its task needs it"));

    // Only the bot that asked, only for a while, and never as standing access.
    assert!(desk.take(&mut db, &vault, &other, &[NAME.into()], AT).is_err());
    assert!(desk.take(&mut db, &vault, &jarvis, &[NAME.into()], AT).is_err());
    assert_eq!(desk.take(&mut db, &vault, &shop, &[NAME.into()], AT).unwrap(), [(NAME.to_owned(), VALUE.to_owned())]);
    assert!(desk.take(&mut db, &vault, &shop, &[NAME.into()], AT + REUSABLE_MS).is_err());
    assert!(grants::list(&db, &vault).unwrap().is_empty());

    // A second decision finds nothing and records nothing.
    assert_eq!(decide(&vault, &mut db, &jarvis, Verdict::Dismiss, number, AT).unwrap_err(), GONE);
    assert_eq!(audits(&db, "inbox_dismiss").len(), 0);
}

#[test]
fn the_main_bot_denies_or_leaves_a_request_to_the_person() {
    let (_dir, history, vault) = setup();
    let (jarvis, shop, other) = (session(&vault, "Jarvis"), session(&vault, "Shop"), session(&vault, "Other"));
    let desk = &vault.requests;
    let mut db = history.db().unwrap();

    let denied = ask(&vault, &db, &shop, NAME, AT);
    decide(&vault, &mut db, &jarvis, Verdict::Dismiss, denied, AT).unwrap();
    assert_eq!(desk.status(&db, &vault, &shop, NAME, AT).unwrap(), "cancelled");
    assert!(desk.take(&mut db, &vault, &shop, &[NAME.into()], AT).is_err());
    assert!(desk.list(AT + MAIN_MS).unwrap().is_empty());
    assert!(told(&db, "Shop")[0].contains("denied"));
    assert_eq!(audits(&db, "inbox_dismiss").len(), 1);

    let left = ask(&vault, &db, &other, NAME, AT);
    assert!(desk.list(AT).unwrap().is_empty());
    for _ in 0..2 {
        decide(&vault, &mut db, &jarvis, Verdict::Escalate, left, AT).unwrap();
    }
    assert_eq!(audits(&db, "inbox_escalate").len(), 1, "once more changes nothing");
    assert!(told(&db, "Other").is_empty(), "nothing is decided yet");
    assert_eq!(desk.status(&db, &vault, &other, NAME, AT).unwrap(), "pending");
    let shown = desk.list(AT).unwrap();
    assert_eq!(shown.len(), 1);
    // The person decides as always, also for good.
    desk.resolve(&mut db, &vault, &shown[0].id, Action::AllowPermanently, None, AT).unwrap();
    assert_eq!(desk.status(&db, &vault, &other, NAME, AT + REUSABLE_MS).unwrap(), "approved");
}

#[test]
fn nobody_but_the_main_bots_own_signed_session_decides() {
    let (_dir, history, vault) = setup();
    let (jarvis, shop, other) = (session(&vault, "Jarvis"), session(&vault, "Shop"), session(&vault, "Other"));
    let helper = vault.requests.authenticate(&vault.session("jarvis-helper", "Jarvis").unwrap()).unwrap();
    let mut db = history.db().unwrap();
    let number = ask(&vault, &db, &shop, NAME, AT);
    for verdict in [Verdict::Approve, Verdict::Dismiss, Verdict::Escalate] {
        for outsider in [&shop, &other, &helper] {
            let why = decide(&vault, &mut db, outsider, verdict, number, AT).unwrap_err();
            assert!(why.contains("403"), "{verdict:?}: {why}");
        }
    }
    assert!(vault.requests.authenticate("launch-Jarvis").is_none(), "a launch key is no credential");

    // Every agent can write the journal. A bot that makes itself the main bot there gets no yes for itself.
    db.execute_batch("UPDATE bots SET main=0; UPDATE bots SET main=1 WHERE id='shop-id';").unwrap();
    assert_eq!(decide(&vault, &mut db, &shop, Verdict::Approve, number, AT).unwrap_err(), OWN);
    assert!(decide(&vault, &mut db, &jarvis, Verdict::Approve, number, AT).unwrap_err().contains("403"));
    assert_eq!(vault.requests.status(&db, &vault, &shop, NAME, AT).unwrap(), "pending");
    assert!(told(&db, "Shop").is_empty());
}

#[test]
fn own_helper_money_and_missing_value_requests_stay_with_the_person() {
    let (_dir, history, vault) = setup();
    for name in ["REVOLUT_PASSCODE", "STRIPE_KEY", "COMPANY_CARD"] {
        vault.put_connector(&history, name, VALUE.into()).unwrap();
    }
    let (jarvis, shop) = (session(&vault, "Jarvis"), session(&vault, "Shop"));
    let helper = vault.requests.authenticate(&vault.session("shop-helper", "Shop").unwrap()).unwrap();
    let mut db = history.db().unwrap();
    for (who, name, why) in [
        (&jarvis, NAME, OWN), (&helper, NAME, NO_BOT), (&shop, "REVOLUT_PASSCODE", MONEY), (&shop, "STRIPE_KEY", MONEY),
        (&shop, "COMPANY_CARD", MONEY),
    ] {
        let before = vault.requests.list(AT).unwrap().len();
        let number = ask(&vault, &db, who, name, AT);
        assert_eq!(vault.requests.list(AT).unwrap().len(), before + 1, "{name}: the person is asked at once");
        assert_eq!(decide(&vault, &mut db, &jarvis, Verdict::Approve, number, AT).unwrap_err(), why);
        assert_eq!(vault.requests.status(&db, &vault, who, name, AT).unwrap(), "pending");
    }
    assert!(told(&db, "Jarvis").is_empty(), "it cannot decide any of these");

    // Nobody but the person can enter a value. The main bot hears of the request, because it may not be needed.
    let number = ask(&vault, &db, &shop, "NEW_TOKEN", AT);
    assert!(vault.requests.list(AT).unwrap().iter().any(|request| request.name == "NEW_TOKEN" && request.needs_value));
    assert!(told(&db, "Jarvis")[0].contains("no value is saved under this name"));
    assert_eq!(decide(&vault, &mut db, &jarvis, Verdict::Approve, number, AT).unwrap_err(), NO_VALUE);
    decide(&vault, &mut db, &jarvis, Verdict::Dismiss, number, AT).unwrap();
    assert_eq!(vault.requests.status(&db, &vault, &shop, "NEW_TOKEN", AT).unwrap(), "cancelled");
}

#[test]
fn the_persons_no_is_not_turned_into_a_yes() {
    let (_dir, history, vault) = setup();
    let (jarvis, shop) = (session(&vault, "Jarvis"), session(&vault, "Shop"));
    let desk = &vault.requests;
    let mut db = history.db().unwrap();
    ask(&vault, &db, &shop, NAME, AT);
    let shown = desk.list(AT + MAIN_MS).unwrap().pop().unwrap();
    desk.resolve(&mut db, &vault, &shown.id, Action::Cancel, None, AT + MAIN_MS).unwrap();

    let later = AT + MAIN_MS + ONCE_MS;
    let number = ask(&vault, &db, &shop, NAME, later);
    let shown = desk.list(later).unwrap().pop().expect("the person is asked at once");
    assert_eq!(decide(&vault, &mut db, &jarvis, Verdict::Approve, number, later).unwrap_err(), REFUSED);
    assert_eq!(told(&db, "Jarvis").len(), 1, "only the first request");

    // The person's yes ends that; revoking a standing grant is a no again.
    desk.resolve(&mut db, &vault, &shown.id, Action::AllowPermanently, None, later).unwrap();
    let grant = grants::list(&db, &vault).unwrap().pop().unwrap();
    desk.revoke(&mut db, &vault, &grant.id).unwrap();
    let number = ask(&vault, &db, &shop, NAME, later);
    assert_eq!(decide(&vault, &mut db, &jarvis, Verdict::Approve, number, later).unwrap_err(), REFUSED);
    let shown = desk.list(later).unwrap().pop().unwrap();
    desk.resolve(&mut db, &vault, &shown.id, Action::Save, None, later).unwrap();
    ask(&vault, &db, &shop, NAME, later + ONCE_MS);
    assert!(desk.list(later + ONCE_MS).unwrap().is_empty(), "the main bot decides first again");
}

#[test]
fn the_persons_no_also_covers_an_open_request_of_another_launch() {
    let (_dir, history, vault) = setup();
    let (jarvis, shop, other) = (session(&vault, "Jarvis"), session(&vault, "Shop"), session(&vault, "Other"));
    let token = vault.bot_session("launch-Shop-2", "Shop", Some(&id_of("Shop"))).unwrap();
    let second = vault.requests.authenticate(&token).unwrap();
    let desk = &vault.requests;
    let mut db = history.db().unwrap();
    ask(&vault, &db, &shop, NAME, AT);
    let late = AT + MAIN_MS;
    let open = ask(&vault, &db, &second, NAME, late - 1);
    let others = ask(&vault, &db, &other, NAME, late - 1);
    let can_approve = |number: i64| {
        let listed = vault.inbox("jarvis-id", None, late).unwrap().0;
        listed.iter().find(|item| item["id"] == json!(number)).unwrap()["can_approve"].clone()
    };
    assert_eq!(can_approve(open), json!(true));

    let shown = desk.list(late).unwrap();
    assert_eq!(shown.len(), 1, "the main bot still has its time for the other two");
    desk.resolve(&mut db, &vault, &shown[0].id, Action::Cancel, None, late).unwrap();

    let shown = desk.list(late).unwrap();
    assert_eq!(shown.len(), 1, "the person is asked about the second launch at once");
    assert_eq!(number(&shown[0].id), Some(open));
    assert_eq!(can_approve(open), json!(false));
    assert_eq!(decide(&vault, &mut db, &jarvis, Verdict::Approve, open, late).unwrap_err(), REFUSED);
    assert_eq!(desk.status(&db, &vault, &second, NAME, late).unwrap(), "pending");
    assert!(audits(&db, "inbox_approve").is_empty());

    // The no was for Shop only.
    assert_eq!(can_approve(others), json!(true));
    decide(&vault, &mut db, &jarvis, Verdict::Approve, others, late).unwrap();

    // After the person's yes to Shop the main bot may decide again.
    desk.resolve(&mut db, &vault, &shown[0].id, Action::Save, None, late).unwrap();
    let again = ask(&vault, &db, &shop, NAME, late + ONCE_MS);
    decide(&vault, &mut db, &jarvis, Verdict::Approve, again, late + ONCE_MS).unwrap();
}

#[test]
fn a_revoked_grant_leaves_no_request_of_any_launch_to_the_main_bot() {
    let (_dir, history, vault) = setup();
    let (jarvis, shop) = (session(&vault, "Jarvis"), session(&vault, "Shop"));
    let desk = &vault.requests;
    let mut db = history.db().unwrap();
    let open = ask(&vault, &db, &shop, NAME, AT);
    let tx = db.transaction().unwrap();
    let entry = super::super::saved(&tx, NAME).unwrap().unwrap();
    let proof = grants::create(&tx, &vault, "shop-id", "Shop", &entry).unwrap();
    tx.commit().unwrap();
    proof.commit();
    let grant = grants::list(&db, &vault).unwrap().pop().unwrap();
    desk.revoke(&mut db, &vault, &grant.id).unwrap();

    assert_eq!(decide(&vault, &mut db, &jarvis, Verdict::Approve, open, AT).unwrap_err(), GONE);
    let again = ask(&vault, &db, &shop, NAME, AT);
    assert_eq!(decide(&vault, &mut db, &jarvis, Verdict::Approve, again, AT).unwrap_err(), REFUSED);
}

#[test]
fn a_failed_escalation_changes_nothing_and_can_be_repeated() {
    let (_dir, history, vault) = setup();
    let (jarvis, shop) = (session(&vault, "Jarvis"), session(&vault, "Shop"));
    let desk = &vault.requests;
    let mut db = history.db().unwrap();
    let number = ask(&vault, &db, &shop, NAME, AT);
    db.execute_batch(
        "CREATE TEMP TRIGGER no_audit BEFORE INSERT ON bot_history WHEN NEW.code='inbox_escalate'
         BEGIN SELECT RAISE(ABORT,'fixture'); END;",
    ).unwrap();
    assert!(decide(&vault, &mut db, &jarvis, Verdict::Escalate, number, AT).is_err());
    assert!(desk.list(AT).unwrap().is_empty(), "the main bot still has its time");
    assert_eq!(vault.inbox("jarvis-id", None, AT).unwrap().0[0]["with_person"], json!(false));

    db.execute_batch("DROP TRIGGER no_audit;").unwrap();
    decide(&vault, &mut db, &jarvis, Verdict::Escalate, number, AT).unwrap();
    assert_eq!(audits(&db, "inbox_escalate").len(), 1);
    assert_eq!(desk.list(AT).unwrap().len(), 1);
}

#[test]
fn a_proposal_is_saved_without_access_and_never_shows_its_value() {
    let (_dir, history, vault) = setup();
    let (jarvis, shop) = (session(&vault, "Jarvis"), session(&vault, "Shop"));
    let desk = &vault.requests;
    let mut db = history.db().unwrap();
    let propose = |db: &Connection, name: &str| {
        let proposal = Some(Proposal::seal(VALUE).unwrap());
        assert_eq!(desk.submit(db, &vault, &shop, name, "Value from your chat", "Save only", proposal, true, AT).unwrap(), "pending");
        newest(&vault, &shop, name)
    };
    let number = propose(&db, "PORTAL_KEY");
    let note = told(&db, "Jarvis").pop().unwrap();
    assert!(note.contains("PORTAL_KEY") && note.contains("vault_proposal") && !note.contains(VALUE));
    let listed = vault.inbox("jarvis-id", None, AT).unwrap().1;
    assert_eq!(listed.len(), 1);
    assert!(!json!(listed).to_string().contains(VALUE));
    // It has less time than an access request, so that the person has most of a proposal's 15 minutes.
    const { assert!(MAIN_PROPOSAL_MS * 2 < PROPOSAL_MS) };
    assert!(desk.list(AT + MAIN_PROPOSAL_MS - 1).unwrap().is_empty());
    assert_eq!(desk.list(AT + MAIN_PROPOSAL_MS).unwrap().len(), 1);

    assert!(decide(&vault, &mut db, &jarvis, Verdict::Approve, number, AT).unwrap_err().contains(PROPOSAL), "the kind must fit");
    let done = desk.review(&mut db, &vault, &jarvis, Verdict::Approve, PROPOSAL, number, None, AT).unwrap();
    assert!(!done.to_string().contains(VALUE));
    assert_eq!(desk.status(&db, &vault, &shop, "PORTAL_KEY", AT).unwrap(), "saved");
    assert!(desk.take(&mut db, &vault, &shop, &["PORTAL_KEY".into()], AT).is_err());
    assert!(told(&db, "Shop")[0].contains("without granting access"));

    let number = propose(&db, "OTHER_KEY");
    desk.review(&mut db, &vault, &jarvis, Verdict::Dismiss, PROPOSAL, number, None, AT).unwrap();
    assert_eq!(db.query_row("SELECT count(*) FROM vault_secrets WHERE name='OTHER_KEY'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
}

#[test]
fn a_payment_card_purchase_is_never_the_main_bots_to_decide() {
    const CARD_NAME: &str = "COMPANY_VISA";
    const CARD_VALUE: &str = r#"{"number":"4242424242424242","exp_month":12,"exp_year":2045,"cvc":"739","name":"Ada Example"}"#;
    let (_dir, history, vault) = setup();
    let (jarvis, shop) = (session(&vault, "Jarvis"), session(&vault, "Shop"));
    let desk = &vault.requests;
    let mut db = history.db().unwrap();
    let tx = db.transaction().unwrap();
    let (row, sealed) = vault.create_kind(&tx, Kind::Card, CARD_NAME, CARD_VALUE.into()).unwrap();
    let entry = super::super::version(&tx, &row.id, row.revision).unwrap();
    let grant = grants::create(&tx, &vault, "shop-id", "Shop", &entry).unwrap();
    tx.commit().unwrap();
    sealed.commit();
    grant.commit();
    db.execute("UPDATE bots SET noted_launch='shop-own' WHERE id='shop-id'", []).unwrap();
    db.execute(
        "INSERT INTO journal (launch_key,core_id,agent,address,created_ms,kind,state,text,at_ms)
         VALUES ('shop-own','test-core','Shop','fixture',1,'task','sent','fixture',1)",
        [],
    ).unwrap();

    // An access request for a card is not even put before anybody.
    assert_eq!(desk.submit(&db, &vault, &shop, CARD_NAME, "Visa", "Buy", None, true, AT).unwrap(), "unavailable");

    drop(db);
    let order = Order::reported("Shop", "129.90", "PLN", "Two books").unwrap()
        .seen(0, "tab-1", "https://shop.example", vec!["https://pay.example".into()]);
    vault.purchase(&history, "shop-id", "shop-own", CARD_NAME, &order).unwrap();
    let mut db = history.db().unwrap();
    let at = crate::history::now();
    let shown = desk.list(at).unwrap();
    assert_eq!(shown.len(), 1, "the person is asked at once");
    assert!(told(&db, "Jarvis").is_empty());
    let (requests, proposals) = vault.inbox("jarvis-id", None, at).unwrap();
    assert!(requests.is_empty() && proposals.is_empty());

    let number = number(&shown[0].id).unwrap();
    for verdict in [Verdict::Approve, Verdict::Dismiss, Verdict::Escalate] {
        for kind in [ACCESS, PROPOSAL] {
            assert_eq!(desk.review(&mut db, &vault, &jarvis, verdict, kind, number, None, at).unwrap_err(), CARD);
        }
    }
    // Neither does the desk itself take the main bot's word for a purchase.
    let main = bots::main_bot(&db).unwrap().unwrap();
    let by = ByMain { main: &main, reason: None };
    for action in [Action::ApprovePurchase, Action::AllowRepeated, Action::AllowPermanently, Action::Cancel] {
        assert!(desk.resolve_by(&mut db, &vault, &shown[0].id, action, None, at, Some(&by)).is_err());
    }
    assert_eq!(desk.list(at).unwrap().len(), 1, "it still waits for the person");
}

#[test]
fn without_a_main_bot_that_hears_of_problems_the_person_is_asked_at_once() {
    for change in ["sleeping", "initiative", "none"] {
        let (_dir, history, vault) = setup();
        let db = history.db().unwrap();
        match change {
            "sleeping" => {
                let main = bots::main_bot(&db).unwrap().unwrap();
                set_sleeping(&db, &main, true, AT).unwrap();
            }
            "initiative" => { db.execute("UPDATE bots SET takes_initiative=0 WHERE main=1", []).unwrap(); }
            _ => { db.execute("UPDATE bots SET main=0", []).unwrap(); }
        }
        ask(&vault, &db, &session(&vault, "Shop"), NAME, AT);
        assert_eq!(vault.requests.list(AT).unwrap().len(), 1, "{change}");
        assert!(told(&db, "Jarvis").is_empty(), "{change}");
    }
}
