use super::*;
use serde_json::json;

const NUMBER: &str = "4242424242424242";

fn card() -> CardValues {
    CardValues { number: "4111222233334444".into(), exp_month: 3, exp_year: 2029, cvc: Some("739".into()), name: "Ada Example".into() }
}

fn marker(tab: &str) -> Marker {
    Marker { entry: "entry-1".into(), revision: 2, tab: tab.into() }
}

fn armed() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    arm(dir.path(), "ana", marker("tab-1"), card(), vec!["loader-1".into()]).unwrap();
    dir
}

#[test]
fn every_way_a_page_writes_the_card_is_masked() {
    let dir = armed();
    let mask = |text: &str| mask_text(dir.path(), "ana", text);
    for text in [
        "4111222233334444", "4111 2222 3333 4444", "4111-2222-3333-4444", "4111\u{a0}2222\u{a0}3333\u{a0}4444",
        "33334444", "334444", "739", "03/29", "03/2029", "3/29", "03 / 29", "0329", "032029", "2029-03",
        "Ada Example", "ADA EXAMPLE",
    ] {
        assert_eq!(mask(&format!("- textbox [ref=e4]: \"{text}\"")), "- textbox [ref=e4]: \"••••\"", "{text}");
    }
    assert_eq!(mask("- textbox: \"2222\""), "- textbox: \"••••\"", "one field of a number split over four");
    for text in ["Visa ending in 4444", "Total 1739.00 PLN", "[ref=e739]", "1.739", "Order 20261228", "page 12 of 29"] {
        assert_eq!(mask(text), text);
    }
}

#[test]
fn an_answer_is_masked_but_keeps_its_id_and_picture() {
    let dir = armed();
    let line = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":739,"result":{"content":[
        {"type":"text","text":"cvc 739, card 4111 2222 3333 4444"}, {"type":"image","data":"4111222233334444"}],
        "structured":{"pan":4111222233334444u64}}})).unwrap();
    let Redacted::Masked(masked) = redact(dir.path(), "ana", &line) else { panic!("not masked") };
    let out: Value = serde_json::from_slice(&masked).unwrap();
    assert_eq!(out["id"], 739);
    assert_eq!(out["result"]["content"][0]["text"], "cvc ••••, card ••••");
    assert_eq!(out["result"]["content"][1]["data"], "4111222233334444");
    assert_eq!(out["result"]["structured"]["pan"], MASK);
    assert_eq!(redact(dir.path(), "ana", b"4111222233334444 not json"), Redacted::Unreadable);
    assert_eq!(redact(dir.path(), "eva", b"not json"), Redacted::Clean, "another bot has no card");
}

#[test]
fn tools_come_back_when_the_page_is_left_and_logs_when_the_tab_closes() {
    let dir = armed();
    let refused = |tool: &str, to_file: bool| refusal(dir.path(), "ana", tool, to_file);
    assert_eq!(refused("browser_take_screenshot", false), Some(FILLED));
    assert_eq!(refused("browser_evaluate", false), Some(FILLED));
    assert_eq!(refused("browser_snapshot", true), Some(FILLED));
    assert_eq!(refused("browser_snapshot", false), None);
    assert_eq!(refused("browser_network_requests", false), Some(LOGS));
    // Still the same document, or one that could not be read: nothing is given back.
    settle(dir.path(), "ana", &[("tab-1".into(), Some(vec!["loader-1".into()]))]);
    settle(dir.path(), "ana", &[("tab-1".into(), None)]);
    assert_eq!(refused("browser_evaluate", false), Some(FILLED));
    settle(dir.path(), "ana", &[("tab-1".into(), Some(vec!["loader-2".into()]))]);
    assert_eq!(refused("browser_take_screenshot", false), None);
    assert_eq!(refused("browser_console_messages", false), Some(LOGS));
    settle(dir.path(), "ana", &[("tab-2".into(), Some(vec!["loader-3".into()]))]);
    assert_eq!(refused("browser_console_messages", false), None);
    assert!(!active(dir.path(), "ana") && !marker_file(dir.path(), "ana").exists());
    assert_eq!(mask_text(dir.path(), "ana", "4111222233334444 expires 03/29"), "•••• expires 03/29");
}

#[test]
fn a_restart_keeps_the_tools_shut_until_vault_gives_the_card_again() {
    let dir = armed();
    let written = fs::read_to_string(marker_file(dir.path(), "ana")).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&written).unwrap(), json!([{"entry":"entry-1","revision":2,"tab":"tab-1"}]));
    let restart = || drop(GUARDS.lock().unwrap().remove(&marker_file(dir.path(), "ana")));
    restart();
    assert_eq!(refusal(dir.path(), "ana", "browser_snapshot", false), Some(LOCKED));
    assert_eq!(mask_text(dir.path(), "ana", "anything"), LOCKED);
    assert_eq!(unopened(dir.path(), "ana"), [marker("tab-1")]);
    reopen(dir.path(), "ana", &marker("tab-1"), card());
    assert_eq!(refusal(dir.path(), "ana", "browser_snapshot", false), None);
    assert_eq!(refusal(dir.path(), "ana", "browser_evaluate", false), Some(FILLED));
    assert_eq!(mask_text(dir.path(), "ana", "4111222233334444"), MASK);
    // A marker that cannot be read is a card nobody can hide, even after settle() runs.
    fs::write(marker_file(dir.path(), "ana"), "{").unwrap();
    restart();
    settle(dir.path(), "ana", &[("tab-1".into(), Some(vec![]))]);
    assert_eq!(refusal(dir.path(), "ana", "browser_snapshot", false), Some(LOCKED));
    assert!(matches!(redact(dir.path(), "ana", br#"{"id":1,"result":{"text":"hi"}}"#), Redacted::Unreadable));
}

#[test]
fn nothing_is_armed_when_the_marker_cannot_be_written() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(DIR), "in the way").unwrap();
    assert!(arm(dir.path(), "ana", marker("tab-1"), card(), Vec::new()).is_err());
}

#[test]
fn code_run_by_the_bot_counts_until_the_page_loads_again() {
    let dir = tempfile::tempdir().unwrap();
    let had = |loader: &str| had_code(dir.path(), "ana", &[loader.to_owned()], None);
    assert!(!had("a") && !any_code(dir.path(), "ana"));
    note_code(dir.path(), "ana", Some(vec!["a".into(), "frame".into()])).unwrap();
    assert!(had("a") && had("frame") && !had("b") && any_code(dir.path(), "ana"));
    note_code(dir.path(), "ana", None).unwrap();
    assert!(had("b"), "code ran in a page nobody could name");
    assert!(had("c"), "unknown stays set when all open loaders were not supplied");
    assert!(had_code(dir.path(), "ana", &["b".into()], Some(&["b".into(), "other".into()])));
    assert!(had("b") && had("other") && !had("reloaded"), "all open tabs stay tainted until reloaded");
}

#[test]
fn the_number_is_found_only_by_its_own_digits() {
    assert_eq!(mask_number("4242 4242 4242 4242", NUMBER), MASK);
    assert_eq!(mask_number("+48 600 123 987", NUMBER), "+48 600 123 987");
    assert_eq!(mask_token("123 and 123.50 and a123", "123"), "•••• and 123.50 and a123");
}
