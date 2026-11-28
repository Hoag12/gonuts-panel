package web

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"gonutspanel/internal/auth"
	"gonutspanel/internal/config"
	"gonutspanel/internal/relay"
	"gonutspanel/internal/store"
)

type pricingSyncFrame struct {
	id    int64
	frame map[string]any
	at    time.Time
}

type pricingSyncRelay struct {
	mu     sync.Mutex
	online map[int64]bool
	frames []pricingSyncFrame
	panel  func(context.Context, int64, map[string]any) (*relay.PanelResult, error)
}

func (r *pricingSyncRelay) Online(id int64) bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.online[id]
}

func (r *pricingSyncRelay) SendCommand(int64, string) (string, error) { return "cmd_test", nil }

func (r *pricingSyncRelay) PanelRequest(ctx context.Context, id int64, frame map[string]any) (*relay.PanelResult, error) {
	if !r.Online(id) {
		return nil, relay.ErrOffline
	}
	r.mu.Lock()
	r.frames = append(r.frames, pricingSyncFrame{id: id, frame: frame, at: time.Now()})
	r.mu.Unlock()
	if r.panel == nil {
		return nil, relay.ErrOffline
	}
	return r.panel(ctx, id, frame)
}

func (r *pricingSyncRelay) CloseInstallation(int64, int, string)       {}
func (r *pricingSyncRelay) Updates() <-chan struct{}                   { return nil }
func (r *pricingSyncRelay) ServeWS(http.ResponseWriter, *http.Request) {}

func (r *pricingSyncRelay) recorded() []pricingSyncFrame {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]pricingSyncFrame(nil), r.frames...)
}

type pricingSyncFixture struct {
	srv   *Server
	store *store.Store
	relay *pricingSyncRelay
	token string
	csrf  string
}

func fastPricingScanConfig() pricingScanConfig {
	return pricingScanConfig{
		Duration:        80 * time.Millisecond,
		Interval:        10 * time.Millisecond,
		MinSamples:      4,
		MinSpan:         30 * time.Millisecond,
		MaxTelemetryAge: time.Second,
		OperationTTL:    time.Minute,
	}
}

func newPricingSyncFixture(t *testing.T) *pricingSyncFixture {
	t.Helper()
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = st.Close() })
	token, csrf, err := st.CreateSession("u1", time.Now())
	if err != nil {
		t.Fatal(err)
	}
	r := &pricingSyncRelay{online: map[int64]bool{}}
	srv := New(config.Config{PublicBaseURL: "https://panel.example.com", PanelCacheBytes: 1 << 20}, st, r, nil)
	srv.PricingSync = newPricingSyncManager(srv, fastPricingScanConfig())
	return &pricingSyncFixture{srv: srv, store: st, relay: r, token: token, csrf: csrf}
}

func addPricingClient(t *testing.T, st *store.Store, owner string, profit *int64, capabilities []string) *store.Installation {
	t.Helper()
	now := time.Now()
	code, _, err := st.CreateCode(owner, now)
	if err != nil {
		t.Fatal(err)
	}
	inst, _, err := st.RedeemCode(code, "Bot", "build", "hive", capabilities, now)
	if err != nil {
		t.Fatal(err)
	}
	if profit != nil {
		if err := st.SetTelemetry(inst.ID, &store.Telemetry{
			At: now.UnixMilli(), Account: "Account", State: "SCANNING",
			Profit: &store.Interval{H1: profit, Source: "booked"},
		}, now); err != nil {
			t.Fatal(err)
		}
	}
	stored, ok := st.Installation(inst.ID)
	if !ok {
		t.Fatal("paired installation missing")
	}
	return stored
}

func setPricingProfit(t *testing.T, st *store.Store, id int64, profit int64) {
	t.Helper()
	now := time.Now()
	if err := st.SetTelemetry(id, &store.Telemetry{
		At: now.UnixMilli(), Account: "Account", State: "SCANNING",
		Profit: &store.Interval{H1: &profit, Source: "booked"},
	}, now); err != nil {
		t.Fatal(err)
	}
}

func int64p(v int64) *int64 { return &v }

func (f *pricingSyncFixture) post(body string) *httptest.ResponseRecorder {
	req := httptest.NewRequest("POST", "/dashboard/api/sync/pricing", strings.NewReader(body))
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set(auth.CSRFHeader, f.csrf)
	req.Header.Set("Origin", "https://panel.example.com")
	req.AddCookie(&http.Cookie{Name: auth.CookieName, Value: f.token})
	rec := httptest.NewRecorder()
	f.srv.Handler().ServeHTTP(rec, req)
	return rec
}

