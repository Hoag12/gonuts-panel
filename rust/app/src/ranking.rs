//! Daily booked-profit hive ranking for the dashboard Swarm card.
//!
//! Port of `panel/internal/web/swarmrank.go`. A hive is a Discord account; a
//! bot is one installation whose stable Minecraft account identity is counted
//! once. Only the caller's own figures are returned, alongside ranks and counts
//! that never identify another hive.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};

use crate::model::{Installation, Telemetry};

pub const ACTIVE_WINDOW_MS: i64 = 10 * 60 * 1000;
pub const VALID_FOR_SECONDS: i64 = 60;

const SCORE_METRICS: &[&str] = &[
    "sales1",
    "profit1",
    "profit24",
    "margin",
    "revenue24",
    "revenue1",
];

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SwarmMetric {
    pub value: Value,
    pub rank: usize,
    pub of: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SwarmYou {
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit24: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sales24: Option<i64>,
    pub rank: usize,
    pub of: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<Value>,
    #[serde(skip_serializing_if = "is_zero")]
    pub score_rank: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub score_of: usize,
    pub score_metrics: usize,
    pub metrics: BTreeMap<String, SwarmMetric>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SwarmPayload {
    pub valid_for_sec: i64,
    pub generated_at: i64,
    pub hives: usize,
    pub bots: usize,
    pub you: SwarmYou,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Default)]
struct HiveAgg {
    accounts: BTreeMap<String, Telemetry>,
}

#[derive(Default)]
struct HiveValues {
    bank: Option<f64>,
    sales1: Option<f64>,
    sales24: Option<f64>,
    profit1: Option<f64>,
    profit24: Option<f64>,
    margin: Option<f64>,
    revenue1: Option<f64>,
    revenue24: Option<f64>,
}

impl HiveValues {
    fn metric(&self, key: &str) -> Option<f64> {
        match key {
            "sales1" => self.sales1,
            "profit1" => self.profit1,
            "profit24" => self.profit24,
            "margin" => self.margin,
            "revenue24" => self.revenue24,
            "revenue1" => self.revenue1,
            _ => None,
        }
    }
}

impl HiveAgg {
    fn add(&mut self, account: String, telemetry: Option<&Telemetry>, _seen: i64) {
        let Some(telemetry) = telemetry else {
            return;
        };
        let replace = self
            .accounts
            .get(&account)
            .is_none_or(|previous| telemetry.at >= previous.at);
        if replace {
            self.accounts.insert(account, telemetry.clone());
        }
    }

    fn values(&self) -> HiveValues {
        let mut bank = 0i64;
        let mut sales1 = 0i64;
        let mut sales24 = 0i64;
        let mut profit1 = 0i64;
        let mut profit24 = 0i64;
        let mut revenue1 = 0i64;
        let mut revenue24 = 0i64;
        let mut has_bank = false;
        let mut has_sales1 = false;
        let mut has_sales24 = false;
        let mut has_profit1 = false;
        let mut has_profit24 = false;
        let mut has_revenue1 = false;
        let mut has_revenue24 = false;
        for telemetry in self.accounts.values() {
            if let Some(value) = telemetry.bank {
                bank += value;
                has_bank = true;
            }
            if let Some(sales) = &telemetry.sales {
                if let Some(value) = sales.h1 {
                    sales1 += value;
                    has_sales1 = true;
                }
                if let Some(value) = sales.h24 {
                    sales24 += value;
                    has_sales24 = true;
                }
            }
            if let Some(profit) = &telemetry.profit {
                if let Some(value) = profit.h1 {
                    profit1 += value;
                    has_profit1 = true;
                }
                if let Some(value) = profit.h24 {
                    profit24 += value;
                    has_profit24 = true;
                }
            }
            if let Some(revenue) = &telemetry.revenue {
                if let Some(value) = revenue.h1 {
                    revenue1 += value;
                    has_revenue1 = true;
                }
                if let Some(value) = revenue.h24 {
                    revenue24 += value;
                    has_revenue24 = true;
                }
            }
        }
        let mut out = HiveValues {
            bank: has_bank.then_some(bank as f64),
            sales1: has_sales1.then_some(sales1 as f64),
            sales24: has_sales24.then_some(sales24 as f64),
            profit1: has_profit1.then_some(profit1 as f64),
            profit24: has_profit24.then_some(profit24 as f64),
            revenue1: has_revenue1.then_some(revenue1 as f64),
            revenue24: has_revenue24.then_some(revenue24 as f64),
            margin: None,
        };
        if let (Some(profit), Some(revenue)) = (out.profit24, out.revenue24)
            && revenue > 0.0
        {
            out.margin = Some(profit / revenue * 100.0);
        }
        out
    }
}

/// Builds the Swarm ranking from every installation the panel knows.
pub fn compute_swarm(
    installs: &BTreeMap<String, Installation>,
    you: &str,
    now: SystemTime,
) -> SwarmPayload {
    let now_ms = unix_millis(now);
    let cutoff = now_ms - ACTIVE_WINDOW_MS;
    let mut hives: BTreeMap<String, HiveAgg> = BTreeMap::new();
    for installation in installs.values() {
        if installation.discord_id.is_empty() || !installation.online {
            continue;
        }
        let seen = installation
            .telemetry
            .as_ref()
            .map(|telemetry| telemetry.at.max(installation.last_seen))
            .unwrap_or(installation.last_seen);
        if seen < cutoff {
            continue;
        }
        let account = account_identity(installation);
        hives
            .entry(installation.discord_id.clone())
            .or_default()
            .add(account, installation.telemetry.as_ref(), seen);
    }

    let keys: Vec<String> = hives.keys().cloned().collect();
    let values: Vec<HiveValues> = hives.values().map(HiveAgg::values).collect();
    let bots = hives.values().map(|hive| hive.accounts.len()).sum();

    let mut scores: Vec<Option<f64>> = vec![None; keys.len()];
    let mut counted = vec![0usize; keys.len()];
    for key in SCORE_METRICS {
        let column = column_of(&values, key);
        for index in 0..values.len() {
            let Some(percentile) = percentile(&column, values[index].metric(key)) else {
                continue;
            };
            counted[index] += 1;
            *scores[index].get_or_insert(0.0) += percentile;
        }
    }
    for (score, count) in scores.iter_mut().zip(counted.iter()) {
        if let Some(value) = score
            && *count > 0
        {
            *value = round1(*value / *count as f64);
        }
    }

    let you_index = keys.iter().position(|key| key == you);
    let you = if let Some(index) = you_index {
        let value = &values[index];
        let mut metrics = BTreeMap::new();
        for key in SCORE_METRICS {
            if let Some(metric) = value.metric(key) {
                let (rank, of) = rank_of(&column_of(&values, key), value.metric(key));
                metrics.insert(
                    (*key).to_owned(),
                    SwarmMetric {
                        value: number(metric),
                        rank,
                        of,
                    },
                );
            }
        }
        let (rank, mut of) = rank_of(&column_of(&values, "profit24"), value.profit24);
        if rank == 0 {
            of = keys.len();
        }
        let (score_rank, score_of) = if let Some(score) = scores[index] {
            rank_of(&scores, Some(score))
        } else {
            (0, 0)
        };
        SwarmYou {
            active: true,
            bank: value.bank.map(|value| value.round() as i64),
            profit24: value.profit24.map(|value| value.round() as i64),
            sales24: value.sales24.map(|value| value.round() as i64),
            rank,
            of,
            score: scores[index].map(number),
            score_rank,
            score_of,
            score_metrics: counted[index],
            metrics,
        }
    } else {
        SwarmYou {
            active: false,
            bank: None,
            profit24: None,
            sales24: None,
            rank: 0,
            of: 0,
            score: None,
            score_rank: 0,
            score_of: 0,
            score_metrics: 0,
            metrics: BTreeMap::new(),
        }
    };

    SwarmPayload {
        valid_for_sec: VALID_FOR_SECONDS,
        generated_at: now_ms,
        hives: keys.len(),
        bots,
        you,
    }
}

fn account_identity(installation: &Installation) -> String {
    if let Some(telemetry) = &installation.telemetry {
        if !telemetry.account_id.is_empty() {
            return format!("id:{}", telemetry.account_id);
        }
        if telemetry.account != "Account" && !telemetry.account.is_empty() {
            return telemetry.account.clone();
        }
    }
    format!("#{}", installation.id)
}

fn column_of(values: &[HiveValues], key: &str) -> Vec<Option<f64>> {
    values.iter().map(|value| value.metric(key)).collect()
}

fn rank_of(values: &[Option<f64>], value: Option<f64>) -> (usize, usize) {
    let Some(value) = value else {
        return (0, 0);
    };
    let mut rank = 1usize;
    let mut of = 0usize;
    for other in values {
        let Some(other) = other else {
            continue;
        };
        of += 1;
        if *other > value {
            rank += 1;
        }
    }
    (rank, of)
}

fn percentile(values: &[Option<f64>], value: Option<f64>) -> Option<f64> {
    let (rank, of) = rank_of(values, value);
    if rank == 0 || of == 0 {
        return None;
    }
    if of == 1 {
        return Some(100.0);
    }
    Some((of - rank) as f64 / (of - 1) as f64 * 100.0)
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// Go's encoding/json writes integral float64s without a decimal point.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn unix_millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Interval, Telemetry};

    #[allow(clippy::too_many_arguments)]
    fn installation(
        id: i64,
        discord_id: &str,
        account: &str,
        account_id: &str,
        seen: i64,
        bank: i64,
        profit1: i64,
        profit24: i64,
        revenue24: i64,
        sales1: i64,
        sales24: i64,
    ) -> Installation {
        Installation {
            id,
            discord_id: discord_id.into(),
            online: true,
            last_seen: seen,
            telemetry: Some(Telemetry {
                at: seen,
                account: account.into(),
                account_id: account_id.into(),
                bank: Some(bank),
                profit: Some(Interval {
                    h1: Some(profit1),
                    h24: Some(profit24),
                    source: "booked".into(),
                }),
                revenue: Some(Interval {
                    h1: Some(revenue24),
                    h24: Some(revenue24),
                    source: "booked_sales".into(),
                }),
                sales: Some(Interval {
                    h1: Some(sales1),
                    h24: Some(sales24),
                    source: String::new(),
                }),
                ..Telemetry::default()
            }),
            ..Installation::default()
        }
    }

    fn installs(items: Vec<Installation>) -> BTreeMap<String, Installation> {
        items
            .into_iter()
            .map(|item| (item.id.to_string(), item))
            .collect()
    }

    #[test]
    fn ranks_and_scores_match_the_go_example() {
        let now = SystemTime::now();
        let at = unix_millis(now);
        let map = installs(vec![
            installation(1, "A", "a1", "", at, 100, 20, 200, 1000, 1000, 50),
            installation(2, "B", "b1", "", at, 50, 10, 400, 2000, 2000, 80),
            installation(3, "C", "c1", "", at, 200, 30, 100, 500, 500, 500),
        ]);
        let rank = compute_swarm(&map, "A", now);
        assert_eq!((rank.hives, rank.bots), (3, 3));
        assert_eq!((rank.you.rank, rank.you.of), (2, 3));
        assert_eq!(rank.you.bank, Some(100));
        assert_eq!(rank.you.profit24, Some(200));
        assert_eq!(rank.you.score.as_ref().and_then(Value::as_f64), Some(58.3));
        assert_eq!(
            (
                rank.you.score_rank,
                rank.you.score_of,
                rank.you.score_metrics
            ),
            (2, 3, 6)
        );
        assert_eq!(rank.you.metrics["margin"].rank, 1);
    }

    #[test]
    fn one_reporting_hive_scores_one_hundred() {
        let now = SystemTime::now();
        let at = unix_millis(now);
        let map = installs(vec![installation(
            1, "A", "a1", "", at, 100, 20, 200, 1000, 1000, 50,
        )]);
        let rank = compute_swarm(&map, "A", now);
        assert_eq!(rank.you.rank, 1);
        assert_eq!(rank.you.of, 1);
        assert_eq!(rank.you.score.as_ref().and_then(Value::as_f64), Some(100.0));
    }

    #[test]
    fn masked_legacy_accounts_are_not_collapsed_and_stale_offline_are_ignored() {
        let now = SystemTime::now();
        let at = unix_millis(now);
        let mut first = installation(1, "A", "Account", "", at, 10, 1, 2, 100, 100, 1);
        let second = installation(2, "A", "Account", "", at, 20, 2, 3, 200, 200, 2);
        let mut stale = installation(
            3,
            "B",
            "b",
            "",
            at - ACTIVE_WINDOW_MS - 1,
            99,
            9,
            9,
            9,
            9,
            9,
        );
        stale.online = true;
        let mut offline = installation(4, "C", "c", "", at, 99, 9, 9, 9, 9, 9);
        offline.online = false;
        let mut pseudonymous = installation(
            5,
            "A",
            "Account",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            at,
            1,
            0,
            0,
            0,
            0,
            0,
        );
        pseudonymous.telemetry.as_mut().unwrap().profit = None;
        pseudonymous.telemetry.as_mut().unwrap().revenue = None;
        pseudonymous.telemetry.as_mut().unwrap().sales = None;
        first.telemetry.as_mut().unwrap().account = "Account".into();
        let map = installs(vec![first, second, stale, offline, pseudonymous]);
        let rank = compute_swarm(&map, "A", now);
        assert_eq!(rank.hives, 1);
        assert_eq!(rank.bots, 3);
        assert_eq!(rank.you.bank, Some(31));
    }

    #[test]
    fn unknown_callers_are_inactive() {
        let now = SystemTime::now();
        let at = unix_millis(now);
        let map = installs(vec![installation(
            1, "A", "a", "", at, 10, 1, 2, 100, 100, 1,
        )]);
        let rank = compute_swarm(&map, "Z", now);
        assert!(!rank.you.active);
        assert!(rank.you.metrics.is_empty());
        assert_eq!(rank.hives, 1);
    }
}
