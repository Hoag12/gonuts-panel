package web

import (
	"math"
	"time"

	"gonutspanel/internal/store"
)

type pricingScanTrack struct {
	ID       int64
	Eligible bool
	FirstAt  int64
	LastAt   int64
	Values   []int64
}

type pricingScanWinner struct {
	ID             int64   `json:"-"`
	StartProfit    int64   `json:"startProfit"`
	EndProfit      int64   `json:"endProfit"`
	Delta          int64   `json:"delta"`
	Samples        int     `json:"samples"`
	NonNegative    int     `json:"nonNegativeIntervals"`
	LargestGainPct float64 `json:"largestGainPct"`
}

// evaluatePricingScan chooses only sustained, non-spike-driven booked profit
// growth. A high absolute balance or one lucky sale is not enough to win.
func evaluatePricingScan(tracks []*pricingScanTrack, minSamples int, minSpan time.Duration) (*pricingScanWinner, string) {
	var best *pricingScanWinner
	for _, track := range tracks {
		if track == nil || !track.Eligible || len(track.Values) < minSamples {
			continue
		}
		if track.LastAt-track.FirstAt < minSpan.Milliseconds() {
			continue
		}
		values := track.Values
		delta, ok := subtractInt64(values[len(values)-1], values[0])
		if !ok || delta <= 0 {
			continue
		}
		nonNegative := 0
		largestGain := int64(0)
		reject := false
		for i := 1; i < len(values); i++ {
			change, ok := subtractInt64(values[i], values[i-1])
			if !ok {
				reject = true
				break
			}
			if change >= 0 {
				nonNegative++
			}
			if change > largestGain {
				largestGain = change
			}
		}
		if reject {
			continue
		}
		intervals := len(values) - 1
		if nonNegative < int(math.Ceil(float64(intervals)*0.60)) {
			continue
		}
		if median3(values[len(values)-3], values[len(values)-2], values[len(values)-1]) <=
			median3(values[0], values[1], values[2]) {
			continue
		}
		// One interval may not explain more than 80% of the net gain. Compute
		// floor(4*delta/5) without overflowing or truncating the quotient first.
		if largestGain > delta/5*4+(delta%5)*4/5 {
			continue
		}
		candidate := &pricingScanWinner{
			ID:             track.ID,
			StartProfit:    values[0],
			EndProfit:      values[len(values)-1],
			Delta:          delta,
			Samples:        len(values),
			NonNegative:    nonNegative,
			LargestGainPct: float64(largestGain) / float64(delta) * 100,
		}
		if best == nil || candidate.Delta > best.Delta || (candidate.Delta == best.Delta && candidate.ID < best.ID) {
			best = candidate
		}
	}
	if best == nil {
		return nil, "no account showed sustained booked profit growth during the scan"
	}
	return best, ""
}

func subtractInt64(a, b int64) (int64, bool) {
	const maxInt64 = int64(^uint64(0) >> 1)
	const minInt64 = -maxInt64 - 1
	if (b > 0 && a < minInt64+b) || (b < 0 && a > maxInt64+b) {
		return 0, false
	}
	return a - b, true
}

func median3(a, b, c int64) int64 {
	if a > b {
		a, b = b, a
	}
	if b > c {
		b, c = c, b
	}
	if a > b {
		a, b = b, a
	}
	return b
}

func validPricingProfit(inst *store.Installation, online bool, now int64, maxAge time.Duration) (int64, bool) {
	if inst == nil || !online || !hasPricingSyncCapability(inst) || inst.Telemetry == nil ||
		inst.Telemetry.Profit == nil || inst.Telemetry.Profit.H1 == nil ||
		inst.Telemetry.Profit.Source != "booked" || inst.Telemetry.At <= 0 {
		return 0, false
	}
	profit := *inst.Telemetry.Profit.H1
	if profit < -1_000_000_000_000 || profit > 1_000_000_000_000 {
		return 0, false
	}
	age := now - inst.Telemetry.At
	if age < -5_000 || age > maxAge.Milliseconds() {
		return 0, false
	}
	return profit, true
}
