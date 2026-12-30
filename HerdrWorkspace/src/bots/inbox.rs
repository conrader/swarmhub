//! Sanctioned main-bot-only SwarmHub Inbox tools (`inbox_list`, `inbox_approve`, `inbox_dismiss`, `inbox_escalate`).
//!
//! Strict security invariant: every operation here is gated exclusively to the registered main bot
//! (`bot.main == true`). Non-main worker bots, helpers (including helpers spawned by the main bot),
//! and unregistered sessions fail closed with a clear 403/permission error so worker bots can never
//! self-approve their own drafts or proposals.
//!
//! Vault requests are listed here without any value, but not decided here: this road knows its caller by the launch
//! key, which every agent can read in the journal. `vault::decide_request` carries the signed Vault session instead.

use super::{Bot, Who, admin, card_life, notes};
use crate::{
    Workspace, email_drafts,
    gmail_integration::GmailApi,
    history::now,
    memory_proposals, project_notes, skill_proposals, vault,
};
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) const INBOX_MAIN_ONLY: &str =
    "Forbidden (403): Only the main bot can inspect, approve, or dismiss SwarmHub Inbox items.";
pub(crate) const INBOX_HELPER_DENIED: &str =
    "Forbidden (403): Helpers are not permitted to inspect, approve, or dismiss SwarmHub Inbox items.";
const LIST_LIMIT: usize = 100;
pub(crate) const STORAGE_ERR: &str = "The workspace could not use its saved history. Nothing was changed.";

fn require_main_bot(db: &Connection, launch_key: &str) -> rusqlite::Result<Result<Bot, String>> {
    match super::of_launch(db, launch_key)? {
        Who::Bot(bot) if bot.main => Ok(Ok(*bot)),
        Who::Bot(_) => Ok(Err(INBOX_MAIN_ONLY.to_owned())),
        Who::Helper => Ok(Err(INBOX_HELPER_DENIED.to_owned())),
        Who::Nobody => Ok(Err(INBOX_MAIN_ONLY.to_owned())),
    }
}

fn actor_label(bot: &Bot) -> String {
    format!("{} ({})", notes::line(&bot.name), bot.id)
}

pub(crate) fn clean_reason(reason: Option<&str>) -> Option<String> {
    reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| notes::line(s).chars().take(400).collect())
}

pub(crate) fn record_audit(
    db: &Connection,
    actor: &Bot,
    action: &str,
    kind: &str,
    id: i64,
    reason: Option<&str>,
    at_ms: i64,
) -> rusqlite::Result<()> {
    let code = format!("inbox_{action}");
    let verb = match action {
        "approve" => "approved",
        "escalate" => "left to the person:",
        _ => "dismissed",
    };
    let text = match reason {
        Some(why) => format!("{} {verb} {kind} #{id} — reason: {why}", actor_label(actor)),
        None => format!("{} {verb} {kind} #{id}", actor_label(actor)),
    };
    db.execute(
        "INSERT INTO bot_history(bot,kind,code,text,at_ms,unread,notify)
         VALUES (?1,'notice',?2,?3,?4,0,0)",
        params![actor.id, code, text, at_ms],
    )?;
    Ok(())
}

pub(super) fn normalize_kind(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('-', "_")
}

