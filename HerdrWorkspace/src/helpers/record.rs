//! What the workspace remembers about helpers: who started each one, on which difficulty and model, and where it
//! stands now. The `helpers` table holds the first part; Herdr Core's terminal list and the saved replies the rest.

use super::policy::{Difficulty, Policy};
use crate::{
    core::{self, Terminal},
    history::{History, StoreError, now},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// How many recent launches to keep alongside the live helpers.
pub(super) const RECENT_LAUNCHES: usize = 50;

/// A turn that ended without a saved reply counts as over this long after its task was sent.
const QUIET_MS: i64 = 20_000;

#[derive(Clone, Serialize)]
pub(crate) struct ParentRef {
    pub(crate) address: String,
    pub(crate) created_ms: u64,
}

#[derive(Serialize)]
pub(super) struct SavedReply {
    id: i64,
    text: String,
    at_ms: i64,
    truncated: bool,
}

/// A helper as the HTTP API and the agent commands report it.
#[derive(Serialize)]
pub(super) struct View {
    pub(super) address: String,
    pub(super) created_ms: u64,
    pub(super) name: String,
    /// The terminal's name in Herdr Core.
    terminal: String,
    pub(super) template: String,
    pub(super) model: String,
    /// The catalog's label for the model ("Sonnet 5.5"), when it lists the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) model_label: Option<String>,
    difficulty: String,
    /// What kind of task its bot said it is, when it said so.
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) is_review: bool,
    task: String,
    /// A follow-up assignment. The original task stays available to existing clients.
    #[serde(skip_serializing_if = "Option::is_none")]
    current_task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) open_task: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) sidebar_summary: Option<String>,
    #[serde(skip)]
    pub(super) launch_key: String,
    started_ms: i64,
    /// `live` in the HTTP list. For the agent's commands also `finished`, `gone` (Core no longer has the
    /// terminal), `starting` (no terminal yet) and `failed` (it never got one).
    state: String,
    status: Option<core::Status>,
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    /// Whether a reply was saved after its latest task.
    pub(super) answered: bool,
    /// The latest saved reply; `/api/history/{core}/{address}/{created_ms}` has every reply in full.
    reply: Option<SavedReply>,
    #[serde(skip)]
    delivered: bool,
    #[serde(skip)]
    task_at_ms: i64,
    /// Why the launch failed, when Core said.
    #[serde(skip)]
    detail: Option<String>,
}

impl View {
    /// "review", "coding, hard" or "hard".
    fn tier_label(&self) -> String {
        match &self.kind {
            _ if self.is_review => "review".into(),
            Some(kind) => format!("{kind}, {}", self.difficulty),
            None => self.difficulty.clone(),
        }
    }

    pub(super) fn live(&self) -> bool {
        self.state == "live"
    }

    pub(super) fn refresh_activity(&mut self, drafts: &crate::live_reply::Drafts) -> Result<(), StoreError> {
        if !self.live() || !self.delivered || self.answered || matches!(self.status_word(), Some("blocked" | "error")) {
            return Ok(());
        }
        if let Some(activity) = drafts.helper_activity(&self.launch_key, self.task_at_ms)? {
            if activity.running && self.status_word() != Some("working") {
                self.status = Some(core::Status { state: "working".into(), ..Default::default() });
            }
            if self.working() { self.sidebar_summary = Some(activity.label); }
        }
        Ok(())
    }

    pub(super) fn launch_key(&self) -> &str {
        &self.launch_key
    }

    pub(super) fn hard(&self) -> bool {
        self.difficulty == "hard"
    }

    pub(super) fn answer_id(&self) -> Option<i64> {
        self.reply.as_ref().filter(|_| self.answered).map(|reply| reply.id)
    }

    fn status_word(&self) -> Option<&str> {
        self.status.as_ref().map(|status| status.state.as_str())
    }

    /// Running, or about to: what counts toward the limit.
    fn holds_a_place(&self) -> bool {
        self.live() || self.state == "starting"
    }

    pub(super) fn working(&self) -> bool {
        self.state == "starting"
            || !settled(
                self.live(),
                self.status_word(),
                self.answered,
                self.delivered,
                now() - self.task_at_ms,
            )
    }

    /// A few words on where the helper stands.
    fn phase(&self) -> String {
        if self.state == "starting" {
            return "starting".into();
        }
        if self.state == "failed" {
            return match &self.detail {
                Some(why) => format!("could not be started: {why}"),
                None => "could not be started".into(),
            };
        }
        if !self.live() {
            let ended = if self.state == "gone" {
                "gone"
            } else if self.reason.as_deref() == Some("killed") {
                "stopped"
            } else {
                "ended"
            };
            if self.answered {
                return format!("{ended}, answered");
            }
            let mut details = Vec::new();
            if ended == "ended"
                && let Some(reason) = self.reason.as_deref().map(str::trim).filter(|r| !r.is_empty())
            {
                details.push(format!("reason: {reason}"));
            }
            if let Some(code) = self.exit_code {
                details.push(format!("exit code: {code}"));
            }
            let why = if details.is_empty() {
                String::new()
            } else {
                format!(" ({})", details.join(", "))
            };
            return if self.reply.is_some() {
                format!("{ended}{why} without an answer to its latest task")
            } else {
                format!("{ended}{why} without an answer")
            };
        }
        match self.status_word() {
            Some("blocked") => "blocked: it is waiting for a person".into(),
            Some("error") => "stopped on an error".into(),
            _ if self.answered => "answered".into(),
            _ if !self.delivered => "running, but its task was not delivered".into(),
            Some("working") => "working".into(),
            Some(word) => format!("{word}, no answer yet"),
            None => "starting".into(),
        }
    }
}

/// Whether there is nothing left to wait for: it ended, answered, got stuck, or went quiet.
fn settled(
    live: bool,
    status: Option<&str>,
    answered: bool,
    delivered: bool,
    task_age_ms: i64,
) -> bool {
    !live
        || answered
        || !delivered
        || matches!(status, Some("blocked" | "error"))
        || (status == Some("done") && task_age_ms > QUIET_MS)
}

pub(super) fn one_line(text: &str, limit: usize) -> String {
    let mut words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.chars().count() > limit {
        words = words.chars().take(limit - 1).collect();
        words.push('…');
    }
    words
}

#[derive(Debug)]
pub(super) struct Admitted {
    pub(super) record: i64,
    pub(super) key: String,
    pub(super) name: String,
    pub(super) terminal: String,
}

pub(super) struct Wanted<'a> {
    pub(super) review_every_tool: bool,
    pub(super) core: &'a str,
    pub(super) parent_key: &'a str,
    pub(super) parent_address: &'a str,
    pub(super) name: Option<&'a str>,
    pub(super) difficulty: Difficulty,
    pub(super) template: &'a str,
    pub(super) model: &'a str,
    pub(super) runtime: &'a str,
    pub(super) task: &'a str,
    pub(super) review_check: Option<(&'a str, &'a str)>,
}

/// The part of the parent's address that goes into the name of a helper's terminal. The id of a holder session
/// (`h_` and 24 digits) would leave five of the 32 characters for the helper's own name, so only its end is used.
fn address_tail(address: &str) -> &str {
    const DIGITS: usize = 10;
    address
        .strip_prefix("h_")
        .and_then(|id| id.get(id.len().checked_sub(DIGITS)?..))
        .unwrap_or(address)
}

/// Counts this agent's running helpers and records one more, in one transaction. `live` holds the launch keys of
/// the terminals Core reports as running; a launch that is still being started counts as running too.
pub(super) fn admit(
    db: &mut Connection,
    policy: &Policy,
    live: &HashSet<&str>,
    wanted: &Wanted<'_>,
) -> Result<Result<Admitted, String>, StoreError> {
    admit_with_options(db, policy, live, wanted, wanted.review_check.is_some(), None, false)
}

/// Like `admit`, with explicit `is_review` (used for automatic `--chain-review` helpers that review a
/// worktree directly) and optional persisted `chain_review_base`. `holder_only` says that only the session holder may
/// start this helper (`sessions::bound::mark_holder_only`).
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn admit_with_options(
    db: &mut Connection,
    policy: &Policy,
    live: &HashSet<&str>,
    wanted: &Wanted<'_>,
    is_review: bool,
    chain_review_base: Option<&str>,
    holder_only: bool,
) -> Result<Result<Admitted, String>, StoreError> {
    admit_routed(db, policy, live, wanted, is_review, chain_review_base, holder_only, None)
}

