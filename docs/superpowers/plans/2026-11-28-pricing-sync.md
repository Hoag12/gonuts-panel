# One-click Pricing Sync Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Copy pricing rules from the owned online account with the highest 1-hour profit to every other owned online account with one dashboard action.

**Architecture:** Reuse the existing authenticated panel relay. Fabric exposes pricing-only export/apply through its existing `data`/`change` panel operations; the panel selects the source, fans out the payload, and returns per-account results.

**Tech Stack:** Java 25, Fabric 26.2, Jackson, JUnit 5, Go 1.27, embedded HTML/CSS/JavaScript.

**Spec:** `docs/superpowers/specs/2026-11-28-pricing-sync-design.md`

## Global Constraints

- Source is the highest non-null `telemetry.profit.h1`; ties use lower installation ID.
- Targets are all other online installations owned by the signed-in user.
- Offline accounts are skipped and reported, never queued.
- Only the pricing allowlist and `prices.own` may cross the wire.
- No credentials, panel links, account identity, hive identity, item filters, slot limits, or general toggles may change.
- Pricing codes are limited to 32,000 characters and are never persisted or logged by the panel.
- A sync dispatch is capped at 20 targets.
- Existing full settings import/export behavior must remain unchanged.
- Panel mutations require session, CSRF, and allowed Origin.
- Fabric changes run on the Minecraft client thread and use existing `Tuning` setters.
- Do not deploy, re-pair clients, or alter live data during implementation.

---

### Task 1: Add a strict pricing-only settings codec

**Files:**
- Modify: `E:\gonut\mod-src\trader-fabric\src\main\java\dev\doughbay\fabric\SettingsCode.java`
- Test: `E:\gonut\mod-src\trader-fabric\src\test\java\dev\doughbay\fabric\SettingsCodeTest.java`

**Interfaces:**
- Produces: `public static String exportPricing()`
- Produces: `public static SettingsCode.Result applyPricing(String code)`
- Consumes: existing `Tuning.SETTINGS`, `Tuning.LISTS`, `Tuning.get`, `Tuning.set`, `Tuning.text`, `Tuning.setText`, `SettingsCode.encode`, `base32Decode`, and `gunzip`.

- [ ] **Step 1: Write failing tests for pricing scope and strict rejection**

Add these tests to `SettingsCodeTest`:

```java
@Test
void pricingCodeCopiesOnlyPricingRulesAndManualPrices() throws Exception {
    double[] before = {
        Tuning.get("reprice.small_step_pct"), Tuning.get("orders.outbid_pct"),
        Tuning.get("slots.max"), Tuning.get("orders.bid_stacks"),
        Tuning.get("follow.enabled"), Tuning.get("underdog.enabled")
    };
    String oldPrices = Tuning.text("prices.own");
    String oldItems = Tuning.text("items.allow");
    try {
        Tuning.set("reprice.small_step_pct", 17);
        Tuning.set("orders.outbid_pct", 2.5);
        Tuning.setText("prices.own", "diamond 80 120");
        String code = SettingsCode.exportPricing();
        assertTrue(code.startsWith("DB1-"));

        Tuning.set("reprice.small_step_pct", 3);
        Tuning.set("orders.outbid_pct", 1);
        Tuning.set("slots.max", 18);
        Tuning.set("orders.bid_stacks", 4);
        Tuning.set("follow.enabled", 0);
        Tuning.set("underdog.enabled", 0);
        Tuning.setText("prices.own", "");
        Tuning.setText("items.allow", "emerald");

        SettingsCode.Result result = SettingsCode.applyPricing(code);
        assertTrue(result.ok());
        assertEquals(17, Tuning.get("reprice.small_step_pct"));
        assertEquals(2.5, Tuning.get("orders.outbid_pct"));
        assertEquals("diamond 80 120", Tuning.text("prices.own"));
        assertEquals(18, Tuning.get("slots.max"));
        assertEquals(4, Tuning.get("orders.bid_stacks"));
        assertEquals(0, Tuning.get("follow.enabled"));
        assertEquals(0, Tuning.get("underdog.enabled"));
        assertEquals("emerald", Tuning.text("items.allow"));
    } finally {
        Tuning.set("reprice.small_step_pct", before[0]);
        Tuning.set("orders.outbid_pct", before[1]);
        Tuning.set("slots.max", before[2]);
        Tuning.set("orders.bid_stacks", before[3]);
        Tuning.set("follow.enabled", before[4]);
        Tuning.set("underdog.enabled", before[5]);
        Tuning.setText("prices.own", oldPrices);
        Tuning.setText("items.allow", oldItems);
    }
}

@Test
void pricingCodeRejectsNonPricingAndMalformedPayloadsWithoutPartialChanges() throws Exception {
    double before = Tuning.get("reprice.small_step_pct");
    try {
        Tuning.set("reprice.small_step_pct", 7);
        String mixed = SettingsCode.encode(
            "{\"v\":1,\"n\":{\"reprice.small_step_pct\":19,\"follow.enabled\":1}}"
                .getBytes(StandardCharsets.UTF_8));
        assertFalse(SettingsCode.applyPricing(mixed).ok());
        assertEquals(7, Tuning.get("reprice.small_step_pct"));
        assertFalse(SettingsCode.applyPricing("DB1-NOT-A-CODE").ok());
        assertFalse(SettingsCode.applyPricing("").ok());
    } finally {
        Tuning.set("reprice.small_step_pct", before);
    }
}
```

