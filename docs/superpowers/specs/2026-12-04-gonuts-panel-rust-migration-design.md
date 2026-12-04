# GoNuts Panel Rust Migration Design

**Status:** accepted 2026-12-04

**Goal:** Replace the self-hosted Go panel server with a pure-Rust server that is behaviorally compatible with the existing browser dashboard, mod WebSocket clients, community APIs, state files, and deployment.

**Source of truth:** `panel/` at commit `e76ea24` on `rust-migration`, branched from `main` / `origin/main`.

## Decisions

1. **Pure-Rust cutover.** The deployed server is one Rust binary. The Go server is not deployed in front of or beside it, and both processes never own the same live state directory.
2. **Strict observable parity.** Preserve routes, methods, status codes, response headers, cookies, JSON field names and null/omit behavior, SSE event names, WebSocket frames, command state transitions, limits, environment variables, file formats, and credential formats. Dynamic values such as timestamps, random IDs, and session tokens are normalized only in recorded test cases.
3. **Existing UI retained.** HTML, CSS, JavaScript, fonts, icons, and manifest remain byte-for-byte where possible. The Rust server embeds and serves them.
4. **State compatibility.** The Rust binary reads and writes the existing `state.json` schema and `swarm.key`, including legacy migration, 0600 permissions, atomic replacement, pruning, and PostgreSQL mirror format. Existing sessions, installations, credentials, and rankings survive cutover.
5. **Go retained until production verification.** The Go tree remains in place as reference and rollback. It is removed only after the Rust deployment is verified.
6. **Mocks for external services.** Discord OAuth is verified against a local mock. PostgreSQL support is tested against the existing sink tests plus a disposable `TEST_DATABASE_URL` when supplied. Production credentials are never used locally.
7. **Local toolchains.** Go 1.27.3 and a pinned stable Rust GNU toolchain are installed under the repository's ignored `.tools/` directory. No global toolchain replacement is required.
8. **No production split-brain.** Rust Anything's front-door fallback may be used locally for investigation, but it is not deployed with Go. Black-box HTTP recording, Rust tests, and protocol tests prove parity before the single cutover.

## Runtime and stack

- Rust stable, edition 2024, pinned in `rust/rust-toolchain.toml`.
- Axum, Tokio, Tower/Tower-HTTP, Serde/Serde JSON.
- Tokio Tungstenite or Axum WebSocket for the client relay.
- Reqwest with Rustls for Discord OAuth.
- tokio-postgres for the existing PostgreSQL state mirror.
- PBKDF2-HMAC-SHA256, SHA-256, HMAC-SHA256, base64, subtle constant-time comparison, and OS randomness.
- One `rust/app` binary with focused modules. No WASM frontend.
- Docker multi-stage build producing the same runtime shape: non-root UID 1000, `/data` volume, port 10000, `/healthz`.

## Module map

| Module | Responsibility |
|---|---|
| `config` | `GONUTS_*` parsing, URL/loopback guards, local auth rules, key generation and legacy seed |
| `crypto` | token/hash helpers, PBKDF2 compatibility, HMAC credentials, stable account IDs |
| `model` | state, telemetry, command, installation, Swarm payload and interval types |
| `store` | in-memory synchronized state, deep copies, atomic JSON durability, pruning |
| `postgres` | PostgreSQL snapshot mirror with existing table and bytes |
| `auth` | sessions, CSRF, local login, Discord OAuth/PKCE, cookies, rate limits |
| `protocol` | telemetry parsing/clamping, validators, relay frame and welcome types |
| `relay` | WebSocket lifecycle, presence, heartbeat, commands, panel request correlation |
| `swarm` | community credential hub, observations, market/history answers, quotas |
| `ranking` | daily booked-profit hive ranking |
| `pricing` | one-minute scan evaluation and sync operation state machine |
| `web` | Axum router, security headers, canonical host, static assets, dashboard API |
| `panel_proxy` | cached mod page relay, per-session CSRF rewrite, assets, POST actions |
| `sse` | per-user dashboard update streams and keepalive |
| `app` | startup, shutdown, persisted-state wiring, signal handling |

## Concurrency model

- A single `Store` owns durable state. All mutations and snapshot saves are serialized. Reads return owned copies.
- Relay connection state is owned by a relay hub; each socket has one writer task and bounded send queue.
- Pending panel requests and commands are removed before delivery so the first answer wins.
- A replaced socket must not clear the new socket's online flag, but must flush its own telemetry and fail its own pending work.
- SSE subscribers observe notifications without mutating state. The browser retains its 15-second polling behavior.
- Swarm and pricing operations have separate bounded state and do not hold the store lock across awaits.

## Port order

1. Foundation: config, crypto, model types, validators, pacing constants.
2. State: store, atomic persistence, PostgreSQL mirror, legacy data fixtures.
3. Auth: sessions, CSRF/origin checks, local login, Discord OAuth/PKCE, cookies, limiter.
4. Protocol and relay: telemetry parser, command state machine, WebSocket hub, panel requests.
5. Swarm and pricing: credential hub, ranking, scan evaluator, sync orchestration.
6. Web: router, security middleware, dashboard state API, SSE, static assets.
7. Panel proxy: cache, page rewrite, GET/POST forwarding, timeout/error mapping.
8. Assembly and packaging: binary, startup/shutdown, Dockerfile, release scripts.
9. Parity and cutover: replay, live shadow, browser test, data backup, deployment and rollback.

## Verification gates

A wave is not complete unless all of the following pass for it:

- Rust unit/integration tests covering the same contract as the corresponding Go tests.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- Recorded HTTP replay matches the Go server after approved normalizers.
- Protocol tests prove WebSocket handshake, telemetry coalescing, commands, panel requests, replacement, and shutdown.
- State fixtures prove byte-stable write format, atomic failure behavior, legacy migration, and PostgreSQL restore precedence.
- Security checks prove CSRF, origin, cookies, headers, limits, and sensitive-data rejection.
- Browser smoke test proves login, dashboard render, SSE refresh, command dispatch, panel page, and pricing-sync UI.

The final cutover additionally requires:

- Backup of the production `data/` directory.
- Verified Linux image build for the target architecture.
- `/healthz`, sign-in, existing session, mod reconnect, command, panel, Swarm, and pricing-sync smoke checks.
- A documented rollback to the current Go commit and data backup.

## Non-goals

- No UI redesign or dashboard feature changes.
- No protocol version bump for the mod.
- No database migration beyond the existing PostgreSQL snapshot mirror.
- No production deployment until the user approves the verified build.
