//! Browser-facing HTTP integration tests: routing, security headers, sign-in,
//! dashboard state, pairing, assets, Swarm capabilities, and missing panel ids.

use std::collections::HashSet;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use gonuts_panel::config::Config;
use gonuts_panel::relay::{Options, RelayHub};
use gonuts_panel::store::Store;
use gonuts_panel::web::Server;

fn config(dir: &std::path::Path) -> Config {
    Config {
        addr: "127.0.0.1:0".into(),
        public_base_url: "http://localhost:8080".into(),
        extra_origins: Vec::new(),
        data_dir: dir.to_path_buf(),
        discord_client_id: String::new(),
        discord_client_secret: String::new(),
        allowed_discord_ids: HashSet::new(),
        trust_proxy: false,
        dev_login: true,
        cookie_secure: false,
        panel_cache_bytes: 1 << 20,
        oauth_authorize_url: "https://discord.example/authorize".into(),
        discord_api_base: "https://discord.example/api".into(),
        discord_enabled: false,
        local_password_hash: String::new(),
        local_password: "test-password".into(),
        local_user: "local".into(),
        remote_state_url: String::new(),
        swarm_secret: vec![7; 32],
        ranking_salt: "ranking-salt".into(),
        hide_local_login: false,
        auth_disabled: false,
        allow_unauth_lan: false,
    }
}

async fn fixture() -> (tempfile::TempDir, Router) {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(Store::open(dir.path()).expect("store"));
    let hub = Arc::new(RelayHub::new(Arc::clone(&store), Options::default()));
    let server = Server::new(config(dir.path()), store, hub).expect("server");
    let router = Server::router(server);
    (dir, router)
}

async fn body(response: axum::response::Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec()
}

fn request(path: &str) -> axum::http::request::Builder {
    Request::builder()
        .uri(path)
        .header(header::HOST, "localhost:8080")
}

fn session_cookie(response: &axum::response::Response) -> String {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("gonuts_session="))
        .and_then(|value| value.split(';').next())
        .expect("session cookie")
        .to_owned()
}

#[tokio::test]
async fn health_root_and_security_headers() {
    let (_dir, router) = fixture().await;
    let response = router
        .clone()
        .oneshot(request("/healthz").body(Body::empty()).expect("request"))
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    for name in [
        header::X_CONTENT_TYPE_OPTIONS,
        header::X_FRAME_OPTIONS,
        header::REFERRER_POLICY,
        header::CONTENT_SECURITY_POLICY,
    ] {
        assert!(response.headers().contains_key(&name), "missing {name}");
    }
    let payload: Value = serde_json::from_slice(&body(response).await).expect("health json");
    assert_eq!(payload, json!({"ok": true}));

    let response = router
        .clone()
        .oneshot(request("/").body(Body::empty()).expect("request"))
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/dashboard")
    );

    let response = router
        .oneshot(request("/missing").body(Body::empty()).expect("request"))
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response
            .headers()
            .get(header::X_FRAME_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
}

#[tokio::test]
async fn signed_out_page_dev_login_and_dashboard_state() {
    let (_dir, router) = fixture().await;
    let response = router
        .clone()
        .oneshot(request("/dashboard").body(Body::empty()).expect("request"))
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(body(response).await).expect("html");
    assert!(html.contains("Sign in"));
    assert!(html.contains("name=\"password\""));

    let response = router
        .clone()
        .oneshot(
            request("/auth/dev?user=Smoke%20User")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::FOUND);
    let cookie = session_cookie(&response);

    let response = router
        .clone()
        .oneshot(
            request("/dashboard")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let html = String::from_utf8(body(response).await).expect("html");
    assert!(html.contains("id=\"initial-state\""));
    assert!(html.contains("dev-smokeuser"));

    let response = router
        .oneshot(
            request("/dashboard/api/state")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let state: Value = serde_json::from_slice(&body(response).await).expect("state json");
    assert!(state["csrf"].as_str().is_some_and(|csrf| !csrf.is_empty()));
    assert_eq!(state["user"]["id"].as_str(), Some("dev-smokeuser"));
    assert!(state["installations"].as_array().is_some_and(Vec::is_empty));
}

#[tokio::test]
async fn pair_code_redeem_check_and_assets() {
    let (_dir, router) = fixture().await;
    let response = router
        .clone()
        .oneshot(
            request("/auth/dev?user=Pair")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let cookie = session_cookie(&response);
    let response = router
        .clone()
        .oneshot(
            request("/dashboard/api/state")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let state: Value = serde_json::from_slice(&body(response).await).expect("state");
    let csrf = state["csrf"].as_str().expect("csrf").to_owned();

    let response = router
        .clone()
        .oneshot(
            request("/dashboard/api/pair/code")
                .method("POST")
                .header(header::COOKIE, &cookie)
                .header("x-gonuts-csrf", &csrf)
                .header(header::ORIGIN, "http://localhost:8080")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let pair: Value = serde_json::from_slice(&body(response).await).expect("pair json");
    let code = pair["code"].as_str().expect("code").to_owned();

    let request_body = json!({
        "code": code,
        "protocols": [1],
        "name": "Smoke Bot",
        "build": "1.0",
        "hive": "",
        "capabilities": ["panel"]
    });
    let response = router
        .clone()
        .oneshot(
            request("/dashboard/api/pair/redeem")
                .method("POST")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(request_body.to_string()))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::CREATED);
    let paired: Value = serde_json::from_slice(&body(response).await).expect("redeem json");
    assert_eq!(paired["installationId"].as_i64(), Some(1));
    assert_eq!(
        paired["wsUrl"].as_str(),
        Some("ws://localhost:8080/dashboard/ws/client")
    );
    let credential = paired["credential"].as_str().expect("credential");

    let response = router
        .clone()
        .oneshot(
            request("/dashboard/api/client/check")
                .method("POST")
                .header(header::AUTHORIZATION, format!("Bearer {credential}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);

    let response = router
        .clone()
        .oneshot(
            request("/assets/Monocraft.ttf")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("font/ttf")
    );
    assert!(!body(response).await.is_empty());

    let response = router
        .clone()
        .oneshot(
            request("/community/v1/capabilities")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let caps: Value = serde_json::from_slice(&body(response).await).expect("caps");
    assert_eq!(caps["enabled"].as_bool(), Some(true));

    let response = router
        .oneshot(
            request("/dashboard/panel/1/")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}
