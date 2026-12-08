use super::*;
use crate::{
    ApiError, Workspace,
    core::Failure,
    history::{StoreError, now},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::header,
    routing::{get, post},
};

const BULK_IMPORT_BODY_LIMIT: usize = 16 * 1024 * 1024;

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route(
            "/project-notes.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../web/project-notes.js"),
                )
            }),
        )
        .route("/api/library/note-projects", get(project_list))
        .route("/api/projects/{id}/notes", get(search))
        .route(
            "/api/projects/{id}/notes/import",
            post(import_notes).layer(DefaultBodyLimit::max(BULK_IMPORT_BODY_LIMIT)),
        )
        .route("/api/projects/{id}/notes/{note}", get(read))
        .route("/api/projects/{id}/notes/{note}/archive", post(archive))
        .route("/api/projects/{id}/note-proposals", get(drafts))
        .route(
            "/api/projects/{id}/note-proposals/{proposal}",
            get(draft).post(decide),
        )
}

async fn project_list(State(w): State<Workspace>) -> Result<Json<Value>, ApiError> {
    let db = w.history.db()?;
    let items = db
        .prepare("SELECT id,name FROM projects ORDER BY name,id")
        .map_err(StoreError::from)?
        .query_map([], |r| {
            Ok(json!({"id":r.get::<_,i64>(0)?,"name":r.get::<_,String>(1)?}))
        })
        .map_err(StoreError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)?;
    Ok(Json(json!(items)))
}

// The existing bearer represents the single workspace operator. Its project scope is the
// selected, existing project; the same transaction binds every object lookup to that scope.
fn in_project(
    w: &Workspace,
    project: i64,
    write: bool,
    run: impl FnOnce(&Connection) -> Result<Value, ApiError>,
) -> Result<Json<Value>, ApiError> {
    let mut db = w.history.db()?;
    let behavior = if write {
        rusqlite::TransactionBehavior::Immediate
    } else {
        rusqlite::TransactionBehavior::Deferred
    };
    let tx = db
        .transaction_with_behavior(behavior)
        .map_err(StoreError::from)?;
    if projects::one(&tx, project)
        .map_err(StoreError::from)?
        .is_none()
    {
        return Err(ApiError::NotFound);
    }
    let result = run(&tx)?;
    tx.commit().map_err(StoreError::from)?;
    Ok(Json(result))
}

#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    q: String,
}
async fn search(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    Query(input): Query<Search>,
) -> Result<Json<Value>, ApiError> {
    if input.q.chars().count() > 256 {
        return Err(Failure::Input("Use at most 256 search characters.").into());
    }
    // Run FTS5/BM25 reads on a pooled read-only WAL connection via spawn_blocking so
    // note searches never contend with the server's main writer SQLite mutex.
    let permit = w
        .history
        .reader_slot()
        .ok_or(ApiError::Journal(crate::history_http::Error::ReadersFull))?;
    let history = w.history.clone();
    let query = input.q;
    let outcome = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        history.read_snapshot(|db| {
            if projects::one(db, project)?.is_none() {
                return Ok(None);
            }
            let hits = retrieval::search(db, project, &query, retrieval::model())?;
            Ok(Some(json!(hits)))
        })
    })
    .await
    .map_err(|_| ApiError::Storage(StoreError))?;
    match outcome {
        Ok(Some(hits)) => Ok(Json(hits)),
        Ok(None) => Err(ApiError::NotFound),
        Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            Err(ApiError::Journal(crate::history_http::Error::ReadBusy))
        }
        Err(error) => Err(StoreError::from(error).into()),
    }
}

