//! Connected GitHub accounts: the operator's routes, per-bot rights with a repository allowlist, and
//! `authorize`, the one check every GitHub use on behalf of a bot goes through.

use crate::{
    ApiError, Workspace,
    bots::{Who, cli::Ask},
    core::Failure,
    github_api::{GitHubApi, GitHubError, Repo, RepoListing},
    github_auth::{self, AttemptState, AttemptView, AuthError, AuthKind, PENDING, Polled, TokenBundle, Turn},
    github_project::Repository,
    history::{History, StoreError, now},
    vault::Vault,
};
use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    routing::{get, patch, post, put},
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

mod drafts;
mod tools;

pub(crate) use drafts::{dispatch_card_approved_drafts, ready_approved_draft_ids, stage_card_approved_draft};
pub(crate) use tools::{
    CLI_USAGE, Command, bot_command_async, cli, mcp_caps_for_launch, mcp_definitions, parse_tool, prompt_hint_for_bot,
};

const MAX_REPOS: usize = 100;
const MAX_GRANTS: usize = 200;
const NO_VAULT: &str = "Set up the workspace Vault before connecting GitHub.";
/// Said for a repository that does not exist, one the account cannot see and one the bot may not use, so
/// that the answer never tells a bot which private repositories exist.
const NO_REPO: &str = "GitHub repository not found, or this bot may not use it.";
const FIRST_GRANT: &str =
    "Name the repositories for this bot's first GitHub access, or choose all of them explicitly.";

/// What a bot may do. The order is the ranking: each tier includes the ones before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Access {
    None,
    Read,
    Comment,
    Write,
}

impl Access {
    fn parse(raw: &str) -> Option<Self> {
        Some(match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Self::None,
            "read" => Self::Read,
            "comment" => Self::Comment,
            "write" => Self::Write,
            _ => return None,
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Read => "read",
            Self::Comment => "comment",
            Self::Write => "write",
        }
    }
}

/// One allowed repository. The number is GitHub's own and never changes or gets reused; the name can.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AllowedRepo {
    pub id: i64,
    pub full_name: String,
}

/// The repositories a rights change names. A caller sends names only; `look_up_repos` adds GitHub's numbers
/// on the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct RepoChoice {
    names: Vec<String>,
    #[serde(skip)]
    found: Option<Vec<AllowedRepo>>,
}

impl RepoChoice {
    pub(crate) fn new(names: Vec<String>) -> Self {
        Self { names, found: None }
    }

    fn all(&self) -> bool {
        matches!(self.names.as_slice(), [only] if only == "*")
    }

    /// `(repo_scope, repo_allowlist)`. An empty choice is an empty list: no repositories.
    fn stored(&self) -> Result<(&'static str, String), String> {
        if self.all() {
            return Ok(("all", "[]".into()));
        }
        let found = match &self.found {
            Some(found) => found.as_slice(),
            None if self.names.is_empty() => &[],
            None => return Err("The GitHub repositories were not looked up.".into()),
        };
        Ok(("selected", serde_json::to_string(found).expect("repositories serialize")))
    }

    /// Finds each name as this account sees it.
    async fn look_up(
        &mut self,
        history: &History,
        vault: &Vault,
        api: &GitHubApi,
        account_id: &str,
    ) -> Result<(), &'static str> {
        if self.all() || self.names.is_empty() {
            return Ok(());
        }
        if self.names.len() > MAX_REPOS {
            return Err("Name at most 100 repositories, or choose all of them.");
        }
        let names = self
            .names
            .iter()
            .map(|name| Repository::parse(name.trim()))
            .collect::<Option<Vec<_>>>()
            .ok_or("Write each repository as owner/name, or only \"*\" for all of them.")?;
        let token = github_auth::access_token(history, vault, api, account_id)
            .await
            .map_err(AuthError::message)?;
        let mut found: Vec<AllowedRepo> = Vec::with_capacity(names.len());
        for name in &names {
            let repo = api.repo(&token, name).await.map_err(|error| match error {
                GitHubError::NotFound => {
                    "One of these repositories was not found, or this GitHub account cannot see it."
                }
                GitHubError::Unauthorized => github_auth::refused(history, vault, account_id, &token).message(),
                error => error.message(),
            })?;
            if !found.iter().any(|kept| kept.id == repo.id) {
                found.push(AllowedRepo { id: repo.id, full_name: repo.full_name });
            }
        }
        self.found = Some(found);
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct Account {
    id: String,
    github_user_id: i64,
    login: String,
    label: String,
    auth_kind: String,
    enabled: bool,
    status: String,
    last_sync_ms: Option<i64>,
    last_error: Option<String>,
    created_ms: i64,
    updated_ms: i64,
}

const ACCOUNT_COLS: &str =
    "id,github_user_id,login,label,auth_kind,enabled,status,last_sync_ms,last_error,created_ms,updated_ms";

impl Account {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            github_user_id: row.get(1)?,
            login: row.get(2)?,
            label: row.get(3)?,
            auth_kind: row.get(4)?,
            enabled: row.get(5)?,
            status: row.get(6)?,
            last_sync_ms: row.get(7)?,
            last_error: row.get(8)?,
            created_ms: row.get(9)?,
            updated_ms: row.get(10)?,
        })
    }

    fn all(db: &Connection) -> rusqlite::Result<Vec<Self>> {
        db.prepare(&format!("SELECT {ACCOUNT_COLS} FROM github_accounts ORDER BY created_ms, id"))?
            .query_map([], Self::read)?
            .collect()
    }

    fn one(db: &Connection, id: &str) -> rusqlite::Result<Option<Self>> {
        db.query_row(&format!("SELECT {ACCOUNT_COLS} FROM github_accounts WHERE id=?1"), [id], Self::read)
            .optional()
    }

    fn is(&self, hint: &str) -> bool {
        self.id == hint
            || self.login.eq_ignore_ascii_case(hint)
            || (!self.label.is_empty() && self.label.eq_ignore_ascii_case(hint))
    }

    /// The login with the id: the same person can be connected more than once.
    fn shown(&self) -> String {
        format!("{} ({})", self.login, self.id)
    }

    fn is_app(&self) -> bool {
        self.auth_kind == AuthKind::App.as_str()
    }
}

