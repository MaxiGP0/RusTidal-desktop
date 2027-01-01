//! Persistent configuration, preferences, on-disk paths and atomic file writes.
//!
//! Layout (resolved from `dirs::config_dir()` / `dirs::cache_dir()`):
//! - Configuration directory ([`Paths::config_dir`]):
//!   - Windows: `%APPDATA%\tidal-desktop\`
//!   - Linux: `~/.config/tidal-desktop/`
//!   - macOS: `~/Library/Application Support/tidal-desktop/`
//!
//!   Contains `config.json`, `session.json`, `downloads.json` and `*.lock`.
//! - Cache directory ([`Paths::cache_dir`]):
//!   - Windows: `%LOCALAPPDATA%\tidal-desktop\`
//!   - Linux: `~/.cache/tidal-desktop/`
//!   - macOS: `~/Library/Caches/tidal-desktop/`
//!
//!   Contains `cache/covers`, `cache/manifests` and `logs`.
//! - Default downloads folder: `%USERPROFILE%\Music\Tidal Desktop` on Windows,
//!   `~/Music/Tidal Desktop` (or the localized XDG/OS music directory) on Unix.
//!
//! Every persisted state write goes through [`atomic_write`] (temp file in the same
//! directory + rename). Corrupt state files are moved aside with [`quarantine`] so
//! startup can always fall back to defaults. Auth secrets (`access_token`,
//! `refresh_token`, `client_secret`) are never logged.
//!
//! Multi-instance safety:
//! - Every config write path (`save_config`, all [`ConfigWriter`] commands and
//!   conditional clears) takes an exclusive OS lock on `config.lock` next to
//!   `config.json` for the whole read-check-write, so two desktop processes
//!   sharing a profile cannot interleave a binding check with a replacement.
//! - Writes that belong to an existing session (token renewals/startup refresh
//!   updates, expiry and sign-out clears) are compare-and-swap on the on-disk
//!   credential binding ([`CredentialBinding`] = access token + refresh token)
//!   against the session's last-known binding. The ephemeral session id is
//!   metadata and is deliberately excluded: another instance refreshing
//!   `/sessions` for the same login must not turn a token renewal or clear into
//!   a binding mismatch. If the disk profile belongs to a different/newer login
//!   (different credential pair), the write is skipped and the disk profile
//!   (newer login and its prefs) is left untouched; a skipped clear is reported
//!   distinctly as [`WriteOutcome::SkippedBindingMismatch`], never as applied.
//! - Fresh device-login commits overwrite the profile unconditionally under the
//!   lock.
//! - Known v1 single-active-instance scope limitation (parked, not
//!   reconciled): the profile lock serializes writes but not remote TIDAL
//!   grants. Two instances refreshing the same starting credential pair can
//!   both reach TIDAL; the first accepted save wins on disk and the later
//!   conditional renewal save is skipped (`SkippedBindingMismatch`) without
//!   adopting/reconciling the other instance's remote result. Likewise a
//!   binding-mismatch clear leaves disk credentials revised by another
//!   instance untouched and reports the skip distinctly. v1 assumes one active
//!   app instance per profile.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::i18n::LanguagePref;
use crate::island::IslandPrefs;
use crate::queue::QueueTrack;

pub const APP_DIR: &str = "tidal-desktop";

#[derive(Clone, Debug, PartialEq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl Paths {
    /// Per-OS configuration/cache directories from `dirs`:
    /// `%APPDATA%\tidal-desktop` / `%LOCALAPPDATA%\tidal-desktop` on Windows,
    /// `~/.config/tidal-desktop` / `~/.cache/tidal-desktop` on Linux, and
    /// `~/Library/Application Support/tidal-desktop` /
    /// `~/Library/Caches/tidal-desktop` on macOS.
    pub fn detect() -> Self {
        let config_dir = dirs::config_dir()
            .or_else(|| dirs::home_dir().map(|home| home.join("AppData").join("Roaming")))
            .unwrap_or_else(std::env::temp_dir)
            .join(APP_DIR);
        let cache_dir = dirs::cache_dir()
            .or_else(|| dirs::home_dir().map(|home| home.join("AppData").join("Local")))
            .unwrap_or_else(std::env::temp_dir)
            .join(APP_DIR);
        Self {
            config_dir,
            cache_dir,
        }
    }

    pub fn at(config_dir: PathBuf, cache_dir: PathBuf) -> Self {
        Self {
            config_dir,
            cache_dir,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }

    /// Per-profile exclusive lock file guarding `config.json` writers.
    pub fn config_lock_file(&self) -> PathBuf {
        self.config_dir.join("config.lock")
    }

    /// Sidecar marker recording that the user disabled automatic updates.
    /// Kept outside `config.json` so older clients that rewrite the typed
    /// config cannot silently drop the opt-out when rolling back.
    pub fn updates_disabled_file(&self) -> PathBuf {
        self.config_dir.join("updates.disabled")
    }

    pub fn session_file(&self) -> PathBuf {
        self.config_dir.join("session.json")
    }

    pub fn downloads_file(&self) -> PathBuf {
        self.config_dir.join("downloads.json")
    }

    pub fn covers_dir(&self) -> PathBuf {
        self.cache_dir.join("cache").join("covers")
    }

    pub fn manifests_dir(&self) -> PathBuf {
        self.cache_dir.join("cache").join("manifests")
    }

    pub fn log_dir(&self) -> PathBuf {
        self.cache_dir.join("logs")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode {
    #[default]
    Off,
    Queue,
    Track,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RightPanelTab {
    #[default]
    Queue,
    Lyrics,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QualityPref {
    #[default]
    LosslessPreferred,
    High,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    #[default]
    Alpha,
    Date,
    Artist,
}

/// Maximum number of recently played tracks kept in `Prefs.recent_tracks`.
pub const RECENT_TRACKS_MAX: usize = 20;

/// Minimum persisted window inner size (logical points): 1024×680.
pub const MIN_WINDOW_SIZE: [f32; 2] = [1024.0, 680.0];
/// Window inner size used on first launch (no `prefs.window_size` yet).
pub const DEFAULT_WINDOW_SIZE: [f32; 2] = [1280.0, 800.0];

/// Clamps a window inner size to the supported minimum without imposing an
/// upper bound. Non-finite or non-positive values fall back to the minimum so
/// a corrupt `prefs.window_size` can never produce an unusable window.
pub fn clamp_window_size(size: [f32; 2]) -> [f32; 2] {
    let clamp_axis = |value: f32, minimum: f32| {
        if value.is_finite() {
            value.max(minimum)
        } else {
            minimum
        }
    };
    [
        clamp_axis(size[0], MIN_WINDOW_SIZE[0]),
        clamp_axis(size[1], MIN_WINDOW_SIZE[1]),
    ]
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SortsPrefs {
    pub tracks: SortKey,
    pub albums: SortKey,
    pub artists: SortKey,
    pub playlists: SortKey,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub volume: u8,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub queue_panel_open: bool,
    pub right_panel_tab: RightPanelTab,
    pub theme: String,
    pub language: LanguagePref,
    pub download_dir: Option<PathBuf>,
    pub quality_pref: QualityPref,
    pub concurrent_downloads: u8,
    pub window_size: Option<[f32; 2]>,
    pub sorts: SortsPrefs,
    /// Check for updates automatically on startup (default true).
    pub auto_update: bool,
    /// Tint the background, headers and now-playing dock with the current
    /// artwork's palette (default true).
    pub adaptive_art_background: bool,
    /// Floating dynamic island overlay preferences (disabled by default).
    pub island: IslandPrefs,
    /// Recently played tracks, most recent first. Local device history: kept
    /// across sign-out and never synchronized.
    #[serde(default)]
    pub recent_tracks: Vec<QueueTrack>,
}

impl Prefs {
    pub fn download_dir_or_default(&self) -> PathBuf {
        self.download_dir
            .clone()
            .unwrap_or_else(default_download_dir)
    }
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            volume: 80,
            shuffle: false,
            repeat: RepeatMode::Off,
            queue_panel_open: false,
            right_panel_tab: RightPanelTab::Queue,
            theme: "dark".to_owned(),
            language: LanguagePref::System,
            download_dir: None,
            quality_pref: QualityPref::LosslessPreferred,
            concurrent_downloads: 2,
            window_size: None,
            sorts: SortsPrefs::default(),
            auto_update: true,
            adaptive_art_background: true,
            island: IslandPrefs::default(),
            recent_tracks: Vec::new(),
        }
    }
}

/// Keeps only valid recent tracks (`id != 0` and non-blank title), deduplicates
/// by `id` keeping the first (most recent) occurrence, normalizes
/// `playlist_item_id` to `None` and truncates to [`RECENT_TRACKS_MAX`].
fn sanitize_recent_tracks(tracks: &mut Vec<QueueTrack>) {
    let mut seen = HashSet::new();
    tracks.retain(|track| track.id != 0 && !track.title.trim().is_empty() && seen.insert(track.id));
    tracks.truncate(RECENT_TRACKS_MAX);
    for track in tracks.iter_mut() {
        track.playlist_item_id = None;
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub expires_at: Option<String>,
    pub session_id: Option<String>,
    pub user_id: Option<u64>,
    pub country_code: String,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub prefs: Prefs,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            access_token: None,
            refresh_token: None,
            expires_at: None,
            session_id: None,
            user_id: None,
            country_code: "US".to_owned(),
            client_id: None,
            client_secret: None,
            prefs: Prefs::default(),
        }
    }
}

impl Config {
    /// True when a non-empty access token exists and its RFC 3339 expiry lies
    /// more than 60 seconds in the future (proactive refresh margin).
    /// Startup/App shell gate helper: the worker validates the live token in
    /// `ApiClient`; the App uses this to decide whether a stored session is
    /// initially usable or must reconnect through Login while offline.
    pub fn token_valid_at(&self, now: DateTime<Utc>) -> bool {
        let Some(token) = self.access_token.as_deref() else {
            return false;
        };
        if token.trim().is_empty() {
            return false;
        }
        let Some(expires_at) = self.expires_at.as_deref() else {
            return false;
        };
        let Ok(expiry) = DateTime::parse_from_rfc3339(expires_at) else {
            return false;
        };
        expiry.with_timezone(&Utc) > now + TimeDelta::seconds(60)
    }

    /// Clears the authentication state (tokens, expiry, session, user and
    /// country) while keeping preferences and client overrides intact.
    pub fn clear_auth(&mut self) {
        self.access_token = None;
        self.refresh_token = None;
        self.expires_at = None;
        self.session_id = None;
        self.user_id = None;
        self.country_code.clear();
    }
}

/// Default downloads folder: `%USERPROFILE%\Music\Tidal Desktop` on Windows or
/// `~/Music/Tidal Desktop` on Linux/macOS (or the localized audio directory
/// from `dirs::audio_dir()` when known), never touching the filesystem.
pub fn default_download_dir() -> PathBuf {
    dirs::audio_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join("Music")))
        .unwrap_or_else(std::env::temp_dir)
        .join("Tidal Desktop")
}

