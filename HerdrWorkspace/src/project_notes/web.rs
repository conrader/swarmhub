use super::*;
use crate::{
    ApiError, Workspace,
    core::Failure,
    history::{StoreError, now},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, header},
    routing::{get, post},
};

const BULK_IMPORT_BODY_LIMIT: usize = 16 * 1024 * 1024;
const MAX_PER_NOTE_IMPORT_EVENTS: usize = 25;

fn actor_from_headers(headers: &HeaderMap) -> String {
    headers
        .get("x-swarmhub-actor")
        .and_then(|v| v.to_str().ok())
        .map(stats::sanitize_actor_name)
        .unwrap_or_else(|| "operator".to_owned())
}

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
        .route("/api/library/notes/search", get(library_search))
        .route("/api/library/notes/list", get(library_list))
        .route("/api/library/notes/context-pack", get(library_context_pack))
        .route("/api/projects/{id}/notes", get(search))
        .route("/api/projects/{id}/notes/search", get(search_with_meta))
        .route("/api/projects/{id}/notes/list", get(list))
        .route("/api/projects/{id}/notes/delta", get(delta))
        .route("/api/projects/{id}/notes/context-pack", get(context_pack))
        .route("/api/projects/{id}/notes/stats", get(project_stats_handler))
        .route("/api/projects/{id}/notes/reindex", post(reindex))
        .route("/api/projects/{id}/notes/compact", post(compact))
        .route("/api/projects/{id}/notes/export", get(export))
        .route(
            "/api/projects/{id}/notes/policy",
            get(get_policy).post(set_policy),
        )
        .route(
            "/api/projects/{id}/notes/import",
            post(import_notes).layer(DefaultBodyLimit::max(BULK_IMPORT_BODY_LIMIT)),
        )
        .route("/api/projects/{id}/notes/sync", post(sync_notes))
        .route("/api/projects/{id}/notes/{note}", get(read))
        .route("/api/projects/{id}/notes/{note}/archive", post(archive))
        .route("/api/projects/{id}/note-proposals", get(drafts))
        .route(
            "/api/projects/{id}/note-proposals/{proposal}",
            get(draft).post(decide),
        )
}

pub(super) async fn load_project_list(history: &crate::history::History) -> Result<Vec<Value>, StoreError> {
    let history = history.clone();
    tokio::task::spawn_blocking(move || {
        history.read_snapshot(|db| {
            db.prepare_cached("SELECT id,name,auto_approve_trusted_bots FROM projects ORDER BY name,id")?
                .query_map([], |r| {
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "name": r.get::<_, String>(1)?,
                        "auto_approve_trusted_bots": r.get::<_, i64>(2)? != 0,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()
        })
    })
    .await
    .map_err(|_| StoreError)?
    .map_err(StoreError::from)
}

async fn project_list(State(w): State<Workspace>) -> Result<Json<Value>, ApiError> {
    let items = load_project_list(&w.history).await?;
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
    if !write {
        let mut db = w.history.reader().map_err(StoreError::from)?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
            .map_err(StoreError::from)?;
        if projects::one(&tx, project)
            .map_err(StoreError::from)?
            .is_none()
        {
            return Err(ApiError::NotFound);
        }
        let result = run(&tx)?;
        tx.commit().map_err(StoreError::from)?;
        return Ok(Json(result));
    }
    let mut db = w.history.db()?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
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
struct SearchParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    expand_links: Option<bool>,
    #[serde(default)]
    include_meta: bool,
    #[serde(default)]
    domain: Option<String>,
    #[serde(rename = "type", default)]
    note_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    updated_after: Option<String>,
    #[serde(default)]
    access_tier: Option<String>,
}

impl SearchParams {
    fn metadata_filter(&self) -> Result<frontmatter::MetadataFilter, ApiError> {
        let f = frontmatter::MetadataFilter::from_http_params(
            self.domain.clone(),
            self.note_type.clone(),
            self.status.clone(),
            self.owner.clone(),
            self.tags.clone(),
            self.updated_after.clone(),
            self.access_tier.clone(),
        );
        f.validate()
            .map_err(|msg| Failure::Rejected("invalid_params".into(), msg))?;
        Ok(f)
    }
}

async fn embed_non_empty_query(
    emb: Option<&dyn embedder::Embedder>,
    query: &str,
) -> (embedder::QueryVector, Option<i64>) {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (embedder::QueryVector::Disabled, None);
    }
    let started = std::time::Instant::now();
    let qv = embedder::embed_query(emb, trimmed).await;
    let ms = match &qv {
        embedder::QueryVector::Disabled => None,
        embedder::QueryVector::Vector { .. } | embedder::QueryVector::Degraded { .. } => {
            Some(started.elapsed().as_millis().min(i64::MAX as u128) as i64)
        }
    };
    (qv, ms)
}

async fn run_http_search(
    w: Workspace,
    project: i64,
    q: String,
    limit: Option<usize>,
    expand_links: Option<bool>,
    filters: frontmatter::MetadataFilter,
) -> Result<(retrieval::SearchResponse, Option<i64>), ApiError> {
    let emb: Option<&dyn embedder::Embedder> = embedder::configured_embedder().map(|e| e as _);
    run_http_search_with_embedder(&w.history, project, q, limit, expand_links, filters, emb).await
}

pub(super) async fn run_http_search_with_embedder(
    history_ref: &crate::history::History,
    project: i64,
    q: String,
    limit: Option<usize>,
    expand_links: Option<bool>,
    filters: frontmatter::MetadataFilter,
    emb: Option<&dyn embedder::Embedder>,
) -> Result<(retrieval::SearchResponse, Option<i64>), ApiError> {
    if q.chars().count() > 256 {
        return Err(Failure::Input("Use at most 256 search characters.").into());
    }
    // Pre-embed query asynchronously OUTSIDE SQLite locks (1500 ms fail-safe timeout),
    // skipping Ollama when the query is empty or is a pure exact-ID lookup with an authoritative match.
    let (query_vec, embed_ms) = if q.trim().is_empty() {
        (embedder::QueryVector::Disabled, None)
    } else if filters.is_empty() {
        super::maybe_embed_query_http_with(history_ref, project, &q, emb)
            .await
            .ok_or(ApiError::Journal(crate::history_http::Error::ReadersFull))?
    } else {
        embed_non_empty_query(emb, &q).await
    };

    let permit = history_ref
        .queued_reader_slot()
        .await
        .ok_or(ApiError::Journal(crate::history_http::Error::ReadersFull))?;
    let history = history_ref.clone();
    let opts = retrieval::SearchOptions {
        limit: limit.unwrap_or(retrieval::DEFAULT_SEARCH_LIMIT),
        expand_links: expand_links.unwrap_or(true),
        filters,
    };
    let outcome = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        history.read_snapshot(|db| {
            let Some(proj) = projects::one(db, project)? else {
                return Ok(None);
            };
            let (res, _) = retrieval::search_projects_with_vector(
                db,
                &[(project, proj.name().to_owned())],
                &q,
                opts,
                &query_vec,
                Some(history.note_vectors()),
            )?;
            Ok(Some(res))
        })
    })
    .await
    .map_err(|_| ApiError::Storage(StoreError))?;
    match outcome {
        Ok(Some(res)) => {
            let vector_ms = combine_vector_ms(embed_ms, res.vector_scan_ms);
            Ok((res, vector_ms))
        }
        Ok(None) => Err(ApiError::NotFound),
        Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            Err(ApiError::Journal(crate::history_http::Error::ReadBusy))
        }
        Err(error) => Err(StoreError::from(error).into()),
    }
}

