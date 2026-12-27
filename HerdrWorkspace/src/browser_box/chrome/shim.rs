//! The CDP shim: makes the extension's per-tab `chrome.debugger` sessions look like a whole browser to
//! Playwright's `connectOverCDP`. A pure state machine; the endpoint on `cdp.sock` (`endpoint`) does the IO.
//!
//! Ported from the Playwright MCP Bridge relay, `CDPRelayServer` in `src/extension/cdpRelay.ts` of
//! https://github.com/microsoft/playwright-mcp (commit d142f13d8011bb8b11bc90e8d468688a5ee11964; now
//! `packages/playwright/src/mcp/extension/cdpRelay.ts` in https://github.com/microsoft/playwright).
//! Copyright (c) Microsoft Corporation. Licensed under the Apache License, Version 2.0
//! (http://www.apache.org/licenses/LICENSE-2.0). Ported: the locally answered `Browser.getVersion`,
//! `Browser.setDownloadBehavior` and `Target.getTargetInfo`; `Target.setAutoAttach` as attach plus a synthetic
//! `Target.attachedToTarget` with `waitingForDebugger:false`; the page session id that lives only between
//! the shim and the client (stripped before forwarding, put back on events); child session ids passed
//! through. Changed: many tabs (the group's) instead of one, `createTarget`/`closeTarget` and tab events,
//! unknown browser-level methods refused instead of forwarded, no session or event ever forwarded for a
//! tab the shim did not attach, and a method policy on sessions that fails closed: only the domains in
//! `SESSION_DOMAINS` are forwarded, minus the profile-wide `Network` cookie and cache calls
//! (`NETWORK_DENIED`) and `Page.setDownloadBehavior` (`SESSION_DENIED`); of `Target` only `setAutoAttach`,
//! detaching the tab's own child sessions and a local `getTargetInfo`; of `Browser` only the window calls,
//! answered locally. Only iframes and dedicated or shared workers become child sessions.
//!
//! The allow list was checked against every CDP method playwright-core 1.66.0-alpha-2026-11-18 (the version
//! `@playwright/mcp` 0.0.86 pins) sends on a Chromium page or worker session: Page, Runtime, DOM, CSS,
//! Network, Fetch, Emulation, Input, Log, Security, Debugger, Inspector, IO, Profiler, HeapProfiler, plus
//! the Target and Browser subsets above. Nothing had to be added beyond the reviewed list. Known gaps:
//! `context.clearCache()` does not work (`Network.clearBrowserCache` is refused), nor do `context.cookies()`,
//! `addCookies()` and `clearCookies()` (browser-level `Storage.*` is refused), and `Browser.setDockTile`
//! (Playwright's app mode only) is refused. The end-to-end run (`e2e_tests`: Playwright MCP 0.0.86 navigating
//! and snapshotting in headless Chromium 159 through this shim and the extension's code) had nothing refused;
//! on the tab's session it sent only Page, Runtime, Log, Network, `Target.setAutoAttach` and
//! `Target.getTargetInfo` (no `IO.*`, no `Page.setDownloadBehavior`).
//!
//! `Browser.getVersion` answers the user agent the extension's first message named (`userAgent`), or "".

use super::DISCONNECTED;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};

