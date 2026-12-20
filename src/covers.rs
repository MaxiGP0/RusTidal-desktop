//! Cover art disk cache and background download worker.
//!
//! [`CoverCache::get`] is a non-blocking cache lookup: a hit returns the file
//! on disk, a miss queues a single deduplicated download on a background
//! thread (current-thread Tokio runtime, at most [`MAX_CONCURRENT_FETCHES`]
//! concurrent requests) and returns `None`. When a download finishes the
//! worker writes the image atomically and calls `request_repaint()` so the next
//! frame picks up the cached file.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Context;
use tokio::sync::{Semaphore, mpsc};

use crate::api::cover_art_url;

/// Maximum number of simultaneous cover downloads in the worker.
pub const MAX_CONCURRENT_FETCHES: usize = 6;

/// Maximum accepted cover payload size in bytes: 4 MiB.
///
/// TIDAL's 640 px JPEG covers are typically well under 200 KiB, so 4 MiB
/// leaves generous headroom for larger artwork while bounding transient
/// worker memory (at most six concurrent downloads) and the bytes read on the
/// UI thread for a cache hit.
pub const MAX_COVER_BYTES: u64 = 4 * 1024 * 1024;

/// Disk-usage budget for the cover cache: 128 MiB.
///
/// After every successful download the oldest files (by modification time)
/// are evicted until the cache fits this budget again.
pub const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;

/// Network timeouts for a single cover download so a stuck connection never
/// pins a worker slot forever.
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest readable prefix kept from the cover identifier or URL tail.
const READABLE_PREFIX_MAX: usize = 24;

/// Maximum accepted width or height of a cover image in pixels. TIDAL serves
/// at most 1280 px artwork; 2048 leaves headroom while capping one decoded RGBA
/// frame at 16 MiB (guards against decompression bombs).
const MAX_COVER_DIMENSION: u32 = 2048;

/// Decoder allocation budget while validating one cover image.
const DECODE_MAX_ALLOC_BYTES: u64 = 32 * 1024 * 1024;

/// Monotonic sequence used to build per-write staging file names.
static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Requested cover resolution. Tidal's CDN serves 320 px thumbnails and
/// 640 px large artwork.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverSize {
    Thumb,
    /// 640 px artwork for detail headers/grids (wired by the library views).
    #[allow(dead_code)]
    Large,
}

impl CoverSize {
    pub fn px(self) -> u32 {
        match self {
            Self::Thumb => 320,
            Self::Large => 640,
        }
    }
}

/// Stable, filename-safe cache name for `cover` at `size`.
///
/// Layout: `<readable-tail>-<px>-<fnv1a64>.jpg`. The readable tail comes from
/// the dashed image id or the last path segment of a URL (query/fragment are
/// dropped first so signed URL parameters never reach a file name); the hash
/// covers the full identifier plus the target size, so distinct covers/sizes
/// cannot collide and the same input maps to the same file across runs.
pub fn cache_file_name(cover: &str, size: CoverSize) -> String {
    let px = size.px();
    let readable = readable_prefix(cover);
    let hash = cover_hash(cover.trim(), px);
    format!("{readable}-{px}-{hash:016x}.jpg")
}

/// Sanitized, length-bounded readable part of the cache file name.
fn readable_prefix(cover: &str) -> String {
    let trimmed = cover.trim();
    // Never let query strings or fragments (possibly signed tokens) become
    // part of a readable file name.
    let without_query = trimmed.split(['?', '#']).next().unwrap_or("");
    let without_trailing = without_query.trim_end_matches(['/', '\\']);
    let tail = without_trailing.rsplit(['/', '\\']).next().unwrap_or("");
    let stem = strip_image_extension(tail).unwrap_or(tail);
    let mut prefix: String = stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(READABLE_PREFIX_MAX)
        .collect();
    while prefix.ends_with(['-', '_']) {
        prefix.pop();
    }
    if prefix.is_empty() {
        prefix.push_str("cover");
    }
    prefix
}

/// Case-insensitive removal of a known image extension without slicing
/// through multi-byte UTF-8 characters.
fn strip_image_extension(tail: &str) -> Option<&str> {
    const EXTENSIONS: [&str; 4] = [".jpeg", ".jpg", ".png", ".webp"];
    EXTENSIONS.iter().find_map(|ext| {
        let split = tail.len().checked_sub(ext.len())?;
        if split == 0 {
            return None;
        }
        tail.get(split..)
            .filter(|suffix| suffix.eq_ignore_ascii_case(ext))
            .and_then(|_| tail.get(..split))
    })
}

/// Deterministic 64-bit FNV-1a over the cover identifier, a domain separator
/// byte and the target pixel size (little-endian). Unlike `DefaultHasher` this
/// is stable across processes and toolchains.
fn cover_hash(cover: &str, px: u32) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for byte in cover.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(PRIME);
    for byte in px.to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn decode_limits() -> image::Limits {
    // `image::Limits` is `#[non_exhaustive]`, so start from defaults and
    // tighten every bound.
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_COVER_DIMENSION);
    limits.max_image_height = Some(MAX_COVER_DIMENSION);
    limits.max_alloc = Some(DECODE_MAX_ALLOC_BYTES);
    limits
}

/// Raster formats that both this `image` crate build and egui's image loader
/// can decode (Cargo enables `jpeg`, `png` and `webp`).
fn supported_cover_format(format: Option<image::ImageFormat>) -> bool {
    matches!(
        format,
        Some(image::ImageFormat::Jpeg | image::ImageFormat::Png | image::ImageFormat::WebP)
    )
}

/// Cheap structural validation safe to run on the UI thread every frame: the
/// bytes begin with a supported raster header whose dimensions are within
/// bounds. Only the header is parsed; no pixels are decoded.
pub(crate) fn cover_header_valid(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() as u64 > MAX_COVER_BYTES {
        return false;
    }
    let Ok(mut reader) = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()
    else {
        return false;
    };
    if !supported_cover_format(reader.format()) {
        return false;
    }
    reader.limits(decode_limits());
    match reader.into_dimensions() {
        Ok((width, height)) => {
            width > 0 && height > 0 && width <= MAX_COVER_DIMENSION && height <= MAX_COVER_DIMENSION
        }
        Err(_) => false,
    }
}

/// Full decode validation run by the worker before publishing a download (and
/// when accepting another instance's concurrently published target): rejects
/// non-image bodies, truncated/corrupt payloads and decompression bombs.
fn cover_image_valid(bytes: &[u8]) -> bool {
    if !cover_header_valid(bytes) {
        return false;
    }
    let Ok(mut reader) = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()
    else {
        return false;
    };
    if !supported_cover_format(reader.format()) {
        return false;
    }
    reader.limits(decode_limits());
    reader.decode().is_ok()
}