func (f *pricingSyncFixture) getOperation(id, token string) *httptest.ResponseRecorder {
	req := httptest.NewRequest("GET", "/dashboard/api/sync/pricing/"+id, nil)
	if token != "" {
		req.AddCookie(&http.Cookie{Name: auth.CookieName, Value: token})
	}
	rec := httptest.NewRecorder()
	f.srv.Handler().ServeHTTP(rec, req)
	return rec
}

func pricingPanelResponse(status int, body string) *relay.PanelResult {
	return &relay.PanelResult{Status: status, ContentType: "application/json", Body: []byte(body)}
}

func waitPricingOperation(t *testing.T, f *pricingSyncFixture, id string) *pricingSyncOperation {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		rec := f.getOperation(id, f.token)
		if rec.Code != http.StatusOK {
			t.Fatalf("status poll: %d %s", rec.Code, rec.Body)
		}
		var op pricingSyncOperation
		if err := json.Unmarshal(rec.Body.Bytes(), &op); err != nil {
			t.Fatal(err)
		}
		if op.Status == "completed" || op.Status == "failed" {
			return &op
		}
		time.Sleep(2 * time.Millisecond)
	}
	t.Fatal("pricing operation did not finish")
	return nil
}

func waitPricingStatus(t *testing.T, f *pricingSyncFixture, id, want string) *pricingSyncOperation {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		rec := f.getOperation(id, f.token)
		if rec.Code != http.StatusOK {
			t.Fatalf("status poll: %d %s", rec.Code, rec.Body)
		}
		var op pricingSyncOperation
		if err := json.Unmarshal(rec.Body.Bytes(), &op); err != nil {
			t.Fatal(err)
		}
		if op.Status == want {
			return &op
		}
		if op.Status == "failed" || op.Status == "completed" {
			t.Fatalf("operation reached %q before %q", op.Status, want)
		}
		time.Sleep(time.Millisecond)
	}
	t.Fatalf("operation did not reach %q", want)
	return nil
}

