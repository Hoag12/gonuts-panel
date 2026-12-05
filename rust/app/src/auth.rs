//! Browser-session cookies, PKCE, local-password checks, and the Discord
//! authorization-code client.
//!
//! A port of `panel/internal/auth`. Tokens and authorization codes are returned
//! to callers and never logged. The cookie strings match Go's `net/http`
//! attribute order exactly, including `Max-Age=0` for deletion.

use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use url::form_urlencoded;

use crate::config::{Config, OAUTH_COOKIE_MAX_AGE_SECONDS, SESSION_COOKIE_MAX_AGE_SECONDS};
use crate::crypto::{constant_time_eq, random_token, verify_password_hash};
use crate::error::Error as CrateError;

/// Browser cookie holding the opaque session token (`auth.CookieName`).
pub const SESSION_COOKIE: &str = "gonuts_session";
/// Header carrying the session CSRF token (`auth.CSRFHeader`).
pub const CSRF_HEADER: &str = "x-gonuts-csrf";
/// Short-lived OAuth state cookie (`auth.OAuthCookie`).
pub const OAUTH_COOKIE: &str = "gonuts_oauth";

const DISCORD_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DISCORD_BODY: usize = 1 << 20;

/// One session cookie. `remember` adds the 30-day Max-Age.
pub fn session_cookie(token: &str, secure: bool, remember: bool) -> String {
    let mut cookie = format!("{SESSION_COOKIE}={token}; Path=/");
    if remember {
        cookie.push_str(&format!("; Max-Age={SESSION_COOKIE_MAX_AGE_SECONDS}"));
    }
    cookie.push_str("; HttpOnly");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie.push_str("; SameSite=Lax");
    cookie
}

/// Expires the session cookie (`auth.ClearSessionCookie`).
pub fn clear_session_cookie(secure: bool) -> String {
    let mut cookie = format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie.push_str("; SameSite=Lax");
    cookie
}

/// Stores the OAuth state for ten minutes (`auth.SetOAuthCookie`).
pub fn oauth_cookie(state: &str, secure: bool) -> String {
    let mut cookie =
        format!("{OAUTH_COOKIE}={state}; Path=/; Max-Age={OAUTH_COOKIE_MAX_AGE_SECONDS}; HttpOnly");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie.push_str("; SameSite=Lax");
    cookie
}

/// Expires the OAuth state cookie (`auth.ClearOAuthCookie`).
pub fn clear_oauth_cookie(secure: bool) -> String {
    let mut cookie = format!("{OAUTH_COOKIE}=; Path=/; Max-Age=0; HttpOnly");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie.push_str("; SameSite=Lax");
    cookie
}

/// Returns the first cookie named `name` from a `Cookie` header value.
pub fn cookie_value(header: Option<&str>, name: &str) -> Option<String> {
    for pair in header?.split(';') {
        let pair = pair.trim();
        if let Some((candidate, value)) = pair.split_once('=')
            && candidate == name
        {
            return Some(value.to_owned());
        }
    }
    None
}

/// PKCE S256 challenge (`auth.Challenge`).
pub fn challenge(verifier: &str) -> String {
    use base64::Engine;
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// Whether `candidate` is the S256 challenge of `verifier`.
pub fn verify_pkce(verifier: &str, candidate: &str) -> bool {
    constant_time_eq(&challenge(verifier), candidate)
}

/// Verifies a submitted local password against the configured hash or
/// plaintext fallback. Unconfigured or empty input fails closed.
pub fn verify_local_password(config: &Config, password: &str) -> bool {
    if password.is_empty() {
        return false;
    }
    if !config.local_password_hash.is_empty() {
        return verify_password_hash(&config.local_password_hash, password);
    }
    if !config.local_password.is_empty() {
        return constant_time_eq(&config.local_password, password);
    }
    false
}

/// The subset of the Discord user object the panel stores.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct DiscordUser {
    pub id: String,
    pub username: String,
    #[serde(default)]
    pub global_name: String,
    #[serde(default)]
    pub avatar: String,
}

/// Discord authorization-code client. The fields are private so a secret cannot
/// be printed through a derived formatter.
pub struct Discord {
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    authorize_url: String,
    token_url: String,
    user_url: String,
    http: reqwest::Client,
}

impl Discord {
    /// Builds the client from panel configuration (`auth.NewDiscord`). The
    /// redirect URI is supplied by the web layer because it derives from the
    /// public base URL.
    pub fn from_config(config: &Config) -> Result<Discord, CrateError> {
        let api_base = config.discord_api_base.trim_end_matches('/');
        Discord::with_endpoints(
            config.discord_client_id.clone(),
            config.discord_client_secret.clone(),
            String::new(),
            config.oauth_authorize_url.clone(),
            format!("{api_base}/oauth2/token"),
            format!("{api_base}/users/@me"),
            build_client()?,
        )
    }

