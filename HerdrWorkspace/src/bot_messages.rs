//! Admission for person messages addressed to a stable bot. The desk resolves the launch later.
use crate::{
    ApiError, Failure, History, Message, StoreError, Workspace, bots, core, groups::Upload,
    history, task_files,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::json;

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/bots/{id}/messages", post(send))
        .route("/api/bots/{id}/messages/with-files", post(with_files))
        .layer(DefaultBodyLimit::max(task_files::UPLOAD_LIMIT))
        .route("/api/bots/{id}/messages/by-client/{client}", get(receipt))
        .route("/api/bots/{id}/messages/{task}", get(status))
        .route("/api/bots/{id}/messages/{task}/cancel", post(cancel))
}

pub(crate) fn accepted(task: i64) -> Response {
    (
        StatusCode::ACCEPTED,
        Json(json!({"queued":true,"priority":"person","task_id":task,"accepted_async":true})),
    )
        .into_response()
}

async fn send(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    req: Request,
) -> Result<Response, Response> {
    let arrival = tokio::time::Instant::now();
    if req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|s| {
            s.split(';')
                .next()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("multipart/form-data"))
        })
    {
        let multipart = Multipart::from_request(req, &w)
            .await
            .map_err(IntoResponse::into_response)?;
        return with_files(State(w), Path(id), multipart).await;
    }
    let Json(body) = Json::<Message>::from_request(req, &w)
        .await
        .map_err(IntoResponse::into_response)?;
    commit(&w.history, &id, body, &[], Some((&w, arrival)))
        .map(accepted)
        .map_err(ApiError::task_response)
}

async fn with_files(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    multipart: Multipart,
) -> Result<Response, Response> {
    let arrival = tokio::time::Instant::now();
    let (body, files) = task_files::read(multipart)
        .await
        .map_err(ApiError::task_response)?;
    commit(&w.history, &id, body, &files, Some((&w, arrival)))
        .map(accepted)
        .map_err(ApiError::task_response)
}

// A legacy task belongs to the bot through its saved queue owner or a unique,
// non-helper launch at the exact Core and terminal incarnation.
fn legacy_task(db: &Connection, bot: &bots::Bot, key: &str) -> Result<Option<i64>, ApiError> {
    let mut stmt = db
        .prepare(
            "SELECT j.id FROM journal j LEFT JOIN person_pending p ON p.task=j.id
         WHERE j.kind='task' AND j.state!='not_sent' AND j.client_message_id=?1
           AND (p.bot=?2 OR (p.bot IS NULL AND
             (SELECT count(*) FROM journal l WHERE l.launch_key IS NOT NULL AND l.core_id=j.core_id
                 AND l.address=j.address AND l.created_ms=j.created_ms)=1 AND EXISTS (
             SELECT 1 FROM journal l WHERE l.launch_key IS NOT NULL AND l.core_id=j.core_id
               AND l.address=j.address AND l.created_ms=j.created_ms
               AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch=l.id)
               AND (l.parent_bot_id=?2 OR (l.parent_bot_id IS NULL AND l.agent=?3 AND
                   (SELECT count(*) FROM bots WHERE agent_name=l.agent)=1))))) LIMIT 2",
        )
        .map_err(StoreError::from)?;
    let mut rows = stmt
        .query(params![key, bot.id, bot.agent_name])
        .map_err(StoreError::from)?;
    let id = rows
        .next()
        .map_err(StoreError::from)?
        .map(|r| r.get(0))
        .transpose()
        .map_err(StoreError::from)?;
    if rows.next().map_err(StoreError::from)?.is_some() {
        return Err(ApiError::Conflict(
            "Multiple earlier tasks used that message ID for this bot.",
        ));
    }
    Ok(id)
}

/// The task that already carries this client ID for the bot, queued or steered. A steer that was certainly
/// not typed does not count, so its message can still be queued.
pub(crate) fn known_task(db: &Connection, bot: &str, client: &str) -> rusqlite::Result<Option<i64>> {
    let queued = db
        .query_row(
            "SELECT task FROM person_pending WHERE bot=?1 AND client_id=?2",
            params![bot, client],
            |r| r.get(0),
        )
        .optional()?;
    if queued.is_some() {
        return Ok(queued);
    }
    db.query_row(
        "SELECT k.task FROM legacy_message_keys k JOIN journal j ON j.id=k.task
         WHERE k.bot=?1 AND k.client_id=?2 AND NOT (j.state='not_sent' AND j.detail IS 'steer')",
        params![bot, client],
        |r| r.get(0),
    )
    .optional()
}

/// A recorded steer into a bot's turn whose client gave the message an ID. From here on the workspace owns
/// the message: the same ID never makes a second task, and a steer that fails waits in the bot's queue.
pub(crate) struct SteerClaim {
    pub(crate) bot: String,
    pub(crate) client: String,
    pub(crate) task: i64,
}

impl SteerClaim {
    /// Call it in the transaction that records the task, after `known_task` found nothing.
    pub(crate) fn bind(&self, db: &Connection) -> rusqlite::Result<()> {
        db.execute(
            "INSERT OR REPLACE INTO legacy_message_keys(bot,client_id,task) VALUES(?1,?2,?3)",
            params![self.bot, self.client, self.task],
        )?;
        Ok(())
    }

    /// Lets the client send the message again as a new task.
    pub(crate) fn release(&self, history: &History) -> Result<(), StoreError> {
        history.db()?.execute(
            "DELETE FROM legacy_message_keys WHERE task=?1 AND bot=?2 AND client_id=?3",
            params![self.task, self.bot, self.client],
        )?;
        Ok(())
    }

