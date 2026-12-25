//! Cover art disk cache and background download worker.
//!
//! [`CoverCache::get`] is a non-blocking cache lookup: a hit returns the file
//! on disk, a miss queues a single deduplicated download on a background
//! thread (current-thread Tokio runtime, at most [`MAX_CONCURRENT_FETCHES`]
//! concurrent requests) and returns `None`. When a download finishes the
//! worker writes the image atomically and calls `request_repaint()` so the next
//! frame picks up the cached file.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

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

/// How long a cover whose fetch failed is skipped before another attempt is
/// allowed. Prevents a repainting UI (the playing bar repaints every 250 ms)
/// from re-requesting a failing origin several times per second.
pub const FAILURE_BACKOFF: Duration = Duration::from_secs(30);

/// Age beyond which a `.tmp` staging file is considered abandoned by a crashed
/// writer and reclaimed by pruning/startup sweeps. One hour is far above any
/// legitimate cover write (bounded ≤ 4 MiB local write + fsync), so fresh
/// staging files of concurrently running instances are never touched.
pub const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);

/// Trusted TIDAL artwork host suffix: `tidal.com` and any subdomain (the fixed
/// CDN mapping points at `resources.tidal.com`).
const TRUSTED_COVER_HOST: &str = "tidal.com";

/// True when `url` is an HTTPS URL on a TIDAL-operated host (`tidal.com` or a
/// `*.tidal.com` subdomain such as `resources.tidal.com`), with no userinfo
/// and no non-default port.
///
/// Artwork destinations come from TIDAL metadata: either a dashed image id
/// mapped to the fixed `https://resources.tidal.com/images/...` CDN or a full
/// `https` URL. Restricting downloads to TIDAL hosts stops metadata from
/// steering the cover worker at arbitrary endpoints (SSRF). The host rule is a
/// label-boundary suffix match (`tidal.com` or `*.tidal.com`) after
/// lowercasing and trimming a trailing root dot, so lookalikes such as
/// `tidal.com.evil.example` or `evil-tidal.com` are rejected, as are userinfo
/// tricks (`https://resources.tidal.com@evil.example/x.jpg`).
pub fn is_trusted_cover_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == TRUSTED_COVER_HOST || host.ends_with(&format!(".{TRUSTED_COVER_HOST}"))
}

/// Shared destination policy for cover downloads: HTTPS on TIDAL hosts, plus
/// (only for tests) plain HTTP on IPv4 loopback with no userinfo.
pub(crate) fn cover_destination_allowed(url: &str, allow_loopback_http: bool) -> bool {
    is_trusted_cover_url(url) || (allow_loopback_http && is_loopback_http_url(url))
}

/// Test-only destination: plain HTTP on the IPv4 loopback with no userinfo
/// (mock servers in unit tests). Never accepted by production
/// [`CoverCache::new`], whose config keeps loopback disabled.
fn is_loopback_http_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "http"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.host_str() == Some("127.0.0.1")
}

/// Internal cache configuration. Production uses [`CacheConfig::default`]
/// through [`CoverCache::new`]; tests may relax loopback destinations, shorten
/// the failure backoff or lower the disk budget.
#[derive(Clone, Debug)]
struct CacheConfig {
    max_cache_bytes: u64,
    failure_backoff: Duration,
    /// Test/internal switch that additionally allows `http://127.0.0.1` URLs
    /// (loopback mock servers). Always `false` for production [`CoverCache::new`].
    allow_loopback_http: bool,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_cache_bytes: MAX_CACHE_BYTES,
            failure_backoff: FAILURE_BACKOFF,
            allow_loopback_http: false,
        }
    }
}

impl CacheConfig {
    fn destination_allowed(&self, url: &str) -> bool {
        cover_destination_allowed(url, self.allow_loopback_http)
    }
}

#[cfg(test)]
impl CacheConfig {
    fn for_loopback_tests() -> Self {
        Self {
            allow_loopback_http: true,
            failure_backoff: Duration::from_millis(60),
            ..Self::default()
        }
    }
}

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

/// In-memory bound for extracted artwork palettes (one tiny entry per cover,
/// keyed by cache file name/size).
pub const PALETTE_CACHE_CAPACITY: usize = 128;

/// Downsampled edge used when extracting a cover's color palette.
const PALETTE_SAMPLE_EDGE: u32 = 48;

/// Minimum Manhattan RGB distance between dominant and accent colors.
const PALETTE_ACCENT_DISTANCE: i32 = 96;

/// Dominant and accent colors extracted from a cover image. Colors are raw
/// sRGB averages; theme helpers derive subtle, contrast-safe tints from them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArtworkPalette {
    pub dominant: [u8; 3],
    pub accent: [u8; 3],
}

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

