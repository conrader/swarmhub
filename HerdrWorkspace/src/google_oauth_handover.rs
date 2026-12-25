//! Hand-over of a Google sign-in from the iPhone app.
//!
//! The phone starts a sign-in with `GET /api/integrations/{gmail|gdrive|gcal}/oauth/start?callback_port=PORT`,
//! listens on its own loopback address, and receives Google's redirect to
//! `http://127.0.0.1:PORT/api/integrations/google/oauth/callback` itself. It then passes the result on here
//! over its signed-in connection. The browser callback (`google_oauth_callback`) is separate and unchanged.
//!
//! # Request
//!
//! ```text
//! POST /api/integrations/google/oauth/complete
//! Authorization: Bearer <workspace access token>
//! Content-Type: application/json
//!
//! {"state": "<state>", "code": "<code>", "callback_port": 49152}
//! {"state": "<state>", "error": "access_denied", "callback_port": 49152}
//! ```
//!
//! - `state` (string, required): exactly as received, URL-decoded.
//! - `code` (string) or `error` (string): at least one, URL-decoded. With both, `error` wins.
//! - `callback_port` (number 1-65535, required): the same port as at the start.
//!
//! # Answer
//!
//! `200`: the sign-in was used up. `ok` says whether the account is connected.
//!
//! ```text
//! {"ok": true, "provider": "gmail", "email": "person@example.com", "account_id": "<id>"}
//! {"ok": false, "provider": "gmail", "error": "Google sign-in was cancelled. Nothing was connected."}
//! ```
//!
//! - `provider`: `gmail`, `drive` or `calendar`.
//! - `account_id`: Gmail and Drive only; absent for Calendar.
//! - `error`: a plain sentence for the person. Never a state, code, token or Google's raw text.
//!
//! Refusals carry `{"ok": false, "error": "<sentence>"}` without `provider`, unless noted:
//!
//! - `400`: a field is missing or malformed. The sign-in stays pending.
//! - `401`: no workspace access token, or any other credential, such as a bot's. Body: `{"error": "..."}`.
//! - `403`: `callback_port` is not the port given at the start; the sign-in stays pending. Also a foreign
//!   `Origin` or `Host`, then with an empty body.
//! - `409`: the state is unknown, expired (10 minutes) or already used. Start again.

use crate::{PendingTake, Workspace, gcal_oauth, gdrive_oauth, gmail_oauth};
use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::json;
use std::num::NonZeroU16;

const COMPLETE_PATH: &str = "/api/integrations/google/oauth/complete";

/// No `Debug`: it holds the state and the authorization code.
#[derive(Deserialize)]
struct Handover {
    state: String,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
    callback_port: NonZeroU16,
}

/// Where the authorization code is exchanged. Google in the real route, a mock in tests.
#[derive(Clone)]
struct Google {
    gmail: gmail_oauth::OAuthEndpoints,
    drive: gdrive_oauth::OAuthEndpoints,
    calendar: gcal_oauth::OAuthEndpoints,
    calendar_http: reqwest::Client,
}

impl Default for Google {
    fn default() -> Self {
        Self {
            gmail: Default::default(),
            drive: Default::default(),
            calendar: Default::default(),
            calendar_http: gcal_oauth::PROD_HTTP.clone(),
        }
    }
}

enum Pending {
    Gmail(gmail_oauth::PendingAuth),
    Drive(gdrive_oauth::PendingFlow),
    Calendar(gcal_oauth::PendingAttempt),
}

impl Pending {
    fn provider(&self) -> &'static str {
        match self {
            Self::Gmail(_) => "gmail",
            Self::Drive(_) => "drive",
            Self::Calendar(_) => "calendar",
        }
    }
}

struct Connected {
    email: String,
    account_id: Option<String>,
}

/// Sign-in, `Host` and `Origin` are checked for every `/api/` route by `local_browser`. Only the workspace
/// access token passes it, and bots never hold that token, so a bot cannot finish a person's sign-in.
pub(crate) fn routes() -> Router<Workspace> {
    routes_to(Google::default())
}

