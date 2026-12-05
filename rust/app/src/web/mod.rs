//! Axum web surface: dashboard, auth, pairing/check APIs, SSE, static assets,
//! the relay route, Swarm, pricing, and the relayed mod panel.
//!
//! Port of `panel/internal/web`. Paths, status codes, headers, cookie flags,
//! and JSON shapes follow the Go server exactly.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use async_stream::stream;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::auth as authlib;
use crate::config::{self, Config};
use crate::crypto;
use crate::error::Error;
use crate::model::{Installation, Session, User};
use crate::protocol;
use crate::ranking;
use crate::relay::{RelayError, RelayHub};
use crate::store::Store;
use crate::swarm::SwarmHub;

mod panel;
mod pricing_sync;
mod rewrite;
use panel::PanelCache;
use pricing_sync::{PricingScanConfig, PricingSyncManager, StartError};

const DASHBOARD_CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; \
script-src 'self'; connect-src 'self'; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; \
form-action 'self'";

/// Shared state for every HTTP handler.
pub struct Server {
    pub cfg: Arc<Config>,
    pub store: Arc<Store>,
    pub hub: Arc<RelayHub>,
    pub discord: Option<authlib::Discord>,
    pub swarm: SwarmHub,
    pub(crate) pricing: Arc<PricingSyncManager>,
    pub(crate) panel_cache: PanelCache,
    limiter: crate::limiter::Limiter,
    pair_limiter: crate::limiter::Limiter,
    local_limiter: crate::limiter::Limiter,
    command_limiter: crate::limiter::Limiter,
    sse_counts: Mutex<HashMap<String, usize>>,
}

impl Server {
    /// Builds the server state and Discord client.
    pub fn new(cfg: Config, store: Arc<Store>, hub: Arc<RelayHub>) -> Result<Arc<Server>, Error> {
        let discord = if cfg.discord_enabled {
            let mut client = authlib::Discord::from_config(&cfg)?;
            client.set_redirect_uri(format!("{}/auth/callback", cfg.public_base_url));
            Some(client)
        } else {
            None
        };
        let swarm = SwarmHub::new(cfg.swarm_secret.clone());
        let panel_cache = PanelCache::new(cfg.panel_cache_bytes);
        Ok(Arc::new(Server {
            cfg: Arc::new(cfg),
            store,
            hub,
            discord,
            swarm,
            pricing: Arc::new(PricingSyncManager::new(PricingScanConfig::default())),
            panel_cache,
            limiter: crate::limiter::Limiter::new(120.0, 120.0),
            pair_limiter: crate::limiter::Limiter::new(10.0, 10.0),
            local_limiter: crate::limiter::Limiter::new(10.0, 10.0),
            command_limiter: crate::limiter::Limiter::new(60.0, 60.0),
            sse_counts: Mutex::new(HashMap::new()),
        }))
    }

    /// Returns the complete router.
    pub fn router(server: Arc<Server>) -> Router {
        let router = Router::new()
            .route("/", get(root))
            .route("/healthz", get(health))
            .route("/dashboard", get(dashboard_page))
            .route("/dashboard/", get(dashboard_slash))
            .route("/manifest.json", get(manifest))
            .route("/assets/{*path}", get(asset))
            .route("/auth/login", get(auth_login))
            .route("/auth/callback", get(auth_callback))
            .route("/auth/local", get(auth_local_get).post(auth_local))
            .route("/auth/logout", get(auth_logout_get).post(auth_logout))
            .route("/auth/dev", get(auth_dev))
            .route("/dashboard/api/state", get(api_state))
            .route("/dashboard/api/swarm", get(api_swarm))
            .route("/dashboard/api/sync/pricing", post(api_pricing_sync))
            .route(
                "/dashboard/api/sync/pricing/{id}",
                get(api_pricing_sync_status),
            )
            .route("/dashboard/api/pair/code", post(api_pair_code))
            .route("/dashboard/api/pair/redeem", post(api_redeem))
            .route("/dashboard/api/client/check", post(api_check))
            .route(
                "/dashboard/api/installations/{id}/command",
                post(api_command),
            )
            .route("/dashboard/api/installations/{id}/rename", post(api_rename))
            .route("/dashboard/api/installations/{id}", delete(api_unlink))
            .route("/dashboard/events", get(sse))
            .route("/dashboard/ws/client", get(ws))
            .route("/dashboard/panel/{id}/", get(panel::panel_page))
            .route(
                "/dashboard/panel/{id}/{*path}",
                get(panel::panel_get).post(panel::panel_post),
            )
            .route("/community/v1/capabilities", get(swarm_capabilities))
            .route("/community/v1/enroll", post(swarm_enroll))
            .route(
                "/community/v1/me/accounts",
                axum::routing::put(swarm_accounts),
            )
            .route("/community/v1/me", get(swarm_me))
            .route("/community/v1/observations", post(swarm_observations))
            .route("/community/v1/market", get(swarm_market_batch))
            .route("/community/v1/market/{key}", get(swarm_market))
            .route("/community/v1/sales/history", get(swarm_history))
            .route("/community/v1/unenroll", post(swarm_unenroll))
            .with_state(server.clone());
        router
            .layer(middleware::from_fn_with_state(
                server.clone(),
                canonical_host,
            ))
            .layer(middleware::from_fn(security_headers))
    }
}