- [ ] **Step 2: Run the tests and verify they fail for missing methods**

Run: `./gradlew :trader-fabric:test --tests dev.doughbay.fabric.SettingsCodeTest`
Expected: compilation fails because `exportPricing` and `applyPricing` do not exist.

- [ ] **Step 3: Implement the allowlist, exporter, validator, and applier**

Add an explicit allowlist near `PER_ACCOUNT` in `SettingsCode.java`:

```java
static final Set<String> PRICING_KEYS = Set.of(
    "list.singles", "list.singles_max", "list.singles_min_each",
    "list.singles_batch_profit", "tier.spill_min_roi_pct",
    "reprice.small_after_min", "reprice.mid_after_min", "reprice.large_after_min",
    "reprice.small_step_pct", "reprice.mid_step_pct", "reprice.large_step_pct",
    "reprice.minimum_roi_pct", "reprice.stop_loss_min", "reprice.below_cost_min",
    "reprice.below_cost_floor_pct", "reprice.to_market", "reprice.retry_min",
    "rival.crowded_ceiling_cut_pct", "underdog.undercut_pct",
    "underdog.min_rival_margin_pct", "orders.bid_min_margin_pct",
    "orders.outbid_pct", "orders.chase_min_margin_pct", "orders.size_by_sale",
    "orders.bid_min_value", "orders.bid_max_value"
);
static final Set<String> PRICING_TEXTS = Set.of("prices.own");
```

Add `exportPricing()` using the existing codec and only those keys. Add
`applyPricing(String)` that decodes with strict duplicate detection and
`FAIL_ON_TRAILING_TOKENS`, requires `{v,n,t}` with version 1, rejects every
unknown/non-pricing field, checks finite numbers and a 16,000-character
`prices.own` value, and only then applies through `Tuning.set`/`setText`.
Return `Result.failed(...)` for any validation error before the first mutation.

- [ ] **Step 4: Run the codec tests**

Run: `./gradlew :trader-fabric:test --tests dev.doughbay.fabric.SettingsCodeTest`
Expected: all tests pass, including existing full-code tests.

- [ ] **Step 5: Commit**

```bash
git add trader-fabric/src/main/java/dev/doughbay/fabric/SettingsCode.java \
  trader-fabric/src/test/java/dev/doughbay/fabric/SettingsCodeTest.java
git commit -m "Add strict pricing-only settings sync codec"
```

---

### Task 2: Expose pricing sync through the Fabric panel relay

