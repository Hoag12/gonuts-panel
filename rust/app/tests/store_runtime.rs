//! Presence, telemetry, command audit, and startup pruning tests.
//!
//! These exercise the public `Store` API the Go relay and web handlers consume:
//! `SetOnline`, `ClearOnline`, `SetTelemetry`, `AddCommand`,
//! `TransitionCommand`, and `LastCommand`, plus the `State.prune` sweep that
//! runs on every open. The wall clock is taken from the real clock once per
//! test process because startup pruning reads the same clock; every offset is
//! relative to that snapshot so the assertions stay deterministic.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gonuts_panel::error::Error;
use gonuts_panel::model::{Command, Installation, Telemetry};
use gonuts_panel::store::{STATE_FILE_NAME, Store};

const SEVEN_DAYS_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const FAR_FUTURE_MS: i64 = 4_102_444_800_000;

/// One wall-clock snapshot per test process, so `now_ms()` and `ms(delta)`
/// describe the same instant even across several calls.
fn base() -> SystemTime {
    static BASE: OnceLock<SystemTime> = OnceLock::new();
    *BASE.get_or_init(SystemTime::now)
}

fn now() -> SystemTime {
    base()
}

fn unix_millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(error) => -i64::try_from(error.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

fn now_ms() -> i64 {
    unix_millis(base())
}

/// An instant `delta` milliseconds away from the shared snapshot.
fn ms(delta: i64) -> SystemTime {
    let millis = now_ms().saturating_add(delta);
    let millis = u64::try_from(millis.max(0)).unwrap_or(u64::MAX);
    UNIX_EPOCH + Duration::from_millis(millis)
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
            "gonuts-panel-runtime-{}-{nanos}-{}",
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

fn read_state(dir: &Path) -> String {
    fs::read_to_string(dir.join(STATE_FILE_NAME)).expect("read state.json")
}

fn write_state(dir: &Path, body: &str) {
    fs::write(dir.join(STATE_FILE_NAME), body).expect("write state.json");
}

/// Replaces `state.json` with a directory so any save must fail on every
/// platform, without relying on Unix permission bits.
fn block_state_path(dir: &Path) {
    let path = dir.join(STATE_FILE_NAME);
    fs::remove_file(&path).expect("remove state.json");
    fs::create_dir(&path).expect("replace state.json with a directory");
}

fn unblock_state_path(dir: &Path) {
    fs::remove_dir(dir.join(STATE_FILE_NAME)).expect("restore state path");
}

fn pair(store: &Store, discord_id: &str, at: SystemTime) -> (Installation, String) {
    let (code, _) = store.create_code(discord_id, at).expect("create code");
    store
        .redeem_code(&code, "Bot", "0.1.2", "hive", &["pause".to_string()], at)
        .expect("redeem code")
}

const SEEDED_INSTALLATIONS: &str = r#"    "1": {
      "id": 1,
      "discordId": "u1",
      "name": "Bot",
      "build": "b",
      "hive": "",
      "capabilities": [],
      "credentialHash": "hash-one",
      "createdAt": 1,
      "lastSeen": 1,
      "online": false
    },
    "2": {
      "id": 2,
      "discordId": "u2",
      "name": "Other",
      "build": "b",
      "hive": "",
      "capabilities": [],
      "credentialHash": "hash-two",
      "createdAt": 1,
      "lastSeen": 1,
      "online": false
    }"#;

fn session_entry(key: &str, expires_at: i64) -> String {
    format!(
        r#"    "{key}": {{
      "discordId": "u1",
      "csrf": "csrf",
      "createdAt": 1,
      "expiresAt": {expires_at}
    }}"#
    )
}

fn code_entry(key: &str, expires_at: i64) -> String {
    format!(
        r#"    "{key}": {{
      "discordId": "u1",
      "createdAt": 1,
      "expiresAt": {expires_at},
      "attempts": 0
    }}"#
    )
}

fn oauth_entry(key: &str, expires_at: i64) -> String {
    format!(
        r#"    "{key}": {{
      "verifier": "verifier-{key}",
      "expiresAt": {expires_at}
    }}"#
    )
}

fn command_entry(
    id: &str,
    installation_id: i64,
    created_at: i64,
    expires_at: i64,
    state: &str,
) -> String {
    format!(
        r#"    "{id}": {{
      "id": "{id}",
      "installationId": {installation_id},
      "discordId": "u1",
      "command": "pause",
      "createdAt": {created_at},
      "expiresAt": {expires_at},
      "state": "{state}"
    }}"#
    )
}

