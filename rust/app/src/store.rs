//! Atomic persistence of the panel's single JSON state file.
//!
//! A port of `panel/internal/store`'s file and domain layer: one `state.json`
//! in the data directory, loaded once under a mutex and replaced atomically on
//! every save. The schema models live in [`crate::model`]; this module owns the
//! user, session, pairing-code, installation, presence, telemetry, and command
//! operations (Go's `UpsertUser`, `CreateSession`, `CreateCode`, `RedeemCode`,
//! `SetOnline`, `ClearOnline`, `SetTelemetry`, `AddCommand`,
//! `TransitionCommand`, `LastCommand`, and the startup pruning those records
//! need).
//!
//! Files that exist but do not decode are refused and left untouched. Missing
//! maps, `null` map entries, mismatched installation keys, and a stale
//! `nextInstallationId` are repaired on load, matching Go's `State.ensure`.
//! Reads through [`Store::state_view`] return deep copies without in-flight
//! OAuth sign-ins, exactly like Go's `Store.State`.
//!
//! Tokens, pairing codes, and installation credentials are stored only as
//! SHA-256 hashes; the raw credential is returned once from
//! [`Store::redeem_code`] and never persisted.
//!
//! A [`Sink`] is optional durable storage outside the ephemeral data
//! directory (the PostgreSQL mirror in [`crate::postgres`]).
//! [`Store::open_with_sink`] prefers the snapshot held by the sink, seeds the
//! sink from the local file when the sink is empty, and mirrors every later
//! save through one background worker that keeps only the newest pending body.
//! [`Store::close_async`] flushes the last snapshot and drains that worker.

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::crypto::{
    format_pairing_code, hash_token, normalize_pairing_code, random_pairing_code, random_token,
};
use crate::error::Error;
use crate::model::{Code, Command, Installation, OAuthState, Session, State, Telemetry, User};

/// Name of the single state file in the data directory.
pub const STATE_FILE_NAME: &str = "state.json";

/// Browser-session lifetime (Go `sessionTTL`).
const SESSION_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Pairing-code lifetime (Go `codeTTL`).
const CODE_TTL_MS: i64 = 5 * 60 * 1000;

/// Redemption attempts allowed before a pairing code is destroyed (Go
/// `maxCodeAttempts`).
const MAX_CODE_ATTEMPTS: i64 = 5;

/// Command-audit retention (Go `commandTTL`).
const COMMAND_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Commands kept in the audit ring (Go `maxCommands`).
const MAX_COMMANDS: usize = 1000;

/// Expiry applied to a command stored without one (Go `AddCommand`'s
/// `CreatedAt + 30_000`).
const COMMAND_DEFAULT_TTL_MS: i64 = 30_000;

/// Prefix of the one-shot installation credential (Go `credentialPrefix`).
const CREDENTIAL_PREFIX: &str = "gni1_";

/// Name used when pairing supplies a blank installation name (Go
/// `defaultInstallName`).
const DEFAULT_INSTALL_NAME: &str = "GoNuts client";

/// A boxed future returned by [`Sink`] methods.
///
/// The trait keeps object safety (the store holds an `Arc<dyn Sink>`) and does
/// not leak a concrete sink type into the store.
pub type SinkFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;

/// Durable storage outside the panel's ephemeral data directory (Go `Sink`).
///
/// The whole state is one opaque JSON body: exactly the bytes the store writes
/// to `state.json`, including the trailing newline.
pub trait Sink: Send + Sync {
    /// Returns the last snapshot, or `None` before the first save.
    fn load_state(&self) -> SinkFuture<'_, Option<Vec<u8>>>;

    /// Replaces the snapshot.
    fn save_state(&self, body: Vec<u8>) -> SinkFuture<'_, ()>;

    /// Releases the underlying resource.
    fn close(&self) -> SinkFuture<'_, ()>;
}

/// The panel's persistent state, serialised behind one mutex.
///
/// All methods take `&self`, so a [`std::sync::Arc<Store>`] can be shared by
/// later HTTP and relay tasks. There is no domain mutation in this task; the
/// mutex already covers the loaded state, paths, dirty flag, and close flag
/// the later methods will use.
pub struct Store {
    inner: Mutex<Inner>,
}

/// State that must not change while a save or view is in progress.
struct Inner {
    dir: PathBuf,
    path: PathBuf,
    state: State,
    dirty: bool,
    closed: bool,
    /// Background mirror to the optional sink; `None` in PostgreSQL-absent
    /// mode, where the store behaves exactly as before.
    mirror: Option<Arc<Mirror>>,
}

/// One coalescing mailbox for the mirror worker.
///
/// The slot holds at most one pending body: a newer save replaces an older
/// pending one, so a burst of telemetry writes cannot queue up. `closed` is
/// set by [`Store::close_async`] (or a premature [`Store::close`]); the worker
/// saves whatever is pending and then exits.
struct Mirror {
    slot: Mutex<MirrorSlot>,
    notify: Notify,
    handle: Mutex<Option<JoinHandle<()>>>,
    sink: Mutex<Option<Arc<dyn Sink>>>,
}

#[derive(Default)]
struct MirrorSlot {
    pending: Option<Vec<u8>>,
    closed: bool,
}