    /// Releases the key if the steer row is still `'pending'` (errored before a delivery attempt),
    /// so a subsequent client fallback with the same `client_id` is never silently deduplicated against a dead row.
    pub(crate) fn release_if_pending(&self, history: &History) -> Result<(), StoreError> {
        let mut db = history.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE journal SET state='not_sent' WHERE id=?1 AND kind='task' AND state='pending' AND detail='steer'",
            [self.task],
        )?;
        if changed == 1 {
            tx.execute(
                "DELETE FROM legacy_message_keys WHERE task=?1 AND bot=?2 AND client_id=?3",
                params![self.task, self.bot, self.client],
            )?;
        }
        tx.commit()?;
        if changed == 1 {
            crate::episodic_memory::task_delivered(&db, self.task, Some("steer"), "not_sent");
        }
        Ok(())
    }

    /// Puts a steer that was certainly not typed into the bot's queue, under the same task and client ID.
    /// Returns the task that carries the message now, `None` when the steer is not in that state.
    pub(crate) fn queue(&self, w: &Workspace, raw: &str) -> Result<Option<i64>, ApiError> {
        let text = match w.vault.as_ref() {
            Some(vault) => vault.chat_prompt(&self.bot, raw),
            None => crate::secret_mask::mask(raw),
        };
        let mut prompt = crate::runtime_task(&text, None)?;
        let tag = format!("[SwarmHub message #{}]\n", self.task);
        if prompt.len() + tag.len() <= core::MAX_TASK_BYTES {
            prompt.insert_str(0, &tag);
        }
        let mut db = w.history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        // The client's own copy can have been queued between the refusal and this transaction.
        if let Some(task) = known_task(&tx, &self.bot, &self.client).map_err(StoreError::from)? {
            return Ok((task != self.task).then_some(task));
        }
        let at = history::now();
        let earlier = History::has_person_pending_for_bot(&tx, &self.bot).map_err(StoreError::from)?;
        let (reason, status) = if earlier {
            ("Waiting for an earlier message.", "queued_behind_active_work")
        } else {
            ("Waiting for the bot.", "received")
        };
        let changed = tx
            .execute(
                "UPDATE journal SET state='pending',core_id='',address=NULL,created_ms=NULL,
                        task_origin='user',parent_bot_id=?2,detail=?3
                 WHERE id=?1 AND kind='task' AND state='not_sent' AND detail='steer'
                   AND NOT EXISTS (SELECT 1 FROM person_pending WHERE task=?1)",
                params![self.task, self.bot, reason],
            )
            .map_err(StoreError::from)?;
        if changed == 0 {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO person_pending(bot,core_id,address,created_ms,task,prompt,created_at_ms,preempt_after_ms,
                                       bot_message,client_id)
             VALUES(?1,'','',0,?2,?3,?4,?4,1,?5)",
            params![self.bot, self.task, prompt, at, self.client],
        )
        .map_err(StoreError::from)?;
        tx.execute("DELETE FROM legacy_message_keys WHERE task=?1", [self.task])
            .map_err(StoreError::from)?;
        tx.execute(
            "UPDATE task_status SET state=?2 WHERE task=?1 AND state IN ('steer_requested','steer_accepted')",
            params![self.task, status],
        )
        .map_err(StoreError::from)?;
        self.show(&tx, raw).map_err(StoreError::from)?;
        tx.commit().map_err(StoreError::from)?;
        drop(db);
        w.history.notify_changed();
        bots::desk::dispatch_person_now(w.clone(), Some(self.bot.clone()), String::new(), String::new(), 0);
        Ok(Some(self.task))
    }

    /// Hands a steer that may have been typed to the desk. When the bot is ready again and nothing it said
    /// covers the message, the desk types it once more (`todo_autotrack::requeue_uncovered_steers_on_ready`).
    pub(crate) fn watch(&self, history: &History, raw: &str) -> Result<bool, StoreError> {
        let mut db = history.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(other) = known_task(&tx, &self.bot, &self.client)?
            && other != self.task
        {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE journal SET state='start_not_observed' WHERE id=?1 AND kind='task' AND detail='steer'
               AND state IN ('not_sent','unconfirmed','start_not_observed')",
            [self.task],
        )?;
        if changed == 1 {
            self.show(&tx, raw)?;
        }
        tx.commit()?;
        if changed == 1 {
            crate::episodic_memory::task_delivered(&db, self.task, Some("steer"), "start_not_observed");
        }
        drop(db);
        if changed == 1 {
            crate::fast_desk::steer_accepted(history, self.task);
        }
        Ok(changed == 1)
    }

    // A refusal takes the message out of the chat; it is back once the workspace keeps it.
    fn show(&self, db: &Connection, raw: &str) -> rusqlite::Result<()> {
        let (at, files): (i64, bool) = db.query_row(
            "SELECT at_ms,EXISTS(SELECT 1 FROM direct_task_files WHERE task_id=?1) FROM journal WHERE id=?1",
            [self.task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        bots::rules::record_person_message(db, &self.bot, self.task, raw, at, files).map(|_| ())
    }
}

#[cfg(test)]
pub(crate) fn admit(history: &History, id: &str, body: Message, files: &[Upload]) -> Result<i64, ApiError> {
    commit(history, id, body, files, None)
}

/// `admit` for a message that came to a session of the bot which has ended. The bot's next session gets it.
pub(crate) fn admit_for_next_session(
    w: &Workspace,
    id: &str,
    body: Message,
    files: &[Upload],
    arrival: tokio::time::Instant,
) -> Result<i64, ApiError> {
    commit(&w.history, id, body, files, Some((w, arrival)))
}

fn commit(
    history: &History,
    id: &str,
    body: Message,
    files: &[Upload],
    coordinator: Option<(&Workspace, tokio::time::Instant)>,
) -> Result<i64, ApiError> {
    let key = body.client_message_id.as_deref().map(str::trim);
    if key.is_some_and(|k| k.is_empty() || k.chars().count() > 128) {
        return Err(Failure::Input("client_message_id must contain 1 to 128 characters.").into());
    }
    if key.is_none() {
        return Err(Failure::Input("A stable client_message_id is required.").into());
    }
    let mut db = history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    let bot = bots::one(&tx, &id.to_ascii_lowercase())
        .map_err(StoreError::from)?
        .ok_or(ApiError::NotFound)?;
    if let Some(key) = key {
        // Also a steer: a client that lost its answer sends the same message here.
        if let Some(task) = known_task(&tx, &bot.id, key).map_err(StoreError::from)? {
            return Ok(task);
        }
        let mut matched = legacy_task(&tx, &bot, key)?;
        if matched.is_none() && (body.legacy_task_id.is_some() || body.legacy_created_ms.is_some())
        {
            // A legacy launch had no client ID. A suffix inside the history excerpt
            // isn't evidence. Only a scoped task ID may settle such a submission.
            let masked = crate::secret_mask::mask(&body.text);
            let mut query = tx
                .prepare(
                    "SELECT j.id,j.text FROM journal j WHERE j.kind='task' AND j.state!='not_sent'
                   AND j.launch_key IS NOT NULL AND j.client_message_id IS NULL
                   AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch=j.id)
                   AND (j.parent_bot_id=?1 OR (j.parent_bot_id IS NULL AND j.agent=?2
                       AND (SELECT count(*) FROM bots WHERE agent_name=j.agent)=1))
                   AND (j.id=?3 OR (?3 IS NULL AND j.at_ms>=?4))",
                )
                .map_err(StoreError::from)?;
            let mut rows = query
                .query(params![
                    bot.id,
                    bot.agent_name,
                    body.legacy_task_id,
                    body.legacy_created_ms
                ])
                .map_err(StoreError::from)?;
            while let Some(row) = rows.next().map_err(StoreError::from)? {
                let text: String = row.get(1).map_err(StoreError::from)?;
                if text == masked
                    || ["\n\nCurrent user message:\n", "\n\nMy first message:\n"]
                        .iter()
                        .any(|separator| {
                            text.strip_suffix(&masked)
                                .is_some_and(|prefix| prefix.ends_with(separator))
                        })
                {
                    if body.legacy_task_id.is_none() {
                        return Err(ApiError::Conflict(
                            "A launch may already contain this draft. Check its reply before sending again.",
                        ));
                    }
                    matched = Some(row.get(0).map_err(StoreError::from)?);
                    break;
                }
            }
            if body.legacy_task_id.is_some() && matched.is_none() {
                return Err(ApiError::Conflict(
                    "The previous task could not be verified.",
                ));
            }
        }
        if let Some(task) = matched {
            let inserted = tx.execute(
                "INSERT INTO legacy_message_keys(bot,client_id,task) VALUES(?1,?2,?3)
                 ON CONFLICT(task) DO NOTHING",
                params![bot.id, key, task],
            )
            .map_err(StoreError::from)?;
            if inserted == 0 {
                return Err(ApiError::Conflict("Another message already claimed this task."));
            }
            tx.commit().map_err(StoreError::from)?;
            return Ok(task);
        }
    }
    if body.reconcile_only {
        return Err(ApiError::Conflict(
            "No verified receipt was found. Check the original session before resending.",
        ));
    }
    core::validate_task(&body.text)?;
    if !files.is_empty() && body.text.len() > 12 * 1024 {
        return Err(Failure::Input("Attachments require a task of 12 KiB or less.").into());
    }
    if body
        .requested_template
        .as_deref()
        .is_some_and(|t| !core::valid_name(t) || crate::runtimes::retired_name(t))
        || body.requested_model.as_deref().is_some_and(|m| {
            m != "@provider-default" && !crate::runtimes::valid_model_id(m)
        })
    {
        return Err(Failure::Input("Choose a valid model and template.").into());
    }
    if let Some(choice) = &body.choice_reply {
        if choice.card.is_some_and(|c| c < 0) {
            return Err(Failure::Input("Invalid choice card index.").into());
        }
        if choice
            .card_key
            .as_deref()
            .is_some_and(|k| k.trim().is_empty() || k.chars().count() > 128)
        {
            return Err(Failure::Input("Invalid choice card key.").into());
        }
        if choice.quote.as_deref().is_some_and(|q| q.len() > 4096) {
            return Err(Failure::Input("Choice quote is too long.").into());
        }
    }
    let choice_quote: Option<String> = body.choice_reply.as_ref().and_then(|c| {
        let cleaned: String = c
            .quote
            .as_deref()?
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .collect();
        let trimmed = cleaned.trim();
        (!trimmed.is_empty()).then(|| crate::secret_mask::mask(trimmed))
    });
    // The durable queue must never carry a recognized credential in cleartext.
    let text = match coordinator.as_ref().and_then(|(w, _)| w.vault.as_ref()) {
        Some(vault) => vault.chat_prompt(&bot.id, &body.text),
        None => crate::secret_mask::mask(&body.text),
    };
    let mut prompt = crate::runtime_task(&text, body.turn_reference.as_deref())?;
    let quote = if let Some(target) = body.reply_to {
        let address = tx.query_row(
            "SELECT r.address,r.created_ms FROM journal r JOIN journal l ON l.launch_key=r.reply_for
             WHERE r.id=?1 AND r.core_id=?2 AND l.core_id=r.core_id AND l.address=r.address AND l.created_ms=r.created_ms
             AND NOT EXISTS(SELECT 1 FROM helpers WHERE launch=l.id)
             AND (l.parent_bot_id=?3 OR (l.parent_bot_id IS NULL AND l.agent=?4 AND
                 (SELECT count(*) FROM bots WHERE agent_name=l.agent)=1))",
            params![target.id,target.core,bot.id,bot.agent_name], |r| Ok((r.get::<_, String>(0)?,r.get::<_, u64>(1)?)))
            .optional().map_err(StoreError::from)?.ok_or(ApiError::NotFound)?;
        let quote =
            History::direct_reply_quote(&tx, &target.core, &address.0, address.1, target.id)
                .map_err(StoreError::from)?
                .ok_or(ApiError::NotFound)?;
        if choice_quote.is_none() {
            prompt = format!(
                "The user is replying to this excerpt from your earlier message (a JSON string for context):\n{}\n\nCurrent task:\n{prompt}",
                json!(quote.text)
            );
        }
        Some((target.core, quote))
    } else {
        None
    };
    let raw_journal_text: String;
    let reply_excerpt: Option<String>;
    if let Some(q) = choice_quote.as_deref() {
        prompt = format!("In reply to “{q}”\n{prompt}");
        raw_journal_text = format!("In reply to “{q}”\n{}", body.text);
        reply_excerpt = Some(q.to_owned());
    } else {
        raw_journal_text = body.text.clone();
        reply_excerpt = quote.as_ref().map(|(_, q)| q.text.clone());
    }
    core::validate_task(&prompt)?;
    // A reply's Core authenticates the excerpt only. Dispatch can follow the bot
    // to a replacement Core unless the caller explicitly pinned the destination.
    let expected_core = body.expected_core.as_deref().unwrap_or("");
    let at = history::now();
    let earlier: bool =
        History::has_person_pending_for_bot(&tx, &bot.id).map_err(StoreError::from)?;
    let reason = if earlier {
        "Waiting for an earlier message."
    } else {
        "Waiting for the bot."
    };
    let task: i64 = tx.query_row(
        "INSERT INTO journal(core_id,agent,kind,state,text,at_ms,task_origin,parent_bot_id,detail,in_reply_to,reply_excerpt)
         VALUES(?1,?2,'task','pending',?3,?4,'user',?5,?8,?6,?7) RETURNING id",
        params![expected_core,bot.agent_name,crate::secret_mask::mask(&raw_journal_text),at,bot.id,
            quote.as_ref().map(|(_,q)| q.id),reply_excerpt.as_deref(), reason], |r| r.get(0)).map_err(StoreError::from)?;
    let tag = format!("[SwarmHub message #{task}]\n");
    if prompt.len() + tag.len() <= core::MAX_TASK_BYTES {
        prompt.insert_str(0, &tag);
    }
    for file in files {
        tx.execute(
            "INSERT INTO direct_task_files(task_id,name,data) VALUES(?1,?2,?3)",
            params![task, file.name, file.data.as_ref()],
        )
        .map_err(StoreError::from)?;
    }
    // This is eligibility only. The desk validates the current launch before signalling it.
    let preempt_after = if body.queue_only { i64::MAX } else { at };
    tx.execute(
        "INSERT INTO person_pending(bot,core_id,address,created_ms,task,prompt,created_at_ms,preempt_after_ms,
                                   bot_message,client_id,requested_template,requested_model)
         VALUES(?1,?2,'',0,?3,?4,?5,?9,1,?6,?7,?8)",
        params![bot.id,expected_core,task,prompt,at,key,body.requested_template,body.requested_model,preempt_after]).map_err(StoreError::from)?;
    bots::rules::record_person_message(&tx, &bot.id, task, &raw_journal_text, at, !files.is_empty())
        .map_err(StoreError::from)?;
    let quota_text = if quote.is_some() { body.text.as_str() } else { raw_journal_text.as_str() };
    if files.is_empty() && bots::quota_fallback::answer(
        &tx, at, &bot.id, quota_text, quote.as_ref().map(|(_, q)| q.id),
    ).map_err(StoreError::from)? {
        tx.execute("UPDATE journal SET state='sent',detail='quota_choice' WHERE id=?1", [task])
            .map_err(StoreError::from)?;
        tx.execute("UPDATE person_pending SET state='delivered',finished_ms=?2,prompt='' WHERE task=?1",
            params![task, at]).map_err(StoreError::from)?;
        tx.commit().map_err(StoreError::from)?;
        bots::desk::kick();
        return Ok(task);
    }
    if let Some(choice) = &body.choice_reply {
        bots::card_life::answer_choice(
            &tx,
            at,
            &bot.id,
            quote.as_ref().map(|(_, q)| q.id),
            choice.card,
            choice_quote.as_deref(),
            &crate::secret_mask::mask(&body.text),
        )
        .map_err(StoreError::from)?;
    }
    let status = crate::fast_desk::TaskStatus::begin(&tx, &bot.id, task, earlier, false)
        .map_err(StoreError::from)?;
    tx.commit().map_err(StoreError::from)?;
    drop(db);
    if let Some((w, arrival)) = coordinator {
        // Dispatch directly to this bot without waiting on the global desk sweep loop.
        bots::desk::dispatch_person_now(
            w.clone(),
            Some(bot.id.clone()),
            expected_core.to_owned(),
            String::new(),
            0,
        );
        status.start(w, arrival, None);
    } else {
        bots::desk::kick();
    }
    Ok(task)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {}

