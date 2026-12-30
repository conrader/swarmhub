//! GitHub writes. A bot only proposes: the draft and its card wait for a person, and the server posts what the
//! person approved. Nothing here ever posts twice: a draft is claimed (`sending`) before the one request, and a
//! request without a clear answer ends as `unknown` for a person to look into.

use super::tools::{Proposal, Session};
use super::*;
use crate::{
    bots::{self, Bot, card_life::CardDraftApproval},
    github_api::PostError,
    project_notes::secret_scan,
};
use axum::extract::Query;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};

const MAX_BODY: usize = 60_000;
const NOTICE_TTL_MS: i64 = 6 * 60 * 60 * 1_000;
const UNCONFIRMED: &str =
    "GitHub gave no clear answer, so this may have been posted. Check GitHub before proposing it again.";
const CHANGED: &str = "PR changed; propose again.";
const STORAGE: &str = "The workspace could not use its saved history.";
const DECIDED: ApiError = ApiError::Conflict("This GitHub draft was already decided.");

/// The drafts this process is posting now. A `sending` row that is not here was cut off by a restart.
static SENDING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

struct SendingGuard(String);

impl SendingGuard {
    fn acquire(id: &str) -> Option<Self> {
        SENDING.lock().ok()?.insert(id.to_owned()).then(|| Self(id.to_owned()))
    }
}

impl Drop for SendingGuard {
    fn drop(&mut self) {
        if let Ok(mut sending) = SENDING.lock() {
            sending.remove(&self.0);
        }
    }
}

/// What will be posted. For a comment, `title` is the title of its target and only shown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Payload {
    repo_private: bool,
    number: Option<i64>,
    reply_to: Option<i64>,
    title: Option<String>,
    body: String,
    base: Option<String>,
    head: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct GitHubDraft {
    pub id: String,
    pub account_id: String,
    pub account_login: String,
    pub bot_name: String,
    pub repo_id: i64,
    pub repo_full_name: String,
    #[serde(flatten)]
    payload: Payload,
    pub action: String,
    pub payload_digest: String,
    pub expected_head_sha: Option<String>,
    pub card_id: Option<i64>,
    pub status: String,
    pub provider_id: Option<String>,
    pub provider_url: Option<String>,
    pub decided_by: Option<String>,
    pub error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

const SELECT: &str = "SELECT d.id,d.account_id,coalesce(a.login,''),d.bot_name,d.repo_id,d.repo_full_name,d.payload_json,
    d.action,d.payload_digest,d.expected_head_sha,d.card_id,d.status,d.provider_id,d.provider_url,d.decided_by,d.error,
    d.created_ms,d.updated_ms FROM github_drafts d LEFT JOIN github_accounts a ON a.id=d.account_id";

impl GitHubDraft {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        let payload: String = row.get(6)?;
        Ok(Self {
            id: row.get(0)?,
            account_id: row.get(1)?,
            account_login: row.get(2)?,
            bot_name: row.get(3)?,
            repo_id: row.get(4)?,
            repo_full_name: row.get(5)?,
            payload: serde_json::from_str(&payload).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(error))
            })?,
            action: row.get(7)?,
            payload_digest: row.get(8)?,
            expected_head_sha: row.get(9)?,
            card_id: row.get(10)?,
            status: row.get(11)?,
            provider_id: row.get(12)?,
            provider_url: row.get(13)?,
            decided_by: row.get(14)?,
            error: row.get(15)?,
            created_ms: row.get(16)?,
            updated_ms: row.get(17)?,
        })
    }

    pub(super) fn one(db: &Connection, id: &str) -> rusqlite::Result<Option<Self>> {
        db.query_row(&format!("{SELECT} WHERE d.id=?1"), [id], Self::read).optional()
    }

    /// Ties an approval to what the person saw: the target, the text and the commit.
    fn digest(&self) -> String {
        let seen = json!([
            self.account_id, self.repo_id, self.repo_full_name, self.action, self.payload, self.expected_head_sha,
        ]);
        format!("{:x}", Sha256::digest(seen.to_string()))
    }

    fn shown(&self) -> String {
        format!("GitHub draft {} ({} in {})", self.id, self.action, self.repo_full_name)
    }
}

/// The right an action needs, or None for an unknown action.
fn need_of(action: &str) -> Option<Need> {
    Some(match action {
        "comment" | "review_reply" | "review_comment" => Need::Comment,
        "issue_create" | "pr_create" => Need::Write,
        _ => return None,
    })
}