/// Builds a full state file with both seed installations and the given
/// collections. `oauth` is emitted only when non-empty, like Go's `omitempty`.
fn seeded_state(
    sessions: &[String],
    codes: &[String],
    commands: &[String],
    oauth: &[String],
) -> String {
    let oauth_section = if oauth.is_empty() {
        String::new()
    } else {
        format!(",\n  \"oauthStates\": {{\n{}\n  }}", oauth.join(",\n"))
    };
    format!(
        r#"{{
  "users": {{}},
  "sessions": {{
{}
  }},
  "codes": {{
{}
  }},
  "installations": {{
{}
  }},
  "commands": {{
{}
  }}{oauth_section},
  "nextInstallationId": 3
}}
"#,
        sessions.join(",\n"),
        codes.join(",\n"),
        SEEDED_INSTALLATIONS,
        commands.join(",\n"),
    )
}

#[test]
fn set_online_persists_immediately_and_last_seen_is_monotonic() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let (installation, _) = pair(&store, "u1", now());
    let id = installation.id;

    store.set_online(id, true, now()).expect("online");
    assert!(store.installation(id).expect("installation").online);
    assert!(
        read_state(dir.path()).contains("\"online\": true"),
        "SetOnline must persist immediately"
    );
    assert_eq!(
        store.installation(id).expect("installation").last_seen,
        now_ms()
    );

    // A delayed update cannot move lastSeen backwards, and the flag change is
    // still persisted.
    store
        .set_online(id, false, ms(-60_000))
        .expect("stale presence update");
    let stored = store.installation(id).expect("installation");
    assert!(!stored.online);
    assert_eq!(stored.last_seen, now_ms(), "lastSeen must be monotonic");
    assert!(read_state(dir.path()).contains("\"online\": false"));

    assert!(matches!(
        store.set_online(9_999, true, now()),
        Err(Error::NotFound)
    ));
    store.close().expect("close");

    let reopened = Store::open(dir.path()).expect("reopen");
    assert!(!reopened.installation(id).expect("installation").online);
    reopened.close().expect("close reopened");
}

#[test]
fn clear_online_resets_every_installation_and_skips_unchanged_saves() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let (first, _) = pair(&store, "u1", now());
    let (second, _) = pair(&store, "u2", now());
    store
        .set_online(first.id, true, now())
        .expect("first online");
    store
        .set_online(second.id, true, now())
        .expect("second online");
    assert!(read_state(dir.path()).contains("\"online\": true"));

    store.clear_online().expect("clear presence");
    assert!(!store.installation(first.id).expect("first").online);
    assert!(!store.installation(second.id).expect("second").online);
    assert!(
        !read_state(dir.path()).contains("\"online\": true"),
        "ClearOnline must persist the reset"
    );

    // With nothing flagged online Go returns before touching the file, so a
    // blocked state path must not turn the no-op into an error.
    block_state_path(dir.path());
    store
        .clear_online()
        .expect("a clear with nothing online never saves");
    unblock_state_path(dir.path());
    assert!(store.save_now().is_ok(), "the store was not left dirty");
    store.close().expect("close");
}

