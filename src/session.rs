//! Session persistence: queue snapshot + playback position (`session.json`).
//!
//! Reads and writes coordinate through a dedicated per-profile OS lock
//! (`session.lock`, next to `session.json`): concurrent session saves are
//! serialized across threads/processes, and the startup loader only quarantines
//! a corrupt file while holding that lock (busy lock → defaults, no read/rename).
//! A dedicated lock (instead of `config.lock`) keeps background `config.json`
//! writes from ever making the loader fall back to defaults.
//!
//! Saves additionally hold `config.lock` across the profile-owner check and the
//! session commit (lock order everywhere: `session.lock` → `config.lock`) so a
//! ConfigWriter cannot switch the on-disk profile owner between check and
//! commit. The nonblocking autosave variant skips (`SkippedBusy`) when either
//! lock is contended; the exit variant is bounded by the shutdown deadline.
//! Each save uses its own temp file (`session.json.<pid>.<seq>.tmp`) before
//! the atomic rename so two writers can never share/mix temp bytes.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::config::{self, Paths};
use crate::queue::QueueSnapshot;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
type SaveLockWaitHook = std::sync::mpsc::Sender<()>;

#[cfg(test)]
static SAVE_LOCK_WAIT_HOOK: std::sync::Mutex<Option<SaveLockWaitHook>> =
    std::sync::Mutex::new(None);

/// Test-only hook fired by the blocking saver right before it waits on
/// `session.lock`, so determinism tests can order contention without sleeps.
#[cfg(test)]
pub(crate) fn set_save_lock_wait_hook(tx: Option<std::sync::mpsc::Sender<()>>) {
    *SAVE_LOCK_WAIT_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = tx;
}

fn notify_save_lock_wait() {
    #[cfg(test)]
    if let Some(tx) = SAVE_LOCK_WAIT_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        let _ = tx.send(());
    }
}