impl Mirror {
    /// Hands `body` to the worker, replacing any body still pending.
    fn enqueue(&self, body: Vec<u8>) {
        let mut slot = lock_unpoisoned(&self.slot);
        if slot.closed {
            return;
        }
        slot.pending = Some(body);
        drop(slot);
        self.notify.notify_one();
    }

    /// Stops accepting bodies and wakes the worker to drain and exit.
    fn begin_shutdown(&self) {
        lock_unpoisoned(&self.slot).closed = true;
        self.notify.notify_one();
    }

    /// Takes the newest pending body and reports whether the mailbox closed.
    fn take_pending(&self) -> (Option<Vec<u8>>, bool) {
        let mut slot = lock_unpoisoned(&self.slot);
        (slot.pending.take(), slot.closed)
    }

    /// Returns a handle to the sink for the final close, once.
    fn take_sink(&self) -> Option<Arc<dyn Sink>> {
        lock_unpoisoned(&self.sink).take()
    }
}

/// Locks a mirror mutex, recovering from poisoning.
///
/// The mailbox only ever holds a body or a flag, so a poisoned lock still
/// describes the best available state; refusing all later saves would lose
/// more than continuing.
fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Starts the single background writer that coalesces saves to `sink`.
///
/// Requires a tokio runtime: the worker awaits sink saves between store
/// writes. The caller owns the returned mailbox and must shut it down with
/// [`stop_mirror`] on error paths.
fn spawn_mirror(sink: Arc<dyn Sink>) -> Result<Arc<Mirror>, Error> {
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|_| Error::store("store: opening with a state sink requires a tokio runtime"))?;
    let mirror = Arc::new(Mirror {
        slot: Mutex::new(MirrorSlot::default()),
        notify: Notify::new(),
        handle: Mutex::new(None),
        sink: Mutex::new(Some(Arc::clone(&sink))),
    });
    let worker = Arc::clone(&mirror);
    let join = handle.spawn(async move {
        loop {
            worker.notify.notified().await;
            loop {
                let (pending, closed) = worker.take_pending();
                match pending {
                    Some(body) => {
                        // Go logs the fixed line and keeps the local snapshot;
                        // the worker stays alive for the next body.
                        if sink.save_state(body).await.is_err() {
                            eprintln!("remote state save failed; local snapshot retained");
                        }
                    }
                    None if closed => return,
                    None => break,
                }
            }
        }
    });
    *lock_unpoisoned(&mirror.handle) = Some(join);
    Ok(mirror)
}

/// Signals the mirror worker to drain and waits for it to finish.
async fn stop_mirror(mirror: &Mirror) {
    mirror.begin_shutdown();
    let handle = lock_unpoisoned(&mirror.handle).take();
    if let Some(handle) = handle {
        let _ = handle.await;
    }
}

