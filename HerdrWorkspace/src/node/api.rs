use super::{auth::Node, *};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Arc, time::Instant};
use tokio::{net::TcpListener, time::timeout};

fn error(code: StatusCode, kind: &str) -> Response {
    (code, Json(json!({"error":kind,"protocol":1}))).into_response()
}

async fn hello(State(node): State<Arc<Node>>) -> Json<Value> {
    Json(node.hello())
}
async fn telemetry(State(node): State<Arc<Node>>) -> Response {
    match node.sample().await {
        Ok(value) => Json(value).into_response(),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "sample_unavailable"),
    }
}

#[derive(Clone)]
struct Connection {
    node: Arc<Node>,
    addr: SocketAddr,
    pin: String,
}

async fn guard(State(conn): State<Connection>, req: Request, next: Next) -> Response {
    let start = Instant::now();
    let node = &conn.node;
    let role = node.authorize(conn.addr, &conn.pin).await;
    let response = if role.is_err() {
        error(StatusCode::FORBIDDEN, "identity_denied")
    } else if !matches!(
        req.uri().path(),
        "/v1/hello" | "/v1/health" | "/v1/telemetry"
    ) {
        if matches!(role, Ok("coordinator")) {
            next.run(req).await
        } else {
            error(StatusCode::FORBIDDEN, "coordinator_required")
        }
    } else if req.method() != axum::http::Method::GET {
        error(StatusCode::METHOD_NOT_ALLOWED, "get_only")
    } else if req.uri().query().is_some()
        || req.headers().contains_key("transfer-encoding")
        || req
            .headers()
            .get("content-length")
            .is_some_and(|n| n != "0")
    {
        error(StatusCode::BAD_REQUEST, "empty_request_required")
    } else {
        next.run(req).await
    };
    let ms = start.elapsed().as_millis();
    node.counters.record(ms);
    eprintln!(
        "{}",
        json!({"node":node.policy.node_id,"actor":role.unwrap_or("unknown"),"pin":conn.pin,
        "policy":node.revision,"status":response.status().as_u16(),"duration_ms":ms})
    );
    response
}

fn routes(conn: Connection) -> Router {
    Router::new()
        .route("/v1/hello", get(hello))
        .route("/v1/health", get(hello))
        .route("/v1/telemetry", get(telemetry))
        .route("/v1/projects/{id}/{op}", post(endpoint))
        .route(
            "/v1/jobs",
            post(endpoint).get(|| async { error(StatusCode::NOT_FOUND, "unknown_endpoint") }),
        )
        .route("/v1/jobs/{id}", get(endpoint))
        .route("/v1/jobs/{id}/events", get(endpoint))
        .route("/v1/jobs/{id}/result", get(endpoint))
        .route("/v1/jobs/{id}/cancel", post(endpoint))
        .route("/v1/leases/{op}", post(endpoint))
        .fallback(|| async { error(StatusCode::NOT_FOUND, "unknown_endpoint") })
        .with_state(conn.node.clone())
        .layer(middleware::from_fn_with_state(conn, guard))
}

async fn connection(node: Arc<Node>, tcp: tokio::net::TcpStream, addr: SocketAddr) -> Result<()> {
    // Small TLS records (including job IDs) should not wait for a delayed ACK.
    tcp.set_nodelay(true)?;
    let tls = timeout(Duration::from_secs(5), node.tls.accept(tcp)).await??;
    let leaf = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .ok_or("no client certificate")?;
    let pin = node.client_pin(leaf)?;
    let router = routes(Connection { node, addr, pin });
    hyper::server::conn::http1::Builder::new()
        .max_headers(32)
        .max_buf_size(16384)
        .serve_connection(TokioIo::new(tls), TowerToHyperService::new(router))
        .await?;
    Ok(())
}

pub(super) async fn serve(listener: TcpListener, mut node: Node) -> Result<()> {
    node.ledger = Some(jobs::initialize(&node)?);
    let node = Arc::new(node);
    let slots = Arc::new(tokio::sync::Semaphore::new(32));
    loop {
        let permit = slots.clone().acquire_owned().await?;
        let (tcp, addr) = listener.accept().await?;
        let node = node.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if !matches!(
                timeout(Duration::from_secs(60), connection(node.clone(), tcp, addr)).await,
                Ok(Ok(()))
            ) {
                node.counters.transport_error();
            }
        });
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Envelope {
    request_id: String,
    workspace: String,
    principal: String,
    pub project_id: String,
    policy_sha256: String,
    pub deadline: u64,
    body_sha256: String,
    pub payload: Value,
}