#[cfg(test)]
type SaveOwnerCheckedHook = (
    std::path::PathBuf,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

#[cfg(test)]
static SAVE_OWNER_CHECKED_HOOK: std::sync::Mutex<Option<SaveOwnerCheckedHook>> =
    std::sync::Mutex::new(None);

/// Test-only hook fired after the owner check passes and before the session
/// file commit, pausing the saver so tests can probe which locks it holds.
/// Scoped to one profile config directory so concurrent tests saving other
/// temporary profiles cannot consume the hook.
#[cfg(test)]
pub(crate) fn set_save_owner_checked_hook(hook: Option<SaveOwnerCheckedHook>) {
    *SAVE_OWNER_CHECKED_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
}

fn notify_save_owner_checked(paths: &Paths) {
    #[cfg(test)]
    {
        let hook = {
            let mut guard = SAVE_OWNER_CHECKED_HOOK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard
                .as_ref()
                .is_some_and(|(config_dir, _, _)| *config_dir == paths.config_dir)
            {
                guard.take()
            } else {
                None
            }
        };
        if let Some((_, checked_tx, release_rx)) = hook {
            let _ = checked_tx.send(());
            let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
        }
    }
    #[cfg(not(test))]
    let _ = paths;
}

/// Exclusive OS lock on `<config_dir>/session.lock` held for the whole
/// read-validate-quarantine sequence and for every save. Released on drop.
pub(crate) struct SessionLock {
    file: File,
}

/// Test-only helper: hold the session lock to simulate a concurrent writer.
#[cfg(test)]
pub(crate) fn lock_session_for_tests(paths: &Paths) -> Result<SessionLock, String> {
    SessionLock::acquire(paths)
}

impl SessionLock {
    fn open(paths: &Paths) -> Result<Self, String> {
        let lock_path = paths.config_dir.join("session.lock");
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("no se pudo crear la carpeta del lock de sesión: {err}"))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|err| format!("no se pudo abrir session.lock: {err}"))?;
        Ok(Self { file })
    }

    fn acquire(paths: &Paths) -> Result<Self, String> {
        let lock = Self::open(paths)?;
        lock.file
            .lock()
            .map_err(|err| format!("no se pudo bloquear session.lock: {err}"))?;
        Ok(lock)
    }

    fn try_acquire(paths: &Paths) -> Result<Option<Self>, String> {
        let lock = Self::open(paths)?;
        match lock.file.try_lock() {
            Ok(()) => Ok(Some(lock)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => {
                Err(format!("no se pudo bloquear session.lock: {err}"))
            }
        }
    }

    /// Bounded blocking acquisition honoring a shutdown deadline (exit save).
    fn acquire_until(paths: &Paths, deadline: Instant) -> Result<Self, String> {
        let lock = Self::open(paths)?;
        let deadline_error =
            || "session.lock ocupado: límite de cierre alcanzado; sesión sin guardar".to_owned();
        loop {
            if Instant::now() >= deadline {
                return Err(deadline_error());
            }
            match lock.file.try_lock() {
                Ok(()) => {
                    if Instant::now() >= deadline {
                        return Err(deadline_error());
                    }
                    return Ok(lock);
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(2)),
                Err(TryLockError::Error(err)) => {
                    return Err(format!("no se pudo bloquear session.lock: {err}"));
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFile {
    pub queue: QueueSnapshot,
    pub position_secs: f64,
    /// TIDAL user id that owned this snapshot. Legacy/ownerless snapshots are
    /// never restored by the App; `None` is serialized for backwards safety.
    #[serde(default)]
    pub owner_user_id: Option<u64>,
}

/// Result of a nonblocking startup load, so callers can distinguish a genuinely
/// absent session from lock contention and retry later.
#[derive(Clone, Debug)]
pub enum LoadOutcome {
    Loaded(SessionFile),
    Missing,
    Busy,
    Corrupt,
}

/// Result of a session save attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved,
    /// The session lock is held by another writer (`try_save_session` only).
    SkippedBusy,
    /// The on-disk profile belongs to another account (owner fence).
    SkippedOwnerMismatch,
    /// An explicit empty snapshot was refused because the existing
    /// `session.json` belongs to a different account (retained foreign queue).
    SkippedForeignSnapshot,
}

/// Loads `session.json` under the nonblocking session lock and classifies the
/// result. Busy lock returns [`LoadOutcome::Busy`] without reading or
/// quarantining. Under the lock, unreadable or corrupt content is quarantined
/// (`session.json.corrupt`, best effort) and classified as `Corrupt`.
pub fn load_session_outcome(paths: &Paths) -> LoadOutcome {
    let _lock = match SessionLock::try_acquire(paths) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            tracing::debug!("session.lock ocupado; session.json no se lee ni se cuarentena");
            return LoadOutcome::Busy;
        }
        Err(err) => {
            tracing::warn!(
                reason = %err,
                "no se pudo bloquear la sesión al leer session.json; se usan valores por defecto"
            );
            return LoadOutcome::Busy;
        }
    };
    let path = paths.session_file();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return LoadOutcome::Missing,
        Err(err) => {
            tracing::warn!("no se pudo leer session.json: {err}");
            let _ = config::quarantine(&path);
            return LoadOutcome::Corrupt;
        }
    };
    match serde_json::from_slice::<SessionFile>(&bytes) {
        Ok(session) => LoadOutcome::Loaded(session),
        Err(err) => {
            // Only the serde error class/position is logged, never the value.
            tracing::warn!(
                "session.json inválido (clase {:?}, línea {}, columna {})",
                err.classify(),
                err.line(),
                err.column()
            );
            let _ = config::quarantine(&path);
            LoadOutcome::Corrupt
        }
    }
}

/// Loads `session.json`, returning defaults for missing, busy or corrupt state.
pub fn load_session(paths: &Paths) -> SessionFile {
    match load_session_outcome(paths) {
        LoadOutcome::Loaded(session) => session,
        LoadOutcome::Missing | LoadOutcome::Busy | LoadOutcome::Corrupt => SessionFile::default(),
    }
}

/// Single-profile ownership fence: a session owned by `owner` is only written
/// when `config.json` on disk currently belongs to that same TIDAL user id.
/// Missing/unreadable/ownerless profiles fail closed so a stale instance can
/// never overwrite a newer account's snapshot. Ownerless (`None`) snapshots are
/// unfenced legacy/low-level writes.
fn profile_owner_conflict(paths: &Paths, owner: Option<u64>) -> bool {
    let Some(owner) = owner else {
        return false;
    };
    match config::read_disk_config(paths).and_then(|cfg| cfg.user_id) {
        Some(disk_owner) if disk_owner == owner => false,
        _ => true,
    }
}

/// True when `s` is an explicit empty queue snapshot (no tracks/order) and the
/// existing `session.json` is a readable snapshot owned by another account (or
/// legacy ownerless). Callers must hold `session.lock` + `config.lock` so the
/// read-check-write is atomic with respect to other savers/config switches.
/// A missing or corrupt existing file is not a retained foreign queue and is
/// replaced normally.
fn empty_snapshot_conflicts_with_existing(paths: &Paths, s: &SessionFile) -> bool {
    if !s.queue.tracks.is_empty() || !s.queue.order.is_empty() {
        return false;
    }
    let Ok(bytes) = std::fs::read(paths.session_file()) else {
        return false;
    };
    match serde_json::from_slice::<SessionFile>(&bytes) {
        Ok(existing) => existing.owner_user_id != s.owner_user_id,
        Err(_) => false,
    }
}

/// Performs the owner check + atomic session commit. Callers must hold BOTH
/// `session.lock` and `config.lock` (consistent order: session then config),
/// so a concurrent ConfigWriter cannot switch the profile owner between the
/// check and the rename.
fn save_session_locked(paths: &Paths, s: &SessionFile) -> anyhow::Result<SaveOutcome> {
    if profile_owner_conflict(paths, s.owner_user_id) {
        tracing::info!(
            "session.json no se sobrescribe: config.json en disco pertenece a otra cuenta"
        );
        return Ok(SaveOutcome::SkippedOwnerMismatch);
    }
    if empty_snapshot_conflicts_with_existing(paths, s) {
        tracing::info!(
            "session.json no se sobrescribe con una cola vacía: pertenece a otra cuenta"
        );
        return Ok(SaveOutcome::SkippedForeignSnapshot);
    }
    notify_save_owner_checked(paths);
    let mut bytes = serde_json::to_vec_pretty(s)?;
    bytes.push(b'\n');
    write_session_atomic(&paths.session_file(), &bytes)?;
    Ok(SaveOutcome::Saved)
}

/// Writes `s` to `session.json` atomically (unique temp file + rename) while
/// holding `session.lock` then `config.lock` across the owner check and the
/// commit, serializing concurrent writers and profile-owner changes.
pub fn save_session(paths: &Paths, s: &SessionFile) -> anyhow::Result<SaveOutcome> {
    notify_save_lock_wait();
    let _session_lock = SessionLock::acquire(paths).map_err(anyhow::Error::msg)?;
    let _profile_lock = config::lock_profile(paths).map_err(anyhow::Error::msg)?;
    save_session_locked(paths, s)
}

/// Nonblocking save variant for the UI autosave path: acquires `session.lock`
/// then `config.lock` nonblocking. If either is busy returns
/// [`SaveOutcome::SkippedBusy`] without writing so the caller keeps the session
/// dirty and retries on the next interval.
pub fn try_save_session(paths: &Paths, s: &SessionFile) -> anyhow::Result<SaveOutcome> {
    let _session_lock = match SessionLock::try_acquire(paths).map_err(anyhow::Error::msg)? {
        Some(lock) => lock,
        None => return Ok(SaveOutcome::SkippedBusy),
    };
    let _profile_lock = match config::try_lock_profile(paths).map_err(anyhow::Error::msg)? {
        Some(lock) => lock,
        None => return Ok(SaveOutcome::SkippedBusy),
    };
    save_session_locked(paths, s)
}

/// Deadline-bounded blocking save for application exit: acquires
/// `session.lock` then `config.lock` only until `deadline`, then performs the
/// owner check + atomic commit under both locks.
pub fn save_session_until(
    paths: &Paths,
    s: &SessionFile,
    deadline: Instant,
) -> anyhow::Result<SaveOutcome> {
    let _session_lock = SessionLock::acquire_until(paths, deadline).map_err(anyhow::Error::msg)?;
    let _profile_lock = config::lock_profile_until(paths, deadline).map_err(anyhow::Error::msg)?;
    save_session_locked(paths, s)
}

fn unique_temp_path(path: &Path) -> PathBuf {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{}.{}.tmp", std::process::id(), seq));
    PathBuf::from(name)
}

fn write_session_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("no se pudo crear la carpeta {}", parent.display()))?;
    }
    let tmp = unique_temp_path(path);
    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(
            anyhow::Error::new(err).context(format!("no se pudo escribir {}", tmp.display()))
        );
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(
            anyhow::Error::new(err).context(format!("no se pudo reemplazar {}", path.display()))
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{APP_DIR, RepeatMode};
    use crate::queue::{Queue, QueueTrack};

    fn temp_paths(dir: &tempfile::TempDir) -> Paths {
        Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        )
    }

    fn write_config_owner(paths: &Paths, owner: Option<u64>) {
        let cfg = crate::config::Config {
            user_id: owner,
            ..crate::config::Config::default()
        };
        crate::config::save_config(paths, &cfg).unwrap();
    }

    fn session_with_one_track(owner: Option<u64>, position: f64) -> SessionFile {
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&[sample_track(1)], 0);
        SessionFile {
            queue: queue.snapshot(),
            position_secs: position,
            owner_user_id: owner,
        }
    }

    fn sample_track(id: u64) -> QueueTrack {
        QueueTrack {
            id,
            title: format!("Track {id}"),
            artists: "Artist".to_owned(),
            album: "Album".to_owned(),
            album_id: Some(9),
            duration: 180,
            ..QueueTrack::default()
        }
    }

    #[test]
    fn session_roundtrip_and_corrupt_session_is_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);

        // Missing file → defaults.
        let missing = load_session(&paths);
        assert!(missing.queue.tracks.is_empty());
        assert_eq!(missing.position_secs, 0.0);

        // Round-trip a real queue snapshot + position.
        let mut queue = Queue::new(true, RepeatMode::Queue);
        let tracks: Vec<QueueTrack> = (1..=4).map(sample_track).collect();
        let current = queue.play_now(&tracks, 2).unwrap();
        assert_eq!(current.id, 3);
        let _ = queue.advance(false);
        let snapshot = queue.snapshot();
        let session = SessionFile {
            queue: snapshot.clone(),
            position_secs: 42.5,
            owner_user_id: Some(7),
        };
        write_config_owner(&paths, Some(7));
        assert_eq!(save_session(&paths, &session).unwrap(), SaveOutcome::Saved);
        assert!(paths.session_file().exists());

        let loaded = load_session(&paths);
        assert_eq!(loaded.position_secs, 42.5);
        assert_eq!(loaded.owner_user_id, Some(7));
        assert_eq!(loaded.queue.tracks.len(), 4);
        assert_eq!(loaded.queue.order, snapshot.order);
        assert_eq!(loaded.queue.cursor, snapshot.cursor);
        assert!(loaded.queue.shuffle);
        assert_eq!(loaded.queue.repeat, RepeatMode::Queue);

        // Restoring the loaded snapshot yields the same current entry.
        let restored = Queue::restore(loaded.queue);
        assert_eq!(
            restored.current().map(|t| t.id),
            queue.current().map(|t| t.id)
        );

        // Corrupt file → default + quarantine as `session.json.corrupt`.
        let corrupt_bytes = b"{ not valid json";
        std::fs::write(paths.session_file(), corrupt_bytes).unwrap();
        let fallback = load_session(&paths);
        assert!(fallback.queue.tracks.is_empty());
        assert_eq!(fallback.position_secs, 0.0);
        assert!(!paths.session_file().exists());
        let mut quarantine = paths.session_file().into_os_string();
        quarantine.push(".corrupt");
        let quarantine = std::path::PathBuf::from(quarantine);
        assert_eq!(std::fs::read(&quarantine).unwrap(), corrupt_bytes);

        // A stale temp file is never left behind by an atomic save.
        save_session(&paths, &session).unwrap();
        let mut tmp = paths.session_file().into_os_string();
        tmp.push(".tmp");
        assert!(!std::path::PathBuf::from(tmp).exists());
    }

    fn quarantine_path(paths: &Paths) -> std::path::PathBuf {
        let mut path = paths.session_file().into_os_string();
        path.push(".corrupt");
        std::path::PathBuf::from(path)
    }

    #[test]
    fn concurrent_saves_do_not_corrupt_session_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        write_config_owner(&paths, Some(1));
        let handles: Vec<_> = (0..4u64)
            .map(|worker| {
                let paths = paths.clone();
                std::thread::spawn(move || {
                    for iter in 0..15u64 {
                        // Distinct queue sizes per (worker, iter) detect mixed bytes.
                        let n = 30 + (worker as usize) * 20 + iter as usize;
                        let tracks: Vec<QueueTrack> = (0..n as u64).map(sample_track).collect();
                        let mut queue = Queue::new(false, RepeatMode::Off);
                        queue.play_now(&tracks, 0);
                        let session = SessionFile {
                            queue: queue.snapshot(),
                            position_secs: (worker * 1000 + iter) as f64 + 0.5,
                            owner_user_id: Some(1),
                        };
                        let outcome =
                            save_session(&paths, &session).expect("concurrent save must succeed");
                        assert_eq!(outcome, SaveOutcome::Saved);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let loaded = load_session(&paths);
        assert_eq!(loaded.owner_user_id, Some(1));
        let index = loaded.position_secs.floor() as u64;
        let worker = index / 1000;
        let iter = index % 1000;
        let expected_n = 30 + (worker as usize) * 20 + iter as usize;
        assert_eq!(
            loaded.queue.tracks.len(),
            expected_n,
            "final snapshot must be one complete save, never mixed bytes"
        );
        assert_eq!(loaded.queue.order.len(), expected_n);
        assert_eq!(loaded.queue.cursor, Some(0));
        assert!(!quarantine_path(&paths).exists());
        // No per-save temp files are left behind.
        let leftovers: Vec<_> = std::fs::read_dir(&paths.config_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[test]
    fn loader_does_not_quarantine_and_saver_waits_while_session_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        write_config_owner(&paths, Some(3));
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let corrupt = b"{ corrupto";
        std::fs::write(paths.session_file(), corrupt).unwrap();
        let lock = SessionLock::acquire(&paths).unwrap();

        // Test hook: the saver signals it reached the contended lock wait, so
        // the test never relies on timing to know it is blocked.
        let (hook_tx, hook_rx) = std::sync::mpsc::channel();
        set_save_lock_wait_hook(Some(hook_tx));
        let save_paths = paths.clone();
        let saver = std::thread::spawn(move || {
            let session = SessionFile {
                queue: QueueSnapshot::default(),
                position_secs: 7.0,
                owner_user_id: Some(3),
            };
            save_session(&save_paths, &session)
        });

        hook_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("el saver debe alcanzar la espera del lock retenido");

        // While the lock is held, the loader returns Busy/default and never
        // quarantines the file another writer may own.
        assert!(matches!(load_session_outcome(&paths), LoadOutcome::Busy));
        let loaded = load_session(&paths);
        assert_eq!(loaded.position_secs, 0.0);
        assert!(loaded.queue.tracks.is_empty());
        assert_eq!(std::fs::read(paths.session_file()).unwrap(), corrupt);
        assert!(
            !quarantine_path(&paths).exists(),
            "busy session lock must never quarantine"
        );

        drop(lock);
        assert_eq!(saver.join().unwrap().unwrap(), SaveOutcome::Saved);
        assert!(matches!(
            load_session_outcome(&paths),
            LoadOutcome::Loaded(_)
        ));
        let loaded = load_session(&paths);
        assert_eq!(loaded.position_secs, 7.0);
        assert_eq!(loaded.owner_user_id, Some(3));
        assert!(
            !quarantine_path(&paths).exists(),
            "a valid save is never quarantined"
        );
    }

    #[test]
    fn load_session_outcome_classifies_missing_corrupt_busy_and_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        assert!(matches!(load_session_outcome(&paths), LoadOutcome::Missing));

        write_config_owner(&paths, Some(1));
        let session = session_with_one_track(Some(1), 5.0);
        assert_eq!(save_session(&paths, &session).unwrap(), SaveOutcome::Saved);
        match load_session_outcome(&paths) {
            LoadOutcome::Loaded(loaded) => {
                assert_eq!(loaded.position_secs, 5.0);
                assert_eq!(loaded.owner_user_id, Some(1));
                assert_eq!(loaded.queue.tracks.len(), 1);
            }
            other => panic!("expected Loaded, got {other:?}"),
        }

        let lock = lock_session_for_tests(&paths).unwrap();
        assert!(matches!(load_session_outcome(&paths), LoadOutcome::Busy));
        drop(lock);

        std::fs::write(paths.session_file(), b"{ roto").unwrap();
        assert!(matches!(load_session_outcome(&paths), LoadOutcome::Corrupt));
        assert!(quarantine_path(&paths).exists());
        assert!(!paths.session_file().exists());
        assert!(matches!(load_session_outcome(&paths), LoadOutcome::Missing));
    }

    #[test]
    fn try_save_session_skips_busy_then_succeeds_after_release() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        write_config_owner(&paths, Some(4));
        let session = session_with_one_track(Some(4), 12.0);
        let lock = lock_session_for_tests(&paths).unwrap();
        assert_eq!(
            try_save_session(&paths, &session).unwrap(),
            SaveOutcome::SkippedBusy,
            "nonblocking autosave must not wait on a held session lock"
        );
        assert!(!paths.session_file().exists());
        drop(lock);
        assert_eq!(
            try_save_session(&paths, &session).unwrap(),
            SaveOutcome::Saved
        );
        let loaded = load_session(&paths);
        assert_eq!(loaded.position_secs, 12.0);
        assert_eq!(loaded.owner_user_id, Some(4));
        assert_eq!(loaded.queue.tracks.len(), 1);
    }

    #[test]
    fn save_session_skips_when_disk_profile_owner_differs() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);

        // Disk profile and session belong to account B.
        write_config_owner(&paths, Some(2));
        let session_b = session_with_one_track(Some(2), 9.0);
        assert_eq!(
            save_session(&paths, &session_b).unwrap(),
            SaveOutcome::Saved
        );

        // Stale instance A tries to save its own session: skipped, B intact.
        let session_a = session_with_one_track(Some(1), 33.0);
        assert_eq!(
            save_session(&paths, &session_a).unwrap(),
            SaveOutcome::SkippedOwnerMismatch
        );
        assert_eq!(
            try_save_session(&paths, &session_a).unwrap(),
            SaveOutcome::SkippedOwnerMismatch
        );
        let still_b = load_session(&paths);
        assert_eq!(still_b.owner_user_id, Some(2));
        assert_eq!(still_b.position_secs, 9.0);

        // Ownerless/missing disk profile also fails closed.
        std::fs::remove_file(paths.config_file()).unwrap();
        assert_eq!(
            save_session(&paths, &session_a).unwrap(),
            SaveOutcome::SkippedOwnerMismatch
        );
        assert_eq!(load_session(&paths).owner_user_id, Some(2));

        // Matching owner writes normally.
        write_config_owner(&paths, Some(1));
        assert_eq!(
            save_session(&paths, &session_a).unwrap(),
            SaveOutcome::Saved
        );
        let loaded = load_session(&paths);
        assert_eq!(loaded.owner_user_id, Some(1));
        assert_eq!(loaded.position_secs, 33.0);
    }

    #[test]
    fn holding_config_lock_makes_try_save_session_busy_without_partial_write() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        write_config_owner(&paths, Some(1));
        let old = session_with_one_track(Some(1), 5.0);
        assert_eq!(save_session(&paths, &old).unwrap(), SaveOutcome::Saved);

        let new = session_with_one_track(Some(1), 55.0);
        let config_lock = crate::config::lock_profile(&paths).unwrap();
        assert_eq!(
            try_save_session(&paths, &new).unwrap(),
            SaveOutcome::SkippedBusy,
            "config.lock contention must skip autosave without writing"
        );
        // Loader is unaffected by config.lock and still sees the old snapshot.
        let loaded = load_session(&paths);
        assert_eq!(loaded.position_secs, 5.0);
        let leftovers: Vec<_> = std::fs::read_dir(&paths.config_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "skipped save must not leave temp files: {leftovers:?}"
        );
        drop(config_lock);
        assert_eq!(try_save_session(&paths, &new).unwrap(), SaveOutcome::Saved);
        assert_eq!(load_session(&paths).position_secs, 55.0);
    }

    #[test]
    fn owner_check_and_session_commit_hold_config_lock_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        write_config_owner(&paths, Some(1));
        let session = session_with_one_track(Some(1), 22.0);
        let (checked_tx, checked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        set_save_owner_checked_hook(Some((paths.config_dir.clone(), checked_tx, release_rx)));
        let save_paths = paths.clone();
        let saver = std::thread::spawn(move || save_session(&save_paths, &session));

        checked_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("saver must pass the owner check and pause before commit");
        // Between owner check and commit the profile lock must be held so no
        // ConfigWriter/other instance can switch the owner.
        let probe = crate::config::try_lock_profile(&paths).unwrap();
        let profile_lock_free = probe.is_some();
        drop(probe);
        let _ = release_tx.send(());
        assert_eq!(saver.join().unwrap().unwrap(), SaveOutcome::Saved);
        assert!(
            !profile_lock_free,
            "config.lock must be held across owner check + session commit"
        );
        let loaded = load_session(&paths);
        assert_eq!(loaded.owner_user_id, Some(1));
        assert_eq!(loaded.position_secs, 22.0);
    }

    #[test]
    fn save_session_until_honors_deadline_and_owner_fence() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        write_config_owner(&paths, Some(1));
        let old = session_with_one_track(Some(1), 3.0);
        assert_eq!(save_session(&paths, &old).unwrap(), SaveOutcome::Saved);

        let lock = SessionLock::acquire(&paths).unwrap();
        let new = session_with_one_track(Some(1), 33.0);
        let started = std::time::Instant::now();
        let result =
            save_session_until(&paths, &new, started + std::time::Duration::from_millis(60));
        let elapsed = started.elapsed();
        assert!(
            result.is_err(),
            "expired deadline must fail instead of writing: {result:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(600),
            "bounded deadline took {elapsed:?}"
        );
        drop(lock);
        assert_eq!(
            load_session(&paths).position_secs,
            3.0,
            "no write may happen after the deadline expired"
        );

        let result = save_session_until(
            &paths,
            &new,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        assert_eq!(result.unwrap(), SaveOutcome::Saved);
        assert_eq!(load_session(&paths).position_secs, 33.0);

        write_config_owner(&paths, Some(2));
        let result = save_session_until(
            &paths,
            &new,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        assert_eq!(result.unwrap(), SaveOutcome::SkippedOwnerMismatch);
        assert_eq!(load_session(&paths).owner_user_id, Some(1));
    }

    #[test]
    fn empty_snapshot_is_refused_for_foreign_account_but_allowed_same_owner_or_missing() {
        fn empty_session(owner: Option<u64>) -> SessionFile {
            SessionFile {
                queue: QueueSnapshot::default(),
                position_secs: 0.0,
                owner_user_id: owner,
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        // Existing session.json retained by account A while config owner is B.
        write_config_owner(&paths, Some(2));
        let foreign_a = session_with_one_track(Some(1), 20.0);
        std::fs::write(
            paths.session_file(),
            serde_json::to_vec_pretty(&foreign_a).unwrap(),
        )
        .unwrap();
        let empty_b = empty_session(Some(2));
        for outcome in [
            save_session(&paths, &empty_b).unwrap(),
            try_save_session(&paths, &empty_b).unwrap(),
            save_session_until(
                &paths,
                &empty_b,
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            )
            .unwrap(),
        ] {
            assert_eq!(outcome, SaveOutcome::SkippedForeignSnapshot);
        }
        let intact = load_session(&paths);
        assert_eq!(intact.owner_user_id, Some(1));
        assert_eq!(intact.queue.tracks.len(), 1);
        assert_eq!(intact.position_secs, 20.0);

        // Legacy ownerless retained snapshot is also not replaced by an owned
        // empty snapshot.
        let legacy = session_with_one_track(None, 5.0);
        std::fs::write(
            paths.session_file(),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();
        assert_eq!(
            save_session(&paths, &empty_b).unwrap(),
            SaveOutcome::SkippedForeignSnapshot
        );
        let still_legacy = load_session(&paths);
        assert_eq!(still_legacy.owner_user_id, None);
        assert_eq!(still_legacy.queue.tracks.len(), 1);

        // Corrupt existing file is not a retained foreign queue: replaceable.
        std::fs::write(paths.session_file(), b"{ roto").unwrap();
        assert_eq!(save_session(&paths, &empty_b).unwrap(), SaveOutcome::Saved);
        let replaced = load_session(&paths);
        assert_eq!(replaced.owner_user_id, Some(2));
        assert!(replaced.queue.tracks.is_empty());

        // Same owner empty snapshot overwrites normally.
        write_config_owner(&paths, Some(1));
        let existing_a = session_with_one_track(Some(1), 12.0);
        assert_eq!(
            save_session(&paths, &existing_a).unwrap(),
            SaveOutcome::Saved
        );
        assert_eq!(
            save_session(&paths, &empty_session(Some(1))).unwrap(),
            SaveOutcome::Saved
        );
        assert!(load_session(&paths).queue.tracks.is_empty());

        // Missing session.json + owned empty snapshot is allowed.
        std::fs::remove_file(paths.session_file()).unwrap();
        write_config_owner(&paths, Some(2));
        assert_eq!(save_session(&paths, &empty_b).unwrap(), SaveOutcome::Saved);
        let written = load_session(&paths);
        assert_eq!(written.owner_user_id, Some(2));
        assert!(written.queue.tracks.is_empty());
    }
}
