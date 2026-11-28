package webassets

import (
	"regexp"
	"strings"
	"testing"
)

func TestDashboardPricingSyncControlsArePresent(t *testing.T) {
	page, err := FS.ReadFile("dashboard.html")
	if err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"hiveSyncPricing", "hiveSyncResults"} {
		if !strings.Contains(string(page), `id="`+id+`"`) {
			t.Errorf("dashboard.html lacks pricing sync node %q", id)
		}
	}
	script, err := FS.ReadFile("assets/dashboard.js")
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{"function pricingEligible", "pricing_scan", "/dashboard/api/sync/pricing/", "pollPricingSync", "hiveSyncResults"} {
		if !strings.Contains(string(script), want) {
			t.Errorf("dashboard.js lacks pricing scan wiring %q", want)
		}
	}
	if strings.Contains(string(script), "function pricingSource") {
		t.Error("dashboard.js still uses the removed instant source picker")
	}
}

// TestHiddenAttributeIsHonored is a static guard for the dashboard's
// hidden-toggled nodes. .modal sets display:grid and .hive-overview sets display:flex,
// both of which outrank the UA [hidden] rule, so without an explicit [hidden]
// override the pairing overlay renders on load, covers the page, and ignores
// every hidden toggle. Browser rendering is verified separately.
func TestHiddenAttributeIsHonored(t *testing.T) {
	css, err := FS.ReadFile("assets/dashboard.css")
	if err != nil {
		t.Fatalf("read embedded dashboard.css: %v", err)
	}
	override := regexp.MustCompile(`(?s)\[hidden\]\s*\{\s*display\s*:\s*none\s*!important\s*;?\s*\}`)
	if !override.Match(css) {
		t.Fatal("dashboard.css lacks a `[hidden] { display:none !important; }` override")
	}

	page, err := FS.ReadFile("dashboard.html")
	if err != nil {
		t.Fatalf("read embedded dashboard.html: %v", err)
	}
	for _, id := range []string{"modal", "hiveOverview", "empty", "toast"} {
		hidden := regexp.MustCompile(`(?s)<[a-z]+[^>]*\sid="` + id + `"[^>]*\shidden\b`)
		if !hidden.Match(page) {
			t.Errorf("dashboard.html node id=%q is not hidden by default", id)
		}
	}
}