/// Extracts a small dominant/accent palette from one cover image, decoding it
/// under the same bounded limits as cache validation and sampling a 48 px
/// thumbnail. Fully transparent or undecodable images return `None`.
pub(crate) fn extract_artwork_palette(bytes: &[u8]) -> Option<ArtworkPalette> {
    if !cover_header_valid(bytes) {
        return None;
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if !supported_cover_format(reader.format()) {
        return None;
    }
    reader.limits(decode_limits());
    let decoded = reader.decode().ok()?.to_rgba8();
    let sample = image::imageops::thumbnail(&decoded, PALETTE_SAMPLE_EDGE, PALETTE_SAMPLE_EDGE);
    let mut buckets: HashMap<u16, (u64, u64, u64, u64)> = HashMap::new();
    for pixel in sample.pixels() {
        let [r, g, b, a] = pixel.0;
        if a < 128 {
            continue;
        }
        let key = ((u16::from(r) >> 4) << 8) | ((u16::from(g) >> 4) << 4) | (u16::from(b) >> 4);
        let bucket = buckets.entry(key).or_insert((0, 0, 0, 0));
        bucket.0 += 1;
        bucket.1 += u64::from(r);
        bucket.2 += u64::from(g);
        bucket.3 += u64::from(b);
    }
    if buckets.is_empty() {
        return None;
    }
    let mut candidates: Vec<([u8; 3], f32)> = buckets
        .into_values()
        .map(|(count, sum_r, sum_g, sum_b)| {
            let rgb = [
                (sum_r as f64 / count as f64).round() as u8,
                (sum_g as f64 / count as f64).round() as u8,
                (sum_b as f64 / count as f64).round() as u8,
            ];
            let max = rgb.iter().copied().max().unwrap_or(0) as f32;
            let min = rgb.iter().copied().min().unwrap_or(0) as f32;
            let saturation = if max > 0.0 { (max - min) / max } else { 0.0 };
            // Area dominates, with a modest boost for chromatic buckets so a
            // small vivid region is not drowned by a large neutral background.
            (rgb, count as f32 * (0.40 + 0.60 * saturation))
        })
        .collect();
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let dominant = candidates.first()?.0;
    let accent = candidates
        .iter()
        .skip(1)
        .find(|(rgb, _)| color_distance(dominant, *rgb) >= PALETTE_ACCENT_DISTANCE)
        .map(|(rgb, _)| *rgb)
        .unwrap_or(dominant);
    Some(ArtworkPalette { dominant, accent })
}

fn color_distance(a: [u8; 3], b: [u8; 3]) -> i32 {
    (i32::from(a[0]) - i32::from(b[0])).abs()
        + (i32::from(a[1]) - i32::from(b[1])).abs()
        + (i32::from(a[2]) - i32::from(b[2])).abs()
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

/// `bytes://` URI under which egui caches the cover stored as `file_name`.
/// Shared by the widget (include/render) and the cache worker (`forget_image`
/// when pruning/clearing) so both always agree on the identifier.
pub(crate) fn cover_bytes_uri_for_name(file_name: &str) -> String {
    format!("bytes://{file_name}")
}

struct FetchJob {
    cover: String,
    size: CoverSize,
    path: PathBuf,
    /// Cache file name: pending-set key and safe log label.
    name: String,
    /// Work generation captured by `get`; jobs from an older generation are
    /// dropped before any network contact and never publish.
    generation: u64,
}

/// Shared state between the [`CoverCache`] handle and the worker tasks.
struct CacheShared {
    /// Cache file names queued or in flight for the current generation.
    pending: HashSet<String>,
    /// Per-cover failure cooldown: another fetch for the key is not queued
    /// until after the stored instant.
    cooldowns: HashMap<String, Instant>,
    /// Bumped by [`CoverCache::cancel_pending`]; jobs carry the generation
    /// that queued them.
    generation: u64,
    /// Bounded in-memory cache of extracted cover palettes keyed by cache file
    /// name (cover + size). Invalidated whenever the matching cover is removed.
    palettes: HashMap<String, Option<ArtworkPalette>>,
}

impl CacheShared {
    fn new() -> Self {
        Self {
            pending: HashSet::new(),
            cooldowns: HashMap::new(),
            generation: 0,
            palettes: HashMap::new(),
        }
    }
}

type Shared = Arc<Mutex<CacheShared>>;

fn shared_guard(shared: &Shared) -> MutexGuard<'_, CacheShared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn gate_guard(gate: &Mutex<()>) -> MutexGuard<'_, ()> {
    gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Disk-backed cover cache with a background download worker.
///
/// Dropping the cache closes the job channel and joins the worker thread; the
/// worker tears its runtime down without waiting for blocking pool work, so
/// shutdown never blocks on a stalled resolver or in-flight request.
pub struct CoverCache {
    dir: PathBuf,
    /// egui context used to forget image state when entries are invalidated,
    /// cleared or pruned, and to request a repaint after a download lands.
    ctx: egui::Context,
    shared: Shared,
    /// Serializes publication with [`CoverCache::cancel_pending`] so a revoked
    /// generation can never publish after cancellation returns.
    publish_gate: Arc<Mutex<()>>,
    tx: Option<mpsc::UnboundedSender<FetchJob>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl CoverCache {
    /// Creates `cache_dir` (best effort) and spawns the background fetch
    /// worker. Production downloads are restricted to trusted HTTPS TIDAL
    /// hosts, failed covers back off for [`FAILURE_BACKOFF`], and disk usage is
    /// kept under [`MAX_CACHE_BYTES`].
    pub fn new(cache_dir: PathBuf, ctx: egui::Context) -> Self {
        Self::with_config(cache_dir, ctx, CacheConfig::default())
    }

    /// Test-only constructor used by `App::new_for_tests`: allows loopback
    /// HTTP destinations (local mock servers) and shortens failure backoff.
    #[cfg(test)]
    pub(crate) fn new_for_tests(cache_dir: PathBuf, ctx: egui::Context) -> Self {
        Self::with_config(cache_dir, ctx, CacheConfig::for_loopback_tests())
    }

    fn with_config(cache_dir: PathBuf, ctx: egui::Context, config: CacheConfig) -> Self {
        if let Err(err) = std::fs::create_dir_all(&cache_dir) {
            tracing::warn!(
                "no se pudo crear la carpeta de portadas {}: {err}",
                cache_dir.display()
            );
        }
        let shared: Shared = Arc::new(Mutex::new(CacheShared::new()));
        let publish_gate = Arc::new(Mutex::new(()));
        let (tx, rx) = mpsc::unbounded_channel();
        let dir = Arc::new(cache_dir.clone());
        let spawned = {
            let shared = shared.clone();
            let publish_gate = publish_gate.clone();
            let ctx = ctx.clone();
            std::thread::Builder::new()
                .name("cover-cache".to_owned())
                .spawn(move || run_worker(rx, ctx, shared, publish_gate, dir, config))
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
            ctx,
            shared,
            publish_gate,
            tx,
            worker,
        }
    }

    /// Returns the cached file for `cover` at `size` when it exists on disk.
    ///
    /// On a miss the download is queued once (deduplicated across concurrent
    /// callers and frames) and `None` is returned; the worker repaints when the
    /// file is ready. Blank identifiers never queue anything. While a failed
    /// cover is inside its failure cooldown, `get` returns `None` without
    /// contacting the origin or queueing a retry.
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
        let generation = {
            let mut state = shared_guard(&self.shared);
            if state.pending.contains(&name) {
                return None;
            }
            if let Some(retry_at) = state.cooldowns.get(&name).copied() {
                if retry_at > Instant::now() {
                    return None;
                }
                state.cooldowns.remove(&name);
            }
            state.pending.insert(name.clone());
            // The worker writes the file before removing the pending key. If a
            // download finished between our stat above and this insert, the
            // file already exists: serve it instead of queueing a redundant
            // fetch.
            if path.is_file() {
                state.pending.remove(&name);
                return Some(path);
            }
            state.generation
        };
        let job = FetchJob {
            cover: cover.to_owned(),
            size,
            path,
            name: name.clone(),
            generation,
        };
        let sent = self.tx.as_ref().is_some_and(|tx| tx.send(job).is_ok());
        if !sent {
            let mut state = shared_guard(&self.shared);
            if state.generation == generation {
                state.pending.remove(&name);
            }
            tracing::debug!("el worker de portadas no está disponible");
        }
        None
    }

    /// Returns the cached file for `cover` at `size` only when it already
    /// exists on disk. Never queues a download, never touches pending/cooldown
    /// bookkeeping and never contacts the network; blank identifiers return
    /// `None`. Used by cached-only surfaces such as the signed-out/offline
    /// Downloads view so browsing saved rows cannot trigger artwork requests.
    pub fn get_cached(&self, cover: &str, size: CoverSize) -> Option<PathBuf> {
        let cover = cover.trim();
        if cover.is_empty() {
            return None;
        }
        let path = self.cover_path(cover, size);
        path.is_file().then_some(path)
    }

    /// Returns the cached cover's extracted palette, reading and decoding the
    /// image at most once per cached file. Only already-cached covers yield a
    /// palette (never queues a download); missing files are not negatively
    /// cached so the palette appears once the cover download lands.
    pub fn palette(&self, cover: &str, size: CoverSize) -> Option<ArtworkPalette> {
        let cover = cover.trim();
        if cover.is_empty() {
            return None;
        }
        let name = cache_file_name(cover, size);
        if let Some(cached) = shared_guard(&self.shared).palettes.get(&name).copied() {
            return cached;
        }
        let path = self.dir.join(&name);
        let Ok(bytes) = read_cached_cover(&path) else {
            return None;
        };
        let palette = extract_artwork_palette(&bytes);
        let mut state = shared_guard(&self.shared);
        if state.palettes.len() >= PALETTE_CACHE_CAPACITY && !state.palettes.contains_key(&name) {
            state.palettes.clear();
        }
        state.palettes.insert(name, palette);
        palette
    }

    /// Removes the cached file for `cover` at `size` (if present), clears its
    /// failure cooldown and forgets its egui image state so the next
    /// [`get`](Self::get) queues a fresh download and decodes it afresh.
    /// Pending/in-flight downloads are left untouched, so deduplication still
    /// holds. Used by the UI when a cached entry is unreadable, oversized, or
    /// fails image validation or decoding.
    pub fn invalidate(&self, cover: &str, size: CoverSize) {
        let cover = cover.trim();
        if cover.is_empty() {
            return;
        }
        let name = cache_file_name(cover, size);
        // Explicit invalidation lifts any failure backoff so recovery can start
        // immediately, and drops any cached palette for the discarded bytes.
        {
            let mut state = shared_guard(&self.shared);
            state.cooldowns.remove(&name);
            state.palettes.remove(&name);
        }
        let path = self.dir.join(&name);
        match std::fs::remove_file(&path) {
            Ok(()) => tracing::debug!("portada inválida descartada: {name}"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => tracing::debug!("no se pudo descartar la portada {name}: {err}"),
        }
        self.ctx.forget_image(&cover_bytes_uri_for_name(&name));
    }

    /// Revokes all accepted cover work and starts a new work generation:
    /// queued jobs abort before any network contact, in-flight jobs never
    /// publish, and pending/cooldown bookkeeping is cleared. New `get` calls
    /// afterwards queue fresh work under the new generation and behave
    /// normally. Called when the playback session ends (sign-out, session
    /// expiry, fresh login) so artwork interest from the old session cannot
    /// outlive it.
    pub fn cancel_pending(&self) {
        // Taking the publication gate waits for any publish already in
        // progress; after the generation bump no old-generation job can enter
        // the publish section again.
        let _gate = gate_guard(&self.publish_gate);
        let mut state = shared_guard(&self.shared);
        state.generation = state.generation.wrapping_add(1);
        state.pending.clear();
        state.cooldowns.clear();
        state.palettes.clear();
    }

    #[allow(dead_code)] // Used by the Settings view cache summary (Task 20).
    pub fn cache_dir(&self) -> &Path {
        &self.dir
    }

    /// Sum of the sizes of cache-owned cover files (and recognized owned
    /// staging temps) directly inside the cache directory. Foreign top-level
    /// files, `.part` files and subdirectories are never counted (for example
    /// downloaded audio when a download root overlaps the cache directory);
    /// missing or unreadable entries contribute zero; never panics.
    pub fn cache_size_bytes(&self) -> u64 {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        let mut total: u64 = 0;
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !is_owned_cache_file_name(name) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
        total
    }

    /// Removes every cache-owned final cover file directly inside the cache
    /// directory plus recognized owned staging temps that are at least
    /// [`STALE_TEMP_AGE`] old, keeps the directory itself, forgets the egui
    /// image state for removed cover files and clears failure cooldowns.
    ///
    /// Deletion is confined to top-level regular files whose names match the
    /// cache's own naming scheme ([`is_owned_cache_file_name`]): subdirectories
    /// (which may hold downloaded audio when a download root overlaps the cache
    /// directory), unrelated files, non-cache `.jpg`, `.part` files, bare or
    /// foreign `.tmp` files and symlinks are never touched or recursed into.
    /// Fresh owned staging temps are preserved because an active writer (this
    /// or another instance) may be about to rename them onto their final cache
    /// name; stale ones (abandoned by a crashed writer) are reclaimed like
    /// [`prune_cache`] does. Entries that disappear concurrently are ignored;
    /// in-flight downloads are not cancelled and may repopulate their file when
    /// they finish.
    pub fn clear(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("no se pudo crear la carpeta {}", self.dir.display()))?;
        let now = std::time::SystemTime::now();
        let entries = std::fs::read_dir(&self.dir)
            .with_context(|| format!("no se pudo leer la carpeta {}", self.dir.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| {
                format!("no se pudo leer una entrada de {}", self.dir.display())
            })?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str().map(str::to_owned) else {
                continue;
            };
            if !is_owned_cache_file_name(&name) {
                continue;
            }
            let path = entry.path();
            let file_type = entry
                .file_type()
                .with_context(|| format!("no se pudo inspeccionar {}", path.display()))?;
            // Only top-level regular files: never recurse into directories or
            // follow symlinks, even when a name mimics a cache file.
            if !file_type.is_file() {
                continue;
            }
            let is_final_cover = is_cache_cover_file_name(&name);
            if !is_final_cover {
                // Recognized staging temp: only reclaim stale ones so an active
                // writer can still publish its fresh temp after clear.
                let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
                    continue;
                };
                let stale = now
                    .duration_since(modified)
                    .is_ok_and(|age| age >= STALE_TEMP_AGE);
                if !stale {
                    continue;
                }
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("no se pudo borrar {}", path.display()));
                }
            }
            if is_final_cover {
                self.ctx.forget_image(&cover_bytes_uri_for_name(&name));
            }
        }
        // A cleared cache holds no failed-cover cooldowns or palettes any more.
        {
            let mut state = shared_guard(&self.shared);
            state.cooldowns.clear();
            state.palettes.clear();
        }
        Ok(())
    }

    pub fn cover_path(&self, cover: &str, size: CoverSize) -> PathBuf {
        self.dir.join(cache_file_name(cover, size))
    }
}