    fn with_endpoints(
        client_id: String,
        client_secret: String,
        redirect_uri: String,
        authorize_url: String,
        token_url: String,
        user_url: String,
        http: reqwest::Client,
    ) -> Result<Discord, CrateError> {
        Ok(Discord {
            client_id,
            client_secret,
            redirect_uri,
            authorize_url,
            token_url,
            user_url,
            http,
        })
    }

    /// Sets the redirect URI derived from the public base URL.
    pub fn set_redirect_uri(&mut self, redirect_uri: impl Into<String>) {
        self.redirect_uri = redirect_uri.into();
    }

    /// Builds the Discord authorization URL with PKCE S256 (`AuthorizeURLFor`).
    pub fn authorize_url_for(&self, state: &str, challenge: &str) -> String {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", "identify")
            .append_pair("state", state)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .finish();
        format!("{}?{query}", self.authorize_url)
    }

    /// Redeems the authorization code (`Exchange`). The access token is not
    /// logged or included in an error.
    pub async fn exchange(&self, code: &str, verifier: &str) -> Result<String, CrateError> {
        let form = form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.client_id)
            .append_pair("client_secret", &self.client_secret)
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("code_verifier", verifier)
            .finish();
        let response = self
            .http
            .post(&self.token_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::ACCEPT, "application/json")
            .body(form)
            .send()
            .await
            .map_err(|error| CrateError::store(format!("discord token exchange: {error}")))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(CrateError::store(format!(
                "discord token exchange: {}",
                response.status()
            )));
        }
        let body = bounded_body(response).await?;
        let parsed: TokenResponse = serde_json::from_slice(&body)
            .map_err(|error| CrateError::store(format!("discord token exchange: {error}")))?;
        if parsed.access_token.is_empty() {
            return Err(CrateError::store(
                "discord token exchange: empty access token",
            ));
        }
        Ok(parsed.access_token)
    }

    /// Fetches the authorized profile (`Me`). The bearer token is never logged.
    pub async fn me(&self, access_token: &str) -> Result<DiscordUser, CrateError> {
        let response = self
            .http
            .get(&self.user_url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {access_token}"),
            )
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| CrateError::store(format!("discord user: {error}")))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(CrateError::store(format!(
                "discord user: {}",
                response.status()
            )));
        }
        let body = bounded_body(response).await?;
        let user: DiscordUser = serde_json::from_slice(&body)
            .map_err(|error| CrateError::store(format!("discord user: {error}")))?;
        if user.id.is_empty() {
            return Err(CrateError::store("discord user: id missing"));
        }
        Ok(user)
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: String,
}

fn build_client() -> Result<reqwest::Client, CrateError> {
    crate::crypto::install_tls_provider();
    reqwest::Client::builder()
        .timeout(DISCORD_HTTP_TIMEOUT)
        .build()
        .map_err(|error| CrateError::store(format!("discord http client: {error}")))
}

async fn bounded_body(response: reqwest::Response) -> Result<Vec<u8>, CrateError> {
    let body = response
        .bytes()
        .await
        .map_err(|error| CrateError::store(format!("discord response: {error}")))?;
    if body.len() > MAX_DISCORD_BODY {
        return Err(CrateError::store("discord response too large"));
    }
    Ok(body.to_vec())
}