fn checked_body(raw: &str) -> Result<String, &'static str> {
    let body = raw.replace("\r\n", "\n").trim_end().to_owned();
    if body.trim().is_empty() || body.len() > MAX_BODY {
        return Err("Write a body of up to 60,000 bytes.");
    }
    if !secret_scan::find(&body).is_empty() {
        return Err("The text looks like it contains a secret, so it is not posted. Remove the secret.");
    }
    Ok(body)
}

fn one_line(raw: &str, most: usize) -> String {
    let flat: String = raw.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    flat.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(most).collect()
}

/// Whether this can be the name of a branch, a tag or a commit. Anything else could lead a request to another
/// address: `..` steps out of its path, and an empty name leaves a hole in it.
pub(super) fn is_ref_name(name: &str) -> bool {
    (1..=200).contains(&name.len())
        && name.split('/').all(|part| !part.is_empty() && !part.starts_with('.'))
        && !name.contains("..")
        && !name.chars().any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
}

fn branch(raw: Option<&str>) -> Result<String, String> {
    let name = raw.map(str::trim).unwrap_or_default();
    if is_ref_name(name) { Ok(name.to_owned()) } else { Err("`base` and `head` must be branches of this repository.".into()) }
}

async fn branch_sha(session: &Session<'_>, found: &AuthorizedRepo, name: &str) -> Result<String, String> {
    let path: Vec<&str> = ["git", "ref", "heads"].into_iter().chain(name.split('/')).collect();
    let reply = session.get(found, &path, &[]).await.map_err(|error| match error {
        GitHubError::NotFound => "One of these branches is not on GitHub.".to_owned(),
        error => session.failed(found, error),
    })?;
    reply["object"]["sha"].as_str().map(str::to_owned).ok_or(GitHubError::Unreadable.message().into())
}

// ---- Proposing ----

pub(super) async fn propose(session: &Session<'_>, launch: Option<&str>, ask: Proposal) -> Result<String, String> {
    let need = need_of(&ask.action)
        .ok_or("`action` must be comment, review_reply, review_comment, issue_create or pr_create.")?;
    let creates = need == Need::Write;
    let body = checked_body(&ask.body)?;
    let title = ask.title.as_deref().map(|title| one_line(title, 256)).filter(|title| !title.is_empty());
    let pr = ask.action == "pr_create";
    if creates != title.is_some() || creates == ask.number.is_some() {
        return Err("issue_create and pr_create need a `title` and no `number`; the other actions need a `number` and no `title`.".into());
    }
    if (ask.action == "review_reply") != ask.reply_to.is_some() {
        return Err("`reply_to` is for review_reply, which requires it.".into());
    }
    if !pr && (ask.base.is_some() || ask.head.is_some()) {
        return Err("`base` and `head` are only for pr_create.".into());
    }
    if title.as_deref().is_some_and(|title| !secret_scan::find(title).is_empty()) {
        return Err("The title looks like it contains a secret.".into());
    }
    let (base, head) =
        if pr { (Some(branch(ask.base.as_deref())?), Some(branch(ask.head.as_deref())?)) } else { (None, None) };
    let found = session.authorize(&ask.repo, need, ask.account.as_deref()).await?;
    let fail = |error| session.failed(&found, error);

    let mut payload = Payload {
        repo_private: found.repo.private,
        number: ask.number,
        reply_to: ask.reply_to,
        title,
        body,
        base,
        head,
    };
    let mut expected_head_sha = None;
    if let (Some(base), Some(head)) = (&payload.base, &payload.head) {
        branch_sha(session, &found, base).await?;
        expected_head_sha = Some(branch_sha(session, &found, head).await?);
    }
    if let Some(number) = ask.number.map(|number| number.to_string()) {
        let review = ask.action != "comment";
        let target = session.get(&found, &[if review { "pulls" } else { "issues" }, &number], &[]).await.map_err(fail)?;
        payload.title = target["title"].as_str().map(|title| one_line(title, 200));
        if review {
            expected_head_sha =
                Some(target["head"]["sha"].as_str().ok_or(GitHubError::Unreadable.message())?.to_owned());
        }
        if let Some(reply_to) = ask.reply_to {
            let comment =
                session.get(&found, &["pulls", "comments", &reply_to.to_string()], &[]).await.map_err(fail)?;
            if !comment["pull_request_url"].as_str().is_some_and(|url| url.ends_with(&format!("/pulls/{number}"))) {
                return Err("This review comment is not on that pull request.".into());
            }
        }
    }

    let at = now();
    let mut draft = GitHubDraft {
        id: format!("gh_{}", &crate::gcal_oauth::random_hex_id().map_err(|_| STORAGE)?[..16]),
        account_id: found.account_id.clone(),
        account_login: found.login.clone(),
        bot_name: session.bot.name.clone(),
        repo_id: found.repo.id,
        repo_full_name: found.repo.full_name.clone(),
        payload,
        action: ask.action,
        payload_digest: String::new(),
        expected_head_sha,
        card_id: None,
        status: "pending".into(),
        provider_id: None,
        provider_url: None,
        decided_by: None,
        error: None,
        created_ms: at,
        updated_ms: at,
    };
    draft.payload_digest = draft.digest();
    let saved = save(session.history, session.bot, launch, &mut draft).map_err(|_| STORAGE)?;
    if !saved {
        // GitHub was still answering when the rights were taken away.
        return Err(AccessError::NoAccount.message());
    }
    Ok(json!({
        "status": "pending_approval",
        "draft_id": draft.id,
        "card_id": draft.card_id,
        "message": "The GitHub draft waits for the person's approval. Nothing is posted yet; you will be told the outcome.",
    })
    .to_string())
}

