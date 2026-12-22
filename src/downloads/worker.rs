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
//!    `lock.reserve_target_path(root, rel, track_id)`; the `.part` is written
//!    and tagged, then atomically renamed onto the reserved target. Cancel
//!    deletes only the job's own `.part`; published files are never touched by
//!    cancel/failure/shutdown cleanup.
//! 5. Every index mutation is persisted with `index.save(&paths.downloads_file())`
//!    (briefly retrying `Busy`); `Completed`/`Removed` are emitted only after
//!    the save succeeded.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use crate::api::models::{DeliveredQuality, StreamCodec, cover_art_url};
use crate::api::{ApiError, StreamInfo, Track};
use crate::config::Paths;

use super::store::{
    DownloadEntry, DownloadIndex, DownloadLoadError, DownloadsLock, DownloadsLockError,
    track_rel_path_with_disc, write_tags,
};

/// Commands accepted by the download worker.
#[allow(dead_code)] // `Cancel`/`SetConcurrency` are consumed by the worker before the Downloads view lands.
#[derive(Clone, Debug)]
pub enum DownloadCmd {
    EnqueueTracks {
        tracks: Vec<Track>,
        album_id: Option<u64>,
    },
    StreamResolved {
        track_id: u64,
        result: Result<StreamInfo, ApiError>,
    },
    Cancel {
        track_id: u64,
    },
    Remove {
        track_id: u64,
    },
    SetConcurrency(u8),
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
    /// for a matching [`DownloadCmd::StreamResolved`].
    NeedStream {
        track_id: u64,
    },
    /// Full index snapshot after startup reconciliation or any mutation.
    Index(DownloadIndex),
    Completed(DownloadEntry),
    Removed {
        track_id: u64,
    },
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
}

impl DownloadHandle {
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
    let handle = DownloadHandle { cmds: cmd_tx };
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
    target: PathBuf,
    part: PathBuf,
    rel: PathBuf,
}

struct Job {
    track: Track,
    title: String,
    album_id: Option<u64>,
    multi_disc: bool,
    state: DownloadJobState,
    waiting_stream: bool,
    /// True once an HTTP 403/410 already triggered a stream re-resolution.
    re_resolved: bool,
    resolve_failures: u8,
    /// Token of the current task (download attempt / retry timer).
    task_token: u64,
    handle: Option<JoinHandle<()>>,
    /// Cooperative cancellation flag shared with the current task so a task
    /// finishing a synchronous tag write after `Cancel` removes its own
    /// recreated staging file instead of leaving an orphan `.part`.
    task_cancel: Option<Arc<AtomicBool>>,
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
    },
}