func TestPricingSyncScansBeforeChoosingSustainedGrowerAndApplying(t *testing.T) {
	f := newPricingSyncFixture(t)
	flat := addPricingClient(t, f.store, "u1", int64p(1000), []string{"panel", "pricing_sync", "pricing_scan"})
	steady := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	mid := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	offline := addPricingClient(t, f.store, "u1", int64p(9000), []string{"panel", "pricing_sync", "pricing_scan"})
	unsupported := addPricingClient(t, f.store, "u1", int64p(8000), []string{"panel"})
	foreign := addPricingClient(t, f.store, "u2", int64p(9000), []string{"panel", "pricing_sync", "pricing_scan"})
	for _, id := range []int64{flat.ID, steady.ID, mid.ID, unsupported.ID, foreign.ID} {
		f.relay.online[id] = true
	}
	f.relay.panel = func(_ context.Context, id int64, frame map[string]any) (*relay.PanelResult, error) {
		switch frame["op"] {
		case "pricing_export":
			return pricingPanelResponse(200, `{"ok":true,"code":"DB1-TEST"}`), nil
		case "pricing_apply":
			return pricingPanelResponse(200, `{"ok":true,"applied":7}`), nil
		default:
			t.Fatalf("unexpected relay op %v", frame["op"])
			return nil, nil
		}
	}

	scanStarted := time.Now()
	rec := f.post("")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("start status=%d body=%s", rec.Code, rec.Body)
	}
	var started struct {
		ID         string `json:"id"`
		Status     string `json:"status"`
		DurationMs int64  `json:"durationMs"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &started); err != nil {
		t.Fatal(err)
	}
	if started.ID == "" || started.Status != "scanning" || started.DurationMs != 80 {
		t.Fatalf("start=%+v", started)
	}
	if duplicate := f.post(""); duplicate.Code != http.StatusConflict {
		t.Fatalf("duplicate start status=%d body=%s", duplicate.Code, duplicate.Body)
	}
	if len(f.relay.recorded()) != 0 {
		t.Fatal("relay used before scan completed")
	}

	for i := 1; i <= 8; i++ {
		setPricingProfit(t, f.store, steady.ID, int64(100+i*20))
		setPricingProfit(t, f.store, mid.ID, int64(100+i*10))
		setPricingProfit(t, f.store, flat.ID, 1000)
		time.Sleep(10 * time.Millisecond)
	}
	op := waitPricingOperation(t, f, started.ID)
	if op.Status != "completed" || op.Source == nil || op.Source.ID != steady.ID || op.Scan == nil {
		t.Fatalf("operation=%+v", op)
	}
	if op.Scan.Delta <= 0 || op.Samples < 4 {
		t.Fatalf("scan evidence=%+v samples=%d", op.Scan, op.Samples)
	}
	statuses := map[int64]string{}
	for _, target := range op.Targets {
		statuses[target.ID] = target.Status
	}
	if statuses[flat.ID] != "applied" || statuses[mid.ID] != "applied" ||
		statuses[offline.ID] != "offline" || statuses[unsupported.ID] != "unsupported" {
		t.Fatalf("target statuses=%v", statuses)
	}
	if _, ok := statuses[foreign.ID]; ok {
		t.Fatal("foreign installation appeared in result")
	}

	frames := f.relay.recorded()
	if len(frames) != 3 {
		t.Fatalf("relay frames=%d, want one export and two applies", len(frames))
	}
	exports, applies := 0, 0
	for _, recorded := range frames {
		if recorded.at.Sub(scanStarted) < f.srv.PricingSync.cfg.Duration-5*time.Millisecond {
			t.Fatalf("relay used before scan deadline: %v", recorded.at.Sub(scanStarted))
		}
		switch recorded.frame["op"] {
		case "pricing_export":
			if recorded.id != steady.ID {
				t.Fatalf("export from %d", recorded.id)
			}
			exports++
		case "pricing_apply":
			if recorded.frame["code"] != "DB1-TEST" {
				t.Fatalf("apply frame=%v", recorded.frame)
			}
			applies++
		}
	}
	if exports != 1 || applies != 2 {
		t.Fatalf("exports=%d applies=%d", exports, applies)
	}
}

func TestPricingSyncAbortsWithoutApplyWhenNoAccountQualifies(t *testing.T) {
	f := newPricingSyncFixture(t)
	first := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	second := addPricingClient(t, f.store, "u1", int64p(500), []string{"panel", "pricing_sync", "pricing_scan"})
	f.relay.online[first.ID], f.relay.online[second.ID] = true, true
	rec := f.post("")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("start status=%d", rec.Code)
	}
	var started struct {
		ID string `json:"id"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &started)
	op := waitPricingOperation(t, f, started.ID)
	if op.Status != "failed" || op.Source != nil || !strings.Contains(op.Message, "sustained booked profit") {
		t.Fatalf("operation=%+v", op)
	}
	if len(f.relay.recorded()) != 0 {
		t.Fatal("relay used without a qualified winner")
	}
}

func TestPricingSyncRequiresSessionCSRFAndOrigin(t *testing.T) {
	f := newPricingSyncFixture(t)
	req := httptest.NewRequest("POST", "/dashboard/api/sync/pricing", strings.NewReader(""))
	rec := httptest.NewRecorder()
	f.srv.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("missing session status=%d", rec.Code)
	}
	req = httptest.NewRequest("POST", "/dashboard/api/sync/pricing", strings.NewReader(""))
	req.AddCookie(&http.Cookie{Name: auth.CookieName, Value: f.token})
	req.Header.Set("Origin", "https://panel.example.com")
	rec = httptest.NewRecorder()
	f.srv.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusForbidden {
		t.Fatalf("missing csrf status=%d", rec.Code)
	}
	req = httptest.NewRequest("POST", "/dashboard/api/sync/pricing", strings.NewReader(""))
	req.AddCookie(&http.Cookie{Name: auth.CookieName, Value: f.token})
	req.Header.Set(auth.CSRFHeader, f.csrf)
	rec = httptest.NewRecorder()
	f.srv.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusForbidden {
		t.Fatalf("missing origin status=%d", rec.Code)
	}
}

func TestPricingSyncCapsFanoutBeforeStarting(t *testing.T) {
	f := newPricingSyncFixture(t)
	for i := 0; i < 22; i++ {
		inst := addPricingClient(t, f.store, "u1", int64p(int64(i+1)), []string{"panel", "pricing_sync", "pricing_scan"})
		f.relay.online[inst.ID] = true
	}
	if rec := f.post(""); rec.Code != http.StatusBadRequest {
		t.Fatalf("oversized fanout status=%d body=%s", rec.Code, rec.Body)
	}
	if len(f.relay.recorded()) != 0 {
		t.Fatal("oversized fanout reached relay")
	}
}

