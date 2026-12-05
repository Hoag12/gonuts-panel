//! Persistent panel state models.
//!
//! A direct port of the state schema in `panel/internal/store/store.go`: the
//! same JSON field names and declaration order, Go's `omitempty` rules, and
//! Go's tolerance for absent fields (they decode as zero values). Maps are
//! `BTreeMap`s so serialization sorts keys exactly like `encoding/json`.
//!
//! These are data models only. Persistence, validation, and domain methods
//! belong to the store built on top of them.

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// Omission rule for Go's `json:",omitempty"` on a plain `int64`: only the
/// zero value is omitted, unlike a pointer, where `0` is still emitted.
fn is_zero(value: &i64) -> bool {
    *value == 0
}

/// Decodes one state map, treating a `null` entry as absent (`null` map
/// itself as empty).
///
/// Go decodes `null` map entries as nil pointers and `State.ensure` prunes
/// them; `null` maps become nil and are filled with empty maps. Rejecting a
/// whole file for that would be stricter than the original panel.
fn deserialize_map<'de, D, V>(deserializer: D) -> Result<BTreeMap<String, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct MapVisitor<V>(PhantomData<V>);

    impl<'de, V: Deserialize<'de>> Visitor<'de> for MapVisitor<V> {
        type Value = BTreeMap<String, V>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object or null")
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(BTreeMap::new())
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(BTreeMap::new())
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_map(self)
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut entries = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, Option<V>>()? {
                if let Some(value) = value {
                    entries.insert(key, value);
                }
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_any(MapVisitor(PhantomData))
}

/// One Discord user known to the panel (`store.User`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct User {
    pub id: String,
    pub username: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub global_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub avatar: String,
    pub created_at: i64,
}

/// One browser session, keyed by the hash of its cookie token (`store.Session`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Session {
    pub discord_id: String,
    pub csrf: String,
    pub created_at: i64,
    pub expires_at: i64,
}

/// One one-shot pairing code (`store.Code`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Code {
    pub discord_id: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub attempts: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub used_at: i64,
}

/// A metric over the last hour and day (`store.Interval`).
///
/// The `h1`/`h24` values are Go `*int64`: `None` is omitted, while `Some(0)`
/// is serialized as `0`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Interval {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h1: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h24: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
}

/// Swarm participation flags reported by a client (`store.Swarm`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Swarm {
    pub enabled: bool,
    pub guidance_enabled: bool,
    pub eligible: bool,
}

/// Control actions a client offers (`store.Controls`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Controls {
    pub pause: bool,
    pub resume: bool,
    pub snapshot: bool,
}

/// The last validated telemetry frame of an installation (`store.Telemetry`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Telemetry {
    pub at: i64,
    pub state: String,
    pub detail: String,
    pub account: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub account_id: String,
    pub listed: i64,
    pub slots: i64,
    /// Go `*int64`: omitted when absent, emitted as `0` when explicitly zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank: Option<i64>,
    pub trades: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit: Option<Interval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revenue: Option<Interval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sales: Option<Interval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purchases: Option<Interval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listings: Option<Interval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reprices: Option<Interval>,
    pub build: String,
    pub last_action: String,
    pub last_action_at: i64,
    pub mascot_face: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swarm: Option<Swarm>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controls: Option<Controls>,
}

/// One paired client installation (`store.Installation`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Installation {
    pub id: i64,
    pub discord_id: String,
    pub name: String,
    pub build: String,
    pub hive: String,
    /// Go `[]string`: always emitted, as `null` for a nil slice or `[]` for an
    /// empty one. `None` preserves the nil form so a re-encode stays exact.
    pub capabilities: Option<Vec<String>>,
    pub credential_hash: String,
    pub created_at: i64,
    pub last_seen: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<Telemetry>,
    pub online: bool,
}

/// One queued or delivered client command (`store.Command`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Command {
    pub id: String,
    pub installation_id: i64,
    pub discord_id: String,
    pub command: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// One in-flight authorization-code sign-in (`store.OAuthState`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OAuthState {
    pub verifier: String,
    pub expires_at: i64,
}

