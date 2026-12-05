//! Relayed mod panel: raw page cache, per-session rewrite, GET/POST actions,
//! live image fallback, icon/asset cache, and relay error mapping.
//!
//! Port of `panel/internal/web/panel.go` and `panel/internal/panel/rewrite.go`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::rewrite::rewrite;
use super::{Server, json_response, not_found, text_response};
use crate::model::Installation;
use crate::relay::{PanelResult, RelayError};

pub const PAGE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
pub const ASSET_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const FORM_BYTES: usize = 64 << 10;
const QUERY_BYTES: usize = 64 << 10;
const MAX_PAIRS: usize = 256;

const PANEL_CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; \
script-src 'self' 'unsafe-inline'; connect-src 'self'; font-src 'self'; frame-ancestors 'none'; \
base-uri 'none'";

const LOGO: &[u8] = include_bytes!("../../web/assets/logo.png");
const FONT: &[u8] = include_bytes!("../../web/assets/Monocraft.ttf");

struct CachedPage {
    body: String,
    expires: Instant,
}

struct CachedAsset {
    body: Vec<u8>,
    content_type: String,
    expires: Instant,
}

#[derive(Default)]
struct CacheInner {
    pages: HashMap<String, CachedPage>,
    assets: HashMap<String, CachedAsset>,
    bytes: usize,
}

/// Bounded cache for relayed panel responses. Pages keep raw HTML (CSRF is
/// injected per request); assets share the byte budget.
pub struct PanelCache {
    inner: Mutex<CacheInner>,
    max: usize,
}

impl PanelCache {
    pub fn new(max_bytes: i64) -> PanelCache {
        PanelCache {
            inner: Mutex::new(CacheInner::default()),
            max: if max_bytes > 0 {
                max_bytes as usize
            } else {
                16 << 20
            },
        }
    }

    fn page(&self, key: &str) -> Option<String> {
        let mut inner = lock(&self.inner);
        let page = inner.pages.get(key)?;
        if Instant::now() >= page.expires {
            inner.pages.remove(key);
            return None;
        }
        Some(page.body.clone())
    }

    fn put_page(&self, key: &str, body: String) {
        let mut inner = lock(&self.inner);
        let now = Instant::now();
        inner.pages.retain(|_, page| now < page.expires);
        inner.pages.insert(
            key.to_owned(),
            CachedPage {
                body,
                expires: now + PAGE_TTL,
            },
        );
    }

    fn asset(&self, key: &str) -> Option<(Vec<u8>, String)> {
        let mut inner = lock(&self.inner);
        let asset = inner.assets.get(key)?;
        if Instant::now() >= asset.expires {
            let removed = inner.assets.remove(key).expect("asset");
            inner.bytes = inner.bytes.saturating_sub(removed.body.len());
            return None;
        }
        Some((asset.body.clone(), asset.content_type.clone()))
    }

    fn put_asset(&self, key: &str, body: Vec<u8>, content_type: String) {
        let mut inner = lock(&self.inner);
        if let Some(old) = inner.assets.remove(key) {
            inner.bytes = inner.bytes.saturating_sub(old.body.len());
        }
        inner.bytes += body.len();
        inner.assets.insert(
            key.to_owned(),
            CachedAsset {
                body: body.clone(),
                content_type,
                expires: Instant::now() + ASSET_TTL,
            },
        );
        if inner.bytes > self.max {
            inner.assets.clear();
            inner.bytes = 0;
        }
    }
}

impl Server {
    fn panel_limit(&self, headers: &HeaderMap) -> Result<(), Response> {
        let token = headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .and_then(|header| crate::auth::cookie_value(Some(header), crate::auth::SESSION_COOKIE))
            .unwrap_or_default();
        if self.limiter.allow(
            &format!("panel:{}", crate::crypto::hash_token(&token)),
            Instant::now(),
        ) {
            Ok(())
        } else {
            Err(json_response(
                StatusCode::TOO_MANY_REQUESTS,
                &json!({"message": "too many panel requests", "status": 429}),
            ))
        }
    }

    fn panel_session(&self, headers: &HeaderMap) -> Option<crate::model::Session> {
        let token = headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .and_then(|header| {
                crate::auth::cookie_value(Some(header), crate::auth::SESSION_COOKIE)
            })?;
        self.store.session(&token, SystemTime::now())
    }

    fn panel_installation(&self, owner: &str, raw: &str) -> Result<Installation, Response> {
        let Ok(id) = raw.parse::<i64>() else {
            return Err(not_found());
        };
        if id <= 0 {
            return Err(not_found());
        }
        let Some(installation) = self.store.installation(id) else {
            return Err(not_found());
        };
        if installation.discord_id != owner {
            return Err(not_found());
        }
        Ok(installation)
    }
}

