use super::{auth::Node, *};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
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
        // Both identities are read-only. Future execution routes must require separate grants.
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
        .fallback(|| async { error(StatusCode::NOT_FOUND, "unknown_endpoint") })
        .with_state(conn.node.clone())
        .layer(middleware::from_fn_with_state(conn, guard))
}

async fn connection(node: Arc<Node>, tcp: tokio::net::TcpStream, addr: SocketAddr) -> Result<()> {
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

pub(super) async fn serve(listener: TcpListener, node: Node) -> Result<()> {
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