/// What the extension answered or sent.
pub(crate) enum Reply {
    /// The answer to `Action::Extension` with this token.
    Result {
        token: u64,
        value: Result<Value, String>,
    },
    /// An event from `Link::events`.
    Event(Value),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Action {
    /// A CDP message for the client.
    Client(Value),
    /// A `Link::call`; its answer comes back as `Reply::Result { token }`.
    Extension {
        token: u64,
        method: String,
        params: Value,
    },
    /// Something for the endpoint itself: `"close"` closes the client.
    Notify(String, Value),
}

/// CDP's "method not found".
const NOT_AVAILABLE: i64 = -32601;
/// CDP's generic server error, used for the extension's errors.
const SERVER_ERROR: i64 = -32000;
const INVALID_PARAMS: i64 = -32602;

/// A client request the shim has not answered yet.
struct Request {
    id: Value,
    session: Option<String>,
}

/// What an extension call is for.
enum Call {
    /// A session command; its answer goes straight back.
    Forward(u64),
    /// `listTabs` for `Target.setAutoAttach`.
    List(u64),
    /// `createTab` for `Target.createTarget`.
    Create(u64),
    /// `closeTab` for `Target.closeTarget`.
    Close(u64, u64),
    /// `attach` of a tab, and everyone waiting for it.
    Attach(u64, Vec<AttachFor>),
    /// A call whose answer nobody needs.
    Ignore,
}

#[derive(Clone, Copy)]
enum AttachFor {
    /// One of the tabs `Target.setAutoAttach` waits for.
    AutoAttach(u64),
    /// `Target.createTarget` answers with the new tab's target id.
    Create(u64),
    /// A tab that joined the group (popup, dragged in).
    Added,
}

struct Tab {
    target_id: String,
    url: String,
    title: String,
    browser_context_id: String,
}

/// A child session (an iframe or a worker of a group tab).
struct Child {
    tab: u64,
    target_info: Value,
}

/// Child targets offered to the client. Never a page, a service worker (it outlives the tab and sees the
/// whole origin) or anything else.
const CHILD_TYPES: [&str; 3] = ["iframe", "worker", "shared_worker"];

/// Domains a page or worker session may use. Everything else on a session is refused (fails closed), except
/// the `Target` and `Browser` subsets in `session_command`.
const SESSION_DOMAINS: [&str; 24] = [
    "Page",
    "Runtime",
    "DOM",
    "CSS",
    "Network",
    "Fetch",
    "Emulation",
    "Input",
    "Log",
    "Accessibility",
    "Overlay",
    "Performance",
    "Security",
    "Debugger",
    "Console",
    "Inspector",
    "IO",
    "Profiler",
    "HeapProfiler",
    "DOMSnapshot",
    "Animation",
    "Audits",
    "Media",
    "Preload",
];

/// `Network` methods that reach the whole profile (any site's cookies, the shared cache).
const NETWORK_DENIED: [&str; 8] = [
    "Network.getCookies",
    "Network.setCookie",
    "Network.setCookies",
    "Network.deleteCookies",
    "Network.setCookieControls",
    "Network.clearBrowserCookies",
    "Network.clearBrowserCache",
    "Network.getAllCookies",
];

/// Session methods refused although their domain is allowed: downloads stay where Konrad set them. The
/// extension refuses the same (`SESSION_DENIED` in deny.js).
const SESSION_DENIED: [&str; 1] = ["Page.setDownloadBehavior"];

/// Every attached tab reports a browser context; Playwright's `CRBrowser` asserts one. A tab whose attach did
/// not name one gets this, which Playwright files under its default context.
const DEFAULT_CONTEXT: &str = "swarmhub-chrome";

pub(crate) struct Shim {
    product: String,
    user_agent: String,
    auto_attach: bool,
    /// Attached tabs, by tab id. Only these are ever named to the extension or the client.
    tabs: BTreeMap<u64, Tab>,
    /// Child sessions (iframes, workers), by Chrome's session id.
    children: HashMap<String, Child>,
    /// Tabs with an `attach` in flight, and its token.
    attaching: HashMap<u64, u64>,
    calls: HashMap<u64, Call>,
    requests: BTreeMap<u64, Request>,
    /// `Target.setAutoAttach` requests and how many attaches they still wait for.
    waiting: HashMap<u64, usize>,
    next_token: u64,
    next_request: u64,
}

fn session_of(tab: u64) -> String {
    format!("tab-{tab}")
}

fn error(code: i64, message: &str) -> Value {
    json!({"code":code,"message":message})
}

impl Shim {
    pub(crate) fn new(product: &str) -> Self {
        Shim {
            product: product.to_owned(),
            user_agent: String::new(),
            auto_attach: false,
            tabs: BTreeMap::new(),
            children: HashMap::new(),
            attaching: HashMap::new(),
            calls: HashMap::new(),
            requests: BTreeMap::new(),
            waiting: HashMap::new(),
            next_token: 0,
            next_request: 0,
        }
    }

    /// The user agent `Browser.getVersion` answers.
    pub(crate) fn with_user_agent(mut self, user_agent: &str) -> Self {
        user_agent.clone_into(&mut self.user_agent);
        self
    }

    /// A CDP message from the client (Playwright).
    pub(crate) fn from_client(&mut self, message: Value) -> Vec<Action> {
        let mut out = Vec::new();
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let session = message
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            if !id.is_null() {
                out.push(answer(
                    &id,
                    session.as_deref(),
                    Err(error(-32600, "Invalid request")),
                ));
            }
            return out;
        };
        match session {
            Some(session) => self.session_command(id, session, method, params, &mut out),
            None => self.browser_command(id, method, params, &mut out),
        }
        out
    }

