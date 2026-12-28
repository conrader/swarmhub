use super::*;
use crate::{
    bots::{Settings, board::inbound::{Mode, save_mode}, testing},
    history::History,
    whatsapp_bridge::{BridgeManager, WorkerEvent, mock::MockTransportFactory},
};
use std::sync::Arc;

const OWN: &str = "own";
const OWN_JID: &str = "48111000111:3@s.whatsapp.net";
const CUSTOMER: &str = "48222000222@s.whatsapp.net";

struct Fixture {
    _dir: tempfile::TempDir,
    history: History,
    bridge: Arc<BridgeManager>,
}

/// A workspace with the bots Leon and Mia, and a number that belongs to Leon before any phone is linked.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let history = History::open_at(&dir.path().join("workspace")).unwrap();
    let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
    {
        let db = history.db().unwrap();
        for (id, name) in [("leon-id", "Leon"), ("mia-id", "Mia")] {
            db.execute(
                "INSERT INTO bots(id,name,agent_name,main,template,instructions,created_ms,updated_ms)
                 VALUES(?1,?2,?2,0,'claude','',1000,1000)",
                [id, name],
            )
            .unwrap();
        }
        account(&db, OWN);
        apply_ownership(&db, OWN, &owned_by("Leon"), 1000).unwrap();
    }
    Fixture { _dir: dir, history, bridge }
}

fn account(db: &Connection, id: &str) {
    db.execute(
        "INSERT INTO whatsapp_accounts(id,label,status,enabled,created_ms,updated_ms) VALUES(?1,?1,'pairing',1,1000,1000)",
        [id],
    )
    .unwrap();
}

fn owned_by(bot: &str) -> OwnershipChange {
    OwnershipChange { owner_bot: Some(bot.into()), ..Default::default() }
}

impl Fixture {
    fn status(&self, account: &str, status: &str, jid: Option<&str>, at_ms: i64) {
        self.bridge.handle_event(
            account,
            WorkerEvent::Status {
                status: status.into(),
                jid: jid.map(Into::into),
                phone: jid.map(|_| "+48111000111".into()),
                error: None,
            },
            at_ms,
        );
    }

    fn link(&self) {
        self.status(OWN, "connected", Some(OWN_JID), 10_000);
    }

    fn message(&self, id: &str, chat: &str, timestamp_ms: i64, history: bool) {
        self.bridge.handle_event(
            OWN,
            WorkerEvent::Message {
                id: id.into(),
                chat_jid: chat.into(),
                chat_name: None,
                is_group: false,
                sender_jid: chat.into(),
                sender_name: "Anna".into(),
                from_me: false,
                body: format!("text of {id}"),
                media_type: None,
                timestamp_ms,
                raw_json: None,
                history,
                sender_alt_jid: None,
            },
            timestamp_ms,
        );
    }

    fn approve(&self, phone: &str) {
        let body: ContactBody = serde_json::from_value(json!({ "phone": phone })).unwrap();
        save_contact(&mut self.history.db().unwrap(), OWN, None, &body, 1000).unwrap();
    }

    fn change(&self, change: OwnershipChange) {
        apply_ownership(&self.history.db().unwrap(), OWN, &change, 2000).unwrap();
    }

