package web

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"

	"gonutspanel/internal/relay"
	"gonutspanel/internal/store"
)

const (
	maxPricingSyncTargets = 20
	maxPricingCodeLength  = 32_000
)

var (
	pricingCodePattern       = regexp.MustCompile(`^DB1-[A-Z2-7]+(?:-[A-Z2-7]+)*$`)
	errPricingSyncActive     = errors.New("a pricing scan is already running")
	errPricingSyncCandidates = errors.New("at least two online accounts must support pricing sync")
	errPricingSyncTooMany    = errors.New("pricing sync is limited to 20 target accounts")
)

type pricingScanConfig struct {
	Duration        time.Duration
	Interval        time.Duration
	MinSamples      int
	MinSpan         time.Duration
	MaxTelemetryAge time.Duration
	OperationTTL    time.Duration
}

func defaultPricingScanConfig() pricingScanConfig {
	return pricingScanConfig{
		Duration:        60 * time.Second,
		Interval:        5 * time.Second,
		MinSamples:      8,
		MinSpan:         50 * time.Second,
		MaxTelemetryAge: 30 * time.Second,
		OperationTTL:    5 * time.Minute,
	}
}

func pricingSampleOffsets(duration, interval time.Duration) []time.Duration {
	offsets := []time.Duration{0}
	for at := interval; at < duration; at += interval {
		offsets = append(offsets, at)
	}
	return append(offsets, duration)
}

type pricingSyncSourceView struct {
	ID       int64  `json:"id"`
	Name     string `json:"name"`
	Profit1H *int64 `json:"profit1h"`
}

type pricingSyncTargetView struct {
	ID      int64  `json:"id"`
	Name    string `json:"name"`
	Status  string `json:"status"`
	Reason  string `json:"reason,omitempty"`
	Applied int    `json:"applied,omitempty"`
}

type pricingSyncOperation struct {
	ID         string                  `json:"id"`
	Status     string                  `json:"status"`
	StartedAt  int64                   `json:"startedAt"`
	UpdatedAt  int64                   `json:"updatedAt"`
	FinishedAt int64                   `json:"finishedAt,omitempty"`
	DurationMs int64                   `json:"durationMs"`
	ElapsedMs  int64                   `json:"elapsedMs"`
	Samples    int                     `json:"samples"`
	Message    string                  `json:"message,omitempty"`
	Scan       *pricingScanWinner      `json:"scan,omitempty"`
	Source     *pricingSyncSourceView  `json:"source,omitempty"`
	Targets    []pricingSyncTargetView `json:"targets,omitempty"`

	owner        string
	candidateIDs []int64
}

func (op *pricingSyncOperation) clone() *pricingSyncOperation {
	if op == nil {
		return nil
	}
	cp := *op
	if op.Scan != nil {
		scan := *op.Scan
		cp.Scan = &scan
	}
	if op.Source != nil {
		source := *op.Source
		if op.Source.Profit1H != nil {
			profit := *op.Source.Profit1H
			source.Profit1H = &profit
		}
		cp.Source = &source
	}
	cp.Targets = append([]pricingSyncTargetView(nil), op.Targets...)
	return &cp
}

func hasPricingSyncCapability(inst *store.Installation) bool {
	if inst == nil {
		return false
	}
	sync, scan := false, false
	for _, capability := range inst.Capabilities {
		switch capability {
		case "pricing_sync":
			sync = true
		case "pricing_scan":
			scan = true
		}
	}
	return sync && scan
}

type pricingSyncManager struct {
	srv    *Server
	cfg    pricingScanConfig
	mu     sync.Mutex
	ops    map[string]*pricingSyncOperation
	active map[string]string
}