**Files:**
- Modify: `E:\gonut\mod-src\trader-fabric\src\main\java\dev\doughbay\fabric\hosted\DashboardProtocol.java`
- Modify: `E:\gonut\mod-src\trader-fabric\src\main\java\dev\doughbay\fabric\WebPages.java`
- Test: `E:\gonut\mod-src\trader-fabric\src\test\java\dev\doughbay\fabric\WebPagesTest.java`
- Test: `E:\gonut\mod-src\trader-fabric\src\test\java\dev\doughbay\fabric\hosted\DashboardPanelTest.java`

**Interfaces:**
- Produces: capability string `pricing_sync` in `DashboardProtocol.CAPABILITIES`.
- Produces: `WebPages.data("pricingcode", query)` returning `{ok:true,code}`.
- Produces: `WebPages.change("pricingcode", form)` returning `{ok,note,applied}`.
- Consumes: Task 1 `SettingsCode.exportPricing()` and `SettingsCode.applyPricing(String)`.

- [ ] **Step 1: Write failing endpoint and capability tests**

Add a `WebPagesTest` case that calls `WebPages.data("pricingcode", Map.of())`,
parses the JSON, applies it with `WebPages.change("pricingcode", Map.of("code", code))`,
and asserts `ok`, `applied`, and a changed pricing value. Add a
`DashboardPanelTest` case that sends `{op:"data",name:"pricingcode"}` and
`{op:"change",name:"pricingcode",form:{code:...}}` through the real relay and
asserts JSON panel results. Add an assertion that
`DashboardProtocol.CAPABILITIES.contains("pricing_sync")`.

- [ ] **Step 2: Run tests and verify failure**

Run: `./gradlew :trader-fabric:test --tests dev.doughbay.fabric.WebPagesTest --tests dev.doughbay.fabric.hosted.DashboardPanelTest`
Expected: data returns null/404, change is unsupported, and the capability assertion fails.

- [ ] **Step 3: Implement the endpoints and capability**

Add `"pricing_sync"` to `DashboardProtocol.CAPABILITIES`. In `WebPages.data`,
add:

```java
case "pricingcode" -> answer(true, "").put("code", SettingsCode.exportPricing()).toString();
```

In `WebPages.change`, add:

```java
case "pricingcode" -> onClient(() -> importPricingCode(form.get("code"))),
```

Implement `importPricingCode` beside `importCode`:

```java
static String importPricingCode(String code) {
    SettingsCode.Result r = SettingsCode.applyPricing(code == null ? "" : code.strip());
    if (!r.ok()) return answer(false, "Pricing rules were not applied: " + r.error() + ".").toString();
    return answer(true, r.applied() + " pricing rule(s) applied; all other settings preserved")
        .put("applied", r.applied()).toString();
}
```

The existing `DashboardPanel` `data`/`change` operations already dispatch to
`WebPages`; no protocol operation change is needed.

- [ ] **Step 4: Run Fabric tests**

Run: `./gradlew :trader-fabric:test`
Expected: all Fabric tests pass.

- [ ] **Step 5: Commit**

```bash
git add trader-fabric/src/main/java/dev/doughbay/fabric/WebPages.java \
  trader-fabric/src/main/java/dev/doughbay/fabric/hosted/DashboardProtocol.java \
  trader-fabric/src/test/java/dev/doughbay/fabric/WebPagesTest.java \
  trader-fabric/src/test/java/dev/doughbay/fabric/hosted/DashboardPanelTest.java
git commit -m "Expose pricing sync through hosted panel relay"
```

---

### Task 3: Add the authenticated panel pricing-sync endpoint

**Files:**
- Create: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\internal\web\pricing_sync.go`
- Create: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\internal\web\pricing_sync_test.go`
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\internal\web\server.go:174-180`
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\internal\web\api.go:153-198`

**Interfaces:**
- Produces: `POST /dashboard/api/sync/pricing`.
- Produces: state payload field `installations[].capabilities`.
- Consumes: `Server.requireMutation`, `Store.InstallationsFor`, `Hub.Online`, `Hub.PanelRequest`, `relay.PanelResult`, and `CommandLimiter`.
- Result shape: `{source:{id,name,profit1h},targets:[{id,name,status,reason?,applied?}]}`.

- [ ] **Step 1: Write failing server tests**

