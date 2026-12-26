use super::*;

const KEY: &str = "fixture_4f9aQ7zLm2Xw8Rt1";
const OTHER: &str = "keyid_77aB31cD90eF22";

fn seen(value: Value) -> Seen {
    Seen::read(&value)
}

fn took(step: Step) -> Option<String> {
    match step {
        Step::Take(value) => Some(value),
        _ => None,
    }
}

fn refused(step: Step) -> &'static str {
    match step {
        Step::Refuse(why) => why,
        _ => "",
    }
}

#[test]
fn only_one_clear_key_is_taken() {
    let one = seen(json!({"copied": [], "fresh": [KEY, "Copied!", "sk-...abcd", "https://example.com/a1b2c3d4"], "target": null}));
    assert_eq!(took(one.decide(true, &[])).as_deref(), Some(KEY));
    let clipboard = seen(json!({"copied": [format!("{KEY}\n")], "fresh": [KEY], "target": null}));
    assert_eq!(took(clipboard.decide(true, &[])).as_deref(), Some(KEY));
    let two = seen(json!({"copied": [], "fresh": [KEY, OTHER], "target": null}));
    assert_eq!(refused(two.decide(true, &[])), AMBIGUOUS);
    let differs = seen(json!({"copied": [KEY], "fresh": [OTHER], "target": null}));
    assert_eq!(refused(differs.decide(true, &[])), AMBIGUOUS);
    let mut hide = Vec::new();
    two.to_hide(&mut hide);
    assert_eq!(hide, [KEY, OTHER], "a refused key is hidden too");
}

#[test]
fn a_named_element_must_be_the_only_one_and_hold_a_key() {
    let target = |count: u64, text: &str| seen(json!({"copied": [], "fresh": [], "target": {"count": count, "text": text, "pieces": []}}));
    assert_eq!(took(target(1, KEY).decide(false, &[])).as_deref(), Some(KEY));
    for text in ["Create new key", "short", "", "sk-abcdef...wxyz", "••••••••••••••••", "line one\nline two"] {
        assert_eq!(refused(target(1, text).decide(false, &[])), NOT_A_KEY, "{text}");
    }
    assert_eq!(refused(target(2, KEY).decide(false, &[])), MANY);
    assert_eq!(refused(target(0, "").decide(false, &[])), NOT_FOUND);
    // What the element held before the press is not the new key.
    assert!(target(1, KEY).decide(true, &[KEY.to_owned()]) == Step::Wait);
    let split = seen(json!({"copied": [], "fresh": [], "target": {"count": 1, "text": KEY, "pieces": ["fixture_", "4f9aQ7zLm2Xw8Rt1"]}}));
    let mut hide = Vec::new();
    split.to_hide(&mut hide);
    assert_eq!(hide, [KEY, "fixture_", "4f9aQ7zLm2Xw8Rt1"], "a key drawn in parts is hidden in parts");
}

#[test]
fn a_capture_runs_alone_and_a_late_key_is_hidden() {
    let gate = Gate::default();
    let call = gate.enter("a").unwrap();
    assert_eq!(gate.begin("a").err().unwrap(), IN_FLIGHT);
    drop(call);
    let capturing = gate.begin("a").unwrap();
    assert_eq!(gate.enter("a").err().unwrap(), BUSY);
    assert!(gate.enter("b").is_ok(), "another bot's browser is not held");
    drop(capturing);
    assert!(gate.enter("a").is_ok());
    let line = json!({"id": 1, "result": {"content": [{"type": "text", "text": format!("- code [ref=e12]: {KEY}, done")}]}});
    let hidden = String::from_utf8(hide_keys(serde_json::to_vec(&line).unwrap())).unwrap();
    assert!(!hidden.contains(KEY) && hidden.contains("- code [ref=e12]: ••••, done"), "{hidden}");
}