struct Worker {
    paths: Paths,
    settings: DownloadSettings,
    concurrency: u8,
    index: DownloadIndex,
    jobs: BTreeMap<u64, Job>,
    queue: VecDeque<u64>,
    /// Ownership guard held for the worker's whole lifetime.
    lock: DownloadsLock,
    client: reqwest::Client,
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
) {
    let index_path = paths.downloads_file();
    // 1. Ownership lock FIRST, held for the worker's whole lifetime.
    let lock = match DownloadsLock::try_acquire(&index_path) {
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
    };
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
    // 3. Reconcile: journal-driven orphan cleanup, then prune missing entries.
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
        lock,
        client,
        events,
        ctx,
        task_tx,
        next_token: 1,
    };
    // Emit the reconciled snapshot even when unchanged so the App learns the
    // existing downloaded entries on startup/restart.
    let snapshot = worker.index.clone();
    worker.emit(DownloadEvent::Index(snapshot));
    worker.run(&mut cmd_rx, &mut task_rx).await;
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
    ) {
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    Some(cmd) => {
                        if !self.handle_cmd(cmd).await {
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

    async fn handle_cmd(&mut self, cmd: DownloadCmd) -> bool {
        match cmd {
            DownloadCmd::EnqueueTracks { tracks, album_id } => self.enqueue(tracks, album_id),
            DownloadCmd::StreamResolved { track_id, result } => {
                self.on_stream_resolved(track_id, result);
            }
            DownloadCmd::Cancel { track_id } => self.cancel(track_id),
            DownloadCmd::Remove { track_id } => self.remove(track_id).await,
            DownloadCmd::SetConcurrency(value) => {
                self.concurrency = value.clamp(MIN_CONCURRENCY, MAX_CONCURRENCY);
                self.schedule();
            }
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
                    re_resolved: false,
                    resolve_failures: 0,
                    task_token: token,
                    handle: None,
                    task_cancel: None,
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
            let Some(job) = self.jobs.get_mut(&track_id) else {
                continue;
            };
            if job.state != DownloadJobState::Queued {
                continue;
            }
            // Fresh start: reset per-job retry state (a Reauth keeps its own
            // state because the job never returns to Queued).
            job.state = DownloadJobState::Resolving;
            job.waiting_stream = true;
            job.re_resolved = false;
            job.resolve_failures = 0;
            let title = job.title.clone();
            self.emit(DownloadEvent::Job {
                track_id,
                title,
                state: DownloadJobState::Resolving,
            });
            self.emit(DownloadEvent::NeedStream { track_id });
        }
    }

    fn on_stream_resolved(&mut self, track_id: u64, result: Result<StreamInfo, ApiError>) {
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
            if job.state != DownloadJobState::Resolving || !job.waiting_stream {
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
        let root = self.settings.download_dir.clone();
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
            match self.lock.reserve_target_path(&root, &rel, track_id) {
                Ok((target, part)) => {
                    if let Some(job) = self.jobs.get_mut(&track_id) {
                        job.reservation = Some(Reservation { target, part, rel });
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
        let tx = self.task_tx.clone();
        let task_track = track;
        let codec = stream.codec;
        let cancel = Arc::new(AtomicBool::new(false));
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            run_download_task(track_id, token, task_track, urls, part, cancel, client, tx).await;
        });

        let Some(job) = self.jobs.get_mut(&track_id) else {
            handle.abort();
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
        job.task_cancel = Some(task_cancel);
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
                self.emit(DownloadEvent::NeedStream { track_id });
            }
            TaskUpdate::Reauth { track_id, token } => {
                let Some(job) = self.jobs.get_mut(&track_id) else {
                    return;
                };
                if job.task_token != token {
                    return;
                }
                job.handle = None;
                if job.re_resolved {
                    self.fail_job(track_id, MSG_STREAM_EXPIRED);
                } else {
                    job.re_resolved = true;
                    job.state = DownloadJobState::Resolving;
                    job.waiting_stream = true;
                    let title = job.title.clone();
                    self.emit(DownloadEvent::Job {
                        track_id,
                        title,
                        state: DownloadJobState::Resolving,
                    });
                    self.emit(DownloadEvent::NeedStream { track_id });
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
            TaskUpdate::Ready { track_id, token } => {
                let matches = self.jobs.get(&track_id).is_some_and(|job| {
                    job.task_token == token && job.state == DownloadJobState::Tagging
                });
                if matches {
                    self.publish(track_id).await;
                }
            }
        }
    }

    fn fail_job(&mut self, track_id: u64, message: &str) {
        let Some(job) = self.jobs.remove(&track_id) else {
            return;
        };
        if let Some(cancel) = &job.task_cancel {
            cancel.store(true, Ordering::SeqCst);
        }
        if let Some(handle) = job.handle {
            handle.abort();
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
            cancel.store(true, Ordering::SeqCst);
        }
        if let Some(handle) = job.handle {
            handle.abort();
        }
        if let Some(res) = &job.reservation {
            let _ = std::fs::remove_file(&res.part);
        }
        self.queue.retain(|id| *id != track_id);
        self.emit(DownloadEvent::Job {
            track_id,
            title: job.title,
            state: DownloadJobState::Cancelled,
        });
        self.schedule();
    }

    async fn remove(&mut self, track_id: u64) {
        let Some(entry) = self.index.get(track_id).cloned() else {
            tracing::debug!(track_id, "Remove para una pista fuera del índice");
            return;
        };
        let path = entry.absolute_path();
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

    async fn publish(&mut self, track_id: u64) {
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

        if let Err(err) = std::fs::rename(&res.part, &res.target) {
            tracing::warn!(reason = ?err.kind(), "no se pudo publicar el archivo descargado");
            self.fail_job(track_id, MSG_PUBLISH_FAILED);
            return;
        }
        let bytes = std::fs::metadata(&res.target).map(|m| m.len()).unwrap_or(0);
        let rel_path = res
            .target
            .strip_prefix(&self.settings.download_dir)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| res.rel.clone());
        let entry = DownloadEntry {
            track_id,
            root: self.settings.download_dir.clone(),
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
        };

        let mut candidate = self.index.clone();
        candidate.insert(entry.clone());
        match save_index_with_retry(&candidate, &self.paths.downloads_file()).await {
            Ok(()) => {
                self.index = candidate;
                let Some(job) = self.jobs.remove(&track_id) else {
                    return;
                };
                if let Some(handle) = job.handle {
                    handle.abort();
                }
                self.queue.retain(|id| *id != track_id);
                self.emit(DownloadEvent::Completed(entry));
                let snapshot = self.index.clone();
                self.emit(DownloadEvent::Index(snapshot));
                self.schedule();
            }
            Err(err) => {
                tracing::warn!(reason = %sanitize_reason(&err), "no se pudo guardar el índice tras completar la descarga");
                // Never leave an unindexed final file behind: remove the file
                // we just published and fail the job with the old index intact.
                let _ = std::fs::remove_file(&res.target);
                remove_empty_parents(&res.target, &self.settings.download_dir);
                self.fail_job(track_id, MSG_SAVE_FAILED);
                let snapshot = self.index.clone();
                self.emit(DownloadEvent::Index(snapshot));
            }
        }
    }

    async fn shutdown_tasks(&mut self) {
        let jobs: Vec<Job> = std::mem::take(&mut self.jobs).into_values().collect();
        let mut handles = Vec::new();
        for job in jobs {
            if let Some(cancel) = &job.task_cancel {
                cancel.store(true, Ordering::SeqCst);
            }
            if let Some(handle) = job.handle {
                handle.abort();
                handles.push(handle);
            }
            if let Some(res) = job.reservation {
                let _ = std::fs::remove_file(&res.part);
            }
        }
        // Wait for aborted tasks to observe cancellation (a task finishing a
        // synchronous tag write removes its own recreated `.part` before
        // returning) so no staging file survives the shutdown.
        for handle in handles {
            let _ = handle.await;
        }
        self.queue.clear();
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
}

enum FetchOutcome {
    Ok,
    StreamExpired,
    Failed(&'static str),
}

/// Best-effort cover download: bounded by timeout and maximum size, never
/// logs the URL (CDN URLs may carry query credentials).
async fn fetch_cover(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    let future = async {
        let resp = client.get(url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        if resp
            .content_length()
            .is_some_and(|len| len > MAX_COVER_BYTES as u64)
        {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        (bytes.len() <= MAX_COVER_BYTES).then(|| bytes.to_vec())
    };
    tokio::time::timeout(COVER_FETCH_TIMEOUT, future)
        .await
        .ok()
        .flatten()
}

async fn run_download_task(
    track_id: u64,
    token: u64,
    track: Track,
    urls: Vec<String>,
    part: PathBuf,
    cancel: Arc<AtomicBool>,
    client: reqwest::Client,
    tx: UnboundedSender<TaskUpdate>,
) {
    let cancelled = || cancel.load(Ordering::SeqCst);
    if cancelled() {
        let _ = std::fs::remove_file(&part);
        return;
    }
    match fetch_urls(track_id, token, &urls, &part, &client, &tx).await {
        FetchOutcome::StreamExpired => {
            if !cancelled() {
                let _ = tx.send(TaskUpdate::Reauth { track_id, token });
            }
        }
        FetchOutcome::Failed(message) => {
            if !cancelled() {
                let _ = tx.send(TaskUpdate::Failed {
                    track_id,
                    token,
                    message,
                });
            }
        }
        FetchOutcome::Ok => {
            if cancelled() {
                let _ = std::fs::remove_file(&part);
                return;
            }
            let _ = tx.send(TaskUpdate::Tagging { track_id, token });
            let cover = match track.cover() {
                Some(cover) => fetch_cover(&client, &cover_art_url(cover, 640)).await,
                None => None,
            };
            if cancelled() {
                let _ = std::fs::remove_file(&part);
                return;
            }
            if let Err(err) = write_tags(&part, &track, cover.as_deref()) {
                tracing::warn!(
                    reason = %sanitize_reason(&err),
                    "no se pudieron escribir las etiquetas; se conserva el audio descargado"
                );
            }
            // A synchronous `write_tags` (temp copy + rename over `part`) can
            // finish after Cancel removed the original staging file. Remove the
            // recreated part and never hand a cancelled job to publication.
            if cancelled() {
                let _ = std::fs::remove_file(&part);
                return;
            }
            let _ = tx.send(TaskUpdate::Ready { track_id, token });
        }
    }
}

/// Downloads all `urls` into `part`, truncating it first. Whole-fetch failures
/// (non-2xx other than 403/410, transport/stream errors) retry up to
/// [`MAX_FETCH_RETRIES`] times with [`RETRY_BACKOFF`]; 403/410 returns
/// [`FetchOutcome::StreamExpired`] immediately so the worker re-resolves.
async fn fetch_urls(
    track_id: u64,
    token: u64,
    urls: &[String],
    part: &Path,
    client: &reqwest::Client,
    tx: &UnboundedSender<TaskUpdate>,
) -> FetchOutcome {
    let mut attempt: u8 = 0;
    loop {
        match fetch_once(track_id, token, urls, part, client, tx).await {
            FetchOnce::Ok => return FetchOutcome::Ok,
            FetchOnce::Expired => return FetchOutcome::StreamExpired,
            FetchOnce::Failed => {
                if attempt >= MAX_FETCH_RETRIES {
                    return FetchOutcome::Failed(MSG_FETCH_FAILED);
                }
                attempt += 1;
                // Truncate before retrying so the next attempt starts clean.
                let _ = tokio::fs::File::create(part).await;
                tokio::time::sleep(RETRY_BACKOFF).await;
            }
        }
    }
}

async fn fetch_once(
    track_id: u64,
    token: u64,
    urls: &[String],
    part: &Path,
    client: &reqwest::Client,
    tx: &UnboundedSender<TaskUpdate>,
) -> FetchOnce {
    let mut file = match tokio::fs::File::create(part).await {
        Ok(file) => file,
        Err(_) => return FetchOnce::Failed,
    };
    let mut received: u64 = 0;
    let mut lengths: Vec<Option<u64>> = Vec::with_capacity(urls.len());
    let mut last_progress = Instant::now();
    for url in urls {
        let mut resp = match client.get(url.as_str()).send().await {
            Ok(resp) => resp,
            Err(_) => return FetchOnce::Failed,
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
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if file.write_all(&chunk).await.is_err() {
                        return FetchOnce::Failed;
                    }
                    received += chunk.len() as u64;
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

    async fn wait_need_stream(rx: &mut UnboundedReceiver<DownloadEvent>) -> u64 {
        match wait_for(rx, "NeedStream", |ev| {
            matches!(ev, DownloadEvent::NeedStream { .. })
        })
        .await
        {
            DownloadEvent::NeedStream { track_id } => track_id,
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
        }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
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
    }

    impl Reply {
        fn ok(body: &[u8]) -> Self {
            Self {
                status: 200,
                body: body.to_vec(),
                chunk_size: 0,
                chunk_delay: Duration::ZERO,
            }
        }

        fn status(status: u16) -> Self {
            Self {
                status,
                body: Vec::new(),
                chunk_size: 0,
                chunk_delay: Duration::ZERO,
            }
        }

        fn chunked(body: &[u8], chunk_size: usize, chunk_delay: Duration) -> Self {
            Self {
                status: 200,
                body: body.to_vec(),
                chunk_size,
                chunk_delay,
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
                        let header = format!(
                            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            reply.status,
                            reason,
                            reply.body.len()
                        );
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
        assert_eq!(wait_need_stream(&mut rx).await, 1);
        let urls = vec![server.url("/seg1"), server.url("/seg2")];
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 1,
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
        assert_eq!(wait_need_stream(&mut rx).await, 2);
        let urls = vec![server.url("/first"), server.url("/second")];
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 2,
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
        assert_eq!(wait_need_stream(&mut rx).await, 3);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 3,
                result: Ok(flac_stream(&[server.url("/expired")])),
            })
            .unwrap();

        // The 403 asks for a fresh stream instead of failing or hammering the URL.
        assert_eq!(wait_need_stream(&mut rx).await, 3);
        assert_eq!(server.requests_for("/expired"), 1);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 3,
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
        assert_eq!(wait_need_stream(&mut rx).await, 4);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 4,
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
        initial.insert(entry(5, &download_dir, rel));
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
        assert_eq!(wait_need_stream(&mut rx).await, 7);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 7,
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
                DownloadEvent::NeedStream { track_id } => {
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
                    DownloadEvent::NeedStream { track_id: 10 } => need_streams += 1,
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
                DownloadEvent::NeedStream { track_id: 10 } => need_streams += 1,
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
        assert_eq!(wait_need_stream(&mut rx).await, 8);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 8,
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
        assert_eq!(wait_need_stream(&mut rx).await, 11);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 11,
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
        for attempt in 0..3 {
            assert_eq!(wait_need_stream(&mut rx).await, 12, "attempt {attempt}");
            handle
                .cmds
                .send(DownloadCmd::StreamResolved {
                    track_id: 12,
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
        assert_eq!(wait_need_stream(&mut rx).await, 13);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 13,
                result: Err(ApiError::Api {
                    status: 503,
                    message: "unavailable".to_owned(),
                }),
            })
            .unwrap();
        assert_eq!(wait_need_stream(&mut rx).await, 13);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 13,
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
        assert_eq!(wait_need_stream(&mut rx).await, 14);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 14,
                result: Ok(flac_stream(&[server.url("/gone")])),
            })
            .unwrap();
        assert_eq!(wait_need_stream(&mut rx).await, 14);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 14,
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
        assert_eq!(wait_need_stream(&mut rx).await, 15);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 15,
                result: Ok(flac_stream(&[server.url("/flac")])),
            })
            .unwrap();
        assert_eq!(wait_need_stream(&mut rx).await, 15);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 15,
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
        assert_eq!(wait_need_stream(&mut rx).await, 16);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 16,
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
        assert_eq!(wait_need_stream(&mut rx).await, 17);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 17,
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
        assert_eq!(wait_need_stream(&mut rx).await, 18);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 18,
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
        assert_eq!(wait_need_stream(&mut rx).await, 1);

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
            let id = wait_need_stream(&mut rx).await;
            started.push(id);
        }
        assert_eq!(started, vec![1, 2, 3, 4]);
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, DownloadEvent::NeedStream { track_id: 5 }),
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
                .all(|ev| !matches!(ev, DownloadEvent::NeedStream { track_id: 5 })),
            "job 5 must wait while job 1 occupies the single slot: {drain:?}"
        );
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 1,
                result: Err(ApiError::Unauthorized("session ended".to_owned())),
            })
            .unwrap();
        wait_job_state(&mut rx, 1, |state| {
            matches!(state, DownloadJobState::Failed(_))
        })
        .await;
        assert_eq!(wait_need_stream(&mut rx).await, 5);

        stop_worker(handle, &mut rx).await;
    }

    #[tokio::test]
    async fn cover_fetch_is_best_effort_and_uses_cover_art_url() {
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
        assert_eq!(wait_need_stream(&mut rx).await, 25);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 25,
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
            1,
            "cover fetch attempted once"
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
        assert_eq!(wait_need_stream(&mut rx).await, 19);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 19,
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
        let mut ids = vec![wait_need_stream(&mut rx).await];
        ids.push(wait_need_stream(&mut rx).await);
        ids.sort_unstable();
        assert_eq!(ids, vec![21, 22]);
        for id in [21u64, 22] {
            handle
                .cmds
                .send(DownloadCmd::StreamResolved {
                    track_id: id,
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
        initial.insert(entry(23, &download_dir, rel));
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
        assert_eq!(wait_need_stream(&mut rx).await, 24);
        handle
            .cmds
            .send(DownloadCmd::StreamResolved {
                track_id: 24,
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
}