/// True when `name` is a cache-owned top-level file name: either a final cover
/// file produced by [`cache_file_name`] (`<readable>-<320|640>-<16 lowercase
/// hex>.jpg`) or one of its staging temps (`<final>.<pid>.<seq>.tmp`, see
/// [`temp_sibling`]). Foreign files, audio, `.part`, bare/foreign `.tmp` and
/// directories are rejected so `clear` never deletes files the cover cache does
/// not own.
fn is_owned_cache_file_name(name: &str) -> bool {
    let Some(stripped) = name.strip_suffix(".tmp") else {
        return is_cache_cover_file_name(name);
    };
    let Some((prefix, seq)) = stripped.rsplit_once('.') else {
        return false;
    };
    if seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some((final_name, pid)) = prefix.rsplit_once('.') else {
        return false;
    };
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    is_cache_cover_file_name(final_name)
}

/// True when `name` matches the exact final-cover naming scheme generated by
/// [`cache_file_name`]: `<readable>-<320|640>-<16 lowercase hex>.jpg` where
/// `readable` is 1..=24 ASCII alphanumerics/`-`/`_` without a trailing
/// separator.
fn is_cache_cover_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jpg") else {
        return false;
    };
    let Some((rest, hash)) = stem.rsplit_once('-') else {
        return false;
    };
    if hash.len() != 16 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    let Some((readable, px)) = rest.rsplit_once('-') else {
        return false;
    };
    if px != "320" && px != "640" {
        return false;
    }
    if readable.is_empty() || readable.len() > READABLE_PREFIX_MAX || readable.ends_with(['-', '_'])
    {
        return false;
    }
    readable
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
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
/// size of the regular files directly inside `dir` is at most `max_bytes`, and
/// reclaims abandoned `.tmp` staging files older than [`STALE_TEMP_AGE`].
///
/// Returns every file path removed (pruned covers and reclaimed staging
/// files), so the worker can forget the corresponding egui image state with
/// `ctx.forget_image`.
///
/// `keep` (the cover just published) is never evicted. Fresh `.tmp` staging
/// files belong to in-flight publications (possibly in other instances) and
/// are skipped; stale ones are removed before the budget is evaluated so they
/// never count against it. Races with other instances (already removed files,
/// files that cannot be deleted right now) are ignored so the loop always
/// terminates.
fn prune_cache(dir: &Path, max_bytes: u64, keep: Option<&Path>) -> Vec<PathBuf> {
    let mut removed: Vec<PathBuf> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return removed;
    };
    let now = std::time::SystemTime::now();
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
        let modified = meta.modified().ok();
        let is_staging = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"));
        if is_staging {
            // Reclaim abandoned staging files from crashed writers once they
            // are safely older than STALE_TEMP_AGE. Fresh staging files belong
            // to active writers (possibly other instances) and are left alone.
            let stale = modified.is_some_and(|modified| {
                now.duration_since(modified)
                    .is_ok_and(|age| age >= STALE_TEMP_AGE)
            });
            if stale {
                match std::fs::remove_file(&path) {
                    Ok(()) => removed.push(path),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => removed.push(path),
                    Err(_) => total = total.saturating_add(len),
                }
            } else {
                total = total.saturating_add(len);
            }
            continue;
        }
        total = total.saturating_add(len);
        if keep == Some(path.as_path()) {
            continue;
        }
        let modified = modified.unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        candidates.push((modified, path, len));
    }
    if total > max_bytes {
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_modified, path, len) in candidates {
            if total <= max_bytes {
                break;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    total = total.saturating_sub(len);
                    removed.push(path);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    total = total.saturating_sub(len);
                    removed.push(path);
                }
                Err(_) => {
                    // Locked/transient failure: leave it and try the next oldest.
                }
            }
        }
    }
    removed
}

