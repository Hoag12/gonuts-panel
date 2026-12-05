//! Atomic state loading and persistence tests.
//!
//! These exercise the file contract only: fixtures round-trip byte for byte,
//! repairs happen in memory, corrupt files are refused without a rewrite, and
//! saves go through a synced temp file that is renamed over `state.json`.
//! Domain mutations belong to the later store task and are intentionally not
//! used here; the dirty-retry cases use a failed save, which is the only way
//! this task can leave the store dirty.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use gonuts_panel::model::State;
use gonuts_panel::store::{STATE_FILE_NAME, Store};

/// The exact bytes a fresh state file must contain: two-space indentation,
/// every mandatory map present, and one trailing newline.
const EMPTY_STATE: &str = r#"{
  "users": {},
  "sessions": {},
  "codes": {},
  "installations": {},
  "commands": {},
  "nextInstallationId": 1
}
"#;

/// A state with one entry in every collection and a live OAuth sign-in, used
/// to prove `state_view` deep-copies everything but the OAuth entries.
const VIEW_STATE: &str = r#"{
  "users": {
    "u1": {
      "id": "u1",
      "username": "user"
    }
  },
  "sessions": {
    "s1": {
      "discordId": "u1",
      "csrf": "csrf",
      "createdAt": 1,
      "expiresAt": 4102444800000
    }
  },
  "codes": {},
  "installations": {
    "1": {
      "id": 1,
      "discordId": "u1",
      "name": "Bot",
      "build": "b",
      "hive": "h",
      "capabilities": [
        "pause"
      ],
      "credentialHash": "hash",
      "createdAt": 1,
      "lastSeen": 2,
      "telemetry": {
        "at": 3,
        "state": "IDLE",
        "detail": "",
        "account": "Acc",
        "listed": 0,
        "slots": 8,
        "bank": 5,
        "trades": 0,
        "profit": {
          "h1": 7
        },
        "build": "b",
        "lastAction": "",
        "lastActionAt": 0,
        "mascotFace": "wink",
        "swarm": {
          "enabled": true
        },
        "controls": {
          "pause": true
        }
      },
      "online": false
    }
  },
  "commands": {
    "cmd_1": {
      "id": "cmd_1",
      "installationId": 1,
      "discordId": "u1",
      "command": "pause",
      "createdAt": 4102444800000,
      "expiresAt": 4102444830000,
      "state": "delivered"
    }
  },
  "oauthStates": {
    "state1": {
      "verifier": "verifier-one",
      "expiresAt": 4102444800000
    }
  },
  "nextInstallationId": 2
}
"#;

fn current_fixture() -> &'static str {
    include_str!("fixtures/state/current.json")
}

fn legacy_fixture() -> &'static str {
    include_str!("fixtures/state/legacy.json")
}

fn missing_maps_fixture() -> &'static str {
    include_str!("fixtures/state/missing-maps.json")
}

/// A uniquely named directory that removes itself when the test ends.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "gonuts-panel-store-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_state(dir: &Path, body: &str) {
    fs::write(dir.join(STATE_FILE_NAME), body).expect("write state.json");
}

fn read_state(dir: &Path) -> String {
    fs::read_to_string(dir.join(STATE_FILE_NAME)).expect("read state.json")
}

/// Temp files are internal to a save and must never survive it.
fn assert_no_temp_files(dir: &Path) {
    let entries = fs::read_dir(dir).expect("read data directory");
    for entry in entries {
        let name = entry.expect("dir entry").file_name();
        let name = name.to_string_lossy();
        assert!(
            !(name.starts_with(".state-") && name.ends_with(".tmp")),
            "left temp file {name}"
        );
    }
}

fn assert_empty_state(state: &State) {
    assert!(state.users.is_empty());
    assert!(state.sessions.is_empty());
    assert!(state.codes.is_empty());
    assert!(state.installations.is_empty());
    assert!(state.commands.is_empty());
    assert!(state.oauth_states.is_empty());
    assert_eq!(state.next_installation_id, 1);
}

