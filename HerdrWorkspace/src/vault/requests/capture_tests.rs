use super::*;
use crate::bots::testing::{id_of, journal};

const NAME: &str = "FIXTURE_API_KEY";
const VALUE: &str = "fixture_4f9aQ7zLm2Xw8Rt1";
const HOST: &str = "keys.example.com";

fn staged(vault: &Vault, history: &History, data: &Path) -> String {
    let order = vault.capture_order(history, &id_of("Operator"), Some("Writer"), NAME).unwrap();
    vault.capture_waits(data, &order, HOST, "Reports key", "Reads\nreports", VALUE).unwrap();
    let cards = vault.requests.list(now()).unwrap();
    assert_eq!(cards.len(), 1);
    cards[0].id.clone()
}

fn session(vault: &Vault, bot: &str) -> super::super::Session {
    let id = id_of(bot);
    vault.requests.authenticate(&vault.bot_session(&format!("launch-{bot}"), bot, Some(&id)).unwrap()).unwrap()
}

fn wakes(history: &History) -> Vec<(String, String)> {
    let db = history.db().unwrap();
    let mut rows = db.prepare(
        "SELECT o.bot,o.text FROM bot_outbox o JOIN vault_wakes v ON v.outbox=o.id ORDER BY o.id",
    ).unwrap();
    rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
}

#[test]
fn one_approval_saves_the_key_and_lets_exactly_one_bot_use_it() {
    for (action, permanent) in [(Action::AllowPermanently, true), (Action::AllowRepeated, false)] {
        let (dir, history) = journal(&["Operator", "Writer", "Other"]);
        let vault = Vault::fixture();
        let (writer, operator, other) = (session(&vault, "Writer"), session(&vault, "Operator"), session(&vault, "Other"));
        // The bot had already asked for this name; its card is answered by the new one.
        let id = {
            let db = history.db().unwrap();
            assert_eq!(vault.requests.request(&db, &vault, &writer, NAME, "Reports", "Read", now()).unwrap(), "pending");
            drop(db);
            staged(&vault, &history, dir.path())
        };
        let card = serde_json::to_value(vault.requests.list(now()).unwrap()).unwrap();
        assert_eq!(card[0]["bot"], "Writer");
        assert_eq!((&card[0]["needs_value"], &card[0]["proposal"]), (&false.into(), &false.into()), "installed apps show the allow choices");
        assert_eq!(card[0]["can_allow_permanently"], true);
        assert_eq!((card[0]["capture"]["made_by"].as_str(), card[0]["capture"]["host"].as_str()), (Some("Operator"), Some(HOST)));
        assert!(card[0]["description"].as_str().unwrap().starts_with("Operator made a key for Writer at keys.example.com. Save it and let Writer use it?"));
        assert!(!card.to_string().contains(VALUE));
        let mut db = history.db().unwrap();
        for bot in [&writer, &operator, &other] {
            assert!(vault.requests.take(&mut db, &vault, bot, &[NAME.into()], now()).is_err(), "nobody before the person");
        }
        assert_eq!(vault.requests.status(&db, &vault, &writer, NAME, now()).unwrap(), "pending");
        assert!(saved(&db, NAME).unwrap().is_none());
        assert!(vault.requests.resolve(&mut db, &vault, &id, Action::AcceptProposal, None, now()).is_err(), "never saved without access");
        assert!(vault.requests.resolve(&mut db, &vault, &id, Action::AllowRepeated, Some("other".into()), now()).is_err());
        vault.requests.resolve(&mut db, &vault, &id, action, None, now()).unwrap();
        assert!(vault.requests.list(now()).unwrap().is_empty());
        assert_eq!(vault.requests.status(&db, &vault, &writer, NAME, now()).unwrap(), "approved");
        assert_eq!(vault.requests.take(&mut db, &vault, &writer, &[NAME.into()], now()).unwrap(), [(NAME.into(), VALUE.into())]);
        for bot in [&operator, &other] {
            assert!(vault.requests.take(&mut db, &vault, bot, &[NAME.into()], now()).is_err());
        }
        assert_eq!(grants::list(&db, &vault).unwrap().len(), usize::from(permanent));
        if !permanent {
            assert!(vault.requests.take(&mut db, &vault, &writer, &[NAME.into()], now() + REUSABLE_MS + 1).is_err());
        }
        drop(db);
        let told = wakes(&history);
        assert_eq!(told.iter().map(|(bot, _)| bot.clone()).collect::<Vec<_>>(), [id_of("Writer"), id_of("Operator")]);
        assert!(told[0].1.contains("approved") && told[1].1.contains("no access"), "{told:?}");
        assert!(told.iter().all(|(_, text)| !text.contains(VALUE)));
    }
}

