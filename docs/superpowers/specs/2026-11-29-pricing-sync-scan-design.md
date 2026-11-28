# One-minute pricing scan design revision

Date: 2026-11-29

## Goal

Replace the instant highest-profit picker with a conservative 60-second scan.
The hosted web panel remains the only user-facing control. The Fabric client
acts as an invisible relay and exposes no local PC-panel pricing-sync action.

## Confirmed requirements

- One web-panel click starts the scan; no confirmation or in-game action.
- Scan for 60 seconds and sample every 5 seconds.
- Consider only the signed-in user's installations that support both
  `pricing_sync` and the newer `pricing_scan` protocol capability.
- Require fresh telemetry, continuous online presence, booked profit data, and
  at least eight valid samples before an account can win.
- Measure profit growth during the scan, not the highest absolute 1-hour profit.
- Reject spike-driven or unsupported gains; abort without applying when no
  account qualifies.
- Apply the winner's pricing rules to every other eligible online owned account.
- Keep all implementation, tests, temporary files, and artifacts on `E:`.

## Noise-resistant winner rules

For each candidate, collect 13 samples (immediate plus 12 five-second ticks).
A candidate is eligible only when:

- It remains online and keeps both `pricing_sync` and `pricing_scan` for every sample.
- Every sample has telemetry no older than 30 seconds.
- Every sample has numeric `profit.h1` and `profit.source == "booked"`.
- At least eight valid samples span at least 50 seconds.
- Final profit minus initial profit is positive.
- At least 60% of sample-to-sample changes are non-negative.
- The median of the final three samples exceeds the median of the first three.
- No single positive interval contributes more than 80% of the net gain.

The eligible candidate with the largest net gain wins. Ties use the lower
installation ID. If no candidate passes, the operation fails before export or
apply and explains why.

## Hosted-only transport

Remove `pricingcode` from `WebPages.data` and `WebPages.change`, so the local PC
web panel cannot invoke pricing sync. Add hosted relay operations:

- `pricing_export`: returns `{ok:true,code}` using `SettingsCode.exportPricing()`.
- `pricing_apply`: accepts a top-level `code` string, runs on the Minecraft
  client thread, validates/applies through `SettingsCode.applyPricing()`, and
  returns `{ok,applied,note}`.

The existing `pricing_sync` capability and the newer `pricing_scan` capability
are both required. Every authenticated hello replaces the stored capability
list, so updating or downgrading the mod takes effect on reconnect without
re-pairing. The mod still needs an updated jar, but the user performs no PC-panel
or in-game action.

## Asynchronous panel operation

- `POST /dashboard/api/sync/pricing` requires session, CSRF, and Origin, then
  returns HTTP 202 with an operation ID.
- `GET /dashboard/api/sync/pricing/{id}` requires the same owner and returns
  `scanning`, `applying`, `completed`, or `failed` status with elapsed time,
  sample count, scan evidence, source, and per-target results.
- Only one active operation per owner is allowed. Operations expire from memory
  five minutes after completion.
- The candidate set is fixed at scan start. Targets are revalidated after the
  scan; offline/unsupported accounts are reported and skipped.
- The 20-target cap and per-user command budget are enforced immediately before
  export/fan-out.
- Pricing payloads remain in memory and are never persisted or logged.

## Dashboard behavior

- Replace instant source selection with a capability/presence eligibility check.
- On click, start one operation and poll its status once per second.
- Show a 60-second countdown and sample progress while scanning.
- Show applying/completed/failed states, scan delta, and per-target outcomes.
- Disable duplicate starts while an operation is active.

## Testing

### Panel

- Pure evaluator tests for sustained growth, spikes, stale samples, estimated
  profit, insufficient samples, negative/flat results, and deterministic ties.
- Async operation tests with shortened test durations for 202 start, polling,
  ownership, duplicate prevention, no relay before scan completion, delayed
  fan-out, failure without apply, and target result mapping.
- Existing CSRF/Origin/rate-limit/cap tests remain green.

### Fabric

- `pricing_export` and `pricing_apply` work through `DashboardPanel`.
- `pricing_apply` executes on the game thread and rejects malformed codes.
- Local `WebPages.data/change("pricingcode")` return null.
- Existing strict pricing-codec tests remain green.

### End-to-end

- Run three mock clients with controlled profit updates for at least one full
  60-second scan.
- Verify the sustained gainer wins, a spike account is rejected, no apply occurs
  before 60 seconds, and only eligible online targets receive the payload.
- Run the dashboard behavior harness against the asynchronous API.
- Run full panel tests/vet/build and the compatible Fabric suite, then inspect
  the built jar. Windows-only pre-existing exclusions remain documented.

## Rollout and rollback

Deploy panel and mod together. Older mods lack `pricing_scan` and are skipped.
Reverting either side disables sync; already-applied pricing values remain
ordinary persisted tuning values. No state migration is required.
