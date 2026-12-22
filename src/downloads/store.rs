//! Persistent downloads index, Windows-safe path generation and audio tags.
//!
//! Pure storage layer consumed by the download worker (Task 19): every entry
//! records the root folder it was downloaded into and resolves against that
//! root, never against the current `prefs.download_dir`.
//!
//! # Task 19 worker contract
//!
//! 1. Acquire [`DownloadsLock::try_acquire`] for `paths.downloads_file()`
//!    **before** startup load/prune/cleanup and before accepting jobs, and hold
//!    the guard for the worker's whole lifetime. On [`DownloadsLockError::Busy`]
//!    (another worker owns this profile) or an I/O failure the worker must not
//!    load, prune, clean, save or start jobs: surface a user-facing
//!    error/read-only state instead. The ownership lock is
//!    `<downloads.json>.worker.lock` and is the single-writer boundary that
//!    prevents lost snapshots and cross-instance quarantine/save races.
//! 2. Load the index with [`DownloadIndex::load`]: `Ok(index)` proceeds;
//!    `Err(DownloadLoadError::Busy)` / `Err(DownloadLoadError::Io(_))` /
//!    `Err(DownloadLoadError::Quarantine)` must be surfaced/retried **without**
//!    saving an empty default, pruning or overwriting the on-disk file. Only
//!    bytes successfully read and confirmed invalid are quarantined to
//!    `.corrupt`; `Ok(empty)` is returned only after the quarantine rename
//!    succeeded (a failed quarantine returns `Err(Quarantine)` and preserves
//!    the corrupt bytes for recovery).
//! 3. Reconcile with [`DownloadIndex::prune_missing`] (entries whose metadata
//!    lookup fails for reasons other than `NotFound` are retained, so a
//!    temporarily unavailable root never loses history).
//! 4. After acquiring/holding the ownership lock and before accepting jobs,
//!    call [`DownloadsLock::cleanup_orphan_parts`]. Cleanup is journal-driven:
//!    it only removes staging files recorded in the profile reservation
//!    journal ([`parts_journal_path`]) whose file identity still matches the
//!    reservation proof. Unregistered files, old `.flac.part`/`.m4a.part`
//!    files, `.part` paths derived from index entries and replaced/unprovable
//!    files are never scanned or deleted.
//! 5. Reserve each job's staging/final paths with
//!    [`DownloadsLock::reserve_target_path`] (never [`unique_target_path`],
//!    which is not exclusive). The reservation atomically creates the `.part`
//!    file, rechecks the final destination after acquiring it, records
//!    ownership proof (token + file identity) in the journal before returning,
//!    and removes the part again if any step fails. Write/tag the returned
//!    `.part`, verify it, then rename it onto `target`; cancel removes only
//!    `part`. Stale journal entries for completed/cancelled parts are
//!    forgotten by the next cleanup without touching the final file.
//! 6. Persist every index mutation with `index.save(&paths.downloads_file())`.
//!    A short-lived operation lock (`<downloads.json>.lock`) serializes each
//!    load/quarantine, each unique-temp+rename save, and each journal update;
//!    lock order is always ownership lock first (long-lived), operation lock
//!    second (short-lived). Load/save operation locks are nonblocking:
//!    contention returns `Busy`, never an empty default or an overwrite.
//! 7. When the worker replaces a reserved `.part` in place after tagging
//!    (`write_tags` swaps in a temporary copy, changing the file identity), it
//!    must call [`DownloadsLock::refresh_reserved_part`] so the journal records
//!    the replacement file identity before publication. Cleanup's identity proof
//!    is unchanged: only paths already carrying a consistent reservation can be
//!    refreshed; foreign/unreserved files cannot. Combined with publication
//!    ordering (Task 19 fix round 1), the worker saves the index entry pointing
//!    at the final target **before** renaming the journal-owned `.part` onto it:
//!    a crash before the rename leaves a journal-proven part plus an indexed
//!    entry whose target is missing, so startup cleanup removes the part and
//!    `prune_missing` drops the entry; a crash after the rename leaves the
//!    indexed target in place and cleanup only forgets the stale journal entry.
#![allow(dead_code)] // Consumed by the download worker and UI (Task 19).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata, OpenOptions, TryLockError};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use anyhow::Context as _;
use lofty::config::WriteOptions;
use lofty::file::TaggedFileExt;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{ItemKey, Tag, TagExt, TagType};
use serde::{Deserialize, Serialize};

use crate::api::models::{StreamCodec, Track};

/// One downloaded track. `root` is the downloads folder chosen when the track
/// was downloaded; `rel_path` is relative to that root.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DownloadEntry {
    pub track_id: u64,
    pub root: PathBuf,
    pub rel_path: PathBuf,
    pub title: String,
    pub artists: String,
    pub album: String,
    pub album_id: Option<u64>,
    pub cover: Option<String>,
    pub duration: u32,
    pub codec: StreamCodec,
    pub bit_depth: Option<i32>,
    pub sample_rate: Option<i32>,
    pub bytes: u64,
    pub downloaded_at: String,
}

impl DownloadEntry {
    /// Absolute location of the downloaded file under the entry's own root.
    pub fn absolute_path(&self) -> PathBuf {
        self.root.join(&self.rel_path)
    }
}

/// The downloads index persisted as `downloads.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadIndex {
    pub entries: BTreeMap<u64, DownloadEntry>,
}

/// Maximum characters kept in one sanitised path component.
pub const MAX_COMPONENT_CHARS: usize = 80;

/// Maximum collision suffix attempts tried by [`unique_target_path`] and
/// [`DownloadsLock::reserve_target_path`] before giving up.
pub const MAX_COLLISION_ATTEMPTS: u64 = 10_000;

/// Failure while opening or acquiring a downloads lock.
#[derive(Debug)]
pub enum DownloadsLockError {
    /// Another instance or operation currently holds the lock.
    Busy,
    /// The lock file could not be created, opened or locked by the OS.
    Io(std::io::Error),
}

impl std::fmt::Display for DownloadsLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => {
                f.write_str("bloqueo de descargas ocupado por otra instancia u operación")
            }
            Self::Io(err) => write!(f, "no se pudo usar el bloqueo de descargas: {err}"),
        }
    }
}

impl std::error::Error for DownloadsLockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Busy => None,
        }
    }
}

/// Failure while loading the downloads index. Distinguishes contention, read
/// errors and failed quarantine from a corrupt index that was successfully
/// moved aside, so callers never replace an index they did not preserve.
#[derive(Debug)]
pub enum DownloadLoadError {
    /// Another operation holds the short-lived index lock; retry later.
    Busy,
    /// The index or its operation lock could not be opened or read. Nothing on
    /// disk is modified and callers must not save an empty default.
    Io(std::io::Error),
    /// Invalid index bytes were read, but moving the corrupt file aside failed.
    /// The corrupt file is preserved untouched and callers must not save over
    /// it.
    Quarantine,
}

impl std::fmt::Display for DownloadLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => f.write_str("índice de descargas ocupado por otra operación"),
            Self::Io(err) => write!(f, "no se pudo leer el índice de descargas: {err}"),
            Self::Quarantine => f.write_str(
                "no se pudo cuarentenar el índice de descargas corrupto; se conserva intacto",
            ),
        }
    }
}

impl std::error::Error for DownloadLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Busy | Self::Quarantine => None,
        }
    }
}

impl From<DownloadsLockError> for DownloadLoadError {
    fn from(err: DownloadsLockError) -> Self {
        match err {
            DownloadsLockError::Busy => Self::Busy,
            DownloadsLockError::Io(err) => Self::Io(err),
        }
    }
}

impl DownloadIndex {
    /// Loads the index from `path`. A missing file yields an empty index.
    ///
    /// The short-lived operation lock (`<index>.lock`) is held across read,
    /// validation and quarantine so a quarantine decision can never apply to a
    /// file another writer replaced concurrently:
    /// - missing index or missing parent folder (`NotFound`) => `Ok(empty)`
    ///   (a missing parent folder is not created);
    /// - lock contended => `Err(Busy)`, nothing read, quarantined or defaulted;
    /// - lock/read I/O failure => `Err(Io)`, the existing file is never moved
    ///   or replaced by an empty default;
    /// - bytes read but invalid JSON/schema => sanitized warning + quarantine
    ///   via `config::quarantine(path)`: `Ok(empty)` only when the corrupt file
    ///   was successfully moved aside, otherwise `Err(Quarantine)` with the
    ///   corrupt bytes preserved at `path`.
    pub fn load(path: &Path) -> Result<Self, DownloadLoadError> {
        Self::load_with(path, |p| std::fs::read(p))
    }