// Compete with cancellation in one SQLite write. Once Core may have seen a
// file or session change, never promise cancellation, even after restart.
// Keep the row pending and dispatch_ms untouched until prompt delivery.
pub(crate) fn begin_effects(history: &History, task: i64) -> Result<bool, StoreError> {
    Ok(history.db()?.execute(
        "UPDATE person_pending SET effects_started=1
         WHERE task=?1 AND bot_message=1 AND state='pending'",
        [task],
    )? == 1)
}

pub(crate) fn cancel_pending(history: &History, bot: &str, task: i64) -> Result<bool, StoreError> {
    let mut db = history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE person_pending SET state='cancelled',finished_ms=?3,prompt='',
             client_id=coalesce(client_id,(SELECT client_message_id FROM journal WHERE id=?2))
         WHERE bot=?1 AND task=?2 AND state='pending' AND effects_started=0",
        params![bot.to_ascii_lowercase(), task, history::now()],
    )?;
    if changed == 1 {
        tx.execute(
            "UPDATE journal SET state='not_sent',detail='Cancelled before delivery.' WHERE id=?1",
            [task],
        )?;
        bots::rules::delete_person_message(&tx, task)?;
    }
    tx.commit()?;
    Ok(changed == 1)
}

async fn cancel(
    State(w): State<Workspace>,
    Path((bot, task)): Path<(String, i64)>,
    Json(_): Json<Cancel>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let cancelled = cancel_pending(&w.history, &bot, task)?;
    if cancelled {
        bots::desk::kick();
    }
    Ok(Json(json!({"cancelled":cancelled})))
}