fn owner_key(workspace: &str, principal: &str, project: &str) -> String {
    json!([workspace, principal, project]).to_string()
}

fn read_owner(req: &Request) -> Option<String> {
    let header = |name: &str| {
        let mut values = req.headers().get_all(name).iter();
        let value = std::str::from_utf8(values.next()?.as_bytes()).ok()?;
        (values.next().is_none() && auth::valid_id(value) && value.len() <= 256).then_some(value)
    };
    Some(owner_key(
        header("x-workspace")?,
        header("x-principal")?,
        header("x-project-id")?,
    ))
}

impl Envelope {
    pub fn owner(&self) -> String {
        owner_key(&self.workspace, &self.principal, &self.project_id)
    }
}

#[derive(Debug)]
struct Conflict(&'static str);
impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Conflict {}
pub(super) fn conflict(kind: &'static str) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(Conflict(kind))
}

async fn endpoint(State(node): State<Arc<Node>>, req: Request) -> Response {
    let path = req.uri().path().to_owned();
    let get = req.method() == axum::http::Method::GET;
    if !get && req.method() != axum::http::Method::POST {
        return error(StatusCode::METHOD_NOT_ALLOWED, "invalid_method");
    }
    let cursor = req
        .uri()
        .query()
        .map(|q| q.strip_prefix("after_seq=").unwrap_or("").to_owned())
        .or_else(|| {
            req.headers()
                .get("last-event-id")
                .map(|v| v.to_str().unwrap_or("").to_owned())
        });
    if cursor.is_some() && !path.ends_with("/events") {
        return error(StatusCode::BAD_REQUEST, "unexpected_cursor");
    }
    let owner = read_owner(&req);
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), 1024 * 1024).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "body_limit");
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value> {
        node.current()?;
        let parts: Vec<_> = path.split('/').skip(2).collect();
        if get {
            if !bytes.is_empty() {
                return Err("unexpected body".into());
            }
            let id = *parts.get(1).ok_or("missing job")?;
            let owner = owner.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            return jobs::lookup(
                &jobs::db(&node.dir)?,
                id,
                &owner,
                parts.get(2).copied(),
                cursor.unwrap_or_else(|| "0".into()).parse()?,
            );
        }
        let env: Envelope = serde_json::from_slice(&bytes)?;
        mutate(&node, &parts, env)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(e)) => {
            if let Some(c) = e.downcast_ref::<Conflict>() {
                error(StatusCode::CONFLICT, c.0)
            } else if matches!(
                e.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::QueryReturnedNoRows)
            ) {
                error(StatusCode::NOT_FOUND, "not_found")
            } else if e.is::<rusqlite::Error>() {
                error(StatusCode::SERVICE_UNAVAILABLE, "ledger_unavailable")
            } else {
                error(StatusCode::BAD_REQUEST, "request_rejected")
            }
        }
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "internal"),
    }
}

