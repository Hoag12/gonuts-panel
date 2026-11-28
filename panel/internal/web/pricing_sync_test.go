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

func (r *pricingSyncRelay) SendCommand(int64, string) (string, error) {
	return "cmd_test", nil
}

func (r *pricingSyncRelay) PanelRequest(ctx context.Context, id int64, frame map[string]any) (*relay.PanelResult, error) {
	r.mu.Lock()
	r.frames = append(r.frames, pricingSyncFrame{id: id, frame: frame})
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
			Account: "Account", State: "SCANNING", Profit: &store.Interval{H1: profit},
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

func pricingPanelResponse(status int, body string) *relay.PanelResult {
	return &relay.PanelResult{Status: status, ContentType: "application/json", Body: []byte(body)}
}

func TestPricingSyncSelectsHighestOneHourProfitAndFansOutToOwnedOnlineClients(t *testing.T) {
	f := newPricingSyncFixture(t)
	first := addPricingClient(t, f.store, "u1", int64p(10), []string{"panel", "pricing_sync"})
	source := addPricingClient(t, f.store, "u1", int64p(30), []string{"panel", "pricing_sync"})
	third := addPricingClient(t, f.store, "u1", int64p(20), []string{"panel", "pricing_sync"})
	offline := addPricingClient(t, f.store, "u1", int64p(99), []string{"panel", "pricing_sync"})
	unsupported := addPricingClient(t, f.store, "u1", int64p(15), []string{"panel"})
	foreign := addPricingClient(t, f.store, "u2", int64p(1000), []string{"panel", "pricing_sync"})
	for _, id := range []int64{first.ID, source.ID, third.ID, unsupported.ID, foreign.ID} {
		f.relay.online[id] = true
	}
	f.relay.panel = func(_ context.Context, id int64, frame map[string]any) (*relay.PanelResult, error) {
		if frame["op"] == "data" {
			return pricingPanelResponse(200, `{"ok":true,"code":"DB1-TEST"}`), nil
		}
		return pricingPanelResponse(200, `{"ok":true,"applied":7}`), nil
	}

	rec := f.post("")
	if rec.Code != http.StatusOK {
		t.Fatalf("status=%d body=%s", rec.Code, rec.Body)
	}
	var result struct {
		Source struct {
			ID       int64  `json:"id"`
			Profit1H *int64 `json:"profit1h"`
		} `json:"source"`
		Targets []struct {
			ID      int64  `json:"id"`
			Status  string `json:"status"`
			Applied int    `json:"applied"`
		} `json:"targets"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &result); err != nil {
		t.Fatal(err)
	}
	if result.Source.ID != source.ID || result.Source.Profit1H == nil || *result.Source.Profit1H != 30 {
		t.Fatalf("source=%+v", result.Source)
	}
	statuses := map[int64]string{}
	applied := map[int64]int{}
	for _, target := range result.Targets {
		statuses[target.ID] = target.Status
		applied[target.ID] = target.Applied
	}
	if statuses[first.ID] != "applied" || statuses[third.ID] != "applied" ||
		statuses[offline.ID] != "offline" || statuses[unsupported.ID] != "unsupported" {
		t.Fatalf("target statuses=%v", statuses)
	}
	if applied[first.ID] != 7 || applied[third.ID] != 7 {
		t.Fatalf("applied counts=%v", applied)
	}
	if _, ok := statuses[foreign.ID]; ok {
		t.Fatal("foreign installation appeared in sync result")
	}

	frames := f.relay.recorded()
	if len(frames) != 3 {
		t.Fatalf("relay frames=%d, want source export plus two applies", len(frames))
	}
	var exports, applies int
	for _, recorded := range frames {
		if recorded.id == source.ID && recorded.frame["op"] == "data" && recorded.frame["name"] == "pricingcode" {
			exports++
		}
		if recorded.id != source.ID && recorded.frame["op"] == "change" && recorded.frame["name"] == "pricingcode" {
			form, _ := recorded.frame["form"].(map[string]any)
			if form["code"] != "DB1-TEST" {
				t.Fatalf("apply form=%v", form)
			}
			applies++
		}
	}
	if exports != 1 || applies != 2 {
		t.Fatalf("exports=%d applies=%d", exports, applies)
	}
}

func TestPricingSyncSourceTieUsesLowerInstallationID(t *testing.T) {
	f := newPricingSyncFixture(t)
	first := addPricingClient(t, f.store, "u1", int64p(25), []string{"pricing_sync"})
	second := addPricingClient(t, f.store, "u1", int64p(25), []string{"pricing_sync"})
	source, _ := pricingSyncSource([]*store.Installation{second, first}, func(int64) bool { return true })
	if source == nil || source.ID != first.ID {
		t.Fatalf("source=%+v, want lower ID %d", source, first.ID)
	}
}

func TestPricingSyncRejectsUnsupportedSourceAndInvalidExport(t *testing.T) {
	f := newPricingSyncFixture(t)
	source := addPricingClient(t, f.store, "u1", int64p(30), []string{"panel"})
	target := addPricingClient(t, f.store, "u1", int64p(10), []string{"panel", "pricing_sync"})
	f.relay.online[source.ID], f.relay.online[target.ID] = true, true
	if rec := f.post(""); rec.Code != http.StatusConflict {
		t.Fatalf("unsupported source status=%d body=%s", rec.Code, rec.Body)
	}
	if len(f.relay.recorded()) != 0 {
		t.Fatal("unsupported source reached relay")
	}

	// Replace the source capability through a fresh fixture so the export path is reached.
	f2 := newPricingSyncFixture(t)
	source2 := addPricingClient(t, f2.store, "u1", int64p(30), []string{"panel", "pricing_sync"})
	target2 := addPricingClient(t, f2.store, "u1", int64p(10), []string{"panel", "pricing_sync"})
	f2.relay.online[source2.ID], f2.relay.online[target2.ID] = true, true
	f2.relay.panel = func(context.Context, int64, map[string]any) (*relay.PanelResult, error) {
		return pricingPanelResponse(200, `{"ok":true,"code":""}`), nil
	}
	if rec := f2.post(""); rec.Code != http.StatusBadGateway {
		t.Fatalf("invalid export status=%d body=%s", rec.Code, rec.Body)
	}
}

func TestPricingSyncReportsTargetFailureWithoutFailingWholeOperation(t *testing.T) {
	f := newPricingSyncFixture(t)
	source := addPricingClient(t, f.store, "u1", int64p(30), []string{"panel", "pricing_sync"})
	target := addPricingClient(t, f.store, "u1", int64p(10), []string{"panel", "pricing_sync"})
	f.relay.online[source.ID], f.relay.online[target.ID] = true, true
	f.relay.panel = func(_ context.Context, id int64, frame map[string]any) (*relay.PanelResult, error) {
		if id == source.ID {
			return pricingPanelResponse(200, `{"ok":true,"code":"DB1-TEST"}`), nil
		}
		return pricingPanelResponse(200, `{"ok":false,"note":"pricing rejected"}`), nil
	}
	rec := f.post("")
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), `"status":"failed"`) {
		t.Fatalf("status=%d body=%s", rec.Code, rec.Body)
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

func TestPricingSyncCapsFanoutAndCommandBudget(t *testing.T) {
	f := newPricingSyncFixture(t)
	for i := 0; i < 22; i++ {
		inst := addPricingClient(t, f.store, "u1", int64p(int64(i+1)), []string{"panel", "pricing_sync"})
		f.relay.online[inst.ID] = true
	}
	if rec := f.post(""); rec.Code != http.StatusBadRequest {
		t.Fatalf("oversized fanout status=%d body=%s", rec.Code, rec.Body)
	}
	if len(f.relay.recorded()) != 0 {
		t.Fatal("oversized fanout reached relay")
	}

	f2 := newPricingSyncFixture(t)
	source := addPricingClient(t, f2.store, "u1", int64p(20), []string{"panel", "pricing_sync"})
	target := addPricingClient(t, f2.store, "u1", int64p(10), []string{"panel", "pricing_sync"})
	f2.relay.online[source.ID], f2.relay.online[target.ID] = true, true
	f2.relay.panel = func(_ context.Context, id int64, frame map[string]any) (*relay.PanelResult, error) {
		if frame["op"] == "data" {
			return pricingPanelResponse(200, `{"ok":true,"code":"DB1-TEST"}`), nil
		}
		return pricingPanelResponse(200, `{"ok":true,"applied":1}`), nil
	}
	f2.srv.CommandLimiter = newLimiter(2, 2)
	if rec := f2.post(""); rec.Code != http.StatusOK {
		t.Fatalf("first budgeted sync status=%d body=%s", rec.Code, rec.Body)
	}
	if rec := f2.post(""); rec.Code != http.StatusTooManyRequests {
		t.Fatalf("second budgeted sync status=%d body=%s", rec.Code, rec.Body)
	}
}

func TestPricingSyncSourceSkipsMissingProfitAndOfflineAccounts(t *testing.T) {
	f := newPricingSyncFixture(t)
	missing := addPricingClient(t, f.store, "u1", nil, []string{"pricing_sync"})
	offline := addPricingClient(t, f.store, "u1", int64p(100), []string{"pricing_sync"})
	source := addPricingClient(t, f.store, "u1", int64p(5), []string{"pricing_sync"})
	target := addPricingClient(t, f.store, "u1", int64p(1), []string{"pricing_sync"})
	f.relay.online[source.ID], f.relay.online[target.ID] = true, true
	got, _ := pricingSyncSource([]*store.Installation{missing, offline, target, source}, f2Online(f.relay, missing.ID, offline.ID))
	if got == nil || got.ID != source.ID {
		t.Fatalf("source=%+v", got)
	}
}

func f2Online(r *pricingSyncRelay, excluded ...int64) func(int64) bool {
	skip := map[int64]bool{}
	for _, id := range excluded {
		skip[id] = true
	}
	return func(id int64) bool { return !skip[id] && r.Online(id) }
}

func TestPricingSyncRouteExists(t *testing.T) {
	f := newPricingSyncFixture(t)
	if rec := f.post(""); rec.Code != http.StatusConflict {
		t.Fatalf("empty state should report no source, got status=%d body=%s", rec.Code, rec.Body)
	}
}

func TestPricingSyncStateIncludesCapabilitiesWithoutCredentialHash(t *testing.T) {
	f := newPricingSyncFixture(t)
	inst := addPricingClient(t, f.store, "u1", int64p(1), []string{"panel", "pricing_sync"})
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
		!strings.Contains(strings.Join(state.Installations[0].Capabilities, ","), "pricing_sync") {
		t.Fatalf("state=%s", rec.Body)
	}
	if strings.Contains(rec.Body.String(), "credentialHash") {
		t.Fatal("state leaked credential hash")
	}
}
