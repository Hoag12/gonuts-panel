//! Startup configuration.
//!
//! A direct port of `panel/internal/config/config.go`: the same `GONUTS_*`
//! variables, the same defaults, and the same startup guards. The environment
//! is read through a caller-supplied accessor so tests never mutate the
//! process environment.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::crypto;
use crate::error::Error;

/// Default listen address: every interface, port 8080 (`GONUTS_ADDR` default).
pub const DEFAULT_ADDR: &str = ":8080";

/// Default state directory (`GONUTS_DATA_DIR` default).
pub const DEFAULT_DATA_DIR: &str = "./data";

/// Default mod-panel cache size: 16 MiB (`GONUTS_PANEL_CACHE_BYTES` default).
pub const DEFAULT_PANEL_CACHE_BYTES: i64 = 16 << 20;

/// Default public origin (`GONUTS_PUBLIC_BASE_URL` default).
pub const DEFAULT_PUBLIC_BASE_URL: &str = "http://localhost:8080";

/// Default Discord authorization endpoint.
pub const DEFAULT_OAUTH_AUTHORIZE_URL: &str = "https://discord.com/oauth2/authorize";

/// Default Discord API base.
pub const DEFAULT_DISCORD_API_BASE: &str = "https://discord.com/api";

/// Default local account id shown by local sign-in.
pub const DEFAULT_LOCAL_USER: &str = "local";

/// Size of the persisted swarm signing key in bytes.
pub const SWARM_KEY_BYTES: usize = 32;

/// Session cookie lifetime, in seconds: 30 days (`auth.sessionMaxAge`).
pub const SESSION_COOKIE_MAX_AGE_SECONDS: i64 = 30 * 24 * 60 * 60;

/// OAuth state cookie lifetime, in seconds: 10 minutes (`auth.oauthMaxAge`).
pub const OAUTH_COOKIE_MAX_AGE_SECONDS: i64 = 10 * 60;

/// Resolved panel configuration.
///
/// Deliberately not `Debug`/`Clone`: the struct holds the swarm signing key and
/// the local password, and no caller needs to duplicate or print them.
pub struct Config {
    /// Listen address, Go spelling (`:8080` binds every interface).
    pub addr: String,
    /// Public origin without a trailing slash.
    pub public_base_url: String,
    /// Extra origins mutations may come from, in `scheme://host` form.
    pub extra_origins: Vec<String>,
    /// State directory holding `state.json` and `swarm.key`.
    pub data_dir: PathBuf,
    /// Discord OAuth client id.
    pub discord_client_id: String,
    /// Discord OAuth client secret.
    pub discord_client_secret: String,
    /// Discord user ids allowed to sign in; empty means everyone.
    pub allowed_discord_ids: HashSet<String>,
    /// Trust `X-Forwarded-*` headers from a reverse proxy.
    pub trust_proxy: bool,
    /// Mint a local session without Discord proof (loopback only).
    pub dev_login: bool,
    /// Mark cookies `Secure`; defaults to the public scheme.
    pub cookie_secure: bool,
    /// Mod panel cache size in bytes.
    pub panel_cache_bytes: i64,
    /// Discord authorization endpoint.
    pub oauth_authorize_url: String,
    /// Discord API base.
    pub discord_api_base: String,
    /// True when both the Discord client id and secret are set.
    pub discord_enabled: bool,
    /// Preferred PBKDF2 hash for local sign-in.
    pub local_password_hash: String,
    /// Plaintext local password fallback; compared in constant time.
    pub local_password: String,
    /// Account id and display name local sign-in creates.
    pub local_user: String,
    /// PostgreSQL URL used to mirror state across redeploys.
    pub remote_state_url: String,
    /// 32-byte key signing stateless community credentials.
    pub swarm_secret: Vec<u8>,
    /// Domain-separated, public-safe ranking account-id salt.
    pub ranking_salt: String,
    /// Keep the local endpoint available while the login page hides it.
    pub hide_local_login: bool,
    /// Auto-create a loopback session for the dashboard.
    pub auth_disabled: bool,
    /// Explicit opt-in for [`Config::auth_disabled`] on a non-loopback bind.
    pub allow_unauth_lan: bool,
}

impl Config {
    /// Resolves the configuration from `env`. This is the interface later
    /// modules and tests use; it never reads or mutates the process
    /// environment itself.
    pub fn load(env: impl Fn(&str) -> Option<String>) -> Result<Config, Error> {
        load(env)
    }

    /// Resolves the configuration from the actual process environment. Only
    /// the future app assembly should call this.
    pub fn load_from_env() -> Result<Config, Error> {
        load_from_env()
    }

    /// Reports whether a local password or hash can sign a browser in. A
    /// whitespace-only plaintext value counts as unset, but spaces inside a
    /// real password are preserved (`config.Config.LocalAuthEnabled`).
    pub fn local_auth_enabled(&self) -> bool {
        !self.local_password_hash.is_empty() || !self.local_password.trim().is_empty()
    }
}

/// Why a string is not an acceptable origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OriginProblem {
    /// No absolute `scheme://host`.
    NoAbsoluteUrl,
    /// A scheme other than http or https.
    UnsupportedScheme,
    /// A path, query, fragment, or userinfo after the origin.
    NotBareOrigin,
}