/// Reads at most `max` bytes from `path`. Rejects non-files and files whose
/// metadata length exceeds `max`, and still caps the actual read so a file
/// growing concurrently can never be buffered without bound.
fn read_bounded_file(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    Ok(bytes)
}

/// Reads a cached cover from disk with a hard [`MAX_COVER_BYTES`] bound.
pub(crate) fn read_cached_cover(path: &Path) -> std::io::Result<Vec<u8>> {
    read_bounded_file(path, MAX_COVER_BYTES)
}

struct FetchJob {
    cover: String,
    size: CoverSize,
    path: PathBuf,
    /// Cache file name: pending-set key and safe log label.
    name: String,
}

type SharedPending = Arc<Mutex<HashSet<String>>>;

/// Disk-backed cover cache with a background download worker.
///
/// Dropping the cache closes the job channel and joins the worker thread; the
/// worker tears its runtime down without waiting for blocking pool work, so
/// shutdown never blocks on a stalled resolver or in-flight request.
pub struct CoverCache {
    dir: PathBuf,
    pending: SharedPending,
    tx: Option<mpsc::UnboundedSender<FetchJob>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl CoverCache {
    /// Creates `cache_dir` (best effort) and spawns the background fetch
    /// worker. `ctx` is only used to request a repaint after a download lands.
    pub fn new(cache_dir: PathBuf, ctx: egui::Context) -> Self {
        Self::new_with_max_bytes(cache_dir, ctx, MAX_CACHE_BYTES)
    }

    /// Test hook: same as [`new`](Self::new) with a custom disk budget so cache
    /// pruning can be exercised without writing [`MAX_CACHE_BYTES`] of data.
    fn new_with_max_bytes(cache_dir: PathBuf, ctx: egui::Context, max_cache_bytes: u64) -> Self {
        if let Err(err) = std::fs::create_dir_all(&cache_dir) {
            tracing::warn!(
                "no se pudo crear la carpeta de portadas {}: {err}",
                cache_dir.display()
            );
        }
        let pending: SharedPending = Arc::new(Mutex::new(HashSet::new()));
        let (tx, rx) = mpsc::unbounded_channel();
        let dir = Arc::new(cache_dir.clone());
        let spawned = {
            let pending = pending.clone();
            std::thread::Builder::new()
                .name("cover-cache".to_owned())
                .spawn(move || run_worker(rx, ctx, pending, dir, max_cache_bytes))
        };
        let (tx, worker) = match spawned {
            Ok(handle) => (Some(tx), Some(handle)),
            Err(err) => {
                tracing::warn!("no se pudo iniciar el worker de portadas: {err}");
                (None, None)
            }
        };
        Self {
            dir: cache_dir,
            pending,
            tx,
            worker,
        }
    }

    /// Returns the cached file for `cover` at `size` when it exists on disk.
    ///
    /// On a miss the download is queued once (deduplicated across concurrent
    /// callers and frames) and `None` is returned; the worker repaints when the
    /// file is ready. Blank identifiers never queue anything.
    pub fn get(&self, cover: &str, size: CoverSize) -> Option<PathBuf> {
        let cover = cover.trim();
        if cover.is_empty() {
            return None;
        }
        let path = self.cover_path(cover, size);
        if path.is_file() {
            return Some(path);
        }
        let name = cache_file_name(cover, size);
        {
            let mut pending = pending_guard(&self.pending);
            if !pending.insert(name.clone()) {
                return None;
            }
            // The worker writes the file before removing the pending key. If a
            // download finished between our stat above and this insert, the
            // file already exists: serve it instead of queueing a redundant
            // fetch.
            if path.is_file() {
                pending.remove(&name);
                return Some(path);
            }
        }
        let job = FetchJob {
            cover: cover.to_owned(),
            size,
            path,
            name: name.clone(),
        };
        let sent = self.tx.as_ref().is_some_and(|tx| tx.send(job).is_ok());
        if !sent {
            pending_guard(&self.pending).remove(&name);
            tracing::debug!("el worker de portadas no está disponible");
        }
        None
    }

    /// Removes the cached file for `cover` at `size` (if present) so the next
    /// [`get`](Self::get) queues a fresh download. Pending/in-flight downloads
    /// are left untouched, so deduplication still holds. Used by the UI when a
    /// cached entry is unreadable, oversized, or fails image validation or
    /// decoding.
    pub fn invalidate(&self, cover: &str, size: CoverSize) {
        let cover = cover.trim();
        if cover.is_empty() {
            return;
        }
        let name = cache_file_name(cover, size);
        let path = self.dir.join(&name);
        match std::fs::remove_file(&path) {
            Ok(()) => tracing::debug!("portada inválida descartada: {name}"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => tracing::debug!("no se pudo descartar la portada {name}: {err}"),
        }
    }

    #[allow(dead_code)] // Used by the Settings view cache summary (Task 20).
    pub fn cache_dir(&self) -> &Path {
        &self.dir
    }

    /// Recursive sum of the sizes of all files under the cache directory.
    /// Missing or unreadable entries contribute zero; never panics.
    #[allow(dead_code)] // Shown by the Settings view (Task 20).
    pub fn cache_size_bytes(&self) -> u64 {
        let mut total: u64 = 0;
        let mut stack = vec![self.dir.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    stack.push(entry.path());
                } else if file_type.is_file()
                    && let Ok(meta) = entry.metadata()
                {
                    total = total.saturating_add(meta.len());
                }
            }
        }
        total
    }

    /// Deletes every cached file under the cache directory (including stray
    /// subdirectories) while keeping the directory itself. In-flight downloads
    /// are not cancelled and may repopulate their file when they finish.
    #[allow(dead_code)] // "Clear cache" action in Settings (Task 20).
    pub fn clear(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("no se pudo crear la carpeta {}", self.dir.display()))?;
        let entries = std::fs::read_dir(&self.dir)
            .with_context(|| format!("no se pudo leer la carpeta {}", self.dir.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| {
                format!("no se pudo leer una entrada de {}", self.dir.display())
            })?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .with_context(|| format!("no se pudo inspeccionar {}", path.display()))?;
            let result = if file_type.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            match result {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("no se pudo borrar {}", path.display()));
                }
            }
        }
        Ok(())
    }

    pub fn cover_path(&self, cover: &str, size: CoverSize) -> PathBuf {
        self.dir.join(cache_file_name(cover, size))
    }
}