async fn security_headers(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    set_header_if_absent(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set_header_if_absent(headers, header::X_FRAME_OPTIONS, "DENY");
    set_header_if_absent(headers, header::REFERRER_POLICY, "no-referrer");
    if !headers.contains_key("permissions-policy") {
        headers.insert(
            HeaderName::from_static("permissions-policy"),
            HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
        );
    }
    set_header_if_absent(headers, header::CONTENT_SECURITY_POLICY, DASHBOARD_CSP);
    response
}

fn set_header_if_absent(headers: &mut HeaderMap, name: header::HeaderName, value: &'static str) {
    if !headers.contains_key(&name) {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

async fn canonical_host(
    State(server): State<Arc<Server>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let Ok(base) = Url::parse(&server.cfg.public_base_url) else {
        return next.run(request).await;
    };
    let Some(base_host) = base.host_str() else {
        return next.run(request).await;
    };
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let hostname = host.split(':').next().unwrap_or(host);
    if hostname.eq_ignore_ascii_case(base_host)
        || host_exempt(&request)
        || !server.alias_host(hostname)
    {
        return next.run(request).await;
    }
    let uri = request.uri();
    let Some(scheme_and_host) = base.host() else {
        return next.run(request).await;
    };
    let path_and_query = uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let target = format!("{}://{}{}", base.scheme(), scheme_and_host, path_and_query);
    redirect(StatusCode::PERMANENT_REDIRECT, &target)
}

fn host_exempt(request: &axum::extract::Request) -> bool {
    if request.uri().path() == "/healthz" {
        return true;
    }
    if request
        .headers()
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
    {
        return true;
    }
    let path = request.uri().path();
    [
        "/dashboard/ws/",
        "/dashboard/api/pair/",
        "/dashboard/api/client/",
        "/community/",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
}

impl Server {
    fn alias_host(&self, host: &str) -> bool {
        self.cfg.extra_origins.iter().any(|raw| {
            Url::parse(raw)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .is_some_and(|alias| alias.eq_ignore_ascii_case(host))
        })
    }

    fn origin_allowed(&self, headers: &HeaderMap) -> bool {
        let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
        let referer = headers.get(header::REFERER).and_then(|v| v.to_str().ok());
        config::origin_allowed(origin, referer, &self.cfg.public_base_url)
            || config::origin_allowed_any(origin, referer, &self.cfg.extra_origins)
    }

    fn same_host_request(&self, headers: &HeaderMap) -> bool {
        let Ok(base) = Url::parse(&self.cfg.public_base_url) else {
            return false;
        };
        let Some(want) = base.host_str() else {
            return false;
        };
        let host = headers
            .get("x-forwarded-host")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                headers
                    .get(header::HOST)
                    .and_then(|value| value.to_str().ok())
            })
            .unwrap_or("");
        let host = host.split(':').next().unwrap_or(host);
        if !host.eq_ignore_ascii_case(want) {
            return false;
        }
        let reference = headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("null"))
            .or_else(|| {
                headers
                    .get(header::REFERER)
                    .and_then(|value| value.to_str().ok())
            });
        let Some(reference) = reference else {
            return true;
        };
        let Ok(url) = Url::parse(reference) else {
            return false;
        };
        url.host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(want))
    }

    fn client_ip(&self, headers: &HeaderMap) -> String {
        if self.cfg.trust_proxy
            && let Some(forwarded) = headers
                .get("x-forwarded-for")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(',').next())
        {
            return forwarded.trim().to_owned();
        }
        "127.0.0.1".into()
    }

    fn session(&self, headers: &HeaderMap) -> Option<(Session, User)> {
        let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
        let token = authlib::cookie_value(cookie, authlib::SESSION_COOKIE)?;
        let session = self.store.session(&token, SystemTime::now())?;
        let user = self
            .store
            .user(&session.discord_id)
            .unwrap_or_else(|| User {
                id: session.discord_id.clone(),
                username: session.discord_id.clone(),
                ..User::default()
            });
        Some((session, user))
    }

    fn require_session(&self, headers: &HeaderMap) -> Result<(Session, User), Response> {
        self.session(headers).ok_or_else(|| {
            json_response(
                StatusCode::UNAUTHORIZED,
                &json!({"message": "sign in required", "status": 401}),
            )
        })
    }

    fn require_mutation(&self, headers: &HeaderMap) -> Result<(Session, User), Response> {
        let (session, user) = self.require_session(headers)?;
        let csrf = headers
            .get(authlib::CSRF_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if !crypto::constant_time_eq(csrf, &session.csrf) || !self.origin_allowed(headers) {
            return Err(json_response(
                StatusCode::FORBIDDEN,
                &json!({"message": "invalid request origin or token", "status": 403}),
            ));
        }
        Ok((session, user))
    }

    fn allow_commands(&self, key: &str, count: usize) -> bool {
        self.command_limiter
            .allow_n(key, std::time::Instant::now(), count)
    }

    fn dashboard_limit(&self, headers: &HeaderMap) -> Result<(), Response> {
        if self.limiter.allow(
            &format!("dashboard:{}", self.client_ip(headers)),
            std::time::Instant::now(),
        ) {
            return Ok(());
        }
        Err(json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"message": "too many requests", "status": 429}),
        ))
    }

    fn state_view(&self, session: &Session, user: &User) -> Value {
        let installations = self.store.installations(&user.id);
        let mut hives: BTreeMap<String, i64> = BTreeMap::new();
        let mut out = Vec::with_capacity(installations.len());
        for installation in &installations {
            if !installation.hive.is_empty() {
                *hives.entry(installation.hive.clone()).or_insert(0) += 1;
            }
            out.push(installation_view(
                installation,
                self.hub.online(installation.id),
                self.store.last_command(installation.id).as_ref(),
            ));
        }
        let hives: Vec<Value> = hives
            .into_iter()
            .map(|(name, count)| json!({"name": name, "count": count}))
            .collect();
        json!({
            "csrf": session.csrf,
            "user": {
                "id": user.id,
                "username": user.username,
                "globalName": user.global_name,
                "avatar": user.avatar,
                "createdAt": user.created_at
            },
            "now": unix_millis(SystemTime::now()),
            "installations": out,
            "hives": hives
        })
    }

    async fn auto_session(&self) -> Result<(String, Session, User), Response> {
        let id = if self.cfg.local_user.is_empty() {
            "local"
        } else {
            &self.cfg.local_user
        };
        self.store
            .upsert_user(User {
                id: id.into(),
                username: id.into(),
                global_name: id.into(),
                created_at: unix_millis(SystemTime::now()),
                ..User::default()
            })
            .map_err(internal_error)?;
        let (token, _) = self
            .store
            .create_session(id, SystemTime::now())
            .map_err(internal_error)?;
        let session = self
            .store
            .session(&token, SystemTime::now())
            .ok_or_else(|| internal_error("store: session lost"))?;
        let user = self.store.user(id).unwrap_or(User {
            id: id.into(),
            username: id.into(),
            ..User::default()
        });
        Ok((token, session, user))
    }
}

