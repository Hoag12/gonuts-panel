//! Conservative one-minute pricing-scan evaluator.
//!
//! Port of `panel/internal/web/pricing_scan.go`: only sustained, non-spike
//! booked-profit growth may win. A high balance or one lucky sale is not enough.

use std::time::Duration;

use serde::Serialize;

use crate::model::Installation;

#[derive(Debug, Clone, Default)]
pub struct PricingScanTrack {
    pub id: i64,
    pub eligible: bool,
    pub first_at: i64,
    pub last_at: i64,
    pub values: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PricingScanWinner {
    #[serde(skip)]
    pub id: i64,
    pub start_profit: i64,
    pub end_profit: i64,
    pub delta: i64,
    pub samples: usize,
    pub non_negative_intervals: usize,
    pub largest_gain_pct: f64,
}

/// Chooses only sustained, non-spike-driven booked-profit growth.
pub fn evaluate_pricing_scan(
    tracks: &[PricingScanTrack],
    min_samples: usize,
    min_span: Duration,
) -> Result<PricingScanWinner, &'static str> {
    let min_span_ms = min_span.as_millis() as i64;
    let mut best: Option<PricingScanWinner> = None;
    for track in tracks {
        if !track.eligible || track.values.len() < min_samples {
            continue;
        }
        if track.last_at - track.first_at < min_span_ms {
            continue;
        }
        let Some(delta) = track
            .values
            .last()
            .and_then(|last| subtract(*last, track.values[0]))
        else {
            continue;
        };
        if delta <= 0 {
            continue;
        }
        let mut non_negative = 0usize;
        let mut largest_gain = 0i64;
        let mut rejected = false;
        for pair in track.values.windows(2) {
            let Some(change) = subtract(pair[1], pair[0]) else {
                rejected = true;
                break;
            };
            if change >= 0 {
                non_negative += 1;
            }
            if change > largest_gain {
                largest_gain = change;
            }
        }
        if rejected {
            continue;
        }
        let intervals = track.values.len() - 1;
        if non_negative < (intervals as f64 * 0.60).ceil() as usize {
            continue;
        }
        let last = track.values.len();
        if median3(
            track.values[last - 3],
            track.values[last - 2],
            track.values[last - 1],
        ) <= median3(track.values[0], track.values[1], track.values[2])
        {
            continue;
        }
        if largest_gain > delta / 5 * 4 + (delta % 5) * 4 / 5 {
            continue;
        }
        let candidate = PricingScanWinner {
            id: track.id,
            start_profit: track.values[0],
            end_profit: track.values[last - 1],
            delta,
            samples: track.values.len(),
            non_negative_intervals: non_negative,
            largest_gain_pct: largest_gain as f64 / delta as f64 * 100.0,
        };
        if best.as_ref().is_none_or(|current| {
            candidate.delta > current.delta
                || (candidate.delta == current.delta && candidate.id < current.id)
        }) {
            best = Some(candidate);
        }
    }
    best.ok_or("no account showed sustained booked profit growth during the scan")
}

fn subtract(left: i64, right: i64) -> Option<i64> {
    left.checked_sub(right)
}

fn median3(a: i64, b: i64, c: i64) -> i64 {
    a.max(b).min(b.max(c)).min(a.max(c))
}

/// Reports a fresh, booked 1h profit for a scan candidate (`validPricingProfit`).
pub fn valid_pricing_profit(
    installation: &Installation,
    online: bool,
    now_ms: i64,
    max_age: Duration,
) -> Option<i64> {
    if !online || !has_pricing_sync_capability(installation) {
        return None;
    }
    let telemetry = installation.telemetry.as_ref()?;
    let profit = telemetry.profit.as_ref()?;
    let value = profit.h1?;
    if profit.source != "booked" || telemetry.at <= 0 {
        return None;
    }
    if !(-1_000_000_000_000..=1_000_000_000_000).contains(&value) {
        return None;
    }
    let age = now_ms - telemetry.at;
    if age < -5_000 || age > max_age.as_millis() as i64 {
        return None;
    }
    Some(value)
}

/// Both capabilities are required for a scan/lift pair.
pub fn has_pricing_sync_capability(installation: &Installation) -> bool {
    let mut sync = false;
    let mut scan = false;
    for capability in installation.capabilities.as_deref().unwrap_or(&[]) {
        match capability.as_str() {
            "pricing_sync" => sync = true,
            "pricing_scan" => scan = true,
            _ => {}
        }
    }
    sync && scan
}