#[test]
fn denied_and_expired_keys_are_never_saved_and_both_bots_hear_it() {
    for deny in [true, false] {
        let (dir, history) = journal(&["Operator", "Writer"]);
        let vault = Vault::fixture();
        let id = staged(&vault, &history, dir.path());
        let mut db = history.db().unwrap();
        if deny {
            vault.requests.resolve(&mut db, &vault, &id, Action::Cancel, None, now()).unwrap();
        } else {
            let late = now() + CAPTURE_MS + 1;
            assert!(vault.requests.list(late).unwrap().is_empty());
            assert!(vault.requests.resolve(&mut db, &vault, &id, Action::AllowPermanently, None, late).is_err());
            assert!(vault.requests.expire_captures(&mut db, late).unwrap());
            assert!(!vault.requests.expire_captures(&mut db, late).unwrap(), "told once");
        }
        assert!(saved(&db, NAME).unwrap().is_none());
        assert!(vault.requests.take(&mut db, &vault, &session(&vault, "Writer"), &[NAME.into()], now()).is_err());
        drop(db);
        let told = wakes(&history);
        assert_eq!(told.len(), 2);
        assert!(told.iter().all(|(_, text)| text.contains("not saved") && !text.contains(VALUE)), "{told:?}");
        assert!(told[1].1.contains("Delete the unused key at keys.example.com"));
    }
}

#[test]
fn an_existing_name_and_an_unknown_bot_are_refused_before_any_key_is_made() {
    let (dir, history) = journal(&["Operator", "Writer"]);
    let vault = Vault::fixture();
    let refused = |for_bot, name| vault.capture_order(&history, &id_of("Operator"), for_bot, name).err();
    assert!(refused(Some("Nobody"), NAME).unwrap().contains("for_bot"));
    assert!(refused(None, "not a name").unwrap().contains("environment name"));
    let id = staged(&vault, &history, dir.path());
    assert!(refused(Some("Writer"), NAME).unwrap().contains("already waits"));
    // The name is taken while the card waits: nothing is replaced and the card stays.
    vault.put_connector(&history, NAME, "existing-value".into()).unwrap();
    assert!(refused(Some("Writer"), NAME).unwrap().contains("already exists"));
    let mut db = history.db().unwrap();
    assert!(vault.requests.resolve(&mut db, &vault, &id, Action::AllowPermanently, None, now()).is_err());
    assert_eq!(vault.open(&saved(&db, NAME).unwrap().unwrap()).unwrap(), "existing-value");
    assert_eq!(vault.requests.list(now()).unwrap().len(), 1);
    assert!(grants::list(&db, &vault).unwrap().is_empty());
}

#[test]
fn a_restart_loses_the_key_and_says_so_without_writing_it_down() {
    let (dir, history) = journal(&["Operator", "Writer"]);
    let vault = Vault::fixture();
    staged(&vault, &history, dir.path());
    let note = std::fs::read_to_string(notes_file(dir.path())).unwrap();
    assert!(note.contains(HOST) && !note.contains(VALUE), "{note}");
    let restarted = Vault::fixture();
    assert!(restarted.requests.list(now()).unwrap().is_empty());
    assert!(restarted.captures_lost(&history, dir.path()).unwrap());
    assert!(!restarted.captures_lost(&history, dir.path()).unwrap(), "told once");
    let told = wakes(&history);
    assert!(told.len() == 2 && told.iter().all(|(_, text)| text.contains("SwarmHub restarted") && (text.contains("made again") || text.contains("make a new one"))), "{told:?}");
}