pub async fn panel_page(
    State(server): State<Arc<Server>>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(session) = server.panel_session(&headers) else {
        return super::redirect(StatusCode::FOUND, "/dashboard");
    };
    if let Err(response) = server.panel_limit(&headers) {
        return response;
    }
    let installation = match server.panel_installation(&session.discord_id, &raw_id) {
        Ok(installation) => installation,
        Err(response) => return response,
    };
    let key = format!("{}|{}", installation.id, installation.build);
    let mut raw = server.panel_cache.page(&key);
    if raw.is_none() {
        match server
            .hub
            .panel_request(installation.id, json!({"op": "page"}))
            .await
        {
            Ok(result) if result.status == 200 => {
                let page = String::from_utf8_lossy(&result.body).into_owned();
                server.panel_cache.put_page(&key, page.clone());
                raw = Some(page);
            }
            Ok(result) => {
                return text_response(
                    panel_refused_status(result.status),
                    "the client refused the panel page",
                );
            }
            Err(error) => {
                if let Some(cached) = server.panel_cache.page(&key) {
                    raw = Some(cached);
                } else if matches!(error, RelayError::Offline) {
                    return panel_offline();
                } else {
                    return panel_failure(error);
                }
            }
        }
    }
    let Some(raw) = raw else {
        return panel_offline();
    };
    let body = rewrite(&raw, &session.csrf);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_SECURITY_POLICY, PANEL_CSP)
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub async fn panel_get(
    State(server): State<Arc<Server>>,
    Path((raw_id, path)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let Some(session) = server.panel_session(&headers) else {
        return not_found();
    };
    if let Err(response) = server.panel_limit(&headers) {
        return response;
    }
    let installation = match server.panel_installation(&session.discord_id, &raw_id) {
        Ok(installation) => installation,
        Err(response) => return response,
    };
    let path = path.trim_start_matches('/');
    match path {
        "state" => panel_data(&server, installation.id, json!({"op": "state"})).await,
        "panel.png" => panel_image(&server, &installation).await,
        "logo.png" => panel_static(LOGO, "image/png"),
        "font.ttf" => panel_static(FONT, "font/ttf"),
        _ if path.starts_with("api/") => {
            let name = &path[4..];
            if !valid_name(name) {
                return not_found();
            }
            let Some(query) = panel_query(uri.query().unwrap_or("")) else {
                return text_response(StatusCode::BAD_REQUEST, "the panel query is too large");
            };
            panel_data(
                &server,
                installation.id,
                json!({"op": "data", "name": name, "query": query}),
            )
            .await
        }
        _ if path.starts_with("item/") => {
            let item = path
                .trim_start_matches("item/")
                .strip_suffix(".png")
                .unwrap_or("");
            if !valid_item(item) {
                return not_found();
            }
            panel_asset(
                &server,
                installation.id,
                path,
                json!({"op": "icon", "item": item}),
            )
            .await
        }
        _ => not_found(),
    }
}

pub async fn panel_post(
    State(server): State<Arc<Server>>,
    Path((raw_id, path)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if headers
        .get("x-gonuts")
        .and_then(|value| value.to_str().ok())
        != Some("1")
    {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({"message": "missing panel request marker", "status": 403}),
        );
    }
    let Some(session) = server.panel_session(&headers) else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({"message": "sign in required", "status": 401}),
        );
    };
    let csrf = headers
        .get(crate::auth::CSRF_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !crate::crypto::constant_time_eq(csrf, &session.csrf) || !server.origin_allowed(&headers) {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({"message": "invalid request origin or token", "status": 403}),
        );
    }
    if let Err(response) = server.panel_limit(&headers) {
        return response;
    }
    let installation = match server.panel_installation(&session.discord_id, &raw_id) {
        Ok(installation) => installation,
        Err(response) => return response,
    };
    let path = path.trim_start_matches('/');
    if path == "act" {
        let Some(form) = panel_form(&body) else {
            return text_response(StatusCode::PAYLOAD_TOO_LARGE, "the panel form is too large");
        };
        let Some(action) = form.get("id") else {
            return text_response(StatusCode::BAD_REQUEST, "invalid panel action");
        };
        if !valid_act(action) {
            return text_response(StatusCode::BAD_REQUEST, "invalid panel action");
        }
        let mut act = json!({"id": action});
        if let Some(text) = form.get("text") {
            act["text"] = json!(text);
        } else if let Some(value) = form.get("value") {
            act["value"] = json!(value);
        }
        return match server
            .hub
            .panel_request(installation.id, json!({"op": "act", "act": act}))
            .await
        {
            Ok(result) if matches!(result.status, 200 | 204) => {
                let mut response = StatusCode::NO_CONTENT.into_response();
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                response
            }
            Ok(result) => text_response(
                panel_refused_status(result.status),
                "the client refused the panel action",
            ),
            Err(error) => panel_failure(error),
        };
    }
    if let Some(name) = path.strip_prefix("api/") {
        if !valid_name(name) {
            return not_found();
        }
        let Some(form) = panel_form(&body) else {
            return text_response(StatusCode::PAYLOAD_TOO_LARGE, "the panel form is too large");
        };
        return panel_data(
            &server,
            installation.id,
            json!({"op": "change", "name": name, "form": form}),
        )
        .await;
    }
    not_found()
}