fn installation_view(
    installation: &Installation,
    online: bool,
    command: Option<&crate::model::Command>,
) -> Value {
    json!({
        "id": installation.id,
        "name": installation.name,
        "build": installation.build,
        "hive": installation.hive,
        "capabilities": installation.capabilities,
        "online": online,
        "lastSeen": installation.last_seen,
        "telemetry": installation.telemetry,
        "lastCommand": command.map(|command| json!({
            "id": command.id,
            "command": command.command,
            "state": command.state,
            "reason": command.reason,
            "createdAt": command.created_at,
            "expiresAt": command.expires_at
        }))
    })
}

async fn root() -> Response {
    redirect(StatusCode::FOUND, "/dashboard")
}

async fn dashboard_slash() -> Response {
    redirect(StatusCode::FOUND, "/dashboard")
}

async fn auth_local_get() -> Response {
    redirect(StatusCode::FOUND, "/dashboard")
}

async fn auth_logout_get() -> Response {
    redirect(StatusCode::FOUND, "/dashboard")
}

async fn health() -> Response {
    json_response(StatusCode::OK, &json!({"ok": true}))
}

fn redirect(status: StatusCode, location: &str) -> Response {
    match Response::builder()
        .status(status)
        .header(header::LOCATION, location)
        .body(Body::empty())
    {
        Ok(response) => response,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn json_response(status: StatusCode, value: &impl Serialize) -> Response {
    match serde_json::to_vec(value) {
        Ok(mut body) => {
            body.push(b'\n');
            Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(_) => internal_error("json encode failed"),
    }
}

fn text_response(status: StatusCode, message: &str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(format!("{message}\n")))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn not_found() -> Response {
    text_response(StatusCode::NOT_FOUND, "404 page not found")
}

fn internal_error(error: impl std::fmt::Display) -> Response {
    eprintln!("web: {error}");
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({"message": "internal error", "status": 500}),
    )
}

fn unix_millis(time: SystemTime) -> i64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

fn now_instant() -> std::time::Instant {
    std::time::Instant::now()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

// --- static assets and page shells -----------------------------------------

const DASHBOARD_HTML: &str = include_str!("../../web/dashboard.html");
const LOGIN_HTML: &str = include_str!("../../web/login.html");
const DASHBOARD_CSS: &str = include_str!("../../web/assets/dashboard.css");
const DASHBOARD_JS: &[u8] = include_bytes!("../../web/assets/dashboard.js");
const MANIFEST: &[u8] = include_bytes!("../../web/manifest.json");

struct Shells {
    js_version: String,
}

fn shells() -> &'static Shells {
    static SHELLS: OnceLock<Shells> = OnceLock::new();
    SHELLS.get_or_init(|| {
        let digest = Sha256::digest(DASHBOARD_JS);
        let mut version = String::with_capacity(16);
        for byte in &digest[..8] {
            version.push_str(&format!("{byte:02x}"));
        }
        Shells {
            js_version: version,
        }
    })
}

async fn manifest() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            "application/manifest+json; charset=utf-8",
        )
        .header(header::CACHE_CONTROL, "public, max-age=300")
        .body(Body::from(MANIFEST))
        .unwrap_or_else(|_| not_found())
}

fn asset_bytes(path: &str) -> Option<(&'static [u8], &'static str)> {
    Some(match path {
        "dashboard.css" => (DASHBOARD_CSS.as_bytes(), "text/css; charset=utf-8"),
        "dashboard.js" => (DASHBOARD_JS, "text/javascript; charset=utf-8"),
        "manifest.json" => (MANIFEST, "application/manifest+json; charset=utf-8"),
        "Monocraft.ttf" => (include_bytes!("../../web/assets/Monocraft.ttf"), "font/ttf"),
        "monocraft-subset.woff2" => (
            include_bytes!("../../web/assets/monocraft-subset.woff2"),
            "font/woff2",
        ),
        "Monocraft-OFL.txt" => (
            include_bytes!("../../web/assets/Monocraft-OFL.txt"),
            "text/plain; charset=utf-8",
        ),
        "logo.png" => (include_bytes!("../../web/assets/logo.png"), "image/png"),
        "mascot_v2.png" => (
            include_bytes!("../../web/assets/mascot_v2.png"),
            "image/png",
        ),
        "icon-180.png" => (include_bytes!("../../web/assets/icon-180.png"), "image/png"),
        "icon-192.png" => (include_bytes!("../../web/assets/icon-192.png"), "image/png"),
        "icon-512.png" => (include_bytes!("../../web/assets/icon-512.png"), "image/png"),
        _ => return None,
    })
}

async fn asset(Path(path): Path<String>, uri: Uri) -> Response {
    let Some((bytes, content_type)) = asset_bytes(&path) else {
        return not_found();
    };
    let has_version = uri.query().is_some_and(|query| {
        query
            .split('&')
            .any(|pair| pair == "v" || pair.starts_with("v="))
    });
    let cache = if has_version {
        "public, max-age=31536000, immutable"
    } else if path.ends_with(".ttf")
        || path.ends_with(".png")
        || path.ends_with(".woff2")
        || path.ends_with(".ico")
    {
        "public, max-age=2592000, immutable"
    } else {
        "public, max-age=3600"
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache)
        .body(Body::from(bytes))
        .unwrap_or_else(|_| not_found())
}

fn dashboard_html(csrf: &str, state: &str) -> String {
    DASHBOARD_HTML
        .replace("{{CSS}}", DASHBOARD_CSS)
        .replace("{{JSV}}", &shells().js_version)
        .replace("{{CSRF}}", csrf)
        .replace("{{STATE}}", state)
}

const LOGIN_LOCAL_FORM: &str = r#"<form class="local-form" method="post" action="/auth/local">
    <label for="local-password">Password</label>
    <input id="local-password" name="password" type="password" autocomplete="current-password" required autofocus>
    <label class="remember" for="remember"><input id="remember" name="remember" type="checkbox" value="1"> Remember me</label>
    <button class="btn gold wide" type="submit">Sign in</button>
  </form>"#;
