//! Telemetry validation and pairing helpers shared by the relay and HTTP API.
//!
//! A port of `panel/internal/relay/protocol.go`: telemetry is hostile input, so
//! every string is truncated, every number clamped, and values that resemble
//! credentials or local paths are refused.

use serde_json::{Map, Value, json};

use crate::model::{Controls, Interval, Swarm, Telemetry};

pub const MAX_TELEMETRY_BYTES: usize = 32_768;
pub const MAX_COUNT: i64 = 1_000_000;
pub const MAX_MONEY: i64 = 1_000_000_000_000;
pub const MAX_ACCOUNT_LEN: usize = 48;
pub const MAX_TEXT_LEN: usize = 160;
pub const MAX_BUILD_LEN: usize = 60;
pub const MAX_MASCOT_LEN: usize = 16;
pub const MAX_SOURCE_LEN: usize = 16;
pub const MAX_CAPABILITIES: usize = 32;

const STATES: &[&str] = &[
    "SCANNING",
    "BID_DESK",
    "PREPARING_LIST",
    "LISTING",
    "MONITORING",
    "COOLDOWN",
    "PAUSED",
    "STOPPED",
    "IDLE",
    "BUYING",
    "REPRICING",
    "RECOVERING",
    "EVADING",
];

const SENSITIVE_FRAGMENTS: &[&str] = &["C:\\", "/home/", "/Users/", "gni1_", "dbay_", "Bearer "];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryError {
    Invalid,
    Sensitive,
    TooLarge,
}

impl std::fmt::Display for TelemetryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            TelemetryError::Invalid => "relay: invalid telemetry frame",
            TelemetryError::Sensitive => "relay: telemetry contains sensitive data",
            TelemetryError::TooLarge => "relay: telemetry frame exceeds 32768 bytes",
        })
    }
}

impl std::error::Error for TelemetryError {}

/// Validates and clamps one telemetry frame (`relay.ParseTelemetry`).
pub fn parse_telemetry(raw: &[u8]) -> Result<Telemetry, TelemetryError> {
    if raw.len() > MAX_TELEMETRY_BYTES {
        return Err(TelemetryError::TooLarge);
    }
    let value: Value = serde_json::from_slice(raw).map_err(|_| TelemetryError::Invalid)?;
    let Value::Object(fields) = value else {
        return Err(TelemetryError::Invalid);
    };

    let mut telemetry = Telemetry::default();
    if let Some(at) = int_value(&fields, "at")? {
        telemetry.at = at;
    }

    let state = string_value(&fields, "state")?.unwrap_or_default();
    telemetry.state = if STATES.contains(&state.as_str()) {
        state
    } else {
        "UNKNOWN".into()
    };

    telemetry.account = truncate(
        &string_value(&fields, "account")?.unwrap_or_default(),
        MAX_ACCOUNT_LEN,
    );

    if let Some(account_id) = string_value(&fields, "accountId")?
        && !account_id.is_empty()
    {
        if !valid_account_id(&account_id) {
            return Err(TelemetryError::Invalid);
        }
        telemetry.account_id = account_id;
    }

    telemetry.detail = truncate(
        &string_value(&fields, "detail")?.unwrap_or_default(),
        MAX_TEXT_LEN,
    );
    telemetry.build = truncate(
        &string_value(&fields, "build")?.unwrap_or_default(),
        MAX_BUILD_LEN,
    );
    telemetry.last_action = truncate(
        &string_value(&fields, "lastAction")?.unwrap_or_default(),
        MAX_TEXT_LEN,
    );
    if let Some(at) = int_value(&fields, "lastActionAt")? {
        telemetry.last_action_at = at;
    }
    telemetry.mascot_face = truncate(
        &string_value(&fields, "mascotFace")?.unwrap_or_default(),
        MAX_MASCOT_LEN,
    );

    if let Some(value) = int_value(&fields, "listed")? {
        telemetry.listed = clamp(value, 0, MAX_COUNT);
    }
    if let Some(value) = int_value(&fields, "slots")? {
        telemetry.slots = clamp(value, 0, MAX_COUNT);
    }
    if let Some(value) = int_value(&fields, "trades")? {
        telemetry.trades = clamp(value, 0, MAX_COUNT);
    }
    if let Some(value) = int_value(&fields, "bank")? {
        telemetry.bank = Some(clamp(value, -MAX_MONEY, MAX_MONEY));
    }

    telemetry.profit = interval(&fields, "profit", true)?;
    telemetry.revenue = interval(&fields, "revenue", true)?;
    telemetry.sales = interval(&fields, "sales", false)?;
    telemetry.purchases = interval(&fields, "purchases", false)?;
    telemetry.listings = interval(&fields, "listings", false)?;
    telemetry.reprices = interval(&fields, "reprices", false)?;

    if let Some(swarm) = object(&fields, "swarm")? {
        telemetry.swarm = Some(Swarm {
            enabled: bool_value(swarm, "enabled"),
            guidance_enabled: bool_value(swarm, "guidanceEnabled"),
            eligible: bool_value(swarm, "eligible"),
        });
    }
    if let Some(controls) = object(&fields, "controls")? {
        telemetry.controls = Some(Controls {
            pause: bool_value(controls, "pause"),
            resume: bool_value(controls, "resume"),
            snapshot: bool_value(controls, "snapshot"),
        });
    }

    if sensitive(&telemetry.account)
        || sensitive(&telemetry.detail)
        || sensitive(&telemetry.last_action)
    {
        return Err(TelemetryError::Sensitive);
    }
    Ok(telemetry)
}

