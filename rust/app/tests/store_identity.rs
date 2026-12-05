//! Identity, session, pairing-code, and installation store operations.
//!
//! These exercise the public `Store` API the Go panel exposes through
//! `UpsertUser`, `CreateSession`, `Session`, `DeleteSession`, `CreateCode`,
//! `RedeemCode`, and the installation accessors. Secrets are asserted at rest
//! through the state file: only SHA-256 hashes of session tokens, pairing
//! codes, and installation credentials may ever be persisted.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gonuts_panel::crypto::{hash_token, normalize_pairing_code};
use gonuts_panel::error::Error;
use gonuts_panel::model::{Installation, User};
use gonuts_panel::store::{STATE_FILE_NAME, Store};

const SESSION_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const CODE_TTL_MS: i64 = 5 * 60 * 1000;
const CREDENTIAL_PREFIX: &str = "gni1_";

/// One wall-clock snapshot per test process. The store now prunes expired
/// records on open against the real clock, so tests that reopen a store must
/// use timestamps relative to the present rather than a fixed past instant.
fn base() -> SystemTime {
    static BASE: OnceLock<SystemTime> = OnceLock::new();
    *BASE.get_or_init(SystemTime::now)
}

fn now() -> SystemTime {
    base()
}

fn now_ms() -> i64 {
    match base().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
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
            "gonuts-panel-identity-{}-{nanos}-{}",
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
/// platform.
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

#[test]
fn upsert_user_preserves_created_at_and_returns_copies() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");

    store
        .upsert_user(User {
            id: "u1".into(),
            username: "first".into(),
            created_at: 111,
            ..User::default()
        })
        .expect("insert user");
    store
        .upsert_user(User {
            id: "u1".into(),
            username: "second".into(),
            ..User::default()
        })
        .expect("refresh profile");
    let user = store.user("u1").expect("stored user");
    assert_eq!(user.username, "second");
    assert_eq!(
        user.created_at, 111,
        "zero createdAt must keep the old value"
    );

    store
        .upsert_user(User {
            id: "u1".into(),
            username: "third".into(),
            created_at: 222,
            ..User::default()
        })
        .expect("explicit createdAt");
    assert_eq!(store.user("u1").expect("stored user").created_at, 222);

    let mut copy = store.user("u1").expect("stored user");
    copy.username = "MUTATED".into();
    assert_eq!(store.user("u1").expect("stored user").username, "third");
    assert!(store.user("missing").is_none());
    assert!(matches!(
        store.upsert_user(User::default()),
        Err(Error::Store(_))
    ));
}

#[test]
fn create_session_hashes_the_token_and_sets_the_ttl() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");

    let (token, csrf) = store.create_session("u1", now()).expect("session");
    assert_eq!(token.len(), 43);
    assert_eq!(csrf.len(), 43);
    assert_ne!(token, csrf, "the session token and CSRF are independent");

    let view = store.state_view();
    assert_eq!(view.sessions.len(), 1);
    let session = view
        .sessions
        .get(&hash_token(&token))
        .expect("session stored under the token hash");
    assert_eq!(session.discord_id, "u1");
    assert_eq!(session.csrf, csrf, "the CSRF is stored verbatim");
    assert_eq!(session.created_at, now_ms());
    assert_eq!(session.expires_at, now_ms() + SESSION_TTL_MS);
    assert!(
        !view.sessions.contains_key(&token),
        "the raw token is never a key"
    );

    let resolved = store.session(&token, now()).expect("live session");
    assert_eq!(resolved.csrf, csrf);
    assert!(store.session("bogus", now()).is_none());
    assert!(store.session("", now()).is_none());
    assert!(matches!(
        store.create_session("", now()),
        Err(Error::Store(_))
    ));
}