func TestPricingSyncCommandBudgetIsChargedAfterScanBeforeRelay(t *testing.T) {
	f := newPricingSyncFixture(t)
	first := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	second := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	f.relay.online[first.ID], f.relay.online[second.ID] = true, true
	f.srv.CommandLimiter = newLimiter(1, 1)
	rec := f.post("")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("start status=%d", rec.Code)
	}
	var started struct {
		ID string `json:"id"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &started)
	for i := 1; i <= 8; i++ {
		setPricingProfit(t, f.store, second.ID, int64(100+i*20))
		setPricingProfit(t, f.store, first.ID, 100)
		time.Sleep(10 * time.Millisecond)
	}
	op := waitPricingOperation(t, f, started.ID)
	if op.Status != "failed" || !strings.Contains(op.Message, "too many commands") {
		t.Fatalf("operation=%+v", op)
	}
	if len(f.relay.recorded()) != 0 {
		t.Fatal("relay used without command budget")
	}
}

func TestPricingSyncStatusIsOwnerScoped(t *testing.T) {
	f := newPricingSyncFixture(t)
	first := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	second := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	f.relay.online[first.ID], f.relay.online[second.ID] = true, true
	rec := f.post("")
	var started struct {
		ID string `json:"id"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &started)
	foreignToken, _, err := f.store.CreateSession("u2", time.Now())
	if err != nil {
		t.Fatal(err)
	}
	if rec := f.getOperation(started.ID, foreignToken); rec.Code != http.StatusNotFound {
		t.Fatalf("foreign status=%d body=%s", rec.Code, rec.Body)
	}
	if rec := f.getOperation(started.ID, ""); rec.Code != http.StatusUnauthorized {
		t.Fatalf("anonymous status=%d body=%s", rec.Code, rec.Body)
	}
}

func TestPricingSyncExposesApplyingStateBeforeTargetDispatch(t *testing.T) {
	f := newPricingSyncFixture(t)
	source := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	target := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	f.relay.online[source.ID], f.relay.online[target.ID] = true, true
	exportEntered := make(chan struct{})
	releaseExport := make(chan struct{})
	f.relay.panel = func(_ context.Context, _ int64, frame map[string]any) (*relay.PanelResult, error) {
		if frame["op"] == "pricing_export" {
			close(exportEntered)
			<-releaseExport
			return pricingPanelResponse(200, `{"ok":true,"code":"DB1-TEST"}`), nil
		}
		return pricingPanelResponse(200, `{"ok":true,"applied":3}`), nil
	}
	rec := f.post("")
	var started struct {
		ID string `json:"id"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &started)
	for i := 1; i <= 8; i++ {
		setPricingProfit(t, f.store, source.ID, int64(100+i*20))
		setPricingProfit(t, f.store, target.ID, 100)
		time.Sleep(10 * time.Millisecond)
	}
	op := waitPricingStatus(t, f, started.ID, "applying")
	if op.Source == nil || op.Scan == nil {
		t.Fatalf("applying operation=%+v", op)
	}
	select {
	case <-exportEntered:
	case <-time.After(time.Second):
		t.Fatal("export was not requested")
	}
	frames := f.relay.recorded()
	if len(frames) != 1 || frames[0].frame["op"] != "pricing_export" {
		t.Fatalf("frames before export release=%v", frames)
	}
	close(releaseExport)
	if done := waitPricingOperation(t, f, started.ID); done.Status != "completed" {
		t.Fatalf("operation=%+v", done)
	}
}

func TestPricingSyncInvalidExportFailsWithoutApplying(t *testing.T) {
	f := newPricingSyncFixture(t)
	source := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	target := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	f.relay.online[source.ID], f.relay.online[target.ID] = true, true
	f.relay.panel = func(context.Context, int64, map[string]any) (*relay.PanelResult, error) {
		return pricingPanelResponse(200, `{"ok":true,"code":""}`), nil
	}
	rec := f.post("")
	var started struct {
		ID string `json:"id"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &started)
	for i := 1; i <= 8; i++ {
		setPricingProfit(t, f.store, source.ID, int64(100+i*20))
		setPricingProfit(t, f.store, target.ID, 100)
		time.Sleep(10 * time.Millisecond)
	}
	op := waitPricingOperation(t, f, started.ID)
	if op.Status != "failed" || !strings.Contains(op.Message, "invalid pricing rules") {
		t.Fatalf("operation=%+v", op)
	}
	if frames := f.relay.recorded(); len(frames) != 1 || frames[0].frame["op"] != "pricing_export" {
		t.Fatalf("frames=%v", frames)
	}
}