/// The pieces of a URL this module needs. Only absolute `scheme://host` URLs
/// are accepted; everything after the authority is kept to detect disallowed
/// paths, queries, fragments, and userinfo.
struct UrlParts<'a> {
    scheme: String,
    host: &'a str,
    path: &'a str,
    has_query: bool,
    has_fragment: bool,
    has_user: bool,
}

/// Splits `raw` into scheme and authority without a full URL library. The
/// accepted grammar is the subset Go's `net/url` needs here: an absolute URL
/// with a validated host and optional port.
fn split_url(raw: &str) -> Option<UrlParts<'_>> {
    let colon = raw.find(':')?;
    let scheme = &raw[..colon];
    let mut scheme_chars = scheme.chars();
    if !scheme_chars.next()?.is_ascii_alphabetic()
        || !scheme_chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let rest = raw[colon + 1..].strip_prefix("//")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let remainder = &rest[authority_end..];
    let (host, has_user) = match authority.rsplit_once('@') {
        Some((_, host)) => (host, true),
        None => (authority, false),
    };
    let host = validated_authority(host)?;
    let path_end = remainder.find(['?', '#']).unwrap_or(remainder.len());
    let path = &remainder[..path_end];
    let tail = &remainder[path_end..];
    Some(UrlParts {
        scheme: scheme.to_ascii_lowercase(),
        host,
        path,
        has_query: tail.starts_with('?'),
        has_fragment: tail.contains('#'),
        has_user,
    })
}

/// Validates a `host[:port]` or `[v6][:port]` authority and returns it as
/// written, so origin comparisons keep the exact spelling Go's `u.Host` has.
fn validated_authority(authority: &str) -> Option<&str> {
    if authority.is_empty()
        || authority.bytes().any(|byte| {
            byte <= b' '
                || byte == 0x7f
                || matches!(
                    byte,
                    b'"' | b'<' | b'>' | b'`' | b'{' | b'}' | b'|' | b'\\' | b'^'
                )
        })
    {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        if end == 0 {
            return None;
        }
        let after = &rest[end + 1..];
        if !after.is_empty() && !valid_port(after.strip_prefix(':')?) {
            return None;
        }
        return Some(authority);
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if host.contains(':') || host.is_empty() || port.is_some_and(|port| !valid_port(port)) {
        return None;
    }
    Some(authority)
}

/// An optional port is a run of ASCII digits or empty, as Go accepts.
fn valid_port(port: &str) -> bool {
    port.bytes().all(|byte| byte.is_ascii_digit())
}

/// Strips the port and IPv6 brackets from an authority (`net/url.Hostname`).
fn hostname(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.find(']').map_or(host, |end| &rest[..end]);
    }
    host.find(':').map_or(host, |colon| &host[..colon])
}

/// Validates an origin and returns it normalised as `scheme://host`.
fn origin_core(raw: &str) -> Result<String, OriginProblem> {
    let parts = split_url(raw).ok_or(OriginProblem::NoAbsoluteUrl)?;
    if parts.scheme != "http" && parts.scheme != "https" {
        return Err(OriginProblem::UnsupportedScheme);
    }
    if !parts.path.is_empty() || parts.has_query || parts.has_fragment || parts.has_user {
        return Err(OriginProblem::NotBareOrigin);
    }
    Ok(format!("{}://{}", parts.scheme, parts.host))
}

/// Rejects a `GONUTS_PUBLIC_BASE_URL` that is not a bare http(s) origin.
fn check_base_url(base: &str) -> Result<(), Error> {
    origin_core(base).map(|_| ()).map_err(|problem| {
        Error::config(match problem {
            OriginProblem::NoAbsoluteUrl => {
                "GONUTS_PUBLIC_BASE_URL must be an absolute http(s) URL"
            }
            OriginProblem::UnsupportedScheme => "GONUTS_PUBLIC_BASE_URL must use http or https",
            OriginProblem::NotBareOrigin => {
                "GONUTS_PUBLIC_BASE_URL must be an origin without a path"
            }
        })
    })
}

/// Parses `GONUTS_EXTRA_ORIGINS`: a comma separated list of bare origins that
/// mutations may also come from (`config.parseExtraOrigins`).
pub fn parse_extra_origins(raw: &str) -> Result<Vec<String>, Error> {
    let mut origins = Vec::new();
    for item in raw.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        match origin_core(item) {
            Ok(origin) => origins.push(origin),
            Err(problem) => {
                return Err(Error::config(match problem {
                    OriginProblem::NoAbsoluteUrl => {
                        format!(
                            "GONUTS_EXTRA_ORIGINS entry {item:?} must be an absolute http(s) origin"
                        )
                    }
                    OriginProblem::UnsupportedScheme => {
                        format!("GONUTS_EXTRA_ORIGINS entry {item:?} must use http or https")
                    }
                    OriginProblem::NotBareOrigin => {
                        format!(
                            "GONUTS_EXTRA_ORIGINS entry {item:?} must be an origin without a path"
                        )
                    }
                }));
            }
        }
    }
    Ok(origins)
}