impl Drop for CoverCache {
    fn drop(&mut self) {
        // Closing the job channel ends the worker's recv loop; the worker then
        // shuts its runtime down in the background so joining it never waits on
        // in-flight requests or blocking resolver work.
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn pending_guard(pending: &SharedPending) -> MutexGuard<'_, HashSet<String>> {
    pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Tears down a finished worker runtime without waiting for blocking pool work.
///
/// `Runtime::drop` waits indefinitely for `spawn_blocking` tasks such as a
/// stalled system DNS lookup started by reqwest's resolver, even after the
/// request was cancelled or timed out. `shutdown_background` cancels async
/// tasks immediately and detaches any running blocking work, so
/// [`CoverCache::drop`] never hangs when the app closes mid-lookup.
fn shutdown_worker_runtime(runtime: tokio::runtime::Runtime) {
    runtime.shutdown_background();
}

/// Staging path for one publication attempt next to `target`:
/// `<target file name>.<pid>.<seq>.tmp`. Unique per write (process + monotonic
/// sequence) so two app instances publishing the same cover never share or
/// clobber each other's temp file.
fn temp_sibling(target: &Path, seq: u64) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{}.tmp", std::process::id(), seq));
    target.with_file_name(name)
}

fn next_temp_sibling(target: &Path) -> PathBuf {
    let seq = NEXT_TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    temp_sibling(target, seq)
}

/// Publishes `bytes` at `target` through a per-write unique temp file in the
/// same directory: write + fsync the temp, then rename it over `target`.
///
/// Only this writer's own staging file is ever removed. Because readers only
/// see renamed temp files, a partially written file is never published. If the
/// rename fails (for example another instance published or holds the target),
/// an existing usable target (bounded, fully decodable image) is accepted and
/// our temp is discarded; otherwise the error is returned.
fn publish_cover_file(target: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("no se pudo crear la carpeta {}", parent.display()))?;
    }
    // Reserve a fresh staging path; `create_new` avoids clobbering a stale temp
    // left by a crashed process that happened to reuse our PID.
    let mut reserved = None;
    for _ in 0..8 {
        let tmp = next_temp_sibling(target);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => {
                reserved = Some((tmp, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("no se pudo crear el temporal {}", tmp.display()));
            }
        }
    }
    let Some((tmp, mut file)) = reserved else {
        anyhow::bail!(
            "no se pudo reservar un temporal único para {}",
            target.display()
        );
    };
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
    match std::fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // Only our own staging file is cleaned up, and never after success.
            let _ = std::fs::remove_file(&tmp);
            if target_is_usable_cover(target) {
                // Another instance already published a complete usable cover.
                Ok(())
            } else {
                Err(anyhow::Error::new(rename_err)
                    .context(format!("no se pudo publicar {}", target.display())))
            }
        }
    }
}

/// True when `target` is a regular, bounded, fully decodable cover image.
fn target_is_usable_cover(target: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(target) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_COVER_BYTES {
        return false;
    }
    let Ok(bytes) = read_bounded_file(target, MAX_COVER_BYTES) else {
        return false;
    };
    cover_image_valid(&bytes)
}

/// Evicts cached cover files (oldest modification time first) until the total
/// size of the regular files directly inside `dir` is at most `max_bytes`.
///
/// `keep` (the cover just published) is never evicted. `.tmp` staging files
/// belong to in-flight publications (possibly in other instances) and are
/// skipped. Races with other instances (already removed files, files that
/// cannot be deleted right now) are ignored so the loop always terminates.
fn prune_cache(dir: &Path, max_bytes: u64, keep: Option<&Path>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut total: u64 = 0;
    let mut candidates: Vec<(std::time::SystemTime, PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let path = entry.path();
        let len = meta.len();
        total = total.saturating_add(len);
        let is_staging = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"));
        if is_staging || keep == Some(path.as_path()) {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        candidates.push((modified, path, len));
    }
    if total <= max_bytes {
        return;
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_modified, path, len) in candidates {
        if total <= max_bytes {
            break;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => total = total.saturating_sub(len),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                total = total.saturating_sub(len);
            }
            Err(_) => {
                // Locked/transient failure: leave it and try the next oldest.
            }
        }
    }
}

/// Worker thread entry point: builds the current-thread Tokio runtime and HTTP
/// client, then dispatches queued jobs onto tasks bounded by a semaphore.
fn run_worker(
    mut rx: mpsc::UnboundedReceiver<FetchJob>,
    ctx: egui::Context,
    pending: SharedPending,
    dir: Arc<PathBuf>,
    max_cache_bytes: u64,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::warn!("no se pudo crear el runtime de portadas: {err}");
            pending_guard(&pending).clear();
            return;
        }
    };
    runtime.block_on(async move {
        let client = match reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
        {
            Ok(client) => client,
            Err(err) => {
                tracing::warn!(
                    "no se pudo crear el cliente HTTP de portadas: {}",
                    err.without_url()
                );
                pending_guard(&pending).clear();
                return;
            }
        };
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES));
        while let Some(job) = rx.recv().await {
            let semaphore = semaphore.clone();
            let client = client.clone();
            let ctx = ctx.clone();
            let pending = pending.clone();
            let dir = dir.clone();
            tokio::spawn(async move {
                let Ok(_permit) = semaphore.acquire_owned().await else {
                    pending_guard(&pending).remove(&job.name);
                    return;
                };
                let stored = fetch_and_store(&client, &job).await;
                // Clear pending on every outcome so a failed fetch is retried
                // by a later `get`; only success changes the rendered UI.
                pending_guard(&pending).remove(&job.name);
                if stored {
                    // Keep disk usage bounded: evict the oldest covers beyond
                    // the budget, never the file just published.
                    prune_cache(&dir, max_cache_bytes, Some(&job.path));
                    ctx.request_repaint();
                }
            });
        }
    });
    // The job channel is closed; finish teardown without awaiting blocking
    // resolver work that may still be running on the blocking pool.
    shutdown_worker_runtime(runtime);
}