#[test]
fn current_fixture_round_trips_byte_for_byte() {
    let dir = TempDir::new();
    write_state(dir.path(), current_fixture());

    let store = Store::open(dir.path()).expect("open current fixture");
    let view = store.state_view();
    assert_eq!(view.users.len(), 2);
    assert_eq!(view.sessions.len(), 1);
    assert_eq!(view.codes.len(), 1);
    assert_eq!(view.installations.len(), 3);
    assert_eq!(view.commands.len(), 1);
    assert!(view.oauth_states.is_empty());
    assert_eq!(view.next_installation_id, 4);
    assert_eq!(
        view.installations
            .get("3")
            .expect("third installation")
            .capabilities,
        Some(Vec::new())
    );

    store.save_now().expect("save");
    assert_eq!(read_state(dir.path()), current_fixture());
    assert_no_temp_files(dir.path());
    store.close().expect("close");
}

#[test]
fn legacy_fixture_round_trips_byte_for_byte() {
    let dir = TempDir::new();
    write_state(dir.path(), legacy_fixture());

    let store = Store::open(dir.path()).expect("open legacy fixture");
    let telemetry = store
        .state_view()
        .installations
        .get("1")
        .and_then(|installation| installation.telemetry.clone())
        .expect("legacy telemetry");
    assert_eq!(telemetry.account, "Legacy Operator");
    assert_eq!(telemetry.account_id, "");

    store.save_now().expect("save");
    let saved = read_state(dir.path());
    assert_eq!(saved, legacy_fixture());
    assert!(!saved.contains("accountId"));
    assert_no_temp_files(dir.path());
    store.close().expect("close");
}

#[test]
fn missing_state_file_is_created_with_exact_formatting() {
    let dir = TempDir::new();
    let nested = dir.path().join("nested").join("data");

    let store = Store::open(&nested).expect("create nested data directory");
    assert_eq!(read_state(&nested), EMPTY_STATE);
    assert_empty_state(&store.state_view());
    assert_no_temp_files(&nested);
    store.close().expect("close");

    let reopened = Store::open(&nested).expect("reopen");
    assert_empty_state(&reopened.state_view());
    reopened.close().expect("close");
}

#[test]
fn absent_maps_default_to_empty_maps() {
    let dir = TempDir::new();
    write_state(dir.path(), "{\n  \"nextInstallationId\": 0\n}\n");

    let store = Store::open(dir.path()).expect("open without map fields");
    assert_empty_state(&store.state_view());

    store.save_now().expect("save");
    assert_eq!(read_state(dir.path()), EMPTY_STATE);
    assert_no_temp_files(dir.path());
    store.close().expect("close");
    store.close().expect("close is idempotent");
}

#[test]
fn empty_data_directory_is_rejected() {
    assert!(Store::open("").is_err(), "empty path must be refused");
    assert!(Store::open("   ").is_err(), "blank path must be refused");
}