Create `pricing_sync_test.go` with a fake relay that records panel frames and
returns scripted `PanelResult` values. Cover:

1. Three owned online clients with 1h profits 10, 30, and 20 select ID 2 as source.
2. Equal profits select the lower installation ID.
3. The source receives `{op:"data",name:"pricingcode"}` exactly once.
4. Each other supported online owner receives `{op:"change",name:"pricingcode",form:{code:...}}`.
5. Offline and unsupported accounts appear as `offline`/`unsupported` and receive no relay call.
6. A foreign owner's installation is neither source nor target.
7. Missing profit, missing source capability, no targets, invalid export, and target failure map to the specified statuses.
8. Missing session, bad CSRF, and bad Origin are rejected.
9. More than 20 targets is rejected before any relay call.

Use the existing authenticated test fixture patterns in `web_test.go`.

- [ ] **Step 2: Run tests and verify failure**

Run: `go test ./internal/web -run PricingSync -count=1`
Expected: route 404 and helper symbols missing.

- [ ] **Step 3: Implement selection, export, fan-out, and response mapping**

Create `pricing_sync.go`. Core selection logic:

```go
func pricingSyncSource(installs []*store.Installation, online func(int64) bool) (*store.Installation, []*store.Installation) {
    var source *store.Installation
    for _, inst := range installs {
        if inst == nil || !online(inst.ID) || inst.Telemetry == nil || inst.Telemetry.Profit == nil || inst.Telemetry.Profit.H1 == nil {
            continue
        }
        if source == nil || *inst.Telemetry.Profit.H1 > *source.Telemetry.Profit.H1 ||
            (*inst.Telemetry.Profit.H1 == *source.Telemetry.Profit.H1 && inst.ID < source.ID) {
            source = inst
        }
    }
    if source == nil { return nil, nil }
    targets := make([]*store.Installation, 0, len(installs))
    for _, inst := range installs {
        if inst != nil && inst.ID != source.ID { targets = append(targets, inst) }
    }
    return source, targets
}
```

The handler must call `requireMutation`, enforce the 20-target cap, consume
`CommandLimiter` budget for the source plus each supported online target before
relay, and reject unsupported source capability. Export uses
`{op:"data",name:"pricingcode"}`; validate HTTP 200, JSON `ok`, `DB1-` prefix,
and length <= 32,000. Apply uses
`{op:"change",name:"pricingcode",form:map[string]any{"code":code}}`.
Run target relay calls concurrently with one goroutine per target and a
30-second context. Store each result by index to avoid data races.

Add the route in `server.go`:

```go
mux.HandleFunc("POST /dashboard/api/sync/pricing", s.apiPricingSync)
```

Add capabilities to the state view without exposing credential hashes:

```go
"capabilities": append([]string(nil), inst.Capabilities...),
```

- [ ] **Step 4: Run panel web tests**

Run: `go test ./internal/web -count=1`
Expected: all web tests pass.

- [ ] **Step 5: Commit**

```bash
git add panel/internal/web/pricing_sync.go panel/internal/web/pricing_sync_test.go \
  panel/internal/web/server.go panel/internal/web/api.go
git commit -m "Add one-click pricing sync endpoint"
```

---

### Task 4: Add dashboard button and per-account results