/// Validates a pairing name; empty is valid and the store uses its default.
pub fn valid_name(name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() {
        return true;
    }
    let count = name.chars().count();
    count <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " _().-".contains(c))
        && !sensitive(name)
}

/// Validates a client build string.
pub fn valid_build(build: &str) -> bool {
    build.len() <= 60
        && build
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".+_-".contains(c))
}

/// Validates a hive label.
pub fn valid_hive(hive: &str) -> bool {
    hive.len() <= 64
        && hive
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
}

/// Validates a bounded list of capability names; unknown names are tolerated.
pub fn valid_caps(caps: &[String]) -> bool {
    caps.len() <= MAX_CAPABILITIES
        && caps.iter().all(|cap| {
            !cap.is_empty()
                && cap.len() <= 32
                && cap.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        })
}

/// The one-time credential response for a successful pairing.
pub fn pair_response(base: &str, id: i64, credential: &str, name: &str) -> Value {
    let base = base.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_owned()
    };
    json!({
        "installationId": id,
        "credential": credential,
        "name": name,
        "protocol": 1,
        "wsUrl": format!("{ws_base}/dashboard/ws/client"),
        "checkUrl": format!("{base}/dashboard/api/client/check"),
        "heartbeatSeconds": 20,
        "telemetryMinIntervalMs": 1000,
        "maxMessageBytes": MAX_TELEMETRY_BYTES,
    })
}

fn interval(
    fields: &Map<String, Value>,
    key: &str,
    money: bool,
) -> Result<Option<Interval>, TelemetryError> {
    let Some(map) = object(fields, key)? else {
        return Ok(None);
    };
    let (low, high) = if money {
        (-MAX_MONEY, MAX_MONEY)
    } else {
        (0, MAX_COUNT)
    };
    let mut interval = Interval::default();
    if let Some(value) = int_value(map, "h1")? {
        interval.h1 = Some(clamp(value, low, high));
    }
    if let Some(value) = int_value(map, "h24")? {
        interval.h24 = Some(clamp(value, low, high));
    }
    if (key == "profit" || key == "revenue")
        && let Some(source) = string_value(map, "source")?
    {
        interval.source = truncate(&source, MAX_SOURCE_LEN);
    }
    Ok(Some(interval))
}

fn object<'a>(
    fields: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Map<String, Value>>, TelemetryError> {
    match fields.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(TelemetryError::Invalid),
    }
}

fn string_value(fields: &Map<String, Value>, key: &str) -> Result<Option<String>, TelemetryError> {
    match fields.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(TelemetryError::Invalid),
    }
}

fn bool_value(fields: &Map<String, Value>, key: &str) -> bool {
    matches!(fields.get(key), Some(Value::Bool(true)))
}

fn int_value(fields: &Map<String, Value>, key: &str) -> Result<Option<i64>, TelemetryError> {
    let Some(value) = fields.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(number) = value.as_number() else {
        return Err(TelemetryError::Invalid);
    };
    if let Some(integer) = number.as_i64() {
        return Ok(Some(integer));
    }
    let Some(float) = number.as_f64() else {
        return Err(TelemetryError::Invalid);
    };
    if !float.is_finite() {
        return Err(TelemetryError::Invalid);
    }
    let float = float.clamp(-9e15, 9e15);
    Ok(Some(float as i64))
}

fn clamp(value: i64, low: i64, high: i64) -> i64 {
    value.clamp(low, high)
}

pub(crate) fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_owned();
    }
    value.chars().take(max).collect()
}

