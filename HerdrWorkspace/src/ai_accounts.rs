//! Workspace-owned AI accounts and their Core template projections.
use crate::{Workspace, core::Failure, history, service};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path as FilePath, PathBuf},
};

pub(crate) static MUTATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Supplier {
    program: &'static str,
    name: &'static str,
    stock_template: &'static str,
    agent: crate::runtimes::ModelAgent,
    provider: &'static str,
    template_home: &'static str,
    signed_in: fn(&FilePath) -> bool,
    config: &'static str,
    config_name: &'static str,
    home_variables: &'static [&'static str],
    cleared_variables: &'static [&'static str],
}

const CODEX: Supplier = Supplier {
    program: "codex",
    name: "Codex",
    stock_template: "swarmhub-codex",
    agent: crate::runtimes::ModelAgent::Codex,
    provider: "OpenAI",
    template_home: "SWARMHUB_MANAGED_CODEX_HOME",
    signed_in: |dir| crate::codex_agent::has_codex_auth(&dir.join("auth.json")),
    config: "cli_auth_credentials_store = \"file\"\n",
    config_name: "config.toml",
    home_variables: &["CODEX_HOME", "CODEX_SQLITE_HOME"],
    cleared_variables: &["OPENAI_API_KEY", "CODEX_API_KEY"],
};

const SUPPLIERS: &[&Supplier] = &[&CODEX];

fn supplier(program: &str) -> Option<&'static Supplier> {
    SUPPLIERS
        .iter()
        .copied()
        .find(|item| item.program == program)
}

fn parse_template(template: &str) -> Option<(&'static Supplier, &str)> {
    let (program, id) = template.strip_prefix("swarmhub-")?.rsplit_once('-')?;
    if id.len() != 12
        || !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some((supplier(program)?, id))
}

pub(crate) fn managed_id(template: &str) -> Option<&str> {
    parse_template(template).map(|(_, id)| id)
}

pub(crate) fn stock_template(template: &str) -> Option<&'static str> {
    parse_template(template).map(|(supplier, _)| supplier.stock_template)
}

pub(crate) fn model_agent(template: &str) -> Option<crate::runtimes::ModelAgent> {
    parse_template(template).map(|(supplier, _)| supplier.agent)
}

/// Core versions without a template environment map still execute literal assignment prefixes.
/// Decode the path before Codex or a Tokio runtime starts, including when Core was invoked directly.
pub(crate) fn apply_template_home() -> io::Result<()> {
    use std::os::unix::ffi::OsStringExt;
    let Some(encoded) = std::env::var_os(CODEX.template_home) else {
        return Ok(());
    };
    let invalid = || io::Error::other("The managed Codex credential directory is unavailable.");
    let dir = URL_SAFE_NO_PAD
        .decode(encoded.as_encoded_bytes())
        .map_err(|_| invalid())?;
    let dir = PathBuf::from(std::ffi::OsString::from_vec(dir));
    if !dir.is_absolute() || !dir.join(CODEX.config_name).is_file() {
        return Err(invalid());
    }
    // Called only by the single-threaded CLI entry point before any worker pool starts.
    for (name, value) in CODEX.environment(&dir) {
        unsafe { std::env::set_var(name, value) };
    }
    Ok(())
}

pub(crate) fn credential_dir(journal: &FilePath, template: &str) -> Option<PathBuf> {
    Some(
        journal
            .with_file_name("ai-accounts")
            .join(managed_id(template)?),
    )
}

pub(crate) fn environment(
    template: &str,
    dir: &FilePath,
) -> impl Iterator<Item = (&'static str, String)> + use<> {
    parse_template(template)
        .map(|(supplier, _)| supplier.environment(dir))
        .into_iter()
        .flatten()
}