async fn search(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    headers: HeaderMap,
    Query(input): Query<SearchParams>,
) -> Result<Json<Value>, ApiError> {
    let started = std::time::Instant::now();
    let filters = input.metadata_filter()?;
    let include_meta = input.include_meta;
    let query_for_log = input.q.clone();
    let actor = actor_from_headers(&headers);
    let history = w.history.clone();
    let (res, vector_ms) =
        run_http_search(w, project, input.q, input.limit, input.expand_links, filters).await?;
    let latency_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    stats::record_event_best_effort(
        history,
        stats::OwnedNoteEvent {
            project,
            event_type: "search",
            actor_name: actor,
            note_id: None,
            query_text: Some(query_for_log),
            confidence: Some(res.meta.confidence.as_str().to_owned()),
            hit_count: Some(res.hits.len() as i64),
            latency_ms: Some(latency_ms),
            degraded: stats::encode_degraded(&res.meta.degraded),
            vector_ms,
            created_ms: now(),
        },
    )
    .await;
    if include_meta {
        Ok(Json(json!(res)))
    } else {
        // Keep default `GET /api/projects/{id}/notes` returning a JSON array of hits for
        // backwards compatibility with native macOS Swift & browser clients.
        Ok(Json(json!(res.hits)))
    }
}

async fn search_with_meta(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    headers: HeaderMap,
    Query(input): Query<SearchParams>,
) -> Result<Json<Value>, ApiError> {
    let started = std::time::Instant::now();
    let filters = input.metadata_filter()?;
    let query_for_log = input.q.clone();
    let actor = actor_from_headers(&headers);
    let history = w.history.clone();
    let (res, vector_ms) =
        run_http_search(w, project, input.q, input.limit, input.expand_links, filters).await?;
    let latency_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    stats::record_event_best_effort(
        history,
        stats::OwnedNoteEvent {
            project,
            event_type: "search",
            actor_name: actor,
            note_id: None,
            query_text: Some(query_for_log),
            confidence: Some(res.meta.confidence.as_str().to_owned()),
            hit_count: Some(res.hits.len() as i64),
            latency_ms: Some(latency_ms),
            degraded: stats::encode_degraded(&res.meta.degraded),
            vector_ms,
            created_ms: now(),
        },
    )
    .await;
    Ok(Json(json!(res)))
}