    /// An answer or event from the extension.
    pub(crate) fn from_extension(&mut self, reply: Reply) -> Vec<Action> {
        let mut out = Vec::new();
        match reply {
            Reply::Result { token, value } => self.result(token, value, &mut out),
            Reply::Event(event) => self.event(event, &mut out),
        }
        out
    }

    fn session_command(
        &mut self,
        id: Value,
        session: String,
        method: &str,
        params: Value,
        out: &mut Vec<Action>,
    ) {
        // The page session id lives only between the shim and the client; child ids are Chrome's own.
        let target = if let Some(tab) = session
            .strip_prefix("tab-")
            .and_then(|n| n.parse::<u64>().ok())
            .filter(|tab| session_of(*tab) == session && self.tabs.contains_key(tab))
        {
            Some((tab, None))
        } else {
            self.children
                .get(&session)
                .map(|child| (child.tab, Some(session.clone())))
        };
        let Some((tab, child)) = target else {
            out.push(answer(
                &id,
                Some(&session),
                Err(error(SERVER_ERROR, "Session with given id not found.")),
            ));
            return;
        };
        // The shim is the gate: nothing that reaches past this tab goes to Chrome, whatever the extension does.
        let local = match method {
            "Target.setAutoAttach" => None,
            "Target.detachFromTarget"
                if params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .and_then(|c| self.children.get(c))
                    .is_some_and(|c| c.tab == tab) =>
            {
                None
            }
            "Target.getTargetInfo" if params.get("targetId").is_none() => {
                let info = match &child {
                    Some(child) => self.children[child].target_info.clone(),
                    None => self.target_info(tab),
                };
                Some(json!({"targetInfo": info}))
            }
            "Browser.getWindowForTarget" => {
                Some(json!({"windowId":1,"bounds":{"windowState":"normal"}}))
            }
            "Browser.getWindowBounds" => Some(json!({"bounds":{"windowState":"normal"}})),
            "Browser.setWindowBounds" => Some(json!({})),
            _ if NETWORK_DENIED.contains(&method) || SESSION_DENIED.contains(&method) => {
                return refuse(&id, Some(&session), method, out);
            }
            // Fails closed: a domain is forwarded only when it is on the allow list.
            _ if method.split_once('.').is_some_and(|(domain, name)| {
                !name.is_empty() && SESSION_DOMAINS.contains(&domain)
            }) =>
            {
                None
            }
            _ => return refuse(&id, Some(&session), method, out),
        };
        if let Some(result) = local {
            out.push(answer(&id, Some(&session), Ok(result)));
            return;
        }
        let mut call = Map::new();
        call.insert("tabId".into(), tab.into());
        if let Some(child) = child {
            call.insert("sessionId".into(), child.into());
        }
        call.insert("method".into(), method.into());
        call.insert("params".into(), params);
        let request = self.request(id, Some(session));
        self.call(Call::Forward(request), "cdp", Value::Object(call), out);
    }

