//! Session persistence: queue snapshot + playback position (`session.json`).

use serde::{Deserialize, Serialize};

use crate::config::{self, Paths};
use crate::queue::QueueSnapshot;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFile {
    pub queue: QueueSnapshot,
    pub position_secs: f64,
}

/// Loads `session.json`. A missing file yields [`SessionFile::default`]; an
/// unreadable or corrupt file is quarantined (`session.json.corrupt`, best
/// effort) and defaults are returned so startup never fails.
pub fn load_session(paths: &Paths) -> SessionFile {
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

/// Writes `s` to `session.json` atomically (temp file + rename).
pub fn save_session(paths: &Paths, s: &SessionFile) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(s)?;
    bytes.push(b'\n');
    config::atomic_write(&paths.session_file(), &bytes)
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
        };
        save_session(&paths, &session).unwrap();
        assert!(paths.session_file().exists());

        let loaded = load_session(&paths);
        assert_eq!(loaded.position_secs, 42.5);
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
}