impl Store {
    /// Loads (or creates) the state file in `data_dir`.
    ///
    /// The directory is created recursively, private on Unix. A file that
    /// exists but does not decode is reported as an error and never rewritten.
    /// A missing file starts from an empty state, which is saved immediately
    /// (Go's `store.Open`).
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Store, Error> {
        let dir = data_dir.as_ref();
        prepare_dir(dir)?;

        let path = dir.join(STATE_FILE_NAME);
        let (state, fresh, dirty) = match fs::read(&path) {
            Ok(bytes) => {
                let mut state = decode_state(&bytes)?;
                let repaired = ensure(&mut state);
                let pruned = prune(&mut state, SystemTime::now());
                (state, false, repaired || pruned)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (new_state(), true, false),
            Err(error) => {
                return Err(Error::store(format!("store: read state.json: {error}")));
            }
        };

        let store = Store {
            inner: Mutex::new(Inner {
                dir: dir.to_path_buf(),
                path,
                state,
                dirty,
                closed: false,
                mirror: None,
            }),
        };
        if fresh {
            store.save_now()?;
        }
        Ok(store)
    }

    /// Opens the state directory, prefers the snapshot held by `sink`, and
    /// mirrors every later save to it (Go `OpenWithSink`).
    ///
    /// Precedence, corruption, and seeding match Go exactly:
    ///
    /// - A sink snapshot wins over the local file. A sink that reports an error
    ///   aborts the open; a corrupt snapshot (anything but a JSON object) is
    ///   refused instead of overwritten. The snapshot is then written to
    ///   `state.json`, pruned, and mirrored back.
    /// - With an empty sink, the local file is loaded (repairs and pruning
    ///   included), saved, and mirrored to the sink as a best-effort seed.
    /// - A fresh directory starts from an empty state, saves it, and mirrors it
    ///   through the background worker.
    ///
    /// Requires a tokio runtime for the sink and mirror worker. The store lock
    /// is never held across an await.
    pub async fn open_with_sink(
        data_dir: impl AsRef<Path>,
        sink: Arc<dyn Sink>,
    ) -> Result<Store, Error> {
        let dir = data_dir.as_ref();
        if let Err(error) = prepare_dir(dir) {
            let _ = sink.close().await;
            return Err(error);
        }
        let path = dir.join(STATE_FILE_NAME);

        let remote = match sink.load_state().await {
            Ok(remote) => remote,
            Err(error) => {
                let _ = sink.close().await;
                return Err(Error::store(format!("restore remote state: {error}")));
            }
        };

        if let Some(body) = remote {
            let mut state = match decode_remote_state(&body) {
                Ok(state) => state,
                Err(error) => {
                    let _ = sink.close().await;
                    return Err(error);
                }
            };
            let repaired = ensure(&mut state);
            let pruned = prune(&mut state, SystemTime::now());
            let mirror = match spawn_mirror(Arc::clone(&sink)) {
                Ok(mirror) => mirror,
                Err(error) => {
                    let _ = sink.close().await;
                    return Err(error);
                }
            };
            let mut inner = Inner {
                dir: dir.to_path_buf(),
                path,
                state,
                dirty: repaired || pruned,
                closed: false,
                mirror: Some(Arc::clone(&mirror)),
            };
            if let Err(error) = save_locked(&mut inner) {
                stop_mirror(&mirror).await;
                let _ = sink.close().await;
                return Err(error);
            }
            return Ok(Store {
                inner: Mutex::new(inner),
            });
        }

        // No remote snapshot: load the local file, then seed the sink from it.
        let mirror = match spawn_mirror(Arc::clone(&sink)) {
            Ok(mirror) => mirror,
            Err(error) => {
                let _ = sink.close().await;
                return Err(error);
            }
        };
        let (state, fresh, dirty) = match fs::read(&path) {
            Ok(bytes) => match decode_state(&bytes) {
                Ok(mut state) => {
                    let repaired = ensure(&mut state);
                    let pruned = prune(&mut state, SystemTime::now());
                    (state, false, repaired || pruned)
                }
                Err(error) => {
                    stop_mirror(&mirror).await;
                    let _ = sink.close().await;
                    return Err(error);
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => (new_state(), true, false),
            Err(error) => {
                stop_mirror(&mirror).await;
                let _ = sink.close().await;
                return Err(Error::store(format!("store: read state.json: {error}")));
            }
        };
        let mut inner = Inner {
            dir: dir.to_path_buf(),
            path,
            state,
            dirty,
            closed: false,
            mirror: Some(Arc::clone(&mirror)),
        };
        if let Err(error) = save_locked(&mut inner) {
            stop_mirror(&mirror).await;
            let _ = sink.close().await;
            return Err(error);
        }
        if !fresh && let Ok(body) = encode_state(&inner.state) {
            // Go also seeds the sink synchronously here; a failed seed is
            // ignored because the local file remains authoritative.
            let _ = sink.save_state(body.into_bytes()).await;
        }
        Ok(Store {
            inner: Mutex::new(inner),
        })
    }

    /// Returns a deep copy of the whole state, without OAuth sign-ins.
    ///
    /// This is Go's `Store.State` view: diagnostics and tests can inspect and
    /// mutate the copy without touching the persisted state or the internal
    /// maps. In-flight OAuth entries stay internal to the store.
    pub fn state_view(&self) -> State {
        self.lock().state.view()
    }

    /// Stores the latest Discord profile for a user (Go `UpsertUser`).
    ///
    /// A zero `created_at` in `user` keeps the timestamp already stored for
    /// that id, so a later profile refresh cannot reset the account age. The
    /// write is not rolled back when persistence fails: the store keeps the
    /// new profile in memory, marks itself dirty, and reports the save error.
    pub fn upsert_user(&self, user: User) -> Result<(), Error> {
        if user.id.is_empty() {
            return Err(Error::store("store: user id is required"));
        }
        let mut inner = self.lock();
        let mut user = user;
        if user.created_at == 0
            && let Some(existing) = inner.state.users.get(&user.id)
        {
            user.created_at = existing.created_at;
        }
        inner.state.users.insert(user.id.clone(), user);
        persist_locked(&mut inner)
    }

    /// Returns a copy of the stored user (Go `User`).
    pub fn user(&self, id: &str) -> Option<User> {
        self.lock().state.users.get(id).cloned()
    }

    /// Creates a browser session and returns its raw token and CSRF secret
    /// (Go `CreateSession`). Only the token hash is stored.
    ///
    /// The session expires after 30 days from `now`. When the save fails the
    /// freshly inserted session is removed again, so a failed login cannot
    /// leave an in-memory session behind.
    pub fn create_session(
        &self,
        discord_id: &str,
        now: SystemTime,
    ) -> Result<(String, String), Error> {
        if discord_id.is_empty() {
            return Err(Error::store("store: discord id is required"));
        }
        let token = random_token(32)?;
        let csrf = random_token(32)?;
        let now_ms = unix_millis(now);
        let session = Session {
            discord_id: discord_id.to_owned(),
            csrf: csrf.clone(),
            created_at: now_ms,
            expires_at: now_ms + SESSION_TTL_MS,
        };
        let key = hash_token(&token);
        let mut inner = self.lock();
        inner.state.sessions.insert(key.clone(), session);
        if let Err(error) = persist_locked(&mut inner) {
            inner.state.sessions.remove(&key);
            return Err(error);
        }
        Ok((token, csrf))
    }

    /// Resolves a raw session token (Go `Session`).
    ///
    /// An expired session is dropped in memory and the store is marked dirty;
    /// the removal reaches disk on the next save or [`Store::close`], matching
    /// Go's lazy expiry.
    pub fn session(&self, token: &str, now: SystemTime) -> Option<Session> {
        if token.is_empty() {
            return None;
        }
        let key = hash_token(token);
        let mut inner = self.lock();
        let session = inner.state.sessions.get(&key)?.clone();
        if session.expires_at <= unix_millis(now) {
            inner.state.sessions.remove(&key);
            inner.dirty = true;
            return None;
        }
        Some(session)
    }

    /// Removes the session for a raw token (Go `DeleteSession`).
    ///
    /// Unknown or empty tokens are a no-op. The deletion is not rolled back
    /// when the save fails; the store stays dirty and retries later.
    pub fn delete_session(&self, token: &str) -> Result<(), Error> {
        if token.is_empty() {
            return Ok(());
        }
        let key = hash_token(token);
        let mut inner = self.lock();
        if inner.state.sessions.remove(&key).is_none() {
            return Ok(());
        }
        persist_locked(&mut inner)
    }

    /// Records an in-flight OAuth sign-in (Go `PutOAuthState`). Save failures
    /// are ignored, matching Go: any later save includes the entry.
    pub fn put_oauth_state(&self, state: &str, verifier: &str, expires_at: i64) {
        let mut inner = self.lock();
        inner.state.oauth_states.insert(
            state.to_owned(),
            OAuthState {
                verifier: verifier.to_owned(),
                expires_at,
            },
        );
        let _ = persist_locked(&mut inner);
    }

    /// Reads an OAuth entry without consuming it (Go `PeekOAuthState`).
    pub fn peek_oauth_state(&self, state: &str) -> Option<OAuthState> {
        self.lock().state.oauth_states.get(state).cloned()
    }

    /// Consumes an OAuth entry and returns its verifier only when fresh (Go
    /// `TakeOAuthState`). Expired entries are removed and produce `None`.
    pub fn take_oauth_state(&self, state: &str, now: SystemTime) -> Option<String> {
        let mut inner = self.lock();
        let entry = inner.state.oauth_states.remove(state)?;
        let _ = persist_locked(&mut inner);
        if entry.expires_at <= unix_millis(now) {
            return None;
        }
        Some(entry.verifier)
    }

    /// Replaces any live pairing code for the user and returns the new code
    /// formatted as `ABCD-EFGH` with its expiry in Unix milliseconds (Go
    /// `CreateCode`).
    ///
    /// Codes for other users are left alone. When the save fails only the new
    /// entry is removed; earlier codes for the same user stay deleted, exactly
    /// like Go's rollback.
    pub fn create_code(&self, discord_id: &str, now: SystemTime) -> Result<(String, i64), Error> {
        if discord_id.is_empty() {
            return Err(Error::store("store: discord id is required"));
        }
        let code = random_pairing_code()?;
        let now_ms = unix_millis(now);
        let expires_at = now_ms + CODE_TTL_MS;
        let key = hash_token(&code);
        let entry = Code {
            discord_id: discord_id.to_owned(),
            created_at: now_ms,
            expires_at,
            attempts: 0,
            used_at: 0,
        };
        let mut inner = self.lock();
        inner
            .state
            .codes
            .retain(|_, existing| existing.discord_id != discord_id);
        inner.state.codes.insert(key.clone(), entry);
        if let Err(error) = persist_locked(&mut inner) {
            inner.state.codes.remove(&key);
            return Err(error);
        }
        Ok((format_pairing_code(&code), expires_at))
    }

    /// Consumes a pairing code and creates the installation it grants (Go
    /// `RedeemCode`).
    ///
    /// The returned credential is shown once; only its hash is stored. Errors
    /// map Go's sentinels: [`Error::NotFound`] for malformed or unknown codes,
    /// [`Error::Used`] after a successful redemption, [`Error::Expired`] past
    /// the TTL, and [`Error::Attempts`] once the attempt cap is exceeded. An
    /// expired or exhausted code is removed and the removal persisted.
    pub fn redeem_code(
        &self,
        code: &str,
        name: &str,
        build: &str,
        hive: &str,
        capabilities: &[String],
        now: SystemTime,
    ) -> Result<(Installation, String), Error> {
        let Some(normalized) = normalize_pairing_code(code) else {
            return Err(Error::NotFound);
        };
        let key = hash_token(&normalized);
        let now_ms = unix_millis(now);
        let mut inner = self.lock();

        let Some(entry) = inner.state.codes.get(&key) else {
            return Err(Error::NotFound);
        };
        if entry.used_at > 0 {
            return Err(Error::Used);
        }
        if now_ms >= entry.expires_at {
            inner.state.codes.remove(&key);
            let _ = persist_locked(&mut inner);
            return Err(Error::Expired);
        }
        let attempts = entry.attempts + 1;
        let discord_id = entry.discord_id.clone();
        if attempts > MAX_CODE_ATTEMPTS {
            inner.state.codes.remove(&key);
            let _ = persist_locked(&mut inner);
            return Err(Error::Attempts);
        }
        if let Some(entry) = inner.state.codes.get_mut(&key) {
            entry.attempts = attempts;
        }

        let credential = format!("{CREDENTIAL_PREFIX}{}", random_token(32)?);
        let id = match inner.state.next_installation_id {
            id if id > 0 => id,
            _ => 1,
        };
        inner.state.next_installation_id = id + 1;
        if let Some(entry) = inner.state.codes.get_mut(&key) {
            entry.used_at = now_ms;
        }

        let installation = create_installation(
            id,
            InstallationSeed {
                discord_id: &discord_id,
                name,
                build,
                hive,
                capabilities,
                credential: &credential,
                now_ms,
            },
        );
        let installation_key = id.to_string();
        inner
            .state
            .installations
            .insert(installation_key.clone(), installation.clone());
        if let Err(error) = persist_locked(&mut inner) {
            inner.state.installations.remove(&installation_key);
            return Err(error);
        }
        Ok((installation, credential))
    }

    /// Returns a copy of one installation (Go `Installation`).
    pub fn installation(&self, id: i64) -> Option<Installation> {
        self.lock()
            .state
            .installations
            .get(&id.to_string())
            .cloned()
    }

    /// Looks up an installation by the hash of its bearer credential (Go
    /// `InstallationByCredential`). The raw credential never reaches the store.
    pub fn installation_by_credential(&self, hash: &str) -> Option<Installation> {
        if hash.is_empty() {
            return None;
        }
        self.lock()
            .state
            .installations
            .values()
            .find(|installation| installation.credential_hash == hash)
            .cloned()
    }

    /// Returns copies of a user's installations, oldest first (Go
    /// `InstallationsFor`).
    pub fn installations(&self, discord_id: &str) -> Vec<Installation> {
        let inner = self.lock();
        let mut out: Vec<Installation> = inner
            .state
            .installations
            .values()
            .filter(|installation| installation.discord_id == discord_id)
            .cloned()
            .collect();
        out.sort_by_key(|installation| installation.id);
        out
    }

    /// Renames an installation owned by `discord_id` (Go `RenameInstallation`).
    ///
    /// Unknown installations and installations owned by another user both
    /// report [`Error::NotFound`], so the caller cannot probe for foreign ids.
    pub fn rename_installation(&self, id: i64, discord_id: &str, name: &str) -> Result<(), Error> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::store("store: installation name is required"));
        }
        let mut inner = self.lock();
        let Some(installation) = inner.state.installations.get_mut(&id.to_string()) else {
            return Err(Error::NotFound);
        };
        if installation.discord_id != discord_id {
            return Err(Error::NotFound);
        }
        installation.name = name.to_owned();
        persist_locked(&mut inner)
    }

