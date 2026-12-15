use super::*;
use axum::{Form, routing::post};

const REDIRECT: &str = "http://127.0.0.1:8787/api/integrations/google/oauth/callback";
const STATE: &str = "random-client-state-1234";
#[test]
fn signed_state_rejects_tamper_and_expiry() {
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"key");
    let mut token = sign(
        &key,
        &Claims {
            client_state: STATE.into(),
            redirect_uri: REDIRECT.into(),
            exp: 600,
        },
    );
    assert_eq!(verify(&key, &token, 599).unwrap().client_state, STATE);
    assert!(verify(&key, &token, 600).is_err());
    token.replace_range(0..1, "A");
    assert!(verify(&key, &token, 1).is_err());
}
#[test]
fn strict_redirects() {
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
async fn fixture() -> (Client, String) {
    let google = serve(Router::new().route(
        "/token",
        post(|Form(form): Form<HashMap<String, String>>| async move {
            assert_eq!(form["client_id"], "id");
            assert_eq!(form["client_secret"], "secret");
            if form["grant_type"] == "authorization_code" {
                assert_eq!(form["redirect_uri"], CALLBACK);
                assert_eq!(form["code"], "x&y");
                assert_eq!(form["code_verifier"], "v".repeat(43));
                Json(json!({"refresh_token":"rotating","access_token":"initial"}))
            } else {
                assert_eq!(form["refresh_token"], "rotating");
                assert!(!form.contains_key("redirect_uri"));
                Json(json!({"access_token":"fresh"}))
            }
        }),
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
    let (http, base) = fixture().await;
    let challenge = B64.encode([42; 32]);
    let mut q = [
        ("redirect_uri", REDIRECT),
        ("state", STATE),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        (
            "scope",
            "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/userinfo.email",
        ),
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
        assert_eq!(back[field], val);
    }
    for (index, bad) in [
        (0, "https://evil.org"),
        (1, ""),
        (2, "short"),
        (3, "plain"),
        (4, "https://www.googleapis.com/auth/gmail.send"),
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
            json!({"grant_type":"authorization_code","code":"x&y","code_verifier":"v".repeat(43)}),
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
    let (http, base) = fixture().await;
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
