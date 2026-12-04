# GoNuts Panel Rust Migration Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the Go panel with a pure-Rust server that preserves every existing dashboard, mod, community, state, and deployment contract.

**Architecture:** A single Axum/Tokio binary in `rust/app`, organized by feature module, reads and writes the existing state formats and serves the unchanged web assets. The Go tree stays in place as reference and rollback until production verification.

**Tech Stack:** Rust stable (GNU toolchain locally), Axum, Tokio, Tower-HTTP, Serde, tokio-postgres, Reqwest/Rustls, PBKDF2-HMAC-SHA256, HMAC/SHA-256, base64, subtle.

**Spec:** `docs/superpowers/specs/2026-12-04-gonuts-panel-rust-migration-design.md`

## Global Constraints

- Rust edition 2024; pin the exact installed compiler in `rust/rust-toolchain.toml`.
- Preserve exact env names, routes, JSON field names, cookie names/flags, status codes, headers, frame types, defaults, limits, and state schema from `panel/`.
- Never log request bodies, cookies, credentials, pairing codes, passwords, or Discord secrets.
- Go source remains unchanged except new verification scripts.
- Do not deploy or push until the final cutover task is explicitly reached.
- All Rust code must pass `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`.
- The deployed binary must not depend on the Go process or local toolchains.

---

### Task 1: Baseline, toolchains, and recorded behavior harness

**Files:**
- Create: `rust/app/Cargo.toml`, `rust/app/src/main.rs`, `rust/rust-toolchain.toml`
- Create: `rust/scripts/run-original.sh`, `rust/scripts/test-rust.sh`
- Create: `rust/app-cases/inputs/*.jsonl`
- Modify: `.gitignore` only if new generated paths are not already ignored

**Interfaces:**
- Produces: buildable `rust/app` binary, repeatable Go test command, saved original-server command for HTTP recording.

- [x] Create `rust-migration` branch from `e76ea24`; leave `panel/` untouched.
- [x] Install Go 1.27.3, Rust stable GNU, MinGW, and Rust Anything under `.tools/`.
- [ ] Run the Go baseline: `cd panel && ../.tools/go/bin/go.exe test ./... -count=1`; record the exact pass count.
- [ ] Create the Rust workspace and an Axum `/healthz` binary returning `{"ok":true}`.
- [ ] Add scripts that run the Go panel with isolated `.local-panel-data-*` state and loopback dev auth.
- [ ] Add Rust Anything recording inputs covering health, redirects, security headers, static assets, local login, pair code/redeem/check, dashboard state, commands, rename/unlink, pricing sync, and community endpoints.
- [ ] Record the original server with `rust-anything app record . --http ... --fresh ...`; inspect every wildcard/order case.
- [ ] Run `rust-anything app replay .` against the Go original; it must pass 100%.
- [ ] Run `cd rust/app && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
- [ ] Commit: `chore: establish rust migration baseline`.

### Task 2: Configuration, crypto, and identifier compatibility

**Files:**
- Create: `rust/app/src/config.rs`, `crypto.rs`, `error.rs`
- Test: inline `#[cfg(test)]` plus fixtures under `rust/app/tests/fixtures/`
- Reference: `panel/internal/config/config.go`, `panel/internal/auth/auth.go`, `panel/internal/auth/password.go`

**Interfaces:**
- Produces: `Config::load(env)`, `pbkdf2_hash`, `verify_password_hash`, `hash_token`, `random_token`, `ranking_salt`, `swarm_credential`, `contributor_id`.