/// Returns `path` with `suffix` appended to its last component
/// (`config.json` + `.tmp` -> `config.json.tmp`).
fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Writes `bytes` to `<file>.tmp` in the same directory, flushes it to disk and
/// renames it over `path`, creating missing parent directories.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("no se pudo crear la carpeta {}", parent.display()))?;
    }

    let tmp = sibling_with_suffix(path, ".tmp");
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

/// Fallible, non-mutating read of `config.json`. `Ok(None)` means the file does
/// not exist; read/parse errors are returned without quarantining and without
/// falling back to defaults. Parse errors only expose the serde error class and
/// position (never the offending value, which could contain auth tokens).
fn read_config_file(paths: &Paths) -> Result<Option<Config>, String> {
    let path = paths.config_file();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("no se pudo leer config.json: {err}")),
    };
    match serde_json::from_slice::<Config>(&bytes) {
        Ok(cfg) => Ok(Some(cfg)),
        Err(err) => Err(format!(
            "config.json inválido (clase {:?}, línea {}, columna {})",
            err.classify(),
            err.line(),
            err.column()
        )),
    }
}

/// Best-effort read of `config.json` for cross-instance ownership fences
/// (`session.json` saves). Never mutates or quarantines the profile; returns
/// `None` when the file is missing, unreadable or invalid.
pub(crate) fn read_disk_config(paths: &Paths) -> Option<Config> {
    read_config_file(paths).ok().flatten()
}

/// Startup recovery loader: a missing file yields defaults; an unreadable or
/// invalid file is quarantined (best effort) as `config.json.corrupt` and
/// defaults are returned so startup never fails.
///
/// The per-profile lock is acquired nonblocking and held across the read and
/// the quarantine decision so a profile saved by another instance after our
/// read can never be renamed by path, while a stalled lock holder can never
/// block startup. If the lock is busy or cannot be acquired (e.g. read-only
/// directory) the file is read without mutating/quarantining it.
pub fn load_config(paths: &Paths) -> Config {
    let lock = match ProfileLock::try_acquire(paths) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => {
            tracing::debug!("config.lock ocupado por otra instancia; lectura sin cuarentena");
            None
        }
        Err(err) => {
            tracing::warn!(
                reason = %err,
                "no se pudo bloquear el perfil al leer config.json; lectura sin cuarentena"
            );
            None
        }
    };
    let mut config = match read_config_file(paths) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => Config::default(),
        Err(reason) => {
            tracing::warn!(
                reason = %reason,
                "config.json ilegible o inválido"
            );
            if lock.is_some() {
                let _ = quarantine(&paths.config_file());
            }
            Config::default()
        }
    };
    if updates_disabled_by_marker(paths) || !config.prefs.auto_update {
        config.prefs.auto_update = false;
        if !updates_disabled_by_marker(paths)
            && let Err(err) = set_updates_opt_out_marker(paths, true)
        {
            tracing::warn!(
                reason = %err,
                "no se pudo persistir el marcador de opt-out de autoactualización"
            );
        }
    }
    config.prefs.island.sanitize();
    sanitize_recent_tracks(&mut config.prefs.recent_tracks);
    config
}

/// True when the profile has the sidecar opt-out marker for automatic updates.
pub fn updates_disabled_by_marker(paths: &Paths) -> bool {
    paths.updates_disabled_file().is_file()
}

/// Creates or removes the sidecar opt-out marker in the profile config dir.
pub(crate) fn set_updates_opt_out_marker(paths: &Paths, disabled: bool) -> anyhow::Result<()> {
    let marker = paths.updates_disabled_file();
    if disabled {
        atomic_write(&marker, b"auto_update=false\n")
    } else {
        match std::fs::remove_file(&marker) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(anyhow::Error::new(err).context(format!(
                "no se pudo quitar el marcador {}",
                marker.display()
            ))),
        }
    }
}

/// Writes `cfg` to `config.json` atomically under the per-profile lock.
/// Prefer [`ConfigWriter`] for background/App flows; this synchronous helper
/// uses the same lock and write path.
pub fn save_config(paths: &Paths, cfg: &Config) -> anyhow::Result<()> {
    let _lock = ProfileLock::acquire(paths).map_err(anyhow::Error::msg)?;
    write_config_unlocked(paths, cfg)
}

fn write_config_unlocked(paths: &Paths, cfg: &Config) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(cfg)?;
    bytes.push(b'\n');
    atomic_write(&paths.config_file(), &bytes)
}

/// Exclusive OS lock (`config.lock` next to `config.json`) held for the whole
/// read-check-write of every configuration mutation. std file locks are
/// released when the file handle closes; `unlock` is called explicitly too.
pub(crate) struct ProfileLock {
    file: std::fs::File,
}

/// Blocking acquisition of the profile lock (`config.lock`) used by session
/// saves to keep the owner check + session commit atomic against ConfigWriter.
pub(crate) fn lock_profile(paths: &Paths) -> Result<ProfileLock, String> {
    ProfileLock::acquire(paths)
}

/// Nonblocking acquisition attempt; `Ok(None)` means another writer holds it.
pub(crate) fn try_lock_profile(paths: &Paths) -> Result<Option<ProfileLock>, String> {
    ProfileLock::try_acquire(paths)
}

/// Bounded acquisition honoring a shutdown deadline (exit session save).
pub(crate) fn lock_profile_until(paths: &Paths, deadline: Instant) -> Result<ProfileLock, String> {
    let writer_deadline = WriterDeadline::default();
    writer_deadline.set(deadline);
    ProfileLock::acquire_until(paths, &writer_deadline)
}

/// Shared shutdown deadline observed by the writer thread's lock wait and by
/// [`ConfigWriter::drop`]. `None` keeps the normal blocking behavior.
#[derive(Clone, Default)]
struct WriterDeadline {
    limit: Arc<Mutex<Option<Instant>>>,
}

impl WriterDeadline {
    fn set(&self, limit: Instant) {
        *self
            .limit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(limit);
    }

