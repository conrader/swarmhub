//! Per-bot launch preferences. Re-read for each new agent, including a running bot's next helper.
//! Auto mode is on unless the person turned it off for that bot: a bot with no saved row, and a row
//! first written by any other setting, both launch in Auto.
use crate::{
    ApiError, Workspace, bots,
    command_reviewer::Candidate,
    core::{Failure, valid_name},
    helpers::{self, policy::Tier},
    history::StoreError,
    runtimes::Catalog,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::get,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub(crate) struct Settings {
    pub choice: Option<Tier>,
    pub auto_mode: bool,
    pub session_cap_cents: Option<i64>,
    pub document_read_only: bool,
    pub review_every_tool: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewed_role: Option<ReviewedRole>,
    pub command_reviewer: crate::command_reviewer::Model,
    pub reviewer_bot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer_bots: Option<Vec<Candidate>>,
    pub auto_changed_ms: Option<i64>,
    /// How much the bot asks before acting, as the person set it; `None` follows Auto mode.
    pub autonomy: Option<Autonomy>,
    pub guarded_autonomy: bool,
}

/// How much a bot asks the person before it acts. The person can turn it up or down for each bot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Autonomy {
    /// Asks before deleting, sending, spending or deploying, even when the task implies it.
    Careful,
    /// Finishes its task without asking about steps; asks before what cannot be taken back.
    Balanced,
    /// Does not ask for permission. It reports what it did.
    Full,
}

impl Autonomy {
    fn stored(name: Option<&str>) -> Option<Self> {
        match name? {
            "careful" => Some(Self::Careful),
            "balanced" => Some(Self::Balanced),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Careful => "careful",
            Self::Balanced => "balanced",
            Self::Full => "full",
        }
    }
}