/// Like `admit_with_options`, and records in the same transaction why the helper runs on this model.
#[allow(clippy::too_many_arguments)]
pub(super) fn admit_routed(
    db: &mut Connection,
    policy: &Policy,
    live: &HashSet<&str>,
    wanted: &Wanted<'_>,
    is_review: bool,
    chain_review_base: Option<&str>,
    holder_only: bool,
    route: Option<&super::routes::Route>,
) -> Result<Result<Admitted, String>, StoreError> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mine: Vec<(String, String, String)> = tx
        .prepare(
            "SELECT j.launch_key,j.state,h.name FROM helpers h JOIN journal j ON j.id=h.launch
             WHERE h.parent_key=?1",
        )?
        .query_map([wanted.parent_key], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    let running: Vec<&str> = mine
        .iter()
        .filter(|(key, state, _)| state == "pending" || live.contains(key.as_str()))
        .map(|(_, _, name)| name.as_str())
        .collect();
    if let Err(refusal) = policy.admit(running.len()) {
        return Ok(Err(refusal));
    }
    let name = match wanted.name {
        Some(name) => name.to_owned(),
        None if is_review => format!("review-{}", mine.len() + 1),
        // A kind's first word: its whole name would not fit the 20 characters.
        None => format!(
            "{}-{}",
            route.and_then(|route| route.kind)
                .and_then(|kind| kind.name().split('_').next())
                .unwrap_or(wanted.difficulty.name()),
            mine.len() + 1
        ),
    };
    if running.contains(&name.as_str()) {
        return Ok(Err(format!(
            "A helper named {name} is still running. Choose another --name, or stop it first."
        )));
    }
    // The parent's address comes last, so the name never looks like another agent's.
    let terminal = format!("{name}-{}", address_tail(wanted.parent_address));
    if !core::valid_name(&terminal) {
        return Ok(Err("Choose a shorter helper name.".into()));
    }
    let at = now();
    let (record, key): (i64, String) = tx.query_row(
        "INSERT INTO journal (launch_key,core_id,agent,kind,state,text,at_ms,launch_runtime,launch_template,launch_tool_review)
         VALUES (lower(hex(randomblob(16))),?1,?2,'task','pending',?3,?4,?5,?6,?7) RETURNING id,launch_key",
        params![wanted.core, terminal, wanted.task, at, wanted.runtime, wanted.template, wanted.review_every_tool],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    tx.execute(
        "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model,is_review,chain_review_base)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            record,
            wanted.parent_key,
            name,
            wanted.difficulty.name(),
            wanted.template,
            wanted.model,
            i64::from(is_review),
            chain_review_base
        ],
    )?;
    if let Some(route) = route {
        super::routes::save(&tx, record, wanted.difficulty, route, at)?;
    }
    if holder_only {
        crate::sessions::bound::mark_holder_only(&tx, &key)?;
    }
    if let Some((fingerprint, folder)) = wanted.review_check {
        super::save_check(&tx, &key, fingerprint, folder)?;
    } else if !is_review {
        // Zero-token automatic todo tracking for non-review helpers; never abort helper admission on tracking failure.
        if let Err(err) = crate::bots::todos::on_helper_started(&tx, wanted.parent_key, record, &name, wanted.task, at) {
            eprintln!("swarmhub-herdr: helper todo tracking failed: {err}");
        }
    }
    tx.commit()?;
    Ok(Ok(Admitted {
        record,
        key,
        name,
        terminal,
    }))
}

/// The newest helpers `parent_key` started on this Core, with what Core says about each terminal now.
pub(super) fn views(
    history: &History,
    core_id: &str,
    parent_key: &str,
    agents: &[Terminal],
    reply_chars: usize,
    recent_launches: usize,
) -> Result<Vec<View>, StoreError> {
    views_scoped(history, core_id, parent_key, None, agents, reply_chars, recent_launches)
}

/// Like `views`, plus recent helpers started by any session of the same bot (`bot_agent`) on this Core,
/// ordered newest first so a rotated bot can still list and read helpers from its earlier sessions.
pub(super) fn views_for_bot(
    history: &History,
    core_id: &str,
    parent_key: &str,
    bot_agent: &str,
    agents: &[Terminal],
    reply_chars: usize,
    recent_launches: usize,
) -> Result<Vec<View>, StoreError> {
    views_scoped(
        history,
        core_id,
        parent_key,
        Some(bot_agent),
        agents,
        reply_chars,
        recent_launches,
    )
}

pub(crate) const HELPER_VIEWS: &str =
    "WITH parent_keys(key) AS (
             SELECT ?1 UNION SELECT launch_key FROM journal
             WHERE ?6 IS NOT NULL AND agent=?6 AND core_id=?2 AND launch_key IS NOT NULL
         ), direct_recent AS (
             SELECT h.launch FROM helpers h JOIN journal j ON j.id=h.launch
             WHERE ?6 IS NULL AND h.parent_key=?1 AND j.core_id=?2 AND
                 (?3!=0 OR (j.address IS NOT NULL AND j.created_ms IS NOT NULL
                     AND j.launch_key NOT IN (SELECT value FROM json_each(?4))))
             ORDER BY h.launch DESC LIMIT CASE WHEN ?3=0 THEN ?5 ELSE ?3 END
         ), bot_recent AS (
             -- Newest helper first: it stops after the limit instead of sorting every helper of the bot.
             SELECT h.launch FROM helpers h CROSS JOIN journal j ON j.id=h.launch
             WHERE ?6 IS NOT NULL AND +h.parent_key IN (SELECT key FROM parent_keys) AND +j.core_id=?2 AND
                 (?3!=0 OR (j.address IS NOT NULL AND j.created_ms IS NOT NULL
                     AND j.launch_key NOT IN (SELECT value FROM json_each(?4))))
             ORDER BY h.launch DESC LIMIT CASE WHEN ?3=0 THEN ?5 ELSE ?3 END
         ), selected AS (
             SELECT launch FROM direct_recent UNION SELECT launch FROM bot_recent UNION SELECT ?7
             UNION SELECT id FROM journal WHERE launch_key IN (SELECT value FROM json_each(?4))
         )
         SELECT j.id,j.launch_key,j.address,j.created_ms,j.agent,j.text,j.at_ms,j.state,
                h.name,h.difficulty,h.template,h.model,j.detail,h.is_review,
                (SELECT r.kind FROM helper_routes r WHERE r.launch=h.launch)
         FROM selected CROSS JOIN helpers h ON h.launch=selected.launch CROSS JOIN journal j ON j.id=h.launch
         WHERE j.core_id=?2 AND h.parent_key IN (SELECT key FROM parent_keys)
         ORDER BY h.launch DESC";

fn views_scoped(
    history: &History,
    core_id: &str,
    parent_key: &str,
    bot_agent: Option<&str>,
    agents: &[Terminal],
    reply_chars: usize,
    recent_launches: usize,
) -> Result<Vec<View>, StoreError> {
    let revision = if recent_launches == 0 { Some(history.signature()?) } else { None };
    let mut reader = history.reader()?;
    let db = reader.transaction()?;
    let live_keys: Vec<_> = agents
        .iter()
        .filter(|agent| agent.state == "live")
        .filter_map(Terminal::launch_key)
        .collect();
    let live_keys = serde_json::to_string(&live_keys).map_err(|_| StoreError)?;
    let last_answer = match revision {
        Some(revision) => history.helper_views().last_answer(&db, revision, core_id, parent_key, bot_agent)?,
        None => None,
    };
    let mut rows = db.prepare_cached(
        HELPER_VIEWS,
    )?;
    let mut latest_task = db.prepare(
        "SELECT at_ms,state,
                (SELECT text FROM journal sent WHERE sent.kind='task' AND sent.id>?1
                 AND sent.core_id=?2 AND sent.address=?3 AND sent.created_ms=?4
                 AND sent.state!='not_sent' ORDER BY sent.id DESC LIMIT 1)
         FROM journal WHERE id=(
             SELECT max(id) FROM (
                 SELECT id FROM journal WHERE id=?1 AND kind='task'
                 UNION ALL SELECT max(id) FROM journal WHERE kind='task' AND core_id=?2
                     AND address=?3 AND created_ms=?4 AND state!='not_sent'
             ))",
    )?;
    let mut latest_reply = db.prepare(
        "SELECT id,substr(text,1,?5),at_ms,
                boundary>=(SELECT coalesce(max(id),0) FROM journal task
                    WHERE task.kind='task' AND task.core_id=?2 AND task.address=?3 AND task.created_ms=?4
                      AND task.state!='not_sent')
         FROM helper_replies WHERE reply_for=?1 ORDER BY boundary DESC,captured_ns DESC,id DESC LIMIT 1",
    )?;
    let mut helpers = Vec::new();
    let mut found = rows.query(params![
        parent_key,
        core_id,
        recent_launches as i64,
        live_keys,
        RECENT_LAUNCHES as i64,
        bot_agent,
        last_answer,
    ])?;
    while let Some(row) = found.next()? {
        let launch: i64 = row.get(0)?;
        let key: String = row.get(1)?;
        let terminal = agents
            .iter()
            .find(|agent| agent.launch_key() == Some(key.as_str()));
        let saved: Option<(String, u64)> = row
            .get::<_, Option<String>>(2)?
            .zip(row.get::<_, Option<u64>>(3)?);
        let launch_state: String = row.get(7)?;
        // Without a terminal: a launch that has not happened yet, or one that failed.
        let (address, created_ms) = terminal
            .map(|terminal| (terminal.address.clone(), terminal.created_ms))
            .or(saved)
            .unwrap_or_default();
        let state = match terminal {
            Some(terminal) => terminal.state.clone(),
            None if !address.is_empty() => "gone".into(),
            None if launch_state == "pending" => "starting".into(),
            None => "failed".into(),
        };
        let (task_at_ms, task_state, current_task): (i64, String, Option<String>) = latest_task
            .query_row(params![launch, core_id, address, created_ms], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        let reply = latest_reply
            .query_row(params![key, core_id, address, created_ms, reply_chars as i64 + 1], |row| {
                let text: String = row.get(1)?;
                let truncated = text.chars().count() > reply_chars;
                Ok((
                    SavedReply {
                        id: row.get(0)?,
                        text: if truncated {
                            text.chars().take(reply_chars).collect()
                        } else {
                            text
                        },
                        at_ms: row.get(2)?,
                        truncated,
                    },
                    row.get::<_, bool>(3)?,
                ))
            })
            .optional()?;
        let answered = reply.as_ref().is_some_and(|(_, newest)| *newest);
        helpers.push(View {
            address,
            created_ms,
            name: row.get(8)?,
            terminal: row.get(4)?,
            template: row.get(10)?,
            model: row.get(11)?,
            model_label: None,
            difficulty: row.get(9)?,
            kind: row.get(14)?,
            is_review: row.get::<_, i64>(13)? != 0,
            task: row.get(5)?,
            current_task,
            open_task: None,
            launch_key: key,
            sidebar_summary: None,
            started_ms: row.get(6)?,
            state,
            status: terminal.and_then(|terminal| terminal.status.clone()),
            reason: terminal.and_then(|terminal| terminal.reason.clone()),
            exit_code: terminal.and_then(|terminal| terminal.exit_code),
            answered,
            reply: reply.map(|(reply, _)| reply),
            delivered: task_state != "not_sent",
            task_at_ms,
            detail: row.get(12)?,
        });
    }
    Ok(helpers)
}

type AnswerScope = (String, String, Option<String>);

#[derive(Default)]
pub(crate) struct ViewCache {
    answers: std::sync::Mutex<(i64, HashMap<AnswerScope, Option<i64>>)>,
    archived: std::sync::Mutex<Option<(i64, String, String, Vec<ArchivedParent>)>>,
}

pub(crate) const LAST_ANSWER: &str =
    "WITH parent_keys(key) AS (
                 SELECT ?1 UNION SELECT launch_key FROM journal
                 WHERE ?3 IS NOT NULL AND agent=?3 AND core_id=?2 AND launch_key IS NOT NULL
             )
             -- Walks the replies from the newest, through indexes alone, to the first that answers a helper of this
             -- parent. Asking each helper for its newest reply read thousands of rows after every commit.
             SELECT h.launch FROM journal r INDEXED BY journal_reply_launches
             CROSS JOIN journal k ON k.launch_key=r.reply_for
             CROSS JOIN helpers h ON h.launch=k.id
             CROSS JOIN journal j ON j.id=h.launch
             WHERE r.kind='reply' AND r.reply_for IS NOT NULL
               AND +h.parent_key IN (SELECT key FROM parent_keys) AND +j.core_id=?2
               AND r.id=(SELECT id FROM helper_replies WHERE reply_for=j.launch_key
                 ORDER BY boundary DESC,captured_ns DESC,id DESC LIMIT 1)
               AND coalesce((SELECT after_id FROM journal_reply_boundaries WHERE reply_id=r.id),r.id)
                 >=coalesce((SELECT max(t.id) FROM journal t WHERE t.kind='task' AND t.core_id=j.core_id
                 AND t.address=j.address AND t.created_ms=j.created_ms AND t.state!='not_sent'),j.id)
             ORDER BY r.id DESC LIMIT 1";