/// Reports whether `host` is one of the three loopback spellings the panel
/// accepts.
fn is_loopback_hostname(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

/// Reports whether `base` is an http(s) origin whose host is loopback. Dev
/// login mints a session without Discord proof, so it is only safe to expose
/// on a loopback origin (`config.IsLoopbackBaseURL`).
pub fn is_loopback_base_url(base: &str) -> bool {
    let Some(parts) = split_url(base) else {
        return false;
    };
    if parts.scheme != "http" && parts.scheme != "https" {
        return false;
    }
    is_loopback_hostname(hostname(parts.host))
}

/// Splits a listen address into host and port (`net.SplitHostPort` shape).
fn split_host_port(addr: &str) -> Option<(&str, &str)> {
    if let Some(rest) = addr.strip_prefix('[') {
        let end = rest.find(']')?;
        let port = rest[end + 1..].strip_prefix(':')?;
        if port.contains(':') {
            return None;
        }
        return Some((&rest[..end], port));
    }
    let colon = addr.find(':')?;
    let host = &addr[..colon];
    let port = &addr[colon + 1..];
    if port.contains(':') {
        return None;
    }
    Some((host, port))
}

/// Reports whether a listen address binds only a loopback interface. An empty
/// host (`:8080`) binds every interface and is deliberately refused
/// (`config.IsLoopbackAddr`).
pub fn is_loopback_addr(addr: &str) -> bool {
    split_host_port(addr).is_some_and(|(host, _port)| is_loopback_hostname(host))
}

/// Reports whether a request may be treated as same-origin. `origin` wins;
/// when it is absent the `referer` is compared, and its path is ignored. A
/// request carrying neither header is rejected (`auth.OriginAllowed`).
pub fn origin_allowed(origin: Option<&str>, referer: Option<&str>, base: &str) -> bool {
    let value = origin
        .filter(|value| !value.is_empty())
        .or_else(|| referer.filter(|value| !value.is_empty()));
    let Some(value) = value else {
        return false;
    };
    let Some(origin_parts) = split_url(value) else {
        return false;
    };
    let Some(base_parts) = split_url(base) else {
        return false;
    };
    origin_parts.scheme.eq_ignore_ascii_case(&base_parts.scheme)
        && origin_parts.host.eq_ignore_ascii_case(base_parts.host)
}

/// Reports whether the request origin matches any configured origin. The first
/// entry is the public base URL; the rest are alternate operator origins
/// (`auth.OriginAllowedAny`).
pub fn origin_allowed_any(origin: Option<&str>, referer: Option<&str>, bases: &[String]) -> bool {
    bases
        .iter()
        .any(|base| !base.is_empty() && origin_allowed(origin, referer, base))
}

/// Reads one environment value, trimming it and falling back when it is unset
/// or blank (`config.env`).
fn env_or(env: &impl Fn(&str) -> Option<String>, key: &str, fallback: &str) -> String {
    match env(key) {
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                fallback.to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        None => fallback.to_owned(),
    }
}

/// Reads one environment value without trimming (`os.Getenv`).
fn env_raw(env: &impl Fn(&str) -> Option<String>, key: &str) -> String {
    env(key).unwrap_or_default()
}

/// Parses a Go `strconv.ParseBool` value. Anything else is not a boolean.
fn parse_go_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// Reads a boolean environment value with a fallback (`config.boolEnv`).
fn bool_env(env: &impl Fn(&str) -> Option<String>, key: &str, fallback: bool) -> bool {
    let value = env_raw(env, key);
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return fallback;
    }
    parse_go_bool(trimmed).unwrap_or(fallback)
}

/// The pre-`swarm.key` credential-signing secret derivation. Existing community
/// credentials keep validating when a data directory is upgraded
/// (`config.Load`'s legacy seed).
pub fn legacy_swarm_secret(
    base: &str,
    local_password: &str,
    local_password_hash: &str,
) -> [u8; SWARM_KEY_BYTES] {
    let digest = Sha256::digest(
        format!("gonuts-swarm|{base}|{local_password}|{local_password_hash}").as_bytes(),
    );
    let mut secret = [0u8; SWARM_KEY_BYTES];
    secret.copy_from_slice(&digest);
    secret
}

/// Creates the data directory, private on Unix (`MkdirAll(dir, 0700)`).
fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Creates a new key file atomically, mode 0600 on Unix. `create_new` is the
/// `O_EXCL` guard, so two starting panels can never both seed a key. On Windows
/// the file inherits the state directory's ACL, which is the native equivalent
/// of the Unix mode.
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Reads the persistent swarm signing key, seeding it on first start.
fn read_or_create_swarm_secret(cfg: &Config, base: &str) -> Result<Vec<u8>, Error> {
    let key_path = cfg.data_dir.join("swarm.key");
    let key = match fs::read(&key_path) {
        Ok(key) => key,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            create_private_dir(&cfg.data_dir)?;
            let legacy = legacy_swarm_secret(base, &cfg.local_password, &cfg.local_password_hash);
            let mut file = create_private_file(&key_path)?;
            file.write_all(&legacy)?;
            drop(file);
            legacy.to_vec()
        }
        Err(error) => return Err(error.into()),
    };
    if key.len() != SWARM_KEY_BYTES {
        return Err(Error::config("invalid swarm signing key length"));
    }
    Ok(key)
}