#[derive(Deserialize)]
struct Version {
    revision: Option<i64>,
    #[serde(default)]
    include_archived: bool,
}
async fn read(
    State(w): State<Workspace>,
    Path((project, note)): Path<(i64, i64)>,
    Query(q): Query<Version>,
) -> Result<Json<Value>, ApiError> {
    in_project(&w, project, false, |db| {
        super::get(db, project, note, q.revision, q.include_archived)
            .map_err(StoreError::from)?
            .ok_or(ApiError::NotFound)
    })
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveInput {
    #[serde(default = "default_true")]
    archived: bool,
}

async fn archive(
    State(w): State<Workspace>,
    Path((project, note)): Path<(i64, i64)>,
    Json(input): Json<ArchiveInput>,
) -> Result<Json<Value>, ApiError> {
    in_project(&w, project, true, |db| {
        archive_note(db, project, note, input.archived, now())
            .map_err(StoreError::from)?
            .ok_or(ApiError::NotFound)
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkImportRequest {
    items: Vec<BulkImportItem>,
}

async fn import_notes(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    Json(input): Json<BulkImportRequest>,
) -> Result<Json<Value>, ApiError> {
    in_project(&w, project, true, |db| {
        bulk_import(db, project, &input.items, now())
            .map_err(StoreError::from)?
            .map_err(|err| match err {
                ImportError::Input(msg) => {
                    Failure::Rejected("invalid_params".into(), msg).into()
                }
                ImportError::Conflict(msg) => ApiError::Conflict(msg),
            })
    })
}

#[derive(Default, Deserialize)]
struct ProposalList {
    #[serde(default)]
    reviewed: bool,
}

async fn drafts(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    Query(input): Query<ProposalList>,
) -> Result<Json<Value>, ApiError> {
    in_project(&w, project, false, |db| {
        let statement = if input.reviewed {
            "SELECT id,title,author_name,state FROM note_proposals WHERE project=?1 AND state<>'pending' ORDER BY id DESC LIMIT 40"
        } else {
            "SELECT id,title,author_name,state FROM note_proposals WHERE project=?1 AND state='pending' ORDER BY id LIMIT 40"
        };
        let items = db.prepare(statement).map_err(StoreError::from)?
            .query_map([project], |r|Ok(json!({"proposal":r.get::<_,i64>(0)?,"title":r.get::<_,String>(1)?,"author_name":r.get::<_,String>(2)?,"state":r.get::<_,String>(3)?}))).map_err(StoreError::from)?
            .collect::<Result<Vec<_>,_>>().map_err(StoreError::from)?;
        Ok(json!(items))
    })
}

async fn draft(
    State(w): State<Workspace>,
    Path((project, id)): Path<(i64, i64)>,
) -> Result<Json<Value>, ApiError> {
    in_project(&w, project, false, |db| {
        let receipt = proposal_receipt(db, project, id)
            .map_err(StoreError::from)?
            .ok_or(ApiError::NotFound)?;
        if receipt["state"] != "pending" {
            return Ok(receipt);
        }
        db.query_row("SELECT title,body,source,author_name,note,base,provenance FROM note_proposals
        WHERE project=?1 AND id=?2 AND state='pending'",params![project,id], |r|Ok(json!({
            "project":project,"proposal":id,"state":"pending","title":r.get::<_,String>(0)?,"body":r.get::<_,String>(1)?,
            "source":r.get::<_,String>(2)?,"author_name":r.get::<_,String>(3)?,
            "note":r.get::<_,Option<i64>>(4)?,"base":r.get::<_,Option<i64>>(5)?,"provenance":provenance_at(r,6)?
        }))).optional().map_err(StoreError::from)?.ok_or(ApiError::NotFound)
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    approve: bool,
}
async fn decide(
    State(w): State<Workspace>,
    Path((project, id)): Path<(i64, i64)>,
    Json(input): Json<Decision>,
) -> Result<Json<Value>, ApiError> {
    in_project(&w, project, true, |db| {
        review(db, project, id, input.approve, now())
            .map_err(StoreError::from)?
            .map_err(|why| match why {
                ReviewError::Missing => ApiError::NotFound,
                ReviewError::Conflict(msg) => ApiError::Conflict(msg),
                ReviewError::SecretRejected(msg) => {
                    Failure::Rejected("invalid_params".into(), msg).into()
                }
            })
    })
}
