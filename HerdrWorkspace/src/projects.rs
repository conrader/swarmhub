//! Projects bind agent grants to a Core folder, local root or enrolled node project.
//!
//! An app keeps the registry through `/api/projects` and says per agent which
//! projects that agent may use: at launch (`projects` in `POST /api/agents`) and afterwards
//! (`/api/agents/{address}/{created_ms}/projects`). A helper uses the projects of the agent that started it.
//!
//! An agent works on a project with `swarmhub-herdr project …` (`cli`). That command only asks, over the same
//! socket and request files as `helper` (`helpers`), so it also works from Codex's sandbox. The workspace finds
//! the project among the asking agent's, and dispatches the command or file operation through its configured transport
//! on its machine. The agent never names a host or a full path.
//!
//! This is bookkeeping, not isolation. Every agent runs as the workspace's account, and that account can reach
//! every machine added to Herdr Core. The list an agent gets decides what this command does for it, and nothing
//! else.

use crate::{
    machines::transport::{Binding, ProjectTransport, Route},
    node::client::{Local, NodeClient},
    Workspace,
    core::{self, Failure, Program},
    history::{History, StoreError, now},
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;

pub(crate) mod cli;

/// Core machine aliases cannot contain spaces. Existing SSH aliases (including "local") keep their meaning.
pub(crate) const WORKSPACE_HOST: &str = "Workspace host";

fn core_target(machine: &str) -> Option<&str> {
    (machine != WORKSPACE_HOST).then_some(machine)
}

const NAME_SHAPE: &str = "Use 1–32 lowercase letters, digits, dots, dashes or underscores for a project's name, starting with a letter or digit.";
const FOLDER_SHAPE: &str = "Give the project's folder as a full path on its machine, such as /srv/shop, without `..` in it.";
const NOTE_SHAPE: &str = "Keep the note to 500 characters of plain text.";
const ADD_SHAPE: &str =
    "Send name, machine (a name from /api/machines) and folder, and note if you like.";
const CHANGE_SHAPE: &str = "Send any of name, machine, folder and note.";
const GRANT_SHAPE: &str = "Send projects: the ids of the projects this agent may use, at most 64.";
const UNKNOWN_PROJECT: &str = "One of these projects no longer exists. Load the projects again.";
pub(crate) const LAUNCH_SHAPE: &str =
    "For projects, send the ids of up to 64 projects that exist. Load the projects again.";
const NOTE_CHARS: usize = 500;
const MAX_GRANTS: usize = 64;
/// Leave the legacy sequential ID range below new allocations. An offline client may
/// still hold a legacy ID that was removed before the server could record its retirement.
const LAST_LEGACY_PROJECT_ID: i64 = u32::MAX as i64;
/// How long a machine may take to say whether a folder exists.
const CHECK_SECONDS: u64 = 20;

const RUN_SECONDS: u64 = 120;
/// Core's own ceiling for one program.
const MAX_RUN_SECONDS: u64 = 600;
const COMMAND_BYTES: usize = 32 * 1024;
/// What one answer carries of a command's standard output and standard error. More is cut in the middle.
const OUT_BYTES: usize = 96 * 1024;
const ERR_BYTES: usize = 24 * 1024;
const READ_LINES: usize = 2000;
const READ_BYTES: usize = 100 * 1024;
pub(crate) const WRITE_BYTES: usize = 128 * 1024;
const MAX_EDITS: usize = 32;

const NOT_AN_AGENT: &str = "This terminal is not a SwarmHub agent session, so it has no projects.";
const NO_PROJECTS: &str = "You have no assigned projects. The person who runs this workspace chooses them for each agent in SwarmHub; ask them if you need one.";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Project {
    #[serde(flatten)]
    binding: Binding,
    id: i64,
    name: String,
    /// Herdr Core's name for the machine the folder is on.
    machine: String,
    folder: String,
    note: String,
    created_ms: i64,
    auto_approve_trusted_bots: bool,
}

impl Project {
    fn host(&self) -> &str {
        match &self.binding {
            Binding::Node { node_host, .. } => node_host,
            _ => &self.machine,
        }
    }

    async fn route<'a>(&self, w: &'a Workspace, workspace: &str, key: &str) -> Result<Route<'a>, String> {
        let state = w.history.file().parent().ok_or("Missing workspace state.")?;
        match &self.binding {
            Binding::Core => Ok(Route::Core(&w.core)),
            Binding::Local if self.machine == WORKSPACE_HOST => Local::pin(&self.folder, state)
                .map(Route::Local).map_err(|e| format!("Local project unavailable ({e})")),
            Binding::Local => Err("Local transport requires a workspace host project.".into()),
            Binding::Node { node_host, node_project_id, lease_class } =>
                NodeClient::open(state, node_host, node_project_id, lease_class.as_deref().unwrap_or("heavy_build"), workspace, key)
                    .await.map(Route::Node).map_err(|e| format!("Node project unavailable ({e})")),
        }
    }

    pub(crate) fn id(&self) -> i64 {
        self.id
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn worker_pin<'a>(
        &self,
        worker: &'a crate::machines::probe::Enrollment,
    ) -> Option<&'a crate::machines::probe::ProjectPin> {
        worker.projects.iter().find(|pin| {
            self.machine.eq_ignore_ascii_case(&worker.machine)
                && pin.id == self.id
                && pin.created_ms == self.created_ms
                && pin.folder == self.folder
        })
    }
}

/// A project with its machine's connection as it is now.
#[derive(Serialize)]
struct View {
    #[serde(flatten)]
    project: Project,
    /// connecting, connected, needs_login, needs_update or unreachable as Core reports the machine; `missing`
    /// when Core has no machine by that name any more; `unknown` when Core could not be asked.
    machine_state: String,
    reachable: bool,
}

fn valid_name(name: &str) -> bool {
    core::valid_name(name) && name.as_bytes()[0].is_ascii_alphanumeric()
}

fn valid_folder(folder: &str) -> bool {
    folder.len() <= 1024
        && folder.starts_with('/')
        && !folder.chars().any(char::is_control)
        && !folder.split('/').any(|part| part == "..")
}

fn valid_note(note: &str) -> bool {
    note.chars().count() <= NOTE_CHARS && !note.chars().any(|c| c.is_control() && c != '\n')
}

/// A file's path inside a project's folder, as an agent gives it: relative, and never climbing out.
fn inside(path: &str) -> bool {
    (1..=1024).contains(&path.len())
        && !path.starts_with('/')
        && !path.starts_with('~')
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|part| part == "..")
}

// ---- The registry.

fn has_auto_approve_column(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('projects') WHERE name = 'auto_approve_trusted_bots')",
        [],
        |r| r.get(0),
    )
}

fn has_project_transports_table(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'project_transports')",
        [],
        |r| r.get(0),
    )
}

fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        binding: Binding::read(row)?,
        id: row.get(0)?,
        name: row.get(1)?,
        machine: row.get(2)?,
        folder: row.get(3)?,
        note: row.get(4)?,
        created_ms: row.get(5)?,
        auto_approve_trusted_bots: row.get::<_, i64>(6)? != 0,
    })
}