/// Resolves the panel configuration from `env`.
///
/// Failures are startup guards, not warnings: the Go panel refuses to start
/// with an unusable sign-in method, a dev/auto login exposed beyond loopback,
/// or a malformed public origin.
pub fn load(env: impl Fn(&str) -> Option<String>) -> Result<Config, Error> {
    let base = env_or(&env, "GONUTS_PUBLIC_BASE_URL", DEFAULT_PUBLIC_BASE_URL);
    let base = base.trim_end_matches('/').to_owned();
    check_base_url(&base)?;

    let mut cfg = Config {
        addr: env_or(&env, "GONUTS_ADDR", DEFAULT_ADDR),
        public_base_url: base.clone(),
        extra_origins: parse_extra_origins(&env_raw(&env, "GONUTS_EXTRA_ORIGINS"))?,
        data_dir: PathBuf::from(env_or(&env, "GONUTS_DATA_DIR", DEFAULT_DATA_DIR)),
        discord_client_id: env_raw(&env, "GONUTS_DISCORD_CLIENT_ID"),
        discord_client_secret: env_raw(&env, "GONUTS_DISCORD_CLIENT_SECRET"),
        allowed_discord_ids: HashSet::new(),
        trust_proxy: bool_env(&env, "GONUTS_TRUST_PROXY", false),
        dev_login: bool_env(&env, "GONUTS_DEV_LOGIN", false),
        cookie_secure: false,
        panel_cache_bytes: DEFAULT_PANEL_CACHE_BYTES,
        oauth_authorize_url: env_or(
            &env,
            "GONUTS_OAUTH_AUTHORIZE_URL",
            DEFAULT_OAUTH_AUTHORIZE_URL,
        ),
        discord_api_base: env_or(&env, "GONUTS_DISCORD_API_BASE", DEFAULT_DISCORD_API_BASE),
        discord_enabled: false,
        // The hash is trimmed, but the plaintext is not: a password may
        // legitimately end in a space and the hash generator uses the exact
        // bytes the operator typed.
        local_password_hash: env_raw(&env, "GONUTS_LOCAL_PASSWORD_HASH")
            .trim()
            .to_owned(),
        local_password: env_raw(&env, "GONUTS_LOCAL_PASSWORD"),
        local_user: env_or(&env, "GONUTS_LOCAL_USER", DEFAULT_LOCAL_USER),
        remote_state_url: env_raw(&env, "GONUTS_REMOTE_STATE_URL").trim().to_owned(),
        swarm_secret: Vec::new(),
        ranking_salt: String::new(),
        hide_local_login: false,
        auth_disabled: bool_env(&env, "GONUTS_AUTH_DISABLED", false),
        allow_unauth_lan: bool_env(&env, "GONUTS_ALLOW_UNAUTH_LAN", false),
    };

    cfg.discord_enabled =
        !cfg.discord_client_id.is_empty() && !cfg.discord_client_secret.is_empty();
    for id in env_raw(&env, "GONUTS_ALLOWED_DISCORD_IDS").split(',') {
        let id = id.trim();
        if !id.is_empty() {
            cfg.allowed_discord_ids.insert(id.to_owned());
        }
    }
    if let Ok(bytes) = env_raw(&env, "GONUTS_PANEL_CACHE_BYTES").parse::<i64>()
        && bytes > 0
    {
        cfg.panel_cache_bytes = bytes;
    }

    cfg.swarm_secret = read_or_create_swarm_secret(&cfg, &base)?;
    cfg.ranking_salt = crypto::ranking_salt(&cfg.swarm_secret)?;

    cfg.cookie_secure = bool_env(&env, "GONUTS_COOKIE_SECURE", base.starts_with("https://"));
    cfg.hide_local_login = bool_env(&env, "GONUTS_HIDE_LOCAL_LOGIN", false);

    if cfg.dev_login && !is_loopback_base_url(&base) {
        return Err(Error::config(
            "GONUTS_DEV_LOGIN requires a loopback GONUTS_PUBLIC_BASE_URL (localhost, 127.0.0.1, or [::1])",
        ));
    }
    if cfg.auth_disabled && !cfg.allow_unauth_lan {
        if !is_loopback_base_url(&base) {
            return Err(Error::config(
                "GONUTS_AUTH_DISABLED requires a loopback GONUTS_PUBLIC_BASE_URL (or set GONUTS_ALLOW_UNAUTH_LAN=1)",
            ));
        }
        if !is_loopback_addr(&cfg.addr) {
            return Err(Error::config(
                "GONUTS_AUTH_DISABLED requires GONUTS_ADDR to bind loopback, e.g. 127.0.0.1:8080 (or set GONUTS_ALLOW_UNAUTH_LAN=1)",
            ));
        }
    }
    // Mirror the hash generator's minimum so the plaintext fallback cannot be
    // a password the generator would refuse. The raw value is measured, not a
    // trimmed copy.
    if !cfg.local_password.trim().is_empty()
        && cfg.local_password.len() < crypto::MIN_PASSWORD_LENGTH
    {
        return Err(Error::config(format!(
            "GONUTS_LOCAL_PASSWORD must be at least {} characters",
            crypto::MIN_PASSWORD_LENGTH
        )));
    }
    if !cfg.dev_login && !cfg.discord_enabled && !cfg.local_auth_enabled() && !cfg.auth_disabled {
        return Err(Error::config(
            "Discord client id/secret or GONUTS_LOCAL_PASSWORD_HASH/GONUTS_LOCAL_PASSWORD are required unless GONUTS_DEV_LOGIN=1 or GONUTS_AUTH_DISABLED=1",
        ));
    }
    Ok(cfg)
}