const LOGIN_DISCORD_LINK: &str =
    r#"<a class="btn gold wide" href="/auth/login">Sign in with Discord</a>"#;
const LOGIN_DIVIDER: &str = r#"<p class="login-divider">or</p>"#;
const LOGIN_NO_METHOD: &str = r#"<p class="login-note">No sign-in method configured. Set GONUTS_LOCAL_PASSWORD_HASH (or Discord credentials) and restart the panel.</p>"#;
const LOGIN_LOCAL_ERROR: &str = r#"<p class="login-error" role="alert">Incorrect password.</p>"#;

fn login_html(server: &Server, local_error: bool) -> String {
    let local = server.cfg.local_auth_enabled() && !server.cfg.hide_local_login;
    let discord = server.cfg.discord_enabled;
    let (form, link, mut notice) = match (local, discord) {
        (true, true) => (
            LOGIN_LOCAL_FORM,
            format!("{LOGIN_DIVIDER}\n  {LOGIN_DISCORD_LINK}"),
            "",
        ),
        (true, false) => (LOGIN_LOCAL_FORM, String::new(), ""),
        (false, true) => ("", LOGIN_DISCORD_LINK.to_owned(), ""),
        (false, false) => ("", String::new(), LOGIN_NO_METHOD),
    };
    if local && local_error {
        notice = LOGIN_LOCAL_ERROR;
    }
    LOGIN_HTML
        .replace("{{CSS}}", DASHBOARD_CSS)
        .replace("{{ERROR}}", notice)
        .replace("{{LOCAL_FORM}}", form)
        .replace("{{DISCORD_LINK}}", &link)
}

async fn dashboard_page(
    State(server): State<Arc<Server>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = server.dashboard_limit(&headers) {
        return response;
    }
    let mut session = server.session(&headers);
    let mut auto_cookie = None;
    if session.is_none() && server.cfg.auth_disabled {
        match server.auto_session().await {
            Ok((token, auto_session, user)) => {
                auto_cookie = Some(authlib::session_cookie(
                    &token,
                    server.cfg.cookie_secure,
                    true,
                ));
                session = Some((auto_session, user));
            }
            Err(response) => return response,
        }
    }
    let Some((session, user)) = session else {
        let local_error = query.get("error").is_some_and(|value| value == "local");
        return html_response(login_html(&server, local_error));
    };
    let state = server.state_view(&session, &user);
    let state = serde_json::to_string(&state).unwrap_or_else(|_| "{}".into());
    let mut response = html_response(dashboard_html(&session.csrf, &state));
    if let Some(cookie) = auto_cookie
        && let Ok(value) = HeaderValue::from_str(&cookie)
    {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

fn html_response(body: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .unwrap_or_else(|_| not_found())
}

// --- authentication --------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct AuthCallbackQuery {
    #[serde(default)]
    state: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    code: String,
}

#[derive(Debug, Default, Deserialize)]
struct LocalForm {
    #[serde(default)]
    password: String,
    #[serde(default)]
    remember: String,
}

#[derive(Debug, Default, Deserialize)]
struct LogoutForm {
    #[serde(default)]
    csrf: String,
}

async fn auth_login(State(server): State<Arc<Server>>) -> Response {
    if !server.cfg.discord_enabled {
        return not_found();
    }
    let Some(discord) = &server.discord else {
        return text_response(StatusCode::INTERNAL_SERVER_ERROR, "sign-in unavailable");
    };
    let state = match crypto::random_token(24) {
        Ok(state) => state,
        Err(_) => return text_response(StatusCode::INTERNAL_SERVER_ERROR, "sign-in unavailable"),
    };
    let verifier = match authlib::new_verifier() {
        Ok(verifier) => verifier,
        Err(_) => return text_response(StatusCode::INTERNAL_SERVER_ERROR, "sign-in unavailable"),
    };
    server.store.put_oauth_state(
        &state,
        &verifier,
        unix_millis(SystemTime::now()) + 10 * 60 * 1000,
    );
    let cookie = authlib::oauth_cookie(&state, server.cfg.cookie_secure);
    response_with_cookies(
        StatusCode::FOUND,
        Body::empty(),
        None,
        &[cookie],
        Some(discord.authorize_url_for(&state, &authlib::challenge(&verifier))),
    )
}

async fn auth_callback(
    State(server): State<Arc<Server>>,
    Query(query): Query<AuthCallbackQuery>,
    headers: HeaderMap,
) -> Response {
    if !server.cfg.discord_enabled {
        return not_found();
    }
    let clear = authlib::clear_oauth_cookie(server.cfg.cookie_secure);
    let cookie_state = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|header| authlib::cookie_value(Some(header), authlib::OAUTH_COOKIE))
        .unwrap_or_default();
    let fail = |status: StatusCode, message: &str| {
        response_with_cookies(
            status,
            Body::from(format!("{message}\n")),
            Some("text/plain; charset=utf-8"),
            std::slice::from_ref(&clear),
            None,
        )
    };
    if cookie_state.is_empty()
        || query.state.is_empty()
        || !crypto::constant_time_eq(&cookie_state, &query.state)
    {
        return fail(StatusCode::BAD_REQUEST, "invalid sign-in state");
    }
    let Some(verifier) = server
        .store
        .take_oauth_state(&cookie_state, SystemTime::now())
    else {
        return fail(StatusCode::BAD_REQUEST, "sign-in expired");
    };
    if !query.error.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "Discord sign-in was cancelled");
    }
    let Some(discord) = &server.discord else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "sign-in unavailable");
    };
    let token = match discord.exchange(&query.code, &verifier).await {
        Ok(token) => token,
        Err(_) => {
            eprintln!("oauth exchange failed");
            return fail(StatusCode::BAD_GATEWAY, "sign-in failed");
        }
    };
    let profile = match discord.me(&token).await {
        Ok(profile) => profile,
        Err(_) => {
            eprintln!("oauth user failed");
            return fail(StatusCode::BAD_GATEWAY, "sign-in failed");
        }
    };
    if profile.id.is_empty() {
        return fail(StatusCode::BAD_GATEWAY, "sign-in failed");
    }
    if !server.cfg.allowed_discord_ids.is_empty()
        && !server.cfg.allowed_discord_ids.contains(&profile.id)
    {
        return fail(StatusCode::FORBIDDEN, "this Discord account is not allowed");
    }
    if server
        .store
        .upsert_user(User {
            id: profile.id.clone(),
            username: profile.username,
            global_name: profile.global_name,
            avatar: profile.avatar,
            created_at: unix_millis(SystemTime::now()),
        })
        .is_err()
    {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "sign-in failed");
    }
    let token = match server.store.create_session(&profile.id, SystemTime::now()) {
        Ok((token, _)) => token,
        Err(_) => {
            return fail(StatusCode::INTERNAL_SERVER_ERROR, "sign-in failed");
        }
    };
    let session_cookie = authlib::session_cookie(&token, server.cfg.cookie_secure, true);
    response_with_cookies(
        StatusCode::FOUND,
        Body::empty(),
        None,
        &[clear, session_cookie],
        Some("/dashboard".into()),
    )
}

