//! `browser_fill_vault_card`: fills a payment card from Vault for one purchase a person approved.
//!
//! The bot never gets the card, and the answer names only fields and sites. The order of steps matters: the form is
//! read without the card; then a person approves this merchant, amount and these sites; then everything is read
//! again, the guard (`card_guard`) is set, and only then is the card typed, through Chrome's own input, into the
//! exact fields that were read. Whatever does not fit ends the call before the card is opened.

use super::{
    Boxes, card_guard,
    card_guard::{CardValues, Marker},
    keys::TabSessions,
};
use crate::{
    history::History,
    vault::{Order, Purchase, Vault},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, future::Future, path::PathBuf, sync::Arc};

const SCRIPT: &str = include_str!("card-fill.js");
const WORLD: &str = "swarmhub-card-fill";
/// Set on images whose page guard hides card fields and whose Chrome offers no cards of its own.
pub(crate) const CAPABILITY: &str = "io.swarmhub.browser.card-fill";
pub(crate) const OLD_IMAGE: &str = "This Browser Box is too old to fill payment cards safely. Ask the person to update Browser Box in Settings → Servers, then try again. Nothing was filled.";
const UNREADABLE: &str = "The payment form could not be read. Nothing was filled. Take a browser_snapshot and try again.";
const CODE_RAN: &str = "browser_evaluate ran in this browser since this payment page was loaded, so no card is filled into it. Reload the page (browser_navigate), do not run browser_evaluate on it, then try again.";
const MOST_FRAMES: usize = 60;

/// What the tool needs from Chrome. A trait so that the steps can be tested without one.
pub(crate) trait Page: Sync {
    fn tabs(&self) -> impl Future<Output = Result<Vec<TabSessions>, String>> + Send;
    fn call(&self, session: &str, method: &'static str, params: Value) -> impl Future<Output = Result<Value, String>> + Send;
}

pub(crate) struct BoxPage<'a> {
    pub(crate) boxes: &'a Boxes,
    pub(crate) bot: &'a str,
}

impl Page for BoxPage<'_> {
    async fn tabs(&self) -> Result<Vec<TabSessions>, String> {
        self.boxes.cdp_tabs(self.bot).await
    }

    async fn call(&self, session: &str, method: &'static str, params: Value) -> Result<Value, String> {
        self.boxes.cdp_call(self.bot, session, method, params).await
    }
}

#[derive(Debug, Deserialize)]
struct Field {
    field: String,
    select: bool,
    long_year: bool,
    slash: bool,
    /// The length of each input when the number is split over several; otherwise one 0.
    parts: Vec<usize>,
}

#[derive(Deserialize)]
struct Look {
    origin: String,
    secure: bool,
    shown: bool,
    opener: bool,
    fields: Vec<Field>,
    unclear: Vec<String>,
}

struct Frame {
    session: String,
    context: i64,
    loader: String,
    origin: String,
    fields: Vec<Field>,
}

pub(crate) struct Form {
    tab: TabSessions,
    index: u64,
    origin: String,
    opener: bool,
    /// The top document's loader, for the check that the bot ran no code in it.
    loader: String,
    /// Only frames that hold a field of the card.
    frames: Vec<Frame>,
}

impl Form {
    fn frame_origins(&self) -> Vec<String> {
        let origins: BTreeSet<&String> = self.frames.iter().map(|frame| &frame.origin).filter(|o| **o != self.origin).collect();
        origins.into_iter().cloned().collect()
    }

    fn field_loaders(&self) -> Vec<String> {
        self.frames.iter().map(|frame| frame.loader.clone()).collect()
    }

    fn has(&self, field: &str) -> bool {
        self.frames.iter().flat_map(|frame| &frame.fields).any(|f| f.field == field)
    }
}