- [ ] Write failing tests for defaults (`:8080`, `./data`, `16 MiB` cache), URL validation, expiry constants, loopback guards, and auth-mode startup errors.
- [ ] Implement exact `GONUTS_*` parsing and validation, including `GONUTS_EXTRA_ORIGINS`, `GONUTS_HIDE_LOCAL_LOGIN`, `GONUTS_REMOTE_STATE_URL`, `GONUTS_COOKIE_SECURE`, and `GONUTS_ALLOW_UNAUTH_LAN`.
- [ ] Write failing tests for `pbkdf2-sha256$600000$...$...`, 16-byte salt, 32-byte key, strict base64, iteration bounds, fail-closed tampering, and minimum four-byte password.
- [ ] Implement PBKDF2 and constant-time verification with compatible crates.
- [ ] Write failing tests for 32-byte `swarm.key`, legacy seed `sha256("gonuts-swarm|base|localPassword|localPasswordHash")`, 0600 creation, and ranking salt HMAC domain separator.
- [ ] Implement key creation/read and RankingSalt base64url output.
- [ ] Write failing tests for session token, pairing code, credential hash, `gnc1_` community credential, and contributor ID shapes.
- [ ] Implement IDs and HMAC helpers.
- [ ] Run the task test suite and full Rust checks.
- [ ] Commit: `feat(rust): port config and crypto contracts`.

### Task 3: Durable state and PostgreSQL mirror

**Files:**
- Create: `rust/app/src/model.rs`, `store.rs`, `postgres.rs`
- Test: `rust/app/tests/store.rs`, `rust/app/tests/fixtures/state/*.json`
- Reference: `panel/internal/store/store.go`, `postgres.go`, all store tests

**Interfaces:**
- Produces: `Store::{open, open_with_sink, state, create_session, session, upsert_user, create_code, redeem_code, create_installation, ...}` matching every Go store method used by the server.

- [ ] Write fixtures for current state, legacy masked `accountId`, corrupt JSON, missing maps, and PostgreSQL-remote precedence.
- [ ] Write failing tests for session TTL, one-live-code, attempts, installation ownership, command transitions, pruning, monotonic `LastSeen`, and copy-on-read.
- [ ] Implement typed Serde models with exact names, omission, null behavior, and legacy migration.
- [ ] Write failing tests for corrupt-file refusal, temp-file naming, 0600 mode, fsync, rename, trailing newline, and save-failure dirty retry.
- [ ] Implement atomic persistence and deep-clone accessors.
- [ ] Write optional PostgreSQL tests gated by `TEST_DATABASE_URL`: table shape, restore precedence, mirror retry, corrupt remote refusal, close flush.
- [ ] Implement `tokio-postgres` mirror worker without adding SQLite or changing the table.
- [ ] Run all store tests plus full Rust checks.
- [ ] Commit: `feat(rust): port durable state and postgres mirror`.

### Task 4: Sessions, origin checks, limiter, local and Discord auth

**Files:**
- Create: `rust/app/src/auth.rs`, `oauth.rs`, `limiter.rs`
- Reference: `panel/internal/auth/*.go`, `panel/internal/web/auth.go`, `limiter.go`

**Interfaces:**
- Produces: session cookies, CSRF/origin decisions, token-bucket limiter, local auth, Discord authorize/callback, OAuth state storage.

- [ ] Write failing tests for `gonuts_session`/`gonuts_oauth` names, flags, expiry, clear behavior, CSRF header, constant-time comparison, and Origin/Referer fallback.
- [ ] Implement cookies and CSRF/redirect helpers.
- [ ] Write failing tests for token buckets, burst, atomic `allow_n`, 1024-key bound, idle eviction, trusted-proxy client IP.
- [ ] Implement the limiter.
- [ ] Write failing tests for local login 404/413/303, remember-me, wrong password, compatible hash, HideLocalLogin, and auth-disabled loopback guard.
- [ ] Implement local login and logout behavior, preserving 302 vs 303 distinctions.
- [ ] Write mock-Discord tests for PKCE S256, state/cookie binding, one-shot state, allowlist, 502/503 mapping, fixed log lines, and body secrecy.
- [ ] Implement Discord OAuth with Reqwest/Rustls.
- [ ] Run all auth tests plus full Rust checks.
- [ ] Commit: `feat(rust): port authentication and request guards`.

### Task 5: Telemetry, command, and WebSocket relay