async fn auth_local(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !server.cfg.local_auth_enabled() {
        return not_found();
    }
    if !server.local_limiter.allow(
        &format!("local:{}", server.client_ip(&headers)),
        now_instant(),
    ) {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"message": "too many sign-in attempts", "status": 429}),
        );
    }
    if !server.origin_allowed(&headers) && !server.same_host_request(&headers) {
        return text_response(StatusCode::FORBIDDEN, "invalid request origin");
    }
    if body.len() > 4096 {
        return text_response(StatusCode::BAD_REQUEST, "invalid sign-in request");
    }
    let form: LocalForm = serde_urlencoded::from_bytes(&body).unwrap_or_default();
    if !authlib::verify_local_password(&server.cfg, &form.password) {
        return redirect(StatusCode::SEE_OTHER, "/dashboard?error=local");
    }
    let id = if server.cfg.local_user.is_empty() {
        "local"
    } else {
        &server.cfg.local_user
    };
    if server
        .store
        .upsert_user(User {
            id: id.into(),
            username: id.into(),
            global_name: id.into(),
            created_at: unix_millis(SystemTime::now()),
            ..User::default()
        })
        .is_err()
    {
        return text_response(StatusCode::INTERNAL_SERVER_ERROR, "sign-in failed");
    }
    let token = match server.store.create_session(id, SystemTime::now()) {
        Ok((token, _)) => token,
        Err(_) => return text_response(StatusCode::INTERNAL_SERVER_ERROR, "sign-in failed"),
    };
    let remember = !form.remember.is_empty();
    let cookie = authlib::session_cookie(&token, server.cfg.cookie_secure, remember);
    response_with_cookies(
        StatusCode::SEE_OTHER,
        Body::empty(),
        None,
        &[cookie],
        Some("/dashboard".into()),
    )
}

async fn auth_dev(
    State(server): State<Arc<Server>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !server.cfg.dev_login {
        return not_found();
    }
    let Ok(base) = Url::parse(&server.cfg.public_base_url) else {
        return not_found();
    };
    let loopback = base.host_str().is_some_and(|host| {
        matches!(
            host.to_ascii_lowercase().as_str(),
            "localhost" | "127.0.0.1" | "::1"
        )
    });
    if !loopback {
        return not_found();
    }
    let requested = query.get("user").map(|value| value.trim()).unwrap_or("");
    let id = if requested.is_empty() {
        "dev".to_owned()
    } else {
        let suffix: String = requested
            .to_lowercase()
            .chars()
            .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            .collect();
        format!("dev-{suffix}")
    };
    if server
        .store
        .upsert_user(User {
            id: id.clone(),
            username: id.clone(),
            global_name: id.clone(),
            created_at: unix_millis(SystemTime::now()),
            ..User::default()
        })
        .is_err()
    {
        return text_response(StatusCode::INTERNAL_SERVER_ERROR, "dev sign-in failed");
    }
    let token = match server.store.create_session(&id, SystemTime::now()) {
        Ok((token, _)) => token,
        Err(_) => return text_response(StatusCode::INTERNAL_SERVER_ERROR, "dev sign-in failed"),
    };
    let cookie = authlib::session_cookie(&token, server.cfg.cookie_secure, true);
    response_with_cookies(
        StatusCode::FOUND,
        Body::empty(),
        None,
        &[cookie],
        Some("/dashboard".into()),
    )
}

async fn auth_logout(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let clear = authlib::clear_session_cookie(server.cfg.cookie_secure);
    let cookie_token = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|header| authlib::cookie_value(Some(header), authlib::SESSION_COOKIE));
    let Some((session, _)) = server.session(&headers) else {
        return response_with_cookies(
            StatusCode::FOUND,
            Body::empty(),
            None,
            &[clear],
            Some("/dashboard".into()),
        );
    };
    let form: LogoutForm = if body.len() <= 4096 {
        serde_urlencoded::from_bytes(&body).unwrap_or_default()
    } else {
        LogoutForm::default()
    };
    let csrf = headers
        .get(authlib::CSRF_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let origin = server.origin_allowed(&headers);
    if !crypto::constant_time_eq(csrf, &session.csrf)
        && !crypto::constant_time_eq(&form.csrf, &session.csrf)
        || !origin
    {
        if origin && let Some(token) = cookie_token {
            let _ = server.store.delete_session(&token);
        }
        return response_with_cookies(
            StatusCode::SEE_OTHER,
            Body::empty(),
            None,
            &[clear],
            Some("/dashboard".into()),
        );
    }
    if let Some(token) = cookie_token {
        let _ = server.store.delete_session(&token);
    }
    response_with_cookies(
        StatusCode::FOUND,
        Body::empty(),
        None,
        &[clear],
        Some("/dashboard".into()),
    )
}

