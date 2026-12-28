use super::*;
use std::sync::Mutex;

/// A shop page with the card form in a payment iframe that has its own session.
struct Fake {
    looks: Vec<(&'static str, Value)>,
    calls: Mutex<Vec<(String, String, Value)>>,
    refuse: Option<&'static str>,
}

impl Page for Fake {
    async fn tabs(&self) -> Result<Vec<TabSessions>, String> {
        Ok(vec![TabSessions { session: "top".into(), target_id: "tab-1".into(), frames: vec!["pay".into()] }])
    }

    async fn call(&self, session: &str, method: &'static str, params: Value) -> Result<Value, String> {
        self.calls.lock().unwrap().push((session.into(), method.into(), params.clone()));
        Ok(match method {
            "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": session, "loaderId": format!("{session}-loader")}}}),
            "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
            "Runtime.callFunctionOn" => {
                let call = &params["arguments"][0]["value"];
                let value = match call["op"].as_str().unwrap() {
                    "look" => self.looks.iter().find(|(at, _)| *at == session).unwrap().1.clone(),
                    op => json!(self.refuse != Some(op)),
                };
                json!({"result": {"value": value}})
            }
            _ => json!({}),
        })
    }
}

fn field(name: &str) -> Value {
    json!({"field": name, "select": false, "long_year": false, "slash": true, "parts": [0]})
}

fn seen(origin: &str, fields: Vec<Value>) -> Value {
    json!({"origin": origin, "secure": origin.starts_with("https:"), "shown": true, "opener": false, "fields": fields, "unclear": []})
}

fn shop(frame: &str) -> Fake {
    let fields = vec![field("number"), field("exp"), field("cvc")];
    Fake { looks: vec![("top", seen("https://shop.example", vec![])), ("pay", seen(frame, fields))], calls: Mutex::default(), refuse: None }
}

fn card() -> CardValues {
    CardValues { number: "4242424242424242".into(), exp_month: 3, exp_year: 2029, cvc: Some("739".into()), name: "Ada Example".into() }
}

#[tokio::test]
async fn a_form_in_a_payment_iframe_is_read_and_filled_without_an_echo() {
    let page = shop("https://pay.example");
    let form = open_form(&page, None, &Map::new()).await.unwrap();
    assert_eq!((form.origin.as_str(), form.frame_origins()), ("https://shop.example", vec!["https://pay.example".to_string()]));
    let filled = fill(&page, &form, &card()).await.unwrap();
    let text = Value::Array(filled).to_string();
    assert!(text.contains("number") && text.contains("https://pay.example") && !text.contains("4242") && !text.contains("739"));
    let typed: Vec<Value> = page.calls.lock().unwrap().iter().filter(|c| c.1 == "Input.insertText").map(|c| c.2["text"].clone()).collect();
    assert_eq!(typed, ["4242424242424242", "03/29", "739"]);
}

#[tokio::test]
async fn a_field_that_loses_focus_gets_nothing_and_the_form_is_emptied() {
    let page = Fake { refuse: Some("focus"), ..shop("https://pay.example") };
    let form = open_form(&page, None, &Map::new()).await.unwrap();
    let why = fill(&page, &form, &card()).await.unwrap_err();
    assert!(why.contains("emptied") && !why.contains("4242"), "{why}");
    let calls = page.calls.lock().unwrap();
    assert!(!calls.iter().any(|c| c.1 == "Input.insertText"));
    assert!(calls.iter().any(|c| c.2["arguments"][0]["value"]["op"] == "clear"));
}

#[tokio::test]
async fn an_insecure_or_unclear_form_is_refused() {
    assert!(open_form(&shop("http://pay.example"), None, &Map::new()).await.is_err());
    let mut twice = shop("https://pay.example");
    twice.looks[0].1 = seen("https://shop.example", vec![field("number")]);
    assert!(open_form(&twice, None, &Map::new()).await.err().unwrap().contains("More than one visible field"));
    assert!(open_form(&shop("https://pay.example"), Some(3), &Map::new()).await.is_err());
}

#[test]
fn an_old_box_is_refused() {
    assert_eq!(super::super::card_fill_label("1\n"), Ok(()));
    for old in ["", "<no value>", "0"] {
        assert_eq!(super::super::card_fill_label(old), Err(OLD_IMAGE.to_string()));
    }
}