impl Supplier {
    fn environment(&self, dir: &FilePath) -> impl Iterator<Item = (&'static str, String)> + use<> {
        let path = dir.to_string_lossy().into_owned();
        let homes = self.home_variables;
        let cleared = self.cleared_variables;
        homes
            .iter()
            .map(move |&key| (key, path.clone()))
            .chain(cleared.iter().map(|&key| (key, String::new())))
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Account {
    pub id: String,
    program: String,
    label: String,
    pub template_name: String,
    #[serde(skip)]
    pub cred_dir: PathBuf,
    created_ms: i64,
    sign_in_status: &'static str,
}

fn signed_in(program: &str, dir: &FilePath) -> &'static str {
    if supplier(program).is_some_and(|supplier| (supplier.signed_in)(dir)) {
        "signed_in"
    } else {
        "signed_out"
    }
}

fn accounts(db: &Connection, program: &str) -> rusqlite::Result<Vec<Account>> {
    let mut query = db.prepare("SELECT id,program,label,template_name,cred_dir,created_ms FROM ai_accounts WHERE program=?1 ORDER BY created_ms,id")?;
    query
        .query_map([program], |row| {
            let cred_dir = PathBuf::from(row.get::<_, String>(4)?);
            Ok(Account {
                id: row.get(0)?,
                program: row.get(1)?,
                label: row.get(2)?,
                template_name: row.get(3)?,
                sign_in_status: signed_in(program, &cred_dir),
                cred_dir,
                created_ms: row.get(5)?,
            })
        })?
        .collect()
}

pub(crate) fn template_registered(db: &Connection, template: &str) -> rusqlite::Result<bool> {
    if managed_id(template).is_none() {
        return Ok(true);
    }
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM ai_accounts WHERE template_name=?1)",
        [template],
        |row| row.get(0),
    )
}

pub(crate) fn codex_accounts(journal: &FilePath) -> rusqlite::Result<Vec<Account>> {
    accounts(&history::connection(journal)?, CODEX.program)
}

pub(crate) fn add_inventory(journal: &FilePath, inventory: &mut Value) -> rusqlite::Result<()> {
    let db = history::connection(journal)?;
    if let Some(programs) = inventory["programs"].as_array_mut() {
        for program in programs {
            let id = program["id"].as_str().unwrap_or_default();
            let supports = supplier(id).is_some();
            let rows = accounts(&db, id)?;
            program["supports_multiple_accounts"] = json!(supports);
            program["accounts"] = json!(rows);
        }
    }
    Ok(())
}

#[derive(Debug)]
struct Error(StatusCode, String, Vec<String>);

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1, "references": self.2}))).into_response()
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        failed(error)
    }
}
impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        failed(error)
    }
}
impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        failed(error)
    }
}
impl From<Failure> for Error {
    fn from(error: Failure) -> Self {
        let (status, body) = error.http_body();
        Self(
            status,
            body["error"]
                .as_str()
                .unwrap_or("Core could not check this account.")
                .to_owned(),
            vec![],
        )
    }
}

fn failed(error: impl std::fmt::Display) -> Error {
    eprintln!("Managed AI account: {error}");
    Error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The workspace could not save or read AI accounts.".into(),
        vec![],
    )
}

fn input(message: &str) -> Error {
    Error(StatusCode::BAD_REQUEST, message.into(), vec![])
}

#[derive(Deserialize)]
struct Label {
    label: String,
}

impl Label {
    fn checked(self) -> Result<String, Error> {
        let label = self.label.trim();
        if label.is_empty() || label.chars().count() > 64 || label.chars().any(char::is_control) {
            return Err(input("Enter an account label of 1–64 characters."));
        }
        Ok(label.into())
    }
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/ais/{program}/accounts", get(list).post(create))
        .route(
            "/api/ais/{program}/accounts/{id}",
            patch(rename).delete(remove),
        )
}

async fn list(
    State(w): State<Workspace>,
    Path(program): Path<String>,
) -> Result<Json<Value>, Error> {
    let rows = accounts(&history::connection(w.history.file())?, &program)?;
    Ok(Json(
        json!({"supports_multiple_accounts": supplier(&program).is_some(), "accounts": rows}),
    ))
}