#[derive(Deserialize)]
struct ListParams {
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(rename = "type", default)]
    note_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    updated_after: Option<String>,
    #[serde(default)]
    access_tier: Option<String>,
}

impl ListParams {
    fn metadata_filter(&self) -> Result<frontmatter::MetadataFilter, ApiError> {
        let f = frontmatter::MetadataFilter::from_http_params(
            self.domain.clone(),
            self.note_type.clone(),
            self.status.clone(),
            self.owner.clone(),
            self.tags.clone(),
            self.updated_after.clone(),
            self.access_tier.clone(),
        );
        f.validate()
            .map_err(|msg| Failure::Rejected("invalid_params".into(), msg))?;
        Ok(f)
    }
}

async fn list(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    Query(input): Query<ListParams>,
) -> Result<Json<Value>, ApiError> {
    if let Some(ref p) = input.prefix
        && (p.chars().count() > 256 || p.contains('\0'))
    {
        return Err(Failure::Input("Use at most 256 prefix characters.").into());
    }
    let filters = input.metadata_filter()?;
    in_project(&w, project, false, |db| {
        list_notes(
            db,
            project,
            input.prefix.as_deref(),
            &filters,
            input.limit.unwrap_or(DEFAULT_LIST_LIMIT),
            input.offset.unwrap_or(0),
        )
        .map_err(|e| StoreError::from(e).into())
    })
}

#[derive(Deserialize)]
struct DeltaParams {
    #[serde(default)]
    since_ms: Option<i64>,
    #[serde(default)]
    since_revision: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn delta(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    Query(input): Query<DeltaParams>,
) -> Result<Json<Value>, ApiError> {
    if input.since_ms.is_some_and(|v| v < 0) || input.since_revision.is_some_and(|v| v < 0) {
        return Err(Failure::Input("Invalid delta watermark.").into());
    }
    in_project(&w, project, false, |db| {
        delta_notes(
            db,
            project,
            input.since_ms,
            input.since_revision,
            input.limit.unwrap_or(DEFAULT_DELTA_LIMIT),
        )
        .map_err(|e| StoreError::from(e).into())
    })
}

#[derive(Deserialize)]
struct ContextPackParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    max_chars: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    expand_links: Option<bool>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(rename = "type", default)]
    note_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    updated_after: Option<String>,
    #[serde(default)]
    access_tier: Option<String>,
}

impl ContextPackParams {
    fn metadata_filter(&self) -> Result<frontmatter::MetadataFilter, ApiError> {
        let f = frontmatter::MetadataFilter::from_http_params(
            self.domain.clone(),
            self.note_type.clone(),
            self.status.clone(),
            self.owner.clone(),
            self.tags.clone(),
            self.updated_after.clone(),
            self.access_tier.clone(),
        );
        f.validate()
            .map_err(|msg| Failure::Rejected("invalid_params".into(), msg))?;
        Ok(f)
    }
}

async fn context_pack(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    headers: HeaderMap,
    Query(input): Query<ContextPackParams>,
) -> Result<Json<Value>, ApiError> {
    let started = std::time::Instant::now();
    if !bounded(&input.q, 256) {
        return Err(Failure::Input("Use a query of 1–256 characters.").into());
    }
    let filters = input.metadata_filter()?;
    let actor = actor_from_headers(&headers);
    let query_for_log = input.q.clone();
    let (query_vec, embed_ms) = if filters.is_empty() {
        super::maybe_embed_query_http(&w.history, project, &input.q)
            .await
            .ok_or(ApiError::Journal(crate::history_http::Error::ReadersFull))?
    } else {
        let emb: Option<&dyn embedder::Embedder> = embedder::configured_embedder().map(|e| e as _);
        let t0 = std::time::Instant::now();
        let qv = embedder::embed_query(emb, input.q.trim()).await;
        let ms = match &qv {
            embedder::QueryVector::Disabled => None,
            embedder::QueryVector::Vector { .. } | embedder::QueryVector::Degraded { .. } => {
                Some(t0.elapsed().as_millis().min(i64::MAX as u128) as i64)
            }
        };
        (qv, ms)
    };
    let permit = w
        .history
        .queued_reader_slot()
        .await
        .ok_or(ApiError::Journal(crate::history_http::Error::ReadersFull))?;
    let history = w.history.clone();
    let q = input.q;
    let max_chars = input
        .max_chars
        .unwrap_or(DEFAULT_CONTEXT_PACK_CHARS)
        .clamp(MIN_CONTEXT_PACK_CHARS, MAX_CONTEXT_PACK_CHARS);
    let limit = input
        .limit
        .unwrap_or(DEFAULT_CONTEXT_PACK_LIMIT)
        .clamp(1, MAX_CONTEXT_PACK_LIMIT);
    let expand = input.expand_links.unwrap_or(true);
    let outcome = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        history.read_snapshot(|db| {
            if projects::one(db, project)?.is_none() {
                return Ok(None);
            }
            let pack = context_pack_with_telemetry(
                db,
                project,
                &q,
                max_chars,
                limit,
                expand,
                &filters,
                &query_vec,
                Some(history.note_vectors()),
            )?;
            Ok(Some(pack))
        })
    })
    .await
    .map_err(|_| ApiError::Storage(StoreError))?;
    match outcome {
        Ok(Some((pack, degraded_flags, scan_ms))) => {
            let latency_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
            let hit_count = pack["items"].as_array().map(|items| items.len() as i64);
            let confidence = pack["meta"]["confidence"].as_str().map(str::to_owned);
            let vector_ms = combine_vector_ms(embed_ms, scan_ms);
            stats::record_event_best_effort(
                w.history.clone(),
                stats::OwnedNoteEvent {
                    project,
                    event_type: "context_pack",
                    actor_name: actor,
                    note_id: None,
                    query_text: Some(query_for_log),
                    confidence,
                    hit_count,
                    latency_ms: Some(latency_ms),
                    degraded: stats::encode_degraded(&degraded_flags),
                    vector_ms,
                    created_ms: now(),
                },
            )
            .await;
            Ok(Json(pack))
        }
        Ok(None) => Err(ApiError::NotFound),
        Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            Err(ApiError::Journal(crate::history_http::Error::ReadBusy))
        }
        Err(error) => Err(StoreError::from(error).into()),
    }
}