#[test]
fn multiple_sessions_for_one_user_keep_their_own_csrf() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");

    let (first, first_csrf) = store.create_session("u1", now()).expect("first");
    let (second, second_csrf) = store.create_session("u1", now()).expect("second");
    assert_ne!(first, second);
    assert_ne!(first_csrf, second_csrf);
    assert_eq!(store.state_view().sessions.len(), 2);

    store.delete_session(&first).expect("delete first");
    assert!(store.session(&first, now()).is_none());
    let kept = store.session(&second, now()).expect("second survives");
    assert_eq!(kept.csrf, second_csrf);

    store
        .delete_session("unknown")
        .expect("unknown token is a no-op");
    store.delete_session("").expect("empty token is a no-op");
    assert_eq!(store.state_view().sessions.len(), 1);
}

#[test]
fn expired_session_is_dropped_and_close_persists_the_removal() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");

    let created = now() - Duration::from_millis(31 * 24 * 60 * 60 * 1000);
    let (token, _) = store.create_session("u1", created).expect("session");
    let key = hash_token(&token);
    assert!(read_state(dir.path()).contains(&key));

    // Reading the expired session drops it in memory and marks the store dirty.
    block_state_path(dir.path());
    assert!(store.session(&token, now()).is_none());
    assert!(store.state_view().sessions.is_empty());
    assert!(store.close().is_err(), "dirty state must attempt a save");
    unblock_state_path(dir.path());

    // `close` already marked the store closed; `save_now` still retries.
    store.save_now().expect("retry the pending save");
    assert!(!read_state(dir.path()).contains(&key));
}

#[test]
fn create_code_replaces_the_live_code_for_one_user_only() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");

    let (first, expires_at) = store.create_code("u1", now()).expect("first");
    assert_eq!(expires_at, now_ms() + CODE_TTL_MS);
    assert_eq!(first.len(), 9);
    assert_eq!(first.as_bytes()[4], b'-');
    let normalized = normalize_pairing_code(&first).expect("formatted code normalizes");
    assert_eq!(normalized.len(), 8);
    let key = hash_token(&normalized);
    assert!(store.state_view().codes.contains_key(&key));
    assert_eq!(store.state_view().codes.len(), 1);

    let (other_user_code, _) = store.create_code("u2", now()).expect("u2 code");
    let (second, _) = store.create_code("u1", now()).expect("replacement");
    assert_eq!(
        store.state_view().codes.len(),
        2,
        "only the same user's live code is replaced"
    );

    assert!(matches!(
        store.redeem_code(&first, "Bot", "b", "", &[], now()),
        Err(Error::NotFound)
    ));
    store
        .redeem_code(&other_user_code, "Bot", "b", "", &[], now())
        .expect("another user's code is untouched");
    let (installation, _) = store
        .redeem_code(&second, "Bot", "b", "", &[], now())
        .expect("the replacement code redeems");
    assert_eq!(installation.discord_id, "u1");
}

#[test]
fn redeem_accepts_loose_formatting_and_returns_a_hashed_credential() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");

    let (code, _) = store.create_code("u1", now()).expect("code");
    let loose = format!("  {}  ", code.to_lowercase());
    let (installation, credential) = store
        .redeem_code(
            &loose,
            "  Bot  ",
            " 0.1.2-swarm+26.2 ",
            " hive ",
            &["pause".to_string()],
            now(),
        )
        .expect("loose code redeems");

    assert_eq!(installation.id, 1);
    assert_eq!(installation.discord_id, "u1");
    assert_eq!(installation.name, "Bot");
    assert_eq!(installation.build, "0.1.2-swarm+26.2");
    assert_eq!(installation.hive, "hive");
    assert_eq!(installation.capabilities, Some(vec!["pause".to_string()]));
    assert_eq!(installation.created_at, now_ms());
    assert_eq!(installation.last_seen, now_ms());
    assert!(!installation.online);
    assert!(installation.telemetry.is_none());

    assert!(credential.starts_with(CREDENTIAL_PREFIX));
    assert_eq!(credential.len(), CREDENTIAL_PREFIX.len() + 43);
    assert_ne!(installation.credential_hash, credential);
    assert_eq!(installation.credential_hash, hash_token(&credential));

    let view = store.state_view();
    let stored = view.installations.get("1").expect("installation stored");
    assert_eq!(stored.credential_hash, hash_token(&credential));
    let encoded = serde_json::to_string(&view).expect("view encodes");
    assert!(
        !encoded.contains(&credential),
        "the raw credential must never appear in the state view"
    );
    assert!(encoded.contains(&hash_token(&credential)));

    assert!(matches!(
        store.redeem_code(&code, "Bot", "b", "", &[], now()),
        Err(Error::Used)
    ));
}