func newPricingSyncManager(srv *Server, cfg pricingScanConfig) *pricingSyncManager {
	defaults := defaultPricingScanConfig()
	if cfg.Duration <= 0 {
		cfg.Duration = defaults.Duration
	}
	if cfg.Interval <= 0 {
		cfg.Interval = defaults.Interval
	}
	if cfg.MinSamples <= 0 {
		cfg.MinSamples = defaults.MinSamples
	}
	if cfg.MinSpan <= 0 {
		cfg.MinSpan = defaults.MinSpan
	}
	if cfg.MaxTelemetryAge <= 0 {
		cfg.MaxTelemetryAge = defaults.MaxTelemetryAge
	}
	if cfg.OperationTTL <= 0 {
		cfg.OperationTTL = defaults.OperationTTL
	}
	return &pricingSyncManager{srv: srv, cfg: cfg, ops: map[string]*pricingSyncOperation{}, active: map[string]string{}}
}

func (m *pricingSyncManager) start(owner string) (string, error) {
	installs := m.srv.Store.InstallationsFor(owner)
	candidates := make([]*store.Installation, 0, len(installs))
	for _, inst := range installs {
		if inst != nil && m.srv.Hub.Online(inst.ID) && hasPricingSyncCapability(inst) {
			candidates = append(candidates, inst)
		}
	}
	if len(candidates) < 2 {
		return "", errPricingSyncCandidates
	}
	if len(candidates) > maxPricingSyncTargets+1 {
		return "", errPricingSyncTooMany
	}
	sort.Slice(candidates, func(i, j int) bool { return candidates[i].ID < candidates[j].ID })
	token, err := store.RandomToken(12)
	if err != nil {
		return "", err
	}
	now := time.Now()
	op := &pricingSyncOperation{
		ID:         "ps_" + token,
		Status:     "scanning",
		StartedAt:  now.UnixMilli(),
		UpdatedAt:  now.UnixMilli(),
		DurationMs: m.cfg.Duration.Milliseconds(),
		owner:      owner,
	}
	for _, inst := range candidates {
		op.candidateIDs = append(op.candidateIDs, inst.ID)
	}

	m.mu.Lock()
	m.cleanupLocked(now)
	if _, exists := m.active[owner]; exists {
		m.mu.Unlock()
		return "", errPricingSyncActive
	}
	m.ops[op.ID] = op
	m.active[owner] = op.ID
	m.mu.Unlock()

	go m.run(op)
	return op.ID, nil
}

func (m *pricingSyncManager) get(owner, id string) (*pricingSyncOperation, bool) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.cleanupLocked(time.Now())
	op, ok := m.ops[id]
	if !ok || op.owner != owner {
		return nil, false
	}
	return op.clone(), true
}

func (m *pricingSyncManager) cleanupLocked(now time.Time) {
	for id, op := range m.ops {
		if op.FinishedAt > 0 && now.Sub(time.UnixMilli(op.FinishedAt)) > m.cfg.OperationTTL {
			delete(m.ops, id)
			if m.active[op.owner] == id {
				delete(m.active, op.owner)
			}
		}
	}
}

func (m *pricingSyncManager) run(op *pricingSyncOperation) {
	defer func() {
		if recover() != nil {
			m.finish(op, "failed", "internal pricing scan error")
		}
	}()
	started := time.Now()
	tracks := make(map[int64]*pricingScanTrack, len(op.candidateIDs))
	for _, id := range op.candidateIDs {
		tracks[id] = &pricingScanTrack{ID: id, Eligible: true}
	}
	offsets := pricingSampleOffsets(m.cfg.Duration, m.cfg.Interval)
	for i, offset := range offsets {
		if i > 0 {
			if wait := time.Until(started.Add(offset)); wait > 0 {
				time.Sleep(wait)
			}
		}
		m.sample(op, tracks)
		m.progress(op, i+1, offset)
	}

	ordered := make([]*pricingScanTrack, 0, len(tracks))
	for _, id := range op.candidateIDs {
		ordered = append(ordered, tracks[id])
	}
	winner, reason := evaluatePricingScan(ordered, m.cfg.MinSamples, m.cfg.MinSpan)
	if winner == nil {
		m.finish(op, "failed", reason)
		return
	}
	source := m.installation(op.owner, winner.ID)
	if _, ok := validPricingProfit(source, source != nil && m.srv.Hub.Online(source.ID), time.Now().UnixMilli(), m.cfg.MaxTelemetryAge); !ok {
		m.finish(op, "failed", "the winning account changed before pricing could be applied")
		return
	}
	profit := *source.Telemetry.Profit.H1
	m.mu.Lock()
	op.Status = "applying"
	op.Scan = winner
	op.Source = &pricingSyncSourceView{ID: source.ID, Name: source.Name, Profit1H: &profit}
	op.Samples = len(offsets)
	op.ElapsedMs = m.cfg.Duration.Milliseconds()
	op.UpdatedAt = time.Now().UnixMilli()
	m.mu.Unlock()

	if reason := m.apply(op, source); reason != "" {
		m.finish(op, "failed", reason)
		return
	}
	m.finish(op, "completed", "")
}