impl Settings {
    /// The level in force: what the person chose, else what Auto mode stands for.
    pub(crate) fn effective_autonomy(&self) -> Autonomy {
        self.autonomy.unwrap_or(if self.auto_mode { Autonomy::Balanced } else { Autonomy::Careful })
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            choice: None,
            auto_mode: true,
            session_cap_cents: None,
            document_read_only: false,
            review_every_tool: false,
            reviewed_role: None,
            command_reviewer: Default::default(),
            reviewer_bot_id: None,
            reviewer_bots: None,
            auto_changed_ms: None,
            autonomy: None,
            guarded_autonomy: true,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Edit {
    Autonomy(AutonomyEdit),
    GuardedAutonomy(GuardedAutonomyEdit),
    Model(ModelEdit),
    Auto(AutoEdit),
    SessionCap(SessionCapEdit),
    DocumentReview(DocumentReviewEdit),
    ToolReview(ToolReviewEdit),
    Reviewer(ReviewerEdit),
    BotReviewer(BotReviewerEdit),
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AutonomyEdit {
    autonomy: Autonomy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuardedAutonomyEdit {
    expected_autonomy: Option<Autonomy>,
    // A named operation keeps older bridges from treating this as an unconditional write.
    change_autonomy: AutonomyChange,
}
#[derive(Deserialize)]
enum AutonomyChange {
    #[serde(rename = "inherit")]
    Inherit,
    #[serde(rename = "set")]
    Set(Autonomy),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelEdit {
    choice: serde_json::Value,
    #[serde(default)]
    existing_agents: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotReviewerEdit {
    reviewer_bot_id: String,
    #[serde(default)]
    existing_agents: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewerEdit {
    command_reviewer: crate::command_reviewer::Model,
    #[serde(default)]
    existing_agents: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionCapEdit { session_cap_cents: i64 }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentReviewEdit { document_read_only: bool }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AutoEdit {
    auto_mode: bool,
    #[serde(default)]
    existing_agents: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolReviewEdit {
    review_every_tool: bool,
    expected_role: Option<ReviewedRole>,
    #[serde(default)]
    existing_agents: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReviewedRole {
    core: String,
    bot: String,
    template: String,
    program: String,
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new().route("/api/bot-agent-settings/{bot}", get(read).post(save))
}

pub(crate) fn for_bot(db: &Connection, id: &str) -> rusqlite::Result<Settings> {
    Ok(db
        .query_row(
            "SELECT helper_template,helper_model,auto_mode,auto_changed_ms,command_reviewer,reviewer_bot_id,review_every_tool,session_cap_cents,document_read_only,autonomy FROM bot_agent_settings WHERE bot=?1",
            [id],
            |r| {
                let template: Option<String> = r.get(0)?;
                let model: Option<String> = r.get(1)?;
                Ok(Settings {
                    guarded_autonomy: true,
                    autonomy: Autonomy::stored(r.get::<_, Option<String>>(9)?.as_deref()),
                    review_every_tool: r.get(6)?,
                    reviewed_role: None,
                    session_cap_cents: r.get(7)?,
                    document_read_only: r.get(8)?,
                    reviewer_bot_id: r.get(5)?,
                    reviewer_bots: None,
                    choice: template
                        .zip(model)
                        .map(|(template, model)| Tier { template, model }),
                    auto_mode: r.get(2)?,
                    auto_changed_ms: r.get(3)?,
                    command_reviewer: crate::command_reviewer::Model::stored(&r.get::<_, String>(4)?),
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

pub(crate) fn for_launch(db: &Connection, key: &str) -> rusqlite::Result<Settings> {
    let owner: Option<String> = db.query_row(
        "SELECT parent_bot_id FROM journal WHERE launch_key=?1",
        [key],
        |r| r.get(0),
    )?;
    if let Some(owner) = owner {
        return for_bot(db, &owner);
    }
    // Older sessions, including direct chats whose bot has since been renamed.
    match bots::of_launch(db, key)? {
        bots::Who::Bot(bot) => for_bot(db, &bot.id),
        _ => Ok(Settings::default()),
    }
}

async fn read(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
) -> Result<Json<Settings>, ApiError> {
    if !bots::valid_id(&bot) {
        return Err(Failure::Input(bots::ID_SHAPE).into());
    }
    let settings = for_bot(&*w.history.db()?, &bot).map_err(StoreError::from)?;
    choices(&w, &bot, settings).await
}

async fn choices(
    w: &Workspace,
    owner: &str,
    mut settings: Settings,
) -> Result<Json<Settings>, ApiError> {
    let bots = bots::all(&*w.history.db()?).map_err(StoreError::from)?;
    let eligible: Vec<_> = bots.into_iter().filter(|b| b.id != owner).collect();
    let mut options = Vec::new();
    if !eligible.is_empty()
        && let Ok(templates) = w.core.templates().await
    {
        let catalog = Catalog::load(w.history.file());
        let defaults = bots::Settings::load(&*w.history.db()?).map_err(StoreError::from)?.default_models;
        options.extend(
            eligible
                .iter()
                .filter_map(|b| Candidate::resolve(b, &templates, &catalog, &defaults)),
        );
    }
    settings.reviewer_bots = Some(options);
    Ok(Json(settings))
}

async fn save(
    State(w): State<Workspace>,
    Path(bot): Path<String>,
    Json(body): Json<Edit>,
) -> Result<Json<Settings>, ApiError> {
    let existing: &[String] = match &body {
        Edit::SessionCap(_) | Edit::DocumentReview(_) | Edit::Autonomy(_) | Edit::GuardedAutonomy(_) => &[],
        Edit::Model(e) => &e.existing_agents,
        Edit::Auto(e) => &e.existing_agents,
        Edit::ToolReview(e) => &e.existing_agents,
        Edit::Reviewer(e) => &e.existing_agents,
        Edit::BotReviewer(e) => &e.existing_agents,
    };
    if !bots::valid_id(&bot) || existing.iter().any(|agent| !valid_name(agent)) {
        return Err(Failure::Input("Invalid bot or agent name.").into());
    }
    let mut reviewed_role = None;
    if let Edit::ToolReview(edit) = &body && let Some(role) = &edit.expected_role {
        if !edit.review_every_tool || role.bot != bot || !existing.is_empty()
            || !crate::service::review_program_enabled(role.program.clone()).await
        {
            return Err(ApiError::Conflict("The workspace could not confirm an enabled tool-review runtime for this bot."));
        }
        let (hello, templates) = tokio::try_join!(w.core.identify(), w.core.templates())?;
        let catalog = Catalog::load(w.history.file());
        if hello.core.id != role.core || !templates.iter().any(|t| t.name == role.template && valid_name(&t.name) && t.error.is_none()
            && !catalog.retired(t) && crate::runtimes::tool_review_program(&t.command) == Some(role.program.as_str())) {
            return Err(ApiError::Conflict("The selected template no longer supports this role’s tool review."));
        }
        reviewed_role = Some(role.clone());
    }
    let changes_auto = matches!(&body, Edit::Auto(_));
    let mut choice: Option<Tier> = None;
    if let Edit::Model(edit) = &body {
        choice = serde_json::from_value(edit.choice.clone()).map_err(|_| {
            Failure::Input("Choose a helper AI and model, or use the server settings.")
        })?;
        if let Some(tier) = &choice {
            let templates = w.core.templates().await?;
            helpers::fit(&templates, &Catalog::load(w.history.file()), tier).map_err(|_| {
                Failure::Input("This helper AI and model cannot be started on this server.")
            })?;
        }
    }
    let templates = if let Edit::BotReviewer(edit) = &body {
        if edit.reviewer_bot_id == bot || !bots::valid_id(&edit.reviewer_bot_id) {
            return Err(Failure::Input("Choose another Claude bot on this workspace.").into());
        }
        w.core.templates().await?
    } else {
        Vec::new()
    };
    let result = {
        let mut db = w.history.db()?;
        let tx = db.transaction().map_err(StoreError::from)?;
        if let Edit::Auto(edit) = &body
            && edit.auto_mode && for_bot(&tx, &bot).map_err(StoreError::from)?.review_every_tool
        {
            return Err(ApiError::Conflict("Turn off review for every tool before enabling Auto mode."));
        }
        match &body {
            Edit::GuardedAutonomy(edit) => {
                let current = for_bot(&tx, &bot).map_err(StoreError::from)?;
                if current.autonomy != edit.expected_autonomy {
                    return Err(ApiError::Conflict("Autonomy changed since this action was prepared."));
                }
                let level = match edit.change_autonomy {
                    AutonomyChange::Inherit => None,
                    AutonomyChange::Set(level) => Some(level.name()),
                };
                tx.execute("INSERT INTO bot_agent_settings(bot,autonomy,auto_mode) VALUES(?1,?2,1)
                    ON CONFLICT(bot) DO UPDATE SET autonomy=excluded.autonomy", params![bot, level])
            }
            Edit::Autonomy(edit) => tx.execute(
                "INSERT INTO bot_agent_settings(bot,autonomy,auto_mode) VALUES(?1,?2,1)
                 ON CONFLICT(bot) DO UPDATE SET autonomy=excluded.autonomy",
                params![bot, edit.autonomy.name()]),
            Edit::DocumentReview(edit) => {
                if !edit.document_read_only {
                    return Err(Failure::Input("This role keeps read-only document access.").into());
                }
                tx.execute("INSERT INTO bot_agent_settings(bot,document_read_only) VALUES(?1,1)
                    ON CONFLICT(bot) DO UPDATE SET document_read_only=1", [&bot])
            }
            Edit::SessionCap(edit) => {
                // The app sets this before exposing a newly created bot. Existing sessions
                // have an immutable ceiling recorded when they launch.
                if !(1..=900_719_925).contains(&edit.session_cap_cents) {
                    return Err(Failure::Input("Enter a positive session limit in US cents.").into());
                }
                tx.execute("INSERT INTO bot_agent_settings(bot,session_cap_cents,auto_mode) VALUES(?1,?2,1)
                    ON CONFLICT(bot) DO UPDATE SET session_cap_cents=excluded.session_cap_cents",
                    params![bot,edit.session_cap_cents])
            }
            Edit::ToolReview(edit) => tx.execute(
                "INSERT INTO bot_agent_settings(bot,review_every_tool,auto_changed_ms,auto_mode) VALUES(?1,?2,?3,NOT ?2)
                 ON CONFLICT(bot) DO UPDATE SET review_every_tool=excluded.review_every_tool,
                 auto_mode=CASE WHEN excluded.review_every_tool THEN 0 ELSE 1 END,
                 auto_changed_ms=CASE WHEN review_every_tool!=excluded.review_every_tool THEN excluded.auto_changed_ms ELSE auto_changed_ms END",
                 params![bot,edit.review_every_tool,crate::history::now()]),
            Edit::Model(_) => tx.execute(
                "INSERT INTO bot_agent_settings(bot,helper_template,helper_model,auto_mode) VALUES(?1,?2,?3,1)
                 ON CONFLICT(bot) DO UPDATE SET helper_template=excluded.helper_template,helper_model=excluded.helper_model",
                params![bot, choice.as_ref().map(|c| &c.template), choice.as_ref().map(|c| &c.model)]),
            Edit::Reviewer(edit) => tx.execute(
                "INSERT INTO bot_agent_settings(bot,command_reviewer,auto_mode) VALUES(?1,?2,1)
                 ON CONFLICT(bot) DO UPDATE SET command_reviewer=excluded.command_reviewer,reviewer_bot_id=NULL",
                params![bot, edit.command_reviewer.name()]),
            Edit::BotReviewer(edit) => {
                if bots::one(&tx, &edit.reviewer_bot_id).map_err(StoreError::from)?
                    .and_then(|b| Candidate::resolve(&b, &templates, &Catalog::load(w.history.file()), &bots::Settings::load(&tx).ok()?.default_models)).is_none() {
                    return Err(Failure::Input("This bot is unavailable as a Claude reviewer on this workspace.").into());
                }
                tx.execute("INSERT INTO bot_agent_settings(bot,reviewer_bot_id,auto_mode) VALUES(?1,?2,1)
                    ON CONFLICT(bot) DO UPDATE SET reviewer_bot_id=excluded.reviewer_bot_id,command_reviewer='off'",
                    params![bot, edit.reviewer_bot_id])
            },
            Edit::Auto(edit) => tx.execute(
                "INSERT INTO bot_agent_settings(bot,auto_mode,auto_changed_ms) VALUES(?1,?2,?3)
                 ON CONFLICT(bot) DO UPDATE SET auto_mode=excluded.auto_mode,
                 auto_changed_ms=CASE WHEN auto_mode!=excluded.auto_mode THEN excluded.auto_changed_ms ELSE auto_changed_ms END",
                 params![bot,edit.auto_mode,crate::history::now()]),
        }.map_err(StoreError::from)?;
        for agent in existing {
            tx.execute(
                "UPDATE journal SET parent_bot_id=?1 WHERE parent_bot_id IS NULL
                        AND launch_key IS NOT NULL AND agent=?2",
                params![bot, agent],
            )
            .map_err(StoreError::from)?;
        }
        let mut saved = for_bot(&tx, &bot).map_err(StoreError::from)?;
        saved.reviewed_role = reviewed_role;
        tx.commit().map_err(StoreError::from)?;
        saved
    };
    if changes_auto { crate::codex_agent::stream::apply_saved_reviewer(&w.history, &bot).await; }
    if matches!(&body, Edit::Auto(edit) if edit.auto_mode) {
        end_session_stuck_without_auto(&w, &bot).await;
    }
    // A running session keeps the rules it read when it started: the bot is told the new ones now.
    if matches!(&body, Edit::Autonomy(_) | Edit::GuardedAutonomy(_)) {
        bots::autonomy_changed(&w, &bot, result.effective_autonomy())?;
    }
    choices(&w, &bot, result).await
}

/// Auto mode was turned on while the bot's session, started without it, sits at a permission prompt. A
/// session keeps the sandbox it started with and that prompt would wait for the person for ever, so the
/// session ends here and the bot's next message starts one in Auto. A session that is working is left alone.
async fn end_session_stuck_without_auto(w: &Workspace, bot: &str) {
    let Some(bot) = w.history.db().ok().and_then(|db| bots::one(&db, bot).ok().flatten()) else {
        return;
    };
    let (Ok(hello), Ok(mut agents)) = (w.core.identify().await, w.core.agents().await) else {
        return;
    };
    let Some(index) = bots::desk::agent_of(&w.history, &hello.core.id, &agents, &bot) else {
        return;
    };
    let agent = agents.swap_remove(index);
    let at_prompt = agent
        .status
        .as_ref()
        .is_some_and(|status| status.state == "blocked" && status.kind.as_deref() == Some("permission"));
    let without_auto = agent.launch_key().is_some_and(|key| {
        w.history.db().ok().is_some_and(|db| {
            db.query_row("SELECT launch_auto FROM journal WHERE launch_key=?1", [key], |row| {
                row.get::<_, Option<bool>>(0)
            })
            .ok()
            .flatten()
                == Some(false)
        })
    });
    if at_prompt && without_auto && w.core.end(&agent).await.is_ok() {
        // SwarmHub ended it, not the person: its open hand-offs are given back on its next turn.
        bots::ended_at_prompt(w, &agent);
    }
}

pub(crate) const AUTO_ENV: &str = "SWARMHUB_PROJECT_AUTO";
pub(crate) fn project_auto() -> bool {
    std::env::var(AUTO_ENV).as_deref() == Ok("1")
}

pub(crate) fn auto_writable_dirs() -> Vec<std::path::PathBuf> {
    auto_writable_dirs_from(
        std::env::var_os(crate::helpers::SPOOL_ENV),
        std::env::var_os("SWARMHUB_RESULTS"),
    )
}

pub(crate) fn auto_writable_dirs_from(
    spool: Option<std::ffi::OsString>,
    results: Option<std::ffi::OsString>,
) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    for value in [spool, results].into_iter().flatten() {
        let path = std::path::PathBuf::from(value);
        if path.is_absolute()
            && path
                .to_str()
                .is_some_and(|s| !s.chars().any(char::is_control))
            && std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir())
            && !dirs.contains(&path)
        {
            dirs.push(path);
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_mode_is_on_until_the_person_turns_it_off() {
        let (_dir, history) = crate::bots::testing::journal(&["Doc", "Infra", "Legal", "Strict"]);
        let db = history.db().unwrap();
        let id = crate::bots::testing::id_of;
        // No saved row, and a launch nobody owns.
        assert!(for_bot(&db, &id("Doc")).unwrap().auto_mode);
        assert!(Settings::default().auto_mode);

        // What a workspace held before Auto became the default: rows first written by another
        // setting (a move between servers saves review_every_tool=0) started with Auto off.
        db.execute("INSERT INTO bot_agent_settings(bot,auto_mode,review_every_tool) VALUES(?1,0,0)", [id("Infra")]).unwrap();
        db.execute("INSERT INTO bot_agent_settings(bot,auto_mode,document_read_only) VALUES(?1,0,1)", [id("Legal")]).unwrap();
        db.execute("INSERT INTO bot_agent_settings(bot,auto_mode,review_every_tool) VALUES(?1,0,1)", [id("Strict")]).unwrap();
        db.execute_batch(&include_str!("migrate-auto-default.sql").replace("BEGIN IMMEDIATE;", "").replace("COMMIT;", "")).unwrap();
        let infra = for_bot(&db, &id("Infra")).unwrap();
        assert!(infra.auto_mode && infra.auto_changed_ms.is_some());
        // The two stricter roles keep their choice.
        assert!(!for_bot(&db, &id("Legal")).unwrap().auto_mode);
        assert!(!for_bot(&db, &id("Strict")).unwrap().auto_mode);

        // Afterwards the person's Off stays off.
        db.execute("UPDATE bot_agent_settings SET auto_mode=0 WHERE bot=?1", [id("Infra")]).unwrap();
        assert!(!for_bot(&db, &id("Infra")).unwrap().auto_mode);
    }
}