**Files:**
- Create: `rust/app/src/protocol.rs`, `relay.rs`
- Test: `rust/app/tests/relay.rs`
- Reference: `panel/internal/relay/protocol.go`, `hub.go`, relay tests, `cmd/mockclient/main.go`

**Interfaces:**
- Produces: `parse_telemetry`, `validate_name/build/hive/caps`, `RelayHub::{new, serve_ws, send_command, panel_request, close_installation, updates, stop}`.

- [ ] Write failing parser tests for every telemetry field, clamps, 13 states, `accountId`, intervals, optional source, secret/path refusal, size, and unknown fields.
- [ ] Implement the parser and validators.
- [ ] Write an Axum WebSocket test harness with a real client.
- [ ] Write failing tests for credential auth, browser-origin 4403, hello-first/protocol 1, capability replacement, welcome fields, heartbeat close, replacement 4409, and stale online clearing.
- [ ] Implement connection registration, writer task, heartbeat sweep, presence, and shutdown.
- [ ] Write failing tests for telemetry immediate/coalesced/flush behavior and first-answer-wins panel requests.
- [ ] Implement telemetry coalescing and panel correlation.
- [ ] Write failing tests for command `accepted→delivered→received→completed|rejected`, 30s expiry, unknown on disconnect, immutable terminal states, and ownership.
- [ ] Implement commands and per-socket command tracking.
- [ ] Run all relay tests plus full Rust checks.
- [ ] Commit: `feat(rust): port websocket relay and protocol`.

### Task 6: Community Swarm and ranking

**Files:**
- Create: `rust/app/src/swarm.rs`, `ranking.rs`
- Reference: `panel/internal/swarm/hub.go`, `panel/internal/web/swarm.go`, `swarmrank.go`, tests

**Interfaces:**
- Produces: credential validation, enroll/accounts/me/observations/market/history/unenroll, `compute_swarm`.

- [ ] Write failing tests for credential HMAC, stateless restart survival, capabilities schema, consent, account validation, quotas, TTLs, idempotency, sale validation, market batch limits, and history sorting.
- [ ] Implement the Swarm hub and endpoints' core behavior.
- [ ] Write failing tests for ranking account identity preference, masking fallback, stale/offline exclusion, aggregation, margin, competition ranks, scores, and scoped output.
- [ ] Implement ranking.
- [ ] Run Swarm/ranking tests plus full Rust checks.
- [ ] Commit: `feat(rust): port swarm community and ranking`.

### Task 7: Pricing scan and sync orchestration

**Files:**
- Create: `rust/app/src/pricing.rs`
- Reference: `panel/internal/web/pricing_scan.go`, `pricing_sync.go`, tests

**Interfaces:**
- Produces: pure evaluator and pricing-sync operation manager matching existing operation JSON.

- [ ] Write failing evaluator tests for 13 samples, duration/span/freshness, booked-only source, 60% non-negative, median3 growth, 80% single-interval cap, ties, negatives, overflow, and boundary values.
- [ ] Implement the evaluator.
- [ ] Write failing manager tests for scanning/applying/completed/failed, 20 targets, owner scoping, command budget charging, revalidation at apply, per-target statuses, TTL, and capability requirements.
- [ ] Implement the manager and relay export/apply flow.
- [ ] Run pricing tests plus full Rust checks.
- [ ] Commit: `feat(rust): port pricing scan and sync`.

### Task 8: HTTP router, dashboard API, SSE, and static assets

**Files:**
- Create: `rust/app/src/web/mod.rs`, `api.rs`, `sse.rs`, `assets.rs`
- Embed: `rust/app/web/` copies of the unchanged assets
- Reference: `panel/internal/web/server.go`, `api.go`, `sse.go`, `web/web.go`

**Interfaces:**
- Produces: Axum router with the exact route table, middleware, dashboard state JSON, manifests, login shells, SSE stream.