async fn run<P: Page>(page: &P, session: &str, context: i64, call: Value) -> Result<Value, String> {
    let answer = page
        .call(session, "Runtime.callFunctionOn", json!({
            "functionDeclaration": SCRIPT, "executionContextId": context,
            "arguments": [{"value": call}], "returnByValue": true, "silent": true, "userGesture": true,
        }))
        .await?;
    if answer.get("exceptionDetails").is_some() {
        return Err(UNREADABLE.to_string()); // The exception could quote an argument.
    }
    Ok(answer.pointer("/result/value").cloned().unwrap_or(Value::Null))
}

/// The frames of one session, the outermost first: (frame ID, loader ID).
async fn documents<P: Page>(page: &P, session: &str) -> Result<Vec<(String, String)>, String> {
    let answer = page.call(session, "Page.getFrameTree", json!({})).await?;
    let mut trees = vec![answer.get("frameTree").ok_or(UNREADABLE)?];
    let mut found = Vec::new();
    while let Some(tree) = trees.pop() {
        let text = |key: &str| tree["frame"][key].as_str().map(str::to_owned);
        if let (Some(id), Some(loader)) = (text("id"), text("loaderId")) {
            found.push((id, loader));
        }
        trees.extend(tree["childFrames"].as_array().into_iter().flatten());
    }
    if found.is_empty() { Err(UNREADABLE.to_string()) } else { Ok(found) }
}

/// Every open tab with the loader IDs of its documents, `None` when they could not all be read.
pub(crate) async fn open_documents<P: Page>(page: &P) -> Result<Vec<(String, Option<Vec<String>>)>, String> {
    let mut open = Vec::new();
    for tab in page.tabs().await? {
        let mut loaders = Some(Vec::new());
        for session in std::iter::once(&tab.session).chain(&tab.frames) {
            loaders = match (documents(page, session).await, loaders.take()) {
                (Ok(found), Some(mut known)) => {
                    known.extend(found.into_iter().map(|(_, loader)| loader));
                    Some(known)
                }
                _ => None,
            };
        }
        open.push((tab.target_id, loaders));
    }
    Ok(open)
}

async fn look<P: Page>(page: &P, session: &str, frame: &str, targets: &Map<String, Value>) -> Result<(i64, Look), String> {
    let world = page
        .call(session, "Page.createIsolatedWorld", json!({"frameId": frame, "worldName": WORLD}))
        .await?;
    let context = world["executionContextId"].as_i64().ok_or(UNREADABLE)?;
    let seen = run(page, session, context, json!({"op": "look", "targets": targets})).await?;
    Ok((context, serde_json::from_value(seen).map_err(|_| UNREADABLE)?))
}

