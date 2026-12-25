use super::*;
use axum::{Form, routing::post};

const REDIRECT: &str = "http://127.0.0.1:8787/api/integrations/google/oauth/callback";
const GMAIL: &str =
    "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/userinfo.email";
const STATE: &str = "random-client-state-1234";
#[test]
fn signed_state_rejects_tamper_and_expiry() {
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"key");
    let token = sign(
        &key,
        &Claims {
            service: "gmail".into(),
            scopes: GMAIL.into(),
            code: None,
            client_state: STATE.into(),
            redirect_uri: REDIRECT.into(),
            exp: 600,
        },
    );
    assert_eq!(verify(&key, &token, 599).unwrap().client_state, STATE);
    assert!(verify(&key, &token, 600).is_err());
    let mut changed = verify(&key, &token, 1).unwrap();
    changed.scopes = GMAIL.replace("gmail.readonly", "drive");
    assert!(verify(&key, &sign(&key, &changed), 1).is_err());
    changed.service = "gdrive".into();
    let payload = B64.encode(serde_json::to_vec(&changed).unwrap());
    let (_, signature) = token.split_once('.').unwrap();
    assert!(verify(&key, &format!("{payload}.{signature}"), 1).is_err());
}
#[test]
fn strict_redirects() {
    for port in ["1", "54321", "65535"] {
        assert!(loopback(&REDIRECT.replace("8787", port)).is_ok());
    }
    for host in [
        "localhost",
        "127.1",
        "127.0.0.1@evil.org",
        "user@127.0.0.1",
        "[::1]",
        "evil.org",
        "127.0.0.1.evil.org",
    ] {
        assert!(loopback(&REDIRECT.replace("127.0.0.1", host)).is_err());
    }
    for bad in [
        REDIRECT.replace("http:", "https:"),
        REDIRECT.replace(":8787", ""),
        REDIRECT.replace("8787", "0"),
        REDIRECT.replace("8787", "65536"),
        REDIRECT.replace("google", "x/../google"),
        format!("{REDIRECT}#"),
        format!("{REDIRECT}?url=x"),
    ] {
        assert!(loopback(&bad).is_err());
    }
    for name in ["google", "gmail", "gdrive", "gcal"] {
        assert!(loopback(&REDIRECT.replace("google", name)).is_ok())
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap()
    });
    format!("http://{addr}")
}
const CALLBACK: &str = "https://oauth.example.org/v1/google/oauth/callback";
async fn fixture(scope: Option<&'static str>) -> (Client, String) {
    let google = serve(Router::new().route(
        "/token",
        post(
            move |Form(form): Form<HashMap<String, String>>| async move {
                assert_eq!(form["client_id"], "id");
                assert_eq!(form["client_secret"], "secret");
                let mut response = if form["grant_type"] == "authorization_code" {
                    assert_eq!(form["redirect_uri"], CALLBACK);
                    assert_eq!(form["code"], "x&y");
                    assert_eq!(form["code_verifier"], "v".repeat(43));
                    json!({"refresh_token":"rotating","access_token":"initial"})
                } else {
                    assert_eq!(form["refresh_token"], "rotating");
                    assert!(!form.contains_key("redirect_uri"));
                    json!({"access_token":"fresh"})
                };
                if let Some(scope) = scope {
                    response["scope"] = json!(scope);
                }
                Json(response)
            },
        ),
    ))
    .await;
    let app = Arc::new(Broker {
        id: "id".into(),
        secret: "secret".into(),
        key: hmac::Key::new(hmac::HMAC_SHA256, b"key"),
        callback: CALLBACK.into(),
        token_url: format!("{google}/token"),
        http: Client::new(),
        limits: Mutex::default(),
    });
    (
        Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        format!("{}/v1/google/oauth", serve(routes(app)).await),
    )
}