fn response_with_cookies(
    status: StatusCode,
    body: Body,
    content_type: Option<&str>,
    cookies: &[String],
    location: Option<String>,
) -> Response {
    let mut builder = Response::builder().status(status);
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    if let Some(location) = location {
        builder = builder.header(header::LOCATION, location);
    }
    for cookie in cookies {
        builder = builder.header(header::SET_COOKIE, cookie);
    }
    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Debug, Default, Deserialize)]
struct RedeemRequest {
    #[serde(default)]
    code: String,
    #[serde(default)]
    protocols: Vec<i64>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    build: String,
    #[serde(default)]
    hive: String,
    #[serde(default)]
    capabilities: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CommandRequest {
    #[serde(default)]
    command: String,
}

#[derive(Debug, Default, Deserialize)]
struct RenameRequest {
    #[serde(default)]
    name: String,
}

async fn api_state(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.dashboard_limit(&headers) {
        return no_store(response);
    }
    let (session, user) = match server.require_session(&headers) {
        Ok(session) => session,
        Err(response) => return no_store(response),
    };
    no_store(json_response(
        StatusCode::OK,
        &server.state_view(&session, &user),
    ))
}

async fn api_swarm(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.dashboard_limit(&headers) {
        return no_store(response);
    }
    let (_, user) = match server.require_session(&headers) {
        Ok(session) => session,
        Err(response) => return no_store(response),
    };
    let state = server.store.state_view();
    let ranking = ranking::compute_swarm(&state.installations, &user.id, SystemTime::now());
    no_store(json_response(StatusCode::OK, &ranking))
}

async fn api_pair_code(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    let (_, user) = match server.require_mutation(&headers) {
        Ok(session) => session,
        Err(response) => return no_store(response),
    };
    if !server
        .pair_limiter
        .allow(&format!("pair:{}", user.id), now_instant())
    {
        return no_store(json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"message": "too many pairing codes", "status": 429}),
        ));
    }
    match server.store.create_code(&user.id, SystemTime::now()) {
        Ok((code, expires_at)) => no_store(json_response(
            StatusCode::OK,
            &json!({"code": code, "expiresAt": expires_at}),
        )),
        Err(_) => no_store(json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"message": "pairing code unavailable", "status": 500}),
        )),
    }
}

async fn api_redeem(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ip = server.client_ip(&headers);
    if !server
        .pair_limiter
        .allow(&format!("redeem:{ip}"), now_instant())
        || !server.command_limiter.allow("redeem:global", now_instant())
    {
        return no_store(json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"message": "too many pairing attempts", "status": 429}),
        ));
    }
    if body.len() > 32_768 {
        return no_store(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid pairing request", "status": 400}),
        ));
    }
    let request: RedeemRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => {
            return no_store(json_response(
                StatusCode::BAD_REQUEST,
                &json!({"message": "invalid pairing request", "status": 400}),
            ));
        }
    };
    if !request.protocols.contains(&1) {
        return no_store(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "protocol 1 is required", "status": 400}),
        ));
    }
    let name = request.name.trim();
    let build = request.build.trim();
    let hive = request.hive.trim();
    if !protocol::valid_name(name)
        || !protocol::valid_build(build)
        || !protocol::valid_hive(hive)
        || !protocol::valid_caps(&request.capabilities)
    {
        return no_store(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid pairing details", "status": 400}),
        ));
    }
    match server.store.redeem_code(
        &request.code,
        name,
        build,
        hive,
        &request.capabilities,
        SystemTime::now(),
    ) {
        Ok((installation, credential)) => {
            let response = protocol::pair_response(
                &server.cfg.public_base_url,
                installation.id,
                &credential,
                &installation.name,
            );
            no_store(json_response(StatusCode::CREATED, &response))
        }
        Err(error) => {
            let (status, message) = match error {
                Error::NotFound => (StatusCode::NOT_FOUND, "pairing code not found"),
                Error::Used => (StatusCode::CONFLICT, "pairing code already used"),
                Error::Expired => (StatusCode::GONE, "pairing code expired"),
                Error::Attempts => (StatusCode::TOO_MANY_REQUESTS, "too many pairing attempts"),
                _ => (StatusCode::SERVICE_UNAVAILABLE, "pairing unavailable"),
            };
            no_store(json_response(
                status,
                &json!({"message": message, "status": status.as_u16()}),
            ))
        }
    }
}

async fn api_check(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    let unauthorized = || {
        no_store(json_response(
            StatusCode::UNAUTHORIZED,
            &json!({"message": "invalid credential", "status": 401}),
        ))
    };
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return unauthorized();
    };
    let Some(credential) = value.strip_prefix("Bearer ").map(str::trim) else {
        return unauthorized();
    };
    if credential.is_empty() {
        return unauthorized();
    }
    let Some(installation) = server
        .store
        .installation_by_credential(&crypto::hash_token(credential))
    else {
        return unauthorized();
    };
    no_store(json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "installationId": installation.id,
            "name": installation.name,
            "protocol": 1
        }),
    ))
}

async fn api_command(
    State(server): State<Arc<Server>>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (_, user) = match server.require_mutation(&headers) {
        Ok(session) => session,
        Err(response) => return no_store(response),
    };
    let id = match owned_installation(&server, &user.id, &raw_id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    if !server
        .command_limiter
        .allow(&format!("command:{}", user.id), now_instant())
    {
        return no_store(json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"message": "too many commands", "status": 429}),
        ));
    }
    if body.len() > 4096 {
        return no_store(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid body", "status": 400}),
        ));
    }
    let request: CommandRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => {
            return no_store(json_response(
                StatusCode::BAD_REQUEST,
                &json!({"message": "invalid body", "status": 400}),
            ));
        }
    };
    if !matches!(request.command.as_str(), "pause" | "resume" | "snapshot") {
        return no_store(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "unsupported command", "status": 400}),
        ));
    }
    match server.hub.send_command(id, &request.command).await {
        Ok(command_id) => no_store(json_response(
            StatusCode::ACCEPTED,
            &json!({"id": command_id}),
        )),
        Err(RelayError::Offline) => no_store(json_response(
            StatusCode::CONFLICT,
            &json!({"message": "client is offline", "status": 409}),
        )),
        Err(_) => no_store(json_response(
            StatusCode::BAD_GATEWAY,
            &json!({"message": "command failed", "status": 502}),
        )),
    }
}