func (m *pricingSyncManager) sample(op *pricingSyncOperation, tracks map[int64]*pricingScanTrack) {
	installs := m.srv.Store.InstallationsFor(op.owner)
	byID := make(map[int64]*store.Installation, len(installs))
	for _, inst := range installs {
		if inst != nil {
			byID[inst.ID] = inst
		}
	}
	now := time.Now()
	for _, id := range op.candidateIDs {
		track := tracks[id]
		inst := byID[id]
		value, ok := validPricingProfit(inst, inst != nil && m.srv.Hub.Online(id), now.UnixMilli(), m.cfg.MaxTelemetryAge)
		if !ok {
			track.Eligible = false
			continue
		}
		if len(track.Values) == 0 {
			track.FirstAt = now.UnixMilli()
		}
		track.LastAt = now.UnixMilli()
		track.Values = append(track.Values, value)
	}
}

func (m *pricingSyncManager) progress(op *pricingSyncOperation, samples int, elapsed time.Duration) {
	m.mu.Lock()
	op.Samples = samples
	op.ElapsedMs = elapsed.Milliseconds()
	op.UpdatedAt = time.Now().UnixMilli()
	m.mu.Unlock()
}

func (m *pricingSyncManager) installation(owner string, id int64) *store.Installation {
	for _, inst := range m.srv.Store.InstallationsFor(owner) {
		if inst != nil && inst.ID == id {
			return inst
		}
	}
	return nil
}

func (m *pricingSyncManager) apply(op *pricingSyncOperation, source *store.Installation) string {
	installs := m.srv.Store.InstallationsFor(op.owner)
	targets := make([]*store.Installation, 0, len(installs))
	for _, inst := range installs {
		if inst != nil && inst.ID != source.ID {
			targets = append(targets, inst)
		}
	}
	sort.Slice(targets, func(i, j int) bool { return targets[i].ID < targets[j].ID })
	results := make([]pricingSyncTargetView, len(targets))
	eligible := make([]int, 0, len(targets))
	for i, inst := range targets {
		results[i] = pricingSyncTargetView{ID: inst.ID, Name: inst.Name}
		switch {
		case !m.srv.Hub.Online(inst.ID):
			results[i].Status = "offline"
		case !hasPricingSyncCapability(inst):
			results[i].Status = "unsupported"
		default:
			results[i].Status = "pending"
			eligible = append(eligible, i)
		}
	}
	if len(eligible) == 0 {
		return "no other online account supports pricing sync"
	}
	if len(eligible) > maxPricingSyncTargets {
		return "pricing sync is limited to 20 target accounts"
	}
	if !m.srv.CommandLimiter.allowN("command:"+op.owner, time.Now(), 1+len(eligible)) {
		return "too many commands"
	}

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	exported, err := m.srv.Hub.PanelRequest(ctx, source.ID, map[string]any{"op": "pricing_export"})
	if err != nil || exported == nil || exported.Status != http.StatusOK {
		return "could not export pricing rules from the source account"
	}
	var exportBody struct {
		OK   bool   `json:"ok"`
		Code string `json:"code"`
	}
	if json.Unmarshal(exported.Body, &exportBody) != nil || !exportBody.OK ||
		len(exportBody.Code) > maxPricingCodeLength || !pricingCodePattern.MatchString(exportBody.Code) {
		return "the source account returned invalid pricing rules"
	}

	var wg sync.WaitGroup
	wg.Add(len(eligible))
	for _, index := range eligible {
		index := index
		inst := targets[index]
		go func() {
			defer wg.Done()
			applied, reason := m.applyPricingRules(ctx, inst.ID, exportBody.Code)
			results[index].Status = "applied"
			results[index].Applied = applied
			if reason != "" {
				results[index].Status = "failed"
				results[index].Reason = reason
				results[index].Applied = 0
			}
		}()
	}
	wg.Wait()
	m.mu.Lock()
	op.Targets = append([]pricingSyncTargetView(nil), results...)
	op.UpdatedAt = time.Now().UnixMilli()
	m.mu.Unlock()
	return ""
}