/// Resolves the configuration from the process environment.
pub fn load_from_env() -> Result<Config, Error> {
    load(|key| std::env::var(key).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A uniquely named directory that removes itself when the test ends.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "gonuts-panel-config-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// A test environment: no process env mutation, every sign-in variable
    /// starts unset, and the state directory is a fresh temp dir.
    struct TestEnv {
        vars: std::collections::HashMap<String, String>,
        dir: TempDir,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = TempDir::new();
            let mut vars = std::collections::HashMap::new();
            for key in [
                "GONUTS_PUBLIC_BASE_URL",
                "GONUTS_DISCORD_CLIENT_ID",
                "GONUTS_DISCORD_CLIENT_SECRET",
                "GONUTS_ALLOWED_DISCORD_IDS",
                "GONUTS_DEV_LOGIN",
                "GONUTS_LOCAL_PASSWORD_HASH",
                "GONUTS_LOCAL_PASSWORD",
                "GONUTS_LOCAL_USER",
                "GONUTS_AUTH_DISABLED",
                "GONUTS_ALLOW_UNAUTH_LAN",
                "GONUTS_ADDR",
            ] {
                vars.insert(key.to_owned(), String::new());
            }
            vars.insert(
                "GONUTS_DATA_DIR".to_owned(),
                dir.path().to_string_lossy().into_owned(),
            );
            Self { vars, dir }
        }

        fn set(&mut self, key: &str, value: &str) -> &mut Self {
            self.vars.insert(key.to_owned(), value.to_owned());
            self
        }

        fn set_data_dir(&mut self, dir: &Path) -> &mut Self {
            self.vars.insert(
                "GONUTS_DATA_DIR".to_owned(),
                dir.to_string_lossy().into_owned(),
            );
            self
        }

        fn dir(&self) -> &Path {
            self.dir.path()
        }

        fn load(&self) -> Result<Config, Error> {
            load(|key| self.vars.get(key).cloned())
        }
    }

    fn hex(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }

    fn discord(env: &mut TestEnv) -> &mut TestEnv {
        env.set("GONUTS_DISCORD_CLIENT_ID", "client")
            .set("GONUTS_DISCORD_CLIENT_SECRET", "secret")
    }

    #[test]
    fn swarm_secret_is_private_and_persistent() {
        let mut env = TestEnv::new();
        discord(&mut env);
        let first = env.load().expect("first start");
        env.set("GONUTS_PUBLIC_BASE_URL", "https://another.example.com");
        let second = env.load().expect("second start");
        assert_eq!(first.swarm_secret.len(), SWARM_KEY_BYTES);
        assert_eq!(first.swarm_secret, second.swarm_secret);
        assert_eq!(
            fs::read(env.dir().join("swarm.key")).expect("key file"),
            first.swarm_secret
        );
    }

    #[test]
    fn swarm_secret_migrates_the_legacy_derivation() {
        let mut env = TestEnv::new();
        const BASE: &str = "https://panel.example.com";
        const PASSWORD: &str = "correct horse";
        const PASSWORD_HASH: &str = "pbkdf2-sha256$600000$c2FsdA$a2V5";
        env.set("GONUTS_PUBLIC_BASE_URL", BASE)
            .set("GONUTS_LOCAL_PASSWORD", PASSWORD)
            .set("GONUTS_LOCAL_PASSWORD_HASH", PASSWORD_HASH);
        let cfg = env.load().expect("first start");
        let legacy = legacy_swarm_secret(BASE, PASSWORD, PASSWORD_HASH);
        assert_eq!(cfg.swarm_secret, legacy);
        assert_eq!(
            hex(&cfg.swarm_secret),
            "5be29e6fac04c9b99548380fd95cb20c3615fe393bd16cd35eba827bd227272d"
        );
        assert_eq!(
            fs::read(env.dir().join("swarm.key")).expect("key file"),
            legacy
        );
    }

    #[test]
    fn ranking_salt_is_stable_and_domain_separated() {
        let mut env = TestEnv::new();
        discord(&mut env);
        let first = env.load().expect("first start");
        env.set("GONUTS_PUBLIC_BASE_URL", "https://another.example.com");
        let second = env.load().expect("second start");

        assert_eq!(first.ranking_salt.len(), 43);
        assert!(!first.ranking_salt.contains(['+', '/', '=']));
        assert_eq!(first.ranking_salt, second.ranking_salt);
        let encoded_secret =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&first.swarm_secret);
        assert!(!first.ranking_salt.contains(&encoded_secret));

        let other_dir = TempDir::new();
        env.set_data_dir(other_dir.path());
        let third = env.load().expect("third start");
        assert_ne!(third.ranking_salt, first.ranking_salt);
    }

    #[test]
    fn load_defaults_and_normalizes() {
        let mut env = TestEnv::new();
        // Dev login is only allowed on a loopback origin.
        env.set("GONUTS_PUBLIC_BASE_URL", "http://localhost:8080/")
            .set("GONUTS_DEV_LOGIN", "1");
        let cfg = env.load().expect("defaults");
        assert_eq!(cfg.public_base_url, "http://localhost:8080");
        assert!(cfg.dev_login);
        assert_eq!(cfg.addr, ":8080");
        assert_eq!(cfg.panel_cache_bytes, 16 << 20);
        assert_eq!(cfg.panel_cache_bytes, DEFAULT_PANEL_CACHE_BYTES);
        assert_eq!(cfg.local_user, "local");
        assert_eq!(cfg.oauth_authorize_url, DEFAULT_OAUTH_AUTHORIZE_URL);
        assert_eq!(cfg.discord_api_base, DEFAULT_DISCORD_API_BASE);
        assert!(!cfg.discord_enabled);
        assert!(!cfg.cookie_secure);
        assert!(!cfg.hide_local_login);
        assert!(!cfg.trust_proxy);
        assert!(!cfg.auth_disabled);
        assert!(!cfg.allow_unauth_lan);
        assert!(cfg.extra_origins.is_empty());
        assert!(cfg.allowed_discord_ids.is_empty());
        assert_eq!(cfg.remote_state_url, "");
        assert!(!cfg.local_auth_enabled());
        assert_eq!(DEFAULT_DATA_DIR, "./data");
    }

    #[test]
    fn load_rejects_dev_login_on_a_public_origin() {
        let mut env = TestEnv::new();
        env.set(
            "GONUTS_PUBLIC_BASE_URL",
            "https://gonuts-panel-8080.app.github.dev",
        )
        .set("GONUTS_DEV_LOGIN", "1");
        assert!(env.load().is_err(), "dev login on a public origin");

        for base in [
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "https://localhost",
        ] {
            env.set("GONUTS_PUBLIC_BASE_URL", base);
            let cfg = env
                .load()
                .unwrap_or_else(|error| panic!("base {base}: {error}"));
            assert!(cfg.dev_login, "base {base}");
        }
    }

    #[test]
    fn load_rejects_a_bad_base_url() {
        let mut env = TestEnv::new();
        for bad in [
            "https://panel.example.com/path",
            "https://panel.example.com?x=1",
            "https://panel.example.com#frag",
            "https://user@panel.example.com",
            "ftp://panel.example.com",
            "panel.example.com",
            ":8080",
        ] {
            env.set("GONUTS_PUBLIC_BASE_URL", bad);
            assert!(env.load().is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn auth_disabled_is_loopback_only() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "http://127.0.0.1:8080")
            .set("GONUTS_ADDR", "127.0.0.1:8080")
            .set("GONUTS_AUTH_DISABLED", "1");
        let cfg = env.load().expect("loopback auto login");
        assert!(cfg.auth_disabled);

        env.set("GONUTS_ADDR", ":8080");
        assert!(env.load().is_err(), "auto login bound every interface");
        env.set("GONUTS_ADDR", "127.0.0.1:8080")
            .set("GONUTS_PUBLIC_BASE_URL", "http://192.168.1.20:8080");
        assert!(env.load().is_err(), "auto login had a LAN base URL");
    }

    #[test]
    fn auth_disabled_lan_opt_in() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "http://192.168.1.20:8080")
            .set("GONUTS_ADDR", "0.0.0.0:8080")
            .set("GONUTS_AUTH_DISABLED", "1");
        assert!(env.load().is_err(), "LAN auto login without opt-in");

        env.set("GONUTS_ALLOW_UNAUTH_LAN", "1");
        let cfg = env.load().expect("LAN auto login opt-in");
        assert!(cfg.auth_disabled);
        assert!(cfg.allow_unauth_lan);
    }

    #[test]
    fn local_hash_without_discord_still_starts() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "http://192.168.1.20:8080")
            .set(
                "GONUTS_LOCAL_PASSWORD_HASH",
                "pbkdf2-sha256$600000$c2FsdA$a2V5",
            );
        let cfg = env.load().expect("local-hash-only startup");
        assert!(!cfg.discord_enabled);
        assert!(cfg.local_auth_enabled());
        assert_eq!(cfg.local_user, "local");
        assert!(!cfg.cookie_secure, "plain http must default to insecure");
    }

    #[test]
    fn local_plaintext_fallback_preserves_bytes() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "https://panel.example.com")
            .set("GONUTS_LOCAL_PASSWORD", "correct horse ")
            .set("GONUTS_LOCAL_USER", "owner");
        let cfg = env.load().expect("plaintext fallback");
        assert!(cfg.local_auth_enabled());
        assert_eq!(cfg.local_password, "correct horse ");
        assert_eq!(cfg.local_user, "owner");
        assert!(cfg.cookie_secure, "https must default to a secure cookie");
    }

    #[test]
    fn load_rejects_no_sign_in_method() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "https://panel.example.com");
        assert!(env.load().is_err());
    }

    #[test]
    fn whitespace_only_plaintext_is_not_a_sign_in_method() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "https://panel.example.com")
            .set("GONUTS_LOCAL_PASSWORD", "   ");
        assert!(env.load().is_err());
    }

    #[test]
    fn plaintext_minimum_length_is_enforced() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "https://panel.example.com")
            .set("GONUTS_LOCAL_PASSWORD", "abc");
        assert!(env.load().is_err(), "three-character password accepted");

        env.set("GONUTS_LOCAL_PASSWORD", "abcd");
        let cfg = env.load().expect("four-character password");
        assert_eq!(cfg.local_password, "abcd");
        assert!(cfg.local_auth_enabled());
    }

    #[test]
    fn discord_only_and_discord_plus_local_both_start() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "https://panel.example.com");
        discord(&mut env);
        let cfg = env.load().expect("discord only");
        assert!(cfg.discord_enabled);
        assert!(!cfg.local_auth_enabled());

        env.set(
            "GONUTS_LOCAL_PASSWORD_HASH",
            "pbkdf2-sha256$600000$c2FsdA$a2V5",
        )
        .set("GONUTS_LOCAL_USER", "owner");
        let cfg = env.load().expect("discord plus local");
        assert!(cfg.discord_enabled);
        assert!(cfg.local_auth_enabled());
        assert_eq!(cfg.local_user, "owner");
    }

    #[test]
    fn dev_login_still_requires_loopback_with_other_methods() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "http://192.168.1.20:8080")
            .set("GONUTS_DEV_LOGIN", "1")
            .set(
                "GONUTS_LOCAL_PASSWORD_HASH",
                "pbkdf2-sha256$1000$c2FsdA$a2V5",
            );
        assert!(env.load().is_err());
    }

    #[test]
    fn parse_extra_origins_normalizes_and_rejects() {
        let got = parse_extra_origins(" http://100.95.121.78:8080 , https://panel.example ")
            .expect("valid origins");
        assert_eq!(
            got,
            vec![
                "http://100.95.121.78:8080".to_owned(),
                "https://panel.example".to_owned()
            ]
        );
        assert_eq!(
            parse_extra_origins("").expect("empty"),
            Vec::<String>::new()
        );
        for bad in ["100.0.0.1:8080", "ftp://x", "http://x/path"] {
            assert!(
                parse_extra_origins(bad).is_err(),
                "{bad} was accepted as an origin"
            );
        }
    }

    #[test]
    fn load_accepts_extra_origins_and_optional_values() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "https://panel.example.com")
            .set(
                "GONUTS_LOCAL_PASSWORD_HASH",
                "pbkdf2-sha256$600000$c2FsdA$a2V5",
            )
            .set(
                "GONUTS_EXTRA_ORIGINS",
                "http://100.95.121.78:8080, https://panel.example.com:8443",
            )
            .set("GONUTS_ALLOWED_DISCORD_IDS", " 1, 2 ,,3 ")
            .set("GONUTS_PANEL_CACHE_BYTES", "1048576")
            .set(
                "GONUTS_OAUTH_AUTHORIZE_URL",
                "https://mock.example/authorize",
            )
            .set("GONUTS_DISCORD_API_BASE", "https://mock.example/api/")
            .set("GONUTS_TRUST_PROXY", "1")
            .set("GONUTS_COOKIE_SECURE", "0")
            .set("GONUTS_HIDE_LOCAL_LOGIN", "1")
            .set("GONUTS_REMOTE_STATE_URL", " postgres://state ");
        let cfg = env.load().expect("optional values");
        assert_eq!(
            cfg.extra_origins,
            vec![
                "http://100.95.121.78:8080".to_owned(),
                "https://panel.example.com:8443".to_owned()
            ]
        );
        assert_eq!(cfg.allowed_discord_ids.len(), 3);
        for id in ["1", "2", "3"] {
            assert!(cfg.allowed_discord_ids.contains(id));
        }
        assert_eq!(cfg.panel_cache_bytes, 1_048_576);
        assert_eq!(cfg.oauth_authorize_url, "https://mock.example/authorize");
        assert_eq!(cfg.discord_api_base, "https://mock.example/api/");
        assert!(cfg.trust_proxy);
        assert!(!cfg.cookie_secure);
        assert!(cfg.hide_local_login);
        assert_eq!(cfg.remote_state_url, "postgres://state");
    }

    #[test]
    fn cache_bytes_and_booleans_fall_back_on_bad_values() {
        let mut env = TestEnv::new();
        env.set("GONUTS_PUBLIC_BASE_URL", "https://panel.example.com")
            .set(
                "GONUTS_LOCAL_PASSWORD_HASH",
                "pbkdf2-sha256$600000$c2FsdA$a2V5",
            )
            .set("GONUTS_PANEL_CACHE_BYTES", "abc")
            .set("GONUTS_TRUST_PROXY", "yes")
            .set("GONUTS_COOKIE_SECURE", "  ");
        let cfg = env.load().expect("bad optional values");
        assert_eq!(cfg.panel_cache_bytes, DEFAULT_PANEL_CACHE_BYTES);
        // Go's ParseBool rejects "yes"; the fallback is false.
        assert!(!cfg.trust_proxy);
        // Blank reads as unset, so the https default applies.
        assert!(cfg.cookie_secure);

        env.set("GONUTS_PANEL_CACHE_BYTES", "-5")
            .set("GONUTS_TRUST_PROXY", "T");
        let cfg = env.load().expect("signed cache value");
        assert_eq!(cfg.panel_cache_bytes, DEFAULT_PANEL_CACHE_BYTES);
        assert!(cfg.trust_proxy);
    }

    #[test]
    fn an_existing_key_is_reused_and_its_length_is_validated() {
        let mut env = TestEnv::new();
        discord(&mut env);
        fs::write(env.dir().join("swarm.key"), [0u8; 31]).expect("short key");
        assert!(env.load().is_err(), "31-byte key accepted");

        let key: Vec<u8> = (0u8..32).collect();
        fs::write(env.dir().join("swarm.key"), &key).expect("key");
        let cfg = env.load().expect("32-byte key");
        assert_eq!(cfg.swarm_secret, key);
        assert_eq!(
            cfg.ranking_salt,
            crypto::ranking_salt(&key).expect("ranking salt")
        );
    }

    #[test]
    fn key_creation_is_exclusive() {
        let dir = TempDir::new();
        let path = dir.path().join("swarm.key");
        let file = create_private_file(&path).expect("first create");
        drop(file);
        assert!(
            create_private_file(&path).is_err(),
            "O_EXCL was not honoured"
        );
    }

    #[cfg(unix)]
    #[test]
    fn key_file_and_data_directory_are_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let mut env = TestEnv::new();
        let nested = env.dir().join("nested/data");
        env.set_data_dir(&nested);
        discord(&mut env);
        env.load().expect("nested data dir");
        let key_mode = fs::metadata(nested.join("swarm.key"))
            .expect("key")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(key_mode, 0o600);
        let dir_mode = fs::metadata(&nested).expect("dir").permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn loopback_helpers_match_go() {
        assert!(is_loopback_base_url("http://localhost:8080"));
        assert!(is_loopback_base_url("http://127.0.0.1:8080"));
        assert!(is_loopback_base_url("http://[::1]:8080"));
        assert!(is_loopback_base_url("https://LOCALHOST"));
        assert!(!is_loopback_base_url("http://192.168.1.20:8080"));
        assert!(!is_loopback_base_url("http://localhost.evil.example"));
        assert!(!is_loopback_base_url("localhost:8080"));
        assert!(!is_loopback_base_url("ftp://localhost"));

        assert!(is_loopback_addr("127.0.0.1:8080"));
        assert!(is_loopback_addr("localhost:8080"));
        assert!(is_loopback_addr("[::1]:8080"));
        assert!(!is_loopback_addr(":8080"));
        assert!(!is_loopback_addr("0.0.0.0:8080"));
        assert!(!is_loopback_addr("192.168.1.20:8080"));
        assert!(!is_loopback_addr("8080"));
    }

    #[test]
    fn origin_allowed_matches_go_cases() {
        assert!(origin_allowed(
            Some("https://panel.example.com"),
            None,
            "https://panel.example.com"
        ));
        assert!(!origin_allowed(
            Some("https://evil.example"),
            None,
            "https://panel.example.com"
        ));

        let cases: [(&str, &str, &str, bool); 8] = [
            (
                "https://PANEL.example.com",
                "",
                "https://panel.example.com",
                true,
            ),
            (
                "http://panel.example.com",
                "",
                "https://panel.example.com",
                false,
            ),
            (
                "",
                "https://panel.example.com/dashboard?x=1",
                "https://panel.example.com",
                true,
            ),
            (
                "",
                "https://evil.example/x",
                "https://panel.example.com",
                false,
            ),
            ("", "", "https://panel.example.com", false),
            ("null", "", "https://panel.example.com", false),
            (
                "https://panel.example.com@evil.example",
                "",
                "https://panel.example.com",
                false,
            ),
            (
                "https://panel.example.com:8443",
                "",
                "https://panel.example.com",
                false,
            ),
        ];
        for (origin, referer, base, want) in cases {
            let origin = (!origin.is_empty()).then_some(origin);
            let referer = (!referer.is_empty()).then_some(referer);
            assert_eq!(
                origin_allowed(origin, referer, base),
                want,
                "origin={origin:?} referer={referer:?} base={base}"
            );
        }
    }

    #[test]
    fn origin_allowed_any_accepts_allowlisted_origins_only() {
        let bases = vec![
            "http://192.168.2.8:8080".to_owned(),
            "http://100.95.121.78:8080".to_owned(),
        ];
        assert!(!origin_allowed(
            Some("http://100.95.121.78:8080"),
            None,
            &bases[0]
        ));
        assert!(origin_allowed_any(
            Some("http://100.95.121.78:8080"),
            None,
            &bases
        ));
        assert!(!origin_allowed_any(
            Some("http://100.95.121.78:8080"),
            None,
            &["http://192.168.2.8:8080".to_owned(), String::new()]
        ));
    }

    #[test]
    fn cookie_and_oauth_lifetimes_match_the_go_constants() {
        assert_eq!(SESSION_COOKIE_MAX_AGE_SECONDS, 2_592_000);
        assert_eq!(OAUTH_COOKIE_MAX_AGE_SECONDS, 600);
    }
}
