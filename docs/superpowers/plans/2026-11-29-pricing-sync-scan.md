# One-minute Pricing Scan Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace instant pricing-source selection with a conservative 60-second scan and expose pricing sync only through the hosted web panel relay.

**Architecture:** The panel runs one in-memory async operation per owner, samples fresh booked 1-hour profit every 5 seconds, evaluates sustained growth with spike/staleness guards, then fans out through hosted-only Fabric relay operations. The dashboard polls operation progress.

**Tech Stack:** Go 1.27, Java 25/Fabric 26.2, Jackson, JUnit 5, embedded HTML/CSS/JavaScript.

**Spec:** `docs/superpowers/specs/2026-11-29-pricing-sync-scan-design.md`

## Global Constraints

- Production scan duration is 60 seconds with a 5-second sample interval.
- Candidates require continuous presence, both `pricing_sync` and `pricing_scan`, telemetry age <=30 seconds, numeric `profit.h1`, and `profit.source == "booked"`.
- Minimum eight valid samples spanning 50 seconds; positive net gain; at least 60% non-negative intervals; final-three median above first-three median; largest single gain <=80% of net gain.
- No qualified winner means no export and no apply.
- Only hosted relay operations `pricing_export` and `pricing_apply` may carry pricing payloads.
- Local `WebPages.data/change("pricingcode")` must return null.
- One active operation per owner; 20-target cap; command budget charged before fan-out.
- All code, tests, temp directories, and artifacts stay on `E:`.
- Do not deploy, push, or alter live panel data.

---

### Task 1: Remove local PC pricing endpoints and add hosted-only relay operations

**Files:**
- Modify: `E:\gonut\mod-src\trader-fabric\src\main\java\dev\doughbay\fabric\WebPages.java`
- Modify: `E:\gonut\mod-src\trader-fabric\src\main\java\dev\doughbay\fabric\hosted\DashboardPanel.java`
- Modify: `E:\gonut\mod-src\trader-fabric\src\test\java\dev\doughbay\fabric\WebPagesTest.java`
- Modify: `E:\gonut\mod-src\trader-fabric\src\test\java\dev\doughbay\fabric\hosted\DashboardPanelTest.java`
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\cmd\mockclient\main.go`

**Interfaces:**
- Produces: hosted frame `{op:"pricing_export"}` returning `{ok:true,code}`.
- Produces: hosted frame `{op:"pricing_apply",code}` returning `{ok,applied,note}`.
- Removes: local panel `pricingcode` data/change routes.

- [ ] **Step 1: Write failing Fabric tests**

Replace the `pricingcode` WebPages round-trip test with:

```java
@Test
void localPcPanelDoesNotExposeHostedPricingSync() {
    assertNull(WebPages.data("pricingcode", Map.of()));
    assertNull(WebPages.change("pricingcode", Map.of("code", "DB1-TEST")));
}
```

Replace the DashboardPanel pricing test with frames using `pricing_export` and
`pricing_apply`; assert export returns a `DB1-` code, apply is queued on the game
thread, and the response reports applied values.

- [ ] **Step 2: Run tests and verify failure**

Run: `env -u JAVA_TOOL_OPTIONS TEMP=E:/gonut/deploy/stacloud-review/.test-tmp-pricing-sync TMP=E:/gonut/deploy/stacloud-review/.test-tmp-pricing-sync ./gradlew :trader-fabric:test --tests dev.doughbay.fabric.WebPagesTest --tests dev.doughbay.fabric.hosted.DashboardPanelTest --no-daemon`
Expected: local routes still exist and hosted operations are rejected.

- [ ] **Step 3: Implement hosted-only operations**

Remove both `pricingcode` cases and `importPricingCode` from `WebPages`. In
`DashboardPanel.validate`, allow `pricing_export` and `pricing_apply`; require a
textual `code` <=32,000 characters for apply. In `DashboardPanel.call`, add:

```java
case "pricing_export" -> text(id, "application/json; charset=utf-8",
    DashboardProtocol.JSON.createObjectNode().put("ok", true)
        .put("code", dev.doughbay.fabric.SettingsCode.exportPricing()).toString());
case "pricing_apply" -> text(id, "application/json; charset=utf-8",
    applyPricing(id, request.path("code").asText("")));
