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

#[test]
fn a_code_is_used_once() {
    let c = Codes::default();
    let (code, _) = c.issue(0);
    assert!(c.take(&code, 1));
    assert!(!c.take(&code, 2));
}

#[test]
fn a_code_expires_after_ten_minutes() {
    let c = Codes::default();
    let (c1, expiry) = c.issue(0);
    assert_eq!(expiry, 600_000);
    assert!(c.take(&c1, 599_999));
    let (c2, _) = c.issue(0);
    assert!(!c.take(&c2, 600_000));
}

#[test]
fn a_new_code_replaces_the_old() {
    let c = Codes::default();
    let (c1, _) = c.issue(0);
    let (c2, _) = c.issue(1);
    assert!(!c.take(&c1, 2));
    assert!(c.take(&c2, 2));
}

#[test]
fn codes_ignore_case_and_dash() {
    let c = Codes::default();
    let (code, _) = c.issue(0);
    assert_eq!(code.len(), 9);
    assert!(c.take(&code.to_lowercase().replace('-', ""), 1));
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
