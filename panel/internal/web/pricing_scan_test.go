package web

import (
	"testing"
	"time"

	"gonutspanel/internal/store"
)

func scanTrack(id int64, firstAt, lastAt int64, values ...int64) *pricingScanTrack {
	return &pricingScanTrack{ID: id, Eligible: true, FirstAt: firstAt, LastAt: lastAt, Values: values}
}

func TestPricingScanSelectsSustainedGrowerOverHighFlatProfit(t *testing.T) {
	now := time.Now().UnixMilli()
	tracks := []*pricingScanTrack{
		scanTrack(1, now, now+60_000, 1000, 1000, 1000, 1000, 1000, 1000, 1000, 1000),
		scanTrack(2, now, now+60_000, 100, 100, 110, 120, 130, 140, 150, 160),
	}
	winner, reason := evaluatePricingScan(tracks, 8, 50*time.Second)
	if winner == nil || winner.ID != 2 || winner.Delta != 60 {
		t.Fatalf("winner=%+v reason=%q", winner, reason)
	}
}

func TestPricingScanRejectsSingleIntervalSpike(t *testing.T) {
	now := time.Now().UnixMilli()
	track := scanTrack(1, now, now+60_000, 100, 100, 100, 100, 100, 100, 100, 300)
	winner, _ := evaluatePricingScan([]*pricingScanTrack{track}, 8, 50*time.Second)
	if winner != nil {
		t.Fatalf("spike candidate accepted: %+v", winner)
	}
}

func TestPricingScanRejectsInsufficientSamplesAndShortSpan(t *testing.T) {
	now := time.Now().UnixMilli()
	short := scanTrack(1, now, now+60_000, 100, 110, 120, 130, 140, 150, 160)
	few := scanTrack(2, now, now+10_000, 100, 110, 120, 130, 140, 150, 160, 170)
	if winner, _ := evaluatePricingScan([]*pricingScanTrack{short}, 8, 50*time.Second); winner != nil {
		t.Fatalf("short sample set accepted: %+v", winner)
	}
	if winner, _ := evaluatePricingScan([]*pricingScanTrack{few}, 8, 50*time.Second); winner != nil {
		t.Fatalf("short time span accepted: %+v", winner)
	}
}

func TestPricingScanRejectsFlatNegativeAndMostlyNegativeTracks(t *testing.T) {
	now := time.Now().UnixMilli()
	tracks := []*pricingScanTrack{
		scanTrack(1, now, now+60_000, 100, 100, 100, 100, 100, 100, 100, 100),
		scanTrack(2, now, now+60_000, 200, 190, 180, 170, 160, 150, 140, 130),
		scanTrack(3, now, now+60_000, 100, 90, 110, 100, 120, 110, 130, 140),
	}
	for _, track := range tracks {
		if winner, _ := evaluatePricingScan([]*pricingScanTrack{track}, 8, 50*time.Second); winner != nil {
			t.Fatalf("unreliable track %d accepted: %+v", track.ID, winner)
		}
	}
}

func TestPricingScanTieUsesLowerInstallationID(t *testing.T) {
	now := time.Now().UnixMilli()
	values := []int64{100, 110, 120, 130, 140, 150, 160, 170}
	tracks := []*pricingScanTrack{scanTrack(9, now, now+60_000, values...), scanTrack(4, now, now+60_000, values...)}
	winner, _ := evaluatePricingScan(tracks, 8, 50*time.Second)
	if winner == nil || winner.ID != 4 {
		t.Fatalf("winner=%+v, want ID 4", winner)
	}
}

func TestValidPricingProfitRequiresFreshBookedOnlineData(t *testing.T) {
	now := time.Now().UnixMilli()
	profit := int64(123)
	inst := &store.Installation{
		ID: 1, Capabilities: []string{"pricing_sync"},
		Telemetry: &store.Telemetry{At: now - 5_000, Profit: &store.Interval{H1: &profit, Source: "booked"}},
	}
	if got, ok := validPricingProfit(inst, true, now, 30*time.Second); !ok || got != 123 {
		t.Fatalf("valid sample got=%d ok=%v", got, ok)
	}
	inst.Telemetry.Profit.Source = "estimated"
	if _, ok := validPricingProfit(inst, true, now, 30*time.Second); ok {
		t.Fatal("estimated profit accepted")
	}
	inst.Telemetry.Profit.Source = "booked"
	inst.Telemetry.At = now - 31_000
	if _, ok := validPricingProfit(inst, true, now, 30*time.Second); ok {
		t.Fatal("stale telemetry accepted")
	}
	inst.Telemetry.At = now
	if _, ok := validPricingProfit(inst, false, now, 30*time.Second); ok {
		t.Fatal("offline account accepted")
	}
	inst.Capabilities = nil
	if _, ok := validPricingProfit(inst, true, now, 30*time.Second); ok {
		t.Fatal("unsupported account accepted")
	}
}
