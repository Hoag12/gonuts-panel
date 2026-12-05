//! Community Swarm store for shared market observations.
//!
//! Port of `panel/internal/swarm/hub.go`. Only prices and completed sales are
//! stored; observer account names never leave the wire parser. Community
//! credentials are stateless HMACs keyed by installation id.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::crypto::{authenticate_swarm_credential, contributor_id, swarm_credential};
use crate::error::Error;

pub const REGION: &str = "net-donut";
pub const TYPES: &[&str] = &[
    "sale",
    "ask",
    "price_level",
    "order_level",
    "order",
    "follow_trade",
    "payment",
];

const LEVEL_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_LEVELS: usize = 40;
const SALE_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SALES_MARKET: usize = 3000;
const MAX_HISTORY_ROWS: usize = 1000;
const IDEMPOTENCY_TTL: Duration = Duration::from_secs(10 * 60);

/// One sanitized observation from an upload batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Observation {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "itemKey")]
    pub item_key: String,
    #[serde(rename = "unitPrice")]
    pub unit_price: i64,
    pub total: i64,
    pub quantity: i64,
    #[serde(rename = "observedAt")]
    pub at: i64,
}

#[derive(Clone, Copy)]
struct Level {
    unit: i64,
    at: i64,
}

#[derive(Default)]
struct MarketLevels {
    asks: Vec<Level>,
    price_levels: Vec<Level>,
    orders: Vec<Level>,
    order_levels: Vec<Level>,
}

#[derive(Clone)]
struct Sale {
    id: String,
    item_key: String,
    quantity: i64,
    total: i64,
    at: i64,
}

struct Inner {
    idempotency: HashMap<String, i64>,
    markets: BTreeMap<String, MarketLevels>,
    sales: BTreeMap<String, Vec<Sale>>,
}

/// In-memory shared Swarm store.
pub struct SwarmHub {
    secret: Vec<u8>,
    inner: Mutex<Inner>,
}

impl SwarmHub {
    /// Builds a hub from the persistent signing secret. An empty secret gets a
    /// random one, matching the test-only `swarm.New`.
    pub fn new(secret: Vec<u8>) -> SwarmHub {
        let secret = if secret.is_empty() {
            let mut buffer = [0u8; 32];
            let _ = getrandom::fill(&mut buffer);
            buffer.to_vec()
        } else {
            secret
        };
        SwarmHub {
            secret,
            inner: Mutex::new(Inner {
                idempotency: HashMap::new(),
                markets: BTreeMap::new(),
                sales: BTreeMap::new(),
            }),
        }
    }

    /// Issues the installation's contributor id and community credential.
    pub fn enroll(&self, installation_id: i64) -> Result<(String, String), Error> {
        if installation_id <= 0 {
            return Err(Error::store("invalid installation"));
        }
        Ok((
            swarm_credential(&self.secret, installation_id)?,
            contributor_id(&self.secret, installation_id)?,
        ))
    }

    /// Resolves a community credential to the installation id.
    pub fn authenticate(&self, token: &str) -> Option<i64> {
        authenticate_swarm_credential(&self.secret, token)
    }

    /// Accepts an observer list only for a valid credential. Nothing is stored.
    pub fn register_accounts(&self, token: &str, _accounts: &[String]) -> bool {
        self.authenticate(token).is_some()
    }

    /// Accepts a valid credential; the client is responsible for its copy.
    pub fn unenroll(&self, token: &str) -> bool {
        self.authenticate(token).is_some()
    }