fn save(history: &History, bot: &Bot, launch: Option<&str>, draft: &mut GitHubDraft) -> Result<bool, StoreError> {
    let mut db = history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if refusal(&tx, draft)?.is_some() {
        return Ok(false);
    }
    draft.card_id = Some(post_card(&tx, bot, launch, draft)?);
    tx.execute(
        "INSERT INTO github_drafts(id,account_id,bot_name,repo_id,repo_full_name,action,payload_json,payload_digest,
           expected_head_sha,card_id,status,created_ms,updated_ms)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'pending',?11,?11)",
        params![
            draft.id, draft.account_id, draft.bot_name, draft.repo_id, draft.repo_full_name, draft.action,
            serde_json::to_string(&draft.payload).map_err(|_| StoreError)?, draft.payload_digest,
            draft.expected_head_sha, draft.card_id, draft.created_ms,
        ],
    )?;
    tx.commit()?;
    Ok(true)
}

/// The card's text. Everything except the body is in its headers, so an edit there is an edit of the target.
fn card_text(draft: &GitHubDraft) -> String {
    let payload = &draft.payload;
    let title = payload.title.as_deref().unwrap_or("");
    let number = payload.number.unwrap_or_default();
    let what = match draft.action.as_str() {
        "comment" => format!("comment on #{number} \"{title}\""),
        "review_reply" => {
            format!("reply to review comment {} on PR #{number} \"{title}\"", payload.reply_to.unwrap_or_default())
        }
        "review_comment" => format!("review comment on PR #{number} \"{title}\""),
        "issue_create" => format!("new issue \"{title}\""),
        _ => format!(
            "new pull request \"{title}\", {} into {}",
            payload.head.as_deref().unwrap_or(""),
            payload.base.as_deref().unwrap_or("")
        ),
    };
    let commit = draft.expected_head_sha.as_deref().map(|sha| format!(", head {sha}")).unwrap_or_default();
    let visibility = if payload.repo_private { "private" } else { "public" };
    let longest = payload.body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!(
        "{fence}draft\nchannel: GitHub\nfrom: Posts as @{}\nto: {} ({visibility}), {what}{commit}\n\n{}\n{fence}",
        draft.account_login, draft.repo_full_name, payload.body
    )
}