fn columns(db: &Connection) -> rusqlite::Result<String> {
    let auto = if has_auto_approve_column(db)? { "p.auto_approve_trusted_bots" } else { "0" };
    if has_project_transports_table(db)? {
        Ok(format!("p.id,p.name,p.machine,p.folder,p.note,p.created_ms,{auto},
            COALESCE(t.project_transport,'core'),t.node_host,t.node_project_id,t.lease_class
            FROM projects p LEFT JOIN project_transports t ON t.project=CAST(p.id AS TEXT)"))
    } else {
        Ok(format!("p.id,p.name,p.machine,p.folder,p.note,p.created_ms,{auto},
            'core',NULL,NULL,NULL FROM projects p"))
    }
}

fn all(db: &Connection) -> rusqlite::Result<Vec<Project>> {
    let cols = columns(db)?;
    db.prepare(&format!("SELECT {cols} ORDER BY p.name"))?
        .query_map([], read)?
        .collect()
}

pub(crate) fn one(db: &Connection, id: i64) -> rusqlite::Result<Option<Project>> {
    let cols = columns(db)?;
    db.query_row(
        &format!("SELECT {cols} WHERE p.id=?1"),
        [id],
        read,
    )
    .optional()
}

/// The projects the agent with this launch key may use. A helper has those of the agent that started it.
pub(crate) fn granted(db: &Connection, key: &str) -> rusqlite::Result<Vec<Project>> {
    let cols = columns(db)?;
    db.prepare(&format!(
        "SELECT {cols} JOIN agent_projects a ON a.project=p.id
         WHERE a.launch_key=COALESCE(
            (SELECT h.parent_key FROM helpers h JOIN journal j ON j.id=h.launch WHERE j.launch_key=?1), ?1)
         ORDER BY p.name, p.id"
    ))?
    .query_map([key], read)?
    .collect()
}

pub(crate) fn can_use(db: &Connection, key: &str, project: i64) -> rusqlite::Result<bool> {
    Ok(granted(db, key)?.iter().any(|candidate| candidate.id == project))
}

/// Returns compact metadata for the projects explicitly granted to a bot (`bot.projects`),
/// ordered deterministically by project name then ID. Never includes ungranted projects.
pub(crate) fn granted_brains_for_ids(
    db: &Connection,
    ids: &[i64],
) -> rusqlite::Result<Vec<crate::bots::notes::GrantedBrain>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut matched: Vec<crate::bots::notes::GrantedBrain> = all(db)?
        .into_iter()
        .filter(|project| ids.contains(&project.id))
        .map(|project| crate::bots::notes::GrantedBrain {
            id: project.id,
            name: project.name,
            auto_approve: project.auto_approve_trusted_bots,
        })
        .collect();
    matched.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Ok(matched)
}

pub(crate) fn fixture_placement(
    project: &Project, policy: &crate::fleet_policy::Policy, input: &crate::jobs::Submit,
) -> Option<crate::job_worker::bridge::Placement> {
    let (worker, pin) = policy.workers.iter()
        .find_map(|worker| project.worker_pin(worker).map(|pin| (worker, pin)))?;
    let provider = input.provider;
    if crate::machines::probe::admission::heavy_capability(worker).is_err()
        || pin.folder != input.workdir
        || std::path::Path::new(&pin.folder).starts_with("/dev/shm")
        || pin.requirements.provider.is_some_and(|required| required != provider)
        || worker.fixture_runtime_profiles.get(&provider) != Some(&input.profile)
    {
        return None;
    }
    Some(crate::job_worker::bridge::Placement {
        host_id: worker.id.clone(),
        fingerprint: worker.fingerprint(),
        machine: worker.machine.clone(),
        target: worker.fixture_worker_target.clone()?,
        project_created_ms: pin.created_ms,
        provider,
        account_ref: worker.accounts.get(&provider)?.clone(),
        profile: input.profile.clone(),
    })
}

fn is_helper(db: &Connection, key: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM helpers h JOIN journal j ON j.id=h.launch WHERE j.launch_key=?1)",
        [key],
        |row| row.get(0),
    )
}

/// Makes `ids` the projects of the agent with this launch key. `false`, and no change, when one of them is not a
/// project.
fn grant(db: &mut Connection, key: &str, ids: &[i64]) -> rusqlite::Result<bool> {
    let change = db.transaction()?;
    if !replace_grants(&change, key, ids)? {
        return Ok(false);
    }
    change.commit()?;
    Ok(true)
}

fn replace_grants(db: &Connection, key: &str, ids: &[i64]) -> rusqlite::Result<bool> {
    db.execute("DELETE FROM agent_projects WHERE launch_key=?1", [key])?;
    for id in ids {
        let known = db.execute(
            "INSERT OR IGNORE INTO agent_projects (launch_key, project)
             SELECT ?1, id FROM projects WHERE id=?2",
            params![key, id],
        )?;
        if known == 0 && one(db, *id)?.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The names of the projects on each machine, for the machine list.
pub(crate) fn names_by_machine(
    history: &History,
) -> Result<HashMap<String, Vec<String>>, StoreError> {
    Ok(by_machine(&*history.db()?, false)?.into_iter().map(|(machine, projects)| {
        (machine, projects.into_iter().map(|project| project.name).collect())
    }).collect())
}

/// `names_by_machine` for the machines whose projects are reached through Core.
pub(crate) fn names_by_core_machine(
    history: &History,
) -> Result<HashMap<String, Vec<String>>, StoreError> {
    let mut found = HashMap::<_, Vec<_>>::new();
    for project in all(&*history.db()?)? {
        if matches!(project.binding, Binding::Core) && core_target(&project.machine).is_some() {
            found.entry(project.machine).or_default().push(project.name);
        }
    }
    Ok(found)
}

pub(crate) fn by_machine(db: &Connection, ignore_case: bool) -> Result<HashMap<String, Vec<Project>>, StoreError> {
    let mut found = HashMap::<_, Vec<_>>::new();
    for project in all(db)? {
        let name = if ignore_case { project.host().to_ascii_lowercase() } else { project.host().to_owned() };
        found.entry(name).or_default().push(project);
    }
    Ok(found)
}

/// The projects a launch request names, before anything is started. `None` when there are too many or one of
/// them does not exist (`LAUNCH_SHAPE`).
pub(crate) fn wanted(history: &History, ids: &[i64]) -> Result<Option<Vec<Project>>, StoreError> {
    if ids.len() > MAX_GRANTS {
        return Ok(None);
    }
    let db = history.db()?;
    let mut projects = Vec::new();
    for id in ids {
        match one(&db, *id)? {
            Some(project) => projects.push(project),
            None => return Ok(None),
        }
    }
    Ok(Some(projects))
}

#[cfg(test)]
pub(crate) fn grant_launch(history: &History, key: &str, ids: &[i64]) -> Result<bool, StoreError> {
    Ok(grant(&mut *history.db()?, key, ids)?)
}

/// Bind a prepared launch to the projects read when composing its first task.
pub(crate) fn grant_prepared_launch(
    history: &History,
    key: &str,
    projects: &[Project],
) -> Result<bool, StoreError> {
    let mut db = history.db()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for selected in projects {
        if one(&tx, selected.id)?.is_none_or(|p| p.created_ms != selected.created_ms) {
            return Ok(false);
        }
    }
    let ids: Vec<_> = projects.iter().map(Project::id).collect();
    if !replace_grants(&tx, key, &ids)? {
        return Ok(false);
    }
    tx.commit()?;
    Ok(true)
}

/// How `launch_hint` starts. Episodic memory takes the hint out of what it stores.
pub(crate) const LAUNCH_HINT_LEAD: &str = "You may work on these projects:";

/// One sentence for a new agent's first task: which projects it has and where to learn the rest.
pub(crate) fn launch_hint(projects: &[Project]) -> Option<String> {
    if projects.is_empty() {
        return None;
    }
    let names: Vec<String> = projects
        .iter()
        .map(|project| format!("{} (on {})", project.name, project.host()))
        .collect();
    Some(format!(
        "{LAUNCH_HINT_LEAD} {}. Run `swarmhub-herdr project list` to see them and how to run commands and edit files there.",
        names.join(", ")
    ))
}

// ---- For apps.

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/projects", get(list).post(add))
        .route("/api/projects/{id}", post(change))
        .route("/api/projects/{id}/remove", post(remove))
        .route(
            "/api/projects/{id}/transport",
            get(get_project_transport).post(set_project_transport),
        )
        .route(
            "/api/agents/{id}/{created}/projects",
            get(agent_projects).post(set_agent_projects),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectTransportBody {
    project_transport: String,
    #[serde(default)]
    node_host: Option<String>,
    #[serde(default)]
    node_project_id: Option<String>,
    #[serde(default)]
    lease_class: Option<String>,
}

pub(crate) fn list_project_transports(
    db: &Connection,
) -> rusqlite::Result<std::collections::BTreeMap<String, serde_json::Value>> {
    let mut out = std::collections::BTreeMap::new();
    for project in all(db)? {
        let mut entry = serde_json::to_value(&project.binding).unwrap_or_else(|_| json!({}));
        entry["name"] = json!(project.name);
        entry["machine"] = json!(project.machine);
        out.insert(project.id.to_string(), entry);
    }
    Ok(out)
}

async fn get_project_transport(State(w): State<Workspace>, Path(id): Path<i64>) -> Response {
    answered((|| {
        let db = w.history.reader().map_err(storage)?;
        let project = one(&db, id).map_err(storage)?.ok_or_else(gone)?;
        let mut payload = serde_json::to_value(&project.binding).map_err(storage)?;
        payload["project_id"] = json!(project.id);
        payload["name"] = json!(project.name);
        payload["machine"] = json!(project.machine);
        Ok(Json(payload).into_response())
    })())
}

async fn set_project_transport(
    State(w): State<Workspace>,
    Path(id): Path<i64>,
    bytes: Bytes,
) -> Response {
    answered((|| {
        let req: ProjectTransportBody = serde_json::from_slice(&bytes).map_err(|_| {
            invalid(r#"Send {"project_transport":"core"|"local"|"node"} (with node_host & node_project_id for node)."#)
        })?;
        let db = w.history.db().map_err(storage)?;
        let project = one(&db, id).map_err(storage)?.ok_or_else(gone)?;
        let binding = match req.project_transport.trim() {
            "core" => Binding::Core,
            "local" => {
                if project.machine != WORKSPACE_HOST {
                    return Err(invalid(
                        "Local project transport requires a project on Workspace host.",
                    ));
                }
                Binding::Local
            }
            "node" => {
                let host = req
                    .node_host
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && core::valid_name(s))
                    .ok_or_else(|| invalid("Node project transport requires a valid node_host."))?;
                let node_project_id = req
                    .node_project_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .ok_or_else(|| invalid("Node project transport requires a valid node_project_id."))?;
                Binding::Node {
                    node_host: host.to_owned(),
                    node_project_id: node_project_id.to_owned(),
                    lease_class: req.lease_class,
                }
            }
            _ => {
                return Err(invalid(
                    "Choose one of 'core', 'local', or 'node' for project_transport.",
                ));
            }
        };
        binding
            .save(&db, project.id, project.created_ms)
            .map_err(|_| invalid("Could not update project transport binding."))?;
        let mut payload = serde_json::to_value(&binding).map_err(storage)?;
        payload["project_id"] = json!(project.id);
        payload["name"] = json!(project.name);
        payload["machine"] = json!(project.machine);
        Ok(Json(payload).into_response())
    })())
}

/// An answer that ends a request early. Boxed: a response is large beside what the same calls return when all
/// is well.
type Refusal = Box<Response>;

fn refusal(status: StatusCode, kind: &str, error: &str) -> Refusal {
    Box::new((status, Json(json!({ "error": error, "kind": kind }))).into_response())
}

fn invalid(shape: &str) -> Refusal {
    refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid", shape)
}

fn storage<T>(_: T) -> Refusal {
    Box::new(StoreError.into_response())
}

fn core_trouble(failure: Failure) -> Refusal {
    Box::new(failure.into_response())
}

fn gone() -> Refusal {
    refusal(
        StatusCode::NOT_FOUND,
        "project_unknown",
        "This project no longer exists. Load the projects again.",
    )
}

fn name_taken(name: &str) -> Refusal {
    refusal(
        StatusCode::CONFLICT,
        "name_taken",
        &format!("There is already a project named {name}."),
    )
}

fn answered(result: Result<Response, Refusal>) -> Response {
    result.unwrap_or_else(|refusal| *refusal)
}

/// The state of every machine Core has, by name; `None` when Core could not be asked.
async fn machine_states(w: &Workspace) -> Option<HashMap<String, String>> {
    Some(
        w.core
            .machines()
            .await
            .ok()?
            .into_iter()
            .map(|machine| (machine.name, machine.state))
            .chain(std::iter::once((WORKSPACE_HOST.to_owned(), "connected".to_owned())))
            .collect(),
    )
}

fn views(projects: Vec<Project>, states: Option<&HashMap<String, String>>) -> Vec<View> {
    projects
        .into_iter()
        .map(|project| {
            let machine_state = match (&project.binding, states) {
                (Binding::Node { .. }, _) => "unknown".to_owned(),
                (Binding::Local, _) => "connected".to_owned(),
                (_, None) => "unknown".to_owned(),
                (_, Some(states)) => states
                    .get(&project.machine)
                    .cloned()
                    .unwrap_or_else(|| "missing".to_owned()),
            };
            View {
                reachable: machine_state == "connected",
                machine_state,
                project,
            }
        })
        .collect()
}

/// `projects` with their machines' states. Core is asked only when there is a project to say it for.
async fn shown(w: &Workspace, projects: Vec<Project>) -> Vec<View> {
    let states = if !projects.iter().any(|p| p.binding == Binding::Core) {
        Some(HashMap::new())
    } else {
        machine_states(w).await
    };
    views(projects, states.as_ref())
}

async fn listed(w: &Workspace) -> Result<Vec<View>, Refusal> {
    let projects = all(&*w.history.db().map_err(storage)?).map_err(storage)?;
    Ok(shown(w, projects).await)
}

async fn list(State(w): State<Workspace>) -> Response {
    answered(
        listed(&w)
            .await
            .map(|projects| Json(json!({ "projects": projects })).into_response()),
    )
}

/// Whether `folder` is a folder on `machine` now, by asking that machine.
async fn check_folder(w: &Workspace, machine: &str, folder: &str) -> Result<(), Refusal> {
    let unreachable = |why: &str| {
        refusal(
            StatusCode::CONFLICT,
            "machine_unreachable",
            &format!(
                "{machine} is not reachable now ({why}), so the folder could not be checked. Nothing was saved."
            ),
        )
    };
    if let Some(machine) = core_target(machine) {
        let machines = w.core.machines().await.map_err(core_trouble)?;
        let Some(found) = machines.iter().find(|known| known.name == machine) else {
            return Err(refusal(
                StatusCode::UNPROCESSABLE_ENTITY,
                "machine_unknown",
                &format!("Herdr has no machine named {machine}. Add the server first."),
            ));
        };
        if found.state != "connected" {
            return Err(unreachable(&found.state));
        }
    }
    let failed = |why: &str| {
        refusal(
            StatusCode::BAD_GATEWAY,
            "check_failed",
            &format!("{machine} could not say whether {folder} exists{why}. Nothing was saved."),
        )
    };
    let argv = ["test".to_owned(), "-d".to_owned(), folder.to_owned()];
    match w
        .core
        .run_on(core_target(machine), "/", Program::Argv(&argv), CHECK_SECONDS)
        .await
    {
        Ok(ran) if ran.code == Some(0) => Ok(()),
        Ok(ran) if ran.code == Some(1) && !ran.timed_out => Err(refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "folder_missing",
            &format!("There is no folder {folder} on {machine}. Nothing was saved."),
        )),
        Ok(_) => Err(failed("")),
        Err(Failure::Rejected(kind, message))
            if matches!(kind.as_str(), "unavailable" | "machine_unknown") =>
        {
            Err(unreachable(&message))
        }
        Err(Failure::Rejected(_, message)) => Err(failed(&format!(": {message}"))),
        Err(failure) => Err(core_trouble(failure)),
    }
}

fn checked(project: &Project, shape: &'static str) -> Result<(), Refusal> {
    for (fits, shape) in [
        (valid_name(&project.name), NAME_SHAPE),
        (valid_folder(&project.folder), FOLDER_SHAPE),
        (valid_note(&project.note), NOTE_SHAPE),
        (project.machine == WORKSPACE_HOST || core::valid_name(&project.machine), shape),
    ] {
        if !fits {
            return Err(invalid(shape));
        }
    }
    Ok(())
}

async fn add(State(w): State<Workspace>, body: Bytes) -> Response {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wanted {
        name: String,
        machine: String,
        folder: String,
        #[serde(default)]
        note: String,
        #[serde(default)]
        auto_approve_trusted_bots: bool,
    }
    let added = async {
        let wanted: Wanted = serde_json::from_slice(&body).map_err(|_| invalid(ADD_SHAPE))?;
        let project = Project {
            binding: Binding::Core,
            id: 0,
            name: wanted.name,
            machine: wanted.machine,
            folder: wanted.folder,
            note: wanted.note.trim().to_owned(),
            created_ms: now(),
            auto_approve_trusted_bots: wanted.auto_approve_trusted_bots,
        };
        checked(&project, ADD_SHAPE)?;
        check_folder(&w, &project.machine, &project.folder).await?;
        let saved = insert_project(&*w.history.db().map_err(storage)?, &project)
            .map_err(storage)?
            .ok_or_else(|| name_taken(&project.name))?;
        let project = shown(&w, vec![saved]).await.remove(0);
        Ok((StatusCode::CREATED, Json(json!({ "project": project }))).into_response())
    };
    answered(added.await)
}

fn insert_project(db: &Connection, project: &Project) -> rusqlite::Result<Option<Project>> {
    db.query_row(
        "WITH RECURSIVE candidate(id) AS (
           SELECT max(?6, coalesce((SELECT max(id) FROM projects),0),
                          coalesce((SELECT max(id) FROM retired_project_ids WHERE was_project=1),0))+1
           UNION ALL
           SELECT id+1 FROM candidate WHERE EXISTS (SELECT 1 FROM retired_project_ids reserved WHERE reserved.id=candidate.id)
         )
         INSERT INTO projects (id, name, machine, folder, note, created_ms, auto_approve_trusted_bots)
         SELECT id, ?1, ?2, ?3, ?4, ?5, ?7 FROM candidate
         WHERE NOT EXISTS (SELECT 1 FROM projects WHERE name=?1)
           AND NOT EXISTS (SELECT 1 FROM retired_project_ids reserved WHERE reserved.id=candidate.id)
         RETURNING id,name,machine,folder,note,created_ms,auto_approve_trusted_bots,'core',NULL,NULL,NULL",
        params![project.name, project.machine, project.folder, project.note, project.created_ms, LAST_LEGACY_PROJECT_ID, i64::from(project.auto_approve_trusted_bots)],
        read,
    )
    .optional()
}

async fn change(State(w): State<Workspace>, Path(id): Path<i64>, body: Bytes) -> Response {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wanted {
        name: Option<String>,
        machine: Option<String>,
        folder: Option<String>,
        note: Option<String>,
        auto_approve_trusted_bots: Option<bool>,
    }
    let changed = async {
        let wanted: Wanted = serde_json::from_slice(&body).map_err(|_| invalid(CHANGE_SHAPE))?;
        let before = one(&*w.history.db().map_err(storage)?, id)
            .map_err(storage)?
            .ok_or_else(gone)?;
        let after = Project {
            name: wanted.name.unwrap_or_else(|| before.name.clone()),
            machine: wanted.machine.unwrap_or_else(|| before.machine.clone()),
            folder: wanted.folder.unwrap_or_else(|| before.folder.clone()),
            note: wanted
                .note
                .map_or_else(|| before.note.clone(), |note| note.trim().to_owned()),
            auto_approve_trusted_bots: wanted
                .auto_approve_trusted_bots
                .unwrap_or(before.auto_approve_trusted_bots),
            ..before.clone()
        };
        checked(&after, CHANGE_SHAPE)?;
        // A new name or note needs no machine; a new place is checked like a new project's.
        if after.machine != before.machine || after.folder != before.folder {
            if before.binding != Binding::Core {
                return Err(invalid("Rebind opted-in projects through the operator configuration."));
            }
            check_folder(&w, &after.machine, &after.folder).await?;
        }
        {
            let db = w.history.db().map_err(storage)?;
            let saved = db
                .execute(
                    "UPDATE projects SET name=?2, machine=?3, folder=?4, note=?5, auto_approve_trusted_bots=?6 WHERE id=?1
                     AND NOT EXISTS (SELECT 1 FROM projects WHERE name=?2 AND id<>?1)",
                    params![id, after.name, after.machine, after.folder, after.note, i64::from(after.auto_approve_trusted_bots)],
                )
                .map_err(storage)?;
            if saved == 0 {
                // Either it was removed meanwhile, or another project has the name.
                one(&db, id).map_err(storage)?.ok_or_else(gone)?;
                return Err(name_taken(&after.name));
            }
        }
        let project = shown(&w, vec![after]).await.remove(0);
        Ok(Json(json!({ "project": project })).into_response())
    };
    answered(changed.await)
}

/// Removes a project from the registry and from every agent's list. Nothing on its machine is touched.
async fn remove(State(w): State<Workspace>, Path(id): Path<i64>) -> Response {
    let removed = async {
        let removed = w
            .history
            .db()
            .map_err(storage)?
            .execute("DELETE FROM projects WHERE id=?1", [id])
            .map_err(storage)?;
        if removed == 0 {
            return Err(gone());
        }
        w.history.note_vectors().invalidate_project(id);
        let projects = listed(&w).await?;
        Ok(Json(json!({ "removed": id, "projects": projects })).into_response())
    };
    answered(removed.await)
}

/// The launch key of a managed agent, and whether it is a helper.
async fn agent_key(w: &Workspace, id: &str, created: u64) -> Result<(String, bool), Refusal> {
    let core_id = w.bound_core(id, created).await.map_err(core_trouble)?;
    let key = crate::live_reply::launch_key(&w.history, &core_id, id, created)
        .map_err(storage)?
        .ok_or_else(|| core_trouble(Failure::Missing))?;
    let helper = is_helper(&*w.history.db().map_err(storage)?, &key).map_err(storage)?;
    Ok((key, helper))
}

async fn agent_view(w: &Workspace, key: &str, helper: bool) -> Result<Response, Refusal> {
    let projects = granted(&*w.history.db().map_err(storage)?, key).map_err(storage)?;
    Ok(Json(json!({
        "projects": shown(w, projects).await,
        // A helper's list is the list of the agent that started it, and is changed there.
        "inherited": helper,
    }))
    .into_response())
}

async fn agent_projects(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
) -> Response {
    let listed = async {
        let (key, helper) = agent_key(&w, &id, created).await?;
        agent_view(&w, &key, helper).await
    };
    answered(listed.await)
}

async fn set_agent_projects(
    State(w): State<Workspace>,
    Path((id, created)): Path<(String, u64)>,
    body: Bytes,
) -> Response {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wanted {
        projects: Vec<i64>,
    }
    let set = async {
        let wanted = serde_json::from_slice::<Wanted>(&body)
            .ok()
            .filter(|wanted| wanted.projects.len() <= MAX_GRANTS)
            .ok_or_else(|| invalid(GRANT_SHAPE))?;
        let (key, helper) = agent_key(&w, &id, created).await?;
        if helper {
            return Err(refusal(
                StatusCode::CONFLICT,
                "helper",
                "A helper uses the projects of the agent that started it. Change them there.",
            ));
        }
        if !grant(
            &mut *w.history.db().map_err(storage)?,
            &key,
            &wanted.projects,
        )
        .map_err(storage)?
        {
            return Err(refusal(
                StatusCode::UNPROCESSABLE_ENTITY,
                "project_unknown",
                UNKNOWN_PROJECT,
            ));
        }
        agent_view(&w, &key, false).await
    };
    answered(set.await)
}

// ---- For agents.

/// What `swarmhub-herdr project …` asks the workspace. A project is named as the registry names it.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "op", rename_all = "lowercase")]
pub(crate) enum Ask {
    List,
    Check { project: String },
    Run {
        project: String,
        /// One word is a line for the machine's shell; several are a program and its arguments.
        command: Vec<String>,
        seconds: Option<u64>,
    },
    Read {
        project: String,
        path: String,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    Write {
        project: String,
        path: String,
        text: String,
    },
    Edit {
        project: String,
        path: String,
        /// Pairs of the text that is there and the text that replaces it.
        edits: Vec<(String, String)>,
    },
}

/// The workspace's answer to an agent: what to print, and for a command its standard error and exit code.
#[derive(Default)]
pub(crate) struct Said {
    pub(crate) text: String,
    pub(crate) stderr: Option<String>,
    pub(crate) exit: Option<i32>,
}

impl Said {
    fn plain(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }
}

/// Why Core did not do what an agent asked on `machine`, in words for the agent.
fn explain(failure: Failure, machine: &str) -> String {
    match failure {
        Failure::Unreachable => "Herdr Core is not reachable. Nothing was run or changed.".into(),
        Failure::Missing => "This agent session is no longer available.".into(),
        Failure::Input(message) => message.into(),
        Failure::Rejected(kind, message) => match kind.as_str() {
            "machine_unknown" => format!(
                "The machine {machine} of this project is no longer added to Herdr. Nothing was run or changed. Tell the user."
            ),
            "unavailable" => format!(
                "{machine} is not reachable right now ({message}). Nothing was run or changed. Try again in a minute, and tell the user if it stays that way."
            ),
            "needs_update" => format!(
                "Herdr's helper on {machine} is too old for this ({message}). Nothing was run or changed. Tell the user to run `hc machine update {machine}` on the Herdr server."
            ),
            _ => message,
        },
        Failure::Protocol | Failure::Uncertain => format!(
            "Herdr Core did not confirm this. It may or may not have happened on {machine}: look before you repeat it."
        ),
    }
}

/// Keeps the start and the end of text that is longer than `limit` bytes.
fn clip(text: String, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut head = limit / 4;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - (limit - limit / 4);
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let cut = format!(
        "{}\n[… {} bytes left out here …]\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    );
    (cut, true)
}

/// Shrinks an answer until it fits the road back. It travels as JSON, where a byte that is not plain text can
/// take six times its room, so output full of such bytes is cut further.
fn fitted(mut said: Said) -> Said {
    const ROOM: usize = crate::helpers::REPLY_LIMIT - 8 * 1024;
    let room = |text: &str| serde_json::to_string(text).map_or(usize::MAX, |json| json.len());
    let mut limit = OUT_BYTES;
    while room(&said.text) + said.stderr.as_deref().map_or(0, room) > ROOM && limit > 512 {
        limit /= 2;
        said.text = clip(std::mem::take(&mut said.text), limit).0;
        said.stderr = said
            .stderr
            .take()
            .map(|err| clip(err, limit.min(ERR_BYTES)).0);
    }
    said
}

fn decoded(base64: &str) -> String {
    String::from_utf8_lossy(&STANDARD.decode(base64).unwrap_or_default()).into_owned()
}

fn list_text(projects: &[Project], states: Option<&HashMap<String, String>>) -> String {
    if projects.is_empty() {
        return NO_PROJECTS.into();
    }
    let mut text = String::from(
        "Your projects. Commands and file changes run at the location shown:\n",
    );
    for project in projects {
        let state = match &project.binding {
            Binding::Local => "local".to_owned(),
            Binding::Node { .. } => "use project check to verify".to_owned(),
            Binding::Core => match states.map(|states| states.get(&project.machine)) {
            None => "state unknown".to_owned(),
            Some(None) => "this machine is no longer added to Herdr; tell the user".to_owned(),
            Some(Some(state)) => match state.as_str() {
                "connected" => "connected",
                "connecting" => "connecting now; try again in a moment",
                "needs_login" => "not reachable now: it refuses the login; tell the user",
                "needs_update" => {
                    "not reachable now: Herdr's helper there needs an update; tell the user"
                }
                _ => "not reachable now",
            }
            .to_owned(),
            },
        };
        let location = match &project.binding {
            Binding::Node { node_host, node_project_id, .. } => {
                format!("node {node_host} · {node_project_id}")
            }
            _ => format!("{}, folder {}", project.host(), project.folder),
        };
        text.push_str(&format!("  {}  on {location}  ({state})\n", project.name));
        if !project.note.is_empty() {
            text.push_str(&format!("      {}\n", project.note.replace('\n', " ")));
        }
    }
    text.push_str(cli::HOW);
    text
}

/// Does what an agent's `project` command asks, for the agent with this launch key. `core_id` is the check that
/// the key belongs to a session of this workspace (`helpers::registered`).
pub(crate) async fn answer(
    w: &Workspace,
    core_id: Result<String, String>,
    key: &str,
    ask: Ask,
    caller: Option<&tokio::net::UnixStream>,
) -> Result<Said, String> {
    answer_whole(w, core_id, key, ask, caller).await.map(fitted)
}

async fn ordinary_project_account(w: &Workspace, machine: &str) -> Result<(), String> {
    let target = w.core.machines().await.map_err(|failure| explain(failure, machine))?
        .into_iter().find(|item| item.name.eq_ignore_ascii_case(machine))
        .ok_or("The project's Core machine is unavailable.")?.target;
    let authority = w.fleet_policy.as_ref().ok().and_then(Option::as_ref)
        .ok_or("The worker account separation could not be verified.")?;
    let protected = authority.with_worker_policy(|_, _, policy, _| {
        policy.workers.iter().any(|worker| worker.fixture_worker_target.as_deref()
            .is_some_and(|worker| worker.eq_ignore_ascii_case(&target)))
    }).map_err(|_| "The worker account separation could not be verified.")?;
    if protected {
        return Err("This Core machine uses a protected worker account.".into());
    }
    Ok(())
}

async fn answer_whole(
    w: &Workspace,
    core_id: Result<String, String>,
    key: &str,
    ask: Ask,
    caller: Option<&tokio::net::UnixStream>,
) -> Result<Said, String> {
    let workspace = core_id.map_err(|why| {
        if why == crate::helpers::UNREGISTERED {
            NOT_AN_AGENT.to_owned()
        } else {
            why
        }
    })?;
    const STORAGE: &str =
        "The workspace could not use its saved history. Nothing was run or changed.";
    let projects = w
        .history
        .db()
        .map_err(|_| STORAGE)
        .and_then(|db| granted(&db, key).map_err(|_| STORAGE))?;
    let find = |name: &str| {
        projects
            .iter()
            .find(|project| project.name == name)
            .ok_or_else(|| {
                let name: String = name.chars().take(40).collect();
                if projects.is_empty() {
                    format!("You have no project named {name:?}. {NO_PROJECTS}")
                } else {
                    let names: Vec<&str> = projects.iter().map(|p| p.name.as_str()).collect();
                    format!(
                        "You have no project named {name:?}. Yours: {}.",
                        names.join(", ")
                    )
                }
            })
    };
    if w.worker_core.is_some() {
        let project = match &ask {
            Ask::List => None,
            Ask::Check { project } | Ask::Run { project, .. } | Ask::Read { project, .. } | Ask::Write { project, .. }
            | Ask::Edit { project, .. } => Some(find(project)?),
        };
        if let Some(machine) = project.filter(|p| p.binding == Binding::Core).and_then(|p| core_target(&p.machine)) {
            ordinary_project_account(w, machine).await?;
        }
    }
    match ask {
        Ask::List => {
            let states = if !projects.iter().any(|p| p.binding == Binding::Core) {
                None
            } else {
                machine_states(w).await
            };
            Ok(Said::plain(list_text(&projects, states.as_ref())))
        }
        Ask::Check { project } => {
            let p = find(&project)?;
            let route = p.route(w, &workspace, key).await?;
            match route {
                Route::Core(_) => check_folder(w, &p.machine, &p.folder).await
                    .map_err(|_| "Core project folder check failed.")?,
                _ => route.check().await.map_err(|e| explain(e, p.host()))?,
            }
            Ok(Said::plain(format!("Checked {} on {}.", p.name, p.host())))
        }
        Ask::Run {
            project,
            command,
            seconds,
        } => {
            let project = find(&project)?;
            let size: usize = command.iter().map(String::len).sum();
            if command.is_empty()
                || command[0].trim().is_empty()
                || size > COMMAND_BYTES
                || command.iter().any(|word| word.contains('\0'))
            {
                return Err("Give a command of up to 32 KB after `--`.".into());
            }
            let seconds = seconds.unwrap_or(RUN_SECONDS).clamp(1, MAX_RUN_SECONDS);
            let program = match command.as_slice() {
                [line] if project.binding != Binding::Local => Program::Line(line),
                argv => Program::Argv(argv),
            };
            let route = project.route(w, &workspace, key).await?;
            let run = route.project_run(core_target(&project.machine), &project.folder, program, seconds);
            let result = if let (Route::Node(_), Some(socket)) = (&route, caller) {
                // One request per socket. Stop following a job if its CLI goes away.
                tokio::select! {
                    result = run => result,
                    _ = async {
                        loop {
                            if socket.readable().await.is_err() { break; }
                            match socket.try_read(&mut [0]) {
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                                _ => break,
                            }
                        }
                    } => return Err("Project caller disconnected.".into()),
                }
            } else {
                run.await
            };
            let ran = result.map_err(|failure| match failure {
                    Failure::Rejected(kind, message) if kind == "spawn_failed" => format!(
                        "The command could not be started in {} on {}: {message}",
                        project.folder, project.machine
                    ),
                    failure => explain(failure, &project.machine),
                })?;
            let (out, out_cut) = clip(decoded(&ran.stdout), OUT_BYTES);
            let (mut err, err_cut) = clip(decoded(&ran.stderr), ERR_BYTES);
            let exit = match (ran.timed_out, ran.code, ran.signal) {
                (true, _, _) => 124,
                (false, Some(code), _) => code,
                (false, None, signal) => 128 + signal.unwrap_or(9),
            };
            if !err.is_empty() && !err.ends_with('\n') {
                err.push('\n');
            }
            err.push_str(&format!(
                "[project {} on {}: exit {exit} after {:.1} s",
                project.name,
                project.host(),
                ran.ms as f64 / 1000.0
            ));
            if ran.timed_out {
                err.push_str(&format!(
                    "; stopped at the {seconds} second limit, which --timeout raises up to {MAX_RUN_SECONDS}"
                ));
            }
            if ran.truncated || out_cut || err_cut {
                err.push_str("; the output was longer than one answer carries and was cut");
            }
            err.push(']');
            Ok(Said {
                text: out,
                stderr: Some(err),
                exit: Some(exit),
            })
        }
        Ask::Read {
            project,
            path,
            offset,
            limit,
        } => {
            let project = find(&project)?;
            if !inside(&path) {
                return Err(cli::PATH_SHAPE.into());
            }
            let lines = limit.unwrap_or(READ_LINES).clamp(1, READ_LINES);
            let file = project.route(w, &workspace, key).await?
                .project_read(
                    core_target(&project.machine),
                    &project.folder,
                    &path,
                    offset.filter(|line| *line > 0),
                    Some(lines),
                )
                .await
                .map_err(|failure| explain(failure, &project.machine))?;
            let mut text = file.text;
            let mut last = file.last;
            if text.len() > READ_BYTES {
                // Whole lines only: the next read continues after the last one given.
                let mut end = READ_BYTES;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                let end = text[..end].rfind('\n').map_or(0, |at| at + 1);
                text.truncate(end);
                last = (file.first + text.lines().count()).saturating_sub(1);
                if text.is_empty() {
                    return Err(format!(
                        "Line {} of {path} is longer than one answer carries. Read it on the machine with `project run`, for example with cut or head -c.",
                        file.first
                    ));
                }
            }
            let note = if file.lines == 0 || last < file.first {
                format!(
                    "[{}:{path} has {} lines; none in this range]",
                    project.name, file.lines
                )
            } else if last < file.lines {
                format!(
                    "[{}:{path} lines {}–{last} of {}; continue with --offset {}]",
                    project.name,
                    file.first,
                    file.lines,
                    last + 1
                )
            } else {
                format!(
                    "[{}:{path} lines {}–{last} of {}]",
                    project.name, file.first, file.lines
                )
            };
            Ok(Said {
                text,
                stderr: Some(note),
                exit: None,
            })
        }
        Ask::Write {
            project,
            path,
            text,
        } => {
            let project = find(&project)?;
            if !inside(&path) {
                return Err(cli::PATH_SHAPE.into());
            }
            if text.len() > WRITE_BYTES {
                return Err(cli::WRITE_SHAPE.into());
            }
            let written = project.route(w, &workspace, key).await?
                .project_write(core_target(&project.machine), &project.folder, &path, &text)
                .await
                .map_err(|failure| explain(failure, &project.machine))?;
            Ok(Said::plain(format!(
                "Wrote {} bytes to {} on {}.",
                written.bytes, written.path, project.host()
            )))
        }
        Ask::Edit {
            project,
            path,
            edits,
        } => {
            let project = find(&project)?;
            if !inside(&path) {
                return Err(cli::PATH_SHAPE.into());
            }
            if edits.is_empty()
                || edits.len() > MAX_EDITS
                || edits.iter().any(|(old, _)| old.is_empty())
            {
                return Err(format!(
                    "Give 1 to {MAX_EDITS} pairs of --old TEXT and --new TEXT; an old text cannot be empty."
                ));
            }
            let written = project.route(w, &workspace, key).await?
                .project_edit(core_target(&project.machine), &project.folder, &path, &edits)
                .await
                .map_err(|failure| explain(failure, &project.machine))?;
            Ok(Said::plain(format!(
                "Edited {} on {}: {} replaced, {} bytes now.",
                written.path,
                project.host(),
                if edits.len() == 1 {
                    "1 text".to_owned()
                } else {
                    format!("{} texts", edits.len())
                },
                written.bytes
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal() -> (tempfile::TempDir, History) {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        (scratch, history)
    }

    fn project(db: &Connection, name: &str, machine: &str) -> i64 {
        db.query_row(
            "INSERT INTO projects (id, name, machine, folder, note, created_ms)
             VALUES (
                 max(
                     coalesce((SELECT max(id) FROM projects), 0),
                     coalesce((SELECT max(id) FROM retired_project_ids), 0)
                 ) + 1,
                 ?1, ?2, '/srv/' || ?1, '', 1
             )
             RETURNING id",
            params![name, machine],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn launch(history: &History, name: &str) -> (i64, String) {
        history
            .start_launch("core", name, "Start", None, "{}", "")
            .unwrap()
            .unwrap()
    }

    #[test]
    fn names_folders_notes_and_paths_are_checked() {
        for name in ["shop", "api-2", "a.b_c", "9lives"] {
            assert!(valid_name(name), "{name}");
        }
        for name in [
            "",
            "-shop",
            ".shop",
            "Shop",
            "my shop",
            "a/b",
            &"a".repeat(33),
        ] {
            assert!(!valid_name(name), "{name}");
        }
        for folder in ["/", "/srv/shop", "/home/me/my project", "/srv/shop/"] {
            assert!(valid_folder(folder), "{folder}");
        }
        for folder in [
            "",
            "srv/shop",
            "~/shop",
            "/srv/../etc",
            "/srv/shop\n",
            &format!("/{}", "a".repeat(1024)),
        ] {
            assert!(!valid_folder(folder), "{folder}");
        }
        assert!(valid_note("") && valid_note("Staging only.\nAsk before a deploy."));
        assert!(!valid_note("tab\there") && !valid_note(&"x".repeat(NOTE_CHARS + 1)));
        for path in ["a", "src/main.rs", "a b/c", ".env", "a/..b"] {
            assert!(inside(path), "{path}");
        }
        for path in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "~/x",
            "a\0b",
            &"a".repeat(1025),
        ] {
            assert!(!inside(path), "{path}");
        }
    }

    #[test]
    fn an_agent_has_the_projects_it_was_given_and_a_helper_those_of_its_parent() {
        let (_scratch, history) = journal();
        let (_, agent) = launch(&history, "agent");
        let (_, other) = launch(&history, "other");
        let (helper_row, helper) = launch(&history, "helper");
        let mut db = history.db().unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
             VALUES (?1, ?2, 'easy-1', 'easy', 't', 'm')",
            params![helper_row, agent],
        )
        .unwrap();
        let shop = project(&db, "shop", "box");
        let api = project(&db, "api", "box");
        let names = |db: &Connection, key: &str| -> Vec<String> {
            granted(db, key)
                .unwrap()
                .into_iter()
                .map(|project| project.name)
                .collect()
        };
        assert!(names(&db, &agent).is_empty());
        assert!(grant(&mut db, &agent, &[shop, api, shop]).unwrap());
        assert_eq!(names(&db, &agent), ["api", "shop"]);
        assert_eq!(names(&db, &helper), ["api", "shop"]);
        assert!(names(&db, &other).is_empty());
        assert!(is_helper(&db, &helper).unwrap() && !is_helper(&db, &agent).unwrap());

        // A new list replaces the old one, and an unknown project changes nothing.
        assert!(grant(&mut db, &agent, &[api]).unwrap());
        assert_eq!(names(&db, &agent), ["api"]);
        assert!(!grant(&mut db, &agent, &[shop, 999]).unwrap());
        assert_eq!(names(&db, &agent), ["api"]);

        // Removing a project takes it from every agent's list.
        db.execute("DELETE FROM projects WHERE id=?1", [api])
            .unwrap();
        assert!(names(&db, &agent).is_empty() && names(&db, &helper).is_empty());
        assert!(grant(&mut db, &agent, &[]).unwrap());
        drop(db);
        assert_eq!(
            names_by_machine(&history).unwrap(),
            HashMap::from([("box".to_owned(), vec!["shop".to_owned()])])
        );
        // A project on the workspace's own host is not reached through a machine of Core.
        project(&history.db().unwrap(), "here", WORKSPACE_HOST);
        assert_eq!(
            names_by_core_machine(&history).unwrap(),
            HashMap::from([("box".to_owned(), vec!["shop".to_owned()])])
        );
    }

    #[test]
    fn a_launch_names_only_projects_that_exist() {
        let (_scratch, history) = journal();
        let shop = project(&history.db().unwrap(), "shop", "box");
        let found = wanted(&history, &[shop]).unwrap().unwrap();
        assert_eq!(found[0].name, "shop");
        assert!(wanted(&history, &[]).unwrap().unwrap().is_empty());
        assert!(wanted(&history, &[shop, 77]).unwrap().is_none());
        assert!(
            wanted(&history, &vec![shop; MAX_GRANTS + 1])
                .unwrap()
                .is_none()
        );
        assert_eq!(launch_hint(&[]), None);
        let hint = launch_hint(&found).unwrap();
        assert!(hint.contains("shop (on box)") && hint.contains("swarmhub-herdr project list"));
        assert!(core::validate_task(&hint).is_ok());
    }

    #[test]
    fn migration_keeps_current_grants_and_retires_stale_ids() {
        let db = Connection::open_in_memory().unwrap();
        let migrations = crate::history::migrations();
        let before_project_identities = migrations
            .iter()
            .position(|script| crate::history::declared_version(script) == Some(118))
            .unwrap();
        for script in &migrations[..before_project_identities] {
            db.execute_batch(script).unwrap();
        }
        db.pragma_update(None, "foreign_keys", false).unwrap();
        db.execute_batch(
            "INSERT INTO projects(id,name,machine,folder,created_ms)
             VALUES(2,'Keep','local','/keep',10),(3,'Reused','local','/reused',90);
             INSERT INTO bots(id,name,agent_name,projects,created_ms,updated_ms)
             VALUES('old','Old','old','[2,3,7,4294967296,9223372036854775807]',10,50),
                   ('current','Current','current','[3,2]',10,100);
             INSERT INTO journal(core_id, agent, kind, state, text, at_ms, launch_key)
             VALUES('core','old','task','sent','',10,'key');
             INSERT INTO agent_projects VALUES('key',2),('key',8);",
        )
        .unwrap();
        db.pragma_update(None, "foreign_keys", true).unwrap();
        crate::history::migrate(&db, None).unwrap();
        let registration = |id| {
            db.query_row("SELECT projects FROM bots WHERE id=?1", [id], |r| r.get::<_, String>(0))
                .unwrap()
        };
        assert_eq!(registration("old"), "[2]");
        assert_eq!(registration("current"), "[3,2]");
        assert!(can_use(&db, "key", 2).unwrap());
        for id in [7, 8, 4294967296, i64::MAX] {
            assert!(db.execute(
                "INSERT INTO projects(id,name,machine,folder,created_ms) VALUES(?1,'Alias','local','/alias',110)",
                [id],
            ).is_err());
        }
        let next = Project { binding: Binding::Core, id: 0, name: "New".into(), machine: "local".into(),
            folder: "/new".into(), note: String::new(), created_ms: 110, auto_approve_trusted_bots: false };
        assert_eq!(insert_project(&db, &next).unwrap().unwrap().id, 4294967297);
        assert!(db.prepare("PRAGMA foreign_key_check").unwrap().exists([]).is_ok_and(|found| !found));
    }

    #[test]
    fn a_recreated_project_needs_a_new_grant_even_with_the_same_name() {
        let (_scratch, history) = journal();
        let (_, agent) = launch(&history, "agent");
        let (old, prepared) = {
            let db = history.db().unwrap();
            let id = project(&db, "shop", "box");
            let original = one(&db, id).unwrap().unwrap();
            (id, original)
        };
        assert!(grant_prepared_launch(&history, &agent, std::slice::from_ref(&prepared)).unwrap());
        let new = {
            let db = history.db().unwrap();
            db.execute_batch(&format!(
                "INSERT INTO bots(id,name,agent_name,projects,created_ms,updated_ms)
                 VALUES('old','Old','agent','[{old}]',1,1);
                 DELETE FROM projects WHERE id={old};"
            ))
            .unwrap();
            assert!(crate::bots::one(&db, "old").unwrap().unwrap().projects.is_empty());
            insert_project(&db, &prepared).unwrap().unwrap().id
        };
        assert!(new > LAST_LEGACY_PROJECT_ID);
        assert!(!grant_prepared_launch(&history, &agent, &[prepared]).unwrap());
        assert!(!grant_launch(&history, &agent, &[old]).unwrap());
        let db = history.db().unwrap();
        assert!(!can_use(&db, &agent, new).unwrap());
        let stale = crate::bots::Registration {
            id: "old".into(),
            projects: Some(vec![old]),
            ..Default::default()
        };
        assert!(crate::bots::register(&db, &stale, 2).unwrap().is_err());
    }

    #[tokio::test]
    async fn granted_projects_use_only_the_configured_transport() {
        let (scratch, history) = journal();
        let (_, key) = launch(&history, "agent");
        let socket = scratch.path().join("core");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let root = scratch.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let id = {
            let mut db = history.db().unwrap();
            let id = project(&db, "shop", WORKSPACE_HOST);
            db.execute("UPDATE projects SET folder=?1 WHERE id=?2",
                params![root.canonicalize().unwrap().to_str().unwrap(), id]).unwrap();
            assert!(grant(&mut db, &key, &[id]).unwrap());
            Binding::Local.save(&db, id, 1).unwrap();
            id
        };
        let w = crate::steer_turn_tests::test_workspace(socket, history);
        let write = |text: &str| Ask::Write {
            project: "shop".into(), path: "file".into(), text: text.into(),
        };
        answer(&w, Ok("core".into()), &key, write("local"), None).await.unwrap();
        Binding::Node {
            node_host: "missing".into(), node_project_id: "p".into(), lease_class: None,
        }.save(&*w.history.db().unwrap(), id, 1).unwrap();
        let result = answer(&w, Ok("core".into()), &key, write("denied"), None).await;
        assert!(matches!(result, Err(e) if e.contains("not enrolled")));
        assert_eq!(std::fs::read(root.join("file")).unwrap(), b"local");
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept()).await.is_err());
    }

    #[tokio::test]
    async fn local_project_transport_end_to_end_parity_without_core_calls() {
        let (scratch, history) = journal();
        let (_, key) = launch(&history, "agent");
        let socket = scratch.path().join("core.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let root = scratch.path().join("local-repo");
        std::fs::create_dir(&root).unwrap();
        let root_canon = root.canonicalize().unwrap();
        let id = {
            let mut db = history.db().unwrap();
            let id = project(&db, "localrepo", WORKSPACE_HOST);
            db.execute(
                "UPDATE projects SET folder=?1 WHERE id=?2",
                params![root_canon.to_str().unwrap(), id],
            )
            .unwrap();
            assert!(grant(&mut db, &key, &[id]).unwrap());
            Binding::Local.save(&db, id, 1).unwrap();
            id
        };
        let w = crate::steer_turn_tests::test_workspace(socket, history);

        // 1. Project list & view report local/connected with zero Core calls.
        let listed = answer(&w, Ok("core".into()), &key, Ask::List, None)
            .await
            .unwrap();
        assert!(listed.text.contains("localrepo"));
        assert!(listed.text.contains("(local)"));
        let api_views = listed_views_for_test(&w).await;
        assert_eq!(api_views[0].project.id, id);
        assert_eq!(api_views[0].machine_state, "connected");
        assert!(api_views[0].reachable);

        // 2. Inspect (check / write / read / edit) via Local ProjectTransport.
        let checked = answer(
            &w,
            Ok("core".into()),
            &key,
            Ask::Check {
                project: "localrepo".into(),
            },
            None,
        )
        .await
        .unwrap();
        assert!(checked.text.contains("Checked localrepo"));

        answer(
            &w,
            Ok("core".into()),
            &key,
            Ask::Write {
                project: "localrepo".into(),
                path: "hello.txt".into(),
                text: "line1\nline2\n".into(),
            },
            None,
        )
        .await
        .unwrap();
        let read = answer(
            &w,
            Ok("core".into()),
            &key,
            Ask::Read {
                project: "localrepo".into(),
                path: "hello.txt".into(),
                offset: Some(1),
                limit: Some(10),
            },
            None,
        )
        .await
        .unwrap();
        assert!(read.text.contains("line1\nline2\n"));

        answer(
            &w,
            Ok("core".into()),
            &key,
            Ask::Edit {
                project: "localrepo".into(),
                path: "hello.txt".into(),
                edits: vec![("line2".into(), "line2-edited".into())],
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root_canon.join("hello.txt")).unwrap(),
            "line1\nline2-edited\n"
        );

        // 3. Command execution via Local ProjectTransport (no Core calls!).
        // On Linux with bwrap, commands execute inside the isolated namespace;
        // on non-Linux hosts (e.g. macOS), Local fails closed rather than running unsandboxed.
        if cfg!(target_os = "linux") && std::path::Path::new("/usr/bin/bwrap").is_file() {
            let ran = answer(
                &w,
                Ok("core".into()),
                &key,
                Ask::Run {
                    project: "localrepo".into(),
                    command: vec!["/bin/cat".into(), "hello.txt".into()],
                    seconds: Some(10),
                },
                None,
            )
            .await
            .unwrap();
            assert_eq!(ran.exit, Some(0));
            assert_eq!(ran.text, "line1\nline2-edited\n");

            // Raw shell interpreter is rejected on Local transport.
            let shell_denied = answer(
                &w,
                Ok("core".into()),
                &key,
                Ask::Run {
                    project: "localrepo".into(),
                    command: vec!["/bin/sh".into(), "-c".into(), "echo nope".into()],
                    seconds: Some(5),
                },
                None,
            )
            .await;
            assert!(shell_denied.is_err());

            // 4. Detached-job parity on Local (complete + cancel with zero zombies).
            let state_dir = w.history.file().parent().unwrap();
            let local = Local::pin(root_canon.to_str().unwrap(), state_dir).unwrap();
            let job = local
                .spawn_detached(
                    Program::Argv(&["/bin/cat".into(), "hello.txt".into()]),
                    10,
                )
                .unwrap();
            let (st, out) = job.wait().await.unwrap();
            assert_eq!(st, "exited");
            assert_eq!(out.code, Some(0));
            assert_eq!(
                STANDARD.decode(&out.stdout).unwrap(),
                b"line1\nline2-edited\n"
            );

            let sleeper = local
                .spawn_detached(
                    Program::Argv(&["/bin/sleep".into(), "30".into()]),
                    30,
                )
                .unwrap();
            let sleeper_pid = sleeper.pid;
            assert_eq!(sleeper.status(), "running");
            sleeper.cancel();
            let (st, _out) = sleeper.wait().await.unwrap();
            assert_eq!(st, "cancelled");
            // Verify process is reaped (zero zombies).
            assert_eq!(unsafe { libc::kill(sleeper_pid as libc::pid_t, 0) }, -1);
        } else {
            let denied = answer(
                &w,
                Ok("core".into()),
                &key,
                Ask::Run {
                    project: "localrepo".into(),
                    command: vec!["/bin/cat".into(), "hello.txt".into()],
                    seconds: Some(10),
                },
                None,
            )
            .await;
            assert!(
                denied.is_err(),
                "Local command execution must fail closed when Linux bwrap isolation is unavailable"
            );
            let state_dir = w.history.file().parent().unwrap();
            let local = Local::pin(root_canon.to_str().unwrap(), state_dir).unwrap();
            let det_err = local
                .spawn_detached(
                    Program::Argv(&["/bin/cat".into(), "hello.txt".into()]),
                    10,
                )
                .err()
                .expect("spawn_detached must fail closed without Linux isolation");
            assert!(det_err.to_string().contains("local isolation unavailable"));
        }

        // 5. Verify ZERO connections ever touched the Core Unix socket!
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "Local ProjectTransport must never connect to Core"
        );
    }

    async fn listed_views_for_test(w: &Workspace) -> Vec<View> {
        listed(w).await.unwrap()
    }

    #[test]
    fn projects_default_to_core_and_bind_only_to_the_saved_identity() {
        let (_scratch, history) = journal();
        let db = history.db().unwrap();
        let id = project(&db, "shop", "box");
        let load = || one(&db, id).unwrap().unwrap();
        assert_eq!(load().binding, Binding::Core);
        assert!(Binding::Local.save(&db, id, 1).is_err());
        let node = Binding::Node {
            node_host: "builder".into(),
            node_project_id: "p".into(),
            lease_class: Some("heavy_build".into()),
        };
        assert!(node.save(&db, id, 2).is_err());
        node.save(&db, id, 1).unwrap();
        assert_eq!(load().binding, node);
        let view = json!(views(vec![load()], None));
        assert_eq!(view[0]["project_transport"], "node");
        assert_eq!(view[0]["node_host"], "builder");
        assert_eq!(view[0]["node_project_id"], "p");
        assert!(view[0].get("lease_class").is_none());
        let local = project(&db, "new", WORKSPACE_HOST);
        db.execute("DELETE FROM projects WHERE id=?1", [id]).unwrap();
        assert_eq!(db.query_row("SELECT count(*) FROM project_transports", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        Binding::Local.save(&db, local, 1).unwrap();
        assert_eq!(one(&db, local).unwrap().unwrap().binding, Binding::Local);
    }

    #[test]
    fn projects_list_shows_pinned_node_project_instead_of_core_folder() {
        let (_scratch, history) = journal();
        let db = history.db().unwrap();
        let id = project(&db, "shop", "legacy");
        Binding::Node {
            node_host: "builder".into(),
            node_project_id: "storefront".into(),
            lease_class: None,
        }.save(&db, id, 1).unwrap();
        let text = list_text(&all(&db).unwrap(), None);
        assert!(text.contains("shop  on node builder · storefront"));
        assert!(!text.contains("/srv/shop"));
    }

    #[test]
    fn views_say_how_each_projects_machine_is() {
        let (_scratch, history) = journal();
        let db = history.db().unwrap();
        project(&db, "shop", "box");
        project(&db, "api", "gone");
        project(&db, "docs", "down");
        let states = HashMap::from([
            ("box".to_owned(), "connected".to_owned()),
            ("down".to_owned(), "needs_login".to_owned()),
        ]);
        let shown = serde_json::to_value(views(all(&db).unwrap(), Some(&states))).unwrap();
        let state = |at: usize| {
            (
                shown[at]["name"].as_str().unwrap().to_owned(),
                shown[at]["machine_state"].as_str().unwrap().to_owned(),
                shown[at]["reachable"].as_bool().unwrap(),
            )
        };
        assert_eq!(state(0), ("api".into(), "missing".into(), false));
        assert_eq!(state(1), ("docs".into(), "needs_login".into(), false));
        assert_eq!(state(2), ("shop".into(), "connected".into(), true));
        assert_eq!(shown[2]["folder"], "/srv/shop");
        let unknown = serde_json::to_value(views(all(&db).unwrap(), None)).unwrap();
        assert_eq!(unknown[2]["machine_state"], "unknown");

        let text = list_text(&all(&db).unwrap(), Some(&states));
        assert!(text.contains("shop  on box, folder /srv/shop  (connected)"));
        assert!(text.contains("api  on gone") && text.contains("no longer added"));
        assert!(
            text.contains(
                "docs  on down, folder /srv/docs  (not reachable now: it refuses the login"
            )
        );
        assert_eq!(list_text(&[], None), NO_PROJECTS);
    }

    #[test]
    fn long_output_keeps_its_start_and_its_end() {
        assert_eq!(clip("short".into(), 10), ("short".into(), false));
        let long = format!("{}{}", "a".repeat(600), "ż".repeat(600));
        let (cut, was_cut) = clip(long.clone(), 400);
        assert!(was_cut && cut.starts_with(&"a".repeat(100)) && cut.ends_with(&"ż".repeat(100)));
        assert!(cut.contains("bytes left out here") && cut.len() < 500);
        assert_eq!(decoded("aGk="), "hi");
        assert_eq!(decoded("not base64"), "");

        // Bytes that JSON writes as six characters each: the answer is cut until it fits the road back.
        let said = fitted(Said {
            text: "\u{1}".repeat(OUT_BYTES),
            stderr: Some("\u{1}".repeat(ERR_BYTES)),
            exit: Some(0),
        });
        let sent = serde_json::to_string(&(&said.text, &said.stderr)).unwrap();
        assert!(sent.len() < crate::helpers::REPLY_LIMIT && said.text.len() >= OUT_BYTES / 8);
        assert!(said.text.contains("bytes left out here") && said.exit == Some(0));
        let plain = fitted(Said::plain("a".repeat(OUT_BYTES)));
        assert_eq!(plain.text.len(), OUT_BYTES);
    }

    #[test]
    fn an_ask_has_no_place_for_a_host_or_a_folder() {
        let run: Ask = serde_json::from_str(
            r#"{"op":"run","project":"shop","command":["make","test"],"seconds":null}"#,
        )
        .unwrap();
        assert!(matches!(run, Ask::Run { .. }));
        for refused in [
            r#"{"op":"run","project":"shop","command":["ls"],"seconds":null,"machine":"box"}"#,
            r#"{"op":"run","project":"shop","command":["ls"],"seconds":null,"cwd":"/"}"#,
            r#"{"op":"read","project":"shop","path":"a","offset":null,"limit":null,"on":"box"}"#,
            r#"{"op":"connect","project":"shop"}"#,
        ] {
            assert!(serde_json::from_str::<Ask>(refused).is_err(), "{refused}");
        }
        // Wrapped as the helper socket carries it.
        let line = serde_json::to_string(&crate::helpers::Action::Project(Ask::List)).unwrap();
        assert_eq!(line, r#"{"do":"project","op":"list"}"#);
        let back: crate::helpers::Action = serde_json::from_str(
            r#"{"do":"project","op":"edit","project":"shop","path":"a","edits":[["x","y"]]}"#,
        )
        .unwrap();
        assert_eq!(
            back,
            crate::helpers::Action::Project(Ask::Edit {
                project: "shop".into(),
                path: "a".into(),
                edits: vec![("x".into(), "y".into())],
            })
        );
    }
}