#[derive(Clone, Debug, Serialize)]
struct Grant {
    bot_name: String,
    access: Access,
    repo_scope: String,
    repos: Vec<AllowedRepo>,
}

impl Grant {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            bot_name: row.get(0)?,
            // Anything unreadable gives nothing: no access, no repositories.
            access: Access::parse(&row.get::<_, String>(1)?).unwrap_or(Access::None),
            repo_scope: row.get(2)?,
            repos: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or_default(),
        })
    }

    fn of_account(db: &Connection, account_id: &str) -> rusqlite::Result<Vec<Self>> {
        db.prepare(
            "SELECT bot_name,access,repo_scope,repo_allowlist FROM github_bot_grants
             WHERE account_id=?1 ORDER BY bot_name COLLATE NOCASE",
        )?
        .query_map([account_id], Self::read)?
        .collect()
    }

    fn of_bot(db: &Connection, account_id: &str, bot_name: &str) -> rusqlite::Result<Option<Self>> {
        db.query_row(
            "SELECT bot_name,access,repo_scope,repo_allowlist FROM github_bot_grants
             WHERE account_id=?1 AND bot_name=?2 COLLATE NOCASE",
            params![account_id, bot_name],
            Self::read,
        )
        .optional()
    }

    /// Whether this grant covers `full_name`, and the number it must have. None for "all".
    fn covers(&self, full_name: &str) -> Option<Option<i64>> {
        if self.repo_scope == "all" {
            return Some(None);
        }
        self.repos
            .iter()
            .find(|repo| repo.full_name.eq_ignore_ascii_case(full_name))
            .map(|repo| Some(repo.id))
    }
}

/// Saves one grant and returns the tier it replaces. `none` removes the row. Without `repos` the list
/// stays as it is, so changing the tier never widens or loses it; a first grant has no list to keep.
fn save_grant(
    db: &Connection,
    account_id: &str,
    bot_name: &str,
    access: Access,
    repos: Option<&RepoChoice>,
    at: i64,
) -> rusqlite::Result<Result<Access, String>> {
    let old = Grant::of_bot(db, account_id, bot_name)?;
    let previous = old.as_ref().map_or(Access::None, |grant| grant.access);
    if access == Access::None {
        db.execute(
            "DELETE FROM github_bot_grants WHERE account_id=?1 AND bot_name=?2 COLLATE NOCASE",
            params![account_id, bot_name],
        )?;
        return Ok(Ok(previous));
    }
    match repos.map(RepoChoice::stored) {
        Some(Err(why)) => return Ok(Err(why)),
        Some(Ok((scope, allowlist))) => {
            db.execute(
                "INSERT INTO github_bot_grants(account_id,bot_name,access,repo_scope,repo_allowlist,updated_ms)
                 VALUES(?1,?2,?3,?4,?5,?6)
                 ON CONFLICT(account_id,bot_name) DO UPDATE SET bot_name=excluded.bot_name,access=excluded.access,
                   repo_scope=excluded.repo_scope,repo_allowlist=excluded.repo_allowlist,updated_ms=excluded.updated_ms",
                params![account_id, bot_name, access.as_str(), scope, allowlist, at],
            )?;
        }
        None if old.is_none() => return Ok(Err(FIRST_GRANT.into())),
        None => {
            db.execute(
                "UPDATE github_bot_grants SET bot_name=?2,access=?3,updated_ms=?4
                 WHERE account_id=?1 AND bot_name=?2 COLLATE NOCASE",
                params![account_id, bot_name, access.as_str(), at],
            )?;
        }
    }
    Ok(Ok(previous))
}

// ---- authorize ----

/// What an action needs (the table in the design: reading, commenting, or creating issues and PRs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Need {
    Read,
    Comment,
    Write,
}

impl Need {
    fn tier(self) -> Access {
        match self {
            Self::Read => Access::Read,
            Self::Comment => Access::Comment,
            Self::Write => Access::Write,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AccessError {
    /// Helpers and unknown terminals have no GitHub access of their own.
    NotABot,
    NoAccount,
    Disabled,
    /// Several accounts give this bot the repository.
    Ambiguous(Vec<String>),
    /// The repository is the bot's to use, but not for this.
    Tier { has: Access, needs: Access },
    NotAllowed,
    Auth(AuthError),
}

impl AccessError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::NotABot => "Only a bot can use GitHub accounts. Helpers return what they need in their final answer.".into(),
            Self::NoAccount => "This bot has no such GitHub account. Ask the person to grant access in Integrations.".into(),
            Self::Disabled => "This GitHub account is turned off in Integrations.".into(),
            Self::Ambiguous(logins) => format!("Several GitHub accounts fit ({}). Specify `account`.", logins.join(", ")),
            Self::Tier { has, needs } => {
                format!("This bot has `{}` access to GitHub; this needs `{}`.", has.as_str(), needs.as_str())
            }
            Self::NotAllowed => NO_REPO.into(),
            Self::Auth(error) => error.message().into(),
        }
    }