/// Posts the card into the bot's chat, as the other draft cards are (`messenger_integration`).
fn post_card(db: &Connection, bot: &Bot, launch: Option<&str>, draft: &GitHubDraft) -> rusqlite::Result<i64> {
    let text = card_text(draft);
    let session: Option<(String, String, String, i64, String)> = db
        .query_row(
            "SELECT launch_key,core_id,address,created_ms,agent FROM journal
             WHERE launch_key IS NOT NULL AND (launch_key IN (?1,?2) OR agent=?3)
             ORDER BY launch_key IS ?1 DESC, launch_key IS ?2 DESC, id DESC LIMIT 1",
            params![launch, bot.noted_launch, bot.agent_name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    let key = session.as_ref().map(|session| session.0.clone());
    let (core, address, created, agent) = match session {
        Some((_, core, address, created, agent)) => (core, address, created, agent),
        None => ("github".into(), bot.id.clone(), draft.created_ms, bot.agent_name.clone()),
    };
    let reply: i64 = db.query_row(
        "INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,detail,at_ms)
         VALUES(?1,?2,?3,?4,?5,'reply','received',?6,'github_draft',?7) RETURNING id",
        params![key, core, address, created, agent, text, draft.created_ms],
        |row| row.get(0),
    )?;
    let key = key.or(launch.map(str::to_owned)).unwrap_or_else(|| format!("gh-draft-{}", draft.id));
    bots::card_life::record_draft_for_reply(db, bot, &key, reply, &text, draft.created_ms)?
        .ok_or(rusqlite::Error::QueryReturnedNoRows)
}

// ---- Deciding ----

/// Why this draft may no longer be sent, from saved rights alone.
fn refusal(db: &Connection, draft: &GitHubDraft) -> rusqlite::Result<Option<&'static str>> {
    let allowed = Grant::of_bot(db, &draft.account_id, &draft.bot_name)?.is_some_and(|grant| {
        need_of(&draft.action).is_some_and(|need| grant.access >= need.tier())
            && (grant.repo_scope == "all" || grant.repos.iter().any(|repo| repo.id == draft.repo_id))
    });
    Ok((!allowed).then_some("The bot's GitHub access for this was removed."))
}

/// Cancels the waiting drafts of an account that its grants no longer allow. Call it in the transaction that
/// changes them.
pub(super) fn cancel_refused(db: &Connection, account_id: &str, at: i64) -> rusqlite::Result<()> {
    let waiting: Vec<GitHubDraft> = db
        .prepare(&format!("{SELECT} WHERE d.account_id=?1 AND d.status IN ('pending','approved')"))?
        .query_map([account_id], GitHubDraft::read)?
        .collect::<Result<_, _>>()?;
    for draft in waiting {
        if let Some(why) = refusal(db, &draft)? {
            settle(db, &draft, "rejected", Some("system"), Some(why), None, at)?;
        }
    }
    Ok(())
}

/// Records how a draft ended, closes its card and tells its bot.
fn settle(
    db: &Connection,
    draft: &GitHubDraft,
    status: &str,
    by: Option<&str>,
    error: Option<&str>,
    posted: Option<(&str, &str)>,
    at: i64,
) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE github_drafts SET status=?2,decided_by=coalesce(?3,decided_by),error=?4,provider_id=?5,provider_url=?6,
           updated_ms=?7 WHERE id=?1",
        params![draft.id, status, by, error, posted.map(|p| p.0), posted.map(|p| p.1), at],
    )?;
    if let Some(card) = draft.card_id {
        let (state, note) = if status == "sent" { ("answered", "Posted on GitHub") } else { ("withdrawn", error.unwrap_or(status)) };
        bots::card_life::close_draft_card(db, at, card, state, Some(note))?;
    }
    let outcome = match status {
        "sent" => format!("was posted: {}", posted.map_or("", |p| p.1)),
        "unknown" => format!("has an unknown outcome. {}", error.unwrap_or(UNCONFIRMED)),
        _ => format!("was NOT posted ({status}): {}", error.unwrap_or("The person rejected it.")),
    };
    tell_bot(db, &draft.bot_name, &format!("[From SwarmHub] {} {outcome}", draft.shown()), at)
}

fn tell_bot(db: &Connection, bot_name: &str, text: &str, at: i64) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO bot_outbox(bot,text,cause,state,detail,created_ms,give_up_ms)
         SELECT id,?2,'notice',CASE WHEN sleeping THEN 'dropped' ELSE 'pending' END,
                CASE WHEN sleeping THEN 'Skipped while bot is sleeping.' END,?3,?4
         FROM bots WHERE name=?1 COLLATE NOCASE AND removed_ms IS NULL LIMIT 1",
        params![bot_name, text, at, at + NOTICE_TTL_MS],
    )?;
    Ok(())
}

/// Replaces the body of a waiting draft, the only part a person may edit.
fn save_body(db: &Connection, draft: &mut GitHubDraft, body: String, at: i64) -> rusqlite::Result<()> {
    draft.payload.body = body;
    draft.payload_digest = draft.digest();
    db.execute(
        "UPDATE github_drafts SET payload_json=?2,payload_digest=?3,updated_ms=?4 WHERE id=?1",
        params![draft.id, json!(draft.payload).to_string(), draft.payload_digest, at],
    )?;
    Ok(())
}