fn is_noop_result(result: &Value) -> bool {
    result
        .get("already_saved")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || result
            .get("already_dismissed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

/// Best-effort post-send audit helper for `email_draft` approvals.
///
/// Once `email_drafts::send_by_message_with_api` has already sent the email via Gmail, a transient
/// failure to re-open SQLite for the audit row MUST NOT fail the tool call or return `STORAGE_ERR`
/// ("Nothing was changed.").
fn finalize_email_draft_approve<D, E>(
    db: Result<D, E>,
    actor: &Bot,
    id: i64,
    suggestion: impl serde::Serialize,
    reason: Option<String>,
    at_ms: i64,
) -> Value
where
    D: std::ops::Deref<Target = Connection>,
{
    if let Ok(db) = db {
        let _ = record_audit(
            &db,
            actor,
            "approve",
            "email_draft",
            id,
            reason.as_deref(),
            at_ms,
        );
    }
    json!({
        "action": "approve",
        "kind": "email_draft",
        "id": id,
        "result": suggestion,
        "audit": {
            "actor_id": actor.id,
            "actor_name": actor.name,
            "reason": reason,
            "at_ms": at_ms,
        }
    })
}

pub(crate) async fn handle(
    w: &Workspace,
    launch_key: &str,
    ask: super::cli::Ask,
) -> Result<String, String> {
    handle_with_gmail_api(w, launch_key, ask, Arc::new(GmailApi::default())).await
}

pub(crate) async fn handle_with_gmail_api(
    w: &Workspace,
    launch_key: &str,
    ask: super::cli::Ask,
    gmail_api: Arc<GmailApi>,
) -> Result<String, String> {
    match ask {
        super::cli::Ask::InboxList { max_age_hours, bot } => {
            let at_ms = now();
            let db = w.history.db().map_err(|_| STORAGE_ERR.to_owned())?;
            let actor = require_main_bot(&db, launch_key)
                .map_err(|_| STORAGE_ERR.to_owned())??;
            let mut body = list_inbox(&db, bot.as_deref(), max_age_hours, at_ms)
                .map_err(|_| STORAGE_ERR.to_owned())??;
            add_vault_requests(&mut body, w.vault.as_ref(), &actor, max_age_hours, at_ms)
                .map_err(|_| STORAGE_ERR.to_owned())?;
            Ok(serde_json::to_string_pretty(&body).expect("inbox_list serializes"))
        }
        super::cli::Ask::InboxApprove {
            kind,
            id,
            revision,
            account_id,
            reason,
        } => {
            let result = approve_item(
                w,
                launch_key,
                &kind,
                id,
                revision,
                account_id,
                reason.as_deref(),
                gmail_api,
            )
            .await?;
            w.history.notify_changed();
            Ok(serde_json::to_string_pretty(&result).expect("inbox_approve serializes"))
        }
        super::cli::Ask::InboxDismiss {
            kind,
            id,
            revision,
            reason,
        } => {
            let result = dismiss_item(w, launch_key, &kind, id, revision, reason.as_deref())?;
            w.history.notify_changed();
            Ok(serde_json::to_string_pretty(&result).expect("inbox_dismiss serializes"))
        }
        super::cli::Ask::InboxEscalate { kind, .. } => {
            let db = w.history.db().map_err(|_| STORAGE_ERR.to_owned())?;
            require_main_bot(&db, launch_key).map_err(|_| STORAGE_ERR.to_owned())??;
            Err(if vault::is_request_kind(&normalize_kind(&kind)) {
                vault::NEEDS_SESSION.to_owned()
            } else {
                "Argument `kind` must be one of: vault_request, vault_proposal. Other items are in the person's Inbox already."
                    .to_owned()
            })
        }
        _ => Err("Expected an inbox command.".to_owned()),
    }
}

/// Adds the open Vault requests to `list_inbox`'s answer, with the same bot filter and the same age limit as for
/// email drafts. They live in the bridge's memory and have names and texts only.
fn add_vault_requests(
    body: &mut Value,
    vault: Option<&vault::Vault>,
    actor: &Bot,
    max_age_hours: Option<u64>,
    at_ms: i64,
) -> Result<(), crate::history::StoreError> {
    let bot = body["bot"]["id"].as_str().map(str::to_owned);
    let (mut requests, mut proposals) = match vault {
        Some(vault) => vault.inbox(&actor.id, bot.as_deref(), at_ms)?,
        None => (Vec::new(), Vec::new()),
    };
    if let Some(cutoff) = email_drafts::pending_cutoff_ms(max_age_hours, at_ms) {
        let recent = |item: &Value| item["created_ms"].as_i64().is_some_and(|created| created >= cutoff);
        requests.retain(recent);
        proposals.retain(recent);
    }
    let total = body["counts"]["total"].as_u64().unwrap_or(0) + (requests.len() + proposals.len()) as u64;
    body["counts"]["total"] = json!(total);
    body["counts"]["vault_requests"] = json!(requests.len());
    body["counts"]["vault_proposals"] = json!(proposals.len());
    body["vault_requests"] = json!(requests);
    body["vault_proposals"] = json!(proposals);
    Ok(())
}

fn list_inbox(
    db: &Connection,
    bot_query: Option<&str>,
    max_age_hours: Option<u64>,
    now_ms: i64,
) -> rusqlite::Result<Result<Value, String>> {
    let active_bots = super::all(db)?;
    let filter_bot: Option<Bot> = match bot_query.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => match admin::resolve_bot(db, name)? {
            Ok(bot) => Some(bot),
            Err(err) => return Ok(Err(err)),
        },
        None => None,
    };
    let bot_filter_id = filter_bot.as_ref().map(|b| b.id.as_str());

    let effective_hours = email_drafts::effective_pending_max_age_hours(max_age_hours);
    let pending_drafts = email_drafts::list_pending_drafts(db, bot_filter_id, max_age_hours, now_ms)
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let email_drafts_json: Vec<Value> = pending_drafts
        .into_iter()
        .map(|draft| {
            json!({
                "id": draft.message,
                "message": draft.message,
                "bot_id": draft.bot_id,
                "bot_name": draft.bot_name,
                "from": draft.from,
                "preferred_from": draft.preferred_from,
                "cc": draft.cc,
                "bcc": draft.bcc,
                "thread_id": draft.thread_id,
                "preferred_account_id": draft.preferred_account_id,
                "to": draft.to,
                "subject": draft.subject,
                "body_preview": draft.body_preview,
                "body": draft.body,
                "revision": draft.revision,
                "created_ms": draft.created_ms,
                "state": draft.state,
                "gmail_accounts": draft.gmail_accounts,
            })
        })
        .collect();

    let mut skill_stmt = db.prepare(
        "SELECT p.message, l.agent, p.name, p.summary, p.instructions, p.state, j.at_ms
         FROM skill_proposals p
         JOIN journal j ON j.id = p.message
         JOIN journal l ON l.launch_key = p.launch
         WHERE p.state = 'pending'
         ORDER BY p.message DESC",
    )?;
    let mut skill_rows = skill_stmt.query([])?;
    let mut skill_proposals_json = Vec::new();
    while let Some(row) = skill_rows.next()? {
        let agent: String = row.get(1)?;
        let bot = email_drafts::resolve_bot_for_agent(&active_bots, &agent);
        if let Some(filter) = bot_filter_id
            && bot.map(|b| b.id.as_str()) != Some(filter)
        {
            continue;
        }
        let message: i64 = row.get(0)?;
        skill_proposals_json.push(json!({
            "id": message,
            "message": message,
            "bot_id": bot.map(|b| b.id.as_str()),
            "bot_name": bot.map(|b| b.name.as_str()),
            "agent": agent,
            "name": row.get::<_, String>(2)?,
            "summary": row.get::<_, String>(3)?,
            "instructions": row.get::<_, String>(4)?,
            "state": row.get::<_, String>(5)?,
            "created_ms": row.get::<_, i64>(6)?,
        }));
        if skill_proposals_json.len() >= LIST_LIMIT {
            break;
        }
    }

    let mut mem_stmt = db.prepare(
        "SELECT m.message, l.agent, m.text, m.state, j.at_ms, p.id, p.name, p.instructions
         FROM memory_proposals m
         JOIN journal j ON j.id = m.message
         JOIN journal l ON l.launch_key = m.launch
         LEFT JOIN profiles p ON p.id = l.profile_id
         WHERE m.state = 'pending'
         ORDER BY m.message DESC",
    )?;
    let mut mem_rows = mem_stmt.query([])?;
    let mut memory_proposals_json = Vec::new();
    while let Some(row) = mem_rows.next()? {
        let agent: String = row.get(1)?;
        let bot = email_drafts::resolve_bot_for_agent(&active_bots, &agent);
        if let Some(filter) = bot_filter_id
            && bot.map(|b| b.id.as_str()) != Some(filter)
        {
            continue;
        }
        let message: i64 = row.get(0)?;
        let profile_id: Option<i64> = row.get(5)?;
        let profile_name: Option<String> = row.get(6)?;
        let instructions: Option<String> = row.get(7)?;
        let remaining_bytes = profile_id.map(|_| {
            let size = instructions.as_deref().unwrap_or("").trim().len();
            (6 * 1024_usize).saturating_sub(if size == 0 { 0 } else { size + 2 })
        });
        memory_proposals_json.push(json!({
            "id": message,
            "message": message,
            "bot_id": bot.map(|b| b.id.as_str()),
            "bot_name": bot.map(|b| b.name.as_str()),
            "agent": agent,
            "text": row.get::<_, Option<String>>(2)?,
            "state": row.get::<_, String>(3)?,
            "created_ms": row.get::<_, i64>(4)?,
            "profile_id": profile_id,
            "profile_name": profile_name,
            "remaining_bytes": remaining_bytes,
        }));
        if memory_proposals_json.len() >= LIST_LIMIT {
            break;
        }
    }

    let mut note_stmt = db.prepare(
        "SELECT np.id, np.project, pr.name, np.note, np.base, np.author, np.author_name,
                np.title, np.body, np.source, np.state, np.proposed_ms
         FROM note_proposals np
         JOIN projects pr ON pr.id = np.project
         WHERE np.state = 'pending'
         ORDER BY np.id DESC",
    )?;
    let mut note_rows = note_stmt.query([])?;
    let mut note_proposals_json = Vec::new();
    while let Some(row) = note_rows.next()? {
        let author: String = row.get(5)?;
        if let Some(filter) = bot_filter_id
            && author != filter
        {
            continue;
        }
        note_proposals_json.push(json!({
            "id": row.get::<_, i64>(0)?,
            "project_id": row.get::<_, i64>(1)?,
            "project_name": row.get::<_, String>(2)?,
            "note_id": row.get::<_, Option<i64>>(3)?,
            "base": row.get::<_, Option<i64>>(4)?,
            "author": author,
            "author_name": row.get::<_, String>(6)?,
            "title": row.get::<_, String>(7)?,
            "body": row.get::<_, String>(8)?,
            "source": row.get::<_, String>(9)?,
            "state": row.get::<_, String>(10)?,
            "proposed_ms": row.get::<_, i64>(11)?,
        }));
        if note_proposals_json.len() >= LIST_LIMIT {
            break;
        }
    }

    let mut card_stmt = db.prepare(
        "SELECT c.id, c.bot, b.name, c.kind, c.question, c.options, c.posted_ms, c.kept, c.state
         FROM bot_cards c
         JOIN bots b ON b.id = c.bot
         WHERE c.state = 'open' AND b.removed_ms IS NULL
           -- The main bot decides these first: they are not the person's yet (`card_fallback`).
           AND NOT EXISTS (SELECT 1 FROM bot_card_fallbacks f
                           WHERE f.card = c.id AND f.gate_ended IS NULL AND f.gate_until_ms > ?1)
         ORDER BY c.id DESC",
    )?;
    let mut card_rows = card_stmt.query([now_ms])?;
    let mut bot_cards_json = Vec::new();
    while let Some(row) = card_rows.next()? {
        let bot_id: String = row.get(1)?;
        if let Some(filter) = bot_filter_id
            && bot_id != filter
        {
            continue;
        }
        let kind: String = row.get(3)?;
        let raw_options: Option<String> = row.get(5)?;
        let options_value = if kind == "draft" {
            raw_options
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_else(|| json!(raw_options))
        } else {
            json!(
                raw_options
                    .as_deref()
                    .unwrap_or_default()
                    .lines()
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
            )
        };
        bot_cards_json.push(json!({
            "id": row.get::<_, i64>(0)?,
            "bot_id": bot_id,
            "bot_name": row.get::<_, String>(2)?,
            "kind": kind,
            "question": row.get::<_, String>(4)?,
            "options": options_value,
            "posted_ms": row.get::<_, i64>(6)?,
            "kept": row.get::<_, bool>(7)?,
            "state": row.get::<_, String>(8)?,
        }));
        if bot_cards_json.len() >= LIST_LIMIT {
            break;
        }
    }

    let total = email_drafts_json.len()
        + skill_proposals_json.len()
        + memory_proposals_json.len()
        + note_proposals_json.len()
        + bot_cards_json.len();

    Ok(Ok(json!({
        "bot": filter_bot.as_ref().map(|b| json!({ "id": b.id, "name": b.name })),
        "email_drafts_max_age_hours": effective_hours,
        "counts": {
            "total": total,
            "email_drafts": email_drafts_json.len(),
            "skill_proposals": skill_proposals_json.len(),
            "memory_proposals": memory_proposals_json.len(),
            "note_proposals": note_proposals_json.len(),
            "bot_cards": bot_cards_json.len(),
        },
        "email_drafts": email_drafts_json,
        "skill_proposals": skill_proposals_json,
        "memory_proposals": memory_proposals_json,
        "note_proposals": note_proposals_json,
        "bot_cards": bot_cards_json,
    })))
}

#[allow(clippy::too_many_arguments)]
async fn approve_item(
    w: &Workspace,
    launch_key: &str,
    raw_kind: &str,
    id: i64,
    revision: Option<i64>,
    account_id: Option<String>,
    reason: Option<&str>,
    gmail_api: Arc<GmailApi>,
) -> Result<Value, String> {
    let actor = {
        let db = w.history.db().map_err(|_| STORAGE_ERR.to_owned())?;
        require_main_bot(&db, launch_key).map_err(|_| STORAGE_ERR.to_owned())??
    };
    if id <= 0 {
        return Err("Item `id` must be a positive integer.".to_owned());
    }
    if let Some(rev) = revision
        && rev <= 0
    {
        return Err("Argument `revision` must be a positive integer.".to_owned());
    }
    let kind = normalize_kind(raw_kind);
    let reason = clean_reason(reason);
    let at_ms = now();

    match kind.as_str() {
        "email_draft" => {
            let suggestion = email_drafts::send_by_message_with_api(
                w.clone(),
                id,
                revision,
                account_id,
                gmail_api,
            )
            .await
            .map_err(|err| err.message())?;

            Ok(finalize_email_draft_approve(
                w.history.db(),
                &actor,
                id,
                suggestion,
                reason,
                at_ms,
            ))
        }
        "skill_proposal" => {
            let mut db = w.history.db().map_err(|_| STORAGE_ERR.to_owned())?;
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| STORAGE_ERR.to_owned())?;
            let result = skill_proposals::approve_by_message(&tx, id)
                .map_err(|err| email_drafts::api_error_message(&err))?;
            if !is_noop_result(&result) {
                record_audit(
                    &tx,
                    &actor,
                    "approve",
                    "skill_proposal",
                    id,
                    reason.as_deref(),
                    at_ms,
                )
                .map_err(|_| STORAGE_ERR.to_owned())?;
                tx.commit().map_err(|_| STORAGE_ERR.to_owned())?;
            }
            Ok(json!({
                "action": "approve",
                "kind": "skill_proposal",
                "id": id,
                "result": result,
                "audit": {
                    "actor_id": actor.id,
                    "actor_name": actor.name,
                    "reason": reason,
                    "at_ms": at_ms,
                }
            }))
        }
        "memory_proposal" => {
            let mut db = w.history.db().map_err(|_| STORAGE_ERR.to_owned())?;
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| STORAGE_ERR.to_owned())?;
            let result = memory_proposals::approve_by_message(&tx, id)
                .map_err(|err| email_drafts::api_error_message(&err))?;
            if !is_noop_result(&result) {
                record_audit(
                    &tx,
                    &actor,
                    "approve",
                    "memory_proposal",
                    id,
                    reason.as_deref(),
                    at_ms,
                )
                .map_err(|_| STORAGE_ERR.to_owned())?;
                tx.commit().map_err(|_| STORAGE_ERR.to_owned())?;
            }
            Ok(json!({
                "action": "approve",
                "kind": "memory_proposal",
                "id": id,
                "result": result,
                "audit": {
                    "actor_id": actor.id,
                    "actor_name": actor.name,
                    "reason": reason,
                    "at_ms": at_ms,
                }
            }))
        }
        "note_proposal" => {
            let mut db = w.history.db().map_err(|_| STORAGE_ERR.to_owned())?;
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| STORAGE_ERR.to_owned())?;
            let actor_str = actor_label(&actor);
            let (project_id, already_approved, receipt) =
                project_notes::review_proposal_by_id(&tx, id, true, at_ms, &actor_str)
                    .map_err(|_| STORAGE_ERR.to_owned())?
                    .map_err(|err| err.message())?;
            if !already_approved {
                record_audit(
                    &tx,
                    &actor,
                    "approve",
                    "note_proposal",
                    id,
                    reason.as_deref(),
                    at_ms,
                )
                .map_err(|_| STORAGE_ERR.to_owned())?;
                tx.commit().map_err(|_| STORAGE_ERR.to_owned())?;
                project_notes::trigger_background_embed(w.history.clone(), project_id, id);
            }
            Ok(json!({
                "action": "approve",
                "kind": "note_proposal",
                "id": id,
                "project_id": project_id,
                "result": receipt,
                "audit": {
                    "actor_id": actor.id,
                    "actor_name": actor.name,
                    "reason": reason,
                    "at_ms": at_ms,
                }
            }))
        }
        "bot_card" => Err(
            "Open bot cards cannot be approved via inbox_approve; reply to the card in chat or dismiss it with inbox_dismiss."
                .to_owned(),
        ),
        kind if vault::is_request_kind(kind) => Err(vault::NEEDS_SESSION.to_owned()),
        _ => Err(
            "Argument `kind` must be one of: email_draft, skill_proposal, memory_proposal, note_proposal, vault_request, vault_proposal."
                .to_owned(),
        ),
    }
}