    /// Whether asking again later can help without anyone changing a right or a sign-in.
    pub(crate) fn is_temporary(&self) -> bool {
        matches!(self, Self::Auth(AuthError::Storage | AuthError::GitHub(_)))
    }
}

impl From<StoreError> for AccessError {
    fn from(_: StoreError) -> Self {
        Self::Auth(AuthError::Storage)
    }
}

/// A repository one bot may use now, with the client to use it. It has no `Debug`: it holds a token.
pub(crate) struct AuthorizedRepo {
    pub account_id: String,
    pub login: String,
    /// Signed in with a fine-grained token, which cannot read check runs.
    pub pat: bool,
    pub repo: Repo,
    pub api: GitHubApi,
    pub token: String,
}

/// The account and the repository number its grant demands. Decided from saved rights alone.
fn permitted(
    db: &Connection,
    bot_name: &str,
    full_name: &str,
    need: Need,
    account_hint: Option<&str>,
) -> Result<(Account, Option<i64>), AccessError> {
    let hint = account_hint.map(str::trim).filter(|hint| !hint.is_empty());
    let mut disabled = false;
    let mut granted = Vec::new();
    for account in Account::all(db).map_err(StoreError::from)? {
        if hint.is_some_and(|hint| !account.is(hint)) {
            continue;
        }
        match Grant::of_bot(db, &account.id, bot_name).map_err(StoreError::from)? {
            Some(grant) if grant.access > Access::None => {
                if account.enabled { granted.push((account, grant)) } else { disabled = true }
            }
            _ => {}
        }
    }
    if granted.is_empty() {
        return Err(if disabled { AccessError::Disabled } else { AccessError::NoAccount });
    }
    let covering: Vec<_> = granted
        .into_iter()
        .filter_map(|(account, grant)| grant.covers(full_name).map(|id| (account, grant.access, id)))
        .collect();
    let Some(has) = covering.iter().map(|(_, access, _)| *access).max() else {
        return Err(AccessError::NotAllowed);
    };
    let needs = need.tier();
    let mut fitting: Vec<_> = covering.into_iter().filter(|(_, access, _)| *access >= needs).collect();
    if fitting.len() > 1 {
        return Err(AccessError::Ambiguous(fitting.iter().map(|(account, ..)| account.shown()).collect()));
    }
    let Some((account, _, id)) = fitting.pop() else {
        return Err(AccessError::Tier { has, needs });
    };
    if account.status == "needs_reconnect" {
        return Err(AccessError::Auth(AuthError::NeedsReconnect));
    }
    Ok((account, id))
}

/// Checks that this bot may do this in this repository now, and supplies the client for it. Call it for
/// every use and every poll: rights, the account and the repository behind a name can all change.
pub(crate) async fn authorize(
    history: &History,
    vault: Option<&Vault>,
    bot: &Who,
    repo: &str,
    need: Need,
    account_hint: Option<&str>,
) -> Result<AuthorizedRepo, AccessError> {
    authorize_with(&GitHubApi::production(), history, vault, bot, repo, need, account_hint).await
}

async fn authorize_with(
    api: &GitHubApi,
    history: &History,
    vault: Option<&Vault>,
    bot: &Who,
    repo: &str,
    need: Need,
    account_hint: Option<&str>,
) -> Result<AuthorizedRepo, AccessError> {
    let Who::Bot(bot) = bot else {
        return Err(AccessError::NotABot);
    };
    let wanted = Repository::parse(repo.trim()).ok_or(AccessError::NotAllowed)?;
    let (account, allowed_id) = {
        let db = history.db()?;
        permitted(&db, &bot.name, &wanted.name(), need, account_hint)?
    };
    let vault = vault.ok_or(AccessError::Auth(AuthError::Storage))?;
    let token = github_auth::access_token(history, vault, api, &account.id)
        .await
        .map_err(AccessError::Auth)?;
    let found = api.repo(&token, &wanted).await.map_err(|error| match error {
        GitHubError::NotFound | GitHubError::Forbidden => AccessError::NotAllowed,
        GitHubError::Unauthorized => {
            AccessError::Auth(github_auth::refused(history, vault, &account.id, &token))
        }
        error => AccessError::Auth(AuthError::GitHub(error)),
    })?;
    // A renamed, transferred or reused name must not lead to another repository.
    if !found.full_name.eq_ignore_ascii_case(&wanted.name()) || allowed_id.is_some_and(|id| id != found.id) {
        return Err(AccessError::NotAllowed);
    }
    Ok(AuthorizedRepo {
        pat: !account.is_app(),
        account_id: account.id,
        login: account.login,
        repo: found,
        api: api.clone(),
        token,
    })
}

/// The token of the account a trigger is bound to, if its owner bot may read `repo` with it now.
pub(crate) async fn account_token(
    history: &History,
    vault: Option<&Vault>,
    owner_bot: &str,
    repo: &str,
    account_id: &str,
) -> Result<String, AccessError> {
    let owner = {
        let db = history.db()?;
        crate::bots::one(&db, owner_bot).map_err(StoreError::from)?
    };
    let owner = Who::Bot(Box::new(owner.ok_or(AccessError::NotABot)?));
    Ok(authorize(history, vault, &owner, repo, Need::Read, Some(account_id)).await?.token)
}

/// How one bot's CI watch reads a pull request.
pub(crate) enum WatchAccess {
    /// No GitHub access covers the repository: read it as anyone can.
    Public,
    Account(Box<AuthorizedRepo>),
    /// The bot's account may no longer read it. Nothing else is tried in its place.
    Refused(String),
    Later,
}