**Files:**
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\web\dashboard.html:63-68`
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\web\assets\dashboard.js:223-307`
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\web\assets\dashboard.css:114-154`
- Test: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\internal\web\web_test.go`
- Test: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\web\web_test.go`

**Interfaces:**
- Consumes: `POST /dashboard/api/sync/pricing` and `installations[].capabilities`.
- Produces: DOM IDs `hiveSyncPricing` and `hiveSyncResults`.

- [ ] **Step 1: Write failing structural and state tests**

Extend `web_test.go` to assert the embedded dashboard contains
`id="hiveSyncPricing"` and `id="hiveSyncResults"`. Extend the API state test to
assert a paired installation's `pricing_sync` capability is present and its
credential hash remains absent.

- [ ] **Step 2: Run tests and verify failure**

Run: `go test ./internal/web ./web -count=1`
Expected: new nodes/capability assertions fail.

- [ ] **Step 3: Implement the UI**

Add the button and result container:

```html
<button class="btn gold" id="hiveSyncPricing">Sync pricing</button>
<div class="sync-results" id="hiveSyncResults" hidden></div>
```

In `dashboard.js`, add a pure selector mirroring the server rule:

```javascript
function pricingSource(installs) {
  return installs
    .filter(i => i.online && i.telemetry?.profit?.h1 != null)
    .sort((a, b) => b.telemetry.profit.h1 - a.telemetry.profit.h1 || a.id - b.id)[0] || null;
}
```

In `renderHive`, disable the button unless the selected source supports
`pricing_sync` and at least one other owned online client exists. Wire the
button to `syncPricing()` and submit immediately on one click, without a
confirmation dialog:

```javascript
$('hiveSyncPricing').onclick = syncPricing;
```

Implement `syncPricing()` to POST to the batch endpoint immediately, disable the
button while running, and render the selected source plus each returned target
with `applied`, `failed`, `unsupported`, or `offline` status. Show applied
counts and sanitized reasons using `textContent`, never HTML interpolation.
Refresh dashboard state after completion.

- [ ] **Step 4: Run panel tests and build assets**

Run: `go test ./internal/web ./web -count=1`
Expected: all tests pass.

- [ ] **Step 5: Commit**

```bash
git add panel/web/dashboard.html panel/web/assets/dashboard.js \
  panel/web/assets/dashboard.css panel/internal/web/web_test.go panel/web/web_test.go
git commit -m "Add pricing sync dashboard control and results"
```

---

### Task 5: Document, build, and verify both artifacts

**Files:**
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\docs\TUTORIAL.md`
- Modify: `E:\gonut\mod-src\README.md`
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\docs\superpowers\specs\2026-11-28-pricing-sync-design.md` only if implementation reveals a factual correction.

**Interfaces:**
- Produces: built Fabric jar and built panel binaries.
- Produces: user instructions for updating both panel and mod.

- [ ] **Step 1: Document the feature**

Add a short tutorial section explaining that **Sync pricing** selects the
highest 1-hour-profit online account, copies only pricing rules and manual
prices to other online owned accounts, skips offline/unsupported clients, and
shows per-account results. State that both the updated panel and updated Fabric
jar are required.

- [ ] **Step 2: Run full verification**

```bash
# Panel
cd E:/gonut/deploy/stacloud-review/gonuts-panel-git/panel
E:/gonut/deploy/stacloud-review/toolchain/go/bin/gofmt.exe -w internal/web/pricing_sync.go internal/web/pricing_sync_test.go internal/web/server.go internal/web/api.go
E:/gonut/deploy/stacloud-review/toolchain/go/bin/go.exe test ./... -count=1
E:/gonut/deploy/stacloud-review/toolchain/go/bin/go.exe vet ./...
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0=E:/gonut/deploy/stacloud-review/gonuts-panel-git \
  E:/gonut/deploy/stacloud-review/toolchain/go/bin/go.exe build ./...

# Fabric
cd E:/gonut/mod-src
./gradlew build
```

Expected: all commands exit 0 and the Fabric jar exists at
`trader-fabric/build/libs/doughbay-0.1.3-swarm+26.2.jar`.

- [ ] **Step 3: Verify the actual protocol artifacts**

Inspect the built jar for `SettingsCode.class`, `WebPages.class`, and
`DashboardProtocol.class`. Run the panel binary with `-h` or a temporary data
directory to confirm it starts far enough to serve `/healthz`, then stop it.
Do not use live panel data.

- [ ] **Step 4: Commit docs and any verification fixes**

```bash
# Panel repository
git add docs/TUTORIAL.md docs/superpowers/specs/2026-11-28-pricing-sync-design.md
git commit -m "Document one-click pricing sync"

# Mod repository
git add README.md
git commit -m "Document hosted pricing sync"
```

- [ ] **Step 5: Final status check**

Run `git status --short` in both repositories and record the final commit
hashes. Do not push or deploy unless the user explicitly requests it.