/// Downloads `job.cover` via its CDN/full URL and atomically stores a
/// bounded, decodable 2xx image at `job.path`. Logs only the sanitized cache
/// file name and URL-free error text (never query strings or credentials).
async fn fetch_and_store(client: &reqwest::Client, job: &FetchJob) -> bool {
    let url = cover_art_url(&job.cover, job.size.px());
    let mut response = match client.get(&url).send().await {
        Ok(response) => response,
        Err(err) => {
            tracing::debug!(
                "no se pudo descargar la portada {}: {}",
                job.name,
                err.without_url()
            );
            return false;
        }
    };
    let status = response.status();
    if !status.is_success() {
        tracing::debug!(
            "la descarga de la portada {} respondió {}",
            job.name,
            status.as_u16()
        );
        return false;
    }
    // Reject oversized payloads up front when the server declares a length.
    if let Some(len) = response.content_length()
        && len > MAX_COVER_BYTES
    {
        tracing::debug!(
            "la portada {} declara {} bytes y supera el máximo de {} bytes",
            job.name,
            len,
            MAX_COVER_BYTES
        );
        return false;
    }
    // Stream the body with a hard byte cap instead of buffering unbounded.
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if (bytes.len() as u64).saturating_add(chunk.len() as u64) > MAX_COVER_BYTES {
                    tracing::debug!(
                        "la portada {} supera el tamaño máximo de {} bytes",
                        job.name,
                        MAX_COVER_BYTES
                    );
                    return false;
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                tracing::debug!(
                    "no se pudo leer la portada {}: {}",
                    job.name,
                    err.without_url()
                );
                return false;
            }
        }
    }
    if bytes.is_empty() {
        tracing::debug!("la portada {} llegó vacía", job.name);
        return false;
    }
    // Only commit real decodable artwork: a 200 with an HTML error page or a
    // truncated body must behave like a failed fetch so a later get retries.
    if !cover_image_valid(&bytes) {
        tracing::debug!(
            "la portada {} no es una imagen válida; se descarta",
            job.name
        );
        return false;
    }
    match publish_cover_file(&job.path, &bytes) {
        Ok(()) => {
            tracing::debug!("portada {} guardada ({} bytes)", job.name, bytes.len());
            true
        }
        Err(err) => {
            tracing::warn!("no se pudo guardar la portada {}: {err}", job.name);
            false
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    pub(crate) const POLL: Duration = Duration::from_millis(10);

    /// Waits up to `timeout` for `cond` to become true.
    pub(crate) fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if cond() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Deterministic synthetic JPEG (`width`×`height`, seed-varied pixels):
    /// real decodable image bytes for download/validation tests.
    pub(crate) fn encode_jpeg(width: u32, height: u32, seed: u8) -> Vec<u8> {
        let s = u32::from(seed);
        let img = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([
                (x.wrapping_mul(37).wrapping_add(s.wrapping_mul(11))) as u8,
                (y.wrapping_mul(53).wrapping_add(s.wrapping_mul(17))) as u8,
                ((x ^ y).wrapping_mul(29).wrapping_add(s.wrapping_mul(7))) as u8,
            ])
        });
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Jpeg,
            )
            .expect("encode test jpeg");
        bytes
    }

    /// Deterministic synthetic PNG for header/decode failure tests.
    pub(crate) fn encode_png(width: u32, height: u32, seed: u8) -> Vec<u8> {
        let img = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([
                (x.wrapping_mul(41).wrapping_add(u32::from(seed))) as u8,
                (y.wrapping_mul(59).wrapping_add(u32::from(seed))) as u8,
                seed.wrapping_add(7),
            ])
        });
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encode test png");
        bytes
    }

    /// One-shot gate used to park early HTTP responses so the test can observe
    /// in-flight/pending behaviour. Bounded wait so a failing test never hangs.
    pub(crate) struct Gate {
        released: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        pub(crate) fn new() -> Self {
            Self {
                released: Mutex::new(false),
                cv: Condvar::new(),
            }
        }

        pub(crate) fn release(&self) {
            *self.released.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.cv.notify_all();
        }

        pub(crate) fn wait(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut released = self.released.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return;
                }
                let (guard, _) = self
                    .cv
                    .wait_timeout(released, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                released = guard;
            }
        }
    }

    /// What the loopback test server writes back for a request.
    pub(crate) enum Reply {
        /// Status + body with an accurate `Content-Length` header.
        Normal { status: u16, body: Vec<u8> },
        /// Status + body sent with `Transfer-Encoding: chunked` (no
        /// `Content-Length`).
        Chunked { status: u16, chunks: Vec<Vec<u8>> },
    }

    impl Reply {
        pub(crate) fn normal(status: u16, body: impl Into<Vec<u8>>) -> Self {
            Self::Normal {
                status,
                body: body.into(),
            }
        }

        pub(crate) fn chunked(status: u16, chunks: Vec<Vec<u8>>) -> Self {
            Self::Chunked { status, chunks }
        }
    }

    fn reason_phrase(status: u16) -> &'static str {
        match status {
            200 => "OK",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "Status",
        }
    }

    /// Minimal loopback HTTP server for cover download tests. Each accepted
    /// connection is answered by `handler(ordinal)` (1-based accept order);
    /// every handler runs on its own thread so concurrent downloads are
    /// observable.
    pub(crate) struct TestServer {
        addr: SocketAddr,
        requests: Arc<AtomicUsize>,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        accept: Option<std::thread::JoinHandle<()>>,
        connections: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    }

    impl TestServer {
        pub(crate) fn start<F>(handler: F) -> Self
        where
            F: Fn(usize) -> Reply + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind cover test server");
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let addr = listener.local_addr().expect("test server addr");
            let requests = Arc::new(AtomicUsize::new(0));
            let active = Arc::new(AtomicUsize::new(0));
            let max_active = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let connections = Arc::new(Mutex::new(Vec::<std::thread::JoinHandle<()>>::new()));
            let handler = Arc::new(handler);
            let accept = {
                let requests = requests.clone();
                let active = active.clone();
                let max_active = max_active.clone();
                let stop = stop.clone();
                let connections = connections.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                let _ = stream.set_nonblocking(false);
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                                let ordinal = requests.fetch_add(1, Ordering::SeqCst) + 1;
                                let handler = handler.clone();
                                let active = active.clone();
                                let max_active = max_active.clone();
                                let handle = std::thread::spawn(move || {
                                    // Consume request headers so the client sees a
                                    // complete HTTP/1.1 exchange.
                                    let mut seen = Vec::new();
                                    let mut buf = [0u8; 1024];
                                    while seen.len() < 16 * 1024 {
                                        match stream.read(&mut buf) {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => {
                                                seen.extend_from_slice(&buf[..n]);
                                                if seen.windows(4).any(|w| w == b"\r\n\r\n") {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                                    max_active.fetch_max(now, Ordering::SeqCst);
                                    let reply = handler(ordinal);
                                    active.fetch_sub(1, Ordering::SeqCst);
                                    match reply {
                                        Reply::Normal { status, body } => {
                                            let reason = reason_phrase(status);
                                            let head = format!(
                                                "HTTP/1.1 {status} {reason}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                                body.len()
                                            );
                                            if stream.write_all(head.as_bytes()).is_ok() {
                                                let _ = stream.write_all(&body);
                                            }
                                        }
                                        Reply::Chunked { status, chunks } => {
                                            let reason = reason_phrase(status);
                                            let head = format!(
                                                "HTTP/1.1 {status} {reason}\r\nContent-Type: image/jpeg\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                                            );
                                            if stream.write_all(head.as_bytes()).is_ok() {
                                                let mut ok = true;
                                                for chunk in chunks {
                                                    if write!(stream, "{:x}\r\n", chunk.len())
                                                        .is_err()
                                                        || stream.write_all(&chunk).is_err()
                                                        || stream.write_all(b"\r\n").is_err()
                                                    {
                                                        ok = false;
                                                        break;
                                                    }
                                                }
                                                if ok {
                                                    let _ = stream.write_all(b"0\r\n\r\n");
                                                }
                                            }
                                        }
                                    }
                                    let _ = stream.flush();
                                });
                                connections
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(handle);
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                addr,
                requests,
                active,
                max_active,
                stop,
                accept: Some(accept),
                connections,
            }
        }

        pub(crate) fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }

        pub(crate) fn request_count(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        pub(crate) fn active(&self) -> usize {
            self.active.load(Ordering::SeqCst)
        }

        pub(crate) fn max_active(&self) -> usize {
            self.max_active.load(Ordering::SeqCst)
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(accept) = self.accept.take() {
                let _ = accept.join();
            }
            let handles: Vec<_> = self
                .connections
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain(..)
                .collect();
            for handle in handles {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use std::sync::Barrier;
    use std::time::{Instant, SystemTime};

    fn wait_for_path(
        cache: &CoverCache,
        cover: &str,
        size: CoverSize,
        timeout: Duration,
    ) -> Option<PathBuf> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(path) = cache.get(cover, size) {
                return Some(path);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn set_mtime(path: &Path, secs_since_epoch: u64) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs_since_epoch))
            .unwrap();
    }

    #[test]
    fn cache_file_name_is_stable_safe_and_size_specific() {
        const FORBIDDEN: [char; 9] = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
        let dashed = "a1b2c3d4-e5f6-7890-abcd-ef1234567890";
        let thumb = cache_file_name(dashed, CoverSize::Thumb);
        let large = cache_file_name(dashed, CoverSize::Large);

        // Stable across calls and pinned to an exact value so cache file names
        // never change between runs/versions for the same cover + size.
        assert_eq!(thumb, cache_file_name(dashed, CoverSize::Thumb));
        assert_eq!(thumb, "a1b2c3d4-e5f6-7890-abcd-320-0ee1c9146986204b.jpg");
        assert_eq!(large, "a1b2c3d4-e5f6-7890-abcd-640-18e041fee0fefab6.jpg");
        assert_ne!(thumb, large);
        assert!(thumb.ends_with(".jpg") && large.ends_with(".jpg"));

        // URLs with query/fragment: safe name, bounded length, no secrets leak.
        let url = "https://resources.tidal.com/images/ab/cd/ef/640.jpg?token=super-secret&expires=999#frag";
        let url_thumb = cache_file_name(url, CoverSize::Thumb);
        let url_large = cache_file_name(url, CoverSize::Large);
        assert_eq!(url_thumb, cache_file_name(url, CoverSize::Thumb));
        assert_ne!(url_thumb, url_large);
        assert_ne!(url_thumb, thumb);
        for name in [&thumb, &large, &url_thumb, &url_large] {
            assert!(!name.is_empty());
            assert!(name.len() <= 64, "bounded name: {name}");
            assert!(name.ends_with(".jpg"), "jpg suffix: {name}");
            assert!(
                name.chars()
                    .all(|c| !FORBIDDEN.contains(&c) && !c.is_control()),
                "unsafe character in {name}"
            );
            assert!(
                name.chars().all(|c| c.is_ascii()),
                "non-ascii file name: {name}"
            );
        }
        for secret in ["token", "secret", "expires", "frag", "http", "? "] {
            assert!(!url_thumb.contains(secret), "{url_thumb}");
            assert!(!url_large.contains(secret), "{url_large}");
        }
        assert!(url_thumb.starts_with("640-320-"), "{url_thumb}");
        assert!(url_large.starts_with("640-640-"), "{url_large}");

        // Signed URLs that only differ in the query hash separately.
        let a = cache_file_name("https://cdn.example/a.jpg?token=1", CoverSize::Thumb);
        let b = cache_file_name("https://cdn.example/a.jpg?token=2", CoverSize::Thumb);
        assert_ne!(a, b);
        assert!(a.starts_with("a-320-") && b.starts_with("a-320-"));

        // Long inputs stay bounded; blank input still yields a valid name.
        let long = "x".repeat(500);
        let long_name = cache_file_name(&long, CoverSize::Large);
        assert!(long_name.len() <= 64 && long_name.ends_with(".jpg"));
        let blank = cache_file_name("   ", CoverSize::Thumb);
        assert!(blank.starts_with("cover-320-") && blank.ends_with(".jpg"));
    }

    #[test]
    fn get_returns_none_and_queues_once_for_missing_then_refetches_after_failure() {
        let good = encode_jpeg(8, 8, 2);
        let gate = Arc::new(Gate::new());
        let server = TestServer::start({
            let gate = gate.clone();
            let good = good.clone();
            move |ordinal| {
                if ordinal == 1 {
                    gate.wait();
                    Reply::normal(500, b"temporary failure".to_vec())
                } else {
                    Reply::normal(200, good.clone())
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = CoverCache::new(cache_dir.clone(), egui::Context::default());
        let url = server.url("/cover.jpg");
        let path = cache.cover_path(&url, CoverSize::Thumb);
        assert!(!path.exists());

        // Missing cover: returns None and queues the first fetch.
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        assert!(
            wait_until(Duration::from_secs(2), || server.request_count() == 1),
            "first fetch never reached the server"
        );

        // While that fetch is pending, repeated gets neither hit the disk nor
        // queue a duplicate download.
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            server.request_count(),
            1,
            "a pending cover must be queued only once"
        );
        assert!(!path.exists(), "the failed fetch must not create a file");

        // Release the 500: the worker clears pending on failure, so later gets
        // queue a fresh download that now succeeds.
        gate.release();
        let deadline = Instant::now() + Duration::from_secs(3);
        let found = loop {
            if let Some(found) = cache.get(&url, CoverSize::Thumb) {
                break found;
            }
            assert!(
                Instant::now() < deadline,
                "cover was not refetched after the failed download"
            );
            std::thread::sleep(Duration::from_millis(15));
        };
        assert_eq!(found, path);
        assert_eq!(std::fs::read(&path).unwrap(), good);
        assert_eq!(
            server.request_count(),
            2,
            "exactly one failed fetch plus one successful retry"
        );
    }

    #[test]
    fn fetch_downloads_full_url_cover_and_writes_atomic_file() {
        let body = encode_jpeg(8, 8, 1);
        let server = TestServer::start({
            let body = body.clone();
            move |_| Reply::normal(200, body.clone())
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = CoverCache::new(cache_dir.clone(), egui::Context::default());
        let url = server.url("/art/x.jpg?size=320");
        let expected_name = cache_file_name(&url, CoverSize::Thumb);
        let expected_path = cache_dir.join(&expected_name);
        assert_eq!(cache.cover_path(&url, CoverSize::Thumb), expected_path);

        // Full http(s) covers are fetched verbatim (no CDN rewrite).
        assert_eq!(crate::api::cover_art_url(&url, CoverSize::Thumb.px()), url);

        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        let found = wait_for_path(&cache, &url, CoverSize::Thumb, Duration::from_secs(3))
            .expect("download");

        assert_eq!(found, expected_path);
        assert_eq!(found.parent(), Some(cache_dir.as_path()));
        assert_eq!(
            found.file_name().and_then(|n| n.to_str()),
            Some(expected_name.as_str())
        );
        assert_eq!(std::fs::read(&found).unwrap(), body);
        assert_eq!(cache.cache_size_bytes(), body.len() as u64);

        // Atomic publication leaves no temp artifacts behind.
        let leftovers: Vec<String> = std::fs::read_dir(&cache_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        assert_eq!(
            std::fs::read_dir(&cache_dir).unwrap().count(),
            1,
            "only the final .jpg should exist"
        );

        // A cache hit is served from disk without another request.
        assert_eq!(cache.get(&url, CoverSize::Thumb), Some(found));
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn clear_removes_cached_files_and_cache_size_reports_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = CoverCache::new(cache_dir.clone(), egui::Context::default());
        assert_eq!(cache.cache_dir(), cache_dir.as_path());
        assert!(cache_dir.is_dir(), "new() creates the cache directory");
        assert_eq!(cache.cache_size_bytes(), 0);

        // Populate via the public path helper (no worker involved), including a
        // nested stray file so the recursive size sum is exercised.
        let id = "11111111-2222-3333-4444-555555555555";
        let thumb = cache.cover_path(id, CoverSize::Thumb);
        let large = cache.cover_path(id, CoverSize::Large);
        std::fs::write(&thumb, vec![0u8; 100]).unwrap();
        std::fs::write(&large, vec![0u8; 250]).unwrap();
        let nested = cache_dir.join("nested").join("extra.bin");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, vec![0u8; 7]).unwrap();
        assert_eq!(cache.cache_size_bytes(), 357);
        assert_eq!(
            cache.get(id, CoverSize::Thumb),
            Some(thumb.clone()),
            "existing files are cache hits"
        );

        cache.clear().unwrap();
        assert!(cache_dir.is_dir(), "clear keeps the cache directory");
        assert!(!thumb.exists());
        assert!(!large.exists());
        assert!(!nested.exists());
        assert!(!nested.parent().unwrap().exists());
        assert_eq!(cache.cache_size_bytes(), 0);
        assert_eq!(
            std::fs::read_dir(&cache_dir).unwrap().count(),
            0,
            "cache directory is empty after clear"
        );

        // Clearing an already empty cache succeeds and keeps the directory.
        cache.clear().unwrap();
        assert!(cache_dir.is_dir());
        assert_eq!(cache.cache_size_bytes(), 0);
    }

    #[test]
    fn cover_sizes_map_to_320_and_640() {
        assert_eq!(CoverSize::Thumb.px(), 320);
        assert_eq!(CoverSize::Large.px(), 640);
        assert_eq!(MAX_CONCURRENT_FETCHES, 6);
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = CoverCache::new(cache_dir.clone(), egui::Context::default());
        let path = cache.cover_path("abc-def", CoverSize::Large);
        assert_eq!(
            path,
            cache_dir.join(cache_file_name("abc-def", CoverSize::Large))
        );
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("jpg"));
    }

    #[test]
    fn blank_cover_is_ignored_without_queuing() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("nested").join("covers");
        assert!(!cache_dir.exists());
        let cache = CoverCache::new(cache_dir.clone(), egui::Context::default());
        assert!(cache_dir.is_dir(), "new() creates missing parents");
        assert_eq!(cache.get("", CoverSize::Thumb), None);
        assert_eq!(cache.get("   ", CoverSize::Large), None);
        assert_eq!(cache.cache_size_bytes(), 0);
        assert_eq!(std::fs::read_dir(&cache_dir).unwrap().count(), 0);
    }

    #[test]
    fn concurrent_gets_deduplicate_pending_fetch() {
        let art = encode_jpeg(8, 8, 3);
        let gate = Arc::new(Gate::new());
        let server = TestServer::start({
            let gate = gate.clone();
            let art = art.clone();
            move |_| {
                gate.wait();
                Reply::normal(200, art.clone())
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = Arc::new(CoverCache::new(cache_dir, egui::Context::default()));
        let url = server.url("/shared.jpg");
        assert_eq!(cache.get(&url, CoverSize::Large), None);
        assert!(wait_until(Duration::from_secs(2), || {
            server.request_count() == 1
        }));

        let threads: Vec<_> = (0..8)
            .map(|_| {
                let cache = cache.clone();
                let url = url.clone();
                std::thread::spawn(move || cache.get(&url, CoverSize::Large))
            })
            .collect();
        for thread in threads {
            assert_eq!(thread.join().unwrap(), None);
        }
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            server.request_count(),
            1,
            "concurrent gets for the same cover share one fetch"
        );

        gate.release();
        assert!(
            wait_until(Duration::from_secs(3), || {
                cache.get(&url, CoverSize::Large).is_some()
            }),
            "deduplicated fetch should populate the cache"
        );
        assert_eq!(server.request_count(), 1);
        assert_eq!(
            std::fs::read(cache.cover_path(&url, CoverSize::Large)).unwrap(),
            art
        );
    }

    #[test]
    fn worker_limits_concurrent_fetches_to_six() {
        let img = encode_jpeg(8, 8, 4);
        let gate = Arc::new(Gate::new());
        let server = TestServer::start({
            let gate = gate.clone();
            let img = img.clone();
            move |_| {
                gate.wait();
                Reply::normal(200, img.clone())
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache = CoverCache::new(dir.path().join("covers"), egui::Context::default());
        let urls: Vec<String> = (0..9).map(|i| server.url(&format!("/c{i}.jpg"))).collect();
        for url in &urls {
            assert_eq!(cache.get(url, CoverSize::Thumb), None);
        }

        assert!(
            wait_until(Duration::from_secs(3), || server.active() == 6),
            "expected six concurrent downloads, active = {}",
            server.active()
        );
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(server.active(), 6, "no more than six fetches may run");
        assert_eq!(
            server.request_count(),
            6,
            "remaining jobs must wait for a permit"
        );
        assert_eq!(server.max_active(), 6);

        gate.release();
        assert!(
            wait_until(Duration::from_secs(5), || {
                urls.iter()
                    .all(|url| cache.get(url, CoverSize::Thumb).is_some())
            }),
            "all queued covers should download once permits free up"
        );
        assert_eq!(server.request_count(), 9);
        assert_eq!(
            server.max_active(),
            6,
            "concurrency cap held for the whole run"
        );
        assert_eq!(cache.cache_size_bytes(), 9 * img.len() as u64);
    }

    #[test]
    fn dropping_cache_stops_worker_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let cache = CoverCache::new(cache_dir, egui::Context::default());
            drop(cache);
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(2))
            .expect("dropping the cache must stop its background worker promptly");
        handle.join().unwrap();
    }

    // -----------------------------------------------------------------
    // CodeRabbit PR #8 round 1 coverage
    // -----------------------------------------------------------------

    #[test]
    fn runtime_teardown_does_not_wait_for_blocking_work() {
        // Mirrors the teardown used by `run_worker`: a stalled resolver would
        // be a `spawn_blocking` task (system DNS via hyper-util/reqwest).
        // Implicitly dropping the runtime waits for it; the worker teardown
        // must return promptly and let the detached blocking task finish.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        runtime.spawn_blocking(move || {
            let _ = started_tx.send(());
            std::thread::sleep(Duration::from_millis(600));
            let _ = finished_tx.send(());
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocking task should start");
        runtime.block_on(async {});
        let started = Instant::now();
        shutdown_worker_runtime(runtime);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(250),
            "teardown waited for blocking work: {elapsed:?}"
        );
        finished_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("detached blocking task should finish on its own");
    }

    #[test]
    fn dropping_cache_during_active_request_does_not_block() {
        let gate = Arc::new(Gate::new());
        let server = TestServer::start({
            let gate = gate.clone();
            move |_| {
                gate.wait();
                Reply::normal(200, encode_jpeg(8, 8, 9))
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let url = server.url("/stalled.jpg");
        let (queued_tx, queued_rx) = std::sync::mpsc::channel();
        let (drop_tx, drop_rx) = std::sync::mpsc::channel::<()>();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel::<Duration>();
        let worker_url = url.clone();
        let handle = std::thread::spawn(move || {
            let cache = CoverCache::new(cache_dir, egui::Context::default());
            assert_eq!(cache.get(&worker_url, CoverSize::Thumb), None);
            queued_tx.send(()).unwrap();
            drop_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("test should request the drop");
            let started = Instant::now();
            drop(cache);
            let _ = dropped_tx.send(started.elapsed());
        });
        queued_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("cache thread should queue the fetch");
        assert!(
            wait_until(Duration::from_secs(3), || server.active() == 1),
            "the request never became active on the server"
        );
        drop_tx.send(()).unwrap();
        let elapsed = dropped_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("dropping CoverCache during an active request must not block");
        assert!(elapsed < Duration::from_secs(1), "drop took {elapsed:?}");
        handle.join().unwrap();
        gate.release();
    }

    #[test]
    fn fetch_rejects_non_image_body_and_retries_later() {
        let good = encode_jpeg(8, 8, 4);
        let server = TestServer::start({
            let good = good.clone();
            move |ordinal| {
                if ordinal == 1 {
                    Reply::normal(200, b"<html>captive portal</html>".to_vec())
                } else {
                    Reply::normal(200, good.clone())
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = CoverCache::new(cache_dir.clone(), egui::Context::default());
        let url = server.url("/portal.jpg");
        let path = cache.cover_path(&url, CoverSize::Thumb);
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        assert!(wait_until(Duration::from_secs(2), || {
            server.request_count() == 1
        }));
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            !path.exists(),
            "a non-image 200 body must never be committed to the cache"
        );
        let found = wait_for_path(&cache, &url, CoverSize::Thumb, Duration::from_secs(3))
            .expect("a later get should refetch after the rejected body");
        assert_eq!(found, path);
        assert_eq!(std::fs::read(&path).unwrap(), good);
        assert_eq!(server.request_count(), 2);
        assert_eq!(cache.cache_size_bytes(), good.len() as u64);
    }

    #[test]
    fn fetch_rejects_oversize_content_length_and_recovers() {
        let good = encode_jpeg(16, 16, 6);
        let oversize = vec![0u8; usize::try_from(MAX_COVER_BYTES).unwrap() + 1];
        let server = TestServer::start({
            let good = good.clone();
            move |ordinal| {
                if ordinal == 1 {
                    Reply::normal(200, oversize.clone())
                } else {
                    Reply::normal(200, good.clone())
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = CoverCache::new(cache_dir.clone(), egui::Context::default());
        let url = server.url("/huge.jpg");
        let path = cache.cover_path(&url, CoverSize::Thumb);
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        assert!(wait_until(Duration::from_secs(2), || {
            server.request_count() == 1
        }));
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !path.exists(),
            "a body whose Content-Length exceeds MAX_COVER_BYTES must be rejected"
        );
        let found = wait_for_path(&cache, &url, CoverSize::Thumb, Duration::from_secs(5))
            .expect("a later get should refetch after the oversize rejection");
        assert_eq!(found, path);
        assert_eq!(std::fs::read(&path).unwrap(), good);
        assert_eq!(server.request_count(), 2);
        assert_eq!(cache.cache_size_bytes(), good.len() as u64);
    }

    #[test]
    fn fetch_rejects_chunked_body_over_cap() {
        let good = encode_jpeg(16, 16, 8);
        let chunk = vec![0xABu8; 512 * 1024];
        let chunks: Vec<Vec<u8>> = (0..9).map(|_| chunk.clone()).collect(); // 4.5 MiB > 4 MiB
        let server = TestServer::start({
            let good = good.clone();
            let chunks = chunks.clone();
            move |ordinal| {
                if ordinal == 1 {
                    Reply::chunked(200, chunks.clone())
                } else {
                    Reply::normal(200, good.clone())
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = CoverCache::new(cache_dir.clone(), egui::Context::default());
        let url = server.url("/streamed.jpg");
        let path = cache.cover_path(&url, CoverSize::Thumb);
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        assert!(wait_until(Duration::from_secs(2), || {
            server.request_count() == 1
        }));
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !path.exists(),
            "a chunked body growing past MAX_COVER_BYTES must be rejected"
        );
        let found = wait_for_path(&cache, &url, CoverSize::Thumb, Duration::from_secs(5))
            .expect("a later get should refetch after the streaming rejection");
        assert_eq!(found, path);
        assert_eq!(std::fs::read(&path).unwrap(), good);
        assert_eq!(server.request_count(), 2);
        assert_eq!(cache.cache_size_bytes(), good.len() as u64);
    }

    #[test]
    fn prune_cache_evicts_oldest_files_and_respects_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = root.join("a.jpg");
        let b = root.join("b.jpg");
        let c = root.join("c.jpg");
        let staging = root.join("staging.jpg.123.0.tmp");
        std::fs::write(&a, vec![1u8; 300]).unwrap();
        std::fs::write(&b, vec![2u8; 300]).unwrap();
        std::fs::write(&c, vec![3u8; 300]).unwrap();
        std::fs::write(&staging, vec![4u8; 50]).unwrap();
        set_mtime(&a, 1_700_000_000);
        set_mtime(&b, 1_700_000_010);
        set_mtime(&c, 1_700_000_020);
        set_mtime(&staging, 1_700_000_000);

        // Total 950 > 650: only the oldest evictable cover (a) is removed.
        prune_cache(root, 650, None);
        assert!(!a.exists(), "oldest cover should be evicted first");
        assert!(b.exists() && c.exists());
        assert!(
            staging.exists(),
            "another writer's .tmp staging file must never be pruned"
        );

        // Budget already satisfied: nothing else is removed.
        prune_cache(root, 650, None);
        assert!(b.exists() && c.exists());

        // `keep` protects the freshly published file even under a tiny cap.
        prune_cache(root, 100, Some(&c));
        assert!(!b.exists());
        assert!(c.exists(), "the just-published target must be kept");
        assert!(staging.exists());

        // Without a protected file, the next prune removes the remaining cover.
        prune_cache(root, 0, None);
        assert!(!c.exists());
        assert!(staging.exists());
        // Missing directory is a no-op.
        prune_cache(&root.join("missing"), 0, None);
    }

    #[test]
    fn worker_prunes_cache_to_configured_cap_after_commit() {
        let jpeg_a = encode_jpeg(48, 48, 1);
        let jpeg_b = encode_jpeg(48, 48, 2);
        let cap = jpeg_a.len().max(jpeg_b.len()) as u64 + 16;
        assert!(jpeg_a.len() as u64 <= cap && jpeg_b.len() as u64 <= cap);
        let server = TestServer::start({
            let jpeg_a = jpeg_a.clone();
            let jpeg_b = jpeg_b.clone();
            move |ordinal| {
                if ordinal == 1 {
                    Reply::normal(200, jpeg_a.clone())
                } else {
                    Reply::normal(200, jpeg_b.clone())
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = CoverCache::new_with_max_bytes(cache_dir, egui::Context::default(), cap);
        let url_a = server.url("/a.jpg");
        let url_b = server.url("/b.jpg");
        let path_a = cache.cover_path(&url_a, CoverSize::Thumb);
        let path_b = cache.cover_path(&url_b, CoverSize::Thumb);
        assert_eq!(cache.get(&url_a, CoverSize::Thumb), None);
        assert!(wait_until(Duration::from_secs(3), || {
            cache.get(&url_a, CoverSize::Thumb).is_some()
        }));
        assert_eq!(std::fs::read(&path_a).unwrap(), jpeg_a);
        // Make A unambiguously older than B before B is published.
        set_mtime(&path_a, 1_600_000_000);
        assert_eq!(cache.get(&url_b, CoverSize::Thumb), None);
        assert!(wait_until(Duration::from_secs(3), || {
            cache.get(&url_b, CoverSize::Thumb).is_some()
        }));
        assert!(
            wait_until(Duration::from_secs(2), || !path_a.exists()),
            "publishing B should prune the older A to respect the cap"
        );
        assert!(path_b.is_file());
        assert_eq!(std::fs::read(&path_b).unwrap(), jpeg_b);
        assert!(
            cache.cache_size_bytes() <= cap,
            "cache size {} exceeds cap {cap}",
            cache.cache_size_bytes()
        );
        assert_eq!(std::fs::read_dir(cache.cache_dir()).unwrap().count(), 1);
    }

    #[test]
    fn invalidate_removes_entry_and_next_get_requeues() {
        let good = encode_jpeg(8, 8, 5);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = CoverCache::new(cache_dir, egui::Context::default());
        let url = server.url("/recover.jpg");
        let path = cache.cover_path(&url, CoverSize::Thumb);
        std::fs::write(&path, b"corrupt bytes").unwrap();
        assert!(cache.get(&url, CoverSize::Thumb).is_some());

        cache.invalidate(&url, CoverSize::Thumb);
        assert!(!path.exists(), "invalidate removes the cached file");
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        let found = wait_for_path(&cache, &url, CoverSize::Thumb, Duration::from_secs(3))
            .expect("get after invalidate should refetch");
        assert_eq!(found, path);
        assert_eq!(std::fs::read(&path).unwrap(), good);
        assert_eq!(server.request_count(), 1);
        // Invalidating an absent entry is a harmless no-op.
        cache.invalidate("never-cached", CoverSize::Large);
        cache.invalidate("   ", CoverSize::Thumb);
    }

    #[test]
    fn temp_siblings_are_unique_per_write_and_windows_safe() {
        let target = Path::new("covers").join("a1b2-320-0123456789abcdef.jpg");
        let first = temp_sibling(&target, 1);
        let second = temp_sibling(&target, 2);
        let generated = next_temp_sibling(&target);
        assert_ne!(first, second);
        assert_ne!(first, generated);
        assert_eq!(first.parent(), target.parent());
        for tmp in [&first, &second, &generated] {
            let name = tmp.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with("a1b2-320-0123456789abcdef.jpg."), "{name}");
            assert!(name.ends_with(".tmp"), "{name}");
            assert!(
                name.contains(&format!(".{}.", std::process::id())),
                "{name}"
            );
            assert!(
                !name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*']),
                "{name}"
            );
            assert_ne!(tmp, &target);
        }
        assert!(first.to_string_lossy().contains(".1.tmp"));
        assert!(second.to_string_lossy().contains(".2.tmp"));
    }

    #[test]
    fn concurrent_publications_to_same_target_never_corrupt_or_leave_temps() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("shared-cover.jpg");
        let jpeg_a = Arc::new(encode_jpeg(32, 32, 3));
        let jpeg_b = Arc::new(encode_jpeg(40, 40, 9));
        assert_ne!(jpeg_a, jpeg_b);
        let start = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let target = target.clone();
                let bytes = if i % 2 == 0 {
                    Arc::clone(&jpeg_a)
                } else {
                    Arc::clone(&jpeg_b)
                };
                let jpeg_a = Arc::clone(&jpeg_a);
                let jpeg_b = Arc::clone(&jpeg_b);
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    for _ in 0..12 {
                        publish_cover_file(&target, &bytes)
                            .expect("concurrent publish should succeed");
                        let on_disk = std::fs::read(&target).unwrap();
                        assert!(
                            on_disk == *jpeg_a || on_disk == *jpeg_b,
                            "published file must always hold one complete image ({} bytes)",
                            on_disk.len()
                        );
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let final_bytes = std::fs::read(&target).unwrap();
        assert!(final_bytes == *jpeg_a || final_bytes == *jpeg_b);
        let entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["shared-cover.jpg".to_owned()]);
    }
}