impl ViewCache {
    fn last_answer(
        &self, db: &Connection, revision: i64, core: &str, parent: &str, bot: Option<&str>,
    ) -> Result<Option<i64>, StoreError> {
        let scope = (core.to_owned(), parent.to_owned(), bot.map(str::to_owned));
        {
            let cache = self.answers.lock().map_err(|_| StoreError)?;
            if cache.0 == revision && let Some(answer) = cache.1.get(&scope) {
                return Ok(*answer);
            }
        }
        // A late reply can belong to any older child. Memoize that lookup until
        // SQLite reports a commit, including commits made by external hooks.
        let answer = db.prepare_cached(
            LAST_ANSWER,
        )?.query_row(params![parent, core, bot], |row| row.get(0)).optional()?;
        let mut cache = self.answers.lock().map_err(|_| StoreError)?;
        if revision >= cache.0 {
            if cache.0 != revision || cache.1.len() >= 128 {
                *cache = (revision, HashMap::new());
            }
            cache.1.insert(scope, answer);
        }
        Ok(answer)
    }
}

/// For the workspace roster: which of `agents` are helpers, by launch key, and the agent that started each.
pub(crate) fn parents(
    history: &History,
    core_id: &str,
    agents: &[Terminal],
) -> Result<HashMap<String, Option<ParentRef>>, StoreError> {
    let db = history.reader()?;
    let mut parent = db.prepare_cached(
        "SELECT p.address,p.created_ms FROM helpers h
         JOIN journal j ON j.id=h.launch LEFT JOIN journal p ON p.launch_key=h.parent_key
         WHERE j.launch_key=?1 AND j.core_id=?2",
    )?;
    let mut helpers = HashMap::new();
    for key in agents.iter().filter_map(Terminal::launch_key) {
        let found = parent
            .query_row(params![key, core_id], |row| {
                Ok(row
                    .get::<_, Option<String>>(0)?
                    .zip(row.get::<_, Option<u64>>(1)?))
            })
            .optional()?;
        if let Some(found) = found {
            helpers.insert(
                key.to_owned(),
                found.map(|(address, created_ms)| ParentRef {
                    address,
                    created_ms,
                }),
            );
        }
    }
    Ok(helpers)
}

// Walk the live keys first. A core can contain thousands of retired sessions.
const LIVE_PARENTS: &str =
    "SELECT p.address,p.created_ms
     FROM (SELECT DISTINCT value FROM json_each(?2)) live
     CROSS JOIN journal p ON p.launch_key=live.value
     WHERE p.core_id=?1 AND p.address IS NOT NULL AND p.created_ms IS NOT NULL
       AND (EXISTS (SELECT 1 FROM native_children c WHERE c.launch=p.id)
        OR EXISTS (SELECT 1 FROM helpers h CROSS JOIN journal j ON h.launch=j.id
                   WHERE h.parent_key=p.launch_key AND j.core_id=p.core_id AND j.address IS NOT NULL))";

/// Live parent sessions with saved child terminals, including those whose children all closed.
pub(crate) fn session_parents(history: &History, core_id: &str, agents: &[Terminal]) -> Result<Vec<ParentRef>, StoreError> {
    let keys: Vec<_> = agents.iter().filter(|agent| agent.state == "live").filter_map(Terminal::launch_key).collect();
    if keys.is_empty() { return Ok(Vec::new()); }
    let keys = serde_json::to_string(&keys).map_err(|_| StoreError)?;
    let db = history.reader()?;
    let mut query = db.prepare_cached(LIVE_PARENTS)?;
    Ok(query.query_map(params![core_id, keys], |row| Ok(ParentRef { address: row.get(0)?, created_ms: row.get(1)? }))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// An ended delegating session can outlive both its terminal and the Core that ran it.
#[derive(Clone, Serialize)]
pub(crate) struct ArchivedParent {
    core: String,
    agent: String,
    session: ParentRef,
    delegated_by: Option<ParentRef>,
    revision: i64,
}

pub(crate) fn archived_parents(history: &History, core_id: &str, agents: &[Terminal]) -> Result<Vec<ArchivedParent>, StoreError> {
    let live: Vec<_> = agents.iter().filter(|agent| agent.state == "live").filter_map(Terminal::launch_key).collect();
    let mut live = live;
    live.sort_unstable();
    let live = serde_json::to_string(&live).map_err(|_| StoreError)?;
    let revision = history.signature()?;
    let cache = &history.helper_views().archived;
    if let Some((saved, core, keys, rows)) = &*cache.lock().map_err(|_| StoreError)?
        && *saved == revision && core == core_id && keys == &live
    {
        return Ok(rows.clone());
    }
    let db = history.reader()?;
    // The last journal row for each child invalidates the Mac's cached listing on a late reply.
    let mut query = db.prepare_cached(
        "WITH owners(launch,revision) AS (
           SELECT p.id,max((SELECT max(e.id) FROM journal e WHERE e.core_id=j.core_id
                      AND e.address=j.address AND e.created_ms=j.created_ms))
             FROM helpers h JOIN journal j ON j.id=h.launch JOIN journal p ON p.launch_key=h.parent_key
             WHERE p.core_id=j.core_id AND j.address IS NOT NULL AND j.created_ms IS NOT NULL GROUP BY p.id
           UNION ALL SELECT launch,sum(revision) FROM native_children GROUP BY launch
         )
         SELECT p.core_id,p.agent,p.address,p.created_ms,up.address,up.created_ms,sum(owners.revision)
         FROM owners JOIN journal p ON p.id=owners.launch
         LEFT JOIN helpers parent_link ON parent_link.launch=p.id
         LEFT JOIN journal up ON up.launch_key=parent_link.parent_key AND up.core_id=p.core_id
         WHERE p.address IS NOT NULL AND p.created_ms IS NOT NULL
           AND (p.core_id!=?1 OR p.launch_key NOT IN (SELECT value FROM json_each(?2)))
           AND (parent_link.launch IS NULL OR (up.address IS NOT NULL AND up.created_ms IS NOT NULL))
         GROUP BY p.id ORDER BY p.id DESC"
    )?;
    let rows = query.query_map(params![core_id, live], |row| {
        let ancestor = row.get::<_,Option<String>>(4)?.zip(row.get::<_,Option<u64>>(5)?);
        Ok(ArchivedParent {
            core: row.get(0)?, agent: row.get(1)?,
            session: ParentRef { address: row.get(2)?, created_ms: row.get(3)? },
            delegated_by: ancestor.map(|(address,created_ms)| ParentRef { address, created_ms }),
            revision: row.get(6)?,
        })
    })?.collect::<Result<Vec<_>,_>>()?;
    let mut cached = cache.lock().map_err(|_| StoreError)?;
    if cached.as_ref().is_none_or(|(saved, ..)| revision >= *saved) {
        *cached = Some((revision, core_id.to_owned(), live, rows.clone()));
    }
    Ok(rows)
}

/// Whether any helper was ever started, so a workspace without helpers asks Core nothing for them.
pub(super) fn any(history: &History) -> Result<bool, StoreError> {
    Ok(history
        .db()?
        .query_row("SELECT EXISTS(SELECT 1 FROM helpers)", [], |row| row.get(0))?)
}

// Find the launch row by its primary key and the latest session task using the session index. An OR with
// ORDER BY id DESC makes SQLite walk every newer task by kind while the bridge holds the journal lock.
// A follow-up that was refused never reached the helper: it still works on the task before.
const LATEST_TASK: &str = "SELECT id,at_ms FROM journal WHERE id=(
    SELECT max(id) FROM (
        SELECT id FROM journal WHERE id=?1 AND kind='task'
        UNION ALL
        SELECT max(id) FROM journal WHERE core_id=?2 AND address=?3 AND created_ms=?4 AND kind='task'
            AND state!='not_sent'
    )
)";