/// Decided anew for each bot and each check, so one bot's account never reads for another bot.
pub(crate) async fn watch_access(
    api: &GitHubApi,
    history: &History,
    vault: Option<&Vault>,
    bot_id: &str,
    repo: &str,
) -> WatchAccess {
    let mut failed = Vec::new();
    match watch_accounts(history, bot_id, repo, &mut failed) {
        Ok((bot, accounts)) => {
            // Several accounts may cover the repository; the oldest that works reads it.
            for (account, any_repo) in accounts {
                match authorize_with(api, history, vault, &bot, repo, Need::Read, Some(&account)).await {
                    Ok(found) => return WatchAccess::Account(Box::new(found)),
                    // "All repositories" are those the account can see. This is not one of them, so the
                    // grant says nothing about it.
                    Err(AccessError::NotAllowed) if any_repo => {}
                    Err(error) => failed.push(error),
                }
            }
        }
        Err(error) => failed.push(error),
    }
    // A refusal stops the watch until someone resumes it, so it waits while any account may still answer.
    if failed.iter().any(AccessError::is_temporary) {
        return WatchAccess::Later;
    }
    failed.first().map_or(WatchAccess::Public, |error| WatchAccess::Refused(error.message()))
}

/// The bot and the accounts whose grants cover `repo`, oldest first, each with whether it was granted all
/// repositories instead of this one. `failed` gets why a covering account cannot be used.
fn watch_accounts(
    history: &History,
    bot_id: &str,
    repo: &str,
    failed: &mut Vec<AccessError>,
) -> Result<(Who, Vec<(String, bool)>), AccessError> {
    let db = history.db()?;
    let bot = crate::bots::one(&db, bot_id).map_err(StoreError::from)?.ok_or(AccessError::NotABot)?;
    let mut accounts = Vec::new();
    for account in Account::all(&db).map_err(StoreError::from)? {
        match permitted(&db, &bot.name, repo, Need::Read, Some(&account.id)) {
            Ok((account, id)) => accounts.push((account.id, id.is_none())),
            Err(error @ AccessError::Auth(_)) => failed.push(error),
            // Not granted here, or turned off: that counts only when the bot has no other account.
            Err(_) => {}
        }
    }
    if accounts.is_empty() && failed.is_empty() {
        match permitted(&db, &bot.name, repo, Need::Read, None) {
            Ok(_) | Err(AccessError::NoAccount | AccessError::NotAllowed) => {}
            Err(error) => failed.push(error),
        }
    }
    Ok((Who::Bot(Box::new(bot)), accounts))
}

// ---- Rights commands (`bot rights`, `bot_rights_show`, `bot_rights_set`) ----

pub(crate) fn list_rights(db: &Connection, bot_filter: Option<&str>) -> rusqlite::Result<Vec<Value>> {
    let mut out = Vec::new();
    for account in Account::all(db)? {
        let mut grants = Grant::of_account(db, &account.id)?;
        grants.retain(|grant| bot_filter.is_none_or(|wanted| grant.bot_name.eq_ignore_ascii_case(wanted)));
        out.push(json!({
            "id": account.id,
            "login": account.login,
            "label": account.label,
            "auth_kind": account.auth_kind,
            "enabled": account.enabled,
            "status": account.status,
            "grants": grants,
        }));
    }
    Ok(out)
}

/// The accounts a rights change is for: the named one, "all", or the only one.
fn change_targets(db: &Connection, account: Option<&str>) -> rusqlite::Result<Result<Vec<Account>, String>> {
    let accounts = Account::all(db)?;
    if accounts.is_empty() {
        return Ok(Err("No GitHub accounts are connected.".into()));
    }
    let asked = account.map(str::trim).filter(|asked| !asked.is_empty());
    let logins = |accounts: &[Account]| {
        accounts.iter().map(Account::shown).collect::<Vec<_>>().join(", ")
    };
    Ok(match asked {
        Some(asked) if asked.eq_ignore_ascii_case("all") => Ok(accounts),
        None if accounts.len() == 1 => Ok(accounts),
        None => Err(format!(
            "Several GitHub accounts are connected: {}. Specify --account LOGIN_OR_ID or --account all.",
            logins(&accounts)
        )),
        Some(asked) => {
            let matched: Vec<_> = accounts.into_iter().filter(|account| account.is(asked)).collect();
            match matched.len() {
                0 => Err(format!("No GitHub account matches \"{asked}\".")),
                1 => Ok(matched),
                _ => Err(format!("Several GitHub accounts match \"{asked}\": {}. Use an id.", logins(&matched))),
            }
        }
    })
}

/// Sets or revokes (`"none"`) a bot's GitHub grant on the target account(s) inside an open transaction.
pub(crate) fn set_bot_grant(
    db: &Connection,
    bot_name: &str,
    access: &str,
    account: Option<&str>,
    repos: Option<&RepoChoice>,
    at: i64,
) -> rusqlite::Result<Result<Vec<Value>, String>> {
    let Some(access) = Access::parse(access) else {
        return Ok(Err("GitHub access must be 'none', 'read', 'comment', or 'write'.".into()));
    };
    let targets = match change_targets(db, account)? {
        Ok(targets) => targets,
        Err(why) => return Ok(Err(why)),
    };
    // All accounts or none: the caller's transaction commits even when this returns a refusal.
    if access != Access::None {
        if let Some(Err(why)) = repos.map(RepoChoice::stored) {
            return Ok(Err(why));
        }
        if repos.is_none() {
            for account in &targets {
                if Grant::of_bot(db, &account.id, bot_name)?.is_none() {
                    return Ok(Err(FIRST_GRANT.into()));
                }
            }
        }
    }
    let mut updated = Vec::with_capacity(targets.len());
    for account in targets {
        let previous = match save_grant(db, &account.id, bot_name, access, repos, at)? {
            Ok(previous) => previous,
            Err(why) => return Ok(Err(why)),
        };
        drafts::cancel_refused(db, &account.id, at)?;
        let grant = Grant::of_bot(db, &account.id, bot_name)?;
        updated.push(json!({
            "account_id": account.id,
            "login": account.login,
            "label": account.label,
            "previous": previous,
            "access": access,
            "repo_scope": grant.as_ref().map(|grant| &grant.repo_scope),
            "repos": grant.as_ref().map(|grant| &grant.repos),
        }));
    }
    Ok(Ok(updated))
}