/// Generates a PKCE verifier: 32 random bytes, 43 base64url characters.
pub fn new_verifier() -> Result<String, CrateError> {
    random_token(32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;

    use axum::extract::Form;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde::Deserialize;
    use serde_json::json;

    fn config() -> Config {
        Config {
            addr: ":8080".into(),
            public_base_url: "http://localhost:8080".into(),
            extra_origins: Vec::new(),
            data_dir: PathBuf::from("data"),
            discord_client_id: "client".into(),
            discord_client_secret: "secret".into(),
            allowed_discord_ids: HashSet::new(),
            trust_proxy: false,
            dev_login: false,
            cookie_secure: false,
            panel_cache_bytes: 16 << 20,
            oauth_authorize_url: "https://discord.example/authorize".into(),
            discord_api_base: "https://discord.example/api".into(),
            discord_enabled: true,
            local_password_hash: String::new(),
            local_password: String::new(),
            local_user: "local".into(),
            remote_state_url: String::new(),
            swarm_secret: vec![0; 32],
            ranking_salt: String::new(),
            hide_local_login: false,
            auth_disabled: false,
            allow_unauth_lan: false,
        }
    }

    #[test]
    fn cookies_match_go_attribute_order() {
        assert_eq!(
            session_cookie("tok", false, true),
            "gonuts_session=tok; Path=/; Max-Age=2592000; HttpOnly; SameSite=Lax"
        );
        assert_eq!(
            session_cookie("tok", true, false),
            "gonuts_session=tok; Path=/; HttpOnly; Secure; SameSite=Lax"
        );
        assert_eq!(
            clear_session_cookie(false),
            "gonuts_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax"
        );
        assert_eq!(
            oauth_cookie("state", false),
            "gonuts_oauth=state; Path=/; Max-Age=600; HttpOnly; SameSite=Lax"
        );
        assert_eq!(
            clear_oauth_cookie(true),
            "gonuts_oauth=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax"
        );
    }

    #[test]
    fn cookie_parsing_skips_malformed_pairs_and_finds_the_named_cookie() {
        let header = "broken; gonuts_session=abc; other=1";
        assert_eq!(
            cookie_value(Some(header), SESSION_COOKIE).as_deref(),
            Some("abc")
        );
        assert_eq!(cookie_value(Some(header), "missing"), None);
        assert_eq!(cookie_value(None, SESSION_COOKIE), None);
    }

    #[test]
    fn pkce_matches_the_rfc_vector_and_rejects_a_different_verifier() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(challenge(verifier), expected);
        assert!(verify_pkce(verifier, expected));
        assert!(!verify_pkce("another-verifier", expected));
        assert_eq!(new_verifier().expect("verifier").len(), 43);
    }

    #[test]
    fn local_password_verification_prefers_the_hash_and_fails_closed() {
        let mut cfg = config();
        let hash = crate::crypto::pbkdf2_hash("correct horse", 1_000).expect("hash");
        cfg.local_password_hash = hash;
        cfg.local_password = "plaintext".into();
        assert!(verify_local_password(&cfg, "correct horse"));
        assert!(!verify_local_password(&cfg, "plaintext"));
        assert!(!verify_local_password(&cfg, ""));

        cfg.local_password_hash.clear();
        assert!(verify_local_password(&cfg, "plaintext"));
        assert!(!verify_local_password(&cfg, "wrong"));
    }

    #[derive(Deserialize)]
    struct TokenForm {
        code: String,
        code_verifier: String,
        grant_type: String,
    }

    async fn token(Form(form): Form<TokenForm>) -> Json<serde_json::Value> {
        assert_eq!(form.grant_type, "authorization_code");
        assert_eq!(form.code, "the-code");
        assert_eq!(form.code_verifier, "the-verifier");
        Json(json!({"access_token": "access-token"}))
    }

    async fn me(headers: HeaderMap) -> Result<Json<serde_json::Value>, StatusCode> {
        let header = headers
            .get(reqwest::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        if header != Some("Bearer access-token") {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(Json(json!({
            "id": "42",
            "username": "name",
            "global_name": "Global",
            "avatar": "avatar-hash"
        })))
    }

    async fn mock_discord() -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route("/oauth2/token", post(token))
            .route("/users/@me", get(me));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock discord");
        let address = listener.local_addr().expect("address");
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock discord");
        });
        (format!("http://{address}"), handle)
    }

    #[tokio::test]
    async fn discord_exchange_and_profile_match_the_flow() {
        let (base, handle) = mock_discord().await;
        let client = Discord::with_endpoints(
            "client".into(),
            "secret".into(),
            "http://localhost/auth/callback".into(),
            "https://discord.example/authorize".into(),
            format!("{base}/oauth2/token"),
            format!("{base}/users/@me"),
            build_client().expect("client"),
        )
        .expect("discord");
        let token = client
            .exchange("the-code", "the-verifier")
            .await
            .expect("exchange");
        assert_eq!(token, "access-token");
        let user = client.me(&token).await.expect("me");
        assert_eq!(user.id, "42");
        assert_eq!(user.username, "name");
        assert_eq!(user.global_name, "Global");
        assert_eq!(user.avatar, "avatar-hash");
        handle.abort();
    }

    #[test]
    fn authorize_url_contains_every_pkce_parameter() {
        let client = Discord::with_endpoints(
            "client id".into(),
            "secret".into(),
            "http://localhost:8080/auth/callback".into(),
            "https://discord.example/authorize".into(),
            "http://token".into(),
            "http://user".into(),
            build_client().expect("client"),
        )
        .expect("discord");
        let url = client.authorize_url_for("state", "challenge");
        assert!(url.starts_with("https://discord.example/authorize?"));
        for expected in [
            "client_id=client+id",
            "code_challenge=challenge",
            "code_challenge_method=S256",
            "redirect_uri=http%3A%2F%2Flocalhost%3A8080%2Fauth%2Fcallback",
            "response_type=code",
            "scope=identify",
            "state=state",
        ] {
            assert!(url.contains(expected), "missing {expected} in {url}");
        }
    }
}