    fn load_with(
        path: &Path,
        read: impl FnOnce(&Path) -> std::io::Result<Vec<u8>>,
    ) -> Result<Self, DownloadLoadError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            match std::fs::metadata(parent) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    return Err(DownloadLoadError::Io(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!(
                            "la carpeta del índice no es un directorio: {}",
                            parent.display()
                        ),
                    )));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Self::default());
                }
                Err(err) => return Err(DownloadLoadError::Io(err)),
            }
        }
        let _lock = IndexOpLock::try_acquire(path).map_err(DownloadLoadError::from)?;
        let bytes = match read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(err) => {
                tracing::warn!(
                    reason = ?err.kind(),
                    "no se pudo leer downloads.json; se conserva el índice existente"
                );
                return Err(DownloadLoadError::Io(err));
            }
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(index) => Ok(index),
            Err(err) => {
                tracing::warn!(
                    reason = %format!(
                        "downloads.json inválido (clase {:?}, línea {}, columna {})",
                        err.classify(),
                        err.line(),
                        err.column()
                    ),
                    "índice de descargas corrupto; se cuarentena"
                );
                match crate::config::quarantine(path) {
                    Some(_) => Ok(Self::default()),
                    None => {
                        tracing::warn!(
                            "no se pudo cuarentenar downloads.json corrupto; se conserva intacto"
                        );
                        Err(DownloadLoadError::Quarantine)
                    }
                }
            }
        }
    }

    /// Writes the index as pretty JSON through a per-write unique temp file
    /// (write + fsync + atomic rename) under the short-lived operation lock.
    /// Contention returns `Busy` without touching the installed index.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let mut bytes = serde_json::to_vec_pretty(self)
            .context("no se pudo serializar el índice de descargas")?;
        bytes.push(b'\n');
        let _lock = IndexOpLock::try_acquire(path).map_err(anyhow::Error::new)?;
        publish_bytes_atomic(path, &bytes, "save")
    }

    pub fn get(&self, track_id: u64) -> Option<&DownloadEntry> {
        self.entries.get(&track_id)
    }

    pub fn insert(&mut self, entry: DownloadEntry) {
        self.entries.insert(entry.track_id, entry);
    }

    pub fn remove(&mut self, track_id: u64) -> Option<DownloadEntry> {
        self.entries.remove(&track_id)
    }

    /// Removes entries whose `absolute_path()` no longer exists as a file and
    /// returns the removed track ids in ascending order.
    ///
    /// Only confirmed absence (`NotFound`) or a confirmed non-file target
    /// (directory/other) removes an entry. Other metadata errors
    /// (`PermissionDenied`, unavailable/not-ready roots, transient I/O) mean
    /// availability is unknown and the entry is retained, so reconciliation
    /// never discards history for a temporarily unplugged drive/folder.
    /// Callers must not save a prune result while entries are under a lock or
    /// unavailable-root assumption they consider provisional (Task 19 holds
    /// the ownership lock and saves only after this call).
    pub fn prune_missing(&mut self) -> Vec<u64> {
        self.prune_missing_with(|path| std::fs::metadata(path))
    }

    fn prune_missing_with(
        &mut self,
        metadata: impl Fn(&Path) -> std::io::Result<Metadata>,
    ) -> Vec<u64> {
        let mut removed = Vec::new();
        self.entries.retain(|track_id, entry| {
            match classify_prune_result(metadata(&entry.absolute_path())) {
                PruneDecision::Keep => true,
                PruneDecision::Remove => {
                    removed.push(*track_id);
                    false
                }
            }
        });
        removed.sort_unstable();
        removed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PruneDecision {
    Keep,
    Remove,
}

/// Classifies one metadata lookup of an entry's absolute path:
/// - regular file (symlinks followed by `metadata`) => keep;
/// - confirmed non-file (directory/other) => remove;
/// - confirmed absent (`NotFound`) => remove;
/// - any other error (permission denied, drive not ready, transient I/O) =>
///   availability unknown => keep.
fn classify_prune_result(result: std::io::Result<Metadata>) -> PruneDecision {
    match result {
        Ok(meta) if meta.is_file() => PruneDecision::Keep,
        Ok(_) => PruneDecision::Remove,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => PruneDecision::Remove,
        Err(_) => PruneDecision::Keep,
    }
}

/// `<index_path>.lock`: short-lived operation lock serializing index
/// read/quarantine recovery, save commits and reservation-journal updates.
pub fn operation_lock_path(index_path: &Path) -> PathBuf {
    sibling_with_suffix(index_path, ".lock")
}

/// `<index_path>.worker.lock`: long-lived ownership lock for the profile's
/// single download worker ([`DownloadsLock`]).
pub fn worker_lock_path(index_path: &Path) -> PathBuf {
    sibling_with_suffix(index_path, ".worker.lock")
}

/// `<index_path>.parts.json`: Tidal-owned reservation journal recording every
/// staging `.part` created by [`DownloadsLock::reserve_target_path`] together
/// with its ownership proof. Cleanup deletes only files provably recorded here.
pub fn parts_journal_path(index_path: &Path) -> PathBuf {
    sibling_with_suffix(index_path, ".parts.json")
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn ensure_parent_dir(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Opens `lock_path` (creating parents/file as needed) and takes an exclusive
/// nonblocking OS file lock; `Busy` when another handle owns it.
fn open_and_try_lock(lock_path: &Path) -> Result<File, DownloadsLockError> {
    ensure_parent_dir(lock_path).map_err(DownloadsLockError::Io)?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(lock_path)
        .map_err(DownloadsLockError::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(DownloadsLockError::Busy),
        Err(TryLockError::Error(err)) => Err(DownloadsLockError::Io(err)),
    }
}

/// Opens `lock_path` and takes an exclusive OS file lock, waiting until it is
/// available. Used only for short reservation-journal updates/cleanup while
/// the caller already holds the ownership lock; load/save remain nonblocking.
fn open_and_lock_blocking(lock_path: &Path) -> Result<File, DownloadsLockError> {
    ensure_parent_dir(lock_path).map_err(DownloadsLockError::Io)?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(lock_path)
        .map_err(DownloadsLockError::Io)?;
    file.lock().map_err(DownloadsLockError::Io)?;
    Ok(file)
}

/// Ownership record for one staging `.part` reserved by
/// [`DownloadsLock::reserve_target_path`]. `identity` is the OS file identity
/// of the file object created at reservation time and is the proof cleanup
/// requires before deleting anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PartReservation {
    token: String,
    track_id: u64,
    target: PathBuf,
    part: PathBuf,
    identity: u64,
}

/// Tidal-owned reservation journal: the only authority
/// [`DownloadsLock::cleanup_orphan_parts`] uses to delete abandoned staging
/// files.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct ReservationJournal {
    reservations: BTreeMap<String, PartReservation>,
}

/// Exclusive profile-wide ownership of the downloads store for one worker's
/// lifetime.
///
/// The lock file is [`worker_lock_path`] (`<downloads.json>.worker.lock`).
/// Acquire it **before** loading/pruning/cleaning/saving and hold it while the
/// worker accepts jobs (Task 19). A second worker/instance gets
/// [`DownloadsLockError::Busy`] and must not reconcile or write this profile's
/// index. Lock order: this ownership lock first (long-lived), then the
/// short-lived operation lock acquired internally by load/save/reserve/cleanup.
pub struct DownloadsLock {
    file: File,
    index_path: PathBuf,
}

impl DownloadsLock {
    /// Nonblocking ownership acquisition; `Busy` when another worker owns this
    /// profile.
    pub fn try_acquire(index_path: &Path) -> Result<Self, DownloadsLockError> {
        let file = open_and_try_lock(&worker_lock_path(index_path))?;
        Ok(Self {
            file,
            index_path: index_path.to_path_buf(),
        })
    }

    /// Exclusively reserves a final destination and its `.part` staging path
    /// for one download job, recording durable ownership in the profile
    /// journal before returning.
    ///
    /// Candidates follow the same suffix sequence as [`unique_target_path`]:
    /// `root.join(rel)`, then ` (<track_id>)`, ` (<track_id>-2)`, ...
    /// (bounded by [`MAX_COLLISION_ATTEMPTS`]). A candidate is accepted only
    /// after:
    /// 1. the final destination is confirmed absent (`metadata` `NotFound`;
    ///    other inspection errors abort the reservation);
    /// 2. its `.part` path is created exclusively with `create_new` (parent
    ///    folders created; an existing `.part` blocks the slot);
    /// 3. the final destination is **rechecked after acquiring** the staging
    ///    file. If another job published to it in between (vacating its own
    ///    staging name), this job's own `.part` is removed and the next suffix
    ///    is tried; inspection errors remove the part and abort;
    /// 4. the file identity is read from the open handle and a journal entry
    ///    `{token, track_id, target, part, identity}` is persisted atomically
    ///    under the operation lock. If recording fails, the part is removed
    ///    and the error returned.
    ///
    /// On success the returned empty `part` file exists and belongs to the
    /// caller until renamed onto `target`; cancel removes only `part`.
    /// Invalid relative paths, exhausted suffixes and I/O errors return `Err`;
    /// an occupied candidate is never returned.
    pub fn reserve_target_path(
        &self,
        root: &Path,
        rel: &Path,
        track_id: u64,
    ) -> anyhow::Result<(PathBuf, PathBuf)> {
        self.reserve_target_path_with(
            root,
            rel,
            track_id,
            MAX_COLLISION_ATTEMPTS,
            create_reserved_part,
        )
    }

    /// Test seam: bounded attempts + injectable exclusive part creation.
    fn reserve_target_path_with(
        &self,
        root: &Path,
        rel: &Path,
        track_id: u64,
        max_attempts: u64,
        create_new: impl FnMut(&Path) -> std::io::Result<File>,
    ) -> anyhow::Result<(PathBuf, PathBuf)> {
        self.reserve_target_path_hooked(
            root,
            rel,
            track_id,
            max_attempts,
            create_new,
            |path| std::fs::metadata(path),
            |_, _| {},
        )
    }

    /// Test seam with injectable metadata inspection and a post-acquire hook
    /// (used to simulate another job publishing to `target` between the
    /// initial check and the post-acquire recheck).
    fn reserve_target_path_hooked(
        &self,
        root: &Path,
        rel: &Path,
        track_id: u64,
        max_attempts: u64,
        mut create_new: impl FnMut(&Path) -> std::io::Result<File>,
        mut inspect: impl FnMut(&Path) -> std::io::Result<Metadata>,
        mut after_acquire: impl FnMut(&Path, &Path),
    ) -> anyhow::Result<(PathBuf, PathBuf)> {
        let base = root.join(rel);
        if rel.file_name().is_none() || rel.file_stem().is_none() {
            anyhow::bail!(
                "nombre de archivo inválido para reservar descarga: {}",
                rel.display()
            );
        }
        let max_attempts = max_attempts.max(1);
        for slot in 1..=max_attempts {
            let target = if slot == 1 {
                base.clone()
            } else {
                with_name_suffix(root, rel, &collision_suffix(track_id, slot - 1))
            };
            // Initial check: only confirmed absence lets us try this slot.
            match inspect(&target) {
                Ok(_) => continue,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(anyhow::Error::new(err)
                        .context(format!("no se pudo comprobar {}", target.display())));
                }
            }
            let part = part_path(&target);
            // Exclusive reservation of the staging pathname.
            let file = match create_new(&part) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(anyhow::Error::new(err)
                        .context(format!("no se pudo reservar {}", part.display())));
                }
            };
            let Some(identity) = file_identity_of(&file) else {
                drop(file);
                let _ = std::fs::remove_file(&part);
                anyhow::bail!("no se pudo obtener la identidad de {}", part.display());
            };
            drop(file);
            after_acquire(&target, &part);
            // Recheck after acquisition: another job may have published its
            // file to `target` between the initial check and our `create_new`
            // (its staging pathname vanished with the rename, so our
            // `create_new` succeeded on the same base candidate). Never return
            // an occupied destination: release our own part and try the next
            // suffix, or propagate inspection errors after releasing it.
            match inspect(&target) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    if let Err(remove_err) = std::fs::remove_file(&part) {
                        return Err(anyhow::Error::new(remove_err).context(format!(
                            "el destino {} se ocupó durante la reserva y no se pudo liberar {}",
                            target.display(),
                            part.display()
                        )));
                    }
                    continue;
                }
                Err(err) => {
                    let _ = std::fs::remove_file(&part);
                    return Err(anyhow::Error::new(err)
                        .context(format!("no se pudo comprobar {}", target.display())));
                }
            }
            // Record durable ownership proof (journal token + file identity)
            // before handing the staging file to the caller. If recording
            // fails, release the part and return the error.
            let reservation = PartReservation {
                token: next_reservation_token(),
                track_id,
                target: target.clone(),
                part: part.clone(),
                identity,
            };
            if let Err(err) = self.record_reservation(&reservation) {
                let _ = std::fs::remove_file(&part);
                return Err(err.context(format!(
                    "no se pudo registrar la reserva de {}",
                    part.display()
                )));
            }
            return Ok((target, part));
        }
        anyhow::bail!(
            "no se encontró un destino libre para {} tras {} intentos",
            base.display(),
            max_attempts
        )
    }

    fn record_reservation(&self, reservation: &PartReservation) -> anyhow::Result<()> {
        let journal_path = parts_journal_path(&self.index_path);
        let _lock = IndexOpLock::acquire_blocking(&self.index_path)
            .map_err(anyhow::Error::new)
            .context("no se pudo bloquear el journal de reservas")?;
        let mut journal = read_journal_for_update(&journal_path)?;
        journal
            .reservations
            .insert(reservation.token.clone(), reservation.clone());
        write_journal_locked(&journal_path, &journal)
    }

    /// Re-records the ownership proof for a staging `.part` that the owning
    /// worker replaced in place (for example after `write_tags` swaps in a
    /// tagged temporary copy), so crash recovery can still prove ownership.
    ///
    /// Under the operation lock, every consistent reservation whose `part`
    /// equals `part` is updated to the current OS file identity of `part` and
    /// the journal is published atomically. The identity check in
    /// [`DownloadsLock::cleanup_orphan_parts`] is not weakened: only paths that
    /// already have a consistent journal reservation can be refreshed, the
    /// current path must exist as a regular file with a readable OS identity,
    /// and unreserved/foreign/missing/non-file paths are refused without
    /// modifying the journal. A missing journal yields `Err` (nothing to prove).
    pub fn refresh_reserved_part(&self, part: &Path) -> anyhow::Result<()> {
        let journal_path = parts_journal_path(&self.index_path);
        let _lock = IndexOpLock::acquire_blocking(&self.index_path)
            .map_err(anyhow::Error::new)
            .context("no se pudo bloquear el journal de reservas")?;
        let mut journal = read_journal_for_update(&journal_path)?;
        if journal.reservations.is_empty() {
            anyhow::bail!(
                "no hay una reserva registrada para la parte {}",
                part.display()
            );
        }
        let metadata = std::fs::metadata(part)
            .with_context(|| format!("no se pudo comprobar la parte {}", part.display()))?;
        if !metadata.is_file() {
            anyhow::bail!(
                "la parte reservada no es un archivo regular: {}",
                part.display()
            );
        }
        let identity = match file_identity_at(part)? {
            Some(identity) => identity,
            None => anyhow::bail!("la parte reservada ya no existe: {}", part.display()),
        };
        let mut matched = 0usize;
        for (token, reservation) in journal.reservations.iter_mut() {
            if reservation_entry_is_consistent(token, reservation) && reservation.part == part {
                reservation.identity = identity;
                matched += 1;
            }
        }
        if matched == 0 {
            anyhow::bail!(
                "no hay una reserva consistente registrada para la parte {}",
                part.display()
            );
        }
        write_journal_locked(&journal_path, &journal)
    }

    /// Removes abandoned staging `.part` files that this downloads store can
    /// prove it created and owns through the reservation journal
    /// ([`parts_journal_path`]).
    ///
    /// Only files matching a journal reservation whose current OS file
    /// identity still equals the recorded identity are deleted; the entry is
    /// then dropped. Entries whose part is confirmed missing (completed rename
    /// or cancel) are forgotten without touching the final target. Replaced or
    /// unprovable files, inconsistent/tampered entries and entries whose
    /// metadata/identity cannot be read are retained untouched. Corrupt
    /// journal files are quarantined best-effort and never cause deletions;
    /// unregistered files (including old `.flac.part`/`.m4a.part` files and
    /// `.part` paths derived from index entries) are never scanned or removed.
    ///
    /// Call only while holding this ownership guard, before accepting jobs.
    /// Returns the removed paths sorted and deduplicated.
    pub fn cleanup_orphan_parts(&self) -> Vec<PathBuf> {
        let journal_path = parts_journal_path(&self.index_path);
        let Ok(_lock) = IndexOpLock::acquire_blocking(&self.index_path) else {
            return Vec::new();
        };
        let mut journal = read_journal_for_cleanup(&journal_path);
        let original_len = journal.reservations.len();
        let mut removed = Vec::new();
        let mut drop_tokens = Vec::new();
        for (token, reservation) in &journal.reservations {
            if !reservation_entry_is_consistent(token, reservation) {
                continue; // tampered/inconsistent entry: never delete
            }
            match std::fs::metadata(&reservation.part) {
                Ok(meta) if meta.is_file() => {
                    let identity = match file_identity_at(&reservation.part) {
                        Ok(Some(identity)) => identity,
                        Ok(None) => {
                            // Raced away: completed/cancelled, forget entry.
                            drop_tokens.push(token.clone());
                            continue;
                        }
                        Err(_) => continue, // cannot prove now: retain
                    };
                    if identity != reservation.identity {
                        // Replaced by another file: retain it and the entry.
                        continue;
                    }
                    match std::fs::remove_file(&reservation.part) {
                        Ok(()) => {
                            removed.push(reservation.part.clone());
                            drop_tokens.push(token.clone());
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            drop_tokens.push(token.clone());
                        }
                        Err(_) => {} // could not remove: retain entry
                    }
                }
                Ok(_) => {} // directory/other at the part path: not ours
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    // Completed (part renamed onto target) or cancelled.
                    drop_tokens.push(token.clone());
                }
                Err(_) => {} // metadata unavailable: retain entry
            }
        }
        for token in drop_tokens {
            journal.reservations.remove(&token);
        }
        removed.sort();
        removed.dedup();
        if journal.reservations.len() != original_len {
            if journal.reservations.is_empty() {
                let _ = std::fs::remove_file(&journal_path);
            } else {
                let _ = write_journal_locked(&journal_path, &journal);
            }
        }
        removed
    }
}

impl Drop for DownloadsLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Short-lived exclusive lock serializing one index read/quarantine, save, or
/// reservation-journal update.
struct IndexOpLock {
    file: File,
}

impl IndexOpLock {
    fn try_acquire(index_path: &Path) -> Result<Self, DownloadsLockError> {
        let file = open_and_try_lock(&operation_lock_path(index_path))?;
        Ok(Self { file })
    }

    fn acquire_blocking(index_path: &Path) -> Result<Self, DownloadsLockError> {
        let file = open_and_lock_blocking(&operation_lock_path(index_path))?;
        Ok(Self { file })
    }
}

impl Drop for IndexOpLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Identity of the open file object behind `file`, used as ownership proof for
/// staging `.part` reservations.
///
/// On Windows this is the volume serial number + NTFS file index from
/// `GetFileInformationByHandle` (stable across writes and unaffected by
/// delete/recreate name tunneling). On Unix it is device + inode. `None` means
/// the platform/OS call could not provide an identity; callers must then treat
/// ownership as unproven and refuse to delete or reserve.
#[cfg(windows)]
fn file_identity_of(file: &File) -> Option<u64> {
    win_file_id::identity_of(file)
}

#[cfg(windows)]
mod win_file_id {
    use std::ffi::c_void;
    use std::fs::File;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(file: *mut c_void, info: *mut ByHandleFileInformation)
        -> i32;
    }

    pub(super) fn identity_of(file: &File) -> Option<u64> {
        let mut info = ByHandleFileInformation::default();
        // SAFETY: `file` owns a valid open handle for the duration of the call
        // and `info` is a valid writable BY_HANDLE_FILE_INFORMATION buffer.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        if ok == 0 {
            return None;
        }
        let file_index = (u64::from(info.file_index_high) << 32) | u64::from(info.file_index_low);
        Some(file_index ^ u64::from(info.volume_serial_number).rotate_left(32))
    }
}

#[cfg(unix)]
fn file_identity_of(file: &File) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().ok()?;
    Some(meta.ino().wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ meta.dev().rotate_left(17))
}

#[cfg(not(any(windows, unix)))]
fn file_identity_of(_file: &File) -> Option<u64> {
    None
}

/// Opens the file at `path` and returns its OS identity, `Ok(None)` when it is
/// confirmed missing (`NotFound`), or the open error.
fn file_identity_at(path: &Path) -> std::io::Result<Option<u64>> {
    match File::open(path) {
        Ok(file) => Ok(file_identity_of(&file)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn next_reservation_token() -> String {
    let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}-{seq}-{nanos}", std::process::id())
}

fn reservation_entry_is_consistent(token: &str, reservation: &PartReservation) -> bool {
    !token.is_empty()
        && reservation.token == token
        && reservation.target.file_name().is_some()
        && reservation.part == part_path(&reservation.target)
}

/// Reads the journal while holding the operation lock for an update
/// (reservation append): a missing journal is empty, a corrupt journal is
/// quarantined first (failing the update if quarantine fails), and other read
/// errors abort instead of overwriting existing records.
fn read_journal_for_update(journal_path: &Path) -> anyhow::Result<ReservationJournal> {
    let bytes = match std::fs::read(journal_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ReservationJournal::default());
        }
        Err(err) => {
            return Err(anyhow::Error::new(err)
                .context(format!("no se pudo leer {}", journal_path.display())));
        }
    };
    match serde_json::from_slice::<ReservationJournal>(&bytes) {
        Ok(journal) => Ok(journal),
        Err(err) => {
            tracing::warn!(
                reason = %format!(
                    "journal de reservas inválido (clase {:?}, línea {}, columna {})",
                    err.classify(),
                    err.line(),
                    err.column()
                ),
                "journal de partes corrupto; se cuarentena"
            );
            match crate::config::quarantine(journal_path) {
                Some(_) => Ok(ReservationJournal::default()),
                None => anyhow::bail!(
                    "no se pudo cuarentenar el journal de reservas corrupto {}",
                    journal_path.display()
                ),
            }
        }
    }
}