fn resolve_operator_http_projects(
    db: &Connection,
    spec: Option<&str>,
) -> rusqlite::Result<Result<Vec<(i64, String)>, ApiError>> {
    let mut stmt = db.prepare("SELECT id, name FROM projects ORDER BY name, id")?;
    let all: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let trimmed = spec.map(str::trim).filter(|s| !s.is_empty());
    match trimmed {
        None | Some("all") => Ok(Ok(all)),
        Some(csv) => {
            let mut resolved = Vec::new();
            let mut seen = HashSet::new();
            for part in csv.split(',') {
                let Ok(id) = part.trim().parse::<i64>() else {
                    return Ok(Err(Failure::Input("Invalid projects parameter.").into()));
                };
                if id <= 0 {
                    return Ok(Err(Failure::Input("Invalid projects parameter.").into()));
                }
                if seen.insert(id) {
                    if let Some(found) = all.iter().find(|(aid, _)| *aid == id) {
                        resolved.push(found.clone());
                    } else {
                        return Ok(Err(ApiError::NotFound));
                    }
                }
            }
            if resolved.is_empty() || resolved.len() > MAX_CROSS_PROJECT_TARGETS {
                return Ok(Err(Failure::Input("Invalid projects parameter.").into()));
            }
            Ok(Ok(resolved))
        }
    }
}

#[derive(Deserialize)]
struct LibrarySearchParams {
    #[serde(default)]
    projects: Option<String>,
    #[serde(default)]
    q: String,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    expand_links: Option<bool>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(rename = "type", default)]
    note_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    updated_after: Option<String>,
    #[serde(default)]
    access_tier: Option<String>,
}

async fn library_search(
    State(w): State<Workspace>,
    headers: HeaderMap,
    Query(input): Query<LibrarySearchParams>,
) -> Result<Json<Value>, ApiError> {
    let started = std::time::Instant::now();
    if input.q.chars().count() > 256 {
        return Err(Failure::Input("Use at most 256 search characters.").into());
    }
    let filters = frontmatter::MetadataFilter::from_http_params(
        input.domain,
        input.note_type,
        input.status,
        input.owner,
        input.tags,
        input.updated_after,
        input.access_tier,
    );
    filters
        .validate()
        .map_err(|msg| Failure::Rejected("invalid_params".into(), msg))?;
    let actor = actor_from_headers(&headers);
    let query_for_log = input.q.clone();
    let (query_vec, embed_ms) = if input.q.trim().is_empty() {
        (embedder::QueryVector::Disabled, None)
    } else {
        let emb: Option<&dyn embedder::Embedder> = embedder::configured_embedder().map(|e| e as _);
        let t0 = std::time::Instant::now();
        let qv = embedder::embed_query(emb, input.q.trim()).await;
        let ms = match &qv {
            embedder::QueryVector::Disabled => None,
            embedder::QueryVector::Vector { .. } | embedder::QueryVector::Degraded { .. } => {
                Some(t0.elapsed().as_millis().min(i64::MAX as u128) as i64)
            }
        };
        (qv, ms)
    };
    let permit = w
        .history
        .queued_reader_slot()
        .await
        .ok_or(ApiError::Journal(crate::history_http::Error::ReadersFull))?;
    let history = w.history.clone();
    let opts = retrieval::SearchOptions {
        limit: input.limit.unwrap_or(retrieval::DEFAULT_SEARCH_LIMIT),
        expand_links: input.expand_links.unwrap_or(true),
        filters,
    };
    let q = input.q;
    let projects_spec = input.projects;
    let outcome = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        history.read_snapshot(|db| {
            let targets = match resolve_operator_http_projects(db, projects_spec.as_deref())? {
                Ok(t) => t,
                Err(err) => return Ok(Err(err)),
            };
            if targets.is_empty() {
                return Ok(Ok((
                    json!({"hits": [], "projects": [], "meta": {"confidence": "weak", "degraded": [], "vector_coverage": {"indexed": 0, "total": 0}}}),
                    Vec::new(),
                )));
            }
            let (res, tel) = retrieval::search_projects_with_vector(
                db,
                &targets,
                &q,
                opts,
                &query_vec,
                Some(history.note_vectors()),
            )?;
            Ok(Ok((json!(res), tel)))
        })
    })
    .await
    .map_err(|_| ApiError::Storage(StoreError))?;
    let (payload, per_project) = match outcome {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => return Err(err),
        Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            return Err(ApiError::Journal(crate::history_http::Error::ReadBusy));
        }
        Err(error) => return Err(StoreError::from(error).into()),
    };
    let latency_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let ts = now();
    let events: Vec<stats::OwnedNoteEvent> = per_project
        .into_iter()
        .map(|tel| stats::OwnedNoteEvent {
            project: tel.project,
            event_type: "search",
            actor_name: actor.clone(),
            note_id: None,
            query_text: Some(query_for_log.clone()),
            confidence: Some(tel.confidence.as_str().to_owned()),
            hit_count: Some(tel.hit_count as i64),
            latency_ms: Some(latency_ms),
            degraded: stats::encode_degraded(&tel.degraded),
            vector_ms: combine_vector_ms(embed_ms, tel.vector_scan_ms),
            created_ms: ts,
        })
        .collect();
    stats::record_events_best_effort(w.history.clone(), events).await;
    Ok(Json(payload))
}