async fn panel_data(server: &Server, id: i64, frame: Value) -> Response {
    match server.hub.panel_request(id, frame).await {
        Ok(result) => {
            if result.status != 200 {
                return text_response(
                    panel_refused_status(result.status),
                    "the client refused the panel request",
                );
            }
            panel_body(&result, "no-store")
        }
        Err(error) => panel_failure(error),
    }
}

async fn panel_asset(server: &Server, id: i64, path: &str, frame: Value) -> Response {
    let key = format!("{id}|{path}");
    if let Some((body, content_type)) = server.panel_cache.asset(&key) {
        return binary_response(body, &content_type, "private, max-age=86400");
    }
    match server.hub.panel_request(id, frame).await {
        Ok(result) if result.status == 200 => {
            let content_type = safe_content_type(&result.content_type);
            if !result.body.is_empty() {
                server
                    .panel_cache
                    .put_asset(&key, result.body.clone(), content_type.clone());
            }
            binary_response(result.body, &content_type, "private, max-age=86400")
        }
        Ok(result) => text_response(
            panel_refused_status(result.status),
            "the client refused the panel asset",
        ),
        Err(error) => panel_failure(error),
    }
}

async fn panel_image(server: &Server, installation: &Installation) -> Response {
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        server
            .hub
            .panel_request(installation.id, json!({"op": "png"})),
    )
    .await;
    if let Ok(Ok(result)) = result
        && result.status == 200
    {
        let content_type = safe_content_type(&result.content_type);
        if content_type.starts_with("image/") {
            return binary_response(result.body, &content_type, "no-store");
        }
    }
    summary_image(installation)
}

fn panel_body(result: &PanelResult, cache: &'static str) -> Response {
    binary_response(
        result.body.clone(),
        &safe_content_type(&result.content_type),
        cache,
    )
}

fn binary_response(body: Vec<u8>, content_type: &str, cache: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache)
        .header(header::CONTENT_SECURITY_POLICY, PANEL_CSP)
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn panel_static(body: &'static [u8], content_type: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "public, max-age=604800")
        .body(Body::from(body))
        .unwrap_or_else(|_| not_found())
}

fn panel_failure(error: RelayError) -> Response {
    match error {
        RelayError::Offline => text_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "the client is not connected",
        ),
        RelayError::Timeout => text_response(
            StatusCode::GATEWAY_TIMEOUT,
            "the client did not answer in time",
        ),
        RelayError::Busy => text_response(
            StatusCode::TOO_MANY_REQUESTS,
            "the client is busy; try again",
        ),
        RelayError::NoPanel => text_response(
            StatusCode::NOT_IMPLEMENTED,
            "the client does not support the panel",
        ),
        RelayError::Store(_) => {
            text_response(StatusCode::BAD_GATEWAY, "the client could not be reached")
        }
    }
}