/// The person pressed Send on the card in the chat. The desk posts it after this transaction.
pub(crate) fn stage_card_approved_draft(db: &Connection, at: i64, approval: &CardDraftApproval) -> rusqlite::Result<()> {
    let found = db
        .query_row(&format!("{SELECT} WHERE d.card_id=?1 AND d.status='pending'"), [approval.card_id], GitHubDraft::read)
        .optional()?;
    let Some(mut draft) = found else { return Ok(()) };
    if let Some(edited) = &approval.edited_body {
        // An edited card carries every header again; a missing one counts as changed.
        if approval.edited_to != approval.original_to || approval.edited_channel != approval.original_channel {
            let why = "Only the body can be edited. Propose a new draft for another target.";
            return settle(db, &draft, "failed", Some("operator"), Some(why), None, at);
        }
        match checked_body(edited) {
            Ok(body) => save_body(db, &mut draft, body, at)?,
            Err(why) => return settle(db, &draft, "failed", Some("operator"), Some(why), None, at),
        }
    }
    db.execute(
        "UPDATE github_drafts SET status='approved',decided_by='operator',updated_ms=?2 WHERE id=?1",
        params![draft.id, at],
    )?;
    Ok(())
}

/// The drafts approved on their cards. One left `sending` by a server that stopped is `unknown`: it is not
/// known whether GitHub got it.
pub(crate) fn ready_approved_draft_ids(db: &Connection, at: i64) -> rusqlite::Result<Vec<String>> {
    let rows: Vec<(String, String)> = db
        .prepare_cached("SELECT id,status FROM github_drafts WHERE status IN ('approved','sending') ORDER BY updated_ms,id")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut ready = Vec::new();
    for (id, status) in rows {
        if SENDING.lock().is_ok_and(|sending| sending.contains(&id)) {
            continue;
        }
        if status == "approved" {
            ready.push(id);
        } else if let Some(draft) = GitHubDraft::one(db, &id)? {
            settle(db, &draft, "unknown", None, Some(UNCONFIRMED), None, at)?;
        }
    }
    Ok(ready)
}

pub(crate) async fn dispatch_card_approved_drafts(history: &History, vault: Option<&Vault>, ids: Vec<String>) {
    for id in ids {
        let _ = send_approved(&GitHubApi::production(), history, vault, &id).await;
    }
    bots::desk::kick();
}

/// Moves a draft from state `from` to `sending`, which only one caller can do. Hold its `SendingGuard`.
fn claim(db: &Connection, id: &str, from: &str) -> Result<GitHubDraft, ApiError> {
    let claimed = db
        .execute(
            "UPDATE github_drafts SET status='sending',decided_by='operator',updated_ms=?3 WHERE id=?1 AND status=?2",
            params![id, from, now()],
        )
        .map_err(StoreError::from)?;
    let draft = GitHubDraft::one(db, id).map_err(StoreError::from)?.ok_or(ApiError::NotFound)?;
    if claimed == 1 { Ok(draft) } else { Err(DECIDED) }
}

/// Posts a draft that was approved on its card.
pub(super) async fn send_approved(
    api: &GitHubApi,
    history: &History,
    vault: Option<&Vault>,
    id: &str,
) -> Result<GitHubDraft, ApiError> {
    let guard = SendingGuard::acquire(id).ok_or(DECIDED)?;
    let draft = {
        let db = history.db()?;
        claim(&db, id, "approved")?
    };
    send(api, history, vault, draft, guard).await
}

/// Posts a claimed draft once. The result is the draft as it ended.
async fn send(
    api: &GitHubApi,
    history: &History,
    vault: Option<&Vault>,
    draft: GitHubDraft,
    _guard: SendingGuard,
) -> Result<GitHubDraft, ApiError> {
    let sent = post_to_github(api, history, vault, &draft).await;
    let mut db = history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(StoreError::from)?;
    let at = now();
    let recorded = match &sent {
        Ok((id, url)) => settle(&tx, &draft, "sent", None, None, Some((id.as_str(), url.as_str())), at),
        Err(Unsent::Refused(why)) => settle(&tx, &draft, "failed", None, Some(why.as_str()), None, at),
        Err(Unsent::Unknown) => settle(&tx, &draft, "unknown", None, Some(UNCONFIRMED), None, at),
    };
    recorded.map_err(StoreError::from)?;
    let ended = GitHubDraft::one(&tx, &draft.id).map_err(StoreError::from)?.ok_or(ApiError::NotFound)?;
    tx.commit().map_err(StoreError::from)?;
    drop(db);
    history.notify_changed();
    Ok(ended)
}