    /// Deletes an installation owned by `discord_id` together with its command
    /// history (Go `DeleteInstallation`).
    pub fn delete_installation(&self, id: i64, discord_id: &str) -> Result<(), Error> {
        let mut inner = self.lock();
        let key = id.to_string();
        let owned = inner
            .state
            .installations
            .get(&key)
            .is_some_and(|installation| installation.discord_id == discord_id);
        if !owned {
            return Err(Error::NotFound);
        }
        inner.state.installations.remove(&key);
        inner
            .state
            .commands
            .retain(|_, command| command.installation_id != id);
        persist_locked(&mut inner)
    }

    /// Replaces the capability list reported by the client's most recent
    /// authenticated hello (Go `SetCapabilities`).
    ///
    /// Replacing rather than merging makes mod upgrades and downgrades visible
    /// without re-pairing. An identical list is a no-op and does not touch the
    /// state file.
    pub fn set_capabilities(&self, id: i64, capabilities: &[String]) -> Result<(), Error> {
        let mut inner = self.lock();
        let Some(installation) = inner.state.installations.get_mut(&id.to_string()) else {
            return Err(Error::NotFound);
        };
        let current = installation.capabilities.as_deref().unwrap_or(&[]);
        if current == capabilities {
            return Ok(());
        }
        installation.capabilities = Some(capabilities.to_vec());
        persist_locked(&mut inner)
    }

