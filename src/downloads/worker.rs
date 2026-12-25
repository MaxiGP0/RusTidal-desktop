//! Background download worker: queueing, stream-resolution handshake, streamed
//! HTTP downloads, tagging, index publication, cancellation/removal and
//! startup reconciliation under the downloads-store ownership lock.
//!
//! # Store contract (Task 19 integration)
//!
//! 1. The worker acquires [`super::store::DownloadsLock::try_acquire`] for
//!    `paths.downloads_file()` **before** loading, pruning, cleaning, saving
//!    or accepting jobs, and holds it for its whole lifetime. On `Busy`/`Io` it
//!    emits [`DownloadEvent::Unavailable`] without touching any file and exits.
//! 2. The index is loaded with [`DownloadIndex::load`]; load errors
//!    (`Busy`/`Io`/`Quarantine`) emit [`DownloadEvent::Unavailable`] without
//!    pruning, cleaning or saving over the on-disk bytes. The `initial_index`
//!    argument is accepted for interface compatibility but never trusted over
//!    the disk-loaded index (a stale App snapshot must not resurrect entries).
//! 3. Startup reconciles under the lock: `lock.cleanup_orphan_parts()` (journal
//!    driven), `index.prune_missing()`, save if pruned, then emits a full
//!    `Index` snapshot even when unchanged so the App learns existing entries.
//! 4. Each job reserves its staging/final paths through
//!    `lock.reserve_target_path_avoiding(root, rel, track_id, &occupied)`
//!    where `occupied` holds the other index entries' recorded final targets
//!    (so a new job never claims a name still owned by an indexed entry whose
//!    file is temporarily absent). The `.part` is written, tagged on a blocking
//!    thread with the journal-aware `lock.write_tags_reserved(...)` (the store
//!    reserves the temp pathname, records its identity before copying, swaps
//!    it onto the part and finalizes the proof, so a crash at any point leaves
//!    only provably owned files), then renamed onto the reserved target.
//!    Cancel never deletes a `.part` while the old task can still write it:
//!    cancellation is cooperative and the staging file stays reserved until
//!    the task reports `Ended` (tasks clean their own staging file).
//!    Published files are never touched by cancel/failure/shutdown cleanup.
//! 5. Every index mutation is persisted with `index.save(&paths.downloads_file())`
//!    (briefly retrying `Busy`); `Completed`/`Removed` are emitted only after
//!    the save succeeded. Publication is write-ahead: the index entry pointing
//!    at the final target (including `file_identity`, the strong OS identity of
//!    the tagged staging file, which rename preserves) is saved while the
//!    journal-owned `.part` still exists, then the `.part` is renamed onto the
//!    target. A crash between the two steps leaves a journal-proven part plus
//!    an entry whose target is missing, which startup reconciliation cleans
//!    (`cleanup_orphan_parts` then `prune_missing`); a crash after the rename
//!    leaves the indexed target and only a stale journal entry. If the rename
//!    fails after the write-ahead save, the previous index is saved back and
//!    the job fails.
//! 6. Stream resolution is matched by an `attempt` token carried through
//!    `NeedStream { track_id, attempt }`, `PendingKind::DownloadStream`, and
//!    `StreamResolved { track_id, attempt, result }`; a fresh attempt is issued
//!    for every job start, resolve retry and reauth, so responses from a
//!    cancelled/replaced job or older attempt are ignored.
//! 7. Cover bodies are streamed with a hard byte bound even when the response
//!    omits `Content-Length`; tagging/file work runs via `spawn_blocking` so
//!    the async worker loop stays responsive, and cancellation waits for the
//!    blocking write to stop before releasing the staging pathname.
//! 8. `Remove` verifies the indexed file's OS identity against the persisted
//!    `DownloadEntry.file_identity` before unlinking (and refuses legacy
//!    entries without proof); missing files count as removed, while a replaced
//!    foreign file is preserved with the entry intact and a sanitized failure.
//! 9. `CancelAllPending` retires every non-terminal job when the auth session
//!    ends/is replaced (emitting `Job Cancelled` for each job and a final
//!    `PendingCleared` marker on the event channel). App closes its NeedStream
//!    gate before sending it and only reopens it when `PendingCleared` arrives,
//!    so a surviving job can never be resolved with a successor login.
//! 10. `SetDownloadDir` changes the root for jobs whose download starts after
//!    the command (`start_download` captures the root into the job reservation);
//!    jobs already downloading keep their reserved root and published entries
//!    keep their own recorded root, so changing the folder never migrates or
//!    invalidates existing downloads.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::api::models::{DeliveredQuality, StreamCodec, cover_art_url};
use crate::api::{ApiError, StreamInfo, Track};
use crate::config::Paths;
use crate::covers::cover_destination_allowed;

use super::store::{
    DownloadEntry, DownloadIndex, DownloadLoadError, DownloadsLock, DownloadsLockError,
    file_identity, track_rel_path_with_disc,
};

/// Commands accepted by the download worker.
#[derive(Clone, Debug)]
pub enum DownloadCmd {
    EnqueueTracks {
        tracks: Vec<Track>,
        album_id: Option<u64>,
    },
    StreamResolved {
        track_id: u64,
        /// Attempt token copied verbatim from the matching
        /// [`DownloadEvent::NeedStream`]; responses for any other attempt are
        /// ignored.
        attempt: u64,
        result: Result<StreamInfo, ApiError>,
    },
    Cancel {
        track_id: u64,
    },
    /// Session ended or was replaced: cancel every queued/waiting/downloading/
    /// tagging job (removing their owned staging files) while keeping the
    /// completed index untouched. Emits `Job Cancelled` for each retired job
    /// followed by [`DownloadEvent::PendingCleared`].
    CancelAllPending,
    Remove {
        track_id: u64,
    },
    SetConcurrency(u8),
    /// Changes the root folder used by jobs that start afterwards (stream
    /// resolved / download started). Completed entries keep their own recorded
    /// root and no files are migrated; a job already downloading keeps the
    /// root it reserved.
    SetDownloadDir(PathBuf),
    Shutdown,
}

/// Observable state of one download job.
#[derive(Clone, Debug, PartialEq)]
pub enum DownloadJobState {
    Queued,
    Resolving,
    Downloading { received: u64, total: Option<u64> },
    Tagging,
    Failed(String),
    Cancelled,
}

/// Events emitted by the download worker.
#[derive(Debug)]
pub enum DownloadEvent {
    Job {
        track_id: u64,
        title: String,
        state: DownloadJobState,
    },
    /// Worker asks the App to resolve the stream for `track_id`; the job waits
    /// for a [`DownloadCmd::StreamResolved`] carrying the same `attempt`.
    NeedStream {
        track_id: u64,
        attempt: u64,
    },
    /// Full index snapshot after startup reconciliation or any mutation.
    Index(DownloadIndex),
    Completed(DownloadEntry),
    Removed {
        track_id: u64,
    },
    /// Additive (Task 19 fix round 2): emitted after [`DownloadCmd::CancelAllPending`]
    /// retired every non-terminal job. On the ordered event channel it acts as
    /// a barrier: any `NeedStream` emitted before it belongs to the previous
    /// session and must not be resolved with a successor login; `NeedStream`
    /// events for jobs enqueued after the command always arrive after it.
    PendingCleared,
    /// Additive (Task 19 hardening): the worker could not acquire the store
    /// ownership lock or could not load the index. No files or index bytes were
    /// modified, no jobs are accepted, and the worker exits (closing both
    /// channels). The App surfaces a localized error/read-only state.
    Unavailable(String),
}

/// Settings used when spawning the worker.
#[derive(Clone, Debug)]
pub struct DownloadSettings {
    pub download_dir: PathBuf,
    pub concurrency: u8,
}

/// Cheap command handle to the download worker. Dropping it (or calling
/// [`DownloadHandle::shutdown`]) asks the worker to stop.
pub struct DownloadHandle {
    pub cmds: UnboundedSender<DownloadCmd>,
    processed_enqueues: Arc<AtomicU64>,
}

impl DownloadHandle {
    pub fn new(cmds: UnboundedSender<DownloadCmd>) -> Self {
        Self {
            cmds,
            processed_enqueues: Arc::new(AtomicU64::new(0)),
        }
    }

    fn with_counter(
        cmds: UnboundedSender<DownloadCmd>,
        processed_enqueues: Arc<AtomicU64>,
    ) -> Self {
        Self {
            cmds,
            processed_enqueues,
        }
    }

    /// Number of `EnqueueTracks` commands this worker has processed.
    pub fn processed_enqueue_count(&self) -> u64 {
        self.processed_enqueues.load(Ordering::SeqCst)
    }

    pub fn shutdown(&self) {
        let _ = self.cmds.send(DownloadCmd::Shutdown);
    }
}

impl Drop for DownloadHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

const MIN_CONCURRENCY: u8 = 1;
const MAX_CONCURRENCY: u8 = 4;
/// Backoff before retrying a failed stream resolution or a failed fetch, and
/// before an HTTP 403/410 asks for a fresh stream.
const RETRY_BACKOFF: Duration = Duration::from_millis(500);
const MAX_RESOLVE_RETRIES: u8 = 2;
const MAX_FETCH_RETRIES: u8 = 2;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
const COVER_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum idle time between streamed body chunks (bounded hang protection).
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_COVER_BYTES: usize = 8 * 1024 * 1024;
const INDEX_SAVE_ATTEMPTS: u32 = 10;
const INDEX_SAVE_RETRY_DELAY: Duration = Duration::from_millis(25);

// Sanitized job failure messages (no URLs, tokens or secrets).
const MSG_UNAUTHORIZED: &str = "sesión expirada";
const MSG_RESOLVE_FAILED: &str = "no se pudo resolver el audio";
const MSG_STREAM_EXPIRED: &str = "el enlace de descarga expiró";
const MSG_FETCH_FAILED: &str = "no se pudo descargar el archivo";
const MSG_RESERVE_FAILED: &str = "no se pudo reservar el archivo";
const MSG_PUBLISH_FAILED: &str = "no se pudo publicar el archivo";
const MSG_SAVE_FAILED: &str = "no se pudo guardar el índice";
const MSG_DELETE_FAILED: &str = "no se pudo eliminar el archivo";
const MSG_IDENTITY_MISMATCH: &str =
    "el archivo descargado ya no coincide con la identidad registrada";
const MSG_VERIFY_FAILED: &str = "no se pudo verificar la propiedad del archivo descargado";
const MSG_PUBLISH_IDENTITY_FAILED: &str = "no se pudo registrar la identidad del archivo publicado";
const MSG_LOCK_UNAVAILABLE: &str = "bloqueo de descargas ocupado o no disponible";
const MSG_LOAD_UNAVAILABLE: &str = "no se pudo cargar el índice de descargas";

/// Spawns the download worker thread. See the module docs for the store
/// contract and the `initial_index` semantics.
pub fn spawn_download_worker(
    paths: Paths,
    settings: DownloadSettings,
    initial_index: DownloadIndex,
    ctx: egui::Context,
) -> (DownloadHandle, UnboundedReceiver<DownloadEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let processed_enqueues = Arc::new(AtomicU64::new(0));
    let handle = DownloadHandle::with_counter(cmd_tx, Arc::clone(&processed_enqueues));
    let thread_ctx = ctx.clone();
    let spawn_result = std::thread::Builder::new()
        .name("tidal-downloads".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("tidal-download-io")
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    tracing::error!(reason = %err, "no se pudo iniciar el runtime de descargas");
                    emit_unavailable(&event_tx, &thread_ctx, MSG_LOAD_UNAVAILABLE);
                    return;
                }
            };
            runtime.block_on(run_worker(
                paths,
                settings,
                initial_index,
                thread_ctx,
                cmd_rx,
                event_tx,
                processed_enqueues,
            ));
            // Never block process exit on lingering DNS/blocking work.
            runtime.shutdown_background();
        });
    if let Err(err) = spawn_result {
        tracing::error!(reason = %err, "no se pudo iniciar el hilo de descargas");
        // The closure (and with it the event sender) was dropped, so the App
        // observes a closed event channel and surfaces the unavailable state.
    }
    (handle, event_rx)
}

fn emit_unavailable(events: &UnboundedSender<DownloadEvent>, ctx: &egui::Context, reason: &str) {
    let _ = events.send(DownloadEvent::Unavailable(reason.to_owned()));
    ctx.request_repaint();
}

fn sanitize_reason(err: &anyhow::Error) -> String {
    let text = format!("{err:#}");
    text.replace(['\r', '\n'], " ")
}

fn is_busy(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<DownloadsLockError>(),
        Some(DownloadsLockError::Busy)
    )
}

/// Saves `index`, briefly retrying operation-lock `Busy` contention. Never
/// overwrites a foreign/corrupt index (only `Busy` is retried).
async fn save_index_with_retry(index: &DownloadIndex, path: &Path) -> anyhow::Result<()> {
    for attempt in 0..INDEX_SAVE_ATTEMPTS {
        match index.save(path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                if is_busy(&err) && attempt + 1 < INDEX_SAVE_ATTEMPTS {
                    tokio::time::sleep(INDEX_SAVE_RETRY_DELAY).await;
                    continue;
                }
                return Err(err);
            }
        }
    }
    unreachable!("loop returns on the last attempt")
}

#[derive(Clone)]
struct Reservation {
    root: PathBuf,
    target: PathBuf,
    part: PathBuf,
    rel: PathBuf,
}

/// Cooperative cancellation shared by the worker loop and one download task:
/// an `AtomicBool` checked synchronously inside the blocking tag closure plus a
/// `watch` channel that wakes async waits (`send`/`chunk`/backoff/cover) so the
/// task can stop and clean up its own staging file without `JoinHandle::abort`
/// (aborting a task does not stop an in-flight `spawn_blocking` call).
#[derive(Clone)]
struct CancelHandle {
    flag: Arc<AtomicBool>,
    tx: watch::Sender<bool>,
}

impl CancelHandle {
    fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            tx,
        }
    }

    fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        let _ = self.tx.send(true);
    }

    fn flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }

    fn subscribe(&self) -> watch::Receiver<bool> {
        self.tx.subscribe()
    }
}

/// A cancelled job whose task has not finished yet: its staging file stays
/// reserved (and untouched) until the task ends, so a replacement download can
/// never claim the same `.part` pathname while the old task still writes it.
struct RetiringTask {
    handle: Option<JoinHandle<()>>,
    part: Option<PathBuf>,
}

struct Job {
    track: Track,
    title: String,
    album_id: Option<u64>,
    multi_disc: bool,
    state: DownloadJobState,
    waiting_stream: bool,
    /// Attempt token of the current `NeedStream`/`StreamResolved` handshake.
    /// Renewed for every fresh handshake (job start, resolve retry, reauth) so
    /// late responses from an earlier attempt are ignored.
    attempt: u64,
    /// True once an HTTP 403/410 already triggered a stream re-resolution.
    re_resolved: bool,
    resolve_failures: u8,
    /// Token of the current task (download attempt / retry timer).
    task_token: u64,
    handle: Option<JoinHandle<()>>,
    /// Cooperative cancellation shared with the current task.
    task_cancel: Option<CancelHandle>,
    /// Set by the task wrapper once `run_download_task` returned (no more
    /// staging-file operations after this point).
    task_done: Option<Arc<AtomicBool>>,
    reservation: Option<Reservation>,
    codec: Option<StreamCodec>,
    delivered: DeliveredQuality,
}

enum TaskUpdate {
    Progress {
        track_id: u64,
        token: u64,
        received: u64,
        total: Option<u64>,
    },
    Tagging {
        track_id: u64,
        token: u64,
    },
    RetryResolve {
        track_id: u64,
        token: u64,
    },
    Reauth {
        track_id: u64,
        token: u64,
    },
    Failed {
        track_id: u64,
        token: u64,
        message: &'static str,
    },
    Ready {
        track_id: u64,
        token: u64,
        bytes: u64,
    },
    /// Sent by the task wrapper after `run_download_task` finished (for every
    /// outcome); removes a retiring cancelled job. `part_removed` tells whether
    /// the task already deleted its own staging file: if so the worker must
    /// NOT delete the pathname again (a newer reservation might already own
    /// it), otherwise the old part is still on disk and is removed here.
    Ended {
        token: u64,
        part_removed: bool,
    },
}

struct Worker {
    paths: Paths,
    settings: DownloadSettings,
    concurrency: u8,
    index: DownloadIndex,
    jobs: BTreeMap<u64, Job>,
    queue: VecDeque<u64>,
    /// Cancelled jobs whose tasks are still winding down (staging files held).
    retiring: BTreeMap<u64, RetiringTask>,
    /// Ownership guard held for the worker's whole lifetime (shared with the
    /// blocking tagging closure for journal ownership refresh).
    lock: Arc<DownloadsLock>,
    client: reqwest::Client,
    /// Dedicated client for cover downloads: redirects are disabled so every
    /// hop is checked against the cover destination policy before connecting.
    cover_client: Option<reqwest::Client>,
    events: UnboundedSender<DownloadEvent>,
    ctx: egui::Context,
    task_tx: UnboundedSender<TaskUpdate>,
    next_token: u64,
}