enum Unsent {
    Refused(String),
    Unknown,
}

impl From<String> for Unsent {
    fn from(why: String) -> Self {
        Self::Refused(why)
    }
}

impl From<&str> for Unsent {
    fn from(why: &str) -> Self {
        Self::Refused(why.to_owned())
    }
}

/// Checks everything again and makes the one request. Returns GitHub's id and address of the new item.
async fn post_to_github(
    api: &GitHubApi,
    history: &History,
    vault: Option<&Vault>,
    draft: &GitHubDraft,
) -> Result<(String, String), Unsent> {
    if draft.digest() != draft.payload_digest {
        return Err("The saved draft changed after it was proposed.".into());
    }
    checked_body(&draft.payload.body)?;
    let need = need_of(&draft.action).ok_or("Unknown GitHub action.")?;
    let bot = {
        let db = history.db().map_err(|_| STORAGE)?;
        let id: Option<String> = db
            .query_row("SELECT id FROM bots WHERE name=?1 COLLATE NOCASE AND removed_ms IS NULL", [&draft.bot_name], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|_| STORAGE)?;
        let bot = id.map(|id| bots::one(&db, &id)).transpose().map_err(|_| STORAGE)?.flatten();
        bot.ok_or("The bot that proposed this was removed.")?
    };
    let who = Who::Bot(Box::new(bot));
    let Who::Bot(bot) = &who else { return Err("The bot that proposed this was removed.".into()) };
    let session = Session { api, history, vault, who: &who, bot };
    let found = session.authorize(&draft.repo_full_name, need, Some(&draft.account_id)).await?;
    if found.repo.id != draft.repo_id || found.account_id != draft.account_id {
        return Err(NO_REPO.into());
    }
    // A private repository that became public changes who reads this text.
    if draft.payload.repo_private && !found.repo.private {
        return Err("The repository is public now; propose again.".into());
    }
    let payload = &draft.payload;
    let number = payload.number.map(|number| number.to_string()).unwrap_or_default();
    if let Some(expected) = &draft.expected_head_sha {
        let current = match &payload.head {
            Some(head) => branch_sha(&session, &found, head).await?,
            None => {
                let pr = session.get(&found, &["pulls", &number], &[]).await.map_err(|error| session.failed(&found, error))?;
                pr["head"]["sha"].as_str().unwrap_or_default().to_owned()
            }
        };
        if current != *expected {
            return Err(CHANGED.into());
        }
    }
    let reply_to = payload.reply_to.map(|id| id.to_string()).unwrap_or_default();
    let (path, content): (Vec<&str>, Value) = match draft.action.as_str() {
        "comment" => (vec!["issues", &number, "comments"], json!({"body": payload.body})),
        "review_reply" => (vec!["pulls", &number, "comments", &reply_to, "replies"], json!({"body": payload.body})),
        "review_comment" => (
            vec!["pulls", &number, "reviews"],
            json!({"body": payload.body, "event": "COMMENT", "commit_id": draft.expected_head_sha}),
        ),
        "issue_create" => (vec!["issues"], json!({"title": payload.title, "body": payload.body})),
        _ => (
            vec!["pulls"],
            json!({"title": payload.title, "body": payload.body, "base": payload.base, "head": payload.head}),
        ),
    };
    let (owner, name) = found.repo.full_name.split_once('/').ok_or(NO_REPO)?;
    let path: Vec<&str> = ["repos", owner, name].into_iter().chain(path).collect();
    let posted = api.post(&found.token, &path, &content).await.map_err(|error| match error {
        PostError::Refused(error) => Unsent::Refused(session.failed(&found, error)),
        PostError::Unconfirmed => Unsent::Unknown,
    })?;
    let url = posted["html_url"]
        .as_str()
        .filter(|url| url.starts_with("https://github.com/") && url.bytes().all(|b| b.is_ascii_graphic()))
        .unwrap_or_default();
    Ok((posted["id"].as_i64().map(|id| id.to_string()).unwrap_or_default(), url.to_owned()))
}