fn panel_offline() -> Response {
    let body = r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Panel unavailable</title><style>:root{color-scheme:dark}*{box-sizing:border-box}body{margin:0;background:#0c121b;color:#f0eee7;font:15px/1.55 system-ui,"Segoe UI",sans-serif}main{width:100%;max-width:640px;margin:0 auto;padding:48px 16px}h1{margin:0 0 12px;color:#f4cd7a;font-size:22px;font-weight:600}p{margin:0 0 12px;color:#b6c2cd}a{color:#56dccb}</style></head><body><main><h1>The client is not connected</h1><p>This panel is drawn by the mod inside Minecraft. The game is not answering right now, so the panel cannot be loaded.</p><p>Start the game and open the world again, then reload this page.</p><p><a href="/dashboard">Back to the dashboard</a></p></main></body></html>"#;
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_SECURITY_POLICY, PANEL_CSP)
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn summary_image(installation: &Installation) -> Response {
    let telemetry = installation.telemetry.as_ref();
    let account = telemetry
        .map(|telemetry| telemetry.account.as_str())
        .filter(|account| !account.is_empty())
        .unwrap_or("unknown");
    let state = telemetry
        .map(|telemetry| telemetry.state.as_str())
        .filter(|state| !state.is_empty())
        .unwrap_or("UNKNOWN");
    let bank = telemetry
        .and_then(|telemetry| telemetry.bank)
        .map(|bank| format!("${bank}"))
        .unwrap_or_else(|| "—".into());
    let last = telemetry
        .map(|telemetry| telemetry.last_action.as_str())
        .filter(|last| !last.is_empty())
        .unwrap_or("waiting for activity");
    let lines = [
        format!("Account: {account}"),
        format!("State: {state}"),
        format!("Bank: {bank}"),
        format!("Last: {last}"),
    ];
    let mut svg = String::from(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="720" height="300" viewBox="0 0 720 300"><rect width="720" height="300" fill="#0c121b"/><rect x="16" y="16" width="688" height="268" rx="7" fill="#182230" stroke="#2c3b4c"/>"##,
    );
    svg.push_str(r##"<text x="34" y="48" fill="#f4cd7a" font-family="monospace" font-size="18">"##);
    svg.push_str(&escape_xml(&format!("GoNuts · {}", installation.name)));
    svg.push_str("</text>");
    svg.push_str(r##"<text x="34" y="70" fill="#8799aa" font-family="monospace" font-size="12">The game did not answer the live image request.</text>"##);
    let mut y = 100;
    for line in lines {
        svg.push_str(&format!(
            r##"<text x="34" y="{y}" fill="#f0eee7" font-family="monospace" font-size="15">{}</text>"##,
            escape_xml(&line)
        ));
        y += 24;
    }
    svg.push_str("</svg>");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(svg))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn panel_query(raw: &str) -> Option<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    let mut size = 0usize;
    for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        let key = key.into_owned();
        let value = value.into_owned();
        if map.len() >= MAX_PAIRS && !map.contains_key(&key) {
            return None;
        }
        size += key.len() + value.len() + 2;
        map.entry(key).or_insert(value);
    }
    if size > QUERY_BYTES {
        return None;
    }
    Some(map)
}

fn panel_form(body: &[u8]) -> Option<BTreeMap<String, String>> {
    if body.len() > FORM_BYTES {
        return None;
    }
    let mut map = BTreeMap::new();
    for (key, value) in url::form_urlencoded::parse(body) {
        map.entry(key.into_owned()).or_insert(value.into_owned());
        if map.len() > MAX_PAIRS {
            return None;
        }
    }
    Some(map)
}

fn panel_refused_status(status: u16) -> StatusCode {
    if (400..=599).contains(&status) {
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY)
    } else {
        StatusCode::BAD_GATEWAY
    }
}

fn safe_content_type(raw: &str) -> String {
    let fallback = "application/octet-stream".to_owned();
    let mut parts = raw.split(';');
    let base = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    if !matches!(
        base.as_str(),
        "text/html" | "application/json" | "image/png" | "font/ttf" | "text/plain"
    ) {
        return fallback;
    }
    let mut charset = None;
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((key, value)) = part.split_once('=') else {
            return fallback;
        };
        if !key.trim().eq_ignore_ascii_case("charset") {
            return fallback;
        }
        let value = value.trim().trim_matches('"').to_ascii_lowercase();
        if !matches!(value.as_str(), "utf-8" | "us-ascii") {
            return fallback;
        }
        charset.get_or_insert(value);
    }
    match charset {
        Some(charset) => format!("{base}; charset={charset}"),
        None => base,
    }
}

fn valid_name(name: &str) -> bool {
    (1..=24).contains(&name.len()) && name.chars().all(|c| c.is_ascii_lowercase())
}

fn valid_act(action: &str) -> bool {
    let Some((kind, id)) = action.split_once(':') else {
        return false;
    };
    (1..=16).contains(&kind.len())
        && kind.chars().all(|c| c.is_ascii_lowercase())
        && (1..=48).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

fn valid_item(item: &str) -> bool {
    let name = item.split_once(':').map(|(_, name)| name).unwrap_or(item);
    if let Some((namespace, _)) = item.split_once(':')
        && !((1..=40).contains(&namespace.len())
            && namespace
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c)))
    {
        return false;
    }
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c))
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&#34;")
        .replace('\'', "&#39;")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