struct Projection {
    template: PathBuf,
    catalog: PathBuf,
    old_template: Option<String>,
    old_catalog: Option<String>,
    restore: bool,
}

impl Projection {
    fn new(templates: &FilePath, journal: &FilePath, name: &str) -> io::Result<Self> {
        let template = templates.join(format!("{name}.md"));
        let catalog = journal.with_file_name("runtime-catalog.json");
        let read = |file: &FilePath| match fs::read_to_string(file) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
        Ok(Self {
            old_template: read(&template)?,
            old_catalog: read(&catalog)?,
            template,
            catalog,
            restore: false,
        })
    }

    fn write(
        &mut self,
        exe: &FilePath,
        supplier: &Supplier,
        account: &Account,
    ) -> Result<(), Error> {
        service::private_folder(self.template.parent().unwrap())?;
        let display = format!("{} ({})", supplier.name, account.label);
        let mut text = service::managed_template_text(supplier.program, exe)
            .ok_or_else(|| input("This supplier has no Core template."))?;
        let marker = URL_SAFE_NO_PAD.encode(account.cred_dir.as_os_str().as_encoded_bytes());
        text = text.replacen(
            "command: ",
            &format!("command: {}={marker} ", supplier.template_home),
            1,
        );
        text.truncate(text.len() - 4);
        text.push_str(&format!(
            "label: {}\nenv:\n",
            serde_json::to_string(&display)?
        ));
        for (key, value) in supplier.environment(&account.cred_dir) {
            text.push_str(&format!("  {key}: {}\n", serde_json::to_string(&value)?));
        }
        text.push_str("---\n");
        self.update_catalog(account, Some((supplier, display)))?;
        service::write_private(&self.template, &text, 0o600)?;
        Ok(())
    }

    fn update_catalog(
        &mut self,
        account: &Account,
        display: Option<(&Supplier, String)>,
    ) -> Result<(), Error> {
        self.restore = true;
        if self.old_catalog.is_none() {
            service::install_catalog(&self.catalog, &[])?;
        }
        let mut catalog: Value = serde_json::from_str(&fs::read_to_string(&self.catalog)?)?;
        let entries = catalog
            .as_object_mut()
            .ok_or_else(|| input("The runtime catalog must contain an object."))?;
        if let Some((supplier, display)) = display {
            let entry = entries.entry(account.template_name.clone()).or_insert_with(
                || json!({"harness":supplier.name, "provider":supplier.provider, "discover_models":true}),
            );
            let entry = entry.as_object_mut().ok_or_else(|| {
                input("The account's runtime catalog entry must contain an object.")
            })?;
            entry.insert("display_name".into(), json!(display));
            entry.insert("managed_account_id".into(), json!(account.id));
        } else {
            entries.remove(&account.template_name);
        }
        service::write_private(
            &self.catalog,
            &serde_json::to_string_pretty(&catalog)?,
            0o600,
        )?;
        Ok(())
    }
}

fn remove_file(path: &FilePath) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl Drop for Projection {
    fn drop(&mut self) {
        if !self.restore {
            return;
        }
        for (file, old) in [
            (&self.template, &self.old_template),
            (&self.catalog, &self.old_catalog),
        ] {
            let result = match old {
                Some(text) => service::write_private(file, text, 0o600),
                None => remove_file(file),
            };
            if let Err(error) = result {
                eprintln!("Restoring {}: {error}", file.display());
            }
        }
    }
}

fn places() -> Result<service::Places, Error> {
    service::Places::from_env().map_err(|error| failed(error.message))
}

async fn visible(w: &Workspace, template: &str) -> Result<(), Error> {
    if w.core
        .templates()
        .await?
        .iter()
        .any(|entry| entry.name == template && entry.error.is_none())
    {
        return Ok(());
    }
    Err(Error(
        StatusCode::BAD_GATEWAY,
        "Herdr Core did not load the account template.".into(),
        vec![],
    ))
}

struct NewCredentials<'a>(Option<&'a FilePath>);