```

Implement `applyPricing` by calling `SettingsCode.applyPricing`, returning
`{ok,applied,note}`. Schedule `pricing_apply` on the existing game executor.
Update mockclient to answer the two new operations.

- [ ] **Step 4: Run Fabric tests**

Run the same targeted Gradle command.
Expected: all pricing codec, WebPages, and DashboardPanel tests pass.

- [ ] **Step 5: Commit**

```bash
git add trader-fabric/src/main/java/dev/doughbay/fabric/WebPages.java \
  trader-fabric/src/main/java/dev/doughbay/fabric/hosted/DashboardPanel.java \
  trader-fabric/src/test/java/dev/doughbay/fabric/WebPagesTest.java \
  trader-fabric/src/test/java/dev/doughbay/fabric/hosted/DashboardPanelTest.java
git commit -m "Restrict pricing sync to hosted panel relay"
```

---

### Task 2: Add the pure scan evaluator and failure-first tests

**Files:**
- Create: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\internal\web\pricing_scan.go`
- Create: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\internal\web\pricing_scan_test.go`

**Interfaces:**
- Produces:

```go
type pricingScanTrack struct {
    ID        int64
    Eligible  bool
    FirstAt   int64
    LastAt    int64
    Values    []int64
}
type pricingScanWinner struct {
    ID                int64
    StartProfit       int64
    EndProfit         int64
    Delta             int64
    Samples           int
    NonNegative       int
    LargestGainPct    float64
}
func evaluatePricingScan(tracks []*pricingScanTrack, minSamples int, minSpan time.Duration) (*pricingScanWinner, string)
func validPricingProfit(inst *store.Installation, online bool, now int64, maxAge time.Duration) (int64, bool)
```

- [ ] **Step 1: Write failing evaluator tests**

Cover: sustained growth wins over high flat profit; one-interval spike is
rejected; estimated profit is rejected; stale telemetry is rejected; fewer than
eight samples is rejected; short span is rejected; flat/negative delta is
rejected; majority-negative intervals are rejected; final median not above
initial median is rejected; equal valid deltas choose lower ID.

- [ ] **Step 2: Run tests and verify failure**

Run: `TEMP=E:/gonut/deploy/stacloud-review/.test-tmp-pricing-sync TMP=E:/gonut/deploy/stacloud-review/.test-tmp-pricing-sync E:/gonut/deploy/stacloud-review/toolchain/go/bin/go.exe test ./internal/web -run PricingScan -count=1`
Expected: undefined evaluator types/functions.

- [ ] **Step 3: Implement the evaluator**

Implement the exact guard rules from the spec. Use integer deltas, a small
sorted-slice median helper, and `math.Ceil` for the 60% interval threshold.
Return no winner and a fixed explanatory message when candidates fail.

- [ ] **Step 4: Run evaluator tests**

Expected: all `PricingScan` tests pass.

- [ ] **Step 5: Commit**

```bash
git add panel/internal/web/pricing_scan.go panel/internal/web/pricing_scan_test.go
git commit -m "Add conservative pricing scan evaluator"
```

---

### Task 3: Replace instant endpoint with async operation manager

**Files:**
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\internal\web\pricing_sync.go`
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\internal\web\pricing_sync_test.go`
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\internal\web\server.go`

**Interfaces:**
- Produces: `POST /dashboard/api/sync/pricing` -> 202 `{id,status,durationMs}`.
- Produces: `GET /dashboard/api/sync/pricing/{id}` -> operation view.
- Produces: `Server.PricingSync *pricingSyncManager`.
- Consumes: Task 1 hosted frames and Task 2 evaluator.

- [ ] **Step 1: Rewrite endpoint tests for async behavior**

Use a shortened manager config in tests (`Duration: 30ms`, `Interval: 5ms`,
`MinSamples: 3`). Assert 202 start, polling transitions, no relay frames before
completion, winner selection from changing telemetry, delayed fan-out, failure
without apply when no candidate qualifies, foreign GET 404, duplicate active
start 409, and existing CSRF/Origin/cap/budget behavior.

- [ ] **Step 2: Run tests and verify failure**

Run the `PricingSync` tests.
Expected: old synchronous response/route behavior fails.

- [ ] **Step 3: Implement manager and routes**

Add `pricingSyncManager` with mutex-protected operations, active-owner map, and
five-minute completed-operation TTL. Production config is 60s/5s/min8. Fix the
candidate set at start. Sample immediately, every interval, and once at the
deadline. Update operation progress after each sample. Evaluate at the deadline.
Only a qualified winner transitions to `applying` and invokes export/fan-out.
Use `pricing_export` and top-level `{op:"pricing_apply",code:code}` frames.
Revalidate source/targets and charge command budget immediately before export.
GET returns deep-copied operation views.