    fn count(&self, sql: &str) -> i64 {
        self.history.db().unwrap().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn text(&self, sql: &str) -> String {
        self.history.db().unwrap().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn events(&self) -> i64 {
        self.count("SELECT count(*) FROM trigger_events")
    }

    /// The desk's look at waiting events, `later_ms` from now.
    fn release(&self, later_ms: i64) {
        testing::at(&self.history, now() + later_ms, &Settings::default(), triggers::release_waiting);
    }
}

#[test]
fn migration_runs_again_without_changes() {
    let f = fixture();
    f.link();
    f.approve("+48 222 000 222");
    let db = f.history.db().unwrap();
    db.execute_batch("PRAGMA user_version=177;").unwrap();
    crate::history::migrate(&db, None).unwrap();
    crate::history::migrate(&db, None).unwrap();
    assert_eq!(
        db.query_row("SELECT purpose||owner_bot_id||contact_policy FROM whatsapp_accounts", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "botleon-idapproved_only"
    );
    assert_eq!(contacts(&db, OWN).unwrap().len(), 1);
    // An account of the person keeps its behaviour.
    account(&db, "personal");
    let policy = AccountPolicy::load(&db, "personal").unwrap().unwrap();
    assert_eq!((policy.purpose.as_str(), policy.contact_policy.as_str()), ("personal", "anyone"));
    let (all, chat) = policy.send_limits();
    assert_eq!((all.count, all.per(), chat.count, chat.per()), (10, "hour", 3, "hour"));
}

#[test]
fn owner_is_set_before_linking_and_gets_its_rights_with_the_link() {
    let f = fixture();
    assert_eq!(f.count("SELECT count(*) FROM whatsapp_bot_grants"), 0);
    assert_eq!(f.count("SELECT count(*) FROM triggers"), 0);
    // Waiting for a phone is no reason to clean the account up.
    assert_eq!(f.bridge.prune_stale_accounts(now() + 86_400_000, false), 0);
    assert_eq!(f.bridge.prune_stale_accounts(now() + 86_400_000, true), 0);
    f.link();
    assert_eq!(f.text("SELECT status FROM whatsapp_accounts"), "connected");
    assert_eq!(f.text("SELECT bot_name||':'||access FROM whatsapp_bot_grants"), "Leon:read_send");
    assert_eq!(f.text("SELECT owner_bot FROM triggers"), "leon-id");
    assert_eq!(f.count("SELECT daily_action_cap FROM triggers"), 500);
    // A reconnect repeats nothing and keeps what the person changed.
    f.history.db().unwrap().execute_batch("UPDATE whatsapp_bot_grants SET access='read'; UPDATE triggers SET enabled=0;").unwrap();
    f.status(OWN, "reconnecting", None, 11_000);
    f.status(OWN, "connected", Some(OWN_JID), 12_000);
    assert_eq!(f.text("SELECT access FROM whatsapp_bot_grants"), "read");
    assert_eq!(f.count("SELECT count(*) FROM triggers WHERE enabled=0"), 1);
    assert_eq!(f.count("SELECT linked_ms FROM whatsapp_accounts"), 10_000);
}

#[test]
fn a_bot_has_one_number_and_rights_move_with_it() {
    let f = fixture();
    f.link();
    let db = f.history.db().unwrap();
    account(&db, "second");
    assert_eq!(apply_ownership(&db, "second", &owned_by("leon-id"), 1).unwrap_err().0, StatusCode::CONFLICT);
    apply_ownership(&db, OWN, &owned_by("Mia"), 2).unwrap();
    drop(db);
    assert_eq!(f.text("SELECT group_concat(bot_name) FROM whatsapp_bot_grants"), "Mia");
    assert_eq!(f.text("SELECT group_concat(owner_bot) FROM triggers"), "mia-id");
}

#[test]
fn a_number_in_use_is_neither_merged_nor_taken_over() {
    let f = fixture();
    account(&f.history.db().unwrap(), "personal");
    f.status("personal", "connected", Some(OWN_JID), 9_000);
    f.link();
    assert_eq!(f.count("SELECT count(*) FROM whatsapp_accounts"), 2);
    assert_eq!(f.text("SELECT status FROM whatsapp_accounts WHERE id='own'"), RELINK_REQUIRED);
    assert!(f.text("SELECT last_error FROM whatsapp_accounts WHERE id='own'").contains("already used"));
    assert_eq!(f.count("SELECT count(*) FROM whatsapp_bot_grants"), 0);
}

#[test]
fn history_never_wakes_but_messages_missed_in_an_outage_do() {
    let f = fixture();
    f.approve("+48222000222");
    f.link();
    f.message("synced", CUSTOMER, 20_000, true);
    f.message("before-link", CUSTOMER, 9_000, false);
    assert_eq!(f.events(), 0);
    assert_eq!(f.count("SELECT count(*) FROM whatsapp_messages"), 2);
    f.status(OWN, "reconnecting", None, 30_000);
    f.status(OWN, "connected", Some(OWN_JID), 40_000);
    f.message("missed", CUSTOMER, 35_000, false);
    assert_eq!(f.events(), 1);
}

#[test]
fn unlinking_on_the_phone_keeps_everything_of_a_bots_number() {
    let f = fixture();
    f.approve("+48222000222");
    f.link();
    f.message("one", CUSTOMER, 20_000, false);
    f.status(OWN, "logged_out", None, 30_000);
    assert_eq!(f.text("SELECT status FROM whatsapp_accounts"), RELINK_REQUIRED);
    for table in ["whatsapp_messages", "whatsapp_chats", "whatsapp_account_contacts", "whatsapp_bot_grants", "triggers"] {
        assert_eq!(f.count(&format!("SELECT count(*) FROM {table}")), 1, "{table}");
    }
    assert_eq!(f.count("SELECT count(*) FROM bot_history WHERE bot='leon-id' AND kind='notice' AND unread=1"), 1);
    assert_eq!(f.bridge.prune_stale_accounts(now() + 86_400_000, true), 0);
    // Another phone is turned away, the old one comes back, and its history does not wake the bot.
    f.status(OWN, "connected", Some("48999000999@s.whatsapp.net"), 40_000);
    assert_eq!(f.text("SELECT status FROM whatsapp_accounts"), RELINK_REQUIRED);
    f.status(OWN, "connected", Some(OWN_JID), 50_000);
    assert_eq!(f.text("SELECT status FROM whatsapp_accounts"), "connected");
    f.message("while-unlinked", CUSTOMER, 45_000, false);
    assert_eq!(f.events(), 1);
    // Only deleting the account deletes it.
    f.bridge.delete_unlinked_bot_account(OWN).unwrap();
    for table in ["whatsapp_accounts", "whatsapp_messages", "whatsapp_account_contacts", "triggers"] {
        assert_eq!(f.count(&format!("SELECT count(*) FROM {table}")), 0, "{table}");
    }
}

#[test]
fn an_unknown_sender_becomes_a_request_and_wakes_only_once_approved() {
    let f = fixture();
    f.link();
    f.message("one", CUSTOMER, 20_000, false);
    f.message("two", CUSTOMER, 21_000, false);
    assert_eq!(f.events(), 0);
    assert_eq!(f.text("SELECT group_concat(status||phone||label) FROM whatsapp_account_contacts"), "request48222000222Anna");
    let db = f.history.db().unwrap();
    assert!(outbound_refusal(&db, OWN, CUSTOMER, false).unwrap().is_some());
    assert!(outbound_refusal(&db, OWN, CUSTOMER, true).unwrap().is_none());
    drop(db);
    f.approve("+48222000222");
    f.message("three", CUSTOMER, 22_000, false);
    assert_eq!(f.events(), 1);
    let mut db = f.history.db().unwrap();
    assert!(outbound_refusal(&db, OWN, CUSTOMER, false).unwrap().is_none());
    let contact = contacts(&db, OWN).unwrap().remove(0);
    let block: ContactBody = serde_json::from_value(json!({ "status": "blocked" })).unwrap();
    save_contact(&mut db, OWN, Some(&contact.id), &block, 1).unwrap();
    assert!(outbound_refusal(&db, OWN, CUSTOMER, true).unwrap().is_some());
    drop(db);
    f.message("four", CUSTOMER, 23_000, false);
    assert_eq!(f.events(), 1);
}

#[test]
fn anyone_may_wake_when_the_policy_says_so_and_nobody_when_waking_is_off() {
    let f = fixture();
    f.link();
    f.change(OwnershipChange { contact_policy: Some("anyone".into()), ..Default::default() });
    f.message("one", CUSTOMER, 20_000, false);
    assert_eq!(f.events(), 1);
    assert_eq!(f.count("SELECT count(*) FROM whatsapp_account_contacts"), 0);
    f.change(OwnershipChange { inbound_wake_enabled: Some(false), ..Default::default() });
    f.message("two", CUSTOMER, 21_000, false);
    assert_eq!(f.events(), 1);
    f.change(OwnershipChange { inbound_wake_enabled: Some(true), ..Default::default() });
    f.message("three", CUSTOMER, 22_000, false);
    assert_eq!(f.events(), 2);
}

#[test]
fn a_burst_reaches_the_owner_as_one_wake_past_the_board() {
    let f = fixture();
    f.approve("+48222000222");
    f.link();
    bots::write(&f.history, |ctx| save_mode(ctx, "test", Mode::Only)).unwrap();
    f.message("one", CUSTOMER, 20_000, false);
    f.message("two", CUSTOMER, 21_000, false);
    assert_eq!(f.events(), 2);
    assert_eq!(f.count("SELECT count(*) FROM bot_board_entries"), 0);
    assert_eq!(f.count("SELECT count(*) FROM bot_outbox WHERE bot='leon-id'"), 0, "the burst may go on");
    f.release(6_000);
    assert_eq!(f.count("SELECT count(*) FROM bot_outbox WHERE bot='leon-id'"), 1);
    let text = f.text("SELECT text FROM bot_outbox WHERE bot='leon-id'");
    assert!(text.contains("text of one") && text.contains("text of two") && text.contains(CUSTOMER), "{text}");
}

#[test]
fn bots_cannot_make_a_direct_trigger() {
    let f = fixture();
    let request = triggers::CreateTrigger {
        name: "x".into(),
        owner_bot: "Leon".into(),
        source_kind: "webhook".into(),
        config_json: json!({ "accept_sources": ["whatsapp"], "direct": true }).to_string(),
        remediation_scope: None,
        poll_interval_secs: None,
        cooldown_secs: None,
        max_consecutive_failures: None,
        daily_action_cap: None,
        webhook_secret: None,
    };
    assert!(triggers::create(&f.history.db().unwrap(), &request, 1).unwrap().unwrap_err().contains("server only"));
}

#[test]
fn active_hours_hold_a_message_until_they_start() {
    let hours: ActiveHours =
        serde_json::from_value(json!({ "start": "08:00", "end": "18:00", "days": [1, 2, 3, 4, 5] })).unwrap();
    hours.validate().unwrap();
    // 1970-01-01 was a Thursday.
    const HOUR: i64 = 3_600_000;
    assert_eq!(hours.opens_at(9 * HOUR, chrono_tz::UTC), None);
    assert_eq!(hours.opens_at(7 * HOUR, chrono_tz::UTC), Some(8 * HOUR));
    assert_eq!(hours.opens_at((24 + 19) * HOUR, chrono_tz::UTC), Some((4 * 24 + 8) * HOUR), "Friday evening to Monday");
    let night = ActiveHours { start: "22:00".into(), end: "06:00".into(), days: vec![4], timezone: None };
    assert_eq!(night.opens_at((24 + 5) * HOUR, chrono_tz::UTC), None, "Thursday's night runs into Friday");
    assert!(night.opens_at((24 + 23) * HOUR, chrono_tz::UTC).is_some());
    assert!(ActiveHours { end: "22:00".into(), ..night }.validate().is_err());
}

#[test]
fn limits_and_phone_numbers() {
    let f = fixture();
    let limits = |f: &Fixture| AccountPolicy::load(&f.history.db().unwrap(), OWN).unwrap().unwrap().send_limits();
    let (all, chat) = limits(&f);
    assert_eq!((all.count, chat.count, all.per()), (40, 10, "10 minutes"));
    f.change(OwnershipChange { rate_limit_chat_10m: Some(Some(4)), ..Default::default() });
    assert_eq!(limits(&f).1.count, 4);
    f.change(OwnershipChange { rate_limit_chat_10m: Some(None), ..Default::default() });
    assert_eq!(limits(&f).1.count, 10);
    assert_eq!(e164_digits("+48 123-456-789").unwrap(), "48123456789");
    for wrong in ["", "0048123456789", "123", "+48abc456789", "1234567890123456"] {
        assert!(e164_digits(wrong).is_err(), "{wrong}");
    }
    assert_eq!(Identity::of(["12:3@lid", "48@s.whatsapp.net", "x@g.us"]), Identity { phone: Some("48".into()), lid: Some("12".into()) });
}

#[test]
fn a_pairing_code_is_shown_until_it_ends() {
    let f = fixture();
    let code = |code: Option<&str>, error: Option<&str>| WorkerEvent::PairingCode {
        code: code.map(Into::into),
        phone: Some("48111000111".into()),
        error: error.map(Into::into),
    };
    f.bridge.handle_event(OWN, code(Some("ABCD1234"), None), 1_000);
    assert_eq!(f.bridge.current_pairing_code(OWN, 2_000).unwrap().code, "ABCD1234");
    assert!(f.bridge.current_pairing_code(OWN, 1_000 + crate::whatsapp_bridge::PAIRING_CODE_TTL_MS).is_none());
    f.bridge.handle_event(OWN, code(None, Some("rate-overlimit")), 3_000);
    assert!(f.bridge.current_pairing_code(OWN, 3_000).is_none());
    assert_eq!(f.text("SELECT last_error FROM whatsapp_accounts"), "rate-overlimit");
    f.link();
    assert!(f.bridge.live_state(OWN).unwrap().pairing_code.is_none());
}