/// Worker thread entry point: builds the current-thread Tokio runtime and HTTP
/// client, then dispatches queued jobs onto tasks bounded by a semaphore.
fn run_worker(
    mut rx: mpsc::UnboundedReceiver<FetchJob>,
    ctx: egui::Context,
    shared: Shared,
    publish_gate: Arc<Mutex<()>>,
    dir: Arc<PathBuf>,
    config: CacheConfig,
) {
    // Startup sweep: reclaim abandoned staging files and enforce the disk
    // budget before accepting jobs; release any egui image state for removed
    // covers (the context is normally empty at startup, but tests may reuse it).
    for path in prune_cache(&dir, config.max_cache_bytes, None) {
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            ctx.forget_image(&cover_bytes_uri_for_name(name));
            shared_guard(&shared).palettes.remove(name);
        }
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::warn!("no se pudo crear el runtime de portadas: {err}");
            let mut state = shared_guard(&shared);
            state.pending.clear();
            state.cooldowns.clear();
            return;
        }
    };
    runtime.block_on(async move {
        let client = match reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect({
                let route_config = config.clone();
                reqwest::redirect::Policy::custom(move |attempt| {
                    if attempt.previous().len() >= 4 {
                        attempt.error("too many cover redirects")
                    } else if route_config.destination_allowed(attempt.url().as_str()) {
                        attempt.follow()
                    } else {
                        attempt.error("untrusted cover redirect destination")
                    }
                })
            })
            .build()
        {
            Ok(client) => client,
            Err(err) => {
                tracing::warn!(
                    "no se pudo crear el cliente HTTP de portadas: {}",
                    err.without_url()
                );
                let mut state = shared_guard(&shared);
                state.pending.clear();
                state.cooldowns.clear();
                return;
            }
        };
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES));
        while let Some(job) = rx.recv().await {
            let semaphore = semaphore.clone();
            let client = client.clone();
            let ctx = ctx.clone();
            let shared = shared.clone();
            let publish_gate = publish_gate.clone();
            let dir = dir.clone();
            let config = config.clone();
            tokio::spawn(async move {
                let Ok(_permit) = semaphore.acquire_owned().await else {
                    let mut state = shared_guard(&shared);
                    if state.generation == job.generation {
                        state.pending.remove(&job.name);
                    }
                    return;
                };
                // Queued old-generation work aborts before any network contact.
                if shared_guard(&shared).generation != job.generation {
                    return;
                }
                let Some(bytes) = download_cover(&client, &job, &config).await else {
                    record_failure(&shared, &job, config.failure_backoff);
                    return;
                };
                // Publication is serialized with `cancel_pending` through the
                // gate: a job revoked while on the wire never writes its file,
                // and once `cancel_pending` returns no old job can publish.
                let published = {
                    let _gate = gate_guard(&publish_gate);
                    if shared_guard(&shared).generation != job.generation {
                        None
                    } else {
                        let result = publish_cover_file(&job.path, &bytes);
                        let mut state = shared_guard(&shared);
                        // `cancel_pending` needs the gate we hold, so the
                        // generation cannot change while this cleanup runs.
                        match &result {
                            Ok(()) => {
                                tracing::debug!(
                                    "portada {} guardada ({} bytes)",
                                    job.name,
                                    bytes.len()
                                );
                                state.pending.remove(&job.name);
                                state.cooldowns.remove(&job.name);
                            }
                            Err(err) => {
                                tracing::warn!("no se pudo guardar la portada {}: {err}", job.name);
                                state.cooldowns.insert(
                                    job.name.clone(),
                                    Instant::now() + config.failure_backoff,
                                );
                                state.pending.remove(&job.name);
                            }
                        }
                        Some(result)
                    }
                };
                if !matches!(&published, Some(Ok(()))) {
                    return;
                }
                // Keep disk usage bounded, releasing egui image state for every
                // cover or abandoned staging file that was removed.
                for path in prune_cache(&dir, config.max_cache_bytes, Some(&job.path)) {
                    if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                        ctx.forget_image(&cover_bytes_uri_for_name(name));
                        shared_guard(&shared).palettes.remove(name);
                    }
                }
                ctx.request_repaint();
            });
        }
    });
    // The job channel is closed; finish teardown without awaiting blocking
    // resolver work that may still be running on the blocking pool.
    shutdown_worker_runtime(runtime);
}

/// Records a failed fetch for the job's generation: sets the retry cooldown
/// before clearing the pending key so a concurrent or subsequent `get` always
/// observes the cooldown and does not queue another attempt immediately.
fn record_failure(shared: &Shared, job: &FetchJob, failure_backoff: Duration) {
    let mut state = shared_guard(shared);
    if state.generation != job.generation {
        return;
    }
    state
        .cooldowns
        .insert(job.name.clone(), Instant::now() + failure_backoff);
    state.pending.remove(&job.name);
}