pub fn scan_offsets(duration: Duration, interval: Duration) -> Vec<Duration> {
    let mut offsets = vec![Duration::ZERO];
    let mut at = interval;
    while at < duration {
        offsets.push(at);
        at += interval;
    }
    offsets.push(duration);
    offsets
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn track(id: i64, values: &[i64], step_ms: i64) -> PricingScanTrack {
        PricingScanTrack {
            id,
            eligible: true,
            first_at: 0,
            last_at: step_ms * (values.len() as i64 - 1),
            values: values.to_vec(),
        }
    }

    #[test]
    fn a_sustained_grower_wins() {
        let tracks = vec![track(1, &[0, 5, 10, 15, 20, 25, 30, 35], 10_000)];
        let winner = evaluate_pricing_scan(&tracks, 8, Duration::from_secs(50)).expect("winner");
        assert_eq!(winner.id, 1);
        assert_eq!(winner.delta, 35);
        assert_eq!(winner.samples, 8);
        assert_eq!(winner.non_negative_intervals, 7);
    }

    #[test]
    fn a_single_spike_is_rejected() {
        let tracks = vec![track(1, &[0, 0, 0, 0, 0, 0, 0, 100], 10_000)];
        assert!(evaluate_pricing_scan(&tracks, 8, Duration::from_secs(50)).is_err());
    }

    #[test]
    fn flat_or_negative_profit_is_rejected() {
        assert!(
            evaluate_pricing_scan(&[track(1, &[5; 8], 10_000)], 8, Duration::from_secs(50))
                .is_err()
        );
        assert!(
            evaluate_pricing_scan(
                &[track(1, &[100, 90, 80, 70, 60, 50, 40, 30], 10_000)],
                8,
                Duration::from_secs(50)
            )
            .is_err()
        );
    }

    #[test]
    fn samples_and_span_must_be_met() {
        assert!(
            evaluate_pricing_scan(&[track(1, &[0, 5, 10], 10_000)], 8, Duration::from_secs(50))
                .is_err()
        );
        assert!(
            evaluate_pricing_scan(
                &[track(1, &[0, 5, 10, 15, 20, 25, 30, 35], 1_000)],
                8,
                Duration::from_secs(50)
            )
            .is_err()
        );
    }

    #[test]
    fn ties_pick_the_lower_installation_id() {
        let tracks = vec![
            track(2, &[0, 5, 10, 15, 20, 25, 30, 35], 10_000),
            track(1, &[0, 5, 10, 15, 20, 25, 30, 35], 10_000),
        ];
        assert_eq!(
            evaluate_pricing_scan(&tracks, 8, Duration::from_secs(50))
                .unwrap()
                .id,
            1
        );
    }

    #[test]
    fn invalid_profit_sources_and_stale_telemetry_are_rejected() {
        let mut installation = Installation {
            online: true,
            capabilities: Some(vec!["pricing_sync".into(), "pricing_scan".into()]),
            telemetry: Some(crate::model::Telemetry {
                at: 1_000,
                profit: Some(crate::model::Interval {
                    h1: Some(100),
                    h24: None,
                    source: "booked".into(),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let now = unix_millis(SystemTime::now());
        assert_eq!(
            valid_pricing_profit(&installation, true, 1_000, Duration::from_secs(30)),
            Some(100)
        );
        assert_eq!(
            valid_pricing_profit(&installation, true, 32_000, Duration::from_secs(30)),
            None
        );
        installation
            .telemetry
            .as_mut()
            .unwrap()
            .profit
            .as_mut()
            .unwrap()
            .source = "other".into();
        assert_eq!(
            valid_pricing_profit(&installation, true, now, Duration::from_secs(30)),
            None
        );
    }

    #[test]
    fn offsets_include_zero_and_the_duration() {
        let offsets = scan_offsets(Duration::from_secs(60), Duration::from_secs(5));
        assert_eq!(offsets.len(), 13);
        assert_eq!(offsets.first(), Some(&Duration::ZERO));
        assert_eq!(offsets.last(), Some(&Duration::from_secs(60)));
    }

    fn unix_millis(time: SystemTime) -> i64 {
        time.duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0)
    }
}