#[derive(Deserialize)]
struct LibraryListParams {
    #[serde(default)]
    projects: Option<String>,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(rename = "type", default)]
    note_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    updated_after: Option<String>,
    #[serde(default)]
    access_tier: Option<String>,
}

async fn library_list(
    State(w): State<Workspace>,
    Query(input): Query<LibraryListParams>,
) -> Result<Json<Value>, ApiError> {
    if let Some(ref p) = input.prefix
        && (p.chars().count() > 256 || p.contains('\0'))
    {
        return Err(Failure::Input("Use at most 256 prefix characters.").into());
    }
    let filters = frontmatter::MetadataFilter::from_http_params(
        input.domain,
        input.note_type,
        input.status,
        input.owner,
        input.tags,
        input.updated_after,
        input.access_tier,
    );
    filters
        .validate()
        .map_err(|msg| Failure::Rejected("invalid_params".into(), msg))?;
    let permit = w
        .history
        .queued_reader_slot()
        .await
        .ok_or(ApiError::Journal(crate::history_http::Error::ReadersFull))?;
    let history = w.history.clone();
    let projects_spec = input.projects;
    let prefix = input.prefix;
    let limit = input.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    let offset = input.offset.unwrap_or(0);
    let outcome = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        history.read_snapshot(|db| {
            let targets = match resolve_operator_http_projects(db, projects_spec.as_deref())? {
                Ok(t) => t,
                Err(err) => return Ok(Err(err)),
            };
            let res = list_notes_multi(db, &targets, prefix.as_deref(), &filters, limit, offset)?;
            Ok(Ok(res))
        })
    })
    .await
    .map_err(|_| ApiError::Storage(StoreError))?;
    match outcome {
        Ok(Ok(res)) => Ok(Json(res)),
        Ok(Err(err)) => Err(err),
        Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            Err(ApiError::Journal(crate::history_http::Error::ReadBusy))
        }
        Err(error) => Err(StoreError::from(error).into()),
    }
}

#[derive(Deserialize)]
struct LibraryContextPackParams {
    #[serde(default)]
    projects: Option<String>,
    #[serde(default)]
    q: String,
    #[serde(default)]
    max_chars: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    expand_links: Option<bool>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(rename = "type", default)]
    note_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    updated_after: Option<String>,
    #[serde(default)]
    access_tier: Option<String>,
}