#[test]
fn telemetry_stays_dirty_until_a_save() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let (installation, _) = pair(&store, "u1", now());
    let id = installation.id;
    store.save_now().expect("save the paired state");

    let account_id = "a".repeat(64);
    let mut frame = Telemetry {
        at: now_ms(),
        state: "SCANNING".into(),
        account: "Acc".into(),
        account_id: account_id.clone(),
        bank: Some(5),
        profit: Some(gonuts_panel::model::Interval {
            h1: Some(7),
            ..gonuts_panel::model::Interval::default()
        }),
        ..Telemetry::default()
    };

    store
        .set_telemetry(id, Some(&frame), ms(1_000))
        .expect("telemetry only marks the store dirty");
    assert!(
        !read_state(dir.path()).contains("SCANNING"),
        "SetTelemetry must not persist eagerly"
    );

    // The store keeps its own deep copy, and lastSeen only moves forward.
    frame.state = "MUTATED".into();
    frame.account = "MUTATED".into();
    let stored = store.installation(id).expect("installation");
    let telemetry = stored
        .telemetry
        .as_ref()
        .expect("telemetry visible in memory");
    assert_eq!(telemetry.state, "SCANNING");
    assert_eq!(telemetry.account, "Acc");
    assert_eq!(telemetry.account_id, account_id);
    assert_eq!(telemetry.bank, Some(5));
    assert_eq!(stored.last_seen, now_ms() + 1_000);

    assert!(matches!(
        store.set_telemetry(9_999, Some(&frame), now()),
        Err(Error::NotFound)
    ));

    store.save_now().expect("flush telemetry");
    assert!(read_state(dir.path()).contains("SCANNING"));
    store.close().expect("close");

    let reopened = Store::open(dir.path()).expect("reopen");
    let restored = reopened.installation(id).expect("installation");
    let telemetry = restored.telemetry.as_ref().expect("telemetry survived");
    assert_eq!(telemetry.state, "SCANNING");
    assert_eq!(telemetry.account, "Acc");
    assert_eq!(telemetry.account_id, account_id);
    assert_eq!(telemetry.bank, Some(5));
    assert_eq!(
        telemetry.profit.as_ref().expect("profit").h1,
        Some(7),
        "nested pointers survive the reload"
    );

    // Clearing the frame is another dirty change.
    reopened
        .set_telemetry(id, None, now())
        .expect("clear telemetry");
    assert!(
        reopened
            .installation(id)
            .expect("installation")
            .telemetry
            .is_none()
    );
    reopened.save_now().expect("flush the cleared frame");
    assert!(!read_state(dir.path()).contains("SCANNING"));
    reopened.close().expect("close reopened");
}

#[test]
fn command_audit_is_capped_at_one_thousand_newest() {
    let dir = TempDir::new();
    let base_ms = now_ms();
    let mut entries = Vec::new();
    for index in 0..1_005_i64 {
        entries.push(command_entry(
            &format!("cmd_{index:04}"),
            1,
            base_ms + index,
            FAR_FUTURE_MS,
            "accepted",
        ));
    }
    write_state(dir.path(), &seeded_state(&[], &[], &entries, &[]));

    let store = Store::open(dir.path()).expect("open capped state");
    let view = store.state_view();
    assert_eq!(view.commands.len(), 1_000);
    assert!(
        !view.commands.contains_key("cmd_0000"),
        "oldest command survived the ring limit"
    );
    assert!(!view.commands.contains_key("cmd_0004"));
    assert!(view.commands.contains_key("cmd_0005"));
    assert!(
        view.commands.contains_key("cmd_1004"),
        "newest command was pruned"
    );

    // Only the pruning dirty flag can write the trimmed ring on close.
    store.close().expect("close");
    let body = read_state(dir.path());
    assert!(!body.contains("cmd_0000"));
    assert!(body.contains("cmd_1004"));

    let reopened = Store::open(dir.path()).expect("reopen");
    assert_eq!(reopened.state_view().commands.len(), 1_000);
    reopened.close().expect("close reopened");
}

#[test]
fn command_ring_breaks_created_at_ties_by_id() {
    let dir = TempDir::new();
    let created = now_ms();
    let mut entries = Vec::new();
    for index in 0..1_002_i64 {
        entries.push(command_entry(
            &format!("cmd_{index:04}"),
            1,
            created,
            FAR_FUTURE_MS,
            "accepted",
        ));
    }
    write_state(dir.path(), &seeded_state(&[], &[], &entries, &[]));

    let store = Store::open(dir.path()).expect("open tied state");
    let view = store.state_view();
    assert_eq!(view.commands.len(), 1_000);
    assert!(
        !view.commands.contains_key("cmd_0000") && !view.commands.contains_key("cmd_0001"),
        "equal createdAt must drop the lexicographically smallest ids"
    );
    assert!(view.commands.contains_key("cmd_1001"));
    store.close().expect("close");
}