async fn api_rename(
    State(server): State<Arc<Server>>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (_, user) = match server.require_mutation(&headers) {
        Ok(session) => session,
        Err(response) => return no_store(response),
    };
    let id = match owned_installation(&server, &user.id, &raw_id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    if body.len() > 4096 {
        return no_store(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid body", "status": 400}),
        ));
    }
    let request: RenameRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => {
            return no_store(json_response(
                StatusCode::BAD_REQUEST,
                &json!({"message": "invalid body", "status": 400}),
            ));
        }
    };
    let name = request.name.trim();
    if name.is_empty() || !protocol::valid_name(name) {
        return no_store(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid name", "status": 400}),
        ));
    }
    match server.store.rename_installation(id, &user.id, name) {
        Ok(()) => no_store(json_response(
            StatusCode::OK,
            &json!({"ok": true, "name": name}),
        )),
        Err(Error::NotFound) => no_store(write_not_found()),
        Err(_) => no_store(json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"message": "rename failed", "status": 500}),
        )),
    }
}

async fn api_unlink(
    State(server): State<Arc<Server>>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (_, user) = match server.require_mutation(&headers) {
        Ok(session) => session,
        Err(response) => return no_store(response),
    };
    let id = match owned_installation(&server, &user.id, &raw_id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match server.store.delete_installation(id, &user.id) {
        Ok(()) => {
            server
                .hub
                .close_installation(id, 4403, "unlinked from the dashboard")
                .await;
            no_store(json_response(StatusCode::OK, &json!({"ok": true})))
        }
        Err(Error::NotFound) => no_store(write_not_found()),
        Err(_) => no_store(json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"message": "unlink failed", "status": 500}),
        )),
    }
}

fn owned_installation(server: &Server, owner: &str, raw: &str) -> Result<i64, Response> {
    let Ok(id) = raw.parse::<i64>() else {
        return Err(no_store(write_not_found()));
    };
    if id <= 0 {
        return Err(no_store(write_not_found()));
    }
    let Some(installation) = server.store.installation(id) else {
        return Err(no_store(write_not_found()));
    };
    if installation.discord_id != owner {
        return Err(no_store(write_not_found()));
    }
    Ok(id)
}

fn write_not_found() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &json!({"message": "not found", "status": 404}),
    )
}

// --- SSE -------------------------------------------------------------------

struct SseGuard {
    server: Arc<Server>,
    user: String,
}

impl Drop for SseGuard {
    fn drop(&mut self) {
        let mut counts = lock(&self.server.sse_counts);
        if let Some(count) = counts.get_mut(&self.user) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.user);
            }
        }
    }
}

async fn sse(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    let (_, user) = match server.require_session(&headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    {
        let mut counts = lock(&server.sse_counts);
        let count = counts.entry(user.id.clone()).or_insert(0);
        if *count >= 5 {
            return json_response(
                StatusCode::TOO_MANY_REQUESTS,
                &json!({"message": "too many tabs", "status": 429}),
            );
        }
        *count += 1;
    }
    let guard = SseGuard {
        server: Arc::clone(&server),
        user: user.id,
    };
    let mut updates = server.hub.updates();
    let stream = stream! {
        let _guard = guard;
        yield Ok::<Event, Infallible>(Event::default().event("update").data("{}"));
        loop {
            match updates.recv().await {
                Ok(()) => yield Ok(Event::default().event("update").data("{}")),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(25))
                .text("keepalive"),
        )
        .into_response()
}

// --- relay socket ----------------------------------------------------------

async fn ws(
    State(server): State<Arc<Server>>,
    upgrade: WebSocketUpgrade,
    headers: HeaderMap,
) -> Response {
    Arc::clone(&server.hub).serve_ws(upgrade, headers).await
}

// --- pricing sync ----------------------------------------------------------

async fn api_pricing_sync(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    let (_, user) = match server.require_mutation(&headers) {
        Ok(session) => session,
        Err(response) => return no_store(response),
    };
    match server.pricing.start(Arc::clone(&server), user.id) {
        Ok(id) => no_store(json_response(
            StatusCode::ACCEPTED,
            &json!({
                "id": id,
                "status": "scanning",
                "durationMs": server.pricing.duration_ms()
            }),
        )),
        Err(error) => {
            let status = match error {
                StartError::Active | StartError::Candidates => StatusCode::CONFLICT,
                StartError::TooMany => StatusCode::BAD_REQUEST,
                StartError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            no_store(json_response(
                status,
                &json!({"message": error.to_string(), "status": status.as_u16()}),
            ))
        }
    }
}

async fn api_pricing_sync_status(
    State(server): State<Arc<Server>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (_, user) = match server.require_session(&headers) {
        Ok(session) => session,
        Err(response) => return no_store(response),
    };
    match server.pricing.get(&user.id, &id) {
        Some(operation) => no_store(json_response(StatusCode::OK, &operation)),
        None => no_store(json_response(
            StatusCode::NOT_FOUND,
            &json!({"message": "pricing sync not found", "status": 404}),
        )),
    }
}

// --- community Swarm -------------------------------------------------------

const SWARM_CONSENT: &str = "share-observations-v1";

#[derive(Debug, Default, Deserialize)]
struct SwarmEnrollRequest {
    #[serde(default)]
    schema: i64,
    #[serde(default)]
    consent: String,
    #[serde(default, rename = "observerAccounts")]
    observer_accounts: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SwarmAccountsRequest {
    #[serde(default, rename = "observerAccounts")]
    observer_accounts: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SwarmObservationRequest {
    #[serde(default)]
    schema: i64,
    #[serde(default)]
    records: Vec<SwarmRecord>,
}

#[derive(Debug, Default, Deserialize)]
struct SwarmRecord {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default, rename = "itemKey")]
    item_key: String,
    #[serde(default, rename = "unitPrice")]
    unit_price: i64,
    #[serde(default)]
    total: i64,
    #[serde(default)]
    price: i64,
    #[serde(default)]
    quantity: i64,
    #[serde(default, rename = "observedAt")]
    observed_at: i64,
}

fn swarm_bearer(headers: &HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn swarm_unauthorized() -> Response {
    json_response(
        StatusCode::UNAUTHORIZED,
        &json!({"message": "invalid credential", "status": 401}),
    )
}

async fn swarm_capabilities() -> Response {
    no_store(json_response(
        StatusCode::OK,
        &json!({
            "enabled": true,
            "schemas": [1],
            "types": crate::swarm::TYPES,
            "regionField": "region",
            "regionQueryParameter": "region",
            "networkScopes": [crate::swarm::REGION]
        }),
    ))
}

async fn swarm_enroll(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    no_store(swarm_enroll_inner(server, headers, body).await)
}

async fn swarm_enroll_inner(server: Arc<Server>, headers: HeaderMap, body: Bytes) -> Response {
    let token = swarm_bearer(&headers);
    if token.is_empty() {
        return swarm_unauthorized();
    }
    let Some(installation) = server
        .store
        .installation_by_credential(&crypto::hash_token(&token))
    else {
        return swarm_unauthorized();
    };
    if body.len() > 16_384 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid enrollment", "status": 400}),
        );
    }
    let request: SwarmEnrollRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({"message": "invalid enrollment", "status": 400}),
            );
        }
    };
    if request.schema != 1 || request.consent != SWARM_CONSENT {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid enrollment", "status": 400}),
        );
    }
    let accounts = if request.observer_accounts.is_empty() {
        vec![installation.name.clone()]
    } else {
        request.observer_accounts
    };
    let _ = accounts;
    match server.swarm.enroll(installation.id) {
        Ok((credential, contributor)) => json_response(
            StatusCode::CREATED,
            &json!({"credential": credential, "contributorId": contributor}),
        ),
        Err(_) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"message": "enrollment unavailable", "status": 500}),
        ),
    }
}