    fn current(&self) -> Option<Instant> {
        *self
            .limit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn expired(&self) -> bool {
        self.current().is_some_and(|limit| Instant::now() >= limit)
    }
}

impl ProfileLock {
    fn open_lock_file(paths: &Paths) -> Result<std::fs::File, String> {
        let lock_path = paths.config_lock_file();
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|err| {
                format!("no se pudo crear la carpeta del lock de configuración: {err}")
            })?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|err| format!("no se pudo abrir config.lock: {err}"))
    }

    /// Blocking exclusive acquisition (direct writes that must wait for the
    /// lock).
    fn acquire(paths: &Paths) -> Result<Self, String> {
        let file = Self::open_lock_file(paths)?;
        file.lock()
            .map_err(|err| format!("no se pudo bloquear config.lock: {err}"))?;
        Ok(Self { file })
    }

    /// Nonblocking acquisition for startup reads: `Ok(None)` means another
    /// handle currently holds the profile lock, so the caller must read
    /// without mutating/quarantining the profile.
    fn try_acquire(paths: &Paths) -> Result<Option<Self>, String> {
        let file = Self::open_lock_file(paths)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(err)) => {
                Err(format!("no se pudo bloquear config.lock: {err}"))
            }
        }
    }

    /// Writer acquisition: polls with a short backoff so the shared shutdown
    /// deadline can abort the lock wait instead of hanging the flush and
    /// [`ConfigWriter::drop`]. Without a shutdown deadline it waits until the
    /// lock is released (normal flush behavior).
    fn acquire_until(paths: &Paths, deadline: &WriterDeadline) -> Result<Self, String> {
        let file = Self::open_lock_file(paths)?;
        let deadline_error =
            || "config.lock ocupado: límite de cierre alcanzado; cambios sin guardar".to_owned();
        loop {
            if deadline.expired() {
                return Err(deadline_error());
            }
            match file.try_lock() {
                Ok(()) => {
                    // Never start a write once the shutdown deadline has passed,
                    // even if the lock became free at the last moment.
                    if deadline.expired() {
                        return Err(deadline_error());
                    }
                    return Ok(Self { file });
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(std::fs::TryLockError::Error(err)) => {
                    return Err(format!("no se pudo bloquear config.lock: {err}"));
                }
            }
        }
    }
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Credential identity of a session, used as the compare-and-swap key for
/// session-owned writes/clears owned by an existing session. Only the
/// credential pair (access + refresh token) identifies the session: the
/// ephemeral `session_id` and other account metadata are deliberately excluded
/// so another instance's `/sessions` refresh for the same login cannot block a
/// token renewal or clear. `Default` is the binding of a signed-out profile
/// (all fields `None`).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CredentialBinding {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
}

impl Config {
    /// Snapshot of the credential pair identifying the active session on disk.
    pub fn credential_binding(&self) -> CredentialBinding {
        CredentialBinding {
            access_token: self.access_token.clone(),
            refresh_token: self.refresh_token.clone(),
        }
    }
}

/// Outcome of a conditional save or clear command: whether it actually wrote
/// `config.json` or skipped because the disk profile belonged to another/newer
/// login (binding mismatch, nonfatal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Applied,
    SkippedBindingMismatch,
}

enum ConfigWriteCmd {
    /// Fresh device-login commit: overwrite the profile unconditionally under
    /// the lock.
    SaveFresh {
        cfg: Config,
        ack: std::sync::mpsc::Sender<Result<WriteOutcome, String>>,
    },
    /// Session-owned write (token renewal, prefs of an existing session):
    /// compare-and-swap; skipped when the disk binding differs from `expected`.
    SaveConditional {
        cfg: Config,
        expected: CredentialBinding,
        ack: std::sync::mpsc::Sender<Result<WriteOutcome, String>>,
    },
    /// Expiry/sign-out clear: reload under the lock and clear credentials only
    /// when the disk binding still equals `expected`.
    ClearSessionIfMatches {
        expected: CredentialBinding,
        ack: std::sync::mpsc::Sender<Result<WriteOutcome, String>>,
    },
    Flush {
        ack: std::sync::mpsc::Sender<Result<(), String>>,
    },
}

/// Single background writer that serializes every configuration mutation so
/// an older snapshot can never overwrite a later clear. Writes happen off the
/// UI frame-drain path. Every command returns its actual outcome (`Applied` /
/// `SkippedBindingMismatch`) or I/O/parse error through an ack channel.
///
/// [`ConfigWriter::flush`] is a barrier for **processing** queued commands and
/// reporting I/O/parse errors (first error accumulated since the previous
/// flush): `Ok(())` means no queued command failed with an I/O/parse error, not
/// that every command wrote to disk — a conditional command skipped on binding
/// mismatch is a nonfatal `Ok(SkippedBindingMismatch)`.
pub struct ConfigWriter {
    tx: Option<std::sync::mpsc::Sender<ConfigWriteCmd>>,
    handle: Option<std::thread::JoinHandle<()>>,
    deadline: WriterDeadline,
    /// True while the writer thread executes a filesystem write closure (the
    /// profile lock is already held, so a shutdown timeout here is
    /// indeterminate rather than a definite "not written").
    in_progress: Arc<AtomicBool>,
    /// Test synchronization: count of commands the writer finished servicing
    /// (ack delivery attempted), so tests can observe a failed write without
    /// consuming the App's unread acknowledgement or sleeping.
    #[allow(dead_code)] // Written in production, read by test synchronization.
    processed: Arc<AtomicUsize>,
}

impl ConfigWriter {
    pub fn spawn(paths: Paths) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<ConfigWriteCmd>();
        let deadline = WriterDeadline::default();
        let writer_deadline = deadline.clone();
        let in_progress = Arc::new(AtomicBool::new(false));
        let processed = Arc::new(AtomicUsize::new(0));
        let writer_progress = in_progress.clone();
        let writer_processed = processed.clone();
        let handle = std::thread::Builder::new()
            .name("tidal-config-writer".to_owned())
            .spawn(move || {
                run_config_writer(
                    paths,
                    rx,
                    writer_deadline,
                    writer_progress,
                    writer_processed,
                )
            })
            .expect("failed to spawn config writer thread");
        Self {
            tx: Some(tx),
            handle: Some(handle),
            deadline,
            in_progress,
            processed,
        }
    }

    #[cfg(test)]
    pub fn processed_count(&self) -> usize {
        self.processed.load(Ordering::SeqCst)
    }

    /// Bounds subsequent profile-lock waits performed by the writer thread.
    /// Used by App shutdown so a lock held by another instance cannot hang the
    /// flush nor [`ConfigWriter::drop`]; commands that cannot acquire the lock
    /// before `deadline` fail with an "unsaved changes" error instead of
    /// writing. Normal flushes are unchanged when writes complete on time.
    pub fn set_shutdown_deadline(&self, deadline: Instant) {
        self.deadline.set(deadline);
    }

    /// Fresh device-login commit: overwrites auth unconditionally under the
    /// profile lock (always `Applied` on success).
    pub fn save_fresh(
        &self,
        cfg: Config,
    ) -> std::sync::mpsc::Receiver<Result<WriteOutcome, String>> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        if let Some(tx) = &self.tx {
            let _ = tx.send(ConfigWriteCmd::SaveFresh { cfg, ack: ack_tx });
        }
        ack_rx
    }

    /// Session-owned write: writes only when the on-disk credential binding
    /// still equals `expected`; otherwise leaves the newer disk profile alone
    /// and reports `Ok(SkippedBindingMismatch)`.
    pub fn save_conditional(
        &self,
        cfg: Config,
        expected: CredentialBinding,
    ) -> std::sync::mpsc::Receiver<Result<WriteOutcome, String>> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        if let Some(tx) = &self.tx {
            let _ = tx.send(ConfigWriteCmd::SaveConditional {
                cfg,
                expected,
                ack: ack_tx,
            });
        }
        ack_rx
    }

    /// Reloads the on-disk profile under the lock and clears its credentials
    /// only when it still matches `expected` (the rejected session). Returns
    /// `Applied` only when credentials were actually removed; a missing file or
    /// a different binding reports `SkippedBindingMismatch`.
    pub fn clear_session_if_matches(
        &self,
        expected: CredentialBinding,
    ) -> std::sync::mpsc::Receiver<Result<WriteOutcome, String>> {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        if let Some(tx) = &self.tx {
            let _ = tx.send(ConfigWriteCmd::ClearSessionIfMatches {
                expected,
                ack: ack_tx,
            });
        }
        ack_rx
    }

    /// Barrier for processing queued commands: waits until every command
    /// queued before this call has been processed and returns the first actual
    /// I/O/parse error accumulated since the previous flush. It does NOT prove
    /// every command wrote to disk (binding-mismatch skips are nonfatal).
    pub fn flush(&self) -> Result<(), String> {
        let Some(tx) = &self.tx else {
            return Err("config writer unavailable".to_owned());
        };
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        tx.send(ConfigWriteCmd::Flush { ack: ack_tx })
            .map_err(|_| "config writer unavailable".to_owned())?;
        ack_rx
            .recv()
            .map_err(|_| "config writer stopped".to_owned())?
    }

    /// Deadline-bounded barrier used during shutdown: waits for queued
    /// commands only until `deadline`. If the writer is still blocked (e.g., on
    /// `config.lock` held by another instance) the flush reports unsaved
    /// changes instead of hanging. When writes complete on time this returns
    /// the same result as [`ConfigWriter::flush`].
    pub fn flush_until(&self, deadline: Instant) -> Result<(), String> {
        let Some(tx) = &self.tx else {
            return Err("config writer unavailable".to_owned());
        };
        // Never enqueue a barrier whose deadline already passed: its receiver
        // would be abandoned and an abandoned barrier must not be the one that
        // consumes/clears a stored write error.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(shutdown_timeout_message(self.is_write_in_progress()).to_owned());
        }
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        tx.send(ConfigWriteCmd::Flush { ack: ack_tx })
            .map_err(|_| "config writer unavailable".to_owned())?;
        match ack_rx.recv_timeout(remaining) {
            Ok(result) => result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Err(shutdown_timeout_message(self.is_write_in_progress()).to_owned())
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err("config writer stopped".to_owned())
            }
        }
    }

    fn is_write_in_progress(&self) -> bool {
        self.in_progress.load(Ordering::SeqCst)
    }
}