async fn run_worker(
    paths: Paths,
    settings: DownloadSettings,
    _initial_index: DownloadIndex,
    ctx: egui::Context,
    mut cmd_rx: UnboundedReceiver<DownloadCmd>,
    events: UnboundedSender<DownloadEvent>,
    processed_enqueues: Arc<AtomicU64>,
) {
    let index_path = paths.downloads_file();
    // 1. Ownership lock FIRST, held for the worker's whole lifetime.
    let lock = Arc::new(match DownloadsLock::try_acquire(&index_path) {
        Ok(lock) => lock,
        Err(DownloadsLockError::Busy) => {
            tracing::warn!("bloqueo de descargas ocupado por otra instancia u operación");
            emit_unavailable(&events, &ctx, MSG_LOCK_UNAVAILABLE);
            return;
        }
        Err(DownloadsLockError::Io(err)) => {
            tracing::warn!(reason = ?err.kind(), "no se pudo abrir el bloqueo de descargas");
            emit_unavailable(&events, &ctx, MSG_LOCK_UNAVAILABLE);
            return;
        }
    });
    // 2. Load under the ownership lock; never prune/save/clean on error.
    let mut index = match DownloadIndex::load(&index_path) {
        Ok(index) => index,
        Err(DownloadLoadError::Busy) => {
            tracing::warn!("índice de descargas ocupado por otra operación; no se modifica");
            emit_unavailable(&events, &ctx, MSG_LOAD_UNAVAILABLE);
            return;
        }
        Err(DownloadLoadError::Io(err)) => {
            tracing::warn!(reason = ?err.kind(), "no se pudo leer el índice de descargas");
            emit_unavailable(&events, &ctx, MSG_LOAD_UNAVAILABLE);
            return;
        }
        Err(DownloadLoadError::Quarantine) => {
            tracing::warn!("no se pudo cuarentenar el índice de descargas corrupto");
            emit_unavailable(&events, &ctx, MSG_LOAD_UNAVAILABLE);
            return;
        }
    };
    // 3. Reconcile: journal-driven orphan cleanup FIRST (removes journal-proven
    //    staging files, including tagged parts whose index entry was committed
    //    before a crash and never renamed), then prune entries whose final
    //    target is missing/concluded absent, then persist the pruned index.
    let cleaned = lock.cleanup_orphan_parts();
    if !cleaned.is_empty() {
        tracing::info!(
            count = cleaned.len(),
            "partes de descarga huérfanas eliminadas al iniciar"
        );
    }
    let pruned = index.prune_missing();
    if !pruned.is_empty() {
        tracing::info!(
            count = pruned.len(),
            "entradas de descarga ausentes depuradas al iniciar"
        );
        if let Err(err) = save_index_with_retry(&index, &index_path).await {
            tracing::warn!(reason = %sanitize_reason(&err), "no se pudo guardar el índice depurado");
        }
    }

    let client = match reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            tracing::warn!(reason = %err, "no se pudo crear el cliente HTTP de descargas");
            reqwest::Client::new()
        }
    };
    let cover_client = match build_cover_client() {
        Ok(client) => Some(client),
        Err(err) => {
            tracing::warn!(
                reason = %err,
                "no se pudo crear el cliente HTTP de portadas; las descargas seguirán sin portada"
            );
            None
        }
    };
    let DownloadSettings {
        download_dir,
        concurrency,
    } = settings;
    let concurrency = concurrency.clamp(MIN_CONCURRENCY, MAX_CONCURRENCY);
    let (task_tx, mut task_rx) = mpsc::unbounded_channel();
    let mut worker = Worker {
        paths,
        settings: DownloadSettings {
            download_dir,
            concurrency,
        },
        concurrency,
        index,
        jobs: BTreeMap::new(),
        queue: VecDeque::new(),
        retiring: BTreeMap::new(),
        lock,
        client,
        cover_client,
        events,
        ctx,
        task_tx,
        next_token: 1,
    };
    // Emit the reconciled snapshot even when unchanged so the App learns the
    // existing downloaded entries on startup/restart.
    let snapshot = worker.index.clone();
    worker.emit(DownloadEvent::Index(snapshot));
    worker
        .run(&mut cmd_rx, &mut task_rx, &processed_enqueues)
        .await;
    worker.shutdown_tasks().await;
}

impl Worker {
    fn emit(&self, ev: DownloadEvent) {
        if self.events.send(ev).is_ok() {
            self.ctx.request_repaint();
        }
    }

    fn next_token(&mut self) -> u64 {
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1).max(1);
        token
    }

    fn active_count(&self) -> usize {
        self.jobs
            .values()
            .filter(|job| {
                matches!(
                    job.state,
                    DownloadJobState::Resolving
                        | DownloadJobState::Downloading { .. }
                        | DownloadJobState::Tagging
                )
            })
            .count()
    }

    async fn run(
        &mut self,
        cmd_rx: &mut UnboundedReceiver<DownloadCmd>,
        task_rx: &mut UnboundedReceiver<TaskUpdate>,
        processed_enqueues: &AtomicU64,
    ) {
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    Some(cmd) => {
                        if !self.handle_cmd(cmd, processed_enqueues).await {
                            break;
                        }
                    }
                    // All handles dropped: treat as graceful shutdown.
                    None => break,
                },
                update = task_rx.recv() => {
                    if let Some(update) = update {
                        self.handle_task_update(update).await;
                    }
                }
            }
        }
    }

    async fn handle_cmd(&mut self, cmd: DownloadCmd, processed_enqueues: &AtomicU64) -> bool {
        match cmd {
            DownloadCmd::EnqueueTracks { tracks, album_id } => {
                self.enqueue(tracks, album_id);
                processed_enqueues.fetch_add(1, Ordering::SeqCst);
            }
            DownloadCmd::StreamResolved {
                track_id,
                attempt,
                result,
            } => {
                self.on_stream_resolved(track_id, attempt, result);
            }
            DownloadCmd::Cancel { track_id } => self.cancel(track_id),
            DownloadCmd::CancelAllPending => self.cancel_all_pending(),
            DownloadCmd::Remove { track_id } => self.remove(track_id).await,
            DownloadCmd::SetConcurrency(value) => {
                self.concurrency = value.clamp(MIN_CONCURRENCY, MAX_CONCURRENCY);
                self.schedule();
            }
            DownloadCmd::SetDownloadDir(dir) => self.settings.download_dir = dir,
            DownloadCmd::Shutdown => return false,
        }
        true
    }

    fn enqueue(&mut self, tracks: Vec<Track>, album_id: Option<u64>) {
        let multi_disc = tracks.iter().any(|t| t.disc_number.unwrap_or(1) > 1);
        for track in tracks {
            let track_id = track.id;
            if self.index.get(track_id).is_some() || self.jobs.contains_key(&track_id) {
                continue;
            }
            let title = track.title.clone();
            let token = self.next_token();
            self.jobs.insert(
                track_id,
                Job {
                    track,
                    title: title.clone(),
                    album_id,
                    multi_disc,
                    state: DownloadJobState::Queued,
                    waiting_stream: false,
                    attempt: 0,
                    re_resolved: false,
                    resolve_failures: 0,
                    task_token: token,
                    handle: None,
                    task_cancel: None,
                    task_done: None,
                    reservation: None,
                    codec: None,
                    delivered: DeliveredQuality::default(),
                },
            );
            self.queue.push_back(track_id);
            self.emit(DownloadEvent::Job {
                track_id,
                title,
                state: DownloadJobState::Queued,
            });
        }
        self.schedule();
    }

    fn schedule(&mut self) {
        while self.active_count() < usize::from(self.concurrency) {
            let Some(track_id) = self.queue.pop_front() else {
                break;
            };
            let attempt = self.next_token();
            let Some(job) = self.jobs.get_mut(&track_id) else {
                continue;
            };
            if job.state != DownloadJobState::Queued {
                continue;
            }
            // Fresh start: reset per-job retry state (a Reauth keeps its own
            // state because the job never returns to Queued) and allocate a new
            // handshake attempt token.
            job.state = DownloadJobState::Resolving;
            job.waiting_stream = true;
            job.re_resolved = false;
            job.resolve_failures = 0;
            job.attempt = attempt;
            let title = job.title.clone();
            self.emit(DownloadEvent::Job {
                track_id,
                title,
                state: DownloadJobState::Resolving,
            });
            self.emit(DownloadEvent::NeedStream { track_id, attempt });
        }
    }

    fn on_stream_resolved(
        &mut self,
        track_id: u64,
        attempt: u64,
        result: Result<StreamInfo, ApiError>,
    ) {
        enum Decision {
            Unauthorized,
            Retry { token: u64 },
            FailResolve,
            Start(StreamInfo),
        }
        let decision = {
            let Some(job) = self.jobs.get_mut(&track_id) else {
                // Unknown track, cancelled job or stale duplicate response.
                return;
            };
            if job.state != DownloadJobState::Resolving
                || !job.waiting_stream
                || job.attempt != attempt
            {
                // Response for an older/superseded attempt (or not awaited).
                return;
            }
            job.waiting_stream = false;
            let token = job.task_token;
            match result {
                Err(ApiError::Unauthorized(_)) => Decision::Unauthorized,
                Err(_) => {
                    if job.resolve_failures < MAX_RESOLVE_RETRIES {
                        job.resolve_failures += 1;
                        Decision::Retry { token }
                    } else {
                        Decision::FailResolve
                    }
                }
                Ok(stream) => Decision::Start(stream),
            }
        };
        match decision {
            Decision::Unauthorized => self.fail_job(track_id, MSG_UNAUTHORIZED),
            Decision::FailResolve => self.fail_job(track_id, MSG_RESOLVE_FAILED),
            Decision::Retry { token } => {
                let tx = self.task_tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(RETRY_BACKOFF).await;
                    let _ = tx.send(TaskUpdate::RetryResolve { track_id, token });
                });
            }
            Decision::Start(stream) => self.start_download(track_id, stream),
        }
    }

    fn start_download(&mut self, track_id: u64, stream: StreamInfo) {
        let Some(job) = self.jobs.get(&track_id) else {
            return;
        };
        let track = job.track.clone();
        let multi_disc = job.multi_disc;
        let rel = track_rel_path_with_disc(&track, stream.codec, multi_disc);
        // A job that already owns a reservation keeps its original root across
        // stream re-resolution (e.g. HTTP 403/410 + Reauth), even if
        // `SetDownloadDir` changed the worker preference in the meantime and
        // even when the codec/relative path changes. Only jobs without a
        // reservation adopt the current settings root.
        let root = job
            .reservation
            .as_ref()
            .map(|res| res.root.clone())
            .unwrap_or_else(|| self.settings.download_dir.clone());
        let desired_target = root.join(&rel);

        let existing_matches = self
            .jobs
            .get(&track_id)
            .and_then(|job| job.reservation.as_ref())
            .is_some_and(|res| res.target == desired_target);
        if !existing_matches {
            // Codec changed (or first stream): drop the previous staging file
            // and reserve the new target exclusively through the store.
            let old = self
                .jobs
                .get_mut(&track_id)
                .and_then(|job| job.reservation.take());
            if let Some(old) = old {
                let _ = std::fs::remove_file(&old.part);
            }
            // Other index entries keep ownership of their recorded destination
            // names even while those files are temporarily absent/moved.
            let occupied: BTreeSet<PathBuf> = self
                .index
                .entries
                .values()
                .filter(|entry| entry.track_id != track_id)
                .map(DownloadEntry::absolute_path)
                .collect();
            match self
                .lock
                .reserve_target_path_avoiding(&root, &rel, track_id, &occupied)
            {
                Ok((target, part)) => {
                    if let Some(job) = self.jobs.get_mut(&track_id) {
                        job.reservation = Some(Reservation {
                            root: root.clone(),
                            target,
                            part,
                            rel,
                        });
                    }
                }
                Err(err) => {
                    tracing::warn!(reason = %sanitize_reason(&err), "no se pudo reservar el destino de la descarga");
                    self.fail_job(track_id, MSG_RESERVE_FAILED);
                    return;
                }
            }
        }

        let urls: Vec<String> = match stream.codec {
            StreamCodec::Flac => stream.urls.clone(),
            StreamCodec::Aac => stream.urls.iter().take(1).cloned().collect(),
        };
        if urls.is_empty() {
            self.fail_job(track_id, MSG_FETCH_FAILED);
            return;
        }
        let Some(part) = self
            .jobs
            .get(&track_id)
            .and_then(|job| job.reservation.as_ref())
            .map(|res| res.part.clone())
        else {
            self.fail_job(track_id, MSG_RESERVE_FAILED);
            return;
        };

        let token = self.next_token();
        let client = self.client.clone();
        let cover_client = self.cover_client.clone();
        let tx = self.task_tx.clone();
        let task_track = track;
        let codec = stream.codec;
        let cancel_handle = CancelHandle::new();
        let task_flag = cancel_handle.flag();
        let task_rx = cancel_handle.subscribe();
        let task_lock = self.lock.clone();
        let task_done = Arc::new(AtomicBool::new(false));
        let done_flag = task_done.clone();
        let ended_tx = tx.clone();
        let handle = tokio::spawn(async move {
            let part_removed = run_download_task(
                track_id,
                token,
                task_track,
                urls,
                part,
                task_flag,
                task_rx,
                task_lock,
                client,
                cover_client,
                tx,
            )
            .await;
            done_flag.store(true, Ordering::SeqCst);
            let _ = ended_tx.send(TaskUpdate::Ended {
                token,
                part_removed,
            });
        });

        let Some(job) = self.jobs.get_mut(&track_id) else {
            cancel_handle.cancel();
            return;
        };
        job.task_token = token;
        job.codec = Some(codec);
        job.delivered = stream.delivered;
        job.state = DownloadJobState::Downloading {
            received: 0,
            total: None,
        };
        job.handle = Some(handle);
        job.task_cancel = Some(cancel_handle);
        job.task_done = Some(task_done);
        let title = job.title.clone();
        self.emit(DownloadEvent::Job {
            track_id,
            title,
            state: DownloadJobState::Downloading {
                received: 0,
                total: None,
            },
        });
    }

    async fn handle_task_update(&mut self, update: TaskUpdate) {
        match update {
            TaskUpdate::Progress {
                track_id,
                token,
                received,
                total,
            } => {
                let Some(job) = self.jobs.get_mut(&track_id) else {
                    return;
                };
                if job.task_token != token
                    || !matches!(job.state, DownloadJobState::Downloading { .. })
                {
                    return;
                }
                job.state = DownloadJobState::Downloading { received, total };
                let title = job.title.clone();
                self.emit(DownloadEvent::Job {
                    track_id,
                    title,
                    state: DownloadJobState::Downloading { received, total },
                });
            }
            TaskUpdate::Tagging { track_id, token } => {
                let Some(job) = self.jobs.get_mut(&track_id) else {
                    return;
                };
                if job.task_token != token {
                    return;
                }
                job.state = DownloadJobState::Tagging;
                let title = job.title.clone();
                self.emit(DownloadEvent::Job {
                    track_id,
                    title,
                    state: DownloadJobState::Tagging,
                });
            }
            TaskUpdate::RetryResolve { track_id, token } => {
                let attempt = self.next_token();
                let Some(job) = self.jobs.get_mut(&track_id) else {
                    return;
                };
                if job.task_token != token
                    || job.state != DownloadJobState::Resolving
                    || job.waiting_stream
                {
                    return;
                }
                job.waiting_stream = true;
                job.attempt = attempt;
                self.emit(DownloadEvent::NeedStream { track_id, attempt });
            }
            TaskUpdate::Reauth { track_id, token } => {
                let decision = {
                    let Some(job) = self.jobs.get_mut(&track_id) else {
                        return;
                    };
                    if job.task_token != token {
                        return;
                    }
                    job.handle = None;
                    job.task_cancel = None;
                    job.task_done = None;
                    if job.re_resolved {
                        Err(())
                    } else {
                        job.re_resolved = true;
                        job.state = DownloadJobState::Resolving;
                        job.waiting_stream = true;
                        Ok(job.title.clone())
                    }
                };
                match decision {
                    Err(()) => self.fail_job(track_id, MSG_STREAM_EXPIRED),
                    Ok(title) => {
                        let attempt = self.next_token();
                        if let Some(job) = self.jobs.get_mut(&track_id) {
                            job.attempt = attempt;
                        }
                        self.emit(DownloadEvent::Job {
                            track_id,
                            title,
                            state: DownloadJobState::Resolving,
                        });
                        self.emit(DownloadEvent::NeedStream { track_id, attempt });
                    }
                }
            }
            TaskUpdate::Failed {
                track_id,
                token,
                message,
            } => {
                let matches = self
                    .jobs
                    .get(&track_id)
                    .is_some_and(|job| job.task_token == token);
                if matches {
                    self.fail_job(track_id, message);
                }
            }
            TaskUpdate::Ready {
                track_id,
                token,
                bytes,
            } => {
                let matches = self.jobs.get(&track_id).is_some_and(|job| {
                    job.task_token == token && job.state == DownloadJobState::Tagging
                });
                if matches {
                    self.publish(track_id, bytes).await;
                }
            }
            TaskUpdate::Ended {
                token,
                part_removed,
            } => {
                if let Some(retiring) = self.retiring.remove(&token) {
                    if !part_removed {
                        if let Some(part) = retiring.part {
                            let _ = std::fs::remove_file(&part);
                        }
                    }
                }
            }
        }
    }

    fn fail_job(&mut self, track_id: u64, message: &str) {
        let Some(job) = self.jobs.remove(&track_id) else {
            return;
        };
        if let Some(cancel) = &job.task_cancel {
            cancel.cancel();
        }
        if let Some(res) = &job.reservation {
            let _ = std::fs::remove_file(&res.part);
        }
        self.queue.retain(|id| *id != track_id);
        self.emit(DownloadEvent::Job {
            track_id,
            title: job.title,
            state: DownloadJobState::Failed(message.to_owned()),
        });
        self.schedule();
    }

    fn cancel(&mut self, track_id: u64) {
        let Some(job) = self.jobs.remove(&track_id) else {
            return;
        };
        if let Some(cancel) = &job.task_cancel {
            cancel.cancel();
        }
        let part = job.reservation.as_ref().map(|res| res.part.clone());
        // The staging file must never be deleted while the old task can still
        // write it: if the task is still running, defer cleanup until its
        // `TaskUpdate::Ended` arrives. The file staying on disk also keeps the
        // slot busy, so a re-enqueued job reserves a distinct suffixed part.
        let task_finished = job
            .task_done
            .as_ref()
            .is_none_or(|done| done.load(Ordering::SeqCst));
        if let Some(handle) = job.handle {
            if task_finished {
                if let Some(part) = &part {
                    let _ = std::fs::remove_file(part);
                }
            } else {
                self.retiring.insert(
                    job.task_token,
                    RetiringTask {
                        handle: Some(handle),
                        part,
                    },
                );
            }
        } else if let Some(part) = &part {
            let _ = std::fs::remove_file(part);
        }
        self.queue.retain(|id| *id != track_id);
        self.emit(DownloadEvent::Job {
            track_id,
            title: job.title,
            state: DownloadJobState::Cancelled,
        });
        self.schedule();
    }

    /// Retires every non-terminal job (queued/resolving/waiting/downloading/
    /// tagging): signals cooperative cancellation, keeps deferred staging
    /// cleanup for still-running tasks, emits `Job Cancelled` for each job and
    /// a final `PendingCleared` barrier event. Completed index entries and
    /// published files are untouched.
    fn cancel_all_pending(&mut self) {
        let jobs: Vec<Job> = std::mem::take(&mut self.jobs).into_values().collect();
        self.queue.clear();
        for job in jobs {
            let track_id = job.track.id;
            if let Some(cancel) = &job.task_cancel {
                cancel.cancel();
            }
            let part = job.reservation.as_ref().map(|res| res.part.clone());
            let task_finished = job
                .task_done
                .as_ref()
                .is_none_or(|done| done.load(Ordering::SeqCst));
            if let Some(handle) = job.handle {
                if task_finished {
                    if let Some(part) = &part {
                        let _ = std::fs::remove_file(part);
                    }
                } else {
                    self.retiring.insert(
                        job.task_token,
                        RetiringTask {
                            handle: Some(handle),
                            part,
                        },
                    );
                }
            } else if let Some(part) = &part {
                let _ = std::fs::remove_file(part);
            }
            self.emit(DownloadEvent::Job {
                track_id,
                title: job.title,
                state: DownloadJobState::Cancelled,
            });
        }
        self.emit(DownloadEvent::PendingCleared);
    }

    async fn remove(&mut self, track_id: u64) {
        let Some(entry) = self.index.get(track_id).cloned() else {
            tracing::debug!(track_id, "Remove para una pista fuera del índice");
            return;
        };
        let path = entry.absolute_path();
        // Ownership verification before any unlink: the file at the recorded
        // path must still be the exact instance whose identity was persisted
        // at publication. Legacy entries without proof and replaced/foreign
        // files are never deleted.
        let Some(expected_identity) = entry.file_identity else {
            tracing::warn!(
                track_id,
                "entrada de descarga sin identidad registrada; no se elimina"
            );
            self.emit(DownloadEvent::Job {
                track_id,
                title: entry.title,
                state: DownloadJobState::Failed(MSG_VERIFY_FAILED.to_owned()),
            });
            let snapshot = self.index.clone();
            self.emit(DownloadEvent::Index(snapshot));
            return;
        };
        match std::fs::metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // Already absent: counts as removed (identity cannot conflict).
            }
            Ok(meta) if meta.is_file() => match file_identity(&path) {
                Ok(Some(actual)) if actual == expected_identity => {
                    match std::fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => {
                            tracing::warn!(reason = ?err.kind(), "no se pudo eliminar el archivo descargado");
                            self.emit(DownloadEvent::Job {
                                track_id,
                                title: entry.title,
                                state: DownloadJobState::Failed(MSG_DELETE_FAILED.to_owned()),
                            });
                            let snapshot = self.index.clone();
                            self.emit(DownloadEvent::Index(snapshot));
                            return;
                        }
                    }
                }
                Ok(Some(_)) => {
                    tracing::warn!(
                        track_id,
                        "el archivo descargado fue reemplazado; no se elimina"
                    );
                    self.emit(DownloadEvent::Job {
                        track_id,
                        title: entry.title,
                        state: DownloadJobState::Failed(MSG_IDENTITY_MISMATCH.to_owned()),
                    });
                    let snapshot = self.index.clone();
                    self.emit(DownloadEvent::Index(snapshot));
                    return;
                }
                Ok(None) => {
                    // Raced away between metadata and identity check: the
                    // recorded file is gone, treat as absent.
                }
                Err(err) => {
                    tracing::warn!(reason = ?err.kind(), track_id, "no se pudo verificar la identidad del archivo descargado");
                    self.emit(DownloadEvent::Job {
                        track_id,
                        title: entry.title,
                        state: DownloadJobState::Failed(MSG_VERIFY_FAILED.to_owned()),
                    });
                    let snapshot = self.index.clone();
                    self.emit(DownloadEvent::Index(snapshot));
                    return;
                }
            },
            Ok(_) => {
                // Directory/other object at the recorded path: never ours.
                tracing::warn!(
                    track_id,
                    "el destino registrado no es un archivo regular; no se elimina"
                );
                self.emit(DownloadEvent::Job {
                    track_id,
                    title: entry.title,
                    state: DownloadJobState::Failed(MSG_IDENTITY_MISMATCH.to_owned()),
                });
                let snapshot = self.index.clone();
                self.emit(DownloadEvent::Index(snapshot));
                return;
            }
            Err(err) => {
                tracing::warn!(reason = ?err.kind(), track_id, "no se pudo comprobar el archivo descargado; no se elimina");
                self.emit(DownloadEvent::Job {
                    track_id,
                    title: entry.title,
                    state: DownloadJobState::Failed(MSG_VERIFY_FAILED.to_owned()),
                });
                let snapshot = self.index.clone();
                self.emit(DownloadEvent::Index(snapshot));
                return;
            }
        }
        remove_empty_parents(&path, &entry.root);

        let mut candidate = self.index.clone();
        candidate.remove(track_id);
        match save_index_with_retry(&candidate, &self.paths.downloads_file()).await {
            Ok(()) => {
                self.index = candidate;
                self.emit(DownloadEvent::Removed { track_id });
                let snapshot = self.index.clone();
                self.emit(DownloadEvent::Index(snapshot));
            }
            Err(err) => {
                tracing::warn!(reason = %sanitize_reason(&err), "no se pudo guardar el índice tras quitar la descarga");
                // The file is already gone; drop the stale in-memory entry too
                // so the track can be downloaded again, but do not claim the
                // removal was persisted (`Removed` is not emitted). The next
                // startup prune reconciles the stale on-disk entry.
                self.index = candidate;
                self.emit(DownloadEvent::Job {
                    track_id,
                    title: entry.title,
                    state: DownloadJobState::Failed(MSG_SAVE_FAILED.to_owned()),
                });
                let snapshot = self.index.clone();
                self.emit(DownloadEvent::Index(snapshot));
            }
        }
    }

    /// Publishes a tagged staging file with a crash-recoverable ordering:
    ///
    /// 1. Commit the index entry pointing at the reserved final target while
    ///    the journal-owned `.part` still exists (write-ahead record).
    /// 2. Rename `part` onto `target`.
    /// 3. Emit `Completed` + `Index` only after both steps succeeded.
    ///
    /// A crash between (1) and (2) leaves a journal-proven tagged `.part` and
    /// an indexed entry whose target is missing: startup cleanup removes the
    /// part and `prune_missing` drops the entry. A crash after (2) leaves the
    /// indexed target and only a stale journal entry (forgotten without
    /// touching the final file). If the rename fails after (1), the previous
    /// index is saved back, the staged part is removed and the job fails.
    async fn publish(&mut self, track_id: u64, reported_bytes: u64) {
        let Some(job) = self.jobs.get(&track_id) else {
            return;
        };
        let Some(res) = job.reservation.clone() else {
            self.fail_job(track_id, MSG_PUBLISH_FAILED);
            return;
        };
        let Some(codec) = job.codec else {
            self.fail_job(track_id, MSG_PUBLISH_FAILED);
            return;
        };
        let track = job.track.clone();
        let album_id = job.album_id;
        let delivered = job.delivered;

        let bytes = std::fs::metadata(&res.part)
            .map(|meta| meta.len())
            .unwrap_or(reported_bytes);
        // Strong OS identity of the staged file recorded in the write-ahead
        // index entry. Rename preserves identity (NTFS file index / inode) on
        // Windows and Unix, so the published target keeps this proof.
        let Some(part_identity) = file_identity(&res.part).ok().flatten() else {
            tracing::warn!(
                track_id,
                "no se pudo obtener la identidad del archivo a publicar"
            );
            self.fail_job(track_id, MSG_PUBLISH_IDENTITY_FAILED);
            return;
        };
        let rel_path = res
            .target
            .strip_prefix(&res.root)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| res.rel.clone());
        let entry = DownloadEntry {
            track_id,
            root: res.root.clone(),
            rel_path,
            title: track.title.clone(),
            artists: track.artist_names(),
            album: track.album_title().to_owned(),
            album_id: track.album_id().filter(|id| *id != 0).or(album_id),
            cover: track.cover().map(str::to_owned),
            duration: track.duration,
            codec,
            bit_depth: delivered.bit_depth,
            sample_rate: delivered.sample_rate,
            bytes,
            downloaded_at: Utc::now().to_rfc3339(),
            file_identity: Some(part_identity),
        };

        let previous_index = self.index.clone();
        let mut candidate = self.index.clone();
        candidate.insert(entry.clone());
        // 1. Write-ahead index commit while the journal-owned `.part` exists.
        if let Err(err) = save_index_with_retry(&candidate, &self.paths.downloads_file()).await {
            tracing::warn!(reason = %sanitize_reason(&err), "no se pudo guardar el índice tras completar la descarga");
            self.fail_job(track_id, MSG_SAVE_FAILED);
            let snapshot = self.index.clone();
            self.emit(DownloadEvent::Index(snapshot));
            return;
        }
        self.index = candidate;

        // 2. Publish the tagged staging file onto its reserved target.
        if let Err(err) = std::fs::rename(&res.part, &res.target) {
            tracing::warn!(reason = ?err.kind(), "no se pudo publicar el archivo descargado");
            let restore =
                save_index_with_retry(&previous_index, &self.paths.downloads_file()).await;
            if let Err(err) = &restore {
                tracing::warn!(reason = %sanitize_reason(err), "no se pudo restaurar el índice tras fallar la publicación");
            }
            self.index = previous_index;
            self.fail_job(track_id, MSG_PUBLISH_FAILED);
            let snapshot = self.index.clone();
            self.emit(DownloadEvent::Index(snapshot));
            return;
        }

        // 3. Both the index entry and the final target are durable.
        let Some(job) = self.jobs.remove(&track_id) else {
            return;
        };
        drop(job.handle);
        self.queue.retain(|id| *id != track_id);
        self.emit(DownloadEvent::Completed(entry));
        let snapshot = self.index.clone();
        self.emit(DownloadEvent::Index(snapshot));
        self.schedule();
    }

    async fn shutdown_tasks(&mut self) {
        let jobs: Vec<Job> = std::mem::take(&mut self.jobs).into_values().collect();
        let mut handles = Vec::new();
        let mut parts = Vec::new();
        for job in jobs {
            if let Some(cancel) = &job.task_cancel {
                cancel.cancel();
            }
            if let Some(handle) = job.handle {
                handles.push(handle);
            }
            if let Some(res) = job.reservation {
                parts.push(res.part);
            }
        }
        let retiring: Vec<RetiringTask> =
            std::mem::take(&mut self.retiring).into_values().collect();
        for task in retiring {
            if let Some(part) = task.part {
                parts.push(part);
            }
            if let Some(handle) = task.handle {
                handles.push(handle);
            }
        }
        // Cooperative cancellation finishes at the next await / after the
        // current blocking tag write returns; waiting for every handle while
        // the ownership lock is held guarantees no late write can recreate a
        // staging file after cleanup below.
        for handle in handles {
            let _ = handle.await;
        }
        self.queue.clear();
        for part in parts {
            let _ = std::fs::remove_file(&part);
        }
        // Forget journal entries for the removed staging files; only
        // journal-proven parts can be deleted, published files are untouched.
        let _ = self.lock.cleanup_orphan_parts();
    }
}