/// Reads the journal for cleanup: any missing/corrupt/unreadable journal is
/// treated as empty (quarantining corrupt bytes best-effort), so cleanup can
/// never delete files without a valid ownership record.
fn read_journal_for_cleanup(journal_path: &Path) -> ReservationJournal {
    let bytes = match std::fs::read(journal_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return ReservationJournal::default();
        }
        Err(err) => {
            tracing::warn!(
                reason = ?err.kind(),
                "no se pudo leer el journal de partes; no se elimina nada"
            );
            return ReservationJournal::default();
        }
    };
    match serde_json::from_slice::<ReservationJournal>(&bytes) {
        Ok(journal) => journal,
        Err(err) => {
            tracing::warn!(
                reason = %format!(
                    "journal de reservas inválido (clase {:?}, línea {}, columna {})",
                    err.classify(),
                    err.line(),
                    err.column()
                ),
                "journal de partes corrupto; se cuarentena y no se elimina nada"
            );
            let _ = crate::config::quarantine(journal_path);
            ReservationJournal::default()
        }
    }
}

fn write_journal_locked(journal_path: &Path, journal: &ReservationJournal) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(journal)
        .context("no se pudo serializar el journal de reservas")?;
    bytes.push(b'\n');
    publish_bytes_atomic(journal_path, &bytes, "journal")
}

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Creates a fresh sibling temp file for `target` with a per-call unique name
/// (`create_new`, process id + monotonic sequence, retried on collision) in
/// the same directory. `preserve_extension` keeps the final extension (tag
/// copies) so extension-based format sniffing still works; otherwise `.tmp` is
/// appended (index/journal publication). Never uses a shared fixed temp name.
fn create_unique_temp_file(
    target: &Path,
    tag: &str,
    preserve_extension: bool,
) -> std::io::Result<(PathBuf, File)> {
    const MAX_TEMP_ATTEMPTS: usize = 256;
    let parent = target.parent().filter(|p| !p.as_os_str().is_empty());
    let file_name = target.file_name().unwrap_or_else(|| OsStr::new("temp"));
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let token = format!("{tag}-{}-{seq}", std::process::id());
        let mut name = OsString::new();
        if preserve_extension
            && let (Some(stem), Some(ext)) = (target.file_stem(), target.extension())
        {
            name.push(stem);
            name.push(".");
            name.push(&token);
            name.push(".");
            name.push(ext);
        } else {
            name.push(file_name);
            name.push(".");
            name.push(&token);
            name.push(".tmp");
        }
        let candidate = match parent {
            Some(parent) => parent.join(&name),
            None => PathBuf::from(&name),
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no se pudo crear un archivo temporal único",
    ))
}

/// Writes `bytes` to a per-write unique sibling temp, fsyncs it and atomically
/// renames it over `target`; removes only its own temp on failure.
fn publish_bytes_atomic(target: &Path, bytes: &[u8], tag: &str) -> anyhow::Result<()> {
    let (tmp, mut file) = create_unique_temp_file(target, tag, false)
        .with_context(|| format!("no se pudo crear un temporal para {}", target.display()))?;
    let write_result = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(
            anyhow::Error::new(err).context(format!("no se pudo escribir {}", tmp.display()))
        );
    }
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(
            anyhow::Error::new(err).context(format!("no se pudo publicar {}", target.display()))
        );
    }
    Ok(())
}

/// True for the Windows-forbidden `<>:"/\|?*` set and C0 control characters
/// (`< 0x20`). Unicode, emoji and other characters are kept untouched.
fn is_illegal_filename_char(c: char) -> bool {
    matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 0x20
}

fn trim_trailing_dots_spaces(text: &str) -> &str {
    text.trim_end_matches([' ', '.'])
}

/// Case-insensitive Windows reserved device check: `CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`-`COM9`, `LPT1`-`LPT9`, bare or followed by an extension. The stem
/// before the first dot is compared after trimming trailing spaces/dots, so
/// `CON.txt`, `con .log` and `COM1 ` are all reserved.
fn is_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    let upper = trim_trailing_dots_spaces(stem).to_ascii_uppercase();
    match upper.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        _ => {
            let bytes = upper.as_bytes();
            bytes.len() == 4
                && matches!(&bytes[..3], b"COM" | b"LPT")
                && matches!(bytes[3], b'1'..=b'9')
        }
    }
}

/// Makes `name` safe as a single Windows path component.
///
/// Replaces `<>:"/\|?*` and control characters (`< 0x20`) with `_`, trims
/// trailing dots/spaces, prefixes `_` to reserved Windows device names
/// (case-insensitive, bare or with extension), truncates to
/// [`MAX_COMPONENT_CHARS`] characters on a char boundary and falls back to `_`
/// when nothing remains. Unicode and emoji are preserved.
pub fn sanitize_component(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| if is_illegal_filename_char(c) { '_' } else { c })
        .collect();
    let mut cleaned = trim_trailing_dots_spaces(&replaced).to_owned();
    if is_reserved_device_name(&cleaned) {
        cleaned.insert(0, '_');
    }
    if cleaned.chars().count() > MAX_COMPONENT_CHARS {
        cleaned = cleaned.chars().take(MAX_COMPONENT_CHARS).collect();
        // Cutting on a char boundary can expose trailing spaces/dots or a
        // reserved stem once the tail is gone: re-clean so the truncated name
        // stays safe on Windows.
        let trimmed_len = trim_trailing_dots_spaces(&cleaned).len();
        if trimmed_len != cleaned.len() {
            cleaned.truncate(trimmed_len);
        }
        if is_reserved_device_name(&cleaned) {
            cleaned.insert(0, '_');
        }
    }
    if cleaned.is_empty() {
        "_".to_owned()
    } else {
        cleaned
    }
}

fn fallback_label(raw: &str, fallback: &str) -> String {
    if raw.trim().is_empty() {
        fallback.to_owned()
    } else {
        sanitize_component(raw)
    }
}

/// Relative download path for `track` in a single-disc layout.
pub fn track_rel_path(track: &Track, codec: StreamCodec) -> PathBuf {
    track_rel_path_with_disc(track, codec, false)
}

/// Relative download path for `track`:
/// `<artist>/<album>/<nn:02> - <title>.<ext>`, or
/// `<artist>/<album>/<disc>-<nn:02> - <title>.<ext>` when `multi_disc` is set.
pub fn track_rel_path_with_disc(track: &Track, codec: StreamCodec, multi_disc: bool) -> PathBuf {
    let artist = fallback_label(track.artist_name(), "Unknown Artist");
    let album = fallback_label(track.album_title(), "Unknown Album");
    let title = sanitize_component(&track.title);
    let track_number = track.track_number.unwrap_or(0);
    let file_name = if multi_disc {
        let disc = track.disc_number.unwrap_or(1);
        format!("{disc}-{track_number:02} - {title}.{}", codec.ext())
    } else {
        format!("{track_number:02} - {title}.{}", codec.ext())
    };
    PathBuf::from(artist).join(album).join(file_name)
}

/// Collision suffix used after the unsuffixed candidate:
/// `index == 1` -> `" (<track_id>)"`, `index >= 2` -> `" (<track_id>-<index>)"`.
fn collision_suffix(track_id: u64, index: u64) -> String {
    if index <= 1 {
        format!(" ({track_id})")
    } else {
        format!(" ({track_id}-{index})")
    }
}

/// `rel` with `suffix` inserted between its file stem and final extension.
fn with_name_suffix(root: &Path, rel: &Path, suffix: &str) -> PathBuf {
    let Some(file_name) = rel.file_name() else {
        return root.join(rel);
    };
    let stem = rel.file_stem().unwrap_or(file_name);
    let mut new_name = OsString::new();
    new_name.push(stem);
    new_name.push(suffix);
    if let Some(ext) = rel.extension() {
        new_name.push(".");
        new_name.push(ext);
    }
    match rel.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => root.join(parent).join(new_name),
        _ => root.join(new_name),
    }
}

/// Returns `root.join(rel)` or, when that path already exists, a sibling with
/// ` (<track_id>)`, ` (<track_id>-2)`, ` (<track_id>-3)`, ... inserted before
/// the extension.
///
/// Pure path helper for display/tests; it does **not** create, journal or
/// reserve anything and returns the last candidate when the bounded search is
/// exhausted. Concurrent downloads must use
/// [`DownloadsLock::reserve_target_path`] instead.
pub fn unique_target_path(
    root: &Path,
    rel: &Path,
    track_id: u64,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let base = root.join(rel);
    if rel.file_name().is_none() || !exists(&base) {
        return base;
    }
    let mut last = base;
    for attempt in 1..=MAX_COLLISION_ATTEMPTS {
        let suffix = collision_suffix(track_id, attempt);
        let candidate = with_name_suffix(root, rel, &suffix);
        if !exists(&candidate) {
            return candidate;
        }
        last = candidate;
    }
    // Bounded so a pathological `exists` closure cannot hang the worker.
    last
}