/// The task `helper` works on, or worked on last.
pub(super) fn working_on(history: &History, core_id: &str, helper: &View) -> Result<i64, StoreError> {
    let db = history.reader()?;
    let launch: i64 =
        db.query_row("SELECT id FROM journal WHERE launch_key=?1", [&helper.launch_key], |row| row.get(0))?;
    Ok(db.query_row(LATEST_TASK, params![launch, core_id, helper.address, helper.created_ms], |row| row.get(0))?)
}

/// Latest task id for a helper launch key, if it exists in `journal`.
pub(super) fn latest_task_for_launch(
    history: &History,
    core_id: &str,
    agent: &Terminal,
    key: &str,
) -> Result<Option<i64>, StoreError> {
    let db = history.reader()?;
    let Some(launch): Option<i64> = db
        .query_row("SELECT id FROM journal WHERE launch_key=?1", [key], |row| row.get(0))
        .optional()?
    else {
        return Ok(None);
    };
    Ok(db
        .query_row(LATEST_TASK, params![launch, core_id, agent.address, agent.created_ms], |row| row.get(0))
        .optional()?)
}

/// Ended helpers in `agents` whose latest task has no saved reply after it, with that task's id.
pub(super) fn ended_unanswered<'a>(
    history: &History,
    core_id: &str,
    agents: &'a [Terminal],
) -> Result<Vec<(&'a Terminal, i64)>, StoreError> {
    // Inspect one consistent snapshot without reserving the message writer
    // for every ended terminal on the machine.
    let mut reader = history.reader()?;
    let db = reader.transaction()?;
    let mut helper = db.prepare_cached(
        "SELECT j.id FROM helpers h JOIN journal j ON j.id=h.launch
         WHERE j.launch_key=?1 AND j.core_id=?2",
    )?;
    let mut latest_task = db.prepare_cached(LATEST_TASK)?;
    let mut answered = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM helper_replies WHERE reply_for=?1 AND id>?2 AND boundary>=?2)",
    )?;
    let mut ended = Vec::new();
    for agent in agents {
        if agent.state == "live" {
            continue;
        }
        let Some(key) = agent.launch_key() else {
            continue;
        };
        let Some(launch): Option<i64> = helper
            .query_row(params![key, core_id], |row| row.get(0))
            .optional()?
        else {
            continue;
        };
        let Some(task): Option<i64> = latest_task
            .query_row(
                params![launch, core_id, agent.address, agent.created_ms],
                |row| row.get(0),
            )
            .optional()?
        else {
            continue;
        };
        let has_reply: bool = answered
            .query_row(params![key, task], |row| row.get(0))
            .optional()?
            .unwrap_or(false);
        if !has_reply {
            ended.push((agent, task));
        }
    }
    Ok(ended)
}

/// A live helper selected by `overdue` as ready to stop.
pub(super) struct Overdue<'a> {
    pub(super) terminal: &'a Terminal,
    /// When the helper went unanswered past its limit: `(task_id, is_hard)`.
    /// `None` when it answered past `stop_after_seconds`.
    pub(super) unanswered_task: Option<(i64, bool)>,
    /// Whether this helper is an Antigravity CLI launch.
    pub(super) antigravity: bool,
    /// Whether the latest task has already exceeded the unanswered time limit
    /// (`stop_unanswered_after_seconds` / `stop_unanswered_hard_after_seconds`).
    pub(super) past_unanswered_limit: bool,
}