impl Drop for NewCredentials<'_> {
    fn drop(&mut self) {
        if let Some(dir) = self.0
            && let Err(error) = fs::remove_dir_all(dir)
        {
            eprintln!("Removing uncommitted AI credentials: {error}");
        }
    }
}

fn create_credentials(dir: &FilePath, supplier: &Supplier) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    service::private_folder(dir.parent().unwrap())?;
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    if let Err(error) =
        service::write_private(&dir.join(supplier.config_name), supplier.config, 0o600)
    {
        let _ = fs::remove_dir_all(dir);
        return Err(error);
    }
    Ok(())
}

async fn create(
    State(w): State<Workspace>,
    Path(program): Path<String>,
    Json(label): Json<Label>,
) -> Result<(StatusCode, Json<Account>), Error> {
    let supplier =
        supplier(&program).ok_or_else(|| input("This AI does not support additional accounts."))?;
    let label = label.checked()?;
    let _guard = MUTATION.lock().await;
    let places = places()?;
    let journal = w.history.file();
    let id = service::random_hex(6).map_err(|error| failed(error.message))?;
    let account = Account {
        template_name: format!("swarmhub-{program}-{id}"),
        cred_dir: journal.with_file_name("ai-accounts").join(&id),
        program,
        id,
        label,
        created_ms: history::now(),
        sign_in_status: "signed_out",
    };
    let mut projection = Projection::new(&places.templates, journal, &account.template_name)?;
    if projection.old_template.is_some() {
        return Err(Error(
            StatusCode::CONFLICT,
            "That template already exists. Retry adding the account.".into(),
            vec![],
        ));
    }
    create_credentials(&account.cred_dir, supplier)?;
    let mut credentials = NewCredentials(Some(&account.cred_dir));
    projection.write(&places.exe, supplier, &account)?;
    visible(&w, &account.template_name).await?;
    insert(&history::connection(journal)?, &account)?;
    credentials.0 = None;
    drop(credentials);
    projection.restore = false;
    Ok((StatusCode::CREATED, Json(account)))
}

fn insert(db: &Connection, account: &Account) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO ai_accounts (id,program,label,template_name,cred_dir,created_ms) VALUES (?1,?2,?3,?4,?5,?6)",
        params![account.id, account.program, account.label, account.template_name, account.cred_dir.to_string_lossy(), account.created_ms],
    )?;
    Ok(())
}

fn find(db: &Connection, program: &str, id: &str) -> Result<Account, Error> {
    accounts(db, program)?
        .into_iter()
        .find(|account| account.id == id)
        .ok_or_else(|| {
            Error(
                StatusCode::NOT_FOUND,
                "This AI account no longer exists.".into(),
                vec![],
            )
        })
}

async fn rename(
    State(w): State<Workspace>,
    Path((program, id)): Path<(String, String)>,
    Json(label): Json<Label>,
) -> Result<Json<Account>, Error> {
    let supplier =
        supplier(&program).ok_or_else(|| input("This AI does not support additional accounts."))?;
    let label = label.checked()?;
    let _guard = MUTATION.lock().await;
    let journal = w.history.file();
    let mut account = find(&history::connection(journal)?, &program, &id)?;
    let places = places()?;
    let mut projection = Projection::new(&places.templates, journal, &account.template_name)?;
    account.label = label;
    projection.write(&places.exe, supplier, &account)?;
    visible(&w, &account.template_name).await?;
    history::connection(journal)?.execute(
        "UPDATE ai_accounts SET label=?1 WHERE id=?2",
        params![account.label, id],
    )?;
    projection.restore = false;
    Ok(Json(account))
}

