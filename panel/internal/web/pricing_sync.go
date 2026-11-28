package web

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"regexp"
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

var pricingCodePattern = regexp.MustCompile(`^DB1-[A-Z2-7]+(?:-[A-Z2-7]+)*$`)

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

type pricingSyncResponse struct {
	Source  pricingSyncSourceView   `json:"source"`
	Targets []pricingSyncTargetView `json:"targets"`
}

// pricingSyncSource picks the highest fresh 1-hour profit among online owned
// installations. The lower ID wins a tie so the same state always picks the
// same source.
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
	if source == nil {
		return nil, nil
	}
	targets := make([]*store.Installation, 0, len(installs))
	for _, inst := range installs {
		if inst != nil && inst.ID != source.ID {
			targets = append(targets, inst)
		}
	}
	return source, targets
}

func hasPricingSyncCapability(inst *store.Installation) bool {
	if inst == nil {
		return false
	}
	for _, capability := range inst.Capabilities {
		if capability == "pricing_sync" {
			return true
		}
	}
	return false
}

// apiPricingSync exports pricing rules from the highest-1h-profit online
// account and applies them to every other online account owned by the caller.
// Pricing payloads stay in memory for this request and are never persisted or
// logged by the panel.
func (s *Server) apiPricingSync(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Cache-Control", "no-store")
	_, user, ok := s.requireMutation(w, r)
	if !ok {
		return
	}

	installs := s.Store.InstallationsFor(user.ID)
	source, targets := pricingSyncSource(installs, s.Hub.Online)
	if source == nil {
		writeJSON(w, http.StatusConflict, map[string]any{
			"message": "no online account has 1-hour profit data",
			"status":  http.StatusConflict,
		})
		return
	}
	if !hasPricingSyncCapability(source) {
		writeJSON(w, http.StatusConflict, map[string]any{
			"message": "the highest-profit account needs the updated mod for pricing sync",
			"status":  http.StatusConflict,
		})
		return
	}

	results := make([]pricingSyncTargetView, len(targets))
	eligible := make([]int, 0, len(targets))
	for i, inst := range targets {
		results[i] = pricingSyncTargetView{ID: inst.ID, Name: inst.Name}
		switch {
		case !s.Hub.Online(inst.ID):
			results[i].Status = "offline"
		case !hasPricingSyncCapability(inst):
			results[i].Status = "unsupported"
		default:
			results[i].Status = "pending"
			eligible = append(eligible, i)
		}
	}
	if len(eligible) == 0 {
		writeJSON(w, http.StatusConflict, map[string]any{
			"message": "no other online account supports pricing sync",
			"status":  http.StatusConflict,
		})
		return
	}
	if len(eligible) > maxPricingSyncTargets {
		writeJSON(w, http.StatusBadRequest, map[string]any{
			"message": "pricing sync is limited to 20 target accounts",
			"status":  http.StatusBadRequest,
		})
		return
	}

	// Charge the same per-user command budget for the export and every apply
	// before dispatching anything, so a batch cannot bypass command limits.
	now := time.Now()
	for i := 0; i <= len(eligible); i++ {
		if !s.CommandLimiter.allow("command:"+user.ID, now) {
			writeJSON(w, http.StatusTooManyRequests, map[string]any{
				"message": "too many commands",
				"status":  http.StatusTooManyRequests,
			})
			return
		}
	}

	ctx, cancel := context.WithTimeout(r.Context(), 30*time.Second)
	defer cancel()
	exported, err := s.Hub.PanelRequest(ctx, source.ID, map[string]any{
		"op": "data", "name": "pricingcode",
	})
	if err != nil || exported == nil || exported.Status != http.StatusOK {
		writeJSON(w, http.StatusBadGateway, map[string]any{
			"message": "could not export pricing rules from the source account",
			"status":  http.StatusBadGateway,
		})
		return
	}
	var exportBody struct {
		OK   bool   `json:"ok"`
		Code string `json:"code"`
	}
	if json.Unmarshal(exported.Body, &exportBody) != nil || !exportBody.OK ||
		len(exportBody.Code) > maxPricingCodeLength || !pricingCodePattern.MatchString(exportBody.Code) {
		writeJSON(w, http.StatusBadGateway, map[string]any{
			"message": "the source account returned invalid pricing rules",
			"status":  http.StatusBadGateway,
		})
		return
	}

	var wg sync.WaitGroup
	wg.Add(len(eligible))
	for _, index := range eligible {
		index := index
		inst := targets[index]
		go func() {
			defer wg.Done()
			applied, reason := s.applyPricingRules(ctx, inst.ID, exportBody.Code)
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

	profit := *source.Telemetry.Profit.H1
	writeJSON(w, http.StatusOK, pricingSyncResponse{
		Source:  pricingSyncSourceView{ID: source.ID, Name: source.Name, Profit1H: &profit},
		Targets: results,
	})
}

func (s *Server) applyPricingRules(ctx context.Context, id int64, code string) (int, string) {
	res, err := s.Hub.PanelRequest(ctx, id, map[string]any{
		"op": "change", "name": "pricingcode",
		"form": map[string]any{"code": code},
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