// ---- Operator routes ----

pub(super) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/integrations/github/drafts", get(list))
        .route("/api/integrations/github/drafts/{id}/approve", post(approve))
        .route("/api/integrations/github/drafts/{id}/reject", post(reject))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DraftQuery {
    account_id: Option<String>,
    bot_name: Option<String>,
    status: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ApproveBody {
    pub payload_digest: String,
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RejectBody {
    pub reason: Option<String>,
}

async fn list(State(w): State<Workspace>, Query(query): Query<DraftQuery>) -> Result<Json<Value>, ApiError> {
    let db = w.history.db()?;
    let drafts: Vec<GitHubDraft> = db
        .prepare(&format!(
            "{SELECT} WHERE (?1 IS NULL OR d.account_id=?1) AND (?2 IS NULL OR d.bot_name=?2 COLLATE NOCASE)
               AND (?3 IS NULL OR d.status=?3) ORDER BY d.created_ms DESC,d.id LIMIT 200"
        ))
        .and_then(|mut all| {
            all.query_map(params![query.account_id, query.bot_name, query.status], GitHubDraft::read)?.collect()
        })
        .map_err(StoreError::from)?;
    Ok(Json(json!({"drafts": drafts})))
}

async fn approve(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    json: Result<Json<ApproveBody>, JsonRejection>,
) -> Result<Json<GitHubDraft>, ApiError> {
    let ask = body(json)?;
    // A task of its own: a client that hangs up must not stop a post halfway.
    let sent = tokio::spawn(async move {
        approve_draft(&GitHubApi::production(), &w.history, w.vault.as_ref(), &id, ask).await
    });
    let ended = sent.await.map_err(|_| StoreError)??;
    bots::desk::kick();
    Ok(Json(ended))
}

pub(super) async fn approve_draft(
    api: &GitHubApi,
    history: &History,
    vault: Option<&Vault>,
    id: &str,
    ask: ApproveBody,
) -> Result<GitHubDraft, ApiError> {
    let (draft, guard) = {
        let mut db = history.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(StoreError::from)?;
        let mut draft = GitHubDraft::one(&tx, id).map_err(StoreError::from)?.ok_or(ApiError::NotFound)?;
        if draft.status != "pending" {
            return Err(DECIDED);
        }
        if draft.payload_digest != ask.payload_digest {
            return Err(ApiError::Conflict("This GitHub draft changed since you opened it. Read it again."));
        }
        if let Some(edited) = &ask.body {
            let edited = checked_body(edited).map_err(Failure::Input)?;
            if edited != draft.payload.body {
                save_body(&tx, &mut draft, edited, now()).map_err(StoreError::from)?;
            }
        }
        // Claimed in the same step, so a second approval finds it decided. It is never saved as `approved`:
        // the desk posts those, and would take it before this request could.
        let guard = SendingGuard::acquire(id).ok_or(DECIDED)?;
        let draft = claim(&tx, id, "pending")?;
        tx.commit().map_err(StoreError::from)?;
        (draft, guard)
    };
    send(api, history, vault, draft, guard).await
}

async fn reject(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    json: Result<Json<RejectBody>, JsonRejection>,
) -> Result<Json<GitHubDraft>, ApiError> {
    let ended = reject_draft(&w.history, &id, body(json)?.reason.as_deref())?;
    w.history.notify_changed();
    bots::desk::kick();
    Ok(Json(ended))
}

/// Rejects a waiting draft, or puts aside one whose outcome is unknown after the person looked.
pub(super) fn reject_draft(history: &History, id: &str, reason: Option<&str>) -> Result<GitHubDraft, ApiError> {
    let mut db = history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(StoreError::from)?;
    let draft = GitHubDraft::one(&tx, id).map_err(StoreError::from)?.ok_or(ApiError::NotFound)?;
    if !matches!(draft.status.as_str(), "pending" | "unknown") {
        return Err(DECIDED);
    }
    let reason = reason.map(|reason| one_line(reason, 500)).filter(|reason| !reason.is_empty());
    settle(&tx, &draft, "rejected", Some("operator"), reason.as_deref(), None, now()).map_err(StoreError::from)?;
    let ended = GitHubDraft::one(&tx, id).map_err(StoreError::from)?.ok_or(ApiError::NotFound)?;
    tx.commit().map_err(StoreError::from)?;
    Ok(ended)
}