async fn library_context_pack(
    State(w): State<Workspace>,
    headers: HeaderMap,
    Query(input): Query<LibraryContextPackParams>,
) -> Result<Json<Value>, ApiError> {
    let started = std::time::Instant::now();
    if !bounded(&input.q, 256) {
        return Err(Failure::Input("Use a query of 1–256 characters.").into());
    }
    let filters = frontmatter::MetadataFilter::from_http_params(
        input.domain,
        input.note_type,
        input.status,
        input.owner,
        input.tags,
        input.updated_after,
        input.access_tier,
    );
    filters
        .validate()
        .map_err(|msg| Failure::Rejected("invalid_params".into(), msg))?;
    let actor = actor_from_headers(&headers);
    let query_for_log = input.q.clone();
    let emb: Option<&dyn embedder::Embedder> = embedder::configured_embedder().map(|e| e as _);
    let t0 = std::time::Instant::now();
    let query_vec = embedder::embed_query(emb, input.q.trim()).await;
    let embed_ms = match &query_vec {
        embedder::QueryVector::Disabled => None,
        embedder::QueryVector::Vector { .. } | embedder::QueryVector::Degraded { .. } => {
            Some(t0.elapsed().as_millis().min(i64::MAX as u128) as i64)
        }
    };
    let permit = w
        .history
        .queued_reader_slot()
        .await
        .ok_or(ApiError::Journal(crate::history_http::Error::ReadersFull))?;
    let history = w.history.clone();
    let q = input.q;
    let projects_spec = input.projects;
    let max_chars = input
        .max_chars
        .unwrap_or(DEFAULT_CONTEXT_PACK_CHARS)
        .clamp(MIN_CONTEXT_PACK_CHARS, MAX_CONTEXT_PACK_CHARS);
    let limit = input
        .limit
        .unwrap_or(DEFAULT_CONTEXT_PACK_LIMIT)
        .clamp(1, MAX_CONTEXT_PACK_LIMIT);
    let expand = input.expand_links.unwrap_or(true);
    let outcome = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        history.read_snapshot(|db| {
            let targets = match resolve_operator_http_projects(db, projects_spec.as_deref())? {
                Ok(t) => t,
                Err(err) => return Ok(Err(err)),
            };
            if targets.is_empty() {
                return Ok(Ok((
                    json!({"projects": [], "query": q, "max_chars": max_chars, "total_chars": 0, "items": [], "meta": {"confidence": "weak", "degraded": [], "vector_coverage": {"indexed": 0, "total": 0}}}),
                    Vec::new(),
                )));
            }
            let pack = context_pack_multi_with_telemetry(
                db,
                &targets,
                &q,
                max_chars,
                limit,
                expand,
                &filters,
                &query_vec,
                Some(history.note_vectors()),
            )?;
            Ok(Ok(pack))
        })
    })
    .await
    .map_err(|_| ApiError::Storage(StoreError))?;
    let (pack, per_project) = match outcome {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => return Err(err),
        Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            return Err(ApiError::Journal(crate::history_http::Error::ReadBusy));
        }
        Err(error) => return Err(StoreError::from(error).into()),
    };
    let latency_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let ts = now();
    let events: Vec<stats::OwnedNoteEvent> = per_project
        .into_iter()
        .map(|tel| stats::OwnedNoteEvent {
            project: tel.project,
            event_type: "context_pack",
            actor_name: actor.clone(),
            note_id: None,
            query_text: Some(query_for_log.clone()),
            confidence: Some(tel.confidence.as_str().to_owned()),
            hit_count: Some(tel.hit_count as i64),
            latency_ms: Some(latency_ms),
            degraded: stats::encode_degraded(&tel.degraded),
            vector_ms: combine_vector_ms(embed_ms, tel.vector_scan_ms),
            created_ms: ts,
        })
        .collect();
    stats::record_events_best_effort(w.history.clone(), events).await;
    Ok(Json(pack))
}

#[derive(Default, Deserialize)]
struct StatsParams {
    #[serde(default)]
    days: Option<i64>,
}

async fn project_stats_handler(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    Query(input): Query<StatsParams>,
) -> Result<Json<Value>, ApiError> {
    let days = input.days.unwrap_or(stats::DEFAULT_STATS_DAYS);
    in_project(&w, project, false, |db| {
        stats::project_stats(db, project, days, now()).map_err(|e| StoreError::from(e).into())
    })
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReindexInput {
    #[serde(default)]
    batch_size: Option<usize>,
    #[serde(default)]
    max_notes: Option<usize>,
    #[serde(default)]
    force: bool,
}

async fn reindex(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let input: ReindexInput = if body.is_empty() {
        ReindexInput::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|_| Failure::Input("Invalid reindex parameters."))?
    };
    {
        let db = w.history.reader().map_err(StoreError::from)?;
        if projects::one(&db, project)
            .map_err(StoreError::from)?
            .is_none()
        {
            return Err(ApiError::NotFound);
        }
    }
    let emb: Option<&dyn embedder::Embedder> = embedder::configured_embedder().map(|e| e as _);
    let opts = ReindexOptions {
        batch_size: input.batch_size.unwrap_or(32),
        max_notes: input.max_notes.unwrap_or(256),
        force: input.force,
    };
    let receipt = reindex_project(&w.history, project, emb, opts).await?;
    Ok(Json(receipt))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactInput {
    #[serde(default)]
    older_than_ms: Option<i64>,
    #[serde(default)]
    older_than_secs: Option<u64>,
    #[serde(default = "default_true")]
    optimize_fts: bool,
}


async fn compact(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let input: CompactInput = if body.is_empty() {
        CompactInput {
            older_than_ms: None,
            older_than_secs: None,
            optimize_fts: true,
        }
    } else {
        serde_json::from_slice(&body)
            .map_err(|_| Failure::Input("Invalid compact parameters."))?
    };
    let cutoff_ms = match (input.older_than_ms, input.older_than_secs) {
        (Some(ms), _) => Some(ms),
        (None, Some(secs)) => {
            let delta = i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000);
            Some(now().saturating_sub(delta))
        }
        (None, None) => None,
    };
    let mut purged_any = false;
    let res = in_project(&w, project, true, |db| {
        let receipt = compact_archived_notes(db, project, cutoff_ms, input.optimize_fts)
            .map_err(StoreError::from)?;
        purged_any = receipt["purged_revisions"].as_u64().unwrap_or(0) > 0;
        Ok(receipt)
    })?;
    if purged_any {
        w.history.note_vectors().invalidate_project(project);
    }
    Ok(res)
}