/// Downloads and validates `job.cover` without touching the cache. Returns the
/// decodable, in-bounds image bytes of a bounded 2xx response, or `None` on
/// any failure. Untrusted destinations (see [`is_trusted_cover_url`]) are
/// rejected before any request is sent. Logs only the sanitized cache file
/// name, status codes, byte counts and URL-free error text.
async fn download_cover(
    client: &reqwest::Client,
    job: &FetchJob,
    config: &CacheConfig,
) -> Option<Vec<u8>> {
    let url = cover_art_url(&job.cover, job.size.px());
    if !config.destination_allowed(&url) {
        tracing::debug!(
            "la portada {} tiene un destino no permitido; no se descarga",
            job.name
        );
        return None;
    }
    let mut response = match client.get(&url).send().await {
        Ok(response) => response,
        Err(err) => {
            tracing::debug!(
                "no se pudo descargar la portada {}: {}",
                job.name,
                err.without_url()
            );
            return None;
        }
    };
    let status = response.status();
    if !status.is_success() {
        tracing::debug!(
            "la descarga de la portada {} respondió {}",
            job.name,
            status.as_u16()
        );
        return None;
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
        return None;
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
                    return None;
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
                return None;
            }
        }
    }
    if bytes.is_empty() {
        tracing::debug!("la portada {} llegó vacía", job.name);
        return None;
    }
    // Only accept real decodable artwork: a 200 with an HTML error page or a
    // truncated body behaves like a failed fetch so a later get retries.
    if !cover_image_valid(&bytes) {
        tracing::debug!(
            "la portada {} no es una imagen válida; se descarta",
            job.name
        );
        return None;
    }
    Some(bytes)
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

    fn set_mtime(path: &Path, time: SystemTime) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    /// Test cache with the loopback destination allowance and short failure
    /// backoff. Production [`CoverCache::new`] keeps loopback disabled and uses
    /// [`FAILURE_BACKOFF`].
    fn new_test_cache(cache_dir: &Path, ctx: egui::Context) -> CoverCache {
        CoverCache::with_config(
            cache_dir.to_path_buf(),
            ctx,
            CacheConfig::for_loopback_tests(),
        )
    }

    /// Worker-less cache for deterministic local maintenance tests: no
    /// background startup prune can race with files created by the test.
    fn new_test_cache_without_worker(cache_dir: &Path) -> CoverCache {
        std::fs::create_dir_all(cache_dir).unwrap();
        CoverCache {
            dir: cache_dir.to_path_buf(),
            ctx: egui::Context::default(),
            shared: Arc::new(Mutex::new(CacheShared::new())),
            publish_gate: Arc::new(Mutex::new(())),
            tx: None,
            worker: None,
        }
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
        let cache = new_test_cache(&cache_dir, egui::Context::default());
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

        // Release the 500: the worker records a failure cooldown (shortened in
        // this test config) and clears pending. The polling loop waits out the
        // cooldown, then a later get queues a fresh download that now succeeds.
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
        let cache = new_test_cache(&cache_dir, egui::Context::default());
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
        let cache = new_test_cache(&cache_dir, egui::Context::default());
        assert_eq!(cache.cache_dir(), cache_dir.as_path());
        assert!(cache_dir.is_dir(), "new() creates the cache directory");
        assert_eq!(cache.cache_size_bytes(), 0);

        // Populate via the public path helper (no worker involved), including a
        // nested stray file that the cache does NOT own: cache size counts only
        // owned top-level files, and clear must leave stray subdirectories and
        // their contents intact (Task 20 review fix: a download root may
        // overlap the covers directory).
        let id = "11111111-2222-3333-4444-555555555555";
        let thumb = cache.cover_path(id, CoverSize::Thumb);
        let large = cache.cover_path(id, CoverSize::Large);
        std::fs::write(&thumb, vec![0u8; 100]).unwrap();
        std::fs::write(&large, vec![0u8; 250]).unwrap();
        let nested = cache_dir.join("nested").join("extra.bin");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, vec![0u8; 7]).unwrap();
        assert_eq!(cache.cache_size_bytes(), 350);
        assert_eq!(
            cache.get(id, CoverSize::Thumb),
            Some(thumb.clone()),
            "existing files are cache hits"
        );

        cache.clear().unwrap();
        assert!(cache_dir.is_dir(), "clear keeps the cache directory");
        assert!(!thumb.exists());
        assert!(!large.exists());
        assert_eq!(
            std::fs::read(&nested).unwrap(),
            vec![0u8; 7],
            "unowned nested files survive clear"
        );
        assert!(nested.parent().unwrap().is_dir());
        assert_eq!(cache.cache_size_bytes(), 0);
        assert_eq!(
            std::fs::read_dir(&cache_dir).unwrap().count(),
            1,
            "only the unowned nested directory remains after clear"
        );

        // Clearing an already empty cache succeeds and keeps the directory.
        std::fs::remove_dir_all(nested.parent().unwrap()).unwrap();
        cache.clear().unwrap();
        assert!(cache_dir.is_dir());
        assert_eq!(cache.cache_size_bytes(), 0);
    }

    #[test]
    fn clear_only_deletes_owned_covers_and_stale_owned_temps() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = new_test_cache_without_worker(&cache_dir);
        let id = "aaaa1111-bbbb-2222-cccc-333333333333";
        let owned_cover = cache.cover_path(id, CoverSize::Thumb);
        let stale_temp = cache_dir.join(format!(
            "{}.{}.{}.tmp",
            cache_file_name("temp-cover", CoverSize::Large),
            4242,
            7
        ));
        let fresh_temp_name = cache_file_name("fresh-cover", CoverSize::Thumb);
        let fresh_temp = cache_dir.join(format!("{fresh_temp_name}.4242.8.tmp"));
        std::fs::write(&owned_cover, vec![1u8; 120]).unwrap();
        std::fs::write(&stale_temp, vec![2u8; 30]).unwrap();
        set_mtime(
            &stale_temp,
            SystemTime::now() - STALE_TEMP_AGE - Duration::from_secs(60),
        );
        std::fs::write(&fresh_temp, vec![3u8; 40]).unwrap();

        // Files the cover cache does not own: unrelated files, non-cache jpgs,
        // audio/partial downloads, bare or foreign .tmp files and nested dirs.
        let foreign_files = [
            cache_dir.join("notes.txt"),
            cache_dir.join("photo.jpg"),
            cache_dir.join("song.flac"),
            cache_dir.join("song.flac.part"),
            cache_dir.join("bare.tmp"),
            cache_dir.join(format!(
                "{}.abc.0.tmp",
                cache_file_name("foreign-pid", CoverSize::Thumb)
            )),
            cache_dir.join("staging.jpg.123.0.tmp"),
            cache_dir.join(format!(
                "{}.123.0.tmp",
                cache_file_name("wrong-ext", CoverSize::Thumb).replace(".jpg", ".png")
            )),
            cache_dir.join(format!(
                "{}.123.0.tmp",
                cache_file_name("upper-hash", CoverSize::Thumb).replace(".jpg", ".JPG")
            )),
        ];
        for (index, path) in foreign_files.iter().enumerate() {
            std::fs::write(path, vec![10u8 + index as u8; 11]).unwrap();
        }
        let nested = cache_dir.join("Band").join("Record").join("01 - Song.flac");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, vec![7u8; 500]).unwrap();
        // A directory whose name looks like an owned cover file is never recursed.
        let dir_lookalike = cache_dir.join(cache_file_name("lookalike-dir", CoverSize::Thumb));
        std::fs::create_dir_all(&dir_lookalike).unwrap();
        std::fs::write(dir_lookalike.join("inside.flac"), vec![8u8; 40]).unwrap();

        assert_eq!(
            cache.cache_size_bytes(),
            190,
            "owned cover, stale temp and fresh temp are counted (120+30+40)"
        );
        cache.clear().unwrap();
        assert!(!owned_cover.exists());
        assert!(
            !stale_temp.exists(),
            "stale owned staging temp is reclaimed"
        );
        assert!(
            fresh_temp.is_file(),
            "a fresh owned staging temp may belong to an active writer and must survive clear"
        );
        assert_eq!(std::fs::read(&fresh_temp).unwrap(), vec![3u8; 40]);
        for path in &foreign_files {
            assert!(
                path.is_file(),
                "foreign file must survive clear: {}",
                path.display()
            );
        }
        assert_eq!(std::fs::read(&nested).unwrap(), vec![7u8; 500]);
        assert_eq!(
            std::fs::read(dir_lookalike.join("inside.flac")).unwrap(),
            vec![8u8; 40]
        );
        assert_eq!(
            cache.cache_size_bytes(),
            40,
            "only the fresh owned staging temp remains counted"
        );

        // The fresh staging temp is still publishable after clear (the active
        // writer's rename onto its final cache name succeeds).
        let published = cache_dir.join(&fresh_temp_name);
        std::fs::rename(&fresh_temp, &published).unwrap();
        assert_eq!(std::fs::read(&published).unwrap(), vec![3u8; 40]);
        assert_eq!(cache.cache_size_bytes(), 40);
        std::fs::remove_file(&published).unwrap();
        assert_eq!(cache.cache_size_bytes(), 0);
    }

    #[test]
    fn get_cached_never_queues_fetches_or_touches_pending() {
        let good = encode_jpeg(8, 8, 4);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = new_test_cache(&cache_dir, egui::Context::default());
        let cover = server.url("/no-fetch.jpg");
        let path = cache.cover_path(&cover, CoverSize::Thumb);

        // Uncached: returns None without queueing or reserving a pending key.
        assert_eq!(cache.get_cached(&cover, CoverSize::Thumb), None);
        assert_eq!(cache.get_cached("   ", CoverSize::Thumb), None);
        assert!(shared_guard(&cache.shared).pending.is_empty());
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(server.request_count(), 0, "get_cached must never fetch");

        // Cached file: returns it without any pending entry, cooldown or request.
        std::fs::write(&path, &good).unwrap();
        assert_eq!(
            cache.get_cached(&cover, CoverSize::Thumb),
            Some(path.clone())
        );
        let state = shared_guard(&cache.shared);
        assert!(state.pending.is_empty());
        assert!(state.cooldowns.is_empty());
        drop(state);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(server.request_count(), 0);
    }

    #[test]
    fn cover_sizes_map_to_320_and_640() {
        assert_eq!(CoverSize::Thumb.px(), 320);
        assert_eq!(CoverSize::Large.px(), 640);
        assert_eq!(MAX_CONCURRENT_FETCHES, 6);
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = new_test_cache(&cache_dir, egui::Context::default());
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
        let cache = new_test_cache(&cache_dir, egui::Context::default());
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
        let cache = Arc::new(new_test_cache(&cache_dir, egui::Context::default()));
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
        let cache = new_test_cache(&dir.path().join("covers"), egui::Context::default());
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
            let cache = new_test_cache(&cache_dir, egui::Context::default());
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
            let cache = new_test_cache(&cache_dir, egui::Context::default());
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
        let cache = new_test_cache(&cache_dir, egui::Context::default());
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
        let cache = new_test_cache(&cache_dir, egui::Context::default());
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
        let cache = new_test_cache(&cache_dir, egui::Context::default());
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
        set_mtime(
            &a,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        );
        set_mtime(
            &b,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_010),
        );
        set_mtime(
            &c,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_020),
        );
        // Fresh staging file: an active concurrent writer must be left alone.
        set_mtime(&staging, SystemTime::now() - Duration::from_secs(10));

        // Total 950 > 650: only the oldest evictable cover (a) is removed.
        let removed = prune_cache(root, 650, None);
        assert_eq!(removed, vec![a.clone()]);
        assert!(!a.exists(), "oldest cover should be evicted first");
        assert!(b.exists() && c.exists());
        assert!(
            staging.exists(),
            "another writer's fresh .tmp staging file must never be pruned"
        );

        // Budget already satisfied: nothing else is removed.
        assert!(prune_cache(root, 650, None).is_empty());
        assert!(b.exists() && c.exists());

        // `keep` protects the freshly published file even under a tiny cap.
        let removed = prune_cache(root, 100, Some(&c));
        assert_eq!(removed, vec![b.clone()]);
        assert!(!b.exists());
        assert!(c.exists(), "the just-published target must be kept");
        assert!(staging.exists());

        // Without a protected file, the next prune removes the remaining cover.
        let removed = prune_cache(root, 0, None);
        assert_eq!(removed, vec![c.clone()]);
        assert!(!c.exists());
        assert!(staging.exists());
        // Missing directory is a no-op.
        assert!(prune_cache(&root.join("missing"), 0, None).is_empty());
    }

    #[test]
    fn prune_cache_reclaims_stale_temps_but_keeps_fresh_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cover = root.join("cover.jpg");
        let stale = root.join("old.jpg.123.0.tmp");
        let fresh = root.join("new.jpg.123.1.tmp");
        std::fs::write(&cover, vec![1u8; 300]).unwrap();
        std::fs::write(&stale, vec![2u8; 100]).unwrap();
        std::fs::write(&fresh, vec![3u8; 50]).unwrap();
        let now = SystemTime::now();
        set_mtime(&stale, now - STALE_TEMP_AGE - Duration::from_secs(60));
        set_mtime(&fresh, now - Duration::from_secs(15));

        // Cap 350 fits cover + fresh temp exactly. The stale temp (100 bytes)
        // must be reclaimed instead of counting against the budget and forcing
        // the healthy cover out.
        let removed = prune_cache(root, 350, None);
        assert_eq!(removed, vec![stale.clone()]);
        assert!(
            !stale.exists(),
            "abandoned staging file should be reclaimed"
        );
        assert!(
            fresh.exists(),
            "fresh staging file from an active writer stays"
        );
        assert!(
            cover.exists(),
            "healthy cover must not be evicted once the stale temp is gone"
        );
        assert!(prune_cache(root, 350, None).is_empty());
    }

    #[test]
    fn worker_startup_sweep_removes_stale_temps() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let stale = cache_dir.join("old.jpg.123.0.tmp");
        let fresh = cache_dir.join("new.jpg.123.1.tmp");
        std::fs::write(&stale, vec![1u8; 64]).unwrap();
        std::fs::write(&fresh, vec![2u8; 64]).unwrap();
        let now = SystemTime::now();
        set_mtime(&stale, now - STALE_TEMP_AGE - Duration::from_secs(60));
        set_mtime(&fresh, now - Duration::from_secs(15));

        let _cache = new_test_cache(&cache_dir, egui::Context::default());
        assert!(
            wait_until(Duration::from_secs(2), || !stale.exists()),
            "worker startup sweep should reclaim abandoned staging files"
        );
        assert!(
            fresh.exists(),
            "fresh staging file must survive startup sweep"
        );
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
        let cache = CoverCache::with_config(
            cache_dir,
            egui::Context::default(),
            CacheConfig {
                max_cache_bytes: cap,
                ..CacheConfig::for_loopback_tests()
            },
        );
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
        set_mtime(
            &path_a,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000),
        );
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
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let cache = new_test_cache(&cache_dir, ctx.clone());
        let url = server.url("/recover.jpg");
        let path = cache.cover_path(&url, CoverSize::Thumb);
        std::fs::write(&path, b"corrupt bytes").unwrap();
        assert!(cache.get(&url, CoverSize::Thumb).is_some());

        // Simulate egui holding image state for this cover URI.
        let uri = cover_bytes_uri_for_name(&cache_file_name(&url, CoverSize::Thumb));
        ctx.include_bytes(uri.clone(), good.clone());
        assert!(
            ctx.try_load_texture(
                &uri,
                egui::TextureOptions::LINEAR,
                egui::load::SizeHint::default()
            )
            .is_ok()
        );

        cache.invalidate(&url, CoverSize::Thumb);
        assert!(!path.exists(), "invalidate removes the cached file");
        assert!(
            ctx.try_load_texture(
                &uri,
                egui::TextureOptions::LINEAR,
                egui::load::SizeHint::default()
            )
            .is_err(),
            "invalidate must forget the egui image state for the URI"
        );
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

        // Fixed-sequence formatting is checked separately from the global
        // allocator: other tests also advance NEXT_TEMP_SEQ.
        let first = temp_sibling(&target, 1);
        let second = temp_sibling(&target, 2);
        assert_ne!(first, second);
        assert!(first.to_string_lossy().contains(".1.tmp"));
        assert!(second.to_string_lossy().contains(".2.tmp"));

        // Generated names are unique per call without assuming a sequence value.
        let generated_a = next_temp_sibling(&target);
        let generated_b = next_temp_sibling(&target);
        assert_ne!(generated_a, generated_b);

        for tmp in [&first, &second, &generated_a, &generated_b] {
            assert_eq!(tmp.parent(), target.parent());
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

    // -----------------------------------------------------------------
    // CodeRabbit PR #8 round 2 (bounded final) coverage
    // -----------------------------------------------------------------

    #[test]
    fn worker_prunes_cache_and_forgets_egui_image_state_for_evicted_cover() {
        let jpeg_a = encode_jpeg(48, 48, 4);
        let jpeg_b = encode_jpeg(48, 48, 5);
        let cap = jpeg_a.len().max(jpeg_b.len()) as u64 + 16;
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
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let cache = CoverCache::with_config(
            cache_dir,
            ctx.clone(),
            CacheConfig {
                max_cache_bytes: cap,
                ..CacheConfig::for_loopback_tests()
            },
        );
        let url_a = server.url("/a.jpg");
        let url_b = server.url("/b.jpg");
        let path_a = cache.cover_path(&url_a, CoverSize::Thumb);
        let path_b = cache.cover_path(&url_b, CoverSize::Thumb);
        assert_eq!(cache.get(&url_a, CoverSize::Thumb), None);
        assert!(wait_until(Duration::from_secs(3), || {
            cache.get(&url_a, CoverSize::Thumb).is_some()
        }));
        assert_eq!(std::fs::read(&path_a).unwrap(), jpeg_a);

        // Give egui decoded state for A (as if show_cover had rendered it).
        let uri_a = cover_bytes_uri_for_name(&cache_file_name(&url_a, CoverSize::Thumb));
        ctx.include_bytes(uri_a.clone(), jpeg_a.clone());
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let ready = ctx
                .try_load_texture(
                    &uri_a,
                    egui::TextureOptions::LINEAR,
                    egui::load::SizeHint::default(),
                )
                .is_ok_and(|poll| matches!(poll, egui::load::TexturePoll::Ready { .. }));
            if ready {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "egui state for A was not populated"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Publishing B evicts the older A and must forget A's egui image state.
        set_mtime(
            &path_a,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000),
        );
        assert_eq!(cache.get(&url_b, CoverSize::Thumb), None);
        assert!(wait_until(Duration::from_secs(3), || {
            cache.get(&url_b, CoverSize::Thumb).is_some()
        }));
        assert!(
            wait_until(Duration::from_secs(2), || !path_a.exists()),
            "A should be pruned after B is published"
        );
        assert!(
            wait_until(Duration::from_secs(2), || {
                ctx.try_load_texture(
                    &uri_a,
                    egui::TextureOptions::LINEAR,
                    egui::load::SizeHint::default(),
                )
                .is_err()
            }),
            "pruning a cover must forget its egui image state"
        );
        assert!(path_b.is_file());
    }

    #[test]
    fn clear_forgets_egui_image_state_for_removed_covers() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let cache = new_test_cache(&cache_dir, ctx.clone());
        let id = "clear-egui-333";
        let path = cache.cover_path(id, CoverSize::Thumb);
        let jpeg = encode_jpeg(8, 8, 2);
        std::fs::write(&path, &jpeg).unwrap();
        let uri = cover_bytes_uri_for_name(&cache_file_name(id, CoverSize::Thumb));
        ctx.include_bytes(uri.clone(), jpeg);
        assert!(
            ctx.try_load_texture(
                &uri,
                egui::TextureOptions::LINEAR,
                egui::load::SizeHint::default()
            )
            .is_ok()
        );

        cache.clear().unwrap();
        assert!(!path.exists());
        assert!(
            ctx.try_load_texture(
                &uri,
                egui::TextureOptions::LINEAR,
                egui::load::SizeHint::default()
            )
            .is_err(),
            "clear must forget egui image state for removed covers"
        );
    }

    #[test]
    fn cover_url_allowlist_accepts_only_https_tidal_hosts() {
        for allowed in [
            "https://resources.tidal.com/images/ab/cd/ef/320x320.jpg",
            "https://resources.tidal.com/images/ab/cd/ef/640x640.jpg?token=secret",
            "https://tidal.com/art.jpg",
            "https://cdn.tidal.com/art.jpg",
            "https://RESOURCES.TIDAL.COM./art.jpg",
            "https://resources.tidal.com:443/art.jpg",
        ] {
            assert!(is_trusted_cover_url(allowed), "should allow {allowed}");
        }
        for rejected in [
            "",
            "not a url",
            "resources.tidal.com/images/x.jpg",
            "http://resources.tidal.com/images/x.jpg",
            "ftp://resources.tidal.com/x.jpg",
            "https://evil.example/x.jpg",
            "http://evil.example/x.jpg",
            "https://resources.tidal.com@evil.example/x.jpg",
            "https://user:pass@resources.tidal.com/x.jpg",
            "https://tidal.com.evil.example/x.jpg",
            "https://evil-tidal.com/x.jpg",
            "https://resources.tidal.com:8443/x.jpg",
            "https://127.0.0.1/x.jpg",
            "http://127.0.0.1:8080/x.jpg",
        ] {
            assert!(!is_trusted_cover_url(rejected), "should reject {rejected}");
        }
    }

    #[test]
    fn untrusted_cover_destinations_are_rejected_without_contacting_them() {
        let good = encode_jpeg(8, 8, 6);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let dir = tempfile::tempdir().unwrap();

        // Production CoverCache::new must not contact a plain loopback HTTP URL.
        let prod = CoverCache::new(dir.path().join("prod-covers"), egui::Context::default());
        let loopback = server.url("/prod-loopback.jpg");
        assert_eq!(prod.get(&loopback, CoverSize::Thumb), None);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            server.request_count(),
            0,
            "production CoverCache::new must reject loopback HTTP destinations before sending"
        );
        assert!(!prod.cover_path(&loopback, CoverSize::Thumb).exists());

        // Even the loopback-enabled test cache rejects destinations with
        // userinfo tricks (host is loopback, but credentials are present).
        let test_cache = new_test_cache(&dir.path().join("test-covers"), egui::Context::default());
        let userinfo_trick =
            server
                .url("/trick.jpg")
                .replacen("http://", "http://resources.tidal.com@", 1);
        assert_eq!(test_cache.get(&userinfo_trick, CoverSize::Thumb), None);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            server.request_count(),
            0,
            "userinfo trick URL must be rejected before contacting the loopback server"
        );
        assert_eq!(test_cache.cache_size_bytes(), 0);
    }

    #[test]
    fn failed_fetch_cooldown_blocks_immediate_retry_then_allows_retry_after_backoff() {
        let good = encode_jpeg(8, 8, 7);
        let server = TestServer::start({
            let good = good.clone();
            move |ordinal| {
                if ordinal == 1 {
                    Reply::normal(500, b"nope".to_vec())
                } else {
                    Reply::normal(200, good.clone())
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let backoff = Duration::from_millis(800);
        let cache = CoverCache::with_config(
            cache_dir,
            egui::Context::default(),
            CacheConfig {
                failure_backoff: backoff,
                ..CacheConfig::for_loopback_tests()
            },
        );
        let url = server.url("/flaky.jpg");
        let path = cache.cover_path(&url, CoverSize::Thumb);
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        assert!(wait_until(Duration::from_secs(2), || {
            server.request_count() == 1
        }));
        // Give the worker time to record the failure cooldown (before which
        // gets are still deduplicated by the pending key).
        std::thread::sleep(Duration::from_millis(100));
        // Immediate gets during the cooldown return None without contacting
        // the origin or queueing another attempt.
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            server.request_count(),
            1,
            "cooldown must suppress immediate re-requests of a failing cover"
        );
        assert!(!path.exists());

        // After the cooldown elapses a later get retries and succeeds.
        let found = wait_for_path(&cache, &url, CoverSize::Thumb, Duration::from_secs(3))
            .expect("get should retry after the failure cooldown");
        assert_eq!(found, path);
        assert_eq!(std::fs::read(&path).unwrap(), good);
        assert_eq!(server.request_count(), 2);

        // A successful fetch leaves no cooldown behind: after the file
        // disappears a get queues immediately and succeeds again.
        std::fs::remove_file(&path).unwrap();
        let started = Instant::now();
        assert_eq!(cache.get(&url, CoverSize::Thumb), None);
        let found = wait_for_path(&cache, &url, CoverSize::Thumb, Duration::from_secs(2))
            .expect("recreated cover should fetch without waiting for an old cooldown");
        assert_eq!(found, path);
        assert!(
            started.elapsed() < backoff,
            "no cooldown should apply after a successful fetch"
        );
        assert_eq!(server.request_count(), 3);
    }

    #[test]
    fn invalidate_and_clear_release_failure_cooldown() {
        let good = encode_jpeg(8, 8, 8);
        let server = TestServer::start({
            let good = good.clone();
            move |ordinal| match ordinal {
                1 | 3 => Reply::normal(500, b"fail".to_vec()),
                _ => Reply::normal(200, good.clone()),
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = CoverCache::with_config(
            cache_dir,
            egui::Context::default(),
            CacheConfig {
                failure_backoff: Duration::from_secs(5),
                ..CacheConfig::for_loopback_tests()
            },
        );
        let url1 = server.url("/cooldown-invalidate.jpg");
        assert_eq!(cache.get(&url1, CoverSize::Thumb), None);
        assert!(wait_until(Duration::from_secs(2), || {
            server.request_count() == 1
        }));
        std::thread::sleep(Duration::from_millis(120));
        // Cooldown blocks an immediate retry...
        assert_eq!(cache.get(&url1, CoverSize::Thumb), None);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            server.request_count(),
            1,
            "cooldown should still block retry"
        );
        // ...until an explicit invalidate clears it, letting get recover now.
        cache.invalidate(&url1, CoverSize::Thumb);
        assert_eq!(cache.get(&url1, CoverSize::Thumb), None);
        let found = wait_for_path(&cache, &url1, CoverSize::Thumb, Duration::from_secs(2))
            .expect("invalidate must clear the failure cooldown so get refetches promptly");
        assert_eq!(std::fs::read(&found).unwrap(), good);
        assert_eq!(server.request_count(), 2);

        // Same for clear(): after a failure on another cover, a cleared cache
        // no longer holds a cooldown for it.
        let url2 = server.url("/cooldown-clear.jpg");
        assert_eq!(cache.get(&url2, CoverSize::Thumb), None);
        assert!(wait_until(Duration::from_secs(2), || {
            server.request_count() == 3
        }));
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(cache.get(&url2, CoverSize::Thumb), None);
        cache.clear().unwrap();
        assert_eq!(cache.get(&url2, CoverSize::Thumb), None);
        let found = wait_for_path(&cache, &url2, CoverSize::Thumb, Duration::from_secs(2))
            .expect("clear must clear failure cooldowns so get refetches promptly");
        assert_eq!(std::fs::read(&found).unwrap(), good);
        assert_eq!(server.request_count(), 4);
    }

    #[test]
    fn cancel_pending_aborts_old_jobs_and_new_get_uses_new_generation() {
        let jpeg_a = encode_jpeg(8, 8, 10);
        let jpeg_b = encode_jpeg(16, 16, 11);
        let gate = Arc::new(Gate::new());
        let server = TestServer::start({
            let gate = gate.clone();
            let jpeg_a = jpeg_a.clone();
            let jpeg_b = jpeg_b.clone();
            move |ordinal| {
                if ordinal <= 6 {
                    gate.wait();
                    Reply::normal(200, jpeg_a.clone())
                } else {
                    Reply::normal(200, jpeg_b.clone())
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("covers");
        let cache = new_test_cache(&cache_dir, egui::Context::default());
        let stalled: Vec<String> = (0..6)
            .map(|i| server.url(&format!("/stalled-{i}.jpg")))
            .collect();
        for url in &stalled {
            assert_eq!(cache.get(url, CoverSize::Thumb), None);
        }
        assert!(
            wait_until(Duration::from_secs(3), || server.active() == 6),
            "six old-generation requests should be in flight, active = {}",
            server.active()
        );
        // Seventh old-generation job is queued behind the six semaphore permits.
        let queued_url = server.url("/queued-old.jpg");
        assert_eq!(cache.get(&queued_url, CoverSize::Thumb), None);

        // Session ends: revoke all accepted cover work.
        cache.cancel_pending();
        gate.release();

        // Old in-flight responses must not publish, and the queued aborted job
        // must never even reach the origin (only the original six requests).
        assert!(
            wait_until(Duration::from_secs(1), || server.active() == 0),
            "stalled old requests should finish after the gate opens"
        );
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(
            server.request_count(),
            6,
            "queued old-generation job must abort before contacting the origin"
        );
        assert_eq!(
            std::fs::read_dir(&cache_dir).unwrap().count(),
            0,
            "no old-generation job may publish a file after cancel_pending"
        );

        // A new get after cancel uses the new generation and works normally.
        assert_eq!(cache.get(&stalled[0], CoverSize::Thumb), None);
        let found = wait_for_path(
            &cache,
            &stalled[0],
            CoverSize::Thumb,
            Duration::from_secs(3),
        )
        .expect("new-generation get after cancel_pending should fetch");
        assert_eq!(std::fs::read(&found).unwrap(), jpeg_b);
        assert_eq!(server.request_count(), 7);
    }

    fn encode_rgb_image(
        width: u32,
        height: u32,
        pixels: impl Fn(u32, u32) -> [u8; 3],
    ) -> image::RgbImage {
        image::RgbImage::from_fn(width, height, |x, y| image::Rgb(pixels(x, y)))
    }

    fn encode_image(image: &image::RgbImage, format: image::ImageFormat) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image.clone())
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    #[test]
    fn artwork_palette_extracts_dominant_and_distinct_accent() {
        // Three quarters red, one quarter blue: red dominates and blue is the
        // distinct accent.
        let two_tone = encode_rgb_image(
            32,
            32,
            |x, _| {
                if x < 24 { [220, 30, 40] } else { [30, 80, 230] }
            },
        );
        let png = encode_image(&two_tone, image::ImageFormat::Png);
        let palette = extract_artwork_palette(&png).expect("valid PNG palette");
        assert!(
            palette.dominant[0] > 180 && palette.dominant[1] < 70 && palette.dominant[2] < 80,
            "dominant should be red: {:?}",
            palette
        );
        assert!(
            palette.accent[2] > 180 && palette.accent[0] < 90,
            "accent should be blue: {:?}",
            palette
        );
        assert_ne!(palette.dominant, palette.accent);

        // JPEG decoding goes through the same bounded path.
        let jpeg = encode_image(&two_tone, image::ImageFormat::Jpeg);
        let palette_jpeg = extract_artwork_palette(&jpeg).expect("valid JPEG palette");
        assert!(palette_jpeg.dominant[0] > 160 && palette_jpeg.accent[2] > 160);

        // Solid color: dominant and accent are the same color.
        let solid = encode_image(
            &encode_rgb_image(16, 16, |_, _| [30, 200, 220]),
            image::ImageFormat::Png,
        );
        let palette = extract_artwork_palette(&solid).expect("solid palette");
        assert_eq!(palette.dominant, [30, 200, 220]);
        assert_eq!(palette.accent, [30, 200, 220]);

        // Grayscale stays neutral (no invented hue).
        let gray = encode_image(
            &encode_rgb_image(16, 16, |x, _| {
                let v = 40 + (x * 12) as u8;
                [v, v, v]
            }),
            image::ImageFormat::Png,
        );
        let palette = extract_artwork_palette(&gray).expect("gray palette");
        let [r, g, b] = palette.dominant;
        assert!(r.abs_diff(g) <= 1 && g.abs_diff(b) <= 1, "{palette:?}");
    }

    #[test]
    fn artwork_palette_rejects_transparent_and_corrupt_images() {
        assert!(extract_artwork_palette(b"").is_none());
        assert!(extract_artwork_palette(b"not an image at all").is_none());

        let transparent = image::RgbaImage::from_pixel(8, 8, image::Rgba([200, 10, 10, 0]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(transparent)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        assert!(
            extract_artwork_palette(&bytes).is_none(),
            "fully transparent image has no visible palette"
        );
    }

    #[test]
    fn palette_cache_reads_cached_cover_and_invalidates() {
        let dir = tempfile::tempdir().unwrap();
        let cache = new_test_cache_without_worker(dir.path());
        let cover = "https://resources.tidal.com/images/abc/cover.jpg";
        let red = encode_image(
            &encode_rgb_image(16, 16, |_, _| [230, 20, 30]),
            image::ImageFormat::Png,
        );
        let blue = encode_image(
            &encode_rgb_image(16, 16, |_, _| [20, 40, 230]),
            image::ImageFormat::Png,
        );
        let path = cache.cover_path(cover, CoverSize::Thumb);

        // Missing cached file: no palette and no cached negative result.
        assert!(cache.palette(cover, CoverSize::Thumb).is_none());
        std::fs::write(&path, &red).unwrap();
        let palette = cache.palette(cover, CoverSize::Thumb).expect("red palette");
        assert!(palette.dominant[0] > 200);

        // Replacing the file behind the cache's back does not re-decode until
        // the entry is invalidated.
        std::fs::write(&path, &blue).unwrap();
        let cached = cache.palette(cover, CoverSize::Thumb).expect("cached red");
        assert!(
            cached.dominant[0] > 200,
            "palette must be served from memory"
        );
        cache.invalidate(cover, CoverSize::Thumb);
        assert!(cache.palette(cover, CoverSize::Thumb).is_none());
        std::fs::write(&path, &blue).unwrap();
        let palette = cache
            .palette(cover, CoverSize::Thumb)
            .expect("blue palette");
        assert!(palette.dominant[2] > 200);

        // Clearing the cache drops both files and in-memory palettes.
        cache.clear().unwrap();
        assert!(cache.palette(cover, CoverSize::Thumb).is_none());
        assert!(shared_guard(&cache.shared).palettes.is_empty());
    }

    #[test]
    fn palette_cache_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let cache = new_test_cache_without_worker(dir.path());
        let png = encode_image(
            &encode_rgb_image(4, 4, |_, _| [120, 80, 200]),
            image::ImageFormat::Png,
        );
        for index in 0..(PALETTE_CACHE_CAPACITY + 8) {
            let cover = format!("https://resources.tidal.com/images/c{index}/cover.jpg");
            std::fs::write(cache.cover_path(&cover, CoverSize::Thumb), &png).unwrap();
            assert!(cache.palette(&cover, CoverSize::Thumb).is_some());
            assert!(
                shared_guard(&cache.shared).palettes.len() <= PALETTE_CACHE_CAPACITY,
                "palette cache exceeded its bound"
            );
        }
    }
}