fn dismiss_item(
    w: &Workspace,
    launch_key: &str,
    raw_kind: &str,
    id: i64,
    revision: Option<i64>,
    reason: Option<&str>,
) -> Result<Value, String> {
    let mut db = w.history.db().map_err(|_| STORAGE_ERR.to_owned())?;
    let actor = require_main_bot(&db, launch_key).map_err(|_| STORAGE_ERR.to_owned())??;
    if id <= 0 {
        return Err("Item `id` must be a positive integer.".to_owned());
    }
    if let Some(rev) = revision
        && rev <= 0
    {
        return Err("Argument `revision` must be a positive integer.".to_owned());
    }
    let kind = normalize_kind(raw_kind);
    let reason = clean_reason(reason);
    let at_ms = now();

    let result = match kind.as_str() {
        "email_draft" => {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| STORAGE_ERR.to_owned())?;
            let res = email_drafts::dismiss_by_message_on(&tx, id, revision)
                .map_err(|err| email_drafts::api_error_message(&err))?;
            if !is_noop_result(&res) {
                record_audit(
                    &tx,
                    &actor,
                    "dismiss",
                    "email_draft",
                    id,
                    reason.as_deref(),
                    at_ms,
                )
                .map_err(|_| STORAGE_ERR.to_owned())?;
                tx.commit().map_err(|_| STORAGE_ERR.to_owned())?;
            }
            res
        }
        "skill_proposal" => {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| STORAGE_ERR.to_owned())?;
            let res = skill_proposals::dismiss_by_message(&tx, id)
                .map_err(|err| email_drafts::api_error_message(&err))?;
            if !is_noop_result(&res) {
                record_audit(
                    &tx,
                    &actor,
                    "dismiss",
                    "skill_proposal",
                    id,
                    reason.as_deref(),
                    at_ms,
                )
                .map_err(|_| STORAGE_ERR.to_owned())?;
                tx.commit().map_err(|_| STORAGE_ERR.to_owned())?;
            }
            res
        }
        "memory_proposal" => {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| STORAGE_ERR.to_owned())?;
            let res = memory_proposals::dismiss_by_message(&tx, id)
                .map_err(|err| email_drafts::api_error_message(&err))?;
            if !is_noop_result(&res) {
                record_audit(
                    &tx,
                    &actor,
                    "dismiss",
                    "memory_proposal",
                    id,
                    reason.as_deref(),
                    at_ms,
                )
                .map_err(|_| STORAGE_ERR.to_owned())?;
                tx.commit().map_err(|_| STORAGE_ERR.to_owned())?;
            }
            res
        }
        "note_proposal" => {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| STORAGE_ERR.to_owned())?;
            let actor_str = actor_label(&actor);
            let (_project_id, already_declined, receipt) =
                project_notes::review_proposal_by_id(&tx, id, false, at_ms, &actor_str)
                    .map_err(|_| STORAGE_ERR.to_owned())?
                    .map_err(|err| err.message())?;
            if !already_declined {
                record_audit(
                    &tx,
                    &actor,
                    "dismiss",
                    "note_proposal",
                    id,
                    reason.as_deref(),
                    at_ms,
                )
                .map_err(|_| STORAGE_ERR.to_owned())?;
                tx.commit().map_err(|_| STORAGE_ERR.to_owned())?;
            }
            receipt
        }
        "bot_card" => {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| STORAGE_ERR.to_owned())?;
            let res = card_life::dismiss_by_main(
                &tx,
                at_ms,
                id,
                &notes::line(&actor.name),
                reason.as_deref(),
            )
            .map_err(|_| STORAGE_ERR.to_owned())??;
            if !is_noop_result(&res) {
                record_audit(
                    &tx,
                    &actor,
                    "dismiss",
                    "bot_card",
                    id,
                    reason.as_deref(),
                    at_ms,
                )
                .map_err(|_| STORAGE_ERR.to_owned())?;
                tx.commit().map_err(|_| STORAGE_ERR.to_owned())?;
            }
            res
        }
        kind if vault::is_request_kind(kind) => return Err(vault::NEEDS_SESSION.to_owned()),
        _ => {
            return Err(
                "Argument `kind` must be one of: email_draft, skill_proposal, memory_proposal, note_proposal, bot_card, vault_request, vault_proposal."
                    .to_owned(),
            );
        }
    };

    Ok(json!({
        "action": "dismiss",
        "kind": kind,
        "id": id,
        "result": result,
        "audit": {
            "actor_id": actor.id,
            "actor_name": actor.name,
            "reason": reason,
            "at_ms": at_ms,
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bots::{cli::Ask, testing},
        core::Core,
        gmail_oauth::{self, OAuthEndpoints, TokenBundle},
        history::History,
        vault::Vault,
    };
    use axum::{Json, Router, routing::post as axum_post};
    use std::sync::Mutex as StdMutex;
    use tokio::task::JoinHandle;

    fn test_workspace(root: &std::path::Path, history: History, vault: Option<Vault>) -> Workspace {
        Workspace {
            core: Core(root.join("core.sock")),
            history,
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "inbox-test-token".to_owned(),
        }
    }

    async fn start_mock_gmail() -> (GmailApi, Arc<StdMutex<Vec<Value>>>, JoinHandle<()>) {
        let sent: Arc<StdMutex<Vec<Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let capture = sent.clone();
        let app = Router::new().route(
            "/gmail/v1/users/me/messages/send",
            axum_post(move |Json(body): Json<Value>| {
                let capture = capture.clone();
                async move {
                    let mut list = capture.lock().unwrap();
                    let idx = list.len() + 1;
                    list.push(body);
                    Json(json!({ "id": format!("inbox-gmail-{idx}"), "threadId": "t-1" }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let api = GmailApi {
            api_base: format!("http://{addr}"),
            oauth: OAuthEndpoints {
                auth_url: format!("http://{addr}/auth"),
                token_url: format!("http://{addr}/token"),
                profile_url: format!("http://{addr}/profile"),
                userinfo_url: format!("http://{addr}/userinfo"),
                https_only: false,
            },
        };
        (api, sent, task)
    }

    fn seed_gmail_account(
        history: &History,
        vault: &Vault,
        id: &str,
        email: &str,
        send: bool,
        enabled: bool,
    ) {
        let token_key = format!("gmail token {id}");
        let ts = now();
        let scopes = gmail_oauth::scope_string(send);
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO gmail_accounts
                 (id, email, label, scopes, enabled, vault_token_key, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![id, email, "Ops", scopes, i32::from(enabled), token_key, ts],
            )
            .unwrap();
        gmail_oauth::save_token_bundle(
            vault,
            history,
            &token_key,
            &TokenBundle {
                issuer: Default::default(),
                refresh_token: "super-secret-refresh-token".to_owned(),
                access_token: Some("super-secret-oauth-token".to_owned()),
                expires_at_ms: ts + 3_600_000,
            },
        )
        .unwrap();
    }

    fn seed_launch(history: &History, bot_name: &str, launch_key: &str) -> String {
        let bot = testing::bot(history, bot_name);
        let ts = now();
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key)
             VALUES ('local', ?1, 100, ?2, 'task', 'sent', 'start', ?3, ?4)",
            params![format!("term-{launch_key}"), bot.agent_name, ts, launch_key],
        )
        .unwrap();
        db.execute(
            "UPDATE bots SET noted_launch = ?1 WHERE id = ?2",
            params![launch_key, bot.id],
        )
        .unwrap();
        launch_key.to_owned()
    }

    fn seed_helper_launch(db: &Connection, parent_launch_key: &str, helper_key: &str) {
        let ts = now();
        let helper_launch_id: i64 = db
            .query_row(
                "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key)
                 VALUES ('local', 'helper-term', 999, 'jarvis-helper', 'task', 'sent', 'helper', ?1, ?2)
                 RETURNING id",
                params![ts, helper_key],
                |row| row.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
             VALUES (?1, ?2, 'sub', 'medium', 'codex', 'gpt-5')",
            params![helper_launch_id, parent_launch_key],
        )
        .unwrap();
    }

    #[test]
    fn a_card_the_main_bot_decides_first_is_not_in_the_inbox_yet() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "Shop"]);
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO bot_cards (id,bot,launch_key,reply,card,kind,question,options,posted_ms,state,created_ms)
             VALUES (1,'shop-id','key',1,0,'choice','Merge it?','Yes',1000,'open',1000);
             INSERT INTO bot_card_fallbacks (card,bot,asked_ms,eligible,created_ms,gate_until_ms)
             VALUES (1,'shop-id',1000,1,1000,5000);",
        )
        .unwrap();
        let cards = |now: i64| list_inbox(&db, None, None, now).unwrap().unwrap()["counts"]["bot_cards"].clone();
        assert_eq!(cards(4_999), 0);
        assert_eq!(cards(5_000), 1, "its time with the main bot is up");
    }

    #[tokio::test]
    async fn non_main_bot_and_helper_strictly_denied_on_all_inbox_tools() {
        let (scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let main_key = seed_launch(&history, "Jarvis", "main-launch-1");
        let worker_key = seed_launch(&history, "Shop", "shop-launch-1");
        let helper_key = "helper-launch-1";
        {
            let db = history.db().unwrap();
            seed_helper_launch(&db, &main_key, helper_key);
        }
        let w = test_workspace(scratch.path(), history, None);

        for (label, key) in [
            ("non-main worker", worker_key.as_str()),
            ("main bot helper", helper_key),
            ("unknown launch", "does-not-exist"),
        ] {
            let list_err = handle(&w, key, Ask::InboxList { max_age_hours: None, bot: None })
                .await
                .unwrap_err();
            assert!(
                list_err.contains("403"),
                "{label} inbox_list should return 403, got: {list_err}"
            );

            let approve_err = handle(
                &w,
                key,
                Ask::InboxApprove {
                    kind: "email_draft".into(),
                    id: 1,
                    revision: Some(1),
                    account_id: None,
                    reason: None,
                },
            )
            .await
            .unwrap_err();
            assert!(
                approve_err.contains("403"),
                "{label} inbox_approve should return 403, got: {approve_err}"
            );

            let dismiss_err = handle(
                &w,
                key,
                Ask::InboxDismiss {
                    kind: "email_draft".into(),
                    id: 1,
                    revision: Some(1),
                    reason: None,
                },
            )
            .await
            .unwrap_err();
            assert!(
                dismiss_err.contains("403"),
                "{label} inbox_dismiss should return 403, got: {dismiss_err}"
            );
        }
    }

    #[tokio::test]
    async fn main_bot_inbox_list_dismiss_and_approve_end_to_end() {
        let (scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let main_key = seed_launch(&history, "Jarvis", "main-launch-1");
        let shop_key = seed_launch(&history, "Shop", "shop-launch-1");
        let shop = testing::bot(&history, "Shop");
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc_send", "ops@example.com", true, true);

        let (fresh_draft_id, stale_draft_id, skill_msg_id, mem_msg_id, note_prop_id, card_id) = {
            let db = history.db().unwrap();
            let ts = now();

            // Create a profile and link Shop's launch to it so memory_proposal approval works.
            let profile_id: i64 = db
                .query_row(
                    "INSERT INTO profiles (runtime_name, name, instructions)
                     VALUES ('shop-runtime', 'Shop Profile', 'Base instructions.') RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "UPDATE journal SET profile_id = ?1 WHERE launch_key = ?2",
                params![profile_id, shop_key],
            )
            .unwrap();

            // Seed fresh + stale email drafts.
            let fresh_draft: i64 = db
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', 'An email draft was suggested.', 'Email draft', ?2
                     FROM journal WHERE launch_key = ?1 RETURNING id",
                    params![shop_key, ts],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO email_drafts (message, launch, recipients, subject, body, fingerprint, state)
                 VALUES (?1, ?2, 'alice@example.com', 'Fresh Update', 'Hello Alice', X'01', 'suggested')",
                params![fresh_draft, shop_key],
            )
            .unwrap();

            let stale_draft: i64 = db
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', 'An email draft was suggested.', 'Email draft', ?2
                     FROM journal WHERE launch_key = ?1 RETURNING id",
                    params![shop_key, ts - 72 * 3_600_000],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO email_drafts (message, launch, recipients, subject, body, fingerprint, state)
                 VALUES (?1, ?2, 'old@example.com', 'Old Update', 'Old body', X'02', 'suggested')",
                params![stale_draft, shop_key],
            )
            .unwrap();

            // Seed skill proposal.
            let skill_msg: i64 = db
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', 'refund-helper', 'Skill proposal', ?2
                     FROM journal WHERE launch_key = ?1 RETURNING id",
                    params![shop_key, ts],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO skill_proposals (message, launch, name, summary, instructions, fingerprint, state)
                 VALUES (?1, ?2, 'refund-helper', 'Process order refunds', 'Verify receipt before issuing a refund.', X'03', 'pending')",
                params![skill_msg, shop_key],
            )
            .unwrap();

            // Seed memory proposal.
            let mem_msg: i64 = db
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', 'A memory was suggested.', 'Memory suggestion', ?2
                     FROM journal WHERE launch_key = ?1 RETURNING id",
                    params![shop_key, ts],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO memory_proposals (message, launch, text, fingerprint, state)
                 VALUES (?1, ?2, 'Always include the order number in status replies.', X'04', 'pending')",
                params![mem_msg, shop_key],
            )
            .unwrap();

            // Seed project + note proposal.
            let project_id: i64 = db
                .query_row(
                    "INSERT INTO projects (name, machine, folder, created_ms) VALUES ('Ops', 'local', '/tmp/ops', ?1) RETURNING id",
                    [ts],
                    |row| row.get(0),
                )
                .unwrap();
            let shop_launch_id: i64 = db
                .query_row(
                    "SELECT id FROM journal WHERE launch_key = ?1",
                    [&shop_key],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO agent_projects (launch_key, project) VALUES (?1, ?2)",
                params![shop_key, project_id],
            )
            .unwrap();
            db.execute(
                "UPDATE bots SET projects = ?1 WHERE id = ?2",
                params![serde_json::to_string(&vec![project_id]).unwrap(), shop.id],
            )
            .unwrap();
            let note_prop: i64 = db
                .query_row(
                    "INSERT INTO note_proposals (project, author, author_name, launch, request_key, title, body, source, proposed_ms, state)
                     VALUES (?1, ?2, 'Shop', ?3, 'req-1', 'Shipping SLA', 'Ship within 24 hours.', 'docs/sla.md', ?4, 'pending')
                     RETURNING id",
                    params![project_id, shop.id, shop_launch_id, ts],
                    |row| row.get(0),
                )
                .unwrap();

            // Seed open bot card.
            let card_reply: i64 = db
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, at_ms)
                     SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', 'Which courier?', ?2
                     FROM journal WHERE launch_key = ?1 RETURNING id",
                    params![shop_key, ts],
                    |row| row.get(0),
                )
                .unwrap();
            let card: i64 = db
                .query_row(
                    "INSERT INTO bot_cards (bot, launch_key, reply, card, kind, question, options, posted_ms, state, created_ms)
                     VALUES (?1, ?2, ?3, 1, 'choice', 'Which courier?', 'DHL\nUPS', ?4, 'open', ?4)
                     RETURNING id",
                    params![shop.id, shop_key, card_reply, ts],
                    |row| row.get(0),
                )
                .unwrap();

            (fresh_draft, stale_draft, skill_msg, mem_msg, note_prop, card)
        };

        let w = test_workspace(scratch.path(), history, Some(vault));
        let (mock_api, sent_payloads, mock_task) = start_mock_gmail().await;

        // 1. Main bot inbox_list returns all 5 kinds accurately, excludes stale >48h email draft,
        // and NEVER leaks vault OAuth tokens.
        let list_raw = handle(&w, &main_key, Ask::InboxList { max_age_hours: None, bot: None })
            .await
            .unwrap();
        assert!(!list_raw.contains("super-secret-oauth-token"));
        assert!(!list_raw.contains("super-secret-refresh-token"));
        assert!(!list_raw.contains("vault_token_key"));
        let list: Value = serde_json::from_str(&list_raw).unwrap();
        assert_eq!(list["counts"]["email_drafts"], 1);
        assert_eq!(list["counts"]["skill_proposals"], 1);
        assert_eq!(list["counts"]["memory_proposals"], 1);
        assert_eq!(list["counts"]["note_proposals"], 1);
        assert_eq!(list["counts"]["bot_cards"], 1);
        assert_eq!(list["counts"]["total"], 5);
        assert_eq!(list["email_drafts"][0]["message"], fresh_draft_id);
        assert_eq!(list["email_drafts"][0]["revision"], 1);
        assert_eq!(list["email_drafts"][0]["bot_name"], "Shop");
        assert_eq!(list["skill_proposals"][0]["id"], skill_msg_id);
        assert_eq!(list["memory_proposals"][0]["id"], mem_msg_id);
        assert_eq!(list["note_proposals"][0]["id"], note_prop_id);
        assert_eq!(list["bot_cards"][0]["id"], card_id);

        // 2. Stale revision is rejected fail-closed on email_draft approve AND dismiss.
        let stale_rev_approve = handle_with_gmail_api(
            &w,
            &main_key,
            Ask::InboxApprove {
                kind: "email_draft".into(),
                id: fresh_draft_id,
                revision: Some(99),
                account_id: None,
                reason: Some("Wrong rev".into()),
            },
            Arc::new(mock_api.clone()),
        )
        .await
        .unwrap_err();
        assert!(stale_rev_approve.contains("changed"), "{stale_rev_approve}");

        let bad_account_approve = handle_with_gmail_api(
            &w,
            &main_key,
            Ask::InboxApprove {
                kind: "email_draft".into(),
                id: fresh_draft_id,
                revision: Some(1),
                account_id: Some("nonexistent-account".into()),
                reason: None,
            },
            Arc::new(mock_api.clone()),
        )
        .await
        .unwrap_err();
        assert!(bad_account_approve.contains("not found"), "{bad_account_approve}");
        assert_eq!(sent_payloads.lock().unwrap().len(), 0);

        let stale_rev_dismiss = handle(
            &w,
            &main_key,
            Ask::InboxDismiss {
                kind: "email_draft".into(),
                id: fresh_draft_id,
                revision: Some(99),
                reason: Some("Wrong rev".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(stale_rev_dismiss.contains("changed"), "{stale_rev_dismiss}");

        // 3. Main bot dismisses fresh_draft_id cleanly (and idempotently), removing it from inbox_list & pending.
        let dismissed_raw = handle(
            &w,
            &main_key,
            Ask::InboxDismiss {
                kind: "email_draft".into(),
                id: fresh_draft_id,
                revision: Some(1),
                reason: Some("Outdated draft".into()),
            },
        )
        .await
        .unwrap();
        let dismissed: Value = serde_json::from_str(&dismissed_raw).unwrap();
        assert_eq!(dismissed["result"]["dismissed"], true);
        assert_eq!(dismissed["result"]["already_dismissed"], false);
        assert_eq!(dismissed["result"]["revision"], 2);
        assert_eq!(dismissed["audit"]["reason"], "Outdated draft");

        // Idempotent second dismiss succeeds.
        let dismissed_again_raw = handle(
            &w,
            &main_key,
            Ask::InboxDismiss {
                kind: "email_draft".into(),
                id: fresh_draft_id,
                revision: Some(1),
                reason: None,
            },
        )
        .await
        .unwrap();
        let dismissed_again: Value = serde_json::from_str(&dismissed_again_raw).unwrap();
        assert_eq!(dismissed_again["result"]["already_dismissed"], true);

        // Verify removed from both inbox_list and email_drafts::list_pending_drafts.
        {
            let db = w.history.db().unwrap();
            let pending = email_drafts::list_pending_drafts(&db, None, None, now()).unwrap();
            assert!(pending.is_empty());
        }

        // 4. Main bot approves stale_draft_id with valid revision & account -> sent via mock Gmail!
        let sent_raw = handle_with_gmail_api(
            &w,
            &main_key,
            Ask::InboxApprove {
                kind: "email_draft".into(),
                id: stale_draft_id,
                revision: Some(1),
                account_id: Some("acc_send".into()),
                reason: Some("Person asked to send".into()),
            },
            Arc::new(mock_api),
        )
        .await
        .unwrap();
        let sent: Value = serde_json::from_str(&sent_raw).unwrap();
        assert_eq!(sent["result"]["state"], "sent");
        assert_eq!(sent["result"]["sent_message_id"], "inbox-gmail-1");
        assert_eq!(sent_payloads.lock().unwrap().len(), 1);

        // 5. Main bot approves skill_proposal, memory_proposal, and note_proposal, and dismisses bot_card.
        let skill_ok: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxApprove {
                    kind: "skill_proposal".into(),
                    id: skill_msg_id,
                    revision: None,
                    account_id: None,
                    reason: Some("Looks useful".into()),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(skill_ok["result"]["state"], "saved");

        let mem_ok: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxApprove {
                    kind: "memory_proposal".into(),
                    id: mem_msg_id,
                    revision: None,
                    account_id: None,
                    reason: Some("Good standing habit".into()),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(mem_ok["result"]["revision"].as_i64().unwrap() >= 2);

        let note_ok: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxApprove {
                    kind: "note_proposal".into(),
                    id: note_prop_id,
                    revision: None,
                    account_id: None,
                    reason: Some("Verified SLA".into()),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(note_ok["result"]["state"], "approved");

        let card_ok: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxDismiss {
                    kind: "bot_card".into(),
                    id: card_id,
                    revision: None,
                    reason: Some("Handled directly".into()),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(card_ok["result"]["dismissed"], true);

        // 6. Verify inbox is now completely empty and audit entries were durably recorded.
        let empty: Value = serde_json::from_str(
            &handle(&w, &main_key, Ask::InboxList { max_age_hours: Some(0), bot: None })
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(empty["counts"]["total"], 0);

        let audit_count: i64 = w
            .history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM bot_history WHERE code IN ('inbox_approve', 'inbox_dismiss')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(audit_count, 6, "expected 6 durable audit entries (no duplicate for idempotent re-dismiss), got {audit_count}");

        mock_task.abort();
    }

    #[tokio::test]
    async fn vault_requests_are_listed_without_values_and_a_launch_key_decides_none() {
        const SECRET: &str = "synthetic-credential-4f9aQ7zL";
        let (scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let main_key = seed_launch(&history, "Jarvis", "main-launch-1");
        let worker_key = seed_launch(&history, "Shop", "shop-launch-1");
        let store = Vault::fixture();
        store.put_connector(&history, "REPORTS_TOKEN", SECRET.into()).unwrap();
        let id = store.request_for_test(&history, "Shop", &worker_key, "REPORTS_TOKEN", now());
        let w = test_workspace(scratch.path(), history.clone(), Some(store));

        let list = |bot: Option<&str>| Ask::InboxList { max_age_hours: None, bot: bot.map(str::to_owned) };
        let raw = handle(&w, &main_key, list(None)).await.unwrap();
        assert!(!raw.contains(SECRET));
        let body: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(body["counts"]["vault_requests"], 1);
        assert_eq!(body["counts"]["vault_proposals"], 0);
        assert_eq!(body["counts"]["total"], 1);
        let item = &body["vault_requests"][0];
        assert_eq!(item["id"], id);
        assert_eq!(item["bot_id"], "shop-id");
        assert_eq!(item["name"], "REPORTS_TOKEN");
        assert_eq!(item["description"], "Read the reports");
        assert_eq!(item["can_approve"], true);
        let own: Value = serde_json::from_str(&handle(&w, &main_key, list(Some("Jarvis"))).await.unwrap()).unwrap();
        assert_eq!(own["counts"]["vault_requests"], 0);

        let kind = || "vault_request".to_owned();
        let asks = || {
            [
                Ask::InboxApprove { kind: kind(), id, revision: None, account_id: None, reason: None },
                Ask::InboxDismiss { kind: kind(), id, revision: None, reason: None },
                Ask::InboxEscalate { kind: kind(), id, reason: None },
            ]
        };
        for ask in asks() {
            let why = handle(&w, &worker_key, ask).await.unwrap_err();
            assert!(why.contains("403"), "{why}");
        }
        // Every agent can read the main bot's launch key in the journal, so it is not enough here.
        for ask in asks() {
            assert_eq!(handle(&w, &main_key, ask).await.unwrap_err(), crate::vault::NEEDS_SESSION);
        }
        assert_eq!(count_inbox_audits(&history), 0);
        let after: Value = serde_json::from_str(&handle(&w, &main_key, list(None)).await.unwrap()).unwrap();
        assert_eq!(after["counts"]["vault_requests"], 1, "it still waits");
    }

    #[tokio::test]
    async fn vault_requests_older_than_the_age_limit_are_left_out() {
        const HOUR: i64 = 60 * 60 * 1000;
        let (scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let main_key = seed_launch(&history, "Jarvis", "main-launch-1");
        let worker_key = seed_launch(&history, "Shop", "shop-launch-1");
        let store = Vault::fixture();
        for name in ["OLD_TOKEN", "NEW_TOKEN"] {
            store.put_connector(&history, name, "synthetic-credential-4f9aQ7zL".into()).unwrap();
        }
        // Requests wait for four hours, so both are still open.
        store.request_for_test(&history, "Shop", &worker_key, "OLD_TOKEN", now() - 2 * HOUR);
        store.request_for_test(&history, "Shop", &worker_key, "NEW_TOKEN", now());
        let w = test_workspace(scratch.path(), history, Some(store));

        for (max_age_hours, names) in [
            (Some(1), vec!["NEW_TOKEN"]),
            (Some(3), vec!["OLD_TOKEN", "NEW_TOKEN"]),
            (Some(0), vec!["OLD_TOKEN", "NEW_TOKEN"]),
            (None, vec!["OLD_TOKEN", "NEW_TOKEN"]),
        ] {
            let raw = handle(&w, &main_key, Ask::InboxList { max_age_hours, bot: None }).await.unwrap();
            let body: Value = serde_json::from_str(&raw).unwrap();
            let listed: Vec<&str> =
                body["vault_requests"].as_array().unwrap().iter().map(|item| item["name"].as_str().unwrap()).collect();
            assert_eq!(listed, names, "{max_age_hours:?}");
            assert_eq!(body["counts"]["vault_requests"], names.len(), "{max_age_hours:?}");
            assert_eq!(body["counts"]["total"], names.len(), "{max_age_hours:?}");
        }
    }

    fn count_inbox_audits(history: &History) -> i64 {
        history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM bot_history WHERE code IN ('inbox_approve', 'inbox_dismiss')",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn unauthorized_caller_with_invalid_args_still_gets_403() {
        let (scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let main_key = seed_launch(&history, "Jarvis", "main-launch-auth");
        let worker_key = seed_launch(&history, "Shop", "shop-launch-auth");
        let helper_key = "helper-launch-auth";
        {
            let db = history.db().unwrap();
            seed_helper_launch(&db, &main_key, helper_key);
        }
        let w = test_workspace(scratch.path(), history, None);

        for (label, key) in [
            ("non-main worker", worker_key.as_str()),
            ("main bot helper", helper_key),
            ("unknown launch", "unknown-launch-auth"),
        ] {
            for (bad_id, bad_rev) in [(0, None), (-5, Some(0)), (1, Some(-2))] {
                let approve_err = handle(
                    &w,
                    key,
                    Ask::InboxApprove {
                        kind: "bogus_kind".into(),
                        id: bad_id,
                        revision: bad_rev,
                        account_id: None,
                        reason: None,
                    },
                )
                .await
                .unwrap_err();
                assert!(
                    approve_err.contains("403"),
                    "{label} approve (id={bad_id}, rev={bad_rev:?}) must fail closed with 403, got: {approve_err}"
                );

                let dismiss_err = handle(
                    &w,
                    key,
                    Ask::InboxDismiss {
                        kind: "bogus_kind".into(),
                        id: bad_id,
                        revision: bad_rev,
                        reason: None,
                    },
                )
                .await
                .unwrap_err();
                assert!(
                    dismiss_err.contains("403"),
                    "{label} dismiss (id={bad_id}, rev={bad_rev:?}) must fail closed with 403, got: {dismiss_err}"
                );
            }
        }

        // Main bot still gets argument validation errors for id <= 0 / revision <= 0.
        let main_bad_id = handle(
            &w,
            &main_key,
            Ask::InboxApprove {
                kind: "email_draft".into(),
                id: 0,
                revision: None,
                account_id: None,
                reason: None,
            },
        )
        .await
        .unwrap_err();
        assert!(main_bad_id.contains("positive integer"), "{main_bad_id}");

        let main_bad_rev = handle(
            &w,
            &main_key,
            Ask::InboxDismiss {
                kind: "email_draft".into(),
                id: 1,
                revision: Some(0),
                reason: None,
            },
        )
        .await
        .unwrap_err();
        assert!(main_bad_rev.contains("positive integer"), "{main_bad_rev}");
    }

    #[test]
    fn email_draft_approve_best_effort_audit_succeeds_when_db_open_fails() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let actor = testing::bot(&history, "Jarvis");
        let sent_payload = json!({
            "state": "sent",
            "sent_message_id": "gmail-sent-42",
            "revision": 3,
        });
        let out = finalize_email_draft_approve(
            Err::<&Connection, _>(crate::history::StoreError),
            &actor,
            77,
            sent_payload.clone(),
            Some("Approved by person".to_owned()),
            123_456,
        );
        assert_eq!(out["action"], "approve");
        assert_eq!(out["kind"], "email_draft");
        assert_eq!(out["id"], 77);
        assert_eq!(out["result"], sent_payload);
        assert_eq!(out["audit"]["actor_id"], actor.id);
        assert_eq!(out["audit"]["reason"], "Approved by person");
        assert_eq!(out["audit"]["at_ms"], 123_456);
    }

    #[tokio::test]
    async fn email_draft_dismiss_and_audit_are_atomic() {
        let (scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let main_key = seed_launch(&history, "Jarvis", "main-launch-atomic");
        let shop_key = seed_launch(&history, "Shop", "shop-launch-atomic");

        let draft_id: i64 = {
            let db = history.db().unwrap();
            let ts = now();
            let msg: i64 = db
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', 'An email draft was suggested.', 'Email draft', ?2
                     FROM journal WHERE launch_key = ?1 RETURNING id",
                    params![shop_key, ts],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO email_drafts (message, launch, recipients, subject, body, fingerprint, state)
                 VALUES (?1, ?2, 'bob@example.com', 'Atomic Subject', 'Atomic body', X'AA', 'suggested')",
                params![msg, shop_key],
            )
            .unwrap();
            // Simulate a storage failure during audit insertion inside the same transaction.
            db.execute_batch(
                "CREATE TRIGGER fail_inbox_dismiss_audit
                 BEFORE INSERT ON bot_history
                 WHEN NEW.code = 'inbox_dismiss'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated audit write failure');
                 END;",
            )
            .unwrap();
            msg
        };

        let w = test_workspace(scratch.path(), history, None);

        // Because dismiss + audit run in the same BEGIN IMMEDIATE transaction, the audit failure
        // must roll back the draft dismissal completely.
        let err = handle(
            &w,
            &main_key,
            Ask::InboxDismiss {
                kind: "email_draft".into(),
                id: draft_id,
                revision: Some(1),
                reason: Some("Atomic rollback check".into()),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err, STORAGE_ERR);
        assert_eq!(count_inbox_audits(&w.history), 0);
        {
            let db = w.history.db().unwrap();
            let (state, rev): (String, i64) = db
                .query_row(
                    "SELECT state, revision FROM email_drafts WHERE message = ?1",
                    [draft_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(state, "suggested", "draft state must be rolled back on audit failure");
            assert_eq!(rev, 1, "draft revision must be rolled back on audit failure");
            db.execute_batch("DROP TRIGGER fail_inbox_dismiss_audit;").unwrap();
        }

        // Now dismiss succeeds atomically with 1 audit row.
        let first: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxDismiss {
                    kind: "email_draft".into(),
                    id: draft_id,
                    revision: Some(1),
                    reason: Some("Atomic commit check".into()),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(first["result"]["already_dismissed"], false);
        assert_eq!(first["result"]["revision"], 2);
        assert_eq!(count_inbox_audits(&w.history), 1);

        // Idempotent re-dismiss must NOT append a duplicate audit row.
        let second: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxDismiss {
                    kind: "email_draft".into(),
                    id: draft_id,
                    revision: Some(1),
                    reason: Some("Retry".into()),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(second["result"]["already_dismissed"], true);
        assert_eq!(count_inbox_audits(&w.history), 1);
    }

    #[tokio::test]
    async fn idempotent_reapprove_and_redismiss_skip_duplicate_audit_rows() {
        let (scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let main_key = seed_launch(&history, "Jarvis", "main-launch-idem");
        let shop_key = seed_launch(&history, "Shop", "shop-launch-idem");
        let shop = testing::bot(&history, "Shop");

        let (
            skill_approve_id,
            skill_dismiss_id,
            mem_approve_id,
            mem_dismiss_id,
            note_approve_id,
            note_dismiss_id,
            card_id,
        ) = {
            let db = history.db().unwrap();
            let ts = now();

            let profile_id: i64 = db
                .query_row(
                    "INSERT INTO profiles (runtime_name, name, instructions)
                     VALUES ('shop-idem-rt', 'Shop Idem', 'Base.') RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "UPDATE journal SET profile_id = ?1 WHERE launch_key = ?2",
                params![profile_id, shop_key],
            )
            .unwrap();

            let insert_reply = |detail: &str| -> i64 {
                db.query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', 'item', ?2, ?3
                     FROM journal WHERE launch_key = ?1 RETURNING id",
                    params![shop_key, detail, ts],
                    |row| row.get(0),
                )
                .unwrap()
            };

            let skill_approve = insert_reply("Skill proposal");
            db.execute(
                "INSERT INTO skill_proposals (message, launch, name, summary, instructions, fingerprint, state)
                 VALUES (?1, ?2, 'idem-skill-a', 'Summary A', 'Instructions A.', X'11', 'pending')",
                params![skill_approve, shop_key],
            )
            .unwrap();

            let skill_dismiss = insert_reply("Skill proposal");
            db.execute(
                "INSERT INTO skill_proposals (message, launch, name, summary, instructions, fingerprint, state)
                 VALUES (?1, ?2, 'idem-skill-d', 'Summary D', 'Instructions D.', X'12', 'pending')",
                params![skill_dismiss, shop_key],
            )
            .unwrap();

            let mem_approve = insert_reply("Memory suggestion");
            db.execute(
                "INSERT INTO memory_proposals (message, launch, text, fingerprint, state)
                 VALUES (?1, ?2, 'Memory to approve idempotently.', X'13', 'pending')",
                params![mem_approve, shop_key],
            )
            .unwrap();

            let mem_dismiss = insert_reply("Memory suggestion");
            db.execute(
                "INSERT INTO memory_proposals (message, launch, text, fingerprint, state)
                 VALUES (?1, ?2, 'Memory to dismiss idempotently.', X'14', 'pending')",
                params![mem_dismiss, shop_key],
            )
            .unwrap();

            let project_id: i64 = db
                .query_row(
                    "INSERT INTO projects (name, machine, folder, created_ms) VALUES ('IdemProj', 'local', '/tmp/idem', ?1) RETURNING id",
                    [ts],
                    |row| row.get(0),
                )
                .unwrap();
            let shop_launch_id: i64 = db
                .query_row(
                    "SELECT id FROM journal WHERE launch_key = ?1",
                    [&shop_key],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO agent_projects (launch_key, project) VALUES (?1, ?2)",
                params![shop_key, project_id],
            )
            .unwrap();
            db.execute(
                "UPDATE bots SET projects = ?1 WHERE id = ?2",
                params![serde_json::to_string(&vec![project_id]).unwrap(), shop.id],
            )
            .unwrap();

            let note_approve: i64 = db
                .query_row(
                    "INSERT INTO note_proposals (project, author, author_name, launch, request_key, title, body, source, proposed_ms, state)
                     VALUES (?1, ?2, 'Shop', ?3, 'req-idem-a', 'Approve Note', 'Body A.', 'docs/a.md', ?4, 'pending')
                     RETURNING id",
                    params![project_id, shop.id, shop_launch_id, ts],
                    |row| row.get(0),
                )
                .unwrap();

            let note_dismiss: i64 = db
                .query_row(
                    "INSERT INTO note_proposals (project, author, author_name, launch, request_key, title, body, source, proposed_ms, state)
                     VALUES (?1, ?2, 'Shop', ?3, 'req-idem-d', 'Dismiss Note', 'Body D.', 'docs/d.md', ?4, 'pending')
                     RETURNING id",
                    params![project_id, shop.id, shop_launch_id, ts],
                    |row| row.get(0),
                )
                .unwrap();

            let card_reply = insert_reply("Card");
            let card: i64 = db
                .query_row(
                    "INSERT INTO bot_cards (bot, launch_key, reply, card, kind, question, options, posted_ms, state, created_ms)
                     VALUES (?1, ?2, ?3, 1, 'choice', 'Proceed?', 'Yes\nNo', ?4, 'open', ?4)
                     RETURNING id",
                    params![shop.id, shop_key, card_reply, ts],
                    |row| row.get(0),
                )
                .unwrap();

            (
                skill_approve,
                skill_dismiss,
                mem_approve,
                mem_dismiss,
                note_approve,
                note_dismiss,
                card,
            )
        };

        let w = test_workspace(scratch.path(), history, None);
        let mut expected_audits = 0i64;

        // 1. skill_proposal approve twice
        let first: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxApprove {
                    kind: "skill_proposal".into(),
                    id: skill_approve_id,
                    revision: None,
                    account_id: None,
                    reason: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(first["result"]["already_saved"], false);
        expected_audits += 1;
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        let second: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxApprove {
                    kind: "skill_proposal".into(),
                    id: skill_approve_id,
                    revision: None,
                    account_id: None,
                    reason: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(second["result"]["already_saved"], true);
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        // 2. skill_proposal dismiss twice
        let first: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxDismiss {
                    kind: "skill_proposal".into(),
                    id: skill_dismiss_id,
                    revision: None,
                    reason: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(first["result"]["already_dismissed"], false);
        expected_audits += 1;
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        let second: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxDismiss {
                    kind: "skill_proposal".into(),
                    id: skill_dismiss_id,
                    revision: None,
                    reason: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(second["result"]["already_dismissed"], true);
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        // 3. memory_proposal approve twice
        let first: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxApprove {
                    kind: "memory_proposal".into(),
                    id: mem_approve_id,
                    revision: None,
                    account_id: None,
                    reason: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(first["result"]["already_saved"], false);
        expected_audits += 1;
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        let second: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxApprove {
                    kind: "memory_proposal".into(),
                    id: mem_approve_id,
                    revision: None,
                    account_id: None,
                    reason: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(second["result"]["already_saved"], true);
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        // 4. memory_proposal dismiss twice
        let first: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxDismiss {
                    kind: "memory_proposal".into(),
                    id: mem_dismiss_id,
                    revision: None,
                    reason: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(first["result"]["already_dismissed"], false);
        expected_audits += 1;
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        let second: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxDismiss {
                    kind: "memory_proposal".into(),
                    id: mem_dismiss_id,
                    revision: None,
                    reason: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(second["result"]["already_dismissed"], true);
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        // 5. note_proposal approve twice
        handle(
            &w,
            &main_key,
            Ask::InboxApprove {
                kind: "note_proposal".into(),
                id: note_approve_id,
                revision: None,
                account_id: None,
                reason: None,
            },
        )
        .await
        .unwrap();
        expected_audits += 1;
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        handle(
            &w,
            &main_key,
            Ask::InboxApprove {
                kind: "note_proposal".into(),
                id: note_approve_id,
                revision: None,
                account_id: None,
                reason: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        // 6. note_proposal dismiss twice
        handle(
            &w,
            &main_key,
            Ask::InboxDismiss {
                kind: "note_proposal".into(),
                id: note_dismiss_id,
                revision: None,
                reason: None,
            },
        )
        .await
        .unwrap();
        expected_audits += 1;
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        handle(
            &w,
            &main_key,
            Ask::InboxDismiss {
                kind: "note_proposal".into(),
                id: note_dismiss_id,
                revision: None,
                reason: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        // 7. bot_card dismiss twice
        let first: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxDismiss {
                    kind: "bot_card".into(),
                    id: card_id,
                    revision: None,
                    reason: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(first["result"]["already_dismissed"], false);
        expected_audits += 1;
        assert_eq!(count_inbox_audits(&w.history), expected_audits);

        let second: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxDismiss {
                    kind: "bot_card".into(),
                    id: card_id,
                    revision: None,
                    reason: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(second["result"]["already_dismissed"], true);
        assert_eq!(count_inbox_audits(&w.history), expected_audits);
    }

    #[tokio::test]
    async fn note_edit_proposal_embed_uses_proposal_id_not_note_id() {
        let (scratch, history) = testing::journal(&["Jarvis", "Shop"]);
        let main_key = seed_launch(&history, "Jarvis", "main-launch-note-edit");
        let shop_key = seed_launch(&history, "Shop", "shop-launch-note-edit");
        let shop = testing::bot(&history, "Shop");

        let (project_id, orig_proposal_id, edit_proposal_id) = {
            let db = history.db().unwrap();
            let ts = now();
            let project_id: i64 = db
                .query_row(
                    "INSERT INTO projects (name, machine, folder, created_ms) VALUES ('EmbedProj', 'local', '/tmp/embed', ?1) RETURNING id",
                    [ts],
                    |row| row.get(0),
                )
                .unwrap();
            let shop_launch_id: i64 = db
                .query_row(
                    "SELECT id FROM journal WHERE launch_key = ?1",
                    [&shop_key],
                    |row| row.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO agent_projects (launch_key, project) VALUES (?1, ?2)",
                params![shop_key, project_id],
            )
            .unwrap();
            db.execute(
                "UPDATE bots SET projects = ?1 WHERE id = ?2",
                params![serde_json::to_string(&vec![project_id]).unwrap(), shop.id],
            )
            .unwrap();

            // Seed initial proposal (becomes note_id = orig_proposal_id, revision = 1).
            let orig_id: i64 = db
                .query_row(
                    "INSERT INTO note_proposals (project, author, author_name, launch, request_key, title, body, source, proposed_ms, state)
                     VALUES (?1, ?2, 'Shop', ?3, 'req-orig', 'Runbook', 'Original v1 body.', 'docs/runbook.md', ?4, 'pending')
                     RETURNING id",
                    params![project_id, shop.id, shop_launch_id, ts],
                    |row| row.get(0),
                )
                .unwrap();
            let (_, _, receipt_v1) =
                project_notes::review_proposal_by_id(&db, orig_id, true, ts, "Jarvis")
                    .unwrap()
                    .unwrap();
            assert_eq!(receipt_v1["note"], orig_id);
            assert_eq!(receipt_v1["revision"], 1);

            // Seed an EDIT proposal targeting the existing note (edit_id != orig_id).
            let edit_id: i64 = db
                .query_row(
                    "INSERT INTO note_proposals (project, note, base, author, author_name, launch, request_key, title, body, source, proposed_ms, state)
                     VALUES (?1, ?2, 1, ?3, 'Shop', ?4, 'req-edit', 'Runbook', 'Updated v2 body for embed check.', 'docs/runbook.md', ?5, 'pending')
                     RETURNING id",
                    params![project_id, orig_id, shop.id, shop_launch_id, ts + 1],
                    |row| row.get(0),
                )
                .unwrap();
            assert_ne!(edit_id, orig_id, "edit proposal ID must differ from original note ID");

            (project_id, orig_id, edit_id)
        };

        let w = test_workspace(scratch.path(), history, None);
        let approved: Value = serde_json::from_str(
            &handle(
                &w,
                &main_key,
                Ask::InboxApprove {
                    kind: "note_proposal".into(),
                    id: edit_proposal_id,
                    revision: None,
                    account_id: None,
                    reason: Some("Approve v2 edit".into()),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(approved["result"]["state"], "approved");
        assert_eq!(approved["result"]["proposal"], edit_proposal_id);
        assert_eq!(approved["result"]["note"], orig_proposal_id);
        assert_eq!(approved["result"]["revision"], 2);

        // Verify spawn_background_embed / prepare_revision_for_embed expects proposal_id (edit_proposal_id),
        // NOT note_id (orig_proposal_id).
        let db = w.history.db().unwrap();
        let prepared_by_proposal = project_notes::prepare_revision_for_embed(
            &db,
            project_id,
            edit_proposal_id,
            "test-embed-model",
        )
        .unwrap();
        let prepared = prepared_by_proposal
            .expect("prepare_revision_for_embed must resolve current revision by proposal_id");
        assert_eq!(prepared.proposal, edit_proposal_id);
        assert_eq!(prepared.note, orig_proposal_id);
        assert!(
            prepared
                .chunks
                .iter()
                .any(|c| c.embed_text.contains("Updated v2 body for embed check.")),
            "expected chunks for v2 revision body"
        );

        let prepared_by_note_id = project_notes::prepare_revision_for_embed(
            &db,
            project_id,
            orig_proposal_id,
            "test-embed-model",
        )
        .unwrap();
        assert!(
            prepared_by_note_id.is_none(),
            "passing note_id instead of proposal_id on an edit proposal does NOT match current_project_notes"
        );
    }

    #[tokio::test]
    async fn inbox_list_and_approve_prioritize_explicit_from_and_bot_grant() {
        let (scratch, history) = testing::journal(&["Jarvis", "Studio"]);
        let main_key = seed_launch(&history, "Jarvis", "main-launch-from");
        let studio_key = seed_launch(&history, "Studio", "studio-launch-from");
        let vault = Vault::fixture();

        seed_gmail_account(&history, &vault, "acc_primary", "primary@example.com", true, true);
        seed_gmail_account(
            &history,
            &vault,
            "acc_studio",
            "studio@example.com",
            true,
            true,
        );

        let (grant_default_id, explicit_from_id) = {
            let mut db = history.db().unwrap();
            db.execute("UPDATE gmail_accounts SET created_ms = 1000 WHERE id = 'acc_primary'", [])
                .unwrap();
            db.execute("UPDATE gmail_accounts SET created_ms = 2000 WHERE id = 'acc_studio'", [])
                .unwrap();
            let ts = now();
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES ('acc_studio', 'Studio', 'send_only', ?1)",
                [ts],
            )
            .unwrap();
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES ('acc_primary', 'Studio', 'draft_only', ?1)",
                [ts],
            )
            .unwrap();

            assert!(
                email_drafts::publish_for_launch(
                    &mut db,
                    &studio_key,
                    r#"{"to":"lead@example.com","subject":"Bot default","body":"Hello"}"#,
                )
                .unwrap()
            );
            assert!(
                email_drafts::publish_for_launch(
                    &mut db,
                    &studio_key,
                    r#"{"to":"lead@example.com","subject":"Explicit primary","body":"Hello","from":"primary@example.com"}"#,
                )
                .unwrap()
            );

            let mut stmt = db
                .prepare("SELECT message FROM email_drafts ORDER BY message ASC")
                .unwrap();
            let ids: Vec<i64> = stmt
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(ids.len(), 2);
            (ids[0], ids[1])
        };

        let w = test_workspace(scratch.path(), history, Some(vault));
        let (mock_api, sent_payloads, mock_task) = start_mock_gmail().await;

        let list_raw = handle(
            &w,
            &main_key,
            Ask::InboxList {
                max_age_hours: None,
                bot: None,
            },
        )
        .await
        .unwrap();
        let list: Value = serde_json::from_str(&list_raw).unwrap();
        let drafts = list["email_drafts"].as_array().unwrap();
        assert_eq!(drafts.len(), 2);

        let d_grant = drafts
            .iter()
            .find(|d| d["message"] == grant_default_id)
            .unwrap();
        assert!(d_grant["from"].is_null());
        assert_eq!(d_grant["preferred_from"], "studio@example.com");
        assert_eq!(d_grant["preferred_account_id"], "acc_studio");
        assert_eq!(d_grant["gmail_accounts"][0]["id"], "acc_studio");

        let d_explicit = drafts
            .iter()
            .find(|d| d["message"] == explicit_from_id)
            .unwrap();
        assert_eq!(d_explicit["from"], "primary@example.com");
        assert_eq!(d_explicit["preferred_from"], "primary@example.com");
        assert_eq!(d_explicit["preferred_account_id"], "acc_primary");
        assert_eq!(d_explicit["gmail_accounts"][0]["id"], "acc_primary");

        // inbox_approve without account_id uses bot grant default for grant_default_id...
        let sent_grant_raw = handle_with_gmail_api(
            &w,
            &main_key,
            Ask::InboxApprove {
                kind: "email_draft".into(),
                id: grant_default_id,
                revision: Some(1),
                account_id: None,
                reason: None,
            },
            Arc::new(mock_api.clone()),
        )
        .await
        .unwrap();
        let sent_grant: Value = serde_json::from_str(&sent_grant_raw).unwrap();
        assert_eq!(sent_grant["result"]["sent_account"], "studio@example.com");

        // ...and explicit persisted 'from' for explicit_from_id.
        let sent_explicit_raw = handle_with_gmail_api(
            &w,
            &main_key,
            Ask::InboxApprove {
                kind: "email_draft".into(),
                id: explicit_from_id,
                revision: Some(1),
                account_id: None,
                reason: None,
            },
            Arc::new(mock_api),
        )
        .await
        .unwrap();
        let sent_explicit: Value = serde_json::from_str(&sent_explicit_raw).unwrap();
        assert_eq!(sent_explicit["result"]["sent_account"], "primary@example.com");
        assert_eq!(sent_payloads.lock().unwrap().len(), 2);

        mock_task.abort();
    }
}