pub(crate) fn sensitive(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    if SENSITIVE_FRAGMENTS
        .iter()
        .any(|fragment| value.contains(fragment))
    {
        return true;
    }
    let mut run = 0usize;
    for character in value.chars() {
        if character.is_ascii_alphanumeric() || "+/=_-".contains(character) {
            run += 1;
            if run >= 40 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

fn valid_account_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_clamps_a_full_frame() {
        let frame = br#"{
            "at": 1700000000000,
            "state": "BUYING",
            "account": "Account",
            "accountId": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "listed": 9000000,
            "slots": -3,
            "bank": 10000000000000,
            "trades": 4,
            "profit": {"h1": 5, "h24": -6, "source": "booked"},
            "revenue": {"h1": 7, "source": "booked_sales"},
            "sales": {"h1": 8, "h24": 9},
            "purchases": {"h1": 1},
            "listings": {"h24": 2},
            "reprices": {"h1": 3},
            "build": "1.2.3",
            "lastAction": "listed",
            "mascotFace": "wink",
            "swarm": {"enabled": true, "guidanceEnabled": false, "eligible": true},
            "controls": {"pause": true, "resume": false, "snapshot": true},
            "unknown": {"ignored": true}
        }"#;
        let telemetry = parse_telemetry(frame).expect("frame");
        assert_eq!(telemetry.at, 1_700_000_000_000);
        assert_eq!(telemetry.state, "BUYING");
        assert_eq!(telemetry.listed, MAX_COUNT);
        assert_eq!(telemetry.slots, 0);
        assert_eq!(telemetry.bank, Some(MAX_MONEY));
        assert_eq!(telemetry.profit.as_ref().and_then(|i| i.h24), Some(-6));
        assert_eq!(
            telemetry.profit.as_ref().map(|i| i.source.as_str()),
            Some("booked")
        );
        assert!(telemetry.controls.expect("controls").pause);
    }

    #[test]
    fn unknown_state_becomes_unknown_and_null_is_absent() {
        let telemetry =
            parse_telemetry(br#"{"state":"NEW","account":null,"bank":null}"#).expect("frame");
        assert_eq!(telemetry.state, "UNKNOWN");
        assert_eq!(telemetry.account, "");
        assert_eq!(telemetry.bank, None);
    }

    #[test]
    fn bad_account_id_and_types_are_rejected() {
        for frame in [
            br#"{"accountId":"ABC"}"#.as_slice(),
            br#"{"listed":"3"}"#.as_slice(),
            br#"{"profit":[]}"#.as_slice(),
            b"null".as_slice(),
        ] {
            assert!(matches!(
                parse_telemetry(frame),
                Err(TelemetryError::Invalid)
            ));
        }
    }

    #[test]
    fn sensitive_values_and_paths_are_refused_after_truncation() {
        let frame = br#"{"detail":"Bearer abcdefghijklmnopqrstuvwxyz0123456789abcd"}"#;
        assert!(matches!(
            parse_telemetry(frame),
            Err(TelemetryError::Sensitive)
        ));
        let path = br#"{"lastAction":"C:\\Users\\name\\config"}"#;
        assert!(matches!(
            parse_telemetry(path),
            Err(TelemetryError::Sensitive)
        ));
    }

    #[test]
    fn truncation_counts_characters_not_bytes() {
        let account = "é".repeat(60);
        let frame = serde_json::json!({"account": account}).to_string();
        let telemetry = parse_telemetry(frame.as_bytes()).expect("frame");
        assert_eq!(telemetry.account.chars().count(), MAX_ACCOUNT_LEN);
    }

    #[test]
    fn validators_match_the_go_patterns() {
        assert!(valid_name("Bot Name (1).-"));
        assert!(!valid_name("Bot/Name"));
        assert!(valid_build(""));
        assert!(valid_build("1.2.3+build"));
        assert!(!valid_build("bad build"));
        assert!(valid_hive("Hive_one-2"));
        assert!(!valid_hive("bad hive"));
        assert!(valid_caps(&["panel".into(), "pricing_sync".into()]));
        assert!(!valid_caps(&["BAD".into()]));
        assert!(!valid_caps(&vec!["a".into(); MAX_CAPABILITIES + 1]));
    }

    #[test]
    fn pair_response_matches_the_wire_shape() {
        let value = pair_response("https://panel.example/", 7, "gni1_secret", "Bot");
        assert_eq!(value["installationId"].as_i64(), Some(7));
        assert_eq!(
            value["wsUrl"].as_str(),
            Some("wss://panel.example/dashboard/ws/client")
        );
        assert_eq!(
            value["checkUrl"].as_str(),
            Some("https://panel.example/dashboard/api/client/check")
        );
        assert_eq!(value["protocol"].as_i64(), Some(1));
        assert_eq!(value["maxMessageBytes"].as_u64(), Some(32768));
    }
}