/// A read-only recovery path for clients which lost the response or the local upload.
async fn receipt(
    State(w): State<Workspace>,
    Path((owner, client)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let owner = owner.to_ascii_lowercase();
    let db = w.history.reader().map_err(StoreError::from)?;
    let task = known_task(&db, &owner, &client).map_err(StoreError::from)?;
    Ok(accepted(task.ok_or(ApiError::NotFound)?))
}

async fn status(
    State(w): State<Workspace>,
    Path((bot, task)): Path<(String, i64)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let db = w.history.reader().map_err(StoreError::from)?;
    projected_status(&db, &bot, task, Some(&w)).map(Json)
}

// Start at the task's reply links. Starting at kind='reply' reads the entire
// workspace reply history on every status poll, including for unanswered tasks.
const STATUS_SQL: &str =
    "SELECT j.core_id,coalesce(j.address,''),coalesce(j.created_ms,0),j.state,j.detail,j.text,j.at_ms,
                p.dispatch_ms-p.created_at_ms,
                (SELECT min(r.at_ms)-p.created_at_ms FROM journal_reply_links l CROSS JOIN journal r ON r.id=l.reply_id
                 WHERE l.task_id=j.id AND r.kind='reply' AND r.detail IS NOT 'fast_desk' AND r.text!='')
           FROM journal j LEFT JOIN person_pending p ON p.task=j.id
          WHERE j.id=?1 AND j.kind='task' AND (p.bot=?2 OR EXISTS (SELECT 1 FROM legacy_message_keys k WHERE k.bot=?2 AND k.task=j.id)
              OR EXISTS (SELECT 1 FROM task_status s WHERE s.bot=?2 AND s.task=j.id))";

#[cfg(test)]
fn status_row(db: &Connection, bot: &str, task: i64) -> Result<serde_json::Value, ApiError> {
    projected_status(db, bot, task, None)
}

fn projected_status(db: &Connection, bot: &str, task: i64, workspace: Option<&Workspace>) -> Result<serde_json::Value, ApiError> {
    let mut row = db.query_row(
        STATUS_SQL,
        params![task,bot.to_ascii_lowercase()], |r| Ok(json!({
            "id":task,"kind":"task","core":r.get::<_,String>(0)?,"address":r.get::<_,String>(1)?,
            "created_ms":r.get::<_,i64>(2)?,"state":r.get::<_,String>(3)?,"detail":r.get::<_,Option<String>>(4)?,
            "text":r.get::<_,String>(5)?,"at_ms":r.get::<_,i64>(6)?,
            "queue_to_dispatch_ms":r.get::<_,Option<i64>>(7)?,"first_reply_ms":r.get::<_,Option<i64>>(8)?
        }))).optional().map_err(StoreError::from)?.ok_or(ApiError::NotFound)?;
    row["task_status"] = json!(crate::fast_desk::statuses(db, Some(task), workspace).map_err(StoreError::from)?.pop());
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing::journal;

    #[test]
    fn status_reads_only_replies_linked_to_the_task() {
        let (_scratch, history) = journal(&["Jarvis"]);
        let db = history.reader().unwrap();
        let mut plan = db.prepare(&format!("EXPLAIN QUERY PLAN {STATUS_SQL}")).unwrap();
        let steps = plan.query_map(params![1, "jarvis-id"], |row| row.get::<_, String>(3)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert!(steps.iter().any(|s| s.contains("journal_reply_links_by_task")), "{steps:?}");
        assert!(steps.iter().any(|s| s.contains("SEARCH r USING INTEGER PRIMARY KEY")), "{steps:?}");
        assert!(!steps.iter().any(|s| s.contains("by_kind")), "{steps:?}");
    }

    fn body(key: &str) -> Message {
        serde_json::from_value(json!({"text":"fixture", "client_message_id":key,
            "requested_template":"fixture","requested_model":"gpt-6.1-sol"}))
        .unwrap()
    }

    #[tokio::test]
    async fn remember_passcode_queues_only_a_vault_reference() {
        let (dir, history) = journal(&["Alpha"]);
        let mut w = crate::steer_turn_tests::test_workspace(dir.path().join("unused.sock"), history.clone());
        w.vault = Some(crate::vault::Vault::fixture());
        let mut message = body("remember");
        message.text = "passcode for Revolut - 001234 remember this".into();
        let task = commit(&history, "alpha-id", message, &[], Some((&w, tokio::time::Instant::now()))).unwrap();
        let db = history.db().unwrap();
        let (prompt, text): (String, String) = db.query_row(
            "SELECT p.prompt,j.text FROM person_pending p JOIN journal j ON j.id=p.task WHERE p.task=?1",
            [task], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert!(prompt.contains("vault propose --name NAME --from-chat ") && prompt.contains("playbook_upsert"));
        assert!(!prompt.contains("001234"));
        assert_eq!(text, "passcode for Revolut - [secret hidden: passcode] remember this");
    }

    #[test]
    fn replaceable_status_survives_reconnect_without_answering_or_claiming() {
        let (dir, history) = journal(&["Alpha"]);
        let task = admit(&history, "alpha-id", body("receipt"), &[]).unwrap();
        let initial = status_row(&history.reader().unwrap(), "alpha-id", task).unwrap();
        let receipt = &initial["task_status"];
        assert_eq!(receipt["client_id"], "receipt");
        assert_eq!(receipt["task_id"], task);
        assert_eq!(receipt["state"], "received");
        assert_eq!(receipt["final"], false);
        assert!(initial["first_reply_ms"].is_null());
        drop(history);
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        assert_eq!(admit(&history, "alpha-id", body("receipt"), &[]).unwrap(), task);
        let mut db = history.db().unwrap();
        let reconnect = crate::fast_desk::statuses(&db, None, None).unwrap();
        assert_eq!(reconnect, vec![receipt.clone()]);
        let head = History::pending_person_messages(&db).unwrap().remove(0);
        db.execute("UPDATE person_pending SET effects_started=1 WHERE task=?1",[task]).unwrap();
        db.execute("UPDATE task_status SET ack='Message received.' WHERE task=?1",[task]).unwrap();
        assert!(History::claim_person_burst(&mut db, &head, false).unwrap().is_some());
        assert_eq!(db.query_row("SELECT count(*) FROM journal WHERE kind='reply'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        assert_eq!(db.query_row("SELECT count(*) FROM journal_reply_links",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        assert_eq!(db.query_row("SELECT count(*) FROM task_reply_receipts",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    }

    #[test]
    fn lost_ack_reconnect_restart_preserves_files_fifo_and_cancellation() {
        let (dir, history) = journal(&["Alpha"]);
        let files = [Upload {
            name: "fixture.txt".into(),
            data: b"content".as_slice().into(),
        }];
        let first = admit(&history, "alpha-id", body("a"), &files).unwrap();
        let second = admit(&history, "alpha-id", body("b"), &[]).unwrap();
        drop(history);
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        assert_eq!(
            first,
            admit(&history, "alpha-id", body("a"), &files).unwrap()
        );
        let head = {
            let db = history.db().unwrap();
            let rows = History::pending_person_messages(&db).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].task, first);
            let bytes: Vec<u8> = db
                .query_row(
                    "SELECT data FROM direct_task_files WHERE task_id=?1",
                    [first],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(bytes, b"content");
            rows[0].clone()
        };
        assert!(cancel_pending(&history, "alpha-id", first).unwrap());
        assert_eq!(
            first,
            admit(&history, "alpha-id", body("a"), &files).unwrap()
        );
        let mut db = history.db().unwrap();
        assert!(
            History::claim_person_burst(&mut db, &head, false)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            History::pending_person_messages(&db).unwrap()[0].task,
            second
        );
    }

    fn terminal(history: &History, key: &str) -> core::Terminal {
        serde_json::from_value(json!({
            "state": "live", "address": "t1", "created_ms": 42,
            "name": crate::bots::testing::bot(history, "Alpha").agent_name,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        }))
        .unwrap()
    }

    fn claim(history: &History, agent: &core::Terminal) -> (Vec<i64>, String) {
        let mut db = history.db().unwrap();
        let head = History::pending_person_messages(&db).unwrap().remove(0);
        let (batch, prompt) = History::claim_person_burst_for(&mut db, &head, true, Some(("core", agent)))
            .unwrap()
            .unwrap();
        (batch.iter().map(|item| item.task).collect(), prompt)
    }

    #[test]
    fn messages_queued_for_a_busy_bot_share_one_turn_in_order_and_keep_their_receipts() {
        let (dir, history) = journal(&["Alpha"]);
        let key = crate::bots::testing::session(&history, "Alpha", "t1");
        let agent = terminal(&history, &key);
        let tasks: Vec<i64> = ["a", "b", "c"].iter().map(|client| {
            let mut message = body(client);
            message.text = format!("Message {client}");
            admit(&history, "alpha-id", message, &[]).unwrap()
        }).collect();
        let (batch, prompt) = claim(&history, &agent);
        assert_eq!(batch, tasks);
        let at: Vec<usize> = tasks.iter().zip(["a", "b", "c"]).map(|(task, client)| {
            let whole = format!("[SwarmHub message #{task}]\nMessage {client}");
            assert_eq!(prompt.matches(&whole).count(), 1, "{prompt}");
            prompt.find(&whole).unwrap()
        }).collect();
        assert!(at.is_sorted(), "{prompt}");
        {
            let db = history.db().unwrap();
            assert!(History::pending_person_messages(&db).unwrap().is_empty(), "nothing is left for a second turn");
            for (task, client) in tasks.iter().zip(["a", "b", "c"]) {
                // Its own receipt, bound to the session that got it.
                assert_eq!(known_task(&db, "alpha-id", client).unwrap(), Some(*task));
                let bound: (String, String, i64) = db.query_row(
                    "SELECT core_id,address,created_ms FROM journal WHERE id=?1", [task],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
                assert_eq!(bound, ("core".into(), "t1".into(), 42));
            }
        }
        for task in &tasks {
            assert!(!cancel_pending(&history, "alpha-id", *task).unwrap(), "it may be typed already");
        }
        // The write boundary is crossed by all of them, so a crash after it sends none of them again.
        let w = crate::steer_turn_tests::test_workspace(dir.path().join("unused.sock"), history.clone());
        crate::warm::Wait::BotMessage { task: tasks[0] }.before_write(&w, &agent).unwrap();
        let undated: i64 = history.db().unwrap()
            .query_row("SELECT count(*) FROM person_pending WHERE dispatch_ms IS NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(undated, 0);
        // One answer to the turn answers every message in it.
        history.set_active_task_from_journal(&key, tasks[0]).unwrap();
        assert!(crate::history::publish_reply(history.file(), &key, "Codex", "All three are done.", None).unwrap());
        let db = history.db().unwrap();
        for task in &tasks {
            let links: i64 = db.query_row(
                "SELECT count(*) FROM journal_reply_links WHERE task_id=?1", [task], |r| r.get(0)).unwrap();
            assert_eq!(links, 1);
        }
    }

    #[test]
    fn a_coalesced_batch_is_released_whole_and_never_sent_again_after_a_crash() {
        let (dir, history) = journal(&["Alpha"]);
        let key = crate::bots::testing::session(&history, "Alpha", "t1");
        let agent = terminal(&history, &key);
        let tasks = [admit(&history, "alpha-id", body("a"), &[]).unwrap(), admit(&history, "alpha-id", body("b"), &[]).unwrap()];
        // Before anything is typed, a crash puts both back in order.
        assert_eq!(claim(&history, &agent).0, tasks);
        drop(history);
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        assert_eq!(claim(&history, &agent).0, tasks);
        let w = crate::steer_turn_tests::test_workspace(dir.path().join("unused.sock"), history.clone());
        crate::warm::Wait::BotMessage { task: tasks[0] }.before_write(&w, &agent).unwrap();
        drop(w);
        drop(history);
        // After the write began, neither is typed again.
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        assert!(History::pending_person_messages(&db).unwrap().is_empty());
        for task in tasks {
            let state: String = db.query_row("SELECT state FROM journal WHERE id=?1", [task], |r| r.get(0)).unwrap();
            assert_eq!(state, "unconfirmed");
        }
    }

    #[test]
    fn commands_files_thread_replies_and_other_models_keep_a_turn_of_their_own() {
        let (_dir, history) = journal(&["Alpha"]);
        let key = crate::bots::testing::session(&history, "Alpha", "t1");
        let agent = terminal(&history, &key);
        crate::history::publish_reply(history.file(), &key, "Codex", "An earlier answer.", None).unwrap();
        let earlier: i64 = history.db().unwrap()
            .query_row("SELECT max(id) FROM journal WHERE kind='reply'", [], |r| r.get(0)).unwrap();
        let file = [Upload { name: "fixture.txt".into(), data: b"content".as_slice().into() }];
        let say = |client: &str, text: &str, files: &[Upload]| {
            let mut message = body(client);
            message.text = text.into();
            admit(&history, "alpha-id", message, files).unwrap()
        };
        let first = say("a", "First", &[]);
        let second = say("b", "Second", &[]);
        let command = say("c", "/compact", &[]);
        let filed = say("d", "Read this", &file);
        let threaded = say("e", "About that answer", &[]);
        history.db().unwrap().execute("UPDATE journal SET in_reply_to=?2 WHERE id=?1", params![threaded, earlier]).unwrap();
        let mut other = body("f");
        other.requested_model = Some("gpt-6.1-luna".into());
        let other = admit(&history, "alpha-id", other, &[]).unwrap();
        let last = say("g", "Last", &[]);
        for expected in [vec![first, second], vec![command], vec![filed], vec![threaded], vec![other], vec![last]] {
            assert_eq!(claim(&history, &agent).0, expected);
            history.db().unwrap().execute("UPDATE person_pending SET state='delivered' WHERE state='delivering'", []).unwrap();
        }
        let kept: Option<i64> = history.db().unwrap()
            .query_row("SELECT in_reply_to FROM journal WHERE id=?1", [threaded], |r| r.get(0)).unwrap();
        assert_eq!(kept, Some(earlier));
    }

    #[test]
    fn long_busy_periods_do_not_expire_bot_tasks_or_delay_admission() {
        let (dir, history) = journal(&["Alpha"]);
        let first = admit(&history, "alpha-id", body("first"), &[]).unwrap();
        let second = admit(&history, "alpha-id", body("second"), &[]).unwrap();
        {
            let db = history.db().unwrap();
            // Reproduce 40 minutes and 3m36s of prior work without sleeping.
            db.execute(
                "UPDATE person_pending SET created_at_ms=?1-CASE WHEN task=?2 THEN 2400000 ELSE 216000 END",
                params![history::now(), first],
            ).unwrap();
        }
        drop(history);
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let start = std::time::Instant::now();
        let third = admit(&history, "alpha-id", body("third"), &[]).unwrap();
        let elapsed = start.elapsed();
        eprintln!("admission behind 40m and 3m36s backlog: {elapsed:?}");
        assert!(elapsed < std::time::Duration::from_secs(2));
        for task in [first, second, third] {
            {
                let db = history.db().unwrap();
                assert_eq!(History::expire_stale_person_pending(&db).unwrap(), 0);
                assert_eq!(History::pending_person_messages(&db).unwrap()[0].task, task);
                assert_eq!(status_row(&db, "alpha-id", task).unwrap()["state"], "pending");
            }
            assert!(cancel_pending(&history, "alpha-id", task).unwrap());
        }
    }

    #[test]
    fn cancellation_and_pre_write_effects_exclude_each_other_across_restart() {
        let (dir, history) = journal(&["Alpha"]);
        let first = admit(&history, "alpha-id", body("cancel"), &[]).unwrap();
        assert!(cancel_pending(&history, "alpha-id", first).unwrap());
        assert!(!begin_effects(&history, first).unwrap());

        let task = admit(&history, "alpha-id", body("stage"), &[]).unwrap();
        assert!(begin_effects(&history, task).unwrap());
        assert!(!cancel_pending(&history, "alpha-id", task).unwrap());
        drop(history);
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        assert!(!cancel_pending(&history, "alpha-id", task).unwrap());
        assert!(begin_effects(&history, task).unwrap());
        let mut db = history.db().unwrap();
        let head = History::pending_person_messages(&db).unwrap().remove(0);
        assert_eq!(head.task, task);
        assert!(History::claim_person_burst(&mut db, &head, false).unwrap().is_some());
    }

    #[test]
    fn concurrent_clients_claim_once_and_never_replay_interrupted_write() {
        let (dir, history) = journal(&["Alpha"]);
        let (a, b) = std::thread::scope(|s| {
            let send = || admit(&history, "alpha-id", body("a"), &[]).unwrap();
            let other = s.spawn(send);
            (send(), other.join().unwrap())
        });
        assert_eq!(a, b);
        {
            let mut db = history.db().unwrap();
            let head = History::pending_person_messages(&db).unwrap().remove(0);
            let (batch, _) = History::claim_person_burst(&mut db, &head, false)
                .unwrap()
                .unwrap();
            assert!(
                History::claim_person_burst(&mut db, &head, false)
                    .unwrap()
                    .is_none()
            );
            History::release_person_burst(&mut db, &batch, None, None).unwrap();
            assert!(
                History::claim_person_burst(&mut db, &head, false)
                    .unwrap()
                    .is_some()
            );
        }
        assert!(!cancel_pending(&history, "alpha-id", a).unwrap());
        drop(history);
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        assert_eq!(admit(&history, "alpha-id", body("a"), &[]).unwrap(), a);
        {
            let mut db = history.db().unwrap();
            let head = History::pending_person_messages(&db).unwrap().remove(0);
            assert_eq!(head.task, a);
            assert!(
                History::claim_person_burst(&mut db, &head, false)
                    .unwrap()
                    .is_some()
            );
            db.execute("UPDATE person_pending SET dispatch_ms=1 WHERE task=?1", [a])
                .unwrap();
        }
        drop(history);
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        assert_eq!(admit(&history, "alpha-id", body("a"), &[]).unwrap(), a);
        let db = history.db().unwrap();
        assert!(History::pending_person_messages(&db).unwrap().is_empty());
        assert_eq!(
            db.query_row("SELECT state FROM journal WHERE id=?1", [a], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "unconfirmed"
        );
    }
}

#[cfg(test)]
#[test]
fn legacy_handoff_requires_identity_and_never_resends_the_wrapped_prompt() {
    let (_dir, history) = bots::testing::journal(&["Alpha"]);
    let key = bots::testing::session(&history, "Alpha", "t2");
    let task: i64 = history.db().unwrap().query_row(
        "UPDATE journal SET text=?1 WHERE launch_key=?2 RETURNING id",
        params!["Standing instructions for this whole conversation:\nfixture\n\nMy first message:\nHandoff\n\nCurrent user message:\nhello", key],
        |r|r.get(0)).unwrap();
    let message = |id: Option<i64>| {
        serde_json::from_value(json!({
        "text":"hello","client_message_id":"durable-id","legacy_created_ms":1,"legacy_task_id":id
    })).unwrap()
    };
    assert!(matches!(
        admit(&history, "alpha-id", message(None), &[]),
        Err(ApiError::Conflict(_))
    ));
    assert_eq!(
        admit(&history, "alpha-id", message(Some(task)), &[]).unwrap(),
        task
    );
    let mut second: Message = message(Some(task));
    second.client_message_id = Some("different-id".into());
    assert!(matches!(
        admit(&history, "alpha-id", second, &[]),
        Err(ApiError::Conflict(_))
    ));
    assert_eq!(
        admit(&history, "alpha-id", message(None), &[]).unwrap(),
        task
    );
    assert!(
        History::pending_person_messages(&history.db().unwrap())
            .unwrap()
            .is_empty()
    );
}

#[cfg(test)]
#[test]
fn separates_dispatch_and_first_actual_reply_and_refuses_ambiguous_migration() {
    let (_dir, history) = bots::testing::journal(&["Alpha"]);
    let key = bots::testing::session(&history, "Alpha", "t1");
    let message = |only: bool| {
        serde_json::from_value(json!({
            "text":"hello","client_message_id":"fixture-id","reconcile_only":only
        }))
        .unwrap()
    };
    assert!(matches!(
        admit(&history, "alpha-id", message(true), &[]),
        Err(ApiError::Conflict(_))
    ));
    let task = admit(&history, "alpha-id", message(false), &[]).unwrap();
    let db = history.db().unwrap();
    db.execute(
        "UPDATE person_pending SET created_at_ms=1000, dispatch_ms=1050 WHERE task=?1",
        [task],
    )
    .unwrap();
    let reply = |source: &str, at: i64| {
        let id:i64 = db.query_row(
            "INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,detail,at_ms)
             SELECT launch_key,core_id,address,created_ms,agent,'reply','saved','test',?2,?3 FROM journal
             WHERE launch_key=?1 RETURNING id",params![key,source,at],|r|r.get(0)).unwrap();
        db.execute(
            "INSERT INTO journal_reply_links(reply_id,task_id) VALUES(?1,?2)",
            params![id, task],
        )
        .unwrap();
    };
    reply("fast_desk", 1020);
    assert!(status_row(&db, "alpha-id", task).unwrap()["first_reply_ms"].is_null());
    assert!(status_row(&db, "alpha-id", task).unwrap()["task_status"].is_object());
    reply("agent", 2400);
    reply("agent", 2500);
    assert_eq!(db.query_row("SELECT count(*) FROM journal_reply_links WHERE task_id=?1",[task],
        |r|r.get::<_,i64>(0)).unwrap(),3);
    assert!(status_row(&db, "alpha-id", task).unwrap()["task_status"].is_null());
    let status = status_row(&db, "alpha-id", task).unwrap();
    assert_eq!(status["queue_to_dispatch_ms"], 50);
    assert_eq!(status["first_reply_ms"], 1400);
    assert!(status_row(&db, "another-bot", task).is_err());
}

#[cfg(test)]
#[test]
fn bot_thread_follows_replacement_without_pinning_the_quoted_core() {
    let (_dir, history) = bots::testing::journal(&["Alpha", "Beta"]);
    let key = bots::testing::session(&history, "Alpha", "t1");
    let root: i64 = {
        let db = history.db().unwrap();
        history::publish_reply_on(&db, &key, "agent", "original", None).unwrap();
        db.query_row("SELECT id FROM journal WHERE reply_for=?1", [&key], |r| r.get(0)).unwrap()
    };
    let message = || serde_json::from_value(json!({
        "text":"follow up","client_message_id":"thread-fixture","reply_to":{"core":"core","id":root}
    })).unwrap();
    assert!(matches!(admit(&history, "beta-id", message(), &[]), Err(ApiError::NotFound)));
    let task = admit(&history, "alpha-id", message(), &[]).unwrap();
    let replacement = bots::testing::session(&history, "Alpha", "t2");
    let db = history.db().unwrap();
    let head = History::pending_person_messages(&db).unwrap().remove(0);
    assert!(head.core_id.is_empty() && head.prompt.contains("original"));
    db.execute("UPDATE journal SET address='t2',core_id='core',created_ms=42,state='sent' WHERE id=?1", [task]).unwrap();
    history::publish_reply_on(&db, &replacement, "agent", &format!("[reply-to:{task}] answer"), None).unwrap();
    let thread = History::direct_thread(&db, "core", "t1", 42, root, None).unwrap().unwrap();
    let page = json!(thread);
    assert_eq!(page["items"][0]["id"], task);
    assert_eq!(page["items"][0]["thread_session"]["address"], "t1");
    assert_eq!(page["items"][1]["reply_to_id"], task);
    drop(db);
    let pinned = |source| serde_json::from_value(json!({
        "text":"pinned","client_message_id":"cross-core","expected_core":"replacement",
        "reply_to":{"core":source,"id":root}
    })).unwrap();
    assert!(matches!(admit(&history, "alpha-id", pinned("replacement"), &[]), Err(ApiError::NotFound)));
    let second = admit(&history, "alpha-id", pinned("core"), &[]).unwrap();
    let destination: String = history.db().unwrap().query_row(
        "SELECT core_id FROM person_pending WHERE task=?1", [second], |r| r.get(0)).unwrap();
    assert_eq!(destination, "replacement");
}

#[cfg(test)]
#[test]
fn choice_reply_durably_enqueues_closes_card_atomically_and_is_idempotent() {
    let (_dir, history) = bots::testing::journal(&["Alpha"]);
    let key = bots::testing::session(&history, "Alpha", "t1");
    let bot = bots::testing::bot(&history, "Alpha");
    let reply_text = "Choose how to proceed:\n\n```choices\nKeep the old lease?\n- Keep it\n- Replace it\ndefault: Keep it\ndeadline: 30m\n```\n\n```choices\nEnable auto-backup?\n- Yes\n- No\n```";
    let reply: i64 = {
        let db = history.db().unwrap();
        history::publish_reply_on(&db, &key, "agent", reply_text, None).unwrap();
        db.query_row("SELECT id FROM journal WHERE reply_for=?1", [&key], |r| r.get(0)).unwrap()
    };
    let set = bots::Settings::default();
    bots::testing::at(&history, history::now(), &set, |ctx| {
        assert_eq!(bots::card_life::record(ctx, &bot, &key, reply, reply_text).unwrap(), 2);
        ctx.db
            .execute(
                "INSERT INTO bot_card_defaults (bot,launch_key,reply,card,question,option,minutes,due_ms,state,posted_ms,created_ms)
                 VALUES (?1,?2,?3,0,'Keep the old lease?','Keep it',30,?4,'waiting',?5,?5)",
                params![bot.id, key, reply, history::now() + 1_800_000, history::now()],
            )
            .unwrap();
        Ok(())
    });
    let payload = json!({
        "text": "Keep it",
        "client_message_id": "choice-click-1",
        "reply_to": {"core": "core", "id": reply},
        "choice_reply": {
            "card": 0,
            "card_key": "picked.1",
            "quote": "Alpha: Keep the old lease?"
        }
    });
    let task = admit(&history, "alpha-id", serde_json::from_value(payload.clone()).unwrap(), &[]).unwrap();
    // Idempotent retry returns the exact same task ID without inserting a second task.
    assert_eq!(
        admit(&history, "alpha-id", serde_json::from_value(payload).unwrap(), &[]).unwrap(),
        task
    );
    {
        let db = history.db().unwrap();
        let pending = History::pending_person_messages(&db).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].task, task);
        assert!(pending[0].prompt.contains("In reply to “Alpha: Keep the old lease?”\nKeep it"), "{}", pending[0].prompt);
        let (j_text, in_reply_to, excerpt): (String, Option<i64>, Option<String>) = db
            .query_row("SELECT text,in_reply_to,reply_excerpt FROM journal WHERE id=?1", [task], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(j_text, "In reply to “Alpha: Keep the old lease?”\nKeep it");
        assert_eq!(in_reply_to, Some(reply));
        assert_eq!(excerpt.as_deref(), Some("Alpha: Keep the old lease?"));
        let states: Vec<(i64, String)> = db
            .prepare("SELECT card,state FROM bot_cards WHERE reply=?1 ORDER BY card")
            .unwrap()
            .query_map([reply], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(states, vec![(0, "answered".into()), (1, "open".into())]);
        let default_state: String = db
            .query_row("SELECT state FROM bot_card_defaults WHERE reply=?1 AND card=0", [reply], |r| r.get(0))
            .unwrap();
        assert_eq!(default_state, "answered");
        // Mark the task delivered to the session and verify card_life::evaluate does NOT falsely close sibling card 1.
        db.execute("UPDATE journal SET core_id='core',address='t1',created_ms=42,state='sent' WHERE id=?1", [task]).unwrap();
    }
    bots::testing::at(&history, history::now(), &set, |ctx| {
        assert_eq!(bots::card_life::evaluate(ctx).unwrap(), 0);
        Ok(())
    });
    let sibling_state: String = history
        .db()
        .unwrap()
        .query_row("SELECT state FROM bot_cards WHERE reply=?1 AND card=1", [reply], |r| r.get(0))
        .unwrap();
    assert_eq!(sibling_state, "open");
}

#[cfg(test)]
#[test]
fn choice_reply_validates_payload_and_closes_without_ordinal_via_quote() {
    let (_dir, history) = bots::testing::journal(&["Alpha"]);
    let key = bots::testing::session(&history, "Alpha", "t1");
    let bot = bots::testing::bot(&history, "Alpha");
    let reply_text = "```choices\nShip now?\n- Yes\n- No\n```";
    let reply: i64 = {
        let db = history.db().unwrap();
        history::publish_reply_on(&db, &key, "agent", reply_text, None).unwrap();
        db.query_row("SELECT id FROM journal WHERE reply_for=?1", [&key], |r| r.get(0)).unwrap()
    };
    let set = bots::Settings::default();
    bots::testing::at(&history, history::now(), &set, |ctx| {
        assert_eq!(bots::card_life::record(ctx, &bot, &key, reply, reply_text).unwrap(), 1);
        Ok(())
    });
    // Reject negative card ordinal and empty card_key.
    let bad_card: Message = serde_json::from_value(json!({
        "text": "Yes", "client_message_id": "bad-1", "choice_reply": {"card": -1}
    })).unwrap();
    assert!(admit(&history, "alpha-id", bad_card, &[]).is_err());
    let bad_key: Message = serde_json::from_value(json!({
        "text": "Yes", "client_message_id": "bad-2", "choice_reply": {"card_key": "  "}
    })).unwrap();
    assert!(admit(&history, "alpha-id", bad_key, &[]).is_err());
    // Quote-only choice_reply (no ordinal, no reply_to) still closes the open card atomically.
    let ok: Message = serde_json::from_value(json!({
        "text": "Yes",
        "client_message_id": "quote-only-1",
        "choice_reply": {"card_key": "picked.inferred", "quote": "Alpha: Ship now?"}
    })).unwrap();
    let task = admit(&history, "alpha-id", ok, &[]).unwrap();
    assert!(task > 0);
    let state: String = history
        .db()
        .unwrap()
        .query_row("SELECT state FROM bot_cards WHERE reply=?1 AND card=0", [reply], |r| r.get(0))
        .unwrap();
    assert_eq!(state, "answered");
}

#[cfg(test)]
#[test]
fn choice_reply_targeting_closed_card_does_not_close_sibling_with_same_question() {
    let (_dir, history) = bots::testing::journal(&["Alpha"]);
    let key = bots::testing::session(&history, "Alpha", "t1");
    let bot = bots::testing::bot(&history, "Alpha");
    let reply_text = "```choices\nProceed?\n- Yes\n- No\n```\n\n```choices\nProceed?\n- Yes\n- No\n```";
    let reply: i64 = {
        let db = history.db().unwrap();
        history::publish_reply_on(&db, &key, "agent", reply_text, None).unwrap();
        db.query_row("SELECT id FROM journal WHERE reply_for=?1", [&key], |r| r.get(0)).unwrap()
    };
    let set = bots::Settings::default();
    bots::testing::at(&history, history::now(), &set, |ctx| {
        assert_eq!(bots::card_life::record(ctx, &bot, &key, reply, reply_text).unwrap(), 2);
        Ok(())
    });
    let first: Message = serde_json::from_value(json!({
        "text": "Yes",
        "client_message_id": "dup-card-0-first",
        "reply_to": {"core": "core", "id": reply},
        "choice_reply": {"card": 0, "card_key": "picked.0", "quote": "Alpha: Proceed?"}
    })).unwrap();
    assert!(admit(&history, "alpha-id", first, &[]).unwrap() > 0);
    // A second message targeting the already-answered card 0 must not fall through to quote-match open sibling card 1.
    let second: Message = serde_json::from_value(json!({
        "text": "Yes",
        "client_message_id": "dup-card-0-second",
        "reply_to": {"core": "core", "id": reply},
        "choice_reply": {"card": 0, "card_key": "picked.0", "quote": "Alpha: Proceed?"}
    })).unwrap();
    assert!(admit(&history, "alpha-id", second, &[]).unwrap() > 0);
    let db = history.db().unwrap();
    let states: Vec<(i64, String)> = db
        .prepare("SELECT card,state FROM bot_cards WHERE reply=?1 ORDER BY card")
        .unwrap()
        .query_map([reply], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(states, vec![(0, "answered".into()), (1, "open".into())]);
}

/// Only the roster and Core are simulated. The browser uploads to the actual HTTP
/// handlers, then quits before the desk runs. No agent or external account is used.
#[cfg(test)]
#[tokio::test]
#[ignore = "requires Node and Playwright Chromium"]
async fn bot_messages_browser() {
    let (dir, history) = bots::testing::journal(&["Alpha"]);
    let launch = bots::testing::session(&history, "Alpha", "t1");
    let root: i64 = {
        let db = history.db().unwrap();
        history::publish_reply_on(&db, &launch, "agent", "original", None).unwrap();
        db.query_row("SELECT id FROM journal WHERE reply_for=?1", [&launch], |r| r.get(0)).unwrap()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut workspace = crate::steer_turn_tests::test_workspace(dir.path().join("unused.sock"), history.clone());
    workspace.port = address.port();
    let server = tokio::spawn(async move {
        axum::serve(listener, crate::workspace_router(workspace)).await.unwrap();
    });
    let result = tokio::process::Command::new("node")
        .arg("tests/bot-queue-browser.mjs")
        .arg(format!("http://{address}"))
        .arg(root.to_string())
        .kill_on_drop(true)
        .status().await.unwrap();
    server.abort();
    assert!(result.success());
    let db = history.db().unwrap();
    let states = db.prepare("SELECT state, requested_model FROM person_pending ORDER BY task").unwrap()
        .query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(states, [("cancelled".into(),"model1".into()), ("pending".into(),"model2".into()), ("pending".into(),"model3".into())]);
    let data: Vec<u8> = db.query_row("SELECT data FROM direct_task_files", [], |r| r.get(0)).unwrap();
    assert_eq!(data, b"fixture bytes");
}