/// Reads the payment form of one tab without the card.
pub(crate) async fn open_form<P: Page>(page: &P, tab_index: Option<u64>, targets: &Map<String, Value>) -> Result<Form, String> {
    let tabs = page.tabs().await?;
    let mut chosen = None;
    for (index, tab) in tabs.into_iter().enumerate() {
        let index = index as u64;
        match tab_index {
            Some(wanted) if wanted != index => continue,
            Some(_) => {}
            None => {
                let Ok(docs) = documents(page, &tab.session).await else { continue };
                let Some((top, _)) = docs.into_iter().next() else { continue };
                if !look(page, &tab.session, &top, &Map::new()).await.is_ok_and(|(_, seen)| seen.shown) {
                    continue;
                }
            }
        }
        if chosen.replace((index, tab)).is_some() {
            return Err("More than one tab is in front. Pass tab_index (see browser_tabs). Nothing was filled.".into());
        }
    }
    let (index, tab) = chosen.ok_or("That tab was not found. Open the payment page first. Nothing was filled.")?;

    let mut top: Option<(String, bool, String)> = None;
    let mut frames: Vec<Frame> = Vec::new();
    let mut read = 0;
    for session in std::iter::once(&tab.session).chain(&tab.frames) {
        let found = match documents(page, session).await {
            Ok(found) => found,
            Err(why) if top.is_none() => return Err(why),
            Err(_) => continue, // An iframe that went away while the page was read.
        };
        for (frame, loader) in found {
            read += 1;
            if read > MOST_FRAMES {
                return Err("This page has too many frames to check. Nothing was filled.".into());
            }
            let (context, seen) = match look(page, session, &frame, targets).await {
                Ok(seen) => seen,
                Err(why) if top.is_none() => return Err(why),
                Err(_) => continue,
            };
            if top.is_none() {
                if !seen.secure {
                    return Err("Cards are only filled on https:// pages. Nothing was filled.".into());
                }
                top = Some((seen.origin.clone(), seen.opener, loader.clone()));
            }
            if seen.fields.is_empty() && seen.unclear.is_empty() {
                continue;
            }
            if !seen.secure {
                return Err("The payment form is not on an https:// page. Nothing was filled.".into());
            }
            let twice = seen.fields.iter().map(|f| &f.field).find(|name| frames.iter().any(|f| f.fields.iter().any(|x| x.field == **name)));
            if let Some(field) = seen.unclear.first().or(twice) {
                return Err(format!(
                    "More than one visible field fits the card's {field}. Pass targets, for example {{\"{field}\": \"#id\"}}, to name the right one. Nothing was filled."
                ));
            }
            frames.push(Frame { session: session.clone(), context, loader, origin: seen.origin, fields: seen.fields });
        }
    }
    let (origin, opener, loader) = top.ok_or(UNREADABLE)?;
    let form = Form { tab, index, origin, opener, loader, frames };
    if !form.has("number") {
        return Err("No visible, editable card number field was found. Go to the step with the card form first. Nothing was filled.".into());
    }
    if !(form.has("exp") || form.has("exp_month") && form.has("exp_year")) {
        return Err("No field for the card's expiry date was found. If it is there, name it in targets (exp, or exp_month and exp_year). Nothing was filled.".into());
    }
    if let Some(wanted) = targets.keys().find(|field| !form.has(field)) {
        return Err(format!("The field given in targets for {wanted} was not found or cannot be edited. Nothing was filled."));
    }
    Ok(form)
}

/// What to type into each input of a field.
fn texts(field: &Field, card: &CardValues) -> Option<Vec<String>> {
    let year = if field.long_year { card.exp_year.to_string() } else { format!("{:02}", card.exp_year % 100) };
    let between = if field.slash { "/" } else { "" };
    Some(vec![match field.field.as_str() {
        "number" if field.parts.len() > 1 => {
            let mut rest = card.number.as_str();
            let mut parts = Vec::new();
            for length in &field.parts {
                let (part, left) = rest.split_at_checked(*length).unwrap_or((rest, ""));
                parts.push(part.to_owned());
                rest = left;
            }
            return (rest.is_empty() && parts.iter().all(|part| !part.is_empty())).then_some(parts);
        }
        "number" => card.number.clone(),
        "exp" => format!("{:02}{between}{year}", card.exp_month),
        "exp_month" => format!("{:02}", card.exp_month),
        "exp_year" if field.select => card.exp_year.to_string(),
        "exp_year" => year,
        "cvc" => card.cvc.clone()?,
        "name" => card.name.clone(),
        _ => return None,
    }])
}

async fn fill_field<P: Page>(page: &P, form: &Form, frame: &Frame, field: &Field, texts: &[String]) -> Result<(), String> {
    let failed = || format!("The page did not take the card's {}.", field.field);
    for (part, text) in texts.iter().enumerate() {
        let ask = |op: &str, value: Option<&str>| {
            let call = json!({"op": op, "field": field.field, "part": part, "origin": frame.origin, "value": value});
            run(page, &frame.session, frame.context, call)
        };
        if field.select {
            if ask("select", Some(text)).await? != true {
                return Err(failed());
            }
            continue;
        }
        if ask("focus", None).await? != true {
            return Err(failed());
        }
        // The tab's own session: Chrome gives the text to the focused frame, also one in another process.
        page.call(&form.tab.session, "Input.insertText", json!({"text": text})).await?;
        if ask("holds", Some(text)).await? != true {
            return Err(failed());
        }
    }
    Ok(())
}