    /// Records connection presence and persists immediately (Go `SetOnline`).
    ///
    /// `last_seen` only moves forward, so a delayed presence update cannot make
    /// an installation look older than a frame already recorded. Unknown
    /// installations report [`Error::NotFound`].
    pub fn set_online(&self, id: i64, online: bool, now: SystemTime) -> Result<(), Error> {
        let mut inner = self.lock();
        let Some(installation) = inner.state.installations.get_mut(&id.to_string()) else {
            return Err(Error::NotFound);
        };
        installation.online = online;
        let now_ms = unix_millis(now);
        if now_ms > installation.last_seen {
            installation.last_seen = now_ms;
        }
        persist_locked(&mut inner)
    }

    /// Clears every persisted presence flag (Go `ClearOnline`).
    ///
    /// The relay calls this when it starts: after a crash no socket is live, so
    /// stored `online` values are stale until clients reconnect. Nothing is
    /// written when no installation was flagged online.
    pub fn clear_online(&self) -> Result<(), Error> {
        let mut inner = self.lock();
        let mut changed = false;
        for installation in inner.state.installations.values_mut() {
            if installation.online {
                installation.online = false;
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        persist_locked(&mut inner)
    }

    /// Keeps the latest telemetry frame for an installation (Go `SetTelemetry`).
    ///
    /// The frame is deep-copied (Go `CloneTelemetry`), so the caller keeps
    /// ownership of its value; `None` clears the stored frame. The change only
    /// marks the store dirty: [`Store::save_now`] or [`Store::close`] writes it,
    /// which keeps a burst of frames to one disk write.
    pub fn set_telemetry(
        &self,
        id: i64,
        telemetry: Option<&Telemetry>,
        now: SystemTime,
    ) -> Result<(), Error> {
        let mut inner = self.lock();
        let Some(installation) = inner.state.installations.get_mut(&id.to_string()) else {
            return Err(Error::NotFound);
        };
        installation.telemetry = telemetry.cloned();
        let now_ms = unix_millis(now);
        if now_ms > installation.last_seen {
            installation.last_seen = now_ms;
        }
        inner.dirty = true;
        Ok(())
    }

    /// Records a command sent to an installation (Go `AddCommand`).
    ///
    /// A zero `created_at` becomes `now`; a zero `expires_at` becomes
    /// `created_at` plus 30 seconds. The audit is pruned for age and ring size
    /// before the state is persisted, exactly like Go.
    pub fn add_command(&self, command: Command, now: SystemTime) -> Result<(), Error> {
        if command.id.is_empty() {
            return Err(Error::store("store: command id is required"));
        }
        let mut command = command;
        let now_ms = unix_millis(now);
        if command.created_at == 0 {
            command.created_at = now_ms;
        }
        if command.expires_at == 0 {
            command.expires_at = command.created_at + COMMAND_DEFAULT_TTL_MS;
        }
        let mut inner = self.lock();
        inner.state.commands.insert(command.id.clone(), command);
        prune_commands(&mut inner.state, now);
        persist_locked(&mut inner)
    }

    /// Moves a command owned by `installation_id` from one of the `from` states
    /// to `to` (Go `TransitionCommand`).
    ///
    /// Unknown commands, commands owned by another installation, and illegal
    /// transitions are ignored. A non-empty `reason` replaces the stored one.
    /// It reports whether the transition was recorded and persisted; when the
    /// save fails the in-memory state keeps the new state and the store stays
    /// dirty, exactly like Go.
    pub fn transition_command(
        &self,
        id: &str,
        installation_id: i64,
        from: &[&str],
        to: &str,
        reason: &str,
    ) -> bool {
        if id.is_empty() || from.is_empty() {
            return false;
        }
        let mut inner = self.lock();
        let Some(command) = inner.state.commands.get_mut(id) else {
            return false;
        };
        if command.installation_id != installation_id || !from.contains(&command.state.as_str()) {
            return false;
        }
        command.state = to.to_owned();
        if !reason.is_empty() {
            command.reason = reason.to_owned();
        }
        persist_locked(&mut inner).is_ok()
    }

    /// Returns a copy of the newest command for an installation (Go
    /// `LastCommand`).
    ///
    /// "Newest" is the greatest `created_at`, with the lexicographically
    /// greater id breaking a tie, so equal timestamps stay deterministic.
    /// `None` means the installation has no command history.
    pub fn last_command(&self, installation_id: i64) -> Option<Command> {
        let inner = self.lock();
        inner
            .state
            .commands
            .values()
            .filter(|command| command.installation_id == installation_id)
            .max_by(|left, right| {
                left.created_at
                    .cmp(&right.created_at)
                    .then_with(|| left.id.cmp(&right.id))
            })
            .cloned()
    }

    /// Writes the current state to disk now.
    ///
    /// The write is atomic (temp file, sync, rename). If it fails, the previous
    /// file is left in place and the store stays dirty, so a later call (or
    /// [`Store::close`]) retries instead of silently losing the change.
    pub fn save_now(&self) -> Result<(), Error> {
        let mut inner = self.lock();
        persist_locked(&mut inner)
    }

    /// Flushes pending changes and marks the store closed.
    ///
    /// Safe to call more than once: the first call saves only when the state is
    /// dirty, and later calls do nothing. A failed save leaves the store dirty,
    /// so an explicit [`Store::save_now`] can retry after `close`.
    ///
    /// A store opened with a sink must be closed with [`Store::close_async`],
    /// which also drains the mirror. This synchronous call still flushes the
    /// local file and stops the worker from accepting new bodies, but it
    /// returns an error because it cannot await the final sink save.
    pub fn close(&self) -> Result<(), Error> {
        let (result, mirror) = self.close_local();
        let Some(mirror) = mirror else {
            return result;
        };
        mirror.begin_shutdown();
        result.and(Err(Error::store(
            "store: close_async is required to drain the configured state sink",
        )))
    }

    /// Flushes pending changes, drains the state mirror, and closes the sink.
    ///
    /// This is the close Go's `Store.Close` performs: the last snapshot is
    /// handed to the worker, the worker is awaited (so the newest pending body
    /// reaches the sink), and only then is the sink closed. Safe to call more
    /// than once and safe after a synchronous [`Store::close`].
    pub async fn close_async(&self) -> Result<(), Error> {
        let (result, mirror) = self.close_local();
        let Some(mirror) = mirror else {
            return result;
        };
        stop_mirror(&mirror).await;
        if let Some(sink) = mirror.take_sink() {
            let _ = sink.close().await;
        }
        result
    }

    /// Marks the store closed and flushes a dirty state, returning the mirror
    /// it owns (if any) so the caller can decide how to drain it.
    fn close_local(&self) -> (Result<(), Error>, Option<Arc<Mirror>>) {
        let mut inner = self.lock();
        let mirror = inner.mirror.clone();
        if inner.closed {
            return (Ok(()), mirror);
        }
        inner.closed = true;
        let result = if inner.dirty {
            persist_locked(&mut inner)
        } else {
            Ok(())
        };
        (result, mirror)
    }

    /// Locks the interior. A poisoned mutex is recovered from: every mutation
    /// is either in memory or already attempted on disk, so the loaded state
    /// remains the best available copy and refusing all later calls would be
    /// worse than continuing (Go has the same no-poison mutex semantics).
    fn lock(&self) -> MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// An empty state, matching Go's `newState`.
fn new_state() -> State {
    State {
        next_installation_id: 1,
        ..State::default()
    }
}

/// Inputs for the private installation allocation used by
/// [`Store::redeem_code`].
struct InstallationSeed<'a> {
    discord_id: &'a str,
    name: &'a str,
    build: &'a str,
    hive: &'a str,
    capabilities: &'a [String],
    credential: &'a str,
    now_ms: i64,
}

/// Builds a fresh installation for a redeemed pairing code, matching the
/// allocation Go performs inline in `RedeemCode` (Go exposes no public
/// `CreateInstallation`).
fn create_installation(id: i64, seed: InstallationSeed<'_>) -> Installation {
    Installation {
        id,
        discord_id: seed.discord_id.to_owned(),
        name: install_name(seed.name),
        build: seed.build.trim().to_owned(),
        hive: seed.hive.trim().to_owned(),
        capabilities: Some(seed.capabilities.to_vec()),
        credential_hash: hash_token(seed.credential),
        created_at: seed.now_ms,
        last_seen: seed.now_ms,
        telemetry: None,
        online: false,
    }
}

/// Applies Go's `installName`: trim, falling back to the default for blanks.
fn install_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        DEFAULT_INSTALL_NAME.to_owned()
    } else {
        name.to_owned()
    }
}

