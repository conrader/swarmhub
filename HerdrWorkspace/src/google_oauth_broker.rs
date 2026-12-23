//! Shared transport for native Google connectors. Custom credentials never go
//! to the broker. Legacy Vault bundles without an origin are direct grants.
use crate::{ApiError, core::Failure};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::json;

const DEFAULT: &str = "https://oauth.swarmhub.org";

// Flatten into Vault bundles to preserve the existing broker_origin field.
// Both fields absent means a legacy direct grant with an unknown client ID.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Issuer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    broker_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Credentials {
    Custom {
        client_id: String,
        client_secret: String,
        source: &'static str,
    },
    Broker(String),
}

#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_ORIGIN: Option<String>; }

pub(crate) fn fallback() -> Result<Option<Credentials>, ApiError> {
    #[cfg(test)]
    if let Ok(origin) = TEST_ORIGIN.try_with(Clone::clone) {
        return Ok(origin.map(Credentials::Broker));
    }
    let value = std::env::var("SWARMHUB_GOOGLE_OAUTH_BROKER_URL");
    let raw = match value {
        Ok(ref s) => s.as_str(),
        Err(std::env::VarError::NotPresent) => DEFAULT,
        Err(_) => return Err(Failure::Input("Invalid Google OAuth broker URL.").into()),
    };
    resolve(raw)
}

fn resolve(raw: &str) -> Result<Option<Credentials>, ApiError> {
    let raw = raw.trim();
    if matches!(raw.to_ascii_lowercase().as_str(), "" | "off" | "none") {
        return Ok(None);
    }
    let raw = raw.strip_suffix('/').unwrap_or(raw);
    if let Ok(url) = Url::parse(raw)
        && url.scheme() == "https"
        && url.origin().ascii_serialization() == raw
    {
        return Ok(Some(Credentials::Broker(raw.into())));
    }
    Err(Failure::Input("Use an HTTPS origin for SWARMHUB_GOOGLE_OAUTH_BROKER_URL.").into())
}

pub(crate) fn mode(creds: Option<&Credentials>) -> &'static str {
    match creds {
        Some(Credentials::Custom { .. }) => "custom",
        Some(Credentials::Broker(_)) => "broker",
        None => "unconfigured",
    }
}