/// Types the card into the form. On a failure every field is emptied again.
async fn fill<P: Page>(page: &P, form: &Form, card: &CardValues) -> Result<Vec<Value>, String> {
    let filled = async {
        page.call(&form.tab.session, "Page.bringToFront", json!({})).await?;
        let mut filled = Vec::new();
        for frame in &form.frames {
            for field in &frame.fields {
                let texts = texts(field, card).ok_or_else(|| format!("The saved card does not fit the page's {} field.", field.field))?;
                fill_field(page, form, frame, field, &texts).await?;
                filled.push(json!({"field": field.field, "origin": frame.origin}));
            }
        }
        Ok::<_, String>(filled)
    }
    .await;
    let why = match filled {
        Ok(filled) => return Ok(filled),
        Err(why) => why,
    };
    let mut clean = true;
    for frame in &form.frames {
        clean &= run(page, &frame.session, frame.context, json!({"op": "clear"})).await.is_ok_and(|done| done == true);
    }
    Err(if clean {
        format!("{why} The card fields were emptied again. The approval still counts: check the form and try again.")
    } else {
        format!("{why} Some card fields could not be emptied. Do not press Pay. Reload the page, then try again.")
    })
}

// MARK: the tool

pub(crate) struct Ask {
    pub(crate) vault_name: String,
    pub(crate) order: Order,
    pub(crate) tab_index: Option<u64>,
    pub(crate) targets: Map<String, Value>,
}

impl Ask {
    pub(crate) fn parse(args: &Map<String, Value>, tab_index: Option<u64>) -> Result<Self, String> {
        let text = |key: &str| {
            args.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
                .ok_or_else(|| format!("Cannot fill the card: '{key}' must be a non-empty string."))
        };
        let amount = match args.get("amount") {
            Some(Value::Number(number)) => number.to_string(),
            _ => text("amount")?.to_owned(),
        };
        let targets = match args.get("targets") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(targets)) => targets.clone(),
            Some(_) => return Err("Cannot fill the card: 'targets' must be an object.".into()),
        };
        let mut bound_targets = std::collections::BTreeMap::new();
        for (field, target) in &targets {
            let Some(selector) = target.as_str().map(str::trim).filter(|t| !t.is_empty() && t.len() <= 300) else {
                return Err("Cannot fill the card: 'targets' maps number, exp, exp_month, exp_year, cvc or name to a CSS selector, id or name.".into());
            };
            if !matches!(field.as_str(), "number" | "exp" | "exp_month" | "exp_year" | "cvc" | "name") {
                return Err("Cannot fill the card: 'targets' maps number, exp, exp_month, exp_year, cvc or name to a CSS selector, id or name.".into());
            }
            bound_targets.insert(field.clone(), selector.to_owned());
        }
        Ok(Self {
            vault_name: text("vault_name")?.to_owned(),
            order: Order::reported(text("merchant")?, &amount, text("currency")?, text("description")?)?.with_targets(bound_targets),
            tab_index,
            targets,
        })
    }
}

/// Runs to its end even when the bot's connection drops: a card must not stay half filled and the approval undecided.
pub(crate) async fn purchase(
    boxes: Arc<Boxes>, data: PathBuf, vault: Vault, history: History, bot: String, launch: String, ask: Ask,
) -> Result<Value, String> {
    vault.may_purchase(&history, &bot, &launch, &ask.vault_name)?;
    boxes.card_fill_ready(&data, &bot).await?;
    // No other browser call runs from here to the end, so none can read the page half way.
    let _alone = boxes.capture.begin(&bot).map_err(|_| "Another browser call is still running. Wait for its answer, then try again. Nothing was filled.")?;
    let page = BoxPage { boxes: &boxes, bot: &bot };
    let result = steps(&page, &data, &vault, &history, &bot, &launch, ask).await;
    boxes.touch(&bot);
    result
}