    /// Accepts one upload batch (`Observe`).
    pub fn observe(
        &self,
        token: &str,
        idempotency_key: &str,
        records: &[Observation],
        now: SystemTime,
    ) -> (usize, bool, bool) {
        let mut inner = lock(&self.inner);
        if self.authenticate(token).is_none() {
            return (0, false, false);
        }
        let now_ms = unix_millis(now);
        if !idempotency_key.is_empty() {
            if let Some(until) = inner.idempotency.get(idempotency_key)
                && now_ms < *until
            {
                return (0, true, true);
            }
            inner.idempotency.insert(
                idempotency_key.to_owned(),
                now_ms + IDEMPOTENCY_TTL.as_millis() as i64,
            );
        }
        let latest = now_ms + 5000;
        let oldest = now_ms - LEVEL_TTL.as_millis() as i64;
        let mut accepted = 0;
        for record in records {
            if !valid_key(&record.item_key)
                || record.unit_price <= 0
                || record.unit_price > 1_000_000_000_000
            {
                continue;
            }
            if record.at <= 0 || record.at > latest || record.at < oldest {
                continue;
            }
            match record.kind.as_str() {
                "ask" => add_level(&mut inner, &record.item_key, Kind::Ask, record),
                "price_level" => add_level(&mut inner, &record.item_key, Kind::PriceLevel, record),
                "order" => add_level(&mut inner, &record.item_key, Kind::Order, record),
                "order_level" => add_level(&mut inner, &record.item_key, Kind::OrderLevel, record),
                "sale" => {
                    if record.quantity <= 0
                        || record.total < record.quantity
                        || record.total > 1_000_000_000_000
                    {
                        continue;
                    }
                    add_sale(&mut inner, record);
                }
                "follow_trade" | "payment" => {}
                _ => continue,
            }
            accepted += 1;
        }
        (accepted, false, true)
    }

    /// Builds the shared market answer (`Answer`).
    pub fn answer(&self, item_key: &str, now: SystemTime) -> Value {
        let mut inner = lock(&self.inner);
        prune(&mut inner, now);
        let empty = MarketLevels::default();
        let market = inner.markets.get(item_key).unwrap_or(&empty);
        let block = |rows: &[Level], extra: Option<(&str, i64)>| -> Value {
            let rows = rows
                .iter()
                .rev()
                .map(|row| {
                    let mut value = json!({"unitPrice": row.unit, "observedAt": row.at});
                    if let Some((key, extra)) = extra {
                        value[key] = json!(extra);
                    }
                    value
                })
                .collect::<Vec<_>>();
            json!({"usability": "history", "rows": rows})
        };
        json!({
            "itemKey": item_key,
            "regionScope": REGION,
            "generatedAt": unix_millis(now),
            "ttlSeconds": 30,
            "asks": block(&market.asks, None),
            "priceLevels": block(&market.price_levels, None),
            "orders": block(&market.orders, Some(("remaining", 1))),
            "orderLevels": block(&market.order_levels, Some(("remaining", 1))),
            "followActivity": {"usability": "history", "recent": []},
        })
    }

    /// Returns the completed-sales envelope (`History`).
    pub fn history(&self, items: &[String], now: SystemTime) -> Value {
        let mut inner = lock(&self.inner);
        prune(&mut inner, now);
        let wanted: std::collections::BTreeSet<&str> = items
            .iter()
            .filter(|item| valid_key(item))
            .map(String::as_str)
            .collect();
        let now_ms = unix_millis(now);
        let since = now_ms - SALE_WINDOW.as_millis() as i64;
        let mut rows: Vec<Value> = Vec::new();
        for key in wanted {
            if let Some(sales) = inner.sales.get(key) {
                for entry in sales {
                    if entry.at < since || entry.at > now_ms || entry.quantity > 64 {
                        continue;
                    }
                    rows.push(json!({
                        "id": entry.id,
                        "itemKey": entry.item_key,
                        "quantity": entry.quantity,
                        "stack": entry.quantity,
                        "total": entry.total,
                        "unitPrice": entry.total / entry.quantity,
                        "observedAt": entry.at,
                        "provenance": {
                            "kind": "seller_receipt",
                            "ownAccount": false,
                            "independentSources": 1
                        }
                    }));
                }
            }
        }
        rows.sort_by_key(|row| std::cmp::Reverse(row["observedAt"].as_i64().unwrap_or(0)));
        let capped = rows.len() > MAX_HISTORY_ROWS;
        rows.truncate(MAX_HISTORY_ROWS);
        json!({
            "schema": 1,
            "kind": "completed_sales",
            "regionScope": REGION,
            "generatedAt": now_ms,
            "asOf": now_ms,
            "windowStart": since,
            "capped": capped,
            "rows": rows,
            "next": null,
        })
    }