#[test]
fn redeem_code_reports_not_found_expired_and_attempts() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");

    for bad in ["ZZZZ-ZZZZ", "not a code", ""] {
        assert!(
            matches!(
                store.redeem_code(bad, "Bot", "b", "", &[], now()),
                Err(Error::NotFound)
            ),
            "{bad:?} must be rejected as not found"
        );
    }

    let (expired, _) = store
        .create_code("u1", now() - Duration::from_millis(10 * 60 * 1000))
        .expect("expired code");
    let key = hash_token(&normalize_pairing_code(&expired).expect("normalizes"));
    assert!(matches!(
        store.redeem_code(&expired, "Bot", "b", "", &[], now()),
        Err(Error::Expired)
    ));
    assert!(
        store.state_view().codes.is_empty(),
        "expired code is removed"
    );
    assert!(
        !read_state(dir.path()).contains(&key),
        "the removal is persisted immediately"
    );

    // A state file with an exhausted code exercises the attempt cap without
    // touching store internals.
    let attempts_dir = TempDir::new();
    let attempts_key = hash_token("ABCDEFGH");
    write_state(
        attempts_dir.path(),
        &format!(
            r#"{{
  "users": {{}},
  "sessions": {{}},
  "codes": {{
    "{attempts_key}": {{
      "discordId": "u1",
      "createdAt": 1,
      "expiresAt": {},
      "attempts": 5
    }}
  }},
  "installations": {{}},
  "commands": {{}},
  "nextInstallationId": 1
}}
"#,
            now_ms() + 60_000
        ),
    );
    let attempts_store = Store::open(attempts_dir.path()).expect("open exhausted code");
    assert!(matches!(
        attempts_store.redeem_code("ABCD-EFGH", "Bot", "b", "", &[], now()),
        Err(Error::Attempts)
    ));
    assert!(attempts_store.state_view().codes.is_empty());
    attempts_store.close().expect("close");
}

#[test]
fn installation_allocation_is_monotonic_and_oldest_first() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");

    let (first, _) = pair(&store, "u1", now());
    let (second, _) = pair(&store, "u1", now());
    assert_eq!((first.id, second.id), (1, 2));
    assert_eq!(store.state_view().next_installation_id, 3);
    assert!(store.state_view().installations.contains_key("1"));
    assert!(store.state_view().installations.contains_key("2"));

    let listed = store.installations("u1");
    assert_eq!(
        listed
            .iter()
            .map(|installation| installation.id)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(store.installations("u2").is_empty());
    assert!(store.installation(99).is_none());

    let (code, _) = store.create_code("u1", now()).expect("third code");
    let (third, _) = store
        .redeem_code(&code, "   ", "b", "", &[], now())
        .expect("blank name uses the default");
    assert_eq!(third.id, 3);
    assert_eq!(third.name, "GoNuts client");
    assert_eq!(
        third.capabilities,
        Some(Vec::new()),
        "Go stores [] not null"
    );
}