async fn swarm_accounts(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    no_store(swarm_accounts_inner(server, headers, body).await)
}

async fn swarm_accounts_inner(server: Arc<Server>, headers: HeaderMap, body: Bytes) -> Response {
    let token = swarm_bearer(&headers);
    if token.is_empty() {
        return swarm_unauthorized();
    }
    if body.len() > 16_384 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid accounts", "status": 400}),
        );
    }
    let request: SwarmAccountsRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({"message": "invalid accounts", "status": 400}),
            );
        }
    };
    if !server
        .swarm
        .register_accounts(&token, &request.observer_accounts)
    {
        return swarm_unauthorized();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn swarm_me(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    no_store(
        if server.swarm.authenticate(&swarm_bearer(&headers)).is_some() {
            json_response(StatusCode::OK, &json!({"eligible": true}))
        } else {
            swarm_unauthorized()
        },
    )
}

async fn swarm_unenroll(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    no_store(if server.swarm.unenroll(&swarm_bearer(&headers)) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        swarm_unauthorized()
    })
}

async fn swarm_observations(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    no_store(swarm_observations_inner(server, headers, body).await)
}

async fn swarm_observations_inner(
    server: Arc<Server>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token = swarm_bearer(&headers);
    if token.is_empty() {
        return swarm_unauthorized();
    }
    if body.len() > 600_000 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid batch", "status": 400}),
        );
    }
    let request: SwarmObservationRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({"message": "invalid batch", "status": 400}),
            );
        }
    };
    if request.schema != 1 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid batch", "status": 400}),
        );
    }
    let mut records = Vec::with_capacity(request.records.len());
    for record in request.records {
        let mut observation = crate::swarm::Observation {
            kind: record.kind.clone(),
            item_key: record.item_key,
            unit_price: record.unit_price,
            total: record.total,
            quantity: record.quantity,
            at: record.observed_at,
        };
        if record.kind == "sale" {
            observation.total = record.price;
            if record.quantity > 0 {
                observation.unit_price = record.price / record.quantity;
            }
        }
        records.push(observation);
    }
    let idempotency = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let (accepted, replay, eligible) =
        server
            .swarm
            .observe(&token, idempotency, &records, SystemTime::now());
    if !eligible {
        return swarm_unauthorized();
    }
    json_response(
        StatusCode::OK,
        &json!({
            "replay": replay,
            "accepted": accepted,
            "rejected": [],
            "eligible": true
        }),
    )
}

async fn swarm_market(
    State(server): State<Arc<Server>>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Response {
    if server.swarm.authenticate(&swarm_bearer(&headers)).is_none() {
        return no_store(swarm_unauthorized());
    }
    if !crate::swarm::valid_key(&key) {
        return no_store(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid market", "status": 400}),
        ));
    }
    no_store(json_response(
        StatusCode::OK,
        &server.swarm.answer(&key, SystemTime::now()),
    ))
}

async fn swarm_market_batch(
    State(server): State<Arc<Server>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if server.swarm.authenticate(&swarm_bearer(&headers)).is_none() {
        return no_store(swarm_unauthorized());
    }
    let raw = query.get("items").map(String::as_str).unwrap_or("");
    let keys: Vec<&str> = raw.split(',').collect();
    if raw.is_empty() || keys.len() > 50 || keys.iter().any(|key| !crate::swarm::valid_key(key)) {
        return no_store(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid items", "status": 400}),
        ));
    }
    let now = SystemTime::now();
    let items: Vec<Value> = keys
        .into_iter()
        .map(|key| server.swarm.answer(key, now))
        .collect();
    no_store(json_response(StatusCode::OK, &json!({"items": items})))
}

async fn swarm_history(
    State(server): State<Arc<Server>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if server.swarm.authenticate(&swarm_bearer(&headers)).is_none() {
        return no_store(swarm_unauthorized());
    }
    let raw = query.get("items").map(String::as_str).unwrap_or("");
    let keys: Vec<String> = raw.split(',').map(str::to_owned).collect();
    if raw.is_empty() || keys.len() > 50 || keys.iter().any(|key| !crate::swarm::valid_key(key)) {
        return no_store(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"message": "invalid items", "status": 400}),
        ));
    }
    no_store(json_response(
        StatusCode::OK,
        &server.swarm.history(&keys, SystemTime::now()),
    ))
}