pub(super) fn mutate(node: &Node, route: &[&str], env: Envelope) -> Result<Value> {
    use rusqlite::{OptionalExtension, TransactionBehavior, params};
    if [
        &env.workspace,
        &env.principal,
        &env.project_id,
        &env.request_id,
    ]
    .iter()
    .any(|id| !auth::valid_id(id) || id.len() > 256)
        || env.policy_sha256 != node.revision
        || env.deadline <= now()
        || !env.payload.is_object()
        || env.body_sha256 != digest(&serde_json::to_vec(&env.payload)?)
    {
        return Err("invalid envelope".into());
    }
    let configured = node.policy.projects.get(&env.project_id);
    let project = || configured.ok_or(rusqlite::Error::QueryReturnedNoRows);
    if !matches!(route, ["jobs", _, "cancel"] | ["leases", "release"]) {
        project()?;
    }
    let owner = env.owner();
    let binding = digest(&serde_json::to_vec(&(
        route,
        &owner,
        &env.policy_sha256,
        &env.body_sha256,
    ))?);
    eprintln!(
        "{}",
        json!({"node":node.policy.node_id,"actor":env.principal,"workspace":env.workspace,"project":env.project_id,"request":env.request_id,"digest":env.body_sha256})
    );
    if let ["projects", id, op] = route {
        if *id != env.project_id {
            return Err("project mismatch".into());
        }
        if matches!(*op, "check" | "read") {
            return projects::file(
                project()?.root()?,
                op,
                env.payload,
                |_, _, _| unreachable!(),
            );
        }
    }
    let lock = if matches!(route, ["projects", _, "write" | "edit" | "run"] | ["jobs"]) {
        Some(project()?.lock.lock().map_err(|_| "project unavailable")?)
    } else {
        None
    };
    let ledger = node.ledger.as_ref().ok_or("ledger unavailable")?;
    let mut writer = ledger.writer(&node.dir)?;
    let mut fallback;
    let db = match writer.as_deref_mut() {
        Some(db) => db,
        None => {
            fallback = jobs::db(&node.dir)?;
            &mut fallback
        }
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    node.current()?;
    if env.deadline <= now() {
        return Err("expired".into());
    }
    let receipt = tx
        .query_row(
            "SELECT binding,response FROM requests WHERE id=?",
            [&env.request_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    if let Some((key, value)) = &receipt {
        if key != &binding {
            return Err(conflict("request_id_reused"));
        }
        if let Some(value) = value {
            drop(tx);
            if let ["jobs", id, "cancel"] = route {
                jobs::wait_for_stop(db, id)?;
            }
            return Ok(serde_json::from_str(value)?);
        }
    }
    if let ["projects", _, op @ ("write" | "edit")] = route {
        jobs::require_idle(&tx, &env.project_id)?;
        let project = project()?;
        let result = if receipt.is_some() {
            let (path, sha, planned): (String, String, String) = tx.query_row(
                "SELECT rel_path,target_sha256,planned_response FROM mutations
                WHERE request_id=? AND body_sha256=? AND project_id=? AND state='pending'",
                params![env.request_id, env.body_sha256, env.project_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            project
                .root()
                .and_then(|root| projects::verify_target(root, &path, &sha))
                .map_err(|_| conflict("mutation_uncertain"))?;
            tx.commit()?;
            serde_json::from_str(&planned)?
        } else {
            projects::file(project.root()?, op, env.payload, |path, before, planned| {
                tx.execute(
                    "INSERT INTO requests(id,binding) VALUES(?,?)",
                    params![env.request_id, binding],
                )?;
                tx.execute(
                    "INSERT INTO mutations(request_id,body_sha256,project_id,rel_path,
                        before_sha256,target_sha256,planned_response,state)
                     VALUES(?,?,?,?,?,?,?,'pending')",
                    params![
                        env.request_id,
                        env.body_sha256,
                        env.project_id,
                        path,
                        before,
                        planned["sha256"].as_str(),
                        planned.to_string()
                    ],
                )?;
                tx.commit()?;
                Ok(())
            })?
        };
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "UPDATE mutations SET state='committed' WHERE request_id=? AND state='pending'",
            [&env.request_id],
        )? != 1
            || tx.execute(
                "UPDATE requests SET response=? WHERE id=? AND response IS NULL",
                params![result.to_string(), env.request_id],
            )? != 1
        {
            return Err(conflict("mutation_uncertain"));
        }
        tx.commit()?;
        return Ok(result);
    }
    let mut launch = None;
    let mut cancel = None;
    let result = match route {
        ["projects", _, "run"] | ["jobs"] => {
            let job = jobs::reserve(&tx, node, &env, project()?)?;
            let handle = json!({"job_id":job.id});
            launch = Some(job);
            handle
        }
        ["jobs", id, "cancel"] if env.payload == json!({}) => {
            if tx.execute(
                "UPDATE jobs SET cancel=1 WHERE id=? AND owner=?",
                params![id, owner],
            )? != 1
            {
                return Err(rusqlite::Error::QueryReturnedNoRows.into());
            }
            cancel = Some(*id);
            json!({"job_id":id,"cancel_requested":true})
        }
        ["leases", op] => leases::apply(&tx, node, &env, op)?,
        _ => return Err("invalid route".into()),
    };
    tx.execute(
        "INSERT INTO requests VALUES(?,?,?)",
        params![env.request_id, binding, result.to_string()],
    )?;
    if let Some(job) = launch {
        let pending = jobs::start(tx, job)?;
        drop(lock);
        pending.release(db)?;
        return Ok(result);
    }
    tx.commit()?;
    drop(lock);
    if let Some(id) = cancel {
        jobs::wait_for_stop(db, id)?;
    }
    Ok(result)
}