#[test]
fn installation_lookup_returns_copies() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let (installation, _) = pair(&store, "u1", now());

    let mut copy = store.installation(installation.id).expect("installation");
    copy.name = "MUTATED".into();
    copy.capabilities
        .as_mut()
        .expect("capabilities")
        .push("MUTATED".into());
    assert_eq!(
        store.installation(installation.id).expect("again").name,
        "Bot"
    );
    assert_eq!(
        store
            .installation(installation.id)
            .expect("again")
            .capabilities,
        Some(vec!["pause".to_string()])
    );

    let mut listed = store.installations("u1");
    listed[0].name = "MUTATED".into();
    assert_eq!(store.installations("u1")[0].name, "Bot");
}

#[test]
fn installation_by_credential_matches_only_the_hash() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let (installation, credential) = pair(&store, "u1", now());

    let found = store
        .installation_by_credential(&hash_token(&credential))
        .expect("credential hash resolves");
    assert_eq!(found.id, installation.id);
    assert!(
        store.installation_by_credential(&credential).is_none(),
        "the raw credential must not match"
    );
    assert!(store.installation_by_credential("").is_none());
}

#[test]
fn rename_and_delete_enforce_ownership() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let (installation, _) = pair(&store, "u1", now());
    let id = installation.id;

    assert!(matches!(
        store.rename_installation(id, "u2", "Stolen"),
        Err(Error::NotFound)
    ));
    assert_eq!(store.installation(id).expect("still there").name, "Bot");
    assert!(matches!(
        store.rename_installation(id, "u1", "   "),
        Err(Error::Store(_))
    ));
    store
        .rename_installation(id, "u1", "  Renamed  ")
        .expect("owner rename");
    assert_eq!(store.installation(id).expect("renamed").name, "Renamed");

    assert!(matches!(
        store.delete_installation(id, "u2"),
        Err(Error::NotFound)
    ));
    assert!(store.installation(id).is_some());
    store.delete_installation(id, "u1").expect("owner delete");
    assert!(store.installation(id).is_none());
    assert!(matches!(
        store.delete_installation(id, "u1"),
        Err(Error::NotFound)
    ));
}

#[test]
fn delete_installation_removes_its_command_history() {
    let dir = TempDir::new();
    let created = now_ms();
    write_state(
        dir.path(),
        &format!(
            r#"{{
  "users": {{}},
  "sessions": {{}},
  "codes": {{}},
  "installations": {{
    "1": {{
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
    }},
    "2": {{
      "id": 2,
      "discordId": "u2",
      "name": "Other",
      "build": "b",
      "hive": "",
      "capabilities": [],
      "credentialHash": "hash-two",
      "createdAt": 2,
      "lastSeen": 2,
      "online": false
    }}
  }},
  "commands": {{
    "cmd_1": {{
      "id": "cmd_1",
      "installationId": 1,
      "discordId": "u1",
      "command": "pause",
      "createdAt": {created},
      "expiresAt": {expires},
      "state": "delivered"
    }},
    "cmd_2": {{
      "id": "cmd_2",
      "installationId": 2,
      "discordId": "u2",
      "command": "pause",
      "createdAt": {created},
      "expiresAt": {expires},
      "state": "delivered"
    }}
  }},
  "nextInstallationId": 3
}}
"#,
            expires = created + 30_000
        ),
    );
    let store = Store::open(dir.path()).expect("open");

    store
        .delete_installation(1, "u1")
        .expect("delete installation 1");
    let view = store.state_view();
    assert!(view.installations.contains_key("2"));
    assert!(!view.commands.contains_key("cmd_1"));
    assert!(
        view.commands.contains_key("cmd_2"),
        "another installation's command survives"
    );
    store.close().expect("close");
}

