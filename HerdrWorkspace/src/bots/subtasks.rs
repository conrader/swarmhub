//! Multi-bot parallel sub-task DAGs, autonomy-level plan approval, evidence + cross-provider
//! verification gate, and shared Goal Scratchpad (`bot_goal_subtasks`, `bot_goal_facts`).
//!
//! Every transition runs inside one SQLite transaction (`Ctx`), never talking to Herdr Core
//! directly. `bots::desk::tick` calls `dispatch_ready` and `expire_reviews` alongside `goals`.

use super::{
    Bot, Ctx, goals, notes, plans,
    rules::{About, Post, entry, post},
};
use crate::bot_agent_settings::Autonomy;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const MAX_PARALLEL_SUBTASKS: usize = 4;
pub(crate) const MAX_REVISION_ROUNDS: i64 = 2;
const REVIEW_TIMEOUT_MS: i64 = 600_000; // 10 minutes; timeout escalates, never auto-approves.
const MAX_OBJECTIVE_CHARS: usize = 2_000;
const MAX_SUMMARY_CHARS: usize = 4_000;
const MAX_FACT_CHARS: usize = 1_500;
const MAX_FACTS_PER_GOAL: i64 = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Evidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_stat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Subtask {
    pub id: i64,
    pub goal_id: i64,
    pub parent_bot: String,
    pub assignee_bot: String,
    pub assignee_name: String,
    pub assignee_provider: String,
    pub objective: String,
    pub expected_output: String,
    pub depends_on: Vec<i64>,
    pub verification_mode: String,
    pub mutating: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer_bot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer_name: Option<String>,
    pub review_provider: String,
    pub state: String,
    pub revision_round: i64,
    pub report_summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_verdict: Option<String>,
    pub review_notes: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    #[serde(skip)]
    pub outbox_id: Option<i64>,
    #[serde(skip)]
    pub review_outbox_id: Option<i64>,
    #[serde(skip)]
    pub review_deadline_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Fact {
    pub id: i64,
    pub goal_id: i64,
    pub author_bot: String,
    pub author_name: String,
    pub kind: String,
    pub key: String,
    pub content: String,
    pub created_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DelegateRequest {
    pub assignee: String,
    pub objective: String,
    #[serde(default)]
    pub expected_output: String,
    #[serde(default)]
    pub depends_on: Vec<i64>,
    #[serde(default)]
    pub verification_mode: Option<String>,
    #[serde(default)]
    pub mutating: bool,
    #[serde(default)]
    pub reviewer: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SubtaskReportRequest {
    pub subtask_id: i64,
    pub summary: String,
    #[serde(default)]
    pub blocked: bool,
    #[serde(default)]
    pub evidence: Option<Evidence>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SubtaskReviewRequest {
    pub subtask_id: i64,
    pub verdict: String,
    pub notes: String,
}

const SUBTASK_COLS: &str = "id,goal_id,parent_bot,assignee_bot,objective,expected_output,depends_on,verification_mode,mutating,reviewer_bot,state,revision_round,report_summary,evidence_json,review_verdict,review_notes,review_provider,assignee_provider,outbox_id,review_outbox_id,review_deadline_ms,created_ms,updated_ms";

fn read_subtask(db: &Connection, row: &Row<'_>) -> rusqlite::Result<Subtask> {
    let assignee_bot: String = row.get(3)?;
    let reviewer_bot: Option<String> = row.get(9)?;
    let depends_raw: String = row.get(6)?;
    let mutating: i64 = row.get(8)?;
    let evidence_raw: Option<String> = row.get(13)?;
    let assignee_name = super::name_of(db, &assignee_bot);
    let reviewer_name = reviewer_bot.as_deref().map(|id| super::name_of(db, id));
    Ok(Subtask {
        id: row.get(0)?,
        goal_id: row.get(1)?,
        parent_bot: row.get(2)?,
        assignee_bot,
        assignee_name,
        objective: row.get(4)?,
        expected_output: row.get(5)?,
        depends_on: serde_json::from_str(&depends_raw).unwrap_or_default(),
        verification_mode: row.get(7)?,
        mutating: mutating != 0,
        reviewer_bot,
        reviewer_name,
        state: row.get(10)?,
        revision_round: row.get(11)?,
        report_summary: row.get(12)?,
        evidence: evidence_raw.and_then(|s| serde_json::from_str(&s).ok()),
        review_verdict: row.get(14)?,
        review_notes: row.get(15)?,
        review_provider: row.get(16)?,
        assignee_provider: row.get(17)?,
        outbox_id: row.get(18)?,
        review_outbox_id: row.get(19)?,
        review_deadline_ms: row.get(20)?,
        created_ms: row.get(21)?,
        updated_ms: row.get(22)?,
    })
}

/// Identifies the AI provider family of a registered bot for distinct-provider verification.
pub(crate) fn provider_family(bot: &Bot) -> String {
    let template = bot.template.to_ascii_lowercase();
    let model = bot.model.to_ascii_lowercase();
    if template.contains("claude")
        || model.starts_with("claude")
        || matches!(model.as_str(), "sonnet" | "opus" | "haiku")
    {
        return "claude".into();
    }
    if template.contains("codex")
        || model.starts_with("gpt-")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
    {
        return "codex".into();
    }
    // Antigravity runs Gemini: the same provider as the retired Gemini CLI.
    if template.contains("gemini") || template.contains("antigravity") || model.starts_with("gemini") {
        return "gemini".into();
    }
    if template.contains("opencode") {
        return "opencode".into();
    }
    if !template.is_empty() {
        template
    } else {
        "unknown".into()
    }
}

fn provider_label(family: &str) -> &str {
    match family {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" => "Gemini",
        "opencode" => "OpenCode",
        other => other,
    }
}

fn find_bot_by_ref(db: &Connection, reference: &str) -> rusqlite::Result<Option<Bot>> {
    let trimmed = reference.trim();
    let bots = super::all(db)?;
    Ok(bots
        .into_iter()
        .find(|b| b.id.eq_ignore_ascii_case(trimmed) || b.name.eq_ignore_ascii_case(trimmed)))
}

/// Resolves a reviewer bot on a **distinct AI provider** from `assignee`.
/// Never allows self-review. Returns `Ok(None)` when auto-selecting and no distinct-provider bot
/// is registered on this server (caller escalates to the human rather than bypassing review).
pub(crate) fn select_distinct_reviewer(
    db: &Connection,
    assignee: &Bot,
    pinned: Option<&str>,
    lead_bot_id: &str,
) -> rusqlite::Result<Result<Option<Bot>, String>> {
    let assignee_provider = provider_family(assignee);
    if let Some(pinned) = pinned.map(str::trim).filter(|s| !s.is_empty()) {
        let Some(bot) = find_bot_by_ref(db, pinned)? else {
            return Ok(Err(format!("No registered bot named {:?} for reviewer.", pinned)));
        };
        if bot.id == assignee.id {
            return Ok(Err("A bot cannot review its own sub-task. Choose a reviewer on a distinct AI provider.".into()));
        }
        if !bot.takes_messages {
            return Ok(Err(format!("Reviewer bot {:?} does not accept messages.", bot.name)));
        }
        let rev_provider = provider_family(&bot);
        if rev_provider == assignee_provider {
            return Ok(Err(format!(
                "Cross-provider verification requires a reviewer on a distinct AI provider ({} cannot review {}).",
                provider_label(&rev_provider),
                provider_label(&assignee_provider),
            )));
        }
        return Ok(Ok(Some(bot)));
    }
    let candidates: Vec<Bot> = super::all(db)?
        .into_iter()
        .filter(|b| b.id != assignee.id && b.takes_messages && provider_family(b) != assignee_provider)
        .collect();
    if candidates.is_empty() {
        return Ok(Ok(None));
    }
    let preferred_provider = match assignee_provider.as_str() {
        "claude" => "codex",
        "codex" => "claude",
        "gemini" => "claude",
        "opencode" => "claude",
        _ => "claude",
    };
    let chosen = candidates
        .iter()
        .find(|b| provider_family(b) == preferred_provider && b.id != lead_bot_id)
        .or_else(|| candidates.iter().find(|b| provider_family(b) == preferred_provider))
        .or_else(|| candidates.iter().find(|b| b.id != lead_bot_id))
        .or_else(|| candidates.first())
        .cloned();
    Ok(Ok(chosen))
}

/// Lists all sub-tasks for `goal_id`, oldest first.
pub(crate) fn for_goal(db: &Connection, goal_id: i64) -> rusqlite::Result<Vec<Subtask>> {
    let mut stmt = db.prepare_cached(&format!(
        "SELECT {SUBTASK_COLS} FROM bot_goal_subtasks WHERE goal_id=?1 ORDER BY id"
    ))?;
    let rows = stmt.query_map([goal_id], |row| read_subtask(db, row))?;
    rows.collect()
}

/// Lists all shared scratchpad facts for `goal_id`, oldest first.
pub(crate) fn facts_for_goal(db: &Connection, goal_id: i64) -> rusqlite::Result<Vec<Fact>> {
    let mut stmt = db.prepare_cached(
        "SELECT id,goal_id,author_bot,kind,key,content,created_ms FROM bot_goal_facts WHERE goal_id=?1 ORDER BY id",
    )?;
    let rows = stmt.query_map([goal_id], |row| {
        let author_bot: String = row.get(2)?;
        Ok(Fact {
            id: row.get(0)?,
            goal_id: row.get(1)?,
            author_name: super::name_of(db, &author_bot),
            author_bot,
            kind: row.get(3)?,
            key: row.get(4)?,
            content: row.get(5)?,
            created_ms: row.get(6)?,
        })
    })?;
    rows.collect()
}

fn one(db: &Connection, id: i64) -> rusqlite::Result<Option<Subtask>> {
    db.query_row(
        &format!("SELECT {SUBTASK_COLS} FROM bot_goal_subtasks WHERE id=?1"),
        [id],
        |row| read_subtask(db, row),
    )
    .optional()
}

/// Resolves which active goal a bot participates in (either as lead owner or as an active specialist/reviewer).
pub(crate) fn active_goal_id_for_bot(db: &Connection, bot_id: &str) -> rusqlite::Result<Option<i64>> {
    if let Some(id) = db
        .query_row(
            "SELECT id FROM bot_goals WHERE bot=?1 AND state IN ('queued','running','waiting') ORDER BY id DESC LIMIT 1",
            [bot_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(Some(id));
    }
    db.query_row(
        "SELECT s.goal_id FROM bot_goal_subtasks s
         JOIN bot_goals g ON g.id=s.goal_id
         WHERE (s.assignee_bot=?1 OR s.reviewer_bot=?1)
           AND g.state IN ('queued','running','waiting')
         ORDER BY s.id DESC LIMIT 1",
        [bot_id],
        |row| row.get::<_, i64>(0),
    )
    .optional()
}

fn has_cycle(existing: &[(i64, Vec<i64>)], new_id: i64, new_deps: &[i64]) -> bool {
    let mut adj: BTreeMap<i64, Vec<i64>> = existing.iter().cloned().collect();
    adj.insert(new_id, new_deps.to_vec());
    let mut stack: Vec<i64> = new_deps.to_vec();
    let mut visited = BTreeSet::new();
    while let Some(node) = stack.pop() {
        if node == new_id {
            return true;
        }
        if visited.insert(node)
            && let Some(next) = adj.get(&node)
        {
            stack.extend(next.iter().copied());
        }
    }
    false
}

/// Lead bot delegates a specialist sub-task under its active server Goal.
/// Respects the lead bot's Autonomy level: `Careful` queues the plan for human approval first,
/// while `Balanced` and `Full` queue immediately for parallel dispatch.
pub(crate) fn delegate(
    ctx: &Ctx<'_>,
    lead: &Bot,
    req: DelegateRequest,
) -> rusqlite::Result<Result<String, String>> {
    let Some((goal_id, goal_state, plan_approval, max_subtasks)) = ctx
        .db
        .query_row(
            "SELECT id,state,plan_approval,max_subtasks FROM bot_goals
             WHERE bot=?1 AND state IN ('queued','running','waiting') ORDER BY id DESC LIMIT 1",
            [&lead.id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(Err("Only a bot with an active server-side goal can delegate sub-tasks.".into()));
    };
    let _ = goal_state;
    let objective = req.objective.trim();
    if objective.is_empty() || objective.chars().count() > MAX_OBJECTIVE_CHARS {
        return Ok(Err(format!(
            "Give the sub-task objective in at most {MAX_OBJECTIVE_CHARS} characters."
        )));
    }
    let expected_output = req.expected_output.trim();
    if expected_output.chars().count() > MAX_OBJECTIVE_CHARS {
        return Ok(Err(format!(
            "Keep expected_output within {MAX_OBJECTIVE_CHARS} characters."
        )));
    }
    let existing = for_goal(ctx.db, goal_id)?;
    if existing.len() as i64 >= max_subtasks {
        return Ok(Err(format!(
            "Goal #{goal_id} already reached its limit of {max_subtasks} sub-tasks."
        )));
    }
    let Some(assignee) = find_bot_by_ref(ctx.db, &req.assignee)? else {
        return Ok(Err(format!("No registered bot named {:?}.", req.assignee)));
    };
    if assignee.id == lead.id {
        return Ok(Err("Assign sub-tasks to another specialist bot, or spawn a helper via `helper_start`.".into()));
    }
    if !assignee.takes_messages {
        return Ok(Err(format!("Bot {:?} does not accept messages right now.", assignee.name)));
    }
    let verification_mode = req
        .verification_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if req.mutating { "command_check" } else { "prose" });
    if !matches!(verification_mode, "prose" | "command_check" | "artifact" | "peer_review") {
        return Ok(Err(
            "verification_mode must be 'prose', 'command_check', 'artifact', or 'peer_review'."
                .into(),
        ));
    }
    let existing_ids: BTreeSet<i64> = existing.iter().map(|s| s.id).collect();
    for dep in &req.depends_on {
        if !existing_ids.contains(dep) {
            return Ok(Err(format!(
                "Dependency sub-task #{dep} does not belong to goal #{goal_id}."
            )));
        }
    }
    let edges: Vec<(i64, Vec<i64>)> = existing
        .iter()
        .map(|s| (s.id, s.depends_on.clone()))
        .collect();
    // Placeholder negative ID cannot collide with existing positive IDs.
    if has_cycle(&edges, -1, &req.depends_on) {
        return Ok(Err("Sub-task dependencies would form a cycle.".into()));
    }
    let needs_review = req.mutating || verification_mode == "peer_review" || req.reviewer.is_some();
    let reviewer = if needs_review {
        match select_distinct_reviewer(ctx.db, &assignee, req.reviewer.as_deref(), &lead.id)? {
            Ok(bot) => bot,
            Err(why) => return Ok(Err(why)),
        }
    } else {
        None
    };

    let autonomy = crate::bot_agent_settings::for_bot(ctx.db, &lead.id)
        .map(|s| s.effective_autonomy())
        .unwrap_or(Autonomy::Careful);
    let requires_approval = autonomy == Autonomy::Careful && plan_approval != "approved";
    let initial_state = if requires_approval {
        "awaiting_approval"
    } else {
        "pending"
    };
    let assignee_provider = provider_family(&assignee);
    let review_provider = reviewer
        .as_ref()
        .map(provider_family)
        .unwrap_or_default();
    let deps_json = serde_json::to_string(&req.depends_on).unwrap_or_else(|_| "[]".into());
    let id: i64 = ctx.db.query_row(
        "INSERT INTO bot_goal_subtasks
         (goal_id,parent_bot,assignee_bot,objective,expected_output,depends_on,verification_mode,mutating,reviewer_bot,state,review_provider,assignee_provider,created_ms,updated_ms)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?13) RETURNING id",
        params![
            goal_id,
            lead.id,
            assignee.id,
            objective,
            expected_output,
            deps_json,
            verification_mode,
            i64::from(req.mutating),
            reviewer.as_ref().map(|b| b.id.as_str()),
            initial_state,
            review_provider,
            assignee_provider,
            ctx.now,
        ],
        |row| row.get(0),
    )?;
    if requires_approval {
        ctx.db.execute(
            "UPDATE bot_goals SET plan_approval='required',state='waiting',pause='blocked',
                    detail='Team plan awaits your approval before specialists start.',updated_ms=?2
             WHERE id=?1",
            params![goal_id, ctx.now],
        )?;
        let about = About {
            code: Some("goal"),
            ..About::default()
        };
        entry(
            ctx,
            &lead.id,
            "notice",
            &format!(
                "Goal #{goal_id} team plan awaits your approval: sub-task #{id} for {} ({}). Click Approve & Run to dispatch.",
                notes::line(&assignee.name),
                provider_label(&assignee_provider),
            ),
            about,
            true,
            true,
        )?;
    }
    let review_note = match (needs_review, &reviewer) {
        (true, Some(rev)) => format!(
            " Cross-provider reviewer: {} ({}).",
            notes::line(&rev.name),
            provider_label(&review_provider),
        ),
        (true, None) => " No distinct-provider reviewer is registered; mutating outcome will escalate to the person before finalization.".into(),
        (false, _) => String::new(),
    };
    let status_note = if requires_approval {
        "Paused awaiting the person's plan approval (`Asks first` autonomy)."
    } else {
        "Queued for parallel server dispatch."
    };
    Ok(Ok(format!(
        "Delegated sub-task #{id} under goal #{goal_id} to {} ({}). {status_note}{review_note}",
        notes::line(&assignee.name),
        provider_label(&assignee_provider),
    )))
}

/// Human approves a `Careful`-autonomy team plan, unblocking all `awaiting_approval` sub-tasks.
pub(crate) fn approve_plan(ctx: &Ctx<'_>, bot_id: &str) -> rusqlite::Result<Option<goals::Goal>> {
    let Some(goal_id) = ctx
        .db
        .query_row(
            "SELECT id FROM bot_goals WHERE bot=?1 AND state IN ('queued','running','waiting') AND plan_approval='required' ORDER BY id DESC LIMIT 1",
            [bot_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    ctx.db.execute(
        "UPDATE bot_goals SET plan_approval='approved',state='running',pause=NULL,
                detail='Team plan approved; dispatching specialists in parallel.',updated_ms=?2
         WHERE id=?1",
        params![goal_id, ctx.now],
    )?;
    ctx.db.execute(
        "UPDATE bot_goal_subtasks SET state='pending',updated_ms=?2
         WHERE goal_id=?1 AND state='awaiting_approval'",
        params![goal_id, ctx.now],
    )?;
    let about = About {
        code: Some("goal"),
        ..About::default()
    };
    entry(
        ctx,
        bot_id,
        "notice",
        &format!("Goal #{goal_id} team plan approved. Dispatching specialist sub-tasks."),
        about,
        false,
        false,
    )?;
    goals::latest(ctx.db, bot_id)
}

/// Dispatches all ready DAG sub-tasks in parallel (up to `MAX_PARALLEL_SUBTASKS` active per goal).
pub(crate) fn dispatch_ready(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    let pending: Vec<Subtask> = ctx
        .db
        .prepare_cached(&format!(
            "SELECT s.{cols} FROM bot_goal_subtasks s
             JOIN bot_goals g ON g.id=s.goal_id
             WHERE s.state='pending' AND NOT EXISTS (SELECT 1 FROM bots WHERE id IN (g.bot,s.assignee_bot) AND sleeping)
               AND g.state IN ('queued','running') AND g.plan_approval!='required'
             ORDER BY s.id LIMIT 64",
            cols = SUBTASK_COLS.replace(',', ",s.")
        ))?
        .query_map([], |row| read_subtask(ctx.db, row))?
        .collect::<Result<_, _>>()?;
    let mut dispatched = 0;
    for sub in pending {
        let active_for_goal: usize = ctx.db.query_row(
            "SELECT count(*) FROM bot_goal_subtasks
             WHERE goal_id=?1 AND state IN ('dispatched','reported','checked','in_review')",
            [sub.goal_id],
            |row| row.get::<_, i64>(0),
        )? as usize;
        if active_for_goal >= MAX_PARALLEL_SUBTASKS {
            continue;
        }
        // Verify every DAG dependency is verified.
        let mut deps_met = true;
        for dep_id in &sub.depends_on {
            let state: Option<String> = ctx
                .db
                .query_row(
                    "SELECT state FROM bot_goal_subtasks WHERE id=?1 AND goal_id=?2",
                    params![dep_id, sub.goal_id],
                    |row| row.get(0),
                )
                .optional()?;
            if state.as_deref() != Some("verified") {
                deps_met = false;
                break;
            }
        }
        if !deps_met {
            continue;
        }
        let busy: bool = ctx.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?1 AND state IN ('pending','typing'))",
            [&sub.assignee_bot],
            |row| row.get(0),
        )?;
        if busy {
            continue;
        }
        let goal_objective: String = ctx.db.query_row(
            "SELECT objective FROM bot_goals WHERE id=?1",
            [sub.goal_id],
            |row| row.get(0),
        )?;
        let siblings = for_goal(ctx.db, sub.goal_id)?;
        let facts = facts_for_goal(ctx.db, sub.goal_id)?;
        let lead_name = super::name_of(ctx.db, &sub.parent_bot);
        let prompt = build_subtask_prompt(&sub, &lead_name, &goal_objective, &siblings, &facts);
        let outbox = post(
            ctx,
            Post {
                bot: &sub.assignee_bot,
                text: &prompt,
                cause: "note",
                goal: Some(sub.goal_id),
                ..Post::default()
            },
        )?;
        ctx.db.execute(
            "UPDATE bot_goal_subtasks SET state='dispatched',outbox_id=?2,updated_ms=?3 WHERE id=?1",
            params![sub.id, outbox, ctx.now],
        )?;
        dispatched += 1;
    }
    Ok(dispatched)
}

fn build_subtask_prompt(
    sub: &Subtask,
    lead_name: &str,
    goal_objective: &str,
    siblings: &[Subtask],
    facts: &[Fact],
) -> String {
    let lead_name = notes::line(lead_name);
    let mut text = format!(
        "[Goal #{} · Sub-task #{}, from SwarmHub] Parent goal: {goal_objective}\n\
         Your sub-task: {}\n",
        sub.goal_id, sub.id, sub.objective
    );
    if !sub.expected_output.is_empty() {
        text.push_str(&format!("Expected output: {}\n", sub.expected_output));
    }
    if sub.revision_round > 0 && !sub.review_notes.is_empty() {
        text.push_str(&format!(
            "Revision round {}/{MAX_REVISION_ROUNDS} requested by reviewer: {}\n",
            sub.revision_round, sub.review_notes
        ));
    }
    let peers: Vec<String> = siblings
        .iter()
        .filter(|s| s.id != sub.id && s.assignee_bot != sub.assignee_bot)
        .map(|s| format!("\"{}\" (sub-task #{}: {})", notes::line(&s.assignee_name), s.id, s.state))
        .collect();
    if !peers.is_empty() {
        text.push_str(&format!(
            "Sibling specialists on this goal: {}. You may coordinate directly via `bot_ask` / `bot_tell`.\n",
            peers.join(", ")
        ));
    }
    if !facts.is_empty() {
        text.push_str("Shared goal facts:\n");
        for fact in facts.iter().rev().take(10).rev() {
            text.push_str(&format!(
                "- [{}] {}: {}\n",
                fact.kind,
                notes::line(&fact.author_name),
                plans::one_line(&fact.content, 200)
            ));
        }
    }
    let evidence_req = if sub.mutating || sub.verification_mode == "command_check" {
        " Because this sub-task requires verification, include real `check_command`, `check_exit_code` (0), and `check_output` (plus `diff_stat` if files changed) in `goal_subtask_report`."
    } else if sub.verification_mode == "artifact" {
        " Include `artifact_path` in `goal_subtask_report`."
    } else {
        ""
    };
    text.push_str(&format!(
        "(The person did not write this now; lead bot is {lead_name}. Share reusable findings with `goal_fact_add`. \
         When finished or blocked, call MCP `goal_subtask_report` with `subtask_id: {}` and a concise `summary`.{evidence_req})",
        sub.id
    ));
    text
}

/// Specialist reports completion (or blocker) of its assigned sub-task.
/// Enforces the 3-stage verification pipeline: `reported` -> `checked` -> `in_review` -> `verified`.
pub(crate) fn report_subtask(
    ctx: &Ctx<'_>,
    caller: &Bot,
    req: SubtaskReportRequest,
) -> rusqlite::Result<Result<String, String>> {
    let Some(mut sub) = one(ctx.db, req.subtask_id)? else {
        return Ok(Err(format!("No sub-task #{} exists.", req.subtask_id)));
    };
    if sub.assignee_bot != caller.id {
        return Ok(Err(format!(
            "Only the assigned bot ({}) may report sub-task #{}.",
            sub.assignee_name, sub.id
        )));
    }
    if !matches!(sub.state.as_str(), "dispatched" | "reported" | "changes_requested") {
        return Ok(Err(format!(
            "Sub-task #{} is in state '{}', not active for reporting.",
            sub.id, sub.state
        )));
    }
    let summary = req.summary.trim();
    if summary.is_empty() || summary.chars().count() > MAX_SUMMARY_CHARS {
        return Ok(Err(format!(
            "Provide a non-empty summary up to {MAX_SUMMARY_CHARS} characters."
        )));
    }
    if req.blocked {
        ctx.db.execute(
            "UPDATE bot_goal_subtasks SET state='blocked',report_summary=?2,updated_ms=?3 WHERE id=?1",
            params![sub.id, summary, ctx.now],
        )?;
        wake_lead_subtask_event(
            ctx,
            &sub,
            &format!(
                "Sub-task #{} assigned to {} is blocked: {}",
                sub.id,
                notes::line(&sub.assignee_name),
                plans::one_line(summary, 300),
            ),
        )?;
        return Ok(Ok(format!(
            "Marked sub-task #{} blocked and notified the lead bot.",
            sub.id
        )));
    }

    // Stage 1: Persist `reported`.
    let evidence_json = req
        .evidence
        .as_ref()
        .and_then(|e| serde_json::to_string(e).ok());
    ctx.db.execute(
        "UPDATE bot_goal_subtasks SET state='reported',report_summary=?2,evidence_json=?3,updated_ms=?4 WHERE id=?1",
        params![sub.id, summary, evidence_json, ctx.now],
    )?;

    // Stage 2: Evidence Contract (`checked`).
    let requires_command_evidence = sub.mutating || sub.verification_mode == "command_check";
    let requires_artifact = sub.verification_mode == "artifact";
    if requires_command_evidence {
        let valid = req.evidence.as_ref().is_some_and(|ev| {
            ev.check_command.as_deref().is_some_and(|c| !c.trim().is_empty())
                && ev.check_exit_code == Some(0)
                && ev.check_output.as_deref().is_some_and(|o| !o.trim().is_empty())
        });
        if !valid {
            return Ok(Err(
                "Evidence contract not met: this sub-task requires `check_command`, `check_exit_code: 0`, and non-empty `check_output` before it can pass verification. Run the check and call `goal_subtask_report` again."
                    .into(),
            ));
        }
    } else if requires_artifact {
        let valid = req
            .evidence
            .as_ref()
            .and_then(|ev| ev.artifact_path.as_deref())
            .is_some_and(|p| !p.trim().is_empty());
        if !valid {
            return Ok(Err(
                "Evidence contract not met: `artifact` verification requires a non-empty `artifact_path`."
                    .into(),
            ));
        }
    }
    ctx.db.execute(
        "UPDATE bot_goal_subtasks SET state='checked',updated_ms=?2 WHERE id=?1",
        params![sub.id, ctx.now],
    )?;
    sub.report_summary = summary.to_owned();
    sub.evidence = req.evidence;

    // Stage 3: Cross-Provider Reviewer Gate (`in_review` -> `verified`).
    let requires_review = sub.mutating || sub.verification_mode == "peer_review" || sub.reviewer_bot.is_some();
    if requires_review {
        let reviewer = match sub.reviewer_bot.as_deref() {
            Some(id) => super::one(ctx.db, id)?,
            None => select_distinct_reviewer(ctx.db, caller, None, &sub.parent_bot)?
                .ok()
                .flatten(),
        };
        let Some(reviewer) = reviewer.filter(|r| {
            r.id != caller.id && provider_family(r) != provider_family(caller) && r.takes_messages
        }) else {
            // Never self-approve or skip review on missing distinct-provider reviewer: escalate cleanly.
            ctx.db.execute(
                "UPDATE bot_goal_subtasks
                 SET state='blocked',review_verdict='escalate_to_human',
                     review_notes='No distinct-provider reviewer bot is available to verify this mutating outcome; human review required.',
                     updated_ms=?2
                 WHERE id=?1",
                params![sub.id, ctx.now],
            )?;
            let about = About {
                code: Some("goal"),
                ..About::default()
            };
            entry(
                ctx,
                &sub.parent_bot,
                "notice",
                &format!(
                    "Goal #{} sub-task #{} passed checks but requires human review (no distinct-provider reviewer bot registered).",
                    sub.goal_id, sub.id
                ),
                about,
                true,
                true,
            )?;
            return Ok(Ok(format!(
                "Sub-task #{} recorded as checked and escalated for human review (no distinct-provider reviewer bot registered).",
                sub.id
            )));
        };
        let review_provider = provider_family(&reviewer);
        let review_prompt = build_review_prompt(&sub, &reviewer);
        let review_outbox = post(
            ctx,
            Post {
                bot: &reviewer.id,
                text: &review_prompt,
                cause: "note",
                goal: Some(sub.goal_id),
                ..Post::default()
            },
        )?;
        ctx.db.execute(
            "UPDATE bot_goal_subtasks
             SET state='in_review',reviewer_bot=?2,review_provider=?3,review_outbox_id=?4,
                 review_deadline_ms=?5,updated_ms=?6
             WHERE id=?1",
            params![
                sub.id,
                reviewer.id,
                review_provider,
                review_outbox,
                ctx.now + REVIEW_TIMEOUT_MS,
                ctx.now
            ],
        )?;
        return Ok(Ok(format!(
            "Sub-task #{} passed checks and was routed to distinct-provider reviewer {} ({}).",
            sub.id,
            notes::line(&reviewer.name),
            provider_label(&review_provider),
        )));
    }

    // No peer review required: verified directly!
    ctx.db.execute(
        "UPDATE bot_goal_subtasks SET state='verified',updated_ms=?2 WHERE id=?1",
        params![sub.id, ctx.now],
    )?;
    maybe_wake_lead_when_done(ctx, sub.goal_id, &sub.parent_bot)?;
    Ok(Ok(format!(
        "Sub-task #{} verified ({}).",
        sub.id, sub.verification_mode
    )))
}

fn build_review_prompt(sub: &Subtask, _reviewer: &Bot) -> String {
    let evidence = sub
        .evidence
        .as_ref()
        .and_then(|e| serde_json::to_string_pretty(e).ok())
        .unwrap_or_else(|| "{}".into());
    format!(
        "[Cross-Provider Review · Goal #{} Sub-task #{}, from SwarmHub]\n\
         Author bot: {} ({})\n\
         Sub-task objective: {}\n\
         Mutating outcome: {}\n\
         Author summary: {}\n\
         Observed check evidence:\n{}\n\
         (You are the independent cross-provider reviewer. Inspect the objective, summary, and evidence. \
         Call MCP `goal_subtask_review` with `subtask_id: {}`, `verdict` (`approve`, `request_changes`, or `escalate_to_human`), and concrete `notes`. \
         Never approve if checks or scope are unverified.)",
        sub.goal_id,
        sub.id,
        notes::line(&sub.assignee_name),
        provider_label(&sub.assignee_provider),
        sub.objective,
        if sub.mutating { "yes" } else { "no" },
        sub.report_summary,
        evidence,
        sub.id,
    )
}

/// Distinct-provider reviewer submits a structured verdict (`approve`, `request_changes`, `escalate_to_human`).
pub(crate) fn review_subtask(
    ctx: &Ctx<'_>,
    reviewer: &Bot,
    req: SubtaskReviewRequest,
) -> rusqlite::Result<Result<String, String>> {
    let Some(sub) = one(ctx.db, req.subtask_id)? else {
        return Ok(Err(format!("No sub-task #{} exists.", req.subtask_id)));
    };
    if sub.state != "in_review" {
        return Ok(Err(format!(
            "Sub-task #{} is in state '{}', not awaiting review.",
            sub.id, sub.state
        )));
    }
    if sub.assignee_bot == reviewer.id {
        return Ok(Err("A bot cannot review its own sub-task.".into()));
    }
    if sub.reviewer_bot.as_deref() != Some(reviewer.id.as_str()) {
        return Ok(Err(format!(
            "Sub-task #{} is assigned for review to another bot.",
            sub.id
        )));
    }
    if provider_family(reviewer) == sub.assignee_provider {
        return Ok(Err(
            "Cross-provider verification requires a reviewer on a distinct AI provider.".into(),
        ));
    }
    let verdict = req.verdict.trim().to_ascii_lowercase();
    let review_notes = req.notes.trim();
    if review_notes.is_empty() || review_notes.chars().count() > MAX_SUMMARY_CHARS {
        return Ok(Err("Provide non-empty review notes.".into()));
    }
    let review_provider = provider_family(reviewer);
    match verdict.as_str() {
        "approve" => {
            ctx.db.execute(
                "UPDATE bot_goal_subtasks
                 SET state='verified',review_verdict='approve',review_notes=?2,review_provider=?3,
                     review_deadline_ms=NULL,updated_ms=?4
                 WHERE id=?1",
                params![sub.id, review_notes, review_provider, ctx.now],
            )?;
            maybe_wake_lead_when_done(ctx, sub.goal_id, &sub.parent_bot)?;
            Ok(Ok(format!(
                "Approved sub-task #{} ({} review verified).",
                sub.id,
                provider_label(&review_provider),
            )))
        }
        "request_changes" => {
            let next_round = sub.revision_round + 1;
            if next_round > MAX_REVISION_ROUNDS {
                ctx.db.execute(
                    "UPDATE bot_goal_subtasks
                     SET state='blocked',review_verdict='escalate_to_human',review_notes=?2,
                         review_deadline_ms=NULL,updated_ms=?3
                     WHERE id=?1",
                    params![
                        sub.id,
                        format!("Revision limit ({MAX_REVISION_ROUNDS}) reached. Last review: {review_notes}"),
                        ctx.now
                    ],
                )?;
                let about = About {
                    code: Some("goal"),
                    ..About::default()
                };
                entry(
                    ctx,
                    &sub.parent_bot,
                    "notice",
                    &format!(
                        "Goal #{} sub-task #{} hit the {MAX_REVISION_ROUNDS}-round review revision limit and needs your decision: {}",
                        sub.goal_id,
                        sub.id,
                        plans::one_line(review_notes, 240)
                    ),
                    about,
                    true,
                    true,
                )?;
                return Ok(Ok(format!(
                    "Sub-task #{} hit the {MAX_REVISION_ROUNDS}-round revision limit and was escalated to the person.",
                    sub.id
                )));
            }
            ctx.db.execute(
                "UPDATE bot_goal_subtasks
                 SET state='pending',revision_round=?2,review_verdict='request_changes',
                     review_notes=?3,review_deadline_ms=NULL,updated_ms=?4
                 WHERE id=?1",
                params![sub.id, next_round, review_notes, ctx.now],
            )?;
            Ok(Ok(format!(
                "Requested changes on sub-task #{} (revision round {next_round}/{MAX_REVISION_ROUNDS}); re-queued for {}.",
                sub.id,
                notes::line(&sub.assignee_name),
            )))
        }
        "escalate_to_human" => {
            ctx.db.execute(
                "UPDATE bot_goal_subtasks
                 SET state='blocked',review_verdict='escalate_to_human',review_notes=?2,
                     review_deadline_ms=NULL,updated_ms=?3
                 WHERE id=?1",
                params![sub.id, review_notes, ctx.now],
            )?;
            let about = About {
                code: Some("goal"),
                ..About::default()
            };
            entry(
                ctx,
                &sub.parent_bot,
                "notice",
                &format!(
                    "Goal #{} sub-task #{} escalated by {} reviewer: {}",
                    sub.goal_id,
                    sub.id,
                    provider_label(&review_provider),
                    plans::one_line(review_notes, 240)
                ),
                about,
                true,
                true,
            )?;
            wake_lead_subtask_event(
                ctx,
                &sub,
                &format!(
                    "Cross-provider reviewer ({}) escalated sub-task #{} to the person: {}",
                    provider_label(&review_provider),
                    sub.id,
                    plans::one_line(review_notes, 240)
                ),
            )?;
            Ok(Ok(format!(
                "Escalated sub-task #{} to the person (independent sibling sub-tasks continue).",
                sub.id
            )))
        }
        _ => Ok(Err(
            "Verdict must be 'approve', 'request_changes', or 'escalate_to_human'.".into(),
        )),
    }
}

/// Timeout on a review NEVER auto-approves: transitions `in_review` to `blocked` (`escalate_to_human`).
pub(crate) fn expire_reviews(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    let overdue: Vec<Subtask> = ctx
        .db
        .prepare_cached(&format!(
            "SELECT {SUBTASK_COLS} FROM bot_goal_subtasks
             WHERE state='in_review' AND review_deadline_ms IS NOT NULL AND review_deadline_ms<=?1
               AND NOT EXISTS (SELECT 1 FROM bots WHERE id IN (parent_bot,reviewer_bot) AND sleeping)
             ORDER BY id LIMIT 32"
        ))?
        .query_map([ctx.now], |row| read_subtask(ctx.db, row))?
        .collect::<Result<_, _>>()?;
    let count = overdue.len();
    for sub in overdue {
        ctx.db.execute(
            "UPDATE bot_goal_subtasks
             SET state='blocked',review_verdict='escalate_to_human',
                 review_notes='Cross-provider reviewer did not respond in time; human review required (never auto-approved).',
                 review_deadline_ms=NULL,updated_ms=?2
             WHERE id=?1",
            params![sub.id, ctx.now],
        )?;
        let about = About {
            code: Some("goal"),
            ..About::default()
        };
        entry(
            ctx,
            &sub.parent_bot,
            "notice",
            &format!(
                "Goal #{} sub-task #{} review timed out and was escalated for your approval.",
                sub.goal_id, sub.id
            ),
            about,
            true,
            true,
        )?;
    }
    Ok(count)
}

fn wake_lead_subtask_event(ctx: &Ctx<'_>, sub: &Subtask, detail: &str) -> rusqlite::Result<()> {
    post(
        ctx,
        Post {
            bot: &sub.parent_bot,
            text: &format!(
                "[Goal #{} update, from SwarmHub] {detail}\n(Check `goal_context_read` for the full team status and decide the next step.)",
                sub.goal_id
            ),
            cause: "note",
            goal: Some(sub.goal_id),
            ..Post::default()
        },
    )?;
    Ok(())
}

fn maybe_wake_lead_when_done(ctx: &Ctx<'_>, goal_id: i64, lead_bot: &str) -> rusqlite::Result<()> {
    let remaining: i64 = ctx.db.query_row(
        "SELECT count(*) FROM bot_goal_subtasks
         WHERE goal_id=?1 AND state IN ('pending','awaiting_approval','dispatched','reported','checked','in_review','changes_requested')",
        [goal_id],
        |row| row.get(0),
    )?;
    if remaining > 0 {
        return Ok(());
    }
    let subs = for_goal(ctx.db, goal_id)?;
    let mut lines = vec![format!(
        "[Goal #{goal_id} team update, from SwarmHub] All {} specialist sub-tasks have reached a terminal state:",
        subs.len()
    )];
    for sub in &subs {
        let badge = if sub.state == "verified" && !sub.review_provider.is_empty() {
            format!("verified · reviewed by {}", provider_label(&sub.review_provider))
        } else {
            sub.state.clone()
        };
        lines.push(format!(
            "- Sub-task #{} ({} · {}): [{}] {}",
            sub.id,
            notes::line(&sub.assignee_name),
            provider_label(&sub.assignee_provider),
            badge,
            plans::one_line(&sub.report_summary, 220),
        ));
    }
    lines.push(
        "(Synthesize the verified team outputs into your final answer and report completion with `goal_report`.)"
            .into(),
    );
    post(
        ctx,
        Post {
            bot: lead_bot,
            text: &lines.join("\n"),
            cause: "note",
            goal: Some(goal_id),
            ..Post::default()
        },
    )?;
    Ok(())
}

/// Adds a shared finding, decision, constraint, or artifact to the Goal Scratchpad.
pub(crate) fn add_fact(
    ctx: &Ctx<'_>,
    author: &Bot,
    goal_id: Option<i64>,
    kind: &str,
    key: Option<&str>,
    content: &str,
) -> rusqlite::Result<Result<String, String>> {
    let goal_id = match goal_id {
        Some(id) => id,
        None => match active_goal_id_for_bot(ctx.db, &author.id)? {
            Some(id) => id,
            None => return Ok(Err("This bot is not participating in an active server-side goal.".into())),
        },
    };
    let kind = kind.trim().to_ascii_lowercase();
    if !matches!(kind.as_str(), "finding" | "decision" | "constraint" | "artifact") {
        return Ok(Err("Fact kind must be 'finding', 'decision', 'constraint', or 'artifact'.".into()));
    }
    let content = content.trim();
    if content.is_empty() || content.chars().count() > MAX_FACT_CHARS {
        return Ok(Err(format!(
            "Provide fact content up to {MAX_FACT_CHARS} characters."
        )));
    }
    let key = key.map(str::trim).unwrap_or("");
    if key.chars().count() > 120 {
        return Ok(Err("Keep fact key within 120 characters.".into()));
    }
    let count: i64 = ctx.db.query_row(
        "SELECT count(*) FROM bot_goal_facts WHERE goal_id=?1",
        [goal_id],
        |row| row.get(0),
    )?;
    if count >= MAX_FACTS_PER_GOAL {
        return Ok(Err(format!(
            "Goal #{goal_id} reached its limit of {MAX_FACTS_PER_GOAL} shared facts."
        )));
    }
    let id: i64 = ctx.db.query_row(
        "INSERT INTO bot_goal_facts (goal_id,author_bot,kind,key,content,created_ms)
         VALUES (?1,?2,?3,?4,?5,?6) RETURNING id",
        params![goal_id, author.id, kind, key, content, ctx.now],
        |row| row.get(0),
    )?;
    Ok(Ok(format!(
        "Recorded shared {kind} fact #{id} on goal #{goal_id}."
    )))
}

/// Renders the shared Goal Scratchpad + live parallel sub-task DAG state for any bot on the goal.
pub(crate) fn read_context(
    db: &Connection,
    caller: &Bot,
    goal_id: Option<i64>,
) -> rusqlite::Result<Result<String, String>> {
    let goal_id = match goal_id {
        Some(id) => id,
        None => match active_goal_id_for_bot(db, &caller.id)? {
            Some(id) => id,
            None => return Ok(Err("This bot is not participating in an active server-side goal.".into())),
        },
    };
    let Some((lead, objective, state, plan_approval)) = db
        .query_row(
            "SELECT bot,objective,state,plan_approval FROM bot_goals WHERE id=?1",
            [goal_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(Err(format!("Goal #{goal_id} does not exist.")));
    };
    let subs = for_goal(db, goal_id)?;
    let facts = facts_for_goal(db, goal_id)?;
    let mut out = vec![format!(
        "Goal #{goal_id} · lead: {} · state: {state} · plan_approval: {plan_approval}",
        super::name_of(db, &lead)
    )];
    out.push(format!("Objective: {objective}"));
    if subs.is_empty() {
        out.push("Sub-tasks: none delegated yet.".into());
    } else {
        out.push(format!("Sub-tasks ({}):", subs.len()));
        for s in &subs {
            let mut meta = vec![
                format!("{} ({})", s.assignee_name, provider_label(&s.assignee_provider)),
                s.state.clone(),
            ];
            if s.mutating {
                meta.push("mutating".into());
            }
            if !s.depends_on.is_empty() {
                meta.push(format!("depends_on={:?}", s.depends_on));
            }
            if let Some(rev) = &s.reviewer_name {
                meta.push(format!("reviewer={rev} ({})", provider_label(&s.review_provider)));
            }
            out.push(format!("  #{} [{}] {}", s.id, meta.join(" · "), s.objective));
            if !s.report_summary.is_empty() {
                out.push(format!("     summary: {}", plans::one_line(&s.report_summary, 240)));
            }
            if !s.review_notes.is_empty() {
                out.push(format!("     review: {}", plans::one_line(&s.review_notes, 240)));
            }
        }
    }
    if facts.is_empty() {
        out.push("Shared facts: none recorded yet.".into());
    } else {
        out.push(format!("Shared facts ({}):", facts.len()));
        for f in &facts {
            let label = if f.key.is_empty() {
                f.kind.clone()
            } else {
                format!("{}:{}", f.kind, f.key)
            };
            out.push(format!("  #{} [{}] ({}) {}", f.id, label, f.author_name, f.content));
        }
    }
    Ok(Ok(out.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{Registration, Settings, testing};

    const T0: i64 = 1_763_300_000_000;

    fn register_with_template(history: &crate::history::History, name: &str, template: &str, model: &str) -> Bot {
        let id = format!("bot-{}", name.to_ascii_lowercase());
        let reg = Registration {
            expected_tool_review: false,
            verified_role: None,
            id: id.clone(),
            name: Some(name.into()),
            agent_name: Some(name.to_ascii_lowercase()),
            main: Some(name == "Lead"),
            template: Some(template.into()),
            model: Some(model.into()),
            instructions: Some(String::new()),
            projects: Some(vec![]),
            may_message: Some(true),
            takes_messages: Some(true),
            takes_initiative: Some(true),
            notifications: Some(true),
            sleeping: None,
            fallback: None,
            mission: None,
            base_revision: None,
            base: None,
        };
        testing::at(history, T0, &Settings::default(), |ctx| {
            let (bot, _) = crate::bots::register(ctx.db, &reg, T0)?.unwrap();
            Ok(bot)
        })
    }

    #[test]
    fn parallel_dag_dispatches_independent_subtasks_and_respects_dependencies() {
        let (_scratch, history) = testing::journal(&[]);
        let lead = register_with_template(&history, "Lead", "swarmhub-claude", "sonnet");
        let infra = register_with_template(&history, "Infra", "swarmhub-codex", "gpt-5");
        let qa = register_with_template(&history, "QA", "swarmhub-antigravity", "");
        let set = Settings::default();

        // Balanced autonomy -> immediate parallel execution without plan pause.
        testing::at(&history, T0, &set, |ctx| {
            goals::start(ctx, &lead, "Ship verified staging patch", Some(10))?.unwrap();
            Ok(())
        });

        let r1 = testing::at(&history, T0, &set, |ctx| {
            delegate(
                ctx,
                &lead,
                DelegateRequest {
                    assignee: "Infra".into(),
                    objective: "Audit staging logs".into(),
                    expected_output: "Root cause".into(),
                    depends_on: vec![],
                    verification_mode: Some("prose".into()),
                    mutating: false,
                    reviewer: None,
                },
            )
        })
        .unwrap();
        assert!(r1.contains("Queued for parallel server dispatch"));

        let r2 = testing::at(&history, T0, &set, |ctx| {
            delegate(
                ctx,
                &lead,
                DelegateRequest {
                    assignee: "QA".into(),
                    objective: "Check reproduction test".into(),
                    expected_output: "Repro steps".into(),
                    depends_on: vec![],
                    verification_mode: Some("prose".into()),
                    mutating: false,
                    reviewer: None,
                },
            )
        })
        .unwrap();
        assert!(r2.contains("Queued for parallel server dispatch"));

        // Subtask #3 depends on both #1 and #2.
        let r3 = testing::at(&history, T0, &set, |ctx| {
            delegate(
                ctx,
                &lead,
                DelegateRequest {
                    assignee: "Infra".into(),
                    objective: "Synthesize deployment checklist".into(),
                    expected_output: "Checklist".into(),
                    depends_on: vec![1, 2],
                    verification_mode: Some("prose".into()),
                    mutating: false,
                    reviewer: None,
                },
            )
        })
        .unwrap();
        assert!(r3.contains("Delegated sub-task #3"));

        // Shared fact added by Lead is visible in dispatched prompts.
        testing::at(&history, T0, &set, |ctx| {
            add_fact(ctx, &lead, None, "constraint", Some("env"), "Never touch prod DB")?.unwrap();
            Ok(())
        });

        // Both #1 and #2 dispatch in parallel; #3 waits for dependencies.
        let dispatched = testing::at(&history, T0, &set, dispatch_ready);
        assert_eq!(dispatched, 2);
        let subs = for_goal(&history.db().unwrap(), 1).unwrap();
        assert_eq!(subs[0].state, "dispatched");
        assert_eq!(subs[1].state, "dispatched");
        assert_eq!(subs[2].state, "pending");

        // Report #1 and #2 -> #3 becomes ready and dispatches!
        testing::at(&history, T0 + 1000, &set, |ctx| {
            report_subtask(ctx, &infra, SubtaskReportRequest { subtask_id: 1, summary: "Log shows timeout".into(), blocked: false, evidence: None })?.unwrap();
            report_subtask(ctx, &qa, SubtaskReportRequest { subtask_id: 2, summary: "Reproduced locally".into(), blocked: false, evidence: None })?.unwrap();
            Ok(())
        });
        // Mark Infra's previous outbox row typed so Infra is free for #3.
        history.db().unwrap().execute("UPDATE bot_outbox SET state='typed'", []).unwrap();
        assert_eq!(testing::at(&history, T0 + 2000, &set, dispatch_ready), 1);
        assert_eq!(for_goal(&history.db().unwrap(), 1).unwrap()[2].state, "dispatched");
    }

    #[test]
    fn careful_autonomy_requires_plan_approval_before_dispatching_specialists() {
        let (_scratch, history) = testing::journal(&[]);
        let lead = register_with_template(&history, "Lead", "swarmhub-claude", "sonnet");
        let _infra = register_with_template(&history, "Infra", "swarmhub-codex", "gpt-5");
        let set = Settings::default();
        // Set Lead bot autonomy to Careful ("Asks first").
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO bot_agent_settings (bot, auto_mode, autonomy) VALUES (?1, 0, 'careful')",
                params![lead.id],
            )
            .unwrap();
        testing::at(&history, T0, &set, |ctx| {
            goals::start(ctx, &lead, "Restart staging cache", Some(5))?.unwrap();
            let msg = delegate(
                ctx,
                &lead,
                DelegateRequest {
                    assignee: "Infra".into(),
                    objective: "Check cache health".into(),
                    expected_output: "Status".into(),
                    depends_on: vec![],
                    verification_mode: Some("prose".into()),
                    mutating: false,
                    reviewer: None,
                },
            )?
            .unwrap();
            assert!(msg.contains("awaiting the person's plan approval"));
            Ok(())
        });
        assert_eq!(testing::at(&history, T0, &set, dispatch_ready), 0);
        let subs = for_goal(&history.db().unwrap(), 1).unwrap();
        assert_eq!(subs[0].state, "awaiting_approval");

        // Human clicks Approve & Run -> subtasks unlock and dispatch!
        let approved = testing::at(&history, T0 + 1000, &set, |ctx| approve_plan(ctx, &lead.id)).unwrap();
        assert_eq!(approved.plan_approval, "approved");
        assert_eq!(testing::at(&history, T0 + 1000, &set, dispatch_ready), 1);
        assert_eq!(for_goal(&history.db().unwrap(), 1).unwrap()[0].state, "dispatched");
    }

    #[test]
    fn mutating_subtask_enforces_evidence_contract_distinct_provider_review_and_bounded_revisions() {
        let (_scratch, history) = testing::journal(&[]);
        let lead = register_with_template(&history, "Lead", "swarmhub-antigravity", "");
        let coder = register_with_template(&history, "Coder", "swarmhub-claude", "sonnet");
        let reviewer = register_with_template(&history, "Reviewer", "swarmhub-codex", "gpt-5");
        let set = Settings::default();

        testing::at(&history, T0, &set, |ctx| {
            goals::start(ctx, &lead, "Fix auth timeout bug", Some(10))?.unwrap();
            delegate(
                ctx,
                &lead,
                DelegateRequest {
                    assignee: "Coder".into(),
                    objective: "Patch auth timeout and run tests".into(),
                    expected_output: "Passing test output + diff".into(),
                    depends_on: vec![],
                    verification_mode: Some("command_check".into()),
                    mutating: true,
                    reviewer: None,
                },
            )?
            .unwrap();
            Ok(())
        });
        assert_eq!(testing::at(&history, T0, &set, dispatch_ready), 1);

        // Self-review or missing check evidence is refused!
        let missing_ev = testing::at(&history, T0 + 1000, &set, |ctx| {
            report_subtask(
                ctx,
                &coder,
                SubtaskReportRequest {
                    subtask_id: 1,
                    summary: "Fixed it".into(),
                    blocked: false,
                    evidence: None,
                },
            )
        });
        assert!(missing_ev.is_err());

        let valid_ev = Some(Evidence {
            check_command: Some("cargo test auth".into()),
            check_exit_code: Some(0),
            check_output: Some("test result: ok. 12 passed".into()),
            diff_stat: Some("src/auth.rs | 4 ++--".into()),
            artifact_path: None,
        });
        let routed = testing::at(&history, T0 + 2000, &set, |ctx| {
            report_subtask(
                ctx,
                &coder,
                SubtaskReportRequest {
                    subtask_id: 1,
                    summary: "Increased timeout and added regression test".into(),
                    blocked: false,
                    evidence: valid_ev.clone(),
                },
            )
        })
        .unwrap();
        assert!(routed.contains("distinct-provider reviewer Reviewer (Codex)"));
        assert_eq!(for_goal(&history.db().unwrap(), 1).unwrap()[0].state, "in_review");

        // Coder cannot approve its own subtask!
        let self_rev = testing::at(&history, T0 + 3000, &set, |ctx| {
            review_subtask(
                ctx,
                &coder,
                SubtaskReviewRequest {
                    subtask_id: 1,
                    verdict: "approve".into(),
                    notes: "Looks good to me".into(),
                },
            )
        });
        assert!(self_rev.is_err());

        // Reviewer requests changes (round 1) -> re-queued for Coder!
        let req_changes = testing::at(&history, T0 + 4000, &set, |ctx| {
            review_subtask(
                ctx,
                &reviewer,
                SubtaskReviewRequest {
                    subtask_id: 1,
                    verdict: "request_changes".into(),
                    notes: "Also cover empty token case".into(),
                },
            )
        })
        .unwrap();
        assert!(req_changes.contains("revision round 1/2"));
        let sub = for_goal(&history.db().unwrap(), 1).unwrap().pop().unwrap();
        assert_eq!(sub.state, "pending");
        assert_eq!(sub.revision_round, 1);

        // Coder re-dispatches, re-reports with evidence, and Reviewer approves!
        history.db().unwrap().execute("UPDATE bot_outbox SET state='typed'", []).unwrap();
        assert_eq!(testing::at(&history, T0 + 5000, &set, dispatch_ready), 1);
        testing::at(&history, T0 + 6000, &set, |ctx| {
            report_subtask(
                ctx,
                &coder,
                SubtaskReportRequest {
                    subtask_id: 1,
                    summary: "Added empty token test".into(),
                    blocked: false,
                    evidence: valid_ev,
                },
            )?
            .unwrap();
            let approved = review_subtask(
                ctx,
                &reviewer,
                SubtaskReviewRequest {
                    subtask_id: 1,
                    verdict: "approve".into(),
                    notes: "Tests pass and diff is minimal".into(),
                },
            )?
            .unwrap();
            assert!(approved.contains("Codex review verified"));
            Ok(())
        });
        let verified = for_goal(&history.db().unwrap(), 1).unwrap().pop().unwrap();
        assert_eq!(verified.state, "verified");
        assert_eq!(verified.review_verdict.as_deref(), Some("approve"));
        assert_eq!(verified.review_provider, "codex");

        // Shared context readable by any participant.
        let ctx_text = read_context(&history.db().unwrap(), &lead, Some(1)).unwrap().unwrap();
        assert!(ctx_text.contains("verified") && ctx_text.contains("Reviewer (Codex)"));
    }

    #[test]
    fn review_timeout_escalates_and_never_auto_approves() {
        let (_scratch, history) = testing::journal(&[]);
        let lead = register_with_template(&history, "Lead", "swarmhub-antigravity", "");
        let coder = register_with_template(&history, "Coder", "swarmhub-claude", "sonnet");
        let _reviewer = register_with_template(&history, "Reviewer", "swarmhub-codex", "gpt-5");
        let set = Settings::default();
        testing::at(&history, T0, &set, |ctx| {
            goals::start(ctx, &lead, "Deploy fix", Some(5))?.unwrap();
            delegate(
                ctx,
                &lead,
                DelegateRequest {
                    assignee: "Coder".into(),
                    objective: "Apply patch".into(),
                    expected_output: "Diff".into(),
                    depends_on: vec![],
                    verification_mode: Some("command_check".into()),
                    mutating: true,
                    reviewer: None,
                },
            )?
            .unwrap();
            dispatch_ready(ctx)?;
            report_subtask(
                ctx,
                &coder,
                SubtaskReportRequest {
                    subtask_id: 1,
                    summary: "Done".into(),
                    blocked: false,
                    evidence: Some(Evidence {
                        check_command: Some("pytest".into()),
                        check_exit_code: Some(0),
                        check_output: Some("10 passed".into()),
                        diff_stat: None,
                        artifact_path: None,
                    }),
                },
            )?
            .unwrap();
            Ok(())
        });
        assert_eq!(testing::at(&history, T0 + REVIEW_TIMEOUT_MS + 1, &set, expire_reviews), 1);
        let escalated = for_goal(&history.db().unwrap(), 1).unwrap().pop().unwrap();
        assert_eq!(escalated.state, "blocked");
        assert_eq!(escalated.review_verdict.as_deref(), Some("escalate_to_human"));
    }
}
