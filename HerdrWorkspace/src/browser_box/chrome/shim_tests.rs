use super::DISCONNECTED;
use super::shim::{Action, Reply, Shim};
use serde_json::{Value, json};

const PRODUCT: &str = "Chrome/131.0.0.0";

fn calls(actions: &[Action]) -> Vec<(u64, String, Value)> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Extension {
                token,
                method,
                params,
            } => Some((*token, method.clone(), params.clone())),
            _ => None,
        })
        .collect()
}

fn to_client(actions: &[Action]) -> Vec<Value> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Client(v) => Some(v.clone()),
            _ => None,
        })
        .collect()
}

fn ok(shim: &mut Shim, token: u64, value: Value) -> Vec<Action> {
    shim.from_extension(Reply::Result {
        token,
        value: Ok(value),
    })
}

fn event(shim: &mut Shim, value: Value) -> Vec<Action> {
    shim.from_extension(Reply::Event(value))
}

fn tab_info(tab: u64) -> Value {
    json!({"targetId": format!("T{tab}"), "url": format!("https://example.com/{tab}"), "title": format!("Tab {tab}")})
}

/// A shim with auto-attach on and these group tabs attached.
fn attached(tabs: &[u64]) -> Shim {
    let mut shim = Shim::new(PRODUCT);
    let out = shim.from_client(json!({"id":1,"method":"Target.setAutoAttach","params":{"autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true}}));
    let (token, method, _) = calls(&out).remove(0);
    assert_eq!(method, "listTabs");
    let list: Vec<Value> = tabs
        .iter()
        .map(|t| json!({"tabId":t,"targetId":format!("T{t}"),"url":"","title":"","attached":false}))
        .collect();
    let mut out = ok(&mut shim, token, Value::Array(list));
    if tabs.is_empty() {
        return shim;
    }
    for (token, _, params) in calls(&out.clone()) {
        let tab = params["tabId"].as_u64().unwrap();
        out = ok(&mut shim, token, tab_info(tab));
    }
    assert_eq!(
        to_client(&out).last().unwrap(),
        &json!({"id":1,"result":{}})
    );
    shim
}

#[test]
fn get_version_is_answered_locally() {
    let mut shim = Shim::new(PRODUCT);
    let out = shim.from_client(json!({"id":1,"method":"Browser.getVersion"}));
    assert!(calls(&out).is_empty());
    let answer = &to_client(&out)[0];
    assert_eq!(answer["id"], 1);
    assert_eq!(answer["result"]["protocolVersion"], "1.3");
    assert_eq!(answer["result"]["product"], PRODUCT);
    assert!(answer.get("sessionId").is_none());
}

#[test]
fn auto_attach_attaches_every_group_tab() {
    let mut shim = Shim::new(PRODUCT);
    let out = shim.from_client(json!({"id":4,"method":"Target.setAutoAttach","params":{"autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true}}));
    assert!(
        to_client(&out).is_empty(),
        "answered only after the attaches"
    );
    let list = calls(&out);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].1, "listTabs");

    let out = ok(
        &mut shim,
        list[0].0,
        json!([
            {"tabId":1,"targetId":"T1","url":"https://a","title":"A","attached":false},
            {"tabId":2,"targetId":"T2","url":"https://b","title":"B","attached":false}
        ]),
    );
    let attaches = calls(&out);
    assert_eq!(attaches.len(), 2);
    assert!(attaches.iter().all(|(_, m, _)| m == "attach"));
    assert_eq!(attaches[0].2, json!({"tabId":1}));
    assert_eq!(attaches[1].2, json!({"tabId":2}));
    assert!(to_client(&out).is_empty());

    let first = ok(&mut shim, attaches[0].0, tab_info(1));
    let first = to_client(&first);
    assert_eq!(first.len(), 1, "the client is still waiting for tab 2");
    assert_eq!(first[0]["method"], "Target.attachedToTarget");
    assert_eq!(first[0]["params"]["sessionId"], "tab-1");
    assert_eq!(first[0]["params"]["waitingForDebugger"], false);
    assert_eq!(first[0]["params"]["targetInfo"]["type"], "page");
    assert_eq!(first[0]["params"]["targetInfo"]["targetId"], "T1");
    assert_eq!(first[0]["params"]["targetInfo"]["attached"], true);
    assert!(first[0].get("sessionId").is_none());

    let second = to_client(&ok(&mut shim, attaches[1].0, tab_info(2)));
    assert_eq!(second.len(), 2);
    assert_eq!(second[0]["method"], "Target.attachedToTarget");
    assert_eq!(second[0]["params"]["sessionId"], "tab-2");
    assert_eq!(second[1], json!({"id":4,"result":{}}));
}

#[test]
fn auto_attach_with_no_group_tabs_answers_at_once() {
    let mut shim = Shim::new(PRODUCT);
    let out = shim
        .from_client(json!({"id":1,"method":"Target.setAutoAttach","params":{"autoAttach":true}}));
    let out = ok(&mut shim, calls(&out)[0].0, json!([]));
    assert_eq!(to_client(&out), vec![json!({"id":1,"result":{}})]);
}

#[test]
fn session_command_goes_to_its_tab() {
    let mut shim = attached(&[1]);
    let out = shim.from_client(json!({"id":7,"sessionId":"tab-1","method":"Page.navigate","params":{"url":"https://example.com"}}));
    assert!(to_client(&out).is_empty());
    let call = calls(&out).remove(0);
    assert_eq!(call.1, "cdp");
    assert_eq!(
        call.2,
        json!({"tabId":1,"method":"Page.navigate","params":{"url":"https://example.com"}})
    );
    let out = ok(&mut shim, call.0, json!({"frameId":"F"}));
    assert_eq!(
        to_client(&out),
        vec![json!({"id":7,"sessionId":"tab-1","result":{"frameId":"F"}})]
    );
}

#[test]
fn unknown_session_is_refused_and_never_forwarded() {
    let mut shim = attached(&[1]);
    for session in ["tab-5", "tab-x", "C9"] {
        let out = shim.from_client(
            json!({"id":3,"sessionId":session,"method":"Runtime.evaluate","params":{}}),
        );
        assert!(
            calls(&out).is_empty(),
            "{session} must not reach the extension"
        );
        let answer = &to_client(&out)[0];
        assert_eq!(answer["id"], 3);
        assert_eq!(answer["sessionId"], session);
        assert!(answer["error"]["message"].is_string());
    }
}

#[test]
fn child_session_is_routed_to_its_tab() {
    let mut shim = attached(&[1]);
    let out = event(
        &mut shim,
        json!({"event":"cdp","tabId":1,"method":"Target.attachedToTarget","params":{"sessionId":"C1","targetInfo":{"targetId":"F1","type":"iframe"},"waitingForDebugger":true}}),
    );
    assert_eq!(
        to_client(&out),
        vec![
            json!({"method":"Target.attachedToTarget","params":{"sessionId":"C1","targetInfo":{"targetId":"F1","type":"iframe"},"waitingForDebugger":true},"sessionId":"tab-1"})
        ]
    );

    let out = shim.from_client(json!({"id":8,"sessionId":"C1","method":"Runtime.enable"}));
    let call = calls(&out).remove(0);
    assert_eq!(call.1, "cdp");
    assert_eq!(
        call.2,
        json!({"tabId":1,"sessionId":"C1","method":"Runtime.enable","params":{}})
    );
    let out = ok(&mut shim, call.0, json!({}));
    assert_eq!(
        to_client(&out),
        vec![json!({"id":8,"sessionId":"C1","result":{}})]
    );

    let out = event(
        &mut shim,
        json!({"event":"cdp","tabId":1,"sessionId":"C1","method":"Runtime.executionContextCreated","params":{"context":{"id":3}}}),
    );
    assert_eq!(
        to_client(&out),
        vec![
            json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":3}},"sessionId":"C1"})
        ]
    );

    event(
        &mut shim,
        json!({"event":"cdp","tabId":1,"method":"Target.detachedFromTarget","params":{"sessionId":"C1"}}),
    );
    let out = shim.from_client(json!({"id":9,"sessionId":"C1","method":"Runtime.enable"}));
    assert!(calls(&out).is_empty(), "a detached child session is gone");
}

#[test]
fn events_of_tabs_the_shim_did_not_attach_are_dropped() {
    let mut shim = attached(&[1]);
    let out = event(
        &mut shim,
        json!({"event":"cdp","tabId":5,"method":"Page.loadEventFired","params":{}}),
    );
    assert!(out.is_empty());
    let out = event(
        &mut shim,
        json!({"event":"cdp","tabId":1,"sessionId":"C7","method":"Page.loadEventFired","params":{}}),
    );
    assert!(out.is_empty(), "a child session the shim never saw attach");
    let out = event(
        &mut shim,
        json!({"event":"cdp","tabId":1,"method":"Page.loadEventFired","params":{"timestamp":1}}),
    );
    assert_eq!(
        to_client(&out),
        vec![json!({"method":"Page.loadEventFired","params":{"timestamp":1},"sessionId":"tab-1"})]
    );
}

#[test]
fn create_target_opens_a_group_tab() {
    let mut shim = attached(&[]);
    let out = shim.from_client(
        json!({"id":11,"method":"Target.createTarget","params":{"url":"about:blank"}}),
    );
    let call = calls(&out).remove(0);
    assert_eq!(call.1, "createTab");
    assert_eq!(call.2, json!({"url":"about:blank"}));
    let out = ok(&mut shim, call.0, json!({"tabId":3}));
    let call = calls(&out).remove(0);
    assert_eq!(call.1, "attach");
    assert_eq!(call.2, json!({"tabId":3}));
    let out = to_client(&ok(&mut shim, call.0, tab_info(3)));
    assert_eq!(out.len(), 2);
    assert_eq!(out[0]["method"], "Target.attachedToTarget");
    assert_eq!(out[0]["params"]["sessionId"], "tab-3");
    assert_eq!(out[0]["params"]["targetInfo"]["type"], "page");
    assert_eq!(out[1], json!({"id":11,"result":{"targetId":"T3"}}));
}

#[test]
fn create_target_racing_its_tab_added_attaches_once() {
    let mut shim = attached(&[]);
    let out = shim
        .from_client(json!({"id":11,"method":"Target.createTarget","params":{"url":"https://x"}}));
    let create = calls(&out).remove(0);
    // The extension groups the new tab and reports it before answering createTab.
    let out = event(
        &mut shim,
        json!({"event":"tabAdded","tabId":3,"url":"https://x","title":""}),
    );
    let attach = calls(&out).remove(0);
    let out = ok(&mut shim, create.0, json!({"tabId":3}));
    assert!(calls(&out).is_empty(), "already attaching");
    let out = to_client(&ok(&mut shim, attach.0, tab_info(3)));
    assert_eq!(out.len(), 2);
    assert_eq!(out[0]["params"]["sessionId"], "tab-3");
    assert_eq!(out[1], json!({"id":11,"result":{"targetId":"T3"}}));
}

#[test]
fn close_target_closes_and_reports() {
    let mut shim = attached(&[1, 2]);
    let out =
        shim.from_client(json!({"id":12,"method":"Target.closeTarget","params":{"targetId":"T2"}}));
    let call = calls(&out).remove(0);
    assert_eq!(call.1, "closeTab");
    assert_eq!(call.2, json!({"tabId":2}));
    let out = to_client(&ok(&mut shim, call.0, json!(true)));
    assert_eq!(
        out,
        vec![
            json!({"method":"Target.detachedFromTarget","params":{"sessionId":"tab-2","targetId":"T2"}}),
            json!({"method":"Target.targetDestroyed","params":{"targetId":"T2"}}),
            json!({"id":12,"result":{"success":true}}),
        ]
    );
    // The extension's own tabRemoved afterwards is not reported twice.
    assert!(event(&mut shim, json!({"event":"tabRemoved","tabId":2})).is_empty());
    let out = shim.from_client(json!({"id":13,"sessionId":"tab-2","method":"Page.reload"}));
    assert!(calls(&out).is_empty());
}

#[test]
fn close_target_of_an_unknown_target_is_refused() {
    let mut shim = attached(&[1]);
    let out = shim
        .from_client(json!({"id":12,"method":"Target.closeTarget","params":{"targetId":"BANK"}}));
    assert!(calls(&out).is_empty());
    assert!(to_client(&out)[0]["error"]["message"].is_string());
}

#[test]
fn popup_joins_as_a_new_page() {
    let mut shim = attached(&[1]);
    let out = event(
        &mut shim,
        json!({"event":"tabAdded","tabId":3,"url":"https://popup","title":"P"}),
    );
    let call = calls(&out).remove(0);
    assert_eq!(call.1, "attach");
    assert_eq!(call.2, json!({"tabId":3}));
    let out = to_client(&ok(&mut shim, call.0, tab_info(3)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["method"], "Target.attachedToTarget");
    assert_eq!(out[0]["params"]["sessionId"], "tab-3");
    assert_eq!(out[0]["params"]["waitingForDebugger"], false);
}

#[test]
fn tab_added_before_auto_attach_is_not_attached() {
    let mut shim = Shim::new(PRODUCT);
    let out = shim
        .from_client(json!({"id":1,"method":"Target.setAutoAttach","params":{"autoAttach":false}}));
    assert_eq!(out, vec![Action::Client(json!({"id":1,"result":{}}))]);
    assert!(event(&mut shim, json!({"event":"tabAdded","tabId":3})).is_empty());
}

#[test]
fn detach_event_becomes_detached_from_target() {
    for gone in [
        json!({"event":"detached","tabId":1,"reason":"left_group"}),
        json!({"event":"tabRemoved","tabId":1}),
    ] {
        let mut shim = attached(&[1, 2]);
        event(
            &mut shim,
            json!({"event":"cdp","tabId":1,"method":"Target.attachedToTarget","params":{"sessionId":"C1","targetInfo":{"targetId":"F1","type":"iframe"}}}),
        );
        let out = to_client(&event(&mut shim, gone));
        assert_eq!(
            out,
            vec![
                json!({"method":"Target.detachedFromTarget","params":{"sessionId":"tab-1","targetId":"T1"}}),
                json!({"method":"Target.targetDestroyed","params":{"targetId":"T1"}}),
            ]
        );
        for session in ["tab-1", "C1"] {
            let out = shim.from_client(json!({"id":5,"sessionId":session,"method":"Page.reload"}));
            assert!(calls(&out).is_empty(), "{session} is gone");
        }
        assert!(
            event(
                &mut shim,
                json!({"event":"cdp","tabId":1,"method":"Page.loadEventFired","params":{}})
            )
            .is_empty()
        );
        let out = shim.from_client(json!({"id":6,"sessionId":"tab-2","method":"Page.reload"}));
        assert_eq!(calls(&out)[0].2["tabId"], 2);
    }
}

#[test]
fn browser_close_is_refused() {
    let mut shim = attached(&[1]);
    for method in [
        "Browser.close",
        "Browser.crash",
        "Target.createBrowserContext",
        "Target.disposeBrowserContext",
        "Storage.clearCookies",
    ] {
        let out = shim.from_client(json!({"id":2,"method":method,"params":{}}));
        assert!(calls(&out).is_empty(), "{method}");
        assert_eq!(
            to_client(&out),
            vec![
                json!({"id":2,"error":{"code":-32601,"message":format!("{method} is not available in Konrad's Chrome")}})
            ]
        );
    }
}

#[test]
fn download_behavior_is_answered_locally() {
    let mut shim = Shim::new(PRODUCT);
    let out = shim.from_client(json!({"id":3,"method":"Browser.setDownloadBehavior","params":{"behavior":"allowAndName","downloadPath":"/tmp"}}));
    assert_eq!(out.len(), 1);
    assert_eq!(to_client(&out), vec![json!({"id":3,"result":{}})]);
}

#[test]
fn other_browser_methods_are_answered_locally() {
    let mut shim = Shim::new(PRODUCT);
    let cases = [
        (
            "Browser.getWindowForTarget",
            json!({"windowId":1,"bounds":{"windowState":"normal"}}),
        ),
        ("Browser.setWindowBounds", json!({})),
        ("Browser.grantPermissions", json!({})),
        ("Browser.resetPermissions", json!({})),
        ("Target.setDiscoverTargets", json!({})),
        ("Target.getBrowserContexts", json!({"browserContextIds":[]})),
    ];
    for (method, result) in cases {
        let out = shim.from_client(json!({"id":1,"method":method,"params":{}}));
        assert_eq!(
            to_client(&out),
            vec![json!({"id":1,"result":result})],
            "{method}"
        );
        assert!(calls(&out).is_empty());
    }
    let out = shim.from_client(json!({"id":2,"method":"Target.getTargetInfo"}));
    assert_eq!(
        to_client(&out)[0]["result"]["targetInfo"]["type"],
        "browser"
    );
}

#[test]
fn attach_to_target_answers_the_existing_session() {
    let mut shim = attached(&[1]);
    let out = shim.from_client(
        json!({"id":2,"method":"Target.attachToTarget","params":{"targetId":"T1","flatten":true}}),
    );
    assert_eq!(
        to_client(&out),
        vec![json!({"id":2,"result":{"sessionId":"tab-1"}})]
    );
    let out = shim
        .from_client(json!({"id":3,"method":"Target.attachToTarget","params":{"targetId":"BANK"}}));
    assert!(calls(&out).is_empty());
    assert!(to_client(&out)[0]["error"].is_object());
}

#[test]
fn extension_error_reaches_the_client_as_cdp_error() {
    let mut shim = attached(&[1]);
    let out = shim.from_client(
        json!({"id":7,"sessionId":"tab-1","method":"Page.navigate","params":{"url":"x"}}),
    );
    let token = calls(&out)[0].0;
    let out = shim.from_extension(Reply::Result {
        token,
        value: Err("Cannot navigate to invalid URL".into()),
    });
    assert_eq!(
        to_client(&out),
        vec![
            json!({"id":7,"sessionId":"tab-1","error":{"code":-32000,"message":"Cannot navigate to invalid URL"}})
        ]
    );
}

#[test]
fn extension_drop_fails_pending_and_closes_client() {
    let mut shim = attached(&[1]);
    let out = shim.from_client(
        json!({"id":9,"sessionId":"tab-1","method":"Page.navigate","params":{"url":"x"}}),
    );
    let token = calls(&out)[0].0;
    let out = shim.from_client(
        json!({"id":10,"method":"Target.createTarget","params":{"url":"about:blank"}}),
    );
    let create = calls(&out)[0].0;

    let out = event(&mut shim, json!({"event":"gone"}));
    let answers = to_client(&out);
    assert_eq!(answers.len(), 2);
    assert!(answers.contains(
        &json!({"id":9,"sessionId":"tab-1","error":{"code":-32000,"message":DISCONNECTED}})
    ));
    assert!(answers.contains(&json!({"id":10,"error":{"code":-32000,"message":DISCONNECTED}})));
    assert!(matches!(out.last(), Some(Action::Notify(what, _)) if what == "close"));

    // Late answers from the dropped socket are ignored, and nothing is left attached.
    assert!(ok(&mut shim, token, json!({})).is_empty());
    assert!(ok(&mut shim, create, json!({"tabId":4})).is_empty());
    let out = shim.from_client(json!({"id":11,"sessionId":"tab-1","method":"Page.reload"}));
    assert!(calls(&out).is_empty());
}