fn location(r: reqwest::Response) -> Url {
    assert_eq!(r.status(), Status::FOUND);
    assert_eq!(r.headers()["cache-control"], "no-store");
    Url::parse(r.headers()["location"].to_str().unwrap()).unwrap()
}
#[tokio::test]
async fn oauth_roundtrip() {
    let (http, base) = fixture(Some(GMAIL)).await;
    let challenge = B64.encode([42; 32]);
    let mut q = [
        ("redirect_uri", REDIRECT),
        ("state", STATE),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("scope", GMAIL),
        ("service", "gmail"),
    ];
    let google = location(
        http.get(format!("{base}/start"))
            .query(&q)
            .send()
            .await
            .unwrap(),
    );
    assert_eq!(google.host_str(), Some("accounts.google.com"));
    let pairs: HashMap<_, _> = google.query_pairs().collect();
    assert_eq!(pairs["redirect_uri"], CALLBACK);
    assert_eq!(pairs["code_challenge"], challenge);
    assert_eq!(pairs["prompt"], "consent");
    assert_eq!(pairs["access_type"], "offline");
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"key");
    let claims = verify(&key, &pairs["state"], now()).unwrap();
    assert_eq!(claims.service, "gmail");
    assert_eq!(claims.scopes, GMAIL);
    assert!(claims.code.is_none());
    let mut ticket = String::new();
    for (field, val) in [("code", "x&y"), ("error", "access_denied")] {
        let url = location(
            http.get(format!("{base}/callback"))
                .query(&[("state", pairs["state"].as_ref()), (field, val)])
                .send()
                .await
                .unwrap(),
        );
        assert_eq!(url.as_str().split('?').next().unwrap(), REDIRECT);
        let back: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(back["state"], STATE);
        if field == "code" {
            ticket = back[field].to_string();
            assert_eq!(
                verify(&key, &ticket, now()).unwrap().code.as_deref(),
                Some(val)
            );
        } else {
            assert_eq!(back[field], val);
        }
    }
    let gmail_modify = format!("{GMAIL} https://www.googleapis.com/auth/gmail.modify");
    for (index, bad) in [
        (0, "https://evil.org"),
        (1, ""),
        (2, "short"),
        (3, "plain"),
        (4, "https://www.googleapis.com/auth/gmail.send"),
        (4, gmail_modify.as_str()),
        (5, "gdrive"),
    ] {
        let old = q[index].1;
        q[index].1 = bad;
        assert_eq!(
            http.get(format!("{base}/start"))
                .query(&q)
                .send()
                .await
                .unwrap()
                .status(),
            BAD
        );
        q[index].1 = old;
    }
    for (request, expected) in [
        (
            json!({"grant_type":"authorization_code","code":ticket,"code_verifier":"v".repeat(43)}),
            "initial",
        ),
        (
            json!({"grant_type":"refresh_token","refresh_token":"rotating"}),
            "fresh",
        ),
    ] {
        let result = http
            .post(format!("{base}/token"))
            .json(&request)
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        assert_eq!(result["access_token"], expected);
    }
}
#[tokio::test]
async fn body_and_rate_limits() {
    let (http, base) = fixture(Some(GMAIL)).await;
    let req = || http.post(format!("{base}/token"));
    assert_eq!(
        req()
            .json(&"a".repeat(16384))
            .send()
            .await
            .unwrap()
            .status(),
        Status::PAYLOAD_TOO_LARGE
    );
    for _ in 1..60 {
        assert_ne!(
            req().json(&json!({})).send().await.unwrap().status(),
            Status::TOO_MANY_REQUESTS
        )
    }
    assert_eq!(
        req().json(&json!({})).send().await.unwrap().status(),
        Status::TOO_MANY_REQUESTS
    );
    assert_ne!(
        req()
            .header("X-Real-IP", "192.0.2.1")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        Status::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn rejects_unapproved_google_scopes_on_exchange_and_refresh() {
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"key");
    let ticket = sign(
        &key,
        &Claims {
            service: "gdrive".into(),
            scopes: GMAIL.replace("gmail.readonly", "drive.readonly"),
            client_state: STATE.into(),
            redirect_uri: REDIRECT.into(),
            code: Some("x&y".into()),
            exp: now() + 120,
        },
    );
    let exchange =
        json!({"grant_type":"authorization_code","code":ticket,"code_verifier":"v".repeat(43)});
    let refresh = json!({"grant_type":"refresh_token","refresh_token":"rotating"});
    for (scope, refresh_ok) in [
        (
            Some(
                "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/gmail.modify",
            ),
            false,
        ),
        (
            Some(
                "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/gmail.send",
            ),
            true,
        ),
        (Some(""), false),
        (None, true),
        (Some(GMAIL), true),
        (
            Some(
                "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/userinfo.email",
            ),
            true,
        ),
    ] {
        let (http, base) = fixture(scope).await;
        for (request, allowed) in [(&exchange, false), (&refresh, refresh_ok)] {
            let response = http
                .post(format!("{base}/token"))
                .json(request)
                .send()
                .await
                .unwrap();
            if allowed {
                assert_eq!(response.status(), Status::OK);
            } else {
                assert_eq!(response.status(), BAD);
                assert!(response.bytes().await.unwrap().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn rejects_unsigned_codes_and_unknown_grants() {
    let (http, base) = fixture(Some(GMAIL)).await;
    for body in [
        json!({"grant_type":"authorization_code","code":"x&y","code_verifier":"v".repeat(43)}),
        json!({"grant_type":"password","refresh_token":"rotating"}),
    ] {
        let response = http
            .post(format!("{base}/token"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(response.status().is_client_error());
    }
}

#[tokio::test]
async fn accepts_openid_and_email_returned_scopes_on_exchange_and_refresh() {
    const GMAIL_SEND: &str =
        "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/userinfo.email";
    const DRIVE_RO: &str =
        "https://www.googleapis.com/auth/drive.readonly https://www.googleapis.com/auth/userinfo.email";
    const DRIVE_RW: &str =
        "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/userinfo.email";
    const GCAL_RO: &str =
        "https://www.googleapis.com/auth/calendar.readonly https://www.googleapis.com/auth/userinfo.email";
    const GCAL_RW: &str =
        "https://www.googleapis.com/auth/calendar.events https://www.googleapis.com/auth/calendar.readonly https://www.googleapis.com/auth/userinfo.email";

    let key = hmac::Key::new(hmac::HMAC_SHA256, b"key");
    let cases: &[(&str, &str, &[&'static str])] = &[
        (
            "gmail",
            GMAIL,
            &[
                "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/userinfo.email openid",
                "https://www.googleapis.com/auth/gmail.readonly email openid",
                "openid https://www.googleapis.com/auth/userinfo.email email https://www.googleapis.com/auth/gmail.readonly",
            ],
        ),
        (
            "gmail",
            GMAIL_SEND,
            &[
                "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/userinfo.email openid",
                "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send email openid",
            ],
        ),
        (
            "gdrive",
            DRIVE_RO,
            &[
                "https://www.googleapis.com/auth/drive.readonly https://www.googleapis.com/auth/userinfo.email openid",
                "https://www.googleapis.com/auth/drive.readonly email openid",
            ],
        ),
        (
            "gdrive",
            DRIVE_RW,
            &[
                "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/userinfo.email openid",
                "https://www.googleapis.com/auth/drive email openid",
            ],
        ),
        (
            "gcal",
            GCAL_RO,
            &[
                "https://www.googleapis.com/auth/calendar.readonly https://www.googleapis.com/auth/userinfo.email openid",
                "https://www.googleapis.com/auth/calendar.readonly email openid",
            ],
        ),
        (
            "gcal",
            GCAL_RW,
            &[
                "https://www.googleapis.com/auth/calendar.events https://www.googleapis.com/auth/calendar.readonly https://www.googleapis.com/auth/userinfo.email openid",
                "https://www.googleapis.com/auth/calendar.events https://www.googleapis.com/auth/calendar.readonly email openid",
            ],
        ),
    ];

    for &(service, requested, returned_variants) in cases {
        let ticket = sign(
            &key,
            &Claims {
                service: service.into(),
                scopes: requested.into(),
                client_state: STATE.into(),
                redirect_uri: REDIRECT.into(),
                code: Some("x&y".into()),
                exp: now() + 120,
            },
        );
        let exchange = json!({
            "grant_type": "authorization_code",
            "code": ticket,
            "code_verifier": "v".repeat(43)
        });
        let refresh = json!({"grant_type": "refresh_token", "refresh_token": "rotating"});
        for &returned in returned_variants {
            let (http, base) = fixture(Some(returned)).await;
            for (request, expected_token) in [(&exchange, "initial"), (&refresh, "fresh")] {
                let res = http
                    .post(format!("{base}/token"))
                    .json(request)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    res.status(),
                    Status::OK,
                    "expected 200 OK for service={service} returned={returned}"
                );
                let body: serde_json::Value = res.json().await.unwrap();
                assert_eq!(body["access_token"], expected_token);
            }
        }
    }

    // Refresh may also return combined drive + drive.readonly + email + openid.
    let (http, base) = fixture(Some(
        "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/drive.readonly email openid",
    ))
    .await;
    let res = http
        .post(format!("{base}/token"))
        .json(&json!({"grant_type": "refresh_token", "refresh_token": "rotating"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), Status::OK);
}

#[tokio::test]
async fn rejects_unapproved_returned_scopes_and_strict_start_scopes() {
    const GCAL_RO: &str =
        "https://www.googleapis.com/auth/calendar.readonly https://www.googleapis.com/auth/userinfo.email";

    let key = hmac::Key::new(hmac::HMAC_SHA256, b"key");
    let make_ticket = |service: &str, scopes: &str| {
        sign(
            &key,
            &Claims {
                service: service.into(),
                scopes: scopes.into(),
                client_state: STATE.into(),
                redirect_uri: REDIRECT.into(),
                code: Some("x&y".into()),
                exp: now() + 120,
            },
        )
    };
    let gmail_exchange = json!({
        "grant_type": "authorization_code",
        "code": make_ticket("gmail", GMAIL),
        "code_verifier": "v".repeat(43)
    });
    let gcal_ro_exchange = json!({
        "grant_type": "authorization_code",
        "code": make_ticket("gcal", GCAL_RO),
        "code_verifier": "v".repeat(43)
    });
    let refresh = json!({"grant_type": "refresh_token", "refresh_token": "rotating"});

    // Always rejected on both exchange and refresh:
    for bad_scope in [
        "openid",
        "email openid",
        "https://www.googleapis.com/auth/userinfo.email openid",
        "https://www.googleapis.com/auth/gmail.send email openid",
        "https://www.googleapis.com/auth/gmail.readonly email openid profile",
        "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile openid",
        "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.modify email openid",
    ] {
        let (http, base) = fixture(Some(bad_scope)).await;
        for req in [&gmail_exchange, &refresh] {
            let res = http
                .post(format!("{base}/token"))
                .json(req)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), BAD, "expected 400 for scope={bad_scope}");
            assert!(res.bytes().await.unwrap().is_empty());
        }
    }

    // gmail.send returned for a readonly Gmail request -> rejected on exchange.
    let (http, base) = fixture(Some(
        "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send email openid",
    ))
    .await;
    let res = http
        .post(format!("{base}/token"))
        .json(&gmail_exchange)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), BAD);

    // Full /start -> /callback -> /token roundtrip for Gmail read+send with openid/email.
    const GMAIL_SEND: &str =
        "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/userinfo.email";
    let (http, base) = fixture(Some(
        "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send email openid",
    ))
    .await;
    let challenge = B64.encode([42; 32]);
    let google = location(
        http.get(format!("{base}/start"))
            .query(&[
                ("redirect_uri", REDIRECT),
                ("state", STATE),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("scope", GMAIL_SEND),
                ("service", "gmail"),
            ])
            .send()
            .await
            .unwrap(),
    );
    let pairs: HashMap<_, _> = google.query_pairs().collect();
    let cb = location(
        http.get(format!("{base}/callback"))
            .query(&[("state", pairs["state"].as_ref()), ("code", "x&y")])
            .send()
            .await
            .unwrap(),
    );
    let back: HashMap<_, _> = cb.query_pairs().collect();
    let send_ticket = back["code"].to_string();
    for (req, expected) in [
        (
            json!({"grant_type": "authorization_code", "code": send_ticket, "code_verifier": "v".repeat(43)}),
            "initial",
        ),
        (
            json!({"grant_type": "refresh_token", "refresh_token": "rotating"}),
            "fresh",
        ),
    ] {
        let res = http
            .post(format!("{base}/token"))
            .json(&req)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), Status::OK);
        let body: serde_json::Value = res.json().await.unwrap();
        assert_eq!(body["access_token"], expected);
    }

    // Drive returned for a Gmail request -> rejected on exchange.
    let (http, base) = fixture(Some(
        "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/userinfo.email openid",
    ))
    .await;
    let res = http
        .post(format!("{base}/token"))
        .json(&gmail_exchange)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), BAD);

    // calendar.events returned for a readonly Calendar request -> rejected on exchange.
    let (http, base) = fixture(Some(
        "https://www.googleapis.com/auth/calendar.events https://www.googleapis.com/auth/calendar.readonly email openid",
    ))
    .await;
    let res = http
        .post(format!("{base}/token"))
        .json(&gcal_ro_exchange)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), BAD);

    // Strict /start contract: incoming start with openid or bare email is still rejected.
    let challenge = B64.encode([42; 32]);
    let (http, base) = fixture(Some(GMAIL)).await;
    for bad_start_scope in [
        "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/userinfo.email openid",
        "https://www.googleapis.com/auth/gmail.readonly email",
        "https://www.googleapis.com/auth/gmail.readonly email openid",
        "openid",
    ] {
        let res = http
            .get(format!("{base}/start"))
            .query(&[
                ("redirect_uri", REDIRECT),
                ("state", STATE),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("scope", bad_start_scope),
                ("service", "gmail"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            BAD,
            "expected /start to reject scope={bad_start_scope}"
        );
    }
}

#[tokio::test]
async fn accepts_gmail_compose_and_legacy_sets_and_blocks_escalation() {
    const GMAIL_SEND: &str =
        "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/userinfo.email";
    const GMAIL_COMPOSE: &str =
        "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/gmail.compose";

    let challenge = B64.encode([42; 32]);

    // 1. Both legacy (readonly, read+send) and new (read+send+compose) sets complete /start -> /callback -> /token + refresh.
    for (requested, returned) in [
        (GMAIL, "https://www.googleapis.com/auth/gmail.readonly email openid"),
        (
            GMAIL_SEND,
            "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send email openid",
        ),
        (
            GMAIL_COMPOSE,
            "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/gmail.compose https://www.googleapis.com/auth/userinfo.email openid",
        ),
        (
            GMAIL_COMPOSE,
            "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/gmail.compose email openid",
        ),
    ] {
        let (http, base) = fixture(Some(returned)).await;
        let google = location(
            http.get(format!("{base}/start"))
                .query(&[
                    ("redirect_uri", REDIRECT),
                    ("state", STATE),
                    ("code_challenge", challenge.as_str()),
                    ("code_challenge_method", "S256"),
                    ("scope", requested),
                    ("service", "gmail"),
                ])
                .send()
                .await
                .unwrap(),
        );
        let pairs: HashMap<_, _> = google.query_pairs().collect();
        let cb = location(
            http.get(format!("{base}/callback"))
                .query(&[("state", pairs["state"].as_ref()), ("code", "x&y")])
                .send()
                .await
                .unwrap(),
        );
        let back: HashMap<_, _> = cb.query_pairs().collect();
        let ticket = back["code"].to_string();
        for (req, expected) in [
            (
                json!({"grant_type": "authorization_code", "code": ticket, "code_verifier": "v".repeat(43)}),
                "initial",
            ),
            (
                json!({"grant_type": "refresh_token", "refresh_token": "rotating"}),
                "fresh",
            ),
        ] {
            let res = http
                .post(format!("{base}/token"))
                .json(&req)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), Status::OK, "expected OK for {requested} -> {returned}");
            let body: serde_json::Value = res.json().await.unwrap();
            assert_eq!(body["access_token"], expected);
        }
    }

    // 2. Unapproved compose combinations are rejected at /start and /token.
    for bad in [
        "https://www.googleapis.com/auth/gmail.compose",
        "https://www.googleapis.com/auth/gmail.compose https://www.googleapis.com/auth/userinfo.email",
        "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.compose https://www.googleapis.com/auth/userinfo.email",
        "https://www.googleapis.com/auth/gmail.compose https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/userinfo.email",
    ] {
        let (http, base) = fixture(Some(bad)).await;
        let res = http
            .get(format!("{base}/start"))
            .query(&[
                ("redirect_uri", REDIRECT),
                ("state", STATE),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("scope", bad),
                ("service", "gmail"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), BAD, "expected /start 400 for {bad}");

        let refresh_res = http
            .post(format!("{base}/token"))
            .json(&json!({"grant_type": "refresh_token", "refresh_token": "rotating"}))
            .send()
            .await
            .unwrap();
        assert_eq!(refresh_res.status(), BAD, "expected refresh 400 for {bad}");
    }

    // 3. Escalating an old read+send or readonly request to gmail.compose on exchange is rejected.
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"key");
    for lower_requested in [GMAIL, GMAIL_SEND] {
        let ticket = sign(
            &key,
            &Claims {
                service: "gmail".into(),
                scopes: lower_requested.into(),
                client_state: STATE.into(),
                redirect_uri: REDIRECT.into(),
                code: Some("x&y".into()),
                exp: now() + 120,
            },
        );
        let (http, base) = fixture(Some(GMAIL_COMPOSE)).await;
        let res = http
            .post(format!("{base}/token"))
            .json(&json!({
                "grant_type": "authorization_code",
                "code": ticket,
                "code_verifier": "v".repeat(43)
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            BAD,
            "expected escalation from {lower_requested} to compose to be rejected"
        );
    }
}