async fn export(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    in_project(&w, project, false, |db| {
        let proj = projects::one(db, project)
            .map_err(StoreError::from)?
            .ok_or(ApiError::NotFound)?;
        let files = export_project_markdown(db, project).map_err(StoreError::from)?;
        Ok(json!({
            "project": project,
            "project_name": proj.name(),
            "count": files.len(),
            "files": files,
        }))
    })
}

async fn get_policy(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    in_project(&w, project, false, |db| {
        let enabled = is_auto_approve_enabled(db, project).map_err(StoreError::from)?;
        Ok(json!({
            "project": project,
            "auto_approve_trusted_bots": enabled,
        }))
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyInput {
    auto_approve_trusted_bots: bool,
}

async fn set_policy(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    Json(input): Json<PolicyInput>,
) -> Result<Json<Value>, ApiError> {
    in_project(&w, project, true, |db| {
        set_auto_approve_policy(db, project, input.auto_approve_trusted_bots)
            .map_err(StoreError::from)?
            .ok_or(ApiError::NotFound)
    })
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
    headers: HeaderMap,
    Query(q): Query<Version>,
) -> Result<Json<Value>, ApiError> {
    let started = std::time::Instant::now();
    let actor = actor_from_headers(&headers);
    let res = in_project(&w, project, false, |db| {
        super::get(db, project, note, q.revision, q.include_archived)
            .map_err(StoreError::from)?
            .ok_or(ApiError::NotFound)
    })?;
    let latency_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    stats::record_event_best_effort(
        w.history.clone(),
        stats::OwnedNoteEvent {
            project,
            event_type: "read",
            actor_name: actor,
            note_id: Some(note),
            query_text: None,
            confidence: None,
            hit_count: None,
            latency_ms: Some(latency_ms),
            degraded: None,
            vector_ms: None,
            created_ms: now(),
        },
    )
    .await;
    Ok(res)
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
    headers: HeaderMap,
    Json(input): Json<ArchiveInput>,
) -> Result<Json<Value>, ApiError> {
    let started = std::time::Instant::now();
    let actor = actor_from_headers(&headers);
    let mut unarchived_proposal: Option<i64> = None;
    let res = in_project(&w, project, true, |db| {
        let ts = now();
        let out = archive_note(db, project, note, input.archived, ts)
            .map_err(StoreError::from)?
            .ok_or(ApiError::NotFound)?;
        if !input.archived {
            unarchived_proposal = db
                .query_row(
                    "SELECT proposal FROM current_project_notes WHERE project=?1 AND note=?2",
                    params![project, note],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
        }
        let _ = stats::record_event(
            db,
            &stats::OwnedNoteEvent {
                project,
                event_type: "archive",
                actor_name: actor.clone(),
                note_id: Some(note),
                query_text: None,
                confidence: None,
                hit_count: None,
                latency_ms: Some(started.elapsed().as_millis().min(i64::MAX as u128) as i64),
                degraded: None,
                vector_ms: None,
                created_ms: ts,
            },
        );
        Ok(out)
    })?;
    w.history.note_vectors().invalidate_project(project);
    if let Some(proposal) = unarchived_proposal {
        spawn_background_embed(w.history.clone(), project, vec![proposal]);
    }
    Ok(res)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkImportRequest {
    items: Vec<BulkImportItem>,
}

async fn import_notes(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    headers: HeaderMap,
    Json(input): Json<BulkImportRequest>,
) -> Result<Json<Value>, ApiError> {
    let started = std::time::Instant::now();
    let actor = actor_from_headers(&headers);
    let mut imported_proposals = Vec::new();
    let res = in_project(&w, project, true, |db| {
        let ts = now();
        let (receipt, proposals) = bulk_import(db, project, &input.items, ts)
            .map_err(StoreError::from)?
            .map_err(|err| match err {
                ImportError::Input(msg) => {
                    Failure::Rejected("invalid_params".into(), msg).into()
                }
                ImportError::Conflict(msg) => ApiError::Conflict(msg),
            })?;
        let elapsed_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
        if !proposals.is_empty() {
            if proposals.len() <= MAX_PER_NOTE_IMPORT_EVENTS {
                for &note_id in &proposals {
                    let _ = stats::record_event(
                        db,
                        &stats::OwnedNoteEvent {
                            project,
                            event_type: "import",
                            actor_name: actor.clone(),
                            note_id: Some(note_id),
                            query_text: None,
                            confidence: None,
                            hit_count: Some(1),
                            latency_ms: Some(elapsed_ms),
                            degraded: None,
                            vector_ms: None,
                            created_ms: ts,
                        },
                    );
                }
            } else {
                let _ = stats::record_event(
                    db,
                    &stats::OwnedNoteEvent {
                        project,
                        event_type: "import",
                        actor_name: actor.clone(),
                        note_id: None,
                        query_text: None,
                        confidence: None,
                        hit_count: Some(proposals.len() as i64),
                        latency_ms: Some(elapsed_ms),
                        degraded: None,
                        vector_ms: None,
                        created_ms: ts,
                    },
                );
            }
        }
        imported_proposals = proposals;
        Ok(receipt)
    })?;
    if !imported_proposals.is_empty() {
        w.history.note_vectors().invalidate_project(project);
        spawn_background_embed(w.history.clone(), project, imported_proposals);
    }
    Ok(res)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncRequest {
    dir: String,
    #[serde(default)]
    access_tier: Option<String>,
    #[serde(default)]
    exclude_prefixes: Vec<String>,
    #[serde(default)]
    include_index: bool,
    #[serde(default)]
    dry_run: bool,
}

async fn sync_notes(
    State(w): State<Workspace>,
    Path(project): Path<i64>,
    headers: HeaderMap,
    Json(input): Json<SyncRequest>,
) -> Result<Json<Value>, ApiError> {
    let started = std::time::Instant::now();
    // Verify project existence BEFORE probing disk so unknown projects return 404 immediately.
    let permit = w
        .history
        .queued_reader_slot()
        .await
        .ok_or(ApiError::Journal(crate::history_http::Error::ReadersFull))?;
    let history = w.history.clone();
    let project_exists = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        history.read_snapshot(|db| Ok(projects::one(db, project)?.is_some()))
    })
    .await
    .map_err(|_| ApiError::Storage(StoreError))?;
    match project_exists {
        Ok(true) => {}
        Ok(false) => return Err(ApiError::NotFound),
        Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            return Err(ApiError::Journal(crate::history_http::Error::ReadBusy));
        }
        Err(error) => return Err(StoreError::from(error).into()),
    }

    let actor = actor_from_headers(&headers);
    let dry_run = input.dry_run;
    let opts = sync::SyncOptions {
        dir: PathBuf::from(input.dir),
        access_tier: input.access_tier,
        exclude_prefixes: input.exclude_prefixes,
        include_index: input.include_index,
        dry_run,
    };
    let scanned = tokio::task::spawn_blocking(move || sync::scan_directory(&opts))
        .await
        .map_err(|_| ApiError::Storage(StoreError))?
        .map_err(|err| match err {
            sync::SyncError::InvalidInput(msg) | sync::SyncError::Io(msg) => {
                ApiError::from(Failure::Rejected("invalid_params".into(), msg))
            }
            sync::SyncError::Db(db_err) => StoreError::from(db_err).into(),
        })?;

    let mut changed_proposals = Vec::new();
    let mut mutated = false;
    let res = in_project(&w, project, !dry_run, |db| {
        let ts = now();
        let outcome =
            sync::apply_scanned_sync(db, project, &scanned, ts).map_err(|err| match err {
                sync::SyncError::InvalidInput(msg) | sync::SyncError::Io(msg) => {
                    ApiError::from(Failure::Rejected("invalid_params".into(), msg))
                }
                sync::SyncError::Db(db_err) => StoreError::from(db_err).into(),
            })?;
        let elapsed_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
        if outcome.mutated {
            let changed_count =
                (outcome.report.inserted + outcome.report.updated + outcome.report.archived) as i64;
            let _ = stats::record_event(
                db,
                &stats::OwnedNoteEvent {
                    project,
                    event_type: "import",
                    actor_name: actor.clone(),
                    note_id: None,
                    query_text: None,
                    confidence: None,
                    hit_count: Some(changed_count),
                    latency_ms: Some(elapsed_ms),
                    degraded: None,
                    vector_ms: None,
                    created_ms: ts,
                },
            );
        }
        mutated = outcome.mutated;
        changed_proposals = outcome.changed_proposals;
        Ok(json!(outcome.report))
    })?;
    if mutated {
        w.history.note_vectors().invalidate_project(project);
        if !changed_proposals.is_empty() {
            spawn_background_embed(w.history.clone(), project, changed_proposals);
        }
    }
    Ok(res)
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
    headers: HeaderMap,
    Json(input): Json<Decision>,
) -> Result<Json<Value>, ApiError> {
    let actor = actor_from_headers(&headers);
    let res = in_project(&w, project, true, |db| {
        review_as(db, project, id, input.approve, now(), &actor)
            .map_err(StoreError::from)?
            .map_err(|why| match why {
                ReviewError::Missing => ApiError::NotFound,
                ReviewError::Conflict(msg) => ApiError::Conflict(msg),
                ReviewError::SecretRejected(msg) => {
                    Failure::Rejected("invalid_params".into(), msg).into()
                }
            })
    })?;
    if input.approve {
        w.history.note_vectors().invalidate_project(project);
        spawn_background_embed(w.history.clone(), project, vec![id]);
    }
    Ok(res)
}
