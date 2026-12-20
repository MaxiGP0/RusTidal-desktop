//! Session persistence: queue snapshot + playback position (`session.json`).
//!
//! Reads and writes coordinate through a dedicated per-profile OS lock
//! (`session.lock`, next to `session.json`): concurrent session saves are
//! serialized across threads/processes, and the startup loader only quarantines
//! a corrupt file while holding that lock (busy lock → defaults, no read/rename).
//! A dedicated lock (instead of `config.lock`) keeps background `config.json`
//! writes from ever making the loader fall back to defaults. Each save uses its
//! own temp file (`session.json.<pid>.<seq>.tmp`) before the atomic rename so
//! two writers can never share/mix temp bytes.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::config::{self, Paths};
use crate::queue::QueueSnapshot;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Exclusive OS lock on `<config_dir>/session.lock` held for the whole
/// read-validate-quarantine sequence and for every save. Released on drop.
struct SessionLock {
    file: File,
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

/// Loads `session.json` under the session lock. A missing file yields
/// [`SessionFile::default`]. If another writer holds the lock (or it cannot be
/// acquired) defaults are returned without reading or quarantining. Under the
/// lock, unreadable or corrupt content is quarantined (`session.json.corrupt`,
/// best effort) and defaults are returned so startup never fails.
pub fn load_session(paths: &Paths) -> SessionFile {
    let _lock = match SessionLock::try_acquire(paths) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            tracing::debug!("session.lock ocupado; session.json no se lee ni se cuarentena");
            return SessionFile::default();
        }
        Err(err) => {
            tracing::warn!(
                reason = %err,
                "no se pudo bloquear la sesión al leer session.json; se usan valores por defecto"
            );
            return SessionFile::default();
        }
    };
    let path = paths.session_file();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return SessionFile::default(),
        Err(err) => {
            tracing::warn!("no se pudo leer session.json: {err}");
            let _ = config::quarantine(&path);
            return SessionFile::default();
        }
    };
    match serde_json::from_slice::<SessionFile>(&bytes) {
        Ok(session) => session,
        Err(err) => {
            // Only the serde error class/position is logged, never the value.
            tracing::warn!(
                "session.json inválido (clase {:?}, línea {}, columna {})",
                err.classify(),
                err.line(),
                err.column()
            );
            let _ = config::quarantine(&path);
            SessionFile::default()
        }
    }
}

/// Writes `s` to `session.json` atomically (unique temp file + rename) while
/// holding the session lock, serializing concurrent writers.
pub fn save_session(paths: &Paths, s: &SessionFile) -> anyhow::Result<()> {
    let _lock = SessionLock::acquire(paths).map_err(anyhow::Error::msg)?;
    let mut bytes = serde_json::to_vec_pretty(s)?;
    bytes.push(b'\n');
    write_session_atomic(&paths.session_file(), &bytes)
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
        save_session(&paths, &session).unwrap();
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
                            owner_user_id: Some(worker + 1),
                        };
                        save_session(&paths, &session).expect("concurrent save must succeed");
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let loaded = load_session(&paths);
        let owner = loaded.owner_user_id.expect("owner persisted");
        let worker = owner - 1;
        let iter = loaded.position_secs.floor() as u64 % 1000;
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
    fn loader_does_not_quarantine_and_saver_waits_while_profile_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let corrupt = b"{ corrupto";
        std::fs::write(paths.session_file(), corrupt).unwrap();
        let lock = SessionLock::acquire(&paths).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let save_paths = paths.clone();
        let saver = std::thread::spawn(move || {
            let session = SessionFile {
                queue: QueueSnapshot::default(),
                position_secs: 7.0,
                owner_user_id: Some(3),
            };
            let result = save_session(&save_paths, &session);
            let _ = tx.send(result.is_ok());
            result
        });

        // The writer must wait for the profile lock while the test holds it.
        assert!(
            matches!(
                rx.recv_timeout(std::time::Duration::from_millis(120)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "save_session must coordinate through the profile lock"
        );

        // The loader cannot acquire the lock nonblocking: fallback default and
        // no quarantine rename while another writer may own the file.
        let loaded = load_session(&paths);
        assert_eq!(loaded.position_secs, 0.0);
        assert!(loaded.queue.tracks.is_empty());
        assert_eq!(std::fs::read(paths.session_file()).unwrap(), corrupt);
        assert!(
            !quarantine_path(&paths).exists(),
            "busy profile lock must never quarantine"
        );

        drop(lock);
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            "save succeeds after the lock is released"
        );
        saver.join().unwrap().unwrap();
        let loaded = load_session(&paths);
        assert_eq!(loaded.position_secs, 7.0);
        assert_eq!(loaded.owner_user_id, Some(3));
        assert!(
            !quarantine_path(&paths).exists(),
            "a valid save is never quarantined"
        );
    }
}