/// Removes empty parent directories of `file_path` strictly below `root`
/// (the root itself and anything above/outside it are never removed).
fn remove_empty_parents(file_path: &Path, root: &Path) {
    let mut current = file_path.parent();
    while let Some(dir) = current {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        match std::fs::read_dir(dir) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    break;
                }
            }
            Err(_) => break,
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

enum FetchOnce {
    Ok,
    Expired,
    Failed,
    Cancelled,
}

enum FetchOutcome {
    Ok,
    StreamExpired,
    Failed(&'static str),
    Cancelled,
}

fn is_cancelled(flag: &AtomicBool) -> bool {
    flag.load(Ordering::SeqCst)
}

/// Resolves once the cancellation flag is set (or the cancel sender is gone).
async fn cancel_notified(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    loop {
        if rx.changed().await.is_err() {
            return;
        }
        if *rx.borrow() {
            return;
        }
    }
}

/// Maximum redirects followed for a cover download; each hop is re-checked
/// against the cover destination policy before connecting.
const MAX_COVER_REDIRECTS: usize = 4;

/// Dedicated cover HTTP client: redirects are never followed automatically so
/// [`fetch_cover_with_limit`] can validate every hop before sending a request.
fn build_cover_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

/// Best-effort cover download: bounded by timeout and maximum size, restricted
/// to trusted TIDAL cover destinations (including every redirect hop), never
/// logs the URL (CDN URLs may carry query credentials).
async fn fetch_cover(client: Option<&reqwest::Client>, url: &str) -> Option<Vec<u8>> {
    let client = client?;
    let future = fetch_cover_with_limit(client, url, MAX_COVER_BYTES, false);
    tokio::time::timeout(COVER_FETCH_TIMEOUT, future)
        .await
        .ok()
        .flatten()
}

/// Streams the cover body, refusing bodies that declare or accumulate more
/// than `limit` bytes before they can be buffered beyond that bound (responses
/// without `Content-Length` are enforced chunk by chunk). Every request URL and
/// redirect target is validated against the cover destination policy before it
/// is contacted; `allow_loopback_http` is only enabled by unit tests using
/// loopback mock servers.
async fn fetch_cover_with_limit(
    client: &reqwest::Client,
    url: &str,
    limit: usize,
    allow_loopback_http: bool,
) -> Option<Vec<u8>> {
    let mut current = reqwest::Url::parse(url).ok()?;
    for redirects in 0..=MAX_COVER_REDIRECTS {
        if !cover_destination_allowed(current.as_str(), allow_loopback_http) {
            return None;
        }
        let mut resp = client.get(current.clone()).send().await.ok()?;
        let status = resp.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if redirects == MAX_COVER_REDIRECTS {
                return None;
            }
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)?
                .to_str()
                .ok()?;
            current = current.join(location).ok()?;
            continue;
        }
        if !status.is_success() {
            return None;
        }
        if resp.content_length().is_some_and(|len| len > limit as u64) {
            return None;
        }
        let mut body: Vec<u8> = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len().saturating_add(chunk.len()) > limit {
                        return None;
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => return None,
            }
        }
        return Some(body);
    }
    None
}

#[derive(Clone, Copy)]
enum TagOutcome {
    Tagged,
    Untagged,
    Cancelled,
}

async fn run_download_task(
    track_id: u64,
    token: u64,
    track: Track,
    urls: Vec<String>,
    part: PathBuf,
    cancel_flag: Arc<AtomicBool>,
    mut cancel_rx: watch::Receiver<bool>,
    lock: Arc<DownloadsLock>,
    client: reqwest::Client,
    cover_client: Option<reqwest::Client>,
    tx: UnboundedSender<TaskUpdate>,
) -> bool {
    let cleanup = |part: &Path| {
        let _ = std::fs::remove_file(part);
    };
    if is_cancelled(&cancel_flag) {
        cleanup(&part);
        return true;
    }
    let outcome = fetch_urls(
        track_id,
        token,
        &urls,
        &part,
        &client,
        &tx,
        &cancel_flag,
        &mut cancel_rx,
    )
    .await;
    match outcome {
        FetchOutcome::Cancelled => {
            cleanup(&part);
            return true;
        }
        FetchOutcome::StreamExpired => {
            if !is_cancelled(&cancel_flag) {
                let _ = tx.send(TaskUpdate::Reauth { track_id, token });
            }
            return false;
        }
        FetchOutcome::Failed(message) => {
            if !is_cancelled(&cancel_flag) {
                let _ = tx.send(TaskUpdate::Failed {
                    track_id,
                    token,
                    message,
                });
            }
            return false;
        }
        FetchOutcome::Ok => {}
    }
    if is_cancelled(&cancel_flag) {
        cleanup(&part);
        return true;
    }
    let _ = tx.send(TaskUpdate::Tagging { track_id, token });

    // Best-effort cover fetch, woken promptly by cancellation.
    let cover = match track.cover() {
        Some(cover) => {
            let url = cover_art_url(cover, 640);
            let fetched = tokio::select! {
                fetched = fetch_cover(cover_client.as_ref(), &url) => fetched,
                _ = cancel_notified(&mut cancel_rx) => None,
            };
            if is_cancelled(&cancel_flag) {
                cleanup(&part);
                return true;
            }
            fetched
        }
        None => None,
    };
    if is_cancelled(&cancel_flag) {
        cleanup(&part);
        return true;
    }

    // Move the blocking file work (journal-aware tag replacement via
    // `DownloadsLock::write_tags_reserved`) off the async executor. That store
    // operation keeps journal ownership provable at every crash point (old
    // part, pending temp, renamed part) and leaves the part untouched on
    // failure. The task awaits the blocking join handle instead of aborting
    // it, so cancellation is honored only after the write really stopped and
    // this task removes its own staging file before reporting `Ended`.
    let tag_part = part.clone();
    let tag_track = track.clone();
    let tag_lock = lock;
    let tag_flag = cancel_flag.clone();
    let tag_task = tokio::task::spawn_blocking(move || -> TagOutcome {
        #[cfg(test)]
        wait_for_tag_gate(track_id);
        if is_cancelled(&tag_flag) {
            return TagOutcome::Cancelled;
        }
        match tag_lock.write_tags_reserved(&tag_part, &tag_track, cover.as_deref()) {
            Ok(()) => TagOutcome::Tagged,
            Err(err) => {
                tracing::warn!(
                    reason = %sanitize_reason(&err),
                    "no se pudieron escribir las etiquetas; se conserva el audio descargado"
                );
                TagOutcome::Untagged
            }
        }
    });
    let tag_outcome = match tag_task.await {
        Ok(outcome) => outcome,
        Err(_) => TagOutcome::Untagged,
    };
    if is_cancelled(&cancel_flag) {
        cleanup(&part);
        return true;
    }
    match tag_outcome {
        TagOutcome::Cancelled => {
            cleanup(&part);
            true
        }
        TagOutcome::Tagged | TagOutcome::Untagged => {
            let bytes = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
            let _ = tx.send(TaskUpdate::Ready {
                track_id,
                token,
                bytes,
            });
            false
        }
    }
}

