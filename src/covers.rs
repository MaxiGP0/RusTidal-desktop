//! Cover art disk cache and background download worker.
//!
//! [`CoverCache::get`] is a non-blocking cache lookup: a hit returns the file
//! on disk, a miss queues a single deduplicated download on a background
//! thread (current-thread Tokio runtime, at most [`MAX_CONCURRENT_FETCHES`]
//! concurrent requests) and returns `None`. When a download finishes the
//! worker writes the image atomically and calls `request_repaint()` so the next
//! frame picks up the cached file.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Context;
use tokio::sync::{Semaphore, mpsc};

use crate::api::cover_art_url;
use crate::config::atomic_write;

/// Maximum number of simultaneous cover downloads in the worker.
pub const MAX_CONCURRENT_FETCHES: usize = 6;

/// Network timeouts for a single cover download so a stuck connection never
/// pins a worker slot forever.
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest readable prefix kept from the cover identifier or URL tail.
const READABLE_PREFIX_MAX: usize = 24;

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
/// runtime is then dropped, cancelling any in-flight request instead of
/// blocking shutdown.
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
        if let Err(err) = std::fs::create_dir_all(&cache_dir) {
            tracing::warn!(
                "no se pudo crear la carpeta de portadas {}: {err}",
                cache_dir.display()
            );
        }
        let pending: SharedPending = Arc::new(Mutex::new(HashSet::new()));
        let (tx, rx) = mpsc::unbounded_channel();
        let spawned = {
            let pending = pending.clone();
            std::thread::Builder::new()
                .name("cover-cache".to_owned())
                .spawn(move || run_worker(rx, ctx, pending))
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
        // Closing the job channel ends the worker's recv loop; dropping the
        // runtime cancels in-flight fetches so shutdown never waits on I/O.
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

/// Worker thread entry point: builds the current-thread Tokio runtime and HTTP
/// client, then dispatches queued jobs onto tasks bounded by a semaphore.
fn run_worker(
    mut rx: mpsc::UnboundedReceiver<FetchJob>,
    ctx: egui::Context,
    pending: SharedPending,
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
                    ctx.request_repaint();
                }
            });
        }
    });
}

/// Downloads `job.cover` via its CDN/full URL and atomically stores a
/// non-empty 2xx body at `job.path`. Logs only the sanitized cache file name
/// and URL-free error text (never query strings or credentials).
async fn fetch_and_store(client: &reqwest::Client, job: &FetchJob) -> bool {
    let url = cover_art_url(&job.cover, job.size.px());
    let response = match client.get(&url).send().await {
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
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::debug!(
                "no se pudo leer la portada {}: {}",
                job.name,
                err.without_url()
            );
            return false;
        }
    };
    if bytes.is_empty() {
        tracing::debug!("la portada {} llegó vacía", job.name);
        return false;
    }
    match atomic_write(&job.path, &bytes) {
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
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    const POLL: Duration = Duration::from_millis(10);

    /// Waits up to `timeout` for `cond` to become true.
    fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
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

    /// One-shot gate used to park early HTTP responses so the test can observe
    /// in-flight/pending behaviour. Bounded wait so a failing test never hangs.
    struct Gate {
        released: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        fn new() -> Self {
            Self {
                released: Mutex::new(false),
                cv: Condvar::new(),
            }
        }

        fn release(&self) {
            *self.released.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.cv.notify_all();
        }

        fn wait(&self) {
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

    /// Minimal loopback HTTP server for cover download tests. Each accepted
    /// connection is answered by `handler(ordinal)` (1-based accept order);
    /// every handler runs on its own thread so concurrent downloads are
    /// observable.
    struct TestServer {
        addr: SocketAddr,
        requests: Arc<AtomicUsize>,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        accept: Option<std::thread::JoinHandle<()>>,
        connections: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    }

    impl TestServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(usize) -> (u16, &'static [u8]) + Send + Sync + 'static,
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
                                    let (code, body) = handler(ordinal);
                                    active.fetch_sub(1, Ordering::SeqCst);
                                    let reason = match code {
                                        200 => "OK",
                                        404 => "Not Found",
                                        500 => "Internal Server Error",
                                        _ => "Status",
                                    };
                                    let head = format!(
                                        "HTTP/1.1 {code} {reason}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = stream.write_all(head.as_bytes());
                                    let _ = stream.write_all(body);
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

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }

        fn request_count(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        fn active(&self) -> usize {
            self.active.load(Ordering::SeqCst)
        }

        fn max_active(&self) -> usize {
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
        let gate = Arc::new(Gate::new());
        let server = TestServer::start({
            let gate = gate.clone();
            move |ordinal| {
                if ordinal == 1 {
                    gate.wait();
                    (500, b"temporary failure".as_slice())
                } else {
                    (200, b"GOOD".as_slice())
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
        assert_eq!(std::fs::read(&path).unwrap(), b"GOOD");
        assert_eq!(
            server.request_count(),
            2,
            "exactly one failed fetch plus one successful retry"
        );
    }

    #[test]
    fn fetch_downloads_full_url_cover_and_writes_atomic_file() {
        const BODY: &[u8] = b"JPEG"; // 4 bytes
        let server = TestServer::start(|_| (200, BODY));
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
        let deadline = Instant::now() + Duration::from_secs(3);
        let found = loop {
            if let Some(path) = cache.get(&url, CoverSize::Thumb) {
                break path;
            }
            assert!(
                Instant::now() < deadline,
                "cover download did not complete within 3 s"
            );
            std::thread::sleep(Duration::from_millis(15));
        };

        assert_eq!(found, expected_path);
        assert_eq!(found.parent(), Some(cache_dir.as_path()));
        assert_eq!(
            found.file_name().and_then(|n| n.to_str()),
            Some(expected_name.as_str())
        );
        assert_eq!(std::fs::read(&found).unwrap(), BODY);
        assert_eq!(cache.cache_size_bytes(), BODY.len() as u64);

        // Atomic write leaves no temp artifacts behind.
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
        let gate = Arc::new(Gate::new());
        let server = TestServer::start({
            let gate = gate.clone();
            move |_| {
                gate.wait();
                (200, b"ART!".as_slice())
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
            b"ART!"
        );
    }

    #[test]
    fn worker_limits_concurrent_fetches_to_six() {
        let gate = Arc::new(Gate::new());
        let server = TestServer::start({
            let gate = gate.clone();
            move |_| {
                gate.wait();
                (200, b"IMG".as_slice())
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
        assert_eq!(cache.cache_size_bytes(), 9 * 3);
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
}