impl Credentials {
    pub fn source(&self) -> &'static str {
        match self {
            Self::Custom { source, .. } => source,
            Self::Broker(_) => "broker",
        }
    }

    pub fn issuer(&self) -> Issuer {
        match self {
            Self::Custom { client_id, .. } => Issuer {
                client_id: Some(client_id.clone()),
                broker_origin: None,
            },
            Self::Broker(origin) => Issuer {
                client_id: None,
                broker_origin: Some(origin.clone()),
            },
        }
    }

    pub fn authorize(
        &self,
        direct: &str,
        redirect: &str,
        state: &str,
        challenge: &str,
        scope: &str,
    ) -> Result<Url, ApiError> {
        self.authorize_with_hint(direct, redirect, state, challenge, scope, None)
    }

    pub fn authorize_with_hint(
        &self,
        direct: &str,
        redirect: &str,
        state: &str,
        challenge: &str,
        scope: &str,
        login_hint: Option<&str>,
    ) -> Result<Url, ApiError> {
        let mut url = match self {
            Self::Broker(origin) => Url::parse(&format!("{origin}/v1/google/oauth/start")),
            Self::Custom { .. } => Url::parse(direct),
        }
        .map_err(|_| Failure::Input("Invalid Google OAuth URL."))?;
        if let Self::Custom { client_id, .. } = self {
            url.query_pairs_mut().append_pair("client_id", client_id);
        }
        url.query_pairs_mut().extend_pairs([
            ("redirect_uri", redirect),
            ("response_type", "code"),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("state", state),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
            ("scope", scope),
        ]);
        // Only send login_hint directly to Google; keep broker query parameters strictly within what the live broker expects.
        if matches!(self, Self::Custom { .. })
            && let Some(hint) = login_hint.map(str::trim)
            && !hint.is_empty()
            && hint.len() <= 254
            && hint.contains('@')
            && !hint.chars().any(char::is_control)
        {
            url.query_pairs_mut().append_pair("login_hint", hint);
        }
        Ok(url)
    }

    pub fn exchange(
        &self,
        http: &Client,
        direct: &str,
        issuer: &Issuer,
        redirect: &str,
        code: &str,
        verifier: &str,
    ) -> Result<RequestBuilder, &'static str> {
        if &self.issuer() != issuer {
            return Err("Google OAuth configuration changed. Reconnect this account.");
        }
        Ok(match self {
            Self::Broker(base) => http
                .post(format!("{base}/v1/google/oauth/token"))
                .header("Content-Type", "application/json")
                .body(
                    json!({"grant_type":"authorization_code","code":code,"code_verifier":verifier})
                        .to_string(),
                ),
            Self::Custom {
                client_id,
                client_secret,
                ..
            } => http.post(direct).form(&[
                ("client_id", client_id.as_str()),
                ("client_secret", client_secret),
                ("grant_type", "authorization_code"),
                ("redirect_uri", redirect),
                ("code", code),
                ("code_verifier", verifier),
            ]),
        })
    }

    pub fn refresh(
        &self,
        http: &Client,
        direct: &str,
        issuer: &Issuer,
        token: &str,
    ) -> Result<RequestBuilder, &'static str> {
        // Only Google can validate a legacy direct grant. Bind its client ID
        // after successful refresh, and never inherit it on reconnect.
        let legacy_direct = matches!(self, Self::Custom { .. }) && issuer == &Issuer::default();
        if !legacy_direct && &self.issuer() != issuer {
            return Err("Google OAuth configuration changed. Reconnect this account.");
        }
        Ok(match self {
            Self::Broker(base) => http
                .post(format!("{base}/v1/google/oauth/token"))
                .header("Content-Type", "application/json")
                .body(json!({"grant_type":"refresh_token","refresh_token":token}).to_string()),
            Self::Custom {
                client_id,
                client_secret,
                ..
            } => http.post(direct).form(&[
                ("client_id", client_id.as_str()),
                ("client_secret", client_secret),
                ("grant_type", "refresh_token"),
                ("refresh_token", token),
            ]),
        })
    }

    #[cfg(test)]
    pub fn fixture(id: &str) -> Self {
        Self::Custom {
            client_id: id.into(),
            client_secret: "fixture".into(),
            source: "test",
        }
    }

    #[cfg(test)]
    pub fn id(&self) -> &str {
        match self {
            Self::Custom { client_id, .. } => client_id,
            _ => panic!("expected custom"),
        }
    }

    #[cfg(test)]
    pub fn secret(&self) -> &str {
        match self {
            Self::Custom { client_secret, .. } => client_secret,
            _ => panic!("expected custom"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_and_invalid_broker() {
        for value in ["", " OFF ", "none"] {
            assert_eq!(mode(resolve(value).unwrap().as_ref()), "unconfigured");
        }
        for value in [
            "http://localhost",
            "https://user@evil.test",
            "https://a.test/path",
            "https://a.test?x",
            "https://a.test#frag",
        ] {
            assert!(resolve(value).is_err());
        }
        assert_eq!(mode(resolve(DEFAULT).unwrap().as_ref()), "broker");
    }

    #[test]
    fn login_hint_only_appended_for_custom_oauth_not_broker() {
        let custom = Credentials::fixture("cid-1");
        let direct = custom
            .authorize_with_hint(
                "https://accounts.google.com/o/oauth2/v2/auth",
                "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
                "state12345678901234",
                "challenge",
                "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/userinfo.email",
                Some("apexconsulting.bkk@gmail.com"),
            )
            .unwrap();
        assert!(
            direct
                .query_pairs()
                .any(|(k, v)| k == "login_hint" && v == "apexconsulting.bkk@gmail.com")
        );

        let broker = resolve(DEFAULT).unwrap().unwrap();
        let broker_url = broker
            .authorize_with_hint(
                "https://accounts.google.com/o/oauth2/v2/auth",
                "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
                "state12345678901234",
                "challenge",
                "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/userinfo.email",
                Some("apexconsulting.bkk@gmail.com"),
            )
            .unwrap();
        assert!(!broker_url.query_pairs().any(|(k, _)| k == "login_hint"));
    }

    #[test]
    fn never_forward_custom_or_foreign_tokens() {
        let http = Client::new();
        let broker = resolve(DEFAULT).unwrap().unwrap();
        assert!(broker.refresh(&http, "", &Issuer::default(), "private").is_err());
        assert!(
            broker
                .refresh(&http, "", &Credentials::Broker("https://other.example".into()).issuer(), "private")
                .is_err()
        );
    }
}

#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use crate::{gcal_oauth, gdrive_oauth, gmail_oauth, history::History, vault::Vault};
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    pub const REDIRECT: &str = "http://127.0.0.1:8787/api/integrations/google/oauth/callback";

    pub async fn mock(scope: String) -> String {
        let app = Router::new()
            .route("/v1/google/oauth/token",post(move |Json(body):Json<serde_json::Value>| async move {
                assert!(body.get("client_id").is_none() && body.get("client_secret").is_none());
                assert!(body.get("redirect_uri").is_none());
                match body["grant_type"].as_str().unwrap() {
                    "authorization_code" => {
                        let verifier = body["code_verifier"].as_str().unwrap();
                        assert_eq!(body["code"],gmail_oauth::pkce_challenge(verifier));
                        Json(json!({"scope":scope,"access_token":"initial","refresh_token":"local","expires_in":3600}))
                    }
                    "refresh_token" => {
                        assert_eq!(body["refresh_token"],"local");
                        Json(json!({"scope":scope,"access_token":"fresh","expires_in":3600}))
                    }
                    _ => panic!("unexpected grant")
                }
            }))
            .route("/profile",get(||async {Json(json!({"emailAddress":"alice@example.org","email":"alice@example.org"}))}))
            .route("/calendars/primary",get(||async {Json(json!({"timeZone":"UTC"}))}));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    pub fn params(base: &str, url: Url) -> (String, String) {
        assert_eq!(
            url.as_str().split('?').next().unwrap(),
            format!("{base}/v1/google/oauth/start")
        );
        let q: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(q["redirect_uri"], REDIRECT);
        assert_eq!(q["code_challenge_method"], "S256");
        assert!(!q.contains_key("client_id") && !q.contains_key("code_verifier"));
        (q["state"].to_string(), q["code_challenge"].to_string())
    }

    // Run credential discovery in a clean child process. Mutating the parent
    // environment would race parallel tests and could expose real credentials.
    pub(crate) fn isolated() -> bool {
        isolated_with_env(&[])
    }

    pub(crate) fn isolated_with_env(vars: &[(&str, &str)]) -> bool {
        const CHILD: &str = "SWARMHUB_BROKER_FIXTURE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let home = tempfile::tempdir().unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env_clear()
            .envs(vars.iter().copied())
            .env("HOME", home.path())
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    #[tokio::test]
    async fn gcal_broker_listing_matches_authorization_despite_redirect_override() {
        if !isolated_with_env(&[("SWARMHUB_GCAL_REDIRECT_URI", "https://custom.example/callback")]) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let mut w = crate::steer_turn_tests::test_workspace(temp.path().join("core.sock"), history);
        w.vault = Some(Vault::fixture());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        w.port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{}", w.port);
        let token = w.token.clone();
        let app = crate::workspace_router(w);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = Client::new();
        let expected = format!("{base}/api/integrations/google/oauth/callback");
        for path in ["/api/integrations/gcal/accounts", gcal_oauth::START_PATH] {
            let response = http
                .get(format!("{base}{path}"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let body: serde_json::Value =
                serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            assert_eq!(body["redirect_uri"], expected);
            if path == gcal_oauth::START_PATH {
                let url = Url::parse(body["url"].as_str().unwrap()).unwrap();
                assert!(
                    url.query_pairs()
                        .any(|(k, v)| k == "redirect_uri" && v == expected)
                );
            } else {
                assert_eq!(body["oauth_mode"], "broker");
            }
        }
    }

    #[test]
    fn gdrive_gcal_env_precedes_vault_and_broker() {
        if !isolated_with_env(&[
            ("SWARMHUB_GOOGLE_OAUTH_CLIENT_ID", "env-client"),
            ("SWARMHUB_GOOGLE_OAUTH_CLIENT_SECRET", "env-secret"),
        ]) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        vault.put_connector(
            &history,
            "google oauth client",
            json!({"client_id":"vault-client","client_secret":"vault-secret"}).to_string(),
        ).unwrap();
        for creds in [
            gdrive_oauth::resolve_credentials(&history, Some(&vault)),
            gcal_oauth::load_client_credentials(&history, Some(&vault)),
        ] {
            let creds = creds.unwrap().unwrap();
            assert_eq!(creds.source(), "env");
            assert_eq!(creds.id(), "env-client");
            assert_eq!(creds.secret(), "env-secret");
        }
    }

    #[tokio::test]
    async fn custom_vault_precedes_broker_and_disabled_fallback() {
        if !isolated() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        let check = |expected| {
            for creds in [
                gmail_oauth::load_client_config(&history, Some(&vault)),
                gdrive_oauth::resolve_credentials(&history, Some(&vault)),
                gcal_oauth::load_client_credentials(&history, Some(&vault)),
            ] {
                assert_eq!(mode(creds.unwrap().as_ref()), expected);
            }
        };
        TEST_ORIGIN
            .scope(None, async { check("unconfigured") })
            .await;
        TEST_ORIGIN
            .scope(Some(DEFAULT.into()), async {
                check("broker");
                vault
                    .put_connector(
                        &history,
                        "google oauth client",
                        json!({"client_id":"custom","client_secret":"private"}).to_string(),
                    )
                    .unwrap();
                check("custom");
            })
            .await;
    }

    #[tokio::test]
    async fn gmail_broker_exchange_and_refresh() {
        if !isolated() {
            return;
        }
        let base = mock(gmail_oauth::scope_string(false)).await;
        TEST_ORIGIN
            .scope(Some(base.clone()), async {
                let temp = tempfile::tempdir().unwrap();
                let history = History::open_at(&temp.path().join("workspace")).unwrap();
                let vault = Vault::fixture();
                let creds = gmail_oauth::load_client_config(&history, Some(&vault))
                    .unwrap()
                    .unwrap();
                let endpoints = gmail_oauth::OAuthEndpoints {
                    https_only: false,
                    profile_url: format!("{base}/profile"),
                    userinfo_url: format!("{base}/profile"),
                    ..Default::default()
                };
                let store = gmail_oauth::PendingStore::new();
                let (url, _) = store
                    .begin(
                        history.file(),
                        &creds,
                        REDIRECT,
                        "",
                        false,
                        &endpoints.auth_url,
                    )
                    .unwrap();
                let (state, code) = params(&base, url);
                let account = gmail_oauth::complete_callback_with_endpoints(
                    &history, &vault, &store, &endpoints, &state, &code,
                )
                .await
                .unwrap();
                let key: String = history
                    .db()
                    .unwrap()
                    .query_row(
                        "SELECT vault_token_key FROM gmail_accounts WHERE id=?1",
                        [account.id],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    gmail_oauth::refresh_access_token(&history, &vault, &endpoints, &key, true)
                        .await
                        .unwrap(),
                    "fresh"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn google_oauth_inplace_reconnect_preserves_id_label_and_grants_and_clears_error() {
        if !isolated() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        let creds = Credentials::fixture("cid-reconnect");
        vault
            .put_connector(
                &history,
                "google oauth client",
                json!({"client_id": creds.id(), "client_secret": creds.secret()}).to_string(),
            )
            .unwrap();

        // 1. Gmail in-place reconnect via mock token server
        let gmail_scope = gmail_oauth::scope_string(true);
        let gmail_scope_clone = gmail_scope.clone();
        let drive_scope = gdrive_oauth::SCOPE_READ_WRITE.to_owned();
        let cal_scope = gcal_oauth::oauth_scope_string(true).to_owned();
        let app = Router::new()
            .route(
                "/gmail/token",
                post(move || {
                    let s = gmail_scope_clone.clone();
                    async move {
                        Json(json!({"scope": s, "access_token": "gmail-access-2", "refresh_token": "gmail-refresh-2", "expires_in": 3600}))
                    }
                }),
            )
            .route(
                "/drive/token",
                post(move || {
                    let s = drive_scope.clone();
                    async move {
                        Json(json!({"scope": s, "access_token": "drive-access-2", "refresh_token": "drive-refresh-2", "expires_in": 3600}))
                    }
                }),
            )
            .route(
                "/cal/token",
                post(move || {
                    let s = cal_scope.clone();
                    async move {
                        Json(json!({"scope": s, "access_token": "cal-access-2", "refresh_token": "cal-refresh-2", "expires_in": 3600}))
                    }
                }),
            )
            .route(
                "/profile",
                get(|| async { Json(json!({"emailAddress": "apexconsulting.bkk@gmail.com", "email": "apexconsulting.bkk@gmail.com"})) }),
            )
            .route(
                "/calendars/primary",
                get(|| async { Json(json!({"timeZone": "Asia/Bangkok"})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // Seed existing errored Gmail, Drive, Calendar accounts with bot grants & custom labels
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO gmail_accounts (id, email, label, scopes, enabled, vault_token_key, last_error, created_ms, updated_ms)
                 VALUES ('gm-apex', 'apexconsulting.bkk@gmail.com', 'Apex Consulting', 'read_send', 0, 'gmail token gm-apex', 'Gmail token refresh failed. Open Integrations and click Reconnect on this account.', 100, 100)",
                [],
            ).unwrap();
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('gm-apex', 'Apex', 'read_send', 100)",
                [],
            ).unwrap();

            db.execute(
                "INSERT INTO gdrive_accounts (id, email, label, scopes, root_folder_id, enabled, vault_token_key, last_error, created_ms, updated_ms)
                 VALUES ('gd-apex', 'apexconsulting.bkk@gmail.com', 'Apex Drive', 'read_write', 'folder_root_1', 0, 'gdrive token gd-apex', 'Token expired', 100, 100)",
                [],
            ).unwrap();
            db.execute(
                "INSERT INTO gdrive_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('gd-apex', 'Apex', 'read_write', 100)",
                [],
            ).unwrap();

            db.execute(
                "INSERT INTO gcal_accounts (id, email, label, scopes, default_calendar_id, timezone, enabled, vault_token_key, last_error, created_ms, updated_ms)
                 VALUES ('gc-apex', 'apexconsulting.bkk@gmail.com', 'Apex Calendar', 'read_write', 'primary', 'UTC', 0, 'gcal token gc-apex', 'Token expired', 100, 100)",
                [],
            ).unwrap();
            db.execute(
                "INSERT INTO gcal_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('gc-apex', 'Apex', 'read_write', 100)",
                [],
            ).unwrap();
        }

        // Verify Gmail reconnect preserves id, label, grants, updates token & clears last_error
        let gm_store = gmail_oauth::PendingStore::new();
        let gm_endpoints = gmail_oauth::OAuthEndpoints {
            https_only: false,
            token_url: format!("{base}/gmail/token"),
            profile_url: format!("{base}/profile"),
            userinfo_url: format!("{base}/profile"),
            ..Default::default()
        };
        let (gm_url, gm_state) = gm_store
            .begin_with_hint(
                history.file(),
                &creds,
                REDIRECT,
                "",
                true,
                &gm_endpoints.auth_url,
                Some("apexconsulting.bkk@gmail.com"),
            )
            .unwrap();
        assert!(gm_url.query_pairs().any(|(k, v)| k == "login_hint" && v == "apexconsulting.bkk@gmail.com"));
        let gm_connected = gmail_oauth::complete_callback_with_endpoints(
            &history, &vault, &gm_store, &gm_endpoints, &gm_state, "code-gm",
        )
        .await
        .unwrap();
        assert_eq!(gm_connected.id, "gm-apex");
        assert_eq!(gm_connected.scopes, "read_send");

        // Verify Drive reconnect preserves id, label, root_folder_id, grants, clears last_error
        let gd_store = gdrive_oauth::FlowStore::default();
        let gd_url = gd_store
            .begin_with_hint(&creds, REDIRECT.into(), "".into(), true, None, Some("apexconsulting.bkk@gmail.com"))
            .unwrap();
        let gd_state = gd_url.query_pairs().find(|(k, _)| k == "state").unwrap().1.into_owned();
        let gd_flow = gd_store.take(&gd_state).unwrap().unwrap();
        let http = gdrive_oauth::http_client(false).unwrap();
        let (gd_id, _) = gdrive_oauth::complete_exchange(
            &history,
            &vault,
            &creds,
            gd_flow,
            "code-gd",
            &http,
            &Url::parse(&format!("{base}/drive/token")).unwrap(),
            &Url::parse(&format!("{base}/profile")).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(gd_id, "gd-apex");

        // Verify Calendar reconnect preserves id, label, grants, clears last_error
        let gc_store = gcal_oauth::PendingStore::default();
        let gc_endpoints = gcal_oauth::OAuthEndpoints {
            auth_url: Url::parse("https://accounts.google.com/o/oauth2/v2/auth").unwrap(),
            token_url: Url::parse(&format!("{base}/cal/token")).unwrap(),
            userinfo_url: Url::parse(&format!("{base}/profile")).unwrap(),
            calendar_api_base: Url::parse(&base).unwrap(),
        };
        let gc_url = gc_store
            .begin_with_hint(&creds, REDIRECT, "".into(), true, &gc_endpoints.auth_url, Some("apexconsulting.bkk@gmail.com"))
            .unwrap();
        let gc_state = gc_url.query_pairs().find(|(k, _)| k == "state").unwrap().1.into_owned();
        let gc_email = gcal_oauth::complete_oauth_flow(
            &history, &vault, &gc_store, &http, &gc_endpoints, &creds, &gc_state, "code-gc",
        )
        .await
        .unwrap();
        assert_eq!(gc_email, "apexconsulting.bkk@gmail.com");

        // Assert SQLite rows & grants across all 3 Google connectors
        let db = history.db().unwrap();
        let (gm_label, gm_scopes, gm_enabled, gm_err): (String, String, i64, Option<String>) = db
            .query_row("SELECT label, scopes, enabled, last_error FROM gmail_accounts WHERE id = 'gm-apex'", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap();
        assert_eq!((gm_label.as_str(), gm_scopes.as_str(), gm_enabled, gm_err), ("Apex Consulting", "read_send", 1, None));
        let gm_grant: String = db.query_row("SELECT access FROM gmail_bot_grants WHERE account_id = 'gm-apex' AND bot_name = 'Apex'", [], |r| r.get(0)).unwrap();
        assert_eq!(gm_grant, "read_send");

        let (gd_label, gd_scopes, gd_root, gd_enabled, gd_err): (String, String, Option<String>, i64, Option<String>) = db
            .query_row("SELECT label, scopes, root_folder_id, enabled, last_error FROM gdrive_accounts WHERE id = 'gd-apex'", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap();
        assert_eq!((gd_label.as_str(), gd_scopes.as_str(), gd_root.as_deref(), gd_enabled, gd_err), ("Apex Drive", "read_write", Some("folder_root_1"), 1, None));
        let gd_grant: String = db.query_row("SELECT access FROM gdrive_bot_grants WHERE account_id = 'gd-apex' AND bot_name = 'Apex'", [], |r| r.get(0)).unwrap();
        assert_eq!(gd_grant, "read_write");

        let (gc_label, gc_scopes, gc_enabled, gc_err): (String, String, i64, Option<String>) = db
            .query_row("SELECT label, scopes, enabled, last_error FROM gcal_accounts WHERE id = 'gc-apex'", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap();
        assert_eq!((gc_label.as_str(), gc_scopes.as_str(), gc_enabled, gc_err), ("Apex Calendar", "read_write", 1, None));
        let gc_grant: String = db.query_row("SELECT access FROM gcal_bot_grants WHERE account_id = 'gc-apex' AND bot_name = 'Apex'", [], |r| r.get(0)).unwrap();
        assert_eq!(gc_grant, "read_write");
    }
}
