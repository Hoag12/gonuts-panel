# One-click pricing sync design

> Superseded by `2026-11-29-pricing-sync-scan-design.md`: instant source
> selection was replaced by a conservative 60-second scan and local PC-panel
> exposure was removed.

Date: 2026-11-28

## Goal

Add a dashboard button that copies pricing rules from the owned online account
with the highest reported 1-hour profit to every other owned online account.
The operation returns per-account results and never changes account identity,
credentials, panel links, item filters, slot limits, or offline clients.

## Confirmed requirements

- Source: highest non-null `telemetry.profit.h1` among the signed-in user's
  online installations. Ties use the lower installation ID for deterministic
  results.
- Targets: all other online installations owned by the same signed-in user.
- Offline installations are skipped and reported, not queued.
- Payload: pricing rules only, including manual prices. No general settings,
  item selections, account limits, credentials, or hive identity.
- Older clients without pricing-sync support are reported as unsupported.
- One dashboard action performs export and fan-out; the UI shows source,
  targets, applied counts, and failures.

## Approaches considered

1. **Reuse the panel relay with pricing-specific Fabric endpoints (chosen).**
   The panel already has authenticated request/response relay, timeouts,
   capability checks, and response-size handling. Adding two small Fabric web
   endpoints avoids a new command protocol and keeps the existing settings
   codec.
2. **Add WebSocket export/apply commands.** This duplicates command tracking
   and requires a new response frame capable of carrying the settings payload.
3. **Include pricing rules in routine telemetry.** This wastes bandwidth,
   exposes settings continuously, and makes stale payloads likely.

## Architecture and data flow

### Fabric client

- Extend `SettingsCode` with `exportPricing()` and `applyPricing(String)`.
- Use the existing versioned `DB1-` gzip/Base32 codec. The pricing payload has
  the same `{v,n,t}` shape as other settings codes and is limited to 32,000
  characters.
- Export and accept only the explicit pricing allowlist:
  - Numeric: `list.singles`, `list.singles_max`, `list.singles_min_each`,
    `list.singles_batch_profit`, `tier.spill_min_roi_pct`, every `reprice.*`
    setting, `rival.crowded_ceiling_cut_pct`, `underdog.undercut_pct`,
    `underdog.min_rival_margin_pct`, `orders.bid_min_margin_pct`,
    `orders.outbid_pct`, `orders.chase_min_margin_pct`, `orders.size_by_sale`,
    `orders.bid_min_value`, and `orders.bid_max_value`.
  - Text: `prices.own` only.
- Strictly validate version, field types, finite numbers, duplicate keys,
  trailing JSON, field allowlist, and payload size before changing live values.
  Unknown or non-pricing fields reject the whole payload.
- Apply on the Minecraft client thread through the normal `Tuning` setters so
  values are clamped and persisted by the existing path.
- Add web-panel data endpoint `pricingcode` returning `{ok,code}`.
- Add web-panel change endpoint `pricingcode` accepting `{code}` and returning
  `{ok,note,applied}`.
- Advertise `pricing_sync` in hosted-dashboard capabilities so the panel can
  reject unsupported clients before relay.

### Panel server

- Add `POST /dashboard/api/sync/pricing`, protected by the existing session,
  CSRF, and Origin checks.
- Rate-limit sync starts per user. Cap the operation at 20 targets and charge
  the command limiter for the source plus each dispatched target.
- Load only the caller's installations. Select the source from online clients
  with non-null 1-hour profit. Reject when no source, no eligible target, or the
  selected source lacks `pricing_sync`.
- Request the `pricingcode` data page from the source through
  `Hub.PanelRequest` using `{op:"data",name:"pricingcode"}`. Require a
  successful response and a valid nonempty code no larger than 32,000
  characters.
- For each other online owned client with `pricing_sync`, send the code through
  `Hub.PanelRequest` using
  `{op:"change",name:"pricingcode",form:{"code":code}}`.
- Return HTTP 200 with a structured result when the operation runs, including
  partial target failures. Return 400/404/409/429/502 for invalid requests,
  missing source/targets, unsupported source, throttling, and relay/export
  failures.
- Do not persist pricing payloads in panel state or logs.

### Dashboard

- Add a **Sync pricing** button beside Pause/Resume/Refresh.
- Disable it when fewer than two owned online clients have 1-hour profit data
  or when no eligible source exists.
- On click, immediately submit one request to the batch endpoint and render the
  selected source, target count, and per-target applied/failed/unsupported/offline
  states. There is no confirmation dialog.
- Preserve existing controls and layouts; no new page or wizard.

## Security and safety

- Every target is re-authorized as owned by the caller immediately before use.
- The source is selected server-side; clients cannot nominate foreign IDs.
- Pricing codes are opaque to the panel and never logged.
- Older clients fail closed through capability checks.
- Fabric validates the complete payload before applying any field.
- Offline clients and non-pricing settings are untouched.
- Existing settings-code import/export behavior remains unchanged.

## Testing

### Fabric

- Pricing export contains only allowlisted fields and `prices.own`.
- Pricing apply changes pricing fields but preserves slot limits, item lists,
  follows, webhook secrets, credentials, and unrelated toggles.
- Malformed, oversized, unknown-field, duplicate-key, non-finite, and
  non-pricing payloads are rejected without partial changes.
- Web endpoints return the expected JSON and run apply work on the client
  thread.
- Full Gradle build and test suite pass on JDK 25.

### Panel

- Source selection uses highest 1-hour profit with deterministic ties.
- Foreign, offline, missing-profit, unsupported, and empty-target cases are
  handled explicitly.
- Export and per-target relay responses map to correct result states.
- CSRF/Origin/session checks and rate limits cover the batch endpoint.
- Dashboard button state and per-target results are covered by web tests.
- Full `go test ./...`, `go vet ./...`, and `go build ./...` pass.

## Rollout and rollback

- Deploy the panel and updated Fabric jar together. Existing jars continue to
  work but are reported as unsupported by the new button.
- No panel state migration is required.
- Reverting the panel removes the button/endpoint. Reverting the Fabric jar
  removes the capability and endpoints; already-applied pricing values remain
  ordinary persisted tuning values and can be changed through existing
  settings screens.