/// Converts a wall-clock instant to Unix milliseconds like Go's
/// `time.Time.UnixMilli`.
fn unix_millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(error) => {
            let millis = i64::try_from(error.duration().as_millis()).unwrap_or(i64::MAX);
            -millis
        }
    }
}

/// Validates and creates the data directory (Go's guard plus `MkdirAll`).
fn prepare_dir(dir: &Path) -> Result<(), Error> {
    if dir.as_os_str().is_empty() || dir.to_string_lossy().trim().is_empty() {
        return Err(Error::store("store: data directory is required"));
    }
    create_private_dir(dir)
        .map_err(|error| Error::store(format!("store: create data directory: {error}")))
}

/// Decodes a remote snapshot, refusing anything that is not a JSON object
/// (Go's `OpenWithSink` validation).
fn decode_remote_state(bytes: &[u8]) -> Result<State, Error> {
    let trimmed = bytes.trim_ascii();
    if trimmed.is_empty() || trimmed[0] != b'{' {
        return Err(Error::store(
            "remote state is corrupt: expected JSON object",
        ));
    }
    serde_json::from_slice(bytes)
        .map_err(|error| Error::store(format!("remote state is corrupt: {error}")))
}

/// Decodes a state file, refusing anything that is not a JSON object.
///
/// The caller must not have written the file: a corrupt file is reported so an
/// operator can inspect it, never silently reset.
fn decode_state(bytes: &[u8]) -> Result<State, Error> {
    let trimmed = bytes.trim_ascii();
    if trimmed.is_empty() || trimmed[0] != b'{' {
        return Err(Error::store(
            "state.json is corrupt: expected a JSON object",
        ));
    }
    serde_json::from_slice(bytes)
        .map_err(|error| Error::store(format!("state.json is corrupt: {error}")))
}