#[test]
fn command_audit_expires_after_seven_days_with_an_exact_boundary() {
    let dir = TempDir::new();
    let base_ms = now_ms();
    // The boundary is measured at insertion time, where the store's clock is
    // the argument; anchoring it 60s ahead keeps it alive at startup.
    let insert_ms = base_ms + 60_000;
    let boundary = insert_ms - SEVEN_DAYS_MS;
    let entries = vec![
        command_entry(
            "cmd_stale",
            1,
            base_ms - SEVEN_DAYS_MS - 1,
            FAR_FUTURE_MS,
            "accepted",
        ),
        command_entry("cmd_fresh", 1, base_ms, FAR_FUTURE_MS, "accepted"),
        command_entry("cmd_boundary", 1, boundary, FAR_FUTURE_MS, "accepted"),
        command_entry(
            "cmd_boundary_old",
            1,
            boundary - 1,
            FAR_FUTURE_MS,
            "accepted",
        ),
        // Age pruning reads createdAt, never expiresAt: an expired command
        // stays until the relay's timer transitions it.
        command_entry("cmd_expired_but_young", 1, base_ms, 1, "delivered"),
    ];
    write_state(dir.path(), &seeded_state(&[], &[], &entries, &[]));

    let store = Store::open(dir.path()).expect("open aged state");
    let view = store.state_view();
    assert!(!view.commands.contains_key("cmd_stale"));
    assert!(view.commands.contains_key("cmd_fresh"));
    assert!(view.commands.contains_key("cmd_boundary"));
    assert!(
        view.commands.contains_key("cmd_boundary_old"),
        "a command younger than seven days survives startup"
    );
    assert!(view.commands.contains_key("cmd_expired_but_young"));

    // AddCommand prunes too, and its cutoff is exactly `now - 7 days`.
    let inserted = Command {
        id: "cmd_inserted".into(),
        installation_id: 1,
        discord_id: "u1".into(),
        command: "pause".into(),
        created_at: insert_ms,
        expires_at: insert_ms + 30_000,
        state: "accepted".into(),
        reason: String::new(),
    };
    store
        .add_command(inserted, ms(60_000))
        .expect("insert a fresh command");
    let view = store.state_view();
    assert!(
        view.commands.contains_key("cmd_boundary"),
        "exactly seven days old survives"
    );
    assert!(
        !view.commands.contains_key("cmd_boundary_old"),
        "one millisecond past the cutoff is pruned"
    );

    let mut ancient = Command {
        id: "cmd_ancient".into(),
        installation_id: 1,
        ..Command::default()
    };
    ancient.created_at = insert_ms - SEVEN_DAYS_MS - 1;
    ancient.expires_at = insert_ms;
    ancient.state = "accepted".into();
    store
        .add_command(ancient, ms(60_000))
        .expect("insert a stale command");
    assert!(
        !store.state_view().commands.contains_key("cmd_ancient"),
        "AddCommand prunes a command older than the TTL"
    );
    assert!(read_state(dir.path()).contains("cmd_inserted"));
    store.close().expect("close");
}

#[test]
fn add_command_fills_defaults_and_requires_an_id() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");

    let inserted_at = now_ms() + 2_000;
    store
        .add_command(
            Command {
                id: "cmd_defaults".into(),
                installation_id: 1,
                ..Command::default()
            },
            ms(2_000),
        )
        .expect("defaults");
    let command = store
        .state_view()
        .commands
        .get("cmd_defaults")
        .cloned()
        .expect("command stored");
    assert_eq!(command.created_at, inserted_at);
    assert_eq!(
        command.expires_at,
        inserted_at + 30_000,
        "Go defaults expiresAt to createdAt + 30s"
    );

    assert!(matches!(
        store.add_command(
            Command {
                installation_id: 1,
                ..Command::default()
            },
            now(),
        ),
        Err(Error::Store(_))
    ));
    store.close().expect("close");
}

#[test]
fn last_command_is_newest_by_created_at_then_id_and_returns_copies() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let (installation, _) = pair(&store, "u1", now());
    let id = installation.id;
    assert!(store.last_command(id).is_none());

    let command = |command_id: &str, installation_id: i64, created_at: i64| Command {
        id: command_id.into(),
        installation_id,
        discord_id: "u1".into(),
        command: "pause".into(),
        created_at,
        expires_at: created_at + 30_000,
        state: "accepted".into(),
        reason: String::new(),
    };

    store
        .add_command(command("cmd_a", id, now_ms()), now())
        .expect("first command");
    assert_eq!(
        store.last_command(id).expect("first").id,
        "cmd_a",
        "the only command is the newest"
    );

    // A later command wins, then a same-time id tie is broken lexicographically
    // regardless of insertion order.
    store
        .add_command(command("cmd_b", id, now_ms() + 1_000), now())
        .expect("newer command");
    store
        .add_command(command("cmd_z", id, now_ms() + 1_000), now())
        .expect("tie winner");
    store
        .add_command(command("cmd_a2", id, now_ms() + 1_000), now())
        .expect("tie loser");
    assert_eq!(store.last_command(id).expect("newest").id, "cmd_z");

    // Commands of another installation never leak into this history.
    store
        .add_command(command("cmd_other", 2, now_ms() + 5_000), now())
        .expect("foreign command");
    assert_eq!(store.last_command(id).expect("newest").id, "cmd_z");
    assert_eq!(store.last_command(2).expect("other").id, "cmd_other");
    assert!(store.last_command(4_242).is_none());

    // Reads are copies: mutating the returned command cannot leak back.
    let mut copy = store.last_command(id).expect("newest");
    copy.state = "MUTATED".into();
    copy.reason = "MUTATED".into();
    let again = store.last_command(id).expect("newest again");
    assert_eq!(again.state, "accepted");
    assert!(again.reason.is_empty());

    store.close().expect("close");
    let reopened = Store::open(dir.path()).expect("reopen");
    assert_eq!(reopened.last_command(id).expect("persisted").id, "cmd_z");
    reopened.close().expect("close reopened");
}