/// Adds GitHub's numbers to the repositories a GitHub rights change names. It asks GitHub, so it runs before
/// the change takes the database. `key` is the caller's launch, or None for the operator. A change the rights
/// check refuses anyway passes through unasked, so nobody else can use this to probe names.
pub(crate) async fn look_up_repos(w: &Workspace, key: Option<&str>, ask: Ask) -> Result<Ask, String> {
    look_up_repos_with(&GitHubApi::production(), &w.history, w.vault.as_ref(), key, ask).await
}

async fn look_up_repos_with(
    api: &GitHubApi,
    history: &History,
    vault: Option<&Vault>,
    key: Option<&str>,
    mut ask: Ask,
) -> Result<Ask, String> {
    let Ask::RightsSet { provider, access, account, repos: Some(repos), .. } = &mut ask else {
        return Ok(ask);
    };
    if !provider.trim().eq_ignore_ascii_case("github")
        || Access::parse(access).is_none_or(|access| access == Access::None)
        || repos.all()
        || repos.names.is_empty()
    {
        return Ok(ask);
    }
    const STORAGE: &str = "The workspace could not use its saved history.";
    let target = {
        let db = history.db().map_err(|_| STORAGE)?;
        if let Some(key) = key {
            let main = matches!(crate::bots::of_launch(&db, key).map_err(|_| STORAGE)?, Who::Bot(bot) if bot.main);
            if !main {
                return Ok(ask);
            }
        }
        let mut targets = change_targets(&db, account.as_deref()).map_err(|_| STORAGE)??;
        if targets.len() != 1 {
            return Err("Choose one GitHub account when you name repositories.".into());
        }
        targets.remove(0)
    };
    repos.look_up(history, vault.ok_or(NO_VAULT)?, api, &target.id).await?;
    // These numbers are what this account sees. Another one connected meanwhile must not receive them.
    *account = Some(target.id);
    Ok(ask)
}

