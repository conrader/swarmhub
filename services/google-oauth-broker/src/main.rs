use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Query, Request, State},
    http::{HeaderMap, StatusCode as Status, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use reqwest::{Client, Url};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeSet, HashMap},
    env,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Broker {
    id: String,
    secret: String,
    key: hmac::Key,
    callback: String,
    token_url: String,
    http: Client,
    limits: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}
type App = Arc<Broker>;
const BAD: Status = Status::BAD_REQUEST;

fn required(name: &str) -> String {
    env::var(name)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| panic!("Missing {name}"))
}

#[tokio::main]
async fn main() {
    let origin = required("PUBLIC_ORIGIN");
    let url = Url::parse(&origin).expect("Invalid public origin");
    assert!(
        url.scheme() == "https" && url.origin().ascii_serialization() == origin,
        "Expected HTTPS origin"
    );
    let signing = required("STATE_HMAC_SECRET");
    assert!(signing.len() >= 32, "Signing key too short");
    let app = Arc::new(Broker {
        id: required("GOOGLE_CLIENT_ID"),
        secret: required("GOOGLE_CLIENT_SECRET"),
        key: hmac::Key::new(hmac::HMAC_SHA256, signing.as_bytes()),
        callback: format!("{origin}/v1/google/oauth/callback"),
        token_url: "https://oauth2.googleapis.com/token".into(),
        http: Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap(),
        limits: Mutex::default(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:9417")
        .await
        .unwrap();
    axum::serve(
        listener,
        routes(app).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .unwrap();
}

fn routes(app: App) -> Router {
    Router::new()
        .route("/healthz", get(|| async { Json(json!({"ok":true})) }))
        .route("/v1/google/oauth/start", get(start))
        .route("/v1/google/oauth/callback", get(callback))
        .route(
            "/v1/google/oauth/token",
            post(token)
                .layer(DefaultBodyLimit::max(16384))
                .layer(middleware::from_fn_with_state(app.clone(), limit)),
        )
        .layer(middleware::from_fn(|req: Request, next: Next| async move {
            let mut res = next.run(req).await;
            res.headers_mut()
                .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            res.headers_mut()
                .insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
            res
        }))
        .with_state(app)
}

// Only the local Caddy instance can reach this listener. It overwrites X-Real-IP.
async fn limit(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Result<Response, Status> {
    let ip = client_ip(req.headers()).unwrap_or(peer.ip());
    {
        let mut map = app.limits.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
        if map.len() >= 8192 && !map.contains_key(&ip) {
            map.retain(|_, (since, _)| since.elapsed().as_secs() < 60);
            if map.len() >= 8192 {
                return Err(Status::TOO_MANY_REQUESTS);
            }
        }
        let entry = map.entry(ip).or_insert((Instant::now(), 0));
        if entry.0.elapsed().as_secs() >= 60 {
            *entry = (Instant::now(), 0)
        }
        if entry.1 >= 60 {
            return Err(Status::TOO_MANY_REQUESTS);
        }
        entry.1 += 1;
    }
    Ok(next.run(req).await)
}
fn client_ip(headers: &HeaderMap) -> Option<IpAddr> {
    headers.get("x-real-ip")?.to_str().ok()?.parse().ok()
}

fn loopback(raw: &str) -> Result<Url, Status> {
    let (port, path) = raw
        .strip_prefix("http://127.0.0.1:")
        .and_then(|s| s.split_once('/'))
        .ok_or(BAD)?;
    if !port.bytes().all(|b| b.is_ascii_digit())
        || port.parse::<u16>().unwrap_or(0) == 0
        || !["google", "gmail", "gdrive", "gcal"]
            .iter()
            .any(|name| path == format!("api/integrations/{name}/oauth/callback"))
    {
        return Err(BAD);
    }
    Url::parse(raw).map_err(|_| BAD)
}

// Each supported scope set identifies exactly one service, including on
// the shared loopback route where the path cannot identify the connector.
fn approved_service(scope: &str) -> Result<&'static str, Status> {
    if scope.len() > 512 {
        return Err(BAD);
    }
    let mut names = Vec::new();
    for s in scope.split_ascii_whitespace() {
        names.push(
            s.strip_prefix("https://www.googleapis.com/auth/")
                .ok_or(BAD)?,
        );
    }
    names.sort_unstable();
    match names.as_slice() {
        ["gmail.readonly", "userinfo.email"]
        | ["gmail.readonly", "gmail.send", "userinfo.email"]
        | ["gmail.compose", "gmail.readonly", "gmail.send", "userinfo.email"] => Ok("gmail"),
        ["drive" | "drive.readonly", "userinfo.email"] => Ok("gdrive"),
        ["calendar.readonly", "userinfo.email"]
        | ["calendar.events", "calendar.readonly", "userinfo.email"] => Ok("gcal"),
        _ => Err(BAD),
    }
}

fn normalize_returned_scopes(scope: &str) -> Result<BTreeSet<&'static str>, Status> {
    if scope.len() > 512 || scope.trim().is_empty() {
        return Err(BAD);
    }
    let mut names = BTreeSet::new();
    for s in scope.split_ascii_whitespace() {
        let canonical = match s {
            "openid" => continue,
            "email" | "https://www.googleapis.com/auth/userinfo.email" => "userinfo.email",
            other => match other
                .strip_prefix("https://www.googleapis.com/auth/")
                .ok_or(BAD)?
            {
                "gmail.readonly" => "gmail.readonly",
                "gmail.send" => "gmail.send",
                "gmail.compose" => "gmail.compose",
                "drive" => "drive",
                "drive.readonly" => "drive.readonly",
                "calendar.readonly" => "calendar.readonly",
                "calendar.events" => "calendar.events",
                _ => return Err(BAD),
            },
        };
        names.insert(canonical);
    }
    if names.is_empty() {
        return Err(BAD);
    }
    Ok(names)
}

fn approved_returned_service(names: &BTreeSet<&'static str>) -> Result<&'static str, Status> {
    let sorted: Vec<&'static str> = names.iter().copied().collect();
    match sorted.as_slice() {
        ["gmail.readonly", "userinfo.email"]
        | ["gmail.readonly", "gmail.send", "userinfo.email"]
        | ["gmail.compose", "gmail.readonly", "gmail.send", "userinfo.email"] => Ok("gmail"),
        ["drive", "userinfo.email"]
        | ["drive.readonly", "userinfo.email"]
        | ["drive", "drive.readonly", "userinfo.email"] => Ok("gdrive"),
        ["calendar.readonly", "userinfo.email"]
        | ["calendar.events", "calendar.readonly", "userinfo.email"] => Ok("gcal"),
        _ => Err(BAD),
    }
}

fn safe_error_code(value: Option<&serde_json::Value>) -> &str {
    value
        .and_then(serde_json::Value::as_str)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .unwrap_or("unknown")
}

#[derive(Deserialize, Serialize)]
struct Claims {
    service: String,
    scopes: String,
    // Only the callback can turn signed state into a signed code ticket.
    code: Option<String>,
    client_state: String,
    redirect_uri: String,
    exp: u64,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
fn sign(key: &hmac::Key, claims: &Claims) -> String {
    let payload = B64.encode(serde_json::to_vec(claims).unwrap());
    format!(
        "{payload}.{}",
        B64.encode(hmac::sign(key, payload.as_bytes()).as_ref())
    )
}
fn verify(key: &hmac::Key, token: &str, time: u64) -> Result<Claims, Status> {
    if token.len() > 15000 {
        return Err(BAD);
    }
    let (payload, sig) = token.split_once('.').ok_or(BAD)?;
    hmac::verify(key, payload.as_bytes(), &B64.decode(sig).map_err(|_| BAD)?).map_err(|_| BAD)?;
    let claims: Claims =
        serde_json::from_slice(&B64.decode(payload).map_err(|_| BAD)?).map_err(|_| BAD)?;
    if claims.exp <= time || approved_service(&claims.scopes)? != claims.service {
        return Err(BAD);
    }
    Ok(claims)
}

#[derive(Deserialize)]
struct Start {
    service: Option<String>,
    redirect_uri: String,
    state: String,
    scope: String,
    code_challenge: String,
    code_challenge_method: String,
}
fn redirect(url: Url) -> Response {
    (Status::FOUND, [(header::LOCATION, url.as_str())]).into_response()
}
fn unreserved(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

async fn start(State(app): State<App>, Query(q): Query<Start>) -> Result<Response, Status> {
    loopback(&q.redirect_uri)?;
    let service = approved_service(&q.scope)?;
    if q.service.as_deref().is_some_and(|s| s != service)
        || !(q.redirect_uri.ends_with("/google/oauth/callback")
            || q.redirect_uri
                .ends_with(&format!("/{service}/oauth/callback")))
        || !(16..=256).contains(&q.state.len())
        || !unreserved(&q.state)
        || q.code_challenge_method != "S256"
        || B64.decode(&q.code_challenge).map_err(|_| BAD)?.len() != 32
    {
        return Err(BAD);
    }
    let state = sign(
        &app.key,
        &Claims {
            service: service.into(),
            scopes: q.scope.clone(),
            code: None,
            client_state: q.state,
            redirect_uri: q.redirect_uri,
            exp: now() + 600,
        },
    );
    let mut url = Url::parse("https://accounts.google.com/o/oauth2/v2/auth").unwrap();
    url.query_pairs_mut().extend_pairs([
        ("client_id", app.id.as_str()),
        ("redirect_uri", &app.callback),
        ("state", &state),
        ("scope", &q.scope),
        ("code_challenge", &q.code_challenge),
        ("code_challenge_method", "S256"),
        ("response_type", "code"),
        ("access_type", "offline"),
        ("prompt", "consent"),
    ]);
    Ok(redirect(url))
}

#[derive(Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
    error: Option<String>,
}
async fn callback(State(app): State<App>, Query(q): Query<Callback>) -> Result<Response, Status> {
    let mut claims = verify(&app.key, &q.state, now())?;
    if claims.code.is_some() {
        return Err(BAD);
    }
    let mut url = loopback(&claims.redirect_uri)?;
    let (name, value) = match (q.code, q.error) {
        (Some(c), None) if valid(&c) => {
            claims.code = Some(c);
            claims.exp = now() + 120;
            ("code", sign(&app.key, &claims))
        }
        (None, Some(e)) if valid(&e) && unreserved(&e) => ("error", e),
        _ => return Err(BAD),
    };
    url.query_pairs_mut()
        .append_pair(name, &value)
        .append_pair("state", &claims.client_state);
    Ok(redirect(url))
}

#[derive(Deserialize)]
#[serde(tag = "grant_type", rename_all = "snake_case", deny_unknown_fields)]
enum Grant {
    AuthorizationCode { code: String, code_verifier: String },
    RefreshToken { refresh_token: String },
}
fn valid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 8192 && s.bytes().all(|b| b.is_ascii_graphic())
}
async fn token(
    State(app): State<App>,
    body: Result<Json<Grant>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, Status> {
    let Json(grant) = body.map_err(|e| {
        eprintln!("google-oauth-broker: token rejected (reason=invalid_request)");
        e.status()
    })?;
    let mut form = vec![
        ("client_id", app.id.as_str()),
        ("client_secret", &app.secret),
    ];
    let ticket;
    let bounds = match &grant {
        Grant::AuthorizationCode {
            code,
            code_verifier,
        } if (43..=128).contains(&code_verifier.len()) && unreserved(code_verifier) => {
            ticket = verify(&app.key, code, now()).inspect_err(|_| {
                eprintln!("google-oauth-broker: token rejected (reason=invalid_ticket)");
            })?;
            let google_code = ticket.code.as_deref().filter(|c| valid(c)).ok_or_else(|| {
                eprintln!("google-oauth-broker: token rejected (reason=invalid_ticket_code)");
                BAD
            })?;
            form.extend([
                ("grant_type", "authorization_code"),
                ("redirect_uri", &app.callback),
                ("code", google_code),
                ("code_verifier", code_verifier),
            ]);
            Some(&ticket)
        }
        Grant::RefreshToken { refresh_token } if valid(refresh_token) => {
            form.extend([
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ]);
            None
        }
        _ => {
            eprintln!("google-oauth-broker: token rejected (reason=invalid_grant)");
            return Err(BAD);
        }
    };
    let mut res = app
        .http
        .post(&app.token_url)
        .form(&form)
        .send()
        .await
        .map_err(|_| {
            eprintln!("google-oauth-broker: upstream token request failed (reason=transport_error)");
            Status::BAD_GATEWAY
        })?;
    let status = res.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|_| {
        eprintln!("google-oauth-broker: upstream token response failed (reason=read_error)");
        Status::BAD_GATEWAY
    })? {
        if bytes.len() + chunk.len() > 65536 {
            eprintln!("google-oauth-broker: upstream token response failed (reason=response_too_large)");
            return Err(Status::BAD_GATEWAY);
        }
        bytes.extend_from_slice(&chunk);
    }
    let response: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
        eprintln!("google-oauth-broker: upstream token response failed (reason=invalid_json)");
        Status::BAD_GATEWAY
    })?;
    if !status.is_success() {
        eprintln!(
            "google-oauth-broker: upstream token error (status={}, error={})",
            status.as_u16(),
            safe_error_code(response.get("error"))
        );
    }
    if let Some(value) = response.get("scope") {
        let Some(scope) = value.as_str() else {
            eprintln!("google-oauth-broker: token rejected (reason=invalid_scope_type)");
            return Err(BAD);
        };
        let returned = normalize_returned_scopes(scope).inspect_err(|_| {
            eprintln!("google-oauth-broker: token rejected (reason=unapproved_scope)");
        })?;
        let service = approved_returned_service(&returned).inspect_err(|_| {
            eprintln!("google-oauth-broker: token rejected (reason=unapproved_scope)");
        })?;
        if let Some(approved) = bounds {
            let allowed = normalize_returned_scopes(&approved.scopes).inspect_err(|_| {
                eprintln!("google-oauth-broker: token rejected (reason=invalid_approved_scope)");
            })?;
            let within_request = returned.is_subset(&allowed);
            if service != approved.service || !within_request {
                eprintln!("google-oauth-broker: token rejected (reason=scope_mismatch)");
                return Err(BAD);
            }
        }
    } else if bounds.is_some()
        && (status.is_success()
            || response.get("access_token").is_some()
            || response.get("refresh_token").is_some())
    {
        // Only refresh responses may omit unchanged scopes when issuing tokens.
        eprintln!("google-oauth-broker: token rejected (reason=missing_scope)");
        return Err(BAD);
    }
    Ok((status, Json(response)).into_response())
}

#[cfg(test)]
mod tests;