#[test]
fn transitions_enforce_ownership_legal_edges_and_terminal_states() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let (installation, _) = pair(&store, "u1", now());
    let (foreign, _) = pair(&store, "u2", now());
    let id = installation.id;

    store
        .add_command(
            Command {
                id: "cmd_1".into(),
                installation_id: id,
                discord_id: "u1".into(),
                command: "pause".into(),
                created_at: now_ms(),
                expires_at: now_ms() + 30_000,
                state: "accepted".into(),
                reason: String::new(),
            },
            now(),
        )
        .expect("accepted command");

    // Ownership: another installation cannot move this command.
    assert!(!store.transition_command("cmd_1", foreign.id, &["accepted"], "delivered", ""));
    // Illegal edge: delivery must happen before an ack.
    assert!(!store.transition_command("cmd_1", id, &["delivered"], "received", ""));
    // Unknown and malformed requests are ignored.
    assert!(!store.transition_command("cmd_missing", id, &["accepted"], "delivered", ""));
    assert!(!store.transition_command("", id, &["accepted"], "delivered", ""));
    assert!(!store.transition_command("cmd_1", id, &[], "delivered", ""));
    assert_eq!(
        store
            .state_view()
            .commands
            .get("cmd_1")
            .cloned()
            .expect("command")
            .state,
        "accepted",
        "rejected transitions must not change the state"
    );

    // The relay's path: accepted -> delivered -> received -> completed.
    assert!(store.transition_command("cmd_1", id, &["accepted"], "delivered", ""));
    assert!(store.transition_command("cmd_1", id, &["delivered"], "received", ""));
    assert!(store.transition_command("cmd_1", id, &["received"], "completed", "done"));

    // Terminal states are immutable: the relay's expiry sweep and result
    // handler never list them in `from`, so nothing can overwrite them.
    assert!(!store.transition_command(
        "cmd_1",
        id,
        &["accepted", "delivered", "received"],
        "expired",
        ""
    ));
    assert!(!store.transition_command("cmd_1", id, &["received"], "rejected", ""));
    let stored = store
        .state_view()
        .commands
        .get("cmd_1")
        .cloned()
        .expect("command");
    assert_eq!(stored.state, "completed");
    assert_eq!(stored.reason, "done");
    let body = read_state(dir.path());
    assert!(body.contains("\"state\": \"completed\""));
    assert!(body.contains("\"reason\": \"done\""));

    // An empty reason keeps the stored one.
    store
        .add_command(
            Command {
                id: "cmd_2".into(),
                installation_id: id,
                state: "received".into(),
                reason: "first".into(),
                created_at: now_ms(),
                ..Command::default()
            },
            now(),
        )
        .expect("second command");
    assert!(store.transition_command("cmd_2", id, &["received"], "completed", ""));
    assert_eq!(
        store
            .state_view()
            .commands
            .get("cmd_2")
            .cloned()
            .expect("command")
            .reason,
        "first"
    );

    store.close().expect("close");
}