#[test]
fn set_capabilities_replaces_and_skips_identical_lists() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    let (installation, _) = pair(&store, "u1", now());
    let id = installation.id;

    block_state_path(dir.path());
    store
        .set_capabilities(id, &["pause".to_string()])
        .expect("an identical list is a no-op that never saves");
    assert!(
        store
            .set_capabilities(id, &["pause".to_string(), "snapshot".to_string()])
            .is_err(),
        "a changed list must attempt the blocked save"
    );
    unblock_state_path(dir.path());
    assert_eq!(
        store.installation(id).expect("installation").capabilities,
        Some(vec!["pause".to_string(), "snapshot".to_string()]),
        "the in-memory list is replaced even when the save fails"
    );
    store.save_now().expect("retry the dirty save");

    store
        .set_capabilities(
            id,
            &[
                "pause".to_string(),
                "snapshot".to_string(),
                "resume".to_string(),
            ],
        )
        .expect("replace capabilities");
    assert_eq!(
        store.installation(id).expect("installation").capabilities,
        Some(vec![
            "pause".to_string(),
            "snapshot".to_string(),
            "resume".to_string()
        ]),
        "capabilities are replaced, never merged"
    );
    store
        .set_capabilities(id, &[])
        .expect("downgrade to an empty list");
    assert_eq!(
        store.installation(id).expect("installation").capabilities,
        Some(Vec::new())
    );
    assert!(matches!(
        store.set_capabilities(999, &[]),
        Err(Error::NotFound)
    ));
}

#[test]
fn secrets_are_hashed_at_rest_and_survive_reload() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");

    store
        .upsert_user(User {
            id: "u1".into(),
            username: "user".into(),
            created_at: now_ms(),
            ..User::default()
        })
        .expect("user");
    let (code, _) = store.create_code("u1", now()).expect("code");
    let normalized = normalize_pairing_code(&code).expect("normalizes");
    let (installation, credential) = store
        .redeem_code(&code, "Bot", "b", "", &[], now())
        .expect("redeem");
    let (token, csrf) = store.create_session("u1", now()).expect("session");
    store.save_now().expect("save");
    store.close().expect("close");

    let body = read_state(dir.path());
    for secret in [&normalized, &code, &credential, &token] {
        assert!(
            !body.contains(secret.as_str()),
            "state.json persisted a raw secret"
        );
    }
    for hash in [
        hash_token(&normalized),
        hash_token(&credential),
        hash_token(&token),
    ] {
        assert!(body.contains(&hash), "state.json is missing a hash");
    }

    let reopened = Store::open(dir.path()).expect("reopen");
    let view = reopened.state_view();
    assert_eq!(view.users.len(), 1);
    assert_eq!(view.users.get("u1").expect("user").username, "user");
    assert_eq!(view.installations.len(), 1);
    assert_eq!(view.sessions.len(), 1);

    let restored = reopened
        .installation_by_credential(&hash_token(&credential))
        .expect("credential survives reload");
    assert_eq!(restored.id, installation.id);
    let resolved = reopened
        .session(&token, now())
        .expect("session survives reload");
    assert_eq!(resolved.csrf, csrf);
    assert!(matches!(
        reopened.redeem_code(&code, "Bot", "b", "", &[], now()),
        Err(Error::Used)
    ));
    reopened.close().expect("close reopened");
}

#[test]
fn oauth_states_are_persisted_peeked_and_consumed_once() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).expect("open");
    store.put_oauth_state("state-live", "verifier-live", now_ms() + 60_000);
    store.put_oauth_state("state-expired", "verifier-expired", now_ms() - 1);

    let live = store.peek_oauth_state("state-live").expect("peek");
    assert_eq!(live.verifier, "verifier-live");
    assert!(store.state_view().oauth_states.is_empty());
    let saved = read_state(dir.path());
    assert!(saved.contains("state-live"));
    assert!(saved.contains("verifier-live"));

    assert_eq!(
        store.take_oauth_state("state-live", now()).as_deref(),
        Some("verifier-live")
    );
    assert!(store.take_oauth_state("state-live", now()).is_none());
    assert!(store.take_oauth_state("state-expired", now()).is_none());
    assert!(store.peek_oauth_state("state-expired").is_none());
    assert!(!read_state(dir.path()).contains("state-expired"));
    store.close().expect("close");
}