impl Drop for ConfigWriter {
    fn drop(&mut self) {
        // Closing the channel lets the writer drain all queued writes and exit.
        // Without a shutdown deadline, joining waits for the last change to
        // reach disk. With one, cleanup observes the same deadline as the
        // flush instead of hanging on a profile lock held by another instance.
        self.tx = None;
        let Some(handle) = self.handle.take() else {
            return;
        };
        match self.deadline.current() {
            None => {
                let _ = handle.join();
            }
            Some(limit) => {
                while !handle.is_finished() {
                    if Instant::now() >= limit {
                        if self.is_write_in_progress() {
                            tracing::error!(
                                "el escritor de configuración sigue con una escritura en curso al alcanzar el límite de cierre; resultado indeterminado (pueden quedar cambios sin guardar)"
                            );
                        } else {
                            tracing::error!(
                                "el escritor de configuración no terminó antes del límite de cierre; pueden quedar cambios sin guardar"
                            );
                        }
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let _ = handle.join();
            }
        }
    }
}

fn with_profile_lock<T>(
    paths: &Paths,
    deadline: &WriterDeadline,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let _lock = ProfileLock::acquire_until(paths, deadline)?;
    f()
}

fn record_unflushed_error(accumulated: &mut Option<String>, result: &Result<WriteOutcome, String>) {
    if let Err(err) = result
        && accumulated.is_none()
    {
        *accumulated = Some(err.clone());
    }
}

/// Message for a shutdown deadline that expired around the writer. A write
/// already inside the filesystem closure may still commit after the App stops
/// waiting, so it is reported as indeterminate; a command that could not even
/// acquire the lock/profile has not written and is reported as unsaved.
fn shutdown_timeout_message(in_progress: bool) -> &'static str {
    if in_progress {
        "límite de cierre alcanzado con una escritura de configuración en curso: estado indeterminado (puede haberse escrito o quedar sin guardar)"
    } else {
        "no se pudo vaciar la configuración antes del límite de cierre; cambios sin guardar"
    }
}

fn with_write_progress<T>(
    in_progress: &AtomicBool,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    in_progress.store(true, Ordering::SeqCst);
    let result = f();
    in_progress.store(false, Ordering::SeqCst);
    result
}

fn run_config_writer(
    paths: Paths,
    rx: std::sync::mpsc::Receiver<ConfigWriteCmd>,
    deadline: WriterDeadline,
    in_progress: Arc<AtomicBool>,
    processed: Arc<AtomicUsize>,
) {
    let mut unflushed_error: Option<String> = None;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            ConfigWriteCmd::SaveFresh { cfg, ack } => {
                let result = with_profile_lock(&paths, &deadline, || {
                    with_write_progress(&in_progress, || {
                        write_config_unlocked(&paths, &cfg)
                            .map(|()| WriteOutcome::Applied)
                            .map_err(|err| err.to_string())
                    })
                });
                record_unflushed_error(&mut unflushed_error, &result);
                let _ = ack.send(result);
                processed.fetch_add(1, Ordering::SeqCst);
            }
            ConfigWriteCmd::SaveConditional { cfg, expected, ack } => {
                let result = with_profile_lock(&paths, &deadline, || {
                    with_write_progress(&in_progress, || {
                        conditional_save_locked(&paths, &cfg, &expected)
                    })
                });
                record_unflushed_error(&mut unflushed_error, &result);
                let _ = ack.send(result);
                processed.fetch_add(1, Ordering::SeqCst);
            }
            ConfigWriteCmd::ClearSessionIfMatches { expected, ack } => {
                let result = with_profile_lock(&paths, &deadline, || {
                    with_write_progress(&in_progress, || clear_session_locked(&paths, &expected))
                });
                record_unflushed_error(&mut unflushed_error, &result);
                let _ = ack.send(result);
                processed.fetch_add(1, Ordering::SeqCst);
            }
            ConfigWriteCmd::Flush { ack } => {
                let result = match &unflushed_error {
                    Some(err) => Err(err.clone()),
                    None => Ok(()),
                };
                if ack.send(result).is_ok() {
                    // The caller received the error (or Ok): consume it once.
                    unflushed_error = None;
                }
                // On delivery failure the receiver was abandoned
                // (timeout/unwind): retain the stored write error for the next
                // barrier that can deliver it.
                processed.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

/// Compare-and-swap session save using a fallible non-mutating read. Must be
/// called with the profile lock held. A missing file is the empty profile
/// (binding all `None`); read/parse errors fail the command instead of
/// falling back to defaults.
fn conditional_save_locked(
    paths: &Paths,
    cfg: &Config,
    expected: &CredentialBinding,
) -> Result<WriteOutcome, String> {
    match read_config_file(paths)? {
        Some(disk) => {
            if disk.credential_binding() != *expected {
                tracing::info!("config.json en disco pertenece a otra sesión; no se sobrescribe");
                return Ok(WriteOutcome::SkippedBindingMismatch);
            }
        }
        None => {
            if *expected != CredentialBinding::default() {
                return Ok(WriteOutcome::SkippedBindingMismatch);
            }
        }
    }
    write_config_unlocked(paths, cfg)
        .map(|()| WriteOutcome::Applied)
        .map_err(|err| err.to_string())
}

/// Clears the on-disk session only when the disk profile still carries the
/// exact rejected credential binding; another instance's newer login wins.
/// A missing profile reports `SkippedBindingMismatch` (nothing removed). Must
/// be called with the profile lock held and uses a fallible non-mutating read.
fn clear_session_locked(
    paths: &Paths,
    expected: &CredentialBinding,
) -> Result<WriteOutcome, String> {
    let Some(mut disk) = read_config_file(paths)? else {
        return Ok(WriteOutcome::SkippedBindingMismatch);
    };
    if disk.credential_binding() != *expected {
        tracing::info!("config.json en disco pertenece a otra sesión; no se limpia");
        return Ok(WriteOutcome::SkippedBindingMismatch);
    }
    disk.clear_auth();
    write_config_unlocked(paths, &disk)
        .map(|()| WriteOutcome::Applied)
        .map_err(|err| err.to_string())
}

/// Renames `path` to `<name>.corrupt`, replacing any previous quarantine file.
/// Returns the quarantine path on success.
pub fn quarantine(path: &Path) -> Option<PathBuf> {
    // Never touch an existing quarantine file when there is nothing to move.
    if std::fs::symlink_metadata(path).is_err() {
        return None;
    }
    let dest = sibling_with_suffix(path, ".corrupt");
    if std::fs::rename(path, &dest).is_ok() {
        return Some(dest);
    }
    // Windows may refuse to replace a read-only/locked quarantine file; drop
    // the old one and retry once. Never panics: callers treat this as best effort.
    let _ = std::fs::remove_file(&dest);
    std::fs::rename(path, &dest).ok().map(|()| dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeDelta, TimeZone, Utc};
    use std::path::{Path, PathBuf};

    fn temp_paths(dir: &tempfile::TempDir) -> Paths {
        Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        )
    }

    #[test]
    fn defaults_match_spec() {
        let cfg = Config::default();
        assert_eq!(cfg.country_code, "US");
        assert!(cfg.access_token.is_none());
        assert!(cfg.refresh_token.is_none());
        assert!(cfg.expires_at.is_none());
        assert!(cfg.session_id.is_none());
        assert!(cfg.user_id.is_none());
        assert!(cfg.client_id.is_none());
        assert!(cfg.client_secret.is_none());

        let p = Prefs::default();
        assert_eq!(p.volume, 80);
        assert!(!p.shuffle);
        assert_eq!(p.repeat, RepeatMode::Off);
        assert!(!p.queue_panel_open);
        assert_eq!(p.right_panel_tab, RightPanelTab::Queue);
        assert_eq!(p.theme, "dark");
        assert_eq!(p.language, LanguagePref::System);
        assert!(p.download_dir.is_none());
        assert_eq!(p.quality_pref, QualityPref::LosslessPreferred);
        assert_eq!(p.concurrent_downloads, 2);
        assert!(p.window_size.is_none());
        assert!(p.auto_update);
        assert!(p.adaptive_art_background);
        assert!(p.recent_tracks.is_empty());
        assert_eq!(
            p.sorts,
            SortsPrefs {
                tracks: SortKey::Alpha,
                albums: SortKey::Alpha,
                artists: SortKey::Alpha,
                playlists: SortKey::Alpha,
            }
        );
        assert_eq!(cfg.prefs, p);

        let default_dir = p.download_dir_or_default();
        assert_eq!(default_dir, default_download_dir());
        assert!(default_dir.ends_with("Tidal Desktop"));

        let custom = Prefs {
            download_dir: Some(PathBuf::from(r"D:\Music\Custom")),
            ..Prefs::default()
        };
        assert_eq!(
            custom.download_dir_or_default(),
            PathBuf::from(r"D:\Music\Custom")
        );
    }

    #[test]
    fn roundtrip_preserves_all_fields() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        let cfg = sample_config();

        save_config(&paths, &cfg).unwrap();

        assert_eq!(paths.config_file().file_name().unwrap(), "config.json");
        assert!(paths.config_file().is_file());
        let tmp = dir
            .path()
            .join("roaming")
            .join(APP_DIR)
            .join("config.json.tmp");
        assert!(!tmp.exists(), "temporary file must be renamed away");

        let loaded = load_config(&paths);
        assert_eq!(loaded, cfg);
    }

    fn recent_track(id: u64, title: &str) -> QueueTrack {
        QueueTrack {
            id,
            title: title.to_owned(),
            ..QueueTrack::default()
        }
    }

    fn sample_config() -> Config {
        Config {
            access_token: Some("access-token".into()),
            refresh_token: Some("refresh-token".into()),
            expires_at: Some("2030-01-02T03:04:05Z".into()),
            session_id: Some("session-123".into()),
            user_id: Some(42),
            country_code: "AR".into(),
            client_id: Some("client-id".into()),
            client_secret: Some("client-secret".into()),
            prefs: Prefs {
                volume: 55,
                shuffle: true,
                repeat: RepeatMode::Track,
                queue_panel_open: true,
                right_panel_tab: RightPanelTab::Lyrics,
                theme: "dark".into(),
                language: LanguagePref::Es,
                download_dir: Some(PathBuf::from(r"D:\Musica\Tidal")),
                quality_pref: QualityPref::High,
                concurrent_downloads: 4,
                window_size: Some([1024.0, 680.0]),
                auto_update: false,
                adaptive_art_background: false,
                island: IslandPrefs::default(),
                recent_tracks: vec![recent_track(7, "Pista reciente")],
                sorts: SortsPrefs {
                    tracks: SortKey::Date,
                    albums: SortKey::Artist,
                    artists: SortKey::Alpha,
                    playlists: SortKey::Date,
                },
            },
        }
    }

    #[test]
    fn missing_file_returns_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);