- [ ] **Step 4: Run web tests**

Run: `go test ./internal/web -count=1`
Expected: all web tests pass.

- [ ] **Step 5: Commit**

```bash
git add panel/internal/web/pricing_sync.go panel/internal/web/pricing_sync_test.go panel/internal/web/server.go
git commit -m "Run pricing sync through a one-minute scan operation"
```

---

### Task 4: Update dashboard to poll scan progress

**Files:**
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\web\assets\dashboard.js`
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\web\web_test.go`

**Interfaces:**
- Consumes: async start/status endpoints.
- Produces: `pricingSyncActive`, `pollPricingSync(id)`, scan-aware result rendering.

- [ ] **Step 1: Update asset guard and behavior harness expectations**

Require `/dashboard/api/sync/pricing/` wiring and remove the instant
`pricingSource` requirement. Extend the external E-drive Node harness to return
a completed operation after one poll and assert start plus status requests.

- [ ] **Step 2: Run tests and verify failure**

Run: `go test ./web -count=1`
Expected: old instant wiring guard fails.

- [ ] **Step 3: Implement polling UI**

Enable the button only with at least two online accounts advertising both
`pricing_sync` and `pricing_scan`, and no active operation. On click, POST once, store the operation ID, show a 60-second
countdown/sample progress, and poll GET every second. Render scan delta and
samples with the chosen source, then per-target outcomes. Prevent duplicate
starts and restore the button after completion/failure.

- [ ] **Step 4: Run web tests, syntax check, and Node harness**

Expected: all pass with one start request and correct progress/result rendering.

- [ ] **Step 5: Commit**

```bash
git add panel/web/assets/dashboard.js panel/web/web_test.go
git commit -m "Show one-minute pricing scan progress in dashboard"
```

---

### Task 5: Full verification, live scan test, and documentation

**Files:**
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\docs\TUTORIAL.md`
- Modify: `E:\gonut\mod-src\README.md`
- Modify: `E:\gonut\deploy\stacloud-review\gonuts-panel-git\panel\cmd\mockclient\main.go`

**Interfaces:**
- Produces: verified panel build, Fabric jar, and a live 60-second mock scan result.

- [ ] **Step 1: Add controlled mock profit movement**

Add `-profit-step` to mockclient and advance an in-memory profit value on each
telemetry publication. Keep the default zero so existing manual tests are
unchanged.

- [ ] **Step 2: Update documentation**

State that sync scans for 60 seconds, chooses sustained booked profit growth,
aborts on weak/spiky data, and exists only in the hosted web panel.

- [ ] **Step 3: Run full verification**

```bash
# Panel
TEMP=E:/gonut/deploy/stacloud-review/.test-tmp-pricing-sync TMP=E:/gonut/deploy/stacloud-review/.test-tmp-pricing-sync \
  E:/gonut/deploy/stacloud-review/toolchain/go/bin/go.exe test ./... -count=1
E:/gonut/deploy/stacloud-review/toolchain/go/bin/go.exe vet ./...
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0=E:/gonut/deploy/stacloud-review/gonuts-panel-git \
  E:/gonut/deploy/stacloud-review/toolchain/go/bin/go.exe build ./...

# Fabric
env -u JAVA_TOOL_OPTIONS TEMP=E:/gonut/deploy/stacloud-review/.test-tmp-pricing-sync TMP=E:/gonut/deploy/stacloud-review/.test-tmp-pricing-sync \
  ./gradlew :trader-fabric:test :trader-fabric:jar --no-daemon \
  -I E:/gonut/deploy/stacloud-review/pricing-sync-test/windows-test-excludes.gradle
```

Expected: panel green; Fabric compatible suite green; jar contains the new
classes.

- [ ] **Step 4: Run a real 60-second mock scan**

Start an isolated panel on `127.0.0.1:18080` with data under `E:`. Pair three
mock clients: steady grower, flat account, and mid grower. Start sync through
the API. Verify no relay frames occur before 60 seconds, the steady grower wins,
flat/mid accounts do not win, and only eligible targets receive `pricing_apply`.
Stop all test processes afterward.

- [ ] **Step 5: Commit documentation and final mock support**

```bash
# Panel
git add docs/TUTORIAL.md panel/cmd/mockclient/main.go
git commit -m "Document and support one-minute pricing scans"
# Mod
git add README.md
git commit -m "Document one-minute hosted pricing scan"
```

- [ ] **Step 6: Final clean-tree check**

Run `git status --short --branch` in both repositories. Do not push or deploy.