fn routes_to(google: Google) -> Router<Workspace> {
    Router::new().route(
        COMPLETE_PATH,
        post(
            move |State(w): State<Workspace>, body: Result<Json<Handover>, JsonRejection>| async move {
                complete(w, body, &google).await
            },
        ),
    )
}

async fn complete(
    w: Workspace,
    body: Result<Json<Handover>, JsonRejection>,
    google: &Google,
) -> Response {
    // The rejection's own text can quote the value it refused, so it is never passed on.
    let Ok(Json(body)) = body else {
        return malformed();
    };
    let cancelled = body.error.as_deref().map(str::trim).filter(|e| !e.is_empty());
    let code = body.code.as_deref().filter(|c| !c.is_empty());
    if body.state.is_empty()
        || body.state.len() > 256
        || (cancelled.is_none() && !code.is_some_and(gdrive_oauth::valid_credential))
    {
        return malformed();
    }
    let pending = match take(&w, &body.state, body.callback_port.get()) {
        PendingTake::Taken(pending) => pending,
        PendingTake::Rejected => {
            return refused(
                StatusCode::FORBIDDEN,
                "The callback port does not match this Google sign-in.",
            );
        }
        PendingTake::NotFound => {
            return refused(
                StatusCode::CONFLICT,
                "This Google sign-in has expired, was cancelled, or was already used. Start again from SwarmHub.",
            );
        }
    };
    let provider = pending.provider();
    let outcome = match (cancelled, code) {
        (Some("access_denied"), _) => {
            Err("Google sign-in was cancelled. Nothing was connected.".to_owned())
        }
        (Some(_), _) | (None, None) => {
            Err("Google did not complete the sign-in. Nothing was connected.".to_owned())
        }
        (None, Some(code)) => exchange(&w, pending, google, code).await,
    };
    Json(match outcome {
        Ok(Connected { email, account_id: Some(id) }) => {
            json!({"ok": true, "provider": provider, "email": email, "account_id": id})
        }
        Ok(Connected { email, account_id: None }) => {
            json!({"ok": true, "provider": provider, "email": email})
        }
        Err(reason) => json!({"ok": false, "provider": provider, "error": reason}),
    })
    .into_response()
}

/// Takes the one pending sign-in with this state, only if it was started for exactly this port.
fn take(w: &Workspace, state: &str, port: u16) -> PendingTake<Pending> {
    let redirect = gdrive_oauth::redirect_uri_for_port(port);
    match gmail_oauth::take_pending_if(w.history.file(), state, |p| p.redirect_uri == redirect) {
        Ok(PendingTake::Taken(p)) => return PendingTake::Taken(Pending::Gmail(p)),
        Ok(PendingTake::Rejected) => return PendingTake::Rejected,
        Ok(PendingTake::NotFound) | Err(_) => {}
    }
    match gdrive_oauth::take_pending_if(state, |p| p.redirect_uri == redirect) {
        Ok(PendingTake::Taken(p)) => return PendingTake::Taken(Pending::Drive(p)),
        Ok(PendingTake::Rejected) => return PendingTake::Rejected,
        Ok(PendingTake::NotFound) | Err(_) => {}
    }
    match gcal_oauth::take_pending_if(state, |p| p.redirect_uri == redirect) {
        Ok(PendingTake::Taken(p)) => PendingTake::Taken(Pending::Calendar(p)),
        Ok(PendingTake::Rejected) => PendingTake::Rejected,
        Ok(PendingTake::NotFound) | Err(_) => PendingTake::NotFound,
    }
}