/// The running helpers among `agents` whose time is up: the ones to stop. One that answered its latest task
/// before `answered_before_ms` and is not working again (including active tool activity in `drafts`); or one that
/// was given its latest task before `asked_before_ms` (the second time for a hard helper) and has not answered it,
/// whether it is stuck at a prompt or still working. A follow-up is a new task, so both times count again from it.
pub(super) fn overdue<'a>(
    history: &History,
    core_id: &str,
    agents: &'a [Terminal],
    drafts: &crate::live_reply::Drafts,
    answered_before_ms: i64,
    asked_before_ms: (i64, i64),
) -> Result<Vec<Overdue<'a>>, StoreError> {
    let db = history.db()?;
    let mut helper = db.prepare_cached(
        "SELECT j.id,
                h.difficulty='hard',
                coalesce(json_extract(CASE WHEN json_valid(j.launch_runtime) THEN j.launch_runtime END, '$.harness')='Antigravity CLI', 0)
                    OR lower(h.template) LIKE '%antigravity%'
         FROM helpers h JOIN journal j ON j.id=h.launch
         WHERE j.launch_key=?1 AND j.core_id=?2",
    )?;
    let mut latest_task = db.prepare_cached(LATEST_TASK)?;
    let mut answer = db.prepare_cached(
        "SELECT at_ms FROM helper_replies WHERE reply_for=?1 AND id>?2 AND boundary>=?2
         ORDER BY boundary DESC,captured_ns DESC,id DESC LIMIT 1",
    )?;
    let mut due = Vec::new();
    for agent in agents {
        let Some(key) = agent.launch_key().filter(|_| agent.require_live().is_ok()) else {
            continue;
        };
        let launch: Option<(i64, bool, bool)> = helper
            .query_row(params![key, core_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()?;
        let Some((launch, hard, db_antigravity)) = launch else {
            continue;
        };
        let antigravity = db_antigravity
            || agent.status.as_ref().is_some_and(|s| s.app == "antigravity")
            || agent
                .template
                .as_deref()
                .is_some_and(|t| t.to_ascii_lowercase().contains("antigravity"));
        let asked_before_ms = if hard { asked_before_ms.1 } else { asked_before_ms.0 };
        let (task, asked_ms): (i64, i64) = latest_task.query_row(
            params![launch, core_id, agent.address, agent.created_ms],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let answered_ms: Option<i64> = answer
            .query_row(params![key, task], |row| row.get(0))
            .optional()?;
        let past_unanswered_limit = asked_ms <= asked_before_ms;
        let active_tool = match drafts.helper_activity(key, asked_ms) {
            Ok(activity) => activity.is_some_and(|activity| activity.running),
            Err(error) => {
                eprintln!("Could not check helper draft activity for {key}: {error:?}");
                false
            }
        };
        let working = agent
            .status
            .as_ref()
            .is_some_and(|status| status.state == "working")
            || active_tool;
        match answered_ms {
            Some(answered_ms) if !working && answered_ms <= answered_before_ms => due.push(Overdue {
                terminal: agent,
                unanswered_task: None,
                antigravity,
                past_unanswered_limit,
            }),
            Some(_) if active_tool && past_unanswered_limit => due.push(Overdue {
                terminal: agent,
                unanswered_task: None,
                antigravity,
                past_unanswered_limit,
            }),
            None if past_unanswered_limit => due.push(Overdue {
                terminal: agent,
                unanswered_task: Some((task, hard)),
                antigravity,
                past_unanswered_limit,
            }),
            _ => {}
        }
    }
    Ok(due)
}

/// A live unanswered Antigravity helper eligible for budget/polling guardrails.
pub(super) struct LiveUnansweredAntigravity<'a> {
    pub(super) terminal: &'a Terminal,
    pub(super) key: &'a str,
    pub(super) task: i64,
    pub(super) conversation_id: Option<String>,
    pub(super) session_usage_ctx: Option<i64>,
}

/// Returns live unanswered Antigravity helpers among `agents`, along with their bound
/// conversation ID and last reported `session_usage.context_tokens` (if any).
pub(super) fn live_unanswered_antigravity<'a>(
    history: &History,
    core_id: &str,
    agents: &'a [Terminal],
) -> Result<Vec<LiveUnansweredAntigravity<'a>>, StoreError> {
    let db = history.db()?;
    let mut helper = db.prepare_cached(
        "SELECT j.id,
                coalesce(
                    coalesce(json_extract(CASE WHEN json_valid(j.launch_runtime) THEN j.launch_runtime END, '$.harness')='Antigravity CLI', 0)
                        OR lower(h.template) LIKE '%antigravity%',
                    0
                ),
                coalesce(s.conversation, j.usage_thread),
                json_extract(CASE WHEN json_valid(j.session_usage) THEN j.session_usage END, '$.context_tokens')
         FROM helpers h
         JOIN journal j ON j.id=h.launch
         LEFT JOIN antigravity_sessions s ON s.launch=j.id
         WHERE j.launch_key=?1 AND j.core_id=?2",
    )?;
    let mut latest_task = db.prepare_cached(LATEST_TASK)?;
    let mut has_reply = db.prepare_cached(
        "SELECT 1 FROM helper_replies WHERE reply_for=?1 AND id>?2 AND boundary>=?2 LIMIT 1",
    )?;
    let mut out = Vec::new();
    for agent in agents {
        let Some(key) = agent.launch_key().filter(|_| agent.require_live().is_ok()) else {
            continue;
        };
        let row: Option<(i64, bool, Option<String>, Option<i64>)> = helper
            .query_row(params![key, core_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        let Some((launch, db_antigravity, conversation_id, session_usage_ctx)) = row else {
            continue;
        };
        let antigravity = db_antigravity
            || agent.status.as_ref().is_some_and(|s| s.app == "antigravity")
            || agent
                .template
                .as_deref()
                .is_some_and(|t| t.to_ascii_lowercase().contains("antigravity"));
        if !antigravity {
            continue;
        }
        let task: i64 = latest_task.query_row(
            params![launch, core_id, agent.address, agent.created_ms],
            |r| r.get(0),
        )?;
        let answered: Option<i64> = has_reply
            .query_row(params![key, task], |r| r.get(0))
            .optional()?;
        if answered.is_none() {
            out.push(LiveUnansweredAntigravity {
                terminal: agent,
                key,
                task,
                conversation_id,
                session_usage_ctx,
            });
        }
    }
    Ok(out)
}

/// `helper list` for the agent: the running helpers, then the names of ended ones whose answers it can still read.
pub(super) fn list_text(helpers: &[View], limit: Option<usize>, stop_after_seconds: u64) -> String {
    if helpers.is_empty() {
        return "You have no helpers. Start one with: swarmhub-herdr helper start --kind KIND TASK (or --difficulty easy|medium|hard)".into();
    }
    let running: Vec<&View> = helpers
        .iter()
        .rev()
        .filter(|helper| helper.holds_a_place())
        .collect();
    let limit = limit.map_or_else(String::new, |limit| format!(" of the {limit} allowed"));
    let mut text = format!(
        "Running helpers: {}{limit}. A helper is stopped {stop_after_seconds} seconds after it answers unless you send it a follow-up; its answer stays readable.",
        running.len()
    );
    for helper in running {
        text.push_str(&format!(
            "\n{} · {} · {} · {} · {} · {}",
            helper.name,
            helper.tier_label(),
            helper.model,
            helper.address,
            helper.phase(),
            one_line(&helper.task, 80)
        ));
    }
    // A name read back gives its newest helper, so one that runs again is not also listed as ended.
    let mut ended: Vec<&View> = Vec::new();
    for helper in helpers {
        let runs = helpers
            .iter()
            .any(|other| other.holds_a_place() && other.name == helper.name);
        if !runs && ended.len() < 12 && ended.iter().all(|seen| seen.name != helper.name) {
            ended.push(helper);
        }
    }
    ended.reverse();
    let names = |answered: bool| {
        ended
            .iter()
            .filter(|helper| helper.answered == answered)
            .map(|helper| helper.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !names(true).is_empty() {
        text.push_str(&format!(
            "\nEnded (read an answer with `swarmhub-herdr helper read NAME`): {}",
            names(true)
        ));
    }
    if !names(false).is_empty() {
        text.push_str(&format!("\nStopped without an answer: {}", names(false)));
    }
    text
}

/// `helper read` for the agent. `unanswered_seconds` is how long the workspace lets a helper go without answering.
pub(super) fn read_text(
    helper: &View,
    screen: Option<(usize, &str)>,
    unanswered_seconds: u64,
) -> String {
    let mut text = format!(
        "{} ({}, {} {}, {}): {}\nTask: {}\n",
        helper.name,
        helper.tier_label(),
        helper.template,
        helper.model,
        helper.address,
        helper.phase(),
        one_line(&helper.task, 300)
    );
    if let Some((lines, screen)) = screen {
        let shown: Vec<&str> = screen.lines().map(str::trim_end).collect();
        let shown = &shown[..shown
            .iter()
            .rposition(|line| !line.is_empty())
            .map_or(0, |last| last + 1)];
        text.push_str(&format!("Its terminal screen, last {lines} lines:\n"));
        text.push_str(&shown[shown.len().saturating_sub(lines)..].join("\n"));
        return text;
    }
    let gave_up = format!(
        "The workspace stops a helper that has not answered {unanswered_seconds} seconds after its task was sent."
    );
    match &helper.reply {
        Some(reply) => {
            if helper.answered {
                text.push_str("Answer:\n");
            } else if helper.holds_a_place() {
                text.push_str("No answer to its latest task yet. Its previous answer:\n");
            } else {
                text.push_str(&format!(
                    "It was stopped without an answer to its latest task. {gave_up} Its previous answer:\n"
                ));
            }
            text.push_str(&reply.text);
            if reply.truncated {
                text.push_str(
                    "\n[The answer is longer; ask the helper to write long results to a file.]",
                );
            }
        }
        None if helper.working() => text.push_str(&format!(
            "No answer saved yet. Wait with: swarmhub-herdr helper wait {}",
            helper.name
        )),
        None if helper.holds_a_place() => text.push_str(&format!(
            "No answer was saved. See its screen with: swarmhub-herdr helper read {} --lines 30",
            helper.name
        )),
        None if helper.state == "failed" => text.push_str("It never ran, so there is no answer."),
        None => text.push_str(&format!(
            "It was stopped without an answer. {gave_up} Its last screen: swarmhub-herdr helper read {} --lines 30",
            helper.name
        )),
    }
    text
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::State as DeliveryState;

    const POLICY: &str =
        r#"{"max_running":2,"difficulties":{"easy":{"template":"fixture","model":"small"}}}"#;

    fn wanted<'a>(parent_key: &'a str, name: Option<&'a str>) -> Wanted<'a> {
        Wanted {
            review_every_tool: false,
            core: "core",
            parent_key,
            parent_address: "t7",
            name,
            difficulty: Difficulty::Easy,
            template: "fixture",
            model: "small",
            runtime: "{}",
            task: "Count the files",
            review_check: None,
        }
    }

    fn terminal(address: &str, key: &str, state: &str, status: Option<&str>) -> Terminal {
        serde_json::from_value(serde_json::json!({
            "address":address,"name":null,"state":state,"status":status.map(|state| serde_json::json!({"state":state})),
            "template":"fixture","created_ms":42,"exit_code":null,
            "reason":(state != "live").then_some("killed"),"first_message":null,
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }))
        .unwrap()
    }

    #[test]
    fn helper_views_reject_older_revision_overwrites() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let older = history.signature().unwrap();
        let newer = older + 1;
        let view = history.helper_views();
        let db = history.reader().unwrap();
        assert_eq!(view.last_answer(&db, newer, "core", "parent", None).unwrap(), None);
        assert_eq!(view.last_answer(&db, older, "core", "other", None).unwrap(), None);
        let answers = view.answers.lock().unwrap();
        assert_eq!(answers.0, newer);
        assert_eq!(answers.1.len(), 1);
        assert!(answers.1.contains_key(&("core".into(), "parent".into(), None)));

        *view.archived.lock().unwrap() = Some((newer, "new-core".into(), "[]".into(), Vec::new()));
        assert!(archived_parents(&history, "old-core", &[]).unwrap().is_empty());
        let archived = view.archived.lock().unwrap();
        let (revision, core, ..) = archived.as_ref().unwrap();
        assert_eq!((*revision, core.as_str()), (newer, "new-core"));
    }

    #[test]
    fn helper_views_keep_live_children_and_invalidate_a_late_archived_answer() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let (_, parent) = history.start_launch("core", "lead", "Lead", None, "{}", "").unwrap().unwrap();
        let (old_id, old) = history.start_launch("core", "first", "First", None, "{}", "").unwrap().unwrap();
        let (live_id, live) = history.start_launch("core", "live", "Live", None, "{}", "").unwrap().unwrap();
        let agents = [terminal("live", &live, "live", None)];
        history.finish(old_id, DeliveryState::Sent, None, Some(&terminal("old", &old, "finished", None))).unwrap();
        history.finish(live_id, DeliveryState::Sent, None, Some(&agents[0])).unwrap();
        let writer = history.db().unwrap();
        writer.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2000)
             INSERT INTO journal (kind,core_id,agent,text,at_ms,state,launch_key,address,created_ms)
             SELECT 'task','core','older','Task',0,'sent','older-'||i,'address-'||i,42 FROM n",
        ).unwrap();
        writer.execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
             SELECT id,?1,launch_key,'easy','fixture','small' FROM journal WHERE launch_key LIKE 'older-%' OR id IN (?2,?3)",
            params![parent, old_id, live_id],
        ).unwrap();

        for _ in 0..2 {
            let recent = views(&history, "core", &parent, &agents, 50, 0).unwrap();
            assert_eq!(recent.len(), RECENT_LAUNCHES + 1);
            assert!(recent.iter().any(|helper| helper.launch_key == live && helper.live()));
            assert!(!recent.iter().any(|helper| helper.launch_key == old));
        }

        // A hook uses a separate SQLite connection while the writer mutex is still held.
        assert!(crate::history::publish_reply(history.file(), &old, "Agent", "Late answer", None).unwrap());
        let recent = views(&history, "core", &parent, &agents, 50, 0).unwrap();
        assert_eq!(recent.len(), RECENT_LAUNCHES + 2);
        assert!(recent.iter().any(|helper| helper.launch_key == old && helper.answered));
    }

    #[test]
    fn cold_roster_links_live_helpers_independently_of_archived_listings() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let policy = Policy::parse(POLICY.as_bytes()).unwrap();
        let mut live = Vec::new();
        for (address, state) in [("old", "finished"), ("p", "live")] {
            let (id, key) = history.start_launch("core", "lead", "Lead", None, "{}", "").unwrap().unwrap();
            let owner = terminal(address, &key, state, None);
            history.finish(id, DeliveryState::Sent, None, Some(&owner)).unwrap();
            let child = admit(&mut history.db().unwrap(), &policy, &HashSet::new(), &wanted(&key, None))
                .unwrap().unwrap();
            let worker = terminal(&format!("h-{address}"), &child.key, state, Some("working"));
            history.finish(child.record, DeliveryState::Sent, None, Some(&worker)).unwrap();
            if state == "live" {
                live.extend([owner, worker]);
            }
        }

        // A fresh client can fetch the live listing using just the roster's parent reference.
        let links = parents(&history, "core", &live).unwrap();
        let owner = serde_json::json!({"address": "p", "created_ms": 42});
        assert_eq!(serde_json::json!(links[live[1].launch_key().unwrap()]), owner);
        assert_eq!(serde_json::json!(session_parents(&history, "core", &live).unwrap()), serde_json::json!([owner]));
        let archives = archived_parents(&history, "core", &live).unwrap();
        assert_eq!(archives.len(), 1);
        assert_eq!(archives[0].session.address, "old");
        let listing = views(&history, "core", live[0].launch_key().unwrap(), &live, 50, 0).unwrap();
        let rows = serde_json::json!(listing);
        assert_eq!(rows[0]["address"], "h-p");
        assert_eq!(rows[0]["created_ms"], 42);
        assert_eq!(rows[0]["state"], "live");
        assert_eq!(rows[0]["status"]["state"], "working");
        assert_eq!(rows[0]["answered"], false);
        assert!(rows[0]["reply"].is_null());
    }

    #[test]
    fn the_workspace_counts_running_helpers_per_parent_and_records_each_one() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let policy = Policy::parse(POLICY.as_bytes()).unwrap();
        let (parent_record, parent) = history
            .start_launch("core", "lead", "Lead", None, "{}", "")
            .unwrap()
            .unwrap();
        let (_, other) = history
            .start_launch("core", "other", "Other", None, "{}", "")
            .unwrap()
            .unwrap();
        let admit = |live: &[&str], wanted: &Wanted<'_>| {
            let live: HashSet<&str> = live.iter().copied().collect();
            admit(&mut history.db().unwrap(), &policy, &live, wanted).unwrap()
        };
        let finish = |admitted: &Admitted, address: &str| {
            history
                .finish(
                    admitted.record,
                    DeliveryState::Sent,
                    None,
                    Some(&terminal(address, &admitted.key, "live", Some("working"))),
                )
                .unwrap();
        };

        let first = admit(&[], &wanted(&parent, None)).unwrap();
        assert_eq!(
            (first.name.as_str(), first.terminal.as_str()),
            ("easy-1", "easy-1-t7")
        );
        // A launch that is still starting holds its place and its name.
        assert!(
            admit(&[], &wanted(&parent, Some("easy-1")))
                .unwrap_err()
                .contains("still running")
        );
        let second = admit(&[], &wanted(&parent, Some("tests"))).unwrap();
        assert!(
            admit(&[], &wanted(&parent, None))
                .unwrap_err()
                .contains("limit is 2")
        );
        finish(&first, "t8");
        finish(&second, "t9");
        // Core says both run: still full. Another agent has its own count.
        let both = [first.key.as_str(), second.key.as_str()];
        assert!(admit(&both, &wanted(&parent, None)).is_err());
        assert!(admit(&both, &wanted(&other, None)).is_ok());
        // One ended: a place is free, and its name can be used again.
        let third = admit(&[second.key.as_str()], &wanted(&parent, Some("easy-1"))).unwrap();
        assert_eq!(third.terminal, "easy-1-t7");
        assert!(
            admit(&[], &wanted(&parent, Some(&"x".repeat(32))))
                .unwrap_err()
                .contains("shorter")
        );

        // The saved record carries the parent, difficulty, model and task; the newest comes first.
        let agents = [
            terminal("t8", &first.key, "finished", None),
            terminal("t9", &second.key, "live", Some("working")),
        ];
        let listed = views(&history, "core", &parent, &agents, 5, RECENT_LAUNCHES).unwrap();
        // `third` has no terminal yet: the agent's commands see it starting, and the HTTP list leaves it out.
        assert_eq!(listed.len(), 3);
        assert_eq!(
            (
                listed[0].name.as_str(),
                listed[0].state.as_str(),
                listed[0].phase().as_str()
            ),
            ("easy-1", "starting", "starting")
        );
        assert!(listed[0].working() && !listed[0].live());
        history
            .finish(
                third.record,
                DeliveryState::NotSent,
                Some("no such template"),
                None,
            )
            .unwrap();
        let mut listed = views(&history, "core", &parent, &agents, 5, RECENT_LAUNCHES).unwrap();
        assert_eq!(listed[0].phase(), "could not be started: no such template");
        assert!(!listed[0].working() && !listed[0].holds_a_place());
        listed.remove(0);
        let tests = &listed[0];
        assert_eq!(
            (
                tests.name.as_str(),
                tests.address.as_str(),
                tests.created_ms,
                tests.difficulty.as_str(),
                tests.model.as_str(),
                tests.task.as_str(),
                tests.state.as_str(),
            ),
            (
                "tests",
                "t9",
                42,
                "easy",
                "small",
                "Count the files",
                "live"
            )
        );
        assert!(tests.working() && tests.reply.is_none() && !tests.answered);
        assert!(tests.current_task.is_none());
        assert_eq!(listed[1].phase(), "stopped without an answer");
        assert_eq!(
            read_text(&listed[1], None, 1800).lines().last().unwrap(),
            "It was stopped without an answer. The workspace stops a helper that has not answered 1800 seconds after its task was sent. Its last screen: swarmhub-herdr helper read easy-1 --lines 30"
        );
        assert!(!listed[1].working());

        // A saved reply answers the task; the list carries a bounded copy of it.
        assert!(
            crate::history::publish_reply(
                history.file(),
                &second.key,
                "Agent",
                "Seven files",
                None
            )
            .unwrap()
        );
        let mut listed = views(&history, "core", &parent, &agents, 5, RECENT_LAUNCHES).unwrap();
        listed.remove(0);
        let reply = listed[0].reply.as_ref().unwrap();
        assert_eq!((reply.text.as_str(), reply.truncated), ("Seven", true));
        assert!(listed[0].answered && !listed[0].working());
        assert_eq!(listed[0].phase(), "answered");
        let text = read_text(&listed[0], None, 1800);
        assert!(text.starts_with(
            "tests (easy, fixture small, t9): answered\nTask: Count the files\nAnswer:\nSeven"
        ));
        assert_eq!(
            list_text(&listed, Some(2), 60),
            "Running helpers: 1 of the 2 allowed. A helper is stopped 60 seconds after it answers unless you send it a follow-up; its answer stays readable.\n\
             tests · easy · small · t9 · answered · Count the files\n\
             Stopped without an answer: easy-1"
        );
        assert_eq!(
            read_text(&listed[0], Some((2, "one\ntwo  \nthree\n\n")), 1800)
                .lines()
                .skip(2)
                .collect::<Vec<_>>(),
            ["Its terminal screen, last 2 lines:", "two", "three"]
        );

        // Helpers are found under their parent only, and marked with it for the roster.
        let of_other = views(&history, "core", &other, &agents, 5, RECENT_LAUNCHES).unwrap();
        assert_eq!(of_other.len(), 1);
        assert_eq!(of_other[0].state, "starting");
        assert!(
            views(&history, "elsewhere", &parent, &agents, 5, RECENT_LAUNCHES)
                .unwrap()
                .is_empty()
        );
        let everyone = [
            terminal("t8", &first.key, "finished", None),
            terminal("t9", &second.key, "live", Some("done")),
            terminal("t7", &parent, "live", None),
        ];
        // The parent's own launch has no terminal recorded yet: its helpers are known as helpers all the same.
        let marked = parents(&history, "core", &everyone).unwrap();
        assert_eq!(marked.len(), 2);
        assert!(marked[&second.key].is_none());
        history
            .finish(parent_record, DeliveryState::Sent, None, Some(&everyone[2]))
            .unwrap();
        let marked = parents(&history, "core", &everyone).unwrap();
        let of_second = marked[&second.key].as_ref().unwrap();
        assert_eq!(
            (of_second.address.as_str(), of_second.created_ms),
            ("t7", 42)
        );
        assert!(marked.contains_key(&first.key) && !marked.contains_key(&parent));
        assert!(
            parents(&history, "elsewhere", &everyone)
                .unwrap()
                .is_empty()
        );

        // An answered, idle helper is due once its answer is old enough. The parent and an ended helper never are.
        assert!(any(&history).unwrap());
        let answered_at = listed[0].reply.as_ref().unwrap().at_ms;
        let drafts = crate::live_reply::Drafts::default();
        let due = |agents: &[Terminal], answered_before: i64, asked_before: i64| -> Vec<String> {
            overdue(&history, "core", agents, &drafts, answered_before, (asked_before, asked_before))
                .unwrap()
                .iter()
                .map(|item| item.terminal.address.clone())
                .collect()
        };
        const NEVER: i64 = i64::MIN;
        assert!(due(&everyone, answered_at - 1, NEVER).is_empty());
        assert_eq!(due(&everyone, answered_at, NEVER), ["t9"]);
        // It answered, so the time allowed without an answer does not apply to it, however long ago it was asked.
        assert!(due(&everyone, NEVER, now() + 1_000).is_empty());
        // It is working again: left alone.
        assert!(due(&agents, answered_at, NEVER).is_empty());
        // A follow-up it has not answered: its earlier answer no longer counts, and the other clock starts.
        let (follow_up, _) = history
            .start_task("core", &everyone[1], "And the folders?", None, false, &[])
            .unwrap();
        let asked_at: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT at_ms FROM journal WHERE id=?1",
                [follow_up],
                |row| row.get(0),
            )
            .unwrap();
        assert!(due(&everyone, now() + 1_000, asked_at - 1).is_empty());
        // Too long without an answer: stopped, also while it still works.
        assert_eq!(due(&everyone, NEVER, asked_at), ["t9"]);
        assert_eq!(due(&agents, NEVER, asked_at), ["t9"]);
        let unanswered = views(&history, "core", &parent, &agents[..1], 50, RECENT_LAUNCHES).unwrap();
        let gone = unanswered
            .iter()
            .find(|helper| helper.name == "tests")
            .unwrap();
        assert_eq!(gone.phase(), "gone without an answer to its latest task");
        assert_eq!(gone.current_task.as_deref(), Some("And the folders?"));
        assert_eq!(gone.task, "Count the files");
        assert!(read_text(gone, None, 600).contains(
            "It was stopped without an answer to its latest task. The workspace stops a helper that has not answered 600 seconds after its task was sent. Its previous answer:\nSeven files"
        ));
        // The delay after an answer counts again from its next answer.
        assert!(
            crate::history::publish_reply(history.file(), &second.key, "Agent", "Two", None)
                .unwrap()
        );
        assert_eq!(due(&everyone, now() + 1_000, NEVER), ["t9"]);
        assert!(due(&everyone, answered_at, now() + 1_000).is_empty());

        let archived = views(&history, "core", &parent, &[], 50, 0).unwrap();
        let owning = session_parents(&history, "core", &everyone[2..3]).unwrap();
        assert_eq!(owning.len(), 1);
        assert_eq!(owning[0].address, "t7");
        assert!(session_parents(&history, "other-core", &everyone).unwrap().is_empty());
        assert_eq!(archived.len(), 2);
        assert_eq!(archived[1].address, "t8");
        assert!(!archived[0].live() && archived[0].reply.as_ref().unwrap().text == "Two");
        assert!(views(&history, "other-core", &parent, &[], 50, 0).unwrap().is_empty());

        // The HTTP listing includes every live helper, even with a newer, ended launch.
        let listed = views(&history, "core", &parent, &everyone, 50, 0).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(!listed[1].live() && listed[1].address == "t8");
        assert!(listed[0].live() && listed[0].name == "tests");
        let (missed, _) = history
            .start_task("core", &everyone[1], "Undelivered follow-up", None, false, &[])
            .unwrap();
        history.db().unwrap().execute("UPDATE journal SET state='not_sent' WHERE id=?1", [missed]).unwrap();
        let listed = views(&history, "core", &parent, &everyone, 50, 0).unwrap();
        assert_eq!(listed[0].current_task.as_deref(), Some("And the folders?"));
    }

    #[test]
    fn a_hard_helper_has_its_own_time_without_an_answer() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let policy = Policy::parse(POLICY.as_bytes()).unwrap();
        let (_, parent) = history.start_launch("core", "lead", "Lead", None, "{}", "").unwrap().unwrap();
        let mut hard = wanted(&parent, Some("deep"));
        hard.difficulty = Difficulty::Hard;
        let admitted = admit(&mut history.db().unwrap(), &policy, &HashSet::new(), &hard).unwrap().unwrap();
        let live = terminal("t8", &admitted.key, "live", Some("working"));
        history.finish(admitted.record, DeliveryState::Sent, None, Some(&live)).unwrap();
        let agents = [live];
        let drafts = crate::live_reply::Drafts::default();
        let due = |others: i64, hard: i64| {
            overdue(&history, "core", &agents, &drafts, i64::MIN, (others, hard)).unwrap().len()
        };
        let later = now() + 1_000;
        assert_eq!(due(later, i64::MIN), 0);
        assert_eq!(due(i64::MIN, later), 1);
    }

    /// Two follow-ups were refused while a helper worked. It read as "running, but its task was not delivered", and
    /// the bot that asked for it stopped it in the middle of its work.
    #[test]
    fn a_refused_follow_up_leaves_a_helper_at_the_task_it_works_on() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let policy = Policy::parse(POLICY.as_bytes()).unwrap();
        let (_, parent) = history.start_launch("core", "lead", "Lead", None, "{}", "").unwrap().unwrap();
        let admitted =
            admit(&mut history.db().unwrap(), &policy, &HashSet::new(), &wanted(&parent, Some("blueprint")))
                .unwrap()
                .unwrap();
        let live = terminal("t8", &admitted.key, "live", Some("working"));
        history.finish(admitted.record, DeliveryState::Sent, None, Some(&live)).unwrap();
        let agents = [live];
        let view = || views(&history, "core", &parent, &agents, 50, RECENT_LAUNCHES).unwrap().remove(0);
        for text in ["Use PIP as the narrator", "Use PIP as the narrator, again"] {
            let (refused, _) = history.start_task("core", &agents[0], text, None, false, &[]).unwrap();
            history
                .finish(refused, DeliveryState::NotSent, Some("The provider is busy or the intended turn ended."), None)
                .unwrap();
        }
        let working = view();
        assert_eq!(working.phase(), "working");
        assert!(working.working() && !working.answered);
        assert_eq!(working_on(&history, "core", &working).unwrap(), admitted.record);

        // Its answer to the task it was given is an answer, although the refused ones are newer.
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES(?1,'core','t8',42,'blueprint-t7','reply','received','Two files written',?2)",
                params![admitted.key, now()],
            )
            .unwrap();
            let reply = db.last_insert_rowid();
            assert_eq!(crate::history::record_reply_boundary_on(&db, reply, admitted.record).unwrap(), 1);
        }
        let answered = view();
        assert!(answered.answered);
        assert_eq!(answered.phase(), "answered");
        let ended = [terminal("t8", &admitted.key, "finished", None)];
        assert!(ended_unanswered(&history, "core", &ended).unwrap().is_empty());
    }

    #[test]
    fn a_workspace_without_helpers_has_nothing_to_stop() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        assert!(!any(&history).unwrap());
        assert_eq!(
            list_text(&[], Some(3), 60),
            "You have no helpers. Start one with: swarmhub-herdr helper start --kind KIND TASK (or --difficulty easy|medium|hard)"
        );
    }

    #[test]
    fn a_helper_is_settled_once_it_answered_ended_or_got_stuck() {
        assert_eq!(one_line("  a\n b\tc ", 20), "a b c");
        assert_eq!(one_line("abcdef", 4), "abc…");
        // live, status, answered, delivered, task age
        assert!(!settled(true, Some("working"), false, true, 90_000));
        assert!(!settled(true, None, false, true, 90_000));
        // A slow start reports idle long before its first turn.
        assert!(!settled(true, Some("idle"), false, true, 90_000));
        assert!(settled(true, Some("done"), true, true, 1_000));
        assert!(settled(false, None, false, true, 1_000));
        assert!(settled(true, Some("idle"), false, false, 1_000));
        assert!(settled(true, Some("blocked"), false, true, 1_000));
        assert!(settled(true, Some("error"), false, true, 1_000));
        // "done" just after a follow-up was sent is the previous turn's word.
        assert!(!settled(true, Some("done"), false, true, 1_000));
        assert!(settled(true, Some("done"), false, true, QUIET_MS + 1));
    }

    #[test]
    fn live_parents_use_launch_and_child_indexes() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let mut plan = db.prepare(&format!("EXPLAIN QUERY PLAN {LIVE_PARENTS}")).unwrap();
        let steps = plan.query_map(params!["core", "[]"], |row| row.get::<_, String>(3)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert!(steps.iter().any(|s| s.contains("SEARCH p ") && s.contains("launch_key=?")), "{steps:?}");
        assert!(steps.iter().any(|s| s.contains("helpers_by_parent")), "{steps:?}");
        assert!(steps.iter().any(|s| s.contains("SEARCH j USING INTEGER PRIMARY KEY")), "{steps:?}");
    }

    #[test]
    fn latest_helper_task_uses_the_session_index() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let mut plan = db.prepare(&format!("EXPLAIN QUERY PLAN {LATEST_TASK}")).unwrap();
        let steps = plan
            .query_map(params![1, "core", "t1", 42], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(steps.iter().any(|step| step.contains("by_session")), "{steps:?}");
        assert!(!steps.iter().any(|step| step.contains("by_kind")), "{steps:?}");
    }

    #[test]
    fn ended_unanswered_and_phase_report_exit_reason_and_code() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let policy = Policy::parse(POLICY.as_bytes()).unwrap();
        let (_, parent) = history
            .start_launch("core", "lead", "Lead", None, "{}", "")
            .unwrap()
            .unwrap();
        let crashed = admit(
            &mut history.db().unwrap(),
            &policy,
            &HashSet::new(),
            &wanted(&parent, Some("crash")),
        )
        .unwrap()
        .unwrap();
        let answered = admit(
            &mut history.db().unwrap(),
            &policy,
            &HashSet::new(),
            &wanted(&parent, Some("done")),
        )
        .unwrap()
        .unwrap();
        let crashed_term: Terminal = serde_json::from_value(serde_json::json!({
            "address": "t8", "name": null, "state": "finished", "status": null,
            "template": "fixture", "created_ms": 42, "exit_code": 1, "reason": "exited",
            "first_message": null, "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": crashed.key}
        }))
        .unwrap();
        let answered_term: Terminal = serde_json::from_value(serde_json::json!({
            "address": "t9", "name": null, "state": "finished", "status": null,
            "template": "fixture", "created_ms": 43, "exit_code": 0, "reason": "exited",
            "first_message": null, "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": answered.key}
        }))
        .unwrap();
        let parent_term = terminal("t7", &parent, "finished", None);
        history
            .finish(crashed.record, DeliveryState::Sent, None, Some(&crashed_term))
            .unwrap();
        history
            .finish(answered.record, DeliveryState::Sent, None, Some(&answered_term))
            .unwrap();
        assert!(
            crate::history::publish_reply(history.file(), &answered.key, "Codex", "Finished", None)
                .unwrap()
        );

        let agents = [parent_term, crashed_term, answered_term];
        let unanswered = ended_unanswered(&history, "core", &agents).unwrap();
        assert_eq!(unanswered.len(), 1);
        assert_eq!(unanswered[0].0.address, "t8");
        assert_eq!(unanswered[0].1, crashed.record);

        let listed = views(&history, "core", &parent, &agents, 50, RECENT_LAUNCHES).unwrap();
        let crash_view = listed.iter().find(|h| h.name == "crash").unwrap();
        assert_eq!(crash_view.exit_code, Some(1));
        assert_eq!(crash_view.phase(), "ended (reason: exited, exit code: 1) without an answer");
        let done_view = listed.iter().find(|h| h.name == "done").unwrap();
        assert_eq!(done_view.exit_code, Some(0));
        assert_eq!(done_view.phase(), "ended, answered");
    }

    #[test]
    fn bot_scoped_views_keep_ended_helpers_visible_across_context_rotations() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let policy = Policy::parse(POLICY.as_bytes()).unwrap();
        // Bot rotates from session key1 (t13j) to session key2 (t143), both under agent "infra-111111".
        let (_, key1) = history
            .start_launch("core", "infra-111111", "Session 1", None, "{}", "")
            .unwrap()
            .unwrap();
        let (_, key2) = history
            .start_launch("core", "infra-111111", "Session 2", None, "{}", "")
            .unwrap()
            .unwrap();
        let (_, other_bot) = history
            .start_launch("core", "other-222222", "Other bot", None, "{}", "")
            .unwrap()
            .unwrap();

        let h_old = admit(
            &mut history.db().unwrap(),
            &policy,
            &HashSet::new(),
            &wanted(&key1, Some("easy-3")),
        )
        .unwrap()
        .unwrap();
        let h_old_same = admit(
            &mut history.db().unwrap(),
            &policy,
            &HashSet::new(),
            &wanted(&key1, Some("shared")),
        )
        .unwrap()
        .unwrap();
        let h_new_same = admit(
            &mut history.db().unwrap(),
            &policy,
            &HashSet::new(),
            &wanted(&key2, Some("shared")),
        )
        .unwrap()
        .unwrap();
        let h_other = admit(
            &mut history.db().unwrap(),
            &policy,
            &HashSet::new(),
            &wanted(&other_bot, Some("other-1")),
        )
        .unwrap()
        .unwrap();

        let t_old = terminal("t8", &h_old.key, "finished", None);
        let t_old_same = terminal("t9", &h_old_same.key, "finished", None);
        let t_new_same = terminal("t10", &h_new_same.key, "live", Some("working"));
        let t_other = terminal("t11", &h_other.key, "finished", None);
        for (admitted, term) in [
            (&h_old, &t_old),
            (&h_old_same, &t_old_same),
            (&h_new_same, &t_new_same),
            (&h_other, &t_other),
        ] {
            history
                .finish(admitted.record, DeliveryState::Sent, None, Some(term))
                .unwrap();
        }
        assert!(
            crate::history::publish_reply(history.file(), &h_old.key, "Codex", "Old helper result", None)
                .unwrap()
        );

        let agents = [t_old, t_old_same, t_new_same, t_other];
        // Session-scoped HTTP views for key2 stay scoped strictly to key2.
        let http_views = views(&history, "core", &key2, &agents, 50, 0).unwrap();
        assert_eq!(http_views.len(), 1);
        assert_eq!(http_views[0].launch_key, h_new_same.key);

        // Bot-scoped views for key2 include ended helpers from key1, newest first, excluding other bots.
        let cli_views = views_for_bot(
            &history,
            "core",
            &key2,
            "infra-111111",
            &agents,
            50,
            RECENT_LAUNCHES,
        )
        .unwrap();
        let keys: Vec<&str> = cli_views.iter().map(|v| v.launch_key.as_str()).collect();
        assert_eq!(keys, [h_new_same.key.as_str(), h_old_same.key.as_str(), h_old.key.as_str()]);
        // Same-name lookup picks the newer helper from key2 first.
        let found_shared = cli_views.iter().find(|v| v.name == "shared").unwrap();
        assert_eq!(found_shared.launch_key, h_new_same.key);
        // `easy-3` from key1 is visible in list_text and readable via read_text.
        let listed = list_text(&cli_views, Some(2), 60);
        assert!(listed.contains("easy-3") && !listed.contains("other-1"), "{listed}");
        let easy3 = cli_views.iter().find(|v| v.name == "easy-3").unwrap();
        let read = read_text(easy3, None, 1800);
        assert!(read.contains("Old helper result"), "{read}");
    }

    #[test]
    fn overdue_defers_answered_helper_with_running_draft_activity_until_finished_or_unanswered_limit() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let policy = Policy::parse(POLICY.as_bytes()).unwrap();
        let (_, parent) = history.start_launch("core", "lead", "Lead", None, "{}", "").unwrap().unwrap();
        let admitted = admit(&mut history.db().unwrap(), &policy, &HashSet::new(), &wanted(&parent, Some("bg")))
            .unwrap()
            .unwrap();
        let idle = terminal("t8", &admitted.key, "live", Some("done"));
        history.finish(admitted.record, DeliveryState::Sent, None, Some(&idle)).unwrap();
        assert!(crate::history::publish_reply(history.file(), &admitted.key, "Agent", "Waiting...", None).unwrap());

        let drafts = crate::live_reply::Drafts::default();
        let running_frame = crate::tool_activity::Frame::codex_command(
            &admitted.key,
            &serde_json::json!({"type": "commandExecution", "id": "cmd-1", "command": "cargo test"}),
            false,
        )
        .unwrap();
        drafts.apply_tool(running_frame);

        let agents = [idle];
        let future = now() + 1_000;
        // Answered + Core status "done", but draft activity is running: NOT killed by stop_after_seconds.
        assert!(
            overdue(&history, "core", &agents, &drafts, future, (i64::MIN, i64::MIN))
                .unwrap()
                .is_empty()
        );
        // Still bounded by stop_unanswered_after_seconds.
        let bounded = overdue(&history, "core", &agents, &drafts, future, (future, future)).unwrap();
        assert_eq!(bounded.len(), 1);
        assert!(bounded[0].unanswered_task.is_none());
        assert!(bounded[0].past_unanswered_limit);

        // Once draft activity finishes, the normal stop_after_seconds timer applies again.
        let finished_frame = crate::tool_activity::Frame::codex_command(
            &admitted.key,
            &serde_json::json!({"type": "commandExecution", "id": "cmd-1", "command": "cargo test", "status": "completed", "exitCode": 0}),
            true,
        )
        .unwrap();
        drafts.apply_tool(finished_frame);
        let due = overdue(&history, "core", &agents, &drafts, future, (i64::MIN, i64::MIN)).unwrap();
        assert_eq!(due.len(), 1);
        assert!(due[0].unanswered_task.is_none());
        assert!(!due[0].past_unanswered_limit);
    }

    #[test]
    fn overdue_marks_antigravity_helpers_and_unanswered_limit_for_footer_deferral() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let policy = Policy::parse(POLICY.as_bytes()).unwrap();
        let (_, parent) = history.start_launch("core", "lead", "Lead", None, "{}", "").unwrap().unwrap();

        let mut agy_wanted = wanted(&parent, Some("agy-1"));
        agy_wanted.template = "swarmhub-antigravity";
        agy_wanted.runtime = r#"{"harness":"Antigravity CLI"}"#;
        let agy = admit(&mut history.db().unwrap(), &policy, &HashSet::new(), &agy_wanted)
            .unwrap()
            .unwrap();
        let other = admit(&mut history.db().unwrap(), &policy, &HashSet::new(), &wanted(&parent, Some("other-1")))
            .unwrap()
            .unwrap();

        let agy_term = terminal("t8", &agy.key, "live", Some("done"));
        let other_term = terminal("t9", &other.key, "live", Some("done"));
        history.finish(agy.record, DeliveryState::Sent, None, Some(&agy_term)).unwrap();
        history.finish(other.record, DeliveryState::Sent, None, Some(&other_term)).unwrap();
        assert!(crate::history::publish_reply(history.file(), &agy.key, "Antigravity CLI", "Waiting", None).unwrap());
        assert!(crate::history::publish_reply(history.file(), &other.key, "Codex", "Done", None).unwrap());

        let drafts = crate::live_reply::Drafts::default();
        let agents = [agy_term, other_term];
        let future = now() + 1_000;

        let due = overdue(&history, "core", &agents, &drafts, future, (i64::MIN, i64::MIN)).unwrap();
        assert_eq!(due.len(), 2);
        let agy_due = due.iter().find(|item| item.terminal.address == "t8").unwrap();
        let other_due = due.iter().find(|item| item.terminal.address == "t9").unwrap();
        assert!(agy_due.antigravity && agy_due.unanswered_task.is_none() && !agy_due.past_unanswered_limit);
        assert!(!other_due.antigravity && other_due.unanswered_task.is_none() && !other_due.past_unanswered_limit);

        // Past the unanswered limit, past_unanswered_limit is true so footer deferral stops.
        let bounded = overdue(&history, "core", &agents, &drafts, future, (future, future)).unwrap();
        let agy_bounded = bounded.iter().find(|item| item.terminal.address == "t8").unwrap();
        assert!(agy_bounded.antigravity && agy_bounded.past_unanswered_limit);
    }
}