#[test]
fn an_expired_command_can_only_be_expired_by_the_timer_path() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let (installation, _) = pair(&store, "u1", now());
    let id = installation.id;

    // Created recently (so startup age pruning keeps it) but already past its
    // delivery deadline: the store itself never inspects expiresAt.
    let mut command = Command {
        id: "cmd_late".into(),
        installation_id: id,
        state: "delivered".into(),
        created_at: now_ms(),
        ..Command::default()
    };
    command.expires_at = now_ms() - 1;
    store
        .add_command(command, now())
        .expect("late command stored");
    assert!(store.transition_command(
        "cmd_late",
        id,
        &["accepted", "delivered", "received"],
        "expired",
        ""
    ));
    assert_eq!(
        store
            .state_view()
            .commands
            .get("cmd_late")
            .cloned()
            .expect("command")
            .state,
        "expired"
    );
    assert!(
        !store.transition_command("cmd_late", id, &["delivered"], "received", ""),
        "the terminal expired state cannot move"
    );
    store.close().expect("close");
}

#[test]
fn open_prunes_expired_sessions_codes_oauth_and_commands() {
    let dir = TempDir::new();
    let base_ms = now_ms();
    let sessions = vec![
        session_entry("sess_expired", base_ms - 1),
        session_entry("sess_live", base_ms + 60_000),
    ];
    let codes = vec![
        code_entry("code_expired", base_ms),
        code_entry("code_live", base_ms + 60_000),
    ];
    let oauth = vec![
        oauth_entry("oauth_expired", base_ms - 1),
        oauth_entry("oauth_live", base_ms + 60_000),
    ];
    let commands = vec![
        command_entry(
            "cmd_expired",
            1,
            base_ms - SEVEN_DAYS_MS - 1,
            FAR_FUTURE_MS,
            "accepted",
        ),
        command_entry("cmd_live", 1, base_ms, FAR_FUTURE_MS, "accepted"),
    ];
    write_state(
        dir.path(),
        &seeded_state(&sessions, &codes, &commands, &oauth),
    );

    let store = Store::open(dir.path()).expect("open expiring state");
    let view = store.state_view();
    assert_eq!(view.sessions.len(), 1);
    assert!(view.sessions.contains_key("sess_live"));
    assert_eq!(view.codes.len(), 1);
    assert!(view.codes.contains_key("code_live"));
    assert_eq!(view.commands.len(), 1);
    assert!(view.commands.contains_key("cmd_live"));
    // The diagnostic view never exposes OAuth entries.
    assert!(view.oauth_states.is_empty());

    // Startup pruning marks the store dirty, so close alone persists it.
    store.close().expect("close");
    let body = read_state(dir.path());
    for stale in [
        "sess_expired",
        "code_expired",
        "oauth_expired",
        "cmd_expired",
    ] {
        assert!(!body.contains(stale), "{stale} survived the pruning save");
    }
    for live in ["sess_live", "code_live", "oauth_live", "cmd_live"] {
        assert!(body.contains(live), "{live} was pruned");
    }

    let reopened = Store::open(dir.path()).expect("reopen");
    assert_eq!(reopened.state_view().sessions.len(), 1);
    assert_eq!(reopened.state_view().codes.len(), 1);
    assert_eq!(reopened.state_view().commands.len(), 1);
    reopened.close().expect("close reopened");
}

#[test]
fn repairs_are_marked_dirty_and_persisted_on_close() {
    let dir = TempDir::new();
    write_state(
        dir.path(),
        r#"{
  "users": null,
  "sessions": {},
  "codes": null,
  "installations": {
    "9": {
      "id": 3,
      "discordId": "u1",
      "name": "Repaired Client",
      "build": "b",
      "hive": "",
      "capabilities": [],
      "credentialHash": "hash",
      "createdAt": 1,
      "lastSeen": 2,
      "online": false
    },
    "zero": {
      "id": 0,
      "discordId": "u1",
      "name": "No Id",
      "build": "",
      "hive": "",
      "capabilities": [],
      "credentialHash": "hash",
      "createdAt": 1,
      "lastSeen": 2,
      "online": false
    }
  },
  "commands": null,
  "nextInstallationId": 0
}
"#,
    );

    let store = Store::open(dir.path()).expect("open repairable state");
    let view = store.state_view();
    assert!(view.installations.contains_key("3"));
    assert!(!view.installations.contains_key("9"));
    assert!(!view.installations.contains_key("zero"));
    assert_eq!(view.next_installation_id, 4);

    // No explicit save: the repair flag alone must make close write the file.
    store.close().expect("close");
    let body = read_state(dir.path());
    assert!(!body.contains("\"9\": {"), "mismatched key survived");
    assert!(!body.contains("zero"), "invalid id survived");
    assert!(body.contains("\"id\": 3"));
    assert!(body.contains("\"nextInstallationId\": 4"));
}
