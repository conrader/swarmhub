use super::{Mode, mode, pairing::*, set_mode};
use crate::bots::testing::journal;
use sha2::{Digest, Sha256};

fn sha(t: &str) -> String {
    Sha256::digest(t.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn mode_defaults_to_box_and_is_per_bot() {
    let (_s, h) = journal(&["ana"]);
    let db = h.db().unwrap();
    assert_eq!(mode(&db, "a").unwrap(), Mode::Box);
    set_mode(&db, "a", Mode::Chrome).unwrap();
    assert_eq!(mode(&db, "a").unwrap(), Mode::Chrome);
    assert_eq!(mode(&db, "b").unwrap(), Mode::Box);
    db.execute(
        "UPDATE bot_state SET value='tv' WHERE key='browser_mode:a'",
        [],
    )
    .unwrap();
    assert_eq!(mode(&db, "a").unwrap(), Mode::Box);
}

#[test]
fn mode_is_not_in_settings() {
    let (s, h) = journal(&["ana"]);
    let db = h.db().unwrap();
    let read = || -> Option<String> {
        db.query_row(
            "SELECT value FROM bot_state WHERE key='settings'",
            [],
            |r| r.get(0),
        )
        .ok()
    };
    assert_eq!(read(), None);
    set_mode(&db, "ana-id", Mode::Chrome).unwrap();
    assert_eq!(read(), None);
    assert!(!s.path().join("browser-box.json").exists());
    assert!(!s.path().join("workspace").join("browser-box.json").exists());
}

fn scope(revision: i64) -> Scope {
    Scope {
        bot: "ana".into(),
        holder_revision: (None, revision),
        mode: Mode::Chrome,
        pairing_revision: 0,
    }
}

#[test]
fn a_code_is_used_once_and_is_scoped_to_its_server() {
    let c = Codes::default();
    let (code, _) = c.issue(0, scope(1));
    assert_eq!(code.len(), 64);
    assert!(Codes::default().take(&code, 1, &scope(1)).is_none());
    let (receipt, _) = c.take(&code, 1, &scope(1)).unwrap();
    assert!(c.take(&code, 2, &scope(1)).is_none());
    assert_eq!(c.finish(&receipt, 2, &scope(1), || ()), Some(()));
    assert_eq!(c.finish(&receipt, 2, &scope(1), || ()), None);
}

#[test]
fn a_code_expires_after_two_minutes_even_after_chrome_confirms() {
    let c = Codes::default();
    let (code, expiry) = c.issue(0, scope(1));
    assert_eq!(expiry, 120_000);
    let (receipt, _) = c.take(&code, expiry - 1, &scope(1)).unwrap();
    assert_eq!(c.finish(&receipt, expiry, &scope(1), || ()), None);
    let (code, expiry) = c.issue(0, scope(1));
    assert!(c.take(&code, expiry, &scope(1)).is_none());
}

#[test]
fn replacement_and_holder_revision_invalidate_a_waiting_approval() {
    let c = Codes::default();
    let (first, _) = c.issue(0, scope(1));
    let (receipt, _) = c.take(&first, 1, &scope(1)).unwrap();
    let (second, _) = c.issue(2, scope(1));
    assert_eq!(c.finish(&receipt, 3, &scope(1), || ()), None);
    let (receipt, _) = c.take(&second, 3, &scope(1)).unwrap();
    assert_eq!(c.finish(&receipt, 4, &scope(2), || ()), None);
}

#[test]
fn a_token_is_stored_only_as_its_hash() {
    let (_s, h) = journal(&["ana"]);
    let db = h.db().unwrap();
    let t = pair(&db, "Mac", "ana").unwrap();
    assert_eq!(t.len(), 64);
    let raw: String = db
        .query_row(
            "SELECT value FROM bot_state WHERE key='browser_chrome_pairing'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(raw.contains(&sha(&t)));
    assert!(!raw.contains(&t));
    let p = check(&db, &t).unwrap().unwrap();
    assert_eq!((p.mac.as_str(), p.bot.as_str()), ("Mac", "ana"));
}

#[test]
fn pairing_again_revokes_the_old_token() {
    let (_s, h) = journal(&["ana"]);
    let db = h.db().unwrap();
    let t1 = pair(&db, "Mac", "ana").unwrap();
    let t2 = pair(&db, "Mac", "ana").unwrap();
    assert_eq!(check(&db, &t1).unwrap(), None);
    assert!(check(&db, &t2).unwrap().is_some());
}

#[test]
fn unpair_revokes() {
    let (_s, h) = journal(&["ana"]);
    let db = h.db().unwrap();
    let t = pair(&db, "Mac", "ana").unwrap();
    unpair(&db).unwrap();
    assert_eq!(check(&db, &t).unwrap(), None);
    assert_eq!(paired(&db).unwrap(), None);
}