fn saved_references(
    db: &Connection,
    journal: &FilePath,
    template: &str,
) -> Result<Vec<String>, Error> {
    let bots = crate::bots::all(db)?;
    let mut references: Vec<_> = bots
        .iter()
        .filter(|bot| bot.template == template)
        .map(|bot| format!("Saved bot {}", bot.name))
        .collect();
    let mut defaults = db.prepare("SELECT bots.name FROM bot_agent_settings JOIN bots ON bots.id=bot_agent_settings.bot WHERE helper_template=?1 AND bots.removed_ms IS NULL ORDER BY bots.name")?;
    for name in defaults.query_map([template], |row| row.get::<_, String>(0))? {
        references.push(format!("Helper default for {}", name?));
    }
    for bot in &bots {
        if crate::bots::quota_fallback::active(db, &bot.id)
            .and_then(|fallback| fallback.to)
            .is_some_and(|target| target.template == template)
        {
            references.push(format!("Active fallback for {}", bot.name));
        }
    }
    if crate::bots::Settings::load(db)?
        .fallback_models
        .iter()
        .any(|item| item.template == template)
    {
        references.push("Fleet fallback models".into());
    }
    if let Ok(policy) = crate::helpers::policy::Policy::load(journal) {
        for (difficulty, tier) in policy.tiers() {
            if tier.template == template {
                references.push(format!("Helper policy {difficulty:?}"));
            }
        }
        if policy
            .review
            .as_ref()
            .is_some_and(|tier| tier.template == template)
        {
            references.push("Helper review policy".into());
        }
    }
    Ok(references)
}