    /// Number of markets with shared data.
    pub fn market_count(&self) -> usize {
        lock(&self.inner).markets.len()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Ask,
    PriceLevel,
    Order,
    OrderLevel,
}

fn add_level(inner: &mut Inner, item_key: &str, kind: Kind, record: &Observation) {
    let market = inner.markets.entry(item_key.to_owned()).or_default();
    let rows = match kind {
        Kind::Ask => &mut market.asks,
        Kind::PriceLevel => &mut market.price_levels,
        Kind::Order => &mut market.orders,
        Kind::OrderLevel => &mut market.order_levels,
    };
    rows.push(Level {
        unit: record.unit_price,
        at: record.at,
    });
    rows.sort_by_key(|row| row.at);
    if rows.len() > MAX_LEVELS {
        rows.drain(..rows.len() - MAX_LEVELS);
    }
}

fn add_sale(inner: &mut Inner, record: &Observation) {
    let id = sale_id(record);
    let rows = inner.sales.entry(record.item_key.clone()).or_default();
    if rows.iter().any(|row| row.id == id) {
        return;
    }
    rows.push(Sale {
        id,
        item_key: record.item_key.clone(),
        quantity: record.quantity,
        total: record.total,
        at: record.at,
    });
    rows.sort_by_key(|row| std::cmp::Reverse(row.at));
    rows.truncate(MAX_SALES_MARKET);
}

fn sale_id(record: &Observation) -> String {
    let digest = Sha256::digest(
        format!(
            "{}|{}|{}|{}",
            record.item_key, record.quantity, record.total, record.at
        )
        .as_bytes(),
    );
    let mut id = String::with_capacity(32);
    for byte in &digest[..16] {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

fn prune(inner: &mut Inner, now: SystemTime) {
    let now_ms = unix_millis(now);
    let cutoff = now_ms - LEVEL_TTL.as_millis() as i64;
    inner.markets.retain(|_, market| {
        trim(&mut market.asks, cutoff);
        trim(&mut market.price_levels, cutoff);
        trim(&mut market.orders, cutoff);
        trim(&mut market.order_levels, cutoff);
        !market.asks.is_empty()
            || !market.price_levels.is_empty()
            || !market.orders.is_empty()
            || !market.order_levels.is_empty()
    });
    let sale_cutoff = now_ms - SALE_WINDOW.as_millis() as i64;
    inner.sales.retain(|_, sales| {
        sales.retain(|sale| sale.at >= sale_cutoff);
        !sales.is_empty()
    });
    inner.idempotency.retain(|_, until| now_ms < *until);
}

fn trim(rows: &mut Vec<Level>, cutoff: i64) {
    rows.retain(|row| row.at >= cutoff);
    if rows.len() > MAX_LEVELS {
        rows.drain(..rows.len() - MAX_LEVELS);
    }
}

/// `^[a-z0-9_.-]+:[a-z0-9_./-]+\|[1-9][0-9]?$`
pub fn valid_key(key: &str) -> bool {
    let Some((item, stack)) = key.split_once('|') else {
        return false;
    };
    let Some((namespace, name)) = item.split_once(':') else {
        return false;
    };
    !namespace.is_empty()
        && !name.is_empty()
        && namespace
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c))
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_./-".contains(c))
        && (1..=99).contains(&stack.parse::<u32>().unwrap_or(0))
        && stack.chars().all(|c| c.is_ascii_digit())
        && !stack.starts_with('0')
}

/// `^\.?[A-Za-z0-9_]{2,20}$`
pub fn valid_account(name: &str) -> bool {
    let name = name.strip_prefix('.').unwrap_or(name);
    (2..=20).contains(&name.chars().count())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn unix_millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn now() -> SystemTime {
        SystemTime::now()
    }

    fn record(kind: &str, key: &str, unit: i64, qty: i64, at: i64) -> Observation {
        Observation {
            kind: kind.into(),
            item_key: key.into(),
            unit_price: unit,
            total: unit * qty,
            quantity: qty,
            at,
        }
    }

    #[test]
    fn credentials_are_stateless_and_validated() {
        let hub = SwarmHub::new(vec![7; 32]);
        let (credential, contributor) = hub.enroll(1).expect("enroll");
        assert!(credential.starts_with("gnc1_"));
        assert!(credential.is_ascii());
        assert!(contributor.starts_with("c_"));
        assert_eq!(hub.authenticate(&credential), Some(1));
        assert_eq!(
            SwarmHub::new(vec![7; 32]).authenticate(&credential),
            Some(1)
        );
        assert_eq!(hub.authenticate("nope"), None);
        assert!(hub.enroll(0).is_err());
    }

    #[test]
    fn observations_are_validated_and_markets_answer_newest_first() {
        let hub = SwarmHub::new(vec![1; 32]);
        let token = hub.enroll(2).expect("enroll").0;
        let milliseconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let records = vec![
            record("ask", "minecraft:diamond|64", 10, 64, milliseconds),
            record("ask", "minecraft:diamond|64", 12, 64, milliseconds + 1),
            record("sale", "minecraft:diamond|64", 20, 2, milliseconds),
            record("sale", "minecraft:diamond|64", 20, 0, milliseconds),
            record("ignore", "minecraft:diamond|64", 10, 1, milliseconds),
        ];
        let (accepted, replay, eligible) =
            hub.observe(&token, "idem-1", &records, SystemTime::now());
        assert_eq!((accepted, replay, eligible), (3, false, true));
        assert_eq!(
            hub.observe(&token, "idem-1", &records, SystemTime::now()),
            (0, true, true)
        );
        let answer = hub.answer("minecraft:diamond|64", SystemTime::now());
        assert_eq!(answer["regionScope"], REGION);
        assert_eq!(answer["asks"]["rows"].as_array().unwrap().len(), 2);
        assert_eq!(answer["asks"]["rows"][0]["unitPrice"].as_i64(), Some(12));
    }

    #[test]
    fn history_is_newest_first_and_capped_to_the_window() {
        let hub = SwarmHub::new(vec![2; 32]);
        let token = hub.enroll(3).expect("enroll").0;
        let now = SystemTime::now();
        let at = now.duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
        let records = vec![
            record("sale", "minecraft:diamond|64", 20, 2, at - 2_000),
            record("sale", "minecraft:diamond|64", 30, 1, at - 1_000),
        ];
        assert_eq!(hub.observe(&token, "", &records, now).0, 2);
        let history = hub.history(&["minecraft:diamond|64".into(), "bad".into()], now);
        let rows = history["rows"].as_array().expect("rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["unitPrice"].as_i64(), Some(30));
        assert_eq!(rows[0]["quantity"].as_i64(), Some(1));
        assert_eq!(history["schema"].as_i64(), Some(1));
    }

    #[test]
    fn keys_and_accounts_match_the_wire_patterns() {
        assert!(valid_key("minecraft:diamond|64"));
        assert!(valid_key("mod:item.name|1"));
        assert!(!valid_key("minecraft:diamond|0"));
        assert!(!valid_key("minecraft:diamond|100"));
        assert!(!valid_key("Minecraft:diamond|64"));
        assert!(valid_account("name"));
        assert!(valid_account(".Name_1"));
        assert!(!valid_account("a"));
        assert!(!valid_account("bad name"));
    }

    #[test]
    fn expired_levels_are_pruned_and_market_count_drops() {
        let hub = SwarmHub::new(vec![3; 32]);
        let token = hub.enroll(4).expect("enroll").0;
        let at = now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
        let records = vec![record("ask", "minecraft:stone|64", 5, 1, at)];
        assert_eq!(hub.observe(&token, "", &records, now()).0, 1);
        assert_eq!(hub.market_count(), 1);
        let later = now() + Duration::from_secs(31 * 60);
        let _ = hub.answer("minecraft:stone|64", later);
        assert_eq!(hub.market_count(), 0);
    }
}