#[test]
fn missing_maps_null_entries_and_invalid_ids_are_repaired() {
    let dir = TempDir::new();
    write_state(dir.path(), missing_maps_fixture());

    let store = Store::open(dir.path()).expect("open repairable state");
    let view = store.state_view();
    assert!(view.users.is_empty(), "null users map must become empty");
    assert!(view.codes.is_empty(), "null codes map must become empty");
    assert!(
        view.commands.is_empty(),
        "null commands map must become empty"
    );
    assert_eq!(view.sessions.len(), 1, "the null session entry is pruned");
    assert!(view.sessions.contains_key("keep"));
    assert_eq!(
        view.installations.len(),
        1,
        "null and zero-id entries are pruned"
    );
    let installation = view
        .installations
        .get("3")
        .expect("mismatched key is rebuilt from the id");
    assert_eq!(installation.id, 3);
    assert_eq!(installation.name, "Repaired Client");
    assert!(!view.installations.contains_key("9"));
    assert_eq!(
        view.next_installation_id, 4,
        "next id is raised above the largest id"
    );

    store.save_now().expect("save repaired state");
    let saved = read_state(dir.path());
    assert!(!saved.contains(r#""drop""#), "null entry survived the save");
    assert!(
        !saved.contains(r#""9""#),
        "mismatched key survived the save"
    );
    assert!(!saved.contains(r#""zero""#), "invalid id survived the save");
    assert!(!saved.contains("oauthStates"));
    assert!(saved.contains(r#""users": {}"#));
    assert!(saved.contains(r#""nextInstallationId": 4"#));
    assert_no_temp_files(dir.path());
    store.close().expect("close");
}

#[test]
fn next_installation_id_is_raised_above_the_largest_installation() {
    let dir = TempDir::new();
    write_state(
        dir.path(),
        r#"{
  "users": {},
  "sessions": {},
  "codes": {},
  "installations": {
    "2": {
      "id": 5,
      "discordId": "u1",
      "name": "Client",
      "build": "",
      "hive": "",
      "capabilities": [],
      "credentialHash": "hash",
      "createdAt": 0,
      "lastSeen": 0,
      "online": false
    }
  },
  "commands": {},
  "nextInstallationId": 2
}
"#,
    );

    let store = Store::open(dir.path()).expect("open");
    let view = store.state_view();
    assert_eq!(view.next_installation_id, 6);
    assert!(view.installations.contains_key("5"));
    assert!(!view.installations.contains_key("2"));
    store.close().expect("close");
}

#[test]
fn corrupt_state_is_refused_and_left_untouched() {
    for content in [
        "{",
        "",
        "null",
        "[]",
        r#"{"users":5}"#,
        r#"{"sessions":{}} trailing"#,
    ] {
        let dir = TempDir::new();
        write_state(dir.path(), content);

        let result = Store::open(dir.path());
        assert!(result.is_err(), "expected refusal for {content:?}");
        assert_eq!(
            read_state(dir.path()),
            content,
            "corrupt file was rewritten for {content:?}"
        );
        assert_no_temp_files(dir.path());
    }
}

#[test]
fn state_view_is_a_deep_copy_without_oauth() {
    let dir = TempDir::new();
    write_state(dir.path(), VIEW_STATE);

    let store = Store::open(dir.path()).expect("open");
    let mut view = store.state_view();
    assert!(
        view.oauth_states.is_empty(),
        "Go's State() view never exposes OAuth entries"
    );

    view.users.get_mut("u1").expect("user").username = "MUTATED".into();
    view.sessions.get_mut("s1").expect("session").csrf = "MUTATED".into();
    view.commands.get_mut("cmd_1").expect("command").state = "MUTATED".into();
    view.next_installation_id = 99;
    let installation = view.installations.get_mut("1").expect("installation");
    installation.name = "MUTATED".into();
    installation
        .capabilities
        .as_mut()
        .expect("capabilities")
        .push("MUTATED".into());
    let telemetry = installation.telemetry.as_mut().expect("telemetry");
    telemetry.account = "MUTATED".into();
    *telemetry.bank.as_mut().expect("bank") = 99;
    telemetry.profit.as_mut().expect("profit").h1 = Some(99);
    telemetry.swarm.as_mut().expect("swarm").enabled = false;
    telemetry.controls.as_mut().expect("controls").pause = false;

    let again = store.state_view();
    assert_eq!(again.users.get("u1").expect("user").username, "user");
    assert_eq!(again.sessions.get("s1").expect("session").csrf, "csrf");
    assert_eq!(
        again.commands.get("cmd_1").expect("command").state,
        "delivered"
    );
    assert_eq!(again.next_installation_id, 2);
    assert!(again.oauth_states.is_empty());
    let installation = again.installations.get("1").expect("installation");
    assert_eq!(installation.name, "Bot");
    assert_eq!(installation.capabilities, Some(vec!["pause".to_string()]));
    let telemetry = installation.telemetry.as_ref().expect("telemetry");
    assert_eq!(telemetry.account, "Acc");
    assert_eq!(telemetry.bank, Some(5));
    assert_eq!(telemetry.profit.as_ref().expect("profit").h1, Some(7));
    assert!(telemetry.swarm.as_ref().expect("swarm").enabled);
    assert!(telemetry.controls.as_ref().expect("controls").pause);

    // The view omits OAuth, but a save still persists the internal entry.
    store.save_now().expect("save");
    let saved = read_state(dir.path());
    assert!(saved.contains("oauthStates"));
    assert!(saved.contains("verifier-one"));
    assert!(
        !saved.contains("MUTATED"),
        "a view mutation reached the file"
    );
    assert_no_temp_files(dir.path());
    store.close().expect("close");
}

#[test]
fn save_replaces_the_state_file_without_temp_litter() {
    let dir = TempDir::new();
    write_state(
        dir.path(),
        r#"{
  "users": {
    "old": {
      "id": "old",
      "username": "old",
      "createdAt": 0
    }
  },
  "sessions": {},
  "codes": {},
  "installations": {},
  "commands": {},
  "nextInstallationId": 1
}
"#,
    );

    let store = Store::open(dir.path()).expect("open");
    let first = read_state(dir.path());
    assert!(first.contains("old"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let path = dir.path().join(STATE_FILE_NAME);
        let before = fs::metadata(&path).expect("metadata").ino();
        store.save_now().expect("save");
        let after = fs::metadata(&path).expect("metadata").ino();
        assert_ne!(
            before, after,
            "state.json must be replaced by the renamed temp file"
        );
    }
    #[cfg(not(unix))]
    store.save_now().expect("save");

    let saved = read_state(dir.path());
    assert_eq!(saved, first, "state without changes encodes identically");
    assert_no_temp_files(dir.path());

    // A second save also replaces the existing file rather than appending.
    store.save_now().expect("second save");
    assert_eq!(read_state(dir.path()), first);
    assert_no_temp_files(dir.path());
    store.close().expect("close");
}

/// Replaces `state.json` with a directory so the rename step must fail on
/// every platform, without relying on Unix permission bits.
fn block_state_path(dir: &Path) -> PathBuf {
    let path = dir.join(STATE_FILE_NAME);
    fs::remove_file(&path).expect("remove state.json");
    fs::create_dir(&path).expect("replace state.json with a directory");
    path
}

#[test]
fn failed_save_keeps_dirty_state_and_save_now_retries() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let expected = read_state(dir.path());
    let path = block_state_path(dir.path());

    assert!(store.save_now().is_err(), "save over a directory must fail");
    assert!(path.is_dir(), "the state file path was overwritten");
    assert_no_temp_files(dir.path());

    fs::remove_dir(&path).expect("restore state path");
    store
        .save_now()
        .expect("save_now retries after the failure");
    assert_eq!(read_state(dir.path()), expected);
    assert_no_temp_files(dir.path());
    store.close().expect("close");
}

#[test]
fn failed_save_stays_dirty_and_close_flushes_it() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let expected = read_state(dir.path());
    let path = block_state_path(dir.path());

    assert!(store.save_now().is_err(), "save over a directory must fail");
    fs::remove_dir(&path).expect("restore state path");

    // No save_now here: only the dirty flag left by the failure can make
    // close write the file.
    store.close().expect("close retries the dirty save");
    assert!(path.is_file(), "close did not write the pending state");
    assert_eq!(read_state(dir.path()), expected);
    assert_no_temp_files(dir.path());
}

#[cfg(unix)]
#[test]
fn unix_permissions_are_private_and_failed_save_preserves_the_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new();
    let nested = dir.path().join("private");
    let store = Store::open(&nested).expect("open");
    let path = nested.join(STATE_FILE_NAME);

    let dir_mode = fs::metadata(&nested)
        .expect("data dir metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "data directory must be private");
    let file_mode = fs::metadata(&path)
        .expect("state metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600, "state file must be private");

    let expected = read_state(&nested);
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o500)).expect("chmod data dir");
    let result = store.save_now();
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).expect("chmod data dir back");
    assert!(result.is_err(), "a read-only directory must fail the save");
    assert_eq!(read_state(&nested), expected, "old state was modified");
    assert_no_temp_files(&nested);

    store
        .save_now()
        .expect("save retries after permissions are restored");
    assert_eq!(
        fs::metadata(&path)
            .expect("state metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "replacement keeps the private mode"
    );
    store.close().expect("close");
}

#[cfg(windows)]
#[test]
fn windows_state_file_is_created_and_rewritten() {
    let dir = TempDir::new();
    let nested = dir.path().join("data");
    let store = Store::open(&nested).expect("open");
    let path = nested.join(STATE_FILE_NAME);

    assert!(path.is_file(), "state.json was not created");
    assert_eq!(read_state(&nested), EMPTY_STATE);
    store.save_now().expect("save");
    assert_eq!(read_state(&nested), EMPTY_STATE);
    assert_no_temp_files(&nested);
    // Windows has no Unix mode bits; file access is governed by the data
    // directory's ACL, so this test makes no privacy claim.
    store.close().expect("close");
}
