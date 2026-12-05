//! Atomic persistence of the panel's single JSON state file.
//!
//! A port of `panel/internal/store`'s file layer: one `state.json` in the data
//! directory, loaded once under a mutex and replaced atomically on every save.
//! The schema models live in [`crate::model`]; domain mutations (sessions,
//! pairing codes, commands, telemetry) belong to the later store task and are
//! deliberately absent here.
//!
//! Files that exist but do not decode are refused and left untouched. Missing
//! maps, `null` map entries, mismatched installation keys, and a stale
//! `nextInstallationId` are repaired on load, matching Go's `State.ensure`.
//! Reads through [`Store::state_view`] return deep copies without in-flight
//! OAuth sign-ins, exactly like Go's `Store.State`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::Error;
use crate::model::State;

/// Name of the single state file in the data directory.
pub const STATE_FILE_NAME: &str = "state.json";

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
        if dir.as_os_str().is_empty() || dir.to_string_lossy().trim().is_empty() {
            return Err(Error::store("store: data directory is required"));
        }
        create_private_dir(dir)
            .map_err(|error| Error::store(format!("store: create data directory: {error}")))?;

        let path = dir.join(STATE_FILE_NAME);
        let (state, fresh) = match fs::read(&path) {
            Ok(bytes) => {
                let mut state = decode_state(&bytes)?;
                ensure(&mut state);
                (state, false)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (new_state(), true),
            Err(error) => {
                return Err(Error::store(format!("store: read state.json: {error}")));
            }
        };

        let store = Store {
            inner: Mutex::new(Inner {
                dir: dir.to_path_buf(),
                path,
                state,
                dirty: false,
                closed: false,
            }),
        };
        if fresh {
            store.save_now()?;
        }
        Ok(store)
    }

    /// Returns a deep copy of the whole state, without OAuth sign-ins.
    ///
    /// This is Go's `Store.State` view: diagnostics and tests can inspect and
    /// mutate the copy without touching the persisted state or the internal
    /// maps. In-flight OAuth entries stay internal to the store.
    pub fn state_view(&self) -> State {
        self.lock().state.view()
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
    pub fn close(&self) -> Result<(), Error> {
        let mut inner = self.lock();
        if inner.closed {
            return Ok(());
        }
        inner.closed = true;
        if inner.dirty {
            return persist_locked(&mut inner);
        }
        Ok(())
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

/// Repairs a decoded state like Go's `State.ensure`.
///
/// Missing maps and `null` entries were already normalised by the model's
/// deserializer. Here the installation map is rebuilt under canonical decimal
/// keys, entries without a positive id are dropped, and `nextInstallationId`
/// is raised above the largest id (or to 1) so the next pairing cannot reuse
/// an identifier.
fn ensure(state: &mut State) {
    let installations = std::mem::take(&mut state.installations);
    let mut repaired = BTreeMap::new();
    let mut max_id = 0;
    for (_, installation) in installations {
        if installation.id <= 0 {
            continue;
        }
        max_id = max_id.max(installation.id);
        repaired.insert(installation.id.to_string(), installation);
    }
    state.installations = repaired;

    if state.next_installation_id <= max_id {
        state.next_installation_id = max_id + 1;
    }
    if state.next_installation_id <= 0 {
        state.next_installation_id = 1;
    }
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
}