async fn remove(
    State(w): State<Workspace>,
    Path((program, id)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    let _guard = MUTATION.lock().await;
    let journal = w.history.file();
    let account = find(&history::connection(journal)?, &program, &id)?;
    let mut references = w.core.account_references(&account.template_name).await?;
    let db = history::connection(journal)?;
    references.extend(saved_references(&db, journal, &account.template_name)?);
    if !references.is_empty() {
        return Err(Error(
            StatusCode::CONFLICT,
            format!("This account is in use by {}.", references.join(", ")),
            references,
        ));
    }
    delete_account(&db, journal, &places()?.templates, &account)?;
    Ok(Json(json!({"removed": true})))
}

fn delete_account(
    db: &Connection,
    journal: &FilePath,
    templates: &FilePath,
    account: &Account,
) -> Result<(), Error> {
    let mut projection = Projection::new(templates, journal, &account.template_name)?;
    projection.update_catalog(account, None)?;
    remove_file(&projection.template)?;
    let tombstone = account.cred_dir.with_extension("removing");
    fs::rename(&account.cred_dir, &tombstone)?;
    if let Err(error) = db.execute("DELETE FROM ai_accounts WHERE id=?1", [&account.id]) {
        fs::rename(tombstone, &account.cred_dir)?;
        return Err(error.into());
    }
    projection.restore = false;
    fs::remove_dir_all(tombstone)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture(journal: &FilePath) -> Account {
        let template_name = "swarmhub-codex-123456abcdef";
        Account {
            id: managed_id(template_name).unwrap().into(),
            program: "codex".into(),
            label: "Work: team #2".into(),
            template_name: template_name.into(),
            cred_dir: credential_dir(journal, template_name).unwrap(),
            created_ms: 123,
            sign_in_status: "signed_out",
        }
    }

    #[test]
    fn managed_account_storage_and_projection() {
        let (scratch, history) = crate::bots::testing::journal(&[]);
        let journal = history.file();
        let db = history::connection(journal).unwrap();
        let mut account = fixture(journal);
        create_credentials(&account.cred_dir, &CODEX).unwrap();
        let mode = |path: &FilePath| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&account.cred_dir), 0o700);
        let config = account.cred_dir.join("config.toml");
        assert_eq!(mode(&config), 0o600);
        assert_eq!(fs::read_to_string(config).unwrap(), CODEX.config);
        insert(&db, &account).unwrap();
        let templates = scratch.path().join("templates");
        let project = |account: &Account| {
            let mut projection =
                Projection::new(&templates, journal, &account.template_name).unwrap();
            projection
                .write(FilePath::new("/usr/bin/swarmhub-herdr"), &CODEX, account)
                .unwrap();
            projection
        };
        let mut projection = project(&account);
        let template_path = projection.template.clone();
        let text = fs::read_to_string(&template_path).unwrap();
        assert!(text.contains("command: SWARMHUB_MANAGED_CODEX_HOME="));
        assert!(text.contains(" /usr/bin/swarmhub-herdr run-codex --workspace-approvals\n"));
        assert!(text.contains("label: \"Codex (Work: team #2)\""));
        assert!(text.contains("CODEX_SQLITE_HOME:"));
        assert!(!template_path.with_extension("new").exists());
        projection.restore = false;
        drop(projection);

        account.label = "Work 2".into();
        {
            let _rollback = project(&account);
            assert_ne!(fs::read_to_string(&template_path).unwrap(), text);
        }
        assert_eq!(fs::read_to_string(&template_path).unwrap(), text);

        let mut projection = project(&account);
        db.execute(
            "UPDATE ai_accounts SET label=?1 WHERE id=?2",
            params![account.label, account.id],
        )
        .unwrap();
        projection.restore = false;
        let found = find(&db, "codex", &account.id).unwrap();
        assert_eq!(found.label, "Work 2");
        assert_eq!(found.template_name, account.template_name);
        assert_eq!(found.cred_dir, account.cred_dir);
        let mut inventory = json!({"programs":[{"id":"codex"},{"id":"claude"}]});
        add_inventory(journal, &mut inventory).unwrap();
        assert_eq!(inventory["programs"][0]["accounts"][0]["label"], "Work 2");
        assert_eq!(
            inventory["programs"][1]["supports_multiple_accounts"],
            false
        );
        assert!(
            inventory["programs"][0]["accounts"][0]
                .get("cred_dir")
                .is_none()
        );
        let catalog = crate::runtimes::Catalog::load(journal);
        let template = crate::core::Template {
            name: account.template_name.clone(),
            description: String::new(),
            error: None,
            command: fs::read_to_string(&template_path)
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("command: "))
                .unwrap()
                .into(),
        };
        assert_eq!(
            serde_json::to_value(catalog.runtime(&template)).unwrap()["display_name"],
            "Codex (Work 2)"
        );
        assert!(crate::ai_sign_in::can_sign_in(&catalog, &template));

        delete_account(&db, journal, &templates, &account).unwrap();
        assert!(accounts(&db, "codex").unwrap().is_empty());
        assert!(!template_path.exists());
        assert!(!account.cred_dir.exists());
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(journal.with_file_name("runtime-catalog.json")).unwrap(),
        )
        .unwrap();
        assert!(catalog.get(&account.template_name).is_none());
        assert!(catalog.get("swarmhub-codex").is_some());
    }

    #[test]
    fn saved_bot_blocks_account_removal() {
        let (_scratch, history) = crate::bots::testing::journal(&[]);
        let journal = history.file();
        let db = history::connection(journal).unwrap();
        let account = fixture(journal);
        insert(&db, &account).unwrap();
        let registration = crate::bots::Registration {
            id: "work".into(),
            name: Some("Work bot".into()),
            template: Some(account.template_name.clone()),
            ..Default::default()
        };
        crate::bots::register(&db, &registration, 123)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved_references(&db, journal, &account.template_name).unwrap(),
            ["Saved bot Work bot"]
        );
    }

    #[test]
    fn credentials_and_binary_resolution_are_scoped() {
        let managed = "swarmhub-codex-123456abcdef";
        assert_eq!(
            service::stock_ai_environment(managed),
            service::stock_ai_environment("swarmhub-codex")
        );
        let env: std::collections::BTreeMap<_, _> =
            environment(managed, FilePath::new("/tmp/work account")).collect();
        assert_eq!(env["CODEX_HOME"], "/tmp/work account");
        assert_eq!(env["CODEX_SQLITE_HOME"], env["CODEX_HOME"]);
        assert!(env["OPENAI_API_KEY"].is_empty());
        assert!(credential_dir(FilePath::new("/tmp/journal"), "swarmhub-codex").is_none());
    }
}