func TestPricingSyncTargetFailureAndPostScanOfflineAreReported(t *testing.T) {
	for _, offline := range []bool{false, true} {
		f := newPricingSyncFixture(t)
		source := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
		target := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
		f.relay.online[source.ID], f.relay.online[target.ID] = true, true
		f.relay.panel = func(_ context.Context, id int64, frame map[string]any) (*relay.PanelResult, error) {
			if frame["op"] == "pricing_export" {
				if offline {
					f.relay.online[target.ID] = false
				}
				return pricingPanelResponse(200, `{"ok":true,"code":"DB1-TEST"}`), nil
			}
			if id == target.ID && !offline {
				return pricingPanelResponse(200, `{"ok":false,"note":"pricing rejected"}`), nil
			}
			return pricingPanelResponse(200, `{"ok":true,"applied":3}`), nil
		}
		rec := f.post("")
		var started struct {
			ID string `json:"id"`
		}
		_ = json.Unmarshal(rec.Body.Bytes(), &started)
		for i := 1; i <= 8; i++ {
			setPricingProfit(t, f.store, source.ID, int64(100+i*20))
			setPricingProfit(t, f.store, target.ID, 100)
			time.Sleep(10 * time.Millisecond)
		}
		op := waitPricingOperation(t, f, started.ID)
		if op.Status != "completed" || len(op.Targets) != 1 || op.Targets[0].Status != "failed" {
			t.Fatalf("offline=%v operation=%+v", offline, op)
		}
		want := "pricing rejected"
		if offline {
			want = "client went offline"
		}
		if op.Targets[0].Reason != want {
			t.Fatalf("offline=%v reason=%q want=%q", offline, op.Targets[0].Reason, want)
		}
	}
}

func TestPricingSyncOperationExpiresAfterTTL(t *testing.T) {
	f := newPricingSyncFixture(t)
	f.srv.PricingSync.cfg.OperationTTL = 5 * time.Millisecond
	first := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	second := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	f.relay.online[first.ID], f.relay.online[second.ID] = true, true
	rec := f.post("")
	var started struct {
		ID string `json:"id"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &started)
	_ = waitPricingOperation(t, f, started.ID)
	time.Sleep(10 * time.Millisecond)
	if rec := f.getOperation(started.ID, f.token); rec.Code != http.StatusNotFound {
		t.Fatalf("expired status=%d body=%s", rec.Code, rec.Body)
	}
}

func TestPricingSyncRequiresNewScanCapability(t *testing.T) {
	f := newPricingSyncFixture(t)
	legacy := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync"})
	modern := addPricingClient(t, f.store, "u1", int64p(100), []string{"panel", "pricing_sync", "pricing_scan"})
	f.relay.online[legacy.ID], f.relay.online[modern.ID] = true, true
	if rec := f.post(""); rec.Code != http.StatusConflict {
		t.Fatalf("legacy-only client should not satisfy scan eligibility: status=%d body=%s", rec.Code, rec.Body)
	}
}

func TestPricingSyncStateIncludesCapabilitiesWithoutCredentialHash(t *testing.T) {
	f := newPricingSyncFixture(t)
	inst := addPricingClient(t, f.store, "u1", int64p(1), []string{"panel", "pricing_sync", "pricing_scan"})
	req := httptest.NewRequest("GET", "/dashboard/api/state", nil)
	req.AddCookie(&http.Cookie{Name: auth.CookieName, Value: f.token})
	rec := httptest.NewRecorder()
	f.srv.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("state status=%d body=%s", rec.Code, rec.Body)
	}
	var state struct {
		Installations []struct {
			ID           int64    `json:"id"`
			Capabilities []string `json:"capabilities"`
		} `json:"installations"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &state); err != nil {
		t.Fatal(err)
	}
	if len(state.Installations) != 1 || state.Installations[0].ID != inst.ID ||
		!strings.Contains(strings.Join(state.Installations[0].Capabilities, ","), "pricing_sync") ||
		!strings.Contains(strings.Join(state.Installations[0].Capabilities, ","), "pricing_scan") {
		t.Fatalf("state=%s", rec.Body)
	}
	if strings.Contains(rec.Body.String(), "credentialHash") {
		t.Fatal("state leaked credential hash")
	}
}