/// Repairs a decoded state like Go's `State.ensure` and reports whether
/// anything changed.
///
/// Missing maps and `null` entries were already normalised by the model's
/// deserializer. Here the installation map is rebuilt under canonical decimal
/// keys, entries without a positive id are dropped, and `nextInstallationId`
/// is raised above the largest id (or to 1) so the next pairing cannot reuse
/// an identifier. A repair marks the store dirty, so the corrected state is
/// written by the next save or [`Store::close`].
fn ensure(state: &mut State) -> bool {
    let mut changed = false;
    let installations = std::mem::take(&mut state.installations);
    let original_len = installations.len();
    let mut repaired = BTreeMap::new();
    let mut max_id = 0;
    for (key, installation) in installations {
        if installation.id <= 0 {
            continue;
        }
        max_id = max_id.max(installation.id);
        let canonical = installation.id.to_string();
        if key != canonical {
            changed = true;
        }
        repaired.insert(canonical, installation);
    }
    if repaired.len() != original_len {
        changed = true;
    }
    state.installations = repaired;

    if state.next_installation_id <= max_id {
        state.next_installation_id = max_id + 1;
        changed = true;
    }
    if state.next_installation_id <= 0 {
        state.next_installation_id = 1;
        changed = true;
    }
    changed
}

/// Drops expired sessions, pairing codes, OAuth sign-ins, and stale commands
/// (Go `State.prune`). It reports whether anything was removed.
fn prune(state: &mut State, now: SystemTime) -> bool {
    let now_ms = unix_millis(now);
    let mut changed = false;

    let sessions_before = state.sessions.len();
    state
        .sessions
        .retain(|_, session| session.expires_at > now_ms);
    changed |= state.sessions.len() != sessions_before;

    let codes_before = state.codes.len();
    state.codes.retain(|_, code| code.expires_at > now_ms);
    changed |= state.codes.len() != codes_before;

    let oauth_before = state.oauth_states.len();
    state
        .oauth_states
        .retain(|_, entry| entry.expires_at > now_ms);
    changed |= state.oauth_states.len() != oauth_before;

    if prune_commands(state, now) {
        changed = true;
    }
    changed
}