pub(crate) async fn steps<P: Page>(
    page: &P, data: &std::path::Path, vault: &Vault, history: &History, bot: &str, launch: &str, ask: Ask,
) -> Result<Value, String> {
    let form = open_form(page, ask.tab_index, &ask.targets).await?;
    let mut loaders = form.field_loaders();
    loaders.push(form.loader.clone());
    let all_open: Option<Vec<String>> = if card_guard::unknown_code(data, bot) {
        open_documents(page).await.ok().and_then(|tabs| {
            let mut all = Vec::new();
            for (_, tab_loaders) in tabs {
                all.extend(tab_loaders?);
            }
            Some(all)
        })
    } else {
        None
    };
    if card_guard::had_code(data, bot, &loaders, all_open.as_deref()) || form.opener && card_guard::any_code(data, bot) {
        return Err(CODE_RAN.into());
    }
    let order = ask.order.seen(form.index, &form.tab.target_id, &form.origin, form.frame_origins());
    let id = match vault.purchase(history, bot, launch, &ask.vault_name, &order)? {
        Purchase::Approved(id) => id,
        Purchase::Waiting => {
            return Ok(json!({
                "status": "waiting_for_person",
                "next": "The person was asked to approve this purchase. Nothing was filled. Leave the page as it is and end your turn now. You are woken with the decision; when it is approved, call browser_fill_vault_card again with exactly the same arguments.",
            }));
        }
        Purchase::Denied => {
            return Err("The person did not approve this purchase. Nothing was filled. Do not ask again; tell them where you stopped.".into());
        }
    };
    let card = vault.open_purchase(history, bot, launch, &ask.vault_name, &order, &id)?;
    if form.has("cvc") && card.card.cvc.is_none() {
        vault.finish_purchase(&id, false);
        return Err("The page asks for the security code, and the saved card has none. Ask the person to add it in Settings → Vault. Nothing was filled.".into());
    }
    let marker = Marker { entry: card.entry.clone(), revision: card.revision, tab: form.tab.target_id.clone() };
    if card_guard::arm(data, bot, marker, card.card.twin(), form.field_loaders()).is_err() {
        vault.finish_purchase(&id, false);
        return Err("SwarmHub could not set up the guard that hides the card, so nothing was filled. Tell the person.".into());
    }
    let filled = fill(page, &form, &card.card).await;
    vault.finish_purchase(&id, filled.is_ok());
    Ok(json!({
        "ok": true,
        "filled": filled?,
        "next": "Check the merchant and the total on the page once more. If they are what was approved, press Pay once. If the bank asks for a confirmation (3DS), use browser_hand_to_person. Never tick 'save this card'. If the result is unclear, do not press Pay again; ask the person.",
    }))
}

/// Before a tool call: looks which guarded tabs are still open, and asks Vault again for a card a restart lost.
pub(crate) async fn refresh_guard<P: Page>(page: &P, data: &std::path::Path, bot: &str, vault: Option<&Vault>, history: Option<&History>) {
    if !card_guard::active(data, bot) {
        return;
    }
    if let Ok(open) = open_documents(page).await && !open.is_empty() {
        card_guard::settle(data, bot, &open);
    }
    if let (Some(vault), Some(history)) = (vault, history) {
        for marker in card_guard::unopened(data, bot) {
            if let Ok(card) = vault.card_to_hide(history, &marker.entry, marker.revision) {
                card_guard::reopen(data, bot, &marker, card);
            }
        }
    }
}

#[cfg(test)]
#[path = "card_fill_tests.rs"]
mod tests;