// ---- Operator routes ----

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/integrations/github/accounts", get(list_accounts))
        .route("/api/integrations/github/device/start", post(start_device))
        .route("/api/integrations/github/device/{attempt_id}", get(read_device).delete(cancel_device))
        .route("/api/integrations/github/accounts/pat", post(connect_pat))
        .route("/api/integrations/github/accounts/{id}", patch(edit_account).delete(disconnect))
        .route("/api/integrations/github/accounts/{id}/test", post(test_account))
        .route("/api/integrations/github/accounts/{id}/repos", get(list_repos))
        .route("/api/integrations/github/accounts/{id}/grants", put(put_grants))
        .merge(drafts::routes())
        .route(
            "/github-connect.js",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/github-connect.js"),
                )
            }),
        )
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct StartBody {
    label: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatBody {
    #[serde(default)]
    label: Option<String>,
    token: String,
    /// Replaces the token of this account and keeps its grants.
    #[serde(default)]
    account_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditBody {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
}

/// `{"grants":{"Bot":{"access":"read","repos":["owner/name"]}}}`. Bots left out keep their grants.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantsBody {
    grants: BTreeMap<String, GrantBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantBody {
    access: Access,
    /// Left out: the saved list stays. `["*"]`: every repository the account can use.
    #[serde(default)]
    repos: Option<RepoChoice>,
}

fn body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    // The rejection could quote the body, which may hold a token.
    body.map(|Json(value)| value).map_err(|_| Failure::Input("Invalid JSON request body.").into())
}

fn clean_label(raw: &str) -> Result<String, Failure> {
    let label = raw.trim();
    if label.len() > 80 || label.chars().any(char::is_control) {
        return Err(Failure::Input("Use up to 80 printable characters for the GitHub label."));
    }
    Ok(label.to_owned())
}

fn upstream(error: GitHubError) -> ApiError {
    ApiError::ConnectedFiles(error.message())
}

fn auth_failure(error: AuthError) -> ApiError {
    match error {
        AuthError::Storage => StoreError.into(),
        error => ApiError::ConnectedFiles(error.message()),
    }
}

fn vault(w: &Workspace) -> Result<&Vault, ApiError> {
    w.vault.as_ref().ok_or(ApiError::ConnectedFiles(NO_VAULT))
}

fn account(history: &History, id: &str) -> Result<Account, ApiError> {
    let db = history.db()?;
    Account::one(&db, id).map_err(StoreError::from)?.ok_or(ApiError::NotFound)
}

/// What the operator sees of an account. It has no token and no Vault entry name.
fn view(db: &Connection, account: &Account) -> Result<Value, StoreError> {
    let grants: BTreeMap<String, Value> = Grant::of_account(db, &account.id)?
        .into_iter()
        .map(|grant| {
            let shown = json!({"access": grant.access, "repo_scope": grant.repo_scope, "repos": grant.repos});
            (grant.bot_name, shown)
        })
        .collect();
    Ok(json!({
        "id": account.id,
        "github_user_id": account.github_user_id,
        "login": account.login,
        "label": account.label,
        "auth_kind": account.auth_kind,
        "enabled": account.enabled,
        "status": account.status,
        "last_sync_ms": account.last_sync_ms,
        "last_error": account.last_error,
        "created_ms": account.created_ms,
        "updated_ms": account.updated_ms,
        "grants": grants,
    }))
}

fn shown(history: &History, id: &str) -> Result<Json<Value>, ApiError> {
    let account = account(history, id)?;
    let db = history.db()?;
    Ok(Json(view(&db, &account)?))
}

async fn list_accounts(State(w): State<Workspace>) -> Result<Json<Value>, ApiError> {
    let db = w.history.db()?;
    let accounts = Account::all(&db)
        .map_err(StoreError::from)?
        .iter()
        .map(|account| view(&db, account))
        .collect::<Result<Vec<_>, _>>()?;
    let bots: Vec<Value> = db
        .prepare("SELECT id,name FROM bots WHERE removed_ms IS NULL ORDER BY created_ms,id")
        .and_then(|mut bots| {
            bots.query_map([], |row| {
                Ok(json!({"id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?}))
            })?
            .collect()
        })
        .map_err(StoreError::from)?;
    Ok(Json(json!({
        "app_configured": github_auth::client_id().is_some(),
        "install_url": github_auth::install_url(),
        "vault_configured": w.vault.is_some(),
        "bots": bots,
        "accounts": accounts,
    })))
}

async fn start_device(
    State(w): State<Workspace>,
    json: Result<Json<StartBody>, JsonRejection>,
) -> Result<Json<AttemptView>, ApiError> {
    let label = clean_label(&body(json)?.label)?;
    vault(&w)?;
    let client_id = github_auth::client_id().ok_or(ApiError::ConnectedFiles(
        "GitHub sign-in is not set up on this server. Set SWARMHUB_GITHUB_APP_CLIENT_ID, or use a fine-grained token.",
    ))?;
    let started = PENDING.start(&GitHubApi::production(), &client_id, label).await;
    Ok(Json(started.map_err(|error| match error {
        // GitHub answers 404 for a client ID it does not know.
        GitHubError::NotFound => ApiError::ConnectedFiles("GitHub does not know this App's client ID."),
        error => upstream(error),
    })?))
}

async fn read_device(
    State(w): State<Workspace>,
    Path(attempt_id): Path<String>,
) -> Result<Json<AttemptView>, ApiError> {
    let vault = vault(&w)?;
    let api = GitHubApi::production();
    Ok(Json(advance(&PENDING, &w.history, vault, &api, &attempt_id).await?.ok_or(ApiError::NotFound)?))
}

/// The attempt's state, after asking GitHub when the next question is due.
async fn advance(
    pending: &'static github_auth::PendingStore,
    history: &History,
    vault: &Vault,
    api: &GitHubApi,
    attempt_id: &str,
) -> Result<Option<AttemptView>, ApiError> {
    if let Some(turn) = pending.turn(attempt_id, now())? {
        let (history, vault, api) = (history.clone(), vault.clone(), api.clone());
        // A task of its own: GitHub hands out the tokens once, so a client that hangs up must not lose them.
        tokio::spawn(async move { take_turn(pending, &history, &vault, &api, &turn).await })
            .await
            .map_err(|_| StoreError)??;
    }
    if let Some(view) = pending.view(attempt_id, now())?
        && view.state == AttemptState::NeedsInstall
        && let Some(id) = &view.account_id
    {
        // The person may have chosen repositories since. A failed check changes nothing.
        if let Ok(token) = github_auth::access_token(history, vault, api, id).await
            && api.installed(&token).await == Ok(true)
        {
            set_status(history, id, "connected", None)?;
            pending.finish(attempt_id, AttemptState::Connected, Some(id.clone()), None)?;
        }
    }
    Ok(pending.view(attempt_id, now())?)
}

async fn take_turn(
    pending: &github_auth::PendingStore,
    history: &History,
    vault: &Vault,
    api: &GitHubApi,
    turn: &Turn,
) -> Result<(), StoreError> {
    let Polled::SignedIn(bundle) = pending.poll(api, turn).await? else {
        return Ok(());
    };
    let user = api.user(&bundle.access_token).await;
    let installed = api.installed(&bundle.access_token).await;
    // Cancelled meanwhile: the tokens are dropped unsaved.
    if !pending.wanted(turn)? {
        return Ok(());
    }
    let saved = match user {
        Ok(user) => {
            // Unknown counts as installed; "Test" says otherwise later.
            let status = if installed == Ok(false) { "needs_install" } else { "connected" };
            save_account(history, vault, &bundle, user.id, &user.login, Some(&turn.label), None, status)
                .await
                .map(|id| (id, status))
                .map_err(|_| "The workspace could not save this GitHub sign-in. Start again.")
        }
        Err(error) => Err(error.message()),
    };
    match saved {
        Ok((id, "needs_install")) => pending.finish(turn.id(), AttemptState::NeedsInstall, Some(id), None),
        Ok((id, _)) => pending.finish(turn.id(), AttemptState::Connected, Some(id), None),
        Err(why) => pending.finish(turn.id(), AttemptState::Failed, None, Some(why)),
    }
}

async fn cancel_device(Path(attempt_id): Path<String>) -> Result<Json<Value>, ApiError> {
    if !PENDING.cancel(&attempt_id)? {
        return Err(ApiError::NotFound);
    }
    Ok(Json(json!({"cancelled": true})))
}

/// Saves a sign-in: over `replace`, over the same person's App account, or as a new account. The token goes
/// to the Vault first, so an account row never points at nothing. `NotFound` when `replace` was disconnected.
#[allow(clippy::too_many_arguments)]
async fn save_account(
    history: &History,
    vault: &Vault,
    bundle: &TokenBundle,
    user_id: i64,
    login: &str,
    label: Option<&str>,
    replace: Option<&str>,
    status: &str,
) -> Result<String, ApiError> {
    let known: Option<String> = match replace {
        Some(id) => Some(id.to_owned()),
        None if bundle.kind == AuthKind::App => app_account_id(history, user_id)?,
        None => None,
    };
    let lock = known.as_deref().map(github_auth::refresh_lock);
    let _turn = match &lock {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    // From here on nothing waits, so the token and the row are saved together. The account may have been
    // disconnected before: a replacement ends there, a new sign-in through the App gets a new account.
    let known = match known {
        Some(id) if github_auth::account_exists(history, &id)? => Some(id),
        Some(_) if replace.is_some() => return Err(ApiError::NotFound),
        _ => None,
    };
    let id = match &known {
        Some(id) => id.clone(),
        None => crate::gcal_oauth::random_hex_id()?,
    };
    github_auth::save_bundle(history, vault, &id, bundle)?;
    let at = now();
    let key = github_auth::vault_token_key(&id);
    let saved = history.db().and_then(|db| {
        let changed = if known.is_some() {
            db.execute(
                "UPDATE github_accounts SET login=?2,label=coalesce(nullif(?3,''),label),status=?4,
                   last_sync_ms=?5,last_error=NULL,updated_ms=?5 WHERE id=?1",
                params![id, login, label, status, at],
            )
        } else {
            db.execute(
                "INSERT INTO github_accounts(id,github_user_id,login,label,auth_kind,enabled,vault_token_key,status,last_sync_ms,created_ms,updated_ms)
                 VALUES(?1,?2,?3,coalesce(?4,''),?5,1,?6,?7,?8,?8,?8)",
                params![id, user_id, login, label, bundle.kind.as_str(), key, status, at],
            )
        };
        changed.map_err(StoreError::from)
    });
    match saved {
        Ok(1) => Ok(id),
        // No row holds this token, so the Vault must not keep it.
        Ok(_) => {
            vault.remove_connector(history, &key)?;
            Err(ApiError::NotFound)
        }
        Err(error) => {
            if known.is_none() {
                let _ = vault.remove_connector(history, &key);
            }
            Err(error.into())
        }
    }
}

fn app_account_id(history: &History, user_id: i64) -> Result<Option<String>, StoreError> {
    let db = history.db()?;
    Ok(db
        .query_row(
            "SELECT id FROM github_accounts WHERE github_user_id=?1 AND auth_kind='app'",
            [user_id],
            |row| row.get(0),
        )
        .optional()?)
}

async fn connect_pat(
    State(w): State<Workspace>,
    json: Result<Json<PatBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let vault = vault(&w)?;
    let id = save_pat(&w.history, vault, &GitHubApi::production(), body(json)?).await?;
    shown(&w.history, &id)
}

async fn save_pat(history: &History, vault: &Vault, api: &GitHubApi, pat: PatBody) -> Result<String, ApiError> {
    let token = github_auth::fine_grained_token(&pat.token).map_err(Failure::Input)?;
    let label = pat.label.as_deref().map(clean_label).transpose()?;
    let old = pat.account_id.as_deref().map(|id| account(history, id)).transpose()?;
    if old.as_ref().is_some_and(Account::is_app) {
        return Err(Failure::Input("This account signs in through the GitHub App. Sign in again instead.").into());
    }
    let user = api.user(token).await.map_err(|error| match error {
        GitHubError::Unauthorized => Failure::Input("GitHub refused this token. It may be expired or revoked.").into(),
        error => upstream(error),
    })?;
    if old.as_ref().is_some_and(|old| old.github_user_id != user.id) {
        return Err(Failure::Input("This token belongs to another GitHub user. Connect it as a new account.").into());
    }
    let replace = old.as_ref().map(|old| old.id.as_str());
    save_account(history, vault, &TokenBundle::pat(token), user.id, &user.login, label.as_deref(), replace, "connected")
        .await
}

async fn edit_account(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    json: Result<Json<EditBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let edit = body(json)?;
    let label = edit.label.as_deref().map(clean_label).transpose()?;
    let changed = w
        .history
        .db()?
        .execute(
            "UPDATE github_accounts SET label=coalesce(?2,label),enabled=coalesce(?3,enabled),updated_ms=?4 WHERE id=?1",
            params![id, label, edit.enabled, now()],
        )
        .map_err(StoreError::from)?;
    if changed == 0 {
        return Err(ApiError::NotFound);
    }
    shown(&w.history, &id)
}

async fn disconnect(State(w): State<Workspace>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let removed = remove_account(&w.history, w.vault.as_ref(), &id).await?;
    // Without a client secret this server cannot revoke the token at GitHub, so the reply says where to.
    let revoke_url = if removed.is_app() {
        "https://github.com/settings/apps/authorizations"
    } else {
        "https://github.com/settings/personal-access-tokens"
    };
    Ok(Json(json!({"deleted": true, "id": id, "revoke_url": revoke_url})))
}

async fn remove_account(history: &History, vault: Option<&Vault>, id: &str) -> Result<Account, ApiError> {
    // A refresh or a new sign-in under way finishes first, so it cannot save a token after this removal.
    let lock = github_auth::refresh_lock(id);
    let _turn = lock.lock().await;
    let account = account(history, id)?;
    // The token first: if that fails, the account stays visible and can be disconnected again.
    vault
        .ok_or(ApiError::ConnectedFiles(NO_VAULT))?
        .remove_connector(history, &github_auth::vault_token_key(&account.id))?;
    let mut db = history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(StoreError::from)?;
    // Without grants no waiting draft is allowed, so their cards close and their bots are told.
    tx.execute("DELETE FROM github_bot_grants WHERE account_id=?1", [&account.id]).map_err(StoreError::from)?;
    drafts::cancel_refused(&tx, &account.id, now()).map_err(StoreError::from)?;
    for sql in [
        "DELETE FROM github_drafts WHERE account_id=?1",
        "DELETE FROM github_accounts WHERE id=?1",
    ] {
        tx.execute(sql, [&account.id]).map_err(StoreError::from)?;
    }
    tx.commit().map_err(StoreError::from)?;
    Ok(account)
}

fn set_status(history: &History, id: &str, status: &str, error: Option<&str>) -> Result<(), StoreError> {
    let at = now();
    history.db()?.execute(
        "UPDATE github_accounts SET status=?2,last_error=?3,updated_ms=?4,
           last_sync_ms=CASE WHEN ?3 IS NULL THEN ?4 ELSE last_sync_ms END WHERE id=?1",
        params![id, status, error, at],
    )?;
    Ok(())
}

async fn test_account(State(w): State<Workspace>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let checked = check_account(&w.history, vault(&w)?, &GitHubApi::production(), &id).await?;
    let mut shown = shown(&w.history, &id)?;
    shown["ok"] = checked.is_ok().into();
    Ok(shown)
}

/// Signs in once and records what came of it on the account.
async fn check_account(
    history: &History,
    vault: &Vault,
    api: &GitHubApi,
    id: &str,
) -> Result<Result<(), AuthError>, ApiError> {
    let account = account(history, id)?;
    let token = match github_auth::access_token(history, vault, api, id).await {
        Ok(token) => token,
        Err(error) => return failed(history, &account, error),
    };
    let user = api.user(&token).await;
    let installed = match (&user, account.is_app()) {
        (Ok(_), true) => api.installed(&token).await,
        _ => Ok(true),
    };
    match user.and_then(|user| installed.map(|installed| (user, installed))) {
        Ok((user, _)) if user.id != account.github_user_id => {
            failed(history, &account, github_auth::refused(history, vault, id, &token))
        }
        Ok((_, installed)) => {
            set_status(history, id, if installed { "connected" } else { "needs_install" }, None)?;
            Ok(Ok(()))
        }
        Err(GitHubError::Unauthorized) => {
            failed(history, &account, github_auth::refused(history, vault, id, &token))
        }
        Err(error) => failed(history, &account, AuthError::GitHub(error)),
    }
}

/// Shows a failure on the account. `NeedsReconnect` is already recorded with its status. A storage failure
/// says nothing about the account, so it is an error of the request instead.
fn failed(history: &History, account: &Account, error: AuthError) -> Result<Result<(), AuthError>, ApiError> {
    match error {
        AuthError::Storage => return Err(auth_failure(error)),
        AuthError::GitHub(_) => set_status(history, &account.id, &account.status, Some(error.message()))?,
        AuthError::NeedsReconnect => {}
    }
    Ok(Err(error))
}

async fn list_repos(State(w): State<Workspace>, Path(id): Path<String>) -> Result<Json<RepoListing>, ApiError> {
    let vault = vault(&w)?;
    let account = account(&w.history, &id)?;
    let api = GitHubApi::production();
    let token = github_auth::access_token(&w.history, vault, &api, &id).await.map_err(auth_failure)?;
    let listing = if account.is_app() { api.app_repos(&token).await } else { api.token_repos(&token).await };
    listing.map(Json).map_err(|error| match error {
        GitHubError::Unauthorized => auth_failure(github_auth::refused(&w.history, vault, &id, &token)),
        error => upstream(error),
    })
}

async fn put_grants(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    json: Result<Json<GrantsBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    save_grants(&w.history, w.vault.as_ref(), &GitHubApi::production(), &id, body(json)?).await?;
    w.history.notify_changed();
    shown(&w.history, &id)
}

async fn save_grants(
    history: &History,
    vault: Option<&Vault>,
    api: &GitHubApi,
    id: &str,
    mut body: GrantsBody,
) -> Result<(), ApiError> {
    account(history, id)?;
    if body.grants.len() > MAX_GRANTS {
        return Err(Failure::Input("Too many bot grants in one request.").into());
    }
    for grant in body.grants.values_mut().filter(|grant| grant.access != Access::None) {
        if let Some(repos) = &mut grant.repos {
            let vault = vault.ok_or(ApiError::ConnectedFiles(NO_VAULT))?;
            repos.look_up(history, vault, api, id).await.map_err(ApiError::ConnectedFiles)?;
        }
    }
    let mut db = history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(StoreError::from)?;
    // Disconnected while GitHub was answering.
    if Account::one(&tx, id).map_err(StoreError::from)?.is_none() {
        return Err(ApiError::NotFound);
    }
    let at = now();
    for (bot, grant) in &body.grants {
        // The saved spelling: rights are kept by name, and a renamed bot carries them along.
        let name: Option<String> = tx
            .query_row(
                "SELECT name FROM bots WHERE removed_ms IS NULL AND name=?1 COLLATE NOCASE LIMIT 1",
                [bot.trim()],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)?;
        let name = name.ok_or(Failure::Input("One of these bots does not exist."))?;
        // An early return drops the transaction, so one refused grant saves none of them.
        if save_grant(&tx, id, &name, grant.access, grant.repos.as_ref(), at)
            .map_err(StoreError::from)?
            .is_err()
        {
            return Err(Failure::Input(FIRST_GRANT).into());
        }
    }
    drafts::cancel_refused(&tx, id, at).map_err(StoreError::from)?;
    tx.commit().map_err(StoreError::from)?;
    Ok(())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod flow_tests;