    fn browser_command(&mut self, id: Value, method: &str, params: Value, out: &mut Vec<Action>) {
        let local = match method {
            "Browser.getVersion" => json!({
                "protocolVersion": "1.3",
                "product": self.product,
                "revision": "",
                "userAgent": self.user_agent,
                "jsVersion": "",
            }),
            // Downloads stay in the Mac's Downloads folder.
            "Browser.setDownloadBehavior"
            | "Browser.setWindowBounds"
            | "Browser.grantPermissions"
            | "Browser.resetPermissions"
            | "Target.setDiscoverTargets" => json!({}),
            "Browser.getWindowForTarget" => {
                json!({"windowId":1,"bounds":{"windowState":"normal"}})
            }
            "Browser.getWindowBounds" => json!({"bounds":{"windowState":"normal"}}),
            "Target.getBrowserContexts" => json!({"browserContextIds":[]}),
            "Target.getTargetInfo" => {
                let tab = params
                    .get("targetId")
                    .and_then(Value::as_str)
                    .and_then(|t| self.tab_by_target(t));
                match tab {
                    Some(tab) => json!({"targetInfo": self.target_info(tab)}),
                    None => json!({"targetInfo": {
                        "targetId": "browser", "type": "browser", "title": "", "url": "",
                        "attached": true, "canAccessOpener": false,
                    }}),
                }
            }
            "Target.attachToTarget" => {
                match params
                    .get("targetId")
                    .and_then(Value::as_str)
                    .and_then(|t| self.tab_by_target(t))
                {
                    Some(tab) => json!({"sessionId": session_of(tab)}),
                    None => {
                        out.push(answer(
                            &id,
                            None,
                            Err(error(INVALID_PARAMS, "No target with given id found")),
                        ));
                        return;
                    }
                }
            }
            "Target.setAutoAttach" => {
                self.auto_attach = params
                    .get("autoAttach")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if !self.auto_attach {
                    out.push(answer(&id, None, Ok(json!({}))));
                    return;
                }
                let request = self.request(id, None);
                self.call(Call::List(request), "listTabs", json!({}), out);
                return;
            }
            "Target.createTarget" => {
                let url = params
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|u| !u.is_empty())
                    .unwrap_or("about:blank")
                    .to_owned();
                let request = self.request(id, None);
                self.call(Call::Create(request), "createTab", json!({"url":url}), out);
                return;
            }
            "Target.closeTarget" => {
                match params
                    .get("targetId")
                    .and_then(Value::as_str)
                    .and_then(|t| self.tab_by_target(t))
                {
                    Some(tab) => {
                        let request = self.request(id, None);
                        self.call(
                            Call::Close(request, tab),
                            "closeTab",
                            json!({"tabId":tab}),
                            out,
                        );
                    }
                    None => out.push(answer(
                        &id,
                        None,
                        Err(error(INVALID_PARAMS, "No target with given id found")),
                    )),
                }
                return;
            }
            _ => return refuse(&id, None, method, out),
        };
        out.push(answer(&id, None, Ok(local)));
    }

    fn result(&mut self, token: u64, value: Result<Value, String>, out: &mut Vec<Action>) {
        // A token the shim no longer knows belongs to a socket that dropped (`gone`): ignore it.
        let Some(call) = self.calls.remove(&token) else {
            return;
        };
        match call {
            Call::Forward(request) => {
                let value = value.map_err(|e| error(SERVER_ERROR, &e));
                self.finish(request, value, out);
            }
            Call::List(request) => {
                let tabs: Vec<u64> = match value {
                    Ok(list) => list
                        .as_array()
                        .map(|tabs| {
                            tabs.iter()
                                .filter_map(|t| t.get("tabId").and_then(Value::as_u64))
                                .collect()
                        })
                        .unwrap_or_default(),
                    Err(e) => {
                        self.finish(request, Err(error(SERVER_ERROR, &e)), out);
                        return;
                    }
                };
                let mut count = 0;
                for tab in tabs {
                    if self.tabs.contains_key(&tab) {
                        continue;
                    }
                    self.attach(tab, AttachFor::AutoAttach(request), out);
                    count += 1;
                }
                if count == 0 {
                    self.finish(request, Ok(json!({})), out);
                } else {
                    self.waiting.insert(request, count);
                }
            }
            Call::Create(request) => {
                let tab = match value {
                    Ok(v) => v
                        .get("tabId")
                        .and_then(Value::as_u64)
                        .or_else(|| v.as_u64()),
                    Err(e) => {
                        self.finish(request, Err(error(SERVER_ERROR, &e)), out);
                        return;
                    }
                };
                let Some(tab) = tab else {
                    self.finish(
                        request,
                        Err(error(SERVER_ERROR, "Chrome did not name the new tab")),
                        out,
                    );
                    return;
                };
                if let Some(target_id) = self.tabs.get(&tab).map(|t| t.target_id.clone()) {
                    // Its tabAdded got there first and it is attached already.
                    self.finish(request, Ok(json!({"targetId":target_id})), out);
                } else {
                    // When its tabAdded's attach is in flight, that one answers.
                    self.attach(tab, AttachFor::Create(request), out);
                }
            }
            Call::Close(request, tab) => match value {
                Ok(_) => {
                    self.forget(tab, out);
                    self.finish(request, Ok(json!({"success":true})), out);
                }
                Err(e) => self.finish(request, Err(error(SERVER_ERROR, &e)), out),
            },
            Call::Ignore => {}
            Call::Attach(tab, purposes) => {
                // A tab that left the group (or closed) while its attach was in flight is cancelled.
                let current = self.attaching.get(&tab) == Some(&token);
                if current {
                    self.attaching.remove(&tab);
                }
                let attached = match value {
                    Ok(_) if !current => {
                        if !self.tabs.contains_key(&tab) && !self.attaching.contains_key(&tab) {
                            self.call(Call::Ignore, "detach", json!({"tabId":tab}), out);
                        }
                        Err("The tab left the SwarmHub group before it could be used.".to_owned())
                    }
                    Ok(info) => {
                        let text = |key: &str| {
                            info.get(key)
                                .and_then(Value::as_str)
                                .filter(|v| !v.is_empty())
                                .map(str::to_owned)
                        };
                        let target_id = text("targetId").unwrap_or_else(|| session_of(tab));
                        self.tabs.insert(
                            tab,
                            Tab {
                                target_id: target_id.clone(),
                                url: text("url").unwrap_or_default(),
                                title: text("title").unwrap_or_default(),
                                browser_context_id: text("browserContextId")
                                    .unwrap_or_else(|| DEFAULT_CONTEXT.to_owned()),
                            },
                        );
                        out.push(Action::Client(json!({
                            "method": "Target.attachedToTarget",
                            "params": {
                                "sessionId": session_of(tab),
                                "targetInfo": self.target_info(tab),
                                "waitingForDebugger": false,
                            },
                        })));
                        Ok(target_id)
                    }
                    Err(e) => Err(e),
                };
                for purpose in purposes {
                    match purpose {
                        AttachFor::AutoAttach(request) => {
                            // A tab that cannot be attached is left out; the others still count.
                            let left = self.waiting.get_mut(&request).map(|n| {
                                *n -= 1;
                                *n
                            });
                            if left == Some(0) {
                                self.waiting.remove(&request);
                                self.finish(request, Ok(json!({})), out);
                            }
                        }
                        AttachFor::Create(request) => {
                            let value = attached
                                .clone()
                                .map(|target_id| json!({"targetId":target_id}))
                                .map_err(|e| error(SERVER_ERROR, &e));
                            self.finish(request, value, out);
                        }
                        AttachFor::Added => {}
                    }
                }
            }
        }
    }

    fn event(&mut self, event: Value, out: &mut Vec<Action>) {
        let tab = event.get("tabId").and_then(Value::as_u64);
        match event.get("event").and_then(Value::as_str) {
            Some("cdp") => {
                let Some(tab) = tab.filter(|tab| self.tabs.contains_key(tab)) else {
                    return;
                };
                let Some(method) = event.get("method").and_then(Value::as_str) else {
                    return;
                };
                let params = event.get("params").cloned().unwrap_or_else(|| json!({}));
                let from = event.get("sessionId").and_then(Value::as_str);
                let session = match from {
                    None => session_of(tab),
                    Some(child) if self.children.get(child).is_some_and(|c| c.tab == tab) => {
                        child.to_owned()
                    }
                    // A child session of another tab, or one the shim never saw attach.
                    Some(_) => return,
                };
                let child = params.get("sessionId").and_then(Value::as_str);
                match (method, child) {
                    ("Target.attachedToTarget", Some(child)) => {
                        let info = params.get("targetInfo").cloned().unwrap_or(Value::Null);
                        let kind = info.get("type").and_then(Value::as_str).unwrap_or("");
                        if !CHILD_TYPES.contains(&kind) {
                            // Not offered to the client: let it go (and run, if it waits for the debugger).
                            let mut call = Map::new();
                            call.insert("tabId".into(), tab.into());
                            if let Some(from) = from {
                                call.insert("sessionId".into(), from.into());
                            }
                            call.insert("method".into(), "Target.detachFromTarget".into());
                            call.insert("params".into(), json!({"sessionId": child}));
                            self.call(Call::Ignore, "cdp", Value::Object(call), out);
                            return;
                        }
                        self.children.insert(
                            child.to_owned(),
                            Child {
                                tab,
                                target_info: info,
                            },
                        );
                    }
                    ("Target.detachedFromTarget", Some(child)) => {
                        if self.children.remove(child).is_none() {
                            return;
                        }
                    }
                    _ => {}
                }
                out.push(Action::Client(
                    json!({"method":method,"params":params,"sessionId":session}),
                ));
            }
            Some("detached") | Some("tabRemoved") => {
                if let Some(tab) = tab {
                    // An attach in flight is cancelled; its answer finds the tab no longer attaching.
                    self.attaching.remove(&tab);
                    self.forget(tab, out);
                }
            }
            Some("tabAdded") => {
                if let Some(tab) = tab
                    && self.auto_attach
                    && !self.tabs.contains_key(&tab)
                    && !self.attaching.contains_key(&tab)
                {
                    self.attach(tab, AttachFor::Added, out);
                }
            }
            Some("gone") => self.gone(out),
            _ => {}
        }
    }

    /// The extension's socket dropped: every waiting client request fails, nothing stays attached, and the
    /// client is closed so Playwright reconnects to a fresh browser.
    fn gone(&mut self, out: &mut Vec<Action>) {
        for (_, request) in std::mem::take(&mut self.requests) {
            out.push(answer(
                &request.id,
                request.session.as_deref(),
                Err(error(SERVER_ERROR, DISCONNECTED)),
            ));
        }
        self.calls.clear();
        self.waiting.clear();
        self.attaching.clear();
        self.tabs.clear();
        self.children.clear();
        self.auto_attach = false;
        out.push(Action::Notify(
            "close".into(),
            json!({"reason": DISCONNECTED}),
        ));
    }

    /// A tab is no longer the client's: tell it, once.
    fn forget(&mut self, tab: u64, out: &mut Vec<Action>) {
        let Some(info) = self.tabs.remove(&tab) else {
            return;
        };
        self.children.retain(|_, child| child.tab != tab);
        out.push(Action::Client(json!({
            "method": "Target.detachedFromTarget",
            "params": {"sessionId": session_of(tab), "targetId": info.target_id},
        })));
        out.push(Action::Client(json!({
            "method": "Target.targetDestroyed",
            "params": {"targetId": info.target_id},
        })));
    }

    /// Attaches a tab, or joins the attach already in flight for it.
    fn attach(&mut self, tab: u64, purpose: AttachFor, out: &mut Vec<Action>) {
        if let Some(token) = self.attaching.get(&tab)
            && let Some(Call::Attach(_, purposes)) = self.calls.get_mut(token)
        {
            purposes.push(purpose);
            return;
        }
        let token = self.call(
            Call::Attach(tab, vec![purpose]),
            "attach",
            json!({"tabId":tab}),
            out,
        );
        self.attaching.insert(tab, token);
    }

    fn call(&mut self, call: Call, method: &str, params: Value, out: &mut Vec<Action>) -> u64 {
        self.next_token += 1;
        let token = self.next_token;
        self.calls.insert(token, call);
        out.push(Action::Extension {
            token,
            method: method.to_owned(),
            params,
        });
        token
    }

    fn request(&mut self, id: Value, session: Option<String>) -> u64 {
        self.next_request += 1;
        self.requests
            .insert(self.next_request, Request { id, session });
        self.next_request
    }

    fn finish(&mut self, request: u64, value: Result<Value, Value>, out: &mut Vec<Action>) {
        if let Some(request) = self.requests.remove(&request) {
            out.push(answer(&request.id, request.session.as_deref(), value));
        }
    }

    fn tab_by_target(&self, target_id: &str) -> Option<u64> {
        self.tabs
            .iter()
            .find(|(_, tab)| tab.target_id == target_id)
            .map(|(id, _)| *id)
    }

    fn target_info(&self, tab: u64) -> Value {
        let info = &self.tabs[&tab];
        json!({
            "targetId": info.target_id,
            "type": "page",
            "title": info.title,
            "url": info.url,
            "attached": true,
            "canAccessOpener": false,
            "browserContextId": info.browser_context_id,
        })
    }
}

fn refuse(id: &Value, session: Option<&str>, method: &str, out: &mut Vec<Action>) {
    out.push(answer(
        id,
        session,
        Err(error(
            NOT_AVAILABLE,
            &format!("{method} is not available in the person's Chrome"),
        )),
    ));
}

fn answer(id: &Value, session: Option<&str>, value: Result<Value, Value>) -> Action {
    let mut message = Map::new();
    message.insert("id".into(), id.clone());
    if let Some(session) = session {
        message.insert("sessionId".into(), session.into());
    }
    match value {
        Ok(result) => message.insert("result".into(), result),
        Err(error) => message.insert("error".into(), error),
    };
    Action::Client(Value::Object(message))
}
