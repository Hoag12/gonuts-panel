//! GoNuts panel Rust server.
//!
//! Task 1 of the migration only proves the toolchain and the recorded-behavior
//! harness: this binary answers `/healthz` exactly like the Go original and
//! nothing else. Later tasks add the configuration, state, auth, relay, and web
//! modules, and task 10 replaces this entry point with the production assembly.

use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

/// Environment variable naming the listen address, matching the Go panel.
const ADDR_ENV: &str = "GONUTS_ADDR";

/// Default listen address. The Go panel defaults to `:8080`; the skeleton
/// binds loopback until the configuration module owns that exact behavior, so
/// a stray start never exposes the port on every interface.
const DEFAULT_ADDR: &str = "127.0.0.1:8080";

fn router() -> Router {
    Router::new().route("/healthz", get(healthz))
}

/// `GET /healthz` answers `{"ok":true}` with the JSON content type, as the Go
/// panel's `writeJSON` does.
async fn healthz() -> Json<Value> {
    Json(json!({ "ok": true }))
}

/// Resolves the listen address from the environment.
fn bind_addr(value: Option<&str>) -> String {
    match value.map(str::trim) {
        Some(value) if !value.is_empty() => value.to_owned(),
        _ => DEFAULT_ADDR.to_owned(),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr = bind_addr(std::env::var(ADDR_ENV).ok().as_deref());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    eprintln!("gonuts-panel listening on {addr}");
    axum::serve(listener, router())
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// Resolves on Ctrl-C so `cargo run` and the recording harness stop cleanly.
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn body_of(response: axum::response::Response) -> (StatusCode, String, Vec<u8>) {
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes()
            .to_vec();
        (status, content_type, bytes)
    }

    #[tokio::test]
    async fn healthz_returns_ok_json() {
        let response = router()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        let (status, content_type, body) = body_of(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, "application/json");
        assert_eq!(body, br#"{"ok":true}"#);
    }

    #[tokio::test]
    async fn unknown_route_is_not_found() {
        let response = router()
            .oneshot(
                Request::builder()
                    .uri("/dashboard")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn bind_addr_prefers_the_environment() {
        assert_eq!(bind_addr(Some("0.0.0.0:9000")), "0.0.0.0:9000");
        assert_eq!(bind_addr(Some("  127.0.0.1:1  ")), "127.0.0.1:1");
    }

    #[test]
    fn bind_addr_defaults_to_loopback() {
        assert_eq!(bind_addr(None), DEFAULT_ADDR);
        assert_eq!(bind_addr(Some("   ")), DEFAULT_ADDR);
    }
}