/// The whole persisted panel state (`store.State`).
///
/// The mandatory maps are always emitted (Go fills nil maps with empty ones
/// before saving), while `oauthStates` is omitted when empty. Keys serialize in
/// sorted order because every map is a `BTreeMap`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct State {
    #[serde(deserialize_with = "deserialize_map")]
    pub users: BTreeMap<String, User>,
    #[serde(deserialize_with = "deserialize_map")]
    pub sessions: BTreeMap<String, Session>,
    #[serde(deserialize_with = "deserialize_map")]
    pub codes: BTreeMap<String, Code>,
    #[serde(deserialize_with = "deserialize_map")]
    pub installations: BTreeMap<String, Installation>,
    #[serde(deserialize_with = "deserialize_map")]
    pub commands: BTreeMap<String, Command>,
    #[serde(
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "deserialize_map"
    )]
    pub oauth_states: BTreeMap<String, OAuthState>,
    pub next_installation_id: i64,
}

impl State {
    /// Deep copy of the whole state without the in-flight OAuth entries.
    ///
    /// This mirrors Go's `Store.State()`: OAuth sign-in state is intentionally
    /// absent from the diagnostic/tests view, even though it is persisted in
    /// the file. The copy owns every map, string, capability list, and nested
    /// telemetry pointer, so a caller can never mutate the store's internals.
    pub fn view(&self) -> State {
        let mut view = self.clone();
        view.oauth_states.clear();
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn current_fixture() -> &'static str {
        include_str!("../tests/fixtures/state/current.json")
    }