func (m *pricingSyncManager) applyPricingRules(ctx context.Context, id int64, code string) (int, string) {
	res, err := m.srv.Hub.PanelRequest(ctx, id, map[string]any{
		"op": "pricing_apply", "code": code,
	})
	if err != nil {
		if errors.Is(err, relay.ErrOffline) {
			return 0, "client went offline"
		}
		return 0, "client did not answer"
	}
	if res == nil || res.Status != http.StatusOK {
		return 0, "client rejected pricing sync"
	}
	var body struct {
		OK      bool   `json:"ok"`
		Applied int    `json:"applied"`
		Note    string `json:"note"`
	}
	if json.Unmarshal(res.Body, &body) != nil || !body.OK {
		reason := strings.TrimSpace(body.Note)
		if reason == "" {
			reason = "client rejected pricing rules"
		}
		if len(reason) > 160 {
			reason = reason[:160]
		}
		return 0, reason
	}
	return body.Applied, ""
}

func (m *pricingSyncManager) finish(op *pricingSyncOperation, status, message string) {
	m.mu.Lock()
	op.Status = status
	op.Message = message
	op.FinishedAt = time.Now().UnixMilli()
	op.UpdatedAt = op.FinishedAt
	delete(m.active, op.owner)
	m.mu.Unlock()
	time.AfterFunc(m.cfg.OperationTTL, func() {
		m.mu.Lock()
		if current := m.ops[op.ID]; current == op && op.FinishedAt > 0 {
			delete(m.ops, op.ID)
		}
		m.mu.Unlock()
	})
}

// apiPricingSync starts a one-minute scan. The result is polled through the
// status route so proxies do not time out while the panel observes accounts.
func (s *Server) apiPricingSync(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Cache-Control", "no-store")
	_, user, ok := s.requireMutation(w, r)
	if !ok {
		return
	}
	if s.PricingSync == nil {
		writeJSON(w, http.StatusServiceUnavailable, map[string]any{"message": "pricing sync unavailable", "status": http.StatusServiceUnavailable})
		return
	}
	id, err := s.PricingSync.start(user.ID)
	if err != nil {
		status := http.StatusInternalServerError
		switch {
		case errors.Is(err, errPricingSyncActive), errors.Is(err, errPricingSyncCandidates):
			status = http.StatusConflict
		case errors.Is(err, errPricingSyncTooMany):
			status = http.StatusBadRequest
		}
		writeJSON(w, status, map[string]any{"message": err.Error(), "status": status})
		return
	}
	writeJSON(w, http.StatusAccepted, map[string]any{
		"id": id, "status": "scanning", "durationMs": s.PricingSync.cfg.Duration.Milliseconds(),
	})
}

func (s *Server) apiPricingSyncStatus(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Cache-Control", "no-store")
	_, user, ok := s.requireSession(w, r)
	if !ok {
		return
	}
	if s.PricingSync == nil {
		writeJSON(w, http.StatusServiceUnavailable, map[string]any{"message": "pricing sync unavailable", "status": http.StatusServiceUnavailable})
		return
	}
	op, ok := s.PricingSync.get(user.ID, r.PathValue("id"))
	if !ok {
		writeJSON(w, http.StatusNotFound, map[string]any{"message": "pricing sync not found", "status": http.StatusNotFound})
		return
	}
	writeJSON(w, http.StatusOK, op)
}