        let cfg = load_config(&paths);
        assert_eq!(cfg, Config::default());
        assert!(!cfg_path_corrupt(&paths).exists());
    }

    fn cfg_path_corrupt(paths: &Paths) -> PathBuf {
        let mut s = paths.config_file().into_os_string();
        s.push(".corrupt");
        PathBuf::from(s)
    }

    #[test]
    fn corrupt_config_is_quarantined_and_returns_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let original = b"{not json";
        std::fs::write(paths.config_file(), original).unwrap();

        let cfg = load_config(&paths);
        assert_eq!(cfg, Config::default());

        let corrupt = paths.config_dir.join("config.json.corrupt");
        assert!(corrupt.is_file(), "corrupt file must be quarantined");
        assert_eq!(std::fs::read(&corrupt).unwrap(), original);
        assert!(!paths.config_file().exists());
    }

    #[test]
    fn token_validity_uses_sixty_second_margin() {
        let now = Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap();
        let mut cfg = Config {
            access_token: Some("valid-token".into()),
            expires_at: Some((now + TimeDelta::seconds(59)).to_rfc3339()),
            ..Config::default()
        };
        assert!(!cfg.token_valid_at(now), "59s left is within the margin");

        cfg.expires_at = Some((now + TimeDelta::seconds(60)).to_rfc3339());
        assert!(!cfg.token_valid_at(now), "exactly 60s left is not valid");

        cfg.expires_at = Some((now + TimeDelta::seconds(61)).to_rfc3339());
        assert!(cfg.token_valid_at(now), "61s left is beyond the margin");

        cfg.expires_at = Some("not-a-date".into());
        assert!(!cfg.token_valid_at(now), "garbage expiry is invalid");

        cfg.expires_at = None;
        assert!(!cfg.token_valid_at(now));

        cfg.expires_at = Some((now + TimeDelta::seconds(3600)).to_rfc3339());
        cfg.access_token = Some(String::new());
        assert!(!cfg.token_valid_at(now), "empty token is invalid");

        cfg.access_token = None;
        assert!(!cfg.token_valid_at(now), "missing token is invalid");
    }

    #[test]
    fn clear_auth_keeps_prefs() {
        let mut cfg = sample_config();
        let prefs = cfg.prefs.clone();

        cfg.clear_auth();

        assert!(cfg.access_token.is_none());
        assert!(cfg.refresh_token.is_none());
        assert!(cfg.expires_at.is_none());
        assert!(cfg.session_id.is_none());
        assert!(cfg.user_id.is_none());
        assert!(cfg.country_code.is_empty());
        assert_eq!(cfg.prefs, prefs);
        assert_eq!(cfg.client_id.as_deref(), Some("client-id"));
        assert_eq!(cfg.client_secret.as_deref(), Some("client-secret"));
    }

    #[test]
    fn paths_layout_matches_spec() {
        let config_dir = PathBuf::from(r"C:\Users\test\AppData\Roaming\tidal-desktop");
        let cache_dir = PathBuf::from(r"C:\Users\test\AppData\Local\tidal-desktop");
        let paths = Paths::at(config_dir.clone(), cache_dir.clone());

        assert_eq!(paths.config_dir, config_dir);
        assert_eq!(paths.cache_dir, cache_dir);
        assert_eq!(paths.config_file(), config_dir.join("config.json"));
        assert_eq!(paths.session_file(), config_dir.join("session.json"));
        assert_eq!(paths.downloads_file(), config_dir.join("downloads.json"));
        assert_eq!(paths.covers_dir(), cache_dir.join("cache").join("covers"));
        assert_eq!(
            paths.manifests_dir(),
            cache_dir.join("cache").join("manifests")
        );
        assert_eq!(paths.log_dir(), cache_dir.join("logs"));
    }

    #[test]
    fn detect_uses_dirs_with_app_dir() {
        let paths = Paths::detect();
        assert_eq!(paths.config_dir, dirs::config_dir().unwrap().join(APP_DIR));
        assert_eq!(paths.cache_dir, dirs::cache_dir().unwrap().join(APP_DIR));
    }

    #[test]
    fn enums_serialize_with_expected_names() {
        let cases = [
            (serde_json::to_string(&RepeatMode::Off).unwrap(), "\"off\""),
            (
                serde_json::to_string(&RepeatMode::Queue).unwrap(),
                "\"queue\"",
            ),
            (
                serde_json::to_string(&RepeatMode::Track).unwrap(),
                "\"track\"",
            ),
            (
                serde_json::to_string(&RightPanelTab::Queue).unwrap(),
                "\"queue\"",
            ),
            (
                serde_json::to_string(&RightPanelTab::Lyrics).unwrap(),
                "\"lyrics\"",
            ),
            (
                serde_json::to_string(&QualityPref::LosslessPreferred).unwrap(),
                "\"lossless_preferred\"",
            ),
            (
                serde_json::to_string(&QualityPref::High).unwrap(),
                "\"high\"",
            ),
            (serde_json::to_string(&SortKey::Alpha).unwrap(), "\"alpha\""),
            (serde_json::to_string(&SortKey::Date).unwrap(), "\"date\""),
            (
                serde_json::to_string(&SortKey::Artist).unwrap(),
                "\"artist\"",
            ),
        ];
        for (actual, expected) in cases {
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn partial_config_fills_missing_fields_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_file(),
            br#"{"prefs":{"volume":55,"language":"es"},"refresh_token":"r"}"#,
        )
        .unwrap();

        let cfg = load_config(&paths);
        assert_eq!(cfg.prefs.volume, 55);
        assert_eq!(cfg.prefs.language, LanguagePref::Es);
        assert_eq!(cfg.prefs.concurrent_downloads, 2);
        assert!(cfg.prefs.auto_update);
        assert!(cfg.prefs.adaptive_art_background);
        assert_eq!(cfg.prefs.sorts.tracks, SortKey::Alpha);
        assert_eq!(cfg.country_code, "US");
        assert_eq!(cfg.refresh_token.as_deref(), Some("r"));
        assert!(cfg.access_token.is_none());
    }

    #[test]
    fn atomic_write_creates_parents_and_replaces_existing() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested").join("deeper").join("data.bin");

        atomic_write(&target, b"first").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"first");

        atomic_write(&target, b"second").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"second");

        let mut tmp = target.clone().into_os_string();
        tmp.push(".tmp");
        assert!(!PathBuf::from(tmp).exists(), "no temp file must remain");
    }

    fn wait_ack(
        rx: std::sync::mpsc::Receiver<Result<WriteOutcome, String>>,
    ) -> Result<WriteOutcome, String> {
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("writer must acknowledge the command")
    }

    fn tmp_dir_blocker(paths: &Paths) -> PathBuf {
        let mut tmp = paths.config_file().into_os_string();
        tmp.push(".tmp");
        PathBuf::from(tmp)
    }

    #[test]
    fn config_writer_preserves_order_and_flushes_last_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        let writer = ConfigWriter::spawn(paths.clone());

        let signed_in = sample_config();
        let binding = signed_in.credential_binding();
        assert_eq!(
            wait_ack(writer.save_fresh(signed_in.clone())),
            Ok(WriteOutcome::Applied)
        );
        // The later clear is queued after the token snapshot and must win.
        assert_eq!(
            wait_ack(writer.clear_session_if_matches(binding)),
            Ok(WriteOutcome::Applied)
        );
        assert_eq!(writer.flush(), Ok(()));
        assert!(
            paths.config_lock_file().is_file(),
            "profile lock file must live next to config.json"
        );
        assert_eq!(
            paths.config_lock_file(),
            paths.config_dir.join("config.lock")
        );

        let disk = load_config(&paths);
        assert!(disk.access_token.is_none());
        assert!(disk.refresh_token.is_none());
        assert!(disk.session_id.is_none());
        assert_eq!(disk.prefs, signed_in.prefs);
        assert_eq!(disk.client_id, signed_in.client_id);
    }

    #[test]
    fn config_writer_clear_if_matches_leaves_newer_disk_session_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);

        // In-memory session A was rejected...
        let session_a = sample_config();
        let binding_a = session_a.credential_binding();
        // ...but another instance saved a newer session B in the meantime.
        let mut session_b = sample_config();
        session_b.access_token = Some("newer-access".into());
        session_b.refresh_token = Some("newer-refresh".into());
        session_b.session_id = Some("newer-session".into());
        session_b.prefs.volume = 33;
        save_config(&paths, &session_b).unwrap();

        let writer = ConfigWriter::spawn(paths.clone());
        assert_eq!(
            wait_ack(writer.clear_session_if_matches(binding_a)),
            Ok(WriteOutcome::SkippedBindingMismatch),
            "a skipped clear must be distinguishable from an applied clear"
        );
        assert_eq!(writer.flush(), Ok(()));

        let disk = load_config(&paths);
        assert_eq!(
            disk, session_b,
            "a stale expiry must not erase another instance's newer login"
        );

        // When the disk still holds the rejected session, credentials are cleared.
        save_config(&paths, &session_a).unwrap();
        assert_eq!(
            wait_ack(writer.clear_session_if_matches(session_a.credential_binding())),
            Ok(WriteOutcome::Applied)
        );
        assert_eq!(writer.flush(), Ok(()));
        let disk = load_config(&paths);
        assert!(disk.access_token.is_none());
        assert!(disk.refresh_token.is_none());
        assert!(disk.session_id.is_none());
        assert_eq!(disk.prefs, session_a.prefs);
        assert_eq!(disk.client_id, session_a.client_id);
    }

    #[test]
    fn config_writer_conditional_cas_skips_newer_login_and_writes_on_match() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);

        let session_a = sample_config();
        let binding_a = session_a.credential_binding();
        save_config(&paths, &session_a).unwrap();

        let mut renewed = session_a.clone();
        renewed.access_token = Some("renewed-access".into());
        renewed.session_id = Some("renewed-session".into());
        renewed.prefs.volume = 51;

        // Matching binding: the session-owned snapshot is written.
        let writer = ConfigWriter::spawn(paths.clone());
        assert_eq!(
            wait_ack(writer.save_conditional(renewed.clone(), binding_a.clone())),
            Ok(WriteOutcome::Applied)
        );
        assert_eq!(writer.flush(), Ok(()));
        assert_eq!(load_config(&paths), renewed);

        // Another instance commits a fresh login B...
        let mut session_b = sample_config();
        session_b.access_token = Some("newer-access".into());
        session_b.refresh_token = Some("newer-refresh".into());
        session_b.session_id = Some("newer-session".into());
        session_b.prefs.volume = 33;
        let other_writer = ConfigWriter::spawn(paths.clone());
        assert_eq!(
            wait_ack(other_writer.save_fresh(session_b.clone())),
            Ok(WriteOutcome::Applied)
        );
        assert_eq!(other_writer.flush(), Ok(()));

        // ...then this instance's successful refresh tries to save A's tokens
        // with the old binding: CAS mismatch must skip the write.
        let mut stale_renewal = renewed.clone();
        stale_renewal.access_token = Some("stale-renewed-access".into());
        assert_eq!(
            wait_ack(writer.save_conditional(stale_renewal, binding_a)),
            Ok(WriteOutcome::SkippedBindingMismatch)
        );
        assert_eq!(writer.flush(), Ok(()));
        assert_eq!(
            load_config(&paths),
            session_b,
            "a stale instance's refresh must not overwrite the newer saved login"
        );
    }

    #[test]
    fn config_writer_reports_save_and_clear_failures_through_ack_and_flush() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        // A directory in place of config.json makes atomic replace fail.
        std::fs::create_dir_all(paths.config_file()).unwrap();

        let writer = ConfigWriter::spawn(paths.clone());
        let save_result = wait_ack(writer.save_fresh(sample_config()));
        assert!(save_result.is_err(), "saving over a directory must fail");
        assert!(
            writer.flush().is_err(),
            "flush must surface the failed write instead of acknowledging it"
        );
        assert_eq!(writer.flush(), Ok(()), "the failure is reported once");

        // A failing conditional clear (blocked temp file) reports Err too.
        let dir2 = tempfile::tempdir().unwrap();
        let paths2 = temp_paths(&dir2);
        let session = sample_config();
        save_config(&paths2, &session).unwrap();
        std::fs::create_dir_all(tmp_dir_blocker(&paths2)).unwrap();

        let writer2 = ConfigWriter::spawn(paths2.clone());
        assert!(
            wait_ack(writer2.clear_session_if_matches(session.credential_binding())).is_err(),
            "a clear that cannot write must report the failure"
        );
        assert!(writer2.flush().is_err());
        assert_eq!(
            load_config(&paths2),
            session,
            "the old profile remains intact after the failed clear"
        );

        // Freeing the path lets a retry against the same binding succeed.
        std::fs::remove_dir_all(tmp_dir_blocker(&paths2)).unwrap();
        assert_eq!(
            wait_ack(writer2.clear_session_if_matches(session.credential_binding())),
            Ok(WriteOutcome::Applied)
        );
        assert_eq!(writer2.flush(), Ok(()));
        assert!(load_config(&paths2).access_token.is_none());
    }

    #[test]
    fn config_writer_conditional_commands_fail_on_unreadable_profile_without_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let corrupt = b"{not json";
        std::fs::write(paths.config_file(), corrupt).unwrap();

        let writer = ConfigWriter::spawn(paths.clone());
        let session = sample_config();
        let save_result =
            wait_ack(writer.save_conditional(session.clone(), CredentialBinding::default()));
        assert!(
            save_result.is_err(),
            "CAS save must fail when the existing profile cannot be parsed, not branch on defaults"
        );
        assert!(writer.flush().is_err());
        assert_eq!(
            std::fs::read(paths.config_file()).unwrap(),
            corrupt,
            "CAS paths must not quarantine/mutate the unreadable profile"
        );
        assert!(!paths.config_file().with_extension("json.corrupt").exists());

        let clear_result = wait_ack(writer.clear_session_if_matches(session.credential_binding()));
        assert!(
            clear_result.is_err(),
            "CAS clear must fail when the profile cannot be read"
        );
        assert!(writer.flush().is_err());
        assert_eq!(std::fs::read(paths.config_file()).unwrap(), corrupt);

        // Missing file is the empty profile: an empty-binding conditional save
        // applies, while clearing a nonempty binding is a nonfatal skip.
        let dir2 = tempfile::tempdir().unwrap();
        let paths2 = temp_paths(&dir2);
        let writer2 = ConfigWriter::spawn(paths2.clone());
        let prefs_only = Config::default();
        assert_eq!(
            wait_ack(writer2.save_conditional(prefs_only.clone(), CredentialBinding::default())),
            Ok(WriteOutcome::Applied)
        );
        assert_eq!(load_config(&paths2), prefs_only);
        std::fs::remove_file(paths2.config_file()).unwrap();
        assert_eq!(
            wait_ack(writer2.clear_session_if_matches(session.credential_binding())),
            Ok(WriteOutcome::SkippedBindingMismatch)
        );
        assert!(
            !paths2.config_file().exists(),
            "clearing a missing profile must not create one"
        );
    }

    #[test]
    fn startup_load_does_not_quarantine_a_newer_valid_login_saved_concurrently() {
        for _ in 0..12 {
            let dir = tempfile::tempdir().unwrap();
            let paths = temp_paths(&dir);
            std::fs::create_dir_all(&paths.config_dir).unwrap();
            std::fs::write(paths.config_file(), b"{corrupt").unwrap();
            let valid = sample_config();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

            let load_barrier = barrier.clone();
            let load_paths = paths.clone();
            let loader = std::thread::spawn(move || {
                load_barrier.wait();
                let _ = load_config(&load_paths);
            });
            let save_barrier = barrier.clone();
            let save_paths = paths.clone();
            let saved = valid.clone();
            let saver = std::thread::spawn(move || {
                save_barrier.wait();
                save_config(&save_paths, &saved).unwrap();
            });
            loader.join().unwrap();
            saver.join().unwrap();

            assert_eq!(
                load_config(&paths),
                valid,
                "a valid login saved by another instance must remain at config.json"
            );
        }
    }

    #[test]
    fn quarantine_overwrites_previous_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        let expected = dir.path().join("state.json.corrupt");

        std::fs::write(&file, b"old-garbage").unwrap();
        assert_eq!(quarantine(&file), Some(expected.clone()));
        assert_eq!(std::fs::read(&expected).unwrap(), b"old-garbage");

        std::fs::write(&file, b"new-garbage").unwrap();
        assert_eq!(quarantine(&file), Some(expected.clone()));
        assert_eq!(std::fs::read(&expected).unwrap(), b"new-garbage");
        assert!(!file.exists());

        assert_eq!(quarantine(&file), None, "missing source yields None");
        assert!(Path::new(&expected).is_file());
    }

    #[test]
    fn startup_load_returns_promptly_without_quarantine_when_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let corrupt = b"{not json";
        std::fs::write(paths.config_file(), corrupt).unwrap();
        let held = ProfileLock::acquire(&paths).expect("hold profile lock");

        let (tx, rx) = std::sync::mpsc::channel();
        let load_paths = paths.clone();
        let loader = std::thread::spawn(move || {
            let _ = tx.send(load_config(&load_paths));
        });
        let loaded = rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .expect("startup read must not block on the profile lock");
        assert_eq!(loaded, Config::default());
        assert_eq!(
            std::fs::read(paths.config_file()).unwrap(),
            corrupt,
            "corrupt profile must not be quarantined while another handle holds the lock"
        );
        assert!(!cfg_path_corrupt(&paths).exists());
        drop(held);
        loader.join().unwrap();

        // Once the lock is free a later startup load can quarantine and recover.
        let _ = load_config(&paths);
        assert!(cfg_path_corrupt(&paths).exists());
        assert!(!paths.config_file().exists());
    }

    #[test]
    fn metadata_only_session_change_does_not_block_renewal_or_clear() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        let session = sample_config();
        save_config(&paths, &session).unwrap();
        // Another instance persists a fresh /sessions lookup: same tokens and
        // login, only the ephemeral session id changed.
        let mut metadata_only = session.clone();
        metadata_only.session_id = Some("session-from-other-instance".into());
        save_config(&paths, &metadata_only).unwrap();

        let writer = ConfigWriter::spawn(paths.clone());
        let mut renewed = session.clone();
        renewed.access_token = Some("renewed-access".into());
        renewed.refresh_token = Some("renewed-refresh".into());
        renewed.expires_at = Some("2031-01-01T00:00:00Z".into());
        assert_eq!(
            wait_ack(writer.save_conditional(renewed.clone(), session.credential_binding())),
            Ok(WriteOutcome::Applied),
            "metadata-only session id change must not reject the renewal CAS"
        );
        assert_eq!(writer.flush(), Ok(()));
        assert_eq!(load_config(&paths), renewed);

        // A later metadata-only change must not block clearing the credentials.
        let mut metadata_only_again = renewed.clone();
        metadata_only_again.session_id = Some("another-ephemeral-session".into());
        save_config(&paths, &metadata_only_again).unwrap();
        assert_eq!(
            wait_ack(writer.clear_session_if_matches(renewed.credential_binding())),
            Ok(WriteOutcome::Applied),
            "metadata-only session id change must not reject the clear CAS"
        );
        assert_eq!(writer.flush(), Ok(()));
        let disk = load_config(&paths);
        assert!(disk.access_token.is_none());
        assert!(disk.refresh_token.is_none());
        assert!(disk.session_id.is_none());
    }

    #[test]
    fn config_writer_shutdown_deadline_aborts_lock_wait_and_bounds_drop() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        let session = sample_config();
        save_config(&paths, &session).unwrap();
        // Another instance holds config.lock for the whole shutdown window.
        let held = ProfileLock::acquire(&paths).expect("hold profile lock");
        let writer = ConfigWriter::spawn(paths.clone());
        let started = Instant::now();
        let deadline = started + Duration::from_millis(180);
        writer.set_shutdown_deadline(deadline);
        let _save_ack = writer.save_conditional(session.clone(), session.credential_binding());
        let flush = writer.flush_until(deadline);
        assert!(
            flush.is_err(),
            "a lock wait that cannot finish by the deadline must report unsaved changes"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(150),
            "flush must wait until the deadline before giving up: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "flush must be bounded by the shutdown deadline: {elapsed:?}"
        );

        let dropped = Instant::now();
        drop(writer);
        assert!(
            dropped.elapsed() < Duration::from_secs(1),
            "ConfigWriter::drop must observe the same shutdown deadline"
        );
        assert_eq!(
            load_config(&paths),
            session,
            "no write may land while another instance holds the lock"
        );
        drop(held);
    }

    #[test]
    fn expired_flush_until_does_not_consume_pending_write_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        let session = sample_config();
        save_config(&paths, &session).unwrap();
        std::fs::create_dir_all(tmp_dir_blocker(&paths)).unwrap();
        let writer = ConfigWriter::spawn(paths.clone());
        let _save_ack = writer.save_conditional(session.clone(), session.credential_binding());
        let expired = Instant::now() - Duration::from_millis(1);
        assert!(
            writer.flush_until(expired).is_err(),
            "an already-expired barrier reports the shutdown limit"
        );
        assert!(
            writer.flush().is_err(),
            "the queued write error must still be reported once when the abandoned barrier was never enqueued"
        );
        assert_eq!(writer.flush(), Ok(()), "the error is reported once");
        std::fs::remove_dir_all(tmp_dir_blocker(&paths)).unwrap();
    }

    #[test]
    fn abandoned_flush_barrier_retains_write_error_for_later_flush() {
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        let session = sample_config();
        save_config(&paths, &session).unwrap();
        let held = ProfileLock::acquire(&paths).expect("hold profile lock");
        let writer = ConfigWriter::spawn(paths.clone());
        // Writer lock wait is bounded later than the flush barrier, so the
        // barrier's receiver is definitely gone before the writer services it.
        let deadline = Instant::now() + Duration::from_millis(260);
        writer.set_shutdown_deadline(deadline);
        let _save_ack = writer.save_conditional(session.clone(), session.credential_binding());
        let early_barrier = Instant::now() + Duration::from_millis(70);
        assert!(
            writer.flush_until(early_barrier).is_err(),
            "the early barrier times out while the save is still blocked"
        );
        let retained = writer.flush();
        assert!(
            retained.is_err(),
            "a barrier whose acknowledgement receiver disappeared must retain the write error"
        );
        assert_eq!(
            writer.flush(),
            Ok(()),
            "a delivered barrier reports it once"
        );
        drop(held);
    }

    #[test]
    fn clamp_window_size_enforces_minimum() {
        assert_eq!(MIN_WINDOW_SIZE, [1024.0, 680.0]);
        assert_eq!(DEFAULT_WINDOW_SIZE, [1280.0, 800.0]);
        assert_eq!(clamp_window_size([500.0, 300.0]), MIN_WINDOW_SIZE);
        assert_eq!(clamp_window_size([1024.0, 680.0]), [1024.0, 680.0]);
        assert_eq!(clamp_window_size([1600.0, 900.0]), [1600.0, 900.0]);
        assert_eq!(clamp_window_size([0.0, -10.0]), MIN_WINDOW_SIZE);
        assert_eq!(
            clamp_window_size([f32::NAN, f32::INFINITY]),
            MIN_WINDOW_SIZE
        );
        assert_eq!(
            clamp_window_size([f32::NEG_INFINITY, 5000.0]),
            [1024.0, 5000.0]
        );
        assert_eq!(clamp_window_size([f32::MAX, 700.0]), [f32::MAX, 700.0]);
    }

    #[test]
    fn shutdown_timeout_message_distinguishes_write_in_progress() {
        let in_progress = shutdown_timeout_message(true);
        assert!(in_progress.contains("indeterminado"), "{in_progress}");
        assert!(in_progress.contains("sin guardar"), "{in_progress}");
        let waiting = shutdown_timeout_message(false);
        assert!(waiting.contains("sin guardar"), "{waiting}");
        assert!(!waiting.contains("indeterminado"), "{waiting}");
    }

    #[test]
    fn config_file_disabled_auto_update_creates_marker_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("config"), dir.path().join("cache"));
        let mut cfg = Config::default();
        cfg.prefs.auto_update = false;
        save_config(&paths, &cfg).unwrap();
        let marker = paths.updates_disabled_file();
        assert!(!marker.exists());
        assert!(!load_config(&paths).prefs.auto_update);
        assert!(
            marker.is_file(),
            "load_config debe materializar el opt-out del config.json en el marcador"
        );

        // An older writer that drops auto_update from config.json cannot
        // re-enable unattended updates because the sidecar remains.
        let legacy = r#"{"prefs":{"language":"system"}}"#;
        std::fs::write(paths.config_file(), legacy).unwrap();
        assert!(!load_config(&paths).prefs.auto_update);
        assert!(marker.is_file());
    }

    #[test]
    fn updates_opt_out_marker_survives_old_client_config_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("config"), dir.path().join("cache"));
        let mut cfg = Config::default();
        cfg.prefs.auto_update = true;
        save_config(&paths, &cfg).unwrap();
        set_updates_opt_out_marker(&paths, true).unwrap();
        assert!(updates_disabled_by_marker(&paths));
        assert!(!load_config(&paths).prefs.auto_update);

        // Simulate an older client: it rewrites config.json with its typed
        // schema (no auto_update field), but leaves the sidecar marker alone.
        let legacy = r#"{
  "prefs": {
    "language": "system"
  }
}"#;
        std::fs::write(paths.config_file(), legacy).unwrap();
        assert!(
            !std::fs::read_to_string(paths.config_file())
                .unwrap()
                .contains("auto_update")
        );
        assert!(
            !load_config(&paths).prefs.auto_update,
            "el marcador debe conservar el opt-out tras un cliente viejo"
        );

        // Enabling again removes the marker and honors config.json.
        save_config(&paths, &cfg).unwrap();
        set_updates_opt_out_marker(&paths, false).unwrap();
        assert!(!updates_disabled_by_marker(&paths));
        assert!(load_config(&paths).prefs.auto_update);
    }

    #[test]
    fn legacy_config_without_island_loads_default_island() {
        use crate::island::{ISLAND_MAX_CANVAS, ISLAND_MIN_CANVAS, IslandRect};

        let legacy: Config =
            serde_json::from_str(r#"{"prefs":{"volume":42},"country_code":"AR"}"#).unwrap();
        assert_eq!(legacy.prefs.island, Prefs::default().island);

        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_file(),
            r#"{"prefs":{"volume":42,"language":"es"},"country_code":"AR"}"#,
        )
        .unwrap();
        let loaded = load_config(&paths);
        assert_eq!(loaded.prefs.island, Prefs::default().island);
        assert_eq!(loaded.prefs.volume, 42);

        // Values stored outside the supported ranges are sanitized on load.
        let mut dirty = Config::default();
        dirty.prefs.island.enabled = true;
        dirty.prefs.island.canvas = [1.0, 99999.0];
        dirty.prefs.island.elements.title.font_size = 999.0;
        dirty.prefs.island.elements.title.rect = IslandRect::new(9000.0, 9000.0, 100.0, 40.0);
        dirty.prefs.island.elements.lyrics.max_lines = 99;
        std::fs::write(paths.config_file(), serde_json::to_vec(&dirty).unwrap()).unwrap();

        let loaded = load_config(&paths);
        let island = loaded.prefs.island;
        assert!(island.enabled);
        assert_eq!(island.canvas, [ISLAND_MIN_CANVAS[0], ISLAND_MAX_CANVAS[1]]);
        assert_eq!(island.elements.title.font_size, 72.0);
        assert_eq!(island.elements.lyrics.max_lines, 3);
        let rect = island.elements.title.rect;
        assert!(rect.x >= 0.0 && rect.x + rect.w <= island.canvas[0]);
        assert!(rect.y >= 0.0 && rect.y + rect.h <= island.canvas[1]);
    }

    #[test]
    fn legacy_config_without_recent_tracks_loads_default_empty() {
        let legacy: Config =
            serde_json::from_str(r#"{"prefs":{"volume":42},"country_code":"AR"}"#).unwrap();
        assert!(legacy.prefs.recent_tracks.is_empty());
        assert_eq!(legacy.prefs.recent_tracks, Prefs::default().recent_tracks);

        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_file(),
            r#"{"prefs":{"volume":42,"language":"es"},"country_code":"AR"}"#,
        )
        .unwrap();
        let loaded = load_config(&paths);
        assert!(loaded.prefs.recent_tracks.is_empty());
        assert_eq!(loaded.prefs.volume, 42);
    }

    #[test]
    fn recent_tracks_sanitize_dedupes_and_caps() {
        // Invalid entries (id 0, blank title) are dropped; duplicate ids keep
        // the first (most recent) occurrence and playlist_item_id is normalized
        // to None.
        let mut cuarta = recent_track(4, "cuarta");
        cuarta.playlist_item_id = Some("pl-4".to_owned());
        let mut tracks = vec![
            recent_track(0, "sin id"),
            recent_track(1, "   "),
            recent_track(2, ""),
            recent_track(3, "primera"),
            cuarta,
            recent_track(3, "repetida"),
        ];
        sanitize_recent_tracks(&mut tracks);
        assert_eq!(
            tracks,
            vec![recent_track(3, "primera"), recent_track(4, "cuarta")]
        );

        // 25 entries (one duplicate) are truncated to RECENT_TRACKS_MAX = 20.
        let mut many: Vec<QueueTrack> = (1..=25)
            .map(|id| recent_track(id, &format!("pista {id}")))
            .collect();
        many.insert(0, recent_track(25, "duplicada"));
        sanitize_recent_tracks(&mut many);
        assert_eq!(RECENT_TRACKS_MAX, 20);
        assert_eq!(many.len(), RECENT_TRACKS_MAX);
        assert_eq!(many[0], recent_track(25, "duplicada"));
        assert_eq!(many[1], recent_track(1, "pista 1"));
        assert_eq!(many[19], recent_track(19, "pista 19"));

        // load_config applies the same sanitization to persisted data.
        let dir = tempfile::tempdir().unwrap();
        let paths = temp_paths(&dir);
        let mut dirty = Config::default();
        let mut persisted_cinco = recent_track(5, "cinco");
        persisted_cinco.playlist_item_id = Some("pl-5".to_owned());
        dirty.prefs.recent_tracks = vec![
            recent_track(0, "sin id"),
            recent_track(7, "   "),
            persisted_cinco,
            recent_track(5, "repetida"),
        ];
        save_config(&paths, &dirty).unwrap();
        let raw = std::fs::read_to_string(paths.config_file()).unwrap();
        assert!(
            raw.contains("pl-5"),
            "fixture must persist a non-normalized playlist_item_id"
        );
        let loaded = load_config(&paths);
        let expected = recent_track(5, "cinco");
        assert_eq!(expected.playlist_item_id, None);
        assert_eq!(loaded.prefs.recent_tracks, vec![expected]);
    }
}
