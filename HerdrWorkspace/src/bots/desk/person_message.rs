use super::{CompletionLaunch, Terminal, Workspace, completion_launch, start_configured};
use crate::{StoreError, bots, groups::Upload};
use rusqlite::{OptionalExtension, params};

pub(super) struct Request {
    owner: String,
    pub(super) created_at_ms: i64,
    template: Option<String>,
    model: Option<String>,
    // Snapshot even for independent pins so a later switch invalidates this request.
    fallback: Option<bots::quota_fallback::Target>,
}

/// How many sessions one message may start. A program that never stays up would otherwise be started for it for good.
pub(super) const MAX_STARTS: i64 = 3;
pub(super) const GAVE_UP: &str = "The bot's program was started 3 times for this message and did not stay up, so the message was not sent. Check the bot's program, then send the message again.";

/// How many sessions were started for this message so far. The count outlives a restart of the workspace.
/// `rules::give_up` deletes it once the message is settled.
fn starts(w: &Workspace, task: i64) -> Result<i64, StoreError> {
    Ok(w.history
        .reader()?
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='person_starts:'||?1",
            [task],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

fn count_start(w: &Workspace, task: i64) -> Result<(), StoreError> {
    w.history.db()?.execute(
        "INSERT INTO bot_state(key,value) VALUES('person_starts:'||?1,'1')
         ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1",
        [task],
    )?;
    Ok(())
}

pub(super) enum Hold {
    Wait(String),
    Failed(&'static str),
}

fn hold(reason: &str) -> Hold {
    Hold::Wait(reason.to_owned())
}

pub(super) fn wait(w: &Workspace, task: i64, reason: &str) {
    if let Ok(db) = w.history.db() {
        let _ = db.execute(
            "UPDATE journal SET detail=?2 WHERE id=?1 AND state='pending' AND detail IS NOT ?2
             AND EXISTS (SELECT 1 FROM person_pending WHERE task=?1 AND state='pending')",
            params![task, reason],
        );
    }
}

pub(super) fn files(w: &Workspace, task: i64) -> Result<Vec<Upload>, StoreError> {
    let db = w.history.reader()?;
    let mut stmt =
        db.prepare("SELECT name,data FROM direct_task_files WHERE task_id=?1 ORDER BY id")?;
    Ok(stmt
        .query_map([task], |row| {
            Ok(Upload {
                name: row.get(0)?,
                data: row.get::<_, Vec<u8>>(1)?.into(),
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

impl Request {
    pub(super) fn load(w: &Workspace, task: i64) -> Result<Option<Self>, StoreError> {
        let db = w.history.reader()?;
        let mut request = db.query_row(
            "SELECT bot,requested_template,requested_model,created_at_ms FROM person_pending WHERE task=?1 AND bot_message=1",
            [task], |r| Ok(Self { owner:r.get(0)?, template:r.get(1)?, model:r.get(2)?, created_at_ms:r.get(3)?, fallback: None }),
        ).optional()?;
        // A confirmed switch applies to this bot's usual messages, never a request
        // explicitly pinned to a different template or model. Keep the saved pins intact.
        if let Some(req) = &mut request
            && let Some(record) = bots::quota_fallback::active(&db, &req.owner)
            && record.preference == Some(bots::quota_fallback::Preference::Continue)
            && let Some(target) = record.to
        {
            let usual = req.template.as_ref().is_none_or(|t| t == &record.from.template)
                && req.model.as_ref().is_none_or(|m| m == &record.from.model
                    || (m == "@provider-default" && record.from.model.is_empty()));
            // The desktop queue can pin a managed account different from the
            // directory template. Continue covers that exact failed selection,
            // never a sibling account or another model on the same account.
            let repeated = !usual && req.template.as_ref() == Some(&record.provider)
                && record.failed_task.is_some() && db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM person_pending p JOIN journal j ON j.id=p.task
                     WHERE p.task=?1 AND p.bot=?2 AND p.bot_message=1 AND p.state='delivered'
                       AND j.task_origin='user' AND j.detail IS NOT 'quota_choice'
                       AND p.requested_template=?3 AND p.requested_model IS ?4)",
                    params![record.failed_task, req.owner, req.template, req.model], |r| r.get::<_, bool>(0),
                )?;
            if usual || repeated {
                req.template = Some(target.template.clone());
                // An empty fallback model clears the primary override on a fresh launch.
                req.model = Some(target.model.clone());
            }
            req.fallback = Some(target);
        }
        Ok(request)
    }

    fn current(&self, w: &Workspace, task: i64) -> Result<bots::Bot, Hold> {
        let db = w
            .history
            .reader()
            .map_err(|_| hold("Waiting for storage."))?;
        let mut bot = bots::one(&db, &self.owner)
            .map_err(|_| hold("Waiting for the bot directory."))?
            .ok_or(Hold::Failed("This bot was removed."))?;
        if bot.sleeping {
            return Err(hold("Waiting for the bot to wake."));
        }
        if bots::quota_fallback::held(&db, &bot.id)
            || bots::quota_fallback::active(&db, &bot.id).and_then(|r| r.to) != self.fallback
        {
            return Err(hold("Waiting for the selected model’s quota."));
        }
        let pending = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM person_pending WHERE bot=?1 AND task=?2 AND state='pending')",
            params![self.owner, task], |r| r.get::<_,bool>(0),
        ).unwrap_or(false);
        if !pending {
            return Err(hold("Waiting for the queue."));
        }
        if let Some(t) = &self.template {
            bot.template.clone_from(t);
        }
        if let Some(m) = &self.model {
            bot.model.clone_from(m);
        }
        Ok(bot)
    }

    fn matches_model(&self, w: &Workspace, agent: &Terminal) -> Result<bool, Hold> {
        let Some(model) = self.model.as_deref().filter(|m| !m.is_empty()) else {
            return Ok(true);
        };
        let db = w
            .history
            .reader()
            .map_err(|_| hold("Waiting for model information."))?;
        let actual: Option<String> = db
            .query_row(
                // A provider default is a launch choice. Codex can report a concrete
                // session model even when the launch had no model override.
                "SELECT coalesce(CASE WHEN ?2 != '@provider-default' THEN codex_session_model END,
                                 json_extract(launch_runtime,'$.model_id'))
                 FROM journal WHERE launch_key=?1",
                params![agent.launch_key(), model],
                |r| r.get(0),
            )
            .map_err(|_| hold("Waiting for model information."))?;
        Ok(actual.as_deref() == (model != "@provider-default").then_some(model))
    }

    fn matches(&self, w: &Workspace, agent: &Terminal) -> Result<bool, Hold> {
        if self.template.as_deref().is_some_and(|t| {
            agent.template.as_deref().is_none_or(|actual| {
                actual != t
                    && (t.starts_with("swarmhub-")
                        || actual.strip_prefix("swarmhub-") != Some(t))
            })
        }) {
            return Ok(false);
        }
        self.matches_model(w, agent)
    }

    pub(super) fn begin_effects(&self, w: &Workspace, task: i64) -> Result<(), Hold> {
        if crate::bot_messages::begin_effects(&w.history, task).unwrap_or(false) {
            Ok(())
        } else {
            Err(hold("Waiting for the queue."))
        }
    }

    pub(super) async fn resolve(
        &self,
        w: &Workspace,
        core: &str,
        task: i64,
    ) -> Result<Terminal, Hold> {
        let bot = self.current(w, task)?;
        let mut agents = super::agents_of(w, &bot)
            .await
            .map_err(|_| hold("Waiting for Herdr Core."))?;
        match completion_launch(w, core, &agents, &bot.id)
            .map_err(|_| hold("Waiting for the bot session."))?
        {
            CompletionLaunch::Unmapped => Err(hold("Waiting for a unique bot session.")),
            CompletionLaunch::Absent => {
                let bot = self.current(w, task)?;
                // Every message that lost its session comes back here for a new one, however that session ended.
                if starts(w, task).map_err(|_| hold("Waiting for storage."))? >= MAX_STARTS {
                    return Err(Hold::Failed(GAVE_UP));
                }
                self.begin_effects(w, task)?;
                let started = start_configured(w, &bot, None, true).await;
                // Only a program that ran counts. Any other refusal can pass by itself or needs the person (another
                // start in progress, no free place, Core away, a missing sign-in), and the message waits for that.
                let ran = match &started {
                    Ok(_) => true,
                    Err(why) => why == crate::agent::claude_stream::NOT_STARTED,
                };
                if ran {
                    count_start(w, task).map_err(|_| hold("Waiting for storage."))?;
                }
                started.map_err(|e| hold(&format!("Waiting to start the bot. {e}")))
            }
            CompletionLaunch::Current(i) => {
                let agent = crate::dispatch::structured::reconcile_terminal(
                    &w.history,
                    agents.swap_remove(i),
                );
                let Some(key) = agent.launch_key() else {
                    return Err(hold("Waiting for the launch identity."));
                };
                crate::fast_desk::observe_wait(w, task, &agent);
                if w.approvals.waits_on(key).unwrap_or(true)
                    || agent.status.as_ref().is_some_and(|s| s.state == "blocked")
                {
                    return Err(hold("Waiting for approval or a terminal decision."));
                }
                // Signal on the desk kick, before taking the delivery gate (the guard
                // takes that gate itself). A requested model switch can also be waiting.
                if agent.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "working" | "running")) {
                    let (bg_due, human_due) = w.history.reader().ok().map_or((false, false), |db| {
                        if super::latest_turn_replied(&db, key) {
                            return (false, false);
                        }
                        let human = super::super::turn_guard::due_human_waiter(&db, core, &bot.id, &agent)
                            .is_ok_and(|head| head.is_some_and(|(id, _)| id == task));
                        let bg = !human
                            && super::super::turn_guard::due_waiter(&db, core, &bot.id, &agent)
                                .is_ok_and(|head| head.is_some_and(|(id, _)| id == task));
                        (bg, human)
                    });
                    if (bg_due || human_due) && super::effectively_working(w, &agent).await {
                        if bg_due {
                            if crate::antigravity_agent::working(&agent) {
                                super::super::turn_guard::preempt_antigravity_background_turn(w, core, &bot.id, &agent).await;
                            } else {
                                super::super::turn_guard::preempt_background_turn_if_working(w, core, &agent).await;
                            }
                        } else if human_due {
                            super::super::turn_guard::nudge_human_turn_if_working(w, core, &bot.id, &agent).await;
                        }
                    }
                }
                let effective_bot = if self.template.is_none() {
                    w.history
                        .reader()
                        .ok()
                        .map_or_else(|| bot.clone(), |db| bots::quota_fallback::launch_as(&db, &bot))
                } else {
                    bot.clone()
                };
                let explicit_match = self.matches(w, &agent)?;
                let templates = if explicit_match {
                    let configured_mismatch = self.template.is_none()
                        && !effective_bot.template.is_empty()
                        && agent
                            .template
                            .as_deref()
                            .is_some_and(|actual| actual != effective_bot.template);
                    if !configured_mismatch {
                        return Ok(agent);
                    }
                    let Ok(templates) = w.templates().await else {
                        return Ok(agent);
                    };
                    let catalog = crate::runtimes::Catalog::load(w.history.file());
                    let Some(resolved) = super::bot_template(&effective_bot, &templates, &catalog)
                    else {
                        return Ok(agent);
                    };
                    if agent.template.as_deref() == Some(resolved.name.as_str()) {
                        return Ok(agent);
                    }
                    templates
                } else {
                    // Validate the replacement before retiring a usable launch. Re-read the exact
                    // incarnation under the same lock used by task delivery and /end-if-idle.
                    w.templates()
                        .await
                        .map_err(|_| hold("Waiting for model information."))?
                };
                let catalog = crate::runtimes::Catalog::load(w.history.file());
                let target = super::bot_template(&effective_bot, &templates, &catalog)
                    .ok_or_else(|| hold("Waiting for the selected template."))?;
                if self.model.as_deref().is_some_and(|m| {
                    !m.is_empty() && m != "@provider-default"
                        && !catalog.model_target(target).is_some_and(|t| t.accepts(m))
                }) {
                    return Err(hold("Waiting for the selected model."));
                }
                let _turn = crate::task_turn(w, &agent.address, agent.created_ms).await;
                let mut agents = super::agents_of(w, &bot)
                    .await
                    .map_err(|_| hold("Waiting for Herdr Core."))?;
                crate::dispatch::structured::reconcile_terminals(&w.history, &mut agents);
                let live = agents
                    .iter()
                    .find(|a| {
                        a.address == agent.address
                            && a.created_ms == agent.created_ms
                            && a.launch_key() == agent.launch_key()
                    })
                    .ok_or_else(|| hold("Waiting for the current launch."))?;
                let key = live
                    .launch_key()
                    .ok_or_else(|| hold("Waiting for the launch identity."))?;
                let template_matches = if self.template.is_some() {
                    live.template.as_deref() == Some(target.name.as_str())
                } else {
                    effective_bot.template.is_empty()
                        || live
                            .template
                            .as_deref()
                            .is_none_or(|actual| actual == target.name)
                };
                let live_matches = template_matches && self.matches_model(w, live)?;
                if live_matches {
                    return Ok(live.clone());
                }
                if !crate::rollover_idle(w, live).await {
                    return Err(hold(
                        "Model switch waiting for the current turn to finish.",
                    ));
                }
                // Human-first model switch: helpers run in independent terminals and
                // survive parent session rollover undisturbed, so once the parent itself
                // is idle with no pending approvals or deliveries, retire it immediately
                // and launch the requested model/provider instead of starving or
                // delivering to the wrong model.
                match crate::check_human_rollover(w, core, live, key) {
                    Ok(()) => {}
                    Err(crate::ApiError::Conflict(detail)) if detail.contains("pending delivery") => {
                        return Err(hold("Model switch waiting for pending delivery to finish."));
                    }
                    Err(crate::ApiError::Conflict(_)) => {
                        return Err(hold("Waiting for approval or a terminal decision."));
                    }
                    Err(_) => {
                        return Err(hold(
                            "Model switch waiting for work or approvals to finish.",
                        ));
                    }
                }
                let current_bot = self.current(w, task)?;
                self.begin_effects(w, task)?;
                w.end_agent(live)
                    .await
                    .map_err(|_| hold("Waiting for the current session to end."))?;
                w.drafts.clear_steps(key);
                super::replaced_session(w, &current_bot);
                Err(hold("Starting the selected model."))
            }
        }
    }

    pub(super) async fn ready(
        &self,
        w: &Workspace,
        _core: &str,
        agent: &Terminal,
        task: i64,
    ) -> Result<(), &'static str> {
        let reconciled = crate::dispatch::structured::reconcile_terminal(&w.history, agent.clone());
        let agent = &reconciled;
        self.current(w, task)
            .map_err(|_| "Waiting for the bot to be available.")?;
        if !self.matches(w, agent).unwrap_or(false) {
            return Err("Waiting for the selected model.");
        }
        if agent.require_live().is_err() {
            return Err("Waiting for a live session.");
        }
        if agent
            .launch_key()
            .is_none_or(|key| w.approvals.waits_on(key).unwrap_or(true))
            || agent.status.as_ref().is_some_and(|s| s.state == "blocked")
        {
            return Err("Waiting for approval or a terminal decision.");
        }
        // Sending another turn to the same live launch only requires that no
        // active turn is still running (unlike retiring the launch in `resolve`).
        let ready = match agent.status.as_ref().map(|s| s.state.as_str()) {
            Some("idle" | "done") => true,
            None => {
                crate::warm::Start::of(&w.history, agent).warm
                    || agent.launch_key().is_some_and(|key| {
                        w.history.reader().is_ok_and(|db| super::latest_turn_replied(&db, key))
                    })
            }
            Some("working" | "running") => {
                let Some(key) = agent.launch_key() else {
                    return Err("Waiting for the current task to finish.");
                };
                let turn_replied = w
                    .history
                    .reader()
                    .is_ok_and(|db| super::latest_turn_replied(&db, key));
                let has_agent_draft = w.drafts.has_agent_draft(key).unwrap_or(true);
                turn_replied && !has_agent_draft && !super::effectively_working(w, agent).await
            }
            _ => false,
        };
        if !ready {
            return Err("Waiting for the current task to finish.");
        }
        Ok(())
    }
}