/// Staging path used while downloading: `target` with `.part` appended to its
/// file name.
pub fn part_path(target: &Path) -> PathBuf {
    let mut name: OsString = target.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

fn push_text_item(tag: &mut Tag, key: ItemKey, value: &str) {
    if !value.is_empty() {
        let _ = tag.insert_text(key, value.to_owned());
    }
}

/// First four ASCII digits of `release_date` (e.g. `2013-05-17` -> `2013`),
/// rejecting longer digit runs and non-date strings.
fn release_year(release_date: &str) -> Option<&str> {
    let date = release_date.trim();
    let bytes = date.as_bytes();
    if bytes.len() < 4 || !bytes[..4].iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if bytes.get(4).is_some_and(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(&date[..4])
}

/// Builds a Vorbis-comments tag from TIDAL track metadata and an optional JPEG
/// cover (embedded as `CoverFront`, `image/jpeg`).
pub fn build_tag(track: &Track, cover_jpeg: Option<&[u8]>) -> Tag {
    let mut tag = Tag::new(TagType::VorbisComments);
    push_text_item(&mut tag, ItemKey::TrackTitle, &track.title);
    let artists = track.artist_names();
    push_text_item(&mut tag, ItemKey::TrackArtist, &artists);
    push_text_item(&mut tag, ItemKey::AlbumTitle, track.album_title());
    push_text_item(&mut tag, ItemKey::AlbumArtist, track.artist_name());
    if let Some(track_number) = track.track_number {
        let _ = tag.insert_text(ItemKey::TrackNumber, track_number.to_string());
    }
    if let Some(disc_number) = track.disc_number {
        let _ = tag.insert_text(ItemKey::DiscNumber, disc_number.to_string());
    }
    if let Some(year) = track
        .album
        .as_ref()
        .and_then(|album| album.release_date.as_deref())
        .and_then(release_year)
    {
        let _ = tag.insert_text(ItemKey::Year, year.to_owned());
    }
    if let Some(bytes) = cover_jpeg.filter(|bytes| !bytes.is_empty()) {
        tag.push_picture(
            Picture::unchecked(bytes.to_vec())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .build(),
        );
    }
    tag
}

/// Writes track metadata (and optional cover) to the audio file at `path`.
///
/// Tag saving never modifies `path` in place: the original is copied to a
/// per-write unique temp sibling in the same directory (original extension
/// preserved for format sniffing; `.part` targets rely on content probing,
/// which is what [`Probe`] always uses), lofty rewrites the copy, and only
/// after the save succeeds is the copy renamed over `path`. Any failure
/// (copy, tag save, replace) removes the copy and leaves the original
/// byte-for-byte untouched.
///
/// Existing items not produced by [`build_tag`] are preserved; items produced
/// by it replace same-key entries and a supplied non-empty cover replaces any
/// existing `CoverFront` picture. Without a cover, an embedded front cover is
/// kept. Errors include context naming `path`.
pub fn write_tags(path: &Path, track: &Track, cover_jpeg: Option<&[u8]>) -> anyhow::Result<()> {
    write_tags_with(
        path,
        |copy| save_tags_into_file(copy, track, cover_jpeg),
        |tmp, dest| std::fs::rename(tmp, dest),
    )
}

/// Test seam for [`write_tags`]: copy `path` to a unique temp, run `save_tags`
/// on the copy, then `replace(copy, path)`; clean the copy on any failure.
fn write_tags_with(
    path: &Path,
    save_tags: impl FnOnce(&Path) -> anyhow::Result<()>,
    replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    let mut original =
        File::open(path).with_context(|| format!("no se pudo abrir {}", path.display()))?;
    let (temp, mut temp_file) = create_unique_temp_file(path, "tag", true)
        .with_context(|| format!("no se pudo crear un temporal para {}", path.display()))?;
    let copy_result = (|| -> std::io::Result<()> {
        std::io::copy(&mut original, &mut temp_file)?;
        temp_file.sync_all()
    })();
    drop(temp_file);
    drop(original);
    if let Err(err) = copy_result {
        let _ = std::fs::remove_file(&temp);
        return Err(
            anyhow::Error::new(err).context(format!("no se pudo copiar {}", path.display()))
        );
    }
    let result = (|| -> anyhow::Result<()> {
        save_tags(&temp).with_context(|| {
            format!("no se pudieron guardar las etiquetas en {}", path.display())
        })?;
        replace(&temp, path).with_context(|| format!("no se pudo publicar {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Tag-writing body applied to a private copy of the audio file.
fn save_tags_into_file(
    path: &Path,
    track: &Track,
    cover_jpeg: Option<&[u8]>,
) -> anyhow::Result<()> {
    let built = build_tag(track, cover_jpeg);
    // Scope the read handle so it is closed before `save_to_path` reopens the
    // file for read+write.
    let tag = {
        let probe = Probe::open(path)?.guess_file_type()?;
        let tagged = probe.read()?;
        let tag_type = tagged.primary_tag_type();
        let mut tag = match tagged.primary_tag() {
            Some(existing) => existing.clone(),
            None => Tag::new(tag_type),
        };
        if tag.tag_type() != tag_type {
            tag.re_map(tag_type);
        }
        for item in built.items() {
            tag.insert(item.clone());
        }
        if let Some(picture) = built.pictures().first() {
            tag.remove_picture_type(PictureType::CoverFront);
            tag.push_picture(picture.clone());
        }
        tag
    };
    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

/// Creates parent folders and the exclusive empty `.part` staging file.
fn create_reserved_part(part: &Path) -> std::io::Result<File> {
    if let Some(parent) = part.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new().write(true).create_new(true).open(part)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::{Album, ArtistRef};
    use lofty::file::TaggedFile;
    use lofty::tag::Accessor as _;
    use std::collections::BTreeSet;
    use std::time::Duration;

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn entry(track_id: u64, root: &Path, rel_path: impl AsRef<Path>) -> DownloadEntry {
        DownloadEntry {
            track_id,
            root: root.to_path_buf(),
            rel_path: rel_path.as_ref().to_path_buf(),
            title: format!("Title {track_id}"),
            artists: "Artist".into(),
            album: "Album".into(),
            album_id: Some(10),
            cover: Some("cover-id".into()),
            duration: 200,
            codec: StreamCodec::Flac,
            bit_depth: Some(24),
            sample_rate: Some(96_000),
            bytes: 12_345,
            downloaded_at: "2026-12-20T12:34:56+00:00".into(),
        }
    }

    fn sample_track() -> Track {
        Track {
            id: 123,
            title: "Instant Crush".into(),
            duration: 337,
            artist: None,
            artists: vec![
                ArtistRef {
                    id: Some(1),
                    name: "Daft Punk".into(),
                },
                ArtistRef {
                    id: Some(2),
                    name: "Julian Casablancas".into(),
                },
            ],
            album: Some(Album {
                id: 456,
                title: "Random Access Memories".into(),
                number_of_tracks: Some(13),
                release_date: Some("2013-05-17".into()),
                ..Album::default()
            }),
            track_number: Some(5),
            disc_number: Some(1),
            ..Track::default()
        }
    }

    /// Minimal FLAC container accepted by lofty 0.26: the `fLaC` marker, one
    /// last-metadata-block STREAMINFO header (`0x80`, 24-bit length 34 =
    /// `0x000022`) with 34 zero bytes (sample rate 0, 1 channel, 1 bit/sample,
    /// no samples), plus an inert trailing `FAKEAUDIO` sentinel standing in for
    /// frame data so tests can check trailing bytes survive a tag rewrite.
    fn write_minimal_flac(path: &Path) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"fLaC");
        bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
        bytes.extend_from_slice(&[0u8; 34]);
        bytes.extend_from_slice(b"FAKEAUDIO");
        write_file(path, &bytes);
    }

    /// Reads a FLAC file by content, so it works for `.part` staging names too.
    fn read_flac(path: &Path) -> TaggedFile {
        Probe::open(path)
            .unwrap()
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap()
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn temp_leftovers(dir: &Path) -> Vec<String> {
        dir_entries(dir)
            .into_iter()
            .filter(|name| {
                name.ends_with(".tmp") || name.contains(".tag-") || name.contains(".save-")
            })
            .collect()
    }

    fn set_file_mtime(path: &Path, modified: SystemTime) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(modified).unwrap();
    }

    fn write_old_file(path: &Path, bytes: &[u8], age: Duration) {
        write_file(path, bytes);
        set_file_mtime(path, SystemTime::now() - age);
    }

    fn write_file_with_mtime(path: &Path, bytes: &[u8], modified: SystemTime) {
        write_file(path, bytes);
        set_file_mtime(path, modified);
    }

    fn old_age() -> Duration {
        Duration::from_secs(72 * 60 * 60)
    }

    fn read_test_journal(journal_path: &Path) -> ReservationJournal {
        match std::fs::read(journal_path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ReservationJournal::default(),
            Err(err) => panic!("journal read failed: {err}"),
        }
    }

    fn write_test_journal(journal_path: &Path, journal: &ReservationJournal) {
        write_file(journal_path, &serde_json::to_vec_pretty(journal).unwrap());
    }

    fn test_downloads_lock(index_path: &Path) -> DownloadsLock {
        DownloadsLock::try_acquire(index_path).unwrap()
    }

    #[test]
    fn sanitize_replaces_illegal_chars_trims_dots_and_spaces() {
        assert_eq!(
            sanitize_component(r#"a<b>c:d"e/f\g|h?i*j"#),
            "a_b_c_d_e_f_g_h_i_j"
        );
        assert_eq!(
            sanitize_component("tab\there\nnew\rline\u{0000}end\u{001f}"),
            "tab_here_new_line_end_"
        );
        assert_eq!(sanitize_component("Song Name. . .  "), "Song Name");
        assert_eq!(sanitize_component("Song..."), "Song");
        assert_eq!(
            sanitize_component("  leading space stays"),
            "  leading space stays"
        );
        assert_eq!(sanitize_component("AC/DC"), "AC_DC");
        assert_eq!(
            sanitize_component(" [Live] (Remix) feat. X "),
            " [Live] (Remix) feat. X"
        );
        // Only trailing dots are trimmed; interior dots and brackets are kept.
        assert_eq!(sanitize_component("a..b"), "a..b");
        // Control characters below 0x20 are replaced; 0x7F is not < 0x20.
        assert_eq!(sanitize_component("name\u{007f}"), "name\u{007f}");
    }

    #[test]
    fn sanitize_handles_reserved_device_names_with_and_without_extension() {
        let reserved_cases = [
            ("CON", "_CON"),
            ("con", "_con"),
            ("Con.txt", "_Con.txt"),
            ("CON.tar.gz", "_CON.tar.gz"),
            ("PRN", "_PRN"),
            ("prn.log", "_prn.log"),
            ("AUX", "_AUX"),
            ("aux.mp3", "_aux.mp3"),
            ("NUL", "_NUL"),
            ("nul.txt", "_nul.txt"),
            ("COM1", "_COM1"),
            ("com1", "_com1"),
            ("COM9", "_COM9"),
            ("COM9.anything", "_COM9.anything"),
            ("LPT1", "_LPT1"),
            ("lpt9", "_lpt9"),
            ("LPT9.txt", "_LPT9.txt"),
            ("COM1 ", "_COM1"),
            ("CON.", "_CON"),
            ("nul. . ", "_nul"),
            ("COM1 .flac", "_COM1 .flac"),
            ("LPT9..txt", "_LPT9..txt"),
        ];
        for (input, expected) in reserved_cases {
            assert_eq!(sanitize_component(input), expected, "input {input:?}");
        }

        let untouched = [
            "COM0",
            "com0.txt",
            "COM10",
            "COM10.txt",
            "LPT0",
            "LPT10",
            "CONS",
            "CONIN$",
            "CONOUT$",
            "NULL",
            "AUXILIARY",
            "PRN_",
            "con_art",
            "COM1a",
            "LPT9x.flac",
        ];
        for input in untouched {
            assert_eq!(
                sanitize_component(input),
                input,
                "input {input:?} is not reserved"
            );
        }
    }

    #[test]
    fn sanitize_preserves_unicode_and_emoji_and_truncates_on_char_boundary() {
        let unicode = "Café — Niño 🎵 日本語 (Live)";
        assert_eq!(sanitize_component(unicode), unicode);
        assert_eq!(sanitize_component("Beyoncé 💿"), "Beyoncé 💿");

        let ascii_long = "a".repeat(100);
        let sanitized = sanitize_component(&ascii_long);
        assert_eq!(sanitized.chars().count(), 80);
        assert_eq!(sanitized, "a".repeat(80));

        let emoji = "🎵".repeat(100);
        let sanitized = sanitize_component(&emoji);
        assert_eq!(sanitized, "🎵".repeat(80));
        assert_eq!(sanitized.chars().count(), 80);
        assert_eq!(sanitized.len(), 80 * 4);
        assert!(std::str::from_utf8(sanitized.as_bytes()).is_ok());

        // 79 ASCII chars + one 2-byte char = 80 chars (81 bytes): untouched.
        let boundary = format!("{}é", "a".repeat(79));
        assert_eq!(boundary.chars().count(), 80);
        assert_eq!(sanitize_component(&boundary), boundary);
        assert_eq!(sanitize_component(&boundary).len(), 81);

        // 79 ASCII + two 2-byte chars = 81 chars: cut on the char boundary.
        let over = format!("{}éé", "a".repeat(79));
        let sanitized = sanitize_component(&over);
        assert_eq!(sanitized.chars().count(), 80);
        assert_eq!(sanitized, format!("{}é", "a".repeat(79)));

        // Multi-byte emoji are never split mid-character: 79 ASCII + 10 emoji
        // cuts after the first whole emoji (80 chars, 83 bytes).
        let mixed = format!("{}{}", "x".repeat(79), "🎵".repeat(10));
        let sanitized = sanitize_component(&mixed);
        assert_eq!(sanitized, format!("{}🎵", "x".repeat(79)));
        assert_eq!(sanitized.chars().count(), 80);
        assert_eq!(sanitized.len(), 83);
    }

    #[test]
    fn sanitize_empty_becomes_underscore() {
        for input in [
            "", " ", "   ", ".", "..", "...", " . . ", "\u{0000}", "\u{001f}",
        ] {
            assert_eq!(sanitize_component(input), "_", "input {input:?}");
        }
        assert_eq!(sanitize_component("\u{0000}\u{0001}"), "__");
    }

    #[test]
    fn sanitize_truncation_keeps_result_windows_safe() {
        // Cutting at 80 leaves a trailing space: it is trimmed again.
        let long = format!("{} tail", "a".repeat(79));
        let sanitized = sanitize_component(&long);
        assert_eq!(sanitized, "a".repeat(79));
        assert!(!sanitized.ends_with([' ', '.']));

        // Cutting exposes a reserved stem ("CON" + 77 spaces = chars 1..=80).
        let reserved_after_cut = format!("CON{}x", " ".repeat(77));
        assert_eq!(sanitize_component(&reserved_after_cut), "_CON");

        // Cutting leaves trailing dots: trimmed again.
        let dotted_cut = format!("{}. next", "b".repeat(79));
        assert_eq!(sanitize_component(&dotted_cut), "b".repeat(79));

        assert_eq!(sanitize_component(&"c".repeat(80)), "c".repeat(80));
        assert_eq!(sanitize_component(&"d".repeat(81)), "d".repeat(80));

        // Prefixing a reserved name happens before truncation, so 80 holds.
        let long_reserved = format!("COM1.{}", "e".repeat(80));
        let sanitized = sanitize_component(&long_reserved);
        assert!(sanitized.starts_with("_COM1."));
        assert_eq!(sanitized.chars().count(), 80);
    }

    #[test]
    fn track_rel_path_single_and_multi_disc_numbering() {
        let track = Track {
            id: 42,
            title: "One: Two?".into(),
            artists: vec![ArtistRef {
                id: Some(1),
                name: "AC/DC".into(),
            }],
            album: Some(Album {
                id: 5,
                title: "Back: In Black".into(),
                ..Album::default()
            }),
            track_number: Some(1),
            disc_number: Some(2),
            ..Track::default()
        };

        let expected_single = PathBuf::from("AC_DC")
            .join("Back_ In Black")
            .join("01 - One_ Two_.flac");
        assert_eq!(track_rel_path(&track, StreamCodec::Flac), expected_single);
        assert_eq!(
            track_rel_path_with_disc(&track, StreamCodec::Flac, false),
            expected_single
        );

        let expected_multi = PathBuf::from("AC_DC")
            .join("Back_ In Black")
            .join("2-01 - One_ Two_.flac");
        assert_eq!(
            track_rel_path_with_disc(&track, StreamCodec::Flac, true),
            expected_multi
        );

        assert_eq!(
            track_rel_path(&track, StreamCodec::Aac),
            PathBuf::from("AC_DC")
                .join("Back_ In Black")
                .join("01 - One_ Two_.m4a")
        );
        assert_eq!(
            track_rel_path_with_disc(&track, StreamCodec::Aac, true),
            PathBuf::from("AC_DC")
                .join("Back_ In Black")
                .join("2-01 - One_ Two_.m4a")
        );

        // Exactly artist / album / file, always relative.
        let components: Vec<_> = track_rel_path_with_disc(&track, StreamCodec::Flac, true)
            .components()
            .map(|c| c.as_os_str().to_os_string())
            .collect();
        assert_eq!(components.len(), 3);
        assert!(track_rel_path(&track, StreamCodec::Flac).is_relative());
    }

    #[test]
    fn track_rel_path_fallbacks_and_codec_extensions() {
        let bare = Track {
            title: "Solo".into(),
            ..Track::default()
        };
        assert_eq!(
            track_rel_path(&bare, StreamCodec::Flac),
            PathBuf::from("Unknown Artist")
                .join("Unknown Album")
                .join("00 - Solo.flac")
        );
        assert_eq!(
            track_rel_path_with_disc(&bare, StreamCodec::Aac, true),
            PathBuf::from("Unknown Artist")
                .join("Unknown Album")
                .join("1-00 - Solo.m4a")
        );

        let blank = Track {
            title: String::new(),
            artists: vec![ArtistRef {
                id: None,
                name: "   ".into(),
            }],
            album: Some(Album {
                title: String::new(),
                ..Album::default()
            }),
            track_number: Some(7),
            disc_number: None,
            ..Track::default()
        };
        assert_eq!(
            track_rel_path(&blank, StreamCodec::Flac),
            PathBuf::from("Unknown Artist")
                .join("Unknown Album")
                .join("07 - _.flac")
        );

        let track = Track {
            title: "Long Player".into(),
            artist: Some(ArtistRef {
                id: None,
                name: "Solo: Act".into(),
            }),
            album: Some(Album {
                title: "Disc: One".into(),
                ..Album::default()
            }),
            track_number: Some(100),
            disc_number: Some(3),
            ..Track::default()
        };
        assert_eq!(
            track_rel_path_with_disc(&track, StreamCodec::Flac, true),
            PathBuf::from("Solo_ Act")
                .join("Disc_ One")
                .join("3-100 - Long Player.flac")
        );
        assert_eq!(
            track_rel_path(&track, StreamCodec::Aac),
            PathBuf::from("Solo_ Act")
                .join("Disc_ One")
                .join("100 - Long Player.m4a")
        );

        let nine = Track {
            title: "Nine".into(),
            track_number: Some(9),
            ..Track::default()
        };
        assert_eq!(
            track_rel_path(&nine, StreamCodec::Flac),
            PathBuf::from("Unknown Artist")
                .join("Unknown Album")
                .join("09 - Nine.flac")
        );

        // Reserved device names are neutralised in every component.
        let reserved = Track {
            title: "CON".into(),
            artists: vec![ArtistRef {
                id: None,
                name: "NUL".into(),
            }],
            album: Some(Album {
                title: "com1.txt".into(),
                ..Album::default()
            }),
            track_number: Some(1),
            ..Track::default()
        };
        assert_eq!(
            track_rel_path(&reserved, StreamCodec::Flac),
            PathBuf::from("_NUL")
                .join("_com1.txt")
                .join("01 - _CON.flac")
        );
    }

    #[test]
    fn unique_target_path_appends_track_id_suffix_on_collision() {
        let root = Path::new(r"C:\Music\Tidal");
        let folder = root.join("Artist").join("Album");
        let rel = PathBuf::from("Artist")
            .join("Album")
            .join("01 - Title.flac");
        let base = root.join(&rel);

        assert_eq!(
            unique_target_path(root, &rel, 123, |_| false),
            base,
            "free path is returned unchanged"
        );

        let mut taken = BTreeSet::new();
        taken.insert(base.clone());
        let first = unique_target_path(root, &rel, 123, |p| taken.contains(p));
        assert_eq!(first, folder.join("01 - Title (123).flac"));
        taken.insert(first.clone());

        let second = unique_target_path(root, &rel, 123, |p| taken.contains(p));
        assert_eq!(second, folder.join("01 - Title (123-2).flac"));
        taken.insert(second.clone());

        let third = unique_target_path(root, &rel, 123, |p| taken.contains(p));
        assert_eq!(third, folder.join("01 - Title (123-3).flac"));
        assert_eq!(third.parent(), Some(folder.as_path()));
        assert_eq!(third.file_name().unwrap(), "01 - Title (123-3).flac");

        // Only the final extension is kept after the inserted suffix.
        let multi_dot = PathBuf::from("song.live.flac");
        let multi_dot_base = root.join(&multi_dot);
        assert_eq!(
            unique_target_path(root, &multi_dot, 9, |p| p == multi_dot_base),
            root.join("song.live (9).flac")
        );

        // Top-level relative file (no parent folder) also works.
        let plain = PathBuf::from("track.flac");
        assert_eq!(
            unique_target_path(root, &plain, 4, |p| p == root.join(&plain)),
            root.join("track (4).flac")
        );
    }

    #[test]
    fn unique_target_path_handles_missing_extension_and_bounded_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let rel = PathBuf::from("01 - NoExt");
        let base = root.join(&rel);
        std::fs::write(&base, b"a").unwrap();

        let first = unique_target_path(root, &rel, 77, |p| p.exists());
        assert_eq!(first, root.join("01 - NoExt (77)"));
        std::fs::write(&first, b"b").unwrap();

        let second = unique_target_path(root, &rel, 77, |p| p.exists());
        assert_eq!(second, root.join("01 - NoExt (77-2)"));
        assert!(!second.exists());

        // A closure that always reports a collision still terminates at the cap.
        let capped = unique_target_path(root, &rel, 77, |_| true);
        assert_eq!(
            capped,
            root.join(format!("01 - NoExt (77-{MAX_COLLISION_ATTEMPTS})"))
        );

        // A relative path without a file name cannot take a suffix; return the base.
        let empty_rel = unique_target_path(root, Path::new(""), 5, |_| true);
        assert_eq!(empty_rel, root.join(""));
    }

    #[test]
    fn part_path_appends_part_extension() {
        let target = Path::new(r"C:\Music\Tidal\Artist\Album\01 - Title.flac");
        assert_eq!(
            part_path(target),
            PathBuf::from(r"C:\Music\Tidal\Artist\Album\01 - Title.flac.part")
        );
        assert_eq!(
            part_path(Path::new("song.m4a")),
            PathBuf::from("song.m4a.part")
        );
        assert_eq!(part_path(Path::new("song")), PathBuf::from("song.part"));
        assert_eq!(
            part_path(&part_path(Path::new("song.flac"))),
            PathBuf::from("song.flac.part.part")
        );
        assert_eq!(part_path(target).parent(), target.parent());
        assert_eq!(
            part_path(target).file_name().unwrap(),
            "01 - Title.flac.part"
        );

        #[cfg(windows)]
        {
            use std::os::windows::ffi::{OsStrExt, OsStringExt};
            // Lone surrogate: valid Windows OsString, not valid UTF-8.
            let raw: Vec<u16> = "song.flac"
                .encode_utf16()
                .chain(std::iter::once(0xD800))
                .collect();
            let odd = PathBuf::from(OsString::from_wide(&raw));
            let part = part_path(&odd);
            let mut expected = raw.clone();
            expected.extend(".part".encode_utf16());
            let wide: Vec<u16> = part.as_os_str().encode_wide().collect();
            assert_eq!(wide, expected);
        }
    }

    #[test]
    fn cleanup_orphan_parts_removes_index_and_root_parts_only() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root_a = base.join("root-a");
        let root_b = base.join("root-b");
        let current = base.join("current");
        let index_path = base.join("config").join("downloads.json");
        let lock = test_downloads_lock(&index_path);

        // Index entries alone never grant cleanup ownership over a `.part` path.
        let mut index = DownloadIndex::default();
        let entry_a = entry(1, &root_a, "Artist/Album/01 - A.flac");
        let entry_b = entry(2, &root_b, "Other/02 - B.m4a");
        let entry_raw = entry(4, &root_a, "Artist/Album/raw");
        write_file(&entry_a.absolute_path(), b"audio-a");
        write_file(&entry_b.absolute_path(), b"audio-b");
        for e in [&entry_a, &entry_b, &entry_raw] {
            index.insert(e.clone());
        }
        assert_eq!(index.entries.len(), 3);

        // Owned reservations created through the store API in several roots.
        let (owned_target_a, owned_part_a) = lock
            .reserve_target_path(&root_a, Path::new("Artist/Album/04 - Owned.flac"), 4)
            .unwrap();
        let (owned_target_b, owned_part_b) = lock
            .reserve_target_path(&root_b, Path::new("Other/05 - Owned.m4a"), 5)
            .unwrap();
        let (owned_target_c, owned_part_c) = lock
            .reserve_target_path(&current, Path::new("Incoming/06 - Owned.flac"), 6)
            .unwrap();
        std::fs::write(&owned_part_a, b"partial-a").unwrap();
        std::fs::write(&owned_part_b, b"partial-b").unwrap();
        std::fs::write(&owned_part_c, b"partial-c").unwrap();
        assert!(!owned_target_a.exists());
        assert!(!owned_target_b.exists());
        assert!(!owned_target_c.exists());

        // Unregistered files matching the old recursive suffix scan, plus the
        // indexed tracks' own derived `.part` paths, must all survive.
        let foreign_root_a = [
            part_path(&entry_a.absolute_path()),
            part_path(&entry_raw.absolute_path()),
            root_a.join("Artist").join("Album").join("stale.flac.part"),
            root_a.join("Artist").join("stale.m4a.part"),
            root_a.join("UPPER.FLAC.PART"),
        ];
        let foreign_root_b = [
            part_path(&entry_b.absolute_path()),
            root_b.join("stale.m4a.part"),
        ];
        let cur_top = current.join("download.flac.part");
        let cur_deep = current.join("nested").join("deeper").join("song.m4a.part");
        for path in foreign_root_a
            .iter()
            .chain(foreign_root_b.iter())
            .chain([&cur_top, &cur_deep])
        {
            write_old_file(path, b"foreign staging", old_age());
        }

        // Unrelated files under the roots and current_dir stay untouched.
        let kept_root_a = [
            root_a.join("Artist").join("keep.wav.part"),
            root_a.join("notes.part"),
            root_a.join("keep.txt"),
            root_a.join("Artist").join("Album").join("other.part"),
            root_a.join("Artist").join("Album").join("raw2.part"),
            entry_a.absolute_path(),
            entry_raw.absolute_path(),
        ];
        let kept_root_b = [root_b.join("keep.m4a"), entry_b.absolute_path()];
        for path in kept_root_a.iter().chain(kept_root_b.iter()) {
            write_file(path, b"keep");
        }
        let kept_current = [
            current.join("nested").join("clip.wav.part"),
            current.join("notes.part"),
            current.join("download.flac.part.bak"),
            current.join("nested").join("final.m4a"),
            current.join("nested").join("final.flac"),
        ];
        for path in &kept_current {
            write_file(path, b"keep");
        }
        // A directory named like a part file must never be deleted as a file.
        let dir_like = current.join("folder.flac.part");
        std::fs::create_dir_all(&dir_like).unwrap();
        let inside_dir = dir_like.join("inside.txt");
        std::fs::write(&inside_dir, b"keep").unwrap();

        let mut expected = vec![
            owned_part_a.clone(),
            owned_part_b.clone(),
            owned_part_c.clone(),
        ];
        expected.sort();

        let removed = lock.cleanup_orphan_parts();
        assert_eq!(removed, expected);

        for path in &removed {
            assert!(!path.exists(), "{} must be removed", path.display());
        }
        assert!(!owned_target_a.exists());
        assert!(!owned_target_b.exists());
        assert!(!owned_target_c.exists());
        for path in foreign_root_a
            .iter()
            .chain(foreign_root_b.iter())
            .chain([&cur_top, &cur_deep])
            .chain(kept_root_a.iter())
            .chain(kept_root_b.iter())
            .chain(kept_current.iter())
        {
            assert!(path.is_file(), "{} must be kept", path.display());
        }
        assert_eq!(std::fs::read(&cur_top).unwrap(), b"foreign staging");
        assert!(dir_like.is_dir());
        assert!(inside_dir.is_file());
        assert!(
            !parts_journal_path(&index_path).exists(),
            "journal must be removed once its reservations are cleaned"
        );
        assert!(temp_leftovers(&base.join("config")).is_empty());
    }

    #[test]
    fn cleanup_orphan_parts_ignores_missing_dirs_and_directories_named_like_parts() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let index_path = base.join("config").join("downloads.json");
        let lock = test_downloads_lock(&index_path);

        // No journal yet: cleanup is a no-op and needs no download dirs.
        assert!(lock.cleanup_orphan_parts().is_empty());

        let current = base.join("current");
        let dir_like = current.join("folder.flac.part");
        std::fs::create_dir_all(&dir_like).unwrap();
        let nested_keep = dir_like.join("notes.txt");
        std::fs::write(&nested_keep, b"keep").unwrap();
        let foreign_part = current.join("real.flac.part");
        write_old_file(&foreign_part, b"foreign part", old_age());
        assert!(lock.cleanup_orphan_parts().is_empty());
        assert!(dir_like.is_dir());
        assert!(nested_keep.is_file());
        assert!(foreign_part.is_file());

        // A reservation whose part disappeared (completed rename or cancel) is
        // forgotten without touching the final file or foreign files.
        let root = base.join("root");
        let (target, part) = lock
            .reserve_target_path(&root, Path::new("A/09 - Ghost.flac"), 9)
            .unwrap();
        std::fs::remove_file(&part).unwrap();
        write_file(&target, b"completed audio");
        assert!(lock.cleanup_orphan_parts().is_empty());
        assert_eq!(std::fs::read(&target).unwrap(), b"completed audio");
        assert!(foreign_part.is_file());
        assert!(!parts_journal_path(&index_path).exists());
        assert!(temp_leftovers(&base.join("config")).is_empty());
    }

    #[test]
    fn cleanup_orphan_parts_preserves_fresh_untracked_parts() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root = base.join("root");
        let current = base.join("current");
        let index_path = base.join("config").join("downloads.json");
        let lock = test_downloads_lock(&index_path);

        let tracked = entry(1, &root, "Artist/Album/01 - Track.flac");
        let (owned_target, owned_part) = lock
            .reserve_target_path(&root, Path::new("Artist/Album/01 - Track.flac"), 1)
            .unwrap();
        assert_eq!(owned_target, tracked.absolute_path());
        write_file(&owned_part, b"owned partial download");

        // Unregistered files matching the old recursive suffix scan survive
        // regardless of age, case, or location (current_dir / entry roots).
        let fresh_flac = current.join("fresh.flac.part");
        let fresh_m4a = root.join("fresh.m4a.part");
        let fresh_upper = current.join("nested").join("FRESH.FLAC.PART");
        for path in [&fresh_flac, &fresh_m4a, &fresh_upper] {
            write_file(path, b"foreign fresh staging");
        }
        let future = current.join("future.flac.part");
        write_file_with_mtime(
            &future,
            b"foreign future staging",
            SystemTime::now() + Duration::from_secs(3600),
        );
        let old_flac = current.join("old.flac.part");
        let old_m4a = root.join("old.m4a.part");
        write_old_file(&old_flac, b"foreign old staging", old_age());
        write_old_file(&old_m4a, b"foreign old staging", old_age());
        let old_notes = current.join("notes.part");
        let old_wav = root.join("clip.wav.part");
        write_old_file(&old_notes, b"notes", old_age());
        write_old_file(&old_wav, b"wav", old_age());

        let removed = lock.cleanup_orphan_parts();
        assert_eq!(removed, vec![owned_part.clone()]);
        assert!(!owned_part.exists(), "owned reserved part must be removed");
        assert!(!owned_target.exists());
        for kept in [
            &fresh_flac,
            &fresh_m4a,
            &fresh_upper,
            &future,
            &old_flac,
            &old_m4a,
            &old_notes,
            &old_wav,
        ] {
            assert!(kept.is_file(), "{} must be preserved", kept.display());
        }
        assert!(temp_leftovers(&base.join("config")).is_empty());
    }

    #[test]
    fn cleanup_orphan_parts_retains_replaced_parts_and_corrupt_journal_safely() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root = base.join("root");
        let current = base.join("current");
        let index_path = base.join("config").join("downloads.json");
        let lock = test_downloads_lock(&index_path);
        let journal_path = parts_journal_path(&index_path);
        assert_eq!(
            journal_path,
            base.join("config").join("downloads.json.parts.json")
        );

        let (_, replaced_part) = lock
            .reserve_target_path(&root, Path::new("A/01 - Replaced.flac"), 1)
            .unwrap();
        let (_, healthy_part) = lock
            .reserve_target_path(&root, Path::new("A/02 - Healthy.flac"), 2)
            .unwrap();

        // Simulate another process replacing the reserved staging pathname.
        std::fs::remove_file(&replaced_part).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&replaced_part, b"foreign replacement bytes").unwrap();

        let removed = lock.cleanup_orphan_parts();
        assert_eq!(removed, vec![healthy_part.clone()]);
        assert!(!healthy_part.exists());
        assert!(
            replaced_part.is_file(),
            "replaced file must be retained: ownership identity no longer matches"
        );
        assert_eq!(
            std::fs::read(&replaced_part).unwrap(),
            b"foreign replacement bytes"
        );
        // The unproven entry stays in the journal; no arbitrary deletion.
        let journal = read_test_journal(&journal_path);
        assert_eq!(journal.reservations.len(), 1);
        assert!(
            journal
                .reservations
                .values()
                .any(|r| r.part == replaced_part && r.track_id == 1)
        );

        // Corrupt journal: quarantine it and delete nothing, even old suffix matches.
        std::fs::write(&journal_path, b"{not a valid journal").unwrap();
        let victim_a = current.join("victim.flac.part");
        let victim_b = root.join("victim.m4a.part");
        write_old_file(&victim_a, b"victim-a", old_age());
        write_old_file(&victim_b, b"victim-b", old_age());
        assert!(lock.cleanup_orphan_parts().is_empty());
        assert!(replaced_part.is_file());
        assert!(victim_a.is_file());
        assert!(victim_b.is_file());
        let corrupt_journal = sibling_with_suffix(&journal_path, ".corrupt");
        assert_eq!(
            std::fs::read(&corrupt_journal).unwrap(),
            b"{not a valid journal"
        );
        assert!(!journal_path.exists());

        // A fresh reservation after recovery is tracked and cleaned normally.
        let (_, fresh_part) = lock
            .reserve_target_path(&root, Path::new("A/03 - Fresh.flac"), 3)
            .unwrap();
        assert_eq!(lock.cleanup_orphan_parts(), vec![fresh_part.clone()]);
        assert!(!fresh_part.exists());
        assert!(victim_a.is_file());
        assert!(victim_b.is_file());
    }

    #[test]
    fn cleanup_orphan_parts_rejects_tampered_journal_entries() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let current = base.join("current");
        let index_path = base.join("config").join("downloads.json");
        let journal_path = parts_journal_path(&index_path);
        let lock = test_downloads_lock(&index_path);

        let victim = current.join("evil.flac.part");
        write_file(&victim, b"victim bytes");
        let victim_identity = file_identity_at(&victim).unwrap().unwrap();
        let victim_target = current.join("evil.flac");

        // 1) Wrong identity: looks like a reservation but proof does not match.
        // 2) Matching identity but inconsistent part/target pair.
        // 3) Key/token mismatch.
        let mut journal = ReservationJournal::default();
        journal.reservations.insert(
            "evil-identity".into(),
            PartReservation {
                token: "evil-identity".into(),
                track_id: 1,
                target: victim_target.clone(),
                part: victim.clone(),
                identity: victim_identity ^ 0x55AA,
            },
        );
        journal.reservations.insert(
            "evil-pair".into(),
            PartReservation {
                token: "evil-pair".into(),
                track_id: 2,
                target: current.join("other.flac"),
                part: victim.clone(),
                identity: victim_identity,
            },
        );
        journal.reservations.insert(
            "evil-token".into(),
            PartReservation {
                token: "different-token".into(),
                track_id: 3,
                target: victim_target.clone(),
                part: victim.clone(),
                identity: victim_identity,
            },
        );
        write_test_journal(&journal_path, &journal);

        assert!(lock.cleanup_orphan_parts().is_empty());
        assert!(
            victim.is_file(),
            "tampered journal must never delete arbitrary files"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"victim bytes");
        assert!(!victim_target.exists());
        assert_eq!(read_test_journal(&journal_path).reservations.len(), 3);
        assert!(temp_leftovers(&base.join("config")).is_empty());
    }

    #[test]
    fn reserve_target_path_removes_part_when_journal_cannot_be_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let index_path = base.join("config").join("downloads.json");
        let lock = test_downloads_lock(&index_path);
        let journal_path = parts_journal_path(&index_path);
        // Unusable journal path: a directory where the journal file should be.
        std::fs::create_dir_all(&journal_path).unwrap();
        let keep = journal_path.join("keep.txt");
        std::fs::write(&keep, b"keep").unwrap();

        let root = base.join("music");
        let rel = PathBuf::from("A").join("01 - Song.flac");
        let err = lock.reserve_target_path(&root, &rel, 5).unwrap_err();
        assert!(
            format!("{err:#}").contains("registrar"),
            "unexpected error: {err:#}"
        );
        let part = root.join("A").join("01 - Song.flac.part");
        assert!(
            !part.exists(),
            "staging part must be removed when its reservation cannot be recorded"
        );
        assert!(keep.is_file());
        assert!(temp_leftovers(&base.join("config")).is_empty());
    }

    #[test]
    fn index_roundtrip_and_missing_file_prune() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root_a = base.join("music-a");
        let root_b = base.join("music-b");

        let mut index = DownloadIndex::default();
        let mut e1 = entry(101, &root_a, "Artist/Album/01 - One.flac");
        e1.codec = StreamCodec::Flac;
        e1.bit_depth = Some(24);
        e1.sample_rate = Some(96_000);
        let mut e2 = entry(202, &root_b, "Other/02 - Two.m4a");
        e2.codec = StreamCodec::Aac;
        e2.bit_depth = None;
        e2.sample_rate = None;
        e2.album_id = None;
        e2.cover = None;
        let e3 = entry(303, &root_a, "Artist/Album/03 - Missing.flac");
        write_file(&e1.absolute_path(), b"one");
        write_file(&e2.absolute_path(), b"two");
        for e in [&e1, &e2, &e3] {
            index.insert(e.clone());
        }

        assert_eq!(index.get(101), Some(&e1));
        assert_eq!(index.get(202), Some(&e2));
        assert_eq!(index.get(999), None);

        // Inserting an existing id replaces the entry.
        let mut replacement = e1.clone();
        replacement.title = "Replaced".into();
        index.insert(replacement.clone());
        assert_eq!(index.get(101), Some(&replacement));
        assert_eq!(index.entries.len(), 3);
        index.insert(e1.clone());

        // Remove returns the entry and deletes only that key.
        let removed = index.remove(202).expect("entry removed");
        assert_eq!(removed, e2);
        assert!(index.get(202).is_none());
        assert_eq!(index.remove(202), None);
        assert_eq!(index.entries.len(), 2);
        index.insert(e2.clone());

        // Save creates missing parents, writes pretty JSON + newline, no temp file.
        let config_dir = base.join("nested").join("config");
        let index_path = config_dir.join("downloads.json");
        index.save(&index_path).unwrap();
        assert!(index_path.is_file());
        assert!(!config_dir.join("downloads.json.tmp").exists());
        assert!(
            temp_leftovers(&config_dir).is_empty(),
            "leftover temp files: {:?}",
            temp_leftovers(&config_dir)
        );
        let text = std::fs::read_to_string(&index_path).unwrap();
        assert_eq!(
            text,
            format!("{}\n", serde_json::to_string_pretty(&index).unwrap())
        );
        assert!(text.contains("\n  \"entries\": {"));
        assert!(text.contains("\"codec\": \"flac\""));
        assert!(text.contains("\"codec\": \"aac\""));

        // Load roundtrips every field without creating quarantine files.
        let loaded = DownloadIndex::load(&index_path).unwrap();
        assert_eq!(loaded.entries, index.entries);
        assert_eq!(loaded.get(101), Some(&e1));
        assert_eq!(loaded.get(202), Some(&e2));
        assert_eq!(loaded.get(303), Some(&e3));
        assert!(!config_dir.join("downloads.json.corrupt").exists());
        assert!(temp_leftovers(&config_dir).is_empty());

        // prune_missing removes only entries whose file no longer exists.
        let mut missing = loaded;
        let pruned = missing.prune_missing();
        assert_eq!(pruned, vec![303]);
        assert_eq!(
            missing.entries.keys().copied().collect::<Vec<_>>(),
            vec![101, 202]
        );
        assert_eq!(missing.prune_missing(), Vec::<u64>::new());
        assert!(missing.get(101).is_some());
        assert!(missing.get(202).is_some());

        // A directory at the entry path is not a downloaded file: pruned too.
        std::fs::remove_file(e2.absolute_path()).unwrap();
        std::fs::create_dir_all(e2.absolute_path()).unwrap();
        assert_eq!(missing.prune_missing(), vec![202]);
    }

    #[test]
    fn index_handles_empty_missing_and_pretty_json() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let missing_dir = base.join("nope");
        let missing_path = missing_dir.join("downloads.json");
        let loaded = DownloadIndex::load(&missing_path).unwrap();
        assert!(loaded.entries.is_empty());
        assert!(!missing_path.exists());
        assert!(
            !missing_dir.exists(),
            "loading a missing index must not create directories or lock files"
        );
        assert!(!missing_dir.join("downloads.json.corrupt").exists());

        // Saving an empty index roundtrips as valid pretty JSON.
        let path = base.join("empty").join("downloads.json");
        let empty = DownloadIndex::default();
        empty.save(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"entries\": {}\n}\n"
        );
        assert!(temp_leftovers(&base.join("empty")).is_empty());
        let reloaded = DownloadIndex::load(&path).unwrap();
        assert!(reloaded.entries.is_empty());
        assert!(!path.with_file_name("downloads.json.corrupt").exists());

        // `#[serde(default)]`: an object without `entries` is a valid empty index.
        let obj_path = base.join("obj.json");
        std::fs::write(&obj_path, b"{}").unwrap();
        let loaded = DownloadIndex::load(&obj_path).unwrap();
        assert!(loaded.entries.is_empty());
        assert!(obj_path.is_file());
        assert!(!base.join("obj.json.corrupt").exists());
    }

    #[test]
    fn corrupt_index_is_quarantined_and_empty() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let index_dir = base.join("config");
        std::fs::create_dir_all(&index_dir).unwrap();
        let index_path = index_dir.join("downloads.json");
        let corrupt_path = index_dir.join("downloads.json.corrupt");

        // Existing downloaded files must never be touched by index recovery.
        let root = base.join("music");
        let e = entry(1, &root, "Artist/Album/01 - One.flac");
        write_file(&e.absolute_path(), b"precious audio");

        let garbage = b"{not json at all";
        std::fs::write(&index_path, garbage).unwrap();
        let loaded = DownloadIndex::load(&index_path).unwrap();
        assert!(loaded.entries.is_empty());
        assert!(!index_path.exists());
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), garbage);
        assert_eq!(std::fs::read(e.absolute_path()).unwrap(), b"precious audio");

        // A second corruption overwrites the previous quarantine file.
        let garbage2 = b"{\"entries\":[1,2,3]}";
        std::fs::write(&index_path, garbage2).unwrap();
        let loaded = DownloadIndex::load(&index_path).unwrap();
        assert!(loaded.entries.is_empty());
        assert!(!index_path.exists());
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), garbage2);
        assert_eq!(std::fs::read(e.absolute_path()).unwrap(), b"precious audio");
        assert!(temp_leftovers(&index_dir).is_empty());
    }

    #[test]
    fn corrupt_index_wrong_types_and_truncated_are_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("downloads.json");
        let corrupt_path = dir.path().join("downloads.json.corrupt");
        let valid_entry = r#"{"track_id":1,"root":"C:/Music","rel_path":"a.flac","title":"T","artists":"A","album":"B","album_id":null,"cover":null,"duration":1,"codec":"flac","bit_depth":null,"sample_rate":null,"bytes":1,"downloaded_at":"2026-01-01T00:00:00Z"}"#;
        let wrong_root = format!(
            "{{\"entries\":{{\"1\":{}}}}}",
            valid_entry.replace("\"C:/Music\"", "42")
        );
        let unknown_codec = format!(
            "{{\"entries\":{{\"1\":{}}}}}",
            valid_entry.replace("\"codec\":\"flac\"", "\"codec\":\"mp3\"")
        );
        let cases: Vec<(&str, String)> = vec![
            ("empty file", String::new()),
            ("truncated", format!("{{\"entries\":{{\"1\":{valid_entry}")),
            ("wrong root type", wrong_root),
            ("unknown codec", unknown_codec),
            (
                "missing field",
                r#"{"entries":{"1":{"track_id":1,"root":"C:/Music"}}}"#.to_owned(),
            ),
            ("entries array", r#"{"entries":[]}"#.to_owned()),
            (
                "negative track key",
                format!("{{\"entries\":{{\"-1\":{valid_entry}}}}}"),
            ),
        ];
        for (label, payload) in cases {
            std::fs::write(&index_path, &payload).unwrap();
            let loaded = DownloadIndex::load(&index_path).unwrap();
            assert!(loaded.entries.is_empty(), "{label}: must load as empty");
            assert!(
                !index_path.exists(),
                "{label}: corrupt file must be moved aside"
            );
            assert_eq!(
                std::fs::read_to_string(&corrupt_path).unwrap(),
                payload,
                "{label}: quarantine keeps the original bytes"
            );
        }
        assert!(temp_leftovers(dir.path()).is_empty());
    }

    #[test]
    fn entry_resolves_against_its_own_root_not_current_dir() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root_a = base.join("drive-a").join("Music");
        let root_b = base.join("drive-b").join("Music");
        let rel = PathBuf::from("Artist")
            .join("Album")
            .join("01 - Same Song.flac");

        let a = entry(1, &root_a, &rel);
        let b = entry(2, &root_b, &rel);
        write_file(&a.absolute_path(), b"a");
        write_file(&b.absolute_path(), b"b");

        let mut index = DownloadIndex::default();
        index.insert(a.clone());
        index.insert(b.clone());

        let path_a = index.get(1).unwrap().absolute_path();
        let path_b = index.get(2).unwrap().absolute_path();
        assert_eq!(path_a, root_a.join(&rel));
        assert_eq!(path_b, root_b.join(&rel));
        assert_ne!(path_a, path_b);
        assert!(path_a.is_file());
        assert!(path_b.is_file());
        assert!(path_a.starts_with(&root_a));
        assert!(path_b.starts_with(&root_b));

        // Both entries survive pruning: each resolves under its own root.
        let mut pruned = index.clone();
        assert!(pruned.prune_missing().is_empty());
        assert_eq!(
            pruned.get(1).map(DownloadEntry::absolute_path),
            Some(path_a.clone())
        );
        assert_eq!(
            pruned.get(2).map(DownloadEntry::absolute_path),
            Some(path_b.clone())
        );

        // Removing the file under root_b only prunes entry 2.
        std::fs::remove_file(b.absolute_path()).unwrap();
        assert_eq!(pruned.prune_missing(), vec![2]);
        assert_eq!(
            pruned.get(1).map(DownloadEntry::absolute_path),
            Some(path_a)
        );
        assert!(pruned.get(2).is_none());

        // A relative root resolves lexically against that root, never the CWD.
        let relative = entry(
            3,
            Path::new("relative-root"),
            PathBuf::from("Artist").join("Album").join("03 - Rel.flac"),
        );
        assert_eq!(
            relative.absolute_path(),
            Path::new("relative-root")
                .join("Artist")
                .join("Album")
                .join("03 - Rel.flac")
        );
    }

    #[test]
    fn build_tag_contains_expected_metadata_and_cover() {
        let track = sample_track();
        let cover = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46];
        let tag = build_tag(&track, Some(&cover));

        assert_eq!(tag.tag_type(), TagType::VorbisComments);
        assert_eq!(tag.get_string(ItemKey::TrackTitle), Some("Instant Crush"));
        assert_eq!(
            tag.get_string(ItemKey::TrackArtist),
            Some("Daft Punk, Julian Casablancas")
        );
        assert_eq!(
            tag.get_string(ItemKey::AlbumTitle),
            Some("Random Access Memories")
        );
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Daft Punk"));
        assert_eq!(tag.get_string(ItemKey::TrackNumber), Some("5"));
        assert_eq!(tag.get_string(ItemKey::DiscNumber), Some("1"));
        assert_eq!(tag.get_string(ItemKey::Year), Some("2013"));

        assert_eq!(tag.title().as_deref(), Some("Instant Crush"));
        assert_eq!(
            tag.artist().as_deref(),
            Some("Daft Punk, Julian Casablancas")
        );
        assert_eq!(tag.album().as_deref(), Some("Random Access Memories"));
        assert_eq!(tag.track(), Some(5));
        assert_eq!(tag.disk(), Some(1));

        assert_eq!(tag.pictures().len(), 1);
        let picture = &tag.pictures()[0];
        assert_eq!(picture.pic_type(), PictureType::CoverFront);
        assert_eq!(picture.mime_type(), Some(&MimeType::Jpeg));
        assert_eq!(picture.mime_type().map(|m| m.as_str()), Some("image/jpeg"));
        assert_eq!(picture.data(), cover.as_slice());

        assert!(build_tag(&track, None).pictures().is_empty());
        assert!(build_tag(&track, Some(&[])).pictures().is_empty());
    }

    #[test]
    fn build_tag_omits_missing_metadata_and_uses_artist_fallback() {
        let track = Track {
            id: 7,
            title: String::new(),
            artist: Some(ArtistRef {
                id: None,
                name: "Solo Artist".into(),
            }),
            album: Some(Album {
                title: String::new(),
                release_date: Some("not-a-date".into()),
                ..Album::default()
            }),
            ..Track::default()
        };
        let tag = build_tag(&track, None);
        assert_eq!(tag.get_string(ItemKey::TrackArtist), Some("Solo Artist"));
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Solo Artist"));
        assert!(tag.get_string(ItemKey::TrackTitle).is_none());
        assert!(tag.get_string(ItemKey::AlbumTitle).is_none());
        assert!(tag.get_string(ItemKey::TrackNumber).is_none());
        assert!(tag.get_string(ItemKey::DiscNumber).is_none());
        assert!(tag.get_string(ItemKey::Year).is_none());
        assert!(tag.pictures().is_empty());

        for good in ["2013-05-17", "2013", " 2013 ", "2013-"] {
            let mut t = track.clone();
            t.album.as_mut().unwrap().release_date = Some(good.into());
            assert_eq!(
                build_tag(&t, None).get_string(ItemKey::Year),
                Some("2013"),
                "date {good:?}"
            );
        }
        for bad in ["", "202", "20245-01-01", "abcd-05-17", "20x3-01-01"] {
            let mut t = track.clone();
            t.album.as_mut().unwrap().release_date = Some(bad.into());
            assert_eq!(
                build_tag(&t, None).get_string(ItemKey::Year),
                None,
                "date {bad:?}"
            );
        }
    }

    #[test]
    fn write_tags_roundtrips_on_generated_flac() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("05 - Instant Crush.flac");
        write_minimal_flac(&path);

        let track = sample_track();
        let cover = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4];
        write_tags(&path, &track, Some(&cover)).unwrap();

        let tagged = lofty::read_from_path(&path).unwrap();
        assert_eq!(tagged.file_type(), lofty::file::FileType::Flac);
        let tag = tagged.primary_tag().expect("Vorbis comments tag written");
        assert_eq!(tag.tag_type(), TagType::VorbisComments);
        assert_eq!(tag.get_string(ItemKey::TrackTitle), Some("Instant Crush"));
        assert_eq!(
            tag.get_string(ItemKey::TrackArtist),
            Some("Daft Punk, Julian Casablancas")
        );
        assert_eq!(
            tag.get_string(ItemKey::AlbumTitle),
            Some("Random Access Memories")
        );
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Daft Punk"));
        assert_eq!(tag.get_string(ItemKey::TrackNumber), Some("5"));
        assert_eq!(tag.get_string(ItemKey::DiscNumber), Some("1"));
        assert_eq!(tag.get_string(ItemKey::Year), Some("2013"));

        let picture = tag.pictures().first().expect("embedded front cover");
        assert_eq!(picture.pic_type(), PictureType::CoverFront);
        assert_eq!(picture.mime_type(), Some(&MimeType::Jpeg));
        assert_eq!(picture.data(), cover.as_slice());

        // Container marker and trailing (audio) bytes survived the rewrite.
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"fLaC"));
        assert!(bytes.ends_with(b"FAKEAUDIO"));
        assert_eq!(dir_entries(dir.path()), vec!["05 - Instant Crush.flac"]);
    }

    #[test]
    fn write_tags_preserves_unrelated_metadata_and_replaces_track_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("song.flac");
        write_minimal_flac(&path);

        // Seed an unrelated comment as an existing tag item.
        let mut seed = Tag::new(TagType::VorbisComments);
        seed.insert_text(ItemKey::Comment, "keep me".into());
        seed.save_to_path(&path, WriteOptions::default()).unwrap();

        let cover1 = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 1, 1, 1];
        let mut first = sample_track();
        first.title = "First Title".into();
        write_tags(&path, &first, Some(&cover1)).unwrap();

        let mut second = sample_track();
        second.title = "Second Title".into();
        second.artists = vec![ArtistRef {
            id: Some(9),
            name: "Other Artist".into(),
        }];
        second.album = Some(Album {
            title: "Other Album".into(),
            release_date: Some("2020-01-02".into()),
            ..Album::default()
        });
        second.track_number = Some(9);
        second.disc_number = Some(2);
        let cover2 = vec![0xFF, 0xD8, 0xFF, 0xE0, 2, 2, 2, 2];
        write_tags(&path, &second, Some(&cover2)).unwrap();

        let tagged = read_flac(&path);
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.get_string(ItemKey::Comment), Some("keep me"));
        assert_eq!(tag.get_string(ItemKey::TrackTitle), Some("Second Title"));
        assert_eq!(tag.get_string(ItemKey::TrackArtist), Some("Other Artist"));
        assert_eq!(tag.get_string(ItemKey::AlbumTitle), Some("Other Album"));
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Other Artist"));
        assert_eq!(tag.get_string(ItemKey::TrackNumber), Some("9"));
        assert_eq!(tag.get_string(ItemKey::DiscNumber), Some("2"));
        assert_eq!(tag.get_string(ItemKey::Year), Some("2020"));
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].data(), cover2.as_slice());
        for key in [
            ItemKey::TrackTitle,
            ItemKey::TrackArtist,
            ItemKey::AlbumTitle,
            ItemKey::AlbumArtist,
            ItemKey::Year,
        ] {
            assert_eq!(
                tag.get_items(key).count(),
                1,
                "no duplicate items for {key:?}"
            );
        }

        // Writing without a cover keeps the cover already embedded.
        write_tags(&path, &second, None).unwrap();
        let tagged = read_flac(&path);
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].data(), cover2.as_slice());
        assert_eq!(dir_entries(dir.path()), vec!["song.flac"]);
    }

    #[test]
    fn write_tags_works_on_part_file_and_reports_errors() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("05 - Instant Crush.flac.part");
        write_minimal_flac(&part);

        // `.part` has no audio extension: format detection must use content.
        write_tags(&part, &sample_track(), None).unwrap();
        let tagged = read_flac(&part);
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.get_string(ItemKey::TrackTitle), Some("Instant Crush"));
        assert_eq!(
            tag.get_string(ItemKey::TrackArtist),
            Some("Daft Punk, Julian Casablancas")
        );
        assert!(tag.pictures().is_empty());
        assert!(std::fs::read(&part).unwrap().starts_with(b"fLaC"));

        let missing = dir.path().join("missing.flac");
        let err = write_tags(&missing, &sample_track(), None).unwrap_err();
        assert!(
            err.to_string().contains("missing.flac"),
            "error context should mention the path: {err}"
        );

        let garbage = dir.path().join("garbage.flac");
        std::fs::write(&garbage, b"not an audio file at all").unwrap();
        assert!(write_tags(&garbage, &sample_track(), None).is_err());
        assert_eq!(
            std::fs::read(&garbage).unwrap(),
            b"not an audio file at all"
        );

        let garbage_part = dir.path().join("garbage.flac.part");
        std::fs::write(&garbage_part, b"still not audio").unwrap();
        assert!(write_tags(&garbage_part, &sample_track(), None).is_err());
        assert_eq!(std::fs::read(&garbage_part).unwrap(), b"still not audio");
        assert_eq!(
            dir_entries(dir.path()),
            vec![
                "05 - Instant Crush.flac.part",
                "garbage.flac",
                "garbage.flac.part"
            ]
        );
    }

    #[test]
    fn load_read_failure_returns_error_without_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("downloads.json");
        let corrupt_path = dir.path().join("downloads.json.corrupt");

        let valid_payload = b"{\"entries\":{}}";
        std::fs::write(&index_path, valid_payload).unwrap();
        let err = DownloadIndex::load_with(&index_path, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "index locked by another process",
            ))
        })
        .unwrap_err();
        assert!(
            matches!(
                &err,
                DownloadLoadError::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied
            ),
            "read failure must surface as Io error, got {err:?}"
        );
        assert_eq!(std::fs::read(&index_path).unwrap(), valid_payload);
        assert!(!corrupt_path.exists(), "read failure must never quarantine");
        assert!(temp_leftovers(dir.path()).is_empty());

        // Even a payload that would be corrupt once read must not be moved when
        // the read itself failed: only confirmed-invalid bytes are quarantined.
        let corrupt_payload = b"{truncated";
        std::fs::write(&index_path, corrupt_payload).unwrap();
        let err = DownloadIndex::load_with(&index_path, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "index locked by another process",
            ))
        })
        .unwrap_err();
        assert!(matches!(err, DownloadLoadError::Io(_)));
        assert_eq!(std::fs::read(&index_path).unwrap(), corrupt_payload);
        assert!(!corrupt_path.exists());

        // Once readable again, a valid index loads and invalid bytes quarantine.
        std::fs::write(&index_path, valid_payload).unwrap();
        assert!(DownloadIndex::load(&index_path).unwrap().entries.is_empty());
        std::fs::write(&index_path, corrupt_payload).unwrap();
        assert!(DownloadIndex::load(&index_path).unwrap().entries.is_empty());
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), corrupt_payload);
    }

    #[test]
    fn load_busy_operation_lock_does_not_quarantine_or_return_empty() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("downloads.json");
        let corrupt_path = dir.path().join("downloads.json.corrupt");
        let payload = b"{not json yet";
        std::fs::write(&index_path, payload).unwrap();

        let held = IndexOpLock::try_acquire(&index_path).unwrap();
        let err = DownloadIndex::load(&index_path).unwrap_err();
        assert!(
            matches!(err, DownloadLoadError::Busy),
            "expected Busy, got {err:?}"
        );
        assert_eq!(std::fs::read(&index_path).unwrap(), payload);
        assert!(!corrupt_path.exists(), "busy load must not quarantine");
        drop(held);

        // With the operation lock free, the confirmed-invalid bytes quarantine.
        let loaded = DownloadIndex::load(&index_path).unwrap();
        assert!(loaded.entries.is_empty());
        assert!(!index_path.exists());
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), payload);
    }

    #[test]
    fn downloads_lock_second_acquire_is_busy_and_load_save_use_operation_lock() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("downloads.json");
        assert_eq!(
            operation_lock_path(&index_path),
            dir.path().join("downloads.json.lock")
        );
        assert_eq!(
            worker_lock_path(&index_path),
            dir.path().join("downloads.json.worker.lock")
        );

        let first = DownloadsLock::try_acquire(&index_path).unwrap();
        let second = DownloadsLock::try_acquire(&index_path);
        assert!(
            matches!(second, Err(DownloadsLockError::Busy)),
            "a second worker ownership lock must be rejected as Busy"
        );

        // Holding the worker ownership lock does not block its own short-lived
        // operation lock used by load/save.
        let mut index = DownloadIndex::default();
        index.insert(entry(1, &dir.path().join("music"), "A/01 - One.flac"));
        index.save(&index_path).unwrap();
        assert_eq!(
            DownloadIndex::load(&index_path).unwrap().entries,
            index.entries
        );
        assert!(worker_lock_path(&index_path).is_file());
        assert!(operation_lock_path(&index_path).is_file());
        assert!(temp_leftovers(dir.path()).is_empty());

        drop(first);
        let reacquired = DownloadsLock::try_acquire(&index_path).unwrap();
        drop(reacquired);
    }

    #[test]
    fn save_busy_does_not_overwrite_or_leave_temps() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("downloads.json");
        let first = DownloadIndex::default();
        first.save(&index_path).unwrap();
        let before = std::fs::read(&index_path).unwrap();

        let mut other = DownloadIndex::default();
        other.insert(entry(1, &dir.path().join("music"), "A/01 - One.flac"));
        let held = IndexOpLock::try_acquire(&index_path).unwrap();
        let err = other.save(&index_path).unwrap_err();
        assert!(
            err.downcast_ref::<DownloadsLockError>()
                .is_some_and(|lock_err| matches!(lock_err, DownloadsLockError::Busy)),
            "expected Busy from save, got {err:?}"
        );
        assert_eq!(std::fs::read(&index_path).unwrap(), before);
        assert!(temp_leftovers(dir.path()).is_empty());
        drop(held);

        other.save(&index_path).unwrap();
        assert_eq!(
            DownloadIndex::load(&index_path).unwrap().entries,
            other.entries
        );
        assert!(temp_leftovers(dir.path()).is_empty());
    }

    #[test]
    fn concurrent_index_saves_are_serialized_valid_and_leave_no_temps() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("downloads.json");
        let music = dir.path().join("music");
        let index_a = {
            let mut index = DownloadIndex::default();
            index.insert(entry(1, &music, "A/01 - Uno.flac"));
            index
        };
        let index_b = {
            let mut index = DownloadIndex::default();
            index.insert(entry(2, &music, "B/02 - Dos.flac"));
            index
        };
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for index in [index_a.clone(), index_b.clone()] {
            let barrier = barrier.clone();
            let index_path = index_path.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..5_000 {
                    match index.save(&index_path) {
                        Ok(()) => return true,
                        Err(err)
                            if err.downcast_ref::<DownloadsLockError>().is_some_and(
                                |lock_err| matches!(lock_err, DownloadsLockError::Busy),
                            ) =>
                        {
                            std::thread::yield_now();
                        }
                        Err(err) => panic!("unexpected save error: {err:?}"),
                    }
                }
                false
            }));
        }
        for handle in handles {
            assert!(
                handle.join().unwrap(),
                "save should succeed once the operation lock is free"
            );
        }

        let loaded = DownloadIndex::load(&index_path).unwrap();
        assert!(
            loaded.entries == index_a.entries || loaded.entries == index_b.entries,
            "last writer must win with a complete snapshot: {:?}",
            loaded.entries.keys().collect::<Vec<_>>()
        );
        assert!(temp_leftovers(dir.path()).is_empty());
        assert!(!dir.path().join("downloads.json.tmp").exists());
    }

    #[test]
    fn unique_temp_files_preserve_extension_and_never_use_fixed_names() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("song.flac");
        std::fs::write(&target, b"x").unwrap();

        let (tag_a, file_a) = create_unique_temp_file(&target, "tag", true).unwrap();
        let (tag_b, file_b) = create_unique_temp_file(&target, "tag", true).unwrap();
        drop(file_a);
        drop(file_b);
        assert_ne!(tag_a, tag_b);
        assert_eq!(tag_a.parent(), target.parent());
        assert_eq!(tag_b.parent(), target.parent());
        for tmp in [&tag_a, &tag_b] {
            let name = tmp.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.starts_with("song.tag-"), "{name}");
            assert!(name.ends_with(".flac"), "{name}");
            assert_eq!(std::fs::metadata(tmp).unwrap().len(), 0);
        }

        let (save_tmp, save_file) = create_unique_temp_file(&target, "save", false).unwrap();
        drop(save_file);
        let save_name = save_tmp.file_name().unwrap().to_string_lossy().into_owned();
        assert!(save_name.starts_with("song.flac.save-"), "{save_name}");
        assert!(save_name.ends_with(".tmp"), "{save_name}");

        assert!(!dir.path().join("song.flac.tmp").exists());
        assert_eq!(temp_leftovers(dir.path()).len(), 3);
        for tmp in [tag_a, tag_b, save_tmp] {
            std::fs::remove_file(tmp).unwrap();
        }
    }

    #[test]
    fn prune_missing_retains_entries_when_metadata_access_fails() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let present = base.join("present.flac");
        let directory = base.join("folder.flac");
        let absent = base.join("absent.flac");
        write_file(&present, b"audio");
        std::fs::create_dir_all(&directory).unwrap();

        assert_eq!(
            classify_prune_result(std::fs::metadata(&present)),
            PruneDecision::Keep
        );
        assert_eq!(
            classify_prune_result(std::fs::metadata(&directory)),
            PruneDecision::Remove
        );
        assert_eq!(
            classify_prune_result(std::fs::metadata(&absent)),
            PruneDecision::Remove
        );
        assert_eq!(
            classify_prune_result(Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied"
            ))),
            PruneDecision::Keep
        );
        assert_eq!(
            classify_prune_result(Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "transient"
            ))),
            PruneDecision::Keep
        );

        let root = base.join("root");
        let e_present = entry(1, &root, "present.flac");
        let e_absent = entry(2, &root, "absent.flac");
        let e_dir = entry(3, &root, "folder.flac");
        let e_denied = entry(4, &root, "denied.flac");
        write_file(&e_present.absolute_path(), b"audio");
        std::fs::create_dir_all(e_dir.absolute_path()).unwrap();
        write_file(&e_denied.absolute_path(), b"denied audio");
        let mut index = DownloadIndex::default();
        for e in [&e_present, &e_absent, &e_dir, &e_denied] {
            index.insert(e.clone());
        }
        let denied_abs = e_denied.absolute_path();
        let removed = index.prune_missing_with(|path| {
            if path == denied_abs {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "sharing violation",
                ))
            } else {
                std::fs::metadata(path)
            }
        });
        assert_eq!(removed, vec![2, 3]);
        assert_eq!(
            index.entries.keys().copied().collect::<Vec<_>>(),
            vec![1, 4]
        );
    }

    #[test]
    fn prune_missing_retains_entries_under_unavailable_roots_across_save() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root_ok = base.join("ok-root");
        let root_unplugged = base.join("unplugged-drive");

        let e_ok = entry(10, &root_ok, "ok.flac");
        let e_gone = entry(11, &root_ok, "gone.flac");
        let e_drive = entry(12, &root_unplugged, "Artist/Album/12 - Drive.flac");
        write_file(&e_ok.absolute_path(), b"ok");
        write_file(&e_drive.absolute_path(), b"on drive");

        let mut index = DownloadIndex::default();
        for e in [&e_ok, &e_gone, &e_drive] {
            index.insert(e.clone());
        }
        let unplugged_root = root_unplugged.clone();
        let removed = index.prune_missing_with(|path| {
            if path.starts_with(&unplugged_root) {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "drive not ready",
                ))
            } else {
                std::fs::metadata(path)
            }
        });
        assert_eq!(removed, vec![11], "only confirmed-absent file is pruned");
        assert_eq!(
            index.entries.keys().copied().collect::<Vec<_>>(),
            vec![10, 12]
        );

        let index_path = base.join("config").join("downloads.json");
        index.save(&index_path).unwrap();
        let mut reloaded = DownloadIndex::load(&index_path).unwrap();
        assert_eq!(reloaded.get(10), Some(&e_ok));
        assert_eq!(
            reloaded.get(12),
            Some(&e_drive),
            "unavailable-root entry must survive save/load"
        );

        // After access recovers, both files are found and kept.
        assert!(reloaded.prune_missing().is_empty());
        assert_eq!(
            reloaded.entries.keys().copied().collect::<Vec<_>>(),
            vec![10, 12]
        );
    }

    #[test]
    fn write_tags_save_failure_leaves_original_untouched_and_cleans_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("song.flac");
        write_minimal_flac(&path);
        let original = std::fs::read(&path).unwrap();

        let temp_seen = std::cell::RefCell::new(None);
        let err = write_tags_with(
            &path,
            |copy| {
                *temp_seen.borrow_mut() = Some(copy.to_path_buf());
                std::fs::write(copy, b"partial tag output that must never be published")?;
                anyhow::bail!("fallo simulado al guardar etiquetas");
            },
            |tmp, dest| std::fs::rename(tmp, dest),
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("etiquetas"),
            "error context should mention tag save: {err}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "original audio must be byte-for-byte intact after a failed tag save"
        );
        assert_eq!(dir_entries(dir.path()), vec!["song.flac"]);

        let temp = temp_seen.into_inner().expect("save seam saw temp copy");
        assert_ne!(temp, path);
        assert_eq!(temp.parent(), path.parent());
        assert!(!temp.exists(), "temp copy must be removed on failure");
        let temp_name = temp.file_name().unwrap().to_string_lossy().into_owned();
        assert!(temp_name.starts_with("song.tag-"), "{temp_name}");
        assert!(temp_name.ends_with(".flac"), "{temp_name}");
    }

    #[test]
    fn write_tags_replace_failure_leaves_original_untouched_and_cleans_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("song.flac");
        write_minimal_flac(&path);
        let original = std::fs::read(&path).unwrap();
        let track = sample_track();

        let err = write_tags_with(
            &path,
            |copy| save_tags_into_file(copy, &track, None),
            |_tmp, _dest| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "reemplazo simulado denegado",
                ))
            },
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("publicar"),
            "error context should mention publication: {err}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "original audio must be intact when publication fails"
        );
        assert_eq!(dir_entries(dir.path()), vec!["song.flac"]);
    }

    #[test]
    fn reserve_target_path_reserves_distinct_staging_and_target_paths() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("config").join("downloads.json");
        let lock = test_downloads_lock(&index_path);
        let root = dir.path().join("music");
        let rel = PathBuf::from("Artist")
            .join("Album")
            .join("01 - Title.flac");
        let folder = root.join("Artist").join("Album");

        let (target1, part1) = lock.reserve_target_path(&root, &rel, 42).unwrap();
        assert_eq!(target1, folder.join("01 - Title.flac"));
        assert_eq!(part1, folder.join("01 - Title.flac.part"));
        assert!(!target1.exists());
        assert!(part1.is_file(), "reserved .part exists exclusively");
        assert_eq!(std::fs::metadata(&part1).unwrap().len(), 0);

        // Existing `.part` blocks the candidate even without a final target.
        let (target2, part2) = lock.reserve_target_path(&root, &rel, 42).unwrap();
        assert_eq!(target2, folder.join("01 - Title (42).flac"));
        assert_eq!(part2, folder.join("01 - Title (42).flac.part"));
        assert!(part2.is_file());
        assert_ne!(target1, target2);
        assert_ne!(part1, part2);

        // Existing final destination blocks its slot; occupied `.part` blocks next.
        write_file(&target1, b"published");
        let (target3, part3) = lock.reserve_target_path(&root, &rel, 42).unwrap();
        assert_eq!(target3, folder.join("01 - Title (42-2).flac"));
        assert_eq!(part3, folder.join("01 - Title (42-2).flac.part"));
        assert!(part3.is_file());
        assert!(!target3.exists());

        // Publishing (part -> target) keeps all previously claimed names busy.
        std::fs::rename(&part3, &target3).unwrap();
        let (target4, part4) = lock.reserve_target_path(&root, &rel, 42).unwrap();
        assert_eq!(target4, folder.join("01 - Title (42-3).flac"));
        assert_eq!(part4, folder.join("01 - Title (42-3).flac.part"));
        assert!(part4.is_file());

        // Names without an extension still get a suffixed sibling.
        let raw_rel = PathBuf::from("raw").join("song");
        let (raw_target, raw_part) = lock.reserve_target_path(&root, &raw_rel, 7).unwrap();
        assert_eq!(raw_target, root.join("raw").join("song"));
        assert_eq!(raw_part, root.join("raw").join("song.part"));
        assert!(raw_part.is_file());
        let (raw_target2, raw_part2) = lock.reserve_target_path(&root, &raw_rel, 7).unwrap();
        assert_eq!(raw_target2, root.join("raw").join("song (7)"));
        assert_eq!(raw_part2, root.join("raw").join("song (7).part"));
        assert!(raw_part2.is_file());

        // Every reservation is recorded in the profile journal with its proof.
        let journal = read_test_journal(&parts_journal_path(&index_path));
        assert_eq!(journal.reservations.len(), 6);
        for (token, reservation) in &journal.reservations {
            assert_eq!(token, &reservation.token);
            assert_eq!(reservation.part, part_path(&reservation.target));
        }
        assert!(
            journal
                .reservations
                .values()
                .any(|r| r.target == target1 && r.track_id == 42)
        );
        assert!(
            journal
                .reservations
                .values()
                .any(|r| r.target == raw_target2 && r.track_id == 7)
        );
    }

    #[test]
    fn reserve_target_path_concurrent_jobs_get_distinct_paths() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("config").join("downloads.json");
        let lock = test_downloads_lock(&index_path);
        let root = dir.path().to_path_buf().join("music");
        let rel = PathBuf::from("Same").join("01 - Collision.flac");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let results: Vec<(PathBuf, PathBuf)> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..4 {
                let root = &root;
                let rel = &rel;
                let lock = &lock;
                let barrier = barrier.clone();
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    lock.reserve_target_path(root, rel, 9).unwrap()
                }));
            }
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        let targets: BTreeSet<PathBuf> = results.iter().map(|(target, _)| target.clone()).collect();
        let parts: BTreeSet<PathBuf> = results.iter().map(|(_, part)| part.clone()).collect();
        assert_eq!(targets.len(), results.len(), "targets must be distinct");
        assert_eq!(parts.len(), results.len(), "staging paths must be distinct");
        for (target, part) in &results {
            assert_ne!(target, part);
            assert!(!target.exists());
            assert!(part.is_file(), "reserved part must exist");
            assert_eq!(std::fs::metadata(part).unwrap().len(), 0);
            assert_eq!(part_path(target), *part);
        }
        let journal = read_test_journal(&parts_journal_path(&index_path));
        assert_eq!(journal.reservations.len(), 4);
    }

    #[test]
    fn reserve_target_path_reports_exhaustion_io_errors_and_invalid_paths() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("config").join("downloads.json");
        let lock = test_downloads_lock(&index_path);
        let root = dir.path().join("music");
        let rel = PathBuf::from("A").join("01 - Song.flac");

        let err = lock
            .reserve_target_path_with(&root, &rel, 5, 3, |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "occupied",
                ))
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("no se encontró un destino libre"),
            "unexpected error: {err}"
        );

        let err = lock
            .reserve_target_path_with(&root, &rel, 5, MAX_COLLISION_ATTEMPTS, |part| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("denied {}", part.display()),
                ))
            })
            .unwrap_err();
        assert!(err.to_string().contains("no se pudo reservar"), "{err}");
        assert!(format!("{err:#}").contains("denied"));

        assert!(lock.reserve_target_path(&root, Path::new(""), 5).is_err());

        let blocked_root = dir.path().join("blocked-root");
        std::fs::write(&blocked_root, b"file").unwrap();
        assert!(
            lock.reserve_target_path_with(&blocked_root, &rel, 5, 1, create_reserved_part)
                .is_err()
        );
        assert_eq!(std::fs::read(&blocked_root).unwrap(), b"file");
        assert!(!parts_journal_path(&index_path).exists());
    }

    #[test]
    fn reserve_target_path_rechecks_final_after_acquiring_staging() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("config").join("downloads.json");
        let lock = test_downloads_lock(&index_path);
        let root = dir.path().join("music");
        let rel = PathBuf::from("Artist")
            .join("Album")
            .join("01 - Title.flac");
        let folder = root.join("Artist").join("Album");
        let base_target = folder.join("01 - Title.flac");
        let base_part = folder.join("01 - Title.flac.part");

        let hook_calls: std::cell::RefCell<Vec<(PathBuf, PathBuf)>> =
            std::cell::RefCell::new(Vec::new());
        let (target, part) = lock
            .reserve_target_path_hooked(
                &root,
                &rel,
                42,
                MAX_COLLISION_ATTEMPTS,
                create_reserved_part,
                |path| std::fs::metadata(path),
                |seen_target, seen_part| {
                    let first_call = {
                        let mut calls = hook_calls.borrow_mut();
                        calls.push((seen_target.to_path_buf(), seen_part.to_path_buf()));
                        calls.len() == 1
                    };
                    if first_call {
                        // Another job publishes its completed download between
                        // our initial check and the post-acquire recheck. Its
                        // `.part` vanished via rename, which is why our
                        // `create_new` on the same base staging path succeeded.
                        std::fs::write(seen_target, b"other job completed audio").unwrap();
                    }
                },
            )
            .unwrap();

        assert_eq!(target, folder.join("01 - Title (42).flac"));
        assert_eq!(part, folder.join("01 - Title (42).flac.part"));
        let calls = hook_calls.into_inner();
        assert_eq!(
            calls.len(),
            2,
            "base candidate and suffixed candidate tried"
        );
        assert_eq!(calls[0], (base_target.clone(), base_part.clone()));
        assert_eq!(calls[1], (target.clone(), part.clone()));

        assert!(
            !base_part.exists(),
            "the losing reservation's own staging part must be removed"
        );
        assert_eq!(
            std::fs::read(&base_target).unwrap(),
            b"other job completed audio",
            "the other job's published final file must not be replaced"
        );
        assert!(part.is_file());
        assert!(!target.exists());
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 0);

        let journal = read_test_journal(&parts_journal_path(&index_path));
        assert_eq!(journal.reservations.len(), 1);
        let entry = journal.reservations.values().next().unwrap();
        assert_eq!(entry.target, target);
        assert_eq!(entry.part, part);
        assert_eq!(entry.track_id, 42);
    }

    #[test]
    fn reserve_target_path_post_acquire_inspection_error_removes_part() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("config").join("downloads.json");
        let lock = test_downloads_lock(&index_path);
        let root = dir.path().join("music");
        let rel = PathBuf::from("Artist")
            .join("Album")
            .join("01 - Title.flac");
        let base_part = root
            .join("Artist")
            .join("Album")
            .join("01 - Title.flac.part");
        let base_target = root.join("Artist").join("Album").join("01 - Title.flac");

        let inspections = std::cell::Cell::new(0usize);
        let err = lock
            .reserve_target_path_hooked(
                &root,
                &rel,
                7,
                4,
                create_reserved_part,
                |_path| {
                    let call = inspections.get();
                    inspections.set(call + 1);
                    if call == 0 {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "absent initially",
                        ))
                    } else {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "inspection denied after acquire",
                        ))
                    }
                },
                |_, _| {},
            )
            .unwrap_err();
        assert_eq!(inspections.get(), 2);
        assert!(err.to_string().contains("no se pudo comprobar"), "{err}");
        assert!(format!("{err:#}").contains("inspection denied after acquire"));
        assert!(
            !base_part.exists(),
            "owned part must be removed when the post-acquire inspection fails"
        );
        assert!(!base_target.exists());
        assert!(
            !parts_journal_path(&index_path).exists(),
            "failed reservation must not be journaled"
        );
    }

    #[test]
    fn load_returns_error_when_quarantine_fails_and_preserves_corrupt_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("downloads.json");
        let corrupt_path = dir.path().join("downloads.json.corrupt");
        let payload = b"{corrupt bytes that must survive";
        std::fs::write(&index_path, payload).unwrap();
        // Unusable quarantine destination: a directory with content.
        std::fs::create_dir_all(&corrupt_path).unwrap();
        let keep = corrupt_path.join("keep.txt");
        std::fs::write(&keep, b"keep").unwrap();

        for _ in 0..2 {
            let err = DownloadIndex::load(&index_path).unwrap_err();
            assert!(
                matches!(err, DownloadLoadError::Quarantine),
                "expected Quarantine error, got {err:?}"
            );
            assert_eq!(
                std::fs::read(&index_path).unwrap(),
                payload,
                "corrupt index bytes must remain intact when quarantine fails"
            );
            assert!(corrupt_path.is_dir());
            assert!(keep.is_file());
        }
        assert!(temp_leftovers(dir.path()).is_empty());
    }

    #[test]
    fn refresh_reserved_part_transfers_ownership_after_tag_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root = base.join("root");
        let index_path = base.join("config").join("downloads.json");
        let journal_path = parts_journal_path(&index_path);
        let lock = test_downloads_lock(&index_path);
        let (target, part) = lock
            .reserve_target_path(&root, Path::new("A/01 - Tagged.flac"), 9)
            .unwrap();
        write_file(&part, b"audio-before-tag");
        let original_identity = file_identity_at(&part).unwrap().unwrap();

        // Simulate `write_tags`: a unique sibling copy replaces `part` via
        // rename, so the on-disk file identity changes.
        let temp = part.with_file_name("01 - Tagged.flac.tag-replacement.flac");
        write_file(&temp, b"tagged-audio");
        std::fs::rename(&temp, &part).unwrap();
        assert_eq!(std::fs::read(&part).unwrap(), b"tagged-audio");
        let replaced_identity = file_identity_at(&part).unwrap().unwrap();
        assert_ne!(
            original_identity, replaced_identity,
            "test setup requires a replacement file identity"
        );

        // Existing contract: without a refreshed proof, cleanup retains the
        // replaced file and its journal entry untouched.
        assert!(lock.cleanup_orphan_parts().is_empty());
        assert!(part.is_file());
        assert_eq!(read_test_journal(&journal_path).reservations.len(), 1);

        // Refresh records the replacement identity for the existing reservation.
        lock.refresh_reserved_part(&part).unwrap();
        let journal = read_test_journal(&journal_path);
        assert_eq!(journal.reservations.len(), 1);
        let reservation = journal.reservations.values().next().unwrap();
        assert_eq!(reservation.part, part);
        assert_eq!(reservation.target, target);
        assert_eq!(reservation.track_id, 9);
        assert_eq!(reservation.identity, replaced_identity);
        assert_eq!(
            &reservation.token,
            journal.reservations.keys().next().unwrap(),
            "reservation token/key consistency is preserved"
        );

        // Crash before publication: drop the ownership lock (simulated crash)
        // and reacquire it; startup cleanup removes the refreshed staging file.
        drop(lock);
        let lock = test_downloads_lock(&index_path);
        assert_eq!(lock.cleanup_orphan_parts(), vec![part.clone()]);
        assert!(!part.exists());
        assert!(!target.exists(), "cleanup never touches the final target");
        assert!(
            !journal_path.exists(),
            "journal entry dropped with the part"
        );
    }

    #[test]
    fn refresh_reserved_part_refuses_unreserved_foreign_and_missing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root = base.join("root");
        let index_path = base.join("config").join("downloads.json");
        let journal_path = parts_journal_path(&index_path);
        let lock = test_downloads_lock(&index_path);

        // No journal at all: nothing can be refreshed and nothing is created.
        let foreign = root.join("foreign.flac.part");
        write_file(&foreign, b"foreign");
        assert!(lock.refresh_reserved_part(&foreign).is_err());
        assert_eq!(std::fs::read(&foreign).unwrap(), b"foreign");
        assert!(!journal_path.exists());
        assert!(!parts_journal_path(&index_path).exists());

        let (target, part) = lock
            .reserve_target_path(&root, Path::new("A/01 - Owned.flac"), 4)
            .unwrap();
        let before = std::fs::read(&journal_path).unwrap();

        // Foreign .part, the final target, another unrelated .part and a
        // missing path are all refused without changing the journal or files.
        assert!(lock.refresh_reserved_part(&foreign).is_err());
        assert!(lock.refresh_reserved_part(&target).is_err());
        let other_part = root.join("A").join("other.flac.part");
        write_file(&other_part, b"other");
        assert!(lock.refresh_reserved_part(&other_part).is_err());
        let missing = root.join("A").join("missing.flac.part");
        assert!(lock.refresh_reserved_part(&missing).is_err());
        assert_eq!(std::fs::read(&journal_path).unwrap(), before);
        assert_eq!(std::fs::read(&foreign).unwrap(), b"foreign");
        assert_eq!(std::fs::read(&other_part).unwrap(), b"other");
        assert_eq!(std::fs::read(&part).unwrap().len(), 0);

        // A directory at the reserved part path is not an owned regular file.
        std::fs::remove_file(&part).unwrap();
        std::fs::create_dir_all(&part).unwrap();
        assert!(lock.refresh_reserved_part(&part).is_err());
        assert_eq!(std::fs::read(&journal_path).unwrap(), before);
        assert!(part.is_dir());
    }
}
