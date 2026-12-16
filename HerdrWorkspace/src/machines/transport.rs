//! Called only after project binding, review and argument checks in projects.rs.
use crate::core::{Core, Failure, FileLines, Program, Ran, Written};

pub(crate) trait ProjectTransport {
    async fn project_run(
        &self,
        on: Option<&str>,
        cwd: &str,
        program: Program<'_>,
        seconds: u64,
    ) -> Result<Ran, Failure>;
    async fn project_read(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<FileLines, Failure>;
    async fn project_write(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        text: &str,
    ) -> Result<Written, Failure>;
    async fn project_edit(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        edits: &[(String, String)],
    ) -> Result<Written, Failure>;
}

impl ProjectTransport for Core {
    async fn project_run(
        &self,
        on: Option<&str>,
        cwd: &str,
        program: Program<'_>,
        seconds: u64,
    ) -> Result<Ran, Failure> {
        self.run_on(on, cwd, program, seconds).await
    }
    async fn project_read(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<FileLines, Failure> {
        self.read_on(on, cwd, path, offset, limit).await
    }
    async fn project_write(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        text: &str,
    ) -> Result<Written, Failure> {
        self.write_on(on, cwd, path, text).await
    }
    async fn project_edit(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        edits: &[(String, String)],
    ) -> Result<Written, Failure> {
        self.edit_on(on, cwd, path, edits).await
    }
}

use crate::node::client::{Local, Mutation, NodeClient};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "project_transport", rename_all = "lowercase")]
pub(crate) enum Binding {
    #[default]
    Core,
    Local,
    Node {
        node_host: String,
        node_project_id: String,
        #[serde(skip)]
        lease_class: Option<String>,
    },
}
impl Binding {
    pub(crate) fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(match row.get::<_, String>(7)?.as_str() {
            "core" => Self::Core,
            "local" => Self::Local,
            "node" => Self::Node {
                node_host: row.get(8)?,
                node_project_id: row.get(9)?,
                lease_class: row.get(10)?,
            },
            _ => return Err(rusqlite::Error::InvalidQuery),
        })
    }

    // For trusted operator tooling only. Agent requests cannot change a binding.
    #[allow(dead_code)]
    pub(crate) fn save(&self, db: &Connection, id: i64, created_ms: i64) -> rusqlite::Result<()> {
        let (kind, host, pin, class) = match self {
            Self::Core => ("core", None, None, None),
            Self::Local => ("local", None, None, None),
            Self::Node {
                node_host,
                node_project_id,
                lease_class,
            } => (
                "node",
                Some(node_host),
                Some(node_project_id),
                lease_class.as_ref(),
            ),
        };
        let changed=db.execute("INSERT INTO project_transports(project,project_transport,node_host,node_project_id,lease_class,updated_ms)
 SELECT CAST(id AS TEXT),?3,?4,?5,?6,?7 FROM projects WHERE id=?1 AND created_ms=?2 AND (?3!='local' OR machine=?8)
 ON CONFLICT(project) DO UPDATE SET project_transport=excluded.project_transport,node_host=excluded.node_host,node_project_id=excluded.node_project_id,lease_class=excluded.lease_class,updated_ms=excluded.updated_ms",
 params![id,created_ms,kind,host,pin,class,crate::history::now(),crate::projects::WORKSPACE_HOST])?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }
}

pub(crate) enum Route<'a> {
    Core(&'a Core),
    Local(Local),
    Node(NodeClient),
}
fn refused(e: impl std::fmt::Display) -> Failure {
    Failure::Rejected(
        "project_transport".into(),
        format!("Project transport failed ({e}). Check the outcome before repeating a change."),
    )
}
impl Route<'_> {
    pub(crate) async fn check(&self) -> Result<(), Failure> {
        match self {
            Self::Core(_) => Err(Failure::Input("Use the Core folder check.")),
            Self::Local(p) => p
                .file::<Value>("check", json!({}))
                .map(|_| ())
                .map_err(refused),
            Self::Node(c) => c.check().await.map_err(refused),
        }
    }
    pub(crate) async fn change(
        &self,
        path: &str,
        change: Change<'_>,
        expected: Option<&str>,
    ) -> Result<Mutation, Failure> {
        match (self, change) {
            (Self::Node(c), Change::Write(text)) => c.write(path, text, expected).await,
            (Self::Node(c), Change::Edit(edits)) => c.edit(path, edits, expected).await,
            (Self::Local(p), Change::Write(text)) => p.file(
                "write",
                json!({"path":path,"text":text,"expected_sha256":expected}),
            ),
            (Self::Local(p), Change::Edit(edits)) => p.file(
                "edit",
                json!({"path":path,"edits":edits,"expected_sha256":expected}),
            ),
            (Self::Core(_), _) => {
                return Err(Failure::Input(
                    "Core does not support conditional mutations.",
                ));
            }
        }
        .map_err(refused)
    }
}
pub(crate) enum Change<'a> {
    Write(&'a str),
    Edit(&'a [(String, String)]),
}

impl ProjectTransport for Route<'_> {
    async fn project_run(
        &self,
        on: Option<&str>,
        cwd: &str,
        program: Program<'_>,
        seconds: u64,
    ) -> Result<Ran, Failure> {
        match self {
            Self::Core(c) => c.project_run(on, cwd, program, seconds).await,
            Self::Node(c) => c.run(program, seconds).await.map_err(refused),
            Self::Local(p) => p.run(program, seconds).await.map_err(refused),
        }
    }
    async fn project_read(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<FileLines, Failure> {
        match self {
            Self::Core(c) => c.project_read(on, cwd, path, offset, limit).await,
            Self::Node(c) => c.read(path, offset, limit).await.map_err(refused),
            Self::Local(p) => p
                .file("read", json!({"path":path,"offset":offset,"limit":limit}))
                .map_err(refused),
        }
    }
    async fn project_write(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        text: &str,
    ) -> Result<Written, Failure> {
        if let Self::Core(c) = self {
            return c.project_write(on, cwd, path, text).await;
        }
        let result = self.change(path, Change::Write(text), None).await?;
        Ok(Written {
            path: path.into(),
            bytes: result.bytes,
        })
    }
    async fn project_edit(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        edits: &[(String, String)],
    ) -> Result<Written, Failure> {
        if let Self::Core(c) = self {
            return c.project_edit(on, cwd, path, edits).await;
        }
        let result = self.change(path, Change::Edit(edits), None).await?;
        Ok(Written {
            path: path.into(),
            bytes: result.bytes,
        })
    }
}