/// Downloads all `urls` into `part`, truncating it first. Whole-fetch failures
/// (non-2xx other than 403/410, transport/stream errors) retry up to
/// [`MAX_FETCH_RETRIES`] times with [`RETRY_BACKOFF`]; 403/410 returns
/// [`FetchOutcome::StreamExpired`] immediately so the worker re-resolves.
/// Network waits are cancellable via the job's cancel channel.
#[allow(clippy::too_many_arguments)]
async fn fetch_urls(
    track_id: u64,
    token: u64,
    urls: &[String],
    part: &Path,
    client: &reqwest::Client,
    tx: &UnboundedSender<TaskUpdate>,
    cancel_flag: &AtomicBool,
    cancel_rx: &mut watch::Receiver<bool>,
) -> FetchOutcome {
    let mut attempt: u8 = 0;
    loop {
        if is_cancelled(cancel_flag) {
            return FetchOutcome::Cancelled;
        }
        match fetch_once(
            track_id,
            token,
            urls,
            part,
            client,
            tx,
            cancel_flag,
            cancel_rx,
        )
        .await
        {
            FetchOnce::Ok => return FetchOutcome::Ok,
            FetchOnce::Expired => return FetchOutcome::StreamExpired,
            FetchOnce::Cancelled => return FetchOutcome::Cancelled,
            FetchOnce::Failed => {
                if attempt >= MAX_FETCH_RETRIES {
                    return FetchOutcome::Failed(MSG_FETCH_FAILED);
                }
                attempt += 1;
                // Truncate before retrying so the next attempt starts clean.
                if !is_cancelled(cancel_flag) {
                    let _ = tokio::fs::File::create(part).await;
                }
                tokio::select! {
                    _ = tokio::time::sleep(RETRY_BACKOFF) => {}
                    _ = cancel_notified(cancel_rx) => return FetchOutcome::Cancelled,
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_once(
    track_id: u64,
    token: u64,
    urls: &[String],
    part: &Path,
    client: &reqwest::Client,
    tx: &UnboundedSender<TaskUpdate>,
    cancel_flag: &AtomicBool,
    cancel_rx: &mut watch::Receiver<bool>,
) -> FetchOnce {
    if is_cancelled(cancel_flag) {
        return FetchOnce::Cancelled;
    }
    let mut file = match tokio::fs::File::create(part).await {
        Ok(file) => file,
        Err(_) => return FetchOnce::Failed,
    };
    if is_cancelled(cancel_flag) {
        return FetchOnce::Cancelled;
    }
    let mut received: u64 = 0;
    let mut lengths: Vec<Option<u64>> = Vec::with_capacity(urls.len());
    let mut last_progress = Instant::now();
    for url in urls {
        if is_cancelled(cancel_flag) {
            return FetchOnce::Cancelled;
        }
        let mut resp = tokio::select! {
            resp = client.get(url.as_str()).send() => match resp {
                Ok(resp) => resp,
                Err(_) => return FetchOnce::Failed,
            },
            _ = cancel_notified(cancel_rx) => return FetchOnce::Cancelled,
        };
        let status = resp.status();
        if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::GONE {
            return FetchOnce::Expired;
        }
        if !status.is_success() {
            return FetchOnce::Failed;
        }
        lengths.push(resp.content_length());
        loop {
            let next = tokio::select! {
                chunk = resp.chunk() => chunk,
                _ = cancel_notified(cancel_rx) => return FetchOnce::Cancelled,
            };
            match next {
                Ok(Some(chunk)) => {
                    if is_cancelled(cancel_flag) {
                        return FetchOnce::Cancelled;
                    }
                    if file.write_all(&chunk).await.is_err() {
                        return FetchOnce::Failed;
                    }
                    received += chunk.len() as u64;
                    if is_cancelled(cancel_flag) {
                        return FetchOnce::Cancelled;
                    }
                    if last_progress.elapsed() >= PROGRESS_INTERVAL {
                        let total = total_if_complete(&lengths, urls.len());
                        let _ = tx.send(TaskUpdate::Progress {
                            track_id,
                            token,
                            received,
                            total,
                        });
                        last_progress = Instant::now();
                    }
                }
                Ok(None) => break,
                Err(_) => return FetchOnce::Failed,
            }
        }
    }
    if file.flush().await.is_err() || file.sync_all().await.is_err() {
        return FetchOnce::Failed;
    }
    drop(file);
    if is_cancelled(cancel_flag) {
        return FetchOnce::Cancelled;
    }
    let total = total_if_complete(&lengths, urls.len());
    let _ = tx.send(TaskUpdate::Progress {
        track_id,
        token,
        received,
        total,
    });
    FetchOnce::Ok
}

fn total_if_complete(lengths: &[Option<u64>], expected: usize) -> Option<u64> {
    if lengths.len() != expected {
        return None;
    }
    let mut total = 0u64;
    for len in lengths {
        total = total.checked_add((*len)?)?;
    }
    Some(total)
}

// -------------------------------------------------------------------------
// Test-only gate for simulating a slow blocking tag write. Gates live in a
// per-track map: each test installs a scoped `TagGateHandle` for its own track
// id, waits for the closure-entry acknowledgement before acting, and Drop
// releases/removes only that track's gate.
// -------------------------------------------------------------------------

#[cfg(test)]
struct TagGate {
    entered: (std::sync::Mutex<bool>, std::sync::Condvar),
    released: (std::sync::Mutex<bool>, std::sync::Condvar),
}

#[cfg(test)]
impl TagGate {
    fn new() -> Self {
        Self {
            entered: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
            released: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
        }
    }
}

#[cfg(test)]
struct TagGateHandle {
    track_id: u64,
    gate: Arc<TagGate>,
}

#[cfg(test)]
static TAG_GATES: std::sync::Mutex<BTreeMap<u64, Arc<TagGate>>> =
    std::sync::Mutex::new(BTreeMap::new());

#[cfg(test)]
impl TagGateHandle {
    fn install(track_id: u64) -> Self {
        let gate = Arc::new(TagGate::new());
        let mut gates = TAG_GATES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            gates.insert(track_id, gate.clone()).is_none(),
            "a tag gate for track {track_id} is already installed"
        );
        Self { track_id, gate }
    }

    /// Blocks until the worker's blocking tag closure has consumed this track's
    /// gate and is paused inside it (the closure-entry acknowledgement).
    fn wait_entered(&self, timeout: Duration) {
        let (lock, cv) = &self.gate.entered;
        let entered = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (entered, wait) = cv
            .wait_timeout_while(entered, timeout, |entered| !*entered)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            *entered && !wait.timed_out(),
            "timed out waiting for the tag closure of track {} to enter the gate",
            self.track_id
        );
    }

    fn release(&self) {
        let (lock, cv) = &self.gate.released;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        cv.notify_all();
    }
}

#[cfg(test)]
impl Drop for TagGateHandle {
    fn drop(&mut self) {
        // Unblock any panicking-test waiter and forget only this track's gate.
        self.release();
        let mut gates = TAG_GATES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if gates
            .get(&self.track_id)
            .is_some_and(|gate| Arc::ptr_eq(gate, &self.gate))
        {
            gates.remove(&self.track_id);
        }
    }
}

#[cfg(test)]
fn wait_for_tag_gate(track_id: u64) {
    // One-shot per track: the first task for this track consumes its gate, so a
    // replacement job for the same track never blocks on it.
    let gate = TAG_GATES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&track_id);
    let Some(gate) = gate else {
        return;
    };
    let (lock, cv) = &gate.entered;
    *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
    cv.notify_all();
    let (lock, cv) = &gate.released;
    let mut released = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    while !*released {
        released = cv
            .wait(released)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpListener};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use chrono::DateTime;

    use crate::api::models::{Album, ArtistRef, DeliveredQuality, StreamCodec, StreamTier};
    use crate::config::APP_DIR;
    use crate::downloads::store::{DownloadsLock, parts_journal_path};

    const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

    // ---------------------------------------------------------------------
    // Test helpers
    // ---------------------------------------------------------------------

    fn test_paths(dir: &tempfile::TempDir) -> Paths {
        Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        )
    }

    fn track(id: u64, title: &str) -> Track {
        Track {
            id,
            title: title.to_owned(),
            duration: 210,
            artists: vec![ArtistRef {
                id: Some(7),
                name: "Band".to_owned(),
            }],
            album: Some(Album {
                id: 77,
                title: "Record".to_owned(),
                release_date: Some("2020-05-01".to_owned()),
                ..Album::default()
            }),
            track_number: Some(3),
            disc_number: Some(1),
            ..Track::default()
        }
    }

    fn flac_stream(urls: &[String]) -> StreamInfo {
        StreamInfo {
            urls: urls.to_vec(),
            codec: StreamCodec::Flac,
            tier: StreamTier::Lossless,
            delivered: DeliveredQuality {
                bit_depth: Some(24),
                sample_rate: Some(96_000),
            },
        }
    }

    fn aac_stream(urls: &[String]) -> StreamInfo {
        StreamInfo {
            urls: urls.to_vec(),
            codec: StreamCodec::Aac,
            tier: StreamTier::High,
            delivered: DeliveredQuality {
                bit_depth: None,
                sample_rate: Some(44_100),
            },
        }
    }

    fn spawn_worker(
        paths: &Paths,
        download_dir: &Path,
        concurrency: u8,
    ) -> (DownloadHandle, UnboundedReceiver<DownloadEvent>) {
        let settings = DownloadSettings {
            download_dir: download_dir.to_path_buf(),
            concurrency,
        };
        spawn_download_worker(
            paths.clone(),
            settings,
            DownloadIndex::default(),
            egui::Context::default(),
        )
    }

    async fn wait_for(
        rx: &mut UnboundedReceiver<DownloadEvent>,
        what: &str,
        mut pred: impl FnMut(&DownloadEvent) -> bool,
    ) -> DownloadEvent {
        let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out waiting for {what}");
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(ev)) if pred(&ev) => return ev,
                Ok(Some(_)) => continue,
                Ok(None) => panic!("event channel closed while waiting for {what}"),
                Err(_) => panic!("timed out waiting for {what}"),
            }
        }
    }

    async fn wait_startup_index(rx: &mut UnboundedReceiver<DownloadEvent>) -> DownloadIndex {
        match wait_for(rx, "startup Index", |ev| {
            matches!(ev, DownloadEvent::Index(_))
        })
        .await
        {
            DownloadEvent::Index(index) => index,
            _ => unreachable!(),
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct NeedStream {
        track_id: u64,
        attempt: u64,
    }

    async fn wait_need_stream(rx: &mut UnboundedReceiver<DownloadEvent>) -> NeedStream {
        match wait_for(rx, "NeedStream", |ev| {
            matches!(ev, DownloadEvent::NeedStream { .. })
        })
        .await
        {
            DownloadEvent::NeedStream { track_id, attempt } => NeedStream { track_id, attempt },
            _ => unreachable!(),
        }
    }

    async fn wait_completed(rx: &mut UnboundedReceiver<DownloadEvent>) -> DownloadEntry {
        match wait_for(rx, "Completed", |ev| {
            matches!(ev, DownloadEvent::Completed(_))
        })
        .await
        {
            DownloadEvent::Completed(entry) => entry,
            _ => unreachable!(),
        }
    }

    async fn wait_job_state(
        rx: &mut UnboundedReceiver<DownloadEvent>,
        track_id: u64,
        mut pred: impl FnMut(&DownloadJobState) -> bool,
    ) -> DownloadJobState {
        match wait_for(rx, "Job state", |ev| {
            if let DownloadEvent::Job {
                track_id: id,
                state,
                ..
            } = ev
            {
                *id == track_id && pred(state)
            } else {
                false
            }
        })
        .await
        {
            DownloadEvent::Job { state, .. } => state,
            _ => unreachable!(),
        }
    }

    async fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
        loop {
            if check() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out waiting for condition: {what}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Sends `Shutdown`, drops the handle and waits until the worker closes its
    /// event channel (thread finished and ownership lock released).
    async fn stop_worker(handle: DownloadHandle, rx: &mut UnboundedReceiver<DownloadEvent>) {
        handle.shutdown();
        drop(handle);
        let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!("download worker did not stop in time");
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(_)) => continue,
                Ok(None) => return,
                Err(_) => panic!("download worker did not stop in time"),
            }
        }
    }

    fn record_files(dir: &Path) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, &mut out);
        out.sort();
        out
    }

    fn part_files(dir: &Path) -> Vec<PathBuf> {
        record_files(dir)
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".part"))
            })
            .collect()
    }

    fn entry(track_id: u64, root: &Path, rel_path: &str) -> DownloadEntry {
        DownloadEntry {
            track_id,
            root: root.to_path_buf(),
            rel_path: PathBuf::from(rel_path),
            title: format!("Title {track_id}"),
            artists: "Artist".into(),
            album: "Album".into(),
            album_id: Some(10),
            cover: None,
            duration: 200,
            codec: StreamCodec::Flac,
            bit_depth: Some(24),
            sample_rate: Some(96_000),
            bytes: 12,
            downloaded_at: "2026-12-20T12:34:56+00:00".into(),
            file_identity: None,
        }
    }

    fn entry_for_existing_file(track_id: u64, root: &Path, rel: &str) -> DownloadEntry {
        let mut e = entry(track_id, root, rel);
        e.file_identity = file_identity(&e.absolute_path()).unwrap();
        e
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    /// Minimal FLAC container accepted by lofty 0.26 (marker + last STREAMINFO
    /// block with zeroed fields + inert trailing audio sentinel) so tagging
    /// succeeds and replaces the staging file with a tagged copy.
    fn minimal_flac_bytes() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"fLaC");
        bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
        bytes.extend_from_slice(&[0u8; 34]);
        bytes.extend_from_slice(b"FAKEAUDIO");
        bytes
    }

    // ---------------------------------------------------------------------
    // Minimal scripted loopback HTTP server
    // ---------------------------------------------------------------------

    #[derive(Clone)]
    struct Reply {
        status: u16,
        body: Vec<u8>,
        chunk_size: usize,
        chunk_delay: Duration,
        declared_length: bool,
        location: Option<String>,
    }

    impl Reply {
        fn ok(body: &[u8]) -> Self {
            Self {
                status: 200,
                body: body.to_vec(),
                chunk_size: 0,
                chunk_delay: Duration::ZERO,
                declared_length: true,
                location: None,
            }
        }

        fn status(status: u16) -> Self {
            Self {
                status,
                body: Vec::new(),
                chunk_size: 0,
                chunk_delay: Duration::ZERO,
                declared_length: true,
                location: None,
            }
        }

        fn redirect(status: u16, location: &str) -> Self {
            Self {
                status,
                body: Vec::new(),
                chunk_size: 0,
                chunk_delay: Duration::ZERO,
                declared_length: true,
                location: Some(location.to_owned()),
            }
        }

        fn chunked(body: &[u8], chunk_size: usize, chunk_delay: Duration) -> Self {
            Self {
                status: 200,
                body: body.to_vec(),
                chunk_size,
                chunk_delay,
                declared_length: true,
                location: None,
            }
        }

        /// Body streamed in chunks with no `Content-Length` header; the body
        /// ends when the server closes the connection (EOF-delimited).
        fn chunked_unknown_length(body: &[u8], chunk_size: usize, chunk_delay: Duration) -> Self {
            Self {
                status: 200,
                body: body.to_vec(),
                chunk_size,
                chunk_delay,
                declared_length: false,
                location: None,
            }
        }
    }

    struct TestServer {
        addr: SocketAddr,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
    }

    impl TestServer {
        fn start(handler: impl Fn(&str, usize) -> Reply + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let handler = Arc::new(handler);
            let thread_requests = requests.clone();
            let thread_stop = stop.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(mut stream) = stream else {
                        continue;
                    };
                    let requests = thread_requests.clone();
                    let handler = handler.clone();
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 512];
                        loop {
                            match stream.read(&mut tmp) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if buf.windows(4).any(|w| w == b"\r\n\r\n")
                                        || buf.len() > 16_384
                                    {
                                        break;
                                    }
                                }
                                Err(_) => return,
                            }
                        }
                        let text = String::from_utf8_lossy(&buf);
                        let path = text
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_owned();
                        let index = {
                            let mut requests = requests.lock().unwrap();
                            requests.push(path.clone());
                            requests.iter().filter(|p| **p == path).count() - 1
                        };
                        let reply = handler(&path, index);
                        let reason = if (200..300).contains(&reply.status) {
                            "OK"
                        } else {
                            "ERR"
                        };
                        let mut header = format!(
                            "HTTP/1.1 {} {}\r\nConnection: close\r\n",
                            reply.status, reason
                        );
                        if reply.declared_length {
                            header.push_str(&format!("Content-Length: {}\r\n", reply.body.len()));
                        }
                        if let Some(location) = &reply.location {
                            header.push_str(&format!("Location: {location}\r\n"));
                        }
                        header.push_str("\r\n");
                        if stream.write_all(header.as_bytes()).is_err() {
                            return;
                        }
                        if reply.chunk_size == 0 || reply.chunk_size >= reply.body.len() {
                            let _ = stream.write_all(&reply.body);
                            let _ = stream.flush();
                        } else {
                            for chunk in reply.body.chunks(reply.chunk_size) {
                                if stream.write_all(chunk).is_err() {
                                    return;
                                }
                                let _ = stream.flush();
                                if !reply.chunk_delay.is_zero() {
                                    std::thread::sleep(reply.chunk_delay);
                                }
                            }
                        }
                    });
                }
            });
            Self {
                addr,
                requests,
                stop,
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }

        fn requests_for(&self, path: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.as_str() == path)
                .count()
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // Wake the blocking accept loop so the server thread can exit.
            let _ = std::net::TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        }
    }

    // ---------------------------------------------------------------------
    // Required named tests
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn multipart_flac_is_concatenated_in_order_and_indexed() {
        let server = TestServer::start(|path, _| match path {
            "/seg1" => Reply::ok(b"AAA"),
            "/seg2" => Reply::ok(b"BBB"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.entries.is_empty());

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(1, "Song")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 1);
        let urls = vec![server.url("/seg1"), server.url("/seg2")];
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 1,
                attempt: need.attempt,
                result: Ok(flac_stream(&urls)),
            })
            .unwrap();

        let entry = wait_completed(&mut rx).await;
        assert_eq!(entry.track_id, 1);
        assert_eq!(entry.title, "Song");
        assert_eq!(entry.artists, "Band");
        assert_eq!(entry.album, "Record");
        assert_eq!(entry.album_id, Some(77));
        assert_eq!(entry.duration, 210);
        assert_eq!(entry.codec, StreamCodec::Flac);
        assert_eq!(entry.bit_depth, Some(24));
        assert_eq!(entry.sample_rate, Some(96_000));
        assert_eq!(entry.bytes, 6);
        assert_eq!(entry.root, download_dir);
        assert_eq!(entry.rel_path, PathBuf::from("Band/Record/03 - Song.flac"));
        let file = entry.absolute_path();
        assert_eq!(file, download_dir.join("Band/Record/03 - Song.flac"));
        assert_eq!(std::fs::read(&file).unwrap(), b"AAABBB");
        assert_eq!(server.requests_for("/seg1"), 1);
        assert_eq!(server.requests_for("/seg2"), 1);
        assert!(part_files(&download_dir).is_empty());

        let snapshot = match wait_for(
            &mut rx,
            "Index with entry",
            |ev| matches!(ev, DownloadEvent::Index(index) if index.get(1).is_some()),
        )
        .await
        {
            DownloadEvent::Index(index) => index,
            _ => unreachable!(),
        };
        assert_eq!(snapshot.get(1), Some(&entry));

        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn aac_fallback_saves_m4a_with_first_url() {
        let server = TestServer::start(|path, _| match path {
            "/first" => Reply::ok(b"M4A-DATA"),
            "/second" => Reply::ok(b"NEVER"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(2, "Aac Song")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 2);
        let urls = vec![server.url("/first"), server.url("/second")];
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 2,
                attempt: need.attempt,
                result: Ok(aac_stream(&urls)),
            })
            .unwrap();

        let entry = wait_completed(&mut rx).await;
        assert_eq!(entry.codec, StreamCodec::Aac);
        assert_eq!(entry.bit_depth, None);
        assert_eq!(entry.sample_rate, Some(44_100));
        assert_eq!(
            entry.rel_path,
            PathBuf::from("Band/Record/03 - Aac Song.m4a")
        );
        assert_eq!(std::fs::read(entry.absolute_path()).unwrap(), b"M4A-DATA");
        assert_eq!(server.requests_for("/first"), 1);
        assert_eq!(server.requests_for("/second"), 0);
        assert!(part_files(&download_dir).is_empty());

        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn fetch_403_re_resolves_once() {
        let server = TestServer::start(|path, _| match path {
            "/expired" => Reply::status(403),
            "/good" => Reply::ok(b"GOOD"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(3, "Expired")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 3);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 3,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/expired")])),
            })
            .unwrap();

        // The 403 asks for a fresh stream instead of failing or hammering the URL.
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 3);
        assert_eq!(server.requests_for("/expired"), 1);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 3,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/good")])),
            })
            .unwrap();

        let entry = wait_completed(&mut rx).await;
        assert_eq!(std::fs::read(entry.absolute_path()).unwrap(), b"GOOD");
        assert_eq!(server.requests_for("/good"), 1);
        assert!(part_files(&download_dir).is_empty());

        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn cancel_removes_part_and_does_not_index() {
        let body = vec![b'x'; 4096];
        let server =
            TestServer::start(move |_, _| Reply::chunked(&body, 1024, Duration::from_millis(400)));
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(4, "Cancel Me")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 4);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 4,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/slow")])),
            })
            .unwrap();
        wait_job_state(&mut rx, 4, |state| {
            matches!(state, DownloadJobState::Downloading { .. })
        })
        .await;

        let part = download_dir.join("Band/Record/03 - Cancel Me.flac.part");
        let target = download_dir.join("Band/Record/03 - Cancel Me.flac");
        wait_until("part receives initial bytes", || {
            std::fs::metadata(&part).is_ok_and(|meta| meta.len() >= 1024)
        })
        .await;

        handle
            .cmds
            .send(DownloadCmd::Cancel { track_id: 4 })
            .unwrap();
        let state = wait_job_state(&mut rx, 4, |state| {
            matches!(state, DownloadJobState::Cancelled)
        })
        .await;
        assert_eq!(state, DownloadJobState::Cancelled);
        // Cancellation is deferred until the old task observes it and removes
        // its own staging file (never while the task could still write it).
        wait_until("cancelled task removes its reserved .part", || {
            !part.exists()
        })
        .await;
        assert!(!part.exists(), "cancel must delete the reserved .part");
        assert!(!target.exists(), "cancel must never publish the final file");

        // Give the aborted task time to finish: no Completed/Index entry may appear.
        tokio::time::sleep(Duration::from_millis(350)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::Completed(_)),
                "no Completed after Cancel: {ev:?}"
            );
            if let DownloadEvent::Index(index) = ev {
                assert!(
                    index.get(4).is_none(),
                    "cancelled track must not be indexed: {index:?}"
                );
            }
        }
        let on_disk = DownloadIndex::load(&paths.downloads_file()).unwrap_or_default();
        assert!(on_disk.get(4).is_none());
        assert!(!part.exists());
        assert!(!target.exists());

        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn remove_deletes_file_empty_parents_and_index_entry() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let rel = "Band/Record/01 - Remove Me.flac";
        let file = download_dir.join(rel);
        write_file(&file, b"audio");
        write_file(&download_dir.join("keep.txt"), b"unrelated");
        let mut initial = DownloadIndex::default();
        initial.insert(entry_for_existing_file(5, &download_dir, rel));
        initial.save(&paths.downloads_file()).unwrap();

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.get(5).is_some());

        handle
            .cmds
            .send(DownloadCmd::Remove { track_id: 5 })
            .unwrap();
        wait_for(&mut rx, "Removed", |ev| {
            matches!(ev, DownloadEvent::Removed { track_id: 5 })
        })
        .await;
        let snapshot = match wait_for(
            &mut rx,
            "Index without removed entry",
            |ev| matches!(ev, DownloadEvent::Index(index) if index.get(5).is_none()),
        )
        .await
        {
            DownloadEvent::Index(index) => index,
            _ => unreachable!(),
        };
        assert!(snapshot.entries.is_empty());
        assert!(!file.exists());
        assert!(!download_dir.join("Band/Record").exists());
        assert!(!download_dir.join("Band").exists());
        assert!(download_dir.is_dir(), "root must never be removed");
        assert_eq!(
            std::fs::read(download_dir.join("keep.txt")).unwrap(),
            b"unrelated"
        );
        let on_disk = DownloadIndex::load(&paths.downloads_file()).unwrap();
        assert!(on_disk.entries.is_empty());

        // Unknown track ids are a harmless no-op.
        handle
            .cmds
            .send(DownloadCmd::Remove { track_id: 999 })
            .unwrap();
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn orphan_parts_are_cleaned_on_start() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let rel = Path::new("Band/Record/01 - Orphan.flac");
        let (target, part) = {
            let lock = DownloadsLock::try_acquire(&paths.downloads_file()).unwrap();
            let (target, part) = lock.reserve_target_path(&download_dir, rel, 99).unwrap();
            std::fs::write(&part, b"partial").unwrap();
            (target, part)
        };
        let foreign = download_dir.join("Band/Record/foreign.flac.part");
        write_file(&foreign, b"not registered");
        write_file(&download_dir.join("keep.txt"), b"keep");

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.entries.is_empty());
        assert!(!part.exists(), "journal-owned orphan part must be removed");
        assert!(!target.exists(), "cleanup must not touch final targets");
        assert!(foreign.exists(), "unregistered .part files are preserved");
        assert_eq!(std::fs::read(&foreign).unwrap(), b"not registered");
        assert_eq!(
            std::fs::read(download_dir.join("keep.txt")).unwrap(),
            b"keep"
        );
        assert!(!parts_journal_path(&paths.downloads_file()).exists());

        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn completed_track_is_not_enqueued_twice() {
        let server = TestServer::start(|path, _| match path {
            "/a" => Reply::ok(b"AAA"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let t = track(7, "Once");
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![t.clone()],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 7);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 7,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/a")])),
            })
            .unwrap();
        let _ = wait_completed(&mut rx).await;

        // Already in the index: enqueueing it again must be ignored.
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![t],
                album_id: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                DownloadEvent::Job { track_id, .. } => {
                    assert_ne!(track_id, 7, "completed track must not be queued again")
                }
                DownloadEvent::NeedStream { track_id, .. } => {
                    assert_ne!(track_id, 7, "completed track must not resolve again")
                }
                _ => {}
            }
        }

        // Duplicate ids inside a batch and a repeated enqueue while queued/in-flight
        // produce exactly one job and one resolution request.
        let dup = track(10, "Dup");
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![dup.clone(), dup.clone()],
                album_id: None,
            })
            .unwrap();
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![dup],
                album_id: None,
            })
            .unwrap();
        let mut queued_titles = 0usize;
        let mut queued_events = 0usize;
        let mut need_streams = 0usize;
        wait_until("duplicate batch results in one NeedStream", || {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    DownloadEvent::Job {
                        track_id: 10,
                        state: DownloadJobState::Queued,
                        ..
                    } => {
                        queued_events += 1;
                        queued_titles += 1;
                    }
                    DownloadEvent::NeedStream { track_id: 10, .. } => need_streams += 1,
                    _ => {}
                }
            }
            need_streams >= 1
        })
        .await;
        // Allow any duplicate events to arrive, then check counts.
        tokio::time::sleep(Duration::from_millis(80)).await;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                DownloadEvent::Job {
                    track_id: 10,
                    state: DownloadJobState::Queued,
                    ..
                } => queued_events += 1,
                DownloadEvent::NeedStream { track_id: 10, .. } => need_streams += 1,
                _ => {}
            }
        }
        assert_eq!(queued_events, 1, "one Queued event per track");
        assert_eq!(queued_titles, 1);
        assert_eq!(need_streams, 1, "one NeedStream per track");
        assert_eq!(server.requests_for("/a"), 1);

        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn index_persists_to_disk_after_completion() {
        let server = TestServer::start(|path, _| match path {
            "/song" => Reply::ok(b"PERSISTED"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let mut t = track(8, "Persist Me");
        t.album.as_mut().unwrap().cover = None;
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![t],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 8);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 8,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/song")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        wait_for(
            &mut rx,
            "Index snapshot",
            |ev| matches!(ev, DownloadEvent::Index(index) if index.get(8).is_some()),
        )
        .await;

        let on_disk = DownloadIndex::load(&paths.downloads_file()).unwrap();
        let stored = on_disk.get(8).expect("entry persisted to downloads.json");
        assert_eq!(stored, &entry);
        assert_eq!(stored.root, download_dir);
        assert_eq!(
            stored.rel_path,
            PathBuf::from("Band/Record/03 - Persist Me.flac")
        );
        assert_eq!(stored.title, "Persist Me");
        assert_eq!(stored.artists, "Band");
        assert_eq!(stored.album, "Record");
        assert_eq!(stored.album_id, Some(77));
        assert_eq!(stored.cover, None);
        assert_eq!(stored.duration, 210);
        assert_eq!(stored.codec, StreamCodec::Flac);
        assert_eq!(stored.bit_depth, Some(24));
        assert_eq!(stored.sample_rate, Some(96_000));
        assert_eq!(stored.bytes, 9);
        assert!(DateTime::parse_from_rfc3339(&stored.downloaded_at).is_ok());
        let abs = stored.absolute_path();
        assert!(abs.starts_with(&download_dir));
        assert_eq!(std::fs::read(abs).unwrap(), b"PERSISTED");

        stop_worker(handle, &mut rx).await;
    }

    // ---------------------------------------------------------------------
    // Hardened store contract and robustness tests
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn lock_busy_emits_unavailable_and_does_not_touch_store() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let index_path = paths.downloads_file();
        // A valid on-disk index with a missing file: pruning it would mutate the store.
        let mut index = DownloadIndex::default();
        index.insert(entry(1, &download_dir, "Band/Record/01 - Missing.flac"));
        index.save(&index_path).unwrap();
        let before = std::fs::read(&index_path).unwrap();

        let lock = DownloadsLock::try_acquire(&index_path).unwrap();
        let (_, orphan_part) = lock
            .reserve_target_path(&download_dir, Path::new("Band/Record/01 - Orphan.flac"), 2)
            .unwrap();
        std::fs::write(&orphan_part, b"partial").unwrap();

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        match wait_for(&mut rx, "Unavailable", |ev| {
            matches!(ev, DownloadEvent::Unavailable(_))
        })
        .await
        {
            DownloadEvent::Unavailable(reason) => assert!(!reason.is_empty()),
            _ => unreachable!(),
        }
        // Worker exits: event channel closes and commands can no longer be sent.
        let closed = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("channel should close promptly");
        assert!(closed.is_none(), "no jobs after a lock failure: {closed:?}");
        wait_until("worker command channel closed", || handle.cmds.is_closed()).await;
        assert!(
            handle.cmds.send(DownloadCmd::Shutdown).is_err(),
            "worker command channel closed"
        );
        assert_eq!(std::fs::read(&index_path).unwrap(), before);
        assert!(orphan_part.exists(), "lock failure must not run cleanup");
        drop(lock);
        drop(handle);

        // The lock was never stolen and is available once the holder releases it.
        let again = DownloadsLock::try_acquire(&index_path);
        assert!(again.is_ok());
    }

    #[tokio::test]
    async fn load_failure_emits_unavailable_without_overwrite_or_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let index_path = paths.downloads_file();

        // Journal-owned orphan staging file that must survive a failed load.
        let orphan_part = {
            let lock = DownloadsLock::try_acquire(&index_path).unwrap();
            let (_, part) = lock
                .reserve_target_path(&download_dir, Path::new("Band/Record/01 - Orphan.flac"), 2)
                .unwrap();
            std::fs::write(&part, b"partial").unwrap();
            part
        };
        let corrupt = b"{ this is not a downloads index".to_vec();
        write_file(&index_path, &corrupt);
        // A directory at the quarantine destination makes the quarantine rename fail.
        std::fs::create_dir_all(index_path.with_extension("json.corrupt")).unwrap();

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        wait_for(&mut rx, "Unavailable", |ev| {
            matches!(ev, DownloadEvent::Unavailable(_))
        })
        .await;
        let closed = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("worker should exit after load failure");
        assert!(closed.is_none());
        assert_eq!(
            std::fs::read(&index_path).unwrap(),
            corrupt,
            "corrupt index bytes must be preserved untouched"
        );
        assert!(orphan_part.exists(), "load failure must not run cleanup");
        assert!(
            paths.config_dir.join("downloads.json.corrupt").is_dir(),
            "quarantine destination blocker stays"
        );
        drop(handle);
    }

    #[tokio::test]
    async fn startup_prune_removes_missing_entries_and_emits_index() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let existing_rel = "Band/Record/01 - Existing.flac";
        write_file(&download_dir.join(existing_rel), b"audio");
        let mut initial = DownloadIndex::default();
        initial.insert(entry(1, &download_dir, existing_rel));
        initial.insert(entry(2, &download_dir, "Band/Record/01 - Missing.flac"));
        initial.save(&paths.downloads_file()).unwrap();

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        let ids: Vec<u64> = startup.entries.keys().copied().collect();
        assert_eq!(ids, vec![1], "missing entry pruned, existing retained");
        let on_disk = DownloadIndex::load(&paths.downloads_file()).unwrap();
        let ids: Vec<u64> = on_disk.entries.keys().copied().collect();
        assert_eq!(ids, vec![1], "pruned index persisted");
        assert!(download_dir.join(existing_rel).exists());
        stop_worker(handle, &mut rx).await;

        // Unchanged startup still emits the full Index snapshot for the App.
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.get(1).is_some());
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn stream_unauthorized_fails_without_retry_and_sanitizes_message() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(11, "Unauthorized")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 11);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 11,
                attempt: need.attempt,
                result: Err(ApiError::Unauthorized(
                    "token=SUPERSECRET refresh=ALSOSECRET".to_owned(),
                )),
            })
            .unwrap();
        let state = wait_job_state(&mut rx, 11, |state| {
            matches!(state, DownloadJobState::Failed(_))
        })
        .await;
        match state {
            DownloadJobState::Failed(message) => {
                assert!(!message.contains("SUPERSECRET"));
                assert!(!message.contains("ALSOSECRET"));
                assert!(!message.is_empty());
            }
            _ => unreachable!(),
        }

        // Unauthorized must not trigger resolve retries.
        tokio::time::sleep(Duration::from_millis(150)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::NeedStream { .. }),
                "Unauthorized must fail immediately: {ev:?}"
            );
            if let DownloadEvent::Index(index) = ev {
                assert!(index.get(11).is_none());
            }
        }
        assert!(part_files(&download_dir).is_empty());
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn resolve_errors_retry_twice_with_backoff_then_fail() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let started = Instant::now();
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(12, "Retry Resolve")],
                album_id: None,
            })
            .unwrap();
        for round in 0..3 {
            let need = wait_need_stream(&mut rx).await;
            assert_eq!(need.track_id, 12, "round {round}");
            handle
                .cmds
                .send(DownloadCmd::StreamResolved {
                    track_id: 12,
                    attempt: need.attempt,
                    result: Err(ApiError::Transport("offline".to_owned())),
                })
                .unwrap();
        }
        let state = wait_job_state(&mut rx, 12, |state| {
            matches!(state, DownloadJobState::Failed(_))
        })
        .await;
        assert!(matches!(state, DownloadJobState::Failed(_)));
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "two 500 ms backoffs expected, elapsed {:?}",
            started.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::NeedStream { .. }),
                "no fourth resolution attempt allowed: {ev:?}"
            );
            if let DownloadEvent::Index(index) = ev {
                assert!(index.get(12).is_none());
            }
        }
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn resolve_error_recovers_within_retries() {
        let server = TestServer::start(|path, _| match path {
            "/ok" => Reply::ok(b"RECOVERED-VIA-RESOLVE"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(13, "Recover Resolve")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 13);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 13,
                attempt: need.attempt,
                result: Err(ApiError::Api {
                    status: 503,
                    message: "unavailable".to_owned(),
                }),
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 13);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 13,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/ok")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        assert_eq!(
            std::fs::read(entry.absolute_path()).unwrap(),
            b"RECOVERED-VIA-RESOLVE"
        );
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn fetch_403_second_time_fails_without_looping() {
        let server = TestServer::start(|path, _| match path {
            "/gone" => Reply::status(410),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(14, "Expired Twice")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 14);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 14,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/gone")])),
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 14);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 14,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/gone")])),
            })
            .unwrap();
        let state = wait_job_state(&mut rx, 14, |state| {
            matches!(state, DownloadJobState::Failed(_))
        })
        .await;
        assert!(matches!(state, DownloadJobState::Failed(_)));
        tokio::time::sleep(Duration::from_millis(150)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::NeedStream { .. }),
                "only one re-resolve is allowed: {ev:?}"
            );
            if let DownloadEvent::Index(index) = ev {
                assert!(index.get(14).is_none());
            }
        }
        assert_eq!(server.requests_for("/gone"), 2);
        assert!(part_files(&download_dir).is_empty());
        let target = download_dir.join("Band/Record/03 - Expired Twice.flac");
        assert!(!target.exists());
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn reauth_with_new_codec_switches_target_extension() {
        let server = TestServer::start(|path, _| match path {
            "/flac" => Reply::status(403),
            "/aac" => Reply::ok(b"AAC-FALLBACK"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(15, "Switch Codec")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 15);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 15,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/flac")])),
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 15);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 15,
                attempt: need.attempt,
                result: Ok(aac_stream(&[server.url("/aac")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        assert_eq!(entry.codec, StreamCodec::Aac);
        assert_eq!(
            entry.rel_path,
            PathBuf::from("Band/Record/03 - Switch Codec.m4a")
        );
        assert_eq!(
            std::fs::read(entry.absolute_path()).unwrap(),
            b"AAC-FALLBACK"
        );
        assert!(
            !download_dir
                .join("Band/Record/03 - Switch Codec.flac")
                .exists()
        );
        assert!(
            !download_dir
                .join("Band/Record/03 - Switch Codec.flac.part")
                .exists()
        );
        assert!(part_files(&download_dir).is_empty());
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn fetch_500_retries_whole_fetch_and_recovers() {
        let server = TestServer::start(|path, index| match (path, index) {
            ("/flaky", 0) | ("/flaky", 1) => Reply::status(500),
            ("/flaky", _) => Reply::ok(b"RECOVERED"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let started = Instant::now();
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(16, "Flaky")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 16);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 16,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/flaky")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        assert_eq!(std::fs::read(entry.absolute_path()).unwrap(), b"RECOVERED");
        assert_eq!(server.requests_for("/flaky"), 3);
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "two 500 ms fetch backoffs expected, elapsed {:?}",
            started.elapsed()
        );
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn fetch_500_exhausts_retries_and_fails() {
        let server = TestServer::start(|path, _| match path {
            "/down" => Reply::status(500),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(17, "Always 500")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 17);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 17,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/down")])),
            })
            .unwrap();
        let state = wait_job_state(&mut rx, 17, |state| {
            matches!(state, DownloadJobState::Failed(_))
        })
        .await;
        assert!(matches!(state, DownloadJobState::Failed(_)));
        let seen = server.requests.lock().unwrap().clone();
        assert_eq!(server.requests_for("/down"), 3, "paths: {seen:?}");
        assert!(part_files(&download_dir).is_empty());
        assert!(
            !download_dir
                .join("Band/Record/03 - Always 500.flac")
                .exists()
        );
        let on_disk = DownloadIndex::load(&paths.downloads_file()).unwrap_or_default();
        assert!(on_disk.get(17).is_none());
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn progress_is_throttled_and_final_progress_is_reported() {
        let body: Vec<u8> = (0..10_240).map(|i| (i % 251) as u8).collect();
        let server =
            TestServer::start(move |_, _| Reply::chunked(&body, 1024, Duration::from_millis(60)));
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(18, "Progress")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 18);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 18,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/chunks")])),
            })
            .unwrap();

        let mut progress = Vec::new();
        let entry = loop {
            let ev = wait_for(&mut rx, "progress/completion", |ev| {
                matches!(
                    ev,
                    DownloadEvent::Job {
                        track_id: 18,
                        state: DownloadJobState::Downloading { .. } | DownloadJobState::Tagging,
                        ..
                    } | DownloadEvent::Completed(_)
                )
            })
            .await;
            match ev {
                DownloadEvent::Job {
                    state: DownloadJobState::Downloading { received, total },
                    ..
                } => progress.push((received, total)),
                DownloadEvent::Job {
                    state: DownloadJobState::Tagging,
                    ..
                } => {}
                DownloadEvent::Completed(entry) => break entry,
                _ => unreachable!(),
            }
        };
        assert_eq!(entry.bytes, 10_240);
        assert_eq!(progress.len(), {
            // Initial event + throttled updates + final progress. 1024-byte chunks
            // every 60 ms = ~600 ms; with a 200 ms throttle there are only a few.
            let throttle_updates = 4; // ceil(600/200) at most
            let events = 1 + throttle_updates + 1;
            let len = progress.len();
            assert!(
                (2..=events).contains(&len),
                "expected throttled progress (2..={events} events), got {len}: {progress:?}"
            );
            len
        });
        let (last_received, last_total) = *progress.last().unwrap();
        assert_eq!(last_received, 10_240);
        assert_eq!(last_total, Some(10_240));

        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn concurrency_limit_and_set_concurrency_clamping() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 1);
        let _ = wait_startup_index(&mut rx).await;

        let tracks: Vec<Track> = (1..=5).map(|id| track(id, &format!("Job {id}"))).collect();
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks,
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 1);

        // Lowering/clamping to 1 (0 -> 1) never starts more jobs.
        handle.cmds.send(DownloadCmd::SetConcurrency(0)).unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::NeedStream { .. }),
                "concurrency 1 must not start a second job: {ev:?}"
            );
        }

        // 9 clamps to 4: three more jobs start (total four active), never the fifth.
        handle.cmds.send(DownloadCmd::SetConcurrency(9)).unwrap();
        let mut started = vec![1u64];
        while started.len() < 4 {
            let next = wait_need_stream(&mut rx).await;
            started.push(next.track_id);
        }
        assert_eq!(started, vec![1, 2, 3, 4]);
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::NeedStream { track_id: 5, .. }),
                "clamp to 4 must not start the fifth job: {ev:?}"
            );
        }

        // Lowering to 0 (clamp 1) does not cancel running jobs; finishing the
        // active jobs still lets the queued fifth job start once capacity exists.
        handle.cmds.send(DownloadCmd::SetConcurrency(0)).unwrap();
        for id in [2u64, 3, 4] {
            handle
                .cmds
                .send(DownloadCmd::Cancel { track_id: id })
                .unwrap();
            wait_job_state(&mut rx, id, |state| {
                matches!(state, DownloadJobState::Cancelled)
            })
            .await;
        }
        // Job 1 is still active and concurrency is 1: job 5 must wait.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let drain = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert!(
            drain
                .iter()
                .all(|ev| !matches!(ev, DownloadEvent::NeedStream { track_id: 5, .. })),
            "job 5 must wait while job 1 occupies the single slot: {drain:?}"
        );
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 1,
                attempt: need.attempt,
                result: Err(ApiError::Unauthorized("session ended".to_owned())),
            })
            .unwrap();
        wait_job_state(&mut rx, 1, |state| {
            matches!(state, DownloadJobState::Failed(_))
        })
        .await;
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 5);

        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn cover_fetch_skips_untrusted_destination_and_download_remains_best_effort() {
        let server = TestServer::start(|path, _| match path {
            "/cover" => Reply::status(404),
            "/audio" => Reply::ok(b"AUDIO-WITHOUT-COVER"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let mut t = track(25, "Cover");
        t.album.as_mut().unwrap().cover = Some(server.url("/cover"));
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![t],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 25);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 25,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/audio")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        assert_eq!(
            std::fs::read(entry.absolute_path()).unwrap(),
            b"AUDIO-WITHOUT-COVER"
        );
        assert_eq!(entry.cover, Some(server.url("/cover")));
        assert_eq!(
            server.requests_for("/cover"),
            0,
            "untrusted loopback cover destination must be skipped before connecting"
        );
        assert!(part_files(&download_dir).is_empty());
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn tag_failure_is_tolerated_and_audio_bytes_survive() {
        let server = TestServer::start(|path, _| match path {
            "/garbage" => Reply::ok(b"NOT-A-REAL-AUDIO-CONTAINER"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let mut t = track(19, "Garbage");
        t.album.as_mut().unwrap().cover = None;
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![t],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 19);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 19,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/garbage")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        assert_eq!(
            std::fs::read(entry.absolute_path()).unwrap(),
            b"NOT-A-REAL-AUDIO-CONTAINER"
        );
        assert!(part_files(&download_dir).is_empty());
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn multidisc_batch_uses_disc_prefix_for_every_track() {
        let server = TestServer::start(|path, _| match path {
            "/data" => Reply::ok(b"DATA"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let mut one = track(21, "One");
        one.disc_number = Some(1);
        one.track_number = Some(3);
        let mut two = track(22, "Two");
        two.disc_number = Some(2);
        two.track_number = Some(4);
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![one, two],
                album_id: Some(77),
            })
            .unwrap();
        let mut needs = vec![
            wait_need_stream(&mut rx).await,
            wait_need_stream(&mut rx).await,
        ];
        needs.sort_by_key(|need| need.track_id);
        let ids: Vec<u64> = needs.iter().map(|need| need.track_id).collect();
        assert_eq!(ids, vec![21, 22]);
        for need in needs {
            handle
                .cmds
                .send(DownloadCmd::StreamResolved {
                    track_id: need.track_id,
                    attempt: need.attempt,
                    result: Ok(flac_stream(&[server.url("/data")])),
                })
                .unwrap();
        }
        let mut entries = HashMap::new();
        for _ in 0..2 {
            let entry = wait_completed(&mut rx).await;
            entries.insert(entry.track_id, entry);
        }
        let one = entries.get(&21).expect("track 21 completed");
        let two = entries.get(&22).expect("track 22 completed");
        assert_eq!(one.rel_path, PathBuf::from("Band/Record/1-03 - One.flac"));
        assert_eq!(two.rel_path, PathBuf::from("Band/Record/2-04 - Two.flac"));
        assert_eq!(std::fs::read(one.absolute_path()).unwrap(), b"DATA");
        assert_eq!(std::fs::read(two.absolute_path()).unwrap(), b"DATA");
        assert!(part_files(&download_dir).is_empty());
        stop_worker(handle, &mut rx).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn remove_delete_failure_keeps_index_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let rel = "Band/Record/01 - Locked.flac";
        let file = download_dir.join(rel);
        write_file(&file, b"locked");
        // Hold the file open without FILE_SHARE_DELETE so deleting it fails
        // with a sharing violation on Windows.
        let guarded = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0x1 | 0x2)
                .open(&file)
                .unwrap()
        };
        let mut initial = DownloadIndex::default();
        initial.insert(entry_for_existing_file(23, &download_dir, rel));
        initial.save(&paths.downloads_file()).unwrap();

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.get(23).is_some());
        handle
            .cmds
            .send(DownloadCmd::Remove { track_id: 23 })
            .unwrap();
        let state = wait_job_state(&mut rx, 23, |state| {
            matches!(state, DownloadJobState::Failed(_))
        })
        .await;
        assert!(matches!(state, DownloadJobState::Failed(_)));
        let snapshot = match wait_for(
            &mut rx,
            "Index unchanged after delete failure",
            |ev| matches!(ev, DownloadEvent::Index(index) if index.get(23).is_some()),
        )
        .await
        {
            DownloadEvent::Index(index) => index,
            _ => unreachable!(),
        };
        assert!(snapshot.get(23).is_some());
        assert!(file.exists(), "file kept when delete fails");
        assert!(
            DownloadIndex::load(&paths.downloads_file())
                .unwrap()
                .get(23)
                .is_some()
        );
        // Expect no Removed event.
        tokio::time::sleep(Duration::from_millis(120)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::Removed { .. }),
                "no Removed after delete failure: {ev:?}"
            );
        }
        stop_worker(handle, &mut rx).await;
        drop(guarded);
    }

    #[tokio::test]
    async fn shutdown_cleans_parts_and_releases_lock() {
        let body = vec![b'z'; 8192];
        let _server =
            TestServer::start(move |_, _| Reply::chunked(&body, 1024, Duration::from_millis(400)));
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(24, "Shutdown")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 24);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 24,
                attempt: need.attempt,
                result: Ok(flac_stream(&[_server.url("/slow")])),
            })
            .unwrap();
        wait_job_state(&mut rx, 24, |state| {
            matches!(state, DownloadJobState::Downloading { .. })
        })
        .await;
        let part = download_dir.join("Band/Record/03 - Shutdown.flac.part");
        let target = download_dir.join("Band/Record/03 - Shutdown.flac");
        wait_until("part receives initial bytes", || {
            std::fs::metadata(&part).is_ok_and(|meta| meta.len() >= 1024)
        })
        .await;

        stop_worker(handle, &mut rx).await;
        assert!(
            !part.exists(),
            "graceful shutdown removes own pending .part"
        );
        assert!(!target.exists());
        assert!(part_files(&download_dir).is_empty());
        let on_disk = DownloadIndex::load(&paths.downloads_file()).unwrap_or_default();
        assert!(on_disk.get(24).is_none());
        assert!(!parts_journal_path(&paths.downloads_file()).exists());
        // Ownership lock was released when the worker exited.
        let lock = DownloadsLock::try_acquire(&paths.downloads_file());
        assert!(
            lock.is_ok(),
            "worker must release the ownership lock on exit"
        );
        drop(lock);
    }

    #[tokio::test]
    async fn dropping_handle_stops_worker_and_releases_lock() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;
        drop(handle);
        let closed = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("worker must stop when the last handle drops");
        assert!(closed.is_none());
        let lock = DownloadsLock::try_acquire(&paths.downloads_file());
        assert!(lock.is_ok());
    }

    // ---------------------------------------------------------------------
    // Task 19 fix round 1: attempt handshake, staged ownership, cover limit,
    // journal refresh and crash-recoverable publication.
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn stale_stream_response_from_cancelled_attempt_is_ignored() {
        let server = TestServer::start(|path, _| match path {
            "/good" => Reply::ok(b"FRESH"),
            "/stale" => Reply::ok(b"STALE"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(30, "Retry")],
                album_id: None,
            })
            .unwrap();
        let first = wait_need_stream(&mut rx).await;
        assert_eq!(first.track_id, 30);
        handle
            .cmds
            .send(DownloadCmd::Cancel { track_id: 30 })
            .unwrap();
        wait_job_state(&mut rx, 30, |state| {
            matches!(state, DownloadJobState::Cancelled)
        })
        .await;

        // Cancel + re-enqueue the same track while the old resolution is still
        // pending: the replacement gets a brand-new attempt token.
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(30, "Retry")],
                album_id: None,
            })
            .unwrap();
        let second = wait_need_stream(&mut rx).await;
        assert_eq!(second.track_id, 30);
        assert_ne!(second.attempt, first.attempt);

        // Late responses for the cancelled attempt are ignored: neither the old
        // Unauthorized nor the old stream may affect the replacement job.
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 30,
                attempt: first.attempt,
                result: Err(ApiError::Unauthorized("stale".to_owned())),
            })
            .unwrap();
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 30,
                attempt: first.attempt,
                result: Ok(flac_stream(&[server.url("/stale")])),
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                DownloadEvent::Job {
                    track_id: 30,
                    state,
                    ..
                } => panic!("stale attempt changed the replacement job: {state:?}"),
                DownloadEvent::NeedStream { track_id: 30, .. } => {
                    panic!("stale attempt triggered another resolution")
                }
                DownloadEvent::Completed(_) | DownloadEvent::Removed { .. } => {
                    panic!("stale attempt completed/removed the replacement: {ev:?}")
                }
                _ => {}
            }
        }
        assert_eq!(server.requests_for("/stale"), 0);

        // The current attempt is still awaited and accepts the fresh stream.
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 30,
                attempt: second.attempt,
                result: Ok(flac_stream(&[server.url("/good")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        assert_eq!(std::fs::read(entry.absolute_path()).unwrap(), b"FRESH");
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn resolve_retry_bumps_attempt_and_ignores_old_attempt_response() {
        let server = TestServer::start(|path, _| match path {
            "/ok" => Reply::ok(b"AFTER-RETRY"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(31, "Attempt Retry")],
                album_id: None,
            })
            .unwrap();
        let first = wait_need_stream(&mut rx).await;
        assert_eq!(first.track_id, 31);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 31,
                attempt: first.attempt,
                result: Err(ApiError::Transport("offline".to_owned())),
            })
            .unwrap();
        let second = wait_need_stream(&mut rx).await;
        assert_eq!(second.track_id, 31);
        assert_ne!(
            second.attempt, first.attempt,
            "each resolution request must carry a fresh attempt"
        );

        // A late OK for the superseded attempt must not start a download.
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 31,
                attempt: first.attempt,
                result: Ok(flac_stream(&[server.url("/ok")])),
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(
                    ev,
                    DownloadEvent::Completed(_)
                        | DownloadEvent::Job {
                            state: DownloadJobState::Downloading { .. },
                            ..
                        }
                ),
                "stale attempt started a download: {ev:?}"
            );
        }
        assert_eq!(server.requests_for("/ok"), 0);

        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 31,
                attempt: second.attempt,
                result: Ok(flac_stream(&[server.url("/ok")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        assert_eq!(
            std::fs::read(entry.absolute_path()).unwrap(),
            b"AFTER-RETRY"
        );
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn cancel_during_slow_tag_defers_cleanup_and_replacement_gets_distinct_part() {
        let flac = minimal_flac_bytes();
        let flac_for_server = flac.clone();
        let server = TestServer::start(move |path, _| match path {
            "/audio" => Reply::ok(&flac_for_server),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let gate = TagGateHandle::install(32);
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(32, "Slow Tag")],
                album_id: None,
            })
            .unwrap();
        let first = wait_need_stream(&mut rx).await;
        assert_eq!(first.track_id, 32);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 32,
                attempt: first.attempt,
                result: Ok(flac_stream(&[server.url("/audio")])),
            })
            .unwrap();
        wait_job_state(&mut rx, 32, |state| {
            matches!(state, DownloadJobState::Tagging)
        })
        .await;
        // Wait for the closure-entry acknowledgement: the blocking tag closure
        // is now paused inside the gate (past the cancel check).
        gate.wait_entered(Duration::from_secs(5));
        let base_part = download_dir.join("Band/Record/03 - Slow Tag.flac.part");
        wait_until("staging part has audio before slow tag", || {
            std::fs::metadata(&base_part).is_ok_and(|meta| meta.len() > 0)
        })
        .await;

        // Cancel while the blocking tag write is still running: the staging
        // file stays reserved until the old task actually stops.
        handle
            .cmds
            .send(DownloadCmd::Cancel { track_id: 32 })
            .unwrap();
        wait_job_state(&mut rx, 32, |state| {
            matches!(state, DownloadJobState::Cancelled)
        })
        .await;
        assert!(
            base_part.is_file(),
            "cancel must not release/delete the part while the old task can still write it"
        );

        // Re-enqueue the same track while the old task is still blocked: the
        // new reservation cannot claim the busy staging path and gets a suffix.
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(32, "Slow Tag")],
                album_id: None,
            })
            .unwrap();
        let second = wait_need_stream(&mut rx).await;
        assert_eq!(second.track_id, 32);
        assert_ne!(second.attempt, first.attempt);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 32,
                attempt: second.attempt,
                result: Ok(flac_stream(&[server.url("/audio")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        assert_eq!(
            entry.rel_path,
            PathBuf::from("Band/Record/03 - Slow Tag (32).flac"),
            "replacement must reserve a distinct target/part while the old part exists"
        );
        let replacement_bytes = std::fs::read(entry.absolute_path()).unwrap();
        assert!(&replacement_bytes.starts_with(b"fLaC"));
        assert!(
            replacement_bytes.len() > flac.len(),
            "replacement is tagged"
        );
        assert!(
            base_part.is_file(),
            "old staging part remains owned until the old task finishes"
        );

        // Let the old blocking tag write return: the cancelled task cleans its
        // own part and never touches the replacement's part or final file.
        gate.release();
        wait_until("cancelled task removed its own staging part", || {
            !base_part.exists()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            std::fs::read(entry.absolute_path()).unwrap(),
            replacement_bytes,
            "old task must not overwrite/delete the replacement file"
        );
        assert!(
            part_files(&download_dir).is_empty(),
            "no orphan staging files: {:?}",
            part_files(&download_dir)
        );

        // Remove the replacement download and enqueue again once the old part
        // is gone: the base slot is free again, and the already-ended old task
        // must never delete the new reservation's staging file.
        handle
            .cmds
            .send(DownloadCmd::Remove { track_id: 32 })
            .unwrap();
        wait_for(&mut rx, "Removed(32)", |ev| {
            matches!(ev, DownloadEvent::Removed { track_id: 32 })
        })
        .await;
        assert!(!entry.absolute_path().exists());
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(32, "Slow Tag")],
                album_id: None,
            })
            .unwrap();
        let third = wait_need_stream(&mut rx).await;
        assert_eq!(third.track_id, 32);
        assert_ne!(third.attempt, second.attempt);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 32,
                attempt: third.attempt,
                result: Ok(flac_stream(&[server.url("/audio")])),
            })
            .unwrap();
        let third_entry = wait_completed(&mut rx).await;
        assert_eq!(
            third_entry.rel_path,
            PathBuf::from("Band/Record/03 - Slow Tag.flac"),
            "the base slot is free again once the old cancelled part is gone"
        );
        let third_bytes = std::fs::read(third_entry.absolute_path()).unwrap();
        assert!(&third_bytes.starts_with(b"fLaC"));
        assert!(third_bytes.len() > flac.len());
        assert!(part_files(&download_dir).is_empty());

        stop_worker(handle, &mut rx).await;
        assert_eq!(
            std::fs::read(third_entry.absolute_path()).unwrap(),
            third_bytes
        );
        assert!(!parts_journal_path(&paths.downloads_file()).exists());
        let on_disk = DownloadIndex::load(&paths.downloads_file()).unwrap();
        assert_eq!(on_disk.get(32), Some(&third_entry));
    }

    #[tokio::test]
    async fn cover_fetch_enforces_limit_for_unknown_length_and_accepts_valid_chunked_body() {
        let oversized = vec![b'x'; 4096];
        let valid = b"VALID-COVER-BYTES".to_vec();
        let valid_for_handler = valid.clone();
        let server = TestServer::start(move |path, _| match path {
            "/oversized" => Reply::chunked_unknown_length(&oversized, 512, Duration::ZERO),
            "/valid" => Reply::chunked_unknown_length(&valid_for_handler, 4, Duration::ZERO),
            "/declared" => Reply::ok(b"1234567890"),
            _ => Reply::status(404),
        });
        let client = build_cover_client().unwrap();

        // Declared Content-Length above the limit is rejected before reading.
        assert_eq!(
            fetch_cover_with_limit(&client, &server.url("/declared"), 4, true).await,
            None
        );
        // Unknown Content-Length: chunks are accumulated only until the limit
        // would be crossed, then the body is dropped.
        assert_eq!(
            fetch_cover_with_limit(&client, &server.url("/oversized"), 1024, true).await,
            None
        );
        // A valid unknown-length body within the limit is returned intact.
        assert_eq!(
            fetch_cover_with_limit(&client, &server.url("/valid"), 1024, true).await,
            Some(valid.clone())
        );
        // The loopback-enabled helper accepts the valid body under the default limit.
        assert_eq!(
            fetch_cover_with_limit(&client, &server.url("/valid"), MAX_COVER_BYTES, true).await,
            Some(valid.clone())
        );
        // The production entry point rejects the non-TIDAL loopback destination
        // before sending any request.
        let before = server.requests_for("/valid");
        assert_eq!(
            fetch_cover(Some(&client), &server.url("/valid")).await,
            None
        );
        assert_eq!(server.requests_for("/valid"), before);
    }

    #[tokio::test]
    async fn cover_fetch_rejects_untrusted_destinations_before_contacting_them() {
        let server = TestServer::start(|_, _| Reply::ok(b"SECRET"));
        let client = build_cover_client().unwrap();
        let loopback = server.url("/cover");

        // Production entry point rejects plain HTTP loopback (not a TIDAL host).
        assert_eq!(fetch_cover(Some(&client), &loopback).await, None);
        // Even the loopback-enabled test policy rejects userinfo tricks.
        let userinfo = loopback.replacen("http://", "http://resources.tidal.com@", 1);
        assert_eq!(
            fetch_cover_with_limit(&client, &userinfo, 1024, true).await,
            None
        );
        // Non-TIDAL HTTPS hosts and non-HTTP schemes are untrusted too.
        assert_eq!(
            fetch_cover_with_limit(&client, "https://evil.example/cover.jpg", 1024, true).await,
            None
        );
        assert_eq!(
            fetch_cover_with_limit(&client, "file:///etc/passwd", 1024, true).await,
            None
        );
        assert_eq!(server.requests_for("/cover"), 0);
    }

    #[tokio::test]
    async fn cover_fetch_validates_redirect_hops_and_caps_redirects() {
        let server = TestServer::start(|path, _| match path {
            "/start" => Reply::redirect(302, "/hop"),
            "/hop" => Reply::ok(b"REDIRECTED-COVER"),
            "/to-untrusted" => Reply::redirect(302, "https://evil.example/cover.jpg"),
            "/loop" => Reply::redirect(302, "/loop"),
            _ => Reply::status(404),
        });
        let client = build_cover_client().unwrap();
        assert_eq!(
            fetch_cover_with_limit(&client, &server.url("/start"), 1024, true).await,
            Some(b"REDIRECTED-COVER".to_vec())
        );
        // A redirect to a non-TIDAL host is rejected without contacting it.
        assert_eq!(
            fetch_cover_with_limit(&client, &server.url("/to-untrusted"), 1024, true).await,
            None
        );
        assert_eq!(server.requests_for("/to-untrusted"), 1);
        // Redirect chains are bounded.
        assert_eq!(
            fetch_cover_with_limit(&client, &server.url("/loop"), 1024, true).await,
            None
        );
        assert_eq!(
            server.requests_for("/loop"),
            MAX_COVER_REDIRECTS + 1,
            "one initial request plus at most MAX_COVER_REDIRECTS followed hops"
        );
    }

    #[tokio::test]
    async fn tagged_flac_publishes_and_refreshed_journal_is_cleaned_on_shutdown() {
        let flac = minimal_flac_bytes();
        let flac_for_server = flac.clone();
        let server = TestServer::start(move |path, _| match path {
            "/audio" => Reply::ok(&flac_for_server),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let mut t = track(33, "Tagged");
        t.album.as_mut().unwrap().cover = None;
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![t],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 33);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 33,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/audio")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        let file = entry.absolute_path();
        let bytes = std::fs::read(&file).unwrap();
        assert_eq!(&bytes[..4], b"fLaC");
        assert!(
            bytes.len() > flac.len(),
            "valid FLAC is tagged (metadata added): {} vs {}",
            bytes.len(),
            flac.len()
        );
        assert!(
            bytes.windows(9).any(|window| window == b"FAKEAUDIO"),
            "audio payload preserved"
        );
        assert_eq!(entry.bytes, bytes.len() as u64);
        assert_eq!(
            entry.file_identity,
            file_identity(&file).unwrap(),
            "completed entry must carry the published file's OS identity proof"
        );
        // The rounded journal entry still references the (now renamed-away)
        // staging path; only shutdown/startup cleanup forgets it.
        assert!(parts_journal_path(&paths.downloads_file()).exists());

        stop_worker(handle, &mut rx).await;
        assert!(
            file.is_file(),
            "shutdown cleanup must never touch published files"
        );
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        assert!(!parts_journal_path(&paths.downloads_file()).exists());
    }

    #[tokio::test]
    async fn crash_after_index_commit_before_rename_is_reconciled_on_start() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let index_path = paths.downloads_file();
        let rel_str = "Band/Record/03 - Crash A.flac";
        let rel = Path::new(rel_str);

        let (target, part) = {
            let lock = DownloadsLock::try_acquire(&index_path).unwrap();
            let (target, part) = lock.reserve_target_path(&download_dir, rel, 40).unwrap();
            // Tagging succeeded through the journal-aware store operation and
            // finalized the journal proof to the replacement identity.
            write_file(&part, &minimal_flac_bytes());
            lock.write_tags_reserved(&part, &track(40, "Crash A"), None)
                .unwrap();
            let identity = file_identity(&part).unwrap().expect("tagged part identity");
            // Write-ahead index commit happened before the crash (rename never ran).
            let mut stale = entry(40, &download_dir, rel_str);
            stale.file_identity = Some(identity);
            let mut index = DownloadIndex::default();
            index.insert(stale);
            index.save(&index_path).unwrap();
            (target, part)
        };
        assert!(part.is_file() && !target.exists());

        // Crash recovery on restart: cleanup removes the journal-proven tagged
        // part and prune_missing drops the entry whose target never appeared.
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(
            startup.entries.is_empty(),
            "entry pointing at the missing target must be pruned: {:?}",
            startup.entries.keys().collect::<Vec<_>>()
        );
        assert!(!part.exists(), "journal-owned tagged part must be cleaned");
        assert!(!target.exists());
        assert!(!parts_journal_path(&index_path).exists());
        assert!(DownloadIndex::load(&index_path).unwrap().entries.is_empty());
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn crash_after_rename_before_event_is_recovered_as_indexed_on_start() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let index_path = paths.downloads_file();
        let rel_str = "Band/Record/03 - Crash B.flac";
        let rel = Path::new(rel_str);

        let (target, part) = {
            let lock = DownloadsLock::try_acquire(&index_path).unwrap();
            let (target, part) = lock.reserve_target_path(&download_dir, rel, 41).unwrap();
            write_file(&part, &minimal_flac_bytes());
            lock.write_tags_reserved(&part, &track(41, "Crash B"), None)
                .unwrap();
            let identity = file_identity(&part).unwrap().expect("tagged part identity");
            // Write-ahead commit, then the rename succeeded, then the process
            // stopped before emitting Completed/Index to the App.
            let mut stale = entry(41, &download_dir, rel_str);
            stale.file_identity = Some(identity);
            let mut index = DownloadIndex::default();
            index.insert(stale);
            index.save(&index_path).unwrap();
            std::fs::rename(&part, &target).unwrap();
            (target, part)
        };
        assert!(target.is_file() && !part.exists());
        let target_identity = file_identity(&target).unwrap().expect("target identity");
        assert_eq!(
            &std::fs::read(&target).unwrap()[..4],
            b"fLaC",
            "target carries the tagged file"
        );

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        let recovered = startup
            .get(41)
            .expect("indexed target must survive startup reconciliation");
        assert_eq!(
            recovered.file_identity,
            Some(target_identity),
            "persisted identity proof must match the recovered target"
        );
        assert!(target.is_file());
        assert!(
            !parts_journal_path(&index_path).exists(),
            "stale journal entry forgotten without touching the final file"
        );
        let on_disk = DownloadIndex::load(&index_path).unwrap();
        assert_eq!(
            on_disk.get(41).map(|entry| entry.file_identity),
            Some(Some(target_identity))
        );

        // The recovered entry owns the target: re-enqueue is deduped.
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(41, "Crash B")],
                album_id: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::NeedStream { track_id: 41, .. }),
                "indexed recovered track must not resolve again: {ev:?}"
            );
        }
        stop_worker(handle, &mut rx).await;
        assert!(target.is_file());
        assert_eq!(
            &std::fs::read(&target).unwrap()[..4],
            b"fLaC",
            "recovered target remains untouched"
        );
    }

    #[tokio::test]
    async fn publish_rename_failure_restores_index_and_cleans_part() {
        let flac = minimal_flac_bytes();
        let flac_for_server = flac.clone();
        let server = TestServer::start(move |path, _| match path {
            "/audio" => Reply::ok(&flac_for_server),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let gate = TagGateHandle::install(34);
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(34, "Publish Fail")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 34);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 34,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/audio")])),
            })
            .unwrap();
        wait_job_state(&mut rx, 34, |state| {
            matches!(state, DownloadJobState::Tagging)
        })
        .await;
        gate.wait_entered(Duration::from_secs(5));
        let part = download_dir.join("Band/Record/03 - Publish Fail.flac.part");
        let target = download_dir.join("Band/Record/03 - Publish Fail.flac");
        wait_until("staging part has audio before tag", || {
            std::fs::metadata(&part).is_ok_and(|meta| meta.len() > 0)
        })
        .await;

        // Make the reserved final target a non-empty directory while tagging
        // is paused: the write-ahead index save succeeds, then the rename fails.
        std::fs::create_dir_all(&target).unwrap();
        write_file(&target.join("blocker.txt"), b"blocker");
        gate.release();

        let state = wait_job_state(&mut rx, 34, |state| {
            matches!(state, DownloadJobState::Failed(_))
        })
        .await;
        assert!(matches!(state, DownloadJobState::Failed(_)));
        let snapshot = match wait_for(
            &mut rx,
            "Index restored after rename failure",
            |ev| matches!(ev, DownloadEvent::Index(index) if index.entries.is_empty()),
        )
        .await
        {
            DownloadEvent::Index(index) => index,
            _ => unreachable!(),
        };
        assert!(snapshot.entries.is_empty());
        assert!(
            !part.exists(),
            "staged part removed after the failed publication"
        );
        assert!(target.is_dir(), "blocking target left untouched");
        assert_eq!(
            std::fs::read(target.join("blocker.txt")).unwrap(),
            b"blocker"
        );
        assert!(
            DownloadIndex::load(&paths.downloads_file())
                .unwrap()
                .entries
                .is_empty(),
            "previous index must be restored on disk after the failed rename"
        );
        // No Completed event was emitted for the failed publication.
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(
                    ev,
                    DownloadEvent::Completed(_) | DownloadEvent::Removed { .. }
                ),
                "failed publication must not emit Completed: {ev:?}"
            );
        }
        stop_worker(handle, &mut rx).await;
        assert!(!parts_journal_path(&paths.downloads_file()).exists());
        assert!(target.is_dir());
    }

    #[tokio::test]
    async fn tagging_journal_failure_is_tolerated_and_publishes_untagged_copy() {
        let flac = minimal_flac_bytes();
        let flac_for_server = flac.clone();
        let server = TestServer::start(move |path, _| match path {
            "/audio" => Reply::ok(&flac_for_server),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let _ = wait_startup_index(&mut rx).await;

        let gate = TagGateHandle::install(35);
        let mut t = track(35, "Journal Gone");
        t.album.as_mut().unwrap().cover = None;
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![t],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 35);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 35,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/audio")])),
            })
            .unwrap();
        wait_job_state(&mut rx, 35, |state| {
            matches!(state, DownloadJobState::Tagging)
        })
        .await;
        gate.wait_entered(Duration::from_secs(5));

        // Lose the reservation journal while tagging is paused: the
        // journal-aware tag operation refuses to replace a part it cannot
        // prove it owns; tagging failure is tolerated, so the original audio is
        // published untagged with a fresh index identity proof.
        std::fs::remove_file(parts_journal_path(&paths.downloads_file())).unwrap();
        gate.release();

        let entry = wait_completed(&mut rx).await;
        assert_eq!(entry.track_id, 35);
        assert_eq!(
            std::fs::read(entry.absolute_path()).unwrap(),
            flac,
            "tag failure must preserve the original audio bytes"
        );
        assert_eq!(
            entry.file_identity,
            file_identity(&entry.absolute_path()).unwrap(),
            "published file gets an identity proof even when tagging failed"
        );
        assert_eq!(entry.bytes, flac.len() as u64);
        let on_disk = DownloadIndex::load(&paths.downloads_file()).unwrap();
        assert_eq!(on_disk.get(35), Some(&entry));
        stop_worker(handle, &mut rx).await;
        assert_eq!(std::fs::read(entry.absolute_path()).unwrap(), flac);
    }

    #[tokio::test]
    async fn remove_refuses_replaced_file_and_keeps_index_then_removes_original() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let rel = "Band/Record/01 - Owned.flac";
        let file = download_dir.join(rel);
        write_file(&file, b"original audio");
        let original_entry = entry_for_existing_file(50, &download_dir, rel);
        let original_identity = original_entry.file_identity.expect("identity proof");
        let mut initial = DownloadIndex::default();
        initial.insert(original_entry.clone());
        initial.save(&paths.downloads_file()).unwrap();

        // Move the original away and place a different file at the indexed path.
        let backup = dir.path().join("moved-original.flac");
        std::fs::rename(&file, &backup).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        write_file(&file, b"foreign replacement bytes");

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.get(50).is_some());
        handle
            .cmds
            .send(DownloadCmd::Remove { track_id: 50 })
            .unwrap();
        let state = wait_job_state(&mut rx, 50, |state| {
            matches!(state, DownloadJobState::Failed(_))
        })
        .await;
        match state {
            DownloadJobState::Failed(message) => assert!(!message.is_empty()),
            _ => unreachable!(),
        }
        // Index snapshot still contains the entry with its original proof.
        let snapshot = match wait_for(&mut rx, "Index unchanged after identity mismatch", |ev| {
            matches!(ev, DownloadEvent::Index(index) if index.get(50).is_some_and(|e| e.file_identity == Some(original_identity)))
        })
        .await
        {
            DownloadEvent::Index(index) => index,
            _ => unreachable!(),
        };
        assert_eq!(snapshot.get(50).unwrap().absolute_path(), file);
        assert_eq!(
            std::fs::read(&file).unwrap(),
            b"foreign replacement bytes",
            "foreign file at the indexed path must never be deleted"
        );
        assert_eq!(std::fs::read(&backup).unwrap(), b"original audio");
        assert!(
            DownloadIndex::load(&paths.downloads_file())
                .unwrap()
                .get(50)
                .is_some(),
            "index entry preserved on disk when deletion is refused"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::Removed { .. }),
                "replaced file must not emit Removed: {ev:?}"
            );
        }

        // Restore the original file (rename preserves its identity): Remove
        // now verifies the proof and deletes only the original file.
        std::fs::remove_file(&file).unwrap();
        std::fs::rename(&backup, &file).unwrap();
        assert_eq!(
            file_identity(&file).unwrap(),
            Some(original_identity),
            "restored original keeps its recorded identity"
        );
        handle
            .cmds
            .send(DownloadCmd::Remove { track_id: 50 })
            .unwrap();
        wait_for(&mut rx, "Removed(50)", |ev| {
            matches!(ev, DownloadEvent::Removed { track_id: 50 })
        })
        .await;
        wait_for(
            &mut rx,
            "Index without entry 50",
            |ev| matches!(ev, DownloadEvent::Index(index) if index.entries.is_empty()),
        )
        .await;
        assert!(!file.exists());
        assert!(
            DownloadIndex::load(&paths.downloads_file())
                .unwrap()
                .entries
                .is_empty()
        );
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn remove_legacy_entry_without_identity_fails_safely() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let rel = "Band/Record/01 - Legacy.flac";
        let file = download_dir.join(rel);
        write_file(&file, b"legacy audio");
        let mut legacy = entry(51, &download_dir, rel);
        legacy.file_identity = None;
        let mut initial = DownloadIndex::default();
        initial.insert(legacy);
        initial.save(&paths.downloads_file()).unwrap();

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.get(51).is_some());
        handle
            .cmds
            .send(DownloadCmd::Remove { track_id: 51 })
            .unwrap();
        let state = wait_job_state(&mut rx, 51, |state| {
            matches!(state, DownloadJobState::Failed(_))
        })
        .await;
        match state {
            DownloadJobState::Failed(message) => assert!(!message.is_empty()),
            _ => unreachable!(),
        }
        let snapshot = match wait_for(
            &mut rx,
            "Index unchanged for legacy entry",
            |ev| matches!(ev, DownloadEvent::Index(index) if index.get(51).is_some()),
        )
        .await
        {
            DownloadEvent::Index(index) => index,
            _ => unreachable!(),
        };
        assert_eq!(snapshot.get(51).unwrap().file_identity, None);
        assert_eq!(
            std::fs::read(&file).unwrap(),
            b"legacy audio",
            "legacy entry without proof must never be blindly deleted"
        );
        assert!(
            DownloadIndex::load(&paths.downloads_file())
                .unwrap()
                .get(51)
                .is_some()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::Removed { .. }),
                "legacy entry must not emit Removed: {ev:?}"
            );
        }
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn reservation_skips_targets_owned_by_other_index_entries_even_when_absent() {
        let server = TestServer::start(|path, _| match path {
            "/one" => Reply::ok(b"OLD-ENTRY-AUDIO"),
            "/two" => Reply::ok(b"NEW-ENTRY-AUDIO"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let rel = "Band/Record/03 - Shared.flac";
        let old_file = download_dir.join(rel);
        write_file(&old_file, b"OLD-ENTRY-AUDIO");
        let old_entry = entry_for_existing_file(60, &download_dir, rel);
        let mut index = DownloadIndex::default();
        index.insert(old_entry);
        index.save(&paths.downloads_file()).unwrap();

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.get(60).is_some());

        // Move the indexed file away at runtime: the entry stays in the index
        // and keeps ownership of its recorded destination while absent.
        let backup = dir.path().join("moved-old.flac");
        std::fs::rename(&old_file, &backup).unwrap();
        assert!(!old_file.exists());

        // A different track with identical filename metadata (same artist,
        // album, number and title) must not claim the indexed entry's name.
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(61, "Shared")],
                album_id: None,
            })
            .unwrap();
        let need = wait_need_stream(&mut rx).await;
        assert_eq!(need.track_id, 61);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 61,
                attempt: need.attempt,
                result: Ok(flac_stream(&[server.url("/two")])),
            })
            .unwrap();
        let new_entry = wait_completed(&mut rx).await;
        assert_eq!(new_entry.track_id, 61);
        assert_eq!(
            new_entry.rel_path,
            PathBuf::from("Band/Record/03 - Shared (61).flac"),
            "reservation must skip the target still owned by the indexed entry"
        );
        assert!(
            !old_file.exists(),
            "the indexed entry's destination must not be created by the new job"
        );
        assert_eq!(
            std::fs::read(new_entry.absolute_path()).unwrap(),
            b"NEW-ENTRY-AUDIO"
        );

        // Restore the old file: both entries resolve separately with their own
        // identity proofs and distinct files.
        std::fs::rename(&backup, &old_file).unwrap();
        let stored = DownloadIndex::load(&paths.downloads_file()).unwrap();
        let stored_old = stored.get(60).expect("old entry kept");
        assert_eq!(stored_old.absolute_path(), old_file);
        assert_eq!(stored_old.file_identity, file_identity(&old_file).unwrap());
        assert_eq!(
            std::fs::read(stored_old.absolute_path()).unwrap(),
            b"OLD-ENTRY-AUDIO"
        );
        let stored_new = stored.get(61).expect("new entry stored");
        assert_eq!(
            stored_new.file_identity,
            file_identity(&new_entry.absolute_path()).unwrap()
        );
        assert_eq!(
            std::fs::read(stored_new.absolute_path()).unwrap(),
            b"NEW-ENTRY-AUDIO"
        );
        assert_ne!(stored_old.absolute_path(), stored_new.absolute_path());

        // Deleting one entry never touches the other entry's file.
        handle
            .cmds
            .send(DownloadCmd::Remove { track_id: 60 })
            .unwrap();
        wait_for(&mut rx, "Removed(60)", |ev| {
            matches!(ev, DownloadEvent::Removed { track_id: 60 })
        })
        .await;
        assert!(!old_file.exists());
        assert!(new_entry.absolute_path().is_file());
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn startup_prune_retains_entries_when_root_is_missing_or_not_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let rel = "Band/Record/01 - Offline.flac";
        let file = download_dir.join(rel);
        write_file(&file, b"offline audio");
        let mut index = DownloadIndex::default();
        index.insert(entry_for_existing_file(70, &download_dir, rel));
        index.save(&paths.downloads_file()).unwrap();
        let index_before = std::fs::read(paths.downloads_file()).unwrap();

        // Root temporarily unavailable (renamed away/unmounted): startup keeps
        // the entry and must not persist a pruned index.
        let moved_root = dir.path().join("music-moved");
        std::fs::rename(&download_dir, &moved_root).unwrap();
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(
            startup.get(70).is_some(),
            "entry under a missing root must be retained"
        );
        assert_eq!(
            std::fs::read(paths.downloads_file()).unwrap(),
            index_before,
            "index must not be rewritten while the root is unavailable"
        );
        stop_worker(handle, &mut rx).await;

        // Root restored: entry and audio remain usable and untouched.
        std::fs::rename(&moved_root, &download_dir).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"offline audio");
        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.get(70).is_some());
        assert_eq!(std::fs::read(paths.downloads_file()).unwrap(), index_before);
        stop_worker(handle, &mut rx).await;

        // Root path exists as a regular file (not a directory): unproven too.
        let root_file = dir.path().join("music-as-file");
        write_file(&root_file, b"not a dir");
        let mut odd = DownloadIndex::default();
        odd.insert(entry(71, &root_file, "whatever.flac"));
        odd.save(&paths.downloads_file()).unwrap();
        let odd_before = std::fs::read(paths.downloads_file()).unwrap();
        let (handle, mut rx) = spawn_worker(&paths, &root_file, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(
            startup.get(71).is_some(),
            "non-directory root must retain its entries"
        );
        assert_eq!(std::fs::read(paths.downloads_file()).unwrap(), odd_before);
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn cancel_all_pending_cancels_jobs_keeps_index_and_emits_pending_cleared() {
        let body = vec![b'z'; 4096];
        let server = TestServer::start(move |path, _| match path {
            "/slow" => Reply::chunked(&body, 1024, Duration::from_millis(300)),
            "/ok" => Reply::ok(b"OK"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let existing_rel = "Band/Record/01 - Done.flac";
        write_file(&download_dir.join(existing_rel), b"done audio");
        let mut index = DownloadIndex::default();
        index.insert(entry_for_existing_file(80, &download_dir, existing_rel));
        index.save(&paths.downloads_file()).unwrap();

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.get(80).is_some());

        // concurrency 2: 81 downloads slowly, 82 waits Resolving, 83 queued.
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(81, "Slow"), track(82, "Wait")],
                album_id: None,
            })
            .unwrap();
        let mut needs = vec![
            wait_need_stream(&mut rx).await,
            wait_need_stream(&mut rx).await,
        ];
        needs.sort_by_key(|need| need.track_id);
        assert_eq!(
            needs.iter().map(|need| need.track_id).collect::<Vec<_>>(),
            vec![81, 82]
        );
        let slow_need = *needs.iter().find(|need| need.track_id == 81).unwrap();
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 81,
                attempt: slow_need.attempt,
                result: Ok(flac_stream(&[server.url("/slow")])),
            })
            .unwrap();
        wait_job_state(&mut rx, 81, |state| {
            matches!(state, DownloadJobState::Downloading { .. })
        })
        .await;
        let slow_part = download_dir.join("Band/Record/03 - Slow.flac.part");
        wait_until("slow part receives initial bytes", || {
            std::fs::metadata(&slow_part).is_ok_and(|meta| meta.len() > 0)
        })
        .await;
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(83, "Queued")],
                album_id: None,
            })
            .unwrap();
        wait_job_state(&mut rx, 83, |state| {
            matches!(state, DownloadJobState::Queued)
        })
        .await;

        handle.cmds.send(DownloadCmd::CancelAllPending).unwrap();
        let mut cancelled = Vec::new();
        let mut cleared = false;
        while cancelled.len() < 3 || !cleared {
            match wait_for(&mut rx, "cancel-all events", |ev| {
                matches!(
                    ev,
                    DownloadEvent::Job {
                        state: DownloadJobState::Cancelled,
                        ..
                    } | DownloadEvent::PendingCleared
                )
            })
            .await
            {
                DownloadEvent::Job {
                    track_id,
                    state: DownloadJobState::Cancelled,
                    ..
                } => cancelled.push(track_id),
                DownloadEvent::PendingCleared => cleared = true,
                _ => {}
            }
        }
        cancelled.sort_unstable();
        assert_eq!(cancelled, vec![81, 82, 83]);
        wait_until("slow cancelled part cleaned", || !slow_part.exists()).await;
        assert!(
            part_files(&download_dir).is_empty(),
            "cancel-all must clean every owned staging part: {:?}",
            part_files(&download_dir)
        );
        // Completed index entry remains intact; cancelled jobs are not indexed.
        let snapshot = DownloadIndex::load(&paths.downloads_file()).unwrap();
        assert!(snapshot.get(80).is_some());
        assert!(
            snapshot.get(81).is_none() && snapshot.get(82).is_none() && snapshot.get(83).is_none()
        );
        assert_eq!(
            std::fs::read(download_dir.join(existing_rel)).unwrap(),
            b"done audio"
        );

        // After the barrier a fresh job can still be enqueued and resolved.
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(84, "After")],
                album_id: None,
            })
            .unwrap();
        let next = wait_need_stream(&mut rx).await;
        assert_eq!(next.track_id, 84);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 84,
                attempt: next.attempt,
                result: Ok(flac_stream(&[server.url("/ok")])),
            })
            .unwrap();
        let entry = wait_completed(&mut rx).await;
        assert_eq!(entry.track_id, 84);
        assert_eq!(std::fs::read(entry.absolute_path()).unwrap(), b"OK");
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn remove_missing_file_counts_as_removed_and_cleans_index() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let download_dir = dir.path().join("music");
        let rel = "Band/Record/01 - Gone.flac";
        let file = download_dir.join(rel);
        write_file(&file, b"gone soon");
        let mut initial = DownloadIndex::default();
        initial.insert(entry_for_existing_file(52, &download_dir, rel));
        initial.save(&paths.downloads_file()).unwrap();

        let (handle, mut rx) = spawn_worker(&paths, &download_dir, 2);
        let startup = wait_startup_index(&mut rx).await;
        assert!(startup.get(52).is_some());
        // File disappears at runtime: Update treats missing as already removed.
        std::fs::remove_file(&file).unwrap();
        handle
            .cmds
            .send(DownloadCmd::Remove { track_id: 52 })
            .unwrap();
        wait_for(&mut rx, "Removed(52)", |ev| {
            matches!(ev, DownloadEvent::Removed { track_id: 52 })
        })
        .await;
        wait_for(
            &mut rx,
            "Index without entry 52",
            |ev| matches!(ev, DownloadEvent::Index(index) if index.entries.is_empty()),
        )
        .await;
        assert!(!file.exists());
        assert!(
            DownloadIndex::load(&paths.downloads_file())
                .unwrap()
                .entries
                .is_empty()
        );
        stop_worker(handle, &mut rx).await;
    }

    #[test]
    fn tag_gates_are_isolated_per_track_and_acknowledged() {
        let gate_a = TagGateHandle::install(101);
        let gate_b = TagGateHandle::install(102);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let tx_a = done_tx.clone();
        let waiter_a = std::thread::spawn(move || {
            wait_for_tag_gate(101);
            tx_a.send(101).unwrap();
        });
        let tx_b = done_tx.clone();
        let waiter_b = std::thread::spawn(move || {
            wait_for_tag_gate(102);
            tx_b.send(102).unwrap();
        });
        gate_a.wait_entered(Duration::from_secs(5));
        gate_b.wait_entered(Duration::from_secs(5));

        // Releasing one track's gate never releases the other track's waiter.
        gate_a.release();
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 101);
        assert!(
            done_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "gate 102 must stay blocked while only gate 101 was released"
        );
        // A one-shot gate is consumed by its first waiter: a later waiter for
        // the same track (e.g. a replacement job) proceeds without blocking.
        wait_for_tag_gate(101);
        gate_b.release();
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 102);
        waiter_a.join().unwrap();
        waiter_b.join().unwrap();
        drop(gate_a);
        drop(gate_b);

        // Scoped cleanup: dropping a handle with a blocked waiter releases it
        // and removes only its own track entry, so the id can be reused.
        let gate_c = TagGateHandle::install(103);
        let (tx_c, rx_c) = std::sync::mpsc::channel();
        let waiter_c = std::thread::spawn(move || {
            wait_for_tag_gate(103);
            tx_c.send(()).unwrap();
        });
        gate_c.wait_entered(Duration::from_secs(5));
        drop(gate_c);
        rx_c.recv_timeout(Duration::from_secs(5))
            .expect("dropping the handle releases the blocked waiter");
        waiter_c.join().unwrap();
        let again = TagGateHandle::install(103);
        drop(again);
    }

    #[tokio::test]
    async fn set_download_dir_routes_new_jobs_and_keeps_existing_roots() {
        let flac = minimal_flac_bytes();
        let flac_for_server = flac.clone();
        let server = TestServer::start(move |path, _| match path {
            "/audio" => Reply::ok(&flac_for_server),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let dir_a = dir.path().join("music-a");
        let dir_b = dir.path().join("music-b");
        let (handle, mut rx) = spawn_worker(&paths, &dir_a, 2);
        let _ = wait_startup_index(&mut rx).await;

        // Track 40 reserves its target in dir_a and pauses in the tag gate.
        let gate = TagGateHandle::install(40);
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(40, "First Song")],
                album_id: None,
            })
            .unwrap();
        let need40 = wait_need_stream(&mut rx).await;
        assert_eq!(need40.track_id, 40);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 40,
                attempt: need40.attempt,
                result: Ok(flac_stream(&[server.url("/audio")])),
            })
            .unwrap();
        wait_job_state(&mut rx, 40, |state| {
            matches!(state, DownloadJobState::Tagging)
        })
        .await;
        gate.wait_entered(Duration::from_secs(5));

        // Change the root while track 40 is still in flight, then start a new
        // job: the new job must land in dir_b, the in-flight job keeps dir_a.
        handle
            .cmds
            .send(DownloadCmd::SetDownloadDir(dir_b.clone()))
            .unwrap();
        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(41, "Second Song")],
                album_id: None,
            })
            .unwrap();
        let need41 = wait_need_stream(&mut rx).await;
        assert_eq!(need41.track_id, 41);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 41,
                attempt: need41.attempt,
                result: Ok(flac_stream(&[server.url("/audio")])),
            })
            .unwrap();
        let second = wait_completed(&mut rx).await;
        assert_eq!(second.track_id, 41);
        assert_eq!(second.root, dir_b, "new job must use the updated root");
        assert!(second.absolute_path().starts_with(&dir_b));
        assert!(second.absolute_path().is_file());
        assert!(
            std::fs::read(second.absolute_path())
                .unwrap()
                .starts_with(b"fLaC"),
            "published file keeps the audio bytes"
        );

        // Release track 40: it publishes under the root it reserved (dir_a).
        gate.release();
        let first = wait_completed(&mut rx).await;
        assert_eq!(first.track_id, 40);
        assert_eq!(
            first.root, dir_a,
            "an in-flight job must keep the root it reserved"
        );
        assert!(first.absolute_path().starts_with(&dir_a));
        assert!(first.absolute_path().is_file());
        assert!(
            !first.absolute_path().starts_with(&dir_b),
            "in-flight job must not publish under the new root"
        );
        assert!(
            part_files(&dir_a).is_empty() && part_files(&dir_b).is_empty(),
            "no staging files left behind"
        );

        // Removing the old entry still resolves its own recorded root.
        handle
            .cmds
            .send(DownloadCmd::Remove { track_id: 40 })
            .unwrap();
        wait_for(&mut rx, "Removed(40)", |ev| {
            matches!(ev, DownloadEvent::Removed { track_id: 40 })
        })
        .await;
        assert!(!first.absolute_path().exists());
        assert!(second.absolute_path().is_file());
        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn reauth_keeps_reserved_root_after_set_download_dir_for_same_and_changed_codec() {
        let server = TestServer::start(|path, _| match path {
            "/flac-same" | "/flac-codec" => Reply::status(403),
            "/ok-same" => Reply::ok(b"OK-SAME"),
            "/ok-codec" => Reply::ok(b"OK-CODEC"),
            "/ok-new" => Reply::ok(b"OK-NEW"),
            _ => Reply::status(404),
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let dir_a = dir.path().join("music-a");
        let dir_b = dir.path().join("music-b");
        let (handle, mut rx) = spawn_worker(&paths, &dir_a, 2);
        let _ = wait_startup_index(&mut rx).await;

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(50, "Keep Root Same"), track(51, "Keep Root Codec")],
                album_id: None,
            })
            .unwrap();
        let mut initial = BTreeMap::new();
        while initial.len() < 2 {
            let need = wait_need_stream(&mut rx).await;
            initial.insert(need.track_id, need.attempt);
        }
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 50,
                attempt: initial[&50],
                result: Ok(flac_stream(&[server.url("/flac-same")])),
            })
            .unwrap();
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 51,
                attempt: initial[&51],
                result: Ok(flac_stream(&[server.url("/flac-codec")])),
            })
            .unwrap();

        // Both jobs hit 403 after reserving under dir_a and ask for a fresh
        // stream; their reservations stay under dir_a.
        let mut reauth = BTreeMap::new();
        while reauth.len() < 2 {
            let need = wait_need_stream(&mut rx).await;
            assert_ne!(need.attempt, initial[&need.track_id]);
            reauth.insert(need.track_id, need.attempt);
        }

        // Change the folder while both jobs wait for their re-resolved streams.
        handle
            .cmds
            .send(DownloadCmd::SetDownloadDir(dir_b.clone()))
            .unwrap();
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 50,
                attempt: reauth[&50],
                result: Ok(flac_stream(&[server.url("/ok-same")])),
            })
            .unwrap();
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 51,
                attempt: reauth[&51],
                result: Ok(aac_stream(&[server.url("/ok-codec")])),
            })
            .unwrap();

        let mut completed = BTreeMap::new();
        while completed.len() < 2 {
            let entry = wait_completed(&mut rx).await;
            completed.insert(entry.track_id, entry);
        }
        let same = &completed[&50];
        assert_eq!(same.root, dir_a, "same-codec re-resolution keeps root A");
        assert_eq!(
            same.rel_path,
            PathBuf::from("Band/Record/03 - Keep Root Same.flac")
        );
        assert_eq!(std::fs::read(same.absolute_path()).unwrap(), b"OK-SAME");
        let codec = &completed[&51];
        assert_eq!(codec.codec, StreamCodec::Aac);
        assert_eq!(
            codec.root, dir_a,
            "codec change after re-resolution must stay under the reserved root"
        );
        assert_eq!(
            codec.rel_path,
            PathBuf::from("Band/Record/03 - Keep Root Codec.m4a")
        );
        assert_eq!(std::fs::read(codec.absolute_path()).unwrap(), b"OK-CODEC");
        assert!(
            !dir_b.exists(),
            "in-flight jobs must not create anything under the new root"
        );
        assert!(part_files(&dir_a).is_empty());
        assert!(!dir_a.join("Band/Record/03 - Keep Root Codec.flac").exists());
        assert!(
            !dir_a
                .join("Band/Record/03 - Keep Root Codec.flac.part")
                .exists()
        );

        // Persisted index keeps both roots under dir_a; only NEW jobs use dir_b.
        let index = DownloadIndex::load(&paths.downloads_file()).unwrap();
        assert_eq!(index.get(50).map(|e| e.root.clone()), Some(dir_a.clone()));
        assert_eq!(index.get(51).map(|e| e.root.clone()), Some(dir_a.clone()));

        handle
            .cmds
            .send(DownloadCmd::EnqueueTracks {
                tracks: vec![track(52, "New Root Job")],
                album_id: None,
            })
            .unwrap();
        let need_new = wait_need_stream(&mut rx).await;
        assert_eq!(need_new.track_id, 52);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 52,
                attempt: need_new.attempt,
                result: Ok(flac_stream(&[server.url("/ok-new")])),
            })
            .unwrap();
        let newest = wait_completed(&mut rx).await;
        assert_eq!(newest.track_id, 52);
        assert_eq!(newest.root, dir_b);
        assert!(newest.absolute_path().starts_with(&dir_b));
        assert_eq!(std::fs::read(newest.absolute_path()).unwrap(), b"OK-NEW");
        assert!(part_files(&dir_a).is_empty() && part_files(&dir_b).is_empty());
        stop_worker(handle, &mut rx).await;
    }
}