- [ ] Write failing tests for all routes, `/healthz`, redirects, security headers, CSP, canonical-host aliases/exemptions, methods, 401/403/404/409 mappings, and JSON error shapes.
- [ ] Implement the router and middleware.
- [ ] Write failing tests for dashboard state shape, CSRF injection, hives, lastCommand, ownership, no credential hash, and telemetry null/omit behavior.
- [ ] Implement dashboard state and pairing/command/rename/unlink endpoints.
- [ ] Write failing tests for SSE auth, five-tab limit, immediate update, notifications, keepalive, and shutdown cancellation.
- [ ] Implement SSE.
- [ ] Write failing tests for embedded asset MIME, traversal refusal, cache headers, JS version hash, and shell placeholders.
- [ ] Copy assets byte-for-byte and implement embedding.
- [ ] Run web tests plus full Rust checks.
- [ ] Commit: `feat(rust): port dashboard http surface`.

### Task 9: Panel proxy and mod-page rewriting

**Files:**
- Create: `rust/app/src/panel_proxy.rs`, `rewrite.rs`
- Reference: `panel/internal/web/panel.go`, `panel/internal/panel/rewrite.go`, tests

**Interfaces:**
- Produces: cached raw page, per-session CSRF rewrite, GET/POST relay, asset cache, error mapping.

- [ ] Write failing rewrite tests for every replacement, head/body injection, CSP, account default, image fallback, pacing, and support notice.
- [ ] Implement rewriting.
- [ ] Write failing proxy tests for page cache, build key, raw-vs-CSRF, prefetch, offline cache/SVG, live PNG bypass, content-type allowlist, status clamping, POST CSRF/header/origin, act kind, and relay error mapping.
- [ ] Implement proxy and cache.
- [ ] Run proxy tests plus full Rust checks.
- [ ] Commit: `feat(rust): port panel proxy and rewrite`.

### Task 10: Application assembly, Docker, and release packaging

**Files:**
- Create: `rust/app/src/app.rs`, `main.rs`
- Modify: `panel/Dockerfile` only at final cutover, not during parity
- Create: `rust/Dockerfile`, `rust/scripts/build-release-rust.sh`
- Reference: `panel/cmd/gonuts-panel/main.go`, `panel/Dockerfile`, `scripts/build-release.sh`

**Interfaces:**
- Produces: final binary with graceful shutdown, signal handling, store/hub wiring, `-hash-password`, Docker image.

- [ ] Write failing startup tests for config errors, malformed hash, PostgreSQL failure, auth mode requirements, and shutdown order.
- [ ] Implement startup/shutdown.
- [ ] Add a Rust Dockerfile with uid 1000, `/data`, port 10000, ca-certificates, and embedded assets.
- [ ] Add Linux amd64/arm64 release build checks; verify `/healthz` from the built image where a container runtime is available.
- [ ] Run full Rust checks and baseline HTTP replay.
- [ ] Commit: `feat(rust): assemble deployable panel binary`.

### Task 11: Full parity, live shadow, browser smoke, and cutover

**Files:**
- Create: `rust/cutover.sh`
- Create: `rust/parity-report.md`
- Modify: `render.yaml` and deployment Dockerfile only after parity approval

- [ ] Re-record HTTP cases on the current Go commit and replay against Rust; all must match or have user-approved normalizers.
- [ ] Run WebSocket, SSE, state-store, auth, Swarm, pricing, and panel protocol suites.
- [ ] Run the Rust binary against a copy of representative production state; verify sign-in, installations, sessions, credentials, and ranking salt.
- [ ] Run `rust-anything app shadow` with the Rust build behind the Go original on isolated state; fix every mismatch.
- [ ] Browser-test local login, dashboard, SSE refresh, command dispatch, panel page, pricing sync, and Swarm.
- [ ] Prepare the production Dockerfile and Render config; verify Linux build.
- [ ] Write `rust/cutover.sh` with backup, deploy, health, smoke, and rollback steps.
- [ ] Ask the user to approve deployment/push. Do not deploy before explicit approval.
- [ ] After production verification, remove or archive Go only with explicit approval.