async fn exchange(
    w: &Workspace,
    pending: Pending,
    google: &Google,
    code: &str,
) -> Result<Connected, String> {
    match pending {
        Pending::Gmail(pending) => gmail_oauth::complete_handover(w, pending, &google.gmail, code)
            .await
            .map(|account| Connected { email: account.email, account_id: Some(account.id) }),
        Pending::Drive(flow) => gdrive_oauth::complete_handover(w, flow, &google.drive, code)
            .await
            .map(|(id, email)| Connected { email, account_id: Some(id) }),
        Pending::Calendar(attempt) => {
            gcal_oauth::complete_handover(w, attempt, &google.calendar_http, &google.calendar, code)
                .await
                .map(|email| Connected { email, account_id: None })
        }
    }
}

fn malformed() -> Response {
    refused(StatusCode::BAD_REQUEST, "The Google sign-in details are incomplete or invalid.")
}

fn refused(status: StatusCode, reason: &'static str) -> Response {
    (status, Json(json!({"ok": false, "error": reason}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{history::History, vault::Vault};
    use axum::{Form, extract::State as AxumState, http::header, middleware, routing::get};
    use reqwest::Url;
    use serde_json::Value;
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    const TOKEN: &str = "handover-test-token";
    const PORT: u16 = 49152;
    const CODE: &str = "synthetic-code";
    const PROVIDERS: [&str; 3] = ["gmail", "drive", "calendar"];

    type Forms = Arc<Mutex<Vec<HashMap<String, String>>>>;

    struct Fixture {
        _root: tempfile::TempDir,
        w: Workspace,
        base: String,
        http: reqwest::Client,
        /// Every token request the mock Google received.
        forms: Forms,
        servers: Vec<tokio::task::JoinHandle<()>>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.servers.iter().for_each(|server| server.abort());
        }
    }

    async fn mock_token(
        AxumState(forms): AxumState<Forms>,
        Form(form): Form<HashMap<String, String>>,
    ) -> Response {
        let refuse = form["code"] != CODE;
        forms.lock().unwrap().push(form);
        if refuse {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant"}))).into_response();
        }
        let scope = [
            gmail_oauth::scope_string(false),
            gdrive_oauth::SCOPE_READONLY.to_owned(),
            gcal_oauth::oauth_scope_string(false).to_owned(),
        ]
        .join(" ");
        Json(json!({
            "scope": scope, "access_token": "mock-access", "refresh_token": "mock-refresh", "expires_in": 3600
        }))
        .into_response()
    }

    impl Fixture {
        /// `real` serves the whole workspace router; otherwise only this route, behind the same sign-in
        /// check, with a mock in place of Google.
        async fn start(real: bool) -> Self {
            let root = tempfile::tempdir().unwrap();
            let history = History::open_at(&root.path().join("workspace")).unwrap();
            let mut w = crate::steer_turn_tests::test_workspace(root.path().join("core.sock"), history);
            let vault = Vault::fixture();
            vault
                .put_connector(
                    &w.history,
                    "google oauth client",
                    r#"{"installed":{"client_id":"cid","client_secret":"csecret"}}"#.into(),
                )
                .unwrap();
            w.vault = Some(vault);
            w.token = TOKEN.into();

            let forms = Forms::default();
            let mock = Router::new()
                .route("/token", post(mock_token))
                .route("/who", get(|| async {
                    Json(json!({"email": "person@example.com", "emailAddress": "person@example.com"}))
                }))
                .route("/calendar/calendars/primary", get(|| async { Json(json!({"timeZone": "UTC"})) }))
                .with_state(forms.clone());
            let (google_base, google_server) = serve(mock).await;
            let at = |path: &str| Url::parse(&format!("{google_base}{path}")).unwrap();
            let google = Google {
                gmail: gmail_oauth::OAuthEndpoints {
                    token_url: at("/token").into(),
                    profile_url: at("/who").into(),
                    userinfo_url: at("/who").into(),
                    https_only: false,
                    ..Default::default()
                },
                drive: gdrive_oauth::OAuthEndpoints {
                    token_url: at("/token"),
                    userinfo_url: at("/who"),
                    https_only: false,
                },
                calendar: gcal_oauth::OAuthEndpoints {
                    token_url: at("/token"),
                    userinfo_url: at("/who"),
                    calendar_api_base: at("/calendar"),
                    ..Default::default()
                },
                calendar_http: reqwest::Client::builder().no_proxy().build().unwrap(),
            };

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            w.port = listener.local_addr().unwrap().port();
            let app = if real {
                crate::workspace_router(w.clone())
            } else {
                routes_to(google)
                    .layer(middleware::from_fn_with_state(w.clone(), crate::local_browser))
                    .with_state(w.clone())
            };
            let base = format!("http://127.0.0.1:{}", w.port);
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                _root: root,
                w,
                base,
                http: reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap(),
                forms,
                servers: vec![google_server, server],
            }
        }

        /// Starts a sign-in as the start routes do; returns its state and PKCE challenge.
        fn begin(&self, provider: &str) -> (String, String) {
            let vault = self.w.vault.as_ref();
            let redirect = gdrive_oauth::redirect_uri_for_port(PORT);
            let url = match provider {
                "gmail" => {
                    let creds = gmail_oauth::load_client_config(&self.w.history, vault).unwrap().unwrap();
                    let auth = gmail_oauth::OAuthEndpoints::default().auth_url;
                    gmail_oauth::global_pending()
                        .begin(self.w.history.file(), &creds, &redirect, "", false, &auth)
                        .unwrap()
                        .0
                }
                "drive" => {
                    let creds = gdrive_oauth::resolve_credentials(&self.w.history, vault).unwrap().unwrap();
                    gdrive_oauth::global_flows()
                        .begin(&creds, redirect, String::new(), false, None)
                        .unwrap()
                }
                _ => {
                    let creds = gcal_oauth::load_client_credentials(&self.w.history, vault).unwrap().unwrap();
                    let auth = gcal_oauth::OAuthEndpoints::default().auth_url;
                    gcal_oauth::global_pending()
                        .begin(&creds, &redirect, String::new(), false, &auth)
                        .unwrap()
                }
            };
            let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
            (query["state"].clone(), query["code_challenge"].clone())
        }

        fn expire(&self, provider: &str, state: &str) {
            match provider {
                "gmail" => gmail_oauth::global_pending().expire(state),
                "drive" => gdrive_oauth::global_flows().expire(state),
                _ => gcal_oauth::global_pending().expire(state),
            }
        }

        /// A request without a credential.
        fn request(&self, body: &Value) -> reqwest::RequestBuilder {
            self.http
                .post(format!("{}{COMPLETE_PATH}", self.base))
                .header(header::ORIGIN, &self.base)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.to_string())
        }

        async fn send(&self, body: Value) -> (StatusCode, Value) {
            answer(self.request(&body).bearer_auth(TOKEN)).await
        }

        fn accounts(&self, provider: &str) -> i64 {
            let table = match provider {
                "gmail" => "gmail_accounts",
                "drive" => "gdrive_accounts",
                _ => "gcal_accounts",
            };
            self.w
                .history
                .db()
                .unwrap()
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0))
                .unwrap()
        }

        fn exchanges(&self) -> usize {
            self.forms.lock().unwrap().len()
        }
    }

    async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        (base, tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }))
    }

    /// The status and JSON body (null when empty).
    async fn answer(request: reqwest::RequestBuilder) -> (StatusCode, Value) {
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn with_code(state: &str) -> Value {
        json!({"state": state, "code": CODE, "callback_port": PORT})
    }

    /// `assert!` without the values, so that a failure never prints a state or code.
    fn assert_no_secrets(body: &Value, state: &str) {
        let text = body.to_string();
        for secret in [state, CODE, "mock-access", "mock-refresh", "csecret"] {
            assert!(!text.contains(secret), "the answer contains a secret");
        }
    }

    #[tokio::test]
    async fn google_handover_connects_each_service_once_with_pkce() {
        let f = Fixture::start(false).await;
        for provider in PROVIDERS {
            let (state, challenge) = f.begin(provider);
            let (status, body) = f.send(with_code(&state)).await;
            assert_no_secrets(&body, &state);
            assert_eq!(status, StatusCode::OK, "{provider}");
            assert_eq!(body["ok"], true, "{provider}: {}", body["error"]);
            assert_eq!(body["provider"], provider);
            assert_eq!(body["email"], "person@example.com");
            assert_eq!(body["account_id"].is_string(), provider != "calendar");
            assert!(body.get("error").is_none());
            assert_eq!(f.accounts(provider), 1, "{provider}");
            {
                let forms = f.forms.lock().unwrap();
                let form = forms.last().unwrap();
                assert!(gmail_oauth::pkce_challenge(&form["code_verifier"]) == challenge, "{provider}: PKCE");
                assert_eq!(form["redirect_uri"], gdrive_oauth::redirect_uri_for_port(PORT));
            }

            // Replay: the state is used up and Google is not asked again.
            let before = f.exchanges();
            let (status, body) = f.send(with_code(&state)).await;
            assert_eq!(status, StatusCode::CONFLICT, "{provider}");
            assert_eq!(body["ok"], false);
            assert_eq!(f.exchanges(), before);
        }
    }

    #[tokio::test]
    async fn google_handover_uses_a_state_once_when_sent_twice_at_the_same_time() {
        let f = Fixture::start(false).await;
        for provider in PROVIDERS {
            let (state, _) = f.begin(provider);
            let before = f.exchanges();
            let (a, b) = tokio::join!(f.send(with_code(&state)), f.send(with_code(&state)));
            let mut statuses = [a.0, b.0];
            statuses.sort();
            assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT], "{provider}");
            assert_eq!(f.exchanges(), before + 1);
        }
    }

    #[tokio::test]
    async fn google_handover_refuses_wrong_state_port_and_malformed_bodies_without_using_the_state() {
        let f = Fixture::start(false).await;
        for provider in PROVIDERS {
            let before = f.exchanges();
            let (state, _) = f.begin(provider);
            let (status, body) = f.send(with_code("unknown-state")).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body["ok"], false);
            for port in [PORT + 1, f.w.port] {
                let (status, body) =
                    f.send(json!({"state": state, "code": CODE, "callback_port": port})).await;
                assert_no_secrets(&body, &state);
                assert_eq!(status, StatusCode::FORBIDDEN, "{provider}");
                assert_eq!(body["ok"], false);
            }
            for bad in [
                json!({"state": state, "code": CODE}),
                json!({"state": state, "code": CODE, "callback_port": 0}),
                json!({"state": state, "code": CODE, "callback_port": 65536}),
                json!({"state": state, "code": CODE, "callback_port": CODE}),
                json!({"state": state, "callback_port": PORT}),
                json!({"state": state, "code": "", "error": " ", "callback_port": PORT}),
                json!({"state": state, "code": "with space", "callback_port": PORT}),
                json!({"state": "", "code": CODE, "callback_port": PORT}),
                json!({"state": "x".repeat(257), "code": CODE, "callback_port": PORT}),
                json!({"code": CODE, "callback_port": PORT}),
            ] {
                let (status, body) = f.send(bad).await;
                assert_no_secrets(&body, &state);
                assert_eq!(status, StatusCode::BAD_REQUEST, "{provider}");
                assert!(body["error"].is_string());
            }
            assert_eq!(f.exchanges(), before);
            assert_eq!(f.accounts(provider), 0);
            // None of these used the sign-in up.
            assert_eq!(f.send(with_code(&state)).await.1["ok"], true, "{provider}");
        }
    }

    #[tokio::test]
    async fn google_handover_reports_cancelled_failed_and_expired_sign_ins() {
        let f = Fixture::start(false).await;
        for provider in PROVIDERS {
            let before = f.exchanges();
            for (error, reason) in [
                ("access_denied", "Google sign-in was cancelled. Nothing was connected."),
                ("<b>spoofed</b>", "Google did not complete the sign-in. Nothing was connected."),
            ] {
                let (state, _) = f.begin(provider);
                // A code sent along with an error is not used.
                let body = json!({"state": state, "code": CODE, "error": error, "callback_port": PORT});
                let (status, answer) = f.send(body).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(answer, json!({"ok": false, "provider": provider, "error": reason}));
                assert_eq!(f.send(with_code(&state)).await.0, StatusCode::CONFLICT);
            }

            let (state, _) = f.begin(provider);
            f.expire(provider, &state);
            assert_eq!(f.send(with_code(&state)).await.0, StatusCode::CONFLICT, "{provider}");
            assert_eq!(f.exchanges(), before);

            let (state, _) = f.begin(provider);
            let (status, answer) =
                f.send(json!({"state": state, "code": "refused-code", "callback_port": PORT})).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(answer["ok"], false);
            assert_eq!(answer["provider"], provider);
            assert!(!answer.to_string().contains("refused-code"), "the answer contains the code");
            assert_eq!(f.exchanges(), before + 1);
            assert_eq!(f.accounts(provider), 0);
        }
    }

    /// On the real workspace router.
    #[tokio::test]
    async fn google_handover_needs_the_persons_sign_in_and_no_foreign_origin() {
        const REMOTE: &str = "phone-server.example.ts.net:8444";
        let f = Fixture::start(true).await;
        crate::save_remote_host(&f.w.history.db().unwrap(), REMOTE).unwrap();
        let bot = f
            .w
            .vault
            .as_ref()
            .unwrap()
            .bot_session("launch-id", "Helper", Some("helper-id"))
            .unwrap();
        for provider in PROVIDERS {
            let (state, _) = f.begin(provider);
            let body = json!({"state": state, "error": "access_denied", "callback_port": PORT});
            let url = format!("{}{COMPLETE_PATH}", f.base);
            let post = || {
                f.http
                    .post(&url)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body.to_string())
            };
            let remote = || post().header(header::HOST, REMOTE);
            let foreign = "https://evil.example";

            for (case, request, expected) in [
                ("no sign-in", f.request(&body), StatusCode::UNAUTHORIZED),
                ("bot", f.request(&body).bearer_auth(&bot), StatusCode::UNAUTHORIZED),
                ("no sign-in, remote", remote(), StatusCode::FORBIDDEN),
                ("bot, remote", remote().bearer_auth(&bot), StatusCode::FORBIDDEN),
                (
                    "foreign origin",
                    post().bearer_auth(TOKEN).header(header::ORIGIN, foreign),
                    StatusCode::FORBIDDEN,
                ),
                (
                    "foreign origin, remote",
                    remote().bearer_auth(TOKEN).header(header::ORIGIN, foreign),
                    StatusCode::FORBIDDEN,
                ),
                (
                    "unknown host",
                    post().bearer_auth(TOKEN).header(header::HOST, "evil.example"),
                    StatusCode::FORBIDDEN,
                ),
            ] {
                let (status, answer) = answer(request).await;
                assert_no_secrets(&answer, &state);
                assert_eq!(status, expected, "{provider}: {case}");
            }

            // The refusals left the sign-in pending; the signed-in phone finishes it over the remote address.
            let (status, answer) = answer(remote().bearer_auth(TOKEN)).await;
            assert_eq!(status, StatusCode::OK, "{provider}");
            assert_eq!(answer["provider"], provider);
            assert_eq!(answer["ok"], false);

            // A state used by the hand-over does not work in the browser callback either.
            let page = f
                .http
                .get(format!("{}{}", f.base, gmail_oauth::CALLBACK_PATH))
                .query(&[("state", state.as_str()), ("error", "access_denied")])
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(page.contains("already used"), "{provider}");
        }
    }
}