/// Enforces the age and ring-size limits on the command audit (Go
/// `pruneCommands`). It reports whether anything was removed.
///
/// Commands created before the seven-day cutoff are dropped, then the oldest
/// entries beyond [`MAX_COMMANDS`] are removed. Ring order is `createdAt`
/// ascending with the map key ascending as the tie-break, so an equal-time
/// burst drops the lexicographically smallest ids first.
fn prune_commands(state: &mut State, now: SystemTime) -> bool {
    let mut changed = false;
    let cutoff = unix_millis(now).saturating_sub(COMMAND_TTL_MS);

    let before = state.commands.len();
    state
        .commands
        .retain(|_, command| command.created_at >= cutoff);
    changed |= state.commands.len() != before;

    if state.commands.len() > MAX_COMMANDS {
        let mut entries: Vec<(String, i64)> = state
            .commands
            .iter()
            .map(|(id, command)| (id.clone(), command.created_at))
            .collect();
        entries.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
        let excess = state.commands.len() - MAX_COMMANDS;
        for (id, _) in entries.into_iter().take(excess) {
            changed |= state.commands.remove(&id).is_some();
        }
    }
    changed
}

/// Encodes state exactly as the Go panel writes it: two-space indentation and
/// one trailing newline.
fn encode_state(state: &State) -> Result<String, Error> {
    let mut body = serde_json::to_string_pretty(state)
        .map_err(|error| Error::store(format!("store: encode state: {error}")))?;
    body.push('\n');
    Ok(body)
}

/// Saves immediately and keeps the store dirty when the write fails.
fn persist_locked(inner: &mut Inner) -> Result<(), Error> {
    match save_locked(inner) {
        Ok(()) => Ok(()),
        Err(error) => {
            inner.dirty = true;
            Err(error)
        }
    }
}

/// Writes the state atomically: temp file in the same directory, flush, sync,
/// rename over the target, then a best-effort parent-directory sync.
///
/// The temp file is removed on every failure path, so no partial file is ever
/// visible under `state.json` and no `.tmp` litter is left behind.
fn save_locked(inner: &mut Inner) -> Result<(), Error> {
    let body = encode_state(&inner.state)?;
    let mut temp = TempStateFile::create(&inner.dir)
        .map_err(|error| Error::store(format!("store: create state temp: {error}")))?;

    write_temp_body(&mut temp, body.as_bytes())?;

    fs::rename(temp.path(), &inner.path)
        .map_err(|error| Error::store(format!("store: replace state: {error}")))?;
    temp.disarm();
    sync_directory(&inner.dir);

    inner.dirty = false;
    // Mirror only after the local file is durable, like Go's saveLocked: a
    // failed local write never advances the remote snapshot.
    if let Some(mirror) = inner.mirror.as_ref() {
        mirror.enqueue(body.into_bytes());
    }
    Ok(())
}

/// Fills, chmods, flushes, and syncs the temp file, then closes it so the
/// rename is legal on every platform (Windows cannot replace an open file).
fn write_temp_body(temp: &mut TempStateFile, body: &[u8]) -> Result<(), Error> {
    {
        let file = temp
            .file_mut()
            .map_err(|error| Error::store(format!("store: open state temp: {error}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|error| Error::store(format!("store: chmod state temp: {error}")))?;
        }
        file.write_all(body)
            .map_err(|error| Error::store(format!("store: write state temp: {error}")))?;
        file.flush()
            .map_err(|error| Error::store(format!("store: flush state temp: {error}")))?;
        file.sync_all()
            .map_err(|error| Error::store(format!("store: sync state temp: {error}")))?;
    }
    temp.close();
    Ok(())
}

/// Creates the data directory, private on Unix (`os.MkdirAll(dir, 0700)`).
fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Best-effort parent-directory sync after the rename. Directory handles are
/// not syncable on Windows, and a sync failure here must not undo the save.
fn sync_directory(dir: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// A uniquely named temp file in the state directory. Dropping it closes the
/// handle and, unless disarmed by a successful rename, removes the file.
struct TempStateFile {
    path: PathBuf,
    file: Option<fs::File>,
    armed: bool,
}

impl TempStateFile {
    fn create(dir: &Path) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        for _ in 0..128 {
            let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(
                ".state-{}-{nanos}-{serial}.tmp",
                std::process::id()
            ));
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                        armed: true,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "state temp name exhausted",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn file_mut(&mut self) -> io::Result<&mut fs::File> {
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("state temp is already closed"))
    }

    fn close(&mut self) {
        self.file.take();
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempStateFile {
    fn drop(&mut self) {
        self.close();
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn store_is_safe_to_share_behind_arc() {
        assert_send_sync::<Store>();
    }

    #[test]
    fn new_state_matches_go_defaults() {
        let state = new_state();
        assert_eq!(state.next_installation_id, 1);
        assert!(state.users.is_empty());
        assert!(state.oauth_states.is_empty());
    }

    #[test]
    fn mirror_keeps_only_the_newest_pending_snapshot() {
        let mirror = Mirror {
            slot: Mutex::new(MirrorSlot::default()),
            notify: Notify::new(),
            handle: Mutex::new(None),
            sink: Mutex::new(None),
        };
        mirror.enqueue(b"first".to_vec());
        mirror.enqueue(b"second".to_vec());
        assert_eq!(mirror.take_pending(), (Some(b"second".to_vec()), false));

        mirror.begin_shutdown();
        mirror.enqueue(b"after-close".to_vec());
        assert_eq!(mirror.take_pending(), (None, true));
    }
}