    fn legacy_fixture() -> &'static str {
        include_str!("../tests/fixtures/state/legacy.json")
    }

    fn pretty(state: &State) -> String {
        serde_json::to_string_pretty(state).expect("state serializes")
    }

    #[test]
    fn current_fixture_round_trips_byte_for_byte() {
        let fixture = current_fixture();
        let state: State = serde_json::from_str(fixture).expect("current fixture decodes");

        assert_eq!(state.users.len(), 2);
        assert_eq!(state.sessions.len(), 1);
        assert_eq!(state.codes.len(), 1);
        assert_eq!(state.installations.len(), 3);
        assert_eq!(state.commands.len(), 1);
        assert!(state.oauth_states.is_empty());
        assert_eq!(state.next_installation_id, 4);
        assert_eq!(
            state.users.get("local").expect("local user").global_name,
            "Local Operator"
        );
        assert_eq!(
            state
                .installations
                .get("3")
                .expect("third installation")
                .hive,
            ""
        );
        assert_eq!(
            state
                .installations
                .get("3")
                .expect("third installation")
                .capabilities,
            Some(Vec::new())
        );

        // The store appends the trailing newline itself (3A2), so the model's
        // pretty output must equal the fixture without its final newline.
        let encoded = format!("{}\n", pretty(&state));
        assert!(
            encoded == fixture,
            "pretty re-encode does not match the fixture byte for byte"
        );

        let reparsed: State = serde_json::from_str(&encoded).expect("re-encode decodes");
        assert!(reparsed == state);
    }

    #[test]
    fn legacy_fixture_without_account_id_decodes_and_omits_it() {
        let state: State = serde_json::from_str(legacy_fixture()).expect("legacy fixture decodes");
        let installation = state.installations.get("1").expect("legacy installation");
        let telemetry = installation.telemetry.as_ref().expect("legacy telemetry");

        assert_eq!(telemetry.account, "Legacy Operator");
        assert_eq!(telemetry.account_id, "");
        assert!(telemetry.bank.is_some());
        assert!(telemetry.swarm.is_none());
        assert!(telemetry.controls.is_none());

        let encoded = pretty(&state);
        assert!(
            !encoded.contains("accountId"),
            "an empty accountId must be omitted like Go's omitempty"
        );
        let reparsed: State = serde_json::from_str(&encoded).expect("re-encode decodes");
        assert!(reparsed == state);
    }

    #[test]
    fn required_fields_keep_their_go_names_and_order() {
        // serde_json's `Value` sorts object keys, so declaration order is
        // asserted on the pretty string, which preserves struct field order.
        let state = pretty(&State::default());
        let mut previous = 0;
        for key in [
            "\"users\":",
            "\"sessions\":",
            "\"codes\":",
            "\"installations\":",
            "\"commands\":",
            "\"nextInstallationId\":",
        ] {
            let at = state.find(key).unwrap_or_else(|| panic!("{key} missing"));
            assert!(at >= previous, "{key} out of order");
            previous = at;
        }

        let telemetry = serde_json::to_string(&Telemetry::default()).expect("telemetry");
        let mut previous = 0;
        for key in [
            "\"at\":",
            "\"state\":",
            "\"detail\":",
            "\"account\":",
            "\"listed\":",
            "\"slots\":",
            "\"trades\":",
            "\"build\":",
            "\"lastAction\":",
            "\"lastActionAt\":",
            "\"mascotFace\":",
        ] {
            let at = telemetry
                .find(key)
                .unwrap_or_else(|| panic!("{key} missing"));
            assert!(at >= previous, "{key} out of order");
            previous = at;
        }
    }

    #[test]
    fn optional_fields_null_and_pointer_zero_behavior_matches_go() {
        let telemetry: Telemetry = serde_json::from_value(json!({
            "account": "Operator",
            "accountId": "",
            "bank": null,
            "profit": null,
            "swarm": null,
            "controls": {"pause": true},
        }))
        .expect("null optionals decode");

        assert_eq!(telemetry.account_id, "");
        assert!(telemetry.bank.is_none());
        assert!(telemetry.profit.is_none());
        assert!(telemetry.swarm.is_none());
        assert!(
            telemetry.controls
                == Some(Controls {
                    pause: true,
                    ..Controls::default()
                })
        );

        // A nil pointer is omitted; an explicitly zero pointer is emitted as 0.
        telemetry_with(&telemetry, &["bank", "profit", "swarm", "accountId"]);
        let zero = Telemetry {
            bank: Some(0),
            profit: Some(Interval {
                h1: Some(0),
                ..Interval::default()
            }),
            ..Telemetry::default()
        };
        let encoded = serde_json::to_string(&zero).expect("zero pointers encode");
        assert!(encoded.contains("\"bank\":0"));
        assert!(encoded.contains("\"profit\":{\"h1\":0}"));
        assert!(!encoded.contains("h24"));
        assert!(!encoded.contains("accountId"));

        // Go's `int64` omitempty omits only the zero value on Code.usedAt.
        let used: Code = serde_json::from_value(json!({"usedAt": 5})).expect("usedAt decodes");
        assert_eq!(used.used_at, 5);
        assert!(
            serde_json::to_string(&used)
                .expect("code encodes")
                .contains("\"usedAt\":5")
        );
        assert!(
            !serde_json::to_string(&Code::default())
                .expect("code encodes")
                .contains("usedAt")
        );
    }

    /// Asserts that none of `keys` appears in the serialized form of
    /// `telemetry`, keeping the null-omission checks in one place.
    fn telemetry_with(telemetry: &Telemetry, keys: &[&str]) {
        let encoded = serde_json::to_string(telemetry).expect("telemetry encodes");
        for key in keys {
            assert!(
                !encoded.contains(&format!("\"{key}\"")),
                "{key} should be omitted, got {encoded}"
            );
        }
    }

    #[test]
    fn maps_serialize_with_sorted_keys() {
        let mut state = State::default();
        // Inserted out of order; BTreeMap keeps Go's sorted `encoding/json` order.
        for key in ["zeta", "alpha", "Mu"] {
            state.users.insert(key.to_string(), User::default());
        }
        let encoded = pretty(&state);
        let alpha = encoded.find("\"alpha\"").expect("alpha present");
        let mu = encoded.find("\"Mu\"").expect("Mu present");
        let zeta = encoded.find("\"zeta\"").expect("zeta present");
        assert!(mu < alpha && alpha < zeta);
    }

    #[test]
    fn pretty_output_is_two_space_indented_without_trailing_newline() {
        let state: State = serde_json::from_str(current_fixture()).expect("fixture decodes");
        let encoded = pretty(&state);

        assert!(encoded.starts_with("{\n  \"users\": {\n    \"local\": {\n      \"id\""));
        assert!(!encoded.ends_with('\n'));
        assert!(!encoded.contains('\r'));
        for line in encoded.lines() {
            let indent = line.len() - line.trim_start_matches(' ').len();
            assert_eq!(indent % 2, 0, "odd indentation in {line:?}");
            assert_eq!(indent, line.chars().take_while(|c| *c == ' ').count());
        }
        assert!(
            format!("{encoded}\n") == current_fixture(),
            "store adds only the trailing newline to serde's pretty output"
        );
    }
}
